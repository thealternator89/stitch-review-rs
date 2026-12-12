use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::infrastructure::constants::RUNNING_LOCK_FILE_NAME;
#[cfg(target_os = "windows")]
use crate::infrastructure::constants::WINDOWS_RUNNING_EVENT_NAME;

const LOCK_RETRY_ATTEMPTS: usize = 5;
const LOCK_RETRY_DELAY: Duration = Duration::from_millis(10);

/// Returns the default path for Stitch Review's process presence lock file.
pub fn default_running_lock_path() -> PathBuf {
    crate::infrastructure::settings::default_data_local_dir().join(RUNNING_LOCK_FILE_NAME)
}

/// Process-lifetime guard that advertises Stitch Review is running via an OS shared file lock
/// (and a Windows session-local named event on Windows).
pub struct PresenceGuard {
    _lock_file: Option<File>,
    #[cfg(target_os = "windows")]
    event_handle: windows_sys::Win32::Foundation::HANDLE,
}

impl PresenceGuard {
    /// Acquires the process presence lock and Windows named event (best-effort; never panics).
    pub fn acquire() -> Self {
        let lock_path = default_running_lock_path();
        let lock_file = acquire_lock_file(&lock_path);

        #[cfg(target_os = "windows")]
        let event_handle = create_windows_running_event(WINDOWS_RUNNING_EVENT_NAME);

        Self {
            _lock_file: lock_file,
            #[cfg(target_os = "windows")]
            event_handle,
        }
    }

    #[cfg(test)]
    pub(crate) fn acquire_lock_at(path: &Path) -> Self {
        Self {
            _lock_file: acquire_lock_file(path),
            #[cfg(target_os = "windows")]
            event_handle: std::ptr::null_mut(),
        }
    }
}

impl Drop for PresenceGuard {
    fn drop(&mut self) {
        // Intentionally keep `running.lock` on disk so detection relies on the kernel lock
        // rather than file existence, avoiding Unix inode-unlink races.
        #[cfg(target_os = "windows")]
        if !self.event_handle.is_null() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.event_handle);
            }
            self.event_handle = std::ptr::null_mut();
        }
    }
}

fn acquire_lock_file(path: &Path) -> Option<File> {
    if let Some(parent) = path.parent()
        && let Err(err) = std::fs::create_dir_all(parent)
    {
        eprintln!(
            "Warning: failed to create presence lock directory {}: {err}",
            parent.display()
        );
        return None;
    }

    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
    {
        Ok(file) => file,
        Err(err) => {
            eprintln!(
                "Warning: failed to open presence lock file {}: {err}",
                path.display()
            );
            return None;
        }
    };

    for attempt in 0..LOCK_RETRY_ATTEMPTS {
        match file.try_lock_shared() {
            Ok(()) => return Some(file),
            Err(TryLockError::WouldBlock) if attempt + 1 < LOCK_RETRY_ATTEMPTS => {
                std::thread::sleep(LOCK_RETRY_DELAY);
            }
            Err(TryLockError::WouldBlock) => {
                eprintln!(
                    "Warning: timed out acquiring shared presence lock at {}",
                    path.display()
                );
                return None;
            }
            Err(TryLockError::Error(err)) => {
                eprintln!(
                    "Warning: failed to acquire shared presence lock at {}: {err}",
                    path.display()
                );
                return None;
            }
        }
    }

    None
}

#[cfg(target_os = "windows")]
fn create_windows_running_event(name: &str) -> windows_sys::Win32::Foundation::HANDLE {
    use windows_sys::Win32::System::Threading::CreateEventW;

    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, wide.as_ptr()) };
    if handle.is_null() {
        eprintln!(
            "Warning: CreateEventW failed for Stitch Review presence event '{name}'"
        );
    }
    handle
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
            "stitch-review-presence-{label}-{}-{unique}",
            std::process::id()
        ))
    }

    #[test]
    fn presence_lock_blocks_exclusive_probe_while_held_and_releases_on_drop() {
        let dir = temp_test_dir("lock");
        let lock_path = dir.join(RUNNING_LOCK_FILE_NAME);

        let guard1 = PresenceGuard::acquire_lock_at(&lock_path);
        assert!(guard1._lock_file.is_some());

        let probe_while_held = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("open lock file for probe");
        assert!(matches!(
            probe_while_held.try_lock(),
            Err(TryLockError::WouldBlock)
        ));

        // A second shared guard should succeed concurrently without self-blocking.
        let guard2 = PresenceGuard::acquire_lock_at(&lock_path);
        assert!(guard2._lock_file.is_some());

        drop(guard1);
        assert!(matches!(
            probe_while_held.try_lock(),
            Err(TryLockError::WouldBlock)
        ));

        drop(guard2);
        probe_while_held
            .try_lock()
            .expect("exclusive lock succeeds after all shared guards drop");
        let _ = probe_while_held.unlock();
        drop(probe_while_held);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_running_lock_path_ends_with_expected_filename() {
        let path = default_running_lock_path();
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some(RUNNING_LOCK_FILE_NAME)
        );
    }
}
