pub mod airplay;
pub mod audio;
pub mod compatibility;
pub mod device_reporter;
pub mod display_layout;
pub mod dock_icon;
pub mod elevate;
pub mod hosted_dhcp;
pub mod hosted_network;
pub mod networking;
pub mod objc_exception;
pub mod permissions;
pub mod streamer;
pub mod virtual_display;

use crate::streamer::cloud::{
    CloudClient, CloudConfig, CloudState, CloudStatusSink, SharedCloudStatusSink,
};
use crate::streamer::lock::LockExt;
use crate::streamer::session::{
    self, DeviceOverride, ReconfigAction, SessionAuth, SharedApprovedDevices, SharedBannedDevices,
    SharedDeviceOverrides, SharedDeviceReporter, SharedOtpLimiter, SharedServerPorts,
    SharedSessions, SharedTurnConfig, SharedVirtualDisplay, UserTurnConfig,
};
use crate::streamer::{Config, Streamer};
use crate::DisplayCapacity;
use device_reporter::TauriDeviceReporter;
use networking::NetworkInfo;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::path::BaseDirectory;
use tauri::Manager;
use tauri::State;
use virtual_display::new_shared_controller;

pub struct StreamerHandle {
    handle: axum_server::Handle,
}

pub struct AppState {
    pub virtual_display: SharedVirtualDisplay,
    pub stop_hosted_network: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    pub hosted_network_running: Mutex<bool>,
    pub network_adapters: Mutex<Vec<NetworkInfo>>,
    pub local_ips: session::SharedLocalIps,
    pub streamers: Mutex<HashMap<String, StreamerHandle>>,
    pub session_auth: SessionAuth,
    pub device_reporter: SharedDeviceReporter,
    pub device_overrides: SharedDeviceOverrides,
    /// The audio output each device has been asked to play on, keyed by device token. Per device
    /// rather than per join, and it outlives every join so `serve` can replay a saved choice.
    pub audio_sinks: session::SharedAudioSinks,
    pub sessions: SharedSessions,
    pub disconnect_grace: session::SharedDisconnectGrace,
    pub user_turn: SharedTurnConfig,
    pub stun_urls: session::SharedStunConfig,
    pub banned_devices: SharedBannedDevices,
    pub approved_devices: SharedApprovedDevices,
    pub otp_limiter: SharedOtpLimiter,
    pub server_ports: SharedServerPorts,
    pub disable_gpu_encode: Arc<std::sync::atomic::AtomicBool>,
    /// Which encoder the pipelines should ask for, from `serve --encoder`. A process-lifetime
    /// CLI choice, not a user setting: not persisted, no Tauri command.
    pub encoder_vendor: Arc<Mutex<crate::streamer::config::EncoderVendor>>,
    pub cloud: Mutex<Option<CloudClient>>,
    pub cloud_status: Arc<Mutex<(String, String)>>,
    pub audio_hub: crate::streamer::audio::SharedAudioHub,
}

pub type SharedCloudStatus = Arc<Mutex<(String, String)>>;

#[derive(Debug)]
pub struct TauriCloudStatusSink {
    app: tauri::AppHandle,
    status: SharedCloudStatus,
}

impl TauriCloudStatusSink {
    pub fn new_shared(app: tauri::AppHandle, status: SharedCloudStatus) -> SharedCloudStatusSink {
        Arc::new(Self { app, status })
    }
}

impl CloudStatusSink for TauriCloudStatusSink {
    fn report(&self, state: CloudState, detail: String) {
        use tauri_specta::Event;
        *self.status.lock().unwrap() = (state.as_str().to_string(), detail.clone());
        let payload = crate::CloudStatusChange {
            state: state.as_str().to_string(),
            detail,
        };
        if let Err(e) = payload.emit(&self.app) {
            teprintln!("[cloud] failed to emit status event: {e:?}");
        }
    }

    fn session_rotated(&self, session_id: String) {
        use tauri_specta::Event;
        // only the id moved (the relay found it taken and picked another): an empty `otp` tells
        // the UI to keep the code it is already showing
        let payload = crate::SessionIdChange {
            session_id,
            otp: String::new(),
        };
        if let Err(e) = payload.emit(&self.app) {
            teprintln!("[cloud] failed to emit session id change event: {e:?}");
        }
    }
}

pub fn focus_main_window(window: &tauri::WebviewWindow) {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};

    unsafe {
        let ns_app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        if !ns_app.is_null() {
            let _: () = msg_send![ns_app, activateIgnoringOtherApps: true];
        }
    }

    match window.ns_window() {
        Ok(ptr) if !ptr.is_null() => unsafe {
            let ns_window = ptr as *mut AnyObject;
            let nil: *mut AnyObject = std::ptr::null_mut();
            let _: () = msg_send![ns_window, makeKeyAndOrderFront: nil];
        },
        Ok(_) => {}
        Err(e) => teprintln!("[window] focus: failed to get ns_window: {e}"),
    }
}

#[tauri::command]
#[specta::specta]
pub async fn setup(app_handle: tauri::AppHandle) -> bool {
    if app_handle.try_state::<AppState>().is_some() {
        return true;
    }

    audio::legacy::routing::recover_on_launch();
    // before macOS 11 only a capture can raise the Screen Recording alert: make it here, at
    // startup, and not at the first join
    let _ = tauri::async_runtime::spawn_blocking(permissions::ask_once_where_undecidable).await;
    let virtual_display = tauri::async_runtime::spawn_blocking(new_shared_controller).await;

    // `setup` returns a bare bool, so the log backlog is the only place the reason survives
    let virtual_display = match virtual_display {
        Ok(Some(vd)) => vd,
        Ok(None) => {
            teprintln!(
                "[setup] no virtual-display backend could be constructed on this Mac \
                 (display tier: {}). Nothing else in setup ran.",
                virtual_display::probe_display_backend().as_str()
            );
            return false;
        }
        Err(e) => {
            teprintln!("[setup] building the virtual-display controller panicked: {e}");
            return false;
        }
    };

    let device_overrides: SharedDeviceOverrides = Arc::new(Mutex::new(HashMap::new()));
    let device_reporter: SharedDeviceReporter =
        TauriDeviceReporter::new_shared(app_handle.clone(), device_overrides.clone());
    let sessions: SharedSessions = Arc::new(Mutex::new(HashMap::new()));

    let state = AppState {
        virtual_display,
        stop_hosted_network: Mutex::new(None),
        hosted_network_running: Mutex::new(false),
        network_adapters: Mutex::new(Vec::new()),
        local_ips: session::new_shared_local_ips(),
        streamers: Mutex::new(HashMap::new()),
        session_auth: SessionAuth::default(),
        device_reporter,
        device_overrides,
        audio_sinks: session::new_shared_audio_sinks(),
        sessions,
        disconnect_grace: session::new_shared_disconnect_grace(),
        user_turn: session::new_shared_turn_config(),
        stun_urls: session::new_shared_stun_config(),
        banned_devices: session::new_shared_banned_devices(),
        approved_devices: session::new_shared_approved_devices(),
        otp_limiter: session::new_shared_otp_limiter(),
        server_ports: session::new_shared_server_ports(),
        disable_gpu_encode: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        encoder_vendor: Arc::new(Mutex::new(crate::streamer::config::EncoderVendor::default())),
        cloud: Mutex::new(None),
        cloud_status: Arc::new(Mutex::new(("connecting".to_string(), String::new()))),
        audio_hub: crate::streamer::audio::AudioHub::new(),
    };
    // saved STUN list, from the store the CLI writes. Absent keeps the built-in default; an
    // empty list is a deliberate "no STUN at all" (a LAN-only host)
    if let Some(urls) = crate::cli::saved_stun_urls(&app_handle) {
        if urls.is_empty() {
            tprintln!("[ice] STUN disabled by configuration; host candidates only");
        } else {
            tprintln!("[ice] STUN servers from configuration: {}", urls.join(", "));
        }
        *state.stun_urls.lock_recover() = urls;
    }

    app_handle.manage(state);
    start_session_watchdog(app_handle.clone());
    start_capture_stop_handler(app_handle.clone());
    true
}

