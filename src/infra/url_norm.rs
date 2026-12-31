use url::Url;

/// First path segments on github.com that are site routes, not repository owners.
const GITHUB_RESERVED_OWNERS: &[&str] = &[
    "about",
    "account",
    "apps",
    "collections",
    "contact",
    "customer-stories",
    "dashboard",
    "discussions",
    "enterprise",
    "events",
    "explore",
    "features",
    "gist",
    "issues",
    "login",
    "logout",
    "marketplace",
    "mobile",
    "new",
    "notifications",
    "orgs",
    "organizations",
    "pricing",
    "pulls",
    "search",
    "security",
    "sessions",
    "settings",
    "sponsors",
    "topics",
    "trending",
    "user-attachments",
    "users",
];

const HF_RESERVED: &[&str] = &[
    "api",
    "blog",
    "docs",
    "pricing",
    "login",
    "join",
    "settings",
    "chat",
    "welcome",
    "privacy",
    "terms",
    "support",
    "organizations",
    "new",
    "search",
    "models",
    "datasets",
    "spaces",
    "papers",
];

/// Hugging Face resource identity used for KB keys and passthrough candidates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HuggingFaceIdentity {
    pub kind: &'static str,
    pub owner: String,
    pub name: String,
}

impl HuggingFaceIdentity {
    /// Stable KB identity such as `hf:model/gpt2` or `hf:dataset/squad`.
    #[must_use]
    pub fn kb_id(&self) -> String {
        if self.owner.is_empty() {
            format!("hf:{}/{}", self.kind, self.name)
        } else {
            format!("hf:{}/{}/{}", self.kind, self.owner, self.name)
        }
    }
}

fn canonical_host(host: &str) -> String {
    let host = host.trim_start_matches("www.").to_ascii_lowercase();
    if host == "hf.co" {
        "huggingface.co".into()
    } else {
        host
    }
}

/// Normalize a repository URL for deduplication and seen-store lookups.
#[must_use]
pub fn normalize_repo_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let url = Url::parse(trimmed).ok()?;
    Some(normalize_parsed_url(&url))
}

/// GitHub release tag from `/owner/repo/releases/tag/<tag>`.
///
/// Extra path segments after the tag are kept so encoded or nested tags stay distinct.
#[must_use]
pub fn github_release_tag(url: &Url) -> Option<String> {
    let host = url.host_str().map(canonical_host)?;
    if host != "github.com" {
        return None;
    }
    let segments: Vec<&str> = url
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect();
    match segments.as_slice() {
        [owner, repo, releases, tag_kw, tag, rest @ ..]
            if !owner.is_empty()
                && !repo.is_empty()
                && releases.eq_ignore_ascii_case("releases")
                && tag_kw.eq_ignore_ascii_case("tag")
                && !tag.is_empty() =>
        {
            let mut value = (*tag).to_string();
            for extra in rest {
                value.push('/');
                value.push_str(extra);
            }
            Some(value)
        }
        _ => None,
    }
}

/// Canonical GitHub `https://github.com/owner/repo` identity, if the URL is a GitHub repo URL.
#[must_use]
pub fn github_base_repo_url(url: &Url) -> Option<String> {
    let (owner, repo) = github_owner_repo(url)?;
    Some(format!(
        "https://github.com/{}/{}",
        owner.to_ascii_lowercase(),
        repo.to_ascii_lowercase()
    ))
}

/// Identity used by `--max-per-repo`: GitHub base repo, otherwise the normalized URL.
#[must_use]
pub fn base_repo_identity(url: &Url) -> String {
    github_base_repo_url(url).unwrap_or_else(|| normalize_parsed_url(url))
}

/// True when `url` is ignored directly, or when it is a GitHub release whose base repo is ignored.
///
/// Ignoring a specific release URL suppresses that release only. Ignoring
/// `https://github.com/owner/repo` suppresses every release of that repository.
#[must_use]
pub fn url_matches_ignore(url: &str, is_ignored: impl Fn(&str) -> bool) -> bool {
    if is_ignored(url) {
        return true;
    }
    let Some(normalized) = normalize_repo_url(url) else {
        return false;
    };
    if normalized != url && is_ignored(&normalized) {
        return true;
    }
    let Ok(parsed) = Url::parse(&normalized) else {
        return false;
    };
    if github_release_tag(&parsed).is_some()
        && let Some(base) = github_base_repo_url(&parsed)
    {
        return is_ignored(&base);
    }
    false
}

