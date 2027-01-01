use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use tokio::sync::{RwLock, broadcast, watch};

use crate::backend::{BackendEvent, ConnectorKind, ReviewBackend, WorkerPoolStatus};
use crate::domain::{
    AppSettings, CodeContextLine, CommentLocationOverride, CommentPostEdit, CopilotAuthInfo,
    CopilotAuthSource, CopilotAuthStatus, CopilotModelInfo, CopilotUsage, DiffLineSide,
    ExistingPrCommentLineRange, ExistingPrCommentThread, ExistingPrThreadComment, GitCloneProtocol,
    GitHubLoginState, ManualCommentKind, ManualDraftComment, PersistedPrReview, PhaseMode,
    PhaseProgress,
    PhaseRunStatus, PhaseUsage, PrChangedFile, PrDiffFile, PrDiffStatus, PrErrorInfo,
    PrFileDiffContent, PrFileReviewState, PrFlag, PrHostType, PrKey, PrListItem, PrMetadata,
    PrOverviewData, PrReviewer, PrReviewerSettingsConfig, PrTab, PrVoteAction, PrWorkspaceState,
    RepoAutoClonePlan, RepoConflictReason, RepoLocationStatus, RepoNameConflict, ReviewComment,
    ReviewCommentStatus, ReviewCommentType, ReviewFileContent, ReviewFileSource, ReviewJobConfig,
    ReviewPersona, ReviewPhase, ReviewProgressSnapshot, SecretUpdates, TicketData,
    UsageTelemetrySummary, WorktreeCheckResult, WorktreeCleanResult,
    build_code_context_from_lines, can_hide_pr, is_review_stale, is_visible_in_tab,
    lookup_remembered_repo_path, parse_any_pr_url, resolve_billing_multiplier, system_cpu_count,
};
use crate::infrastructure::diff::{build_full_context_unified_diff, split_file_lines};
use crate::infrastructure::git::{build_clone_urls, resolve_expected_repo, safe_repo_dir_name};
use crate::infrastructure::runtime::runtime;
use crate::infrastructure::updater::{
    PlatformAsset, UpdateReleaseInfo, UpdateSnapshot, UpdateStatus,
};

#[derive(Debug, Clone)]
struct MockPrRecord {
    metadata: PrMetadata,
    tabs: HashSet<PrTab>,
    state: crate::domain::PrReviewState,
    queue_position: Option<usize>,
    active_status_snippet: Option<String>,
    last_error: Option<PrErrorInfo>,
    progress: Option<ReviewProgressSnapshot>,
    review: Option<PersistedPrReview>,
}

struct MockState {
    prs: Vec<MockPrRecord>,
    phases: Vec<ReviewPhase>,
    models: Vec<CopilotModelInfo>,
    settings: AppSettings,
    auth_status: CopilotAuthStatus,
    cancel_channels: HashMap<PrKey, watch::Sender<bool>>,
    hidden_prs: HashSet<PrKey>,
    workspaces: HashMap<PrKey, PrWorkspaceState>,
    threads: HashMap<PrKey, Vec<ExistingPrCommentThread>>,
    next_thread_id: u64,
    pr131_refreshed: bool,
    conflicting_repos: HashMap<String, RepoConflictReason>,
    active_sessions: usize,
    demo_started: bool,
    update_snapshot: UpdateSnapshot,
}

pub struct MockBackend {
    state: Arc<RwLock<MockState>>,
    events_tx: broadcast::Sender<BackendEvent>,
}

impl Default for MockBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MockBackend {
    pub fn new() -> Self {
        let (events_tx, _) = broadcast::channel(256);
        let state = build_initial_mock_state();
        Self {
            state: Arc::new(RwLock::new(state)),
            events_tx,
        }
    }

    /// Starts a gentle background simulation for PR #142 so the UI shows live progress on launch.
    /// Kept separate from `MockBackend::new()` so unit tests remain deterministic.
    pub fn start_initial_demo(&self) {
        let state = self.state.clone();
        let tx = self.events_tx.clone();
        runtime().spawn(async move {
            let key = {
                let mut guard = state.write().await;
                if guard.demo_started {
                    return;
                }
                guard.demo_started = true;
                PrKey::new(PrHostType::Azure, "my-repo", "142")
            };

            let (cancel_tx, cancel_rx) = watch::channel(false);
            {
                let mut guard = state.write().await;
                guard.cancel_channels.insert(key.clone(), cancel_tx);
            }

            let config = ReviewJobConfig {
                repo_path: PathBuf::from("/Users/dev/repos/my-repo"),
                enabled_phase_ids: vec![
                    "010-definition-of-done.md".into(),
                    "020-security-audit.md".into(),
                    "030-performance.md".into(),
                    "040-style-guide.md".into(),
                ],
                model_override: "auto".into(),
                persona_name: "Strict Reviewer".into(),
                per_pr_parallelism: 2,
                critic_enabled: true,
                custom_instructions: String::new(),
                is_auto: false,
            };

            run_mock_pipeline(state, tx, key, config, cancel_rx, 1).await;
        });
    }

    fn emit(&self, event: BackendEvent) {
        let _ = self.events_tx.send(event);
    }
}

#[async_trait]
impl ReviewBackend for MockBackend {
    fn subscribe(&self) -> broadcast::Receiver<BackendEvent> {
        self.events_tx.subscribe()
    }

    async fn list_prs(&self, tab: PrTab) -> anyhow::Result<Vec<PrListItem>> {
        let guard = self.state.read().await;
        let mut items: Vec<PrListItem> = guard
            .prs
            .iter()
            .filter(|rec| is_in_tab(rec, tab, &guard.workspaces))
            .map(|rec| {
                let key = PrKey::from_metadata(&rec.metadata);
                to_pr_list_item(
                    rec,
                    is_record_hidden(rec, &guard.hidden_prs),
                    guard.workspaces.get(&key),
                )
            })
            .collect();

        if tab == PrTab::Active {
            items.sort_by_key(|a| {
                let rank = match a.state {
                    crate::domain::PrReviewState::Reviewing => 0u8,
                    crate::domain::PrReviewState::Pending => 1,
                    crate::domain::PrReviewState::Reviewed => 2,
                    crate::domain::PrReviewState::Ready => 3,
                };
                (
                    rank,
                    a.queue_position.unwrap_or(usize::MAX),
                    std::cmp::Reverse(a.reviewed_at),
                )
            });
        } else if tab == PrTab::Reviewed {
            items.sort_by_key(|a| std::cmp::Reverse(a.reviewed_at));
        }
        Ok(items)
    }

    async fn tab_counts(&self) -> anyhow::Result<HashMap<PrTab, usize>> {
        let guard = self.state.read().await;
        let mut counts = HashMap::new();
        for tab in PrTab::ALL {
            let count = guard
                .prs
                .iter()
                .filter(|r| {
                    is_in_tab(r, tab, &guard.workspaces)
                        && !is_record_hidden(r, &guard.hidden_prs)
                })
                .count();
            counts.insert(tab, count);
        }
        Ok(counts)
    }

    async fn refresh_prs(&self) -> anyhow::Result<()> {
        tokio::time::sleep(Duration::from_millis(250)).await;
        {
            let mut guard = self.state.write().await;
            if let Some(rec) = guard.prs.iter_mut().find(|r| r.metadata.id == "131")
                && rec.metadata.head_commit_sha.as_deref() == Some("7c31d90a")
            {
                rec.metadata.head_commit_sha = Some("b4e92f1c".into());
                guard.pr131_refreshed = true;
            }
        }
        self.emit(BackendEvent::PrListChanged);
        Ok(())
    }

    async fn resolve_pr_url(&self, url: &str) -> anyhow::Result<PrListItem> {
        let Some((host_type, parsed)) = parse_any_pr_url(url) else {
            anyhow::bail!("Could not parse PR URL. Expected an Azure DevOps or GitHub PR URL.");
        };

        let key = PrKey::new(host_type, &parsed.repo_name, parsed.pr_number.to_string());
        let mut guard = self.state.write().await;

        let unhidden = guard.hidden_prs.remove(&key);
        if let Some(existing) = guard.prs.iter().find(|r| PrKey::from_metadata(&r.metadata) == key)
        {
            let key_lookup = key.clone();
            let item = to_pr_list_item(existing, false, guard.workspaces.get(&key_lookup));
            drop(guard);
            if unhidden {
                self.emit(BackendEvent::PrListChanged);
            }
            return Ok(item);
        }

        let new_rec = MockPrRecord {
            metadata: PrMetadata {
                id: parsed.pr_number.to_string(),
                title: format!(
                    "Loaded PR #{} in {} ({})",
                    parsed.pr_number,
                    parsed.repo_name,
                    host_type.label()
                ),
                description: "Loaded directly from PR URL.".to_string(),
                source_branch: "feature/from-url".to_string(),
                target_branch: "main".to_string(),
                author: "Alex Rivera".to_string(),
                author_unique_name: "alex@example.com".to_string(),
                repository_name: parsed.repo_name.clone(),
                repository_id: Some(format!("repo-{}", parsed.repo_name)),
                host_type,
                url: Some(url.trim().to_string()),
                head_commit_sha: Some("c8d3012a".to_string()),
                merge_commit_sha: None,
            },
            tabs: [PrTab::All].into_iter().collect(),
            state: crate::domain::PrReviewState::Ready,
            queue_position: None,
            active_status_snippet: None,
            last_error: None,
            progress: None,
            review: None,
        };
        let item = to_pr_list_item(&new_rec, false, None);
        guard.prs.insert(0, new_rec);
        drop(guard);

        self.emit(BackendEvent::PrListChanged);
        Ok(item)
    }

    async fn enqueue_review(&self, pr: PrMetadata, config: ReviewJobConfig) -> anyhow::Result<()> {
        let key = PrKey::from_metadata(&pr);
        let (cancel_tx, cancel_rx) = watch::channel(false);

        let worker_status = {
            let mut guard = self.state.write().await;

            // Remember repo path on start
            if !config.repo_path.as_os_str().is_empty() {
                guard
                    .settings
                    .repo_paths
                    .insert(pr.repository_name.clone(), config.repo_path.clone());
            }

            // Collect phases before mutably borrowing guard.prs
            let phases: Vec<PhaseProgress> = config
                .enabled_phase_ids
                .iter()
                .filter_map(|id| guard.phases.iter().find(|p| &p.id == id))
                .map(|p| PhaseProgress {
                    id: p.id.clone(),
                    title: p.title.clone(),
                    group: p.group.clone(),
                    status: PhaseRunStatus::Pending,
                    status_text: None,
                    reason: None,
                    comment_count: 0,
                })
                .collect();

            if phases.is_empty() {
                anyhow::bail!("Select at least one review phase.");
            }

            let Some(rec) = guard
                .prs
                .iter_mut()
                .find(|r| PrKey::from_metadata(&r.metadata) == key)
            else {
                anyhow::bail!("PR not found in mock store");
            };

            let snapshot = ReviewProgressSnapshot {
                pr_key: key.clone(),
                pr_title: pr.title.clone(),
                commit_sha: Some("a1b2c3d".to_string()),
                diff_files: sample_diff_files(),
                phases,
                critic_status: config.critic_enabled.then_some(PhaseRunStatus::Pending),
                critic_status_text: None,
            };

            rec.state = crate::domain::PrReviewState::Pending;
            rec.queue_position = Some(1);
            rec.active_status_snippet = Some("Queued for worker...".to_string());
            rec.last_error = None;
            rec.progress = Some(snapshot);

            guard.hidden_prs.remove(&key);
            guard.cancel_channels.insert(key.clone(), cancel_tx);
            compute_worker_status(&guard)
        };

        self.emit(BackendEvent::PrListChanged);
        self.emit(BackendEvent::WorkerPoolChanged(worker_status));

        let state_arc = self.state.clone();
        let tx = self.events_tx.clone();
        runtime().spawn(async move {
            tokio::time::sleep(Duration::from_millis(350)).await;
            if *cancel_rx.borrow() {
                return;
            }
            run_mock_pipeline(state_arc, tx, key, config, cancel_rx, 0).await;
        });

        Ok(())
    }

    async fn cancel_review(&self, pr_key: &PrKey) -> anyhow::Result<()> {
        let worker_status = {
            let mut guard = self.state.write().await;
            if let Some(cancel_tx) = guard.cancel_channels.remove(pr_key) {
                let _ = cancel_tx.send(true);
            }
            if let Some(rec) = guard
                .prs
                .iter_mut()
                .find(|r| PrKey::from_metadata(&r.metadata) == *pr_key)
            {
                let revert_state = if rec.review.is_some() {
                    crate::domain::PrReviewState::Reviewed
                } else {
                    crate::domain::PrReviewState::Ready
                };
                rec.state = revert_state;
                rec.queue_position = None;
                rec.active_status_snippet = None;
                rec.progress = None;
                rec.last_error = Some(PrErrorInfo {
                    message: "Review cancelled by user.".to_string(),
                    is_dirty_repo: false,
                    occurred_at: Utc::now(),
                });
            }
            compute_worker_status(&guard)
        };

        self.emit(BackendEvent::PrListChanged);
        self.emit(BackendEvent::WorkerPoolChanged(worker_status));
        Ok(())
    }

    async fn dismiss_error(&self, pr_key: &PrKey) -> anyhow::Result<()> {
        let mut guard = self.state.write().await;
        if let Some(rec) = guard
            .prs
            .iter_mut()
            .find(|r| PrKey::from_metadata(&r.metadata) == *pr_key)
        {
            rec.last_error = None;
        }
        drop(guard);
        self.emit(BackendEvent::PrListChanged);
        Ok(())
    }

    async fn set_pr_hidden(&self, pr_key: &PrKey, hidden: bool) -> anyhow::Result<()> {
        let key = PrKey::new(pr_key.host_type, &pr_key.repository_name, &pr_key.pr_id);
        let changed = {
            let mut guard = self.state.write().await;
            if hidden {
                if let Some(rec) = guard
                    .prs
                    .iter()
                    .find(|r| PrKey::from_metadata(&r.metadata) == key)
                    && !can_hide_pr(rec.state)
                {
                    anyhow::bail!("Cannot hide a review that is currently in progress.");
                }
                guard.hidden_prs.insert(key)
            } else {
                guard.hidden_prs.remove(&key)
            }
        };
        if changed {
            self.emit(BackendEvent::PrListChanged);
        }
        Ok(())
    }

    async fn get_review_progress(
        &self,
        pr_key: &PrKey,
    ) -> anyhow::Result<Option<ReviewProgressSnapshot>> {
        let guard = self.state.read().await;
        Ok(guard
            .prs
            .iter()
            .find(|r| PrKey::from_metadata(&r.metadata) == *pr_key)
            .and_then(|r| r.progress.clone()))
    }

    async fn get_review_result(
        &self,
        pr_key: &PrKey,
    ) -> anyhow::Result<Option<PersistedPrReview>> {
        let guard = self.state.read().await;
        Ok(guard
            .prs
            .iter()
            .find(|r| PrKey::from_metadata(&r.metadata) == *pr_key)
            .and_then(|r| r.review.clone()))
    }

    async fn mark_review_viewed(&self, pr_key: &PrKey) -> anyhow::Result<()> {
        let changed = {
            let mut guard = self.state.write().await;
            if let Some(rec) = guard
                .prs
                .iter_mut()
                .find(|r| PrKey::from_metadata(&r.metadata) == *pr_key)
                && let Some(ref mut review) = rec.review
                && review.viewed_at.is_none()
            {
                review.viewed_at = Some(Utc::now());
                true
            } else {
                false
            }
        };
        if changed {
            self.emit(BackendEvent::PrListChanged);
            self.emit(BackendEvent::ReviewResultUpdated(pr_key.clone()));
        }
        Ok(())
    }

    async fn set_review_finished(
        &self,
        pr_key: &PrKey,
        finished: bool,
    ) -> anyhow::Result<Option<PersistedPrReview>> {
        let updated = {
            let mut guard = self.state.write().await;
            let rec = guard
                .prs
                .iter_mut()
                .find(|r| PrKey::from_metadata(&r.metadata) == *pr_key)
                .ok_or_else(|| anyhow::anyhow!("PR not found"))?;
            let now = Utc::now();
            let head_sha = rec.metadata.head_commit_sha.clone();
            let review_out = if let Some(ref mut review) = rec.review {
                if finished {
                    review.finished_at = Some(now);
                    if review.viewed_at.is_none() {
                        review.viewed_at = Some(now);
                    }
                } else {
                    review.finished_at = None;
                }
                Some(review.clone())
            } else {
                None
            };
            let ws = guard.workspaces.entry(pr_key.clone()).or_default();
            if finished {
                ws.manual_finished_at = Some(now);
                ws.finished_commit_sha = head_sha;
            } else {
                ws.manual_finished_at = None;
                ws.finished_commit_sha = None;
            }
            review_out
        };

        self.emit(BackendEvent::PrListChanged);
        self.emit(BackendEvent::PrWorkspaceUpdated(pr_key.clone()));
        self.emit(BackendEvent::ReviewResultUpdated(pr_key.clone()));
        Ok(updated)
    }

    async fn get_pr_overview(&self, pr_key: &PrKey) -> anyhow::Result<PrOverviewData> {
        let guard = self.state.read().await;
        let rec = guard
            .prs
            .iter()
            .find(|r| PrKey::from_metadata(&r.metadata) == *pr_key)
            .ok_or_else(|| anyhow::anyhow!("PR not found"))?;
        let pr131_bumped = guard.pr131_refreshed && rec.metadata.id == "131";
        let files = build_mock_changed_files_for_pr(&rec.metadata.id, pr131_bumped);
        let threads = guard.threads.get(pr_key).cloned().unwrap_or_default();
        let reviewers = build_mock_reviewers(rec.metadata.host_type);
        let linked_tickets = vec![TicketData {
            id: Some("AB#4821".into()),
            title: "Harden token refresh retry & connection pool limits".into(),
            description: "Ensure concurrent requests do not race on refresh tokens and bound SQLite/HTTP pool sizes under backpressure.".into(),
            acceptance_criteria: Some("- Single-flight refresh lock\n- Exponential backoff capped at 30s\n- Unit tests for cancellation".into()),
        }];
        Ok(PrOverviewData {
            metadata: rec.metadata.clone(),
            base_commit_sha: Some("base0001".into()),
            head_commit_sha: rec.metadata.head_commit_sha.clone(),
            files,
            threads,
            reviewers,
            linked_tickets,
        })
    }

    async fn get_pr_file_diff(
        &self,
        _pr_key: &PrKey,
        file: &PrChangedFile,
        _base_sha: Option<&str>,
        _head_sha: Option<&str>,
    ) -> anyhow::Result<PrFileDiffContent> {
        if file.is_binary {
            return Ok(PrFileDiffContent {
                path: file.path.clone(),
                fingerprint: file.fingerprint.clone(),
                unified_patch: String::new(),
                is_binary: true,
                modified_lines: Vec::new(),
                original_lines: Vec::new(),
            });
        }
        let (orig, modi) = build_mock_file_pair(&file.path, file.status);
        let unified_patch = build_full_context_unified_diff(
            &file.path,
            file.previous_path.as_deref(),
            file.status,
            orig.as_deref(),
            modi.as_deref(),
        );
        Ok(PrFileDiffContent {
            path: file.path.clone(),
            fingerprint: file.fingerprint.clone(),
            unified_patch,
            is_binary: false,
            modified_lines: split_file_lines(modi.as_deref()),
            original_lines: split_file_lines(orig.as_deref()),
        })
    }

