//! macOS permission reads (Screen Recording, Accessibility, Local Network) and the prompt
//! policy.
//!
//! Every read is tri-state ([`Silent`]) and `Unknown` is never a denial: only
//! `DefinitelyDenied` may refuse a join, kick a session or reset a TCC row.
//!
//! Periodic and automatic paths use silent reads only; a prompting call needs a
//! [`PromptPermit`]. Prompting: `CGRequestScreenCaptureAccess`, `AXIsProcessTrustedWithOptions`
//! with the prompt option, `SCShareableContent` while unauthorized (macOS 15+ raises the alert
//! on every call), starting an `SCStream` or `CGDisplayStream` while unauthorized, and the first
//! Local Network probe send under an identity.
//!
//! `CGPreflightScreenCaptureAccess` is cached per process, so it counts as a positive only.
//! Whether `AXIsProcessTrusted` sees a grant made while running is unverified, so its negative
//! is definite only when the AX messaging probe agrees ([`silent_accessibility`]).
//! `CGDisplayStream` frame delivery is no authorization signal: an unauthorized process still
//! gets `FrameComplete` frames, they just contain wallpaper.

use std::collections::BTreeMap;
use std::ffi::{c_void, CString};
use std::path::PathBuf;
use std::process::Command;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use objc2_core_foundation::{
    kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks, CFArray, CFBoolean,
    CFDictionary, CFNumber, CFString,
};

use crate::macos_policy::{
    plan_tcc_reset, reset_targets, tccutil_refused, tccutil_reset_args, ResetState, TccAnswer,
    TccService,
};
use crate::PermissionStatus;

type CFDictionaryRef = *const c_void;
type AXUIElementRef = *const c_void;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;
    fn AXUIElementCreateSystemWide() -> AXUIElementRef;
    fn AXUIElementCopyAttributeValue(
        element: AXUIElementRef,
        attribute: *const c_void,
        value: *mut *const c_void,
    ) -> i32;
    fn AXUIElementSetMessagingTimeout(element: AXUIElementRef, timeout_seconds: f32) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
    fn CFStringGetLength(s: *const c_void) -> isize;
}

// `CGWindowListCopyWindowInfo` is 10.5+, so linking it is safe on the 10.15 floor
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> *const CFArray;
}

// signatures must match the other declarations in this crate (`macos_utils/streamer/sck.rs`)
// or the linker sees a clash
unsafe extern "C-unwind" {
    fn CFDictionaryGetValue(the_dict: *const CFDictionary, key: *const c_void) -> *const c_void;
    fn CFNumberGetValue(number: *const CFNumber, the_type: isize, value_ptr: *mut c_void) -> u8;
}

const AX_ERROR_API_DISABLED: i32 = -25211;
const AX_ERROR_CANNOT_COMPLETE: i32 = -25204;
const AX_MESSAGING_TIMEOUT_SECS: f32 = 0.5;

const K_CF_NUMBER_S_INT32_TYPE: isize = 3;
const CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
const CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;
const CG_NULL_WINDOW_ID: u32 = 0;

/// How long after a prompt before concluding the grant is one macOS only hands to a fresh
/// process.
const RELAUNCH_GRACE: Duration = Duration::from_secs(3);
/// Background refresh interval for the probes too slow to run inline.
const PROBE_REFRESH: Duration = Duration::from_secs(2);

pub const STATE_GRANTED: &str = "granted";
pub const STATE_DENIED: &str = "denied";
pub const STATE_UNKNOWN: &str = "unknown";

pub const KEY_ACCESSIBILITY: &str = "accessibility";
pub const KEY_SCREEN_RECORDING: &str = "screen_recording";
pub const KEY_LOCAL_NETWORK: &str = "local_network";
/// System Audio Recording (the process tap). No row in `check_permissions`: only the setup gate
/// (its prompt, through `request_permission`) and `open_permission_settings` name it.
pub const KEY_SYSTEM_AUDIO: &str = "system_audio";

// background-refreshed probe slot: `get` never blocks and never invents an answer, and a probe
// that panics loses its own result instead of wedging the slot

struct BgState<T> {
    running: bool,
    last_at: Option<Instant>,
    last: Option<T>,
}

struct BgProbe<T: 'static> {
    state: Mutex<BgState<T>>,
}

impl<T: Copy + Send + 'static> BgProbe<T> {
    const fn new() -> Self {
        Self {
            state: Mutex::new(BgState {
                running: false,
                last_at: None,
                last: None,
            }),
        }
    }

    /// Last known value, refreshing in the background when one is due.
    fn get(&'static self, label: &'static str, probe: fn() -> Option<T>) -> Option<T> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let due = match st.last_at {
            Some(at) => at.elapsed() >= PROBE_REFRESH,
            None => true,
        };
        if !due || st.running {
            return st.last;
        }
        st.running = true;
        let last = st.last;
        drop(st);
        std::thread::spawn(move || {
            let outcome = std::panic::catch_unwind(probe).unwrap_or_else(|_| {
                teprintln!("[permissions] the {label} probe panicked; keeping the last answer");
                None
            });
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.running = false;
            st.last_at = Some(Instant::now());
            if outcome.is_some() {
                st.last = outcome;
            }
        });
        last
    }
}

/// What the system-wide accessibility element had to say. A secondary signal: per Apple DTS a
/// failed AX call is not evidence of a missing grant, so a messaging failure downgrades the
/// answer to unknown rather than asserting a denial.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AxSecondary {
    Enabled,
    ApiDisabled,
    Unreadable,
}

impl AxSecondary {
    fn as_str(self) -> &'static str {
        match self {
            AxSecondary::Enabled => "enabled",
            AxSecondary::ApiDisabled => "api-disabled",
            AxSecondary::Unreadable => "unreadable",
        }
    }
}

static AX_SECONDARY: BgProbe<AxSecondary> = BgProbe::new();
static AX_REQUESTED_AT: Mutex<Option<Instant>> = Mutex::new(None);
static SCREEN_REQUESTED_AT: Mutex<Option<Instant>> = Mutex::new(None);

/// `AXUIElementSetMessagingTimeout` on the system-wide element sets the default for every
/// accessibility message this process sends, so keep this off the hot path. It is put back
/// to 0 (documented as "use the system default"; there is no getter) before returning, or
/// remote input and the AirPlay menu-extra walk would inherit the 0.5 s ceiling.
fn accessibility_api_probe() -> Option<AxSecondary> {
    unsafe {
        let el = AXUIElementCreateSystemWide();
        if el.is_null() {
            return Some(AxSecondary::Unreadable);
        }
        AXUIElementSetMessagingTimeout(el, AX_MESSAGING_TIMEOUT_SECS);
        let attr = CFString::from_str("AXFocusedApplication");
        let mut value: *const c_void = ptr::null();
        let err = AXUIElementCopyAttributeValue(el, (&*attr as *const CFString).cast(), &mut value);
        if !value.is_null() {
            CFRelease(value);
        }
        AXUIElementSetMessagingTimeout(el, 0.0);
        CFRelease(el);
        Some(match err {
            AX_ERROR_API_DISABLED => AxSecondary::ApiDisabled,
            AX_ERROR_CANNOT_COMPLETE => AxSecondary::Unreadable,
            _ => AxSecondary::Enabled,
        })
    }
}

pub fn accessibility_trusted() -> bool {
    unsafe { AXIsProcessTrusted() }
}

/// PROMPTING. Reachable only with a [`PromptPermit`], i.e. through [`prompt_gate`].
fn prompt_accessibility(_permit: PromptPermit) -> bool {
    *AX_REQUESTED_AT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    let key = CFString::from_str("AXTrustedCheckOptionPrompt");
    let val = CFBoolean::new(true);
    let keys: [*const c_void; 1] = [(&*key as *const CFString).cast()];
    let values: [*const c_void; 1] = [(val as *const CFBoolean).cast()];
    let dict = unsafe {
        CFDictionary::new(
            None,
            keys.as_ptr() as *mut *const c_void,
            values.as_ptr() as *mut *const c_void,
            1,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    };
    match dict {
        Some(d) => unsafe { AXIsProcessTrustedWithOptions((&*d as *const CFDictionary).cast()) },
        None => accessibility_trusted(),
    }
}

fn requested_long_enough(slot: &Mutex<Option<Instant>>) -> bool {
    match *slot.lock().unwrap_or_else(|e| e.into_inner()) {
        Some(at) => at.elapsed() >= RELAUNCH_GRACE,
        None => false,
    }
}

/// `(state, relaunch_required, detail)`
fn accessibility_status() -> (&'static str, bool, String) {
    if accessibility_trusted() {
        return (
            STATE_GRANTED,
            false,
            "Granted to this running copy of ScreenExtend.".to_string(),
        );
    }
    // unverified whether `AXIsProcessTrusted` sees a grant made while running, so once a
    // prompt has had time to be answered the restart hint is the fallback
    let relaunch = requested_long_enough(&AX_REQUESTED_AT);
    match AX_SECONDARY.get("accessibility", accessibility_api_probe) {
        // Accessibility holds the gate until macOS says it is granted (or the user presses Go
        // on regardless): a probe that timed out, typically behind macOS's own alert, is not a
        // reason to let it pass
        Some(AxSecondary::Unreadable) => (
            STATE_DENIED,
            relaunch,
            "Needed for remote control, and macOS does not report it as granted. Turn \
             ScreenExtend on under System Settings → Privacy & Security → Accessibility; it takes \
             effect at once. Go on regardless starts without remote control."
                .to_string(),
        ),
        _ if RESET_ACCESSIBILITY.load(Ordering::Relaxed) => (
            STATE_DENIED,
            relaunch,
            "ScreenExtend cleared its Accessibility entry and asked macOS again: the entry was \
             either switched off or no longer matched this copy of ScreenExtend. Turn \
             ScreenExtend on under System Settings → Privacy & Security → Accessibility; restart \
             ScreenExtend if it still says not granted."
                .to_string(),
        ),
        _ if relaunch => (
            STATE_DENIED,
            true,
            "Turn ScreenExtend on under System Settings → Privacy & Security → Accessibility. \
             If it is already on and this still says not granted, quit and reopen ScreenExtend."
                .to_string(),
        ),
        _ if first_requested_ms(KEY_ACCESSIBILITY).is_some() => (
            STATE_DENIED,
            false,
            "Needed for remote control. Turn ScreenExtend on under System Settings → Privacy \
             & Security → Accessibility; it takes effect at once. If it is already on and this \
             still says not granted, press Retry: ScreenExtend will clear the entry and ask \
             again. Go on regardless starts without remote control."
                .to_string(),
        ),
        _ => (
            STATE_DENIED,
            false,
            "Not granted. Only remote keyboard and mouse control needs this; streaming works \
             without it."
                .to_string(),
        ),
    }
}

fn cg_bool_fn(name: &str) -> Option<unsafe extern "C" fn() -> bool> {
    let cname = CString::new(name).ok()?;
    unsafe {
        let p = libc::dlsym(libc::RTLD_DEFAULT, cname.as_ptr());
        if p.is_null() {
            None
        } else {
            Some(std::mem::transmute::<
                *mut c_void,
                unsafe extern "C" fn() -> bool,
            >(p))
        }
    }
}

/// `CGPreflightScreenCaptureAccess`, which is cached per process. Trustworthy as a positive,
/// stale as a negative: Apple DTS states it "will not reflect this change until the
/// application is restarted", so it never shows a grant made after the process started.
pub fn preflight_screen_capture() -> Option<bool> {
    cg_bool_fn("CGPreflightScreenCaptureAccess").map(|f| unsafe { f() })
}

fn dict_i32(dict: &CFDictionary, key: &CFString) -> Option<i32> {
    let v = unsafe { CFDictionaryGetValue(dict, (key as *const CFString).cast()) };
    if v.is_null() {
        return None;
    }
    let mut out: i32 = 0;
    let ok = unsafe {
        CFNumberGetValue(
            v as *const CFNumber,
            K_CF_NUMBER_S_INT32_TYPE,
            (&mut out as *mut i32).cast::<c_void>(),
        )
    };
    (ok != 0).then_some(out)
}

/// What one pass over the window list saw: foreign, normal (layer-0) windows only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowScan {
    /// Foreign layer-0 windows.
    pub candidates: usize,
    /// Distinct processes owning them.
    pub owners: usize,
    /// How many of them carried a non-empty `kCGWindowName`.
    pub named: usize,
}

/// A definite Screen Recording denial needs at least this many foreign normal windows on
/// screen, none titled...
pub const DENY_MIN_WINDOWS: usize = 2;
/// ...owned by at least this many different processes. Untitled windows are ordinary even
/// with the grant (borderless windows, games, helper panels: one of four on screen was
/// untitled on an authorized machine), but a whole screen of them across two or more apps
/// is not; and one app's untitled windows say nothing about the next app's.
pub const DENY_MIN_OWNERS: usize = 2;

/// Walk the window list. Without the Screen Recording grant macOS strips `kCGWindowName`
/// from every window belonging to another process, so this skips our own windows and
/// everything that is not a normal layer-0 window (the Dock, the menu bar, the wallpaper)
/// and counts what is left and how much of it is titled. The read needs no prompt and no
/// capture session, and it flips the instant the user ticks the toggle.
fn window_scan(on_screen_only: bool) -> Option<WindowScan> {
    let mut option = CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS;
    if on_screen_only {
        option |= CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY;
    }
    let list = unsafe { CGWindowListCopyWindowInfo(option, CG_NULL_WINDOW_ID) };
    let arr = unsafe { list.as_ref() }?;

    let our_pid = unsafe { libc::getpid() };
    let pid_key = CFString::from_str("kCGWindowOwnerPID");
    let layer_key = CFString::from_str("kCGWindowLayer");
    let name_key = CFString::from_str("kCGWindowName");

    let mut scan = WindowScan::default();
    let mut owners: Vec<i32> = Vec::new();
    for i in 0..arr.count() {
        let dict_ptr = unsafe { arr.value_at_index(i) } as *const CFDictionary;
        let Some(dict) = (unsafe { dict_ptr.as_ref() }) else {
            continue;
        };
        let pid = match dict_i32(dict, &pid_key) {
            Some(pid) if pid != our_pid => pid,
            _ => continue,
        };
        if dict_i32(dict, &layer_key) != Some(0) {
            continue;
        }
        scan.candidates += 1;
        if !owners.contains(&pid) {
            owners.push(pid);
        }
        let name = unsafe { CFDictionaryGetValue(dict, (&*name_key as *const CFString).cast()) };
        if !name.is_null() && unsafe { CFStringGetLength(name) } > 0 {
            scan.named += 1;
        }
    }
    unsafe { CFRelease(list.cast()) };
    scan.owners = owners.len();
    Some(scan)
}

