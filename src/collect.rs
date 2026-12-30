//! Shared scan/ingest orchestration helpers used by the CLI.

use std::collections::HashSet;
use std::path::Path;

use crate::adapters::source::github_search::resolve_search_token;
use crate::adapters::source::{
    GitHubSearchOptions, GitHubSearchSource, GitHubSkillsSource, GitHubTrendingSource,
    HackerNewsSource, HuggingFaceSource, MultiSource, NoopSource, RedditSource, RssSource,
    SourceAdapter, StaticSource, github_release_feeds,
};
use crate::config::{AppConfig, SourceConfig};
use crate::domain::model::{CrossRefResult, FeedEntry, OwnRepoSummary};
use crate::domain::own_projects::merge_own_projects;
use crate::domain::ranking::{BotOutput, RankOptions, bot_output_with_sources, rank_results};
use crate::domain::source::SourceFetchStatus;
use crate::infra::seen::SeenStore;
use crate::infra::sqlite_kb::SqliteKb;
use crate::infra::url_norm::{normalize_parsed_url, normalize_repo_url, url_matches_ignore};

/// CLI flags shared by `scan` and `ingest`.
#[derive(Debug, Clone, Default)]
pub struct BotFlags {
    pub only_new: bool,
    pub top: Option<usize>,
    pub min_score: Option<f64>,
    pub max_per_source: Option<usize>,
    pub max_per_repo: Option<usize>,
    pub format: Option<String>,
    pub stdout: bool,
    pub no_mark_seen: bool,
}

impl BotFlags {
    #[must_use]
    pub fn rank_options(&self) -> RankOptions {
        RankOptions {
            only_new: self.only_new,
            top: self.top,
            min_score: self.min_score,
            max_per_source: self.max_per_source,
            max_per_repo: self.max_per_repo,
        }
    }

    #[must_use]
    pub fn wants_stdout(&self) -> bool {
        self.stdout || self.format.is_some()
    }

    #[must_use]
    pub fn ranking_requested(&self) -> bool {
        self.only_new
            || self.top.is_some()
            || self.min_score.is_some()
            || self.max_per_source.is_some()
            || self.max_per_repo.is_some()
    }

    /// Pipeline should persist seen URLs only for non-ranking interactive scans.
    #[must_use]
    pub fn persist_seen_in_pipeline(&self) -> bool {
        !self.ranking_requested() && !self.no_mark_seen
    }

    /// Ranking paths mark emitted URLs after output unless `--no-mark-seen` is set.
    #[must_use]
    pub fn should_mark_ranked_seen(&self) -> bool {
        self.ranking_requested() && !self.no_mark_seen
    }

    /// True when scan/ingest is acting as a bot collector rather than interactive deep analysis.
    #[must_use]
    pub fn collector_mode(&self) -> bool {
        self.wants_stdout() || self.ranking_requested()
    }

    #[must_use]
    pub fn output_format<'a>(&'a self, config_default: &'a str) -> &'a str {
        self.format.as_deref().unwrap_or(config_default)
    }

    /// Reject non-finite `--min-score` values.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(min) = self.min_score
            && !min.is_finite()
        {
            return Err("--min-score must be a finite number".into());
        }
        Ok(())
    }
}

/// Disable scan-time deep-analysis cutoffs for collector/bot ranking.
///
/// `--min-score` and `--top` remain the authoritative filters in bot mode.
#[must_use]
pub fn collector_analyzer_config(
    mut config: crate::config::AnalyzerConfig,
    flags: &BotFlags,
    noop_analyzer: bool,
) -> crate::config::AnalyzerConfig {
    if noop_analyzer || flags.collector_mode() {
        config.deep_analysis_top_n = 0;
    }
    config
}

