/**
 * Deferred tools: when an agent has more tools than a provider accepts in one
 * request (Groq and other OpenAI-compatible APIs allow 128), only a core set is
 * offered, plus `find-tools`. The model searches the rest by name and
 * description; what it finds is LOADED for the following turns of the run, and a
 * call to a deferred tool that was not loaded still runs (the tool exists, the
 * model just skipped the search). The deferred NAMES are listed in the system
 * prompt (facts.deferred_tools) so the model knows what exists.
 *
 * PURE (deterministic execution policy). The loaded and used sets live in run
 * state.
 */

import { allowedClientTools } from '../agent-shared/client-tools.js';
import { normToolName } from '../agent-shared/run-names.js';

export const FIND_TOOLS = 'find-tools';
export const DEFAULT_MAX_TOOLS = 64;
const ALWAYS_ON = new Set(['load_skill', 'ask_user', 'find_tools']);
const MAX_LOADED = 40;
const MAX_USED = 60;
const MAX_MATCHES = 12;

export function isFindTools(name) {
  return normToolName(name) === 'find_tools';
}

/** `{active, visible:Set<name>, deferred:[name]}` for the tools offered this turn. */
export function deferralOf(state) {
  const cap = Math.max(8, Number(state.cfg && state.cfg.max_tools) || DEFAULT_MAX_TOOLS);
  const clients = allowedClientTools(state.client).length;
  if (state.tools.length + clients <= cap) return { active: false, visible: null, deferred: [] };
  const budget = Math.max(4, cap - clients - 1);
  const isCore = (t) => t.kind === 'domain' || t.core === true || ALWAYS_ON.has(normToolName(t.name));
  const byName = new Map(state.tools.map((t) => [normToolName(t.name), t]));
  const order = [];
  const take = (t) => { if (t && !order.includes(t.name)) order.push(t.name); };
  state.tools.filter(isCore).forEach(take);
  (state.tools_used || []).forEach((n) => take(byName.get(normToolName(n))));
  [...(state.tools_loaded || [])].reverse().forEach((n) => take(byName.get(normToolName(n))));
  const visible = new Set(order.slice(0, budget));
  return { active: true, visible, deferred: state.tools.filter((t) => !visible.has(t.name)).map((t) => t.name) };
}

/** Remember a tool the run called (it stays offered). */
export function markUsed(state, name) {
  const used = state.tools_used || (state.tools_used = []);
  if (!used.includes(name)) used.push(name);
  if (used.length > MAX_USED) used.shift();
}

export function findToolsOffer() {
  return {
    name: FIND_TOOLS, kind: 'domain', function_path: null,
    description: 'Search the tools that are not offered right now (their names are listed in the system prompt). Returns matching names with a one-line description and loads them, so you can call them in your next step.',
    schema: {
      type: 'object',
      properties: { query: { type: 'string', description: 'What you need to do, in a few words (e.g. "send mail", "list events"), or select:name1,name2 for exact names.' } },
      required: ['query'],
    },
  };
}

const oneLine = (s) => String(s || '').replace(/\s+/g, ' ').trim().slice(0, 140);

/** Answer a `find-tools` call; loads the matches. */
export function findToolsResult(state, args) {
  const query = String((args && args.query) || '').trim();
  const d = deferralOf(state);
  const pool = d.active ? state.tools.filter((t) => !d.visible.has(t.name)) : [];
  let hits;
  if (/^select:/i.test(query)) {
    const want = query.slice(7).split(',').map((s) => normToolName(s.trim())).filter(Boolean);
    hits = pool.filter((t) => want.includes(normToolName(t.name)));
  } else {
    const words = query.toLowerCase().split(/[^a-z0-9]+/).filter((w) => w.length > 1);
    hits = pool
      .map((t) => {
        const name = t.name.toLowerCase().replace(/[-_]/g, ' ');
        const desc = String(t.description || '').toLowerCase();
        const score = words.reduce((s, w) => s + (name.includes(w) ? 3 : 0) + (desc.includes(w) ? 1 : 0), 0);
        return { t, score };
      })
      .filter((x) => x.score > 0)
      .sort((a, b) => b.score - a.score)
      .map((x) => x.t);
  }
  hits = hits.slice(0, MAX_MATCHES);
  const loaded = state.tools_loaded || (state.tools_loaded = []);
  for (const t of hits) if (!loaded.includes(t.name)) loaded.push(t.name);
  while (loaded.length > MAX_LOADED) loaded.shift();
  return {
    status: 'ok',
    loaded: hits.map((t) => ({ name: t.name, description: oneLine(t.description) })),
    ...(hits.length ? { note: 'These tools are loaded; call them now.' } : { note: 'Nothing matched. Try other words, or select:<exact name>.' }),
  };
}
