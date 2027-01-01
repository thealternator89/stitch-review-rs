use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::select::{SearchableVec, Select, SelectState};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState, SliderValue};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _,
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, Styled as _,
    Subscription, Window, div, px,
};

use crate::backend::ReviewBackend;
use crate::domain::{
    AppSettings, CopilotModelInfo, PrMetadata, PrWorkspaceState, ReviewJobConfig, ReviewPhase,
    default_parallelism, is_phase_model_missing, lookup_remembered_author_persona, pr_author_key,
    resolve_effective_parallelism, system_cpu_count,
};
use crate::infrastructure::runtime::spawn_tokio;
use crate::ui::components::model_dropdown::{ModelOption, build_model_select_state};
use crate::ui::components::phase_checklist::{PhaseChecklistCallbacks, render_phase_checklist};
use crate::ui::popup::configure_subview::PersonaOption;
use crate::ui::review_window::overview::resolve_phase_label;
use crate::ui::settings_window::SettingsTab;
use crate::ui::theme::{
    color_amber, color_amber_surface, color_purple, color_purple_surface, color_red,
};
use crate::ui::window_manager::WindowManager;

pub struct ConfigureAiModalView {
    pr: PrMetadata,
    is_rereview: bool,
    backend: Arc<dyn ReviewBackend>,
    phases: Vec<ReviewPhase>,
    models: Vec<CopilotModelInfo>,
    workspace: PrWorkspaceState,
    worktree_base_dir_configured: bool,
    repo_input: Entity<InputState>,
    enabled_phase_ids: HashSet<String>,
    model_select: Entity<SelectState<SearchableVec<ModelOption>>>,
    persona_select: Entity<SelectState<SearchableVec<PersonaOption>>>,
    per_pr_slider: Entity<SliderState>,
    per_pr_parallelism: usize,
    max_global_parallelism: usize,
    critic_enabled: bool,
    instructions_input: Entity<TextareaState>,
    _subscriptions: Vec<Subscription>,
}

