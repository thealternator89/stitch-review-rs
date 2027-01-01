use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use chrono::Utc;
use tokio::runtime::Handle;
use tokio::sync::{Mutex, Notify, broadcast, mpsc, watch};

use crate::backend::{BackendEvent, WorkerPoolStatus};
use crate::domain::{
    AppSettings, PhaseProgress, PhaseRunStatus, PrDiffFile, PrErrorInfo, PrKey, PrMetadata,
    ReviewJobConfig, ReviewProgressSnapshot,
};
use crate::engine::session_pool::SessionPool;
use crate::infrastructure::notifications::NotificationService;
use crate::infrastructure::sleep_guard::SleepGuardManager;

#[derive(Debug, Clone)]
pub enum JobProgressUpdate {
    StatusSnippet(String),
    CheckoutReady {
        commit_sha: String,
        diff_files: Vec<PrDiffFile>,
    },
    PhaseSkipped {
        phase_id: String,
        reason: String,
    },
    PhaseStarted {
        phase_id: String,
    },
    PhaseStatus {
        phase_id: String,
        status: String,
    },
    PhaseCommentAdded {
        phase_id: String,
    },
    PhaseCompleted {
        phase_id: String,
        comment_count: usize,
    },
    CriticStarted,
    CriticStatus(String),
    CriticCompleted {
        status_text: Option<String>,
    },
}

pub struct JobExecutionContext {
    pub job_id: String,
    pub pr_key: PrKey,
    pub pr: PrMetadata,
    pub config: ReviewJobConfig,
    pub settings: AppSettings,
    pub effective_per_pr_parallelism: usize,
    pub session_pool: Arc<SessionPool>,
    pub cancel_rx: watch::Receiver<bool>,
    pub progress_tx: mpsc::UnboundedSender<JobProgressUpdate>,
}

pub enum JobExecutionOutcome {
    Completed {
        active_comment_count: usize,
    },
    Failed {
        error: PrErrorInfo,
    },
    Cancelled {
        message: String,
    },
}

#[async_trait]
pub trait ReviewJobExecutor: Send + Sync {
    async fn execute(&self, ctx: JobExecutionContext) -> JobExecutionOutcome;
}

#[derive(Debug, Clone)]
pub struct ActiveOverlayItem {
    pub pr: PrMetadata,
    #[allow(dead_code)]
    pub status_snippet: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PendingOverlayItem {
    pub pr: PrMetadata,
    #[allow(dead_code)]
    pub queue_position: usize,
    #[allow(dead_code)]
    pub status_snippet: String,
}

#[derive(Debug, Clone, Default)]
pub struct SchedulerOverlay {
    pub active: HashMap<PrKey, Option<String>>,
    pub pending: HashMap<PrKey, (usize, String)>,
    pub active_jobs: Vec<(PrKey, ActiveOverlayItem)>,
    pub pending_jobs: Vec<(PrKey, PendingOverlayItem)>,
    pub errors: HashMap<PrKey, PrErrorInfo>,
}

struct QueuedJob {
    job_id: String,
    pr_key: PrKey,
    pr: PrMetadata,
    config: ReviewJobConfig,
    settings: AppSettings,
    cancel_tx: watch::Sender<bool>,
    cancel_rx: watch::Receiver<bool>,
    snapshot: ReviewProgressSnapshot,
}

struct ActiveJob {
    pr: PrMetadata,
    cancel_tx: watch::Sender<bool>,
    status_snippet: Option<String>,
    snapshot: ReviewProgressSnapshot,
}

#[derive(Default)]
struct SchedulerState {
    pending_queue: VecDeque<QueuedJob>,
    active_jobs: HashMap<PrKey, ActiveJob>,
    errors: HashMap<PrKey, PrErrorInfo>,
    completed_snapshots: HashMap<PrKey, ReviewProgressSnapshot>,
    next_job_seq: u64,
    last_emitted_worker_status: Option<WorkerPoolStatus>,
}

struct SchedulerInner {
    state: Mutex<SchedulerState>,
    session_pool: Arc<SessionPool>,
    sleep_guard: SleepGuardManager,
    notifications: NotificationService,
    executor: Arc<dyn ReviewJobExecutor>,
    events_tx: broadcast::Sender<BackendEvent>,
    runtime_handle: Handle,
    wake_notify: Arc<Notify>,
    shutdown: AtomicBool,
}

impl SchedulerInner {
    fn emit(&self, event: BackendEvent) {
        let _ = self.events_tx.send(event);
    }

    fn compute_worker_status_locked(&self, state: &SchedulerState) -> WorkerPoolStatus {
        let (active_sessions, max_sessions) = self.session_pool.snapshot();
        WorkerPoolStatus {
            active_sessions,
            max_sessions,
            active_jobs: state.active_jobs.len(),
            queued_jobs: state.pending_queue.len(),
        }
    }

