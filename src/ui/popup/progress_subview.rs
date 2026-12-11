use std::rc::Rc;

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, IntoElement, ParentElement as _, Styled as _, Window, div, px, relative,
};

use crate::domain::{PhaseRunStatus, PrKey, PrReviewState, ReviewProgressSnapshot};
use crate::ui::theme::{
    color_amber, color_amber_surface, color_blue, color_blue_surface, color_green,
    color_green_surface,
};

#[allow(clippy::type_complexity)]
pub struct ProgressCallbacks {
    pub on_back: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_cancel_review: Rc<dyn Fn(PrKey, &mut Window, &mut App)>,
    pub on_open_results: Rc<dyn Fn(PrKey, &mut Window, &mut App)>,
}

pub fn render_progress_subview(
    pr_key: &PrKey,
    pr_state: PrReviewState,
    snapshot: Option<&ReviewProgressSnapshot>,
    callbacks: &ProgressCallbacks,
    _window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let theme = cx.theme();
    let on_back = callbacks.on_back.clone();
    let on_cancel = callbacks.on_cancel_review.clone();
    let on_open = callbacks.on_open_results.clone();
    let cancel_key = pr_key.clone();
    let open_key = pr_key.clone();

    let percent = snapshot.map(ReviewProgressSnapshot::percent).unwrap_or(0);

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
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            Button::new("prog-back-btn")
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
                                .child(format!("PR #{}", pr_key.pr_id)),
                        ),
                )
                .when(
                    matches!(pr_state, PrReviewState::Pending | PrReviewState::Reviewing),
                    |el| {
                        el.child(
                            Button::new("prog-cancel-btn")
                                .danger()
                                .xsmall()
                                .label("Cancel Review")
                                .on_click(move |_, window, cx| {
                                    on_cancel(cancel_key.clone(), window, cx);
                                }),
                        )
                    },
                ),
        )
        // Body
        .child(
            div().flex_1().min_h_0().w_full().overflow_y_scrollbar().child(
                v_flex()
                    .w_full()
                    .p_3()
                    .gap_3()
                    // Completed banner
                    .when(pr_state == PrReviewState::Reviewed, |el| {
                        el.child(
                            h_flex()
                                .w_full()
                                .p_2p5()
                                .gap_2()
                                .items_center()
                                .justify_between()
                                .rounded(theme.radius)
                                .bg(color_green_surface())
                                .border_1()
                                .border_color(color_green())
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(color_green())
                                        .child(Icon::new(LucideIcon::CircleCheck).small())
                                        .child("Review Complete"),
                                )
                                .child(
                                    Button::new("prog-open-results")
                                        .primary()
                                        .xsmall()
                                        .label("Open Results Window")
                                        .on_click(move |_, window, cx| {
                                            on_open(open_key.clone(), window, cx);
                                        }),
                                ),
                        )
                    })
                    // Overall progress bar
                    .child(
                        v_flex()
                            .w_full()
                            .gap_1p5()
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .child(div().text_xs().font_semibold().child("Review Progress"))
                                    .child(
                                        div()
                                            .px_2()
                                            .py_0p5()
                                            .rounded(px(999.))
                                            .bg(theme.secondary)
                                            .text_xs()
                                            .child(format!("{percent}% Complete")),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .h(px(8.))
                                    .rounded(px(4.))
                                    .bg(theme.secondary)
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .h_full()
                                            .w(relative((percent as f32) / 100.0))
                                            .bg(if pr_state == PrReviewState::Reviewed {
                                                color_green()
                                            } else {
                                                color_blue()
                                            }),
                                    ),
                            ),
                    )
                    // Phase cards
                    .when_some(snapshot, |el, snap| {
                        let mut el = el;
                        for phase in &snap.phases {
                            el = el.child(render_phase_progress_card(
                                &phase.title,
                                Some(&phase.group),
                                phase.status,
                                phase.status_text.as_deref(),
                                phase.reason.as_deref(),
                                Some(phase.comment_count),
                                false,
                                cx,
                            ));
                        }
                        if let Some(critic_status) = snap.critic_status {
                            el = el.child(render_phase_progress_card(
                                "AI Critic Pass",
                                Some("Verification & Deduplication"),
                                critic_status,
                                snap.critic_status_text.as_deref(),
                                None,
                                None,
                                true,
                                cx,
                            ));
                        }
                        el
                    }),
            ),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_phase_progress_card(
    title: &str,
    group: Option<&str>,
    status: PhaseRunStatus,
    status_text: Option<&str>,
    reason: Option<&str>,
    comment_count: Option<usize>,
    is_critic: bool,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let is_running = status == PhaseRunStatus::Running;

    let icon = match status {
        PhaseRunStatus::Pending => Icon::new(LucideIcon::Clock)
            .small()
            .text_color(theme.muted_foreground)
            .into_any_element(),
        PhaseRunStatus::Running => Spinner::new().small().color(color_blue()).into_any_element(),
        PhaseRunStatus::Completed => Icon::new(LucideIcon::CircleCheck)
            .small()
            .text_color(color_green())
            .into_any_element(),
        PhaseRunStatus::Skipped => Icon::new(LucideIcon::SkipForward)
            .small()
            .text_color(color_amber())
            .into_any_element(),
    };

    let badge_text = match status {
        PhaseRunStatus::Pending => {
            if is_critic {
                "Queued".to_string()
            } else {
                "Pending".to_string()
            }
        }
        PhaseRunStatus::Running => "Running".to_string(),
        PhaseRunStatus::Completed => match comment_count {
            Some(0) | None => "Done".to_string(),
            Some(1) => "Done (1 draft comment)".to_string(),
            Some(n) => format!("Done ({n} draft comments)"),
        },
        PhaseRunStatus::Skipped => "Skipped".to_string(),
    };

    let (badge_bg, badge_fg) = match status {
        PhaseRunStatus::Pending => (theme.secondary, theme.muted_foreground),
        PhaseRunStatus::Running => (color_blue_surface(), color_blue()),
        PhaseRunStatus::Completed => (color_green_surface(), color_green()),
        PhaseRunStatus::Skipped => (color_amber_surface(), color_amber()),
    };

    v_flex()
        .w_full()
        .p_3()
        .gap_1p5()
        .rounded(theme.radius)
        .border_1()
        .border_color(if is_running { color_blue() } else { theme.border })
        .bg(if is_running {
            color_blue_surface()
        } else {
            theme.sidebar
        })
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .min_w_0()
                        .flex_1()
                        .child(icon)
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .truncate()
                                .child(title.to_string()),
                        ),
                )
                .child(
                    div()
                        .px_2()
                        .py_0p5()
                        .rounded(px(4.))
                        .bg(badge_bg)
                        .font_family(theme.mono_font_family.clone())
                        .text_xs()
                        .text_color(badge_fg)
                        .child(badge_text),
                ),
        )
        .when_some(group.filter(|g| !g.trim().is_empty()), |el, g| {
            el.child(
                div()
                    .pl_6()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(g.to_string()),
            )
        })
        .when_some(status_text.filter(|s| !s.trim().is_empty()), |el, text| {
            el.child(
                div()
                    .pl_6()
                    .text_xs()
                    .text_color(if is_running {
                        color_blue()
                    } else {
                        theme.muted_foreground
                    })
                    .child(text.to_string()),
            )
        })
        .when_some(reason.filter(|r| !r.trim().is_empty()), |el, r| {
            el.child(
                div()
                    .pl_6()
                    .text_xs()
                    .text_color(color_amber())
                    .child(r.to_string()),
            )
        })
        .into_any_element()
}
