use std::sync::{Arc, Mutex};

#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::process::{Child, Command, Stdio};

#[cfg(target_os = "windows")]
const ES_CONTINUOUS: u32 = 0x8000_0000;
#[cfg(target_os = "windows")]
const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;

#[cfg(target_os = "windows")]
unsafe extern "system" {
    fn SetThreadExecutionState(es_flags: u32) -> u32;
}

struct OsSleepInhibitor {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    child: Option<Child>,
    #[cfg(target_os = "windows")]
    stop_tx: Option<std::sync::mpsc::Sender<()>>,
    #[cfg(target_os = "windows")]
    worker: Option<std::thread::JoinHandle<()>>,
}

impl OsSleepInhibitor {
    fn acquire() -> Self {
        #[cfg(target_os = "macos")]
        {
            let pid = std::process::id().to_string();
            let child = Command::new("caffeinate")
                .args(["-i", "-w", &pid])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok();
            Self { child }
        }

        #[cfg(target_os = "linux")]
        {
            let child = Command::new("systemd-inhibit")
                .args([
                    "--what=idle",
                    "--who=Stitch Review",
                    "--why=Running pull request review",
                    "--mode=block",
                    "sleep",
                    "86400",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok();
            Self { child }
        }

        #[cfg(target_os = "windows")]
        {
            let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
            let worker = std::thread::Builder::new()
                .name("stitch-sleep-guard".to_string())
                .spawn(move || {
                    unsafe {
                        SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
                    }
                    let _ = stop_rx.recv();
                    unsafe {
                        SetThreadExecutionState(ES_CONTINUOUS);
                    }
                })
                .ok();
            Self {
                stop_tx: Some(stop_tx),
                worker,
            }
        }

        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        {
            Self {}
        }
    }
}

impl Drop for OsSleepInhibitor {
    fn drop(&mut self) {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }

        #[cfg(target_os = "windows")]
        {
            if let Some(tx) = self.stop_tx.take() {
                let _ = tx.send(());
            }
            if let Some(handle) = self.worker.take() {
                let _ = handle.join();
            }
        }
    }
}

#[derive(Default)]
struct SleepGuardState {
    active_count: usize,
    inhibitor: Option<OsSleepInhibitor>,
}

/// Ref-counted OS sleep inhibitor shared across all concurrent review jobs.
#[derive(Clone)]
pub struct SleepGuardManager {
    os_enabled: bool,
    state: Arc<Mutex<SleepGuardState>>,
}

impl Default for SleepGuardManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SleepGuardManager {
    pub fn new() -> Self {
        Self {
            os_enabled: true,
            state: Arc::new(Mutex::new(SleepGuardState::default())),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn noop() -> Self {
        Self {
            os_enabled: false,
            state: Arc::new(Mutex::new(SleepGuardState::default())),
        }
    }

    pub fn acquire(&self) -> SleepGuardToken {
        let mut guard = self.state.lock().expect("SleepGuardManager mutex poisoned");
        let prev = guard.active_count;
        guard.active_count = prev.saturating_add(1);
        if prev == 0 && self.os_enabled && guard.inhibitor.is_none() {
            guard.inhibitor = Some(OsSleepInhibitor::acquire());
        }
        SleepGuardToken {
            state: self.state.clone(),
        }
    }

    #[allow(dead_code)]
    pub fn active_count(&self) -> usize {
        self.state
            .lock()
            .expect("SleepGuardManager mutex poisoned")
            .active_count
    }
}

/// RAII token keeping the ref-counted sleep inhibitor alive for one active job.
pub struct SleepGuardToken {
    state: Arc<Mutex<SleepGuardState>>,
}

impl Drop for SleepGuardToken {
    fn drop(&mut self) {
        let inhibitor_to_drop = {
            let mut guard = self.state.lock().expect("SleepGuardManager mutex poisoned");
            guard.active_count = guard.active_count.saturating_sub(1);
            if guard.active_count == 0 {
                guard.inhibitor.take()
            } else {
                None
            }
        };
        drop(inhibitor_to_drop);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_guard_ref_count_transitions_cleanly() {
        let mgr = SleepGuardManager::noop();
        assert_eq!(mgr.active_count(), 0);

        let t1 = mgr.acquire();
        assert_eq!(mgr.active_count(), 1);

        let t2 = mgr.acquire();
        assert_eq!(mgr.active_count(), 2);

        drop(t1);
        assert_eq!(mgr.active_count(), 1);

        drop(t2);
        assert_eq!(mgr.active_count(), 0);
    }
}
