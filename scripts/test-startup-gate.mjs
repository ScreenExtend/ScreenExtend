#!/usr/bin/env node
// The startup gate's decision table: `pnpm test:gate`.
//
// No runner and no devDependency. Node strips the types out of `src/lib/startup-gate.ts` on
// import (it is erasable-syntax-only and its one import is `import type`), so the function
// under test is the one the app ships, not a copy that can drift from it.
//
// What it pins: a host that can create a display and send video starts, whatever else is
// missing; only a host that cannot, after the app has tried to install what it can, loses
// "Continue anyway".
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import {
  ADMIN_CLOSED,
  ADMIN_FAILURE_REASONS,
  adminFailureKey,
  adminGapLabelKey,
  adminGateStep,
  relaunchesAfterRepair,
  classifyCompat,
  classifyDriverHealth,
  classifySetupFailure,
  firstRunGaps,
  RESTART_FAILURE_REASONS,
  restartFailureKey,
  driverRemediation,
  mayAttempt,
  offersDriverInstall,
  offersDriverInstallFor,
  permissionBlocks,
  recordAttempt,
  repairForBoot,
  setupErrorBodyKey,
  SKIPPABLE_PERMISSIONS,
  skippablePermissions,
  SETUP_CLOSED,
  SETUP_GAP_LABELS,
  SETUP_INSTALL_NOTES,
  SETUP_RETRY_PREFIX,
  setupGapLabelKey,
  setupGateStep,
  setupLines,
  setupNoteKey,
  setupPassSteps,
  setupProceed,
  setupProceedKey,
} from '../src/lib/startup-gate.ts';

let failed = 0;
function test(what, run) {
  try {
    run();
    console.log('  ok   ' + what);
  } catch (e) {
    failed += 1;
    console.log('  FAIL ' + what + '\n       ' + (e && e.message));
  }
}

const row = (key, severity) => ({
  key,
  severity,
  name: key,
  description: key,
  required_version: 'test',
});

const report = (rows, os_supported = true) => ({
  os_name: 'Windows',
  os_version: 'test',
  min_os_version: 'test',
  os_supported,
  unsupported_apis: rows,
  audio_backend: 'wasapi',
  display_backend: 'IddDriver',
  capture_backend: 'WindowsGraphicsCapture',
  encoder_backend: 'nvenc',
  hosted_network_backend: 'WiFiDirect',
  input_backend: 'SendInput',
  display_driver_holder_pid: null,
  boot_id: 'b1234',
});

const fresh = { remediated: false, dontShowAgain: false };

console.log('=== startup gate ===');

test('a healthy host starts with no dialog', () => {
  assert.equal(classifyCompat(report([]), fresh).kind, 'ok');
});

test('every optional fault gets "Continue anyway", never a block', () => {
  const optional = [
    'capture-preferred',
    'audio',
    'hosted-network',
    'wifi-radios',
    'wmi',
    'gpu-adapter',
    'input-accessibility',
    'display-capped',
  ].map(k => row(k, 'optional'));
  for (const one of optional) {
    const gate = classifyCompat(report([one]), fresh);
    assert.equal(gate.kind, 'warn', one.key + ' produced ' + gate.kind);
  }
  // all of them at once is still a host that streams
  assert.equal(classifyCompat(report(optional), fresh).kind, 'warn');
});

test('"do not show again" starts silently on an optional fault', () => {
  const gate = classifyCompat(report([row('audio', 'optional')]), {
    remediated: false,
    dontShowAgain: true,
  });
  assert.equal(gate.kind, 'ok');
});

test('"do not show again" never suppresses a blocking one', () => {
  const gate = classifyCompat(report([row('capture', 'blocking')]), {
    remediated: false,
    dontShowAgain: true,
  });
  assert.equal(gate.kind, 'blocked');
});

test('an installable row is remediated before anything is decided', () => {
  const gate = classifyCompat(report([row('display-driver', 'installable')]), fresh);
  assert.equal(gate.kind, 'remediate');
  assert.deepEqual(gate.rows.map(r => r.key), ['display-driver']);
});

test('an installable row is remediated even alongside optional faults', () => {
  const gate = classifyCompat(
    report([row('audio', 'optional'), row('display-driver-unresponsive', 'installable')]),
    fresh
  );
  assert.equal(gate.kind, 'remediate');
});

test('an installable row that survives remediation is the one dead end', () => {
  const gate = classifyCompat(report([row('display-driver', 'installable')]), {
    remediated: true,
    dontShowAgain: false,
  });
  assert.equal(gate.kind, 'blocked');
  // the row is shown this time; while it was still ours to fix, it was hidden
  assert.deepEqual(gate.rows.map(r => r.key), ['display-driver']);
});

test('a driver installed successfully leaves an optional fault as a warning', () => {
  const gate = classifyCompat(report([row('audio', 'optional')]), {
    remediated: true,
    dontShowAgain: false,
  });
  assert.equal(gate.kind, 'warn');
});

test('no capture backend at all blocks', () => {
  assert.equal(classifyCompat(report([row('capture', 'blocking')]), fresh).kind, 'blocked');
});

test('an unsupported OS blocks even with an empty list', () => {
  assert.equal(classifyCompat(report([], false), fresh).kind, 'blocked');
});

console.log('=== a driver somebody else is using ===');

const busy = () => row('display-driver-busy', 'optional');

test('a busy driver gets its own gate, not a repair and not a block', () => {
  const gate = classifyCompat(report([busy()]), fresh);
  assert.equal(gate.kind, 'busy');
  assert.deepEqual(gate.rows.map(r => r.key), ['display-driver-busy']);
});

