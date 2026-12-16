// THE PERSON SEES THE MODEL'S WORDS AND REASONING, IN ORDER, AND HOW LONG EACH CALL TOOK.
import test from 'node:test';
import assert from 'node:assert/strict';
import { fakeRaisin } from './support/fake-raisin.mjs';

const h0 = fakeRaisin();
const { mirrorTurnNarration, callDurations, MIRROR_THOUGHT_CHARS } = await import('../content/functions/lib/raisin/ai/agent-shared/run-turn-mirror.js');
const { writeToolResults } = await import('../content/functions/lib/raisin/ai/agent-shared/run-transcript.js');

const CHAT = '/agents/site/inbox/chats/chat-1';
const outbox = { agentHomePath: '/agents/site', agentUserId: 'agent:site', agentDisplayName: 'Site', senderId: 'u1', senderPath: '/users/internal/u1', conversationId: 'chat-1' };
const RUN = 'abcd1234-run';
const ctx = { workspace: 'ai', chatPath: CHAT, streamChannel: null, runId: RUN, operationId: `${RUN}/op/2` };

function world(events = []) {
  const h = fakeRaisin({ runs: { [RUN]: { status: 'running', run: { run_id: RUN, subject: { path: CHAT } }, events } } });
  h.put('ai', '/agents/site', { node_type: 'raisin:Folder', properties: {} });
  return h;
}
const sentOf = (h, type) => h.calls.outbox.filter((b) => b.properties.message_type === type);

test('reasoning then interim text are mirrored, in order, before any tool step; reasoning is bounded', async () => {
  const h = world();
  const out = { message: { text: 'Let me look at the agenda.' }, tool_calls: [{ call_id: 'c1', name: 'page.list', args: {} }] };
  await mirrorTurnNarration(ctx, outbox, out, ['x'.repeat(MIRROR_THOUGHT_CHARS + 50)]);
  const all = h.calls.outbox.map((b) => b.properties);
  assert.deepEqual(all.map((p) => p.message_type), ['ai_thought', 'chat']);
  assert.equal(all[0].role, 'assistant');
  assert.equal(all[0].body.content.length, MIRROR_THOUGHT_CHARS + '\n[reasoning truncated]'.length);
  assert.equal(all[1].body.content, 'Let me look at the agenda.');
  assert.equal(all[1].data.interim, true);
  assert.ok(all[0].created_at < all[1].created_at);
  // replay is a no-op
  await mirrorTurnNarration(ctx, outbox, out, ['x'.repeat(10)]);
  assert.equal(h.calls.outbox.length, 2);
});

test('a text-only turn is the answer: no interim copy (the final projection delivers it)', async () => {
  const h = world();
  await mirrorTurnNarration(ctx, outbox, { message: { text: 'Done.' }, tool_calls: [] }, []);
  assert.equal(h.calls.outbox.length, 0);
});

test('no reasoning when none is passed; no outbox, no writes', async () => {
  const h = world();
  assert.equal(await mirrorTurnNarration(ctx, null, { message: { text: 'a' }, tool_calls: [{ call_id: 'c' }] }, ['t']), 0);
  await mirrorTurnNarration(ctx, outbox, { message: { text: '' }, tool_calls: [{ call_id: 'c' }] }, []);
  assert.equal(h.calls.outbox.length, 0);
});

test('tool durations come from operation_started -> operation_completed and land on result and mirror', async () => {
  const ev = (seq, at_ms, kind) => ({ seq, at_ms, kind });
  const h = world([
    ev(1, 1000, { type: 'operation_started', op_id: 'o1', for_call_id: 'c1' }),
    ev(2, 1000, { type: 'operation_started', op_id: 'o2', for_call_id: 'c2' }),
    ev(3, 1450, { type: 'operation_completed', op_id: 'o1', for_call_id: 'c1', outcome: 'succeeded' }),
    ev(4, 3000, { type: 'operation_completed', op_id: 'o2', for_call_id: 'c2', outcome: 'succeeded' }),
  ]);
  assert.deepEqual(await callDurations(RUN, ['c1', 'c2', 'c9']), { c1: 450, c2: 2000 });
  const prev = h.put('ai', `${CHAT}/run-abcd1234-op-1`, { node_type: 'raisin:Message', properties: { run_tool_calls: [
    { call_id: 'c1', name: 'page.list', args: {} }, { call_id: 'c2', name: 'page.read', args: {} }] } });
  await writeToolResults(ctx, prev, [{ call_id: 'c1', content: { ok: true } }, { call_id: 'c2', content: { ok: true } }], { outbox });
  const res = h.nodes.get(`ai\u0000${prev.path}/tool-call-c1/result`);
  assert.equal(res.properties.duration_ms, 450);
  const steps = sentOf(h, 'ai_tool_call').map((m) => m.properties.data);
  assert.deepEqual(steps.map((d) => d.duration_ms), [450, 2000]);
});

test('without readable events a call simply has no duration', async () => {
  const h = world();
  const prev = h.put('ai', `${CHAT}/run-abcd1234-op-1`, { node_type: 'raisin:Message', properties: { run_tool_calls: [{ call_id: 'c1', name: 'a.b', args: {} }] } });
  await writeToolResults(ctx, prev, [{ call_id: 'c1', content: { ok: true } }], { outbox });
  assert.equal('duration_ms' in sentOf(h, 'ai_tool_call')[0].properties.data, false);
});
