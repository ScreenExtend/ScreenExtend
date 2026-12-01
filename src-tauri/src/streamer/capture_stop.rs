//! A capture the OS ended without being asked, from any backend, and what to do about it.
//!
//! Every backend reports the same thing here: which stream stopped and the raw signal it got
//! (an SCK error domain and code, a CGDisplayStream `Stopped`, a start that was refused). One
//! policy, [`StopPolicy`], decides, so a stop is understood the same way whatever API or OS
//! release produced it, instead of one code meaning something on one Mac and nothing on another.
//!
//! The decision, per stream:
//! - the system says the person stopped it (SCK -3817, `userDidStopStream:`) → `UserStopped`;
//! - Screen Recording is withdrawn (SCK -3801, or a definite denial read now) → `Revoked`;
//! - the display it captured is gone → `Transient` (the session's display path owns that);
//! - anything else, -3821 and codes nobody has seen yet included → restart that stream once.
//!   Stopped again unasked within [`ESCALATE_WINDOW`], or the restart refused, and the stream
//!   cannot be had back: its sessions end (a kick), and the device keeps its settings and
//!   approval, because nobody said the person did it. Only the system's own word (-3817,
//!   `userDidStopStream:`) removes a device. A restart that keeps running (replayd restarting, a
//!   wake) was transient, and the next stop gets its own restart.
//!
//! That is the rule for a session's screen stream: a user stop removes that one device. The
//! shared system-audio stream belongs to no device, so any stop of it, the menu-bar Stop
//! included, only brings it back while some session wants audio ([`audio_after_stop`]).
//!
//! Measured on an M1, macOS 26.7.1, 2026-11-30 (`~/stopprobe`): the purple menu-bar indicator's
//! Stop ended *one* stream, the screen stream, with `SCStreamErrorDomain` -3817 "The user
//! stopped the stream"; the 2x2 audio stream kept running and kept the indicator up until it was
//! stopped on its own (-3817 again). `userDidStopStream:` never fired. Our own `stopCapture`
//! afterwards answered -3808 (already stopped), which is expected and harmless.
//!
//! Windows has no counterpart: nothing in the OS lets a person end another app's
//! Windows.Graphics.Capture session (`GraphicsCaptureItem.Closed` is the display going away,
//! which the pipeline already treats as that), and the Core Audio process tap has no stop
//! control and reports nothing when its permission goes.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::sync::OnceLock;

/// `SCStreamErrorDomain`. Compared as a string: the constant is a 12.3+ symbol, and naming
/// `SCStreamError` at link time is what stops a binary loading on an older Mac.
pub const SC_STREAM_ERROR_DOMAIN: &str = "com.apple.ScreenCaptureKit.SCStreamErrorDomain";
/// `SCStreamErrorUserDeclined`: Screen Recording is not (or no longer) granted.
pub const SC_STREAM_ERROR_USER_DECLINED: i64 = -3801;
/// `SCStreamErrorAttemptToStopStreamState`: our stop found the stream already stopped.
pub const SC_STREAM_ERROR_ALREADY_STOPPED: i64 = -3808;
/// `SCStreamErrorUserStopped`: the person stopped the stream from the system's own controls.
pub const SC_STREAM_ERROR_USER_STOPPED: i64 = -3817;
/// `SCStreamErrorSystemStoppedStream` (macOS 15 SDK): the system ended it, no person named.
pub const SC_STREAM_ERROR_SYSTEM_STOPPED: i64 = -3821;

/// A stream stopped again unasked this soon after its automatic restart was not a hiccup.
pub const ESCALATE_WINDOW_MS: u64 = 10_000;
pub const ESCALATE_WINDOW: std::time::Duration =
    std::time::Duration::from_millis(ESCALATE_WINDOW_MS);
/// How long to let the system settle before the one automatic restart.
pub const RESTART_DELAY: std::time::Duration = std::time::Duration::from_millis(750);

