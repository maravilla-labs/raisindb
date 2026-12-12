/**
 * An agent's `sandbox_tools` list says which of its function tools run on its
 * sandbox branch: the run record lists exactly those that are also among the
 * run's tools (never a branch name); every other tool, the harness's functions
 * and domain tools stay where they were, and a visitor's run never gets the
 * routing.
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

const LIST = ['/lib/mine/search', '/lib/mine/nested/save'];

test('only the listed function tools are routed; the agent\'s other tools stay on main', () => {
  const req = buildCreateRequest({ ...base, agentProps: { sandbox_tools: ['/lib/mine/search'] } });
  assert.deepEqual(req.executor_config.tool_sandbox, { tools: ['/lib/mine/search'] });
});

test('a listed path the agent does not have is not routed, and harness and domain tools never are', () => {
  const req = buildCreateRequest({
    ...base,
    agentProps: { sandbox_tools: [...LIST, '/lib/other/not-mine', '/lib/raisin/ai/remember', '/lib/mine/not-routed'] },
  });
  assert.deepEqual(req.executor_config.tool_sandbox, { tools: LIST });
});

test('the run record never names a branch', () => {
  const req = buildCreateRequest({ ...base, agentProps: { sandbox_tools: LIST } });
  assert.equal(JSON.stringify(req).includes('agent_sandbox'), false);
  assert.equal(req.executor_config.tool_sandbox.branch, undefined);
});

test('empty or malformed lists route nothing', () => {
  for (const agentProps of [{}, { sandbox_tools: [] }, { sandbox_tools: 'x' }, { sandbox_tools: [1, null, ''] }, { tool_sandbox: true }]) {
    assert.equal(buildCreateRequest({ ...base, agentProps }).executor_config.tool_sandbox, undefined);
  }
});

test('run_config cannot smuggle a sandbox routing into the record', () => {
  const req = buildCreateRequest({ ...base, agentProps: { run_config: { tool_sandbox: { tools: ['/lib/raisin/ai/agent-run-project'] } } } });
  assert.equal(req.executor_config.tool_sandbox, undefined);
});

test('a visitor\'s run never gets the routing', () => {
  assert.equal(toolSandbox({ sandbox_tools: LIST }, TOOLS, true), null);
  const req = buildCreateRequest({ ...base, senderId: 'visitor:abc', agentProps: { sandbox_tools: LIST } });
  assert.equal(req.executor_config.tool_sandbox, undefined);
});
