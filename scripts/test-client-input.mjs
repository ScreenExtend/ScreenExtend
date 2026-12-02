// Golden vectors for the input wire protocol, produced by the shipped `input.js` and parsed by
// the shipped Rust parser. This harness asserts every field of every frame `input.js` emits and
// (with `--write`) records the bytes in `src-tauri/src/streamer/input/client-frames.json`;
// `client_golden_vectors_still_parse` in `streamer/input/protocol.rs` feeds each one to the
// real `parse()`. A change on either side fails against the same fixture.
//
//   node scripts/test-client-input.mjs [path/to/static] [--write]
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';

const args = process.argv.slice(2).filter((a) => a !== '--write');
const WRITE = process.argv.includes('--write');
const STATIC = args[0] || 'src-tauri/src/streamer/static';
// next to the parser that reads it: `protocol.rs` `include_str!`s `input/client-frames.json`
const FIXTURE = path.join(path.dirname(STATIC), 'input', 'client-frames.json');

let failures = 0;
const ok = (m) => console.log('ok  - ' + m);
const fail = (m) => { failures++; console.log('FAIL- ' + m); };
const eq = (name, got, want) => (got === want ? ok(name + ' = ' + got) : fail(name + ' = ' + got + ', expected ' + want));
const close = (name, got, want) => (Math.abs(got - want) < 1e-4 ? ok(name + ' ~= ' + got) : fail(name + ' = ' + got + ', expected ' + want));

// input.js under the smallest browser it will run in
const src = fs.readFileSync(STATIC + '/input.js', 'utf8');
const sent = [];
const chan = (label) => ({
  label,
  readyState: 'open',
  bufferedAmount: 0,
  binaryType: '',
  onmessage: null, onopen: null, onclose: null,
  send(buf) {
    sent.push({
      label,
      // a copy, as RTCDataChannel.send makes: the page reuses its frame buffers
      bytes: new Uint8Array(buf.buffer || buf, buf.byteOffset || 0, buf.byteLength || buf.length).slice(),
    });
  },
  close() {},
});
const channels = {};
const listeners = [];
const el = () => ({
  clientWidth: 1280, clientHeight: 720, style: {}, value: '',
  addEventListener: (...a) => listeners.push(a), removeEventListener() {},
  focus() {}, blur() {},
});

let now = 1000;
const ctx = {
  console: { log() {}, warn() {}, error() {} },
  performance: { now: () => now, timeOrigin: 1_700_000_000_000 },
  setInterval: (fn) => { ctx.__tick = fn; return 1; },
  clearInterval() {},
  setTimeout: () => 0,
  clearTimeout() {},
  TextEncoder,
  MessageChannel: class {
    constructor() {
      const port2 = {};
      this.port2 = port2;
      this.port1 = { postMessage() { ctx.__flush = () => { if (port2.onmessage) port2.onmessage({}); }; } };
    }
  },
  PointerEvent: class { getCoalescedEvents() { return []; } },
  navigator: { maxTouchPoints: 0, keyboard: { lock() {} } },
  document: {
    addEventListener: (...a) => listeners.push(a),
    removeEventListener() {},
    pointerLockElement: null,
    visibilityState: 'visible',
    getElementById: () => el(),
  },
  localStorage: { getItem: () => null, setItem() {} },
};
ctx.window = ctx;
ctx.self = ctx;
ctx.window.innerWidth = 1280;
ctx.window.innerHeight = 720;
ctx.window.devicePixelRatio = 2;
ctx.window.addEventListener = (...a) => listeners.push(a);
vm.createContext(ctx);
vm.runInContext(src, ctx, { filename: 'input.js' });

ctx.SEVideo = { getStats: () => ({}) };
ctx.RemoteInput.setup({ createDataChannel(label) { channels[label] = chan(label); return channels[label]; } });
if (channels.reliable && channels.reliable.onopen) channels.reliable.onopen();

const fire = (type, ev) => {
  const hit = listeners.filter((l) => l[0] === type);
  if (!hit.length) { fail('no listener registered for ' + type); return; }
  hit.forEach((l) => l[1](ev));
};
const lastOf = (op) => { for (let i = sent.length - 1; i >= 0; i--) if (sent[i].bytes[0] === op) return sent[i]; return null; };
const view = (f) => new DataView(f.bytes.buffer, f.bytes.byteOffset, f.bytes.byteLength);
const hex = (bytes) => Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');

