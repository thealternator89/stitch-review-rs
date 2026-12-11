use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::component::TitleBar;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Entity, Global, Pixels, Size, WindowBounds,
    WindowOptions, point, px, size,
};

use crate::backend::ReviewBackend;
use crate::domain::{PrKey, PrMetadata, ThemeMode};
use crate::ui::popup::ToolboxPopupView;
use crate::ui::review_window::ReviewResultsWindow;
use crate::ui::settings_window::SettingsWindow;
use crate::ui::theme::apply_theme_mode;
use crate::ui::tray::TrayController;

pub struct WindowManager {
    pub backend: Arc<dyn ReviewBackend>,
    pub tray: Option<TrayController>,
    pub tray_popup: Option<(AnyWindowHandle, Entity<ToolboxPopupView>)>,
    pub review_windows: HashMap<PrKey, (AnyWindowHandle, Entity<ReviewResultsWindow>)>,
    pub settings_window: Option<(AnyWindowHandle, Entity<SettingsWindow>)>,
    pub active_modal_count: usize,
    pub current_theme: ThemeMode,
}

impl Global for WindowManager {}

impl WindowManager {
    pub fn init(backend: Arc<dyn ReviewBackend>, theme: ThemeMode, cx: &mut App) {
        cx.set_global(Self {
            backend,
            tray: None,
            tray_popup: None,
            review_windows: HashMap::new(),
            settings_window: None,
            active_modal_count: 0,
            current_theme: theme,
        });
    }

    pub fn set_tray(tray: TrayController, cx: &mut App) {
        if cx.has_global::<Self>() {
            cx.global_mut::<Self>().tray = Some(tray);
        }
    }

    pub fn begin_modal(cx: &mut App) {
        if cx.has_global::<Self>() {
            let wm = cx.global_mut::<Self>();
            wm.active_modal_count = wm.active_modal_count.saturating_add(1);
        }
    }

    pub fn end_modal(cx: &mut App) {
        if cx.has_global::<Self>() {
            let wm = cx.global_mut::<Self>();
            wm.active_modal_count = wm.active_modal_count.saturating_sub(1);
        }
    }

    pub fn is_modal_active(cx: &App) -> bool {
        cx.try_global::<Self>()
            .is_some_and(|wm| wm.active_modal_count > 0)
    }

    pub fn toggle_popup(cx: &mut App) {
        let existing = cx
            .try_global::<Self>()
            .and_then(|wm| wm.tray_popup.as_ref().map(|(h, _)| *h));

        if let Some(handle) = existing {
            let is_active = handle
                .update(cx, |_, window, _| window.is_window_active())
                .ok()
                .unwrap_or(false);
            if is_active {
                Self::close_popup(cx);
                return;
            }
            if handle
                .update(cx, |_, window, _| {
                    window.activate_window();
                })
                .is_ok()
            {
                return;
            }
        }
        Self::open_popup(cx);
    }

    pub fn open_popup(cx: &mut App) {
        let existing = cx
            .try_global::<Self>()
            .and_then(|wm| wm.tray_popup.as_ref().map(|(h, _)| *h));
        if let Some(handle) = existing
            && handle
                .update(cx, |_, window, _| window.activate_window())
                .is_ok()
        {
            return;
        }

        let Some(backend) = cx.try_global::<Self>().map(|wm| wm.backend.clone()) else {
            return;
        };

        let popup_size = size(px(420.), px(640.));
        let bounds = compute_tray_popup_bounds(popup_size, cx);

        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: None,
            is_resizable: false,
            is_minimizable: false,
            focus: true,
            show: true,
            ..Default::default()
        };

