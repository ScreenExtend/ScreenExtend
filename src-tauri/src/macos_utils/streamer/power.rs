use std::ffi::c_void;

use objc2_core_foundation::CFString;

#[allow(non_camel_case_types)]
type IOPMAssertionID = u32;
type CFStringRef = *const c_void;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionCreateWithName(
        assertion_type: CFStringRef,
        level: u32, // IOPMAssertionLevel
        name: CFStringRef,
        out_id: *mut IOPMAssertionID,
    ) -> i32; // IOReturn
    fn IOPMAssertionRelease(id: IOPMAssertionID) -> i32;
}

/// `kIOPMAssertionLevelOn`.
const ASSERTION_LEVEL_ON: u32 = 255;
/// `kIOReturnSuccess`.
const IO_RETURN_SUCCESS: i32 = 0;

const ASSERTION_TYPES: [&str; 2] = ["PreventUserIdleSystemSleep", "PreventUserIdleDisplaySleep"];

pub struct KeepAwake {
    ids: Vec<IOPMAssertionID>,
}

unsafe impl Send for KeepAwake {}

impl KeepAwake {
    pub fn begin() -> Self {
        let reason = CFString::from_str("ScreenExtend live capture");
        let mut ids = Vec::new();
        for ty in ASSERTION_TYPES {
            let ty = CFString::from_str(ty);
            let mut id: IOPMAssertionID = 0;
            let rc = unsafe {
                IOPMAssertionCreateWithName(
                    cfstr_ptr(&ty),
                    ASSERTION_LEVEL_ON,
                    cfstr_ptr(&reason),
                    &mut id,
                )
            };
            if rc == IO_RETURN_SUCCESS {
                ids.push(id);
            }
        }
        super::tune::record(
            "keep_awake",
            !ids.is_empty(),
            serde_json::json!({ "assertions": ids.len() }),
        );
        if ids.is_empty() {
            teprintln!("[power] keep-awake assertions failed; system/display may sleep mid-stream");
        } else {
            tprintln!(
                "[power] keep-awake asserted for session ({} assertion(s))",
                ids.len()
            );
        }
        KeepAwake { ids }
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        for id in self.ids.drain(..) {
            unsafe {
                let _ = IOPMAssertionRelease(id);
            }
        }
    }
}

/// The app-lifetime hold (`crate::system_awake`): idle system sleep only, so an idle host's
/// display may still turn off. `KeepAwake` adds the display while a session streams.
pub struct SystemAwake(IOPMAssertionID);

impl SystemAwake {
    pub fn begin(reason: &str) -> Option<Self> {
        let ty = CFString::from_str("PreventUserIdleSystemSleep");
        let reason = CFString::from_str(reason);
        let mut id: IOPMAssertionID = 0;
        let rc = unsafe {
            IOPMAssertionCreateWithName(
                cfstr_ptr(&ty),
                ASSERTION_LEVEL_ON,
                cfstr_ptr(&reason),
                &mut id,
            )
        };
        (rc == IO_RETURN_SUCCESS).then_some(SystemAwake(id))
    }
}

impl Drop for SystemAwake {
    fn drop(&mut self) {
        unsafe {
            let _ = IOPMAssertionRelease(self.0);
        }
    }
}

#[inline]
fn cfstr_ptr(s: &CFString) -> CFStringRef {
    (s as *const CFString).cast()
}
