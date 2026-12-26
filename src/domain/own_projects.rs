use crate::config::OwnProjectConfig;
use crate::domain::model::OwnRepoSummary;
use crate::infra::url_norm::normalize_repo_url;

/// Convert a config `[[own_projects]]` entry into an [`OwnRepoSummary`].
#[must_use]
pub fn summary_from_config(project: &OwnProjectConfig) -> OwnRepoSummary {
    OwnRepoSummary {
        name: project.name.clone(),
        description: project.description.clone(),
        topics: project.topics.clone(),
        languages: project.languages.clone(),
        url: project.url.clone(),
        weight: project.weight.unwrap_or(1.0),
    }
}

fn dedup_key(summary: &OwnRepoSummary) -> String {
    if let Some(url) = summary.url.as_deref().and_then(normalize_repo_url) {
        return url.to_ascii_lowercase();
    }
    summary.name.to_ascii_lowercase()
}

fn names_match(a: &str, b: &str) -> bool {
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    let a_tail = a.rsplit('/').next().unwrap_or(a);
    let b_tail = b.rsplit('/').next().unwrap_or(b);
    a_tail.eq_ignore_ascii_case(b_tail)
}

/// Merge GitHub-discovered own repos with manual `[[own_projects]]` entries.
///
/// Dedup is by normalized URL, then by name (including `owner/name` vs bare name).
/// Config entries override description/topics/languages and may boost `weight`.
#[must_use]
pub fn merge_own_projects(
    discovered: Vec<OwnRepoSummary>,
    manual: &[OwnProjectConfig],
) -> Vec<OwnRepoSummary> {
    let mut merged = discovered;

    for project in manual {
        let incoming = summary_from_config(project);
        let incoming_key = dedup_key(&incoming);

        if let Some(existing) = merged
            .iter_mut()
            .find(|item| dedup_key(item) == incoming_key || names_match(&item.name, &incoming.name))
        {
            if incoming.description.is_some() {
                existing.description = incoming.description.clone();
            }
            if !incoming.topics.is_empty() {
                existing.topics = incoming.topics.clone();
            }
            if !incoming.languages.is_empty() {
                existing.languages = incoming.languages.clone();
            }
            if incoming.url.is_some() {
                existing.url = incoming.url.clone();
            }
            existing.weight = incoming.weight;
        } else {
            merged.push(incoming);
        }
    }

    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    fn discovered(name: &str, topics: &[&str]) -> OwnRepoSummary {
        OwnRepoSummary {
            name: name.into(),
            description: Some("from github".into()),
            topics: topics.iter().map(|t| (*t).to_string()).collect(),
            languages: vec!["Rust".into()],
            url: Some(format!("https://github.com/me/{name}")),
            weight: 1.0,
        }
    }

    #[test]
    fn manual_project_is_appended_when_not_on_github() {
        let manual = vec![OwnProjectConfig {
            name: "biogas-platform".into(),
            description: Some("GitLab biogas stack".into()),
            topics: vec!["iot".into(), "biogas".into()],
            languages: vec!["Python".into()],
            url: Some("https://gitlab.com/me/biogas-platform".into()),
            weight: Some(1.3),
        }];
        let merged = merge_own_projects(vec![discovered("repo-radar", &["cli"])], &manual);
        assert_eq!(merged.len(), 2);
        assert!(merged.iter().any(|p| p.name == "biogas-platform"));
        let biogas = merged.iter().find(|p| p.name == "biogas-platform").unwrap();
        assert!((biogas.weight - 1.3).abs() < f64::EPSILON);
    }

    #[test]
    fn config_entry_overrides_and_boosts_matching_github_repo() {
        let manual = vec![OwnProjectConfig {
            name: "repo-radar".into(),
            description: Some("manual override".into()),
            topics: vec!["discovery".into()],
            languages: vec!["Rust".into()],
            url: Some("https://github.com/me/repo-radar".into()),
            weight: Some(1.4),
        }];
        let merged = merge_own_projects(vec![discovered("repo-radar", &["cli"])], &manual);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].description.as_deref(), Some("manual override"));
        assert_eq!(merged[0].topics, vec!["discovery"]);
        assert!((merged[0].weight - 1.4).abs() < f64::EPSILON);
    }

    #[test]
    fn dedup_matches_owner_slash_name_against_bare_name() {
        let mut gh = discovered("repo-radar", &["cli"]);
        gh.name = "me/repo-radar".into();
        let manual = vec![OwnProjectConfig {
            name: "repo-radar".into(),
            description: None,
            topics: vec![],
            languages: vec![],
            url: None,
            weight: Some(1.2),
        }];
        let merged = merge_own_projects(vec![gh], &manual);
        assert_eq!(merged.len(), 1);
        assert!((merged[0].weight - 1.2).abs() < f64::EPSILON);
    }
}