/// Acts on the screen streams the OS stopped unasked (`streamer::capture_stop`), whichever
/// backend saw it.
///
/// Each display has its own `StopPolicy`. A stop from the system's own controls (the menu-bar
/// screen-recording item) is the person at the Mac saying "stop sharing" to that device, so it
/// is handled exactly like the dashboard's remove button: that device's settings and approval
/// go, its pages are told they were removed, the saved row is dropped (by the desktop UI, or
/// here under `serve`), and when no other session wants system audio the shared audio capture
/// stops in the same handling, so its indicator goes too. Other devices keep streaming. A
/// revocation ends the device's sessions and reopens the permission gate, as the TCC watchdog
/// does. A stop nobody explained restarts that stream once, through the same renegotiation a
/// stream refresh uses; the policy escalates if the restart does not hold. Every stream reports
/// on its own, so this is idempotent per join.
fn start_capture_stop_handler(app_handle: tauri::AppHandle) {
    use crate::streamer::capture_stop::{self, StopContext, StopDecision, StopPolicy, StopSource};
    let _ = std::thread::Builder::new()
        .name("se-capture-stop".into())
        .spawn(move || {
            let epoch = Instant::now();
            let mut policies: HashMap<u32, StopPolicy> = HashMap::new();
            let mut handled: std::collections::HashSet<String> = Default::default();
            while let Some(stop) = capture_stop::recv() {
                let Some(state) = app_handle.try_state::<AppState>() else {
                    continue;
                };
                // joins that have gone since are forgotten, so the set stays the size of the map
                {
                    let live = state.sessions.lock_recover();
                    handled.retain(|j| live.contains_key(j));
                }
                let display = match stop.source {
                    StopSource::Display(display) => display,
                    StopSource::SharedAudio => {
                        note_shared_audio_stop(&state);
                        continue;
                    }
                };
                let hits = joins_on_display(&state.sessions, display);
                if hits.is_empty() {
                    // a stream no session owns any more (its teardown overtook the callback)
                    policies.remove(&display);
                    continue;
                }
                let ctx = StopContext {
                    display_present: streamer::display::active_displays().contains(&display),
                    permission_denied: permissions::screen_recording_live() == Some(false),
                };
                let now_ms = epoch.elapsed().as_millis() as u64;
                let decision =
                    policies
                        .entry(display)
                        .or_default()
                        .on_stop(stop.signal, ctx, now_ms);
                tprintln!(
                    "[capture] {} stopped display {display} unasked ({:?}): {decision:?}",
                    stop.backend,
                    stop.signal
                );
                match decision {
                    StopDecision::Transient => continue,
                    StopDecision::Restart => {
                        let joins = hits
                            .iter()
                            .map(|(j, _, _)| {
                                (j.clone(), session::current_session_seq(&state.sessions, j))
                            })
                            .collect();
                        restart_capture_once(&app_handle, joins);
                        continue;
                    }
                    StopDecision::EndSessions => {
                        // nobody said the person did it: the sessions end, the device stays
                        for (join, token, _) in &hits {
                            if handled.insert(join.clone()) {
                                session::kick_join(
                                    &state.sessions,
                                    join,
                                    session::ByeReason::Kicked,
                                );
                                teprintln!(
                                    "[capture] join {join} (device {token}): the capture of \
                                     display {display} stopped again right after its restart; \
                                     session ended, the device keeps its settings"
                                );
                            }
                        }
                        policies.remove(&display);
                        continue;
                    }
                    StopDecision::UserStopped | StopDecision::Revoked => {}
                }
                let mut tokens: Vec<(String, String)> = Vec::new();
                for (join, token, ip) in hits {
                    if handled.contains(&join) || token.is_empty() {
                        continue;
                    }
                    if !tokens.iter().any(|(t, _)| *t == token) {
                        tokens.push((token, ip));
                    }
                }
                for (token, ip) in tokens {
                    let joins = session::joins_for_token(&state.sessions, &token);
                    handled.extend(joins.iter().cloned());
                    if decision == StopDecision::Revoked {
                        end_device_revoked(&app_handle, &state, &token);
                    } else {
                        end_device_stopped_by_user(&app_handle, &state, &token, &ip, &joins);
                    }
                }
                policies.remove(&display);
            }
        });
}

/// The shared system-audio stream was stopped unasked, the menu-bar Stop included. It is tied to
/// no device, so no session ends: its worker has already started it again, and this only says
/// for how many sessions, or releases it when none wants audio.
fn note_shared_audio_stop(state: &AppState) {
    use crate::streamer::capture_stop::{audio_after_stop, AudioAfterStop};
    let wanting = {
        let sessions = state.sessions.lock_recover();
        let overrides = state.device_overrides.lock_recover();
        sessions
            .values()
            // a renegotiation in flight has no display for a moment and still wants audio
            .filter(|s| !s.device_token.is_empty())
            .filter(|s| !session::is_device_removed(&s.device_token))
            .filter(|s| {
                overrides
                    .get(&s.device_token)
                    .map(|o| o.audio_enabled)
                    .unwrap_or(session::DEFAULT_AUDIO_ENABLED)
            })
            .count()
    };
    match audio_after_stop(wanting) {
        AudioAfterStop::Restart { sessions } => tprintln!(
            "audio capture was stopped from the system; restarting it for {sessions} session(s)"
        ),
        AudioAfterStop::StayStopped => {
            if state.audio_hub.stop_now() {
                tprintln!(
                    "audio capture was stopped from the system; no session wants audio, so it \
                     stays stopped"
                );
            }
        }
    }
}

/// Stop every capture this device's sessions hold, here and now: each is its own entry in the
/// menu-bar sharing item, and waiting for the sessions' teardown would leave them listed.
fn stop_device_captures_now(state: &AppState, joins: &[String]) {
    for join in joins {
        if let Some(stop) = session::take_active_capture(&state.sessions, join) {
            stop();
        }
    }
}

/// The one automatic restart: the same renegotiation a stream refresh asks for, after the
/// system has had a moment. The new stream's own stop, if it comes, goes back to the policy.
fn restart_capture_once(app_handle: &tauri::AppHandle, joins: Vec<(String, u64)>) {
    let app_handle = app_handle.clone();
    let _ = std::thread::Builder::new()
        .name("se-capture-restart".into())
        .spawn(move || {
            std::thread::sleep(crate::streamer::capture_stop::RESTART_DELAY);
            let Some(state) = app_handle.try_state::<AppState>() else {
                return;
            };
            for (join, seq) in joins {
                // one check and one write under one lock: a session that ended meanwhile is
                // left ended, not brought back by the bump
                if !session::bump_reconfig_epoch_if_current(&state.sessions, &join, seq) {
                    continue;
                }
                tprintln!(
                    "[capture] restarting the capture of join {join} once; stopped again within \
                     {} s, it is taken as stopped from the system's controls",
                    crate::streamer::capture_stop::ESCALATE_WINDOW.as_secs()
                );
            }
        });
}

