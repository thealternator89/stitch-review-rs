use gpui_kit::component::text::TextView;
use gpui_kit::{App, ElementId, IntoElement, RenderOnce, SharedString, Window};

/// Wrapper around `TextView::markdown` with a clean seam for Milestone 6 inline Mermaid rendering.
#[derive(IntoElement)]
pub struct MarkdownView {
    id: ElementId,
    text: SharedString,
    selectable: bool,
}

impl MarkdownView {
    pub fn new(id: impl Into<ElementId>, text: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            text: text.into(),
            selectable: true,
        }
    }

    pub fn selectable(mut self, selectable: bool) -> Self {
        self.selectable = selectable;
        self
    }
}

impl RenderOnce for MarkdownView {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        TextView::markdown(self.id, self.text).selectable(self.selectable)
    }
}
