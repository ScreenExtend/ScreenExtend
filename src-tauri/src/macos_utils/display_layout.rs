//! The display arrangement on macOS, through CoreGraphics display configuration.
//!
//! Only `CGConfigureDisplayOrigin` is ever written, inside one transaction committed with
//! `kCGConfigurePermanently` so the arrangement survives a reboot the way the system settings
//! save it. No mode, mirror or fade call is made. A permanent commit saves the whole
//! configuration of the connected set, so the screens guard in `virtual_display` snapshots every
//! screen that is not ours first and puts back, for the session, any whose mode moved.
//!
//! Ids are display UUIDs (`CGDisplayCreateUUIDFromDisplayID`): stable across reboots and
//! replugs, where a `CGDirectDisplayID` is not. Positions are global points with the main
//! display at (0, 0); the display at (0, 0) IS the main display on macOS, so applying always
//! translates the layout to keep the current main there and never moves another display onto
//! it.

use std::collections::{HashMap, HashSet};
use std::ffi::{c_char, c_void, CStr};
use std::ptr::NonNull;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{msg_send, sel};
use objc2_core_foundation::{CFRetained, CFUUID};
use objc2_core_graphics::{
    CGBeginDisplayConfiguration, CGCancelDisplayConfiguration, CGCompleteDisplayConfiguration,
    CGConfigureDisplayOrigin, CGConfigureOption, CGDirectDisplayID, CGDisplayBounds,
    CGDisplayChangeSummaryFlags, CGDisplayConfigRef, CGDisplayCopyDisplayMode, CGDisplayIsBuiltin,
    CGDisplayIsInMirrorSet, CGDisplayIsMain, CGDisplayMirrorsDisplay, CGDisplayMode,
    CGDisplayPrimaryDisplay, CGDisplayRegisterReconfigurationCallback,
    CGDisplayRemoveReconfigurationCallback, CGError, CGGetOnlineDisplayList,
};
use objc2_foundation::NSString;

use super::virtual_display::{
    bounded, check_foreign_screens, foreign_screens, our_display_ids, watch_foreign_screens,
};
use crate::display_layout::{ArrangedDisplay, DisplayArranger, DisplayLayout, DisplayPlacement};
use crate::streamer::lock::LockExt;

// ColorSync has exported this since 10.4 and has been its own framework since 10.13; the
// 10.15 SDK's ColorSync.tbd lists it, so the link-time reference binds on the floor.
#[link(name = "ColorSync", kind = "framework")]
extern "C" {
    fn CGDisplayCreateUUIDFromDisplayID(display: u32) -> *mut CFUUID;
}

/// The id the UI is given back when the displays it arranged are no longer the ones connected.
const CHANGED: &str = "the displays changed; reopen the arrangement";
/// How long WindowServer gets to finish the commit before apply stops waiting for it.
const COMMIT_LIMIT: Duration = Duration::from_secs(5);
/// How long apply waits for the new origins to show in `CGDisplayBounds`.
const SETTLE_LIMIT: Duration = Duration::from_millis(1000);
/// Before this, two equal readings may simply be the old layout not yet replaced.
const SETTLE_MIN: Duration = Duration::from_millis(300);
const SETTLE_POLL: Duration = Duration::from_millis(20);
/// How long after an apply a matching change is still taken as its echo.
const ECHO_WINDOW: Duration = Duration::from_secs(3);
/// Fractional point origins round either way; anything closer than this is the same place.
const ECHO_TOLERANCE: i32 = 2;
/// A burst of reconfiguration callbacks and notifications is read once, after this much quiet.
const DEBOUNCE: Duration = Duration::from_millis(250);
const MAX_DISPLAYS: usize = 32;

pub struct MacosArranger;

impl DisplayArranger for MacosArranger {
    fn read() -> Result<DisplayLayout, String> {
        read_layout()
    }

    fn apply(placements: &[DisplayPlacement]) -> Result<DisplayLayout, String> {
        apply_layout(placements)
    }
}

/// The name the shared command layer reaches every OS by.
pub type Arranger = MacosArranger;

/// One online display as CoreGraphics reports it, before it becomes an [`ArrangedDisplay`].
#[derive(Clone, Debug, PartialEq)]
struct RawDisplay {
    cg: u32,
    id: String,
    /// `NSScreen.localizedName`, when one was known.
    name: Option<String>,
    /// `(x, y, width, height)` in global points.
    rect: (i32, i32, i32, i32),
    main: bool,
    builtin: bool,
    ours: bool,
    in_mirror_set: bool,
    /// The display this one mirrors, or itself.
    master: u32,
    refresh_hz: Option<f64>,
}

impl RawDisplay {
    fn has_size(&self) -> bool {
        self.rect.2 > 0 && self.rect.3 > 0
    }
}

/// The mirror master `r` moves with: its own master when that is online, otherwise itself.
fn master_of<'a>(raws: &'a [RawDisplay], r: &'a RawDisplay) -> &'a RawDisplay {
    raws.iter().find(|m| m.cg == r.master).unwrap_or(r)
}