/// What a backend saw. Raw, so the policy is the only place it is interpreted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopSignal {
    /// `stream:didStopWithError:`. `sck_domain` is false for any other domain.
    SckError { sck_domain: bool, code: i64 },
    /// `stream:didStopWithError:` with a nil error (seen on 14.7 with no user action).
    SckNilError,
    /// `userDidStopStream:` (answered as a user stop by WebRTC from 14.4).
    SckUserDidStop,
    /// A CGDisplayStream `Stopped` this process did not ask for. That API carries no reason.
    CgdsStopped,
    /// Starting the stream again was refused. `sck_domain`/`code` as for `SckError`.
    StartRefused { sck_domain: bool, code: i64 },
}

impl StopSignal {
    /// From an NSError's domain and code.
    pub fn sck(domain: Option<&str>, code: i64) -> Self {
        match domain {
            None => StopSignal::SckNilError,
            Some(d) => StopSignal::SckError {
                sck_domain: d == SC_STREAM_ERROR_DOMAIN,
                code,
            },
        }
    }

    pub fn start_refused(domain: Option<&str>, code: i64) -> Self {
        StopSignal::StartRefused {
            sck_domain: domain == Some(SC_STREAM_ERROR_DOMAIN),
            code,
        }
    }

    fn sck_code(self) -> Option<i64> {
        match self {
            StopSignal::SckError {
                sck_domain: true,
                code,
            }
            | StopSignal::StartRefused {
                sck_domain: true,
                code,
            } => Some(code),
            _ => None,
        }
    }
}

/// What the host can read about the stream's surroundings when the stop is handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopContext {
    /// The display the stream captured still exists. Always true for the audio stream, which
    /// rides whichever display there is.
    pub display_present: bool,
    /// Screen Recording reads as definitely denied right now.
    pub permission_denied: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopDecision {
    /// The system says the person stopped it: the device goes, as with the remove button.
    UserStopped,
    /// The stream could not be had back (stopped again right after its one restart, or the
    /// restart refused), with nobody named: end the sessions, keep the device.
    EndSessions,
    /// Screen Recording went: end the session and send the person to the permission.
    Revoked,
    /// Start this stream again, once, after [`RESTART_DELAY`].
    Restart,
    /// Not ours to act on (a display that went away, a refused start for another reason).
    Transient,
}

/// The decision for one stream, carrying what it needs to remember: when it was last restarted
/// automatically. Pure, with the clock passed in, so the whole table is testable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StopPolicy {
    restarted_at_ms: Option<u64>,
}

impl StopPolicy {
    pub fn on_stop(&mut self, signal: StopSignal, ctx: StopContext, now_ms: u64) -> StopDecision {
        let code = signal.sck_code();
        if signal == StopSignal::SckUserDidStop || code == Some(SC_STREAM_ERROR_USER_STOPPED) {
            return StopDecision::UserStopped;
        }
        if code == Some(SC_STREAM_ERROR_USER_DECLINED) || ctx.permission_denied {
            return StopDecision::Revoked;
        }
        let recently_restarted = self
            .restarted_at_ms
            .is_some_and(|at| now_ms.saturating_sub(at) <= ESCALATE_WINDOW_MS);
        if let StopSignal::StartRefused { .. } = signal {
            // a restart refused for a user or permission reason returned above; any other
            // refusal of our own restart means the stream cannot be had back
            return if recently_restarted {
                self.restarted_at_ms = None;
                StopDecision::EndSessions
            } else {
                StopDecision::Transient
            };
        }
        if !ctx.display_present {
            return StopDecision::Transient;
        }
        if recently_restarted {
            self.restarted_at_ms = None;
            return StopDecision::EndSessions;
        }
        self.restarted_at_ms = Some(now_ms);
        StopDecision::Restart
    }
}

/// Whether any session other than the removed device's still wants system audio, given each
/// remaining session's device token and whether audio is on for it. With none, the shared audio
/// capture is stopped in the same handling, so its indicator goes with the last screen stream.
pub fn audio_still_needed<'a>(
    removed_token: &str,
    remaining: impl IntoIterator<Item = (&'a str, bool)>,
) -> bool {
    remaining
        .into_iter()
        .any(|(token, audio)| audio && token != removed_token)
}

/// What follows a stop of the shared system-audio stream, for whatever reason, the menu-bar
/// Stop included. macOS lists it as its own entry (M1, 26.7.1: one entry per `SCStream`), but it
/// belongs to no device, so stopping it never ends or removes one: while any session has audio
/// on it comes straight back, and only with none does it stay stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioAfterStop {
    Restart { sessions: usize },
    StayStopped,
}

