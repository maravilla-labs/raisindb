/**
 * Every agent conversation runs as an AgentRun.
 *
 * A user message either STARTS a run (one live run per conversation — core
 * admits one per subject) or STEERS the live one: the message is already in
 * the transcript, and the steer tells the runtime to feed it to the loop at
 * the next safe boundary. The message records which, and the UI is told —
 * queued now, consumed when a model turn reads it.
 *
 * What the run is given at create: the agent's tools as a compact list (the
 * reducer offers them; core executes them as the run's principal), the
 * execution-mode config, the conversation context tools expect, and the open
 * plan of an earlier run so a plan survives across user turns.
 */

import { resolvePreloads } from './context-preload.js';
import { log } from './logger.js';
import { emitConversationEvent } from './streaming.js';
import { resolveRunTools } from './run-tools.js';
import { latestOpenPlan } from './run-plan-card.js';
import { DEFAULT_RUN_REDUCER, DEFAULT_MODEL_TURN_FUNCTION } from './run-names.js';
import { getEffectiveExecutionMode, planApprovalOptional, requiresPlanApproval } from './utils.js';
import { clientInputOf } from './client-tools.js';
import { runIdOfChat, getRun, isTerminal, controlRun, commandFor } from './run-control.js';

const nowIso = () => new Date().toISOString();

/** Default budgets: generous, and a pause (not a failure) when exceeded. */
export const DEFAULT_RUN_BUDGETS = Object.freeze({
  max_model_calls: 60,
  max_operations: 300,
  max_consecutive_op_failures: 8,
  max_wall_ms: 60 * 60 * 1000,
  on_exceeded: 'pause',
});

/** An anonymous visitor session's participant id (`visitor:<key>`). */
export function isVisitor(senderId) {
  return typeof senderId === 'string' && senderId.startsWith('visitor:');
}

/**
 * Tools that keep state PER ACTING PERSON, or act as the system on the run's
 * behalf. A visitor is nobody in particular and outlives none of that state
 * (its session is purged), so these are not offered in a visitor's run even
 * when the agent lists them. Everything else runs under the agent's anonymous
 * tool grant (core: `agent_auth::resolve_agent_context`).
 */
export const VISITOR_EXCLUDED_TOOLS = Object.freeze([
  '/lib/raisin/ai/remember',
  '/lib/raisin/ai/forget',
  '/lib/raisin/ai/read-user-context',
  '/lib/raisin/ai/spawn-agent',
  '/lib/raisin/ai/delegate-task',
  '/lib/raisin/ai/message-agent',
  '/lib/raisin/ai/wait-for-agents',
  '/lib/raisin/ai/interrupt-agent',
  '/lib/raisin/ai/inspect-agent',
  '/lib/raisin/ai/get-delegation-status',
]);

/** The agent's anonymous settings block (`anonymous: {...}`), or {}. */
export function anonymousConfig(agentProps) {
  const a = agentProps && agentProps.anonymous;
  return a && typeof a === 'object' ? a : {};
}

/**
 * The run budgets of a visitor's turn: the ordinary budgets, capped by what is
 * left of the conversation's token budget (`anonymous.max_conversation_tokens`
 * against the running `total_tokens_used` on the agent's copy of the chat).
 * Exceeding it FAILS the run: a paused run would be resumed, with raised
 * budgets, by the visitor's next message.
 */
export function visitorBudgets(base, agentProps, chat) {
  const cfg = anonymousConfig(agentProps);
  const out = { ...base, on_exceeded: 'fail' };
  const cap = Number(cfg.max_conversation_tokens);
  if (Number.isFinite(cap) && cap > 0) {
    const used = Number(chat && chat.properties && chat.properties.total_tokens_used) || 0;
    const left = Math.max(1, Math.floor(cap - used));
    out.max_total_tokens = out.max_total_tokens ? Math.min(out.max_total_tokens, left) : left;
  }
  const calls = Number(cfg.max_model_calls_per_turn);
  if (Number.isFinite(calls) && calls > 0) {
    out.max_model_calls = Math.min(out.max_model_calls || calls, Math.floor(calls));
  }
  return out;
}

function preloadsOf(agentProps, message) {
  const list = resolvePreloads(agentProps.context_preload, messageText(message));
  return list.length ? { preload: list } : {};
}

