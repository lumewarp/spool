//! Content-addressed document store with S3-like conditional write semantics.
//!
//! All mutating and I/O operations on [`Store`] are `async` and offload blocking
//! filesystem work via `tokio::task::spawn_blocking`. Writes are serialized by a
//! store-wide async mutex so precondition checks, ref/reflog updates, and
//! `events.log` sequence numbers are strictly linearizable.

mod error;
mod frontmatter;
mod io;
mod key;
mod types;

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use tokio::sync::{Mutex, watch};
use ulid::Ulid;

pub use error::StoreError;
pub use frontmatter::parse_frontmatter;
pub use key::{MAX_KEY_LEN, validate_key};
pub use types::{Entry, Etag, Event, EventOp, IfMatch, Precondition, ReflogEntry};

const TOMBSTONE: &str = "-";

#[derive(Debug, Clone)]
struct IndexEntry {
    etag: Etag,
    updated_at: DateTime<Utc>,
    frontmatter: Map<String, Value>,
}

struct WriteState {
    tip_seq: u64,
}

struct StoreInner {
    root: PathBuf,
    /// Held open for the lifetime of `Store` to maintain the exclusive advisory lock.
    _lock_file: File,
    write_lock: Arc<Mutex<WriteState>>,
    index: RwLock<BTreeMap<String, IndexEntry>>,
    watch_tx: watch::Sender<u64>,
}

/// Content-addressed document store backed by a local directory.
///
/// Cloning a `Store` is cheap and shares the underlying lock, index, and
/// subscriber channel.
#[derive(Clone)]
pub struct Store {
    inner: Arc<StoreInner>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("root", &self.inner.root)
            .field("tip_seq", &self.tip_seq())
            .finish()
    }
}

impl Store {
    /// Open (or initialize) a store at `dir`.
    ///
    /// Acquires an exclusive advisory lock on `<dir>/LOCK` (failing with
    /// [`StoreError::Locked`] if already held), rebuilds the in-memory index
    /// from `refs/`, and recovers the tip sequence number from `events.log`.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, StoreError> {
        let root = dir.as_ref().to_path_buf();
        fs::create_dir_all(root.join("objects"))?;
        fs::create_dir_all(root.join("refs"))?;
        fs::create_dir_all(root.join("reflog"))?;

        let lock_path = root.join("LOCK");
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;