const OP = {
  POINTER_DOWN: 0x01, POINTER_UP: 0x02, POINTER_MOVE: 0x03, POINTER_CANCEL: 0x04,
  POINTER_ENTER: 0x05, POINTER_LEAVE: 0x06, POINTER_OVER: 0x07, POINTER_OUT: 0x08,
  POINTER_MOVE_BATCH: 0x09, WHEEL: 0x10, ZOOM: 0x11, KEY: 0x20, TEXT_INPUT: 0x21,
  CLIPBOARD: 0x30, FOCUS_STATE: 0x50, VISIBILITY: 0x51, RESIZE: 0x52,
  POINTERLOCK_STATE: 0x53, MOUSE_DELTA: 0x54, PING: 0x60, STATS: 0x62,
};

// what the fixture carries: a label the Rust side asserts on, and the bytes
const vectors = [];
const capture = (name, frame) => {
  if (!frame) { fail('no frame captured for ' + name); return null; }
  vectors.push({ name, channel: frame.label, hex: hex(frame.bytes) });
  return frame;
};

// POINTER_DOWN, the 40-byte fixed layout:
// op u8 @0, source u8 @1, pointerId u32 @2, x f32 @6, y f32 @10, pressure f32 @14,
// tiltX f32 @18, tiltY f32 @22, twist f32 @26, w f32 @30, h f32 @34, buttons u16 @38.
sent.length = 0;
fire('pointerdown', {
  pointerId: 7, pointerType: 'pen', clientX: 640, clientY: 360,
  pressure: 0.5, tiltX: -20, tiltY: 30, twist: 90, width: 3, height: 4, buttons: 1,
  preventDefault() {}, getCoalescedEvents: undefined,
});
const down = capture('pointer_down_pen', lastOf(OP.POINTER_DOWN));
if (down) {
  const d = view(down);
  eq('POINTER_DOWN length', down.bytes.length, 40);
  eq('POINTER_DOWN channel', down.label, 'reliable');
  eq('POINTER_DOWN source (2 = pen)', d.getUint8(1), 2);
  eq('POINTER_DOWN pointer id', d.getUint32(2, true), 7);
  close('POINTER_DOWN pressure', d.getFloat32(14, true), 0.5);
  close('POINTER_DOWN tiltX', d.getFloat32(18, true), -20);
  close('POINTER_DOWN tiltY', d.getFloat32(22, true), 30);
  close('POINTER_DOWN twist', d.getFloat32(26, true), 90);
  eq('POINTER_DOWN buttons', d.getUint16(38, true), 1);
  // x and y are normalised against the video rect: 0..1, not CSS pixels
  const x = d.getFloat32(6, true);
  const y = d.getFloat32(10, true);
  if (x >= 0 && x <= 1 && y >= 0 && y <= 1) ok('POINTER_DOWN x/y are normalised into 0..1');
  else fail('POINTER_DOWN x=' + x + ' y=' + y + ' is not normalised');
}

// POINTER_UP and POINTER_CANCEL share the layout: the opcode is the phase
sent.length = 0;
fire('pointerup', {
  pointerId: 7, pointerType: 'pen', clientX: 640, clientY: 360, pressure: 0,
  tiltX: 0, tiltY: 0, twist: 0, width: 1, height: 1, buttons: 0,
  preventDefault() {}, getCoalescedEvents: undefined,
});
const up = capture('pointer_up_pen', lastOf(OP.POINTER_UP));
if (up) eq('POINTER_UP length', up.bytes.length, 40);

sent.length = 0;
fire('pointercancel', {
  pointerId: 7, pointerType: 'touch', clientX: 100, clientY: 100, pressure: 0,
  tiltX: 0, tiltY: 0, twist: 0, width: 1, height: 1, buttons: 0,
  preventDefault() {}, getCoalescedEvents: undefined,
});
const cancel = capture('pointer_cancel_touch', lastOf(OP.POINTER_CANCEL));
if (cancel) eq('POINTER_CANCEL length', cancel.bytes.length, 40);