/// Build a `SourceAdapter` from config, supporting both `[[feeds]]` (legacy)
/// and `[[sources]]` (new multi-source).
#[must_use]
pub fn build_source(config: &AppConfig, client: &reqwest::Client) -> SourceAdapter {
    let mut adapters: Vec<SourceAdapter> = Vec::new();

    if !config.feeds.is_empty() {
        adapters.push(SourceAdapter::Rss(RssSource::new(
            config.feeds.clone(),
            client.clone(),
        )));
    }

    for source_cfg in &config.sources {
        match source_cfg {
            SourceConfig::Rss { url, name } => {
                let feed = crate::config::FeedConfig {
                    url: url.clone(),
                    name: name.clone(),
                    limit: None,
                };
                adapters.push(SourceAdapter::Rss(RssSource::new(
                    vec![feed],
                    client.clone(),
                )));
            }
            SourceConfig::GitHubTrending { language, since } => {
                adapters.push(SourceAdapter::GitHubTrending(GitHubTrendingSource::new(
                    language.clone(),
                    since.clone(),
                    client.clone(),
                )));
            }
            SourceConfig::HackerNews { limit, kind } => {
                adapters.push(SourceAdapter::HackerNews(HackerNewsSource::with_kind(
                    *limit,
                    kind.clone(),
                    client.clone(),
                )));
            }
            SourceConfig::Reddit { subreddits, limit } => {
                adapters.push(SourceAdapter::Reddit(RedditSource::new(
                    subreddits.clone(),
                    *limit,
                    client.clone(),
                )));
            }
            SourceConfig::GitHubSkills { limit } => {
                adapters.push(SourceAdapter::GitHubSkills(GitHubSkillsSource::new(
                    client.clone(),
                    config.general.github_token.clone(),
                    *limit,
                )));
            }
            SourceConfig::HuggingFace { limit, kinds } => {
                adapters.push(SourceAdapter::HuggingFace(HuggingFaceSource::new(
                    *limit,
                    kinds.clone(),
                    client.clone(),
                )));
            }
            SourceConfig::GitHubReleases { repos, limit } => {
                adapters.push(SourceAdapter::Rss(RssSource::new(
                    github_release_feeds(repos, *limit),
                    client.clone(),
                )));
            }
            SourceConfig::GitHubSearch {
                queries,
                created_within_days,
                monday_created_within_days,
                min_stars,
                min_forks,
                require_license,
                exclude_forks,
                exclude_archived,
                limit,
            } => {
                adapters.push(SourceAdapter::GitHubSearch(GitHubSearchSource::new(
                    client.clone(),
                    resolve_search_token(config.general.github_token.as_deref()),
                    GitHubSearchOptions {
                        queries: queries.clone(),
                        created_within_days: *created_within_days,
                        monday_created_within_days: *monday_created_within_days,
                        min_stars: *min_stars,
                        min_forks: *min_forks,
                        require_license: *require_license,
                        exclude_forks: *exclude_forks,
                        exclude_archived: *exclude_archived,
                        limit: *limit,
                    },
                )));
            }
        }
    }

    match adapters.len() {
        0 => SourceAdapter::Noop(NoopSource),
        1 => adapters.into_iter().next().expect("len checked == 1"),
        _ => SourceAdapter::Multi(MultiSource::new(adapters)),
    }
}

/// Build a static source from already-parsed ingest entries.
#[must_use]
pub fn ingest_source(entries: Vec<FeedEntry>, label: &str) -> SourceAdapter {
    SourceAdapter::Static(StaticSource::new(entries, label.to_string()))
}

/// Merge GitHub-discovered repos with `[[own_projects]]`.
#[must_use]
pub fn merged_own_repos(
    discovered: Vec<OwnRepoSummary>,
    config: &AppConfig,
) -> Vec<OwnRepoSummary> {
    merge_own_projects(discovered, &config.own_projects)
}

/// Rank pipeline results using bot flags, a pre-scan seen snapshot, and feedback.
///
/// `seen_before` must be captured *before* the pipeline marks new URLs as seen,
/// otherwise `--only-new` would drop the items the scan just discovered.
pub fn apply_bot_ranking(
    results: Vec<CrossRefResult>,
    flags: &BotFlags,
    seen_before: &HashSet<String>,
    kb: Option<&SqliteKb>,
) -> Result<Vec<CrossRefResult>, String> {
    let ignored = load_ignored_set(kb, flags.only_new)?;
    let weights = match kb {
        Some(store) => store.load_weights().map_err(|e| e.to_string())?,
        None => Default::default(),
    };
    let seen_norm: HashSet<String> = seen_before
        .iter()
        .map(|u| normalize_repo_url(u).unwrap_or_else(|| u.clone()))
        .collect();

    Ok(rank_results(
        results,
        &flags.rank_options(),
        &weights,
        |url| {
            let normalized = normalize_repo_url(url).unwrap_or_else(|| url.to_string());
            seen_norm.contains(&normalized) || seen_before.contains(url)
        },
        |url| url_matches_ignore(url, |candidate| ignored.contains(candidate)),
    ))
}

