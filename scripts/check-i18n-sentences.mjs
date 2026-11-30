#!/usr/bin/env node
// Reports user-visible sentences in the desktop UI that are not going through t().
//
// Scans src/ with a small JSX-aware lexer (no dependencies). In .tsx files it flags
//   - JSX text nodes, and
//   - string literals given to title / description / placeholder / aria-label / alt / text /
//     content / message, either as a JSX attribute (title="...", title={"..."}) or as an
//     object property (title: "..."),
// and in .ts files the string and template literals given to description: or message:,
// whose text looks like a sentence: at least four words, or ending in . ! or ?.
//
// Short labels and headings ("Settings", "Past Devices") stay inline by design and are not
// flagged. To keep a flagged string inline on purpose, put `i18n-ignore` in a comment on the
// same line or the line above, or add it to ALLOWLIST below with the reason.
//
// Usage: node scripts/check-i18n-sentences.mjs [--strict]
//   --strict exits 1 when anything outside DEFERRED is reported.

import { readFileSync, readdirSync, statSync } from "node:fs";
import { join, relative, sep } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = join(fileURLToPath(import.meta.url), "..", "..");
const SRC = join(ROOT, "src");

// Files still being migrated elsewhere; reported separately and never fail --strict.
const DEFERRED = new Set([]);

// Files that are not UI copy at all.
const SKIP = new Set(["src/lib/bindings.ts"]);

// { file, text, reason }: an exact (trimmed, whitespace-collapsed) text in a file that is allowed.
const ALLOWLIST = [
  {
    file: "src/components/walkthrough.tsx",
    text: "Session ID & one-time code",
    reason: "a tour step heading; headings stay inline",
  },
  {
    file: "src/pages/settings.tsx",
    text: "Connect with QR Code",
    reason: "a row label beside its Show QR Code button; labels stay inline",
  },
];

// `text` and `content` are what this app's tooltip labels and tour steps take
const PROP_NAMES = new Set(["title", "description", "placeholder", "aria-label", "alt", "text", "content", "message"]);
const TS_PROP_NAMES = new Set(["description", "message"]);

function walk(dir, out) {
  for (const name of readdirSync(dir)) {
    const full = join(dir, name);
    if (statSync(full).isDirectory()) walk(full, out);
    else if (name.endsWith(".tsx") || (name.endsWith(".ts") && !name.endsWith(".d.ts"))) out.push(full);
  }
  return out;
}

const isIdentStart = (c) => /[A-Za-z_$]/.test(c);
const isIdent = (c) => /[A-Za-z0-9_$]/.test(c);

// Previous significant source position, skipping whitespace (comments are already blanked).
function prevSignificant(src, i) {
  let j = i - 1;
  while (j >= 0 && /\s/.test(src[j])) j--;
  return j;
}

function prevWord(src, j) {
  let k = j;
  while (k >= 0 && isIdent(src[k])) k--;
  return src.slice(k + 1, j + 1);
}

// After this token a `<` opens JSX and a `/` opens a regex.
function exprCanStartAfter(src, i) {
  const j = prevSignificant(src, i);
  if (j < 0) return true;
  const c = src[j];
  if ("([{,;=:?!&|>+-*%~^".includes(c)) return true;
  if (c === "}") return false;
  if (isIdent(c)) {
    const w = prevWord(src, j);
    return ["return", "case", "default", "typeof", "void", "in", "of", "yield", "await", "else", "do"].includes(w);
  }
  return false;
}