function messageText(message) {
  const p = (message && message.properties) || {};
  if (typeof p.content === 'string' && p.content.trim()) return p.content.trim();
  if (typeof p.body === 'string') return p.body.trim();
  if (p.body && typeof p.body === 'object') return String(p.body.content || p.body.message_text || '').trim();
  return '';
}

/**
 * The IDENTITY a sender id names. Messages carry the sender's user NODE (its id
 * or home path); a run's principal acts for an identity (the JWT `sub`), which
 * is what core resolves permissions for and what the person's own API calls
 * authenticate as — so a person can read and control the run made for them.
 */
export async function identityOf(senderId) {
  const id = typeof senderId === 'string' ? senderId.trim() : '';
  if (!id) return null;
  try {
    const byPath = id.startsWith('/');
    const res = await raisin.sql.query(
      `SELECT properties->>'user_id' AS uid FROM 'raisin:access_control' WHERE node_type = 'raisin:User' AND ${byPath ? 'path' : 'id'} = $1`,
      [id],
    );
    const rows = Array.isArray(res) ? res : (res && res.rows) || [];
    const uid = rows[0] && rows[0].uid;
    return typeof uid === 'string' && uid ? uid : id;
  } catch (_) {
    return id;
  }
}

/**
 * THE RUN'S GRANT: the agent node's `node_dev.roots` — `{workspace, path, ops}`
 * working roots. Core narrows every node-development call the run's tools
 * make by `executor_config.node_dev.roots` on the run RECORD (never by tool
 * arguments), and the reducer sees the same roots in `input.config.node_dev`
 * so it can refuse a plan that reaches outside them before anything runs.
 * `null` when the agent declares none.
 */
export function nodeDevGrant(agentProps) {
  const roots = agentProps && agentProps.node_dev && agentProps.node_dev.roots;
  if (!Array.isArray(roots)) return null;
  const clean = roots
    .filter((r) => r && typeof r === 'object' && typeof r.workspace === 'string' && r.workspace.trim())
    .map((r) => ({
      workspace: r.workspace.trim(),
      path: typeof r.path === 'string' && r.path.trim() ? r.path.trim() : '/',
      ...(Array.isArray(r.ops) ? { ops: r.ops.filter((o) => typeof o === 'string') } : {}),
    }));
  return clean.length ? { roots: clean } : null;
}

/** Functions under this path are the harness's own (plans, questions, memory, the transcript): they never run on a sandbox. */
const SANDBOX_HARNESS_PREFIX = '/lib/raisin/ai/';

/**
 * The tools of an agent that run on its sandbox branch (`agent_sandbox/<agent
 * key>`): exactly the function paths in the agent's `sandbox_tools` list that
 * are also among the run's resolved function tools. Every other tool, the
 * agent's normal ones included, keeps applying its changes on the
 * conversation's branch. The BRANCH is not named here; the engine derives it
 * from the run's agent, so a run can only reach its own agent's sandbox. The
 * harness's own functions are never routed, and a visitor's run never gets a
 * sandbox. Null = no routing.
 */
export function toolSandbox(agentProps, tools, visitor) {
  if (visitor || !agentProps || !Array.isArray(agentProps.sandbox_tools) || !agentProps.sandbox_tools.length) return null;
  const wanted = new Set(agentProps.sandbox_tools.filter((p) => typeof p === 'string' && p));
  const paths = [];
  for (const t of Array.isArray(tools) ? tools : []) {
    const p = t && t.kind === 'function' && typeof t.function_path === 'string' ? t.function_path : '';
    if (p && wanted.has(p) && !p.startsWith(SANDBOX_HARNESS_PREFIX) && !paths.includes(p)) paths.push(p);
  }
  return paths.length ? { tools: paths } : null;
}

