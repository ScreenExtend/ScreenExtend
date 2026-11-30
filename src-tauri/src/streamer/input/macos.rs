use std::collections::HashSet;
use std::ffi::c_void;
use std::time::{Duration, Instant};

use objc2_core_foundation::CGPoint;

use super::buttons::{restated_buttons, transition_word, ClickCounter, DEFAULT_DOUBLE_CLICK_NS};
use super::protocol::{
    btn, positions_cursor, InputEvent, Lifecycle, MoveSample, Phase, SRC_MOUSE, SRC_PEN, SRC_TOUCH,
};
use super::{ClientPlatform, ClientProfile, DisplayRect, PointerScope, SharedLiveInput};
use crate::streamer::audio::host_now_ns;

pub const NAME: &str = "macos-cgevent";

type CGEventRef = *mut c_void;
type CGEventSourceRef = *mut c_void;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceCreate(state_id: i32) -> CGEventSourceRef;
    fn CGEventSourceSetLocalEventsSuppressionInterval(source: CGEventSourceRef, seconds: f64);
    fn CGEventCreateMouseEvent(
        source: CGEventSourceRef,
        mouse_type: u32,
        mouse_cursor_position: CGPoint,
        mouse_button: u32,
    ) -> CGEventRef;
    fn CGEventCreateKeyboardEvent(
        source: CGEventSourceRef,
        keycode: u16,
        key_down: bool,
    ) -> CGEventRef;
    // fixed-arity twin of CGEventCreateScrollWheelEvent (10.13+). The variadic original takes
    // `wheel1` as a named parameter; declaring it past the `...` works on x86_64 but breaks on
    // Apple arm64, where named arguments go in registers and variadic ones on the stack.
    fn CGEventCreateScrollWheelEvent2(
        source: CGEventSourceRef,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> CGEventRef;
    fn CGEventPost(tap: u32, event: CGEventRef);
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    fn CGEventSetDoubleValueField(event: CGEventRef, field: u32, value: f64);
    fn CGEventKeyboardSetUnicodeString(
        event: CGEventRef,
        length: usize,
        unicode_string: *const u16,
    );
    fn CGEventCreate(source: CGEventSourceRef) -> CGEventRef;
    fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    fn CFRelease(cf: *const c_void);
}

const HID_EVENT_TAP: u32 = 0; // kCGHIDEventTap
const SOURCE_STATE_HID: i32 = 1; // kCGEventSourceStateHIDSystemState

// CGEventType
const ET_LEFT_DOWN: u32 = 1;
const ET_LEFT_UP: u32 = 2;
const ET_RIGHT_DOWN: u32 = 3;
const ET_RIGHT_UP: u32 = 4;
const ET_MOUSE_MOVED: u32 = 5;
const ET_LEFT_DRAG: u32 = 6;
const ET_RIGHT_DRAG: u32 = 7;
const ET_OTHER_DOWN: u32 = 25;
const ET_OTHER_UP: u32 = 26;
const ET_OTHER_DRAG: u32 = 27;

// CGMouseButton
const MB_LEFT: u32 = 0;
const MB_RIGHT: u32 = 1;
const MB_CENTER: u32 = 2;
const MB_X1: u32 = 3;
const MB_X2: u32 = 4;

// CGEventField
const FIELD_CLICK_STATE: u32 = 1;
const FIELD_PRESSURE: u32 = 2;
const FIELD_BUTTON_NUMBER: u32 = 3;
const FIELD_DELTA_X: u32 = 4;
const FIELD_DELTA_Y: u32 = 5;

// CGEventFlags
const FLAG_CAPSLOCK: u64 = 0x0001_0000;
const FLAG_SHIFT: u64 = 0x0002_0000;
const FLAG_CONTROL: u64 = 0x0004_0000;
const FLAG_OPTION: u64 = 0x0008_0000;
const FLAG_COMMAND: u64 = 0x0010_0000;

// CGScrollEventUnit
const SCROLL_UNIT_PIXEL: u32 = 0;
const SCROLL_UNIT_LINE: u32 = 1;

const VK_COMMAND: u16 = 0x37;
const VK_RCOMMAND: u16 = 0x36;
const VK_SHIFT: u16 = 0x38;
const VK_RSHIFT: u16 = 0x3C;
const VK_OPTION: u16 = 0x3A;
const VK_ROPTION: u16 = 0x3D;
const VK_CONTROL: u16 = 0x3B;
const VK_RCONTROL: u16 = 0x3E;
const VK_CAPSLOCK: u16 = 0x39;
const VK_V: u16 = 0x09;

fn modifier_self_flag(vk: u16) -> u64 {
    match vk {
        VK_COMMAND | VK_RCOMMAND => FLAG_COMMAND,
        VK_SHIFT | VK_RSHIFT => FLAG_SHIFT,
        VK_OPTION | VK_ROPTION => FLAG_OPTION,
        VK_CONTROL | VK_RCONTROL => FLAG_CONTROL,
        VK_CAPSLOCK => FLAG_CAPSLOCK,
        _ => 0,
    }
}