// WHEEL, 15 bytes: op, source, dx f32, dy f32, dz f32, mode u8
sent.length = 0;
fire('wheel', { deltaX: -12.5, deltaY: 120, deltaZ: 0, deltaMode: 1, preventDefault() {} });
const wheel = capture('wheel_lines', lastOf(OP.WHEEL));
if (wheel) {
  const d = view(wheel);
  eq('WHEEL length', wheel.bytes.length, 15);
  close('WHEEL dx', d.getFloat32(2, true), -12.5);
  close('WHEEL dy', d.getFloat32(6, true), 120);
  close('WHEEL dz', d.getFloat32(10, true), 0);
  eq('WHEEL deltaMode', d.getUint8(14), 1);
}

// KEY: a flags byte, a modifier bitfield, then two length-prefixed strings
sent.length = 0;
fire('keydown', {
  code: 'KeyA', key: 'a', repeat: false,
  shiftKey: true, ctrlKey: false, altKey: false, metaKey: false,
  preventDefault() {}, getModifierState: () => false,
});
const key = capture('key_down_shift_a', lastOf(OP.KEY));
if (key) {
  // op @0, flags u8 @1 (bit0 down, bit1 repeat), mods u16 @2, len(code) u8 @4, code @5.
  const d = view(key);
  eq('KEY down bit', d.getUint8(1) & 1, 1);
  eq('KEY repeat bit', (d.getUint8(1) >> 1) & 1, 0);
  if (d.getUint16(2, true) !== 0) ok('KEY carries a modifier bitfield = ' + d.getUint16(2, true));
  else fail('shiftKey did not reach the modifier bitfield');
  const codeLen = d.getUint8(4);
  const code = new TextDecoder().decode(key.bytes.subarray(5, 5 + codeLen));
  eq('KEY code string', code, 'KeyA');
  const keyLen = d.getUint8(5 + codeLen);
  eq('KEY key string', new TextDecoder().decode(key.bytes.subarray(6 + codeLen, 6 + codeLen + keyLen)), 'a');
}

sent.length = 0;
fire('keyup', {
  code: 'KeyA', key: 'a', repeat: false,
  shiftKey: false, ctrlKey: false, altKey: false, metaKey: false,
  preventDefault() {}, getModifierState: () => false,
});
capture('key_up_a', lastOf(OP.KEY));

// PING: op + u64 of client monotonic nanoseconds
sent.length = 0;
now = 12_345;
if (typeof ctx.__tick === 'function') ctx.__tick();
const ping = capture('ping', lastOf(OP.PING));
if (ping) {
  const d = view(ping);
  eq('PING length', ping.bytes.length, 9);
  const t = d.getUint32(1, true) + d.getUint32(5, true) * 4294967296;
  eq('PING stamp is performance.now() in ns', t, Math.round(12_345 * 1e6));
}

// the lifecycle frames: two bytes each
sent.length = 0;
fire('blur', {});
const focus = lastOf(OP.FOCUS_STATE);
if (focus) {
  capture('focus_lost', focus);
  eq('FOCUS_STATE length', focus.bytes.length, 2);
  eq('FOCUS_STATE payload', focus.bytes[1], 0);
} else fail('blur produced no FOCUS_STATE');

// A touchpad tap (ChromeOS tap-to-click and the like): press and release reported together, so
// pointerdown and pointerup reach the page in the same instant, sometimes with `buttons` already
// 0 on the down. Both must leave, down first, on the ordered channel, and the down must press.
const mouse = (o) => Object.assign({
  pointerId: 1, pointerType: 'mouse', clientX: 320, clientY: 180, pressure: 0.5,
  tiltX: 0, tiltY: 0, twist: 0, width: 1, height: 1, buttons: 0, button: 0,
  preventDefault() {}, getCoalescedEvents: undefined,
}, o);
const moveType = listeners.some((l) => l[0] === 'pointerrawupdate') ? 'pointerrawupdate' : 'pointermove';
const framesOf = (op) => sent.filter((f) => f.bytes[0] === op);
const pumpFlush = () => { if (ctx.__flush) ctx.__flush(); };