        match lock_file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(StoreError::Locked(lock_path)),
            Err(TryLockError::Error(e)) => return Err(StoreError::Io(e)),
        }

        let index = rebuild_index(&root)?;
        let tip_seq = recover_events_log(&root.join("events.log"))?;
        let (watch_tx, _watch_rx) = watch::channel(tip_seq);

        Ok(Self {
            inner: Arc::new(StoreInner {
                root,
                _lock_file: lock_file,
                write_lock: Arc::new(Mutex::new(WriteState { tip_seq })),
                index: RwLock::new(index),
                watch_tx,
            }),
        })
    }

    /// Return the root directory path of this store.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.inner.root
    }

    /// Return the latest event sequence number (0 if no events yet).
    #[must_use]
    pub fn tip_seq(&self) -> u64 {
        *self.inner.watch_tx.borrow()
    }

    /// Subscribe to tip sequence updates.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.inner.watch_tx.subscribe()
    }

    /// Read the current bytes and ETag for `key`, or `None` if absent/deleted.
    pub async fn get(&self, key: &str) -> Result<Option<(Vec<u8>, Etag)>, StoreError> {
        validate_key(key)?;
        let etag = {
            let guard = self
                .inner
                .index
                .read()
                .expect("store index rwlock poisoned");
            guard.get(key).map(|e| e.etag.clone())
        };

        let Some(etag) = etag else {
            return Ok(None);
        };

        let obj_path = object_path(&self.inner.root, &etag);
        let bytes = tokio::task::spawn_blocking(move || fs::read(&obj_path))
            .await
            .map_err(|e| StoreError::Corrupt(format!("blocking task failed: {e}")))??;

        Ok(Some((bytes, etag)))
    }

    /// Write `bytes` to `key`, checking `precondition`.
    ///
    /// Overwriting with identical content is idempotent and returns `Ok(etag)`
    /// without emitting a new event or reflog entry.
    pub async fn put(
        &self,
        key: &str,
        bytes: &[u8],
        precondition: Precondition,
    ) -> Result<Etag, StoreError> {
        validate_key(key)?;
        let frontmatter = parse_frontmatter(key, bytes)?;
        let new_etag = Etag::of_bytes(bytes);

        let guard = self.inner.write_lock.clone().lock_owned().await;
        let inner = self.inner.clone();
        let key_owned = key.to_owned();
        let data = bytes.to_vec();

        tokio::task::spawn_blocking(move || {
            let mut state = guard;
            let current_etag = {
                let idx = inner.index.read().expect("store index rwlock poisoned");
                idx.get(&key_owned).map(|e| e.etag.clone())
            };

            if !precondition.is_satisfied(current_etag.as_ref()) {
                let current = load_current_opt(&inner.root, current_etag)?;
                return Err(StoreError::Precondition { current });
            }

            if current_etag.as_ref() == Some(&new_etag) {
                return Ok(new_etag);
            }

            commit_put(&inner, &mut state, &key_owned, &data, new_etag, frontmatter)
        })
        .await
        .map_err(|e| StoreError::Corrupt(format!("blocking task failed: {e}")))?
    }

    /// Delete `key` by writing a tombstone (`-`), checking `precondition`.
    ///
    /// Deleting an already-absent key with a satisfied precondition is a no-op.
    pub async fn delete(&self, key: &str, precondition: Precondition) -> Result<(), StoreError> {
        validate_key(key)?;

        let guard = self.inner.write_lock.clone().lock_owned().await;
        let inner = self.inner.clone();
        let key_owned = key.to_owned();

        tokio::task::spawn_blocking(move || {
            let mut state = guard;
            let current_etag = {
                let idx = inner.index.read().expect("store index rwlock poisoned");
                idx.get(&key_owned).map(|e| e.etag.clone())
            };

            if !precondition.is_satisfied(current_etag.as_ref()) {
                let current = load_current_opt(&inner.root, current_etag)?;
                return Err(StoreError::Precondition { current });
            }

            if current_etag.is_none() {
                return Ok(());
            }

            let now = Utc::now();
            let seq = state.tip_seq + 1;

            let ref_p = ref_path(&inner.root, &key_owned);
            io::write_atomic(&ref_p, format!("{TOMBSTONE}\n").as_bytes())?;

            append_reflog(&inner.root, &key_owned, seq, None, now)?;
            let event = Event {
                seq,
                key: key_owned.clone(),
                etag: None,
                op: EventOp::Delete,
                at: now,
            };
            append_event(&inner.root, &event)?;

            state.tip_seq = seq;
            {
                let mut idx = inner.index.write().expect("store index rwlock poisoned");
                idx.remove(&key_owned);
            }
            inner.watch_tx.send_replace(seq);
            Ok(())
        })
        .await
        .map_err(|e| StoreError::Corrupt(format!("blocking task failed: {e}")))?
    }

    /// List live entries whose keys start with `prefix`, sorted by key.
    #[must_use]
    pub fn list(&self, prefix: &str) -> Vec<Entry> {
        let idx = self
            .inner
            .index
            .read()
            .expect("store index rwlock poisoned");
        idx.iter()
            .filter(|(k, _)| k.starts_with(prefix))
            .map(|(k, v)| Entry {
                key: k.clone(),
                etag: v.etag.clone(),
                updated_at: v.updated_at,
                frontmatter: v.frontmatter.clone(),
            })
            .collect()
    }

    /// Create `key` only if it does not currently exist (`If-None-Match: *`).
    pub async fn create(&self, key: &str, bytes: &[u8]) -> Result<Etag, StoreError> {
        self.put(key, bytes, Precondition::IfNoneMatchAny).await
    }

    /// Create a new log entry `<dir_prefix>/<ULID>.md` and return `(key, etag)`.
    pub async fn append_log(
        &self,
        dir_prefix: &str,
        bytes: &[u8],
    ) -> Result<(String, Etag), StoreError> {
        let trimmed = dir_prefix.strip_suffix('/').unwrap_or(dir_prefix);
        let id = Ulid::new();
        let key = if trimmed.is_empty() {
            format!("{id}.md")
        } else {
            format!("{trimmed}/{id}.md")
        };
        let etag = self.create(&key, bytes).await?;
        Ok((key, etag))
    }

    /// Replace `old` with `new` inside `key` only if `old` occurs exactly once.
    ///
    /// If `if_match` is provided and does not match the current ETag, returns
    /// [`StoreError::Precondition`]. If `old` occurs 0 or more than 1 times,
    /// returns [`StoreError::Match`] carrying the current `(bytes, etag)`.
    pub async fn str_replace(
        &self,
        key: &str,
        old: &str,
        new: &str,
        if_match: Option<Etag>,
    ) -> Result<Etag, StoreError> {
        validate_key(key)?;

        let guard = self.inner.write_lock.clone().lock_owned().await;
        let inner = self.inner.clone();
        let key_owned = key.to_owned();
        let old_owned = old.to_owned();
        let new_owned = new.to_owned();

        tokio::task::spawn_blocking(move || {
            let mut state = guard;
            let current_etag = {
                let idx = inner.index.read().expect("store index rwlock poisoned");
                idx.get(&key_owned).map(|e| e.etag.clone())
            };

            let Some(cur_etag) = current_etag else {
                return if if_match.is_some() {
                    Err(StoreError::Precondition { current: None })
                } else {
                    Err(StoreError::NotFound(key_owned))
                };
            };

            let cur_bytes = fs::read(object_path(&inner.root, &cur_etag))?;
            if let Some(expected) = if_match
                && cur_etag != expected
            {
                return Err(StoreError::Precondition {
                    current: Some((cur_bytes, cur_etag)),
                });
            }

            let text = String::from_utf8(cur_bytes.clone())?;
            let count = if old_owned.is_empty() {
                0
            } else {
                text.matches(&old_owned).count()
            };
            if count != 1 {
                return Err(StoreError::Match {
                    count,
                    current: (cur_bytes, cur_etag),
                });
            }

            let updated = text.replacen(&old_owned, &new_owned, 1);
            let updated_bytes = updated.into_bytes();
            let frontmatter = parse_frontmatter(&key_owned, &updated_bytes)?;
            let new_etag = Etag::of_bytes(&updated_bytes);

            if new_etag == cur_etag {
                return Ok(cur_etag);
            }

            commit_put(
                &inner,
                &mut state,
                &key_owned,
                &updated_bytes,
                new_etag,
                frontmatter,
            )
        })
        .await
        .map_err(|e| StoreError::Corrupt(format!("blocking task failed: {e}")))?
    }

    /// Point `key` back to an existing content-addressed object `target`.
    pub async fn restore(&self, key: &str, target: &Etag) -> Result<Etag, StoreError> {
        validate_key(key)?;

        let guard = self.inner.write_lock.clone().lock_owned().await;
        let inner = self.inner.clone();
        let key_owned = key.to_owned();
        let target = target.clone();

        tokio::task::spawn_blocking(move || {
            let mut state = guard;
            let obj_path = object_path(&inner.root, &target);
            if !obj_path.exists() {
                return Err(StoreError::NotFound(target.to_string()));
            }

            let data = fs::read(&obj_path)?;
            let frontmatter = parse_frontmatter(&key_owned, &data)?;

            let current_etag = {
                let idx = inner.index.read().expect("store index rwlock poisoned");
                idx.get(&key_owned).map(|e| e.etag.clone())
            };
            if current_etag.as_ref() == Some(&target) {
                return Ok(target);
            }

            commit_put(&inner, &mut state, &key_owned, &data, target, frontmatter)
        })
        .await
        .map_err(|e| StoreError::Corrupt(format!("blocking task failed: {e}")))?
    }

    /// Read the reflog history for `key`.
    pub async fn history(&self, key: &str) -> Result<Vec<ReflogEntry>, StoreError> {
        validate_key(key)?;
        let path = reflog_path(&self.inner.root, key);
        tokio::task::spawn_blocking(move || read_reflog_file(&path))
            .await
            .map_err(|e| StoreError::Corrupt(format!("blocking task failed: {e}")))?
    }

    /// Return all events with `event.seq > seq` whose key starts with `prefix`.
    pub async fn events_after(&self, seq: u64, prefix: &str) -> Result<Vec<Event>, StoreError> {
        let path = self.inner.root.join("events.log");
        let prefix = prefix.to_owned();
        tokio::task::spawn_blocking(move || {
            let events = read_events_file(&path)?;
            Ok(events
                .into_iter()
                .filter(|e| e.seq > seq && e.key.starts_with(&prefix))
                .collect())
        })
        .await
        .map_err(|e| StoreError::Corrupt(format!("blocking task failed: {e}")))?
    }
}

