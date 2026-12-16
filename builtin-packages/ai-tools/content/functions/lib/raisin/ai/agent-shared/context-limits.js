/**
 * Context-fill math, result capping and the checkpoint template. Pure: no
 * `raisin.*`, so it is unit-tested directly.
 *
 * - The window: agent property `context_window_tokens` (default 128000).
 * - Compact when the NEXT request would leave less than max(16000 tokens,
 *   15% of the window) free, that is at ~85% fill.
 * - A tool result enters history at most `tool_result_cap_chars` (default
 *   40000, ~10k tokens): head and tail kept, a marker says what was cut.
 *   Errors included. What was streamed live to the UI is never touched.
 * - The checkpoint: one fixed template, merged into the previous one.
 */

export const DEFAULT_WINDOW_TOKENS = 128000;
export const MIN_FREE_TOKENS = 16000;
export const FREE_RATIO = 0.15;
export const DEFAULT_RESULT_CAP_CHARS = 40000;
export const CHARS_PER_TOKEN = 4;
const REQUEST_CHAR_CAP = 1500;
const REQUESTS_KEPT = 8;
const REQUESTS_TOTAL_CHARS = 8000;

export function contextWindow(agentProps = {}) {
  const w = Number(agentProps.context_window_tokens);
  return w > 0 ? Math.floor(w) : DEFAULT_WINDOW_TOKENS;
}

/** The fill (in tokens) past which the next request must be compacted first. */
export function fillLimit(agentProps = {}) {
  const w = contextWindow(agentProps);
  const free = Math.max(MIN_FREE_TOKENS, Math.floor(w * FREE_RATIO));
  return Math.max(Math.floor(w * 0.5), w - free);
}

/** True when `tokens` (plus tool definitions) would exceed the fill limit. */
export function overFillLimit(tokens, agentProps = {}, extraTokens = 0) {
  return (Number(tokens) || 0) + (Number(extraTokens) || 0) > fillLimit(agentProps);
}

/** Tokens of a JSON-able value (the tool definitions a request carries). */
export function jsonTokens(value) {
  if (!value) return 0;
  try { return Math.ceil(JSON.stringify(value).length / CHARS_PER_TOKEN); } catch (_) { return 0; }
}

/** True when the agent EXPLICITLY set a message-count threshold (the old trigger). */
export function explicitMessageThreshold(agentProps = {}) {
  const t = Number(agentProps.compact_threshold_messages);
  return t > 0 ? Math.floor(t) : 0;
}

export function resultCapChars(agentProps = {}) {
  const c = Number(agentProps.tool_result_cap_chars);
  return c > 0 ? Math.floor(c) : DEFAULT_RESULT_CAP_CHARS;
}

/** Tools whose result is the agent's own instructions: never capped or offloaded. */
export function isUncappedTool(name) {
  return /(^|[_-])load[_-]skill$/.test(String(name || ''));
}

/** Keep the head and the tail of a long text; say how much was cut. */
export function capText(text, maxChars) {
  const s = typeof text === 'string' ? text : String(text ?? '');
  if (!(maxChars > 0) || s.length <= maxChars) return s;
  const head = Math.floor(maxChars * 0.7);
  const tail = Math.max(0, maxChars - head);
  const omitted = s.length - head - tail;
  return `${s.slice(0, head)}\n[cut: ${omitted} chars omitted]\n${tail ? s.slice(s.length - tail) : ''}`;
}

/**
 * How many of the newest messages to keep when compacting by FILL: the
 * newest messages whose sizes (tokens) fit `keepTokens`, at least one, and
 * at least one message is always compacted.
 */
export function keepCountByTokens(sizes, keepTokens) {
  const n = sizes.length;
  if (n <= 1) return n;
  let used = 0;
  let keep = 0;
  for (let i = n - 1; i >= 0; i -= 1) {
    used += sizes[i];
    if (used > keepTokens && keep >= 1) break;
    keep += 1;
  }
  return Math.min(Math.max(1, keep), n - 1);
}

/** The person's own requests among messages, verbatim, oldest first. */
export function personRequests(messages, textOf) {
  const out = [];
  for (const m of messages) {
    if ((m.properties?.role || 'user') !== 'user') continue;
    const t = textOf(m.properties);
    if (t) out.push(t.length > REQUEST_CHAR_CAP ? `${t.slice(0, REQUEST_CHAR_CAP)} [cut]` : t);
  }
  return out;
}

/** Merge earlier requests with new ones; newest LAST in storage, capped. */
export function mergeRequests(previous, fresh) {
  const all = [...(Array.isArray(previous) ? previous : []), ...fresh].filter((x) => typeof x === 'string' && x);
  let kept = all.slice(-REQUESTS_KEPT);
  let total = 0;
  const out = [];
  for (let i = kept.length - 1; i >= 0; i -= 1) {
    total += kept[i].length;
    if (total > REQUESTS_TOTAL_CHARS && out.length) break;
    out.unshift(kept[i]);
  }
  return out;
}

export const CHECKPOINT_TEMPLATE = [
  '## Objective',
  '## Decisions',
  '## Work state',
  '- Completed:',
  '- Active:',
  '- Blocked:',
  '## Next move',
  '## Relevant items (paths, ids, names of what was read or written)',
  '## Important context',
].join('\n');

export const SUMMARIZE_SYSTEM_PROMPT = [
  'You are compacting your own working memory so you can continue the task after older messages are dropped.',
  'The user message holds a transcript and, if there is one, the PREVIOUS CHECKPOINT. Produce the UPDATED checkpoint:',
  'merge the previous checkpoint with what happened since; keep what is still true, drop what is resolved, never invent.',
  'Use exactly this template and keep every heading:',
  CHECKPOINT_TEMPLATE,
  'Keep concrete facts: names, numbers, exact paths and ids of anything written, errors and what fixed them, open questions.',
  'Respond with the checkpoint only, no preamble. The person\'s own requests are kept separately, word for word; do not repeat them.',
].join('\n');

/** The checkpoint as ONE block of text for the system message (newest request first). */
export function renderCheckpoint({ summary, requests, checkpoint }) {
  const parts = ['## Checkpoint (older messages were compacted)'];
  if (Array.isArray(requests) && requests.length) {
    parts.push('### What the person asked, in their own words (newest first)');
    for (let i = requests.length - 1; i >= 0; i -= 1) parts.push(`- ${String(requests[i]).replace(/\n/g, '\n  ')}`);
  }
  if (summary) parts.push(String(summary));
  if (checkpoint && typeof checkpoint === 'object') {
    parts.push(`### Run facts at compaction (from the runtime)\n${JSON.stringify(checkpoint).slice(0, 8000)}`);
  }
  return parts.join('\n\n');
}

/** Provider error text that means "the request was larger than the window". */
export function isContextLengthError(err) {
  const text = String((err && err.message) || err || '');
  return /context[_ -]?(length|window)|maximum context|prompt is too long|input is too long|too many tokens|exceeds? (the )?(model'?s? )?(max|context|limit)|reduce the length|token limit|context_length_exceeded/i.test(text);
}

/** Merge extra system text into the ONE leading system message. */
export function joinIntoSystem(messages, extra) {
  if (!extra) return messages;
  if (messages.length && messages[0].role === 'system' && typeof messages[0].content === 'string') {
    return [{ ...messages[0], content: `${messages[0].content}\n\n${extra}` }, ...messages.slice(1)];
  }
  return [{ role: 'system', content: extra }, ...messages];
}
