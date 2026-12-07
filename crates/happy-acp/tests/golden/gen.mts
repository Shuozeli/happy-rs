// Golden-output generator for the `happy-acp` crate.
//
// Runs the REAL happy-cli TypeScript sources and the real `@agentclientprotocol/sdk` zod schemas on
// the cases below and records their raw outputs; the Rust tests (`tests/golden.rs`) replay the same
// cases through the port and compare after normalizing random ids / timestamps.
//
// Usage (from anywhere; node >= 20, tsx from the happy checkout):
//   tsx gen.mts <out.json>
// HAPPY_ROOT overrides the happy checkout location (default ~/projects/happy).

import { mkdtempSync, writeFileSync, readFileSync, existsSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';

// Never touch ~/.happy: the TS logger writes under HAPPY_HOME_DIR.
const home = mkdtempSync(join(tmpdir(), 'happy-acp-golden-'));
process.env.HAPPY_HOME_DIR = home;
delete process.env.DEBUG;

const root = process.env.HAPPY_ROOT ?? `${process.env.HOME}/projects/happy`;
const cli = `${root}/packages/happy-cli/src`;
const here = dirname(fileURLToPath(import.meta.url));
const fakeAgent = join(here, '..', 'fake_acp_agent.py');

const zod = await import(`${root}/node_modules/@agentclientprotocol/sdk/dist/schema/zod.gen.js`);
const { AcpBackend } = await import(`${cli}/agent/acp/AcpBackend.ts`);
const handlers = await import(`${cli}/agent/acp/sessionUpdateHandlers.ts`);
const { AcpSessionManager } = await import(`${cli}/agent/acp/AcpSessionManager.ts`);
const meta = await import(`${cli}/agent/acp/sessionConfigMetadata.ts`);
const { MessageAdapter } = await import(`${cli}/agent/adapters/MessageAdapter.ts`);
const { DefaultTransport } = await import(`${cli}/agent/transport/DefaultTransport.ts`);
const { GeminiTransport } = await import(`${cli}/agent/transport/handlers/GeminiTransport.ts`);
const opts = await import(`${cli}/gemini/utils/optionsParser.ts`);
const { ConversationHistory } = await import(`${cli}/gemini/utils/conversationHistory.ts`);
const { GeminiReasoningProcessor } = await import(`${cli}/gemini/utils/reasoningProcessor.ts`);
const { GeminiDiffProcessor } = await import(`${cli}/gemini/utils/diffProcessor.ts`);
const { GeminiPermissionHandler } = await import(`${cli}/gemini/utils/permissionHandler.ts`);
const { BasePermissionHandler } = await import(`${cli}/utils/BasePermissionHandler.ts`);
const pkgVersion = JSON.parse(readFileSync(`${root}/packages/happy-cli/package.json`, 'utf8')).version;

const out: any = { pkgVersion, schema: [], handlers: [], sessionManager: [], adapter: [], configMetadata: [], gemini: {}, permissions: [], process: [] };

// ------------------------------------------------------------------ schema (zod parse)

const schemaCases: Array<[string, any]> = [
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'hi', extra: 1 } } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'hi', annotations: { audience: ['user'], priority: 0.5, x: 1 }, _meta: { a: 1 } } } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'agent_message_chunk', content: { type: 'image', data: 'AA', mimeType: 'image/png' } } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'agent_message_chunk', content: { type: 'resource_link', uri: 'file:///a', name: 'a', size: 3 } } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'agent_message_chunk', content: { type: 'resource', resource: { uri: 'file:///a', text: 'x', mimeType: null } } } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'agent_message_chunk', content: { type: 'resource', resource: { uri: 'file:///a', blob: 'AA' } } } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'agent_message_chunk', content: { type: 'bogus', text: 'x' } } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'agent_thought_chunk', content: { type: 'text', text: '**T**\nx' } } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'user_message_chunk', content: { type: 'text', text: 'u' } } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'tool_call', toolCallId: 't', title: 'Read', kind: 'other', status: 'pending', content: [], locations: [] } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'tool_call', toolCallId: 't', title: 'Read', kind: 'read', status: 'in_progress', rawInput: { path: '/a' }, locations: [{ path: '/a', line: 3, x: 1 }] } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'tool_call', toolCallId: 't', title: 't', kind: 'bogus' } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'tool_call', toolCallId: 't' } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'tool_call', toolCallId: 't', title: 'x', status: 'weird' } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'tool_call_update', toolCallId: 'x', status: 'completed', content: null, extra: 1, kind: 'execute' } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'tool_call_update', toolCallId: 'x', status: 'failed', content: [{ type: 'content', content: { type: 'text', text: 'boom' } }, { type: 'diff', path: '/a', oldText: null, newText: 'n' }, { type: 'terminal', terminalId: 'term' }], rawOutput: { error: 'e' } } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'tool_call_update', toolCallId: 'x', content: [{ type: 'diff', path: '/a', newText: 'n', _meta: null }] } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'plan', entries: [{ content: 'a', priority: 'high', status: 'pending' }, { content: 'b', priority: 'low', status: 'completed', x: 1 }] } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'plan', entries: [{ content: 'a', priority: 'urgent', status: 'pending' }] } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'plan', plan: { entries: [] } } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'available_commands_update', availableCommands: [{ name: 'x', description: 'd', input: null }, { name: 'y', description: 'e', input: { hint: 'h', extra: 1 } }] } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'available_commands_update', availableCommands: [{ name: 'x' }] } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'current_mode_update', currentModeId: 'plan' } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'config_option_update', configOptions: [{ id: 'model', name: 'Model', type: 'select', category: 'model', currentValue: 'a', options: [{ value: 'a', name: 'A', description: null }, { value: 'b', name: 'B' }] }] } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'config_option_update', configOptions: [{ id: 'm', name: 'M', type: 'select', currentValue: 'a', options: [{ group: 'g', name: 'G', options: [{ value: 'a', name: 'A' }] }] }] } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'config_option_update', configOptions: [{ id: 'm', name: 'M', type: 'select', category: 'other', currentValue: 'a', options: [] }] } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'config_option_update', configOptions: [{ id: 'm', name: 'M', type: 'toggle', currentValue: 'a', options: [] }] } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'config_option_update', configOptions: [{ id: 'm', name: 'M', type: 'select', currentValue: 'a', options: [{ value: 'a', name: 'A' }, { group: 'g', name: 'G', options: [] }] }] } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'config_options_update', configOptions: [] } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'session_info_update', title: 'T', updatedAt: null, x: 1 } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'usage_update', used: 10, size: 100, cost: { amount: 0.5, currency: 'USD' } } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'usage_update', used: -1, size: 100 } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'usage_update', used: 1.5, size: 100 } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'weird' } }],
  ['SessionNotification', { sessionId: 's', update: { sessionUpdate: 'agent_message_chunk', messageChunk: { textDelta: 'x' }, content: { type: 'text', text: 'y' } } }],
  ['SessionNotification', { update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'y' } } }],
  ['SessionNotification', { sessionId: 's', _meta: { a: 1 }, x: 2, update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'y' } } }],
  ['RequestPermissionRequest', { sessionId: 's', options: [{ optionId: 'proceed_once', name: 'Allow', kind: 'allow_once' }], toolCall: { toolCallId: 't1', id: 'zz', status: 'pending', title: 'Run', kind: 'execute', content: [{ type: 'content', content: { type: 'text', text: 'ls' } }] } }],
  ['RequestPermissionRequest', { sessionId: 's', options: [{ optionId: 'x', name: 'X', kind: 'bogus' }], toolCall: { toolCallId: 't1' } }],
  ['RequestPermissionRequest', { sessionId: 's', options: [], toolCall: { toolCallId: 't', kind: 'other', content: [], toolName: 'n', input: { a: 1 } }, kind: 'k', input: { b: 2 } }],
  ['RequestPermissionRequest', { sessionId: 's', toolCall: { toolCallId: 't' } }],
  ['ReadTextFileRequest', { sessionId: 's', path: '/a', line: 1, limit: null }],
  ['WriteTextFileRequest', { sessionId: 's', path: '/a' }],
  ['CreateTerminalRequest', { sessionId: 's', command: 'ls', args: ['-l'], env: [{ name: 'A', value: 'b' }], outputByteLimit: 10 }],
];
for (const [def, input] of schemaCases) {
  const r = zod[`z${def}`].safeParse(input);
  out.schema.push({ def, input, ok: r.success, value: r.success ? r.data : null });
}

