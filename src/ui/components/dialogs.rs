use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::scroll::{ScrollableElement as _, ScrollbarAxis};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _,
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, ElementId, Entity, Focusable as _,
    InteractiveElement as _, IntoElement, ListHorizontalSizingBehavior, ParentElement as _, Render,
    ScrollStrategy, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    UniformListScrollHandle, Window, div, hsla, px, uniform_list,
};

use crate::backend::ReviewBackend;
use crate::domain::{
    CodeContextLine, CommentLocationOverride, CommentPostEdit, PrKey, PrMetadata, ReviewComment,
    ReviewCommentStatus, ReviewFileContent, build_code_context_from_lines,
};
use crate::infrastructure::runtime::spawn_tokio;
use crate::ui::components::comment_card::{format_file_line, truncate_middle_path};
use crate::ui::settings_window::SettingsTab;
use crate::ui::theme::{
    code_snippet_bg, color_amber, color_blue, color_blue_surface, target_line_bg,
    target_line_border,
};
use crate::ui::window_manager::WindowManager;

const EDIT_FILE_ROW_HEIGHT_PX: f32 = 22.0;

enum EditFileLoadState {
    Loading,
    Loaded(ReviewFileContent),
    Unavailable,
}

pub struct EditCommentDialogView {
    pr_key: PrKey,
    #[allow(dead_code)]
    commit_sha: String,
    comment: ReviewComment,
    thread_url: Option<String>,
    backend: Arc<dyn ReviewBackend>,
    can_edit_location: bool,
    is_reply: bool,
    textarea_state: Entity<TextareaState>,
    line_input_state: Option<Entity<InputState>>,
    detached_to_general: bool,
    selected_line: Option<usize>,
    line_input_error: Option<String>,
    syncing_line_input: bool,
    file_state: EditFileLoadState,
    scroll_handle: UniformListScrollHandle,
    load_gen: u64,
    initial_focus_done: bool,
    _subscriptions: Vec<Subscription>,
}

