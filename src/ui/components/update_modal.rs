use std::sync::Arc;

use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, Size, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::{
    App, Entity, FontWeight, ParentElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px, relative,
};

use crate::backend::ReviewBackend;
use crate::infrastructure::constants::APP_VERSION;
use crate::infrastructure::runtime::spawn_tokio;
use crate::infrastructure::updater::{UpdateReleaseInfo, UpdateStatus};
use crate::ui::theme::{color_amber, color_amber_surface, color_red, color_red_surface};
use crate::ui::window_manager::UpdateUiState;

fn format_bytes_mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

fn release_info_from_status(status: &UpdateStatus) -> Option<&UpdateReleaseInfo> {
    match status {
        UpdateStatus::Available { info, .. }
        | UpdateStatus::Downloading { info, .. }
        | UpdateStatus::ReadyToInstall { info, .. }
        | UpdateStatus::Installing { info } => Some(info),
        UpdateStatus::Error { info, .. } => info.as_ref(),
        _ => None,
    }
}

/// Triggers silent NSIS installation on Tokio and quits the application on success.
pub fn trigger_install_ready_update(
    backend: Arc<dyn ReviewBackend>,
    window: &mut Window,
    cx: &mut App,
) {
    window
        .spawn(cx, async move |cx| {
            let res = spawn_tokio(async move { backend.install_ready_update().await }).await;
            if res.is_ok() {
                let _ = cx.update(|_, cx| {
                    cx.quit();
                });
            }
        })
        .detach();
}

