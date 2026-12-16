import { test } from 'node:test';
import assert from 'node:assert/strict';
import { boundedContent } from '../content/functions/lib/raisin/ai/agent-run-reducer/state.js';
import { applyBudget, buildSystemPrompt } from '../content/functions/lib/raisin/ai/agent-run-model-turn/context.js';
import { todayLine, callerTimeZone } from '../content/functions/lib/raisin/ai/agent-shared/clock.js';

const SKILL = { status: 'succeeded', result: { body: 'z'.repeat(21113) } };

test('a load-skill result is never bounded; other tools still are', () => {
  assert.equal(boundedContent(SKILL, 8000, 'op', 'load-skill'), SKILL);
  assert.equal(boundedContent(SKILL, 8000, 'op', 'load_skill'), SKILL);
  assert.equal(boundedContent(SKILL, 8000, 'op', 'search').truncated, true);
});

test('a skill result survives the per-turn cap, even the emergency one', () => {
  const big = 'y'.repeat(30000);
  const h = [
    { role: 'system', content: 's' },
    { role: 'tool', name: 'load-skill', tool_call_id: 'a', content: big },
    { role: 'tool', name: 'search', tool_call_id: 'b', content: big },
  ];
  const out = applyBudget(h, { budgetTokens: 1e6, maxToolChars: 8000 });
  const msgs = out.messages || out.history || out;
  const list = Array.isArray(msgs) ? msgs : [];
  assert.equal(list.find((m) => m.name === 'load-skill').content.length, 30000);
  assert.ok(list.find((m) => m.name === 'search').content.length < 30000);
});

test('today line uses the person zone and a fixed clock', () => {
  const now = new Date('2026-12-15T21:58:00Z');
  assert.match(todayLine(now, 'Europe/Zurich'), /^Today is Tuesday, 2026-12-15, 22:58 \(Europe\/Zurich\)\./);
  assert.match(todayLine(now, 'Pacific/Auckland'), /Wednesday, 2026-12-16, 10:58/);
  assert.match(todayLine(now, 'Not/AZone'), /\(.+\)\./); // falls back, never throws
  assert.equal(callerTimeZone({ caller: { preferences: { timezone: 'Europe/Zurich' } } }), 'Europe/Zurich');
  assert.equal(callerTimeZone(null), null);
});

test('system prompt ends with today, computed per call', async () => {
  const args = { agentProps: { system_prompt: 'P' }, request: {}, memoryOwner: null, skills: [], definitions: [], timeZone: 'Europe/Zurich' };
  const a = await buildSystemPrompt({ ...args, now: new Date('2026-12-15T21:58:00Z') });
  const b = await buildSystemPrompt({ ...args, now: new Date('2026-12-16T09:00:00Z') });
  assert.ok(a.startsWith('P\n\n'));
  assert.match(a, /Today is Tuesday, 2026-12-15, 22:58 \(Europe\/Zurich\)\.[^\n]*$/);
  assert.match(b, /Wednesday, 2026-12-16, 10:00/);
});

import { readProfileTimezone, resolveRunTimeZone } from '../content/functions/lib/raisin/ai/agent-shared/clock.js';

test('profile zone keys match Studio tz-default, and the user node is read once per run', async () => {
  assert.equal(readProfileTimezone({ preferences: { time_zone: 'Asia/Tokyo' } }), 'Asia/Tokyo');
  assert.equal(readProfileTimezone({ tz: 'Europe/Zurich' }), 'Europe/Zurich');
  assert.equal(readProfileTimezone({ properties: { timezone: '+02:00' } }), '');
  let reads = 0;
  const rt = { context: { caller: { home: '/users/a' } }, nodes: { get: async () => { reads += 1; return { properties: { preferences: { timezone: 'Europe/Zurich' } } }; } } };
  assert.equal(await resolveRunTimeZone(rt, 'run-1'), 'Europe/Zurich');
  assert.equal(await resolveRunTimeZone(rt, 'run-1'), 'Europe/Zurich');
  assert.equal(reads, 1);
  assert.equal(await resolveRunTimeZone({ context: {} }, 'run-2'), null);
});

test('zone chain: person, agent timezone, host default_timezone, then server/UTC', async () => {
  const args = { agentProps: { system_prompt: 'P', default_timezone: 'Asia/Tokyo' }, request: {}, memoryOwner: null, skills: [], definitions: [] };
  const now = new Date('2026-12-15T21:58:00Z');
  assert.match(await buildSystemPrompt({ ...args, now, timeZone: 'Europe/Zurich' }), /\(Europe\/Zurich\)\./);
  assert.match(await buildSystemPrompt({ ...args, now, timeZone: null }), /\(Asia\/Tokyo\)\./);
  assert.match(await buildSystemPrompt({ ...args, agentProps: { ...args.agentProps, timezone: 'Europe/Zurich' }, now, timeZone: null }), /\(Europe\/Zurich\)\./);
  assert.match(await buildSystemPrompt({ ...args, agentProps: { system_prompt: 'P', default_timezone: 'Nope/Zone' }, now, timeZone: null }), /\(.+\)\./);
});

test('a profile node data.timezone counts, read from <home>/profile/public once per run', async () => {
  assert.equal(readProfileTimezone({ properties: { data: { timezone: 'Asia/Tokyo' } } }), 'Asia/Tokyo');
  const seen = [];
  const rt = { context: { caller: { home: '/users/b' } }, nodes: { get: async (ws, p) => { seen.push(p); return p.endsWith('/profile/public') ? { properties: { data: { timezone: 'Europe/Zurich' } } } : { properties: {} }; } } };
  assert.equal(await resolveRunTimeZone(rt, 'run-3'), 'Europe/Zurich');
  assert.deepEqual(seen, ['/users/b', '/users/b/profile/public']);
  assert.equal(await resolveRunTimeZone(rt, 'run-3'), 'Europe/Zurich');
  assert.equal(seen.length, 2);
});
