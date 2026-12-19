use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::store::StoreError;

/// Content hash (bare 64-character lowercase BLAKE3 hex string).
///
/// The HTTP layer wraps this in quotes via [`Etag::quoted`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Etag(String);

impl Etag {
    /// Compute the BLAKE3 ETag of `bytes`.
    #[must_use]
    pub fn of_bytes(bytes: &[u8]) -> Self {
        Self(blake3::hash(bytes).to_hex().to_string())
    }

    /// Parse a bare 64-character hex string into an [`Etag`].
    pub fn from_hex(s: impl AsRef<str>) -> Result<Self, StoreError> {
        let s = s.as_ref().trim();
        if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(StoreError::InvalidEtag(s.to_owned()));
        }
        Ok(Self(s.to_ascii_lowercase()))
    }

    /// Parse an ETag that may optionally be wrapped in double quotes (`"..."`).
    pub fn parse_quoted(s: &str) -> Result<Self, StoreError> {
        let trimmed = s.trim();
        let inner = trimmed
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(trimmed);
        Self::from_hex(inner)
    }

    /// Return the bare lowercase hex string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Return the HTTP strong ETag representation (`"<hex>"`).
    #[must_use]
    pub fn quoted(&self) -> String {
        format!("\"{}\"", self.0)
    }

    /// First 2 hex chars used as the object shard directory.
    pub(crate) fn shard_prefix(&self) -> &str {
        &self.0[..2]
    }

    /// Remaining 62 hex chars used as the object filename.
    pub(crate) fn shard_rest(&self) -> &str {
        &self.0[2..]
    }
}

impl fmt::Display for Etag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Target set for an `If-Match` precondition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IfMatch {
    /// Matches any existing object (`If-Match: *`).
    Any,
    /// Matches if the current object's ETag is in this list.
    Etags(Vec<Etag>),
}

/// Conditional write/delete precondition (S3/HTTP semantics).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Precondition {
    /// Unconditional operation.
    #[default]
    None,
    /// Require the key to exist (and optionally match one of the given ETags).
    IfMatch(IfMatch),
    /// Require the key to be absent (`If-None-Match: *`, create-if-absent).
    IfNoneMatchAny,
}

impl Precondition {
    /// Convenience constructor for matching a single ETag.
    #[must_use]
    pub fn if_match(etag: Etag) -> Self {
        Self::IfMatch(IfMatch::Etags(vec![etag]))
    }

    /// Convenience constructor for `If-Match: *`.
    #[must_use]
    pub fn if_match_any() -> Self {
        Self::IfMatch(IfMatch::Any)
    }

    /// Convenience constructor for `If-None-Match: *`.
    #[must_use]
    pub fn if_none_match_any() -> Self {
        Self::IfNoneMatchAny
    }

    /// Check whether this precondition is satisfied given the current ETag (if any).
    pub(crate) fn is_satisfied(&self, current: Option<&Etag>) -> bool {
        match self {
            Self::None => true,
            Self::IfMatch(IfMatch::Any) => current.is_some(),
            Self::IfMatch(IfMatch::Etags(etags)) => {
                current.is_some_and(|cur| etags.iter().any(|e| e == cur))
            }
            Self::IfNoneMatchAny => current.is_none(),
        }
    }
}

/// Metadata entry returned by [`crate::store::Store::list`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub key: String,
    pub etag: Etag,
    pub updated_at: DateTime<Utc>,
    pub frontmatter: Map<String, Value>,
}

/// Single entry from a key's reflog (`reflog/<key>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReflogEntry {
    pub seq: u64,
    /// `None` represents a tombstone (`-`, i.e., a delete).
    pub etag: Option<Etag>,
    pub at: DateTime<Utc>,
}

/// Mutation kind recorded in `events.log`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventOp {
    Put,
    Delete,
}

/// Append-only event record stored in `events.log`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,
    pub key: String,
    pub etag: Option<Etag>,
    pub op: EventOp,
    pub at: DateTime<Utc>,
}
