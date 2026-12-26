use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::domain::model::CrossRefResult;
use crate::infra::atomic::atomic_write;
use crate::infra::error::PipelineError;

/// Metadata about a stored scan (without the full results payload).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanMeta {
    pub id: String,
    pub scanned_at: DateTime<Utc>,
    pub result_count: usize,
}

/// Persisted scan payload written to disk.
#[derive(Debug, Serialize, Deserialize)]
struct ScanFile {
    pub meta: ScanMeta,
    pub results: Vec<CrossRefResult>,
}

/// JSON-file-backed store for scan results.
///
/// Layout:
/// ```text
/// {results_dir}/
///   {timestamp}.json   # ScanFile
///   {timestamp}.json
/// ```
#[derive(Debug, Clone)]
pub struct ScanResultStore {
    dir: PathBuf,
}

impl ScanResultStore {
    /// Create a new store backed by the given directory.
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Save scan results to a new timestamped file.
    ///
    /// # Errors
    ///
    /// Returns `PipelineError::Cache` if the directory cannot be created or the
    /// file cannot be written.
    pub fn save(&self, results: &[CrossRefResult]) -> Result<ScanMeta, PipelineError> {
        std::fs::create_dir_all(&self.dir).map_err(|e| {
            PipelineError::Cache(format!("creating results dir {}: {e}", self.dir.display()))
        })?;

        let now = Utc::now();
        static SCAN_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SCAN_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let id = format!(
            "{}-{}-{seq}",
            now.format("%Y%m%d-%H%M%S-%3f"),
            std::process::id()
        );
        let meta = ScanMeta {
            id: id.clone(),
            scanned_at: now,
            result_count: results.len(),
        };

        let file = ScanFile {
            meta: meta.clone(),
            results: results.to_vec(),
        };

        let json = serde_json::to_string_pretty(&file)
            .map_err(|e| PipelineError::Cache(format!("serializing scan results: {e}")))?;

        let path = self.dir.join(format!("{id}.json"));
        atomic_write(&path, json.as_bytes())
            .map_err(|e| PipelineError::Cache(format!("writing {}: {e}", path.display())))?;

        info!(id = %id, count = results.len(), "scan results saved");
        Ok(meta)
    }

    /// List available scans, sorted newest-first.
    ///
    /// # Errors
    ///
    /// Returns `PipelineError::Cache` if the directory cannot be read.
    pub fn list(&self) -> Result<Vec<ScanMeta>, PipelineError> {
        if !self.dir.exists() {
            return Ok(Vec::new());
        }

        let entries = std::fs::read_dir(&self.dir).map_err(|e| {
            PipelineError::Cache(format!("reading results dir {}: {e}", self.dir.display()))
        })?;

        let mut metas: Vec<ScanMeta> = entries
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
            .filter_map(|e| {
                let content = std::fs::read_to_string(e.path()).ok()?;
                let file: ScanFile = match serde_json::from_str(&content) {
                    Ok(f) => f,
                    Err(err) => {
                        warn!(path = %e.path().display(), %err, "skipping corrupt scan file");
                        return None;
                    }
                };
                Some(file.meta)
            })
            .collect();

        // Newest first
        metas.sort_by_key(|b| std::cmp::Reverse(b.scanned_at));
        Ok(metas)
    }

    /// Load full results for a specific scan by ID.
    ///
    /// # Errors
    ///
    /// Returns `PipelineError::Cache` if the file cannot be found or parsed.
    pub fn load(&self, id: &str) -> Result<Vec<CrossRefResult>, PipelineError> {
        let path = self.dir.join(format!("{id}.json"));
        if !path.exists() {
            return Err(PipelineError::Cache(format!(
                "scan result not found: {}",
                path.display()
            )));
        }

        let content = std::fs::read_to_string(&path)
            .map_err(|e| PipelineError::Cache(format!("reading {}: {e}", path.display())))?;

        let file: ScanFile = serde_json::from_str(&content)
            .map_err(|e| PipelineError::Cache(format!("parsing {}: {e}", path.display())))?;

        Ok(file.results)
    }