sent.length = 0;
now = 15_000;
fire('pointerdown', mouse({ buttons: 1 }));
fire('pointerup', mouse({ buttons: 0, pressure: 0 }));
{
  const tapDown = capture('tap_down_mouse', lastOf(OP.POINTER_DOWN));
  const tapUp = capture('tap_up_mouse', lastOf(OP.POINTER_UP));
  if (tapDown && tapUp) {
    eq('tap: frames sent', sent.length, 2);
    eq('tap: down goes first', sent.indexOf(tapDown) < sent.indexOf(tapUp), true);
    eq('tap: down channel', tapDown.label, 'reliable');
    eq('tap: up channel', tapUp.label, 'reliable');
    eq('tap: down presses the primary button', view(tapDown).getUint16(38, true), 1);
    eq('tap: up releases it', view(tapUp).getUint16(38, true), 0);
  }
}

// the same tap with `buttons` 0 on the down: `button` says which one went down
sent.length = 0;
fire('pointerdown', mouse({ buttons: 0 }));
fire('pointerup', mouse({ buttons: 0, pressure: 0 }));
{
  const d = capture('tap_down_no_buttons', lastOf(OP.POINTER_DOWN));
  if (d) eq('tap with buttons=0 on the down still presses', view(d).getUint16(38, true), 1);
  const u = lastOf(OP.POINTER_UP);
  if (u) eq('and its up releases', view(u).getUint16(38, true), 0);
}
// an up that still reports its own button held releases it anyway
sent.length = 0;
fire('pointerdown', mouse({ buttons: 2, button: 2 }));
fire('pointerup', mouse({ buttons: 2, button: 2, pressure: 0 }));
{
  const u = lastOf(OP.POINTER_UP);
  if (u) eq('an up still reporting its button releases it', view(u).getUint16(38, true), 0);
}

// a positional move still queued when the tap lands is older than the down and is not sent
// after it, where it would restate the old button word
sent.length = 0;
fire(moveType, mouse({ clientX: 300 }));
fire(moveType, mouse({ clientX: 310 }));
fire('pointerdown', mouse({ buttons: 1, clientX: 312 }));
fire('pointerup', mouse({ clientX: 312, pressure: 0 }));
pumpFlush();
{
  const downAt = sent.findIndex((f) => f.bytes[0] === OP.POINTER_DOWN);
  const after = sent.slice(downAt + 1).filter((f) => f.bytes[0] === OP.POINTER_MOVE || f.bytes[0] === OP.POINTER_MOVE_BATCH);
  eq('no queued move is sent after the down it preceded', after.length, 0);
}

// under pointer lock the down carries no position: motion still queued goes first, on the
// down's own channel, so the click lands where the cursor was taken
ctx.document.pointerLockElement = {};
pumpFlush();
sent.length = 0;
fire(moveType, mouse({ movementX: 4, movementY: 0 }));
fire(moveType, mouse({ movementX: 6, movementY: 0 }));
fire('pointerdown', mouse({ buttons: 1 }));
fire('pointerup', mouse({ pressure: 0 }));
{
  const deltas = framesOf(OP.MOUSE_DELTA);
  const downAt = sent.findIndex((f) => f.bytes[0] === OP.POINTER_DOWN);
  const queued = deltas[deltas.length - 1];
  if (!queued) fail('the queued locked motion was never sent');
  else {
    eq('locked motion queued at the tap goes before the down', sent.indexOf(queued) < downAt, true);
    eq('and on the reliable channel', queued.label, 'reliable');
    eq('carrying the motion that was queued', view(queued).getInt16(2, true), 6);
    capture('mouse_delta_before_press', queued);
  }
}
ctx.document.pointerLockElement = null;
pumpFlush();

