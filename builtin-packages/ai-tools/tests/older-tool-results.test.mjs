/** Older tool results are shortened, the newest stay whole, skill loads are never cut. */
import test from 'node:test';
import assert from 'node:assert/strict';
import { shortenOlderResults, DEFAULT_RECENT_RESULTS } from '../content/functions/lib/raisin/ai/agent-run-model-turn/context-older.js';

const BIG = 'x'.repeat(5000);
function history(n, names = []) {
  const h = [{ role: 'system', content: 'sys' }];
  for (let i = 0; i < n; i += 1) {
    h.push({ role: 'assistant', content: '', tool_calls: [{ id: `c${i}`, type: 'function', function: { name: names[i] || 'look', arguments: '{}' } }] });
    h.push({ role: 'tool', tool_call_id: `c${i}`, name: names[i] || 'look', content: `${i}:${BIG}` });
  }
  return h;
}
const tools = (h) => h.filter((e) => e.role === 'tool');

test('the newest results stay whole, older ones keep their head and a note', () => {
  const { history: h, shortened } = shortenOlderResults(history(10), {});
  const t = tools(h);
  assert.equal(shortened, 10 - DEFAULT_RECENT_RESULTS);
  for (const e of t.slice(-DEFAULT_RECENT_RESULTS)) assert.ok(e.content.length > 5000);
  for (const e of t.slice(0, 10 - DEFAULT_RECENT_RESULTS)) {
    assert.ok(e.content.length < 1000, e.content.length);
    assert.match(e.content, /call the tool again/);
  }
  assert.equal(h.length, history(10).length, 'nothing is dropped, pairing intact');
  assert.deepEqual(h.map((e) => e.tool_call_id), history(10).map((e) => e.tool_call_id));
});

test('a skill load is never shortened', () => {
  const names = ['functions_load_skill', 'load-skill'];
  const { history: h } = shortenOlderResults(history(10, names), {});
  assert.ok(tools(h)[0].content.length > 5000);
  assert.ok(tools(h)[1].content.length > 5000);
});

test('the agent can tune or switch it off', () => {
  assert.equal(shortenOlderResults(history(10), { older_tool_result_chars: 0 }).shortened, 0);
  assert.equal(shortenOlderResults(history(10), { recent_tool_results: 2 }).shortened, 8);
  const { history: h } = shortenOlderResults(history(3), { recent_tool_results: 0, older_tool_result_chars: 100 });
  assert.ok(tools(h).every((e) => e.content.length < 200));
});