/// The raw on-screen read, for diagnostics (`doctor`, the bench). Not a decision: use
/// [`screen_recording_silent`] for that.
///
/// - `Some(true)`: a foreign window's title is visible, so authorized right now.
/// - `Some(false)`: foreign windows exist and none is named. A definite denial only when
///   [`classify_screen_recording`] says so.
/// - `None`: nothing to look at. Unknown; conclude nothing.
pub fn window_name_probe() -> Option<bool> {
    let scan = window_scan(true)?;
    if scan.candidates == 0 {
        None
    } else {
        Some(scan.named > 0)
    }
}

/// Is any foreign window anywhere (minimised, hidden, on another Space) titled? Used when
/// nothing on screen can be read (Show Desktop, an empty Space). Positive evidence only:
/// off-screen windows are often untitled even with the grant (3 of 25 foreign layer-0 windows
/// were titled on an authorized macOS 26 session).
fn titled_window_anywhere() -> bool {
    window_scan(false).is_some_and(|s| s.named > 0)
}

/// `SCShareableContent`, 12.3+. PROMPTING while unauthorized on macOS 15+, so it takes
/// a [`PromptPermit`]: in practice the one from [`silently_granted_permit`], where it is
/// a confirmation that cannot raise anything. Never call it from a polled path: the system
/// alert comes up again on every call.
fn sck_probe(permit: PromptPermit) -> Option<bool> {
    if !crate::macos_utils::streamer::screencapturekit_available() {
        return None;
    }
    crate::macos_utils::streamer::sck::probe_screen_recording(permit)
}

static CONFIRMED: AtomicBool = AtomicBool::new(false);

/// A silent answer and where it came from. `source` is for the log and `doctor`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SilentRead {
    pub state: Silent,
    pub source: &'static str,
}

pub const SRC_CONFIRMED: &str = "confirmed-earlier-in-this-process";
pub const SRC_PREFLIGHT: &str = "preflight";
pub const SRC_WINDOW_TITLE: &str = "on-screen-window-title";
pub const SRC_OFFSCREEN_TITLE: &str = "off-screen-window-title";
pub const SRC_UNTITLED_WINDOWS: &str = "on-screen-windows-untitled";
pub const SRC_TOO_FEW_WINDOWS: &str = "too-few-windows-to-conclude";
pub const SRC_NOTHING_TO_READ: &str = "no-foreign-window-to-read";
pub const SRC_AX_TRUSTED: &str = "ax-trusted";
pub const SRC_AX_API_DISABLED: &str = "ax-untrusted-and-api-disabled";
pub const SRC_AX_INCONCLUSIVE: &str = "ax-untrusted-but-messaging-inconclusive";

/// The whole Screen Recording decision, as a pure function of what the reads saw.
///
/// - `confirmed`: this process has already seen a positive (`CONFIRMED`).
/// - `preflight`: `CGPreflightScreenCaptureAccess` (`None` where it does not exist).
/// - `on_screen`: the on-screen window scan (`None` if the window list was unavailable).
/// - `titled_anywhere`: whether any foreign window, on screen or not, is titled.
///
/// The cached preflight negative never contributes to `DefinitelyDenied`: it is stale in
/// exactly the case that matters (granted while running). And once `confirmed` is latched,
/// no negative is definite at all.
pub fn classify_screen_recording(
    confirmed: bool,
    preflight: Option<bool>,
    on_screen: Option<WindowScan>,
    titled_anywhere: bool,
) -> SilentRead {
    let read = |state, source| SilentRead { state, source };
    if preflight == Some(true) {
        return read(Silent::Granted, SRC_PREFLIGHT);
    }
    if on_screen.is_some_and(|s| s.named > 0) {
        return read(Silent::Granted, SRC_WINDOW_TITLE);
    }
    if titled_anywhere {
        return read(Silent::Granted, SRC_OFFSCREEN_TITLE);
    }
    if confirmed {
        return read(Silent::Unknown, SRC_CONFIRMED);
    }
    match on_screen {
        Some(s) if s.candidates >= DENY_MIN_WINDOWS && s.owners >= DENY_MIN_OWNERS => {
            read(Silent::DefinitelyDenied, SRC_UNTITLED_WINDOWS)
        }
        Some(s) if s.candidates > 0 => read(Silent::Unknown, SRC_TOO_FEW_WINDOWS),
        _ => read(Silent::Unknown, SRC_NOTHING_TO_READ),
    }
}

/// The silent Screen Recording read. Nothing here can prompt. A `Granted` answer latches
/// `CONFIRMED` for the rest of the process.
pub fn screen_recording_silent() -> SilentRead {
    let preflight = preflight_screen_capture();
    // skip the window walks when the cheap answer is already yes
    let (on_screen, anywhere) = if preflight == Some(true) {
        (None, false)
    } else {
        let on_screen = window_scan(true);
        let anywhere = on_screen.is_none_or(|s| s.named == 0) && titled_window_anywhere();
        (on_screen, anywhere)
    };
    let read = classify_screen_recording(
        CONFIRMED.load(Ordering::Relaxed),
        preflight,
        on_screen,
        anywhere,
    );
    if read.state == Silent::Granted {
        CONFIRMED.store(true, Ordering::Relaxed);
    }
    read
}

fn silent_screen_recording() -> Silent {
    screen_recording_silent().state
}

/// The silent Accessibility read.
///
/// `AXIsProcessTrusted` true is a grant. False is definite only when the AX messaging probe,
/// run now (not the cached background slot), also fails with `kAXErrorAPIDisabled`, which is
/// what an untrusted process gets for every message. Both are read in the same moment, so a
/// fresh grant shows in at least one. A probe that timed out, or that worked while untrusted,
/// is `Unknown`, and `Unknown` never resets the TCC row.
fn silent_accessibility() -> SilentRead {
    if accessibility_trusted() {
        return SilentRead {
            state: Silent::Granted,
            source: SRC_AX_TRUSTED,
        };
    }
    let secondary = accessibility_api_probe();
    // re-read: a toggle flipped while the probe ran must not be reset
    if accessibility_trusted() {
        return SilentRead {
            state: Silent::Granted,
            source: SRC_AX_TRUSTED,
        };
    }
    classify_accessibility(false, secondary)
}

/// Pure half of [`silent_accessibility`].
pub fn classify_accessibility(trusted: bool, secondary: Option<AxSecondary>) -> SilentRead {
    if trusted {
        return SilentRead {
            state: Silent::Granted,
            source: SRC_AX_TRUSTED,
        };
    }
    match secondary {
        Some(AxSecondary::ApiDisabled) => SilentRead {
            state: Silent::DefinitelyDenied,
            source: SRC_AX_API_DISABLED,
        },
        _ => SilentRead {
            state: Silent::Unknown,
            source: SRC_AX_INCONCLUSIVE,
        },
    }
}

fn silent_state(key: &str) -> SilentRead {
    match key {
        KEY_ACCESSIBILITY => silent_accessibility(),
        KEY_SCREEN_RECORDING => screen_recording_silent(),
        _ => SilentRead {
            state: Silent::Unknown,
            source: "unknown-key",
        },
    }
}

/// The silent answer as an `Option<bool>`, for the callers that act on it: the session
/// watchdog and `ensure_screen_recording_access` at every pipeline start.
///
/// `Some(false)` means **`DefinitelyDenied`** and nothing weaker: never the cached
/// preflight negative, never a read with too few windows to judge, and never anything
/// once this process has confirmed a grant. `None` is `Unknown`: callers must not refuse,
/// kick or reset on it.
pub fn screen_recording_live() -> Option<bool> {
    match silent_screen_recording() {
        Silent::Granted => Some(true),
        Silent::DefinitelyDenied => Some(false),
        Silent::Unknown => None,
    }
}

/// `(state, relaunch_required, detail)`: what the startup gate and the lapse dialog show.
///
/// The one place the cached preflight negative counts, and only for display: with nothing in
/// the window list to read, `preflight == false` is shown as "not granted yet", so the gate
/// stays up (and the first request gets made) on a first run with an empty screen. Nothing
/// that refuses a join, kicks a session or resets a TCC row reads this: they read
/// [`screen_recording_silent`].
fn screen_recording_status() -> (&'static str, bool, String) {
    if CONFIRMED.load(Ordering::Relaxed) {
        return (
            STATE_GRANTED,
            false,
            "Confirmed for this running copy of ScreenExtend.".to_string(),
        );
    }

    // no ScreenCaptureKit here: `check_permissions` is polled, and on macOS 15+
    // `SCShareableContent` raises the system alert on every call while unauthorized
    let preflight = preflight_screen_capture();
    let read = screen_recording_silent();
    match read.state {
        Silent::Granted if read.source == SRC_PREFLIGHT => (
            STATE_GRANTED,
            false,
            "Granted to this running copy of ScreenExtend.".to_string(),
        ),
        Silent::Granted => {
            // the toggle is on and capture works now, but anything in this process that
            // consults the cached preflight (ScreenCaptureKit on macOS 15 included) may still
            // be looking at the old answer
            let stale_cache = preflight == Some(false);
            let detail = if stale_cache {
                "Granted. macOS still has the old answer cached for this process, so restart \
                 ScreenExtend if capture misbehaves."
                    .to_string()
            } else {
                "Granted, confirmed by reading the live window list.".to_string()
            };
            (STATE_GRANTED, stale_cache, detail)
        }
        Silent::DefinitelyDenied => (
            STATE_DENIED,
            requested_long_enough(&SCREEN_REQUESTED_AT),
            denied_detail(),
        ),
        Silent::Unknown if preflight == Some(false) => {
            let relaunch = requested_long_enough(&SCREEN_REQUESTED_AT);
            let detail = if first_requested_ms(KEY_SCREEN_RECORDING).is_none() {
                "Lets ScreenExtend capture this Mac's screen to stream it.".to_string()
            } else {
                "Not confirmed yet. macOS's own answer for this process is the one it had at \
                 launch, and there is no other app's window on screen to check it against. If \
                 you have just turned ScreenExtend on under System Settings → Privacy & \
                 Security → Screen Recording, open any window or restart ScreenExtend."
                    .to_string()
            };
            (STATE_DENIED, relaunch, detail)
        }
        Silent::Unknown if preflight.is_none() => undecidable_status(),
        Silent::Unknown => (
            STATE_UNKNOWN,
            false,
            "Could not read this permission. ScreenExtend will start anyway; if capture is \
             blocked, the device that tries to connect will say so."
                .to_string(),
        ),
    }
}

fn denied_detail() -> String {
    if RESET_SCREEN_RECORDING.load(Ordering::Relaxed) {
        "ScreenExtend cleared its Screen Recording entry and asked macOS again: the entry was \
         either switched off or no longer matched this copy of ScreenExtend. Turn ScreenExtend \
         on under System Settings → Privacy & Security → Screen Recording, then restart \
         ScreenExtend."
            .to_string()
    } else if requested_long_enough(&SCREEN_REQUESTED_AT) {
        "Grant Screen Recording in System Settings, then restart ScreenExtend: macOS will not \
         hand a new grant to an app that is already running."
            .to_string()
    } else if first_requested_ms(KEY_SCREEN_RECORDING).is_some() {
        "macOS has already asked once. Turn ScreenExtend on under System Settings → Privacy & \
         Security → Screen Recording. If it is already on and this still says denied, press \
         Retry: ScreenExtend will clear the entry and ask again."
            .to_string()
    } else {
        "Lets ScreenExtend capture this Mac's screen to stream it.".to_string()
    }
}

/// PROMPTING. Reachable only with a [`PromptPermit`], i.e. through [`prompt_gate`].
fn request_screen_capture_access(permit: PromptPermit) -> bool {
    *SCREEN_REQUESTED_AT
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    match cg_bool_fn("CGRequestScreenCaptureAccess") {
        Some(f) => unsafe { f() },
        None => request_by_capturing_a_pixel(permit),
    }
}

/// PROMPTING. Before macOS 11 there is no request function: the first screen capture an app
/// attempts is what raises the alert and adds the app to the Screen Recording list. One pixel of
/// the screen is the smallest such attempt. Without it an app on 10.15 never appears in that
/// list at all, and after a Retry's `tccutil reset` nothing put it back. Returns false: a grant
/// made from that alert reaches this process only after a relaunch anyway.
///
/// `dlsym`'d: `CGWindowListCreateImage` is obsoleted in the macOS 15 SDK.
fn request_by_capturing_a_pixel(_permit: PromptPermit) -> bool {
    #[repr(C)]
    struct CGRect {
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    }
    type CreateImage = unsafe extern "C" fn(CGRect, u32, u32, u32) -> *const c_void;
    const ON_SCREEN_ONLY: u32 = 1; // kCGWindowListOptionOnScreenOnly
    const NULL_WINDOW: u32 = 0; // kCGNullWindowID
    const IMAGE_DEFAULT: u32 = 0; // kCGWindowImageDefault
    let Ok(name) = CString::new("CGWindowListCreateImage") else {
        return false;
    };
    let p = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
    if p.is_null() {
        teprintln!(
            "[permissions] screen_recording: no request function and no capture to ask with"
        );
        return false;
    }
    let create: CreateImage = unsafe { std::mem::transmute::<*mut c_void, CreateImage>(p) };
    let rect = CGRect {
        x: 0.0,
        y: 0.0,
        w: 1.0,
        h: 1.0,
    };
    let image = unsafe { create(rect, ON_SCREEN_ONLY, NULL_WINDOW, IMAGE_DEFAULT) };
    if !image.is_null() {
        unsafe { CFRelease(image) };
    }
    tprintln!("[permissions] screen_recording: asked by capturing one pixel (no CGRequestScreenCaptureAccess here)");
    false
}

