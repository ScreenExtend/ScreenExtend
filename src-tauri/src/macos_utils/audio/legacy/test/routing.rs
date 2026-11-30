use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::macos_utils::audio::legacy::routing::{
    choose_fallback, newly_connected, note_devices, pick_playthrough_uid, recover, DefaultChange,
    DefaultDevicePort, DeviceAges, Router, RoutingState, ADOPT_WINDOW,
};

const OURS: &str = "app.screenextend.desktop.audio.device";

struct FakePort {
    current: RefCell<Option<String>>,
    fallback: Option<String>,
    /// devices that are gone: switching to them fails
    gone: Vec<String>,
}

impl FakePort {
    fn new(initial: &str) -> Self {
        Self {
            current: RefCell::new(Some(initial.to_string())),
            fallback: None,
            gone: Vec::new(),
        }
    }
    fn with_fallback(initial: &str, fallback: &str) -> Self {
        Self {
            fallback: Some(fallback.to_string()),
            ..Self::new(initial)
        }
    }
    fn gone(mut self, uid: &str) -> Self {
        self.gone.push(uid.to_string());
        self
    }
    fn get(&self) -> Option<String> {
        self.current.borrow().clone()
    }
}

impl DefaultDevicePort for FakePort {
    fn current_default_uid(&self) -> Option<String> {
        self.current.borrow().clone()
    }
    fn set_default_uid(&self, uid: &str) -> bool {
        if self.gone.iter().any(|g| g == uid) {
            return false;
        }
        *self.current.borrow_mut() = Some(uid.to_string());
        true
    }
    fn fallback_output_uid(&self) -> Option<String> {
        self.fallback.clone()
    }
}

impl DefaultDevicePort for &FakePort {
    fn current_default_uid(&self) -> Option<String> {
        (*self).current_default_uid()
    }
    fn set_default_uid(&self, uid: &str) -> bool {
        (*self).set_default_uid(uid)
    }
    fn fallback_output_uid(&self) -> Option<String> {
        (*self).fallback_output_uid()
    }
}

fn temp_state_path() -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("se_routing_test_{}_{}.json", std::process::id(), n))
}

fn armed_state(path: &Path, saved: &str) {
    RoutingState {
        saved_uid: saved.to_string(),
        changed: true,
        timestamp: 42,
        owner_pid: 0,
    }
    .save(path);
}

