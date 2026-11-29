//! Mouse button bookkeeping shared by the backends: what a `POINTER_DOWN`/`UP` word means, the
//! guard against a late move restating it, and the click shape macOS wants. Pure, so it is tested
//! on every host whichever backend this build injects with.

use std::time::Duration;

use super::protocol::{btn, Phase};

/// The five mouse buttons of the pointer button word. `btn::ERASER` is a pen flag, not a button.
pub const MOUSE_BUTTONS: u16 =
    btn::PRIMARY | btn::SECONDARY | btn::AUXILIARY | btn::BACK | btn::FORWARD;

/// How long after a `POINTER_DOWN`/`UP`/`CANCEL` a restated button word on a move-type frame may
/// not press the first button or release the last one.
///
/// Moves ride the unordered fast channel and Down/Up the reliable one, and the two arrive on
/// different transport tasks, so a move the client sent *before* its Up can be injected *after*
/// it. 250 ms is far past any reorder and far short of anything a person does on purpose.
pub const RESTATE_GUARD: Duration = Duration::from_millis(250);

/// Pointer Events guarantee that the first button pressed fires `pointerdown` and the last one
/// released fires `pointerup`; only a *chorded* change (a second button while one is held) is a
/// `pointermove`. So a move-type frame whose word crosses zero is restating a state that a
/// `POINTER_DOWN`/`UP` owns. Just after one of those it is a late frame from the other side of
/// it, and honouring it re-presses a button the user released, or releases one mid-drag.
/// Outside the guard it is honoured, which is what recovers a press or a release the page
/// never saw (a drag entering the stage with a button already down).
pub fn restated_buttons(current: u16, restated: u16, since_authoritative: Option<Duration>) -> u16 {
    let crosses = (current & MOUSE_BUTTONS == 0) != (restated & MOUSE_BUTTONS == 0);
    if crosses && since_authoritative.is_some_and(|d| d < RESTATE_GUARD) {
        current
    } else {
        restated
    }
}

/// The word a mouse `POINTER_DOWN`/`UP` leaves behind.
///
/// `pointerup` means the last button came up, so an Up still holding one is still a full
/// release. A Down is taken as sent: the current page builds its word from `button` as well as
/// `buttons`, so a touchpad tap whose `buttons` read 0 arrives already naming its button. A Down
/// with no button bit can only come from an older page (the relay serves one), and the wire does
/// not say which button it was: a two-finger tap (secondary) looks exactly like a one-finger one.
/// Guessing primary turns that right-click into a left-click, so nothing is pressed, as before.
pub fn transition_word(phase: Phase, word: u16) -> u16 {
    match phase {
        Phase::Up | Phase::Cancel => word & !MOUSE_BUTTONS,
        _ => word,
    }
}

/// Shortest press macOS is handed. A down and up posted in the same instant (a touchpad tap,
/// which the client's OS reports as press and release in one report) reaches some apps as no
/// click at all, while a physical click, held for tens of milliseconds, always works. Two 60 Hz
/// frames, so anything sampling button state once a frame sees the press at least once.
pub const MIN_CLICK_HOLD_NS: u64 = 34_000_000;

/// How long a release must wait so the press it ends lasted [`MIN_CLICK_HOLD_NS`]: the longer of
/// how long the user held it (the client stamps of the down and the up, when both carry one)
/// and how long it has already been down on the host. A real click that reaches the host late,
/// its down and up injected back to back out of a backlog, is not held again.
pub fn hold_remaining_ns(
    pressed_ns: u64,
    now_ns: u64,
    down_client_ns: u64,
    up_client_ns: u64,
) -> u64 {
    let on_host = now_ns.saturating_sub(pressed_ns);
    let by_user = if down_client_ns != 0 && up_client_ns != 0 {
        up_client_ns.saturating_sub(down_client_ns)
    } else {
        0
    };
    MIN_CLICK_HOLD_NS.saturating_sub(on_host.max(by_user))
}

/// The default double-click interval, for when the system's cannot be read.
pub const DEFAULT_DOUBLE_CLICK_NS: u64 = 500_000_000;

/// How far apart, in points, two presses may land and still count as one multi-click.
pub const MULTI_CLICK_SLOP: f64 = 4.0;

/// The click count a press carries (`kCGMouseEventClickState`): 1, or one more than the
/// previous press of the same button when it came within the double-click interval and nearly
/// the same place. A synthetic event whose count is left at 0 is not a click to much of AppKit,
/// and with no count there is no double-click at all.
#[derive(Debug, Clone)]
pub struct ClickCounter {
    interval_ns: u64,
    last: Option<LastPress>,
}

#[derive(Debug, Clone, Copy)]
struct LastPress {
    button: u32,
    at_ns: u64,
    x: f64,
    y: f64,
    count: i64,
}

impl ClickCounter {
    pub fn new(interval_ns: u64) -> Self {
        Self {
            interval_ns: interval_ns.clamp(100_000_000, 5_000_000_000),
            last: None,
        }
    }