impl ConfigureAiModalView {
    #[allow(clippy::too_many_arguments)]
    fn new(
        pr: PrMetadata,
        is_rereview: bool,
        backend: Arc<dyn ReviewBackend>,
        initial_repo_path: Option<PathBuf>,
        settings: AppSettings,
        phases: Vec<ReviewPhase>,
        models: Vec<CopilotModelInfo>,
        workspace: PrWorkspaceState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let cpu = system_cpu_count();
        let max_g = settings
            .global_parallelism
            .unwrap_or_else(|| default_parallelism(cpu))
            .max(1);
        let p = resolve_effective_parallelism(
            settings.per_pr_parallelism,
            settings.max_parallelism,
            cpu,
        )
        .clamp(1, max_g);

        let repo_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx);
            if let Some(path) = initial_repo_path {
                s.set_value(path.display().to_string(), window, cx);
            }
            s.set_placeholder("Select local git repository path...", window, cx);
            s
        });

        let enabled_phase_ids: HashSet<String> = phases
            .iter()
            .filter(|ph| {
                ph.mode.runs_in_manual()
                    && ph.template_error.is_none()
                    && !is_phase_model_missing(ph, &models, false)
            })
            .map(|ph| ph.id.clone())
            .collect();

        let model_select = build_model_select_state(&models, &settings.copilot_model, window, cx);

        let mut persona_opts = vec![PersonaOption {
            name: "None".to_string(),
        }];
        for p_item in &settings.pr_reviewer.personas {
            if !p_item.name.trim().is_empty() {
                persona_opts.push(PersonaOption {
                    name: p_item.name.clone(),
                });
            }
        }
        let remembered = lookup_remembered_author_persona(&settings, &pr_author_key(&pr));
        let selected_persona = persona_opts
            .iter()
            .position(|o| o.name.eq_ignore_ascii_case(&remembered))
            .unwrap_or(0);
        let persona_select = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(persona_opts),
                Some(gpui_kit::component::IndexPath::default().row(selected_persona)),
                window,
                cx,
            )
        });

        let per_pr_slider = cx.new(|_| {
            SliderState::new()
                .min(1.0)
                .max(max_g as f32)
                .step(1.0)
                .default_value(p as f32)
        });
        let slider_sub = cx.subscribe(&per_pr_slider, |this, _, ev: &SliderEvent, cx| {
            if let SliderEvent::Change(val) = ev {
                let raw = match val {
                    SliderValue::Single(v) => *v,
                    SliderValue::Range(_, v) => *v,
                };
                this.per_pr_parallelism = (raw.round() as usize).clamp(1, this.max_global_parallelism);
                cx.notify();
            }
        });

        let instructions_input = cx.new(|cx| {
            let mut s = TextareaState::new(window, cx);
            s.set_placeholder("Optional extra instructions for this review...", window, cx);
            s
        });

        Self {
            pr,
            is_rereview,
            backend,
            phases,
            models,
            workspace,
            worktree_base_dir_configured: settings.git_worktree_base_dir.is_some(),
            repo_input,
            enabled_phase_ids,
            model_select,
            persona_select,
            per_pr_slider,
            per_pr_parallelism: p,
            max_global_parallelism: max_g,
            critic_enabled: settings.pr_reviewer.critic_enabled,
            instructions_input,
            _subscriptions: vec![slider_sub],
        }
    }

    fn browse_repo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let guard = WindowManager::acquire_modal_guard(cx);
        let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Select Local Repository Folder".into()),
        });
        let repo_input = self.repo_input.clone();
        window
            .spawn(cx, async move |cx| {
                if let Ok(Ok(Some(paths))) = rx.await
                    && let Some(first) = paths.into_iter().next()
                {
                    let _ = cx.update(|window, cx| {
                        repo_input.update(cx, |s, cx| {
                            s.set_value(first.display().to_string(), window, cx);
                        });
                    });
                }
                drop(guard);
            })
            .detach();
    }

    fn start_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let repo_str = self.repo_input.read(cx).value().trim().to_string();
        if repo_str.is_empty() || self.enabled_phase_ids.is_empty() {
            return;
        }
        let model_override = self
            .model_select
            .read(cx)
            .selected_value()
            .cloned()
            .unwrap_or_else(|| "auto".to_string());
        let persona_name = self
            .persona_select
            .read(cx)
            .selected_value()
            .cloned()
            .unwrap_or_else(|| "None".to_string());
        let custom_instructions = self.instructions_input.read(cx).value().to_string();

        let config = ReviewJobConfig {
            repo_path: PathBuf::from(&repo_str),
            enabled_phase_ids: self.enabled_phase_ids.iter().cloned().collect(),
            model_override,
            persona_name: persona_name.clone(),
            per_pr_parallelism: self.per_pr_parallelism,
            critic_enabled: self.critic_enabled,
            custom_instructions,
            is_auto: false,
        };
        let backend = self.backend.clone();
        let pr = self.pr.clone();
        let author = pr_author_key(&pr);
        let repo_name = pr.repository_name.clone();
        let repo_path = PathBuf::from(repo_str);
        drop(spawn_tokio(async move {
            let _ = backend.remember_repo_path(&repo_name, repo_path).await;
            let _ = backend.remember_author_persona(&author, &persona_name).await;
            let _ = backend.enqueue_review(pr, config).await;
        }));
        window.close_dialog(cx);
    }
}

