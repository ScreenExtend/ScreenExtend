use crossbeam_channel::{bounded, select, unbounded, Receiver, Sender, TrySendError};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use crate::streamer::audio::host_now_ns;
use crate::streamer::lock::LockExt;
use crate::streamer::telemetry::SharedTelemetry;

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod buttons;
pub mod protocol;

use self::protocol::InputEvent;

/// What the injector needs to know about the client driving it: which virtual display its
/// coordinates address, the platform (it decides the modifier layout on macOS only), and
/// the two settings the user can change while the session runs.
#[derive(Clone, Debug, Default)]
pub struct ClientProfile {
    pub device_name: Option<String>,
    /// The display's stable device-interface path, when the host recorded one at create.
    #[cfg(windows)]
    pub device_path: Option<String>,
    pub platform: ClientPlatform,
    pub live: SharedLiveInput,
}

/// The two input settings a live session re-reads rather than captures. Neither remote
/// control nor the pointer scope changes a byte the client decodes, so they are two relaxed
/// atomics on the injector's dispatch path: the command writes them, the next event is
/// routed the new way, and nothing renegotiates.
#[derive(Debug)]
pub struct LiveInput {
    control: std::sync::atomic::AtomicBool,
    /// A `PointerScope` as `u8`; the enum is `Copy` and two-valued, so the round trip is total.
    scope: std::sync::atomic::AtomicU8,
    /// The reliable queues of the injectors reading this. Held weakly, so a queue still closes
    /// when its session lets go of it.
    release_to: std::sync::Mutex<Vec<std::sync::Weak<Sender<Queued>>>>,
}

pub type SharedLiveInput = Arc<LiveInput>;

impl Default for LiveInput {
    fn default() -> Self {
        Self::new(true, PointerScope::default())
    }
}

impl LiveInput {
    pub fn new(control_enabled: bool, scope: PointerScope) -> Self {
        Self {
            control: std::sync::atomic::AtomicBool::new(control_enabled),
            scope: std::sync::atomic::AtomicU8::new(scope.as_u8()),
            release_to: Default::default(),
        }
    }

    pub fn shared(control_enabled: bool, scope: PointerScope) -> SharedLiveInput {
        Arc::new(Self::new(control_enabled, scope))
    }

    pub fn control_enabled(&self) -> bool {
        self.control.load(Ordering::Relaxed)
    }

    pub fn set_control_enabled(&self, enabled: bool) {
        let was = self.control.swap(enabled, Ordering::Relaxed);
        // keys and buttons held when control goes off would otherwise stay down: the gate drops
        // every release the client sends after it
        if was && !enabled {
            self.release_held();
        }
    }

    fn attach_injector(&self, queue: std::sync::Weak<Sender<Queued>>) {
        let mut queues = self.release_to.lock_recover();
        queues.retain(|q| q.strong_count() > 0);
        queues.push(queue);
    }

    fn release_held(&self) {
        let mut queues = self.release_to.lock_recover();
        queues.retain(|q| {
            q.upgrade().is_some_and(|tx| {
                tx.send(Queued {
                    arrival: 0,
                    client_ns: 0,
                    ev: InputEvent::Lifecycle(protocol::Lifecycle::Focus(false)),
                    host_recv_ns: host_now_ns(),
                    seq: None,
                    buttons_free: false,
                })
                .is_ok()
            })
        });
    }

    pub fn pointer_scope(&self) -> PointerScope {
        PointerScope::from_u8(self.scope.load(Ordering::Relaxed))
    }

    pub fn set_pointer_scope(&self, scope: PointerScope) {
        self.scope.store(scope.as_u8(), Ordering::Relaxed);
    }
}

/// How far a pointer-locked client's relative motion is allowed to travel.
///
/// Absolute pointer frames are mapped inside the client's own display whatever this says;
/// only `MOUSE_DELTA` under pointer lock accumulates a position of its own, and this is what
/// that position is clamped to. `All` is the default (a second monitor whose mouse stops at
/// its own edge is not a second monitor) and `Display` is the opt-in restriction. Read per
/// event out of [`LiveInput`], so a change applies without renegotiating.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PointerScope {
    /// Confine the locked cursor to the display this session is streaming.
    Display,
    /// Let it cross onto the host's real monitors, i.e. the whole virtual desktop.
    #[default]
    All,
}

impl PointerScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Display => "display",
            Self::All => "all",
        }
    }

    /// Only the explicit restriction restricts: anything unrecognised or absent (a device saved
    /// without the setting) is the default.
    pub fn from_str(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "display" => Self::Display,
            _ => Self::All,
        }
    }

    /// For [`LiveInput`]'s atomic. Same rule as `from_str`: an unexpected byte reads as the
    /// default, not as a lockdown.
    pub fn as_u8(self) -> u8 {
        match self {
            Self::Display => 1,
            Self::All => 0,
        }
    }

    pub fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Display,
            _ => Self::All,
        }
    }
}

/// The client's own operating system, as it reported at join. Only Apple/not-Apple matters
/// today; the variants are kept whole so nothing has to guess from a boolean.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClientPlatform {
    Windows,
    MacOs,
    IOs,
    Android,
    Linux,
    #[default]
    Unknown,
}

impl ClientPlatform {
    /// Parses the `os` string the join request carries (`detectOs()` in the client page).
    pub fn from_reported(os: &str) -> Self {
        match os.trim().to_ascii_lowercase().as_str() {
            "windows" => Self::Windows,
            "macos" => Self::MacOs,
            "ios" => Self::IOs,
            "android" => Self::Android,
            "linux" => Self::Linux,
            _ => Self::Unknown,
        }
    }

    /// Whether the keyboard in front of the user is an Apple one, where Command is the command
    /// modifier and Control is the Emacs-style caret modifier.
    pub fn is_apple(self) -> bool {
        matches!(self, Self::MacOs | Self::IOs)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayRect {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

#[cfg(target_os = "windows")]
#[path = "windows.rs"]
mod backend;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod backend;
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod backend;
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
#[path = "generic.rs"]
mod backend;

pub mod scancode;

/// Plain text onto the system clipboard through the platform's own API. `false`: not set.
pub fn copy_text(text: &str) -> bool {
    backend::copy_text(text)
}

/// Which injection path this host can actually take, probed rather than assumed. The case
/// that matters is macOS without Accessibility: `CGEventPost` returns `void` and the OS
/// drops every event with no error the process can observe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputBackend {
    /// Windows: `SendInput` plus synthetic pen/touch pointer devices.
    SendInput,
    /// macOS: `CGEventPost`, with Accessibility granted.
    CgEvent,
    /// macOS: the API is present but TCC has not granted Accessibility, so injection is a
    /// silent no-op. Recoverable: the permission can be granted while the host runs.
    NeedsAccessibility,
    /// No injection backend on this platform.
    Unsupported,
}

impl InputBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SendInput => "SendInput",
            Self::CgEvent => "CGEvent",
            Self::NeedsAccessibility => "NeedsAccessibility",
            Self::Unsupported => "Unsupported",
        }
    }

    /// Whether injected events actually reach the desktop on this tier.
    pub fn injects(self) -> bool {
        matches!(self, Self::SendInput | Self::CgEvent)
    }
}

/// Probe the injection tier. Never cached: on macOS the answer flips the moment the user
/// grants Accessibility.
pub fn probe_backend() -> InputBackend {
    backend::probe()
}

pub fn boost_current_thread() {
    backend::boost_thread();
}

pub fn prime() {
    #[cfg(target_os = "macos")]
    backend::prime_keyboard();
}

/// Depth of the lossy queue, in events. Last-value-wins data: only where the pointer is *now*
/// matters, and a deep queue (512) replays seconds of history in order. 64 absorbs a burst;
/// anything that does not clear inside [`MAX_FAST_AGE_NS`] is stale anyway.
pub const FAST_CAP: usize = 64;

/// How old a queued positional event may be before injecting it is worse than skipping it:
/// three 60 Hz frames. A position that old is already superseded on the client, and injecting
/// it makes the pointer crawl through the past.
pub const MAX_FAST_AGE_NS: u64 = 50_000_000;

/// Window over which the host keeps its minimum observed client-to-host delay. The same 30 s
/// the client ages its best RTT sample over: a route change must not be remembered for the
/// life of the session.
const OFFSET_WINDOW_NS: u64 = 30_000_000_000;

/// The host's own estimate of how far a stamped input frame ran behind the best case.
///
/// The client never sends back its own `PING`/`PONG` offset estimate. What the host can see
/// unaided is `host_recv - client_send` for every stamped frame: the true clock offset plus
/// that frame's one-way delay. Its minimum over a window is the tightest offset estimate
/// available from one direction, and subtracting it leaves the excess one-way delay (0 on
/// the best sample, growing with queueing).
///
/// Relaxed atomics throughout: these are statistics on the SCTP receive path, not
/// synchronization, and a reader one sample stale reports a percentile one sample stale.
#[derive(Debug)]
struct ClockOffset {
    current: AtomicU64,
    previous: AtomicU64,
    window_start_ns: AtomicU64,
}

impl Default for ClockOffset {
    fn default() -> Self {
        Self {
            current: AtomicU64::new(u64::MAX),
            previous: AtomicU64::new(u64::MAX),
            window_start_ns: AtomicU64::new(0),
        }
    }
}

impl ClockOffset {
    /// Fold one observation in and return this frame's excess delay, or `None` when the frame
    /// carried no client stamp.
    fn observe(&self, client_ns: u64, host_recv_ns: u64) -> Option<u64> {
        if client_ns == 0 {
            return None;
        }
        let raw = host_recv_ns.saturating_sub(client_ns);
        let start = self.window_start_ns.load(Ordering::Relaxed);
        if start == 0 {
            self.window_start_ns.store(host_recv_ns, Ordering::Relaxed);
        } else if host_recv_ns.saturating_sub(start) > OFFSET_WINDOW_NS {
            self.previous
                .store(self.current.load(Ordering::Relaxed), Ordering::Relaxed);
            self.current.store(u64::MAX, Ordering::Relaxed);
            self.window_start_ns.store(host_recv_ns, Ordering::Relaxed);
        }
        self.current.fetch_min(raw, Ordering::Relaxed);
        let base = self
            .current
            .load(Ordering::Relaxed)
            .min(self.previous.load(Ordering::Relaxed));
        Some(raw.saturating_sub(base))
    }
}

