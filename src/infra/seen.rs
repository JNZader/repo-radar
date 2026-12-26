use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::infra::atomic::{ExclusiveLock, atomic_write};
use crate::infra::error::PipelineError;
use crate::infra::url_norm::normalize_repo_url;

/// Tracks which repo URLs have already been processed, persisted as JSON.
#[derive(Debug)]
pub struct SeenStore {
    seen: HashSet<String>,
    path: PathBuf,
}

impl SeenStore {
    /// Load from disk. Returns an empty store if the file does not exist.
    ///
    /// # Errors
    ///
    /// Returns `PipelineError::SeenStore` if the file exists but cannot be read or parsed.
    pub fn load(path: &Path) -> Result<Self, PipelineError> {
        Ok(Self {
            seen: read_urls(path)?,
            path: path.to_path_buf(),
        })
    }

    /// Check if a URL has already been processed.
    #[must_use]
    pub fn is_seen(&self, url: &str) -> bool {
        self.seen.contains(url)
    }

    /// Mark a URL as processed.
    pub fn mark_seen(&mut self, url: &str) {
        self.seen.insert(url.to_string());
    }

    /// Persist to disk using a unique temp file, exclusive lock, and atomic rename.
    ///
    /// Reloads the on-disk set first so concurrent `scan` / `ingest` / `mark-seen`
    /// processes merge instead of losing entries.
    ///
    /// # Errors
    ///
    /// Returns `PipelineError::SeenStore` if locking, reading, writing, or renaming fails.
    pub fn save(&mut self) -> Result<(), PipelineError> {
        let _lock = ExclusiveLock::acquire(&self.path)?;
        let mut merged = read_urls(&self.path)?;
        merged.extend(self.seen.iter().cloned());
        write_urls(&self.path, &merged)?;
        self.seen = merged;
        Ok(())
    }

    /// Normalize `url` when possible and record both the canonical and raw forms.
    pub fn mark_normalized(&mut self, url: &str) {
        if let Some(normalized) = normalize_repo_url(url) {
            self.mark_seen(&normalized);
        }
        self.mark_seen(url);
    }

    /// Locked read-modify-write that records `urls` without dropping concurrent updates.
    ///
    /// # Errors
    ///
    /// Returns `PipelineError::SeenStore` if locking or persistence fails.
    pub fn merge_urls(
        path: &Path,
        urls: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Result<Self, PipelineError> {
        let mut store = Self::load(path)?;
        for url in urls {
            store.mark_normalized(url.as_ref());
        }
        store.save()?;
        Ok(store)
    }

    /// Number of seen URLs.
    #[must_use]
    pub fn len(&self) -> usize {
        self.seen.len()
    }

    /// Whether the store is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }

    /// Snapshot of currently recorded URLs.
    #[must_use]
    pub fn urls(&self) -> std::collections::HashSet<String> {
        self.seen.clone()
    }
}

fn read_urls(path: &Path) -> Result<HashSet<String>, PipelineError> {
    if !path.exists() {
        return Ok(HashSet::new());
    }
    let content = std::fs::read_to_string(path)
        .map_err(|e| PipelineError::SeenStore(format!("reading {}: {e}", path.display())))?;
    Ok(serde_json::from_str::<Vec<String>>(&content)
        .map_err(|e| PipelineError::SeenStore(format!("parsing {}: {e}", path.display())))?
        .into_iter()
        .collect())
}

fn write_urls(path: &Path, seen: &HashSet<String>) -> Result<(), PipelineError> {
    let mut urls: Vec<&String> = seen.iter().collect();
    urls.sort();
    let json = serde_json::to_string_pretty(&urls)
        .map_err(|e| PipelineError::SeenStore(format!("serializing: {e}")))?;
    atomic_write(path, json.as_bytes())
        .map_err(|e| PipelineError::SeenStore(format!("writing {}: {e}", path.display())))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn load_nonexistent_file_creates_empty_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("does-not-exist.json");
        let store = SeenStore::load(&path).unwrap();
        assert!(store.is_empty());
        assert_eq!(store.len(), 0);
    }

    #[test]
    fn mark_seen_then_is_seen_returns_true() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seen.json");
        let mut store = SeenStore::load(&path).unwrap();

