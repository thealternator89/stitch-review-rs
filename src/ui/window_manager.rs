use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use gpui_kit::component::TitleBar;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, DisplayId, Entity, Global, Pixels, Size,
    TitlebarOptions, Window, WindowBounds, WindowKind, WindowOptions, point, px, size,
};

use crate::backend::ReviewBackend;
use crate::domain::{PrKey, PrMetadata, SecretUpdates, ThemeMode};
use crate::infrastructure::runtime::spawn_tokio;
use crate::infrastructure::updater::{UpdateSnapshot, UpdateStatus};
use crate::ui::components::update_modal::open_update_modal;
use crate::ui::onboarding_wizard::OnboardingWizardWindow;
use crate::ui::popup::ToolboxPopupView;
use crate::ui::review_window::ReviewResultsWindow;
use crate::ui::settings_window::{SettingsTab, SettingsWindow};
use crate::ui::theme::apply_theme_mode;
use crate::ui::tray::{TrayAnchor, TrayController};

/// Suppresses immediate re-open when clicking the tray icon right after a blur-to-dismiss.
pub const BLUR_TOGGLE_DEBOUNCE: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskbarEdge {
    Bottom,
    Top,
    Left,
    Right,
}

/// RAII guard incrementing `WindowManager::active_modal_count` while a native modal/picker is open.
pub struct ModalGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for ModalGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct UpdateUiState {
    pub snapshot: UpdateSnapshot,
    pub active_jobs: usize,
    pub queued_jobs: usize,
}

pub struct WindowManager {
    pub backend: Arc<dyn ReviewBackend>,
    pub tray: Option<TrayController>,
    pub tray_popup: Option<(AnyWindowHandle, Entity<ToolboxPopupView>)>,
    pub review_windows: HashMap<PrKey, (AnyWindowHandle, Entity<ReviewResultsWindow>)>,
    pub last_selected_file: HashMap<PrKey, Option<String>>,
    pub settings_window: Option<(AnyWindowHandle, Entity<SettingsWindow>)>,
    pub onboarding_window: Option<(AnyWindowHandle, Entity<OnboardingWizardWindow>)>,
    pub update_state: Entity<UpdateUiState>,
    pub active_modal_count: Arc<AtomicUsize>,
    pub current_theme: ThemeMode,
    pub last_blur_dismiss_at: Option<Instant>,
    pub popup_opened_at: Option<Instant>,
}

impl Global for WindowManager {}

impl WindowManager {
    pub fn init(
        backend: Arc<dyn ReviewBackend>,
        theme: ThemeMode,
        initial_update_snapshot: UpdateSnapshot,
        cx: &mut App,
    ) {
        let update_state = cx.new(|_| UpdateUiState {
            snapshot: initial_update_snapshot,
            active_jobs: 0,
            queued_jobs: 0,
        });
        cx.set_global(Self {
            backend,
            tray: None,
            tray_popup: None,
            review_windows: HashMap::new(),
            last_selected_file: HashMap::new(),
            settings_window: None,
            onboarding_window: None,
            update_state,
            active_modal_count: Arc::new(AtomicUsize::new(0)),
            current_theme: theme,
            last_blur_dismiss_at: None,
            popup_opened_at: None,
        });
    }

    pub fn update_state(cx: &App) -> Option<Entity<UpdateUiState>> {
        cx.try_global::<Self>().map(|wm| wm.update_state.clone())
    }

    pub fn set_update_snapshot(snapshot: UpdateSnapshot, cx: &mut App) {
        if let Some(entity) = Self::update_state(cx) {
            entity.update(cx, |state, cx| {
                state.snapshot = snapshot;
                cx.notify();
            });
        }
    }

    pub fn set_worker_counts(active_jobs: usize, queued_jobs: usize, cx: &mut App) {
        if let Some(entity) = Self::update_state(cx) {
            entity.update(cx, |state, cx| {
                if state.active_jobs != active_jobs || state.queued_jobs != queued_jobs {
                    state.active_jobs = active_jobs;
                    state.queued_jobs = queued_jobs;
                    cx.notify();
                }
            });
        }
    }

    pub fn check_for_updates_from_tray(cx: &mut App) {
        Self::open_settings_window_to_tab(SettingsTab::General, cx);
        let Some((backend, update_state, settings_handle)) = cx.try_global::<Self>().map(|wm| {
            (
                wm.backend.clone(),
                wm.update_state.clone(),
                wm.settings_window.as_ref().map(|(h, _)| *h),
            )
        }) else {
            return;
        };

        let status = update_state.read(cx).snapshot.status.clone();
        match status {
            UpdateStatus::Available { .. }
            | UpdateStatus::Downloading { .. }
            | UpdateStatus::ReadyToInstall { .. } => {
                if let Some(handle) = settings_handle {
                    let _ = handle.update(cx, |_, window, cx| {
                        open_update_modal(backend, update_state, window, cx);
                    });
                }
            }
            UpdateStatus::Disabled { .. }
            | UpdateStatus::Checking
            | UpdateStatus::Installing { .. } => {}
            _ => {
                drop(spawn_tokio(async move {
                    let _ = backend.check_for_updates(true).await;
                }));
            }
        }
    }