/// The rectangle a display is shown at: its master's origin (mirrors share one picture), its
/// own size when it has one. `None` for a display with no size at all (inactive).
fn shown_rect(raws: &[RawDisplay], r: &RawDisplay) -> Option<(i32, i32, i32, i32)> {
    let m = master_of(raws, r);
    let (w, h) = if r.has_size() {
        (r.rect.2, r.rect.3)
    } else {
        (m.rect.2, m.rect.3)
    };
    let origin = if m.has_size() {
        (m.rect.0, m.rect.1)
    } else {
        (r.rect.0, r.rect.1)
    };
    (w > 0 && h > 0).then_some((origin.0, origin.1, w, h))
}

/// The arrangement the UI sees. Pure.
fn layout_from(raws: &[RawDisplay]) -> DisplayLayout {
    let mut others = 0;
    let displays = raws
        .iter()
        .filter_map(|r| {
            let (x, y, w, h) = shown_rect(raws, r)?;
            let name = r.name.clone().unwrap_or_else(|| {
                if r.builtin {
                    "Built-in Display".to_string()
                } else if r.ours {
                    "ScreenExtend Display".to_string()
                } else {
                    others += 1;
                    format!("Display {others}")
                }
            });
            Some(ArrangedDisplay {
                id: r.id.clone(),
                name,
                x,
                y,
                width: w as u32,
                height: h as u32,
                primary: r.main,
                ours: r.ours,
                mirror_group: r.in_mirror_set.then_some(master_of(raws, r).cg),
                refresh_hz: r.refresh_hz,
                // the command layer links ours to their joins
                join_id: None,
            })
        })
        .collect();
    DisplayLayout {
        displays,
        units: "points".to_string(),
        can_apply: true,
        reason: None,
    }
}

/// One origin to configure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Move {
    cg: u32,
    x: i32,
    y: i32,
}

/// What an apply will configure, and where every shown display should end up.
#[derive(Debug, PartialEq)]
struct Plan {
    moves: Vec<Move>,
    expected: Vec<(String, i32, i32)>,
}

/// Turns the UI's placements into origins to configure. Pure.
///
/// Mirror sets move by their master only: a placement on a member moves the master, unless the
/// master was named too. Displays not named keep their position. The whole result is then
/// translated so the current main display stays at (0, 0), and no other display may land there.
fn plan_moves(raws: &[RawDisplay], placements: &[DisplayPlacement]) -> Result<Plan, String> {
    let shown: Vec<&RawDisplay> = raws
        .iter()
        .filter(|r| shown_rect(raws, r).is_some())
        .collect();
    let mut target: HashMap<u32, (i32, i32)> = HashMap::new();
    for r in &shown {
        let m = master_of(raws, r);
        if let Some((x, y, _, _)) = shown_rect(raws, m) {
            target.insert(m.cg, (x, y));
        }
    }
    let current = target.clone();
    let mut resolved = Vec::with_capacity(placements.len());
    for p in placements {
        let Some(r) = shown.iter().find(|r| r.id.eq_ignore_ascii_case(&p.id)) else {
            return Err(CHANGED.to_string());
        };
        resolved.push((*r, p));
    }
    let mut named: HashSet<u32> = HashSet::new();
    // masters first, so a member's placement never overrides its master's own
    for (r, p) in resolved
        .iter()
        .filter(|(r, _)| master_of(raws, r).cg == r.cg)
    {
        target.insert(r.cg, (p.x, p.y));
        named.insert(r.cg);
    }
    for (r, p) in resolved
        .iter()
        .filter(|(r, _)| master_of(raws, r).cg != r.cg)
    {
        let m = master_of(raws, r).cg;
        if named.insert(m) {
            target.insert(m, (p.x, p.y));
        }
    }
    let Some(main) = shown.iter().find(|r| r.main) else {
        return Err("macOS reports no main display; reopen the arrangement".to_string());
    };
    let anchor = master_of(raws, main).cg;
    let (ox, oy) = target.get(&anchor).copied().unwrap_or((0, 0));
    for v in target.values_mut() {
        *v = (v.0 - ox, v.1 - oy);
    }
    if target.iter().any(|(cg, at)| *cg != anchor && *at == (0, 0)) {
        return Err(
            "only the main display can sit at the top-left corner; move the other display \
             off it"
                .to_string(),
        );
    }
    let mut moves: Vec<Move> = target
        .iter()
        .filter(|(cg, at)| current.get(cg) != Some(at))
        .map(|(cg, at)| Move {
            cg: *cg,
            x: at.0,
            y: at.1,
        })
        .collect();
    moves.sort_by_key(|m| m.cg);
    let expected = shown
        .iter()
        .filter_map(|r| {
            let at = target.get(&master_of(raws, r).cg)?;
            Some((r.id.clone(), at.0, at.1))
        })
        .collect();
    Ok(Plan { moves, expected })
}