/// Per-event injection trace, off unless `SE_INPUT_TRACE=1`: one line per injected event
/// with the wall clock, to pair against the `Date.now()` the client page recorded at send.
///
/// Read once into a `OnceLock`: an env lookup per event would allocate on the injector
/// thread. The line is printed after `dispatch` returns, so it cannot delay the event it
/// describes.
fn trace_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::envcfg::var("SE_INPUT_TRACE").as_deref() == Ok("1"))
}

fn wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn ev_kind(ev: &InputEvent) -> &'static str {
    match ev {
        InputEvent::Pointer { .. } => "pointer",
        InputEvent::PointerBatch { samples, .. } => {
            if samples.len() > 1 {
                "batchN"
            } else {
                "batch1"
            }
        }
        InputEvent::MouseDelta { .. } => "delta",
        InputEvent::Wheel { .. } => "wheel",
        InputEvent::Key { .. } => "key",
        _ => "other",
    }
}

/// An event with the two stamps the telemetry needs, moved through the channel as one unit.
pub struct Queued {
    /// The order it reached the host in, across both queues.
    pub arrival: u64,
    /// The client's own send stamp, 0 when the client sent none.
    pub client_ns: u64,
    pub ev: InputEvent,
    /// `host_now_ns()` at the moment the transport handed the event over.
    pub host_recv_ns: u64,
    /// The frame's fast-channel sequence number, when it carried one.
    pub seq: Option<u16>,
    /// Its button word is never applied (a delta from the `motion` channel, which may arrive
    /// long after the press or release it was sent around).
    pub buttons_free: bool,
}

/// An absolute mouse position (a move, enter, over or batch), and the button word it carries.
fn mouse_position_buttons(ev: &InputEvent) -> Option<u16> {
    match ev {
        InputEvent::Pointer {
            phase: protocol::Phase::Move | protocol::Phase::Enter | protocol::Phase::Over,
            source: protocol::SRC_MOUSE,
            buttons,
            ..
        }
        | InputEvent::PointerBatch {
            source: protocol::SRC_MOUSE,
            buttons,
            ..
        } => Some(*buttons),
        _ => None,
    }
}

/// Whether an event is a hover position a fresher one supersedes, so it may be dropped from a
/// full queue or for age. Nothing else is ever dropped: keys, buttons, wheel, clipboard and
/// lifecycle are state; pen and touch samples are the shape of a line; a drag's positions are
/// the path of what it drags; and a `MOUSE_DELTA` is an increment, so dropping one loses that
/// motion for good (a backlog of them is summed instead, see the injector loop).
fn is_supersedable(ev: &InputEvent) -> bool {
    mouse_position_buttons(ev).is_some_and(|b| b & buttons::MOUSE_BUTTONS == 0)
}

/// Whether a frame that arrived behind one already injected may be dropped: any absolute mouse
/// position, drag or not, because replaying it walks the cursor backwards past where a newer
/// one already put it. A `MOUSE_DELTA` commutes and is always kept.
fn is_reorder_droppable(ev: &InputEvent) -> bool {
    mouse_position_buttons(ev).is_some()
}

/// Relative motion taken out of a backlog, injected as one delta ahead of the next frame or as
/// soon as the queues drain. It carries no button word: it is dispatched button-free.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct DeltaCarry {
    dx: i64,
    dy: i64,
    unadjusted: bool,
}

impl DeltaCarry {
    fn add(&mut self, dx: i16, dy: i16, unadjusted: bool) {
        self.dx = self.dx.saturating_add(dx as i64);
        self.dy = self.dy.saturating_add(dy as i64);
        self.unadjusted = unadjusted;
    }

    fn is_empty(&self) -> bool {
        self.dx == 0 && self.dy == 0
    }

    /// The carried motion as wire-sized deltas, emptying the carry.
    fn drain(&mut self) -> impl Iterator<Item = InputEvent> {
        let (mut dx, mut dy) = (self.dx, self.dy);
        let unadjusted = self.unadjusted;
        *self = Self::default();
        std::iter::from_fn(move || {
            if dx == 0 && dy == 0 {
                return None;
            }
            let sx = dx.clamp(i16::MIN as i64, i16::MAX as i64);
            let sy = dy.clamp(i16::MIN as i64, i16::MAX as i64);
            dx -= sx;
            dy -= sy;
            Some(InputEvent::MouseDelta {
                dx: sx as i16,
                dy: sy as i16,
                buttons: 0,
                unadjusted,
            })
        })
    }
}

/// One `SE_INPUT_TRACE` line, taken on the injector thread and printed wherever it is cheapest.
#[derive(Clone, Copy)]
struct TraceRec {
    kind: &'static str,
    recv_ns: u64,
    queue_us: u64,
    inject_us: u64,
    wall_ms: u64,
    qdepth: usize,
}

impl TraceRec {
    fn print(&self) {
        tprintln!(
            "input-trace kind={} recv_ns={} queue_us={} inject_us={} wall_ms={} qdepth={}",
            self.kind,
            self.recv_ns,
            self.queue_us,
            self.inject_us,
            self.wall_ms,
            self.qdepth
        );
    }
}

/// The `input_trace_thread` writer: the injector hands each record over without waiting, and a
/// record that finds the queue full is dropped rather than delaying the next event.
#[cfg(windows)]
fn spawn_trace_writer() -> Option<Sender<TraceRec>> {
    let (tx, rx) = bounded::<TraceRec>(1024);
    thread::Builder::new()
        .name("input-trace".into())
        .spawn(move || {
            while let Ok(rec) = rx.recv() {
                rec.print();
            }
        })
        .map_err(|e| teprintln!("input: trace thread did not start ({e}); tracing inline"))
        .ok()?;
    Some(tx)
}

/// A pen or touch position older than this when the injector reaches it is dropped:
/// after a stall the client gets the ink it is drawing now, not seconds of old strokes replayed.
/// Downs, ups and cancels are never dropped, so no stroke is left open.
const CONTACT_MAX_AGE_NS: u64 = 1_000_000_000;

/// Memory guard only: positions beyond this many queued reliable frames are refused at the door.
/// The age rule above keeps the queue far shorter than this whenever the injector is running.
const CONTACT_BACKLOG: usize = 8192;

/// A pen or touch position the injector should skip because the stroke has moved on.
fn contact_sample_is_stale(ev: &InputEvent, age_ns: u64) -> bool {
    age_ns > CONTACT_MAX_AGE_NS && is_contact_sample(ev)
}

/// A pen or touch position, as opposed to its down, up or cancel.
fn is_contact_sample(ev: &InputEvent) -> bool {
    match ev {
        InputEvent::Pointer { source, phase, .. } => {
            *source != protocol::SRC_MOUSE
                && matches!(
                    phase,
                    protocol::Phase::Move | protocol::Phase::Over | protocol::Phase::Enter
                )
        }
        InputEvent::PointerBatch { source, .. } => *source != protocol::SRC_MOUSE,
        _ => false,
    }
}

/// What is still injected while remote control is off: anything that lets go.
fn is_release(ev: &InputEvent) -> bool {
    match ev {
        InputEvent::Key { down, .. } => !down,
        InputEvent::Pointer { phase, .. } => matches!(
            phase,
            protocol::Phase::Up
                | protocol::Phase::Cancel
                | protocol::Phase::Leave
                | protocol::Phase::Out
        ),
        InputEvent::Lifecycle(_) => true,
        _ => false,
    }
}

/// The frame each queue has handed over but the injector has not taken yet: fast, reliable.
type Held = [Option<Queued>; 2];

/// What the injector waits for.
enum Next {
    Frame(Queued),
    /// The deadline passed with nothing arriving.
    Timeout,
    Stop,
}

/// The next frame in the order it reached the host, whichever queue it is on, or `Timeout`
/// once `deadline_ns` (host clock) passes with nothing new.
fn next_in_arrival_order(
    held: &mut Held,
    fast: &Receiver<Queued>,
    reliable: &Receiver<Queued>,
    stop: &Receiver<()>,
    deadline_ns: Option<u64>,
) -> Next {
    loop {
        if stop.try_recv().is_ok() {
            return Next::Stop;
        }
        if held[0].is_none() {
            held[0] = fast.try_recv().ok();
        }
        if held[1].is_none() {
            held[1] = reliable.try_recv().ok();
        }
        let pick = match (&held[0], &held[1]) {
            // both heads stamped: the client's own order, which two transport tasks cannot swap
            (Some(f), Some(r)) if f.client_ns != 0 && r.client_ns != 0 => {
                Some(if (f.client_ns, f.arrival) <= (r.client_ns, r.arrival) {
                    0
                } else {
                    1
                })
            }
            (Some(f), Some(r)) => Some(if f.arrival <= r.arrival { 0 } else { 1 }),
            (Some(_), None) => Some(0),
            (None, Some(_)) => Some(1),
            (None, None) => None,
        };
        if let Some(i) = pick {
            if let Some(q) = held[i].take() {
                return Next::Frame(q);
            }
        }
        let wait = match deadline_ns {
            Some(d) => {
                let now = host_now_ns();
                if now >= d {
                    return Next::Timeout;
                }
                std::time::Duration::from_nanos(d - now)
            }
            None => std::time::Duration::from_secs(3600),
        };
        select! {
            recv(stop) -> _ => return Next::Stop,
            recv(reliable) -> m => match m {
                Ok(q) => held[1] = Some(q),
                Err(_) => return Next::Stop,
            },
            recv(fast) -> m => match m {
                Ok(q) => held[0] = Some(q),
                Err(_) => return Next::Stop,
            },
            default(wait) => {
                if deadline_ns.is_some() {
                    return Next::Timeout;
                }
            }
        }
    }
}

/// Whether anything is waiting in either queue.
fn queues_empty(held: &Held, fast: &Receiver<Queued>, reliable: &Receiver<Queued>) -> bool {
    held.iter().all(Option::is_none) && fast.is_empty() && reliable.is_empty()
}

