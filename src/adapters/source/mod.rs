#![allow(clippy::manual_async_fn)] // Trait uses RPITIT pattern, impls must match

pub mod github_search;
pub mod github_skills;
pub mod github_trending;
pub mod hackernews;
pub mod huggingface;
pub mod reddit;
pub mod rss;

use std::future::Future;
use std::pin::Pin;

use tracing::info;

use crate::domain::model::FeedEntry;
use crate::domain::source::{Source, SourceFailure, SourceFetchStatus};
use crate::infra::error::SourceError;

pub use self::github_search::{GitHubSearchOptions, GitHubSearchSource};
pub use self::github_skills::GitHubSkillsSource;
pub use self::github_trending::GitHubTrendingSource;
pub use self::hackernews::HackerNewsSource;
pub use self::huggingface::HuggingFaceSource;
pub use self::reddit::RedditSource;
pub use self::rss::RssSource;

/// A no-op source that returns an empty list. Used for pipeline wiring tests.
#[derive(Debug, Clone)]
pub struct NoopSource;

impl Source for NoopSource {
    fn fetch(&self) -> impl Future<Output = Result<Vec<FeedEntry>, SourceError>> + Send {
        async { Ok(Vec::new()) }
    }

    fn name(&self) -> &'static str {
        "noop"
    }
}

/// In-memory source used by `ingest` and tests.
#[derive(Debug, Clone)]
pub struct StaticSource {
    entries: Vec<FeedEntry>,
    label: String,
}

impl StaticSource {
    #[must_use]
    pub fn new(entries: Vec<FeedEntry>, label: impl Into<String>) -> Self {
        Self {
            entries,
            label: label.into(),
        }
    }
}

impl Source for StaticSource {
    fn fetch(&self) -> impl Future<Output = Result<Vec<FeedEntry>, SourceError>> + Send {
        let entries = self.entries.clone();
        async move { Ok(entries) }
    }

    fn name(&self) -> &str {
        &self.label
    }
}

/// Enum dispatch wrapper for all source implementations.
pub enum SourceAdapter {
    Noop(NoopSource),
    Rss(RssSource),
    GitHubTrending(GitHubTrendingSource),
    GitHubSearch(GitHubSearchSource),
    GitHubSkills(GitHubSkillsSource),
    HackerNews(HackerNewsSource),
    HuggingFace(HuggingFaceSource),
    Reddit(RedditSource),
    Static(StaticSource),
    /// Aggregates multiple sources into one.
    Multi(MultiSource),
    #[cfg(test)]
    Scripted(ScriptedSource),
}

impl Source for SourceAdapter {
    fn fetch(&self) -> impl Future<Output = Result<Vec<FeedEntry>, SourceError>> + Send {
        // Use Box::pin to break infinite size from Multi→SourceAdapter→Multi recursion.
        let fut: Pin<Box<dyn Future<Output = Result<Vec<FeedEntry>, SourceError>> + Send + '_>> =
            match self {
                Self::Noop(s) => Box::pin(s.fetch()),
                Self::Rss(s) => Box::pin(s.fetch()),
                Self::GitHubTrending(s) => Box::pin(s.fetch()),
                Self::GitHubSearch(s) => Box::pin(s.fetch()),
                Self::GitHubSkills(s) => Box::pin(s.fetch()),
                Self::HackerNews(s) => Box::pin(s.fetch()),
                Self::HuggingFace(s) => Box::pin(s.fetch()),
                Self::Reddit(s) => Box::pin(s.fetch()),
                Self::Static(s) => Box::pin(s.fetch()),
                Self::Multi(s) => Box::pin(s.fetch()),
                #[cfg(test)]
                Self::Scripted(s) => Box::pin(s.fetch()),
            };
        fut
    }

