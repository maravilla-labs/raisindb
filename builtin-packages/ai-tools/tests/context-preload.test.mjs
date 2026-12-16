import test from 'node:test';
import assert from 'node:assert/strict';
import { resolvePreloads, parseEnvelope } from '../content/functions/lib/raisin/ai/agent-shared/context-preload.js';
import { initState } from '../content/functions/lib/raisin/ai/agent-run-reducer/state.js';
import { queuePreloads } from '../content/functions/lib/raisin/ai/agent-run-reducer/preload.js';
import { facts } from '../content/functions/lib/raisin/ai/agent-run-reducer/steps.js';
import { onOperationFailed } from '../content/functions/lib/raisin/ai/agent-run-reducer/turn.js';
import { Effects } from '../content/functions/lib/raisin/ai/agent-run-reducer/state.js';

const SPEC = [{ when: { kind: 'app' }, tool: 'write-app', args: { read: true, placement: 'personal', app: { key: '{app}' } } }];
const env = (o) => `change the title\n<!--studio:context ${JSON.stringify({ v: 1, ...o })}-->`;

test('match, substitution; no match; no envelope', () => {
  assert.deepEqual(resolvePreloads(SPEC, env({ kind: 'app', app: 'todo' })), [{ tool: 'write-app', args: { read: true, placement: 'personal', app: { key: 'todo' } } }]);
  assert.deepEqual(resolvePreloads(SPEC, env({ kind: 'page', app: 'todo' })), []);
  assert.deepEqual(resolvePreloads(SPEC, 'no envelope'), []);
  assert.deepEqual(resolvePreloads(SPEC, '<!--studio:context {broken-->'), []);
  assert.equal(parseEnvelope(env({ kind: 'app' })).kind, 'app');
});
test('a placeholder without a value skips the preload; at most two run', () => {
  assert.deepEqual(resolvePreloads(SPEC, env({ kind: 'app' })), []);
  const three = [1, 2, 3].map((i) => ({ when: {}, tool: `t${i}`, args: {} }));
  assert.equal(resolvePreloads(three, env({ kind: 'app' })).length, 2);
});

function run(tools) {
  return initState({ text: 'x', tools, preload: [{ tool: 'write-app', args: { read: true } }] }, 1);
}
test('the reducer queues the call as a normal tool call and reports it in facts', () => {
  const s = run([{ name: 'write-app', kind: 'function', function_path: '/lib/w', mutating: true }]);
  assert.equal(queuePreloads(s), 1);
  assert.equal(s.queue[0].call_id, 'preload-0');
  assert.equal(s.queue[0].function_path, '/lib/w');
  assert.deepEqual(facts(s).preloaded, [{ call_id: 'preload-0', name: 'write-app', args: { read: true } }]);
});
test('a tool the agent does not have is skipped, never an error', () => {
  const s = run([{ name: 'other', kind: 'function', function_path: '/lib/o' }]);
  assert.equal(queuePreloads(s), 0);
  assert.equal(s.queue.length, 0);
  assert.equal(facts(s).preloaded, undefined);
});
test('a failed preload is a recorded result and the run goes on to the model', () => {
  const s = run([{ name: 'write-app', kind: 'function', function_path: '/lib/w', mutating: true }]);
  queuePreloads(s);
  s.queue = [];
  s.awaiting = { kind: 'tool', effect_id: 'e', call_id: 'preload-0', name: 'write-app', args: {}, mutating: true };
  const fx = new Effects(1);
  onOperationFailed(s, { operation_id: 'o', data: { error_class: 'x', message: 'boom' } }, { run_id: 'r', subject: { path: '/c' } }, fx);
  assert.equal(s.results[0].call_id, 'preload-0');
  assert.equal(s.results[0].content.status, 'failed');
  assert.equal(s.finish, null);
  assert.ok(fx.list.some((e) => e.kind === 'request_model_turn'));
});

test('core R12: a preload call_tool names no model call (no for_call_id); the first model turn waits for it', async () => {
  const { dispatchNext } = await import('../content/functions/lib/raisin/ai/agent-run-reducer/steps.js');
  const s = run([{ name: 'write-app', kind: 'function', function_path: '/lib/w', mutating: true }]);
  queuePreloads(s);
  const fx = new Effects(1);
  dispatchNext(s, fx, { run_id: 'r', subject: { path: '/c' } });
  // No model turn has happened: nothing is "unanswered", so any for_call_id would be refused by validate.rs.
  const calls = fx.list.filter((e) => e.kind === 'call_tool');
  assert.equal(calls.length, 1);
  assert.ok(!('for_call_id' in (calls[0].body || calls[0])) || (calls[0].body || calls[0]).for_call_id == null);
  assert.ok(!fx.list.some((e) => e.kind === 'request_model_turn'));
  assert.equal(s.awaiting.call_id, 'preload-0');
});
