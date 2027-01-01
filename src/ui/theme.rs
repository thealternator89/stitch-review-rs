use gpui_kit::component::{Theme, ThemeMode as KitThemeMode};
use gpui_kit::{App, Hsla, Window, hsla};

use crate::domain::ThemeMode;

pub fn color_green() -> Hsla {
    hsla(152.0 / 360.0, 0.76, 0.40, 1.0)
}

pub fn color_green_surface() -> Hsla {
    hsla(152.0 / 360.0, 0.76, 0.40, 0.14)
}

pub fn color_amber() -> Hsla {
    hsla(38.0 / 360.0, 0.92, 0.50, 1.0)
}

pub fn color_amber_surface() -> Hsla {
    hsla(38.0 / 360.0, 0.92, 0.50, 0.14)
}

pub fn color_red() -> Hsla {
    hsla(0.0, 0.78, 0.55, 1.0)
}

pub fn color_red_surface() -> Hsla {
    hsla(0.0, 0.78, 0.55, 0.14)
}

pub fn color_blue() -> Hsla {
    hsla(212.0 / 360.0, 0.88, 0.56, 1.0)
}

pub fn color_blue_surface() -> Hsla {
    hsla(212.0 / 360.0, 0.70, 0.50, 0.12)
}

pub fn color_purple() -> Hsla {
    hsla(265.0 / 360.0, 0.78, 0.62, 1.0)
}

pub fn color_purple_surface() -> Hsla {
    hsla(265.0 / 360.0, 0.70, 0.55, 0.14)
}

pub fn code_snippet_bg() -> Hsla {
    hsla(0.0, 0.0, 0.12, 1.0)
}

pub fn target_line_border() -> Hsla {
    hsla(54.0 / 360.0, 1.0, 0.62, 1.0)
}

pub fn target_line_bg() -> Hsla {
    hsla(54.0 / 360.0, 1.0, 0.62, 0.15)
}

pub fn apply_theme_mode(mode: ThemeMode, window: Option<&mut Window>, cx: &mut App) {
    match mode {
        ThemeMode::Auto => Theme::sync_system_appearance(window, cx),
        ThemeMode::Light => Theme::change(KitThemeMode::Light, window, cx),
        ThemeMode::Dark => Theme::change(KitThemeMode::Dark, window, cx),
    }
}