/// [`AudioAfterStop`] given how many live sessions have system audio on.
pub fn audio_after_stop(audio_sessions: usize) -> AudioAfterStop {
    if audio_sessions == 0 {
        AudioAfterStop::StayStopped
    } else {
        AudioAfterStop::Restart {
            sessions: audio_sessions,
        }
    }
}

/// Which stream the OS stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopSource {
    /// A session's screen stream, on this CoreGraphics display.
    Display(u32),
    /// The shared system-audio stream, on any unasked stop. Its worker restarts it; the host
    /// only counts who wants it ([`audio_after_stop`]) and releases it when nobody does.
    SharedAudio,
}

/// A stream ended by the OS, as a backend saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureStop {
    pub source: StopSource,
    pub signal: StopSignal,
    /// Which API reported it, for the log.
    pub backend: &'static str,
}

/// Only a handful can ever be in flight (one per stream); a full queue drops the extra.
const QUEUE_CAP: usize = 64;

type Queue = (
    crossbeam_channel::Sender<CaptureStop>,
    crossbeam_channel::Receiver<CaptureStop>,
);

fn queue() -> &'static Queue {
    static Q: OnceLock<Queue> = OnceLock::new();
    Q.get_or_init(|| crossbeam_channel::bounded(QUEUE_CAP))
}

/// Post a stop from a capture callback. Never blocks: a bounded array channel's `try_send` takes
/// no lock and does not allocate.
pub fn post(stop: CaptureStop) {
    let _ = queue().0.try_send(stop);
}

