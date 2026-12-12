pub mod tools;

use std::collections::HashMap;
use std::fmt;
use std::io::Write as _;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use chrono::Utc;
use github_copilot_sdk::session::Session;
use github_copilot_sdk::session_events::{
    AssistantMessageData, AssistantMessageDeltaData, AssistantUsageData, SessionErrorData,
    ToolExecutionCompleteData, ToolExecutionStartData,
};
use github_copilot_sdk::subscription::RecvErrorKind;
use github_copilot_sdk::{
    CliProgram, Client, ClientInfo, ClientOptions, SessionConfig, Tool, WorkingDirectoryTrust,
};
use tokio::sync::{Mutex, RwLock, watch};

use crate::domain::{
    CopilotAuthInfo, CopilotAuthSource, CopilotAuthStatus, CopilotModelInfo, CopilotUsage,
};
use crate::infrastructure::copilot::tools::{
    format_tool_complete, format_tool_start, parse_resilient_jsonl,
};
use crate::infrastructure::github_oauth::{GitHubAuthService, RefreshError};
use crate::infrastructure::settings::{SettingsStore, default_data_local_dir};

const DEFAULT_INACTIVITY_TIMEOUT_MS: u64 = 180_000;

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct SessionOptions {
    pub model: Option<String>,
    pub streaming: bool,
    pub working_directory: Option<PathBuf>,
    pub tools: Vec<Tool>,
    pub available_tools: Option<Vec<String>>,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            model: None,
            streaming: true,
            working_directory: None,
            tools: Vec::new(),
            available_tools: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum StreamEvent {
    Status(String),
    JsonLine(String),
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct StreamTurnResult {
    pub full_text: String,
    pub usage: CopilotUsage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum StreamError {
    Cancelled,
    Timeout(Duration),
    SessionError(String),
    Sdk(String),
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StreamError::Cancelled => write!(f, "Copilot turn cancelled."),
            StreamError::Timeout(dur) => {
                write!(f, "Copilot turn timed out after {}s of inactivity.", dur.as_secs())
            }
            StreamError::SessionError(msg) => write!(f, "Copilot session error: {msg}"),
            StreamError::Sdk(msg) => write!(f, "Copilot SDK error: {msg}"),
        }
    }
}

impl std::error::Error for StreamError {}

#[allow(dead_code)]
type ActiveTurnCancel = Arc<StdMutex<Option<(u64, watch::Sender<bool>)>>>;

#[derive(Debug, Default)]
#[allow(dead_code)]
pub struct TurnCancelSlot {
    next_gen: AtomicU64,
    active: ActiveTurnCancel,
}

#[allow(dead_code)]
pub struct TurnCancelGuard {
    generation: u64,
    active: ActiveTurnCancel,
}

impl Drop for TurnCancelGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.active.lock()
            && guard.as_ref().is_some_and(|(g, _)| *g == self.generation)
        {
            *guard = None;
        }
    }
}

impl TurnCancelSlot {
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(dead_code)]
    pub fn begin_turn(&self) -> (TurnCancelGuard, watch::Receiver<bool>) {
        let generation = self.next_gen.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = watch::channel(false);
        let mut guard = self
            .active
            .lock()
            .expect("TurnCancelSlot mutex poisoned");
        if let Some((_, prev_tx)) = guard.take() {
            let _ = prev_tx.send(true);
        }
        *guard = Some((generation, tx));
        (
            TurnCancelGuard {
                generation,
                active: self.active.clone(),
            },
            rx,
        )
    }

    #[allow(dead_code)]
    pub fn cancel_active(&self) -> bool {
        let guard = self
            .active
            .lock()
            .expect("TurnCancelSlot mutex poisoned");
        if let Some((_, ref tx)) = *guard {
            let _ = tx.send(true);
            true
        } else {
            false
        }
    }
}

pub fn resolve_packaged_runtime(exe_dir: &Path) -> Option<PathBuf> {
    let runtime_dir = exe_dir.join("copilot-runtime");
    #[cfg(windows)]
    let wrapper_name = "copilot-runtime.exe";
    #[cfg(not(windows))]
    let wrapper_name = "copilot-runtime";

    let wrapper = runtime_dir.join(wrapper_name);
    let node_entry = runtime_dir.join("runtime.node");
    if wrapper.is_file() && node_entry.is_file() {
        Some(wrapper)
    } else {
        None
    }
}

