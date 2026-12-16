/**
 * Doom-loop guard: the last N tool calls are the same tool and failed the same way, so the run asks the person
 * instead of taking another model turn. "continue" resets the counter; "stop" ends the run (blocked: doom_loop).
 *
 * Run: node --test builtin-packages/ai-tools/tests/doom-loop.test.mjs
 */
import test from 'node:test';
import assert from 'node:assert/strict';

import { handler } from '../content/functions/lib/raisin/ai/agent-run-reducer/index.js';

const OPS = new Set(['call_tool', 'request_model_turn', 'request_approval', 'ask_user']);
const TOOLS = [
  { name: 'write', kind: 'function', function_path: '/lib/demo/write', mutating: true },
  { name: 'read', kind: 'function', function_path: '/lib/demo/read', mutating: false, replay_safe: true },
];
const fail = (message) => ({ envelope: 'raisin.tool-result/1', operation_id: 'x', status: 'succeeded', payload: { ok: false, error: { code: 'e', message, fix: 'f' } }, writes: [] });
const good = () => ({ envelope: 'raisin.tool-result/1', operation_id: 'x', status: 'succeeded', payload: { ok: true }, writes: [] });

function sim(input) {
  const s = { seq: 0, rev: 0, state: null, unanswered: [], open: [] };
  s.send = async (kind, data = {}, extra = {}) => {
    s.seq += 1;
    const resp = await handler({
      contract: 'raisin.agent-run.reducer/1', accept: ['raisin.agent-run.reducer/1'],
      run: { run_id: 'run-1', status: 'running', turn: 1, last_seq: s.seq, usage: {}, budgets: {}, open_requests: s.open, unanswered_calls: s.unanswered, subject: { workspace: 'ai', path: '/agents/a/inbox/chats/c' } },
      state: s.state, state_rev: s.rev, event: { seq: s.seq, kind, data, ...extra },
    });
    s.state = resp.state; s.rev = resp.state_rev; s.last = resp;
    for (const e of resp.effects) {
      if (e.kind === 'request_model_turn') s.unanswered = [];
      if (e.kind === 'ask_user') s.open = [{ request_id: 'run-1/req/1', kind: 'input', effect_id: e.effect_id }];
    }
    return resp;
  };
  s.op = () => s.last.effects.find((e) => OPS.has(e.kind));
  s.callTool = async (args, envelope, n) => {
    const eff = s.op();
    assert.equal(eff.kind, 'request_model_turn');
    s.unanswered = [`c${n}`];
    await s.send('model_turn_completed', { message: { text: '' }, tool_calls: [{ call_id: `c${n}`, name: 'write', args }], finish_reason: 'tool_calls' }, { effect_id: eff.effect_id, operation_id: `run-1/op/m${n}` });
    const call = s.op();
    assert.equal(call.kind, 'call_tool');
    return s.send('tool_result', { call_id: call.for_call_id, tool: call.tool, envelope }, { effect_id: call.effect_id, operation_id: `run-1/op/t${n}` });
  };
  s.start = () => s.send('run_started', { input });
  return s;
}

test('three identical failures ask the person instead of another model turn; continue resets', async () => {
  const s = sim({ text: 'go', tools: TOOLS });
  await s.start();
  await s.callTool({ a: 1 }, fail('permission denied'), 1);
  assert.equal(s.op().kind, 'request_model_turn');
  await s.callTool({ a: 2 }, fail('permission denied'), 2);
  assert.equal(s.op().kind, 'request_model_turn');
  await s.callTool({ a: 3 }, fail('permission denied'), 3);
  const ask = s.op();
  assert.equal(ask.kind, 'ask_user');
  assert.match(ask.question, /tried write 3 times and got the same error: permission denied\. Continue trying, or stop\?/);
  assert.deepEqual(ask.choices, ['continue', 'stop']);
  s.open = [];
  await s.send('request_resolved', { request_id: 'run-1/req/1', kind: 'input', value: 'continue' }, { effect_id: ask.effect_id });
  assert.equal(s.op().kind, 'request_model_turn');
  assert.equal(s.state.doom, null);
  await s.callTool({ a: 4 }, fail('permission denied'), 4);
  assert.equal(s.op().kind, 'request_model_turn', 'the counter started over');
});

test('same arguments with different messages also count; a success or another tool resets', async () => {
  const s = sim({ text: 'go', tools: TOOLS });
  await s.start();
  await s.callTool({ a: 1 }, fail('one'), 1);
  await s.callTool({ a: 1 }, fail('two'), 2);
  await s.callTool({ a: 9 }, good(), 3);
  await s.callTool({ a: 1 }, fail('one'), 4);
  assert.equal(s.op().kind, 'request_model_turn');
  await s.callTool({ a: 1 }, fail('three'), 5);
  await s.callTool({ a: 1 }, fail('four'), 6);
  assert.equal(s.op().kind, 'ask_user');
});

test('stop ends the run as blocked: doom_loop; the limit is a setting and 0 turns it off', async () => {
  const s = sim({ text: 'go', tools: TOOLS, config: { doom_loop_limit: 2 } });
  await s.start();
  await s.callTool({ a: 1 }, fail('boom'), 1);
  await s.callTool({ a: 1 }, fail('boom'), 2);
  const ask = s.op();
  assert.equal(ask.kind, 'ask_user');
  s.open = [];
  await s.send('request_resolved', { request_id: 'run-1/req/1', kind: 'input', value: 'stop' }, { effect_id: ask.effect_id });
  assert.equal(s.state.pending_stop.reason, 'doom_loop');
  assert.equal(s.state.pending_stop.outcome, 'blocked');

  const off = sim({ text: 'go', tools: TOOLS, config: { doom_loop_limit: 0 } });
  await off.start();
  for (let i = 1; i <= 5; i += 1) await off.callTool({ a: i }, fail('boom'), i);
  assert.equal(off.op().kind, 'request_model_turn');
});