/// Wait for the next stop. Only the host's stop handler calls this.
pub fn recv() -> Option<CaptureStop> {
    queue().1.recv().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE: StopContext = StopContext {
        display_present: true,
        permission_denied: false,
    };
    const GONE: StopContext = StopContext {
        display_present: false,
        permission_denied: false,
    };
    const DENIED: StopContext = StopContext {
        display_present: true,
        permission_denied: true,
    };
    const USER: StopDecision = StopDecision::UserStopped;
    const ESCALATED: StopDecision = StopDecision::EndSessions;

    fn sck(code: i64) -> StopSignal {
        StopSignal::sck(Some(SC_STREAM_ERROR_DOMAIN), code)
    }

    #[test]
    fn the_menu_bar_stop_is_the_user_at_once() {
        // macOS 26.7.1, M1: -3817 on the stream the Stop was for
        for ctx in [LIVE, GONE] {
            assert_eq!(StopPolicy::default().on_stop(sck(-3817), ctx, 0), USER);
        }
        assert_eq!(
            StopPolicy::default().on_stop(StopSignal::SckUserDidStop, LIVE, 0),
            USER
        );
    }

    #[test]
    fn a_withdrawn_grant_is_a_revocation() {
        assert_eq!(
            StopPolicy::default().on_stop(sck(-3801), LIVE, 0),
            StopDecision::Revoked
        );
        // whatever the signal, a definite denial read now explains it
        for s in [sck(-3821), StopSignal::CgdsStopped, StopSignal::SckNilError] {
            assert_eq!(
                StopPolicy::default().on_stop(s, DENIED, 0),
                StopDecision::Revoked
            );
        }
    }

    #[test]
    fn a_display_that_went_away_is_transient() {
        for s in [
            sck(-3815),
            sck(-3821),
            StopSignal::CgdsStopped,
            StopSignal::SckNilError,
        ] {
            assert_eq!(
                StopPolicy::default().on_stop(s, GONE, 0),
                StopDecision::Transient
            );
        }
    }

    #[test]
    fn anything_unexplained_is_restarted_once_then_escalated() {
        let unexplained = [
            sck(-3821),
            sck(-3805),
            sck(-3999), // a code no SDK has yet
            StopSignal::sck(Some("NSOSStatusErrorDomain"), -3817),
            StopSignal::SckNilError,
            StopSignal::CgdsStopped,
        ];
        for s in unexplained {
            let mut p = StopPolicy::default();
            assert_eq!(p.on_stop(s, LIVE, 1_000), StopDecision::Restart, "{s:?}");
            // the restarted stream stopped again unasked inside the window: it cannot be had
            // back, and nobody said the person did it, so the sessions end and the device stays
            assert_eq!(
                p.on_stop(s, LIVE, 1_000 + ESCALATE_WINDOW_MS),
                ESCALATED,
                "{s:?}"
            );
        }
    }

    #[test]
    fn a_restart_that_held_leaves_the_next_stop_its_own_restart() {
        let mut p = StopPolicy::default();
        assert_eq!(p.on_stop(sck(-3821), LIVE, 0), StopDecision::Restart);
        // replayd came back and the stream ran past the window
        let later = ESCALATE_WINDOW_MS + 1;
        assert_eq!(p.on_stop(sck(-3821), LIVE, later), StopDecision::Restart);
        assert_eq!(p.on_stop(sck(-3821), LIVE, later + 500), ESCALATED);
    }

    #[test]
    fn a_refused_restart_escalates_by_its_reason() {
        let mut p = StopPolicy::default();
        assert_eq!(p.on_stop(sck(-3821), LIVE, 0), StopDecision::Restart);
        let (mut q1, mut q2) = (p, p);
        let refused = StopSignal::start_refused(Some(SC_STREAM_ERROR_DOMAIN), -3817);
        assert_eq!(q1.on_stop(refused, LIVE, 800), USER);
        let declined = StopSignal::start_refused(Some(SC_STREAM_ERROR_DOMAIN), -3801);
        assert_eq!(q2.on_stop(declined, LIVE, 800), StopDecision::Revoked);
        // refused for another reason right after our restart: it cannot be had back, and that
        // ends the sessions without removing anyone
        let other = StopSignal::start_refused(Some(SC_STREAM_ERROR_DOMAIN), -3802);
        assert_eq!(p.on_stop(other, LIVE, 800), ESCALATED);
    }

    #[test]
    fn a_refused_start_with_no_restart_of_ours_is_left_alone() {
        let other = StopSignal::start_refused(Some(SC_STREAM_ERROR_DOMAIN), -3802);
        assert_eq!(
            StopPolicy::default().on_stop(other, LIVE, 0),
            StopDecision::Transient
        );
        let nil = StopSignal::start_refused(None, 0);
        assert_eq!(
            StopPolicy::default().on_stop(nil, LIVE, 0),
            StopDecision::Transient
        );
    }

    #[test]
    fn escalation_is_spent_once_it_fires() {
        let mut p = StopPolicy::default();
        assert_eq!(
            p.on_stop(StopSignal::CgdsStopped, LIVE, 0),
            StopDecision::Restart
        );
        assert_eq!(p.on_stop(StopSignal::CgdsStopped, LIVE, 10), ESCALATED);
        assert_eq!(p, StopPolicy::default());
    }

    #[test]
    fn audio_stops_with_the_last_session_that_wants_it() {
        // one device, removed: nothing else wants audio, so the capture stops now
        assert!(!audio_still_needed("a", [("a", true), ("a", true)]));
        assert!(!audio_still_needed("a", []));
        // another device with audio on keeps it
        assert!(audio_still_needed("a", [("a", true), ("b", true)]));
        // another device with audio off does not
        assert!(!audio_still_needed("a", [("a", true), ("b", false)]));
    }

    #[test]
    fn an_audio_stop_never_ends_a_device_and_restarts_while_anyone_wants_audio() {
        assert_eq!(audio_after_stop(0), AudioAfterStop::StayStopped);
        assert_eq!(audio_after_stop(1), AudioAfterStop::Restart { sessions: 1 });
        assert_eq!(audio_after_stop(3), AudioAfterStop::Restart { sessions: 3 });
    }

    #[test]
    fn the_queue_delivers_in_order() {
        let a = CaptureStop {
            source: StopSource::Display(7),
            signal: sck(-3817),
            backend: "test",
        };
        let b = CaptureStop {
            source: StopSource::SharedAudio,
            signal: StopSignal::CgdsStopped,
            backend: "test",
        };
        post(a);
        post(b);
        assert_eq!(recv(), Some(a));
        assert_eq!(recv(), Some(b));
    }
}