    fn emit_worker_status_if_changed_locked(&self, state: &mut SchedulerState) {
        let current = self.compute_worker_status_locked(state);
        if state.last_emitted_worker_status != Some(current) {
            state.last_emitted_worker_status = Some(current);
            self.emit(BackendEvent::WorkerPoolChanged(current));
        }
    }

    async fn apply_progress_update(&self, pr_key: &PrKey, update: JobProgressUpdate) {
        let maybe_snapshot = {
            let mut state = self.state.lock().await;
            let Some(job) = state.active_jobs.get_mut(pr_key) else {
                return;
            };
            let mut list_snippet_changed = false;

            match update {
                JobProgressUpdate::StatusSnippet(snippet) => {
                    job.status_snippet = Some(snippet);
                    list_snippet_changed = true;
                }
                JobProgressUpdate::CheckoutReady {
                    commit_sha,
                    diff_files,
                } => {
                    job.snapshot.commit_sha = Some(commit_sha);
                    job.snapshot.diff_files = diff_files;
                    job.status_snippet = Some("Running review phases...".to_string());
                    list_snippet_changed = true;
                }
                JobProgressUpdate::PhaseSkipped { phase_id, reason } => {
                    if let Some(p) = job.snapshot.phases.iter_mut().find(|p| p.id == phase_id) {
                        p.status = PhaseRunStatus::Skipped;
                        p.status_text = None;
                        p.reason = Some(reason);
                    }
                }
                JobProgressUpdate::PhaseStarted { phase_id } => {
                    if let Some(p) = job.snapshot.phases.iter_mut().find(|p| p.id == phase_id) {
                        p.status = PhaseRunStatus::Running;
                        p.status_text = Some("Starting...".to_string());
                        job.status_snippet = Some(format!("{}: Starting...", p.title));
                        list_snippet_changed = true;
                    }
                }
                JobProgressUpdate::PhaseStatus { phase_id, status } => {
                    if let Some(p) = job.snapshot.phases.iter_mut().find(|p| p.id == phase_id) {
                        p.status_text = Some(status.clone());
                        job.status_snippet = Some(format!("{}: {status}", p.title));
                        list_snippet_changed = true;
                    }
                }
                JobProgressUpdate::PhaseCommentAdded { phase_id } => {
                    if let Some(p) = job.snapshot.phases.iter_mut().find(|p| p.id == phase_id) {
                        p.comment_count += 1;
                    }
                }
                JobProgressUpdate::PhaseCompleted {
                    phase_id,
                    comment_count,
                } => {
                    if let Some(p) = job.snapshot.phases.iter_mut().find(|p| p.id == phase_id) {
                        p.status = PhaseRunStatus::Completed;
                        p.status_text = None;
                        p.comment_count = comment_count;
                    }
                }
                JobProgressUpdate::CriticStarted => {
                    job.snapshot.critic_status = Some(PhaseRunStatus::Running);
                    job.snapshot.critic_status_text =
                        Some("Evaluating draft comments...".to_string());
                    job.status_snippet = Some("AI Critic: Evaluating draft comments...".to_string());
                    list_snippet_changed = true;
                }
                JobProgressUpdate::CriticStatus(status) => {
                    job.snapshot.critic_status = Some(PhaseRunStatus::Running);
                    job.snapshot.critic_status_text = Some(status.clone());
                    job.status_snippet = Some(format!("AI Critic: {status}"));
                    list_snippet_changed = true;
                }
                JobProgressUpdate::CriticCompleted { status_text } => {
                    job.snapshot.critic_status = Some(PhaseRunStatus::Completed);
                    job.snapshot.critic_status_text = status_text;
                }
            }

            let snap = job.snapshot.clone();
            if list_snippet_changed {
                self.emit(BackendEvent::PrListChanged);
            }
            snap
        };

        self.emit(BackendEvent::ReviewProgressUpdated(maybe_snapshot));
    }