pub fn build_client_options(token: Option<&str>, isolated_home: Option<&Path>) -> ClientOptions {
    let mut opts = ClientOptions::new().with_client_info(
        ClientInfo::new()
            .with_application_name("stitch-review-rs")
            .with_application_version(crate::infrastructure::constants::APP_VERSION),
    );

    let has_env_cli_path = std::env::var("COPILOT_CLI_PATH")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    if !has_env_cli_path
        && let Ok(exe_path) = std::env::current_exe()
        && let Some(exe_dir) = exe_path.parent()
        && let Some(wrapper) = resolve_packaged_runtime(exe_dir)
    {
        opts = opts.with_program(CliProgram::Path(wrapper));
    }

    if let Some(tok) = token.map(str::trim).filter(|s| !s.is_empty()) {
        opts = opts
            .with_github_token(tok.to_string())
            .with_use_logged_in_user(false);
        if let Some(home) = isolated_home {
            let _ = std::fs::create_dir_all(home);
            opts = opts.with_base_directory(home.to_path_buf());
        }
    }

    opts
}

#[allow(dead_code)]
pub struct ManagedSession {
    session: Session,
    config_dir: Option<PathBuf>,
}

impl ManagedSession {
    #[allow(dead_code)]
    pub async fn close(mut self) {
        let _ = self.session.disconnect().await;
        if let Some(dir) = self.config_dir.take() {
            let _ = tokio::fs::remove_dir_all(&dir).await;
        }
    }
}

impl Deref for ManagedSession {
    type Target = Session;

    fn deref(&self) -> &Self::Target {
        &self.session
    }
}

