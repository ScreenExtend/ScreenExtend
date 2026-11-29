//! While ScreenExtend runs, the desktop app or `serve`, the system does not idle-sleep: a client
//! should be able to join an unattended host. Only system sleep: an idle host's screen may still
//! turn off. The display is held on only while a device streams, by the per-session `KeepAwake`
//! (`windows_utils::streamer::tuning`, `macos_utils::streamer::power`).
//!
//! System APIs, no `caffeinate` or `powercfg`. The OS drops both kinds of hold when the process
//! ends, so an `exit()` that skips `release` leaks nothing.

use std::sync::Mutex;

use crate::streamer::lock::LockExt;

/// What `powercfg /requests` and `pmset -g assertions` show.
const REASON: &str = "ScreenExtend is running";

static HELD: Mutex<Option<Hold>> = Mutex::new(None);

/// Take the hold for the life of the process. A second call is a no-op.
pub fn hold() {
    let mut held = HELD.lock_recover();
    if held.is_none() {
        *held = Hold::take();
    }
}

/// Let the system sleep again. Called on the way out; harmless when nothing is held.
pub fn release() {
    drop(HELD.lock_recover().take());
}

#[cfg(windows)]
use windows_hold::Hold;

#[cfg(windows)]
mod windows_hold {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Power::{
        PowerClearRequest, PowerCreateRequest, PowerRequestSystemRequired, PowerSetRequest,
    };
    use windows::Win32::System::Threading::{
        POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
    };

    /// A power request, not `SetThreadExecutionState`: it is not tied to a thread, and it is
    /// listed under SYSTEM in `powercfg /requests` with our reason.
    pub(super) struct Hold(HANDLE);

    // a kernel handle, usable from any thread
    unsafe impl Send for Hold {}

    impl Hold {
        pub(super) fn take() -> Option<Self> {
            let mut reason: Vec<u16> = super::REASON.encode_utf16().chain(Some(0)).collect();
            let context = REASON_CONTEXT {
                // POWER_REQUEST_CONTEXT_VERSION
                Version: 0,
                Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
                Reason: REASON_CONTEXT_0 {
                    SimpleReasonString: PWSTR(reason.as_mut_ptr()),
                },
            };
            // the kernel copies the reason, so `reason` need not outlive the call
            let handle = match unsafe { PowerCreateRequest(&context) } {
                Ok(h) => h,
                Err(e) => {
                    teprintln!("[power] PowerCreateRequest failed: {e}; the system may idle-sleep");
                    return None;
                }
            };
            if let Err(e) = unsafe { PowerSetRequest(handle, PowerRequestSystemRequired) } {
                teprintln!("[power] PowerSetRequest failed: {e}; the system may idle-sleep");
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return None;
            }
            tprintln!("[power] system sleep held while ScreenExtend runs (the display may sleep)");
            Some(Hold(handle))
        }

        /// Clear and close. Idempotent.
        pub(super) fn end(&mut self) -> windows::core::Result<()> {
            if self.0.is_invalid() {
                return Ok(());
            }
            let cleared = unsafe { PowerClearRequest(self.0, PowerRequestSystemRequired) };
            let closed = unsafe { CloseHandle(self.0) };
            self.0 = HANDLE::default();
            cleared.and(closed)
        }
    }

    impl Drop for Hold {
        fn drop(&mut self) {
            let _ = self.end();
        }
    }
}

#[cfg(target_os = "macos")]
use crate::macos_utils::streamer::power::SystemAwake as Hold;

#[cfg(target_os = "macos")]
impl Hold {
    fn take() -> Option<Self> {
        let hold = Self::begin(REASON);
        if hold.is_some() {
            tprintln!("[power] system sleep held while ScreenExtend runs (the display may sleep)");
        } else {
            teprintln!("[power] the system-sleep assertion failed; the system may idle-sleep");
        }
        hold
    }
}

/// Nothing to hold elsewhere: an uninhabited type, so there is no value that is never built.
#[cfg(not(any(windows, target_os = "macos")))]
enum Hold {}

#[cfg(not(any(windows, target_os = "macos")))]
impl Hold {
    fn take() -> Option<Self> {
        None
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn the_power_request_is_taken_and_released_cleanly() {
        let mut hold = Hold::take().expect("PowerCreateRequest/PowerSetRequest");
        hold.end().expect("PowerClearRequest/CloseHandle");
        // a second end, and the drop after it, do nothing
        hold.end().expect("idempotent");
    }

    #[test]
    fn hold_and_release_are_idempotent() {
        hold();
        hold();
        assert!(HELD.lock_recover().is_some());
        release();
        release();
        assert!(HELD.lock_recover().is_none());
    }
}
