/**
 * What the person sees of ONE model turn besides its tool steps: the model's
 * reasoning (dimmed, collapsed in the client) and the interim words it wrote
 * next to its tool calls. Both reach the person through the agent's outbox, the
 * same way the tool-step copy and the final answer do, in the order they
 * happened: thoughts, then the interim text, then (later, when each call
 * finishes) the `ai_tool_call` steps.
 *
 * Also the per-call duration, read from the run's durable operation events.
 *
 * PLAIN JS for QuickJS: no Intl, no Buffer.
 */

import { sendAgentOutboxMessage } from './outbox.js';
import { capThought } from './thoughts.js';
import { toolCallMirrorSlug } from './run-names.js';
import { log } from './logger.js';

/** Most reasoning characters the person's copy of one thought carries. */
export const MIRROR_THOUGHT_CHARS = 4000;
/** Most thoughts mirrored per turn. */
export const MIRROR_THOUGHTS_PER_TURN = 3;

const runKey = (runId) => String(runId || 'run').replace(/[^A-Za-z0-9]/g, '') || 'run';
const opKey = (operationId) => {
  const m = /\/op\/(\d+)$/.exec(String(operationId || ''));
  return m ? m[1] : String(operationId || '0').replace(/[^A-Za-z0-9]/g, '').slice(-12) || '0';
};

/**
 * Mirror a turn's reasoning and interim text to the person. Idempotent (names
 * come from the run and operation), never throws. `thinking` is only passed
 * when the agent's reasoning may be shown. Interim text is mirrored only for a
 * turn that also makes tool calls: a text-only turn IS the answer, which the
 * run's final projection delivers.
 */
export async function mirrorTurnNarration(ctx, outboxCtx, output, thinking) {
  if (!outboxCtx || !output) return 0;
  const base = `${runKey(ctx.runId)}-${opKey(ctx.operationId)}`;
  const start = Date.now();
  let n = 0;
  const thoughts = (Array.isArray(thinking) ? thinking : []).filter((t) => typeof t === 'string' && t.trim());
  for (let i = 0; i < thoughts.length && i < MIRROR_THOUGHTS_PER_TURN; i++) {
    try {
      await sendAgentOutboxMessage(ctx.workspace, outboxCtx, capThought(thoughts[i], MIRROR_THOUGHT_CHARS), 'ai_thought',
        { thought_type: 'reasoning', run_id: ctx.runId, operation_id: ctx.operationId },
        { slug: `msg-ai_thought-${base}-${i}`, created_at: new Date(start + n).toISOString() });
      n += 1;
    } catch (err) {
      log.warn('run-turn-mirror', 'Could not mirror a thought', { error: String(err && err.message) });
    }
  }
  const text = String((output.message && output.message.text) || '').trim();
  const calls = Array.isArray(output.tool_calls) ? output.tool_calls : [];
  if (text && calls.length) {
    try {
      await sendAgentOutboxMessage(ctx.workspace, outboxCtx, text, 'chat',
        { interim: true, finish_reason: 'tool_calls', run_id: ctx.runId, operation_id: ctx.operationId },
        { slug: `msg-chat-${base}-interim`, created_at: new Date(start + n).toISOString() });
      n += 1;
    } catch (err) {
      log.warn('run-turn-mirror', 'Could not mirror interim text', { error: String(err && err.message) });
    }
  }
  return n;
}

/**
 * Begin-to-finish milliseconds per tool call id, from the run's durable
 * `operation_started` / `operation_completed` events (`at_ms` is the commit
 * time). Best effort: `{}` when the events cannot be read.
 */
export async function callDurations(runId, callIds) {
  const want = new Set(callIds);
  const out = {};
  if (!want.size || typeof raisin === 'undefined' || !raisin.agentRuns || typeof raisin.agentRuns.events !== 'function') return out;
  const started = {};
  const LIMIT = 1000;
  try {
    let after = 0;
    for (let page = 0; page < 20; page++) {
      const events = await raisin.agentRuns.events({ run_id: runId, after_seq: after, limit: LIMIT });
      if (!Array.isArray(events) || !events.length) break;
      for (const ev of events) {
        const k = ev.kind || {};
        const id = k.for_call_id;
        if (!id || !want.has(id)) continue;
        if (k.type === 'operation_started') started[id] = Number(ev.at_ms);
        else if (k.type === 'operation_completed' && started[id] !== undefined && Number.isFinite(Number(ev.at_ms))) {
          out[id] = Math.max(0, Number(ev.at_ms) - started[id]);
        }
      }
      after = events[events.length - 1].seq;
      if (events.length < LIMIT) break;
    }
  } catch (err) {
    log.warn('run-turn-mirror', 'Could not read operation events for durations', { error: String(err && err.message) });
  }
  return out;
}

export { toolCallMirrorSlug };