    async fn finalize_job(&self, pr_key: PrKey, outcome: JobExecutionOutcome) {
        let mut completed_info: Option<(PrMetadata, usize, ReviewProgressSnapshot)> = None;
        let mut failed_info: Option<(PrMetadata, PrErrorInfo)> = None;
        let mut cancelled_error: Option<PrErrorInfo> = None;

        {
            let mut state = self.state.lock().await;
            let Some(mut active) = state.active_jobs.remove(&pr_key) else {
                return;
            };

            match outcome {
                JobExecutionOutcome::Completed {
                    active_comment_count,
                    ..
                } => {
                    for p in &mut active.snapshot.phases {
                        if matches!(p.status, PhaseRunStatus::Pending | PhaseRunStatus::Running) {
                            p.status = PhaseRunStatus::Completed;
                            p.status_text = None;
                        }
                    }
                    if active.snapshot.critic_status.is_some() {
                        active.snapshot.critic_status = Some(PhaseRunStatus::Completed);
                    }
                    state.errors.remove(&pr_key);
                    state
                        .completed_snapshots
                        .insert(pr_key.clone(), active.snapshot.clone());
                    completed_info = Some((active.pr, active_comment_count, active.snapshot));
                }
                JobExecutionOutcome::Failed { error } => {
                    state.errors.insert(pr_key.clone(), error.clone());
                    failed_info = Some((active.pr, error));
                }
                JobExecutionOutcome::Cancelled { message } => {
                    let error = PrErrorInfo {
                        message,
                        is_dirty_repo: false,
                        occurred_at: Utc::now(),
                    };
                    state.errors.insert(pr_key.clone(), error.clone());
                    cancelled_error = Some(error);
                }
            }

            self.emit_worker_status_if_changed_locked(&mut state);
        }

        if let Some((pr, active_comment_count, final_snap)) = completed_info {
            self.emit(BackendEvent::ReviewProgressUpdated(final_snap));
            self.emit(BackendEvent::PrWorkspaceUpdated(pr_key.clone()));
            self.emit(BackendEvent::ReviewCompleted(pr_key));
            self.emit(BackendEvent::PrListChanged);
            self.notifications
                .notify_review_completed(&pr, active_comment_count);
        } else if let Some((pr, error)) = failed_info {
            self.emit(BackendEvent::ReviewError {
                pr_key,
                error: error.clone(),
            });
            self.emit(BackendEvent::PrListChanged);
            self.notifications.notify_review_failed(&pr, &error.message);
        } else if let Some(error) = cancelled_error {
            self.emit(BackendEvent::ReviewError { pr_key, error });
            self.emit(BackendEvent::PrListChanged);
        }

        self.wake_notify.notify_one();
    }

    async fn dispatch_eligible_jobs(self: &Arc<Self>) {
        let mut dispatched: Vec<(QueuedJob, usize)> = Vec::new();

        {
            let mut state = self.state.lock().await;
            let (in_use, capacity) = self.session_pool.snapshot();

            while state.active_jobs.is_empty()
                || (state.active_jobs.len() < capacity && in_use < capacity)
            {
                let Some(job) = state.pending_queue.pop_front() else {
                    break;
                };

                let effective_p = job.config.per_pr_parallelism.clamp(1, capacity);
                let active_job = ActiveJob {
                    pr: job.pr.clone(),
                    cancel_tx: job.cancel_tx.clone(),
                    status_snippet: Some("Preparing repository...".to_string()),
                    snapshot: job.snapshot.clone(),
                };
                state.active_jobs.insert(job.pr_key.clone(), active_job);
                dispatched.push((job, effective_p));
            }

            self.emit_worker_status_if_changed_locked(&mut state);
        }

        if dispatched.is_empty() {
            return;
        }

        self.emit(BackendEvent::PrListChanged);

        for (job, effective_p) in dispatched {
            let inner = Arc::clone(self);
            let sleep_token = self.sleep_guard.acquire();
            let (progress_tx, mut progress_rx) = mpsc::unbounded_channel();
            let pr_key = job.pr_key.clone();
            let ctx = JobExecutionContext {
                job_id: job.job_id,
                pr_key: pr_key.clone(),
                pr: job.pr,
                config: job.config,
                settings: job.settings,
                effective_per_pr_parallelism: effective_p,
                session_pool: self.session_pool.clone(),
                cancel_rx: job.cancel_rx,
                progress_tx,
            };

            self.runtime_handle.spawn(async move {
                let _sleep_guard = sleep_token;
                let executor = inner.executor.clone();
                let exec_fut = executor.execute(ctx);
                tokio::pin!(exec_fut);
                let mut rx_closed = false;

                let outcome = loop {
                    tokio::select! {
                        biased;
                        maybe_upd = progress_rx.recv(), if !rx_closed => {
                            match maybe_upd {
                                Some(upd) => inner.apply_progress_update(&pr_key, upd).await,
                                None => rx_closed = true,
                            }
                        }
                        outcome = &mut exec_fut => {
                            while let Ok(upd) = progress_rx.try_recv() {
                                inner.apply_progress_update(&pr_key, upd).await;
                            }
                            break outcome;
                        }
                    }
                };

                inner.finalize_job(pr_key, outcome).await;
            });
        }
    }
}

pub struct ReviewQueueScheduler {
    inner: Arc<SchedulerInner>,
}

impl Drop for ReviewQueueScheduler {
    fn drop(&mut self) {
        self.inner.shutdown.store(true, Ordering::Release);
        self.inner.wake_notify.notify_one();
    }
}

impl ReviewQueueScheduler {
    pub fn new(
        initial_global_parallelism: usize,
        sleep_guard: SleepGuardManager,
        notifications: NotificationService,
        executor: Arc<dyn ReviewJobExecutor>,
        events_tx: broadcast::Sender<BackendEvent>,
        runtime_handle: Handle,
    ) -> Self {
        let wake_notify = Arc::new(Notify::new());
        let wake_for_pool = wake_notify.clone();
        let session_pool = Arc::new(SessionPool::with_change_listener(
            initial_global_parallelism.max(1),
            Arc::new(move |_in_use, _cap| {
                wake_for_pool.notify_one();
            }),
        ));

        let inner = Arc::new(SchedulerInner {
            state: Mutex::new(SchedulerState::default()),
            session_pool,
            sleep_guard,
            notifications,
            executor,
            events_tx,
            runtime_handle: runtime_handle.clone(),
            wake_notify,
            shutdown: AtomicBool::new(false),
        });

        let weak_inner: Weak<SchedulerInner> = Arc::downgrade(&inner);
        let wake_loop = inner.wake_notify.clone();
        runtime_handle.spawn(async move {
            loop {
                let Some(strong) = weak_inner.upgrade() else {
                    break;
                };
                if strong.shutdown.load(Ordering::Acquire) {
                    break;
                }
                strong.dispatch_eligible_jobs().await;
                drop(strong);
                wake_loop.notified().await;
            }
        });

        Self { inner }
    }

