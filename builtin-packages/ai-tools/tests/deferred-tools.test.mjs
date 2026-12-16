import test from 'node:test';
import assert from 'node:assert/strict';
import { initState } from '../content/functions/lib/raisin/ai/agent-run-reducer/state.js';
import { offers, facts } from '../content/functions/lib/raisin/ai/agent-run-reducer/steps.js';
import { findToolsResult, markUsed, deferralOf } from '../content/functions/lib/raisin/ai/agent-run-reducer/deferred.js';
import { renderFacts } from '../content/functions/lib/raisin/ai/agent-run-model-turn/context.js';

function many(n, extra = {}) {
  const tools = [];
  for (let i = 0; i < n; i++) tools.push({ name: `tool-${i}`, kind: 'function', function_path: `/lib/t/${i}`, description: i === 90 ? 'send a mail to a person' : `does thing ${i}` });
  tools.push({ name: 'load-skill', kind: 'function', function_path: '/lib/raisin/ai/load-skill' });
  tools.push({ name: 'create_plan', kind: 'domain', domain_op: 'plan.create' });
  return initState({ text: 'hi', tools, config: extra }, 1);
}

test('under the cap everything is offered, no find-tools', () => {
  const s = many(10);
  const o = offers(s);
  assert.equal(o.length, 12);
  assert.ok(!o.some((t) => t.name === 'find-tools'));
});

test('over the cap: core + find-tools only, well under the limit; names go to the prompt', () => {
  const s = many(98);
  const o = offers(s);
  assert.ok(o.length <= 64, String(o.length));
  assert.ok(o.some((t) => t.name === 'find-tools'));
  assert.ok(o.some((t) => t.name === 'load-skill') && o.some((t) => t.name === 'create_plan'));
  assert.ok(!o.some((t) => t.name === 'tool-5'));
  const f = facts(s);
  assert.ok(f.deferred_tools.includes('tool-5'));
  assert.match(renderFacts(f), /find-tools/);
});

test('find-tools loads matches for later turns; used tools stay', () => {
  const s = many(98);
  const r = findToolsResult(s, { query: 'send mail' });
  assert.equal(r.loaded[0].name, 'tool-90');
  assert.ok(offers(s).some((t) => t.name === 'tool-90'));
  markUsed(s, 'tool-7');
  assert.ok(offers(s).some((t) => t.name === 'tool-7'));
  assert.equal(findToolsResult(s, { query: 'select:tool-8' }).loaded[0].name, 'tool-8');
});

test('max_tools from config is respected and the core flag keeps a tool on', () => {
  const s = many(30, { max_tools: 10 });
  s.tools[3].core = true;
  const o = offers(s);
  assert.ok(o.length <= 10);
  assert.ok(o.some((t) => t.name === 'tool-3'));
  assert.equal(deferralOf(many(98)).active, true);
});
