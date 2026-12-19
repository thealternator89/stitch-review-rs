pub mod configure_subview;
pub mod pr_row;
pub mod progress_subview;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::select::{SearchableVec, SelectEvent, SelectState};
use gpui_kit::component::slider::{SliderEvent, SliderState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, Focusable as _, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, PathPromptOptions, Render, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window, div, px,
};

use crate::backend::{BackendEvent, ReviewBackend, WorkerPoolStatus};
use crate::domain::{
    AppSettings, CopilotAuthStatus, CopilotModelInfo, PrKey, PrListItem, PrMetadata, PrReviewState,
    PrTab, RepoLocationStatus, ReviewJobConfig, ReviewPhase, ReviewProgressSnapshot, ThemeMode,
    default_parallelism, is_phase_model_missing, lookup_remembered_author_persona,
    lookup_remembered_repo_path, parse_any_pr_url, pr_author_key, resolve_effective_parallelism,
    system_cpu_count,
};
use crate::infrastructure::runtime::spawn_tokio;
use crate::infrastructure::updater::UpdateStatus;
use crate::ui::components::dialogs::{
    open_auto_clone_dialog, open_dirty_repo_dialog, open_repo_name_conflict_dialog,
    open_stale_review_dialog,
};
use crate::ui::components::model_dropdown::build_model_select_state;
use crate::ui::components::titlebar_button_slot;
use crate::ui::components::update_modal::open_update_modal;
use crate::ui::settings_window::SettingsTab;
use crate::ui::popup::configure_subview::{
    ConfigureCallbacks, ConfigureDraftState, PersonaOption, render_configure_subview,
};
use crate::ui::popup::pr_row::{PrRowCallbacks, render_pr_row};
use crate::ui::popup::progress_subview::{ProgressCallbacks, render_progress_subview};
use crate::ui::theme::{
    apply_theme_mode, color_amber, color_blue, color_blue_surface, color_green, color_red,
    color_red_surface,
};
use crate::ui::window_manager::{BLUR_TOGGLE_DEBOUNCE, WindowManager};

enum PopupScreen {
    List,
    Configure(Box<ConfigureDraftState>),
    Progress { pr_key: PrKey },
}

pub struct ToolboxPopupView {
    backend: Arc<dyn ReviewBackend>,
    active_tab: PrTab,
    items: Vec<PrListItem>,
    tab_counts: HashMap<PrTab, usize>,
    phases: Vec<ReviewPhase>,
    models: Vec<CopilotModelInfo>,
    models_loading: bool,
    settings: AppSettings,
    auth_status: CopilotAuthStatus,
    worker_status: WorkerPoolStatus,
    active_progress: Option<ReviewProgressSnapshot>,
    search_input: Entity<InputState>,
    search_query: String,
    refreshing: bool,
    show_hidden: bool,
    popup_error: Option<String>,
    screen: PopupScreen,
    list_gen: u64,
    progress_gen: u64,
    models_gen: u64,
    repo_check_gen: u64,
    initial_tab_resolved: bool,
    has_been_active: bool,
    _subscriptions: Vec<Subscription>,
    _draft_subscriptions: Vec<Subscription>,
}