impl EditCommentDialogView {
    #[allow(clippy::too_many_arguments)]
    fn new(
        pr_key: PrKey,
        commit_sha: String,
        comment: ReviewComment,
        thread_url: Option<String>,
        backend: Arc<dyn ReviewBackend>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let can_edit_location = comment.can_edit_location();
        let is_reply = comment.status == Some(ReviewCommentStatus::Reply);
        let initial_text = comment.comment.clone();
        let textarea_state = cx.new(|cx| {
            let mut state = TextareaState::new(window, cx);
            state.set_value(initial_text, window, cx);
            state
        });

        let mut subscriptions = Vec::new();
        let ta_sub = cx.subscribe_in(&textarea_state, window, |_this, _entity, event, window, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
                window.refresh();
            }
        });
        subscriptions.push(ta_sub);

        let selected_line = comment.line.filter(|&l| l > 0);
        let line_input_state = if can_edit_location {
            let initial_line_str = selected_line.map(|l| l.to_string()).unwrap_or_default();
            let input = cx.new(|cx| {
                let mut state = InputState::new(window, cx);
                state.set_value(initial_line_str, window, cx);
                state
            });
            let line_sub = cx.subscribe_in(&input, window, |this, entity, event, window, cx| {
                match event {
                    InputEvent::Change => {
                        if this.syncing_line_input {
                            return;
                        }
                        let raw = entity.read(cx).value().to_string();
                        this.apply_line_input_text(&raw, false, window, cx);
                    }
                    InputEvent::PressEnter { .. } => {
                        let raw = entity.read(cx).value().to_string();
                        this.apply_line_input_text(&raw, true, window, cx);
                    }
                    _ => {}
                }
            });
            subscriptions.push(line_sub);
            Some(input)
        } else {
            None
        };

        let mut view = Self {
            pr_key,
            commit_sha,
            comment,
            thread_url,
            backend,
            can_edit_location,
            is_reply,
            textarea_state,
            line_input_state,
            detached_to_general: false,
            selected_line,
            line_input_error: None,
            syncing_line_input: false,
            file_state: EditFileLoadState::Loading,
            scroll_handle: UniformListScrollHandle::new(),
            load_gen: 0,
            initial_focus_done: false,
            _subscriptions: subscriptions,
        };

        if view.can_edit_location {
            view.load_file_content(window, cx);
        }

        view
    }

    fn load_file_content(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(file_path) = self.comment.file.clone() else {
            self.file_state = EditFileLoadState::Unavailable;
            return;
        };

        self.load_gen = self.load_gen.wrapping_add(1);
        let req_gen = self.load_gen;
        let pr_key = self.pr_key.clone();
        let backend = self.backend.clone();
        let entity = cx.entity().clone();

        window
            .spawn(cx, async move |cx| {
                let res = spawn_tokio(async move {
                    backend.get_review_file_content(&pr_key, &file_path).await
                })
                .await;
                let _ = cx.update(|window, cx| {
                    entity.update(cx, |this, cx| {
                        if this.load_gen != req_gen {
                            return;
                        }
                        match res {
                            Ok(Some(content)) if !content.lines.is_empty() => {
                                let total = content.lines.len();
                                if let Some(ln) = this.selected_line
                                    && ln > total
                                {
                                    this.line_input_error = Some(format!("Line must be 1–{total}"));
                                }
                                this.file_state = EditFileLoadState::Loaded(content);
                                this.scroll_to_selected_line();
                            }
                            _ => {
                                this.file_state = EditFileLoadState::Unavailable;
                            }
                        }
                        cx.notify();
                        window.refresh();
                    });
                });
            })
            .detach();
    }

    fn loaded_line_count(&self) -> Option<usize> {
        match &self.file_state {
            EditFileLoadState::Loaded(file) => Some(file.lines.len()),
            _ => None,
        }
    }

    fn original_line(&self) -> Option<usize> {
        self.comment.line.filter(|&l| l > 0)
    }

    fn scroll_to_selected_line(&self) {
        if let (EditFileLoadState::Loaded(file), Some(ln)) = (&self.file_state, self.selected_line)
            && ln > 0
            && ln <= file.lines.len()
        {
            self.scroll_handle
                .scroll_to_item(ln - 1, ScrollStrategy::Center);
        }
    }

    fn sync_line_input(&mut self, line: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ref input) = self.line_input_state {
            let text = line.to_string();
            if input.read(cx).value().as_ref() != text {
                self.syncing_line_input = true;
                input.update(cx, |state, cx| {
                    state.set_value(text, window, cx);
                });
                self.syncing_line_input = false;
            }
        }
    }

    fn select_line(
        &mut self,
        line: usize,
        scroll: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let clamped = match self.loaded_line_count() {
            Some(total) if total > 0 => line.clamp(1, total),
            _ => line.max(1),
        };
        self.selected_line = Some(clamped);
        self.line_input_error = None;
        self.sync_line_input(clamped, window, cx);
        if scroll {
            self.scroll_to_selected_line();
        }
        cx.notify();
        window.refresh();
    }

    fn apply_line_input_text(
        &mut self,
        raw: &str,
        scroll: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            self.line_input_error = Some("Enter a line number".to_string());
            cx.notify();
            window.refresh();
            return;
        }
        let Ok(parsed) = trimmed.parse::<usize>() else {
            self.line_input_error = Some("Enter a valid number".to_string());
            cx.notify();
            window.refresh();
            return;
        };
        if parsed == 0 {
            self.line_input_error = Some("Line must be ≥ 1".to_string());
            cx.notify();
            window.refresh();
            return;
        }
        if let Some(total) = self.loaded_line_count()
            && parsed > total
        {
            self.line_input_error = Some(format!("Line must be 1–{total}"));
            cx.notify();
            window.refresh();
            return;
        }
        self.selected_line = Some(parsed);
        self.line_input_error = None;
        if scroll || matches!(self.file_state, EditFileLoadState::Loaded(_)) {
            self.scroll_to_selected_line();
        }
        cx.notify();
        window.refresh();
    }

    fn set_detached(&mut self, detached: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.detached_to_general = detached;
        if !detached {
            self.scroll_to_selected_line();
        }
        cx.notify();
        window.refresh();
    }

    fn can_submit(&self, cx: &App) -> bool {
        let text_ok = !self.textarea_state.read(cx).value().trim().is_empty();
        if !text_ok {
            return false;
        }
        if !self.can_edit_location || self.detached_to_general {
            return true;
        }
        if self.line_input_error.is_some() {
            return false;
        }
        let Some(ln) = self.selected_line else {
            return false;
        };
        if ln == 0 {
            return false;
        }
        if let Some(total) = self.loaded_line_count()
            && ln > total
        {
            return false;
        }
        true
    }

    fn submit_label(&self) -> String {
        if self.is_reply {
            return "Reply".to_string();
        }
        if self.can_edit_location {
            if self.detached_to_general {
                return "Post as General".to_string();
            }
            if let Some(ln) = self.selected_line
                && self.selected_line != self.original_line()
            {
                return format!("Post at Line {ln}");
            }
        }
        "Post".to_string()
    }

    fn build_submission(&self, cx: &App) -> CommentPostEdit {
        let text = self.textarea_state.read(cx).value().to_string();
        let location = if !self.can_edit_location {
            None
        } else if self.detached_to_general {
            Some(CommentLocationOverride::DetachToGeneral)
        } else if let Some(line) = self.selected_line
            && self.selected_line != self.original_line()
        {
            let ctx_size = self.comment.context.unwrap_or(3);
            let code_lines = match &self.file_state {
                EditFileLoadState::Loaded(file) => {
                    build_code_context_from_lines(&file.lines, line, ctx_size)
                }
                _ => self.comment.code_lines.as_ref().and_then(|existing| {
                    existing.iter().any(|cl| cl.line == line).then(|| {
                        existing
                            .iter()
                            .cloned()
                            .map(|mut cl| {
                                cl.is_target = cl.line == line;
                                cl
                            })
                            .collect()
                    })
                }),
            };
            Some(CommentLocationOverride::MoveLine { line, code_lines })
        } else {
            None
        };

        CommentPostEdit {
            text: Some(text),
            location,
        }
    }

    fn render_file_row(
        &self,
        line_num: usize,
        text: &str,
        id_prefix: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let is_selected = self.selected_line == Some(line_num);
        let is_original = self.original_line() == Some(line_num);
        let moved_away = self.selected_line != self.original_line();

        let border_color = if is_selected {
            target_line_border()
        } else if is_original && moved_away {
            color_blue()
        } else {
            code_snippet_bg()
        };

        let mut row = h_flex()
            .id(ElementId::Name(format!("{id_prefix}-{line_num}").into()))
            .h(px(EDIT_FILE_ROW_HEIGHT_PX))
            .min_w_full()
            .px_2()
            .gap_3()
            .items_center()
            .cursor_pointer()
            .border_l(px(3.))
            .border_color(border_color)
            .font_family(theme.mono_font_family.clone())
            .text_xs()
            .when(is_selected, |el| el.bg(target_line_bg()))
            .when(!is_selected && is_original && moved_away, |el| {
                el.bg(color_blue_surface())
            })
            .when(!is_selected, |el| {
                el.hover(|style| style.bg(hsla(0.0, 0.0, 1.0, 0.06)))
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.select_line(line_num, false, window, cx);
            }));

        row = row
            .child(
                div()
                    .w(px(44.))
                    .flex_shrink_0()
                    .text_right()
                    .text_color(if is_selected {
                        target_line_border()
                    } else if is_original && moved_away {
                        color_blue()
                    } else {
                        hsla(0.0, 0.0, 0.56, 1.0)
                    })
                    .child(line_num.to_string()),
            )
            .child(
                div()
                    .text_color(hsla(0.0, 0.0, 0.90, 1.0))
                    .whitespace_nowrap()
                    .child(text.to_string()),
            )
            .when(is_original && moved_away, |el| {
                el.child(
                    div()
                        .ml_2()
                        .px_1p5()
                        .rounded(px(3.))
                        .bg(color_blue_surface())
                        .text_color(color_blue())
                        .flex_shrink_0()
                        .child("orig"),
                )
            });

        row.into_any_element()
    }

    fn render_snippet_fallback(
        &self,
        code_lines: &[CodeContextLine],
        banner_text: Option<&'static str>,
        show_spinner: bool,
        viewer_h: gpui_kit::Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let rows: Vec<AnyElement> = code_lines
            .iter()
            .map(|cl| self.render_file_row(cl.line, &cl.text, "edit-snippet-line", cx))
            .collect();

        v_flex()
            .w_full()
            .max_h(viewer_h)
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(code_snippet_bg())
            .overflow_hidden()
            .when_some(banner_text, |el, msg| {
                el.child(
                    h_flex()
                        .w_full()
                        .px_3()
                        .py_1p5()
                        .gap_2()
                        .items_center()
                        .border_b_1()
                        .border_color(hsla(0.0, 0.0, 1.0, 0.10))
                        .bg(hsla(0.0, 0.0, 0.16, 1.0))
                        .text_xs()
                        .text_color(hsla(0.0, 0.0, 0.72, 1.0))
                        .when(show_spinner, |b| b.child(Spinner::new().xsmall()))
                        .child(msg),
                )
            })
            .child(
                div()
                    .id("edit-comment-snippet-fallback")
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .py_1()
                    .overflow_scrollbar()
                    .child(v_flex().min_w_full().children(rows)),
            )
            .into_any_element()
    }

    fn render_expanded_location_section(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let file_path = self.comment.file.clone().unwrap_or_default();
        let file_tooltip: SharedString = file_path.clone().into();
        let file_display = truncate_middle_path(&file_path, 42);
        let original_line = self.original_line();
        let total_lines = self.loaded_line_count();
        let line_moved = self.selected_line != original_line;

        if self.detached_to_general {
            return v_flex()
                .w_full()
                .gap_2()
                .child(
                    h_flex()
                        .w_full()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .px_2()
                                        .py_1()
                                        .rounded(px(4.))
                                        .bg(color_blue_surface())
                                        .text_xs()
                                        .text_color(color_blue())
                                        .child(Icon::new(LucideIcon::Unlink).xsmall())
                                        .child("General PR Comment (detached)"),
                                ),
                        )
                        .child(
                            Button::new("edit-keep-line")
                                .outline()
                                .xsmall()
                                .icon(Icon::new(LucideIcon::Undo2).xsmall())
                                .label("Keep as Line Comment")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.set_detached(false, window, cx);
                                })),
                        ),
                )
                .child(
                    h_flex()
                        .w_full()
                        .px_3()
                        .py_2()
                        .gap_2()
                        .items_center()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.secondary)
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(format!(
                                    "Detached from {file_path}. This comment will be posted as a general PR comment."
                                )),
                        ),
                )
                .into_any_element();
        }

        let can_dec = self.selected_line.is_some_and(|l| l > 1);
        let can_inc = match (self.selected_line, total_lines) {
            (Some(l), Some(total)) => l < total,
            (Some(_), None) => true,
            _ => false,
        };
        let is_loaded = matches!(self.file_state, EditFileLoadState::Loaded(_));
        let viewer_h = (window.viewport_size().height - px(430.)).clamp(px(180.), px(320.));

        let toolbar = h_flex()
            .w_full()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .min_w_0()
                    .child(
                        div()
                            .id("edit-readonly-file-pill")
                            .px_2()
                            .py_1()
                            .rounded(px(4.))
                            .bg(color_blue_surface())
                            .text_xs()
                            .font_family(theme.mono_font_family.clone())
                            .text_color(color_blue())
                            .max_w(px(300.))
                            .truncate()
                            .tooltip(move |window, cx| {
                                Tooltip::new(file_tooltip.clone()).build(window, cx)
                            })
                            .child(file_display),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("Line"),
                            )
                            .child(
                                Button::new("edit-line-dec")
                                    .ghost()
                                    .xsmall()
                                    .label("-")
                                    .disabled(!can_dec)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        if let Some(ln) = this.selected_line
                                            && ln > 1
                                        {
                                            this.select_line(ln - 1, true, window, cx);
                                        }
                                    })),
                            )
                            .when_some(self.line_input_state.as_ref(), |el, input_state| {
                                el.child(div().w(px(68.)).child(Input::new(input_state).small()))
                            })
                            .child(
                                Button::new("edit-line-inc")
                                    .ghost()
                                    .xsmall()
                                    .label("+")
                                    .disabled(!can_inc)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let next = this.selected_line.unwrap_or(0) + 1;
                                        this.select_line(next, true, window, cx);
                                    })),
                            )
                            .when_some(total_lines, |el, total| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .font_family(theme.mono_font_family.clone())
                                        .text_color(theme.muted_foreground)
                                        .child(format!("/ {total}")),
                                )
                            }),
                    )
                    .when(line_moved, |el| {
                        el.when_some(original_line, |b, orig| {
                            b.child(
                                Button::new("edit-line-reset")
                                    .ghost()
                                    .xsmall()
                                    .icon(Icon::new(LucideIcon::RotateCcw).xsmall())
                                    .label(format!("Reset (L{orig})"))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.select_line(orig, true, window, cx);
                                    })),
                            )
                        })
                    })
                    .when(is_loaded, |el| {
                        el.child(
                            Button::new("edit-line-center")
                                .ghost()
                                .xsmall()
                                .icon(Icon::new(LucideIcon::LocateFixed).xsmall())
                                .tooltip("Scroll to selected line")
                                .on_click(cx.listener(|this, _, _, _| {
                                    this.scroll_to_selected_line();
                                })),
                        )
                    }),
            )
            .child(
                Button::new("edit-detach-general")
                    .outline()
                    .xsmall()
                    .icon(Icon::new(LucideIcon::Unlink).xsmall())
                    .label("Detach to General")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.set_detached(true, window, cx);
                    })),
            );

        let viewer: AnyElement = match &self.file_state {
            EditFileLoadState::Loaded(file) => {
                let line_count = file.lines.len();
                div()
                    .relative()
                    .w_full()
                    .h(viewer_h)
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(code_snippet_bg())
                    .overflow_hidden()
                    .child(
                        uniform_list(
                            "edit-comment-file-lines",
                            line_count,
                            cx.processor(|this, range: std::ops::Range<usize>, _window, cx| {
                                let EditFileLoadState::Loaded(ref file) = this.file_state else {
                                    return Vec::new();
                                };
                                let slice: Vec<(usize, String)> = range
                                    .filter_map(|idx| {
                                        file.lines
                                            .get(idx)
                                            .map(|text| (idx + 1, text.clone()))
                                    })
                                    .collect();
                                slice
                                    .into_iter()
                                    .map(|(ln, text)| {
                                        this.render_file_row(ln, &text, "edit-file-line", cx)
                                    })
                                    .collect()
                            }),
                        )
                        .size_full()
                        .track_scroll(&self.scroll_handle)
                        .with_horizontal_sizing_behavior(
                            ListHorizontalSizingBehavior::Unconstrained,
                        ),
                    )
                    .scrollbar(&self.scroll_handle, ScrollbarAxis::Both)
                    .into_any_element()
            }
            EditFileLoadState::Loading => {
                if let Some(ref code_lines) = self.comment.code_lines
                    && !code_lines.is_empty()
                {
                    self.render_snippet_fallback(
                        code_lines,
                        Some("Loading full file..."),
                        true,
                        viewer_h,
                        cx,
                    )
                } else {
                    h_flex()
                        .w_full()
                        .h(px(72.))
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme.border)
                        .bg(code_snippet_bg())
                        .text_xs()
                        .text_color(hsla(0.0, 0.0, 0.72, 1.0))
                        .child(Spinner::new().small())
                        .child("Loading full file...")
                        .into_any_element()
                }
            }
            EditFileLoadState::Unavailable => {
                if let Some(ref code_lines) = self.comment.code_lines
                    && !code_lines.is_empty()
                {
                    self.render_snippet_fallback(
                        code_lines,
                        Some("Full file unavailable — showing saved snippet"),
                        false,
                        viewer_h,
                        cx,
                    )
                } else {
                    div()
                        .w_full()
                        .px_3()
                        .py_3()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.secondary)
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Full file unavailable. Use the line number control above to move this comment.")
                        .into_any_element()
                }
            }
        };

        v_flex()
            .w_full()
            .gap_2()
            .child(toolbar)
            .when_some(self.line_input_error.clone(), |el, err| {
                el.child(div().text_xs().text_color(color_amber()).child(err))
            })
            .child(viewer)
            .into_any_element()
    }
}

