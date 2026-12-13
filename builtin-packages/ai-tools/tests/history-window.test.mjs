import test from 'node:test';
import assert from 'node:assert/strict';
import { windowHistory } from '../content/functions/lib/raisin/ai/agent-shared/history.js';

const sys = { role: 'system', content: 'prompt' };
const ask = { role: 'user', content: 'build it' };
const turn = (i) => [
  { role: 'assistant', content: `a${i}`, tool_calls: [{ id: `c${i}` }] },
  { role: 'tool', tool_call_id: `c${i}`, content: `r${i}` },
];
const run = (n) => [sys, ask, ...Array.from({ length: n }, (_, i) => turn(i)).flat()];

test('a long run keeps the person\'s request: the window always holds a user turn (Qwen refuses without one)', () => {
  const out = windowHistory(run(40), 1, 50);
  assert.equal(out[0], sys);
  assert.equal(out[1], ask, 'the request is put back right after the system prompt');
  assert.ok(out.length - 1 <= 50, `within the window: ${out.length - 1}`);
  assert.equal(out[out.length - 1].content, 'r39', 'the latest result is kept');
});

test('the window never starts with an orphaned tool result', () => {
  const out = windowHistory(run(40), 1, 49);
  const firstAfterUser = out[2];
  assert.equal(out[1].role, 'user');
  assert.equal(firstAfterUser.role, 'assistant', JSON.stringify(firstAfterUser));
});

test('a window that already holds a user turn is a plain tail', () => {
  const h = [sys, ...run(30).slice(1), { role: 'user', content: 'and also' }, ...turn(99)];
  const out = windowHistory(h, 1, 10);
  assert.equal(out.filter((e) => e.role === 'user').length, 1);
  assert.notEqual(out[1].role, 'tool', 'no orphaned tool result at the start');
  assert.ok(out.length - 1 <= 10);
  assert.ok(!out.includes(ask), 'the old request is not pulled back when a newer user turn is in the window');
});
