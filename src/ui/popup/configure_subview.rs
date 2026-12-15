use std::collections::HashSet;
use std::rc::Rc;

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::select::{SearchableVec, Select, SelectState};
use gpui_kit::component::slider::{Slider, SliderState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Entity, IntoElement, ParentElement as _, SharedString, Styled as _, Window,
    div, px,
};

use crate::domain::{CopilotModelInfo, PrMetadata, ReviewPhase};
use crate::ui::components::model_dropdown::ModelOption;
use crate::ui::components::phase_checklist::{PhaseChecklistCallbacks, render_phase_checklist};
use crate::ui::theme::{color_amber, color_amber_surface, color_red};

#[derive(Debug, Clone)]
pub struct PersonaOption {
    pub name: String,
}

impl gpui_kit::component::select::SelectItem for PersonaOption {
    type Value = String;

    fn title(&self) -> SharedString {
        self.name.clone().into()
    }

    fn value(&self) -> &Self::Value {
        &self.name
    }
}

pub struct ConfigureDraftState {
    pub pr: PrMetadata,
    pub is_rereview: bool,
    pub repo_input: Entity<InputState>,
    pub enabled_phase_ids: HashSet<String>,
    pub model_select: Entity<SelectState<SearchableVec<ModelOption>>>,
    pub persona_select: Entity<SelectState<SearchableVec<PersonaOption>>>,
    pub per_pr_slider: Entity<SliderState>,
    pub per_pr_parallelism: usize,
    pub max_global_parallelism: usize,
    pub critic_enabled: bool,
    pub instructions_input: Entity<TextareaState>,
}

#[allow(clippy::type_complexity)]
pub struct ConfigureCallbacks {
    pub on_back: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_browse_repo: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_open_worktree_settings: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_toggle_group: Rc<dyn Fn(Vec<String>, bool, &mut Window, &mut App)>,
    pub on_toggle_phase: Rc<dyn Fn(String, bool, &mut Window, &mut App)>,
    pub on_toggle_critic: Rc<dyn Fn(bool, &mut Window, &mut App)>,
    pub on_start_review: Rc<dyn Fn(&mut Window, &mut App)>,
}