// ------------------------------------------------------------------ fake timers

type FakeTimer = { id: number; ms: number; fn: () => void; cleared: boolean };
let timers: FakeTimer[] = [];
let timerSeq = 0;
const realSetTimeout = globalThis.setTimeout;
const realClearTimeout = globalThis.clearTimeout;
const realNow = Date.now;
function installFakeTimers(now: number) {
  timers = [];
  (globalThis as any).setTimeout = (fn: () => void, ms: number) => {
    const t = { id: ++timerSeq, ms, fn, cleared: false };
    timers.push(t);
    return t;
  };
  (globalThis as any).clearTimeout = (t: any) => {
    if (t && typeof t === 'object' && 'cleared' in t) t.cleared = true;
  };
  Date.now = () => now;
}
function restoreTimers() {
  globalThis.setTimeout = realSetTimeout;
  globalThis.clearTimeout = realClearTimeout;
  Date.now = realNow;
}

// ------------------------------------------------------------------ handlers (AcpBackend dispatch)

const U = (update: any) => ({ op: 'update', update });
const handlerCases: Array<{ name: string; transport: 'default' | 'gemini'; ops: any[] }> = [
  {
    name: 'chunks_idle', transport: 'default', ops: [
      U({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'Hello' } }),
      U({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: ' world' } }),
      U({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: '**Thinking**\nabout it' } }),
      U({ sessionUpdate: 'agent_message_chunk', content: { type: 'image', data: 'AA', mimeType: 'image/png' } }),
      U({ sessionUpdate: 'agent_thought_chunk', content: { type: 'text', text: 'hmm' } }),
      { op: 'fire_idle' },
      U({ sessionUpdate: 'user_message_chunk', content: { type: 'text', text: 'echo' } }),
    ],
  },
  {
    name: 'tool_lifecycle', transport: 'default', ops: [
      U({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'Let me look' } }),
      U({ sessionUpdate: 'tool_call', toolCallId: 't1', title: 'Read', kind: 'read', status: 'pending', content: [], locations: [{ path: '/a' }] }),
      U({ sessionUpdate: 'tool_call', toolCallId: 't1', title: 'Read', kind: 'read' }),
      U({ sessionUpdate: 'tool_call_update', toolCallId: 't1', status: 'in_progress' }),
      U({ sessionUpdate: 'tool_call', toolCallId: 't2', title: 'Think', kind: 'think', status: 'in_progress', content: [{ type: 'content', content: { type: 'text', text: 'x' } }] }),
      U({ sessionUpdate: 'tool_call_update', toolCallId: 't1', status: 'completed', content: [{ type: 'content', content: { type: 'text', text: 'file' } }] }),
      U({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'more' } }),
      { op: 'fire_idle' },
      U({ sessionUpdate: 'tool_call_update', toolCallId: 't2', status: 'failed', content: [{ type: 'content', content: { type: 'text', text: 'boom' } }] }),
      U({ sessionUpdate: 'tool_call_update', toolCallId: 't3', status: 'pending', kind: 'execute' }),
      U({ sessionUpdate: 'tool_call_update', toolCallId: 't3', status: 'cancelled' }),
      U({ sessionUpdate: 'tool_call_update', toolCallId: 't4', status: 'completed' }),
      U({ sessionUpdate: 'tool_call_update', toolCallId: 't5', status: 'in_progress', kind: 'edit', content: [{ type: 'diff', path: '/b', newText: 'x' }] }),
      { op: 'fire_tool_timeout', id: 't5' },
      U({ sessionUpdate: 'tool_call', toolCallId: 't6', title: 'Done', kind: 'other', status: 'completed' }),
      U({ sessionUpdate: 'tool_call', toolCallId: 't7', title: 'Plain', kind: 'other', status: 'pending' }),
      U({ sessionUpdate: 'tool_call_update', toolCallId: 't7', status: 'failed', rawOutput: { x: 1 } }),
    ],
  },
  {
    name: 'gemini_tools', transport: 'gemini', ops: [
      U({ sessionUpdate: 'tool_call', toolCallId: 'change_title-1765', title: 'change_title', kind: 'other', status: 'pending', content: [] }),
      U({ sessionUpdate: 'tool_call', toolCallId: 'codebase_investigator-9', title: 'Investigate', kind: 'search', status: 'in_progress' }),
      U({ sessionUpdate: 'tool_call', toolCallId: 'think-1', title: 'think', kind: 'think', status: 'in_progress' }),
      { op: 'fire_tool_timeout', id: 'think-1' },
      U({ sessionUpdate: 'tool_call_update', toolCallId: 'codebase_investigator-9', status: 'failed' }),
      U({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'Hi' } }),
      U({ sessionUpdate: 'tool_call_update', toolCallId: 'change_title-1765', status: 'completed', content: [{ type: 'content', content: { type: 'text', text: 'ok' } }] }),
      { op: 'fire_idle' },
    ],
  },
  {
    name: 'events', transport: 'default', ops: [
      U({ sessionUpdate: 'available_commands_update', availableCommands: [{ name: 'init', description: 'Init', input: null }] }),
      U({ sessionUpdate: 'available_commands_update', availableCommands: [] }),
      U({ sessionUpdate: 'current_mode_update', currentModeId: 'plan' }),
      U({ sessionUpdate: 'current_mode_update', currentModeId: '' }),
      U({ sessionUpdate: 'config_option_update', configOptions: [{ id: 'model', name: 'Model', type: 'select', category: 'model', currentValue: 'a', options: [{ value: 'a', name: 'A' }] }] }),
      U({ sessionUpdate: 'plan', entries: [{ content: 'a', priority: 'high', status: 'pending' }] }),
      U({ sessionUpdate: 'session_info_update', title: 'T' }),
      U({ sessionUpdate: 'usage_update', used: 1, size: 2 }),
      U({ sessionUpdate: 'weird_update', plan: { x: 1 } }),
      U({ sessionUpdate: 'agent_message_chunk', messageChunk: { textDelta: 'legacy' }, content: { type: 'text', text: 'new' } }),
      U({ sessionUpdate: 'tool_call_update', status: 'completed' }),
      U({ sessionUpdate: 'tool_call', title: 'no id' }),
    ],
  },
  {
    name: 'counts', transport: 'default', ops: [
      { op: 'prompt_reset' },
      U({ sessionUpdate: 'tool_call_update', toolCallId: 'a', status: 'pending' }),
      U({ sessionUpdate: 'tool_call_update', toolCallId: 'a', status: 'in_progress' }),
      U({ sessionUpdate: 'tool_call_update', toolCallId: 'b', status: 'in_progress', kind: 'fetch' }),
      U({ sessionUpdate: 'tool_call', toolCallId: 'c', title: 'c', kind: 'move' }),
      U({ sessionUpdate: 'tool_call_update', toolCallId: 'a', status: 'completed' }),
      U({ sessionUpdate: 'tool_call_update', toolCallId: 'b', status: 'completed' }),
      U({ sessionUpdate: 'tool_call_update', toolCallId: 'c', status: 'completed' }),
    ],
  },
];

