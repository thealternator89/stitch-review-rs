use std::rc::Rc;

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ElementId, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};

use crate::domain::{PrErrorInfo, PrKey, PrListItem, PrMetadata, PrReviewState, can_hide_pr};
use crate::ui::theme::{
    color_amber, color_amber_surface, color_blue, color_blue_surface, color_green,
    color_green_surface, color_red, color_red_surface,
};

#[allow(clippy::type_complexity)]
pub struct PrRowCallbacks {
    pub on_quick_review: Rc<dyn Fn(PrMetadata, &mut Window, &mut App)>,
    pub on_configure: Rc<dyn Fn(PrMetadata, bool, &mut Window, &mut App)>,
    pub on_cancel: Rc<dyn Fn(PrKey, &mut Window, &mut App)>,
    pub on_view_progress: Rc<dyn Fn(PrKey, &mut Window, &mut App)>,
    pub on_open_results: Rc<dyn Fn(PrListItem, &mut Window, &mut App)>,
    pub on_dismiss_error: Rc<dyn Fn(PrKey, &mut Window, &mut App)>,
    pub on_show_dirty_dialog: Rc<dyn Fn(String, &mut Window, &mut App)>,
    pub on_set_hidden: Rc<dyn Fn(PrKey, bool, &mut Window, &mut App)>,
}