/// Whether `layout` is the arrangement `expected` describes, to within rounding. Pure.
fn matches_expected(expected: &[(String, i32, i32)], layout: &DisplayLayout) -> bool {
    layout.displays.len() == expected.len()
        && layout.displays.iter().all(|d| {
            expected.iter().any(|(id, x, y)| {
                id.eq_ignore_ascii_case(&d.id)
                    && (d.x - x).abs() <= ECHO_TOLERANCE
                    && (d.y - y).abs() <= ECHO_TOLERANCE
            })
        })
}

/// Whether every move has reached its origin in `now` (`(cg, x, y)` per display). Pure.
fn moves_landed(moves: &[Move], now: &[(u32, i32, i32)]) -> bool {
    moves.iter().all(|m| {
        now.iter()
            .any(|&(cg, x, y)| cg == m.cg && (x, y) == (m.x, m.y))
    })
}

fn same_geometry(a: &DisplayLayout, b: &DisplayLayout) -> bool {
    let key = |l: &DisplayLayout| {
        let mut v: Vec<_> = l
            .displays
            .iter()
            .map(|d| {
                (
                    d.id.clone(),
                    d.x,
                    d.y,
                    d.width,
                    d.height,
                    d.primary,
                    d.mirror_group,
                )
            })
            .collect();
        v.sort();
        v
    };
    key(a) == key(b) && a.can_apply == b.can_apply
}

/// An apply in progress or just finished, so the watcher can tell its echo from a real change.
#[derive(Clone, Debug)]
struct Expectation {
    expected: Vec<(String, i32, i32)>,
    deadline: Instant,
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Emit,
    Unchanged,
    Echo,
}

/// What the watcher does with a settled reading. Pure.
fn judge(
    layout: &DisplayLayout,
    last: Option<&DisplayLayout>,
    expect: Option<&Expectation>,
    now: Instant,
) -> Verdict {
    if last.is_some_and(|l| same_geometry(l, layout)) {
        return Verdict::Unchanged;
    }
    if expect.is_some_and(|e| now < e.deadline && matches_expected(&e.expected, layout)) {
        return Verdict::Echo;
    }
    Verdict::Emit
}

#[derive(Default)]
struct Memory {
    /// The last layout reported or applied.
    last: Option<DisplayLayout>,
    expect: Option<Expectation>,
    /// An apply is between its commit and its settled re-read.
    applying: bool,
}

fn memory() -> &'static Mutex<Memory> {
    static MEMORY: OnceLock<Mutex<Memory>> = OnceLock::new();
    MEMORY.get_or_init(Default::default)
}

fn on_main_thread() -> bool {
    unsafe { libc::pthread_main_np() == 1 }
}

/// `localizedName` per display id, refreshed on the main thread (AppKit's screen list is only
/// safe to read there) and read from anywhere. The watcher refreshes it on every screen-change
/// notification, which AppKit posts before the debounced read happens.
fn names() -> &'static Mutex<HashMap<u32, String>> {
    static NAMES: OnceLock<Mutex<HashMap<u32, String>>> = OnceLock::new();
    NAMES.get_or_init(Default::default)
}

/// Re-reads every screen's name from AppKit. Does nothing off the main thread or where AppKit
/// is not loaded (`serve`), which leaves the fallback names.
fn refresh_names() {
    if !on_main_thread() {
        return;
    }
    let fresh = objc2::rc::autoreleasepool(|_| unsafe { screen_names() });
    if let Some(fresh) = fresh {
        *names().lock_recover() = fresh;
    }
}

unsafe fn nsstring_to_string(s: *mut AnyObject) -> Option<String> {
    if s.is_null() {
        return None;
    }
    let utf8: *const c_char = msg_send![s, UTF8String];
    (!utf8.is_null()).then(|| CStr::from_ptr(utf8).to_string_lossy().into_owned())
}

/// `NSScreen.screens`, keyed by `deviceDescription[NSScreenNumber]`. Main thread only.
unsafe fn screen_names() -> Option<HashMap<u32, String>> {
    let class = AnyClass::get(c"NSScreen")?;
    let screens: *mut AnyObject = msg_send![class, screens];
    if screens.is_null() {
        return None;
    }
    let key = NSString::from_str("NSScreenNumber");
    let count: usize = msg_send![screens, count];
    let mut out = HashMap::new();
    for i in 0..count {
        let screen: *mut AnyObject = msg_send![screens, objectAtIndex: i];
        // localizedName is 10.15+, the floor; asked anyway rather than trusted
        let named: bool = msg_send![screen, respondsToSelector: sel!(localizedName)];
        if screen.is_null() || !named {
            continue;
        }
        let desc: *mut AnyObject = msg_send![screen, deviceDescription];
        if desc.is_null() {
            continue;
        }
        let number: *mut AnyObject = msg_send![desc, objectForKey: &*key];
        if number.is_null() {
            continue;
        }
        let id: u32 = msg_send![number, unsignedIntValue];
        let name: *mut AnyObject = msg_send![screen, localizedName];
        if let Some(name) = nsstring_to_string(name).filter(|n| !n.is_empty()) {
            out.insert(id, name);
        }
    }
    Some(out)
}