// a click with no pointerdown before it is sent as a press and release
sent.length = 0;
// a second after the last pointerup, so it is nobody's click
now = 17_000;
fire('click', mouse({ button: 0, pointerType: '' }));
{
  const d = capture('click_only_down', lastOf(OP.POINTER_DOWN));
  const u = capture('click_only_up', lastOf(OP.POINTER_UP));
  if (d && u) {
    eq('click-only: down then up', sent.indexOf(d) < sent.indexOf(u), true);
    eq('click-only: both reliable', d.label + '/' + u.label, 'reliable/reliable');
    eq('click-only: down presses', view(d).getUint16(38, true), 1);
    eq('click-only: up releases', view(u).getUint16(38, true), 0);
    eq('click-only: counted', ctx.RemoteInput.clickOnlyTaps, 1);
  }
}
// and a click that ends a press the page saw adds nothing
sent.length = 0;
fire('pointerdown', mouse({ buttons: 1 }));
fire('pointerup', mouse({ pressure: 0 }));
fire('click', mouse({ button: 0 }));
eq('a click after its own pointerdown sends no second press', framesOf(OP.POINTER_DOWN).length, 1);
// nor one ending a press held for seconds (the end of a drag)
sent.length = 0;
fire('pointerdown', mouse({ buttons: 1 }));
now = 25_000;
fire('pointerup', mouse({ pressure: 0 }));
fire('click', mouse({ button: 0 }));
eq('a click ending a long press sends no second press', framesOf(OP.POINTER_DOWN).length, 1);
// a touch tap gets no click (touchend is cancelled), so its down must not cover a later one
sent.length = 0;
fire('pointerdown', mouse({ pointerType: 'touch', pointerId: 4, buttons: 1 }));
fire('pointerup', mouse({ pointerType: 'touch', pointerId: 4, pressure: 0 }));
now = 30_000;
fire('click', mouse({ button: 0 }));
eq('a click-only tap after a touch tap is still sent', framesOf(OP.POINTER_DOWN).length, 2);

// a chord (a second button while one is held) is a move, and goes on the reliable channel
sent.length = 0;
fire('pointerdown', mouse({ buttons: 1 }));
fire(moveType, mouse({ buttons: 3, clientX: 330 }));
{
  const chord = lastOf(OP.POINTER_MOVE);
  if (!chord) fail('the chord was never sent');
  else {
    eq('chord channel', chord.label, 'reliable');
    eq('chord button word', view(chord).getUint16(38, true), 3);
    capture('pointer_move_chord', chord);
  }
}
fire('pointerup', mouse({ buttons: 0, pressure: 0 }));
pumpFlush();

// a stroke still queued when a chord lands is the drag's path: it goes first, on the chord's
// channel, not thrown away
{
  const withSamples = (x) => mouse({
    buttons: 1, clientX: x,
    getCoalescedEvents: () => [mouse({ buttons: 1, clientX: x - 1 }), mouse({ buttons: 1, clientX: x })],
  });
  fire('pointerdown', mouse({ buttons: 1, clientX: 300 }));
  pumpFlush();
  fire(moveType, withSamples(302));
  fire(moveType, withSamples(306));
  sent.length = 0;
  fire(moveType, mouse({ buttons: 3, clientX: 310 }));
  const batch = lastOf(OP.POINTER_MOVE_BATCH);
  const chord = lastOf(OP.POINTER_MOVE);
  if (!batch) fail('the stroke queued before a chord was thrown away');
  else {
    eq('the queued stroke goes on the reliable channel', batch.label, 'reliable');
    eq('the queued stroke goes before the chord', sent.indexOf(batch) < sent.indexOf(chord), true);
  }
  fire('pointerup', mouse({ buttons: 0, pressure: 0 }));
  pumpFlush();
}

// MOUSE_DELTA under pointer lock, with the secondary button already held
ctx.document.pointerLockElement = {};
fire('pointerdown', mouse({ buttons: 2, button: 2 }));
sent.length = 0;
now = 20_000;
fire(moveType, {
  pointerId: 1, pointerType: 'mouse', clientX: 640, clientY: 360,
  movementX: -5, movementY: 3, pressure: 0, tiltX: 0, tiltY: 0, twist: 0,
  width: 1, height: 1, buttons: 2, preventDefault() {}, getCoalescedEvents: undefined,
});
const delta = capture('mouse_delta_locked', lastOf(OP.MOUSE_DELTA));
if (delta) {
  // op @0, source @1, dx i16 @2, dy i16 @4, buttons u16 @6, flags u8 @8.
  const d = view(delta);
  eq('MOUSE_DELTA dx', d.getInt16(2, true), -5);
  eq('MOUSE_DELTA dy', d.getInt16(4, true), 3);
  eq('MOUSE_DELTA buttons', d.getUint16(6, true), 2);
  eq('MOUSE_DELTA flags byte (no unadjusted grant)', d.getUint8(8), 0);
}
fire('pointerup', mouse({ buttons: 0, button: 2, pressure: 0 }));
ctx.document.pointerLockElement = null;

