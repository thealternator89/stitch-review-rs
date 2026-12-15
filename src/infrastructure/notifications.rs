#[cfg(any(target_os = "windows", test))]
use std::path::{Path, PathBuf};

use crate::domain::PrMetadata;
#[cfg(target_os = "windows")]
use crate::infrastructure::constants::APP_DISPLAY_NAME;
#[cfg(any(target_os = "windows", test))]
use crate::infrastructure::constants::WINDOWS_APP_USER_MODEL_ID;

#[cfg(any(target_os = "windows", test))]
const NOTIFICATION_ICON_PNG: &[u8] = include_bytes!("../../assets/icon.png");

/// Registers the Windows AppUserModelID and notification branding at process startup.
///
/// Must be called early in `main()` before creating any windows so
/// `SetCurrentProcessExplicitAppUserModelID` takes effect for the process.
/// No-op on non-Windows platforms.
pub fn register_platform_app_identity() {
    #[cfg(target_os = "windows")]
    if let Err(err) = register_windows_app_identity() {
        eprintln!("Warning: failed to register Windows notification identity: {err}");
    }
}

#[cfg(any(target_os = "windows", test))]
fn windows_aumid_registry_subkey(app_id: &str) -> String {
    format!("Software\\Classes\\AppUserModelId\\{app_id}")
}

#[cfg(any(target_os = "windows", test))]
fn encode_wide_nul(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(any(target_os = "windows", test))]
fn ensure_notification_icon_at(exe_dir: Option<&Path>, data_dir: &Path) -> std::io::Result<PathBuf> {
    if let Some(dir) = exe_dir {
        let installed_icon = dir.join("icon.png");
        if installed_icon.is_file() {
            return Ok(installed_icon);
        }
    }

    let target = data_dir.join("icon.png");
    let needs_write = match std::fs::read(&target) {
        Ok(existing) => existing != NOTIFICATION_ICON_PNG,
        Err(_) => true,
    };
    if needs_write {
        std::fs::create_dir_all(data_dir)?;
        std::fs::write(&target, NOTIFICATION_ICON_PNG)?;
    }
    Ok(target)
}

#[cfg(target_os = "windows")]
fn register_windows_app_identity() -> anyhow::Result<()> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, RegCloseKey, RegCreateKeyExW,
    };
    use windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;

    let app_id_wide = encode_wide_nul(WINDOWS_APP_USER_MODEL_ID);
    let hr = unsafe { SetCurrentProcessExplicitAppUserModelID(app_id_wide.as_ptr()) };
    if hr < 0 {
        eprintln!(
            "Warning: SetCurrentProcessExplicitAppUserModelID failed with HRESULT 0x{:08X}",
            hr as u32
        );
    }

    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let data_dir = crate::infrastructure::settings::default_data_local_dir();
    let icon_path = ensure_notification_icon_at(exe_dir.as_deref(), &data_dir)?;

    let subkey = windows_aumid_registry_subkey(WINDOWS_APP_USER_MODEL_ID);
    let subkey_wide = encode_wide_nul(&subkey);
    let mut hkey: HKEY = std::ptr::null_mut();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey_wide.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            std::ptr::null(),
            &mut hkey,
            std::ptr::null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        anyhow::bail!("RegCreateKeyExW failed with error code {status}");
    }

    let write_res = (|| -> anyhow::Result<()> {
        set_reg_sz(hkey, "DisplayName", APP_DISPLAY_NAME)?;
        if let Some(icon_str) = icon_path.to_str() {
            set_reg_sz(hkey, "IconUri", icon_str)?;
        }
        Ok(())
    })();

    unsafe {
        RegCloseKey(hkey);
    }
    write_res
}

