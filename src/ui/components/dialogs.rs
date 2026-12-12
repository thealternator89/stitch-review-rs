use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Focusable as _, InteractiveElement as _, ParentElement as _,
    Styled as _, Window, div, px,
};

use crate::domain::{ReviewComment, ReviewCommentStatus};
use crate::ui::components::comment_card::format_file_line;
use crate::ui::settings_window::SettingsTab;
use crate::ui::theme::{color_amber, color_blue, color_blue_surface};
use crate::ui::window_manager::WindowManager;

/// Opens the Edit Comment modal dialog (`w(px(640.))`) and invokes `on_submit(edited_text)` on Post/Reply.
#[allow(clippy::type_complexity)]
pub fn open_edit_comment_dialog(
    comment: &ReviewComment,
    on_submit: Rc<dyn Fn(String, &mut Window, &mut App)>,
    window: &mut Window,
    cx: &mut App,
) {
    let is_reply = comment.status == Some(ReviewCommentStatus::Reply);
    let pill_text = if is_reply {
        match comment.thread_id {
            Some(tid) => format!("Reply to Thread #{tid}"),
            None => "Reply".to_string(),
        }
    } else {
        format_file_line(comment).unwrap_or_else(|| "General PR Comment".to_string())
    };

    let initial_text = comment.comment.clone();
    let textarea_state = cx.new(|cx| {
        let mut state = TextareaState::new(window, cx);
        state.set_value(initial_text, window, cx);
        state
    });

    let initial_focus = Cell::new(true);
    let submit_state = textarea_state.clone();
    let theme_mono = cx.theme().mono_font_family.clone();
    let dialog_width = (window.viewport_size().width - px(48.))
        .min(px(640.))
        .max(px(360.));

    window.open_dialog(cx, move |dialog, window, cx| {
        if initial_focus.replace(false) {
            textarea_state.focus_handle(cx).focus(window, cx);
        }
        let on_submit = on_submit.clone();
        let submit_state = submit_state.clone();

        dialog
            .w(dialog_width)
            .overlay_closable(true)
            .close_button(true)
            .title(if is_reply {
                "Edit & Reply to Thread"
            } else {
                "Edit & Post Comment"
            })
            .child(
                v_flex()
                    .w_full()
                    .gap_3()
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded(px(4.))
                            .bg(color_blue_surface())
                            .text_xs()
                            .font_family(theme_mono.clone())
                            .text_color(color_blue())
                            .child(pill_text.clone()),
                    )
                    .child(Textarea::new(&textarea_state).h(px(240.))),
            )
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
                            .label(if is_reply { "Reply" } else { "Post" })
                            .on_click(move |_, window, cx| {
                                let text = submit_state.read(cx).value().to_string();
                                window.close_dialog(cx);
                                on_submit(text, window, cx);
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