#[allow(clippy::too_many_arguments)]
pub fn render_configure_subview(
    draft: &ConfigureDraftState,
    phases: &[ReviewPhase],
    models: &[CopilotModelInfo],
    models_loading: bool,
    worktree_base_dir_configured: bool,
    callbacks: &ConfigureCallbacks,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let theme = cx.theme().clone();
    let repo_str = draft.repo_input.read(cx).value().to_string();
    let repo_valid = !repo_str.trim().is_empty();
    let has_enabled_phases = !draft.enabled_phase_ids.is_empty();
    let has_template_error = phases
        .iter()
        .any(|p| draft.enabled_phase_ids.contains(&p.id) && p.template_error.is_some());
    let can_start =
        worktree_base_dir_configured && repo_valid && has_enabled_phases && !has_template_error;

    let on_back = callbacks.on_back.clone();
    let on_cancel = callbacks.on_back.clone();
    let on_browse = callbacks.on_browse_repo.clone();
    let on_open_wt_settings = callbacks.on_open_worktree_settings.clone();
    let on_start = callbacks.on_start_review.clone();

    let checklist_callbacks = PhaseChecklistCallbacks {
        on_toggle_group: callbacks.on_toggle_group.clone(),
        on_toggle_phase: callbacks.on_toggle_phase.clone(),
        on_toggle_critic: callbacks.on_toggle_critic.clone(),
    };

    v_flex()
        .size_full()
        // Header
        .child(
            h_flex()
                .w_full()
                .px_3()
                .py_2p5()
                .border_b_1()
                .border_color(theme.border)
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    Button::new("cfg-back-btn")
                        .ghost()
                        .small()
                        .icon(Icon::new(LucideIcon::ArrowLeft).small())
                        .label("Back")
                        .on_click(move |_, window, cx| {
                            on_back(window, cx);
                        }),
                )
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .truncate()
                        .child(if draft.is_rereview {
                            format!("Configure Re-review · PR #{}", draft.pr.id)
                        } else {
                            format!("Configure Review · PR #{}", draft.pr.id)
                        }),
                ),
        )
        // Scrollable form body
        .child(
            div().flex_1().min_h_0().w_full().overflow_y_scrollbar().child(
                v_flex()
                    .w_full()
                    .p_3()
                    .gap_3()
                    // PR summary
                    .child(
                        h_flex()
                            .w_full()
                            .p_2p5()
                            .gap_2()
                            .items_start()
                            .justify_between()
                            .rounded(theme.radius)
                            .bg(theme.sidebar)
                            .border_1()
                            .border_color(theme.border)
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(theme.foreground)
                                            .child(draft.pr.title.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(format!(
                                                "{} · {} -> {}",
                                                draft.pr.repository_name,
                                                draft.pr.source_branch,
                                                draft.pr.target_branch
                                            )),
                                    ),
                            )
                            .when_some(draft.pr.web_url().map(ToString::to_string), |el, url| {
                                el.child(
                                    Button::new("cfg-open-browser")
                                        .ghost()
                                        .xsmall()
                                        .icon(Icon::new(LucideIcon::ExternalLink).xsmall())
                                        .tooltip("Open in Browser")
                                        .on_click(move |_, _, cx| {
                                            cx.open_url(&url);
                                        }),
                                )
                            }),
                    )
                    .when(!worktree_base_dir_configured, |el| {
                        el.child(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .p_2p5()
                                .gap_2()
                                .justify_between()
                                .items_center()
                                .rounded(theme.radius)
                                .bg(color_amber_surface())
                                .border_1()
                                .border_color(color_amber())
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(color_amber())
                                        .child("Git Worktree Base Directory is required before starting a review."),
                                )
                                .child(
                                    Button::new("cfg-open-wt-settings")
                                        .ghost()
                                        .xsmall()
                                        .label("Open Settings")
                                        .on_click(move |_, window, cx| {
                                            on_open_wt_settings(window, cx);
                                        }),
                                ),
                        )
                    })
                    // Repository Path
                    .child(
                        v_flex()
                            .w_full()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .child("Local Repository Path"),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .gap_1p5()
                                    .child(div().flex_1().child(Input::new(&draft.repo_input)))
                                    .child(
                                        Button::new("cfg-browse-repo")
                                            .ghost()
                                            .small()
                                            .icon(Icon::new(LucideIcon::FolderOpen).xsmall())
                                            .label("Browse...")
                                            .on_click(move |_, window, cx| {
                                                on_browse(window, cx);
                                            }),
                                    ),
                            )
                            .when(!repo_valid, |el| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(color_red())
                                        .child("Select a local repository folder to start the review."),
                                )
                            }),
                    )
                    // Phases Checklist
                    .child(
                        v_flex()
                            .w_full()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .child("Review Phases"),
                            )
                            .child(render_phase_checklist(
                                phases,
                                &draft.enabled_phase_ids,
                                models,
                                models_loading,
                                draft.critic_enabled,
                                &checklist_callbacks,
                                window,
                                cx,
                            )),
                    )
                    // Model & Persona
                    .child(
                        v_flex()
                            .w_full()
                            .gap_1()
                            .child(div().text_xs().font_semibold().child("Copilot Model"))
                            .child(Select::new(&draft.model_select)),
                    )
                    .child(
                        v_flex()
                            .w_full()
                            .gap_1()
                            .child(div().text_xs().font_semibold().child("Reviewer Persona"))
                            .child(Select::new(&draft.persona_select)),
                    )
                    // Per-PR Parallelism (P)
                    .child(
                        v_flex()
                            .w_full()
                            .gap_1p5()
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .child("Per-PR Parallelism (P)"),
                                    )
                                    .child(
                                        div()
                                            .px_2()
                                            .py_0p5()
                                            .rounded(px(999.))
                                            .bg(theme.secondary)
                                            .text_xs()
                                            .child(format!(
                                                "{} / {} max",
                                                draft.per_pr_parallelism,
                                                draft.max_global_parallelism
                                            )),
                                    ),
                            )
                            .child(
                                Slider::new(&draft.per_pr_slider)
                                    .horizontal()
                                    .disabled(draft.max_global_parallelism <= 1),
                            ),
                    )
                    // Custom Instructions
                    .child(
                        v_flex()
                            .w_full()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .child("Custom Instructions (Optional)"),
                            )
                            .child(Textarea::new(&draft.instructions_input).h(px(76.))),
                    ),
            ),
        )
        // Footer
        .child(
            h_flex()
                .w_full()
                .px_3()
                .py_2p5()
                .border_t_1()
                .border_color(theme.border)
                .justify_end()
                .gap_2()
                .child(
                    Button::new("cfg-cancel-btn")
                        .ghost()
                        .small()
                        .label("Cancel")
                        .on_click(move |_, window, cx| {
                            on_cancel(window, cx);
                        }),
                )
                .child(
                    Button::new("cfg-start-btn")
                        .primary()
                        .small()
                        .disabled(!can_start)
                        .label(if draft.is_rereview {
                            "Start Re-review"
                        } else {
                            "Start Review"
                        })
                        .on_click(move |_, window, cx| {
                            on_start(window, cx);
                        }),
                ),
        )
        .into_any_element()
}
