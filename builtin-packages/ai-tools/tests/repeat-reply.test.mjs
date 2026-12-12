/**
 * A model turn that only repeats the last assistant message: the model-turn
 * function flags it (`repeats_previous`), the reducer steers once and then ends
 * the run with its own reason instead of accepting a "finish".
 *
 * Run: node --test builtin-packages/ai-tools/tests/repeat-reply.test.mjs
 */
import test from 'node:test';
import assert from 'node:assert/strict';

import { handler } from '../content/functions/lib/raisin/ai/agent-run-reducer/index.js';
import { REPEAT_STEER } from '../content/functions/lib/raisin/ai/agent-run-reducer/turn.js';
import {
  normalizeReply, replySimilarity, repeatsReply, lastAssistantText,
} from '../content/functions/lib/raisin/ai/agent-shared/repeat-reply.js';

const OPS = new Set(['call_tool', 'request_model_turn', 'request_approval', 'ask_user']);
const TOOLS = [{ name: 'search', kind: 'function', function_path: '/lib/demo/search', mutating: false, replay_safe: true }];

function sim(input) {
  const s = { seq: 0, rev: 0, state: null, unanswered: [] };
  s.send = async (kind, data = {}, extra = {}) => {
    s.seq += 1;
    const resp = await handler({
      contract: 'raisin.agent-run.reducer/1', accept: ['raisin.agent-run.reducer/1'],
      run: { run_id: 'run-1', status: 'running', turn: 1, last_seq: s.seq, usage: {}, budgets: {}, open_requests: [], unanswered_calls: s.unanswered, subject: { workspace: 'ai', path: '/agents/a/inbox/chats/c' } },
      state: s.state, state_rev: s.rev, event: { seq: s.seq, kind, data, ...extra },
    });
    s.state = resp.state;
    s.rev = resp.state_rev;
    s.last = resp;
    if (resp.effects.some((e) => e.kind === 'request_model_turn')) s.unanswered = [];
    return resp;
  };
  s.op = () => s.last.effects.find((e) => OPS.has(e.kind));
  s.model = async (text, { calls = [], repeats = false } = {}) => {
    const eff = s.op();
    assert.equal(eff.kind, 'request_model_turn');
    s.unanswered = calls.map((c) => c.call_id);
    return s.send('model_turn_completed', {
      message: { text }, tool_calls: calls, finish_reason: calls.length ? 'tool_calls' : 'stop',
      ...(repeats ? { repeats_previous: true } : {}),
    }, { effect_id: eff.effect_id, operation_id: `run-1/op/${s.seq}` });
  };
  s.start = () => s.send('run_started', { input });
  return s;
}

const REPLY = 'The page did not answer twice. Please ask me to continue and I will pick up the open steps again.';

test('a repeat is steered once: the notice reaches the model and another turn is requested', async () => {
  const s = sim({ text: 'continue', tools: TOOLS });
  await s.start();
  const r = await s.model(REPLY, { repeats: true });
  const eff = r.effects[0];
  assert.equal(eff.kind, 'request_model_turn');
  assert.match(eff.instructions, /Runtime notice: You repeated your previous reply word for word/);
  assert.ok(eff.instructions.includes(REPEAT_STEER));
  assert.equal(eff.context.restate_instructions, true, 'the notice is the last thing the model reads');
  assert.equal(s.state.finish, null);
});

test('after the steer a tool call proceeds normally', async () => {
  const s = sim({ text: 'continue', tools: TOOLS });
  await s.start();
  await s.model(REPLY, { repeats: true });
  const r = await s.model('', { calls: [{ call_id: 'c1', name: 'search', args: { q: 'x' } }] });
  assert.equal(r.effects[0].kind, 'call_tool');
  assert.equal(r.effects[0].tool, '/lib/demo/search');
  assert.equal(s.state.finish, null);
});

test('a second repeat ends the run as repeated_reply (blocked, a runtime stop)', async () => {
  const s = sim({ text: 'continue', tools: TOOLS });
  await s.start();
  await s.model(REPLY, { repeats: true });
  const r = await s.model(REPLY, { repeats: true });
  assert.equal(r.effects[0].kind, 'call_tool', 'the final projection');
  assert.equal(r.effects[0].args.reason, 'final');
  assert.equal(s.state.finish.reason, 'repeated_reply');
  assert.equal(s.state.finish.outcome, 'blocked');
  assert.equal(s.state.finish.runtime_stop, true);
  assert.match(s.state.finish.status_statement, /Reason: I could only repeat my last reply/);
});

test('after the steer a different text-only answer finishes normally', async () => {
  const s = sim({ text: 'continue', tools: TOOLS });
  await s.start();
  await s.model(REPLY, { repeats: true });
  await s.model('Nothing is blocked; the last step simply needs your confirmation.');
  assert.equal(s.state.finish.reason, 'model_finished');
});

test('a turn that is not a repeat (first run, or a different answer) finishes as before', async () => {
  const s = sim({ text: 'hello', tools: TOOLS });
  await s.start();
  await s.model('Hi there.');
  assert.equal(s.state.finish.reason, 'model_finished');
  assert.equal(s.state.repeat_steered, false);
});

test('a repeat that comes with tool calls is not blocked', async () => {
  const s = sim({ text: 'continue', tools: TOOLS });
  await s.start();
  const r = await s.model(REPLY, { repeats: true, calls: [{ call_id: 'c1', name: 'search', args: {} }] });
  assert.equal(r.effects[0].kind, 'call_tool');
  assert.equal(s.state.repeat_steered, false);
});

// ── the measure ────────────────────────────────────────────────────────────

test('identical text, markdown and whitespace changes count as a repeat', () => {
  assert.equal(repeatsReply(REPLY, REPLY), true);
  assert.equal(repeatsReply(`**${REPLY}**\n\n`, `  ${REPLY.replace(/ /g, '  ')}`), true);
  assert.equal(normalizeReply('## Done!  *really*'), 'done really');
});

test('a changed answer, a short answer and no previous message are not repeats', () => {
  assert.equal(repeatsReply('I have now opened the page list and found three apps that need your attention today.', REPLY), false);
  assert.equal(repeatsReply('Done.', 'Done.'), false, 'too short to be a loop');
  assert.equal(replySimilarity('', REPLY), 0);
});

test('one added closing sentence still counts, a rewritten paragraph does not', () => {
  assert.equal(repeatsReply(`${REPLY} Thanks!`, REPLY), true);
  assert.equal(repeatsReply('Stuck on the page again, so nothing was changed; tell me which step you want first and I will start there.', REPLY), false);
});

test('lastAssistantText takes the newest non-empty assistant message', () => {
  assert.equal(lastAssistantText([{ role: 'assistant', content: 'old' }, { role: 'user', content: 'hi' }, { role: 'assistant', content: '  ' }]), 'old');
  assert.equal(lastAssistantText([{ role: 'assistant', content: [{ type: 'text', text: 'parts' }] }]), 'parts');
  assert.equal(lastAssistantText([{ role: 'user', content: 'hi' }]), null);
  assert.equal(lastAssistantText(undefined), null);
});
