use std::collections::HashSet;
use std::rc::Rc;

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ElementId, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, px,
};

use crate::domain::{
    CodeContextLine, PrDiffFile, PrDiffStatus, ReviewComment, ReviewCommentStatus,
    ReviewCommentType,
};
use crate::ui::components::markdown_view::MarkdownView;
use crate::ui::theme::{
    code_snippet_bg, color_amber, color_amber_surface, color_blue, color_blue_surface, color_green,
    color_green_surface, color_red, color_red_surface, target_line_bg, target_line_border,
};

#[derive(Clone)]
#[allow(clippy::type_complexity)]
pub struct CommentCardCallbacks {
    pub on_dismiss: Rc<dyn Fn(String, &mut Window, &mut App)>,
    pub on_expand: Rc<dyn Fn(String, &mut Window, &mut App)>,
    pub on_edit: Rc<dyn Fn(ReviewComment, &mut Window, &mut App)>,
    pub on_post: Rc<dyn Fn(ReviewComment, &mut Window, &mut App)>,
}

fn thread_link_tooltip(thread_id: Option<u64>) -> SharedString {
    match thread_id {
        Some(id) => format!("Open thread #{id} in browser").into(),
        None => "Open thread in browser".into(),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render_comment_card(
    comment: &ReviewComment,
    thread_url: Option<String>,
    revision: u64,
    is_collapsed: bool,
    is_dismissed: bool,
    is_posting: bool,
    callbacks: &CommentCardCallbacks,
    _window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let theme = cx.theme();
    let comment_id = comment.id.clone();

    if is_collapsed || comment.posted || is_dismissed {
        let on_expand = callbacks.on_expand.clone();
        let expand_id = comment_id.clone();

        let status_badge = if comment.posted {
            h_flex()
                .gap_1()
                .items_center()
                .text_xs()
                .text_color(color_green())
                .child(Icon::new(LucideIcon::CircleCheck).xsmall())
                .child("Posted to PR")
        } else {
            h_flex()
                .gap_1()
                .items_center()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(Icon::new(LucideIcon::EyeOff).xsmall())
                .child("Dismissed")
        };

        return h_flex()
            .id(ElementId::Name(format!("comment-collapsed-{comment_id}").into()))
            .w_full()
            .p_2p5()
            .gap_2()
            .items_center()
            .justify_between()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .min_w_0()
                    .flex_1()
                    .child(render_phase_pill(comment.phase.as_deref(), cx))
                    .when_some(
                        render_critic_status_badge(
                            comment.status,
                            comment.thread_id,
                            true,
                            None,
                            None,
                            cx,
                        ),
                        |el, badge| el.child(badge),
                    )
                    .child(status_badge)
                    .when_some(format_file_line(comment), |el, loc| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .truncate()
                                .child(loc),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .flex_shrink_0()
                    .when_some(thread_url, |el, url| {
                        el.child(
                            Button::new(ElementId::Name(
                                format!("open-thread-collapsed-{comment_id}").into(),
                            ))
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(LucideIcon::ExternalLink).xsmall())
                            .tooltip(thread_link_tooltip(comment.thread_id))
                            .on_click(move |_, _, cx| {
                                cx.open_url(&url);
                            }),
                        )
                    })
                    .child(
                        Button::new(ElementId::Name(format!("expand-{comment_id}").into()))
                            .ghost()
                            .xsmall()
                            .label("Expand")
                            .on_click(move |_, window, cx| {
                                on_expand(expand_id.clone(), window, cx);
                            }),
                    ),
            )
            .into_any_element();
    }

    let is_line = comment.comment_type == ReviewCommentType::Line;
    let is_reply = comment.status == Some(ReviewCommentStatus::Reply);
    let md_id = ElementId::Name(format!("pr-comment-md-{}-{}", comment.id, revision).into());

    let on_dismiss = callbacks.on_dismiss.clone();
    let on_edit = callbacks.on_edit.clone();
    let on_post = callbacks.on_post.clone();
    let dismiss_id = comment_id.clone();
    let edit_comment = comment.clone();
    let post_comment = comment.clone();

    let mut card = v_flex()
        .id(ElementId::Name(format!("comment-card-{comment_id}").into()))
        .w_full()
        .p_4()
        .gap_3()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.border)
        .bg(theme.sidebar);

    // Header
    let header = h_flex()
        .w_full()
        .pb_2()
        .border_b_1()
        .border_color(theme.border)
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .flex_wrap()
                .child(render_phase_pill(comment.phase.as_deref(), cx))
                .when_some(
                    render_critic_status_badge(
                        comment.status,
                        comment.thread_id,
                        false,
                        Some(comment_id.as_str()),
                        thread_url.clone(),
                        cx,
                    ),
                    |el, badge| el.child(badge),
                )
                .when(!is_line, |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("General PR Comment"),
                    )
                }),
        )
        .when(is_line, |el| {
            el.when_some(format_file_line(comment), |el, full_loc| {
                let tooltip_text: SharedString = full_loc.clone().into();
                el.child(
                    div()
                        .id(ElementId::Name(format!("loc-{comment_id}").into()))
                        .max_w(px(320.))
                        .truncate()
                        .text_xs()
                        .font_family(theme.mono_font_family.clone())
                        .text_color(theme.muted_foreground)
                        .tooltip(move |window, cx| {
                            Tooltip::new(tooltip_text.clone()).build(window, cx)
                        })
                        .child(truncate_middle_path(&full_loc, 44)),
                )
            })
        });

    card = card.child(header);

    // Code context snippet
    if is_line
        && let Some(ref code_lines) = comment.code_lines
        && !code_lines.is_empty()
    {
        card = card.child(render_code_snippet(
            &format!("code-{comment_id}"),
            code_lines,
            cx,
        ));
    }

    // Markdown body
    card = card.child(
        div()
            .w_full()
            .text_sm()
            .child(MarkdownView::new(md_id, comment.comment.clone()).selectable(true)),
    );

    // Footer actions
    let post_label = match (is_reply, is_posting) {
        (true, true) => "Replying...",
        (true, false) => "Reply",
        (false, true) => "Posting...",
        (false, false) => "Post",
    };

    let footer = h_flex()
        .w_full()
        .pt_2()
        .border_t_1()
        .border_color(theme.border)
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .when_some(thread_url, |el, url| {
                    el.child(
                        Button::new(ElementId::Name(
                            format!("open-thread-{comment_id}").into(),
                        ))
                        .ghost()
                        .small()
                        .icon(Icon::new(LucideIcon::ExternalLink).xsmall())
                        .label("Open Thread")
                        .tooltip(thread_link_tooltip(comment.thread_id))
                        .on_click(move |_, _, cx| {
                            cx.open_url(&url);
                        }),
                    )
                }),
        )
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(
                    Button::new(ElementId::Name(format!("dismiss-{comment_id}").into()))
                        .ghost()
                        .small()
                        .label("Dismiss")
                        .disabled(is_posting)
                        .on_click(move |_, window, cx| {
                            on_dismiss(dismiss_id.clone(), window, cx);
                        }),
                )
                .child(
                    Button::new(ElementId::Name(format!("edit-{comment_id}").into()))
                        .ghost()
                        .small()
                        .icon(Icon::new(LucideIcon::Pencil).xsmall())
                        .label("Edit")
                        .disabled(is_posting)
                        .on_click(move |_, window, cx| {
                            on_edit(edit_comment.clone(), window, cx);
                        }),
                )
                .child(
                    Button::new(ElementId::Name(format!("post-{comment_id}").into()))
                        .primary()
                        .small()
                        .loading(is_posting)
                        .disabled(is_posting)
                        .label(post_label)
                        .on_click(move |_, window, cx| {
                            on_post(post_comment.clone(), window, cx);
                        }),
                ),
        );

    card.child(footer).into_any_element()
}

