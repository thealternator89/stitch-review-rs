use std::collections::HashSet;
use std::rc::Rc;

use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ElementId, IntoElement, ParentElement as _, Styled as _, Window, div, px,
};

use crate::domain::{
    CopilotModelInfo, ReviewPhase, group_phases_for_render, is_phase_model_missing,
};
use crate::ui::theme::{color_red, color_red_surface};

#[allow(clippy::type_complexity)]
pub struct PhaseChecklistCallbacks {
    pub on_toggle_group: Rc<dyn Fn(Vec<String>, bool, &mut Window, &mut App)>,
    pub on_toggle_phase: Rc<dyn Fn(String, bool, &mut Window, &mut App)>,
    pub on_toggle_critic: Rc<dyn Fn(bool, &mut Window, &mut App)>,
}

#[allow(clippy::too_many_arguments)]
pub fn render_phase_checklist(
    phases: &[ReviewPhase],
    enabled_ids: &HashSet<String>,
    models: &[CopilotModelInfo],
    models_loading: bool,
    critic_enabled: bool,
    callbacks: &PhaseChecklistCallbacks,
    _window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let theme = cx.theme();
    let groups = group_phases_for_render(phases, enabled_ids, models, models_loading);

    let mut container = v_flex()
        .w_full()
        .gap_2()
        .p_3()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .bg(theme.sidebar);

    if groups.is_empty() {
        container = container.child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("No phase markdown files found in ~/.stitch/pr-reviewer/phases/."),
        );
    }

    for (g_idx, group) in groups.into_iter().enumerate() {
        let selectable_phase_ids: Vec<String> = group
            .phase_indices
            .iter()
            .filter_map(|&idx| {
                let p = &phases[idx];
                (!is_phase_model_missing(p, models, models_loading)).then(|| p.id.clone())
            })
            .collect();

        let on_toggle_group = callbacks.on_toggle_group.clone();
        let next_group_checked = !group.all_checked;

        let mut group_col = v_flex().w_full().gap_1p5().child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    Checkbox::new(ElementId::Name(format!("phase-group-{g_idx}").into()))
                        .small()
                        .checked(group.all_checked)
                        .disabled(group.selectable_count == 0)
                        .label(group.name.clone())
                        .on_click(move |_, window, cx| {
                            on_toggle_group(
                                selectable_phase_ids.clone(),
                                next_group_checked,
                                window,
                                cx,
                            );
                        }),
                )
                .when(group.some_checked, |el| {
                    el.child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded(px(4.))
                            .bg(theme.secondary)
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("partial"),
                    )
                }),
        );

        let mut children_col = v_flex()
            .w_full()
            .pl_5()
            .gap_1p5()
            .border_l_1()
            .border_color(theme.border);

        for idx in group.phase_indices {
            let phase = &phases[idx];
            let missing_model = is_phase_model_missing(phase, models, models_loading);
            let checked = !missing_model && enabled_ids.contains(&phase.id);
            let phase_id = phase.id.clone();
            let on_toggle_phase = callbacks.on_toggle_phase.clone();

            let mut row = v_flex().w_full().gap_1().child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        Checkbox::new(ElementId::Name(format!("phase-item-{}", phase.id).into()))
                            .small()
                            .checked(checked)
                            .disabled(missing_model)
                            .label(phase.title.clone())
                            .on_click(move |next, window, cx| {
                                on_toggle_phase(phase_id.clone(), *next, window, cx);
                            }),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .when_some(phase.mode.badge_label(), |el, mode_label| {
                                el.child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(4.))
                                        .bg(theme.secondary)
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(mode_label),
                                )
                            })
                            .when_some(
                                phase
                                    .model
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty()),
                                |el, model_id| {
                                    if missing_model {
                                        el.child(
                                            div()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded(px(4.))
                                                .bg(color_red_surface())
                                                .text_xs()
                                                .text_color(color_red())
                                                .child(format!("Model not available: {model_id}")),
                                        )
                                    } else {
                                        el.child(
                                            div()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded(px(4.))
                                                .bg(theme.secondary)
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(model_id.to_string()),
                                        )
                                    }
                                },
                            ),
                    ),
            );

            if let Some(ref tpl_err) = phase.template_error {
                row = row.child(
                    div()
                        .pl_5()
                        .text_xs()
                        .text_color(color_red())
                        .child(tpl_err.clone()),
                );
            }

            children_col = children_col.child(row);
        }

        group_col = group_col.child(children_col);
        container = container.child(group_col);
    }

    let on_toggle_critic = callbacks.on_toggle_critic.clone();
    container = container
        .child(div().w_full().h(px(1.)).bg(theme.border).my_1())
        .child(
            v_flex()
                .gap_0p5()
                .child(
                    Checkbox::new("configure-critic-checkbox")
                        .small()
                        .checked(critic_enabled)
                        .label("Run AI Critic pass")
                        .on_click(move |next, window, cx| {
                            on_toggle_critic(*next, window, cx);
                        }),
                )
                .child(
                    div()
                        .pl_5()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Deduplicates, verifies against existing PR threads, and filters false positives."),
                ),
        );

    container.into_any_element()
}
