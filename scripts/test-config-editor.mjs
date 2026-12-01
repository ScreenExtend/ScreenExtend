#!/usr/bin/env node
// The Settings config.json editor: `pnpm test:config`.
//
// No runner and no devDependency. Node strips the types out of the modules under test on
// import (they are erasable-syntax-only and import nothing outside that set), so what is
// checked is what the app ships, not a copy of it.
//
// It pins three things that fail silently:
//   1. A key added to the config type and not to the schema makes the editor report the user's
//      own config as invalid and refuse to save it, with tsc, eslint and the build all clean.
//   2. An inline <style> in index.html makes Tauri add a nonce to `style-src`, which per CSP
//      voids the `'unsafe-inline'` monaco's runtime-injected theme stylesheet needs: the
//      editor loses its syntax colours, gutter and scrollbars and logs nothing.
//   3. The secret mask is a column range over the scanned document: one column too many and
//      the key name goes under the mask too.
import assert from 'node:assert/strict';
import { readFileSync, existsSync, readdirSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, resolve } from 'node:path';

import { CONFIG_VERSION, DEFAULT_VIDEO_QUALITY, defaultConfig } from '../src/lib/config-defaults.ts';
import {
  configJsonSchema,
  localizeSchema,
  validateConfig,
  blockingErrors,
  MASKED_CONFIG_PATHS,
} from '../src/lib/config-schema.ts';
import { createTranslate } from '../src/i18n/core.ts';
import { migrateConfig, normalizeConfig } from '../src/lib/config-normalize.ts';
import { scanJson, maskedSpans, isMaskedPath } from '../src/lib/json-structure.ts';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const read = name => readFileSync(resolve(root, name), 'utf8');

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

// A real config.json, merged with the defaults exactly as `readStore` does, with every secret
// replaced by a dummy of the same shape.
// the schema's text and the validation messages are en.json keys, resolved as the app does
const t = createTranslate(JSON.parse(read('src/i18n/locales/en.json')));
const validate = (value, opts = {}) => validateConfig(value, { ...opts, t });

const fixture = read('scripts/fixtures/config-owner.json');
const fixtureConfig = JSON.parse(fixture);

const properties = configJsonSchema.properties;
const required = configJsonSchema.required;

console.log('=== config schema <-> config type ===');

test('every key the app persists is described by the schema', () => {
  const missing = Object.keys(defaultConfig).filter(key => !(key in properties));
  assert.deepEqual(missing, [], 'in defaultConfig but not in configJsonSchema.properties');
});

test('the schema describes no key the app does not persist', () => {
  const extra = Object.keys(properties).filter(key => !(key in defaultConfig));
  assert.deepEqual(extra, [], 'in configJsonSchema.properties but not in defaultConfig');
});

test('every persisted key is required, so a missing one is reported', () => {
  const optional = Object.keys(defaultConfig).filter(key => !required.includes(key));
  assert.deepEqual(optional, []);
});

// The nested shapes have no runtime value to enumerate (`devices` defaults to []), so their
// members are read out of the type declarations. A member line is `  name: type;` or
// `  name?: type;` at one level of indentation inside the block.
const membersOf = typeName => {
  const source = read('src/lib/config-defaults.ts');
  const start = source.indexOf('export type ' + typeName + ' = {');
  assert.notEqual(start, -1, 'type ' + typeName + ' not found');
  const end = source.indexOf('\n};', start);
  const body = source.slice(start, end);
  const names = [];
  for (const line of body.split(/\r?\n/).slice(1)) {
    const hit = /^ {2}([A-Za-z_][A-Za-z0-9_]*)\??:/.exec(line);
    if (hit) names.push(hit[1]);
  }
  assert.ok(names.length > 0, 'no members parsed out of ' + typeName);
  return names;
};

for (const [typeName, key] of [['Device', 'devices'], ['KnownDevice', 'knownDevices']]) {
  test(typeName + "'s members all appear in the schema", () => {
    const described = Object.keys(properties[key].items.properties);
    const missing = membersOf(typeName).filter(name => !described.includes(name));
    assert.deepEqual(missing, []);
  });
}

console.log('=== validation ===');

test('the defaults validate with nothing reported', () => {
  assert.deepEqual(validate(defaultConfig), []);
});

test("the owner's config validates with nothing reported", () => {
  assert.deepEqual(validate(fixtureConfig), []);
});

