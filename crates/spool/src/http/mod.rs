//! Axum HTTP router and REST handlers for `spool`.

mod etag;
mod events;
mod ui;

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Extension, Path, Query, State};
use axum::http::header::{ETAG, IF_MATCH, IF_NONE_MATCH};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router, middleware};
use serde::{Deserialize, Serialize};

use crate::auth::{self, Caller};
use crate::config::Config;
use crate::http::etag::{EntityTagHeader, parse_entity_tag_header};
use crate::store::{Etag, Precondition, Store, StoreError};

/// Shared application state for the HTTP (and future MCP) router.
#[derive(Clone)]
pub struct AppState {
    pub store: Store,
    pub config: Arc<Config>,
}

/// Build the complete `spool` HTTP router.
///
/// `/healthz` and the static read-only UI under `/ui` (when `config.ui` is set)
/// are unauthenticated. All other endpoints require a valid Bearer token via
/// [`auth::require_auth`].
pub fn router(state: AppState) -> Router {
    let mcp_service = crate::mcp::service(state.store.clone(), &state.config);

    let authed = Router::new()
        .route("/o", get(list_objects))
        .route(
            "/o/{*key}",
            get(get_object)
                .put(put_object)
                .delete(delete_object)
                .post(post_object_op),
        )
        .route("/log", post(append_log_root))
        .route("/log/{*prefix}", post(append_log))
        .route("/history/{*key}", get(get_history))
        .route("/events", get(events::get_events))
        .route_service("/mcp", mcp_service)
        .layer(DefaultBodyLimit::max(state.config.max_body_bytes))
        .layer(middleware::from_fn_with_state(
            state.config.clone(),
            auth::require_auth,
        ));

    let mut app = Router::new().route("/healthz", get(healthz));
    if state.config.ui {
        app = app.merge(ui::routes());
    }
    app.merge(authed).with_state(state)
}

async fn healthz() -> StatusCode {
    StatusCode::OK
}

#[derive(Debug, Deserialize)]
struct ListQuery {
    #[serde(default)]
    prefix: String,
}

async fn list_objects(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Query(query): Query<ListQuery>,
) -> Response {
    match state.store.list(&query.prefix) {
        Ok(entries) => {
            let entries: Vec<_> = entries
                .into_iter()
                .filter(|e| caller.can_read(&e.key))
                .collect();
            Json(entries).into_response()
        }
        Err(err) => map_store_error(err, false),
    }
}

async fn get_object(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(key): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !caller.can_read(&key) {
        return StatusCode::FORBIDDEN.into_response();
    }

    let if_none_match = match parse_optional_tag_header(&headers, IF_NONE_MATCH) {
        Ok(h) => h,
        Err(resp) => return resp,
    };

    match state.store.get(&key).await {
        Ok(Some((bytes, etag))) => {
            let etag_hdr = etag_header_value(&etag);
            if let Some(inm) = if_none_match
                && inm.matches_get_if_none_match(&etag)
            {
                return (StatusCode::NOT_MODIFIED, [(ETAG, etag_hdr)]).into_response();
            }
            (StatusCode::OK, [(ETAG, etag_hdr)], bytes).into_response()
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(err) => map_store_error(err, true),
    }
}

async fn put_object(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(key): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !caller.can_write(&key) {
        return StatusCode::FORBIDDEN.into_response();
    }

    let if_match = match parse_optional_tag_header(&headers, IF_MATCH) {
        Ok(h) => h,
        Err(resp) => return resp,
    };
    let if_none_match = match parse_optional_tag_header(&headers, IF_NONE_MATCH) {
        Ok(h) => h,
        Err(resp) => return resp,
    };

    let precondition = match (if_match, if_none_match) {
        (Some(im), None) => im.into_if_match_precondition(),
        (None, Some(EntityTagHeader::Any)) => Precondition::IfNoneMatchAny,
        (None, Some(EntityTagHeader::Tags(_))) => {
            return (
                StatusCode::BAD_REQUEST,
                "PUT only supports If-None-Match: *",
            )
                .into_response();
        }
        (Some(_), Some(_)) => {
            return (
                StatusCode::BAD_REQUEST,
                "cannot specify both If-Match and If-None-Match",
            )
                .into_response();
        }
        (None, None) => Precondition::None,
    };

    let existed_before = match &precondition {
        Precondition::IfNoneMatchAny => false,
        Precondition::IfMatch(_) => true,
        Precondition::None => matches!(state.store.get(&key).await, Ok(Some(_))),
    };

    match state.store.put(&key, &body, precondition).await {
        Ok(etag) => {
            let status = if existed_before {
                StatusCode::OK
            } else {
                StatusCode::CREATED
            };
            (status, [(ETAG, etag_header_value(&etag))]).into_response()
        }
        Err(err) => map_store_error(err, caller.can_read(&key)),
    }
}

async fn delete_object(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(key): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !caller.can_write(&key) {
        return StatusCode::FORBIDDEN.into_response();
    }

    let if_match = match parse_optional_tag_header(&headers, IF_MATCH) {
        Ok(h) => h,
        Err(resp) => return resp,
    };
    let precondition = match if_match {
        Some(im) => im.into_if_match_precondition(),
        None => Precondition::None,
    };

    match state.store.delete(&key, precondition).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => map_store_error(err, caller.can_read(&key)),
    }
}

#[derive(Debug, Deserialize)]
struct PostOpQuery {
    op: String,
}