fn commit_put(
    inner: &StoreInner,
    state: &mut WriteState,
    key: &str,
    data: &[u8],
    etag: Etag,
    frontmatter: Map<String, Value>,
) -> Result<Etag, StoreError> {
    let obj_path = object_path(&inner.root, &etag);
    if !obj_path.exists() {
        io::write_atomic(&obj_path, data)?;
    }

    let ref_p = ref_path(&inner.root, key);
    io::write_atomic(&ref_p, format!("{etag}\n").as_bytes())?;

    let now = Utc::now();
    let seq = state.tip_seq + 1;

    append_reflog(&inner.root, key, seq, Some(&etag), now)?;
    let event = Event {
        seq,
        key: key.to_owned(),
        etag: Some(etag.clone()),
        op: EventOp::Put,
        at: now,
    };
    append_event(&inner.root, &event)?;

    state.tip_seq = seq;
    {
        let mut idx = inner.index.write().expect("store index rwlock poisoned");
        idx.insert(
            key.to_owned(),
            IndexEntry {
                etag: etag.clone(),
                updated_at: now,
                frontmatter,
            },
        );
    }
    inner.watch_tx.send_replace(seq);
    Ok(etag)
}

fn load_current_opt(
    root: &Path,
    etag: Option<Etag>,
) -> Result<Option<(Vec<u8>, Etag)>, StoreError> {
    let Some(etag) = etag else {
        return Ok(None);
    };
    let bytes = fs::read(object_path(root, &etag))?;
    Ok(Some((bytes, etag)))
}