impl Render for EditCommentDialogView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.initial_focus_done {
            self.initial_focus_done = true;
            self.textarea_state.focus_handle(cx).focus(window, cx);
        }

        let theme = cx.theme().clone();

        if !self.can_edit_location {
            let pill_text = if self.is_reply {
                match self.comment.thread_id {
                    Some(tid) => format!("Reply to Thread #{tid}"),
                    None => "Reply".to_string(),
                }
            } else {
                format_file_line(&self.comment)
                    .unwrap_or_else(|| "General PR Comment".to_string())
            };

            let thread_tooltip: SharedString = match self.comment.thread_id {
                Some(id) => format!("Open thread #{id} in browser").into(),
                None => "Open thread in browser".into(),
            };

            return v_flex()
                .w_full()
                .gap_3()
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .px_2()
                                .py_1()
                                .rounded(px(4.))
                                .bg(color_blue_surface())
                                .text_xs()
                                .font_family(theme.mono_font_family.clone())
                                .text_color(color_blue())
                                .child(pill_text),
                        )
                        .when_some(self.thread_url.clone(), |el, url| {
                            el.child(
                                Button::new("edit-dialog-open-thread")
                                    .ghost()
                                    .xsmall()
                                    .icon(Icon::new(LucideIcon::ExternalLink).xsmall())
                                    .label("Open Thread")
                                    .tooltip(thread_tooltip)
                                    .on_click(move |_, _, cx| {
                                        cx.open_url(&url);
                                    }),
                            )
                        }),
                )
                .child(Textarea::new(&self.textarea_state).h(px(240.)))
                .into_any_element();
        }

        v_flex()
            .w_full()
            .gap_3()
            .child(self.render_expanded_location_section(window, cx))
            .child(
                v_flex()
                    .w_full()
                    .gap_1p5()
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(theme.foreground)
                            .child("Comment"),
                    )
                    .child(Textarea::new(&self.textarea_state).h(px(160.))),
            )
            .into_any_element()
    }
}