/// Before macOS 11 the Screen Recording answer can only be read from other apps' window titles,
/// and the only way to ask for it is to capture. Without an early capture the macOS alert would
/// first appear at the first join. `setup` calls this once so the capture, and the alert, happen
/// at startup. macOS shows its alert only while it has no answer on record, so a Mac that already
/// allowed or denied it sees nothing.
static ASKED_UNDECIDABLE: AtomicBool = AtomicBool::new(false);
static TCC_ALERT_SEEN: AtomicBool = AtomicBool::new(false);

/// The processes that draw macOS's own permission alerts. Window owner names are readable without
/// any grant. `universalAccessAuthWarn` draws Screen Recording and Accessibility (measured on
/// 10.15). `UserNotificationCenter` draws tccd's consent alerts on later releases (System Audio
/// Recording among them); that one is unverified here, and it draws other system alerts too,
/// which only makes a waiter wait a little longer.
const TCC_ALERT_OWNERS: [&str; 2] = ["universalAccessAuthWarn", "UserNotificationCenter"];

/// Whether macOS's permission alert is on screen now. It only reads the window list, so it
/// never prompts.
fn tcc_alert_on_screen() -> bool {
    let list = unsafe {
        CGWindowListCopyWindowInfo(CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY, CG_NULL_WINDOW_ID)
    };
    let Some(arr) = (unsafe { list.as_ref() }) else {
        return false;
    };
    let owner_key = CFString::from_str("kCGWindowOwnerName");
    let mut found = false;
    for i in 0..arr.count() {
        let dict_ptr = unsafe { arr.value_at_index(i) } as *const CFDictionary;
        let Some(dict) = (unsafe { dict_ptr.as_ref() }) else {
            continue;
        };
        let v = unsafe { CFDictionaryGetValue(dict, (&*owner_key as *const CFString).cast()) };
        if v.is_null() {
            continue;
        }
        let name = unsafe { &*(v as *const CFString) }.to_string();
        if TCC_ALERT_OWNERS.contains(&name.as_str()) {
            found = true;
            break;
        }
    }
    unsafe { CFRelease(list.cast()) };
    if found {
        TCC_ALERT_SEEN.store(true, Ordering::Relaxed);
    }
    found
}

/// What the startup gate shows for Screen Recording where nothing can read it (before macOS 11,
/// with no other app's window to look at). The gate must not pass before macOS has been asked
/// and, if it put its alert up, before that alert has been answered and the app restarted.
fn undecidable_status() -> (&'static str, bool, String) {
    if !ASKED_UNDECIDABLE.load(Ordering::Relaxed) {
        return (
            STATE_DENIED,
            false,
            "Asking macOS for Screen Recording.".to_string(),
        );
    }
    if tcc_alert_on_screen() {
        return (
            STATE_DENIED,
            false,
            "macOS is asking now. Choose Open System Preferences, tick ScreenExtend under Screen \
             Recording, and let macOS quit and reopen ScreenExtend."
                .to_string(),
        );
    }
    if TCC_ALERT_SEEN.load(Ordering::Relaxed) {
        return (
            STATE_DENIED,
            true,
            "If you allowed Screen Recording, press Restart: macOS gives it to ScreenExtend only \
             after a restart. If you chose Deny, tick ScreenExtend under System Settings → Privacy \
             & Security → Screen Recording first."
                .to_string(),
        );
    }
    (
        STATE_UNKNOWN,
        false,
        "macOS already has an answer on record and cannot report it before macOS 11 without \
         another app's window on screen. If capture is blocked, the device that joins will say so."
            .to_string(),
    )
}

/// macOS 10.15's own "Quit Now", offered once Screen Recording is ticked, quits ScreenExtend and
/// does not reopen it. When the startup gate was waiting on exactly that, reopen through
/// LaunchServices a moment after this process is gone (the single-instance lock is held until
/// then).
pub fn reopen_if_quit_for_a_grant() {
    if !TCC_ALERT_SEEN.load(Ordering::Relaxed) || CONFIRMED.load(Ordering::Relaxed) {
        return;
    }
    let Some(bundle) = std::env::current_exe()
        .ok()
        .and_then(|e| bundle_path_of(&e))
    else {
        return;
    };
    tprintln!(
        "[permissions] quit from outside while waiting for a Screen Recording grant; reopening {}",
        bundle.display()
    );
    let _ = Command::new("/bin/sh")
        .arg("-c")
        .arg("sleep 2; /usr/bin/open -a \"$0\"")
        .arg(&bundle)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

pub fn ask_once_where_undecidable() {
    let _ = ask_undecidable();
}

/// The request itself; true when this call made it.
fn ask_undecidable() -> bool {
    // the request function arrived with the preflight one (11.0): where either exists, the
    // ordinary gate asks
    if preflight_screen_capture().is_some() || ASKED_UNDECIDABLE.swap(true, Ordering::Relaxed) {
        return false;
    }
    if silent_screen_recording() == Silent::Granted {
        return false;
    }
    record_request(KEY_SCREEN_RECORDING);
    let permit = PromptPermit(());
    request_screen_capture_access(permit);
    // the alert comes up asynchronously: look for it, so the gate's next read already knows
    for _ in 0..15 {
        if tcc_alert_on_screen() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

/// Whether this Mac's settings app is System Settings (macOS 13+) or System Preferences. Probed
/// by the app itself, not by a version number. Both the pane URL and the wording depend on it.
fn has_system_settings_app() -> bool {
    static MODERN: OnceLock<bool> = OnceLock::new();
    *MODERN
        .get_or_init(|| std::path::Path::new("/System/Applications/System Settings.app").exists())
}

/// The instructions below are written for System Settings. System Preferences names the same
/// place differently, and a user looking for "Privacy & Security" there finds nothing.
fn for_this_settings_app(detail: String) -> String {
    if has_system_settings_app() {
        return detail;
    }
    detail
        .replace(
            "System Settings → Privacy & Security",
            "System Preferences → Security & Privacy → Privacy",
        )
        .replace("System Settings", "System Preferences")
}

// prompt policy: after the first request, poll with silent reads only. The user gets no second
// prompt unless they explicitly hit Retry

/// What the silent reads say. Never produced by a prompting call. Only `DefinitelyDenied` may
/// refuse a join or a capture start, kick a live session, or reset a TCC row on Retry;
/// `Granted` and `Unknown` do none of those.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Silent {
    Granted,
    /// Positive evidence of a denial, live, in this process. Never the cached preflight
    /// negative alone, and never after this process has confirmed a grant.
    DefinitelyDenied,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PromptDecision {
    /// A prompting API may be called.
    pub may_prompt: bool,
    /// The TCC row should be reset (`tccutil reset`) before prompting.
    pub may_reset: bool,
}

/// The whole policy, as a pure function.
///
/// - `first_requested_ms`: when this permission was first requested under this TCC identity
///   (the persisted marker for an `.app` that owns its identity, this process's memory
///   otherwise). `None` if it never was.
/// - `explicit_retry`: the user pressed a visible Retry button.
/// - `owns_identity`: [`owns_tcc_identity`]. A process that does not is attributed by TCC to
///   its parent (the terminal), so resetting "its" row would reset nothing useful, or the
///   wrong thing.
///
/// Granted never prompts. The first request prompts; a later automatic one does not, in this
/// process or after a relaunch. An explicit Retry prompts, and first resets the row only when
/// the silent read is `DefinitelyDenied`, whenever the first request happened: macOS will not
/// prompt again over an existing row, whether the user switched it off or it is stale and
/// pinned to an earlier build's cdhash. `Unknown` never resets, because it is exactly what a
/// grant made a moment ago looks like.
pub fn prompt_policy(
    first_requested_ms: Option<u64>,
    explicit_retry: bool,
    silent: Silent,
    owns_identity: bool,
) -> PromptDecision {
    const NO: PromptDecision = PromptDecision {
        may_prompt: false,
        may_reset: false,
    };
    if silent == Silent::Granted {
        return NO;
    }
    if first_requested_ms.is_some() && !explicit_retry {
        return NO;
    }
    PromptDecision {
        may_prompt: true,
        may_reset: explicit_retry && owns_identity && silent == Silent::DefinitelyDenied,
    }
}

/// The capability to call a prompting API. Only [`prompt_gate`],
/// [`silently_granted_permit`] and [`capture_start_permit`] construct one (pinned by a
/// test), so a periodic path that wants to reach `CGRequestScreenCaptureAccess`, the AX
/// prompt or `SCShareableContent` does not compile without going through one of them.
#[derive(Clone, Copy)]
pub struct PromptPermit(());

/// A permit for a confirmation that cannot prompt: only handed out when a silent read
/// has already returned granted, or this process has confirmed a grant before.
pub fn silently_granted_permit() -> Option<PromptPermit> {
    let granted = silent_screen_recording() == Silent::Granted || CONFIRMED.load(Ordering::Relaxed);
    granted.then_some(PromptPermit(()))
}

/// A permit for *starting capture* (ScreenCaptureKit system audio): refused only on a
/// definite denial, the same rule `ensure_screen_recording_access` applies to video.
///
/// On `Unknown` this can reach `SCShareableContent` while unauthorized, which raises the
/// system alert on macOS 15+. That is no wider than what already happens at the same
/// moment: the video pipeline starts its own `SCStream` (which fetches shareable content
/// too) on the same `Unknown`, because refusing there would refuse every join of a host
/// that was granted while running and has nothing else on screen.
pub fn capture_start_permit() -> Option<PromptPermit> {
    (silent_screen_recording() != Silent::DefinitelyDenied).then_some(PromptPermit(()))
}

/// The prefix the desktop UI puts on `request_permission`'s key for an explicit Retry.
/// A key, not a new argument or command, so the generated `bindings.ts` is unchanged.
pub const RETRY_PREFIX: &str = "retry:";

static RESET_SCREEN_RECORDING: AtomicBool = AtomicBool::new(false);
static RESET_ACCESSIBILITY: AtomicBool = AtomicBool::new(false);

/// The one door to a prompting API. Called by `request_permission` (the desktop UI: the
/// automatic first request and the Retry button) and by `serve` at startup (the first
/// request a headless host would otherwise never make). Blocks while macOS shows its
/// dialog, so call it off the main thread.
pub fn prompt_gate(key: &str, explicit_retry: bool) -> bool {
    let key: &'static str = match key {
        KEY_ACCESSIBILITY => KEY_ACCESSIBILITY,
        KEY_SCREEN_RECORDING => KEY_SCREEN_RECORDING,
        KEY_LOCAL_NETWORK => KEY_LOCAL_NETWORK,
        KEY_SYSTEM_AUDIO => return request_system_audio(explicit_retry, PromptPermit(())),
        _ => return false,
    };
    if key == KEY_LOCAL_NETWORK {
        // its own policy: no TCC row, and the prompting call is a send (see `lan_probe_send`)
        return request_local_network(explicit_retry, PromptPermit(()));
    }
    // not usable: clear every ScreenExtend row and what we remembered, so the request below is
    // a first request and the user meets macOS's prompt and an off switch
    let reset = reset_unavailable_permission(key);
    let silent = silent_state(key);
    if key == KEY_ACCESSIBILITY && !explicit_retry {
        // asked once ever, like Screen Recording: a prompt at every launch (and on every gate
        // reopening) reads as the app nagging. After that only Retry asks again
        if silent.state != Silent::Granted
            && first_requested_ms(key).is_none()
            && !AX_ASKED_THIS_LAUNCH.swap(true, Ordering::Relaxed)
        {
            record_request(key);
            let permit = PromptPermit(());
            // macOS shows one permission alert at a time, and a request made while another is
            // up is dropped (measured on 10.15: the Screen Recording request then never put the
            // app in its list). Wait until no alert is on screen, then ask.
            AX_PROMPTS_PENDING.fetch_add(1, Ordering::SeqCst);
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(600);
                while tcc_alert_on_screen() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(500));
                }
                prompt_accessibility(permit);
                AX_PROMPTS_PENDING.fetch_sub(1, Ordering::SeqCst);
            });
            return false;
        }
        return silent_accessibility().state == Silent::Granted;
    }
    if key == KEY_SCREEN_RECORDING && !explicit_retry && preflight_screen_capture().is_none() {
        // before macOS 11 the request is a capture, and macOS puts its alert up only while it
        // has no answer on record: once per process is safe whatever the marker says
        ask_undecidable();
        return silent_screen_recording() == Silent::Granted;
    }
    let first = first_requested_ms(key);
    let owns = owns_tcc_identity();
    let decision = prompt_policy(first, explicit_retry, silent.state, owns);
    if !decision.may_prompt {
        if silent.state != Silent::Granted {
            tprintln!(
                "[permissions] {key}: already requested once; not prompting again without an \
                 explicit Retry (silent read: {:?} from {})",
                silent.state,
                silent.source
            );
        }
        return silent.state == Silent::Granted;
    }
    if decision.may_reset && !reset {
        tprintln!(
            "[permissions] {key}: Retry on a definite denial with no TCC reset this time (one per \
             launch, already spent or refused); asking anyway"
        );
    }
    // recorded before the prompt, which blocks: a process that dies with the dialog up has
    // still asked once
    record_request(key);
    let permit = PromptPermit(());
    match key {
        KEY_ACCESSIBILITY if tcc_alert_on_screen() => {
            // the setup pass asks back to back, and macOS drops a request made while another
            // permission's alert is up: wait for it, as the first request does
            AX_PROMPTS_PENDING.fetch_add(1, Ordering::SeqCst);
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(600);
                while tcc_alert_on_screen() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(500));
                }
                prompt_accessibility(permit);
                AX_PROMPTS_PENDING.fetch_sub(1, Ordering::SeqCst);
            });
            false
        }
        KEY_ACCESSIBILITY => prompt_accessibility(permit),
        _ => request_screen_capture_access(permit),
    }
}