// STATS: the v4 telemetry frame, video catch-up tail included
ctx.SEVideo = { getStats: () => ({
  videoPath: 1, audioPath: 1, framesPainted: 5000, framesDropped: 12, keyRequests: 1,
  transportTier: 1, renderTier: 1, keyTier: 2, sinkTier: 1,
  videoCatchUps: 3, videoFramesStale: 250, videoLateMs: 140.25, videoLateState: 2,
}) };
sent.length = 0;
if (typeof ctx.__tick === 'function') ctx.__tick();
const st = capture('client_stats_v4', lastOf(OP.STATS));
if (st) {
  const v = view(st);
  eq('STATS length', st.bytes.length, 120);
  eq('STATS version', v.getUint8(1), 4);
  eq('STATS keyframe requests', v.getUint32(56, true), 1);
  eq('STATS video catch-ups', v.getUint32(104, true), 3);
  eq('STATS video frames not painted', v.getUint32(108, true), 250);
  eq('STATS video peak local lateness us', v.getUint32(112, true), 140250);
  eq('STATS video late state', v.getUint8(116), 2);
}

// a host that never advertised MOTION_CHANNEL would drop every frame sent on it
eq('no motion channel against a host that never offered one', 'motion' in channels, false);

// A PONG read on the old channel after teardown sets the capability bits while input is
// inactive. The next session's first PONG carries the same bits and changes nothing, so the
// motion channel has to be opened when input becomes active again.
{
  const oldReliable = channels.reliable;
  ctx.RemoteInput.teardown();
  const pong = new ArrayBuffer(19);
  const pv = new DataView(pong);
  pv.setUint8(0, 0x61);
  pv.setUint16(17, 1 << 6, true);
  oldReliable.onmessage({ data: pong });
  ctx.RemoteInput.setup({ createDataChannel(label) { channels[label] = chan(label); return channels[label]; } });
  channels.reliable.onmessage({ data: pong });
  eq('a session whose bits were read while inactive still opens the motion channel', 'motion' in channels, true);
}

// Tail-loss probe: a click or key is followed by three PINGs on `fast`, a no-op on every host,
// so a lost click is repaired by fast retransmit rather than the retransmission timer.
{
  const timers = [];
  ctx.setTimeout = (fn) => { timers.push(fn); return timers.length; };
  const runTimers = () => { let n = 0; while (timers.length && n++ < 50) timers.shift()(); };
  sent.length = 0;
  fire('pointerdown', mouse({ buttons: 1 }));
  fire('pointerup', mouse({ pressure: 0 }));
  runTimers();
  const probes = sent.filter((f) => f.bytes[0] === 0x60);
  eq('a click is followed by three probes', probes.length, 3);
  eq('every probe is a 9-byte PING on fast', probes.every((f) => f.label === 'fast' && f.bytes.length === 9), true);
  sent.length = 0;
  fire('keydown', { code: 'KeyB', key: 'b', repeat: false, preventDefault() {}, getModifierState: () => false });
  runTimers();
  eq('a key is followed by three probes', sent.filter((f) => f.bytes[0] === 0x60).length, 3);
  ctx.setTimeout = () => 0;
}

// Locked motion still queued goes ahead of a wheel, on the ordered channel: the scroll acts
// where the cursor was taken.
ctx.document.pointerLockElement = {};
pumpFlush();
sent.length = 0;
fire(moveType, mouse({ movementX: 3 }));
fire(moveType, mouse({ movementX: 5 }));
fire('wheel', { deltaX: 0, deltaY: 120, deltaZ: 0, deltaMode: 0, preventDefault() {} });
{
  const wheelAt = sent.findIndex((f) => f.bytes[0] === OP.WHEEL);
  const queued = framesOf(OP.MOUSE_DELTA).pop();
  if (!queued) fail('the queued motion was never sent');
  else {
    eq('queued motion goes ahead of the wheel', sent.indexOf(queued) < wheelAt, true);
    eq('on the reliable channel', queued.label, 'reliable');
    eq('carrying the queued motion', view(queued).getInt16(2, true), 5);
  }
}