/// Normalize an already-parsed URL.
///
/// GitHub release URLs keep `/releases/tag/<tag>` so each tag is a distinct
/// `SeenStore` identity. Other GitHub paths still collapse to `owner/repo`.
#[must_use]
pub fn normalize_parsed_url(url: &Url) -> String {
    let host = url.host_str().map(canonical_host);

    if host.as_deref() == Some("github.com")
        && let Some((owner, repo)) = github_owner_repo(url)
    {
        let owner = owner.to_ascii_lowercase();
        let repo = repo.to_ascii_lowercase();
        if let Some(tag) = github_release_tag(url) {
            return format!("https://github.com/{owner}/{repo}/releases/tag/{tag}");
        }
        return format!("https://github.com/{owner}/{repo}");
    }

    if host.as_deref() == Some("huggingface.co")
        && let Some(id) = huggingface_identity(url)
    {
        let owner = id.owner.to_ascii_lowercase();
        let name = id.name.to_ascii_lowercase();
        return match id.kind {
            "dataset" if owner.is_empty() => {
                format!("https://huggingface.co/datasets/{name}")
            }
            "dataset" => format!("https://huggingface.co/datasets/{owner}/{name}"),
            "space" => format!("https://huggingface.co/spaces/{owner}/{name}"),
            "paper" => format!("https://huggingface.co/papers/{name}"),
            _ if owner.is_empty() => format!("https://huggingface.co/{name}"),
            _ => format!("https://huggingface.co/{owner}/{name}"),
        };
    }

    let mut normalized = url.clone();
    if let Some(host) = host {
        let _ = normalized.set_host(Some(&host));
    }
    normalized.set_fragment(None);
    normalized.set_query(None);
    let mut s = normalized.to_string();
    if s.ends_with('/') {
        s.pop();
    }
    s
}

/// True when two URLs refer to the same normalized resource.
#[must_use]
pub fn urls_equivalent(a: &str, b: &str) -> bool {
    match (normalize_repo_url(a), normalize_repo_url(b)) {
        (Some(left), Some(right)) => left == right,
        _ => a.trim() == b.trim(),
    }
}

/// True when `owner` is a github.com site route rather than a user or org login.
#[must_use]
pub fn is_reserved_github_owner(owner: &str) -> bool {
    GITHUB_RESERVED_OWNERS
        .iter()
        .any(|reserved| owner.eq_ignore_ascii_case(reserved))
}

/// True when `owner`/`repo` look like a real GitHub repository identity.
#[must_use]
pub fn is_github_repo_identity(owner: &str, repo: &str) -> bool {
    !owner.is_empty()
        && !repo.is_empty()
        && !is_reserved_github_owner(owner)
        && owner
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        && repo
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Canonical `https://github.com/owner/repo` URL when `url` identifies a repository.
#[must_use]
pub fn github_repo_url(url: &Url) -> Option<Url> {
    let (owner, repo) = github_owner_repo(url)?;
    Url::parse(&format!("https://github.com/{owner}/{repo}")).ok()
}

/// Extract unique GitHub repository URLs from HTML or plain text.
///
/// Matches `github.com/owner/repo` with optional scheme/`www`, extra path
/// segments, query strings, and trailing punctuation. Reserved site routes
/// such as `/sponsors/USER` are ignored. Results are normalized and deduplicated
/// in first-seen order.
#[must_use]
pub fn extract_github_repos_from_text(text: &str) -> Vec<Url> {
    let mut found = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let lower = text.to_ascii_lowercase();
    let mut search_from = 0usize;

    while let Some(rel) = lower[search_from..].find("github.com/") {
        let host_at = search_from + rel;
        if !is_exact_github_host_prefix(&lower, host_at) {
            search_from = host_at + "github.com/".len();
            continue;
        }
        let path_at = host_at + "github.com/".len();
        let rest = &text[path_at..];
        let end = rest
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '"' | '\'' | '<' | '>' | ')' | ']' | '}' | ',' | ';' | '|'
                    )
            })
            .unwrap_or(rest.len());
        let mut path = rest[..end].trim_end_matches(['.', ':', '!', '?']);
        if let Some((before, _)) = path.split_once('#') {
            path = before;
        }
        if let Some((before, _)) = path.split_once('?') {
            path = before;
        }
        path = path.trim_matches('/');

        let candidate = format!("https://github.com/{path}");
        if let Ok(url) = Url::parse(&candidate)
            && let Some(repo_url) = github_repo_url(&url)
        {
            let key = normalize_parsed_url(&repo_url);
            if seen.insert(key) {
                found.push(repo_url);
            }
        }

        search_from = path_at;
    }

    found
}

