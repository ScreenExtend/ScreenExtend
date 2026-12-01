// The lookup half of the i18n module, with no Vite or React in it, so code that plain `node`
// imports (config-schema.ts under `pnpm test:config`) can take a translator from its caller.

export type Dict = { [key: string]: string | Dict };
export type Translate = (key: string, vars?: Record<string, string | number>) => string;

export function lookup(dict: Dict | undefined, path: string[]): string | undefined {
  let node: string | Dict | undefined = dict;
  for (const key of path) {
    if (node && typeof node === "object" && key in node) {
      node = node[key];
    } else {
      return undefined;
    }
  }
  return typeof node === "string" ? node : undefined;
}

export function interpolate(text: string, vars?: Record<string, string | number>): string {
  if (!vars) return text;
  return text.replace(/\{(\w+)\}/g, (match, name: string) =>
    name in vars ? String(vars[name]) : match
  );
}

/** A translator over one dictionary; a missing key comes back as the key itself. */
export function createTranslate(dict: Dict): Translate {
  return (key, vars) => {
    const value = lookup(dict, key.split("."));
    return value === undefined ? key : interpolate(value, vars);
  };
}
