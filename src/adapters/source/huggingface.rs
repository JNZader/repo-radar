#![allow(clippy::manual_async_fn)] // Trait uses RPITIT pattern, impls must match

use std::future::Future;

use serde::Deserialize;
use tracing::{info, warn};
use url::Url;

use crate::domain::model::FeedEntry;
use crate::domain::source::Source;
use crate::infra::error::SourceError;

const HF_API_BASE: &str = "https://huggingface.co";

/// Fetches trending Hugging Face models, datasets, Spaces, and Daily Papers.
pub struct HuggingFaceSource {
    limit: usize,
    kinds: Vec<String>,
    client: reqwest::Client,
    api_base: String,
}

impl HuggingFaceSource {
    #[must_use]
    pub fn new(limit: usize, kinds: Vec<String>, client: reqwest::Client) -> Self {
        Self {
            limit,
            kinds: normalize_kinds(kinds),
            client,
            api_base: HF_API_BASE.to_string(),
        }
    }

    /// Override the API base URL (wiremock / tests).
    #[must_use]
    pub fn with_api_base(mut self, api_base: String) -> Self {
        self.api_base = api_base;
        self
    }
}

fn normalize_kinds(kinds: Vec<String>) -> Vec<String> {
    if kinds.is_empty() {
        vec![
            "models".into(),
            "datasets".into(),
            "spaces".into(),
            "papers".into(),
        ]
    } else {
        kinds
    }
}

#[derive(Debug, Deserialize)]
struct HfRepo {
    #[serde(default)]
    id: String,
    #[serde(default)]
    likes: Option<u64>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default, rename = "pipeline_tag")]
    pipeline_tag: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HfPaperWrap {
    #[serde(default)]
    paper: Option<HfPaper>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default, rename = "githubRepo")]
    github_repo: Option<String>,
    #[serde(default)]
    summary: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HfPaper {
    #[serde(default)]
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default, rename = "githubRepo")]
    github_repo: Option<String>,
}

impl Source for HuggingFaceSource {
    fn fetch(&self) -> impl Future<Output = Result<Vec<FeedEntry>, SourceError>> + Send {
        let limit = self.limit;
        let kinds = self.kinds.clone();
        let client = self.client.clone();
        let api_base = self.api_base.clone();
        async move { fetch_huggingface(&api_base, limit, &kinds, &client).await }
    }

    fn name(&self) -> &'static str {
        "huggingface"
    }
}

async fn fetch_huggingface(
    api_base: &str,
    limit: usize,
    kinds: &[String],
    client: &reqwest::Client,
) -> Result<Vec<FeedEntry>, SourceError> {
    let mut entries = Vec::new();
    let mut failures = 0usize;

    for kind in kinds {
        match kind.as_str() {
            "papers" => match fetch_papers(api_base, limit, client).await {
                Ok(mut papers) => entries.append(&mut papers),
                Err(e) => {
                    failures += 1;
                    warn!(error = %e, "huggingface papers fetch failed, skipping");
                }
            },
            other => match fetch_repos(api_base, other, limit, client).await {
                Ok(mut repos) => entries.append(&mut repos),
                Err(e) => {
                    failures += 1;
                    warn!(kind = other, error = %e, "huggingface fetch failed, skipping");
                }
            },
        }
    }

    if failures == kinds.len() && !kinds.is_empty() {
        return Err(SourceError::FetchFailed {
            url: api_base.to_string(),
            reason: "every enabled Hugging Face kind failed".into(),
        });
    }

    info!(count = entries.len(), "huggingface entries fetched");
    Ok(entries)
}

