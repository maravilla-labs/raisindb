/**
 * Context preload in the reducer: the calls `input.preload` names (resolved at
 * run creation, see agent-shared/context-preload.js) run as ordinary tool calls
 * before the first model turn. They go through the same queue, core executes
 * them as the run's principal, and the tool must be one the agent has. The
 * model-turn function writes them into the transcript as an assistant
 * tool-call message (facts.preloaded), so they read as if the model had called
 * them. A failed call is just a recorded result.
 *
 * PURE (deterministic execution policy).
 */

import { findTool, fingerprint, note } from './state.js';
import { actionLabel } from './plan.js';
import { markUsed } from './deferred.js';

export const PRELOAD_OP = 'preload';

export function queuePreloads(state) {
  const list = Array.isArray(state.preload) ? state.preload : [];
  const calls = [];
  list.slice(0, 2).forEach((p, i) => {
    const tool = p && findTool(state, p.tool);
    if (!tool || tool.kind === 'domain') {
      note(state, 'preload_skipped', `context preload: '${p && p.tool}' is not a tool of this agent`, 'warning');
      return;
    }
    const args = p.args && typeof p.args === 'object' ? p.args : {};
    const call_id = `preload-${i}`;
    markUsed(state, tool.name);
    state.queue.push({
      call_id, name: tool.name, function_path: tool.function_path, args,
      mutating: tool.mutating, replay_safe: tool.replay_safe, fp: fingerprint(tool.name, args), preload: true, label: actionLabel(null, tool.name),
    });
    calls.push({ call_id, name: tool.name, args });
  });
  if (calls.length) {
    state.last_turn = { op_id: PRELOAD_OP, calls: calls.map((c) => c.call_id) };
    state.preloaded = calls;
  }
  return calls.length;
}
