//! macOS decisions that need no macOS: the privileged scripts the audio driver installer runs,
//! and when a TCC row gets reset. The side effects live in `macos_utils::{elevate,
//! audio::legacy::installer, permissions}`; these are pure so they are tested on every host.

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

/// Every bundle identifier ScreenExtend has shipped under, current first. TCC keys a row by
/// bundle id, so an older build's row stays in System Settings next to the current one.
/// From the history of `tauri.conf.json`.
pub const SCREENEXTEND_BUNDLE_IDS: &[&str] = &[
    "app.screenextend.desktop",
    "com.screen.extend",
    "com.screenextend.app",
    "com.epiccodewizard.screenextend",
];

/// Quote `s` as one POSIX shell word. Safe for any string without a NUL: inside single quotes
/// nothing is special except the closing quote, which is spliced in as `'\''`.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

// one line, `;`-joined: the elevation crate hands the script to AppleScript's
// `do shell script`, and a line break is one more thing to get escaped wrong there
const RESTART_COREAUDIOD: &str = "/bin/launchctl kickstart -k system/com.apple.audio.coreaudiod \
     2>/dev/null || /usr/bin/killall coreaudiod 2>/dev/null";

/// Everything the driver install needs root for, behind one prompt: drop the quarantine flag
/// from the package, install it, and bounce `coreaudiod` so the plug-in loads now. The package's
/// postinstall bounces it too; doing it again here costs a second of audio and saves the second
/// password prompt the old fallback restart needed. The exit status is `installer`'s.
pub fn driver_install_script(pkg_path: &str) -> String {
    let pkg = shell_quote(pkg_path);
    format!(
        "/usr/bin/xattr -d com.apple.quarantine {pkg} 2>/dev/null; \
         /usr/sbin/installer -pkg {pkg} -target / || exit $?; \
         {RESTART_COREAUDIOD}; exit 0"
    )
}

/// The uninstall counterpart: remove the plug-in and bounce `coreaudiod`, in one prompt.
pub fn driver_uninstall_script(install_path: &str) -> String {
    let path = shell_quote(install_path);
    format!("/bin/rm -rf {path} || exit $?; {RESTART_COREAUDIOD}; exit 0")
}

/// A permission with a TCC row that `tccutil` can reset. Local Network has none: macOS offers
/// no reset for it, only the user's own switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TccService {
    ScreenRecording,
    Accessibility,
    /// System Audio Recording, which the Core Audio process tap (14.2+) needs.
    SystemAudio,
}

impl TccService {
    /// The name `tccutil` takes: the `kTCCService…` constant without its prefix.
    pub fn tccutil_name(self) -> &'static str {
        match self {
            TccService::ScreenRecording => "ScreenCapture",
            TccService::Accessibility => "Accessibility",
            TccService::SystemAudio => "AudioCapture",
        }
    }

    /// The full `kTCCService…` name, for the TCC preflight read.
    pub fn tcc_constant(self) -> &'static str {
        match self {
            TccService::ScreenRecording => "kTCCServiceScreenCapture",
            TccService::Accessibility => "kTCCServiceAccessibility",
            TccService::SystemAudio => "kTCCServiceAudioCapture",
        }
    }
}

/// TCC's own answer for this process (`TCCAccessPreflight`, private, read at runtime).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TccAnswer {
    Granted,
    /// A row is on record and it does not allow this process: switched off, or pinned to
    /// another build's signature.
    Denied,
    NotDetermined,
}