/// `(join, token, ip)` of every session whose display has this CoreGraphics id.
fn joins_on_display(sessions: &SharedSessions, display: u32) -> Vec<(String, String, String)> {
    sessions
        .lock_recover()
        .iter()
        .filter(|(_, s)| {
            s.live_display.as_ref().is_some_and(|d| {
                d.display_id == display || d.device_name.trim().parse::<u32>().ok() == Some(display)
            })
        })
        .map(|(join, s)| (join.clone(), s.device_token.clone(), s.ip.clone()))
        .collect()
}

fn end_device_stopped_by_user(
    app_handle: &tauri::AppHandle,
    state: &AppState,
    token: &str,
    ip: &str,
    joins: &[String],
) {
    let name = joins
        .iter()
        .find_map(|j| {
            state
                .sessions
                .lock_recover()
                .get(j)
                .map(|s| s.device_name.clone())
        })
        .unwrap_or_default();
    stop_device_captures_now(state, joins);
    session::remove_device(
        &state.device_overrides,
        &state.audio_sinks,
        &state.approved_devices,
        &state.sessions,
        token,
    );
    for join in joins {
        tprintln!(
            "[capture] join {join} (device {token}) stopped from the macOS menu bar; session \
             ended and device removed"
        );
    }
    stop_audio_unless_wanted(state, token);
    // the saved row: the desktop UI owns config.json while it is open, and writing it from here
    // would be overwritten by its next save. Headless, nobody else will
    if app_handle.get_webview_window("main").is_none() {
        crate::cli::forget_saved_device(app_handle, token);
        return;
    }
    use tauri_specta::Event as _;
    if let Err(e) = (crate::DeviceStoppedFromSystem {
        token: token.to_string(),
        ip: ip.to_string(),
        name,
        sessions_ended: joins.len() as u32,
    })
    .emit(app_handle)
    {
        teprintln!("[capture] could not emit DeviceStoppedFromSystem: {e}");
    }
}

/// The shared audio capture rides the same indicator as the screen streams: with the device
/// that was stopped gone and no other session wanting audio, stop it now rather than when the
/// removed sessions' forwarders get round to unsubscribing.
fn stop_audio_unless_wanted(state: &AppState, removed: &str) {
    let remaining: Vec<(String, bool)> = {
        let sessions = state.sessions.lock_recover();
        let overrides = state.device_overrides.lock_recover();
        sessions
            .values()
            .filter(|s| !s.device_token.is_empty())
            .map(|s| {
                let audio = overrides
                    .get(&s.device_token)
                    .map(|o| o.audio_enabled)
                    .unwrap_or(session::DEFAULT_AUDIO_ENABLED);
                (s.device_token.clone(), audio)
            })
            .collect()
    };
    let wanted = crate::streamer::capture_stop::audio_still_needed(
        removed,
        remaining.iter().map(|(t, a)| (t.as_str(), *a)),
    );
    if !wanted && state.audio_hub.stop_now() {
        tprintln!("[capture] no other session wants system audio; its capture is stopped too");
    }
}

fn end_device_revoked(app_handle: &tauri::AppHandle, state: &AppState, token: &str) {
    let ended = session::kick_device(&state.sessions, token, session::ByeReason::Kicked);
    teprintln!(
        "[tcc] ScreenCaptureKit reports Screen Recording withdrawn; {ended} session(s) of device \
         {token} ended. Approve ScreenExtend under System Settings -> Privacy & Security -> \
         Screen Recording, then reconnect."
    );
    use tauri_specta::Event as _;
    if let Err(e) = (crate::ScreenRecordingRevoked {
        key: permissions::KEY_SCREEN_RECORDING.to_string(),
        sessions_ended: ended as u32,
    })
    .emit(app_handle)
    {
        teprintln!("[tcc] could not emit ScreenRecordingRevoked: {e}");
    }
}

/// How often the watchdog wakes. Cheap enough to be frequent: the AirPlay latch is an
/// atomic read and the screen-recording read is the window-list probe, 0.6 ms warm.
const WATCHDOG_TICK: Duration = Duration::from_secs(5);

/// How often authorization is re-read while a session is streaming.
const TCC_REPROBE_INTERVAL: Duration = Duration::from_secs(30);

/// Watch two things that can change under a live session and that nothing else notices.
///
/// **Screen-recording consent.** macOS 15 re-asks roughly every 30 days, and if the user
/// dismisses the dialog the capture APIs go on delivering frames of wallpaper, so the host
/// reports a healthy stream. `ensure_screen_recording_access` only runs at pipeline start.
/// This acts only on `Some(false)` from `screen_recording_live`, a definite denial: `None` is
/// unknown and never kicks. It cannot see a grant withdrawn from a process that started
/// authorized, because `CGPreflightScreenCaptureAccess == true` stays cached for its whole life.
///
/// **AirPlay geometry.** On that display tier macOS owns the display and can move it; the
/// sender re-sends codec data when it does, which `MirrorStats` latches. Bumping the reconfig
/// epoch hands that to the client on its next `/reconfig` poll.
fn start_session_watchdog(app_handle: tauri::AppHandle) {
    std::thread::Builder::new()
        .name("se-session-watchdog".into())
        .spawn(move || {
            let airplay_tier = virtual_display::probe_display_backend()
                == virtual_display::DisplayBackend::AirPlayFallback;
            let mut last_probe = Instant::now();
            loop {
                std::thread::sleep(WATCHDOG_TICK);
                let Some(state) = app_handle.try_state::<AppState>() else {
                    continue;
                };

                if airplay_tier && airplay::take_geometry_changed() {
                    let joins: Vec<String> =
                        state.sessions.lock().unwrap().keys().cloned().collect();
                    if !joins.is_empty() {
                        tprintln!(
                            "[airplay] macOS changed the display geometry; asking {} session(s) \
                             to renegotiate",
                            joins.len()
                        );
                    }
                    for join in joins {
                        session::bump_reconfig_epoch(&state.sessions, &join);
                    }
                }

                let streaming = {
                    let sessions = state.sessions.lock().unwrap();
                    sessions.values().any(|s| s.live_display.is_some())
                };
                if !streaming {
                    // nothing to protect, and the next join re-reads authorization anyway
                    continue;
                }
                if last_probe.elapsed() < TCC_REPROBE_INTERVAL {
                    continue;
                }
                last_probe = Instant::now();
                // `Some(false)` is a definite denial, nothing weaker
                if permissions::screen_recording_live() == Some(false) {
                    teprintln!(
                        "[tcc] Screen Recording is definitely not authorized while streaming \
                         (other apps' windows are on screen with their titles stripped); \
                         capture would keep delivering frames of the wallpaper, so the sessions \
                         are being ended instead. Approve ScreenExtend under System Settings -> \
                         Privacy & Security -> Screen Recording, then reconnect."
                    );
                    crate::streamer::session::broadcast_bye(
                        &state.sessions,
                        session::ByeReason::Kicked,
                        crate::BYE_FLUSH_TIMEOUT,
                    );
                    let joins: Vec<String> =
                        state.sessions.lock().unwrap().keys().cloned().collect();
                    let ended = joins.len() as u32;
                    for join in joins {
                        session::bump_kick_epoch(&state.sessions, &join);
                        session::signal_leave(&state.sessions, &join);
                    }
                    // tell the person at the host why the device dropped: `App.tsx` answers
                    // this by re-opening the permission gate over whatever route is mounted
                    use tauri_specta::Event as _;
                    if let Err(e) = (crate::ScreenRecordingRevoked {
                        key: permissions::KEY_SCREEN_RECORDING.to_string(),
                        sessions_ended: ended,
                    })
                    .emit(&app_handle)
                    {
                        teprintln!("[tcc] could not emit ScreenRecordingRevoked: {e}");
                    }
                }
            }
        })
        .ok();
}