fn object_path(root: &Path, etag: &Etag) -> PathBuf {
    root.join("objects")
        .join(etag.shard_prefix())
        .join(etag.shard_rest())
}

fn ref_path(root: &Path, key: &str) -> PathBuf {
    root.join("refs").join(key)
}

fn reflog_path(root: &Path, key: &str) -> PathBuf {
    root.join("reflog").join(key)
}

fn append_reflog(
    root: &Path,
    key: &str,
    seq: u64,
    etag: Option<&Etag>,
    at: DateTime<Utc>,
) -> Result<(), StoreError> {
    let hash_field = etag.map_or(TOMBSTONE, Etag::as_str);
    let line = format!("{seq} {hash_field} {}\n", at.to_rfc3339());
    io::append_line(&reflog_path(root, key), line.as_bytes())
}

fn append_event(root: &Path, event: &Event) -> Result<(), StoreError> {
    let mut line = serde_json::to_string(event)
        .map_err(|e| StoreError::Corrupt(format!("failed to serialize event: {e}")))?;
    line.push('\n');
    io::append_line(&root.join("events.log"), line.as_bytes())
}

fn read_reflog_file(path: &Path) -> Result<Vec<ReflogEntry>, StoreError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let content = fs::read_to_string(path)?;
    let mut entries = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let seq_str = parts
            .next()
            .ok_or_else(|| StoreError::Corrupt(format!("malformed reflog line: {trimmed}")))?;
        let hash_str = parts
            .next()
            .ok_or_else(|| StoreError::Corrupt(format!("malformed reflog line: {trimmed}")))?;
        let at_str = parts
            .next()
            .ok_or_else(|| StoreError::Corrupt(format!("malformed reflog line: {trimmed}")))?;

        let seq: u64 = seq_str
            .parse()
            .map_err(|e| StoreError::Corrupt(format!("invalid reflog seq '{seq_str}': {e}")))?;
        let etag = if hash_str == TOMBSTONE {
            None
        } else {
            Some(Etag::from_hex(hash_str)?)
        };
        let at = DateTime::parse_from_rfc3339(at_str)
            .map_err(|e| StoreError::Corrupt(format!("invalid reflog timestamp '{at_str}': {e}")))?
            .with_timezone(&Utc);

        entries.push(ReflogEntry { seq, etag, at });
    }
    Ok(entries)
}