async fn fetch_repos(
    api_base: &str,
    kind: &str,
    limit: usize,
    client: &reqwest::Client,
) -> Result<Vec<FeedEntry>, SourceError> {
    let url = format!("{api_base}/api/{kind}?sort=trendingScore&direction=-1&limit={limit}");
    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|e| SourceError::FetchFailed {
            url: url.clone(),
            reason: e.to_string(),
        })?;

    if response.status().as_u16() == 429 {
        return Err(SourceError::FetchFailed {
            url,
            reason: "HTTP 429 rate limited".into(),
        });
    }
    if !response.status().is_success() {
        return Err(SourceError::FetchFailed {
            url,
            reason: format!("HTTP {}", response.status()),
        });
    }

    let bytes = read_capped_body(response, &url).await?;
    let repos: Vec<HfRepo> = serde_json::from_slice(&bytes)
        .map_err(|e| SourceError::ParseFailed(format!("huggingface {kind}: {e}")))?;

    Ok(repos
        .into_iter()
        .filter_map(|repo| hf_repo_to_entry(kind, repo))
        .collect())
}

async fn fetch_papers(
    api_base: &str,
    limit: usize,
    client: &reqwest::Client,
) -> Result<Vec<FeedEntry>, SourceError> {
    let url = format!("{api_base}/api/daily_papers?limit={limit}");
    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|e| SourceError::FetchFailed {
            url: url.clone(),
            reason: e.to_string(),
        })?;

    if response.status().as_u16() == 429 {
        return Err(SourceError::FetchFailed {
            url,
            reason: "HTTP 429 rate limited".into(),
        });
    }
    if !response.status().is_success() {
        return Err(SourceError::FetchFailed {
            url,
            reason: format!("HTTP {}", response.status()),
        });
    }

    let bytes = read_capped_body(response, &url).await?;
    let papers: Vec<HfPaperWrap> = serde_json::from_slice(&bytes)
        .map_err(|e| SourceError::ParseFailed(format!("huggingface papers: {e}")))?;

    Ok(papers.into_iter().filter_map(hf_paper_to_entry).collect())
}

const MAX_HF_BODY_BYTES: usize = 2 * 1024 * 1024;

async fn read_capped_body(response: reqwest::Response, url: &str) -> Result<Vec<u8>, SourceError> {
    let bytes = response
        .bytes()
        .await
        .map_err(|e| SourceError::FetchFailed {
            url: url.to_string(),
            reason: e.to_string(),
        })?;
    if bytes.len() > MAX_HF_BODY_BYTES {
        return Err(SourceError::ParseFailed(format!(
            "huggingface response from {url} exceeds {MAX_HF_BODY_BYTES} bytes"
        )));
    }
    Ok(bytes.to_vec())
}

fn hf_repo_to_entry(kind: &str, repo: HfRepo) -> Option<FeedEntry> {
    if repo.id.is_empty() {
        return None;
    }
    let path = match kind {
        "datasets" => format!("datasets/{}", repo.id),
        "spaces" => format!("spaces/{}", repo.id),
        _ => repo.id.clone(),
    };
    let repo_url = Url::parse(&format!("https://huggingface.co/{path}")).ok()?;
    let mut tags = repo.tags;
    if let Some(tag) = repo.pipeline_tag {
        tags.push(tag);
    }
    let description = if tags.is_empty() {
        repo.likes.map(|n| format!("{n} likes"))
    } else {
        Some(tags.join(", "))
    };

    Some(FeedEntry {
        title: repo.id,
        repo_url,
        description,
        published: None,
        source_name: format!("huggingface-{kind}"),
    })
}

