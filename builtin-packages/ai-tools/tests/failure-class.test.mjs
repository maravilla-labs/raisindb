import test from 'node:test';
import assert from 'node:assert/strict';
import { classifyTurnFailure } from '../content/functions/lib/raisin/ai/agent-run-model-turn/failure-class.js';

const c = (message, extra = {}) => classifyTurnFailure(Object.assign(new Error(message), extra));

test('our own bad request is `request`, not busy', () => {
  assert.equal(c("Backend error: Stream AI completion failed: API request failed: 'tools' : maximum number of items is 128"), 'request');
  assert.equal(c('API request failed: HTTP 400 invalid_request_error'), 'request');
  assert.equal(c("This model's maximum context length is 8192 tokens"), 'request');
  assert.equal(c('HTTP 422 invalid schema for function x'), 'request');
});
test('429 is rate_limit; 5xx and timeouts are upstream', () => {
  assert.equal(c('API request failed: HTTP 429 too many requests'), 'rate_limit');
  assert.equal(c('x', { error_class: 'rate_limited' }), 'rate_limit');
  assert.equal(c('API request failed: HTTP 503 service unavailable'), 'upstream');
  assert.equal(c('request timed out'), 'upstream');
  assert.equal(c('boom', { error_class: 'transient' }), 'upstream');
});
test('code errors stay internal, config stays config, unknown provider failure stays provider', () => {
  assert.equal(classifyTurnFailure(new TypeError('x is not a function')), 'internal');
  assert.equal(c('provider configuration not found'), 'config');
  assert.equal(c('Backend error: weird'), 'provider');
});