#[derive(Debug, Deserialize)]
struct StrReplaceRequest {
    old: String,
    new: String,
    #[serde(default)]
    if_match: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RestoreRequest {
    etag: String,
}

#[derive(Debug, Serialize)]
struct EtagResponse {
    etag: Etag,
}

#[derive(Debug, Serialize)]
struct MatchConflictResponse {
    count: usize,
    etag: Etag,
    content: String,
}

async fn post_object_op(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(key): Path<String>,
    Query(query): Query<PostOpQuery>,
    body: Bytes,
) -> Response {
    if !caller.can_write(&key) {
        return StatusCode::FORBIDDEN.into_response();
    }

    match query.op.as_str() {
        "str_replace" => {
            let req: StrReplaceRequest = match serde_json::from_slice(&body) {
                Ok(r) => r,
                Err(e) => {
                    return (StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")).into_response();
                }
            };
            let if_match = match req.if_match {
                Some(raw) => match Etag::parse_quoted(&raw) {
                    Ok(e) => Some(e),
                    Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
                },
                None => None,
            };

            match state
                .store
                .str_replace(&key, &req.old, &req.new, if_match)
                .await
            {
                Ok(etag) => (
                    StatusCode::OK,
                    [(ETAG, etag_header_value(&etag))],
                    Json(EtagResponse { etag }),
                )
                    .into_response(),
                Err(StoreError::Match {
                    count,
                    current: (bytes, etag),
                }) => {
                    if caller.can_read(&key) {
                        let content = String::from_utf8_lossy(&bytes).into_owned();
                        (
                            StatusCode::CONFLICT,
                            [(ETAG, etag_header_value(&etag))],
                            Json(MatchConflictResponse {
                                count,
                                etag,
                                content,
                            }),
                        )
                            .into_response()
                    } else {
                        StatusCode::CONFLICT.into_response()
                    }
                }
                Err(err) => map_store_error(err, caller.can_read(&key)),
            }
        }
        "restore" => {
            let req: RestoreRequest = match serde_json::from_slice(&body) {
                Ok(r) => r,
                Err(e) => {
                    return (StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")).into_response();
                }
            };
            let target = match Etag::parse_quoted(&req.etag) {
                Ok(e) => e,
                Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
            };
            match state.store.restore(&key, &target).await {
                Ok(etag) => (
                    StatusCode::OK,
                    [(ETAG, etag_header_value(&etag))],
                    Json(EtagResponse { etag }),
                )
                    .into_response(),
                Err(err) => map_store_error(err, caller.can_read(&key)),
            }
        }
        other => (StatusCode::BAD_REQUEST, format!("unknown op: '{other}'")).into_response(),
    }
}

#[derive(Debug, Serialize)]
struct AppendLogResponse {
    key: String,
    etag: Etag,
}

async fn append_log_root(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    body: Bytes,
) -> Response {
    append_log_inner(state, caller, "", body).await
}

async fn append_log(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(prefix): Path<String>,
    body: Bytes,
) -> Response {
    append_log_inner(state, caller, &prefix, body).await
}

async fn append_log_inner(state: AppState, caller: Caller, prefix: &str, body: Bytes) -> Response {
    let dir = prefix.strip_suffix('/').unwrap_or(prefix);
    let perm_target = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    if !caller.can_write(&perm_target) {
        return StatusCode::FORBIDDEN.into_response();
    }

    match state.store.append_log(dir, &body).await {
        Ok((key, etag)) => (
            StatusCode::CREATED,
            [(ETAG, etag_header_value(&etag))],
            Json(AppendLogResponse { key, etag }),
        )
            .into_response(),
        Err(err) => map_store_error(err, caller.can_read(&perm_target)),
    }
}

async fn get_history(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(key): Path<String>,
) -> Response {
    if !caller.can_read(&key) {
        return StatusCode::FORBIDDEN.into_response();
    }

    match state.store.history(&key).await {
        Ok(entries) => Json(entries).into_response(),
        Err(err) => map_store_error(err, true),
    }
}

fn parse_optional_tag_header(
    headers: &HeaderMap,
    name: axum::http::HeaderName,
) -> Result<Option<EntityTagHeader>, Response> {
    let Some(val) = headers.get(&name) else {
        return Ok(None);
    };
    let s = val.to_str().map_err(|_| {
        (StatusCode::BAD_REQUEST, format!("non-ASCII header: {name}")).into_response()
    })?;
    parse_entity_tag_header(s)
        .map(Some)
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg).into_response())
}

fn etag_header_value(etag: &Etag) -> HeaderValue {
    HeaderValue::from_str(&etag.quoted()).expect("quoted hex ETag is valid ASCII header value")
}

fn map_store_error(err: StoreError, can_read: bool) -> Response {
    match err {
        StoreError::Precondition {
            current: Some((bytes, etag)),
        } if can_read => (
            StatusCode::PRECONDITION_FAILED,
            [(ETAG, etag_header_value(&etag))],
            bytes,
        )
            .into_response(),
        StoreError::Precondition { .. } => StatusCode::PRECONDITION_FAILED.into_response(),
        StoreError::Frontmatter(msg) => (StatusCode::UNPROCESSABLE_ENTITY, msg).into_response(),
        StoreError::InvalidKey(msg) | StoreError::InvalidEtag(msg) => {
            (StatusCode::BAD_REQUEST, msg).into_response()
        }
        StoreError::KeyConflict(msg) => (StatusCode::CONFLICT, msg).into_response(),
        StoreError::InvalidUtf8(e) => {
            (StatusCode::UNPROCESSABLE_ENTITY, e.to_string()).into_response()
        }
        StoreError::NotFound(msg) => (StatusCode::NOT_FOUND, msg).into_response(),
        StoreError::Match { .. } => StatusCode::CONFLICT.into_response(),
        StoreError::Locked(p) => (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("store locked: {}", p.display()),
        )
            .into_response(),
        StoreError::Corrupt(msg) => (StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
        StoreError::Io(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}
