use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use tokio::sync::{RwLock, Semaphore, broadcast, watch};

use crate::backend::{BackendEvent, ConnectorKind, ReviewBackend, WorkerPoolStatus};
use crate::domain::{
    AppSettings, CommentAttribution, CommentLocationOverride, CommentPostEdit, CopilotAuthStatus,
    CopilotModelInfo, DiffLineSide, ExistingPrCommentThread, GitCloneProtocol, GitHubLoginState,
    ManualDraftComment, PersistedPrReview, PhaseProgress, PhaseRunStatus, PostPrCommentRequest,
    PrChangedFile, PrDiffStatus, PrFileDiffContent, PrKey, PrListItem, PrMetadata, PrOverviewData,
    PrReviewState, PrSearchType, PrTab, PrVoteAction, PrWorkspaceState, RepoLocationStatus,
    ReviewComment, ReviewCommentStatus, ReviewCommentType, ReviewFileContent, ReviewFileSource,
    ReviewJobConfig, ReviewPhase, ReviewProgressSnapshot, SecretUpdates, TicketData,
    UsageTelemetrySummary, WorktreeCheckResult, WorktreeCleanResult,
    build_code_context_from_lines, can_hide_pr, default_parallelism, is_phase_model_missing,
    is_review_stale, is_visible_in_tab, lookup_remembered_author_persona, max_parallelism_limit,
    parse_any_pr_url, pr_author_key, resolve_effective_parallelism, system_cpu_count,
    utf16_line_len,
};
use crate::engine::pipeline::{PipelineExecutor, pr_lookup_identifier};
use crate::engine::scheduler::{ReviewJobExecutor, ReviewQueueScheduler, SchedulerOverlay};
use crate::infrastructure::copilot::CopilotService;
use crate::infrastructure::database::{Database, PrReviewSummary, PrWorkspaceSummary};
use crate::infrastructure::diff::{
    build_full_context_unified_diff, is_likely_binary, split_file_lines, wrap_patch_as_git_diff,
};
use crate::infrastructure::git::{
    GitService, extract_file_context, extract_file_line_length, normalize_safe_rel_path,
    resolve_repo_path,
};
use crate::infrastructure::github_oauth::{DevicePollResult, GitHubAuthService};
use crate::infrastructure::notifications::NotificationService;
use crate::infrastructure::phase_loader::{
    default_pr_reviewer_dir, ensure_pr_reviewer_dirs, load_phases_from_dir, open_directory_in_os,
};
use crate::infrastructure::providers::azure_devops::AzureDevOpsClient;
use crate::infrastructure::providers::confluence::ConfluenceClient;
use crate::infrastructure::providers::github::GitHubClient;
use crate::infrastructure::providers::{
    CodeReviewProvider, create_code_review_provider, create_code_review_provider_for_host,
    create_issue_tracker_provider,
};
use crate::infrastructure::runtime::runtime;
use crate::infrastructure::settings::SettingsStore;
use crate::infrastructure::sleep_guard::SleepGuardManager;
use crate::infrastructure::updater::{
    CheckResult, DownloadProgress, UpdateReleaseInfo, UpdateSnapshot, UpdateStatus, UpdaterMode,
    UpdaterService,
};

#[derive(Debug, Default)]
struct RemotePrCache {
    assigned: Vec<PrMetadata>,
    created: Vec<PrMetadata>,
    all: Vec<PrMetadata>,
    url_resolved: Vec<PrMetadata>,
    list_fetched_at: Option<DateTime<Utc>>,
    url_fetched_at: HashMap<PrKey, DateTime<Utc>>,
}

#[derive(Debug, Default)]
struct AssignedPrTracker {
    initialized: bool,
    seen: HashSet<PrKey>,
}

pub struct LiveBackend {
    settings_store: Arc<SettingsStore>,
    db: Arc<Database>,
    phases_dir: PathBuf,
    cached_settings: Arc<RwLock<AppSettings>>,
    github_auth: Arc<GitHubAuthService>,
    git: Arc<GitService>,
    copilot: Arc<CopilotService>,
    scheduler: Arc<ReviewQueueScheduler>,
    notifications: NotificationService,
    assigned_tracker: Arc<tokio::sync::Mutex<AssignedPrTracker>>,
    remote_prs: Arc<RwLock<RemotePrCache>>,
    oauth_cancel_tx: Arc<tokio::sync::Mutex<Option<watch::Sender<bool>>>>,
    auto_poll_tx: watch::Sender<Option<u64>>,
    events_tx: broadcast::Sender<BackendEvent>,
    updater: Arc<UpdaterService>,
    update_state: Arc<RwLock<UpdateSnapshot>>,
    update_check_lock: Arc<tokio::sync::Mutex<()>>,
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
        Self::with_components_and_options(
            settings_store,
            db,
            phases_dir,
            SleepGuardManager::new(),
            NotificationService::enabled(),
            None,
        )
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn with_components(
        settings_store: Arc<SettingsStore>,
        db: Arc<Database>,
        phases_dir: PathBuf,
    ) -> anyhow::Result<Self> {
        Self::with_components_and_options(
            settings_store,
            db,
            phases_dir,
            SleepGuardManager::noop(),
            NotificationService::disabled(),
            None,
        )
    }

    #[cfg(test)]
    pub(crate) fn with_executor(
        settings_store: Arc<SettingsStore>,
        db: Arc<Database>,
        phases_dir: PathBuf,
        executor: Arc<dyn ReviewJobExecutor>,
    ) -> anyhow::Result<Self> {
        Self::with_components_and_options(
            settings_store,
            db,
            phases_dir,
            SleepGuardManager::noop(),
            NotificationService::disabled(),
            Some(executor),
        )
    }