test('a busy driver is never installable, so "Install drivers" is not offered', () => {
  // `display-driver-busy` starts with `display-driver`, the prefix the install control matches
  // on: the severity is the only thing keeping it out
  assert.equal(offersDriverInstall(report([busy()])), false);
  assert.equal(driverRemediation([busy()]), null);
});

test('a busy driver outranks the optional faults underneath it', () => {
  const gate = classifyCompat(report([row('audio', 'optional'), busy()]), fresh);
  assert.equal(gate.kind, 'busy');
  // it survives "do not show again", which is a preference about a degraded host, not about
  // one that has not been established yet
  assert.equal(
    classifyCompat(report([busy()]), { remediated: false, dontShowAgain: true }).kind,
    'busy'
  );
});

test('a busy driver still yields to an unsupported OS', () => {
  assert.equal(classifyCompat(report([busy()], false), fresh).kind, 'blocked');
});

test('a busy driver does not persist across a retry that clears it', () => {
  assert.equal(classifyCompat(report([]), { remediated: true, dontShowAgain: false }).kind, 'ok');
});

console.log('=== the repair budget ===');

test('one install, one reinstall and one relaunch per boot', () => {
  let repair = repairForBoot(null, 'b1');
  assert.deepEqual(repair, { boot: 'b1', install: 0, reinstall: 0, relaunch: 0 });
  for (const what of ['install', 'reinstall', 'relaunch']) {
    assert.equal(mayAttempt(repair, what), true, what + ' must be allowed once');
    repair = recordAttempt(repair, what);
    assert.equal(mayAttempt(repair, what), false, what + ' must not be allowed twice');
  }
});

test('spending one attempt does not spend the others', () => {
  const repair = recordAttempt(repairForBoot(null, 'b1'), 'reinstall');
  assert.equal(mayAttempt(repair, 'reinstall'), false);
  assert.equal(mayAttempt(repair, 'install'), true);
  assert.equal(mayAttempt(repair, 'relaunch'), true);
});

test('a restart clears the budget, and nothing else does', () => {
  const spent = { boot: 'b1', install: 1, reinstall: 1, relaunch: 1 };
  // same boot: the counts stand, which is what stops the second elevation prompt
  assert.deepEqual(repairForBoot(spent, 'b1'), spent);
  assert.equal(mayAttempt(repairForBoot(spent, 'b1'), 'install'), false);
  // a different boot id is a machine that has restarted, which is the advice the modal gives
  assert.equal(mayAttempt(repairForBoot(spent, 'b2'), 'install'), true);
});

test('a record with no boot id, or a partial one, still bounds the launch', () => {
  // every platform but Windows reports no boot id; the budget must still hold within a launch
  assert.equal(mayAttempt(repairForBoot({ boot: '', install: 1, reinstall: 0, relaunch: 0 }, ''), 'install'), false);
  // a config hand-edited down to nothing must not read as "already attempted"
  const partial = repairForBoot({ boot: 'b1' }, 'b1');
  assert.deepEqual(partial, { boot: 'b1', install: 0, reinstall: 0, relaunch: 0 });
});

console.log('=== driver remediation ===');

test('a silent driver is reinstalled, a missing one installed', () => {
  assert.equal(driverRemediation([row('display-driver-unresponsive', 'installable')]), 'reinstall');
  assert.equal(driverRemediation([row('display-driver', 'installable')]), 'install');
  // both at once cannot happen today, but reinstall is the superset if it ever does
  assert.equal(
    driverRemediation([row('display-driver', 'installable'), row('display-driver-unresponsive', 'installable')]),
    'reinstall'
  );
  assert.equal(driverRemediation([row('audio', 'optional')]), null);
  assert.equal(driverRemediation([]), null);
});

test('"Install drivers" is offered only where there is a driver to install', () => {
  assert.equal(offersDriverInstall(null), false);
  assert.equal(offersDriverInstall(report([])), false);
  // a macOS report: no driver rows at all, so the control is not shown
  assert.equal(offersDriverInstall(report([row('input-accessibility', 'optional')])), false);
  assert.equal(offersDriverInstall(report([row('display-driver', 'installable')])), true);
  assert.equal(offersDriverInstall(report([row('display-driver-unresponsive', 'installable')])), true);
});

console.log('=== what the Setup Error dialog blames ===');

// A malformed config.json (`"devices": {"0": {...}}`, an object where the replay iterates an
// array) throws in the bootstrap; that must not be reported as a driver problem.

test('a failing setup() still blames the drivers, and may still offer them', () => {
  const failure = classifySetupFailure({ setupFailed: true, settingsFailed: false });
  assert.equal(failure, 'setup');
  assert.equal(setupErrorBodyKey(failure), 'bootstrap.setupError.bodyBeforePrompt');
  assert.equal(offersDriverInstallFor(failure, report([row('display-driver', 'installable')])), true);
});

test('a malformed config is named as settings, never as drivers', () => {
  const failure = classifySetupFailure({ setupFailed: false, settingsFailed: true });
  assert.equal(failure, 'settings');
  assert.equal(setupErrorBodyKey(failure), 'bootstrap.setupError.settingsBody');
  // the one that matters: no elevation prompt over a configuration file, even on a host whose
  // report carries a driver row (a driver install cannot repair a JSON document)
  assert.equal(offersDriverInstall(report([row('display-driver', 'installable')])), true);
  assert.equal(offersDriverInstallFor(failure, report([row('display-driver', 'installable')])), false);
});

test('anything else in the bootstrap is its own class', () => {
  const failure = classifySetupFailure({ setupFailed: false, settingsFailed: false });
  assert.equal(failure, 'internal');
  assert.equal(setupErrorBodyKey(failure), 'bootstrap.setupError.internalBody');
  assert.equal(offersDriverInstallFor(failure, report([row('display-driver', 'installable')])), false);
});