/// Drop ignored URLs without applying `--top` / `--min-score`.
pub fn filter_ignored_results(
    results: Vec<CrossRefResult>,
    kb: Option<&SqliteKb>,
    require_kb: bool,
) -> Result<Vec<CrossRefResult>, String> {
    let ignored = load_ignored_set(kb, require_kb)?;
    Ok(results
        .into_iter()
        .filter(|result| {
            let raw = result.analysis.candidate.entry.repo_url.as_str();
            !url_matches_ignore(raw, |candidate| ignored.contains(candidate))
        })
        .collect())
}

fn load_ignored_set(kb: Option<&SqliteKb>, required: bool) -> Result<HashSet<String>, String> {
    let Some(store) = kb else {
        if required {
            return Err("knowledge base is required to apply ignore/only-new filters".into());
        }
        return Ok(HashSet::new());
    };
    let urls = store
        .ignored_urls()
        .map_err(|e| format!("failed to read ignore list: {e}"))?;
    let _ = required;
    Ok(urls
        .into_iter()
        .map(|u| normalize_repo_url(&u).unwrap_or(u))
        .collect())
}

/// Snapshot currently seen URLs for `--only-new` ranking.
#[must_use]
pub fn snapshot_seen(seen: &SeenStore, urls: impl IntoIterator<Item = String>) -> HashSet<String> {
    urls.into_iter().filter(|u| seen.is_seen(u)).collect()
}

/// Render ranked results for stdout.
pub fn render_stdout(results: &[CrossRefResult], format: &str) -> Result<String, String> {
    render_stdout_with_sources(results, format, &SourceFetchStatus::default())
}

/// Render ranked results, including per-source fetch metadata in JSON payloads.
pub fn render_stdout_with_sources(
    results: &[CrossRefResult],
    format: &str,
    status: &SourceFetchStatus,
) -> Result<String, String> {
    match format {
        "json" => {
            let payload: BotOutput = bot_output_with_sources(results.to_vec(), status);
            serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())
        }
        "console" => Ok(render_console(results)),
        _ => Ok(render_markdown(results)),
    }
}

fn render_console(results: &[CrossRefResult]) -> String {
    if results.is_empty() {
        return "No results to display\n".into();
    }
    let mut out = String::new();
    for (i, result) in results.iter().enumerate() {
        let c = &result.analysis.candidate;
        out.push_str(&format!(
            "{:>2}. {}  score={:.2}  {}\n",
            i + 1,
            c.entry.repo_url,
            crate::domain::ranking::item_score(result),
            c.entry.title
        ));
    }
    out
}

fn render_markdown(results: &[CrossRefResult]) -> String {
    if results.is_empty() {
        return "# repo-radar\n\nNo items.\n".into();
    }
    let mut out = String::from("# repo-radar\n\n");
    for result in results {
        let c = &result.analysis.candidate;
        out.push_str(&format!(
            "- [{}/{}]({}) — score {:.2}\n",
            c.owner,
            c.repo_name,
            c.entry.repo_url,
            crate::domain::ranking::item_score(result)
        ));
    }
    out
}

/// Persist ranked candidates into the SQLite KB without calling an LLM.
pub fn persist_results_to_kb(kb: &SqliteKb, results: &[CrossRefResult]) {
    for result in results {
        if let Err(e) = kb.persist_candidate(&result.analysis.candidate) {
            tracing::warn!(error = %e, "failed to persist candidate to KB");
        }
    }
}

/// Mark result URLs as seen.
pub fn mark_results_seen(seen: &mut SeenStore, results: &[CrossRefResult]) {
    for result in results {
        seen.mark_seen(&normalize_parsed_url(
            &result.analysis.candidate.entry.repo_url,
        ));
        seen.mark_seen(result.analysis.candidate.entry.repo_url.as_str());
    }
}