#[tauri::command]
#[specta::specta]
#[allow(clippy::too_many_arguments)]
pub fn set_device_override(
    state: State<'_, AppState>,
    device: String,
    scale: u32,
    orientation: String,
    refresh_rate: u32,
    video_scale: u32,
    video_quality: u32,
    control_enabled: bool,
    dpr: f64,
    audio_enabled: bool,
) {
    use crate::streamer::config::ScalePercent;
    use crate::streamer::platform::max_display_dpr;
    use crate::streamer::server::{
        MAX_DISPLAY_SCALE, MAX_REFRESH_RATE, MIN_DISPLAY_SCALE, MIN_REFRESH_RATE,
    };

    let dpr = if dpr.is_finite() {
        dpr.clamp(1.0, max_display_dpr())
    } else {
        1.0
    };
    // the carried-over fields are read under ONE guard, before the struct literal: two
    // `lock_recover()` temporaries inside one literal both live to the end of the statement, and
    // the second deadlocks on the non-reentrant mutex
    let Some(token) = resolve_device(&state, &device) else {
        return;
    };
    let (carried_scope, carried_auto_frame_rate, carried_modes) = {
        let overrides = state.device_overrides.lock_recover();
        match overrides.get(&token) {
            Some(o) => (
                o.pointer_scope,
                o.auto_frame_rate,
                (o.adaptive_quality, o.native_dpr, o.auto_orientation),
            ),
            None => {
                let d = DeviceOverride::join_defaults();
                (
                    Default::default(),
                    false,
                    (d.adaptive_quality, d.native_dpr, d.auto_orientation),
                )
            }
        }
    };
    let next = DeviceOverride {
        scale: scale.clamp(MIN_DISPLAY_SCALE, MAX_DISPLAY_SCALE),
        orientation_portrait: orientation == "Portrait",
        refresh_rate: refresh_rate.clamp(MIN_REFRESH_RATE, MAX_REFRESH_RATE),
        video_scale: ScalePercent::new(video_scale).percent(),
        video_quality: video_quality.clamp(1, 51) as u8,
        control_enabled,
        dpr,
        audio_enabled,
        // not arguments here (specta's ceiling is ten): `set_device_pointer_scope` and
        // `set_device_auto_frame_rate` own them, and a device with no saved value keeps the default
        pointer_scope: carried_scope,
        auto_frame_rate: carried_auto_frame_rate,
        adaptive_quality: carried_modes.0,
        native_dpr: carried_modes.1,
        auto_orientation: carried_modes.2,
    };
    // the desktop UI writes every field on every save, so what the edit costs the stream comes
    // from comparing the saved row with the submitted one (`ReconfigAction`, in `session.rs`).
    // No saved row means a device that is not connected, where a bump reaches zero sessions
    let (action, old_scale) = {
        let mut overrides = state.device_overrides.lock_recover();
        let (action, old_scale) = match overrides.get(&token) {
            Some(old) => (DeviceOverride::reconfig_action(old, &next), old.scale),
            None => (ReconfigAction::Rebuild, next.scale),
        };
        overrides.insert(token.clone(), next);
        (action, old_scale)
    };
    // a save makes the refresh rate a setting, not the join's detection.
    // UNVERIFIED (not compiled): mirror of the Windows change.
    session::clear_join_seeded(&token);
    // remote control is read per event, so it lands on the pointer that is moving now, not on
    // the next connection
    session::apply_live_input_for_device(
        &state.sessions,
        &token,
        next.control_enabled,
        next.pointer_scope,
    );
    match action {
        // the name moved, or control, or the audio sink: nothing the picture depends on, so
        // nothing goes to the client
        ReconfigAction::Nothing => {
            tprintln!("device {token} settings saved; nothing the live stream reads has changed");
        }
        // Windows changes only the DPI here. On macOS the scale picks between 1x and HiDPI and
        // can change the display's pixel size with it (the display plan), and a stream whose
        // size moves has to be rebuilt at it: the capture and the encoder are sized at start
        ReconfigAction::ScaleLive => {
            use crate::streamer::display_plan::{macos_display_plan, scale_change, ScaleChange};
            let mut live: Vec<(String, u32)> = Vec::new();
            let mut rebuild = false;
            for join in session::joins_for_token(&state.sessions, &token) {
                let Some(request) = session::display_request(&state.sessions, &join) else {
                    continue;
                };
                // the ratio the join path uses: the device's own, or the sheet's when pinned
                let dpr = crate::streamer::platform::snap_display_dpr(if next.native_dpr {
                    request.device_dpr
                } else {
                    next.dpr
                });
                let before = macos_display_plan(request.css, dpr, old_scale);
                let after = macos_display_plan(request.css, dpr, next.scale);
                match scale_change(&before, &after) {
                    ScaleChange::Rebuild => {
                        tprintln!(
                            "join {join}: scale {old_scale}% -> {}% moves the display from \
                             {}x{} to {}x{} pixels; the stream is rebuilt at the new size",
                            next.scale,
                            before.pixels.0,
                            before.pixels.1,
                            after.pixels.0,
                            after.pixels.1
                        );
                        rebuild = true;
                    }
                    ScaleChange::Live => live.push((join, after.scale_percent())),
                    ScaleChange::Nothing => tprintln!(
                        "join {join}: scale {}% keeps the display at {} {}x{} points; nothing \
                         to apply",
                        next.scale,
                        if after.hidpi { "HiDPI" } else { "1x" },
                        after.points.0,
                        after.points.1
                    ),
                }
            }
            if rebuild {
                let moved = session::bump_reconfig_epoch_for_device(&state.sessions, &token);
                tprintln!(
                    "device {token} changed its scale; {moved} live session(s) will renegotiate \
                     in place at the new display size"
                );
            } else if !live.is_empty() {
                let sessions = state.sessions.clone();
                tauri::async_runtime::spawn(async move {
                    for (join, percent) in live {
                        crate::streamer::server::apply_scale_live(&sessions, &join, percent).await;
                    }
                });
            } else {
                tprintln!("display scale for device {token} saved; no live display changes");
            }
        }
        // every tab this device has open, because the settings are the device's. The client
        // renegotiates on its own join id, so the display it is watching survives
        ReconfigAction::Rebuild => {
            let moved = session::bump_reconfig_epoch_for_device(&state.sessions, &token);
            tprintln!(
                "device {token} changed a stream parameter; {moved} live session(s) will \
                 renegotiate in place"
            );
        }
    }
}

