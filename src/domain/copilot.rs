use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq)]
pub struct CopilotModelInfo {
    pub id: String,
    pub name: String,
    pub billing_multiplier: Option<f64>,
}

impl CopilotModelInfo {
    pub fn multiplier_label(&self) -> String {
        match self.billing_multiplier {
            None => "—".to_string(),
            Some(m) if (m - 0.0).abs() < f64::EPSILON => "0x".to_string(),
            Some(m) if m.fract().abs() < 1e-9 => format!("{}x", m.round() as i64),
            Some(m) => {
                let s = format!("{m:.2}");
                let trimmed = s.trim_end_matches('0').trim_end_matches('.');
                format!("{trimmed}x")
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopilotUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cost: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multiplier: Option<f64>,
    pub model: Option<String>,
    pub phases: Option<Vec<PhaseUsage>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhaseUsage {
    pub phase_title: String,
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cost: f64,
    pub multiplier: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageTelemetrySummary {
    pub session_count: usize,
    pub reviewed_pr_count: usize,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cache_read_tokens: u64,
    pub total_cost: f64,
}

pub fn lookup_model_billing_multiplier(
    models: &[CopilotModelInfo],
    model_id: &str,
) -> Option<f64> {
    let trimmed = model_id.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        return None;
    }
    models
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(trimmed) || m.name.eq_ignore_ascii_case(trimmed))
        .and_then(|m| m.billing_multiplier)
}

pub fn resolve_billing_multiplier(
    models: &[CopilotModelInfo],
    model_id: &str,
    reported_multiplier: Option<f64>,
) -> f64 {
    reported_multiplier
        .or_else(|| lookup_model_billing_multiplier(models, model_id))
        .unwrap_or(1.0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CopilotAuthSource {
    GitHubOAuth,
    ImplicitCli,
}

impl CopilotAuthSource {
    pub fn label(self) -> &'static str {
        match self {
            CopilotAuthSource::GitHubOAuth => "GitHub Sign-In (Keychain)",
            CopilotAuthSource::ImplicitCli => "CLI (gh / copilot)",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitHubOAuthToken {
    pub access_token: String,
    pub token_type: String,
    pub scope: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub refresh_token: Option<String>,
    pub refresh_token_expires_at: Option<DateTime<Utc>>,
}

impl GitHubOAuthToken {
    pub fn needs_refresh(&self, now: DateTime<Utc>) -> bool {
        self.expires_at
            .is_some_and(|exp| now + Duration::minutes(5) >= exp)
    }

    pub fn can_refresh(&self, now: DateTime<Utc>) -> bool {
        self.refresh_token
            .as_deref()
            .is_some_and(|rt| !rt.trim().is_empty())
            && self.refresh_token_expires_at.is_none_or(|exp| exp > now)
    }

    pub fn has_scope(&self, required: &str) -> bool {
        self.scope
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .any(|s| s.eq_ignore_ascii_case(required))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopilotAuthInfo {
    pub is_authenticated: bool,
    pub auth_source: Option<CopilotAuthSource>,
    pub login: Option<String>,
    pub auth_type: Option<String>,
    pub host: Option<String>,
    pub status_message: Option<String>,
    pub cli_version: Option<String>,
    pub protocol_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopilotAuthStatus {
    Checking,
    Connected(CopilotAuthInfo),
    Disconnected {
        info: Option<CopilotAuthInfo>,
        error: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitHubLoginState {
    Idle,
    RequestingCode,
    AwaitingAuthorization {
        user_code: String,
        verification_uri: String,
        expires_at: DateTime<Utc>,
        copied: bool,
    },
    Verifying,
    Failed(String),
}

pub fn system_cpu_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

pub fn max_parallelism_limit(cpu_count: usize) -> usize {
    if cpu_count < 4 { 1 } else { cpu_count - 2 }
}

pub fn default_parallelism(cpu_count: usize) -> usize {
    if cpu_count < 4 {
        1
    } else {
        (cpu_count / 2).clamp(1, cpu_count - 2)
    }
}

pub fn resolve_effective_parallelism(
    preferred: Option<usize>,
    settings_limit: Option<usize>,
    cpu_count: usize,
) -> usize {
    if cpu_count < 4 {
        return 1;
    }
    let max_limit = max_parallelism_limit(cpu_count);
    preferred
        .or(settings_limit)
        .filter(|&v| (1..=max_limit).contains(&v))
        .unwrap_or_else(|| default_parallelism(cpu_count))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiplier_labels_format_cleanly() {
        let m0 = CopilotModelInfo {
            id: "gpt-4.1".into(),
            name: "GPT-4.1".into(),
            billing_multiplier: Some(0.0),
        };
        let m1 = CopilotModelInfo {
            id: "sonnet".into(),
            name: "Sonnet".into(),
            billing_multiplier: Some(1.0),
        };
        let m_frac = CopilotModelInfo {
            id: "haiku".into(),
            name: "Haiku".into(),
            billing_multiplier: Some(0.33),
        };
        let m_none = CopilotModelInfo {
            id: "auto".into(),
            name: "Auto".into(),
            billing_multiplier: None,
        };
        assert_eq!(m0.multiplier_label(), "0x");
        assert_eq!(m1.multiplier_label(), "1x");
        assert_eq!(m_frac.multiplier_label(), "0.33x");
        assert_eq!(m_none.multiplier_label(), "—");
    }

    #[test]
    fn parallelism_formulas_match_spec() {
        assert_eq!(max_parallelism_limit(2), 1);
        assert_eq!(default_parallelism(2), 1);
        assert_eq!(resolve_effective_parallelism(Some(4), None, 2), 1);

        assert_eq!(max_parallelism_limit(8), 6);
        assert_eq!(default_parallelism(8), 4);
        assert_eq!(resolve_effective_parallelism(Some(2), Some(5), 8), 2);
        assert_eq!(resolve_effective_parallelism(Some(99), Some(5), 8), 4);
        assert_eq!(resolve_effective_parallelism(None, Some(5), 8), 5);
    }
}