    fn name(&self) -> &str {
        match self {
            Self::Noop(s) => s.name(),
            Self::Rss(s) => s.name(),
            Self::GitHubTrending(s) => s.name(),
            Self::GitHubSearch(s) => s.name(),
            Self::GitHubSkills(s) => s.name(),
            Self::HackerNews(s) => s.name(),
            Self::HuggingFace(s) => s.name(),
            Self::Reddit(s) => s.name(),
            Self::Static(s) => s.name(),
            Self::Multi(s) => s.name(),
            #[cfg(test)]
            Self::Scripted(s) => s.name(),
        }
    }

    fn fetch_status(&self) -> SourceFetchStatus {
        match self {
            Self::Multi(s) => s.fetch_status(),
            Self::GitHubSearch(s) => s.fetch_status(),
            other => SourceFetchStatus::single_ok(other.name()),
        }
    }
}

/// Aggregates multiple `SourceAdapter` instances, merging their results.
pub struct MultiSource {
    sources: Vec<SourceAdapter>,
    last_status: std::sync::Mutex<SourceFetchStatus>,
}

impl MultiSource {
    #[must_use]
    pub fn new(sources: Vec<SourceAdapter>) -> Self {
        Self {
            sources,
            last_status: std::sync::Mutex::new(SourceFetchStatus::default()),
        }
    }
}

impl Source for MultiSource {
    fn fetch(&self) -> impl Future<Output = Result<Vec<FeedEntry>, SourceError>> + Send {
        let sources = &self.sources;
        async move {
            let fetches = sources.iter().map(|source| async move {
                info!(source = source.name(), "fetching from source");
                match source.fetch().await {
                    Ok(entries) => {
                        info!(source = source.name(), count = entries.len(), "entries fetched");
                        Ok((source.name().to_string(), entries))
                    }
                    Err(e) => {
                        tracing::warn!(source = source.name(), error = %e, "source failed, skipping");
                        Err(SourceFailure::from_error(source.name(), &e))
                    }
                }
            });
            let outcomes = futures_util::future::join_all(fetches).await;
            let mut status = SourceFetchStatus::default();
            let mut entries = Vec::new();
            for (source, outcome) in sources.iter().zip(outcomes) {
                match outcome {
                    Ok((_name, batch)) => {
                        let child = source.fetch_status();
                        if child.sources_ok.is_empty() && child.sources_failed.is_empty() {
                            status.sources_ok.push(source.name().to_string());
                        } else {
                            status.sources_ok.extend(child.sources_ok);
                            status.sources_failed.extend(child.sources_failed);
                        }
                        entries.extend(batch);
                    }
                    Err(failure) => {
                        let child = source.fetch_status();
                        if child.sources_failed.is_empty() {
                            status.sources_failed.push(failure);
                        } else {
                            status.sources_failed.extend(child.sources_failed);
                        }
                    }
                }
            }
            {
                let mut slot = self
                    .last_status
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *slot = status.clone();
            }
            if status.all_failed() {
                return Err(SourceError::AllFailed(status.failure_summary()));
            }
            Ok(entries)
        }
    }

    fn name(&self) -> &'static str {
        "multi"
    }

    fn fetch_status(&self) -> SourceFetchStatus {
        self.last_status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// Test double that waits until `wait_for` sibling fetches have started.
#[cfg(test)]
pub struct ScriptedSource {
    label: &'static str,
    result: Result<Vec<FeedEntry>, SourceError>,
    started: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    wait_for: usize,
}

#[cfg(test)]
impl Source for ScriptedSource {
    fn fetch(&self) -> impl Future<Output = Result<Vec<FeedEntry>, SourceError>> + Send {
        let started = std::sync::Arc::clone(&self.started);
        let wait_for = self.wait_for;
        let result = match &self.result {
            Ok(entries) => Ok(entries.clone()),
            Err(e) => Err(SourceError::ParseFailed(e.to_string())),
        };
        async move {
            started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut spins = 0u32;
            while started.load(std::sync::atomic::Ordering::SeqCst) < wait_for {
                tokio::task::yield_now().await;
                spins += 1;
                if spins > 10_000 {
                    return Err(SourceError::ParseFailed(
                        "sources did not run concurrently".into(),
                    ));
                }
            }
            result
        }
    }

    fn name(&self) -> &'static str {
        self.label
    }
}

