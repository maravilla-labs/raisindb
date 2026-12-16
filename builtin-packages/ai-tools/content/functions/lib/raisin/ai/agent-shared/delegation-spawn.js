/**
 * Spawning a child run through core (`raisin.agentRuns.spawnChild`).
 *
 * ai-tools decides WHAT the child is — the agent's delegation policy (depth,
 * fan-out, bounded parallelism, allowed agents), the narrowed tool and write
 * grant, the brief, the selected context — and writes the child's
 * conversation (its transcript). Core admits it on the parent (one commit:
 * the link, the budget reservation, the stored spawn plan), creates it, and
 * from then on owns the lineage: hand-back into the parent's mailbox, the
 * answer to a waiting tool, the cascade stop, crash repair.
 *
 * Idempotent: the spawn key is the model's `key` (or the task binding, or
 * the operation's digest), so a re-dispatched spawn gets the child it already
 * created back from core, and the conversation name derives from it too.
 */

import {
  normalizeSpawn, policyOf, agentPath, agentSlug, narrowTools, childChatName, spawnKeyOf,
  briefText, childDone, invalid, coreObjective, LIMITS, childBudgets, agentRoots, childGrant,
} from './delegation-spec.js';
import { getEffectiveExecutionMode, planApprovalOptional, requiresPlanApproval } from './utils.js';
import { actingUser, runAgent } from './run-caller.js';
import { AI_WS, requireParentRun, ensureFolders, listChildren, snapshots } from './delegation-core.js';
import { resolveRunTools } from './run-tools.js';
import { loadSkillGrant } from './skills.js';
import { attachmentsOfMessage, ATTACHMENT_WORKSPACE } from './message-images.js';
import { DEFAULT_RUN_REDUCER, DEFAULT_MODEL_TURN_FUNCTION, PROJECT_FUNCTION } from './run-names.js';

async function childSkills(agentProps) {
  return loadSkillGrant({
    agentProps,
    stepSkills: [],
    getNode: (ws, path) => raisin.nodes.get(ws, path),
    getNodeById: typeof raisin.nodes.getById === 'function' ? (ws, id) => raisin.nodes.getById(ws, id) : undefined,
    getChildren: (ws, path) => raisin.nodes.getChildren(ws, path),
  }).catch(() => []);
}

function fail(message, cls) {
  return Object.assign(new Error(message), { error_class: cls });
}

async function loadAgent(path) {
  const agent = await raisin.nodes.get('functions', path);
  if (!agent || agent.node_type !== 'raisin:AIAgent') throw fail(`not an installed agent: ${path}`, 'not_found');
  return agent;
}

/** The last `n` user/assistant messages of a conversation, text only, bounded. */
async function recentTurns(workspace, chatPath, n) {
  const rows = await raisin.sql.query(`
    SELECT path, properties, created_at FROM '${workspace}'
    WHERE CHILD_OF($1) AND node_type = 'raisin:Message'
    ORDER BY created_at DESC LIMIT ${Math.min(Math.max(Number(n) || 6, 1), LIMITS.recent_turns) * 2}
  `, [chatPath]);
  const turns = [];
  for (const r of Array.isArray(rows) ? rows : []) {
    const p = r.properties || {};
    if (p.role !== 'user' && p.role !== 'assistant') continue;
    const body = typeof p.content === 'string' ? p.content
      : typeof p.body === 'string' ? p.body : (p.body && (p.body.content || p.body.message_text)) || '';
    const text = String(body || '').trim();
    if (!text) continue;
    turns.push({ role: p.role, text: text.slice(0, LIMITS.recent_chars) });
    if (turns.length >= n) break;
  }
  return turns.reverse();
}

/**
 * The person's latest message in the delegating conversation, verbatim, with
 * references to what was attached. Messages the engine wrote itself (a brief,
 * a parent's message or redirect, a run's own steps) are not the person's.
 */
