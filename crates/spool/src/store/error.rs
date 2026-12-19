use std::path::PathBuf;

use thiserror::Error;

use crate::store::Etag;

/// Errors returned by [`crate::store::Store`] operations.
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("invalid key: {0}")]
    InvalidKey(String),

    #[error("key conflict: {0}")]
    KeyConflict(String),

    #[error("invalid etag: {0}")]
    InvalidEtag(String),

    #[error("invalid frontmatter: {0}")]
    Frontmatter(String),

    #[error("store directory is already locked: {0}")]
    Locked(PathBuf),

    #[error("precondition failed")]
    Precondition {
        /// Current `(bytes, etag)` at the key, or `None` if absent.
        current: Option<(Vec<u8>, Etag)>,
    },

    #[error("expected exactly 1 match for replacement, found {count}")]
    Match {
        count: usize,
        /// Current `(bytes, etag)` at the key so callers can retry in one turn.
        current: (Vec<u8>, Etag),
    },

    #[error("not found: {0}")]
    NotFound(String),

    #[error("content is not valid UTF-8: {0}")]
    InvalidUtf8(#[from] std::string::FromUtf8Error),

    #[error("corrupt store data: {0}")]
    Corrupt(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
