#![allow(clippy::manual_async_fn)] // Trait uses RPITIT pattern, impls must match

use std::future::Future;
use std::time::Duration;

use chrono::{Datelike, Local, NaiveDate, Utc, Weekday};
use serde::Deserialize;
use tracing::{info, warn};
use url::Url;

use crate::config::GitHubSearchQuery;
use crate::domain::model::FeedEntry;
use crate::domain::source::Source;
use crate::infra::error::SourceError;

const GITHUB_API_BASE: &str = "https://api.github.com";
const MAX_RATE_LIMIT_WAIT: Duration = Duration::from_secs(90);
const USER_AGENT: &str = "repo-radar/0.1";

/// Authenticated GitHub repository search driven by configured queries.
pub struct GitHubSearchSource {
    client: reqwest::Client,
    token: Option<String>,
    api_base: String,
    queries: Vec<GitHubSearchQuery>,
    created_within_days: u32,
    monday_created_within_days: Option<u32>,
    min_stars: Option<u64>,
    min_forks: Option<u64>,
    require_license: bool,
    exclude_forks: bool,
    exclude_archived: bool,
    limit: usize,
}

/// Options used to construct [`GitHubSearchSource`].
#[derive(Debug, Clone)]
pub struct GitHubSearchOptions {
    pub queries: Vec<GitHubSearchQuery>,
    pub created_within_days: u32,
    pub monday_created_within_days: Option<u32>,
    pub min_stars: Option<u64>,
    pub min_forks: Option<u64>,
    pub require_license: bool,
    pub exclude_forks: bool,
    pub exclude_archived: bool,
    pub limit: usize,
}

impl GitHubSearchSource {
    #[must_use]
    pub fn new(
        client: reqwest::Client,
        token: Option<String>,
        options: GitHubSearchOptions,
    ) -> Self {
        Self {
            client,
            token,
            api_base: GITHUB_API_BASE.to_string(),
            queries: options.queries,
            created_within_days: options.created_within_days,
            monday_created_within_days: options.monday_created_within_days,
            min_stars: options.min_stars,
            min_forks: options.min_forks,
            require_license: options.require_license,
            exclude_forks: options.exclude_forks,
            exclude_archived: options.exclude_archived,
            limit: options.limit,
        }
    }

    /// Create with a custom API base URL (for tests with wiremock).
    #[cfg(test)]
    #[must_use]
    pub fn new_with_base(
        client: reqwest::Client,
        token: Option<String>,
        options: GitHubSearchOptions,
        api_base: String,
    ) -> Self {
        let mut source = Self::new(client, token, options);
        source.api_base = api_base;
        source
    }
}