    async fn get_pr_workspace(&self, pr_key: &PrKey) -> anyhow::Result<PrWorkspaceState> {
        let guard = self.state.read().await;
        Ok(guard.workspaces.get(pr_key).cloned().unwrap_or_default())
    }

    async fn save_manual_draft(
        &self,
        pr_key: &PrKey,
        mut draft: ManualDraftComment,
    ) -> anyhow::Result<PrWorkspaceState> {
        if draft.is_agent_context() {
            draft.posted = false;
        }
        draft.target_phase_id = draft
            .target_phase_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let ws = {
            let mut guard = self.state.write().await;
            let entry = guard.workspaces.entry(pr_key.clone()).or_default();
            if let Some(existing) = entry.drafts.iter_mut().find(|d| d.id == draft.id) {
                *existing = draft;
            } else {
                entry.drafts.push(draft);
            }
            entry.clone()
        };
        self.emit(BackendEvent::PrWorkspaceUpdated(pr_key.clone()));
        self.emit(BackendEvent::PrListChanged);
        Ok(ws)
    }

    async fn delete_manual_draft(
        &self,
        pr_key: &PrKey,
        draft_id: &str,
    ) -> anyhow::Result<PrWorkspaceState> {
        let ws = {
            let mut guard = self.state.write().await;
            let entry = guard.workspaces.entry(pr_key.clone()).or_default();
            entry.drafts.retain(|d| d.id != draft_id);
            entry.clone()
        };
        self.emit(BackendEvent::PrWorkspaceUpdated(pr_key.clone()));
        self.emit(BackendEvent::PrListChanged);
        Ok(ws)
    }

    async fn post_manual_comment(
        &self,
        pr_key: &PrKey,
        mut comment: ManualDraftComment,
        _line_length: Option<usize>,
    ) -> anyhow::Result<PrWorkspaceState> {
        if comment.is_agent_context() {
            anyhow::bail!("Agent context comments are local-only and cannot be posted to the PR.");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let trimmed = comment.body.trim().to_string();
        if trimmed.is_empty() {
            anyhow::bail!("Comment text cannot be empty.");
        }
        let now = Utc::now();
        comment.body = trimmed.clone();
        comment.posted = true;
        comment.updated_at = now;

        let ws = {
            let mut guard = self.state.write().await;
            let thread_id = guard.next_thread_id;
            guard.next_thread_id += 1;
            let line_range = if comment.comment_type == ReviewCommentType::Line {
                Some(ExistingPrCommentLineRange {
                    start_line: comment.start_line,
                    end_line: comment.end_line.or(comment.start_line),
                    side: comment.side,
                })
            } else {
                None
            };
            guard
                .threads
                .entry(pr_key.clone())
                .or_default()
                .push(ExistingPrCommentThread {
                    id: thread_id,
                    status: "active".into(),
                    is_resolved: false,
                    comment_type: comment.comment_type,
                    file: comment.file.clone(),
                    line_range,
                    comments: vec![ExistingPrThreadComment {
                        id: Some(thread_id * 10 + 1),
                        author: "You".into(),
                        content: trimmed,
                        published_date: Some(now.to_rfc3339()),
                    }],
                });
            let entry = guard.workspaces.entry(pr_key.clone()).or_default();
            if let Some(existing) = entry.drafts.iter_mut().find(|d| d.id == comment.id) {
                *existing = comment;
            } else {
                entry.drafts.push(comment);
            }
            entry.clone()
        };
        self.emit(BackendEvent::PrWorkspaceUpdated(pr_key.clone()));
        self.emit(BackendEvent::PrListChanged);
        Ok(ws)
    }

    async fn reply_to_remote_thread(
        &self,
        pr_key: &PrKey,
        thread_id: u64,
        _comment_type: ReviewCommentType,
        body: String,
    ) -> anyhow::Result<Vec<ExistingPrCommentThread>> {
        let trimmed = body.trim().to_string();
        if trimmed.is_empty() {
            anyhow::bail!("Reply text cannot be empty.");
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        let threads = {
            let mut guard = self.state.write().await;
            let list = guard.threads.entry(pr_key.clone()).or_default();
            if let Some(thread) = list.iter_mut().find(|t| t.id == thread_id) {
                let next_id = thread.comments.len() as u64 + 1;
                thread.comments.push(ExistingPrThreadComment {
                    id: Some(thread_id * 100 + next_id),
                    author: "You".into(),
                    content: trimmed,
                    published_date: Some(Utc::now().to_rfc3339()),
                });
                thread.is_resolved = false;
                thread.status = "active".into();
            }
            list.clone()
        };
        self.emit(BackendEvent::PrWorkspaceUpdated(pr_key.clone()));
        Ok(threads)
    }

    async fn toggle_pr_flag(
        &self,
        pr_key: &PrKey,
        file_path: String,
        side: Option<DiffLineSide>,
        line: Option<usize>,
        commit_sha: Option<String>,
        target_phase_id: Option<String>,
    ) -> anyhow::Result<PrWorkspaceState> {
        let norm_phase = target_phase_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let ws = {
            let mut guard = self.state.write().await;
            let entry = guard.workspaces.entry(pr_key.clone()).or_default();
            let before = entry.flags.len();
            entry
                .flags
                .retain(|f| !(f.file_path == file_path && f.side == side && f.line == line));
            if entry.flags.len() == before {
                let now = Utc::now();
                entry.flags.push(PrFlag {
                    id: format!(
                        "mock-flag-{}-{}-{}",
                        now.timestamp_nanos_opt().unwrap_or(0),
                        line.unwrap_or(0),
                        entry.flags.len()
                    ),
                    file_path,
                    side,
                    line,
                    commit_sha,
                    target_phase_id: norm_phase,
                    created_at: now,
                });
            }
            entry.clone()
        };
        self.emit(BackendEvent::PrWorkspaceUpdated(pr_key.clone()));
        self.emit(BackendEvent::PrListChanged);
        Ok(ws)
    }

    async fn set_pr_flag_phase(
        &self,
        pr_key: &PrKey,
        flag_id: &str,
        target_phase_id: Option<String>,
    ) -> anyhow::Result<PrWorkspaceState> {
        let norm_phase = target_phase_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let ws = {
            let mut guard = self.state.write().await;
            let entry = guard.workspaces.entry(pr_key.clone()).or_default();
            if let Some(flag) = entry.flags.iter_mut().find(|f| f.id == flag_id) {
                flag.target_phase_id = norm_phase;
            }
            entry.clone()
        };
        self.emit(BackendEvent::PrWorkspaceUpdated(pr_key.clone()));
        self.emit(BackendEvent::PrListChanged);
        Ok(ws)
    }

    async fn set_file_finished(
        &self,
        pr_key: &PrKey,
        file_path: String,
        fingerprint: Option<String>,
        commit_sha: Option<String>,
        finished: bool,
    ) -> anyhow::Result<PrWorkspaceState> {
        let ws = {
            let mut guard = self.state.write().await;
            let entry = guard.workspaces.entry(pr_key.clone()).or_default();
            if finished {
                entry.file_reviews.insert(
                    file_path.clone(),
                    PrFileReviewState {
                        file_path,
                        finished_at: Utc::now(),
                        file_fingerprint: fingerprint,
                        commit_sha,
                    },
                );
            } else {
                entry.file_reviews.remove(&file_path);
            }
            entry.clone()
        };
        self.emit(BackendEvent::PrWorkspaceUpdated(pr_key.clone()));
        self.emit(BackendEvent::PrListChanged);
        Ok(ws)
    }

    async fn submit_pr_vote(
        &self,
        pr_key: &PrKey,
        action: PrVoteAction,
        summary: Option<String>,
    ) -> anyhow::Result<()> {
        let host = pr_key.host_type;
        if action.requires_summary(host)
            && summary.as_deref().map(str::trim).unwrap_or("").is_empty()
        {
            anyhow::bail!(
                "A summary comment is required when submitting '{}'.",
                action.label()
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        if let Some(msg) = summary.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            let mut guard = self.state.write().await;
            let tid = guard.next_thread_id;
            guard.next_thread_id += 1;
            guard
                .threads
                .entry(pr_key.clone())
                .or_default()
                .push(ExistingPrCommentThread {
                    id: tid,
                    status: "active".into(),
                    is_resolved: false,
                    comment_type: ReviewCommentType::General,
                    file: None,
                    line_range: None,
                    comments: vec![ExistingPrThreadComment {
                        id: Some(tid * 10 + 1),
                        author: "You".into(),
                        content: msg,
                        published_date: Some(Utc::now().to_rfc3339()),
                    }],
                });
        }
        let _ = self.set_review_finished(pr_key, true).await?;
        Ok(())
    }

    async fn get_review_file_content(
        &self,
        pr_key: &PrKey,
        file_path: &str,
    ) -> anyhow::Result<Option<ReviewFileContent>> {
        let guard = self.state.read().await;
        let Some(rec) = guard
            .prs
            .iter()
            .find(|r| PrKey::from_metadata(&r.metadata) == *pr_key)
        else {
            return Ok(None);
        };
        let Some(review) = rec.review.as_ref() else {
            return Ok(None);
        };
        let normalized = file_path.trim().replace('\\', "/");
        let lines = build_mock_file_lines(&normalized, review);
        Ok(lines.map(|lines| ReviewFileContent {
            file_path: normalized,
            commit_sha: review.commit_sha.clone(),
            lines,
            source: ReviewFileSource::Mock,
        }))
    }

    async fn post_comment(
        &self,
        pr_key: &PrKey,
        comment_id: &str,
        edit: Option<CommentPostEdit>,
    ) -> anyhow::Result<PersistedPrReview> {
        tokio::time::sleep(Duration::from_millis(250)).await;

        let (edited_text, location_override) = match edit {
            Some(e) => (e.text, e.location),
            None => (None, None),
        };

        let updated = {
            let mut guard = self.state.write().await;
            let rec = guard
                .prs
                .iter_mut()
                .find(|r| PrKey::from_metadata(&r.metadata) == *pr_key)
                .ok_or_else(|| anyhow::anyhow!("PR not found"))?;
            let review = rec
                .review
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("No persisted review found"))?;

            let original_comment = review
                .critiqued_comments
                .iter()
                .chain(review.raw_comments.iter())
                .find(|c| c.id == comment_id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("Comment '{comment_id}' not found in review."))?;

            if let Some(ref loc) = location_override {
                if !original_comment.can_edit_location() {
                    if original_comment.comment_type == ReviewCommentType::General {
                        anyhow::bail!("General comments cannot be attached to a file or line.");
                    }
                    if original_comment.status == Some(ReviewCommentStatus::Reply)
                        || original_comment.thread_id.is_some()
                    {
                        anyhow::bail!("Thread replies cannot change line number or be detached.");
                    }
                    anyhow::bail!("This comment cannot change its line location.");
                }
                if let CommentLocationOverride::MoveLine { line, .. } = loc
                    && *line == 0
                {
                    anyhow::bail!("Line number must be greater than zero.");
                }
            }

            let trimmed_edit = match edited_text {
                Some(text) => {
                    let trimmed = text.trim().to_string();
                    if trimmed.is_empty() {
                        anyhow::bail!("Comment text cannot be empty.");
                    }
                    (trimmed != original_comment.comment.trim()).then_some(trimmed)
                }
                None => None,
            };

            let resolved_location = match location_override {
                None => None,
                Some(CommentLocationOverride::DetachToGeneral) => {
                    Some(CommentLocationOverride::DetachToGeneral)
                }
                Some(CommentLocationOverride::MoveLine { line, code_lines }) => {
                    let file_path = original_comment.file.as_deref().unwrap_or_default();
                    let ctx_size = original_comment.context.unwrap_or(3);
                    let effective_code_lines = code_lines
                        .and_then(|lines| {
                            lines.iter().any(|cl| cl.line == line).then(|| {
                                lines
                                    .into_iter()
                                    .map(|mut cl| {
                                        cl.is_target = cl.line == line;
                                        cl
                                    })
                                    .collect::<Vec<_>>()
                            })
                        })
                        .or_else(|| {
                            build_mock_file_lines(file_path, review)
                                .and_then(|all| build_code_context_from_lines(&all, line, ctx_size))
                        });
                    Some(CommentLocationOverride::MoveLine {
                        line,
                        code_lines: effective_code_lines,
                    })
                }
            };

            let mut target_sig: Option<(String, Option<String>, Option<usize>)> = None;
            for c in review
                .critiqued_comments
                .iter_mut()
                .chain(review.raw_comments.iter_mut())
            {
                if c.id == comment_id {
                    target_sig = Some((c.comment.clone(), c.file.clone(), c.line));
                    apply_mock_posted_mutation(
                        c,
                        trimmed_edit.as_deref(),
                        resolved_location.as_ref(),
                    );
                }
            }

            if let Some((orig_text, file, line)) = target_sig {
                for c in review
                    .critiqued_comments
                    .iter_mut()
                    .chain(review.raw_comments.iter_mut())
                {
                    if !c.posted && c.comment == orig_text && c.file == file && c.line == line {
                        apply_mock_posted_mutation(
                            c,
                            trimmed_edit.as_deref(),
                            resolved_location.as_ref(),
                        );
                    }
                }
            }

            let posted_thread_reply = original_comment.thread_id.map(|tid| {
                (
                    tid,
                    trimmed_edit
                        .clone()
                        .unwrap_or_else(|| original_comment.comment.clone()),
                )
            });
            let result = review.clone();

            if let Some((tid, reply_body)) = posted_thread_reply
                && let Some(list) = guard.threads.get_mut(pr_key)
                && let Some(thread) = list.iter_mut().find(|t| t.id == tid)
            {
                let next_id = thread.comments.len() as u64 + 1;
                thread.comments.push(ExistingPrThreadComment {
                    id: Some(tid * 100 + next_id),
                    author: "You".into(),
                    content: reply_body,
                    published_date: Some(Utc::now().to_rfc3339()),
                });
                thread.is_resolved = false;
                thread.status = "active".into();
            }

            result
        };

        self.emit(BackendEvent::ReviewResultUpdated(pr_key.clone()));
        self.emit(BackendEvent::PrListChanged);
        Ok(updated)
    }

    async fn set_comment_dismissed(
        &self,
        pr_key: &PrKey,
        comment_id: &str,
        dismissed: bool,
    ) -> anyhow::Result<PersistedPrReview> {
        let updated = {
            let mut guard = self.state.write().await;
            let rec = guard
                .prs
                .iter_mut()
                .find(|r| PrKey::from_metadata(&r.metadata) == *pr_key)
                .ok_or_else(|| anyhow::anyhow!("PR not found"))?;
            let review = rec
                .review
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("No persisted review found"))?;

            if dismissed {
                review.dismissed_ids.insert(comment_id.to_string());
            } else {
                review.dismissed_ids.remove(comment_id);
            }
            review.clone()
        };

        self.emit(BackendEvent::ReviewResultUpdated(pr_key.clone()));
        Ok(updated)
    }

    async fn load_phases(&self) -> anyhow::Result<Vec<ReviewPhase>> {
        Ok(self.state.read().await.phases.clone())
    }

    async fn list_models(&self) -> anyhow::Result<Vec<CopilotModelInfo>> {
        Ok(self.state.read().await.models.clone())
    }

    async fn get_auth_status(&self) -> anyhow::Result<CopilotAuthStatus> {
        Ok(self.state.read().await.auth_status.clone())
    }

    async fn get_worker_status(&self) -> anyhow::Result<WorkerPoolStatus> {
        let guard = self.state.read().await;
        Ok(compute_worker_status(&guard))
    }

    async fn get_settings(&self) -> anyhow::Result<AppSettings> {
        Ok(self.state.read().await.settings.clone())
    }

    async fn save_settings(
        &self,
        mut settings: AppSettings,
        secrets: SecretUpdates,
    ) -> anyhow::Result<()> {
        if let Some(pat) = secrets.azure_pat {
            settings.connectors.azure_dev_ops.pat = (!pat.trim().is_empty()).then_some(pat);
        }
        if let Some(tok) = secrets.github_token {
            settings.connectors.github.token = (!tok.trim().is_empty()).then_some(tok);
        }
        if let Some(tok) = secrets.confluence_token {
            settings.connectors.atlassian.token = (!tok.trim().is_empty()).then_some(tok);
        }

        let worker_status = {
            let mut guard = self.state.write().await;
            guard.settings = settings.clone();
            compute_worker_status(&guard)
        };

        self.emit(BackendEvent::SettingsChanged(settings));
        self.emit(BackendEvent::WorkerPoolChanged(worker_status));
        Ok(())
    }

    async fn remember_repo_path(&self, repo_name: &str, path: PathBuf) -> anyhow::Result<()> {
        let settings = {
            let mut guard = self.state.write().await;
            guard
                .settings
                .repo_paths
                .insert(repo_name.to_string(), path);
            guard.settings.clone()
        };
        self.emit(BackendEvent::SettingsChanged(settings));
        Ok(())
    }

    async fn inspect_repo_location(&self, pr: &PrMetadata) -> anyhow::Result<RepoLocationStatus> {
        let guard = self.state.read().await;
        if let Some(remembered) = lookup_remembered_repo_path(&guard.settings, &pr.repository_name)
        {
            return Ok(RepoLocationStatus::Found(remembered));
        }

        let Some(base_dir) = guard.settings.default_repos_dir.clone() else {
            return Ok(RepoLocationStatus::NoBaseDir);
        };

        let Some(dir_name) = safe_repo_dir_name(&pr.repository_name) else {
            return Ok(RepoLocationStatus::CloneUnavailable {
                reason: "Repository name is missing or not a valid folder name.".to_string(),
            });
        };

        if let Some(reason) = guard.conflicting_repos.get(&dir_name.to_ascii_lowercase()) {
            return Ok(RepoLocationStatus::NameConflict(RepoNameConflict {
                base_dir: base_dir.clone(),
                existing_path: base_dir.join(&dir_name),
                target_dir_name: dir_name,
                reason: reason.clone(),
            }));
        }

        let Some(expected) = resolve_expected_repo(pr, &guard.settings) else {
            return Ok(RepoLocationStatus::CloneUnavailable {
                reason: "Could not determine clone URL for this repository.".to_string(),
            });
        };

        let (https_url, ssh_url) = build_clone_urls(&expected);
        Ok(RepoLocationStatus::NeedsClone(RepoAutoClonePlan {
            base_dir: base_dir.clone(),
            target_dir: base_dir.join(&dir_name),
            repo_display_name: expected.display_name(),
            https_url,
            ssh_url,
            preferred_protocol: GitCloneProtocol::Https,
        }))
    }

    async fn clone_repo(
        &self,
        pr: &PrMetadata,
        _protocol: GitCloneProtocol,
    ) -> anyhow::Result<PathBuf> {
        let status = self.inspect_repo_location(pr).await?;
        let target_dir = match status {
            RepoLocationStatus::Found(path) => return Ok(path),
            RepoLocationStatus::NeedsClone(plan) => plan.target_dir,
            RepoLocationStatus::NameConflict(conflict) => {
                anyhow::bail!(
                    "Cannot auto-clone because '{}' already exists and conflicts with this repository.",
                    conflict.existing_path.display()
                );
            }
            RepoLocationStatus::NoBaseDir => {
                anyhow::bail!("Default Repos Root Folder is not configured.");
            }
            RepoLocationStatus::CloneUnavailable { reason } => {
                anyhow::bail!("{reason}");
            }
        };

        tokio::time::sleep(Duration::from_millis(600)).await;

        let settings = {
            let mut guard = self.state.write().await;
            guard
                .settings
                .repo_paths
                .insert(pr.repository_name.clone(), target_dir.clone());
            guard.settings.clone()
        };
        self.emit(BackendEvent::SettingsChanged(settings));
        Ok(target_dir)
    }

    async fn remember_author_persona(
        &self,
        author_key: &str,
        persona_name: &str,
    ) -> anyhow::Result<()> {
        let settings = {
            let mut guard = self.state.write().await;
            guard
                .settings
                .author_personas
                .insert(author_key.to_string(), persona_name.to_string());
            guard.settings.clone()
        };
        self.emit(BackendEvent::SettingsChanged(settings));
        Ok(())
    }

    async fn import_from_stitch(&self) -> anyhow::Result<String> {
        tokio::time::sleep(Duration::from_millis(200)).await;
        Ok("Imported 2 connectors, 2 personas, and 2 repo mappings from Stitch (Mock).".to_string())
    }

    async fn start_github_oauth(&self) -> anyhow::Result<()> {
        let state_arc = self.state.clone();
        let tx = self.events_tx.clone();
        self.emit(BackendEvent::GitHubLoginUpdated(
            GitHubLoginState::RequestingCode,
        ));

        runtime().spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let _ = tx.send(BackendEvent::GitHubLoginUpdated(
                GitHubLoginState::AwaitingAuthorization {
                    user_code: "STCH-4829".to_string(),
                    verification_uri: "https://github.com/login/device".to_string(),
                    expires_at: Utc::now() + ChronoDuration::minutes(15),
                    copied: false,
                },
            ));

            tokio::time::sleep(Duration::from_millis(1200)).await;
            let _ = tx.send(BackendEvent::GitHubLoginUpdated(GitHubLoginState::Verifying));

            tokio::time::sleep(Duration::from_millis(700)).await;
            let connected = CopilotAuthStatus::Connected(CopilotAuthInfo {
                is_authenticated: true,
                auth_source: Some(CopilotAuthSource::GitHubOAuth),
                login: Some("mock-reviewer".to_string()),
                auth_type: Some("oauth".to_string()),
                host: Some("github.com".to_string()),
                status_message: Some("Authenticated via GitHub Device Flow (Mock)".to_string()),
                cli_version: Some("1.0.0-mock".to_string()),
                protocol_version: Some("2".to_string()),
            });
            state_arc.write().await.auth_status = connected.clone();
            let _ = tx.send(BackendEvent::AuthStatusChanged(connected));
            let _ = tx.send(BackendEvent::GitHubLoginUpdated(GitHubLoginState::Idle));
        });

