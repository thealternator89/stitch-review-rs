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

/// Generates an RGBA buffer of size `size x size` for the app/tray icon.
pub fn render_app_icon_rgba(size: usize, state: TrayVisualState) -> Vec<u8> {
    let mut rgba = vec![0u8; size * size * 4];
    if size == 0 {
        return rgba;
    }

    let scale = 32.0 / size as f32;
    for y in 0..size {
        for x in 0..size {
            let idx = (y * size + x) * 4;
            let fx = (x as f32 + 0.5) * scale;
            let fy = (y as f32 + 0.5) * scale;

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

    rgba
}

/// Generates a crisp 32x32 RGBA tray icon with an optional active/attention indicator dot.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn build_tray_icon(state: TrayVisualState) -> anyhow::Result<tray_icon::Icon> {
    const SIZE: usize = 32;
    let rgba = render_app_icon_rgba(SIZE, state);
    Ok(tray_icon::Icon::from_rgba(rgba, SIZE as u32, SIZE as u32)?)
}

/// Pure-Rust uncompressed RGBA PNG encoder (zero external image/deflate dependencies).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn encode_rgba_to_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let row_bytes = width as usize * 4;
    let expected_len = row_bytes.saturating_mul(height as usize);
    debug_assert_eq!(rgba.len(), expected_len);

    let mut raw_scanlines = Vec::with_capacity((row_bytes + 1) * height as usize);
    for y in 0..height as usize {
        raw_scanlines.push(0); // filter type 0 (None)
        let start = y * row_bytes;
        let end = start + row_bytes;
        if end <= rgba.len() {
            raw_scanlines.extend_from_slice(&rgba[start..end]);
        } else {
            raw_scanlines.resize(raw_scanlines.len() + row_bytes, 0);
        }
    }

    // Wrap raw scanlines in zlib container with uncompressed DEFLATE stored blocks (max 65535 bytes each).
    let mut zlib = Vec::with_capacity(raw_scanlines.len() + 32);
    zlib.push(0x78); // CMF: deflate, 32K window
    zlib.push(0x01); // FLG: no dict, fastest compression, FCHECK valid (0x7801 % 31 == 0)

    let mut offset = 0;
    if raw_scanlines.is_empty() {
        zlib.push(0x01); // BFINAL=1, BTYPE=00
        zlib.extend_from_slice(&0u16.to_le_bytes());
        zlib.extend_from_slice(&(!0u16).to_le_bytes());
    } else {
        while offset < raw_scanlines.len() {
            let chunk_len = (raw_scanlines.len() - offset).min(65535);
            let is_final = offset + chunk_len >= raw_scanlines.len();
            zlib.push(if is_final { 0x01 } else { 0x00 });
            let len_u16 = chunk_len as u16;
            zlib.extend_from_slice(&len_u16.to_le_bytes());
            zlib.extend_from_slice(&(!len_u16).to_le_bytes());
            zlib.extend_from_slice(&raw_scanlines[offset..offset + chunk_len]);
            offset += chunk_len;
        }
    }

    let adler = adler32(&raw_scanlines);
    zlib.extend_from_slice(&adler.to_be_bytes());

    let mut png = Vec::with_capacity(64 + zlib.len());
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(6); // color type 6 = RGBA
    ihdr.push(0); // compression method
    ihdr.push(0); // filter method
    ihdr.push(0); // interlace method
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    write_png_chunk(&mut png, b"IDAT", &zlib);
    write_png_chunk(&mut png, b"IEND", &[]);

    png
}

fn write_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let mut crc = 0xFFFF_FFFFu32;
    for &b in chunk_type.iter().chain(data.iter()) {
        crc = crc32_step(crc, b);
    }
    out.extend_from_slice(&(!crc).to_be_bytes());
}

fn crc32_step(mut crc: u32, byte: u8) -> u32 {
    crc ^= byte as u32;
    for _ in 0..8 {
        let mask = (crc & 1).wrapping_neg();
        crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
    }
    crc
}

fn adler32(data: &[u8]) -> u32 {
    const MOD_ADLER: u32 = 65521;
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in data {
        a = (a + byte as u32) % MOD_ADLER;
        b = (b + a) % MOD_ADLER;
    }
    (b << 16) | a
}

/// Sets the platform application icon (e.g. macOS Dock icon) on the main thread.
pub fn install_platform_app_icon() {
    #[cfg(target_os = "macos")]
    {
        use objc2::AnyThread;
        use objc2_app_kit::{NSApplication, NSImage};
        use objc2_foundation::{MainThreadMarker, NSData};

        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let rgba = render_app_icon_rgba(128, TrayVisualState::Idle);
        let png = encode_rgba_to_png(128, 128, &rgba);
        let data = NSData::with_bytes(&png);
        if let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) {
            let app = NSApplication::sharedApplication(mtm);
            unsafe {
                app.setApplicationIconImage(Some(&image));
            }
        }
    }
}