function timerState(b: any) {
  const idle = b.idleTimeout && !b.idleTimeout.cleared ? b.idleTimeout.ms : null;
  const tools: Record<string, number> = {};
  for (const [id, t] of b.toolCallTimeouts.entries()) tools[id] = t.ms;
  return { idle, tools };
}

for (const c of handlerCases) {
  installFakeTimers(1_000_000);
  const transportHandler = c.transport === 'gemini' ? new GeminiTransport() : new DefaultTransport('fake');
  const b: any = new AcpBackend({ agentName: 'fake', cwd: '/tmp', command: 'none', transportHandler });
  const emitted: any[] = [];
  b.onMessage((m: any) => emitted.push(m));
  const results: any[] = [];
  for (const op of c.ops) {
    emitted.length = 0;
    let valid = true;
    if (op.op === 'update') {
      const parsed = zod.zSessionNotification.safeParse({ sessionId: 's', update: op.update });
      valid = parsed.success;
      if (parsed.success) b.handleSessionUpdate(parsed.data);
    } else if (op.op === 'fire_idle') {
      const t = b.idleTimeout;
      if (t && !t.cleared) t.fn();
    } else if (op.op === 'fire_tool_timeout') {
      const t = b.toolCallTimeouts.get(op.id);
      if (t && !t.cleared) t.fn();
    } else if (op.op === 'prompt_reset') {
      b.toolCallCountSincePrompt = 0;
    }
    results.push({ valid, emitted: JSON.parse(JSON.stringify(emitted)), active: [...b.activeToolCalls].sort(), count: b.toolCallCountSincePrompt, timers: timerState(b) });
  }
  restoreTimers();
  out.handlers.push({ ...c, results });
}

// Direct helper functions.
out.helpers = {
  parseArgs: [[[1, 2]], [{ a: 1 }], ['s'], [null], [undefined]].map(([x]) => ({ input: x === undefined ? '__undefined__' : x, output: handlers.parseArgsFromContent(x) })),
  errorDetail: ['boom', '', 0, 5, null, [1], { error: 'e' }, { error: { message: 'm' } }, { error: { code: 1 } }, { error: [1] }, { message: 'mm' }, { status: 's' }, { status: '', reason: 'r' }, { a: 'x'.repeat(600) }].map((x) => ({ input: x, output: handlers.extractErrorDetail(x) ?? null })),
};