/// Build RSS feed configs for GitHub release Atom URLs.
#[must_use]
pub fn github_release_feeds(repos: &[String], limit: usize) -> Vec<crate::config::FeedConfig> {
    repos
        .iter()
        .map(|repo| crate::config::FeedConfig {
            url: format!("https://github.com/{repo}/releases.atom"),
            name: Some(format!("releases:{repo}")),
            limit: Some(limit),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::model::FeedEntry;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use url::Url;

    fn entry(name: &str) -> FeedEntry {
        FeedEntry {
            title: name.into(),
            repo_url: Url::parse(&format!("https://github.com/owner/{name}")).unwrap(),
            description: None,
            published: None,
            source_name: "test".into(),
        }
    }

    #[tokio::test]
    async fn multi_source_isolates_partial_failure() {
        let ok = SourceAdapter::Static(StaticSource::new(vec![entry("alive")], "ok"));
        // Inject failure via a nested Multi of a failing HuggingFace pointed at a bad URL
        // is heavier than needed; use two static sources plus a failing RSS URL.
        let failing = SourceAdapter::Rss(RssSource::new(
            vec![crate::config::FeedConfig {
                url: "http://127.0.0.1:1/does-not-exist.xml".into(),
                name: Some("broken".into()),
                limit: None,
            }],
            reqwest::Client::builder()
                .timeout(std::time::Duration::from_millis(200))
                .build()
                .unwrap(),
        ));
        let multi = MultiSource::new(vec![ok, failing]);
        let entries = multi.fetch().await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].title, "alive");
        let status = multi.fetch_status();
        assert_eq!(status.sources_ok, vec!["ok".to_string()]);
        assert_eq!(status.sources_failed.len(), 1);
        assert_eq!(status.sources_failed[0].source, "rss");
        assert!(!status.all_failed());
    }

    #[tokio::test]
    async fn multi_source_all_failures_return_error() {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(200))
            .build()
            .unwrap();
        let failing_a = SourceAdapter::Rss(RssSource::new(
            vec![crate::config::FeedConfig {
                url: "http://127.0.0.1:1/a.xml".into(),
                name: Some("broken-a".into()),
                limit: None,
            }],
            client.clone(),
        ));
        let failing_b = SourceAdapter::Rss(RssSource::new(
            vec![crate::config::FeedConfig {
                url: "http://127.0.0.1:1/b.xml".into(),
                name: Some("broken-b".into()),
                limit: None,
            }],
            client,
        ));
        let multi = MultiSource::new(vec![failing_a, failing_b]);
        let err = multi.fetch().await.unwrap_err();
        assert!(
            matches!(err, SourceError::AllFailed(_)),
            "expected AllFailed, got {err}"
        );
        let status = multi.fetch_status();
        assert!(status.sources_ok.is_empty());
        assert_eq!(status.sources_failed.len(), 2);
        assert!(status.all_failed());
    }

    #[tokio::test]
    async fn multi_source_fetches_concurrently() {
        let started = Arc::new(AtomicUsize::new(0));
        let a = SourceAdapter::Scripted(ScriptedSource {
            label: "a",
            result: Ok(vec![entry("a")]),
            started: Arc::clone(&started),
            wait_for: 2,
        });
        let b = SourceAdapter::Scripted(ScriptedSource {
            label: "b",
            result: Ok(vec![entry("b")]),
            started: Arc::clone(&started),
            wait_for: 2,
        });
        let multi = MultiSource::new(vec![a, b]);
        let entries = multi.fetch().await.unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(started.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn github_release_feeds_builds_atom_urls() {
        let feeds = github_release_feeds(&["rust-lang/rust".into()], 5);
        assert_eq!(feeds.len(), 1);
        assert_eq!(
            feeds[0].url,
            "https://github.com/rust-lang/rust/releases.atom"
        );
        assert_eq!(feeds[0].limit, Some(5));
    }
}