/// The modifier row, the only part of the table that depends on who is typing. A PC client's
/// Ctrl is the command modifier (Ctrl+C copies), so it becomes Command and its Windows key
/// becomes Control. An Apple client already has both in the right places and must not be
/// swapped: Command+C would inject Control+C.
fn modifier_keycode(code: &str, apple_client: bool) -> Option<u16> {
    Some(match code {
        "ShiftLeft" => VK_SHIFT,
        "ShiftRight" => VK_RSHIFT,
        "AltLeft" => VK_OPTION,
        "AltRight" => VK_ROPTION,
        "CapsLock" => VK_CAPSLOCK,
        "ControlLeft" => {
            if apple_client {
                VK_CONTROL
            } else {
                VK_COMMAND
            }
        }
        "ControlRight" => {
            if apple_client {
                VK_RCONTROL
            } else {
                VK_RCOMMAND
            }
        }
        "MetaLeft" | "OSLeft" => {
            if apple_client {
                VK_COMMAND
            } else {
                VK_CONTROL
            }
        }
        "MetaRight" | "OSRight" => {
            if apple_client {
                VK_RCOMMAND
            } else {
                VK_RCONTROL
            }
        }
        _ => return None,
    })
}

fn code_to_keycode(code: &str, apple_client: bool) -> Option<u16> {
    if let Some(vk) = modifier_keycode(code, apple_client) {
        return Some(vk);
    }
    let vk = match code {
        // Letters
        "KeyA" => 0x00,
        "KeyS" => 0x01,
        "KeyD" => 0x02,
        "KeyF" => 0x03,
        "KeyH" => 0x04,
        "KeyG" => 0x05,
        "KeyZ" => 0x06,
        "KeyX" => 0x07,
        "KeyC" => 0x08,
        "KeyV" => 0x09,
        "KeyB" => 0x0B,
        "KeyQ" => 0x0C,
        "KeyW" => 0x0D,
        "KeyE" => 0x0E,
        "KeyR" => 0x0F,
        "KeyY" => 0x10,
        "KeyT" => 0x11,
        "KeyO" => 0x1F,
        "KeyU" => 0x20,
        "KeyI" => 0x22,
        "KeyP" => 0x23,
        "KeyL" => 0x25,
        "KeyJ" => 0x26,
        "KeyK" => 0x28,
        "KeyN" => 0x2D,
        "KeyM" => 0x2E,
        // Digit row
        "Digit1" => 0x12,
        "Digit2" => 0x13,
        "Digit3" => 0x14,
        "Digit4" => 0x15,
        "Digit5" => 0x17,
        "Digit6" => 0x16,
        "Digit7" => 0x1A,
        "Digit8" => 0x1C,
        "Digit9" => 0x19,
        "Digit0" => 0x1D,
        // Punctuation
        "Minus" => 0x1B,
        "Equal" => 0x18,
        "BracketLeft" => 0x21,
        "BracketRight" => 0x1E,
        "Backslash" => 0x2A,
        "Semicolon" => 0x29,
        "Quote" => 0x27,
        "Backquote" => 0x32,
        "Comma" => 0x2B,
        "Period" => 0x2F,
        "Slash" => 0x2C,
        // Whitespace / control
        "Enter" => 0x24,
        "Tab" => 0x30,
        "Space" => 0x31,
        "Backspace" => 0x33,
        "Escape" => 0x35,
        "Delete" => 0x75, // ForwardDelete
        "Insert" => 0x72, // Help
        // Function keys
        "F1" => 0x7A,
        "F2" => 0x78,
        "F3" => 0x63,
        "F4" => 0x76,
        "F5" => 0x60,
        "F6" => 0x61,
        "F7" => 0x62,
        "F8" => 0x64,
        "F9" => 0x65,
        "F10" => 0x6D,
        "F11" => 0x67,
        "F12" => 0x6F,
        "F13" => 0x69,
        "F14" => 0x6B,
        "F15" => 0x71,
        "F16" => 0x6A,
        "F17" => 0x40,
        "F18" => 0x4F,
        "F19" => 0x50,
        "F20" => 0x5A,
        // Arrows / navigation
        "ArrowLeft" => 0x7B,
        "ArrowRight" => 0x7C,
        "ArrowDown" => 0x7D,
        "ArrowUp" => 0x7E,
        "Home" => 0x73,
        "End" => 0x77,
        "PageUp" => 0x74,
        "PageDown" => 0x79,
        // Numpad
        "Numpad0" => 0x52,
        "Numpad1" => 0x53,
        "Numpad2" => 0x54,
        "Numpad3" => 0x55,
        "Numpad4" => 0x56,
        "Numpad5" => 0x57,
        "Numpad6" => 0x58,
        "Numpad7" => 0x59,
        "Numpad8" => 0x5B,
        "Numpad9" => 0x5C,
        "NumpadDecimal" => 0x41,
        "NumpadMultiply" => 0x43,
        "NumpadAdd" => 0x45,
        "NumpadSubtract" => 0x4E,
        "NumpadDivide" => 0x4B,
        "NumpadEnter" => 0x4C,
        "NumpadEqual" => 0x51,
        "NumLock" => 0x47, // Clear
        _ => return None,
    };
    Some(vk as u16)
}

/// `AXIsProcessTrusted` is the whole tier: without it the OS drops every `CGEventPost` and
/// returns `void`, so nothing downstream can tell. 10.9 API, cheap enough to call on the
/// geometry cadence.
pub fn probe() -> super::InputBackend {
    if crate::macos_utils::permissions::accessibility_trusted() {
        super::InputBackend::CgEvent
    } else {
        super::InputBackend::NeedsAccessibility
    }
}

pub fn boost_thread() {
    crate::macos_utils::streamer::qos::pin_current_thread_user_interactive();
}