#[allow(clippy::type_complexity)]
pub fn render_rejected_comments_section(
    rejected: &[&ReviewComment],
    expanded_ids: &HashSet<String>,
    on_toggle_expand: Rc<dyn Fn(String, &mut Window, &mut App)>,
    cx: &mut App,
) -> AnyElement {
    let theme = cx.theme();
    let count = rejected.len();

    let mut section = v_flex()
        .w_full()
        .gap_2()
        .pt_4()
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(Icon::new(LucideIcon::Ban).small().text_color(color_red()))
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .text_color(theme.foreground)
                        .child(format!("Rejected Comments ({count})")),
                ),
        );

    for comment in rejected {
        let cid = comment.id.clone();
        let expanded = expanded_ids.contains(&cid);
        let reason = comment
            .reason
            .as_deref()
            .filter(|r| !r.trim().is_empty())
            .unwrap_or("Rejected");
        let toggle = on_toggle_expand.clone();
        let toggle_id = cid.clone();

        let mut row = v_flex()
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
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .min_w_0()
                            .flex_1()
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(999.))
                                    .bg(color_red_surface())
                                    .text_xs()
                                    .text_color(color_red())
                                    .child(Icon::new(LucideIcon::CircleX).xsmall())
                                    .child(reason.to_string()),
                            )
                            .child(render_phase_pill(comment.phase.as_deref(), cx))
                            .when_some(format_file_line(comment), |el, loc| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .font_family(theme.mono_font_family.clone())
                                        .text_color(theme.muted_foreground)
                                        .truncate()
                                        .child(loc),
                                )
                            }),
                    )
                    .child(
                        Button::new(ElementId::Name(format!("rej-toggle-{cid}").into()))
                            .ghost()
                            .xsmall()
                            .label(if expanded { "Collapse" } else { "Expand" })
                            .on_click(move |_, window, cx| {
                                toggle(toggle_id.clone(), window, cx);
                            }),
                    ),
            );

        if expanded {
            if let Some(ref code_lines) = comment.code_lines
                && !code_lines.is_empty()
            {
                row = row.child(render_code_snippet(
                    &format!("rej-code-{cid}"),
                    code_lines,
                    cx,
                ));
            }
            row = row.child(
                div().text_sm().child(
                    MarkdownView::new(
                        ElementId::Name(format!("rej-md-{cid}").into()),
                        comment.comment.clone(),
                    )
                    .selectable(true),
                ),
            );
        }

        section = section.child(row);
    }

    section.into_any_element()
}