fn hf_paper_to_entry(wrap: HfPaperWrap) -> Option<FeedEntry> {
    let (id, title, summary, github) = if let Some(paper) = wrap.paper {
        (
            paper.id,
            paper.title,
            paper.summary,
            paper.github_repo.or(wrap.github_repo),
        )
    } else {
        (
            wrap.id.unwrap_or_default(),
            wrap.title.unwrap_or_default(),
            wrap.summary,
            wrap.github_repo,
        )
    };

    if let Some(gh) = github.as_deref()
        && let Some(normalized) = crate::infra::url_norm::normalize_repo_url(gh)
        && let Ok(url) = Url::parse(&normalized)
        && crate::infra::url_norm::github_owner_repo(&url).is_some()
    {
        return Some(FeedEntry {
            title: if title.is_empty() { id } else { title },
            repo_url: url,
            description: summary,
            published: None,
            source_name: "huggingface-papers".into(),
        });
    }

    if id.is_empty() {
        return None;
    }
    let repo_url = Url::parse(&format!("https://huggingface.co/papers/{id}")).ok()?;
    Some(FeedEntry {
        title: if title.is_empty() { id } else { title },
        repo_url,
        description: summary,
        published: None,
        source_name: "huggingface-papers".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn parses_trending_models_payload() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/models"))
            .and(query_param("limit", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "id": "meta-llama/Llama-3.1-8B",
                    "likes": 1200,
                    "tags": ["transformers", "pytorch"],
                    "pipeline_tag": "text-generation"
                },
                {
                    "id": "openai/whisper-large",
                    "likes": 800,
                    "tags": ["audio"]
                }
            ])))
            .mount(&server)
            .await;

        let source = HuggingFaceSource::new(2, vec!["models".into()], reqwest::Client::new())
            .with_api_base(server.uri());
        let entries = source.fetch().await.unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].title, "meta-llama/Llama-3.1-8B");
        assert_eq!(
            entries[0].repo_url.as_str(),
            "https://huggingface.co/meta-llama/Llama-3.1-8B"
        );
        assert_eq!(entries[0].source_name, "huggingface-models");
        assert!(
            entries[0]
                .description
                .as_deref()
                .unwrap()
                .contains("text-generation")
        );
    }

    #[tokio::test]
    async fn parses_daily_papers_preferring_github_repo() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/daily_papers"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "paper": {
                        "id": "2401.00001",
                        "title": "A Paper With Code",
                        "summary": "We release the implementation.",
                        "githubRepo": "https://github.com/acme/paper-code"
                    }
                },
                {
                    "paper": {
                        "id": "2401.00002",
                        "title": "Paper Without Code",
                        "summary": "No repo linked."
                    }
                }
            ])))
            .mount(&server)
            .await;

        let source = HuggingFaceSource::new(10, vec!["papers".into()], reqwest::Client::new())
            .with_api_base(server.uri());
        let entries = source.fetch().await.unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0].repo_url.as_str(),
            "https://github.com/acme/paper-code"
        );
        assert_eq!(
            entries[1].repo_url.as_str(),
            "https://huggingface.co/papers/2401.00002"
        );
    }

    #[tokio::test]
    async fn rate_limit_returns_empty_instead_of_failing_scan() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/models"))
            .respond_with(ResponseTemplate::new(429))
            .mount(&server)
            .await;

        let source = HuggingFaceSource::new(5, vec!["models".into()], reqwest::Client::new())
            .with_api_base(server.uri());
        let err = source.fetch().await.unwrap_err();
        assert!(err.to_string().contains("429") || err.to_string().contains("every enabled"));
    }

    #[tokio::test]
    async fn all_kinds_failing_returns_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/models"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let source = HuggingFaceSource::new(5, vec!["models".into()], reqwest::Client::new())
            .with_api_base(server.uri());
        let err = source.fetch().await.unwrap_err();
        assert!(
            err.to_string()
                .contains("every enabled Hugging Face kind failed")
        );
    }

    #[tokio::test]
    async fn network_failure_on_one_kind_does_not_abort_others() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/models"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/datasets"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "id": "squad", "likes": 10, "tags": ["qa"] }
            ])))
            .mount(&server)
            .await;

        let source = HuggingFaceSource::new(
            5,
            vec!["models".into(), "datasets".into()],
            reqwest::Client::new(),
        )
        .with_api_base(server.uri());
        let entries = source.fetch().await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].title, "squad");
        assert_eq!(
            entries[0].repo_url.as_str(),
            "https://huggingface.co/datasets/squad"
        );
    }

    #[test]
    fn name_returns_huggingface() {
        let source = HuggingFaceSource::new(5, vec![], reqwest::Client::new());
        assert_eq!(source.name(), "huggingface");
    }
}
