use std::collections::HashMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use objc2_core_audio::{
    kAudioDevicePropertyNominalSampleRate, kAudioHardwarePropertyDefaultOutputDevice,
    kAudioHardwarePropertyDevices, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject, AudioObjectAddPropertyListener,
    AudioObjectID, AudioObjectPropertyAddress, AudioObjectPropertyListenerProc,
    AudioObjectRemovePropertyListener,
};
use serde::{Deserialize, Serialize};

use super::hal;

pub trait DefaultDevicePort {
    fn current_default_uid(&self) -> Option<String>;
    fn set_default_uid(&self, uid: &str) -> bool;
    fn fallback_output_uid(&self) -> Option<String> {
        None
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct RoutingState {
    pub saved_uid: String,
    pub changed: bool,
    pub timestamp: u64,
    /// pid of the process that took the default output, so recovery can tell "the owner crashed"
    /// from "the owner is still running". `0` in a file written by an older build.
    #[serde(default)]
    pub owner_pid: u32,
}

impl RoutingState {
    /// Is the process that made this change still alive? `kill(pid, 0)` is an existence check,
    /// not a fork. `owner_pid` 0 (a file from an older build) reads as "no owner", and recovery
    /// then relies on the lock check alone.
    fn owner_alive(&self) -> bool {
        if self.owner_pid == 0 || self.owner_pid == std::process::id() {
            return false;
        }
        unsafe { libc::kill(self.owner_pid as libc::pid_t, 0) == 0 }
    }
}

impl RoutingState {
    pub fn load(path: &Path) -> RoutingState {
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) {
        if let Some(dir) = path.parent() {
            if let Err(e) = std::fs::create_dir_all(dir) {
                crate::teprintln!("audio(legacy): cannot create {}: {e}", dir.display());
                return;
            }
        }
        let bytes = match serde_json::to_vec_pretty(self) {
            Ok(b) => b,
            Err(e) => {
                crate::teprintln!("audio(legacy): routing state would not serialise: {e}");
                return;
            }
        };
        if let Err(e) = std::fs::write(path, bytes) {
            crate::teprintln!(
                "audio(legacy): cannot write {} ({e}); crash recovery will not be able to restore \
                 the previous default output device",
                path.display()
            );
        }
    }

    pub fn clear(path: &Path) {
        RoutingState::default().save(path);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum DefaultChange {
    Ignore,
    /// macOS moved the default to a device that had just connected (AirPods, an HDMI display):
    /// it is now the device we play through and restore to, and ours is default again.
    Adopted {
        new_uid: String,
    },
    UserSwitchedAway {
        new_uid: String,
    },
}

/// The output to fall back to when the saved one is gone: built-in if there is one, else the
/// first other output. Never ours, which would leave the Mac silent.
pub fn choose_fallback(outputs: &[(String, bool)], our_uid: &str) -> Option<String> {
    let others = || outputs.iter().filter(|(uid, _)| uid != our_uid);
    others()
        .find(|(_, built_in)| *built_in)
        .or_else(|| others().next())
        .map(|(uid, _)| uid.clone())
}

/// Which device local monitoring plays to: the saved device if it is still there, then the
/// current default unless that is ours, then [`choose_fallback`].
pub fn pick_playthrough_uid(
    saved: Option<&str>,
    default_uid: Option<&str>,
    outputs: &[(String, bool)],
    our_uid: &str,
) -> Option<String> {
    let present = |uid: &&str| *uid != our_uid && outputs.iter().any(|(u, _)| u == uid);
    saved
        .filter(present)
        .or(default_uid.filter(present))
        .map(str::to_string)
        .or_else(|| choose_fallback(outputs, our_uid))
}

/// Put the default output back on `saved`, or on a fallback if that device is gone. False if
/// nothing could be switched to.
fn switch_back<P: DefaultDevicePort>(port: &P, saved: Option<&str>, our_uid: &str) -> bool {
    if let Some(uid) = saved.filter(|u| !u.is_empty() && *u != our_uid) {
        if port.set_default_uid(uid) {
            return true;
        }
        crate::teprintln!("audio(legacy): saved output {uid} is gone; trying a fallback");
    }
    match port.fallback_output_uid().filter(|u| u != our_uid) {
        Some(uid) => port.set_default_uid(&uid),
        None => false,
    }
}

/// How recently a device must have appeared for a switch to it to count as macOS auto-routing.
pub const ADOPT_WINDOW: Duration = Duration::from_secs(2);

/// Output devices by uid: `None` if present when the session started, else when it appeared.
pub type DeviceAges = HashMap<String, Option<Instant>>;

/// Fold the current device list in. `now` is `None` for the session's first snapshot. A device
/// that leaves is forgotten, so plugging it back in counts as new.
pub fn note_devices(ages: &mut DeviceAges, present: &[String], now: Option<Instant>) {
    ages.retain(|uid, _| present.contains(uid));
    for uid in present {
        ages.entry(uid.clone()).or_insert(now);
    }
}

pub fn newly_connected(ages: &DeviceAges, uid: &str, now: Instant) -> bool {
    matches!(ages.get(uid), Some(Some(t)) if now.saturating_duration_since(*t) <= ADOPT_WINDOW)
}

pub struct Router<P: DefaultDevicePort> {
    port: P,
    our_uid: String,
    state_path: PathBuf,
    saved_uid: Option<String>,
    active: bool,
}

impl<P: DefaultDevicePort> Router<P> {
    pub fn new(port: P, our_uid: String, state_path: PathBuf) -> Self {
        Self {
            port,
            our_uid,
            state_path,
            saved_uid: None,
            active: false,
        }
    }

    pub fn activate(&mut self, now_secs: u64) -> Result<(), String> {
        let current = self.port.current_default_uid();
        let saved: Option<String> = match current {
            Some(uid) if uid != self.our_uid => Some(uid),
            // already ours (a crash nobody recovered): what that run saved beats a guess
            _ => self
                .saved_uid
                .clone()
                .or_else(|| {
                    let st = RoutingState::load(&self.state_path);
                    (st.changed && !st.saved_uid.is_empty() && st.saved_uid != self.our_uid)
                        .then_some(st.saved_uid)
                })
                .or_else(|| self.port.fallback_output_uid()),
        };
        self.saved_uid = saved;
        if !self.port.set_default_uid(&self.our_uid) {
            return Err("failed to set ScreenExtend Audio as default output".into());
        }
        self.active = true;
        self.save_state(now_secs);
        Ok(())
    }

    fn save_state(&self, now_secs: u64) {
        RoutingState {
            saved_uid: self.saved_uid.clone().unwrap_or_default(),
            changed: true,
            timestamp: now_secs,
            owner_pid: std::process::id(),
        }
        .save(&self.state_path);
    }

    /// Hand the default output back. The state file is cleared only once that worked, so a
    /// failed restore is still picked up by the watchdog or the next launch.
    pub fn restore(&mut self) -> bool {
        if !self.active {
            return true;
        }
        self.active = false;
        let still_ours = match self.port.current_default_uid() {
            Some(uid) => uid == self.our_uid,
            None => true,
        };
        // someone else already moved it: leave their choice alone
        if !still_ours || switch_back(&self.port, self.saved_uid.as_deref(), &self.our_uid) {
            RoutingState::clear(&self.state_path);
            return true;
        }
        crate::teprintln!(
            "audio(legacy): could not move the default output off ScreenExtend Audio; the \
             recovery agent will retry"
        );
        false
    }

    /// `is_new` says whether a device just connected (see [`newly_connected`]); a switch to one
    /// is macOS auto-routing, not the user, and is adopted instead of ending capture.
    pub fn on_default_changed(
        &mut self,
        is_new: impl FnOnce(&str) -> bool,
        now_secs: u64,
    ) -> DefaultChange {
        if !self.active {
            return DefaultChange::Ignore;
        }
        match self.port.current_default_uid() {
            Some(uid) if uid == self.our_uid => DefaultChange::Ignore,
            Some(new_uid) => {
                if is_new(&new_uid) && self.port.set_default_uid(&self.our_uid) {
                    self.saved_uid = Some(new_uid.clone());
                    self.save_state(now_secs);
                    return DefaultChange::Adopted { new_uid };
                }
                self.active = false;
                self.saved_uid = Some(new_uid.clone());
                RoutingState::clear(&self.state_path);
                DefaultChange::UserSwitchedAway { new_uid }
            }
            None => DefaultChange::Ignore,
        }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn saved_uid(&self) -> Option<&str> {
        self.saved_uid.as_deref()
    }

    #[cfg(test)]
    pub fn set_default_for_test(&self, uid: &str) {
        self.port.set_default_uid(uid);
    }
}

impl<P: DefaultDevicePort> Drop for Router<P> {
    // an error path between `activate` and the control thread must not leave the Mac on us
    fn drop(&mut self) {
        self.restore();
    }
}

pub fn recover<P: DefaultDevicePort>(port: &P, our_uid: &str, state_path: &Path) -> bool {
    let state = RoutingState::load(state_path);
    if !state.changed {
        return false;
    }
    // Recovery is for a host that died holding the default output. One still running owns it,
    // and the agent runs at load (`RunAtLoad`), so without this it would pull the device from
    // under a live `probe --audio`, which takes no single-instance lock.
    if state.owner_alive() {
        return false;
    }
    let is_us = port.current_default_uid().as_deref() == Some(our_uid);
    if !is_us {
        RoutingState::clear(state_path);
        return false;
    }
    if switch_back(port, Some(&state.saved_uid), our_uid) {
        RoutingState::clear(state_path);
        return true;
    }
    // keep the state so the next pass (watchdog, launch, quit) tries again
    crate::teprintln!("audio(legacy): recovery found no output device to switch back to");
    false
}

pub struct HalDefaultDevicePort;

impl DefaultDevicePort for HalDefaultDevicePort {
    fn current_default_uid(&self) -> Option<String> {
        let dev = hal::default_output_device();
        if dev == 0 {
            None
        } else {
            hal::device_uid(dev)
        }
    }

    fn set_default_uid(&self, uid: &str) -> bool {
        match hal::device_by_uid(uid) {
            Some(dev) => hal::set_default_output_device(dev) == 0,
            None => false,
        }
    }

    fn fallback_output_uid(&self) -> Option<String> {
        let ours = super::branding::DEVICE_UID;
        choose_fallback(&hal::output_devices(ours), ours)
    }
}

/// `~/Library/Application Support/app.screenextend.desktop/legacy_audio_routing.json`
pub fn default_state_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    home.join("Library")
        .join("Application Support")
        .join("app.screenextend.desktop")
        .join("legacy_audio_routing.json")
}

pub fn recover_on_launch() {
    let path = default_state_path();
    if recover(&HalDefaultDevicePort, super::branding::DEVICE_UID, &path) {
        crate::tprintln!(
            "audio(legacy): crash recovery restored the previous default output device"
        );
    }
}

/// Is a ScreenExtend host holding the single-instance lock?
///
/// The lock, not a `pgrep` fork: one `open` plus one `flock`. The directory is what Tauri's
/// `app_local_data_dir` resolves to on macOS (the parent of the routing state file); the
/// watchdog runs before any Tauri app exists, so it cannot ask Tauri.
fn another_instance_running() -> bool {
    let Some(dir) = default_state_path().parent().map(PathBuf::from) else {
        return false;
    };
    let lock_path = dir.join(crate::single_instance::LOCK_FILE);
    match crate::single_instance::acquire_lock(&lock_path) {
        crate::single_instance::LockOutcome::Acquired(file) => {
            drop(file); // we only wanted to know; the running host must be able to take it back
            false
        }
        crate::single_instance::LockOutcome::HeldByOther => true,
        // A lock file we cannot even open is not evidence of a running host. Reporting one
        // would make the watchdog decline to restore the user's audio output forever.
        crate::single_instance::LockOutcome::Unavailable(_) => false,
    }
}

/// The `audio-recover` subcommand: restore the default output device a crashed host left hijacked.
///
/// Also the agent's own exit condition: once the host is gone and the device is back, it
/// removes itself rather than polling forever.
pub fn watchdog_recover() {
    if another_instance_running() {
        return; // the host is alive and owns the routing; nothing to recover
    }
    recover_on_launch();
    release_watchdog_if_restored();
}

/// Remove the recovery agent unless a restore is still pending.
pub fn release_watchdog_if_restored() {
    if !RoutingState::load(&default_state_path()).changed {
        uninstall_watchdog_agent();
    }
}

const WATCHDOG_LABEL: &str = "app.screenextend.desktop.audiowatchdog";

fn watchdog_plist_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    home.join("Library")
        .join("LaunchAgents")
        .join(format!("{WATCHDOG_LABEL}.plist"))
}

fn watchdog_plist(exe: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>{WATCHDOG_LABEL}</string>
  <key>ProgramArguments</key><array>
    <string>{}</string>
    <string>audio-recover</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>StartInterval</key><integer>60</integer>
  <key>ProcessType</key><string>Background</string>
  <key>LimitLoadToSessionType</key><string>Aqua</string>
</dict></plist>
"#,
        exe.display()
    )
}

/// Install the post-crash recovery agent, if it is not already installed with these contents.
///
/// The agent lives only while the virtual device is the system default output:
/// [`uninstall_watchdog_agent`] removes it on a clean stop and on driver uninstall, and
/// [`watchdog_recover`] removes it the first time it finds no host running.
pub fn install_watchdog_agent() {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            crate::teprintln!("audio(legacy): cannot resolve own path for the recovery agent: {e}");
            return;
        }
    };
    let plist = watchdog_plist(&exe);
    let path = watchdog_plist_path();