fn online_ids() -> Result<Vec<u32>, String> {
    let mut ids = [0u32; MAX_DISPLAYS];
    let mut n = 0u32;
    let err = unsafe { CGGetOnlineDisplayList(MAX_DISPLAYS as u32, ids.as_mut_ptr(), &mut n) };
    if err != CGError::Success {
        return Err(format!("CGGetOnlineDisplayList failed (CGError {})", err.0));
    }
    Ok(ids[..(n as usize).min(MAX_DISPLAYS)].to_vec())
}

fn display_uuid(cg: u32) -> Option<String> {
    let raw = NonNull::new(unsafe { CGDisplayCreateUUIDFromDisplayID(cg) })?;
    // the Create rule: this reference is ours to release
    let uuid = unsafe { CFRetained::from_raw(raw) };
    CFUUID::new_string(None, Some(&uuid)).map(|s| s.to_string())
}

/// `(cg, id)` for every online display. Two identical panels without serial numbers can share
/// a UUID, so a repeat gets its display id appended to stay unique within one reading.
fn layout_ids(cgs: &[u32]) -> Vec<(u32, String)> {
    let mut seen: HashSet<String> = HashSet::new();
    cgs.iter()
        .map(|&cg| {
            let base = display_uuid(cg).unwrap_or_else(|| format!("display-{cg}"));
            let id = if seen.insert(base.clone()) {
                base
            } else {
                format!("{base}#{cg}")
            };
            (cg, id)
        })
        .collect()
}

/// The arrangement id of the display a session recorded as `device_path`, which on macOS is
/// the `CGDirectDisplayID` in decimal. Only for a display this process created: a session never
/// streams anything else, and a placement must never be restored onto the user's own screen.
pub fn layout_id_for_device_path(device_path: &str) -> Option<String> {
    let cg: u32 = device_path.trim().parse().ok()?;
    if !our_display_ids().contains(&cg) {
        return None;
    }
    let cgs = online_ids().ok()?;
    layout_ids(&cgs)
        .into_iter()
        .find(|(c, _)| *c == cg)
        .map(|(_, id)| id)
}

fn raw_displays() -> Result<Vec<RawDisplay>, String> {
    let cgs = online_ids()?;
    if on_main_thread() {
        refresh_names();
    }
    let names = names().lock_recover().clone();
    let ours = our_display_ids();
    Ok(layout_ids(&cgs)
        .into_iter()
        .map(|(cg, id)| unsafe {
            let b = CGDisplayBounds(cg);
            let mirrors = CGDisplayMirrorsDisplay(cg);
            let in_mirror_set = CGDisplayIsInMirrorSet(cg);
            let master = if mirrors != 0 {
                mirrors
            } else if in_mirror_set {
                CGDisplayPrimaryDisplay(cg)
            } else {
                cg
            };
            let refresh_hz = CGDisplayCopyDisplayMode(cg)
                .map(|m| CGDisplayMode::refresh_rate(Some(&m)))
                .filter(|hz| *hz > 0.0);
            RawDisplay {
                cg,
                id,
                name: names.get(&cg).cloned(),
                rect: (
                    b.origin.x.round() as i32,
                    b.origin.y.round() as i32,
                    b.size.width.round() as i32,
                    b.size.height.round() as i32,
                ),
                main: CGDisplayIsMain(cg),
                builtin: CGDisplayIsBuiltin(cg),
                ours: ours.contains(&cg),
                in_mirror_set,
                master,
                refresh_hz,
            }
        })
        .collect())
}

fn read_layout() -> Result<DisplayLayout, String> {
    Ok(layout_from(&raw_displays()?))
}

/// One display-configuration transaction, cancelled unless committed.
struct Transaction {
    config: CGDisplayConfigRef,
    open: bool,
}

impl Transaction {
    fn begin() -> Result<Self, String> {
        let mut config: CGDisplayConfigRef = std::ptr::null_mut();
        let err = unsafe { CGBeginDisplayConfiguration(&mut config) };
        if err != CGError::Success {
            return Err(format!(
                "macOS would not start a display configuration (CGError {})",
                err.0
            ));
        }
        Ok(Self { config, open: true })
    }

    fn origin(&self, m: Move) -> Result<(), String> {
        let err = unsafe { CGConfigureDisplayOrigin(self.config, m.cg, m.x, m.y) };
        if err != CGError::Success {
            return Err(format!(
                "macOS refused to move display {} to ({}, {}) (CGError {})",
                m.cg, m.x, m.y, err.0
            ));
        }
        Ok(())
    }

    fn commit_permanently(mut self) -> Result<(), String> {
        // completing releases the configuration whether or not it succeeds
        self.open = false;
        let err =
            unsafe { CGCompleteDisplayConfiguration(self.config, CGConfigureOption::Permanently) };
        if err != CGError::Success {
            return Err(format!(
                "macOS could not apply this arrangement (CGError {})",
                err.0
            ));
        }
        Ok(())
    }
}

impl Drop for Transaction {
    fn drop(&mut self) {
        if self.open {
            unsafe {
                let _ = CGCancelDisplayConfiguration(self.config);
            }
        }
    }
}

/// Clears the in-progress flag however apply leaves.
struct Applying;