test('setup outranks the settings, because nothing downstream could have worked', () => {
  assert.equal(classifySetupFailure({ setupFailed: true, settingsFailed: true }), 'setup');
});

test('every class has its own sentence, and en.json carries all three', () => {
  const keys = ['setup', 'settings', 'internal'].map(setupErrorBodyKey);
  assert.equal(new Set(keys).size, 3, keys.join(', '));
  const strings = JSON.parse(readFileSync(new URL('../src/i18n/locales/en.json', import.meta.url), 'utf8'));
  const at = key => key.split('.').reduce((node, part) => (node ? node[part] : undefined), strings);
  for (const key of keys) {
    assert.equal(typeof at(key), 'string', key + ' is missing from en.json');
    assert.ok(at(key).length > 0, key + ' is empty');
  }
  // these two must say the drivers are not the problem, in the same sentence, and the setup
  // body (which offers the driver install) must not; the wording itself comes from en.json
  const lastSentence = s => s.trim().split(/(?<=[.!?])\s+/).pop();
  const driversFine = lastSentence(at('bootstrap.setupError.internalBody'));
  assert.match(driversFine, /driver/i);
  assert.ok(at('bootstrap.setupError.settingsBody').trim().endsWith(driversFine), 'settingsBody');
  assert.ok(!at('bootstrap.setupError.bodyBeforePrompt').includes(driversFine), 'bodyBeforePrompt');
  // the toast the bootstrap raises when it starts anyway
  assert.equal(typeof at('toasts.savedSettings.replayFailedTitle'), 'string');
  assert.equal(typeof at('toasts.savedSettings.replayFailedDescription'), 'string');
});

console.log('=== the display driver memory gate ===');

const health = (over = {}) => ({
  supported: true,
  needs_restart: false,
  pid: 1992,
  identified_by: 'pipeServer',
  commit_mb: 14752,
  threads: 1270,
  handles: 8714,
  threshold_mb: 8192,
  threshold_threads: 800,
  detail: '',
  ...over,
});

test('a driver host over its threshold stops startup for a restart', () => {
  const gate = classifyDriverHealth(health({ needs_restart: true }));
  assert.equal(gate.kind, 'restart');
  assert.equal(gate.commitMb, 14752);
  assert.equal(gate.threads, 1270);
});

test('a host under its threshold starts with no dialog', () => {
  assert.equal(classifyDriverHealth(health({ commit_mb: 10, threads: 19 })).kind, 'ok');
});

test('a failed read or a platform with no driver never stops anyone', () => {
  assert.equal(classifyDriverHealth(null).kind, 'ok');
  // macOS and Linux report `supported: false`; even a stray `needs_restart` there is ignored
  assert.equal(classifyDriverHealth(health({ supported: false, needs_restart: true })).kind, 'ok');
});

test('every restart failure has its own sentence, and an unknown one falls back', () => {
  const strings = JSON.parse(readFileSync(new URL('../src/i18n/locales/en.json', import.meta.url), 'utf8'));
  const at = key => key.split('.').reduce((node, part) => (node ? node[part] : undefined), strings);
  for (const reason of RESTART_FAILURE_REASONS) {
    const key = restartFailureKey({ ok: false, reason, detail: '', commit_mb_before: null, commit_mb_after: null });
    assert.equal(key, `bootstrap.driverRestart.failure.${reason}`);
    assert.equal(typeof at(key), 'string', key + ' is missing from en.json');
  }
  assert.equal(restartFailureKey(null), 'bootstrap.driverRestart.failure.failed');
  assert.equal(restartFailureKey({ reason: 'somethingNew' }), 'bootstrap.driverRestart.failure.failed');
  // the modal's own copy: a title, the body, and exactly two actions
  for (const key of ['title', 'body', 'usage', 'restarting', 'restart', 'exit']) {
    assert.equal(typeof at(`bootstrap.driverRestart.${key}`), 'string', key);
  }
});

test('a store the repair record reached first still gets its first-run values', () => {
  // what a first launch that installed the driver leaves behind: keys, but no account name
  const early = ['driverRepair', 'theme', 'knownDevices'];
  assert.deepEqual(firstRunGaps(early, { name: '', password: '' }), { name: true, hostedNetwork: true });
  assert.deepEqual(firstRunGaps(early, undefined), { name: true, hostedNetwork: true });
  // empty credentials written back by a reader are still never-created ones
  assert.deepEqual(
    firstRunGaps([...early, 'hostedNetworkCredentials'], { name: '', password: '' }),
    { name: true, hostedNetwork: true },
  );
});

test('a store that was set up is left alone', () => {
  const keys = ['name', 'hostedNetworkCredentials', 'driverRepair'];
  assert.deepEqual(firstRunGaps(keys, { name: 'ScreenExtend-a', password: 'abcdefgh1234' }), { name: false, hostedNetwork: false });
  // an account name the user cleared is a stored key, not a gap
  assert.equal(firstRunGaps(keys, { name: 'n', password: 'p' }).name, false);
  // a name typed by hand does not stop the network from being created
  assert.deepEqual(firstRunGaps(['name', 'hostedNetworkCredentials'], { name: '', password: '' }), { name: false, hostedNetwork: true });
});

console.log('=== the permission gate ===');

const perm = (key, state, required = true) => ({
  key,
  name: key,
  description: key,
  state,
  detail: '',
  required,
  relaunch_required: false,
});
const none = new Set();

test('only a definite denial of a required permission holds the gate', () => {
  assert.equal(permissionBlocks(perm('screen_recording', 'denied'), none), true);
  assert.equal(permissionBlocks(perm('screen_recording', 'unknown'), none), false);
  assert.equal(permissionBlocks(perm('screen_recording', 'granted'), none), false);
  assert.equal(permissionBlocks(perm('local_network', 'denied', false), none), false);
});