        Ok(())
    }

    async fn sign_out_github(&self) -> anyhow::Result<()> {
        let disconnected = CopilotAuthStatus::Disconnected {
            info: None,
            error: Some("Signed out".to_string()),
        };
        self.state.write().await.auth_status = disconnected.clone();
        self.emit(BackendEvent::AuthStatusChanged(disconnected));
        Ok(())
    }

    async fn test_connection(&self, connector: ConnectorKind) -> anyhow::Result<String> {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let guard = self.state.read().await;
        match connector {
            ConnectorKind::AzureDevOps => {
                if guard.settings.connectors.azure_dev_ops.org.trim().is_empty() {
                    anyhow::bail!("Azure DevOps Organization is required.");
                }
                Ok(format!(
                    "Connected to Azure DevOps org '{}' (Mock).",
                    guard.settings.connectors.azure_dev_ops.org
                ))
            }
            ConnectorKind::GitHub => Ok("Connected to GitHub API as @mock-reviewer (Mock).".into()),
            ConnectorKind::Confluence => {
                if guard.settings.connectors.atlassian.url.trim().is_empty() {
                    anyhow::bail!("Confluence URL is required.");
                }
                Ok("Connected to Atlassian Confluence (Mock).".into())
            }
        }
    }

    async fn check_orphan_worktrees(&self) -> anyhow::Result<WorktreeCheckResult> {
        Ok(WorktreeCheckResult {
            directories: vec![PathBuf::from("/tmp/stitch-worktrees/my-repo_pr_118_old")],
        })
    }

    async fn clean_orphan_worktrees(&self) -> anyhow::Result<WorktreeCleanResult> {
        Ok(WorktreeCleanResult {
            removed: 1,
            errors: Vec::new(),
        })
    }

    async fn open_phases_folder(&self) -> anyhow::Result<PathBuf> {
        let dir = crate::infrastructure::phase_loader::default_pr_reviewer_dir();
        crate::infrastructure::phase_loader::ensure_pr_reviewer_dirs(&dir)?;
        crate::infrastructure::phase_loader::open_directory_in_os(&dir)?;
        Ok(dir)
    }

    async fn get_usage_summary(&self) -> anyhow::Result<UsageTelemetrySummary> {
        let guard = self.state.read().await;
        let mut summary = UsageTelemetrySummary::default();
        for rec in &guard.prs {
            if let Some(ref rev) = rec.review {
                summary.reviewed_pr_count += 1;
                summary.session_count += 1;
                summary.total_input_tokens += rev.usage.input_tokens;
                summary.total_output_tokens += rev.usage.output_tokens;
                summary.total_cache_read_tokens += rev.usage.cache_read_tokens;
                summary.total_cost += rev.usage.cost;
            }
        }
        Ok(summary)
    }

    async fn has_stitch_config(&self) -> bool {
        true
    }

    async fn create_starter_phases(&self) -> anyhow::Result<Vec<String>> {
        let mut guard = self.state.write().await;
        if !guard.phases.is_empty() {
            return Ok(Vec::new());
        }
        guard.phases = vec![
            ReviewPhase {
                id: "010-correctness.md".into(),
                title: "Correctness & Bugs".into(),
                group: "Core".into(),
                include: Vec::new(),
                exclude: Vec::new(),
                attach: vec!["description".into(), "story".into()],
                body: "Check changed lines for logic errors, edge cases, and regressions.".into(),
                template: Some("standard-phase.md".into()),
                template_error: None,
                model: None,
                mode: PhaseMode::All,
            },
            ReviewPhase {
                id: "020-security.md".into(),
                title: "Security & Data Safety".into(),
                group: "Security".into(),
                include: Vec::new(),
                exclude: vec!["**/*.md".into(), "**/*.txt".into()],
                attach: Vec::new(),
                body: "Check for injection vulnerabilities, auth gaps, and secret leaks.".into(),
                template: Some("standard-phase.md".into()),
                template_error: None,
                model: None,
                mode: PhaseMode::All,
            },
            ReviewPhase {
                id: "030-maintainability.md".into(),
                title: "Code Quality & Maintainability".into(),
                group: "Quality".into(),
                include: Vec::new(),
                exclude: vec!["**/*.lock".into(), "**/*.min.js".into()],
                attach: Vec::new(),
                body: "Check for complex control flow, duplication, and missing tests.".into(),
                template: Some("standard-phase.md".into()),
                template_error: None,
                model: None,
                mode: PhaseMode::All,
            },
        ];
        Ok(vec![
            "config.json".into(),
            "phases/_critic.md".into(),
            "templates/standard-phase.md".into(),
            "phases/010-correctness.md".into(),
            "phases/020-security.md".into(),
            "phases/030-maintainability.md".into(),
        ])
    }

    async fn get_update_snapshot(&self) -> anyhow::Result<UpdateSnapshot> {
        Ok(self.state.read().await.update_snapshot.clone())
    }

    async fn check_for_updates(&self, is_manual: bool) -> anyhow::Result<()> {
        let (auto_download, skipped_version) = {
            let mut guard = self.state.write().await;
            let busy = matches!(
                guard.update_snapshot.status,
                UpdateStatus::Checking
                    | UpdateStatus::Downloading { .. }
                    | UpdateStatus::Installing { .. }
            ) || (!is_manual
                && matches!(
                    guard.update_snapshot.status,
                    UpdateStatus::ReadyToInstall { .. }
                ));
            if busy {
                return Ok(());
            }
            if is_manual {
                guard.update_snapshot.status = UpdateStatus::Checking;
                self.emit(BackendEvent::UpdateStatusChanged(
                    guard.update_snapshot.clone(),
                ));
            }
            (
                guard.settings.updates.auto_download,
                guard.settings.updates.skipped_version.clone(),
            )
        };

        tokio::time::sleep(Duration::from_millis(300)).await;
        let checked_at = Utc::now();

        let mock_info = UpdateReleaseInfo {
            version: "99.0.0".to_string(),
            tag: "v99.0.0".to_string(),
            release_url: "https://github.com/thealternator89/stitch-review-rs/releases/tag/v99.0.0"
                .to_string(),
            asset: Some(PlatformAsset {
                asset: "Stitch-Review-Setup.exe".to_string(),
                url: "https://github.com/thealternator89/stitch-review-rs/releases/download/v99.0.0/Stitch-Review-Setup.exe".to_string(),
                sha256: "a".repeat(64),
                size: Some(24 * 1024 * 1024),
            }),
        };

        let should_auto_download = {
            let mut guard = self.state.write().await;
            guard.update_snapshot.last_check = Some(checked_at);
            if !is_manual && skipped_version.as_deref() == Some("99.0.0") {
                guard.update_snapshot.status = UpdateStatus::UpToDate { checked_at };
                self.emit(BackendEvent::UpdateStatusChanged(
                    guard.update_snapshot.clone(),
                ));
                false
            } else if auto_download {
                true
            } else {
                guard.update_snapshot.status = UpdateStatus::Available {
                    info: mock_info.clone(),
                    can_auto_install: true,
                };
                self.emit(BackendEvent::UpdateStatusChanged(
                    guard.update_snapshot.clone(),
                ));
                false
            }
        };

        if should_auto_download {
            self.download_update(mock_info).await?;
        }
        Ok(())
    }

    async fn download_update(&self, info: UpdateReleaseInfo) -> anyhow::Result<()> {
        let total = info
            .asset
            .as_ref()
            .and_then(|a| a.size)
            .unwrap_or(24 * 1024 * 1024);
        {
            let mut guard = self.state.write().await;
            if matches!(
                guard.update_snapshot.status,
                UpdateStatus::Downloading { .. } | UpdateStatus::Installing { .. }
            ) {
                return Ok(());
            }
            guard.update_snapshot.status = UpdateStatus::Downloading {
                info: info.clone(),
                downloaded_bytes: 0,
                total_bytes: Some(total),
            };
            self.emit(BackendEvent::UpdateStatusChanged(
                guard.update_snapshot.clone(),
            ));
        }

        let state_arc = self.state.clone();
        let tx = self.events_tx.clone();
        runtime().spawn(async move {
            for step in 1..=4 {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let mut guard = state_arc.write().await;
                if !matches!(guard.update_snapshot.status, UpdateStatus::Downloading { .. }) {
                    return;
                }
                guard.update_snapshot.status = UpdateStatus::Downloading {
                    info: info.clone(),
                    downloaded_bytes: (total * step) / 4,
                    total_bytes: Some(total),
                };
                let _ = tx.send(BackendEvent::UpdateStatusChanged(
                    guard.update_snapshot.clone(),
                ));
            }
            let mut guard = state_arc.write().await;
            guard.update_snapshot.status = UpdateStatus::ReadyToInstall {
                info,
                installer_path: PathBuf::from("Stitch-Review-Setup-99.0.0.exe"),
            };
            let _ = tx.send(BackendEvent::UpdateStatusChanged(
                guard.update_snapshot.clone(),
            ));
        });

        Ok(())
    }

    async fn install_ready_update(&self) -> anyhow::Result<()> {
        let info = {
            let guard = self.state.read().await;
            match &guard.update_snapshot.status {
                UpdateStatus::ReadyToInstall { info, .. } => Some(info.clone()),
                _ => None,
            }
        };
        let msg = "Simulated install skipped in mock mode (STITCH_REVIEW_MOCK=1).".to_string();
        let mut guard = self.state.write().await;
        guard.update_snapshot.status = UpdateStatus::Error {
            message: msg.clone(),
            info,
            checked_at: Utc::now(),
        };
        self.emit(BackendEvent::UpdateStatusChanged(
            guard.update_snapshot.clone(),
        ));
        anyhow::bail!(msg)
    }

    async fn skip_update_version(&self, version: String) -> anyhow::Result<()> {
        let mut guard = self.state.write().await;
        guard.settings.updates.skipped_version = Some(version);
        guard.update_snapshot.status = UpdateStatus::Idle;
        let settings = guard.settings.clone();
        let snap = guard.update_snapshot.clone();
        drop(guard);
        self.emit(BackendEvent::SettingsChanged(settings));
        self.emit(BackendEvent::UpdateStatusChanged(snap));
        Ok(())
    }

    async fn clear_skipped_update_version(&self) -> anyhow::Result<()> {
        let mut guard = self.state.write().await;
        guard.settings.updates.skipped_version = None;
        let settings = guard.settings.clone();
        drop(guard);
        self.emit(BackendEvent::SettingsChanged(settings));
        Ok(())
    }
}