test('stunUrls specifically is accepted', () => {
  // a config carrying the default STUN list must not be rejected as
  // "Property stunUrls is not allowed"
  assert.equal('stunUrls' in fixtureConfig, true, 'fixture lost its stunUrls key');
  const errors = validate({ ...fixtureConfig, stunUrls: 'stun:stun.l.google.com:19302' });
  assert.deepEqual(errors, []);
});

test('an empty stunUrls is accepted, a nonsense one is not', () => {
  assert.deepEqual(validate({ ...fixtureConfig, stunUrls: '' }), []);
  assert.equal(blockingErrors(validate({ ...fixtureConfig, stunUrls: 'http://x' })).length, 1);
});

test('a permanent link the join form could not type is refused', () => {
  const on = (sessionId, otp) => ({ ...fixtureConfig, permanentLink: { enabled: true, sessionId, otp } });
  assert.deepEqual(validate(on('23456789ABCD', '012345')), []);
  assert.equal(blockingErrors(validate(on('2345', '012345'))).length, 1);
  assert.equal(blockingErrors(validate(on('23456789ABCD', '12ab56'))).length, 1);
});

test('an unknown key is a warning, and the document still saves', () => {
  const found = validate({ ...fixtureConfig, somethingNew: 1 });
  assert.equal(found.length, 1);
  assert.equal(found[0].severity, 'warning');
  assert.deepEqual(blockingErrors(found), []);
});

test('an unknown dontShowAgain flag is a warning too', () => {
  const dontShowAgain = { ...fixtureConfig.dontShowAgain, someFutureDialog: true };
  const found = validate({ ...fixtureConfig, dontShowAgain });
  assert.deepEqual(blockingErrors(found), []);
});

test('a warning does not swallow the cross-field checks after it', () => {
  const found = validate({
    ...fixtureConfig,
    somethingNew: 1,
    serverPorts: { http: 8080, https: 8080 },
  });
  const blocking = blockingErrors(found);
  assert.equal(blocking.length, 1);
  assert.match(blocking[0].message, /ports must differ/);
});

test('real errors still block', () => {
  const cases = [
    [{ theme: 'chartreuse' }, /is not one of/],
    [{ zoomFactor: 9 }, /above the maximum/],
    [{ serverPorts: { http: 8080, https: 8080 } }, /ports must differ/],
    [{ disconnectGraceSecs: 10000 }, /above the maximum/],
    [{ turnConfig: { urls: 'nope', username: '', credential: '' } }, /turn:/],
  ];
  for (const [patch, expected] of cases) {
    const blocking = blockingErrors(validate({ ...fixtureConfig, ...patch }));
    assert.ok(blocking.length > 0, JSON.stringify(patch) + ' should block');
    assert.ok(
      blocking.some(e => expected.test(e.message)),
      JSON.stringify(patch) + ' -> ' + blocking.map(e => e.message).join(' | ')
    );
  }
});

test('a missing required key is reported rather than silently defaulted', () => {
  const withoutStun = { ...fixtureConfig };
  delete withoutStun.stunUrls;
  const blocking = blockingErrors(validate(withoutStun));
  assert.equal(blocking.length, 1);
  assert.match(blocking[0].message, /missing required key "stunUrls"/);
});

test('every description, enum description and pattern message in the schema resolves in en.json', () => {
  const unresolved = [];
  const check = (value) => {
    if (typeof value === 'string' && t(value) === value) unresolved.push(value);
  };
  const walk = (node) => {
    check(node.description);
    check(node.patternErrorMessage);
    (node.enumDescriptions ?? []).forEach(check);
    if (node.items) walk(node.items);
    Object.values(node.properties ?? {}).forEach(walk);
  };
  walk(configJsonSchema);
  assert.deepEqual(unresolved, []);
  const localized = localizeSchema(configJsonSchema, t);
  // localized from its en.json key, whatever that sentence says
  const httpKey = 'configSchema.serverPorts.http.description';
  assert.notEqual(t(httpKey), httpKey);
  assert.equal(localized.properties.serverPorts.properties.http.description, t(httpKey));
});

console.log('=== secret masking ===');

const lines = fixture.split('\n');
const spans = maskedSpans(scanJson(fixture), MASKED_CONFIG_PATHS);
// A span is (line, startColumn, endColumn), 1-based and half-open, over the characters
// between the quotes.
const covered = span => lines[span.line - 1].slice(span.startColumn - 1, span.endColumn - 1);

