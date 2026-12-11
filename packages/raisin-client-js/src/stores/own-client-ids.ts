/**
 * Which `client_id`s THIS browser tab sent, per conversation.
 *
 * A `client_tool_call` is answered only by the tab whose message started the
 * turn. An app may replace its {@link ConversationStore} (reconnect, switching
 * conversation, reload) while a run is still waiting on that tab, so ownership
 * must outlive the store instance. `sessionStorage` is per tab by definition
 * and survives a reload; without it (SSR, Node, blocked storage) a per-process
 * memory map keeps the same-tab guarantee for replaced stores.
 */

const KEY_PREFIX = 'raisin:client-ids:';
/** Newest ids kept per conversation. */
export const MAX_OWN_CLIENT_IDS = 50;

const memory = new Map<string, string[]>();

function storage(): Storage | null {
  try {
    const s = (globalThis as { sessionStorage?: Storage }).sessionStorage;
    return s ?? null;
  } catch {
    return null; // access can throw (blocked storage)
  }
}

function read(conversationPath: string): string[] {
  const s = storage();
  if (s) {
    try {
      const raw = s.getItem(KEY_PREFIX + conversationPath);
      if (raw) {
        const parsed = JSON.parse(raw);
        if (Array.isArray(parsed)) return parsed.filter((x): x is string => typeof x === 'string');
      }
      return [];
    } catch {
      /* fall through to memory */
    }
  }
  return memory.get(conversationPath) ?? [];
}

export function loadOwnClientIds(conversationPath: string): Set<string> {
  return new Set(read(conversationPath));
}

export function rememberOwnClientId(conversationPath: string, clientId: string): void {
  const ids = read(conversationPath).filter((x) => x !== clientId);
  ids.push(clientId);
  const bounded = ids.slice(-MAX_OWN_CLIENT_IDS);
  memory.set(conversationPath, bounded);
  const s = storage();
  if (!s) return;
  try {
    s.setItem(KEY_PREFIX + conversationPath, JSON.stringify(bounded));
  } catch {
    /* quota or blocked: memory still holds it */
  }
}

/**
 * Client calls this tab has started executing, shared by every store in the
 * tab so a replaced store never runs a call its predecessor already took
 * (a mutating tool must not run twice). Memory only: after a reload nothing
 * is running, and the run log says whether the call is still open.
 */
const takenCalls = new Set<string>();

/** True the first time a call id is claimed in this tab. */
export function claimClientCall(runId: string, callId: string): boolean {
  const key = `${runId}|${callId}`;
  if (takenCalls.has(key)) return false;
  takenCalls.add(key);
  return true;
}

/** Test hook. */
export function resetOwnClientIdState(): void {
  memory.clear();
  takenCalls.clear();
}
