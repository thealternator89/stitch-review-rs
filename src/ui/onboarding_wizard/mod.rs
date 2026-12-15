use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, TitleBar, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Entity, IntoElement,
    ParentElement as _, PathPromptOptions, Render, Styled as _, Subscription, Window, div, px,
};

use crate::backend::{BackendEvent, ConnectorKind, ReviewBackend};
use crate::domain::{
    AppSettings, CopilotAuthSource, CopilotAuthStatus, GitHubLoginState, ReviewPhase,
    SecretUpdates, ThemeMode,
};
use crate::infrastructure::runtime::spawn_tokio;
use crate::ui::theme::{
    apply_theme_mode, color_amber, color_amber_surface, color_blue, color_blue_surface,
    color_green, color_green_surface, color_red, color_red_surface,
};
use crate::ui::window_manager::WindowManager;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WizardStep {
    ImportStitch,
    CopilotAuth,
    CodeProvider,
    Confluence,
    Worktrees,
    HowReviewsWork,
    ReviewPhases,
}

impl WizardStep {
    fn short_label(self) -> &'static str {
        match self {
            WizardStep::ImportStitch => "Stitch",
            WizardStep::CopilotAuth => "Copilot",
            WizardStep::CodeProvider => "Code Host",
            WizardStep::Confluence => "Confluence",
            WizardStep::Worktrees => "Worktrees",
            WizardStep::HowReviewsWork => "How It Works",
            WizardStep::ReviewPhases => "Phases",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectedProvider {
    GitHub,
    AzureDevOps,
}

pub struct OnboardingWizardWindow {
    backend: Arc<dyn ReviewBackend>,
    open_popup_on_finish: bool,
    completed_flag: Arc<AtomicBool>,
    steps: Vec<WizardStep>,
    current_step: WizardStep,
    imported_from_stitch: bool,
    skipped_worktrees_via_import: bool,
    settings: AppSettings,
    auth_status: CopilotAuthStatus,
    login_state: GitHubLoginState,
    phases: Vec<ReviewPhase>,
    phases_loaded: bool,
    create_starter_phases: bool,
    created_starter_files: Vec<String>,
    selected_provider: SelectedProvider,
    status_banner: Option<(bool, String)>,
    busy: bool,

    // Inputs
    azure_org_input: Entity<InputState>,
    azure_project_input: Entity<InputState>,
    azure_pat_input: Entity<InputState>,
    github_owner_input: Entity<InputState>,
    github_pat_input: Entity<InputState>,
    worktree_dir_input: Entity<InputState>,
    repos_root_input: Entity<InputState>,
    conf_url_input: Entity<InputState>,
    conf_user_input: Entity<InputState>,
    conf_token_input: Entity<InputState>,

    auth_gen: u64,
    phases_gen: u64,
    _subscriptions: Vec<Subscription>,
}

impl OnboardingWizardWindow {
    pub fn new(
        backend: Arc<dyn ReviewBackend>,
        open_popup_on_finish: bool,
        completed_flag: Arc<AtomicBool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let azure_org_input = cx.new(|cx| InputState::new(window, cx).placeholder("my-org"));
        let azure_project_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("my-project (optional)"));
        let azure_pat_input =
            cx.new(|cx| InputState::new(window, cx).masked(true).placeholder("Azure DevOps PAT"));
        let github_owner_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("org-or-user (optional)"));
        let github_pat_input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("GitHub Personal Access Token")
        });
        let worktree_dir_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(format!("{} (required)", crate::ui::worktree_dir_placeholder()))
        });
        let repos_root_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(format!("{} (optional)", crate::ui::repos_root_placeholder()))
        });
        let conf_url_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("https://company.atlassian.net/wiki")
        });
        let conf_user_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("user@company.com"));
        let conf_token_input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("Confluence API Token")
        });

        let appearance_sub = window.observe_window_appearance(|window, cx| {
            if WindowManager::current_theme(cx) == ThemeMode::Auto {
                apply_theme_mode(ThemeMode::Auto, Some(window), cx);
            }
        });

        let mut view = Self {
            backend,
            open_popup_on_finish,
            completed_flag,
            steps: vec![
                WizardStep::CopilotAuth,
                WizardStep::CodeProvider,
                WizardStep::Confluence,
                WizardStep::Worktrees,
                WizardStep::HowReviewsWork,
                WizardStep::ReviewPhases,
            ],
            current_step: WizardStep::CopilotAuth,
            imported_from_stitch: false,
            skipped_worktrees_via_import: false,
            settings: AppSettings::default(),
            auth_status: CopilotAuthStatus::Checking,
            login_state: GitHubLoginState::Idle,
            phases: Vec::new(),
            phases_loaded: false,
            create_starter_phases: true,
            created_starter_files: Vec::new(),
            selected_provider: SelectedProvider::GitHub,
            status_banner: None,
            busy: false,
            azure_org_input,
            azure_project_input,
            azure_pat_input,
            github_owner_input,
            github_pat_input,
            worktree_dir_input,
            repos_root_input,
            conf_url_input,
            conf_user_input,
            conf_token_input,
            auth_gen: 0,
            phases_gen: 0,
            _subscriptions: vec![appearance_sub],
        };

        view.load_initial(window, cx);
        view.listen_events(window, cx);
        view
    }

    fn listen_events(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut rx = self.backend.subscribe();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                while let Ok(ev) = rx.recv().await {
                    let ok = cx.update(|_, cx| {
                        entity.update(cx, |this, cx| match ev {
                            BackendEvent::AuthStatusChanged(auth) => {
                                this.auth_status = auth;
                                cx.notify();
                            }
                            BackendEvent::GitHubLoginUpdated(login) => {
                                this.login_state = login;
                                cx.notify();
                            }
                            BackendEvent::SettingsChanged(s) => {
                                this.settings = s;
                                cx.notify();
                            }
                            _ => {}
                        });
                    });
                    if ok.is_err() {
                        break;
                    }
                }
            })
            .detach();
    }

    fn load_initial(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let (settings_res, has_stitch, auth_res, phases_res) = spawn_tokio(async move {
                    tokio::join!(
                        backend.get_settings(),
                        backend.has_stitch_config(),
                        backend.get_auth_status(),
                        backend.load_phases(),
                    )
                })
                .await;

                let _ = cx.update(|window, cx| {
                    entity.update(cx, |this, cx| {
                        let mut steps = Vec::new();
                        if has_stitch {
                            steps.push(WizardStep::ImportStitch);
                        }
                        steps.extend([
                            WizardStep::CopilotAuth,
                            WizardStep::CodeProvider,
                            WizardStep::Confluence,
                            WizardStep::Worktrees,
                            WizardStep::HowReviewsWork,
                            WizardStep::ReviewPhases,
                        ]);
                        this.steps = steps;
                        this.current_step = if has_stitch {
                            WizardStep::ImportStitch
                        } else {
                            WizardStep::CopilotAuth
                        };

                        if let Ok(auth) = auth_res {
                            this.auth_status = auth;
                        }
                        if let Ok(phases) = phases_res {
                            this.phases = phases;
                        }
                        this.phases_loaded = true;
                        if let Ok(s) = settings_res {
                            this.apply_loaded_settings(s, window, cx);
                        }
                        cx.notify();
                    });
                });
            })
            .detach();
    }

    fn apply_loaded_settings(
        &mut self,
        s: AppSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.azure_org_input.update(cx, |i, cx| {
            i.set_value(s.connectors.azure_dev_ops.org.clone(), window, cx);
        });
        self.azure_project_input.update(cx, |i, cx| {
            i.set_value(s.connectors.azure_dev_ops.project.clone(), window, cx);
        });
        self.github_owner_input.update(cx, |i, cx| {
            i.set_value(s.connectors.github.owner.clone(), window, cx);
        });
        self.conf_url_input.update(cx, |i, cx| {
            i.set_value(s.connectors.atlassian.url.clone(), window, cx);
        });
        self.conf_user_input.update(cx, |i, cx| {
            i.set_value(s.connectors.atlassian.username.clone(), window, cx);
        });

        let wt_str = s
            .git_worktree_base_dir
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        self.worktree_dir_input
            .update(cx, |i, cx| i.set_value(wt_str, window, cx));

        let root_str = s
            .default_repos_dir
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        self.repos_root_input
            .update(cx, |i, cx| i.set_value(root_str, window, cx));

        if s.sources.code == "azureDevOps" && s.connectors.is_azure_configured() {
            self.selected_provider = SelectedProvider::AzureDevOps;
        } else if s.sources.code == "github" || s.connectors.is_github_configured() {
            self.selected_provider = SelectedProvider::GitHub;
        } else if s.connectors.is_azure_configured() {
            self.selected_provider = SelectedProvider::AzureDevOps;
        } else {
            self.selected_provider = SelectedProvider::GitHub;
        }

        self.settings = s;
    }

    fn refresh_copilot_status(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.auth_gen = self.auth_gen.wrapping_add(1);
        let req_gen = self.auth_gen;
        self.auth_status = CopilotAuthStatus::Checking;
        cx.notify();

        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move { backend.get_auth_status().await }).await;
                let _ = cx.update(|_, cx| {
                    entity.update(cx, |this, cx| {
                        if this.auth_gen == req_gen
                            && let Ok(auth) = res
                        {
                            this.auth_status = auth;
                            cx.notify();
                        }
                    });
                });
            })
            .detach();
    }

    fn reload_phases(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.phases_gen = self.phases_gen.wrapping_add(1);
        let req_gen = self.phases_gen;
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move { backend.load_phases().await }).await;
                let _ = cx.update(|_, cx| {
                    entity.update(cx, |this, cx| {
                        if this.phases_gen == req_gen {
                            if let Ok(phases) = res {
                                this.phases = phases;
                            }
                            this.phases_loaded = true;
                            cx.notify();
                        }
                    });
                });
            })
            .detach();
    }

    fn browse_directory(
        &mut self,
        is_worktree_dir: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let modal_guard = WindowManager::acquire_modal_guard(cx);
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(if is_worktree_dir {
                "Select Git Worktree Base Directory".into()
            } else {
                "Select Default Repos Root Folder".into()
            }),
        });
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let _guard = modal_guard;
                let res = rx.await;
                let _ = cx.update(|window, cx| {
                    drop(_guard);
                    if let Ok(Ok(Some(paths))) = res
                        && let Some(path) = paths.into_iter().next()
                    {
                        entity.update(cx, |this, cx| {
                            let s = path.to_string_lossy().to_string();
                            if is_worktree_dir {
                                this.settings.git_worktree_base_dir = Some(path);
                                this.worktree_dir_input
                                    .update(cx, |i, cx| i.set_value(s, window, cx));
                            } else {
                                this.settings.default_repos_dir = Some(path);
                                this.repos_root_input
                                    .update(cx, |i, cx| i.set_value(s, window, cx));
                            }
                            cx.notify();
                        });
                    }
                });
            })
            .detach();
    }

    fn build_code_provider_settings(&self, cx: &App) -> (AppSettings, SecretUpdates) {
        let mut settings = self.settings.clone();
        let mut secrets = SecretUpdates::default();

        match self.selected_provider {
            SelectedProvider::GitHub => {
                settings.sources.code = "github".to_string();
                settings.sources.issues = "github".to_string();
                settings.connectors.github.owner =
                    self.github_owner_input.read(cx).value().trim().to_string();
                let pat = self.github_pat_input.read(cx).value().trim().to_string();
                if !pat.is_empty() {
                    secrets.github_token = Some(pat);
                }
            }
            SelectedProvider::AzureDevOps => {
                settings.sources.code = "azureDevOps".to_string();
                settings.sources.issues = "azureDevOps".to_string();
                settings.connectors.azure_dev_ops.org =
                    self.azure_org_input.read(cx).value().trim().to_string();
                settings.connectors.azure_dev_ops.project =
                    self.azure_project_input.read(cx).value().trim().to_string();
                let pat = self.azure_pat_input.read(cx).value().trim().to_string();
                if !pat.is_empty() {
                    secrets.azure_pat = Some(pat);
                }
            }
        }

        (settings, secrets)
    }

    fn build_confluence_settings(&self, cx: &App) -> (AppSettings, SecretUpdates) {
        let mut settings = self.settings.clone();
        let mut secrets = SecretUpdates::default();

        settings.connectors.atlassian.url =
            self.conf_url_input.read(cx).value().trim().to_string();
        settings.connectors.atlassian.username =
            self.conf_user_input.read(cx).value().trim().to_string();
        let tok = self.conf_token_input.read(cx).value().trim().to_string();
        if !tok.is_empty() {
            secrets.confluence_token = Some(tok);
        }
        if !settings.connectors.atlassian.url.is_empty()
            && (secrets.confluence_token.is_some()
                || settings.connectors.is_atlassian_configured())
        {
            settings.sources.docs = "atlassian".to_string();
        }
        (settings, secrets)
    }

    fn is_code_provider_ready(&self, cx: &App) -> bool {
        match self.selected_provider {
            SelectedProvider::GitHub => {
                !self.github_pat_input.read(cx).value().trim().is_empty()
                    || self.settings.connectors.is_github_configured()
            }
            SelectedProvider::AzureDevOps => {
                let has_org = !self.azure_org_input.read(cx).value().trim().is_empty();
                let has_pat = !self.azure_pat_input.read(cx).value().trim().is_empty()
                    || self.settings.connectors.is_azure_configured();
                has_org && has_pat
            }
        }
    }

    fn is_confluence_ready(&self, cx: &App) -> bool {
        let has_url = !self.conf_url_input.read(cx).value().trim().is_empty();
        let has_tok = !self.conf_token_input.read(cx).value().trim().is_empty()
            || self.settings.connectors.is_atlassian_configured();
        has_url && has_tok
    }

    fn run_import_from_stitch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.busy = true;
        self.status_banner = Some((true, "Importing configuration from Stitch...".to_string()));
        cx.notify();

        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let (res, reloaded, auth, phases) = spawn_tokio(async move {
                    let r = backend.import_from_stitch().await;
                    if r.is_ok() {
                        let (s, a, p) = tokio::join!(
                            backend.get_settings(),
                            backend.get_auth_status(),
                            backend.load_phases(),
                        );
                        (r, s.ok(), a.ok(), p.ok())
                    } else {
                        (r, None, None, None)
                    }
                })
                .await;

                let _ = cx.update(|window, cx| {
                    entity.update(cx, |this, cx| {
                        this.busy = false;
                        if let Some(s) = reloaded {
                            this.apply_loaded_settings(s, window, cx);
                        }
                        if let Some(a) = auth {
                            this.auth_status = a;
                        }
                        if let Some(p) = phases {
                            this.phases = p;
                            this.phases_loaded = true;
                        }
                        match res {
                            Ok(msg) => {
                                this.imported_from_stitch = true;
                                this.status_banner = Some((true, msg));
                                if this.settings.git_worktree_base_dir.is_some() {
                                    this.skipped_worktrees_via_import = true;
                                    this.current_step = WizardStep::HowReviewsWork;
                                } else {
                                    this.skipped_worktrees_via_import = false;
                                    this.current_step = WizardStep::Worktrees;
                                }
                            }
                            Err(err) => {
                                this.status_banner = Some((false, err.to_string()));
                            }
                        }
                        cx.notify();
                    });
                });
            })
            .detach();
    }

    fn test_code_provider(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (settings, secrets) = self.build_code_provider_settings(cx);
        let kind = match self.selected_provider {
            SelectedProvider::GitHub => ConnectorKind::GitHub,
            SelectedProvider::AzureDevOps => ConnectorKind::AzureDevOps,
        };
        self.busy = true;
        self.status_banner = Some((true, "Testing connection...".to_string()));
        cx.notify();

        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let (res, updated) = spawn_tokio(async move {
                    backend.save_settings(settings, secrets).await?;
                    let msg = backend.test_connection(kind).await?;
                    let updated = backend.get_settings().await.ok();
                    Ok::<(String, Option<AppSettings>), anyhow::Error>((msg, updated))
                })
                .await
                .map(|(m, u)| (Ok(m), u))
                .unwrap_or_else(|e| (Err(e), None));

                let _ = cx.update(|window, cx| {
                    entity.update(cx, |this, cx| {
                        this.busy = false;
                        this.azure_pat_input
                            .update(cx, |i, cx| i.set_value(String::new(), window, cx));
                        this.github_pat_input
                            .update(cx, |i, cx| i.set_value(String::new(), window, cx));
                        if let Some(s) = updated {
                            this.settings = s;
                        }
                        this.status_banner = Some(match res {
                            Ok(msg) => (true, msg),
                            Err(err) => (false, err.to_string()),
                        });
                        cx.notify();
                    });
                });
            })
            .detach();
    }

    fn save_code_provider_and_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (settings, secrets) = self.build_code_provider_settings(cx);
        self.save_and_advance(settings, secrets, WizardStep::Confluence, window, cx);
    }

    fn skip_code_provider(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.status_banner = None;
        self.current_step = WizardStep::Confluence;
        cx.notify();
    }

    fn test_confluence(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (settings, secrets) = self.build_confluence_settings(cx);
        self.busy = true;
        self.status_banner = Some((true, "Testing Confluence connection...".to_string()));
        cx.notify();

        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let (res, updated) = spawn_tokio(async move {
                    backend.save_settings(settings, secrets).await?;
                    let msg = backend.test_connection(ConnectorKind::Confluence).await?;
                    let updated = backend.get_settings().await.ok();
                    Ok::<(String, Option<AppSettings>), anyhow::Error>((msg, updated))
                })
                .await
                .map(|(m, u)| (Ok(m), u))
                .unwrap_or_else(|e| (Err(e), None));

                let _ = cx.update(|window, cx| {
                    entity.update(cx, |this, cx| {
                        this.busy = false;
                        this.conf_token_input
                            .update(cx, |i, cx| i.set_value(String::new(), window, cx));
                        if let Some(s) = updated {
                            this.settings = s;
                        }
                        this.status_banner = Some(match res {
                            Ok(msg) => (true, msg),
                            Err(err) => (false, err.to_string()),
                        });
                        cx.notify();
                    });
                });
            })
            .detach();
    }

    fn save_confluence_and_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (mut settings, secrets) = self.build_confluence_settings(cx);
        settings.sources.docs = "atlassian".to_string();
        self.save_and_advance(settings, secrets, WizardStep::Worktrees, window, cx);
    }

    fn skip_confluence(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.settings.connectors.is_atlassian_configured()
            && !self.settings.sources.docs.is_empty()
        {
            let mut settings = self.settings.clone();
            settings.sources.docs.clear();
            self.save_and_advance(
                settings,
                SecretUpdates::default(),
                WizardStep::Worktrees,
                window,
                cx,
            );
        } else {
            self.status_banner = None;
            self.current_step = WizardStep::Worktrees;
            cx.notify();
        }
    }

    fn is_worktree_ready(&self, cx: &App) -> bool {
        !self.worktree_dir_input.read(cx).value().trim().is_empty()
    }

    fn save_worktrees_and_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let wt_raw = self.worktree_dir_input.read(cx).value().trim().to_string();
        if wt_raw.is_empty() {
            self.status_banner = Some((
                false,
                "Git Worktree Base Directory is required.".to_string(),
            ));
            cx.notify();
            return;
        }
        let mut settings = self.settings.clone();
        settings.git_worktree_base_dir = Some(PathBuf::from(wt_raw));
        let root_raw = self.repos_root_input.read(cx).value().trim().to_string();
        settings.default_repos_dir = (!root_raw.is_empty()).then(|| PathBuf::from(root_raw));
        self.save_and_advance(
            settings,
            SecretUpdates::default(),
            WizardStep::HowReviewsWork,
            window,
            cx,
        );
    }

    fn save_and_advance(
        &mut self,
        settings: AppSettings,
        secrets: SecretUpdates,
        next_step: WizardStep,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.busy = true;
        cx.notify();

        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move {
                    backend.save_settings(settings, secrets).await?;
                    backend.get_settings().await
                })
                .await;

                let _ = cx.update(|window, cx| {
                    entity.update(cx, |this, cx| {
                        this.busy = false;
                        this.azure_pat_input
                            .update(cx, |i, cx| i.set_value(String::new(), window, cx));
                        this.github_pat_input
                            .update(cx, |i, cx| i.set_value(String::new(), window, cx));
                        this.conf_token_input
                            .update(cx, |i, cx| i.set_value(String::new(), window, cx));
                        match res {
                            Ok(saved) => {
                                this.settings = saved;
                                this.status_banner = None;
                                this.current_step = next_step;
                            }
                            Err(err) => {
                                this.status_banner = Some((false, err.to_string()));
                            }
                        }
                        cx.notify();
                    });
                });
            })
            .detach();
    }

    fn create_starter_phases_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.busy = true;
        cx.notify();

        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move {
                    let created = backend.create_starter_phases().await?;
                    let phases = backend.load_phases().await.unwrap_or_default();
                    Ok::<(Vec<String>, Vec<ReviewPhase>), anyhow::Error>((created, phases))
                })
                .await;

                let _ = cx.update(|_, cx| {
                    entity.update(cx, |this, cx| {
                        this.busy = false;
                        match res {
                            Ok((created, phases)) => {
                                this.created_starter_files = created.clone();
                                this.phases = phases;
                                this.phases_loaded = true;
                                if created.is_empty() {
                                    this.status_banner = Some((
                                        true,
                                        "Existing phases detected; no files were overwritten."
                                            .to_string(),
                                    ));
                                } else {
                                    this.status_banner = Some((
                                        true,
                                        format!(
                                            "Created {} starter phase/config file(s) in ~/.stitch/pr-reviewer/.",
                                            created.len()
                                        ),
                                    ));
                                }
                            }
                            Err(err) => {
                                this.status_banner = Some((false, err.to_string()));
                            }
                        }
                        cx.notify();
                    });
                });
            })
            .detach();
    }

    fn complete_and_close(&mut self, create_phases: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.completed_flag.store(true, Ordering::Release);
        self.busy = true;
        cx.notify();

        let backend = self.backend.clone();
        let open_popup = self.open_popup_on_finish;
        let should_create_phases = create_phases && self.phases.is_empty();
        let entity = cx.entity().clone();

        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move {
                    if should_create_phases {
                        let _ = backend.create_starter_phases().await;
                    }
                    let mut latest = backend.get_settings().await.unwrap_or_default();
                    if !latest.onboarding_completed {
                        latest.onboarding_completed = true;
                        backend
                            .save_settings(latest, SecretUpdates::default())
                            .await?;
                    }
                    let b_refresh = backend.clone();
                    tokio::spawn(async move {
                        let _ = b_refresh.refresh_prs().await;
                    });
                    Ok::<(), anyhow::Error>(())
                })
                .await;

                let _ = cx.update(|window, cx| {
                    if let Err(err) = res {
                        entity.update(cx, |this, cx| {
                            this.busy = false;
                            this.status_banner = Some((false, err.to_string()));
                            cx.notify();
                        });
                        return;
                    }
                    WindowManager::close_onboarding_window(window, cx);
                    if open_popup {
                        WindowManager::open_popup(None, cx);
                    }
                });
            })
            .detach();
    }

    fn go_back(&mut self, cx: &mut Context<Self>) {
        self.status_banner = None;
        self.current_step = match self.current_step {
            WizardStep::ImportStitch => WizardStep::ImportStitch,
            WizardStep::CopilotAuth => {
                if self.steps.contains(&WizardStep::ImportStitch) {
                    WizardStep::ImportStitch
                } else {
                    WizardStep::CopilotAuth
                }
            }
            WizardStep::CodeProvider => WizardStep::CopilotAuth,
            WizardStep::Confluence => WizardStep::CodeProvider,
            WizardStep::Worktrees => {
                if self.imported_from_stitch && self.steps.contains(&WizardStep::ImportStitch) {
                    WizardStep::ImportStitch
                } else {
                    WizardStep::Confluence
                }
            }
            WizardStep::HowReviewsWork => {
                if self.skipped_worktrees_via_import
                    && self.steps.contains(&WizardStep::ImportStitch)
                {
                    WizardStep::ImportStitch
                } else {
                    WizardStep::Worktrees
                }
            }
            WizardStep::ReviewPhases => WizardStep::HowReviewsWork,
        };
        cx.notify();
    }

    fn render_stepper(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let current_idx = self
            .steps
            .iter()
            .position(|s| *s == self.current_step)
            .unwrap_or(0);

        h_flex()
            .w_full()
            .px_5()
            .py_3()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .children(self.steps.iter().enumerate().map(|(idx, step)| {
                let is_active = *step == self.current_step;
                let is_done = idx < current_idx;
                let badge_bg = if is_active {
                    color_blue()
                } else if is_done {
                    color_green()
                } else {
                    theme.secondary
                };
                let badge_fg = if is_active || is_done {
                    gpui_kit::white()
                } else {
                    theme.muted_foreground
                };

                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(
                        div()
                            .w(px(20.))
                            .h(px(20.))
                            .rounded(px(999.))
                            .bg(badge_bg)
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_xs()
                            .font_semibold()
                            .text_color(badge_fg)
                            .child(if is_done {
                                Icon::new(LucideIcon::Check).xsmall().into_any_element()
                            } else {
                                div().child(format!("{}", idx + 1)).into_any_element()
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .when(is_active, |el| el.font_semibold().text_color(theme.foreground))
                            .when(!is_active, |el| el.text_color(theme.muted_foreground))
                            .child(step.short_label()),
                    )
            }))
            .into_any_element()
    }

    fn render_import_stitch_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        v_flex()
            .w_full()
            .gap_4()
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_base().font_semibold().child("Stitch Configuration Detected"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("We found an existing Stitch installation on this machine. You can import your connectors, credentials, Copilot login, personas, and repository mappings in one click."),
                    ),
            )
            .child(
                v_flex()
                    .w_full()
                    .p_4()
                    .gap_2()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .child(div().text_sm().font_semibold().child("What will be imported"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("• Azure DevOps, GitHub, and Atlassian Confluence URLs and Keychain credentials"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("• GitHub Copilot OAuth session (if signed in via Stitch)"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("• Review personas, default model, and local repository path mappings"),
                    )
                    .child(
                        div()
                            .pt_1()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Your original Stitch settings and Keychain remain untouched, and ~/.stitch/pr-reviewer/ review phases are shared automatically."),
                    ),
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(
                        Button::new("wizard-import-stitch-btn")
                            .primary()
                            .disabled(self.busy)
                            .icon(Icon::new(LucideIcon::RotateCcw).xsmall())
                            .label("Import from Stitch")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.run_import_from_stitch(window, cx);
                            })),
                    )
                    .child(
                        Button::new("wizard-manual-setup-btn")
                            .ghost()
                            .disabled(self.busy)
                            .label("Set up manually")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.status_banner = None;
                                this.current_step = WizardStep::CopilotAuth;
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_copilot_auth_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let is_connected = matches!(self.auth_status, CopilotAuthStatus::Connected(_));
        let is_checking = matches!(self.auth_status, CopilotAuthStatus::Checking);
        let is_cli_connected = matches!(
            &self.auth_status,
            CopilotAuthStatus::Connected(info)
                if info.auth_source == Some(CopilotAuthSource::ImplicitCli)
        );
        let is_oauth_connected = matches!(
            &self.auth_status,
            CopilotAuthStatus::Connected(info)
                if info.auth_source == Some(CopilotAuthSource::GitHubOAuth)
        );

        let status_detail = match &self.auth_status {
            CopilotAuthStatus::Checking => "Checking GitHub Copilot authentication...".to_string(),
            CopilotAuthStatus::Connected(info) => format!(
                "Signed in as @{} via {}",
                info.login.as_deref().unwrap_or("unknown"),
                info.auth_source
                    .map(|s| s.label())
                    .unwrap_or("Copilot CLI"),
            ),
            CopilotAuthStatus::Disconnected { error, .. } => {
                error.clone().unwrap_or_else(|| "Not signed in".to_string())
            }
        };

        v_flex()
            .w_full()
            .gap_4()
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_base().font_semibold().child("Sign in to GitHub Copilot"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Stitch Review uses GitHub Copilot to run your multi-phase code reviews and AI Critic pass."),
                    ),
            )
            .child(
                v_flex()
                    .w_full()
                    .p_4()
                    .gap_3()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .child(
                        h_flex()
                            .w_full()
                            .justify_between()
                            .items_center()
                            .child(div().text_sm().font_semibold().child("Copilot Status"))
                            .child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(999.))
                                    .bg(if is_connected {
                                        color_green_surface()
                                    } else {
                                        color_amber_surface()
                                    })
                                    .text_xs()
                                    .text_color(if is_connected {
                                        color_green()
                                    } else {
                                        color_amber()
                                    })
                                    .child(if is_checking {
                                        "Checking..."
                                    } else if is_connected {
                                        "Connected"
                                    } else {
                                        "Not Signed In"
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(if is_connected {
                                color_green()
                            } else {
                                theme.muted_foreground
                            })
                            .child(status_detail),
                    )
                    .child(match &self.login_state {
                        GitHubLoginState::AwaitingAuthorization {
                            user_code,
                            verification_uri,
                            copied,
                            ..
                        } => {
                            let code_copy = user_code.clone();
                            let uri_open = verification_uri.clone();
                            let is_copied = *copied;
                            v_flex()
                                .p_3()
                                .gap_2()
                                .rounded(theme.radius)
                                .bg(color_blue_surface())
                                .border_1()
                                .border_color(color_blue())
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(color_blue())
                                        .child("Enter this code on GitHub to authorize:"),
                                )
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            div()
                                                .px_2p5()
                                                .py_1()
                                                .rounded(px(4.))
                                                .bg(theme.background)
                                                .font_family(theme.mono_font_family.clone())
                                                .text_sm()
                                                .font_semibold()
                                                .child(user_code.clone()),
                                        )
                                        .child(
                                            Button::new("wiz-oauth-copy")
                                                .ghost()
                                                .xsmall()
                                                .icon(Icon::new(LucideIcon::Copy).xsmall())
                                                .label(if is_copied { "Copied" } else { "Copy" })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(
                                                            code_copy.clone(),
                                                        ),
                                                    );
                                                    if let GitHubLoginState::AwaitingAuthorization {
                                                        ref mut copied,
                                                        ..
                                                    } = this.login_state
                                                    {
                                                        *copied = true;
                                                        cx.notify();
                                                    }
                                                })),
                                        )
                                        .child(
                                            Button::new("wiz-oauth-open")
                                                .primary()
                                                .xsmall()
                                                .icon(Icon::new(LucideIcon::ExternalLink).xsmall())
                                                .label("Open GitHub")
                                                .on_click(move |_, _, cx| {
                                                    cx.open_url(&uri_open);
                                                }),
                                        )
                                        .child(
                                            Button::new("wiz-oauth-cancel")
                                                .ghost()
                                                .xsmall()
                                                .label("Cancel")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    let backend = this.backend.clone();
                                                    window
                                                        .spawn(cx, async move |_| {
                                                            let _ = spawn_tokio(async move {
                                                                backend.sign_out_github().await
                                                            })
                                                            .await;
                                                        })
                                                        .detach();
                                                })),
                                        ),
                                )
                                .into_any_element()
                        }
                        GitHubLoginState::RequestingCode => div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Requesting device code...")
                            .into_any_element(),
                        GitHubLoginState::Verifying => div()
                            .text_xs()
                            .text_color(color_blue())
                            .child("Verifying GitHub authorization...")
                            .into_any_element(),
                        GitHubLoginState::Failed(err) => v_flex()
                            .gap_2()
                            .child(
                                div()
                                    .p_2()
                                    .rounded(theme.radius)
                                    .bg(color_red_surface())
                                    .border_1()
                                    .border_color(color_red())
                                    .text_xs()
                                    .text_color(color_red())
                                    .child(err.clone()),
                            )
                            .child(
                                Button::new("wiz-oauth-retry")
                                    .primary()
                                    .small()
                                    .icon(Icon::new(LucideIcon::LogIn).xsmall())
                                    .label("Sign in with GitHub")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.start_github_oauth(window, cx);
                                    })),
                            )
                            .into_any_element(),
                        GitHubLoginState::Idle => h_flex()
                            .gap_2()
                            .when(!is_connected || is_cli_connected, |el| {
                                el.child(
                                    Button::new("wiz-oauth-sign-in")
                                        .primary()
                                        .small()
                                        .icon(Icon::new(LucideIcon::LogIn).xsmall())
                                        .label(if is_cli_connected {
                                            "Use Dedicated GitHub Sign-In"
                                        } else {
                                            "Sign in with GitHub"
                                        })
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.start_github_oauth(window, cx);
                                        })),
                                )
                            })
                            .when(is_oauth_connected, |el| {
                                el.child(
                                    Button::new("wiz-oauth-sign-out")
                                        .ghost()
                                        .small()
                                        .icon(Icon::new(LucideIcon::LogOut).xsmall())
                                        .label("Sign out")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            let backend = this.backend.clone();
                                            window
                                                .spawn(cx, async move |_| {
                                                    let _ = spawn_tokio(async move {
                                                        backend.sign_out_github().await
                                                    })
                                                    .await;
                                                })
                                                .detach();
                                        })),
                                )
                            })
                            .child(
                                Button::new("wiz-copilot-refresh")
                                    .ghost()
                                    .small()
                                    .disabled(is_checking)
                                    .icon(Icon::new(LucideIcon::RefreshCw).xsmall())
                                    .label("Refresh")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.refresh_copilot_status(window, cx);
                                    })),
                            )
                            .into_any_element(),
                    })
                    .child(
                        div()
                            .pt_2()
                            .border_t_1()
                            .border_color(theme.border)
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Already signed in via the GitHub CLI (gh auth login)? Stitch Review detects it automatically — click Refresh if you just logged in."),
                    ),
            )
            .into_any_element()
    }

    fn start_github_oauth(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let backend = self.backend.clone();
        let ent = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move { backend.start_github_oauth().await }).await;
                if let Err(err) = res {
                    let _ = cx.update(|_, cx| {
                        ent.update(cx, |this, cx| {
                            this.status_banner = Some((false, err.to_string()));
                            cx.notify();
                        });
                    });
                }
            })
            .detach();
    }

    fn render_code_provider_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let is_gh = self.selected_provider == SelectedProvider::GitHub;
        let is_az = self.selected_provider == SelectedProvider::AzureDevOps;
        let gh_configured = self.settings.connectors.is_github_configured();
        let az_configured = self.settings.connectors.is_azure_configured();
        let az_org_val = self.azure_org_input.read(cx).value().trim().to_string();

        v_flex()
            .w_full()
            .gap_4()
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_base().font_semibold().child("Code Hosting"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Select where your Pull Requests and linked issues live. Your token is stored securely in the OS Keychain."),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("wiz-prov-github")
                            .small()
                            .when(is_gh, |b| b.primary())
                            .when(!is_gh, |b| b.ghost())
                            .icon(Icon::new(LucideIcon::GitPullRequest).xsmall())
                            .label("GitHub")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.selected_provider = SelectedProvider::GitHub;
                                this.status_banner = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("wiz-prov-azure")
                            .small()
                            .when(is_az, |b| b.primary())
                            .when(!is_az, |b| b.ghost())
                            .icon(Icon::new(LucideIcon::Globe).xsmall())
                            .label("Azure DevOps")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.selected_provider = SelectedProvider::AzureDevOps;
                                this.status_banner = None;
                                cx.notify();
                            })),
                    ),
            )
            .when(is_gh, |el| {
                el.child(
                    v_flex()
                        .w_full()
                        .p_4()
                        .gap_2p5()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.sidebar)
                        .child(
                            h_flex()
                                .w_full()
                                .justify_between()
                                .items_center()
                                .child(div().text_sm().font_semibold().child("GitHub Personal Access Token"))
                                .when(gh_configured, |el| el.child(render_saved_badge())),
                        )
                        .child(Input::new(&self.github_owner_input))
                        .child(Input::new(&self.github_pat_input))
                        .child(
                            v_flex()
                                .p_2p5()
                                .gap_1p5()
                                .rounded(theme.radius)
                                .bg(color_blue_surface())
                                .border_1()
                                .border_color(color_blue())
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.foreground)
                                        .child("Required permissions: Classic PAT needs the 'repo' scope ('public_repo' for public repos). Fine-grained PAT needs Pull requests (Read & Write), Contents (Read), and Issues (Read)."),
                                )
                                .child(
                                    h_flex().child(
                                        Button::new("wiz-gh-pat-link")
                                            .ghost()
                                            .xsmall()
                                            .icon(Icon::new(LucideIcon::ExternalLink).xsmall())
                                            .label("Open GitHub Token Settings")
                                            .on_click(|_, _, cx| {
                                                cx.open_url("https://github.com/settings/tokens");
                                            }),
                                    ),
                                ),
                        )
                        .child(
                            h_flex().justify_end().child(
                                Button::new("wiz-test-gh")
                                    .ghost()
                                    .small()
                                    .disabled(self.busy)
                                    .label("Test Connection")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.test_code_provider(window, cx);
                                    })),
                            ),
                        ),
                )
            })
            .when(is_az, |el| {
                let az_url = azure_pat_help_url(&az_org_val);
                el.child(
                    v_flex()
                        .w_full()
                        .p_4()
                        .gap_2p5()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.sidebar)
                        .child(
                            h_flex()
                                .w_full()
                                .justify_between()
                                .items_center()
                                .child(div().text_sm().font_semibold().child("Azure DevOps Connection"))
                                .when(az_configured, |el| el.child(render_saved_badge())),
                        )
                        .child(Input::new(&self.azure_org_input))
                        .child(Input::new(&self.azure_project_input))
                        .child(Input::new(&self.azure_pat_input))
                        .child(
                            v_flex()
                                .p_2p5()
                                .gap_1p5()
                                .rounded(theme.radius)
                                .bg(color_blue_surface())
                                .border_1()
                                .border_color(color_blue())
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.foreground)
                                        .child("In Azure DevOps, open User Settings (top-right) → Personal access tokens → New Token. Grant Code (Read & Write) and optionally Work Items (Read)."),
                                )
                                .child(
                                    h_flex().child(
                                        Button::new("wiz-az-pat-link")
                                            .ghost()
                                            .xsmall()
                                            .icon(Icon::new(LucideIcon::ExternalLink).xsmall())
                                            .label("Open Azure DevOps PAT Guide / Tokens")
                                            .on_click(move |_, _, cx| {
                                                cx.open_url(&az_url);
                                            }),
                                    ),
                                ),
                        )
                        .child(
                            h_flex().justify_end().child(
                                Button::new("wiz-test-az")
                                    .ghost()
                                    .small()
                                    .disabled(self.busy)
                                    .label("Test Connection")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.test_code_provider(window, cx);
                                    })),
                            ),
                        ),
                )
            })
            .into_any_element()
    }

    fn render_worktrees_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let wt_ready = self.is_worktree_ready(cx);

        v_flex()
            .w_full()
            .min_w_0()
            .gap_4()
            .child(
                v_flex()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .w_full()
                            .text_base()
                            .font_semibold()
                            .child("Git Worktrees & Local Repositories"),
                    )
                    .child(
                        div()
                            .w_full()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Every PR review runs in an isolated temporary Git worktree so your active local branches and uncommitted changes are never touched."),
                    ),
            )
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .p_4()
                    .gap_2p5()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .child(
                        div()
                            .w_full()
                            .text_sm()
                            .font_semibold()
                            .child("Git Worktree Base Directory (Required)"),
                    )
                    .child(
                        div()
                            .w_full()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Choose a folder where temporary per-PR worktrees will be created and cleaned up after each review."),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .child(div().flex_1().child(Input::new(&self.worktree_dir_input)))
                            .child(
                                Button::new("wiz-browse-worktree")
                                    .ghost()
                                    .small()
                                    .icon(Icon::new(LucideIcon::FolderOpen).xsmall())
                                    .label("Browse...")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.browse_directory(true, window, cx);
                                    })),
                            ),
                    )
                    .when(!wt_ready, |el| {
                        el.child(
                            div()
                                .w_full()
                                .text_xs()
                                .text_color(color_amber())
                                .child("Please specify a worktree base directory to continue."),
                        )
                    }),
            )
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .p_4()
                    .gap_2()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .child(
                        div()
                            .w_full()
                            .text_sm()
                            .font_semibold()
                            .child("Default Local Repos Folder (Optional)"),
                    )
                    .child(
                        div()
                            .w_full()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Used to auto-match remote PR repositories to local Git clones so you don't have to browse each time."),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .child(div().flex_1().child(Input::new(&self.repos_root_input)))
                            .child(
                                Button::new("wiz-browse-repos")
                                    .ghost()
                                    .small()
                                    .icon(Icon::new(LucideIcon::FolderOpen).xsmall())
                                    .label("Browse...")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.browse_directory(false, window, cx);
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_confluence_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let conf_configured = self.settings.connectors.is_atlassian_configured();

        v_flex()
            .w_full()
            .gap_4()
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_base().font_semibold().child("Atlassian Confluence (Optional)"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Connect Confluence if your PRs or linked tickets reference architecture docs or runbooks that Copilot should read during reviews."),
                    ),
            )
            .child(
                v_flex()
                    .w_full()
                    .p_4()
                    .gap_2p5()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .child(
                        h_flex()
                            .w_full()
                            .justify_between()
                            .items_center()
                            .child(div().text_sm().font_semibold().child("Confluence Credentials"))
                            .when(conf_configured, |el| el.child(render_saved_badge())),
                    )
                    .child(Input::new(&self.conf_url_input))
                    .child(Input::new(&self.conf_user_input))
                    .child(Input::new(&self.conf_token_input))
                    .child(
                        v_flex()
                            .p_2p5()
                            .gap_1p5()
                            .rounded(theme.radius)
                            .bg(color_blue_surface())
                            .border_1()
                            .border_color(color_blue())
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.foreground)
                                    .child("For Confluence Cloud, create an API token in Atlassian Account Security and enter your account email above. For Confluence Server / Data Center, enter a Personal Access Token and leave email blank."),
                            )
                            .child(
                                h_flex().child(
                                    Button::new("wiz-conf-token-link")
                                        .ghost()
                                        .xsmall()
                                        .icon(Icon::new(LucideIcon::ExternalLink).xsmall())
                                        .label("Create Atlassian API Token")
                                        .on_click(|_, _, cx| {
                                            cx.open_url(
                                                "https://id.atlassian.com/manage-profile/security/api-tokens",
                                            );
                                        }),
                                ),
                            ),
                    )
                    .child(
                        h_flex().justify_end().child(
                            Button::new("wiz-test-conf")
                                .ghost()
                                .small()
                                .disabled(self.busy)
                                .label("Test Connection")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.test_confluence(window, cx);
                                })),
                        ),
                    ),
            )
            .into_any_element()
    }

    fn render_how_it_works_page(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let stages = [
            (
                LucideIcon::GitPullRequest,
                "1. Isolated Git Worktrees",
                "Each queued PR checks out into a temporary detached Git worktree so your active local branches and uncommitted edits are never disturbed.",
            ),
            (
                LucideIcon::List,
                "2. Parallel Multi-Phase Reviews",
                "Instead of one giant prompt, Stitch Review runs focused Markdown checklists (e.g. Correctness, Security, Maintainability) scoped by file globs.",
            ),
            (
                LucideIcon::CircleCheck,
                "3. AI Critic Pass",
                "An optional Critic pass validates draft findings against existing PR comment threads—editing, merging duplicates, linking thread replies, and filtering noise.",
            ),
            (
                LucideIcon::Reply,
                "4. Review Results & Direct Posting",
                "Inspect findings in dedicated windows with code snippets, edit wording if needed, and post approved comments or replies directly to GitHub or Azure DevOps.",
            ),
        ];

        v_flex()
            .w_full()
            .min_w_0()
            .gap_4()
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_base().font_semibold().child("How Multi-Phase Reviews & Critic Work"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Reviews run quietly in the background from your system tray and notify you when results are ready."),
                    ),
            )
            .children(stages.into_iter().map(|(icon, title, desc)| {
                h_flex()
                    .w_full()
                    .min_w_0()
                    .p_3()
                    .gap_3()
                    .items_start()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .child(
                        div()
                            .flex_shrink_0()
                            .p_2()
                            .rounded(theme.radius)
                            .bg(color_blue_surface())
                            .text_color(color_blue())
                            .child(Icon::new(icon).small()),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(div().w_full().text_sm().font_semibold().child(title))
                            .child(
                                div()
                                    .w_full()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(desc),
                            ),
                    )
            }))
            .into_any_element()
    }

    fn render_review_phases_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let has_phases = !self.phases.is_empty();

        v_flex()
            .w_full()
            .gap_4()
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_base().font_semibold().child("Review Phases Setup"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Review phases are plain Markdown files stored in ~/.stitch/pr-reviewer/."),
                    ),
            )
            .when(!self.phases_loaded, |el| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Checking ~/.stitch/pr-reviewer/phases/..."),
                )
            })
            .when(self.phases_loaded && !has_phases, |el| {
                el.child(
                    v_flex()
                        .w_full()
                        .p_4()
                        .gap_2p5()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.sidebar)
                        .child(div().text_sm().font_semibold().child("No Review Phases Found"))
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("We can create 3 starter phases, a Critic prompt, a shared prompt template, and a default config so you can start reviewing right away."),
                        )
                        .child(
                            Checkbox::new("wiz-create-starter-cb")
                                .small()
                                .checked(self.create_starter_phases)
                                .label("Create starter phases, Critic prompt, template, and config.json on Finish")
                                .on_click(cx.listener(|this, next, _, cx| {
                                    this.create_starter_phases = *next;
                                    cx.notify();
                                })),
                        )
                        .child(
                            v_flex()
                                .pl_2()
                                .gap_0p5()
                                .text_xs()
                                .font_family(theme.mono_font_family.clone())
                                .text_color(theme.muted_foreground)
                                .child("• phases/010-correctness.md (Core)")
                                .child("• phases/020-security.md (Security)")
                                .child("• phases/030-maintainability.md (Quality)")
                                .child("• phases/_critic.md (AI Critic)")
                                .child("• templates/standard-phase.md")
                                .child("• config.json"),
                        )
                        .child(
                            h_flex().pt_1().child(
                                Button::new("wiz-create-starters-now")
                                    .ghost()
                                    .small()
                                    .disabled(self.busy)
                                    .icon(Icon::new(LucideIcon::Plus).xsmall())
                                    .label("Create Starter Phases Now")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.create_starter_phases_now(window, cx);
                                    })),
                            ),
                        ),
                )
            })
            .when(self.phases_loaded && has_phases, |el| {
                el.child(
                    v_flex()
                        .w_full()
                        .p_4()
                        .gap_2()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(color_green())
                        .bg(color_green_surface())
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .text_color(color_green())
                                .child(format!(
                                    "{} review phase(s) ready in ~/.stitch/pr-reviewer/",
                                    self.phases.len()
                                )),
                        )
                        .children(self.phases.iter().take(6).map(|p| {
                            div()
                                .text_xs()
                                .text_color(theme.foreground)
                                .child(format!("• {} [{}] ({})", p.title, p.group, p.id))
                        }))
                        .when(self.phases.len() > 6, |el| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(format!("...and {} more", self.phases.len() - 6)),
                            )
                        }),
                )
            })
            .child(
                v_flex()
                    .w_full()
                    .p_4()
                    .gap_2()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .child(div().text_sm().font_semibold().child("How Phases Work"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("• phases/*.md: Each file (excluding files starting with _ or .) is a review phase with YAML frontmatter (title, group, include/exclude file globs, attach: [\"description\", \"story\"], template, model) and Markdown instructions."),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("• phases/_critic.md: Plain Markdown instructions for the AI Critic (any frontmatter is ignored; falls back to \"criticInstruction\" in config.json if missing)."),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("• templates/*.md: Reusable wrapper prompts using <%content%> where the phase body is injected."),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("• config.json: Controls phase group ordering (\"groups\") and optional fallback AI Critic rules (\"criticInstruction\")."),
                    )
                    .child(
                        h_flex().pt_1().child(
                            Button::new("wiz-open-phases-folder")
                                .ghost()
                                .small()
                                .icon(Icon::new(LucideIcon::FolderOpen).xsmall())
                                .label("Open Phases Folder")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    let backend = this.backend.clone();
                                    let ent = cx.entity().clone();
                                    window
                                        .spawn(cx, async move |cx| {
                                            let res = spawn_tokio(async move {
                                                backend.open_phases_folder().await
                                            })
                                            .await;
                                            let _ = cx.update(|window, cx| {
                                                ent.update(cx, |this, cx| {
                                                    if let Err(err) = res {
                                                        this.status_banner =
                                                            Some((false, err.to_string()));
                                                        cx.notify();
                                                    } else {
                                                        this.reload_phases(window, cx);
                                                    }
                                                });
                                            });
                                        })
                                        .detach();
                                })),
                        ),
                    ),
            )
            .into_any_element()
    }

    fn render_footer(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let step = self.current_step;
        let show_back = match step {
            WizardStep::ImportStitch => false,
            WizardStep::CopilotAuth => self.steps.contains(&WizardStep::ImportStitch),
            _ => true,
        };
        let is_copilot_connected = matches!(self.auth_status, CopilotAuthStatus::Connected(_));
        let is_code_ready = self.is_code_provider_ready(cx);
        let is_conf_ready = self.is_confluence_ready(cx);
        let is_wt_ready = self.is_worktree_ready(cx);

        h_flex()
            .w_full()
            .px_5()
            .py_3()
            .justify_between()
            .items_center()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .child(
                div().when(step != WizardStep::ReviewPhases, |el| {
                    el.child(
                        Button::new("wiz-skip-all")
                            .ghost()
                            .small()
                            .disabled(self.busy)
                            .label("Skip setup")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.complete_and_close(false, window, cx);
                            })),
                    )
                }),
            )
            .child(
                h_flex()
                    .gap_2()
                    .when(show_back, |el| {
                        el.child(
                            Button::new("wiz-back")
                                .ghost()
                                .small()
                                .disabled(self.busy)
                                .icon(Icon::new(LucideIcon::ArrowLeft).xsmall())
                                .label("Back")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.go_back(cx);
                                })),
                        )
                    })
                    .child(match step {
                        WizardStep::ImportStitch => Button::new("wiz-next-import")
                            .ghost()
                            .small()
                            .disabled(self.busy)
                            .icon(Icon::new(LucideIcon::ArrowRight).xsmall())
                            .label("Next")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.status_banner = None;
                                this.current_step = WizardStep::CopilotAuth;
                                cx.notify();
                            }))
                            .into_any_element(),
                        WizardStep::CopilotAuth => Button::new("wiz-next-copilot")
                            .primary()
                            .small()
                            .disabled(self.busy || !is_copilot_connected)
                            .icon(Icon::new(LucideIcon::ArrowRight).xsmall())
                            .label("Next")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.status_banner = None;
                                this.current_step = WizardStep::CodeProvider;
                                cx.notify();
                            }))
                            .into_any_element(),
                        WizardStep::CodeProvider => h_flex()
                            .gap_2()
                            .child(
                                Button::new("wiz-skip-provider")
                                    .ghost()
                                    .small()
                                    .disabled(self.busy)
                                    .icon(Icon::new(LucideIcon::SkipForward).xsmall())
                                    .label("Skip for now")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.skip_code_provider(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("wiz-save-provider")
                                    .primary()
                                    .small()
                                    .disabled(self.busy || !is_code_ready)
                                    .icon(Icon::new(LucideIcon::ArrowRight).xsmall())
                                    .label("Save & Next")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.save_code_provider_and_next(window, cx);
                                    })),
                            )
                            .into_any_element(),
                        WizardStep::Confluence => h_flex()
                            .gap_2()
                            .child(
                                Button::new("wiz-skip-conf")
                                    .ghost()
                                    .small()
                                    .disabled(self.busy)
                                    .icon(Icon::new(LucideIcon::SkipForward).xsmall())
                                    .label("Skip for now")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.skip_confluence(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("wiz-save-conf")
                                    .primary()
                                    .small()
                                    .disabled(self.busy || !is_conf_ready)
                                    .icon(Icon::new(LucideIcon::ArrowRight).xsmall())
                                    .label("Save & Next")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.save_confluence_and_next(window, cx);
                                    })),
                            )
                            .into_any_element(),
                        WizardStep::Worktrees => Button::new("wiz-save-worktrees")
                            .primary()
                            .small()
                            .disabled(self.busy || !is_wt_ready)
                            .icon(Icon::new(LucideIcon::ArrowRight).xsmall())
                            .label("Save & Next")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.save_worktrees_and_next(window, cx);
                            }))
                            .into_any_element(),
                        WizardStep::HowReviewsWork => Button::new("wiz-next-how")
                            .primary()
                            .small()
                            .disabled(self.busy)
                            .icon(Icon::new(LucideIcon::ArrowRight).xsmall())
                            .label("Next")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.status_banner = None;
                                this.current_step = WizardStep::ReviewPhases;
                                this.reload_phases(window, cx);
                                cx.notify();
                            }))
                            .into_any_element(),
                        WizardStep::ReviewPhases => Button::new("wiz-finish")
                            .primary()
                            .small()
                            .disabled(self.busy)
                            .icon(Icon::new(LucideIcon::Check).xsmall())
                            .label("Finish")
                            .on_click(cx.listener(|this, _, window, cx| {
                                let should_create = this.create_starter_phases;
                                this.complete_and_close(should_create, window, cx);
                            }))
                            .into_any_element(),
                    }),
            )
            .into_any_element()
    }
}

