use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::comment::{
    DiffLineSide, ManualDraftComment, PrFileReviewState, PrFlag, ReviewComment,
};
use super::copilot::CopilotUsage;
use super::phase::{PhaseProgress, PhaseRunStatus};
use super::pr::{PrDiffFile, PrKey, PrMetadata, PrTab};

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
    #[serde(default)]
    pub reviewed_commit_sha: Option<String>,
    #[serde(default)]
    pub is_stale: bool,
    #[serde(default)]
    pub is_finished: bool,
    #[serde(default)]
    pub is_hidden: bool,
    #[serde(default)]
    pub manual_draft_count: usize,
    #[serde(default)]
    pub agent_context_count: usize,
    #[serde(default)]
    pub flag_count: usize,
    #[serde(default)]
    pub finished_file_count: usize,
    #[serde(default)]
    pub total_file_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileReviewStatus {
    Unfinished,
    Finished,
    Stale,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrWorkspaceState {
    #[serde(default)]
    pub drafts: Vec<ManualDraftComment>,
    #[serde(default)]
    pub flags: Vec<PrFlag>,
    #[serde(default)]
    pub file_reviews: HashMap<String, PrFileReviewState>,
    #[serde(default)]
    pub manual_finished_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub finished_commit_sha: Option<String>,
}

impl PrWorkspaceState {
    pub fn pending_manual_draft_count_for_file(&self, file_path: &str) -> usize {
        self.drafts
            .iter()
            .filter(|d| !d.is_agent_context() && !d.posted && d.file.as_deref() == Some(file_path))
            .count()
    }

    pub fn pending_general_draft_count(&self) -> usize {
        self.drafts
            .iter()
            .filter(|d| !d.is_agent_context() && !d.posted && d.file.is_none())
            .count()
    }

    pub fn total_pending_manual_draft_count(&self) -> usize {
        self.drafts
            .iter()
            .filter(|d| !d.is_agent_context() && !d.posted)
            .count()
    }

    pub fn agent_context_count_for_file(&self, file_path: &str) -> usize {
        self.drafts
            .iter()
            .filter(|d| d.is_agent_context() && d.file.as_deref() == Some(file_path))
            .count()
    }

    pub fn general_agent_context_count(&self) -> usize {
        self.drafts
            .iter()
            .filter(|d| d.is_agent_context() && d.file.is_none())
            .count()
    }

    pub fn total_agent_context_count(&self) -> usize {
        self.drafts.iter().filter(|d| d.is_agent_context()).count()
    }

    pub fn flag_count_for_file(&self, file_path: &str) -> usize {
        self.flags
            .iter()
            .filter(|f| f.file_path == file_path)
            .count()
    }

    pub fn file_flag(&self, file_path: &str) -> Option<&PrFlag> {
        self.flags
            .iter()
            .find(|f| f.file_path == file_path && f.line.is_none())
    }

    pub fn line_flag(&self, file_path: &str, side: DiffLineSide, line: usize) -> Option<&PrFlag> {
        self.flags
            .iter()
            .find(|f| f.file_path == file_path && f.side == Some(side) && f.line == Some(line))
    }

    pub fn has_file_flag(&self, file_path: &str) -> bool {
        self.file_flag(file_path).is_some()
    }

    pub fn has_line_flag(&self, file_path: &str, side: DiffLineSide, line: usize) -> bool {
        self.line_flag(file_path, side, line).is_some()
    }

    pub fn file_status(
        &self,
        file_path: &str,
        current_fingerprint: Option<&str>,
    ) -> FileReviewStatus {
        let Some(state) = self.file_reviews.get(file_path) else {
            return FileReviewStatus::Unfinished;
        };
        if let (Some(saved), Some(current)) = (
            state.file_fingerprint.as_deref().filter(|s| !s.is_empty()),
            current_fingerprint.filter(|s| !s.is_empty()),
        ) && saved != current
        {
            return FileReviewStatus::Stale;
        }
        FileReviewStatus::Finished
    }
}

/// Returns `true` when the remote PR's latest commit no longer matches `reviewed_commit_sha`.
pub fn is_review_stale(reviewed_commit_sha: &str, remote_pr: &PrMetadata) -> bool {
    let reviewed = reviewed_commit_sha.trim();
    if reviewed.is_empty() {
        return false;
    }
    let Some(latest_head) = remote_pr
        .head_commit_sha
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    if reviewed.eq_ignore_ascii_case(latest_head) {
        return false;
    }
    if let Some(latest_merge) = remote_pr
        .merge_commit_sha
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && reviewed.eq_ignore_ascii_case(latest_merge)
    {
        return false;
    }
    true
}

/// Returns `true` when a PR in `state` is allowed to be hidden.
/// In-progress reviews (`Reviewing` and `Pending`) cannot be hidden.
pub fn can_hide_pr(state: PrReviewState) -> bool {
    !matches!(state, PrReviewState::Reviewing | PrReviewState::Pending)
}

/// Returns `true` when a PR with `state`, `is_stale`, and `is_finished` should be shown in `tab`.
///
/// Non-stale completed reviews (and manually-finished unreviewed PRs) are hidden from `Assigned`
/// and `Created` so those tabs stay focused on actionable PRs; non-stale finished reviews are
/// hidden from `Reviewed` (Completed). If a completed/finished PR becomes stale, staleness takes
/// precedence and it reappears.
pub fn is_visible_in_tab(
    tab: PrTab,
    state: PrReviewState,
    is_stale: bool,
    is_finished: bool,
) -> bool {
    match tab {
        PrTab::Assigned | PrTab::Created => (!is_finished && state != PrReviewState::Reviewed) || is_stale,
        PrTab::Reviewed => state != PrReviewState::Reviewed || is_stale || !is_finished,
        PrTab::Active | PrTab::All => true,
    }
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
    #[serde(default)]
    pub is_auto: bool,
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
    #[serde(default)]
    pub finished_at: Option<DateTime<Utc>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pr_with_shas(head: Option<&str>, merge: Option<&str>) -> PrMetadata {
        PrMetadata {
            id: "42".into(),
            head_commit_sha: head.map(ToString::to_string),
            merge_commit_sha: merge.map(ToString::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn is_review_stale_handles_exact_case_insensitive_mismatch_legacy_and_missing() {
        // Exact match on head SHA -> not stale
        assert!(!is_review_stale(
            "abc1234",
            &pr_with_shas(Some("abc1234"), Some("mer999"))
        ));

        // Case-insensitive match with whitespace -> not stale
        assert!(!is_review_stale(
            "  ABC1234 ",
            &pr_with_shas(Some("abc1234"), None)
        ));

        // Head SHA changed -> stale
        assert!(is_review_stale(
            "abc1234",
            &pr_with_shas(Some("def5678"), Some("mer999"))
        ));

        // Legacy merge SHA match -> not stale
        assert!(!is_review_stale(
            "mer999",
            &pr_with_shas(Some("def5678"), Some("MER999"))
        ));

        // Target branch advances (merge SHA changes), head SHA still matches -> not stale
        assert!(!is_review_stale(
            "abc1234",
            &pr_with_shas(Some("abc1234"), Some("newmerge"))
        ));

        // Missing or empty SHAs -> not stale
        assert!(!is_review_stale("", &pr_with_shas(Some("abc1234"), None)));
        assert!(!is_review_stale("abc1234", &pr_with_shas(None, Some("mer999"))));
        assert!(!is_review_stale("abc1234", &pr_with_shas(Some("  "), None)));
    }

    #[test]
    fn is_visible_in_tab_handles_stale_and_finished_precedence() {
        let states = [
            PrReviewState::Ready,
            PrReviewState::Pending,
            PrReviewState::Reviewing,
            PrReviewState::Reviewed,
        ];
        for tab in PrTab::ALL {
            for state in states {
                for is_stale in [false, true] {
                    for is_finished in [false, true] {
                        let expected = match tab {
                            PrTab::Assigned | PrTab::Created => {
                                (!is_finished && state != PrReviewState::Reviewed) || is_stale
                            }
                            PrTab::Reviewed => {
                                state != PrReviewState::Reviewed || is_stale || !is_finished
                            }
                            PrTab::Active | PrTab::All => true,
                        };
                        assert_eq!(
                            is_visible_in_tab(tab, state, is_stale, is_finished),
                            expected,
                            "mismatch for tab={tab:?}, state={state:?}, is_stale={is_stale}, is_finished={is_finished}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn can_hide_pr_disallows_pending_and_reviewing() {
        assert!(can_hide_pr(PrReviewState::Ready));
        assert!(can_hide_pr(PrReviewState::Reviewed));
        assert!(!can_hide_pr(PrReviewState::Pending));
        assert!(!can_hide_pr(PrReviewState::Reviewing));
    }

    #[test]
    fn workspace_state_separates_pr_drafts_from_agent_context_counts() {
        use crate::domain::{ManualCommentKind, ReviewCommentType};
        let now = Utc::now();
        let ws = PrWorkspaceState {
            drafts: vec![
                ManualDraftComment {
                    id: "d1".into(),
                    comment_type: ReviewCommentType::Line,
                    file: Some("src/a.rs".into()),
                    side: DiffLineSide::Modified,
                    start_line: Some(1),
                    end_line: Some(1),
                    body: "Postable line draft".into(),
                    posted: false,
                    kind: ManualCommentKind::PrComment,
                    target_phase_id: None,
                    created_at: now,
                    updated_at: now,
                },
                ManualDraftComment {
                    id: "d2".into(),
                    comment_type: ReviewCommentType::Line,
                    file: Some("src/a.rs".into()),
                    side: DiffLineSide::Modified,
                    start_line: Some(2),
                    end_line: Some(2),
                    body: "Already posted".into(),
                    posted: true,
                    kind: ManualCommentKind::PrComment,
                    target_phase_id: None,
                    created_at: now,
                    updated_at: now,
                },
                ManualDraftComment {
                    id: "a1".into(),
                    comment_type: ReviewCommentType::Line,
                    file: Some("src/a.rs".into()),
                    side: DiffLineSide::Modified,
                    start_line: Some(3),
                    end_line: Some(3),
                    body: "Agent note on file".into(),
                    posted: false,
                    kind: ManualCommentKind::AgentContext,
                    target_phase_id: Some("020-security.md".into()),
                    created_at: now,
                    updated_at: now,
                },
                ManualDraftComment {
                    id: "a2".into(),
                    comment_type: ReviewCommentType::General,
                    file: None,
                    side: DiffLineSide::Modified,
                    start_line: None,
                    end_line: None,
                    body: "General agent note".into(),
                    posted: false,
                    kind: ManualCommentKind::AgentContext,
                    target_phase_id: None,
                    created_at: now,
                    updated_at: now,
                },
                ManualDraftComment {
                    id: "g1".into(),
                    comment_type: ReviewCommentType::General,
                    file: None,
                    side: DiffLineSide::Modified,
                    start_line: None,
                    end_line: None,
                    body: "General postable draft".into(),
                    posted: false,
                    kind: ManualCommentKind::PrComment,
                    target_phase_id: None,
                    created_at: now,
                    updated_at: now,
                },
            ],
            flags: vec![
                PrFlag {
                    id: "f1".into(),
                    file_path: "src/a.rs".into(),
                    side: None,
                    line: None,
                    commit_sha: None,
                    target_phase_id: None,
                    created_at: now,
                },
                PrFlag {
                    id: "f2".into(),
                    file_path: "src/a.rs".into(),
                    side: Some(DiffLineSide::Modified),
                    line: Some(5),
                    commit_sha: None,
                    target_phase_id: Some("020-security.md".into()),
                    created_at: now,
                },
            ],
            ..Default::default()
        };

        assert_eq!(ws.pending_manual_draft_count_for_file("src/a.rs"), 1);
        assert_eq!(ws.pending_general_draft_count(), 1);
        assert_eq!(ws.total_pending_manual_draft_count(), 2);

        assert_eq!(ws.agent_context_count_for_file("src/a.rs"), 1);
        assert_eq!(ws.general_agent_context_count(), 1);
        assert_eq!(ws.total_agent_context_count(), 2);

        assert_eq!(ws.file_flag("src/a.rs").map(|f| f.id.as_str()), Some("f1"));
        assert_eq!(
            ws.line_flag("src/a.rs", DiffLineSide::Modified, 5)
                .and_then(|f| f.target_phase_id.as_deref()),
            Some("020-security.md")
        );
        assert!(ws.has_file_flag("src/a.rs"));
        assert!(ws.has_line_flag("src/a.rs", DiffLineSide::Modified, 5));
        assert!(!ws.has_line_flag("src/a.rs", DiffLineSide::Original, 5));
    }
}
