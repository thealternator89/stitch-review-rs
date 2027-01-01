use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _, DropdownButton};
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::component::menu::PopupMenuItem;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, StyledExt as _,
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ElementId, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    Styled as _, Window, div, px,
};

use crate::domain::{
    CopilotUsage, ExistingPrCommentThread, ManualCommentKind, ManualDraftComment,
    PersistedPrReview, PrMetadata, PrOverviewData, ReviewComment, ReviewCommentStatus,
    ReviewPhase,
};
use crate::ui::components::comment_card::{
    CommentCardCallbacks, render_comment_card, render_critic_status_badge, render_phase_pill,
    render_rejected_comments_section,
};
use crate::ui::components::markdown_view::MarkdownView;
use crate::ui::theme::{
    color_amber, color_amber_surface, color_blue, color_blue_surface, color_green,
    color_green_surface, color_purple, color_purple_surface, color_red, color_red_surface,
};

pub fn resolve_phase_label(phases: &[ReviewPhase], target_phase_id: Option<&str>) -> String {
    let Some(target) = target_phase_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return "All phases".to_string();
    };
    phases
        .iter()
        .find(|p| p.id.eq_ignore_ascii_case(target))
        .map(|p| p.title.clone())
        .unwrap_or_else(|| target.to_string())
}

#[allow(clippy::type_complexity)]
pub fn render_phase_target_dropdown(
    id: impl Into<ElementId>,
    phases: &[ReviewPhase],
    selected_phase_id: Option<&str>,
    prefix_label: Option<&str>,
    on_select: Rc<dyn Fn(Option<String>, &mut Window, &mut App)>,
    _cx: &App,
) -> AnyElement {
    let selected_norm = selected_phase_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let label_core = resolve_phase_label(phases, selected_norm.as_deref());
    let btn_label = match prefix_label {
        Some(prefix) => format!("{prefix}: {label_core}"),
        None => label_core,
    };
    let elem_id: ElementId = id.into();
    let btn_id = ElementId::Name(format!("{elem_id:?}-btn").into());
    let menu_phases: Vec<(String, String)> = phases
        .iter()
        .map(|p| (p.id.clone(), p.title.clone()))
        .collect();

    DropdownButton::new(elem_id)
        .xsmall()
        .outline()
        .button(
            Button::new(btn_id)
                .outline()
                .xsmall()
                .label(btn_label),
        )
        .dropdown_menu(move |mut menu, _, _| {
            let on_all = on_select.clone();
            let all_label = if selected_norm.is_none() {
                "✓ All phases".to_string()
            } else {
                "All phases".to_string()
            };
            menu = menu.item(PopupMenuItem::new(all_label).on_click(move |_, window, cx| {
                on_all(None, window, cx);
            }));
            for (pid, title) in &menu_phases {
                let on_p = on_select.clone();
                let pid_owned = pid.clone();
                let is_active = selected_norm
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(pid));
                let item_label = if is_active {
                    format!("✓ {title}")
                } else {
                    title.clone()
                };
                menu = menu.item(
                    PopupMenuItem::new(item_label).on_click(move |_, window, cx| {
                        on_p(Some(pid_owned.clone()), window, cx);
                    }),
                );
            }
            menu
        })
        .into_any_element()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentsMode {
    Critiqued,
    Unvalidated,
}

#[allow(clippy::type_complexity)]
pub struct OverviewCallbacks {
    pub on_start_reviewing_files: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_set_mode: Rc<dyn Fn(CommentsMode, &mut Window, &mut App)>,
    pub on_toggle_rejected: Rc<dyn Fn(String, &mut Window, &mut App)>,
    pub on_save_general_draft: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_post_general_comment: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_set_general_composer_kind: Rc<dyn Fn(ManualCommentKind, &mut Window, &mut App)>,
    pub on_set_general_composer_phase: Rc<dyn Fn(Option<String>, &mut Window, &mut App)>,
    pub on_post_manual_draft: Rc<dyn Fn(ManualDraftComment, &mut Window, &mut App)>,
    pub on_delete_manual_draft: Rc<dyn Fn(String, &mut Window, &mut App)>,
    pub on_start_edit_draft: Rc<dyn Fn(ManualDraftComment, &mut Window, &mut App)>,
    pub on_save_edit_draft: Rc<dyn Fn(ManualDraftComment, &mut Window, &mut App)>,
    pub on_cancel_edit_draft: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_set_edit_draft_phase: Rc<dyn Fn(Option<String>, &mut Window, &mut App)>,
    pub on_change_draft_phase: Rc<dyn Fn(ManualDraftComment, Option<String>, &mut Window, &mut App)>,
    pub on_open_reply: Rc<dyn Fn(u64, &mut Window, &mut App)>,
    pub on_submit_reply: Rc<dyn Fn(u64, &mut Window, &mut App)>,
    pub on_cancel_reply: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_toggle_resolved_thread: Rc<dyn Fn(u64, &mut Window, &mut App)>,
    pub ai_comment_callbacks: CommentCardCallbacks,
}

