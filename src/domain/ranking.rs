use serde::{Deserialize, Serialize};

use crate::domain::feedback::{ScoreWeights, combined_multiplier};
use crate::domain::model::CrossRefResult;
use crate::infra::url_norm::normalize_parsed_url;

/// Options that shape bot-facing ranked output.
#[derive(Debug, Clone, Default)]
pub struct RankOptions {
    pub only_new: bool,
    pub top: Option<usize>,
    pub min_score: Option<f64>,
}

/// Machine-readable scan/ingest payload written to stdout for bots.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BotOutput {
    pub generated_at: String,
    pub count: usize,
    pub items: Vec<CrossRefResult>,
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
        let url = normalize_parsed_url(&result.analysis.candidate.entry.repo_url);
        if is_ignored(&url) || is_ignored(result.analysis.candidate.entry.repo_url.as_str()) {
            return false;
        }
        if opts.only_new
            && (is_seen(&url) || is_seen(result.analysis.candidate.entry.repo_url.as_str()))
        {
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

    if let Some(n) = opts.top {
        results.truncate(n);
    }

    results
}

/// Build a stable JSON payload, including the empty-items case.
#[must_use]
pub fn bot_output(items: Vec<CrossRefResult>) -> BotOutput {
    BotOutput {
        generated_at: chrono::Utc::now().to_rfc3339(),
        count: items.len(),
        items,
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
        CrossRefResult {
            analysis: AnalysisResult {
                candidate: RepoCandidate {
                    entry: FeedEntry {
                        title: name.into(),
                        repo_url: Url::parse(&format!("https://github.com/owner/{name}")).unwrap(),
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
}