    pub fn set_tray(tray: TrayController, cx: &mut App) {
        if cx.has_global::<Self>() {
            cx.global_mut::<Self>().tray = Some(tray);
        }
    }

    pub fn has_tray(cx: &App) -> bool {
        cx.try_global::<Self>().is_some_and(|wm| wm.tray.is_some())
    }

    pub fn current_theme(cx: &App) -> ThemeMode {
        cx.try_global::<Self>()
            .map(|wm| wm.current_theme)
            .unwrap_or(ThemeMode::Auto)
    }

    pub fn popup_age(cx: &App) -> Duration {
        cx.try_global::<Self>()
            .and_then(|wm| wm.popup_opened_at)
            .map(|opened| Instant::now().saturating_duration_since(opened))
            .unwrap_or(Duration::MAX)
    }

    pub fn acquire_modal_guard(cx: &App) -> Option<ModalGuard> {
        let counter = cx
            .try_global::<Self>()
            .map(|wm| wm.active_modal_count.clone())?;
        counter.fetch_add(1, Ordering::AcqRel);
        Some(ModalGuard { counter })
    }

    pub fn is_modal_active(cx: &App) -> bool {
        cx.try_global::<Self>()
            .is_some_and(|wm| wm.active_modal_count.load(Ordering::Acquire) > 0)
    }

    pub fn dismiss_popup_on_blur(window: &mut Window, cx: &mut App) {
        if cx.has_global::<Self>() {
            cx.global_mut::<Self>().last_blur_dismiss_at = Some(Instant::now());
        }
        Self::close_popup_window(window, cx);
    }

    pub fn unregister_popup(handle: AnyWindowHandle, cx: &mut App) {
        if cx.has_global::<Self>() {
            let wm = cx.global_mut::<Self>();
            if wm.tray_popup.as_ref().is_some_and(|(h, _)| *h == handle) {
                wm.tray_popup = None;
                wm.popup_opened_at = None;
            }
        }
    }

    pub fn unregister_review_window(pr_key: &PrKey, handle: AnyWindowHandle, cx: &mut App) {
        if cx.has_global::<Self>() {
            let wm = cx.global_mut::<Self>();
            if wm
                .review_windows
                .get(pr_key)
                .is_some_and(|(h, _)| *h == handle)
            {
                wm.review_windows.remove(pr_key);
            }
        }
    }

    pub fn unregister_settings_window(handle: AnyWindowHandle, cx: &mut App) {
        if cx.has_global::<Self>() {
            let wm = cx.global_mut::<Self>();
            if wm
                .settings_window
                .as_ref()
                .is_some_and(|(h, _)| *h == handle)
            {
                wm.settings_window = None;
            }
        }
    }

    pub fn unregister_onboarding_window(handle: AnyWindowHandle, cx: &mut App) {
        if cx.has_global::<Self>() {
            let wm = cx.global_mut::<Self>();
            if wm
                .onboarding_window
                .as_ref()
                .is_some_and(|(h, _)| *h == handle)
            {
                wm.onboarding_window = None;
            }
        }
    }

    pub fn toggle_popup(anchor: Option<TrayAnchor>, cx: &mut App) {
        let existing = cx
            .try_global::<Self>()
            .and_then(|wm| wm.tray_popup.as_ref().map(|(h, _)| *h));

        if let Some(handle) = existing {
            match handle.update(cx, |_, window, _| window.is_window_active()) {
                Ok(true) => {
                    Self::close_popup(cx);
                    return;
                }
                Ok(false) => {
                    #[cfg(target_os = "macos")]
                    cx.activate(true);
                    if handle
                        .update(cx, |_, window, _| {
                            window.activate_window();
                        })
                        .is_ok()
                    {
                        return;
                    }
                }
                Err(_) => {
                    if cx.has_global::<Self>() {
                        cx.global_mut::<Self>().tray_popup = None;
                    }
                }
            }
        }

        if cx
            .try_global::<Self>()
            .is_some_and(|wm| should_suppress_toggle_reopen(wm.last_blur_dismiss_at, Instant::now()))
        {
            cx.global_mut::<Self>().last_blur_dismiss_at = None;
            return;
        }

        Self::open_popup(anchor, cx);
    }