/// How long the sequence high-water mark stays authoritative. Reorders on the transport happen
/// within milliseconds; a mark older than this is not evidence of anything, and trusting it
/// after a long gap (remote control off while the client kept counting) would reject half the
/// sequence space as "behind".
const SEQ_MARK_TTL_NS: u64 = 500_000_000;

/// The newest fast-channel sequence injected, and when it was seen.
#[derive(Debug, Default, Clone, Copy)]
struct SeqMark {
    mark: Option<(u16, u64)>,
}

impl SeqMark {
    /// Whether `seq` is behind the mark. A newer sequence, or any sequence once the mark has
    /// aged out, becomes the mark; a frame that was behind never moves it.
    fn behind(&mut self, seq: u16, now_ns: u64) -> bool {
        let behind = matches!(
            self.mark,
            Some((last, at)) if now_ns.saturating_sub(at) < SEQ_MARK_TTL_NS
                && !protocol::seq_is_newer(seq, last)
        );
        if !behind {
            self.mark = Some((seq, now_ns));
        }
        behind
    }
}

/// Whether frames sent before the newest button transition are judged late. On by default
/// everywhere; `SE_TUNE_OFF=input_order_by_client_time` turns it off on Windows.
fn order_by_client_time() -> bool {
    #[cfg(windows)]
    {
        crate::windows_utils::streamer::tune::on("input_order_by_client_time")
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// A press, a release or a cancel: the transitions a late frame must not undo.
fn is_button_transition(ev: &InputEvent) -> bool {
    matches!(
        ev,
        InputEvent::Pointer {
            phase: protocol::Phase::Down | protocol::Phase::Up | protocol::Phase::Cancel,
            ..
        }
    )
}

#[derive(Clone)]
pub struct InjectorTx {
    fast: Sender<Queued>,
    /// The consumer's own end, kept so a full queue can be relieved from the head: crossbeam
    /// has no ring-drop, but the channel is MPMC, so the producer can pop the oldest itself.
    fast_relief: Receiver<Queued>,
    reliable: Arc<Sender<Queued>>,
    /// A one-shot the injector also selects on. Its only other exit is both input channels
    /// disconnecting, and the sender clones live in peer-connection handlers that outlive the
    /// `SessionHandle`, so "drop the sender and join" would wait forever inside the task that
    /// removes the virtual display.
    stop: Sender<()>,
    telemetry: SharedTelemetry,
    offset: Arc<ClockOffset>,
    /// Arrival order across both queues, so the injector can keep it.
    arrival: Arc<AtomicU64>,
}

impl InjectorTx {
    /// A frame from the `fast`, `reliable` or `bulk` channel.
    #[inline]
    pub fn route(&self, ev: InputEvent, hot: bool, client_ns: u64, seq: Option<u16>) {
        self.enqueue(ev, hot, client_ns, seq, false);
    }

    /// A frame from the `motion` channel. It is unordered and fully reliable, so a delta there
    /// can arrive any time later (a retransmission after the RTO): its motion is applied, its
    /// button word never is. Buttons change only through explicit transitions.
    #[inline]
    pub fn route_motion(&self, ev: InputEvent, hot: bool, client_ns: u64, seq: Option<u16>) {
        self.enqueue(ev, hot, client_ns, seq, true);
    }

    fn enqueue(&self, ev: InputEvent, hot: bool, client_ns: u64, seq: Option<u16>, motion: bool) {
        let host_recv_ns = host_now_ns();
        if let Some(excess_ns) = self.offset.observe(client_ns, host_recv_ns) {
            self.telemetry.stages.input_recv.record(excess_ns);
        }
        // only a frame a fresher one supersedes may be dropped from the head of a full queue;
        // pen, touch, leave, wheel and zoom go in order with everything else
        let hot = hot && is_supersedable(&ev);
        if !hot && is_contact_sample(&ev) && self.reliable.len() >= CONTACT_BACKLOG {
            self.count(&self.telemetry.degradation.input_contact_stale_drops);
            return;
        }
        let q = Queued {
            arrival: self.arrival.fetch_add(1, Ordering::Relaxed),
            client_ns,
            ev,
            host_recv_ns,
            // kept whichever queue the frame lands on: a drag position on the reliable queue is
            // still ordered against the hover positions around it by this number
            seq,
            buttons_free: motion,
        };
        if hot {
            // newest wins: drop the head, not the tail. In a full queue the queued events are the
            // stale ones and the arriving one is where the pointer is.
            if let Err(TrySendError::Full(q)) = self.fast.try_send(q) {
                let _ = self.fast_relief.try_recv();
                if self.fast.try_send(q).is_err() {
                    self.count(&self.telemetry.degradation.input_queue_drops);
                    return;
                }
                self.count(&self.telemetry.degradation.input_queue_drops);
            }
        } else {
            let _ = self.reliable.send(q);
        }
    }

    #[inline]
    fn count(&self, c: &AtomicU64) {
        c.fetch_add(1, Ordering::Relaxed);
    }

    /// Tell the injector to leave. Idempotent, and never blocks: the channel holds one slot and
    /// a second call finds it full, which is the same instruction already in flight.
    pub fn shutdown(&self) {
        let _ = self.stop.try_send(());
    }

    pub fn release_all(&self) {
        use self::protocol::Lifecycle;
        let _ = self.reliable.send(Queued {
            arrival: 0,
            client_ns: 0,
            ev: InputEvent::Lifecycle(Lifecycle::Focus(false)),
            host_recv_ns: host_now_ns(),
            seq: None,
            buttons_free: false,
        });
    }
}

/// Which injector currently drives each display, so one that a renegotiation replaced cannot
/// release buttons its successor has pressed since: both post to the same OS button state.
struct DriverSlot {
    generation: u64,
    /// The successor's button word, kept current by its loop.
    buttons: Arc<std::sync::atomic::AtomicU16>,
}

fn drivers() -> &'static std::sync::Mutex<std::collections::HashMap<String, DriverSlot>> {
    static D: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, DriverSlot>>> =
        std::sync::OnceLock::new();
    D.get_or_init(Default::default)
}

/// Register a new injector as the one driving `display`; the newest always wins.
fn claim_display(display: &str) -> (u64, Arc<std::sync::atomic::AtomicU16>) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let generation = NEXT.fetch_add(1, Ordering::Relaxed);
    let buttons = Arc::new(std::sync::atomic::AtomicU16::new(0));
    drivers().lock_recover().insert(
        display.to_string(),
        DriverSlot {
            generation,
            buttons: Arc::clone(&buttons),
        },
    );
    (generation, buttons)
}

/// The buttons a newer injector driving `display` holds now, 0 when there is none. The
/// injector leaving releases only the others: releasing these would lift the successor's press
/// mid-drag.
fn successor_buttons(display: &str, generation: u64) -> u16 {
    drivers()
        .lock_recover()
        .get(display)
        .filter(|d| d.generation != generation)
        .map_or(0, |d| d.buttons.load(Ordering::Relaxed))
}

/// What names a display across a renegotiation and nothing else: Windows hands a
/// `\\.\DISPLAYn` name straight to the next display created, so there the stable
/// device-interface path is the key when the host recorded one. On macOS the name is the
/// display id, which is already that.
fn display_identity(client: &ClientProfile) -> Option<String> {
    #[cfg(windows)]
    if let Some(path) = client.device_path.as_ref() {
        return Some(format!("path:{path}"));
    }
    client.device_name.as_ref().map(|n| format!("name:{n}"))
}

/// Forget `display`'s entry if it is still this injector's.
fn leave_display(display: &str, generation: u64) {
    let mut d = drivers().lock_recover();
    if d.get(display).is_some_and(|s| s.generation == generation) {
        d.remove(display);
    }
}

pub fn spawn(client: ClientProfile, telemetry: SharedTelemetry) -> (InjectorTx, JoinHandle<()>) {
    let (fast_tx, fast_rx) = bounded::<Queued>(FAST_CAP);
    let fast_relief = fast_rx.clone();
    let (rel_tx, rel_rx) = unbounded::<Queued>();
    let rel_tx = Arc::new(rel_tx);
    client.live.attach_injector(Arc::downgrade(&rel_tx));
    let (stop_tx, stop_rx) = bounded::<()>(1);

    let thread_telemetry = Arc::clone(&telemetry);
    let live = Arc::clone(&client.live);
    let join = thread::Builder::new()
        .name("injector".into())
        .spawn(move || {
            backend::boost_thread();
            let display = display_identity(&client);
            let claim = display.as_deref().map(claim_display);
            let mut inj = backend::Injector::new(client);
            tprintln!("injector thread up ({})", backend::NAME);
            run_injector(
                &mut inj,
                &fast_rx,
                &rel_rx,
                &stop_rx,
                &live,
                &thread_telemetry,
                claim.as_ref().map(|(_, b)| b.as_ref()),
            );
            if let (Some(name), Some((generation, _))) = (display.as_deref(), &claim) {
                let theirs = successor_buttons(name, *generation);
                if theirs != 0 {
                    tprintln!(
                        "injector shutting down: a newer session on this display holds buttons \
                         {theirs:#x}; leaving those pressed"
                    );
                    inj.forget_buttons(theirs);
                }
                leave_display(name, *generation);
            }
            tprintln!("injector shutting down: releasing all held input");
            inj.release_all();
        })
        .expect("spawn injector thread");

    (
        InjectorTx {
            fast: fast_tx,
            fast_relief,
            reliable: rel_tx,
            stop: stop_tx,
            telemetry,
            offset: Arc::new(ClockOffset::default()),
            arrival: Arc::new(AtomicU64::new(0)),
        },
        join,
    )
}

/// What the injector loop drives: a backend, or a recorder in the tests.
trait Inject {
    fn dispatch(&mut self, ev: &InputEvent);
    /// The button word the backend has actually sent: what a button-free frame restates.
    fn buttons(&self) -> u16 {
        0
    }
    /// The shortest press this backend may be handed (see `ClickHold`); 0 for none.
    fn min_click_hold_ns(&self) -> u64 {
        0
    }
}