export function buildCreateRequest({ workspace, chatPath, chat, message, agentProps, agentRef, tools, plan, senderId, actingUser }) {
  const mode = getEffectiveExecutionMode(agentProps.execution_mode);
  const visitor = isVisitor(senderId);
  // A visitor's run gets no node-development roots: those are the agent's
  // working grant for its operators, not for the open internet.
  const grant = visitor ? null : nodeDevGrant(agentProps);
  const agentName = chatPath.split('/')[2] || null;
  const sandbox = toolSandbox(agentProps, tools, visitor);
  const baseBudgets = { ...DEFAULT_RUN_BUDGETS, ...(agentProps.run_budgets && typeof agentProps.run_budgets === 'object' ? agentProps.run_budgets : {}) };
  return {
    subject: { workspace, path: chatPath, ...(chat && chat.id ? { node_id: chat.id } : {}) },
    input: {
      text: messageText(message),
      message_path: message.path,
      tools,
      plan: plan || null,
      // What the person has open, run as tool calls before the first model turn (context-preload.js).
      ...(preloadsOf(agentProps, message) ),
      // Browser tools the page offers this turn (+ the agent's policy) and the
      // message's files; see client-tools.js.
      ...clientInputOf(message, agentProps),
      config: {
        execution_mode: mode,
        requires_approval: requiresPlanApproval(mode) && tools.some((t) => t.domain_op === 'plan.create'),
        approval_optional: planApprovalOptional(mode) && tools.some((t) => t.domain_op === 'plan.create'),
        ...(Number(agentProps.max_tools) > 0 ? { max_tools: Math.floor(Number(agentProps.max_tools)) } : {}),
        ...(agentProps.run_config && typeof agentProps.run_config === 'object' ? agentProps.run_config : {}),
        ...(grant ? { node_dev: grant } : {}),
      },
      context: { workspace, chat_path: chatPath, agent_name: agentName, sender_id: senderId || null },
    },
    reducer: { function_path: agentProps.run_reducer || DEFAULT_RUN_REDUCER },
    agent_ref: agentRef,
    as_agent: agentRef,
    ...((actingUser || senderId) ? { on_behalf_of: actingUser || senderId } : {}),
    create_key: `msg:${message.id || message.path}`,
    budgets: visitor ? visitorBudgets(baseBudgets, agentProps, chat) : baseBudgets,
    executor_config: {
      ...(grant ? { node_dev: grant } : {}),
      ...(sandbox ? { tool_sandbox: sandbox } : {}),
      model_turn_function: agentProps.model_turn_function || DEFAULT_MODEL_TURN_FUNCTION,
      workspace,
      chat_path: chatPath,
    },
  };
}

/**
 * Stamp the live run on BOTH sides of the conversation. The person's copy is
 * what their UI reads — a plain read of their own node, no lookup through the
 * agent's side (which row-level security rightly hides from them).
 */
async function markChatRun(workspace, chatPath, chat, runId) {
  await markMessage(workspace, chatPath, { active_agent_run_id: runId });
  const humanPath = chat && chat.properties && chat.properties.human_sender_path;
  if (workspace === 'ai' && humanPath) {
    const mirror = `${humanPath}/inbox/chats/${chatPath.split('/').pop()}`;
    await markMessage('raisin:access_control', mirror, { active_agent_run_id: runId });
  }
}

async function markMessage(workspace, path, props) {
  for (const [k, v] of Object.entries(props)) {
    try {
      await raisin.nodes.updateProperty(workspace, path, k, v);
    } catch (err) {
      log.warn('run-entry', 'Could not mark message', { path, key: k, error: String(err && err.message) });
    }
  }
}

/** Budgets raised past what a paused run has used, for a user's "continue". */
function raisedBudgets(view) {
  const b = (view && view.run && view.run.budgets) || {};
  const u = (view && view.run && view.run.usage) || {};
  const plus = (limit, used, step) => (limit ? Math.max(limit, (used || 0) + step) : limit);
  return {
    ...b,
    max_model_calls: plus(b.max_model_calls, u.model_calls, DEFAULT_RUN_BUDGETS.max_model_calls),
    max_operations: plus(b.max_operations, u.operations, DEFAULT_RUN_BUDGETS.max_operations),
    max_total_tokens: b.max_total_tokens ? b.max_total_tokens * 2 : b.max_total_tokens,
    max_wall_ms: b.max_wall_ms ? b.max_wall_ms + DEFAULT_RUN_BUDGETS.max_wall_ms : b.max_wall_ms,
  };
}

