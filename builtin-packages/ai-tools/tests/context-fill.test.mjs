import assert from 'node:assert/strict';
import test from 'node:test';

import {
  fillLimit, overFillLimit, capText, keepCountByTokens, personRequests, mergeRequests,
  renderCheckpoint, joinIntoSystem, isContextLengthError, resultCapChars, explicitMessageThreshold,
  SUMMARIZE_SYSTEM_PROMPT,
} from '../content/functions/lib/raisin/ai/agent-shared/context-limits.js';
import { applyBudget, compactionLimit } from '../content/functions/lib/raisin/ai/agent-run-model-turn/context.js';

test('trigger: ~85% of a 128k window, at least 16k free', () => {
  assert.equal(fillLimit({}), 128000 - 19200);
  assert.equal(fillLimit({ context_window_tokens: 32000 }), 32000 - 16000);
  assert.equal(fillLimit({ context_window_tokens: 1000000 }), 850000);
  assert.ok(!overFillLimit(100000, {}));
  assert.ok(overFillLimit(100000, {}, 10000));
  assert.ok(overFillLimit(110000, {}));
});

test('an explicit max_context_tokens keeps the old 80% trigger; the message count stays a fallback', () => {
  assert.equal(compactionLimit({ max_context_tokens: 10000 }), 8000);
  assert.equal(compactionLimit({}), fillLimit({}));
  assert.equal(explicitMessageThreshold({}), 0);
  assert.equal(explicitMessageThreshold({ compact_threshold_messages: 12 }), 12);
});

test('cap keeps head and tail and says how much was cut', () => {
  const text = `HEAD${'x'.repeat(100000)}TAIL`;
  const out = capText(text, 40000);
  assert.ok(out.startsWith('HEAD'));
  assert.ok(out.endsWith('TAIL'));
  assert.match(out, /\[cut: \d+ chars omitted\]/);
  assert.ok(out.length < 40100);
  const n = Number(/\[cut: (\d+) chars/.exec(out)[1]);
  assert.equal(n, text.length - 40000);
  assert.equal(capText('short', 40000), 'short');
  assert.equal(resultCapChars({}), 40000);
  assert.equal(resultCapChars({ tool_result_cap_chars: 5000 }), 5000);
});

test('a capped error result is capped too (applyBudget caps any tool entry)', () => {
  const err = JSON.stringify({ error: 'e'.repeat(60000) });
  const { messages } = applyBudget([
    { role: 'system', content: 's' }, { role: 'user', content: 'go' },
    { role: 'assistant', content: '', tool_calls: [{ id: '1' }] }, { role: 'tool', content: err, tool_call_id: '1' },
  ], { budgetTokens: 100000 });
  assert.match(messages[3].content, /\[cut: \d+ chars omitted\]/);
});

test('keep count: newest messages that fit, never all, never none', () => {
  assert.equal(keepCountByTokens([100, 100, 100, 100], 250), 2);
  assert.equal(keepCountByTokens([100, 100, 100], 10000), 2);
  assert.equal(keepCountByTokens([5000, 100], 10), 1);
  assert.equal(keepCountByTokens([100], 10), 1);
});

test('requests and checkpoint: verbatim, merged, newest first when rendered', () => {
  const text = (p) => p.content;
  const msgs = [
    { properties: { role: 'user', content: 'first ask' } },
    { properties: { role: 'assistant', content: 'ok' } },
    { properties: { role: 'user', content: 'second ask' } },
  ];
  const fresh = personRequests(msgs, text);
  assert.deepEqual(fresh, ['first ask', 'second ask']);
  const merged = mergeRequests(['older ask'], fresh);
  assert.deepEqual(merged, ['older ask', 'first ask', 'second ask']);
  const many = mergeRequests(Array.from({ length: 20 }, (_, i) => `r${i}`), []);
  assert.equal(many.length, 8);
  assert.equal(many.at(-1), 'r19');
  const block = renderCheckpoint({ summary: '## Objective\nship it', requests: merged, checkpoint: { run_id: 'r' } });
  assert.ok(block.indexOf('second ask') < block.indexOf('older ask'), 'newest first');
  assert.match(block, /## Objective/);
  assert.match(block, /run_id/);
  for (const h of ['Objective', 'Decisions', 'Work state', 'Next move', 'Relevant items', 'Important context']) {
    assert.ok(SUMMARIZE_SYSTEM_PROMPT.includes(h), h);
  }
});

test('the checkpoint joins the ONE system message', () => {
  const out = joinIntoSystem([{ role: 'system', content: 'prompt' }, { role: 'user', content: 'hi' }], 'CHECKPOINT');
  assert.equal(out.filter((m) => m.role === 'system').length, 1);
  assert.equal(out[0].content, 'prompt\n\nCHECKPOINT');
  const none = joinIntoSystem([{ role: 'user', content: 'hi' }], 'C');
  assert.equal(none[0].role, 'system');
  assert.equal(none.filter((m) => m.role === 'system').length, 1);
});

test('after dropping exchanges: one system message and no orphaned tool result', () => {
  const big = 'x'.repeat(8000);
  const history = [{ role: 'system', content: 'sys' }, { role: 'user', content: 'a' }];
  for (let i = 0; i < 6; i += 1) {
    history.push({ role: 'assistant', content: '', tool_calls: [{ id: `c${i}` }] });
    history.push({ role: 'tool', content: big, tool_call_id: `c${i}` });
  }
  history.push({ role: 'user', content: 'now' });
  const { messages, dropped } = applyBudget(history, { budgetTokens: 3000, maxToolChars: 4000 });
  assert.ok(dropped > 0);
  assert.equal(messages.filter((m) => m.role === 'system').length, 1);
  assert.notEqual(messages[1].role, 'tool');
  messages.forEach((m, i) => { if (m.role === 'tool') assert.equal(messages[i - 1].role === 'assistant' || messages[i - 1].role === 'tool', true); });
});

test('provider context-length errors are recognized', () => {
  assert.ok(isContextLengthError(new Error('This model\'s maximum context length is 32768 tokens')));
  assert.ok(isContextLengthError('prompt is too long: 250000 tokens > 200000'));
  assert.ok(isContextLengthError({ message: 'context_length_exceeded' }));
  assert.ok(!isContextLengthError(new Error('rate limit exceeded')));
});