#[cfg(target_os = "windows")]
fn set_reg_sz(
    hkey: windows_sys::Win32::System::Registry::HKEY,
    name: &str,
    value: &str,
) -> anyhow::Result<()> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{REG_SZ, RegSetValueExW};

    let name_wide = encode_wide_nul(name);
    let value_wide = encode_wide_nul(value);
    let cbdata = u32::try_from(value_wide.len() * std::mem::size_of::<u16>())?;
    let status = unsafe {
        RegSetValueExW(
            hkey,
            name_wide.as_ptr(),
            0,
            REG_SZ,
            value_wide.as_ptr().cast::<u8>(),
            cbdata,
        )
    };
    if status != ERROR_SUCCESS {
        anyhow::bail!("RegSetValueExW({name}) failed with error code {status}");
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct NotificationService {
    enabled: bool,
}

impl Default for NotificationService {
    fn default() -> Self {
        Self::enabled()
    }
}

impl NotificationService {
    pub fn enabled() -> Self {
        Self { enabled: true }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn disabled() -> Self {
        Self { enabled: false }
    }

    pub fn show(&self, title: impl Into<String>, body: impl Into<String>) {
        if !self.enabled {
            return;
        }
        let title = title.into();
        let body = body.into();
        std::thread::spawn(move || {
            let mut notification = notify_rust::Notification::new();
            notification.summary(&title).body(&body);
            #[cfg(target_os = "windows")]
            notification.app_id(WINDOWS_APP_USER_MODEL_ID);
            if let Err(err) = notification.show() {
                eprintln!("Desktop notification failed: {err}");
            }
        });
    }

    pub fn notify_review_completed(&self, pr: &PrMetadata, active_comment_count: usize) {
        let title = format!("Review Complete — PR #{}", pr.id);
        let noun = if active_comment_count == 1 {
            "comment"
        } else {
            "comments"
        };
        let body = format!(
            "{} ({}): {} {noun} ready.",
            pr.repository_name, pr.title, active_comment_count
        );
        self.show(title, body);
    }

    pub fn notify_review_failed(&self, pr: &PrMetadata, error_message: &str) {
        let title = format!("Review Failed — PR #{}", pr.id);
        let body = format!("{}: {}", pr.repository_name, error_message);
        self.show(title, body);
    }

    pub fn notify_pr_assigned(&self, pr: &PrMetadata, queued_for_auto_review: bool) {
        let title = format!("New PR Assigned — PR #{}", pr.id);
        let body = if queued_for_auto_review {
            format!("{} ({}) — queued for auto-review.", pr.repository_name, pr.title)
        } else {
            format!(
                "{} ({}) — open Stitch Review to configure and review.",
                pr.repository_name, pr.title
            )
        };
        self.show(title, body);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(label: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock after epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "stitch-review-notif-{label}-{}-{unique}",
            std::process::id()
        ))
    }

    #[test]
    fn embedded_notification_icon_is_valid_png() {
        assert!(NOTIFICATION_ICON_PNG.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    fn windows_aumid_registry_subkey_formats_expected_path() {
        assert_eq!(
            windows_aumid_registry_subkey(WINDOWS_APP_USER_MODEL_ID),
            "Software\\Classes\\AppUserModelId\\nz.thealternator.StitchReview"
        );
    }

    #[test]
    fn encode_wide_nul_appends_terminator() {
        let encoded = encode_wide_nul("Stitch");
        let expected: Vec<u16> = "Stitch".encode_utf16().chain(std::iter::once(0)).collect();
        assert_eq!(encoded, expected);
        assert_eq!(encoded.last(), Some(&0));
    }

    #[test]
    fn ensure_notification_icon_at_prefers_installed_exe_dir_and_updates_data_dir() {
        let root = temp_test_dir("icon");
        let exe_dir = root.join("exe");
        let data_dir = root.join("data");
        std::fs::create_dir_all(&exe_dir).expect("create exe dir");

        // When exe_dir has no icon.png, writes to data_dir/icon.png.
        let resolved = ensure_notification_icon_at(Some(&exe_dir), &data_dir).expect("write data");
        assert_eq!(resolved, data_dir.join("icon.png"));
        assert_eq!(
            std::fs::read(&resolved).expect("read written icon"),
            NOTIFICATION_ICON_PNG
        );

        // Idempotent when data_dir/icon.png already matches.
        let resolved_again =
            ensure_notification_icon_at(Some(&exe_dir), &data_dir).expect("idempotent");
        assert_eq!(resolved_again, resolved);

        // Overwrites stale content in data_dir/icon.png.
        std::fs::write(&resolved, b"stale").expect("write stale");
        let resolved_refreshed =
            ensure_notification_icon_at(None, &data_dir).expect("refresh stale");
        assert_eq!(resolved_refreshed, resolved);
        assert_eq!(
            std::fs::read(&resolved).expect("read refreshed icon"),
            NOTIFICATION_ICON_PNG
        );

        // Prefers exe_dir/icon.png when present.
        let installed_icon = exe_dir.join("icon.png");
        std::fs::write(&installed_icon, b"installed").expect("write installed icon");
        let resolved_installed =
            ensure_notification_icon_at(Some(&exe_dir), &data_dir).expect("prefer installed");
        assert_eq!(resolved_installed, installed_icon);

        let _ = std::fs::remove_dir_all(&root);
    }
}