    fn with_components_and_options(
        settings_store: Arc<SettingsStore>,
        db: Arc<Database>,
        phases_dir: PathBuf,
        sleep_guard: SleepGuardManager,
        notifications: NotificationService,
        custom_executor: Option<Arc<dyn ReviewJobExecutor>>,
    ) -> anyhow::Result<Self> {
        let initial_settings = settings_store.load()?;
        let initial_poll = initial_settings.auto_poll_interval_secs;
        let initial_g = Self::clamped_global_parallelism(&initial_settings);
        let github_auth = Arc::new(GitHubAuthService::new(settings_store.clone())?);
        let git = Arc::new(GitService::new());
        let copilot = Arc::new(CopilotService::new(
            settings_store.clone(),
            github_auth.clone(),
        ));
        let (events_tx, _) = broadcast::channel(256);
        let (auto_poll_tx, _) = watch::channel(initial_poll);
        let rt_handle =
            tokio::runtime::Handle::try_current().unwrap_or_else(|_| runtime().handle().clone());
        let executor: Arc<dyn ReviewJobExecutor> = custom_executor.unwrap_or_else(|| {
            Arc::new(PipelineExecutor::new(
                db.clone(),
                phases_dir.clone(),
                git.clone(),
                copilot.clone(),
            ))
        });
        let scheduler = Arc::new(ReviewQueueScheduler::new(
            initial_g,
            sleep_guard,
            notifications.clone(),
            executor,
            events_tx.clone(),
            rt_handle,
        ));
        let updater = Arc::new(UpdaterService::new());
        let initial_update_status = match updater.mode() {
            UpdaterMode::Disabled { reason } => UpdateStatus::Disabled {
                reason: reason.clone(),
            },
            _ => UpdateStatus::Idle,
        };
        let update_state = Arc::new(RwLock::new(UpdateSnapshot {
            status: initial_update_status,
            last_check: None,
            can_auto_install: updater.can_auto_install(),
        }));
        Ok(Self {
            settings_store,
            db,
            phases_dir,
            cached_settings: Arc::new(RwLock::new(initial_settings)),
            github_auth,
            git,
            copilot,
            scheduler,
            notifications,
            assigned_tracker: Arc::new(tokio::sync::Mutex::new(AssignedPrTracker::default())),
            remote_prs: Arc::new(RwLock::new(RemotePrCache::default())),
            oauth_cancel_tx: Arc::new(tokio::sync::Mutex::new(None)),
            auto_poll_tx,
            events_tx,
            updater,
            update_state,
            update_check_lock: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    /// Starts initial remote PR discovery and the configurable background auto-poll timer.
    pub fn start_background_tasks(self: &Arc<Self>) {
        let initial_self = Arc::clone(self);
        runtime().spawn(async move {
            let settings = initial_self.cached_settings.read().await.clone();
            if create_code_review_provider(&settings)
                .ok()
                .flatten()
                .is_some()
                && let Err(err) = initial_self.refresh_prs().await
            {
                eprintln!("Initial PR refresh failed: {err}");
            }
        });

        let poll_self = Arc::clone(self);
        let mut poll_rx = self.auto_poll_tx.subscribe();
        runtime().spawn(async move {
            loop {
                let interval_opt = *poll_rx.borrow_and_update();
                match interval_opt {
                    None => {
                        if poll_rx.changed().await.is_err() {
                            break;
                        }
                    }
                    Some(secs) => {
                        let sleep_dur = Duration::from_secs(secs.max(30));
                        tokio::select! {
                            _ = tokio::time::sleep(sleep_dur) => {
                                let settings = poll_self.cached_settings.read().await.clone();
                                if create_code_review_provider(&settings).ok().flatten().is_some()
                                    && let Err(err) = poll_self.refresh_prs().await
                                {
                                    eprintln!("Background PR auto-poll failed: {err}");
                                }
                            }
                            changed = poll_rx.changed() => {
                                if changed.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        });

        let update_self = Arc::clone(self);
        runtime().spawn(async move {
            if update_self.updater.is_disabled() {
                let settings = update_self.cached_settings.read().await.clone();
                update_self
                    .updater
                    .log_dev_disabled_startup(&settings.updates);
                return;
            }

            let updater_for_cleanup = update_self.updater.clone();
            let _ = tokio::task::spawn_blocking(move || updater_for_cleanup.cleanup_stale_installers())
                .await;

            tokio::time::sleep(Duration::from_secs(8)).await;
            loop {
                let auto_check = update_self.cached_settings.read().await.updates.auto_check;
                if auto_check && let Err(err) = update_self.check_for_updates(false).await {
                    eprintln!("[updater] Background update check failed: {err}");
                }
                tokio::time::sleep(Duration::from_secs(4 * 60 * 60)).await;
            }
        });
    }

    fn emit(&self, event: BackendEvent) {
        let _ = self.events_tx.send(event);
    }

    fn clamped_global_parallelism(settings: &AppSettings) -> usize {
        let cpu = system_cpu_count();
        let max_g = max_parallelism_limit(cpu).max(1);
        settings
            .global_parallelism
            .unwrap_or_else(|| default_parallelism(cpu))
            .clamp(1, max_g)
    }

    async fn resolve_cached_pr_metadata(&self, pr_key: &PrKey) -> Option<PrMetadata> {
        {
            let cache = self.remote_prs.read().await;
            if let Some(pr) = cache
                .assigned
                .iter()
                .chain(cache.created.iter())
                .chain(cache.all.iter())
                .chain(cache.url_resolved.iter())
                .find(|p| PrKey::from_metadata(p) == *pr_key)
            {
                return Some(pr.clone());
            }
        }
        let db = self.db.clone();
        let key = pr_key.clone();
        tokio::task::spawn_blocking(move || {
            db.get_pr_review(&key)
                .ok()
                .flatten()
                .map(|r| r.metadata)
                .or_else(|| {
                    db.list_pr_workspace_summaries()
                        .ok()
                        .and_then(|map| map.get(&key).and_then(|s| s.metadata.clone()))
                })
        })
        .await
        .ok()
        .flatten()
    }

    async fn load_reviewed_map(&self) -> anyhow::Result<(Vec<PersistedPrReview>, HashMap<PrKey, PersistedPrReview>)> {
        let db = self.db.clone();
        let reviews = tokio::task::spawn_blocking(move || db.list_pr_reviews()).await??;
        let map = reviews
            .iter()
            .map(|r| (r.key.clone(), r.clone()))
            .collect();
        Ok((reviews, map))
    }

    async fn reset_assigned_tracker(&self) {
        let mut tracker = self.assigned_tracker.lock().await;
        tracker.initialized = false;
        tracker.seen.clear();
    }

    async fn process_assigned_prs_for_auto_review(
        &self,
        assigned: &[PrMetadata],
        reviewed_map: &HashMap<PrKey, PersistedPrReview>,
    ) {
        let newly_assigned: Vec<PrMetadata> = {
            let mut tracker = self.assigned_tracker.lock().await;
            if !tracker.initialized {
                for pr in assigned {
                    tracker.seen.insert(PrKey::from_metadata(pr));
                }
                tracker.initialized = true;
                return;
            }
            assigned
                .iter()
                .filter(|pr| tracker.seen.insert(PrKey::from_metadata(pr)))
                .cloned()
                .collect()
        };

        if newly_assigned.is_empty() {
            return;
        }

        let settings = self.cached_settings.read().await.clone();
        if !settings.auto_review_enabled {
            return;
        }

        let db = self.db.clone();
        let hidden_keys: HashSet<PrKey> =
            match tokio::task::spawn_blocking(move || db.list_hidden_pr_keys()).await {
                Ok(Ok(keys)) => keys,
                Ok(Err(err)) => {
                    eprintln!("Warning: failed to load hidden PR keys for auto-review: {err}");
                    HashSet::new()
                }
                Err(err) => {
                    eprintln!("Warning: failed to join hidden PR keys task: {err}");
                    HashSet::new()
                }
            };
        let overlay = self.scheduler.snapshot_overlays().await;

        let eligible: Vec<PrMetadata> = newly_assigned
            .into_iter()
            .filter(|pr| {
                let key = PrKey::from_metadata(pr);
                !reviewed_map.contains_key(&key)
                    && !hidden_keys.contains(&key)
                    && !overlay.active.contains_key(&key)
                    && !overlay.pending.contains_key(&key)
            })
            .collect();

        if eligible.is_empty() {
            return;
        }

        let phases_dir = self.phases_dir.clone();
        let phases = match tokio::task::spawn_blocking(move || load_phases_from_dir(&phases_dir)).await
        {
            Ok(Ok(p)) => p,
            Ok(Err(err)) => {
                eprintln!("Warning: failed to load phases for auto-review: {err}");
                Vec::new()
            }
            Err(err) => {
                eprintln!("Warning: failed to join phase loader task: {err}");
                Vec::new()
            }
        };

        let needs_models = phases.iter().any(|p| {
            p.mode.runs_in_auto()
                && p.template_error.is_none()
                && p.model.as_deref().is_some_and(|m| !m.trim().is_empty())
        });
        let models = if needs_models {
            self.list_models().await.unwrap_or_default()
        } else {
            Vec::new()
        };

        let auto_phase_ids: Vec<String> = phases
            .iter()
            .filter(|p| {
                p.mode.runs_in_auto()
                    && p.template_error.is_none()
                    && !is_phase_model_missing(p, &models, false)
            })
            .map(|p| p.id.clone())
            .collect();

        let cpu = system_cpu_count();
        let global_g = Self::clamped_global_parallelism(&settings);
        let per_pr = resolve_effective_parallelism(
            settings.per_pr_parallelism,
            settings.max_parallelism,
            cpu,
        )
        .min(global_g)
        .max(1);

        for pr in eligible {
            let repo_path = if settings.git_worktree_base_dir.is_some() {
                match self.git.inspect_repo_location(&settings, &pr).await {
                    RepoLocationStatus::Found(path) => Some(path),
                    _ => None,
                }
            } else {
                None
            };

            if let Some(repo_path) = repo_path
                && !auto_phase_ids.is_empty()
            {
                let config = ReviewJobConfig {
                    repo_path,
                    enabled_phase_ids: auto_phase_ids.clone(),
                    model_override: settings.copilot_model.clone(),
                    persona_name: lookup_remembered_author_persona(&settings, &pr_author_key(&pr)),
                    per_pr_parallelism: per_pr,
                    critic_enabled: settings.pr_reviewer.critic_enabled,
                    custom_instructions: String::new(),
                    is_auto: true,
                };
                match self.enqueue_review(pr.clone(), config).await {
                    Ok(()) => self.notifications.notify_pr_assigned(&pr, true),
                    Err(err) => {
                        eprintln!("Warning: auto-review enqueue failed for PR #{}: {err}", pr.id);
                        self.notifications.notify_pr_assigned(&pr, false);
                    }
                }
            } else {
                self.notifications.notify_pr_assigned(&pr, false);
            }
        }
    }
}

fn merge_remote_metadata(review_meta: &PrMetadata, remote: &PrMetadata) -> PrMetadata {
    let mut merged = remote.clone();
    if merged.source_branch.trim().is_empty() {
        merged.source_branch = review_meta.source_branch.clone();
    }
    if merged.target_branch.trim().is_empty() {
        merged.target_branch = review_meta.target_branch.clone();
    }
    merged
}

fn build_remote_lookup(
    cache: &RemotePrCache,
) -> HashMap<PrKey, (&PrMetadata, Option<DateTime<Utc>>)> {
    let mut map: HashMap<PrKey, (&PrMetadata, Option<DateTime<Utc>>)> = HashMap::new();
    let list_entries = cache
        .all
        .iter()
        .chain(cache.assigned.iter())
        .chain(cache.created.iter())
        .map(|pr| (pr, cache.list_fetched_at));
    let url_entries = cache.url_resolved.iter().map(|pr| {
        let key = PrKey::from_metadata(pr);
        (pr, cache.url_fetched_at.get(&key).copied())
    });

    for (pr, ts) in url_entries.chain(list_entries) {
        let key = PrKey::from_metadata(pr);
        match map.get(&key) {
            None => {
                map.insert(key, (pr, ts));
            }
            Some((existing, existing_ts)) => {
                let replace = (existing.head_commit_sha.is_none() && pr.head_commit_sha.is_some())
                    || (pr.head_commit_sha.is_some() && ts > *existing_ts);
                if replace {
                    map.insert(key, (pr, ts));
                }
            }
        }
    }
    map
}

fn review_to_list_item(
    review: &PersistedPrReview,
    remote: Option<(&PrMetadata, Option<DateTime<Utc>>)>,
) -> PrListItem {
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

    let remote_is_fresh = remote.is_some_and(|(_, ts)| ts.is_none_or(|t| t >= review.reviewed_at));
    let is_stale = if remote_is_fresh {
        is_review_stale(&review.commit_sha, remote.unwrap().0)
    } else {
        false
    };
    let metadata = match remote {
        Some((remote_pr, _)) => {
            let mut merged = merge_remote_metadata(&review.metadata, remote_pr);
            if !remote_is_fresh {
                merged.head_commit_sha = review.metadata.head_commit_sha.clone();
                merged.merge_commit_sha = review.metadata.merge_commit_sha.clone();
            }
            merged
        }
        None => review.metadata.clone(),
    };

    PrListItem {
        key: review.key.clone(),
        metadata,
        state: PrReviewState::Reviewed,
        queue_position: None,
        active_status_snippet: None,
        last_error: None,
        comment_count: Some(comment_count),
        posted_count: Some(posted_count),
        reviewed_at: Some(review.reviewed_at),
        viewed_at: review.viewed_at,
        reviewed_commit_sha: Some(review.commit_sha.clone()),
        is_stale,
        is_finished: review.finished_at.is_some() && !is_stale,
        is_hidden: false,
        manual_draft_count: 0,
        agent_context_count: 0,
        flag_count: 0,
        finished_file_count: 0,
        total_file_count: review.diff_files.len(),
    }
}

fn remote_pr_to_list_item(
    pr: &PrMetadata,
    fetched_at: Option<DateTime<Utc>>,
    reviewed_map: &HashMap<PrKey, PersistedPrReview>,
) -> PrListItem {
    let key = PrKey::from_metadata(pr);
    if let Some(review) = reviewed_map.get(&key) {
        return review_to_list_item(review, Some((pr, fetched_at)));
    }

    PrListItem {
        key,
        metadata: pr.clone(),
        state: PrReviewState::Ready,
        queue_position: None,
        active_status_snippet: None,
        last_error: None,
        comment_count: None,
        posted_count: None,
        reviewed_at: None,
        viewed_at: None,
        reviewed_commit_sha: None,
        is_stale: false,
        is_finished: false,
        is_hidden: false,
        manual_draft_count: 0,
        agent_context_count: 0,
        flag_count: 0,
        finished_file_count: 0,
        total_file_count: 0,
    }
}

fn apply_workspace_summary(
    item: &mut PrListItem,
    ws: &PrWorkspaceSummary,
    list_fetched_at: Option<DateTime<Utc>>,
) {
    item.manual_draft_count = ws.manual_draft_count;
    item.agent_context_count = ws.agent_context_count;
    item.flag_count = ws.flag_count;
    item.finished_file_count = ws.finished_file_count;

    // For unreviewed PRs (Ready), manual_finished_at governs is_finished and staleness.
    if item.state == PrReviewState::Ready
        && let Some(finished_at) = ws.manual_finished_at
    {
        let remote_is_fresh = list_fetched_at.is_none_or(|t| t >= finished_at);
        let stale = remote_is_fresh
            && ws
                .finished_commit_sha
                .as_deref()
                .is_some_and(|sha| is_review_stale(sha, &item.metadata));
        if stale {
            item.is_stale = true;
            item.is_finished = false;
            item.reviewed_commit_sha = ws.finished_commit_sha.clone();
        } else {
            item.is_finished = true;
        }
    }
}

fn merge_all_with_url_resolved<'a>(
    url_resolved: &'a [PrMetadata],
    all: &'a [PrMetadata],
) -> Vec<&'a PrMetadata> {
    let mut seen = HashSet::new();
    let mut merged = Vec::with_capacity(url_resolved.len() + all.len());
    for pr in url_resolved.iter().chain(all.iter()) {
        if seen.insert(PrKey::from_metadata(pr)) {
            merged.push(pr);
        }
    }
    merged
}

fn apply_overlay(item: &mut PrListItem, overlay: &SchedulerOverlay) {
    if let Some(snippet) = overlay.active.get(&item.key) {
        item.state = PrReviewState::Reviewing;
        item.queue_position = None;
        item.active_status_snippet = snippet.clone();
        item.last_error = None;
        item.is_stale = false;
        item.is_finished = false;
    } else if let Some((pos, snippet)) = overlay.pending.get(&item.key) {
        item.state = PrReviewState::Pending;
        item.queue_position = Some(*pos);
        item.active_status_snippet = Some(snippet.clone());
        item.last_error = None;
        item.is_stale = false;
        item.is_finished = false;
    } else {
        item.last_error = overlay.errors.get(&item.key).cloned();
    }
}

fn is_key_hidden(
    key: &PrKey,
    hidden_keys: &HashSet<PrKey>,
    overlay: &SchedulerOverlay,
) -> bool {
    hidden_keys.contains(key)
        && !overlay.active.contains_key(key)
        && !overlay.pending.contains_key(key)
}

fn is_remote_pr_visible_in_tab(
    tab: PrTab,
    pr: &PrMetadata,
    list_fetched_at: Option<DateTime<Utc>>,
    reviewed_summaries: &HashMap<PrKey, &PrReviewSummary>,
    workspace_summaries: &HashMap<PrKey, PrWorkspaceSummary>,
    overlay: &SchedulerOverlay,
) -> bool {
    let key = PrKey::from_metadata(pr);
    if overlay.active.contains_key(&key) {
        return is_visible_in_tab(tab, PrReviewState::Reviewing, false, false);
    }
    if overlay.pending.contains_key(&key) {
        return is_visible_in_tab(tab, PrReviewState::Pending, false, false);
    }
    let Some(summary) = reviewed_summaries.get(&key) else {
        if let Some(ws) = workspace_summaries.get(&key)
            && let Some(finished_at) = ws.manual_finished_at
        {
            let remote_is_fresh = list_fetched_at.is_none_or(|t| t >= finished_at);
            let is_stale = remote_is_fresh
                && ws
                    .finished_commit_sha
                    .as_deref()
                    .is_some_and(|sha| is_review_stale(sha, pr));
            let is_finished = !is_stale;
            return is_visible_in_tab(tab, PrReviewState::Ready, is_stale, is_finished);
        }
        return is_visible_in_tab(tab, PrReviewState::Ready, false, false);
    };
    let remote_is_fresh = list_fetched_at.is_none_or(|t| t >= summary.reviewed_at);
    let is_stale = remote_is_fresh && is_review_stale(&summary.commit_sha, pr);
    let is_finished = summary.finished_at.is_some() && !is_stale;
    is_visible_in_tab(tab, PrReviewState::Reviewed, is_stale, is_finished)
}

fn find_review_comment<'a>(
    review: &'a PersistedPrReview,
    comment_id: &str,
) -> Option<&'a ReviewComment> {
    review
        .critiqued_comments
        .iter()
        .chain(review.raw_comments.iter())
        .find(|c| c.id == comment_id)
}

fn collect_candidate_commit_shas(review: &PersistedPrReview) -> Vec<String> {
    let mut shas = Vec::new();
    for raw in [
        Some(review.commit_sha.as_str()),
        review.metadata.head_commit_sha.as_deref(),
        review.metadata.merge_commit_sha.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !shas.iter().any(|s: &String| s == trimmed) {
            shas.push(trimmed.to_string());
        }
    }
    shas
}

fn validate_location_override(
    comment: &ReviewComment,
    location: Option<&CommentLocationOverride>,
) -> anyhow::Result<()> {
    let Some(loc) = location else {
        return Ok(());
    };
    if !comment.can_edit_location() {
        if comment.comment_type == ReviewCommentType::General {
            anyhow::bail!("General comments cannot be attached to a file or line.");
        }
        if comment.status == Some(ReviewCommentStatus::Reply) || comment.thread_id.is_some() {
            anyhow::bail!("Thread replies cannot change line number or be detached.");
        }
        anyhow::bail!("This comment cannot change its line location.");
    }
    if let CommentLocationOverride::MoveLine { line, .. } = loc
        && *line == 0
    {
        anyhow::bail!("Line number must be greater than zero.");
    }
    Ok(())
}

async fn post_comment_with_provider(
    db: &Arc<Database>,
    settings: &AppSettings,
    git: &GitService,
    provider: &dyn CodeReviewProvider,
    pr_key: &PrKey,
    comment_id: &str,
    edit: Option<CommentPostEdit>,
) -> anyhow::Result<PersistedPrReview> {
    let db_get = db.clone();
    let key_get = pr_key.clone();
    let review = tokio::task::spawn_blocking(move || db_get.get_pr_review(&key_get))
        .await??
        .ok_or_else(|| anyhow::anyhow!("No persisted review found for PR #{}", pr_key.pr_id))?;

    let comment = find_review_comment(&review, comment_id)
        .ok_or_else(|| anyhow::anyhow!("Comment '{comment_id}' not found in review."))?
        .clone();

    let (edited_text, location_override) = match edit {
        Some(e) => (e.text, e.location),
        None => (None, None),
    };

    validate_location_override(&comment, location_override.as_ref())?;

    // Attribution (`edited`) is derived strictly from whether the comment body text changed.
    // Moving only the line number or detaching to a general comment keeps "Generated with...".
    let (final_text, edited) = match edited_text {
        Some(text) => {
            let trimmed = text.trim().to_string();
            if trimmed.is_empty() {
                anyhow::bail!("Comment text cannot be empty.");
            }
            let changed = trimmed != comment.comment.trim();
            (trimmed, changed)
        }
        None => (comment.comment.clone(), false),
    };

    let local_repo = resolve_repo_path(settings, &review.metadata.repository_name);

    let (comment_type, file, line, line_length, resolved_location) = match location_override {
        None => {
            let mut len = comment.target_line_length();
            if comment.comment_type == ReviewCommentType::Line
                && comment.thread_id.is_none()
                && len.is_none()
                && let (Some(repo_path), Some(f), Some(ln)) = (
                    local_repo.as_deref(),
                    comment.file.as_deref(),
                    comment.line,
                )
            {
                len = extract_file_line_length(repo_path, f, ln);
            }
            (
                comment.comment_type,
                comment.file.clone(),
                comment.line,
                len,
                None,
            )
        }
        Some(CommentLocationOverride::DetachToGeneral) => (
            ReviewCommentType::General,
            None,
            None,
            None,
            Some(CommentLocationOverride::DetachToGeneral),
        ),
        Some(CommentLocationOverride::MoveLine {
            line: new_line,
            code_lines: provided_code_lines,
        }) => {
            // File is strictly immutable; always keep the comment's original file.
            let file_path = comment
                .file
                .clone()
                .ok_or_else(|| anyhow::anyhow!("Line comment is missing its file path."))?;
            let ctx_size = comment.context.unwrap_or(3);

            let mut effective_code_lines = provided_code_lines.and_then(|lines| {
                lines.iter().any(|cl| cl.line == new_line).then(|| {
                    lines
                        .into_iter()
                        .map(|mut cl| {
                            cl.is_target = cl.line == new_line;
                            cl
                        })
                        .collect::<Vec<_>>()
                })
            });

            if effective_code_lines.is_none()
                && let Some(ref existing) = comment.code_lines
                && existing.iter().any(|cl| cl.line == new_line)
            {
                effective_code_lines = Some(
                    existing
                        .iter()
                        .cloned()
                        .map(|mut cl| {
                            cl.is_target = cl.line == new_line;
                            cl
                        })
                        .collect(),
                );
            }

            if effective_code_lines.is_none()
                && let Some(ref repo_path) = local_repo
            {
                for sha in collect_candidate_commit_shas(&review) {
                    if let Ok(file_lines) = git.read_file_at_commit(repo_path, &sha, &file_path).await
                        && let Some(ctx) = build_code_context_from_lines(&file_lines, new_line, ctx_size)
                    {
                        effective_code_lines = Some(ctx);
                        break;
                    }
                }
                if effective_code_lines.is_none() {
                    effective_code_lines =
                        extract_file_context(repo_path, &file_path, new_line, ctx_size);
                }
            }

            let mut len = effective_code_lines.as_ref().and_then(|lines| {
                lines
                    .iter()
                    .find(|cl| cl.is_target && cl.line == new_line)
                    .map(|cl| utf16_line_len(&cl.text))
            });
            if len.is_none()
                && let Some(ref repo_path) = local_repo
            {
                len = extract_file_line_length(repo_path, &file_path, new_line);
            }

            (
                ReviewCommentType::Line,
                Some(file_path),
                Some(new_line),
                len,
                Some(CommentLocationOverride::MoveLine {
                    line: new_line,
                    code_lines: effective_code_lines,
                }),
            )
        }
    };

    let remote_url = match local_repo {
        Some(ref repo_path) => git.get_remote_url(repo_path).await.ok(),
        None => None,
    };

    let pr_ref = pr_lookup_identifier(provider, &review.metadata);
    let attribution = if edited {
        CommentAttribution::Assisted
    } else {
        CommentAttribution::Generated
    };
    let request = PostPrCommentRequest {
        comment_type,
        file,
        side: DiffLineSide::Modified,
        start_line: line,
        line,
        start_line_length: None,
        line_length,
        comment: final_text.clone(),
        attribution,
        thread_id: comment.thread_id,
    };

    provider
        .post_pr_comment(&pr_ref, &request, remote_url.as_deref())
        .await?;

    let db_mark = db.clone();
    let key_mark = pr_key.clone();
    let cid = comment_id.to_string();
    let edited_override = edited.then_some(final_text);
    tokio::task::spawn_blocking(move || {
        db_mark.mark_comment_posted(
            &key_mark,
            &cid,
            edited_override.as_deref(),
            resolved_location.as_ref(),
        )
    })
    .await?
}

#[async_trait]
impl ReviewBackend for LiveBackend {
    fn subscribe(&self) -> broadcast::Receiver<BackendEvent> {
        self.events_tx.subscribe()
    }

    async fn list_prs(&self, tab: PrTab) -> anyhow::Result<Vec<PrListItem>> {
        let db_hid = self.db.clone();
        let db_ws = self.db.clone();
        let (reviews_res, hidden_res, ws_res, overlay) = tokio::join!(
            self.load_reviewed_map(),
            tokio::task::spawn_blocking(move || db_hid.list_hidden_pr_keys()),
            tokio::task::spawn_blocking(move || db_ws.list_pr_workspace_summaries()),
            self.scheduler.snapshot_overlays(),
        );
        let (reviews, reviewed_map) = reviews_res?;
        let hidden_keys = hidden_res??;
        let workspace_summaries = ws_res??;
        let cache = self.remote_prs.read().await;
        let remote_lookup = build_remote_lookup(&cache);
        let list_fetched_at = cache.list_fetched_at;

        let mut items: Vec<PrListItem> = match tab {
            PrTab::Active => {
                let mut seen = HashSet::new();
                let mut active_items = Vec::new();
                for (key, job) in &overlay.active_jobs {
                    if seen.insert(key.clone()) {
                        active_items.push(remote_pr_to_list_item(
                            &job.pr,
                            cache.list_fetched_at,
                            &reviewed_map,
                        ));
                    }
                }
                for (key, job) in &overlay.pending_jobs {
                    if seen.insert(key.clone()) {
                        active_items.push(remote_pr_to_list_item(
                            &job.pr,
                            cache.list_fetched_at,
                            &reviewed_map,
                        ));
                    }
                }
                for review in reviews
                    .iter()
                    .filter(|r| r.viewed_at.is_none() && r.finished_at.is_none())
                {
                    if seen.insert(review.key.clone()) {
                        active_items.push(review_to_list_item(
                            review,
                            remote_lookup.get(&review.key).copied(),
                        ));
                    }
                }
                active_items
            }
            PrTab::Reviewed => reviews
                .iter()
                .map(|review| review_to_list_item(review, remote_lookup.get(&review.key).copied()))
                .collect(),
            PrTab::Assigned => cache
                .assigned
                .iter()
                .map(|pr| remote_pr_to_list_item(pr, cache.list_fetched_at, &reviewed_map))
                .collect(),
            PrTab::Created => cache
                .created
                .iter()
                .map(|pr| remote_pr_to_list_item(pr, cache.list_fetched_at, &reviewed_map))
                .collect(),
            PrTab::All => merge_all_with_url_resolved(&cache.url_resolved, &cache.all)
                .into_iter()
                .map(|pr| {
                    let key = PrKey::from_metadata(pr);
                    let fetched_at = cache
                        .url_fetched_at
                        .get(&key)
                        .copied()
                        .or(cache.list_fetched_at);
                    remote_pr_to_list_item(pr, fetched_at, &reviewed_map)
                })
                .collect(),
        };
        drop(cache);

        for item in &mut items {
            if let Some(ws) = workspace_summaries.get(&item.key) {
                apply_workspace_summary(item, ws, list_fetched_at);
            }
            apply_overlay(item, &overlay);
            item.is_hidden = can_hide_pr(item.state) && hidden_keys.contains(&item.key);
        }
        items.retain(|item| is_visible_in_tab(tab, item.state, item.is_stale, item.is_finished));
        Ok(items)
    }

    async fn tab_counts(&self) -> anyhow::Result<HashMap<PrTab, usize>> {
        let db_sum = self.db.clone();
        let db_hid = self.db.clone();
        let db_ws = self.db.clone();
        let (summaries_res, hidden_res, ws_res, overlay) = tokio::join!(
            tokio::task::spawn_blocking(move || db_sum.list_pr_review_summaries()),
            tokio::task::spawn_blocking(move || db_hid.list_hidden_pr_keys()),
            tokio::task::spawn_blocking(move || db_ws.list_pr_workspace_summaries()),
            self.scheduler.snapshot_overlays(),
        );
        let summaries = summaries_res??;
        let hidden_keys = hidden_res??;
        let workspace_summaries = ws_res??;
        let cache = self.remote_prs.read().await;
        let remote_lookup = build_remote_lookup(&cache);
        let reviewed_count = summaries
            .iter()
            .filter(|s| {
                if is_key_hidden(&s.key, &hidden_keys, &overlay) {
                    return false;
                }
                if overlay.active.contains_key(&s.key) || overlay.pending.contains_key(&s.key) {
                    return true;
                }
                let remote = remote_lookup.get(&s.key).copied();
                let remote_is_fresh =
                    remote.is_some_and(|(_, ts)| ts.is_none_or(|t| t >= s.reviewed_at));
                let is_stale =
                    remote_is_fresh && is_review_stale(&s.commit_sha, remote.unwrap().0);
                let is_finished = s.finished_at.is_some() && !is_stale;
                is_visible_in_tab(PrTab::Reviewed, PrReviewState::Reviewed, is_stale, is_finished)
            })
            .count();
        let mut active_keys: HashSet<PrKey> = overlay.active.keys().cloned().collect();
        active_keys.extend(overlay.pending.keys().cloned());
        active_keys.extend(
            summaries
                .iter()
                .filter(|s| {
                    s.viewed_at.is_none()
                        && s.finished_at.is_none()
                        && !is_key_hidden(&s.key, &hidden_keys, &overlay)
                })
                .map(|s| s.key.clone()),
        );
        let summary_map: HashMap<PrKey, &PrReviewSummary> =
            summaries.iter().map(|s| (s.key.clone(), s)).collect();

        let assigned_count = cache
            .assigned
            .iter()
            .filter(|pr| {
                let key = PrKey::from_metadata(pr);
                !is_key_hidden(&key, &hidden_keys, &overlay)
                    && is_remote_pr_visible_in_tab(
                        PrTab::Assigned,
                        pr,
                        cache.list_fetched_at,
                        &summary_map,
                        &workspace_summaries,
                        &overlay,
                    )
            })
            .count();
        let created_count = cache
            .created
            .iter()
            .filter(|pr| {
                let key = PrKey::from_metadata(pr);
                !is_key_hidden(&key, &hidden_keys, &overlay)
                    && is_remote_pr_visible_in_tab(
                        PrTab::Created,
                        pr,
                        cache.list_fetched_at,
                        &summary_map,
                        &workspace_summaries,
                        &overlay,
                    )
            })
            .count();
        let all_count = merge_all_with_url_resolved(&cache.url_resolved, &cache.all)
            .into_iter()
            .filter(|pr| !is_key_hidden(&PrKey::from_metadata(pr), &hidden_keys, &overlay))
            .count();
        let mut counts = HashMap::new();
        counts.insert(PrTab::Active, active_keys.len());
        counts.insert(PrTab::Assigned, assigned_count);
        counts.insert(PrTab::Created, created_count);
        counts.insert(PrTab::All, all_count);
        counts.insert(PrTab::Reviewed, reviewed_count);
        Ok(counts)
    }

    async fn refresh_prs(&self) -> anyhow::Result<()> {
        let settings = self.cached_settings.read().await.clone();
        let Some(provider) = create_code_review_provider(&settings)? else {
            let mut cache = self.remote_prs.write().await;
            cache.assigned.clear();
            cache.created.clear();
            cache.all.clear();
            cache.list_fetched_at = None;
            drop(cache);
            self.emit(BackendEvent::PrListChanged);
            return Ok(());
        };

        let (assigned_res, created_res, all_res) = tokio::join!(
            provider.get_project_prs(PrSearchType::Assigned),
            provider.get_project_prs(PrSearchType::Created),
            provider.get_project_prs(PrSearchType::All),
        );

        let all_failed = assigned_res.is_err() && created_res.is_err() && all_res.is_err();
        if all_failed {
            let first_err = assigned_res
                .err()
                .or_else(|| created_res.err())
                .or_else(|| all_res.err())
                .expect("all_failed guarantees an error");
            self.emit(BackendEvent::PrListChanged);
            return Err(first_err);
        }

        let mut assigned_opt = assigned_res.ok();
        let mut created_opt = created_res.ok();
        let mut all_opt = all_res.ok();

        let reviewed_map = self
            .load_reviewed_map()
            .await
            .map(|(_, map)| map)
            .unwrap_or_default();

        if !reviewed_map.is_empty() {
            // Hydrate reviewed PRs missing head_commit_sha (e.g. GitHub search results)
            let mut to_hydrate: HashMap<PrKey, PrMetadata> = HashMap::new();
            for pr in assigned_opt
                .iter()
                .flatten()
                .chain(created_opt.iter().flatten())
                .chain(all_opt.iter().flatten())
            {
                let key = PrKey::from_metadata(pr);
                if reviewed_map.contains_key(&key)
                    && pr.head_commit_sha.is_none()
                    && !to_hydrate.contains_key(&key)
                {
                    to_hydrate.insert(key, pr.clone());
                }
            }

            if !to_hydrate.is_empty() {
                let provider_arc = provider;
                let sem = Arc::new(Semaphore::new(4));
                let mut join_set = tokio::task::JoinSet::new();
                for (key, pr) in to_hydrate {
                    let prov = provider_arc.clone();
                    let sem = sem.clone();
                    join_set.spawn(async move {
                        let Ok(_permit) = sem.acquire().await else {
                            return None;
                        };
                        let lookup = pr_lookup_identifier(prov.as_ref(), &pr);
                        prov.get_pr_details(&lookup, None)
                            .await
                            .ok()
                            .map(|details| (key, details))
                    });
                }
                let mut hydrated: HashMap<PrKey, PrMetadata> = HashMap::new();
                while let Some(res) = join_set.join_next().await {
                    if let Ok(Some((key, details))) = res {
                        hydrated.insert(key, details);
                    }
                }
                if !hydrated.is_empty() {
                    for list in [&mut assigned_opt, &mut created_opt, &mut all_opt]
                        .into_iter()
                        .flatten()
                    {
                        for pr in list.iter_mut() {
                            let key = PrKey::from_metadata(pr);
                            if let Some(details) = hydrated.get(&key) {
                                *pr = merge_remote_metadata(pr, details);
                            }
                        }
                    }
                }
            }

            // Re-fetch any url_resolved PRs that are in reviewed_map and not in the newly fetched lists
            let fetched_keys: HashSet<PrKey> = assigned_opt
                .iter()
                .flatten()
                .chain(created_opt.iter().flatten())
                .chain(all_opt.iter().flatten())
                .map(PrKey::from_metadata)
                .collect();

            let url_to_refresh: Vec<(PrKey, PrMetadata)> = {
                let cache = self.remote_prs.read().await;
                cache
                    .url_resolved
                    .iter()
                    .filter_map(|pr| {
                        let key = PrKey::from_metadata(pr);
                        (reviewed_map.contains_key(&key) && !fetched_keys.contains(&key))
                            .then(|| (key, pr.clone()))
                    })
                    .collect()
            };

            if !url_to_refresh.is_empty() {
                let sem = Arc::new(Semaphore::new(4));
                let mut join_set = tokio::task::JoinSet::new();
                for (key, pr) in url_to_refresh {
                    let Ok(Some(host_provider)) =
                        create_code_review_provider_for_host(&settings, pr.host_type)
                    else {
                        continue;
                    };
                    let prov = host_provider;
                    let sem = sem.clone();
                    join_set.spawn(async move {
                        let Ok(_permit) = sem.acquire().await else {
                            return None;
                        };
                        let lookup = pr_lookup_identifier(prov.as_ref(), &pr);
                        prov.get_pr_details(&lookup, None)
                            .await
                            .ok()
                            .map(|details| (key, details, Utc::now()))
                    });
                }
                let mut updated_urls = Vec::new();
                while let Some(res) = join_set.join_next().await {
                    if let Ok(Some(entry)) = res {
                        updated_urls.push(entry);
                    }
                }
                if !updated_urls.is_empty() {
                    let mut cache = self.remote_prs.write().await;
                    for (key, details, fetched_at) in updated_urls {
                        if let Some(existing) = cache
                            .url_resolved
                            .iter_mut()
                            .find(|pr| PrKey::from_metadata(pr) == key)
                        {
                            *existing = merge_remote_metadata(existing, &details);
                        }
                        cache.url_fetched_at.insert(key, fetched_at);
                    }
                }
            }
        }

        let fetched_at = Utc::now();
        let assigned_for_auto = assigned_opt.clone();
        let mut cache = self.remote_prs.write().await;
        if let Some(assigned) = assigned_opt {
            cache.assigned = assigned;
        }
        if let Some(created) = created_opt {
            cache.created = created;
        }
        if let Some(all) = all_opt {
            cache.all = all;
        }
        cache.list_fetched_at = Some(fetched_at);
        drop(cache);

        self.emit(BackendEvent::PrListChanged);
        if let Some(assigned) = assigned_for_auto {
            self.process_assigned_prs_for_auto_review(&assigned, &reviewed_map)
                .await;
        }
        Ok(())
    }

    async fn resolve_pr_url(&self, url: &str) -> anyhow::Result<PrListItem> {
        let trimmed = url.trim();
        let Some((host_type, _parsed)) = parse_any_pr_url(trimmed) else {
            anyhow::bail!("Could not parse PR URL. Expected an Azure DevOps or GitHub PR URL.");
        };

        let settings = self.cached_settings.read().await.clone();
        let Some(provider) = create_code_review_provider_for_host(&settings, host_type)? else {
            anyhow::bail!(
                "{} connector is not configured. Open Settings -> Connectors & Auth to add credentials.",
                host_type.label()
            );
        };

        let pr = provider.get_pr_details(trimmed, None).await?;
        let key = PrKey::from_metadata(&pr);
        let now = Utc::now();

        {
            let mut cache = self.remote_prs.write().await;
            cache
                .url_resolved
                .retain(|existing| PrKey::from_metadata(existing) != key);
            cache.url_resolved.insert(0, pr.clone());
            cache.url_fetched_at.insert(key.clone(), now);
        }

        let db_unhide = self.db.clone();
        let key_unhide = key.clone();
        let _ = tokio::task::spawn_blocking(move || db_unhide.set_pr_hidden(&key_unhide, false))
            .await??;

        let (reviews_res, overlay) =
            tokio::join!(self.load_reviewed_map(), self.scheduler.snapshot_overlays());
        let (_, reviewed_map) = reviews_res?;
        let mut item = remote_pr_to_list_item(&pr, Some(now), &reviewed_map);
        apply_overlay(&mut item, &overlay);
        self.emit(BackendEvent::PrListChanged);
        Ok(item)
    }

    async fn enqueue_review(&self, pr: PrMetadata, config: ReviewJobConfig) -> anyhow::Result<()> {
        if !config.repo_path.as_os_str().is_empty() {
            let _ = self
                .remember_repo_path(&pr.repository_name, config.repo_path.clone())
                .await;
        }

        let dir = self.phases_dir.clone();
        let all_phases = tokio::task::spawn_blocking(move || load_phases_from_dir(&dir)).await??;
        let enabled_set: HashSet<&str> = config
            .enabled_phase_ids
            .iter()
            .map(String::as_str)
            .collect();
        let initial_phases: Vec<PhaseProgress> = all_phases
            .into_iter()
            .filter(|p| enabled_set.contains(p.id.as_str()))
            .map(|p| {
                if let Some(ref err) = p.template_error {
                    anyhow::bail!("Phase '{}' has a template error: {err}", p.title);
                }
                Ok(PhaseProgress {
                    id: p.id,
                    title: p.title,
                    group: p.group,
                    status: PhaseRunStatus::Pending,
                    status_text: None,
                    reason: None,
                    comment_count: 0,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;

        if initial_phases.is_empty() {
            anyhow::bail!("Select at least one review phase.");
        }

        let key = PrKey::from_metadata(&pr);
        {
            let mut cache = self.remote_prs.write().await;
            let in_remote = cache
                .assigned
                .iter()
                .chain(cache.created.iter())
                .chain(cache.all.iter())
                .chain(cache.url_resolved.iter())
                .any(|existing| PrKey::from_metadata(existing) == key);
            if !in_remote {
                cache.url_resolved.insert(0, pr.clone());
            }
        }

        let settings = self.cached_settings.read().await.clone();
        if settings.git_worktree_base_dir.is_none() {
            anyhow::bail!(
                "Git Worktree Base Directory is required. Configure it in Settings -> Concurrency & Git."
            );
        }
        let db_unhide = self.db.clone();
        let key_unhide = key.clone();
        let _ = tokio::task::spawn_blocking(move || db_unhide.set_pr_hidden(&key_unhide, false))
            .await??;
        self.scheduler
            .enqueue(pr, config, settings, initial_phases)
            .await
    }

    async fn cancel_review(&self, pr_key: &PrKey) -> anyhow::Result<()> {
        self.scheduler.cancel(pr_key).await
    }

    async fn dismiss_error(&self, pr_key: &PrKey) -> anyhow::Result<()> {
        self.scheduler.dismiss_error(pr_key).await
    }

    async fn set_pr_hidden(&self, pr_key: &PrKey, hidden: bool) -> anyhow::Result<()> {
        let key = PrKey::new(pr_key.host_type, &pr_key.repository_name, &pr_key.pr_id);
        if hidden {
            let overlay = self.scheduler.snapshot_overlays().await;
            if overlay.active.contains_key(&key) || overlay.pending.contains_key(&key) {
                anyhow::bail!("Cannot hide a review that is currently in progress.");
            }
        }
        let db = self.db.clone();
        let changed =
            tokio::task::spawn_blocking(move || db.set_pr_hidden(&key, hidden)).await??;
        if changed {
            self.emit(BackendEvent::PrListChanged);
        }
        Ok(())
    }

    async fn get_review_progress(
        &self,
        pr_key: &PrKey,
    ) -> anyhow::Result<Option<ReviewProgressSnapshot>> {
        Ok(self.scheduler.get_progress(pr_key).await)
    }

    async fn get_review_result(
        &self,
        pr_key: &PrKey,
    ) -> anyhow::Result<Option<PersistedPrReview>> {
        let db = self.db.clone();
        let key = pr_key.clone();
        tokio::task::spawn_blocking(move || db.get_pr_review(&key)).await?
    }

    async fn mark_review_viewed(&self, pr_key: &PrKey) -> anyhow::Result<()> {
        let db = self.db.clone();
        let key = pr_key.clone();
        let changed =
            tokio::task::spawn_blocking(move || db.mark_pr_review_viewed(&key, Utc::now()))
                .await??;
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
        let metadata = self.resolve_cached_pr_metadata(pr_key).await;
        let head_sha = metadata.as_ref().and_then(|m| m.head_commit_sha.clone());
        let db = self.db.clone();
        let key = pr_key.clone();
        let updated = tokio::task::spawn_blocking(move || {
            let effective_sha = head_sha.or_else(|| {
                db.get_pr_review(&key)
                    .ok()
                    .flatten()
                    .map(|r| r.commit_sha)
            });
            db.set_pr_finished(
                &key,
                metadata.as_ref(),
                effective_sha.as_deref(),
                finished,
                Utc::now(),
            )
        })
        .await??;
        self.emit(BackendEvent::PrListChanged);
        self.emit(BackendEvent::PrWorkspaceUpdated(pr_key.clone()));
        self.emit(BackendEvent::ReviewResultUpdated(pr_key.clone()));
        Ok(updated)
    }

    async fn get_pr_overview(&self, pr_key: &PrKey) -> anyhow::Result<PrOverviewData> {
        const MAX_LINKED_TICKETS: usize = 5;
        let settings = self.cached_settings.read().await.clone();
        let cached_meta = self.resolve_cached_pr_metadata(pr_key).await;
        let db_rev = self.db.clone();
        let key_rev = pr_key.clone();
        let persisted_review =
            tokio::task::spawn_blocking(move || db_rev.get_pr_review(&key_rev)).await??;

        let mut base_meta = cached_meta
            .or_else(|| persisted_review.as_ref().map(|r| r.metadata.clone()))
            .ok_or_else(|| {
                anyhow::anyhow!("PR #{} ({}) was not found.", pr_key.pr_id, pr_key.repository_name)
            })?;

        let provider_opt = create_code_review_provider_for_host(&settings, pr_key.host_type)?;
        let Some(provider) = provider_opt else {
            // Fall back to cached/persisted metadata when no provider is configured.
            let files = persisted_review
                .as_ref()
                .map(|r| {
                    r.diff_files
                        .iter()
                        .map(|f| PrChangedFile {
                            path: f.path.clone(),
                            previous_path: None,
                            status: f.status,
                            additions: None,
                            deletions: None,
                            fingerprint: None,
                            patch: None,
                            is_binary: false,
                        })
                        .collect()
                })
                .unwrap_or_default();
            return Ok(PrOverviewData {
                head_commit_sha: base_meta.head_commit_sha.clone(),
                base_commit_sha: None,
                metadata: base_meta,
                files,
                threads: Vec::new(),
                reviewers: Vec::new(),
                linked_tickets: Vec::new(),
            });
        };

        let local_repo = resolve_repo_path(&settings, &base_meta.repository_name);
        let remote_url = match local_repo {
            Some(ref repo_path) => self.git.get_remote_url(repo_path).await.ok(),
            None => None,
        };
        let pr_ref = pr_lookup_identifier(provider.as_ref(), &base_meta);

        let (details_res, files_res, threads_res, reviewers_res, ticket_ids_res) = tokio::join!(
            provider.get_pr_details(&pr_ref, remote_url.as_deref()),
            provider.get_pr_changed_files(&pr_ref, remote_url.as_deref()),
            provider.get_pr_comment_threads(&pr_ref, remote_url.as_deref()),
            provider.get_pr_reviewers(&pr_ref, remote_url.as_deref()),
            provider.get_linked_tickets(&pr_ref, remote_url.as_deref()),
        );

        if let Ok(fresh) = details_res {
            base_meta = merge_remote_metadata(&base_meta, &fresh);
        }

        let (base_commit_sha, head_from_files, files) = match files_res {
            Ok((b, h, list)) => (b, h, list),
            Err(_) => {
                let fallback = persisted_review
                    .as_ref()
                    .map(|r| {
                        r.diff_files
                            .iter()
                            .map(|f| PrChangedFile {
                                path: f.path.clone(),
                                previous_path: None,
                                status: f.status,
                                additions: None,
                                deletions: None,
                                fingerprint: None,
                                patch: None,
                                is_binary: false,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                (None, None, fallback)
            }
        };

        let head_commit_sha = head_from_files.or_else(|| base_meta.head_commit_sha.clone());
        if base_meta.head_commit_sha.is_none() {
            base_meta.head_commit_sha = head_commit_sha.clone();
        }

        let threads = threads_res.unwrap_or_default();
        let reviewers = reviewers_res.unwrap_or_default();

        let mut linked_tickets = Vec::new();
        if let Ok(ids) = ticket_ids_res
            && !ids.is_empty()
            && let Ok(Some(issue_provider)) = create_issue_tracker_provider(&settings)
        {
            for id in ids.into_iter().take(MAX_LINKED_TICKETS) {
                match issue_provider.fetch_ticket(&id).await {
                    Ok(t) => linked_tickets.push(t),
                    Err(_) => linked_tickets.push(TicketData {
                        id: Some(id.clone()),
                        title: format!("Ticket #{id}"),
                        description: String::new(),
                        acceptance_criteria: None,
                    }),
                }
            }
        }

        let db_meta = self.db.clone();
        let key_meta = pr_key.clone();
        let meta_save = base_meta.clone();
        let _ = tokio::task::spawn_blocking(move || {
            db_meta.upsert_pr_workspace_metadata(&key_meta, &meta_save)
        })
        .await;

        Ok(PrOverviewData {
            metadata: base_meta,
            base_commit_sha,
            head_commit_sha,
            files,
            threads,
            reviewers,
            linked_tickets,
        })
    }

    async fn get_pr_file_diff(
        &self,
        pr_key: &PrKey,
        file: &PrChangedFile,
        base_sha: Option<&str>,
        head_sha: Option<&str>,
    ) -> anyhow::Result<PrFileDiffContent> {
        const MAX_REMOTE_DIFF_FILE_BYTES: usize = 2 * 1024 * 1024;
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

        let settings = self.cached_settings.read().await.clone();
        let meta = self.resolve_cached_pr_metadata(pr_key).await;
        let local_repo = meta
            .as_ref()
            .and_then(|m| resolve_repo_path(&settings, &m.repository_name));
        let remote_url = match local_repo {
            Some(ref repo_path) => self.git.get_remote_url(repo_path).await.ok(),
            None => None,
        };
        let provider = create_code_review_provider_for_host(&settings, pr_key.host_type)?;
        let pr_ref = match (provider.as_ref(), meta.as_ref()) {
            (Some(p), Some(m)) => Some(pr_lookup_identifier(p.as_ref(), m)),
            _ => Some(pr_key.pr_id.clone()),
        };

        let orig_path = file.previous_path.as_deref().unwrap_or(&file.path);
        let fetch_side = |sha_opt: Option<&str>, path: &str, skip: bool| {
            let provider = provider.clone();
            let pr_ref = pr_ref.clone();
            let remote_url = remote_url.clone();
            let local_repo = local_repo.clone();
            let git = self.git.clone();
            let sha = sha_opt.map(ToString::to_string);
            let path = path.to_string();
            async move {
                if skip {
                    return None;
                }
                let sha = sha.filter(|s| !s.trim().is_empty())?;
                // Remote-first: fetch via provider API without requiring a local clone.
                if let (Some(p), Some(r)) = (provider.as_ref(), pr_ref.as_deref())
                    && let Ok(Some(text)) = p
                        .get_file_at_commit(r, &sha, &path, remote_url.as_deref())
                        .await
                {
                    return Some(text);
                }
                // Fallback: non-destructive local git show if cloned locally.
                if let Some(ref repo_path) = local_repo
                    && let Ok(lines) = git.read_file_at_commit(repo_path, &sha, &path).await
                {
                    return Some(lines.join("\n"));
                }
                None
            }
        };

        let (orig_opt, mod_opt) = tokio::join!(
            fetch_side(base_sha, orig_path, file.status == PrDiffStatus::Added),
            fetch_side(head_sha, &file.path, file.status == PrDiffStatus::Deleted),
        );

        let too_large = orig_opt
            .as_deref()
            .is_some_and(|s| s.len() > MAX_REMOTE_DIFF_FILE_BYTES)
            || mod_opt
                .as_deref()
                .is_some_and(|s| s.len() > MAX_REMOTE_DIFF_FILE_BYTES);
        let looks_binary = orig_opt.as_deref().is_some_and(is_likely_binary)
            || mod_opt.as_deref().is_some_and(is_likely_binary);

        if looks_binary {
            return Ok(PrFileDiffContent {
                path: file.path.clone(),
                fingerprint: file.fingerprint.clone(),
                unified_patch: String::new(),
                is_binary: true,
                modified_lines: Vec::new(),
                original_lines: Vec::new(),
            });
        }

        let file_clone = file.clone();
        let content = tokio::task::spawn_blocking(move || {
            let have_full = !too_large
                && match file_clone.status {
                    PrDiffStatus::Added => mod_opt.is_some(),
                    PrDiffStatus::Deleted => orig_opt.is_some(),
                    _ => orig_opt.is_some() || mod_opt.is_some(),
                };
            let unified_patch = if have_full {
                build_full_context_unified_diff(
                    &file_clone.path,
                    file_clone.previous_path.as_deref(),
                    file_clone.status,
                    orig_opt.as_deref(),
                    mod_opt.as_deref(),
                )
            } else {
                wrap_patch_as_git_diff(&file_clone)
            };
            let modified_lines = split_file_lines(mod_opt.as_deref());
            let original_lines = split_file_lines(orig_opt.as_deref());
            PrFileDiffContent {
                path: file_clone.path,
                fingerprint: file_clone.fingerprint,
                unified_patch,
                is_binary: false,
                modified_lines,
                original_lines,
            }
        })
        .await?;

        Ok(content)
    }

    async fn get_pr_workspace(&self, pr_key: &PrKey) -> anyhow::Result<PrWorkspaceState> {
        let db = self.db.clone();
        let key = pr_key.clone();
        tokio::task::spawn_blocking(move || db.get_pr_workspace(&key)).await?
    }

    async fn save_manual_draft(
        &self,
        pr_key: &PrKey,
        draft: ManualDraftComment,
    ) -> anyhow::Result<PrWorkspaceState> {
        let db = self.db.clone();
        let key = pr_key.clone();
        let ws = tokio::task::spawn_blocking(move || db.save_manual_draft(&key, &draft)).await??;
        self.emit(BackendEvent::PrWorkspaceUpdated(pr_key.clone()));
        self.emit(BackendEvent::PrListChanged);
        Ok(ws)
    }

    async fn delete_manual_draft(
        &self,
        pr_key: &PrKey,
        draft_id: &str,
    ) -> anyhow::Result<PrWorkspaceState> {
        let db = self.db.clone();
        let key = pr_key.clone();
        let id = draft_id.to_string();
        let ws = tokio::task::spawn_blocking(move || db.delete_manual_draft(&key, &id)).await??;
        self.emit(BackendEvent::PrWorkspaceUpdated(pr_key.clone()));
        self.emit(BackendEvent::PrListChanged);
        Ok(ws)
    }

    async fn post_manual_comment(
        &self,
        pr_key: &PrKey,
        mut comment: ManualDraftComment,
        line_length: Option<usize>,
    ) -> anyhow::Result<PrWorkspaceState> {
        if comment.is_agent_context() {
            anyhow::bail!("Agent context comments are local-only and cannot be posted to the PR.");
        }
        let settings = self.cached_settings.read().await.clone();
        let Some(provider) = create_code_review_provider_for_host(&settings, pr_key.host_type)?
        else {
            anyhow::bail!(
                "{} connector is not configured. Open Settings -> Connectors & Auth to add credentials.",
                pr_key.host_type.label()
            );
        };
        let meta = self
            .resolve_cached_pr_metadata(pr_key)
            .await
            .ok_or_else(|| anyhow::anyhow!("PR #{} metadata not found.", pr_key.pr_id))?;
        let local_repo = resolve_repo_path(&settings, &meta.repository_name);
        let remote_url = match local_repo {
            Some(ref repo_path) => self.git.get_remote_url(repo_path).await.ok(),
            None => None,
        };
        let pr_ref = pr_lookup_identifier(provider.as_ref(), &meta);
        let request = PostPrCommentRequest {
            comment_type: comment.comment_type,
            file: comment.file.clone(),
            side: comment.side,
            start_line: comment.start_line,
            line: comment.end_line.or(comment.start_line),
            start_line_length: None,
            line_length,
            comment: comment.body.trim().to_string(),
            attribution: CommentAttribution::None,
            thread_id: None,
        };
        if request.comment.is_empty() {
            anyhow::bail!("Comment text cannot be empty.");
        }
        provider
            .post_pr_comment(&pr_ref, &request, remote_url.as_deref())
            .await?;

        comment.posted = true;
        comment.updated_at = Utc::now();
        let db = self.db.clone();
        let key = pr_key.clone();
        let ws = tokio::task::spawn_blocking(move || db.save_manual_draft(&key, &comment)).await??;
        self.emit(BackendEvent::PrWorkspaceUpdated(pr_key.clone()));
        self.emit(BackendEvent::PrListChanged);
        Ok(ws)
    }

    async fn reply_to_remote_thread(
        &self,
        pr_key: &PrKey,
        thread_id: u64,
        comment_type: ReviewCommentType,
        body: String,
    ) -> anyhow::Result<Vec<ExistingPrCommentThread>> {
        let trimmed = body.trim().to_string();
        if trimmed.is_empty() {
            anyhow::bail!("Reply text cannot be empty.");
        }
        let settings = self.cached_settings.read().await.clone();
        let Some(provider) = create_code_review_provider_for_host(&settings, pr_key.host_type)?
        else {
            anyhow::bail!(
                "{} connector is not configured. Open Settings -> Connectors & Auth to add credentials.",
                pr_key.host_type.label()
            );
        };
        let meta = self
            .resolve_cached_pr_metadata(pr_key)
            .await
            .ok_or_else(|| anyhow::anyhow!("PR #{} metadata not found.", pr_key.pr_id))?;
        let local_repo = resolve_repo_path(&settings, &meta.repository_name);
        let remote_url = match local_repo {
            Some(ref repo_path) => self.git.get_remote_url(repo_path).await.ok(),
            None => None,
        };
        let pr_ref = pr_lookup_identifier(provider.as_ref(), &meta);
        let req = PostPrCommentRequest {
            comment_type,
            file: None,
            side: DiffLineSide::Modified,
            start_line: None,
            line: None,
            start_line_length: None,
            line_length: None,
            comment: trimmed,
            attribution: CommentAttribution::None,
            thread_id: Some(thread_id),
        };
        provider
            .post_pr_comment(&pr_ref, &req, remote_url.as_deref())
            .await?;
        let threads = provider
            .get_pr_comment_threads(&pr_ref, remote_url.as_deref())
            .await?;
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
        let db = self.db.clone();
        let key = pr_key.clone();
        let ws = tokio::task::spawn_blocking(move || {
            db.toggle_pr_flag(
                &key,
                &file_path,
                side,
                line,
                commit_sha.as_deref(),
                target_phase_id.as_deref(),
                Utc::now(),
            )
        })
        .await??;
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
        let db = self.db.clone();
        let key = pr_key.clone();
        let fid = flag_id.to_string();
        let ws = tokio::task::spawn_blocking(move || {
            db.set_pr_flag_phase(&key, &fid, target_phase_id.as_deref())
        })
        .await??;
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
        let db = self.db.clone();
        let key = pr_key.clone();
        let ws = tokio::task::spawn_blocking(move || {
            db.set_file_finished(
                &key,
                &file_path,
                fingerprint.as_deref(),
                commit_sha.as_deref(),
                finished,
                Utc::now(),
            )
        })
        .await??;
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
        let settings = self.cached_settings.read().await.clone();
        let Some(provider) = create_code_review_provider_for_host(&settings, pr_key.host_type)?
        else {
            anyhow::bail!(
                "{} connector is not configured. Open Settings -> Connectors & Auth to add credentials.",
                pr_key.host_type.label()
            );
        };
        let meta = self
            .resolve_cached_pr_metadata(pr_key)
            .await
            .ok_or_else(|| anyhow::anyhow!("PR #{} metadata not found.", pr_key.pr_id))?;
        let local_repo = resolve_repo_path(&settings, &meta.repository_name);
        let remote_url = match local_repo {
            Some(ref repo_path) => self.git.get_remote_url(repo_path).await.ok(),
            None => None,
        };
        let pr_ref = pr_lookup_identifier(provider.as_ref(), &meta);
        provider
            .submit_pr_vote(&pr_ref, action, summary.as_deref(), remote_url.as_deref())
            .await?;

        let db = self.db.clone();
        let key = pr_key.clone();
        let meta_save = meta.clone();
        let head_sha = meta.head_commit_sha.clone();
        let _ = tokio::task::spawn_blocking(move || {
            db.set_pr_finished(&key, Some(&meta_save), head_sha.as_deref(), true, Utc::now())
        })
        .await??;
        self.emit(BackendEvent::PrWorkspaceUpdated(pr_key.clone()));
        self.emit(BackendEvent::ReviewResultUpdated(pr_key.clone()));
        self.emit(BackendEvent::PrListChanged);
        Ok(())
    }

    async fn get_review_file_content(
        &self,
        pr_key: &PrKey,
        file_path: &str,
    ) -> anyhow::Result<Option<ReviewFileContent>> {
        let Some(safe_path) = normalize_safe_rel_path(file_path) else {
            return Ok(None);
        };
        let db = self.db.clone();
        let key = pr_key.clone();
        let Some(review) = tokio::task::spawn_blocking(move || db.get_pr_review(&key)).await??
        else {
            return Ok(None);
        };

        let candidate_shas = collect_candidate_commit_shas(&review);
        if candidate_shas.is_empty() {
            return Ok(None);
        }

        let settings = self.cached_settings.read().await.clone();
        let local_repo = resolve_repo_path(&settings, &review.metadata.repository_name);

        if let Some(ref repo_path) = local_repo {
            for sha in &candidate_shas {
                if let Ok(lines) = self
                    .git
                    .read_file_at_commit(repo_path, sha, &safe_path)
                    .await
                {
                    return Ok(Some(ReviewFileContent {
                        file_path: safe_path,
                        commit_sha: sha.clone(),
                        lines,
                        source: ReviewFileSource::LocalGitCommit,
                    }));
                }
            }
        }

        if let Ok(Some(provider)) =
            create_code_review_provider_for_host(&settings, pr_key.host_type)
        {
            let remote_url = match local_repo {
                Some(ref repo_path) => self.git.get_remote_url(repo_path).await.ok(),
                None => None,
            };
            let pr_ref = pr_lookup_identifier(provider.as_ref(), &review.metadata);
            let primary_sha = &candidate_shas[0];
            if let Ok(Some(content)) = provider
                .get_file_at_commit(&pr_ref, primary_sha, &safe_path, remote_url.as_deref())
                .await
            {
                return Ok(Some(ReviewFileContent {
                    file_path: safe_path,
                    commit_sha: primary_sha.clone(),
                    lines: content.lines().map(ToString::to_string).collect(),
                    source: ReviewFileSource::RemoteProvider,
                }));
            }
        }

        Ok(None)
    }

    async fn post_comment(
        &self,
        pr_key: &PrKey,
        comment_id: &str,
        edit: Option<CommentPostEdit>,
    ) -> anyhow::Result<PersistedPrReview> {
        let settings = self.cached_settings.read().await.clone();
        let Some(provider) = create_code_review_provider_for_host(&settings, pr_key.host_type)?
        else {
            anyhow::bail!(
                "{} connector is not configured. Open Settings -> Connectors & Auth to add credentials.",
                pr_key.host_type.label()
            );
        };

        let updated = post_comment_with_provider(
            &self.db,
            &settings,
            &self.git,
            provider.as_ref(),
            pr_key,
            comment_id,
            edit,
        )
        .await?;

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
        match self.copilot.list_models().await {
            Ok(models) => Ok(models),
            Err(err) => {
                eprintln!("Warning: failed to fetch Copilot models ({err}); using fallback.");
                Ok(CopilotService::fallback_models())
            }
        }
    }

    async fn get_auth_status(&self) -> anyhow::Result<CopilotAuthStatus> {
        Ok(self.copilot.resolve_and_check_auth().await)
    }

    async fn get_worker_status(&self) -> anyhow::Result<WorkerPoolStatus> {
        Ok(self.scheduler.worker_status().await)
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
        let next_g = Self::clamped_global_parallelism(&saved);
        self.scheduler.set_global_parallelism(next_g);
        let ws = self.scheduler.worker_status().await;
        let code_changed = {
            let mut guard = self.cached_settings.write().await;
            let changed = guard.sources.code != saved.sources.code
                || guard.connectors.azure_dev_ops != saved.connectors.azure_dev_ops
                || guard.connectors.github != saved.connectors.github;
            *guard = saved.clone();
            changed
        };
        if code_changed {
            let mut cache = self.remote_prs.write().await;
            cache.assigned.clear();
            cache.created.clear();
            cache.all.clear();
            cache.list_fetched_at = None;
            drop(cache);
            self.reset_assigned_tracker().await;
        }
        let _ = self.auto_poll_tx.send_replace(saved.auto_poll_interval_secs);
        self.emit(BackendEvent::SettingsChanged(saved));
        self.emit(BackendEvent::WorkerPoolChanged(ws));
        if code_changed {
            self.emit(BackendEvent::PrListChanged);
        }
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

    async fn inspect_repo_location(&self, pr: &PrMetadata) -> anyhow::Result<RepoLocationStatus> {
        let settings = self.cached_settings.read().await.clone();
        Ok(self.git.inspect_repo_location(&settings, pr).await)
    }

    async fn clone_repo(
        &self,
        pr: &PrMetadata,
        protocol: GitCloneProtocol,
    ) -> anyhow::Result<PathBuf> {
        let settings = self.cached_settings.read().await.clone();
        match self.git.inspect_repo_location(&settings, pr).await {
            RepoLocationStatus::Found(path) => {
                self.remember_repo_path(&pr.repository_name, path.clone())
                    .await?;
                Ok(path)
            }
            RepoLocationStatus::NeedsClone(plan) => {
                let dir_name = plan
                    .target_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or_else(|| anyhow::anyhow!("Invalid target clone directory."))?;
                let cloned = self
                    .git
                    .clone_repository(&plan.base_dir, plan.url_for(protocol), dir_name)
                    .await?;
                self.remember_repo_path(&pr.repository_name, cloned.clone())
                    .await?;
                Ok(cloned)
            }
            RepoLocationStatus::NameConflict(conflict) => {
                anyhow::bail!(
                    "Cannot auto-clone because '{}' already exists and conflicts with this repository.",
                    conflict.existing_path.display()
                )
            }
            RepoLocationStatus::NoBaseDir => {
                anyhow::bail!("Default Repos Root Folder is not configured.")
            }
            RepoLocationStatus::CloneUnavailable { reason } => {
                anyhow::bail!("{reason}")
            }
        }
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
        let next_g = Self::clamped_global_parallelism(&saved);
        self.scheduler.set_global_parallelism(next_g);
        let ws = self.scheduler.worker_status().await;
        *self.cached_settings.write().await = saved.clone();
        self.reset_assigned_tracker().await;
        let _ = self.auto_poll_tx.send_replace(saved.auto_poll_interval_secs);

        self.copilot.stop().await;
        let copilot = self.copilot.clone();
        let tx = self.events_tx.clone();
        runtime().spawn(async move {
            let status = copilot.resolve_and_check_auth().await;
            let _ = tx.send(BackendEvent::AuthStatusChanged(status));
        });

        self.emit(BackendEvent::SettingsChanged(saved));
        self.emit(BackendEvent::WorkerPoolChanged(ws));
        Ok(msg)
    }

    async fn start_github_oauth(&self) -> anyhow::Result<()> {
        // Cancel any previous in-flight polling loop
        {
            let mut lock = self.oauth_cancel_tx.lock().await;
            if let Some(prev) = lock.take() {
                let _ = prev.send(true);
            }
        }

        self.emit(BackendEvent::GitHubLoginUpdated(
            GitHubLoginState::RequestingCode,
        ));

        let device = match self.github_auth.request_device_code(None).await {
            Ok(d) => d,
            Err(err) => {
                self.emit(BackendEvent::GitHubLoginUpdated(GitHubLoginState::Failed(
                    err.to_string(),
                )));
                return Err(err);
            }
        };

        let expires_at = Utc::now() + ChronoDuration::seconds(device.expires_in as i64);
        self.emit(BackendEvent::GitHubLoginUpdated(
            GitHubLoginState::AwaitingAuthorization {
                user_code: device.user_code.clone(),
                verification_uri: device.verification_uri.clone(),
                expires_at,
                copied: false,
            },
        ));

        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        {
            let mut lock = self.oauth_cancel_tx.lock().await;
            *lock = Some(cancel_tx);
        }

        let auth = self.github_auth.clone();
        let store = self.settings_store.clone();
        let copilot = self.copilot.clone();
        let tx = self.events_tx.clone();
        let mut interval_secs = device.interval.max(5);
        let device_code = device.device_code;

        runtime().spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = cancel_rx.changed() => {
                        if *cancel_rx.borrow() {
                            let _ = tx.send(BackendEvent::GitHubLoginUpdated(GitHubLoginState::Idle));
                            return;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_secs(interval_secs)) => {}
                }

                if Utc::now() >= expires_at {
                    let _ = tx.send(BackendEvent::GitHubLoginUpdated(GitHubLoginState::Failed(
                        "GitHub authorization code expired. Please try again.".to_string(),
                    )));
                    return;
                }

                match auth.poll_device_token(&device_code, interval_secs).await {
                    Ok(DevicePollResult::Pending) => continue,
                    Ok(DevicePollResult::SlowDown(next)) => {
                        interval_secs = next.max(5);
                    }
                    Ok(DevicePollResult::Complete(token)) => {
                        let _ = tx.send(BackendEvent::GitHubLoginUpdated(
                            GitHubLoginState::Verifying,
                        ));

                        let store_save = store.clone();
                        let tok_save = token.clone();
                        if let Err(err) = tokio::task::spawn_blocking(move || {
                            store_save.save_github_oauth_token(&tok_save)
                        })
                        .await
                        .map_err(anyhow::Error::from)
                        .and_then(|r| r)
                        {
                            let _ = tx.send(BackendEvent::GitHubLoginUpdated(
                                GitHubLoginState::Failed(format!(
                                    "Failed to save GitHub OAuth token: {err}"
                                )),
                            ));
                            return;
                        }

                        let auth_status = copilot.resolve_and_check_auth().await;
                        let _ = tx.send(BackendEvent::AuthStatusChanged(auth_status));
                        let _ = tx.send(BackendEvent::GitHubLoginUpdated(GitHubLoginState::Idle));
                        return;
                    }
                    Err(err) => {
                        let _ = tx.send(BackendEvent::GitHubLoginUpdated(
                            GitHubLoginState::Failed(err.to_string()),
                        ));
                        return;
                    }
                }
            }
        });

        Ok(())
    }

    async fn sign_out_github(&self) -> anyhow::Result<()> {
        {
            let mut lock = self.oauth_cancel_tx.lock().await;
            if let Some(prev) = lock.take() {
                let _ = prev.send(true);
            }
        }
        let store = self.settings_store.clone();
        tokio::task::spawn_blocking(move || store.delete_github_oauth_token()).await??;
        self.copilot.stop().await;
        let next_status = self.copilot.resolve_and_check_auth().await;
        self.emit(BackendEvent::GitHubLoginUpdated(GitHubLoginState::Idle));
        self.emit(BackendEvent::AuthStatusChanged(next_status));
        Ok(())
    }

    async fn test_connection(&self, connector: ConnectorKind) -> anyhow::Result<String> {
        let settings = self.cached_settings.read().await.clone();
        match connector {
            ConnectorKind::AzureDevOps => {
                if !settings.connectors.is_azure_configured() {
                    anyhow::bail!("Azure DevOps Organization and PAT are required.");
                }
                let client = AzureDevOpsClient::new(
                    settings.connectors.azure_dev_ops.org,
                    settings.connectors.azure_dev_ops.project,
                    settings.connectors.azure_dev_ops.pat.unwrap_or_default(),
                )?;
                client.test_connection().await
            }
            ConnectorKind::GitHub => {
                if !settings.connectors.is_github_configured() {
                    anyhow::bail!("GitHub token is required.");
                }
                let client = GitHubClient::new(
                    settings.connectors.github.owner,
                    settings.connectors.github.token.unwrap_or_default(),
                )?;
                client.test_connection().await
            }
            ConnectorKind::Confluence => {
                if !settings.connectors.is_atlassian_configured() {
                    anyhow::bail!("Confluence URL and API token are required.");
                }
                let client = ConfluenceClient::new(
                    settings.connectors.atlassian.url,
                    settings.connectors.atlassian.username,
                    settings.connectors.atlassian.token.unwrap_or_default(),
                )?;
                client.test_connection().await
            }
        }
    }

    async fn check_orphan_worktrees(&self) -> anyhow::Result<WorktreeCheckResult> {
        let base_dir = {
            let guard = self.cached_settings.read().await;
            guard.git_worktree_base_dir.clone()
        };
        let Some(dir) = base_dir else {
            anyhow::bail!("Configure a Git Worktree Base Directory first.");
        };
        let git = self.git.clone();
        tokio::task::spawn_blocking(move || git.check_worktrees(&dir)).await?
    }

    async fn clean_orphan_worktrees(&self) -> anyhow::Result<WorktreeCleanResult> {
        let base_dir = {
            let guard = self.cached_settings.read().await;
            guard.git_worktree_base_dir.clone()
        };
        let Some(dir) = base_dir else {
            anyhow::bail!("Configure a Git Worktree Base Directory first.");
        };
        self.git.clean_worktrees(&dir).await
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

    async fn has_stitch_config(&self) -> bool {
        tokio::task::spawn_blocking(crate::infrastructure::settings::has_stitch_config)
            .await
            .unwrap_or(false)
    }

    async fn create_starter_phases(&self) -> anyhow::Result<Vec<String>> {
        let dir = self.phases_dir.clone();
        tokio::task::spawn_blocking(move || {
            crate::infrastructure::phase_loader::create_starter_phases_in_dir(&dir)
        })
        .await?
    }

    async fn get_update_snapshot(&self) -> anyhow::Result<UpdateSnapshot> {
        Ok(self.update_state.read().await.clone())
    }

    async fn check_for_updates(&self, is_manual: bool) -> anyhow::Result<()> {
        if self.updater.is_disabled() {
            return Ok(());
        }
        let Ok(_check_guard) = self.update_check_lock.try_lock() else {
            return Ok(());
        };

        {
            let mut guard = self.update_state.write().await;
            let busy = matches!(
                guard.status,
                UpdateStatus::Checking
                    | UpdateStatus::Downloading { .. }
                    | UpdateStatus::Installing { .. }
            ) || (!is_manual && matches!(guard.status, UpdateStatus::ReadyToInstall { .. }));
            if busy {
                return Ok(());
            }
            if is_manual {
                guard.status = UpdateStatus::Checking;
                let snap = guard.clone();
                drop(guard);
                self.emit(BackendEvent::UpdateStatusChanged(snap));
            }
        }

        let (auto_download, skipped_version) = {
            let s = self.cached_settings.read().await;
            (s.updates.auto_download, s.updates.skipped_version.clone())
        };

        let result = self.updater.check_for_update().await;
        let checked_at = Utc::now();
        let mut auto_download_target: Option<UpdateReleaseInfo> = None;

        {
            let mut guard = self.update_state.write().await;
            guard.last_check = Some(checked_at);
            match result {
                Ok(CheckResult::UpToDate) => {
                    guard.status = UpdateStatus::UpToDate { checked_at };
                }
                Ok(CheckResult::UpdateAvailable(info)) => {
                    let is_skipped = !is_manual
                        && skipped_version.as_deref() == Some(info.version.as_str());
                    if is_skipped {
                        guard.status = UpdateStatus::UpToDate { checked_at };
                    } else {
                        let can_auto_install =
                            self.updater.can_auto_install() && info.asset.is_some();
                        if can_auto_install && auto_download {
                            auto_download_target = Some(info);
                        } else {
                            guard.status = UpdateStatus::Available {
                                info,
                                can_auto_install,
                            };
                        }
                    }
                }
                Err(err) => {
                    if is_manual {
                        guard.status = UpdateStatus::Error {
                            message: err.to_string(),
                            info: None,
                            checked_at,
                        };
                    } else {
                        eprintln!("[updater] Background update check failed: {err}");
                        if matches!(guard.status, UpdateStatus::Checking) {
                            guard.status = UpdateStatus::Idle;
                        }
                    }
                }
            }
            let snap = guard.clone();
            drop(guard);
            self.emit(BackendEvent::UpdateStatusChanged(snap));
        }

        drop(_check_guard);
        if let Some(info) = auto_download_target {
            self.download_update(info).await?;
        }
        Ok(())
    }

    async fn download_update(&self, info: UpdateReleaseInfo) -> anyhow::Result<()> {
        {
            let mut guard = self.update_state.write().await;
            if matches!(
                guard.status,
                UpdateStatus::Downloading { .. } | UpdateStatus::Installing { .. }
            ) {
                return Ok(());
            }
            guard.status = UpdateStatus::Downloading {
                info: info.clone(),
                downloaded_bytes: 0,
                total_bytes: info.asset.as_ref().and_then(|a| a.size),
            };
            let snap = guard.clone();
            drop(guard);
            self.emit(BackendEvent::UpdateStatusChanged(snap));
        }

        let (progress_tx, mut progress_rx) =
            tokio::sync::mpsc::unbounded_channel::<DownloadProgress>();
        let state_for_progress = self.update_state.clone();
        let tx_for_progress = self.events_tx.clone();
        let info_for_progress = info.clone();
        runtime().spawn(async move {
            while let Some(progress) = progress_rx.recv().await {
                let mut guard = state_for_progress.write().await;
                if matches!(guard.status, UpdateStatus::Downloading { .. }) {
                    guard.status = UpdateStatus::Downloading {
                        info: info_for_progress.clone(),
                        downloaded_bytes: progress.downloaded_bytes,
                        total_bytes: progress.total_bytes,
                    };
                    let snap = guard.clone();
                    drop(guard);
                    let _ = tx_for_progress.send(BackendEvent::UpdateStatusChanged(snap));
                }
            }
        });

        let updater = self.updater.clone();
        let state_for_dl = self.update_state.clone();
        let tx_for_dl = self.events_tx.clone();
        runtime().spawn(async move {
            let res = updater.download_and_verify(&info, progress_tx).await;
            let mut guard = state_for_dl.write().await;
            match res {
                Ok(installer_path) => {
                    guard.status = UpdateStatus::ReadyToInstall {
                        info,
                        installer_path,
                    };
                }
                Err(err) => {
                    guard.status = UpdateStatus::Error {
                        message: err.to_string(),
                        info: Some(info),
                        checked_at: Utc::now(),
                    };
                }
            }
            let snap = guard.clone();
            drop(guard);
            let _ = tx_for_dl.send(BackendEvent::UpdateStatusChanged(snap));
        });

        Ok(())
    }

    async fn install_ready_update(&self) -> anyhow::Result<()> {
        let (info, installer_path) = {
            let mut guard = self.update_state.write().await;
            let UpdateStatus::ReadyToInstall {
                info,
                installer_path,
            } = &guard.status
            else {
                anyhow::bail!("No downloaded update is ready to install.");
            };
            let info = info.clone();
            let installer_path = installer_path.clone();
            guard.status = UpdateStatus::Installing { info: info.clone() };
            let snap = guard.clone();
            drop(guard);
            self.emit(BackendEvent::UpdateStatusChanged(snap));
            (info, installer_path)
        };

        let Some(expected_sha256) = info.asset.as_ref().map(|a| a.sha256.clone()) else {
            let err_msg = "Missing installer checksum metadata.".to_string();
            let mut guard = self.update_state.write().await;
            guard.status = UpdateStatus::Error {
                message: err_msg.clone(),
                info: Some(info),
                checked_at: Utc::now(),
            };
            let snap = guard.clone();
            drop(guard);
            self.emit(BackendEvent::UpdateStatusChanged(snap));
            anyhow::bail!(err_msg);
        };

        self.scheduler.cancel_all().await;
        self.copilot.stop().await;

        let updater = self.updater.clone();
        let spawn_res = tokio::task::spawn_blocking(move || {
            updater.spawn_windows_installer(&installer_path, &expected_sha256)
        })
        .await
        .map_err(|e| anyhow::anyhow!("update install task failed: {e}"))
        .and_then(|r| r);

        if let Err(err) = spawn_res {
            let err_msg = err.to_string();
            let mut guard = self.update_state.write().await;
            guard.status = UpdateStatus::Error {
                message: err_msg.clone(),
                info: Some(info),
                checked_at: Utc::now(),
            };
            let snap = guard.clone();
            drop(guard);
            self.emit(BackendEvent::UpdateStatusChanged(snap));
            anyhow::bail!(err_msg);
        }

        Ok(())
    }

    async fn skip_update_version(&self, version: String) -> anyhow::Result<()> {
        let mut settings = self.cached_settings.read().await.clone();
        settings.updates.skipped_version = Some(version);
        self.save_settings(settings, SecretUpdates::default()).await?;
        if !self.updater.is_disabled() {
            let mut guard = self.update_state.write().await;
            guard.status = UpdateStatus::Idle;
            let snap = guard.clone();
            drop(guard);
            self.emit(BackendEvent::UpdateStatusChanged(snap));
        }
        Ok(())
    }

    async fn clear_skipped_update_version(&self) -> anyhow::Result<()> {
        let mut settings = self.cached_settings.read().await.clone();
        settings.updates.skipped_version = None;
        self.save_settings(settings, SecretUpdates::default()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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

    fn sample_review(key: PrKey, pr_id: &str, repo: &str, host: PrHostType) -> PersistedPrReview {
        PersistedPrReview {
            key,
            metadata: PrMetadata {
                id: pr_id.into(),
                title: "Fix auth".into(),
                description: "Desc".into(),
                source_branch: "fix".into(),
                target_branch: "main".into(),
                author: "Alice".into(),
                author_unique_name: "alice@example.com".into(),
                repository_name: repo.into(),
                repository_id: None,
                host_type: host,
                url: None,
                head_commit_sha: None,
                merge_commit_sha: None,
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
            viewed_at: None,
            finished_at: None,
        }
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
        let review = sample_review(key.clone(), "42", "api-core", PrHostType::Azure);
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

    #[tokio::test]
    async fn live_backend_validates_pr_urls_and_overlays_reviewed_state() {
        let dir = temp_dir("discovery");
        let phases_dir = dir.join("pr-reviewer");
        ensure_pr_reviewer_dirs(&phases_dir).unwrap();

        let store = Arc::new(SettingsStore::with_backend(
            dir.join("settings.json"),
            "stitch-review-test",
            Arc::new(MemorySecretBackend::new()),
        ));
        let db = Arc::new(Database::open_in_memory().unwrap());

        let reviewed_key = PrKey::new(PrHostType::GitHub, "hello-world", "42");
        db.save_pr_review(&sample_review(
            reviewed_key.clone(),
            "42",
            "hello-world",
            PrHostType::GitHub,
        ))
        .unwrap();

        let backend = LiveBackend::with_components(store, db, phases_dir).unwrap();

        assert!(backend.resolve_pr_url("https://example.com/not-a-pr").await.is_err());
        let unconfigured = backend
            .resolve_pr_url("https://github.com/octocat/hello-world/pull/42")
            .await
            .unwrap_err();
        assert!(unconfigured.to_string().contains("not configured"));

        assert!(backend.test_connection(ConnectorKind::AzureDevOps).await.is_err());
        assert!(backend.test_connection(ConnectorKind::GitHub).await.is_err());
        assert!(backend.test_connection(ConnectorKind::Confluence).await.is_err());

        {
            let mut cache = backend.remote_prs.write().await;
            cache.all.push(PrMetadata {
                id: "42".into(),
                title: "Fix auth".into(),
                description: "Updated".into(),
                source_branch: "fix".into(),
                target_branch: "main".into(),
                author: "Alice".into(),
                author_unique_name: "alice".into(),
                repository_name: "hello-world".into(),
                repository_id: Some("octocat/hello-world".into()),
                host_type: PrHostType::GitHub,
                url: Some("https://github.com/octocat/hello-world/pull/42".into()),
                head_commit_sha: None,
                merge_commit_sha: None,
            });
            cache.all.push(PrMetadata {
                id: "43".into(),
                title: "New PR".into(),
                description: String::new(),
                source_branch: "feat".into(),
                target_branch: "main".into(),
                author: "Bob".into(),
                author_unique_name: "bob".into(),
                repository_name: "hello-world".into(),
                repository_id: Some("octocat/hello-world".into()),
                host_type: PrHostType::GitHub,
                url: Some("https://github.com/octocat/hello-world/pull/43".into()),
                head_commit_sha: None,
                merge_commit_sha: None,
            });
        }

        let all_items = backend.list_prs(PrTab::All).await.unwrap();
        assert_eq!(all_items.len(), 2);
        let item_42 = all_items.iter().find(|i| i.key == reviewed_key).unwrap();
        assert_eq!(item_42.state, PrReviewState::Reviewed);
        assert_eq!(item_42.comment_count, Some(1));
        let item_43 = all_items.iter().find(|i| i.metadata.id == "43").unwrap();
        assert_eq!(item_43.state, PrReviewState::Ready);

        let counts = backend.tab_counts().await.unwrap();
        assert_eq!(counts.get(&PrTab::All), Some(&2));
        assert_eq!(counts.get(&PrTab::Reviewed), Some(&1));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn live_backend_checks_and_cleans_orphan_worktrees() {
        let dir = temp_dir("worktrees");
        let phases_dir = dir.join("pr-reviewer");
        let wt_base = dir.join("wt_base");
        ensure_pr_reviewer_dirs(&phases_dir).unwrap();
        std::fs::create_dir_all(&wt_base).unwrap();

        let store = Arc::new(SettingsStore::with_backend(
            dir.join("settings.json"),
            "stitch-review-test",
            Arc::new(MemorySecretBackend::new()),
        ));
        let db = Arc::new(Database::open_in_memory().unwrap());
        let backend = LiveBackend::with_components(store, db, phases_dir).unwrap();

        // Errors when git_worktree_base_dir is unset
        assert!(backend.check_orphan_worktrees().await.is_err());

        let mut settings = backend.get_settings().await.unwrap();
        settings.git_worktree_base_dir = Some(wt_base.clone());
        backend
            .save_settings(settings, SecretUpdates::default())
            .await
            .unwrap();

        let orphan = wt_base.join("my-repo_pr_101_stale");
        std::fs::create_dir_all(&orphan).unwrap();

        let check = backend.check_orphan_worktrees().await.unwrap();
        assert_eq!(check.directories.len(), 1);
        assert_eq!(check.directories[0], orphan);

        let cleaned = backend.clean_orphan_worktrees().await.unwrap();
        assert_eq!(cleaned.removed, 1);
        assert!(cleaned.errors.is_empty());
        assert!(!orphan.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn live_backend_rereview_failure_preserves_prior_reviewed_record() {
        struct FailingExecutor;

        #[async_trait]
        impl ReviewJobExecutor for FailingExecutor {
            async fn execute(&self, _ctx: JobExecutionContext) -> JobExecutionOutcome {
                JobExecutionOutcome::Failed {
                    error: crate::domain::PrErrorInfo {
                        message: "Copilot timed out".into(),
                        is_dirty_repo: false,
                        occurred_at: Utc::now(),
                    },
                }
            }
        }

        use crate::engine::scheduler::{JobExecutionContext, JobExecutionOutcome};

        let dir = temp_dir("rereview_fail");
        let phases_dir = dir.join("pr-reviewer");
        ensure_pr_reviewer_dirs(&phases_dir).unwrap();
        std::fs::write(
            phases_dir.join("phases").join("010-security.md"),
            "---\ntitle: Security\n---\nCheck auth.",
        )
        .unwrap();

        let store = Arc::new(SettingsStore::with_backend(
            dir.join("settings.json"),
            "stitch-review-test",
            Arc::new(MemorySecretBackend::new()),
        ));
        let db = Arc::new(Database::open_in_memory().unwrap());

        let key = PrKey::new(PrHostType::Azure, "api-core", "42");
        let original = sample_review(key.clone(), "42", "api-core", PrHostType::Azure);
        db.save_pr_review(&original).unwrap();

        let backend = LiveBackend::with_executor(
            store,
            db,
            phases_dir,
            Arc::new(FailingExecutor),
        )
        .unwrap();

        let config = ReviewJobConfig {
            repo_path: dir.clone(),
            enabled_phase_ids: vec!["010-security.md".into()],
            model_override: "auto".into(),
            persona_name: "None".into(),
            per_pr_parallelism: 1,
            critic_enabled: true,
            custom_instructions: String::new(),
            is_auto: false,
        };

        // Enqueue fails cleanly when git_worktree_base_dir is unset
        let missing_err = backend
            .enqueue_review(original.metadata.clone(), config.clone())
            .await
            .unwrap_err();
        assert!(
            missing_err
                .to_string()
                .contains("Git Worktree Base Directory is required")
        );

        let mut settings = backend.get_settings().await.unwrap();
        settings.git_worktree_base_dir = Some(dir.join("worktrees"));
        backend
            .save_settings(settings, SecretUpdates::default())
            .await
            .unwrap();

        backend
            .enqueue_review(original.metadata.clone(), config)
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let items = backend.list_prs(PrTab::Reviewed).await.unwrap();
                if let Some(item) = items.iter().find(|i| i.key == key)
                    && item.state == PrReviewState::Reviewed
                    && item.last_error.is_some()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap();

        let reviewed_items = backend.list_prs(PrTab::Reviewed).await.unwrap();
        let item = reviewed_items.iter().find(|i| i.key == key).unwrap();
        assert_eq!(item.state, PrReviewState::Reviewed);
        assert_eq!(
            item.last_error.as_ref().map(|e| e.message.as_str()),
            Some("Copilot timed out")
        );

        // Prior review in SQLite remains completely intact.
        let persisted = backend.get_review_result(&key).await.unwrap().unwrap();
        assert_eq!(persisted.commit_sha, "abc1234");
        assert_eq!(persisted.critiqued_comments.len(), 1);

        backend.dismiss_error(&key).await.unwrap();
        let after_dismiss = backend.list_prs(PrTab::Reviewed).await.unwrap();
        assert!(
            after_dismiss
                .iter()
                .find(|i| i.key == key)
                .unwrap()
                .last_error
                .is_none()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn post_comment_with_provider_sends_utf16_len_edited_flag_and_updates_db() {
        use crate::domain::{ExistingPrCommentThread, ParsedPrUrl, ParsedRemoteUrl};

        struct RecordingProvider {
            recorded: Arc<tokio::sync::Mutex<Vec<(String, PostPrCommentRequest)>>>,
        }

        #[async_trait]
        impl CodeReviewProvider for RecordingProvider {
            fn parse_pr_url(&self, _url: &str) -> Option<ParsedPrUrl> {
                None
            }
            fn parse_remote_url(&self, _remote_url: &str) -> Option<ParsedRemoteUrl> {
                None
            }
            async fn get_pr_details(&self, _: &str, _: Option<&str>) -> anyhow::Result<PrMetadata> {
                unreachable!()
            }
            async fn get_project_prs(&self, _: PrSearchType) -> anyhow::Result<Vec<PrMetadata>> {
                unreachable!()
            }
            async fn get_linked_tickets(&self, _: &str, _: Option<&str>) -> anyhow::Result<Vec<String>> {
                unreachable!()
            }
            async fn get_pr_comment_threads(
                &self,
                _: &str,
                _: Option<&str>,
            ) -> anyhow::Result<Vec<ExistingPrCommentThread>> {
                unreachable!()
            }
            async fn post_pr_comment(
                &self,
                pr_url_or_id: &str,
                request: &PostPrCommentRequest,
                _remote_url: Option<&str>,
            ) -> anyhow::Result<()> {
                self.recorded
                    .lock()
                    .await
                    .push((pr_url_or_id.to_string(), request.clone()));
                Ok(())
            }
        }

        let db = Arc::new(Database::open_in_memory().unwrap());
        let session_id = db
            .log_review_usage("42", 2, &CopilotUsage::default(), Utc::now().timestamp_millis())
            .unwrap();

        let key = PrKey::new(PrHostType::Azure, "api-core", "42");
        let mut review = sample_review(key.clone(), "42", "api-core", PrHostType::Azure);
        review.usage_session_id = Some(session_id);
        review.critiqued_comments = vec![
            ReviewComment {
                id: "critic-1".into(),
                comment_type: ReviewCommentType::Line,
                file: Some("src/auth.rs".into()),
                line: Some(10),
                context: Some(0),
                comment: "Check emoji".into(),
                phase: Some("Security".into()),
                phase_id: Some("010-sec.md".into()),
                code_lines: Some(vec![CodeContextLine {
                    line: 10,
                    text: "let ok = \"🚀\";".into(),
                    is_target: true,
                }]),
                posted: false,
                status: Some(ReviewCommentStatus::Approved),
                reason: None,
                thread_id: None,
                merged_from_indices: None,
            },
            ReviewComment {
                id: "critic-2".into(),
                comment_type: ReviewCommentType::Line,
                file: Some("src/auth.rs".into()),
                line: Some(20),
                context: Some(0),
                comment: "Original reply".into(),
                phase: Some("Security".into()),
                phase_id: Some("010-sec.md".into()),
                code_lines: None,
                posted: false,
                status: Some(ReviewCommentStatus::Reply),
                reason: None,
                thread_id: Some(777),
                merged_from_indices: None,
            },
        ];
        db.save_pr_review(&review).unwrap();

        let provider = RecordingProvider {
            recorded: Arc::new(tokio::sync::Mutex::new(Vec::new())),
        };
        let git = GitService::new();
        let settings = AppSettings::default();

        // 1. Unedited line comment computes UTF-16 length (14 for `let ok = "🚀";`)
        let after_first = post_comment_with_provider(
            &db,
            &settings,
            &git,
            &provider,
            &key,
            "critic-1",
            None,
        )
        .await
        .unwrap();
        assert!(after_first.critiqued_comments[0].posted);

        // 2. Edited reply forwards thread_id and sets edited = true
        let after_second = post_comment_with_provider(
            &db,
            &settings,
            &git,
            &provider,
            &key,
            "critic-2",
            Some(CommentPostEdit {
                text: Some("Edited reply text".into()),
                location: None,
            }),
        )
        .await
        .unwrap();
        assert!(after_second.critiqued_comments[1].posted);
        assert_eq!(after_second.critiqued_comments[1].comment, "Edited reply text");

        let calls = provider.recorded.lock().await;
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "42");
        assert_eq!(calls[0].1.line_length, Some(14));
        assert_eq!(calls[0].1.attribution, CommentAttribution::Generated);
        assert_eq!(calls[1].1.thread_id, Some(777));
        assert_eq!(calls[1].1.attribution, CommentAttribution::Assisted);
        assert_eq!(calls[1].1.comment, "Edited reply text");
    }

    #[tokio::test]
    async fn post_comment_with_provider_location_overrides_and_attribution_rules() {
        use crate::domain::{ExistingPrCommentThread, ParsedPrUrl, ParsedRemoteUrl};

        struct RecordingProvider {
            recorded: Arc<tokio::sync::Mutex<Vec<PostPrCommentRequest>>>,
        }

        #[async_trait]
        impl CodeReviewProvider for RecordingProvider {
            fn parse_pr_url(&self, _url: &str) -> Option<ParsedPrUrl> {
                None
            }
            fn parse_remote_url(&self, _remote_url: &str) -> Option<ParsedRemoteUrl> {
                None
            }
            async fn get_pr_details(&self, _: &str, _: Option<&str>) -> anyhow::Result<PrMetadata> {
                unreachable!()
            }
            async fn get_project_prs(&self, _: PrSearchType) -> anyhow::Result<Vec<PrMetadata>> {
                unreachable!()
            }
            async fn get_linked_tickets(&self, _: &str, _: Option<&str>) -> anyhow::Result<Vec<String>> {
                unreachable!()
            }
            async fn get_pr_comment_threads(
                &self,
                _: &str,
                _: Option<&str>,
            ) -> anyhow::Result<Vec<ExistingPrCommentThread>> {
                unreachable!()
            }
            async fn post_pr_comment(
                &self,
                _pr_url_or_id: &str,
                request: &PostPrCommentRequest,
                _remote_url: Option<&str>,
            ) -> anyhow::Result<()> {
                self.recorded.lock().await.push(request.clone());
                Ok(())
            }
        }

        let db = Arc::new(Database::open_in_memory().unwrap());
        let key = PrKey::new(PrHostType::Azure, "api-core", "99");
        let mut review = sample_review(key.clone(), "99", "api-core", PrHostType::Azure);
        review.critiqued_comments = vec![
            ReviewComment {
                id: "line-1".into(),
                comment_type: ReviewCommentType::Line,
                file: Some("src/lib.rs".into()),
                line: Some(10),
                context: Some(1),
                comment: "Original finding".into(),
                phase: Some("Core".into()),
                phase_id: Some("010.md".into()),
                code_lines: Some(vec![CodeContextLine {
                    line: 10,
                    text: "let old = 1;".into(),
                    is_target: true,
                }]),
                posted: false,
                status: Some(ReviewCommentStatus::Approved),
                reason: None,
                thread_id: None,
                merged_from_indices: None,
            },
            ReviewComment {
                id: "line-2".into(),
                comment_type: ReviewCommentType::Line,
                file: Some("src/lib.rs".into()),
                line: Some(20),
                context: Some(1),
                comment: "Move and edit".into(),
                phase: Some("Core".into()),
                phase_id: Some("010.md".into()),
                code_lines: None,
                posted: false,
                status: Some(ReviewCommentStatus::Approved),
                reason: None,
                thread_id: None,
                merged_from_indices: None,
            },
            ReviewComment {
                id: "line-3".into(),
                comment_type: ReviewCommentType::Line,
                file: Some("src/lib.rs".into()),
                line: Some(30),
                context: Some(1),
                comment: "Detach me".into(),
                phase: Some("Core".into()),
                phase_id: Some("010.md".into()),
                code_lines: Some(vec![CodeContextLine {
                    line: 30,
                    text: "fn detach() {}".into(),
                    is_target: true,
                }]),
                posted: false,
                status: Some(ReviewCommentStatus::Approved),
                reason: None,
                thread_id: None,
                merged_from_indices: None,
            },
            ReviewComment {
                id: "gen-1".into(),
                comment_type: ReviewCommentType::General,
                file: None,
                line: None,
                context: None,
                comment: "General note".into(),
                phase: Some("Core".into()),
                phase_id: Some("010.md".into()),
                code_lines: None,
                posted: false,
                status: Some(ReviewCommentStatus::Approved),
                reason: None,
                thread_id: None,
                merged_from_indices: None,
            },
            ReviewComment {
                id: "reply-1".into(),
                comment_type: ReviewCommentType::Line,
                file: Some("src/lib.rs".into()),
                line: Some(40),
                context: Some(1),
                comment: "Thread reply".into(),
                phase: Some("Core".into()),
                phase_id: Some("010.md".into()),
                code_lines: None,
                posted: false,
                status: Some(ReviewCommentStatus::Reply),
                reason: None,
                thread_id: Some(55),
                merged_from_indices: None,
            },
        ];
        db.save_pr_review(&review).unwrap();

        let provider = RecordingProvider {
            recorded: Arc::new(tokio::sync::Mutex::new(Vec::new())),
        };
        let git = GitService::new();
        let settings = AppSettings::default();

        // 1. Moving only the line keeps edited = false ("Generated with...")
        let moved_ctx = vec![CodeContextLine {
            line: 14,
            text: "let moved = \"🚀\";".into(),
            is_target: true,
        }];
        let after_move = post_comment_with_provider(
            &db,
            &settings,
            &git,
            &provider,
            &key,
            "line-1",
            Some(CommentPostEdit {
                text: Some("  Original finding  ".into()),
                location: Some(CommentLocationOverride::MoveLine {
                    line: 14,
                    code_lines: Some(moved_ctx.clone()),
                }),
            }),
        )
        .await
        .unwrap();
        assert_eq!(after_move.critiqued_comments[0].line, Some(14));
        assert_eq!(after_move.critiqued_comments[0].file.as_deref(), Some("src/lib.rs"));
        assert_eq!(after_move.critiqued_comments[0].code_lines.as_ref(), Some(&moved_ctx));

        // 2. Moving line AND editing text sets edited = true ("Assisted by...")
        post_comment_with_provider(
            &db,
            &settings,
            &git,
            &provider,
            &key,
            "line-2",
            Some(CommentPostEdit {
                text: Some("Updated wording".into()),
                location: Some(CommentLocationOverride::MoveLine {
                    line: 22,
                    code_lines: None,
                }),
            }),
        )
        .await
        .unwrap();

        // 3. Detaching with unchanged text sends General, clears file/line/line_length, edited = false
        let after_detach = post_comment_with_provider(
            &db,
            &settings,
            &git,
            &provider,
            &key,
            "line-3",
            Some(CommentPostEdit {
                text: Some("Detach me".into()),
                location: Some(CommentLocationOverride::DetachToGeneral),
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            after_detach.critiqued_comments[2].comment_type,
            ReviewCommentType::General
        );
        assert_eq!(after_detach.critiqued_comments[2].file, None);
        assert_eq!(after_detach.critiqued_comments[2].line, None);
        assert_eq!(after_detach.critiqued_comments[2].code_lines, None);

        // 4. Reject attaching a General comment to a line (must NOT call provider)
        assert!(
            post_comment_with_provider(
                &db,
                &settings,
                &git,
                &provider,
                &key,
                "gen-1",
                Some(CommentPostEdit {
                    text: None,
                    location: Some(CommentLocationOverride::MoveLine {
                        line: 5,
                        code_lines: None,
                    }),
                }),
            )
            .await
            .is_err()
        );

        // 5. Reject relocating or detaching a Reply comment (must NOT call provider)
        assert!(
            post_comment_with_provider(
                &db,
                &settings,
                &git,
                &provider,
                &key,
                "reply-1",
                Some(CommentPostEdit {
                    text: None,
                    location: Some(CommentLocationOverride::MoveLine {
                        line: 41,
                        code_lines: None,
                    }),
                }),
            )
            .await
            .is_err()
        );
        assert!(
            post_comment_with_provider(
                &db,
                &settings,
                &git,
                &provider,
                &key,
                "reply-1",
                Some(CommentPostEdit {
                    text: None,
                    location: Some(CommentLocationOverride::DetachToGeneral),
                }),
            )
            .await
            .is_err()
        );

        // 6. Reject line 0
        assert!(
            post_comment_with_provider(
                &db,
                &settings,
                &git,
                &provider,
                &key,
                "line-1",
                Some(CommentPostEdit {
                    text: None,
                    location: Some(CommentLocationOverride::MoveLine {
                        line: 0,
                        code_lines: None,
                    }),
                }),
            )
            .await
            .is_err()
        );

        let calls = provider.recorded.lock().await;
        assert_eq!(calls.len(), 3);

        // Call 0: line move only -> edited = false, UTF-16 len = 17 for `let moved = "🚀";`
        assert_eq!(calls[0].comment_type, ReviewCommentType::Line);
        assert_eq!(calls[0].file.as_deref(), Some("src/lib.rs"));
        assert_eq!(calls[0].line, Some(14));
        assert_eq!(calls[0].line_length, Some(17));
        assert_eq!(calls[0].attribution, CommentAttribution::Generated);

        // Call 1: line move + text edit -> Assisted
        assert_eq!(calls[1].comment_type, ReviewCommentType::Line);
        assert_eq!(calls[1].line, Some(22));
        assert_eq!(calls[1].attribution, CommentAttribution::Assisted);
        assert_eq!(calls[1].comment, "Updated wording");

        // Call 2: detach to general with unchanged text -> General, Generated
        assert_eq!(calls[2].comment_type, ReviewCommentType::General);
        assert_eq!(calls[2].file, None);
        assert_eq!(calls[2].line, None);
        assert_eq!(calls[2].line_length, None);
        assert_eq!(calls[2].attribution, CommentAttribution::Generated);
    }

    #[tokio::test]
    async fn active_tab_lists_and_deduplicates_active_pending_and_unviewed_reviews() {
        use crate::domain::PrErrorInfo;
        use crate::engine::scheduler::{JobExecutionContext, JobExecutionOutcome};

        struct SlowExecutor {
            gate: Arc<tokio::sync::Notify>,
        }

        #[async_trait]
        impl ReviewJobExecutor for SlowExecutor {
            async fn execute(&self, _ctx: JobExecutionContext) -> JobExecutionOutcome {
                self.gate.notified().await;
                JobExecutionOutcome::Failed {
                    error: PrErrorInfo {
                        message: "stopped".into(),
                        is_dirty_repo: false,
                        occurred_at: Utc::now(),
                    },
                }
            }
        }

        let dir = temp_dir("active-tab");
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

        let unviewed_key = PrKey::new(PrHostType::Azure, "api-core", "42");
        let unviewed_rev = sample_review(unviewed_key.clone(), "42", "api-core", PrHostType::Azure);
        db.save_pr_review(&unviewed_rev).unwrap();

        let viewed_key = PrKey::new(PrHostType::Azure, "api-core", "43");
        let mut viewed_rev = sample_review(viewed_key.clone(), "43", "api-core", PrHostType::Azure);
        viewed_rev.viewed_at = Some(Utc::now());
        db.save_pr_review(&viewed_rev).unwrap();

        let gate = Arc::new(tokio::sync::Notify::new());
        let backend = LiveBackend::with_executor(
            store,
            db,
            phases_dir,
            Arc::new(SlowExecutor { gate: gate.clone() }),
        )
        .unwrap();
        let mut settings = backend.get_settings().await.unwrap();
        settings.git_worktree_base_dir = Some(dir.join("worktrees"));
        backend
            .save_settings(settings, SecretUpdates::default())
            .await
            .unwrap();

        // Initially only the unviewed review is in Active
        let counts = backend.tab_counts().await.unwrap();
        assert_eq!(counts[&PrTab::Active], 1);
        let items = backend.list_prs(PrTab::Active).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].key, unviewed_key);

        // Enqueue re-review of unviewed PR #42: Active count stays 1 (deduplicated) and state is Reviewing/Pending
        backend
            .enqueue_review(
                unviewed_rev.metadata.clone(),
                ReviewJobConfig {
                    repo_path: dir.clone(),
                    enabled_phase_ids: vec!["010-security.md".into()],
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
        tokio::time::sleep(Duration::from_millis(30)).await;

        let counts_during = backend.tab_counts().await.unwrap();
        assert_eq!(counts_during[&PrTab::Active], 1);
        let items_during = backend.list_prs(PrTab::Active).await.unwrap();
        assert_eq!(items_during.len(), 1);
        assert_eq!(items_during[0].key, unviewed_key);
        assert!(matches!(
            items_during[0].state,
            PrReviewState::Reviewing | PrReviewState::Pending
        ));

        // Release executor and wait for job to settle back to Reviewed
        gate.notify_waiters();
        tokio::time::sleep(Duration::from_millis(40)).await;

        // Mark unviewed PR #42 as viewed -> Active tab becomes empty
        backend.mark_review_viewed(&unviewed_key).await.unwrap();
        let counts_after = backend.tab_counts().await.unwrap();
        assert_eq!(counts_after[&PrTab::Active], 0);
        assert!(backend.list_prs(PrTab::Active).await.unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn live_backend_detects_staleness_across_tabs_and_respects_timestamp_guard() {
        let dir = temp_dir("staleness");
        let phases_dir = dir.join("pr-reviewer");
        ensure_pr_reviewer_dirs(&phases_dir).unwrap();

        let store = Arc::new(SettingsStore::with_backend(
            dir.join("settings.json"),
            "stitch-review-test",
            Arc::new(MemorySecretBackend::new()),
        ));
        let db = Arc::new(Database::open_in_memory().unwrap());

        let key = PrKey::new(PrHostType::GitHub, "hello-world", "42");
        let mut review = sample_review(key.clone(), "42", "hello-world", PrHostType::GitHub);
        review.commit_sha = "abc1234".into();
        review.viewed_at = None; // Keep in Active tab too
        let reviewed_at = review.reviewed_at;
        db.save_pr_review(&review).unwrap();

        let backend = LiveBackend::with_components(store, db, phases_dir).unwrap();

        let make_remote = |head_sha: &str, merge_sha: Option<&str>| PrMetadata {
            id: "42".into(),
            title: "Fix auth".into(),
            description: "Updated".into(),
            source_branch: "fix".into(),
            target_branch: "main".into(),
            author: "Alice".into(),
            author_unique_name: "alice".into(),
            repository_name: "hello-world".into(),
            repository_id: Some("octocat/hello-world".into()),
            host_type: PrHostType::GitHub,
            url: Some("https://github.com/octocat/hello-world/pull/42".into()),
            head_commit_sha: Some(head_sha.into()),
            merge_commit_sha: merge_sha.map(ToString::to_string),
        };

        // 1. Stale remote commit with list_fetched_at >= reviewed_at -> stale across All, Assigned, Created, Reviewed, Active
        {
            let mut cache = backend.remote_prs.write().await;
            let pr = make_remote("def5678", Some("merge999"));
            cache.all = vec![pr.clone()];
            cache.assigned = vec![pr.clone()];
            cache.created = vec![pr];
            cache.list_fetched_at = Some(reviewed_at + ChronoDuration::seconds(5));
        }
        let stale_counts = backend.tab_counts().await.unwrap();
        for tab in [
            PrTab::All,
            PrTab::Assigned,
            PrTab::Created,
            PrTab::Reviewed,
            PrTab::Active,
        ] {
            let items = backend.list_prs(tab).await.unwrap();
            assert_eq!(stale_counts[&tab], items.len(), "tab_counts mismatch for {tab:?}");
            let item = items.iter().find(|i| i.key == key).unwrap();
            assert!(item.is_stale, "expected stale in {tab:?}");
            assert_eq!(item.reviewed_commit_sha.as_deref(), Some("abc1234"));
        }

        // 2. Matching head SHA -> not stale; hidden from Assigned/Created, visible in All/Reviewed
        {
            let mut cache = backend.remote_prs.write().await;
            let pr = make_remote("abc1234", Some("merge999"));
            cache.all = vec![pr.clone()];
            cache.assigned = vec![pr.clone()];
            cache.created = vec![pr];
        }
        assert!(!backend.list_prs(PrTab::All).await.unwrap()[0].is_stale);
        assert!(backend.list_prs(PrTab::Assigned).await.unwrap().is_empty());
        assert!(backend.list_prs(PrTab::Created).await.unwrap().is_empty());
        let non_stale_counts = backend.tab_counts().await.unwrap();
        assert_eq!(non_stale_counts[&PrTab::Assigned], 0);
        assert_eq!(non_stale_counts[&PrTab::Created], 0);
        assert_eq!(non_stale_counts[&PrTab::All], 1);
        assert_eq!(non_stale_counts[&PrTab::Reviewed], 1);

        // 3. Legacy merge SHA match -> not stale; hidden from Assigned/Created
        {
            let mut cache = backend.remote_prs.write().await;
            let pr = make_remote("other_head", Some("abc1234"));
            cache.all = vec![pr.clone()];
            cache.assigned = vec![pr.clone()];
            cache.created = vec![pr];
        }
        assert!(!backend.list_prs(PrTab::All).await.unwrap()[0].is_stale);
        assert!(backend.list_prs(PrTab::Assigned).await.unwrap().is_empty());
        assert!(backend.list_prs(PrTab::Created).await.unwrap().is_empty());

        // 4. Timestamp guard: remote list fetched BEFORE reviewed_at -> NOT stale even if SHAs differ
        {
            let mut cache = backend.remote_prs.write().await;
            let pr = make_remote("older_sha", None);
            cache.all = vec![pr.clone()];
            cache.assigned = vec![pr.clone()];
            cache.created = vec![pr];
            cache.list_fetched_at = Some(reviewed_at - ChronoDuration::seconds(10));
        }
        let guarded = backend.list_prs(PrTab::Reviewed).await.unwrap();
        assert!(!guarded[0].is_stale);
        assert!(backend.list_prs(PrTab::Assigned).await.unwrap().is_empty());
        assert!(backend.list_prs(PrTab::Created).await.unwrap().is_empty());
        let guarded_counts = backend.tab_counts().await.unwrap();
        assert_eq!(guarded_counts[&PrTab::Assigned], 0);
        assert_eq!(guarded_counts[&PrTab::Created], 0);

        // 5. apply_overlay clears is_stale while Pending or Reviewing
        let mut item = PrListItem {
            key: key.clone(),
            metadata: make_remote("def5678", None),
            state: PrReviewState::Reviewed,
            queue_position: None,
            active_status_snippet: None,
            last_error: None,
            comment_count: Some(1),
            posted_count: Some(0),
            reviewed_at: Some(reviewed_at),
            viewed_at: None,
            reviewed_commit_sha: Some("abc1234".into()),
            is_stale: true,
            is_finished: false,
            is_hidden: false,
            manual_draft_count: 0,
            agent_context_count: 0,
            flag_count: 0,
            finished_file_count: 0,
            total_file_count: 0,
        };
        let mut overlay = SchedulerOverlay::default();
        overlay.active.insert(key.clone(), Some("Running...".into()));
        apply_overlay(&mut item, &overlay);
        assert_eq!(item.state, PrReviewState::Reviewing);
        assert!(!item.is_stale);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn non_stale_reviewed_pr_reappears_in_assigned_and_created_when_rereview_is_active() {
        use crate::domain::PrErrorInfo;
        use crate::engine::scheduler::{JobExecutionContext, JobExecutionOutcome};

        struct BlockingExecutor {
            gate: Arc<tokio::sync::Notify>,
        }

        #[async_trait]
        impl ReviewJobExecutor for BlockingExecutor {
            async fn execute(&self, _ctx: JobExecutionContext) -> JobExecutionOutcome {
                self.gate.notified().await;
                JobExecutionOutcome::Failed {
                    error: PrErrorInfo {
                        message: "cancelled".into(),
                        is_dirty_repo: false,
                        occurred_at: Utc::now(),
                    },
                }
            }
        }

        let dir = temp_dir("rereview-visibility");
        let phases_dir = dir.join("pr-reviewer");
        ensure_pr_reviewer_dirs(&phases_dir).unwrap();
        std::fs::write(
            phases_dir.join("phases").join("010-security.md"),
            "---\ntitle: Security Audit\n---\nCheck auth.",
        )
        .unwrap();

        let store = Arc::new(SettingsStore::with_backend(
            dir.join("settings.json"),
            "stitch-review-test",
            Arc::new(MemorySecretBackend::new()),
        ));
        let db = Arc::new(Database::open_in_memory().unwrap());

        let key = PrKey::new(PrHostType::GitHub, "hello-world", "42");
        let mut review = sample_review(key.clone(), "42", "hello-world", PrHostType::GitHub);
        review.commit_sha = "abc1234".into();
        review.metadata.head_commit_sha = Some("abc1234".into());
        review.viewed_at = Some(Utc::now());
        db.save_pr_review(&review).unwrap();

        let gate = Arc::new(tokio::sync::Notify::new());
        let backend = LiveBackend::with_executor(
            store,
            db,
            phases_dir,
            Arc::new(BlockingExecutor { gate: gate.clone() }),
        )
        .unwrap();
        let mut settings = backend.get_settings().await.unwrap();
        settings.git_worktree_base_dir = Some(dir.join("worktrees"));
        backend
            .save_settings(settings, SecretUpdates::default())
            .await
            .unwrap();

        {
            let mut cache = backend.remote_prs.write().await;
            let pr = review.metadata.clone();
            cache.assigned = vec![pr.clone()];
            cache.created = vec![pr.clone()];
            cache.all = vec![pr];
            cache.list_fetched_at = Some(review.reviewed_at + ChronoDuration::seconds(5));
        }

        // Non-stale reviewed PR is hidden from Assigned & Created before re-review
        assert!(backend.list_prs(PrTab::Assigned).await.unwrap().is_empty());
        assert!(backend.list_prs(PrTab::Created).await.unwrap().is_empty());
        let counts_before = backend.tab_counts().await.unwrap();
        assert_eq!(counts_before[&PrTab::Assigned], 0);
        assert_eq!(counts_before[&PrTab::Created], 0);

        // Enqueue re-review -> PR becomes Reviewing/Pending and reappears in Assigned & Created
        backend
            .enqueue_review(
                review.metadata.clone(),
                ReviewJobConfig {
                    repo_path: dir.clone(),
                    enabled_phase_ids: vec!["010-security.md".into()],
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
        tokio::time::sleep(Duration::from_millis(30)).await;

        let assigned_during = backend.list_prs(PrTab::Assigned).await.unwrap();
        let created_during = backend.list_prs(PrTab::Created).await.unwrap();
        assert_eq!(assigned_during.len(), 1);
        assert_eq!(created_during.len(), 1);
        assert!(matches!(
            assigned_during[0].state,
            PrReviewState::Reviewing | PrReviewState::Pending
        ));
        let counts_during = backend.tab_counts().await.unwrap();
        assert_eq!(counts_during[&PrTab::Assigned], 1);
        assert_eq!(counts_during[&PrTab::Created], 1);

        gate.notify_waiters();
        tokio::time::sleep(Duration::from_millis(40)).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn live_backend_hides_globally_rejects_in_progress_and_unhides_on_enqueue() {
        use crate::domain::PrErrorInfo;
        use crate::engine::scheduler::{JobExecutionContext, JobExecutionOutcome};

        struct BlockingExecutor {
            gate: Arc<tokio::sync::Notify>,
        }

        #[async_trait]
        impl ReviewJobExecutor for BlockingExecutor {
            async fn execute(&self, _ctx: JobExecutionContext) -> JobExecutionOutcome {
                self.gate.notified().await;
                JobExecutionOutcome::Failed {
                    error: PrErrorInfo {
                        message: "cancelled".into(),
                        is_dirty_repo: false,
                        occurred_at: Utc::now(),
                    },
                }
            }
        }

        let dir = temp_dir("hide-global");
        let phases_dir = dir.join("pr-reviewer");
        ensure_pr_reviewer_dirs(&phases_dir).unwrap();
        std::fs::write(
            phases_dir.join("phases").join("010-security.md"),
            "---\ntitle: Security Audit\n---\nCheck auth.",
        )
        .unwrap();

        let store = Arc::new(SettingsStore::with_backend(
            dir.join("settings.json"),
            "stitch-review-test",
            Arc::new(MemorySecretBackend::new()),
        ));
        let db = Arc::new(Database::open_in_memory().unwrap());

        let reviewed_key = PrKey::new(PrHostType::GitHub, "hello-world", "42");
        let mut review = sample_review(
            reviewed_key.clone(),
            "42",
            "hello-world",
            PrHostType::GitHub,
        );
        review.commit_sha = "abc1234".into();
        review.metadata.head_commit_sha = Some("def5678".into()); // Stale so it's in Assigned/Created too
        review.viewed_at = None; // Unviewed so it's in Active too
        db.save_pr_review(&review).unwrap();

        let ready_key = PrKey::new(PrHostType::GitHub, "hello-world", "99");
        let ready_pr = PrMetadata {
            id: "99".into(),
            title: "Ready PR".into(),
            description: "Ready".into(),
            source_branch: "feat".into(),
            target_branch: "main".into(),
            author: "Bob".into(),
            author_unique_name: "bob".into(),
            repository_name: "hello-world".into(),
            repository_id: Some("octocat/hello-world".into()),
            host_type: PrHostType::GitHub,
            url: Some("https://github.com/octocat/hello-world/pull/99".into()),
            head_commit_sha: Some("111222".into()),
            merge_commit_sha: None,
        };

        let gate = Arc::new(tokio::sync::Notify::new());
        let backend = LiveBackend::with_executor(
            store,
            db,
            phases_dir,
            Arc::new(BlockingExecutor { gate: gate.clone() }),
        )
        .unwrap();
        let mut settings = backend.get_settings().await.unwrap();
        settings.git_worktree_base_dir = Some(dir.join("worktrees"));
        backend
            .save_settings(settings, SecretUpdates::default())
            .await
            .unwrap();

        {
            let mut cache = backend.remote_prs.write().await;
            cache.assigned = vec![review.metadata.clone(), ready_pr.clone()];
            cache.created = vec![review.metadata.clone(), ready_pr.clone()];
            cache.all = vec![review.metadata.clone(), ready_pr.clone()];
            cache.list_fetched_at = Some(review.reviewed_at + ChronoDuration::seconds(5));
        }

        // Hide reviewed_key globally -> excluded from tab_counts, marked is_hidden across all tabs
        backend.set_pr_hidden(&reviewed_key, true).await.unwrap();
        let counts = backend.tab_counts().await.unwrap();
        assert_eq!(counts[&PrTab::Active], 0);
        assert_eq!(counts[&PrTab::Reviewed], 0);
        assert_eq!(counts[&PrTab::Assigned], 1);
        assert_eq!(counts[&PrTab::Created], 1);
        assert_eq!(counts[&PrTab::All], 1);

        for tab in PrTab::ALL {
            let items = backend.list_prs(tab).await.unwrap();
            let visible_count = items.iter().filter(|i| !i.is_hidden).count();
            assert_eq!(counts[&tab], visible_count, "mismatch for {tab:?}");
            let hidden_item = items.iter().find(|i| i.key == reviewed_key).unwrap();
            assert!(hidden_item.is_hidden, "expected hidden in {tab:?}");
        }

        // Enqueuing a review on hidden ready_key automatically unhides it, and hiding in-progress fails
        backend.set_pr_hidden(&ready_key, true).await.unwrap();
        assert_eq!(backend.tab_counts().await.unwrap()[&PrTab::All], 0);

        backend
            .enqueue_review(
                ready_pr,
                ReviewJobConfig {
                    repo_path: dir.clone(),
                    enabled_phase_ids: vec!["010-security.md".into()],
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
        tokio::time::sleep(Duration::from_millis(30)).await;

        let all_during = backend.list_prs(PrTab::All).await.unwrap();
        let ready_during = all_during.iter().find(|i| i.key == ready_key).unwrap();
        assert!(!ready_during.is_hidden);
        assert!(matches!(
            ready_during.state,
            PrReviewState::Reviewing | PrReviewState::Pending
        ));
        assert!(backend.set_pr_hidden(&ready_key, true).await.is_err());

        gate.notify_waiters();
        tokio::time::sleep(Duration::from_millis(40)).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn auto_review_baselines_first_refresh_and_filters_modes_and_seen_prs() {
        use crate::engine::scheduler::{JobExecutionContext, JobExecutionOutcome};

        fn make_pr(repo: &str, id: &str, title: &str) -> PrMetadata {
            PrMetadata {
                id: id.into(),
                title: title.into(),
                repository_name: repo.into(),
                host_type: PrHostType::Azure,
                ..Default::default()
            }
        }

        type EnqueuedRecord = (String, Vec<String>, bool);

        struct CaptureExecutor {
            gate: Arc<tokio::sync::Notify>,
            enqueued: Arc<tokio::sync::Mutex<Vec<EnqueuedRecord>>>,
        }

        #[async_trait]
        impl ReviewJobExecutor for CaptureExecutor {
            async fn execute(&self, ctx: JobExecutionContext) -> JobExecutionOutcome {
                self.enqueued.lock().await.push((
                    ctx.pr.id.clone(),
                    ctx.config.enabled_phase_ids.clone(),
                    ctx.config.is_auto,
                ));
                self.gate.notified().await;
                JobExecutionOutcome::Cancelled {
                    message: "cancelled in test".into(),
                }
            }
        }

        let dir = temp_dir("auto-review");
        let phases_dir = dir.join("phases-root");
        let phases_sub = phases_dir.join("phases");
        let repo_dir = dir.join("my-repo");
        let worktree_dir = dir.join("worktrees");
        std::fs::create_dir_all(&phases_sub).unwrap();
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(&worktree_dir).unwrap();

        std::fs::write(
            phases_sub.join("010-all.md"),
            "---\ntitle: All\n---\nBody",
        )
        .unwrap();
        std::fs::write(
            phases_sub.join("020-auto.md"),
            "---\ntitle: Auto\nmode: auto\n---\nBody",
        )
        .unwrap();
        std::fs::write(
            phases_sub.join("030-manual.md"),
            "---\ntitle: Manual\nmode: manual\n---\nBody",
        )
        .unwrap();

        let store = Arc::new(SettingsStore::with_backend(
            dir.join("settings.json"),
            "test-svc",
            Arc::new(MemorySecretBackend::default()),
        ));
        let mut settings = AppSettings {
            auto_review_enabled: false,
            git_worktree_base_dir: Some(worktree_dir.clone()),
            ..Default::default()
        };
        settings
            .repo_paths
            .insert("my-repo".into(), repo_dir.clone());
        store
            .save_with_secrets(settings.clone(), SecretUpdates::default())
            .unwrap();

        let db = Arc::new(Database::open_in_memory().unwrap());
        let reviewed_pr = make_pr("my-repo", "100", "Already Reviewed");
        let reviewed_key = PrKey::from_metadata(&reviewed_pr);
        let reviewed_record = PersistedPrReview {
            key: reviewed_key.clone(),
            metadata: reviewed_pr.clone(),
            commit_sha: "old-sha".into(),
            diff_files: vec![],
            phase_progress: vec![],
            raw_comments: vec![],
            critiqued_comments: vec![],
            dismissed_ids: HashSet::new(),
            usage: Default::default(),
            usage_session_id: None,
            critic_ran: false,
            reviewed_at: Utc::now(),
            viewed_at: None,
            finished_at: None,
        };
        db.save_pr_review(&reviewed_record).unwrap();

        let hidden_pr = make_pr("my-repo", "101", "Hidden PR");
        db.set_pr_hidden(&PrKey::from_metadata(&hidden_pr), true)
            .unwrap();

        let gate = Arc::new(tokio::sync::Notify::new());
        let enqueued = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let backend = LiveBackend::with_executor(
            store.clone(),
            db,
            phases_dir,
            Arc::new(CaptureExecutor {
                gate: gate.clone(),
                enqueued: enqueued.clone(),
            }),
        )
        .unwrap();

        let baseline_pr = make_pr("my-repo", "10", "Baseline PR");
        // 1. First refresh seeds baseline; nothing is queued even if enabled later.
        backend
            .process_assigned_prs_for_auto_review(std::slice::from_ref(&baseline_pr), &HashMap::new())
            .await;
        assert!(enqueued.lock().await.is_empty());

        // Enable auto-review and process a PR seen while disabled -> still not queued.
        let seen_while_off = make_pr("my-repo", "11", "Seen While Off");
        backend
            .process_assigned_prs_for_auto_review(
                &[baseline_pr.clone(), seen_while_off.clone()],
                &HashMap::new(),
            )
            .await;
        settings.auto_review_enabled = true;
        backend
            .save_settings(settings.clone(), SecretUpdates::default())
            .await
            .unwrap();

        let mut reviewed_map = HashMap::new();
        reviewed_map.insert(reviewed_key, reviewed_record);

        let new_match = make_pr("my-repo", "200", "New Matching PR");
        let new_unknown_repo = make_pr("unknown-repo", "201", "Unknown Repo PR");
        backend
            .process_assigned_prs_for_auto_review(
                &[
                    baseline_pr.clone(),
                    seen_while_off.clone(),
                    reviewed_pr,
                    hidden_pr,
                    new_unknown_repo.clone(),
                    new_match.clone(),
                ],
                &reviewed_map,
            )
            .await;

        tokio::time::sleep(Duration::from_millis(40)).await;
        {
            let recorded = enqueued.lock().await;
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].0, "200");
            assert_eq!(recorded[0].1, vec!["010-all.md", "020-auto.md"]);
            assert!(recorded[0].2);
        }

        // Cancel PR 200 and re-process -> seen set prevents automatic retry.
        backend
            .cancel_review(&PrKey::from_metadata(&new_match))
            .await
            .unwrap();
        gate.notify_waiters();
        tokio::time::sleep(Duration::from_millis(30)).await;

        backend
            .process_assigned_prs_for_auto_review(
                &[baseline_pr, seen_while_off, new_unknown_repo, new_match],
                &reviewed_map,
            )
            .await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(enqueued.lock().await.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn finished_review_hidden_from_reviewed_until_stale_and_restored_on_unfinish() {
        let dir = temp_dir("finished");
        let phases_dir = dir.join("pr-reviewer");
        ensure_pr_reviewer_dirs(&phases_dir).unwrap();
        let store = Arc::new(SettingsStore::with_backend(
            dir.join("settings.json"),
            "stitch-review-test",
            Arc::new(MemorySecretBackend::new()),
        ));
        let db = Arc::new(Database::open_in_memory().unwrap());

        let key = PrKey::new(PrHostType::Azure, "my-repo", "501");
        let mut review = sample_review(key.clone(), "501", "my-repo", PrHostType::Azure);
        review.commit_sha = "sha-old".into();
        review.metadata.head_commit_sha = Some("sha-old".into());
        review.viewed_at = None;
        db.save_pr_review(&review).unwrap();

        let backend = LiveBackend::with_components(store, db, phases_dir).unwrap();
        {
            let mut cache = backend.remote_prs.write().await;
            cache.all.push(review.metadata.clone());
            cache.list_fetched_at = Some(Utc::now() + chrono::Duration::seconds(5));
        }

        assert_eq!(backend.tab_counts().await.unwrap()[&PrTab::Reviewed], 1);
        assert_eq!(backend.tab_counts().await.unwrap()[&PrTab::Active], 1);

        // Mark finished -> hidden from Reviewed and Active, still visible in All as Finished
        let finished = backend
            .set_review_finished(&key, true)
            .await
            .unwrap()
            .unwrap();
        assert!(finished.finished_at.is_some());
        assert!(finished.viewed_at.is_some());

        let counts = backend.tab_counts().await.unwrap();
        assert_eq!(counts[&PrTab::Reviewed], 0);
        assert_eq!(counts[&PrTab::Active], 0);
        assert_eq!(counts[&PrTab::All], 1);
        assert!(backend.list_prs(PrTab::Reviewed).await.unwrap().is_empty());

        let all_items = backend.list_prs(PrTab::All).await.unwrap();
        assert_eq!(all_items.len(), 1);
        assert!(all_items[0].is_finished);
        assert!(!all_items[0].is_stale);

        // Remote pushes new commit -> staleness takes precedence over finished
        {
            let mut cache = backend.remote_prs.write().await;
            cache.all[0].head_commit_sha = Some("sha-new".into());
            cache.list_fetched_at = Some(Utc::now() + chrono::Duration::seconds(10));
        }
        let stale_counts = backend.tab_counts().await.unwrap();
        assert_eq!(stale_counts[&PrTab::Reviewed], 1);
        let reviewed_stale = backend.list_prs(PrTab::Reviewed).await.unwrap();
        assert_eq!(reviewed_stale.len(), 1);
        assert!(reviewed_stale[0].is_stale);
        assert!(!reviewed_stale[0].is_finished);

        let all_stale = backend.list_prs(PrTab::All).await.unwrap();
        assert!(all_stale[0].is_stale);
        assert!(!all_stale[0].is_finished);

        // Back to matching commit & unfinish -> visible in Reviewed and not finished
        {
            let mut cache = backend.remote_prs.write().await;
            cache.all[0].head_commit_sha = Some("sha-old".into());
        }
        let unfinished = backend
            .set_review_finished(&key, false)
            .await
            .unwrap()
            .unwrap();
        assert!(unfinished.finished_at.is_none());
        assert_eq!(backend.tab_counts().await.unwrap()[&PrTab::Reviewed], 1);
        let all_unfinished = backend.list_prs(PrTab::All).await.unwrap();
        assert!(!all_unfinished[0].is_finished);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn auto_review_skips_conflicting_repo_in_base_dir() {
        let dir = temp_dir("auto_review_conflict");
        let base_dir = dir.join("repos");
        let conflict_dir = base_dir.join("widget");
        std::fs::create_dir_all(&conflict_dir).unwrap();
        // Make conflict_dir a non-git folder so it triggers NameConflict(NotAGitRepo)

        let store = Arc::new(SettingsStore::with_backend(
            dir.join("settings.json"),
            "stitch-review-test",
            Arc::new(MemorySecretBackend::new()),
        ));
        let settings = AppSettings {
            auto_review_enabled: true,
            git_worktree_base_dir: Some(dir.join("wt")),
            default_repos_dir: Some(base_dir),
            ..Default::default()
        };

        let db = Arc::new(Database::open_in_memory().unwrap());
        let phases_dir = dir.join("pr-reviewer");
        std::fs::create_dir_all(phases_dir.join("phases")).unwrap();
        std::fs::write(
            phases_dir.join("phases/010-check.md"),
            "---\ntitle: Check\n---\nCheck things.\n",
        )
        .unwrap();

        let backend = LiveBackend::with_components(store, db, phases_dir).unwrap();
        backend
            .save_settings(settings, SecretUpdates::default())
            .await
            .unwrap();

        let pr_initial = PrMetadata {
            id: "1".into(),
            title: "Initial".into(),
            repository_name: "other".into(),
            host_type: PrHostType::GitHub,
            url: Some("https://github.com/acme/other/pull/1".into()),
            ..Default::default()
        };
        let pr_conflict = PrMetadata {
            id: "2".into(),
            title: "Conflicting repo".into(),
            repository_name: "widget".into(),
            host_type: PrHostType::GitHub,
            url: Some("https://github.com/acme/widget/pull/2".into()),
            ..Default::default()
        };

        // First call initializes assigned tracker; second call evaluates pr_conflict as newly assigned
        backend
            .process_assigned_prs_for_auto_review(std::slice::from_ref(&pr_initial), &HashMap::new())
            .await;
        backend
            .process_assigned_prs_for_auto_review(&[pr_initial, pr_conflict], &HashMap::new())
            .await;

        let overlay = backend.scheduler.snapshot_overlays().await;
        assert!(overlay.active.is_empty());
        assert!(overlay.pending.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
