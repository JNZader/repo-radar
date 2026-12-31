#![allow(clippy::manual_async_fn)] // Trait uses RPITIT pattern, impls must match

use std::future::Future;
use std::time::Duration;

use chrono::{Datelike, Days, NaiveDate, Utc, Weekday};
use serde::Deserialize;
use tracing::{info, warn};
use url::Url;

use crate::config::GitHubSearchQuery;
use crate::domain::model::FeedEntry;
use crate::domain::source::{Source, SourceFailure, SourceFetchStatus};
use crate::infra::error::SourceError;

const GITHUB_API_BASE: &str = "https://api.github.com";
const MAX_RATE_LIMIT_WAIT: Duration = Duration::from_secs(90);
const USER_AGENT: &str = "repo-radar/0.1";
/// Upper bound for created-within windows (about 10 years).
pub const MAX_CREATED_WITHIN_DAYS: u32 = 3650;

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
    last_status: std::sync::Mutex<SourceFetchStatus>,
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
            last_status: std::sync::Mutex::new(SourceFetchStatus::default()),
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

/// Extra days added on Monday when `monday_created_within_days` is larger.
#[must_use]
pub fn monday_extra_days(
    created_within_days: u32,
    monday_created_within_days: Option<u32>,
    today: Weekday,
) -> u32 {
    if today != Weekday::Mon {
        return 0;
    }
    monday_created_within_days
        .unwrap_or(created_within_days)
        .saturating_sub(created_within_days)
}

/// Created-within window for `today`, honoring a Monday override.
#[must_use]
pub fn created_window_days(
    created_within_days: u32,
    monday_created_within_days: Option<u32>,
    today: Weekday,
) -> u32 {
    created_within_days.saturating_add(monday_extra_days(
        created_within_days,
        monday_created_within_days,
        today,
    ))
}

/// Apply the Monday extra-day extension to a base window.
#[must_use]
pub fn apply_monday_window(base_days: u32, extra_days: u32) -> u32 {
    base_days.saturating_add(extra_days)
}

/// True when `OR` joins GitHub search qualifiers, which the API rejects or
/// treats as matching nothing.
#[must_use]
pub fn query_has_or_with_qualifiers(query: &str) -> bool {
    let tokens: Vec<&str> = query.split_whitespace().collect();
    for window in tokens.windows(3) {
        if window[1].eq_ignore_ascii_case("OR")
            && (is_search_qualifier(window[0]) || is_search_qualifier(window[2]))
        {
            return true;
        }
    }
    false
}