// ------------------------------------------------------------------ AcpSessionManager

const m = (x: any) => x;
const smCases: Array<{ name: string; ops: any[] }> = [
  {
    name: 'turn_text_tools', ops: [
      { op: 'start' }, { op: 'start' },
      { op: 'map', msg: m({ type: 'status', status: 'running' }) },
      { op: 'map', msg: m({ type: 'event', name: 'thinking', payload: { text: '\n\nPlan', streaming: true } }) },
      { op: 'map', msg: m({ type: 'event', name: 'thinking', payload: { text: 'ning\n', streaming: true } }) },
      { op: 'map', msg: m({ type: 'model-output', textDelta: '\nHello' }) },
      { op: 'map', msg: m({ type: 'model-output', textDelta: ' world\n\n' }) },
      { op: 'map', msg: m({ type: 'tool-call', toolName: 'read', args: { items: [] }, callId: 'c1' }) },
      { op: 'map', msg: m({ type: 'tool-result', toolName: 'read', result: { status: 'approved' }, callId: 'perm-1' }) },
      { op: 'map', msg: m({ type: 'tool-result', toolName: 'read', result: 'x', callId: 'c1' }) },
      { op: 'map', msg: m({ type: 'model-output', textDelta: '' }) },
      { op: 'map', msg: m({ type: 'model-output', fullText: 'ignored' }) },
      { op: 'map', msg: m({ type: 'event', name: 'thinking', payload: 'non streaming\n' }) },
      { op: 'map', msg: m({ type: 'event', name: 'thinking', payload: { text: '\n\n' } }) },
      { op: 'map', msg: m({ type: 'model-output', textDelta: 'tail' }) },
      { op: 'map', msg: m({ type: 'event', name: 'available_commands', payload: [] }) },
      { op: 'map', msg: m({ type: 'permission-request', id: 'p', reason: 'r', payload: {} }) },
      { op: 'end', status: 'completed' },
      { op: 'end', status: 'completed' },
      { op: 'map', msg: m({ type: 'model-output', textDelta: 'no turn' }) },
      { op: 'map', msg: m({ type: 'tool-call', toolName: 'x', args: {}, callId: 'c1' }) },
      { op: 'end', status: 'failed' },
      { op: 'start' },
      { op: 'map', msg: m({ type: 'tool-result', toolName: 'x', result: null, callId: 'c1' }) },
      { op: 'map', msg: m({ type: 'event', name: 'thinking', payload: { text: 'only thinking', streaming: true } }) },
      { op: 'end', status: 'cancelled' },
    ],
  },
];
for (const c of smCases) {
  installFakeTimers(5000);
  const sm = new AcpSessionManager();
  const results = c.ops.map((op) => (op.op === 'start' ? sm.startTurn() : op.op === 'end' ? sm.endTurn(op.status) : sm.mapMessage(op.msg)));
  restoreTimers();
  out.sessionManager.push({ ...c, results });
}

// ------------------------------------------------------------------ MessageAdapter

const adapterMsgs = [
  { type: 'model-output', textDelta: 'a' }, { type: 'model-output', fullText: 'b' }, { type: 'model-output' },
  { type: 'status', status: 'error', detail: 'd' }, { type: 'status', status: 'idle' },
  { type: 'tool-call', toolName: 't', args: { a: 1 }, callId: 'c' },
  { type: 'tool-result', toolName: 't', result: { x: 1 }, callId: 'c' }, { type: 'tool-result', toolName: 't', callId: 'c' },
  { type: 'permission-request', id: 'p', reason: 'r', payload: { a: 1 } },
  { type: 'permission-response', id: 'p', approved: false },
  { type: 'fs-edit', description: 'd', diff: '@@', path: '/a' }, { type: 'fs-edit', description: 'd' },
  { type: 'terminal-output', data: 'x' },
  { type: 'event', name: 'thinking', payload: { text: 't' } },
  { type: 'token-count', input: 1, output: 2 },
  { type: 'exec-approval-request', call_id: 'e', command: 'ls' },
  { type: 'patch-apply-begin', call_id: 'p', auto_approved: true, changes: { a: { add: 1 } } },
  { type: 'patch-apply-begin', call_id: 'p', changes: {} },
  { type: 'patch-apply-end', call_id: 'p', stdout: 'o', success: true },
];
for (const agentType of ['gemini', 'opencode']) {
  for (const includeRaw of [false, true]) {
    const a = new MessageAdapter({ agentType, includeRaw });
    for (const msg of adapterMsgs) out.adapter.push({ agentType, includeRaw, msg, mobile: JSON.parse(JSON.stringify(a.toMobile(msg))) });
  }
}

// ------------------------------------------------------------------ sessionConfigMetadata

