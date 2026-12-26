use url::Url;

/// Normalize a repository URL for deduplication and seen-store lookups.
///
/// GitHub URLs collapse to `https://github.com/{owner}/{repo}` (`.git` stripped).
/// Other URLs keep scheme + host + path without a trailing slash.
#[must_use]
pub fn normalize_repo_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let url = Url::parse(trimmed).ok()?;
    Some(normalize_parsed_url(&url))
}

/// Normalize an already-parsed URL.
#[must_use]
pub fn normalize_parsed_url(url: &Url) -> String {
    if url.host_str() == Some("github.com")
        && let Some((owner, repo)) = github_owner_repo(url)
    {
        return format!("https://github.com/{owner}/{repo}");
    }

    let mut normalized = url.clone();
    normalized.set_fragment(None);
    normalized.set_query(None);
    let mut s = normalized.to_string();
    if s.ends_with('/') {
        s.pop();
    }
    s
}

/// Parse `owner` and `repo` from a GitHub URL.
#[must_use]
pub fn github_owner_repo(url: &Url) -> Option<(String, String)> {
    if url.host_str() != Some("github.com") {
        return None;
    }
    let mut segments = url.path_segments()?;
    let owner = segments.next().filter(|s| !s.is_empty())?;
    let repo = segments.next().filter(|s| !s.is_empty())?;
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    Some((owner.to_string(), repo.to_string()))
}

/// Parse `owner`/`name` from a Hugging Face URL (`/models/org/name`, `/org/name`, …).
#[must_use]
pub fn huggingface_owner_repo(url: &Url) -> Option<(String, String)> {
    let host = url.host_str()?;
    if host != "huggingface.co" && host != "hf.co" {
        return None;
    }
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        ["models" | "datasets" | "spaces", owner, name, ..] => {
            Some(((*owner).to_string(), (*name).to_string()))
        }
        ["papers", id, ..] => Some(("papers".to_string(), (*id).to_string())),
        [owner, name, ..] if *owner != "api" => Some(((*owner).to_string(), (*name).to_string())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_url_strips_git_suffix_and_extra_path() {
        assert_eq!(
            normalize_repo_url("https://github.com/owner/repo.git").as_deref(),
            Some("https://github.com/owner/repo")
        );
        assert_eq!(
            normalize_repo_url("https://github.com/owner/repo/tree/main").as_deref(),
            Some("https://github.com/owner/repo")
        );
    }

    #[test]
    fn empty_and_invalid_urls_return_none() {
        assert!(normalize_repo_url("").is_none());
        assert!(normalize_repo_url("not a url").is_none());
    }

    #[test]
    fn huggingface_model_url_parses_owner_name() {
        let url = Url::parse("https://huggingface.co/meta-llama/Llama-3.1-8B").unwrap();
        assert_eq!(
            huggingface_owner_repo(&url),
            Some(("meta-llama".into(), "Llama-3.1-8B".into()))
        );
    }
}
