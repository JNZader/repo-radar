use serde::Deserialize;
use url::Url;

use crate::domain::model::FeedEntry;
use crate::infra::error::SourceError;
use crate::infra::url_norm::{github_owner_repo, normalize_parsed_url};

/// One item accepted by `repo-radar ingest` JSON input.
#[derive(Debug, Clone, Deserialize)]
pub struct IngestItem {
    pub url: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub source_url: Option<String>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
}

/// Parse newline-delimited URLs or a JSON array of ingest items.
///
/// # Errors
///
/// Returns `SourceError::ParseFailed` when JSON is present but invalid.
pub fn parse_ingest_input(raw: &str, source_label: &str) -> Result<Vec<FeedEntry>, SourceError> {
    let trimmed = raw.trim().trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    if trimmed.starts_with('[') {
        let items: Vec<IngestItem> = serde_json::from_str(trimmed)
            .map_err(|e| SourceError::ParseFailed(format!("ingest JSON: {e}")))?;
        return Ok(items
            .into_iter()
            .filter_map(|item| ingest_item_to_entry(item, source_label))
            .collect());
    }

    let mut entries = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(entry) = url_to_entry(line, None, None, source_label) {
            entries.push(entry);
        } else {
            eprintln!("Warning: skipping malformed ingest line: {line}");
        }
    }
    Ok(entries)
}

fn ingest_item_to_entry(item: IngestItem, source_label: &str) -> Option<FeedEntry> {
    let mut description = item.summary.clone();
    if let Some(tags) = item.tags.as_ref()
        && !tags.is_empty()
    {
        let tag_text = tags.join(", ");
        description = Some(match description {
            Some(existing) if !existing.is_empty() => format!("{existing} [{tag_text}]"),
            _ => tag_text,
        });
    }
    if let Some(source_url) = item.source_url.as_deref()
        && !source_url.is_empty()
    {
        description = Some(match description {
            Some(existing) => format!("{existing} (via {source_url})"),
            None => format!("via {source_url}"),
        });
    }
    url_to_entry(&item.url, item.title, description, source_label)
}

fn url_to_entry(
    raw_url: &str,
    title: Option<String>,
    description: Option<String>,
    source_label: &str,
) -> Option<FeedEntry> {
    let parsed = Url::parse(raw_url.trim()).ok()?;
    let normalized = normalize_parsed_url(&parsed);
    let repo_url = Url::parse(&normalized).ok()?;
    let fallback_title = github_owner_repo(&repo_url)
        .map(|(o, r)| format!("{o}/{r}"))
        .unwrap_or_else(|| repo_url.path().trim_matches('/').to_string());

    Some(FeedEntry {
        title: title.filter(|t| !t.is_empty()).unwrap_or(fallback_title),
        repo_url,
        description,
        published: None,
        source_name: source_label.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_newline_delimited_urls() {
        let raw = "https://github.com/owner/one\nhttps://github.com/owner/two.git\n\n# comment\n";
        let entries = parse_ingest_input(raw, "x-social").unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].repo_url.as_str(), "https://github.com/owner/one");
        assert_eq!(entries[1].repo_url.as_str(), "https://github.com/owner/two");
        assert_eq!(entries[0].source_name, "x-social");
    }

    #[test]
    fn parses_json_array_with_optional_fields() {
        let raw = r#"[
            {"url":"https://github.com/acme/tool","title":"Tool","summary":"A CLI","tags":["cli","rust"]},
            {"url":"https://github.com/acme/lib/tree/main"}
        ]"#;
        let entries = parse_ingest_input(raw, "manual").unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].title, "Tool");
        assert!(entries[0].description.as_deref().unwrap().contains("cli"));
        assert_eq!(entries[1].repo_url.as_str(), "https://github.com/acme/lib");
    }

    #[test]
    fn invalid_json_returns_error() {
        let err = parse_ingest_input("[{bad", "x").unwrap_err();
        assert!(err.to_string().contains("ingest JSON"));
    }

    #[test]
    fn empty_input_returns_empty_vec() {
        assert!(parse_ingest_input("  \n", "x").unwrap().is_empty());
    }

    #[test]
    fn strips_utf8_bom_before_json_detection() {
        let raw = "\u{feff}[{\"url\":\"https://github.com/acme/tool\"}]";
        let entries = parse_ingest_input(raw, "manual").unwrap();
        assert_eq!(entries.len(), 1);
    }
}
