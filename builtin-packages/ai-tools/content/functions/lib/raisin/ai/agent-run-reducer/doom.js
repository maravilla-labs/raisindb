/**
 * Doom-loop guard (the one brake of a coding agent, like opencode's `doom_loop` permission): when the last N tool
 * calls of a run are the SAME tool and all FAILED the same way, the run does not take another model turn; it asks the
 * person whether to continue. "Same way" = the same error message, or identical canonical arguments.
 *
 * PURE. The question reuses the `ask_user` wait (`state.question`, `request_open`), flagged `doom: true`, so every
 * client that renders an ask-user wait renders this one. Engine strings are English; the client renders the question.
 */

import { fingerprint, note } from './state.js';

export const DOOM_LOOP_DEFAULT = 3;
export const DOOM_CONTINUE = 'continue';
export const DOOM_STOP = 'stop';

/** The error text of a failed tool result's content, or '' when it did not fail. */
export function failureMessage(content, envStatus) {
  const c = content && typeof content === 'object' ? content : {};
  const e = c.error;
  const failed = envStatus && envStatus !== 'succeeded'
    ? true
    : c.ok === false || c.success === false || c.status === 'failed' || !!(e && (typeof e === 'string' || typeof e === 'object'));
  if (!failed) return null;
  let msg = '';
  if (typeof e === 'string') msg = e;
  else if (e && typeof e === 'object') msg = e.message || e.code || JSON.stringify(e);
  else if (typeof c.message === 'string') msg = c.message;
  else if (c.result && typeof c.result === 'object' && c.result.error) return failureMessage(c.result, 'succeeded') || 'the tool failed';
  return String(msg || 'the tool failed').replace(/\s+/g, ' ').trim().slice(0, 300);
}

/**
 * Record one tool outcome. Returns true when the guard trips (the caller then leaves `state.question` for dispatchNext
 * to open). `message` is null for a success, which resets the streak.
 */
export function recordToolOutcome(state, toolName, args, message) {
  const limit = Number.isFinite(state.cfg.doom_loop_limit) ? state.cfg.doom_loop_limit : DOOM_LOOP_DEFAULT;
  if (message === null || message === undefined) {
    state.doom = null;
    return false;
  }
  const fp = fingerprint(toolName, args);
  const d = state.doom;
  const same = d && d.tool === toolName && (d.message === message || d.fp === fp);
  state.doom = same
    ? { tool: toolName, message, fp, count: d.count + 1 }
    : { tool: toolName, message, fp, count: 1 };
  if (limit <= 0 || state.doom.count < limit || state.question) return false;
  const text = `The agent tried ${toolName} ${state.doom.count} times and got the same error: ${message}. Continue trying, or stop?`;
  state.question = { call_id: null, text, choices: [DOOM_CONTINUE, DOOM_STOP], request_open: false, doom: true };
  note(state, 'doom_loop', `${toolName} failed ${state.doom.count} times in a row with the same error`, 'warning');
  return true;
}

/** The person's answer: anything but a stop continues (a chat message instead of an answer also continues). */
export function doomWantsStop(value) {
  const t = String(value === undefined || value === null ? '' : (typeof value === 'object' ? (value.text || value.value || value.answer || '') : value)).trim().toLowerCase();
  return t === DOOM_STOP || t === 'no' || t === 'cancel' || t.startsWith('stop');
}

/** The streak starts over (the person said continue, or wrote in the chat). */
export function resetDoom(state) {
  state.doom = null;
}
