//! `GET /events` handler supporting SSE streaming and JSON long-polling.

use std::convert::Infallible;
use std::time::Duration;

use axum::Json;
use axum::extract::{Extension, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use crate::auth::Caller;
use crate::http::AppState;
use crate::store::{Event, EventOp};

const MAX_WAIT_SECS: u64 = 60;
const SSE_KEEP_ALIVE_SECS: u64 = 15;

#[derive(Debug, Deserialize)]
pub struct EventsQuery {
    #[serde(default)]
    pub prefix: String,
    pub since: Option<u64>,
    pub wait: Option<u64>,
}

#[derive(Debug, Serialize)]
struct LongPollResponse {
    events: Vec<Event>,
    cursor: u64,
}

/// `GET /events?prefix=&since=&wait=`
///
/// - Requires read permission on `prefix`.
/// - When `wait` is present (clamped to `0..=60` seconds), performs JSON
///   long-polling returning `{events, cursor}` immediately if events already
///   exist after the cursor.
/// - Otherwise streams Server-Sent Events with `id = seq`, `event = op`,
///   JSON `data = event`, and 15-second keep-alive.
pub async fn get_events(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    Query(query): Query<EventsQuery>,
) -> Response {
    if !caller.can_read(&query.prefix) {
        return StatusCode::FORBIDDEN.into_response();
    }

    let explicit_cursor = match query.since {
        Some(seq) => Some(seq),
        None => match headers.get("last-event-id") {
            Some(val) => match val.to_str().ok().and_then(|s| s.trim().parse::<u64>().ok()) {
                Some(seq) => Some(seq),
                None => return (StatusCode::BAD_REQUEST, "invalid Last-Event-ID").into_response(),
            },
            None => None,
        },
    };

    // Subscribe BEFORE reading the durable log so no event is missed in between.
    let mut rx = state.store.subscribe();
    let initial_cursor = explicit_cursor.unwrap_or_else(|| *rx.borrow_and_update());

    if let Some(wait_secs) = query.wait {
        let clamped = wait_secs.min(MAX_WAIT_SECS);
        let deadline = Instant::now() + Duration::from_secs(clamped);

        loop {
            let events = match state
                .store
                .events_after(initial_cursor, &query.prefix)
                .await
            {
                Ok(ev) => ev,
                Err(e) => {
                    return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
                }
            };

            if !events.is_empty() {
                let cursor = events.last().map_or(initial_cursor, |e| e.seq);
                return Json(LongPollResponse { events, cursor }).into_response();
            }

            if clamped == 0 || Instant::now() >= deadline {
                let cursor = state.store.tip_seq().max(initial_cursor);
                return Json(LongPollResponse {
                    events: Vec::new(),
                    cursor,
                })
                .into_response();
            }

            tokio::select! {
                changed = rx.changed() => {
                    if changed.is_err() {
                        let cursor = state.store.tip_seq().max(initial_cursor);
                        return Json(LongPollResponse { events: Vec::new(), cursor }).into_response();
                    }
                    let _ = rx.borrow_and_update();
                }
                () = tokio::time::sleep_until(deadline) => {
                    let cursor = state.store.tip_seq().max(initial_cursor);
                    return Json(LongPollResponse { events: Vec::new(), cursor }).into_response();
                }
            }
        }
    }

    let store = state.store.clone();
    let prefix = query.prefix;
    let stream = async_stream::stream! {
        let mut cursor = initial_cursor;

        if let Ok(initial_events) = store.events_after(cursor, &prefix).await {
            for ev in initial_events {
                cursor = ev.seq;
                if let Some(sse) = event_to_sse(&ev) {
                    yield Ok::<SseEvent, Infallible>(sse);
                }
            }
        }

        loop {
            if rx.changed().await.is_err() {
                break;
            }
            let _ = rx.borrow_and_update();

            match store.events_after(cursor, &prefix).await {
                Ok(events) => {
                    for ev in events {
                        cursor = ev.seq;
                        if let Some(sse) = event_to_sse(&ev) {
                            yield Ok::<SseEvent, Infallible>(sse);
                        }
                    }
                }
                Err(err) => {
                    tracing::error!(error = %err, "failed to read events.log for SSE stream");
                    break;
                }
            }
        }
    };

    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(SSE_KEEP_ALIVE_SECS)))
        .into_response()
}

fn event_to_sse(ev: &Event) -> Option<SseEvent> {
    let op_name = match ev.op {
        EventOp::Put => "put",
        EventOp::Delete => "delete",
    };
    SseEvent::default()
        .id(ev.seq.to_string())
        .event(op_name)
        .json_data(ev)
        .ok()
}