#[allow(clippy::too_many_arguments)]
pub fn render_overview_panel(
    metadata: &PrMetadata,
    overview: Option<&PrOverviewData>,
    overview_loading: bool,
    overview_error: Option<&str>,
    review: Option<&PersistedPrReview>,
    phases: &[ReviewPhase],
    mode: CommentsMode,
    general_drafts: &[&ManualDraftComment],
    general_threads: &[&ExistingPrCommentThread],
    general_ai_comments: &[&ReviewComment],
    rejected_ai_comments: &[&ReviewComment],
    collapsed_ai_comments: &HashSet<String>,
    dismissed_ai_ids: &HashSet<String>,
    posting_ids: &HashSet<String>,
    comment_revisions: &HashMap<String, u64>,
    expanded_rejected: &HashSet<String>,
    expanded_resolved_threads: &HashSet<u64>,
    general_composer_input: &Entity<TextareaState>,
    general_composer_kind: ManualCommentKind,
    general_composer_phase_id: Option<&str>,
    editing_draft_id: Option<&str>,
    edit_draft_input: &Entity<TextareaState>,
    edit_draft_phase_id: Option<&str>,
    replying_thread_id: Option<u64>,
    reply_input: &Entity<TextareaState>,
    callbacks: &OverviewCallbacks,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let theme = cx.theme().clone();
    let on_start = callbacks.on_start_reviewing_files.clone();
    let has_files = overview.is_some_and(|o| !o.files.is_empty());

    let mut body = v_flex().w_full().max_w(px(920.)).p_5().gap_5();

    // Error strip if overview fetch failed
    if let Some(err) = overview_error {
        body = body.child(
            h_flex()
                .w_full()
                .p_3()
                .gap_2()
                .items_center()
                .rounded(theme.radius)
                .bg(color_red_surface())
                .border_1()
                .border_color(color_red())
                .child(Icon::new(LucideIcon::TriangleAlert).small().text_color(color_red()))
                .child(div().text_xs().text_color(theme.foreground).child(err.to_string())),
        );
    }

    // Hero card: title, metadata, Start Reviewing Files button
    let short_sha = overview
        .and_then(|o| o.head_commit_sha.as_deref())
        .or(metadata.head_commit_sha.as_deref())
        .map(|s| s.chars().take(8).collect::<String>());
    let total_files = overview.map(|o| o.files.len()).unwrap_or(0);
    let description = metadata.description.trim();

    body = body.child(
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
                    .items_start()
                    .justify_between()
                    .gap_3()
                    .child(
                        v_flex()
                            .gap_1()
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .text_base()
                                    .font_semibold()
                                    .text_color(theme.foreground)
                                    .child(metadata.title.clone()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(format!(
                                        "By {} · {} -> {}{}",
                                        metadata.author,
                                        metadata.source_branch,
                                        metadata.target_branch,
                                        short_sha
                                            .as_deref()
                                            .map(|s| format!(" · Commit {s}"))
                                            .unwrap_or_default(),
                                    )),
                            ),
                    )
                    .child(
                        Button::new("mc-start-reviewing-files")
                            .primary()
                            .small()
                            .disabled(!has_files)
                            .icon(Icon::new(LucideIcon::FileDiff).xsmall())
                            .label(if total_files > 0 {
                                format!("Start Reviewing Files ({total_files})")
                            } else if overview_loading {
                                "Loading Files...".to_string()
                            } else {
                                "Start Reviewing Files".to_string()
                            })
                            .on_click(move |_, window, cx| {
                                on_start(window, cx);
                            }),
                    ),
            )
            .child(div().w_full().h(px(1.)).bg(theme.border))
            .child(if description.is_empty() {
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("No PR description provided.")
                    .into_any_element()
            } else {
                MarkdownView::new(
                    ElementId::Name(format!("mc-pr-desc-{}-{}", metadata.repository_name, metadata.id).into()),
                    description.to_string(),
                )
                .into_any_element()
            }),
    );

    // Reviewers & Linked Tickets row
    let reviewers = overview.map(|o| o.reviewers.as_slice()).unwrap_or(&[]);
    let tickets = overview.map(|o| o.linked_tickets.as_slice()).unwrap_or(&[]);
    if !reviewers.is_empty() || !tickets.is_empty() {
        let mut meta_grid = h_flex().w_full().gap_4().items_start();
        if !reviewers.is_empty() {
            meta_grid = meta_grid.child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .p_3()
                    .gap_2()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(theme.muted_foreground)
                            .child("REVIEWERS"),
                    )
                    .children(reviewers.iter().map(|r| {
                        let (pill_bg, pill_fg) = if r.is_approved {
                            (color_green_surface(), color_green())
                        } else if r.is_rejected {
                            (color_red_surface(), color_red())
                        } else {
                            (theme.secondary, theme.muted_foreground)
                        };
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .min_w_0()
                                    .child(
                                        Icon::new(LucideIcon::User)
                                            .xsmall()
                                            .text_color(theme.muted_foreground),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.foreground)
                                            .truncate()
                                            .child(r.display_name.clone()),
                                    )
                                    .when(r.is_required, |el| {
                                        el.child(
                                            div()
                                                .text_xs()
                                                .text_color(color_amber())
                                                .child("*"),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(999.))
                                    .bg(pill_bg)
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(pill_fg)
                                    .child(r.vote_label.clone()),
                            )
                    })),
            );
        }
        if !tickets.is_empty() {
            meta_grid = meta_grid.child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .p_3()
                    .gap_2()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(theme.muted_foreground)
                            .child("LINKED TICKETS"),
                    )
                    .children(tickets.iter().map(|t| {
                        v_flex()
                            .w_full()
                            .gap_0p5()
                            .p_2()
                            .rounded(theme.radius)
                            .bg(theme.background)
                            .border_1()
                            .border_color(theme.border)
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .when_some(t.id.clone(), |el, id| {
                                        el.child(
                                            div()
                                                .text_xs()
                                                .font_semibold()
                                                .text_color(theme.primary)
                                                .child(id),
                                        )
                                    })
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(theme.foreground)
                                            .truncate()
                                            .child(t.title.clone()),
                                    ),
                            )
                            .when(!t.description.trim().is_empty(), |el| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(t.description.trim().to_string()),
                                )
                            })
                    })),
            );
        }
        body = body.child(meta_grid);
    }

    // AI Review Summary & Controls (only once an AI review exists)
    if let Some(rev) = review {
        let on_crit = callbacks.on_set_mode.clone();
        let on_raw = callbacks.on_set_mode.clone();
        let active_ai_count = rev
            .critiqued_comments
            .iter()
            .filter(|c| c.status != Some(ReviewCommentStatus::Rejected))
            .count();
        let raw_ai_count = rev.raw_comments.len();
        let usage_text = format_usage_summary(&rev.usage);
        let rev_sha: String = rev.commit_sha.chars().take(8).collect();
        let rev_ts = rev.reviewed_at.format("%Y-%m-%d %H:%M UTC").to_string();

        let mut ai_card = v_flex()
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
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Icon::new(LucideIcon::Sparkles)
                                    .small()
                                    .text_color(theme.primary),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .child("AI Review Summary"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(format!("Reviewed {rev_ts} · {rev_sha}")),
                            ),
                    )
                    .child(
                        div()
                            .px_2()
                            .py_0p5()
                            .rounded(px(999.))
                            .bg(theme.secondary)
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(usage_text),
                    ),
            );

        if rev.critic_ran {
            ai_card = ai_card.child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(
                        Button::new("mc-mode-critiqued")
                            .xsmall()
                            .when(mode == CommentsMode::Critiqued, |b| b.primary())
                            .when(mode != CommentsMode::Critiqued, |b| b.ghost())
                            .label(format!("Critiqued ({active_ai_count})"))
                            .on_click(move |_, window, cx| {
                                on_crit(CommentsMode::Critiqued, window, cx);
                            }),
                    )
                    .child(
                        Button::new("mc-mode-raw")
                            .xsmall()
                            .when(mode == CommentsMode::Unvalidated, |b| b.primary())
                            .when(mode != CommentsMode::Unvalidated, |b| b.ghost())
                            .label(format!("Unvalidated / Raw ({raw_ai_count})"))
                            .on_click(move |_, window, cx| {
                                on_raw(CommentsMode::Unvalidated, window, cx);
                            }),
                    ),
            );
        }

        if mode == CommentsMode::Critiqued && !rejected_ai_comments.is_empty() {
            let on_toggle_rej = callbacks.on_toggle_rejected.clone();
            ai_card = ai_card.child(render_rejected_comments_section(
                rejected_ai_comments,
                expanded_rejected,
                on_toggle_rej,
                cx,
            ));
        }

        body = body.child(ai_card);
    }

    // General PR Comments section
    let mut general_section = v_flex().w_full().gap_3().child(
        h_flex().gap_2().items_center().child(
            div()
                .text_sm()
                .font_semibold()
                .child(format!(
                    "General PR Discussion ({})",
                    general_threads.len() + general_drafts.len() + general_ai_comments.len()
                )),
        ),
    );

    // Existing remote general threads (with any matching proposed AI replies inline)
    let mut matched_general_ai_ids: HashSet<String> = HashSet::new();
    for thread in general_threads {
        let attached: Vec<&ReviewComment> = general_ai_comments
            .iter()
            .copied()
            .filter(|c| c.thread_id == Some(thread.id))
            .collect();
        for c in &attached {
            matched_general_ai_ids.insert(c.id.clone());
        }
        general_section = general_section.child(render_remote_thread_with_ai_replies(
            thread,
            &attached,
            collapsed_ai_comments,
            dismissed_ai_ids,
            posting_ids,
            comment_revisions,
            &callbacks.ai_comment_callbacks,
            expanded_resolved_threads.contains(&thread.id),
            replying_thread_id == Some(thread.id),
            reply_input,
            posting_ids.contains(&format!("reply-{}", thread.id)),
            callbacks.on_toggle_resolved_thread.clone(),
            callbacks.on_open_reply.clone(),
            callbacks.on_submit_reply.clone(),
            callbacks.on_cancel_reply.clone(),
            cx,
        ));
    }

    // Standalone general AI draft comments (excluding replies already shown inline)
    for c in general_ai_comments
        .iter()
        .copied()
        .filter(|c| !matched_general_ai_ids.contains(&c.id))
    {
        let rev = comment_revisions.get(&c.id).copied().unwrap_or(0);
        general_section = general_section.child(render_comment_card(
            c,
            None,
            rev,
            collapsed_ai_comments.contains(&c.id),
            dismissed_ai_ids.contains(&c.id),
            posting_ids.contains(&c.id),
            &callbacks.ai_comment_callbacks,
            window,
            cx,
        ));
    }

    // General manual draft comments & agent context notes
    for draft in general_drafts {
        general_section = general_section.child(render_manual_draft_card(
            draft,
            phases,
            editing_draft_id == Some(draft.id.as_str()),
            edit_draft_input,
            edit_draft_phase_id,
            posting_ids.contains(&draft.id),
            callbacks.on_start_edit_draft.clone(),
            callbacks.on_save_edit_draft.clone(),
            callbacks.on_cancel_edit_draft.clone(),
            callbacks.on_set_edit_draft_phase.clone(),
            callbacks.on_change_draft_phase.clone(),
            callbacks.on_delete_manual_draft.clone(),
            callbacks.on_post_manual_draft.clone(),
            cx,
        ));
    }

    // New general comment / agent context composer
    let general_has_text = !general_composer_input.read(cx).value().trim().is_empty();
    let on_save_gen = callbacks.on_save_general_draft.clone();
    let on_post_gen = callbacks.on_post_general_comment.clone();
    let on_gen_kind = callbacks.on_set_general_composer_kind.clone();
    let on_gen_phase = callbacks.on_set_general_composer_phase.clone();
    let is_posting_gen = posting_ids.contains("new-general-comment");
    let is_agent_ctx = general_composer_kind == ManualCommentKind::AgentContext;

    general_section = general_section.child(
        v_flex()
            .w_full()
            .p_3()
            .gap_2()
            .rounded(theme.radius)
            .border_1()
            .border_color(if is_agent_ctx {
                color_purple()
            } else {
                theme.border
            })
            .bg(if is_agent_ctx {
                color_purple_surface()
            } else {
                theme.sidebar
            })
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                ButtonGroup::new("mc-gen-kind-group")
                                    .outline()
                                    .xsmall()
                                    .child(
                                        Button::new("mc-gen-kind-pr")
                                            .xsmall()
                                            .icon(Icon::new(LucideIcon::MessageSquare).xsmall())
                                            .label("PR Comment")
                                            .selected(!is_agent_ctx),
                                    )
                                    .child(
                                        Button::new("mc-gen-kind-agent")
                                            .xsmall()
                                            .icon(Icon::new(LucideIcon::Sparkles).xsmall())
                                            .label("Agent Context")
                                            .selected(is_agent_ctx),
                                    )
                                    .on_click(move |clicks: &Vec<usize>, window, cx| {
                                        if let Some(&ix) = clicks.first() {
                                            let next = if ix == 1 {
                                                ManualCommentKind::AgentContext
                                            } else {
                                                ManualCommentKind::PrComment
                                            };
                                            on_gen_kind(next, window, cx);
                                        }
                                    }),
                            )
                            .when(is_agent_ctx, |el| {
                                el.child(render_phase_target_dropdown(
                                    "mc-gen-phase-dd",
                                    phases,
                                    general_composer_phase_id,
                                    Some("Target"),
                                    on_gen_phase,
                                    cx,
                                ))
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(if is_agent_ctx {
                                color_purple()
                            } else {
                                theme.muted_foreground
                            })
                            .child(if is_agent_ctx {
                                "Passed to AI agent · not posted to PR · auto-cleared after review"
                            } else {
                                "New general PR comment (no attribution footer)"
                            }),
                    ),
            )
            .child(Textarea::new(general_composer_input).h(px(72.)))
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .when(is_agent_ctx, |el| {
                        let on_save = on_save_gen.clone();
                        el.child(
                            Button::new("mc-gen-save-agent-note")
                                .primary()
                                .xsmall()
                                .disabled(!general_has_text)
                                .icon(Icon::new(LucideIcon::Sparkles).xsmall())
                                .label("Save Agent Note")
                                .on_click(move |_, window, cx| {
                                    on_save(window, cx);
                                }),
                        )
                    })
                    .when(!is_agent_ctx, |el| {
                        let on_save = on_save_gen.clone();
                        let on_post = on_post_gen.clone();
                        el.child(
                            Button::new("mc-gen-save-draft")
                                .outline()
                                .xsmall()
                                .disabled(!general_has_text || is_posting_gen)
                                .label("Save Draft")
                                .on_click(move |_, window, cx| {
                                    on_save(window, cx);
                                }),
                        )
                        .child(
                            Button::new("mc-gen-post")
                                .primary()
                                .xsmall()
                                .disabled(!general_has_text || is_posting_gen)
                                .label(if is_posting_gen {
                                    "Posting..."
                                } else {
                                    "Post Comment"
                                })
                                .on_click(move |_, window, cx| {
                                    on_post(window, cx);
                                }),
                        )
                    }),
            ),
    );

    body = body.child(general_section);

    div()
        .size_full()
        .overflow_y_scrollbar()
        .child(body)
        .into_any_element()
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
pub fn render_remote_thread_with_ai_replies(
    thread: &ExistingPrCommentThread,
    attached_ai_replies: &[&ReviewComment],
    collapsed_ai_comments: &HashSet<String>,
    dismissed_ai_ids: &HashSet<String>,
    posting_ids: &HashSet<String>,
    comment_revisions: &HashMap<String, u64>,
    ai_callbacks: &CommentCardCallbacks,
    is_expanded_when_resolved: bool,
    is_replying: bool,
    reply_input: &Entity<TextareaState>,
    is_submitting_reply: bool,
    on_toggle_resolved: Rc<dyn Fn(u64, &mut Window, &mut App)>,
    on_open_reply: Rc<dyn Fn(u64, &mut Window, &mut App)>,
    on_submit_reply: Rc<dyn Fn(u64, &mut Window, &mut App)>,
    on_cancel_reply: Rc<dyn Fn(&mut Window, &mut App)>,
    cx: &App,
) -> AnyElement {
    let has_active_proposed_reply = attached_ai_replies.iter().any(|c| {
        !c.posted && !collapsed_ai_comments.contains(&c.id) && !dismissed_ai_ids.contains(&c.id)
    });
    let theme = cx.theme().clone();
    let tid = thread.id;

    if thread.is_resolved && !is_expanded_when_resolved && !has_active_proposed_reply {
        return render_remote_thread_card(
            thread,
            false,
            is_replying,
            reply_input,
            is_submitting_reply,
            on_toggle_resolved,
            on_open_reply,
            on_submit_reply,
            on_cancel_reply,
            cx,
        );
    }

    let reply_has_text = !reply_input.read(cx).value().trim().is_empty();
    let on_reply_btn = on_open_reply;
    let on_submit = on_submit_reply;
    let on_cancel = on_cancel_reply;
    let on_collapse = on_toggle_resolved;

    let mut card = v_flex()
        .w_full()
        .p_3()
        .gap_2()
        .rounded(theme.radius)
        .border_1()
        .border_color(if has_active_proposed_reply {
            color_amber()
        } else if thread.is_resolved {
            theme.border
        } else {
            color_blue()
        })
        .bg(theme.background)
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
                        .child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.))
                                .bg(if thread.is_resolved {
                                    color_green_surface()
                                } else {
                                    color_blue_surface()
                                })
                                .text_xs()
                                .font_semibold()
                                .text_color(if thread.is_resolved {
                                    color_green()
                                } else {
                                    color_blue()
                                })
                                .child(if thread.is_resolved {
                                    format!("Resolved · #{tid}")
                                } else {
                                    format!("Thread #{tid}")
                                }),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!(
                                    "{} comment{}",
                                    thread.comments.len(),
                                    if thread.comments.len() == 1 { "" } else { "s" }
                                )),
                        ),
                )
                .child(
                    h_flex()
                        .gap_1()
                        .items_center()
                        .when(thread.is_resolved && !has_active_proposed_reply, |el| {
                            el.child(
                                Button::new(ElementId::Name(format!("mc-thread-hide-{tid}").into()))
                                    .ghost()
                                    .xsmall()
                                    .label("Hide")
                                    .on_click(move |_, window, cx| {
                                        on_collapse(tid, window, cx);
                                    }),
                            )
                        })
                        .when(!is_replying, |el| {
                            el.child(
                                Button::new(ElementId::Name(format!("mc-thread-reply-{tid}").into()))
                                    .ghost()
                                    .xsmall()
                                    .icon(Icon::new(LucideIcon::Reply).xsmall())
                                    .label("Reply")
                                    .on_click(move |_, window, cx| {
                                        on_reply_btn(tid, window, cx);
                                    }),
                            )
                        }),
                ),
        );

    for (idx, c) in thread.comments.iter().enumerate() {
        let md_id = format!("mc-thread-{tid}-c-{idx}-{}", c.id.unwrap_or(0));
        card = card.child(
            v_flex()
                .w_full()
                .gap_1()
                .when(idx > 0, |el| {
                    el.pt_2().border_t_1().border_color(theme.border)
                })
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(theme.foreground)
                                .child(c.author.clone()),
                        )
                        .when_some(c.published_date.clone(), |el, dt| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(dt.chars().take(16).collect::<String>().replace('T', " ")),
                            )
                        }),
                )
                .child(MarkdownView::new(ElementId::Name(md_id.into()), c.content.clone())),
        );
    }

    for reply in attached_ai_replies {
        let comment_id = reply.id.clone();
        let is_collapsed =
            collapsed_ai_comments.contains(&comment_id) || dismissed_ai_ids.contains(&comment_id);
        let is_posting = posting_ids.contains(&comment_id);
        let rev = comment_revisions.get(&comment_id).copied().unwrap_or(0);

        if reply.posted || is_collapsed {
            let on_expand = ai_callbacks.on_expand.clone();
            let expand_id = comment_id.clone();
            let (icon, color, label) = if reply.posted {
                (LucideIcon::CircleCheck, color_green(), "Reply posted to PR")
            } else {
                (LucideIcon::EyeOff, theme.muted_foreground, "Proposed reply dismissed")
            };
            card = card.child(
                h_flex()
                    .w_full()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .text_xs()
                            .text_color(color)
                            .child(Icon::new(icon).xsmall())
                            .child(label),
                    )
                    .when(!reply.posted, |el| {
                        el.child(
                            Button::new(ElementId::Name(
                                format!("mc-inline-reply-expand-{comment_id}").into(),
                            ))
                            .ghost()
                            .xsmall()
                            .label("Expand")
                            .on_click(move |_, window, cx| {
                                on_expand(expand_id.clone(), window, cx);
                            }),
                        )
                    }),
            );
            continue;
        }

        let on_dismiss = ai_callbacks.on_dismiss.clone();
        let on_edit = ai_callbacks.on_edit.clone();
        let on_post = ai_callbacks.on_post.clone();
        let dismiss_id = comment_id.clone();
        let edit_comment = (*reply).clone();
        let post_comment = (*reply).clone();
        let md_id = ElementId::Name(format!("pr-comment-md-{}-{}", reply.id, rev).into());

        card = card.child(
            v_flex()
                .w_full()
                .mt_1()
                .p_2p5()
                .gap_2()
                .rounded(theme.radius)
                .border_1()
                .border_color(color_amber())
                .bg(color_amber_surface())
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
                                .flex_wrap()
                                .child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(4.))
                                        .bg(theme.background)
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(color_amber())
                                        .child("Proposed Reply"),
                                )
                                .child(render_phase_pill(reply.phase.as_deref(), cx))
                                .when_some(
                                    render_critic_status_badge(
                                        reply.status,
                                        reply.thread_id,
                                        true,
                                        Some(comment_id.as_str()),
                                        None,
                                        cx,
                                    ),
                                    |el, badge| el.child(badge),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .child(
                                    Button::new(ElementId::Name(
                                        format!("dismiss-{comment_id}").into(),
                                    ))
                                    .ghost()
                                    .xsmall()
                                    .label("Dismiss")
                                    .disabled(is_posting)
                                    .on_click(move |_, window, cx| {
                                        on_dismiss(dismiss_id.clone(), window, cx);
                                    }),
                                )
                                .child(
                                    Button::new(ElementId::Name(
                                        format!("edit-{comment_id}").into(),
                                    ))
                                    .ghost()
                                    .xsmall()
                                    .icon(Icon::new(LucideIcon::Pencil).xsmall())
                                    .label("Edit")
                                    .disabled(is_posting)
                                    .on_click(move |_, window, cx| {
                                        on_edit(edit_comment.clone(), window, cx);
                                    }),
                                )
                                .child(
                                    Button::new(ElementId::Name(
                                        format!("post-{comment_id}").into(),
                                    ))
                                    .primary()
                                    .xsmall()
                                    .loading(is_posting)
                                    .disabled(is_posting)
                                    .label(if is_posting { "Replying..." } else { "Reply" })
                                    .on_click(move |_, window, cx| {
                                        on_post(post_comment.clone(), window, cx);
                                    }),
                                ),
                        ),
                )
                .child(MarkdownView::new(md_id, reply.comment.clone()).selectable(true)),
        );
    }

    if is_replying {
        card = card.child(
            v_flex()
                .w_full()
                .pt_2()
                .gap_2()
                .border_t_1()
                .border_color(theme.border)
                .child(Textarea::new(reply_input).h(px(64.)))
                .child(
                    h_flex()
                        .w_full()
                        .justify_end()
                        .gap_2()
                        .child(
                            Button::new(ElementId::Name(format!("mc-reply-cancel-{tid}").into()))
                                .ghost()
                                .xsmall()
                                .label("Cancel")
                                .on_click(move |_, window, cx| {
                                    on_cancel(window, cx);
                                }),
                        )
                        .child(
                            Button::new(ElementId::Name(format!("mc-reply-submit-{tid}").into()))
                                .primary()
                                .xsmall()
                                .disabled(!reply_has_text || is_submitting_reply)
                                .label(if is_submitting_reply {
                                    "Replying..."
                                } else {
                                    "Reply"
                                })
                                .on_click(move |_, window, cx| {
                                    on_submit(tid, window, cx);
                                }),
                        ),
                ),
        );
    }

    card.into_any_element()
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
pub fn render_remote_thread_card(
    thread: &ExistingPrCommentThread,
    is_expanded_when_resolved: bool,
    is_replying: bool,
    reply_input: &Entity<TextareaState>,
    is_submitting_reply: bool,
    on_toggle_resolved: Rc<dyn Fn(u64, &mut Window, &mut App)>,
    on_open_reply: Rc<dyn Fn(u64, &mut Window, &mut App)>,
    on_submit_reply: Rc<dyn Fn(u64, &mut Window, &mut App)>,
    on_cancel_reply: Rc<dyn Fn(&mut Window, &mut App)>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme().clone();
    let tid = thread.id;

    if thread.is_resolved && !is_expanded_when_resolved {
        return h_flex()
            .id(ElementId::Name(format!("mc-thread-collapsed-{tid}").into()))
            .w_full()
            .px_3()
            .py_1p5()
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
                    .child(
                        Icon::new(LucideIcon::CircleCheck)
                            .xsmall()
                            .text_color(color_green()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!(
                                "Resolved thread #{tid} ({} comment{})",
                                thread.comments.len(),
                                if thread.comments.len() == 1 { "" } else { "s" }
                            )),
                    ),
            )
            .child(
                Button::new(ElementId::Name(format!("mc-thread-expand-{tid}").into()))
                    .ghost()
                    .xsmall()
                    .label("Show")
                    .on_click(move |_, window, cx| {
                        on_toggle_resolved(tid, window, cx);
                    }),
            )
            .into_any_element();
    }

    let reply_has_text = !reply_input.read(cx).value().trim().is_empty();
    let on_reply_btn = on_open_reply.clone();
    let on_submit = on_submit_reply.clone();
    let on_cancel = on_cancel_reply.clone();
    let on_collapse = on_toggle_resolved.clone();

    let mut card = v_flex()
        .w_full()
        .p_3()
        .gap_2()
        .rounded(theme.radius)
        .border_1()
        .border_color(if thread.is_resolved {
            theme.border
        } else {
            color_blue()
        })
        .bg(theme.background)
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
                        .child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.))
                                .bg(if thread.is_resolved {
                                    color_green_surface()
                                } else {
                                    color_blue_surface()
                                })
                                .text_xs()
                                .font_semibold()
                                .text_color(if thread.is_resolved {
                                    color_green()
                                } else {
                                    color_blue()
                                })
                                .child(if thread.is_resolved {
                                    format!("Resolved · #{tid}")
                                } else {
                                    format!("Thread #{tid}")
                                }),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!(
                                    "{} comment{}",
                                    thread.comments.len(),
                                    if thread.comments.len() == 1 { "" } else { "s" }
                                )),
                        ),
                )
                .child(
                    h_flex()
                        .gap_1()
                        .items_center()
                        .when(thread.is_resolved, |el| {
                            el.child(
                                Button::new(ElementId::Name(format!("mc-thread-hide-{tid}").into()))
                                    .ghost()
                                    .xsmall()
                                    .label("Hide")
                                    .on_click(move |_, window, cx| {
                                        on_collapse(tid, window, cx);
                                    }),
                            )
                        })
                        .when(!is_replying, |el| {
                            el.child(
                                Button::new(ElementId::Name(format!("mc-thread-reply-{tid}").into()))
                                    .ghost()
                                    .xsmall()
                                    .icon(Icon::new(LucideIcon::Reply).xsmall())
                                    .label("Reply")
                                    .on_click(move |_, window, cx| {
                                        on_reply_btn(tid, window, cx);
                                    }),
                            )
                        }),
                ),
        );

    for (idx, c) in thread.comments.iter().enumerate() {
        let md_id = format!("mc-thread-{tid}-c-{idx}-{}", c.id.unwrap_or(0));
        card = card.child(
            v_flex()
                .w_full()
                .gap_1()
                .when(idx > 0, |el| {
                    el.pt_2().border_t_1().border_color(theme.border)
                })
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(theme.foreground)
                                .child(c.author.clone()),
                        )
                        .when_some(c.published_date.clone(), |el, dt| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(dt.chars().take(16).collect::<String>().replace('T', " ")),
                            )
                        }),
                )
                .child(MarkdownView::new(ElementId::Name(md_id.into()), c.content.clone())),
        );
    }

    if is_replying {
        card = card.child(
            v_flex()
                .w_full()
                .pt_2()
                .gap_2()
                .border_t_1()
                .border_color(theme.border)
                .child(Textarea::new(reply_input).h(px(64.)))
                .child(
                    h_flex()
                        .w_full()
                        .justify_end()
                        .gap_2()
                        .child(
                            Button::new(ElementId::Name(format!("mc-reply-cancel-{tid}").into()))
                                .ghost()
                                .xsmall()
                                .label("Cancel")
                                .on_click(move |_, window, cx| {
                                    on_cancel(window, cx);
                                }),
                        )
                        .child(
                            Button::new(ElementId::Name(format!("mc-reply-submit-{tid}").into()))
                                .primary()
                                .xsmall()
                                .disabled(!reply_has_text || is_submitting_reply)
                                .label(if is_submitting_reply {
                                    "Replying..."
                                } else {
                                    "Reply"
                                })
                                .on_click(move |_, window, cx| {
                                    on_submit(tid, window, cx);
                                }),
                        ),
                ),
        );
    }

    card.into_any_element()
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
pub fn render_manual_draft_card(
    draft: &ManualDraftComment,
    phases: &[ReviewPhase],
    is_editing: bool,
    edit_input: &Entity<TextareaState>,
    edit_phase_id: Option<&str>,
    is_posting: bool,
    on_start_edit: Rc<dyn Fn(ManualDraftComment, &mut Window, &mut App)>,
    on_save_edit: Rc<dyn Fn(ManualDraftComment, &mut Window, &mut App)>,
    on_cancel_edit: Rc<dyn Fn(&mut Window, &mut App)>,
    on_set_edit_phase: Rc<dyn Fn(Option<String>, &mut Window, &mut App)>,
    on_change_phase: Rc<dyn Fn(ManualDraftComment, Option<String>, &mut Window, &mut App)>,
    on_delete: Rc<dyn Fn(String, &mut Window, &mut App)>,
    on_post: Rc<dyn Fn(ManualDraftComment, &mut Window, &mut App)>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme().clone();
    let draft_id = draft.id.clone();
    let is_agent_ctx = draft.is_agent_context();

    if !is_agent_ctx && draft.posted {
        return h_flex()
            .w_full()
            .px_3()
            .py_1p5()
            .gap_2()
            .items_center()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .child(
                Icon::new(LucideIcon::CircleCheck)
                    .xsmall()
                    .text_color(color_green()),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(color_green())
                    .child("Posted"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .truncate()
                    .child(draft.body.clone()),
            )
            .into_any_element();
    }

    let draft_for_edit = draft.clone();
    let draft_for_save = draft.clone();
    let draft_for_post = draft.clone();
    let draft_for_phase = draft.clone();
    let id_for_del = draft.id.clone();
    let edit_has_text = !edit_input.read(cx).value().trim().is_empty();
    let accent = if is_agent_ctx {
        color_purple()
    } else {
        color_amber()
    };
    let surface = if is_agent_ctx {
        color_purple_surface()
    } else {
        color_amber_surface()
    };

    let mut card = v_flex()
        .w_full()
        .p_3()
        .gap_2()
        .rounded(theme.radius)
        .border_1()
        .border_color(accent)
        .bg(surface)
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
                        .flex_wrap()
                        .child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.))
                                .bg(theme.background)
                                .text_xs()
                                .font_semibold()
                                .text_color(accent)
                                .when(is_agent_ctx, |el| {
                                    el.child(Icon::new(LucideIcon::Sparkles).xsmall())
                                })
                                .child(if is_agent_ctx {
                                    "Agent Context"
                                } else {
                                    "Draft"
                                }),
                        )
                        .when(is_agent_ctx && !is_editing, |el| {
                            let on_ch = on_change_phase.clone();
                            let d_ch = draft_for_phase.clone();
                            el.child(render_phase_target_dropdown(
                                ElementId::Name(format!("mc-draft-phase-{draft_id}").into()),
                                phases,
                                draft.target_phase_id.as_deref(),
                                None,
                                Rc::new(move |next_phase, window, cx| {
                                    on_ch(d_ch.clone(), next_phase, window, cx);
                                }),
                                cx,
                            ))
                        })
                        .when(draft.start_line.is_some(), |el| {
                            let label = match (draft.start_line, draft.end_line) {
                                (Some(s), Some(e)) if s != e => format!("Lines {s}-{e}"),
                                (Some(s), _) => format!("Line {s}"),
                                _ => String::new(),
                            };
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(label),
                            )
                        }),
                )
                .when(!is_editing, |el| {
                    el.child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(
                                Button::new(ElementId::Name(format!("mc-draft-del-{draft_id}").into()))
                                    .ghost()
                                    .xsmall()
                                    .icon(Icon::new(LucideIcon::Trash).xsmall())
                                    .tooltip(if is_agent_ctx {
                                        "Delete agent note"
                                    } else {
                                        "Delete draft"
                                    })
                                    .on_click(move |_, window, cx| {
                                        on_delete(id_for_del.clone(), window, cx);
                                    }),
                            )
                            .child(
                                Button::new(ElementId::Name(format!("mc-draft-edit-{draft_id}").into()))
                                    .ghost()
                                    .xsmall()
                                    .icon(Icon::new(LucideIcon::Pencil).xsmall())
                                    .label("Edit")
                                    .on_click(move |_, window, cx| {
                                        on_start_edit(draft_for_edit.clone(), window, cx);
                                    }),
                            )
                            .when(!is_agent_ctx, |b_el| {
                                let on_p = on_post.clone();
                                let d_p = draft_for_post.clone();
                                b_el.child(
                                    Button::new(ElementId::Name(format!("mc-draft-post-{draft_id}").into()))
                                        .primary()
                                        .xsmall()
                                        .disabled(is_posting)
                                        .label(if is_posting { "Posting..." } else { "Post" })
                                        .on_click(move |_, window, cx| {
                                            on_p(d_p.clone(), window, cx);
                                        }),
                                )
                            }),
                    )
                }),
        );

    if is_editing {
        card = card
            .when(is_agent_ctx, |el| {
                el.child(
                    h_flex().gap_2().items_center().child(
                        render_phase_target_dropdown(
                            ElementId::Name(format!("mc-draft-edit-phase-{draft_id}").into()),
                            phases,
                            edit_phase_id,
                            Some("Target"),
                            on_set_edit_phase,
                            cx,
                        ),
                    ),
                )
            })
            .child(Textarea::new(edit_input).h(px(64.)))
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new(ElementId::Name(format!("mc-draft-cancel-{draft_id}").into()))
                            .ghost()
                            .xsmall()
                            .label("Cancel")
                            .on_click(move |_, window, cx| {
                                on_cancel_edit(window, cx);
                            }),
                    )
                    .child(
                        Button::new(ElementId::Name(format!("mc-draft-save-{draft_id}").into()))
                            .primary()
                            .xsmall()
                            .disabled(!edit_has_text)
                            .label(if is_agent_ctx { "Save Note" } else { "Save Draft" })
                            .on_click(move |_, window, cx| {
                                on_save_edit(draft_for_save.clone(), window, cx);
                            }),
                    ),
            );
    } else {
        let rev_key = format!(
            "mc-draft-md-{draft_id}-{}",
            draft.updated_at.timestamp_millis()
        );
        card = card.child(MarkdownView::new(
            ElementId::Name(rev_key.into()),
            draft.body.clone(),
        ));
    }

    card.into_any_element()
}

pub fn format_usage_summary(usage: &CopilotUsage) -> String {
    let total_tokens = usage.input_tokens + usage.output_tokens;
    let cost_part = if usage.cost > 0.0 {
        format!(" · ${:.3}", usage.cost)
    } else {
        String::new()
    };
    if usage.cache_read_tokens > 0 {
        format!(
            "{} tok ({} cached){cost_part}",
            format_tok(total_tokens),
            format_tok(usage.cache_read_tokens)
        )
    } else {
        format!("{} tok{cost_part}", format_tok(total_tokens))
    }
}

fn format_tok(n: u64) -> String {
    if n >= 1000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}