/** Steer `message` into the live run; null when the run could not take it. */
async function steer(ctx, runId, view, message, agentProps) {
  const key = message.id || message.path;
  const ack = await controlRun(runId, commandFor('steer', {
    // The page's CURRENT tools and context travel with every message: the
    // reducer replaces what it held (client-tools.js).
    input: { text: messageText(message), message_path: message.path, ...clientInputOf(message, agentProps) },
  }), `steer:${key}`);
  if (!ack || ack.ack === 'rejected') return null;
  // A paused run takes the user's message as "continue": resume it. Not for a
  // visitor: its budgets are the conversation's, and a message must not buy
  // more of them.
  if (view.status === 'paused' && !ctx.visitor) {
    await controlRun(runId, { command: 'resume', budget_increase: raisedBudgets(view) }, `resume:${key}`).catch(() => null);
  }
  await markMessage(ctx.workspace, message.path, { agent_run_id: runId, run_steer_state: 'queued' });
  await emitConversationEvent('conversation:steer_queued', {
    type: 'steer_queued', messagePath: message.path, runId, timestamp: nowIso(),
  }, ctx.chatPath, ctx.streamChannel);
  log.info('run-entry', 'Steered into the live run', { run: runId, message: message.path });
  return { mode: 'steered', run_id: runId, ack };
}

/**
 * Route one inbound user message to the conversation's run.
 * Returns `{ mode: 'created' | 'steered' | 'duplicate', run_id }`, or null when
 * the server cannot run it (no runtime, or the reducer is not installed); the
 * caller then tells the user so.
 */
export async function routeToAgentRun({
  workspace, chatPath, chat, message, agentProps, agentPath, agentWorkspace, outboxCtx, streamChannel, hasSkills,
}) {
  const humanId = (outboxCtx && outboxCtx.senderId)
    || (chat && chat.properties && chat.properties.human_sender_id) || null;
  const ctx = { workspace, chatPath, streamChannel, visitor: isVisitor(humanId) };
  const createKey = `msg:${message.id || message.path}`;
  const liveId = runIdOfChat(chat);
  if (liveId) {
    const view = await getRun(liveId);
    if (view && !isTerminal(view)) {
      if (view.run && view.run.create_key === createKey) return { mode: 'duplicate', run_id: liveId };
      const steered = await steer(ctx, liveId, view, message, agentProps);
      if (steered) return steered;
    }
  }

  const resolved = await resolveRunTools(agentProps, { hasSkills });
  const tools = ctx.visitor
    ? resolved.tools.filter((t) => !VISITOR_EXCLUDED_TOOLS.includes(t.function_path))
    : resolved.tools;
  const plan = await latestOpenPlan(workspace, chatPath).catch(() => null);
  const senderId = (outboxCtx && outboxCtx.senderId)
    || (chat && chat.properties && chat.properties.human_sender_id)
    || (message.properties && message.properties.sender_id) || null;
  const agentRef = `${agentWorkspace}:${agentPath}`;
  const actingUser = await identityOf(senderId);
  const req = buildCreateRequest({ workspace, chatPath, chat, message, agentProps, agentRef, tools, plan, senderId, actingUser });
  let created;
  try {
    created = await raisin.agentRuns.create(req);
  } catch (err) {
    const text = String(err && err.message);
    if (/not running on this server/i.test(text)) return null;
    // The reducer is not installed: this conversation cannot run.
    if (/reducer_unavailable/i.test(text)) {
      log.error('run-entry', 'Run reducer unavailable', { reducer: req.reducer.function_path, error: text });
      return null;
    }
    throw err;
  }
  // No run came back: this server does not serve runs.
  if (!created || typeof created.run_id !== 'string') return null;
  const runId = created.run_id;

  if (!created.created) {
    // Either a redelivered trigger (this message's own run) or a live run the
    // chat node did not know about yet: steer into the latter.
    const view = await getRun(runId);
    if (view && view.run && view.run.create_key === createKey) return { mode: 'duplicate', run_id: runId };
    if (view && !isTerminal(view)) {
      const steered = await steer(ctx, runId, view, message, agentProps);
      if (steered) {
        await markChatRun(workspace, chatPath, chat, runId);
        return steered;
      }
    }
  }

  await markChatRun(workspace, chatPath, chat, runId);
  await markMessage(workspace, message.path, { agent_run_id: runId });
  await emitConversationEvent('conversation:run_started', {
    type: 'run_started', runId, messagePath: message.path, status: created.status, timestamp: nowIso(),
  }, chatPath, streamChannel);
  log.info('run-entry', 'Started agent run', { run: runId, reducer: req.reducer.function_path, tools: tools.length });
  return { mode: 'created', run_id: runId };
}
