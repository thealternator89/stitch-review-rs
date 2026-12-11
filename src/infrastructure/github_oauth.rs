use std::fmt;
use std::sync::Arc;

use chrono::{Duration, Utc};
use serde::Deserialize;
use serde_json::Value;

use crate::domain::GitHubOAuthToken;
use crate::infrastructure::providers::build_http_client;
use crate::infrastructure::settings::SettingsStore;

pub const GITHUB_OAUTH_CLIENT_ID: &str = "Ov23liB4gYo4T05c0JY2";
const DEVICE_CODE_URL: &str = "https://github.com/login/device/code";
const ACCESS_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
const GITHUB_USER_URL: &str = "https://api.github.com/user";

pub fn resolve_github_client_id() -> String {
    if let Ok(runtime_id) = std::env::var("STITCH_GITHUB_CLIENT_ID") {
        let trimmed = runtime_id.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Some(compile_id) = option_env!("STITCH_GITHUB_CLIENT_ID") {
        let trimmed = compile_id.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    GITHUB_OAUTH_CLIENT_ID.to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub struct DeviceCodeResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
    #[serde(default = "default_interval")]
    pub interval: u64,
}

fn default_interval() -> u64 {
    5
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DevicePollResult {
    Pending,
    SlowDown(u64),
    Complete(GitHubOAuthToken),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshError {
    NoStoredToken,
    CannotRefresh(String),
    InvalidGrant(String),
    Transient(String),
}

impl fmt::Display for RefreshError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RefreshError::NoStoredToken => write!(f, "No GitHub OAuth token stored in Keychain."),
            RefreshError::CannotRefresh(msg) => write!(f, "Cannot refresh token: {msg}"),
            RefreshError::InvalidGrant(msg) => write!(f, "GitHub session expired: {msg}"),
            RefreshError::Transient(msg) => write!(f, "Transient GitHub OAuth error: {msg}"),
        }
    }
}

impl std::error::Error for RefreshError {}

pub struct GitHubAuthService {
    http: reqwest::Client,
    settings_store: Arc<SettingsStore>,
    refresh_lock: tokio::sync::Mutex<()>,
    client_id: String,
}

impl GitHubAuthService {
    pub fn new(settings_store: Arc<SettingsStore>) -> anyhow::Result<Self> {
        Ok(Self {
            http: build_http_client()?,
            settings_store,
            refresh_lock: tokio::sync::Mutex::new(()),
            client_id: resolve_github_client_id(),
        })
    }

    pub async fn request_device_code(
        &self,
        scope: Option<&str>,
    ) -> anyhow::Result<DeviceCodeResponse> {
        let body = {
            let mut form = url::form_urlencoded::Serializer::new(String::new());
            form.append_pair("client_id", &self.client_id);
            if let Some(sc) = scope
                && !sc.trim().is_empty()
            {
                form.append_pair("scope", sc.trim());
            }
            form.finish()
        };

        let resp = self
            .http
            .post(DEVICE_CODE_URL)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body)
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("GitHub device code request failed (HTTP {status}): {text}");
        }
        let parsed: DeviceCodeResponse = resp.json().await?;
        Ok(parsed)
    }

    pub async fn poll_device_token(
        &self,
        device_code: &str,
        current_interval: u64,
    ) -> anyhow::Result<DevicePollResult> {
        let body = {
            let mut form = url::form_urlencoded::Serializer::new(String::new());
            form.append_pair("client_id", &self.client_id);
            form.append_pair("device_code", device_code);
            form.append_pair("grant_type", "urn:ietf:params:oauth:grant-type:device_code");
            form.finish()
        };

        let resp = self
            .http
            .post(ACCESS_TOKEN_URL)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body)
            .send()
            .await?;
        let status = resp.status();
        let json: Value = resp.json().await.map_err(|e| {
            anyhow::anyhow!("GitHub OAuth token poll invalid JSON (HTTP {status}): {e}")
        })?;
        parse_device_poll_json(&json, current_interval)
    }

    pub async fn fetch_authenticated_login(&self, access_token: &str) -> anyhow::Result<String> {
        let resp = self
            .http
            .get(GITHUB_USER_URL)
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {access_token}"))
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header(reqwest::header::USER_AGENT, "Stitch-App")
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("GitHub /user check failed (HTTP {status}): {text}");
        }
        let json: Value = resp.json().await?;
        json.get("login")
            .and_then(|v| v.as_str())
            .map(ToString::to_string)
            .ok_or_else(|| anyhow::anyhow!("GitHub /user response missing login"))
    }

    pub async fn refresh_stored_token(
        &self,
        stale_access_token: Option<&str>,
    ) -> Result<GitHubOAuthToken, RefreshError> {
        let _guard = self.refresh_lock.lock().await;

        let store = self.settings_store.clone();
        let current = tokio::task::spawn_blocking(move || store.load_github_oauth_token())
            .await
            .map_err(|e| RefreshError::Transient(e.to_string()))?
            .map_err(|e| RefreshError::Transient(e.to_string()))?
            .ok_or(RefreshError::NoStoredToken)?;

        let now = Utc::now();
        // Single-flight short-circuit: another caller already rotated the token
        if let Some(stale) = stale_access_token
            && current.access_token != stale
            && !current.needs_refresh(now)
        {
            return Ok(current);
        }

        if !current.can_refresh(now) {
            return Err(RefreshError::CannotRefresh(
                "No valid refresh token available.".to_string(),
            ));
        }

        let refresh_token = current
            .refresh_token
            .as_deref()
            .ok_or_else(|| RefreshError::CannotRefresh("Missing refresh_token.".to_string()))?;

        let body = {
            let mut form = url::form_urlencoded::Serializer::new(String::new());
            form.append_pair("client_id", &self.client_id);
            form.append_pair("grant_type", "refresh_token");
            form.append_pair("refresh_token", refresh_token);
            form.finish()
        };

        let resp = self
            .http
            .post(ACCESS_TOKEN_URL)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body)
            .send()
            .await
            .map_err(|e| RefreshError::Transient(e.to_string()))?;

        let status = resp.status();
        let json: Value = resp
            .json()
            .await
            .map_err(|e| RefreshError::Transient(format!("HTTP {status}: {e}")))?;

        if let Some(err_code) = json.get("error").and_then(|v| v.as_str()) {
            let desc = json
                .get("error_description")
                .and_then(|v| v.as_str())
                .unwrap_or(err_code)
                .to_string();
            if matches!(
                err_code,
                "invalid_grant" | "bad_refresh_token" | "incorrect_client_credentials"
            ) {
                let store = self.settings_store.clone();
                let _ = tokio::task::spawn_blocking(move || store.delete_github_oauth_token()).await;
                return Err(RefreshError::InvalidGrant(desc));
            }
            return Err(RefreshError::Transient(desc));
        }

        if !status.is_success() {
            return Err(RefreshError::Transient(format!(
                "GitHub token refresh failed with HTTP {status}"
            )));
        }

        let refreshed = parse_oauth_token_response(&json, Utc::now())
            .map_err(|e| RefreshError::Transient(e.to_string()))?;

        let store = self.settings_store.clone();
        let to_save = refreshed.clone();
        tokio::task::spawn_blocking(move || store.save_github_oauth_token(&to_save))
            .await
            .map_err(|e| RefreshError::Transient(e.to_string()))?
            .map_err(|e| RefreshError::Transient(e.to_string()))?;

        Ok(refreshed)
    }
}

