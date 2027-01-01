use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::diff::{
    Diff, DiffAnnotation, DiffHoverHighlight, DiffLinePosition, DiffLineRange, DiffMode, DiffSide,
    DiffState,
};
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, StyledExt as _,
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ElementId, Entity, IntoElement, ParentElement as _, Styled as _, Window,
    div, px,
};

use crate::domain::{
    DiffLineSide, ExistingPrCommentThread, FileReviewStatus, ManualDraftComment, PrChangedFile,
    PrFileDiffContent, PrFlag, PrMetadata, ReviewComment, ReviewCommentType,
};
use crate::ui::components::comment_card::{CommentCardCallbacks, render_comment_card};
use crate::ui::review_window::overview::{
    render_manual_draft_card, render_remote_thread_with_ai_replies,
};
use crate::ui::theme::{
    color_amber, color_amber_surface, color_blue, color_blue_surface, color_green, color_red,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposerAnchor {
    File(String),
    Line {
        file: String,
        side: DiffLineSide,
        start_line: usize,
        end_line: usize,
    },
}

impl ComposerAnchor {
    pub fn file_path(&self) -> &str {
        match self {
            ComposerAnchor::File(f) => f,
            ComposerAnchor::Line { file, .. } => file,
        }
    }

    pub fn side(&self) -> DiffLineSide {
        match self {
            ComposerAnchor::File(_) => DiffLineSide::Modified,
            ComposerAnchor::Line { side, .. } => *side,
        }
    }

    pub fn line_range(&self) -> Option<(usize, usize)> {
        match self {
            ComposerAnchor::File(_) => None,
            ComposerAnchor::Line {
                start_line,
                end_line,
                ..
            } => Some((*start_line, *end_line)),
        }
    }
}

pub fn to_gpui_side(side: DiffLineSide) -> DiffSide {
    match side {
        DiffLineSide::Original => DiffSide::Original,
        DiffLineSide::Modified => DiffSide::Modified,
    }
}

pub fn from_gpui_side(side: DiffSide) -> DiffLineSide {
    match side {
        DiffSide::Original => DiffLineSide::Original,
        DiffSide::Modified => DiffLineSide::Modified,
    }
}

#[allow(clippy::type_complexity)]
pub struct DiffPanelCallbacks {
    pub on_set_diff_mode: Rc<dyn Fn(DiffMode, &mut Window, &mut App)>,
    pub on_prev_file: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_next_file: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_toggle_file_flag: Rc<dyn Fn(String, &mut Window, &mut App)>,
    pub on_toggle_line_flag: Rc<dyn Fn(String, DiffLineSide, usize, &mut Window, &mut App)>,
    pub on_open_file_composer: Rc<dyn Fn(String, &mut Window, &mut App)>,
    pub on_open_line_composer: Rc<dyn Fn(DiffLineRange, &mut Window, &mut App)>,
    pub on_toggle_file_finished: Rc<dyn Fn(String, bool, &mut Window, &mut App)>,
    pub on_save_composer_draft: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_post_composer_comment: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_cancel_composer: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_post_manual_draft: Rc<dyn Fn(ManualDraftComment, &mut Window, &mut App)>,
    pub on_delete_manual_draft: Rc<dyn Fn(String, &mut Window, &mut App)>,
    pub on_start_edit_draft: Rc<dyn Fn(ManualDraftComment, &mut Window, &mut App)>,
    pub on_save_edit_draft: Rc<dyn Fn(ManualDraftComment, &mut Window, &mut App)>,
    pub on_cancel_edit_draft: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_open_reply: Rc<dyn Fn(u64, &mut Window, &mut App)>,
    pub on_submit_reply: Rc<dyn Fn(u64, &mut Window, &mut App)>,
    pub on_cancel_reply: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_toggle_resolved_thread: Rc<dyn Fn(u64, &mut Window, &mut App)>,
    pub ai_comment_callbacks: CommentCardCallbacks,
}

#[derive(Clone)]
enum AnnotationPayload {
    FileBlock,
    LineBlock {
        side: DiffLineSide,
        line: usize,
    },
}

#[allow(clippy::too_many_arguments)]
pub fn render_diff_panel(
    _metadata: &PrMetadata,
    file: &PrChangedFile,
    file_index: usize,
    total_files: usize,
    file_status: FileReviewStatus,
    diff_content: Option<&PrFileDiffContent>,
    diff_loading: bool,
    diff_error: Option<&str>,
    diff_state: &Entity<DiffState>,
    diff_mode: DiffMode,
    selected_range: Option<&DiffLineRange>,
    file_flags: &[&PrFlag],
    file_threads: &[&ExistingPrCommentThread],
    file_manual_drafts: &[&ManualDraftComment],
    file_ai_comments: &[&ReviewComment],
    collapsed_ai_comments: &HashSet<String>,
    dismissed_ai_ids: &HashSet<String>,
    posting_ids: &HashSet<String>,
    comment_revisions: &HashMap<String, u64>,
    expanded_resolved_threads: &HashSet<u64>,
    composer_anchor: Option<&ComposerAnchor>,
    composer_input: &Entity<TextareaState>,
    editing_draft_id: Option<&str>,
    edit_draft_input: &Entity<TextareaState>,
    replying_thread_id: Option<u64>,
    reply_input: &Entity<TextareaState>,
    callbacks: &DiffPanelCallbacks,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let theme = cx.theme().clone();
    let file_path = file.path.clone();
    let is_finished = file_status == FileReviewStatus::Finished;
    let is_stale = file_status == FileReviewStatus::Stale;
    let has_file_flag = file_flags.iter().any(|f| f.line.is_none());

    let on_mode = callbacks.on_set_diff_mode.clone();
    let on_prev = callbacks.on_prev_file.clone();
    let on_next = callbacks.on_next_file.clone();
    let on_flag_file = callbacks.on_toggle_file_flag.clone();
    let on_file_comment = callbacks.on_open_file_composer.clone();
    let on_toggle_fin = callbacks.on_toggle_file_finished.clone();
    let fp_flag = file_path.clone();
    let fp_comment = file_path.clone();
    let fp_fin = file_path.clone();

    let mut panel = v_flex().size_full().min_w_0().min_h_0();

    // File header toolbar
    panel = panel.child(
        h_flex()
            .w_full()
            .px_4()
            .py_2()
            .gap_3()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .items_center()
            .justify_between()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(theme.foreground)
                            .truncate()
                            .child(file.path.clone()),
                    )
                    .when(is_stale, |el| {
                        el.child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.))
                                .bg(color_amber_surface())
                                .text_xs()
                                .font_semibold()
                                .text_color(color_amber())
                                .child("Changed since finished"),
                        )
                    })
                    .when_some(file.additions, |el, a| {
                        el.child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(color_green())
                                .child(format!("+{a}")),
                        )
                    })
                    .when_some(file.deletions, |el, d| {
                        el.child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(color_red())
                                .child(format!("-{d}")),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .flex_shrink_0()
                    .child(
                        ButtonGroup::new("mc-diff-mode-group")
                            .outline()
                            .xsmall()
                            .child(
                                Button::new("mc-diff-mode-unified")
                                    .xsmall()
                                    .label("Unified")
                                    .selected(diff_mode == DiffMode::Unified),
                            )
                            .child(
                                Button::new("mc-diff-mode-split")
                                    .xsmall()
                                    .label("Split")
                                    .selected(diff_mode == DiffMode::Split),
                            )
                            .on_click(move |clicks: &Vec<usize>, window, cx| {
                                if let Some(&ix) = clicks.first() {
                                    let next = if ix == 1 {
                                        DiffMode::Split
                                    } else {
                                        DiffMode::Unified
                                    };
                                    on_mode(next, window, cx);
                                }
                            }),
                    )
                    .child(
                        Button::new("mc-file-prev")
                            .ghost()
                            .xsmall()
                            .disabled(file_index == 0)
                            .icon(Icon::new(LucideIcon::ArrowLeft).xsmall())
                            .tooltip("Previous file")
                            .on_click(move |_, window, cx| {
                                on_prev(window, cx);
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("{}/{}", file_index + 1, total_files.max(1))),
                    )
                    .child(
                        Button::new("mc-file-next")
                            .ghost()
                            .xsmall()
                            .disabled(file_index + 1 >= total_files)
                            .icon(Icon::new(LucideIcon::ArrowRight).xsmall())
                            .tooltip("Next file")
                            .on_click(move |_, window, cx| {
                                on_next(window, cx);
                            }),
                    )
                    .child(
                        Button::new("mc-file-flag")
                            .xsmall()
                            .when(has_file_flag, |b| b.warning())
                            .when(!has_file_flag, |b| b.ghost())
                            .icon(Icon::new(LucideIcon::Flag).xsmall())
                            .label(if has_file_flag { "Flagged" } else { "Flag" })
                            .on_click(move |_, window, cx| {
                                on_flag_file(fp_flag.clone(), window, cx);
                            }),
                    )
                    .child(
                        Button::new("mc-file-comment")
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(LucideIcon::MessageSquare).xsmall())
                            .label("Comment")
                            .on_click(move |_, window, cx| {
                                on_file_comment(fp_comment.clone(), window, cx);
                            }),
                    )
                    .child(
                        Button::new("mc-file-finished")
                            .xsmall()
                            .when(is_finished, |b| b.primary())
                            .when(!is_finished, |b| b.outline())
                            .icon(Icon::new(LucideIcon::CircleCheck).xsmall())
                            .label(if is_finished {
                                "Finished"
                            } else {
                                "Mark Finished"
                            })
                            .on_click(move |_, window, cx| {
                                on_toggle_fin(fp_fin.clone(), !is_finished, window, cx);
                            }),
                    ),
            ),
    );

    // Contextual selection bar
    if let Some(range) = selected_range
        && range.path().as_ref() == file.path.as_str()
    {
        let side = from_gpui_side(range.side());
        let start = range.start().min(range.end());
        let end = range.start().max(range.end());
        let side_label = match side {
            DiffLineSide::Original => "deleted",
            DiffLineSide::Modified => "modified",
        };
        let label = if start == end {
            format!("Line {start} ({side_label})")
        } else {
            format!("Lines {start}–{end} ({side_label})")
        };
        let is_flagged = file_flags
            .iter()
            .any(|f| f.side == Some(side) && f.line == Some(end));
        let on_comment_sel = callbacks.on_open_line_composer.clone();
        let on_flag_sel = callbacks.on_toggle_line_flag.clone();
        let range_clone = range.clone();
        let fp_sel = file.path.clone();

        panel = panel.child(
            h_flex()
                .w_full()
                .px_4()
                .py_1p5()
                .gap_2()
                .items_center()
                .justify_between()
                .bg(color_blue_surface())
                .border_b_1()
                .border_color(color_blue())
                .child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(color_blue())
                        .child(format!("Selected: {label}")),
                )
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(
                            Button::new("mc-sel-flag")
                                .xsmall()
                                .when(is_flagged, |b| b.warning())
                                .when(!is_flagged, |b| b.ghost())
                                .icon(Icon::new(LucideIcon::Flag).xsmall())
                                .label(if is_flagged { "Unflag Line" } else { "Flag Line" })
                                .on_click(move |_, window, cx| {
                                    on_flag_sel(fp_sel.clone(), side, end, window, cx);
                                }),
                        )
                        .child(
                            Button::new("mc-sel-comment")
                                .primary()
                                .xsmall()
                                .icon(Icon::new(LucideIcon::Plus).xsmall())
                                .label("Add Comment")
                                .on_click(move |_, window, cx| {
                                    on_comment_sel(range_clone.clone(), window, cx);
                                }),
                        ),
                ),
        );
    }

    // Loading / Error / Binary states
    if diff_loading {
        return panel
            .child(
                h_flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(Spinner::new().small())
                    .child(format!("Loading diff for {}...", file.path)),
            )
            .into_any_element();
    }

    if let Some(err) = diff_error {
        return panel
            .child(
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p_6()
                    .text_sm()
                    .text_color(color_red())
                    .child(format!("Failed to load diff: {err}")),
            )
            .into_any_element();
    }

    if diff_content.is_some_and(|c| c.is_binary) || file.is_binary {
        return panel
            .child(
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p_6()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("Binary file diff cannot be displayed inline."),
            )
            .into_any_element();
    }

    // Compute outdated line-anchored flags/drafts (line > loaded file line count)
    let orig_len = diff_content.map(|c| c.original_lines.len()).unwrap_or(0);
    let mod_len = diff_content.map(|c| c.modified_lines.len()).unwrap_or(0);
    let is_outdated_line = |side: DiffLineSide, line: usize| -> bool {
        let max_len = match side {
            DiffLineSide::Original => orig_len,
            DiffLineSide::Modified => mod_len,
        };
        max_len > 0 && line > max_len
    };

    let outdated_flags: Vec<&PrFlag> = file_flags
        .iter()
        .copied()
        .filter(|f| {
            if let (Some(side), Some(line)) = (f.side, f.line) {
                is_outdated_line(side, line)
            } else {
                false
            }
        })
        .collect();
    let outdated_drafts: Vec<&ManualDraftComment> = file_manual_drafts
        .iter()
        .copied()
        .filter(|d| {
            if let Some(line) = d.end_line.or(d.start_line) {
                is_outdated_line(d.side, line)
            } else {
                false
            }
        })
        .collect();
    let matched_thread_ai_ids: HashSet<String> = file_ai_comments
        .iter()
        .filter_map(|c| {
            let tid = c.thread_id?;
            file_threads.iter().any(|t| t.id == tid).then(|| c.id.clone())
        })
        .collect();

    let outdated_ai_comments: Vec<&ReviewComment> = file_ai_comments
        .iter()
        .copied()
        .filter(|c| {
            !matched_thread_ai_ids.contains(&c.id)
                && c.comment_type == ReviewCommentType::Line
                && c.line
                    .is_some_and(|line| is_outdated_line(DiffLineSide::Modified, line))
        })
        .collect();
    let outdated_threads: Vec<&ExistingPrCommentThread> = file_threads
        .iter()
        .copied()
        .filter(|t| {
            t.comment_type == ReviewCommentType::Line
                && t.line_range
                    .as_ref()
                    .and_then(|lr| lr.end_line.or(lr.start_line).map(|l| (lr.side, l)))
                    .is_some_and(|(side, line)| is_outdated_line(side, line))
        })
        .collect();

    if !outdated_flags.is_empty()
        || !outdated_drafts.is_empty()
        || !outdated_ai_comments.is_empty()
        || !outdated_threads.is_empty()
    {
        let on_unflag_out = callbacks.on_toggle_line_flag.clone();
        let mut summary_parts = Vec::new();
        if !outdated_flags.is_empty() {
            summary_parts.push(format!(
                "{} flag{}",
                outdated_flags.len(),
                if outdated_flags.len() == 1 { "" } else { "s" }
            ));
        }
        if !outdated_drafts.is_empty() {
            summary_parts.push(format!(
                "{} draft{}",
                outdated_drafts.len(),
                if outdated_drafts.len() == 1 { "" } else { "s" }
            ));
        }
        if !outdated_ai_comments.is_empty() {
            summary_parts.push(format!(
                "{} AI comment{}",
                outdated_ai_comments.len(),
                if outdated_ai_comments.len() == 1 {
                    ""
                } else {
                    "s"
                }
            ));
        }
        if !outdated_threads.is_empty() {
            summary_parts.push(format!(
                "{} thread{}",
                outdated_threads.len(),
                if outdated_threads.len() == 1 { "" } else { "s" }
            ));
        }
        let summary_text = format!(
            "Outdated annotations on removed/shifted lines ({})",
            summary_parts.join(", ")
        );
        panel = panel.child(
            v_flex()
                .w_full()
                .px_4()
                .py_2()
                .gap_1p5()
                .bg(color_amber_surface())
                .border_b_1()
                .border_color(color_amber())
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .text_xs()
                        .font_semibold()
                        .text_color(color_amber())
                        .child(Icon::new(LucideIcon::TriangleAlert).xsmall())
                        .child(summary_text),
                )
                .children(outdated_flags.iter().filter_map(|f| {
                    let (side, line) = (f.side?, f.line?);
                    let on_u = on_unflag_out.clone();
                    let fp = f.file_path.clone();
                    Some(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .text_xs()
                            .child(format!("Flag on line {line} (outdated)"))
                            .child(
                                Button::new(ElementId::Name(format!("mc-out-flag-{}", f.id).into()))
                                    .ghost()
                                    .xsmall()
                                    .label("Unflag")
                                    .on_click(move |_, window, cx| {
                                        on_u(fp.clone(), side, line, window, cx);
                                    }),
                            ),
                    )
                }))
                .children(outdated_threads.iter().map(|t| {
                    let attached: Vec<&ReviewComment> = file_ai_comments
                        .iter()
                        .copied()
                        .filter(|c| c.thread_id == Some(t.id))
                        .collect();
                    render_remote_thread_with_ai_replies(
                        t,
                        &attached,
                        collapsed_ai_comments,
                        dismissed_ai_ids,
                        posting_ids,
                        comment_revisions,
                        &callbacks.ai_comment_callbacks,
                        expanded_resolved_threads.contains(&t.id),
                        replying_thread_id == Some(t.id),
                        reply_input,
                        posting_ids.contains(&format!("reply-{}", t.id)),
                        callbacks.on_toggle_resolved_thread.clone(),
                        callbacks.on_open_reply.clone(),
                        callbacks.on_submit_reply.clone(),
                        callbacks.on_cancel_reply.clone(),
                        cx,
                    )
                }))
                .children(outdated_ai_comments.iter().map(|c| {
                    let rev = comment_revisions.get(&c.id).copied().unwrap_or(0);
                    render_comment_card(
                        c,
                        None,
                        rev,
                        collapsed_ai_comments.contains(&c.id),
                        dismissed_ai_ids.contains(&c.id),
                        posting_ids.contains(&c.id),
                        &callbacks.ai_comment_callbacks,
                        window,
                        cx,
                    )
                }))
                .children(outdated_drafts.iter().map(|d| {
                    render_manual_draft_card(
                        d,
                        editing_draft_id == Some(d.id.as_str()),
                        edit_draft_input,
                        posting_ids.contains(&d.id),
                        callbacks.on_start_edit_draft.clone(),
                        callbacks.on_save_edit_draft.clone(),
                        callbacks.on_cancel_edit_draft.clone(),
                        callbacks.on_delete_manual_draft.clone(),
                        callbacks.on_post_manual_draft.clone(),
                        cx,
                    )
                })),
        );
    }

    // Collect annotations grouped by anchor (File vs (DiffLineSide, line))
    let mut has_file_block = has_file_flag
        || composer_anchor.is_some_and(|a| matches!(a, ComposerAnchor::File(f) if f == &file.path));
    if !has_file_block {
        has_file_block = file_threads
            .iter()
            .any(|t| t.comment_type == ReviewCommentType::File)
            || file_manual_drafts
                .iter()
                .any(|d| d.comment_type == ReviewCommentType::File)
            || file_ai_comments
                .iter()
                .any(|c| c.comment_type == ReviewCommentType::File);
    }

    let mut line_keys: Vec<(DiffLineSide, usize)> = Vec::new();
    let mut push_line_key = |side: DiffLineSide, line: usize| {
        if !is_outdated_line(side, line) && !line_keys.contains(&(side, line)) {
            line_keys.push((side, line));
        }
    };

    for f in file_flags {
        if let (Some(side), Some(line)) = (f.side, f.line) {
            push_line_key(side, line);
        }
    }
    for t in file_threads {
        if t.comment_type == ReviewCommentType::Line
            && let Some(ref lr) = t.line_range
            && let Some(line) = lr.end_line.or(lr.start_line)
        {
            push_line_key(lr.side, line);
        }
    }
    for d in file_manual_drafts {
        if d.comment_type == ReviewCommentType::Line
            && let Some(line) = d.end_line.or(d.start_line)
        {
            push_line_key(d.side, line);
        }
    }
    for c in file_ai_comments {
        if matched_thread_ai_ids.contains(&c.id) {
            continue;
        }
        if c.comment_type == ReviewCommentType::Line
            && let Some(line) = c.line
        {
            push_line_key(DiffLineSide::Modified, line);
        }
    }
    if let Some(ComposerAnchor::Line {
        file: f,
        side,
        end_line,
        ..
    }) = composer_anchor
        && f == &file.path
    {
        push_line_key(*side, *end_line);
    }

    let mut annotations: Vec<DiffAnnotation> = Vec::new();
    let mut payloads: HashMap<String, AnnotationPayload> = HashMap::new();

    if has_file_block {
        let id = format!("mc-ann-file-{}", file.path);
        annotations.push(DiffAnnotation::file(
            ElementId::Name(id.clone().into()),
            file.path.clone(),
        ));
        payloads.insert(id, AnnotationPayload::FileBlock);
    }

    for (side, line) in line_keys {
        let side_str = match side {
            DiffLineSide::Original => "orig",
            DiffLineSide::Modified => "mod",
        };
        let id = format!("mc-ann-line-{}-{side_str}-{line}", file.path);
        let pos = DiffLinePosition::new(file.path.clone(), to_gpui_side(side), line);
        annotations.push(DiffAnnotation::line(
            ElementId::Name(id.clone().into()),
            pos,
        ));
        payloads.insert(id, AnnotationPayload::LineBlock { side, line });
    }

    // Clone data needed inside `render_annotation` closure
    let file_flags_owned: Vec<PrFlag> = file_flags.iter().map(|f| (*f).clone()).collect();
    let file_threads_owned: Vec<ExistingPrCommentThread> =
        file_threads.iter().map(|t| (*t).clone()).collect();
    let file_drafts_owned: Vec<ManualDraftComment> =
        file_manual_drafts.iter().map(|d| (*d).clone()).collect();
    let file_ai_owned: Vec<ReviewComment> = file_ai_comments.iter().map(|c| (*c).clone()).collect();
    let matched_thread_ai_ids_owned = matched_thread_ai_ids.clone();
    let collapsed_ai_owned = collapsed_ai_comments.clone();
    let dismissed_ai_owned = dismissed_ai_ids.clone();
    let posting_owned = posting_ids.clone();
    let revisions_owned = comment_revisions.clone();
    let expanded_resolved_owned = expanded_resolved_threads.clone();
    let composer_anchor_owned = composer_anchor.cloned();
    let composer_input_owned = composer_input.clone();
    let editing_draft_owned = editing_draft_id.map(ToString::to_string);
    let edit_input_owned = edit_draft_input.clone();
    let replying_tid_owned = replying_thread_id;
    let reply_input_owned = reply_input.clone();
    let callbacks_for_ann = Rc::new(AnnCallbacks {
        on_toggle_file_flag: callbacks.on_toggle_file_flag.clone(),
        on_toggle_line_flag: callbacks.on_toggle_line_flag.clone(),
        on_save_composer_draft: callbacks.on_save_composer_draft.clone(),
        on_post_composer_comment: callbacks.on_post_composer_comment.clone(),
        on_cancel_composer: callbacks.on_cancel_composer.clone(),
        on_post_manual_draft: callbacks.on_post_manual_draft.clone(),
        on_delete_manual_draft: callbacks.on_delete_manual_draft.clone(),
        on_start_edit_draft: callbacks.on_start_edit_draft.clone(),
        on_save_edit_draft: callbacks.on_save_edit_draft.clone(),
        on_cancel_edit_draft: callbacks.on_cancel_edit_draft.clone(),
        on_open_reply: callbacks.on_open_reply.clone(),
        on_submit_reply: callbacks.on_submit_reply.clone(),
        on_cancel_reply: callbacks.on_cancel_reply.clone(),
        on_toggle_resolved_thread: callbacks.on_toggle_resolved_thread.clone(),
        ai_comment_callbacks: callbacks.ai_comment_callbacks.clone(),
    });
    let on_add_ann = callbacks.on_open_line_composer.clone();
    let fp_for_ann = file.path.clone();

    let diff_el = Diff::new(diff_state)
        .header_visible(false)
        .syntax_highlight(true)
        .hover_highlight(DiffHoverHighlight::Both)
        .on_add_annotation(move |range, window, cx| {
            on_add_ann(range.clone(), window, cx);
        })
        .annotations(annotations)
        .render_annotation(move |ann, window, cx| {
            let key = format!("{}", ann.id());
            let Some(payload) = payloads.get(&key) else {
                return div().into_any_element();
            };
            let theme = cx.theme().clone();
            let mut block = v_flex()
                .w_full()
                .p_2p5()
                .gap_2()
                .bg(theme.sidebar)
                .border_y_1()
                .border_color(theme.border);

            match payload {
                AnnotationPayload::FileBlock => {
                    if file_flags_owned.iter().any(|f| f.line.is_none()) {
                        let on_uf = callbacks_for_ann.on_toggle_file_flag.clone();
                        let fp = fp_for_ann.clone();
                        block = block.child(
                            h_flex()
                                .w_full()
                                .px_2p5()
                                .py_1()
                                .items_center()
                                .justify_between()
                                .rounded(theme.radius)
                                .bg(color_amber_surface())
                                .border_1()
                                .border_color(color_amber())
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(color_amber())
                                        .child(Icon::new(LucideIcon::Flag).xsmall())
                                        .child("File flagged for later"),
                                )
                                .child(
                                    Button::new("mc-file-unflag-inline")
                                        .ghost()
                                        .xsmall()
                                        .label("Unflag")
                                        .on_click(move |_, window, cx| {
                                            on_uf(fp.clone(), window, cx);
                                        }),
                                ),
                        );
                    }
                    for t in file_threads_owned
                        .iter()
                        .filter(|t| t.comment_type == ReviewCommentType::File)
                    {
                        let attached: Vec<&ReviewComment> = file_ai_owned
                            .iter()
                            .filter(|c| c.thread_id == Some(t.id))
                            .collect();
                        block = block.child(render_remote_thread_with_ai_replies(
                            t,
                            &attached,
                            &collapsed_ai_owned,
                            &dismissed_ai_owned,
                            &posting_owned,
                            &revisions_owned,
                            &callbacks_for_ann.ai_comment_callbacks,
                            expanded_resolved_owned.contains(&t.id),
                            replying_tid_owned == Some(t.id),
                            &reply_input_owned,
                            posting_owned.contains(&format!("reply-{}", t.id)),
                            callbacks_for_ann.on_toggle_resolved_thread.clone(),
                            callbacks_for_ann.on_open_reply.clone(),
                            callbacks_for_ann.on_submit_reply.clone(),
                            callbacks_for_ann.on_cancel_reply.clone(),
                            cx,
                        ));
                    }
                    for c in file_ai_owned.iter().filter(|c| {
                        c.comment_type == ReviewCommentType::File
                            && !matched_thread_ai_ids_owned.contains(&c.id)
                    }) {
                        let rev = revisions_owned.get(&c.id).copied().unwrap_or(0);
                        block = block.child(render_comment_card(
                            c,
                            None,
                            rev,
                            collapsed_ai_owned.contains(&c.id),
                            dismissed_ai_owned.contains(&c.id),
                            posting_owned.contains(&c.id),
                            &callbacks_for_ann.ai_comment_callbacks,
                            window,
                            cx,
                        ));
                    }
                    for d in file_drafts_owned
                        .iter()
                        .filter(|d| d.comment_type == ReviewCommentType::File)
                    {
                        block = block.child(render_manual_draft_card(
                            d,
                            editing_draft_owned.as_deref() == Some(d.id.as_str()),
                            &edit_input_owned,
                            posting_owned.contains(&d.id),
                            callbacks_for_ann.on_start_edit_draft.clone(),
                            callbacks_for_ann.on_save_edit_draft.clone(),
                            callbacks_for_ann.on_cancel_edit_draft.clone(),
                            callbacks_for_ann.on_delete_manual_draft.clone(),
                            callbacks_for_ann.on_post_manual_draft.clone(),
                            cx,
                        ));
                    }
                    if matches!(composer_anchor_owned, Some(ComposerAnchor::File(ref f)) if f == &fp_for_ann)
                    {
                        block = block.child(render_inline_composer(
                            "File comment (no attribution footer)",
                            &composer_input_owned,
                            posting_owned.contains("inline-composer"),
                            None,
                            callbacks_for_ann.on_save_composer_draft.clone(),
                            callbacks_for_ann.on_post_composer_comment.clone(),
                            callbacks_for_ann.on_cancel_composer.clone(),
                            cx,
                        ));
                    }
                }
                AnnotationPayload::LineBlock { side, line } => {
                    let (side, line) = (*side, *line);
                    if file_flags_owned
                        .iter()
                        .any(|f| f.side == Some(side) && f.line == Some(line))
                    {
                        let on_uf = callbacks_for_ann.on_toggle_line_flag.clone();
                        let fp = fp_for_ann.clone();
                        block = block.child(
                            h_flex()
                                .w_full()
                                .px_2p5()
                                .py_1()
                                .items_center()
                                .justify_between()
                                .rounded(theme.radius)
                                .bg(color_amber_surface())
                                .border_1()
                                .border_color(color_amber())
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(color_amber())
                                        .child(Icon::new(LucideIcon::Flag).xsmall())
                                        .child(format!("Flagged for later · Line {line}")),
                                )
                                .child(
                                    Button::new(ElementId::Name(
                                        format!("mc-line-unflag-{line}").into(),
                                    ))
                                    .ghost()
                                    .xsmall()
                                    .label("Unflag")
                                    .on_click(move |_, window, cx| {
                                        on_uf(fp.clone(), side, line, window, cx);
                                    }),
                                ),
                        );
                    }
                    for t in file_threads_owned.iter().filter(|t| {
                        t.comment_type == ReviewCommentType::Line
                            && t.line_range.as_ref().is_some_and(|lr| {
                                lr.side == side && lr.end_line.or(lr.start_line) == Some(line)
                            })
                    }) {
                        let attached: Vec<&ReviewComment> = file_ai_owned
                            .iter()
                            .filter(|c| c.thread_id == Some(t.id))
                            .collect();
                        block = block.child(render_remote_thread_with_ai_replies(
                            t,
                            &attached,
                            &collapsed_ai_owned,
                            &dismissed_ai_owned,
                            &posting_owned,
                            &revisions_owned,
                            &callbacks_for_ann.ai_comment_callbacks,
                            expanded_resolved_owned.contains(&t.id),
                            replying_tid_owned == Some(t.id),
                            &reply_input_owned,
                            posting_owned.contains(&format!("reply-{}", t.id)),
                            callbacks_for_ann.on_toggle_resolved_thread.clone(),
                            callbacks_for_ann.on_open_reply.clone(),
                            callbacks_for_ann.on_submit_reply.clone(),
                            callbacks_for_ann.on_cancel_reply.clone(),
                            cx,
                        ));
                    }
                    for c in file_ai_owned.iter().filter(|c| {
                        side == DiffLineSide::Modified
                            && c.comment_type == ReviewCommentType::Line
                            && c.line == Some(line)
                            && !matched_thread_ai_ids_owned.contains(&c.id)
                    }) {
                        let rev = revisions_owned.get(&c.id).copied().unwrap_or(0);
                        block = block.child(render_comment_card(
                            c,
                            None,
                            rev,
                            collapsed_ai_owned.contains(&c.id),
                            dismissed_ai_owned.contains(&c.id),
                            posting_owned.contains(&c.id),
                            &callbacks_for_ann.ai_comment_callbacks,
                            window,
                            cx,
                        ));
                    }
                    for d in file_drafts_owned.iter().filter(|d| {
                        d.comment_type == ReviewCommentType::Line
                            && d.side == side
                            && d.end_line.or(d.start_line) == Some(line)
                    }) {
                        block = block.child(render_manual_draft_card(
                            d,
                            editing_draft_owned.as_deref() == Some(d.id.as_str()),
                            &edit_input_owned,
                            posting_owned.contains(&d.id),
                            callbacks_for_ann.on_start_edit_draft.clone(),
                            callbacks_for_ann.on_save_edit_draft.clone(),
                            callbacks_for_ann.on_cancel_edit_draft.clone(),
                            callbacks_for_ann.on_delete_manual_draft.clone(),
                            callbacks_for_ann.on_post_manual_draft.clone(),
                            cx,
                        ));
                    }
                    if let Some(ComposerAnchor::Line {
                        file: ref af,
                        side: aside,
                        start_line,
                        end_line,
                    }) = composer_anchor_owned
                        && af == &fp_for_ann
                        && aside == side
                        && end_line == line
                    {
                        let title = if start_line != end_line {
                            format!("Comment on lines {start_line}–{end_line} (no attribution footer)")
                        } else {
                            format!("Comment on line {end_line} (no attribution footer)")
                        };
                        let fp_flag = fp_for_ann.clone();
                        let on_flag_toggle = callbacks_for_ann.on_toggle_line_flag.clone();
                        let is_flagged = file_flags_owned
                            .iter()
                            .any(|f| f.side == Some(side) && f.line == Some(line));
                        block = block.child(render_inline_composer(
                            &title,
                            &composer_input_owned,
                            posting_owned.contains("inline-composer"),
                            Some((
                                is_flagged,
                                Rc::new(move |window, cx| {
                                    on_flag_toggle(fp_flag.clone(), side, line, window, cx);
                                }),
                            )),
                            callbacks_for_ann.on_save_composer_draft.clone(),
                            callbacks_for_ann.on_post_composer_comment.clone(),
                            callbacks_for_ann.on_cancel_composer.clone(),
                            cx,
                        ));
                    }
                }
            }

            block.into_any_element()
        });

    panel
        .child(div().flex_1().min_h_0().min_w_0().child(diff_el))
        .into_any_element()
}