test('Accessibility and network access can be skipped, Screen Recording cannot', () => {
  assert.deepEqual([...SKIPPABLE_PERMISSIONS].sort(), ['accessibility', 'firewall', 'local_network']);
  for (const key of ['accessibility', 'local_network', 'firewall']) {
    assert.equal(permissionBlocks(perm(key, 'denied'), new Set([key])), false, key);
  }
  // a skip set that somehow names Screen Recording still does not let it through
  assert.equal(permissionBlocks(perm('screen_recording', 'denied'), new Set(['screen_recording'])), true);
});

test('"Go on regardless" offers every skippable row that blocks, together', () => {
  const mac = [
    perm('accessibility', 'denied'),
    perm('screen_recording', 'granted'),
    perm('local_network', 'denied'),
  ];
  assert.deepEqual(skippablePermissions(mac, none), ['accessibility', 'local_network']);
  assert.deepEqual(skippablePermissions([perm('firewall', 'denied')], none), ['firewall']);
  // unknown is not a refusal, so it is neither blocking nor offered
  assert.deepEqual(
    skippablePermissions([perm('local_network', 'unknown'), perm('accessibility', 'denied')], none),
    ['accessibility'],
  );
});

test('no "Go on regardless" while Screen Recording blocks, or when nothing does', () => {
  assert.deepEqual(
    skippablePermissions([perm('screen_recording', 'denied'), perm('local_network', 'denied')], none),
    [],
  );
  assert.deepEqual(skippablePermissions([perm('firewall', 'granted')], none), []);
  assert.deepEqual(skippablePermissions([], none), []);
});

test('a skipped row stops blocking, and the rest are still offered', () => {
  const rows = [perm('accessibility', 'denied'), perm('local_network', 'denied')];
  const skipped = new Set(['accessibility']);
  assert.deepEqual(skippablePermissions(rows, skipped), ['local_network']);
  assert.equal(rows.some(p => permissionBlocks(p, new Set(['accessibility', 'local_network']))), false);
});

console.log('=== the one-prompt admin setup (Windows) ===');

const GAP_KEYS = ['driver-missing', 'driver-unresponsive', 'driver-restart', 'cert-missing', 'firewall'];
const gap = key => ({ key, detail: key });
const probe = (keys, supported = true) => ({ supported, gaps: keys.map(gap), notes: [] });
const outcome = (ok, reason, remaining = [], fixes = []) => ({
  ok,
  reason,
  detail: reason,
  fixes: fixes.map(([fix, fixOk]) => ({ fix, ok: fixOk, detail: '' })),
  remaining: remaining.map(gap),
});

// every subset of the five gaps, in plan order
const subsets = [];
for (let mask = 0; mask < 32; mask++) {
  subsets.push(GAP_KEYS.filter((_, i) => mask & (1 << i)));
}

test('no gaps, an unsupported platform or an unreadable probe: no dialog, startup goes on', () => {
  for (const report of [probe([]), probe(['firewall'], false), null]) {
    const { state, effect } = adminGateStep(ADMIN_CLOSED, { type: 'probed', report });
    assert.equal(effect, 'continue');
    assert.equal(state.phase, 'closed');
  }
});

test('any gap combination opens one dialog listing exactly those gaps, and raises nothing', () => {
  for (const keys of subsets.filter(s => s.length > 0)) {
    const { state, effect } = adminGateStep(ADMIN_CLOSED, { type: 'probed', report: probe(keys) });
    assert.equal(effect, 'none', keys.join(','));
    assert.equal(state.phase, 'open');
    assert.deepEqual(state.gaps.map(g => g.key), keys);
    assert.equal(state.failure, null);
  }
});

test('every gap key has its own line, and an unknown one still reads as something', () => {
  for (const key of GAP_KEYS) {
    assert.notEqual(adminGapLabelKey(key), 'bootstrap.adminSetup.gap.unknown', key);
  }
  assert.equal(adminGapLabelKey('notifications'), 'bootstrap.adminSetup.gap.unknown');
  assert.equal(new Set(GAP_KEYS.map(adminGapLabelKey)).size, GAP_KEYS.length);
});

test('every gap line and failure sentence exists in en.json', () => {
  const en = JSON.parse(readFileSync(new URL('../src/i18n/locales/en.json', import.meta.url), 'utf8'));
  const lookup = key => key.split('.').reduce((o, k) => (o == null ? undefined : o[k]), en);
  for (const key of [...GAP_KEYS, 'unknown'].map(adminGapLabelKey)) {
    assert.equal(typeof lookup(key), 'string', key);
  }
  for (const reason of ADMIN_FAILURE_REASONS) {
    assert.equal(typeof lookup(adminFailureKey(reason)), 'string', reason);
  }
  for (const key of ['title', 'body', 'approve', 'working']) {
    assert.equal(typeof lookup(`bootstrap.adminSetup.${key}`), 'string', key);
  }
});

test('failure sentences: known reasons map to themselves, anything else to failed', () => {
  for (const reason of ADMIN_FAILURE_REASONS) {
    assert.equal(adminFailureKey(reason), `bootstrap.adminSetup.failure.${reason}`);
  }
  assert.equal(adminFailureKey('mystery'), 'bootstrap.adminSetup.failure.failed');
  assert.equal(adminFailureKey(null), 'bootstrap.adminSetup.failure.failed');
});