const baseMd = { path: '/p', host: 'h', homeDir: '/h', happyHomeDir: '/hh', happyLibDir: '/l', happyToolsDir: '/t', models: [{ code: 'old', value: 'Old' }], currentModelCode: 'old', thoughtLevels: [{ code: 'x', value: 'X' }], currentThoughtLevelCode: 'x' };
const cfgOpts = [
  { id: 'mode', name: 'Mode', type: 'select', category: 'mode', currentValue: 'ask', options: [{ value: 'ask', name: 'Ask', description: 'Asks' }, { value: 'code', name: 'Code', description: null }] },
  { id: 'model', name: 'Model', type: 'select', category: 'model', currentValue: 'm2', options: [{ group: 'g1', name: 'G1', options: [{ value: 'm1', name: 'M1' }, { value: 'm2', name: 'M2', description: 'two' }, { bad: 1 }] }, { value: 'm3', name: 'M3' }] },
  { id: 'think', name: 'Think', type: 'select', category: 'thought_level', currentValue: 'hi', options: [{ value: 'hi', name: 'High' }] },
  { id: 'other', name: 'Other', type: 'select', category: 'other', currentValue: 'z', options: [] },
  { id: 'model2', name: 'Model 2', type: 'select', category: 'model', currentValue: 'q', options: [] },
];
const modes = { currentModeId: 'default', availableModes: [{ id: 'default', name: 'Default', description: null }, { id: 'yolo', name: 'YOLO', description: 'go' }, { id: 'plan', name: 'Plan' }] };
const models = { currentModelId: 'gemini-2.5-pro', availableModels: [{ modelId: 'gemini-2.5-pro', name: 'Pro', description: 'best' }, { modelId: 'gemini-2.5-flash', name: 'Flash', description: null }] };
const snaps: any[] = [
  { configOptions: cfgOpts }, { configOptions: [] }, { configOptions: [cfgOpts[3]] }, { modes }, { models }, { modes, models }, { configOptions: cfgOpts, modes, models },
  { configOptions: [cfgOpts[0]], models }, { currentModeId: 'plan' }, { modes, currentModeId: 'yolo' }, { currentModeId: '' }, {}, { configOptions: null, modes: null, models: null },
];
for (const snapshot of snaps) out.configMetadata.push({ metadata: baseMd, snapshot, result: meta.mergeAcpSessionConfigIntoMetadata(baseMd as any, snapshot) });
out.configExtract = [[1], { configOptions: [2] }, { configOptions: 'x' }, null, 'x', modes, models, { availableModes: [], currentModeId: 1 }, { currentModeId: 'x' }, { currentModeId: '' }].map((p) => ({
  input: p,
  configOptions: meta.extractConfigOptionsFromPayload(p), modeState: meta.extractModeStateFromPayload(p), modelState: meta.extractModelStateFromPayload(p), currentModeId: meta.extractCurrentModeIdFromPayload(p),
}));

// ------------------------------------------------------------------ Gemini utils

const optionTexts = ['Pick:\n<options>\n<option>A</option>\n<option> B </option>\n</options>\nafter', 'none here', '<OPTIONS><option>x</option><Option>y</OPTION></options>', 'a <options>\n<option>multi\nline</option><option>ok</option></options> b <options><option>2nd</option></options>', '<options>\n<option></option>\n</options>', 'unterminated <options><option>a</option>', '  spaced  '];
out.gemini.options = optionTexts.map((t) => ({ input: t, parsed: opts.parseOptionsFromText(t), incomplete: opts.hasIncompleteOptions(t), xml: opts.formatOptionsXml(opts.parseOptionsFromText(t).options) }));

{
  const h = new ConversationHistory({ maxMessages: 4, maxCharacters: 60 });
  const ops: any[] = [['user', '  first   message '], ['user', 'first message'], ['assistant', 'reply one'], ['assistant', 'reply  one'], ['user', ''], ['user', 'x'.repeat(30)], ['assistant', 'y'.repeat(25)], ['user', 'z'], ['user', 'w']];
  const states: any[] = [];
  for (const [role, text] of ops) {
    if (role === 'user') h.addUserMessage(text); else h.addAssistantMessage(text);
    states.push({ size: h.size(), summary: h.getSummary(), context: h.getContextForNewSession() });
  }
  const big = new ConversationHistory();
  big.addUserMessage('é'.repeat(2100));
  out.gemini.history = { ops, states, big: big.getContextForNewSession() };
}

{
  const runs: any[] = [];
  const scripts: any[][] = [
    [['chunk', '**Plan'], ['chunk', 'ning** step one'], ['chunk', ' and two'], ['complete']],
    [['chunk', '**Whole title** in one'], ['complete']],
    [['chunk', 'untitled thought'], ['chunk', ' more'], ['complete'], ['complete']],
    [['chunk', '**T'], ['chunk', '** body'], ['abort'], ['complete']],
    [['chunk', '   '], ['complete']],
    [['chunk', '**Only**'], ['complete']],
    [['chunk', '*'], ['chunk', '*x** y'], ['complete']],
  ];
  for (const script of scripts) {
    const msgs: any[] = [];
    const r = new GeminiReasoningProcessor((x: any) => msgs.push(x));
    const steps = script.map(([op, arg]) => {
      msgs.length = 0;
      let ret: any = null;
      if (op === 'chunk') r.processChunk(arg); else if (op === 'complete') ret = r.complete(); else r.abort();
      return { op, arg: arg ?? null, ret, msgs: JSON.parse(JSON.stringify(msgs)) };
    });
    runs.push(steps);
  }
  out.gemini.reasoning = runs;
}

{
  const msgs: any[] = [];
  const d = new GeminiDiffProcessor((x: any) => msgs.push(x));
  const ops: any[] = [
    ['fs', '/a', 'desc', undefined], ['fs', '/a', 'desc', undefined], ['fs', '/a', undefined, '@@ -1'], ['fs', '', 'x', undefined],
    ['tool', 'edit', { diff: 'D', path: '/b', description: 'bd' }], ['tool', 'edit', { diff: 'D', path: '/b' }], ['tool', 'edit', { unified_diff: 'U', file: '/c' }],
    ['tool', 'edit', { changes: { '/d': { diff: 'dd' }, '/e': { add: 1 }, '/f': 'str' } }], ['tool', 'edit', 'plain'], ['tool', 'edit', null], ['reset'], ['fs', '/a', 'desc', undefined],
  ];
  const steps = ops.map((op) => {
    msgs.length = 0;
    if (op[0] === 'fs') d.processFsEdit(op[1], op[2], op[3]); else if (op[0] === 'tool') d.processToolResult(op[1], op[2], 'cid'); else d.reset();
    return { op: op.map((x: any) => (x === undefined ? '__undefined__' : x)), msgs: JSON.parse(JSON.stringify(msgs)) };
  });
  out.gemini.diff = steps;
}