impl Drop for ManagedSession {
    fn drop(&mut self) {
        if let Some(dir) = self.config_dir.take() {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

fn resolve_data_dir(settings_store: &SettingsStore) -> PathBuf {
    settings_store
        .settings_path()
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(default_data_local_dir)
}

fn allocate_session_config_dir(sessions_root: &Path, seq: u64) -> PathBuf {
    sessions_root.join(format!("session-{}-{seq}", std::process::id()))
}

fn cleanup_stale_session_dirs(sessions_root: &Path, current_pid: u32) {
    let Ok(entries) = std::fs::read_dir(sessions_root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().into_string().ok() else {
            continue;
        };
        let Some(rest) = name.strip_prefix("session-") else {
            continue;
        };
        let pid = rest
            .split('-')
            .next()
            .and_then(|s| s.parse::<u32>().ok());
        if pid != Some(current_pid) {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

#[allow(dead_code)]
fn build_session_config(opts: SessionOptions, config_dir: PathBuf) -> SessionConfig {
    let model = opts
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("auto")
        .to_string();

    let mut config = SessionConfig::default()
        .with_streaming(opts.streaming)
        .with_model(model)
        .with_config_directory(config_dir)
        .with_enable_session_store(false)
        .approve_all_permissions();

    if let Some(dir) = opts.working_directory {
        config = config
            .with_working_directory(dir)
            .with_trust_working_directory(WorkingDirectoryTrust::Session);
    }
    if !opts.tools.is_empty() {
        config = config.with_tools(opts.tools);
    }
    if let Some(avail) = opts.available_tools {
        config = config.with_available_tools(avail);
    }

    config
}

struct ManagedClient {
    token: Option<String>,
    client: Arc<Client>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum ResolvedAuthMode {
    #[default]
    Unresolved,
    OAuth(String),
    ImplicitCli,
}

pub struct CopilotService {
    settings_store: Arc<SettingsStore>,
    github_auth: Arc<GitHubAuthService>,
    client: Mutex<Option<ManagedClient>>,
    auth_mode: RwLock<ResolvedAuthMode>,
    isolated_home_dir: PathBuf,
    sessions_root_dir: PathBuf,
    session_dir_seq: AtomicU64,
}

impl CopilotService {
    pub fn new(settings_store: Arc<SettingsStore>, github_auth: Arc<GitHubAuthService>) -> Self {
        let data_dir = resolve_data_dir(&settings_store);
        let isolated_home_dir = data_dir.join("copilot-home");
        let sessions_root_dir = data_dir.join("copilot-sessions");
        cleanup_stale_session_dirs(&sessions_root_dir, std::process::id());
        Self {
            settings_store,
            github_auth,
            client: Mutex::new(None),
            auth_mode: RwLock::new(ResolvedAuthMode::Unresolved),
            isolated_home_dir,
            sessions_root_dir,
            session_dir_seq: AtomicU64::new(0),
        }
    }

    pub fn fallback_models() -> Vec<CopilotModelInfo> {
        vec![CopilotModelInfo {
            id: "auto".to_string(),
            name: "Auto (Recommended)".to_string(),
            billing_multiplier: None,
        }]
    }

    async fn ensure_client(&self, token: Option<String>) -> anyhow::Result<Arc<Client>> {
        let normalized_token = token.and_then(|t| {
            let trimmed = t.trim().to_string();
            (!trimmed.is_empty()).then_some(trimmed)
        });

        let mut guard = self.client.lock().await;
        if let Some(ref existing) = *guard
            && existing.token == normalized_token
        {
            return Ok(existing.client.clone());
        }

        if let Some(old) = guard.take() {
            let _ = tokio::time::timeout(Duration::from_secs(12), old.client.stop()).await;
        }

        let opts = build_client_options(normalized_token.as_deref(), Some(&self.isolated_home_dir));
        let client = Arc::new(
            Client::start(opts)
                .await
                .map_err(|e| anyhow::anyhow!("Failed to start Copilot CLI runtime: {e}"))?,
        );
        *guard = Some(ManagedClient {
            token: normalized_token,
            client: client.clone(),
        });
        Ok(client)
    }

    pub async fn stop(&self) {
        let old = {
            let mut guard = self.client.lock().await;
            guard.take()
        };
        if let Some(managed) = old {
            let _ = tokio::time::timeout(Duration::from_secs(12), managed.client.stop()).await;
        }
        *self.auth_mode.write().await = ResolvedAuthMode::Unresolved;
    }

    async fn probe(&self, token: Option<&str>, source: CopilotAuthSource) -> CopilotAuthStatus {
        let client = match self.ensure_client(token.map(ToString::to_string)).await {
            Ok(c) => c,
            Err(err) => {
                return CopilotAuthStatus::Disconnected {
                    info: None,
                    error: Some(err.to_string()),
                };
            }
        };

        let auth_res = match client.get_auth_status().await {
            Ok(res) => res,
            Err(err) => {
                return CopilotAuthStatus::Disconnected {
                    info: None,
                    error: Some(format!("Copilot auth probe failed: {err}")),
                };
            }
        };

        let status_res = client.get_status().await.ok();
        let info = CopilotAuthInfo {
            is_authenticated: auth_res.is_authenticated,
            auth_source: auth_res.is_authenticated.then_some(source),
            login: auth_res.login,
            auth_type: auth_res.auth_type,
            host: auth_res.host,
            status_message: auth_res.status_message,
            cli_version: status_res.as_ref().map(|s| s.version.clone()),
            protocol_version: status_res.as_ref().map(|s| s.protocol_version.to_string()),
        };

        if info.is_authenticated {
            CopilotAuthStatus::Connected(info)
        } else {
            let err_msg = info
                .status_message
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "Not authenticated with GitHub Copilot.".to_string());
            CopilotAuthStatus::Disconnected {
                info: Some(info),
                error: Some(err_msg),
            }
        }
    }

    pub async fn resolve_and_check_auth(&self) -> CopilotAuthStatus {
        let store = self.settings_store.clone();
        let maybe_token = tokio::task::spawn_blocking(move || store.load_github_oauth_token())
            .await
            .ok()
            .and_then(|r| r.ok())
            .flatten();

        let mut oauth_error: Option<String> = None;

        if let Some(mut token) = maybe_token {
            let now = Utc::now();
            let mut refreshed = false;
            let mut skip_oauth = false;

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
                    Err(RefreshError::InvalidGrant(msg)) => {
                        oauth_error = Some(msg);
                        skip_oauth = true;
                    }
                    Err(err) => {
                        oauth_error = Some(err.to_string());
                    }
                }
            }

            if !skip_oauth {
                match self
                    .probe(Some(&token.access_token), CopilotAuthSource::GitHubOAuth)
                    .await
                {
                    CopilotAuthStatus::Connected(mut info) => {
                        if info.login.is_none() {
                            info.login = self
                                .github_auth
                                .fetch_authenticated_login(&token.access_token)
                                .await
                                .ok();
                        }
                        *self.auth_mode.write().await = ResolvedAuthMode::OAuth(token.access_token);
                        return CopilotAuthStatus::Connected(info);
                    }
                    CopilotAuthStatus::Disconnected { error, .. } => {
                        if let Some(e) = error {
                            oauth_error = Some(e);
                        }
                        if !refreshed
                            && token.can_refresh(Utc::now())
                            && let Ok(new_tok) = self
                                .github_auth
                                .refresh_stored_token(Some(&token.access_token))
                                .await
                            && let CopilotAuthStatus::Connected(mut info) = self
                                .probe(Some(&new_tok.access_token), CopilotAuthSource::GitHubOAuth)
                                .await
                        {
                            if info.login.is_none() {
                                info.login = self
                                    .github_auth
                                    .fetch_authenticated_login(&new_tok.access_token)
                                    .await
                                    .ok();
                            }
                            *self.auth_mode.write().await =
                                ResolvedAuthMode::OAuth(new_tok.access_token);
                            return CopilotAuthStatus::Connected(info);
                        }
                    }
                    CopilotAuthStatus::Checking => {}
                }
            }
        }

        // Fall back to implicit CLI (`gh` / `copilot`) authentication
        match self.probe(None, CopilotAuthSource::ImplicitCli).await {
            CopilotAuthStatus::Connected(info) => {
                *self.auth_mode.write().await = ResolvedAuthMode::ImplicitCli;
                CopilotAuthStatus::Connected(info)
            }
            CopilotAuthStatus::Disconnected { info, error } => {
                *self.auth_mode.write().await = ResolvedAuthMode::Unresolved;
                CopilotAuthStatus::Disconnected {
                    info,
                    error: error.or(oauth_error),
                }
            }
            CopilotAuthStatus::Checking => {
                *self.auth_mode.write().await = ResolvedAuthMode::Unresolved;
                CopilotAuthStatus::Disconnected {
                    info: None,
                    error: oauth_error,
                }
            }
        }
    }

    async fn resolve_active_token_for_call(&self) -> Option<String> {
        if *self.auth_mode.read().await == ResolvedAuthMode::ImplicitCli {
            return None;
        }

        let store = self.settings_store.clone();
        let stored = tokio::task::spawn_blocking(move || store.load_github_oauth_token())
            .await
            .ok()
            .and_then(|r| r.ok())
            .flatten();

        if let Some(mut tok) = stored {
            let now = Utc::now();
            if tok.needs_refresh(now)
                && tok.can_refresh(now)
                && let Ok(refreshed) = self
                    .github_auth
                    .refresh_stored_token(Some(&tok.access_token))
                    .await
            {
                tok = refreshed;
            }
            *self.auth_mode.write().await = ResolvedAuthMode::OAuth(tok.access_token.clone());
            return Some(tok.access_token);
        }

        *self.auth_mode.write().await = ResolvedAuthMode::Unresolved;
        None
    }

    pub async fn list_models(&self) -> anyhow::Result<Vec<CopilotModelInfo>> {
        let token = self.resolve_active_token_for_call().await;
        let client = self.ensure_client(token.clone()).await?;
        let raw_models = match client.list_models().await {
            Ok(models) => models,
            Err(first_err) if token.is_some() => {
                let fallback_client = self.ensure_client(None).await?;
                fallback_client.list_models().await.map_err(|_| {
                    anyhow::anyhow!("Failed to list Copilot models: {first_err}")
                })?
            }
            Err(err) => anyhow::bail!("Failed to list Copilot models: {err}"),
        };

        let mut models: Vec<CopilotModelInfo> = Vec::with_capacity(raw_models.len() + 1);
        let mut auto_entry: Option<CopilotModelInfo> = None;

        for m in raw_models {
            let id = m.id.trim().to_string();
            if id.is_empty() {
                continue;
            }
            let name = if m.name.trim().is_empty() {
                id.clone()
            } else {
                m.name.trim().to_string()
            };
            let billing_multiplier = m.billing.and_then(|b| b.multiplier);
            let info = CopilotModelInfo {
                id,
                name,
                billing_multiplier,
            };
            if info.id.eq_ignore_ascii_case("auto") {
                if auto_entry.is_none() {
                    auto_entry = Some(info);
                }
            } else {
                models.push(info);
            }
        }

        let head = auto_entry.unwrap_or_else(|| CopilotModelInfo {
            id: "auto".to_string(),
            name: "Auto (Recommended)".to_string(),
            billing_multiplier: None,
        });
        models.insert(0, head);
        Ok(models)
    }

    #[allow(dead_code)]
    pub async fn create_session(&self, opts: SessionOptions) -> anyhow::Result<ManagedSession> {
        let token = self.resolve_active_token_for_call().await;
        let client = self.ensure_client(token).await?;

        let seq = self.session_dir_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let session_config_dir = allocate_session_config_dir(&self.sessions_root_dir, seq);
        tokio::fs::create_dir_all(&session_config_dir)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "Failed to create isolated Copilot session directory {}: {e}",
                    session_config_dir.display()
                )
            })?;

        let config = build_session_config(opts, session_config_dir.clone());

        match client.create_session(config).await {
            Ok(session) => Ok(ManagedSession {
                session,
                config_dir: Some(session_config_dir),
            }),
            Err(e) => {
                let _ = tokio::fs::remove_dir_all(&session_config_dir).await;
                Err(anyhow::anyhow!("Failed to create Copilot session: {e}"))
            }
        }
    }
}

#[allow(dead_code)]
pub fn resolve_model_override(override_model: &str, default_model: &str) -> String {
    let ov = override_model.trim();
    if !ov.is_empty() {
        return ov.to_string();
    }
    let def = default_model.trim();
    if !def.is_empty() {
        return def.to_string();
    }
    "auto".to_string()
}

#[allow(dead_code)]
pub fn resolve_model_display_name(models: &[CopilotModelInfo], model_id: &str) -> String {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return "Auto".to_string();
    }
    models
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(trimmed) || m.name.eq_ignore_ascii_case(trimmed))
        .map(|m| m.name.clone())
        .unwrap_or_else(|| trimmed.to_string())
}