    pub fn set_global_parallelism(&self, new_g: usize) {
        self.inner.session_pool.set_capacity(new_g.max(1));
        self.inner.wake_notify.notify_one();
    }

    pub async fn enqueue(
        &self,
        pr: PrMetadata,
        config: ReviewJobConfig,
        settings: AppSettings,
        initial_phases: Vec<PhaseProgress>,
    ) -> anyhow::Result<()> {
        if initial_phases.is_empty() {
            anyhow::bail!("Select at least one review phase.");
        }
        let pr_key = PrKey::from_metadata(&pr);
        let (cancel_tx, cancel_rx) = watch::channel(false);

        {
            let mut state = self.inner.state.lock().await;
            if state.active_jobs.contains_key(&pr_key)
                || state.pending_queue.iter().any(|q| q.pr_key == pr_key)
            {
                anyhow::bail!("A review for PR #{} is already queued or running.", pr.id);
            }

            state.next_job_seq = state.next_job_seq.wrapping_add(1);
            let job_id = format!("job-{}", state.next_job_seq);
            state.errors.remove(&pr_key);
            state.completed_snapshots.remove(&pr_key);

            let snapshot = ReviewProgressSnapshot {
                pr_key: pr_key.clone(),
                pr_title: pr.title.clone(),
                commit_sha: None,
                diff_files: Vec::new(),
                phases: initial_phases,
                critic_status: config.critic_enabled.then_some(PhaseRunStatus::Pending),
                critic_status_text: None,
            };

            let queued_job = QueuedJob {
                job_id,
                pr_key,
                pr,
                config,
                settings,
                cancel_tx,
                cancel_rx,
                snapshot,
            };
            if !queued_job.config.is_auto
                && let Some(pos) = state.pending_queue.iter().position(|q| q.config.is_auto)
            {
                state.pending_queue.insert(pos, queued_job);
            } else {
                state.pending_queue.push_back(queued_job);
            }
            self.inner.emit_worker_status_if_changed_locked(&mut state);
        }

        self.inner.emit(BackendEvent::PrListChanged);
        self.inner.wake_notify.notify_one();
        Ok(())
    }

    pub async fn cancel(&self, pr_key: &PrKey) -> anyhow::Result<()> {
        enum CancelAction {
            CancelledPending(PrErrorInfo),
            SignalledActive,
            NotFound,
        }

        let action = {
            let mut state = self.inner.state.lock().await;
            if let Some(pos) = state.pending_queue.iter().position(|q| &q.pr_key == pr_key) {
                if let Some(removed) = state.pending_queue.remove(pos) {
                    let _ = removed.cancel_tx.send(true);
                }
                let error = PrErrorInfo {
                    message: "Review cancelled by user.".to_string(),
                    is_dirty_repo: false,
                    occurred_at: Utc::now(),
                };
                state.errors.insert(pr_key.clone(), error.clone());
                self.inner.emit_worker_status_if_changed_locked(&mut state);
                CancelAction::CancelledPending(error)
            } else if let Some(active) = state.active_jobs.get_mut(pr_key) {
                let _ = active.cancel_tx.send(true);
                active.status_snippet = Some("Cancelling review...".to_string());
                CancelAction::SignalledActive
            } else {
                CancelAction::NotFound
            }
        };

        match action {
            CancelAction::CancelledPending(error) => {
                self.inner.emit(BackendEvent::ReviewError {
                    pr_key: pr_key.clone(),
                    error,
                });
                self.inner.emit(BackendEvent::PrListChanged);
                self.inner.wake_notify.notify_one();
            }
            CancelAction::SignalledActive => {
                self.inner.emit(BackendEvent::PrListChanged);
            }
            CancelAction::NotFound => {}
        }

        Ok(())
    }