/// Resolve what the caller has (a device token, or an address) to the identity the host stores
/// settings under.
///
/// A token passes straight through. An address resolves only while exactly one device is
/// connected from it: it is a place, not a device, and guessing is how one device ends up
/// wearing another's settings.
pub fn resolve_device(state: &AppState, key: &str) -> Option<String> {
    let key = key.trim();
    if key.is_empty() {
        return None;
    }
    if is_device_token(key) {
        return Some(key.to_string());
    }
    match session::token_for_ip(&state.sessions, key) {
        Some(token) => {
            tprintln!(
                "[devices] {key} is an address, not a device; resolved to the device connected \
                 from it. Pass the token to be sure which device you mean"
            );
            Some(token)
        }
        None => {
            teprintln!(
                "[devices] {key} names no device: an address only identifies one while exactly \
                 one device is connected from it, and addresses are recycled between devices"
            );
            None
        }
    }
}

/// What [`crate::streamer::session::mint_device_token`] produces: 128 bits as lowercase hex.
fn is_device_token(s: &str) -> bool {
    s.len() == 32
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Where a pointer-locked client may drive this host's cursor: `"all"` (every screen, including
/// the host's real monitors, the default) or `"display"` (only the screen it is streaming).
///
/// Its own command rather than another `set_device_override` argument: that one is at specta's
/// ten-argument ceiling, and this needs none of its machinery: no clamp, no rebuild verdict,
/// no live display to touch. The injector reads the scope when the session is built, so a
/// change applies to the next connection, exactly like remote control itself.
#[tauri::command]
#[specta::specta]
pub fn set_device_pointer_scope(state: State<'_, AppState>, device: String, scope: String) {
    let Some(token) = resolve_device(&state, &device) else {
        return;
    };
    let parsed = crate::streamer::input::PointerScope::from_str(&scope);
    let mut overrides = state.device_overrides.lock_recover();
    match overrides.get_mut(&token) {
        Some(existing) => existing.pointer_scope = parsed,
        None => {
            overrides.insert(
                token.clone(),
                DeviceOverride {
                    pointer_scope: parsed,
                    ..DeviceOverride::join_defaults()
                },
            );
        }
    }
    let control_enabled = overrides
        .get(&token)
        .map(|o| o.control_enabled)
        .unwrap_or(true);
    drop(overrides);
    // class (b): straight into every live injector this device drives, with no epoch
    // (nothing the encoder or the client reads has moved)
    let reached =
        session::apply_live_input_for_device(&state.sessions, &token, control_enabled, parsed);
    tprintln!(
        "[input] pointer scope for device {token} is now {} ({reached} live session(s))",
        parsed.as_str()
    );
}

/// Whether this device's stream may drop below its chosen refresh rate on its own.
///
/// Off is the default: the rate the user picked is the rate the stream
/// runs at, an unchanged frame is repeated rather than skipped, and no controller lowers it.
/// A separate command for the same reason as `set_device_pointer_scope` (`set_device_override`
/// is at specta's ten-argument ceiling) and read by the pipeline when the session is built, so
/// a change applies to the next connection.
///
/// **UNVERIFIED on macOS**: written to keep the command surface identical across the three
/// `*_utils` modules and never compiled on a Mac. The macOS pipeline does not read it yet:
/// its half is not implemented at all.
#[tauri::command]
#[specta::specta]
pub fn set_device_auto_frame_rate(state: State<'_, AppState>, device: String, enabled: bool) {
    let Some(token) = resolve_device(&state, &device) else {
        return;
    };
    let mut overrides = state.device_overrides.lock_recover();
    let changed = match overrides.get_mut(&token) {
        Some(existing) => {
            let moved = existing.auto_frame_rate != enabled;
            existing.auto_frame_rate = enabled;
            moved
        }
        None => {
            overrides.insert(
                token.clone(),
                DeviceOverride {
                    auto_frame_rate: enabled,
                    ..DeviceOverride::join_defaults()
                },
            );
            enabled != DeviceOverride::join_defaults().auto_frame_rate
        }
    };
    drop(overrides);
    // class (d): read when the session is built (the display's compose rate is chosen from it),
    // so it takes a rebuild, but only when it moved
    if changed {
        let moved = session::bump_reconfig_epoch_for_device(&state.sessions, &token);
        tprintln!(
            "[stream] automatic frame rate for device {token} is now {}; {moved} live \
             session(s) will renegotiate in place",
            if enabled { "on" } else { "off" }
        );
    } else {
        tprintln!(
            "[stream] automatic frame rate for device {token} is already {}",
            if enabled { "on" } else { "off" }
        );
    }
}

/// The three adaptive switches, one per setting that has a fixed form and an adaptive one:
/// quality (CBR with the slider as a QP floor, instead of constant QP at the slider), pixel
/// ratio (the ratio the device reports at each join, instead of the slider) and orientation
/// (whichever way the device is held, always, instead of the saved value). Off is the default
/// for all three and means "fixed at what the sheet shows", the same rule as
/// `set_device_auto_frame_rate`. Their own command for the same reason as that one:
/// `set_device_override` is at specta's ten-argument ceiling. Each is read when the session is
/// built, so a change takes a rebuild (only when something actually moved).
#[tauri::command]
#[specta::specta]
pub fn set_device_adaptive_modes(
    state: State<'_, AppState>,
    device: String,
    adaptive_quality: bool,
    native_dpr: bool,
    auto_orientation: bool,
) {
    let Some(token) = resolve_device(&state, &device) else {
        return;
    };
    let mut overrides = state.device_overrides.lock_recover();
    let changed = match overrides.get_mut(&token) {
        Some(existing) => {
            let moved = existing.adaptive_quality != adaptive_quality
                || existing.native_dpr != native_dpr
                || existing.auto_orientation != auto_orientation;
            existing.adaptive_quality = adaptive_quality;
            existing.native_dpr = native_dpr;
            existing.auto_orientation = auto_orientation;
            moved
        }
        None => {
            let defaults = DeviceOverride::join_defaults();
            overrides.insert(
                token.clone(),
                DeviceOverride {
                    adaptive_quality,
                    native_dpr,
                    auto_orientation,
                    ..defaults
                },
            );
            adaptive_quality != defaults.adaptive_quality
                || native_dpr != defaults.native_dpr
                || auto_orientation != defaults.auto_orientation
        }
    };
    drop(overrides);
    // class (d): all three are read when the session is built
    if changed {
        let moved = session::bump_reconfig_epoch_for_device(&state.sessions, &token);
        tprintln!(
            "[stream] adaptive modes for device {token}: quality={adaptive_quality} \
             pixel-ratio={native_dpr} orientation={auto_orientation}; {moved} live session(s) \
             will renegotiate in place"
        );
    } else {
        tprintln!("[stream] adaptive modes for device {token} are unchanged");
    }
}

#[tauri::command]
#[specta::specta]
pub fn refresh_device_stream(
    state: State<'_, AppState>,
    device: String,
    join_id: Option<String>,
) -> bool {
    // a join id refreshes exactly that tab; without one, every tab the device has open
    let joins: Vec<String> = match join_id.filter(|j| !j.trim().is_empty()) {
        Some(join) => vec![join],
        None => match resolve_device(&state, &device) {
            Some(token) => session::joins_for_token(&state.sessions, &token),
            None => Vec::new(),
        },
    };
    let mut refreshed = 0usize;
    for join in &joins {
        if session::get_live_display(&state.sessions, join).is_none() {
            tprintln!("stream refresh skipped: join {join} has no live display attached");
            continue;
        }
        session::bump_reconfig_epoch(&state.sessions, join);
        tprintln!("stream refresh requested for join {join}; it renegotiates on its next poll");
        refreshed += 1;
    }
    refreshed > 0
}

/// End one live session without touching the device's settings or its trust.
///
/// The per-join counterpart to `remove_device_override`: a device with two tabs open can have one
/// of them disconnected.
#[tauri::command]
#[specta::specta]
pub fn disconnect_session(state: State<'_, AppState>, join_id: String) -> bool {
    if session::get_live_display(&state.sessions, &join_id).is_none()
        && session::device_token_for(&state.sessions, &join_id).is_none()
    {
        tprintln!("disconnect skipped: no session named {join_id}");
        return false;
    }
    session::kick_join(&state.sessions, &join_id, session::ByeReason::Kicked);
    tprintln!("join {join_id} disconnected by the host");
    true
}

#[tauri::command]
#[specta::specta]
pub fn set_device_audio_output(state: State<'_, AppState>, device: String, device_id: String) {
    let Some(token) = resolve_device(&state, &device) else {
        return;
    };
    let sel = if device_id.trim().is_empty() {
        None
    } else {
        Some(device_id)
    };
    // per device: two tabs of one browser share one set of speakers, and the choice outlives
    // every join so `serve` can replay it into a host with nothing connected yet.
    // No epoch: `audioSink` rides in every `/reconfig` body and the client applies it on its
    // next poll (about a second), and the device sheet pushes this command whether or not the
    // sink moved
    session::set_device_audio_sink(&state.audio_sinks, &token, sel);
}

#[tauri::command]
#[specta::specta]
pub fn get_device_audio_outputs(
    state: State<'_, AppState>,
    device: String,
) -> crate::streamer::session::AudioOutputsReport {
    match resolve_device(&state, &device) {
        Some(token) => {
            session::device_audio_outputs_report(&state.sessions, &state.audio_sinks, &token)
        }
        None => Default::default(),
    }
}

#[tauri::command]
#[specta::specta]
pub fn remove_device_override(state: State<'_, AppState>, device: String) {
    let Some(token) = resolve_device(&state, &device) else {
        return;
    };
    let ended = session::remove_device(
        &state.device_overrides,
        &state.audio_sinks,
        &state.approved_devices,
        &state.sessions,
        &token,
    );
    tprintln!("device {token} removed; {ended} live session(s) ended");
}

#[tauri::command]
#[specta::specta]
pub fn set_device_banned(state: State<'_, AppState>, token: String, ip: String, banned: bool) {
    // by token, never by address: a banned phone's address goes to the next device that asks.
    // `ip` is only a label for the log and the last-resort lookup for an old row
    let Some(key) = resolve_device(&state, if token.trim().is_empty() { &ip } else { &token })
    else {
        teprintln!("[devices] cannot ban {ip}: it has never joined, so there is no device to ban");
        return;
    };
    if banned {
        state.banned_devices.lock().unwrap().insert(key.clone());
        let ended = session::kick_device(&state.sessions, &key, session::ByeReason::Kicked);
        tprintln!("device {key} banned; {ended} live session(s) kicked");
    } else {
        state.banned_devices.lock().unwrap().remove(&key);
        tprintln!("device {key} unbanned");
    }
}

#[tauri::command]
#[specta::specta]
pub fn set_device_approved(state: State<'_, AppState>, token: String, approved: bool) {
    if token.trim().is_empty() {
        return;
    }
    if approved {
        state.approved_devices.lock().unwrap().insert(token);
        tprintln!("device token approved for auto-join");
    } else {
        state.approved_devices.lock().unwrap().remove(&token);
        tprintln!("device token auto-join approval revoked");
    }
}

#[tauri::command]
#[specta::specta]
pub fn set_disconnect_grace(state: State<'_, AppState>, seconds: u32) {
    let secs = (seconds as u64).clamp(
        session::MIN_DISCONNECT_GRACE_SECS,
        session::MAX_DISCONNECT_GRACE_SECS,
    );
    state
        .disconnect_grace
        .store(secs, std::sync::atomic::Ordering::Relaxed);
    tprintln!("disconnect grace set to {secs}s");
}

#[tauri::command]
#[specta::specta]
pub fn get_disconnect_grace(state: State<'_, AppState>) -> u32 {
    state
        .disconnect_grace
        .load(std::sync::atomic::Ordering::Relaxed) as u32
}

#[tauri::command]
#[specta::specta]
pub fn get_display_capacity(state: State<'_, AppState>) -> DisplayCapacity {
    // through `shared_display_cap`, so `full` can only be true on the AirPlay tier, which macOS
    // limits to one display
    let max = session::shared_display_cap(&state.virtual_display);
    let in_use = session::live_display_count(&state.sessions);
    DisplayCapacity {
        max: max.map(|m| m as u32),
        in_use: in_use as u32,
        full: max.is_some_and(|m| in_use >= m),
        backend: virtual_display::probe_display_backend()
            .as_str()
            .to_string(),
    }
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Default, specta::Type)]
pub struct TurnConfig {
    pub urls: String,
    pub username: String,
    pub credential: String,
}

