/**
 * Reasoning ("thinking") text a model turn keeps on the transcript.
 */

/** The most reasoning text kept per thought node. */
export const MAX_THOUGHT_CHARS = 20000;

/** Cap reasoning text for storage, marking the cut. */
export function capThought(text) {
  const t = String(text || '');
  return t.length > MAX_THOUGHT_CHARS ? `${t.slice(0, MAX_THOUGHT_CHARS)}\n[reasoning truncated]` : t;
}

/**
 * Whether this agent's reasoning may be shown (streamed and saved).
 *
 * Reasoning can quote what tools returned under the AGENT's identity, which may
 * be more than the person chatting may read. So:
 *  - `show_reasoning` set explicitly (boolean) always wins;
 *  - otherwise it is shown only when `thinking_enabled` is not false AND the
 *    agent runs as the person (`execution_context` unset or "user").
 * An agent running as `agent` or `system` shows reasoning only with an explicit
 * `show_reasoning: true`.
 */
export function showReasoning(agentProps) {
  const p = agentProps || {};
  if (typeof p.show_reasoning === 'boolean') return p.show_reasoning;
  if (p.thinking_enabled === false) return false;
  const ctx = p.execution_context;
  return ctx === undefined || ctx === null || ctx === '' || ctx === 'user';
}
