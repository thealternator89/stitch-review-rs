use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::{RwLock, broadcast};

use crate::backend::{BackendEvent, ConnectorKind, ReviewBackend, WorkerPoolStatus};
use crate::domain::{
    AppSettings, CopilotAuthStatus, CopilotModelInfo, PersistedPrReview, PrKey, PrListItem,
    PrMetadata, PrReviewState, PrTab, ReviewCommentStatus, ReviewJobConfig, ReviewPhase,
    ReviewProgressSnapshot, SecretUpdates, UsageTelemetrySummary, WorktreeCheckResult,
    WorktreeCleanResult, default_parallelism, max_parallelism_limit, system_cpu_count,
};
use crate::infrastructure::database::Database;
use crate::infrastructure::phase_loader::{
    default_pr_reviewer_dir, ensure_pr_reviewer_dirs, load_phases_from_dir, open_directory_in_os,
};
use crate::infrastructure::settings::SettingsStore;

pub struct LiveBackend {
    settings_store: Arc<SettingsStore>,
    db: Arc<Database>,
    phases_dir: PathBuf,
    cached_settings: Arc<RwLock<AppSettings>>,
    events_tx: broadcast::Sender<BackendEvent>,
}

impl LiveBackend {
    pub fn new() -> anyhow::Result<Self> {
        let settings_store = Arc::new(SettingsStore::new());
        let db = Arc::new(Database::open_default()?);
        let phases_dir = default_pr_reviewer_dir();
        if let Err(err) = ensure_pr_reviewer_dirs(&phases_dir) {
            eprintln!(
                "Warning: failed to bootstrap phases directory {}: {err}",
                phases_dir.display()
            );
        }
        Self::with_components(settings_store, db, phases_dir)
    }

    pub fn with_components(
        settings_store: Arc<SettingsStore>,
        db: Arc<Database>,
        phases_dir: PathBuf,
    ) -> anyhow::Result<Self> {
        let initial_settings = settings_store.load()?;
        let (events_tx, _) = broadcast::channel(256);
        Ok(Self {
            settings_store,
            db,
            phases_dir,
            cached_settings: Arc::new(RwLock::new(initial_settings)),
            events_tx,
        })
    }

    fn emit(&self, event: BackendEvent) {
        let _ = self.events_tx.send(event);
    }

    fn compute_worker_status(settings: &AppSettings) -> WorkerPoolStatus {
        let cpu = system_cpu_count();
        let max_g = max_parallelism_limit(cpu).max(1);
        let g = settings
            .global_parallelism
            .unwrap_or_else(|| default_parallelism(cpu))
            .clamp(1, max_g);
        WorkerPoolStatus {
            active_sessions: 0,
            max_sessions: g,
            active_jobs: 0,
            queued_jobs: 0,
        }
    }
}

fn review_to_list_item(review: &PersistedPrReview) -> PrListItem {
    let active_comments: Vec<&crate::domain::ReviewComment> = if review.critic_ran {
        review
            .critiqued_comments
            .iter()
            .filter(|c| c.status != Some(ReviewCommentStatus::Rejected))
            .collect()
    } else {
        review.raw_comments.iter().collect()
    };
    let comment_count = active_comments.len();
    let posted_count = active_comments.iter().filter(|c| c.posted).count();

    PrListItem {
        key: review.key.clone(),
        metadata: review.metadata.clone(),
        state: PrReviewState::Reviewed,
        queue_position: None,
        active_status_snippet: None,
        last_error: None,
        comment_count: Some(comment_count),
        posted_count: Some(posted_count),
        reviewed_at: Some(review.reviewed_at),
    }
}

#[async_trait]
impl ReviewBackend for LiveBackend {
    fn subscribe(&self) -> broadcast::Receiver<BackendEvent> {
        self.events_tx.subscribe()
    }

