#![cfg_attr(all(not(debug_assertions), target_os = "windows"), windows_subsystem = "windows")]

mod backend;
mod branding;
mod domain;
mod engine;
mod infrastructure;
mod ui;

use std::sync::Arc;

use tokio::sync::mpsc;

use crate::backend::live::LiveBackend;
use crate::backend::mock::MockBackend;
use crate::backend::{BackendEvent, ReviewBackend};
use crate::domain::{PrTab, ThemeMode};
use crate::infrastructure::runtime::{runtime, spawn_tokio};
use crate::ui::tray::{TrayAction, TrayController};
use crate::ui::window_manager::WindowManager;

fn main() {
    crate::infrastructure::notifications::register_platform_app_identity();
    let presence_guard = crate::infrastructure::presence::PresenceGuard::acquire();

    let mock_enabled = std::env::var("STITCH_REVIEW_MOCK")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let wizard_env_forced = std::env::var("STITCH_REVIEW_WIZARD")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    let (backend, initial_theme, should_show_wizard): (Arc<dyn ReviewBackend>, ThemeMode, bool) =
        if mock_enabled {
            let mock_backend = Arc::new(MockBackend::new());
            mock_backend.start_initial_demo();
            (mock_backend, ThemeMode::Auto, wizard_env_forced)
        } else {
            match LiveBackend::new() {
                Ok(live) => {
                    let live = Arc::new(live);
                    let initial_settings = runtime().block_on(live.get_settings()).ok();
                    let theme = initial_settings
                        .as_ref()
                        .map(|s| s.theme)
                        .unwrap_or(ThemeMode::Auto);
                    let show_wizard = wizard_env_forced
                        || initial_settings
                            .as_ref()
                            .is_some_and(|s| !s.onboarding_completed);
                    live.start_background_tasks();
                    (live, theme, show_wizard)
                }
                Err(err) => {
                    eprintln!(
                        "Error: failed to initialize LiveBackend ({err}); falling back to MockBackend."
                    );
                    let mock_backend = Arc::new(MockBackend::new());
                    mock_backend.start_initial_demo();
                    (mock_backend, ThemeMode::Auto, wizard_env_forced)
                }
            }
        };

    let initial_update_snapshot = runtime()
        .block_on(backend.get_update_snapshot())
        .unwrap_or_default();

    gpui_kit::application()
        .with_assets(branding::AppAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            branding::install_platform_app_icon();
            WindowManager::init(backend.clone(), initial_theme, initial_update_snapshot, cx);

            // Create system tray icon on the main thread inside run().
            let (tray_tx, mut tray_rx) = mpsc::unbounded_channel();
            match TrayController::new(tray_tx) {
                Ok(tray) => {
                    cx.set_quit_mode(gpui_kit::QuitMode::Explicit);
                    WindowManager::set_tray(tray, cx);
                }
                Err(err) => {
                    eprintln!("Warning: Failed to create system tray icon: {err}");
                }
            }

            // Handle tray icon & menu actions on the GPUI main thread.
            cx.spawn(async move |cx| {
                while let Some(action) = tray_rx.recv().await {
                    cx.update(|cx| match action {
                        TrayAction::TogglePopup(anchor) => WindowManager::toggle_popup(anchor, cx),
                        TrayAction::OpenPopup => WindowManager::open_popup(None, cx),
                        TrayAction::OpenSettings => WindowManager::open_settings_window(cx),
                        TrayAction::CheckForUpdates => {
                            WindowManager::check_for_updates_from_tray(cx)
                        }
                        TrayAction::OpenWizard => WindowManager::open_onboarding_window(false, cx),
                        TrayAction::Quit => cx.quit(),
                    });
                }
            })
            .detach();

            // Keep tray icon state & tooltip synced with backend events.
            let mut backend_rx = backend.subscribe();
            let backend_for_tray = backend.clone();
            cx.spawn(async move |cx| {
                while let Ok(ev) = backend_rx.recv().await {
                    if let BackendEvent::UpdateStatusChanged(snap) = ev {
                        cx.update(|cx| {
                            WindowManager::set_update_snapshot(snap, cx);
                        });
                        continue;
                    }
                    if matches!(
                        ev,
                        BackendEvent::PrListChanged
                            | BackendEvent::WorkerPoolChanged(_)
                            | BackendEvent::ReviewCompleted(_)
                            | BackendEvent::ReviewError { .. }
                    ) {
                        let b = backend_for_tray.clone();
                        let (ws, items) = spawn_tokio(async move {
                            tokio::join!(b.get_worker_status(), b.list_prs(PrTab::All))
                        })
                        .await;
                        let active_jobs = ws.as_ref().map(|w| w.active_jobs).unwrap_or(0);
                        let pending_jobs = ws.as_ref().map(|w| w.queued_jobs).unwrap_or(0);
                        let has_error = items
                            .map(|list| list.iter().any(|i| !i.is_hidden && i.last_error.is_some()))
                            .unwrap_or(false);
                        cx.update(|cx| {
                            WindowManager::set_worker_counts(active_jobs, pending_jobs, cx);
                            WindowManager::update_tray_status(
                                active_jobs,
                                pending_jobs,
                                has_error,
                                cx,
                            );
                        });
                    }
                }
            })
            .detach();

            if should_show_wizard {
                WindowManager::open_onboarding_window(true, cx);
            } else {
                // Open the Toolbox popup immediately on launch (also serves as tray fallback).
                WindowManager::open_popup(None, cx);
            }
        });

    drop(presence_guard);
}
