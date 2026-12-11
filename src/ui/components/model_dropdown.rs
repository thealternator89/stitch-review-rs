use gpui_kit::component::select::{SearchableVec, SelectItem, SelectState};
use gpui_kit::component::{ActiveTheme as _, h_flex};
use gpui_kit::{
    App, AppContext as _, Entity, IntoElement, ParentElement as _, SharedString, Styled as _,
    Window, div, px,
};

use crate::domain::CopilotModelInfo;

#[derive(Debug, Clone)]
pub struct ModelOption {
    pub id: String,
    pub title: SharedString,
    pub multiplier_label: SharedString,
}

impl ModelOption {
    pub fn from_info(info: &CopilotModelInfo) -> Self {
        Self {
            id: info.id.clone(),
            title: info.name.clone().into(),
            multiplier_label: info.multiplier_label().into(),
        }
    }
}

impl SelectItem for ModelOption {
    type Value = String;

    fn title(&self) -> SharedString {
        self.title.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.id
    }

    fn render(&self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        h_flex()
            .w_full()
            .items_center()
            .justify_between()
            .gap_2()
            .child(div().truncate().child(self.title.clone()))
            .child(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded(px(4.))
                    .bg(theme.secondary)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(self.multiplier_label.clone()),
            )
    }
}

pub fn build_model_select_state(
    models: &[CopilotModelInfo],
    selected_id: &str,
    window: &mut Window,
    cx: &mut App,
) -> Entity<SelectState<SearchableVec<ModelOption>>> {
    let options: Vec<ModelOption> = models.iter().map(ModelOption::from_info).collect();
    let selected_row = options
        .iter()
        .position(|m| m.id.eq_ignore_ascii_case(selected_id))
        .or_else(|| (!options.is_empty()).then_some(0));

    cx.new(|cx| {
        let ix = selected_row.map(|r| gpui_kit::component::IndexPath::default().row(r));
        SelectState::new(SearchableVec::new(options), ix, window, cx).searchable(true)
    })
}