    async fn list_prs(&self, tab: PrTab) -> anyhow::Result<Vec<PrListItem>> {
        match tab {
            PrTab::Reviewed => {
                let db = self.db.clone();
                let reviews = tokio::task::spawn_blocking(move || db.list_pr_reviews()).await??;
                Ok(reviews.iter().map(review_to_list_item).collect())
            }
            PrTab::Assigned | PrTab::Created | PrTab::All => Ok(Vec::new()),
        }
    }

    async fn tab_counts(&self) -> anyhow::Result<HashMap<PrTab, usize>> {
        let db = self.db.clone();
        let reviewed_count = tokio::task::spawn_blocking(move || db.count_pr_reviews()).await??;
        let mut counts = HashMap::new();
        counts.insert(PrTab::Assigned, 0);
        counts.insert(PrTab::Created, 0);
        counts.insert(PrTab::All, 0);
        counts.insert(PrTab::Reviewed, reviewed_count);
        Ok(counts)
    }

    async fn refresh_prs(&self) -> anyhow::Result<()> {
        self.emit(BackendEvent::PrListChanged);
        Ok(())
    }

    async fn resolve_pr_url(&self, _url: &str) -> anyhow::Result<PrListItem> {
        anyhow::bail!("Live PR URL resolution will be wired in Milestone 3 (External Providers).")
    }

    async fn enqueue_review(&self, _pr: PrMetadata, _config: ReviewJobConfig) -> anyhow::Result<()> {
        anyhow::bail!(
            "Live review execution will be wired in Milestone 5 (Queue Scheduler & Pipeline)."
        )
    }

    async fn cancel_review(&self, _pr_key: &PrKey) -> anyhow::Result<()> {
        Ok(())
    }

    async fn dismiss_error(&self, _pr_key: &PrKey) -> anyhow::Result<()> {
        Ok(())
    }

    async fn get_review_progress(
        &self,
        _pr_key: &PrKey,
    ) -> anyhow::Result<Option<ReviewProgressSnapshot>> {
        Ok(None)
    }

    async fn get_review_result(
        &self,
        pr_key: &PrKey,
    ) -> anyhow::Result<Option<PersistedPrReview>> {
        let db = self.db.clone();
        let key = pr_key.clone();
        tokio::task::spawn_blocking(move || db.get_pr_review(&key)).await?
    }

    async fn post_comment(
        &self,
        _pr_key: &PrKey,
        _comment_id: &str,
        _edited_text: Option<String>,
    ) -> anyhow::Result<PersistedPrReview> {
        anyhow::bail!("Posting comments to remote PRs will be wired in Milestone 5.")
    }

    async fn set_comment_dismissed(
        &self,
        pr_key: &PrKey,
        comment_id: &str,
        dismissed: bool,
    ) -> anyhow::Result<PersistedPrReview> {
        let db = self.db.clone();
        let key = pr_key.clone();
        let cid = comment_id.to_string();
        let updated =
            tokio::task::spawn_blocking(move || db.set_comment_dismissed(&key, &cid, dismissed))
                .await??;
        self.emit(BackendEvent::ReviewResultUpdated(pr_key.clone()));
        Ok(updated)
    }

    async fn load_phases(&self) -> anyhow::Result<Vec<ReviewPhase>> {
        let dir = self.phases_dir.clone();
        tokio::task::spawn_blocking(move || load_phases_from_dir(&dir)).await?
    }

    async fn list_models(&self) -> anyhow::Result<Vec<CopilotModelInfo>> {
        Ok(vec![CopilotModelInfo {
            id: "auto".to_string(),
            name: "Auto (Recommended)".to_string(),
            billing_multiplier: None,
        }])
    }

    async fn get_auth_status(&self) -> anyhow::Result<CopilotAuthStatus> {
        Ok(CopilotAuthStatus::Disconnected {
            info: None,
            error: Some("Copilot SDK integration will be wired in Milestone 4.".to_string()),
        })
    }

    async fn get_worker_status(&self) -> anyhow::Result<WorkerPoolStatus> {
        let guard = self.cached_settings.read().await;
        Ok(Self::compute_worker_status(&guard))
    }

