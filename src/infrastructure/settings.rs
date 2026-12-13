use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Context as _;

use crate::domain::{
    AppSettings, GitHubOAuthToken, MAX_PERSONAS, ReviewPersona, SecretUpdates, validate_personas,
};
use crate::infrastructure::constants::{
    KEYCHAIN_AZURE_PAT, KEYCHAIN_CONFLUENCE_TOKEN, KEYCHAIN_GITHUB_OAUTH_TOKEN,
    KEYCHAIN_GITHUB_TOKEN, KEYCHAIN_SERVICE, STITCH_KEYCHAIN_SERVICE,
};

pub fn home_dir() -> PathBuf {
    if let Some(user_dirs) = directories::UserDirs::new() {
        return user_dirs.home_dir().to_path_buf();
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
        && !home.is_empty()
    {
        return PathBuf::from(home);
    }
    PathBuf::from(".")
}

pub fn default_data_local_dir() -> PathBuf {
    directories::ProjectDirs::from("com", "stitch", "StitchReview")
        .map(|p| p.data_local_dir().to_path_buf())
        .unwrap_or_else(|| home_dir().join(".stitch-review"))
}

pub fn default_settings_path() -> PathBuf {
    default_data_local_dir().join("settings.json")
}

pub fn default_stitch_rs_settings_path() -> Option<PathBuf> {
    if let Some(proj) = directories::ProjectDirs::from("com", "stitch", "Stitch") {
        let candidate = proj.data_local_dir().join("settings.json");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let fallback = home_dir().join(".stitch").join("settings.json");
    if fallback.is_file() {
        return Some(fallback);
    }
    None
}

/// Checks whether a `stitch-rs` `settings.json` exists on disk without reading its contents or keychain.
pub fn has_stitch_config() -> bool {
    default_stitch_rs_settings_path().is_some()
}

pub trait SecretBackend: Send + Sync {
    fn get_secret(&self, service: &str, key: &str) -> anyhow::Result<Option<String>>;
    fn set_secret(&self, service: &str, key: &str, value: &str) -> anyhow::Result<()>;
    fn delete_secret(&self, service: &str, key: &str) -> anyhow::Result<()>;
}

#[derive(Debug, Default)]
pub struct OsKeyringBackend;

impl SecretBackend for OsKeyringBackend {
    fn get_secret(&self, service: &str, key: &str) -> anyhow::Result<Option<String>> {
        let entry = keyring::Entry::new(service, key)
            .with_context(|| format!("failed to open keyring entry {service}/{key}"))?;
        match entry.get_password() {
            Ok(pw) => Ok(Some(pw)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(anyhow::anyhow!(
                "failed to read keyring entry {service}/{key}: {err}"
            )),
        }
    }

    fn set_secret(&self, service: &str, key: &str, value: &str) -> anyhow::Result<()> {
        let entry = keyring::Entry::new(service, key)
            .with_context(|| format!("failed to open keyring entry {service}/{key}"))?;
        entry
            .set_password(value)
            .with_context(|| format!("failed to write keyring entry {service}/{key}"))
    }

    fn delete_secret(&self, service: &str, key: &str) -> anyhow::Result<()> {
        let entry = keyring::Entry::new(service, key)
            .with_context(|| format!("failed to open keyring entry {service}/{key}"))?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(err) => Err(anyhow::anyhow!(
                "failed to delete keyring entry {service}/{key}: {err}"
            )),
        }
    }
}

#[derive(Debug, Default)]
#[allow(dead_code)]
pub struct MemorySecretBackend {
    store: Mutex<HashMap<(String, String), String>>,
}

impl MemorySecretBackend {
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self::default()
    }
}

impl SecretBackend for MemorySecretBackend {
    fn get_secret(&self, service: &str, key: &str) -> anyhow::Result<Option<String>> {
        let guard = self.store.lock().expect("memory secret mutex poisoned");
        Ok(guard
            .get(&(service.to_string(), key.to_string()))
            .cloned())
    }

    fn set_secret(&self, service: &str, key: &str, value: &str) -> anyhow::Result<()> {
        let mut guard = self.store.lock().expect("memory secret mutex poisoned");
        guard.insert((service.to_string(), key.to_string()), value.to_string());
        Ok(())
    }

    fn delete_secret(&self, service: &str, key: &str) -> anyhow::Result<()> {
        let mut guard = self.store.lock().expect("memory secret mutex poisoned");
        guard.remove(&(service.to_string(), key.to_string()));
        Ok(())
    }
}

fn normalize_opt_secret(secret: Option<String>) -> Option<String> {
    secret.and_then(|s| {
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    })
}

fn normalize_opt_path(path: Option<PathBuf>) -> Option<PathBuf> {
    path.and_then(|p| {
        let trimmed = p.to_string_lossy().trim().to_string();
        (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
    })
}

pub fn trim_settings(settings: &mut AppSettings) {
    settings.connectors.atlassian.url = settings.connectors.atlassian.url.trim().to_string();
    settings.connectors.atlassian.username =
        settings.connectors.atlassian.username.trim().to_string();
    settings.connectors.atlassian.token =
        normalize_opt_secret(settings.connectors.atlassian.token.take());

    settings.connectors.azure_dev_ops.org =
        settings.connectors.azure_dev_ops.org.trim().to_string();
    settings.connectors.azure_dev_ops.project =
        settings.connectors.azure_dev_ops.project.trim().to_string();
    settings.connectors.azure_dev_ops.pat =
        normalize_opt_secret(settings.connectors.azure_dev_ops.pat.take());

    settings.connectors.github.owner = settings.connectors.github.owner.trim().to_string();
    settings.connectors.github.token = normalize_opt_secret(settings.connectors.github.token.take());

    settings.sources.issues = settings.sources.issues.trim().to_string();
    settings.sources.code = settings.sources.code.trim().to_string();
    settings.sources.docs = settings.sources.docs.trim().to_string();

    let model = settings.copilot_model.trim().to_string();
    settings.copilot_model = if model.is_empty() {
        "auto".to_string()
    } else {
        model
    };

    settings.git_worktree_base_dir = normalize_opt_path(settings.git_worktree_base_dir.take());
    settings.default_repos_dir = normalize_opt_path(settings.default_repos_dir.take());

    for persona in &mut settings.pr_reviewer.personas {
        persona.name = persona.name.trim().to_string();
        persona.guidelines = persona
            .guidelines
            .replace(['\r', '\n'], " ")
            .trim()
            .to_string();
    }

    let cleaned_repos: HashMap<String, PathBuf> = settings
        .repo_paths
        .drain()
        .filter_map(|(k, v)| {
            let key = k.trim().to_string();
            let path = normalize_opt_path(Some(v))?;
            (!key.is_empty()).then_some((key, path))
        })
        .collect();
    settings.repo_paths = cleaned_repos;

    let cleaned_personas: HashMap<String, String> = settings
        .author_personas
        .drain()
        .filter_map(|(k, v)| {
            let key = k.trim().to_string();
            let val = v.trim().to_string();
            (!key.is_empty() && !val.is_empty()).then_some((key, val))
        })
        .collect();
    settings.author_personas = cleaned_personas;

    settings.updates.skipped_version = settings
        .updates
        .skipped_version
        .take()
        .and_then(|raw| {
            let trimmed = raw.trim();
            let stripped = trimmed.strip_prefix('v').unwrap_or(trimmed).trim();
            if stripped.is_empty() {
                None
            } else {
                Some(stripped.to_string())
            }
        });
}

pub struct SettingsStore {
    settings_path: PathBuf,
    keychain_service: String,
    secrets: Arc<dyn SecretBackend>,
}

impl Default for SettingsStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SettingsStore {
    pub fn new() -> Self {
        Self {
            settings_path: default_settings_path(),
            keychain_service: KEYCHAIN_SERVICE.to_string(),
            secrets: Arc::new(OsKeyringBackend),
        }
    }

    #[allow(dead_code)]
    pub fn with_backend(
        settings_path: PathBuf,
        keychain_service: impl Into<String>,
        secrets: Arc<dyn SecretBackend>,
    ) -> Self {
        Self {
            settings_path,
            keychain_service: keychain_service.into(),
            secrets,
        }
    }

    #[allow(dead_code)]
    pub fn settings_path(&self) -> &Path {
        &self.settings_path
    }

    pub fn load(&self) -> anyhow::Result<AppSettings> {
        let mut settings = if self.settings_path.is_file() {
            match std::fs::read_to_string(&self.settings_path) {
                Ok(raw) => match serde_json::from_str::<AppSettings>(&raw) {
                    Ok(parsed) => parsed,
                    Err(err) => {
                        eprintln!(
                            "Warning: failed to parse settings at {}: {err}; using defaults",
                            self.settings_path.display()
                        );
                        AppSettings::default()
                    }
                },
                Err(err) => {
                    eprintln!(
                        "Warning: failed to read settings at {}: {err}; using defaults",
                        self.settings_path.display()
                    );
                    AppSettings::default()
                }
            }
        } else {
            AppSettings::default()
        };

        settings.connectors.azure_dev_ops.pat = self.read_secret_warn(KEYCHAIN_AZURE_PAT);
        settings.connectors.github.token = self.read_secret_warn(KEYCHAIN_GITHUB_TOKEN);
        settings.connectors.atlassian.token = self.read_secret_warn(KEYCHAIN_CONFLUENCE_TOKEN);

        trim_settings(&mut settings);
        Ok(settings)
    }

    pub fn save_with_secrets(
        &self,
        mut settings: AppSettings,
        updates: SecretUpdates,
    ) -> anyhow::Result<AppSettings> {
        let valid_personas = validate_personas(&settings.pr_reviewer.personas)
            .map_err(|msg| anyhow::anyhow!(msg))?;
        settings.pr_reviewer.personas = valid_personas;

        settings.connectors.azure_dev_ops.pat = self.apply_secret_update(
            KEYCHAIN_AZURE_PAT,
            updates.azure_pat,
            settings.connectors.azure_dev_ops.pat,
        )?;
        settings.connectors.github.token = self.apply_secret_update(
            KEYCHAIN_GITHUB_TOKEN,
            updates.github_token,
            settings.connectors.github.token,
        )?;
        settings.connectors.atlassian.token = self.apply_secret_update(
            KEYCHAIN_CONFLUENCE_TOKEN,
            updates.confluence_token,
            settings.connectors.atlassian.token,
        )?;

        trim_settings(&mut settings);
        self.write_settings_atomic(&settings)?;
        Ok(settings)
    }

    pub fn remember_repo_path(&self, repo_name: &str, path: PathBuf) -> anyhow::Result<AppSettings> {
        let trimmed_name = repo_name.trim();
        if trimmed_name.is_empty() {
            anyhow::bail!("Repository name cannot be empty.");
        }
        let mut settings = self.load()?;
        let existing_key = settings
            .repo_paths
            .keys()
            .find(|k| k.eq_ignore_ascii_case(trimmed_name))
            .cloned();
        if let Some(old_key) = existing_key
            && old_key != trimmed_name
        {
            settings.repo_paths.remove(&old_key);
        }
        settings.repo_paths.insert(trimmed_name.to_string(), path);
        self.save_with_secrets(settings, SecretUpdates::default())
    }

    pub fn remember_author_persona(
        &self,
        author_key: &str,
        persona_name: &str,
    ) -> anyhow::Result<AppSettings> {
        let trimmed_author = author_key.trim();
        if trimmed_author.is_empty() {
            anyhow::bail!("Author key cannot be empty.");
        }
        let mut settings = self.load()?;
        let existing_key = settings
            .author_personas
            .keys()
            .find(|k| k.eq_ignore_ascii_case(trimmed_author))
            .cloned();
        if let Some(old_key) = existing_key
            && old_key != trimmed_author
        {
            settings.author_personas.remove(&old_key);
        }
        let trimmed_persona = persona_name.trim();
        if trimmed_persona.is_empty() {
            settings.author_personas.remove(trimmed_author);
        } else {
            settings
                .author_personas
                .insert(trimmed_author.to_string(), trimmed_persona.to_string());
        }
        self.save_with_secrets(settings, SecretUpdates::default())
    }

    #[allow(dead_code)]
    pub fn load_github_oauth_token(&self) -> anyhow::Result<Option<GitHubOAuthToken>> {
        let Some(raw) = self
            .secrets
            .get_secret(&self.keychain_service, KEYCHAIN_GITHUB_OAUTH_TOKEN)?
        else {
            return Ok(None);
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let parsed = serde_json::from_str::<GitHubOAuthToken>(trimmed)
            .context("failed to parse stored GitHub OAuth token")?;
        Ok(Some(parsed))
    }

    #[allow(dead_code)]
    pub fn save_github_oauth_token(&self, token: &GitHubOAuthToken) -> anyhow::Result<()> {
        let json = serde_json::to_string(token)?;
        self.secrets
            .set_secret(&self.keychain_service, KEYCHAIN_GITHUB_OAUTH_TOKEN, &json)
    }

    pub fn delete_github_oauth_token(&self) -> anyhow::Result<()> {
        self.secrets
            .delete_secret(&self.keychain_service, KEYCHAIN_GITHUB_OAUTH_TOKEN)
    }

    pub fn import_from_stitch(&self) -> anyhow::Result<(AppSettings, String)> {
        let stitch_path = default_stitch_rs_settings_path();
        self.import_from_stitch_from(stitch_path.as_deref(), STITCH_KEYCHAIN_SERVICE)
    }

    pub fn import_from_stitch_from(
        &self,
        stitch_settings_path: Option<&Path>,
        stitch_keychain_service: &str,
    ) -> anyhow::Result<(AppSettings, String)> {
        let stitch_settings: Option<AppSettings> = match stitch_settings_path {
            Some(path) if path.is_file() => {
                let raw = std::fs::read_to_string(path).with_context(|| {
                    format!("failed to read Stitch settings at {}", path.display())
                })?;
                let mut parsed = serde_json::from_str::<AppSettings>(&raw).with_context(|| {
                    format!("failed to parse Stitch settings at {}", path.display())
                })?;
                trim_settings(&mut parsed);
                Some(parsed)
            }
            _ => None,
        };

        let az_pat = self.read_secret_from(stitch_keychain_service, KEYCHAIN_AZURE_PAT);
        let gh_token = self.read_secret_from(stitch_keychain_service, KEYCHAIN_GITHUB_TOKEN);
        let conf_token = self.read_secret_from(stitch_keychain_service, KEYCHAIN_CONFLUENCE_TOKEN);
        let oauth_token = self.read_secret_from(stitch_keychain_service, KEYCHAIN_GITHUB_OAUTH_TOKEN);

        if stitch_settings.is_none()
            && az_pat.is_none()
            && gh_token.is_none()
            && conf_token.is_none()
            && oauth_token.is_none()
        {
            anyhow::bail!("No Stitch settings or credentials found to import.");
        }

        let mut current = self.load()?;
        let mut imported_connectors = 0usize;
        let mut imported_personas = 0usize;
        let mut imported_repos = 0usize;

        if let Some(src) = stitch_settings {
            if !src.connectors.azure_dev_ops.org.is_empty() {
                current.connectors.azure_dev_ops.org = src.connectors.azure_dev_ops.org;
                if !src.connectors.azure_dev_ops.project.is_empty() {
                    current.connectors.azure_dev_ops.project = src.connectors.azure_dev_ops.project;
                }
                imported_connectors += 1;
            }
            if !src.connectors.github.owner.is_empty() {
                current.connectors.github.owner = src.connectors.github.owner;
                imported_connectors += 1;
            }
            if !src.connectors.atlassian.url.is_empty() {
                current.connectors.atlassian.url = src.connectors.atlassian.url;
                if !src.connectors.atlassian.username.is_empty() {
                    current.connectors.atlassian.username = src.connectors.atlassian.username;
                }
                imported_connectors += 1;
            }

            if !src.sources.code.is_empty() {
                current.sources.code = src.sources.code;
            }
            if !src.sources.issues.is_empty() {
                current.sources.issues = src.sources.issues;
            }
            if !src.sources.docs.is_empty() {
                current.sources.docs = src.sources.docs;
            }
            if !src.copilot_model.is_empty() && src.copilot_model != "auto" {
                current.copilot_model = src.copilot_model;
            }
            if current.git_worktree_base_dir.is_none() && src.git_worktree_base_dir.is_some() {
                current.git_worktree_base_dir = src.git_worktree_base_dir;
            }

            let mut existing_names: HashSet<String> = current
                .pr_reviewer
                .personas
                .iter()
                .map(|p| p.name.to_lowercase())
                .collect();
            for p in src.pr_reviewer.personas {
                if current.pr_reviewer.personas.len() >= MAX_PERSONAS {
                    break;
                }
                let lower = p.name.to_lowercase();
                if existing_names.insert(lower) {
                    current.pr_reviewer.personas.push(ReviewPersona {
                        name: p.name,
                        guidelines: p.guidelines,
                    });
                    imported_personas += 1;
                }
            }

            for (repo, path) in src.repo_paths {
                if !current
                    .repo_paths
                    .keys()
                    .any(|k| k.eq_ignore_ascii_case(&repo))
                {
                    current.repo_paths.insert(repo, path);
                    imported_repos += 1;
                }
            }

            for (author, persona) in src.author_personas {
                if !current
                    .author_personas
                    .keys()
                    .any(|k| k.eq_ignore_ascii_case(&author))
                {
                    current.author_personas.insert(author, persona);
                }
            }
        }

        let mut secrets_count = 0usize;
        if az_pat.is_some() {
            secrets_count += 1;
        }
        if gh_token.is_some() {
            secrets_count += 1;
        }
        if conf_token.is_some() {
            secrets_count += 1;
        }

        if let Some(ref oauth_json) = oauth_token {
            self.secrets.set_secret(
                &self.keychain_service,
                KEYCHAIN_GITHUB_OAUTH_TOKEN,
                oauth_json,
            )?;
            secrets_count += 1;
        }

        let updates = SecretUpdates {
            azure_pat: az_pat,
            github_token: gh_token,
            confluence_token: conf_token,
        };

        let saved = self.save_with_secrets(current, updates)?;
        let summary = format!(
            "Imported {imported_connectors} connector(s), {secrets_count} credential(s), {imported_personas} persona(s), and {imported_repos} repo mapping(s) from Stitch."
        );
        Ok((saved, summary))
    }

    fn read_secret_warn(&self, key: &str) -> Option<String> {
        self.read_secret_from(&self.keychain_service, key)
    }

    fn read_secret_from(&self, service: &str, key: &str) -> Option<String> {
        match self.secrets.get_secret(service, key) {
            Ok(val) => normalize_opt_secret(val),
            Err(err) => {
                eprintln!("Warning: keychain read failed for {service}/{key}: {err}");
                None
            }
        }
    }

    fn apply_secret_update(
        &self,
        key: &str,
        update: Option<String>,
        existing_in_struct: Option<String>,
    ) -> anyhow::Result<Option<String>> {
        match update {
            Some(val) => {
                let trimmed = val.trim();
                if trimmed.is_empty() {
                    self.secrets.delete_secret(&self.keychain_service, key)?;
                    Ok(None)
                } else {
                    self.secrets
                        .set_secret(&self.keychain_service, key, trimmed)?;
                    Ok(Some(trimmed.to_string()))
                }
            }
            None => {
                if let Some(existing) = normalize_opt_secret(existing_in_struct) {
                    Ok(Some(existing))
                } else {
                    Ok(self.read_secret_warn(key))
                }
            }
        }
    }

    fn write_settings_atomic(&self, settings: &AppSettings) -> anyhow::Result<()> {
        if let Some(parent) = self.settings_path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("failed to create settings directory {}", parent.display())
            })?;
        }
        let json = serde_json::to_string_pretty(settings)?;
        let tmp_path = self.settings_path.with_extension("json.tmp");
        std::fs::write(&tmp_path, json).with_context(|| {
            format!("failed to write temporary settings {}", tmp_path.display())
        })?;
        std::fs::rename(&tmp_path, &self.settings_path).with_context(|| {
            format!(
                "failed to replace settings file {}",
                self.settings_path.display()
            )
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "stitch_review_settings_{name}_{}",
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn save_and_load_roundtrip_keeps_secrets_out_of_json() {
        let dir = temp_dir("roundtrip");
        let settings_path = dir.join("settings.json");
        let secrets = Arc::new(MemorySecretBackend::new());
        let store = SettingsStore::with_backend(settings_path.clone(), "stitch-review-test", secrets);

        let mut settings = AppSettings::default();
        settings.connectors.azure_dev_ops.org = " my-org ".into();
        settings.connectors.azure_dev_ops.project = " my-proj ".into();
        settings.copilot_model = "   ".into();
        settings.pr_reviewer.personas = vec![ReviewPersona {
            name: " Strict ".into(),
            guidelines: "Check\nerrors".into(),
        }];

        let saved = store
            .save_with_secrets(
                settings,
                SecretUpdates {
                    azure_pat: Some("  az-pat-123  ".into()),
                    github_token: Some("gh-tok-456".into()),
                    confluence_token: None,
                },
            )
            .unwrap();

        assert_eq!(saved.connectors.azure_dev_ops.org, "my-org");
        assert_eq!(saved.copilot_model, "auto");
        assert_eq!(saved.connectors.azure_dev_ops.pat.as_deref(), Some("az-pat-123"));
        assert_eq!(saved.connectors.github.token.as_deref(), Some("gh-tok-456"));

        let on_disk = std::fs::read_to_string(&settings_path).unwrap();
        assert!(!on_disk.contains("az-pat-123"));
        assert!(!on_disk.contains("gh-tok-456"));

        let reloaded = store.load().unwrap();
        assert_eq!(reloaded.connectors.azure_dev_ops.org, "my-org");
        assert_eq!(
            reloaded.connectors.azure_dev_ops.pat.as_deref(),
            Some("az-pat-123")
        );
        assert_eq!(
            reloaded.connectors.github.token.as_deref(),
            Some("gh-tok-456")
        );
        assert_eq!(reloaded.pr_reviewer.personas[0].name, "Strict");
        assert_eq!(reloaded.pr_reviewer.personas[0].guidelines, "Check errors");

        // Whitespace secret update deletes credential from keychain
        let cleared = store
            .save_with_secrets(
                reloaded,
                SecretUpdates {
                    azure_pat: Some("   ".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(cleared.connectors.azure_dev_ops.pat.is_none());
        assert_eq!(cleared.connectors.github.token.as_deref(), Some("gh-tok-456"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remember_repo_path_and_author_persona_persist_case_insensitively() {
        let dir = temp_dir("remember");
        let store = SettingsStore::with_backend(
            dir.join("settings.json"),
            "stitch-review-test",
            Arc::new(MemorySecretBackend::new()),
        );

        store
            .remember_repo_path("MyRepo", PathBuf::from("/tmp/repo1"))
            .unwrap();
        store
            .remember_repo_path("myrepo", PathBuf::from("/tmp/repo2"))
            .unwrap();
        store
            .remember_author_persona("alice@example.com", "Strict")
            .unwrap();

        let loaded = store.load().unwrap();
        assert_eq!(loaded.repo_paths.len(), 1);
        assert_eq!(
            loaded.repo_paths.get("myrepo"),
            Some(&PathBuf::from("/tmp/repo2"))
        );
        assert_eq!(
            loaded.author_personas.get("alice@example.com").map(String::as_str),
            Some("Strict")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_from_stitch_is_read_only_and_copies_settings_and_secrets() {
        let dir = temp_dir("import");
        let stitch_path = dir.join("stitch_settings.json");
        let review_path = dir.join("review_settings.json");
        let secrets = Arc::new(MemorySecretBackend::new());

        let mut stitch_src = AppSettings::default();
        stitch_src.connectors.azure_dev_ops.org = "stitch-org".into();
        stitch_src.connectors.azure_dev_ops.project = "stitch-proj".into();
        stitch_src.pr_reviewer.personas = vec![ReviewPersona {
            name: "Security".into(),
            guidelines: "Focus on auth".into(),
        }];
        stitch_src
            .repo_paths
            .insert("api-core".into(), PathBuf::from("/repos/api-core"));
        let stitch_json_before = serde_json::to_string_pretty(&stitch_src).unwrap();
        std::fs::write(&stitch_path, &stitch_json_before).unwrap();

        secrets
            .set_secret("stitch-rs", KEYCHAIN_AZURE_PAT, "stitch-pat-xyz")
            .unwrap();

        let store = SettingsStore::with_backend(review_path, "stitch-review-rs", secrets.clone());
        let (imported, summary) = store
            .import_from_stitch_from(Some(&stitch_path), "stitch-rs")
            .unwrap();

        assert!(summary.contains("Imported"));
        assert_eq!(imported.connectors.azure_dev_ops.org, "stitch-org");
        assert_eq!(
            imported.connectors.azure_dev_ops.pat.as_deref(),
            Some("stitch-pat-xyz")
        );
        assert_eq!(imported.pr_reviewer.personas.len(), 1);
        assert_eq!(
            imported.repo_paths.get("api-core"),
            Some(&PathBuf::from("/repos/api-core"))
        );

        // Source Stitch settings.json and keychain remain untouched
        let stitch_json_after = std::fs::read_to_string(&stitch_path).unwrap();
        assert_eq!(stitch_json_before, stitch_json_after);
        assert_eq!(
            secrets
                .get_secret("stitch-rs", KEYCHAIN_AZURE_PAT)
                .unwrap()
                .as_deref(),
            Some("stitch-pat-xyz")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn onboarding_completed_false_when_missing_and_true_for_legacy_file() {
        let dir = temp_dir("onboarding_flag");
        let settings_path = dir.join("settings.json");
        let store = SettingsStore::with_backend(
            settings_path.clone(),
            "stitch-review-test",
            Arc::new(MemorySecretBackend::new()),
        );

        let fresh = store.load().unwrap();
        assert!(!fresh.onboarding_completed);

        std::fs::write(&settings_path, r#"{"copilotModel": "gpt-4.1"}"#).unwrap();
        let legacy = store.load().unwrap();
        assert!(legacy.onboarding_completed);
        assert!(legacy.updates.auto_check);
        assert!(legacy.updates.auto_download);
        assert_eq!(legacy.updates.skipped_version, None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_settings_trim_and_round_trip() {
        let dir = temp_dir("updates_roundtrip");
        let settings_path = dir.join("settings.json");
        let store = SettingsStore::with_backend(
            settings_path,
            "stitch-review-test",
            Arc::new(MemorySecretBackend::new()),
        );

        let mut settings = AppSettings::default();
        settings.updates.auto_check = false;
        settings.updates.auto_download = false;
        settings.updates.skipped_version = Some("  v2027.1.5  ".to_string());

        let saved = store
            .save_with_secrets(settings, SecretUpdates::default())
            .expect("save settings");
        assert_eq!(saved.updates.skipped_version.as_deref(), Some("2027.1.5"));

        let loaded = store.load().expect("load settings");
        assert!(!loaded.updates.auto_check);
        assert!(!loaded.updates.auto_download);
        assert_eq!(loaded.updates.skipped_version.as_deref(), Some("2027.1.5"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
