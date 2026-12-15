use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::select::{SearchableVec, Select, SelectEvent, SelectState};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, TitleBar, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Entity, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, PathPromptOptions, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};

use crate::backend::{BackendEvent, ConnectorKind, ReviewBackend};
use crate::domain::{
    AppSettings, CopilotAuthSource, CopilotAuthStatus, CopilotModelInfo, GitHubLoginState,
    MAX_PERSONA_GUIDELINES_LEN, MAX_PERSONA_NAME_LEN, MAX_PERSONAS, ReviewPersona, SecretUpdates,
    ThemeMode, UsageTelemetrySummary, default_parallelism, max_parallelism_limit,
    system_cpu_count, validate_personas,
};
use crate::infrastructure::constants::APP_VERSION;
use crate::infrastructure::runtime::spawn_tokio;
use crate::infrastructure::updater::UpdateStatus;
use crate::ui::components::model_dropdown::{ModelOption, build_model_select_state};
use crate::ui::components::update_modal::{open_update_modal, trigger_install_ready_update};
use crate::ui::theme::{
    apply_theme_mode, color_amber, color_amber_surface, color_blue, color_blue_surface,
    color_green, color_green_surface, color_red, color_red_surface,
};
use crate::ui::window_manager::WindowManager;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    General,
    Connectors,
    Copilot,
    Personas,
    Concurrency,
}

impl SettingsTab {
    const ALL: [SettingsTab; 5] = [
        SettingsTab::General,
        SettingsTab::Connectors,
        SettingsTab::Copilot,
        SettingsTab::Personas,
        SettingsTab::Concurrency,
    ];

    fn label(self) -> &'static str {
        match self {
            SettingsTab::Connectors => "Connectors & Auth",
            SettingsTab::Copilot => "Copilot & Models",
            SettingsTab::Personas => "Personas",
            SettingsTab::Concurrency => "Concurrency & Git",
            SettingsTab::General => "General",
        }
    }

    fn icon(self) -> LucideIcon {
        match self {
            SettingsTab::Connectors => LucideIcon::Globe,
            SettingsTab::Copilot => LucideIcon::Sparkles,
            SettingsTab::Personas => LucideIcon::Users,
            SettingsTab::Concurrency => LucideIcon::Cpu,
            SettingsTab::General => LucideIcon::Settings,
        }
    }
}

struct PersonaRowInputs {
    name_input: Entity<InputState>,
    guidelines_input: Entity<InputState>,
}

pub struct SettingsWindow {
    backend: Arc<dyn ReviewBackend>,
    active_tab: SettingsTab,
    settings: AppSettings,
    models: Vec<CopilotModelInfo>,
    auth_status: CopilotAuthStatus,
    login_state: GitHubLoginState,
    usage_summary: UsageTelemetrySummary,
    status_banner: Option<(bool, String)>,

    // Connectors inputs
    azure_org_input: Entity<InputState>,
    azure_project_input: Entity<InputState>,
    azure_pat_input: Entity<InputState>,
    github_owner_input: Entity<InputState>,
    github_pat_input: Entity<InputState>,
    conf_url_input: Entity<InputState>,
    conf_user_input: Entity<InputState>,
    conf_token_input: Entity<InputState>,

    // Copilot default model
    model_select: Option<Entity<SelectState<SearchableVec<ModelOption>>>>,

    // Personas
    persona_rows: Vec<PersonaRowInputs>,
    personas_dirty: bool,
    persona_error: Option<String>,

    // Concurrency & Git
    global_slider: Entity<SliderState>,
    per_pr_slider: Entity<SliderState>,
    worktree_dir_input: Entity<InputState>,
    repos_root_input: Entity<InputState>,

    models_gen: u64,
    auth_gen: u64,

    _subscriptions: Vec<Subscription>,
    _slider_subs: Vec<Subscription>,
    _model_sub: Option<Subscription>,
    _persona_subs: Vec<Subscription>,
}

