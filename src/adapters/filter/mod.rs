#![allow(clippy::manual_async_fn)] // Trait uses RPITIT pattern, impls must match

pub mod github_metadata;
pub mod passthrough;

use std::future::Future;

use crate::domain::filter::Filter;
use crate::domain::model::{FeedEntry, RepoCandidate};
use crate::infra::error::FilterError;
use crate::infra::url_norm::github_owner_repo;

pub use self::github_metadata::GitHubMetadataFilter;
pub use self::passthrough::PassThroughFilter;

/// A no-op filter that returns an empty candidate list.
#[derive(Debug, Clone)]
pub struct NoopFilter;

impl Filter for NoopFilter {
    fn filter(
        &self,
        _entries: Vec<FeedEntry>,
    ) -> impl Future<Output = Result<Vec<RepoCandidate>, FilterError>> + Send {
        async { Ok(Vec::new()) }
    }
}

/// Enum dispatch wrapper for all filter implementations.
pub enum FilterAdapter {
    Noop(NoopFilter),
    GitHubMetadata(Box<GitHubMetadataFilter>),
    PassThrough(PassThroughFilter),
    /// GitHub API enrichment for github.com URLs; URL-only candidates otherwise.
    Hybrid {
        github: Box<GitHubMetadataFilter>,
        passthrough: PassThroughFilter,
    },
}

impl Filter for FilterAdapter {
    fn filter(
        &self,
        entries: Vec<FeedEntry>,
    ) -> impl Future<Output = Result<Vec<RepoCandidate>, FilterError>> + Send {
        async move {
            match self {
                Self::Noop(f) => f.filter(entries).await,
                Self::GitHubMetadata(f) => f.filter(entries).await,
                Self::PassThrough(f) => f.filter(entries).await,
                Self::Hybrid {
                    github,
                    passthrough,
                } => {
                    let mut gh_entries = Vec::new();
                    let mut other_entries = Vec::new();
                    for entry in entries {
                        if github_owner_repo(&entry.repo_url).is_some() {
                            gh_entries.push(entry);
                        } else {
                            other_entries.push(entry);
                        }
                    }
                    let mut candidates = match github.filter(gh_entries).await {
                        Ok(found) => found,
                        Err(e) => {
                            tracing::warn!(error = %e, "GitHub metadata filter failed; keeping non-GitHub items");
                            Vec::new()
                        }
                    };
                    candidates.extend(passthrough.filter(other_entries).await?);
                    Ok(candidates)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::FilterConfig;
    use url::Url;
    use wiremock::matchers::{method, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn hybrid_keeps_huggingface_items_when_github_api_fails() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"/repos/.*"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let octocrab = octocrab::Octocrab::builder()
            .base_uri(server.uri())
            .unwrap()
            .build()
            .unwrap();
        let github = GitHubMetadataFilter::with_octocrab(FilterConfig::default(), octocrab);
        let filter = FilterAdapter::Hybrid {
            github: Box::new(github),
            passthrough: PassThroughFilter,
        };
        let entries = vec![
            FeedEntry {
                title: "rust".into(),
                repo_url: Url::parse("https://github.com/rust-lang/rust").unwrap(),
                description: None,
                published: None,
                source_name: "rss".into(),
            },
            FeedEntry {
                title: "gpt2".into(),
                repo_url: Url::parse("https://huggingface.co/gpt2").unwrap(),
                description: Some("model".into()),
                published: None,
                source_name: "huggingface-models".into(),
            },
        ];
        let candidates = filter.filter(entries).await.unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].owner, "hf:model");
        assert_eq!(candidates[0].repo_name, "gpt2");
    }
}
