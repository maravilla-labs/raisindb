import assert from 'node:assert/strict';
import test from 'node:test';
import { classifyTurnFailure } from '../content/functions/lib/raisin/ai/agent-run-model-turn/failure-class.js';

test('an exception in our own code is internal, not a provider failure', () => {
  assert.equal(classifyTurnFailure(new ReferenceError('Intl is not defined')), 'internal');
  assert.equal(classifyTurnFailure(Object.assign(new TypeError('x is undefined'), { error_class: 'provider' })), 'internal');
});
test('missing configuration is config', () => {
  assert.equal(classifyTurnFailure(new Error('Configuration not found')), 'config');
  assert.equal(classifyTurnFailure(Object.assign(new Error('no provider'), { error_class: 'not_found' })), 'config');
  assert.equal(classifyTurnFailure(Object.assign(new Error('x'), { error_class: 'config' })), 'config');
});
test('provider failures stay provider / rate_limit / upstream', () => {
  assert.equal(classifyTurnFailure(new Error('API request failed: HTTP 502 Bad Gateway')), 'upstream');
  assert.equal(classifyTurnFailure(Object.assign(new Error('HTTP 429'), { error_class: 'rate_limited' })), 'rate_limit');
  assert.equal(classifyTurnFailure(Object.assign(new Error('timed out'), { error_class: 'timeout' })), 'upstream');
  assert.equal(classifyTurnFailure(Object.assign(new Error('bad'), { error_class: 'malformed_output' })), 'malformed_output');
  assert.equal(classifyTurnFailure('boom'), 'provider');
});