        store.mark_seen("https://github.com/owner/repo");
        assert!(store.is_seen("https://github.com/owner/repo"));
    }

    #[test]
    fn is_seen_unknown_url_returns_false() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seen.json");
        let store = SeenStore::load(&path).unwrap();

        assert!(!store.is_seen("https://github.com/unknown/repo"));
    }

    #[test]
    fn save_and_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seen.json");

        // Create, mark, save
        let mut store = SeenStore::load(&path).unwrap();
        store.mark_seen("https://github.com/a/one");
        store.mark_seen("https://github.com/b/two");
        store.save().unwrap();

        // Load fresh and verify
        let loaded = SeenStore::load(&path).unwrap();
        assert!(loaded.is_seen("https://github.com/a/one"));
        assert!(loaded.is_seen("https://github.com/b/two"));
        assert!(!loaded.is_seen("https://github.com/c/three"));
        assert_eq!(loaded.len(), 2);
    }

    #[test]
    fn len_accuracy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seen.json");
        let mut store = SeenStore::load(&path).unwrap();

        assert_eq!(store.len(), 0);
        store.mark_seen("https://github.com/a/one");
        assert_eq!(store.len(), 1);
        store.mark_seen("https://github.com/b/two");
        assert_eq!(store.len(), 2);
        // Duplicate should not increase count
        store.mark_seen("https://github.com/a/one");
        assert_eq!(store.len(), 2);
    }

    #[test]
    fn atomic_write_produces_valid_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seen.json");

        let mut store = SeenStore::load(&path).unwrap();
        store.mark_seen("https://github.com/x/y");
        store.save().unwrap();

        // Verify the file contains valid JSON
        let content = std::fs::read_to_string(&path).unwrap();
        let urls: Vec<String> = serde_json::from_str(&content).unwrap();
        assert_eq!(urls.len(), 1);
        assert!(urls.contains(&"https://github.com/x/y".to_string()));

        // Verify no temp file left behind
        assert!(!path.with_extension("tmp").exists());
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.path()
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().ends_with(".tmp"))
            })
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn concurrent_saves_merge_without_losing_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seen.json");
        let path_a = path.clone();
        let path_b = path.clone();
        let a = std::thread::spawn(move || {
            for i in 0..40 {
                let mut store = SeenStore::load(&path_a).unwrap();
                store.mark_seen(&format!("https://github.com/a/repo-{i}"));
                store.save().unwrap();
            }
        });
        let b = std::thread::spawn(move || {
            for i in 0..40 {
                let mut store = SeenStore::load(&path_b).unwrap();
                store.mark_seen(&format!("https://github.com/b/repo-{i}"));
                store.save().unwrap();
            }
        });
        a.join().unwrap();
        b.join().unwrap();

        let loaded = SeenStore::load(&path).unwrap();
        assert_eq!(
            loaded.len(),
            80,
            "concurrent writers must merge, not clobber"
        );
        for i in 0..40 {
            assert!(loaded.is_seen(&format!("https://github.com/a/repo-{i}")));
            assert!(loaded.is_seen(&format!("https://github.com/b/repo-{i}")));
        }
    }

    #[test]
    fn mark_seen_duplicate_url_no_double_count() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seen.json");
        let mut store = SeenStore::load(&path).unwrap();

        store.mark_seen("https://github.com/owner/repo");
        store.mark_seen("https://github.com/owner/repo");
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn is_empty_on_fresh_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seen.json");
        let store = SeenStore::load(&path).unwrap();

        assert!(store.is_empty());
    }

    #[test]
    fn save_load_preserves_large_set() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seen.json");
        let mut store = SeenStore::load(&path).unwrap();

        for i in 0..1000 {
            store.mark_seen(&format!("https://github.com/owner/repo-{i}"));
        }
        assert_eq!(store.len(), 1000);
        store.save().unwrap();

        let loaded = SeenStore::load(&path).unwrap();
        assert_eq!(loaded.len(), 1000);
        for i in 0..1000 {
            assert!(loaded.is_seen(&format!("https://github.com/owner/repo-{i}")));
        }
    }

    #[test]
    fn save_creates_parent_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("deep").join("seen.json");

        let mut store = SeenStore::load(&path).unwrap();
        store.mark_seen("https://github.com/a/b");
        store.save().unwrap();

        assert!(path.exists());
    }

    proptest! {
        #[test]
        fn prop_seen_store_mark_then_check_always_true(s in "\\PC{1,200}") {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("seen.json");
            let mut store = SeenStore::load(&path).unwrap();
            store.mark_seen(&s);
            prop_assert!(store.is_seen(&s));
        }
    }
}