impl SettingsWindow {
    pub fn new(backend: Arc<dyn ReviewBackend>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let cpu = system_cpu_count();
        let max_g = max_parallelism_limit(cpu).max(1);
        let def_g = default_parallelism(cpu).clamp(1, max_g);

        let azure_org_input = cx.new(|cx| InputState::new(window, cx).placeholder("my-org"));
        let azure_project_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("my-project"));
        let azure_pat_input =
            cx.new(|cx| InputState::new(window, cx).masked(true).placeholder("Azure DevOps PAT"));
        let github_owner_input = cx.new(|cx| InputState::new(window, cx).placeholder("org-or-user"));
        let github_pat_input =
            cx.new(|cx| InputState::new(window, cx).masked(true).placeholder("GitHub Token"));
        let conf_url_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("https://company.atlassian.net/wiki")
        });
        let conf_user_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("user@company.com"));
        let conf_token_input =
            cx.new(|cx| InputState::new(window, cx).masked(true).placeholder("API Token"));

        let worktree_dir_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(crate::ui::worktree_dir_placeholder()));
        let repos_root_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(crate::ui::repos_root_placeholder()));

        let global_slider = cx.new(|_| {
            SliderState::new()
                .min(1.0)
                .max(max_g as f32)
                .step(1.0)
                .default_value(def_g as f32)
        });
        let per_pr_slider = cx.new(|_| {
            SliderState::new()
                .min(1.0)
                .max(def_g as f32)
                .step(1.0)
                .default_value(2.0_f32.min(def_g as f32))
        });

        let g_sub = cx.subscribe(&global_slider, |this, _, event, cx| {
            let val = match event {
                SliderEvent::Change(v) | SliderEvent::Release(v) => v.start().round() as usize,
            };
            let cpu = system_cpu_count();
            let max_g = max_parallelism_limit(cpu).max(1);
            let next_g = val.clamp(1, max_g);
            this.settings.global_parallelism = Some(next_g);
            let cur_p = this.settings.per_pr_parallelism.unwrap_or(2).clamp(1, next_g);
            this.settings.per_pr_parallelism = Some(cur_p);
            if matches!(event, SliderEvent::Release(_)) {
                this.persist_settings_only(cx);
            }
            cx.notify();
        });

        let p_sub = cx.subscribe(&per_pr_slider, |this, _, event, cx| {
            let val = match event {
                SliderEvent::Change(v) | SliderEvent::Release(v) => v.start().round() as usize,
            };
            let g = this
                .settings
                .global_parallelism
                .unwrap_or_else(|| default_parallelism(system_cpu_count()))
                .max(1);
            this.settings.per_pr_parallelism = Some(val.clamp(1, g));
            if matches!(event, SliderEvent::Release(_)) {
                this.persist_settings_only(cx);
            }
            cx.notify();
        });

        let wt_sub = cx.subscribe(&worktree_dir_input, |this, input, event, cx| {
            if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                let val = input.read(cx).value().trim().to_string();
                let next = (!val.is_empty()).then(|| PathBuf::from(val));
                if this.settings.git_worktree_base_dir != next {
                    this.settings.git_worktree_base_dir = next;
                    this.persist_settings_only(cx);
                }
            }
        });
        let root_sub = cx.subscribe(&repos_root_input, |this, input, event, cx| {
            if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                let val = input.read(cx).value().trim().to_string();
                let next = (!val.is_empty()).then(|| PathBuf::from(val));
                if this.settings.default_repos_dir != next {
                    this.settings.default_repos_dir = next;
                    this.persist_settings_only(cx);
                }
            }
        });

        let appearance_sub = window.observe_window_appearance(|window, cx| {
            if WindowManager::current_theme(cx) == ThemeMode::Auto {
                apply_theme_mode(ThemeMode::Auto, Some(window), cx);
            }
        });

        let mut subscriptions = vec![wt_sub, root_sub, appearance_sub];
        if let Some(update_state) = WindowManager::update_state(cx) {
            let update_sub = cx.observe(&update_state, |_, _, cx| cx.notify());
            subscriptions.push(update_sub);
        }

        let mut view = Self {
            backend: backend.clone(),
            active_tab: SettingsTab::General,
            settings: AppSettings::default(),
            models: Vec::new(),
            auth_status: CopilotAuthStatus::Checking,
            login_state: GitHubLoginState::Idle,
            usage_summary: UsageTelemetrySummary::default(),
            status_banner: None,
            azure_org_input,
            azure_project_input,
            azure_pat_input,
            github_owner_input,
            github_pat_input,
            conf_url_input,
            conf_user_input,
            conf_token_input,
            model_select: None,
            persona_rows: Vec::new(),
            personas_dirty: false,
            persona_error: None,
            global_slider,
            per_pr_slider,
            worktree_dir_input,
            repos_root_input,
            models_gen: 0,
            auth_gen: 0,
            _subscriptions: subscriptions,
            _slider_subs: vec![g_sub, p_sub],
            _model_sub: None,
            _persona_subs: Vec::new(),
        };

        view.load_initial(window, cx);
        view.listen_events(window, cx);
        view
    }

    pub fn set_active_tab(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        self.active_tab = tab;
        self.status_banner = None;
        cx.notify();
    }

    fn listen_events(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut rx = self.backend.subscribe();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                while let Ok(ev) = rx.recv().await {
                    let ok = cx.update(|window, cx| {
                        entity.update(cx, |this, cx| match ev {
                            BackendEvent::AuthStatusChanged(auth) => {
                                this.auth_status = auth;
                                this.refresh_models(window, cx);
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
                let (settings, models, auth, usage) = spawn_tokio(async move {
                    tokio::join!(
                        backend.get_settings(),
                        backend.list_models(),
                        backend.get_auth_status(),
                        backend.get_usage_summary(),
                    )
                })
                .await;

                let _ = cx.update(|window, cx| {
                    entity.update(cx, |this, cx| {
                        if let Ok(m) = models {
                            this.models = m;
                        }
                        if let Ok(a) = auth {
                            this.auth_status = a;
                        }
                        if let Ok(u) = usage {
                            this.usage_summary = u;
                        }
                        if let Ok(s) = settings {
                            this.apply_loaded_settings(s, window, cx);
                        } else {
                            this.rebuild_model_select(window, cx);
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
            i.set_value(s.connectors.azure_dev_ops.org.clone(), window, cx)
        });
        self.azure_project_input.update(cx, |i, cx| {
            i.set_value(s.connectors.azure_dev_ops.project.clone(), window, cx)
        });
        self.github_owner_input.update(cx, |i, cx| {
            i.set_value(s.connectors.github.owner.clone(), window, cx)
        });
        self.conf_url_input.update(cx, |i, cx| {
            i.set_value(s.connectors.atlassian.url.clone(), window, cx)
        });
        self.conf_user_input.update(cx, |i, cx| {
            i.set_value(s.connectors.atlassian.username.clone(), window, cx)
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

        self.settings = s;
        self.rebuild_model_select(window, cx);
        self.rebuild_persona_rows(&self.settings.pr_reviewer.personas.clone(), window, cx);
        self.sync_concurrency_sliders(cx);
    }

    fn rebuild_model_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.models.is_empty() {
            return;
        }
        let select = build_model_select_state(&self.models, &self.settings.copilot_model, window, cx);
        let sub = cx.subscribe(&select, |this, _, event, cx| {
            if let SelectEvent::Confirm(Some(model_id)) = event {
                this.settings.copilot_model = model_id.clone();
                this.persist_settings_only(cx);
                cx.notify();
            }
        });
        self._model_sub = Some(sub);
        self.model_select = Some(select);
    }

    fn refresh_models(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.models_gen = self.models_gen.wrapping_add(1);
        let req_gen = self.models_gen;
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move { backend.list_models().await }).await;
                let _ = cx.update(|window, cx| {
                    entity.update(cx, |this, cx| {
                        if this.models_gen != req_gen {
                            return;
                        }
                        if let Ok(models) = res {
                            this.models = models;
                            this.rebuild_model_select(window, cx);
                            cx.notify();
                        }
                    });
                });
            })
            .detach();
    }

    fn refresh_copilot_status_and_models(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.auth_gen = self.auth_gen.wrapping_add(1);
        self.models_gen = self.models_gen.wrapping_add(1);
        let auth_gen = self.auth_gen;
        let models_gen = self.models_gen;
        self.auth_status = CopilotAuthStatus::Checking;
        cx.notify();

        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let (auth_res, models_res) = spawn_tokio(async move {
                    let auth = backend.get_auth_status().await;
                    let models = backend.list_models().await;
                    (auth, models)
                })
                .await;

                let _ = cx.update(|window, cx| {
                    entity.update(cx, |this, cx| {
                        if this.auth_gen == auth_gen
                            && let Ok(auth) = auth_res
                        {
                            this.auth_status = auth;
                        }
                        if this.models_gen == models_gen
                            && let Ok(models) = models_res
                        {
                            this.models = models;
                            this.rebuild_model_select(window, cx);
                        }
                        cx.notify();
                    });
                });
            })
            .detach();
    }

    fn sync_concurrency_sliders(&mut self, cx: &mut Context<Self>) {
        let cpu = system_cpu_count();
        let max_g = max_parallelism_limit(cpu).max(1);
        let g = self
            .settings
            .global_parallelism
            .unwrap_or_else(|| default_parallelism(cpu))
            .clamp(1, max_g);
        let p = self
            .settings
            .per_pr_parallelism
            .unwrap_or(2)
            .clamp(1, g);

        self.global_slider = cx.new(|_| {
            SliderState::new()
                .min(1.0)
                .max(max_g as f32)
                .step(1.0)
                .default_value(g as f32)
        });
        self.per_pr_slider = cx.new(|_| {
            SliderState::new()
                .min(1.0)
                .max(g as f32)
                .step(1.0)
                .default_value(p as f32)
        });

        let g_sub = cx.subscribe(&self.global_slider, |this, _, event, cx| {
            let val = match event {
                SliderEvent::Change(v) | SliderEvent::Release(v) => v.start().round() as usize,
            };
            let cpu = system_cpu_count();
            let max_g = max_parallelism_limit(cpu).max(1);
            let next_g = val.clamp(1, max_g);
            this.settings.global_parallelism = Some(next_g);
            let cur_p = this.settings.per_pr_parallelism.unwrap_or(2).clamp(1, next_g);
            this.settings.per_pr_parallelism = Some(cur_p);
            if matches!(event, SliderEvent::Release(_)) {
                this.persist_settings_only(cx);
                this.sync_concurrency_sliders(cx);
            }
            cx.notify();
        });

        let p_sub = cx.subscribe(&self.per_pr_slider, |this, _, event, cx| {
            let val = match event {
                SliderEvent::Change(v) | SliderEvent::Release(v) => v.start().round() as usize,
            };
            let g = this
                .settings
                .global_parallelism
                .unwrap_or_else(|| default_parallelism(system_cpu_count()))
                .max(1);
            this.settings.per_pr_parallelism = Some(val.clamp(1, g));
            if matches!(event, SliderEvent::Release(_)) {
                this.persist_settings_only(cx);
            }
            cx.notify();
        });

        self._slider_subs = vec![g_sub, p_sub];
    }

    fn rebuild_persona_rows(
        &mut self,
        personas: &[ReviewPersona],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.persona_rows.clear();
        self._persona_subs.clear();
        for persona in personas {
            self.push_persona_row(&persona.name, &persona.guidelines, window, cx);
        }
        self.personas_dirty = false;
        self.persona_error = None;
    }

    fn push_persona_row(
        &mut self,
        name: &str,
        guidelines: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name_str = name.to_string();
        let guide_str = guidelines.to_string();
        let name_input = cx.new(|cx| {
            let mut i = InputState::new(window, cx).placeholder("Persona name");
            i.set_value(name_str, window, cx);
            i
        });
        let guidelines_input = cx.new(|cx| {
            let mut i = InputState::new(window, cx).placeholder("Focus and tone guidelines...");
            i.set_value(guide_str, window, cx);
            i
        });

        let sub1 = cx.subscribe(&name_input, |this, _, ev, cx| {
            if matches!(ev, InputEvent::Change) {
                this.personas_dirty = true;
                cx.notify();
            }
        });
        let sub2 = cx.subscribe(&guidelines_input, |this, _, ev, cx| {
            if matches!(ev, InputEvent::Change) {
                this.personas_dirty = true;
                cx.notify();
            }
        });
        self._persona_subs.push(sub1);
        self._persona_subs.push(sub2);
        self.persona_rows.push(PersonaRowInputs {
            name_input,
            guidelines_input,
        });
    }

    fn persist_settings_only(&self, _cx: &App) {
        let settings = self.settings.clone();
        let backend = self.backend.clone();
        crate::infrastructure::runtime::runtime().spawn(async move {
            let _ = backend
                .save_settings(settings, SecretUpdates::default())
                .await;
        });
    }

    fn extract_connector_form(&mut self, cx: &mut Context<Self>) -> (AppSettings, SecretUpdates) {
        self.settings.connectors.azure_dev_ops.org =
            self.azure_org_input.read(cx).value().trim().to_string();
        self.settings.connectors.azure_dev_ops.project =
            self.azure_project_input.read(cx).value().trim().to_string();
        self.settings.connectors.github.owner =
            self.github_owner_input.read(cx).value().trim().to_string();
        self.settings.connectors.atlassian.url =
            self.conf_url_input.read(cx).value().trim().to_string();
        self.settings.connectors.atlassian.username =
            self.conf_user_input.read(cx).value().trim().to_string();

        let az_pat = self.azure_pat_input.read(cx).value().trim().to_string();
        let gh_tok = self.github_pat_input.read(cx).value().trim().to_string();
        let conf_tok = self.conf_token_input.read(cx).value().trim().to_string();

        let secrets = SecretUpdates {
            azure_pat: (!az_pat.is_empty()).then_some(az_pat),
            github_token: (!gh_tok.is_empty()).then_some(gh_tok),
            confluence_token: (!conf_tok.is_empty()).then_some(conf_tok),
        };
        (self.settings.clone(), secrets)
    }

    fn save_connectors(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (settings, secrets) = self.extract_connector_form(cx);
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move { backend.save_settings(settings, secrets).await })
                    .await;
                let _ = cx.update(|window, cx| {
                    entity.update(cx, |this, cx| {
                        match res {
                            Ok(()) => {
                                this.azure_pat_input
                                    .update(cx, |i, cx| i.set_value(String::new(), window, cx));
                                this.github_pat_input
                                    .update(cx, |i, cx| i.set_value(String::new(), window, cx));
                                this.conf_token_input
                                    .update(cx, |i, cx| i.set_value(String::new(), window, cx));
                                this.status_banner =
                                    Some((true, "Connectors & credentials saved.".to_string()));
                            }
                            Err(e) => {
                                this.status_banner = Some((false, format!("Save failed: {e}")));
                            }
                        }
                        cx.notify();
                    });
                });
            })
            .detach();
    }

    fn save_personas(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw: Vec<ReviewPersona> = self
            .persona_rows
            .iter()
            .map(|r| ReviewPersona {
                name: r.name_input.read(cx).value().to_string(),
                guidelines: r.guidelines_input.read(cx).value().to_string(),
            })
            .collect();

        match validate_personas(&raw) {
            Ok(valid) => {
                self.persona_error = None;
                self.settings.pr_reviewer.personas = valid;
                self.personas_dirty = false;
                let settings = self.settings.clone();
                let backend = self.backend.clone();
                let entity = cx.entity().clone();
                window
                    .spawn(cx, async move |cx| {
                        let _ = spawn_tokio(async move {
                            backend
                                .save_settings(settings, SecretUpdates::default())
                                .await
                        })
                        .await;
                        let _ = cx.update(|_, cx| {
                            entity.update(cx, |this, cx| {
                                this.status_banner = Some((true, "Personas saved.".to_string()));
                                cx.notify();
                            });
                        });
                    })
                    .detach();
            }
            Err(err) => {
                self.persona_error = Some(err);
                cx.notify();
            }
        }
    }

    fn browse_directory(&mut self, is_worktree_dir: bool, window: &mut Window, cx: &mut Context<Self>) {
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
                            this.persist_settings_only(cx);
                            cx.notify();
                        });
                    }
                });
            })
            .detach();
    }

    fn render_connectors_tab(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let code_src = self.settings.sources.code.clone();
        let issues_src = self.settings.sources.issues.clone();
        let docs_src = self.settings.sources.docs.clone();

        v_flex()
            .w_full()
            .gap_4()
            // Active Sources Routing
            .child(
                v_flex()
                    .w_full()
                    .p_4()
                    .gap_3()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .child(div().text_sm().font_semibold().child("Active Sources"))
                    .child(render_source_picker_row(
                        "Code Review",
                        &[("Azure DevOps", "azureDevOps"), ("GitHub", "github")],
                        &code_src,
                        cx.listener(|this, _, _, cx| {
                            this.settings.sources.code = if this.settings.sources.code == "github" {
                                "azureDevOps".into()
                            } else {
                                "github".into()
                            };
                            cx.notify();
                        }),
                    ))
                    .child(render_source_picker_row(
                        "Issue Tracker",
                        &[
                            ("Azure DevOps", "azureDevOps"),
                            ("GitHub", "github"),
                            ("None", ""),
                        ],
                        &issues_src,
                        cx.listener(|this, _, _, cx| {
                            this.settings.sources.issues = match this.settings.sources.issues.as_str()
                            {
                                "azureDevOps" => "github".into(),
                                "github" => String::new(),
                                _ => "azureDevOps".into(),
                            };
                            cx.notify();
                        }),
                    ))
                    .child(render_source_picker_row(
                        "Documentation",
                        &[("Confluence", "atlassian"), ("None", "")],
                        &docs_src,
                        cx.listener(|this, _, _, cx| {
                            this.settings.sources.docs = if this.settings.sources.docs == "atlassian"
                            {
                                String::new()
                            } else {
                                "atlassian".into()
                            };
                            cx.notify();
                        }),
                    )),
            )
            // Azure DevOps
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
                            .child(div().text_sm().font_semibold().child("Azure DevOps"))
                            .child(render_keychain_badge(
                                self.settings.connectors.is_azure_configured(),
                            )),
                    )
                    .child(Input::new(&self.azure_org_input))
                    .child(Input::new(&self.azure_project_input))
                    .child(Input::new(&self.azure_pat_input))
                    .child(
                        h_flex().justify_end().child(
                            Button::new("test-azure-btn")
                                .ghost()
                                .small()
                                .label("Test Connection")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.run_test_connection(ConnectorKind::AzureDevOps, window, cx);
                                })),
                        ),
                    ),
            )
            // GitHub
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
                            .child(div().text_sm().font_semibold().child("GitHub"))
                            .child(render_keychain_badge(
                                self.settings.connectors.is_github_configured(),
                            )),
                    )
                    .child(Input::new(&self.github_owner_input))
                    .child(Input::new(&self.github_pat_input))
                    .child(
                        h_flex().justify_end().child(
                            Button::new("test-github-btn")
                                .ghost()
                                .small()
                                .label("Test Connection")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.run_test_connection(ConnectorKind::GitHub, window, cx);
                                })),
                        ),
                    ),
            )
            // Atlassian Confluence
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
                            .child(div().text_sm().font_semibold().child("Atlassian Confluence"))
                            .child(render_keychain_badge(
                                self.settings.connectors.is_atlassian_configured(),
                            )),
                    )
                    .child(Input::new(&self.conf_url_input))
                    .child(Input::new(&self.conf_user_input))
                    .child(Input::new(&self.conf_token_input))
                    .child(
                        h_flex().justify_end().child(
                            Button::new("test-conf-btn")
                                .ghost()
                                .small()
                                .label("Test Connection")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.run_test_connection(ConnectorKind::Confluence, window, cx);
                                })),
                        ),
                    ),
            )
            // Footer Actions: Import from Stitch + Save Connectors
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .child(
                        Button::new("import-stitch-btn")
                            .ghost()
                            .small()
                            .label("Import from Stitch")
                            .on_click(cx.listener(|this, _, window, cx| {
                                let backend = this.backend.clone();
                                let ent = cx.entity().clone();
                                window
                                    .spawn(cx, async move |cx| {
                                        let (res, reloaded) = spawn_tokio(async move {
                                            let r = backend.import_from_stitch().await;
                                            let s = if r.is_ok() {
                                                backend.get_settings().await.ok()
                                            } else {
                                                None
                                            };
                                            (r, s)
                                        })
                                        .await;
                                        let _ = cx.update(|window, cx| {
                                            ent.update(cx, |this, cx| {
                                                if let Some(s) = reloaded {
                                                    this.apply_loaded_settings(s, window, cx);
                                                }
                                                this.status_banner = Some(match res {
                                                    Ok(msg) => (true, msg),
                                                    Err(e) => (false, format!("{e}")),
                                                });
                                                cx.notify();
                                            });
                                        });
                                    })
                                    .detach();
                            })),
                    )
                    .child(
                        Button::new("save-connectors-btn")
                            .primary()
                            .small()
                            .label("Save Connectors")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.save_connectors(window, cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    fn run_test_connection(
        &mut self,
        kind: ConnectorKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (settings, secrets) = self.extract_connector_form(cx);
        self.status_banner = Some((true, "Testing connection...".to_string()));
        cx.notify();

        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move {
                    backend.save_settings(settings, secrets).await?;
                    backend.test_connection(kind).await
                })
                .await;
                let _ = cx.update(|window, cx| {
                    entity.update(cx, |this, cx| {
                        this.azure_pat_input
                            .update(cx, |i, cx| i.set_value(String::new(), window, cx));
                        this.github_pat_input
                            .update(cx, |i, cx| i.set_value(String::new(), window, cx));
                        this.conf_token_input
                            .update(cx, |i, cx| i.set_value(String::new(), window, cx));
                        this.status_banner = Some(match res {
                            Ok(msg) => (true, msg),
                            Err(e) => (false, format!("{e}")),
                        });
                        cx.notify();
                    });
                });
            })
            .detach();
    }

    fn render_copilot_tab(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let is_connected = matches!(self.auth_status, CopilotAuthStatus::Connected(_));
        let is_checking = matches!(self.auth_status, CopilotAuthStatus::Checking);
        let is_oauth_connected = matches!(
            &self.auth_status,
            CopilotAuthStatus::Connected(info)
                if info.auth_source == Some(CopilotAuthSource::GitHubOAuth)
        );
        let is_cli_connected = matches!(
            &self.auth_status,
            CopilotAuthStatus::Connected(info)
                if info.auth_source == Some(CopilotAuthSource::ImplicitCli)
        );

        let status_detail = match &self.auth_status {
            CopilotAuthStatus::Checking => "Checking Copilot authentication...".to_string(),
            CopilotAuthStatus::Connected(info) => format!(
                "Signed in as {} via {}",
                info.login.as_deref().unwrap_or("unknown"),
                info.auth_source
                    .map(|s| s.label())
                    .unwrap_or("Copilot CLI"),
            ),
            CopilotAuthStatus::Disconnected { error, .. } => {
                error.clone().unwrap_or_else(|| "Not signed in".to_string())
            }
        };
        let runtime_detail = match &self.auth_status {
            CopilotAuthStatus::Connected(info) => {
                match (info.cli_version.as_deref(), info.protocol_version.as_deref()) {
                    (Some(cli), Some(proto)) => {
                        Some(format!("Copilot CLI v{cli} (protocol v{proto})"))
                    }
                    (Some(cli), None) => Some(format!("Copilot CLI v{cli}")),
                    _ => None,
                }
            }
            _ => None,
        };

        v_flex()
            .w_full()
            .gap_4()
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
                            .child(div().text_sm().font_semibold().child("GitHub Copilot Authentication"))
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
                                        "Disconnected"
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(status_detail),
                    )
                    .when_some(runtime_detail, |el, rt| {
                        el.child(
                            div()
                                .text_xs()
                                .font_family(theme.mono_font_family.clone())
                                .text_color(theme.muted_foreground)
                                .child(rt),
                        )
                    })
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
                                            Button::new("oauth-copy-code")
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
                                            Button::new("oauth-open-uri")
                                                .primary()
                                                .xsmall()
                                                .icon(Icon::new(LucideIcon::ExternalLink).xsmall())
                                                .label("Open GitHub")
                                                .on_click(move |_, _, cx| {
                                                    cx.open_url(&uri_open);
                                                }),
                                        )
                                        .child(
                                            Button::new("oauth-cancel")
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
                                h_flex().gap_2().child(
                                    Button::new("oauth-retry-sign-in")
                                        .primary()
                                        .small()
                                        .icon(Icon::new(LucideIcon::LogIn).xsmall())
                                        .label("Sign in with GitHub")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            let backend = this.backend.clone();
                                            let ent = cx.entity().clone();
                                            window
                                                .spawn(cx, async move |cx| {
                                                    let res = spawn_tokio(async move {
                                                        backend.start_github_oauth().await
                                                    })
                                                    .await;
                                                    if let Err(err) = res {
                                                        let _ = cx.update(|_, cx| {
                                                            ent.update(cx, |this, cx| {
                                                                this.status_banner =
                                                                    Some((false, err.to_string()));
                                                                cx.notify();
                                                            });
                                                        });
                                                    }
                                                })
                                                .detach();
                                        })),
                                ),
                            )
                            .into_any_element(),
                        GitHubLoginState::Idle => h_flex()
                            .gap_2()
                            .when(!is_connected || is_cli_connected, |el| {
                                el.child(
                                    Button::new("oauth-sign-in")
                                        .primary()
                                        .small()
                                        .icon(Icon::new(LucideIcon::LogIn).xsmall())
                                        .label("Sign in with GitHub")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            let backend = this.backend.clone();
                                            let ent = cx.entity().clone();
                                            window
                                                .spawn(cx, async move |cx| {
                                                    let res = spawn_tokio(async move {
                                                        backend.start_github_oauth().await
                                                    })
                                                    .await;
                                                    if let Err(err) = res {
                                                        let _ = cx.update(|_, cx| {
                                                            ent.update(cx, |this, cx| {
                                                                this.status_banner =
                                                                    Some((false, err.to_string()));
                                                                cx.notify();
                                                            });
                                                        });
                                                    }
                                                })
                                                .detach();
                                        })),
                                )
                            })
                            .when(is_oauth_connected, |el| {
                                el.child(
                                    Button::new("oauth-sign-out")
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
                                Button::new("copilot-refresh-status")
                                    .ghost()
                                    .small()
                                    .disabled(is_checking)
                                    .icon(Icon::new(LucideIcon::RefreshCw).xsmall())
                                    .label("Refresh")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.refresh_copilot_status_and_models(window, cx);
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
                            .child("Fallback: Implicit CLI (`gh` / `copilot`) auth is used automatically when no OAuth token is stored."),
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
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .child(div().text_sm().font_semibold().child("Default Copilot Model"))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(format!("{} model(s) available", self.models.len())),
                            ),
                    )
                    .when_some(self.model_select.as_ref(), |el, sel| {
                        el.child(Select::new(sel))
                    }),
            )
            .into_any_element()
    }

    fn render_personas_tab(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let count = self.persona_rows.len();

        v_flex()
            .w_full()
            .gap_3()
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().text_sm().font_semibold().child("Review Personas"))
                            .when(self.personas_dirty, |el| {
                                el.child(
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .rounded(px(999.))
                                        .bg(color_amber_surface())
                                        .text_xs()
                                        .text_color(color_amber())
                                        .child("Unsaved"),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("{count} / {MAX_PERSONAS} Personas")),
                    ),
            )
            .when_some(self.persona_error.clone(), |el, err| {
                el.child(
                    div()
                        .w_full()
                        .p_2p5()
                        .rounded(theme.radius)
                        .bg(color_red_surface())
                        .border_1()
                        .border_color(color_red())
                        .text_xs()
                        .text_color(color_red())
                        .child(err),
                )
            })
            .children(self.persona_rows.iter().enumerate().map(|(idx, row)| {
                let name_len = row.name_input.read(cx).value().chars().count();
                let guide_len = row.guidelines_input.read(cx).value().chars().count();
                v_flex()
                    .w_full()
                    .p_3()
                    .gap_2()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .items_center()
                            .child(div().flex_1().child(Input::new(&row.name_input)))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(if name_len > MAX_PERSONA_NAME_LEN {
                                        color_red()
                                    } else {
                                        theme.muted_foreground
                                    })
                                    .child(format!("{name_len}/{MAX_PERSONA_NAME_LEN}")),
                            )
                            .child(
                                Button::new(gpui_kit::ElementId::Name(
                                    format!("del-persona-{idx}").into(),
                                ))
                                .ghost()
                                .xsmall()
                                .icon(Icon::new(LucideIcon::Trash).xsmall())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if idx < this.persona_rows.len() {
                                        this.persona_rows.remove(idx);
                                        this.personas_dirty = true;
                                        cx.notify();
                                    }
                                })),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .items_center()
                            .child(div().flex_1().child(Input::new(&row.guidelines_input)))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(if guide_len > MAX_PERSONA_GUIDELINES_LEN {
                                        color_red()
                                    } else {
                                        theme.muted_foreground
                                    })
                                    .child(format!("{guide_len}/{MAX_PERSONA_GUIDELINES_LEN}")),
                            ),
                    )
            }))
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .child(
                        Button::new("add-persona-btn")
                            .ghost()
                            .small()
                            .disabled(count >= MAX_PERSONAS)
                            .icon(Icon::new(LucideIcon::Plus).xsmall())
                            .label("Add Persona")
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.persona_rows.len() < MAX_PERSONAS {
                                    this.push_persona_row("", "", window, cx);
                                    this.personas_dirty = true;
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Button::new("save-personas-btn")
                            .primary()
                            .small()
                            .label("Save Personas")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.save_personas(window, cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_concurrency_tab(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let cpu = system_cpu_count();
        let locked_to_one = cpu < 4;
        let g = if locked_to_one {
            1
        } else {
            self.settings
                .global_parallelism
                .unwrap_or_else(|| default_parallelism(cpu))
                .max(1)
        };
        let p = self
            .settings
            .per_pr_parallelism
            .unwrap_or(2)
            .clamp(1, g);

        let repo_entries: Vec<(String, PathBuf)> = self
            .settings
            .repo_paths
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        v_flex()
            .w_full()
            .gap_4()
            // Worker Pool
            .child(
                v_flex()
                    .w_full()
                    .p_4()
                    .gap_3()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .child(div().text_sm().font_semibold().child("Concurrency Pool"))
                    .when(locked_to_one, |el| {
                        el.child(
                            div()
                                .p_2()
                                .rounded(theme.radius)
                                .bg(color_amber_surface())
                                .text_xs()
                                .text_color(color_amber())
                                .child("Concurrency locked to 1 worker on machines with fewer than 4 CPU cores."),
                        )
                    })
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .child(div().text_xs().font_semibold().child("Global Worker Pool (G)"))
                                    .child(
                                        div()
                                            .px_2()
                                            .py_0p5()
                                            .rounded(px(999.))
                                            .bg(theme.secondary)
                                            .text_xs()
                                            .child(format!("{g} Global Worker(s)")),
                                    ),
                            )
                            .child(
                                Slider::new(&self.global_slider)
                                    .horizontal()
                                    .disabled(locked_to_one),
                            ),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .child(div().text_xs().font_semibold().child("Default Per-PR Cap (P)"))
                                    .child(
                                        div()
                                            .px_2()
                                            .py_0p5()
                                            .rounded(px(999.))
                                            .bg(theme.secondary)
                                            .text_xs()
                                            .child(format!("{p} Phase(s) / PR")),
                                    ),
                            )
                            .child(
                                Slider::new(&self.per_pr_slider)
                                    .horizontal()
                                    .disabled(g <= 1),
                            ),
                    ),
            )
            // Git Worktrees & Repos Root
            .child(
                v_flex()
                    .w_full()
                    .p_4()
                    .gap_3()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .child(div().text_sm().font_semibold().child("Git & Worktrees"))
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .child("Git Worktree Base Directory (Required)"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("All PR reviews run in isolated temporary Git worktrees inside this folder so your active local checkouts remain untouched."),
                            ),
                    )
                    .when(self.settings.git_worktree_base_dir.is_none(), |el| {
                        el.child(
                            div()
                                .p_2()
                                .rounded(theme.radius)
                                .bg(color_amber_surface())
                                .border_1()
                                .border_color(color_amber())
                                .text_xs()
                                .text_color(color_amber())
                                .child("Required: select a base directory before starting reviews."),
                        )
                    })
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().child(Input::new(&self.worktree_dir_input)))
                            .child(
                                Button::new("browse-wt-btn")
                                    .ghost()
                                    .small()
                                    .label("Browse...")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.browse_directory(true, window, cx);
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("check-wt-btn")
                                    .ghost()
                                    .small()
                                    .label("Check Orphan Worktrees")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let backend = this.backend.clone();
                                        let ent = cx.entity().clone();
                                        window
                                            .spawn(cx, async move |cx| {
                                                let res = spawn_tokio(async move {
                                                    backend.check_orphan_worktrees().await
                                                })
                                                .await;
                                                let _ = cx.update(|_, cx| {
                                                    ent.update(cx, |this, cx| {
                                                        this.status_banner = Some(match res {
                                                            Ok(r) => (
                                                                true,
                                                                format!(
                                                                    "Found {} orphan worktree(s).",
                                                                    r.directories.len()
                                                                ),
                                                            ),
                                                            Err(e) => (false, format!("{e}")),
                                                        });
                                                        cx.notify();
                                                    });
                                                });
                                            })
                                            .detach();
                                    })),
                            )
                            .child(
                                Button::new("clean-wt-btn")
                                    .ghost()
                                    .small()
                                    .label("Clean Orphans")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let backend = this.backend.clone();
                                        let ent = cx.entity().clone();
                                        window
                                            .spawn(cx, async move |cx| {
                                                let res = spawn_tokio(async move {
                                                    backend.clean_orphan_worktrees().await
                                                })
                                                .await;
                                                let _ = cx.update(|_, cx| {
                                                    ent.update(cx, |this, cx| {
                                                        this.status_banner = Some(match res {
                                                            Ok(r) => (
                                                                true,
                                                                format!(
                                                                    "Cleaned {} orphan worktree(s).",
                                                                    r.removed
                                                                ),
                                                            ),
                                                            Err(e) => (false, format!("{e}")),
                                                        });
                                                        cx.notify();
                                                    });
                                                });
                                            })
                                            .detach();
                                    })),
                            ),
                    )
                    .child(div().text_xs().font_semibold().child("Default Repos Root Folder"))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().child(Input::new(&self.repos_root_input)))
                            .child(
                                Button::new("browse-repos-root-btn")
                                    .ghost()
                                    .small()
                                    .label("Browse...")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.browse_directory(false, window, cx);
                                    })),
                            ),
                    ),
            )
            // Remembered Repo Mappings
            .child(
                v_flex()
                    .w_full()
                    .p_4()
                    .gap_2()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .child(div().text_sm().font_semibold().child("Remembered Repo Mappings"))
                    .when(repo_entries.is_empty(), |el| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("No remembered repository paths yet."),
                        )
                    })
                    .children(repo_entries.into_iter().map(|(repo, path)| {
                        let repo_del = repo.clone();
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .py_1()
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .flex_1()
                                    .child(div().text_xs().font_semibold().child(repo.clone()))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_family(theme.mono_font_family.clone())
                                            .text_color(theme.muted_foreground)
                                            .truncate()
                                            .child(path.to_string_lossy().to_string()),
                                    ),
                            )
                            .child(
                                Button::new(gpui_kit::ElementId::Name(
                                    format!("rm-repo-{repo}").into(),
                                ))
                                .ghost()
                                .xsmall()
                                .icon(Icon::new(LucideIcon::Trash).xsmall())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.settings.repo_paths.remove(&repo_del);
                                    this.persist_settings_only(cx);
                                    cx.notify();
                                })),
                            )
                    })),
            )
            .into_any_element()
    }

    fn render_general_tab(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let poll_options: [(Option<u64>, &str); 5] = [
            (None, "Off"),
            (Some(120), "2 min"),
            (Some(300), "5 min"),
            (Some(600), "10 min"),
            (Some(900), "15 min"),
        ];

        let update_ui_entity = WindowManager::update_state(cx);
        let (update_snapshot, has_active_reviews) = match update_ui_entity.as_ref() {
            Some(ent) => {
                let s = ent.read(cx);
                (s.snapshot.clone(), s.active_jobs > 0 || s.queued_jobs > 0)
            }
            None => (Default::default(), false),
        };
        let update_status = update_snapshot.status.clone();
        let last_update_check = update_snapshot.last_check;
        let can_auto_install_updates = update_snapshot.can_auto_install;
        let auto_check_updates = self.settings.updates.auto_check;
        let auto_download_updates = self.settings.updates.auto_download;
        let skipped_update_version = self.settings.updates.skipped_version.clone();

        let is_updater_disabled = matches!(update_status, UpdateStatus::Disabled { .. });
        let is_checking_updates = matches!(update_status, UpdateStatus::Checking);
        let is_downloading_update = matches!(update_status, UpdateStatus::Downloading { .. });
        let is_installing_update = matches!(update_status, UpdateStatus::Installing { .. });

        let update_status_text = match &update_status {
            UpdateStatus::Disabled { reason } => reason.clone(),
            UpdateStatus::Idle => match last_update_check {
                Some(ts) => format!("Last checked at {}", ts.format("%H:%M UTC")),
                None => "Not checked yet.".to_string(),
            },
            UpdateStatus::Checking => "Checking for updates...".to_string(),
            UpdateStatus::UpToDate { checked_at } => {
                format!("Up to date (checked at {}).", checked_at.format("%H:%M UTC"))
            }
            UpdateStatus::Available { info, .. } => {
                format!("Update v{} is available.", info.version)
            }
            UpdateStatus::Downloading {
                info,
                downloaded_bytes,
                total_bytes,
            } => match total_bytes {
                Some(total) if *total > 0 => {
                    let pct = ((*downloaded_bytes as f64 / *total as f64) * 100.0)
                        .round()
                        .clamp(0.0, 100.0) as u64;
                    format!("Downloading v{} ({pct}%)...", info.version)
                }
                _ => format!("Downloading v{}...", info.version),
            },
            UpdateStatus::ReadyToInstall { info, .. } => {
                format!("Update v{} is ready to install.", info.version)
            }
            UpdateStatus::Installing { info } => {
                format!("Preparing v{} installer...", info.version)
            }
            UpdateStatus::Error { message, .. } => format!("Update check failed: {message}"),
        };

        v_flex()
            .w_full()
            .gap_4()
            // Theme
            .child(
                v_flex()
                    .w_full()
                    .p_4()
                    .gap_2p5()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .child(div().text_sm().font_semibold().child("Appearance"))
                    .child(
                        h_flex().gap_2().children(
                            [ThemeMode::Auto, ThemeMode::Light, ThemeMode::Dark]
                                .into_iter()
                                .map(|mode| {
                                    let active = self.settings.theme == mode;
                                    Button::new(gpui_kit::ElementId::Name(
                                        format!("theme-{}", mode.label()).into(),
                                    ))
                                    .small()
                                    .when(active, |b| b.primary())
                                    .when(!active, |b| b.ghost())
                                    .label(mode.label())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.settings.theme = mode;
                                        WindowManager::apply_theme(mode, cx);
                                        this.persist_settings_only(cx);
                                        cx.notify();
                                    }))
                                }),
                        ),
                    ),
            )
            // Auto-Review & Background Auto-Poll Interval
            .child(
                v_flex()
                    .w_full()
                    .p_4()
                    .gap_3()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .child(div().text_sm().font_semibold().child("Auto-Review & Background Polling"))
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .w_full()
                            .child(
                                v_flex()
                                    .gap_0p5()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .child("Auto-review newly assigned PRs"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child("Automatically queue newly assigned PRs when a local repo matches, and send a desktop notification. Phases with mode: manual are skipped."),
                                    ),
                            )
                            .child(
                                div().flex_shrink_0().child(
                                    Switch::new("general-auto-review-switch")
                                        .checked(self.settings.auto_review_enabled)
                                        .on_change(cx.listener(|this, checked, _, cx| {
                                            this.settings.auto_review_enabled = *checked;
                                            if *checked
                                                && this.settings.auto_poll_interval_secs.is_none()
                                            {
                                                this.settings.auto_poll_interval_secs = Some(300);
                                            }
                                            this.persist_settings_only(cx);
                                            cx.notify();
                                        })),
                                ),
                            ),
                    )
                    .when(
                        self.settings.auto_review_enabled
                            && self.settings.auto_poll_interval_secs.is_none(),
                        |col| {
                            col.child(
                                div()
                                    .text_xs()
                                    .text_color(color_amber())
                                    .child("Background Auto-Poll is Off — new PRs will only be detected when you manually refresh."),
                            )
                        },
                    )
                    .when(
                        self.settings.auto_review_enabled
                            && self.settings.git_worktree_base_dir.is_none(),
                        |col| {
                            col.child(
                                div()
                                    .text_xs()
                                    .text_color(color_amber())
                                    .child("Set a Git Worktree Base Directory in Concurrency & Git so auto-reviews can be queued."),
                            )
                        },
                    )
                    .child(div().h(px(1.)).w_full().bg(theme.border))
                    .child(div().text_xs().font_semibold().child("Background Auto-Poll Interval"))
                    .child(
                        h_flex().gap_2().flex_wrap().children(
                            poll_options.into_iter().map(|(secs, label)| {
                                let active = self.settings.auto_poll_interval_secs == secs;
                                Button::new(gpui_kit::ElementId::Name(
                                    format!("poll-{label}").into(),
                                ))
                                .small()
                                .when(active, |b| b.primary())
                                .when(!active, |b| b.ghost())
                                .label(label)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.settings.auto_poll_interval_secs = secs;
                                    this.persist_settings_only(cx);
                                    cx.notify();
                                }))
                            }),
                        ),
                    ),
            )
            // Phases Folder & Telemetry
            .child(
                v_flex()
                    .w_full()
                    .p_4()
                    .gap_3()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .child(div().text_sm().font_semibold().child("Phases & Usage Telemetry"))
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .gap_3()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_color(theme.muted_foreground)
                                    .truncate()
                                    .child("~/.stitch/pr-reviewer/"),
                            )
                            .child(
                                Button::new("open-phases-folder-btn")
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
                                                let _ = cx.update(|_, cx| {
                                                    ent.update(cx, |this, cx| {
                                                        this.status_banner = Some(match res {
                                                            Ok(dir) => (
                                                                true,
                                                                format!(
                                                                    "Opened {}",
                                                                    dir.display()
                                                                ),
                                                            ),
                                                            Err(e) => (false, format!("{e}")),
                                                        });
                                                        cx.notify();
                                                    });
                                                });
                                            })
                                            .detach();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.foreground)
                            .child(format!(
                                "Reviewed PRs: {} · Logged sessions: {} · Tokens: {} in / {} out",
                                self.usage_summary.reviewed_pr_count,
                                self.usage_summary.session_count,
                                self.usage_summary.total_input_tokens,
                                self.usage_summary.total_output_tokens,
                            )),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Local review history and LLM token telemetry are retained for 30 days in stitch-review.db."),
                    ),
            )
            // Setup Wizard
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
                            .min_w_0()
                            .gap_3()
                            .justify_between()
                            .items_center()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(div().text_sm().font_semibold().child("Setup Wizard"))
                                    .child(
                                        div()
                                            .w_full()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child("Re-run the guided setup for Stitch import, Copilot, code hosts, Confluence, and starter phases."),
                                    ),
                            )
                            .child(
                                Button::new("open-setup-wizard-btn")
                                    .ghost()
                                    .small()
                                    .icon(Icon::new(LucideIcon::Sparkles).xsmall())
                                    .label("Run Setup Wizard")
                                    .on_click(|_, _, cx| {
                                        WindowManager::open_onboarding_window(false, cx);
                                    }),
                            ),
                    ),
            )
            // Application Updates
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
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                v_flex()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_semibold()
                                            .child("Application Updates"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child("Check GitHub Releases for new versions of Stitch Review."),
                                    ),
                            )
                            .child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(theme.radius)
                                    .bg(theme.background)
                                    .border_1()
                                    .border_color(theme.border)
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(format!("Version {APP_VERSION}")),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .p_3()
                            .rounded(theme.radius)
                            .bg(theme.background)
                            .border_1()
                            .border_color(theme.border)
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .flex_1()
                                    .min_w_0()
                                    .when(
                                        is_checking_updates
                                            || is_downloading_update
                                            || is_installing_update,
                                        |row| row.child(Spinner::new().xsmall()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(update_status_text),
                                    ),
                            )
                            .child(match &update_status {
                                UpdateStatus::ReadyToInstall { .. } => {
                                    let backend_install = self.backend.clone();
                                    let state_opt = update_ui_entity.clone();
                                    Button::new("settings-restart-install-update")
                                        .primary()
                                        .small()
                                        .icon(Icon::new(LucideIcon::RefreshCw).xsmall())
                                        .label("Restart & Install")
                                        .on_click(move |_, window, cx| {
                                            if has_active_reviews {
                                                if let Some(ref st) = state_opt {
                                                    open_update_modal(
                                                        backend_install.clone(),
                                                        st.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                }
                                            } else {
                                                trigger_install_ready_update(
                                                    backend_install.clone(),
                                                    window,
                                                    cx,
                                                );
                                            }
                                        })
                                }
                                UpdateStatus::Available { .. }
                                | UpdateStatus::Downloading { .. } => {
                                    let backend_view = self.backend.clone();
                                    let state_opt = update_ui_entity.clone();
                                    Button::new("settings-view-update")
                                        .outline()
                                        .small()
                                        .icon(Icon::new(LucideIcon::Download).xsmall())
                                        .label("View Update")
                                        .on_click(move |_, window, cx| {
                                            if let Some(ref st) = state_opt {
                                                open_update_modal(
                                                    backend_view.clone(),
                                                    st.clone(),
                                                    window,
                                                    cx,
                                                );
                                            }
                                        })
                                }
                                _ => {
                                    let backend_check = self.backend.clone();
                                    Button::new("settings-check-updates")
                                        .small()
                                        .disabled(
                                            is_updater_disabled
                                                || is_checking_updates
                                                || is_installing_update,
                                        )
                                        .loading(is_checking_updates)
                                        .icon(Icon::new(LucideIcon::RefreshCw).xsmall())
                                        .label(if is_checking_updates {
                                            "Checking..."
                                        } else {
                                            "Check for Updates"
                                        })
                                        .on_click(move |_, _, _| {
                                            let b = backend_check.clone();
                                            drop(spawn_tokio(async move {
                                                let _ = b.check_for_updates(true).await;
                                            }));
                                        })
                                }
                            }),
                    )
                    .child(div().h(px(1.)).w_full().bg(theme.border))
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .w_full()
                            .child(
                                v_flex()
                                    .gap_0p5()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .child("Automatically check for updates"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child("Periodically check GitHub Releases in the background."),
                                    ),
                            )
                            .child(
                                div().flex_shrink_0().child(
                                    Switch::new("updates-auto-check-switch")
                                        .checked(auto_check_updates)
                                        .on_change(cx.listener(|this, checked, _, cx| {
                                            this.settings.updates.auto_check = *checked;
                                            this.persist_settings_only(cx);
                                            cx.notify();
                                        })),
                                ),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .w_full()
                            .child(
                                v_flex()
                                    .gap_0p5()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .child("Automatically download updates in background"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(if can_auto_install_updates {
                                                "Download and verify new installers automatically before prompting to restart."
                                            } else {
                                                "Download and verify new installers automatically (auto-install is currently Windows-only)."
                                            }),
                                    ),
                            )
                            .child(
                                div().flex_shrink_0().child(
                                    Switch::new("updates-auto-download-switch")
                                        .checked(auto_download_updates)
                                        .on_change(cx.listener(|this, checked, _, cx| {
                                            this.settings.updates.auto_download = *checked;
                                            this.persist_settings_only(cx);
                                            cx.notify();
                                        })),
                                ),
                            ),
                    )
                    .when_some(skipped_update_version, |card, skipped_ver| {
                        let backend_clear = self.backend.clone();
                        card.child(div().h(px(1.)).w_full().bg(theme.border)).child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(format!("Skipped version v{skipped_ver}")),
                                )
                                .child(
                                    Button::new("clear-skipped-update-version")
                                        .ghost()
                                        .xsmall()
                                        .label("Clear")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.settings.updates.skipped_version = None;
                                            let b = backend_clear.clone();
                                            drop(spawn_tokio(async move {
                                                let _ = b.clear_skipped_update_version().await;
                                            }));
                                            cx.notify();
                                        })),
                                ),
                        )
                    }),
            )
            .into_any_element()
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let active_tab = self.active_tab;

        let body = match active_tab {
            SettingsTab::Connectors => self.render_connectors_tab(cx),
            SettingsTab::Copilot => self.render_copilot_tab(cx),
            SettingsTab::Personas => self.render_personas_tab(cx),
            SettingsTab::Concurrency => self.render_concurrency_tab(cx),
            SettingsTab::General => self.render_general_tab(cx),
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
                        .child("Stitch Review — Settings"),
                ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    // Left Navigation Rail
                    .child(
                        v_flex()
                            .flex_shrink_0()
                            .w(px(190.))
                            .h_full()
                            .p_3()
                            .gap_1()
                            .border_r_1()
                            .border_color(theme.border)
                            .bg(theme.sidebar)
                            .children(SettingsTab::ALL.into_iter().map(|tab| {
                                let selected = active_tab == tab;
                                h_flex()
                                    .id(gpui_kit::ElementId::Name(
                                        format!("settings-nav-{}", tab.label()).into(),
                                    ))
                                    .w_full()
                                    .items_center()
                                    .justify_start()
                                    .gap_2p5()
                                    .px_3()
                                    .py_1p5()
                                    .rounded(theme.radius)
                                    .cursor_pointer()
                                    .when(selected, |el| {
                                        el.bg(theme.primary).text_color(theme.primary_foreground)
                                    })
                                    .when(!selected, |el| {
                                        el.text_color(theme.foreground)
                                            .hover(|s| s.bg(theme.secondary))
                                    })
                                    .child(
                                        Icon::new(tab.icon())
                                            .xsmall()
                                            .text_color(if selected {
                                                theme.primary_foreground
                                            } else {
                                                theme.muted_foreground
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .when(selected, |d| d.font_semibold())
                                            .child(tab.label()),
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.active_tab = tab;
                                        this.status_banner = None;
                                        cx.notify();
                                    }))
                            })),
                    )
                    // Right Scrollable Content Pane
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .h_full()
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
                                                        Button::new("settings-banner-dismiss")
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
                    ),
            )
            .into_any_element()
    }
}

fn render_source_picker_row<F>(
    label: &str,
    options: &[(&str, &str)],
    current: &str,
    on_cycle: F,
) -> AnyElement
where
    F: Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static,
{
    let display = options
        .iter()
        .find(|(_, val)| *val == current)
        .map(|(lbl, _)| *lbl)
        .unwrap_or("None");

    h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .child(div().text_xs().child(label.to_string()))
        .child(
            Button::new(gpui_kit::ElementId::Name(
                format!("src-cycle-{label}").into(),
            ))
            .ghost()
            .small()
            .label(SharedString::from(display))
            .on_click(on_cycle),
        )
        .into_any_element()
}

fn render_keychain_badge(configured: bool) -> AnyElement {
    div()
        .px_2()
        .py_0p5()
        .rounded(px(999.))
        .bg(if configured {
            color_green_surface()
        } else {
            color_amber_surface()
        })
        .text_xs()
        .text_color(if configured {
            color_green()
        } else {
            color_amber()
        })
        .child(if configured {
            "Configured (Keychain)"
        } else {
            "Not configured"
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn general_is_first_settings_tab() {
        assert_eq!(SettingsTab::ALL[0], SettingsTab::General);
    }
}