impl Render for ConfigureAiModalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let entity = cx.entity().clone();
        let repo_valid = !self.repo_input.read(cx).value().trim().is_empty();
        let has_phases = !self.enabled_phase_ids.is_empty();
        let has_tpl_err = self
            .phases
            .iter()
            .any(|p| self.enabled_phase_ids.contains(&p.id) && p.template_error.is_some());
        let can_start = self.worktree_base_dir_configured && repo_valid && has_phases && !has_tpl_err;

        let e1 = entity.clone();
        let e2 = entity.clone();
        let e3 = entity;
        let checklist_cb = PhaseChecklistCallbacks {
            on_toggle_group: Rc::new(move |ids, checked, _, cx| {
                e1.update(cx, |this, cx| {
                    for id in ids {
                        if checked {
                            this.enabled_phase_ids.insert(id);
                        } else {
                            this.enabled_phase_ids.remove(&id);
                        }
                    }
                    cx.notify();
                });
            }),
            on_toggle_phase: Rc::new(move |id, checked, _, cx| {
                e2.update(cx, |this, cx| {
                    if checked {
                        this.enabled_phase_ids.insert(id);
                    } else {
                        this.enabled_phase_ids.remove(&id);
                    }
                    cx.notify();
                });
            }),
            on_toggle_critic: Rc::new(move |checked, _, cx| {
                e3.update(cx, |this, cx| {
                    this.critic_enabled = checked;
                    cx.notify();
                });
            }),
        };

        let flag_count = self.workspace.flags.len();
        let agent_note_count = self.workspace.total_agent_context_count();
        let has_agent_inputs = flag_count > 0 || agent_note_count > 0;
        let unchecked_target_phases: Vec<String> = {
            let mut seen = HashSet::new();
            let mut names = Vec::new();
            for target_opt in self
                .workspace
                .flags
                .iter()
                .map(|f| f.target_phase_id.as_deref())
                .chain(
                    self.workspace
                        .drafts
                        .iter()
                        .filter(|d| d.is_agent_context())
                        .map(|d| d.target_phase_id.as_deref()),
                )
            {
                if let Some(pid) = target_opt.map(str::trim).filter(|s| !s.is_empty())
                    && !self.enabled_phase_ids.contains(pid)
                    && seen.insert(pid.to_ascii_lowercase())
                {
                    names.push(resolve_phase_label(&self.phases, Some(pid)));
                }
            }
            names
        };

        v_flex()
            .w_full()
            .max_h(px(560.))
            .gap_3()
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(
                        v_flex()
                            .w_full()
                            .gap_3()
                            .pr_2()
                            .when(has_agent_inputs, |el| {
                                let mut parts = Vec::new();
                                if flag_count > 0 {
                                    parts.push(format!(
                                        "{flag_count} flag{}",
                                        if flag_count == 1 { "" } else { "s" }
                                    ));
                                }
                                if agent_note_count > 0 {
                                    parts.push(format!(
                                        "{agent_note_count} agent context note{}",
                                        if agent_note_count == 1 { "" } else { "s" }
                                    ));
                                }
                                let summary = format!(
                                    "{} will be passed to matching phases and cleared when the review completes.",
                                    parts.join(" · ")
                                );
                                el.child(
                                    v_flex()
                                        .w_full()
                                        .p_2p5()
                                        .gap_1p5()
                                        .rounded(theme.radius)
                                        .bg(color_purple_surface())
                                        .border_1()
                                        .border_color(color_purple())
                                        .child(
                                            h_flex()
                                                .gap_1p5()
                                                .items_center()
                                                .text_xs()
                                                .font_semibold()
                                                .text_color(color_purple())
                                                .child(Icon::new(LucideIcon::Sparkles).xsmall())
                                                .child("Agent Review Input"),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.foreground)
                                                .child(summary),
                                        )
                                        .when(!unchecked_target_phases.is_empty(), |box_el| {
                                            box_el.child(
                                                h_flex()
                                                    .gap_1p5()
                                                    .items_center()
                                                    .text_xs()
                                                    .text_color(color_amber())
                                                    .child(
                                                        Icon::new(LucideIcon::TriangleAlert)
                                                            .xsmall(),
                                                    )
                                                    .child(format!(
                                                        "Targeted phase(s) currently unchecked: {}",
                                                        unchecked_target_phases.join(", ")
                                                    )),
                                            )
                                        }),
                                )
                            })
                            .when(!self.worktree_base_dir_configured, |el| {
                                el.child(
                                    h_flex()
                                        .w_full()
                                        .p_2p5()
                                        .gap_2()
                                        .items_center()
                                        .justify_between()
                                        .rounded(theme.radius)
                                        .bg(color_amber_surface())
                                        .border_1()
                                        .border_color(color_amber())
                                        .child(
                                            div()
                                                .flex_1()
                                                .text_xs()
                                                .text_color(color_amber())
                                                .child("Git Worktree Base Directory is required before starting an AI review."),
                                        )
                                        .child(
                                            Button::new("mc-cfg-open-wt-settings")
                                                .ghost()
                                                .xsmall()
                                                .label("Open Settings")
                                                .on_click(|_, _, cx| {
                                                    WindowManager::open_settings_window_to_tab(
                                                        SettingsTab::Concurrency,
                                                        cx,
                                                    );
                                                }),
                                        ),
                                )
                            })
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .child("Local Repository Path"),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .child(div().flex_1().child(Input::new(&self.repo_input)))
                                            .child(
                                                Button::new("mc-cfg-browse")
                                                    .ghost()
                                                    .small()
                                                    .icon(Icon::new(LucideIcon::FolderOpen).xsmall())
                                                    .label("Browse...")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.browse_repo(window, cx);
                                                    })),
                                            ),
                                    )
                                    .when(!repo_valid, |el| {
                                        el.child(
                                            div()
                                                .text_xs()
                                                .text_color(color_red())
                                                .child("Select a local repository folder to start the AI review."),
                                        )
                                    }),
                            )
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(div().text_xs().font_semibold().child("Review Phases"))
                                    .child(render_phase_checklist(
                                        &self.phases,
                                        &self.enabled_phase_ids,
                                        &self.models,
                                        false,
                                        self.critic_enabled,
                                        &checklist_cb,
                                        window,
                                        cx,
                                    )),
                            )
                            .child(
                                h_flex()
                                    .gap_3()
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .gap_1()
                                            .child(div().text_xs().font_semibold().child("Model"))
                                            .child(Select::new(&self.model_select)),
                                    )
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .gap_1()
                                            .child(div().text_xs().font_semibold().child("Persona"))
                                            .child(Select::new(&self.persona_select)),
                                    ),
                            )
                            .child(
                                v_flex()
                                    .gap_1p5()
                                    .child(
                                        h_flex()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_semibold()
                                                    .child("Per-PR Parallelism (P)"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme.muted_foreground)
                                                    .child(format!(
                                                        "{} / {} max",
                                                        self.per_pr_parallelism,
                                                        self.max_global_parallelism
                                                    )),
                                            ),
                                    )
                                    .child(
                                        Slider::new(&self.per_pr_slider)
                                            .horizontal()
                                            .disabled(self.max_global_parallelism <= 1),
                                    ),
                            )
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .child("Custom Instructions (Optional)"),
                                    )
                                    .child(Textarea::new(&self.instructions_input).h(px(64.))),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("mc-cfg-cancel")
                            .ghost()
                            .small()
                            .label("Cancel")
                            .on_click(|_, window, cx| {
                                window.close_dialog(cx);
                            }),
                    )
                    .child(
                        Button::new("mc-cfg-start")
                            .primary()
                            .small()
                            .disabled(!can_start)
                            .label(if self.is_rereview {
                                "Start Re-review"
                            } else {
                                "Start AI Review"
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.start_review(window, cx);
                            })),
                    ),
            )
    }
}

#[allow(clippy::too_many_arguments)]
pub fn open_configure_ai_modal(
    pr: PrMetadata,
    is_rereview: bool,
    backend: Arc<dyn ReviewBackend>,
    initial_repo_path: Option<PathBuf>,
    settings: AppSettings,
    phases: Vec<ReviewPhase>,
    models: Vec<CopilotModelInfo>,
    workspace: PrWorkspaceState,
    window: &mut Window,
    cx: &mut App,
) {
    let title = if is_rereview {
        format!("Configure AI Re-review · PR #{}", pr.id)
    } else {
        format!("Configure AI Review · PR #{}", pr.id)
    };
    let modal = cx.new(|cx| {
        ConfigureAiModalView::new(
            pr,
            is_rereview,
            backend,
            initial_repo_path,
            settings,
            phases,
            models,
            workspace,
            window,
            cx,
        )
    });
    window.open_dialog(cx, move |dialog, _, _| {
        dialog
            .title(title.clone())
            .w(px(580.))
            .child(modal.clone())
    });
}
