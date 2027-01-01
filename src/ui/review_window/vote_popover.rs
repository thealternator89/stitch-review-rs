use std::rc::Rc;

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _, DropdownButton};
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::component::menu::PopupMenuItem;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::{
    App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, Styled as _,
    Window, div, px,
};

use crate::domain::{PrHostType, PrVoteAction};

#[allow(clippy::type_complexity)]
pub fn render_approve_split_button(
    host: PrHostType,
    submitting: bool,
    on_submit_immediate: Rc<dyn Fn(PrVoteAction, Option<String>, &mut Window, &mut App)>,
    _cx: &App,
) -> DropdownButton {
    let on_primary = on_submit_immediate.clone();
    let on_menu = on_submit_immediate;
    let secondary = PrVoteAction::secondary_actions_for_host(host);

    DropdownButton::new("mc-approve-split")
        .small()
        .primary()
        .disabled(submitting)
        .button(
            Button::new("mc-approve-primary")
                .primary()
                .small()
                .disabled(submitting)
                .icon(Icon::new(LucideIcon::Check).xsmall())
                .label(if submitting { "Submitting..." } else { "Approve" })
                .tooltip("Approve PR, mark finished, and close window")
                .on_click(move |_, window, cx| {
                    on_primary(PrVoteAction::Approve, None, window, cx);
                }),
        )
        .dropdown_menu(move |mut menu, _, _| {
            for &action in secondary {
                let on_act = on_menu.clone();
                menu = menu.item(
                    PopupMenuItem::new(action.label()).on_click(move |_, window, cx| {
                        if action.supports_summary_popover(host) {
                            open_vote_summary_dialog(host, action, on_act.clone(), window, cx);
                        } else {
                            on_act(action, None, window, cx);
                        }
                    }),
                );
            }
            menu
        })
}

struct VoteSummaryDialogView {
    host: PrHostType,
    action: PrVoteAction,
    input: Entity<TextareaState>,
    #[allow(clippy::type_complexity)]
    on_submit: Rc<dyn Fn(PrVoteAction, Option<String>, &mut Window, &mut App)>,
}

impl Render for VoteSummaryDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let required = self.action.requires_summary(self.host);
        let raw = self.input.read(cx).value().trim().to_string();
        let can_submit = !required || !raw.is_empty();
        let on_submit = self.on_submit.clone();
        let action = self.action;
        let summary_opt = (!raw.is_empty()).then_some(raw);

        v_flex()
            .w_full()
            .gap_3()
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(if required {
                        format!(
                            "A summary message is required to submit '{}'. This will also mark the review finished and close the window.",
                            action.label()
                        )
                    } else {
                        format!(
                            "Optional summary comment for '{}'. Submitting will also mark the review finished and close the window.",
                            action.label()
                        )
                    }),
            )
            .child(Textarea::new(&self.input).h(px(96.)))
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("mc-vote-cancel")
                            .ghost()
                            .small()
                            .label("Cancel")
                            .on_click(|_, window, cx| {
                                window.close_dialog(cx);
                            }),
                    )
                    .child(
                        Button::new("mc-vote-submit")
                            .primary()
                            .small()
                            .disabled(!can_submit)
                            .label(action.label())
                            .on_click(move |_, window, cx| {
                                let cb = on_submit.clone();
                                let sum = summary_opt.clone();
                                window.close_dialog(cx);
                                cb(action, sum, window, cx);
                            }),
                    ),
            )
    }
}

#[allow(clippy::type_complexity)]
pub fn open_vote_summary_dialog(
    host: PrHostType,
    action: PrVoteAction,
    on_submit: Rc<dyn Fn(PrVoteAction, Option<String>, &mut Window, &mut App)>,
    window: &mut Window,
    cx: &mut App,
) {
    let required = action.requires_summary(host);
    let view = cx.new(|cx| {
        let input = cx.new(|cx| {
            let mut s = TextareaState::new(window, cx);
            s.set_placeholder(
                if required {
                    "Describe your feedback (required)..."
                } else {
                    "Optional summary comment..."
                },
                window,
                cx,
            );
            s
        });
        VoteSummaryDialogView {
            host,
            action,
            input,
            on_submit,
        }
    });
    let title = format!("Submit Review — {}", action.label());
    window.open_dialog(cx, move |dialog, _, _| {
        dialog.title(title.clone()).w(px(460.)).child(view.clone())
    });
}