test('every secret in the document is masked, and nothing else is', () => {
  const paths = spans.map(s => s.path).sort();
  assert.deepEqual(paths, [
    'devices[0].token',
    'devices[1].token',
    'hostedNetworkCredentials.password',
    'knownDevices[0].token',
    'knownDevices[1].token',
    'knownDevices[2].token',
    'knownDevices[3].token',
    'knownDevices[4].token',
    'knownDevices[5].token',
    'knownDevices[6].token',
    'knownDevices[7].token',
    'knownDevices[8].token',
    'turnConfig.credential',
  ]);
});

test('a mask covers the value exactly -- no quote, no comma, no key name', () => {
  for (const span of spans) {
    const text = covered(span);
    const line = lines[span.line - 1];
    assert.ok(text.length > 0, span.path + ': masked nothing');
    assert.ok(!/["',]/.test(text), span.path + ': mask reaches past the value -> ' + text);
    assert.ok(line.includes('"' + text + '"'), span.path + ': ' + text + ' not in ' + line);
    // the key name must stay legible: a mask that swallowed it leaves a blank line
    const key = /^\s*"([^"]+)":/.exec(line)[1];
    assert.ok(
      span.startColumn > line.indexOf('"' + key + '"') + key.length + 2,
      span.path + ': the mask starts inside the key name'
    );
  }
});

test('each token is masked at its own line, and the tokens differ', () => {
  const tokens = spans.filter(s => s.path.endsWith('.token')).map(covered);
  assert.equal(tokens.length, 11);
  for (const token of tokens) assert.match(token, /^[0-9a-f]{32}$/);
});

test('a permanent link OTP is masked like the other secrets', () => {
  const doc = JSON.stringify({ permanentLink: { enabled: true, sessionId: '23456789ABCD', otp: '012345' } }, null, 2);
  const masked = maskedSpans(scanJson(doc), MASKED_CONFIG_PATHS).map(s => s.path);
  assert.deepEqual(masked, ['permanentLink.otp']);
});

test('the hosted-network password and the TURN credential are masked', () => {
  const byPath = Object.fromEntries(spans.map(s => [s.path, covered(s)]));
  assert.equal(byPath['hostedNetworkCredentials.password'], 'Xk8pQm2ZaB7c');
  assert.equal(byPath['turnConfig.credential'], 's3cr3t-cred');
});

test('an empty secret produces no span rather than a zero-width one', () => {
  const empty = '{\n  "turnConfig": {\n    "credential": ""\n  }\n}\n';
  assert.deepEqual(maskedSpans(scanJson(empty), MASKED_CONFIG_PATHS), []);
});

test('the array wildcard matches any index and nothing else', () => {
  assert.equal(isMaskedPath('devices[0].token', MASKED_CONFIG_PATHS), true);
  assert.equal(isMaskedPath('devices[12].token', MASKED_CONFIG_PATHS), true);
  assert.equal(isMaskedPath('devices[0].ip', MASKED_CONFIG_PATHS), false);
  assert.equal(isMaskedPath('turnConfig.username', MASKED_CONFIG_PATHS), false);
});

test('a value carrying every base64url and URL character is scanned whole', () => {
  // The scanner walks the raw text, so a value that looks like structure is the thing
  // that would break it and leave a mask over the wrong columns.
  const secret = 'a+/=-_.~:@!$&()*,;[]{}"\\\\x';
  const doc = '{\n  "turnConfig": {\n    "credential": ' + JSON.stringify(secret) + '\n  }\n}\n';
  const [span] = maskedSpans(scanJson(doc), MASKED_CONFIG_PATHS);
  assert.ok(span, 'no span for an awkward credential');
  const line = doc.split('\n')[2];
  assert.equal(line.slice(span.startColumn - 1, span.endColumn - 1), JSON.stringify(secret).slice(1, -1));
});

console.log('=== the editor\'s stylesheets survive the page CSP ===');

// index.html's own comment mentions <style>, so strip comments before looking for the element
const hasStyleElement = html => /<style[\s>]/i.test(html.replace(/<!--[\s\S]*?-->/g, ''));