/// Opens the Update Details dialog showing version comparison, GitHub release notes link,
/// download progress, active-review warning, and contextual install/download actions.
pub fn open_update_modal(
    backend: Arc<dyn ReviewBackend>,
    update_state: Entity<UpdateUiState>,
    window: &mut Window,
    cx: &mut App,
) {
    let dialog_width = (window.viewport_size().width - px(32.))
        .min(px(500.))
        .max(px(340.));

    window.open_dialog(cx, move |dialog, _window, cx| {
        let ui_state = update_state.read(cx);
        let status = ui_state.snapshot.status.clone();
        let can_auto_install_mode = ui_state.snapshot.can_auto_install;
        let active_jobs = ui_state.active_jobs;
        let queued_jobs = ui_state.queued_jobs;
        let has_active_reviews = active_jobs > 0 || queued_jobs > 0;
        let theme = cx.theme();
        let amber = color_amber();
        let amber_bg = color_amber_surface();
        let red = color_red();
        let red_bg = color_red_surface();
        let mono_font = theme.mono_font_family.clone();

        let is_installing = matches!(status, UpdateStatus::Installing { .. });
        let info_opt = release_info_from_status(&status).cloned();

        let mut body = v_flex().gap_3().text_sm().text_color(theme.foreground);

        if let Some(info) = info_opt.as_ref() {
            let release_url = info.release_url.clone();
            body = body.child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.sidebar)
                    .child(
                        h_flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .font_family(mono_font.clone())
                                    .text_xs()
                                    .child(
                                        div()
                                            .text_color(theme.muted_foreground)
                                            .child(format!("Current: v{APP_VERSION}")),
                                    )
                                    .child(div().text_color(theme.muted_foreground).child("→"))
                                    .child(
                                        div()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.foreground)
                                            .child(format!("Latest: v{}", info.version)),
                                    ),
                            )
                            .child(
                                Button::new("update-modal-release-notes")
                                    .ghost()
                                    .xsmall()
                                    .icon(Icon::new(LucideIcon::ExternalLink).xsmall())
                                    .label("View Release Notes on GitHub")
                                    .on_click(move |_, _, cx| {
                                        cx.open_url(&release_url);
                                    }),
                            ),
                    ),
            );
        }

        match &status {
            UpdateStatus::Available {
                can_auto_install, ..
            } => {
                let msg = if *can_auto_install {
                    "A new version of Stitch Review is available to download and install."
                } else {
                    "A new version of Stitch Review is available on GitHub Releases."
                };
                body = body.child(div().text_xs().text_color(theme.muted_foreground).child(msg));
            }
            UpdateStatus::Downloading {
                downloaded_bytes,
                total_bytes,
                ..
            } => {
                let fraction = match total_bytes {
                    Some(total) if *total > 0 => {
                        (*downloaded_bytes as f32 / *total as f32).clamp(0.02, 1.0)
                    }
                    _ => 0.35,
                };
                let progress_text = match total_bytes {
                    Some(total) if *total > 0 => format!(
                        "{} / {} ({:.0}%)",
                        format_bytes_mb(*downloaded_bytes),
                        format_bytes_mb(*total),
                        (*downloaded_bytes as f64 / *total as f64) * 100.0
                    ),
                    _ => format!("{} downloaded...", format_bytes_mb(*downloaded_bytes)),
                };
                body = body.child(
                    v_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("Downloading update in the background. You can close this dialog and keep working."),
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(6.))
                                .rounded_full()
                                .bg(theme.secondary)
                                .overflow_hidden()
                                .child(
                                    div()
                                        .w(relative(fraction))
                                        .h_full()
                                        .bg(theme.primary),
                                ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_family(mono_font)
                                .text_color(theme.muted_foreground)
                                .child(progress_text),
                        ),
                );
            }
            UpdateStatus::ReadyToInstall { .. } => {
                body = body.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("The installer has been downloaded and verified. Restart Stitch Review to apply the update."),
                );
                if has_active_reviews {
                    body = body.child(
                        h_flex()
                            .p_2p5()
                            .gap_2()
                            .items_start()
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(amber)
                            .bg(amber_bg)
                            .child(
                                Icon::new(LucideIcon::TriangleAlert)
                                    .small()
                                    .text_color(amber),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(theme.foreground)
                                    .child(format!(
                                        "Restarting now will cancel in-progress or queued reviews ({active_jobs} reviewing, {queued_jobs} queued)."
                                    )),
                            ),
                    );
                }
            }
            UpdateStatus::Installing { .. } => {
                body = body.child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(Spinner::new().small())
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("Preparing update installer..."),
                        ),
                );
            }
            UpdateStatus::Error { message, .. } => {
                body = body.child(
                    div()
                        .p_2p5()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(red)
                        .bg(red_bg)
                        .text_xs()
                        .text_color(theme.foreground)
                        .child(message.clone()),
                );
            }
            UpdateStatus::UpToDate { .. } => {
                body = body.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!("Stitch Review v{APP_VERSION} is up to date.")),
                );
            }
            UpdateStatus::Checking => {
                body = body.child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(Spinner::new().small())
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("Checking for updates..."),
                        ),
                );
            }
            UpdateStatus::Idle | UpdateStatus::Disabled { .. } => {}
        }

        let footer_left = if let Some(info) = info_opt.as_ref() {
            if matches!(
                status,
                UpdateStatus::Available { .. } | UpdateStatus::ReadyToInstall { .. }
            ) {
                let ver = info.version.clone();
                let backend_skip = backend.clone();
                Some(
                    Button::new("update-modal-skip")
                        .ghost()
                        .label("Skip this version")
                        .on_click(move |_, window, cx| {
                            let b = backend_skip.clone();
                            let v = ver.clone();
                            drop(spawn_tokio(async move {
                                let _ = b.skip_update_version(v).await;
                            }));
                            window.close_dialog(cx);
                        }),
                )
            } else {
                None
            }
        } else {
            None
        };

        let mut footer_right = h_flex().gap_2();

        match &status {
            UpdateStatus::ReadyToInstall { .. } => {
                let backend_install = backend.clone();
                let install_label = if has_active_reviews {
                    "Force Restart & Install"
                } else {
                    "Restart & Install"
                };
                footer_right = footer_right
                    .child(
                        Button::new("update-modal-later")
                            .ghost()
                            .label("Later")
                            .on_click(|_, window, cx| {
                                window.close_dialog(cx);
                            }),
                    )
                    .child(
                        Button::new("update-modal-install")
                            .primary()
                            .icon(Icon::new(LucideIcon::RefreshCw).small())
                            .label(install_label)
                            .on_click(move |_, window, cx| {
                                trigger_install_ready_update(backend_install.clone(), window, cx);
                            }),
                    );
            }
            UpdateStatus::Available {
                info,
                can_auto_install,
            } => {
                footer_right = footer_right.child(
                    Button::new("update-modal-later")
                        .ghost()
                        .label("Later")
                        .on_click(|_, window, cx| {
                            window.close_dialog(cx);
                        }),
                );
                if *can_auto_install {
                    let info_dl = info.clone();
                    let backend_dl = backend.clone();
                    footer_right = footer_right.child(
                        Button::new("update-modal-download")
                            .primary()
                            .icon(Icon::new(LucideIcon::Download).small())
                            .label("Download Update")
                            .on_click(move |_, _, _| {
                                let b = backend_dl.clone();
                                let i = info_dl.clone();
                                drop(spawn_tokio(async move {
                                    let _ = b.download_update(i).await;
                                }));
                            }),
                    );
                } else {
                    let url = info.release_url.clone();
                    footer_right = footer_right.child(
                        Button::new("update-modal-open-release")
                            .primary()
                            .icon(Icon::new(LucideIcon::ExternalLink).small())
                            .label("Open Release Page")
                            .on_click(move |_, window, cx| {
                                cx.open_url(&url);
                                window.close_dialog(cx);
                            }),
                    );
                }
            }
            UpdateStatus::Error { info, .. } => {
                let backend_retry = backend.clone();
                let info_retry = info.clone();
                let can_retry_download = info_retry
                    .as_ref()
                    .is_some_and(|i| i.asset.is_some() && can_auto_install_mode);
                footer_right = footer_right
                    .child(
                        Button::new("update-modal-close")
                            .ghost()
                            .label("Close")
                            .on_click(|_, window, cx| {
                                window.close_dialog(cx);
                            }),
                    )
                    .when_some(info.as_ref().map(|i| i.release_url.clone()), |row, url| {
                        row.child(
                            Button::new("update-modal-error-release")
                                .ghost()
                                .icon(Icon::new(LucideIcon::ExternalLink).small())
                                .label("Open Release Page")
                                .on_click(move |_, _, cx| {
                                    cx.open_url(&url);
                                }),
                        )
                    })
                    .child(
                        Button::new("update-modal-retry")
                            .primary()
                            .icon(Icon::new(LucideIcon::RefreshCw).small())
                            .label("Retry")
                            .on_click(move |_, _, _| {
                                let b = backend_retry.clone();
                                if can_retry_download {
                                    if let Some(ref info) = info_retry {
                                        let i = info.clone();
                                        drop(spawn_tokio(async move {
                                            let _ = b.download_update(i).await;
                                        }));
                                    }
                                } else {
                                    drop(spawn_tokio(async move {
                                        let _ = b.check_for_updates(true).await;
                                    }));
                                }
                            }),
                    );
            }
            UpdateStatus::Installing { .. } => {}
            _ => {
                footer_right = footer_right.child(
                    Button::new("update-modal-close")
                        .primary()
                        .label("Close")
                        .on_click(|_, window, cx| {
                            window.close_dialog(cx);
                        }),
                );
            }
        }

        dialog
            .w(dialog_width)
            .overlay_closable(!is_installing)
            .close_button(!is_installing)
            .title(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Icon::new(LucideIcon::Download)
                            .with_size(Size::Medium)
                            .text_color(theme.primary),
                    )
                    .child("Update Stitch Review"),
            )
            .child(body)
            .footer(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .child(div().when_some(footer_left, |slot, btn| slot.child(btn)))
                    .child(footer_right),
            )
    });
}