pub struct Injector {
    source: CGEventSourceRef,
    device_name: Option<String>,
    /// The client is typing on an Apple keyboard, so the modifier row passes through instead of
    /// being swapped.
    apple_client: bool,
    target: Option<DisplayRect>,
    desktop: DisplayRect,
    geom_checked: Option<Instant>,
    buttons: u16,
    down_keys: HashSet<u16>,
    mods: u64,
    pos: CGPoint,
    /// The client holds pointer lock, so `MOUSE_DELTA` drives the cursor and the frozen
    /// coordinates an absolute frame still carries must be ignored.
    mouse_relative: bool,
    /// Remote control on/off and the pointer-lock clamp scope, shared with the command that
    /// writes them so a change reaches the next event, not the next join.
    live: SharedLiveInput,
    warned_drop: bool,
    /// Last probed injection tier. TCC can be granted or revoked at runtime, so it is
    /// re-probed with the geometry.
    tier: super::InputBackend,
    /// When the last `POINTER_DOWN`/`UP`/`CANCEL` (or a focus-loss release) was injected; see
    /// `buttons::RESTATE_GUARD`.
    last_authoritative: Option<Instant>,
    clicks: ClickCounter,
    /// Per `CGMouseButton`: the click count its press carried, which its drags and its release
    /// repeat.
    click_state: [i64; 5],
}

impl Injector {
    pub fn new(client: ClientProfile) -> Self {
        let ClientProfile {
            device_name,
            platform,
            live,
        } = client;
        let apple_client = platform.is_apple();
        if platform == ClientPlatform::Unknown {
            tprintln!(
                "client platform not reported; assuming a PC keyboard layout (Ctrl -> Command)"
            );
        }
        let source = unsafe { CGEventSourceCreate(SOURCE_STATE_HID) };
        if source.is_null() {
            teprintln!("CGEventSourceCreate returned null; synthesized events may be degraded");
        }
        if !source.is_null() {
            unsafe { CGEventSourceSetLocalEventsSuppressionInterval(source, 0.0) };
        }
        let tier = probe();
        if !tier.injects() {
            teprintln!(
                "input: Accessibility (TCC) is not granted, so every injected event is dropped \
                 by the OS. Enable ScreenExtend in System Settings > Privacy & Security > \
                 Accessibility; it takes effect immediately, no relaunch"
            );
        }
        let desktop = desktop_bounds();
        let center = CGPoint {
            x: desktop.left as f64 + desktop.width as f64 / 2.0,
            y: desktop.top as f64 + desktop.height as f64 / 2.0,
        };
        let pos = current_mouse_location().unwrap_or(center);
        Injector {
            source,
            device_name,
            apple_client,
            target: None,
            desktop,
            geom_checked: None,
            buttons: 0,
            down_keys: HashSet::new(),
            mods: 0,
            pos,
            // no lock until the client says so: this backend injects every tap as a mouse press,
            // so a first frame read as relative lands wherever the host cursor already was
            mouse_relative: false,
            live,
            warned_drop: false,
            tier,
            last_authoritative: None,
            clicks: ClickCounter::new(double_click_interval_ns()),
            click_state: [0; 5],
        }
    }

    fn refresh_geometry(&mut self) {
        let fresh =
            matches!(self.geom_checked, Some(t) if t.elapsed() < Duration::from_millis(500));
        if fresh {
            return;
        }
        // re-probe on the same cadence: an Accessibility grant or revoke applies while running
        let tier = probe();
        if tier != self.tier {
            if tier.injects() {
                tprintln!("input: Accessibility granted, remote control is live");
            } else {
                teprintln!(
                    "input: Accessibility was revoked, injected events are being dropped by the OS"
                );
            }
            self.tier = tier;
        }
        self.desktop = desktop_bounds();
        if let Some(name) = &self.device_name {
            let resolved = crate::macos_utils::streamer::pipeline::monitor_rect(name).map(
                |(left, top, width, height)| DisplayRect {
                    left,
                    top,
                    width,
                    height,
                },
            );
            if resolved != self.target {
                if let Some(r) = resolved {
                    tprintln!(
                        "remote-input geometry: display {name} at ({},{}) {}x{}",
                        r.left,
                        r.top,
                        r.width,
                        r.height
                    );
                }
                self.target = resolved;
            }
        }
        self.geom_checked = Some(Instant::now());
    }

    pub fn dispatch(&mut self, ev: &InputEvent) {
        self.refresh_geometry();
        match ev {
            InputEvent::Pointer {
                source,
                x,
                y,
                pressure,
                buttons,
                phase,
                ..
            } => match *source {
                SRC_MOUSE => self.mouse_pointer(*x, *y, *buttons, *phase),
                SRC_PEN => self.pen(*x, *y, *pressure, *buttons, *phase),
                SRC_TOUCH => self.touch(*x, *y, *phase),
                _ => {}
            },
            InputEvent::PointerBatch {
                source,
                buttons,
                samples,
                predicted,
                ..
            } => self.pointer_batch(*source, *buttons, samples, *predicted),
            InputEvent::Wheel { dx, dy, mode, .. } => self.wheel(*dx, *dy, *mode),
            InputEvent::Zoom { delta } => self.zoom(*delta),
            InputEvent::MouseDelta {
                dx, dy, buttons, ..
            } => self.mouse_delta(*dx, *dy, *buttons),
            InputEvent::Key {
                down, code, key, ..
            } => self.key(*down, code, key),
            InputEvent::Text { s, .. } => self.text(s),
            InputEvent::Clipboard { op, mime, data } => self.clipboard(*op, mime, data),
            InputEvent::Resize { .. } => {
                self.desktop = desktop_bounds();
            }
            InputEvent::Lifecycle(l) => self.lifecycle(*l),
            InputEvent::Drag { .. } => {}
            InputEvent::Drop { .. } => self.unsupported_drop(),
            // handled by the transport before dispatch; none of these inject anything
            InputEvent::Ping { .. }
            | InputEvent::Pong { .. }
            | InputEvent::ClientStats(_)
            | InputEvent::KeyframeRequest { .. } => {}
        }
    }

