use std::rc::Rc;

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{AnyElement, App, IntoElement, ParentElement as _, Styled as _, Window, div, px, relative};

use crate::domain::{PhaseRunStatus, PrReviewState, ReviewProgressSnapshot};
use crate::ui::theme::{color_amber, color_amber_surface, color_blue, color_blue_surface, color_green};

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
pub fn render_progress_drawer(
    live_state: PrReviewState,
    snapshot: Option<&ReviewProgressSnapshot>,
    live_snippet: Option<&str>,
    expanded: bool,
    on_toggle_expand: Rc<dyn Fn(&mut Window, &mut App)>,
    on_cancel: Rc<dyn Fn(&mut Window, &mut App)>,
    _window: &mut Window,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme().clone();
    let is_pending = live_state == PrReviewState::Pending;
    let accent = if is_pending {
        color_amber()
    } else {
        color_blue()
    };
    let surface = if is_pending {
        color_amber_surface()
    } else {
        color_blue_surface()
    };
    let percent = snapshot.map(ReviewProgressSnapshot::percent).unwrap_or(0);
    let label = live_snippet
        .map(ToString::to_string)
        .unwrap_or_else(|| {
            if is_pending {
                "AI review queued...".to_string()
            } else {
                "AI review running in background...".to_string()
            }
        });

    let mut container = v_flex()
        .w_full()
        .bg(surface)
        .border_b_1()
        .border_color(accent)
        .child(
            h_flex()
                .w_full()
                .px_4()
                .py_1p5()
                .gap_3()
                .items_center()
                .justify_between()
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .flex_1()
                        .min_w_0()
                        .child(Spinner::new().xsmall().color(accent))
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(accent)
                                .child(format!("{percent}%")),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.foreground)
                                .truncate()
                                .child(label),
                        ),
                )
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .flex_shrink_0()
                        .child(
                            Button::new("mc-prog-details")
                                .ghost()
                                .xsmall()
                                .icon(
                                    Icon::new(if expanded {
                                        LucideIcon::ChevronDown
                                    } else {
                                        LucideIcon::ChevronRight
                                    })
                                    .xsmall(),
                                )
                                .label(if expanded { "Hide Phases" } else { "Details" })
                                .on_click(move |_, window, cx| {
                                    on_toggle_expand(window, cx);
                                }),
                        )
                        .child(
                            Button::new("mc-prog-cancel")
                                .danger()
                                .xsmall()
                                .label("Cancel")
                                .on_click(move |_, window, cx| {
                                    on_cancel(window, cx);
                                }),
                        ),
                ),
        );

    if expanded {
        let mut details = v_flex()
            .w_full()
            .px_4()
            .pb_3()
            .pt_1()
            .gap_2()
            .child(
                div()
                    .w_full()
                    .h(px(4.))
                    .rounded(px(999.))
                    .bg(theme.secondary)
                    .child(
                        div()
                            .h_full()
                            .w(relative((percent as f32 / 100.0).clamp(0.0, 1.0)))
                            .rounded(px(999.))
                            .bg(accent),
                    ),
            );

        if let Some(snap) = snapshot {
            for phase in &snap.phases {
                details = details.child(render_phase_row(
                    &phase.title,
                    phase.status,
                    phase.status_text.as_deref(),
                    &theme,
                ));
            }
            if let Some(critic_status) = snap.critic_status {
                details = details.child(render_phase_row(
                    "AI Critic",
                    critic_status,
                    snap.critic_status_text.as_deref(),
                    &theme,
                ));
            }
        } else {
            details = details.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Waiting for pipeline snapshot... (Closing this window will not cancel the review.)"),
            );
        }

        container = container.child(details);
    }

    container.into_any_element()
}

fn render_phase_row(
    title: &str,
    status: PhaseRunStatus,
    status_text: Option<&str>,
    theme: &gpui_kit::component::Theme,
) -> AnyElement {
    let icon = match status {
        PhaseRunStatus::Completed => Icon::new(LucideIcon::CircleCheck)
            .xsmall()
            .text_color(color_green())
            .into_any_element(),
        PhaseRunStatus::Running => Spinner::new().xsmall().color(color_blue()).into_any_element(),
        PhaseRunStatus::Pending => Icon::new(LucideIcon::Clock)
            .xsmall()
            .text_color(theme.muted_foreground)
            .into_any_element(),
        PhaseRunStatus::Skipped => Icon::new(LucideIcon::EyeOff)
            .xsmall()
            .text_color(theme.muted_foreground)
            .into_any_element(),
    };

    h_flex()
        .w_full()
        .px_2p5()
        .py_1()
        .gap_2()
        .items_center()
        .justify_between()
        .rounded(theme.radius)
        .bg(theme.background)
        .border_1()
        .border_color(theme.border)
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .min_w_0()
                .child(icon)
                .child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(theme.foreground)
                        .truncate()
                        .child(title.to_string()),
                ),
        )
        .when_some(status_text, |el, txt| {
            el.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .truncate()
                    .child(txt.to_string()),
            )
        })
        .into_any_element()
}