#[allow(clippy::type_complexity)]
struct AnnCallbacks {
    on_toggle_file_flag: Rc<dyn Fn(String, &mut Window, &mut App)>,
    on_toggle_line_flag: Rc<dyn Fn(String, DiffLineSide, usize, &mut Window, &mut App)>,
    on_save_composer_draft: Rc<dyn Fn(&mut Window, &mut App)>,
    on_post_composer_comment: Rc<dyn Fn(&mut Window, &mut App)>,
    on_cancel_composer: Rc<dyn Fn(&mut Window, &mut App)>,
    on_post_manual_draft: Rc<dyn Fn(ManualDraftComment, &mut Window, &mut App)>,
    on_delete_manual_draft: Rc<dyn Fn(String, &mut Window, &mut App)>,
    on_start_edit_draft: Rc<dyn Fn(ManualDraftComment, &mut Window, &mut App)>,
    on_save_edit_draft: Rc<dyn Fn(ManualDraftComment, &mut Window, &mut App)>,
    on_cancel_edit_draft: Rc<dyn Fn(&mut Window, &mut App)>,
    on_open_reply: Rc<dyn Fn(u64, &mut Window, &mut App)>,
    on_submit_reply: Rc<dyn Fn(u64, &mut Window, &mut App)>,
    on_cancel_reply: Rc<dyn Fn(&mut Window, &mut App)>,
    on_toggle_resolved_thread: Rc<dyn Fn(u64, &mut Window, &mut App)>,
    ai_comment_callbacks: CommentCardCallbacks,
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn render_inline_composer(
    header: &str,
    input: &Entity<TextareaState>,
    is_posting: bool,
    flag_toggle: Option<(bool, Rc<dyn Fn(&mut Window, &mut App)>)>,
    on_save_draft: Rc<dyn Fn(&mut Window, &mut App)>,
    on_post: Rc<dyn Fn(&mut Window, &mut App)>,
    on_cancel: Rc<dyn Fn(&mut Window, &mut App)>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme().clone();
    let has_text = !input.read(cx).value().trim().is_empty();

    v_flex()
        .w_full()
        .p_3()
        .gap_2()
        .rounded(theme.radius)
        .border_1()
        .border_color(color_blue())
        .bg(theme.background)
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(color_blue())
                        .child(header.to_string()),
                )
                .when_some(flag_toggle, |el, (is_flagged, on_flag)| {
                    el.child(
                        Button::new("mc-comp-flag")
                            .xsmall()
                            .when(is_flagged, |b| b.warning())
                            .when(!is_flagged, |b| b.ghost())
                            .icon(Icon::new(LucideIcon::Flag).xsmall())
                            .label(if is_flagged { "Unflag" } else { "Flag" })
                            .on_click(move |_, window, cx| {
                                on_flag(window, cx);
                            }),
                    )
                }),
        )
        .child(Textarea::new(input).h(px(72.)))
        .child(
            h_flex()
                .w_full()
                .justify_end()
                .gap_2()
                .child(
                    Button::new("mc-comp-cancel")
                        .ghost()
                        .xsmall()
                        .label("Cancel")
                        .on_click(move |_, window, cx| {
                            on_cancel(window, cx);
                        }),
                )
                .child(
                    Button::new("mc-comp-save")
                        .outline()
                        .xsmall()
                        .disabled(!has_text || is_posting)
                        .label("Save Draft")
                        .on_click(move |_, window, cx| {
                            on_save_draft(window, cx);
                        }),
                )
                .child(
                    Button::new("mc-comp-post")
                        .primary()
                        .xsmall()
                        .disabled(!has_text || is_posting)
                        .label(if is_posting {
                            "Posting..."
                        } else {
                            "Post Comment"
                        })
                        .on_click(move |_, window, cx| {
                            on_post(window, cx);
                        }),
                ),
        )
        .into_any_element()
}