pub fn render_pr_row(
    item: &PrListItem,
    callbacks: &PrRowCallbacks,
    _window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let theme = cx.theme();
    let pr = &item.metadata;
    let key = &item.key;
    let row_id = format!("pr-row-{}-{}", pr.repository_name, pr.id);

    let state_pill = match item.state {
        PrReviewState::Ready => div()
            .px_2()
            .py_0p5()
            .rounded(px(999.))
            .bg(theme.secondary)
            .text_xs()
            .text_color(theme.muted_foreground)
            .child("Ready")
            .into_any_element(),
        PrReviewState::Pending => div()
            .px_2()
            .py_0p5()
            .rounded(px(999.))
            .bg(color_amber_surface())
            .text_xs()
            .text_color(color_amber())
            .child(match item.queue_position {
                Some(pos) => format!("Queued #{pos}"),
                None => "Pending".to_string(),
            })
            .into_any_element(),
        PrReviewState::Reviewing => h_flex()
            .gap_1()
            .items_center()
            .px_2()
            .py_0p5()
            .rounded(px(999.))
            .bg(color_blue_surface())
            .text_xs()
            .text_color(color_blue())
            .child(Spinner::new().xsmall().color(color_blue()))
            .child("Reviewing")
            .into_any_element(),
        PrReviewState::Reviewed => {
            let label = match (item.comment_count, item.posted_count) {
                (Some(c), Some(p)) if p > 0 => format!("{c} comments · {p} posted"),
                (Some(c), _) => format!("{c} comment{}", if c == 1 { "" } else { "s" }),
                _ => "Reviewed".to_string(),
            };
            if item.is_stale {
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(
                        div()
                            .px_2()
                            .py_0p5()
                            .rounded(px(999.))
                            .bg(theme.secondary)
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(label),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .px_2()
                            .py_0p5()
                            .rounded(px(999.))
                            .bg(color_amber_surface())
                            .text_xs()
                            .font_semibold()
                            .text_color(color_amber())
                            .child(
                                Icon::new(LucideIcon::TriangleAlert)
                                    .xsmall()
                                    .text_color(color_amber()),
                            )
                            .child("Stale"),
                    )
                    .into_any_element()
            } else if item.is_finished {
                h_flex()
                    .gap_1()
                    .items_center()
                    .px_2()
                    .py_0p5()
                    .rounded(px(999.))
                    .bg(theme.secondary)
                    .text_xs()
                    .font_semibold()
                    .text_color(theme.muted_foreground)
                    .child(
                        Icon::new(LucideIcon::CircleCheck)
                            .xsmall()
                            .text_color(theme.muted_foreground),
                    )
                    .child("Finished")
                    .into_any_element()
            } else {
                div()
                    .px_2()
                    .py_0p5()
                    .rounded(px(999.))
                    .bg(color_green_surface())
                    .text_xs()
                    .text_color(color_green())
                    .child(label)
                    .into_any_element()
            }
        }
    };

    let actions = match item.state {
        PrReviewState::Ready => {
            let on_cfg = callbacks.on_configure.clone();
            let on_rev = callbacks.on_quick_review.clone();
            let pr_cfg = pr.clone();
            let pr_rev = pr.clone();
            h_flex()
                .gap_1p5()
                .items_center()
                .child(
                    Button::new(ElementId::Name(format!("cfg-{}", pr.id).into()))
                        .ghost()
                        .xsmall()
                        .icon(Icon::new(LucideIcon::SlidersHorizontal).xsmall())
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            on_cfg(pr_cfg.clone(), false, window, cx);
                        }),
                )
                .child(
                    Button::new(ElementId::Name(format!("rev-{}", pr.id).into()))
                        .primary()
                        .xsmall()
                        .label("Review")
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            on_rev(pr_rev.clone(), window, cx);
                        }),
                )
                .into_any_element()
        }
        PrReviewState::Pending => {
            let on_cancel = callbacks.on_cancel.clone();
            let k = key.clone();
            h_flex()
                .gap_1p5()
                .child(
                    Button::new(ElementId::Name(format!("cancel-{}", pr.id).into()))
                        .ghost()
                        .xsmall()
                        .label("Cancel")
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            on_cancel(k.clone(), window, cx);
                        }),
                )
                .into_any_element()
        }
        PrReviewState::Reviewing => {
            let on_prog = callbacks.on_view_progress.clone();
            let on_cancel = callbacks.on_cancel.clone();
            let k_prog = key.clone();
            let k_cancel = key.clone();
            h_flex()
                .gap_1p5()
                .items_center()
                .child(
                    Button::new(ElementId::Name(format!("cancel-rev-{}", pr.id).into()))
                        .ghost()
                        .xsmall()
                        .label("Cancel")
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            on_cancel(k_cancel.clone(), window, cx);
                        }),
                )
                .child(
                    Button::new(ElementId::Name(format!("prog-{}", pr.id).into()))
                        .primary()
                        .xsmall()
                        .label("View Progress")
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            on_prog(k_prog.clone(), window, cx);
                        }),
                )
                .into_any_element()
        }
        PrReviewState::Reviewed => {
            let on_cfg = callbacks.on_configure.clone();
            let on_rerev = callbacks.on_quick_review.clone();
            let on_open = callbacks.on_open_results.clone();
            let pr_cfg = pr.clone();
            let pr_rerev = pr.clone();
            let item_open = item.clone();
            if item.is_stale {
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(
                        Button::new(ElementId::Name(format!("cfg-re-{}", pr.id).into()))
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(LucideIcon::SlidersHorizontal).xsmall())
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                on_cfg(pr_cfg.clone(), true, window, cx);
                            }),
                    )
                    .child(
                        Button::new(ElementId::Name(format!("open-{}", pr.id).into()))
                            .ghost()
                            .xsmall()
                            .label("Open Stale")
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                on_open(item_open.clone(), window, cx);
                            }),
                    )
                    .child(
                        Button::new(ElementId::Name(format!("rerev-{}", pr.id).into()))
                            .primary()
                            .xsmall()
                            .label("Re-review")
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                on_rerev(pr_rerev.clone(), window, cx);
                            }),
                    )
                    .into_any_element()
            } else {
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(
                        Button::new(ElementId::Name(format!("cfg-re-{}", pr.id).into()))
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(LucideIcon::SlidersHorizontal).xsmall())
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                on_cfg(pr_cfg.clone(), true, window, cx);
                            }),
                    )
                    .child(
                        Button::new(ElementId::Name(format!("rerev-{}", pr.id).into()))
                            .ghost()
                            .xsmall()
                            .label("Re-review")
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                on_rerev(pr_rerev.clone(), window, cx);
                            }),
                    )
                    .child(
                        Button::new(ElementId::Name(format!("open-{}", pr.id).into()))
                            .primary()
                            .xsmall()
                            .label("Open Results")
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                on_open(item_open.clone(), window, cx);
                            }),
                    )
                    .into_any_element()
            }
        }
    };

    let row_click_item = item.clone();
    let on_open_res = callbacks.on_open_results.clone();

    let stale_notice = (item.state == PrReviewState::Reviewed && item.is_stale).then(|| {
        let rev_short: Option<String> = item
            .reviewed_commit_sha
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(8).collect());
        let latest_short: Option<String> = pr
            .head_commit_sha
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(8).collect());
        match (rev_short, latest_short) {
            (Some(r), Some(l)) => {
                format!("New commits pushed ({r} -> {l}) · Re-review recommended")
            }
            _ => "New commits pushed since last review · Re-review recommended".to_string(),
        }
    });

    let mut card = v_flex()
        .id(ElementId::Name(row_id.into()))
        .w_full()
        .p_3()
        .gap_2()
        .rounded(theme.radius)
        .border_1()
        .border_color(if item.is_hidden {
            theme.border
        } else if item.state == PrReviewState::Reviewing {
            color_blue()
        } else if item.state == PrReviewState::Reviewed && item.is_stale {
            color_amber()
        } else if item.state == PrReviewState::Reviewed
            && item.viewed_at.is_none()
            && !item.is_finished
        {
            color_green()
        } else {
            theme.border
        })
        .bg(theme.sidebar)
        .when(item.is_hidden, |el| el.opacity(0.75))
        .cursor_pointer()
        .on_click(move |_, window, cx| {
            // Every PR state opens the Mission Control window.
            on_open_res(row_click_item.clone(), window, cx);
        })
        // Top row: PR #ID + repo pill + state pill + optional hide/unhide button
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .font_semibold()
                                .text_color(theme.primary)
                                .child(format!("PR #{}", pr.id)),
                        )
                        .child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.))
                                .bg(theme.secondary)
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .truncate()
                                .child(pr.repository_name.clone()),
                        ),
                )
                .child({
                    let mut right = h_flex()
                        .gap_1()
                        .items_center()
                        .flex_shrink_0()
                        .child(state_pill);
                    if can_hide_pr(item.state) {
                        let on_hide = callbacks.on_set_hidden.clone();
                        let k_hide = key.clone();
                        let next_hidden = !item.is_hidden;
                        let btn_id = format!(
                            "{}-{}-{}-{}",
                            if item.is_hidden { "unhide" } else { "hide" },
                            key.host_type.label(),
                            key.repository_name,
                            key.pr_id
                        );
                        let (icon, tip): (LucideIcon, &'static str) = if item.is_hidden {
                            (LucideIcon::Eye, "Unhide review")
                        } else {
                            (LucideIcon::X, "Hide review")
                        };
                        right = right.child(
                            Button::new(ElementId::Name(btn_id.into()))
                                .ghost()
                                .xsmall()
                                .icon(Icon::new(icon).xsmall())
                                .tooltip(tip)
                                .on_click(move |_, window, cx| {
                                    cx.stop_propagation();
                                    on_hide(k_hide.clone(), next_hidden, window, cx);
                                }),
                        );
                    }
                    right
                }),
        )
        // Title
        .child(
            div()
                .text_sm()
                .font_semibold()
                .text_color(theme.foreground)
                .truncate()
                .child(pr.title.clone()),
        )
        // Optional manual Mission Control progress pills
        .when(
            item.manual_draft_count > 0
                || item.agent_context_count > 0
                || item.flag_count > 0
                || item.finished_file_count > 0,
            |el| {
                let mut parts = Vec::new();
                if item.manual_draft_count > 0 {
                    parts.push(format!(
                        "{} draft{}",
                        item.manual_draft_count,
                        if item.manual_draft_count == 1 { "" } else { "s" }
                    ));
                }
                if item.agent_context_count > 0 {
                    parts.push(format!(
                        "{} agent note{}",
                        item.agent_context_count,
                        if item.agent_context_count == 1 { "" } else { "s" }
                    ));
                }
                if item.flag_count > 0 {
                    parts.push(format!(
                        "{} flag{}",
                        item.flag_count,
                        if item.flag_count == 1 { "" } else { "s" }
                    ));
                }
                if item.finished_file_count > 0 {
                    if item.total_file_count > 0 {
                        parts.push(format!(
                            "{}/{} files",
                            item.finished_file_count, item.total_file_count
                        ));
                    } else {
                        parts.push(format!("{} files done", item.finished_file_count));
                    }
                }
                el.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(parts.join(" · ")),
                )
            },
        )
        // Optional stale notice
        .when_some(stale_notice, |el, notice| {
            el.child(
                div()
                    .text_xs()
                    .text_color(color_amber())
                    .truncate()
                    .child(notice),
            )
        })
        // Optional live status snippet
        .when_some(item.active_status_snippet.clone(), |el, snippet| {
            el.child(
                div()
                    .text_xs()
                    .text_color(color_blue())
                    .truncate()
                    .child(snippet),
            )
        })
        // Bottom row: Author -> target + action buttons
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .truncate()
                        .flex_1()
                        .min_w_0()
                        .child(format!("{} -> {}", pr.author, pr.target_branch)),
                )
                .child(
                    h_flex()
                        .gap_1()
                        .items_center()
                        .flex_shrink_0()
                        .when_some(pr.web_url().map(ToString::to_string), |el, url| {
                            let btn_id = format!(
                                "open-web-{}-{}-{}",
                                key.host_type.label(),
                                key.repository_name,
                                key.pr_id
                            );
                            el.child(
                                Button::new(ElementId::Name(btn_id.into()))
                                    .ghost()
                                    .xsmall()
                                    .icon(Icon::new(LucideIcon::ExternalLink).xsmall())
                                    .tooltip("Open in Browser")
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        cx.open_url(&url);
                                    }),
                            )
                        })
                        .child(actions),
                ),
        );

    if let Some(ref err) = item.last_error {
        card = card.child(render_error_strip(pr, key, err, callbacks, cx));
    }

    card.into_any_element()
}

