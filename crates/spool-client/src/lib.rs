//! Typed REST and event-stream client for `spool`.

mod client;
mod error;
mod events;
mod types;

pub use crate::client::Client;
pub use crate::error::Error;
pub use crate::events::EventStream;
pub use crate::types::{Doc, Entry, Event, EventOp, HistoryEntry, Precondition};
