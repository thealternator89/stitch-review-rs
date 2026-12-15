use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub const MAX_PERSONAS: usize = 5;
pub const MAX_PERSONA_NAME_LEN: usize = 20;
pub const MAX_PERSONA_GUIDELINES_LEN: usize = 160;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ThemeMode {
    #[default]
    Auto,
    Light,
    Dark,
}

impl ThemeMode {
    pub fn label(self) -> &'static str {
        match self {
            ThemeMode::Auto => "Auto (System)",
            ThemeMode::Light => "Light",
            ThemeMode::Dark => "Dark",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AtlassianConfig {
    pub url: String,
    pub username: String,
    #[serde(skip)]
    pub token: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AzureDevOpsConfig {
    pub org: String,
    pub project: String,
    #[serde(skip)]
    pub pat: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GitHubConfig {
    pub owner: String,
    #[serde(skip)]
    pub token: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ConnectorsConfig {
    pub atlassian: AtlassianConfig,
    pub azure_dev_ops: AzureDevOpsConfig,
    pub github: GitHubConfig,
}

impl ConnectorsConfig {
    pub fn is_azure_configured(&self) -> bool {
        !self.azure_dev_ops.org.trim().is_empty()
            && self
                .azure_dev_ops
                .pat
                .as_deref()
                .is_some_and(|p| !p.trim().is_empty())
    }

    pub fn is_atlassian_configured(&self) -> bool {
        !self.atlassian.url.trim().is_empty()
            && self
                .atlassian
                .token
                .as_deref()
                .is_some_and(|t| !t.trim().is_empty())
    }

    pub fn is_github_configured(&self) -> bool {
        self.github
            .token
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SourcesConfig {
    pub issues: String,
    pub code: String,
    pub docs: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ReviewPersona {
    pub name: String,
    #[serde(alias = "content")]
    pub guidelines: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PrReviewerSettingsConfig {
    pub personas: Vec<ReviewPersona>,
    pub critic_enabled: bool,
}

impl Default for PrReviewerSettingsConfig {
    fn default() -> Self {
        Self {
            personas: Vec::new(),
            critic_enabled: true,
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct UpdateSettings {
    #[serde(default = "default_true")]
    pub auto_check: bool,
    #[serde(default = "default_true")]
    pub auto_download: bool,
    pub skipped_version: Option<String>,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        Self {
            auto_check: true,
            auto_download: true,
            skipped_version: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AppSettings {
    pub connectors: ConnectorsConfig,
    pub sources: SourcesConfig,
    pub copilot_model: String,
    pub theme: ThemeMode,
    pub git_worktree_base_dir: Option<PathBuf>,
    pub max_parallelism: Option<usize>,
    pub global_parallelism: Option<usize>,
    pub per_pr_parallelism: Option<usize>,
    pub default_repos_dir: Option<PathBuf>,
    pub auto_poll_interval_secs: Option<u64>,
    pub auto_review_enabled: bool,
    pub pr_reviewer: PrReviewerSettingsConfig,
    pub repo_paths: HashMap<String, PathBuf>,
    pub author_personas: HashMap<String, String>,
    #[serde(default = "default_true")]
    pub onboarding_completed: bool,
    pub updates: UpdateSettings,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            connectors: ConnectorsConfig::default(),
            sources: SourcesConfig {
                issues: "azureDevOps".to_string(),
                code: "azureDevOps".to_string(),
                docs: "atlassian".to_string(),
            },
            copilot_model: "auto".to_string(),
            theme: ThemeMode::Auto,
            git_worktree_base_dir: None,
            max_parallelism: None,
            global_parallelism: None,
            per_pr_parallelism: None,
            default_repos_dir: None,
            auto_poll_interval_secs: None,
            auto_review_enabled: false,
            pr_reviewer: PrReviewerSettingsConfig::default(),
            repo_paths: HashMap::new(),
            author_personas: HashMap::new(),
            onboarding_completed: false,
            updates: UpdateSettings::default(),
        }
    }
}

/// Optional secret updates passed alongside `AppSettings` when saving connectors.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecretUpdates {
    pub azure_pat: Option<String>,
    pub github_token: Option<String>,
    pub confluence_token: Option<String>,
}

/// Validates and normalizes review personas per spec §3.2.
pub fn validate_personas(personas: &[ReviewPersona]) -> Result<Vec<ReviewPersona>, String> {
    if personas.len() > MAX_PERSONAS {
        return Err(format!("Maximum of {MAX_PERSONAS} personas allowed."));
    }

    let mut seen = HashSet::new();
    let mut normalized = Vec::with_capacity(personas.len());

    for (idx, persona) in personas.iter().enumerate() {
        let name = persona.name.trim().to_string();
        if name.is_empty() {
            return Err(format!("Persona #{} name cannot be empty.", idx + 1));
        }
        if name.eq_ignore_ascii_case("none") {
            return Err("\"None\" is reserved and cannot be used as a persona name.".to_string());
        }
        if name.chars().count() > MAX_PERSONA_NAME_LEN {
            return Err(format!(
                "Persona \"{name}\" exceeds {MAX_PERSONA_NAME_LEN} characters."
            ));
        }
        let lower = name.to_lowercase();
        if !seen.insert(lower) {
            return Err(format!("Duplicate persona name: \"{name}\"."));
        }

        let guidelines = persona
            .guidelines
            .replace(['\r', '\n'], " ")
            .trim()
            .to_string();
        if guidelines.is_empty() {
            return Err(format!("Persona \"{name}\" guidelines cannot be empty."));
        }
        if guidelines.chars().count() > MAX_PERSONA_GUIDELINES_LEN {
            return Err(format!(
                "Persona \"{name}\" guidelines exceed {MAX_PERSONA_GUIDELINES_LEN} characters."
            ));
        }

        normalized.push(ReviewPersona { name, guidelines });
    }

    Ok(normalized)
}

/// Looks up a remembered local repo path by exact name, then case-insensitive fallback.
pub fn lookup_remembered_repo_path(settings: &AppSettings, repo_name: &str) -> Option<PathBuf> {
    let trimmed = repo_name.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(exact) = settings.repo_paths.get(trimmed) {
        return Some(exact.clone());
    }
    settings
        .repo_paths
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(trimmed))
        .map(|(_, v)| v.clone())
}

/// Looks up a remembered persona for a PR author, verifying it still exists in `personas`.
pub fn lookup_remembered_author_persona(settings: &AppSettings, author_key: &str) -> String {
    let trimmed = author_key.trim();
    if trimmed.is_empty() {
        return "None".to_string();
    }
    let found = settings
        .author_personas
        .get(trimmed)
        .or_else(|| {
            settings
                .author_personas
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(trimmed))
                .map(|(_, v)| v)
        })
        .map(String::as_str);

    match found {
        Some(name)
            if name.eq_ignore_ascii_case("none")
                || settings
                    .pr_reviewer
                    .personas
                    .iter()
                    .any(|p| p.name.eq_ignore_ascii_case(name)) =>
        {
            name.to_string()
        }
        _ => "None".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_never_serialized_to_json() {
        let mut settings = AppSettings::default();
        settings.connectors.azure_dev_ops.org = "my-org".into();
        settings.connectors.azure_dev_ops.pat = Some("super-secret-pat".into());
        settings.connectors.github.token = Some("ghp_secret_token".into());
        settings.connectors.atlassian.token = Some("conf_secret".into());

        let json = serde_json::to_string_pretty(&settings).unwrap();
        assert!(!json.contains("super-secret-pat"));
        assert!(!json.contains("ghp_secret_token"));
        assert!(!json.contains("conf_secret"));
    }

    #[test]
    fn persona_validation_enforces_rules() {
        assert!(validate_personas(&[ReviewPersona {
            name: "None".into(),
            guidelines: "test".into(),
        }])
        .is_err());

        assert!(validate_personas(&[
            ReviewPersona {
                name: "Strict".into(),
                guidelines: "line1\nline2".into(),
            },
            ReviewPersona {
                name: "strict".into(),
                guidelines: "dup".into(),
            },
        ])
        .is_err());

        let valid = validate_personas(&[ReviewPersona {
            name: " Mentor ".into(),
            guidelines: "Explain\nwhy clearly".into(),
        }])
        .unwrap();
        assert_eq!(valid[0].name, "Mentor");
        assert_eq!(valid[0].guidelines, "Explain why clearly");
    }

    #[test]
    fn onboarding_completed_defaults_false_for_new_and_true_for_legacy_json() {
        assert!(!AppSettings::default().onboarding_completed);

        let legacy: AppSettings = serde_json::from_str("{}").unwrap();
        assert!(legacy.onboarding_completed);

        let explicit_false: AppSettings =
            serde_json::from_str(r#"{"onboardingCompleted": false}"#).unwrap();
        assert!(!explicit_false.onboarding_completed);

        let explicit_true: AppSettings =
            serde_json::from_str(r#"{"onboardingCompleted": true}"#).unwrap();
        assert!(explicit_true.onboarding_completed);
    }

    #[test]
    fn auto_review_enabled_defaults_false_and_round_trips() {
        assert!(!AppSettings::default().auto_review_enabled);
        let legacy: AppSettings = serde_json::from_str("{}").unwrap();
        assert!(!legacy.auto_review_enabled);

        let enabled = AppSettings {
            auto_review_enabled: true,
            ..Default::default()
        };
        let json = serde_json::to_string(&enabled).unwrap();
        let decoded: AppSettings = serde_json::from_str(&json).unwrap();
        assert!(decoded.auto_review_enabled);
    }
}
