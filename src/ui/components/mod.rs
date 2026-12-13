pub mod comment_card;
pub mod dialogs;
pub mod markdown_view;
pub mod model_dropdown;
pub mod phase_checklist;
pub mod update_modal;

use gpui_kit::{InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, div};

/// Wraps interactive buttons placed inside a custom `TitleBar` so Windows'
/// `WindowControlArea::Drag` hitbox does not swallow left clicks.
pub fn titlebar_button_slot(child: impl IntoElement) -> impl IntoElement {
    div()
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(child)
}