    /// The button word this injector has actually posted.
    pub fn buttons(&self) -> u16 {
        self.buttons
    }

    /// Drop `mask` from the button word without posting releases: a newer injector on this
    /// display holds those buttons now (see `successor_buttons`).
    pub fn forget_buttons(&mut self, mask: u16) {
        self.buttons &= !mask;
    }

    pub fn release_all(&mut self) {
        let pos = self.pos;
        self.button_transitions(self.buttons, 0, pos);
        self.buttons = 0;
        // as authoritative as an Up: a fast frame sent before the blur must not press again
        self.last_authoritative = Some(Instant::now());
        // posted from a moved-out set and handed back: no allocation either way
        let held = std::mem::take(&mut self.down_keys);
        for &kc in &held {
            self.post_key(kc, false, 0);
        }
        self.down_keys = held;
        self.down_keys.clear();
        self.mods = 0;
    }

    fn mouse_pointer(&mut self, x: f32, y: f32, buttons: u16, phase: Phase) {
        match phase {
            Phase::Leave | Phase::Out => return,
            Phase::Cancel => {
                self.button_transitions(self.buttons, 0, self.pos);
                self.buttons = 0;
                self.last_authoritative = Some(Instant::now());
                return;
            }
            // an absolute move is proof the client is not locked, for clients that never send
            // `POINTERLOCK_STATE`. A `Down`/`Up` is not: those still arrive while locked.
            Phase::Move | Phase::Enter | Phase::Over => self.mouse_relative = false,
            _ => {}
        }
        if positions_cursor(self.mouse_relative, phase) {
            let prev = self.pos;
            let pos = self.point(x, y);
            let dx = (pos.x - prev.x).round() as i64;
            let dy = (pos.y - prev.y).round() as i64;
            self.pos = pos;
            self.motion(pos, self.buttons, dx, dy);
        }
        let buttons = self.next_buttons(buttons, phase);
        self.button_transitions(self.buttons, buttons, self.pos);
        self.buttons = buttons;
    }

    /// The button word a frame leaves behind. A Down/Up owns the transition and is read for
    /// what it means, not its literal word; anything else is a restatement from the unordered
    /// fast channel and may not cross zero just after one.
    fn next_buttons(&mut self, word: u16, phase: Phase) -> u16 {
        if matches!(phase, Phase::Down | Phase::Up | Phase::Cancel) {
            self.last_authoritative = Some(Instant::now());
            transition_word(phase, word)
        } else {
            restated_buttons(
                self.buttons,
                word,
                self.last_authoritative.map(|t| t.elapsed()),
            )
        }
    }

    /// The rectangle a pointer-locked cursor may not leave: this session's own screen for
    /// `PointerScope::Display`, every screen for `All`. An unresolved display rect falls back
    /// to the desktop rather than trapping the cursor inside a guess. The Windows backend
    /// clamps against the same choice.
    fn pointer_bounds(&self) -> DisplayRect {
        match (self.live.pointer_scope(), self.target) {
            (PointerScope::Display, Some(r)) => r,
            _ => self.desktop,
        }
    }

    fn mouse_delta(&mut self, dx: i16, dy: i16, buttons: u16) {
        self.mouse_relative = true;
        let b = self.pointer_bounds();
        // from where the cursor really is, not where this injector last put it: the host's own
        // trackpad moves it between client frames. Same rule as the Windows backend.
        let base = current_mouse_location().unwrap_or(self.pos);
        let nx = (base.x + dx as f64).clamp(b.left as f64, (b.left + b.width as i32) as f64);
        let ny = (base.y + dy as f64).clamp(b.top as f64, (b.top + b.height as i32) as f64);
        let pos = CGPoint { x: nx, y: ny };
        self.motion(pos, self.buttons, dx as i64, dy as i64);
        let buttons = self.next_buttons(buttons, Phase::Move);
        self.button_transitions(self.buttons, buttons, pos);
        self.buttons = buttons;
        self.pos = pos;
    }

    fn motion(&self, pos: CGPoint, buttons: u16, dx: i64, dy: i64) {
        let (etype, button) = drag_kind(buttons);
        // a drag carries its press's click count and pressure, as a hardware one does
        let shape = if etype == ET_MOUSE_MOVED {
            ClickShape::NONE
        } else {
            ClickShape::pressed(self.click_state[button as usize])
        };
        self.post_mouse(etype, pos, button, dx, dy, shape);
    }