#[tauri::command]
#[specta::specta]
pub fn set_turn_config(
    state: State<'_, AppState>,
    urls: String,
    username: String,
    credential: String,
) {
    let urls: Vec<String> = urls
        .split(',')
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty())
        .collect();
    let enabled = !urls.is_empty();
    *state.user_turn.lock().unwrap() = UserTurnConfig {
        urls,
        username: username.trim().to_string(),
        credential: credential.trim().to_string(),
    };
    if enabled {
        tprintln!("TURN relay configured from settings");
    } else {
        tprintln!("TURN relay cleared (none configured)");
    }
}

#[tauri::command]
#[specta::specta]
pub fn get_turn_config(state: State<'_, AppState>) -> TurnConfig {
    let cfg = state.user_turn.lock().unwrap();
    TurnConfig {
        urls: cfg.urls.join(","),
        username: cfg.username.clone(),
        credential: cfg.credential.clone(),
    }
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Copy, specta::Type)]
pub struct ServerPorts {
    pub http: u16,
    pub https: u16,
}

#[tauri::command]
#[specta::specta]
pub fn get_server_ports(state: State<'_, AppState>) -> ServerPorts {
    let (http, https) = state.server_ports.get();
    ServerPorts { http, https }
}

#[tauri::command]
#[specta::specta]
pub fn set_server_ports(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    http_port: u16,
    https_port: u16,
) -> ServerPorts {
    let http = if http_port == 0 {
        session::DEFAULT_HTTP_PORT
    } else {
        http_port
    };
    let https = if https_port == 0 {
        session::DEFAULT_HTTPS_PORT
    } else {
        https_port
    };

    let (cur_http, cur_https) = state.server_ports.get();
    if http == https {
        teprintln!("[streamer] rejecting server port change: HTTP and HTTPS must differ ({http})");
        return ServerPorts {
            http: cur_http,
            https: cur_https,
        };
    }
    if http == cur_http && https == cur_https {
        return ServerPorts { http, https };
    }

    state.server_ports.set(http, https);
    tprintln!(
        "[streamer] server ports changed to HTTP :{http}, HTTPS :{https}; restarting streamers"
    );

    // tell connected clients why their stream is ending before the transport drops
    let connected: Vec<String> = state.sessions.lock().unwrap().keys().cloned().collect();
    for join in connected {
        session::send_bye(&state.sessions, &join, session::ByeReason::HostExit);
    }

    {
        let mut streamers = state.streamers.lock().unwrap();
        for (ip, streamer) in streamers.drain() {
            tprintln!("[streamer] stopping streamer bound to {ip} for port change");
            streamer
                .handle
                .graceful_shutdown(Some(Duration::from_millis(500)));
        }
    }
    // give the old listeners time to release their ports, on a thread of its own: this is a
    // synchronous command, so sleeping here would block the main thread
    std::thread::spawn(move || {
        use tauri::Manager;
        std::thread::sleep(Duration::from_millis(300));
        match app.try_state::<AppState>() {
            Some(state) => sync_streamers(&state),
            None => teprintln!("[streamer] port change: app state went away before the restart"),
        }
    });

    ServerPorts { http, https }
}