impl ToolboxPopupView {
    pub fn new(backend: Arc<dyn ReviewBackend>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Search PRs or paste PR URL...")
        });

        let search_sub = cx.subscribe(&search_input, |this, input, event, cx| {
            if matches!(event, InputEvent::Change) {
                this.search_query = input.read(cx).value().to_string();
                cx.notify();
            }
        });

        // Blur-to-dismiss guarded by active_modal_count, active dialogs/sheets, and initial activation
        let activation_sub = cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.has_been_active = true;
                return;
            }
            if !WindowManager::has_tray(cx) {
                return;
            }
            if WindowManager::is_modal_active(cx)
                || window.has_active_dialog(cx)
                || window.has_active_sheet(cx)
            {
                return;
            }
            if !this.has_been_active && WindowManager::popup_age(cx) < BLUR_TOGGLE_DEBOUNCE {
                return;
            }
            WindowManager::dismiss_popup_on_blur(window, cx);
        });

        let appearance_sub = window.observe_window_appearance(|window, cx| {
            if WindowManager::current_theme(cx) == ThemeMode::Auto {
                apply_theme_mode(ThemeMode::Auto, Some(window), cx);
            }
        });

        let mut subscriptions = vec![search_sub, activation_sub, appearance_sub];
        if let Some(update_state) = WindowManager::update_state(cx) {
            let update_sub = cx.observe(&update_state, |_, _, cx| cx.notify());
            subscriptions.push(update_sub);
        }

        let mut view = Self {
            backend: backend.clone(),
            active_tab: PrTab::Assigned,
            items: Vec::new(),
            tab_counts: HashMap::new(),
            phases: Vec::new(),
            models: Vec::new(),
            models_loading: true,
            settings: AppSettings::default(),
            auth_status: CopilotAuthStatus::Checking,
            worker_status: WorkerPoolStatus::default(),
            active_progress: None,
            search_input,
            search_query: String::new(),
            refreshing: false,
            show_hidden: false,
            popup_error: None,
            screen: PopupScreen::List,
            list_gen: 0,
            progress_gen: 0,
            models_gen: 0,
            repo_check_gen: 0,
            initial_tab_resolved: false,
            has_been_active: window.is_window_active(),
            _subscriptions: subscriptions,
            _draft_subscriptions: Vec::new(),
        };

        view.reload_all(window, cx);
        view.listen_to_backend_events(window, cx);
        view
    }

    fn listen_to_backend_events(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut rx = self.backend.subscribe();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                while let Ok(ev) = rx.recv().await {
                    let ok = cx.update(|window, cx| {
                        entity.update(cx, |this, cx| match ev {
                            BackendEvent::PrListChanged | BackendEvent::ReviewCompleted(_) => {
                                this.reload_prs(window, cx);
                            }
                            BackendEvent::ReviewProgressUpdated(snap) => {
                                if let PopupScreen::Progress { ref pr_key } = this.screen
                                    && *pr_key == snap.pr_key
                                {
                                    this.active_progress = Some(snap);
                                    cx.notify();
                                }
                            }
                            BackendEvent::WorkerPoolChanged(ws) => {
                                this.worker_status = ws;
                                cx.notify();
                            }
                            BackendEvent::AuthStatusChanged(auth) => {
                                this.auth_status = auth;
                                this.refresh_models(window, cx);
                                cx.notify();
                            }
                            BackendEvent::SettingsChanged(settings) => {
                                this.settings = settings;
                                cx.notify();
                            }
                            BackendEvent::ReviewError { pr_key, error } => {
                                if matches!(
                                    &this.screen,
                                    PopupScreen::Progress { pr_key: active } if *active == pr_key
                                ) {
                                    this.screen = PopupScreen::List;
                                    this.active_progress = None;
                                }
                                if error.is_dirty_repo && !window.has_active_dialog(cx) {
                                    open_dirty_repo_dialog(error.message.clone(), window, cx);
                                }
                                this.reload_prs(window, cx);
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

    fn reload_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reload_prs(window, cx);
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let (phases, models, settings, auth, ws) = spawn_tokio(async move {
                    tokio::join!(
                        backend.load_phases(),
                        backend.list_models(),
                        backend.get_settings(),
                        backend.get_auth_status(),
                        backend.get_worker_status(),
                    )
                })
                .await;

                let _ = cx.update(|window, cx| {
                    entity.update(cx, |this, cx| {
                        if let Ok(p) = phases {
                            this.phases = p;
                        }
                        if let Ok(m) = models {
                            this.models = m;
                        }
                        this.models_loading = false;
                        if let Ok(s) = settings {
                            this.settings = s;
                        }
                        if let Ok(a) = auth {
                            this.auth_status = a;
                        }
                        if let Ok(w) = ws {
                            this.worker_status = w;
                        }
                        this.sync_configure_models(window, cx);
                        cx.notify();
                    });
                });
            })
            .detach();
    }

    fn sync_configure_models(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let PopupScreen::Configure(ref mut draft) = self.screen {
            let selected = draft
                .model_select
                .read(cx)
                .selected_value()
                .cloned()
                .unwrap_or_else(|| self.settings.copilot_model.clone());
            if !self.models.is_empty() {
                draft.model_select = build_model_select_state(&self.models, &selected, window, cx);
            }
            if !self.models_loading {
                for p in &self.phases {
                    if is_phase_model_missing(p, &self.models, false) {
                        draft.enabled_phase_ids.remove(&p.id);
                    }
                }
            }
        }
    }

    fn refresh_models(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.models_gen = self.models_gen.wrapping_add(1);
        let req_gen = self.models_gen;
        self.models_loading = true;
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
                        this.models_loading = false;
                        if let Ok(loaded) = res {
                            this.models = loaded;
                            this.sync_configure_models(window, cx);
                        }
                        cx.notify();
                    });
                });
            })
            .detach();
    }

    fn reload_prs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.list_gen = self.list_gen.wrapping_add(1);
        let req_gen = self.list_gen;
        let tab = self.active_tab;
        let initial_tab_resolved = self.initial_tab_resolved;
        let backend = self.backend.clone();
        let entity = cx.entity().clone();

        window
            .spawn(cx, async move |cx| {
                let (resolved_tab, items, counts) = spawn_tokio(async move {
                    let counts = backend.tab_counts().await;
                    let active_count = counts
                        .as_ref()
                        .ok()
                        .and_then(|c| c.get(&PrTab::Active).copied())
                        .unwrap_or(0);
                    let resolved_tab =
                        resolve_popup_tab(tab, active_count, initial_tab_resolved);
                    let items = backend.list_prs(resolved_tab).await;
                    (resolved_tab, items, counts)
                })
                .await;
                let _ = cx.update(|_, cx| {
                    entity.update(cx, |this, cx| {
                        if this.list_gen != req_gen {
                            return;
                        }
                        if this.active_tab != resolved_tab {
                            this.show_hidden = false;
                        }
                        this.active_tab = resolved_tab;
                        this.initial_tab_resolved = true;
                        if let Ok(list) = items {
                            if !list.iter().any(|i| i.is_hidden) {
                                this.show_hidden = false;
                            }
                            this.items = list;
                        }
                        if let Ok(c) = counts {
                            this.tab_counts = c;
                        }
                        cx.notify();
                    });
                });
            })
            .detach();
    }

    fn open_configure_with_resolved_path(
        &mut self,
        pr: PrMetadata,
        is_rereview: bool,
        repo_path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_configure_for_pr(pr, is_rereview, false, true, window, cx);
        if let PopupScreen::Configure(ref draft) = self.screen
            && draft.repo_input.read(cx).value().trim().is_empty()
        {
            draft.repo_input.update(cx, |input, cx| {
                input.set_value(repo_path.to_string_lossy().to_string(), window, cx);
            });
            cx.notify();
        }
    }

    fn enqueue_quick_review_with_path(
        &mut self,
        pr: PrMetadata,
        is_rereview: bool,
        repo_path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings.git_worktree_base_dir.is_none() {
            self.open_configure_with_resolved_path(pr, is_rereview, repo_path, window, cx);
            return;
        }

        let enabled_phase_ids: Vec<String> = self
            .phases
            .iter()
            .filter(|p| {
                p.mode.runs_in_manual()
                    && p.template_error.is_none()
                    && !is_phase_model_missing(p, &self.models, self.models_loading)
            })
            .map(|p| p.id.clone())
            .collect();

        if enabled_phase_ids.is_empty() {
            self.open_configure_with_resolved_path(pr, is_rereview, repo_path, window, cx);
            return;
        }

        let cpu = system_cpu_count();
        let global_g = self
            .settings
            .global_parallelism
            .unwrap_or_else(|| default_parallelism(cpu))
            .max(1);
        let per_pr = resolve_effective_parallelism(
            self.settings.per_pr_parallelism,
            self.settings.max_parallelism,
            cpu,
        )
        .min(global_g)
        .max(1);
        let persona = lookup_remembered_author_persona(&self.settings, &pr_author_key(&pr));

        let config = ReviewJobConfig {
            repo_path,
            enabled_phase_ids,
            model_override: self.settings.copilot_model.clone(),
            persona_name: persona,
            per_pr_parallelism: per_pr,
            critic_enabled: self.settings.pr_reviewer.critic_enabled,
            custom_instructions: String::new(),
            is_auto: false,
        };

        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let _ = spawn_tokio(async move { backend.enqueue_review(pr, config).await }).await;
                let _ = cx.update(|window, cx| {
                    entity.update(cx, |this, cx| {
                        this.reload_prs(window, cx);
                    });
                });
            })
            .detach();
    }

    fn handle_quick_review(&mut self, pr: PrMetadata, window: &mut Window, cx: &mut Context<Self>) {
        let is_rereview = self
            .items
            .iter()
            .any(|i| i.key == PrKey::from_metadata(&pr) && i.state == PrReviewState::Reviewed);

        self.repo_check_gen = self.repo_check_gen.wrapping_add(1);
        let req_gen = self.repo_check_gen;
        let backend = self.backend.clone();
        let pr_check = pr.clone();
        let entity = cx.entity().clone();

        window
            .spawn(cx, async move |cx| {
                let status =
                    spawn_tokio(async move { backend.inspect_repo_location(&pr_check).await }).await;
                let _ = cx.update(|window, cx| {
                    enum QuickOutcome {
                        Found(PathBuf),
                        NeedsClone(crate::domain::RepoAutoClonePlan),
                        Conflict(crate::domain::RepoNameConflict),
                        OpenConfigure,
                    }

                    let mut outcome = None;
                    entity.update(cx, |this, _| {
                        if this.repo_check_gen != req_gen {
                            return;
                        }
                        outcome = Some(match status {
                            Ok(RepoLocationStatus::Found(path)) => QuickOutcome::Found(path),
                            Ok(RepoLocationStatus::NeedsClone(plan)) => {
                                QuickOutcome::NeedsClone(plan)
                            }
                            Ok(RepoLocationStatus::NameConflict(conflict)) => {
                                QuickOutcome::Conflict(conflict)
                            }
                            Ok(RepoLocationStatus::NoBaseDir)
                            | Ok(RepoLocationStatus::CloneUnavailable { .. })
                            | Err(_) => QuickOutcome::OpenConfigure,
                        });
                    });

                    let Some(outcome) = outcome else {
                        return;
                    };

                    match outcome {
                        QuickOutcome::Found(path) => {
                            entity.update(cx, |this, cx| {
                                this.enqueue_quick_review_with_path(
                                    pr,
                                    is_rereview,
                                    path,
                                    window,
                                    cx,
                                );
                            });
                        }
                        QuickOutcome::NeedsClone(plan) => {
                            if window.has_active_dialog(cx) {
                                return;
                            }
                            let backend_for_dialog =
                                entity.read(cx).backend.clone();
                            let ent_cloned = entity.clone();
                            let pr_cloned = pr.clone();
                            let ent_manual = entity.clone();
                            let pr_manual = pr.clone();
                            open_auto_clone_dialog(
                                pr,
                                plan,
                                backend_for_dialog,
                                Some("Select Manually"),
                                Rc::new(move |cloned_path, window, cx| {
                                    ent_cloned.update(cx, |this, cx| {
                                        this.settings.repo_paths.insert(
                                            pr_cloned.repository_name.clone(),
                                            cloned_path.clone(),
                                        );
                                        this.enqueue_quick_review_with_path(
                                            pr_cloned.clone(),
                                            is_rereview,
                                            cloned_path,
                                            window,
                                            cx,
                                        );
                                    });
                                }),
                                Some(Rc::new(move |window, cx| {
                                    ent_manual.update(cx, |this, cx| {
                                        this.open_configure_for_pr(
                                            pr_manual.clone(),
                                            is_rereview,
                                            true,
                                            true,
                                            window,
                                            cx,
                                        );
                                    });
                                })),
                                window,
                                cx,
                            );
                        }
                        QuickOutcome::Conflict(conflict) => {
                            if window.has_active_dialog(cx) {
                                return;
                            }
                            let ent_manual = entity.clone();
                            let pr_manual = pr.clone();
                            open_repo_name_conflict_dialog(
                                pr,
                                conflict,
                                Some("Select Manually"),
                                Some(Rc::new(move |window, cx| {
                                    ent_manual.update(cx, |this, cx| {
                                        this.open_configure_for_pr(
                                            pr_manual.clone(),
                                            is_rereview,
                                            true,
                                            true,
                                            window,
                                            cx,
                                        );
                                    });
                                })),
                                window,
                                cx,
                            );
                        }
                        QuickOutcome::OpenConfigure => {
                            entity.update(cx, |this, cx| {
                                this.open_configure_for_pr(
                                    pr,
                                    is_rereview,
                                    true,
                                    true,
                                    window,
                                    cx,
                                );
                            });
                        }
                    }
                });
            })
            .detach();
    }

    pub fn open_configure_for_pr(
        &mut self,
        pr: PrMetadata,
        is_rereview: bool,
        focus_repo: bool,
        skip_auto_clone_prompt: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let initial_repo = lookup_remembered_repo_path(&self.settings, &pr.repository_name)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();

        let repo_input = cx.new(|cx| {
            let mut st = InputState::new(window, cx).placeholder("/path/to/local/repo");
            if !initial_repo.is_empty() {
                st.set_value(initial_repo.clone(), window, cx);
            }
            st
        });
        if focus_repo {
            repo_input.focus_handle(cx).focus(window, cx);
        }

        let enabled_phase_ids: HashSet<String> = self
            .phases
            .iter()
            .filter(|p| {
                p.mode.runs_in_manual()
                    && p.template_error.is_none()
                    && !is_phase_model_missing(p, &self.models, self.models_loading)
            })
            .map(|p| p.id.clone())
            .collect();

        let model_select = build_model_select_state(
            &self.models,
            &self.settings.copilot_model,
            window,
            cx,
        );

        let mut persona_options = vec![PersonaOption {
            name: "None".to_string(),
        }];
        for p in &self.settings.pr_reviewer.personas {
            persona_options.push(PersonaOption {
                name: p.name.clone(),
            });
        }
        let remembered_persona =
            lookup_remembered_author_persona(&self.settings, &pr_author_key(&pr));
        let persona_row = persona_options
            .iter()
            .position(|o| o.name.eq_ignore_ascii_case(&remembered_persona))
            .unwrap_or(0);
        let persona_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(persona_options),
                Some(gpui_kit::component::IndexPath::default().row(persona_row)),
                window,
                cx,
            )
        });

        let cpu = system_cpu_count();
        let max_g = self
            .settings
            .global_parallelism
            .unwrap_or_else(|| default_parallelism(cpu))
            .max(1);
        let initial_p = self
            .settings
            .per_pr_parallelism
            .unwrap_or(2)
            .clamp(1, max_g);

        let per_pr_slider = cx.new(|_| {
            SliderState::new()
                .min(1.0)
                .max(max_g as f32)
                .step(1.0)
                .default_value(initial_p as f32)
        });

        let slider_sub = cx.subscribe(&per_pr_slider, |this, _, event, cx| {
            let val = match event {
                SliderEvent::Change(v) | SliderEvent::Release(v) => v.start().round() as usize,
            };
            if let PopupScreen::Configure(ref mut draft) = this.screen {
                draft.per_pr_parallelism = val.clamp(1, draft.max_global_parallelism);
                cx.notify();
            }
        });

        let persona_sub = cx.subscribe(&persona_select, |this, _, event, cx| {
            if let SelectEvent::Confirm(Some(persona_name)) = event
                && let PopupScreen::Configure(ref draft) = this.screen
            {
                let author_key = pr_author_key(&draft.pr);
                let backend = this.backend.clone();
                let pname = persona_name.clone();
                crate::infrastructure::runtime::runtime().spawn(async move {
                    let _ = backend.remember_author_persona(&author_key, &pname).await;
                });
                cx.notify();
            }
        });

        let instructions_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Optional custom instructions for this review...")
        });

        let pr_for_inspect = pr.clone();
        self._draft_subscriptions = vec![slider_sub, persona_sub];
        self.screen = PopupScreen::Configure(Box::new(ConfigureDraftState {
            pr,
            is_rereview,
            repo_input,
            enabled_phase_ids,
            model_select,
            persona_select,
            per_pr_slider,
            per_pr_parallelism: initial_p,
            max_global_parallelism: max_g,
            critic_enabled: self.settings.pr_reviewer.critic_enabled,
            instructions_input,
        }));
        self.refresh_phases(window, cx);
        if self.models.len() <= 1 && !self.models_loading {
            self.refresh_models(window, cx);
        }
        if initial_repo.is_empty() && !skip_auto_clone_prompt {
            self.repo_check_gen = self.repo_check_gen.wrapping_add(1);
            let req_gen = self.repo_check_gen;
            let target_key = PrKey::from_metadata(&pr_for_inspect);
            let backend = self.backend.clone();
            let entity = cx.entity().clone();
            window
                .spawn(cx, async move |cx| {
                    let status = spawn_tokio(async move {
                        backend.inspect_repo_location(&pr_for_inspect).await
                    })
                    .await;
                    let _ = cx.update(|window, cx| {
                        enum CfgOutcome {
                            Found(PathBuf),
                            NeedsClone(crate::domain::RepoAutoClonePlan, PrMetadata),
                            Conflict(crate::domain::RepoNameConflict, PrMetadata),
                        }

                        let mut outcome = None;
                        entity.update(cx, |this, cx| {
                            if this.repo_check_gen != req_gen {
                                return;
                            }
                            let PopupScreen::Configure(ref draft) = this.screen else {
                                return;
                            };
                            if PrKey::from_metadata(&draft.pr) != target_key
                                || !draft.repo_input.read(cx).value().trim().is_empty()
                            {
                                return;
                            }
                            match status {
                                Ok(RepoLocationStatus::Found(path)) => {
                                    outcome = Some(CfgOutcome::Found(path));
                                }
                                Ok(RepoLocationStatus::NeedsClone(plan)) => {
                                    outcome =
                                        Some(CfgOutcome::NeedsClone(plan, draft.pr.clone()));
                                }
                                Ok(RepoLocationStatus::NameConflict(conflict)) => {
                                    outcome =
                                        Some(CfgOutcome::Conflict(conflict, draft.pr.clone()));
                                }
                                _ => {}
                            }
                        });

                        match outcome {
                            Some(CfgOutcome::Found(path)) => {
                                entity.update(cx, |this, cx| {
                                    if let PopupScreen::Configure(ref draft) = this.screen {
                                        draft.repo_input.update(cx, |input, cx| {
                                            input.set_value(
                                                path.to_string_lossy().to_string(),
                                                window,
                                                cx,
                                            );
                                        });
                                        cx.notify();
                                    }
                                });
                            }
                            Some(CfgOutcome::NeedsClone(plan, pr)) => {
                                if window.has_active_dialog(cx) {
                                    return;
                                }
                                let backend_for_dialog = entity.read(cx).backend.clone();
                                let ent_cloned = entity.clone();
                                let expected_key = target_key.clone();
                                open_auto_clone_dialog(
                                    pr,
                                    plan,
                                    backend_for_dialog,
                                    None,
                                    Rc::new(move |cloned_path, window, cx| {
                                        ent_cloned.update(cx, |this, cx| {
                                            if let PopupScreen::Configure(ref draft) = this.screen
                                                && PrKey::from_metadata(&draft.pr) == expected_key
                                            {
                                                this.settings.repo_paths.insert(
                                                    draft.pr.repository_name.clone(),
                                                    cloned_path.clone(),
                                                );
                                                draft.repo_input.update(cx, |input, cx| {
                                                    input.set_value(
                                                        cloned_path.to_string_lossy().to_string(),
                                                        window,
                                                        cx,
                                                    );
                                                });
                                                cx.notify();
                                            }
                                        });
                                    }),
                                    None,
                                    window,
                                    cx,
                                );
                            }
                            Some(CfgOutcome::Conflict(conflict, pr)) => {
                                if window.has_active_dialog(cx) {
                                    return;
                                }
                                let ent_browse = entity.clone();
                                open_repo_name_conflict_dialog(
                                    pr,
                                    conflict,
                                    Some("Browse Folder..."),
                                    Some(Rc::new(move |window, cx| {
                                        ent_browse.update(cx, |this, cx| {
                                            this.browse_repo_path(window, cx);
                                        });
                                    })),
                                    window,
                                    cx,
                                );
                            }
                            None => {}
                        }
                    });
                })
                .detach();
        }
        cx.notify();
    }

    fn refresh_phases(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move { backend.load_phases().await }).await;
                let _ = cx.update(|_, cx| {
                    entity.update(cx, |this, cx| {
                        if let Ok(loaded) = res {
                            let old_ids: HashSet<String> =
                                this.phases.iter().map(|p| p.id.clone()).collect();
                            if let PopupScreen::Configure(ref mut draft) = this.screen {
                                for p in &loaded {
                                    if !old_ids.contains(&p.id)
                                        && p.template_error.is_none()
                                        && !is_phase_model_missing(
                                            p,
                                            &this.models,
                                            this.models_loading,
                                        )
                                    {
                                        draft.enabled_phase_ids.insert(p.id.clone());
                                    }
                                }
                            }
                            this.phases = loaded;
                            cx.notify();
                        }
                    });
                });
            })
            .detach();
    }

    fn open_progress_for_pr(
        &mut self,
        pr_key: PrKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.screen = PopupScreen::Progress {
            pr_key: pr_key.clone(),
        };
        self.active_progress = None;
        self.progress_gen = self.progress_gen.wrapping_add(1);
        let req_gen = self.progress_gen;
        let backend = self.backend.clone();
        let entity = cx.entity().clone();

        window
            .spawn(cx, async move |cx| {
                let snap =
                    spawn_tokio(async move { backend.get_review_progress(&pr_key).await }).await;
                let _ = cx.update(|_, cx| {
                    entity.update(cx, |this, cx| {
                        if this.progress_gen != req_gen {
                            return;
                        }
                        if let Ok(s) = snap {
                            this.active_progress = s;
                            cx.notify();
                        }
                    });
                });
            })
            .detach();
        cx.notify();
    }

    fn browse_repo_path(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let modal_guard = WindowManager::acquire_modal_guard(cx);
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Select Local Repository Folder".into()),
        });
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let _guard = modal_guard;
                let result = rx.await;
                let _ = cx.update(|window, cx| {
                    drop(_guard);
                    if let Ok(Ok(Some(paths))) = result
                        && let Some(path) = paths.into_iter().next()
                    {
                        entity.update(cx, |this, cx| {
                            if let PopupScreen::Configure(ref draft) = this.screen {
                                draft.repo_input.update(cx, |input, cx| {
                                    input.set_value(path.to_string_lossy().to_string(), window, cx);
                                });
                                cx.notify();
                            }
                        });
                    }
                });
            })
            .detach();
    }

    fn start_configured_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let PopupScreen::Configure(ref draft) = self.screen else {
            return;
        };
        let repo_str = draft.repo_input.read(cx).value().trim().to_string();
        if repo_str.is_empty() || draft.enabled_phase_ids.is_empty() {
            return;
        }
        let pr = draft.pr.clone();
        let pr_key = PrKey::from_metadata(&pr);
        let enabled_phase_ids: Vec<String> = self
            .phases
            .iter()
            .filter(|p| draft.enabled_phase_ids.contains(&p.id))
            .map(|p| p.id.clone())
            .collect();
        let model_override = draft
            .model_select
            .read(cx)
            .selected_value()
            .cloned()
            .unwrap_or_else(|| self.settings.copilot_model.clone());
        let persona_name = draft
            .persona_select
            .read(cx)
            .selected_value()
            .cloned()
            .unwrap_or_else(|| "None".to_string());
        let config = ReviewJobConfig {
            repo_path: PathBuf::from(repo_str),
            enabled_phase_ids,
            model_override,
            persona_name,
            per_pr_parallelism: draft.per_pr_parallelism,
            critic_enabled: draft.critic_enabled,
            custom_instructions: draft.instructions_input.read(cx).value().to_string(),
            is_auto: false,
        };

        let backend = self.backend.clone();
        let entity = cx.entity().clone();
        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move { backend.enqueue_review(pr, config).await }).await;
                let _ = cx.update(|window, cx| {
                    entity.update(cx, |this, cx| {
                        if res.is_ok() {
                            this.open_progress_for_pr(pr_key, window, cx);
                        }
                        this.reload_prs(window, cx);
                    });
                });
            })
            .detach();
    }
}