    pub fn open_popup(anchor: Option<TrayAnchor>, cx: &mut App) {
        let existing = cx
            .try_global::<Self>()
            .and_then(|wm| wm.tray_popup.as_ref().map(|(h, _)| *h));
        if let Some(handle) = existing {
            #[cfg(target_os = "macos")]
            cx.activate(true);
            if handle
                .update(cx, |_, window, _| window.activate_window())
                .is_ok()
            {
                return;
            }
        }

        let Some(backend) = cx.try_global::<Self>().map(|wm| wm.backend.clone()) else {
            return;
        };

        let resolved_anchor = anchor.or_else(|| {
            cx.try_global::<Self>()
                .and_then(|wm| wm.tray.as_ref().and_then(TrayController::rect))
        });
        let has_tray = Self::has_tray(cx);
        let popup_size = size(px(420.), px(640.));
        let (bounds, display_id) = resolve_tray_popup_placement(popup_size, resolved_anchor, cx);

        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: None,
            kind: if has_tray {
                WindowKind::PopUp
            } else {
                WindowKind::Normal
            },
            is_movable: !has_tray,
            app_owns_titlebar_drag: has_tray,
            is_resizable: false,
            is_minimizable: false,
            display_id,
            focus: true,
            show: true,
            ..Default::default()
        };

        #[cfg(target_os = "macos")]
        cx.activate(true);