/// Opens the Edit Comment modal dialog and invokes `on_submit(edit)` on Post/Reply.
///
/// Non-reply line comments get an expanded file viewer to move the target line within
/// the same file or detach to a general comment. General comments and thread replies
/// retain the compact edit dialog.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
pub fn open_edit_comment_dialog(
    pr_key: PrKey,
    commit_sha: String,
    comment: &ReviewComment,
    thread_url: Option<String>,
    backend: Arc<dyn ReviewBackend>,
    on_submit: Rc<dyn Fn(CommentPostEdit, &mut Window, &mut App)>,
    window: &mut Window,
    cx: &mut App,
) {
    let can_edit_location = comment.can_edit_location();
    let is_reply = comment.status == Some(ReviewCommentStatus::Reply);
    let comment_owned = comment.clone();

    let view = cx.new(|cx| {
        EditCommentDialogView::new(
            pr_key,
            commit_sha,
            comment_owned,
            thread_url,
            backend,
            window,
            cx,
        )
    });

    let dialog_width = if can_edit_location {
        (window.viewport_size().width - px(48.))
            .min(px(860.))
            .max(px(520.))
    } else {
        (window.viewport_size().width - px(48.))
            .min(px(640.))
            .max(px(360.))
    };

    window.open_dialog(cx, move |dialog, _window, cx| {
        let on_submit = on_submit.clone();
        let view_for_body = view.clone();
        let view_for_submit = view.clone();
        let can_submit = view.read(cx).can_submit(cx);
        let submit_label = view.read(cx).submit_label();

        dialog
            .w(dialog_width)
            .overlay_closable(true)
            .close_button(true)
            .title(if is_reply {
                "Edit & Reply to Thread"
            } else {
                "Edit & Post Comment"
            })
            .child(view_for_body)
            .footer(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("edit-dialog-cancel")
                            .ghost()
                            .label("Cancel")
                            .on_click(|_, window, cx| {
                                window.close_dialog(cx);
                            }),
                    )
                    .child(
                        Button::new("edit-dialog-submit")
                            .primary()
                            .label(submit_label)
                            .disabled(!can_submit)
                            .on_click(move |_, window, cx| {
                                let edit = view_for_submit.read(cx).build_submission(cx);
                                window.close_dialog(cx);
                                on_submit(edit, window, cx);
                            }),
                    ),
            )
    });
}