impl Inject for backend::Injector {
    fn dispatch(&mut self, ev: &InputEvent) {
        backend::Injector::dispatch(self, ev);
    }
    #[cfg(any(windows, target_os = "macos"))]
    fn buttons(&self) -> u16 {
        backend::Injector::buttons(self)
    }
    #[cfg(target_os = "macos")]
    fn min_click_hold_ns(&self) -> u64 {
        buttons::MIN_CLICK_HOLD_NS
    }
}

/// A frame past the gates, on its way to the backend.
struct Pending {
    ev: InputEvent,
    client_ns: u64,
    /// Its button word is not to be applied: it restates whatever the backend holds by the time
    /// it is dispatched.
    buttons_free: bool,
}

/// Hand a frame to the backend, with a button-free delta restating what the backend holds.
fn dispatch_pending<I: Inject>(inj: &mut I, mut p: Pending) {
    if p.buttons_free {
        if let InputEvent::MouseDelta { buttons, .. } = &mut p.ev {
            *buttons = inj.buttons();
        }
    }
    inj.dispatch(&p.ev);
}

/// Whether a frame has to stay in order with the mouse button state: everything that moves,
/// clicks, scrolls or lets go. Keys, text and clipboard do not wait behind a deferred release.
fn mouse_ordered(ev: &InputEvent) -> bool {
    matches!(
        ev,
        InputEvent::Pointer { .. }
            | InputEvent::PointerBatch { .. }
            | InputEvent::MouseDelta { .. }
            | InputEvent::Wheel { .. }
            | InputEvent::Zoom { .. }
            | InputEvent::Lifecycle(_)
            | InputEvent::Drag { .. }
            | InputEvent::Drop { .. }
    )
}

fn pointer_phase(ev: &InputEvent) -> Option<protocol::Phase> {
    match ev {
        InputEvent::Pointer { phase, .. } => Some(*phase),
        _ => None,
    }
}

/// The minimum press, without blocking the thread. A release that would end its press sooner
/// than the backend's minimum is parked with a deadline, and every mouse-ordered frame after it
/// parks behind it, so nothing reorders against the button state. A key arriving meanwhile
/// posts the release first rather than overtake it. The press is measured on the client's own
/// stamps where it sent them, so a real click replayed out of a backlog is not held again.
#[derive(Default)]
struct ClickHold {
    min_ns: u64,
    /// The last press: host time it was dispatched, its client stamp.
    press: Option<(u64, u64)>,
    /// Host time the parked release is due; 0 when nothing is parked.
    until_ns: u64,
    parked: std::collections::VecDeque<Pending>,
    /// The buffer `flush` drains from, kept so its allocation is reused.
    spare: std::collections::VecDeque<Pending>,
}

impl ClickHold {
    fn new(min_ns: u64) -> Self {
        Self {
            min_ns,
            ..Self::default()
        }
    }

    fn deadline(&self) -> Option<u64> {
        (self.until_ns != 0).then_some(self.until_ns)
    }

    fn deliver<I: Inject>(&mut self, inj: &mut I, p: Pending, now_ns: u64) {
        if self.until_ns != 0 {
            if mouse_ordered(&p.ev) {
                self.parked.push_back(p);
                return;
            }
            // a key never overtakes a parked mouse event: the release is posted with the
            // modifiers held at the time (Cmd+tap then Cmd up inside the hold must stay a
            // Cmd-click), so the hold gives way
            while self.until_ns != 0 {
                self.flush(inj, now_ns);
            }
        }
        match pointer_phase(&p.ev) {
            Some(protocol::Phase::Up | protocol::Phase::Cancel) if self.min_ns > 0 => {
                if let Some((pressed_ns, down_client_ns)) = self.press.take() {
                    let wait =
                        buttons::hold_remaining_ns(pressed_ns, now_ns, down_client_ns, p.client_ns)
                            .min(self.min_ns);
                    if wait > 0 {
                        self.until_ns = now_ns + wait;
                        self.parked.push_back(p);
                        return;
                    }
                }
            }
            Some(protocol::Phase::Down) => self.press = Some((now_ns, p.client_ns)),
            _ => {}
        }
        dispatch_pending(inj, p);
    }

    /// Post the parked release once it is due, then everything parked behind it, which may park
    /// again behind the next tap's release.
    fn release_due<I: Inject>(&mut self, inj: &mut I, now_ns: u64) {
        if self.until_ns == 0 || now_ns < self.until_ns {
            return;
        }
        self.flush(inj, now_ns);
    }

    /// Post the parked release now, whatever its deadline (on the way out).
    fn flush<I: Inject>(&mut self, inj: &mut I, now_ns: u64) {
        self.until_ns = 0;
        std::mem::swap(&mut self.parked, &mut self.spare);
        if let Some(up) = self.spare.pop_front() {
            dispatch_pending(inj, up);
        }
        while let Some(p) = self.spare.pop_front() {
            self.deliver(inj, p, now_ns);
        }
    }
}