    pub async fn cancel_all(&self) {
        let mut state = self.inner.state.lock().await;
        while let Some(removed) = state.pending_queue.pop_front() {
            let _ = removed.cancel_tx.send(true);
        }
        for active in state.active_jobs.values_mut() {
            let _ = active.cancel_tx.send(true);
            active.status_snippet = Some("Cancelling review for update...".to_string());
        }
        self.inner.emit_worker_status_if_changed_locked(&mut state);
        drop(state);
        self.inner.wake_notify.notify_one();
    }

    pub async fn dismiss_error(&self, pr_key: &PrKey) -> anyhow::Result<()> {
        let removed = {
            let mut state = self.inner.state.lock().await;
            state.errors.remove(pr_key).is_some()
        };
        if removed {
            self.inner.emit(BackendEvent::PrListChanged);
        }
        Ok(())
    }

    pub async fn get_progress(&self, pr_key: &PrKey) -> Option<ReviewProgressSnapshot> {
        let state = self.inner.state.lock().await;
        if let Some(active) = state.active_jobs.get(pr_key) {
            return Some(active.snapshot.clone());
        }
        if let Some(queued) = state.pending_queue.iter().find(|q| &q.pr_key == pr_key) {
            return Some(queued.snapshot.clone());
        }
        state.completed_snapshots.get(pr_key).cloned()
    }

    pub async fn worker_status(&self) -> WorkerPoolStatus {
        let state = self.inner.state.lock().await;
        self.inner.compute_worker_status_locked(&state)
    }