#[cfg(any(target_os = "windows", test))]
const WINDOWS_APP_ICON_RESOURCE_ID: u16 = 1;

/// Applies the DPI-appropriate application icon (`ICON_BIG` and `ICON_SMALL`) to a window.
pub fn apply_window_icon(window: &gpui_kit::Window) {
    #[cfg(target_os = "windows")]
    apply_windows_window_icon(window);
    #[cfg(not(target_os = "windows"))]
    let _ = window;
}

#[cfg(target_os = "windows")]
fn apply_windows_window_icon(window: &gpui_kit::Window) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Foundation::{HMODULE, HWND};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, HICON, ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED,
        LoadImageW, SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON, SendMessageW, WM_SETICON,
    };

    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return;
    };
    let hwnd = win32.hwnd.get() as HWND;
    if hwnd.is_null() {
        return;
    }

    let hmodule: HMODULE = unsafe { GetModuleHandleW(std::ptr::null()) };
    if hmodule.is_null() {
        return;
    }

    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let (big_w, big_h, small_w, small_h) = if dpi > 0 {
        unsafe {
            (
                GetSystemMetricsForDpi(SM_CXICON, dpi),
                GetSystemMetricsForDpi(SM_CYICON, dpi),
                GetSystemMetricsForDpi(SM_CXSMICON, dpi),
                GetSystemMetricsForDpi(SM_CYSMICON, dpi),
            )
        }
    } else {
        unsafe {
            (
                GetSystemMetrics(SM_CXICON),
                GetSystemMetrics(SM_CYICON),
                GetSystemMetrics(SM_CXSMICON),
                GetSystemMetrics(SM_CYSMICON),
            )
        }
    };

    let icon_res_id = WINDOWS_APP_ICON_RESOURCE_ID as usize as *const u16;
    let load_icon = |w: i32, h: i32| -> HICON {
        let mut icon = if w > 0 && h > 0 {
            unsafe { LoadImageW(hmodule, icon_res_id, IMAGE_ICON, w, h, LR_SHARED) }
        } else {
            std::ptr::null_mut()
        };
        if icon.is_null() {
            icon = unsafe {
                LoadImageW(
                    hmodule,
                    icon_res_id,
                    IMAGE_ICON,
                    0,
                    0,
                    LR_DEFAULTSIZE | LR_SHARED,
                )
            };
        }
        icon as HICON
    };

    // LR_SHARED handles are owned by Windows for the module lifetime; never call DestroyIcon.
    let big_icon = load_icon(big_w, big_h);
    if !big_icon.is_null() {
        unsafe {
            SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, big_icon as isize);
        }
    }

    let small_icon = load_icon(small_w, small_h);
    if !small_icon.is_null() {
        unsafe {
            SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, small_icon as isize);
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_app_icon_rgba_and_png_encoding_produce_valid_png() {
        let rgba = render_app_icon_rgba(64, TrayVisualState::Active);
        assert_eq!(rgba.len(), 64 * 64 * 4);

        let png = encode_rgba_to_png(64, 64, &rgba);
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(&png[12..16], b"IHDR");
        let width = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
        let height = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
        assert_eq!(width, 64);
        assert_eq!(height, 64);
        assert!(png.windows(4).any(|w| w == b"IDAT"));
        assert!(png.ends_with(&[0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82]));
    }

    #[test]
    fn windows_rc_and_ico_define_expected_resource_and_sizes() {
        let rc = include_str!("../assets/stitch-review.rc");
        let expected_line = format!("{WINDOWS_APP_ICON_RESOURCE_ID} ICON \"icon.ico\"");
        assert!(
            rc.lines().any(|line| line.trim() == expected_line),
            "expected '{expected_line}' in assets/stitch-review.rc"
        );

        let ico = include_bytes!("../assets/icon.ico");
        assert!(ico.len() >= 6);
        let reserved = u16::from_le_bytes([ico[0], ico[1]]);
        let icon_type = u16::from_le_bytes([ico[2], ico[3]]);
        let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
        assert_eq!(reserved, 0);
        assert_eq!(icon_type, 1);
        assert!(count >= 2);
        assert!(ico.len() >= 6 + count * 16);

        let mut sizes = Vec::with_capacity(count);
        for i in 0..count {
            let entry = &ico[6 + i * 16..6 + (i + 1) * 16];
            let w = if entry[0] == 0 { 256 } else { u16::from(entry[0]) };
            let h = if entry[1] == 0 { 256 } else { u16::from(entry[1]) };
            sizes.push((w, h));
        }
        assert!(sizes.contains(&(16, 16)), "icon.ico missing 16x16 entry: {sizes:?}");
        assert!(sizes.contains(&(32, 32)), "icon.ico missing 32x32 entry: {sizes:?}");
    }
}
