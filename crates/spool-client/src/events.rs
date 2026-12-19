use std::collections::VecDeque;
use std::time::Duration;

use futures_util::Stream;

use crate::client::Client;
use crate::error::Error;
use crate::types::Event;

const DEFAULT_POLL_WAIT: Duration = Duration::from_secs(25);
const DEFAULT_INITIAL_BACKOFF: Duration = Duration::from_millis(200);
const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Long-polling event stream over `GET /events?prefix=&since=&wait=`.
///
/// Yields events in `seq` order with at-least-once delivery semantics:
/// - Transient errors ([`Error::is_retryable`], such as network failures or `5xx`) are retried
///   forever with exponential backoff without advancing the cursor.
/// - Non-retryable errors (such as `401 Unauthorized` or `403 Forbidden`) are surfaced to the
///   caller.
/// - The caller is responsible for persisting `event.seq` (or [`EventStream::cursor`]) across
///   restarts.
#[derive(Debug)]
pub struct EventStream {
    client: Client,
    prefix: String,
    cursor: Option<u64>,
    wait: Duration,
    initial_backoff: Duration,
    max_backoff: Duration,
    pending: VecDeque<Event>,
}

impl EventStream {
    pub(crate) fn new(client: Client, prefix: String, start_cursor: Option<u64>) -> Self {
        Self {
            client,
            prefix,
            cursor: start_cursor,
            wait: DEFAULT_POLL_WAIT,
            initial_backoff: DEFAULT_INITIAL_BACKOFF,
            max_backoff: DEFAULT_MAX_BACKOFF,
            pending: VecDeque::new(),
        }
    }

    /// Override the per-request long-poll wait duration (server clamps to `0..=60s`).
    #[must_use]
    pub fn with_wait(mut self, wait: Duration) -> Self {
        self.wait = wait;
        self
    }

    /// Override the exponential backoff bounds used on transient errors.
    #[must_use]
    pub fn with_backoff(mut self, initial: Duration, max: Duration) -> Self {
        self.initial_backoff = initial;
        self.max_backoff = max.max(initial);
        self
    }

    /// Return the latest cursor seen so far (the last yielded event's `seq`, or the server's tip
    /// cursor from the last empty poll).
    #[must_use]
    pub fn cursor(&self) -> Option<u64> {
        self.cursor
    }

    /// Await the next event matching the stream's prefix.
    pub async fn next(&mut self) -> Result<Event, Error> {
        if let Some(ev) = self.pending.pop_front() {
            self.cursor = Some(self.cursor.map_or(ev.seq, |c| c.max(ev.seq)));
            return Ok(ev);
        }

        let mut backoff = self.initial_backoff;

        loop {
            match self
                .client
                .events_poll(&self.prefix, self.cursor, self.wait)
                .await
            {
                Ok((mut events, next_cursor)) => {
                    backoff = self.initial_backoff;
                    events.sort_by_key(|e| e.seq);

                    if events.is_empty() {
                        self.cursor = Some(self.cursor.map_or(next_cursor, |c| c.max(next_cursor)));
                        continue;
                    }

                    self.pending.extend(events);
                    if let Some(ev) = self.pending.pop_front() {
                        self.cursor = Some(self.cursor.map_or(ev.seq, |c| c.max(ev.seq)));
                        return Ok(ev);
                    }
                }
                Err(err) if err.is_retryable() => {
                    tokio::time::sleep(backoff).await;
                    backoff = backoff.saturating_mul(2).min(self.max_backoff);
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Convert this `EventStream` into a [`futures_util::Stream`].
    pub fn into_stream(self) -> impl Stream<Item = Result<Event, Error>> {
        futures_util::stream::unfold(self, |mut stream| async move {
            let item = stream.next().await;
            Some((item, stream))
        })
    }
}