static AX_ASKED_THIS_LAUNCH: AtomicBool = AtomicBool::new(false);
/// Accessibility requests waiting on their own thread for the screen to clear. The System Audio
/// Recording request waits for them: macOS drops a request made while another alert is up.
static AX_PROMPTS_PENDING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static RESET_TRIED_SCREEN_RECORDING: AtomicBool = AtomicBool::new(false);
static RESET_TRIED_ACCESSIBILITY: AtomicBool = AtomicBool::new(false);

fn tcc_service(key: &str) -> Option<TccService> {
    match key {
        KEY_SCREEN_RECORDING => Some(TccService::ScreenRecording),
        KEY_ACCESSIBILITY => Some(TccService::Accessibility),
        _ => None,
    }
}

/// Exactly what puts the green check in the permission modal: the `state` that
/// `probe_permissions` reports.
fn shows_green_check(key: &str) -> bool {
    let state = match key {
        KEY_ACCESSIBILITY => accessibility_status().0,
        KEY_SCREEN_RECORDING => screen_recording_status().0,
        _ => return false,
    };
    state == STATE_GRANTED
}

/// When the permission is not usable, resets its TCC rows for every ScreenExtend bundle id and
/// forgets everything ScreenExtend remembered about asking, at most once per launch. True when
/// the running app's own row was reset. Raises nothing: `tccutil reset` for a bundle id needs
/// no elevation, and a refusal is only logged.
fn reset_unavailable_permission(key: &'static str) -> bool {
    let Some(service) = tcc_service(key) else {
        return false;
    };
    let tried = match service {
        TccService::Accessibility => &RESET_TRIED_ACCESSIBILITY,
        _ => &RESET_TRIED_SCREEN_RECORDING,
    };
    let available = shows_green_check(key);
    if available {
        return false;
    }
    let tcc = tcc_preflight(service);
    let state = ResetState {
        available,
        tcc,
        owns_identity: owns_tcc_identity(),
        already_reset_this_launch: tried.load(Ordering::Relaxed),
    };
    if !plan_tcc_reset(&state) {
        if !state.owns_identity {
            tprintln!(
                "[permissions] {key}: not available, but this process does not own the app's TCC \
                 identity, so its rows are left alone"
            );
        } else if tcc == Some(TccAnswer::Granted) {
            tprintln!(
                "[permissions] {key}: not usable yet but TCC reports it allowed (a relaunch \
                 should pick it up); not resetting"
            );
        }
        return false;
    }
    tried.store(true, Ordering::Relaxed);
    tprintln!(
        "[permissions] {key}: not available to this copy (TCC {tcc:?}); resetting every \
         ScreenExtend {} row and ScreenExtend's own records so the user starts from an off switch",
        service.tccutil_name()
    );
    let reset = run_tcc_reset(service);
    if reset {
        forget_permission_state(key);
    }
    reset
}

/// `tccutil reset <service> <id>` for every ScreenExtend bundle id, unelevated. True when the
/// running app's own row went.
fn run_tcc_reset(service: TccService) -> bool {
    let running = running_bundle_id();
    let mut running_reset = false;
    for id in reset_targets(running) {
        let args = tccutil_reset_args(service, id);
        match Command::new("/usr/bin/tccutil").args(args).output() {
            Ok(out) if out.status.success() => {
                tprintln!(
                    "[permissions] tccutil reset {} {id}: done",
                    service.tccutil_name()
                );
                if Some(id) == running {
                    running_reset = true;
                }
            }
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr);
                let err = err.trim();
                if tccutil_refused(err) {
                    // one prompt at most: no elevated retry for this
                    teprintln!(
                        "[permissions] tccutil reset {} {id} was refused ({}): {err}; left as \
                         it is",
                        service.tccutil_name(),
                        out.status
                    );
                } else {
                    // an id this Mac never saw has nothing to reset
                    tprintln!(
                        "[permissions] tccutil reset {} {id}: nothing reset ({}): {err}",
                        service.tccutil_name(),
                        out.status
                    );
                }
            }
            Err(e) => teprintln!("[permissions] could not run tccutil: {e}"),
        }
    }
    running_reset
}

/// After a reset: the next request is a first request again, so it raises the system prompt,
/// and nothing shown to the user still talks about the earlier one.
fn forget_permission_state(key: &'static str) {
    forget_request(key);
    match key {
        KEY_ACCESSIBILITY => {
            *AX_REQUESTED_AT.lock().unwrap_or_else(|e| e.into_inner()) = None;
            AX_ASKED_THIS_LAUNCH.store(false, Ordering::Relaxed);
            RESET_ACCESSIBILITY.store(true, Ordering::Relaxed);
        }
        _ => {
            *SCREEN_REQUESTED_AT
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            ASKED_UNDECIDABLE.store(false, Ordering::Relaxed);
            TCC_ALERT_SEEN.store(false, Ordering::Relaxed);
            RESET_SCREEN_RECORDING.store(true, Ordering::Relaxed);
        }
    }
    tprintln!("[permissions] {key}: forgot the earlier request; the next one asks macOS afresh");
}

/// System Audio Recording (the process tap, 14.2+) has no row in the modal. The setup pass asks
/// for it once, before any stream ([`request_system_audio`]); a refusal on record is logged here
/// and never reset, because a reset would put the prompt back over a live session.
fn log_system_audio_denied() {
    if !crate::macos_utils::audio::process_tap::runtime_available() {
        return;
    }
    if tcc_preflight(TccService::SystemAudio) == Some(TccAnswer::Denied) {
        tprintln!(
            "[permissions] system audio: TCC reports this copy denied, so system audio uses \
             ScreenCaptureKit instead of the process tap. Not reset: a reset would put its \
             prompt over a live session. Turn ScreenExtend on under Privacy & Security -> \
             System Audio Recording"
        );
    }
}

/// TCC's System Audio Recording answer for this process, without prompting. `None` where the
/// private read is unavailable. Read at each capture start, so a grant made while running counts.
pub fn system_audio_consent() -> Option<TccAnswer> {
    tcc_preflight(TccService::SystemAudio)
}

/// Whether the setup pass can still raise the System Audio Recording prompt itself: the request
/// call resolves, this process owns its TCC identity (otherwise the prompt names the terminal),
/// and it has not asked before. After one request the tap's ordering falls back on SCK instead.
pub fn system_audio_askable() -> bool {
    tcc_request_fn().is_some()
        && owns_tcc_identity()
        && first_requested_ms(KEY_SYSTEM_AUDIO).is_none()
}

/// The System Audio Recording prompt, raised from the setup pass so it never lands on a live
/// stream (the tap would otherwise raise it at the first audio join). Once ever without a Retry,
/// like Accessibility. Blocks until the user answers, so it runs off the main thread.
fn request_system_audio(explicit_retry: bool, _permit: PromptPermit) -> bool {
    match tcc_preflight(TccService::SystemAudio) {
        Some(TccAnswer::Granted) => return true,
        // macOS will not ask over a refusal on record: the setup pass opens the pane for that
        Some(TccAnswer::Denied) => return false,
        _ => {}
    }
    if first_requested_ms(KEY_SYSTEM_AUDIO).is_some() && !explicit_retry {
        tprintln!("[permissions] system_audio: already requested once; not prompting again");
        return false;
    }
    let Some(request) = tcc_request_fn() else {
        tprintln!(
            "[permissions] system_audio: TCCAccessRequest is not available; the prompt comes \
             from the process tap at the first audio join"
        );
        return false;
    };
    // one alert at a time: after the Accessibility request (its own thread) has asked and its
    // alert is gone. The user may be reading that alert, so this waits up to the pass's patience
    let deadline = Instant::now() + SYSTEM_AUDIO_WAIT;
    let mut quiet_polls = 0u32;
    loop {
        let since_ax = AX_REQUESTED_AT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map(|t| t.elapsed());
        quiet_polls = if tcc_alert_on_screen() {
            0
        } else {
            quiet_polls + 1
        };
        let ax_pending = AX_PROMPTS_PENDING.load(Ordering::SeqCst) > 0;
        if crate::macos_policy::system_audio_prompt_clear(ax_pending, since_ax, quiet_polls) {
            break;
        }
        if Instant::now() >= deadline {
            tprintln!(
                "[permissions] system_audio: another permission alert is still up; not asking \
                 now (the next setup pass asks)"
            );
            return false;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    let done = block2::RcBlock::new(move |granted: u8| {
        let _ = tx.send(granted != 0);
    });
    let name = CFString::from_str(TccService::SystemAudio.tcc_constant());
    // SAFETY: `TCCAccessRequest(CFStringRef, CFDictionaryRef, void (^)(Boolean))`; the block is
    // copied by the callee, and `name` outlives the call
    unsafe {
        request(
            (&*name as *const CFString).cast(),
            ptr::null(),
            block2::RcBlock::as_ptr(&done).cast(),
        )
    };
    let callback = rx.recv_timeout(SYSTEM_AUDIO_CALLBACK).ok();
    let after = tcc_preflight(TccService::SystemAudio);
    // asked once it was seen; an unanswered one is retried by the next pass, but only up to
    // MAX_SYSTEM_AUDIO_TIMEOUTS, counted across launches
    let earlier_timeouts = request_count(KEY_SYSTEM_AUDIO_TIMEOUTS);
    if crate::macos_policy::system_audio_stop_asking(callback, after, earlier_timeouts) {
        record_request(KEY_SYSTEM_AUDIO);
    } else {
        record_request(KEY_SYSTEM_AUDIO_TIMEOUTS);
    }
    tprintln!(
        "[permissions] system_audio: request {} (TCC now {after:?})",
        match callback {
            Some(g) => format!("answered, granted={g}"),
            None => format!("unanswered after {SYSTEM_AUDIO_CALLBACK:?}"),
        }
    );
    callback.unwrap_or(false) || after == Some(TccAnswer::Granted)
}

/// How long the request waits for another permission's alert to clear before giving up. Short:
/// the pass shows "Setting up…" meanwhile, and a skipped request is asked by the next pass.
const SYSTEM_AUDIO_WAIT: Duration = Duration::from_secs(30);
/// The marker row counting System Audio Recording requests that got no callback.
const KEY_SYSTEM_AUDIO_TIMEOUTS: &str = "system_audio_timeout";
/// How long it waits for TCC's callback: the pass shows "Setting up…" until then.
const SYSTEM_AUDIO_CALLBACK: Duration = Duration::from_secs(60);

type TccPreflightFn = unsafe extern "C" fn(*const c_void, *const c_void) -> i32;
type TccRequestFn = unsafe extern "C" fn(*const c_void, *const c_void, *const c_void);

/// A symbol from the private TCC framework, loaded at runtime (never linked). 0 when absent.
fn tcc_symbol(name: &std::ffi::CStr) -> usize {
    for path in [
        c"/System/Library/PrivateFrameworks/TCC.framework/Versions/A/TCC",
        c"/System/Library/PrivateFrameworks/TCC.framework/TCC",
    ] {
        let h = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if h.is_null() {
            continue;
        }
        let sym = unsafe { libc::dlsym(h, name.as_ptr()) };
        if !sym.is_null() {
            return sym as usize;
        }
    }
    0
}

/// `TCCAccessPreflight`. It reads without prompting: 0 allowed, 1 denied, otherwise undecided.
fn tcc_preflight_fn() -> Option<TccPreflightFn> {
    static PTR: OnceLock<usize> = OnceLock::new();
    let p = *PTR.get_or_init(|| {
        let p = tcc_symbol(c"TCCAccessPreflight");
        if p == 0 {
            tprintln!(
                "[permissions] TCCAccessPreflight is not available; resets go by our own reads"
            );
        }
        p
    });
    if p == 0 {
        return None;
    }
    Some(unsafe { std::mem::transmute::<usize, TccPreflightFn>(p) })
}

/// `TCCAccessRequest`, the call that raises a service's consent prompt.
fn tcc_request_fn() -> Option<TccRequestFn> {
    static PTR: OnceLock<usize> = OnceLock::new();
    let p = *PTR.get_or_init(|| tcc_symbol(c"TCCAccessRequest"));
    if p == 0 {
        return None;
    }
    Some(unsafe { std::mem::transmute::<usize, TccRequestFn>(p) })
}

fn tcc_preflight(service: TccService) -> Option<TccAnswer> {
    let f = tcc_preflight_fn()?;
    let name = CFString::from_str(service.tcc_constant());
    let v = unsafe { f((&*name as *const CFString).cast(), ptr::null()) };
    Some(TccAnswer::from_preflight(v))
}

/// The bundle id of the `.app` this process runs from, or `None` for a bare binary.
/// Cached: it cannot change for the life of the process.
fn running_bundle_id() -> Option<&'static str> {
    static ID: OnceLock<Option<String>> = OnceLock::new();
    ID.get_or_init(|| {
        let exe = std::env::current_exe().ok()?;
        let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
        let plist = bundle_path_of(&exe)?.join("Contents/Info.plist");
        let out = Command::new("/usr/libexec/PlistBuddy")
            .arg("-c")
            .arg("Print :CFBundleIdentifier")
            .arg(&plist)
            .output()
            .ok()?;
        let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let valid = out.status.success()
            && !id.is_empty()
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
        valid.then_some(id)
    })
    .as_deref()
}

/// Whether TCC attributes this process's requests to *this app*: an `.app` with a bundle id
/// that LaunchServices started (parent is launchd). A bare binary, or an `.app`'s executable
/// started from a shell (`.../Contents/MacOS/ScreenExtend serve` in Terminal), is attributed to
/// the responsible ancestor instead, so its request neither creates nor answers the app's
/// row. Only an identity-owning process persists the request marker or resets a row.
fn owns_tcc_identity() -> bool {
    static OWNS: OnceLock<bool> = OnceLock::new();
    *OWNS.get_or_init(|| identity_owned(running_bundle_id().is_some(), unsafe { libc::getppid() }))
}

/// Pure half of [`owns_tcc_identity`].
fn identity_owned(has_bundle_id: bool, parent_pid: i32) -> bool {
    has_bundle_id && parent_pid == 1
}

const REQUEST_MARKER_FILE: &str = "permission-requests.json";
/// Tauri's app-local-data directory on macOS is `~/Library/Application Support/<id>`;
/// used only until a command has handed us the resolved one.
const FALLBACK_IDENTIFIER: &str = "app.screenextend.desktop";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequestRecord {
    first_requested_ms: u64,
    last_requested_ms: u64,
    count: u32,
}

static MARKER_DIR: OnceLock<PathBuf> = OnceLock::new();
static MARKER: Mutex<Option<BTreeMap<String, RequestRecord>>> = Mutex::new(None);

pub fn remember_marker_dir(app: &tauri::AppHandle) {
    if MARKER_DIR.get().is_none() {
        if let Ok(dir) = crate::data_dir::local_data_dir(app) {
            let _ = MARKER_DIR.set(dir);
        }
    }
}

fn marker_path() -> Option<PathBuf> {
    if let Some(dir) = crate::data_dir::override_dir() {
        return Some(dir.join(REQUEST_MARKER_FILE));
    }
    if let Some(dir) = MARKER_DIR.get() {
        return Some(dir.join(REQUEST_MARKER_FILE));
    }
    let home = std::env::var_os("HOME")?;
    Some(
        PathBuf::from(home)
            .join("Library/Application Support")
            .join(FALLBACK_IDENTIFIER)
            .join(REQUEST_MARKER_FILE),
    )
}

/// The request record. For a process that owns its TCC identity it is loaded from (and
/// written back to) `permission-requests.json`; for anything else it lives in memory only,
/// so a dev binary's request (attributed by TCC to the terminal) can never suppress the
/// `.app`'s one automatic prompt, and the dev binary may itself prompt once per process.
fn with_marker<R>(f: impl FnOnce(&mut BTreeMap<String, RequestRecord>) -> R) -> R {
    with_marker_for(owns_tcc_identity(), f)
}

fn with_marker_for<R>(
    persist: bool,
    f: impl FnOnce(&mut BTreeMap<String, RequestRecord>) -> R,
) -> R {
    let mut slot = MARKER.lock().unwrap_or_else(|e| e.into_inner());
    let map = slot.get_or_insert_with(|| {
        if !persist {
            return BTreeMap::new();
        }
        marker_path()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    });
    f(map)
}

fn first_requested_ms(key: &str) -> Option<u64> {
    with_marker(|m| m.get(key).map(|r| r.first_requested_ms))
}

fn request_count(key: &str) -> u32 {
    with_marker(|m| m.get(key).map(|r| r.count).unwrap_or(0))
}

fn record_request(key: &str) {
    let now = unix_ms_now();
    let persist = owns_tcc_identity();
    let snapshot = with_marker_for(persist, |m| {
        let r = m.entry(key.to_string()).or_insert(RequestRecord {
            first_requested_ms: now,
            last_requested_ms: now,
            count: 0,
        });
        r.last_requested_ms = now;
        r.count = r.count.saturating_add(1);
        m.clone()
    });
    if !persist {
        tprintln!(
            "[permissions] {key}: requested from a process that does not own the app's TCC \
             identity (no bundle id, or not started by LaunchServices); remembered for this \
             process only"
        );
        return;
    }
    write_marker(&snapshot);
}

/// Drops the record for `key`, so the next request counts as the first.
fn forget_request(key: &str) {
    let persist = owns_tcc_identity();
    let snapshot = with_marker_for(persist, |m| {
        m.remove(key);
        m.clone()
    });
    if persist {
        write_marker(&snapshot);
    }
}

fn write_marker(snapshot: &BTreeMap<String, RequestRecord>) {
    let Some(path) = marker_path() else {
        teprintln!("[permissions] no directory for {REQUEST_MARKER_FILE}; the request is remembered for this run only");
        return;
    };
    let write = || -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(snapshot)?)?;
        std::fs::rename(&tmp, &path)
    };
    if let Err(e) = write() {
        teprintln!(
            "[permissions] could not write {}: {e}; the request is remembered for this run only",
            path.display()
        );
    }
}

fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Every probe, separately and uncollapsed. A disagreement between these *is* the
/// diagnosis, which is why `doctor` prints them individually rather than the one
/// boolean the UI sees.
pub struct ProbeReport {
    pub preflight: Option<bool>,
    pub preflight_us: u128,
    pub window_name: Option<bool>,
    pub window_name_us: u128,
    pub ax_trusted: bool,
    pub ax_secondary: &'static str,
    pub ax_secondary_us: u128,
    pub sck_available: bool,
    pub sck: Option<bool>,
    pub sck_us: u128,
}

pub fn raw_probes() -> ProbeReport {
    let t = Instant::now();
    let preflight = preflight_screen_capture();
    let preflight_us = t.elapsed().as_micros();

    let t = Instant::now();
    let window_name = window_name_probe();
    let window_name_us = t.elapsed().as_micros();

    let ax_trusted = accessibility_trusted();

    let t = Instant::now();
    let ax_secondary = accessibility_api_probe().map_or("not-run", AxSecondary::as_str);
    let ax_secondary_us = t.elapsed().as_micros();

    let sck_available = crate::macos_utils::streamer::screencapturekit_available();
    let t = Instant::now();
    // only after a silent grant: unauthorized, it would raise the system alert from a
    // diagnostic command
    let sck = if sck_available {
        silently_granted_permit().and_then(sck_probe)
    } else {
        None
    };
    let sck_us = t.elapsed().as_micros();

    ProbeReport {
        preflight,
        preflight_us,
        window_name,
        window_name_us,
        ax_trusted,
        ax_secondary,
        ax_secondary_us,
        sck_available,
        sck,
        sck_us,
    }
}

/// The code identity TCC actually matches against, plus the two ways a bundle can
/// end up running from somewhere the user did not expect.
pub struct IdentityReport {
    pub exe_path: String,
    pub bundle_path: Option<String>,
    pub translocated: bool,
    pub designated_requirement: String,
    pub quarantine: String,
    pub sip: String,
    pub pid: i32,
    pub parent_pid: i32,
    pub parent_command: String,
    pub os_version: String,
}

/// The `.app` containing `exe`, if the executable sits in `.../Contents/MacOS/`.
pub fn bundle_path_of(exe: &std::path::Path) -> Option<std::path::PathBuf> {
    let macos_dir = exe.parent()?;
    if macos_dir.file_name()? != "MacOS" {
        return None;
    }
    let contents = macos_dir.parent()?;
    if contents.file_name()? != "Contents" {
        return None;
    }
    let bundle = contents.parent()?;
    (bundle.extension()? == "app").then(|| bundle.to_path_buf())
}

fn shell_out(cmd: &str, args: &[&str]) -> String {
    match Command::new(cmd).args(args).output() {
        Ok(out) => {
            let mut s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let err = String::from_utf8_lossy(&out.stderr);
            let err = err.trim();
            if !err.is_empty() {
                if !s.is_empty() {
                    s.push('\n');
                }
                s.push_str(err);
            }
            if s.is_empty() {
                format!("(no output, exit {})", out.status)
            } else {
                s
            }
        }
        Err(e) => format!("({cmd} failed: {e})"),
    }
}

pub fn identity_report() -> IdentityReport {
    // `current_exe` can return the path as invoked (`./` and all); the `/AppTranslocation/`
    // test and the codesign read need it resolved
    let exe = std::env::current_exe().unwrap_or_default();
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let bundle = bundle_path_of(&exe);
    let signed_path = bundle.clone().unwrap_or_else(|| exe.clone());
    let signed = signed_path.to_string_lossy().to_string();
    let exe_path = exe.to_string_lossy().to_string();

    let parent_pid = unsafe { libc::getppid() };
    let parent_command = shell_out("ps", &["-o", "command=", "-p", &parent_pid.to_string()]);

    IdentityReport {
        translocated: exe_path.contains("/AppTranslocation/"),
        designated_requirement: shell_out("codesign", &["-d", "-r-", "--verbose=4", &signed]),
        quarantine: shell_out("xattr", &["-p", "com.apple.quarantine", &signed]),
        sip: shell_out("csrutil", &["status"]),
        os_version: shell_out("sw_vers", &["-productVersion"]),
        pid: unsafe { libc::getpid() },
        parent_pid,
        parent_command,
        bundle_path: bundle.map(|b| b.to_string_lossy().to_string()),
        exe_path,
    }
}

// Local Network privacy (macOS 15+). There is no API that reads it: the only signal is what a
// send to an address on the local network does. Allowed, it goes out; denied, or while macOS is
// still asking, the kernel refuses it with EHOSTUNREACH before anything leaves the Mac. Where
// the OS has no such check the send just works, so older systems read granted without any
// version test.
//
// The first send under an identity is what raises macOS's alert, so it counts as the prompting
// request: it goes through `prompt_gate`, is recorded in the request marker, and is made once.
// Once it has been made, macOS has its alert up or an answer on record, and a later send raises
// nothing: that is what makes the periodic re-check silent. Before it has been made, the poll
// never sends at all.

/// UDP "discard" (RFC 863): a port whose only defined behaviour is to drop what arrives.
const LAN_PROBE_PORT: u16 = 9;
/// Re-probe cadence while denied or pending: the kernel refuses the send, nothing goes out.
const LAN_REPROBE_DENIED: Duration = Duration::from_secs(2);
/// Re-probe cadence once granted: each probe puts one byte on the network, and a grant rarely
/// goes away mid-session.
const LAN_REPROBE_GRANTED: Duration = Duration::from_secs(60);
/// Re-probe cadence when the probe could not conclude (no LAN, an unexpected error).
const LAN_REPROBE_UNKNOWN: Duration = Duration::from_secs(10);

/// What one probe send concluded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanProbe {
    Granted,
    /// Refused by Local Network privacy: denied, or macOS is still asking.
    Denied,
    /// No IPv4 interface with a broadcast-capable local network to aim at.
    NoLan,
    /// Any other failure. Never read as a refusal.
    Inconclusive,
}

/// Pure: what a probe send's outcome means. Only EHOSTUNREACH is a refusal: the destination is
/// on the interface's own subnet, so a route always exists and that error is the privacy check.
pub fn classify_lan_send(result: Result<(), i32>) -> LanProbe {
    match result {
        Ok(()) => LanProbe::Granted,
        Err(libc::EHOSTUNREACH) => LanProbe::Denied,
        Err(_) => LanProbe::Inconclusive,
    }
}

/// One IPv4 interface address as `getifaddrs` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LanIface {
    pub addr: std::net::Ipv4Addr,
    pub mask: std::net::Ipv4Addr,
}

/// Pure: the subnet's directed broadcast address, or `None` where there is no usable one (a
/// non-contiguous mask, /31 and /32 point-to-point links, loopback, multicast, unspecified).
pub fn directed_broadcast(
    addr: std::net::Ipv4Addr,
    mask: std::net::Ipv4Addr,
) -> Option<std::net::Ipv4Addr> {
    let a = u32::from(addr);
    let m = u32::from(mask);
    let contiguous = m.leading_ones() + m.trailing_zeros() == 32;
    if !contiguous || m.leading_ones() > 30 || m.leading_ones() == 0 {
        return None;
    }
    if addr.is_loopback() || addr.is_multicast() || addr.is_unspecified() || addr.is_broadcast() {
        return None;
    }
    Some(std::net::Ipv4Addr::from(a | !m))
}

/// Pure: where the probe datagram goes. The directed broadcast of the interface that carries
/// the default route (`primary`), else of the first other usable interface, link-local last.
///
/// Why a directed broadcast: it is unambiguously "the local network" to the privacy check,
/// always routable on its own interface, needs no gateway lookup, and to port 9 it is one byte
/// every host drops. A unicast guess (the router, say) could land on some unrelated machine.
pub fn choose_lan_probe_target(
    ifaces: &[LanIface],
    primary: Option<std::net::Ipv4Addr>,
) -> Option<std::net::SocketAddrV4> {
    let usable = |i: &&LanIface| directed_broadcast(i.addr, i.mask).is_some();
    let pick = ifaces
        .iter()
        .filter(usable)
        .find(|i| Some(i.addr) == primary)
        .or_else(|| {
            ifaces
                .iter()
                .filter(usable)
                .find(|i| !i.addr.is_link_local())
        })
        .or_else(|| ifaces.iter().find(usable))?;
    let bcast = directed_broadcast(pick.addr, pick.mask)?;
    Some(std::net::SocketAddrV4::new(bcast, LAN_PROBE_PORT))
}

/// Pure: whether the cached probe answer is old enough to send again.
pub fn lan_reprobe_due(last: Option<LanProbe>, age: Duration) -> bool {
    let every = match last {
        None => return true,
        Some(LanProbe::Denied) => LAN_REPROBE_DENIED,
        Some(LanProbe::Granted) => LAN_REPROBE_GRANTED,
        Some(LanProbe::NoLan | LanProbe::Inconclusive) => LAN_REPROBE_UNKNOWN,
    };
    age >= every
}