#[tauri::command]
#[specta::specta]
pub fn get_disable_gpu_encode(state: State<'_, AppState>) -> bool {
    state
        .disable_gpu_encode
        .load(std::sync::atomic::Ordering::Relaxed)
}

#[tauri::command]
#[specta::specta]
pub fn set_disable_gpu_encode(state: State<'_, AppState>, disabled: bool) {
    state
        .disable_gpu_encode
        .store(disabled, std::sync::atomic::Ordering::Relaxed);
}

#[tauri::command]
#[specta::specta]
pub fn install_drivers(_app: tauri::AppHandle) -> bool {
    true
}

#[tauri::command]
#[specta::specta]
pub fn remove_drivers(_app: tauri::AppHandle) -> bool {
    true
}

/// No virtual display driver process to leak on macOS: `CGVirtualDisplay` lives in WindowServer.
/// UNVERIFIED (not compiled): written on Windows, mirrors the Windows command's surface.
#[tauri::command]
#[specta::specta]
pub fn display_driver_health() -> crate::DisplayDriverHealth {
    crate::DisplayDriverHealth {
        supported: false,
        identified_by: "unsupported".to_string(),
        detail: "macOS has no display driver host to measure".to_string(),
        ..Default::default()
    }
}

/// UNVERIFIED (not compiled).
#[tauri::command]
#[specta::specta]
pub async fn restart_display_driver(_app: tauri::AppHandle) -> crate::DriverRestartOutcome {
    crate::DriverRestartOutcome {
        reason: "unsupported".to_string(),
        detail: "macOS has no display driver to restart".to_string(),
        ..Default::default()
    }
}

#[tauri::command]
#[specta::specta]
pub fn install_audio_driver(app: tauri::AppHandle) -> String {
    let pkg = app
        .path()
        .resolve("resources/ScreenExtendAudio.pkg", BaseDirectory::Resource);
    match pkg {
        Ok(path) => {
            if !path.exists() {
                // `resolve` only joins a path: without this, a bundle built without the package
                // fails inside `install_pkg` with nothing naming the cause
                teprintln!(
                    "[audio] this build does not carry the audio driver package ({} is \
                     missing). Build it with macos/ScreenExtendAudio/scripts/release.sh \
                     before `tauri build`, or the Install button can only fail.",
                    path.display()
                );
            }
            audio::legacy::installer::install_pkg(&path)
                .as_str()
                .to_string()
        }
        Err(e) => {
            teprintln!("[audio] could not resolve installer package: {e}");
            "failed".to_string()
        }
    }
}

#[tauri::command]
#[specta::specta]
pub fn uninstall_audio_driver() -> String {
    audio::legacy::installer::uninstall().as_str().to_string()
}

#[tauri::command]
#[specta::specta]
pub fn audio_driver_status() -> String {
    use audio::legacy::probe::LegacyState;
    match audio::legacy::installer::health() {
        LegacyState::Ready => "ready".to_string(),
        LegacyState::NeedsInstall => "needs_install".to_string(),
        LegacyState::InstalledButUnhealthy => "installed_but_unhealthy".to_string(),
    }
}

#[tauri::command]
#[specta::specta]
pub fn set_legacy_volume_key_proxy(enabled: bool) {
    audio::legacy::volume_keys::set_enabled(enabled);
}

pub fn remove_all_displays(client: &SharedVirtualDisplay) {
    client.remove_all_displays();
}

#[tauri::command]
#[specta::specta]
pub fn set_session_credentials(state: State<'_, AppState>, session_id: String, otp: String) {
    *state.session_auth.session_id.lock().unwrap() = session_id;
    *state.session_auth.otp.lock().unwrap() = otp;
    state.otp_limiter.reset();
}

#[tauri::command]
#[specta::specta]
pub fn register_cloud_session(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    session_id: String,
) {
    let server_config = Config {
        virtual_display: Some(state.virtual_display.clone()),
        session_auth: Some(state.session_auth.clone()),
        device_reporter: Some(state.device_reporter.clone()),
        device_overrides: Some(state.device_overrides.clone()),
        sessions: Some(state.sessions.clone()),
        audio_sinks: Some(state.audio_sinks.clone()),
        disconnect_grace: Some(state.disconnect_grace.clone()),
        user_turn: Some(state.user_turn.clone()),
        stun_urls: state.stun_urls.lock_recover().clone(),
        banned_devices: Some(state.banned_devices.clone()),
        approved_devices: Some(state.approved_devices.clone()),
        otp_limiter: Some(state.otp_limiter.clone()),
        audio_hub: Some(state.audio_hub.clone()),
        gpu_encode_toggle: Some(state.disable_gpu_encode.clone()),
        encoder_vendor: *state.encoder_vendor.lock_recover(),
        ..Config::default()
    };
    *state.cloud_status.lock().unwrap() = ("connecting".to_string(), String::new());
    let sink = TauriCloudStatusSink::new_shared(app, state.cloud_status.clone());
    crate::streamer::cloud::set_public_relay_context(Some(server_config.clone()));
    let client = CloudClient::spawn(CloudConfig::new(session_id), server_config, sink);
    let mut guard = state.cloud.lock().unwrap();
    if let Some(mut prev) = guard.take() {
        prev.stop();
    }
    *guard = Some(client);
}

#[tauri::command]
#[specta::specta]
pub fn unregister_cloud_session(state: State<'_, AppState>) {
    crate::streamer::cloud::set_public_relay_context(None);
    let mut guard = state.cloud.lock().unwrap();
    if let Some(mut prev) = guard.take() {
        prev.stop();
        tprintln!("[cloud] public sessions disabled; relay client stopped");
    }
    *state.cloud_status.lock().unwrap() =
        (CloudState::Disabled.as_str().to_string(), String::new());
}

#[tauri::command]
#[specta::specta]
pub fn get_cloud_status(state: State<'_, AppState>) -> crate::CloudStatusChange {
    let (status, detail) = state.cloud_status.lock().unwrap().clone();
    crate::CloudStatusChange {
        state: status,
        detail,
    }
}

fn display_slot_holder(state: &AppState) -> Option<String> {
    let max = session::shared_display_cap(&state.virtual_display)?;
    if session::live_display_count(&state.sessions) < max {
        return None;
    }
    session::display_holder_host_ip(&state.sessions)
}

