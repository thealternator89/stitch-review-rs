mod backend;
mod branding;
mod domain;
mod infrastructure;
mod ui;

use std::sync::Arc;

use tokio::sync::mpsc;

use crate::backend::mock::MockBackend;
use crate::backend::{BackendEvent, ReviewBackend};
use crate::domain::{PrTab, ThemeMode};
use crate::infrastructure::runtime::spawn_tokio;
use crate::ui::tray::{TrayAction, TrayController};
use crate::ui::window_manager::WindowManager;

fn main() {
    let mock_enabled = std::env::var("STITCH_REVIEW_MOCK")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(true);
    if !mock_enabled {
        eprintln!("Note: Milestone 1 runs with MockBackend (STITCH_REVIEW_MOCK=1).");
    }

    let mock_backend = Arc::new(MockBackend::new());
    mock_backend.start_initial_demo();
    let backend: Arc<dyn ReviewBackend> = mock_backend;

    gpui_kit::application()
        .with_assets(branding::AppAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            WindowManager::init(backend.clone(), ThemeMode::Auto, cx);

            // Create system tray icon on the main thread inside run().
            let (tray_tx, mut tray_rx) = mpsc::unbounded_channel();
            match TrayController::new(tray_tx) {
                Ok(tray) => {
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
                        TrayAction::TogglePopup => WindowManager::toggle_popup(cx),
                        TrayAction::OpenPopup => WindowManager::open_popup(cx),
                        TrayAction::OpenSettings => WindowManager::open_settings_window(cx),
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
                            .map(|list| list.iter().any(|i| i.last_error.is_some()))
                            .unwrap_or(false);
                        cx.update(|cx| {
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

            // Open the Toolbox popup immediately on launch (also serves as tray fallback).
            WindowManager::open_popup(cx);
        });
}