#[test]
fn activate_saves_previous_and_takes_over() {
    let path = temp_state_path();
    let port = FakePort::new("built-in-speakers");
    let mut router = Router::new(&port, OURS.to_string(), path.clone());
    router.activate(1000).unwrap();

    let state = RoutingState::load(&path);
    assert_eq!(state.saved_uid, "built-in-speakers");
    assert!(state.changed);
    assert_eq!(state.timestamp, 1000);
    assert_eq!(router.saved_uid(), Some("built-in-speakers"));
    drop(router);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn restore_puts_the_saved_device_back_and_clears_flag() {
    let path = temp_state_path();
    let port = FakePort::new("headphones");
    let mut router = Router::new(&port, OURS.to_string(), path.clone());
    router.activate(5).unwrap();
    assert!(router.restore());

    assert_eq!(port.get().as_deref(), Some("headphones"));
    assert!(!RoutingState::load(&path).changed);
    assert!(!router.is_active());
    drop(router);
    let _ = std::fs::remove_file(&path);
}

/// The AirPods or USB DAC that was default can be gone by the time the session ends; staying
/// on the virtual device would leave the Mac silent.
#[test]
fn restore_falls_back_when_the_saved_device_is_gone() {
    let path = temp_state_path();
    let port = FakePort::with_fallback("airpods", "built-in-speakers").gone("airpods");
    let mut router = Router::new(&port, OURS.to_string(), path.clone());
    router.activate(5).unwrap();
    assert!(router.restore());
    assert_eq!(port.get().as_deref(), Some("built-in-speakers"));
    assert!(!RoutingState::load(&path).changed);
    drop(router);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_failed_restore_keeps_the_state_for_the_watchdog() {
    let path = temp_state_path();
    let port = FakePort::new("airpods").gone("airpods");
    let mut router = Router::new(&port, OURS.to_string(), path.clone());
    router.activate(5).unwrap();
    assert!(!router.restore());
    assert_eq!(port.get().as_deref(), Some(OURS));
    assert!(
        RoutingState::load(&path).changed,
        "a restore that switched nothing must stay recoverable"
    );
    drop(router);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn restore_leaves_a_default_someone_else_already_chose() {
    let path = temp_state_path();
    let port = FakePort::new("built-in");
    let mut router = Router::new(&port, OURS.to_string(), path.clone());
    router.activate(5).unwrap();
    port.set_default_uid("hdmi-display");
    assert!(router.restore());
    assert_eq!(port.get().as_deref(), Some("hdmi-display"));
    drop(router);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn dropping_an_active_router_restores() {
    let path = temp_state_path();
    let port = FakePort::new("built-in");
    {
        let mut router = Router::new(&port, OURS.to_string(), path.clone());
        router.activate(5).unwrap();
        assert_eq!(port.get().as_deref(), Some(OURS));
    }
    assert_eq!(port.get().as_deref(), Some("built-in"));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn activate_never_saves_ourselves_as_the_device_to_restore() {
    let path = temp_state_path();
    let port = FakePort::with_fallback(OURS, "built-in-speakers");
    let mut router = Router::new(&port, OURS.to_string(), path.clone());
    router.activate(1).unwrap();
    assert_ne!(router.saved_uid(), Some(OURS)); // restoring to ourselves would be a silent-device trap
    assert_eq!(router.saved_uid(), Some("built-in-speakers"));
    drop(router);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn activate_on_a_leftover_takeover_reuses_what_that_run_saved() {
    let path = temp_state_path();
    armed_state(&path, "usb-dac");
    let port = FakePort::with_fallback(OURS, "built-in-speakers");
    let mut router = Router::new(&port, OURS.to_string(), path.clone());
    router.activate(1).unwrap();
    assert_eq!(router.saved_uid(), Some("usb-dac"));
    drop(router);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn user_switching_output_is_respected_not_fought() {
    let path = temp_state_path();
    let port = FakePort::new("built-in");
    let mut router = Router::new(&port, OURS.to_string(), path.clone());
    router.activate(1).unwrap();

    router.set_default_for_test("external-dac");
    let decision = router.on_default_changed(|_| false, 2);
    assert_eq!(
        decision,
        DefaultChange::UserSwitchedAway {
            new_uid: "external-dac".to_string()
        }
    );
    assert!(!router.is_active());
    assert!(!RoutingState::load(&path).changed);
    drop(router);
    let _ = std::fs::remove_file(&path);
}

/// macOS moves the default to AirPods or an HDMI display the moment it connects. That is not
/// the user leaving; the new device becomes the one we play through and restore to.
#[test]
fn a_switch_to_a_just_connected_device_is_adopted() {
    let path = temp_state_path();
    let port = FakePort::new("built-in");
    let mut router = Router::new(&port, OURS.to_string(), path.clone());
    router.activate(1).unwrap();

    router.set_default_for_test("airpods");
    let decision = router.on_default_changed(|uid| uid == "airpods", 2);
    assert_eq!(
        decision,
        DefaultChange::Adopted {
            new_uid: "airpods".to_string()
        }
    );
    assert!(router.is_active());
    assert_eq!(port.get().as_deref(), Some(OURS), "ours is default again");
    assert_eq!(router.saved_uid(), Some("airpods"));
    let state = RoutingState::load(&path);
    assert!(state.changed);
    assert_eq!(state.saved_uid, "airpods");
    drop(router);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn default_change_back_to_us_is_ignored() {
    let path = temp_state_path();
    let port = FakePort::new("built-in");
    let mut router = Router::new(&port, OURS.to_string(), path.clone());
    router.activate(1).unwrap();
    assert_eq!(
        router.on_default_changed(|_| true, 2),
        DefaultChange::Ignore
    );
    assert!(router.is_active());
    drop(router);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn fallback_prefers_built_in_and_never_picks_ours() {
    let outputs = vec![
        (OURS.to_string(), false),
        ("hdmi".to_string(), false),
        ("built-in".to_string(), true),
    ];
    assert_eq!(choose_fallback(&outputs, OURS).as_deref(), Some("built-in"));
    let no_builtin = vec![(OURS.to_string(), false), ("usb".to_string(), false)];
    assert_eq!(choose_fallback(&no_builtin, OURS).as_deref(), Some("usb"));
    assert_eq!(choose_fallback(&[(OURS.to_string(), true)], OURS), None);
    assert_eq!(choose_fallback(&[], OURS), None);
}

#[test]
fn playthrough_goes_to_saved_then_default_then_built_in() {
    let outputs = vec![
        ("hdmi".to_string(), false),
        ("built-in".to_string(), true),
        ("airpods".to_string(), false),
    ];
    assert_eq!(
        pick_playthrough_uid(Some("airpods"), Some("hdmi"), &outputs, OURS).as_deref(),
        Some("airpods")
    );
    // saved device gone: the default, when it is not us
    assert_eq!(
        pick_playthrough_uid(Some("usb-dac"), Some("hdmi"), &outputs, OURS).as_deref(),
        Some("hdmi")
    );
    // saved device gone and the default is us (it always is mid-session): not silence
    assert_eq!(
        pick_playthrough_uid(Some("usb-dac"), Some(OURS), &outputs, OURS).as_deref(),
        Some("built-in")
    );
    assert_eq!(pick_playthrough_uid(None, Some(OURS), &[], OURS), None);
}

#[test]
fn only_a_device_that_appeared_within_the_window_counts_as_new() {
    let t0 = Instant::now();
    let mut ages = DeviceAges::new();
    note_devices(&mut ages, &["built-in".to_string()], None);
    assert!(
        !newly_connected(&ages, "built-in", t0),
        "present from the start"
    );

    let t1 = t0 + Duration::from_millis(100);
    note_devices(
        &mut ages,
        &["built-in".to_string(), "airpods".to_string()],
        Some(t1),
    );
    assert!(newly_connected(
        &ages,
        "airpods",
        t1 + Duration::from_millis(500)
    ));
    assert!(!newly_connected(
        &ages,
        "airpods",
        t1 + ADOPT_WINDOW + Duration::from_millis(1)
    ));
    assert!(!newly_connected(&ages, "never-seen", t1));

    // a later refresh must not reset when it first appeared
    note_devices(
        &mut ages,
        &["built-in".to_string(), "airpods".to_string()],
        Some(t1 + Duration::from_secs(10)),
    );
    assert!(!newly_connected(
        &ages,
        "airpods",
        t1 + Duration::from_secs(10)
    ));

    // unplugged and plugged back in is new again
    let t2 = t1 + Duration::from_secs(20);
    note_devices(&mut ages, &["built-in".to_string()], Some(t2));
    note_devices(
        &mut ages,
        &["built-in".to_string(), "airpods".to_string()],
        Some(t2),
    );
    assert!(newly_connected(&ages, "airpods", t2));
}

#[test]
fn crash_recovery_restores_when_we_died_holding_the_default() {
    let path = temp_state_path();
    armed_state(&path, "built-in-speakers"); // no owner: an older build, or a host that is gone
    let port = FakePort::new(OURS);

    let recovered = recover(&port, OURS, &path);
    assert!(recovered);
    assert_eq!(port.get().as_deref(), Some("built-in-speakers"));
    assert!(!RoutingState::load(&path).changed);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn crash_recovery_falls_back_when_the_saved_device_is_gone() {
    let path = temp_state_path();
    armed_state(&path, "airpods");
    let port = FakePort::with_fallback(OURS, "built-in-speakers").gone("airpods");
    assert!(recover(&port, OURS, &path));
    assert_eq!(port.get().as_deref(), Some("built-in-speakers"));
    assert!(!RoutingState::load(&path).changed);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn crash_recovery_that_switches_nothing_stays_armed() {
    let path = temp_state_path();
    armed_state(&path, "airpods");
    let port = FakePort::new(OURS).gone("airpods");
    assert!(!recover(&port, OURS, &path));
    assert_eq!(port.get().as_deref(), Some(OURS));
    assert!(
        RoutingState::load(&path).changed,
        "the next pass must retry"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn crash_recovery_no_op_when_flag_unset() {
    let path = temp_state_path();
    RoutingState::default().save(&path); // changed = false
    let port = FakePort::new("something-else");
    assert!(!recover(&port, OURS, &path));
    assert_eq!(port.get().as_deref(), Some("something-else"));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn crash_recovery_no_op_when_default_is_not_us() {
    let path = temp_state_path();
    armed_state(&path, "built-in");
    let port = FakePort::new("external-dac");
    let recovered = recover(&port, OURS, &path);
    assert!(!recovered);
    // must not stomp the user's current choice
    assert_eq!(port.get().as_deref(), Some("external-dac"));
    let _ = std::fs::remove_file(&path);
}

/// Quitting restores through `recover`, which must treat our own pid as gone.
#[test]
fn crash_recovery_treats_our_own_pid_as_dead() {
    let path = temp_state_path();
    RoutingState {
        saved_uid: "built-in".to_string(),
        changed: true,
        timestamp: 1,
        owner_pid: std::process::id(),
    }
    .save(&path);
    let port = FakePort::new(OURS);
    assert!(recover(&port, OURS, &path));
    assert_eq!(port.get().as_deref(), Some("built-in"));
    let _ = std::fs::remove_file(&path);
}

/// The recovery agent runs at load (`RunAtLoad`), while the host that just took the default
/// output is alive. Restoring then would pull the device out from under a live stream.
#[test]
fn crash_recovery_leaves_a_live_owner_alone() {
    let path = temp_state_path();
    // A live process of our own: `kill(pid, 0)` succeeds only for a process we may signal, so
    // a pid now belonging to another user reads as gone. launchd would be the wrong stand-in.
    let mut owner = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .expect("spawn a live owner");
    RoutingState {
        saved_uid: "built-in-speakers".to_string(),
        changed: true,
        timestamp: 42,
        owner_pid: owner.id(),
    }
    .save(&path);
    let port = FakePort::new(OURS);

    assert!(
        !recover(&port, OURS, &path),
        "a running owner must keep the default output it took"
    );
    assert_eq!(
        port.get().as_deref(),
        Some(OURS),
        "the device must not be handed back while the owner is alive"
    );
    // and the state must survive, so a later crash is still recoverable
    assert!(RoutingState::load(&path).changed);

    let _ = owner.kill();
    let _ = owner.wait();
}
