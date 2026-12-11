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
