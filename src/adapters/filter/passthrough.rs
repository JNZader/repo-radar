#![allow(clippy::manual_async_fn)] // Trait uses RPITIT pattern, impls must match

use std::future::Future;

use crate::domain::filter::Filter;
use crate::domain::model::{FeedEntry, RepoCandidate, RepoCategory};
use crate::infra::error::FilterError;
use crate::infra::url_norm::{github_owner_repo, huggingface_owner_repo};

/// Filter that turns feed entries into candidates without calling the GitHub API.
///
/// Used by `ingest` (and tests) when no token is available, and as a fallback
/// for non-GitHub URLs such as Hugging Face model pages.
#[derive(Debug, Clone, Default)]
pub struct PassThroughFilter;

impl Filter for PassThroughFilter {
    fn filter(
        &self,
        entries: Vec<FeedEntry>,
    ) -> impl Future<Output = Result<Vec<RepoCandidate>, FilterError>> + Send {
        async move { Ok(entries.into_iter().filter_map(entry_to_candidate).collect()) }
    }
}

/// Convert a feed entry into a candidate using URL structure only.
#[must_use]
pub fn entry_to_candidate(entry: FeedEntry) -> Option<RepoCandidate> {
    let (owner, repo_name) =
        github_owner_repo(&entry.repo_url).or_else(|| huggingface_owner_repo(&entry.repo_url))?;
    let topics = entry
        .description
        .as_deref()
        .map(extract_bracket_tags)
        .unwrap_or_default();

    Some(RepoCandidate {
        entry,
        stars: 0,
        language: None,
        topics,
        fork: false,
        archived: false,
        owner,
        repo_name,
        category: RepoCategory::default(),
        semantic_score: 0.0,
        pushed_at: None,
    })
}

fn extract_bracket_tags(description: &str) -> Vec<String> {
    let Some(start) = description.rfind('[') else {
        return description
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && !s.contains(' '))
            .take(8)
            .collect();
    };
    let Some(end) = description.rfind(']') else {
        return Vec::new();
    };
    if end <= start {
        return Vec::new();
    }
    description[start + 1..end]
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use url::Url;

    #[tokio::test]
    async fn github_and_hf_urls_become_candidates() {
        let filter = PassThroughFilter;
        let entries = vec![
            FeedEntry {
                title: "tool".into(),
                repo_url: Url::parse("https://github.com/acme/tool").unwrap(),
                description: Some("A CLI [cli, rust]".into()),
                published: None,
                source_name: "ingest".into(),
            },
            FeedEntry {
                title: "Llama".into(),
                repo_url: Url::parse("https://huggingface.co/meta-llama/Llama-3.1-8B").unwrap(),
                description: Some("transformers, pytorch".into()),
                published: None,
                source_name: "huggingface-models".into(),
            },
        ];
        let candidates = filter.filter(entries).await.unwrap();
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].owner, "acme");
        assert_eq!(candidates[0].topics, vec!["cli", "rust"]);
        assert_eq!(candidates[1].owner, "hf:model");
        assert_eq!(candidates[1].repo_name, "meta-llama/Llama-3.1-8B");
    }
}