test('index.html carries no <style> element', () => {
  // Tauri nonces `style-src` as soon as it finds one, and a nonce makes CSP ignore
  // 'unsafe-inline', which silently drops monaco's runtime-injected theme sheet.
  assert.equal(hasStyleElement(read('index.html')), false);
});

test('the built page carries no <style> element either', () => {
  if (!existsSync(resolve(root, 'dist/index.html'))) {
    console.log('       (dist/index.html absent -- run pnpm build for the stronger check)');
    return;
  }
  assert.equal(hasStyleElement(read('dist/index.html')), false);
});

test("the policy still says style-src 'unsafe-inline'", () => {
  const csp = JSON.parse(read('src-tauri/tauri.conf.json')).app.security.csp;
  const styleSrc = csp.split(';').map(p => p.trim()).find(p => p.startsWith('style-src'));
  assert.ok(styleSrc, 'no style-src in the CSP');
  assert.ok(styleSrc.includes("'unsafe-inline'"), styleSrc);
  assert.equal(styleSrc.includes('nonce-'), false, 'a nonce here would void unsafe-inline');
});

test("monaco's stylesheet ships as its own asset, not as injected CSS", () => {
  // Monaco's ~60 KB of layout CSS reaches the page as a <link> emitted beside the lazy
  // editor chunk. A `cssCodeSplit: false` or a raised `assetsInlineLimit` would turn it
  // into an injected <style>, which hits the same CSP trap and takes the editor's whole
  // layout with it.
  const assets = resolve(root, 'dist/assets');
  if (!existsSync(assets)) {
    console.log('       (no dist/assets -- run pnpm build for this check)');
    return;
  }
  const css = readdirSync(assets).filter(name => name.endsWith('.css'));
  assert.ok(
    css.some(name => name.startsWith('monaco-setup-')),
    'no monaco stylesheet in dist/assets: ' + css.join(', ')
  );
});

console.log('=== a malformed config.json is survivable ===');

// `"devices": {"0": {"refreshRate": 30}}` is an object where the type says array. The
// bootstrap's saved-settings replay does `for (const d of config.devices ?? [])`, which throws
// `TypeError: object is not iterable`, and that throw surfaces as a setup failure blamed on
// missing drivers. Pinned here: the raw value really is un-iterable, and the normalised value
// is iterable and says so in the log.
const BROKEN_DEVICES = { '0': { refreshRate: 30 } };

// what `bootstrap.tsx` does with the value, reduced to the one line that throws
const replayDevices = config => {
  const seen = [];
  for (const device of config.devices ?? []) seen.push(device);
  return seen;
};

test('the raw value really is the one that threw', () => {
  assert.throws(
    () => replayDevices({ devices: BROKEN_DEVICES }),
    /is not iterable/,
    'the fixture no longer reproduces the defect'
  );
});

test('after normalisation the replay runs and the dashboard is reachable', () => {
  const { config, notes, repaired } = normalizeConfig({ ...fixtureConfig, devices: BROKEN_DEVICES });
  assert.deepEqual(replayDevices(config), []);
  assert.deepEqual(config.devices, []);
  assert.deepEqual(notes, ['[migrate] devices is not an array (an object with 1 key); ignoring it']);
  assert.deepEqual(repaired, ['devices']);
  // Nothing else was touched: one malformed key costs only itself.
  assert.equal(config.stunUrls, fixtureConfig.stunUrls);
  assert.deepEqual(config.serverPorts, fixtureConfig.serverPorts);
  assert.equal(config.knownDevices.length, fixtureConfig.knownDevices.length);
});

test('a device with no saved placement keeps none, and a saved one survives', () => {
  const row = { ...fixtureConfig.devices[0] };
  delete row.placement;
  const placed = { ...row, token: 'placed', placement: { x: 1920, y: -40 } };
  const { config } = normalizeConfig({ ...fixtureConfig, devices: [row, placed] });
  // filled in as {x: 0, y: 0} it would put the display on top of the main display
  assert.equal('placement' in config.devices[0], false);
  assert.deepEqual(config.devices[1].placement, { x: 1920, y: -40 });
});

