use std::borrow::Cow;

use gpui_kit::assets::AllAssets;
use gpui_kit::{AssetSource, Result, SharedString};

/// Application asset source delegating Lucide and GPUI Kit icons to `AllAssets`.
#[derive(Clone, Copy, Debug, Default)]
pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        AllAssets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        AllAssets.list(path)
    }
}

/// Visual state reflected on the system tray icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayVisualState {
    Idle,
    Active,
    Attention,
}

/// Generates a crisp 32x32 RGBA tray icon with an optional active/attention indicator dot.
pub fn build_tray_icon(state: TrayVisualState) -> anyhow::Result<tray_icon::Icon> {
    const SIZE: usize = 32;
    let mut rgba = vec![0u8; SIZE * SIZE * 4];

    for y in 0..SIZE {
        for x in 0..SIZE {
            let idx = (y * SIZE + x) * 4;
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;

            // Rounded square background: [3..29] x [3..29], corner radius 6
            let inside_bg = in_rounded_rect(fx, fy, 3.0, 3.0, 29.0, 29.0, 6.0);

            if inside_bg {
                // Dark slate base
                rgba[idx] = 32;
                rgba[idx + 1] = 37;
                rgba[idx + 2] = 48;
                rgba[idx + 3] = 255;

                // Crisp stylized PR / Stitch glyph in white:
                // Left vertical branch line + node circles + right merge arc
                let left_stem = (9.5..=12.5).contains(&fx) && (9.0..=23.0).contains(&fy);
                let top_left_node = dist_sq(fx, fy, 11.0, 10.5) <= 2.6 * 2.6;
                let bot_left_node = dist_sq(fx, fy, 11.0, 21.5) <= 2.6 * 2.6;
                let right_node = dist_sq(fx, fy, 21.0, 16.0) <= 2.6 * 2.6;
                let branch_arm = (11.0..=21.0).contains(&fx)
                    && (fy - (10.5 + (fx - 11.0) * 0.55)).abs() <= 1.35;

                if left_stem || top_left_node || bot_left_node || right_node || branch_arm {
                    rgba[idx] = 244;
                    rgba[idx + 1] = 247;
                    rgba[idx + 2] = 255;
                    rgba[idx + 3] = 255;
                }
            }

            // Status dot in top-right corner for Active (blue) / Attention (red)
            if state != TrayVisualState::Idle {
                let d2 = dist_sq(fx, fy, 25.5, 6.5);
                if d2 <= 4.8 * 4.8 {
                    if d2 <= 3.3 * 3.3 {
                        match state {
                            TrayVisualState::Active => {
                                rgba[idx] = 56;
                                rgba[idx + 1] = 148;
                                rgba[idx + 2] = 255;
                                rgba[idx + 3] = 255;
                            }
                            TrayVisualState::Attention => {
                                rgba[idx] = 235;
                                rgba[idx + 1] = 68;
                                rgba[idx + 2] = 68;
                                rgba[idx + 3] = 255;
                            }
                            TrayVisualState::Idle => {}
                        }
                    } else {
                        // Subtle dark ring around dot for contrast
                        rgba[idx] = 20;
                        rgba[idx + 1] = 22;
                        rgba[idx + 2] = 28;
                        rgba[idx + 3] = 255;
                    }
                }
            }
        }
    }

    Ok(tray_icon::Icon::from_rgba(rgba, SIZE as u32, SIZE as u32)?)
}

fn dist_sq(x1: f32, y1: f32, x2: f32, y2: f32) -> f32 {
    let dx = x1 - x2;
    let dy = y1 - y2;
    dx * dx + dy * dy
}

fn in_rounded_rect(x: f32, y: f32, left: f32, top: f32, right: f32, bottom: f32, r: f32) -> bool {
    if x < left || x > right || y < top || y > bottom {
        return false;
    }
    let cx = if x < left + r {
        left + r
    } else if x > right - r {
        right - r
    } else {
        return true;
    };
    let cy = if y < top + r {
        top + r
    } else if y > bottom - r {
        bottom - r
    } else {
        return true;
    };
    dist_sq(x, y, cx, cy) <= r * r
}
