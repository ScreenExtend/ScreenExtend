// Runs static/i18n.js under Node against the shipped string table (static/i18n/en.json) and a
// small DOM stub, then checks the pages against the table: every key a page or script names
// exists, no translated element still carries its English in the markup, and every page that
// translates embeds the table and loads the helper.
import fs from 'node:fs';
import vm from 'node:vm';
import path from 'node:path';

const STATIC = process.argv[2] || 'src-tauri/src/streamer/static';
const table = JSON.parse(fs.readFileSync(path.join(STATIC, 'i18n', 'en.json'), 'utf8'));
const src = fs.readFileSync(path.join(STATIC, 'i18n.js'), 'utf8');

let failures = 0;
function check(cond, what) {
  if (cond) {
    console.log('ok   ' + what);
  } else {
    failures++;
    console.log('FAIL ' + what);
  }
}

// --- a DOM just big enough for applyI18n -------------------------------------------------
class Node_ {
  constructor(nodeType) { this.nodeType = nodeType; this.parentNode = null; this.childNodes = []; }
  get firstChild() { return this.childNodes[0] || null; }
  get nextSibling() {
    if (!this.parentNode) return null;
    const sib = this.parentNode.childNodes;
    return sib[sib.indexOf(this) + 1] || null;
  }
  appendChild(n) {
    if (n.parentNode) n.parentNode.removeChild(n);
    n.parentNode = this;
    this.childNodes.push(n);
    return n;
  }
  removeChild(n) {
    this.childNodes.splice(this.childNodes.indexOf(n), 1);
    n.parentNode = null;
    return n;
  }
  get textContent() { return this.nodeType === 3 ? this.data : this.childNodes.map((c) => c.textContent).join(''); }
  set textContent(v) {
    while (this.firstChild) this.removeChild(this.firstChild);
    if (v !== '') this.appendChild(doc.createTextNode(String(v)));
  }
}
class Text_ extends Node_ { constructor(data) { super(3); this.data = data; } }
class Element_ extends Node_ {
  constructor(tag, attrs) { super(1); this.tagName = tag; this.attrs = Object.assign({}, attrs || {}); this.ownerDocument = doc; }
  getAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k) ? this.attrs[k] : null; }
  setAttribute(k, v) { this.attrs[k] = String(v); }
  querySelectorAll() {
    // only the one selector applyI18n uses
    const out = [];
    const walk = (n) => {
      for (const c of n.childNodes) {
        if (c.nodeType === 1) {
          if (c.getAttribute('data-i18n') !== null || c.getAttribute('data-i18n-attr') !== null) out.push(c);
          walk(c);
        }
      }
    };
    walk(this);
    return out;
  }
}
const doc = {
  createTextNode: (t) => new Text_(t),
  createElement: (t) => new Element_(t),
};
const el = (tag, attrs, ...kids) => {
  const e = new Element_(tag, attrs);
  for (const k of kids) e.appendChild(typeof k === 'string' ? new Text_(k) : k);
  return e;
};

const ctx = { SE_I18N: table, document: doc };
vm.createContext(ctx);
vm.runInContext(src, ctx, { filename: 'i18n.js' });
const { seT, seFill, applyI18n } = ctx;

// --- seT ----------------------------------------------------------------------------------
check(typeof seT === 'function' && typeof applyI18n === 'function' && typeof seFill === 'function',
  'i18n.js defines seT, seFill and applyI18n on the page scope');
check(seT('error.disconnected') === 'Disconnected, reconnect to continue.', 'seT reads a nested key');
check(seT('no.such.key') === 'no.such.key', 'a missing key falls back to the key');
check(seT('compat.api') === 'compat.api', 'a namespace is not a string: falls back to the key');
check(seT('join.footer', { link: 'contact us' }) === 'For persistent errors, please contact us with your device information.',
  'seT fills a {placeholder}');
check(seT('join.footer') === 'For persistent errors, please {link} with your device information.',
  'seT without vars leaves the placeholder');
check(seT('join.footer', { other: 1 }) === 'For persistent errors, please {link} with your device information.',
  'an unknown placeholder is kept, not blanked');
check(seT('error.whepPostFailed', { status: 503 }) === 'The host could not start this session (error 503).', 'numbers interpolate as strings');
check(seT('constructor') === 'constructor' && seT('__proto__') === '__proto__', 'prototype names are not keys');

