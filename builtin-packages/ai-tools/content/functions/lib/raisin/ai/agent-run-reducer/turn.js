/**
 * What the generic loop does with a model turn and with an operation's result:
 * the tool gate, loop detection, progress accounting and evidence.
 *
 * PURE (deterministic execution policy).
 */

import {
  findTool, fingerprint, recordWrites, boundedContent, contentOfEnvelope, note, toolContext,
} from './state.js';
import { applyPlanCall, attributeEvidence, actionLabel } from './plan.js';
import { dispatchNext, askModel, finishRun, stopOrSummarise, terminal, requestApproval, requestQuestion } from './steps.js';
import { clientCall, clientQueueEntry, applyClientAnswer, clientSucceeded } from './client.js';
import { failureMessage, recordToolOutcome } from './doom.js';
import { isFindTools, findToolsResult, markUsed } from './deferred.js';
import { pageToolName } from '../agent-shared/client-tools.js';
import {
  trackChildren, scopeRefusal, scopeViolations, continueWait, handbackOf, awaitChildren, backgroundResult, MAX_AUTO_WAITS,
} from './children.js';

function refuse(state, callId, message, extra = {}) {
  state.progress.refused += 1;
  state.results.push({ call_id: callId, synthetic: true, content: { status: 'refused', error: message, ...extra } });
}

/** A loop-limit refusal: the notice the model reads, once, on its next turn. */
function loopHit(state, id, msg) {
  state.progress.loop_hits += 1;
  note(state, 'loop_detected', msg, 'warning');
  state.loop_notice = msg;
  refuse(state, id, msg, { loop_detected: true });
}

export const REPEAT_STEER = 'You repeated your previous reply word for word. Do not summarize again. Take the next open step now with your tools. If it really cannot be done, say in one sentence what blocks it.';