{
  const g = new GeminiTransport();
  const d = new DefaultTransport('x');
  const ids = ['change_title-123', 'mcp__happy__change_title-9', 'save-memory-1', 'THINK-2', 'codebase_investigator-1', 'run_shell_command-5', 'x'];
  const inputs = [{}, [], { title: 't' }, { Memory: 'm' }, { thought: 1 }, { other: 1 }, [1], null];
  const names = ['other', 'Unknown tool', 'execute', 'read'];
  const det: any[] = [];
  for (const id of ids) for (const input of inputs) for (const name of names) det.push({ name, id, input, out: g.determineToolName(name, id, input, { recentPromptHadChangeTitle: false, toolCallCountSincePrompt: 0 }) });
  const stderr = ['', '   ', 'status 429 retry', 'got {"code":429}', 'RESOURCE_EXHAUSTED', 'request failed with status 404', '{"error":{"code":404}}', 'Timeout while reading', 'plain log line'];
  const lines = ['{"jsonrpc":"2.0"}', ' [1,2] ', '105887304', '"str"', 'null', '{bad', '', 'Loaded cached credentials.', '{"a":1} trailing'];
  out.gemini.transport = {
    determine: det,
    extract: ids.map((id) => ({ id, out: g.extractToolNameFromId(id) })),
    investigation: ids.flatMap((id) => [undefined, 'investigator-kind', 'read'].map((k) => ({ id, kind: k ?? null, out: g.isInvestigationTool(id, k), timeout: g.getToolCallTimeout(id, k), defaultTimeout: d.getToolCallTimeout(id, k) }))),
    stderr: stderr.flatMap((t) => [false, true].map((inv) => ({ text: t, inv, out: g.handleStderr(t, { activeToolCalls: new Set(), hasActiveInvestigation: inv }) }))),
    filter: lines.map((l) => ({ line: l, gemini: g.filterStdoutLine(l), def: d.filterStdoutLine(l) })),
  };
}

// ------------------------------------------------------------------ permission handlers (agent state)

function fakeSession() {
  const s: any = { state: {}, handlers: {} as Record<string, any> };
  s.rpcHandlerManager = { registerHandler: (n: string, f: any) => { s.handlers[n] = f; } };
  s.updateAgentState = (f: any) => { s.state = f(s.state); };
  return s;
}
class GenericHandler extends (BasePermissionHandler as any) {
  getLogPrefix() { return '[x]'; }
  handleToolCall(toolCallId: string, toolName: string, input: unknown) {
    return new Promise((resolve, reject) => {
      (this as any).pendingRequests.set(toolCallId, { resolve, reject, toolName, input });
      (this as any).addPendingRequestToState(toolCallId, toolName, input);
    });
  }
}
const permCases: Array<{ name: string; flavor: 'generic' | 'gemini'; ops: any[] }> = [
  {
    name: 'generic_flow', flavor: 'generic', ops: [
      { op: 'reset', reason: 'Previous CLI process exited before responding' },
      { op: 'request', id: 'a', tool: 'execute', input: [{ type: 'content' }] },
      { op: 'request', id: 'b', tool: 'edit', input: {} },
      { op: 'respond', id: 'a', approved: true, decision: 'approved_for_session' },
      { op: 'respond', id: 'a', approved: true },
      { op: 'respond', id: 'b', approved: false, decision: 'denied' },
      { op: 'request', id: 'c', tool: 'read', input: { p: 1 } },
      { op: 'respond', id: 'c', approved: false },
      { op: 'request', id: 'd', tool: 'x', input: {} },
      { op: 'request', id: 'e', tool: 'y', input: {} },
      { op: 'abort_all' },
      { op: 'request', id: 'f', tool: 'z', input: {} },
      { op: 'reset' },
      { op: 'request', id: 'a', tool: 'again', input: {} },
      { op: 'respond', id: 'a', approved: true, decision: 'approved' },
    ],
  },
  {
    name: 'gemini_modes', flavor: 'gemini', ops: [
      { op: 'request', id: 'change_title-1', tool: 'other', input: {} },
      { op: 'request', id: 't1', tool: 'change_title', input: {} },
      { op: 'request', id: 't2', tool: 'change_title_and_run', input: {} },
      { op: 'request', id: 'save_memory', tool: 'x', input: {} },
      { op: 'request', id: 'save_memoryx', tool: 'x', input: {} },
      { op: 'mode', mode: 'read-only' },
      { op: 'request', id: 't3', tool: 'read', input: {} },
      { op: 'request', id: 't4', tool: 'Execute', input: {} },
      { op: 'mode', mode: 'safe-yolo' },
      { op: 'request', id: 't5', tool: 'search', input: {} },
      { op: 'mode', mode: 'yolo' },
      { op: 'request', id: 't6', tool: 'execute', input: { c: 1 } },
      { op: 'mode', mode: 'default' },
      { op: 'request', id: 't7', tool: 'think', input: {} },
      { op: 'request', id: 't8', tool: 'GeminiReasoning', input: {} },
      { op: 'request', id: 't9', tool: 'fetch', input: {} },
      { op: 'respond', id: 't9', approved: true },
      { op: 'respond', id: 't4', approved: true },
    ],
  },
];
for (const c of permCases) {
  const s = fakeSession();
  installFakeTimers(7777);
  const h: any = c.flavor === 'gemini' ? new GeminiPermissionHandler(s) : new GenericHandler(s);
  const outcomes: any[] = [];
  const results: any[] = [];
  for (const op of c.ops) {
    if (op.op === 'request') {
      h.handleToolCall(op.id, op.tool, op.input).then((r: any) => outcomes.push({ id: op.id, ok: r.decision }), (e: any) => outcomes.push({ id: op.id, err: String(e?.message ?? e) }));
    } else if (op.op === 'respond') {
      await s.handlers.permission({ id: op.id, approved: op.approved, ...(op.decision ? { decision: op.decision } : {}) });
    } else if (op.op === 'reset') {
      op.reason ? h.reset(op.reason) : h.reset();
    } else if (op.op === 'abort_all') {
      h.abortAll();
    } else if (op.op === 'mode') {
      h.setPermissionMode(op.mode);
    }
    await new Promise((r) => setImmediate(r));
    results.push({ state: JSON.parse(JSON.stringify(s.state)), outcomes: [...outcomes] });
  }
  restoreTimers();
  out.permissions.push({ ...c, results });
}