// Fractions add up instead of truncating away, and a delta past i16 is split, not clamped.
pumpFlush();
sent.length = 0;
for (let i = 0; i < 3; i++) { fire(moveType, mouse({ movementX: 0.6 })); pumpFlush(); }
eq('three 0.6 moves send one whole count', framesOf(OP.MOUSE_DELTA).reduce((a, f) => a + view(f).getInt16(2, true), 0), 1);
pumpFlush();
sent.length = 0;
fire(moveType, mouse({ movementX: 40000 }));
pumpFlush();
eq('a 40000-count move is split into i16 frames', framesOf(OP.MOUSE_DELTA).map((f) => view(f).getInt16(2, true)).join(','), '32767,7233');

// A closed motion channel is let go and reopened, not left to swallow traffic or force the
// fallback for the rest of the session.
{
  const before = channels.motion;
  before.onclose();
  now += 2000;
  pumpFlush();
  fire(moveType, mouse({ movementX: 2 }));
  eq('a closed motion channel is reopened', channels.motion !== before, true);
}
ctx.document.pointerLockElement = null;
pumpFlush();

if (!vectors.length) fail('no vectors were captured');

const payload = {
  readme: [
    "Golden vectors for the client -> host input protocol. GENERATED, do not hand-edit.",
    "",
    "Produced by `node scripts/test-client-input.mjs --write` from the shipped input.js, and",
    "parsed by `streamer::input::protocol`'s `client_golden_vectors_still_parse`. A change to",
    "the bytes on either side fails against this file rather than silently diverging.",
    "",
    "`hex` is the whole DataChannel message. `channel` is which of the three it went out on.",
  ],
  vectors,
};
const serialized = JSON.stringify(payload, null, 2) + '\n';

if (WRITE) {
  fs.mkdirSync(path.dirname(FIXTURE), { recursive: true });
  fs.writeFileSync(FIXTURE, serialized);
  console.log('wrote ' + FIXTURE + ' (' + vectors.length + ' vectors)');
} else if (fs.existsSync(FIXTURE)) {
  const onDisk = fs.readFileSync(FIXTURE, 'utf8');
  const want = JSON.parse(onDisk).vectors;
  const byName = new Map(want.map((v) => [v.name, v]));
  let drifted = 0;
  for (const v of vectors) {
    const w = byName.get(v.name);
    if (!w) { fail('vector ' + v.name + ' is new; re-run with --write'); drifted++; continue; }
    if (w.hex !== v.hex) {
      fail('vector ' + v.name + ' changed:\n    was ' + w.hex + '\n    now ' + v.hex);
      drifted++;
    }
    if (w.channel !== v.channel) { fail('vector ' + v.name + ' moved to the ' + v.channel + ' channel'); drifted++; }
  }
  for (const w of want) {
    if (!vectors.some((v) => v.name === w.name)) fail('vector ' + w.name + ' is no longer produced');
  }
  if (!drifted) ok(vectors.length + ' golden vectors are byte-identical to the checked-in fixture');
} else {
  fail('no fixture at ' + FIXTURE + '; run with --write');
}