        if let Ok((handle, view)) =
            gpui_kit::open_window(options, cx, |window, cx| {
                let theme = Self::current_theme(cx);
                apply_theme_mode(theme, Some(window), cx);
                crate::branding::apply_window_icon(window);
                window.on_window_should_close(cx, move |window, cx| {
                    WindowManager::unregister_popup(window.window_handle(), cx);
                    true
                });
                cx.new(|cx| ToolboxPopupView::new(backend.clone(), window, cx))
            })
            && cx.has_global::<Self>()
        {
            let wm = cx.global_mut::<Self>();
            wm.popup_opened_at = Some(Instant::now());
            wm.last_blur_dismiss_at = None;
            wm.tray_popup = Some((handle, view));
        }
    }

    pub fn close_popup_window(window: &mut Window, cx: &mut App) {
        Self::unregister_popup(window.window_handle(), cx);
        window.remove_window();
    }

    pub fn close_popup(cx: &mut App) {
        let handle = if cx.has_global::<Self>() {
            let wm = cx.global_mut::<Self>();
            wm.popup_opened_at = None;
            wm.tray_popup.take().map(|(h, _)| h)
        } else {
            None
        };
        if let Some(handle) = handle
            && handle
                .update(cx, |_, window, _| {
                    window.remove_window();
                })
                .is_err()
        {
            cx.spawn(async move |cx| {
                let _ = cx.update_window(handle, |_, window, _| {
                    window.remove_window();
                });
            })
            .detach();
        }
    }

    #[allow(dead_code)]
    pub fn open_configure_in_popup(pr: PrMetadata, is_rereview: bool, cx: &mut App) {
        Self::open_configure_in_popup_with_options(pr, is_rereview, false, false, cx);
    }

    #[allow(dead_code)]
    pub fn open_configure_in_popup_manual(pr: PrMetadata, is_rereview: bool, cx: &mut App) {
        Self::open_configure_in_popup_with_options(pr, is_rereview, true, true, cx);
    }

    #[allow(dead_code)]
    fn open_configure_in_popup_with_options(
        pr: PrMetadata,
        is_rereview: bool,
        focus_repo: bool,
        skip_auto_clone_prompt: bool,
        cx: &mut App,
    ) {
        Self::open_popup(None, cx);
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
                        popup.open_configure_for_pr(
                            pr,
                            is_rereview,
                            focus_repo,
                            skip_auto_clone_prompt,
                            window,
                            cx,
                        );
                    });
                    window.activate_window();
                });
            }
        }
    }

    #[allow(dead_code)]
    pub fn has_review_window(pr_key: &PrKey, cx: &App) -> bool {
        cx.try_global::<Self>()
            .is_some_and(|wm| wm.review_windows.contains_key(pr_key))
    }

    pub fn get_last_selected_file(pr_key: &PrKey, cx: &App) -> Option<String> {
        cx.try_global::<Self>()
            .and_then(|wm| wm.last_selected_file.get(pr_key).cloned().flatten())
    }

    pub fn set_last_selected_file(pr_key: &PrKey, file: Option<String>, cx: &mut App) {
        if cx.has_global::<Self>() {
            cx.global_mut::<Self>()
                .last_selected_file
                .insert(pr_key.clone(), file);
        }
    }

    pub fn open_review_window(pr_key: PrKey, cx: &mut App) {
        if let Some(backend) = cx.try_global::<Self>().map(|wm| wm.backend.clone()) {
            let key_for_viewed = pr_key.clone();
            crate::infrastructure::runtime::runtime().spawn(async move {
                let _ = backend.mark_review_viewed(&key_for_viewed).await;
            });
        }

        if let Some((handle, _)) = cx
            .try_global::<Self>()
            .and_then(|wm| wm.review_windows.get(&pr_key).cloned())
        {
            #[cfg(target_os = "macos")]
            cx.activate(true);
            if handle
                .update(cx, |_, window, _| {
                    window.activate_window();
                })
                .is_ok()
            {
                return;
            }
        }

        let Some(backend) = cx.try_global::<Self>().map(|wm| wm.backend.clone()) else {
            return;
        };

        let bounds = Bounds::centered(None, size(px(1280.), px(840.)), cx);
        let mut options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(900.), px(600.))),
            ..TitleBar::window_options()
        };
        options.titlebar = Some(TitlebarOptions {
            title: Some(format!("PR #{} — Stitch Review", pr_key.pr_id).into()),
            ..TitleBar::title_bar_options()
        });

        #[cfg(target_os = "macos")]
        cx.activate(true);

        let key_for_build = pr_key.clone();
        let key_for_close = pr_key.clone();
        if let Ok((handle, view)) = gpui_kit::open_window(options, cx, move |window, cx| {
            let theme = Self::current_theme(cx);
            apply_theme_mode(theme, Some(window), cx);
            crate::branding::apply_window_icon(window);
            window.on_window_should_close(cx, move |window, cx| {
                WindowManager::unregister_review_window(&key_for_close, window.window_handle(), cx);
                true
            });
            cx.new(|cx| ReviewResultsWindow::new(key_for_build, backend.clone(), window, cx))
        }) && cx.has_global::<Self>()
        {
            cx.global_mut::<Self>()
                .review_windows
                .insert(pr_key, (handle, view));
        }
    }

    pub fn close_review_window(pr_key: &PrKey, window: &mut Window, cx: &mut App) {
        Self::unregister_review_window(pr_key, window.window_handle(), cx);
        window.remove_window();
    }

    pub fn open_settings_window(cx: &mut App) {
        if let Some((handle, _)) = cx
            .try_global::<Self>()
            .and_then(|wm| wm.settings_window.clone())
        {
            #[cfg(target_os = "macos")]
            cx.activate(true);
            if handle
                .update(cx, |_, window, _| {
                    window.activate_window();
                })
                .is_ok()
            {
                return;
            }
        }

        let Some(backend) = cx.try_global::<Self>().map(|wm| wm.backend.clone()) else {
            return;
        };

        let bounds = Bounds::centered(None, size(px(880.), px(760.)), cx);
        let mut options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(720.), px(560.))),
            ..TitleBar::window_options()
        };
        options.titlebar = Some(TitlebarOptions {
            title: Some("Stitch Review — Settings".into()),
            ..TitleBar::title_bar_options()
        });

        #[cfg(target_os = "macos")]
        cx.activate(true);

        if let Ok((handle, view)) = gpui_kit::open_window(options, cx, move |window, cx| {
            let theme = Self::current_theme(cx);
            apply_theme_mode(theme, Some(window), cx);
            crate::branding::apply_window_icon(window);
            window.on_window_should_close(cx, move |window, cx| {
                WindowManager::unregister_settings_window(window.window_handle(), cx);
                true
            });
            cx.new(|cx| SettingsWindow::new(backend.clone(), window, cx))
        }) && cx.has_global::<Self>()
        {
            cx.global_mut::<Self>().settings_window = Some((handle, view));
        }
    }

    pub fn open_settings_window_to_tab(tab: SettingsTab, cx: &mut App) {
        Self::open_settings_window(cx);
        let target = cx
            .try_global::<Self>()
            .and_then(|wm| wm.settings_window.clone());
        if let Some((handle, view)) = target {
            let _ = handle.update(cx, |_, window, cx| {
                view.update(cx, |win, cx| {
                    win.set_active_tab(tab, cx);
                });
                window.activate_window();
            });
        }
    }

    pub fn open_onboarding_window(open_popup_on_finish: bool, cx: &mut App) {
        if let Some((handle, _)) = cx
            .try_global::<Self>()
            .and_then(|wm| wm.onboarding_window.clone())
        {
            #[cfg(target_os = "macos")]
            cx.activate(true);
            if handle
                .update(cx, |_, window, _| {
                    window.activate_window();
                })
                .is_ok()
            {
                return;
            }
        }

        let Some(backend) = cx.try_global::<Self>().map(|wm| wm.backend.clone()) else {
            return;
        };

        let bounds = Bounds::centered(None, size(px(740.), px(640.)), cx);
        let mut options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(620.), px(520.))),
            ..TitleBar::window_options()
        };
        options.titlebar = Some(TitlebarOptions {
            title: Some("Stitch Review — Setup Wizard".into()),
            ..TitleBar::title_bar_options()
        });

        #[cfg(target_os = "macos")]
        cx.activate(true);

        let completed_flag = Arc::new(AtomicBool::new(false));
        let flag_for_close = completed_flag.clone();
        let backend_for_close = backend.clone();

        if let Ok((handle, view)) = gpui_kit::open_window(options, cx, move |window, cx| {
            let theme = Self::current_theme(cx);
            apply_theme_mode(theme, Some(window), cx);
            crate::branding::apply_window_icon(window);
            window.on_window_should_close(cx, move |window, cx| {
                WindowManager::unregister_onboarding_window(window.window_handle(), cx);
                if !flag_for_close.swap(true, Ordering::AcqRel) {
                    let b = backend_for_close.clone();
                    crate::infrastructure::runtime::runtime().spawn(async move {
                        if let Ok(mut s) = b.get_settings().await
                            && !s.onboarding_completed
                        {
                            s.onboarding_completed = true;
                            let _ = b.save_settings(s, SecretUpdates::default()).await;
                        }
                    });
                    if open_popup_on_finish {
                        cx.defer(|cx| {
                            WindowManager::open_popup(None, cx);
                        });
                    }
                }
                true
            });
            cx.new(|cx| {
                OnboardingWizardWindow::new(
                    backend.clone(),
                    open_popup_on_finish,
                    completed_flag,
                    window,
                    cx,
                )
            })
        }) && cx.has_global::<Self>()
        {
            cx.global_mut::<Self>().onboarding_window = Some((handle, view));
        }
    }

    pub fn close_onboarding_window(window: &mut Window, cx: &mut App) {
        Self::unregister_onboarding_window(window.window_handle(), cx);
        window.remove_window();
    }

    pub fn apply_theme(mode: ThemeMode, cx: &mut App) {
        if cx.has_global::<Self>() {
            cx.global_mut::<Self>().current_theme = mode;
        }
        apply_theme_mode(mode, None, cx);

        let mut handles: Vec<AnyWindowHandle> = Vec::new();
        if let Some(wm) = cx.try_global::<Self>() {
            if let Some((h, _)) = wm.tray_popup {
                handles.push(h);
            }
            if let Some((h, _)) = wm.settings_window {
                handles.push(h);
            }
            if let Some((h, _)) = wm.onboarding_window {
                handles.push(h);
            }
            for (h, _) in wm.review_windows.values() {
                handles.push(*h);
            }
        }
        for handle in handles {
            let _ = handle.update(cx, |_, window, cx| {
                apply_theme_mode(mode, Some(window), cx);
                window.refresh();
            });
        }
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

pub fn should_suppress_toggle_reopen(last_blur_dismiss_at: Option<Instant>, now: Instant) -> bool {
    last_blur_dismiss_at
        .is_some_and(|ts| now.saturating_duration_since(ts) < BLUR_TOGGLE_DEBOUNCE)
}

pub fn detect_taskbar_edge(full: Bounds<Pixels>, visible: Bounds<Pixels>) -> TaskbarEdge {
    if visible.origin.y > full.origin.y + px(1.) {
        TaskbarEdge::Top
    } else if visible.origin.x > full.origin.x + px(1.) {
        TaskbarEdge::Left
    } else if visible.origin.x + visible.size.width < full.origin.x + full.size.width - px(1.) {
        TaskbarEdge::Right
    } else {
        TaskbarEdge::Bottom
    }
}

pub fn compute_anchored_popup_bounds(
    popup_size: Size<Pixels>,
    display_full: Bounds<Pixels>,
    display_visible: Bounds<Pixels>,
    anchor_logical: Option<Bounds<Pixels>>,
    is_macos: bool,
) -> Bounds<Pixels> {
    let m = px(8.);
    let vis_left = display_visible.origin.x;
    let vis_top = display_visible.origin.y;
    let vis_right = display_visible.origin.x + display_visible.size.width;
    let vis_bottom = display_visible.origin.y + display_visible.size.height;

    let w = popup_size
        .width
        .min((display_visible.size.width - m * 2.0).max(px(200.)));
    let h = popup_size
        .height
        .min((display_visible.size.height - m * 2.0).max(px(200.)));

    let clamp_x = |x: Pixels| -> Pixels {
        let min_x = vis_left + m;
        let max_x = (vis_right - w - m).max(min_x);
        x.clamp(min_x, max_x)
    };
    let clamp_y = |y: Pixels| -> Pixels {
        let min_y = vis_top + m;
        let max_y = (vis_bottom - h - m).max(min_y);
        y.clamp(min_y, max_y)
    };

    let valid_anchor = anchor_logical.filter(|a| {
        if a.size.width <= px(0.) || a.size.height <= px(0.) {
            return false;
        }
        let center = a.center();
        let pad = px(64.);
        center.x >= display_full.origin.x - pad
            && center.x <= display_full.origin.x + display_full.size.width + pad
            && center.y >= display_full.origin.y - pad
            && center.y <= display_full.origin.y + display_full.size.height + pad
    });

    let origin = if is_macos {
        let y = clamp_y(vis_top + m);
        let x = match valid_anchor {
            Some(a) => clamp_x(a.origin.x + a.size.width * 0.5 - w * 0.5),
            None => clamp_x(vis_right - w - m),
        };
        point(x, y)
    } else {
        match detect_taskbar_edge(display_full, display_visible) {
            TaskbarEdge::Bottom => {
                let y = clamp_y(vis_bottom - h - m);
                let x = match valid_anchor {
                    Some(a) => clamp_x(a.origin.x + a.size.width * 0.5 - w * 0.5),
                    None => clamp_x(vis_right - w - m),
                };
                point(x, y)
            }
            TaskbarEdge::Top => {
                let y = clamp_y(vis_top + m);
                let x = match valid_anchor {
                    Some(a) => clamp_x(a.origin.x + a.size.width * 0.5 - w * 0.5),
                    None => clamp_x(vis_right - w - m),
                };
                point(x, y)
            }
            TaskbarEdge::Left => {
                let x = clamp_x(vis_left + m);
                let y = match valid_anchor {
                    Some(a) => clamp_y(a.origin.y + a.size.height * 0.5 - h * 0.5),
                    None => clamp_y(vis_bottom - h - m),
                };
                point(x, y)
            }
            TaskbarEdge::Right => {
                let x = clamp_x(vis_right - w - m);
                let y = match valid_anchor {
                    Some(a) => clamp_y(a.origin.y + a.size.height * 0.5 - h * 0.5),
                    None => clamp_y(vis_bottom - h - m),
                };
                point(x, y)
            }
        }
    };

    Bounds::new(origin, size(w, h))
}

fn resolve_tray_popup_placement(
    popup_size: Size<Pixels>,
    anchor: Option<TrayAnchor>,
    cx: &App,
) -> (Bounds<Pixels>, Option<DisplayId>) {
    let displays = cx.displays();
    let fallback_display = cx.primary_display();

    #[cfg(target_os = "windows")]
    {
        if let Some(a) = anchor.filter(TrayAnchor::is_valid) {
            let cx_phys = (a.rect_x + a.rect_w * 0.5).round() as i32;
            let cy_phys = (a.rect_y + a.rect_h * 0.5).round() as i32;
            let scale = windows_scale_for_point(cx_phys, cy_phys);
            let logical_anchor = Bounds::new(
                point(px(a.rect_x as f32 / scale), px(a.rect_y as f32 / scale)),
                size(px(a.rect_w as f32 / scale), px(a.rect_h as f32 / scale)),
            );
            let anchor_center = logical_anchor.center();
            let target_display = displays
                .into_iter()
                .find(|d| d.bounds().contains(&anchor_center))
                .or_else(|| fallback_display.clone());

            if let Some(display) = target_display {
                let bounds = compute_anchored_popup_bounds(
                    popup_size,
                    display.bounds(),
                    display.visible_bounds(),
                    Some(logical_anchor),
                    false,
                );
                return (bounds, Some(display.id()));
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(a) = anchor.filter(TrayAnchor::is_valid)
            && let Some((display, local_anchor)) = macos_resolve_anchor(a, &displays)
        {
            let bounds = compute_anchored_popup_bounds(
                popup_size,
                display.bounds(),
                display.visible_bounds(),
                Some(local_anchor),
                true,
            );
            return (bounds, Some(display.id()));
        }
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let _ = anchor;

    if let Some(display) = fallback_display {
        let bounds = compute_anchored_popup_bounds(
            popup_size,
            display.bounds(),
            display.visible_bounds(),
            None,
            cfg!(target_os = "macos"),
        );
        (bounds, Some(display.id()))
    } else {
        (Bounds::centered(None, popup_size, cx), None)
    }
}

#[cfg(target_os = "windows")]
fn windows_scale_for_point(x: i32, y: i32) -> f32 {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromPoint};
    use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForSystem, MDT_EFFECTIVE_DPI};

    unsafe {
        let monitor = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        if !monitor.is_null() {
            let mut dpi_x: u32 = 0;
            let mut dpi_y: u32 = 0;
            if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) == 0
                && dpi_x > 0
            {
                return dpi_x as f32 / 96.0;
            }
        }
        let sys_dpi = GetDpiForSystem();
        if sys_dpi > 0 {
            sys_dpi as f32 / 96.0
        } else {
            1.0
        }
    }
}

#[cfg(target_os = "macos")]
fn macos_resolve_anchor(
    anchor: TrayAnchor,
    displays: &[std::rc::Rc<dyn gpui_kit::PlatformDisplay>],
) -> Option<(std::rc::Rc<dyn gpui_kit::PlatformDisplay>, Bounds<Pixels>)> {
    use objc2_app_kit::NSScreen;
    use objc2_foundation::MainThreadMarker;

    let mtm = MainThreadMarker::new()?;
    let screens = NSScreen::screens(mtm);
    let count = screens.len();
    if count == 0 {
        return None;
    }

    let primary_h = screens.objectAtIndex(0).frame().size.height;

    for idx in 0..count {
        let screen = screens.objectAtIndex(idx);
        let scale = screen.backingScaleFactor();
        if scale <= 0.0 {
            continue;
        }
        let frame = screen.frame();
        // Convert AppKit bottom-left origin to CG top-left origin
        let cg_x = frame.origin.x;
        let cg_y = primary_h - frame.origin.y - frame.size.height;
        let cg_w = frame.size.width;
        let cg_h = frame.size.height;

        let anchor_cx = (anchor.rect_x + anchor.rect_w * 0.5) / scale;
        let anchor_cy = (anchor.rect_y + anchor.rect_h * 0.5) / scale;

        if anchor_cx >= cg_x - 8.0
            && anchor_cx <= cg_x + cg_w + 8.0
            && anchor_cy >= cg_y - 8.0
            && anchor_cy <= cg_y + cg_h + 8.0
        {
            let local_anchor = Bounds::new(
                point(
                    px((anchor.rect_x / scale - cg_x) as f32),
                    px((anchor.rect_y / scale - cg_y) as f32),
                ),
                size(
                    px((anchor.rect_w / scale) as f32),
                    px((anchor.rect_h / scale) as f32),
                ),
            );

            // Match GPUI display by size (within 2px tolerance) or index fallback.
            let matched = displays
                .iter()
                .find(|d| {
                    let b = d.bounds();
                    (b.size.width.as_f32() - cg_w as f32).abs() < 2.0
                        && (b.size.height.as_f32() - cg_h as f32).abs() < 2.0
                })
                .or_else(|| displays.get(idx))
                .cloned()?;

            return Some((matched, local_anchor));
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_taskbar_edge_identifies_all_four_edges_and_autohide() {
        let full = Bounds::new(point(px(0.), px(0.)), size(px(1920.), px(1080.)));

        let bottom_vis = Bounds::new(point(px(0.), px(0.)), size(px(1920.), px(1032.)));
        assert_eq!(detect_taskbar_edge(full, bottom_vis), TaskbarEdge::Bottom);

        let top_vis = Bounds::new(point(px(0.), px(48.)), size(px(1920.), px(1032.)));
        assert_eq!(detect_taskbar_edge(full, top_vis), TaskbarEdge::Top);

        let left_vis = Bounds::new(point(px(64.), px(0.)), size(px(1856.), px(1080.)));
        assert_eq!(detect_taskbar_edge(full, left_vis), TaskbarEdge::Left);

        let right_vis = Bounds::new(point(px(0.), px(0.)), size(px(1856.), px(1080.)));
        assert_eq!(detect_taskbar_edge(full, right_vis), TaskbarEdge::Right);

        // Auto-hide taskbar: visible == full defaults to Bottom
        assert_eq!(detect_taskbar_edge(full, full), TaskbarEdge::Bottom);
    }

    #[test]
    fn compute_anchored_popup_bounds_windows_bottom_top_left_right_and_overflow() {
        let popup = size(px(420.), px(640.));
        let full = Bounds::new(point(px(0.), px(0.)), size(px(1920.), px(1080.)));

        // Bottom taskbar with tray icon near x=1700
        let vis_bottom = Bounds::new(point(px(0.), px(0.)), size(px(1920.), px(1032.)));
        let anchor_bottom = Bounds::new(point(px(1700.), px(1040.)), size(px(24.), px(24.)));
        let b1 = compute_anchored_popup_bounds(popup, full, vis_bottom, Some(anchor_bottom), false);
        assert_eq!(b1.origin.y, px(1032. - 640. - 8.));
        assert_eq!(b1.origin.x, px(1492.)); // clamped to right edge (1920 - 420 - 8)

        // Centered above anchor when not near right edge
        let anchor_mid = Bounds::new(point(px(1200.), px(1040.)), size(px(24.), px(24.)));
        let b2 = compute_anchored_popup_bounds(popup, full, vis_bottom, Some(anchor_mid), false);
        assert_eq!(b2.origin.x, px(1200. + 12. - 210.));

        // Top taskbar
        let vis_top = Bounds::new(point(px(0.), px(48.)), size(px(1920.), px(1032.)));
        let b3 = compute_anchored_popup_bounds(popup, full, vis_top, None, false);
        assert_eq!(b3.origin.y, px(56.));
        assert_eq!(b3.origin.x, px(1920. - 420. - 8.));

        // Left taskbar
        let vis_left = Bounds::new(point(px(64.), px(0.)), size(px(1856.), px(1080.)));
        let b4 = compute_anchored_popup_bounds(popup, full, vis_left, None, false);
        assert_eq!(b4.origin.x, px(72.));
        assert_eq!(b4.origin.y, px(1080. - 640. - 8.));

        // Right taskbar
        let vis_right = Bounds::new(point(px(0.), px(0.)), size(px(1856.), px(1080.)));
        let b5 = compute_anchored_popup_bounds(popup, full, vis_right, None, false);
        assert_eq!(b5.origin.x, px(1856. - 420. - 8.));

        // Empty/zero-sized overflow tray rect falls back cleanly
        let zero_anchor = Bounds::new(point(px(0.), px(0.)), size(px(0.), px(0.)));
        let b6 = compute_anchored_popup_bounds(popup, full, vis_bottom, Some(zero_anchor), false);
        assert_eq!(b6.origin.x, px(1920. - 420. - 8.));
        assert_eq!(b6.origin.y, px(1032. - 640. - 8.));
    }

    #[test]
    fn compute_anchored_popup_bounds_macos_respects_notch_and_clamps_horizontally() {
        let popup = size(px(420.), px(640.));
        let full = Bounds::new(point(px(0.), px(0.)), size(px(1512.), px(982.)));
        let vis = Bounds::new(point(px(0.), px(37.)), size(px(1512.), px(945.)));

        let anchor_right = Bounds::new(point(px(1400.), px(4.)), size(px(28.), px(24.)));
        let b = compute_anchored_popup_bounds(popup, full, vis, Some(anchor_right), true);
        assert_eq!(b.origin.y, px(45.)); // 37 + 8
        assert_eq!(b.origin.x, px(1512. - 420. - 8.)); // clamped to right margin

        let anchor_mid = Bounds::new(point(px(1000.), px(4.)), size(px(28.), px(24.)));
        let b2 = compute_anchored_popup_bounds(popup, full, vis, Some(anchor_mid), true);
        assert_eq!(b2.origin.x, px(1000. + 14. - 210.));
    }

    #[test]
    fn compute_anchored_popup_bounds_clamps_on_small_displays() {
        let popup = size(px(420.), px(640.));
        let full = Bounds::new(point(px(0.), px(0.)), size(px(800.), px(600.)));
        let vis = Bounds::new(point(px(0.), px(0.)), size(px(800.), px(560.)));
        let b = compute_anchored_popup_bounds(popup, full, vis, None, false);
        assert_eq!(b.size.width, px(420.));
        assert_eq!(b.size.height, px(544.)); // 560 - 16
        assert_eq!(b.origin.y, px(8.));
    }

    #[test]
    fn blur_toggle_debounce_suppresses_immediate_reopen_only() {
        let now = Instant::now();
        assert!(!should_suppress_toggle_reopen(None, now));
        assert!(should_suppress_toggle_reopen(
            Some(now - Duration::from_millis(50)),
            now
        ));
        assert!(!should_suppress_toggle_reopen(
            Some(now - Duration::from_millis(300)),
            now
        ));
    }

    #[test]
    fn modal_guard_tracks_nested_scopes_and_cleans_up_on_drop() {
        let counter = Arc::new(AtomicUsize::new(0));
        let g1 = ModalGuard {
            counter: counter.clone(),
        };
        counter.fetch_add(1, Ordering::AcqRel);
        assert_eq!(counter.load(Ordering::Acquire), 1);

        {
            let _g2 = ModalGuard {
                counter: counter.clone(),
            };
            counter.fetch_add(1, Ordering::AcqRel);
            assert_eq!(counter.load(Ordering::Acquire), 2);
        }
        assert_eq!(counter.load(Ordering::Acquire), 1);
        drop(g1);
        assert_eq!(counter.load(Ordering::Acquire), 0);
    }
}