impl Render for OnboardingWizardWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let body = match self.current_step {
            WizardStep::ImportStitch => self.render_import_stitch_page(cx),
            WizardStep::CopilotAuth => self.render_copilot_auth_page(cx),
            WizardStep::CodeProvider => self.render_code_provider_page(cx),
            WizardStep::Confluence => self.render_confluence_page(cx),
            WizardStep::Worktrees => self.render_worktrees_page(cx),
            WizardStep::HowReviewsWork => self.render_how_it_works_page(cx),
            WizardStep::ReviewPhases => self.render_review_phases_page(cx),
        };

        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                TitleBar::new().child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .child("Stitch Review — Setup Wizard"),
                ),
            )
            .child(self.render_stepper(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scrollbar()
                    .child(
                        v_flex()
                            .w_full()
                            .min_w_0()
                            .p_5()
                            .gap_4()
                            .when_some(self.status_banner.clone(), |el, (ok, msg)| {
                                el.child(
                                    h_flex()
                                        .w_full()
                                        .min_w_0()
                                        .gap_2()
                                        .p_2p5()
                                        .justify_between()
                                        .items_start()
                                        .rounded(theme.radius)
                                        .bg(if ok {
                                            color_green_surface()
                                        } else {
                                            color_red_surface()
                                        })
                                        .border_1()
                                        .border_color(if ok {
                                            color_green()
                                        } else {
                                            color_red()
                                        })
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .overflow_x_hidden()
                                                .text_xs()
                                                .text_color(if ok {
                                                    color_green()
                                                } else {
                                                    color_red()
                                                })
                                                .child(msg),
                                        )
                                        .child(
                                            div().flex_shrink_0().child(
                                                Button::new("wiz-banner-dismiss")
                                                    .ghost()
                                                    .xsmall()
                                                    .icon(Icon::new(LucideIcon::X).xsmall())
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.status_banner = None;
                                                        cx.notify();
                                                    })),
                                            ),
                                        ),
                                )
                            })
                            .child(body),
                    ),
            )
            .child(self.render_footer(cx))
            .into_any_element()
    }
}

fn render_saved_badge() -> AnyElement {
    div()
        .px_2()
        .py_0p5()
        .rounded(px(999.))
        .bg(color_green_surface())
        .text_xs()
        .text_color(color_green())
        .child("Saved in Keychain")
        .into_any_element()
}

fn azure_pat_help_url(org_input: &str) -> String {
    let trimmed = org_input.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed.contains(' ') {
        return "https://learn.microsoft.com/en-us/azure/devops/organizations/accounts/use-personal-access-tokens-to-authenticate".to_string();
    }
    let slug = if let Some(rest) = trimmed.strip_prefix("https://dev.azure.com/") {
        rest.split('/').next().unwrap_or("")
    } else if let Some(rest) = trimmed.strip_prefix("http://dev.azure.com/") {
        rest.split('/').next().unwrap_or("")
    } else if !trimmed.contains("://") {
        trimmed.split('/').next().unwrap_or("")
    } else {
        ""
    };
    if slug.is_empty() {
        "https://learn.microsoft.com/en-us/azure/devops/organizations/accounts/use-personal-access-tokens-to-authenticate".to_string()
    } else {
        format!("https://dev.azure.com/{slug}/_usersSettings/tokens")
    }
}