fn is_search_qualifier(token: &str) -> bool {
    let token = token.trim_matches(|c| matches!(c, '(' | ')' | '"' | '\''));
    token.contains(':') && !token.starts_with("http://") && !token.starts_with("https://")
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
        parts.push(format!("created:>{}", created_since.format("%Y-%m-%d")));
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

fn created_since_date(days: u32) -> Result<NaiveDate, SourceError> {
    if days == 0 || days > MAX_CREATED_WITHIN_DAYS {
        return Err(SourceError::ParseFailed(format!(
            "created_within_days {days} is out of range (expected 1..={MAX_CREATED_WITHIN_DAYS})"
        )));
    }
    Utc::now()
        .date_naive()
        .checked_sub_days(Days::new(u64::from(days)))
        .ok_or_else(|| {
            SourceError::ParseFailed(format!(
                "created_within_days {days} overflowed the date window"
            ))
        })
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
        let last_status = &self.last_status;
        async move {
            let outcome = fetch_search_repos(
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
            .await;
            let mut slot = last_status
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match outcome {
                Ok((entries, status)) => {
                    *slot = status;
                    Ok(entries)
                }
                Err((err, status)) => {
                    *slot = status;
                    Err(err)
                }
            }
        }
    }

    fn name(&self) -> &'static str {
        "github-search"
    }

    fn fetch_status(&self) -> SourceFetchStatus {
        self.last_status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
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
) -> Result<(Vec<FeedEntry>, SourceFetchStatus), (SourceError, SourceFetchStatus)> {
    let fail_all = |err: SourceError| {
        let status = SourceFetchStatus {
            sources_ok: Vec::new(),
            sources_failed: vec![SourceFailure::from_error("github-search", &err)],
        };
        (err, status)
    };

    let Some(token) = token.filter(|t| !t.is_empty()) else {
        return Err(fail_all(SourceError::auth(
            "github_search requires a GitHub token (GITHUB_TOKEN, GH_TOKEN, or gh auth token)",
        )));
    };

    info!(queries = queries.len(), "running GitHub repository search");

    let today = Utc::now().weekday();
    let extra_days = monday_extra_days(created_within_days, monday_created_within_days, today);

    let mut entries = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut status = SourceFetchStatus::default();
    let mut first_error: Option<SourceError> = None;
    let per_page = if require_license { 100 } else { limit.min(100) };

    for query in queries {
        let base_window = query.created_within_days().unwrap_or(created_within_days);
        let window = apply_monday_window(base_window, extra_days);
        let source_name = query
            .name()
            .map(|name| format!("github-search:{name}"))
            .unwrap_or_else(|| "github-search".to_string());

        if query_has_or_with_qualifiers(query.query_text()) {
            let err = SourceError::ParseFailed(format!(
                "query '{}' uses OR with a qualifier; GitHub search rejects OR between qualifiers and returns no results when text is mixed with topic:",
                query.query_text()
            ));
            warn!(query = query.query_text(), error = %err, "github_search query rejected");
            status
                .sources_failed
                .push(SourceFailure::from_error(source_name, &err));
            if first_error.is_none() {
                first_error = Some(err);
            }
            continue;
        }

        let created_since = match created_since_date(window) {
            Ok(date) => date,
            Err(err) => {
                status
                    .sources_failed
                    .push(SourceFailure::from_error(source_name, &err));
                if first_error.is_none() {
                    first_error = Some(err);
                }
                continue;
            }
        };
        let q = build_search_query(
            query.query_text(),
            created_since,
            min_stars,
            min_forks,
            exclude_forks,
            exclude_archived,
        );

        match search_one_query(client, token, api_base, &q, per_page).await {
            Ok(items) => {
                status.sources_ok.push(source_name.clone());
                let mut kept = 0usize;
                for item in items {
                    if kept >= limit {
                        break;
                    }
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
                    kept += 1;
                }
            }
            Err(e) => {
                warn!(query = query.query_text(), error = %e, "github_search query failed");
                status
                    .sources_failed
                    .push(SourceFailure::from_error(source_name, &e));
                if first_error.is_none() {
                    first_error = Some(e);
                }
            }
        }
    }

    if status.sources_ok.is_empty() {
        let err = first_error.unwrap_or_else(|| {
            SourceError::AllFailed("github_search produced no successful queries".into())
        });
        return Err((err, status));
    }

    info!(count = entries.len(), "github_search repos discovered");
    Ok((entries, status))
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

    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        if is_rate_limit_response(status.as_u16(), remaining, retry_after, &body) {
            let reset = reset_at.unwrap_or_else(|| {
                retry_after
                    .map(|secs| {
                        (Utc::now() + chrono::Duration::seconds(i64::from(secs))).to_rfc3339()
                    })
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
        if status.as_u16() == 401 || status.as_u16() == 403 {
            return Err(SourceError::auth_status(
                status.as_u16(),
                format!("GitHub API returned {status}: {body}"),
            ));
        }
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

fn is_rate_limit_response(
    status: u16,
    remaining: Option<u32>,
    retry_after: Option<u32>,
    body: &str,
) -> bool {
    if status == 429 {
        return true;
    }
    if status != 403 {
        return false;
    }
    remaining == Some(0)
        || retry_after.is_some()
        || body.to_ascii_lowercase().contains("rate limit")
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
        assert!(q.contains("created:>2026-12-23"));
        assert!(q.contains("stars:>=10"));
        assert!(q.contains("forks:>=2"));
        assert!(q.contains("fork:false"));
        assert!(q.contains("archived:false"));
    }

    #[test]
    fn build_search_query_does_not_duplicate_existing_qualifiers() {
        let q = build_search_query(
            "topic:mcp stars:>=50 created:>2026-01-01",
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
        assert!(matches!(err, SourceError::Auth { .. }));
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
        assert!(q.contains("created:>"), "q was {q}");
        assert!(!q.contains("created:>="), "q was {q}");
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

    #[test]
    fn monday_extra_days_extends_default_and_per_query_windows() {
        assert_eq!(monday_extra_days(7, Some(14), Weekday::Mon), 7);
        assert_eq!(monday_extra_days(7, Some(14), Weekday::Wed), 0);
        assert_eq!(apply_monday_window(3, 7), 10);
        assert_eq!(created_window_days(7, Some(14), Weekday::Mon), 14);
    }

    #[test]
    fn detects_or_between_qualifiers() {
        assert!(query_has_or_with_qualifiers(
            "topic:mcp OR topic:model-context-protocol"
        ));
        assert!(query_has_or_with_qualifiers(
            "topic:mcp OR \"model context protocol\""
        ));
        assert!(query_has_or_with_qualifiers(
            "ai agent OR llm-agent OR topic:ai-agents"
        ));
        assert!(!query_has_or_with_qualifiers(
            "\"model context protocol\" in:name,description,topics"
        ));
        assert!(!query_has_or_with_qualifiers("topic:mcp"));
    }

    #[test]
    fn created_since_date_rejects_overflowing_window() {
        let err = created_since_date(u32::MAX).unwrap_err();
        assert!(matches!(err, SourceError::ParseFailed(_)));
        assert!(created_since_date(7).is_ok());
    }

    #[tokio::test]
    async fn permission_403_is_not_treated_as_rate_limit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search/repositories"))
            .respond_with(
                ResponseTemplate::new(403)
                    .insert_header("x-ratelimit-remaining", "42")
                    .set_body_string("Resource not accessible by integration"),
            )
            .mount(&server)
            .await;

        let source = GitHubSearchSource::new_with_base(
            reqwest::Client::new(),
            Some("bad-token".into()),
            options(vec![GitHubSearchQuery::Text("topic:cli".into())]),
            server.uri(),
        );
        let err = source.fetch().await.unwrap_err();
        assert!(matches!(err, SourceError::Auth { .. }), "got {err}");
        assert_eq!(err.status(), Some(403));
        let status = source.fetch_status();
        assert!(status.sources_ok.is_empty());
        assert_eq!(status.sources_failed.len(), 1);
        assert_eq!(status.sources_failed[0].kind, "auth");
        assert_eq!(status.sources_failed[0].status, Some(403));
    }

    #[tokio::test]
    async fn bare_429_is_classified_as_rate_limited() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search/repositories"))
            .respond_with(ResponseTemplate::new(429))
            .mount(&server)
            .await;

        let source = GitHubSearchSource::new_with_base(
            reqwest::Client::new(),
            Some("test-token".into()),
            options(vec![GitHubSearchQuery::Text("topic:cli".into())]),
            server.uri(),
        );
        let err = source.fetch().await.unwrap_err();
        assert!(
            matches!(err, SourceError::RateLimited { status: 429, .. }),
            "got {err}"
        );
        assert_eq!(err.status(), Some(429));
        assert_eq!(err.kind(), "rate_limited");
    }

    #[tokio::test]
    async fn partial_query_failure_is_recorded() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search/repositories"))
            .respond_with(ResponseTemplate::new(200).set_body_json(search_payload()))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/search/repositories"))
            .respond_with(ResponseTemplate::new(401).set_body_string("Bad credentials"))
            .mount(&server)
            .await;

        let source = GitHubSearchSource::new_with_base(
            reqwest::Client::new(),
            Some("test-token".into()),
            options(vec![
                GitHubSearchQuery::Spec {
                    query: "topic:mcp".into(),
                    name: Some("mcp".into()),
                    created_within_days: None,
                },
                GitHubSearchQuery::Spec {
                    query: "topic:cli".into(),
                    name: Some("cli".into()),
                    created_within_days: None,
                },
            ]),
            server.uri(),
        );
        let entries = source.fetch().await.unwrap();
        assert_eq!(entries.len(), 1);
        let status = source.fetch_status();
        assert_eq!(status.sources_ok, vec!["github-search:mcp".to_string()]);
        assert_eq!(status.sources_failed.len(), 1);
        assert_eq!(status.sources_failed[0].source, "github-search:cli");
    }

    #[tokio::test]
    async fn license_filter_applies_before_per_query_limit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search/repositories"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total_count": 3,
                "items": [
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
                        "description": "Has MIT",
                        "stargazers_count": 42,
                        "created_at": "2026-12-28T00:00:00Z",
                        "license": { "key": "mit", "spdx_id": "MIT" }
                    }
                ]
            })))
            .mount(&server)
            .await;

        let mut opts = options(vec![GitHubSearchQuery::Text("topic:cli".into())]);
        opts.limit = 1;
        let source = GitHubSearchSource::new_with_base(
            reqwest::Client::new(),
            Some("test-token".into()),
            opts,
            server.uri(),
        );
        let entries = source.fetch().await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].title, "acme/licensed");
    }
}