// Replace comments with spaces (keeping newlines and length) while keeping strings intact,
// and record which lines carry an `i18n-ignore` marker.
function blankComments(src) {
  const out = src.split("");
  const ignoreLines = new Set();
  let i = 0;
  let line = 1;
  const lineAt = (pos) => src.slice(0, pos).split("\n").length;
  while (i < src.length) {
    const c = src[i];
    if (c === "\n") line++;
    if (c === "/" && src[i + 1] === "/") {
      const end = src.indexOf("\n", i);
      const stop = end === -1 ? src.length : end;
      if (src.slice(i, stop).includes("i18n-ignore")) ignoreLines.add(line);
      for (let k = i; k < stop; k++) out[k] = " ";
      i = stop;
      continue;
    }
    if (c === "/" && src[i + 1] === "*") {
      const end = src.indexOf("*/", i + 2);
      const stop = end === -1 ? src.length : end + 2;
      if (src.slice(i, stop).includes("i18n-ignore")) {
        ignoreLines.add(lineAt(i));
        ignoreLines.add(lineAt(stop));
      }
      for (let k = i; k < stop; k++) if (src[k] !== "\n") out[k] = " ";
      line += (src.slice(i, stop).match(/\n/g) || []).length;
      i = stop;
      continue;
    }
    if (c === '"' || c === "'" || c === "`") {
      // skip the string so a // inside it is not treated as a comment
      const q = c;
      i++;
      while (i < src.length && src[i] !== q) {
        if (src[i] === "\\") i++;
        else if (src[i] === "\n") line++;
        i++;
      }
      i++;
      continue;
    }
    i++;
  }
  return { code: out.join(""), ignoreLines };
}

function scanFile(text, { jsx = true, props = PROP_NAMES } = {}) {
  const { code: src, ignoreLines } = blankComments(text);
  const found = [];
  const lineOf = (pos) => src.slice(0, pos).split("\n").length;
  const record = (kind, raw, pos) => found.push({ kind, raw, line: lineOf(pos) });
  let i = 0;

  function readString(q) {
    // i points at the opening quote
    const start = i + 1;
    i++;
    while (i < src.length && src[i] !== q) {
      if (src[i] === "\\") i++;
      i++;
    }
    const value = src.slice(start, i);
    i++;
    return value;
  }

  function readTemplate() {
    i++; // `
    while (i < src.length && src[i] !== "`") {
      if (src[i] === "\\") { i += 2; continue; }
      if (src[i] === "$" && src[i + 1] === "{") {
        i += 2;
        parseJS(true);
        continue;
      }
      i++;
    }
    i++;
  }

  function readRegex() {
    i++;
    let inClass = false;
    while (i < src.length && src[i] !== "\n") {
      const c = src[i];
      if (c === "\\") { i += 2; continue; }
      if (c === "[") inClass = true;
      else if (c === "]") inClass = false;
      else if (c === "/" && !inClass) break;
      i++;
    }
    i++;
    while (i < src.length && isIdent(src[i])) i++;
  }

  // JS/TS code. Returns at the `}` that closes the current expression container when `braced`.
  function parseJS(braced) {
    let depth = 0;
    while (i < src.length) {
      const c = src[i];
      if (c === '"' || c === "'" || c === "`") {
        const at = i;
        let value;
        if (c === "`") {
          readTemplate();
          // a placeholder counts as one word
          value = src.slice(at + 1, i - 1).replace(/\$\{[^}]*\}/g, "{}");
        } else {
          value = readString(c);
        }
        const m = /([A-Za-z-]+|"[A-Za-z-]+")\s*:\s*$/.exec(src.slice(Math.max(0, at - 40), at));
        if (m) {
          const name = m[1].replace(/"/g, "");
          if (props.has(name)) record(`prop ${name}`, value, at);
        }
        continue;
      }
      if (c === "/" && exprCanStartAfter(src, i)) { readRegex(); continue; }
      if (c === "{") { depth++; i++; continue; }
      if (c === "}") {
        if (depth === 0 && braced) { i++; return; }
        depth--;
        i++;
        continue;
      }
      if (jsx && c === "<" && exprCanStartAfter(src, i) && (isIdentStart(src[i + 1] || "") || src[i + 1] === ">")) {
        parseElement();
        continue;
      }
      i++;
    }
  }

  // At `<` of an opening tag; consumes through the matching close.
  function parseElement() {
    i++; // <
    while (i < src.length && /[A-Za-z0-9_$.:-]/.test(src[i])) i++;
    // attributes
    while (i < src.length) {
      while (/\s/.test(src[i])) i++;
      if (src[i] === "/" && src[i + 1] === ">") { i += 2; return; }
      if (src[i] === ">") { i++; break; }
      if (src[i] === "{") { i++; parseJS(true); continue; } // spread
      const nameStart = i;
      while (i < src.length && /[A-Za-z0-9_$:-]/.test(src[i])) i++;
      const name = src.slice(nameStart, i);
      if (i === nameStart) { i++; continue; }
      while (/\s/.test(src[i])) i++;
      if (src[i] !== "=") continue;
      i++;
      while (/\s/.test(src[i])) i++;
      if (src[i] === '"' || src[i] === "'") {
        const at = i;
        const value = readString(src[i]);
        if (PROP_NAMES.has(name)) record(`prop ${name}`, value, at);
      } else if (src[i] === "{") {
        i++;
        let j = i;
        while (/\s/.test(src[j])) j++;
        if (PROP_NAMES.has(name) && (src[j] === '"' || src[j] === "'")) {
          const q = src[j];
          let k = j + 1;
          while (k < src.length && src[k] !== q) { if (src[k] === "\\") k++; k++; }
          let e = k + 1;
          while (/\s/.test(src[e])) e++;
          if (src[e] === "}") record(`prop ${name}`, src.slice(j + 1, k), j);
        }
        parseJS(true);
      }
    }
    // children
    let textStart = i;
    const flush = (end) => {
      const raw = src.slice(textStart, end);
      if (/[A-Za-z]/.test(raw)) record("jsx text", raw, textStart + raw.search(/\S/));
    };
    while (i < src.length) {
      const c = src[i];
      if (c === "{") {
        flush(i);
        i++;
        parseJS(true);
        textStart = i;
        continue;
      }
      if (c === "<") {
        flush(i);
        if (src[i + 1] === "/") {
          const end = src.indexOf(">", i);
          i = end === -1 ? src.length : end + 1;
          return;
        }
        parseElement();
        textStart = i;
        continue;
      }
      i++;
    }
  }

  parseJS(false);
  return found
    .map((f) => ({ ...f, text: f.raw.replace(/\s+/g, " ").trim() }))
    .filter((f) => !ignoreLines.has(f.line) && !ignoreLines.has(f.line - 1));
}