    fn button_transitions(&mut self, old: u16, new: u16, pos: CGPoint) {
        let changed = old ^ new;
        for (bit, button) in BUTTON_MAP {
            if changed & bit == 0 {
                continue;
            }
            let i = button as usize;
            let down = new & bit != 0;
            let etype = transition_type(button, down);
            if down {
                let now = host_now_ns();
                self.click_state[i] = self.clicks.press(button, now, pos.x, pos.y);
                self.post_mouse(
                    etype,
                    pos,
                    button,
                    0,
                    0,
                    ClickShape::pressed(self.click_state[i]),
                );
            } else {
                // the minimum hold for a tap is the injector loop's (`ClickHold`), which defers
                // the Up without stopping the thread
                self.post_mouse(
                    etype,
                    pos,
                    button,
                    0,
                    0,
                    ClickShape::released(self.click_state[i]),
                );
            }
        }
    }

    fn post_mouse(
        &self,
        etype: u32,
        pos: CGPoint,
        button: u32,
        dx: i64,
        dy: i64,
        shape: ClickShape,
    ) {
        unsafe {
            let ev = CGEventCreateMouseEvent(self.source, etype, pos, button);
            if ev.is_null() {
                return;
            }
            if button > MB_CENTER {
                CGEventSetIntegerValueField(ev, FIELD_BUTTON_NUMBER, button as i64);
            }
            if shape.count > 0 {
                CGEventSetIntegerValueField(ev, FIELD_CLICK_STATE, shape.count);
                CGEventSetDoubleValueField(ev, FIELD_PRESSURE, shape.pressure);
            }
            if dx != 0 || dy != 0 {
                CGEventSetIntegerValueField(ev, FIELD_DELTA_X, dx);
                CGEventSetIntegerValueField(ev, FIELD_DELTA_Y, dy);
            }
            if self.mods != 0 {
                CGEventSetFlags(ev, self.mods);
            }
            CGEventPost(HID_EVENT_TAP, ev);
            CFRelease(ev);
        }
    }

    fn wheel(&self, dx: f32, dy: f32, mode: u8) {
        let (unit, scale) = match mode {
            1 => (SCROLL_UNIT_LINE, 1.0f32),
            2 => (SCROLL_UNIT_LINE, 3.0f32),
            _ => (SCROLL_UNIT_PIXEL, 1.0f32),
        };
        let v = (-dy * scale).round() as i32;
        let h = (-dx * scale).round() as i32;
        if v == 0 && h == 0 {
            return;
        }
        unsafe {
            let ev = CGEventCreateScrollWheelEvent2(self.source, unit, 2, v, h, 0);
            if ev.is_null() {
                return;
            }
            if self.mods != 0 {
                CGEventSetFlags(ev, self.mods);
            }
            CGEventPost(HID_EVENT_TAP, ev);
            CFRelease(ev);
        }
    }

    fn zoom(&self, delta: f32) {
        if delta == 0.0 {
            return;
        }
        let lines = (delta * 10.0).round() as i32;
        if lines == 0 {
            return;
        }
        unsafe {
            let ev = CGEventCreateScrollWheelEvent2(self.source, SCROLL_UNIT_LINE, 1, lines, 0, 0);
            if ev.is_null() {
                return;
            }
            CGEventSetFlags(ev, self.mods | FLAG_COMMAND);
            CGEventPost(HID_EVENT_TAP, ev);
            CFRelease(ev);
        }
    }

    fn key(&mut self, down: bool, code: &str, key: &str) {
        if let Some(kc) = code_to_keycode(code, self.apple_client) {
            if down {
                self.down_keys.insert(kc);
            } else {
                self.down_keys.remove(&kc);
            }
            let flags_for_event = if down {
                let pre_mods = self.mods;
                self.recompute_mods();
                pre_mods & !modifier_self_flag(kc)
            } else {
                self.recompute_mods();
                self.mods
            };
            self.post_key(kc, down, flags_for_event);
            return;
        }
        if down {
            let mut chars = key.chars();
            if let (Some(c), None) = (chars.next(), chars.clone().next()) {
                if !c.is_control() {
                    self.text(&c.to_string());
                    return;
                }
            }
        }
        log::debug!("unmapped key code={code:?} key={key:?} down={down}");
    }

    fn recompute_mods(&mut self) {
        let has = |k: u16| self.down_keys.contains(&k);
        let mut m = 0u64;
        if has(VK_COMMAND) || has(VK_RCOMMAND) {
            m |= FLAG_COMMAND;
        }
        if has(VK_CONTROL) || has(VK_RCONTROL) {
            m |= FLAG_CONTROL;
        }
        if has(VK_OPTION) || has(VK_ROPTION) {
            m |= FLAG_OPTION;
        }
        if has(VK_SHIFT) || has(VK_RSHIFT) {
            m |= FLAG_SHIFT;
        }
        if has(VK_CAPSLOCK) {
            m |= FLAG_CAPSLOCK;
        }
        self.mods = m;
    }

    fn post_key(&self, keycode: u16, down: bool, flags: u64) {
        unsafe {
            let ev = CGEventCreateKeyboardEvent(self.source, keycode, down);
            if ev.is_null() {
                return;
            }
            if flags != 0 {
                CGEventSetFlags(ev, flags);
            }
            CGEventPost(HID_EVENT_TAP, ev);
            CFRelease(ev);
        }
    }