export async function latestPersonRequest(workspace, chatPath) {
  if (!chatPath) return null;
  let rows;
  try {
    rows = await raisin.sql.query(`
      SELECT path, properties, created_at FROM '${workspace}'
      WHERE CHILD_OF($1) AND node_type = 'raisin:Message'
      ORDER BY created_at DESC LIMIT 30
    `, [chatPath]);
  } catch (_) {
    return null;
  }
  for (const r of Array.isArray(rows) ? rows : []) {
    const p = r.properties || {};
    if (p.role !== 'user') continue;
    if (String(p.message_type || '').startsWith('delegation_')) continue;
    if (String(p.sender_id || '').startsWith('run:')) continue;
    const body = typeof p.content === 'string' ? p.content
      : typeof p.body === 'string' ? p.body : (p.body && (p.body.content || p.body.message_text)) || '';
    const text = String(body || '').trim();
    const attachments = attachmentsOfMessage(p).map((a) => {
      const name = a.name || String(a['raisin:ref']).split('/').pop();
      return a['raisin:workspace'] === ATTACHMENT_WORKSPACE
        ? `${name} (${a.mime_type || 'unknown type'}) at ${ATTACHMENT_WORKSPACE}:${a['raisin:ref']}`
        : `${name} (${a.mime_type || 'unknown type'})`;
    });
    if (!text && !attachments.length) continue;
    return { text: text.slice(0, LIMITS.person_request_chars), attachments, path: r.path };
  }
  return null;
}

/**
 * The selected context: core's `ContextSelection` (what the child record
 * carries) and the text of it the child's brief shows its model.
 */
async function selectContext(spec, parent) {
  if (spec.context_mode === 'recent' && parent.chatPath) {
    const turns = await recentTurns(parent.workspace, parent.chatPath, spec.recent_turns);
    const lines = turns.length
      ? ['Recent conversation of the delegating agent (most recent last):', ...turns.map((t) => `[${t.role}] ${t.text}`)]
      : [];
    if (spec.context !== null) lines.push(`Context provided by the delegating agent:\n${JSON.stringify(spec.context, null, 2)}`);
    return { selection: { mode: 'recent_turns', turns: spec.recent_turns, items: turns }, text: lines.join('\n') || null };
  }
  if (spec.context_mode === 'snapshot') {
    // Core writes a checkpoint of the parent and hands the child a reference
    // to it; the plan and the given facts go in beside it.
    const data = { plan: parent.view.projection || null, provided: spec.context };
    return {
      selection: { mode: 'snapshot', data },
      text: `Structured snapshot from the delegating run:\n${JSON.stringify(data, null, 2)}`,
    };
  }
  const text = spec.context !== null ? `Context provided by the delegating agent:\n${JSON.stringify(spec.context, null, 2)}` : null;
  return { selection: { mode: 'none' }, text };
}

/** Admission by the agent's delegation policy (core enforces its own limits too). */
function admit(spec, policy, depth, children) {
  if (depth >= policy.max_depth) {
    throw fail(`This run may not delegate${depth ? ' further' : ''}: delegation depth ${depth} reached the limit ${policy.max_depth}.`, 'unsupported');
  }
  if (children.length >= policy.max_children) {
    throw fail(`This run already started ${children.length} child run(s), the limit is ${policy.max_children}. Finish with what they returned.`, 'conflict');
  }
  const live = children.filter((c) => !childDone(c));
  if (live.length >= policy.max_parallel) {
    throw fail(`${live.length} child run(s) are still working (limit ${policy.max_parallel} at once). Wait for them with wait_for_agents first.`, 'conflict');
  }
  if (live.length && !spec.independent) {
    throw invalid(`A child run is still working (${live.map((c) => c.key || c.run_id).join(', ')}). Start another in parallel ONLY for work that does not depend on its result, and then set independent: true; otherwise wait for it first.`);
  }
  return live;
}

/** The child's conversation (its transcript) and its first message, the brief. */
async function writeTranscript(chatsRoot, chatName, props, brief, parentRunId) {
  const chatPath = `${chatsRoot}/${chatName}`;
  if (!(await raisin.nodes.get(AI_WS, chatPath))) {
    await ensureFolders(AI_WS, chatsRoot);
    try {
      await raisin.nodes.create(AI_WS, chatsRoot, { name: chatName, node_type: 'raisin:Conversation', properties: props });
    } catch (err) {
      if (!/already exists/i.test(String(err && err.message))) throw err;
    }
  }
  const briefPath = `${chatPath}/brief`;
  if (!(await raisin.nodes.get(AI_WS, briefPath))) {
    await raisin.nodes.create(AI_WS, chatPath, {
      name: 'brief',
      node_type: 'raisin:Message',
      properties: {
        role: 'user', content: brief, body: { content: brief, message_text: brief },
        message_type: 'delegation_brief', sender_id: `run:${parentRunId}`, status: 'delivered',
      },
    });
  }
  return { chatPath, briefPath, chat: await raisin.nodes.get(AI_WS, chatPath) };
}

