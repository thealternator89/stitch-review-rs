use std::collections::HashSet;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::comment::ReviewComment;
use super::copilot::CopilotUsage;
use super::phase::{PhaseProgress, PhaseRunStatus};
use super::pr::{PrDiffFile, PrKey, PrMetadata};

/// Strictly 4 canonical PR states (no Failed or Cancelled state).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PrReviewState {
    #[default]
    Ready,
    Pending,
    Reviewing,
    Reviewed,
}

/// Orthogonal error/cancellation info shown as a dismissible strip on PR cards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrErrorInfo {
    pub message: String,
    pub is_dirty_repo: bool,
    pub occurred_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewProgressSnapshot {
    pub pr_key: PrKey,
    pub pr_title: String,
    pub commit_sha: Option<String>,
    pub diff_files: Vec<PrDiffFile>,
    pub phases: Vec<PhaseProgress>,
    pub critic_status: Option<PhaseRunStatus>,
    pub critic_status_text: Option<String>,
}

impl ReviewProgressSnapshot {
    pub fn percent(&self) -> u32 {
        let non_skipped: Vec<&PhaseProgress> = self
            .phases
            .iter()
            .filter(|p| p.status != PhaseRunStatus::Skipped)
            .collect();
        let total = non_skipped.len() + usize::from(self.critic_status.is_some());
        if total == 0 {
            return 0;
        }
        let completed = non_skipped
            .iter()
            .filter(|p| p.status == PhaseRunStatus::Completed)
            .count()
            + usize::from(self.critic_status == Some(PhaseRunStatus::Completed));
        ((completed * 100) / total) as u32
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrListItem {
    pub key: PrKey,
    pub metadata: PrMetadata,
    pub state: PrReviewState,
    pub queue_position: Option<usize>,
    pub active_status_snippet: Option<String>,
    pub last_error: Option<PrErrorInfo>,
    pub comment_count: Option<usize>,
    pub posted_count: Option<usize>,
    pub reviewed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub viewed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewJobConfig {
    pub repo_path: PathBuf,
    pub enabled_phase_ids: Vec<String>,
    pub model_override: String,
    pub persona_name: String,
    pub per_pr_parallelism: usize,
    pub critic_enabled: bool,
    pub custom_instructions: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedPrReview {
    pub key: PrKey,
    pub metadata: PrMetadata,
    pub commit_sha: String,
    pub diff_files: Vec<PrDiffFile>,
    pub phase_progress: Vec<PhaseProgress>,
    pub raw_comments: Vec<ReviewComment>,
    pub critiqued_comments: Vec<ReviewComment>,
    pub dismissed_ids: HashSet<String>,
    pub usage: CopilotUsage,
    pub usage_session_id: Option<i64>,
    pub critic_ran: bool,
    pub reviewed_at: DateTime<Utc>,
    #[serde(default)]
    pub viewed_at: Option<DateTime<Utc>>,
}