    pub async fn snapshot_overlays(&self) -> SchedulerOverlay {
        let state = self.inner.state.lock().await;
        let active = state
            .active_jobs
            .iter()
            .map(|(k, v)| (k.clone(), v.status_snippet.clone()))
            .collect();
        let pending = state
            .pending_queue
            .iter()
            .enumerate()
            .map(|(idx, q)| {
                let pos = idx + 1;
                let snippet = format!("Queued (position #{pos})");
                (q.pr_key.clone(), (pos, snippet))
            })
            .collect();
        let mut active_jobs: Vec<(PrKey, ActiveOverlayItem)> = state
            .active_jobs
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    ActiveOverlayItem {
                        pr: v.pr.clone(),
                        status_snippet: v.status_snippet.clone(),
                    },
                )
            })
            .collect();
        active_jobs.sort_by(|a, b| {
            (
                a.1.pr.repository_name.to_ascii_lowercase(),
                a.1.pr.id.as_str(),
            )
                .cmp(&(
                    b.1.pr.repository_name.to_ascii_lowercase(),
                    b.1.pr.id.as_str(),
                ))
        });

        let pending_jobs: Vec<(PrKey, PendingOverlayItem)> = state
            .pending_queue
            .iter()
            .enumerate()
            .map(|(idx, q)| {
                let pos = idx + 1;
                let snippet = format!("Queued (position #{pos})");
                (
                    q.pr_key.clone(),
                    PendingOverlayItem {
                        pr: q.pr.clone(),
                        queue_position: pos,
                        status_snippet: snippet,
                    },
                )
            })
            .collect();

        let errors = state.errors.clone();
        SchedulerOverlay {
            active,
            pending,
            active_jobs,
            pending_jobs,
            errors,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::PrHostType;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;
    use tokio::task::JoinSet;

    struct FakePhaseExecutor {
        phase_count: usize,
        phase_duration: Duration,
        active_global: Arc<AtomicUsize>,
        max_global_seen: Arc<AtomicUsize>,
        per_pr_max: Arc<Mutex<HashMap<PrKey, usize>>>,
        job_ids_seen: Arc<Mutex<Vec<(PrKey, String)>>>,
        fail_pr: Option<PrKey>,
    }

    impl FakePhaseExecutor {
        fn new(phase_count: usize, phase_duration: Duration) -> Self {
            Self {
                phase_count,
                phase_duration,
                active_global: Arc::new(AtomicUsize::new(0)),
                max_global_seen: Arc::new(AtomicUsize::new(0)),
                per_pr_max: Arc::new(Mutex::new(HashMap::new())),
                job_ids_seen: Arc::new(Mutex::new(Vec::new())),
                fail_pr: None,
            }
        }
    }

    #[async_trait]
    impl ReviewJobExecutor for FakePhaseExecutor {
        async fn execute(&self, ctx: JobExecutionContext) -> JobExecutionOutcome {
            self.job_ids_seen
                .lock()
                .await
                .push((ctx.pr_key.clone(), ctx.job_id.clone()));

            if self.fail_pr.as_ref() == Some(&ctx.pr_key) {
                return JobExecutionOutcome::Failed {
                    error: PrErrorInfo {
                        message: "Simulated failure".into(),
                        is_dirty_repo: false,
                        occurred_at: Utc::now(),
                    },
                };
            }

            let per_pr_active = Arc::new(AtomicUsize::new(0));
            let next_idx = Arc::new(AtomicUsize::new(0));
            let worker_count = ctx
                .effective_per_pr_parallelism
                .min(self.phase_count)
                .max(1);
            let mut join_set = JoinSet::new();

            for _ in 0..worker_count {
                let pool = ctx.session_pool.clone();
                let mut cancel_rx = ctx.cancel_rx.clone();
                let next_idx = next_idx.clone();
                let total = self.phase_count;
                let dur = self.phase_duration;
                let active_global = self.active_global.clone();
                let max_global_seen = self.max_global_seen.clone();
                let per_pr_active = per_pr_active.clone();
                let per_pr_max = self.per_pr_max.clone();
                let pr_key = ctx.pr_key.clone();

                join_set.spawn(async move {
                    loop {
                        if *cancel_rx.borrow() {
                            return Err("cancelled");
                        }
                        let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                        if idx >= total {
                            return Ok(());
                        }
                        let Ok(_permit) = pool.acquire(&mut cancel_rx).await else {
                            return Err("cancelled");
                        };

                        let g_now = active_global.fetch_add(1, Ordering::SeqCst) + 1;
                        max_global_seen.fetch_max(g_now, Ordering::SeqCst);

                        let p_now = per_pr_active.fetch_add(1, Ordering::SeqCst) + 1;
                        {
                            let mut map = per_pr_max.lock().await;
                            let entry = map.entry(pr_key.clone()).or_insert(0);
                            *entry = (*entry).max(p_now);
                        }

                        tokio::select! {
                            _ = tokio::time::sleep(dur) => {}
                            _ = cancel_rx.changed() => {
                                if *cancel_rx.borrow() {
                                    per_pr_active.fetch_sub(1, Ordering::SeqCst);
                                    active_global.fetch_sub(1, Ordering::SeqCst);
                                    return Err("cancelled");
                                }
                            }
                        }

                        per_pr_active.fetch_sub(1, Ordering::SeqCst);
                        active_global.fetch_sub(1, Ordering::SeqCst);
                    }
                });
            }

            while let Some(res) = join_set.join_next().await {
                if !matches!(res, Ok(Ok(()))) {
                    return JobExecutionOutcome::Cancelled {
                        message: "Review cancelled by user.".into(),
                    };
                }
            }

            JobExecutionOutcome::Completed {
                active_comment_count: 0,
            }
        }
    }

    fn make_pr(repo: &str, id: &str) -> PrMetadata {
        PrMetadata {
            id: id.into(),
            title: format!("PR #{id}"),
            repository_name: repo.into(),
            host_type: PrHostType::Azure,
            ..Default::default()
        }
    }

    fn make_config(repo_path: &str, p: usize) -> ReviewJobConfig {
        ReviewJobConfig {
            repo_path: PathBuf::from(repo_path),
            enabled_phase_ids: vec!["010.md".into()],
            model_override: "auto".into(),
            persona_name: "None".into(),
            per_pr_parallelism: p,
            critic_enabled: false,
            custom_instructions: String::new(),
            is_auto: false,
        }
    }

    fn make_phases() -> Vec<PhaseProgress> {
        vec![PhaseProgress {
            id: "010.md".into(),
            title: "Phase 1".into(),
            group: "Ungrouped".into(),
            status: PhaseRunStatus::Pending,
            status_text: None,
            reason: None,
            comment_count: 0,
        }]
    }

    #[tokio::test]
    async fn scheduler_shares_global_and_per_pr_permits_g4_p2() {
        let executor = Arc::new(FakePhaseExecutor::new(3, Duration::from_millis(60)));
        let sleep_guard = SleepGuardManager::noop();
        let (tx, _rx) = broadcast::channel(128);
        let scheduler = ReviewQueueScheduler::new(
            4,
            sleep_guard.clone(),
            NotificationService::disabled(),
            executor.clone(),
            tx,
            Handle::current(),
        );

        let settings = AppSettings {
            git_worktree_base_dir: Some(PathBuf::from("/tmp/wt")),
            ..Default::default()
        };

        for id in ["1", "2", "3"] {
            scheduler
                .enqueue(
                    make_pr("repo-a", id),
                    make_config("/tmp/repo-a", 2),
                    settings.clone(),
                    make_phases(),
                )
                .await
                .unwrap();
        }

        // Wait until all 3 complete
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let ws = scheduler.worker_status().await;
                if ws.active_jobs == 0 && ws.queued_jobs == 0 && sleep_guard.active_count() == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap();

        assert!(executor.max_global_seen.load(Ordering::SeqCst) <= 4);
        assert!(executor.max_global_seen.load(Ordering::SeqCst) >= 3);
        let per_pr = executor.per_pr_max.lock().await;
        assert_eq!(per_pr.len(), 3);
        for max_p in per_pr.values() {
            assert!(*max_p <= 2);
        }
        let job_ids = executor.job_ids_seen.lock().await;
        let unique_ids: std::collections::HashSet<&str> =
            job_ids.iter().map(|(_, id)| id.as_str()).collect();
        assert_eq!(unique_ids.len(), 3);
    }

    #[tokio::test]
    async fn scheduler_dynamic_resize_unblocks_queued_jobs() {
        let executor = Arc::new(FakePhaseExecutor::new(2, Duration::from_millis(80)));
        let (tx, _rx) = broadcast::channel(128);
        let scheduler = ReviewQueueScheduler::new(
            1,
            SleepGuardManager::noop(),
            NotificationService::disabled(),
            executor.clone(),
            tx,
            Handle::current(),
        );

        let settings = AppSettings {
            git_worktree_base_dir: Some(PathBuf::from("/tmp/wt")),
            ..Default::default()
        };

        scheduler
            .enqueue(
                make_pr("repo-a", "10"),
                make_config("/tmp/repo-a", 1),
                settings.clone(),
                make_phases(),
            )
            .await
            .unwrap();
        scheduler
            .enqueue(
                make_pr("repo-b", "20"),
                make_config("/tmp/repo-b", 1),
                settings,
                make_phases(),
            )
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(25)).await;
        let ws_before = scheduler.worker_status().await;
        assert_eq!(ws_before.max_sessions, 1);
        assert_eq!(ws_before.active_jobs, 1);
        assert_eq!(ws_before.queued_jobs, 1);

        scheduler.set_global_parallelism(2);
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let ws = scheduler.worker_status().await;
                if ws.active_jobs == 2 && ws.queued_jobs == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let ws = scheduler.worker_status().await;
                if ws.active_jobs == 0 && ws.queued_jobs == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn scheduler_cancels_pending_and_active_jobs() {
        let executor = Arc::new(FakePhaseExecutor::new(4, Duration::from_secs(5)));
        let sleep_guard = SleepGuardManager::noop();
        let (tx, _rx) = broadcast::channel(128);
        let scheduler = ReviewQueueScheduler::new(
            1,
            sleep_guard.clone(),
            NotificationService::disabled(),
            executor,
            tx,
            Handle::current(),
        );

        let settings = AppSettings {
            git_worktree_base_dir: Some(PathBuf::from("/tmp/wt")),
            ..Default::default()
        };

        let k1 = PrKey::new(PrHostType::Azure, "repo-a", "1");
        let k2 = PrKey::new(PrHostType::Azure, "repo-a", "2");
        scheduler
            .enqueue(
                make_pr("repo-a", "1"),
                make_config("/tmp/repo-a", 1),
                settings.clone(),
                make_phases(),
            )
            .await
            .unwrap();
        scheduler
            .enqueue(
                make_pr("repo-a", "2"),
                make_config("/tmp/repo-a", 1),
                settings,
                make_phases(),
            )
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(30)).await;
        // Cancel pending job 2
        scheduler.cancel(&k2).await.unwrap();
        let overlay = scheduler.snapshot_overlays().await;
        assert!(!overlay.pending.contains_key(&k2));
        assert!(overlay.errors.contains_key(&k2));

        // Cancel active job 1
        scheduler.cancel(&k1).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let ws = scheduler.worker_status().await;
                if ws.active_jobs == 0 && ws.active_sessions == 0 && sleep_guard.active_count() == 0
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let overlay = scheduler.snapshot_overlays().await;
        assert!(overlay.errors.contains_key(&k1));
    }

    #[tokio::test]
    async fn scheduler_allows_concurrent_worktrees_on_same_repo() {
        let executor = Arc::new(FakePhaseExecutor::new(1, Duration::from_millis(90)));
        let (tx, _rx) = broadcast::channel(128);
        let scheduler = ReviewQueueScheduler::new(
            4,
            SleepGuardManager::noop(),
            NotificationService::disabled(),
            executor,
            tx,
            Handle::current(),
        );

        let settings = AppSettings {
            git_worktree_base_dir: Some(PathBuf::from("/tmp/wt")),
            ..Default::default()
        };

        let k_a = PrKey::new(PrHostType::Azure, "repo-1", "1");
        let k_b = PrKey::new(PrHostType::Azure, "repo-1", "2");
        let k_c = PrKey::new(PrHostType::Azure, "repo-2", "3");

        scheduler
            .enqueue(
                make_pr("repo-1", "1"),
                make_config("/tmp/shared-repo-1", 1),
                settings.clone(),
                make_phases(),
            )
            .await
            .unwrap();
        scheduler
            .enqueue(
                make_pr("repo-1", "2"),
                make_config("/tmp/shared-repo-1", 1),
                settings.clone(),
                make_phases(),
            )
            .await
            .unwrap();
        scheduler
            .enqueue(
                make_pr("repo-2", "3"),
                make_config("/tmp/shared-repo-2", 1),
                settings,
                make_phases(),
            )
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(30)).await;
        let overlay = scheduler.snapshot_overlays().await;
        assert!(overlay.active.contains_key(&k_a));
        assert!(overlay.active.contains_key(&k_b));
        assert!(overlay.active.contains_key(&k_c));

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let ws = scheduler.worker_status().await;
                if ws.active_jobs == 0 && ws.queued_jobs == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn scheduler_prioritizes_manual_jobs_ahead_of_pending_auto_jobs() {
        struct OrderExecutor {
            gate: Arc<tokio::sync::Notify>,
            release_blocker: AtomicBool,
            order: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait]
        impl ReviewJobExecutor for OrderExecutor {
            async fn execute(&self, mut ctx: JobExecutionContext) -> JobExecutionOutcome {
                let _permit = ctx.session_pool.acquire(&mut ctx.cancel_rx).await.unwrap();
                let id = ctx.pr.id.clone();
                self.order.lock().await.push(id.clone());
                if id == "blocker" && !self.release_blocker.load(Ordering::Acquire) {
                    self.gate.notified().await;
                }
                JobExecutionOutcome::Completed {
                    active_comment_count: 0,
                }
            }
        }

        let gate = Arc::new(tokio::sync::Notify::new());
        let order = Arc::new(Mutex::new(Vec::new()));
        let executor = Arc::new(OrderExecutor {
            gate: gate.clone(),
            release_blocker: AtomicBool::new(false),
            order: order.clone(),
        });
        let (tx, _rx) = broadcast::channel(64);
        let scheduler = ReviewQueueScheduler::new(
            1,
            SleepGuardManager::noop(),
            NotificationService::disabled(),
            executor.clone(),
            tx,
            Handle::current(),
        );

        let settings = AppSettings::default();
        // Start a blocker job so subsequent jobs queue up in pending_queue.
        scheduler
            .enqueue(
                make_pr("repo", "blocker"),
                make_config("/tmp/repo", 1),
                settings.clone(),
                make_phases(),
            )
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if order.lock().await.iter().any(|id| id == "blocker") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let mut auto_cfg_1 = make_config("/tmp/repo", 1);
        auto_cfg_1.is_auto = true;
        let mut auto_cfg_2 = make_config("/tmp/repo", 1);
        auto_cfg_2.is_auto = true;

        scheduler
            .enqueue(
                make_pr("repo", "auto-1"),
                auto_cfg_1,
                settings.clone(),
                make_phases(),
            )
            .await
            .unwrap();
        scheduler
            .enqueue(
                make_pr("repo", "auto-2"),
                auto_cfg_2,
                settings.clone(),
                make_phases(),
            )
            .await
            .unwrap();
        scheduler
            .enqueue(
                make_pr("repo", "manual-1"),
                make_config("/tmp/repo", 1),
                settings.clone(),
                make_phases(),
            )
            .await
            .unwrap();
        scheduler
            .enqueue(
                make_pr("repo", "manual-2"),
                make_config("/tmp/repo", 1),
                settings,
                make_phases(),
            )
            .await
            .unwrap();

        executor.release_blocker.store(true, Ordering::Release);
        gate.notify_one();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let ws = scheduler.worker_status().await;
                if ws.active_jobs == 0 && ws.queued_jobs == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap();

        let recorded = order.lock().await.clone();
        assert_eq!(
            recorded,
            vec!["blocker", "manual-1", "manual-2", "auto-1", "auto-2"]
        );
    }
}
