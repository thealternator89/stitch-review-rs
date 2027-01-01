pub mod live;
pub mod mock;

use std::collections::HashMap;
use std::path::PathBuf;

use async_trait::async_trait;
use tokio::sync::broadcast;

use crate::domain::{
    AppSettings, CommentPostEdit, CopilotAuthStatus, CopilotModelInfo, DiffLineSide,
    ExistingPrCommentThread, GitCloneProtocol, GitHubLoginState, ManualDraftComment,
    PersistedPrReview, PrChangedFile, PrErrorInfo, PrFileDiffContent, PrKey, PrListItem,
    PrMetadata, PrOverviewData, PrTab, PrVoteAction, PrWorkspaceState, RepoLocationStatus,
    ReviewCommentType, ReviewFileContent, ReviewJobConfig, ReviewPhase, ReviewProgressSnapshot,
    SecretUpdates, UsageTelemetrySummary, WorktreeCheckResult, WorktreeCleanResult,
};
use crate::infrastructure::updater::{UpdateReleaseInfo, UpdateSnapshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectorKind {
    AzureDevOps,
    GitHub,
    Confluence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WorkerPoolStatus {
    pub active_sessions: usize,
    pub max_sessions: usize,
    pub active_jobs: usize,
    pub queued_jobs: usize,
}

#[derive(Debug, Clone)]
#[allow(dead_code, clippy::large_enum_variant)]
pub enum BackendEvent {
    PrListChanged,
    ReviewProgressUpdated(ReviewProgressSnapshot),
    ReviewCompleted(PrKey),
    ReviewError {
        pr_key: PrKey,
        error: PrErrorInfo,
    },
    ReviewResultUpdated(PrKey),
    PrWorkspaceUpdated(PrKey),
    WorkerPoolChanged(WorkerPoolStatus),
    AuthStatusChanged(CopilotAuthStatus),
    GitHubLoginUpdated(GitHubLoginState),
    SettingsChanged(AppSettings),
    UpdateStatusChanged(UpdateSnapshot),
}

#[async_trait]
pub trait ReviewBackend: Send + Sync {
    fn subscribe(&self) -> broadcast::Receiver<BackendEvent>;

    async fn list_prs(&self, tab: PrTab) -> anyhow::Result<Vec<PrListItem>>;
    async fn tab_counts(&self) -> anyhow::Result<HashMap<PrTab, usize>>;
    async fn refresh_prs(&self) -> anyhow::Result<()>;
    async fn resolve_pr_url(&self, url: &str) -> anyhow::Result<PrListItem>;

    async fn enqueue_review(&self, pr: PrMetadata, config: ReviewJobConfig) -> anyhow::Result<()>;
    async fn cancel_review(&self, pr_key: &PrKey) -> anyhow::Result<()>;
    async fn dismiss_error(&self, pr_key: &PrKey) -> anyhow::Result<()>;
    async fn set_pr_hidden(&self, pr_key: &PrKey, hidden: bool) -> anyhow::Result<()>;
    async fn get_review_progress(
        &self,
        pr_key: &PrKey,
    ) -> anyhow::Result<Option<ReviewProgressSnapshot>>;

    async fn get_review_result(
        &self,
        pr_key: &PrKey,
    ) -> anyhow::Result<Option<PersistedPrReview>>;
    async fn mark_review_viewed(&self, pr_key: &PrKey) -> anyhow::Result<()>;
    async fn set_review_finished(
        &self,
        pr_key: &PrKey,
        finished: bool,
    ) -> anyhow::Result<Option<PersistedPrReview>>;
    async fn get_pr_overview(&self, pr_key: &PrKey) -> anyhow::Result<PrOverviewData>;
    async fn get_pr_file_diff(
        &self,
        pr_key: &PrKey,
        file: &PrChangedFile,
        base_sha: Option<&str>,
        head_sha: Option<&str>,
    ) -> anyhow::Result<PrFileDiffContent>;
    async fn get_pr_workspace(&self, pr_key: &PrKey) -> anyhow::Result<PrWorkspaceState>;
    async fn save_manual_draft(
        &self,
        pr_key: &PrKey,
        draft: ManualDraftComment,
    ) -> anyhow::Result<PrWorkspaceState>;
    async fn delete_manual_draft(
        &self,
        pr_key: &PrKey,
        draft_id: &str,
    ) -> anyhow::Result<PrWorkspaceState>;
    async fn post_manual_comment(
        &self,
        pr_key: &PrKey,
        comment: ManualDraftComment,
        line_length: Option<usize>,
    ) -> anyhow::Result<PrWorkspaceState>;
    async fn reply_to_remote_thread(
        &self,
        pr_key: &PrKey,
        thread_id: u64,
        comment_type: ReviewCommentType,
        body: String,
    ) -> anyhow::Result<Vec<ExistingPrCommentThread>>;
    async fn toggle_pr_flag(
        &self,
        pr_key: &PrKey,
        file_path: String,
        side: Option<DiffLineSide>,
        line: Option<usize>,
        commit_sha: Option<String>,
        target_phase_id: Option<String>,
    ) -> anyhow::Result<PrWorkspaceState>;
    async fn set_pr_flag_phase(
        &self,
        pr_key: &PrKey,
        flag_id: &str,
        target_phase_id: Option<String>,
    ) -> anyhow::Result<PrWorkspaceState>;
    async fn set_file_finished(
        &self,
        pr_key: &PrKey,
        file_path: String,
        fingerprint: Option<String>,
        commit_sha: Option<String>,
        finished: bool,
    ) -> anyhow::Result<PrWorkspaceState>;
    async fn submit_pr_vote(
        &self,
        pr_key: &PrKey,
        action: PrVoteAction,
        summary: Option<String>,
    ) -> anyhow::Result<()>;
    async fn get_review_file_content(
        &self,
        pr_key: &PrKey,
        file_path: &str,
    ) -> anyhow::Result<Option<ReviewFileContent>>;
    async fn post_comment(
        &self,
        pr_key: &PrKey,
        comment_id: &str,
        edit: Option<CommentPostEdit>,
    ) -> anyhow::Result<PersistedPrReview>;
    async fn set_comment_dismissed(
        &self,
        pr_key: &PrKey,
        comment_id: &str,
        dismissed: bool,
    ) -> anyhow::Result<PersistedPrReview>;

    async fn load_phases(&self) -> anyhow::Result<Vec<ReviewPhase>>;
    async fn list_models(&self) -> anyhow::Result<Vec<CopilotModelInfo>>;
    async fn get_auth_status(&self) -> anyhow::Result<CopilotAuthStatus>;
    async fn get_worker_status(&self) -> anyhow::Result<WorkerPoolStatus>;

    async fn get_settings(&self) -> anyhow::Result<AppSettings>;
    async fn save_settings(
        &self,
        settings: AppSettings,
        secrets: SecretUpdates,
    ) -> anyhow::Result<()>;
    #[allow(dead_code)]
    async fn remember_repo_path(&self, repo_name: &str, path: PathBuf) -> anyhow::Result<()>;
    async fn inspect_repo_location(&self, pr: &PrMetadata) -> anyhow::Result<RepoLocationStatus>;
    async fn clone_repo(
        &self,
        pr: &PrMetadata,
        protocol: GitCloneProtocol,
    ) -> anyhow::Result<PathBuf>;
    async fn remember_author_persona(
        &self,
        author_key: &str,
        persona_name: &str,
    ) -> anyhow::Result<()>;
    async fn import_from_stitch(&self) -> anyhow::Result<String>;

    async fn start_github_oauth(&self) -> anyhow::Result<()>;
    async fn sign_out_github(&self) -> anyhow::Result<()>;
    async fn test_connection(&self, connector: ConnectorKind) -> anyhow::Result<String>;

    async fn check_orphan_worktrees(&self) -> anyhow::Result<WorktreeCheckResult>;
    async fn clean_orphan_worktrees(&self) -> anyhow::Result<WorktreeCleanResult>;
    async fn open_phases_folder(&self) -> anyhow::Result<PathBuf>;
    async fn get_usage_summary(&self) -> anyhow::Result<UsageTelemetrySummary>;

    async fn has_stitch_config(&self) -> bool;
    async fn create_starter_phases(&self) -> anyhow::Result<Vec<String>>;

    async fn get_update_snapshot(&self) -> anyhow::Result<UpdateSnapshot>;
    async fn check_for_updates(&self, is_manual: bool) -> anyhow::Result<()>;
    async fn download_update(&self, info: UpdateReleaseInfo) -> anyhow::Result<()>;
    async fn install_ready_update(&self) -> anyhow::Result<()>;
    async fn skip_update_version(&self, version: String) -> anyhow::Result<()>;
    async fn clear_skipped_update_version(&self) -> anyhow::Result<()>;
}