test('only a click raises UAC, once, and a double click does not raise a second', () => {
  let { state } = adminGateStep(ADMIN_CLOSED, { type: 'probed', report: probe(['driver-missing', 'firewall']) });
  let r = adminGateStep(state, { type: 'click' });
  assert.equal(r.effect, 'raiseUac');
  assert.equal(r.state.phase, 'repairing');
  const again = adminGateStep(r.state, { type: 'click' });
  assert.equal(again.effect, 'none');
  // a re-probe arriving mid-repair changes nothing
  const reprobe = adminGateStep(r.state, { type: 'probed', report: probe([]) });
  assert.equal(reprobe.effect, 'none');
  assert.equal(reprobe.state.phase, 'repairing');
});

test('a click with nothing open raises nothing', () => {
  assert.equal(adminGateStep(ADMIN_CLOSED, { type: 'click' }).effect, 'none');
  assert.equal(adminGateStep(ADMIN_CLOSED, { type: 'repaired', outcome: outcome(true, 'repaired') }).effect, 'none');
});

test('a full repair closes the dialog and startup continues', () => {
  const open = adminGateStep(ADMIN_CLOSED, { type: 'probed', report: probe(GAP_KEYS) }).state;
  const repairing = adminGateStep(open, { type: 'click' }).state;
  const done = adminGateStep(repairing, { type: 'repaired', outcome: outcome(true, 'repaired') });
  assert.equal(done.effect, 'continue');
  assert.equal(done.state.phase, 'closed');
});

test('UAC refused: the same dialog, same gaps, a reason, no new prompt until the next click', () => {
  const keys = ['driver-restart', 'firewall'];
  const open = adminGateStep(ADMIN_CLOSED, { type: 'probed', report: probe(keys) }).state;
  const repairing = adminGateStep(open, { type: 'click' }).state;
  const refused = adminGateStep(repairing, { type: 'repaired', outcome: outcome(false, 'declined', keys) });
  assert.equal(refused.effect, 'none');
  assert.equal(refused.state.phase, 'open');
  assert.equal(refused.state.failure, 'declined');
  assert.deepEqual(refused.state.gaps.map(g => g.key), keys);
  // the retry is the same one button: one more click, one more prompt
  assert.equal(adminGateStep(refused.state, { type: 'click' }).effect, 'raiseUac');
});

test('a partial fix lists only what is still missing', () => {
  const open = adminGateStep(ADMIN_CLOSED, { type: 'probed', report: probe(['cert-missing', 'firewall']) }).state;
  const repairing = adminGateStep(open, { type: 'click' }).state;
  const partial = adminGateStep(repairing, {
    type: 'repaired',
    outcome: outcome(false, 'partial', ['firewall'], [['cert', true], ['firewall', false]]),
  });
  assert.equal(partial.state.phase, 'open');
  assert.equal(partial.state.failure, 'partial');
  assert.deepEqual(partial.state.gaps.map(g => g.key), ['firewall']);
});

test('timeout, crash, a lost answer: the dialog stays open with what it showed and a reason', () => {
  const keys = ['driver-missing'];
  for (const [o, reason] of [
    [outcome(false, 'timeout', keys), 'timeout'],
    [outcome(false, 'crashed', keys), 'crashed'],
    [outcome(false, 'notStarted', keys), 'notStarted'],
    // the IPC call itself threw
    [null, 'failed'],
    // an outcome that is not ok but lists nothing: keep the old list rather than an empty one
    [outcome(false, 'failed', []), 'failed'],
  ]) {
    const open = adminGateStep(ADMIN_CLOSED, { type: 'probed', report: probe(keys) }).state;
    const repairing = adminGateStep(open, { type: 'click' }).state;
    const r = adminGateStep(repairing, { type: 'repaired', outcome: o });
    assert.equal(r.effect, 'none', reason);
    assert.equal(r.state.failure, reason);
    assert.deepEqual(r.state.gaps.map(g => g.key), keys, reason);
  }
});

test('one-prompt guarantee: across random event sequences, prompts never outnumber clicks', () => {
  // a fixed-seed generator, so a failure reproduces
  let seed = 12345;
  const rand = n => {
    seed = (seed * 1103515245 + 12345) & 0x7fffffff;
    return seed % n;
  };
  for (let run = 0; run < 2000; run++) {
    let state = ADMIN_CLOSED;
    let clicks = 0;
    let prompts = 0;
    let promptsSinceClick = 0;
    for (let step = 0; step < 30; step++) {
      let event;
      switch (rand(3)) {
        case 0: event = { type: 'probed', report: probe(subsets[rand(32)]) }; break;
        case 1: event = { type: 'click' }; break;
        default: event = {
          type: 'repaired',
          outcome: rand(2) ? outcome(true, 'repaired') : outcome(false, 'declined', ['firewall']),
        };
      }
      if (event.type === 'click') {
        clicks += 1;
        promptsSinceClick = 0;
      }
      const r = adminGateStep(state, event);
      if (r.effect === 'raiseUac') {
        prompts += 1;
        promptsSinceClick += 1;
        assert.equal(event.type, 'click', 'a prompt came from something other than a click');
      }
      assert.ok(promptsSinceClick <= 1, 'two prompts without a click between them');
      state = r.state;
    }
    assert.ok(prompts <= clicks);
  }
});

test('relaunch only for a reinstall that still does not answer', () => {
  assert.equal(relaunchesAfterRepair(null), false);
  assert.equal(relaunchesAfterRepair(outcome(true, 'repaired', [], [['driver-reinstall', true]])), false);
  assert.equal(
    relaunchesAfterRepair(outcome(false, 'partial', ['driver-unresponsive'], [['driver-reinstall', false]])),
    true,
  );
  // refused at UAC: nothing was reinstalled, so a fresh process would see the same thing
  assert.equal(relaunchesAfterRepair(outcome(false, 'declined', ['driver-unresponsive'])), false);
  assert.equal(
    relaunchesAfterRepair(outcome(false, 'partial', ['firewall'], [['driver-reinstall', true], ['firewall', false]])),
    false,
  );
});

