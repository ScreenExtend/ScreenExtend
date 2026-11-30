// The client page's i18n helper for the page harnesses: static/i18n.js run against the shipped
// static/i18n/en.json, the way the server embeds it. `withI18n(ctx)` puts seT, seFill and
// applyI18n on a vm context object before the page's code runs, so a lifted function that says
// seT('error.disconnected') reads the real English sentence.
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';

const cache = new Map();

export function i18nFor(staticDir) {
  if (!cache.has(staticDir)) {
    const ctx = vm.createContext({ SE_I18N: JSON.parse(fs.readFileSync(path.join(staticDir, 'i18n', 'en.json'), 'utf8')) });
    vm.runInContext(fs.readFileSync(path.join(staticDir, 'i18n.js'), 'utf8'), ctx, { filename: 'i18n.js' });
    cache.set(staticDir, { seT: ctx.seT, seFill: ctx.seFill, applyI18n: ctx.applyI18n });
  }
  return cache.get(staticDir);
}

export function withI18n(ctx, staticDir) {
  return Object.assign(ctx, i18nFor(staticDir || process.argv[2] || 'src-tauri/src/streamer/static'));
}