/// Up, running, broadcast-capable IPv4 interfaces other than loopback and point-to-point links
/// (VPN tunnels have no local network to reach).
fn lan_interfaces() -> Vec<LanIface> {
    let mut out = Vec::new();
    let mut ifap: *mut libc::ifaddrs = ptr::null_mut();
    unsafe {
        if libc::getifaddrs(&mut ifap) != 0 {
            return out;
        }
        let mut cur = ifap;
        while let Some(ifa) = cur.as_ref() {
            cur = ifa.ifa_next;
            let flags = ifa.ifa_flags;
            let wanted = (libc::IFF_UP | libc::IFF_RUNNING | libc::IFF_BROADCAST) as u32;
            let unwanted = (libc::IFF_LOOPBACK | libc::IFF_POINTOPOINT) as u32;
            if flags & wanted != wanted || flags & unwanted != 0 {
                continue;
            }
            if ifa.ifa_addr.is_null() || ifa.ifa_netmask.is_null() {
                continue;
            }
            if i32::from((*ifa.ifa_addr).sa_family) != libc::AF_INET {
                continue;
            }
            let addr = &*(ifa.ifa_addr as *const libc::sockaddr_in);
            let mask = &*(ifa.ifa_netmask as *const libc::sockaddr_in);
            out.push(LanIface {
                addr: std::net::Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr)),
                mask: std::net::Ipv4Addr::from(u32::from_be(mask.sin_addr.s_addr)),
            });
        }
        libc::freeifaddrs(ifap);
    }
    out
}

/// The source address the default route would use. A UDP `connect` only picks a route and
/// sends nothing; the destination is TEST-NET-1 (RFC 5737), never local, so the privacy check
/// is not involved.
fn default_route_source() -> Option<std::net::Ipv4Addr> {
    let sock = std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    sock.connect((std::net::Ipv4Addr::new(192, 0, 2, 1), LAN_PROBE_PORT))
        .ok()?;
    match sock.local_addr().ok()? {
        std::net::SocketAddr::V4(a) if !a.ip().is_unspecified() => Some(*a.ip()),
        _ => None,
    }
}

/// PROMPTING the first time under an identity (see the section comment). Reachable only with
/// a [`PromptPermit`]: from [`prompt_gate`], or from [`local_network_recheck_permit`] once the
/// first send has been made.
fn lan_probe_send(_permit: PromptPermit) -> LanProbe {
    let Some(target) = choose_lan_probe_target(&lan_interfaces(), default_route_source()) else {
        return LanProbe::NoLan;
    };
    let sent = std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0))
        .and_then(|s| {
            s.set_broadcast(true)?;
            s.send_to(&[0u8], target)
        })
        .map(|_| ())
        .map_err(|e| e.raw_os_error().unwrap_or(-1));
    let probe = classify_lan_send(sent);
    if let Err(code) = sent {
        if probe == LanProbe::Inconclusive {
            tprintln!("[permissions] local_network: the probe send to {target} failed (os error {code}); reading it as unknown");
        }
    }
    probe
}

struct LanCache {
    last: Option<LanProbe>,
    at: Option<Instant>,
}

static LAN_CACHE: Mutex<LanCache> = Mutex::new(LanCache {
    last: None,
    at: None,
});
/// Set while the first, prompting send waits for another permission alert to go away. The
/// re-check must not make that send itself.
static LAN_FIRST_SEND_PENDING: AtomicBool = AtomicBool::new(false);

fn remember_lan(c: &mut LanCache, probe: LanProbe) -> LanProbe {
    if c.last != Some(probe) {
        tprintln!("[permissions] local_network: probe reads {probe:?}");
    }
    c.last = Some(probe);
    c.at = Some(Instant::now());
    probe
}

fn store_lan(probe: LanProbe) -> LanProbe {
    remember_lan(
        &mut LAN_CACHE.lock().unwrap_or_else(|e| e.into_inner()),
        probe,
    )
}

/// A permit for a re-check send: only once the one prompting send has been made under this
/// identity (persisted marker) and is not still waiting to go out. After that, macOS raises
/// nothing for a send, so the re-check is silent.
fn local_network_recheck_permit() -> Option<PromptPermit> {
    let asked = first_requested_ms(KEY_LOCAL_NETWORK).is_some()
        && !LAN_FIRST_SEND_PENDING.load(Ordering::Relaxed);
    asked.then_some(PromptPermit(()))
}

/// The silent Local Network read: the cached answer, re-probed when due and only with a
/// re-check permit. `None` before the first request has been made.
fn local_network_silent() -> Option<LanProbe> {
    let permit = local_network_recheck_permit()?;
    // held across the probe (well under a millisecond) so concurrent polls send once
    let mut c = LAN_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let age = c.at.map_or(Duration::MAX, |at| at.elapsed());
    if !lan_reprobe_due(c.last, age) {
        return c.last;
    }
    Some(remember_lan(&mut c, lan_probe_send(permit)))
}

/// `(state, detail)`
fn local_network_status() -> (&'static str, String) {
    let pending = LAN_FIRST_SEND_PENDING.load(Ordering::Relaxed);
    match local_network_silent() {
        None if pending => (
            STATE_DENIED,
            "Waiting for the other macOS permission alert to close, then ScreenExtend asks for \
             Local Network access."
                .to_string(),
        ),
        // denied so the startup gate makes its one automatic request
        None => (
            STATE_DENIED,
            "Not asked yet. ScreenExtend asks macOS once, when it starts.".to_string(),
        ),
        Some(LanProbe::Granted) => (
            STATE_GRANTED,
            "ScreenExtend can reach devices on this network.".to_string(),
        ),
        Some(LanProbe::Denied) => (
            STATE_DENIED,
            "macOS is not letting ScreenExtend reach devices on this network. If macOS is \
             asking, choose Allow. Otherwise turn ScreenExtend on under System Settings → \
             Privacy & Security → Local Network. Go on regardless starts without it: devices \
             can then connect only through the internet relay."
                .to_string(),
        ),
        Some(LanProbe::NoLan) => (
            STATE_UNKNOWN,
            "Not connected to a local network, so this cannot be checked now.".to_string(),
        ),
        Some(LanProbe::Inconclusive) => (
            STATE_UNKNOWN,
            "Could not be checked. If devices on this network cannot connect, look under \
             System Settings → Privacy & Security → Local Network."
                .to_string(),
        ),
    }
}

/// The Local Network half of [`prompt_gate`]. The automatic request makes the one prompting
/// send, once ever; while another permission alert is up it waits for that to go (macOS may
/// drop a request made under one). Retry probes again at once and opens the Settings pane when
/// it still reads refused: macOS has no reset for this permission and never asks twice.
fn request_local_network(explicit_retry: bool, permit: PromptPermit) -> bool {
    if explicit_retry {
        record_request(KEY_LOCAL_NETWORK);
        let probe = store_lan(lan_probe_send(permit));
        if probe == LanProbe::Denied {
            tprintln!(
                "[permissions] local_network: refused, and macOS has no reset for it (no tccutil \
                 service); only the user's switch in Privacy & Security changes it"
            );
            open_permission_settings(KEY_LOCAL_NETWORK.to_string());
        }
        return probe == LanProbe::Granted;
    }
    static ASKED_THIS_LAUNCH: AtomicBool = AtomicBool::new(false);
    if first_requested_ms(KEY_LOCAL_NETWORK).is_some()
        || ASKED_THIS_LAUNCH.swap(true, Ordering::Relaxed)
    {
        return local_network_silent() == Some(LanProbe::Granted);
    }
    if !tcc_alert_on_screen() {
        // recorded before the send: a process that dies right after has still asked once
        record_request(KEY_LOCAL_NETWORK);
        return store_lan(lan_probe_send(permit)) == LanProbe::Granted;
    }
    LAN_FIRST_SEND_PENDING.store(true, Ordering::Relaxed);
    record_request(KEY_LOCAL_NETWORK);
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(600);
        while tcc_alert_on_screen() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(500));
        }
        store_lan(lan_probe_send(permit));
        LAN_FIRST_SEND_PENDING.store(false, Ordering::Relaxed);
    });
    false
}

/// The probe itself, for callers that are already off the main thread: `ScreenExtend
/// doctor`, and the async command below.
pub fn probe_permissions() -> Vec<PermissionStatus> {
    let (ax_state, ax_relaunch, ax_detail) = accessibility_status();
    let (sr_state, sr_relaunch, sr_detail) = screen_recording_status();
    let (ln_state, ln_detail) = local_network_status();
    vec![
        PermissionStatus {
            key: KEY_ACCESSIBILITY.to_string(),
            name: "Accessibility".to_string(),
            description: "Lets connected devices control this Mac's keyboard and mouse."
                .to_string(),
            state: ax_state.to_string(),
            detail: for_this_settings_app(ax_detail),
            // the startup gate holds for it like Screen Recording; the desktop UI offers "Go on
            // regardless", which lasts until the app quits
            required: true,
            relaunch_required: ax_relaunch,
        },
        PermissionStatus {
            key: KEY_SCREEN_RECORDING.to_string(),
            name: "Screen Recording".to_string(),
            description: "Lets ScreenExtend capture this Mac's screen to stream it.".to_string(),
            state: sr_state.to_string(),
            detail: for_this_settings_app(sr_detail),
            required: true,
            relaunch_required: sr_relaunch,
        },
        PermissionStatus {
            key: KEY_LOCAL_NETWORK.to_string(),
            name: "Local Network".to_string(),
            description: "Lets ScreenExtend stream to and take input from devices on this \
                          network."
                .to_string(),
            state: ln_state.to_string(),
            detail: for_this_settings_app(ln_detail),
            // held like Accessibility and skippable the same way: the internet relay still
            // works without it
            required: true,
            relaunch_required: false,
        },
    ]
}

/// Whether this Mac has Local Network privacy (macOS 15+). A version check, the one exception
/// to probing by capability: the only probe is the send itself, and on a Mac that has the check
/// that send is the prompt.
fn local_network_privacy_exists() -> bool {
    crate::macos_utils::compatibility::os_version().0 >= 15
}

fn perm_seen(state: &str) -> crate::macos_policy::PermSeen {
    use crate::macos_policy::PermSeen;
    match state {
        STATE_GRANTED => PermSeen::Granted,
        STATE_DENIED => PermSeen::Denied,
        _ => PermSeen::Unknown,
    }
}

/// The silent half of the startup setup gate: every row it reads, and nothing that prompts. The
/// one request made here is the first Local Network send on a Mac without Local Network privacy,
/// where it is a plain send and settles that row instead of leaving it "not asked yet".
pub fn observe_setup(audio_driver_package: bool) -> crate::macos_policy::SetupObserved {
    use crate::macos_policy::{PermObs, SetupObserved};
    let lan_privacy = local_network_privacy_exists();
    if !lan_privacy && first_requested_ms(KEY_LOCAL_NETWORK).is_none() {
        prompt_gate(KEY_LOCAL_NETWORK, false);
    }
    let rows = probe_permissions();
    let obs = |key: &str| {
        rows.iter()
            .find(|r| r.key == key)
            .map(|r| PermObs {
                seen: perm_seen(&r.state),
                relaunch: r.relaunch_required,
                asked: first_requested_ms(key).is_some(),
                detail: r.detail.clone(),
            })
            .unwrap_or_default()
    };
    let system_audio = if crate::macos_utils::audio::process_tap::runtime_available() {
        // unreadable is not a refusal
        Some(tcc_preflight(TccService::SystemAudio).unwrap_or(TccAnswer::NotDetermined))
    } else {
        None
    };
    SetupObserved {
        screen_recording: obs(KEY_SCREEN_RECORDING),
        screen_recording_definite: silent_screen_recording() == Silent::DefinitelyDenied,
        screen_recording_preflight: preflight_screen_capture().is_some(),
        screen_recording_asked_here: ASKED_UNDECIDABLE.load(Ordering::Relaxed),
        screen_recording_alert_seen: TCC_ALERT_SEEN.load(Ordering::Relaxed),
        accessibility: obs(KEY_ACCESSIBILITY),
        local_network: lan_privacy.then(|| obs(KEY_LOCAL_NETWORK)),
        audio_driver_missing: crate::macos_utils::audio::probe_audio_backend()
            == crate::macos_utils::audio::AudioBackend::NeedsDriverInstall,
        audio_driver_package,
        system_audio,
        system_audio_askable: system_audio.is_some() && system_audio_askable(),
    }
}

/// Warms the window-list probe on a background thread, so its cold cost (37 ms on 10.15.8,
/// CoreGraphics connecting to WindowServer) is not paid inside the first `check_permissions`,
/// mid-launch. Silent only. It also loads the request marker.
pub fn prime() {
    std::thread::Builder::new()
        .name("se-perm-warm".into())
        .spawn(|| {
            let _ = window_name_probe();
            with_marker(|_| ());
            log_system_audio_denied();
        })
        .ok();
}

/// A plain `fn` command runs on the main thread. Nothing here needs to: the window-list
/// read is CoreGraphics IPC and `AXIsProcessTrusted` is a syscall, so both belong on a
/// blocking thread even at well under a millisecond apiece.
#[tauri::command]
#[specta::specta]
///
/// Silent only: this is what the bootstrap gate and the lapse dialog poll.
pub async fn check_permissions(app: tauri::AppHandle) -> Vec<PermissionStatus> {
    remember_marker_dir(&app);
    tauri::async_runtime::spawn_blocking(probe_permissions)
        .await
        .unwrap_or_else(|e| {
            teprintln!("[permissions] the permission probe thread failed: {e}");
            probe_permissions()
        })
}