    /// Load the most recent scan results, if any exist.
    ///
    /// # Errors
    ///
    /// Returns `PipelineError::Cache` on I/O or parse errors.
    pub fn load_latest(&self) -> Result<Option<Vec<CrossRefResult>>, PipelineError> {
        let scans = self.list()?;
        match scans.first() {
            Some(meta) => Ok(Some(self.load(&meta.id)?)),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::model::{AnalysisResult, FeedEntry, RepoCandidate, RepoMatch};
    use url::Url;

    fn sample_result(name: &str) -> CrossRefResult {
        CrossRefResult {
            analysis: AnalysisResult {
                candidate: RepoCandidate {
                    entry: FeedEntry {
                        title: name.into(),
                        repo_url: Url::parse(&format!("https://github.com/owner/{name}")).unwrap(),
                        description: Some("desc".into()),
                        published: Some(Utc::now()),
                        source_name: "test".into(),
                    },
                    stars: 100,
                    language: Some("Rust".into()),
                    topics: vec!["cli".into()],
                    fork: false,
                    archived: false,
                    owner: "owner".into(),
                    repo_name: name.into(),
                    category: Default::default(),
                    semantic_score: 0.0,
                    pushed_at: None,
                },
                summary: "summary".into(),
                key_features: vec!["fast".into()],
                tech_stack: vec!["Rust".into()],
                relevance_score: 0.8,
            },
            matched_repos: vec![RepoMatch {
                own_repo: "my-project".into(),
                relevance: 0.7,
                reason: "similar".into(),
            }],
            ideas: vec!["idea".into()],
            overall_relevance: 0.75,
        }
    }

    #[test]
    fn save_and_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = ScanResultStore::new(dir.path().join("results"));

        let results = vec![sample_result("tool-a"), sample_result("tool-b")];
        let meta = store.save(&results).unwrap();

        assert_eq!(meta.result_count, 2);
        assert!(!meta.id.is_empty());

        let loaded = store.load(&meta.id).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].analysis.candidate.entry.title, "tool-a");
        assert_eq!(loaded[1].analysis.candidate.entry.title, "tool-b");
    }

    #[test]
    fn list_returns_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let store = ScanResultStore::new(dir.path().join("results"));

        store.save(&[sample_result("first")]).unwrap();
        // Ensure different timestamp
        std::thread::sleep(std::time::Duration::from_millis(10));
        store.save(&[sample_result("second")]).unwrap();

        let scans = store.list().unwrap();
        assert_eq!(scans.len(), 2);
        assert!(scans[0].scanned_at >= scans[1].scanned_at);
    }

    #[test]
    fn list_empty_dir() {
        let dir = tempfile::tempdir().unwrap();
        let store = ScanResultStore::new(dir.path().join("nonexistent"));
        let scans = store.list().unwrap();
        assert!(scans.is_empty());
    }

    #[test]
    fn load_nonexistent_id_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = ScanResultStore::new(dir.path().join("results"));
        assert!(store.load("does-not-exist").is_err());
    }

    #[test]
    fn load_latest_empty_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = ScanResultStore::new(dir.path().join("results"));
        assert!(store.load_latest().unwrap().is_none());
    }

    #[test]
    fn load_latest_returns_most_recent() {
        let dir = tempfile::tempdir().unwrap();
        let store = ScanResultStore::new(dir.path().join("results"));

        store.save(&[sample_result("old")]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        store.save(&[sample_result("new")]).unwrap();

        let latest = store.load_latest().unwrap().unwrap();
        assert_eq!(latest.len(), 1);
        assert_eq!(latest[0].analysis.candidate.entry.title, "new");
    }

    #[test]
    fn save_empty_results() {
        let dir = tempfile::tempdir().unwrap();
        let store = ScanResultStore::new(dir.path().join("results"));

        let meta = store.save(&[]).unwrap();
        assert_eq!(meta.result_count, 0);

        let loaded = store.load(&meta.id).unwrap();
        assert!(loaded.is_empty());
    }

    #[test]
    fn corrupt_file_skipped_in_list() {
        let dir = tempfile::tempdir().unwrap();
        let results_dir = dir.path().join("results");
        std::fs::create_dir_all(&results_dir).unwrap();

        // Write a corrupt file
        std::fs::write(results_dir.join("corrupt.json"), "not valid json").unwrap();

        let store = ScanResultStore::new(results_dir);
        let scans = store.list().unwrap();
        assert!(scans.is_empty());
    }

    #[test]
    fn concurrent_saves_use_unique_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = ScanResultStore::new(dir.path().join("results"));
        let store_a = store.clone();
        let store_b = store.clone();
        let a = std::thread::spawn(move || store_a.save(&[sample_result("alpha")]).unwrap());
        let b = std::thread::spawn(move || store_b.save(&[sample_result("beta")]).unwrap());
        let meta_a = a.join().unwrap();
        let meta_b = b.join().unwrap();
        assert_ne!(meta_a.id, meta_b.id);
        assert_eq!(store.load(&meta_a.id).unwrap().len(), 1);
        assert_eq!(store.load(&meta_b.id).unwrap().len(), 1);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path().join("results"))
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
}