// No Pointer Events (iOS 12, Safari 12): mouse and touch events drive the same handlers, so a
// tap and a click reach the host as the same frames a pointer would send.
{
  const out = [];
  const reg = [];
  const surfaceEl = {
    clientWidth: 1280, clientHeight: 720, style: {}, value: '',
    addEventListener: (...a) => reg.push(a), removeEventListener() {},
    focus() {}, blur() {}, getBoundingClientRect: () => ({ left: 0, top: 0, width: 1280, height: 720 }),
  };
  const c2 = {
    console: { log() {}, warn() {}, error() {} },
    performance: { now: () => 1000, timeOrigin: 1_700_000_000_000 },
    setInterval: () => 1, clearInterval() {}, setTimeout: () => 0, clearTimeout() {},
    TextEncoder,
    MessageChannel: class { constructor() { this.port2 = {}; this.port1 = { postMessage() {} }; } },
    navigator: { maxTouchPoints: 5, keyboard: { lock() {} } },
    document: {
      addEventListener: (...a) => reg.push(a), removeEventListener() {},
      pointerLockElement: null, visibilityState: 'visible', getElementById: () => surfaceEl,
    },
    localStorage: { getItem: () => null, setItem() {} },
  };
  c2.window = c2;
  c2.self = c2;
  c2.innerWidth = 1280; c2.innerHeight = 720; c2.devicePixelRatio = 2;
  c2.addEventListener = (...a) => reg.push(a);
  vm.createContext(c2);
  vm.runInContext(src, c2, { filename: 'input.js' });
  const chans = {};
  c2.RemoteInput.setup({
    createDataChannel(label) {
      chans[label] = {
        label, readyState: 'open', bufferedAmount: 0, binaryType: '', onmessage: null, onopen: null, onclose: null,
        send(buf) { out.push({ label, bytes: new Uint8Array(buf.buffer || buf, buf.byteOffset || 0, buf.byteLength || buf.length).slice() }); },
        close() {},
      };
      return chans[label];
    },
  });
  if (chans.reliable && chans.reliable.onopen) chans.reliable.onopen();
  if (c2.RemoteInput.setSuspended) c2.RemoteInput.setSuspended(false);
  const fire2 = (type, ev) => reg.filter((l) => l[0] === type).forEach((l) => l[1](Object.assign({ preventDefault() {}, stopPropagation() {} }, ev)));
  const frames = (op) => out.filter((f) => f.bytes[0] === op).map((f) => new DataView(f.bytes.buffer, f.bytes.byteOffset, f.bytes.byteLength));
  eq('no Pointer Events: mouse and touch listeners are installed', ['mousedown', 'mousemove', 'mouseup', 'touchstart', 'touchmove', 'touchend', 'touchcancel'].every((t) => reg.some((l) => l[0] === t)), true);

  out.length = 0;
  fire2('mousedown', { button: 0, buttons: 1, clientX: 640, clientY: 360 });
  fire2('mouseup', { button: 0, buttons: 0, clientX: 640, clientY: 360 });
  const md = frames(OP.POINTER_DOWN);
  const mu = frames(OP.POINTER_UP);
  eq('a click: one POINTER_DOWN and one POINTER_UP', md.length + '/' + mu.length, '1/1');
  if (md.length) {
    eq('a click: source mouse', md[0].getUint8(1), 0);
    eq('a click: primary button pressed', md[0].getUint16(38, true), 1);
    close('a click: x at the centre', md[0].getFloat32(6, true), 0.5);
  }
  if (mu.length) eq('a click: released', mu[0].getUint16(38, true), 0);

  out.length = 0;
  fire2('touchstart', { changedTouches: [{ identifier: 3, clientX: 320, clientY: 180, force: 0.7, radiusX: 4, radiusY: 4 }] });
  fire2('touchmove', { changedTouches: [{ identifier: 3, clientX: 330, clientY: 190, force: 0.7, radiusX: 4, radiusY: 4 }] });
  fire2('touchend', { changedTouches: [{ identifier: 3, clientX: 330, clientY: 190 }] });
  const td = frames(OP.POINTER_DOWN);
  const tu = frames(OP.POINTER_UP);
  eq('a tap: one POINTER_DOWN and one POINTER_UP', td.length + '/' + tu.length, '1/1');
  if (td.length && tu.length) {
    eq('a tap: source touch', td[0].getUint8(1), 1);
    eq('a tap: the same contact id down and up', td[0].getUint32(2, true) === tu[0].getUint32(2, true), true);
    eq('a tap: not the mouse\'s id', td[0].getUint32(2, true) !== 1, true);
    close('a tap: pressure from the touch', td[0].getFloat32(14, true), 0.7);
  }
}

if (failures) {
  console.log('\n' + failures + ' input-protocol assertion(s) failed');
  process.exitCode = 1;
} else {
  console.log('\nall client input-protocol assertions passed');
}