test('the relaunch budget still holds once per boot', () => {
  const r = repairForBoot(null, 'boot-1');
  assert.equal(mayAttempt(r, 'relaunch'), true);
  assert.equal(mayAttempt(recordAttempt(r, 'relaunch'), 'relaunch'), false);
});

// ---- the one-step setup (macOS) ----

const MAC_KEYS = ['screen_recording', 'local_network', 'accessibility', 'audio_driver', 'system_audio'];
const MANDATORY = new Set(['screen_recording', 'local_network']);
const DEFAULT_FIX = {
  screen_recording: 'prompt',
  local_network: 'prompt',
  accessibility: 'prompt',
  audio_driver: 'install',
  system_audio: 'pane',
};
const mgap = (key, over = {}) => ({
  key,
  optional: !MANDATORY.has(key),
  fix: DEFAULT_FIX[key],
  retry: false,
  detail: key,
  ...over,
});
const mreport = (gaps, over = {}) => ({
  supported: true,
  gaps: gaps.map(g => (typeof g === 'string' ? mgap(g) : g)),
  screen_recording_relaunch: false,
  notes: [],
  ...over,
});
const macSubsets = [];
for (let mask = 0; mask < 32; mask++) macSubsets.push(MAC_KEYS.filter((_, i) => mask & (1 << i)));
const openWith = gaps => setupGateStep(SETUP_CLOSED, { type: 'probed', source: 'start', report: mreport(gaps) });

test('mac: nothing missing, no such gate, or an unreadable probe: no dialog, startup goes on', () => {
  for (const report of [mreport([]), { supported: false, gaps: [], screen_recording_relaunch: false, notes: [] }, null]) {
    const { state, effect } = setupGateStep(SETUP_CLOSED, { type: 'probed', source: 'start', report });
    assert.equal(state.phase, 'closed');
    assert.equal(effect.kind, 'continue');
  }
});

test('mac: a stale grant at startup is no reason to relaunch', () => {
  const r = setupGateStep(SETUP_CLOSED, {
    type: 'probed', source: 'start', report: mreport([], { screen_recording_relaunch: true }),
  });
  assert.equal(r.effect.kind, 'continue');
});

test('mac: every gap mix lists exactly those lines, optional ones marked, and prompts nothing', () => {
  for (const keys of macSubsets.filter(k => k.length > 0)) {
    const { state, effect } = openWith(keys);
    assert.equal(effect.kind, 'none', keys.join());
    assert.equal(state.phase, 'open');
    const lines = setupLines(state.gaps);
    assert.deepEqual(lines.map(l => l.key), keys);
    for (const l of lines) {
      assert.equal(l.optional, !MANDATORY.has(l.key), l.key);
      assert.equal(l.labelKey, setupGapLabelKey(l.key));
    }
  }
});

test('mac: proceed only when every missing item is optional, naming exactly what it skips', () => {
  for (const keys of macSubsets) {
    const gaps = keys.map(k => mgap(k));
    const got = setupProceed(gaps);
    // skipping System Audio Recording loses no audio: ScreenCaptureKit carries it
    const audio = keys.includes('audio_driver');
    const remote = keys.includes('accessibility');
    let want = null;
    if (keys.length > 0 && !keys.some(k => MANDATORY.has(k))) {
      want = audio && remote ? 'audioAndRemoteControl' : audio ? 'audio' : remote ? 'remoteControl' : 'systemAudioViaScreenCapture';
    }
    assert.equal(got, want, keys.join() || '(none)');
  }
  // an optional item the policy has no name for: no button rather than a wrong one
  assert.equal(setupProceed([mgap('accessibility'), { ...mgap('accessibility'), key: 'mystery' }]), null);
});

test('mac: proceed skips for this launch and the skipped items stop holding the gate', () => {
  let { state } = openWith(['accessibility', 'audio_driver']);
  const r = setupGateStep(state, { type: 'proceed' });
  assert.equal(r.effect.kind, 'continue');
  assert.equal(r.state.phase, 'closed');
  assert.deepEqual(r.state.skipped.sort(), ['accessibility', 'audio_driver']);
  // a proceed with a mandatory item open does nothing
  state = openWith(['screen_recording', 'accessibility']).state;
  const refused = setupGateStep(state, { type: 'proceed' });
  assert.equal(refused.effect.kind, 'none');
  assert.equal(refused.state.phase, 'open');
});

test('mac: a skipped item is filtered from a later re-probe, a mandatory one never is', () => {
  const open = openWith(['screen_recording', 'accessibility']).state;
  const withSkip = { ...open, skipped: ['accessibility', 'screen_recording'] };
  const r = setupGateStep(withSkip, { type: 'probed', source: 'poll', report: mreport(['screen_recording', 'accessibility']) });
  assert.deepEqual(r.state.gaps.map(g => g.key), ['screen_recording']);
});

test('mac: the pass order: install, in-place prompts, panes (the mandatory one last), then at most one restart', () => {
  const all = [
    mgap('system_audio'),
    mgap('accessibility', { retry: true }),
    mgap('local_network', { fix: 'pane', retry: true }),
    mgap('audio_driver'),
    mgap('screen_recording'),
  ];
  assert.deepEqual(setupPassSteps(all), [
    { do: 'installAudioDriver' },
    { do: 'request', permission: 'screen_recording' },
    { do: 'request', permission: 'retry:accessibility' },
    { do: 'openSettings', key: 'system_audio' },
    { do: 'request', permission: 'retry:local_network' },
  ]);
  // never-asked System Audio Recording is an in-place prompt too, after the mandatory ones
  assert.deepEqual(setupPassSteps([mgap('system_audio', { fix: 'prompt' }), mgap('accessibility'), mgap('screen_recording')]), [
    { do: 'request', permission: 'screen_recording' },
    { do: 'request', permission: 'accessibility' },
    { do: 'request', permission: 'system_audio' },
  ]);
  // never-asked Local Network is an in-place prompt, ahead of Accessibility
  assert.deepEqual(setupPassSteps([mgap('accessibility'), mgap('local_network')]), [
    { do: 'request', permission: 'local_network' },
    { do: 'request', permission: 'accessibility' },
  ]);
});

