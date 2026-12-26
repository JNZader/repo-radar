use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::domain::feedback::{ScoreWeights, combined_multiplier};
use crate::domain::model::CrossRefResult;
use crate::domain::source::{SourceFailure, SourceFetchStatus};
use crate::infra::url_norm::{base_repo_identity, normalize_parsed_url, url_matches_ignore};

/// Options that shape bot-facing ranked output.
#[derive(Debug, Clone, Default)]
pub struct RankOptions {
    pub only_new: bool,
    pub top: Option<usize>,
    pub min_score: Option<f64>,
    pub max_per_source: Option<usize>,
    pub max_per_repo: Option<usize>,
}

/// Machine-readable scan/ingest payload written to stdout for bots.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BotOutput {
    pub generated_at: String,
    pub count: usize,
    pub items: Vec<CrossRefResult>,
    #[serde(default)]
    pub sources_ok: Vec<String>,
    #[serde(default)]
    pub sources_failed: Vec<SourceFailure>,
}

/// Relevance used for ranking: the strongest of cross-ref, semantic, and analysis scores.
#[must_use]
pub fn item_score(result: &CrossRefResult) -> f64 {
    result
        .overall_relevance
        .max(result.analysis.candidate.semantic_score)
        .max(result.analysis.relevance_score)
}

/// Apply learned feedback weights to a result's ranking scores (in place).
pub fn apply_feedback_weights(result: &mut CrossRefResult, weights: &ScoreWeights) {
    let multiplier = combined_multiplier(
        &result.analysis.candidate.topics,
        &result.analysis.candidate.entry.source_name,
        weights,
    );
    result.overall_relevance = (result.overall_relevance * multiplier).clamp(0.0, 1.0);
    result.analysis.candidate.semantic_score =
        (result.analysis.candidate.semantic_score * multiplier).clamp(0.0, 1.0);
    result.analysis.relevance_score =
        (result.analysis.relevance_score * multiplier).clamp(0.0, 1.0);
}

