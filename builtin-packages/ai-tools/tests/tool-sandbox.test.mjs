/**
 * An agent with `tool_sandbox: true` has its own function tools routed to its
 * sandbox branch: the run record lists them (never a branch name), the
 * harness's functions and domain tools are left out, and a visitor's run never
 * gets the routing.
 *
 * Run: node --test builtin-packages/ai-tools/tests/tool-sandbox.test.mjs
 */
import test from 'node:test';
import assert from 'node:assert/strict';
import { fakeRaisin } from './support/fake-raisin.mjs';

fakeRaisin();
const { buildCreateRequest, toolSandbox } = await import('../content/functions/lib/raisin/ai/agent-shared/run-entry.js');

const TOOLS = [
  { name: 'search', kind: 'function', function_path: '/lib/mine/search', mutating: false },
  { name: 'save', kind: 'function', function_path: '/lib/mine/nested/save', mutating: true },
  { name: 'remember', kind: 'function', function_path: '/lib/raisin/ai/remember', mutating: true },
  { name: 'create-plan', kind: 'domain', domain_op: 'plan.create', function_path: '/lib/mine/not-routed' },
];
const base = {
  workspace: 'ai', chatPath: '/agents/helper/inbox/chats/c1', chat: { id: 'chat-1' },
  message: { id: 'm1', path: '/agents/helper/inbox/chats/c1/m1', properties: { content: 'try it' } },
  agentRef: 'functions:/agents/helper', tools: TOOLS, plan: null, senderId: 'user-1', actingUser: 'user-1',
};

test('the agent\'s own function tools are routed; harness and domain tools are not', () => {
  const req = buildCreateRequest({ ...base, agentProps: { tool_sandbox: true } });
  assert.deepEqual(req.executor_config.tool_sandbox, { tools: ['/lib/mine/search', '/lib/mine/nested/save'] });
});

test('the run record never names a branch', () => {
  const req = buildCreateRequest({ ...base, agentProps: { tool_sandbox: true } });
  assert.equal(JSON.stringify(req).includes('agent_sandbox'), false);
  assert.equal(req.executor_config.tool_sandbox.branch, undefined);
});

test('off by default, and only an explicit true turns it on', () => {
  for (const agentProps of [{}, { tool_sandbox: false }, { tool_sandbox: 'true' }, { tool_sandbox: 1 }]) {
    assert.equal(buildCreateRequest({ ...base, agentProps }).executor_config.tool_sandbox, undefined);
  }
});

test('run_config cannot smuggle a sandbox routing into the record', () => {
  const req = buildCreateRequest({ ...base, agentProps: { run_config: { tool_sandbox: { tools: ['/lib/raisin/ai/agent-run-project'] } } } });
  assert.equal(req.executor_config.tool_sandbox, undefined);
});

test('a visitor\'s run never gets the routing, and an agent with no own tools has none', () => {
  assert.equal(toolSandbox({ tool_sandbox: true }, TOOLS, true), null);
  assert.equal(toolSandbox({ tool_sandbox: true }, [TOOLS[2], TOOLS[3]], false), null);
  const req = buildCreateRequest({ ...base, senderId: 'visitor:abc', agentProps: { tool_sandbox: true } });
  assert.equal(req.executor_config.tool_sandbox, undefined);
});