async fn run_mock_pipeline(
    state_arc: Arc<RwLock<MockState>>,
    tx: broadcast::Sender<BackendEvent>,
    key: PrKey,
    config: ReviewJobConfig,
    cancel_rx: watch::Receiver<bool>,
    start_phase_idx: usize,
) {
    // Transition Pending -> Reviewing & snapshot captured flags/agent context IDs
    let (captured_flag_ids, captured_context_ids) = {
        let mut guard = state_arc.write().await;
        let (f_ids, c_ids) = if let Some(ws) = guard.workspaces.get(&key) {
            (
                ws.flags.iter().map(|f| f.id.clone()).collect::<HashSet<_>>(),
                ws.drafts
                    .iter()
                    .filter(|d| d.is_agent_context())
                    .map(|d| d.id.clone())
                    .collect::<HashSet<_>>(),
            )
        } else {
            (HashSet::new(), HashSet::new())
        };
        guard.active_sessions = guard.active_sessions.saturating_add(1);
        if let Some(rec) = guard
            .prs
            .iter_mut()
            .find(|r| PrKey::from_metadata(&r.metadata) == key)
        {
            rec.state = crate::domain::PrReviewState::Reviewing;
            rec.queue_position = None;
            rec.active_status_snippet = Some("Checking out PR worktree...".to_string());
            if let Some(ref prog) = rec.progress {
                let _ = tx.send(BackendEvent::ReviewProgressUpdated(prog.clone()));
            }
        }
        let ws = compute_worker_status(&guard);
        let _ = tx.send(BackendEvent::PrListChanged);
        let _ = tx.send(BackendEvent::WorkerPoolChanged(ws));
        (f_ids, c_ids)
    };

    // Optional simulated error when user enters "dirty" or "fail" in custom instructions
    let lower_instr = config.custom_instructions.to_ascii_lowercase();
    if lower_instr.contains("dirty") || lower_instr.contains("fail") {
        tokio::time::sleep(Duration::from_millis(600)).await;
        if *cancel_rx.borrow() {
            return;
        }
        let is_dirty = lower_instr.contains("dirty");
        let err = PrErrorInfo {
            message: if is_dirty {
                "Local repository has uncommitted changes. Commit/stash or enable Git Worktree Support."
                    .to_string()
            } else {
                "Simulated review failure requested via custom instructions.".to_string()
            },
            is_dirty_repo: is_dirty,
            occurred_at: Utc::now(),
        };
        let ws = {
            let mut guard = state_arc.write().await;
            guard.active_sessions = guard.active_sessions.saturating_sub(1);
            guard.cancel_channels.remove(&key);
            if let Some(rec) = guard
                .prs
                .iter_mut()
                .find(|r| PrKey::from_metadata(&r.metadata) == key)
            {
                rec.state = if rec.review.is_some() {
                    crate::domain::PrReviewState::Reviewed
                } else {
                    crate::domain::PrReviewState::Ready
                };
                rec.active_status_snippet = None;
                rec.progress = None;
                rec.last_error = Some(err.clone());
            }
            compute_worker_status(&guard)
        };
        let _ = tx.send(BackendEvent::ReviewError {
            pr_key: key,
            error: err,
        });
        let _ = tx.send(BackendEvent::PrListChanged);
        let _ = tx.send(BackendEvent::WorkerPoolChanged(ws));
        return;
    }

    let phase_count = config.enabled_phase_ids.len();
    for idx in start_phase_idx..phase_count {
        if *cancel_rx.borrow() {
            return;
        }

        // Mark Running with intent snippet
        let maybe_snapshot = {
            let mut guard = state_arc.write().await;
            let rec = guard
                .prs
                .iter_mut()
                .find(|r| PrKey::from_metadata(&r.metadata) == key);
            if let Some(rec) = rec {
                if let Some(ref mut prog) = rec.progress {
                    if let Some(p) = prog.phases.get_mut(idx) {
                        p.status = PhaseRunStatus::Running;
                        p.status_text = Some(format!("Inspecting changed files for {}...", p.title));
                        rec.active_status_snippet = Some(format!("{}: Inspecting diff...", p.title));
                    }
                    Some(prog.clone())
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(snap) = maybe_snapshot {
            let _ = tx.send(BackendEvent::ReviewProgressUpdated(snap));
            let _ = tx.send(BackendEvent::PrListChanged);
        }

        tokio::time::sleep(Duration::from_millis(650)).await;
        if *cancel_rx.borrow() {
            return;
        }

        // Mark Completed (or Skipped for the last phase if >= 4 phases to show Skipped UI)
        let maybe_snapshot = {
            let mut guard = state_arc.write().await;
            let rec = guard
                .prs
                .iter_mut()
                .find(|r| PrKey::from_metadata(&r.metadata) == key);
            if let Some(rec) = rec {
                if let Some(ref mut prog) = rec.progress {
                    if let Some(p) = prog.phases.get_mut(idx) {
                        if phase_count >= 4 && idx == phase_count - 1 {
                            p.status = PhaseRunStatus::Skipped;
                            p.reason = Some("No matching files found".to_string());
                            p.status_text = None;
                        } else {
                            p.status = PhaseRunStatus::Completed;
                            p.comment_count = (idx % 2) + 1;
                            p.status_text = None;
                        }
                    }
                    Some(prog.clone())
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(snap) = maybe_snapshot {
            let _ = tx.send(BackendEvent::ReviewProgressUpdated(snap));
        }
    }

    // Critic pass if enabled
    if config.critic_enabled {
        if *cancel_rx.borrow() {
            return;
        }
        let maybe_snapshot = {
            let mut guard = state_arc.write().await;
            let rec = guard
                .prs
                .iter_mut()
                .find(|r| PrKey::from_metadata(&r.metadata) == key);
            if let Some(rec) = rec {
                rec.active_status_snippet = Some("AI Critic verifying draft comments...".into());
                if let Some(ref mut prog) = rec.progress {
                    prog.critic_status = Some(PhaseRunStatus::Running);
                    prog.critic_status_text =
                        Some("Checking existing PR threads and deduplicating findings...".into());
                    Some(prog.clone())
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(snap) = maybe_snapshot {
            let _ = tx.send(BackendEvent::ReviewProgressUpdated(snap));
            let _ = tx.send(BackendEvent::PrListChanged);
        }

        tokio::time::sleep(Duration::from_millis(750)).await;
        if *cancel_rx.borrow() {
            return;
        }
    }

    // Complete and persist review
    let (completed_snap, worker_status) = {
        let mut guard = state_arc.write().await;
        guard.active_sessions = guard.active_sessions.saturating_sub(1);
        guard.cancel_channels.remove(&key);
        let models = guard.models.clone();
        let chosen_model = if config.model_override.trim().is_empty() {
            guard.settings.copilot_model.clone()
        } else {
            config.model_override.clone()
        };
        let mult = resolve_billing_multiplier(&models, &chosen_model, None);

        let mut snap_out = None;
        if let Some(rec) = guard
            .prs
            .iter_mut()
            .find(|r| PrKey::from_metadata(&r.metadata) == key)
        {
            if let Some(ref mut prog) = rec.progress {
                if config.critic_enabled {
                    prog.critic_status = Some(PhaseRunStatus::Completed);
                    prog.critic_status_text = Some("Verified 3 comments, rejected 1".into());
                }
                snap_out = Some(prog.clone());
            }

            let phase_progress = rec
                .progress
                .as_ref()
                .map(|p| p.phases.clone())
                .unwrap_or_default();

            let (raw_comments, critiqued_comments) =
                build_generated_mock_comments(&rec.metadata.id);

            let usage = CopilotUsage {
                input_tokens: 18_420,
                output_tokens: 2_310,
                cache_read_tokens: 9_100,
                cost: 0.042 * mult,
                multiplier: Some(mult),
                model: Some(chosen_model.clone()),
                phases: Some(vec![PhaseUsage {
                    phase_title: "Security Audit".into(),
                    model: chosen_model,
                    input_tokens: 18_420,
                    output_tokens: 2_310,
                    cache_read_tokens: 9_100,
                    cost: 0.042 * mult,
                    multiplier: mult,
                }]),
            };

            let commit_sha = rec
                .metadata
                .head_commit_sha
                .clone()
                .unwrap_or_else(|| "e4f91a2b".to_string());
            rec.review = Some(PersistedPrReview {
                key: key.clone(),
                metadata: rec.metadata.clone(),
                commit_sha,
                diff_files: sample_diff_files(),
                phase_progress,
                raw_comments,
                critiqued_comments,
                dismissed_ids: HashSet::new(),
                usage,
                usage_session_id: Some(1),
                critic_ran: config.critic_enabled,
                reviewed_at: Utc::now(),
                viewed_at: None,
                finished_at: None,
            });
            rec.state = crate::domain::PrReviewState::Reviewed;
            rec.tabs.insert(PrTab::Reviewed);
            rec.active_status_snippet = None;
            rec.last_error = None;
            if let Some(ws) = guard.workspaces.get_mut(&key) {
                ws.manual_finished_at = None;
                ws.finished_commit_sha = None;
                if !captured_flag_ids.is_empty() {
                    ws.flags.retain(|f| !captured_flag_ids.contains(&f.id));
                }
                if !captured_context_ids.is_empty() {
                    ws.drafts
                        .retain(|d| !d.is_agent_context() || !captured_context_ids.contains(&d.id));
                }
            }
        }
        (snap_out, compute_worker_status(&guard))
    };

    if let Some(snap) = completed_snap {
        let _ = tx.send(BackendEvent::ReviewProgressUpdated(snap));
    }
    let _ = tx.send(BackendEvent::PrWorkspaceUpdated(key.clone()));
    let _ = tx.send(BackendEvent::ReviewCompleted(key.clone()));
    let _ = tx.send(BackendEvent::ReviewResultUpdated(key));
    let _ = tx.send(BackendEvent::PrListChanged);
    let _ = tx.send(BackendEvent::WorkerPoolChanged(worker_status));
}

fn apply_mock_posted_mutation(
    c: &mut ReviewComment,
    edited_text: Option<&str>,
    location_override: Option<&CommentLocationOverride>,
) {
    if let Some(text) = edited_text {
        c.comment = text.to_string();
    }
    match location_override {
        Some(CommentLocationOverride::MoveLine { line, code_lines }) => {
            c.line = Some(*line);
            c.code_lines = code_lines.clone();
        }
        Some(CommentLocationOverride::DetachToGeneral) => {
            c.comment_type = ReviewCommentType::General;
            c.file = None;
            c.line = None;
            c.context = None;
            c.code_lines = None;
        }
        None => {}
    }
    c.posted = true;
}

fn build_mock_file_lines(file_path: &str, review: &PersistedPrReview) -> Option<Vec<String>> {
    let mut lines: Vec<String> = match file_path {
        "src/db/pool_manager.rs" => (1..=132)
            .map(|ln| match ln {
                1 => "use std::path::Path;".to_string(),
                2 => "use std::sync::Arc;".to_string(),
                3 => "use tokio::sync::Semaphore;".to_string(),
                4 => String::new(),
                5 => "pub struct SqliteConn {".to_string(),
                6 => "    path: String,".to_string(),
                7 => "}".to_string(),
                8 => String::new(),
                9 => "impl SqliteConn {".to_string(),
                10 => "    pub fn open(path: &Path) -> Result<Self, String> {".to_string(),
                11 => "        Ok(Self { path: path.display().to_string() })".to_string(),
                12 => "    }".to_string(),
                13 => "    pub fn exec(&self, _sql: &str) -> Result<(), String> { Ok(()) }".to_string(),
                14 => "}".to_string(),
                15 => "let conn = open()?;".to_string(),
                83 => "// Open and configure a pooled SQLite connection.".to_string(),
                84 => "// Ensure WAL mode and timeouts are applied per connection.".to_string(),
                85 => "pub fn open_connection(path: &Path) -> Result<SqliteConn> {".to_string(),
                86 => "    let conn = SqliteConn::open(path)?;".to_string(),
                87 => "    conn.exec(\"PRAGMA busy_timeout = 5000;\")?;".to_string(),
                88 => "    conn.exec(\"PRAGMA journal_mode = WAL;\")?;".to_string(),
                89 => "    Ok(conn)".to_string(),
                90 => "}".to_string(),
                108 => "pub struct PoolManager {".to_string(),
                109 => "    permits: Arc<Semaphore>,".to_string(),
                110 => "pub fn new_pool(max_readers: usize) -> Self {".to_string(),
                111 => "    let permits = Arc::new(Semaphore::new(max_readers));".to_string(),
                112 => "    Self { permits }".to_string(),
                113 => "}".to_string(),
                132 => "// End of src/db/pool_manager.rs".to_string(),
                _ if ln % 10 == 0 => format!("// pool_manager section marker line {ln}"),
                _ if ln % 7 == 0 => format!("    let _metric_{ln} = conn_state_snapshot({ln});"),
                _ => format!("    // pooled connection helper line {ln}"),
            })
            .collect(),
        "src/api/middleware/rate_limit_v2.rs" => (1..=64)
            .map(|ln| match ln {
                1 => "use std::sync::Arc;".to_string(),
                2 => "use tokio::sync::Mutex;".to_string(),
                30 => "let mut buckets = self.inner.lock().await;".to_string(),
                31 => "self.telemetry.record_hit(&key).await;".to_string(),
                32 => "buckets.check(key)".to_string(),
                64 => "// End of src/api/middleware/rate_limit_v2.rs".to_string(),
                _ if ln % 10 == 0 => format!("// rate_limit_v2 checkpoint line {ln}"),
                _ => format!("    // rate limit middleware line {ln}"),
            })
            .collect(),
        "src/auth/token_refresh.rs" => (1..=80)
            .map(|ln| match ln {
                1 => "use chrono::Utc;".to_string(),
                2 => "use anyhow::Result;".to_string(),
                42 => "pub async fn refresh_if_expired(&self) -> Result<Token> {".to_string(),
                43 => "    let current = self.store.load()?;".to_string(),
                44 => "    if current.needs_refresh(Utc::now()) {".to_string(),
                45 => "        return self.request_new_token(&current).await;".to_string(),
                46 => "    }".to_string(),
                47 => "    Ok(current)".to_string(),
                48 => "}".to_string(),
                80 => "// End of src/auth/token_refresh.rs".to_string(),
                _ if ln % 10 == 0 => format!("// token_refresh checkpoint line {ln}"),
                _ => format!("    // oauth token helper line {ln}"),
            })
            .collect(),
        "src/jwt/validator.rs" => (1..=80)
            .map(|ln| match ln {
                1 => "pub struct Claims { pub aud: Vec<String> }".to_string(),
                53 => "pub fn check_audience(claims: &Claims, expected: &str) -> bool {".to_string(),
                54 => "    claims.aud.iter().any(|a| a.starts_with(expected))".to_string(),
                55 => "}".to_string(),
                80 => "// End of src/jwt/validator.rs".to_string(),
                _ if ln % 10 == 0 => format!("// jwt validator checkpoint line {ln}"),
                _ => format!("    // claim validation helper line {ln}"),
            })
            .collect(),
        _ => return None,
    };

    // Ensure any persisted snippet line for this file matches verbatim.
    for comment in review
        .critiqued_comments
        .iter()
        .chain(review.raw_comments.iter())
    {
        if comment.file.as_deref() == Some(file_path)
            && let Some(ref code_lines) = comment.code_lines
        {
            for cl in code_lines {
                if cl.line > 0 && cl.line <= lines.len() {
                    lines[cl.line - 1] = cl.text.clone();
                }
            }
        }
    }

    Some(lines)
}

fn compute_worker_status(state: &MockState) -> WorkerPoolStatus {
    let cpu = system_cpu_count();
    let max_sessions = state
        .settings
        .global_parallelism
        .unwrap_or_else(|| crate::domain::default_parallelism(cpu))
        .max(1);
    let active_jobs = state
        .prs
        .iter()
        .filter(|r| r.state == crate::domain::PrReviewState::Reviewing)
        .count();
    let queued_jobs = state
        .prs
        .iter()
        .filter(|r| r.state == crate::domain::PrReviewState::Pending)
        .count();
    WorkerPoolStatus {
        active_sessions: state.active_sessions.max(active_jobs),
        max_sessions,
        active_jobs,
        queued_jobs,
    }
}

fn is_in_active_tab(rec: &MockPrRecord) -> bool {
    matches!(
        rec.state,
        crate::domain::PrReviewState::Reviewing | crate::domain::PrReviewState::Pending
    ) || (rec.state == crate::domain::PrReviewState::Reviewed
        && rec
            .review
            .as_ref()
            .is_some_and(|r| r.viewed_at.is_none() && r.finished_at.is_none()))
}

fn is_record_stale(rec: &MockPrRecord, ws: Option<&PrWorkspaceState>) -> bool {
    if rec.state == crate::domain::PrReviewState::Reviewed {
        return rec
            .review
            .as_ref()
            .is_some_and(|rev| is_review_stale(&rev.commit_sha, &rec.metadata));
    }
    if let Some(w) = ws
        && w.manual_finished_at.is_some()
        && let Some(sha) = w.finished_commit_sha.as_deref()
    {
        return is_review_stale(sha, &rec.metadata);
    }
    false
}

fn is_record_finished(rec: &MockPrRecord, ws: Option<&PrWorkspaceState>) -> bool {
    if is_record_stale(rec, ws) {
        return false;
    }
    if rec.state == crate::domain::PrReviewState::Reviewed {
        return rec
            .review
            .as_ref()
            .is_some_and(|rev| rev.finished_at.is_some());
    }
    ws.is_some_and(|w| w.manual_finished_at.is_some())
}

fn is_in_tab(
    rec: &MockPrRecord,
    tab: PrTab,
    workspaces: &HashMap<PrKey, PrWorkspaceState>,
) -> bool {
    let key = PrKey::from_metadata(&rec.metadata);
    let ws = workspaces.get(&key);
    if tab == PrTab::Active {
        is_in_active_tab(rec)
    } else {
        rec.tabs.contains(&tab)
            && is_visible_in_tab(tab, rec.state, is_record_stale(rec, ws), is_record_finished(rec, ws))
    }
}

fn is_record_hidden(rec: &MockPrRecord, hidden_prs: &HashSet<PrKey>) -> bool {
    can_hide_pr(rec.state) && hidden_prs.contains(&PrKey::from_metadata(&rec.metadata))
}

fn to_pr_list_item(
    rec: &MockPrRecord,
    is_hidden: bool,
    ws: Option<&PrWorkspaceState>,
) -> PrListItem {
    let is_stale = is_record_stale(rec, ws);
    let is_finished = is_record_finished(rec, ws);
    let (comment_count, posted_count, reviewed_at, viewed_at, reviewed_commit_sha) =
        if let Some(ref rev) = rec.review {
            let active: Vec<&ReviewComment> = if rev.critic_ran {
                rev.critiqued_comments
                    .iter()
                    .filter(|c| c.status != Some(ReviewCommentStatus::Rejected))
                    .collect()
            } else {
                rev.raw_comments.iter().collect()
            };
            let posted = active.iter().filter(|c| c.posted).count();
            (
                Some(active.len()),
                Some(posted),
                Some(rev.reviewed_at),
                rev.viewed_at,
                Some(rev.commit_sha.clone()),
            )
        } else {
            (None, None, None, None, ws.and_then(|w| w.finished_commit_sha.clone()))
        };

    PrListItem {
        key: PrKey::from_metadata(&rec.metadata),
        metadata: rec.metadata.clone(),
        state: rec.state,
        queue_position: rec.queue_position,
        active_status_snippet: rec.active_status_snippet.clone(),
        last_error: rec.last_error.clone(),
        comment_count,
        posted_count,
        reviewed_at,
        viewed_at,
        reviewed_commit_sha,
        is_stale,
        is_finished,
        is_hidden,
        manual_draft_count: ws.map(|w| w.total_pending_manual_draft_count()).unwrap_or(0),
        agent_context_count: ws.map(|w| w.total_agent_context_count()).unwrap_or(0),
        flag_count: ws.map(|w| w.flags.len()).unwrap_or(0),
        finished_file_count: ws.map(|w| w.file_reviews.len()).unwrap_or(0),
        total_file_count: if rec.metadata.id == "127" { 1 } else { 5 },
    }
}

fn build_mock_changed_files_for_pr(pr_id: &str, pr131_bumped: bool) -> Vec<PrChangedFile> {
    if pr_id == "127" {
        return vec![PrChangedFile {
            path: "src/jwt/validator.rs".into(),
            previous_path: None,
            status: PrDiffStatus::Modified,
            additions: Some(3),
            deletions: Some(2),
            fingerprint: Some("fp-jwt-v1".into()),
            patch: None,
            is_binary: false,
        }];
    }
    build_mock_changed_files(pr131_bumped)
}

fn build_mock_changed_files(pr131_bumped: bool) -> Vec<PrChangedFile> {
    let token_fp = if pr131_bumped { "fp-token-v2" } else { "fp-token-v1" };
    vec![
        PrChangedFile {
            path: "src/auth/token_refresh.rs".into(),
            previous_path: None,
            status: PrDiffStatus::Modified,
            additions: Some(14),
            deletions: Some(6),
            fingerprint: Some(token_fp.into()),
            patch: None,
            is_binary: false,
        },
        PrChangedFile {
            path: "src/db/pool_manager.rs".into(),
            previous_path: None,
            status: PrDiffStatus::Added,
            additions: Some(32),
            deletions: Some(0),
            fingerprint: Some("fp-pool-v1".into()),
            patch: None,
            is_binary: false,
        },
        PrChangedFile {
            path: "src/legacy/session_cache.rs".into(),
            previous_path: None,
            status: PrDiffStatus::Deleted,
            additions: Some(0),
            deletions: Some(18),
            fingerprint: Some("fp-legacy-v1".into()),
            patch: None,
            is_binary: false,
        },
        PrChangedFile {
            path: "src/api/middleware/rate_limit_v2.rs".into(),
            previous_path: Some("src/api/middleware/rate_limit.rs".into()),
            status: PrDiffStatus::Renamed,
            additions: Some(8),
            deletions: Some(3),
            fingerprint: Some("fp-rate-v1".into()),
            patch: None,
            is_binary: false,
        },
        PrChangedFile {
            path: "ui/components/Banner.tsx".into(),
            previous_path: None,
            status: PrDiffStatus::Modified,
            additions: Some(7),
            deletions: Some(4),
            fingerprint: Some("fp-banner-v1".into()),
            patch: None,
            is_binary: false,
        },
    ]
}

fn build_mock_file_pair(path: &str, status: PrDiffStatus) -> (Option<String>, Option<String>) {
    let _ = status;
    match path {
        "src/auth/token_refresh.rs" => {
            let orig: Vec<String> = (1..=80)
                .map(|ln| match ln {
                    1 => "use chrono::Utc;".to_string(),
                    2 => "use anyhow::Result;".to_string(),
                    6 => "const DEFAULT_TTL_SECS: u64 = 300;".to_string(),
                    32 => "    let wait_started = Instant::now();".to_string(),
                    40 => "    let force_refresh = false;".to_string(),
                    42 => "pub fn refresh_if_expired(&self) -> Result<Token> {".to_string(),
                    43 => "    let current = self.store.load()?;".to_string(),
                    44 => "    if current.is_expired(Utc::now()) {".to_string(),
                    45 => "        return self.request_new_token(&current);".to_string(),
                    46 => "    }".to_string(),
                    47 => "    Ok(current)".to_string(),
                    48 => "}".to_string(),
                    80 => "// End of src/auth/token_refresh.rs".to_string(),
                    _ if ln % 10 == 0 => format!("// token_refresh checkpoint line {ln}"),
                    _ => format!("    // oauth token helper line {ln}"),
                })
                .collect();
            let modi: Vec<String> = (1..=80)
                .map(|ln| match ln {
                    1 => "use chrono::Utc;".to_string(),
                    2 => "use anyhow::Result;".to_string(),
                    6 => "const EXPIRY_SKEW: Duration = Duration::from_secs(30);".to_string(),
                    32 => "    let _guard = self.refresh_lock.lock().await;".to_string(),
                    40 => "    let force_refresh = current.expires_within(EXPIRY_SKEW);".to_string(),
                    42 => "pub async fn refresh_if_expired(&self) -> Result<Token> {".to_string(),
                    43 => "    let current = self.store.load()?;".to_string(),
                    44 => "    if current.needs_refresh(Utc::now()) {".to_string(),
                    45 => "        return self.request_new_token(&current).await;".to_string(),
                    46 => "    }".to_string(),
                    47 => "    Ok(current)".to_string(),
                    48 => "}".to_string(),
                    80 => "// End of src/auth/token_refresh.rs".to_string(),
                    _ if ln % 10 == 0 => format!("// token_refresh checkpoint line {ln}"),
                    _ => format!("    // oauth token helper line {ln}"),
                })
                .collect();
            (
                Some(orig.join("\n") + "\n"),
                Some(modi.join("\n") + "\n"),
            )
        }
        "src/db/pool_manager.rs" => {
            let lines: Vec<String> = (1..=132)
                .map(|ln| match ln {
                    1 => "use std::path::Path;".to_string(),
                    2 => "use std::sync::Arc;".to_string(),
                    3 => "use tokio::sync::Semaphore;".to_string(),
                    4 => String::new(),
                    5 => "pub struct SqliteConn {".to_string(),
                    6 => "    path: String,".to_string(),
                    7 => "}".to_string(),
                    8 => String::new(),
                    9 => "impl SqliteConn {".to_string(),
                    10 => "    pub fn open(path: &Path) -> Result<Self, String> {".to_string(),
                    11 => "        Ok(Self { path: path.display().to_string() })".to_string(),
                    12 => "    }".to_string(),
                    13 => "    pub fn exec(&self, _sql: &str) -> Result<(), String> { Ok(()) }".to_string(),
                    14 => "}".to_string(),
                    15 => "let conn = open()?;".to_string(),
                    26 => "pub async fn acquire(&self) -> anyhow::Result<tokio::sync::OwnedSemaphorePermit> {".to_string(),
                    27 => "    let fut = self.permits.clone().acquire_owned();".to_string(),
                    28 => "    let permit = tokio::time::timeout(self.acquire_timeout, fut).await??;".to_string(),
                    29 => "    Ok(permit)".to_string(),
                    83 => "// Open and configure a pooled SQLite connection.".to_string(),
                    84 => "// Ensure WAL mode and timeouts are applied per connection.".to_string(),
                    85 => "pub fn open_connection(path: &Path) -> Result<SqliteConn> {".to_string(),
                    86 => "    let conn = SqliteConn::open(path)?;".to_string(),
                    87 => "    conn.exec(\"PRAGMA busy_timeout = 5000;\")?;".to_string(),
                    88 => "    conn.exec(\"PRAGMA journal_mode = WAL;\")?;".to_string(),
                    89 => "    Ok(conn)".to_string(),
                    90 => "}".to_string(),
                    108 => "pub struct PoolManager {".to_string(),
                    109 => "    permits: Arc<Semaphore>,".to_string(),
                    110 => "pub fn new_pool(max_readers: usize) -> Self {".to_string(),
                    111 => "    let permits = Arc::new(Semaphore::new(max_readers));".to_string(),
                    112 => "    Self { permits }".to_string(),
                    113 => "}".to_string(),
                    132 => "// End of src/db/pool_manager.rs".to_string(),
                    _ if ln % 10 == 0 => format!("// pool_manager section marker line {ln}"),
                    _ if ln % 7 == 0 => format!("    let _metric_{ln} = conn_state_snapshot({ln});"),
                    _ => format!("    // pooled connection helper line {ln}"),
                })
                .collect();
            (None, Some(lines.join("\n") + "\n"))
        }
        "src/legacy/session_cache.rs" => (
            Some(
                [
                    "use std::collections::HashMap;",
                    "",
                    "/// Deprecated global cache replaced by `TokenCache`.",
                    "pub struct LegacySessionCache {",
                    "    entries: HashMap<String, String>,",
                    "}",
                    "",
                    "impl LegacySessionCache {",
                    "    pub fn new() -> Self {",
                    "        Self { entries: HashMap::new() }",
                    "    }",
                    "",
                    "    pub fn get(&self, key: &str) -> Option<&str> {",
                    "        self.entries.get(key).map(String::as_str)",
                    "    }",
                    "",
                    "    pub fn set(&mut self, key: String, value: String) {",
                    "        self.entries.insert(key, value);",
                    "    }",
                    "}",
                ]
                .join("\n")
                    + "\n",
            ),
            None,
        ),
        "src/api/middleware/rate_limit_v2.rs" => {
            let orig: Vec<String> = (1..=64)
                .map(|ln| match ln {
                    1 => "use std::sync::Arc;".to_string(),
                    2 => "use tokio::sync::Mutex;".to_string(),
                    30 => "let mut buckets = self.inner.lock().unwrap();".to_string(),
                    31 => "self.telemetry.record_hit(&key);".to_string(),
                    32 => "buckets.check(key)".to_string(),
                    64 => "// End of src/api/middleware/rate_limit_v2.rs".to_string(),
                    _ if ln % 10 == 0 => format!("// rate_limit_v2 checkpoint line {ln}"),
                    _ => format!("    // rate limit middleware line {ln}"),
                })
                .collect();
            let modi: Vec<String> = (1..=64)
                .map(|ln| match ln {
                    1 => "use std::sync::Arc;".to_string(),
                    2 => "use tokio::sync::Mutex;".to_string(),
                    30 => "let mut buckets = self.inner.lock().await;".to_string(),
                    31 => "self.telemetry.record_hit(&key).await;".to_string(),
                    32 => "buckets.check(key)".to_string(),
                    64 => "// End of src/api/middleware/rate_limit_v2.rs".to_string(),
                    _ if ln % 10 == 0 => format!("// rate_limit_v2 checkpoint line {ln}"),
                    _ => format!("    // rate limit middleware line {ln}"),
                })
                .collect();
            (
                Some(orig.join("\n") + "\n"),
                Some(modi.join("\n") + "\n"),
            )
        }
        "src/jwt/validator.rs" => {
            let orig: Vec<String> = (1..=80)
                .map(|ln| match ln {
                    1 => "pub struct Claims { pub aud: Vec<String> }".to_string(),
                    53 => "pub fn check_audience(claims: &Claims, expected: &str) -> bool {".to_string(),
                    54 => "    claims.aud.iter().any(|a| a.contains(expected))".to_string(),
                    55 => "}".to_string(),
                    80 => "// End of src/jwt/validator.rs".to_string(),
                    _ if ln % 10 == 0 => format!("// jwt validator checkpoint line {ln}"),
                    _ => format!("    // claim validation helper line {ln}"),
                })
                .collect();
            let modi: Vec<String> = (1..=80)
                .map(|ln| match ln {
                    1 => "pub struct Claims { pub aud: Vec<String> }".to_string(),
                    53 => "pub fn check_audience(claims: &Claims, expected: &str) -> bool {".to_string(),
                    54 => "    claims.aud.iter().any(|a| a.starts_with(expected))".to_string(),
                    55 => "}".to_string(),
                    80 => "// End of src/jwt/validator.rs".to_string(),
                    _ if ln % 10 == 0 => format!("// jwt validator checkpoint line {ln}"),
                    _ => format!("    // claim validation helper line {ln}"),
                })
                .collect();
            (
                Some(orig.join("\n") + "\n"),
                Some(modi.join("\n") + "\n"),
            )
        }
        _ => (
            Some(
                [
                    "import React from 'react';",
                    "",
                    "export function Banner({ message }: { message: string }) {",
                    "  return (",
                    "    <div className=\"banner\">",
                    "      <span>{message}</span>",
                    "    </div>",
                    "  );",
                    "}",
                ]
                .join("\n")
                    + "\n",
            ),
            Some(
                [
                    "import React from 'react';",
                    "",
                    "export interface BannerProps {",
                    "  message: string;",
                    "  tone?: 'info' | 'warning';",
                    "}",
                    "",
                    "export function Banner({ message, tone = 'info' }: BannerProps) {",
                    "  return (",
                    "    <div className={`banner banner--${tone}`} role=\"status\">",
                    "      <span>{message}</span>",
                    "    </div>",
                    "  );",
                    "}",
                ]
                .join("\n")
                    + "\n",
            ),
        ),
    }
}

fn build_mock_reviewers(host: PrHostType) -> Vec<PrReviewer> {
    match host {
        PrHostType::Azure => vec![
            PrReviewer {
                display_name: "Priya Patel".into(),
                unique_name: "priya@acme.dev".into(),
                vote_label: "Approved with suggestions".into(),
                is_approved: true,
                is_rejected: false,
                is_required: true,
            },
            PrReviewer {
                display_name: "Marcus Chen".into(),
                unique_name: "marcus@acme.dev".into(),
                vote_label: "No vote".into(),
                is_approved: false,
                is_rejected: false,
                is_required: false,
            },
        ],
        PrHostType::GitHub => vec![
            PrReviewer {
                display_name: "octo-lead".into(),
                unique_name: "octo-lead".into(),
                vote_label: "Approved".into(),
                is_approved: true,
                is_rejected: false,
                is_required: false,
            },
            PrReviewer {
                display_name: "sara-dev".into(),
                unique_name: "sara-dev".into(),
                vote_label: "Requested".into(),
                is_approved: false,
                is_rejected: false,
                is_required: false,
            },
        ],
    }
}

fn sample_diff_files() -> Vec<PrDiffFile> {
    vec![
        PrDiffFile {
            path: "src/auth/token_refresh.rs".into(),
            status: PrDiffStatus::Modified,
        },
        PrDiffFile {
            path: "src/db/pool_manager.rs".into(),
            status: PrDiffStatus::Added,
        },
        PrDiffFile {
            path: "src/legacy/session_cache.rs".into(),
            status: PrDiffStatus::Deleted,
        },
        PrDiffFile {
            path: "src/api/middleware/rate_limit_v2.rs".into(),
            status: PrDiffStatus::Renamed,
        },
        PrDiffFile {
            path: "scripts/deploy.sh".into(),
            status: PrDiffStatus::TypeChanged,
        },
    ]
}

fn build_generated_mock_comments(pr_id: &str) -> (Vec<ReviewComment>, Vec<ReviewComment>) {
    let raw1 = ReviewComment {
        id: format!("raw-1-{pr_id}"),
        comment_type: ReviewCommentType::Line,
        file: Some("src/auth/token_refresh.rs".into()),
        line: Some(44),
        context: Some(3),
        comment: "### Race condition on concurrent refresh\n\nTwo tasks calling `refresh_if_expired()` concurrently will both issue OAuth refresh requests, invalidating the first rotated refresh token.\n\nConsider guarding with a `tokio::sync::Mutex<()>` and re-checking `needs_refresh()` after acquiring the lock.".into(),
        phase: Some("Security Audit".into()),
        phase_id: Some("020-security-audit.md".into()),
        code_lines: Some(vec![
            CodeContextLine { line: 42, text: "pub async fn refresh_if_expired(&self) -> Result<Token> {".into(), is_target: false },
            CodeContextLine { line: 43, text: "    let current = self.store.load()?;".into(), is_target: false },
            CodeContextLine { line: 44, text: "    if current.needs_refresh(Utc::now()) {".into(), is_target: true },
            CodeContextLine { line: 45, text: "        return self.request_new_token(&current).await;".into(), is_target: false },
            CodeContextLine { line: 46, text: "    }".into(), is_target: false },
        ]),
        posted: false,
        status: None,
        reason: None,
        thread_id: None,
        merged_from_indices: None,
    };

    let raw2 = ReviewComment {
        id: format!("raw-2-{pr_id}"),
        comment_type: ReviewCommentType::General,
        file: None,
        line: None,
        context: None,
        comment: "Please add an integration test covering `RefreshError::InvalidGrant` so keychain cleanup is verified.".into(),
        phase: Some("Definition of Done".into()),
        phase_id: Some("010-definition-of-done.md".into()),
        code_lines: None,
        posted: false,
        status: None,
        reason: None,
        thread_id: None,
        merged_from_indices: None,
    };

    let crit1 = ReviewComment {
        id: format!("critic-1-{pr_id}"),
        status: Some(ReviewCommentStatus::Approved),
        ..raw1.clone()
    };
    let crit2 = ReviewComment {
        id: format!("critic-2-{pr_id}"),
        status: Some(ReviewCommentStatus::Edited),
        ..raw2.clone()
    };

    (vec![raw1, raw2], vec![crit1, crit2])
}

fn build_initial_mock_state() -> MockState {
    let now = Utc::now();
    let models = vec![
        CopilotModelInfo {
            id: "auto".into(),
            name: "Auto (Recommended)".into(),
            billing_multiplier: None,
        },
        CopilotModelInfo {
            id: "claude-sonnet-4".into(),
            name: "Claude Sonnet 4".into(),
            billing_multiplier: Some(1.0),
        },
        CopilotModelInfo {
            id: "gpt-4.1".into(),
            name: "GPT-4.1".into(),
            billing_multiplier: Some(0.0),
        },
        CopilotModelInfo {
            id: "claude-haiku-4.5".into(),
            name: "Claude Haiku 4.5".into(),
            billing_multiplier: Some(0.33),
        },
        CopilotModelInfo {
            id: "claude-opus-4".into(),
            name: "Claude Opus 4".into(),
            billing_multiplier: Some(3.0),
        },
    ];

    let phases = vec![
        ReviewPhase {
            id: "010-definition-of-done.md".into(),
            title: "Definition of Done".into(),
            group: "Ungrouped".into(),
            include: vec![],
            exclude: vec![],
            attach: vec!["description".into(), "story".into()],
            body: "Verify acceptance criteria and test coverage.".into(),
            template: Some("standard-phase.md".into()),
            template_error: None,
            model: None,
            mode: PhaseMode::All,
        },
        ReviewPhase {
            id: "020-security-audit.md".into(),
            title: "Security Audit".into(),
            group: "Security".into(),
            include: vec!["src/**/*.rs".into()],
            exclude: vec!["**/tests/**".into()],
            attach: vec!["description".into()],
            body: "Check auth boundaries, path traversal, and secret handling.".into(),
            template: None,
            template_error: None,
            model: Some("claude-sonnet-4".into()),
            mode: PhaseMode::Manual,
        },
        ReviewPhase {
            id: "025-legacy-check.md".into(),
            title: "Legacy Security Check".into(),
            group: "Security".into(),
            include: vec![],
            exclude: vec![],
            attach: vec![],
            body: "Deprecated check.".into(),
            template: None,
            template_error: None,
            model: Some("deprecated-model-v0".into()),
            mode: PhaseMode::All,
        },
        ReviewPhase {
            id: "030-performance.md".into(),
            title: "Performance & Concurrency".into(),
            group: "Performance".into(),
            include: vec!["**/*.rs".into()],
            exclude: vec![],
            attach: vec![],
            body: "Check lock contention, unbounded spawns, and allocations.".into(),
            template: None,
            template_error: None,
            model: None,
            mode: PhaseMode::All,
        },
        ReviewPhase {
            id: "040-style-guide.md".into(),
            title: "Rust Style & Idioms".into(),
            group: "Style".into(),
            include: vec!["**/*.rs".into()],
            exclude: vec![],
            attach: vec![],
            body: "Check clarity, error propagation, and module boundaries.".into(),
            template: None,
            template_error: None,
            model: None,
            mode: PhaseMode::Auto,
        },
        ReviewPhase {
            id: "050-broken-template.md".into(),
            title: "Broken Template Phase".into(),
            group: "Style".into(),
            include: vec![],
            exclude: vec![],
            attach: vec![],
            body: "Uses missing template.".into(),
            template: Some("missing.md".into()),
            template_error: Some(
                "Template \"missing.md\" is missing the required <%content%> placeholder.".into(),
            ),
            model: None,
            mode: PhaseMode::All,
        },
    ];

    let mut settings = AppSettings::default();
    settings.connectors.azure_dev_ops.org = "acme-engineering".into();
    settings.connectors.azure_dev_ops.project = "platform".into();
    settings.connectors.azure_dev_ops.pat = Some("mock-azure-pat".into());
    settings.connectors.github.owner = "acme".into();
    settings.connectors.atlassian.url = "https://acme.atlassian.net/wiki".into();
    settings.connectors.atlassian.username = "reviewer@acme.dev".into();
    settings.global_parallelism = Some(4);
    settings.per_pr_parallelism = Some(2);
    settings.git_worktree_base_dir = Some(PathBuf::from("/tmp/stitch-worktrees"));
    settings.default_repos_dir = Some(PathBuf::from("/Users/dev/repos"));
    settings.pr_reviewer = PrReviewerSettingsConfig {
        personas: vec![
            ReviewPersona {
                name: "Strict Reviewer".into(),
                guidelines: "Focus on correctness, concurrency hazards, and missing edge-case tests."
                    .into(),
            },
            ReviewPersona {
                name: "Mentor".into(),
                guidelines: "Explain the why behind suggestions and offer concise code examples."
                    .into(),
            },
        ],
        critic_enabled: true,
    };
    settings
        .repo_paths
        .insert("my-repo".into(), PathBuf::from("/Users/dev/repos/my-repo"));
    settings
        .repo_paths
        .insert("api-core".into(), PathBuf::from("/Users/dev/repos/api-core"));
    settings
        .author_personas
        .insert("alice@acme.dev".into(), "Strict Reviewer".into());
    settings
        .author_personas
        .insert("bob@acme.dev".into(), "Mentor".into());

    // Sample PR #142 (Reviewing)
    let pr_142_meta = PrMetadata {
        id: "142".into(),
        title: "Fix token refresh race condition".into(),
        description: "Serializes OAuth refresh calls using a single-flight mutex.".into(),
        source_branch: "fix/token-refresh-race".into(),
        target_branch: "main".into(),
        author: "Alice Chen".into(),
        author_unique_name: "alice@acme.dev".into(),
        repository_name: "my-repo".into(),
        repository_id: Some("repo-1".into()),
        host_type: PrHostType::Azure,
        url: Some("https://dev.azure.com/acme-engineering/platform/_git/my-repo/pullrequest/142".into()),
        head_commit_sha: Some("8a41f0c".into()),
        merge_commit_sha: None,
    };
    let pr_142_progress = ReviewProgressSnapshot {
        pr_key: PrKey::from_metadata(&pr_142_meta),
        pr_title: pr_142_meta.title.clone(),
        commit_sha: Some("8a41f0c".into()),
        diff_files: sample_diff_files(),
        phases: vec![
            PhaseProgress {
                id: "010-definition-of-done.md".into(),
                title: "Definition of Done".into(),
                group: "Ungrouped".into(),
                status: PhaseRunStatus::Completed,
                status_text: None,
                reason: None,
                comment_count: 1,
            },
            PhaseProgress {
                id: "020-security-audit.md".into(),
                title: "Security Audit".into(),
                group: "Security".into(),
                status: PhaseRunStatus::Running,
                status_text: Some("Checking token_refresh.rs for lock ordering...".into()),
                reason: None,
                comment_count: 0,
            },
            PhaseProgress {
                id: "030-performance.md".into(),
                title: "Performance & Concurrency".into(),
                group: "Performance".into(),
                status: PhaseRunStatus::Pending,
                status_text: None,
                reason: None,
                comment_count: 0,
            },
            PhaseProgress {
                id: "040-style-guide.md".into(),
                title: "Rust Style & Idioms".into(),
                group: "Style".into(),
                status: PhaseRunStatus::Pending,
                status_text: None,
                reason: None,
                comment_count: 0,
            },
        ],
        critic_status: Some(PhaseRunStatus::Pending),
        critic_status_text: None,
    };

    // Sample PR #140 (Pending)
    let pr_140_meta = PrMetadata {
        id: "140".into(),
        title: "Add structured audit logging for webhook deliveries".into(),
        description: "Logs webhook payload hashes and retry counts.".into(),
        source_branch: "feat/webhook-audit".into(),
        target_branch: "main".into(),
        author: "Dana Patel".into(),
        author_unique_name: "dana@acme.dev".into(),
        repository_name: "my-repo".into(),
        repository_id: Some("repo-1".into()),
        host_type: PrHostType::Azure,
        url: Some("https://dev.azure.com/acme-engineering/platform/_git/my-repo/pullrequest/140".into()),
        head_commit_sha: Some("51d2e8a".into()),
        merge_commit_sha: None,
    };

    // Sample PR #139 (Ready)
    let pr_139_meta = PrMetadata {
        id: "139".into(),
        title: "Add rate limiting middleware".into(),
        description: "Token bucket limiter per tenant.".into(),
        source_branch: "feat/rate-limiter".into(),
        target_branch: "main".into(),
        author: "Bob Miller".into(),
        author_unique_name: "bob@acme.dev".into(),
        repository_name: "my-repo".into(),
        repository_id: Some("repo-1".into()),
        host_type: PrHostType::Azure,
        url: Some("https://dev.azure.com/acme-engineering/platform/_git/my-repo/pullrequest/139".into()),
        head_commit_sha: Some("9b3c410".into()),
        merge_commit_sha: None,
    };

    // Sample PR #138 (Ready + orthogonal error strip, unmapped repo path)
    let pr_138_meta = PrMetadata {
        id: "138".into(),
        title: "Upgrade Stripe webhook signature verifier".into(),
        description: "Supports v2 timestamp tolerance window.".into(),
        source_branch: "chore/stripe-sig".into(),
        target_branch: "main".into(),
        author: "You".into(),
        author_unique_name: "me@acme.dev".into(),
        repository_name: "payments-svc".into(),
        repository_id: Some("repo-2".into()),
        host_type: PrHostType::Azure,
        url: Some("https://dev.azure.com/acme-engineering/platform/_git/payments-svc/pullrequest/138".into()),
        head_commit_sha: Some("2f7a6d1".into()),
        merge_commit_sha: None,
    };

    // Sample PR #131 (Reviewed — rich multi-badge comments & rejected comments)
    let pr_131_meta = PrMetadata {
        id: "131".into(),
        title: "Refactor SQLite connection pool".into(),
        description: "Enables WAL mode and busy_timeout across all readers.".into(),
        source_branch: "refactor/sqlite-pool".into(),
        target_branch: "main".into(),
        author: "Carol Wu".into(),
        author_unique_name: "carol@acme.dev".into(),
        repository_name: "api-core".into(),
        repository_id: Some("repo-3".into()),
        host_type: PrHostType::Azure,
        url: Some("https://dev.azure.com/acme-engineering/platform/_git/api-core/pullrequest/131".into()),
        head_commit_sha: Some("7c31d90a".into()),
        merge_commit_sha: None,
    };
    let pr_131_review = build_rich_reviewed_pr(&pr_131_meta, now - ChronoDuration::minutes(24));

    // Sample PR #127 (Reviewed tab only — persisted merged PR)
    let pr_127_meta = PrMetadata {
        id: "127".into(),
        title: "Harden JWT audience validation on internal routes".into(),
        description: "Rejects tokens without explicit service audience claim.".into(),
        source_branch: "sec/jwt-aud".into(),
        target_branch: "main".into(),
        author: "Eve Torres".into(),
        author_unique_name: "eve@acme.dev".into(),
        repository_name: "auth-gateway".into(),
        repository_id: Some("repo-4".into()),
        host_type: PrHostType::GitHub,
        url: Some("https://github.com/acme/auth-gateway/pull/127".into()),
        head_commit_sha: None,
        merge_commit_sha: None,
    };
    let pr_127_review = build_second_reviewed_pr(&pr_127_meta, now - ChronoDuration::hours(5));

    let prs = vec![
        MockPrRecord {
            metadata: pr_142_meta,
            tabs: [PrTab::Assigned, PrTab::All].into_iter().collect(),
            state: crate::domain::PrReviewState::Reviewing,
            queue_position: None,
            active_status_snippet: Some("Security Audit: Checking token_refresh.rs...".into()),
            last_error: None,
            progress: Some(pr_142_progress),
            review: None,
        },
        MockPrRecord {
            metadata: pr_140_meta,
            tabs: [PrTab::Assigned, PrTab::All].into_iter().collect(),
            state: crate::domain::PrReviewState::Pending,
            queue_position: Some(1),
            active_status_snippet: Some("Waiting for available worker slot".into()),
            last_error: None,
            progress: None,
            review: None,
        },
        MockPrRecord {
            metadata: pr_139_meta,
            tabs: [PrTab::Assigned, PrTab::All].into_iter().collect(),
            state: crate::domain::PrReviewState::Ready,
            queue_position: None,
            active_status_snippet: None,
            last_error: None,
            progress: None,
            review: None,
        },
        MockPrRecord {
            metadata: pr_138_meta,
            tabs: [PrTab::Created, PrTab::All].into_iter().collect(),
            state: crate::domain::PrReviewState::Ready,
            queue_position: None,
            active_status_snippet: None,
            last_error: Some(PrErrorInfo {
                message: "Previous run timed out after 180s waiting on Copilot CLI.".into(),
                is_dirty_repo: false,
                occurred_at: now - ChronoDuration::minutes(8),
            }),
            progress: None,
            review: None,
        },
        MockPrRecord {
            metadata: pr_131_meta,
            tabs: [PrTab::Created, PrTab::All, PrTab::Reviewed]
                .into_iter()
                .collect(),
            state: crate::domain::PrReviewState::Reviewed,
            queue_position: None,
            active_status_snippet: None,
            last_error: None,
            progress: None,
            review: Some(pr_131_review),
        },
        MockPrRecord {
            metadata: pr_127_meta,
            tabs: [PrTab::Reviewed].into_iter().collect(),
            state: crate::domain::PrReviewState::Reviewed,
            queue_position: None,
            active_status_snippet: None,
            last_error: None,
            progress: None,
            review: Some(pr_127_review),
        },
    ];

    let mut threads = HashMap::new();
    let pr131_key = PrKey::new(PrHostType::Azure, "api-core", "131");
    threads.insert(
        pr131_key.clone(),
        vec![
            ExistingPrCommentThread {
                id: 42,
                status: "fixed".into(),
                is_resolved: true,
                comment_type: ReviewCommentType::Line,
                file: Some("src/api/middleware/rate_limit_v2.rs".into()),
                line_range: Some(ExistingPrCommentLineRange {
                    start_line: Some(30),
                    end_line: Some(31),
                    side: DiffLineSide::Modified,
                }),
                comments: vec![
                    ExistingPrThreadComment {
                        id: Some(1),
                        author: "Priya Patel".into(),
                        content: "Careful holding this mutex guard across the `.await` on `record_hit` — can we switch locks or drop the guard first?".into(),
                        published_date: Some((now - ChronoDuration::hours(6)).to_rfc3339()),
                    },
                    ExistingPrThreadComment {
                        id: Some(2),
                        author: "Author".into(),
                        content: "Switched to `tokio::sync::Mutex` so it is `Send` across the await point; marking resolved.".into(),
                        published_date: Some((now - ChronoDuration::hours(5)).to_rfc3339()),
                    },
                ],
            },
            ExistingPrCommentThread {
                id: 777,
                status: "active".into(),
                is_resolved: false,
                comment_type: ReviewCommentType::Line,
                file: Some("src/auth/token_refresh.rs".into()),
                line_range: Some(ExistingPrCommentLineRange {
                    start_line: Some(32),
                    end_line: Some(32),
                    side: DiffLineSide::Modified,
                }),
                comments: vec![ExistingPrThreadComment {
                    id: Some(1),
                    author: "Priya Patel".into(),
                    content: "Should we also log when the lock wait exceeds 2s?".into(),
                    published_date: Some((now - ChronoDuration::hours(3)).to_rfc3339()),
                }],
            },
            ExistingPrCommentThread {
                id: 778,
                status: "fixed".into(),
                is_resolved: true,
                comment_type: ReviewCommentType::Line,
                file: Some("src/auth/token_refresh.rs".into()),
                line_range: Some(ExistingPrCommentLineRange {
                    start_line: Some(6),
                    end_line: Some(6),
                    side: DiffLineSide::Modified,
                }),
                comments: vec![
                    ExistingPrThreadComment {
                        id: Some(1),
                        author: "Marcus Chen".into(),
                        content: "Let's extract the 30s skew into a named constant.".into(),
                        published_date: Some((now - ChronoDuration::hours(5)).to_rfc3339()),
                    },
                    ExistingPrThreadComment {
                        id: Some(2),
                        author: "Author".into(),
                        content: "Done — added `EXPIRY_SKEW`.".into(),
                        published_date: Some((now - ChronoDuration::hours(4)).to_rfc3339()),
                    },
                ],
            },
            ExistingPrCommentThread {
                id: 779,
                status: "active".into(),
                is_resolved: false,
                comment_type: ReviewCommentType::General,
                file: None,
                line_range: None,
                comments: vec![ExistingPrThreadComment {
                    id: Some(1),
                    author: "Priya Patel".into(),
                    content: "Great cleanup removing `LegacySessionCache`!".into(),
                    published_date: Some((now - ChronoDuration::hours(2)).to_rfc3339()),
                }],
            },
        ],
    );

    let mut workspaces = HashMap::new();
    let mut pr131_ws = PrWorkspaceState::default();
    pr131_ws.drafts.push(ManualDraftComment {
        id: "mock-draft-1".into(),
        comment_type: ReviewCommentType::Line,
        file: Some("src/db/pool_manager.rs".into()),
        side: DiffLineSide::Modified,
        start_line: Some(26),
        end_line: Some(29),
        body: "Consider surfacing a typed `PoolTimeout` error here so callers can retry cleanly.".into(),
        posted: false,
        kind: ManualCommentKind::PrComment,
        target_phase_id: None,
        created_at: now - ChronoDuration::minutes(25),
        updated_at: now - ChronoDuration::minutes(25),
    });
    pr131_ws.drafts.push(ManualDraftComment {
        id: "mock-agent-ctx-1".into(),
        comment_type: ReviewCommentType::Line,
        file: Some("src/auth/token_refresh.rs".into()),
        side: DiffLineSide::Modified,
        start_line: Some(42),
        end_line: Some(45),
        body: "Please check whether concurrent token refreshes can race and invalidate the rotated refresh token.".into(),
        posted: false,
        kind: ManualCommentKind::AgentContext,
        target_phase_id: Some("020-security-audit.md".into()),
        created_at: now - ChronoDuration::minutes(22),
        updated_at: now - ChronoDuration::minutes(22),
    });
    pr131_ws.drafts.push(ManualDraftComment {
        id: "mock-agent-ctx-gen".into(),
        comment_type: ReviewCommentType::General,
        file: None,
        side: DiffLineSide::Modified,
        start_line: None,
        end_line: None,
        body: "Pay special attention to cancellation safety and connection cleanup paths across the whole PR.".into(),
        posted: false,
        kind: ManualCommentKind::AgentContext,
        target_phase_id: None,
        created_at: now - ChronoDuration::minutes(21),
        updated_at: now - ChronoDuration::minutes(21),
    });
    pr131_ws.flags.push(PrFlag {
        id: "mock-flag-1".into(),
        file_path: "src/auth/token_refresh.rs".into(),
        side: Some(DiffLineSide::Modified),
        line: Some(40),
        commit_sha: Some("7c31d90a".into()),
        target_phase_id: Some("020-security-audit.md".into()),
        created_at: now - ChronoDuration::minutes(20),
    });
    pr131_ws.file_reviews.insert(
        "src/legacy/session_cache.rs".into(),
        PrFileReviewState {
            file_path: "src/legacy/session_cache.rs".into(),
            finished_at: now - ChronoDuration::minutes(15),
            file_fingerprint: Some("fp-legacy-v1".into()),
            commit_sha: Some("7c31d90a".into()),
        },
    );
    workspaces.insert(pr131_key, pr131_ws);

    MockState {
        prs,
        phases,
        models,
        settings,
        auth_status: CopilotAuthStatus::Connected(CopilotAuthInfo {
            is_authenticated: true,
            auth_source: Some(CopilotAuthSource::GitHubOAuth),
            login: Some("mock-reviewer".into()),
            auth_type: Some("oauth".into()),
            host: Some("github.com".into()),
            status_message: Some("Connected (Mock)".into()),
            cli_version: Some("1.0.0-mock".into()),
            protocol_version: Some("2".into()),
        }),
        cancel_channels: HashMap::new(),
        hidden_prs: HashSet::new(),
        workspaces,
        threads,
        next_thread_id: 900,
        pr131_refreshed: false,
        conflicting_repos: HashMap::from([(
            "auth-gateway".to_string(),
            RepoConflictReason::DifferentRemote {
                existing_remote_url: "https://github.com/personal-sandbox/auth-gateway.git"
                    .to_string(),
                expected_repo: "acme/auth-gateway".to_string(),
            },
        )]),
        active_sessions: 1,
        demo_started: false,
        update_snapshot: UpdateSnapshot {
            status: UpdateStatus::Idle,
            last_check: None,
            can_auto_install: true,
        },
    }
}

fn build_rich_reviewed_pr(
    meta: &PrMetadata,
    reviewed_at: chrono::DateTime<Utc>,
) -> PersistedPrReview {
    let c1 = ReviewComment {
        id: "critic-1".into(),
        comment_type: ReviewCommentType::Line,
        file: Some("src/db/pool_manager.rs".into()),
        line: Some(88),
        context: Some(3),
        comment: "### Missing `PRAGMA foreign_keys = ON` on pooled connections\n\n`WAL` and `busy_timeout` are configured in `open_connection()`, but `foreign_keys = ON` is only set on the migration connection. SQLite resets `foreign_keys` per connection.".into(),
        phase: Some("Security Audit".into()),
        phase_id: Some("020-security-audit.md".into()),
        code_lines: Some(vec![
            CodeContextLine { line: 85, text: "pub fn open_connection(path: &Path) -> Result<SqliteConn> {".into(), is_target: false },
            CodeContextLine { line: 86, text: "    let conn = SqliteConn::open(path)?;".into(), is_target: false },
            CodeContextLine { line: 87, text: "    conn.exec(\"PRAGMA busy_timeout = 5000;\")?;".into(), is_target: false },
            CodeContextLine { line: 88, text: "    conn.exec(\"PRAGMA journal_mode = WAL;\")?;".into(), is_target: true },
            CodeContextLine { line: 89, text: "    Ok(conn)".into(), is_target: false },
        ]),
        posted: false,
        status: Some(ReviewCommentStatus::Approved),
        reason: None,
        thread_id: None,
        merged_from_indices: None,
    };

    let c2 = ReviewComment {
        id: "critic-2".into(),
        comment_type: ReviewCommentType::Line,
        file: Some("src/db/pool_manager.rs".into()),
        line: Some(112),
        context: Some(2),
        comment: "Consider bounding the reader semaphore to `max_readers.max(1)` so a zero config value cannot deadlock all queries.".into(),
        phase: Some("Performance & Concurrency".into()),
        phase_id: Some("030-performance.md".into()),
        code_lines: Some(vec![
            CodeContextLine { line: 110, text: "pub fn new_pool(max_readers: usize) -> Self {".into(), is_target: false },
            CodeContextLine { line: 111, text: "    let permits = Arc::new(Semaphore::new(max_readers));".into(), is_target: false },
            CodeContextLine { line: 112, text: "    Self { permits }".into(), is_target: true },
            CodeContextLine { line: 113, text: "}".into(), is_target: false },
        ]),
        posted: false,
        status: Some(ReviewCommentStatus::Edited),
        reason: None,
        thread_id: None,
        merged_from_indices: None,
    };

    let c3 = ReviewComment {
        id: "critic-3".into(),
        comment_type: ReviewCommentType::General,
        file: None,
        line: None,
        context: None,
        comment: "Two phases noted that `usage_sessions` retention pruning runs synchronously during startup. Moving `prune_expired_sessions()` onto a background Tokio task avoids delaying tray startup on large histories.".into(),
        phase: Some("Performance & Concurrency".into()),
        phase_id: Some("030-performance.md".into()),
        code_lines: None,
        posted: false,
        status: Some(ReviewCommentStatus::Merged),
        reason: None,
        thread_id: None,
        merged_from_indices: Some(vec![2, 4]),
    };

    let c4 = ReviewComment {
        id: "critic-4".into(),
        comment_type: ReviewCommentType::Line,
        file: Some("src/api/middleware/rate_limit_v2.rs".into()),
        line: Some(31),
        context: Some(2),
        comment: "Thread #42 was marked resolved, but `tokio::sync::Mutex` is still held across `.await` on line 31. Suggest switching to `std::sync::Mutex` or dropping the guard before awaiting.".into(),
        phase: Some("Performance & Concurrency".into()),
        phase_id: Some("030-performance.md".into()),
        code_lines: Some(vec![
            CodeContextLine { line: 30, text: "let mut buckets = self.inner.lock().await;".into(), is_target: false },
            CodeContextLine { line: 31, text: "self.telemetry.record_hit(&key).await;".into(), is_target: true },
            CodeContextLine { line: 32, text: "buckets.check(key)".into(), is_target: false },
        ]),
        posted: false,
        status: Some(ReviewCommentStatus::Reply),
        reason: None,
        thread_id: Some(42),
        merged_from_indices: None,
    };

    let rej1 = ReviewComment {
        id: "critic-5".into(),
        comment_type: ReviewCommentType::Line,
        file: Some("src/db/pool_manager.rs".into()),
        line: Some(15),
        context: Some(1),
        comment: "Rename `conn` to `connection` for clarity.".into(),
        phase: Some("Rust Style & Idioms".into()),
        phase_id: Some("040-style-guide.md".into()),
        code_lines: Some(vec![CodeContextLine {
            line: 15,
            text: "let conn = open()?;".into(),
            is_target: true,
        }]),
        posted: false,
        status: Some(ReviewCommentStatus::Rejected),
        reason: Some("Pedantic nitpick".into()),
        thread_id: None,
        merged_from_indices: None,
    };

    let rej2 = ReviewComment {
        id: "critic-6".into(),
        comment_type: ReviewCommentType::General,
        file: None,
        line: None,
        context: None,
        comment: "Consider migrating the entire codebase to async SQLx.".into(),
        phase: Some("Definition of Done".into()),
        phase_id: Some("010-definition-of-done.md".into()),
        code_lines: None,
        posted: false,
        status: Some(ReviewCommentStatus::Rejected),
        reason: Some("Out of scope".into()),
        thread_id: None,
        merged_from_indices: None,
    };

    let raw = vec![
        ReviewComment {
            id: "raw-1-131".into(),
            status: None,
            ..c1.clone()
        },
        ReviewComment {
            id: "raw-2-131".into(),
            status: None,
            ..c2.clone()
        },
        ReviewComment {
            id: "raw-3-131".into(),
            status: None,
            ..rej1.clone()
        },
    ];

    PersistedPrReview {
        key: PrKey::from_metadata(meta),
        metadata: meta.clone(),
        commit_sha: "7c31d90a".into(),
        diff_files: sample_diff_files(),
        phase_progress: vec![
            PhaseProgress {
                id: "010-definition-of-done.md".into(),
                title: "Definition of Done".into(),
                group: "Ungrouped".into(),
                status: PhaseRunStatus::Completed,
                status_text: None,
                reason: None,
                comment_count: 1,
            },
            PhaseProgress {
                id: "020-security-audit.md".into(),
                title: "Security Audit".into(),
                group: "Security".into(),
                status: PhaseRunStatus::Completed,
                status_text: None,
                reason: None,
                comment_count: 1,
            },
            PhaseProgress {
                id: "030-performance.md".into(),
                title: "Performance & Concurrency".into(),
                group: "Performance".into(),
                status: PhaseRunStatus::Completed,
                status_text: None,
                reason: None,
                comment_count: 3,
            },
        ],
        raw_comments: raw,
        critiqued_comments: vec![c1, c2, c3, c4, rej1, rej2],
        dismissed_ids: HashSet::new(),
        usage: CopilotUsage {
            input_tokens: 24_810,
            output_tokens: 3_190,
            cache_read_tokens: 12_400,
            cost: 0.068,
            multiplier: Some(1.0),
            model: Some("claude-sonnet-4".into()),
            phases: Some(vec![
                PhaseUsage {
                    phase_title: "Security Audit".into(),
                    model: "claude-sonnet-4".into(),
                    input_tokens: 9_200,
                    output_tokens: 1_100,
                    cache_read_tokens: 4_200,
                    cost: 0.025,
                    multiplier: 1.0,
                },
                PhaseUsage {
                    phase_title: "Critic".into(),
                    model: "claude-sonnet-4".into(),
                    input_tokens: 15_610,
                    output_tokens: 2_090,
                    cache_read_tokens: 8_200,
                    cost: 0.043,
                    multiplier: 1.0,
                },
            ]),
        },
        usage_session_id: Some(131),
        critic_ran: true,
        reviewed_at,
        viewed_at: None,
        finished_at: None,
    }
}

fn build_second_reviewed_pr(
    meta: &PrMetadata,
    reviewed_at: chrono::DateTime<Utc>,
) -> PersistedPrReview {
    let c1 = ReviewComment {
        id: "critic-1-127".into(),
        comment_type: ReviewCommentType::Line,
        file: Some("src/jwt/validator.rs".into()),
        line: Some(54),
        context: Some(2),
        comment: "`aud` validation uses `.contains()` instead of exact match on normalized service URI, allowing prefix matches.".into(),
        phase: Some("Security Audit".into()),
        phase_id: Some("020-security-audit.md".into()),
        code_lines: Some(vec![
            CodeContextLine { line: 53, text: "pub fn check_audience(claims: &Claims, expected: &str) -> bool {".into(), is_target: false },
            CodeContextLine { line: 54, text: "    claims.aud.iter().any(|a| a.starts_with(expected))".into(), is_target: true },
            CodeContextLine { line: 55, text: "}".into(), is_target: false },
        ]),
        posted: true,
        status: Some(ReviewCommentStatus::Approved),
        reason: None,
        thread_id: None,
        merged_from_indices: None,
    };

    PersistedPrReview {
        key: PrKey::from_metadata(meta),
        metadata: meta.clone(),
        commit_sha: "f09b221e".into(),
        diff_files: vec![PrDiffFile {
            path: "src/jwt/validator.rs".into(),
            status: PrDiffStatus::Modified,
        }],
        phase_progress: vec![PhaseProgress {
            id: "020-security-audit.md".into(),
            title: "Security Audit".into(),
            group: "Security".into(),
            status: PhaseRunStatus::Completed,
            status_text: None,
            reason: None,
            comment_count: 1,
        }],
        raw_comments: vec![c1.clone()],
        critiqued_comments: vec![c1],
        dismissed_ids: HashSet::new(),
        usage: CopilotUsage {
            input_tokens: 8_400,
            output_tokens: 950,
            cache_read_tokens: 3_100,
            cost: 0.019,
            multiplier: Some(1.0),
            model: Some("claude-sonnet-4".into()),
            phases: None,
        },
        usage_session_id: Some(127),
        critic_ran: true,
        reviewed_at,
        viewed_at: Some(reviewed_at + ChronoDuration::minutes(15)),
        finished_at: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::PrReviewState;

    #[tokio::test]
    async fn lists_all_tabs_and_counts() {
        let backend = MockBackend::new();
        let counts = backend.tab_counts().await.unwrap();
        // PR #142 (Reviewing), #140 (Pending), #131 (unviewed Reviewed)
        assert_eq!(counts[&PrTab::Active], 3);
        assert_eq!(counts[&PrTab::Assigned], 3);
        // PR #131 is non-stale Reviewed, so it is hidden from Created (only #138 remains)
        assert_eq!(counts[&PrTab::Created], 1);
        assert_eq!(counts[&PrTab::All], 5);
        assert_eq!(counts[&PrTab::Reviewed], 2);

        let created = backend.list_prs(PrTab::Created).await.unwrap();
        let created_ids: Vec<&str> = created.iter().map(|i| i.metadata.id.as_str()).collect();
        assert_eq!(created_ids, vec!["138"]);

        let active = backend.list_prs(PrTab::Active).await.unwrap();
        let ids: Vec<&str> = active.iter().map(|i| i.metadata.id.as_str()).collect();
        assert_eq!(ids, vec!["142", "140", "131"]);

        // Marking PR #131 viewed removes it from Active
        let pr131_key = active[2].key.clone();
        backend.mark_review_viewed(&pr131_key).await.unwrap();
        let counts_after = backend.tab_counts().await.unwrap();
        assert_eq!(counts_after[&PrTab::Active], 2);
    }

    #[tokio::test]
    async fn cancel_first_time_review_reverts_to_ready_with_error() {
        let backend = MockBackend::new();
        let assigned = backend.list_prs(PrTab::Assigned).await.unwrap();
        let pr139 = assigned
            .into_iter()
            .find(|p| p.metadata.id == "139")
            .unwrap();
        assert_eq!(pr139.state, PrReviewState::Ready);

        backend
            .enqueue_review(
                pr139.metadata.clone(),
                ReviewJobConfig {
                    repo_path: PathBuf::from("/tmp/my-repo"),
                    enabled_phase_ids: vec!["010-definition-of-done.md".into()],
                    model_override: "auto".into(),
                    persona_name: "None".into(),
                    per_pr_parallelism: 1,
                    critic_enabled: false,
                    custom_instructions: String::new(),
                    is_auto: false,
                },
            )
            .await
            .unwrap();

        backend.cancel_review(&pr139.key).await.unwrap();
        let after = backend
            .list_prs(PrTab::Assigned)
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.key == pr139.key)
            .unwrap();
        assert_eq!(after.state, PrReviewState::Ready);
        assert!(after.last_error.is_some());
    }

    #[tokio::test]
    async fn rereview_failure_reverts_to_reviewed_and_preserves_prior_review() {
        let backend = MockBackend::new();
        let reviewed = backend.list_prs(PrTab::Reviewed).await.unwrap();
        let pr131 = reviewed
            .into_iter()
            .find(|p| p.metadata.id == "131")
            .unwrap();
        let original = backend.get_review_result(&pr131.key).await.unwrap().unwrap();

        backend
            .enqueue_review(
                pr131.metadata.clone(),
                ReviewJobConfig {
                    repo_path: PathBuf::from("/tmp/api-core"),
                    enabled_phase_ids: vec!["010-definition-of-done.md".into()],
                    model_override: "auto".into(),
                    persona_name: "None".into(),
                    per_pr_parallelism: 1,
                    critic_enabled: false,
                    custom_instructions: "trigger dirty repo failure".into(),
                    is_auto: false,
                },
            )
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(1200)).await;

        let after = backend
            .list_prs(PrTab::Reviewed)
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.key == pr131.key)
            .unwrap();
        assert_eq!(after.state, PrReviewState::Reviewed);
        assert!(after.last_error.as_ref().is_some_and(|e| e.is_dirty_repo));

        let preserved = backend.get_review_result(&pr131.key).await.unwrap().unwrap();
        assert_eq!(preserved.commit_sha, original.commit_sha);
        assert_eq!(
            preserved.critiqued_comments.len(),
            original.critiqued_comments.len()
        );
    }

    #[tokio::test]
    async fn post_and_dismiss_comment_update_persisted_review() {
        let backend = MockBackend::new();
        let pr131 = backend
            .list_prs(PrTab::Reviewed)
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.metadata.id == "131")
            .unwrap();

        let res = backend
            .post_comment(
                &pr131.key,
                "critic-1",
                Some(CommentPostEdit {
                    text: Some("Edited text".into()),
                    location: None,
                }),
            )
            .await
            .unwrap();
        let c1 = res
            .critiqued_comments
            .iter()
            .find(|c| c.id == "critic-1")
            .unwrap();
        assert!(c1.posted);
        assert_eq!(c1.comment, "Edited text");

        let res2 = backend
            .set_comment_dismissed(&pr131.key, "critic-2", true)
            .await
            .unwrap();
        assert!(res2.dismissed_ids.contains("critic-2"));
    }

    #[tokio::test]
    async fn mock_file_content_line_move_detach_and_restrictions() {
        let backend = MockBackend::new();
        let pr131 = backend
            .list_prs(PrTab::Reviewed)
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.metadata.id == "131")
            .unwrap();

        let file = backend
            .get_review_file_content(&pr131.key, "src/db/pool_manager.rs")
            .await
            .unwrap()
            .expect("mock file should exist");
        assert_eq!(file.source, ReviewFileSource::Mock);
        assert!(file.lines.len() >= 113);
        assert_eq!(
            file.lines[87],
            "    conn.exec(\"PRAGMA journal_mode = WAL;\")?;"
        );

        // Move critic-1 line within the same file
        let moved = backend
            .post_comment(
                &pr131.key,
                "critic-1",
                Some(CommentPostEdit {
                    text: None,
                    location: Some(CommentLocationOverride::MoveLine {
                        line: 86,
                        code_lines: None,
                    }),
                }),
            )
            .await
            .unwrap();
        let c1 = moved
            .critiqued_comments
            .iter()
            .find(|c| c.id == "critic-1")
            .unwrap();
        assert!(c1.posted);
        assert_eq!(c1.file.as_deref(), Some("src/db/pool_manager.rs"));
        assert_eq!(c1.line, Some(86));
        assert!(c1
            .code_lines
            .as_ref()
            .unwrap()
            .iter()
            .any(|cl| cl.line == 86 && cl.is_target));

        // Detach critic-2 to general
        let detached = backend
            .post_comment(
                &pr131.key,
                "critic-2",
                Some(CommentPostEdit {
                    text: None,
                    location: Some(CommentLocationOverride::DetachToGeneral),
                }),
            )
            .await
            .unwrap();
        let c2 = detached
            .critiqued_comments
            .iter()
            .find(|c| c.id == "critic-2")
            .unwrap();
        assert!(c2.posted);
        assert_eq!(c2.comment_type, ReviewCommentType::General);
        assert_eq!(c2.file, None);
        assert_eq!(c2.line, None);
        assert_eq!(c2.code_lines, None);

        // General comment (critic-3) cannot be attached to a line
        assert!(
            backend
                .post_comment(
                    &pr131.key,
                    "critic-3",
                    Some(CommentPostEdit {
                        text: None,
                        location: Some(CommentLocationOverride::MoveLine {
                            line: 10,
                            code_lines: None,
                        }),
                    }),
                )
                .await
                .is_err()
        );

        // Reply comment (critic-4) cannot move line or detach
        assert!(
            backend
                .post_comment(
                    &pr131.key,
                    "critic-4",
                    Some(CommentPostEdit {
                        text: None,
                        location: Some(CommentLocationOverride::MoveLine {
                            line: 32,
                            code_lines: None,
                        }),
                    }),
                )
                .await
                .is_err()
        );
        assert!(
            backend
                .post_comment(
                    &pr131.key,
                    "critic-4",
                    Some(CommentPostEdit {
                        text: None,
                        location: Some(CommentLocationOverride::DetachToGeneral),
                    }),
                )
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn resolve_pr_url_adds_pr() {
        let backend = MockBackend::new();
        let item = backend
            .resolve_pr_url("https://github.com/acme/widget/pull/999")
            .await
            .unwrap();
        assert_eq!(item.metadata.id, "999");
        assert_eq!(item.metadata.host_type, PrHostType::GitHub);
        assert_eq!(item.state, PrReviewState::Ready);
    }

    #[tokio::test]
    async fn enqueue_full_review_completes_and_persists_code_lines() {
        let backend = MockBackend::new();
        let pr139 = backend
            .list_prs(PrTab::Assigned)
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.metadata.id == "139")
            .unwrap();

        backend
            .enqueue_review(
                pr139.metadata.clone(),
                ReviewJobConfig {
                    repo_path: PathBuf::from("/tmp/my-repo"),
                    enabled_phase_ids: vec!["010-definition-of-done.md".into()],
                    model_override: "claude-sonnet-4".into(),
                    persona_name: "Mentor".into(),
                    per_pr_parallelism: 1,
                    critic_enabled: true,
                    custom_instructions: String::new(),
                    is_auto: false,
                },
            )
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(2200)).await;

        let after = backend
            .list_prs(PrTab::Reviewed)
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.key == pr139.key)
            .unwrap();
        assert_eq!(after.state, PrReviewState::Reviewed);

        // PR #139 is now a non-stale completed review, so it disappears from Assigned
        let counts_after = backend.tab_counts().await.unwrap();
        assert_eq!(counts_after[&PrTab::Assigned], 2);
        let assigned_after = backend.list_prs(PrTab::Assigned).await.unwrap();
        assert!(!assigned_after.iter().any(|p| p.key == pr139.key));

        let review = backend.get_review_result(&pr139.key).await.unwrap().unwrap();
        let line_comment = review
            .critiqued_comments
            .iter()
            .find(|c| c.comment_type == ReviewCommentType::Line)
            .unwrap();
        assert!(line_comment.code_lines.as_ref().is_some_and(|l| !l.is_empty()));
        assert!(line_comment.target_line_length().is_some());
    }

    #[tokio::test]
    async fn refresh_prs_marks_pr131_stale_and_rereview_clears_staleness() {
        let backend = MockBackend::new();
        let before = backend
            .list_prs(PrTab::Reviewed)
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.metadata.id == "131")
            .unwrap();
        assert!(!before.is_stale);
        assert_eq!(before.reviewed_commit_sha.as_deref(), Some("7c31d90a"));
        assert_eq!(backend.tab_counts().await.unwrap()[&PrTab::Created], 1);
        assert!(
            !backend
                .list_prs(PrTab::Created)
                .await
                .unwrap()
                .iter()
                .any(|p| p.metadata.id == "131")
        );

        backend.refresh_prs().await.unwrap();

        let stale = backend
            .list_prs(PrTab::Reviewed)
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.metadata.id == "131")
            .unwrap();
        assert!(stale.is_stale);
        assert_eq!(stale.metadata.head_commit_sha.as_deref(), Some("b4e92f1c"));
        assert_eq!(backend.tab_counts().await.unwrap()[&PrTab::Created], 2);
        assert!(
            backend
                .list_prs(PrTab::Created)
                .await
                .unwrap()
                .iter()
                .any(|p| p.metadata.id == "131")
        );

        backend
            .enqueue_review(
                stale.metadata.clone(),
                ReviewJobConfig {
                    repo_path: PathBuf::from("/tmp/api-core"),
                    enabled_phase_ids: vec!["010-definition-of-done.md".into()],
                    model_override: "auto".into(),
                    persona_name: "None".into(),
                    per_pr_parallelism: 1,
                    critic_enabled: false,
                    custom_instructions: String::new(),
                    is_auto: false,
                },
            )
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(1600)).await;

        let after_rereview = backend
            .list_prs(PrTab::Reviewed)
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.metadata.id == "131")
            .unwrap();
        assert!(!after_rereview.is_stale);
        assert_eq!(
            after_rereview.reviewed_commit_sha.as_deref(),
            Some("b4e92f1c")
        );
        assert_eq!(backend.tab_counts().await.unwrap()[&PrTab::Created], 1);
        assert!(
            !backend
                .list_prs(PrTab::Created)
                .await
                .unwrap()
                .iter()
                .any(|p| p.metadata.id == "131")
        );
    }

    #[tokio::test]
    async fn hide_and_unhide_prs_globally_and_reject_in_progress() {
        let backend = MockBackend::new();

        // Reviewing (#142) and Pending (#140) cannot be hidden
        let pr142_key = PrKey::new(PrHostType::Azure, "my-repo", "142");
        let pr140_key = PrKey::new(PrHostType::Azure, "my-repo", "140");
        assert!(backend.set_pr_hidden(&pr142_key, true).await.is_err());
        assert!(backend.set_pr_hidden(&pr140_key, true).await.is_err());

        // Ready (#139) and unviewed Reviewed (#131) can be hidden globally
        let pr139_key = PrKey::new(PrHostType::Azure, "my-repo", "139");
        let pr131_key = PrKey::new(PrHostType::Azure, "api-core", "131");

        backend.set_pr_hidden(&pr139_key, true).await.unwrap();
        backend.set_pr_hidden(&pr131_key, true).await.unwrap();

        let counts = backend.tab_counts().await.unwrap();
        // Active: #142 and #140 remain (#131 is hidden)
        assert_eq!(counts[&PrTab::Active], 2);
        // Assigned: #142, #140, #138 remain (#139 is hidden)
        assert_eq!(counts[&PrTab::Assigned], 2);
        // Reviewed: #127 remains (#131 is hidden)
        assert_eq!(counts[&PrTab::Reviewed], 1);
        // All: #142, #140, #138 remain (#139 and #131 are hidden)
        assert_eq!(counts[&PrTab::All], 3);

        // list_prs still returns hidden items with is_hidden = true
        let all_items = backend.list_prs(PrTab::All).await.unwrap();
        assert!(all_items.iter().find(|i| i.key == pr139_key).unwrap().is_hidden);
        assert!(all_items.iter().find(|i| i.key == pr131_key).unwrap().is_hidden);

        // Enqueueing a review on hidden PR #139 unhides it automatically
        let pr139_meta = all_items
            .iter()
            .find(|i| i.key == pr139_key)
            .unwrap()
            .metadata
            .clone();
        backend
            .enqueue_review(
                pr139_meta,
                ReviewJobConfig {
                    repo_path: PathBuf::from("/tmp/my-repo"),
                    enabled_phase_ids: vec!["010-definition-of-done.md".into()],
                    model_override: "auto".into(),
                    persona_name: "None".into(),
                    per_pr_parallelism: 1,
                    critic_enabled: false,
                    custom_instructions: String::new(),
                    is_auto: false,
                },
            )
            .await
            .unwrap();
        let all_after_enqueue = backend.list_prs(PrTab::All).await.unwrap();
        assert!(!all_after_enqueue.iter().find(|i| i.key == pr139_key).unwrap().is_hidden);

        // Manual unhide of PR #131 restores it to Active (#142, #140, #139, #131) & Reviewed counts
        backend.set_pr_hidden(&pr131_key, false).await.unwrap();
        let counts_restored = backend.tab_counts().await.unwrap();
        assert_eq!(counts_restored[&PrTab::Active], 4);
        assert_eq!(counts_restored[&PrTab::Reviewed], 2);
    }

    #[tokio::test]
    async fn finished_review_hidden_from_reviewed_but_shown_in_all_and_overridden_by_stale() {
        let backend = MockBackend::new();
        let pr131_key = PrKey::new(PrHostType::Azure, "api-core", "131");

        // Mark PR #131 finished -> removed from Reviewed & Active, still in All as is_finished
        let finished = backend
            .set_review_finished(&pr131_key, true)
            .await
            .unwrap()
            .unwrap();
        assert!(finished.finished_at.is_some());
        assert!(finished.viewed_at.is_some());

        let counts = backend.tab_counts().await.unwrap();
        assert_eq!(counts[&PrTab::Reviewed], 1);
        assert_eq!(counts[&PrTab::Active], 2);
        assert_eq!(counts[&PrTab::All], 5);

        let reviewed_ids: Vec<String> = backend
            .list_prs(PrTab::Reviewed)
            .await
            .unwrap()
            .into_iter()
            .map(|i| i.metadata.id)
            .collect();
        assert_eq!(reviewed_ids, vec!["127"]);

        let all_131 = backend
            .list_prs(PrTab::All)
            .await
            .unwrap()
            .into_iter()
            .find(|i| i.key == pr131_key)
            .unwrap();
        assert!(all_131.is_finished);
        assert!(!all_131.is_stale);

        // Refreshing pushes a new commit SHA to PR #131 -> staleness takes precedence over finished
        backend.refresh_prs().await.unwrap();
        let stale_counts = backend.tab_counts().await.unwrap();
        assert_eq!(stale_counts[&PrTab::Reviewed], 2);
        assert_eq!(stale_counts[&PrTab::Created], 2);

        let all_131_stale = backend
            .list_prs(PrTab::All)
            .await
            .unwrap()
            .into_iter()
            .find(|i| i.key == pr131_key)
            .unwrap();
        assert!(all_131_stale.is_stale);
        assert!(!all_131_stale.is_finished);

        // Re-reviewing PR #131 resets finished_at to None
        backend
            .enqueue_review(
                all_131_stale.metadata,
                ReviewJobConfig {
                    repo_path: PathBuf::from("/tmp/api-core"),
                    enabled_phase_ids: vec!["010-definition-of-done.md".into()],
                    model_override: "auto".into(),
                    persona_name: "None".into(),
                    per_pr_parallelism: 1,
                    critic_enabled: false,
                    custom_instructions: String::new(),
                    is_auto: false,
                },
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(1600)).await;

        let after_rereview = backend.get_review_result(&pr131_key).await.unwrap().unwrap();
        assert_eq!(after_rereview.finished_at, None);
    }

    #[tokio::test]
    async fn inspect_and_clone_repo_handle_found_needs_clone_and_conflict() {
        let backend = MockBackend::new();

        // Remembered repo -> Found
        let pr139 = backend
            .list_prs(PrTab::Assigned)
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.metadata.id == "139")
            .unwrap();
        assert_eq!(
            backend.inspect_repo_location(&pr139.metadata).await.unwrap(),
            RepoLocationStatus::Found(PathBuf::from("/Users/dev/repos/my-repo"))
        );

        // Unmapped PR #138 (payments-svc) -> NeedsClone, then clone_repo remembers it
        let pr138 = backend
            .list_prs(PrTab::Created)
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.metadata.id == "138")
            .unwrap();
        match backend.inspect_repo_location(&pr138.metadata).await.unwrap() {
            RepoLocationStatus::NeedsClone(plan) => {
                assert_eq!(plan.target_dir, PathBuf::from("/Users/dev/repos/payments-svc"));
            }
            other => panic!("expected NeedsClone for payments-svc, got {other:?}"),
        }

        let cloned = backend
            .clone_repo(&pr138.metadata, GitCloneProtocol::Https)
            .await
            .unwrap();
        assert_eq!(cloned, PathBuf::from("/Users/dev/repos/payments-svc"));
        assert_eq!(
            backend.inspect_repo_location(&pr138.metadata).await.unwrap(),
            RepoLocationStatus::Found(PathBuf::from("/Users/dev/repos/payments-svc"))
        );

        // Conflicting PR #127 (auth-gateway) -> NameConflict and clone_repo refuses
        let pr127 = backend
            .list_prs(PrTab::Reviewed)
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.metadata.id == "127")
            .unwrap();
        assert!(matches!(
            backend.inspect_repo_location(&pr127.metadata).await.unwrap(),
            RepoLocationStatus::NameConflict(_)
        ));
        assert!(
            backend
                .clone_repo(&pr127.metadata, GitCloneProtocol::Https)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn mission_control_end_to_end_workflow_with_unreviewed_pr_and_ai_preserve() {
        use crate::domain::FileReviewStatus;
        use gpui_kit::component::diff::DiffFile;

        let backend = MockBackend::new();
        let pr139 = backend
            .list_prs(PrTab::Assigned)
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.metadata.id == "139")
            .unwrap();
        let key = pr139.key.clone();
        assert_eq!(pr139.state, PrReviewState::Ready);

        // Overview + file diff parseable by gpui-kit DiffFile
        let ov = backend.get_pr_overview(&key).await.unwrap();
        assert!(!ov.files.is_empty());
        let first_file = ov.files[0].clone();
        let diff = backend
            .get_pr_file_diff(
                &key,
                &first_file,
                ov.base_commit_sha.as_deref(),
                ov.head_commit_sha.as_deref(),
            )
            .await
            .unwrap();
        let parsed = DiffFile::parse(&diff.unified_patch).unwrap();
        assert_eq!(parsed.len(), 1);

        // Save manual draft, post manual comment, reply to thread
        let now = Utc::now();
        let draft = ManualDraftComment {
            id: "mc-test-draft".into(),
            comment_type: ReviewCommentType::Line,
            file: Some(first_file.path.clone()),
            side: DiffLineSide::Modified,
            start_line: Some(10),
            end_line: Some(12),
            body: "Human draft note".into(),
            posted: false,
            kind: ManualCommentKind::PrComment,
            target_phase_id: None,
            created_at: now,
            updated_at: now,
        };
        let ws = backend.save_manual_draft(&key, draft.clone()).await.unwrap();
        assert_eq!(ws.total_pending_manual_draft_count(), 1);

        let ws = backend
            .post_manual_comment(&key, draft, Some(20))
            .await
            .unwrap();
        assert_eq!(ws.total_pending_manual_draft_count(), 0);
        let ov_after = backend.get_pr_overview(&key).await.unwrap();
        let thread_id = ov_after.threads[0].id;
        let updated_threads = backend
            .reply_to_remote_thread(&key, thread_id, ReviewCommentType::Line, "Human reply".into())
            .await
            .unwrap();
        assert!(
            updated_threads
                .iter()
                .find(|t| t.id == thread_id)
                .unwrap()
                .comments
                .iter()
                .any(|c| c.content == "Human reply")
        );

        // Toggle flag & mark file finished
        let ws = backend
            .toggle_pr_flag(
                &key,
                first_file.path.clone(),
                Some(DiffLineSide::Modified),
                Some(5),
                ov.head_commit_sha.clone(),
                None,
            )
            .await
            .unwrap();
        assert!(ws.has_line_flag(&first_file.path, DiffLineSide::Modified, 5));

        let ws = backend
            .set_file_finished(
                &key,
                first_file.path.clone(),
                first_file.fingerprint.clone(),
                ov.head_commit_sha.clone(),
                true,
            )
            .await
            .unwrap();
        assert_eq!(
            ws.file_status(&first_file.path, first_file.fingerprint.as_deref()),
            FileReviewStatus::Finished
        );
        assert_eq!(
            ws.file_status(&first_file.path, Some("fp-changed-later")),
            FileReviewStatus::Stale
        );

        // Trigger AI review and verify PR drafts/file_reviews survive while flags auto-clear
        backend
            .enqueue_review(
                pr139.metadata.clone(),
                ReviewJobConfig {
                    repo_path: PathBuf::from("/tmp/my-repo"),
                    enabled_phase_ids: vec!["010-definition-of-done.md".into()],
                    model_override: "auto".into(),
                    persona_name: "None".into(),
                    per_pr_parallelism: 1,
                    critic_enabled: false,
                    custom_instructions: String::new(),
                    is_auto: false,
                },
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(1600)).await;
        let ws_after_ai = backend.get_pr_workspace(&key).await.unwrap();
        assert_eq!(ws_after_ai.drafts.len(), 1);
        assert_eq!(ws_after_ai.flags.len(), 0);
        assert_eq!(ws_after_ai.file_reviews.len(), 1);

        // Submit PR vote on an unreviewed PR (#138) -> marks finished and hides from Created
        let pr138 = backend
            .list_prs(PrTab::Created)
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.metadata.id == "138")
            .unwrap();
        backend
            .submit_pr_vote(&pr138.key, PrVoteAction::Approve, None)
            .await
            .unwrap();
        assert!(
            backend
                .list_prs(PrTab::Created)
                .await
                .unwrap()
                .iter()
                .all(|i| i.key != pr138.key)
        );
        let all_138 = backend
            .list_prs(PrTab::All)
            .await
            .unwrap()
            .into_iter()
            .find(|i| i.key == pr138.key)
            .unwrap();
        assert!(all_138.is_finished);
    }

    #[tokio::test]
    async fn mock_comments_and_workspace_items_anchor_within_mock_diff_bounds() {
        let backend = MockBackend::new();
        let keys = [
            PrKey::new(PrHostType::Azure, "api-core", "131"),
            PrKey::new(PrHostType::GitHub, "auth-gateway", "127"),
        ];

        for key in keys {
            let ov = backend.get_pr_overview(&key).await.unwrap();
            let ws = backend.get_pr_workspace(&key).await.unwrap();
            let rev = backend.get_review_result(&key).await.unwrap().unwrap();

            let mut diffs = HashMap::new();
            for file in &ov.files {
                let d = backend
                    .get_pr_file_diff(
                        &key,
                        file,
                        ov.base_commit_sha.as_deref(),
                        ov.head_commit_sha.as_deref(),
                    )
                    .await
                    .unwrap();
                diffs.insert(file.path.clone(), d);
            }

            // AI comments (critiqued + raw)
            for c in rev
                .critiqued_comments
                .iter()
                .chain(rev.raw_comments.iter())
            {
                if let Some(ref fp) = c.file {
                    let diff = diffs
                        .get(fp)
                        .unwrap_or_else(|| panic!("{key:?}: AI comment {} references missing file {fp}", c.id));
                    if let Some(line) = c.line {
                        assert!(
                            line <= diff.modified_lines.len(),
                            "{key:?}: AI comment {} line {line} exceeds {} ({} lines)",
                            c.id,
                            fp,
                            diff.modified_lines.len()
                        );
                    }
                }
            }

            // Manual drafts
            for d in &ws.drafts {
                if let Some(ref fp) = d.file {
                    let diff = diffs
                        .get(fp)
                        .unwrap_or_else(|| panic!("{key:?}: draft {} references missing file {fp}", d.id));
                    if let Some(line) = d.end_line.or(d.start_line) {
                        let max_len = match d.side {
                            DiffLineSide::Original => diff.original_lines.len(),
                            DiffLineSide::Modified => diff.modified_lines.len(),
                        };
                        assert!(
                            line <= max_len,
                            "{key:?}: draft {} line {line} exceeds {fp} ({max_len} lines)",
                            d.id
                        );
                    }
                }
            }

            // Flags
            for f in &ws.flags {
                let diff = diffs
                    .get(&f.file_path)
                    .unwrap_or_else(|| panic!("{key:?}: flag {} references missing file {}", f.id, f.file_path));
                if let (Some(side), Some(line)) = (f.side, f.line) {
                    let max_len = match side {
                        DiffLineSide::Original => diff.original_lines.len(),
                        DiffLineSide::Modified => diff.modified_lines.len(),
                    };
                    assert!(
                        line <= max_len,
                        "{key:?}: flag {} line {line} exceeds {} ({max_len} lines)",
                        f.id,
                        f.file_path
                    );
                }
            }

                    // Remote threads
            for t in &ov.threads {
                if let Some(ref fp) = t.file {
                    let diff = diffs
                        .get(fp)
                        .unwrap_or_else(|| panic!("{key:?}: thread {} references missing file {fp}", t.id));
                    if let Some(ref lr) = t.line_range
                        && let Some(line) = lr.end_line.or(lr.start_line)
                    {
                        let max_len = match lr.side {
                            DiffLineSide::Original => diff.original_lines.len(),
                            DiffLineSide::Modified => diff.modified_lines.len(),
                        };
                        assert!(
                            line <= max_len,
                            "{key:?}: thread {} line {line} exceeds {fp} ({max_len} lines)",
                            t.id
                        );
                    }
                }
            }

            // AI reply comments match an existing remote thread on the same file
            for c in rev
                .critiqued_comments
                .iter()
                .chain(rev.raw_comments.iter())
            {
                if let Some(tid) = c.thread_id {
                    let thread = ov
                        .threads
                        .iter()
                        .find(|t| t.id == tid)
                        .unwrap_or_else(|| panic!("{key:?}: AI reply {} references missing thread #{tid}", c.id));
                    assert_eq!(
                        thread.file, c.file,
                        "{key:?}: AI reply {} file mismatch with thread #{tid}",
                        c.id
                    );
                }
            }
        }

        // Posting critic-4 appends the reply to thread #42 and reactivates it
        let pr131_key = PrKey::new(PrHostType::Azure, "api-core", "131");
        let before_ov = backend.get_pr_overview(&pr131_key).await.unwrap();
        let before_t42 = before_ov.threads.iter().find(|t| t.id == 42).unwrap();
        assert!(before_t42.is_resolved);
        let before_len = before_t42.comments.len();

        backend
            .post_comment(&pr131_key, "critic-4", None)
            .await
            .unwrap();

        let after_ov = backend.get_pr_overview(&pr131_key).await.unwrap();
        let after_t42 = after_ov.threads.iter().find(|t| t.id == 42).unwrap();
        assert!(!after_t42.is_resolved);
        assert_eq!(after_t42.status, "active");
        assert_eq!(after_t42.comments.len(), before_len + 1);
        assert_eq!(after_t42.comments.last().unwrap().author, "You");
    }

    #[tokio::test]
    async fn agent_context_post_rejected_phase_update_and_auto_clear_behavior() {
        let backend = MockBackend::new();
        let key = PrKey::new(PrHostType::Azure, "api-core", "131");
        let ov = backend.get_pr_overview(&key).await.unwrap();
        let now = Utc::now();

        // 1. AgentContext cannot be posted to the PR
        let ctx_note = ManualDraftComment {
            id: "ctx-no-post".into(),
            comment_type: ReviewCommentType::General,
            file: None,
            side: DiffLineSide::Modified,
            start_line: None,
            end_line: None,
            body: "Local only note".into(),
            posted: false,
            kind: ManualCommentKind::AgentContext,
            target_phase_id: Some("020-security-audit.md".into()),
            created_at: now,
            updated_at: now,
        };
        backend.save_manual_draft(&key, ctx_note.clone()).await.unwrap();
        assert!(
            backend
                .post_manual_comment(&key, ctx_note, None)
                .await
                .is_err()
        );

        // 2. set_pr_flag_phase updates target phase without removing the flag
        let ws_before = backend.get_pr_workspace(&key).await.unwrap();
        let flag_id = ws_before.flags[0].id.clone();
        assert_eq!(
            ws_before.flags[0].target_phase_id.as_deref(),
            Some("020-security-audit.md")
        );
        let ws_updated = backend
            .set_pr_flag_phase(&key, &flag_id, None)
            .await
            .unwrap();
        assert_eq!(ws_updated.flags[0].id, flag_id);
        assert_eq!(ws_updated.flags[0].target_phase_id, None);

        // 3. Simulated failure preserves flags and agent context comments
        let mut rx = backend.subscribe();
        backend
            .enqueue_review(
                ov.metadata.clone(),
                ReviewJobConfig {
                    repo_path: PathBuf::from("/tmp/repo"),
                    enabled_phase_ids: vec!["010-definition-of-done.md".into()],
                    model_override: "auto".into(),
                    persona_name: "None".into(),
                    per_pr_parallelism: 1,
                    critic_enabled: false,
                    custom_instructions: "fail".into(),
                    is_auto: false,
                },
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(BackendEvent::ReviewError { pr_key, .. }) = rx.recv().await
                    && pr_key == key
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        let ws_after_fail = backend.get_pr_workspace(&key).await.unwrap();
        assert!(!ws_after_fail.flags.is_empty());
        assert!(ws_after_fail.total_agent_context_count() > 0);
        assert!(ws_after_fail.total_pending_manual_draft_count() > 0);

        // 4. Successful review auto-clears snapshotted flags/context while keeping PR drafts & mid-review additions
        backend
            .enqueue_review(
                ov.metadata.clone(),
                ReviewJobConfig {
                    repo_path: PathBuf::from("/tmp/repo"),
                    enabled_phase_ids: vec!["010-definition-of-done.md".into()],
                    model_override: "auto".into(),
                    persona_name: "None".into(),
                    per_pr_parallelism: 1,
                    critic_enabled: false,
                    custom_instructions: String::new(),
                    is_auto: false,
                },
            )
            .await
            .unwrap();
        // Add a mid-review agent context note while the mock job is sleeping/running
        let mid_ctx = ManualDraftComment {
            id: "ctx-mid-review".into(),
            comment_type: ReviewCommentType::General,
            file: None,
            side: DiffLineSide::Modified,
            start_line: None,
            end_line: None,
            body: "Mid-review note".into(),
            posted: false,
            kind: ManualCommentKind::AgentContext,
            target_phase_id: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        backend.save_manual_draft(&key, mid_ctx).await.unwrap();

        // Wait until the pipeline transitions to Reviewing (after snapshot) -> actually wait for completion.
        // Wait: because enqueue_review sleeps 350ms before calling run_mock_pipeline, let's test the
        // completed clear on a second run where we add mid-review right after ReviewProgressUpdated!
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(BackendEvent::ReviewCompleted(k)) = rx.recv().await
                    && k == key
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        let ws_after_ok = backend.get_pr_workspace(&key).await.unwrap();
        assert!(ws_after_ok.flags.is_empty());
        assert_eq!(ws_after_ok.total_agent_context_count(), 0);
        // Regular PR draft MUST survive
        assert!(ws_after_ok.drafts.iter().any(|d| d.id == "mock-draft-1"));

        // Second run: verify mid-review addition made AFTER snapshot survives completion
        backend
            .toggle_pr_flag(
                &key,
                "src/auth/token_refresh.rs".into(),
                Some(DiffLineSide::Modified),
                Some(40),
                ov.head_commit_sha.clone(),
                None,
            )
            .await
            .unwrap();
        backend
            .enqueue_review(
                ov.metadata.clone(),
                ReviewJobConfig {
                    repo_path: PathBuf::from("/tmp/repo"),
                    enabled_phase_ids: vec!["010-definition-of-done.md".into()],
                    model_override: "auto".into(),
                    persona_name: "None".into(),
                    per_pr_parallelism: 1,
                    critic_enabled: false,
                    custom_instructions: String::new(),
                    is_auto: false,
                },
            )
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            let mut added_mid = false;
            loop {
                match rx.recv().await {
                    Ok(BackendEvent::ReviewProgressUpdated(snap)) if snap.pr_key == key && !added_mid => {
                        added_mid = true;
                        backend
                            .save_manual_draft(
                                &key,
                                ManualDraftComment {
                                    id: "ctx-after-snapshot".into(),
                                    comment_type: ReviewCommentType::General,
                                    file: None,
                                    side: DiffLineSide::Modified,
                                    start_line: None,
                                    end_line: None,
                                    body: "Should survive".into(),
                                    posted: false,
                                    kind: ManualCommentKind::AgentContext,
                                    target_phase_id: None,
                                    created_at: Utc::now(),
                                    updated_at: Utc::now(),
                                },
                            )
                            .await
                            .unwrap();
                    }
                    Ok(BackendEvent::ReviewCompleted(k)) if k == key => break,
                    _ => {}
                }
            }
        })
        .await
        .unwrap();

        let ws_final = backend.get_pr_workspace(&key).await.unwrap();
        assert!(ws_final.flags.is_empty());
        assert_eq!(ws_final.total_agent_context_count(), 1);
        assert_eq!(
            ws_final
                .drafts
                .iter()
                .find(|d| d.is_agent_context())
                .map(|d| d.id.as_str()),
            Some("ctx-after-snapshot")
        );
    }
}
