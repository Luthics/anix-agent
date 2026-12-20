//! Cross-platform OS idle-sleep inhibitor for long-running / persistent agent turns.
//!
//! While any worker managed by `WorkbenchEngine` is busy (e.g. a 12-24h Codex persistent run
//! or long build/audit workflow), holds a lightweight system-idle assertion so laptops do not
//! suspend mid-turn. Released immediately once all workers become idle or when dropped.
//!
//! Opt out via `ANIX_PREVENT_IDLE_SLEEP=0`.

#[cfg(target_os = "macos")]
use std::process::{Child, Command, Stdio};

fn env_allows_sleep_guard(raw: Option<&str>) -> bool {
    !matches!(
        raw.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

/// Holds a process-scoped OS idle-sleep assertion while `active` is true.
///
/// Must be owned and driven from a single long-lived thread (the engine pump thread) because
/// Windows `SetThreadExecutionState` applies per-thread.
#[derive(Debug)]
pub(crate) struct SleepInhibitor {
    enabled: bool,
    held: bool,
    #[cfg(target_os = "macos")]
    child: Option<Child>,
}

impl SleepInhibitor {
    pub(crate) fn from_env() -> Self {
        let val = std::env::var("ANIX_PREVENT_IDLE_SLEEP").ok();
        Self::new(env_allows_sleep_guard(val.as_deref()))
    }

    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            held: false,
            #[cfg(target_os = "macos")]
            child: None,
        }
    }

    pub(crate) fn set_active(&mut self, active: bool) {
        if !self.enabled {
            return;
        }
        if active {
            self.acquire();
        } else {
            self.release();
        }
    }

    fn acquire(&mut self) {
        #[cfg(target_os = "macos")]
        {
            if let Some(ref mut ch) = self.child {
                match ch.try_wait() {
                    Ok(None) => {
                        self.held = true;
                        return;
                    }
                    _ => {
                        self.child = None;
                    }
                }
            }
            let pid = std::process::id().to_string();
            if let Ok(child) = Command::new("/usr/bin/caffeinate")
                .args(["-i", "-w", &pid])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                self.child = Some(child);
                self.held = true;
            }
        }

        #[cfg(windows)]
        {
            if self.held {
                return;
            }
            const ES_CONTINUOUS: u32 = 0x8000_0000;
            const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn SetThreadExecutionState(es_flags: u32) -> u32;
            }
            // SAFETY: Standard Win32 per-thread power request with valid bitmask flags.
            let prev = unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
            if prev != 0 {
                self.held = true;
            }
        }

        #[cfg(not(any(target_os = "macos", windows)))]
        {
            self.held = true;
        }
    }

    fn release(&mut self) {
        #[cfg(target_os = "macos")]
        {
            if let Some(mut ch) = self.child.take() {
                let _ = ch.kill();
                let _ = ch.wait();
            }
            self.held = false;
        }

        #[cfg(windows)]
        {
            if !self.held {
                return;
            }
            const ES_CONTINUOUS: u32 = 0x8000_0000;
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn SetThreadExecutionState(es_flags: u32) -> u32;
            }
            // SAFETY: Standard Win32 per-thread power request reset (`ES_CONTINUOUS` clears flags).
            unsafe {
                let _ = SetThreadExecutionState(ES_CONTINUOUS);
            }
            self.held = false;
        }

        #[cfg(not(any(target_os = "macos", windows)))]
        {
            self.held = false;
        }
    }
}

impl Drop for SleepInhibitor {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_parsing_defaults_enabled_and_respects_falsy_values() {
        assert!(env_allows_sleep_guard(None));
        assert!(env_allows_sleep_guard(Some("")));
        assert!(env_allows_sleep_guard(Some("1")));
        assert!(env_allows_sleep_guard(Some("true")));
        assert!(!env_allows_sleep_guard(Some("0")));
        assert!(!env_allows_sleep_guard(Some("false")));
        assert!(!env_allows_sleep_guard(Some("OFF")));
        assert!(!env_allows_sleep_guard(Some(" no ")));
    }

    #[test]
    fn disabled_guard_never_acquires_assertion() {
        let mut g = SleepInhibitor::new(false);
        g.set_active(true);
        assert!(!g.held);
        g.set_active(false);
        assert!(!g.held);
    }
}
