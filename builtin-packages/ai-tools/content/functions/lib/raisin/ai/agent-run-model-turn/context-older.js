/**
 * Older tool results are shortened; the recent ones stay whole.
 *
 * Every model call re-sends the whole conversation, so a 15k-character tool
 * result read early in a run is paid for again on every later call: on prod
 * (2026-12-12) a 25-call Builder run grew from 9k to 50k input tokens a call,
 * most of it results the model had already used. As Claude Code clears old
 * tool results, the newest `keep` results stay in full and every older one
 * keeps its first `chars` characters with a note that the tool can be called
 * again. Calls, arguments and assistant text are untouched, and so are skill
 * loads: a skill is instructions for the rest of the run, not data.
 *
 * Agent properties: `recent_tool_results` (default 6) and
 * `older_tool_result_chars` (default 800; 0 switches shortening off).
 * Pure: no `raisin.*`.
 */

export const DEFAULT_RECENT_RESULTS = 6;
export const DEFAULT_OLDER_RESULT_CHARS = 800;

const KEEP_WHOLE = /(^|[_-])load[_-]skill$/;

function settings(agentProps = {}) {
  const keep = Number(agentProps.recent_tool_results);
  const chars = Number(agentProps.older_tool_result_chars);
  return {
    keep: Number.isFinite(keep) && keep >= 0 ? Math.floor(keep) : DEFAULT_RECENT_RESULTS,
    chars: Number.isFinite(chars) && chars >= 0 ? Math.floor(chars) : DEFAULT_OLDER_RESULT_CHARS,
  };
}

/** Shorten tool results older than the newest `keep`. Pairing and order are untouched. */
export function shortenOlderResults(history, agentProps) {
  const { keep, chars } = settings(agentProps);
  if (!(chars > 0)) return { history, shortened: 0 };
  let seen = 0;
  let shortened = 0;
  const out = new Array(history.length);
  for (let i = history.length - 1; i >= 0; i -= 1) {
    const e = history[i];
    if (!e || e.role !== 'tool' || typeof e.content !== 'string') {
      out[i] = e;
      continue;
    }
    seen += 1;
    if (seen <= keep || e.content.length <= chars || KEEP_WHOLE.test(String(e.name || ''))) {
      out[i] = e;
      continue;
    }
    shortened += 1;
    out[i] = {
      ...e,
      content: `${e.content.slice(0, chars)}\n[older result: ${chars} of ${e.content.length} characters kept; call the tool again if you need the rest]`,
    };
  }
  return { history: out, shortened };
}
