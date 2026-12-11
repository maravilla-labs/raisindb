import assert from 'node:assert/strict';
import test from 'node:test';

import { capThought, MAX_THOUGHT_CHARS } from './thoughts.js';

test('capThought keeps short reasoning untouched', () => {
  assert.equal(capThought('short'), 'short');
  assert.equal(capThought(null), '');
});

test('capThought cuts long reasoning and marks it', () => {
  const out = capThought('x'.repeat(MAX_THOUGHT_CHARS + 500));
  assert.ok(out.startsWith('x'.repeat(MAX_THOUGHT_CHARS)));
  assert.ok(out.endsWith('[reasoning truncated]'));
  assert.equal(out.length, MAX_THOUGHT_CHARS + '\n[reasoning truncated]'.length);
});

import { showReasoning } from './thoughts.js';

test('showReasoning: an explicit flag always wins', () => {
  assert.equal(showReasoning({ show_reasoning: true, execution_context: 'system', thinking_enabled: false }), true);
  assert.equal(showReasoning({ show_reasoning: true, execution_context: 'agent' }), true);
  assert.equal(showReasoning({ show_reasoning: false, execution_context: 'user', thinking_enabled: true }), false);
});

test('showReasoning: by default only an agent that runs as the person shows it', () => {
  assert.equal(showReasoning({}), true);
  assert.equal(showReasoning({ execution_context: 'user' }), true);
  assert.equal(showReasoning({ execution_context: 'user', thinking_enabled: true }), true);
  assert.equal(showReasoning({ thinking_enabled: false }), false);
  assert.equal(showReasoning({ execution_context: 'user', thinking_enabled: false }), false);
  assert.equal(showReasoning({ execution_context: 'agent' }), false);
  assert.equal(showReasoning({ execution_context: 'system' }), false);
  assert.equal(showReasoning(undefined), true);
});