        if let Ok((handle, view)) =
            gpui_kit::open_window(options, cx, |window, cx| {
                let theme = cx
                    .try_global::<Self>()
                    .map(|wm| wm.current_theme)
                    .unwrap_or(ThemeMode::Auto);
                apply_theme_mode(theme, Some(window), cx);
                cx.new(|cx| ToolboxPopupView::new(backend.clone(), window, cx))
            })
            && cx.has_global::<Self>()
        {
            cx.global_mut::<Self>().tray_popup = Some((handle, view));
        }
    }

    pub fn close_popup(cx: &mut App) {
        let handle = if cx.has_global::<Self>() {
            cx.global_mut::<Self>().tray_popup.take().map(|(h, _)| h)
        } else {
            None
        };
        if let Some(handle) = handle {
            let _ = handle.update(cx, |_, window, _| {
                window.remove_window();
            });
        }
    }

    pub fn open_configure_in_popup(pr: PrMetadata, is_rereview: bool, cx: &mut App) {
        Self::open_popup(cx);
        let view = cx
            .try_global::<Self>()
            .and_then(|wm| wm.tray_popup.as_ref().map(|(_, v)| v.clone()));
        if let Some(view) = view {
            let handle = cx
                .try_global::<Self>()
                .and_then(|wm| wm.tray_popup.as_ref().map(|(h, _)| *h));
            if let Some(handle) = handle {
                let _ = handle.update(cx, |_, window, cx| {
                    view.update(cx, |popup, cx| {
                        popup.open_configure_for_pr(pr, is_rereview, false, window, cx);
                    });
                    window.activate_window();
                });
            }
        }
    }

    pub fn open_review_window(pr_key: PrKey, cx: &mut App) {
        if let Some((handle, _)) = cx
            .try_global::<Self>()
            .and_then(|wm| wm.review_windows.get(&pr_key).cloned())
            && handle
                .update(cx, |_, window, _| {
                    window.activate_window();
                })
                .is_ok()
        {
            return;
        }

        let Some(backend) = cx.try_global::<Self>().map(|wm| wm.backend.clone()) else {
            return;
        };

        let bounds = Bounds::centered(None, size(px(960.), px(760.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(680.), px(520.))),
            ..TitleBar::window_options()
        };

        let key_for_build = pr_key.clone();
        if let Ok((handle, view)) = gpui_kit::open_window(options, cx, move |window, cx| {
            let theme = cx
                .try_global::<Self>()
                .map(|wm| wm.current_theme)
                .unwrap_or(ThemeMode::Auto);
            apply_theme_mode(theme, Some(window), cx);
            cx.new(|cx| ReviewResultsWindow::new(key_for_build, backend.clone(), window, cx))
        }) && cx.has_global::<Self>()
        {
            cx.global_mut::<Self>()
                .review_windows
                .insert(pr_key, (handle, view));
        }
    }

    pub fn open_settings_window(cx: &mut App) {
        if let Some((handle, _)) = cx
            .try_global::<Self>()
            .and_then(|wm| wm.settings_window.clone())
            && handle
                .update(cx, |_, window, _| {
                    window.activate_window();
                })
                .is_ok()
        {
            return;
        }

        let Some(backend) = cx.try_global::<Self>().map(|wm| wm.backend.clone()) else {
            return;
        };

        let bounds = Bounds::centered(None, size(px(760.), px(620.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(640.), px(500.))),
            ..TitleBar::window_options()
        };

        if let Ok((handle, view)) = gpui_kit::open_window(options, cx, move |window, cx| {
            let theme = cx
                .try_global::<Self>()
                .map(|wm| wm.current_theme)
                .unwrap_or(ThemeMode::Auto);
            apply_theme_mode(theme, Some(window), cx);
            cx.new(|cx| SettingsWindow::new(backend.clone(), window, cx))
        }) && cx.has_global::<Self>()
        {
            cx.global_mut::<Self>().settings_window = Some((handle, view));
        }
    }

    pub fn apply_theme(mode: ThemeMode, cx: &mut App) {
        if cx.has_global::<Self>() {
            cx.global_mut::<Self>().current_theme = mode;
        }
        apply_theme_mode(mode, None, cx);
    }

    pub fn update_tray_status(
        active_jobs: usize,
        pending_jobs: usize,
        has_error: bool,
        cx: &mut App,
    ) {
        if cx.has_global::<Self>()
            && let Some(ref mut tray) = cx.global_mut::<Self>().tray
        {
            tray.update_state(active_jobs, pending_jobs, has_error);
        }
    }
}

fn compute_tray_popup_bounds(popup_size: Size<Pixels>, cx: &App) -> Bounds<Pixels> {
    if let Some(display) = cx.primary_display() {
        let display_bounds = display.bounds();
        let margin = px(12.);
        let x = (display_bounds.origin.x + display_bounds.size.width - popup_size.width - margin)
            .max(display_bounds.origin.x + margin);

        #[cfg(target_os = "macos")]
        let y = display_bounds.origin.y + px(36.);
        #[cfg(not(target_os = "macos"))]
        let y = (display_bounds.origin.y + display_bounds.size.height - popup_size.height - px(48.))
            .max(display_bounds.origin.y + margin);

        Bounds::new(point(x, y), popup_size)
    } else {
        Bounds::centered(None, popup_size, cx)
    }
}
