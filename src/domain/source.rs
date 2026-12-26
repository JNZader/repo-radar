use std::future::Future;

use serde::{Deserialize, Serialize};

use super::model::FeedEntry;
use crate::infra::error::SourceError;

/// Outcome of fetching a single named source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceFailure {
    pub source: String,
    pub error: String,
}

/// Per-source fetch outcomes collected during a scan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceFetchStatus {
    pub sources_ok: Vec<String>,
    pub sources_failed: Vec<SourceFailure>,
}

impl SourceFetchStatus {
    /// Status for a single source that completed successfully.
    #[must_use]
    pub fn single_ok(name: impl Into<String>) -> Self {
        Self {
            sources_ok: vec![name.into()],
            sources_failed: Vec::new(),
        }
    }

    /// True when every enabled source failed and none succeeded.
    #[must_use]
    pub fn all_failed(&self) -> bool {
        self.sources_ok.is_empty() && !self.sources_failed.is_empty()
    }

    /// Human-readable summary of failed sources.
    #[must_use]
    pub fn failure_summary(&self) -> String {
        self.sources_failed
            .iter()
            .map(|failure| format!("{}: {}", failure.source, failure.error))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

pub trait Source: Send + Sync {
    fn fetch(&self) -> impl Future<Output = Result<Vec<FeedEntry>, SourceError>> + Send;
    fn name(&self) -> &str;

    /// Per-source outcomes from the most recent [`Self::fetch`].
    ///
    /// Defaults to treating this source as a single successful fetch.
    fn fetch_status(&self) -> SourceFetchStatus {
        SourceFetchStatus::single_ok(self.name())
    }
}