/// Recover `events.log` on startup: parse valid events, tolerate a truncated
/// last line by truncating the file back to the end of the last valid line,
/// and return the tip sequence number.
fn recover_events_log(path: &Path) -> Result<u64, StoreError> {
    if !path.exists() {
        return Ok(0);
    }
    let raw = fs::read(path)?;
    if raw.is_empty() {
        return Ok(0);
    }

    let (events, valid_end) = parse_events_bytes(&raw)?;
    if valid_end < raw.len() {
        let f = OpenOptions::new().write(true).open(path)?;
        f.set_len(valid_end as u64)?;
        f.sync_all()?;
    }

    Ok(events.iter().map(|e| e.seq).max().unwrap_or(0))
}

fn read_events_file(path: &Path) -> Result<Vec<Event>, StoreError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read(path)?;
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let (events, _) = parse_events_bytes(&raw)?;
    Ok(events)
}

/// Parse JSONL event records from `raw`, tolerating a truncated final line.
/// Returns `(events, valid_end_byte_offset)` where `valid_end_byte_offset` is
/// the byte offset immediately after the last valid line (including its `\n`
/// if present).
fn parse_events_bytes(raw: &[u8]) -> Result<(Vec<Event>, usize), StoreError> {
    let mut events = Vec::new();
    let mut offset = 0usize;
    let mut valid_end = 0usize;
    let mut line_no = 0usize;

    while offset < raw.len() {
        line_no += 1;
        let remaining = &raw[offset..];
        let (line, next_offset, has_newline) = match remaining.iter().position(|&b| b == b'\n') {
            Some(pos) => (&remaining[..pos], offset + pos + 1, true),
            None => (remaining, raw.len(), false),
        };

        let is_last = next_offset == raw.len()
            || raw[next_offset..].iter().all(|&b| b == b'\n' || b == b'\r');

        let trimmed = if let Some(stripped) = line.strip_suffix(b"\r") {
            stripped
        } else {
            line
        };

        if trimmed.is_empty() {
            offset = next_offset;
            if has_newline {
                valid_end = next_offset;
            }
            continue;
        }

        match serde_json::from_slice::<Event>(trimmed) {
            Ok(ev) => {
                events.push(ev);
                valid_end = next_offset;
                offset = next_offset;
            }
            Err(_) if is_last => {
                // Tolerate a truncated/partial final line.
                break;
            }
            Err(e) => {
                return Err(StoreError::Corrupt(format!(
                    "corrupt event at line {line_no}: {e}"
                )));
            }
        }
    }

    Ok((events, valid_end))
}

fn rebuild_index(root: &Path) -> Result<BTreeMap<String, IndexEntry>, StoreError> {
    let refs_root = root.join("refs");
    let mut index = BTreeMap::new();
    walk_refs(root, &refs_root, &refs_root, &mut index)?;
    Ok(index)
}

fn walk_refs(
    root: &Path,
    refs_root: &Path,
    dir: &Path,
    index: &mut BTreeMap<String, IndexEntry>,
) -> Result<(), StoreError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_name = entry.file_name();
        if let Some(name) = file_name.to_str()
            && name.starts_with(".tmp.")
        {
            continue;
        }

        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            walk_refs(root, refs_root, &path, index)?;
        } else if file_type.is_file() {
            let rel = path
                .strip_prefix(refs_root)
                .map_err(|e| StoreError::Corrupt(format!("ref path outside refs/: {e}")))?;
            let key = rel
                .iter()
                .map(|c| {
                    c.to_str().ok_or_else(|| {
                        StoreError::Corrupt(format!("non-UTF-8 ref path: {}", rel.display()))
                    })
                })
                .collect::<Result<Vec<_>, _>>()?
                .join("/");

            let content = fs::read_to_string(&path)?;
            let trimmed = content.trim();
            if trimmed == TOMBSTONE {
                continue;
            }
            let etag = Etag::from_hex(trimmed)?;
            let obj_bytes = fs::read(object_path(root, &etag))?;
            let frontmatter = parse_frontmatter(&key, &obj_bytes)?;

            let updated_at = match read_reflog_file(&reflog_path(root, &key)) {
                Ok(entries) if !entries.is_empty() => entries.last().unwrap().at,
                _ => {
                    let meta = fs::metadata(&path)?;
                    DateTime::<Utc>::from(meta.modified()?)
                }
            };

            index.insert(
                key,
                IndexEntry {
                    etag,
                    updated_at,
                    frontmatter,
                },
            );
        }
    }
    Ok(())
}