    async fn get_settings(&self) -> anyhow::Result<AppSettings> {
        Ok(self.cached_settings.read().await.clone())
    }

    async fn save_settings(
        &self,
        settings: AppSettings,
        secrets: SecretUpdates,
    ) -> anyhow::Result<()> {
        let store = self.settings_store.clone();
        let saved =
            tokio::task::spawn_blocking(move || store.save_with_secrets(settings, secrets))
                .await??;
        let ws = Self::compute_worker_status(&saved);
        *self.cached_settings.write().await = saved.clone();
        self.emit(BackendEvent::SettingsChanged(saved));
        self.emit(BackendEvent::WorkerPoolChanged(ws));
        Ok(())
    }

    async fn remember_repo_path(&self, repo_name: &str, path: PathBuf) -> anyhow::Result<()> {
        let store = self.settings_store.clone();
        let name = repo_name.to_string();
        let saved =
            tokio::task::spawn_blocking(move || store.remember_repo_path(&name, path)).await??;
        *self.cached_settings.write().await = saved.clone();
        self.emit(BackendEvent::SettingsChanged(saved));
        Ok(())
    }

    async fn remember_author_persona(
        &self,
        author_key: &str,
        persona_name: &str,
    ) -> anyhow::Result<()> {
        let store = self.settings_store.clone();
        let key = author_key.to_string();
        let persona = persona_name.to_string();
        let saved =
            tokio::task::spawn_blocking(move || store.remember_author_persona(&key, &persona))
                .await??;
        *self.cached_settings.write().await = saved.clone();
        self.emit(BackendEvent::SettingsChanged(saved));
        Ok(())
    }

    async fn import_from_stitch(&self) -> anyhow::Result<String> {
        let store = self.settings_store.clone();
        let (saved, msg) =
            tokio::task::spawn_blocking(move || store.import_from_stitch()).await??;
        let ws = Self::compute_worker_status(&saved);
        *self.cached_settings.write().await = saved.clone();
        self.emit(BackendEvent::SettingsChanged(saved));
        self.emit(BackendEvent::WorkerPoolChanged(ws));
        Ok(msg)
    }

    async fn start_github_oauth(&self) -> anyhow::Result<()> {
        anyhow::bail!("GitHub OAuth Device Flow will be wired in Milestone 3.")
    }

    async fn sign_out_github(&self) -> anyhow::Result<()> {
        let store = self.settings_store.clone();
        tokio::task::spawn_blocking(move || store.delete_github_oauth_token()).await??;
        let status = CopilotAuthStatus::Disconnected {
            info: None,
            error: Some("Signed out".to_string()),
        };
        self.emit(BackendEvent::AuthStatusChanged(status));
        Ok(())
    }

    async fn test_connection(&self, _connector: ConnectorKind) -> anyhow::Result<String> {
        anyhow::bail!("Connector connection testing will be wired in Milestone 3.")
    }

    async fn check_orphan_worktrees(&self) -> anyhow::Result<WorktreeCheckResult> {
        Ok(WorktreeCheckResult::default())
    }

    async fn clean_orphan_worktrees(&self) -> anyhow::Result<WorktreeCleanResult> {
        Ok(WorktreeCleanResult::default())
    }

    async fn open_phases_folder(&self) -> anyhow::Result<PathBuf> {
        let dir = self.phases_dir.clone();
        tokio::task::spawn_blocking(move || {
            ensure_pr_reviewer_dirs(&dir)?;
            open_directory_in_os(&dir)?;
            Ok(dir)
        })
        .await?
    }

