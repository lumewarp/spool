use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;

use ulid::Ulid;

use crate::store::StoreError;

/// Atomically write `data` to `target`:
/// create_new temp file in `tmp_dir` (on the same filesystem, outside `refs/`)
/// -> write -> sync_all -> rename -> sync parent dir.
pub fn write_atomic(tmp_dir: &Path, target: &Path, data: &[u8]) -> Result<(), StoreError> {
    let parent = target
        .parent()
        .ok_or_else(|| StoreError::Corrupt(format!("path has no parent: {}", target.display())))?;
    fs::create_dir_all(parent)?;
    fs::create_dir_all(tmp_dir)?;

    let tmp_name = format!("tmp.{}", Ulid::new());
    let tmp_path = tmp_dir.join(tmp_name);

    let write_res = (|| -> Result<(), std::io::Error> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        f.write_all(data)?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }

    if let Err(err) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }

    sync_dir(parent)?;
    Ok(())
}

/// Append a single record to `path` with `write_all` + `sync_all`.
/// Syncs the parent directory when `path` is newly created.
pub fn append_line(path: &Path, line: &[u8]) -> Result<(), StoreError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let existed = path.exists();
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    f.write_all(line)?;
    f.sync_all()?;
    if !existed && let Some(parent) = path.parent() {
        sync_dir(parent)?;
    }
    Ok(())
}

/// Sync a directory so renames/creations inside it are durable.
pub fn sync_dir(dir: &Path) -> Result<(), StoreError> {
    let d = File::open(dir)?;
    d.sync_all()?;
    Ok(())
}