// ------------------------------------------------------------------ process scenarios (AcpBackend + fake agent)

const opt = (optionId: string, name: string, kind: string) => ({ optionId, name, kind });
const permOptions = [opt('proceed_once', 'Allow once', 'allow_once'), opt('proceed_always', 'Allow always', 'allow_always'), opt('cancel', 'Cancel', 'reject_once')];
const chunk = (text: string) => ({ notify: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text } } });
const processCases: any[] = [
  {
    name: 'basic_turns', transport: 'default',
    scenario: {
      startup: [{ raw: 'Loaded cached credentials.' }, { raw: '12345' }, { stderr: 'some warning\n' }],
      initialize: [{ result: { protocolVersion: 1, agentCapabilities: { loadSession: false, mcpCapabilities: { http: true } }, authMethods: [] } }],
      session_new: [{
        steps: [{ notify: { sessionUpdate: 'available_commands_update', availableCommands: [{ name: 'init', description: 'Init project', input: null }] } }],
        result: { sessionId: 'sess-1', modes: { currentModeId: 'default', availableModes: [{ id: 'default', name: 'Default', description: null }, { id: 'yolo', name: 'YOLO' }] }, models: { currentModelId: 'pro', availableModels: [{ modelId: 'pro', name: 'Pro' }] }, configOptions: [{ id: 'model', name: 'Model', type: 'select', category: 'model', currentValue: 'pro', options: [{ value: 'pro', name: 'Pro', description: null }] }] },
      }],
      prompts: [
        [
          { notify: { sessionUpdate: 'agent_thought_chunk', content: { type: 'text', text: 'Considering' } } },
          chunk('Hello'), { sleep: 50 }, chunk(' world'), { raw: 'debug noise between' },
          { notify: { sessionUpdate: 'tool_call', toolCallId: 't1', title: 'Read file', kind: 'read', status: 'pending', content: [], locations: [{ path: '/tmp/a' }] } },
          { notify: { sessionUpdate: 'tool_call_update', toolCallId: 't1', status: 'in_progress' } },
          { notify: { sessionUpdate: 'weird_update' } },
          { notify: { sessionUpdate: 'tool_call', toolCallId: 't2', title: 'bad', kind: 'bogus' } },
          { notify: { sessionUpdate: 'tool_call_update', toolCallId: 't1', status: 'completed', content: [{ type: 'content', content: { type: 'text', text: 'contents' } }] } },
          { respond: { stopReason: 'end_turn' } },
        ],
        [chunk('Second answer'), { respond: { stopReason: 'end_turn' } }],
      ],
    },
    actions: [{ op: 'start' }, { op: 'prompt', text: 'hi there' }, { op: 'wait_complete', ms: 3000 }, { op: 'sleep', ms: 300 }, { op: 'prompt', text: 'second' }, { op: 'wait_complete', ms: 3000 }, { op: 'sleep', ms: 200 }, { op: 'dispose' }],
  },
  {
    name: 'permissions', transport: 'default', changeTitle: true, decisions: ['approved', 'approved_for_session', 'denied', 'abort', 'reject', 'approved', 'approved_for_session'],
    scenario: {
      prompts: [[
        { request_permission: { options: permOptions, toolCall: { toolCallId: 't1', title: 'ls', kind: 'execute', status: 'pending', content: [{ type: 'content', content: { type: 'text', text: 'ls -la' } }] } } },
        { request_permission: { options: permOptions, toolCall: { toolCallId: 't2', title: 'edit', kind: 'edit', id: 'ignored' } } },
        { request_permission: { options: permOptions, toolCall: { toolCallId: 't3', kind: 'delete' } } },
        { request_permission: { options: [opt('ok', 'Approve', 'allow_once'), opt('no', 'Reject', 'reject_once')], toolCall: { toolCallId: 't4' } } },
        { request_permission: { options: permOptions, toolCall: { toolCallId: 't5', kind: 'other' } } },
        { request_permission: { options: [opt('a', 'Do it', 'allow_once')], toolCall: { toolCallId: 't6', kind: 'fetch', rawInput: { url: 'x' } } } },
        { request_permission: { options: [], toolCall: { toolCallId: 't7', kind: 'think' } } },
        { request_permission: { toolCall: { toolCallId: 'bad' } } },
        { request: { method: 'fs/read_text_file', params: { sessionId: 'sess-1', path: '/etc/hosts' } } },
        { request: { method: 'terminal/release', params: { sessionId: 'sess-1', terminalId: 't' } } },
        { request: { method: 'custom/thing', params: {} } },
        { respond: { stopReason: 'end_turn' } },
      ]],
    },
    actions: [{ op: 'start' }, { op: 'prompt', text: 'please change_title and run' }, { op: 'sleep', ms: 300 }, { op: 'dispose' }],
  },
  {
    name: 'auto_approve_no_handler', transport: 'gemini', noHandler: true,
    scenario: {
      prompts: [[
        { request_permission: { options: [opt('x', 'Allow once', 'allow_once'), opt('y', 'Always', 'allow_always')], toolCall: { toolCallId: 'change_title-1', kind: 'other', content: [] } } },
        { request_permission: { options: [opt('', 'Something', 'allow_once')], toolCall: { toolCallId: 'q' } } },
        { request_permission: { options: [], toolCall: { toolCallId: 'r', kind: 'other' } } },
        { respond: { stopReason: 'end_turn' } },
      ]],
    },
    actions: [{ op: 'start' }, { op: 'prompt', text: 'x' }, { op: 'sleep', ms: 200 }, { op: 'dispose' }],
  },
  {
    name: 'init_retry_then_ok', transport: 'default',
    scenario: { initialize: [{ error: { code: -32603, message: 'Internal error', data: { details: 'warming up' } } }, { result: { protocolVersion: 1 } }] },
    actions: [{ op: 'start' }, { op: 'dispose' }],
  },
  {
    name: 'exit_during_init', transport: 'default',
    scenario: { initialize: [{ exit: 3 }] },
    actions: [{ op: 'start' }, { op: 'sleep', ms: 100 }, { op: 'dispose' }],
  },
  {
    name: 'spawn_enoent', transport: 'default', command: '/nonexistent/acp-agent',
    scenario: {},
    actions: [{ op: 'start' }, { op: 'prompt', text: 'x' }, { op: 'dispose' }],
  },
  {
    name: 'prompt_error_and_config', transport: 'gemini',
    scenario: {
      session_new: [{ result: { sessionId: 'sess-9' } }],
      prompts: [[chunk('partial'), { error: { code: -32603, message: 'Internal error', data: { details: 'Model stream ended with empty response' } } }], [{ stderr: 'API error: status 404 not found' }, { sleep: 100 }, { respond: { stopReason: 'end_turn' } }]],
      set_config_option: { result: { configOptions: [{ id: 'mode', name: 'Mode', type: 'select', category: 'mode', currentValue: 'yolo', options: [{ value: 'yolo', name: 'YOLO' }] }] } },
      set_mode: { error: { code: -32601, message: 'Method not found' } },
      set_model: { result: {} },
      on_cancel: [{ notify: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'cancelled!' } } }],
    },
    session_id: 'sess-9',
    actions: [
      { op: 'start' }, { op: 'prompt', text: 'go' }, { op: 'sleep', ms: 700 }, { op: 'set_config_option', id: 'mode', value: 'yolo' }, { op: 'set_mode', id: 'plan' }, { op: 'set_model', id: 'flash' },
      { op: 'prompt', text: 'again' }, { op: 'sleep', ms: 300 }, { op: 'wait_complete', ms: 200 }, { op: 'cancel' }, { op: 'sleep', ms: 700 }, { op: 'dispose' }, { op: 'prompt', text: 'after dispose' },
    ],
  },
  {
    name: 'wait_timeout_and_not_started', transport: 'default',
    scenario: { prompts: [[{ notify: { sessionUpdate: 'agent_thought_chunk', content: { type: 'text', text: 'only thoughts' } } }, { respond: { stopReason: 'end_turn' } }]] },
    actions: [{ op: 'prompt', text: 'early' }, { op: 'set_mode', id: 'x' }, { op: 'start' }, { op: 'prompt', text: 'x' }, { op: 'wait_complete', ms: 400 }, { op: 'dispose' }],
  },
];