/** A model turn completed: gate every call, answer domain calls, queue the rest. */
export function onModelTurn(state, ev, run, fx) {
  const d = ev.data || {};
  const calls = Array.isArray(d.tool_calls) ? d.tool_calls : [];
  state.progress.model_turns += 1;
  state.model_retries = 0;
  state.results = [];
  state.queue = [];
  state.awaiting = null;
  state.last_text = d.message && typeof d.message.text === 'string' ? d.message.text : '';
  // The closing turn is bookkeeping: its words never replace the answer the model already gave.
  if (state.closing_answer) state.last_text = state.closing_answer;
  state.last_turn = { op_id: ev.operation_id || null, calls: calls.map((c) => c.call_id).filter(Boolean) };

  // A child still works: this run waits for it instead of ending (ending stops it).
  if (calls.length === 0 && state.after_turn !== 'summarise' && !state.pending_stop && awaitChildren(state, fx, toolContext(state, run))) {
    return undefined;
  }
  if (calls.length === 0 && state.after_turn !== 'summarise' && !state.pending_stop && d.repeats_previous === true) {
    // The model said again, word for word, what it said last. Once per run it is
    // told so and asked again; a second repeat ends the run with its own reason.
    if (state.repeat_steered) {
      note(state, 'repeated_reply', 'the model repeated its previous reply again after being told not to', 'warning');
      return finishRun(state, fx, { outcome: 'blocked', reason: 'repeated_reply' });
    }
    state.repeat_steered = true;
    note(state, 'repeated_reply', 'the model repeated its previous reply; asking for the next step', 'warning');
    state.nudge_pending = REPEAT_STEER;
    return askModel(state, fx);
  }
  if (calls.length === 0 && state.after_turn !== 'summarise' && shouldNudge(state)) {
    state.nudges = (state.nudges || 0) + 1;
    if (state.last_text && state.last_text.trim()) state.closing_answer = state.last_text;
    const open = state.plan.tasks.filter((t) => t.status === 'pending' || t.status === 'in_progress').map((t) => `"${t.title}"`);
    state.nudge_pending = `Your plan still has open steps: ${open.join(', ')}. Mark only the steps you really finished with update-task. Do NOT repeat or replace your answer to the person: reply with at most one short sentence, or nothing.`;
    return askModel(state, fx);
  }
  if (calls.length === 0 || state.after_turn === 'summarise') {
    for (const c of calls) refuse(state, c.call_id, 'No tools are offered in this turn.');
    if (state.pending_stop) {
      // The tools-free summary the runtime asked for before it stopped the run.
      const stop = state.pending_stop;
      state.pending_stop = null;
      state.after_turn = null;
      return finishRun(state, fx, { ...stop, summarised: true });
    }
    return finishRun(state, fx, { reason: state.after_turn === 'summarise' ? 'step_complete' : 'model_finished' });
  }

  let approval = false;
  let asking = false;
  let stopReason = null;
  for (const call of calls) {
    const id = call.call_id;
    if (!id) continue;
    if (approval) {
      refuse(state, id, 'Not run: the plan is waiting for the user\'s approval.');
      continue;
    }
    if (asking) {
      refuse(state, id, 'Not run: your question is waiting for the person\'s answer. Ask one question at a time and act after it is answered.');
      continue;
    }
    if (isFindTools(call.name) && !findTool(state, call.name)) {
      state.results.push({ call_id: id, synthetic: true, content: findToolsResult(state, call.args) });
      continue;
    }
    const tool = findTool(state, call.name);
    if (tool && tool.kind !== 'domain') markUsed(state, tool.name);
    if (!tool) {
      // A page tool (`page.x`): the agent's client policy and the page's current tools decide.
      const page = clientCall(state, call, (r) => state.results.push(r));
      if (page && page !== true) {
        const fp = fingerprint(pageToolName(page.bare), call.args);
        const seen = state.fingerprints[fp] || 0;
        const queuedTwin = state.queue.some((q) => q.fp === fp);
        const readOnly = page.tool.annotations && page.tool.annotations.readOnlyHint === true;
        if ((seen >= state.cfg.loop_limit && !readOnly) || queuedTwin) {
          loopHit(state, id, queuedTwin
            ? `\`${pageToolName(page.bare)}\` was called twice with identical arguments in one turn; it runs once.`
            : `\`${pageToolName(page.bare)}\` has already run ${seen} time(s) with exactly these arguments; read the page again, change the approach, or finish.`);
          continue;
        }
        state.queue.push({ ...clientQueueEntry(state, call, page, fp), label: actionLabel(page.tool.title, page.bare) });
        continue;
      }
      if (page === true) continue;
      const names = state.tools.map((t) => t.name).sort().join(', ') || 'none';
      refuse(state, id, `\`${call.name}\` is not a tool offered to you, so it was not run. The tools offered to you are: ${names}.`);
      continue;
    }
    if (tool.kind === 'domain') {
      const r = applyPlanCall(state, tool.domain_op, call.args, id, ev.operation_id);
      if (r.question) {
        state.question = { ...r.question, request_open: false };
        asking = true;
        continue;
      }
      if (r.approval) {
        approval = true;
        continue;
      }
      state.results.push({ call_id: id, synthetic: true, content: r.content });
      if (r.stop) stopReason = r.stop;
      if (r.completed && state.cfg.execution_mode === 'step_by_step') state.after_turn = 'summarise';
      continue;
    }
    const fp = fingerprint(tool.name, call.args);
    const seen = state.fingerprints[fp] || 0;
    const queuedTwin = state.queue.some((q) => q.fp === fp);
    // A read may be repeated (the page or the data changed); only a twin in ONE turn runs once.
    const readOnly = tool.mutating === false || tool.replay_safe === true;
    if ((seen >= state.cfg.loop_limit && !readOnly) || queuedTwin) {
      loopHit(state, id, queuedTwin
        ? `\`${tool.name}\` was called twice with identical arguments in one turn; it runs once.`
        : `\`${tool.name}\` has already run ${seen} time(s) with exactly these arguments; its result will not change. Use what it returned, change the approach, or finish.`);
      continue;
    }
    const outOfScope = scopeRefusal(state, tool, call.args);
    if (outOfScope) {
      note(state, 'write_scope_refused', outOfScope, 'warning');
      refuse(state, id, outOfScope, { write_scope: true });
      continue;
    }
    state.queue.push({
      call_id: id, name: tool.name, function_path: tool.function_path, args: call.args || {},
      mutating: tool.mutating, replay_safe: tool.replay_safe, fp, label: actionLabel(null, tool.name),
    });
  }

  if (stopReason && !approval) {
    return stopOrSummarise(state, fx, { outcome: 'blocked', reason: stopReason });
  }
  if (state.progress.loop_hits >= state.cfg.loop_hits_limit && state.queue.length === 0) {
    return stopOrSummarise(state, fx, { outcome: 'blocked', reason: 'loop_detected' });
  }
  if (approval) {
    state.queue = [];
    state.plan_dirty = true;
  }
  if (asking) {
    // Calls queued before the question ran in this turn's order only up to it: nothing after a question runs.
    state.queue = [];
  }
  return dispatchNext(state, fx, run);
}