    fn text(&self, s: &str) {
        let utf16: Vec<u16> = s.encode_utf16().collect();
        if utf16.is_empty() {
            return;
        }
        unsafe {
            for down in [true, false] {
                let ev = CGEventCreateKeyboardEvent(self.source, 0, down);
                if ev.is_null() {
                    continue;
                }
                CGEventKeyboardSetUnicodeString(ev, utf16.len(), utf16.as_ptr());
                CGEventSetFlags(ev, 0);
                CGEventPost(HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
        }
    }

    fn pen(&mut self, x: f32, y: f32, pressure: f32, buttons: u16, phase: Phase) {
        let b = if pressure > 0.0 || buttons & btn::PRIMARY != 0 {
            btn::PRIMARY
        } else {
            0
        };
        self.mouse_pointer(x, y, b, phase);
    }

    fn touch(&mut self, x: f32, y: f32, phase: Phase) {
        let contacting = matches!(
            phase,
            Phase::Down | Phase::Move | Phase::Enter | Phase::Over
        );
        self.mouse_pointer(x, y, if contacting { btn::PRIMARY } else { 0 }, phase);
    }

    fn pointer_batch(&mut self, source: u8, buttons: u16, samples: &[MoveSample], predicted: u8) {
        let Some((last, _)) = samples.split_last() else {
            return;
        };
        match source {
            // a stroke is a shape, so every real sample is posted; a predicted one would leave a
            // kink in the ink. `CGEventPost` has no batch form: one Mach round trip per sample.
            SRC_PEN | SRC_TOUCH => {
                let real = samples.len() - predicted as usize;
                for s in &samples[..real] {
                    if source == SRC_PEN {
                        self.pen(s.x, s.y, s.pressure, buttons, Phase::Move);
                    } else {
                        self.touch(s.x, s.y, Phase::Move);
                    }
                }
            }
            // the cursor is last-value-wins, and each post is a Mach round trip to WindowServer:
            // post only the last sample, with the whole run's delta for `kCGMouseEventDeltaX/Y`
            _ => {
                self.mouse_relative = false;
                let prev = self.pos;
                let pos = self.point(last.x, last.y);
                self.pos = pos;
                self.motion(
                    pos,
                    self.buttons,
                    (pos.x - prev.x).round() as i64,
                    (pos.y - prev.y).round() as i64,
                );
                let buttons = self.next_buttons(buttons, Phase::Move);
                self.button_transitions(self.buttons, buttons, pos);
                self.buttons = buttons;
            }
        }
    }

    fn clipboard(&mut self, op: u8, mime: &str, data: &[u8]) {
        if set_pasteboard(mime, data) {
            tprintln!("clipboard set ({mime}, {} bytes, op={op})", data.len());
            if op == 2 {
                self.paste_hotkey();
            }
        } else {
            // the pasteboard can refuse (held by another process, or a format it will not take)
            teprintln!(
                "clipboard: could not set {mime} ({} bytes); the paste will not carry it",
                data.len()
            );
        }
    }

    fn paste_hotkey(&self) {
        self.post_key(VK_V, true, FLAG_COMMAND);
        self.post_key(VK_V, false, FLAG_COMMAND);
    }

    fn lifecycle(&mut self, l: Lifecycle) {
        match l {
            Lifecycle::Focus(false) | Lifecycle::Visibility(false) => self.release_all(),
            Lifecycle::PointerLock(locked) => self.mouse_relative = locked,
            _ => {}
        }
    }

    fn unsupported_drop(&mut self) {
        if !self.warned_drop {
            teprintln!("file drop injection is unsupported on macOS (no public API); ignoring");
            self.warned_drop = true;
        }
    }

    fn point(&self, nx: f32, ny: f32) -> CGPoint {
        let r = self.target.unwrap_or(self.desktop);
        CGPoint {
            x: r.left as f64 + nx.clamp(0.0, 1.0) as f64 * r.width as f64,
            y: r.top as f64 + ny.clamp(0.0, 1.0) as f64 * r.height as f64,
        }
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        if !self.source.is_null() {
            unsafe { CFRelease(self.source) };
        }
    }
}

/// The click fields a mouse event carries: `kCGMouseEventClickState` and `kCGMouseEventPressure`.
/// A count of 0 leaves both as `CGEventCreateMouseEvent` made them (a plain move).
#[derive(Debug, Clone, Copy, PartialEq)]
struct ClickShape {
    count: i64,
    pressure: f64,
}

impl ClickShape {
    const NONE: Self = Self {
        count: 0,
        pressure: 0.0,
    };

    /// A press or a drag: the press's count, full pressure, as a hardware mouse reports.
    fn pressed(count: i64) -> Self {
        Self {
            count: count.max(1),
            pressure: 1.0,
        }
    }

    /// A release repeats its press's count, with the pressure gone.
    fn released(count: i64) -> Self {
        Self {
            count: count.max(1),
            pressure: 0.0,
        }
    }
}

/// `CGMouseButton` for each bit of the pointer button word, in posting order.
const BUTTON_MAP: [(u16, u32); 5] = [
    (btn::PRIMARY, MB_LEFT),
    (btn::SECONDARY, MB_RIGHT),
    (btn::AUXILIARY, MB_CENTER),
    (btn::BACK, MB_X1),
    (btn::FORWARD, MB_X2),
];

/// The event type and button of a motion with `buttons` held: a drag of the first held button,
/// or a plain move.
fn drag_kind(buttons: u16) -> (u32, u32) {
    for (bit, button) in BUTTON_MAP {
        if buttons & bit != 0 {
            let etype = match button {
                MB_LEFT => ET_LEFT_DRAG,
                MB_RIGHT => ET_RIGHT_DRAG,
                _ => ET_OTHER_DRAG,
            };
            return (etype, button);
        }
    }
    (ET_MOUSE_MOVED, MB_LEFT)
}

fn transition_type(button: u32, down: bool) -> u32 {
    match (button, down) {
        (MB_LEFT, true) => ET_LEFT_DOWN,
        (MB_LEFT, false) => ET_LEFT_UP,
        (MB_RIGHT, true) => ET_RIGHT_DOWN,
        (MB_RIGHT, false) => ET_RIGHT_UP,
        (_, true) => ET_OTHER_DOWN,
        (_, false) => ET_OTHER_UP,
    }
}

/// `NSEvent.doubleClickInterval`, the user's own setting, so a remote double-click is as fast
/// as a local one has to be.
fn double_click_interval_ns() -> u64 {
    use objc2::msg_send;
    use objc2::runtime::AnyClass;
    let Some(cls) = AnyClass::get(c"NSEvent") else {
        return DEFAULT_DOUBLE_CLICK_NS;
    };
    let secs: f64 = unsafe { msg_send![cls, doubleClickInterval] };
    if secs.is_finite() && secs > 0.0 {
        (secs * 1e9) as u64
    } else {
        DEFAULT_DOUBLE_CLICK_NS
    }
}

fn current_mouse_location() -> Option<CGPoint> {
    unsafe {
        let ev = CGEventCreate(std::ptr::null_mut());
        if ev.is_null() {
            return None;
        }
        let p = CGEventGetLocation(ev);
        CFRelease(ev);
        Some(p)
    }
}

pub fn prime_keyboard() {
    unsafe {
        let src = CGEventSourceCreate(SOURCE_STATE_HID);
        let ev = CGEventCreateKeyboardEvent(src, 0, true);
        if !ev.is_null() {
            CFRelease(ev);
        }
        if !src.is_null() {
            CFRelease(src);
        }
    }
}

fn desktop_bounds() -> DisplayRect {
    use crate::macos_utils::streamer::pipeline::{monitor_device_names, monitor_rect};
    let mut acc: Option<(i32, i32, i32, i32)> = None; // (left, top, right, bottom)
    for name in monitor_device_names() {
        if let Some((l, t, w, h)) = monitor_rect(&name) {
            let (r, b) = (l + w as i32, t + h as i32);
            acc = Some(match acc {
                Some((al, at, ar, ab)) => (al.min(l), at.min(t), ar.max(r), ab.max(b)),
                None => (l, t, r, b),
            });
        }
    }
    match acc {
        Some((l, t, r, b)) => DisplayRect {
            left: l,
            top: t,
            width: (r - l).max(1) as u32,
            height: (b - t).max(1) as u32,
        },
        None => DisplayRect {
            left: 0,
            top: 0,
            width: 1,
            height: 1,
        },
    }
}

/// Plain text onto the general pasteboard, for the desktop UI.
pub(crate) fn copy_text(text: &str) -> bool {
    set_pasteboard("text/plain", text.as_bytes())
}

fn set_pasteboard(mime: &str, data: &[u8]) -> bool {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    use objc2_foundation::NSString;

    unsafe {
        let pb: *mut AnyObject = msg_send![class!(NSPasteboard), generalPasteboard];
        if pb.is_null() {
            return false;
        }
        let _: isize = msg_send![pb, clearContents];
        if mime == "text/plain" {
            let Ok(s) = std::str::from_utf8(data) else {
                return false;
            };
            let ns = NSString::from_str(s);
            let ty = NSString::from_str("public.utf8-plain-text");
            let ok: bool = msg_send![pb, setString: &*ns, forType: &*ty];
            ok
        } else {
            let ty = NSString::from_str(mime);
            let nsdata: *mut AnyObject = msg_send![
                class!(NSData),
                dataWithBytes: data.as_ptr() as *const c_void,
                length: data.len(),
            ];
            if nsdata.is_null() {
                return false;
            }
            let ok: bool = msg_send![pb, setData: nsdata, forType: &*ty];
            ok
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
        fn CGEventGetDoubleValueField(event: CGEventRef, field: u32) -> f64;
    }

    #[test]
    fn a_held_button_drags_and_nothing_held_moves() {
        assert_eq!(drag_kind(0), (ET_MOUSE_MOVED, MB_LEFT));
        assert_eq!(drag_kind(btn::PRIMARY), (ET_LEFT_DRAG, MB_LEFT));
        assert_eq!(drag_kind(btn::SECONDARY), (ET_RIGHT_DRAG, MB_RIGHT));
        assert_eq!(drag_kind(btn::AUXILIARY), (ET_OTHER_DRAG, MB_CENTER));
        assert_eq!(drag_kind(btn::FORWARD), (ET_OTHER_DRAG, MB_X2));
        // the first held button names the drag, as a chord on hardware does
        assert_eq!(
            drag_kind(btn::PRIMARY | btn::SECONDARY),
            (ET_LEFT_DRAG, MB_LEFT)
        );
        // the eraser flag is not a button
        assert_eq!(drag_kind(btn::ERASER), (ET_MOUSE_MOVED, MB_LEFT));
    }

    #[test]
    fn each_button_presses_and_releases_with_its_own_event_type() {
        assert_eq!(transition_type(MB_LEFT, true), ET_LEFT_DOWN);
        assert_eq!(transition_type(MB_LEFT, false), ET_LEFT_UP);
        assert_eq!(transition_type(MB_RIGHT, true), ET_RIGHT_DOWN);
        assert_eq!(transition_type(MB_RIGHT, false), ET_RIGHT_UP);
        for b in [MB_CENTER, MB_X1, MB_X2] {
            assert_eq!(transition_type(b, true), ET_OTHER_DOWN);
            assert_eq!(transition_type(b, false), ET_OTHER_UP);
        }
    }

    #[test]
    fn a_click_always_carries_a_count_and_its_release_drops_the_pressure() {
        assert_eq!(ClickShape::pressed(0).count, 1);
        assert_eq!(
            ClickShape::pressed(2),
            ClickShape {
                count: 2,
                pressure: 1.0
            }
        );
        assert_eq!(
            ClickShape::released(2),
            ClickShape {
                count: 2,
                pressure: 0.0
            }
        );
        // a release with no recorded press (a focus-loss release) is still a click of one
        assert_eq!(ClickShape::released(0).count, 1);
        assert_eq!(ClickShape::NONE.count, 0);
    }

    /// The fields land on the event as set: nothing is posted.
    #[test]
    fn the_click_count_and_pressure_reach_the_event() {
        unsafe {
            let src = CGEventSourceCreate(SOURCE_STATE_HID);
            let ev =
                CGEventCreateMouseEvent(src, ET_LEFT_DOWN, CGPoint { x: 10.0, y: 10.0 }, MB_LEFT);
            assert!(!ev.is_null());
            CGEventSetIntegerValueField(ev, FIELD_CLICK_STATE, 2);
            CGEventSetDoubleValueField(ev, FIELD_PRESSURE, 1.0);
            assert_eq!(CGEventGetIntegerValueField(ev, FIELD_CLICK_STATE), 2);
            assert_eq!(CGEventGetDoubleValueField(ev, FIELD_PRESSURE), 1.0);
            CFRelease(ev);
            if !src.is_null() {
                CFRelease(src);
            }
        }
    }

    /// The command modifier has to land on Command for both, from opposite physical keys.
    #[test]
    fn the_modifier_row_follows_the_keyboard_the_user_is_actually_typing_on() {
        for (code, pc, apple) in [
            ("ControlLeft", VK_COMMAND, VK_CONTROL),
            ("ControlRight", VK_RCOMMAND, VK_RCONTROL),
            ("MetaLeft", VK_CONTROL, VK_COMMAND),
            ("OSRight", VK_RCONTROL, VK_RCOMMAND),
        ] {
            assert_eq!(code_to_keycode(code, false), Some(pc), "{code} from a PC");
            assert_eq!(
                code_to_keycode(code, true),
                Some(apple),
                "{code} from a Mac"
            );
        }
        // everything else is the same table for every client
        for code in ["ShiftLeft", "AltLeft", "CapsLock", "KeyC", "F5", "ArrowUp"] {
            assert_eq!(
                code_to_keycode(code, false),
                code_to_keycode(code, true),
                "{code} must not depend on the client"
            );
        }
        assert_eq!(code_to_keycode("NoSuchKey", false), None);
    }

    #[test]
    fn a_client_platform_string_maps_to_the_keyboard_it_implies() {
        for (s, apple) in [
            ("macOS", true),
            ("iOS", true),
            ("Windows", false),
            ("Android", false),
            ("Linux", false),
            ("Unknown", false),
            ("", false),
        ] {
            assert_eq!(ClientPlatform::from_reported(s).is_apple(), apple, "{s}");
        }
        // the client sends its own capitalisation; the parse must not care
        assert_eq!(
            ClientPlatform::from_reported("MACOS"),
            ClientPlatform::MacOs
        );
    }

    const FIELD_SCROLL_DELTA_AXIS_1: u32 = 11;
    const FIELD_SCROLL_DELTA_AXIS_2: u32 = 12;

    /// Pins the arity: binding the symbol to a fixed-arity pointer type fails the build if a
    /// `...` comes back or a wheel argument is dropped. The variadic form is an arm64 ABI
    /// mismatch that x86_64 cannot detect.
    #[test]
    fn the_scroll_constructor_stays_fixed_arity() {
        let f: unsafe extern "C" fn(CGEventSourceRef, u32, u32, i32, i32, i32) -> CGEventRef =
            CGEventCreateScrollWheelEvent2;
        assert_eq!(f as *const (), CGEventCreateScrollWheelEvent2 as *const ());
    }

    /// The behavioural half: `wheel1`/`wheel2` have to arrive as themselves. A variadic
    /// declaration reads back junk on Apple Silicon and the right answer on Intel.
    #[test]
    fn scroll_wheel_arguments_land_on_their_own_axes() {
        unsafe {
            let src = CGEventSourceCreate(SOURCE_STATE_HID);
            let ev = CGEventCreateScrollWheelEvent2(src, SCROLL_UNIT_LINE, 2, 3, -1, 0);
            assert!(
                !ev.is_null(),
                "CGEventCreateScrollWheelEvent2 returned null"
            );
            assert_eq!(
                CGEventGetIntegerValueField(ev, FIELD_SCROLL_DELTA_AXIS_1),
                3
            );
            assert_eq!(
                CGEventGetIntegerValueField(ev, FIELD_SCROLL_DELTA_AXIS_2),
                -1
            );
            CFRelease(ev);
            if !src.is_null() {
                CFRelease(src);
            }
        }
    }
}
