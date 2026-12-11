use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use tokio::sync::{RwLock, broadcast, watch};

use crate::backend::{BackendEvent, ConnectorKind, ReviewBackend, WorkerPoolStatus};
use crate::domain::{
    AppSettings, CopilotAuthInfo, CopilotAuthSource, CopilotAuthStatus, CopilotModelInfo,
    GitHubLoginState, PersistedPrReview, PrKey, PrListItem, PrMetadata, PrReviewState,
    PrSearchType, PrTab, ReviewCommentStatus, ReviewJobConfig, ReviewPhase,
    ReviewProgressSnapshot, SecretUpdates, UsageTelemetrySummary, WorktreeCheckResult,
    WorktreeCleanResult, default_parallelism, max_parallelism_limit, parse_any_pr_url,
    system_cpu_count,
};
use crate::infrastructure::database::Database;
use crate::infrastructure::github_oauth::{DevicePollResult, GitHubAuthService};
use crate::infrastructure::phase_loader::{
    default_pr_reviewer_dir, ensure_pr_reviewer_dirs, load_phases_from_dir, open_directory_in_os,
};
use crate::infrastructure::providers::azure_devops::AzureDevOpsClient;
use crate::infrastructure::providers::confluence::ConfluenceClient;
use crate::infrastructure::providers::github::GitHubClient;
use crate::infrastructure::providers::{
    create_code_review_provider, create_code_review_provider_for_host,
};
use crate::infrastructure::runtime::runtime;
use crate::infrastructure::settings::SettingsStore;

#[derive(Debug, Default)]
struct RemotePrCache {
    assigned: Vec<PrMetadata>,
    created: Vec<PrMetadata>,
    all: Vec<PrMetadata>,
    url_resolved: Vec<PrMetadata>,
}

