//! Atomic file writes and advisory locking for shared on-disk state.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::infra::error::PipelineError;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Write `contents` to `path` via a unique temp file in the same directory, then rename.
///
/// # Errors
///
/// Returns an I/O error if the parent directory cannot be created, the temp file
/// cannot be written, or the rename fails.
pub fn atomic_write(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let tmp_path = unique_tmp_path(path);
    let write_result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(contents)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

fn unique_tmp_path(path: &Path) -> PathBuf {
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let tmp_name = format!(".{file_name}.{}.{seq}.{nanos}.tmp", std::process::id());
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

/// Exclusive advisory lock held for the duration of a read-modify-write.
pub struct ExclusiveLock {
    file: File,
}

impl ExclusiveLock {
    /// Acquire an exclusive lock on `{path}.lock`, creating parent directories as needed.
    ///
    /// # Errors
    ///
    /// Returns `PipelineError::SeenStore` if the lock file cannot be created or locked.
    pub fn acquire(path: &Path) -> Result<Self, PipelineError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                PipelineError::SeenStore(format!("creating dir {}: {e}", parent.display()))
            })?;
        }
        let lock_path = lock_path_for(path);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| {
                PipelineError::SeenStore(format!("opening lock {}: {e}", lock_path.display()))
            })?;
        file.lock().map_err(|e| {
            PipelineError::SeenStore(format!("locking {}: {e}", lock_path.display()))
        })?;
        Ok(Self { file })
    }
}

impl Drop for ExclusiveLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn lock_path_for(path: &Path) -> PathBuf {
    let mut lock = path.as_os_str().to_os_string();
    lock.push(".lock");
    PathBuf::from(lock)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_replaces_destination_and_leaves_no_fixed_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seen.json");
        atomic_write(&path, b"[1]").unwrap();
        atomic_write(&path, b"[1,2]").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[1,2]");
        assert!(!path.with_extension("tmp").exists());
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files must be renamed away");
    }

    #[test]
    fn exclusive_lock_serializes_writers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seen.json");
        let first = ExclusiveLock::acquire(&path).unwrap();
        let path_clone = path.clone();
        let handle = std::thread::spawn(move || {
            let _second = ExclusiveLock::acquire(&path_clone).unwrap();
            true
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        drop(first);
        assert!(handle.join().unwrap());
    }
}