/// `CGRequestScreenCaptureAccess` blocks until the user dismisses the OS prompt, which is
/// seconds of a frozen window if it runs on the main thread.
///
/// `key` is a permission key, or [`RETRY_PREFIX`] + a key for an explicit user Retry.
/// Everything goes through [`prompt_gate`]: the first request for a permission prompts,
/// a later automatic one returns the silent answer, and only a Retry prompts again.
#[tauri::command]
#[specta::specta]
pub async fn request_permission(app: tauri::AppHandle, key: String) -> bool {
    remember_marker_dir(&app);
    let (explicit_retry, key) = match key.strip_prefix(RETRY_PREFIX) {
        Some(k) => (true, k.to_string()),
        None => (false, key),
    };
    if explicit_retry && key == KEY_SCREEN_RECORDING && preflight_screen_capture().is_none() {
        // Before macOS 11 a process asks macOS once: a second capture in the same process
        // raises nothing (measured on 10.15). So Retry clears the entry and restarts, and the
        // new process asks first thing.
        reset_unavailable_permission(KEY_SCREEN_RECORDING);
        tprintln!("[permissions] screen_recording: Retry before macOS 11 restarts ScreenExtend to ask again");
        relaunch_app(app);
        return false;
    }
    tauri::async_runtime::spawn_blocking(move || prompt_gate(&key, explicit_retry))
        .await
        .unwrap_or(false)
}

const SETTINGS_PANE_MODERN: &str =
    "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension";
const SETTINGS_PANE_LEGACY: &str = "x-apple.systempreferences:com.apple.preference.security";

#[tauri::command]
#[specta::specta]
pub fn open_permission_settings(key: String) {
    let anchor = match key.as_str() {
        KEY_ACCESSIBILITY => "Privacy_Accessibility",
        KEY_SCREEN_RECORDING => "Privacy_ScreenCapture",
        KEY_LOCAL_NETWORK => "Privacy_LocalNetwork",
        // its "System Audio Recording Only" list sits in the Screen Recording pane
        KEY_SYSTEM_AUDIO => "Privacy_ScreenCapture",
        _ => "Privacy",
    };
    // Ventura renamed the pane. `open` succeeds on an identifier the settings app does not know
    // (System Preferences just opens at its top level), so its exit status cannot pick the
    // pane: which settings app exists does, with the other identifier as a fallback.
    let order = if has_system_settings_app() {
        [SETTINGS_PANE_MODERN, SETTINGS_PANE_LEGACY]
    } else {
        [SETTINGS_PANE_LEGACY, SETTINGS_PANE_MODERN]
    };
    for base in order {
        let url = format!("{base}?{anchor}");
        match Command::new("open").arg(&url).status() {
            Ok(s) if s.success() => return,
            Ok(s) => teprintln!("[permissions] open {url} exited {s}"),
            Err(e) => teprintln!("[permissions] failed to run open for {url}: {e}"),
        }
    }
}