/** A tool (or the projection) returned. */
export function onToolResult(state, ev, run, fx) {
  const d = ev.data || {};
  const awaiting = state.awaiting;
  if (awaiting.kind === 'project') return afterProjection(state, fx, run, awaiting.then);
  const env = d.envelope;
  // The page answered a page tool's call: apply what it reports, answer the call.
  if (awaiting.client && env && env.source === 'client') {
    // A page tool is a tool like any other for the plan: what it did while a task was in progress is that task's
    // evidence (the page reports `ok: false` for a refusal or failure). Without this, an agent that works through
    // page tools could never complete a task.
    const res = applyClientAnswer(state, env, awaiting);
    if (!res.neutral) attributeEvidence(state, ev.operation_id, res.ok, 0, awaiting.label);
    // A change was made: what was read before it no longer counts as "already done".
    if (res.ok && awaiting.mutating) state.fingerprints = {};
    if (state.expiry_streak >= 2) return stopOrSummarise(state, fx, { outcome: 'blocked', reason: 'page_unanswered' });
    return dispatchNext(state, fx, run);
  }
  // A child's hand-back answered a wait: learn it, then wait for the rest.
  if (handbackOf(env)) {
    trackChildren(state, env);
    if (continueWait(state, fx, env, toolContext(state, run))) return undefined;
  }
  // The runtime's own wait for children (no model call behind it) answered: the
  // children's results start the next model turn.
  if (awaiting.auto) {
    state.awaiting = null;
    trackChildren(state, env);
    const notice = env && env.status === 'succeeded' ? backgroundResult(env) : null;
    if (!notice) {
      // Nothing to report (the wait failed, or the children are not done): do not wait again.
      state.auto_waits = MAX_AUTO_WAITS;
      note(state, 'child_wait_unanswered', 'the runtime wait for child runs ended without a result', 'warning');
      return finishRun(state, fx, { reason: 'model_finished' });
    }
    state.nudge_pending = notice;
    state.progress.no_progress = 0;
    return askModel(state, fx);
  }
  const status = env && env.status ? env.status : 'failed';
  const ok = status === 'succeeded';
  const writes = ok && env && !env.legacy ? recordWrites(state, env.writes, ev.operation_id) : 0;
  if (ok) trackChildren(state, env);
  const violations = ok && env && !env.legacy ? scopeViolations(state, env.writes) : [];
  if (ok) {
    state.progress.tool_ok += 1;
    state.turn_stats.ok += 1;
    state.expiry_streak = 0;
    if (awaiting.mutating !== false) state.fingerprints = {};
  } else {
    state.progress.tool_failed += 1;
  }
  attributeEvidence(state, ev.operation_id, ok, writes, awaiting.label);
  const toolContent = contentOfEnvelope(env);
  state.results.push({
    call_id: awaiting.call_id || d.call_id,
    synthetic: false,
    content: boundedContent(toolContent, state.cfg.max_result_chars, ev.operation_id, awaiting.name),
  });
  state.awaiting = null;
  recordToolOutcome(state, awaiting.name, awaiting.args, ok ? failureMessage(toolContent && toolContent.result !== undefined ? toolContent.result : toolContent, 'succeeded') : (failureMessage(toolContent, status) || 'the tool failed'));
  if (violations.length) {
    return finishRun(state, fx, { outcome: 'blocked', reason: 'write_scope_violation', message: violations.join(', ') });
  }
  return dispatchNext(state, fx, run);
}