#[allow(dead_code)]
pub fn resolve_inactivity_timeout() -> Duration {
    let ms = std::env::var("STITCH_COPILOT_TIMEOUT")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .unwrap_or(DEFAULT_INACTIVITY_TIMEOUT_MS);
    Duration::from_millis(ms)
}

#[allow(dead_code)]
fn maybe_log_prompt(prompt: &str) {
    let Ok(path) = std::env::var("STITCH_PROMPT_LOG") else {
        return;
    };
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return;
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(trimmed)
    {
        let _ = writeln!(
            file,
            "=== Prompt @ {} ===\n{}\n",
            Utc::now().to_rfc3339(),
            prompt
        );
    }
}

pub fn accumulate_usage(
    usage: &mut CopilotUsage,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    reported_cost: Option<f64>,
    model: Option<&str>,
) {
    usage.input_tokens = usage.input_tokens.saturating_add(input_tokens);
    usage.output_tokens = usage.output_tokens.saturating_add(output_tokens);
    usage.cache_read_tokens = usage.cache_read_tokens.saturating_add(cache_read_tokens);

    if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
        usage.model = Some(m.to_string());
    }

    if let Some(c) = reported_cost
        && c.is_finite()
        && c >= 0.0
    {
        let has_nonzero_multiplier = usage.multiplier.is_some_and(|m| m > 0.0);
        if !has_nonzero_multiplier && (c > 0.0 || usage.multiplier.is_none()) {
            usage.cost = c;
            usage.multiplier = Some(c);
        }
    }
}