/// Relaunch through LaunchServices rather than by spawning the executable.
///
/// TCC attributes a request to the *responsible* process, and a binary started by
/// another process inherits that process's attribution instead of establishing its
/// own: the documented reason an app launched from a terminal never appears in the
/// Screen Recording list. `open -n -a` hands the launch to LaunchServices, so the
/// new instance is its own responsible process and the grant the user just made
/// applies to it.
#[tauri::command]
#[specta::specta]
pub fn relaunch_app(app: tauri::AppHandle) {
    crate::exit_reason::record("relaunch_app: the desktop UI asked for a restart");
    let exe = std::env::current_exe().unwrap_or_default();
    match bundle_path_of(&exe) {
        Some(bundle) => {
            tprintln!(
                "[permissions] relaunching via LaunchServices: {}",
                bundle.display()
            );
            match Command::new("open")
                .arg("-n")
                .arg("-a")
                .arg(&bundle)
                .spawn()
            {
                Ok(_) => {
                    app.exit(0);
                    return;
                }
                Err(e) => {
                    teprintln!("[permissions] open -n -a failed: {e}; falling back to restart")
                }
            }
        }
        None => teprintln!(
            "[permissions] not running from an .app bundle ({}); falling back to restart",
            exe.display()
        ),
    }
    app.restart();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn bundle_path_is_recognised_only_for_a_real_layout() {
        assert_eq!(
            bundle_path_of(&PathBuf::from(
                "/Applications/ScreenExtend.app/Contents/MacOS/ScreenExtend"
            )),
            Some(PathBuf::from("/Applications/ScreenExtend.app"))
        );
        assert_eq!(
            bundle_path_of(&PathBuf::from("/usr/local/bin/ScreenExtend")),
            None
        );
        assert_eq!(
            bundle_path_of(&PathBuf::from(
                "/tmp/ScreenExtend/Contents/MacOS/ScreenExtend"
            )),
            None
        );
    }

    /// The window-list probe has to be cheap enough to sit inline in a command the
    /// permission gate polls, and it must never claim a definite answer when there
    /// is nothing on screen to read.
    #[test]
    fn window_name_probe_is_cheap_and_tri_state() {
        let mut warm = Vec::new();
        for i in 0..6 {
            let t = Instant::now();
            let r = window_name_probe();
            let us = t.elapsed().as_micros();
            eprintln!("window_name_probe #{i} -> {r:?} in {us} us");
            if i > 0 {
                warm.push(us);
            }
        }
        warm.sort_unstable();
        let median = warm[warm.len() / 2];
        eprintln!("window_name_probe warm median: {median} us");
        // the gate polls this at 5 Hz, so the warm cost is the one that matters; the first
        // call also pays CoreGraphics' one-off setup
        assert!(median < 100_000, "warm window-list probe took {median} us");
    }

    /// A negative preflight must never be the whole answer, and an unknown read must
    /// never be reported as denied.
    #[test]
    fn status_is_tri_state_and_never_panics() {
        let (state, _relaunch, detail) = screen_recording_status();
        eprintln!("screen_recording_status -> {state} ({detail})");
        assert!(
            matches!(state, STATE_GRANTED | STATE_DENIED | STATE_UNKNOWN),
            "unexpected state {state}"
        );
        assert!(!detail.is_empty());
        let (state, _, detail) = accessibility_status();
        eprintln!("accessibility_status -> {state} ({detail})");
        assert!(matches!(
            state,
            STATE_GRANTED | STATE_DENIED | STATE_UNKNOWN
        ));
        assert!(!detail.is_empty());
    }

    /// A panicking probe loses its own result and nothing else: the slot must still
    /// accept the next refresh instead of reporting a permanent denial.
    #[test]
    fn a_panicking_probe_does_not_wedge_the_slot() {
        static SLOT: BgProbe<bool> = BgProbe::new();
        fn boom() -> Option<bool> {
            panic!("probe blew up");
        }
        fn fine() -> Option<bool> {
            Some(true)
        }
        assert_eq!(SLOT.get("test", boom), None);
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            !SLOT.state.lock().unwrap_or_else(|e| e.into_inner()).running,
            "the slot stayed marked as running after a panic"
        );
        SLOT.state.lock().unwrap_or_else(|e| e.into_inner()).last_at =
            Some(Instant::now() - PROBE_REFRESH - Duration::from_secs(1));
        assert_eq!(SLOT.get("test", fine), None);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            SLOT.state.lock().unwrap_or_else(|e| e.into_inner()).last,
            Some(true)
        );
    }

    fn scan(candidates: usize, owners: usize, named: usize) -> Option<WindowScan> {
        Some(WindowScan {
            candidates,
            owners,
            named,
        })
    }

    /// What every caller does with a silent answer, mirrored from the call sites:
    /// `ensure_screen_recording_access` (refuses a join), the watchdog (kicks on
    /// `screen_recording_live() == Some(false)`), and `prompt_policy` on an explicit Retry
    /// from an identity-owning `.app` (resets the TCC row).
    fn consequences(state: Silent) -> (bool, bool, bool) {
        let refuses_join = state == Silent::DefinitelyDenied;
        let live = match state {
            Silent::Granted => Some(true),
            Silent::DefinitelyDenied => Some(false),
            Silent::Unknown => None,
        };
        let kicks = live == Some(false);
        let resets = prompt_policy(Some(1), true, state, true).may_reset;
        (refuses_join, kicks, resets)
    }

    /// A process that started unauthorized (preflight cached false), was granted while
    /// running, and then the user pressed Show Desktop, so there is no foreign window on
    /// screen or off it to read. That is `Unknown`, and `Unknown` refuses nothing, kicks
    /// nothing and resets nothing.
    #[test]
    fn granted_while_running_then_nothing_on_screen_is_unknown_and_harmless() {
        for confirmed in [false, true] {
            let r = classify_screen_recording(confirmed, Some(false), None, false);
            assert_eq!(r.state, Silent::Unknown, "confirmed={confirmed}: {r:?}");
            let r = classify_screen_recording(confirmed, Some(false), scan(0, 0, 0), false);
            assert_eq!(r.state, Silent::Unknown, "confirmed={confirmed}: {r:?}");
            assert_eq!(consequences(r.state), (false, false, false));
        }
        // and the moment any titled window exists, anywhere, it is a grant
        let r = classify_screen_recording(false, Some(false), scan(0, 0, 0), true);
        assert_eq!((r.state, r.source), (Silent::Granted, SRC_OFFSCREEN_TITLE));
        let r = classify_screen_recording(false, Some(false), scan(3, 2, 1), false);
        assert_eq!((r.state, r.source), (Silent::Granted, SRC_WINDOW_TITLE));
    }

    #[test]
    fn definite_denial_needs_enough_untitled_windows_from_enough_apps() {
        let r = classify_screen_recording(false, Some(false), scan(2, 2, 0), false);
        assert_eq!(
            (r.state, r.source),
            (Silent::DefinitelyDenied, SRC_UNTITLED_WINDOWS)
        );
        assert_eq!(consequences(r.state), (true, true, true));
        // preflight unavailable does not matter: the evidence is the window list
        let r = classify_screen_recording(false, None, scan(5, 3, 0), false);
        assert_eq!(r.state, Silent::DefinitelyDenied);

        // one untitled window, or several from one app: not enough
        for s in [scan(1, 1, 0), scan(4, 1, 0)] {
            let r = classify_screen_recording(false, Some(false), s, false);
            assert_eq!(
                (r.state, r.source),
                (Silent::Unknown, SRC_TOO_FEW_WINDOWS),
                "{s:?}"
            );
            assert_eq!(consequences(r.state), (false, false, false));
        }
        // a titled window off screen outweighs untitled ones on screen
        let r = classify_screen_recording(false, Some(false), scan(4, 3, 0), true);
        assert_eq!(r.state, Silent::Granted);
    }

    /// Once this process has proven a grant, nothing it reads later is a definite denial.
    #[test]
    fn a_confirmed_process_is_never_definitely_denied() {
        for preflight in [None, Some(false)] {
            for s in [
                None,
                scan(0, 0, 0),
                scan(1, 1, 0),
                scan(2, 2, 0),
                scan(9, 6, 0),
            ] {
                let r = classify_screen_recording(true, preflight, s, false);
                assert_ne!(
                    r.state,
                    Silent::DefinitelyDenied,
                    "{preflight:?} {s:?}: {r:?}"
                );
                assert_eq!(consequences(r.state), (false, false, false));
            }
        }
    }

    /// The cached preflight negative is never the whole answer.
    #[test]
    fn preflight_negative_alone_is_never_definite() {
        let r = classify_screen_recording(false, Some(false), None, false);
        assert_eq!((r.state, r.source), (Silent::Unknown, SRC_NOTHING_TO_READ));
        let r = classify_screen_recording(false, Some(true), scan(9, 6, 0), false);
        assert_eq!((r.state, r.source), (Silent::Granted, SRC_PREFLIGHT));
    }

    #[test]
    fn accessibility_is_definite_only_when_both_reads_agree() {
        assert_eq!(classify_accessibility(true, None).state, Silent::Granted);
        assert_eq!(
            classify_accessibility(true, Some(AxSecondary::ApiDisabled)).state,
            Silent::Granted
        );
        assert_eq!(
            classify_accessibility(false, Some(AxSecondary::ApiDisabled)).state,
            Silent::DefinitelyDenied
        );
        for secondary in [
            None,
            Some(AxSecondary::Unreadable),
            Some(AxSecondary::Enabled),
        ] {
            let r = classify_accessibility(false, secondary);
            assert_eq!(r.state, Silent::Unknown, "{secondary:?}");
            assert!(!prompt_policy(Some(1), true, r.state, true).may_reset);
        }
    }

    const EARLIER: u64 = 1_700_000_000_000;

    fn decide(first: Option<u64>, retry: bool, silent: Silent) -> PromptDecision {
        prompt_policy(first, retry, silent, true)
    }

    #[test]
    fn first_request_prompts() {
        for silent in [Silent::DefinitelyDenied, Silent::Unknown] {
            let d = decide(None, false, silent);
            assert!(d.may_prompt && !d.may_reset, "{silent:?}: {d:?}");
        }
    }

    /// A poll is an automatic request with a request already on record (the first one
    /// recorded it): it must never prompt, in this process or after a relaunch.
    #[test]
    fn poll_never_prompts() {
        for silent in [Silent::DefinitelyDenied, Silent::Unknown, Silent::Granted] {
            let d = decide(Some(EARLIER), false, silent);
            assert!(!d.may_prompt && !d.may_reset, "{silent:?}: {d:?}");
        }
    }

    /// A Retry on a definite denial resets, whenever the first request happened, including
    /// earlier in this same process.
    #[test]
    fn retry_on_a_definite_denial_resets_then_prompts() {
        for first in [None, Some(EARLIER)] {
            let d = decide(first, true, Silent::DefinitelyDenied);
            assert!(d.may_prompt && d.may_reset, "{first:?}: {d:?}");
        }
    }

    #[test]
    fn retry_never_resets_on_unknown_or_without_the_identity() {
        // `Unknown` is what a grant made a moment ago looks like
        let d = decide(Some(EARLIER), true, Silent::Unknown);
        assert!(d.may_prompt && !d.may_reset, "{d:?}");
        // a bare binary, or an .app started from a shell: TCC attributes it elsewhere
        let d = prompt_policy(Some(EARLIER), true, Silent::DefinitelyDenied, false);
        assert!(d.may_prompt && !d.may_reset, "{d:?}");
    }

    #[test]
    fn granted_never_prompts() {
        for first in [None, Some(EARLIER)] {
            for retry in [false, true] {
                let d = decide(first, retry, Silent::Granted);
                assert!(!d.may_prompt && !d.may_reset, "{first:?} {retry}: {d:?}");
            }
        }
    }

    #[test]
    fn only_a_launchservices_started_app_owns_its_identity() {
        assert!(identity_owned(true, 1));
        assert!(!identity_owned(false, 1), "a bare binary");
        assert!(
            !identity_owned(true, 4242),
            "an .app executable started from a shell"
        );
        assert!(!identity_owned(false, 4242));
        // `cargo test` is a bare binary started by cargo
        assert!(!owns_tcc_identity());
    }

    /// A bare binary keeps its request in memory and never reads or writes the marker file,
    /// so a dev session cannot suppress the `.app`'s one automatic prompt.
    #[test]
    fn a_bare_binary_never_persists_the_marker() {
        assert!(!owns_tcc_identity());
        let before =
            marker_path().and_then(|p| std::fs::metadata(p).ok().map(|m| m.modified().ok()));
        record_request("test-only-key");
        let after =
            marker_path().and_then(|p| std::fs::metadata(p).ok().map(|m| m.modified().ok()));
        assert_eq!(before, after, "a bare binary wrote the request marker");
        assert!(
            first_requested_ms("test-only-key").is_some(),
            "not remembered in memory"
        );
    }

    #[test]
    fn the_request_marker_round_trips() {
        let mut m = BTreeMap::new();
        m.insert(
            KEY_SCREEN_RECORDING.to_string(),
            RequestRecord {
                first_requested_ms: 1,
                last_requested_ms: 2,
                count: 3,
            },
        );
        let json = serde_json::to_string(&m).unwrap();
        assert_eq!(
            json,
            r#"{"screen_recording":{"firstRequestedMs":1,"lastRequestedMs":2,"count":3}}"#
        );
        let back: BTreeMap<String, RequestRecord> = serde_json::from_str(&json).unwrap();
        assert_eq!(back, m);
    }

    fn v4(s: &str) -> std::net::Ipv4Addr {
        s.parse().unwrap()
    }

    #[test]
    fn only_ehostunreach_reads_as_a_local_network_refusal() {
        assert_eq!(classify_lan_send(Ok(())), LanProbe::Granted);
        assert_eq!(classify_lan_send(Err(libc::EHOSTUNREACH)), LanProbe::Denied);
        for code in [
            libc::ENETUNREACH,
            libc::EACCES,
            libc::EPERM,
            libc::ENOBUFS,
            libc::EADDRNOTAVAIL,
            -1,
        ] {
            assert_eq!(
                classify_lan_send(Err(code)),
                LanProbe::Inconclusive,
                "{code}"
            );
        }
        // the number the stream logged when macOS refused it
        assert_eq!(libc::EHOSTUNREACH, 65);
    }

    #[test]
    fn directed_broadcast_needs_a_real_subnet() {
        assert_eq!(
            directed_broadcast(v4("192.168.1.23"), v4("255.255.255.0")),
            Some(v4("192.168.1.255"))
        );
        assert_eq!(
            directed_broadcast(v4("10.4.7.9"), v4("255.255.240.0")),
            Some(v4("10.4.15.255"))
        );
        assert_eq!(
            directed_broadcast(v4("172.16.11.91"), v4("255.255.252.0")),
            Some(v4("172.16.11.255"))
        );
        // /30 is the smallest subnet with a broadcast address
        assert_eq!(
            directed_broadcast(v4("10.0.0.1"), v4("255.255.255.252")),
            Some(v4("10.0.0.3"))
        );
        for (addr, mask) in [
            ("10.0.0.1", "255.255.255.254"),
            ("10.0.0.1", "255.255.255.255"),
            ("10.0.0.1", "0.0.0.0"),
            ("10.0.0.1", "255.0.255.0"),
            ("127.0.0.1", "255.0.0.0"),
            ("0.0.0.0", "255.255.255.0"),
            ("224.0.0.251", "255.255.255.0"),
            ("255.255.255.255", "255.255.255.0"),
        ] {
            assert_eq!(
                directed_broadcast(v4(addr), v4(mask)),
                None,
                "{addr}/{mask}"
            );
        }
    }

    #[test]
    fn the_probe_aims_at_the_default_route_interface_first() {
        let wifi = LanIface {
            addr: v4("192.168.1.23"),
            mask: v4("255.255.255.0"),
        };
        let ether = LanIface {
            addr: v4("10.0.0.5"),
            mask: v4("255.255.0.0"),
        };
        let link_local = LanIface {
            addr: v4("169.254.3.4"),
            mask: v4("255.255.0.0"),
        };
        let p2p = LanIface {
            addr: v4("10.9.9.9"),
            mask: v4("255.255.255.255"),
        };
        let target = |ifaces: &[LanIface], primary: Option<&str>| {
            choose_lan_probe_target(ifaces, primary.map(v4)).map(|a| (*a.ip(), a.port()))
        };
        assert_eq!(
            target(&[wifi, ether], Some("10.0.0.5")),
            Some((v4("10.0.255.255"), LAN_PROBE_PORT))
        );
        // no default route (an offline LAN): the first usable interface
        assert_eq!(
            target(&[wifi, ether], None),
            Some((v4("192.168.1.255"), LAN_PROBE_PORT))
        );
        // the default route on an interface with no broadcast (a VPN): any LAN still counts
        assert_eq!(
            target(&[p2p, wifi], Some("10.9.9.9")),
            Some((v4("192.168.1.255"), LAN_PROBE_PORT))
        );
        // link-local only when nothing else is there (two Macs on a cable)
        assert_eq!(
            target(&[link_local, wifi], None),
            Some((v4("192.168.1.255"), LAN_PROBE_PORT))
        );
        assert_eq!(
            target(&[link_local], None),
            Some((v4("169.254.255.255"), LAN_PROBE_PORT))
        );
        assert_eq!(target(&[p2p], None), None);
        assert_eq!(target(&[], Some("192.168.1.23")), None);
        assert_eq!(LAN_PROBE_PORT, 9);
    }

    #[test]
    fn the_local_network_recheck_is_rate_limited_by_what_it_last_saw() {
        let s = Duration::from_secs;
        assert!(lan_reprobe_due(None, Duration::ZERO));
        // denied: the kernel refuses the send, so a fast re-check costs nothing on the wire
        assert!(!lan_reprobe_due(Some(LanProbe::Denied), s(1)));
        assert!(lan_reprobe_due(Some(LanProbe::Denied), s(2)));
        // granted: one byte goes out per probe, so rarely
        assert!(!lan_reprobe_due(Some(LanProbe::Granted), s(2)));
        assert!(!lan_reprobe_due(Some(LanProbe::Granted), s(59)));
        assert!(lan_reprobe_due(Some(LanProbe::Granted), s(60)));
        for p in [LanProbe::NoLan, LanProbe::Inconclusive] {
            assert!(!lan_reprobe_due(Some(p), s(9)), "{p:?}");
            assert!(lan_reprobe_due(Some(p), s(10)), "{p:?}");
        }
        assert!(lan_reprobe_due(Some(LanProbe::Granted), Duration::MAX));
    }

    /// Sends one real probe datagram. Ignored: on a Mac where Local Network has never been asked
    /// this raises macOS's alert, so it runs only by hand (`cargo test -- --ignored live_lan`).
    #[test]
    #[ignore]
    fn live_lan_probe() {
        let ifaces = lan_interfaces();
        let primary = default_route_source();
        eprintln!("interfaces {ifaces:?}, default route source {primary:?}");
        eprintln!("target {:?}", choose_lan_probe_target(&ifaces, primary));
        eprintln!("probe {:?}", lan_probe_send(PromptPermit(())));
    }

    /// The production half of this file, comment lines removed.
    fn code_lines(src: &str) -> Vec<&str> {
        let end = src.find("#[cfg(test)]\nmod tests").unwrap_or(src.len());
        src[..end]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect()
    }

    /// The name and signature of the `fn` enclosing line `idx`.
    fn enclosing_fn(lines: &[&str], idx: usize) -> (String, String) {
        for i in (0..=idx).rev() {
            let t = lines[i].trim_start();
            let t = t.strip_prefix("pub ").unwrap_or(t);
            let t = t.strip_prefix("async ").unwrap_or(t);
            if let Some(rest) = t.strip_prefix("fn ") {
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                let mut sig = String::new();
                for l in &lines[i..] {
                    sig.push_str(l);
                    if l.contains('{') {
                        break;
                    }
                }
                return (name, sig);
            }
        }
        panic!("no enclosing fn for line {idx}: {}", lines[idx]);
    }

    fn sites(lines: &[&str], needle: &str) -> Vec<(String, String)> {
        lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.contains(needle))
            .map(|(i, _)| enclosing_fn(lines, i))
            .collect()
    }

    #[test]
    fn prompting_calls_sit_behind_the_permit() {
        let src = include_str!("permissions.rs");
        let lines = code_lines(src);

        // exactly three places mint a permit
        let no_decl: Vec<&str> = lines
            .iter()
            .map(|l| {
                if l.contains("struct PromptPermit") {
                    ""
                } else {
                    l
                }
            })
            .collect();
        let mut mints: Vec<String> = sites(&no_decl, "PromptPermit(())")
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        mints.dedup();
        assert_eq!(
            mints,
            [
                "ask_undecidable",
                "silently_granted_permit",
                "capture_start_permit",
                "prompt_gate",
                "local_network_recheck_permit"
            ]
        );

        // every prompting call site is inside a fn that demands a permit
        for needle in [
            "\"CGRequestScreenCaptureAccess\"",
            "\"CGWindowListCreateImage\"",
            "AXTrustedCheckOptionPrompt",
            "AXIsProcessTrustedWithOptions((",
            "sck::probe_screen_recording(",
            ".send_to(",
        ] {
            let found = sites(&lines, needle);
            assert!(!found.is_empty(), "{needle} not found; update this test");
            for (name, sig) in found {
                assert!(
                    sig.contains("PromptPermit"),
                    "{needle} is reachable from `{name}`, which takes no PromptPermit: {sig}"
                );
            }
        }

        // the periodic entry points never mint one
        for (name, body_must_not) in [
            ("check_permissions", "prompt_gate"),
            ("probe_permissions", "prompt_gate"),
            ("screen_recording_status", "prompt_gate"),
            ("accessibility_status", "prompt_gate"),
            ("screen_recording_live", "prompt_gate"),
            ("screen_recording_silent", "prompt_gate"),
            ("classify_screen_recording", "prompt_gate"),
            ("silent_accessibility", "prompt_gate"),
            ("prime", "prompt_gate"),
            ("local_network_status", "prompt_gate"),
            ("local_network_silent", "prompt_gate"),
        ] {
            let start = lines
                .iter()
                .position(|l| {
                    let t = l.trim_start();
                    t.starts_with(&format!("pub fn {name}("))
                        || t.starts_with(&format!("fn {name}("))
                        || t.starts_with(&format!("pub async fn {name}("))
                })
                .unwrap_or_else(|| panic!("fn {name} not found"));
            let body: String = lines[start..]
                .iter()
                .skip(1)
                .take_while(|l| !l.starts_with('}'))
                .copied()
                .collect::<Vec<_>>()
                .join("\n");
            for forbidden in [body_must_not, "PromptPermit(())", "sck_probe("] {
                assert!(
                    !body.contains(forbidden),
                    "periodic path `{name}` reaches `{forbidden}`"
                );
            }
        }
    }

    /// Outside this file, nothing may call a prompting API without a permit: the
    /// SCK probe and the capture-access helpers demand one in their signatures, and
    /// the raw request symbols do not appear at all.
    #[test]
    fn no_other_file_reaches_a_prompting_api() {
        let sck = include_str!("streamer/sck.rs");
        let sck_lines = code_lines(sck);
        for (name, sig) in sites(&sck_lines, "pub fn probe_screen_recording(") {
            assert!(sig.contains("PromptPermit"), "sck::{name}: {sig}");
        }

        let streamer = include_str!("streamer/mod.rs");
        let streamer_lines = code_lines(streamer);
        for (name, sig) in sites(&streamer_lines, "sck::probe_screen_recording(") {
            assert!(sig.contains("PromptPermit"), "streamer::{name}: {sig}");
        }
        for (name, sig) in sites(&streamer_lines, "cgds::probe_screen_recording(") {
            assert!(sig.contains("PromptPermit"), "streamer::{name}: {sig}");
        }

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stack = vec![root];
        let mut offenders = Vec::new();
        let mut gate_callers = Vec::new();
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().and_then(|e| e.to_str()) != Some("rs")
                    || path.ends_with("macos_utils/permissions.rs")
                {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                let lines = code_lines(&text);
                for (name, _) in sites(&lines, "permissions::prompt_gate(") {
                    let file = path.file_name().unwrap().to_string_lossy().to_string();
                    gate_callers.push(format!("{file}::{name}"));
                }
                for line in lines {
                    if line.contains("CGRequestScreenCaptureAccess")
                        || line.contains("CGWindowListCreateImage")
                        || line.contains("AXTrustedCheckOptionPrompt")
                        || line.contains("AXIsProcessTrustedWithOptions")
                    {
                        offenders.push(format!("{}: {}", path.display(), line.trim()));
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "prompting calls outside the gate:\n{}",
            offenders.join("\n")
        );
        // the deliberate allow-list of `prompt_gate` callers outside this file: `serve` makes
        // the one first Screen Recording request a headless host would otherwise never make
        // (without it the app never appears in the Screen Recording list); and the audio worker
        // asks again, once, when a rebuild after a system stop is refused for want of Screen
        // Recording. Any other outside caller is a new prompting path
        gate_callers.sort();
        assert_eq!(
            gate_callers,
            [
                "cli.rs::run_serve",
                "mod.rs::ask_again_if_refused_for_permission"
            ],
            "prompt_gate callers outside permissions.rs"
        );
    }
}