    // re-bootstrapping an already-loaded job is an error: skip launchd when nothing changed
    let unchanged = std::fs::read_to_string(&path).is_ok_and(|on_disk| on_disk == plist);
    if unchanged && watchdog_agent_loaded() {
        return;
    }

    if let Some(dir) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(dir) {
            crate::teprintln!("audio(legacy): cannot create {}: {e}", dir.display());
            return;
        }
    }
    if let Err(e) = std::fs::write(&path, plist) {
        crate::teprintln!("audio(legacy): cannot write {}: {e}", path.display());
        return;
    }
    let domain = gui_domain();
    // bootout first so a changed path replaces the loaded job rather than colliding with it
    let _ = launchctl(&["bootout", &format!("{domain}/{WATCHDOG_LABEL}")]);
    match launchctl(&["bootstrap", &domain, &path.to_string_lossy()]) {
        Some(true) => crate::tprintln!("audio(legacy): crash-recovery agent loaded"),
        _ => crate::teprintln!(
            "audio(legacy): launchctl bootstrap of the crash-recovery agent failed; a crash will \
             leave the default output on the virtual device until the app is next opened"
        ),
    }
}

/// Unload the recovery agent and delete its plist.
///
/// Idempotent, and safe to call when it was never installed.
pub fn uninstall_watchdog_agent() {
    let domain = gui_domain();
    let _ = launchctl(&["bootout", &format!("{domain}/{WATCHDOG_LABEL}")]);
    let path = watchdog_plist_path();
    match std::fs::remove_file(&path) {
        Ok(()) => crate::tprintln!("audio(legacy): crash-recovery agent removed"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => crate::teprintln!("audio(legacy): cannot remove {}: {e}", path.display()),
    }
}

fn gui_domain() -> String {
    format!("gui/{}", unsafe { libc::getuid() })
}

fn watchdog_agent_loaded() -> bool {
    std::process::Command::new("launchctl")
        .args(["print", &format!("{}/{WATCHDOG_LABEL}", gui_domain())])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// `Some(true)` when launchctl reported success, `Some(false)` when it ran and failed,
/// `None` when it could not be run at all.
fn launchctl(args: &[&str]) -> Option<bool> {
    std::process::Command::new("launchctl")
        .args(args)
        .output()
        .ok()
        .map(|o| o.status.success())
}

#[derive(Debug, Clone, Copy)]
pub enum RoutingEvent {
    DefaultOutput,
    DeviceList,
    PlaythroughFormat,
}

struct ListenerCtx {
    tx: crossbeam_channel::Sender<RoutingEvent>,
    event: RoutingEvent,
}

extern "C-unwind" fn routing_listener(
    _obj: AudioObjectID,
    _n: u32,
    _addrs: NonNull<AudioObjectPropertyAddress>,
    client_data: *mut c_void,
) -> i32 {
    if client_data.is_null() {
        return 0;
    }
    let ctx = unsafe { &*(client_data as *const ListenerCtx) };
    let _ = ctx.tx.try_send(ctx.event);
    0
}

fn system_addr(selector: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    }
}

pub struct RoutingListeners {
    entries: Vec<(AudioObjectPropertyAddress, *mut ListenerCtx)>,
}

unsafe impl Send for RoutingListeners {}

impl RoutingListeners {
    pub fn register(tx: crossbeam_channel::Sender<RoutingEvent>) -> RoutingListeners {
        let mut entries = Vec::new();
        for (selector, event) in [
            (
                kAudioHardwarePropertyDefaultOutputDevice,
                RoutingEvent::DefaultOutput,
            ),
            (kAudioHardwarePropertyDevices, RoutingEvent::DeviceList),
        ] {
            let addr = system_addr(selector);
            let ctx = Box::into_raw(Box::new(ListenerCtx {
                tx: tx.clone(),
                event,
            }));
            let listener: AudioObjectPropertyListenerProc = Some(routing_listener);
            let st = unsafe {
                AudioObjectAddPropertyListener(
                    kAudioObjectSystemObject as AudioObjectID,
                    NonNull::from(&addr),
                    listener,
                    ctx as *mut c_void,
                )
            };
            if st == 0 {
                entries.push((addr, ctx));
            } else {
                drop(unsafe { Box::from_raw(ctx) });
                crate::teprintln!("audio(legacy): routing listener register failed ({st})");
            }
        }
        RoutingListeners { entries }
    }
}

impl Drop for RoutingListeners {
    fn drop(&mut self) {
        let listener: AudioObjectPropertyListenerProc = Some(routing_listener);
        for (addr, ctx) in self.entries.drain(..) {
            unsafe {
                let _ = AudioObjectRemovePropertyListener(
                    kAudioObjectSystemObject as AudioObjectID,
                    NonNull::from(&addr),
                    listener,
                    ctx as *mut c_void,
                );
                drop(Box::from_raw(ctx));
            }
        }
    }
}

pub struct FormatListener {
    device: AudioObjectID,
    addr: AudioObjectPropertyAddress,
    ctx: *mut ListenerCtx,
}

unsafe impl Send for FormatListener {}

impl FormatListener {
    pub fn register(
        device: AudioObjectID,
        tx: crossbeam_channel::Sender<RoutingEvent>,
    ) -> Option<FormatListener> {
        if device == 0 {
            return None;
        }
        let addr = AudioObjectPropertyAddress {
            mSelector: kAudioDevicePropertyNominalSampleRate,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };
        let ctx = Box::into_raw(Box::new(ListenerCtx {
            tx,
            event: RoutingEvent::PlaythroughFormat,
        }));
        let listener: AudioObjectPropertyListenerProc = Some(routing_listener);
        let st = unsafe {
            AudioObjectAddPropertyListener(
                device,
                NonNull::from(&addr),
                listener,
                ctx as *mut c_void,
            )
        };
        if st == 0 {
            Some(FormatListener { device, addr, ctx })
        } else {
            drop(unsafe { Box::from_raw(ctx) });
            None
        }
    }
}

impl Drop for FormatListener {
    fn drop(&mut self) {
        let listener: AudioObjectPropertyListenerProc = Some(routing_listener);
        unsafe {
            let _ = AudioObjectRemovePropertyListener(
                self.device,
                NonNull::from(&self.addr),
                listener,
                self.ctx as *mut c_void,
            );
            drop(Box::from_raw(self.ctx));
        }
    }
}

pub fn preferred_playthrough_device(
    our_uid: &str,
    saved_uid: Option<&str>,
) -> Option<AudioObjectID> {
    let outputs = hal::output_devices(our_uid);
    let default_dev = hal::default_output_device();
    let default_uid = if default_dev == 0 {
        None
    } else {
        hal::device_uid(default_dev)
    };
    let uid = pick_playthrough_uid(saved_uid, default_uid.as_deref(), &outputs, our_uid)?;
    hal::device_by_uid(&uid)
}

/// Uids of every output device but ours.
pub fn output_uids(our_uid: &str) -> Vec<String> {
    hal::output_devices(our_uid)
        .into_iter()
        .map(|(uid, _)| uid)
        .collect()
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
