#![allow(clippy::manual_async_fn)] // Trait uses RPITIT pattern, impls must match

pub mod github_crossref;

use std::future::Future;

use crate::domain::crossref::CrossRef;
use crate::domain::model::{AnalysisResult, CrossRefResult, OwnRepoSummary};
use crate::infra::error::CrossRefError;

use self::github_crossref::GitHubCrossRef;

/// A no-op cross-referencer that passes analysis results through with no repo matches.
/// Used when no GitHub username is configured.
#[derive(Debug, Clone)]
pub struct NoopCrossRef;

impl CrossRef for NoopCrossRef {
    fn cross_reference(
        &self,
        results: Vec<AnalysisResult>,
    ) -> impl Future<Output = Result<Vec<CrossRefResult>, CrossRefError>> + Send {
        async {
            Ok(results
                .into_iter()
                .map(|analysis| CrossRefResult {
                    analysis,
                    matched_repos: Vec::new(),
                    ideas: Vec::new(),
                    overall_relevance: 0.0,
                })
                .collect())
        }
    }
}

/// Cross-reference against a static list of own projects (config-only, no GitHub API).
#[derive(Debug, Clone)]
pub struct OwnProjectsCrossRef {
    projects: Vec<OwnRepoSummary>,
}

impl OwnProjectsCrossRef {
    #[must_use]
    pub fn new(projects: Vec<OwnRepoSummary>) -> Self {
        Self { projects }
    }
}

impl CrossRef for OwnProjectsCrossRef {
    fn cross_reference(
        &self,
        results: Vec<AnalysisResult>,
    ) -> impl Future<Output = Result<Vec<CrossRefResult>, CrossRefError>> + Send {
        let projects = self.projects.clone();
        async move { Ok(cross_reference_against(&results, &projects)) }
    }
}

fn cross_reference_against(
    results: &[AnalysisResult],
    projects: &[OwnRepoSummary],
) -> Vec<CrossRefResult> {
    results
        .iter()
        .cloned()
        .map(|analysis| {
            let mut matches = Vec::new();
            for own in projects {
                let score = crate::domain::scorer::semantic_score(
                    analysis.candidate.entry.description.as_deref(),
                    &analysis.candidate.topics,
                    std::slice::from_ref(own),
                );
                if score > 0.0 {
                    matches.push(crate::domain::model::RepoMatch {
                        own_repo: own.name.clone(),
                        relevance: score,
                        reason: format!("overlap with {}", own.name),
                    });
                }
            }
            let overall_relevance = matches.iter().map(|m| m.relevance).fold(0.0_f64, f64::max);
            CrossRefResult {
                analysis,
                matched_repos: matches,
                ideas: vec![],
                overall_relevance,
            }
        })
        .collect()
}

/// Enum dispatch wrapper for all cross-reference implementations.
pub enum CrossRefAdapter {
    Noop(NoopCrossRef),
    GitHub(Box<GitHubCrossRef>),
    OwnProjects(OwnProjectsCrossRef),
}

impl CrossRef for CrossRefAdapter {
    fn cross_reference(
        &self,
        results: Vec<AnalysisResult>,
    ) -> impl Future<Output = Result<Vec<CrossRefResult>, CrossRefError>> + Send {
        async move {
            match self {
                Self::Noop(x) => x.cross_reference(results).await,
                Self::GitHub(x) => x.cross_reference(results).await,
                Self::OwnProjects(x) => x.cross_reference(results).await,
            }
        }
    }
}
