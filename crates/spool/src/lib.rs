//! Content-addressed document store with S3-like semantics.

pub mod auth;
pub mod config;
pub mod http;
pub mod mcp;
pub mod store;

pub use store::{
    Entry, Etag, Event, EventOp, IfMatch, Precondition, ReflogEntry, Store, StoreError,
};
