// The join path of index.html: what a failed setup leads to, and the load-time warm-up that keeps
// two first-use costs off the path between Connect and the offer. Unwarmed, a browser's first
// offer left 1.9-2.3 s after the click, nearly all of it the first `enumerateDevices()` and the
// first `new RTCPeerConnection()`.
//
// Functions are lifted out of the page by name, as test-client-reconfig.mjs does.
//
//   node scripts/test-client-join.mjs [path/to/static]
import fs from 'node:fs';
import vm from 'node:vm';
import { withI18n } from './client-i18n.mjs';

// the shipped string table, so these checks follow its wording instead of pinning old English
const STRINGS = JSON.parse(fs.readFileSync(new URL('../src-tauri/src/streamer/static/i18n/en.json', import.meta.url), 'utf8'));
const sentence = (key, vars) => {
  let text = key.split('.').reduce((n, k) => n[k], STRINGS);
  for (const [k, v] of Object.entries(vars || {})) text = text.split('{' + k + '}').join(String(v));
  return new RegExp('^' + text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&') + '$');
};

const STATIC = process.argv[2] || 'src-tauri/src/streamer/static';
const page = fs.readFileSync(STATIC + '/index.html', 'utf8');

let failures = 0;
const ok = (m) => console.log('ok  - ' + m);
const fail = (m) => { failures++; console.log('FAIL- ' + m); };
const eq = (name, got, want) => (got === want ? ok(name + ' = ' + got) : fail(name + ' = ' + got + ', expected ' + want));

function takeConst(name) {
  const m = new RegExp('\\b(?:const|let)\\s+' + name + '\\s*=\\s*[^;]+;').exec(page);
  if (!m) throw new Error(name + ' not found in index.html');
  return m[0];
}
function takeFunction(name) {
  const at = page.search(new RegExp('(?:async\\s+)?function\\s+' + name + '\\s*\\('));
  if (at < 0) throw new Error('function ' + name + ' not found in index.html');
  const open = page.indexOf('{', at);
  let depth = 0;
  for (let i = open; i < page.length; i++) {
    if (page[i] === '{') depth++;
    else if (page[i] === '}' && --depth === 0) return page.slice(at, i + 1);
  }
  throw new Error('function ' + name + ' is unbalanced');
}

{
  const ctx = vm.createContext(withI18n({}));
  vm.runInContext(takeConst('ANSWER_TIMEOUT_TEXT') + '\n' + takeConst('NETWORK_RETRIES') + '\n' + takeFunction('isNetworkError') + '\n' + takeFunction('setupFailureAction') + '\nthis.f = setupFailureAction; this.T = ANSWER_TIMEOUT_TEXT;', ctx);
  const f = ctx.f;
  const timeout = new Error(ctx.T);
  const base = { answerRetried: false, webcodecsTier: true };
  const refused = new Error('WHEP POST failed: 500 join failed: virtual display 0 did not attach within timeout');
  // A request that reached nothing (a dead keep-alive socket after a relay restart): a few quick
  // retries of its own, then the one host-side retry, then the error.
  const dead = new TypeError('Failed to fetch');
  eq('a refused connection: retried', f(dead, { ...base, networkRetries: 0 }), 'retry-network');
  eq('a refused connection, third time: still retried', f(dead, { ...base, networkRetries: 2 }), 'retry-network');
  eq('a refused connection past its budget: the host-side retry', f(dead, { ...base, networkRetries: 3 }), 'retry');
  eq('and after that, the error', f(dead, { ...base, networkRetries: 3, answerRetried: true }), 'error');
  eq('a refusal with a status is never a network retry', f(Object.assign(new Error('Failed to fetch'), { httpStatus: 503 }), { ...base, networkRetries: 0 }), 'retry');
  eq('lost answer on the WebCodecs tier', f(timeout, base), 'retry');
  eq('lost answer on <video>', f(timeout, { ...base, webcodecsTier: false }), 'retry');
  // A host-side failure is retried once and then ends the session. It never demotes to <video>:
  // that would be a third offer (and a third display attempt) on a host already failing.
  eq('second lost answer on the WebCodecs tier ends, no demotion', f(timeout, { ...base, answerRetried: true }), 'error');
  eq('second lost answer on <video>', f(timeout, { ...base, answerRetried: true, webcodecsTier: false }), 'error');
  eq('host refused the POST (5xx)', f(refused, base), 'retry');
  eq('host refused the retry too: error, not <video>', f(refused, { ...base, answerRetried: true }), 'error');
  eq('bad OTP never demotes', f(new Error('Invalid session ID or OTP.'), base), 'error');
  eq('connection dropped, quick retries spent', f(new TypeError('Failed to fetch'), { ...base, networkRetries: 3 }), 'retry');
  eq('connection dropped twice after them', f(new TypeError('Failed to fetch'), { ...base, networkRetries: 3, answerRetried: true }), 'error');
  eq('client error from the host still demotes', f(new Error('WHEP POST failed: 400 bad sdp'), base), 'video');
  eq('decoder-side setup error still demotes', f(new Error('createEncodedStreams failed'), base), 'video');
  eq('other setup error on <video>', f(new Error('x'), { ...base, webcodecsTier: false }), 'error');
  eq('a missing error object', f(null, { ...base, webcodecsTier: false }), 'error');
  if (!/'poll'/.test(takeFunction('setupFailureAction')) && !/action === 'poll'/.test(takeFunction('start'))) ok("no 'poll' outcome: a failed renegotiation cannot leave a frozen frame up");
  else fail("a failed setup can still end in 'poll' (frozen frame, locks held)");

  // The timeout is raised with exactly that text, or the classification never sees it.
  if (/throw new Error\(ANSWER_TIMEOUT_TEXT\)/.test(page)) ok('the WHEP deadline throws ANSWER_TIMEOUT_TEXT');
  else fail('the WHEP deadline no longer throws ANSWER_TIMEOUT_TEXT');
  // Only an *accepted* answer may refill the budget: reset before the 5xx throw, a host that
  // keeps refusing would be offered to forever.
  const startSrc = takeFunction('start');
  const resetAt = startSrc.indexOf('answerRetried = false;');
  const refusedAt = startSrc.indexOf('if (!resp.ok) throw');
  if (resetAt > refusedAt && refusedAt > 0) ok('the retry budget is refilled only after a 2xx answer');
  else fail('the retry budget is refilled before the refused-POST check');
  if (/answerRetried = false;[\s\S]{0,40}/.test(startSrc) && /answerRetried = false;/.test(page.slice(page.indexOf("addEventListener('submit'")))) ok('the retry budget is reset by an answer and by Connect');
  else fail('the retry budget is not reset by an answer and by Connect');
}

// A removed device: the bye names it, and a page that missed the bye is told by the 410 its
// next offer gets. Both end in removedByHost: the join, the attempt and the code are dropped for
// good, and the kick that follows leaves no recovery path behind it.
{
  const ctx = vm.createContext(withI18n({}));
  vm.runInContext(takeConst('BYE_HOST_EXIT') + '\n' + takeConst('BYE_REMOVED') + '\n' + takeConst('REMOVED_TEXT') + '\n' + takeFunction('byeMessage') + '\nthis.f = byeMessage; this.R = REMOVED_TEXT;', ctx);
  eq('bye 0x01 (kicked)', ctx.f(0x01), 'You have been removed from this session.');
  eq('bye 0x02 (host exit)', ctx.f(0x02), 'The host stopped sharing this screen.');
  eq('bye 0x03 (removed)', ctx.f(0x03), ctx.R);
  eq('an unknown bye code is still a kick', ctx.f(0x7f), 'You have been removed from this session.');
  eq('a bye with no reason byte is a kick', ctx.f(0), 'You have been removed from this session.');

  const startSrc = takeFunction('start');
  const goneAt = startSrc.indexOf('resp.status === 410');
  const refusedAt = startSrc.indexOf('if (!resp.ok) throw');
  if (goneAt > 0 && goneAt < refusedAt && /resp\.status === 410\) \{ removedByHost\(\); return; \}/.test(startSrc)) ok('a 410 from POST /whep ends the page as removed, before the generic failure');
  else fail('a 410 from POST /whep is not turned into the removed ending');
  if (/if \(code === BYE_REMOVED\) removedByHost\(\);\s*else kickDevice\(byeMessage\(code\)\);/.test(page)) ok('SEHealth.bye: removed goes to removedByHost, the rest through byeMessage');
  else fail('SEHealth.bye no longer routes the removed bye to removedByHost');

  // the removed state itself: nothing of the old join survives, and the kick follows
  const calls = [];
  const inputs = [0, 1, 2].map(() => ({ value: '7', classList: { remove: () => calls.push('unfilled') } }));
  const rctx = vm.createContext({
    calls,
    otpInputs: inputs,
    joinData: { otp: '123456' },
    attemptId: 'old-attempt',
    REMOVED_TEXT: 'removed text',
    setJoinId: (id) => calls.push('join=' + id),
    mintAttemptId: () => 'new-attempt',
    validate: () => calls.push('validate'),
    kickDevice: (msg) => calls.push('kick:' + msg),
    noteSuppressed: () => calls.push('suppressed'),
  });
  vm.runInContext(takeFunction('removedByHost') + '\nremovedByHost();', rctx);
  eq('removed: the join id is dropped', calls[0], 'join=');
  eq('removed: a new attempt id', rctx.attemptId, 'new-attempt');
  eq('removed: the code it joined with is gone', rctx.joinData.otp, '');
  eq('removed: the code boxes are empty', inputs.map((i) => i.value).join(''), '');
  eq('removed: the kick comes last, with the removed message', calls[calls.length - 1], 'kick:removed text');
  if (!calls.includes('suppressed')) ok('removed: nothing threw on the way');
  else fail('removed: clearing the form threw');

  // no automatic re-offer: every recovery path goes through start(), which a kicked page refuses
  if (/^async function start\(preferWebCodecs, keepJoin\) \{\s*\/\/[^\n]*\n\s*if \(kicked\) return;/.test(startSrc)) ok('a kicked or removed page never offers again on its own');
  else fail('start() does not refuse a kicked page');
  const submit = page.slice(page.indexOf("addEventListener('submit'"));
  if (/kicked = false;[\s\S]*beginStreaming\(\);/.test(submit)) ok('only Connect clears the kick before offering');
  else fail('Connect does not clear the kick before offering');
}

// A join whose connection never comes up: the host closes it at FIRST_BYTE_WINDOW and takes its
// display down with no grace, and nothing reaches the page, so the page holds the same deadline
// and says the connection failed instead of spinning on "Connecting".
{
  // the host side is read from the tree; a static copy elsewhere is checked against the default
  const serverPath = fs.existsSync(STATIC + '/../server.rs') ? STATIC + '/../server.rs' : 'src-tauri/src/streamer/server.rs';
  const server = fs.readFileSync(serverPath, 'utf8');
  const hostSecs = /const FIRST_BYTE_WINDOW: std::time::Duration = std::time::Duration::from_secs\((\d+)\);/.exec(server);
  const pageMs = /const CONNECT_DEADLINE_MS = (\d+);/.exec(page);
  if (hostSecs && pageMs && Number(hostSecs[1]) * 1000 === Number(pageMs[1])) ok('the page connect deadline matches the host FIRST_BYTE_WINDOW (' + pageMs[1] + ' ms)');
  else fail('the page connect deadline and the host FIRST_BYTE_WINDOW disagree: ' + (pageMs && pageMs[1]) + ' ms vs ' + (hostSecs && hostSecs[1]) + ' s');

  const startSrc = takeFunction('start');
  const answerAt = startSrc.indexOf("await pc.setRemoteDescription({ type: 'answer'");
  const armAt = startSrc.indexOf('connectDeadline = setTimeout(');
  if (answerAt > 0 && armAt > answerAt) ok('the connect deadline is armed once the answer is applied');
  else fail('the connect deadline is not armed after the answer');
  if (/connectDeadline = setTimeout\(function \(\) \{\s*connectDeadline = 0;\s*if \(stale\(\) \|\| iceEverConnected\) return;\s*linkLost\(connectFailedText\(\)\);/.test(startSrc)) ok('it ends in the connection-failed message, keeping the join');
  else fail('the connect deadline does not end in linkLost(connection failed)');
  if (/iceEverConnected = true;\s*clearConnectDeadline\(\);/.test(startSrc)) ok('ICE coming up clears it');
  else fail('ICE coming up does not clear the connect deadline');
  if (/clearConnectDeadline\(\);/.test(takeFunction('teardownSession'))) ok('a teardown clears it');
  else fail('teardownSession does not clear the connect deadline');
}

function runWarm(env) {
  const calls = [];
  const ctx = vm.createContext(withI18n({ calls, noteSuppressed: () => calls.push('suppressed'), navigator: env.navigator, RTCPeerConnection: env.RTCPeerConnection }));
  vm.runInContext(takeFunction('warmJoinPath') + '\nwarmJoinPath();', ctx);
  return calls;
}
{
  const calls = [];
  const navigator = {
    mediaDevices: {
      enumerateDevices() { calls.push('enumerate'); return Promise.resolve([]); },
      getUserMedia() { calls.push('getUserMedia'); return Promise.resolve(null); },
    },
    permissions: { query() { calls.push('permissions'); return Promise.resolve({ state: 'prompt' }); } },
  };
  function RTCPeerConnection() { calls.push('pc'); }
  RTCPeerConnection.prototype.close = function () { calls.push('close'); };
  runWarm({ navigator, RTCPeerConnection });
  eq('warm-up enumerates once', calls.filter((c) => c === 'enumerate').length, 1);
  eq('warm-up builds and closes one peer connection', calls.filter((c) => c === 'pc').length + '/' + calls.filter((c) => c === 'close').length, '1/1');
  eq('warm-up asks for nothing that can prompt', calls.filter((c) => c === 'getUserMedia' || c === 'permissions').length, 0);

  const r1 = runWarm({ navigator: {}, RTCPeerConnection: undefined });
  eq('warm-up on an engine with neither API', r1.length, 0);
  const r2 = runWarm({
    navigator: { mediaDevices: { enumerateDevices() { throw new Error('nope'); } } },
    RTCPeerConnection: function () { throw new Error('nope'); },
  });
  eq('warm-up swallows and reports throwing APIs', r2.filter((c) => c === 'suppressed').length, 2);
  let rejected = null;
  const r3calls = runWarm({
    navigator: { mediaDevices: { enumerateDevices() { rejected = Promise.reject(new Error('denied')); return rejected; } } },
    RTCPeerConnection: undefined,
  });
  await Promise.resolve(rejected).catch(() => {});
  await new Promise((r) => setTimeout(r, 0));
  eq('a rejected enumeration is reported, not thrown', r3calls.filter((c) => c === 'suppressed').length, 1);

  // Scheduled at load, after the task that parses the page, and never awaited by the join.
  if (/setTimeout\(warmJoinPath,\s*0\)/.test(page)) ok('warmJoinPath is scheduled at load');
  else fail('warmJoinPath is not scheduled at load');
  const submit = page.slice(page.indexOf("addEventListener('submit'"));
  if (!/warmJoinPath/.test(submit)) ok('the join does not wait for the warm-up');
  else fail('the submit handler references warmJoinPath');
}

// The join settles every prompt before the offer: permission work (output detection, the
// microphone card, the browser's output chooser) completes before the stream starts, so nothing
// is raised over a live stage and the host builds no display for someone still reading a card.
// The card has no timeout of its own (Skip ends it), so no join-path deadline may run while it
// is up.
{
  const submit = page.slice(page.indexOf("addEventListener('submit'"));
  const at = (s) => submit.indexOf(s);
  const prep = at('await SEAudio.prepareOutputsForJoin(');
  if (prep > 0) ok('the submit handler awaits the output preparation');
  else fail('the submit handler does not await prepareOutputsForJoin');
  for (const [what, s] of [['the offer (beginStreaming)', 'beginStreaming();'], ['the audio-prepare deadline', 'AUDIO_PREPARE_DEADLINE_MS'], ['the refresh-rate deadline', 'resolveRefreshRate()'], ['the loading state', "loadingEl.classList.add('show')"]]) {
    if (prep > 0 && at(s) > prep) ok('the card wait comes before ' + what);
    else fail(what + ' starts before the card wait');
  }
  const firstAwait = at('await ');
  // the chooser is started on every Connect, inside the click, and its promise is handed to
  // the preparation rather than started there
  const picker = at('SEAudio.startPicker()');
  if (picker > 0 && picker < firstAwait) ok("the browser's chooser is started before the first await (inside the click's activation)");
  else fail('the chooser is started after an await, or not at all');
  if (/prepareOutputsForJoin\(micCard, pickerDone\)/.test(submit)) ok('and the preparation awaits that same chooser');
  else fail('the preparation does not receive the chooser started in the click');
  if (at('connectBtn.disabled = true;') > 0 && at('connectBtn.disabled = true;') < prep) ok('Connect is disabled before the wait, so the join cannot be submitted twice');
  else fail('Connect stays enabled while the card is up');
  const reconfig = takeFunction('applyReconfig');
  if (!/micCard|showPermModal|withModal|queueOutputPicker|pickOutput/.test(reconfig)) ok('nothing in the /reconfig handler can raise a card or a chooser');
  else fail('applyReconfig can still raise UI over a live stage');
  eq('the card is referenced only by its definition and the join', (page.match(/\bmicCard\b/g) || []).length, 2);
  if (/prepareOutputsForJoin\(micCard,/.test(submit)) ok('and the join is the one that passes it');
  else fail('the join does not hand the card to the output preparation');
}

// The whole page: what a join arms, and that every way it ends gives all of it back. A live
// stream arms input.js's capture-phase keydown (which `preventDefault()`s, so no Ctrl+C and no
// typing), the wake lock, fullscreen, pointer/keyboard lock, the leave prompt, pollers,
// watchdogs and the audio session, and a failed join must pass through `teardownSession` or
// input.js stays armed for the life of the page.
//
// The real input.js and the page's inline script run in one realm against fake DOM, WebRTC,
// fetch and timer surfaces. SEAudio is a recording stub (audio.js's own `endSession` is covered
// in test-client-audio.mjs), and input.js's data channels never open.
const SCRIPT = (() => {
  const re = /<script>([\s\S]*?)<\/script>/g;
  let m;
  while ((m = re.exec(page))) if (m[1].indexOf("getElementById('joinForm')") >= 0) return m[1];
  throw new Error('inline page script not found');
})();
const INPUT_JS = fs.readFileSync(STATIC + '/input.js', 'utf8');
const realFlush = async () => { for (let i = 0; i < 40; i++) await new Promise((r) => setImmediate(r)); };

function bootPage(o) {
  o = o || {};
  const log = { fetches: [], beacons: [], pcs: [], workers: [], sentinels: [], wakeRequests: 0, audio: [], errors: [], transceivers: [], replaced: [] };
  let clock = 0;
  let seq = 0;
  const timers = [];
  const addTimer = (fn, ms, every, args) => {
    const t = { id: ++seq, fn: () => fn.apply(null, args), at: clock + Math.max(0, +ms || 0), every, live: true };
    timers.push(t);
    return t.id;
  };
  const kill = (id) => { const t = timers.find((x) => x.id === id); if (t) t.live = false; };

  const winListeners = {};
  const docListeners = {};
  const listen = (reg) => ({
    add(t, f) { (reg[t] = reg[t] || []).push(f); },
    remove(t, f) { const a = reg[t]; if (!a) return; const i = a.indexOf(f); if (i >= 0) a.splice(i, 1); },
  });
  const W = listen(winListeners);
  const D = listen(docListeners);

  const doc = {
    fullscreenElement: null,
    pointerLockElement: null,
    visibilityState: 'visible',
    body: null,
    addEventListener: (t, f) => D.add(t, f),
    removeEventListener: (t, f) => D.remove(t, f),
    exitFullscreen() { doc.fullscreenElement = null; return Promise.resolve(); },
    exitPointerLock() { doc.pointerLockElement = null; },
  };
  function makeEl(id, tag) {
    const set = new Set();
    const l = {};
    const el = {
      id, tagName: (tag || 'div').toUpperCase(), style: {}, textContent: '', value: '', checked: false,
      disabled: false, tabIndex: 0, className: '', onclick: null, srcObject: null, parentNode: null,
      classList: {
        add: (c) => set.add(c), remove: (c) => set.delete(c), contains: (c) => set.has(c),
        toggle(c, on) { if (on === undefined) on = !set.has(c); if (on) set.add(c); else set.delete(c); return on; },
      },
      addEventListener(t, f) { (l[t] = l[t] || []).push(f); },
      removeEventListener(t, f) { const a = l[t]; if (a) { const i = a.indexOf(f); if (i >= 0) a.splice(i, 1); } },
      _l: l,
      focus() {}, blur() {}, setAttribute() {}, removeAttribute() {}, appendChild() {},
      insertBefore(c) { c.parentNode = el; }, removeChild(c) { if (c.parentNode === el) c.parentNode = null; },
      replaceWith(n) { n.parentNode = el.parentNode; el.parentNode = null; },
      transferControlToOffscreen() { return { offscreen: true }; },
      play() { return o.playRejects ? Promise.reject(Object.assign(new Error('blocked'), { name: o.playRejects })) : Promise.resolve(); }, pause() {},
      requestFullscreen() { doc.fullscreenElement = el; return Promise.resolve(); },
      requestPointerLock() { doc.pointerLockElement = el; return Promise.resolve(); },
    };
    // Safari before 16.4, Chrome before 69: no canvas can be handed to a worker
    if (o.noOffscreen) delete el.transferControlToOffscreen;
    // an iPhone: no element fullscreen anywhere, only the video element's native player
    if (o.iphone) {
      delete el.requestFullscreen;
      if (el.tagName === 'VIDEO') {
        el.webkitEnterFullscreen = () => { el.webkitDisplayingFullscreen = true; };
        el.webkitExitFullscreen = () => { el.webkitDisplayingFullscreen = false; };
      }
    }
    return el;
  }
  const els = {};
  doc.getElementById = (id) => {
    if (els[id]) return els[id];
    els[id] = makeEl(id, id === 'canvas' ? 'canvas' : id === 'video' ? 'video' : 'div');
    // the picture elements start inside the stage, as in the markup
    if (id === 'canvas' || id === 'video') els[id].parentNode = doc.getElementById('stage');
    return els[id];
  };
  const otp = [0, 1, 2, 3, 4, 5].map((i) => makeEl('otp' + i, 'input'));
  doc.querySelectorAll = (sel) => (sel === '#otp input' ? otp : []);
  doc.querySelector = () => makeEl('');
  doc.createElement = (tag) => makeEl('', tag);
  doc.body = makeEl('body');
  doc.documentElement = makeEl('html');

  const store = (init) => {
    const m = new Map(Object.entries(init || {}));
    return { _m: m, getItem: (k) => (m.has(k) ? m.get(k) : null), setItem: (k, v) => m.set(k, String(v)), removeItem: (k) => m.delete(k) };
  };
  // "Block all cookies" in Chrome, an old Safari private window: every access throws
  const refusing = () => {
    const no = () => { const e = new Error('The operation is insecure.'); e.name = 'SecurityError'; throw e; };
    return { getItem: no, setItem: no, removeItem: no };
  };
  // `insecure`: the page as a Chromebook gets it over plain HTTP, no secure context
  // `localhost`: plain HTTP that is still a secure context
  const url = new URL(o.localhost
    ? 'http://localhost:8080/?id=ABCDEFGHJKLM&name=Phone&otp=123456&fs=1'
    : o.insecure
      ? 'http://192.168.1.5:8080/?id=ABCDEFGHJKLM&name=Phone&otp=123456&fs=1'
      : 'https://192.168.1.5:8443/?id=ABCDEFGHJKLM&name=Phone&otp=123456&fs=1');
  if (o.hash) url.hash = o.hash;
  const location = { href: url.href, protocol: url.protocol, search: url.search, hash: url.hash };

  class FakePC {
    constructor(cfg) {
      this.cfg = cfg; this.closed = false; this.iceGatheringState = 'complete';
      this.connectionState = 'new'; this.iceConnectionState = 'new'; this.localDescription = null; this.channels = [];
      log.pcs.push(this);
    }
    addTransceiver(kind, init) { log.transceivers.push(kind + ':' + ((init && init.direction) || '')); return { receiver: {} }; }
    createDataChannel(label) {
      const ch = { label, readyState: 'connecting', bufferedAmount: 0, binaryType: '', send() { log.errors.push('a data channel sent'); }, close() { this.readyState = 'closed'; } };
      this.channels.push(ch);
      return ch;
    }
    createOffer() { return Promise.resolve({ type: 'offer', sdp: 'v=0\r\n' }); }
    setLocalDescription(d) { this.localDescription = d; return Promise.resolve(); }
    setRemoteDescription(d) { this.remoteDescription = d; return Promise.resolve(); }
    addEventListener() {} removeEventListener() {}
    getStats() { return Promise.resolve(new Map()); }
    close() { this.closed = true; this.connectionState = 'closed'; }
  }
  function RTCRtpReceiver() {}
  RTCRtpReceiver.prototype.transform = null;
  if (o.codecs) RTCRtpReceiver.getCapabilities = () => ({ codecs: o.codecs.map((m) => ({ mimeType: m })) });
  class FakeWorker {
    constructor(u) { this.url = u; this.terminated = false; this.posted = []; log.workers.push(this); }
    postMessage(m) { this.posted.push(m); }
    terminate() { this.terminated = true; }
  }
  const resp = (status, body, headers) => ({
    ok: status >= 200 && status < 300, status,
    headers: { get: (k) => (headers && headers[k]) || null },
    text: () => Promise.resolve(body),
    json: () => Promise.resolve(JSON.parse(body)),
  });
  const JOIN = 'b'.repeat(32);
  let reconfigEpoch = 1;
  const whepScript = o.whep || [];
  let whepCalls = 0;
  function fetchFake(u, init) {
    const method = (init && init.method) || 'GET';
    log.fetches.push({ url: u, method, at: clock, body: init && init.body });
    const path = String(u).split('?')[0];
    if (path === '/net-config') return Promise.resolve(resp(200, JSON.stringify(Object.assign({ trickleIce: false, httpsPort: 8443 }, o.netConfig))));
    if (path === '/ice-config') return Promise.resolve(resp(200, JSON.stringify({ iceServers: [], locality: 'same-network' })));
    if (path === '/transform-worker.js') return Promise.resolve(resp(200, '// worker'));
    if (path === '/reconfig') return Promise.resolve(resp(200, JSON.stringify({ epoch: reconfigEpoch, kick: 1, audioSink: '' })));
    if (path === '/whep') {
      const what = whepScript[Math.min(whepCalls++, whepScript.length - 1)] || 'ok';
      if (what === 'hang') {
        return new Promise((_, reject) => {
          init.signal.addEventListener('abort', () => { const e = new Error('The operation was aborted.'); e.name = 'AbortError'; reject(e); });
        });
      }
      if (what === 500) return Promise.resolve(resp(500, 'join failed: virtual display 0 did not attach within timeout'));
      if (what && what.reject) return Promise.reject(new TypeError(what.reject));
      if (what && typeof what === 'object') return Promise.resolve(resp(what.status, what.body || '', what.headers));
      return Promise.resolve(resp(200, 'v=0\r\nanswer\r\n', { 'X-Join-Id': JOIN, 'X-Device-Token': 'tok' }));
    }
    return Promise.resolve(resp(404, ''));
  }

  const nav = {
    userAgent: 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/154', platform: o.platform || 'Win32', maxTouchPoints: 0, onLine: true,
    wakeLock: {
      request() {
        log.wakeRequests++;
        const s = { released: false, l: [], addEventListener(t, f) { this.l.push(f); }, release() { this.released = true; this.l.forEach((f) => f()); return Promise.resolve(); } };
        log.sentinels.push(s);
        return Promise.resolve(s);
      },
    },
    sendBeacon: (u) => { log.beacons.push(u); return true; },
    keyboard: { locked: false, lock() { this.locked = true; return Promise.resolve(); }, unlock() { this.locked = false; } },
    mediaDevices: { enumerateDevices: () => Promise.resolve([]) },
  };

  // only iOS WebKit defines navigator.standalone
  if (o.iphone) nav.standalone = !!o.standalone;

  // over plain HTTP audio.js finds no AudioDecoder and no worklet, and builds no graph
  const SEAudio = {
    detectCapabilities: () => ({ webcodecsOpus: !o.insecure, worklet: !o.insecure }),
    verifyCapabilities: () => Promise.resolve(o.insecure
      ? { webcodecsOpus: false, worklet: false, verified: true, wantsFallbackTrack: false, redundancy: true }
      : { webcodecsOpus: true, worklet: true, verified: true, wantsFallbackTrack: true, redundancy: true }),
    beginFromGesture: () => { log.audio.push('begin'); return Promise.resolve(!o.insecure); },
    startPicker: () => Promise.resolve({ result: 'unsupported' }),
    prepareOutputsForJoin: () => Promise.resolve({ action: 'none', reason: 'test' }),
    teardown: () => log.audio.push('teardown'),
    endSession: () => log.audio.push('endSession'),
    setSpeakerIdentity() {}, postOutputs() {}, getSyncInfo: () => ({}), degradeFlags: () => 0, sinkTier: () => 0,
    suppressedCount: () => 0, resume: () => Promise.resolve(true), setHostClockOffset() {}, noteOutputChoiceRequest() {},
    setSpeaker: () => Promise.resolve(true), attachDataChannel() {}, noteFallbackStream() {}, setVideoDelay() {}, _enumPromise: null,
  };

  const quiet = { log() {}, warn() {}, info() {}, debug() {}, error() {} };
  const ctx = {
    console: quiet,
    setTimeout: (fn, ms, ...a) => addTimer(fn, ms, 0, a),
    setInterval: (fn, ms, ...a) => addTimer(fn, Math.max(1, +ms || 0), Math.max(1, +ms || 0), a),
    clearTimeout: kill, clearInterval: kill,
    requestAnimationFrame: () => 0,
    performance: { now: () => clock, timeOrigin: 1_700_000_000_000 },
    TextEncoder, URL, Blob, AbortController,
    MessageChannel: class { constructor() { this.port1 = { postMessage() {} }; this.port2 = {}; } },
    PointerEvent: class { getCoalescedEvents() { return []; } },
    RTCPeerConnection: FakePC, RTCRtpReceiver, RTCRtpScriptTransform: class { constructor(w, opt) { this.w = w; this.opt = opt; } },
    VideoDecoder: function () {}, Worker: FakeWorker,
    HTMLMediaElement: Object.assign(function () {}, { prototype: {} }),
    fetch: fetchFake,
    navigator: nav, document: doc, location,
    history: { replaceState(_s, _t, u) { log.replaced.push(String(u)); } },
    localStorage: o.storageThrows ? refusing() : store(Object.assign({ 'se.compat.hideLimited': '1' }, o.storage)),
    sessionStorage: o.storageThrows ? refusing() : store(o.session),
    crypto: { getRandomValues: (b) => b },
    matchMedia: () => ({ matches: false, addEventListener() {} }),
    screen: Object.assign({ width: 1280, height: 720, refreshRate: 60, orientation: { type: 'landscape-primary', addEventListener() {} } }, o.screen),
    isSecureContext: !o.insecure, crossOriginIsolated: !o.insecure, devicePixelRatio: 1,
    innerWidth: (o.inner && o.inner.width) || 1280, innerHeight: (o.inner && o.inner.height) || 720,
    addEventListener: (t, f) => W.add(t, f), removeEventListener: (t, f) => W.remove(t, f),
    open() {},
    __SAME_DEVICE__: false,
    SEAudio,
  };
  ctx.window = ctx;
  ctx.self = ctx;
  vm.createContext(withI18n(ctx));
  vm.runInContext(INPUT_JS, ctx, { filename: 'input.js' });
  vm.runInContext(SCRIPT, ctx, { filename: 'index.html' });
  const read = (expr) => vm.runInContext(expr, ctx);

  async function advance(ms) {
    const until = clock + ms;
    for (;;) {
      let next = null;
      for (const t of timers) if (t.live && t.at <= until && (!next || t.at < next.at)) next = t;
      if (!next) break;
      clock = next.at;
      if (next.every) next.at += next.every; else next.live = false;
      try { next.fn(); } catch (e) { log.errors.push('timer threw: ' + e.message); }
      await realFlush();
    }
    clock = until;
    await realFlush();
  }
  async function connect() {
    const form = els.joinForm;
    const submit = form._l.submit[0];
    await submit({ preventDefault() {} });
    await realFlush();
  }
  // fires the page's own window listeners with a Ctrl+C keydown and reports whether any of them
  // swallowed it: a swallowed one means no copying and no typing on the form
  function ctrlCBlocked() {
    let prevented = false;
    const e = {
      type: 'keydown', code: 'KeyC', key: 'c', keyCode: 67, ctrlKey: true, shiftKey: false, altKey: false, metaKey: false,
      repeat: false, isComposing: false, location: 0, getModifierState: () => false,
      preventDefault() { prevented = true; }, stopPropagation() {},
    };
    for (const f of (winListeners.keydown || []).slice()) f(e);
    return prevented;
  }
  const lastPc = () => log.pcs[log.pcs.length - 1];
  const lastWorker = () => log.workers[log.workers.length - 1];
  async function goLive() {
    const pc = lastPc();
    pc.iceConnectionState = 'connected';
    pc.oniceconnectionstatechange();
    pc.connectionState = 'connected';
    pc.onconnectionstatechange();
    const w = lastWorker();
    w.onmessage({ data: { type: 'transformstart', transport: 'script', hasSendKey: true } });
    w.onmessage({ data: { type: 'rendered' } });
    await realFlush();
    await advance(200);
  }
  function state() {
    const join = els.join;
    return {
      formShown: join.style.display !== 'none' && !join.classList.contains('hide'),
      loading: els.loading.classList.contains('show'),
      error: els.errorMessage.textContent,
      connectEnabled: !els.connect.disabled,
      wakeHeld: log.sentinels.some((s) => !s.released),
      beforeunload: (winListeners.beforeunload || []).length,
      fullscreen: !!doc.fullscreenElement,
      pointerLock: !!doc.pointerLockElement,
      keyboardLock: nav.keyboard.locked,
      copyBlocked: ctrlCBlocked(),
      live: read('isLive'),
      intervals: timers.filter((t) => t.live && t.every).length,
      pcsOpen: log.pcs.filter((p) => !p.closed).length,
      workersAlive: log.workers.filter((w) => !w.terminated).length,
    };
  }
  const fire = (type, e) => { for (const f of (winListeners[type] || []).slice()) f(e || {}); };
  const whepBodies = () => log.fetches.filter((f) => f.url === '/whep').map((f) => JSON.parse(f.body));
  return { log, read, advance, connect, goLive, state, ctrlCBlocked, winListeners, lastPc, JOIN, els, ctx, fire, whepBodies, bumpEpoch: () => { reconfigEpoch++; } };
}

// The pre-join state every failure must land back on, with its message.
async function assertRestored(p, what, errRe) {
  const s = p.state();
  if (errRe.test(s.error)) ok(what + ': the form says why (' + s.error.slice(0, 70) + ')');
  else fail(what + ': error text = ' + JSON.stringify(s.error));
  eq(what + ': join form shown, spinner gone', s.formShown + '/' + s.loading, 'true/false');
  eq(what + ': Connect enabled', s.connectEnabled, true);
  eq(what + ': Ctrl+C reaches the page (copy and typing work)', s.copyBlocked, false);
  eq(what + ': wake lock released', s.wakeHeld, false);
  eq(what + ': no beforeunload prompt', s.beforeunload, 0);
  eq(what + ': fullscreen / pointer lock / keyboard lock', s.fullscreen + '/' + s.pointerLock + '/' + s.keyboardLock, 'false/false/false');
  eq(what + ': not live', s.live, false);
  eq(what + ': peer connections open / transform workers alive', s.pcsOpen + '/' + s.workersAlive, '0/0');
  eq(what + ': the audio session was ended', p.log.audio.includes('endSession'), true);
  // Nothing armed by the join may still be running: a minute later no interval is live and
  // nothing has gone to the host.
  const before = p.log.fetches.length;
  await p.advance(60000);
  const s2 = p.state();
  const later = p.log.fetches.slice(before).map((f) => f.method + ' ' + f.url);
  eq(what + ': live intervals a minute later', s2.intervals, 0);
  eq(what + ': requests to the host in the following minute', later.length ? later.join(', ') : 0, 0);
  eq(what + ': still restored a minute later (form, copy, wake lock)', s2.formShown + '/' + s2.copyBlocked + '/' + s2.wakeHeld, 'true/false/false');
  eq(what + ': page errors', p.log.errors.length ? p.log.errors.join(' | ') : 0, 0);
}

// 1. A 500 from /whep, and the same-tier retry refused too.
{
  const p = bootPage({ whep: [500, 500] });
  await p.advance(10);
  eq('before Connect: Ctrl+C reaches the page', p.ctrlCBlocked(), false);
  await p.connect();
  await p.advance(100);
  const posts = p.log.fetches.filter((f) => f.url === '/whep').length;
  eq('500 twice: exactly two offers (one same-tier retry, no <video> demotion)', posts, 2);
  eq('500: no /leave (the join is kept for a reconnect)', p.log.beacons.length, 0);
  // the host's own words ("join failed: virtual display ...") stay in the console
  await assertRestored(p, '500 from /whep', /^The host could not start this session \(error 500\)\.$/);
}

// 1b. Every refusal the form shows is a sentence from the string table: by the code the host or
// the relay names it with (X-SE-Error), else by the status, never the server's body.
for (const [what, whep, want] of [
  ['401 invalid_credentials', [{ status: 401, body: 'invalid session id or OTP (4 attempt(s) left)', headers: { 'X-SE-Error': 'invalid_credentials' } }],
    sentence('error.invalidCredentials')],
  ['429 otp_locked, Retry-After 31', [{ status: 429, body: 'too many invalid OTP attempts; try again in 31s', headers: { 'X-SE-Error': 'otp_locked', 'Retry-After': '31' } }],
    sentence('error.otpLocked', { seconds: 31 })],
  ['429 joins_paused with no Retry-After', [{ status: 429, body: 'join attempts temporarily paused', headers: { 'X-SE-Error': 'joins_paused' } }],
    sentence('error.rateLimited')],
  ['403 banned', [{ status: 403, body: 'this device has been banned by the host', headers: { 'X-SE-Error': 'banned' } }],
    sentence('error.banned')],
  ['503 from a relay that sends no code ("host offline")', [{ status: 503, body: 'host offline' }],
    sentence('error.hostOffline')],
  ['503 display_busy', [{ status: 503, body: 'This Mac creates its extended display over AirPlay ...', headers: { 'X-SE-Error': 'display_busy' } }],
    sentence('error.displayBusy')],
  ['the network refused the POST (the browser says "Failed to fetch")', [{ reject: 'Failed to fetch' }],
    sentence('error.network')],
  ['418 with an unknown code', [{ status: 418, body: 'teapot', headers: { 'X-SE-Error': 'something_new' } }],
    sentence('error.whepPostFailed', { status: 418 })],
]) {
  const p = bootPage({ whep });
  await p.advance(10);
  await p.connect();
  // a refused connection is retried a few times, 0.4 s apart and growing, before the form says so
  await p.advance(5000);
  await assertRestored(p, what, want);
}

// 2. The 10 s answer deadline, and the retry's answer lost as well.
{
  const p = bootPage({ whep: ['hang', 'hang'] });
  await p.advance(10);
  await p.connect();
  eq('while connecting: Ctrl+C still reaches the page (input is armed only once live)', p.ctrlCBlocked(), false);
  eq('while connecting: no wake lock, no leave prompt yet', p.state().wakeHeld + '/' + p.state().beforeunload, 'false/0');
  await p.advance(10500);
  eq('after the first deadline: the retry is in flight', p.log.fetches.filter((f) => f.url === '/whep').length, 2);
  await p.advance(10500);
  eq('lost answer twice: two offers, no third on <video>', p.log.fetches.filter((f) => f.url === '/whep').length, 2);
  await assertRestored(p, 'answer timeout ×2', /^The host did not answer in time\.$/);
}

// 2b. Plain HTTP (a Chromebook on the LAN address): no decoder and no worklet, so the offer must
//     carry a recvonly audio section for the host's standard Opus track, claim nothing the page
//     cannot do, and register no audio DataChannel handler.
{
  const p = bootPage({ whep: ['ok'], insecure: true });
  await p.advance(10);
  await p.connect();
  await p.advance(50);
  const pc = p.lastPc();
  eq('HTTP: the offer has a recvonly audio section for the Opus track', p.log.transceivers.filter((t) => t === 'audio:recvonly').length, 1);
  eq('HTTP: no audio DataChannel handler (nothing would decode it)', typeof pc.ondatachannel, 'undefined');
  const whep = p.log.fetches.find((f) => f.url === '/whep' && f.method === 'POST');
  let caps = null;
  try { caps = JSON.parse(whep.body).audioCapabilities; } catch (_) { caps = null; }
  eq('HTTP: the host is told no fast path and no spare (so it feeds the track)',
    caps && [caps.webcodecsOpus, caps.worklet, caps.wantsFallbackTrack, caps.redundancy].join('/'), 'false/false/false/false');
  eq('HTTP: no "worklet failed" bit: the track path is the expected one', p.read('degradeFlags') & (1 << 5), 0);
  eq('HTTP: page errors', p.log.errors.length ? p.log.errors.join(' | ') : 0, 0);
}

// 3. A successful join arms everything at the first painted frame; pagehide gives it all back.
{
  const p = bootPage({ whep: ['ok'] });
  await p.advance(10);
  await p.connect();
  await p.advance(50);
  const pre = p.state();
  eq('answered, not yet painting: Ctrl+C reaches the page', pre.copyBlocked, false);
  eq('answered, not yet painting: wake lock / leave prompt / fullscreen', pre.wakeHeld + '/' + pre.beforeunload + '/' + pre.fullscreen, 'false/0/false');
  await p.goLive();
  const live = p.state();
  eq('live: the stage owns the keyboard (Ctrl+C goes to the host)', live.copyBlocked, true);
  eq('live: wake lock held', live.wakeHeld, true);
  eq('live: beforeunload prompt armed', live.beforeunload, 1);
  eq('live: fullscreen + pointer lock + keyboard lock', live.fullscreen + '/' + live.pointerLock + '/' + live.keyboardLock, 'true/true/true');
  eq('live: form hidden', live.formShown, false);
  eq('live: one peer connection open', live.pcsOpen, 1);
  const painted = p.read('canvas');
  eq('live: the worker canvas is in the stage and shown', (painted.parentNode === p.els.stage) + '/' + painted.style.display, 'true/block');
  for (const f of (p.winListeners.pagehide || []).slice()) f({ persisted: true });
  await p.advance(10);
  const after = p.read('canvas');
  eq('pagehide: the worker canvas left the page for a fresh hidden one',
    (painted.parentNode === null) + '/' + (after !== painted) + '/' + (after.parentNode === p.els.stage) + '/' + after.style.display, 'true/true/true/none');
  eq('pagehide: the <video> is out of the page', p.els.video.parentNode, null);
  eq('pagehide: one /leave beacon for the join', p.log.beacons.join(','), '/leave?join=' + p.JOIN + '&sid=ABCDEFGHJKLM');
  await assertRestored(p, 'pagehide after a live session', /^$/);
}

// 4. pagehide in the other states a page can be closed in.
{
  const p = bootPage({ whep: ['ok'] });
  await p.advance(10);
  await p.connect();
  await p.advance(50);
  for (const f of (p.winListeners.pagehide || []).slice()) f({ persisted: false });
  await p.advance(10);
  eq('pagehide answered, no frame yet: one /leave beacon', p.log.beacons.join(','), '/leave?join=' + p.JOIN + '&sid=ABCDEFGHJKLM');
  eq('and the peer connection is closed', p.state().pcsOpen, 0);
  const q = bootPage({});
  await q.advance(10);
  for (const f of (q.winListeners.pagehide || []).slice()) f({ persisted: false });
  eq('pagehide before any join sends nothing', q.log.beacons.length, 0);
}

// 5. A renegotiation that fails for good: live, the host bumps the epoch, the new offer is refused
// twice. It must not end on a frozen frame with the wake lock, fullscreen and the leave prompt
// still held, kept "alive" by a /reconfig poll the host keeps answering.
{
  const p = bootPage({ whep: ['ok', 500, 500] });
  await p.advance(10);
  await p.connect();
  await p.advance(50);
  await p.goLive();
  eq('renegotiation: live before the bump', p.state().live + '/' + p.state().wakeHeld, 'true/true');
  p.bumpEpoch();
  await p.advance(3000);
  eq('renegotiation: the bump re-offered, and the refusal was retried once', p.log.fetches.filter((f) => f.url === '/whep').length, 3);
  eq('renegotiation: no /leave (the join is kept)', p.log.beacons.length, 0);
  await assertRestored(p, 'failed renegotiation', /^The host could not start this session \(error 500\)\.$/);
}

// attemptId: one per page load, on every offer
{
  const m = /var attemptId = mintAttemptId\(\);/.exec(page);
  if (!m) fail('attemptId not found');
  else {
    const mint = takeFunction('mintAttemptId') + '\nmintAttemptId();';
    const withCrypto = vm.runInContext(mint, vm.createContext({ Uint8Array, Math, window: { crypto: { getRandomValues: (b) => { for (let i = 0; i < b.length; i++) b[i] = i * 17; return b; } } } }));
    eq('attemptId from crypto', withCrypto, '00112233445566778899aabbccddeeff');
    const without = vm.runInContext(mint, vm.createContext({ Uint8Array, Math, window: {} }));
    if (/^[0-9a-f]{32}$/.test(without)) ok('attemptId without crypto is still 32 hex digits');
    else fail('attemptId without crypto = ' + without);
  }
  const body = takeFunction('start');
  if (/attemptId: attemptId,/.test(body) && /joinId: currentJoinId,/.test(body)) ok('every offer carries the attempt id beside the join id');
  else fail('the WHEP body does not carry attemptId');
}

// Which fullscreen option the join form offers. Where the Fullscreen API works the toggle is as it
// always was; where only the native video player can go fullscreen (iPhone Safari) the same
// checkbox becomes Force fullscreen, off by default; where neither exists nothing changes.
{
  const ctx = vm.createContext(withI18n({}));
  vm.runInContext(takeFunction('fullscreenOption') + '\nthis.f = fullscreenOption;', ctx);
  const fn = () => {};
  eq('Fullscreen API on the stage', ctx.f({ requestFullscreen: fn }, { webkitEnterFullscreen: fn }), 'api');
  eq('prefixed Fullscreen API on the stage', ctx.f({ webkitRequestFullscreen: fn }, {}), 'api');
  eq('only the native video player (iPhone)', ctx.f({}, { webkitEnterFullscreen: fn }), 'force');
  eq('neither', ctx.f({}, {}), 'none');
  eq('neither, no video element', ctx.f({}, null), 'none');

  const boxes = page.match(/type="checkbox" id="fullscreenMode"/g) || [];
  eq('one fullscreen checkbox on the form, never a second', boxes.length, 1);
  const optionSrc = page.slice(page.indexOf("const fullscreenOptionKind"), page.indexOf("document.getElementById('brand')"));
  if (/fullscreenOptionKind === 'force'[\s\S]*'Force fullscreen'[\s\S]*fullscreenModeInput\.checked = false;/.test(optionSrc)) ok('force mode relabels the toggle and starts it unchecked');
  else fail('force mode does not relabel the toggle and clear it');
  if (/fullscreenOptionKind === 'force'\) fullscreenModeInput\.checked = localStorage\.getItem\(FORCE_FULLSCREEN_KEY\) === '1'/.test(optionSrc)) ok('force mode is remembered under its own key, off unless saved on');
  else fail('force mode does not read its own remembered value');
  const startSrc = takeFunction('start');
  if (/const webcodecs = [^;]*&& !forceFullscreen;/.test(startSrc)) ok('a forced join renders through <video>, never WebCodecs');
  else fail('a forced join can still take the WebCodecs path');
  if (/forceFullscreen = fullscreenOptionKind === 'force' && fullscreenModeInput\.checked;/.test(page)) ok('only a checked Force fullscreen forces the <video> path');
  else fail('forceFullscreen is not tied to the checked force option');
}

// Force fullscreen on an iPhone. The page URL carries fs=1 (the plain toggle's default), which
// must not turn force on; a forced join renders through <video> and must still go live at ICE
// connect, with no WebCodecs frame ever arriving.
{
  const fresh = bootPage({ iphone: true });
  await fresh.advance(10);
  eq('iphone: the form offers Force fullscreen', fresh.read('fullscreenOptionKind'), 'force');
  eq('iphone: fs=1 in the URL leaves Force fullscreen off', fresh.els.fullscreenMode.checked, false);
  eq('iphone: an old saved force value is not read', bootPage({ iphone: true, storage: { 'se.forceFullscreen': '1' } }).els.fullscreenMode.checked, false);

  const p = bootPage({ iphone: true, storage: { 'se.forceFullscreenOptIn': '1' } });
  await p.advance(10);
  eq('iphone: a ticked Force fullscreen is remembered', p.els.fullscreenMode.checked, true);
  await p.connect();
  await p.advance(50);
  eq('forced join: no transform worker (the <video> path)', p.log.workers.length, 0);
  const pc = p.lastPc();
  pc.iceConnectionState = 'connected';
  pc.oniceconnectionstatechange();
  pc.connectionState = 'connected';
  pc.onconnectionstatechange();
  await p.advance(3000);
  const st = p.state();
  eq('forced join: live once ICE connects, not stuck on Connecting', st.live + '/' + st.loading, 'true/false');
  const video = p.els.video;
  eq('forced join: the native player is fullscreen', !!video.webkitDisplayingFullscreen, true);
  video.srcObject = { getTracks: () => [{ stop() { p.log.audio.push('track stopped'); } }] };
  pc.connectionState = 'failed';
  pc.onconnectionstatechange();
  await p.advance(10);
  eq('forced join ended: the native player left fullscreen', !!video.webkitDisplayingFullscreen, false);
  eq('forced join ended: the <video> is emptied and out of the page', (video.srcObject === null) + '/' + (video.parentNode === null), 'true/true');
  eq('forced join ended: its tracks were stopped', p.log.audio.includes('track stopped'), true);
  await assertRestored(p, 'forced join ended by a failed connection', /^Disconnected, reconnect to continue\.$/);
  await p.connect();
  await p.advance(50);
  eq('forced rejoin: the <video> is back in the stage', video.parentNode === p.els.stage, true);
}

// The size the host is asked for: always the device's screen. Without real fullscreen the picture
// fills the page's own box, laid out from the top-left corner at an explicit size.
{
  const size = (p) => p.read('joinData.width + "x" + joinData.height');
  const stageBox = (p) => p.els.stage.style.width + 'x' + p.els.stage.style.height;
  const desk = { screen: { width: 1920, height: 1080 }, inner: { width: 1280, height: 650 } };

  const fs = bootPage(desk);
  await fs.advance(10);
  fs.els.fullscreenMode.checked = true;
  await fs.connect();
  eq('real fullscreen: the host is asked for the screen', size(fs), '1920x1080');

  const win = bootPage(desk);
  await win.advance(10);
  win.els.fullscreenMode.checked = false;
  await win.connect();
  eq('fullscreen off: the host is still asked for the screen', size(win), '1920x1080');
  await win.goLive();
  eq('fullscreen off: the stage is sized to that box from the top-left', stageBox(win) + ' ' + win.els.stage.style.bottom, '1280pxx650px auto');

  const phone = { iphone: true, platform: 'iPhone', screen: { width: 428, height: 926, orientation: { type: 'portrait-primary', addEventListener() {} } }, inner: { width: 428, height: 745 } };
  const tab = bootPage(phone);
  await tab.advance(10);
  await tab.connect();
  eq('iPhone Safari tab: the host is asked for the screen', size(tab), '428x926');

  const app = bootPage(Object.assign({}, phone, { standalone: true, inner: { width: 428, height: 880 } }));
  await app.advance(10);
  await app.connect();
  eq('iPhone Home Screen app: the host is asked for the whole screen', size(app), '428x926');
  await app.goLive();
  eq('iPhone Home Screen app: the stage covers the whole screen', stageBox(app), '428pxx926px');
  eq('iPhone Home Screen app: the picture covers the whole screen', app.read('canvas.style.width + "x" + canvas.style.height'), '428pxx926px');
  // html and body (height 100%, overflow hidden) would otherwise clip the stage at innerHeight
  eq('iPhone Home Screen app: html and body are as tall as the stage', app.read('document.documentElement.style.height') + ' ' + app.read('document.body.style.height'), '926px 926px');
  eq('iPhone Safari tab: html and body keep the stylesheet height', tab.read('document.documentElement.style.height') || '', '');
}

// The fullscreen option on an iPhone: the Home Screen hint and the remote-control warning only
// where the page is clearly iOS, and no option at all inside a Home Screen web app.
{
  const desc = (p) => p.read('fullscreenOptionHidden') + ' ' + p.read('iosHomeScreenCapable');
  const tab = bootPage({ iphone: true });
  await tab.advance(10);
  eq('iPhone Safari tab: Force fullscreen shown, Home Screen hint on', desc(tab), 'false true');
  const shown = (p) => (p.els.fsToggle ? p.els.fsToggle.style.display || '' : '');
  eq('iPhone Safari tab: the option is visible', shown(tab), '');
  const app = bootPage({ iphone: true, standalone: true });
  await app.advance(10);
  eq('iPhone Home Screen app: the fullscreen option is hidden', app.els.fsToggle.style.display, 'none');
  eq('iPhone Home Screen app: the option stays off', app.els.fullscreenMode.checked, false);
  const ticked = bootPage({ iphone: true, standalone: true, storage: { 'se.forceFullscreenOptIn': '1' } });
  await ticked.advance(10);
  eq('iPhone Home Screen app: a saved force choice is ignored', ticked.els.fullscreenMode.checked, false);
  const desk = bootPage({});
  await desk.advance(10);
  eq('desktop: no Home Screen hint and the option is shown', desc(desk) + ' ' + shown(desk), 'false false ');
  // the sentence lives in the string table; the page names its key beside the label
  const forceDesc = withI18n({}).seT('join.forceFullscreenDesc');
  if (/Force fullscreen[\s\S]{0,400}'join\.forceFullscreenDesc'/.test(page) && /remote control \(touch and keyboard\) does not work/.test(forceDesc)) ok('force mode warns that remote control does not work');
  else fail('force mode warns that remote control does not work: warning text missing');
}

// Private windows and blocked storage. With every storage access throwing, the token the host
// issued still makes the next offer the same device: a settings change continues the join
// instead of costing a new display, and the host is told the token will not outlive the page.
{
  const p = bootPage({ storageThrows: true });
  await p.advance(10);
  await p.connect();
  await p.goLive();
  p.bumpEpoch();
  await p.advance(1500);
  const bodies = p.whepBodies();
  eq('storage refused: a settings change offers again', bodies.length >= 2, true);
  const again = bodies[bodies.length - 1];
  eq('storage refused: the second offer presents the issued token', again.deviceToken, 'tok');
  eq('storage refused: and continues the same join', again.joinId, p.JOIN);
  eq('storage refused: degraded bit 27 (token not persisted)', (p.read('degradeFlags') >>> 27) & 1, 1);
  eq('storage refused: nothing threw', p.log.errors.length, 0);
}

// Every host shares the relay's origin and each issues its own token: one per session id, so
// joining a second host does not overwrite the first one's.
{
  const p = bootPage({ storage: { 'se.deviceToken': 'b-token', 'se.deviceTokens': JSON.stringify({ ABCDEFGHJKLM: { t: 'a-token', at: 1 } }) } });
  await p.advance(10);
  await p.connect();
  eq('two hosts: the offer presents the token this session id was issued', p.whepBodies()[0].deviceToken, 'a-token');
  const map = JSON.parse(p.ctx.localStorage.getItem('se.deviceTokens'));
  eq('two hosts: the issued token is filed under its session id', map.ABCDEFGHJKLM.t, 'tok');
}

// A duplicated tab inherits sessionStorage while its original still streams on that join: the
// copy forgets it without a goodbye. A record nobody has touched for a while (a crash, a
// discarded tab) is released at once, as is a bare id from an older build.
{
  const fresh = bootPage({ session: { 'se.joinId': JSON.stringify({ id: 'f'.repeat(32), at: Date.now(), sid: 'ABCDEFGHJKLM' }) } });
  await fresh.advance(10);
  eq('duplicated tab: no /leave for the original tab\'s join', fresh.log.beacons.length, 0);
  eq('duplicated tab: and the copy holds no join', fresh.read('currentJoinId'), '');
  const stale = bootPage({ session: { 'se.joinId': JSON.stringify({ id: 'e'.repeat(32), at: Date.now() - 60000, sid: 'ABCDEFGHJKLM' }) } });
  await stale.advance(10);
  eq('crashed tab restored: its join is released', stale.log.beacons.join(','), '/leave?join=' + 'e'.repeat(32) + '&sid=ABCDEFGHJKLM');
  const legacy = bootPage({ session: { 'se.joinId': 'd'.repeat(32) } });
  await legacy.advance(10);
  eq('a bare id from an older build: released', legacy.log.beacons.join(','), '/leave?join=' + 'd'.repeat(32));
}

// A refusal is not a decoder problem: a 429 or 400 ends the join instead of demoting to <video>
// and offering again into the same limit.
{
  const ctx = vm.createContext(withI18n({}));
  vm.runInContext(takeConst('ANSWER_TIMEOUT_TEXT') + '\n' + takeConst('NETWORK_RETRIES') + '\n' + takeFunction('isNetworkError') + '\n' + takeFunction('setupFailureAction') + '\nthis.f = setupFailureAction;', ctx);
  const refusal = (status) => Object.assign(new Error('WHEP POST failed: ' + status), { httpStatus: status });
  eq('429 on the WebCodecs tier', ctx.f(refusal(429), { answerRetried: false, webcodecsTier: true }), 'error');
  eq('400 on the WebCodecs tier', ctx.f(refusal(400), { answerRetried: false, webcodecsTier: true }), 'error');
  eq('a thrown setup error on the WebCodecs tier still demotes', ctx.f(new Error('setRemoteDescription failed'), { answerRetried: false, webcodecsTier: true }), 'video');
  const p = bootPage({ whep: [{ status: 429, body: 'too many requests', headers: { 'X-SE-Error': 'rate_limited' } }] });
  await p.advance(10);
  await p.connect();
  await p.advance(100);
  eq('rate limited: one offer, no second on <video>', p.whepBodies().length, 1);
  if (sentence('error.rateLimited').test(p.state().error)) ok('rate limited: the form says so');
  else fail('rate limited: error text = ' + JSON.stringify(p.state().error));
}

// No H.264 receiver: told before anything is offered, never a black stage that looks live.
{
  const p = bootPage({ codecs: ['video/VP8', 'video/VP9', 'video/rtx'] });
  await p.advance(10);
  await p.connect();
  await p.advance(100);
  eq('no H.264: nothing offered to the host', p.whepBodies().length, 0);
  if (sentence('error.noH264').test(p.state().error)) ok('no H.264: the form says the browser cannot play the video');
  else fail('no H.264: error text = ' + JSON.stringify(p.state().error));
  const h = bootPage({ codecs: ['video/VP8', 'video/H264'] });
  await h.advance(10);
  await h.connect();
  eq('H.264 listed: the join goes ahead', h.whepBodies().length, 1);
  eq('the offer pins unified plan for Chrome 69-71', h.lastPc().cfg.sdpSemantics, 'unified-plan');
}

// HTTP to HTTPS: the same device, the same join. The token, the join and the hidden card ride in
// the fragment, and the https page takes them and clears them from the address bar.
{
  const p = bootPage({ insecure: true, storage: { 'se.deviceToken': 'http-token' } });
  await p.advance(10);
  vm.runInContext('setJoinId("' + 'c'.repeat(32) + '")', p.ctx);
  const href = await vm.runInContext('httpsUrl()', p.ctx);
  const frag = new URL(href).hash;
  eq('upgrade link: carries the token', /se-t=http-token/.test(frag), true);
  eq('upgrade link: carries the join', frag.indexOf('se-j=' + 'c'.repeat(32)) >= 0, true);
  eq('upgrade link: carries the hidden compatibility card', /se-c=1/.test(frag), true);
  eq('upgrade link: none of it in the query, which requests carry', /se-t|se-j/.test(new URL(href).search), false);
  // leaving for it hands the join over: no goodbye
  vm.runInContext('handingOff = true', p.ctx);
  p.fire('pagehide');
  eq('handing over to https: no /leave', p.log.beacons.length, 0);

  const s = bootPage({ hash: frag, storage: { 'se.compat.hideLimited': '' } });
  await s.advance(10);
  eq('https page: adopts the token', s.read('readDeviceToken("ABCDEFGHJKLM")'), 'http-token');
  eq('https page: continues the join', s.read('currentJoinId'), 'c'.repeat(32));
  eq('https page: the card stays hidden', s.ctx.localStorage.getItem('se.compat.hideLimited'), '1');
  eq('https page: the fragment is gone from the address bar', s.log.replaced.some((u) => /se-t|se-j/.test(u)), false);
  await s.connect();
  const b = s.whepBodies()[0];
  eq('https page: the first offer presents the carried token and join', b.deviceToken + ' ' + b.joinId, 'http-token ' + 'c'.repeat(32));

  const own = bootPage({ hash: frag, storage: { 'se.deviceToken': 'https-token' } });
  await own.advance(10);
  eq('https page with its own token for the host: keeps its own', own.read('readDeviceToken("ABCDEFGHJKLM")'), 'https-token');
}

// Every plain-HTTP page offers HTTPS once per load, whatever was chosen before and whatever the
// browser supports; "Stay on HTTP" is not remembered.
{
  const kept = bootPage({ insecure: true, storage: { 'se.https.stayOnHttp': '1' } });
  await kept.advance(10);
  eq('declined on an older build: the card is offered at load anyway', kept.els.modal.classList.contains('show'), true);
  const old = bootPage({ insecure: true, noOffscreen: true });
  await old.advance(10);
  eq('no OffscreenCanvas: the card is still offered at load', old.els.modal.classList.contains('show'), true);
  old.els.dismiss.onclick();
  await old.connect();
  eq('no OffscreenCanvas, declined: Connect goes straight to the offer', old.whepBodies().length, 1);
  const local = bootPage({ localhost: true });
  await local.advance(10);
  eq('http://localhost (a secure context): the card is offered at load', local.els.modal.classList.contains('show'), true);
  const href = await vm.runInContext('httpsUrl()', local.ctx);
  eq('http://localhost: the link is https', new URL(href).protocol, 'https:');
  local.els.dismiss.onclick();
  await local.connect();
  eq('http://localhost, declined: Connect goes straight to the offer', local.whepBodies().length, 1);
  const fresh = bootPage({ insecure: true });
  await fresh.advance(10);
  eq('HTTP: the card is offered at load', fresh.els.modal.classList.contains('show'), true);
  fresh.els.dismiss.onclick();
  eq('Stay on HTTP: nothing is stored', fresh.ctx.localStorage.getItem('se.https.stayOnHttp'), null);
  await fresh.connect();
  eq('Stay on HTTP: not offered again in this page load', fresh.whepBodies().length, 1);
  const secure = bootPage({});
  await secure.advance(10);
  eq('already HTTPS: no card', secure.els.modal.classList.contains('show'), false);
}

// The back/forward cache: a page restored after `pagehide` says goodbye again next time.
{
  const p = bootPage({});
  await p.advance(10);
  await p.connect();
  await p.goLive();
  p.fire('pagehide');
  eq('bfcache: pagehide released the join', p.log.beacons.length, 1);
  const before = p.read('attemptId');
  // the harness's crypto hands back zeros; a different draw for the remint
  p.ctx.crypto = { getRandomValues: (buf) => { buf[0] = 7; return buf; } };
  p.fire('pageshow', { persisted: true });
  eq('bfcache restore: the goodbye is armed again', p.read('leaveSent'), false);
  eq('bfcache restore: a fresh attempt id', p.read('attemptId') !== before, true);
  await p.connect();
  await p.goLive();
  p.fire('pagehide');
  eq('bfcache restore: the next session says goodbye too', p.log.beacons.length, 2);
}

// The relayed answer gets past the relay's own 15 s wait for the host.
{
  const relayed = /RELAYED_WHEP_TIMEOUT_MS\s*=\s*(\d+)/.exec(page);
  eq('relayed WHEP deadline exceeds the relay\'s 15 s', relayed && Number(relayed[1]) > 15000, true);
  if (/netConfig\.relayed === true \? RELAYED_WHEP_TIMEOUT_MS : WHEP_TIMEOUT_MS/.test(page)) ok('and applies only where /net-config says the page is relayed');
  else fail('the relayed deadline is not chosen from /net-config');
}

// A <video> refusing to play is reported; a load the next srcObject interrupted is not.
{
  const blocked = bootPage({ forceVideo: true, playRejects: 'NotAllowedError' });
  await blocked.advance(10);
  vm.runInContext('tryPlay()', blocked.ctx);
  await blocked.advance(10);
  eq('play refused: degraded bit 29', (blocked.read('degradeFlags') >>> 29) & 1, 1);
  eq('play refused: tap to play shown', blocked.els.unmute.style.display, 'block');
  const aborted = bootPage({ playRejects: 'AbortError' });
  await aborted.advance(10);
  vm.runInContext('tryPlay()', aborted.ctx);
  await aborted.advance(10);
  eq('play aborted by a new srcObject: no bit, no button', ((aborted.read('degradeFlags') >>> 29) & 1) + ' ' + (aborted.els.unmute.style.display || ''), '0 ');
}

// A browser that offered no candidate at all and then failed is blocking WebRTC (Brave's
// shields, an extension, a policy): it says so instead of "Connection failed".
{
  const p = bootPage({});
  await p.advance(10);
  await p.connect();
  p.lastPc().iceConnectionState = 'failed';
  p.lastPc().oniceconnectionstatechange();
  await p.advance(10);
  if (sentence('error.webrtcBlocked').test(p.state().error)) ok('no local candidates, then failed: the form says WebRTC is blocked');
  else fail('no local candidates: error text = ' + JSON.stringify(p.state().error));
  const q = bootPage({});
  await q.advance(10);
  await q.connect();
  vm.runInContext('localCandidates = 3', q.ctx);
  q.lastPc().iceConnectionState = 'failed';
  q.lastPc().oniceconnectionstatechange();
  await q.advance(10);
  if (sentence('error.connectionFailed').test(q.state().error)) ok('candidates offered, then failed: the plain connection-failed message');
  else fail('with candidates: error text = ' + JSON.stringify(q.state().error));
}

// A live session retries, on every tap, what only a gesture may restart: the audio context and a
// refused wake lock.
{
  const p = bootPage({});
  await p.advance(10);
  await p.connect();
  await p.goLive();
  let resumes = 0;
  p.ctx.SEAudio.resume = () => { resumes++; return Promise.resolve(true); };
  for (const s of p.log.sentinels) s.release();
  await p.advance(10);
  const before = p.log.wakeRequests;
  for (const f of (p.winListeners.pointerdown || []).slice()) f({});
  await p.advance(10);
  eq('a tap during the session resumes the audio context', resumes > 0, true);
  eq('and asks for the wake lock again once it was lost', p.log.wakeRequests > before, true);
}

// The <video> path is the floor: a stage that goes live there and never shows a frame ends with a
// message instead of staying black, but not while the page is waiting on a tap to play.
{
  const p = bootPage({ noOffscreen: true });
  await p.advance(10);
  await p.connect();
  const pc = p.lastPc();
  pc.iceConnectionState = 'connected';
  pc.oniceconnectionstatechange();
  // past the 1.5 s hold for the first PONG, which never comes here
  await p.advance(2000);
  eq('<video> path: the stage went live', p.read('isLive'), true);
  await p.advance(16000);
  if (sentence('error.noPicture').test(p.state().error)) ok('<video> path that never paints: ends with "no picture"');
  else fail('<video> path that never paints: error = ' + JSON.stringify(p.state().error) + ' live=' + p.read('isLive'));
  const q = bootPage({ noOffscreen: true });
  await q.advance(10);
  await q.connect();
  q.lastPc().iceConnectionState = 'connected';
  q.lastPc().oniceconnectionstatechange();
  await q.advance(1000);
  vm.runInContext('video.videoWidth = 1280; video.srcObject = {};', q.ctx);
  await q.advance(16000);
  eq('<video> path with a decoded frame: stays live', q.read('isLive'), true);
}

// The fallback that speaks when the main script never ran (an engine without async functions).
{
  const scripts = [];
  const re = /<script>([\s\S]*?)<\/script>/g;
  let m;
  while ((m = re.exec(page))) scripts.push(m[1]);
  const guard = scripts[scripts.length - 1];
  const el = { textContent: '', className: 'err' };
  const ctx = withI18n({ document: { getElementById: () => el } });
  ctx.window = ctx;
  vm.createContext(ctx);
  vm.runInContext(guard, ctx);
  if (sentence('error.browserUnsupported').test(el.textContent) && /\bshow\b/.test(el.className)) ok('main script never ran: the form says the browser is too old');
  else fail('main script never ran: ' + JSON.stringify(el));
  const el2 = { textContent: '', className: 'err' };
  const ctx2 = withI18n({ document: { getElementById: () => el2 }, __seMainReady: true });
  ctx2.window = ctx2;
  vm.createContext(ctx2);
  vm.runInContext(guard, ctx2);
  eq('main script ran: the fallback stays silent', el2.textContent, '');
  if (/window\.__seMainReady = true;\s*<\/script>/.test(page)) ok('the flag is the main script\'s last statement');
  else fail('the main script does not end by setting __seMainReady');
}

if (failures) { console.log(failures + ' failure(s)'); process.exit(1); }
console.log('all client join assertions passed');