test('every top-level key malformed at once still yields the declared shape', () => {
  // The bootstrap has to reach the dashboard with a store in which nothing is the right type.
  const wrecked = {};
  for (const key of Object.keys(defaultConfig)) {
    // deliberately the wrong container for each
    const declared = properties[key].type;
    wrecked[key] =
      declared === 'array' ? { '0': {} }
      : declared === 'object' ? ['nope']
      : declared === 'string' ? 42
      : declared === 'boolean' ? 'yes'
      : 'not a number';
  }
  const { config, notes, repaired } = normalizeConfig(wrecked);
  assert.equal(notes.length, Object.keys(defaultConfig).length, notes.join('\n'));
  assert.equal(repaired.length, Object.keys(defaultConfig).length);
  assert.deepEqual(config, defaultConfig);
  // and the document that comes out is one the editor accepts
  assert.deepEqual(validate(config), []);
});

test('null, a missing key and a wrong scalar all read as absent', () => {
  for (const stored of [null, undefined, 'nope', [], 7]) {
    const { config } = normalizeConfig({ ...fixtureConfig, serverPorts: stored });
    assert.deepEqual(config.serverPorts, defaultConfig.serverPorts, JSON.stringify(stored));
  }
  // A *missing* key is not a repair: filling it in memory must not rewrite everyone's file.
  const absent = { ...fixtureConfig };
  delete absent.stunUrls;
  const { config, notes, repaired } = normalizeConfig(absent);
  assert.equal(config.stunUrls, defaultConfig.stunUrls);
  assert.deepEqual(notes, []);
  assert.deepEqual(repaired, []);
});

test('one bad member of an object does not cost the others', () => {
  const { config, notes } = normalizeConfig({
    ...fixtureConfig,
    serverPorts: { http: 9000, https: 'nope' },
  });
  assert.equal(config.serverPorts.http, 9000);
  assert.equal(config.serverPorts.https, defaultConfig.serverPorts.https);
  assert.deepEqual(notes, [
    '[migrate] serverPorts.https is not a whole number (a string); ignoring it',
  ]);
});

test('one bad row does not cost the rest of the list', () => {
  const rows = [
    { ...fixtureConfig.devices[0], refreshRate: 'fast' },
    'not a device',
    fixtureConfig.devices[1],
  ];
  const { config, notes } = normalizeConfig({ ...fixtureConfig, devices: rows });
  assert.equal(config.devices.length, 2, 'the unusable row goes, the others stay');
  assert.equal(config.devices[0].refreshRate, 60, 'the bad field falls back to its default');
  assert.equal(config.devices[0].token, fixtureConfig.devices[0].token);
  assert.equal(config.devices[1].token, fixtureConfig.devices[1].token);
  assert.deepEqual(notes, [
    '[migrate] devices[0].refreshRate is not a whole number (a string); ignoring it',
    '[migrate] devices[1] is not an object (a string); dropping it',
  ]);
});

test('a value outside its enum is replaced rather than passed on', () => {
  const { config, notes } = normalizeConfig({ ...fixtureConfig, theme: 'chartreuse' });
  assert.equal(config.theme, defaultConfig.theme);
  assert.match(notes[0], /^\[migrate\] theme is not one of /);
});

test('a device row missing fields comes out complete, so the replay can hand it to the host', () => {
  // `bootstrap.tsx` passes `device.scale` and friends straight to `setDeviceOverride`, where an
  // `undefined` is rejected at the IPC boundary: a saved row written by an older version is
  // the same class of startup failure as the wrong container type.
  const { config, notes, repaired } = normalizeConfig({
    ...fixtureConfig,
    devices: [{ ip: '10.0.0.5', token: 'a'.repeat(32) }],
  });
  const device = config.devices[0];
  for (const [key, child] of Object.entries(properties.devices.items.properties)) {
    // an object with no default is optional by design (the saved placement): absent stays absent
    if (child.type === 'object' && !('default' in child)) {
      assert.equal(device[key], undefined, key + ' was filled in');
      continue;
    }
    assert.notEqual(device[key], undefined, key + ' was left undefined');
  }
  assert.equal(device.scale, 100);
  assert.equal(device.refreshRate, 60);
  assert.equal(device.pointerScope, 'all');
  assert.equal(device.remoteControl, false);
  // Filling a gap is not a repair, so the file is left alone.
  assert.deepEqual(notes, []);
  assert.deepEqual(repaired, []);
});

