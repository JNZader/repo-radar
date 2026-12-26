//! Cross-source candidate deduplication before ranking.

use std::collections::HashMap;

use crate::domain::model::FeedEntry;
use crate::infra::url_norm::normalize_parsed_url;

/// Deduplicate feed entries that refer to the same normalized repository or release URL.
///
/// The first-seen entry is kept as the base record. Later duplicates contribute richer
/// metadata (description, published timestamp, longer title) without changing identity.
#[must_use]
pub fn dedup_feed_entries(entries: Vec<FeedEntry>) -> Vec<FeedEntry> {
    let mut order: Vec<String> = Vec::new();
    let mut by_key: HashMap<String, FeedEntry> = HashMap::new();

    for entry in entries {
        let key = normalize_parsed_url(&entry.repo_url);
        match by_key.get_mut(&key) {
            Some(existing) => merge_richer_metadata(existing, entry),
            None => {
                order.push(key.clone());
                by_key.insert(key, entry);
            }
        }
    }

    order
        .into_iter()
        .filter_map(|key| by_key.remove(&key))
        .collect()
}

fn merge_richer_metadata(existing: &mut FeedEntry, incoming: FeedEntry) {
    if is_blank(existing.description.as_deref()) && !is_blank(incoming.description.as_deref()) {
        existing.description = incoming.description;
    } else if let (Some(current), Some(candidate)) =
        (existing.description.as_ref(), incoming.description.as_ref())
        && candidate.len() > current.len()
    {
        existing.description = incoming.description;
    }

    if existing.published.is_none() {
        existing.published = incoming.published;
    }

    if incoming.title.len() > existing.title.len() {
        existing.title = incoming.title;
    }
}

fn is_blank(value: Option<&str>) -> bool {
    value.is_none_or(|text| text.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use url::Url;

    fn entry(url: &str, title: &str, source: &str, description: Option<&str>) -> FeedEntry {
        FeedEntry {
            title: title.into(),
            repo_url: Url::parse(url).unwrap(),
            description: description.map(str::to_string),
            published: None,
            source_name: source.into(),
        }
    }

    #[test]
    fn same_repo_from_two_sources_collapses_to_one() {
        let deduped = dedup_feed_entries(vec![
            entry(
                "https://github.com/owner/repo",
                "repo",
                "github-trending",
                None,
            ),
            entry(
                "https://www.github.com/Owner/Repo.git",
                "Awesome repo",
                "hackernews",
                Some("A longer description from HN"),
            ),
        ]);
        assert_eq!(deduped.len(), 1);
        assert_eq!(deduped[0].source_name, "github-trending");
        assert_eq!(deduped[0].title, "Awesome repo");
        assert_eq!(
            deduped[0].description.as_deref(),
            Some("A longer description from HN")
        );
    }

    #[test]
    fn distinct_release_tags_are_not_merged() {
        let deduped = dedup_feed_entries(vec![
            entry(
                "https://github.com/owner/repo/releases/tag/v1.0.0",
                "v1.0.0",
                "github-releases",
                None,
            ),
            entry(
                "https://github.com/owner/repo/releases/tag/v1.1.0",
                "v1.1.0",
                "github-releases",
                None,
            ),
        ]);
        assert_eq!(deduped.len(), 2);
    }

    #[test]
    fn first_seen_published_is_filled_from_later_duplicate() {
        let mut first = entry(
            "https://github.com/owner/repo",
            "repo",
            "rss",
            Some("short"),
        );
        let mut second = entry(
            "https://github.com/owner/repo",
            "repo",
            "hackernews",
            Some("short"),
        );
        second.published = Some(Utc.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).unwrap());
        first.published = None;
        let deduped = dedup_feed_entries(vec![first, second]);
        assert_eq!(deduped.len(), 1);
        assert!(deduped[0].published.is_some());
        assert_eq!(deduped[0].source_name, "rss");
    }
}