    pub fn press(&mut self, button: u32, at_ns: u64, x: f64, y: f64) -> i64 {
        let count = match self.last {
            Some(l)
                if l.button == button
                    && at_ns.saturating_sub(l.at_ns) <= self.interval_ns
                    && (x - l.x).abs() <= MULTI_CLICK_SLOP
                    && (y - l.y).abs() <= MULTI_CLICK_SLOP =>
            {
                l.count + 1
            }
            _ => 1,
        };
        self.last = Some(LastPress {
            button,
            at_ns,
            x,
            y,
            count,
        });
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_restatement_cannot_undo_a_press_or_a_release() {
        let just = Some(Duration::from_millis(2));
        let long_ago = Some(Duration::from_secs(5));
        let p = btn::PRIMARY;
        let s = btn::SECONDARY;

        // end of a drag: Up injected, then the stroke's last batch (still PRIMARY) arrives
        assert_eq!(restated_buttons(0, p, just), 0);
        // start of a drag: Down injected, then the hover move sent before it arrives
        assert_eq!(restated_buttons(p, 0, just), p);
        // a chord is a move by definition, and it is honoured
        assert_eq!(restated_buttons(p, p | s, just), p | s);
        assert_eq!(restated_buttons(p | s, p, just), p);
        // nothing changes: nothing to guard
        assert_eq!(restated_buttons(p, p, just), p);
        // long after the last Down/Up the word is honoured, which is what recovers a release
        // the page never saw
        assert_eq!(restated_buttons(p, 0, long_ago), 0);
        assert_eq!(restated_buttons(0, p, long_ago), p);
        // no Down/Up yet this session: honoured
        assert_eq!(restated_buttons(0, p, None), p);
        // the eraser bit is not a mouse button and does not count as one held
        assert_eq!(restated_buttons(0, btn::ERASER, just), btn::ERASER);
    }

    #[test]
    fn a_down_presses_what_it_names_and_an_up_always_releases() {
        // an older page's down with no button bit: which button is unknown, so none is guessed
        assert_eq!(transition_word(Phase::Down, 0), 0);
        assert_eq!(transition_word(Phase::Down, btn::PRIMARY), btn::PRIMARY);
        // a real right-button down is left alone
        assert_eq!(transition_word(Phase::Down, btn::SECONDARY), btn::SECONDARY);
        // an up still holding its button releases it anyway
        assert_eq!(transition_word(Phase::Up, btn::PRIMARY), 0);
        assert_eq!(
            transition_word(Phase::Cancel, btn::PRIMARY | btn::SECONDARY),
            0
        );
        // moves are restatements and go through the guard instead
        assert_eq!(transition_word(Phase::Move, 0), 0);
        assert_eq!(transition_word(Phase::Move, btn::PRIMARY), btn::PRIMARY);
        // the pen's eraser flag is not a button and survives both
        assert_eq!(
            transition_word(Phase::Up, btn::ERASER | btn::PRIMARY),
            btn::ERASER
        );
    }

    #[test]
    fn a_tap_is_held_long_enough_and_a_real_click_is_not_delayed() {
        let ms = 1_000_000;
        // down and up in the same instant: the up waits the whole hold
        assert_eq!(hold_remaining_ns(10 * ms, 10 * ms, 0, 0), MIN_CLICK_HOLD_NS);
        assert_eq!(
            hold_remaining_ns(10 * ms, 14 * ms, 0, 0),
            MIN_CLICK_HOLD_NS - 4 * ms
        );
        // a physical click held 90 ms on the host goes straight through
        assert_eq!(hold_remaining_ns(10 * ms, 100 * ms, 0, 0), 0);
        // a clock that reads earlier than the press never wraps into a long hold
        assert_eq!(hold_remaining_ns(10 * ms, 5 * ms, 0, 0), MIN_CLICK_HOLD_NS);
        // a 90 ms click the user made, injected back to back out of a backlog: not held again
        assert_eq!(hold_remaining_ns(10 * ms, 10 * ms, 500 * ms, 590 * ms), 0);
        // a tap the user made: its stamps are together, so the host hold applies
        assert_eq!(
            hold_remaining_ns(10 * ms, 10 * ms, 500 * ms, 501 * ms),
            MIN_CLICK_HOLD_NS - ms
        );
        // stamps out of order never extend the hold
        assert_eq!(
            hold_remaining_ns(10 * ms, 10 * ms, 501 * ms, 500 * ms),
            MIN_CLICK_HOLD_NS
        );
    }

    #[test]
    fn presses_count_up_into_double_and_triple_clicks() {
        let ms = 1_000_000;
        let mut c = ClickCounter::new(DEFAULT_DOUBLE_CLICK_NS);
        assert_eq!(c.press(0, 0, 100.0, 100.0), 1);
        assert_eq!(c.press(0, 200 * ms, 101.0, 99.0), 2);
        assert_eq!(c.press(0, 400 * ms, 100.0, 100.0), 3);
        // too slow: a fresh single click
        assert_eq!(c.press(0, 1_200 * ms, 100.0, 100.0), 1);
        // moved too far: a fresh single click
        assert_eq!(c.press(0, 1_300 * ms, 140.0, 100.0), 1);
        // another button never continues the left button's run
        assert_eq!(c.press(1, 1_400 * ms, 140.0, 100.0), 1);
        assert_eq!(c.press(0, 1_500 * ms, 140.0, 100.0), 1);
    }

    #[test]
    fn an_unreadable_interval_cannot_make_every_press_a_double_click() {
        let c = ClickCounter::new(u64::MAX);
        assert_eq!(c.interval_ns, 5_000_000_000);
        let c = ClickCounter::new(0);
        assert_eq!(c.interval_ns, 100_000_000);
    }
}
