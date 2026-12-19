//! Content-addressed document store with S3-like conditional write semantics.
//!
//! All mutating and I/O operations on [`Store`] are `async` and offload blocking
//! filesystem work via `tokio::task::spawn_blocking`. Writes are serialized by a
//! store-wide async mutex so precondition checks, ref/reflog updates, and
//! `events.log` sequence numbers are strictly linearizable.
//!
//! ## Durability & crash recovery
//!
//! Every mutation commits in a strict order:
//! 1. Write & fsync the content-addressed object under `objects/` (for puts).
//! 2. Append & fsync the event record (terminated by `\n`) to `events.log`.
//!    This is the commit point: once synced, `seq` is permanently consumed.
//! 3. Atomically write & fsync `refs/<key>` (via `<root>/tmp/`).
//! 4. Append & fsync `reflog/<key>`.
//! 5. Notify watchers.
//!
//! If an error occurs during or after step 2, the in-memory [`Store`] is marked
//! poisoned and rejects subsequent operations with [`StoreError::Corrupt`] until
//! reopened. On [`Store::open`], `events.log` is recovered (valid unterminated
//! final records have `\n` appended; invalid/partial tails are truncated back to
//! the last `\n`), and `refs/` and `reflog/` are reconciled from `events.log`.

mod error;
mod frontmatter;
mod io;
mod key;
mod types;

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use tokio::sync::{Mutex, watch};
use ulid::Ulid;

pub use error::StoreError;
pub use frontmatter::parse_frontmatter;
pub use key::{MAX_KEY_LEN, MAX_SEGMENT_LEN, validate_key};
pub use types::{Entry, Etag, Event, EventOp, IfMatch, Precondition, ReflogEntry};

