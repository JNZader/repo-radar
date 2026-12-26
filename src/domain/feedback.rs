use serde::{Deserialize, Serialize};

/// User (or bot) verdict on a discovered item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FeedbackVerdict {
    Useful,
    Ignore,
}

impl FeedbackVerdict {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Useful => "useful",
            Self::Ignore => "ignore",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "useful" => Some(Self::Useful),
            "ignore" => Some(Self::Ignore),
            _ => None,
        }
    }
}

/// A persisted feedback record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FeedbackRecord {
    pub url: String,
    pub verdict: FeedbackVerdict,
    pub note: Option<String>,
    pub topics: Vec<String>,
    pub source_name: Option<String>,
}

/// Bounded multiplicative scoring weights learned from feedback.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ScoreWeights {
    pub topics: Vec<(String, f64)>,
    pub sources: Vec<(String, f64)>,
}

/// Lowest allowed learned weight.
pub const WEIGHT_MIN: f64 = 0.5;
/// Highest allowed learned weight.
pub const WEIGHT_MAX: f64 = 1.5;
/// Per-feedback adjustment step.
pub const WEIGHT_DELTA: f64 = 0.05;
/// Neutral weight when no feedback has been recorded.
pub const WEIGHT_NEUTRAL: f64 = 1.0;

/// Gently nudge a weight up (`useful`) or down (`ignore`), clamped to `[WEIGHT_MIN, WEIGHT_MAX]`.
#[must_use]
pub fn adjust_weight(current: f64, verdict: FeedbackVerdict) -> f64 {
    let next = match verdict {
        FeedbackVerdict::Useful => current + WEIGHT_DELTA,
        FeedbackVerdict::Ignore => current - WEIGHT_DELTA,
    };
    next.clamp(WEIGHT_MIN, WEIGHT_MAX)
}

/// Look up a weight by key (case-insensitive). Missing keys are neutral (`1.0`).
#[must_use]
pub fn lookup_weight(entries: &[(String, f64)], key: &str) -> f64 {
    entries
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, w)| *w)
        .unwrap_or(WEIGHT_NEUTRAL)
}

/// Combine topic and source weights into a single multiplier in `[WEIGHT_MIN, WEIGHT_MAX]`.
#[must_use]
pub fn combined_multiplier(topics: &[String], source_name: &str, weights: &ScoreWeights) -> f64 {
    let topic_mult = if topics.is_empty() {
        WEIGHT_NEUTRAL
    } else {
        let sum: f64 = topics
            .iter()
            .map(|t| lookup_weight(&weights.topics, t))
            .sum();
        sum / topics.len() as f64
    };
    let source_mult = lookup_weight(&weights.sources, source_name);
    (topic_mult * source_mult).clamp(WEIGHT_MIN, WEIGHT_MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn useful_increases_weight_but_caps_at_max() {
        let mut w = WEIGHT_NEUTRAL;
        for _ in 0..50 {
            w = adjust_weight(w, FeedbackVerdict::Useful);
        }
        assert!((w - WEIGHT_MAX).abs() < f64::EPSILON);
        assert!(w <= WEIGHT_MAX);
    }

    #[test]
    fn ignore_decreases_weight_but_floors_at_min() {
        let mut w = WEIGHT_NEUTRAL;
        for _ in 0..50 {
            w = adjust_weight(w, FeedbackVerdict::Ignore);
        }
        assert!((w - WEIGHT_MIN).abs() < f64::EPSILON);
        assert!(w >= WEIGHT_MIN);
        assert!(w > 0.0, "weights must never go negative");
    }

    #[test]
    fn combined_multiplier_averages_topic_weights() {
        let weights = ScoreWeights {
            topics: vec![("cli".into(), 1.2), ("rust".into(), 0.8)],
            sources: vec![("hackernews".into(), 1.1)],
        };
        let m = combined_multiplier(&["cli".into(), "rust".into()], "hackernews", &weights);
        // avg(1.2, 0.8) * 1.1 = 1.1
        assert!((m - 1.1).abs() < 1e-9, "got {m}");
    }

    #[test]
    fn missing_keys_are_neutral() {
        let weights = ScoreWeights::default();
        let m = combined_multiplier(&["unknown".into()], "rss", &weights);
        assert!((m - 1.0).abs() < f64::EPSILON);
    }
}
