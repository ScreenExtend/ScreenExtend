import { Fragment, createElement, type ReactNode } from "react";

/**
 * Renders a translated string whose markup lives in the string itself, so a sentence with a
 * bold word or a link stays one key instead of fragments glued together in code:
 *
 *   rich(t("dashboard.noNetworks"), { create: (text) => <Link to="/settings">{text}</Link> })
 *
 * with `"Join or <create>Create</create> a Network"`. Tags are plain `<name>…</name>` pairs,
 * not nested; a tag with no renderer is left as written.
 */
export function rich(text: string, parts: Record<string, (chunk: string) => ReactNode>): ReactNode[] {
  const out: ReactNode[] = [];
  const tag = /<(\w+)>([\s\S]*?)<\/\1>/g;
  let last = 0;
  let m: RegExpExecArray | null;
  while ((m = tag.exec(text)) !== null) {
    if (m.index > last) out.push(text.slice(last, m.index));
    const render = parts[m[1]];
    out.push(createElement(Fragment, { key: m.index }, render ? render(m[2]) : m[0]));
    last = tag.lastIndex;
  }
  if (last < text.length) out.push(text.slice(last));
  return out;
}