/** An operation failed: tools answer with the error, model turns retry. */
export function onOperationFailed(state, ev, run, fx) {
  const d = ev.data || {};
  const awaiting = state.awaiting;
  if (awaiting.kind === 'project') return afterProjection(state, fx, run, awaiting.then);
  if (awaiting.kind === 'model') {
    state.awaiting = null;
    if (d.retryable && state.model_retries < state.cfg.model_retry_limit) {
      state.model_retries += 1;
      note(state, 'model_retry', `model turn failed (${d.error_class}); retry ${state.model_retries}`, 'warning');
      return askModel(state, fx);
    }
    if (state.pending_stop) {
      // The summary turn failed: the stop the runtime decided on still stands.
      const stop = state.pending_stop;
      state.pending_stop = null;
      state.after_turn = null;
      return finishRun(state, fx, stop);
    }
    // A refusal of identity or configuration can never pass on retry: it gets
    // its own code so a caller (a flow step) can fail at once.
    const permanent = d.error_class === 'unauthorized' || d.error_class === 'config' || d.error_class === 'internal';
    return finishRun(state, fx, {
      outcome: 'blocked', reason: 'model_failed',
      code: permanent ? `model_turn_${d.error_class}` : 'model_turn_failed',
      message: typeof d.message === 'string' ? d.message : String(d.error_class || 'provider'),
    });
  }
  if (awaiting.auto) {
    state.awaiting = null;
    state.auto_waits = MAX_AUTO_WAITS;
    note(state, 'child_wait_failed', 'the runtime wait for child runs failed', 'warning');
    return finishRun(state, fx, { reason: 'model_finished' });
  }
  state.progress.tool_failed += 1;
  attributeEvidence(state, ev.operation_id, false, 0);
  const content = {
    status: 'failed',
    error_class: d.error_class || 'tool_error',
    error: typeof d.message === 'string' ? d.message : (d.message ? JSON.stringify(d.message) : 'the tool failed'),
    ...(d.retryable ? { retryable: true } : {}),
    ...(d.outcome_unknown ? { outcome_unknown: true, note: 'The runtime lost this operation; it may or may not have written. Re-read before trying again.' } : {}),
    ...(d.envelope && Array.isArray(d.envelope.diagnostics) ? { diagnostics: d.envelope.diagnostics.slice(0, 10) } : {}),
  };
  state.results.push({ call_id: awaiting.call_id || d.call_id, synthetic: false, content: boundedContent(content, state.cfg.max_result_chars, ev.operation_id) });
  state.awaiting = null;
  recordToolOutcome(state, awaiting.name, awaiting.args, content.error);
  return dispatchNext(state, fx, run);
}

function afterProjection(state, fx, run, then) {
  state.awaiting = null;
  if (then === 'terminal') {
    // The user wrote while the final answer was being delivered: that input
    // is consumed, so answer it instead of ending the run.
    if (state.steer_pending) {
      state.finish = null;
      // The person's message is new direction: the model gets a real turn. Without this reset, a run that was
      // finishing because of the no-progress limit would hit that limit again in askModel, finish again, find the
      // steer still pending, and loop on the final projection until the budget ran out.
      state.progress.no_progress = 0;
      state.turn_stats = { calls: 0, ok: 0, neutral: 0 };
      state.pending_stop = null;
      state.after_turn = null;
      state.expiry_streak = 0;
      return askModel(state, fx);
    }
    return terminal(state, fx);
  }
  if (then === 'approval' && state.plan && state.plan.approval) return requestApproval(state, fx);
  if (then === 'question' && state.question && !state.question.request_open) return requestQuestion(state, fx);
  return dispatchNext(state, fx, run);
}

/** One nudge per run when an auto-mode plan still has open tasks. */
function shouldNudge(state) {
  const plan = state.plan;
  // ONE closing turn per run (`cfg.close_open_plan`, default on); after it the run finishes whatever the plan says.
  if (!plan || plan.status !== 'active' || (state.nudges || 0) >= 1 || state.cfg.close_open_plan === false) return false;
  // A plan carried from an earlier request is the model's to pick up, not to be nagged about.
  if (plan.carried && !plan.touched) return false;
  return plan.tasks.some((t) => t.status === 'pending' || t.status === 'in_progress');
}