impl Applying {
    fn start(expected: Vec<(String, i32, i32)>) -> Self {
        let mut m = memory().lock_recover();
        m.applying = true;
        m.expect = Some(Expectation {
            expected,
            deadline: Instant::now() + ECHO_WINDOW,
        });
        Applying
    }
}

impl Drop for Applying {
    fn drop(&mut self) {
        let mut m = memory().lock_recover();
        m.applying = false;
        if let Some(e) = m.expect.as_mut() {
            // the echo can still arrive after the settled re-read
            e.deadline = Instant::now() + ECHO_WINDOW;
        }
    }
}

fn origins_now() -> Vec<(u32, i32, i32)> {
    online_ids()
        .unwrap_or_default()
        .into_iter()
        .map(|cg| {
            let b = unsafe { CGDisplayBounds(cg) };
            (cg, b.origin.x.round() as i32, b.origin.y.round() as i32)
        })
        .collect()
}

/// Waits (bounded) until the moves show in `CGDisplayBounds`, or the origins stop changing.
fn settle(moves: &[Move]) -> bool {
    let t0 = Instant::now();
    let mut prev = origins_now();
    loop {
        if moves_landed(moves, &prev) {
            return true;
        }
        if t0.elapsed() >= SETTLE_LIMIT {
            return false;
        }
        std::thread::sleep(SETTLE_POLL);
        let now = origins_now();
        // WindowServer may snap a display elsewhere than asked; once readings agree, that is it
        if t0.elapsed() >= SETTLE_MIN && now == prev {
            return moves_landed(moves, &now);
        }
        prev = now;
    }
}

fn apply_layout(placements: &[DisplayPlacement]) -> Result<DisplayLayout, String> {
    if on_main_thread() {
        return Err("display arrangement must not run on the main thread".to_string());
    }
    let raws = raw_displays()?;
    let plan = plan_moves(&raws, placements)?;
    if plan.moves.is_empty() {
        let layout = layout_from(&raws);
        memory().lock_recover().last = Some(layout.clone());
        return Ok(layout);
    }
    let before = foreign_screens();
    let applying = Applying::start(plan.expected.clone());
    let moves = plan.moves.clone();
    let committed = bounded(
        "CGCompleteDisplayConfiguration (arrangement)",
        COMMIT_LIMIT,
        move || -> Result<(), String> {
            let tx = Transaction::begin()?;
            for m in &moves {
                tx.origin(*m)?;
            }
            tx.commit_permanently()
        },
    );
    match committed {
        Some(Ok(())) => {}
        Some(Err(e)) => {
            teprintln!("[display-layout] {e}");
            // a cancelled transaction changed nothing, but a refused commit may have touched modes
            check_foreign_screens("rearranged", &before);
            return Err(e);
        }
        None => {
            watch_foreign_screens("rearranged", before);
            return Err(
                "WindowServer did not finish the arrangement in time; reopen the \
                        arrangement to see where the displays are"
                    .to_string(),
            );
        }
    }
    let landed = settle(&plan.moves);
    let put_back = check_foreign_screens("rearranged", &before);
    // a mode change can land after the origins settle
    watch_foreign_screens("rearranged", before);
    let layout = read_layout()?;
    if landed {
        tprintln!(
            "[display-layout] moved {} display(s){}",
            plan.moves.len(),
            if put_back > 0 {
                format!("; put back the mode of {put_back} screen(s)")
            } else {
                String::new()
            }
        );
    } else {
        // macOS snaps overlaps and gaps, and has been seen to report success without moving a
        // virtual display: the re-read below is the truth the UI gets
        teprintln!(
            "[display-layout] asked for {:?}; macOS settled on {:?}",
            plan.moves,
            origins_now()
        );
    }
    memory().lock_recover().last = Some(layout.clone());
    drop(applying);
    Ok(layout)
}

enum Signal {
    Changed,
    Stop,
}

/// A running display-change watcher; dropping it stops it. Drop it on the main thread: the
/// reconfiguration callback runs on the main run loop, and its state is freed after removal.
pub struct DisplayWatcher {
    tx: Sender<Signal>,
    callback_state: *mut Sender<Signal>,
    observers: Vec<(Retained<AnyObject>, Retained<AnyObject>)>,
    thread: Option<std::thread::JoinHandle<()>>,
}

// Only touched again in Drop; the ObjC handles are thread-safe notification-center tokens.
unsafe impl Send for DisplayWatcher {}