fn render_error_strip(
    pr: &PrMetadata,
    key: &PrKey,
    err: &PrErrorInfo,
    callbacks: &PrRowCallbacks,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let accent = if err.is_dirty_repo {
        color_amber()
    } else {
        color_red()
    };
    let surface = if err.is_dirty_repo {
        color_amber_surface()
    } else {
        color_red_surface()
    };

    let on_retry = callbacks.on_quick_review.clone();
    let on_dismiss = callbacks.on_dismiss_error.clone();
    let on_dirty = callbacks.on_show_dirty_dialog.clone();
    let pr_retry = pr.clone();
    let key_dismiss = key.clone();
    let raw_err = err.message.clone();

    v_flex()
        .w_full()
        .p_2()
        .gap_1p5()
        .rounded(theme.radius)
        .bg(surface)
        .border_1()
        .border_color(accent)
        .child(
            h_flex()
                .w_full()
                .items_start()
                .justify_between()
                .gap_2()
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_start()
                        .flex_1()
                        .min_w_0()
                        .child(Icon::new(LucideIcon::TriangleAlert).xsmall().text_color(accent))
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.foreground)
                                .child(err.message.clone()),
                        ),
                )
                .child(
                    Button::new(ElementId::Name(format!("err-dismiss-{}", pr.id).into()))
                        .ghost()
                        .xsmall()
                        .icon(Icon::new(LucideIcon::X).xsmall())
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            on_dismiss(key_dismiss.clone(), window, cx);
                        }),
                ),
        )
        .child(
            h_flex()
                .justify_end()
                .gap_1p5()
                .when(err.is_dirty_repo, |el| {
                    el.child(
                        Button::new(ElementId::Name(format!("err-details-{}", pr.id).into()))
                            .ghost()
                            .xsmall()
                            .label("Details")
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                on_dirty(raw_err.clone(), window, cx);
                            }),
                    )
                })
                .child(
                    Button::new(ElementId::Name(format!("err-retry-{}", pr.id).into()))
                        .ghost()
                        .xsmall()
                        .label("Retry")
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            on_retry(pr_retry.clone(), window, cx);
                        }),
                ),
        )
        .into_any_element()
}