test('mac: every gap set plans one install at most, the restart last, and every item covered', () => {
  for (const keys of macSubsets) {
    const steps = setupPassSteps(keys.map(k => mgap(k)));
    assert.ok(steps.filter(s => s.do === 'installAudioDriver').length <= (keys.includes('audio_driver') ? 1 : 0));
    if (keys.includes('audio_driver')) assert.equal(steps[0].do, 'installAudioDriver');
    assert.equal(steps.length, keys.length, keys.join());
    const firstPane = steps.findIndex(s => s.do === 'openSettings');
    const lastPrompt = steps.map(s => s.do).lastIndexOf('request');
    if (firstPane >= 0 && lastPrompt >= 0) assert.ok(lastPrompt < firstPane);
  }
});

test('mac: the relaunch step comes last, and a pre-11 Retry restart replaces it', () => {
  const relaunch = setupPassSteps([mgap('screen_recording', { fix: 'relaunch' }), mgap('accessibility'), mgap('system_audio')]);
  assert.deepEqual(relaunch.at(-1), { do: 'relaunch' });
  assert.equal(relaunch.filter(s => s.do === 'relaunch').length, 1);
  const retry = setupPassSteps([mgap('screen_recording', { fix: 'retryRestart', retry: true }), mgap('accessibility')]);
  assert.deepEqual(retry, [
    { do: 'request', permission: 'accessibility' },
    { do: 'request', permission: 'retry:screen_recording' },
  ]);
});

test('mac: only a click runs the pass, once, and a double click does not run a second', () => {
  const open = openWith(['screen_recording', 'accessibility']).state;
  const r = setupGateStep(open, { type: 'click' });
  assert.equal(r.effect.kind, 'runPass');
  assert.equal(r.state.phase, 'running');
  assert.equal(setupGateStep(r.state, { type: 'click' }).effect.kind, 'none');
  // a poll that lands mid-pass is stale
  const poll = setupGateStep(r.state, { type: 'probed', source: 'poll', report: mreport([]) });
  assert.equal(poll.effect.kind, 'none');
  assert.equal(poll.state.phase, 'running');
  assert.equal(setupGateStep(SETUP_CLOSED, { type: 'click' }).effect.kind, 'none');
  assert.equal(setupGateStep(SETUP_CLOSED, { type: 'passed', report: mreport([]), install: null }).effect.kind, 'none');
});

test('mac: a late poll after the gate closed does not start up twice', () => {
  const closed = setupGateStep(openWith(['accessibility']).state, { type: 'proceed' }).state;
  assert.equal(setupGateStep(closed, { type: 'probed', source: 'poll', report: mreport([]) }).effect.kind, 'none');
});

test('mac: everything granted after the pass continues; a partial result reopens with what is left', () => {
  const running = setupGateStep(openWith(['screen_recording', 'local_network', 'accessibility']).state, { type: 'click' }).state;
  const done = setupGateStep(running, { type: 'passed', report: mreport([]), install: null });
  assert.equal(done.effect.kind, 'continue');
  const partial = setupGateStep(running, { type: 'passed', report: mreport(['accessibility']), install: null });
  assert.equal(partial.effect.kind, 'none');
  assert.equal(partial.state.phase, 'open');
  assert.deepEqual(partial.state.gaps.map(g => g.key), ['accessibility']);
  assert.equal(partial.state.note, 'stillMissing');
  assert.equal(setupProceed(partial.state.gaps), 'remoteControl');
});

test('mac: refusals keep the same dialog and the same buttons, with a reason', () => {
  const keys = ['screen_recording', 'audio_driver'];
  for (const [install, note] of [['cancelled', 'installCancelled'], ['failed', 'installFailed'], ['needs_reboot', 'installNeedsReboot'], ['installed', 'stillMissing'], [null, 'stillMissing']]) {
    const running = setupGateStep(openWith(keys).state, { type: 'click' }).state;
    const r = setupGateStep(running, { type: 'passed', report: mreport(keys), install });
    assert.equal(r.state.phase, 'open');
    assert.equal(r.state.note, note, String(install));
    assert.deepEqual(r.state.gaps.map(g => g.key), keys);
    assert.equal(setupProceed(r.state.gaps), null);
    // and the next pass still needs a click
    assert.equal(setupGateStep(r.state, { type: 'click' }).effect.kind, 'runPass');
  }
  // a lost re-probe keeps what was shown
  const running = setupGateStep(openWith(keys).state, { type: 'click' }).state;
  const lost = setupGateStep(running, { type: 'passed', report: null, install: null });
  assert.deepEqual(lost.state.gaps.map(g => g.key), keys);
});

