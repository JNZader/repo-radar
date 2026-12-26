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
                    let mut candidates = github.filter(gh_entries).await?;
                    candidates.extend(passthrough.filter(other_entries).await?);
                    Ok(candidates)
                }
            }
        }
    }
}