/// Opens the Dirty Repository modal dialog (`w(px(520.))` clamped to viewport).
pub fn open_dirty_repo_dialog(raw_error: String, window: &mut Window, cx: &mut App) {
    let dialog_width = (window.viewport_size().width - px(32.))
        .min(px(520.))
        .max(px(340.));

    window.open_dialog(cx, move |dialog, _window, cx| {
        let theme = cx.theme();
        dialog
            .w(dialog_width)
            .overlay_closable(true)
            .close_button(true)
            .title("Local Repository Is Dirty")
            .child(
                v_flex()
                    .w_full()
                    .gap_3()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(Icon::new(LucideIcon::TriangleAlert).text_color(color_amber()))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_sm()
                                    .text_color(theme.foreground)
                                    .child("Commit or stash your local changes, or enable Git Worktree Support in Settings."),
                            ),
                    )
                    .child(
                        div()
                            .id("dirty-repo-error-detail")
                            .w_full()
                            .max_h(px(180.))
                            .overflow_y_scrollbar()
                            .p_2p5()
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.secondary)
                            .text_xs()
                            .font_family(theme.mono_font_family.clone())
                            .text_color(theme.muted_foreground)
                            .child(raw_error.clone()),
                    ),
            )
            .footer(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("dirty-dialog-settings")
                            .ghost()
                            .label("Open Settings")
                            .on_click(|_, window, cx| {
                                window.close_dialog(cx);
                                WindowManager::open_settings_window_to_tab(
                                    SettingsTab::Concurrency,
                                    cx,
                                );
                            }),
                    )
                    .child(
                        Button::new("dirty-dialog-dismiss")
                            .primary()
                            .label("Dismiss")
                            .on_click(|_, window, cx| {
                                window.close_dialog(cx);
                            }),
                    ),
            )
    });
}

