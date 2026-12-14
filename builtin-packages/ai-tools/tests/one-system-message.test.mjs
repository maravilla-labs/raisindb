import test from 'node:test';
import assert from 'node:assert/strict';
import { oneSystemMessage } from '../content/functions/lib/raisin/ai/agent-run-model-turn/context.js';

test('a compacted follow-up run sends ONE system message (Qwen refused two with an empty 400, 2026-12-14)', () => {
  const out = oneSystemMessage([
    { role: 'system', content: 'You are Builder.' },
    { role: 'system', content: 'Earlier conversation summary: built two parts.' },
    { role: 'assistant', content: 'All 2 parts are built.' },
    { role: 'user', content: 'Run it once.' },
  ]);
  assert.deepEqual(out.map((m) => m.role), ['system', 'assistant', 'user']);
  assert.equal(out[0].content, 'You are Builder.\n\nEarlier conversation summary: built two parts.');
});

test('a correction appended after the conversation becomes a marked runtime note', () => {
  const out = oneSystemMessage([
    { role: 'system', content: 'p' },
    { role: 'user', content: 'u' },
    { role: 'system', content: 'You returned an empty response.' },
  ]);
  assert.deepEqual(out.map((m) => m.role), ['system', 'user', 'user']);
  assert.match(out[2].content, /^\[Runtime — this is the run, not the person:\]\nYou returned an empty response\.$/);
  assert.equal(out.filter((m) => m.role === 'system').length, 1);
});

test('a conversation that already has one system message is sent unchanged', () => {
  const msgs = [{ role: 'system', content: 'p' }, { role: 'user', content: 'u' }, { role: 'assistant', content: 'a', tool_calls: [] }];
  const out = oneSystemMessage(msgs);
  assert.deepEqual(out, msgs);
  assert.equal(out[0], msgs[0]);
});
