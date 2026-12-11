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