pub fn parse_device_poll_json(
    json: &Value,
    current_interval: u64,
) -> anyhow::Result<DevicePollResult> {
    if let Some(err_code) = json.get("error").and_then(|v| v.as_str()) {
        let desc = json
            .get("error_description")
            .and_then(|v| v.as_str())
            .unwrap_or(err_code);
        return match err_code {
            "authorization_pending" => Ok(DevicePollResult::Pending),
            "slow_down" => {
                let next = json
                    .get("interval")
                    .and_then(|v| v.as_u64())
                    .unwrap_or_else(|| current_interval.saturating_add(5));
                Ok(DevicePollResult::SlowDown(next.max(5)))
            }
            "expired_token" => anyhow::bail!("GitHub authorization code expired. Please try again."),
            "access_denied" => anyhow::bail!("GitHub authorization was denied by the user."),
            "device_flow_disabled" => {
                anyhow::bail!("GitHub OAuth Device Flow is disabled for this client.")
            }
            other => anyhow::bail!("GitHub OAuth error ({other}): {desc}"),
        };
    }

    let token = parse_oauth_token_response(json, Utc::now())?;
    Ok(DevicePollResult::Complete(token))
}

pub fn parse_oauth_token_response(
    json: &Value,
    now: chrono::DateTime<Utc>,
) -> anyhow::Result<GitHubOAuthToken> {
    let access_token = json
        .get("access_token")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("GitHub OAuth response missing access_token"))?
        .to_string();

    let token_type = json
        .get("token_type")
        .and_then(|v| v.as_str())
        .unwrap_or("bearer")
        .to_string();

    let scope = json
        .get("scope")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();

    let expires_at = json
        .get("expires_in")
        .and_then(|v| v.as_i64())
        .map(|secs| now + Duration::seconds(secs));

    let refresh_token = json
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let refresh_token_expires_at = json
        .get("refresh_token_expires_in")
        .and_then(|v| v.as_i64())
        .map(|secs| now + Duration::seconds(secs));

    Ok(GitHubOAuthToken {
        access_token,
        token_type,
        scope,
        expires_at,
        refresh_token,
        refresh_token_expires_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::settings::MemorySecretBackend;
    use serde_json::json;

    #[test]
    fn parses_device_poll_states_and_tokens() {
        assert_eq!(
            parse_device_poll_json(&json!({ "error": "authorization_pending" }), 5).unwrap(),
            DevicePollResult::Pending
        );
        assert_eq!(
            parse_device_poll_json(&json!({ "error": "slow_down" }), 5).unwrap(),
            DevicePollResult::SlowDown(10)
        );
        assert!(parse_device_poll_json(&json!({ "error": "expired_token" }), 5).is_err());
        assert!(parse_device_poll_json(&json!({ "error": "access_denied" }), 5).is_err());
        assert!(parse_device_poll_json(&json!({ "error": "device_flow_disabled" }), 5).is_err());

        let complete = parse_device_poll_json(
            &json!({
                "access_token": "ghu_abc123",
                "token_type": "bearer",
                "scope": "repo,read:user",
                "expires_in": 28800,
                "refresh_token": "ghr_xyz",
                "refresh_token_expires_in": 15897600
            }),
            5,
        )
        .unwrap();
        let DevicePollResult::Complete(tok) = complete else {
            panic!("expected Complete");
        };
        assert_eq!(tok.access_token, "ghu_abc123");
        assert!(tok.has_scope("repo"));
        assert!(tok.expires_at.is_some());
        assert_eq!(tok.refresh_token.as_deref(), Some("ghr_xyz"));
    }

    #[tokio::test]
    async fn refresh_stored_token_short_circuits_when_already_rotated() {
        let dir = std::env::temp_dir().join(format!(
            "stitch_review_oauth_{}",
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(SettingsStore::with_backend(
            dir.join("settings.json"),
            "stitch-review-test",
            Arc::new(MemorySecretBackend::new()),
        ));

        let rotated = GitHubOAuthToken {
            access_token: "fresh_token_2".into(),
            token_type: "bearer".into(),
            scope: "read:user".into(),
            expires_at: Some(Utc::now() + Duration::hours(4)),
            refresh_token: Some("ghr_refresh".into()),
            refresh_token_expires_at: Some(Utc::now() + Duration::days(30)),
        };
        store.save_github_oauth_token(&rotated).unwrap();

        let svc = GitHubAuthService::new(store).unwrap();
        let res = svc
            .refresh_stored_token(Some("stale_token_1"))
            .await
            .unwrap();
        assert_eq!(res.access_token, "fresh_token_2");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