#[allow(dead_code)]
pub async fn send_and_collect_stream<F>(
    session: &Session,
    prompt: &str,
    cancel_rx: watch::Receiver<bool>,
    on_event: F,
) -> Result<StreamTurnResult, StreamError>
where
    F: FnMut(StreamEvent),
{
    maybe_log_prompt(prompt);

    // Subscribe BEFORE sending so early deltas are never lost.
    let mut sub = session.subscribe();
    session
        .send(prompt)
        .await
        .map_err(|e| StreamError::Sdk(e.to_string()))?;

    collect_session_turn(
        session,
        &mut sub,
        cancel_rx,
        resolve_inactivity_timeout(),
        on_event,
    )
    .await
}

#[allow(dead_code)]
async fn collect_session_turn<F>(
    session: &Session,
    sub: &mut github_copilot_sdk::EventSubscription,
    mut cancel_rx: watch::Receiver<bool>,
    timeout_dur: Duration,
    mut on_event: F,
) -> Result<StreamTurnResult, StreamError>
where
    F: FnMut(StreamEvent),
{
    if *cancel_rx.borrow() {
        let _ = session.abort().await;
        return Err(StreamError::Cancelled);
    }

    let mut active_tool_calls: HashMap<String, String> = HashMap::new();
    let mut jsonl_buffer = String::new();
    let mut full_text = String::new();
    let mut received_delta = false;
    let mut usage = CopilotUsage::default();
    let mut cancel_closed = false;
    let mut watchdog = Box::pin(tokio::time::sleep(timeout_dur));

    loop {
        tokio::select! {
            biased;
            changed = cancel_rx.changed(), if !cancel_closed => {
                match changed {
                    Ok(()) => {
                        if *cancel_rx.borrow() {
                            let _ = session.abort().await;
                            return Err(StreamError::Cancelled);
                        }
                    }
                    Err(_) => {
                        cancel_closed = true;
                    }
                }
            }
            _ = &mut watchdog, if active_tool_calls.is_empty() => {
                let _ = session.abort().await;
                return Err(StreamError::Timeout(timeout_dur));
            }
            ev = sub.recv() => {
                let event = match ev {
                    Ok(ev) => ev,
                    Err(err) => {
                        if matches!(err.kind(), RecvErrorKind::Lagged(_)) {
                            continue;
                        }
                        return Err(StreamError::SessionError(format!(
                            "Copilot event stream closed unexpectedly: {err}"
                        )));
                    }
                };

                match event.event_type.as_str() {
                    "assistant.message_delta" => {
                        watchdog.as_mut().reset(tokio::time::Instant::now() + timeout_dur);
                        let delta = event
                            .typed_data::<AssistantMessageDeltaData>()
                            .map(|d| d.delta_content)
                            .or_else(|| {
                                event
                                    .data
                                    .get("deltaContent")
                                    .and_then(|v| v.as_str())
                                    .map(ToString::to_string)
                            })
                            .unwrap_or_default();
                        if !delta.is_empty() {
                            received_delta = true;
                            full_text.push_str(&delta);
                            jsonl_buffer.push_str(&delta);
                            jsonl_buffer = parse_resilient_jsonl(&jsonl_buffer, |line| {
                                on_event(StreamEvent::JsonLine(line));
                            });
                        }
                    }
                    "assistant.message" => {
                        watchdog.as_mut().reset(tokio::time::Instant::now() + timeout_dur);
                        if !received_delta {
                            let content = event
                                .typed_data::<AssistantMessageData>()
                                .map(|d| d.content)
                                .or_else(|| {
                                    event
                                        .data
                                        .get("content")
                                        .and_then(|v| v.as_str())
                                        .map(ToString::to_string)
                                })
                                .unwrap_or_default();
                            if !content.is_empty() {
                                full_text.push_str(&content);
                                jsonl_buffer.push_str(&content);
                                jsonl_buffer = parse_resilient_jsonl(&jsonl_buffer, |line| {
                                    on_event(StreamEvent::JsonLine(line));
                                });
                            }
                        }
                    }
                    "assistant.usage" => {
                        if let Some(u) = event.typed_data::<AssistantUsageData>() {
                            let input = u.input_tokens.unwrap_or(0).max(0) as u64;
                            let output = u.output_tokens.unwrap_or(0).max(0) as u64;
                            let cache = u.cache_read_tokens.unwrap_or(0).max(0) as u64;
                            accumulate_usage(
                                &mut usage,
                                input,
                                output,
                                cache,
                                u.cost,
                                Some(&u.model),
                            );
                        } else {
                            let input = event
                                .data
                                .get("inputTokens")
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0)
                                .max(0) as u64;
                            let output = event
                                .data
                                .get("outputTokens")
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0)
                                .max(0) as u64;
                            let cache = event
                                .data
                                .get("cacheReadTokens")
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0)
                                .max(0) as u64;
                            let cost = event.data.get("cost").and_then(|v| v.as_f64());
                            let model = event.data.get("model").and_then(|v| v.as_str());
                            accumulate_usage(&mut usage, input, output, cache, cost, model);
                        }
                    }
                    "tool.execution_start" => {
                        if let Some(start) = event.typed_data::<ToolExecutionStartData>() {
                            active_tool_calls
                                .insert(start.tool_call_id, start.tool_name.clone());
                            let msg = format_tool_start(
                                &start.tool_name,
                                start.arguments.as_ref(),
                            );
                            on_event(StreamEvent::Status(msg));
                        }
                    }
                    "tool.execution_complete" => {
                        if let Some(done) = event.typed_data::<ToolExecutionCompleteData>() {
                            let tool_name = active_tool_calls
                                .remove(&done.tool_call_id)
                                .unwrap_or_else(|| "tool".to_string());
                            if active_tool_calls.is_empty() {
                                watchdog
                                    .as_mut()
                                    .reset(tokio::time::Instant::now() + timeout_dur);
                            }
                            let err_msg = done.error.as_ref().map(|e| e.message.as_str());
                            if let Some(msg) =
                                format_tool_complete(&tool_name, done.success, err_msg)
                            {
                                on_event(StreamEvent::Status(msg));
                            }
                        }
                    }
                    "session.idle" => {
                        if *cancel_rx.borrow() {
                            return Err(StreamError::Cancelled);
                        }
                        let _ = parse_resilient_jsonl(&jsonl_buffer, |line| {
                            on_event(StreamEvent::JsonLine(line));
                        });
                        return Ok(StreamTurnResult { full_text, usage });
                    }
                    "session.error" => {
                        if event.is_transient_error() {
                            continue;
                        }
                        let msg = event
                            .typed_data::<SessionErrorData>()
                            .map(|d| d.message)
                            .or_else(|| {
                                event
                                    .data
                                    .get("message")
                                    .and_then(|v| v.as_str())
                                    .map(ToString::to_string)
                            })
                            .unwrap_or_else(|| "Unknown Copilot session error".to_string());
                        return Err(StreamError::SessionError(msg));
                    }
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accumulate_usage_sums_tokens_without_summing_cost_multiplier() {
        // Free model stays 0.0
        let mut free_usage = CopilotUsage::default();
        accumulate_usage(&mut free_usage, 100, 20, 10, Some(0.0), Some("gpt-4.1"));
        accumulate_usage(&mut free_usage, 50, 10, 5, Some(0.0), None);
        assert_eq!(free_usage.input_tokens, 150);
        assert_eq!(free_usage.output_tokens, 30);
        assert_eq!(free_usage.cache_read_tokens, 15);
        assert_eq!(free_usage.cost, 0.0);
        assert_eq!(free_usage.multiplier, Some(0.0));
        assert_eq!(free_usage.model.as_deref(), Some("gpt-4.1"));

        // 0.0 followed by 0.33 upgrades to 0.33
        let mut upgrade_usage = CopilotUsage::default();
        accumulate_usage(&mut upgrade_usage, 10, 5, 0, Some(0.0), None);
        accumulate_usage(&mut upgrade_usage, 20, 10, 0, Some(0.33), Some("haiku"));
        assert!((upgrade_usage.cost - 0.33).abs() < 1e-9);
        assert_eq!(upgrade_usage.multiplier, Some(0.33));

        // 1.0 followed by 0.0 or 1.0 retains first non-zero multiplier 1.0
        let mut paid_usage = CopilotUsage::default();
        accumulate_usage(&mut paid_usage, 100, 40, 0, Some(1.0), Some("claude-sonnet-4"));
        accumulate_usage(&mut paid_usage, 100, 40, 0, Some(1.0), None);
        accumulate_usage(&mut paid_usage, 50, 20, 0, Some(0.0), None);
        assert_eq!(paid_usage.input_tokens, 250);
        assert_eq!(paid_usage.output_tokens, 100);
        assert!((paid_usage.cost - 1.0).abs() < 1e-9);
        assert_eq!(paid_usage.multiplier, Some(1.0));
    }

    #[test]
    fn resolve_packaged_runtime_requires_wrapper_and_node_entry() {
        let dir = std::env::temp_dir().join(format!(
            "stitch_review_pkg_rt_{}",
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let rt_dir = dir.join("copilot-runtime");
        std::fs::create_dir_all(&rt_dir).unwrap();

        #[cfg(windows)]
        let wrapper = rt_dir.join("copilot-runtime.exe");
        #[cfg(not(windows))]
        let wrapper = rt_dir.join("copilot-runtime");

        assert_eq!(resolve_packaged_runtime(&dir), None);
        std::fs::write(&wrapper, b"bin").unwrap();
        assert_eq!(resolve_packaged_runtime(&dir), None);
        std::fs::write(rt_dir.join("runtime.node"), b"js").unwrap();
        assert_eq!(resolve_packaged_runtime(&dir), Some(wrapper));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn turn_cancel_slot_cancels_previous_and_respects_generation() {
        let slot = TurnCancelSlot::new();
        let (g1, rx1) = slot.begin_turn();
        assert!(!*rx1.borrow());

        // Starting a new turn cancels the prior turn's receiver
        let (_g2, rx2) = slot.begin_turn();
        assert!(*rx1.borrow());
        assert!(!*rx2.borrow());

        // Dropping stale g1 must NOT clear g2 from the slot
        drop(g1);
        assert!(slot.cancel_active());
        assert!(*rx2.borrow());
    }

    #[test]
    fn model_override_and_display_name_resolve_cleanly() {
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
        ];

        assert_eq!(resolve_model_override("gpt-5", "auto"), "gpt-5");
        assert_eq!(resolve_model_override("  ", "claude-sonnet-4"), "claude-sonnet-4");
        assert_eq!(resolve_model_override("", ""), "auto");

        assert_eq!(resolve_model_display_name(&models, ""), "Auto");
        assert_eq!(
            resolve_model_display_name(&models, "CLAUDE-SONNET-4"),
            "Claude Sonnet 4"
        );
        assert_eq!(resolve_model_display_name(&models, "custom-id"), "custom-id");
    }

    #[test]
    fn build_client_options_isolates_home_only_with_explicit_token() {
        let home = std::env::temp_dir().join(format!(
            "stitch_review_isolated_home_{}",
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));

        let with_tok = build_client_options(Some("gho_test_token"), Some(&home));
        assert_eq!(with_tok.base_directory.as_deref(), Some(home.as_path()));
        assert!(home.is_dir());

        let without_tok = build_client_options(None, Some(&home));
        assert_eq!(without_tok.base_directory, None);

        let blank_tok = build_client_options(Some("   "), Some(&home));
        assert_eq!(blank_tok.base_directory, None);

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn build_session_config_isolates_config_dir_and_disables_session_store() {
        let config_dir = PathBuf::from("/tmp/stitch-session-config-test");
        let work_dir = PathBuf::from("/tmp/stitch-worktree-test");

        let cfg = build_session_config(
            SessionOptions {
                model: Some("   ".to_string()),
                streaming: true,
                working_directory: Some(work_dir.clone()),
                tools: Vec::new(),
                available_tools: None,
            },
            config_dir.clone(),
        );

        assert_eq!(cfg.config_directory, Some(config_dir));
        assert_eq!(cfg.enable_session_store, Some(false));
        assert_eq!(cfg.model.as_deref(), Some("auto"));
        assert_eq!(cfg.working_directory, Some(work_dir));
        assert_eq!(
            cfg.trust_working_directory,
            Some(WorkingDirectoryTrust::Session)
        );
    }

    #[test]
    fn cleanup_stale_session_dirs_removes_only_other_pid_sessions() {
        let root = std::env::temp_dir().join(format!(
            "stitch_review_stale_sessions_{}",
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let other_pid = root.join("session-100-1");
        let current_pid = root.join("session-200-1");
        let malformed = root.join("session-bad");
        let unrelated = root.join("keep-me");

        std::fs::create_dir_all(&other_pid).unwrap();
        std::fs::create_dir_all(&current_pid).unwrap();
        std::fs::create_dir_all(&malformed).unwrap();
        std::fs::create_dir_all(&unrelated).unwrap();

        cleanup_stale_session_dirs(&root, 200);

        assert!(!other_pid.exists());
        assert!(!malformed.exists());
        assert!(current_pid.is_dir());
        assert!(unrelated.is_dir());

        let _ = std::fs::remove_dir_all(&root);
    }
}