/// Resolve a GitHub token for search: `GITHUB_TOKEN`, `GH_TOKEN`, then `gh auth token`.
#[must_use]
pub fn resolve_search_token(fallback: Option<&str>) -> Option<String> {
    for key in ["GITHUB_TOKEN", "GH_TOKEN"] {
        if let Ok(value) = std::env::var(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    if let Some(token) = fallback.map(str::trim).filter(|t| !t.is_empty()) {
        return Some(token.to_string());
    }
    if let Ok(output) = std::process::Command::new("gh")
        .args(["auth", "token"])
        .output()
        && output.status.success()
    {
        let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !token.is_empty() {
            return Some(token);
        }
    }
    None
}

/// Created-within window for `today`, honoring a Monday override.
#[must_use]
pub fn created_window_days(
    created_within_days: u32,
    monday_created_within_days: Option<u32>,
    today: Weekday,
) -> u32 {
    if today == Weekday::Mon {
        monday_created_within_days.unwrap_or(created_within_days)
    } else {
        created_within_days
    }
}

/// Build the GitHub search `q` parameter from a configured query and filters.
#[must_use]
pub fn build_search_query(
    query: &str,
    created_since: NaiveDate,
    min_stars: Option<u64>,
    min_forks: Option<u64>,
    exclude_forks: bool,
    exclude_archived: bool,
) -> String {
    let mut parts = vec![query.trim().to_string()];
    let lower = query.to_ascii_lowercase();
    if !lower.contains("created:") {
        parts.push(format!("created:>={}", created_since.format("%Y-%m-%d")));
    }
    if let Some(stars) = min_stars
        && !lower.contains("stars:")
    {
        parts.push(format!("stars:>={stars}"));
    }
    if let Some(forks) = min_forks
        && !lower.contains("forks:")
    {
        parts.push(format!("forks:>={forks}"));
    }
    if exclude_forks && !lower.contains("fork:") {
        parts.push("fork:false".into());
    }
    if exclude_archived && !lower.contains("archived:") {
        parts.push("archived:false".into());
    }
    parts.join(" ")
}

fn created_since_date(days: u32) -> NaiveDate {
    let today = Local::now().date_naive();
    today - chrono::Duration::days(i64::from(days))
}

#[derive(Debug, Deserialize)]
struct RepoSearchResponse {
    #[serde(default)]
    items: Vec<RepoSearchItem>,
}

#[derive(Debug, Deserialize)]
struct RepoSearchItem {
    full_name: String,
    html_url: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    stargazers_count: u64,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    license: Option<RepoLicense>,
}

#[derive(Debug, Deserialize)]
struct RepoLicense {
    #[serde(default)]
    spdx_id: Option<String>,
    #[serde(default)]
    key: Option<String>,
}

fn license_is_recognized(license: Option<&RepoLicense>) -> bool {
    let Some(license) = license else {
        return false;
    };
    let spdx = license.spdx_id.as_deref().unwrap_or("").trim();
    let key = license.key.as_deref().unwrap_or("").trim();
    let value = if !spdx.is_empty() { spdx } else { key };
    !value.is_empty()
        && !value.eq_ignore_ascii_case("NOASSERTION")
        && !value.eq_ignore_ascii_case("OTHER")
}

impl Source for GitHubSearchSource {
    fn fetch(&self) -> impl Future<Output = Result<Vec<FeedEntry>, SourceError>> + Send {
        let client = self.client.clone();
        let token = self.token.clone();
        let api_base = self.api_base.clone();
        let queries = self.queries.clone();
        let created_within_days = self.created_within_days;
        let monday_created_within_days = self.monday_created_within_days;
        let min_stars = self.min_stars;
        let min_forks = self.min_forks;
        let require_license = self.require_license;
        let exclude_forks = self.exclude_forks;
        let exclude_archived = self.exclude_archived;
        let limit = self.limit;
        async move {
            fetch_search_repos(
                &client,
                token.as_deref(),
                &api_base,
                &queries,
                created_within_days,
                monday_created_within_days,
                min_stars,
                min_forks,
                require_license,
                exclude_forks,
                exclude_archived,
                limit,
            )
            .await
        }
    }

    fn name(&self) -> &'static str {
        "github-search"
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_search_repos(
    client: &reqwest::Client,
    token: Option<&str>,
    api_base: &str,
    queries: &[GitHubSearchQuery],
    created_within_days: u32,
    monday_created_within_days: Option<u32>,
    min_stars: Option<u64>,
    min_forks: Option<u64>,
    require_license: bool,
    exclude_forks: bool,
    exclude_archived: bool,
    limit: usize,
) -> Result<Vec<FeedEntry>, SourceError> {
    let Some(token) = token.filter(|t| !t.is_empty()) else {
        return Err(SourceError::Auth(
            "github_search requires a GitHub token (GITHUB_TOKEN, GH_TOKEN, or gh auth token)"
                .into(),
        ));
    };

    info!(queries = queries.len(), "running GitHub repository search");

    let default_window = created_window_days(
        created_within_days,
        monday_created_within_days,
        Local::now().weekday(),
    );

    let mut entries = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut failures = Vec::new();
    let mut successes = 0usize;

    for query in queries {
        let window = query.created_within_days().unwrap_or(default_window);
        let q = build_search_query(
            query.query_text(),
            created_since_date(window),
            min_stars,
            min_forks,
            exclude_forks,
            exclude_archived,
        );
        let source_name = query
            .name()
            .map(|name| format!("github-search:{name}"))
            .unwrap_or_else(|| "github-search".to_string());

        match search_one_query(client, token, api_base, &q, limit.min(100)).await {
            Ok(items) => {
                successes += 1;
                for item in items {
                    if require_license && !license_is_recognized(item.license.as_ref()) {
                        continue;
                    }
                    if !seen.insert(item.full_name.to_ascii_lowercase()) {
                        continue;
                    }
                    let repo_url = match Url::parse(&item.html_url) {
                        Ok(url) => url,
                        Err(_) => {
                            warn!(repo = %item.full_name, "invalid URL, skipping");
                            continue;
                        }
                    };
                    let published = item
                        .created_at
                        .as_deref()
                        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                        .map(|dt| dt.with_timezone(&Utc));
                    let description = item
                        .description
                        .clone()
                        .or_else(|| Some(format!("{}★", item.stargazers_count)));
                    entries.push(FeedEntry {
                        title: item.full_name,
                        repo_url,
                        description,
                        published,
                        source_name: source_name.clone(),
                    });
                }
            }
            Err(e) => {
                warn!(query = query.query_text(), error = %e, "github_search query failed");
                failures.push(e);
            }
        }
    }

    if successes == 0 {
        if let Some(first) = failures.into_iter().next() {
            return Err(first);
        }
        return Err(SourceError::AllFailed(
            "github_search produced no successful queries".into(),
        ));
    }

    info!(count = entries.len(), "github_search repos discovered");
    Ok(entries)
}

async fn search_one_query(
    client: &reqwest::Client,
    token: &str,
    api_base: &str,
    query: &str,
    per_page: usize,
) -> Result<Vec<RepoSearchItem>, SourceError> {
    match send_search(client, token, api_base, query, per_page).await {
        Ok(items) => Ok(items),
        Err(err) if is_rate_limited(&err) => {
            if let Some(wait) = rate_limit_wait(&err)
                && wait <= MAX_RATE_LIMIT_WAIT
            {
                warn!(
                    wait_secs = wait.as_secs(),
                    "GitHub search rate limited, waiting for reset"
                );
                tokio::time::sleep(wait).await;
                send_search(client, token, api_base, query, per_page).await
            } else {
                Err(err)
            }
        }
        Err(err) => Err(err),
    }
}

fn is_rate_limited(err: &SourceError) -> bool {
    matches!(err, SourceError::RateLimited { .. })
}

fn rate_limit_wait(err: &SourceError) -> Option<Duration> {
    let SourceError::RateLimited { reset_at, .. } = err else {
        return None;
    };
    let reset = chrono::DateTime::parse_from_rfc3339(reset_at)
        .ok()?
        .with_timezone(&Utc);
    let now = Utc::now();
    if reset <= now {
        return Some(Duration::from_secs(0));
    }
    (reset - now).to_std().ok()
}

async fn send_search(
    client: &reqwest::Client,
    token: &str,
    api_base: &str,
    query: &str,
    per_page: usize,
) -> Result<Vec<RepoSearchItem>, SourceError> {
    let url = format!("{api_base}/search/repositories");
    let response = client
        .get(&url)
        .query(&[
            ("q", query),
            ("sort", "stars"),
            ("order", "desc"),
            ("per_page", &per_page.to_string()),
        ])
        .header("Accept", "application/vnd.github.v3+json")
        .header("User-Agent", USER_AGENT)
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .map_err(|e| SourceError::FetchFailed {
            url: url.clone(),
            reason: e.to_string(),
        })?;

    let status = response.status();
    let remaining = header_u32(response.headers(), "x-ratelimit-remaining");
    let reset_at = reset_header(response.headers());
    let retry_after = header_u32(response.headers(), "retry-after");

    if status.as_u16() == 403
        || status.as_u16() == 429
        || remaining == Some(0) && !status.is_success()
    {
        let body = response.text().await.unwrap_or_default();
        let reset = reset_at.unwrap_or_else(|| {
            retry_after
                .map(|secs| (Utc::now() + chrono::Duration::seconds(i64::from(secs))).to_rfc3339())
                .unwrap_or_else(|| "unknown".into())
        });
        return Err(SourceError::RateLimited {
            status: status.as_u16(),
            reset_at: reset,
            reason: if body.is_empty() {
                "GitHub API rate limit exceeded".into()
            } else {
                body
            },
        });
    }

    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(SourceError::HttpStatus {
            status: status.as_u16(),
            reason: body,
        });
    }

    let parsed: RepoSearchResponse = response
        .json()
        .await
        .map_err(|e| SourceError::ParseFailed(e.to_string()))?;
    Ok(parsed.items)
}

fn header_u32(headers: &reqwest::header::HeaderMap, name: &str) -> Option<u32> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
}

fn reset_header(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let raw = headers.get("x-ratelimit-reset")?.to_str().ok()?;
    let ts: i64 = raw.parse().ok()?;
    chrono::DateTime::from_timestamp(ts, 0).map(|dt| dt.to_rfc3339())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::GitHubSearchQuery;
    use serial_test::serial;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn options(queries: Vec<GitHubSearchQuery>) -> GitHubSearchOptions {
        GitHubSearchOptions {
            queries,
            created_within_days: 7,
            monday_created_within_days: Some(14),
            min_stars: Some(10),
            min_forks: None,
            require_license: true,
            exclude_forks: true,
            exclude_archived: true,
            limit: 10,
        }
    }

    fn search_payload() -> serde_json::Value {
        serde_json::json!({
            "total_count": 3,
            "items": [
                {
                    "full_name": "acme/licensed",
                    "html_url": "https://github.com/acme/licensed",
                    "description": "Has MIT",
                    "stargazers_count": 42,
                    "created_at": "2026-12-28T00:00:00Z",
                    "license": { "key": "mit", "spdx_id": "MIT" }
                },
                {
                    "full_name": "acme/unlicensed",
                    "html_url": "https://github.com/acme/unlicensed",
                    "description": "No license",
                    "stargazers_count": 99,
                    "created_at": "2026-12-28T00:00:00Z",
                    "license": null
                },
                {
                    "full_name": "acme/licensed",
                    "html_url": "https://github.com/acme/licensed",
                    "description": "duplicate",
                    "stargazers_count": 42,
                    "created_at": "2026-12-28T00:00:00Z",
                    "license": { "key": "mit", "spdx_id": "MIT" }
                }
            ]
        })
    }

    #[test]
    fn monday_window_uses_override() {
        assert_eq!(created_window_days(7, Some(14), Weekday::Mon), 14);
        assert_eq!(created_window_days(7, Some(14), Weekday::Wed), 7);
        assert_eq!(created_window_days(7, None, Weekday::Mon), 7);
    }

    #[test]
    fn build_search_query_appends_qualifiers() {
        let q = build_search_query(
            "topic:mcp",
            NaiveDate::from_ymd_opt(2026, 12, 23).unwrap(),
            Some(10),
            Some(2),
            true,
            true,
        );
        assert!(q.contains("topic:mcp"));
        assert!(q.contains("created:>=2026-12-23"));
        assert!(q.contains("stars:>=10"));
        assert!(q.contains("forks:>=2"));
        assert!(q.contains("fork:false"));
        assert!(q.contains("archived:false"));
    }

    #[test]
    fn build_search_query_does_not_duplicate_existing_qualifiers() {
        let q = build_search_query(
            "topic:mcp stars:>=50 created:>=2026-01-01",
            NaiveDate::from_ymd_opt(2026, 12, 23).unwrap(),
            Some(10),
            None,
            true,
            true,
        );
        assert_eq!(q.matches("stars:").count(), 1);
        assert_eq!(q.matches("created:").count(), 1);
        assert!(q.contains("stars:>=50"));
    }

    #[tokio::test]
    async fn fetches_licensed_repos_and_dedups() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search/repositories"))
            .and(header("Authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_payload()))
            .mount(&server)
            .await;

        let source = GitHubSearchSource::new_with_base(
            reqwest::Client::new(),
            Some("test-token".into()),
            options(vec![GitHubSearchQuery::Spec {
                query: "topic:mcp".into(),
                name: Some("mcp".into()),
                created_within_days: None,
            }]),
            server.uri(),
        );
        let entries = source.fetch().await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].title, "acme/licensed");
        assert_eq!(entries[0].source_name, "github-search:mcp");
    }

    #[tokio::test]
    async fn missing_token_is_auth_error() {
        let source = GitHubSearchSource::new(
            reqwest::Client::new(),
            None,
            options(vec![GitHubSearchQuery::Text("topic:cli".into())]),
        );
        let err = source.fetch().await.unwrap_err();
        assert!(matches!(err, SourceError::Auth(_)));
        assert_eq!(err.kind(), "auth");
    }

    #[tokio::test]
    async fn rate_limit_without_wait_returns_rate_limited() {
        let server = MockServer::start().await;
        let reset = (Utc::now() + chrono::Duration::hours(1)).timestamp();
        Mock::given(method("GET"))
            .and(path("/search/repositories"))
            .respond_with(
                ResponseTemplate::new(403)
                    .insert_header("x-ratelimit-remaining", "0")
                    .insert_header("x-ratelimit-reset", reset.to_string())
                    .set_body_string("API rate limit exceeded"),
            )
            .mount(&server)
            .await;

        let source = GitHubSearchSource::new_with_base(
            reqwest::Client::new(),
            Some("test-token".into()),
            options(vec![GitHubSearchQuery::Text("topic:cli".into())]),
            server.uri(),
        );
        let err = source.fetch().await.unwrap_err();
        assert!(matches!(err, SourceError::RateLimited { status: 403, .. }));
        assert_eq!(err.status(), Some(403));
        assert!(err.to_string().contains("rate limited"));
    }

    #[tokio::test]
    async fn rate_limit_waits_for_reset_then_retries() {
        let server = MockServer::start().await;
        let reset = Utc::now().timestamp();
        Mock::given(method("GET"))
            .and(path("/search/repositories"))
            .respond_with(
                ResponseTemplate::new(403)
                    .insert_header("x-ratelimit-remaining", "0")
                    .insert_header("x-ratelimit-reset", reset.to_string())
                    .set_body_string("slow down"),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/search/repositories"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_payload()))
            .mount(&server)
            .await;

        let source = GitHubSearchSource::new_with_base(
            reqwest::Client::new(),
            Some("test-token".into()),
            options(vec![GitHubSearchQuery::Text("topic:cli".into())]),
            server.uri(),
        );
        let entries = source.fetch().await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].title, "acme/licensed");
    }

    #[tokio::test]
    async fn query_includes_created_and_star_qualifiers() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search/repositories"))
            .and(query_param("sort", "stars"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_payload()))
            .mount(&server)
            .await;

        let source = GitHubSearchSource::new_with_base(
            reqwest::Client::new(),
            Some("test-token".into()),
            options(vec![GitHubSearchQuery::Text("topic:iot".into())]),
            server.uri(),
        );
        source.fetch().await.unwrap();
        let requests = server.received_requests().await.unwrap();
        let q = requests[0]
            .url
            .query_pairs()
            .find(|(k, _)| k == "q")
            .map(|(_, v)| v.into_owned())
            .unwrap();
        assert!(q.contains("topic:iot"), "q was {q}");
        assert!(q.contains("created:>="), "q was {q}");
        assert!(q.contains("stars:>=10"), "q was {q}");
        assert!(q.contains("fork:false"), "q was {q}");
        assert!(q.contains("archived:false"), "q was {q}");
    }

    #[test]
    #[serial]
    fn resolve_search_token_prefers_github_token_env() {
        unsafe { std::env::set_var("GITHUB_TOKEN", "from-github-token") };
        unsafe { std::env::set_var("GH_TOKEN", "from-gh-token") };
        let token = resolve_search_token(Some("fallback"));
        unsafe { std::env::remove_var("GITHUB_TOKEN") };
        unsafe { std::env::remove_var("GH_TOKEN") };
        assert_eq!(token.as_deref(), Some("from-github-token"));
    }

    #[test]
    fn name_returns_github_search() {
        let source = GitHubSearchSource::new(
            reqwest::Client::new(),
            Some("t".into()),
            options(vec![GitHubSearchQuery::Text("q".into())]),
        );
        assert_eq!(source.name(), "github-search");
    }
}
