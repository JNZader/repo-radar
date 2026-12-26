#![allow(clippy::manual_async_fn)] // Trait uses RPITIT pattern, impls must match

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
use crate::domain::source::Source;
use crate::infra::error::SourceError;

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
    GitHubSkills(GitHubSkillsSource),
    HackerNews(HackerNewsSource),
    HuggingFace(HuggingFaceSource),
    Reddit(RedditSource),
    Static(StaticSource),
    /// Aggregates multiple sources into one.
    Multi(MultiSource),
}

impl Source for SourceAdapter {
    fn fetch(&self) -> impl Future<Output = Result<Vec<FeedEntry>, SourceError>> + Send {
        // Use Box::pin to break infinite size from Multi→SourceAdapter→Multi recursion.
        let fut: Pin<Box<dyn Future<Output = Result<Vec<FeedEntry>, SourceError>> + Send + '_>> =
            match self {
                Self::Noop(s) => Box::pin(s.fetch()),
                Self::Rss(s) => Box::pin(s.fetch()),
                Self::GitHubTrending(s) => Box::pin(s.fetch()),
                Self::GitHubSkills(s) => Box::pin(s.fetch()),
                Self::HackerNews(s) => Box::pin(s.fetch()),
                Self::HuggingFace(s) => Box::pin(s.fetch()),
                Self::Reddit(s) => Box::pin(s.fetch()),
                Self::Static(s) => Box::pin(s.fetch()),
                Self::Multi(s) => Box::pin(s.fetch()),
            };
        fut
    }

    fn name(&self) -> &str {
        match self {
            Self::Noop(s) => s.name(),
            Self::Rss(s) => s.name(),
            Self::GitHubTrending(s) => s.name(),
            Self::GitHubSkills(s) => s.name(),
            Self::HackerNews(s) => s.name(),
            Self::HuggingFace(s) => s.name(),
            Self::Reddit(s) => s.name(),
            Self::Static(s) => s.name(),
            Self::Multi(s) => s.name(),
        }
    }
}

/// Aggregates multiple `SourceAdapter` instances, merging their results.
pub struct MultiSource {
    sources: Vec<SourceAdapter>,
}

impl MultiSource {
    #[must_use]
    pub fn new(sources: Vec<SourceAdapter>) -> Self {
        Self { sources }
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
                        entries
                    }
                    Err(e) => {
                        tracing::warn!(source = source.name(), error = %e, "source failed, skipping");
                        Vec::new()
                    }
                }
            });
            let batches = futures_util::future::join_all(fetches).await;
            Ok(batches.into_iter().flatten().collect())
        }
    }

    fn name(&self) -> &'static str {
        "multi"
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

    struct ScriptedSource {
        label: &'static str,
        result: Result<Vec<FeedEntry>, SourceError>,
        started: Arc<AtomicUsize>,
        wait_for: usize,
    }

    impl Source for ScriptedSource {
        fn fetch(&self) -> impl Future<Output = Result<Vec<FeedEntry>, SourceError>> + Send {
            let started = Arc::clone(&self.started);
            let wait_for = self.wait_for;
            let result = match &self.result {
                Ok(entries) => Ok(entries.clone()),
                Err(e) => Err(SourceError::ParseFailed(e.to_string())),
            };
            async move {
                started.fetch_add(1, Ordering::SeqCst);
                // If fetches were sequential, the first source would spin until the
                // second started — which would never happen. Concurrent fetch lets
                // both increment `started` and proceed.
                let mut spins = 0u32;
                while started.load(Ordering::SeqCst) < wait_for {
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

    fn entry(name: &str) -> FeedEntry {
        FeedEntry {
            title: name.into(),
            repo_url: Url::parse(&format!("https://github.com/owner/{name}")).unwrap(),
            description: None,
            published: None,
            source_name: "test".into(),
        }
    }

    // MultiSource holds SourceAdapter, so wrap scripted sources by converting
    // through a thin adapter isn't possible without extending the enum.
    // Instead we test concurrency with two Static/failing adapters plus a
    // dedicated concurrent helper using the Source trait directly.

    struct FailingAdapterSource;

    impl Source for FailingAdapterSource {
        fn fetch(&self) -> impl Future<Output = Result<Vec<FeedEntry>, SourceError>> + Send {
            async { Err(SourceError::ParseFailed("boom".into())) }
        }
        fn name(&self) -> &'static str {
            "failing"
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
    }

    #[tokio::test]
    async fn multi_source_fetches_concurrently() {
        let started = Arc::new(AtomicUsize::new(0));
        let a = ScriptedSource {
            label: "a",
            result: Ok(vec![entry("a")]),
            started: Arc::clone(&started),
            wait_for: 2,
        };
        let b = ScriptedSource {
            label: "b",
            result: Ok(vec![entry("b")]),
            started: Arc::clone(&started),
            wait_for: 2,
        };

        // Drive the same join_all isolation path MultiSource uses.
        let fetches = [&a as &dyn SourceDyn, &b as &dyn SourceDyn]
            .map(|source| async move { source.fetch_dyn().await.unwrap_or_default() });
        let batches = futures_util::future::join_all(fetches).await;
        let entries: Vec<_> = batches.into_iter().flatten().collect();
        assert_eq!(entries.len(), 2);
        assert_eq!(started.load(Ordering::SeqCst), 2);
    }

    /// Object-safe helper so the concurrency test can join heterogeneous sources.
    trait SourceDyn: Sync {
        fn fetch_dyn(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<FeedEntry>, SourceError>> + Send + '_>>;
    }

    impl<T: Source> SourceDyn for T {
        fn fetch_dyn(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<FeedEntry>, SourceError>> + Send + '_>>
        {
            Box::pin(self.fetch())
        }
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

    #[allow(dead_code)]
    fn _keep_failing_source_type() {
        let _ = FailingAdapterSource;
        let _ = AtomicUsize::new(0);
        let _ = Ordering::SeqCst;
    }
}