impl Render for ToolboxPopupView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let entity = cx.entity().clone();

        match self.screen {
            PopupScreen::Configure(ref draft) => {
                let e1 = entity.clone();
                let e2 = entity.clone();
                let e3 = entity.clone();
                let e4 = entity.clone();
                let e5 = entity.clone();
                let e6 = entity;
                let callbacks = ConfigureCallbacks {
                    on_back: Rc::new(move |_, cx| {
                        e1.update(cx, |this, cx| {
                            this.screen = PopupScreen::List;
                            this._draft_subscriptions.clear();
                            cx.notify();
                        });
                    }),
                    on_browse_repo: Rc::new(move |window, cx| {
                        e2.update(cx, |this, cx| this.browse_repo_path(window, cx));
                    }),
                    on_open_worktree_settings: Rc::new(move |_, cx| {
                        WindowManager::open_settings_window_to_tab(SettingsTab::Concurrency, cx);
                    }),
                    on_toggle_group: Rc::new(move |ids, checked, _, cx| {
                        e3.update(cx, |this, cx| {
                            if let PopupScreen::Configure(ref mut d) = this.screen {
                                for id in ids {
                                    if checked {
                                        d.enabled_phase_ids.insert(id);
                                    } else {
                                        d.enabled_phase_ids.remove(&id);
                                    }
                                }
                                cx.notify();
                            }
                        });
                    }),
                    on_toggle_phase: Rc::new(move |id, checked, _, cx| {
                        e4.update(cx, |this, cx| {
                            if let PopupScreen::Configure(ref mut d) = this.screen {
                                if checked {
                                    d.enabled_phase_ids.insert(id);
                                } else {
                                    d.enabled_phase_ids.remove(&id);
                                }
                                cx.notify();
                            }
                        });
                    }),
                    on_toggle_critic: Rc::new(move |checked, _, cx| {
                        e5.update(cx, |this, cx| {
                            if let PopupScreen::Configure(ref mut d) = this.screen {
                                d.critic_enabled = checked;
                                cx.notify();
                            }
                        });
                    }),
                    on_start_review: Rc::new(move |window, cx| {
                        e6.update(cx, |this, cx| this.start_configured_review(window, cx));
                    }),
                };

                return div()
                    .size_full()
                    .bg(theme.background)
                    .text_color(theme.foreground)
                    .child(render_configure_subview(
                        draft,
                        &self.phases,
                        &self.models,
                        self.models_loading,
                        self.settings.git_worktree_base_dir.is_some(),
                        &callbacks,
                        window,
                        cx,
                    ))
                    .into_any_element();
            }
            PopupScreen::Progress { ref pr_key } => {
                let pr_state = self
                    .items
                    .iter()
                    .find(|i| i.key == *pr_key)
                    .map(|i| i.state)
                    .unwrap_or(PrReviewState::Reviewing);
                let e1 = entity.clone();
                let e2 = entity;
                let callbacks = ProgressCallbacks {
                    on_back: Rc::new(move |_, cx| {
                        e1.update(cx, |this, cx| {
                            this.screen = PopupScreen::List;
                            this.active_progress = None;
                            cx.notify();
                        });
                    }),
                    on_cancel_review: Rc::new(move |key, window, cx| {
                        e2.update(cx, |this, cx| {
                            let backend = this.backend.clone();
                            let ent = cx.entity().clone();
                            window
                                .spawn(cx, async move |cx| {
                                    let _ =
                                        spawn_tokio(async move { backend.cancel_review(&key).await })
                                            .await;
                                    let _ = cx.update(|window, cx| {
                                        ent.update(cx, |this, cx| {
                                            this.screen = PopupScreen::List;
                                            this.active_progress = None;
                                            this.reload_prs(window, cx);
                                        });
                                    });
                                })
                                .detach();
                        });
                    }),
                    on_open_results: Rc::new(|key, _, cx| {
                        WindowManager::open_review_window(key, cx);
                    }),
                };

                return div()
                    .size_full()
                    .bg(theme.background)
                    .text_color(theme.foreground)
                    .child(render_progress_subview(
                        pr_key,
                        pr_state,
                        self.active_progress.as_ref(),
                        &callbacks,
                        window,
                        cx,
                    ))
                    .into_any_element();
            }
            PopupScreen::List => {}
        }

        // Main List Screen
        let query_lower = self.search_query.trim().to_ascii_lowercase();
        let parsed_url = parse_any_pr_url(&self.search_query);
        let filtered_items: Vec<&PrListItem> = self
            .items
            .iter()
            .filter(|item| {
                if query_lower.is_empty() || parsed_url.is_some() {
                    return true;
                }
                item.metadata.title.to_ascii_lowercase().contains(&query_lower)
                    || item.metadata.id.to_ascii_lowercase().contains(&query_lower)
                    || item
                        .metadata
                        .repository_name
                        .to_ascii_lowercase()
                        .contains(&query_lower)
                    || item.metadata.author.to_ascii_lowercase().contains(&query_lower)
            })
            .collect();

        let e_quick = entity.clone();
        let e_cfg = entity.clone();
        let e_cancel = entity.clone();
        let e_prog = entity.clone();
        let e_open_rereview = entity.clone();
        let e_err = entity.clone();
        let e_hide = entity.clone();
        let row_callbacks = PrRowCallbacks {
            on_quick_review: Rc::new(move |pr, window, cx| {
                e_quick.update(cx, |this, cx| this.handle_quick_review(pr, window, cx));
            }),
            on_configure: Rc::new(move |pr, is_re, window, cx| {
                e_cfg.update(cx, |this, cx| {
                    this.open_configure_for_pr(pr, is_re, false, false, window, cx);
                });
            }),
            on_cancel: Rc::new(move |key, window, cx| {
                e_cancel.update(cx, |this, cx| {
                    let backend = this.backend.clone();
                    let ent = cx.entity().clone();
                    window
                        .spawn(cx, async move |cx| {
                            let _ =
                                spawn_tokio(async move { backend.cancel_review(&key).await }).await;
                            let _ = cx.update(|window, cx| {
                                ent.update(cx, |this, cx| this.reload_prs(window, cx));
                            });
                        })
                        .detach();
                });
            }),
            on_view_progress: Rc::new(move |key, window, cx| {
                e_prog.update(cx, |this, cx| this.open_progress_for_pr(key, window, cx));
            }),
            on_open_results: Rc::new(move |item, window, cx| {
                if item.is_stale && !WindowManager::has_review_window(&item.key, cx) {
                    let key_open = item.key.clone();
                    let pr_rereview = item.metadata.clone();
                    let ent_rereview = e_open_rereview.clone();
                    open_stale_review_dialog(
                        item.metadata,
                        item.reviewed_commit_sha,
                        Rc::new(move |_, cx| {
                            WindowManager::open_review_window(key_open.clone(), cx);
                        }),
                        Rc::new(move |window, cx| {
                            ent_rereview.update(cx, |this, cx| {
                                this.handle_quick_review(pr_rereview.clone(), window, cx);
                            });
                        }),
                        window,
                        cx,
                    );
                } else {
                    WindowManager::open_review_window(item.key, cx);
                }
            }),
            on_dismiss_error: Rc::new(move |key, window, cx| {
                e_err.update(cx, |this, cx| {
                    let backend = this.backend.clone();
                    let ent = cx.entity().clone();
                    window
                        .spawn(cx, async move |cx| {
                            let _ =
                                spawn_tokio(async move { backend.dismiss_error(&key).await }).await;
                            let _ = cx.update(|window, cx| {
                                ent.update(cx, |this, cx| this.reload_prs(window, cx));
                            });
                        })
                        .detach();
                });
            }),
            on_show_dirty_dialog: Rc::new(|raw_err, window, cx| {
                open_dirty_repo_dialog(raw_err, window, cx);
            }),
            on_set_hidden: Rc::new(move |key, hidden, window, cx| {
                e_hide.update(cx, |this, cx| {
                    let backend = this.backend.clone();
                    let ent = cx.entity().clone();
                    window
                        .spawn(cx, async move |cx| {
                            let res = spawn_tokio(async move {
                                backend.set_pr_hidden(&key, hidden).await
                            })
                            .await;
                            let _ = cx.update(|window, cx| {
                                ent.update(cx, |this, cx| {
                                    if let Err(err) = res {
                                        this.popup_error = Some(err.to_string());
                                    }
                                    this.reload_prs(window, cx);
                                });
                            });
                        })
                        .detach();
                });
            }),
        };

        let (copilot_dot_color, copilot_status_label) = match &self.auth_status {
            CopilotAuthStatus::Checking => (color_amber(), "Copilot: Checking...".to_string()),
            CopilotAuthStatus::Connected(info) => {
                let label = match info
                    .login
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(login) => format!("Copilot: Connected (@{login})"),
                    None => "Copilot: Connected".to_string(),
                };
                (color_green(), label)
            }
            CopilotAuthStatus::Disconnected { .. } => {
                (color_red(), "Copilot: Disconnected".to_string())
            }
        };

        let update_strip = WindowManager::update_state(cx).and_then(|update_state| {
            let status = update_state.read(cx).snapshot.status.clone();
            let backend_for_modal = self.backend.clone();
            let state_for_modal = update_state.clone();
            match status {
                UpdateStatus::Downloading {
                    downloaded_bytes,
                    total_bytes,
                    ..
                } => {
                    let label = match total_bytes {
                        Some(total) if total > 0 => {
                            let pct = ((downloaded_bytes as f64 / total as f64) * 100.0)
                                .round()
                                .clamp(0.0, 100.0) as u64;
                            format!("Downloading update {pct}%...")
                        }
                        _ => "Downloading update...".to_string(),
                    };
                    Some(
                        h_flex()
                            .id("popup-update-downloading-strip")
                            .w_full()
                            .px_3()
                            .py_1p5()
                            .gap_2()
                            .border_t_1()
                            .border_color(theme.border)
                            .bg(theme.secondary)
                            .items_center()
                            .justify_between()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.secondary_hover))
                            .on_click(move |_, window, cx| {
                                open_update_modal(
                                    backend_for_modal.clone(),
                                    state_for_modal.clone(),
                                    window,
                                    cx,
                                );
                            })
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(Spinner::new().xsmall())
                                    .child(label),
                            )
                            .child(div().text_xs().child("Details")),
                    )
                }
                UpdateStatus::ReadyToInstall { info, .. } => Some(
                    h_flex()
                        .id("popup-update-ready-strip")
                        .w_full()
                        .px_3()
                        .py_1p5()
                        .gap_2()
                        .border_t_1()
                        .border_color(theme.border)
                        .bg(color_blue_surface())
                        .items_center()
                        .justify_between()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(color_blue())
                        .cursor_pointer()
                        .on_click(move |_, window, cx| {
                            open_update_modal(
                                backend_for_modal.clone(),
                                state_for_modal.clone(),
                                window,
                                cx,
                            );
                        })
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1p5()
                                .child(Icon::new(LucideIcon::Download).xsmall().text_color(color_blue()))
                                .child(format!("Update v{} ready to install", info.version)),
                        )
                        .child(div().text_xs().child("Install")),
                ),
                UpdateStatus::Available { info, .. } => Some(
                    h_flex()
                        .id("popup-update-available-strip")
                        .w_full()
                        .px_3()
                        .py_1p5()
                        .gap_2()
                        .border_t_1()
                        .border_color(theme.border)
                        .bg(color_blue_surface())
                        .items_center()
                        .justify_between()
                        .text_xs()
                        .text_color(color_blue())
                        .cursor_pointer()
                        .on_click(move |_, window, cx| {
                            open_update_modal(
                                backend_for_modal.clone(),
                                state_for_modal.clone(),
                                window,
                                cx,
                            );
                        })
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1p5()
                                .child(Icon::new(LucideIcon::Download).xsmall().text_color(color_blue()))
                                .child(format!("Update v{} available", info.version)),
                        )
                        .child(div().text_xs().child("View")),
                ),
                _ => None,
            }
        });

        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            // Top bar
            .child(
                h_flex()
                    .w_full()
                    .px_3()
                    .py_2p5()
                    .border_b_1()
                    .border_color(theme.border)
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Icon::new(LucideIcon::GitPullRequest)
                                    .small()
                                    .text_color(theme.primary),
                            )
                            .child(div().text_sm().font_semibold().child("Stitch Review")),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(titlebar_button_slot(
                                Button::new("popup-refresh")
                                    .ghost()
                                    .xsmall()
                                    .loading(self.refreshing)
                                    .icon(Icon::new(LucideIcon::RefreshCw).xsmall())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.refreshing = true;
                                        this.popup_error = None;
                                        cx.notify();
                                        let backend = this.backend.clone();
                                        let ent = cx.entity().clone();
                                        window
                                            .spawn(cx, async move |cx| {
                                                let res = spawn_tokio(async move {
                                                    backend.refresh_prs().await
                                                })
                                                .await;
                                                let _ = cx.update(|window, cx| {
                                                    ent.update(cx, |this, cx| {
                                                        this.refreshing = false;
                                                        if let Err(err) = res {
                                                            this.popup_error =
                                                                Some(err.to_string());
                                                        }
                                                        this.refresh_phases(window, cx);
                                                        this.reload_prs(window, cx);
                                                    });
                                                });
                                            })
                                            .detach();
                                    })),
                            ))
                            .child(titlebar_button_slot(
                                Button::new("popup-settings")
                                    .ghost()
                                    .xsmall()
                                    .icon(Icon::new(LucideIcon::Settings).xsmall())
                                    .on_click(|_, _, cx| {
                                        WindowManager::open_settings_window(cx);
                                    }),
                            ))
                            .child(titlebar_button_slot(
                                Button::new("popup-close")
                                    .ghost()
                                    .xsmall()
                                    .icon(Icon::new(LucideIcon::X).xsmall())
                                    .on_click(|_, window, cx| {
                                        WindowManager::close_popup_window(window, cx);
                                    }),
                            )),
                    ),
            )
            // Search / PR URL bar
            .child(
                v_flex()
                    .w_full()
                    .px_3()
                    .pt_2p5()
                    .pb_2()
                    .gap_2()
                    .child(
                        h_flex()
                            .w_full()
                            .gap_1()
                            .items_center()
                            .child(div().flex_1().child(Input::new(&self.search_input)))
                            .when(!self.search_query.is_empty(), |el| {
                                el.child(
                                    Button::new("popup-clear-search")
                                        .ghost()
                                        .xsmall()
                                        .icon(Icon::new(LucideIcon::X).xsmall())
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.search_query.clear();
                                            this.search_input.update(cx, |inp, cx| {
                                                inp.set_value("", window, cx);
                                            });
                                            cx.notify();
                                        })),
                                )
                            }),
                    )
                    .when_some(parsed_url, |el, (host, parsed)| {
                        let url_text = self.search_query.clone();
                        el.child(
                            h_flex()
                                .w_full()
                                .p_2()
                                .gap_2()
                                .items_center()
                                .justify_between()
                                .rounded(theme.radius)
                                .bg(color_blue_surface())
                                .border_1()
                                .border_color(color_blue())
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(color_blue())
                                        .truncate()
                                        .child(format!(
                                            "{} PR #{} ({})",
                                            host.label(),
                                            parsed.pr_number,
                                            parsed.repo_name
                                        )),
                                )
                                .child(
                                    Button::new("load-pr-url-btn")
                                        .primary()
                                        .xsmall()
                                        .label(format!("Load PR #{}", parsed.pr_number))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.popup_error = None;
                                            cx.notify();
                                            let backend = this.backend.clone();
                                            let u = url_text.clone();
                                            let ent = cx.entity().clone();
                                            window
                                                .spawn(cx, async move |cx| {
                                                    let res = spawn_tokio(async move {
                                                        backend.resolve_pr_url(&u).await
                                                    })
                                                    .await;
                                                    let _ = cx.update(|window, cx| {
                                                        ent.update(cx, |this, cx| {
                                                            match res {
                                                                Ok(_) => {
                                                                    this.active_tab = PrTab::All;
                                                                    this.initial_tab_resolved = true;
                                                                    this.search_query.clear();
                                                                    this.search_input.update(
                                                                        cx,
                                                                        |inp, cx| {
                                                                            inp.set_value(
                                                                                "", window, cx,
                                                                            );
                                                                        },
                                                                    );
                                                                    this.reload_prs(window, cx);
                                                                }
                                                                Err(err) => {
                                                                    this.popup_error =
                                                                        Some(err.to_string());
                                                                    cx.notify();
                                                                }
                                                            }
                                                        });
                                                    });
                                                })
                                                .detach();
                                        })),
                                ),
                        )
                    }),
            )
            .when_some(self.popup_error.clone(), |el, err_msg| {
                el.child(
                    h_flex()
                        .w_full()
                        .mx_3()
                        .mt_2()
                        .p_2()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .rounded(theme.radius)
                        .bg(color_red_surface())
                        .border_1()
                        .border_color(color_red())
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(color_red())
                                .child(err_msg),
                        )
                        .child(
                            Button::new("popup-dismiss-err")
                                .ghost()
                                .xsmall()
                                .icon(Icon::new(LucideIcon::X).xsmall())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.popup_error = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            // Tabs (Active shown conditionally when non-empty)
            .child({
                let active_count = self.tab_counts.get(&PrTab::Active).copied().unwrap_or(0);
                h_flex()
                    .w_full()
                    .px_3()
                    .pb_2()
                    .gap_1()
                    .flex_wrap()
                    .border_b_1()
                    .border_color(theme.border)
                    .children(visible_popup_tabs(active_count).into_iter().map(|tab| {
                        let count = self.tab_counts.get(&tab).copied().unwrap_or(0);
                        let active = self.active_tab == tab;
                        Button::new(gpui_kit::ElementId::Name(
                            format!("tab-{}", tab.label()).into(),
                        ))
                        .xsmall()
                        .when(active, |b| b.primary())
                        .when(!active, |b| b.ghost())
                        .label(format!("{} ({count})", tab.label()))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.initial_tab_resolved = true;
                            if this.active_tab != tab {
                                this.active_tab = tab;
                                this.show_hidden = false;
                                this.reload_prs(window, cx);
                            }
                        }))
                    }))
            })
            // PR List
            .child({
                let (visible_items, hidden_items) = partition_hidden_items(&filtered_items);
                let hidden_count = hidden_items.len();
                let show_hidden = self.show_hidden;

                div().flex_1().min_h_0().w_full().overflow_y_scrollbar().child(
                    v_flex()
                        .w_full()
                        .p_3()
                        .gap_2()
                        .when(visible_items.is_empty() && hidden_items.is_empty(), |el| {
                            el.child(
                                div()
                                    .w_full()
                                    .py_8()
                                    .text_center()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("No pull requests match this view."),
                            )
                        })
                        .when(visible_items.is_empty() && !hidden_items.is_empty() && !show_hidden, |el| {
                            el.child(
                                div()
                                    .w_full()
                                    .py_6()
                                    .text_center()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("All pull requests in this view are hidden."),
                            )
                        })
                        .children(
                            visible_items
                                .into_iter()
                                .map(|item| render_pr_row(item, &row_callbacks, window, cx)),
                        )
                        .when(hidden_count > 0, |el| {
                            let label = format!(
                                "{hidden_count} hidden {}",
                                if hidden_count == 1 { "review" } else { "reviews" }
                            );
                            let chevron = if show_hidden {
                                LucideIcon::ChevronDown
                            } else {
                                LucideIcon::ChevronRight
                            };
                            let action_label = if show_hidden { "Hide" } else { "Show" };
                            el.child(
                                h_flex()
                                    .id("popup-toggle-hidden")
                                    .w_full()
                                    .px_3()
                                    .py_2()
                                    .gap_2()
                                    .items_center()
                                    .justify_between()
                                    .rounded(theme.radius)
                                    .border_1()
                                    .border_color(theme.border)
                                    .bg(theme.sidebar)
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.secondary_hover))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_hidden = !this.show_hidden;
                                        cx.notify();
                                    }))
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .child(Icon::new(chevron).xsmall())
                                            .child(Icon::new(LucideIcon::EyeOff).xsmall())
                                            .child(label),
                                    )
                                    .child(div().text_xs().child(action_label)),
                            )
                        })
                        .when(show_hidden, |el| {
                            el.children(
                                hidden_items
                                    .into_iter()
                                    .map(|item| render_pr_row(item, &row_callbacks, window, cx)),
                            )
                        }),
                )
            })
            // Update status strip (if an update is available, downloading, or ready)
            .when_some(update_strip, |el, strip| el.child(strip))
            // Bottom status bar
            .child(
                h_flex()
                    .w_full()
                    .px_3()
                    .py_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!(
                        "Workers: {}/{} active{}",
                        self.worker_status.active_sessions,
                        self.worker_status.max_sessions,
                        if self.worker_status.queued_jobs > 0 {
                            format!(" ({} queued)", self.worker_status.queued_jobs)
                        } else {
                            String::new()
                        }
                    ))
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(
                                div()
                                    .size(px(7.))
                                    .rounded(px(999.))
                                    .bg(copilot_dot_color),
                            )
                            .child(copilot_status_label),
                    ),
            )
            .into_any_element()
    }
}