/// True when the `github.com/` match is the host `github.com` or `www.github.com`.
fn is_exact_github_host_prefix(lower: &str, host_at: usize) -> bool {
    if host_at == 0 {
        return true;
    }
    let before = &lower[..host_at];
    if before.ends_with("www.") {
        let www_at = before.len() - 4;
        return www_at == 0 || !is_host_char(before.as_bytes()[www_at - 1]);
    }
    !is_host_char(before.as_bytes()[host_at - 1])
}

fn is_host_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-'
}

/// Parse `owner` and `repo` from a GitHub URL.
#[must_use]
pub fn github_owner_repo(url: &Url) -> Option<(String, String)> {
    let host = url.host_str().map(canonical_host)?;
    if host != "github.com" {
        return None;
    }
    let mut segments = url.path_segments()?;
    let owner = segments.next().filter(|s| !s.is_empty())?;
    let repo = segments.next().filter(|s| !s.is_empty())?;
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    if !is_github_repo_identity(owner, repo) {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

/// Parse a Hugging Face URL into a typed identity.
#[must_use]
pub fn huggingface_identity(url: &Url) -> Option<HuggingFaceIdentity> {
    let host = url.host_str().map(canonical_host)?;
    if host != "huggingface.co" {
        return None;
    }
    let segments: Vec<String> = url
        .path_segments()?
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    match segments.as_slice() {
        [datasets, name] if datasets == "datasets" => Some(HuggingFaceIdentity {
            kind: "dataset",
            owner: String::new(),
            name: name.clone(),
        }),
        [datasets, owner, name, ..] if datasets == "datasets" => Some(HuggingFaceIdentity {
            kind: "dataset",
            owner: owner.clone(),
            name: name.clone(),
        }),
        [spaces, owner, name, ..] if spaces == "spaces" => Some(HuggingFaceIdentity {
            kind: "space",
            owner: owner.clone(),
            name: name.clone(),
        }),
        [models, owner, name, ..] if models == "models" => Some(HuggingFaceIdentity {
            kind: "model",
            owner: owner.clone(),
            name: name.clone(),
        }),
        [models, name] if models == "models" => Some(HuggingFaceIdentity {
            kind: "model",
            owner: String::new(),
            name: name.clone(),
        }),
        [papers, id, ..] if papers == "papers" => Some(HuggingFaceIdentity {
            kind: "paper",
            owner: String::new(),
            name: id.clone(),
        }),
        [name] if !HF_RESERVED.contains(&name.as_str()) => Some(HuggingFaceIdentity {
            kind: "model",
            owner: String::new(),
            name: name.clone(),
        }),
        [owner, name, ..] if !HF_RESERVED.contains(&owner.as_str()) => Some(HuggingFaceIdentity {
            kind: "model",
            owner: owner.clone(),
            name: name.clone(),
        }),
        _ => None,
    }
}

/// Parse `owner`/`name` from a Hugging Face URL.
#[must_use]
pub fn huggingface_owner_repo(url: &Url) -> Option<(String, String)> {
    let id = huggingface_identity(url)?;
    let owner = format!("hf:{}", id.kind);
    let name = if id.owner.is_empty() {
        id.name
    } else {
        format!("{}/{}", id.owner, id.name)
    };
    Some((owner, name))
}

/// KB primary key for a discovered URL.
#[must_use]
pub fn kb_identity_key(url: &Url) -> Option<String> {
    if let Some((owner, repo)) = github_owner_repo(url) {
        return Some(format!(
            "{}/{}",
            owner.to_ascii_lowercase(),
            repo.to_ascii_lowercase()
        ));
    }
    huggingface_identity(url).map(|id| id.kb_id().to_ascii_lowercase())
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
    fn github_release_urls_preserve_tag_identity() {
        assert_eq!(
            normalize_repo_url("https://github.com/Astral-sh/UV/releases/tag/0.13.12").as_deref(),
            Some("https://github.com/astral-sh/uv/releases/tag/0.13.12")
        );
        assert_eq!(
            normalize_repo_url("https://WWW.GitHub.com/owner/repo/releases/tag/v1.2.3").as_deref(),
            Some("https://github.com/owner/repo/releases/tag/v1.2.3")
        );
        assert_ne!(
            normalize_repo_url("https://github.com/owner/repo/releases/tag/v1.0.0"),
            normalize_repo_url("https://github.com/owner/repo/releases/tag/v1.1.0")
        );
        assert_eq!(
            normalize_repo_url("https://github.com/owner/repo/releases").as_deref(),
            Some("https://github.com/owner/repo")
        );
    }

    #[test]
    fn github_release_base_identity_groups_tags() {
        let first = Url::parse("https://github.com/astral-sh/uv/releases/tag/0.13.12").unwrap();
        let second = Url::parse("https://github.com/astral-sh/uv/releases/tag/0.13.16").unwrap();
        assert_eq!(
            base_repo_identity(&first),
            "https://github.com/astral-sh/uv"
        );
        assert_eq!(base_repo_identity(&first), base_repo_identity(&second));
        assert_eq!(
            github_owner_repo(&first),
            Some(("astral-sh".into(), "uv".into()))
        );
    }

    #[test]
    fn ignoring_base_repo_matches_release_urls() {
        let ignored = |url: &str| url == "https://github.com/owner/repo";
        assert!(url_matches_ignore(
            "https://github.com/owner/repo/releases/tag/v1.1.0",
            ignored
        ));
        assert!(url_matches_ignore("https://github.com/owner/repo", ignored));
        let ignore_release = |url: &str| url == "https://github.com/owner/repo/releases/tag/v1.0.0";
        assert!(url_matches_ignore(
            "https://github.com/owner/repo/releases/tag/v1.0.0",
            ignore_release
        ));
        assert!(!url_matches_ignore(
            "https://github.com/owner/repo/releases/tag/v1.1.0",
            ignore_release
        ));
        assert!(!url_matches_ignore(
            "https://github.com/owner/repo",
            ignore_release
        ));
    }

    #[test]
    fn github_url_normalizes_www_and_case() {
        assert_eq!(
            normalize_repo_url("https://WWW.GitHub.com/Owner/Repo").as_deref(),
            Some("https://github.com/owner/repo")
        );
        assert!(urls_equivalent(
            "https://www.github.com/Owner/Repo.git",
            "https://github.com/owner/repo"
        ));
    }

    #[test]
    fn empty_and_invalid_urls_return_none() {
        assert!(normalize_repo_url("").is_none());
        assert!(normalize_repo_url("not a url").is_none());
    }

    #[test]
    fn github_reserved_owners_are_not_repositories() {
        for raw in [
            "https://github.com/sponsors/mattpocock",
            "https://github.com/orgs/rust-lang",
            "https://github.com/users/octocat",
            "https://github.com/topics/rust",
            "https://github.com/collections/clean-code",
            "https://github.com/marketplace/actions/checkout",
            "https://github.com/apps/github-actions",
            "https://github.com/settings/profile",
            "https://github.com/user-attachments/assets/abc",
        ] {
            let url = Url::parse(raw).unwrap();
            assert!(
                github_owner_repo(&url).is_none(),
                "{raw} should not parse as a repository"
            );
        }
        let repo = Url::parse("https://github.com/mattpocock/skills").unwrap();
        assert_eq!(
            github_owner_repo(&repo),
            Some(("mattpocock".into(), "skills".into()))
        );
    }

    #[test]
    fn extract_github_repos_from_html_and_text() {
        let text = r#"
            GitHub Repository: https://github.com/companion-inc/feynman.
            Also see <a href="https://www.github.com/Omnigent-AI/omnigent/tree/main">code</a>
            and https://github.com/sponsors/obra plus https://github.com/topics/rust
            duplicate https://github.com/companion-inc/feynman
        "#;
        let repos = extract_github_repos_from_text(text);
        let urls: Vec<_> = repos.iter().map(url::Url::as_str).collect();
        assert_eq!(
            urls,
            vec![
                "https://github.com/companion-inc/feynman",
                "https://github.com/Omnigent-AI/omnigent",
            ]
        );
    }

    #[test]
    fn extract_github_repos_requires_exact_github_host() {
        let text = r#"
            https://docs.github.com/en/get-started
            https://gist.github.com/octocat/aa5a315d61ae9438b18d
            https://api.github.com/repos/cli/cli
            https://github.com/user-attachments/assets/abc123
            https://notgithub.com/owner/repo
            https://github.com/cli/cli
            www.github.com/BurntSushi/ripgrep
        "#;
        let repos = extract_github_repos_from_text(text);
        let urls: Vec<_> = repos.iter().map(url::Url::as_str).collect();
        assert_eq!(
            urls,
            vec![
                "https://github.com/cli/cli",
                "https://github.com/BurntSushi/ripgrep",
            ]
        );
    }

    #[test]
    fn huggingface_model_url_parses_owner_name() {
        let url = Url::parse("https://huggingface.co/meta-llama/Llama-3.1-8B").unwrap();
        assert_eq!(
            huggingface_owner_repo(&url),
            Some(("hf:model".into(), "meta-llama/llama-3.1-8b".into()))
        );
    }

    #[test]
    fn huggingface_single_segment_model_and_dataset_do_not_collide() {
        let model = Url::parse("https://hf.co/gpt2").unwrap();
        let dataset = Url::parse("https://huggingface.co/datasets/gpt2").unwrap();
        assert_eq!(
            huggingface_identity(&model).unwrap().kb_id(),
            "hf:model/gpt2"
        );
        assert_eq!(
            huggingface_identity(&dataset).unwrap().kb_id(),
            "hf:dataset/gpt2"
        );
        assert_ne!(normalize_parsed_url(&model), normalize_parsed_url(&dataset));
    }

    #[test]
    fn huggingface_rejects_reserved_paths() {
        let blog = Url::parse("https://huggingface.co/blog/intro").unwrap();
        let docs = Url::parse("https://huggingface.co/docs/hub").unwrap();
        assert!(huggingface_identity(&blog).is_none());
        assert!(huggingface_identity(&docs).is_none());
    }

    #[test]
    fn huggingface_spaces_require_owner_and_name() {
        let space = Url::parse("https://huggingface.co/spaces/acme/demo").unwrap();
        assert_eq!(
            huggingface_identity(&space).unwrap().kb_id(),
            "hf:space/acme/demo"
        );
    }

    #[test]
    fn huggingface_url_normalizes_owner_and_name_case() {
        assert_eq!(
            normalize_repo_url("https://huggingface.co/datasets/openai/gsm8k").as_deref(),
            Some("https://huggingface.co/datasets/openai/gsm8k")
        );
        assert_eq!(
            normalize_repo_url("https://huggingface.co/datasets/OpenAI/gsm8k").as_deref(),
            Some("https://huggingface.co/datasets/openai/gsm8k")
        );
        assert!(urls_equivalent(
            "https://huggingface.co/datasets/openai/gsm8k",
            "https://huggingface.co/datasets/OpenAI/gsm8k"
        ));
        assert!(urls_equivalent(
            "https://huggingface.co/Meta-Llama/Llama-3.1-8B",
            "https://huggingface.co/meta-llama/llama-3.1-8b"
        ));
        let mixed = Url::parse("https://huggingface.co/datasets/OpenAI/gsm8k").unwrap();
        assert_eq!(
            huggingface_identity(&mixed).unwrap().kb_id(),
            "hf:dataset/openai/gsm8k"
        );
    }
}