    async fn get_usage_summary(&self) -> anyhow::Result<UsageTelemetrySummary> {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || db.get_usage_summary()).await?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use chrono::Utc;
    use crate::domain::{
        CodeContextLine, CopilotUsage, PhaseProgress, PhaseRunStatus, PrDiffFile, PrDiffStatus,
        PrHostType, ReviewComment, ReviewCommentType, ReviewPersona,
    };
    use crate::infrastructure::settings::MemorySecretBackend;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "stitch_review_live_{name}_{}",
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn live_backend_persists_settings_phases_and_reviewed_prs() {
        let dir = temp_dir("backend");
        let phases_dir = dir.join("pr-reviewer");
        ensure_pr_reviewer_dirs(&phases_dir).unwrap();
        std::fs::write(
            phases_dir.join("phases").join("010-security.md"),
            "---\ntitle: Security Audit\ngroup: Security\n---\nCheck auth.",
        )
        .unwrap();

        let store = Arc::new(SettingsStore::with_backend(
            dir.join("settings.json"),
            "stitch-review-test",
            Arc::new(MemorySecretBackend::new()),
        ));
        let db = Arc::new(Database::open_in_memory().unwrap());

        let key = PrKey::new(PrHostType::Azure, "api-core", "42");
        let review = PersistedPrReview {
            key: key.clone(),
            metadata: PrMetadata {
                id: "42".into(),
                title: "Fix auth".into(),
                description: "Desc".into(),
                source_branch: "fix".into(),
                target_branch: "main".into(),
                author: "Alice".into(),
                author_unique_name: "alice@example.com".into(),
                repository_name: "api-core".into(),
                repository_id: None,
                host_type: PrHostType::Azure,
                url: None,
            },
            commit_sha: "abc1234".into(),
            diff_files: vec![PrDiffFile {
                path: "src/auth.rs".into(),
                status: PrDiffStatus::Modified,
            }],
            phase_progress: vec![PhaseProgress {
                id: "010-security.md".into(),
                title: "Security Audit".into(),
                group: "Security".into(),
                status: PhaseRunStatus::Completed,
                status_text: None,
                reason: None,
                comment_count: 1,
            }],
            raw_comments: vec![],
            critiqued_comments: vec![ReviewComment {
                id: "c1".into(),
                comment_type: ReviewCommentType::Line,
                file: Some("src/auth.rs".into()),
                line: Some(10),
                context: Some(1),
                comment: "Validate token".into(),
                phase: Some("Security Audit".into()),
                phase_id: Some("010-security.md".into()),
                code_lines: Some(vec![CodeContextLine {
                    line: 10,
                    text: "let ok = verify();".into(),
                    is_target: true,
                }]),
                posted: false,
                status: Some(ReviewCommentStatus::Approved),
                reason: None,
                thread_id: None,
                merged_from_indices: None,
            }],
            dismissed_ids: HashSet::new(),
            usage: CopilotUsage::default(),
            usage_session_id: None,
            critic_ran: true,
            reviewed_at: Utc::now(),
        };
        db.save_pr_review(&review).unwrap();

        let backend = LiveBackend::with_components(store, db, phases_dir).unwrap();

        let phases = backend.load_phases().await.unwrap();
        assert_eq!(phases.len(), 1);
        assert_eq!(phases[0].title, "Security Audit");

        let counts = backend.tab_counts().await.unwrap();
        assert_eq!(counts.get(&PrTab::Reviewed), Some(&1));

        let reviewed_items = backend.list_prs(PrTab::Reviewed).await.unwrap();
        assert_eq!(reviewed_items.len(), 1);
        assert_eq!(reviewed_items[0].comment_count, Some(1));

        let updated = backend.set_comment_dismissed(&key, "c1", true).await.unwrap();
        assert!(updated.dismissed_ids.contains("c1"));

        let mut s = backend.get_settings().await.unwrap();
        s.pr_reviewer.personas.push(ReviewPersona {
            name: "Strict".into(),
            guidelines: "Be thorough".into(),
        });
        backend
            .save_settings(
                s,
                SecretUpdates {
                    azure_pat: Some("secret-pat".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let reloaded = backend.get_settings().await.unwrap();
        assert_eq!(reloaded.pr_reviewer.personas.len(), 1);
        assert_eq!(
            reloaded.connectors.azure_dev_ops.pat.as_deref(),
            Some("secret-pat")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