function errValue(e: any) {
  if (e instanceof Error) return { message: e.message };
  return { rpc: e };
}

async function runProcess(c: any) {
  const dir = mkdtempSync(join(tmpdir(), 'acp-proc-'));
  const scenarioFile = join(dir, 'scenario.json');
  const logFile = join(dir, 'received.log');
  writeFileSync(scenarioFile, JSON.stringify({ ...c.scenario, session_id: c.session_id ?? c.scenario.session_id }));
  const events: any[] = [];
  const decisions = [...(c.decisions ?? [])];
  const transportHandler = c.transport === 'gemini' ? new GeminiTransport() : new DefaultTransport('fake');
  const b: any = new AcpBackend({
    agentName: 'fake', cwd: '/tmp', command: c.command ?? 'python3', args: c.command ? [] : [fakeAgent, scenarioFile, logFile], transportHandler,
    mcpServers: { happy: { command: '/usr/bin/happy-mcp', args: ['--url', 'http://127.0.0.1:1/'] } },
    hasChangeTitleInstruction: c.changeTitle ? (p: string) => p.includes('change_title') : undefined,
    permissionHandler: c.noHandler ? undefined : {
      handleToolCall: async (id: string, name: string, input: unknown) => {
        events.push({ permission: { id, name, input } });
        const d = decisions.shift() ?? 'approved';
        if (d === 'reject') throw new Error('Session reset');
        return { decision: d };
      },
    },
  });
  b.onMessage((m: any) => events.push({ msg: JSON.parse(JSON.stringify(m)) }));
  for (const a of c.actions) {
    try {
      let value: any = null;
      if (a.op === 'start') { await b.startSession(); }
      else if (a.op === 'prompt') { await b.sendPrompt('x', a.text); }
      else if (a.op === 'wait_complete') { await b.waitForResponseComplete(a.ms); }
      else if (a.op === 'sleep') { await new Promise((r) => setTimeout(r, a.ms)); continue; }
      else if (a.op === 'set_config_option') { value = await b.setSessionConfigOption(a.id, a.value); }
      else if (a.op === 'set_mode') { value = await b.setSessionMode(a.id); }
      else if (a.op === 'set_model') { value = await b.setSessionModel(a.id); }
      else if (a.op === 'cancel') { await b.cancel('x'); }
      else if (a.op === 'dispose') { await b.dispose(); }
      events.push({ result: a.op, ok: value });
    } catch (e) {
      events.push({ result: a.op, error: errValue(e) });
    }
  }
  await new Promise((r) => setTimeout(r, 200));
  const received = existsSync(logFile) ? readFileSync(logFile, 'utf8').split('\n').filter(Boolean).map((l) => JSON.parse(l)) : [];
  rmSync(dir, { recursive: true, force: true });
  return { events, received };
}

for (const c of processCases) {
  const r = await runProcess(c);
  out.process.push({ ...c, ...r });
  process.stderr.write(`process ${c.name}: ${r.events.length} events, ${r.received.length} received\n`);
}

writeFileSync(process.argv[2], JSON.stringify(out, null, 1));
rmSync(home, { recursive: true, force: true });
process.stderr.write(`wrote ${process.argv[2]}\n`);
process.exit(0);