/// Opens a confirmation dialog discouraging opening stale review results.
#[allow(clippy::type_complexity)]
pub fn open_stale_review_dialog(
    pr: PrMetadata,
    reviewed_commit_sha: Option<String>,
    on_open_anyway: Rc<dyn Fn(&mut Window, &mut App)>,
    on_rereview: Rc<dyn Fn(&mut Window, &mut App)>,
    window: &mut Window,
    cx: &mut App,
) {
    let dialog_width = (window.viewport_size().width - px(32.))
        .min(px(460.))
        .max(px(340.));

    let rev_short: Option<String> = reviewed_commit_sha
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

    window.open_dialog(cx, move |dialog, _window, cx| {
        let theme = cx.theme();
        let on_open_anyway = on_open_anyway.clone();
        let on_rereview = on_rereview.clone();

        dialog
            .w(dialog_width)
            .overlay_closable(true)
            .close_button(true)
            .title("Review Output Is Stale")
            .child(
                v_flex()
                    .w_full()
                    .gap_3()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_start()
                            .child(
                                Icon::new(LucideIcon::TriangleAlert)
                                    .small()
                                    .text_color(color_amber()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_sm()
                                    .text_color(theme.foreground)
                                    .child(format!(
                                        "New commits were pushed to PR #{} since this review ran. Its comments and line numbers are likely outdated or wrong.",
                                        pr.id
                                    )),
                            ),
                    )
                    .when(rev_short.is_some() || latest_short.is_some(), |el| {
                        el.child(
                            v_flex()
                                .w_full()
                                .p_2p5()
                                .gap_1()
                                .rounded(theme.radius)
                                .border_1()
                                .border_color(theme.border)
                                .bg(theme.secondary)
                                .text_xs()
                                .font_family(theme.mono_font_family.clone())
                                .text_color(theme.muted_foreground)
                                .when_some(rev_short.clone(), |box_el, sha| {
                                    box_el.child(format!("Reviewed commit:  {sha}"))
                                })
                                .when_some(latest_short.clone(), |box_el, sha| {
                                    box_el.child(format!("Latest PR commit: {sha}"))
                                }),
                        )
                    }),
            )
            .footer(
                h_flex()
                    .w_full()
                    .justify_between()
                    .gap_2()
                    .child(
                        Button::new("stale-dialog-open-anyway")
                            .ghost()
                            .small()
                            .label("Open Anyway")
                            .on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                on_open_anyway(window, cx);
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("stale-dialog-cancel")
                                    .ghost()
                                    .small()
                                    .label("Cancel")
                                    .on_click(|_, window, cx| {
                                        window.close_dialog(cx);
                                    }),
                            )
                            .child(
                                Button::new("stale-dialog-rereview")
                                    .primary()
                                    .small()
                                    .icon(Icon::new(LucideIcon::RotateCcw).xsmall())
                                    .label("Re-review")
                                    .on_click(move |_, window, cx| {
                                        window.close_dialog(cx);
                                        on_rereview(window, cx);
                                    }),
                            ),
                    ),
            )
    });
}