/// Filter, score-adjust, sort, and truncate results for bot consumption.
///
/// Ignored URLs are always dropped. `is_seen` is consulted only when `opts.only_new` is true.
/// Non-finite `min_score` values are treated as invalid and drop every item.
#[must_use]
pub fn rank_results(
    mut results: Vec<CrossRefResult>,
    opts: &RankOptions,
    weights: &ScoreWeights,
    is_seen: impl Fn(&str) -> bool,
    is_ignored: impl Fn(&str) -> bool,
) -> Vec<CrossRefResult> {
    for result in &mut results {
        apply_feedback_weights(result, weights);
    }

    results.retain(|result| {
        let raw = result.analysis.candidate.entry.repo_url.as_str();
        let url = normalize_parsed_url(&result.analysis.candidate.entry.repo_url);
        if url_matches_ignore(&url, &is_ignored) || url_matches_ignore(raw, &is_ignored) {
            return false;
        }
        if opts.only_new && (is_seen(&url) || is_seen(raw)) {
            return false;
        }
        if let Some(min) = opts.min_score
            && (!min.is_finite() || item_score(result) < min)
        {
            return false;
        }
        true
    });

    results.sort_by(|a, b| {
        item_score(b)
            .partial_cmp(&item_score(a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    results = apply_diversity_caps(results, opts.max_per_source, opts.max_per_repo);

    if let Some(n) = opts.top {
        results.truncate(n);
    }

    results
}

/// Keep at most `max_per_source` / `max_per_repo` items, walking score-descending order.
fn apply_diversity_caps(
    results: Vec<CrossRefResult>,
    max_per_source: Option<usize>,
    max_per_repo: Option<usize>,
) -> Vec<CrossRefResult> {
    if max_per_source.is_none() && max_per_repo.is_none() {
        return results;
    }

    let mut source_counts: HashMap<String, usize> = HashMap::new();
    let mut repo_counts: HashMap<String, usize> = HashMap::new();
    let mut kept = Vec::with_capacity(results.len());

    for result in results {
        if let Some(max) = max_per_repo {
            let key = base_repo_identity(&result.analysis.candidate.entry.repo_url);
            if repo_counts.get(&key).copied().unwrap_or(0) >= max {
                continue;
            }
        }
        if let Some(max) = max_per_source {
            let key = result.analysis.candidate.entry.source_name.as_str();
            if source_counts.get(key).copied().unwrap_or(0) >= max {
                continue;
            }
        }
        if max_per_repo.is_some() {
            let key = base_repo_identity(&result.analysis.candidate.entry.repo_url);
            *repo_counts.entry(key).or_insert(0) += 1;
        }
        if max_per_source.is_some() {
            *source_counts
                .entry(result.analysis.candidate.entry.source_name.clone())
                .or_insert(0) += 1;
        }
        kept.push(result);
    }

    kept
}

/// Build a stable JSON payload, including the empty-items case.
#[must_use]
pub fn bot_output(items: Vec<CrossRefResult>) -> BotOutput {
    bot_output_with_sources(items, &SourceFetchStatus::default())
}

/// Build a JSON payload that also reports per-source fetch outcomes.
#[must_use]
pub fn bot_output_with_sources(
    items: Vec<CrossRefResult>,
    status: &SourceFetchStatus,
) -> BotOutput {
    BotOutput {
        generated_at: chrono::Utc::now().to_rfc3339(),
        count: items.len(),
        items,
        sources_ok: status.sources_ok.clone(),
        sources_failed: status.sources_failed.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::feedback::ScoreWeights;
    use crate::domain::model::{
        AnalysisResult, CrossRefResult, FeedEntry, RepoCandidate, RepoCategory,
    };
    use url::Url;

    fn result(name: &str, score: f64, source: &str) -> CrossRefResult {
        result_with_url(
            name,
            score,
            source,
            &format!("https://github.com/owner/{name}"),
        )
    }

    fn result_with_url(name: &str, score: f64, source: &str, url: &str) -> CrossRefResult {
        CrossRefResult {
            analysis: AnalysisResult {
                candidate: RepoCandidate {
                    entry: FeedEntry {
                        title: name.into(),
                        repo_url: Url::parse(url).unwrap(),
                        description: Some("desc".into()),
                        published: None,
                        source_name: source.into(),
                    },
                    stars: 10,
                    language: Some("Rust".into()),
                    topics: vec!["cli".into()],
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
    fn min_score_drops_low_items() {
        let ranked = rank_results(
            vec![result("low", 0.1, "rss"), result("high", 0.9, "rss")],
            &RankOptions {
                min_score: Some(0.5),
                ..RankOptions::default()
            },
            &ScoreWeights::default(),
            |_| false,
            |_| false,
        );
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].analysis.candidate.repo_name, "high");
    }

    #[test]
    fn top_n_truncates_after_sort() {
        let ranked = rank_results(
            vec![
                result("a", 0.2, "rss"),
                result("b", 0.9, "rss"),
                result("c", 0.5, "rss"),
            ],
            &RankOptions {
                top: Some(2),
                ..RankOptions::default()
            },
            &ScoreWeights::default(),
            |_| false,
            |_| false,
        );
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].analysis.candidate.repo_name, "b");
        assert_eq!(ranked[1].analysis.candidate.repo_name, "c");
    }

    #[test]
    fn only_new_filters_seen_and_ignored_are_always_dropped() {
        let ranked = rank_results(
            vec![
                result("seen", 0.9, "rss"),
                result("ignored", 0.8, "rss"),
                result("fresh", 0.7, "rss"),
            ],
            &RankOptions {
                only_new: true,
                ..RankOptions::default()
            },
            &ScoreWeights::default(),
            |url| url.contains("/seen"),
            |url| url.contains("/ignored"),
        );
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].analysis.candidate.repo_name, "fresh");
    }

    #[test]
    fn empty_rank_produces_empty_bot_payload() {
        let ranked = rank_results(
            vec![result("low", 0.01, "rss")],
            &RankOptions {
                min_score: Some(0.9),
                ..RankOptions::default()
            },
            &ScoreWeights::default(),
            |_| false,
            |_| false,
        );
        let payload = bot_output(ranked);
        assert_eq!(payload.count, 0);
        assert!(payload.items.is_empty());
        let json = serde_json::to_value(&payload).unwrap();
        assert!(json["items"].as_array().unwrap().is_empty());
    }

    #[test]
    fn ignored_urls_are_dropped_even_without_only_new() {
        let ranked = rank_results(
            vec![result("ignored", 0.9, "rss"), result("keep", 0.8, "rss")],
            &RankOptions::default(),
            &ScoreWeights::default(),
            |_| false,
            |url| url.contains("/ignored"),
        );
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].analysis.candidate.repo_name, "keep");
    }

    #[test]
    fn non_finite_min_score_drops_all_items() {
        let ranked = rank_results(
            vec![result("high", 0.9, "rss")],
            &RankOptions {
                min_score: Some(f64::NAN),
                ..RankOptions::default()
            },
            &ScoreWeights::default(),
            |_| false,
            |_| false,
        );
        assert!(ranked.is_empty());
    }

    #[test]
    fn max_per_repo_keeps_one_release_tag_before_top() {
        let ranked = rank_results(
            vec![
                result_with_url(
                    "uv-old",
                    0.99,
                    "github-releases",
                    "https://github.com/astral-sh/uv/releases/tag/0.13.12",
                ),
                result_with_url(
                    "uv-new",
                    0.98,
                    "github-releases",
                    "https://github.com/astral-sh/uv/releases/tag/0.13.16",
                ),
                result_with_url(
                    "uv-mid",
                    0.97,
                    "github-releases",
                    "https://github.com/astral-sh/uv/releases/tag/0.13.14",
                ),
                result("other-a", 0.80, "github-trending"),
                result("other-b", 0.70, "hackernews"),
            ],
            &RankOptions {
                top: Some(5),
                max_per_repo: Some(1),
                ..RankOptions::default()
            },
            &ScoreWeights::default(),
            |_| false,
            |_| false,
        );
        assert_eq!(ranked.len(), 3);
        assert_eq!(
            ranked[0].analysis.candidate.entry.repo_url.as_str(),
            "https://github.com/astral-sh/uv/releases/tag/0.13.12"
        );
        let uv_count = ranked
            .iter()
            .filter(|item| {
                item.analysis
                    .candidate
                    .entry
                    .repo_url
                    .as_str()
                    .contains("/astral-sh/uv")
            })
            .count();
        assert_eq!(uv_count, 1);
        assert!(
            ranked
                .iter()
                .any(|item| item.analysis.candidate.repo_name == "other-a")
        );
        assert!(
            ranked
                .iter()
                .any(|item| item.analysis.candidate.repo_name == "other-b")
        );
    }

    #[test]
    fn max_per_source_balances_top_output() {
        let ranked = rank_results(
            vec![
                result("hf-1", 0.99, "huggingface-models"),
                result("hf-2", 0.98, "huggingface-models"),
                result("hf-3", 0.97, "huggingface-models"),
                result("hf-4", 0.96, "huggingface-models"),
                result("gh-1", 0.80, "github-trending"),
                result("gh-2", 0.79, "github-trending"),
                result("hn-1", 0.70, "hackernews"),
                result("rel-1", 0.60, "github-releases"),
            ],
            &RankOptions {
                top: Some(5),
                max_per_source: Some(2),
                ..RankOptions::default()
            },
            &ScoreWeights::default(),
            |_| false,
            |_| false,
        );
        assert_eq!(ranked.len(), 5);
        let mut counts = std::collections::HashMap::<&str, usize>::new();
        for item in &ranked {
            *counts
                .entry(item.analysis.candidate.entry.source_name.as_str())
                .or_insert(0) += 1;
        }
        assert!(counts.values().all(|count| *count <= 2));
        assert_eq!(counts.get("huggingface-models"), Some(&2));
        assert_eq!(counts.get("github-trending"), Some(&2));
        assert_eq!(counts.get("hackernews"), Some(&1));
        assert_eq!(ranked[0].analysis.candidate.repo_name, "hf-1");
        assert_eq!(ranked[1].analysis.candidate.repo_name, "hf-2");
    }

    #[test]
    fn only_new_treats_release_tags_as_distinct() {
        let ranked = rank_results(
            vec![
                result_with_url(
                    "seen-tag",
                    0.9,
                    "github-releases",
                    "https://github.com/owner/repo/releases/tag/v1.0.0",
                ),
                result_with_url(
                    "fresh-tag",
                    0.8,
                    "github-releases",
                    "https://github.com/owner/repo/releases/tag/v1.1.0",
                ),
            ],
            &RankOptions {
                only_new: true,
                ..RankOptions::default()
            },
            &ScoreWeights::default(),
            |url| url.contains("/releases/tag/v1.0.0"),
            |_| false,
        );
        assert_eq!(ranked.len(), 1);
        assert!(
            ranked[0]
                .analysis
                .candidate
                .entry
                .repo_url
                .as_str()
                .contains("v1.1.0")
        );
    }

    #[test]
    fn ignoring_base_repo_suppresses_release_urls() {
        let ranked = rank_results(
            vec![
                result_with_url(
                    "release",
                    0.9,
                    "github-releases",
                    "https://github.com/owner/repo/releases/tag/v1.1.0",
                ),
                result("keep", 0.8, "rss"),
            ],
            &RankOptions::default(),
            &ScoreWeights::default(),
            |_| false,
            |url| url == "https://github.com/owner/repo",
        );
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].analysis.candidate.repo_name, "keep");
    }

    #[test]
    fn ignoring_one_release_keeps_later_tags() {
        let ranked = rank_results(
            vec![
                result_with_url(
                    "old",
                    0.9,
                    "github-releases",
                    "https://github.com/owner/repo/releases/tag/v1.0.0",
                ),
                result_with_url(
                    "new",
                    0.8,
                    "github-releases",
                    "https://github.com/owner/repo/releases/tag/v1.1.0",
                ),
            ],
            &RankOptions::default(),
            &ScoreWeights::default(),
            |_| false,
            |url| url == "https://github.com/owner/repo/releases/tag/v1.0.0",
        );
        assert_eq!(ranked.len(), 1);
        assert!(
            ranked[0]
                .analysis
                .candidate
                .entry
                .repo_url
                .as_str()
                .contains("v1.1.0")
        );
    }
}