/// The injector thread's loop: frames in arrival order, gated, then dispatched. Returns when
/// told to stop or when both queues close.
fn run_injector<I: Inject>(
    inj: &mut I,
    fast_rx: &Receiver<Queued>,
    rel_rx: &Receiver<Queued>,
    stop_rx: &Receiver<()>,
    live: &LiveInput,
    t: &SharedTelemetry,
    held_word: Option<&std::sync::atomic::AtomicU16>,
) {
    // highest fast-channel sequence number already injected, and when: the channel is unordered
    // with no retransmits, and replaying a swapped older position walks the cursor backwards
    let mut highest_seq = SeqMark::default();
    let tracing = trace_on();
    // a frame the client sent before the newest button transition already injected is late,
    // whichever channel it came on (no added wait: it only judges frames already here)
    let order_by_client = order_by_client_time();
    let mut last_button_ns: u64 = 0;
    // a Windows candidate: trace lines written by a thread of their own
    #[cfg(windows)]
    let trace_tx =
        if tracing && crate::windows_utils::streamer::tune::candidate("input_trace_thread") {
            spawn_trace_writer()
        } else {
            None
        };
    let mut held: Held = [None, None];
    let mut carry = DeltaCarry::default();
    let mut hold = ClickHold::new(inj.min_click_hold_ns());
    loop {
        // summed motion never waits for a frame that may not come
        if !carry.is_empty() && queues_empty(&held, fast_rx, rel_rx) {
            for ev in carry.drain() {
                let p = Pending {
                    ev,
                    client_ns: 0,
                    buttons_free: true,
                };
                hold.deliver(inj, p, host_now_ns());
            }
        }
        // arrival order on every backend: `select!` picks at random between two ready
        // queues, and a move injected after the Down it preceded restates the old button word
        let q = match next_in_arrival_order(&mut held, fast_rx, rel_rx, stop_rx, hold.deadline()) {
            Next::Frame(q) => q,
            Next::Timeout => {
                hold.release_due(inj, host_now_ns());
                if let Some(w) = held_word {
                    w.store(inj.buttons(), Ordering::Relaxed);
                }
                continue;
            }
            Next::Stop => break,
        };
        hold.release_due(inj, host_now_ns());
        // control may have gone off after the transport's gate let this through: a
        // press is not injected then, a release always is
        if !live.control_enabled() && !is_release(&q.ev) {
            continue;
        }
        let picked_up_ns = host_now_ns();
        let age_ns = picked_up_ns.saturating_sub(q.host_recv_ns);
        t.stages.input_queue.record(age_ns);
        if contact_sample_is_stale(&q.ev, age_ns) {
            t.degradation
                .input_contact_stale_drops
                .fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let stale = age_ns > MAX_FAST_AGE_NS;
        // a stale hover position is dropped only when a newer one is already queued: the
        // last position of a gesture always lands
        if stale && is_supersedable(&q.ev) && (held[0].is_some() || !fast_rx.is_empty()) {
            t.degradation
                .input_stale_drops
                .fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let mut buttons_free = q.buttons_free;
        let before_button = order_by_client && {
            if is_button_transition(&q.ev) && q.client_ns != 0 {
                last_button_ns = last_button_ns.max(q.client_ns);
            }
            q.client_ns != 0 && q.client_ns < last_button_ns
        };
        if before_button {
            if is_reorder_droppable(&q.ev) {
                t.degradation
                    .input_reorder_drops
                    .fetch_add(1, Ordering::Relaxed);
                continue;
            }
            // kept for its motion; its button word is older than the transition already injected
            buttons_free = true;
        }
        // Every frame that carries a sequence is ordered by it, whichever queue it is on. A
        // position older than one already injected is skipped (the newer one already landed,
        // and going back walks the cursor backwards); a delta is an increment and is kept, but
        // its button word is as old as it is.
        if let Some(seq) = q.seq {
            let behind = highest_seq.behind(seq, host_now_ns());
            if behind && is_reorder_droppable(&q.ev) {
                t.degradation
                    .input_reorder_drops
                    .fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if behind {
                buttons_free = true;
            }
        }
        // a backlog of relative motion is summed and injected once rather than replayed delta
        // by delta or dropped; a delta that changes the buttons (a chord) is not summed away
        if let InputEvent::MouseDelta {
            dx,
            dy,
            buttons,
            unadjusted,
        } = q.ev
        {
            let changes_buttons = !buttons_free && buttons != inj.buttons();
            if stale && !changes_buttons && !queues_empty(&held, fast_rx, rel_rx) {
                // raw and OS-curved counts take different paths on the host: never one sum
                if !carry.is_empty() && carry.unadjusted != unadjusted {
                    for ev in carry.drain() {
                        let p = Pending {
                            ev,
                            client_ns: 0,
                            buttons_free: true,
                        };
                        hold.deliver(inj, p, host_now_ns());
                    }
                }
                carry.add(dx, dy, unadjusted);
                t.degradation
                    .input_stale_drops
                    .fetch_add(1, Ordering::Relaxed);
                continue;
            }
        }
        if !carry.is_empty() {
            for ev in carry.drain() {
                let p = Pending {
                    ev,
                    client_ns: 0,
                    buttons_free: true,
                };
                hold.deliver(inj, p, host_now_ns());
            }
        }
        let kind = ev_kind(&q.ev);
        hold.deliver(
            inj,
            Pending {
                ev: q.ev,
                client_ns: q.client_ns,
                buttons_free,
            },
            host_now_ns(),
        );
        if let Some(w) = held_word {
            w.store(inj.buttons(), Ordering::Relaxed);
        }
        let done_ns = host_now_ns();
        t.stages
            .input_inject
            .record(done_ns.saturating_sub(q.host_recv_ns));
        if tracing {
            let rec = TraceRec {
                kind,
                recv_ns: q.host_recv_ns,
                queue_us: age_ns / 1_000,
                inject_us: done_ns.saturating_sub(q.host_recv_ns) / 1_000,
                wall_ms: wall_ms(),
                qdepth: fast_rx.len(),
            };
            #[cfg(windows)]
            match &trace_tx {
                Some(tx) => {
                    let _ = tx.try_send(rec);
                }
                None => rec.print(),
            }
            #[cfg(not(windows))]
            rec.print();
        }
    }
    // on the way out nothing stays parked or carried: the backend's release_all follows
    while hold.deadline().is_some() {
        hold.flush(inj, host_now_ns());
    }
    for ev in carry.drain() {
        dispatch_pending(
            inj,
            Pending {
                ev,
                client_ns: 0,
                buttons_free: true,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streamer::input::protocol::Phase;

    mod transport;

    fn pointer(phase: Phase) -> InputEvent {
        pointer_from(protocol::SRC_MOUSE, phase)
    }

    fn pointer_from(source: u8, phase: Phase) -> InputEvent {
        InputEvent::Pointer {
            source,
            id: 0,
            x: 0.0,
            y: 0.0,
            pressure: 0.0,
            tilt_x: 0.0,
            tilt_y: 0.0,
            twist: 0.0,
            w: 0.0,
            h: 0.0,
            buttons: 0,
            phase,
        }
    }

    /// A sender pair whose consumer is the test, not an injector thread.
    fn bare_tx(fast_cap: usize) -> (InjectorTx, Receiver<Queued>, Receiver<Queued>) {
        let (fast, fast_rx) = bounded::<Queued>(fast_cap);
        let (reliable, rel_rx) = unbounded::<Queued>();
        let (stop, _stop_rx) = bounded::<()>(1);
        let tx = InjectorTx {
            fast,
            fast_relief: fast_rx.clone(),
            reliable: Arc::new(reliable),
            stop,
            telemetry: crate::streamer::telemetry::SessionTelemetry::new_shared(),
            offset: Arc::new(ClockOffset::default()),
            arrival: Arc::new(AtomicU64::new(0)),
        };
        (tx, fast_rx, rel_rx)
    }

    #[test]
    fn a_full_fast_queue_drops_only_a_cursor_position() {
        let (tx, fast_rx, rel_rx) = bare_tx(1);
        tx.route(pointer(Phase::Move), true, 0, Some(1));
        // pen ink arriving on the fast channel while it is full keeps its place
        tx.route(
            pointer_from(protocol::SRC_PEN, Phase::Move),
            true,
            0,
            Some(2),
        );
        assert_eq!(fast_rx.len(), 1, "the cursor position was not displaced");
        assert_eq!(
            rel_rx.len(),
            1,
            "the pen sample went in order with the rest"
        );
        // a fresher cursor position still replaces the stale one
        tx.route(pointer(Phase::Move), true, 0, Some(3));
        assert_eq!(fast_rx.recv().unwrap().seq, Some(3));
    }

    fn wheel() -> InputEvent {
        InputEvent::Wheel {
            source: protocol::SRC_MOUSE,
            dx: 0.0,
            dy: 120.0,
            dz: 0.0,
            mode: 0,
        }
    }

    /// Under a backlog the fast queue drops its oldest cursor move, and nothing else changes
    /// order: a scroll that came between two moves is injected between them.
    #[test]
    fn frames_are_injected_in_the_order_they_arrived_across_both_queues() {
        let (tx, fast_rx, rel_rx) = bare_tx(2);
        let (_stop_tx, stop_rx) = bounded::<()>(1);
        tx.route(pointer(Phase::Move), true, 0, Some(1));
        tx.route(wheel(), true, 0, Some(2));
        tx.route(pointer(Phase::Move), true, 0, Some(3));
        tx.route(pointer(Phase::Move), true, 0, Some(4));
        // the fast queue held two; the first move was the one dropped
        let mut held: Held = [None, None];
        let order: Vec<(u64, bool)> = (0..3)
            .map(|_| {
                let Next::Frame(q) =
                    next_in_arrival_order(&mut held, &fast_rx, &rel_rx, &stop_rx, None)
                else {
                    panic!("no frame");
                };
                (q.arrival, matches!(q.ev, InputEvent::Wheel { .. }))
            })
            .collect();
        assert_eq!(order, vec![(1, true), (2, false), (3, false)]);
    }

    /// Old ink goes from the old end; a stroke's down, up and cancel never do.
    #[test]
    fn old_ink_is_dropped_from_the_old_end_and_strokes_stay_closed() {
        let pen = |phase| pointer_from(protocol::SRC_PEN, phase);
        let second = 1_000_000_000;
        assert!(contact_sample_is_stale(&pen(Phase::Move), second + 1));
        assert!(!contact_sample_is_stale(&pen(Phase::Move), second / 2));
        assert!(!contact_sample_is_stale(&pen(Phase::Down), 10 * second));
        assert!(!contact_sample_is_stale(&pen(Phase::Up), 10 * second));
        assert!(!contact_sample_is_stale(&pen(Phase::Cancel), 10 * second));
        assert!(!contact_sample_is_stale(&pointer(Phase::Move), 10 * second));
    }

    /// A stalled injector cannot grow the pen backlog without bound, and never loses a contact's
    /// down or up to it.
    #[test]
    fn a_stalled_pen_backlog_is_bounded_and_keeps_its_downs_and_ups() {
        let (tx, _fast_rx, rel_rx) = bare_tx(2);
        tx.route(pointer_from(protocol::SRC_PEN, Phase::Down), false, 0, None);
        for _ in 0..(CONTACT_BACKLOG + 100) {
            tx.route(pointer_from(protocol::SRC_PEN, Phase::Move), true, 0, None);
        }
        tx.route(pointer_from(protocol::SRC_PEN, Phase::Up), false, 0, None);
        assert_eq!(
            rel_rx.len(),
            CONTACT_BACKLOG + 1,
            "bounded, with the up kept"
        );
        let last = rel_rx.try_iter().last().unwrap();
        assert!(matches!(
            last.ev,
            InputEvent::Pointer {
                phase: Phase::Up,
                ..
            }
        ));
    }

    /// Only a release passes once control is off, whatever the transport let through before.
    #[test]
    fn with_control_off_only_releases_are_injected() {
        assert!(is_release(&pointer(Phase::Up)));
        assert!(is_release(&InputEvent::Lifecycle(
            protocol::Lifecycle::Focus(false)
        )));
        assert!(!is_release(&pointer(Phase::Down)));
        assert!(!is_release(&pointer(Phase::Move)));
        assert!(!is_release(&wheel()));
    }

    #[test]
    fn turning_control_off_lets_go_of_what_is_held() {
        let live = LiveInput::shared(true, PointerScope::All);
        let (tx, rx) = unbounded::<Queued>();
        let tx = Arc::new(tx);
        live.attach_injector(Arc::downgrade(&tx));

        live.set_control_enabled(false);
        let q = rx.try_recv().expect("a release was queued");
        assert!(matches!(
            q.ev,
            InputEvent::Lifecycle(protocol::Lifecycle::Focus(false))
        ));
        live.set_control_enabled(false);
        assert!(
            rx.try_recv().is_err(),
            "only the true-to-false edge releases"
        );

        live.set_control_enabled(true);
        drop(tx);
        live.set_control_enabled(false);
        assert_eq!(
            live.release_to.lock().unwrap().len(),
            0,
            "a finished session's queue is forgotten, not kept open"
        );
    }

    #[test]
    fn only_a_hover_position_may_be_dropped_for_age() {
        assert!(is_supersedable(&pointer(Phase::Move)));
        // an increment: dropping it loses the motion
        assert!(!is_supersedable(&InputEvent::MouseDelta {
            dx: 1,
            dy: 1,
            buttons: 0,
            unadjusted: false,
        }));
        // a drag's positions are its path
        let drag = mouse_at(Phase::Move, 0.5, protocol::btn::PRIMARY);
        assert!(!is_supersedable(&drag));
        assert!(
            is_reorder_droppable(&drag),
            "but never replayed behind a newer one"
        );
        assert!(!is_supersedable(&pointer(Phase::Down)));
        assert!(!is_supersedable(&pointer(Phase::Up)));
        assert!(!is_supersedable(&InputEvent::Key {
            down: true,
            repeat: false,
            mods: 0,
            code: "KeyA".into(),
            key: "a".into(),
        }));
    }

    fn batch(source: u8) -> InputEvent {
        InputEvent::PointerBatch {
            source,
            id: 1,
            buttons: 0,
            samples: vec![protocol::MoveSample {
                x: 0.1,
                y: 0.1,
                pressure: 0.5,
                tilt_x: 0.0,
                tilt_y: 0.0,
                twist: 0.0,
            }],
            predicted: 0,
        }
    }

    /// A stroke is a shape, so a late pen or touch sample is still the right ink; a late cursor
    /// position is the wrong place. The age gate has to tell the two apart.
    #[test]
    fn ink_is_never_dropped_for_age_but_a_cursor_is() {
        assert!(is_supersedable(&batch(protocol::SRC_MOUSE)));
        assert!(!is_supersedable(&batch(protocol::SRC_PEN)));
        assert!(!is_supersedable(&batch(protocol::SRC_TOUCH)));
        assert!(is_supersedable(&pointer_from(
            protocol::SRC_MOUSE,
            Phase::Move
        )));
        assert!(!is_supersedable(&pointer_from(
            protocol::SRC_PEN,
            Phase::Move
        )));
        assert!(!is_supersedable(&pointer_from(
            protocol::SRC_TOUCH,
            Phase::Move
        )));
    }

    /// The age gate and the reorder gate ask different questions. A relative delta is redundant
    /// with its successors, so it may be dropped for age, but it is an increment and increments
    /// commute, so it is never dropped for order: that motion has no other source.
    #[test]
    fn a_late_relative_delta_is_kept_where_a_late_absolute_position_is_dropped() {
        let delta = InputEvent::MouseDelta {
            dx: 3,
            dy: -2,
            buttons: 0,
            unadjusted: true,
        };
        assert!(!is_supersedable(&delta), "never dropped for age either");
        assert!(!is_reorder_droppable(&delta), "never droppable for order");

        // an absolute cursor position is last-value-wins; ink and state transitions are never gated
        assert!(is_reorder_droppable(&pointer_from(
            protocol::SRC_MOUSE,
            Phase::Move
        )));
        assert!(is_reorder_droppable(&batch(protocol::SRC_MOUSE)));
        assert!(!is_reorder_droppable(&batch(protocol::SRC_PEN)));
        assert!(!is_reorder_droppable(&pointer_from(
            protocol::SRC_MOUSE,
            Phase::Down
        )));
    }

    #[test]
    fn carried_motion_is_injected_whole_in_wire_sized_steps() {
        let mut c = DeltaCarry::default();
        assert!(c.is_empty());
        for _ in 0..3 {
            c.add(30_000, -20_000, true);
        }
        let out: Vec<InputEvent> = c.drain().collect();
        assert!(c.is_empty(), "drained");
        let (mut sx, mut sy) = (0i32, 0i32);
        for ev in &out {
            match ev {
                InputEvent::MouseDelta {
                    dx,
                    dy,
                    buttons,
                    unadjusted,
                } => {
                    sx += *dx as i32;
                    sy += *dy as i32;
                    assert_eq!(*buttons, 0, "button-free: restated at dispatch");
                    assert!(*unadjusted);
                }
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(
            (sx, sy),
            (90_000, -60_000),
            "no motion lost to the i16 range"
        );
        assert_eq!(out.len(), 3);
    }

    /// Records what the loop dispatches, taking `cost` per event like a slow OS call, and keeps
    /// the button word a backend would hold.
    struct Recorder {
        out: Vec<(u64, InputEvent)>,
        cost: std::time::Duration,
        buttons: u16,
        hold_ns: u64,
        /// How long a `Slow` key takes to dispatch, to stall the loop on purpose.
        slow_key: std::time::Duration,
    }

    impl Recorder {
        fn new(cost: std::time::Duration) -> Self {
            Self {
                out: Vec::new(),
                cost,
                buttons: 0,
                hold_ns: 0,
                slow_key: std::time::Duration::ZERO,
            }
        }
    }

    impl Inject for Recorder {
        fn dispatch(&mut self, ev: &InputEvent) {
            self.out.push((host_now_ns(), ev.clone()));
            match ev {
                InputEvent::Pointer {
                    phase: p @ (Phase::Down | Phase::Up | Phase::Cancel),
                    buttons,
                    ..
                } => self.buttons = buttons::transition_word(*p, *buttons),
                InputEvent::Pointer { buttons, .. }
                | InputEvent::PointerBatch { buttons, .. }
                | InputEvent::MouseDelta { buttons, .. } => self.buttons = *buttons,
                InputEvent::Key { code, .. } if code.as_str() == "Slow" => {
                    std::thread::sleep(self.slow_key)
                }
                _ => {}
            }
            if !self.cost.is_zero() {
                std::thread::sleep(self.cost);
            }
        }
        fn buttons(&self) -> u16 {
            self.buttons
        }
        fn min_click_hold_ns(&self) -> u64 {
            self.hold_ns
        }
    }

    type Recorded = Vec<(u64, InputEvent)>;

    /// The pieces of `spawn` with a recorder in place of the backend.
    fn recording_injector(cost: std::time::Duration) -> (InjectorTx, thread::JoinHandle<Recorded>) {
        recording_injector_with(Recorder::new(cost))
    }

    fn recording_injector_with(mut rec: Recorder) -> (InjectorTx, thread::JoinHandle<Recorded>) {
        let (fast_tx, fast_rx) = bounded::<Queued>(FAST_CAP);
        let (rel_tx, rel_rx) = unbounded::<Queued>();
        let (stop_tx, stop_rx) = bounded::<()>(1);
        let telemetry = crate::streamer::telemetry::SessionTelemetry::new_shared();
        let tx = InjectorTx {
            fast: fast_tx,
            fast_relief: fast_rx.clone(),
            reliable: Arc::new(rel_tx),
            stop: stop_tx,
            telemetry: Arc::clone(&telemetry),
            offset: Arc::new(ClockOffset::default()),
            arrival: Arc::new(AtomicU64::new(0)),
        };
        let join = thread::spawn(move || {
            let live = LiveInput::default();
            run_injector(
                &mut rec, &fast_rx, &rel_rx, &stop_rx, &live, &telemetry, None,
            );
            rec.out
        });
        (tx, join)
    }

    fn mouse_at(phase: Phase, x: f32, buttons: u16) -> InputEvent {
        let mut ev = pointer(phase);
        if let InputEvent::Pointer {
            x: px, buttons: b, ..
        } = &mut ev
        {
            *px = x;
            *b = buttons;
        }
        ev
    }

    fn key(code: &str, down: bool) -> InputEvent {
        InputEvent::Key {
            down,
            repeat: false,
            mods: 0,
            code: code.into(),
            key: "".into(),
        }
    }

    /// What must survive: every state transition in order, all relative motion, every drag
    /// position, and the last hover position.
    fn summarise(evs: &Recorded) -> (Vec<String>, (i32, i32), usize, Option<u32>) {
        let mut transitions = Vec::new();
        let mut motion = (0i32, 0i32);
        let mut drag = 0;
        let mut last_hover = None;
        for (_, ev) in evs {
            match ev {
                InputEvent::Key { down, code, .. } => {
                    transitions.push(format!("{code}{}", if *down { "v" } else { "^" }))
                }
                InputEvent::Pointer {
                    phase: p @ (Phase::Down | Phase::Up),
                    ..
                } => transitions.push(format!("{p:?}")),
                InputEvent::Wheel { dy, .. } => transitions.push(format!("wheel{dy}")),
                InputEvent::MouseDelta { dx, dy, .. } => {
                    motion.0 += *dx as i32;
                    motion.1 += *dy as i32;
                }
                InputEvent::Pointer {
                    phase: Phase::Move,
                    x,
                    buttons,
                    ..
                } => {
                    if *buttons != 0 {
                        drag += 1;
                    } else {
                        last_hover = Some((*x * 100_000.0).round() as u32);
                    }
                }
                _ => {}
            }
        }
        (transitions, motion, drag, last_hover)
    }

    type Frames = Vec<(bool, InputEvent)>;

    /// A mixed burst as the transport tasks hand it over: hover moves and relative motion on the
    /// fast side, clicks with a drag between, keys and wheel on the reliable side.
    fn burst(n: usize) -> (Frames, Frames) {
        let mut fast = Vec::new();
        let mut reliable = Vec::new();
        for i in 0..n {
            let x = (i as f32 + 1.0) / 100_000.0;
            match i % 10 {
                0..=3 => fast.push((true, mouse_at(Phase::Move, x, 0))),
                4 | 5 => fast.push((
                    true,
                    InputEvent::MouseDelta {
                        dx: 3,
                        dy: -1,
                        buttons: 0,
                        unadjusted: true,
                    },
                )),
                6 => reliable.push((false, mouse_at(Phase::Down, x, protocol::btn::PRIMARY))),
                7 => reliable.push((true, mouse_at(Phase::Move, x, protocol::btn::PRIMARY))),
                8 => reliable.push((false, mouse_at(Phase::Up, x, 0))),
                _ => {
                    reliable.push((false, key("KeyA", true)));
                    reliable.push((false, key("KeyA", false)));
                    reliable.push((true, wheel()));
                }
            }
        }
        // the last thing the user did is a hover move: it must land
        fast.push((true, mouse_at(Phase::Move, 0.999, 0)));
        (fast, reliable)
    }

    fn check_burst(out: &Recorded, n: usize) {
        let (transitions, motion, drag, last_hover) = summarise(out);
        let cycles = n / 10;
        let mut want = Vec::new();
        for _ in 0..cycles {
            want.extend(["Down", "Up", "KeyAv", "KeyA^", "wheel120"].map(String::from));
        }
        assert_eq!(
            transitions, want,
            "every press, release, key and wheel, in order"
        );
        assert_eq!(
            motion,
            (cycles as i32 * 2 * 3, -(cycles as i32) * 2),
            "all relative motion"
        );
        assert_eq!(drag, cycles, "every drag position");
        assert_eq!(last_hover, Some(99_900), "the final position landed");
    }

    struct BurstResult {
        dispatched: usize,
        /// Route to dispatch, per frame that was dispatched as itself.
        latency_us: Vec<u64>,
    }

    /// Two producers (the fast and reliable transport tasks), each pacing its frames `pace`
    /// apart, into an injector whose every dispatch costs `cost`.
    fn run_burst(cost: std::time::Duration, pace: std::time::Duration) -> BurstResult {
        const N: usize = 1000;
        let (tx, join) = recording_injector(cost);
        let (fast, reliable) = burst(N);
        let routed: Arc<std::sync::Mutex<Vec<u64>>> = Default::default();
        let producer = |frames: Frames| {
            let tx = tx.clone();
            let routed = Arc::clone(&routed);
            thread::spawn(move || {
                let mut stamps = Vec::with_capacity(frames.len());
                for (hot, ev) in frames {
                    stamps.push(host_now_ns());
                    tx.route(ev, hot, 0, None);
                    if !pace.is_zero() {
                        thread::sleep(pace);
                    }
                }
                routed.lock().unwrap().extend(stamps);
            })
        };
        let a = producer(fast);
        let b = producer(reliable);
        a.join().unwrap();
        b.join().unwrap();
        drop(tx);
        let out = join.join().unwrap();
        check_burst(&out, N);
        let mut routed = routed.lock().unwrap().clone();
        routed.sort_unstable();
        // an upper bound per dispatch: the newest route at or before it
        let latency_us = out
            .iter()
            .filter_map(|(at, _)| {
                let i = routed.partition_point(|r| r <= at);
                (i > 0).then(|| (at - routed[i - 1]) / 1_000)
            })
            .collect();
        BurstResult {
            dispatched: out.len(),
            latency_us,
        }
    }

    fn pct(v: &mut [u64], p: f64) -> u64 {
        v.sort_unstable();
        v[((v.len() - 1) as f64 * p).round() as usize]
    }

    /// The burst injected as fast as it comes, and paced at 1 kHz per producer: nothing that
    /// must arrive is lost or reordered. `--nocapture` prints the queue latency.
    #[test]
    fn a_burst_loses_no_transition_motion_or_final_position() {
        for pace in [
            std::time::Duration::ZERO,
            std::time::Duration::from_millis(1),
        ] {
            let mut r = run_burst(std::time::Duration::ZERO, pace);
            let (p50, p99) = (pct(&mut r.latency_us, 0.5), pct(&mut r.latency_us, 0.99));
            eprintln!(
                "input burst pace={pace:?}: {} dispatched, route->dispatch p50 {p50} us p99 {p99} us",
                r.dispatched
            );
        }
    }

    /// The same burst into an injector whose every OS call takes 2 ms, so the queues back up past
    /// the staleness limit: hover positions are dropped, relative motion is summed, and still
    /// nothing that must arrive is lost.
    #[test]
    fn a_stalled_injector_drops_only_superseded_hover_positions() {
        let r = run_burst(
            std::time::Duration::from_millis(2),
            std::time::Duration::ZERO,
        );
        eprintln!(
            "input burst into a 2 ms injector: {} dispatched",
            r.dispatched
        );
        assert!(
            r.dispatched < 1300,
            "{} dispatches: the backlog was replayed",
            r.dispatched
        );
    }

    fn delta(dx: i16, buttons: u16) -> InputEvent {
        InputEvent::MouseDelta {
            dx,
            dy: 0,
            buttons,
            unadjusted: true,
        }
    }

    /// The button word every dispatched delta carried, in order.
    fn delta_words(out: &Recorded) -> Vec<u16> {
        out.iter()
            .filter_map(|(_, ev)| match ev {
                InputEvent::MouseDelta { buttons, .. } => Some(*buttons),
                _ => None,
            })
            .collect()
    }

    const PAST_GUARD: std::time::Duration = std::time::Duration::from_millis(300);

    /// A delta on the `motion` channel (unordered, reliable) can be retransmitted after the RTO
    /// and land after the release it preceded, or after the press it preceded. Past the 250 ms
    /// restate guard its word would re-press a released button (stuck) or release a drag: it
    /// must restate what is held instead. The same late delta from `fast` (an older page, which
    /// still recovers a missed press or release that way) keeps its word.
    #[test]
    fn a_late_motion_delta_never_presses_or_releases() {
        let p = protocol::btn::PRIMARY;
        let (tx, join) = recording_injector(std::time::Duration::ZERO);
        // drag, stop, release; the drag's last delta arrives after the release
        tx.route(mouse_at(Phase::Down, 0.5, p), false, 0, None);
        tx.route_motion(delta(2, p), true, 0, None);
        tx.route(mouse_at(Phase::Up, 0.5, 0), false, 0, None);
        thread::sleep(PAST_GUARD);
        tx.route_motion(delta(2, p), true, 0, None);
        // press, then a delta sent before the press arrives mid-drag
        thread::sleep(std::time::Duration::from_millis(20));
        tx.route(mouse_at(Phase::Down, 0.5, p), false, 0, None);
        thread::sleep(PAST_GUARD);
        tx.route_motion(delta(2, 0), true, 0, None);
        tx.route(mouse_at(Phase::Up, 0.5, 0), false, 0, None);
        // an older page's fast-channel delta keeps its word
        thread::sleep(PAST_GUARD);
        tx.route(delta(2, p), true, 0, None);
        drop(tx);
        let out = join.join().unwrap();
        assert_eq!(
            delta_words(&out),
            vec![p, 0, p, p],
            "motion deltas restate the held word; a fast one keeps its own"
        );
    }

    /// Ordering by sequence through `route` and the loop: a drag position behind one already
    /// injected is skipped, and a late delta keeps its motion but not its old button word.
    #[test]
    fn a_frame_behind_the_sequence_is_skipped_or_restated_through_the_loop() {
        let p = protocol::btn::PRIMARY;
        let (tx, join) = recording_injector(std::time::Duration::ZERO);
        tx.route(mouse_at(Phase::Down, 0.1, p), false, 0, None);
        tx.route(mouse_at(Phase::Move, 0.3, p), true, 0, Some(11));
        // sent before the one above, landed after it
        tx.route(mouse_at(Phase::Move, 0.2, p), true, 0, Some(10));
        // an older page's delta sent before the press, landed mid-drag
        tx.route(delta(5, 0), true, 0, Some(9));
        drop(tx);
        let out = join.join().unwrap();
        let drag: Vec<u32> = out
            .iter()
            .filter_map(|(_, ev)| match ev {
                InputEvent::Pointer {
                    phase: Phase::Move,
                    x,
                    ..
                } => Some((*x * 10.0).round() as u32),
                _ => None,
            })
            .collect();
        assert_eq!(
            drag,
            vec![3],
            "the older drag position is not replayed backwards"
        );
        assert_eq!(
            delta_words(&out),
            vec![p],
            "kept, and it does not release the drag"
        );
    }

    fn labels(out: &Recorded) -> Vec<String> {
        out.iter()
            .map(|(_, ev)| match ev {
                InputEvent::Pointer { phase, .. } => format!("{phase:?}"),
                InputEvent::Key { .. } => "Key".into(),
                InputEvent::MouseDelta { .. } => "Delta".into(),
                _ => "other".into(),
            })
            .collect()
    }

    fn hold_recorder() -> (InjectorTx, thread::JoinHandle<Recorded>) {
        let mut rec = Recorder::new(std::time::Duration::ZERO);
        rec.hold_ns = buttons::MIN_CLICK_HOLD_NS;
        recording_injector_with(rec)
    }

    /// A tap's release is held for the minimum press without stopping the thread, and a mouse
    /// frame behind it waits for it. A real click replayed out of a backlog (its client stamps
    /// 100 ms apart) is not held again.
    #[test]
    fn a_tap_release_is_deferred_and_mouse_frames_wait_behind_it() {
        let (tx, join) = hold_recorder();
        let t0 = 1_000_000_000u64;
        tx.route(
            mouse_at(Phase::Down, 0.5, protocol::btn::PRIMARY),
            false,
            t0,
            None,
        );
        tx.route(mouse_at(Phase::Up, 0.5, 0), false, t0 + 1_000_000, None);
        tx.route(mouse_at(Phase::Move, 0.7, 0), true, 0, None);
        thread::sleep(std::time::Duration::from_millis(80));
        let t1 = 2_000_000_000u64;
        tx.route(
            mouse_at(Phase::Down, 0.5, protocol::btn::PRIMARY),
            false,
            t1,
            None,
        );
        tx.route(mouse_at(Phase::Up, 0.5, 0), false, t1 + 100_000_000, None);
        thread::sleep(std::time::Duration::from_millis(20));
        drop(tx);
        let out = join.join().unwrap();
        assert_eq!(labels(&out), ["Down", "Up", "Move", "Down", "Up"]);
        let at = |i: usize| out[i].0;
        let ms = 1_000_000;
        assert!(
            at(1) - at(0) >= buttons::MIN_CLICK_HOLD_NS - ms,
            "the tap was held {} ms",
            (at(1) - at(0)) / ms
        );
        assert!(at(2) >= at(1), "the move went ahead of the release");
        assert!(
            at(4) - at(3) < 10 * ms,
            "a real click was held again: {} ms",
            (at(4) - at(3)) / ms
        );
    }

    /// A key never overtakes a parked release: Cmd+tap with Cmd let go inside the hold must
    /// still post the release while Cmd is down. The key is not held up either: the release is
    /// posted early, at once.
    #[test]
    fn a_key_posts_a_parked_release_first() {
        let (tx, join) = hold_recorder();
        let t0 = 1_000_000_000u64;
        tx.route(
            mouse_at(Phase::Down, 0.5, protocol::btn::PRIMARY),
            false,
            t0,
            None,
        );
        tx.route(mouse_at(Phase::Up, 0.5, 0), false, t0 + 1_000_000, None);
        tx.route(key("MetaLeft", false), false, 0, None);
        thread::sleep(std::time::Duration::from_millis(80));
        drop(tx);
        let out = join.join().unwrap();
        assert_eq!(labels(&out), ["Down", "Up", "Key"]);
        let ms = 1_000_000;
        assert!(
            out[2].0 - out[0].0 < 20 * ms,
            "the key waited {} ms",
            (out[2].0 - out[0].0) / ms
        );
    }

    /// A frame the client sent before a press is ordered ahead of it when both are waiting, and
    /// dropped (a position) or kept button-free (a delta) when it lands after the press.
    #[test]
    fn a_frame_sent_before_a_press_is_ordered_or_judged_late() {
        let (tx, fast_rx, rel_rx) = bare_tx(8);
        let (_stop_tx, stop_rx) = bounded::<()>(1);
        tx.route(
            mouse_at(Phase::Down, 0.5, protocol::btn::PRIMARY),
            false,
            200,
            None,
        );
        tx.route(mouse_at(Phase::Move, 0.4, 0), true, 100, None);
        let mut held: Held = [None, None];
        let Next::Frame(first) =
            next_in_arrival_order(&mut held, &fast_rx, &rel_rx, &stop_rx, None)
        else {
            panic!("no frame");
        };
        assert!(
            matches!(
                first.ev,
                InputEvent::Pointer {
                    phase: Phase::Move,
                    ..
                }
            ),
            "the client sent the move first"
        );

        let (tx, join) = recording_injector(std::time::Duration::ZERO);
        let p = protocol::btn::PRIMARY;
        tx.route(mouse_at(Phase::Down, 0.5, p), false, 200, None);
        // the injector must have taken the press before the stale move arrives; a busy test run
        // can hold its thread off for longer than a frame
        thread::sleep(std::time::Duration::from_millis(150));
        tx.route(mouse_at(Phase::Move, 0.4, 0), true, 100, None);
        tx.route(delta(3, 0), false, 150, None);
        drop(tx);
        let out = join.join().unwrap();
        assert_eq!(
            labels(&out),
            ["Down", "Delta"],
            "the late position is dropped"
        );
        assert_eq!(
            delta_words(&out),
            vec![p],
            "the late delta keeps its motion, not its word"
        );
    }

    /// After a long gap the client's counter can be half the sequence space away from the mark;
    /// the loop must not reject every position until it wraps.
    #[test]
    fn positions_flow_again_after_a_long_gap_in_the_sequence() {
        let (tx, join) = recording_injector(std::time::Duration::ZERO);
        tx.route(mouse_at(Phase::Move, 0.1, 0), true, 0, Some(10));
        thread::sleep(std::time::Duration::from_millis(600));
        tx.route(
            mouse_at(Phase::Move, 0.2, 0),
            true,
            0,
            Some(10u16.wrapping_add(40_000)),
        );
        drop(tx);
        let out = join.join().unwrap();
        assert_eq!(labels(&out), ["Move", "Move"]);
    }

    /// Raw and OS-curved counts take different paths on the host, so a backlog holding both is
    /// never summed into one delta.
    #[test]
    fn carried_raw_and_curved_motion_are_not_summed_together() {
        let mut rec = Recorder::new(std::time::Duration::ZERO);
        rec.slow_key = std::time::Duration::from_millis(80);
        let (tx, join) = recording_injector_with(rec);
        tx.route(mouse_at(Phase::Move, 0.5, 0), true, 0, Some(10));
        thread::sleep(std::time::Duration::from_millis(20));
        tx.route(key("Slow", true), false, 0, None);
        thread::sleep(std::time::Duration::from_millis(5));
        tx.route_motion(delta(3, 0), true, 0, None);
        let mut curved = delta(4, 0);
        if let InputEvent::MouseDelta { unadjusted, .. } = &mut curved {
            *unadjusted = false;
        }
        tx.route_motion(curved, true, 0, None);
        tx.route(mouse_at(Phase::Move, 0.4, 0), true, 0, Some(9));
        thread::sleep(std::time::Duration::from_millis(200));
        drop(tx);
        let out = join.join().unwrap();
        let deltas: Vec<(i16, bool)> = out
            .iter()
            .filter_map(|(_, ev)| match ev {
                InputEvent::MouseDelta { dx, unadjusted, .. } => Some((*dx, *unadjusted)),
                _ => None,
            })
            .collect();
        assert_eq!(deltas, vec![(3, true), (4, false)]);
    }

    /// A renegotiation replaces a display's injector. The one leaving must not release buttons
    /// its successor holds; with no successor, or one holding nothing, it releases as before.
    #[test]
    fn a_superseded_injector_leaves_its_successors_buttons_alone() {
        let p = protocol::btn::PRIMARY;
        let s = protocol::btn::SECONDARY;
        let display = "test-display-supersede";
        let (old, _) = claim_display(display);
        assert_eq!(successor_buttons(display, old), 0, "no successor yet");
        let (new, new_buttons) = claim_display(display);
        assert_eq!(
            successor_buttons(display, old),
            0,
            "the successor holds nothing"
        );
        new_buttons.store(p, Ordering::Relaxed);
        assert_eq!(
            successor_buttons(display, old),
            p,
            "the successor is mid-drag"
        );
        assert_eq!(successor_buttons(display, new), 0, "never about itself");
        // the old injector held both: it releases secondary and leaves primary to the successor
        assert_eq!((p | s) & !successor_buttons(display, old), s);
        // another display is someone else's, whatever it holds
        assert_eq!(successor_buttons("test-display-other", old), 0);
        leave_display(display, old);
        assert_eq!(
            successor_buttons(display, old),
            p,
            "leaving does not remove the successor"
        );
        leave_display(display, new);
        assert_eq!(successor_buttons(display, old), 0);
    }

    /// A Windows display name is a slot handed to the next display created, so a display with a
    /// recorded device path is keyed by the path; the name is only the fallback.
    #[test]
    #[cfg_attr(not(windows), allow(unused_mut))]
    fn a_display_is_keyed_by_its_stable_identity() {
        let mut c = ClientProfile {
            device_name: Some("\\\\.\\DISPLAY9".into()),
            ..ClientProfile::default()
        };
        assert_eq!(
            display_identity(&c).as_deref(),
            Some("name:\\\\.\\DISPLAY9")
        );
        #[cfg(windows)]
        {
            c.device_path = Some("\\\\?\\DISPLAY#VDD#1".into());
            assert_eq!(
                display_identity(&c).as_deref(),
                Some("path:\\\\?\\DISPLAY#VDD#1")
            );
        }
        c.device_name = None;
        #[cfg(windows)]
        assert!(
            display_identity(&c).is_some(),
            "the path alone still identifies it"
        );
        #[cfg(not(windows))]
        assert!(display_identity(&c).is_none());
    }

    /// Motion summed out of a backlog is injected as soon as the queues drain, even when every
    /// frame after it is dropped, not when the next input happens to arrive.
    #[test]
    fn carried_motion_is_injected_when_the_queue_drains() {
        let mut rec = Recorder::new(std::time::Duration::ZERO);
        rec.slow_key = std::time::Duration::from_millis(80);
        let (tx, join) = recording_injector_with(rec);
        tx.route(mouse_at(Phase::Move, 0.5, 0), true, 0, Some(10));
        thread::sleep(std::time::Duration::from_millis(20));
        tx.route(key("Slow", true), false, 0, None);
        thread::sleep(std::time::Duration::from_millis(5));
        // both wait behind the slow key: the delta goes stale with a frame behind it, and that
        // frame is behind the sequence and dropped
        tx.route_motion(delta(7, protocol::btn::PRIMARY), true, 0, None);
        tx.route(mouse_at(Phase::Move, 0.4, 0), true, 0, Some(9));
        thread::sleep(std::time::Duration::from_millis(200));
        let stop_requested = host_now_ns();
        drop(tx);
        let out = join.join().unwrap();
        let carried: Vec<(u64, i16, u16)> = out
            .iter()
            .filter_map(|(at, ev)| match ev {
                InputEvent::MouseDelta { dx, buttons, .. } => Some((*at, *dx, *buttons)),
                _ => None,
            })
            .collect();
        assert_eq!(carried.len(), 1, "{carried:?}");
        let (at, dx, buttons) = carried[0];
        assert_eq!(dx, 7, "no motion lost");
        assert_eq!(buttons, 0, "carried motion is button-free");
        assert!(
            stop_requested - at > 50_000_000,
            "the motion waited {} ms for the next frame",
            (stop_requested - at) / 1_000_000
        );
    }

    /// The high-water mark may only move forward: advancing it from a frame that was itself
    /// behind walks it backwards and disarms the gate for everything in between.
    #[test]
    fn only_a_newer_sequence_advances_the_high_water_mark() {
        let mut m = SeqMark::default();
        let t = 1_000;
        assert!(!m.behind(10, t));
        assert!(!m.behind(11, t));
        assert!(m.behind(9, t), "9 is behind 11");
        assert_eq!(
            m.mark.map(|x| x.0),
            Some(11),
            "a late frame must not move the mark"
        );
        assert!(
            m.behind(11, t),
            "the mark itself is not newer than the mark"
        );
        assert!(!m.behind(12, t));
        assert_eq!(m.mark.map(|x| x.0), Some(12));
    }

    /// After a gap (remote control off while the client kept counting) the client's counter can
    /// be half the space away; a mark that old must not call everything behind.
    #[test]
    fn a_stale_high_water_mark_does_not_reject_the_sequence_space() {
        let mut m = SeqMark::default();
        assert!(!m.behind(10, 0));
        // 40 000 frames on, `seq_is_newer` reads it as behind
        let far = 10u16.wrapping_add(40_000);
        assert!(!protocol::seq_is_newer(far, 10));
        assert!(m.behind(far, 100_000_000), "a fresh mark still gates");
        assert!(
            !m.behind(far, SEQ_MARK_TTL_NS + 1),
            "an aged-out mark does not"
        );
        assert_eq!(
            m.mark.map(|x| x.0),
            Some(far),
            "and the new frame becomes the mark"
        );
    }

    #[test]
    fn sequence_comparison_survives_the_u16_wrap() {
        assert!(protocol::seq_is_newer(2, 1));
        assert!(!protocol::seq_is_newer(1, 2));
        assert!(!protocol::seq_is_newer(7, 7));
        // 0 follows 65535
        assert!(protocol::seq_is_newer(0, u16::MAX));
        assert!(!protocol::seq_is_newer(u16::MAX, 0));
        // half a space apart is the documented limit; beyond it the sign flips, which is why
        // the gate only ever compares consecutive fast-channel frames
        assert!(protocol::seq_is_newer(3, u16::MAX - 3));
    }

    #[test]
    fn the_offset_estimator_reports_excess_delay_over_its_best_sample() {
        let c = ClockOffset::default();
        // an unstamped frame contributes nothing and is not measured
        assert_eq!(c.observe(0, 1_000), None);
        // the first sample is by definition the best one seen
        assert_eq!(c.observe(1_000, 6_000), Some(0));
        // 2000 ns further behind than the best sample
        assert_eq!(c.observe(2_000, 9_000), Some(2_000));
        // a better sample re-bases the estimate
        assert_eq!(c.observe(3_000, 7_000), Some(0));
        assert_eq!(c.observe(4_000, 9_000), Some(1_000));
    }

    #[test]
    fn a_stale_window_does_not_pin_the_estimate_forever() {
        let c = ClockOffset::default();
        assert_eq!(c.observe(1_000, 6_000), Some(0));
        // two windows later the 5 000 ns baseline has aged out of both slots, so a link that
        // settled at 8 000 ns reads as its own best case, not as permanent lateness
        let far = OFFSET_WINDOW_NS * 2 + 10_000;
        c.observe(far, far + 8_000);
        c.observe(far * 2, far * 2 + 8_000);
        assert_eq!(c.observe(far * 3, far * 3 + 8_000), Some(0));
    }
}