pub(crate) fn resolve_popup_tab(
    current_tab: PrTab,
    active_count: usize,
    initial_tab_resolved: bool,
) -> PrTab {
    if !initial_tab_resolved {
        if active_count > 0 {
            return PrTab::Active;
        }
        return current_tab;
    }
    if current_tab == PrTab::Active && active_count == 0 {
        PrTab::Assigned
    } else {
        current_tab
    }
}

pub(crate) fn visible_popup_tabs(active_count: usize) -> Vec<PrTab> {
    PrTab::ALL
        .into_iter()
        .filter(|tab| *tab != PrTab::Active || active_count > 0)
        .collect()
}

pub(crate) fn partition_hidden_items<'a>(
    items: &[&'a PrListItem],
) -> (Vec<&'a PrListItem>, Vec<&'a PrListItem>) {
    let mut visible = Vec::new();
    let mut hidden = Vec::new();
    for &item in items {
        if item.is_hidden {
            hidden.push(item);
        } else {
            visible.push(item);
        }
    }
    (visible, hidden)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_popup_tab_selects_active_on_open_and_falls_back_when_empty() {
        // Initial open with active items -> selects Active
        assert_eq!(resolve_popup_tab(PrTab::Assigned, 2, false), PrTab::Active);
        // Initial open with no active items -> stays on Assigned
        assert_eq!(
            resolve_popup_tab(PrTab::Assigned, 0, false),
            PrTab::Assigned
        );
        // User already chose another tab -> keeps it even when active_count > 0
        assert_eq!(resolve_popup_tab(PrTab::Created, 3, true), PrTab::Created);
        // Active tab becomes empty -> falls back to Assigned
        assert_eq!(resolve_popup_tab(PrTab::Active, 0, true), PrTab::Assigned);
        // Active tab remains non-empty -> stays on Active
        assert_eq!(resolve_popup_tab(PrTab::Active, 1, true), PrTab::Active);
    }

    #[test]
    fn visible_popup_tabs_hides_active_when_empty() {
        assert_eq!(
            visible_popup_tabs(0),
            vec![PrTab::Assigned, PrTab::Created, PrTab::All, PrTab::Reviewed]
        );
        assert_eq!(
            visible_popup_tabs(2),
            vec![
                PrTab::Active,
                PrTab::Assigned,
                PrTab::Created,
                PrTab::All,
                PrTab::Reviewed,
            ]
        );
    }

    #[test]
    fn partition_hidden_items_splits_visible_and_hidden_preserving_order() {
        use crate::domain::{PrHostType, PrMetadata};

        let make_item = |id: &str, is_hidden: bool| PrListItem {
            key: PrKey::new(PrHostType::Azure, "repo", id),
            metadata: PrMetadata {
                id: id.into(),
                repository_name: "repo".into(),
                ..Default::default()
            },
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
            is_hidden,
        };

        let a = make_item("1", false);
        let b = make_item("2", true);
        let c = make_item("3", false);
        let d = make_item("4", true);
        let refs = vec![&a, &b, &c, &d];

        let (visible, hidden) = partition_hidden_items(&refs);
        let visible_ids: Vec<&str> = visible.iter().map(|i| i.metadata.id.as_str()).collect();
        let hidden_ids: Vec<&str> = hidden.iter().map(|i| i.metadata.id.as_str()).collect();
        assert_eq!(visible_ids, vec!["1", "3"]);
        assert_eq!(hidden_ids, vec!["2", "4"]);
    }
}
