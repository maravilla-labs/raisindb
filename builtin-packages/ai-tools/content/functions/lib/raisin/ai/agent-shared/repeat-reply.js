/**
 * Spotting a model turn that only says again what the last assistant message
 * already said. PURE: no host calls.
 *
 * A model that has lost the thread (a long history ending in an assistant
 * summary, a "please continue" from the person) can answer with that summary
 * word for word, and a text-only turn finishes the run, so the person is stuck
 * in a loop. The model-turn function measures it (it holds the history); the
 * reducer decides what to do about it.
 */

/** Below this many normalized characters a repeat is just a short answer ("Done."), not a loop. */
export const MIN_REPEAT_CHARS = 40;
export const REPEAT_SIMILARITY = 0.9;

/** Lowercase words only: markdown marks, punctuation and whitespace removed. */
export function normalizeReply(text) {
  return String(text || '')
    .toLowerCase()
    .replace(/[`*_#>~|\\[\]()]/g, ' ')
    .replace(/[^\p{L}\p{N}\s]/gu, ' ')
    .replace(/\s+/g, ' ')
    .trim();
}

function bigrams(words) {
  if (words.length < 2) return words.slice();
  const out = [];
  for (let i = 0; i < words.length - 1; i++) out.push(`${words[i]} ${words[i + 1]}`);
  return out;
}

/** Dice coefficient over word bigrams (multiset), 0..1. */
export function replySimilarity(a, b) {
  const x = normalizeReply(a);
  const y = normalizeReply(b);
  if (!x || !y) return 0;
  if (x === y) return 1;
  const ga = bigrams(x.split(' '));
  const gb = bigrams(y.split(' '));
  const counts = new Map();
  for (const g of ga) counts.set(g, (counts.get(g) || 0) + 1);
  let common = 0;
  for (const g of gb) {
    const n = counts.get(g);
    if (n) {
      common += 1;
      counts.set(g, n - 1);
    }
  }
  return (2 * common) / (ga.length + gb.length);
}

/** Whether `text` repeats `previous` (long enough to be a loop, near-identical). */
export function repeatsReply(text, previous) {
  if (normalizeReply(text).length < MIN_REPEAT_CHARS) return false;
  return replySimilarity(text, previous) >= REPEAT_SIMILARITY;
}

/** The text of the last assistant message in a provider message list, or null. */
export function lastAssistantText(messages) {
  if (!Array.isArray(messages)) return null;
  for (let i = messages.length - 1; i >= 0; i--) {
    const m = messages[i];
    if (!m || m.role !== 'assistant') continue;
    const c = m.content;
    const text = typeof c === 'string' ? c
      : Array.isArray(c) ? c.map((p) => (p && typeof p.text === 'string' ? p.text : '')).join(' ') : '';
    if (text.trim()) return text;
  }
  return null;
}
