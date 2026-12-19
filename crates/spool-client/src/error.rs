use crate::types::Doc;

/// Errors returned by [`crate::Client`] operations.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Conditional write or delete failed (`412 Precondition Failed`).
    ///
    /// When the object currently exists, `current` holds its latest content and ETag.
    /// When the object is absent (e.g. `If-Match` on a missing key), `current` is `None`.
    #[error("precondition failed (412)")]
    Conflict { current: Option<Doc> },

    /// `str_replace` matched 0 or more than 1 occurrences (`409 Conflict`).
    #[error("str_replace matched {count} times instead of 1 (409)")]
    Match { count: usize, current: Doc },

    /// Resource not found (`404 Not Found`).
    #[error("not found: {0}")]
    NotFound(String),

    /// Caller lacks read/write permission for the target key or prefix (`403 Forbidden`).
    #[error("forbidden (403)")]
    Forbidden,

    /// Missing or invalid bearer token (`401 Unauthorized`).
    #[error("unauthorized (401)")]
    Unauthorized,

    /// Invalid key, ETag, JSON body, or frontmatter (`400 Bad Request` or `422 Unprocessable Entity`).
    #[error("invalid request: {0}")]
    Invalid(String),

    /// Any other non-success HTTP response.
    #[error("unexpected HTTP status {status}: {body}")]
    Http { status: u16, body: String },

    /// Network, TLS, or HTTP transport error.
    #[error("transport error: {0}")]
    Transport(#[from] reqwest::Error),

    /// Response did not conform to the expected `spool` wire format.
    #[error("protocol error: {0}")]
    Protocol(String),

    /// [`crate::Client::update`] exhausted its conflict retry budget.
    #[error("update exceeded maximum retry attempts ({attempts})")]
    RetryExhausted { attempts: usize },
}

impl Error {
    /// Returns `true` if this error is likely transient and safe to retry with backoff.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Transport(_) => true,
            Self::Http { status, .. } => *status >= 500 || *status == 429,
            _ => false,
        }
    }
}