impl Drop for DisplayWatcher {
    fn drop(&mut self) {
        unsafe {
            for (center, token) in &self.observers {
                let _: () = msg_send![&**center, removeObserver: &**token];
            }
            if !self.callback_state.is_null() {
                let _ = CGDisplayRemoveReconfigurationCallback(
                    Some(on_reconfigured),
                    self.callback_state.cast::<c_void>(),
                );
                drop(Box::from_raw(self.callback_state));
            }
        }
        let _ = self.tx.send(Signal::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

unsafe extern "C-unwind" fn on_reconfigured(
    _display: CGDirectDisplayID,
    flags: CGDisplayChangeSummaryFlags,
    user_info: *mut c_void,
) {
    let _ = std::panic::catch_unwind(|| {
        // the begin pass fires before anything has moved
        if flags.contains(CGDisplayChangeSummaryFlags::BeginConfigurationFlag) {
            return;
        }
        if let Some(tx) = unsafe { user_info.cast::<Sender<Signal>>().as_ref() } {
            let _ = tx.send(Signal::Changed);
        }
    });
}

type OnChange = Box<dyn Fn(DisplayLayout) + Send + Sync>;

/// Calls `on_change` with the new layout after any display change, at most once per burst of
/// system signals. Changes this module applied itself are not reported: the caller already has
/// that layout from [`DisplayArranger::apply`]. Never applies anything.
///
/// Must be called on the main thread: the reconfiguration callback is delivered on the run loop
/// of the thread that registers it, and the AppKit notifications and screen names live there.
pub fn watch(
    on_change: impl Fn(DisplayLayout) + Send + Sync + 'static,
) -> Result<DisplayWatcher, String> {
    if !on_main_thread() {
        return Err("the display watcher has to start on the main thread".to_string());
    }
    refresh_names();
    let (tx, rx) = std::sync::mpsc::channel::<Signal>();
    let callback: OnChange = Box::new(on_change);
    let thread = std::thread::Builder::new()
        .name("display-layout-watcher".into())
        .spawn(move || debounce(rx, callback))
        .map_err(|e| format!("could not start the display watcher thread: {e}"))?;
    let mut watcher = DisplayWatcher {
        tx: tx.clone(),
        callback_state: std::ptr::null_mut(),
        observers: Vec::new(),
        thread: Some(thread),
    };
    let state = Box::into_raw(Box::new(tx.clone()));
    let err = unsafe {
        CGDisplayRegisterReconfigurationCallback(Some(on_reconfigured), state.cast::<c_void>())
    };
    if err == CGError::Success {
        watcher.callback_state = state;
    } else {
        drop(unsafe { Box::from_raw(state) });
        teprintln!(
            "[display-layout] CGDisplayRegisterReconfigurationCallback failed (CGError {}); \
             relying on AppKit's notifications",
            err.0
        );
    }
    unsafe {
        if let Some(app_center) = default_center() {
            observe(
                &mut watcher,
                app_center,
                "NSApplicationDidChangeScreenParametersNotification",
                &tx,
            );
        }
        if let Some(ws_center) = workspace_center() {
            observe(
                &mut watcher,
                ws_center,
                "NSWorkspaceScreensDidWakeNotification",
                &tx,
            );
        }
    }
    if watcher.callback_state.is_null() && watcher.observers.is_empty() {
        return Err("no display-change signal could be registered".to_string());
    }
    Ok(watcher)
}

unsafe fn default_center() -> Option<Retained<AnyObject>> {
    let class = AnyClass::get(c"NSNotificationCenter")?;
    msg_send![class, defaultCenter]
}

unsafe fn workspace_center() -> Option<Retained<AnyObject>> {
    let class = AnyClass::get(c"NSWorkspace")?;
    let workspace: Option<Retained<AnyObject>> = msg_send![class, sharedWorkspace];
    let workspace = workspace?;
    msg_send![&*workspace, notificationCenter]
}

/// Registers a block on the main queue that refreshes the screen names and signals a change.
unsafe fn observe(
    watcher: &mut DisplayWatcher,
    center: Retained<AnyObject>,
    name: &str,
    tx: &Sender<Signal>,
) {
    let Some(queue_class) = AnyClass::get(c"NSOperationQueue") else {
        return;
    };
    let main_queue: Option<Retained<AnyObject>> = msg_send![queue_class, mainQueue];
    let Some(main_queue) = main_queue else {
        return;
    };
    let tx = tx.clone();
    let block = block2::RcBlock::new(move |_note: NonNull<AnyObject>| {
        let _ = std::panic::catch_unwind(|| {
            refresh_names();
            let _ = tx.send(Signal::Changed);
        });
    });
    let ns_name = NSString::from_str(name);
    let token: Option<Retained<AnyObject>> = msg_send![
        &*center,
        addObserverForName: &*ns_name,
        object: std::ptr::null::<AnyObject>(),
        queue: &*main_queue,
        usingBlock: &*block
    ];
    match token {
        Some(token) => watcher.observers.push((center, token)),
        None => teprintln!("[display-layout] could not observe {name}"),
    }
}

/// Waits for a quiet spell after a burst of signals, then reads and reports.
fn debounce(rx: Receiver<Signal>, on_change: OnChange) {
    // false when the watcher is stopping
    let quiet = |rx: &Receiver<Signal>| loop {
        match rx.recv_timeout(DEBOUNCE) {
            Ok(Signal::Changed) => continue,
            Err(RecvTimeoutError::Timeout) => return true,
            Ok(Signal::Stop) | Err(RecvTimeoutError::Disconnected) => return false,
        }
    };
    loop {
        match rx.recv() {
            Ok(Signal::Changed) => {}
            Ok(Signal::Stop) | Err(_) => return,
        }
        if !quiet(&rx) {
            return;
        }
        // an apply in flight reports its own result; read after it
        while memory().lock_recover().applying {
            if !quiet(&rx) {
                return;
            }
        }
        let layout = match read_layout() {
            Ok(layout) => layout,
            Err(e) => {
                teprintln!("[display-layout] could not read the layout after a change: {e}");
                continue;
            }
        };
        let verdict = {
            let mut m = memory().lock_recover();
            let v = judge(&layout, m.last.as_ref(), m.expect.as_ref(), Instant::now());
            if v != Verdict::Unchanged {
                m.last = Some(layout.clone());
            }
            v
        };
        if verdict == Verdict::Emit {
            on_change(layout);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(cg: u32, id: &str, rect: (i32, i32, i32, i32)) -> RawDisplay {
        RawDisplay {
            cg,
            id: id.to_string(),
            name: None,
            rect,
            main: rect.0 == 0 && rect.1 == 0,
            builtin: false,
            ours: false,
            in_mirror_set: false,
            master: cg,
            refresh_hz: Some(60.0),
        }
    }

    fn place(id: &str, x: i32, y: i32) -> DisplayPlacement {
        DisplayPlacement {
            id: id.to_string(),
            x,
            y,
        }
    }

    /// A built-in panel as main, an external monitor to its right, one of ours to its left.
    fn desk() -> Vec<RawDisplay> {
        let mut builtin = raw(1, "UUID-BUILTIN", (0, 0, 1512, 982));
        builtin.builtin = true;
        builtin.name = Some("Built-in Retina Display".into());
        let external = raw(2, "UUID-EXT", (1512, 0, 2560, 1440));
        let mut ours = raw(3, "UUID-OURS", (-1180, 0, 1180, 820));
        ours.ours = true;
        vec![builtin, external, ours]
    }

    #[test]
    fn displays_are_reported_in_points_with_their_flags_and_fallback_names() {
        let layout = layout_from(&desk());
        assert_eq!(layout.units, "points");
        assert!(layout.can_apply);
        let names: Vec<&str> = layout.displays.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "Built-in Retina Display",
                "Display 1",
                "ScreenExtend Display"
            ]
        );
        let main: Vec<bool> = layout.displays.iter().map(|d| d.primary).collect();
        assert_eq!(main, [true, false, false]);
        assert!(layout.displays[2].ours);
        assert_eq!(
            (layout.displays[1].x, layout.displays[1].width),
            (1512, 2560)
        );
        assert!(layout.displays.iter().all(|d| d.join_id.is_none()));
        assert!(layout.displays.iter().all(|d| d.mirror_group.is_none()));
    }

    #[test]
    fn a_display_with_no_size_is_left_out() {
        let mut raws = desk();
        raws[1].rect = (0, 0, 0, 0);
        let layout = layout_from(&raws);
        assert_eq!(layout.displays.len(), 2);
        assert!(layout.displays.iter().all(|d| d.id != "UUID-EXT"));
    }

    #[test]
    fn mirror_members_share_the_masters_origin_and_group() {
        let mut raws = desk();
        raws[1].in_mirror_set = true;
        let mut member = raw(4, "UUID-MIRROR", (0, 0, 0, 0));
        member.main = false;
        member.in_mirror_set = true;
        member.master = 2;
        raws.push(member);
        let layout = layout_from(&raws);
        let m = layout
            .displays
            .iter()
            .find(|d| d.id == "UUID-MIRROR")
            .unwrap();
        assert_eq!((m.x, m.y, m.width, m.height), (1512, 0, 2560, 1440));
        assert_eq!(m.mirror_group, Some(2));
        let master = layout.displays.iter().find(|d| d.id == "UUID-EXT").unwrap();
        assert_eq!(master.mirror_group, Some(2));
    }

    #[test]
    fn a_layout_moved_as_a_whole_keeps_the_main_display_at_the_origin() {
        // dragging every display 100 right is no change at all once main is back at (0, 0)
        let plan = plan_moves(
            &desk(),
            &[
                place("UUID-BUILTIN", 100, 0),
                place("UUID-EXT", 1612, 0),
                place("uuid-ours", -1080, 0),
            ],
        )
        .unwrap();
        assert!(plan.moves.is_empty(), "{plan:?}");
    }

    #[test]
    fn moving_the_main_display_moves_the_others_instead() {
        let plan = plan_moves(&desk(), &[place("UUID-BUILTIN", 0, 200)]).unwrap();
        assert_eq!(
            plan.moves,
            vec![
                Move {
                    cg: 2,
                    x: 1512,
                    y: -200
                },
                Move {
                    cg: 3,
                    x: -1180,
                    y: -200
                },
            ]
        );
        assert!(plan.expected.contains(&("UUID-BUILTIN".to_string(), 0, 0)));
    }

    #[test]
    fn only_named_displays_move_and_the_rest_keep_their_place() {
        let plan = plan_moves(&desk(), &[place("UUID-OURS", 0, 982)]).unwrap();
        assert_eq!(
            plan.moves,
            vec![Move {
                cg: 3,
                x: 0,
                y: 982
            }]
        );
        assert!(plan.expected.contains(&("UUID-EXT".to_string(), 1512, 0)));
    }

    #[test]
    fn an_unknown_id_asks_for_a_fresh_arrangement() {
        let err = plan_moves(&desk(), &[place("UUID-GONE", 0, 982)]).unwrap_err();
        assert_eq!(err, CHANGED);
    }

    #[test]
    fn no_other_display_may_take_the_main_displays_corner() {
        assert!(plan_moves(&desk(), &[place("UUID-EXT", 0, 0)]).is_err());
        // nor by moving main away from where another display is asked to stay
        assert!(plan_moves(
            &desk(),
            &[place("UUID-BUILTIN", 1512, 0), place("UUID-EXT", 1512, 0)]
        )
        .is_err());
    }

    #[test]
    fn a_mirror_set_moves_by_its_master_only() {
        let mut raws = desk();
        raws[1].in_mirror_set = true;
        let mut member = raw(4, "UUID-MIRROR", (1512, 0, 1920, 1080));
        member.main = false;
        member.in_mirror_set = true;
        member.master = 2;
        raws.push(member);
        let plan = plan_moves(&raws, &[place("UUID-MIRROR", 1512, 300)]).unwrap();
        assert_eq!(
            plan.moves,
            vec![Move {
                cg: 2,
                x: 1512,
                y: 300
            }]
        );
        assert!(plan.expected.contains(&("UUID-EXT".to_string(), 1512, 300)));
        assert!(plan
            .expected
            .contains(&("UUID-MIRROR".to_string(), 1512, 300)));
        // the master's own placement wins over its member's
        let plan = plan_moves(
            &raws,
            &[
                place("UUID-MIRROR", 1512, 300),
                place("UUID-EXT", 1512, -100),
            ],
        )
        .unwrap();
        assert_eq!(
            plan.moves,
            vec![Move {
                cg: 2,
                x: 1512,
                y: -100
            }]
        );
    }

    #[test]
    fn an_applied_layout_is_recognised_within_rounding() {
        let raws = desk();
        let plan = plan_moves(&raws, &[place("UUID-OURS", 0, 982)]).unwrap();
        let mut settled = layout_from(&raws);
        settled.displays[2].x = 1;
        settled.displays[2].y = 983;
        assert!(matches_expected(&plan.expected, &settled));
        settled.displays[2].x = 300;
        assert!(!matches_expected(&plan.expected, &settled));
        settled.displays.pop();
        assert!(!matches_expected(&plan.expected, &settled));
    }

    #[test]
    fn the_watcher_reports_real_changes_only() {
        let now = Instant::now();
        let raws = desk();
        let before = layout_from(&raws);
        let plan = plan_moves(&raws, &[place("UUID-OURS", 0, 982)]).unwrap();
        let mut after_raws = raws.clone();
        after_raws[2].rect = (0, 982, 1180, 820);
        let after = layout_from(&after_raws);
        let expect = Expectation {
            expected: plan.expected.clone(),
            deadline: now + ECHO_WINDOW,
        };
        assert_eq!(judge(&before, Some(&before), None, now), Verdict::Unchanged);
        assert_eq!(judge(&after, Some(&before), None, now), Verdict::Emit);
        assert_eq!(
            judge(&after, Some(&before), Some(&expect), now),
            Verdict::Echo
        );
        // past the window the same layout is someone else's doing
        assert_eq!(
            judge(
                &after,
                Some(&before),
                Some(&expect),
                now + ECHO_WINDOW + Duration::from_millis(1)
            ),
            Verdict::Emit
        );
        // a name filling in is not a change of arrangement
        let mut renamed = before.clone();
        renamed.displays[1].name = "LG UltraFine".into();
        assert_eq!(
            judge(&renamed, Some(&before), None, now),
            Verdict::Unchanged
        );
    }

    #[test]
    fn a_move_has_landed_only_at_its_exact_origin() {
        let moves = [Move {
            cg: 3,
            x: 0,
            y: 982,
        }];
        assert!(moves_landed(&moves, &[(1, 0, 0), (3, 0, 982)]));
        assert!(!moves_landed(&moves, &[(1, 0, 0), (3, 0, 980)]));
        assert!(!moves_landed(&moves, &[(1, 0, 0)]));
        assert!(moves_landed(&[], &[(1, 0, 0)]));
    }

    #[test]
    fn reading_the_live_layout_touches_nothing() {
        // read-only: lists displays, never configures one
        let layout = match read_layout() {
            Ok(layout) => layout,
            Err(e) => return crate::test_support::skip("live display read", e),
        };
        if layout.displays.is_empty() {
            return crate::test_support::skip_because(
                "live display read",
                "no online display (headless runner)",
            );
        }
        assert_eq!(layout.displays.iter().filter(|d| d.primary).count(), 1);
        let main = layout.displays.iter().find(|d| d.primary).unwrap();
        assert_eq!((main.x, main.y), (0, 0));
        let mut ids: Vec<&str> = layout.displays.iter().map(|d| d.id.as_str()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), layout.displays.len(), "ids are unique");
    }
}