impl TccAnswer {
    /// `TCCAccessPreflight`'s return value: 0 allowed, 1 denied, anything else undecided.
    pub fn from_preflight(v: i32) -> Self {
        match v {
            0 => TccAnswer::Granted,
            1 => TccAnswer::Denied,
            _ => TccAnswer::NotDetermined,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResetState {
    /// The permission is usable: exactly what puts the green check in the permission modal
    /// (`state == "granted"`).
    pub available: bool,
    /// `None` where the private read is unavailable.
    pub tcc: Option<TccAnswer>,
    /// `owns_tcc_identity`: anything else is attributed by TCC to its parent (the terminal),
    /// so its read says nothing about the app's rows.
    pub owns_identity: bool,
    pub already_reset_this_launch: bool,
}

/// The reset rule. Available: nothing. Not available: reset every ScreenExtend row for the
/// service and everything ScreenExtend remembered about asking, whether or not it asked
/// before, at most once per permission per launch. Two guards: a process that does not own its
/// TCC identity resets nothing, and neither does one TCC itself reports as allowed (a grant
/// made while running that only needs a relaunch to show must not be wiped).
pub fn plan_tcc_reset(s: &ResetState) -> bool {
    s.owns_identity
        && !s.available
        && s.tcc != Some(TccAnswer::Granted)
        && !s.already_reset_this_launch
}

/// The bundle ids to reset: the running one first (whatever it is, it is this app), then every
/// id ScreenExtend has shipped under, without repeats.
pub fn reset_targets(running: Option<&str>) -> Vec<&str> {
    let mut ids: Vec<&str> = Vec::with_capacity(SCREENEXTEND_BUNDLE_IDS.len() + 1);
    if let Some(r) = running {
        ids.push(r);
    }
    for id in SCREENEXTEND_BUNDLE_IDS {
        if !ids.contains(id) {
            ids.push(id);
        }
    }
    ids
}

/// `tccutil`'s arguments for one row.
pub fn tccutil_reset_args(service: TccService, bundle_id: &str) -> [&str; 3] {
    ["reset", service.tccutil_name(), bundle_id]
}

/// Whether a failed `tccutil` run means "not allowed" rather than "nothing to reset". Neither
/// raises a prompt: one prompt at most, so a refusal is logged and left.
pub fn tccutil_refused(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    s.contains("not permitted") || s.contains("permission") || s.contains("authoriz")
}

/// The audio capture ladder reordered by TCC's System Audio Recording answer, which the Core
/// Audio process tap (`tap`) needs. Generic so it is tested on every host.
///
/// A tap without the grant starts cleanly and records digital silence, so it never falls through
/// to the next rung, and while undecided creating it raises the consent prompt over the live
/// stream. So the tap is a rung only when TCC says granted, or cannot be read (`None`, the old
/// behaviour): denied or undecided it is dropped, and ScreenCaptureKit (on the Screen Recording
/// grant the video already holds) carries the audio. The setup pass asks for the grant before a
/// stream. A ladder whose only rung is the tap is left alone: nothing else could play.
pub fn order_for_system_audio<T: PartialEq>(
    mut ladder: Vec<T>,
    tap: &T,
    system_audio: Option<TccAnswer>,
) -> Vec<T> {
    let Some(i) = ladder.iter().position(|b| b == tap) else {
        return ladder;
    };
    if ladder.len() == 1 {
        return ladder;
    }
    if matches!(
        system_audio,
        Some(TccAnswer::Denied) | Some(TccAnswer::NotDetermined)
    ) {
        ladder.remove(i);
    }
    ladder
}

/// Whether the setup pass may raise the System Audio Recording prompt now. macOS drops a
/// request made while another permission's alert is up, and the Accessibility request runs on
/// its own thread: wait until that thread has asked, its alert has had time to appear
/// (`since_ax_request`), and no alert has been seen for two consecutive polls.
pub fn system_audio_prompt_clear(
    ax_pending: bool,
    since_ax_request: Option<std::time::Duration>,
    quiet_polls: u32,
) -> bool {
    const AX_ALERT_APPEARS: std::time::Duration = std::time::Duration::from_secs(2);
    !ax_pending && since_ax_request.is_none_or(|d| d >= AX_ALERT_APPEARS) && quiet_polls >= 2
}

/// Whether a System Audio Recording request counts as asked: its callback arrived, or TCC now
/// has an answer on record. A request that timed out with nothing decided was not seen by the
/// user (dropped behind another alert), so it is left for the next pass.
pub fn system_audio_request_settled(callback: Option<bool>, after: Option<TccAnswer>) -> bool {
    callback.is_some() || matches!(after, Some(TccAnswer::Granted) | Some(TccAnswer::Denied))
}

/// Unanswered requests, across launches, after which the setup pass stops offering the prompt.
pub const MAX_SYSTEM_AUDIO_TIMEOUTS: u32 = 2;

/// Whether this request ends the asking: it settled, or it is the last of
/// [`MAX_SYSTEM_AUDIO_TIMEOUTS`] unanswered ones (`earlier_timeouts` persisted from previous
/// passes). A macOS whose `TCCAccessRequest` shows nothing would otherwise put the optional item
/// and a 60 s wait in front of every launch; with the asking ended the tap stays out of the
/// ladder and ScreenCaptureKit keeps carrying the audio.
pub fn system_audio_stop_asking(
    callback: Option<bool>,
    after: Option<TccAnswer>,
    earlier_timeouts: u32,
) -> bool {
    system_audio_request_settled(callback, after)
        || earlier_timeouts + 1 >= MAX_SYSTEM_AUDIO_TIMEOUTS
}

/// The macOS startup setup gate: what the one unelevated probe found missing, and how the one
/// pass fixes each item. The desktop UI words the keys and runs the steps
/// (`src/lib/startup-gate.ts`); the side effects stay behind the existing commands.
pub const GAP_SCREEN_RECORDING: &str = "screen_recording";
pub const GAP_LOCAL_NETWORK: &str = "local_network";
pub const GAP_ACCESSIBILITY: &str = "accessibility";
pub const GAP_AUDIO_DRIVER: &str = "audio_driver";
pub const GAP_SYSTEM_AUDIO: &str = "system_audio";

/// Install the audio driver (its one admin prompt).
pub const FIX_INSTALL: &str = "install";
/// Ask through `request_permission`: macOS shows its own prompt in place.
pub const FIX_PROMPT: &str = "prompt";
/// macOS will not ask again: the pass opens that permission's pane.
pub const FIX_PANE: &str = "pane";
/// Before macOS 11, asked once in this process already: a Retry clears the entry and restarts
/// the app, which asks again. Always the pass's last step.
pub const FIX_RETRY_RESTART: &str = "retryRestart";
/// Before macOS 11, the alert was answered: macOS gives a grant only to a fresh process.
pub const FIX_RELAUNCH: &str = "relaunch";

#[derive(serde::Serialize, serde::Deserialize, specta::Type, Clone, Debug, PartialEq, Eq)]
pub struct SetupGap {
    /// One of the `GAP_*` keys.
    pub key: String,
    /// Streaming works without it: the audio items and Accessibility.
    pub optional: bool,
    /// One of the `FIX_*` values.
    pub fix: String,
    /// The pass asks through the Retry path (`RETRY_PREFIX`), which may clear the TCC entry first.
    pub retry: bool,
    /// What the probe saw, for the details line.
    pub detail: String,
}

#[derive(
    serde::Serialize, serde::Deserialize, specta::Type, Clone, Debug, Default, PartialEq, Eq,
)]
pub struct SetupGapReport {
    /// `false` off macOS: there is no such gate there.
    pub supported: bool,
    pub gaps: Vec<SetupGap>,
    /// Screen Recording is on, but this process still runs on macOS's old answer: a relaunch
    /// picks it up.
    pub screen_recording_relaunch: bool,
    /// Things the probe left out, for the log.
    pub notes: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PermSeen {
    Granted,
    Denied,
    #[default]
    Unknown,
}

/// One permission row as the silent reads left it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PermObs {
    pub seen: PermSeen,
    /// The row's `relaunch_required`.
    pub relaunch: bool,
    /// A request was made under this identity before (the persisted marker).
    pub asked: bool,
    pub detail: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SetupObserved {
    pub screen_recording: PermObs,
    /// Positive evidence of a denial, live (`Silent::DefinitelyDenied`).
    pub screen_recording_definite: bool,
    /// `CGPreflightScreenCaptureAccess` exists (macOS 11+).
    pub screen_recording_preflight: bool,
    /// Before macOS 11: this process has already made its one capture request.
    pub screen_recording_asked_here: bool,
    /// Before macOS 11: macOS put its alert up for that request.
    pub screen_recording_alert_seen: bool,
    pub accessibility: PermObs,
    /// `None` where Local Network privacy does not exist.
    pub local_network: Option<PermObs>,
    /// No audio tier without the driver (`NeedsDriverInstall`).
    pub audio_driver_missing: bool,
    /// This build carries the driver package.
    pub audio_driver_package: bool,
    /// TCC's System Audio Recording answer, `None` where there is no process tap.
    pub system_audio: Option<TccAnswer>,
    /// The setup pass can raise the System Audio Recording prompt itself (`TCCAccessRequest`
    /// resolves, the process owns its TCC identity, and it has not asked before).
    pub system_audio_askable: bool,
}

fn gap(key: &str, optional: bool, fix: &str, retry: bool, detail: &str) -> SetupGap {
    SetupGap {
        key: key.to_string(),
        optional,
        fix: fix.to_string(),
        retry,
        detail: detail.to_string(),
    }
}

/// Every gap that applies, mandatory first. Only a definite `denied` row is a gap: `unknown` is
/// a read that could not conclude, and the stream reports a real refusal itself.
///
/// System Audio Recording, which audio being on by default makes the common case: a refusal on
/// record opens its pane; undecided, the pass raises its prompt (`TCCAccessRequest`) when it
/// still can, so the prompt never lands on a live stream. Undecided and no longer askable, it is
/// no gap: sessions take ScreenCaptureKit audio instead of a tap that would prompt.
pub fn setup_gaps(o: &SetupObserved) -> SetupGapReport {
    let mut gaps = Vec::new();
    let mut notes = Vec::new();
    let sr = &o.screen_recording;
    if sr.seen == PermSeen::Denied {
        // likely on already, but invisible to this process: the alert was answered before
        // macOS 11, or the grant cannot be confirmed (no other app's window to read)
        let relaunch_hint = if o.screen_recording_preflight {
            sr.relaunch && !o.screen_recording_definite
        } else {
            o.screen_recording_alert_seen
        };
        let (fix, retry) = if !o.screen_recording_preflight && !o.screen_recording_asked_here {
            // before macOS 11 the request is a capture, once per process, whatever the marker says
            (FIX_PROMPT, false)
        } else if relaunch_hint {
            (FIX_RELAUNCH, false)
        } else if o.screen_recording_preflight {
            (FIX_PROMPT, sr.asked)
        } else {
            (FIX_RETRY_RESTART, true)
        };
        gaps.push(gap(GAP_SCREEN_RECORDING, false, fix, retry, &sr.detail));
    }
    if let Some(ln) = &o.local_network {
        if ln.seen == PermSeen::Denied {
            // no reset exists for it: once asked, only the user's switch changes it
            let fix = if ln.asked { FIX_PANE } else { FIX_PROMPT };
            gaps.push(gap(GAP_LOCAL_NETWORK, false, fix, ln.asked, &ln.detail));
        }
    }
    let ax = &o.accessibility;
    if ax.seen == PermSeen::Denied {
        gaps.push(gap(
            GAP_ACCESSIBILITY,
            true,
            FIX_PROMPT,
            ax.asked,
            &ax.detail,
        ));
    }
    if o.audio_driver_missing {
        if o.audio_driver_package {
            gaps.push(gap(
                GAP_AUDIO_DRIVER,
                true,
                FIX_INSTALL,
                false,
                "No system audio tier on this Mac without the ScreenExtend Audio driver.",
            ));
        } else {
            notes.push(
                "the audio driver is not installed and this build does not carry its package"
                    .to_string(),
            );
        }
    }
    match o.system_audio {
        Some(TccAnswer::Denied) => gaps.push(gap(
            GAP_SYSTEM_AUDIO,
            true,
            FIX_PANE,
            false,
            "TCC reports System Audio Recording off for this copy of ScreenExtend.",
        )),
        Some(TccAnswer::NotDetermined) if o.system_audio_askable => gaps.push(gap(
            GAP_SYSTEM_AUDIO,
            true,
            FIX_PROMPT,
            false,
            "System Audio Recording has not been asked for yet; system audio is on by default.",
        )),
        _ => {}
    }
    let screen_recording_relaunch = sr.seen == PermSeen::Granted && sr.relaunch;
    SetupGapReport {
        supported: true,
        gaps,
        screen_recording_relaunch,
        notes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unavailable() -> ResetState {
        ResetState {
            owns_identity: true,
            ..Default::default()
        }
    }

    #[test]
    fn bundle_ids_are_unique_and_current_first() {
        assert_eq!(SCREENEXTEND_BUNDLE_IDS[0], "app.screenextend.desktop");
        for (i, a) in SCREENEXTEND_BUNDLE_IDS.iter().enumerate() {
            assert!(!SCREENEXTEND_BUNDLE_IDS[i + 1..].contains(a), "{a} twice");
        }
    }

    #[test]
    fn available_does_nothing() {
        let mut s = unavailable();
        s.available = true;
        for tcc in [
            None,
            Some(TccAnswer::Granted),
            Some(TccAnswer::Denied),
            Some(TccAnswer::NotDetermined),
        ] {
            s.tcc = tcc;
            assert!(!plan_tcc_reset(&s), "{tcc:?}");
        }
    }

    /// "Previously asked" is not an input any more: the request record is part of what gets
    /// reset, not a condition for it. Both cases go through the same state.
    #[test]
    fn unavailable_resets_whether_or_not_it_was_asked_before() {
        for tcc in [
            None,
            Some(TccAnswer::Denied),
            Some(TccAnswer::NotDetermined),
        ] {
            let mut s = unavailable();
            s.tcc = tcc;
            assert!(plan_tcc_reset(&s), "{tcc:?}");
        }
    }

    #[test]
    fn second_time_in_one_launch_does_not_reset() {
        let mut s = unavailable();
        assert!(plan_tcc_reset(&s));
        s.already_reset_this_launch = true;
        assert!(!plan_tcc_reset(&s));
    }

    #[test]
    fn tcc_reporting_a_grant_vetoes_the_reset() {
        let mut s = unavailable();
        s.tcc = Some(TccAnswer::Granted);
        assert!(!plan_tcc_reset(&s));
    }

    #[test]
    fn only_the_identity_owner_resets() {
        let mut s = unavailable();
        s.owns_identity = false;
        assert!(!plan_tcc_reset(&s));
    }

    #[test]
    fn targets_put_the_running_id_first_without_repeats() {
        assert_eq!(reset_targets(None), SCREENEXTEND_BUNDLE_IDS);
        assert_eq!(
            reset_targets(Some("app.screenextend.desktop")),
            SCREENEXTEND_BUNDLE_IDS
        );
        let t = reset_targets(Some("app.screenextend.desktop.dev"));
        assert_eq!(t[0], "app.screenextend.desktop.dev");
        assert_eq!(&t[1..], SCREENEXTEND_BUNDLE_IDS);
    }

    #[test]
    fn tccutil_arguments() {
        assert_eq!(
            tccutil_reset_args(TccService::ScreenRecording, "com.screen.extend"),
            ["reset", "ScreenCapture", "com.screen.extend"]
        );
        assert_eq!(
            tccutil_reset_args(TccService::Accessibility, "app.screenextend.desktop"),
            ["reset", "Accessibility", "app.screenextend.desktop"]
        );
        assert_eq!(
            tccutil_reset_args(TccService::SystemAudio, "app.screenextend.desktop"),
            ["reset", "AudioCapture", "app.screenextend.desktop"]
        );
        assert_eq!(
            TccService::SystemAudio.tcc_constant(),
            "kTCCServiceAudioCapture"
        );
    }

    #[test]
    fn preflight_values() {
        assert_eq!(TccAnswer::from_preflight(0), TccAnswer::Granted);
        assert_eq!(TccAnswer::from_preflight(1), TccAnswer::Denied);
        assert_eq!(TccAnswer::from_preflight(2), TccAnswer::NotDetermined);
        assert_eq!(TccAnswer::from_preflight(-1), TccAnswer::NotDetermined);
    }

    #[test]
    fn tccutil_refusal_is_told_apart() {
        assert!(tccutil_refused(
            "tccutil: Failed to reset ScreenCapture: Operation not permitted"
        ));
        assert!(!tccutil_refused(
            "tccutil: No such bundle identifier \"com.screen.extend\""
        ));
    }

    #[test]
    fn install_script_is_one_quoted_line() {
        let s = driver_install_script("/Applications/Screen Extend.app/Contents/Resources/x.pkg");
        assert_eq!(
            s,
            "/usr/bin/xattr -d com.apple.quarantine \
             '/Applications/Screen Extend.app/Contents/Resources/x.pkg' 2>/dev/null; \
             /usr/sbin/installer -pkg \
             '/Applications/Screen Extend.app/Contents/Resources/x.pkg' -target / || exit $?; \
             /bin/launchctl kickstart -k system/com.apple.audio.coreaudiod 2>/dev/null \
             || /usr/bin/killall coreaudiod 2>/dev/null; exit 0"
        );
        assert!(!s.contains('\n'));
        // a quote in the path cannot end the word
        let s = driver_install_script("/tmp/it's.pkg");
        assert!(s.contains("-pkg '/tmp/it'\\''s.pkg' -target /"), "{s}");
    }

    #[test]
    fn uninstall_script_is_one_quoted_line() {
        let s = driver_uninstall_script("/Library/Audio/Plug-Ins/HAL/ScreenExtendAudio.driver");
        assert_eq!(
            s,
            "/bin/rm -rf '/Library/Audio/Plug-Ins/HAL/ScreenExtendAudio.driver' || exit $?; \
             /bin/launchctl kickstart -k system/com.apple.audio.coreaudiod 2>/dev/null \
             || /usr/bin/killall coreaudiod 2>/dev/null; exit 0"
        );
        assert!(!s.contains('\n'));
    }

    /// Runs the scripts' control flow through a real `sh` with the commands stubbed, where a
    /// POSIX shell exists.
    #[test]
    fn install_script_exits_with_the_installers_status() {
        let Ok(probe) = std::process::Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .status()
        else {
            crate::test_support::skip_because(
                "install_script_exits_with_the_installers_status",
                "no POSIX shell on this host",
            );
            return;
        };
        assert!(probe.success());
        let run = |installer_status: i32| {
            let script = driver_install_script("/x y.pkg")
                .replace("/usr/bin/xattr", "true")
                .replace(
                    "/usr/sbin/installer",
                    &format!("exit_with {installer_status}"),
                )
                .replace("/bin/launchctl", "true")
                .replace("/usr/bin/killall", "true");
            std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("exit_with() {{ return $1; }}; {script}"))
                .status()
                .unwrap()
                .code()
        };
        assert_eq!(run(0), Some(0));
        assert_eq!(run(3), Some(3));
    }

    fn denied(asked: bool) -> PermObs {
        PermObs {
            seen: PermSeen::Denied,
            asked,
            ..Default::default()
        }
    }

    fn granted() -> PermObs {
        PermObs {
            seen: PermSeen::Granted,
            ..Default::default()
        }
    }

    /// A fully set-up Mac on macOS 11+ with Local Network privacy.
    fn ready() -> SetupObserved {
        SetupObserved {
            screen_recording: granted(),
            screen_recording_preflight: true,
            accessibility: granted(),
            local_network: Some(granted()),
            audio_driver_package: true,
            system_audio: Some(TccAnswer::Granted),
            ..Default::default()
        }
    }

    fn keys(r: &SetupGapReport) -> Vec<&str> {
        r.gaps.iter().map(|g| g.key.as_str()).collect()
    }

    fn only(r: &SetupGapReport) -> &SetupGap {
        assert_eq!(r.gaps.len(), 1, "{:?}", keys(r));
        &r.gaps[0]
    }

    #[test]
    fn a_ready_mac_has_no_gaps() {
        let r = setup_gaps(&ready());
        assert!(r.supported);
        assert!(r.gaps.is_empty());
        assert!(!r.screen_recording_relaunch);
        assert!(!SetupGapReport::default().supported);
    }

    #[test]
    fn each_gap_alone() {
        let mut o = ready();
        o.screen_recording = denied(false);
        let g = only(&setup_gaps(&o)).clone();
        assert_eq!(
            (g.key.as_str(), g.optional, g.fix.as_str(), g.retry),
            (GAP_SCREEN_RECORDING, false, FIX_PROMPT, false)
        );

        let mut o = ready();
        o.local_network = Some(denied(false));
        let g = only(&setup_gaps(&o)).clone();
        assert_eq!(
            (g.key.as_str(), g.optional, g.fix.as_str(), g.retry),
            (GAP_LOCAL_NETWORK, false, FIX_PROMPT, false)
        );

        let mut o = ready();
        o.accessibility = denied(false);
        let g = only(&setup_gaps(&o)).clone();
        assert_eq!(
            (g.key.as_str(), g.optional, g.fix.as_str(), g.retry),
            (GAP_ACCESSIBILITY, true, FIX_PROMPT, false)
        );

        let mut o = ready();
        o.audio_driver_missing = true;
        let g = only(&setup_gaps(&o)).clone();
        assert_eq!(
            (g.key.as_str(), g.optional, g.fix.as_str()),
            (GAP_AUDIO_DRIVER, true, FIX_INSTALL)
        );

        let mut o = ready();
        o.system_audio = Some(TccAnswer::Denied);
        let g = only(&setup_gaps(&o)).clone();
        assert_eq!(
            (g.key.as_str(), g.optional, g.fix.as_str()),
            (GAP_SYSTEM_AUDIO, true, FIX_PANE)
        );
    }

    #[test]
    fn everything_missing_lists_mandatory_first() {
        let mut o = ready();
        o.screen_recording = denied(true);
        o.local_network = Some(denied(true));
        o.accessibility = denied(true);
        o.audio_driver_missing = true;
        o.system_audio = Some(TccAnswer::Denied);
        let r = setup_gaps(&o);
        assert_eq!(
            keys(&r),
            [
                GAP_SCREEN_RECORDING,
                GAP_LOCAL_NETWORK,
                GAP_ACCESSIBILITY,
                GAP_AUDIO_DRIVER,
                GAP_SYSTEM_AUDIO
            ]
        );
        assert!(r.gaps[..2].iter().all(|g| !g.optional));
        assert!(r.gaps[2..].iter().all(|g| g.optional));
    }

    #[test]
    fn unknown_is_never_a_gap() {
        let mut o = ready();
        o.screen_recording.seen = PermSeen::Unknown;
        o.accessibility.seen = PermSeen::Unknown;
        o.local_network = Some(PermObs::default());
        assert!(setup_gaps(&o).gaps.is_empty());
    }

    #[test]
    fn an_earlier_request_moves_the_pass_to_the_retry_path() {
        let mut o = ready();
        o.screen_recording = denied(true);
        o.accessibility = denied(true);
        let r = setup_gaps(&o);
        assert!(r.gaps.iter().all(|g| g.retry && g.fix == FIX_PROMPT));
    }

    #[test]
    fn screen_recording_that_only_needs_a_relaunch_relaunches() {
        let mut o = ready();
        o.screen_recording = denied(true);
        o.screen_recording.relaunch = true;
        assert_eq!(only(&setup_gaps(&o)).fix, FIX_RELAUNCH);
        // a live denial: a relaunch would see the same thing, so ask again
        o.screen_recording_definite = true;
        let g = only(&setup_gaps(&o)).clone();
        assert_eq!((g.fix.as_str(), g.retry), (FIX_PROMPT, true));
    }

    #[test]
    fn before_macos_11_one_capture_per_process_then_restart() {
        let mut o = ready();
        o.screen_recording_preflight = false;
        o.screen_recording = denied(true);
        let g = only(&setup_gaps(&o)).clone();
        assert_eq!(
            (g.fix.as_str(), g.retry),
            (FIX_PROMPT, false),
            "first ask in this process"
        );
        o.screen_recording_asked_here = true;
        o.screen_recording_alert_seen = true;
        assert_eq!(only(&setup_gaps(&o)).fix, FIX_RELAUNCH, "alert answered");
        o.screen_recording_alert_seen = false;
        let g = only(&setup_gaps(&o)).clone();
        assert_eq!(
            (g.fix.as_str(), g.retry),
            (FIX_RETRY_RESTART, true),
            "answer already on record"
        );
    }

    #[test]
    fn local_network_only_where_it_exists_and_a_pane_once_asked() {
        let mut o = ready();
        o.local_network = None;
        assert!(setup_gaps(&o).gaps.is_empty());
        o.local_network = Some(denied(true));
        let g = only(&setup_gaps(&o)).clone();
        assert_eq!(
            (g.fix.as_str(), g.retry, g.optional),
            (FIX_PANE, true, false)
        );
    }

    #[test]
    fn the_driver_gap_needs_a_package_to_install() {
        let mut o = ready();
        o.audio_driver_missing = true;
        o.audio_driver_package = false;
        let r = setup_gaps(&o);
        assert!(r.gaps.is_empty());
        assert_eq!(r.notes.len(), 1);
    }

    #[test]
    fn system_audio_on_a_refusal_on_record_or_while_it_can_still_be_asked() {
        for (answer, askable, fix) in [
            (None, false, None),
            (None, true, None),
            (Some(TccAnswer::Granted), false, None),
            (Some(TccAnswer::Granted), true, None),
            (Some(TccAnswer::NotDetermined), false, None),
            (Some(TccAnswer::NotDetermined), true, Some(FIX_PROMPT)),
            (Some(TccAnswer::Denied), false, Some(FIX_PANE)),
            (Some(TccAnswer::Denied), true, Some(FIX_PANE)),
        ] {
            let mut o = ready();
            o.system_audio = answer;
            o.system_audio_askable = askable;
            let r = setup_gaps(&o);
            let got = r.gaps.first().map(|g| g.fix.as_str());
            assert_eq!(got, fix, "{answer:?} askable={askable}");
            if let Some(g) = r.gaps.first() {
                assert_eq!((g.key.as_str(), g.optional), (GAP_SYSTEM_AUDIO, true));
            }
        }
    }

    #[test]
    fn the_tap_goes_first_only_with_the_grant_or_no_answer() {
        let ladder = || vec!["tap", "sck", "driver"];
        assert_eq!(
            order_for_system_audio(ladder(), &"tap", Some(TccAnswer::Granted)),
            ["tap", "sck", "driver"]
        );
        assert_eq!(
            order_for_system_audio(ladder(), &"tap", None),
            ["tap", "sck", "driver"]
        );
        // undecided: the tap would prompt over the stream (and record silence), so it is no rung
        assert_eq!(
            order_for_system_audio(ladder(), &"tap", Some(TccAnswer::NotDetermined)),
            ["sck", "driver"]
        );
        // denied: the tap would only ever record silence
        assert_eq!(
            order_for_system_audio(ladder(), &"tap", Some(TccAnswer::Denied)),
            ["sck", "driver"]
        );
    }

    #[test]
    fn the_system_audio_prompt_waits_for_the_accessibility_alert() {
        use std::time::Duration;
        let s = |n| Some(Duration::from_millis(n));
        // the AX thread has not asked yet
        assert!(!system_audio_prompt_clear(true, None, 10));
        // it asked a moment ago: its alert may not be on screen yet
        assert!(!system_audio_prompt_clear(false, s(500), 10));
        // an alert was seen on the last poll
        assert!(!system_audio_prompt_clear(false, s(5000), 1));
        assert!(system_audio_prompt_clear(false, s(5000), 2));
        // no AX request this launch
        assert!(system_audio_prompt_clear(false, None, 2));
        assert!(!system_audio_prompt_clear(false, None, 0));
    }

    #[test]
    fn a_system_audio_request_counts_as_asked_only_once_answered() {
        assert!(system_audio_request_settled(Some(false), None));
        assert!(system_audio_request_settled(
            Some(true),
            Some(TccAnswer::Granted)
        ));
        assert!(system_audio_request_settled(None, Some(TccAnswer::Denied)));
        assert!(system_audio_request_settled(None, Some(TccAnswer::Granted)));
        // timed out with nothing on record: dropped, so the next pass asks again
        assert!(!system_audio_request_settled(
            None,
            Some(TccAnswer::NotDetermined)
        ));
        assert!(!system_audio_request_settled(None, None));
    }

    #[test]
    fn a_prompt_that_never_answers_is_offered_twice_then_dropped() {
        // the first unanswered request leaves the item for the next launch
        assert!(!system_audio_stop_asking(
            None,
            Some(TccAnswer::NotDetermined),
            0
        ));
        assert!(!system_audio_stop_asking(None, None, 0));
        // the second one ends it, whatever TCC still says
        assert!(system_audio_stop_asking(
            None,
            Some(TccAnswer::NotDetermined),
            1
        ));
        assert!(system_audio_stop_asking(None, None, 5));
        // an answer ends it at once
        assert!(system_audio_stop_asking(Some(false), None, 0));
        assert!(system_audio_stop_asking(None, Some(TccAnswer::Denied), 0));
    }

    #[test]
    fn a_ladder_without_a_tap_or_with_only_the_tap_is_left_alone() {
        for answer in [
            None,
            Some(TccAnswer::Granted),
            Some(TccAnswer::Denied),
            Some(TccAnswer::NotDetermined),
        ] {
            assert_eq!(
                order_for_system_audio(vec!["sck", "driver"], &"tap", answer),
                ["sck", "driver"]
            );
            assert_eq!(
                order_for_system_audio(vec!["tap"], &"tap", answer),
                ["tap"],
                "{answer:?}: nothing to fall back to, so the tap stays"
            );
        }
    }

    #[test]
    fn the_relaunch_flag_is_a_grant_on_a_stale_cache() {
        let mut o = ready();
        o.screen_recording.relaunch = true;
        assert!(setup_gaps(&o).screen_recording_relaunch);
        o.screen_recording = denied(true);
        o.screen_recording.relaunch = true;
        assert!(!setup_gaps(&o).screen_recording_relaunch);
    }
}