const TOMBSTONE: &str = "-";

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailPoint {
    /// Fail right after writing the object (before appending to `events.log`).
    ObjectWrite,
    /// Fail right after appending to `events.log` (before updating `refs/`).
    EventAppend,
    /// Fail right after updating `refs/` (before appending to `reflog/`).
    RefWrite,
    /// Fail right after appending to `reflog/` (before notifying watchers).
    ReflogAppend,
}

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
    /// Set if a commit fails during or after appending to `events.log`.
    poisoned: AtomicBool,
    #[cfg(test)]
    fail_at: std::sync::Mutex<Option<FailPoint>>,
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
    /// [`StoreError::Locked`] if already held), recovers `events.log`,
    /// reconciles `refs/` and `reflog/` from `events.log`, and rebuilds the
    /// in-memory index.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, StoreError> {
        let root = dir.as_ref().to_path_buf();
        fs::create_dir_all(root.join("objects"))?;
        fs::create_dir_all(root.join("refs"))?;
        fs::create_dir_all(root.join("reflog"))?;
        fs::create_dir_all(tmp_dir(&root))?;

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

        cleanup_tmp_dir(&tmp_dir(&root))?;

        let events = recover_events_log(&root.join("events.log"))?;
        reconcile_from_events(&root, &events)?;
        let index = rebuild_index(&root)?;
        let tip_seq = events.iter().map(|e| e.seq).max().unwrap_or(0);
        let (watch_tx, _watch_rx) = watch::channel(tip_seq);

        Ok(Self {
            inner: Arc::new(StoreInner {
                root,
                _lock_file: lock_file,
                write_lock: Arc::new(Mutex::new(WriteState { tip_seq })),
                index: RwLock::new(index),
                watch_tx,
                poisoned: AtomicBool::new(false),
                #[cfg(test)]
                fail_at: std::sync::Mutex::new(None),
            }),
        })
    }

    #[cfg(test)]
    fn set_fail_point(&self, fp: Option<FailPoint>) {
        *self.inner.fail_at.lock().expect("fail_at mutex poisoned") = fp;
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
        check_poisoned(&self.inner)?;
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
        check_poisoned(&self.inner)?;
        validate_key(key)?;
        let frontmatter = parse_frontmatter(key, bytes)?;
        let new_etag = Etag::of_bytes(bytes);

        let guard = self.inner.write_lock.clone().lock_owned().await;
        let inner = self.inner.clone();
        let key_owned = key.to_owned();
        let data = bytes.to_vec();

        tokio::task::spawn_blocking(move || {
            let mut state = guard;
            check_poisoned(&inner)?;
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
        check_poisoned(&self.inner)?;
        validate_key(key)?;

        let guard = self.inner.write_lock.clone().lock_owned().await;
        let inner = self.inner.clone();
        let key_owned = key.to_owned();

        tokio::task::spawn_blocking(move || {
            let mut state = guard;
            check_poisoned(&inner)?;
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

            commit_delete(&inner, &mut state, &key_owned)
        })
        .await
        .map_err(|e| StoreError::Corrupt(format!("blocking task failed: {e}")))?
    }

    /// List live entries whose keys start with `prefix`, sorted by key.
    pub fn list(&self, prefix: &str) -> Result<Vec<Entry>, StoreError> {
        check_poisoned(&self.inner)?;
        let idx = self
            .inner
            .index
            .read()
            .expect("store index rwlock poisoned");
        Ok(idx
            .iter()
            .filter(|(k, _)| k.starts_with(prefix))
            .map(|(k, v)| Entry {
                key: k.clone(),
                etag: v.etag.clone(),
                updated_at: v.updated_at,
                frontmatter: v.frontmatter.clone(),
            })
            .collect())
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
        check_poisoned(&self.inner)?;
        validate_key(key)?;

        let guard = self.inner.write_lock.clone().lock_owned().await;
        let inner = self.inner.clone();
        let key_owned = key.to_owned();
        let old_owned = old.to_owned();
        let new_owned = new.to_owned();

        tokio::task::spawn_blocking(move || {
            let mut state = guard;
            check_poisoned(&inner)?;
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
        check_poisoned(&self.inner)?;
        validate_key(key)?;

        let guard = self.inner.write_lock.clone().lock_owned().await;
        let inner = self.inner.clone();
        let key_owned = key.to_owned();
        let target = target.clone();

        tokio::task::spawn_blocking(move || {
            let mut state = guard;
            check_poisoned(&inner)?;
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
        check_poisoned(&self.inner)?;
        validate_key(key)?;
        let path = reflog_path(&self.inner.root, key);
        tokio::task::spawn_blocking(move || read_reflog_file(&path))
            .await
            .map_err(|e| StoreError::Corrupt(format!("blocking task failed: {e}")))?
    }

    /// Return all events with `event.seq > seq` whose key starts with `prefix`.
    pub async fn events_after(&self, seq: u64, prefix: &str) -> Result<Vec<Event>, StoreError> {
        check_poisoned(&self.inner)?;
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

fn check_poisoned(inner: &StoreInner) -> Result<(), StoreError> {
    if inner.poisoned.load(Ordering::Acquire) {
        return Err(StoreError::Corrupt(
            "store is poisoned after an incomplete commit; reopen to recover".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
fn check_fail_point(inner: &StoreInner, point: FailPoint) -> Result<(), StoreError> {
    let mut guard = inner.fail_at.lock().expect("fail_at mutex poisoned");
    if *guard == Some(point) {
        *guard = None;
        return Err(StoreError::Io(std::io::Error::other(format!(
            "injected failure at {point:?}"
        ))));
    }
    Ok(())
}

fn check_key_conflict(root: &Path, key: &str) -> Result<(), StoreError> {
    for base in [root.join("refs"), root.join("reflog")] {
        if base.join(key).is_dir() {
            return Err(StoreError::KeyConflict(format!(
                "key '{key}' conflicts with existing child keys"
            )));
        }
        for (idx, _) in key.match_indices('/') {
            let ancestor = &key[..idx];
            let anc_path = base.join(ancestor);
            if anc_path.exists() && !anc_path.is_dir() {
                return Err(StoreError::KeyConflict(format!(
                    "key '{key}' conflicts with existing key '{ancestor}'"
                )));
            }
        }
    }
    Ok(())
}

fn commit_put(
    inner: &StoreInner,
    state: &mut WriteState,
    key: &str,
    data: &[u8],
    etag: Etag,
    frontmatter: Map<String, Value>,
) -> Result<Etag, StoreError> {
    check_key_conflict(&inner.root, key)?;

    // Step 1: Write & fsync object BEFORE appending the event so events.log
    // never references a missing object.
    let tmp = tmp_dir(&inner.root);
    let obj_path = object_path(&inner.root, &etag);
    if !obj_path.exists() {
        io::write_atomic(&tmp, &obj_path, data)?;
    }

    #[cfg(test)]
    check_fail_point(inner, FailPoint::ObjectWrite)?;

    // Step 2: Append & fsync event to events.log (commit point).
    let now = Utc::now();
    let seq = state.tip_seq + 1;
    let event = Event {
        seq,
        key: key.to_owned(),
        etag: Some(etag.clone()),
        op: EventOp::Put,
        at: now,
    };
    if let Err(err) = append_event(&inner.root, &event) {
        inner.poisoned.store(true, Ordering::Release);
        return Err(err);
    }
    state.tip_seq = seq;

    #[cfg(test)]
    if let Err(err) = check_fail_point(inner, FailPoint::EventAppend) {
        inner.poisoned.store(true, Ordering::Release);
        return Err(err);
    }

    // Step 3: Atomically update refs/<key> and keep in-memory index aligned.
    let ref_p = ref_path(&inner.root, key);
    if let Err(err) = io::write_atomic(&tmp, &ref_p, format!("{etag}\n").as_bytes()) {
        inner.poisoned.store(true, Ordering::Release);
        return Err(err);
    }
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

    #[cfg(test)]
    if let Err(err) = check_fail_point(inner, FailPoint::RefWrite) {
        inner.poisoned.store(true, Ordering::Release);
        return Err(err);
    }

    // Step 4: Append reflog/<key>.
    if let Err(err) = append_reflog(&inner.root, key, seq, Some(&etag), now) {
        inner.poisoned.store(true, Ordering::Release);
        return Err(err);
    }

    #[cfg(test)]
    if let Err(err) = check_fail_point(inner, FailPoint::ReflogAppend) {
        inner.poisoned.store(true, Ordering::Release);
        return Err(err);
    }

    // Step 5: Notify subscribers.
    inner.watch_tx.send_replace(seq);
    Ok(etag)
}

fn commit_delete(inner: &StoreInner, state: &mut WriteState, key: &str) -> Result<(), StoreError> {
    let tmp = tmp_dir(&inner.root);
    let now = Utc::now();
    let seq = state.tip_seq + 1;

    // Step 2: Append & fsync delete event (commit point).
    let event = Event {
        seq,
        key: key.to_owned(),
        etag: None,
        op: EventOp::Delete,
        at: now,
    };
    if let Err(err) = append_event(&inner.root, &event) {
        inner.poisoned.store(true, Ordering::Release);
        return Err(err);
    }
    state.tip_seq = seq;

    #[cfg(test)]
    if let Err(err) = check_fail_point(inner, FailPoint::EventAppend) {
        inner.poisoned.store(true, Ordering::Release);
        return Err(err);
    }

    // Step 3: Write tombstone ref and update in-memory index.
    let ref_p = ref_path(&inner.root, key);
    if let Err(err) = io::write_atomic(&tmp, &ref_p, format!("{TOMBSTONE}\n").as_bytes()) {
        inner.poisoned.store(true, Ordering::Release);
        return Err(err);
    }
    {
        let mut idx = inner.index.write().expect("store index rwlock poisoned");
        idx.remove(key);
    }

    #[cfg(test)]
    if let Err(err) = check_fail_point(inner, FailPoint::RefWrite) {
        inner.poisoned.store(true, Ordering::Release);
        return Err(err);
    }

    // Step 4: Append tombstone reflog entry.
    if let Err(err) = append_reflog(&inner.root, key, seq, None, now) {
        inner.poisoned.store(true, Ordering::Release);
        return Err(err);
    }

    #[cfg(test)]
    if let Err(err) = check_fail_point(inner, FailPoint::ReflogAppend) {
        inner.poisoned.store(true, Ordering::Release);
        return Err(err);
    }

    // Step 5: Notify subscribers.
    inner.watch_tx.send_replace(seq);
    Ok(())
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

fn tmp_dir(root: &Path) -> PathBuf {
    root.join("tmp")
}

fn cleanup_tmp_dir(dir: &Path) -> Result<(), StoreError> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(())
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

fn format_reflog_line(seq: u64, etag: Option<&Etag>, at: DateTime<Utc>) -> String {
    let hash_field = etag.map_or(TOMBSTONE, Etag::as_str);
    format!("{seq} {hash_field} {}\n", at.to_rfc3339())
}

fn append_reflog(
    root: &Path,
    key: &str,
    seq: u64,
    etag: Option<&Etag>,
    at: DateTime<Utc>,
) -> Result<(), StoreError> {
    let line = format_reflog_line(seq, etag, at);
    io::append_line(&reflog_path(root, key), line.as_bytes())
}

fn append_event(root: &Path, event: &Event) -> Result<(), StoreError> {
    let mut line = serde_json::to_string(event)
        .map_err(|e| StoreError::Corrupt(format!("failed to serialize event: {e}")))?;
    line.push('\n');
    io::append_line(&root.join("events.log"), line.as_bytes())
}

fn parse_reflog_line(trimmed: &str) -> Result<ReflogEntry, StoreError> {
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
    if parts.next().is_some() {
        return Err(StoreError::Corrupt(format!(
            "malformed reflog line (extra tokens): {trimmed}"
        )));
    }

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

    Ok(ReflogEntry { seq, etag, at })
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
        entries.push(parse_reflog_line(trimmed)?);
    }
    Ok(entries)
}

/// Read a reflog file during startup recovery, tolerating a truncated final line.
/// Returns `(valid_entries, had_truncated_tail)`.
fn read_reflog_for_recovery(path: &Path) -> Result<(Vec<ReflogEntry>, bool), StoreError> {
    if !path.exists() {
        return Ok((Vec::new(), false));
    }
    let content = fs::read_to_string(path)?;
    let lines: Vec<&str> = content.lines().collect();
    let mut entries = Vec::new();
    let mut had_truncated = false;

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let is_last = lines[idx + 1..].iter().all(|l| l.trim().is_empty());
        match parse_reflog_line(trimmed) {
            Ok(entry) => entries.push(entry),
            Err(_) if is_last => {
                had_truncated = true;
                break;
            }
            Err(e) => return Err(e),
        }
    }

    Ok((entries, had_truncated))
}

struct ParsedEvents {
    events: Vec<Event>,
    /// Byte offset immediately after the last valid record (including its `\n` if present).
    valid_end: usize,
    /// True if the last valid record was not terminated by `\n`.
    needs_newline: bool,
}

/// Recover `events.log` on startup:
/// - If the file ends with an invalid/truncated tail, truncate back to the last
///   `\n`-terminated valid record and fsync.
/// - If the file ends with a valid JSON record missing its trailing `\n`, append
///   `\n` and fsync so subsequent appends never concatenate onto the same line.
/// - Return all recovered events in order.
fn recover_events_log(path: &Path) -> Result<Vec<Event>, StoreError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read(path)?;
    if raw.is_empty() {
        return Ok(Vec::new());
    }

    let parsed = parse_events_bytes(&raw)?;
    if parsed.valid_end < raw.len() {
        let f = OpenOptions::new().write(true).open(path)?;
        f.set_len(parsed.valid_end as u64)?;
        f.sync_all()?;
    } else if parsed.needs_newline {
        let mut f = OpenOptions::new().append(true).open(path)?;
        f.write_all(b"\n")?;
        f.sync_all()?;
    }

    Ok(parsed.events)
}

fn read_events_file(path: &Path) -> Result<Vec<Event>, StoreError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read(path)?;
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let parsed = parse_events_bytes(&raw)?;
    Ok(parsed.events)
}

/// Parse JSONL event records from `raw`, tolerating a truncated final line.
fn parse_events_bytes(raw: &[u8]) -> Result<ParsedEvents, StoreError> {
    let mut events = Vec::new();
    let mut offset = 0usize;
    let mut valid_end = 0usize;
    let mut needs_newline = false;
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
                needs_newline = !has_newline;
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

    Ok(ParsedEvents {
        events,
        valid_end,
        needs_newline,
    })
}

/// Reconcile `refs/` and `reflog/` against `events.log` on startup.
///
/// For each key present in `events`:
/// - The last event is authoritative for `refs/<key>` (put etag or tombstone `-`).
///   If the on-disk ref is missing or disagrees, rewrite it atomically.
/// - Any event `seq` missing from `reflog/<key>` (or a truncated reflog tail) is
///   repaired by merging and atomically rewriting `reflog/<key>`.
fn reconcile_from_events(root: &Path, events: &[Event]) -> Result<(), StoreError> {
    if events.is_empty() {
        return Ok(());
    }

    let tmp = tmp_dir(root);
    let mut by_key: BTreeMap<&str, Vec<&Event>> = BTreeMap::new();
    for ev in events {
        by_key.entry(ev.key.as_str()).or_default().push(ev);
    }

    for (key, key_events) in by_key {
        let last = key_events.last().expect("key_events non-empty");
        let expected_ref = match last.op {
            EventOp::Put => {
                let etag = last.etag.as_ref().ok_or_else(|| {
                    StoreError::Corrupt(format!(
                        "put event seq {} for '{key}' missing etag",
                        last.seq
                    ))
                })?;
                if !object_path(root, etag).exists() {
                    return Err(StoreError::Corrupt(format!(
                        "event seq {} for '{key}' references missing object {etag}",
                        last.seq
                    )));
                }
                etag.as_str()
            }
            EventOp::Delete => TOMBSTONE,
        };

        let ref_p = ref_path(root, key);
        let ref_matches = if ref_p.exists() {
            fs::read_to_string(&ref_p)?.trim() == expected_ref
        } else {
            false
        };
        if !ref_matches {
            io::write_atomic(&tmp, &ref_p, format!("{expected_ref}\n").as_bytes())?;
        }

        let reflog_p = reflog_path(root, key);
        let (mut entries, had_truncated) = read_reflog_for_recovery(&reflog_p)?;
        let existing_seqs: HashSet<u64> = entries.iter().map(|e| e.seq).collect();
        let mut added = false;

        for ev in &key_events {
            if !existing_seqs.contains(&ev.seq) {
                let etag = match ev.op {
                    EventOp::Put => ev.etag.clone(),
                    EventOp::Delete => None,
                };
                entries.push(ReflogEntry {
                    seq: ev.seq,
                    etag,
                    at: ev.at,
                });
                added = true;
            }
        }

        if had_truncated || added {
            entries.sort_by_key(|e| e.seq);
            let mut rendered = String::new();
            for entry in &entries {
                rendered.push_str(&format_reflog_line(
                    entry.seq,
                    entry.etag.as_ref(),
                    entry.at,
                ));
            }
            io::write_atomic(&tmp, &reflog_p, rendered.as_bytes())?;
        }
    }

    Ok(())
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

#[cfg(test)]
mod crash_tests {
    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn put_crash_after_object_write_leaves_store_clean() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().to_path_buf();

        {
            let store = Store::open(&path).unwrap();
            store.set_fail_point(Some(FailPoint::ObjectWrite));
            let err = store
                .put("doc.md", b"v1", Precondition::None)
                .await
                .unwrap_err();
            assert!(matches!(err, StoreError::Io(_)));

            // Failure before events.log commit does not poison the store.
            assert_eq!(store.get("doc.md").await.unwrap(), None);
            assert_eq!(store.tip_seq(), 0);
        }

        let store = Store::open(&path).unwrap();
        assert_eq!(store.get("doc.md").await.unwrap(), None);
        assert_eq!(store.tip_seq(), 0);
        assert!(store.events_after(0, "").await.unwrap().is_empty());

        let etag = store
            .put("doc.md", b"v1", Precondition::None)
            .await
            .unwrap();
        assert_eq!(store.tip_seq(), 1);
        assert_eq!(
            store.get("doc.md").await.unwrap(),
            Some((b"v1".to_vec(), etag))
        );
    }

    #[tokio::test]
    async fn put_crash_after_commit_steps_reconciles_on_reopen() {
        for fp in [
            FailPoint::EventAppend,
            FailPoint::RefWrite,
            FailPoint::ReflogAppend,
        ] {
            let dir = TempDir::new().unwrap();
            let path = dir.path().to_path_buf();
            let expected_etag = Etag::of_bytes(b"hello");

            {
                let store = Store::open(&path).unwrap();
                store.set_fail_point(Some(fp));
                let err = store
                    .put("a/doc.md", b"hello", Precondition::None)
                    .await
                    .unwrap_err();
                assert!(matches!(err, StoreError::Io(_)), "failpoint {fp:?}");

                // Store must be poisoned until reopened.
                let poisoned = store.get("a/doc.md").await.unwrap_err();
                assert!(
                    matches!(poisoned, StoreError::Corrupt(_)),
                    "expected poisoned error for {fp:?}, got {poisoned:?}"
                );
                let poisoned_list = store.list("").unwrap_err();
                assert!(
                    matches!(poisoned_list, StoreError::Corrupt(_)),
                    "expected poisoned error from list for {fp:?}, got {poisoned_list:?}"
                );
            }

            let store = Store::open(&path).unwrap();
            assert_eq!(store.tip_seq(), 1, "failpoint {fp:?}");
            let (bytes, etag) = store.get("a/doc.md").await.unwrap().unwrap();
            assert_eq!(bytes, b"hello");
            assert_eq!(etag, expected_etag);

            let hist = store.history("a/doc.md").await.unwrap();
            assert_eq!(hist.len(), 1, "failpoint {fp:?}");
            assert_eq!(hist[0].seq, 1);
            assert_eq!(hist[0].etag.as_ref(), Some(&expected_etag));

            let events = store.events_after(0, "").await.unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].seq, 1);

            // Next write must advance to seq 2 (never reuse seq 1).
            store
                .put("a/doc.md", b"v2", Precondition::None)
                .await
                .unwrap();
            assert_eq!(store.tip_seq(), 2);
            assert_eq!(store.history("a/doc.md").await.unwrap().len(), 2);
        }
    }

    #[tokio::test]
    async fn delete_crash_after_commit_steps_reconciles_on_reopen() {
        for fp in [
            FailPoint::EventAppend,
            FailPoint::RefWrite,
            FailPoint::ReflogAppend,
        ] {
            let dir = TempDir::new().unwrap();
            let path = dir.path().to_path_buf();

            {
                let store = Store::open(&path).unwrap();
                store.put("k.md", b"v1", Precondition::None).await.unwrap();
                store.set_fail_point(Some(fp));
                let err = store.delete("k.md", Precondition::None).await.unwrap_err();
                assert!(matches!(err, StoreError::Io(_)), "failpoint {fp:?}");

                let poisoned = store
                    .put("other.md", b"x", Precondition::None)
                    .await
                    .unwrap_err();
                assert!(matches!(poisoned, StoreError::Corrupt(_)));
            }

            let store = Store::open(&path).unwrap();
            assert_eq!(store.tip_seq(), 2, "failpoint {fp:?}");
            assert_eq!(store.get("k.md").await.unwrap(), None);
            assert!(store.list("").unwrap().is_empty());

            let hist = store.history("k.md").await.unwrap();
            assert_eq!(hist.len(), 2, "failpoint {fp:?}");
            assert_eq!(hist[0].seq, 1);
            assert_eq!(hist[1].seq, 2);
            assert_eq!(hist[1].etag, None);

            // Next write gets seq 3.
            store
                .put("other.md", b"x", Precondition::None)
                .await
                .unwrap();
            assert_eq!(store.tip_seq(), 3);
        }
    }

    #[tokio::test]
    async fn str_replace_and_restore_crash_after_event_recover_on_reopen() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().to_path_buf();
        let e1;

        {
            let store = Store::open(&path).unwrap();
            e1 = store.create("doc.md", b"hello world").await.unwrap();
            store.set_fail_point(Some(FailPoint::EventAppend));
            let err = store
                .str_replace("doc.md", "world", "spool", Some(e1.clone()))
                .await
                .unwrap_err();
            assert!(matches!(err, StoreError::Io(_)));
        }

        let store = Store::open(&path).unwrap();
        assert_eq!(store.tip_seq(), 2);
        let (bytes, e2) = store.get("doc.md").await.unwrap().unwrap();
        assert_eq!(bytes, b"hello spool");
        assert_eq!(store.history("doc.md").await.unwrap().len(), 2);

        // Now crash during restore back to e1.
        store.set_fail_point(Some(FailPoint::EventAppend));
        let err = store.restore("doc.md", &e1).await.unwrap_err();
        assert!(matches!(err, StoreError::Io(_)));
        drop(store);

        let store = Store::open(&path).unwrap();
        assert_eq!(store.tip_seq(), 3);
        let (bytes, etag) = store.get("doc.md").await.unwrap().unwrap();
        assert_eq!(bytes, b"hello world");
        assert_eq!(etag, e1);
        assert_ne!(e1, e2);

        let hist = store.history("doc.md").await.unwrap();
        assert_eq!(hist.len(), 3);
        assert_eq!(hist[2].seq, 3);
        assert_eq!(hist[2].etag.as_ref(), Some(&e1));
    }
}