/// Open the KB if possible and drop ignored URLs from cached consumer results.
#[must_use]
pub fn drop_ignored_cached(
    results: Vec<CrossRefResult>,
    config: &AppConfig,
) -> Vec<CrossRefResult> {
    match SqliteKb::open(&config.kb.db_path) {
        Ok(kb) => filter_ignored_results(results, Some(&kb), false).unwrap_or_else(|e| {
            eprintln!("Warning: {e}");
            Vec::new()
        }),
        Err(e) => {
            eprintln!("Warning: failed to open knowledge base: {e}");
            results
        }
    }
}

/// Resolve the KB path from CLI override or config.
#[must_use]
pub fn resolve_kb_path(config: &AppConfig, override_path: Option<&Path>) -> std::path::PathBuf {
    override_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| config.kb.db_path.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::model::{
        AnalysisResult, CrossRefResult, FeedEntry, RepoCandidate, RepoCategory,
    };
    use url::Url;

    fn sample(name: &str, score: f64) -> CrossRefResult {
        CrossRefResult {
            analysis: AnalysisResult {
                candidate: RepoCandidate {
                    entry: FeedEntry {
                        title: name.into(),
                        repo_url: Url::parse(&format!("https://github.com/owner/{name}")).unwrap(),
                        description: None,
                        published: None,
                        source_name: "test".into(),
                    },
                    stars: 1,
                    language: None,
                    topics: vec![],
                    fork: false,
                    archived: false,
                    owner: "owner".into(),
                    repo_name: name.into(),
                    category: RepoCategory::default(),
                    semantic_score: score,
                    pushed_at: None,
                },
                summary: String::new(),
                key_features: vec![],
                tech_stack: vec![],
                relevance_score: score,
            },
            matched_repos: vec![],
            ideas: vec![],
            overall_relevance: score,
        }
    }

    #[test]
    fn json_stdout_empty_payload_has_items_array() {
        let rendered = render_stdout(&[], "json").unwrap();
        let value: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(value["count"], 0);
        assert!(value["items"].as_array().unwrap().is_empty());
        assert!(value["sources_ok"].as_array().unwrap().is_empty());
        assert!(value["sources_failed"].as_array().unwrap().is_empty());
    }

    #[test]
    fn apply_bot_ranking_honors_top_and_min_score() {
        let flags = BotFlags {
            top: Some(1),
            min_score: Some(0.4),
            ..BotFlags::default()
        };
        let ranked = apply_bot_ranking(
            vec![sample("low", 0.1), sample("high", 0.9), sample("mid", 0.5)],
            &flags,
            &HashSet::new(),
            None,
        )
        .unwrap();
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].analysis.candidate.repo_name, "high");
    }

    #[test]
    fn only_new_without_kb_is_an_error() {
        let flags = BotFlags {
            only_new: true,
            ..BotFlags::default()
        };
        let err =
            apply_bot_ranking(vec![sample("a", 0.5)], &flags, &HashSet::new(), None).unwrap_err();
        assert!(err.contains("knowledge base"));
    }

    #[test]
    fn collector_mode_disables_deep_analysis_cutoff() {
        let defaults = crate::config::AnalyzerConfig::default();
        assert_eq!(defaults.deep_analysis_top_n, 5);
        assert!((defaults.deep_analysis_min_relevance - 0.15).abs() < f64::EPSILON);

        let bot = BotFlags {
            stdout: true,
            only_new: true,
            top: Some(5),
            min_score: Some(0.05),
            format: Some("json".into()),
            ..BotFlags::default()
        };
        let adjusted = collector_analyzer_config(defaults.clone(), &bot, false);
        assert_eq!(adjusted.deep_analysis_top_n, 0);

        let interactive = collector_analyzer_config(defaults.clone(), &BotFlags::default(), false);
        assert_eq!(interactive.deep_analysis_top_n, 5);

        let noop = collector_analyzer_config(defaults, &BotFlags::default(), true);
        assert_eq!(noop.deep_analysis_top_n, 0);
    }
}