#[allow(clippy::type_complexity)]
#[allow(dead_code)]
pub fn render_changed_files_panel(
    files: &[PrDiffFile],
    expanded: bool,
    on_toggle: Rc<dyn Fn(&mut Window, &mut App)>,
    cx: &mut App,
) -> AnyElement {
    let theme = cx.theme();
    let mut panel = v_flex()
        .w_full()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .bg(theme.sidebar)
        .child(
            h_flex()
                .id("changed-files-header")
                .w_full()
                .px_3()
                .py_2()
                .items_center()
                .justify_between()
                .cursor_pointer()
                .on_click(move |_, window, cx| {
                    on_toggle(window, cx);
                })
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            Icon::new(if expanded {
                                LucideIcon::ChevronDown
                            } else {
                                LucideIcon::ChevronRight
                            })
                            .xsmall(),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .child(format!("Changed Files ({})", files.len())),
                        ),
                ),
        );

    if expanded {
        let mut list = v_flex()
            .w_full()
            .px_3()
            .pb_2p5()
            .gap_1()
            .border_t_1()
            .border_color(theme.border)
            .pt_2();

        for file in files {
            let (icon_name, icon_color) = match file.status {
                PrDiffStatus::Added => (LucideIcon::FilePlus, color_green()),
                PrDiffStatus::Deleted => (LucideIcon::FileMinus, color_red()),
                PrDiffStatus::Modified => (LucideIcon::FileDiff, color_amber()),
                PrDiffStatus::Renamed => (LucideIcon::ArrowRight, theme.primary),
                PrDiffStatus::TypeChanged | PrDiffStatus::Unknown => {
                    (LucideIcon::FileCode, theme.muted_foreground)
                }
            };
            list = list.child(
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
                            .child(Icon::new(icon_name).xsmall().text_color(icon_color))
                            .child(
                                div()
                                    .text_xs()
                                    .font_family(theme.mono_font_family.clone())
                                    .truncate()
                                    .child(file.path.clone()),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(file.status.label()),
                    ),
            );
        }
        panel = panel.child(list);
    }

    panel.into_any_element()
}

pub fn render_phase_pill(phase: Option<&str>, _cx: &App) -> AnyElement {
    let label = phase
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Review");
    div()
        .px_2()
        .py_0p5()
        .rounded(px(999.))
        .bg(color_blue_surface())
        .text_xs()
        .text_color(color_blue())
        .child(label.to_string())
        .into_any_element()
}