test('mac: a Screen Recording grant this gate asked for relaunches once, at the end', () => {
  const running = setupGateStep(openWith(['screen_recording', 'accessibility']).state, { type: 'click' }).state;
  // granted, but this process runs on the old answer
  const later = setupGateStep(running, {
    type: 'passed', report: mreport(['accessibility'], { screen_recording_relaunch: true }), install: null,
  });
  assert.equal(later.effect.kind, 'none', 'no relaunch while something is still listed');
  const viaPoll = setupGateStep(later.state, {
    type: 'probed', source: 'poll', report: mreport([], { screen_recording_relaunch: true }),
  });
  assert.equal(viaPoll.effect.kind, 'relaunch');
  const viaPass = setupGateStep(running, {
    type: 'passed', report: mreport([], { screen_recording_relaunch: true }), install: null,
  });
  assert.equal(viaPass.effect.kind, 'relaunch');
  // the flag without Screen Recording ever listed by this gate: continue
  const other = setupGateStep(setupGateStep(openWith(['accessibility']).state, { type: 'click' }).state, {
    type: 'passed', report: mreport([], { screen_recording_relaunch: true }), install: null,
  });
  assert.equal(other.effect.kind, 'continue');
});

test('mac: across random event sequences, every pass follows its own click', () => {
  let seed = 4242;
  const rand = n => {
    seed = (seed * 1103515245 + 12345) & 0x7fffffff;
    return seed % n;
  };
  for (let run = 0; run < 3000; run++) {
    let state = SETUP_CLOSED;
    let clicks = 0;
    let passes = 0;
    let passesSinceClick = 0;
    let continues = 0;
    for (let step = 0; step < 40; step++) {
      let event;
      switch (rand(5)) {
        case 0: event = { type: 'probed', source: rand(2) ? 'start' : 'poll', report: rand(6) ? mreport(macSubsets[rand(32)]) : null }; break;
        case 1: event = { type: 'click' }; break;
        case 2: event = { type: 'proceed' }; break;
        default: event = {
          type: 'passed',
          report: rand(5) ? mreport(macSubsets[rand(32)], { screen_recording_relaunch: rand(2) === 0 }) : null,
          install: ['installed', 'cancelled', 'failed', null][rand(4)],
        };
      }
      if (event.type === 'click') {
        clicks += 1;
        passesSinceClick = 0;
      }
      const r = setupGateStep(state, event);
      if (r.effect.kind === 'runPass') {
        passes += 1;
        passesSinceClick += 1;
        assert.equal(event.type, 'click', 'a pass came from something other than a click');
        assert.equal(state.phase, 'open');
      }
      if (r.effect.kind === 'continue' || r.effect.kind === 'relaunch') {
        continues += 1;
        assert.equal(r.state.phase, 'closed');
        // a closed gate never leaves anything mandatory behind
        if (event.type === 'proceed') assert.ok(state.gaps.every(g => g.optional));
      }
      if (r.state.phase === 'open') assert.ok(r.state.gaps.length > 0);
      assert.ok(passesSinceClick <= 1, 'two passes without a click between them');
      state = r.state;
      // startup goes on at most once per closing: restart from scratch, as a new launch would
      if (state.phase === 'closed' && continues > 0) {
        state = SETUP_CLOSED;
        continues = 0;
      }
    }
    assert.ok(passes <= clicks);
  }
});

test('mac: every line, button, note and the title exist in en.json', () => {
  const en = JSON.parse(readFileSync(new URL('../src/i18n/locales/en.json', import.meta.url), 'utf8'));
  const at = key => key.split('.').reduce((o, k) => (o == null ? undefined : o[k]), en);
  const keys = [
    ...MAC_KEYS.map(setupGapLabelKey),
    setupGapLabelKey('nonsense'),
    ...['audio', 'remoteControl', 'audioAndRemoteControl', 'systemAudioViaScreenCapture'].map(setupProceedKey),
    setupGapLabelKey('system_audio', 'prompt'),
    ...[...Object.values(SETUP_INSTALL_NOTES), 'stillMissing'].map(setupNoteKey),
    ...['title', 'body', 'missing', 'optional', 'approve', 'working', 'details', 'autoChecking'].map(k => `bootstrap.macSetup.${k}`),
    'common.quit',
  ];
  for (const key of keys) assert.equal(typeof at(key), 'string', key + ' is missing from en.json');
  for (const k of MAC_KEYS) assert.ok(SETUP_GAP_LABELS[k], k);
});

test('mac: System Audio Recording reads "not yet allowed" undecided and "not allowed" refused', () => {
  const undecided = setupLines([mgap('system_audio', { fix: 'prompt' })])[0];
  const refused = setupLines([mgap('system_audio', { fix: 'pane' })])[0];
  assert.equal(undecided.labelKey, 'bootstrap.macSetup.gap.systemAudioUndecided');
  assert.equal(refused.labelKey, 'bootstrap.macSetup.gap.systemAudio');
  assert.equal(setupProceed([mgap('system_audio', { fix: 'prompt' })]), 'systemAudioViaScreenCapture');
});

test('mac: the gap keys match macos_policy.rs', () => {
  const rs = readFileSync(new URL('../src-tauri/src/macos_policy.rs', import.meta.url), 'utf8');
  const consts = [...rs.matchAll(/pub const GAP_\w+: &str = "([^"]+)";/g)].map(m => m[1]);
  assert.deepEqual(consts.sort(), [...MAC_KEYS].sort());
  const fixes = [...rs.matchAll(/pub const FIX_\w+: &str = "([^"]+)";/g)].map(m => m[1]);
  assert.deepEqual(fixes.sort(), ['install', 'pane', 'prompt', 'relaunch', 'retryRestart']);
  const retry = rs.length && readFileSync(new URL('../src-tauri/src/macos_utils/permissions.rs', import.meta.url), 'utf8')
    .match(/pub const RETRY_PREFIX: &str = "([^"]+)";/)[1];
  assert.equal(retry, SETUP_RETRY_PREFIX);
});

console.log(failed === 0 ? '\nall startup-gate assertions passed' : `\n${failed} failed`);
process.exit(failed === 0 ? 0 : 1);