function isSentence(text) {
  const t = text.replace(/&[a-z]+;|&#\d+;/g, "'").trim();
  if (!/[A-Za-z]/.test(t)) return false;
  const words = t.split(/\s+/).filter((w) => /[A-Za-z]/.test(w));
  return words.length >= 4 || /[.!?]$/.test(t);
}

const rel = (f) => relative(ROOT, f).split(sep).join("/");
const strict = process.argv.includes("--strict");

const remaining = [];
const deferred = [];
for (const file of walk(SRC, []).sort()) {
  const path = rel(file);
  if (SKIP.has(path)) continue;
  const options = path.endsWith(".ts") ? { jsx: false, props: TS_PROP_NAMES } : {};
  for (const hit of scanFile(readFileSync(file, "utf8"), options)) {
    if (!isSentence(hit.text)) continue;
    if (ALLOWLIST.some((a) => a.file === path && a.text === hit.text)) continue;
    (DEFERRED.has(path) ? deferred : remaining).push({ path, ...hit });
  }
}

const print = (list) => {
  for (const h of list) console.log(`  ${h.path}:${h.line}  [${h.kind}]  ${JSON.stringify(h.text)}`);
};

if (DEFERRED.size) {
  console.log(`Deferred (${deferred.length} in ${new Set(deferred.map((h) => h.path)).size} files being migrated separately):`);
  print(deferred);
  console.log("");
}
console.log(`Remaining (${remaining.length}):`);
if (remaining.length) print(remaining);
else console.log("  none");

if (strict && remaining.length) process.exit(1);