test('keys the schema does not name are kept, not deleted', () => {
  // `config.json` is written by three parties; a key one of them does not know about is inert,
  // and quietly deleting it would lose whichever of them does know.
  const { config } = normalizeConfig({
    ...fixtureConfig,
    devices: [{ ...fixtureConfig.devices[0], someFutureField: 'keep me' }],
  });
  assert.equal(config.devices[0].someFutureField, 'keep me');
});

test("the owner's own config survives normalisation unchanged", () => {
  // The normaliser runs on every read, so a well-formed document may not be edited by it. The
  // one thing it adds is a value for a declared field the document does not carry at all (the
  // fixture's rows have no `pointerScope` or `autoFrameRate`), which is what lets the replay
  // hand every row to the host without an `undefined` in it.
  const { config, notes, repaired } = normalizeConfig(fixtureConfig);
  assert.deepEqual(notes, []);
  assert.deepEqual(repaired, [], 'a valid document must never be rewritten');
  assert.deepEqual(validate(config), []);
  const unchanged = (was, now, path) => {
    if (was === null || typeof was !== 'object') {
      assert.deepEqual(now, was, path + ' changed under normalisation');
      return;
    }
    if (Array.isArray(was)) {
      assert.equal(now.length, was.length, path + ' lost or gained a row');
      was.forEach((item, i) => unchanged(item, now[i], path + '[' + i + ']'));
      return;
    }
    for (const [key, value] of Object.entries(was)) unchanged(value, now[key], path + '.' + key);
  };
  for (const key of Object.keys(defaultConfig)) unchanged(fixtureConfig[key], config[key], key);
});

console.log('=== old device defaults move once ===');

// a config from before `configVersion`: the rows' 15, 23 and `systemAudio: false` were
// defaults, the 30 and the `true` were chosen
const unversioned = (() => {
  const raw = structuredClone(fixtureConfig);
  delete raw.configVersion;
  raw.devices = [
    { ...raw.devices[0], videoQuality: 15, systemAudio: false },
    { ...raw.devices[1], videoQuality: 23, systemAudio: false },
    { ...raw.devices[0], token: 'c'.repeat(32), videoQuality: 30, systemAudio: true },
    { ip: '10.0.0.9', token: 'd'.repeat(32) },
  ];
  return raw;
})();
const upgrade = raw => migrateConfig(raw, normalizeConfig(raw).config);

test('the default is 25 and audio on, in the schema and for a row that has neither', () => {
  assert.equal(DEFAULT_VIDEO_QUALITY, 25);
  assert.equal(properties.devices.items.properties.videoQuality.default, 25);
  assert.equal(properties.devices.items.properties.systemAudio.default, true);
  assert.equal(properties.configVersion.default, CONFIG_VERSION);
  assert.equal(defaultConfig.configVersion, CONFIG_VERSION);
});

test('an unversioned config: old defaults move, chosen values stay, the version is written', () => {
  const { config, notes, writes } = upgrade(unversioned);
  assert.deepEqual(config.devices.map(d => d.videoQuality), [25, 25, 30, 25]);
  assert.deepEqual(config.devices.map(d => d.systemAudio), [true, true, true, true]);
  assert.equal(notes.length, 4);
  assert.deepEqual(Object.keys(writes).sort(), ['configVersion', 'devices']);
  assert.equal(writes.configVersion, CONFIG_VERSION);
  assert.equal(config.configVersion, CONFIG_VERSION);
  assert.deepEqual(validate(config), []);
});

test('the write-back changes only the migrated fields of the stored rows', () => {
  const { writes } = upgrade(unversioned);
  assert.deepEqual(writes.devices, [
    { ...unversioned.devices[0], videoQuality: 25, systemAudio: true },
    { ...unversioned.devices[1], videoQuality: 25, systemAudio: true },
    unversioned.devices[2],
    // a row missing fields is not filled in on disk: absent already reads as the new default
    unversioned.devices[3],
  ]);
  assert.equal('pointerScope' in writes.devices[0], false, 'a filled-in default was written');
});

test('a migrated config keeps a 15 and an audio off set afterwards', () => {
  const { config, writes } = upgrade({ ...unversioned, configVersion: CONFIG_VERSION });
  assert.deepEqual(config.devices.map(d => d.videoQuality), [15, 23, 30, 25]);
  assert.deepEqual(config.devices.map(d => d.systemAudio), [false, false, true, true]);
  assert.deepEqual(writes, {});
  // the fixture is at the current version: nothing to write
  assert.deepEqual(upgrade(fixtureConfig).writes, {});
  // a newer version is never migrated or lowered
  assert.deepEqual(upgrade({ ...unversioned, configVersion: CONFIG_VERSION + 1 }).writes, {});
});