/**
 * What a child of a CONFIGURED agent (`agent_ref`) inherits from that agent,
 * so it behaves as it does at top level (run-entry.js `buildCreateRequest`):
 *
 * - its execution mode and approval behaviour — a mode that makes a person
 *   approve (a plan, a build spec) still does; nothing is forced automatic;
 * - its `run_budgets` as the starting budgets (a requested `budget` may only
 *   lower them) and its `on_exceeded`;
 * - its `node_dev.roots` as the write grant, narrowed by the parent's grant
 *   and the requested `writes` (`childGrant`), on the run record AND in the
 *   reducer's config, where e.g. Builder reads it.
 *
 * A child that copies the calling agent (no `agent_ref`) keeps the delegated
 * defaults: automatic, small budgets that fail on overrun, and the parent's
 * own grant (core copies the parent's executor config).
 */
export function inheritedConfig({ configured, childProps, tools, spec, parentRoots, runConfig = {} }) {
  if (!configured) {
    return {
      budget: spec.budget,
      allowedWrites: Array.isArray(spec.writes) ? spec.writes : null,
      config: {
        ...runConfig,
        execution_mode: 'automatic',
        requires_approval: false,
        ...(Array.isArray(spec.writes) ? { write_scope: spec.writes } : {}),
      },
    };
  }
  const mode = getEffectiveExecutionMode(childProps.execution_mode);
  const plans = tools.some((t) => t.domain_op === 'plan.create');
  const own = agentRoots(childProps);
  const grant = own ? childGrant({ own, parent: parentRoots, writes: spec.writes }) : null;
  const writeScope = grant ? grant.write_scope : (Array.isArray(spec.writes) ? spec.writes : null);
  const budgetNotes = [];
  return {
    budget: childBudgets(spec.budget_request, childProps.run_budgets, budgetNotes),
    budgetNotes,
    allowedWrites: grant ? grant.roots : (Array.isArray(spec.writes) ? spec.writes : null),
    config: {
      execution_mode: mode,
      requires_approval: requiresPlanApproval(mode) && plans,
      approval_optional: planApprovalOptional(mode) && plans,
      // As at top level, the agent's run_config comes after the mode; the
      // grant comes last, so no run_config can widen it.
      ...runConfig,
      ...(grant ? { node_dev: { roots: grant.roots } } : {}),
      ...(writeScope ? { write_scope: writeScope } : {}),
    },
  };
}

/**
 * Spawn one child run for the calling run. Returns
 * `{ child, replayed, live_children, chat_path }`.
 */
