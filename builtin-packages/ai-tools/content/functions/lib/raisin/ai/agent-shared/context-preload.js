/**
 * Context preload: what the person has open goes into the model's context
 * before its first turn, as ordinary tool calls (opencode-style), instead of
 * hoping the model fetches it. The agent's `context_preload` property:
 *   [{ when: { kind: 'app' }, tool: 'write-app', args: { read: true, app: { key: '{app}' } } }]
 * `when` keys must all equal the same key of the message's context envelope
 * (`<!--studio:context {json}-->`, written by the client); `{key}` in a string
 * of `args` is replaced by the envelope's value (a dotted `{a.b}` reaches into
 * it). A preload whose placeholder has no value is skipped. At most two run.
 *
 * Pure: no host calls. Safe for QuickJS.
 */

export const MAX_PRELOADS = 2;
const ENVELOPE = /<!--\s*studio:context\s+([\s\S]*?)\s*-->/g;

/** The LAST context envelope of a message text, or null. */
export function parseEnvelope(text) {
  let found = null;
  const s = String(text || '');
  ENVELOPE.lastIndex = 0;
  let m;
  while ((m = ENVELOPE.exec(s))) {
    try {
      const v = JSON.parse(m[1]);
      if (v && typeof v === 'object' && !Array.isArray(v)) found = v;
    } catch (_) { /* a broken envelope is no envelope */ }
  }
  return found;
}

function lookup(env, path) {
  let cur = env;
  for (const k of String(path).split('.')) {
    if (!cur || typeof cur !== 'object' || !(k in cur)) return undefined;
    cur = cur[k];
  }
  return cur;
}

function fill(value, env) {
  if (typeof value === 'string') {
    let missing = false;
    const out = value.replace(/\{([A-Za-z0-9_.]+)\}/g, (_, k) => {
      const v = lookup(env, k);
      if (typeof v === 'string' || typeof v === 'number' || typeof v === 'boolean') return String(v);
      missing = true;
      return '';
    });
    return missing ? undefined : out;
  }
  if (Array.isArray(value)) {
    const out = value.map((v) => fill(v, env));
    return out.some((v) => v === undefined) ? undefined : out;
  }
  if (value && typeof value === 'object') {
    const out = {};
    for (const [k, v] of Object.entries(value)) {
      const f = fill(v, env);
      if (f === undefined) return undefined;
      out[k] = f;
    }
    return out;
  }
  return value;
}

/** `[{tool, args}]` for a message text under an agent's `context_preload`. */
export function resolvePreloads(spec, text) {
  if (!Array.isArray(spec) || !spec.length) return [];
  const env = parseEnvelope(text);
  if (!env) return [];
  const out = [];
  for (const entry of spec) {
    if (out.length >= MAX_PRELOADS) break;
    if (!entry || typeof entry.tool !== 'string' || !entry.tool) continue;
    const when = entry.when && typeof entry.when === 'object' ? entry.when : {};
    if (!Object.entries(when).every(([k, v]) => env[k] === v)) continue;
    const args = fill(entry.args && typeof entry.args === 'object' ? entry.args : {}, env);
    if (args === undefined) continue;
    out.push({ tool: entry.tool, args });
  }
  return out;
}
