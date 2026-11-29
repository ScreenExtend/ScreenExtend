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
}