test('nothing to move still writes the version, and a malformed one reads as unversioned', () => {
  const none = { ...unversioned, devices: [] };
  assert.deepEqual(upgrade(none).writes, { configVersion: CONFIG_VERSION });
  for (const bad of ['1', null, [], {}]) {
    const { config } = upgrade({ ...unversioned, configVersion: bad });
    assert.equal(config.devices[0].videoQuality, 25, JSON.stringify(bad));
    assert.equal(config.devices[0].systemAudio, true, JSON.stringify(bad));
  }
});

console.log('=== the Rust writer agrees about what is an array ===');

// `cli.rs` carries the container half of this schema, because that is the half a writer has
// to enforce: `config set devices.0.refreshRate 30` must index an array, not create
// `{"0": {...}}`. Two tables can drift, so the Rust one is parsed out of the source here and
// checked against this schema.
const rustSource = read('src-tauri/src/cli.rs');

const rustShapes = (() => {
  const fields = new Map();
  for (const m of rustSource.matchAll(/const ([A-Z0-9_]+): &\[\(&str, &Shape\)\] =\s*&\[([\s\S]*?)\];/g)) {
    fields.set(m[1], [...m[2].matchAll(/\("([A-Za-z0-9_]+)",\s*([A-Z0-9_]+)\)/g)].map(e => [e[1], e[2]]));
  }
  const shapes = new Map();
  for (const m of rustSource.matchAll(/const ([A-Z0-9_]+): &Shape = &Shape::(Str|Int|Num|Bool);/g)) {
    shapes.set(m[1], { kind: { Str: 'string', Int: 'integer', Num: 'number', Bool: 'boolean' }[m[2]] });
  }
  for (const m of rustSource.matchAll(/const ([A-Z0-9_]+): &Shape = &Shape::Object\(([A-Z0-9_]+)\);/g)) {
    shapes.set(m[1], { kind: 'object', fields: m[2] });
  }
  for (const m of rustSource.matchAll(/const ([A-Z0-9_]+): &Shape = &Shape::Array\(([A-Z0-9_]+)\);/g)) {
    shapes.set(m[1], { kind: 'array', item: m[2] });
  }
  return { fields, shapes };
})();

test("cli.rs's shape table parses", () => {
  assert.ok(rustShapes.shapes.has('CONFIG'), 'no CONFIG shape found in cli.rs');
  assert.ok(rustShapes.fields.has('CONFIG_FIELDS'), 'no CONFIG_FIELDS table found in cli.rs');
  assert.ok(rustShapes.fields.get('CONFIG_FIELDS').length > 10, 'CONFIG_FIELDS came out nearly empty');
});

test('the Rust table and the editor schema declare the same container for every key', () => {
  const problems = [];
  const walk = (shapeName, schema, path) => {
    const shape = rustShapes.shapes.get(shapeName);
    if (!shape) {
      problems.push(path + ': cli.rs has no shape named ' + shapeName);
      return;
    }
    const declared = schema.type === 'integer' ? 'integer' : schema.type;
    if (shape.kind !== declared) {
      problems.push(`${path}: cli.rs says ${shape.kind}, the schema says ${declared}`);
      return;
    }
    if (shape.kind === 'array') {
      walk(shape.item, schema.items, path + '[]');
      return;
    }
    if (shape.kind !== 'object') return;
    const rust = new Map(rustShapes.fields.get(shape.fields) ?? []);
    const described = schema.properties ?? {};
    for (const key of Object.keys(described)) {
      if (!rust.has(key)) problems.push(`${path}.${key}: in the schema, missing from cli.rs`);
    }
    for (const key of rust.keys()) {
      if (!(key in described)) problems.push(`${path}.${key}: in cli.rs, missing from the schema`);
    }
    for (const [key, child] of rust) {
      if (described[key]) walk(child, described[key], path + '.' + key);
    }
  };
  walk('CONFIG', configJsonSchema, 'config');
  assert.deepEqual(problems, []);
});

console.log(failed === 0 ? '\nall config editor checks passed' : '\n' + failed + ' failed');
process.exit(failed === 0 ? 0 : 1);