export async function spawnChild(input, { functionPath, taskBinding = null } = {}) {
  const parent = await requireParentRun(input, functionPath);
  const spec = normalizeSpawn(input);
  if (taskBinding) spec.task_id = spec.task_id || taskBinding;
  const key = spawnKeyOf(spec, parent.opId);

  const parentAgentLoc = runAgent(parent.rec);
  const parentAgent = parentAgentLoc.path ? await raisin.nodes.get(parentAgentLoc.workspace, parentAgentLoc.path) : null;
  const parentProps = (parentAgent && parentAgent.properties) || {};
  const policy = policyOf(parentProps);
  const depth = Number(parent.rec.depth) || 0;

  const views = await listChildren(parent);
  const existing = views.find((v) => v.link && v.link.spawn_key === key);
  const children = await snapshots(parent, views);
  if (!existing) admit(spec, policy, depth, children);

  const childPath = spec.agent || agentPath(parentAgentLoc.path);
  if (!childPath) throw invalid('agent_ref is required (the calling run names no agent to copy)');
  if (policy.allowed_agents && !policy.allowed_agents.includes(childPath)) {
    throw fail(`${childPath} is not an agent this agent may delegate to (allowed: ${policy.allowed_agents.join(', ') || 'none'}).`, 'permission_denied');
  }
  const childProps = (await loadAgent(childPath)).properties || {};
  const mayDelegate = depth + 1 < Math.min(policy.max_depth, policyOf(childProps).max_depth);
  // The same skill grant a top-level run of this agent gets (its `skills:`
  // plus the global layers it has not switched off), so the child is offered
  // `load-skill` exactly when the agent would be.
  const hasSkills = (await childSkills(childProps)).length > 0;
  const { tools: agentTools } = await resolveRunTools(childProps, { hasSkills });
  const { tools, refused } = narrowTools(agentTools, spec.tools, { mayDelegate, fixed: !!childProps.run_reducer });
  if (refused.length) {
    throw invalid(`${childPath} does not offer: ${refused.join(', ')}. Its tools: ${agentTools.map((t) => t.name).join(', ') || 'none'}.`);
  }

  // Before anything is written: a grant that leaves nothing refuses the spawn.
  const runConfig = childProps.run_config && typeof childProps.run_config === 'object' ? childProps.run_config : {};
  const parentRoots = parent.rec.executor_config && parent.rec.executor_config.node_dev
    && Array.isArray(parent.rec.executor_config.node_dev.roots) ? parent.rec.executor_config.node_dev.roots : null;
  const inherited = inheritedConfig({ configured: !!spec.agent, childProps, tools, spec, parentRoots, runConfig });

  const slug = agentSlug(childPath);
  const user = actingUser(parent.rec);
  const context = await selectContext(spec, parent);
  const personRequest = await latestPersonRequest(parent.workspace, parent.chatPath);
  const brief = briefText(spec, { contextBlock: context.text, parentAgent: parentProps.title || parentAgentLoc.path, personRequest });
  const chatsRoot = `/agents/${slug}/inbox/chats`;
  const { chatPath, briefPath, chat } = await writeTranscript(chatsRoot, childChatName(parent.runId, key), {
    title: spec.objective.goal.slice(0, 120),
    agent_ref: childPath,
    // raisin:Conversation requires its participants. Only the agent: a
    // non-agent participant is read as the HUMAN a reply is delivered to.
    participants: [`agent:${slug}`],
    conversation_kind: 'delegation',
    parent_run_id: parent.runId,
    ...(user ? { delegated_for_user: user } : {}),
  }, brief, parent.runId);

  // Core narrows every call the child makes to its grant; the projection is
  // the reducer's own operation and is always allowed.
  const allowedTools = [...tools.filter((t) => t.kind !== 'domain' && t.function_path).map((t) => t.function_path), PROJECT_FUNCTION];
  const { on_exceeded: onExceeded, ...budgets } = inherited.budget;
  const objectiveSpec = { ...spec, writes: inherited.allowedWrites };
  const spawned = await raisin.agentRuns.spawnChild({
    run_id: parent.runId,
    objective: coreObjective(objectiveSpec, { brief, allowedTools, contextSelection: context.selection }),
    budgets,
    on_exceeded: onExceeded || 'fail',
    spawn_key: key,
    subject: { workspace: AI_WS, path: chatPath, ...(chat && chat.id ? { node_id: chat.id } : {}) },
    as_agent: `functions:${childPath}`,
    agent_ref: `functions:${childPath}`,
    reducer: { function_path: childProps.run_reducer || DEFAULT_RUN_REDUCER },
    executor_config: {
      model_turn_function: childProps.model_turn_function || DEFAULT_MODEL_TURN_FUNCTION,
      workspace: AI_WS,
      chat_path: chatPath,
    },
    // What the child's reducer starts from (core nests it under `input`).
    input: {
      text: brief,
      message_path: briefPath,
      tools,
      plan: null,
      config: inherited.config,
      context: {
        workspace: AI_WS,
        chat_path: chatPath,
        agent_name: slug,
        sender_id: user,
        delegation: { parent_run_id: parent.runId, key, depth: depth + 1 },
      },
    },
  });
  if (!spawned || typeof spawned.child_run_id !== 'string') throw fail('the server did not start a child run', 'unsupported');
  await raisin.nodes.updateProperty(AI_WS, chatPath, 'active_agent_run_id', spawned.child_run_id);

  return {
    child: {
      run_id: spawned.child_run_id,
      child_no: spawned.child_no,
      key,
      task_id: spec.task_id,
      agent_ref: childPath,
      chat_path: chatPath,
      objective: spec.objective.goal,
      tools: tools.map((t) => t.name),
      budgets: spawned.budgets,
      ...(inherited.budgetNotes && inherited.budgetNotes.length ? { budget_adjusted: inherited.budgetNotes } : {}),
      execution_mode: inherited.config.execution_mode,
      ...(inherited.config.node_dev ? { write_roots: inherited.config.node_dev.roots } : {}),
    },
    replayed: !spawned.created,
    chat_path: chatPath,
    live_children: children.filter((c) => !childDone(c)).map((c) => c.key || c.run_id),
  };
}
