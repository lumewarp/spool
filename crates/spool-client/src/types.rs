use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Document content paired with its bare 64-char BLAKE3 hex ETag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Doc {
    pub content: String,
    pub etag: String,
}

/// Conditional write precondition.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Precondition {
    /// Unconditional write.
    #[default]
    None,
    /// Require the current object to match this ETag (`If-Match: "<etag>"`, or `If-Match: *`).
    IfMatch(String),
    /// Require the key to be absent (`If-None-Match: *`).
    IfAbsent,
}

/// Metadata entry returned by [`crate::Client::list`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub key: String,
    pub etag: String,
    pub updated_at: String,
    #[serde(default)]
    pub frontmatter: Map<String, Value>,
}

/// Single revision entry returned by [`crate::Client::history`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub seq: u64,
    /// `None` represents a tombstone (delete).
    pub etag: Option<String>,
    pub at: String,
}

/// Mutation kind recorded in `spool`'s event log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventOp {
    Put,
    Delete,
}

/// Event emitted by `GET /events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,
    pub key: String,
    pub etag: Option<String>,
    pub op: EventOp,
    pub at: String,
}