// --- applyI18n ----------------------------------------------------------------------------
{
  const link = el('a', { href: 'mailto:x', 'data-i18n-slot': 'link', 'data-i18n': 'common.contactUs' });
  const foot = el('div', { 'data-i18n': 'join.footer' }, link);
  const title = el('h1', {}, el('span', { class: 'dot' }), el('span', { 'data-i18n': 'atCapacity.title' }));
  const tip = el('button', { 'data-i18n-attr': 'title:status.tapToPlay; aria-label:error.removed' }, 'Go');
  const body = el('body', {}, title, foot, tip);
  applyI18n(body);
  check(title.textContent === 'The display is already in use', 'data-i18n sets the text and leaves siblings alone');
  check(foot.textContent === 'For persistent errors, please contact us with your device information.',
    'a data-i18n-slot child lands where its placeholder is');
  check(foot.childNodes[1] === link && link.getAttribute('href') === 'mailto:x', 'the slot element is moved, not copied');
  check(tip.getAttribute('title') === 'Tap to start playback' && tip.getAttribute('aria-label') === 'You have been removed from this session.',
    'data-i18n-attr sets each listed attribute');
  check(tip.textContent === 'Go', 'data-i18n-attr alone leaves the label inline');
  applyI18n(body);
  check(foot.textContent === 'For persistent errors, please contact us with your device information.', 'applying twice is idempotent');

  const p = el('p', {}, 'old');
  seFill(p, 'compat.outroUnsupported', { link: el('a', {}, 'contact us') });
  check(p.textContent === 'Please open this session in an up-to-date browser (recent Chrome, Edge, Safari, or Firefox), or contact us.',
    'seFill takes a node for a placeholder and replaces the old content');
  const own = el('p', { 'data-i18n': 'error.connectionFailed' });
  applyI18n(own);
  check(own.textContent === 'Connection failed.', 'applyI18n fills its root element too');
}

// --- the shipped pages against the table --------------------------------------------------
// Rendered text must not change when a sentence moves into the table, so the moved
// at-capacity sentences are pinned here.
check(seT('atCapacity.title') === 'The display is already in use'
  && seT('atCapacity.body') === "Another device is using this Mac's extended display. This version of macOS can only drive one at a time."
  && seT('atCapacity.hint') === 'Disconnect the other device to free it up, or use a Mac running macOS 10.15 Catalina or later, where ScreenExtend can create a display per device.',
  'at-capacity.html renders the same sentences it always did');

const has = (key) => {
  let n = table;
  for (const part of key.split('.')) {
    if (!n || typeof n !== 'object' || !Object.prototype.hasOwnProperty.call(n, part)) return false;
    n = n[part];
  }
  return typeof n === 'string';
};
const files = fs.readdirSync(STATIC).filter((f) => /\.(html|js)$/.test(f) && f !== 'i18n.js');
for (const f of files) {
  const text = fs.readFileSync(path.join(STATIC, f), 'utf8');
  const keys = [];
  for (const m of text.matchAll(/data-i18n="([^"]+)"/g)) keys.push(m[1]);
  for (const m of text.matchAll(/data-i18n-attr="([^"]+)"/g)) {
    for (const pair of m[1].split(';')) keys.push(pair.slice(pair.indexOf(':') + 1).trim());
  }
  for (const m of text.matchAll(/\bse(?:T|Fill)\(\s*(?:[\w.]+\s*,\s*)?'([^']+)'/g)) keys.push(m[1]);
  // keys picked at run time (a ternary, a lookup table) are still quoted in full somewhere
  for (const m of text.matchAll(/'((?:common|atCapacity|join|status|error|https|compat|sameDevice|mic)\.[\w.]+)'/g)) keys.push(m[1]);
  const missing = keys.filter((k) => !has(k));
  if (keys.length) check(!missing.length, f + ': all ' + keys.length + ' i18n keys exist' + (missing.length ? ' (missing: ' + missing.join(', ') + ')' : ''));
  if (/data-i18n="/.test(text)) {
    const stale = [...text.matchAll(/<(\w+)[^>]*\sdata-i18n="([^"]+)"[^>]*>([^<]*)</g)].filter((m) => m[3].trim());
    check(!stale.length, f + ': translated elements carry no English of their own' + (stale.length ? ' (' + stale.map((m) => m[2]).join(', ') + ')' : ''));
    const embed = text.indexOf('var SE_I18N = __SE_I18N__;');
    const helper = text.indexOf('<script src="/i18n.js"></script>');
    check(embed >= 0 && helper > embed, f + ': embeds the table, then loads /i18n.js');
  }
}

console.log('');
if (failures) {
  console.error(failures + ' i18n check(s) failed');
  process.exit(1);
}
console.log('i18n: all checks passed');