/// Whether an IPv6 address is one a client can reach by typing it into a browser.
///
/// Link-local (`fe80::/10`) is not: it needs a zone index (`%en0`), and no URL carries one. Nor
/// are loopback and unspecified. Global unicast and unique-local are.
fn servable_v6(ip: &std::net::Ipv6Addr) -> bool {
    !ip.is_loopback() && !ip.is_unspecified() && ip.segments()[0] & 0xffc0 != 0xfe80
}

pub fn sync_streamers(state: &AppState) {
    let (desired, unusable, fresh_local_ips) = {
        let adapters = state.network_adapters.lock().unwrap();
        let all = || {
            adapters
                .iter()
                .flat_map(|adapter| adapter.ip_addresses.iter())
        };

        // IPv4 first, then whatever IPv6 a browser can reach
        let mut desired: Vec<(String, IpAddr)> = Vec::new();
        let mut unusable: Vec<String> = Vec::new();
        for ip in all() {
            match ip.parse::<IpAddr>() {
                Ok(addr @ IpAddr::V4(_)) => desired.push((ip.clone(), addr)),
                Ok(IpAddr::V6(v6)) if servable_v6(&v6) => {
                    desired.push((ip.clone(), IpAddr::V6(v6)))
                }
                _ => unusable.push(ip.clone()),
            }
        }
        desired.sort_by_key(|(_, addr)| addr.is_ipv6());

        let fresh_local_ips = crate::streamer::server::collect_local_ips(all().map(String::as_str));
        (desired, unusable, fresh_local_ips)
    };

    *state.local_ips.lock().unwrap() = fresh_local_ips;

    if !unusable.is_empty() {
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let first_time = !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed);
        if first_time || desired.is_empty() {
            teprintln!(
                "[streamer] {} address(es) are not being served ({}): a link-local IPv6 address                  needs a zone index that no browser URL can carry{}",
                unusable.len(),
                unusable.join(", "),
                if desired.is_empty() {
                    ", and no other address is available, so nothing is listening and no device can join"
                } else {
                    ""
                }
            );
        }
    }

    let desired = match display_slot_holder(state) {
        Some(host_ip) => {
            let kept: Vec<_> = desired
                .into_iter()
                .filter(|(ip, _)| *ip == host_ip)
                .collect();
            if kept.is_empty() {
                tprintln!(
                    "[streamer] display slot is taken by a client on an adapter that is gone; serving nobody until it frees up"
                );
            }
            kept
        }
        None => desired,
    };

    let (http_port, https_port) = state.server_ports.get();

    let mut streamers = state.streamers.lock().unwrap();

    streamers.retain(|ip, streamer| {
        if desired.iter().any(|(desired_ip, _)| desired_ip == ip) {
            true
        } else {
            tprintln!("[streamer] stopping streamer bound to {ip}");
            streamer
                .handle
                .graceful_shutdown(Some(Duration::from_secs(1)));
            false
        }
    });

    for (ip, addr) in desired {
        if streamers.contains_key(&ip) {
            continue;
        }

        let handle = axum_server::Handle::new();
        let config = Config {
            bind_ip: addr,
            lan_ip: Some(ip.clone()),
            local_ips: Some(state.local_ips.clone()),
            port: http_port,
            https_port,
            virtual_display: Some(state.virtual_display.clone()),
            session_auth: Some(state.session_auth.clone()),
            device_reporter: Some(state.device_reporter.clone()),
            device_overrides: Some(state.device_overrides.clone()),
            sessions: Some(state.sessions.clone()),
            audio_sinks: Some(state.audio_sinks.clone()),
            disconnect_grace: Some(state.disconnect_grace.clone()),
            user_turn: Some(state.user_turn.clone()),
            stun_urls: state.stun_urls.lock_recover().clone(),
            banned_devices: Some(state.banned_devices.clone()),
            approved_devices: Some(state.approved_devices.clone()),
            otp_limiter: Some(state.otp_limiter.clone()),
            audio_hub: Some(state.audio_hub.clone()),
            gpu_encode_toggle: Some(state.disable_gpu_encode.clone()),
            encoder_vendor: *state.encoder_vendor.lock_recover(),
            ..Config::default()
        };

        let thread_handle = handle.clone();
        let ip_for_log = ip.clone();
        // one thread per adapter, all driving the shared `streamer::transport_runtime`. The spawn
        // error is checked so `streamers` never claims an adapter with nothing listening
        let spawned = std::thread::Builder::new()
            .name(format!("se-adapter-{ip}"))
            .spawn(move || {
                if let Err(e) = Streamer::new(config).run_with_handle(thread_handle) {
                    teprintln!("[streamer] streamer bound to {ip_for_log} exited: {e}");
                }
            });
        if let Err(e) = spawned {
            teprintln!("[streamer] could not start a streamer for {ip}: {e}");
            continue;
        }

        tprintln!("[streamer] started streamer bound to {ip}");
        streamers.insert(ip, StreamerHandle { handle });
    }
}

/// The startup setup gate: everything this Mac still needs before it can stream, read without
/// prompting. The desktop UI lists it and runs the one pass through the existing commands.
pub mod setup_gate {
    use crate::macos_policy::{setup_gaps, SetupGapReport};
    use tauri::path::BaseDirectory;
    use tauri::Manager;

    #[tauri::command]
    #[specta::specta]
    pub async fn probe_setup_gaps(app: tauri::AppHandle) -> SetupGapReport {
        super::permissions::remember_marker_dir(&app);
        // `install_audio_driver` resolves the same path: without the package it can only fail
        let package = app
            .path()
            .resolve("resources/ScreenExtendAudio.pkg", BaseDirectory::Resource)
            .is_ok_and(|p| p.exists());
        let observe = move || setup_gaps(&super::permissions::observe_setup(package));
        tauri::async_runtime::spawn_blocking(observe)
            .await
            .unwrap_or_else(|e| {
                teprintln!("[setup-gate] the probe thread failed: {e}");
                SetupGapReport::default()
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    #[test]
    fn only_reachable_ipv6_addresses_are_served() {
        // fe80::/10 needs a zone index no URL can carry
        assert!(!servable_v6(
            &"fe80::844:907:64ca:8224".parse::<Ipv6Addr>().unwrap()
        ));
        assert!(!servable_v6(&Ipv6Addr::LOCALHOST));
        assert!(!servable_v6(&Ipv6Addr::UNSPECIFIED));
        // global unicast and unique-local are what an IPv6-only network hands out
        assert!(servable_v6(&"2001:db8::1".parse::<Ipv6Addr>().unwrap()));
        assert!(servable_v6(&"fd00::1".parse::<Ipv6Addr>().unwrap()));
    }
}

/// Startup admin repair: nothing on macOS needs an administrator before the host starts (its
/// permissions have their own gate).
pub mod admin_repair {
    use crate::repair_plan::{AdminGapReport, AdminRepairOutcome};

    #[tauri::command]
    #[specta::specta]
    pub async fn probe_admin_gaps() -> AdminGapReport {
        AdminGapReport::default()
    }

    #[tauri::command]
    #[specta::specta]
    pub async fn run_admin_repair() -> AdminRepairOutcome {
        AdminRepairOutcome {
            ok: true,
            reason: "unsupported".into(),
            ..Default::default()
        }
    }
}