pub struct LiveBackend {
    settings_store: Arc<SettingsStore>,
    db: Arc<Database>,
    phases_dir: PathBuf,
    cached_settings: Arc<RwLock<AppSettings>>,
    github_auth: Arc<GitHubAuthService>,
    remote_prs: Arc<RwLock<RemotePrCache>>,
    oauth_cancel_tx: Arc<tokio::sync::Mutex<Option<watch::Sender<bool>>>>,
    auto_poll_tx: watch::Sender<Option<u64>>,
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
        let initial_poll = initial_settings.auto_poll_interval_secs;
        let github_auth = Arc::new(GitHubAuthService::new(settings_store.clone())?);
        let (events_tx, _) = broadcast::channel(256);
        let (auto_poll_tx, _) = watch::channel(initial_poll);
        Ok(Self {
            settings_store,
            db,
            phases_dir,
            cached_settings: Arc::new(RwLock::new(initial_settings)),
            github_auth,
            remote_prs: Arc::new(RwLock::new(RemotePrCache::default())),
            oauth_cancel_tx: Arc::new(tokio::sync::Mutex::new(None)),
            auto_poll_tx,
            events_tx,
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

    async fn load_reviewed_map(&self) -> anyhow::Result<(Vec<PersistedPrReview>, HashMap<PrKey, PersistedPrReview>)> {
        let db = self.db.clone();
        let reviews = tokio::task::spawn_blocking(move || db.list_pr_reviews()).await??;
        let map = reviews
            .iter()
            .map(|r| (r.key.clone(), r.clone()))
            .collect();
        Ok((reviews, map))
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

fn remote_pr_to_list_item(
    pr: &PrMetadata,
    reviewed_map: &HashMap<PrKey, PersistedPrReview>,
) -> PrListItem {
    let key = PrKey::from_metadata(pr);
    if let Some(review) = reviewed_map.get(&key) {
        let mut item = review_to_list_item(review);
        item.metadata = pr.clone();
        return item;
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

#[async_trait]
impl ReviewBackend for LiveBackend {
    fn subscribe(&self) -> broadcast::Receiver<BackendEvent> {
        self.events_tx.subscribe()
    }

    async fn list_prs(&self, tab: PrTab) -> anyhow::Result<Vec<PrListItem>> {
        let (reviews, reviewed_map) = self.load_reviewed_map().await?;
        match tab {
            PrTab::Reviewed => Ok(reviews.iter().map(review_to_list_item).collect()),
            PrTab::Assigned => {
                let cache = self.remote_prs.read().await;
                Ok(cache
                    .assigned
                    .iter()
                    .map(|pr| remote_pr_to_list_item(pr, &reviewed_map))
                    .collect())
            }
            PrTab::Created => {
                let cache = self.remote_prs.read().await;
                Ok(cache
                    .created
                    .iter()
                    .map(|pr| remote_pr_to_list_item(pr, &reviewed_map))
                    .collect())
            }
            PrTab::All => {
                let cache = self.remote_prs.read().await;
                Ok(merge_all_with_url_resolved(&cache.url_resolved, &cache.all)
                    .into_iter()
                    .map(|pr| remote_pr_to_list_item(pr, &reviewed_map))
                    .collect())
            }
        }
    }

    async fn tab_counts(&self) -> anyhow::Result<HashMap<PrTab, usize>> {
        let db = self.db.clone();
        let reviewed_count = tokio::task::spawn_blocking(move || db.count_pr_reviews()).await??;
        let cache = self.remote_prs.read().await;
        let all_count = merge_all_with_url_resolved(&cache.url_resolved, &cache.all).len();
        let mut counts = HashMap::new();
        counts.insert(PrTab::Assigned, cache.assigned.len());
        counts.insert(PrTab::Created, cache.created.len());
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

        let mut cache = self.remote_prs.write().await;
        if let Ok(assigned) = assigned_res {
            cache.assigned = assigned;
        }
        if let Ok(created) = created_res {
            cache.created = created;
        }
        if let Ok(all) = all_res {
            cache.all = all;
        }
        drop(cache);

        self.emit(BackendEvent::PrListChanged);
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

        {
            let mut cache = self.remote_prs.write().await;
            cache
                .url_resolved
                .retain(|existing| PrKey::from_metadata(existing) != key);
            cache.url_resolved.insert(0, pr.clone());
        }

        let (_, reviewed_map) = self.load_reviewed_map().await?;
        let item = remote_pr_to_list_item(&pr, &reviewed_map);
        self.emit(BackendEvent::PrListChanged);
        Ok(item)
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
        let store = self.settings_store.clone();
        let maybe_token =
            tokio::task::spawn_blocking(move || store.load_github_oauth_token()).await??;
        let Some(mut token) = maybe_token else {
            return Ok(CopilotAuthStatus::Disconnected {
                info: None,
                error: Some(
                    "Not signed in via GitHub OAuth (Copilot CLI probe arrives in Milestone 4)."
                        .to_string(),
                ),
            });
        };

        let now = Utc::now();
        let mut refreshed = false;
        if token.needs_refresh(now) && token.can_refresh(now) {
            match self
                .github_auth
                .refresh_stored_token(Some(&token.access_token))
                .await
            {
                Ok(new_tok) => {
                    token = new_tok;
                    refreshed = true;
                }
                Err(err) => {
                    return Ok(CopilotAuthStatus::Disconnected {
                        info: None,
                        error: Some(err.to_string()),
                    });
                }
            }
        }

        match self
            .github_auth
            .fetch_authenticated_login(&token.access_token)
            .await
        {
            Ok(login) => Ok(CopilotAuthStatus::Connected(CopilotAuthInfo {
                is_authenticated: true,
                auth_source: Some(CopilotAuthSource::GitHubOAuth),
                login: Some(login),
                auth_type: Some("oauth".to_string()),
                host: Some("github.com".to_string()),
                status_message: Some("Authenticated via GitHub Device Flow".to_string()),
                cli_version: None,
                protocol_version: None,
            })),
            Err(first_err) => {
                if !refreshed
                    && token.can_refresh(Utc::now())
                    && let Ok(new_tok) = self
                        .github_auth
                        .refresh_stored_token(Some(&token.access_token))
                        .await
                    && let Ok(login) = self
                        .github_auth
                        .fetch_authenticated_login(&new_tok.access_token)
                        .await
                {
                    return Ok(CopilotAuthStatus::Connected(CopilotAuthInfo {
                        is_authenticated: true,
                        auth_source: Some(CopilotAuthSource::GitHubOAuth),
                        login: Some(login),
                        auth_type: Some("oauth".to_string()),
                        host: Some("github.com".to_string()),
                        status_message: Some(
                            "Authenticated via GitHub Device Flow".to_string(),
                        ),
                        cli_version: None,
                        protocol_version: None,
                    }));
                }
                Ok(CopilotAuthStatus::Disconnected {
                    info: None,
                    error: Some(first_err.to_string()),
                })
            }
        }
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
        let _ = self.auto_poll_tx.send_replace(saved.auto_poll_interval_secs);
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

                        let login = auth.fetch_authenticated_login(&token.access_token).await.ok();
                        let connected = CopilotAuthStatus::Connected(CopilotAuthInfo {
                            is_authenticated: true,
                            auth_source: Some(CopilotAuthSource::GitHubOAuth),
                            login,
                            auth_type: Some("oauth".to_string()),
                            host: Some("github.com".to_string()),
                            status_message: Some(
                                "Authenticated via GitHub Device Flow".to_string(),
                            ),
                            cli_version: None,
                            protocol_version: None,
                        });
                        let _ = tx.send(BackendEvent::AuthStatusChanged(connected));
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
        let status = CopilotAuthStatus::Disconnected {
            info: None,
            error: Some("Signed out".to_string()),
        };
        self.emit(BackendEvent::GitHubLoginUpdated(GitHubLoginState::Idle));
        self.emit(BackendEvent::AuthStatusChanged(status));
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
}