pub fn render_critic_status_badge(
    status: Option<ReviewCommentStatus>,
    thread_id: Option<u64>,
    compact: bool,
    comment_id: Option<&str>,
    thread_url: Option<String>,
    cx: &App,
) -> Option<AnyElement> {
    let theme = cx.theme();
    let status = status?;
    let (icon, label, fg, bg) = match status {
        ReviewCommentStatus::Approved => (
            LucideIcon::Check,
            "Approved".to_string(),
            color_green(),
            color_green_surface(),
        ),
        ReviewCommentStatus::Edited => (
            LucideIcon::Pencil,
            "Edited by Critic".to_string(),
            color_amber(),
            color_amber_surface(),
        ),
        ReviewCommentStatus::Merged => (
            LucideIcon::GitMerge,
            "Merged by Critic".to_string(),
            theme.primary,
            color_blue_surface(),
        ),
        ReviewCommentStatus::Reply => {
            let text = match (compact, thread_id) {
                (true, Some(id)) => format!("Reply #{id}"),
                (false, Some(id)) => format!("Reply to Thread #{id}"),
                (_, None) => "Reply".to_string(),
            };
            (LucideIcon::Reply, text, color_blue(), color_blue_surface())
        }
        ReviewCommentStatus::Rejected => (
            LucideIcon::CircleX,
            "Rejected".to_string(),
            color_red(),
            color_red_surface(),
        ),
    };

    if status == ReviewCommentStatus::Reply
        && !compact
        && let Some(url) = thread_url
    {
        let tooltip_text = thread_link_tooltip(thread_id);
        let badge_id = format!("critic-badge-{}", comment_id.unwrap_or("reply"));
        return Some(
            h_flex()
                .id(ElementId::Name(badge_id.into()))
                .gap_1()
                .items_center()
                .px_2()
                .py_0p5()
                .rounded(px(999.))
                .bg(bg)
                .text_xs()
                .text_color(fg)
                .cursor_pointer()
                .hover(|s| s.opacity(0.85))
                .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    cx.open_url(&url);
                })
                .child(Icon::new(icon).xsmall())
                .child(label)
                .child(Icon::new(LucideIcon::ExternalLink).xsmall())
                .into_any_element(),
        );
    }

    Some(
        h_flex()
            .gap_1()
            .items_center()
            .px_2()
            .py_0p5()
            .rounded(px(999.))
            .bg(bg)
            .text_xs()
            .text_color(fg)
            .child(Icon::new(icon).xsmall())
            .child(label)
            .into_any_element(),
    )
}

fn render_code_snippet(id_prefix: &str, lines: &[CodeContextLine], cx: &App) -> AnyElement {
    let theme = cx.theme();
    let mut container = v_flex()
        .id(ElementId::Name(id_prefix.to_string().into()))
        .w_full()
        .py_1p5()
        .rounded(theme.radius)
        .bg(code_snippet_bg())
        .overflow_x_scrollbar()
        .font_family(theme.mono_font_family.clone())
        .text_xs();

    for line in lines {
        let mut row = h_flex()
            .w_full()
            .px_2()
            .py_0p5()
            .gap_3()
            .items_center();

        if line.is_target {
            row = row
                .bg(target_line_bg())
                .border_l(px(3.))
                .border_color(target_line_border());
        } else {
            row = row.border_l(px(3.)).border_color(code_snippet_bg());
        }

        row = row
            .child(
                div()
                    .w(px(40.))
                    .flex_shrink_0()
                    .text_right()
                    .text_color(gpui_kit::hsla(0.0, 0.0, 0.58, 1.0))
                    .child(line.line.to_string()),
            )
            .child(
                div()
                    .text_color(gpui_kit::hsla(0.0, 0.0, 0.90, 1.0))
                    .whitespace_nowrap()
                    .child(line.text.clone()),
            );

        container = container.child(row);
    }

    container.into_any_element()
}

pub fn format_file_line(comment: &ReviewComment) -> Option<String> {
    let file = comment.file.as_deref().map(str::trim).filter(|s| !s.is_empty())?;
    Some(match comment.line {
        Some(line) if line > 0 => format!("{file}:{line}"),
        _ => file.to_string(),
    })
}

pub fn truncate_middle_path(path: &str, max_chars: usize) -> String {
    let chars: Vec<char> = path.chars().collect();
    if chars.len() <= max_chars || max_chars < 10 {
        return path.to_string();
    }
    let keep_head = (max_chars - 3) / 3;
    let keep_tail = max_chars - 3 - keep_head;
    let head: String = chars[..keep_head].iter().collect();
    let tail: String = chars[chars.len() - keep_tail..].iter().collect();
    format!("{head}...{tail}")
}
