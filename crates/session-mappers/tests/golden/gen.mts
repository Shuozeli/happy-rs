// Golden-output generator for the `session-mappers` crate.
//
// Runs the REAL happy-cli TypeScript sources (sessionProtocolMapper.ts / sdkToLogConverter.ts) on
// operation sequences ("cases") and records their raw outputs. Normalisation of random ids/times is
// done on the Rust side, identically for TS and Rust outputs.
//
// Usage (node >= 20, tsx from the happy checkout):
//   tsx gen.mts build <out.json>            built-in cases (happy-cli unit-test cases + fixtures)
//   tsx gen.mts run <cases.json> <out.json> run arbitrary cases (used at test time for private
//                                           real transcripts; results are never committed)
//
// HAPPY_ROOT overrides the happy checkout location (default ~/projects/happy).

import { readFileSync, writeFileSync, readdirSync } from 'node:fs';
import { join } from 'node:path';

const root = process.env.HAPPY_ROOT ?? `${process.env.HOME}/projects/happy`;
const cli = `${root}/packages/happy-cli/src`;
const mapperMod = await import(`${cli}/claude/utils/sessionProtocolMapper.ts`);
const convMod = await import(`${cli}/claude/utils/sdkToLogConverter.ts`);
const { mapClaudeLogMessageToSessionEnvelopes, closeClaudeTurnWithStatus } = mapperMod;
const { SDKToLogConverter, convertSDKToLog } = convMod;

type Op = Record<string, any>;
type Case = { name: string; kind: 'mapper' | 'converter'; init?: any; context?: any; responses?: any; ops: Op[]; results?: any[] };

function initState(init: any): any {
    const s: any = { currentTurnId: init?.currentTurnId ?? null };
    if (init?.providerSubagentToSessionSubagent) s.providerSubagentToSessionSubagent = new Map(init.providerSubagentToSessionSubagent);
    if (init?.hiddenParentToolCalls) s.hiddenParentToolCalls = new Set(init.hiddenParentToolCalls);
    if (init?.startedSubagents) s.startedSubagents = new Set(init.startedSubagents);
    if (init?.activeSubagents) s.activeSubagents = new Set(init.activeSubagents);
    return s;
}

function err(e: unknown) {
    return { error: String((e as Error)?.message ?? e) };
}

function runCase(c: Case): any[] {
    const results: any[] = [];
    if (c.kind === 'mapper') {
        const state = initState(c.init);
        for (const op of c.ops) {
            try {
                const r = op.op === 'map'
                    ? mapClaudeLogMessageToSessionEnvelopes(op.msg, state)
                    : closeClaudeTurnWithStatus(state, op.status);
                // Mirror apiSession.sendClaudeSessionMessage.
                state.currentTurnId = r.currentTurnId;
                results.push({ currentTurnId: r.currentTurnId, envelopes: r.envelopes });
            } catch (e) {
                results.push(err(e));
            }
        }
    } else {
        const responses = c.responses ? new Map(Object.entries(c.responses)) : undefined;
        const conv = new SDKToLogConverter(c.context, responses);
        for (const op of c.ops) {
            try {
                let line: any;
                switch (op.op) {
                    case 'convert': line = conv.convert(op.msg); break;
                    case 'oneoff': line = convertSDKToLog(op.msg, c.context, responses); break;
                    case 'sidechainUser': line = conv.convertSidechainUserMessage(op.toolUseId, op.content); break;
                    case 'interrupted': line = conv.generateInterruptedToolResult(op.toolUseId, op.parentToolUseId); break;
                    case 'reset': conv.resetParentChain(); line = null; break;
                    case 'updateSessionId': conv.updateSessionId(op.sessionId); line = null; break;
                    default: throw new Error(`unknown op ${op.op}`);
                }
                results.push({ line: line ?? null });
            } catch (e) {
                results.push(err(e));
            }
        }
    }
    return results;
}

// JSON.stringify with lone surrogates replaced by U+FFFD (what a Rust String can hold).
function stringify(v: unknown): string {
    return JSON.stringify(v, (_k, val) => (typeof val === 'string' ? val.toWellFormed() : val));
}

// ---------------------------------------------------------------------------------------------
// Built-in cases.

const CUID_A = 'tz4a98xxat96iws9zmbrgj3a';
const CUID_B = 'pfh0haxfpzowht3oi213cqos';

function mapperCase(name: string, msgs: any[], init?: any, extraOps: Op[] = []): Case {
    return { name, kind: 'mapper', init, ops: [...msgs.map((msg) => ({ op: 'map', msg })), ...extraOps] };
}

function unitMapperCases(): Case[] {
    const cases: Case[] = [];
    cases.push(mapperCase('user text', [{ type: 'user', uuid: 'u-1', message: { role: 'user', content: 'hello from user' }, timestamp: '2025-01-01T00:00:00.000Z' }]));
    cases.push(mapperCase('user array text + image', [{
        type: 'user', uuid: 'u-array-1', isSidechain: false,
        message: { role: 'user', content: [{ type: 'text', text: 'look at this image' }, { type: 'image', source: { type: 'base64', media_type: 'image/png', data: 'iVBORw0KGgo=' } }] },
    }]));
    cases.push(mapperCase('assistant text + thinking', [{ type: 'assistant', uuid: 'a-1', message: { role: 'assistant', content: [{ type: 'text', text: 'working...' }, { type: 'thinking', thinking: 'internal' }] } }]));
    cases.push(mapperCase('usage on last content envelope', [{
        type: 'assistant', uuid: 'a-usage-1',
        message: { role: 'assistant', usage: { input_tokens: 1200, cache_creation_input_tokens: 40, cache_read_input_tokens: 500, output_tokens: 80 }, content: [{ type: 'text', text: 'working...' }, { type: 'thinking', thinking: 'internal' }] },
    }]));
    cases.push(mapperCase('synthetic api error null service tier', [{
        type: 'assistant', uuid: 'a-api-error-1',
        message: { model: '<synthetic>', content: [{ type: 'text', text: "You've hit your limit" }], usage: { input_tokens: 0, output_tokens: 0, service_tier: null } },
        isApiErrorMessage: true, apiErrorStatus: 429,
    }]));
    cases.push(mapperCase('tool use + tool result', [
        { type: 'assistant', uuid: 'a-2', message: { role: 'assistant', usage: { input_tokens: 900, cache_creation_input_tokens: 10, cache_read_input_tokens: 250, output_tokens: 25 }, content: [{ type: 'tool_use', id: 'tool-1', name: 'Bash', input: { command: 'ls' } }] } },
        { type: 'user', uuid: 'u-2', message: { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'tool-1', content: 'ok' }] } },
    ]));
    cases.push(mapperCase('Agent tool exposes sessionSubagent', [{
        type: 'assistant', uuid: 'a-agent-1',
        message: { role: 'assistant', content: [{ type: 'tool_use', id: 'tool-agent-1', name: 'Agent', input: { description: 'Inspect translations', prompt: 'Review all translation files', mode: 'auto' } }] },
    }]));
    const agentStable = (uuid: string) => ({ type: 'assistant', uuid, message: { role: 'assistant', content: [{ type: 'tool_use', id: 'tool-agent-stable', name: 'Agent', input: { description: 'Inspect translations', prompt: 'Review all translation files' } }] } });
    cases.push(mapperCase('stable subagent id (1)', [agentStable('a-agent-stable-1')]));
    cases.push(mapperCase('stable subagent id (2)', [agentStable('a-agent-stable-2')]));
    cases.push(mapperCase('Agent sidechain stop on parent tool result', [
        { type: 'assistant', uuid: 'a-agent-stop-1', message: { role: 'assistant', content: [{ type: 'tool_use', id: 'tool-agent-stop', name: 'Agent', input: { description: 'Inspect translations', prompt: 'Review all translation files' } }] } },
        { type: 'assistant', uuid: 'a-agent-stop-child', parent_tool_use_id: 'tool-agent-stop', message: { role: 'assistant', content: [{ type: 'text', text: 'child result' }] } },
        { type: 'user', uuid: 'u-agent-stop-1', isSidechain: false, message: { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'tool-agent-stop', content: 'done' }] } },
    ]));
    cases.push(mapperCase('parent_tool_use_id with preset subagent', [
        { type: 'assistant', uuid: 'a-side-1', parent_tool_use_id: 'task-1', message: { role: 'assistant', content: [{ type: 'text', text: 'sidechain text' }] } },
    ], { currentTurnId: 'turn-1', providerSubagentToSessionSubagent: [['task-1', CUID_A]] }));
    cases.push(mapperCase('buffer until Task registration', [
        { type: 'assistant', uuid: 'a-side-buffered-1', parent_tool_use_id: 'task-buffer-1', message: { role: 'assistant', content: [{ type: 'text', text: 'buffer me' }] } },
        { type: 'assistant', uuid: 'a-parent-buffered-1', message: { role: 'assistant', content: [{ type: 'tool_use', id: 'task-buffer-1', name: 'Task', input: { prompt: 'run side task' } }] } },
    ]));
    const prompt = 'Search for TypeScript 5.6 features';
    cases.push(mapperCase('Task prompt chain without parent_tool_use_id', [
        { type: 'assistant', uuid: 'task-parent-assistant', message: { role: 'assistant', content: [{ type: 'tool_use', id: 'task-call-1', name: 'Task', input: { prompt, description: 'Search TypeScript docs' } }] } },
        { type: 'user', uuid: 'sidechain-root', isSidechain: true, parentUuid: null, message: { role: 'user', content: prompt } },
        { type: 'assistant', uuid: 'sidechain-child', isSidechain: true, parentUuid: 'sidechain-root', message: { role: 'assistant', content: [{ type: 'text', text: 'Subagent result' }] } },
    ]));
    cases.push(mapperCase('stop on hidden Task result (preset)', [
        { type: 'assistant', uuid: 'a-side-2', parent_tool_use_id: 'task-2', message: { role: 'assistant', content: [{ type: 'text', text: 'subagent running' }] } },
        { type: 'user', uuid: 'u-parent-2', isSidechain: false, message: { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'task-2', content: 'done' }] } },
    ], { currentTurnId: 'turn-1', providerSubagentToSessionSubagent: [['task-2', CUID_A]], hiddenParentToolCalls: ['task-2'] }));
    cases.push(mapperCase('summary', [{ type: 'summary', summary: 'Done', leafUuid: 'leaf-1' }], { currentTurnId: 'turn-1' }));
    cases.push(mapperCase('compact summary', [{ type: 'assistant', uuid: 'compact-summary-1', isCompactSummary: true, message: { role: 'assistant', content: [{ type: 'text', text: 'Long compaction summary' }] } }], { currentTurnId: 'turn-1' }));
    cases.push(mapperCase('close cancelled', [], { currentTurnId: 'turn-1' }, [{ op: 'close', status: 'cancelled' }]));
    cases.push(mapperCase('close stops active subagents', [], { currentTurnId: 'turn-1', startedSubagents: [CUID_A, CUID_B], activeSubagents: [CUID_B, CUID_A] }, [{ op: 'close', status: 'cancelled' }]));
    cases.push(mapperCase('close without turn', [], undefined, [{ op: 'close', status: 'failed' }]));

    // Extra edge cases beyond the TS unit tests.
    const long = 'x'.repeat(76) + '😀😀 and more text so this is way past eighty code units';
    cases.push(mapperCase('edge: tool inputs', [
        { type: 'assistant', uuid: 'e-1', message: { usage: { input_tokens: 1, output_tokens: 2, service_tier: 'standard', server_tool_use: { web_search_requests: 0 } }, content: [
            { type: 'tool_use', id: 't-arr', name: 'Bash', input: [1, 2] },
            { type: 'tool_use', id: 't-str', name: 'Bash', input: 'raw' },
            { type: 'tool_use', id: 't-null', name: 'Bash', input: null },
            { type: 'tool_use', id: 't-none', name: 'Bash' },
            { type: 'tool_use', id: 't-noname', input: { description: '   ' } },
            { type: 'tool_use', id: 't-long', name: 'Read', input: { description: long } },
            { type: 'tool_use', id: 't-80', name: 'Read', input: { description: 'y'.repeat(80) } },
            { type: 'tool_use', id: 't-agent-ss', name: 'Agent', input: { sessionSubagent: 'zzz', subagent_type: ' explorer ', prompt: '﻿ hello \u0085' } },
            { type: 'text' },
            { type: 'thinking', thinking: 42 },
            'stray string block',
            42,
        ] } },
    ]));
    cases.push(mapperCase('edge: tool_use without id (random call)', [
        { type: 'assistant', uuid: 'e-2', message: { content: [{ type: 'tool_use', name: 'Bash', input: { command: 'pwd' } }] } },
    ]));
    cases.push(mapperCase('edge: usage only start envelopes', [
        { type: 'assistant', uuid: 'e-3', parent_tool_use_id: 'p-1', message: { usage: { input_tokens: 5, output_tokens: 6 }, content: [] } },
    ], { providerSubagentToSessionSubagent: [['p-1', CUID_B]] }));
    cases.push(mapperCase('edge: errors (null block, missing message)', [
        { type: 'assistant', uuid: 'e-4', message: { content: [{ type: 'text', text: 'before' }, null, { type: 'text', text: 'after' }] } },
        { type: 'user', uuid: 'e-5' },
        { type: 'user', uuid: 'e-6', message: null },
        { type: 'user', uuid: 'e-7', message: 'not an object' },
        { type: 'user', uuid: 'e-8', message: { content: [null] } },
        { type: 'user', uuid: 'e-9', message: { content: [{ type: 'text', text: 'ok' }] } },
        { type: 'assistant', uuid: 'e-10', message: { content: [{ type: 'tool_use', id: 'z1', name: 'Bash', input: {} }] } },
        { type: 'user', uuid: 'e-11', message: { content: [{ type: 'tool_result', tool_use_id: 'z1' }, null] } },
    ]));
    cases.push(mapperCase('edge: meta, system, misc types, empty content', [
        { type: 'user', uuid: 'm-1', isMeta: true, message: { content: 'skill body' } },
        { type: 'system', uuid: 's-1', subtype: 'init' },
        { type: 'progress', uuid: 'p-1' },
        { type: 'user', uuid: 'm-2', message: { content: [] } },
        { type: 'user', uuid: 'm-3', message: { content: [{ type: 'text', text: '   ' }, { type: 'text', text: 'real' }] } },
        { type: 'assistant', uuid: 'm-4', message: null },
        { type: 'assistant', uuid: 'm-5', message: { content: 'string content' } },
        { type: 'user', uuid: 'm-6', isSidechain: 1, message: { content: 'truthy sidechain string' } },
        { type: 'user', uuid: '', message: { content: 'empty uuid' } },
        { type: 'user', isSidechain: true, message: { content: [{ type: 'text', text: 'sidechain array text' }, { type: 'tool_result', tool_use_id: 'zz' }, { type: 'tool_result', tool_use_id: '' }] } },
    ]));
    cases.push(mapperCase('edge: Task flows (prompt match, single pending, ambiguity, parentUUID, camel id)', [
        { type: 'assistant', uuid: 'f-1', message: { content: [
            { type: 'tool_use', id: 'task-A', name: 'Task', input: { prompt: '  first prompt ', description: 'First' } },
            { type: 'tool_use', id: 'task-B', name: 'Task', input: { prompt: 'second prompt', title: 'Second title' } },
            { type: 'tool_use', id: 'task-C', name: 'Task', input: { prompt: 'second prompt' } },
        ] } },
        // ambiguous (2 pending prompt keys) -> no subagent
        { type: 'user', uuid: 'f-2', isSidechain: true, message: { content: [{ type: 'text', text: 'array root' }] } },
        { type: 'user', uuid: 'f-3', isSidechain: true, message: { content: 'first prompt' } },
        { type: 'assistant', uuid: 'f-4', isSidechain: true, parentUUID: 'f-3', message: { content: [{ type: 'text', text: 'child of A via parentUUID' }] } },
        { type: 'user', uuid: 'f-5', isSidechain: true, message: { content: [{ type: 'text', text: 'single pending now' }] } },
        { type: 'assistant', uuid: 'f-6', parentUuid: 'f-5', message: { content: [{ type: 'text', text: 'non-sidechain child inherits' }] } },
        { type: 'assistant', uuid: 'f-7', parentToolUseId: 'task-C', message: { content: [{ type: 'text', text: 'camel id' }] } },
        { type: 'user', uuid: 'f-8', isSidechain: true, parentUuid: 'unknown', message: { content: 'unmatched with parent' } },
        { type: 'user', uuid: 'f-9', message: { content: [{ type: 'tool_result', tool_use_id: 'task-A' }, { type: 'tool_result', tool_use_id: 'task-B' }, { type: 'text', text: 'trailing' }] } },
        { type: 'user', uuid: 'f-10', isSidechain: true, parent_tool_use_id: 'task-C', message: { content: [{ type: 'tool_result', tool_use_id: 'task-C' }] } },
        { type: 'user', uuid: 'f-11', message: 'next prompt' },
        { type: 'user', uuid: 'f-12', message: { content: 'next prompt' } },
    ]));
    cases.push(mapperCase('edge: buffered chain replay + usage overwrite', [
        { type: 'assistant', uuid: 'b-1', parent_tool_use_id: 'agent-1', message: { usage: { input_tokens: 1, output_tokens: 1 }, content: [{ type: 'text', text: 'child 1' }] } },
        { type: 'assistant', uuid: 'b-2', parentUuid: 'b-1', message: { content: [{ type: 'tool_use', id: 'inner-1', name: 'Read', input: { file_path: '/x' } }] } },
        { type: 'user', uuid: 'b-3', parent_tool_use_id: 'inner-1', message: { content: [{ type: 'tool_result', tool_use_id: 'inner-1' }] } },
        { type: 'assistant', uuid: 'b-4', message: { usage: { input_tokens: 9, output_tokens: 9 }, content: [{ type: 'tool_use', id: 'agent-1', name: 'Agent', input: { prompt: 'go' } }] } },
        { type: 'user', uuid: 'b-5', message: { content: [{ type: 'tool_result', tool_use_id: 'agent-1' }] } },
        { type: 'assistant', uuid: 'b-6', message: { content: [{ type: 'text', text: 'done' }] } },
    ], undefined, [{ op: 'close', status: 'completed' }, { op: 'close', status: 'completed' }]));
    return cases;
}

function unitConverterCases(): Case[] {
    const context = { sessionId: 'test-session-123', cwd: '/test/project', version: '1.0.0', gitBranch: 'main' };
    const cases: Case[] = [];
    const conv = (name: string, ops: Op[], responses?: any, ctx: any = context): Case => ({ name, kind: 'converter', context: ctx, responses, ops });
    const c = (msg: any): Op => ({ op: 'convert', msg });
    cases.push(conv('user + complex user', [
        c({ type: 'user', parent_tool_use_id: null, message: { role: 'user', content: 'Hello Claude' } }),
        c({ type: 'user', parent_tool_use_id: null, message: { role: 'user', content: [{ type: 'text', text: 'Check this out' }, { type: 'tool_result', tool_use_id: 'tool123', content: 'Result data' }] } }),
    ]));
    cases.push(conv('assistant variants', [
        c({ type: 'assistant', message: { role: 'assistant', content: [{ type: 'text', text: 'Hello! How can I help?' }] } }),
        c({ type: 'assistant', message: { role: 'assistant', content: [{ type: 'text', text: 'Response' }] }, requestId: 'req_123' }),
        c({ type: 'assistant', isCompactSummary: true, message: { role: 'assistant', content: [{ type: 'text', text: 'Long compaction summary' }] } }),
        c({ type: 'assistant', requestId: null, parent_tool_use_id: 'ptu', message: { role: 'assistant', content: [] } }),
        c({ type: 'assistant' }),
    ]));
    cases.push(conv('system init + session update', [
        c({ type: 'system', subtype: 'init', session_id: 'new-session-456', model: 'claude-opus-4', cwd: '/project', tools: ['bash', 'edit'] }),
        c({ type: 'system', subtype: 'init', session_id: 'updated-session-789' }),
        c({ type: 'user', parent_tool_use_id: null, message: { role: 'user', content: 'Test' } }),
        c({ type: 'system', subtype: 'compact_boundary', uuid: 'sys-uuid', gitBranch: 'other', extra: { a: 1 } }),
        { op: 'updateSessionId', sessionId: 'manual' },
        c({ type: 'user', message: { content: 'after manual' } }),
    ]));
    cases.push(conv('result messages', [
        c({ type: 'result', subtype: 'success', result: 'Task completed', num_turns: 5, usage: { input_tokens: 100, output_tokens: 200 }, total_cost_usd: 0.05, duration_ms: 3000, duration_api_ms: 2500, is_error: false, session_id: 'result-session' }),
        c({ type: 'result', subtype: 'error_max_turns', num_turns: 10, total_cost_usd: 0.1, duration_ms: 5000, duration_api_ms: 4500, is_error: true, session_id: 'error-session' }),
        c({ type: 'result', modelUsage: null }),
        c({ type: 'user', message: { content: 'after results' } }),
    ]));
    const awu = (model: string) => c({ type: 'assistant', message: { role: 'assistant', model, content: [{ type: 'text', text: 'hi' }], usage: { input_tokens: 10, output_tokens: 5 } } });
    const res = (modelUsage: any) => c({ type: 'result', subtype: 'success', is_error: false, session_id: 'ctx-session', modelUsage });
    cases.push(conv('context window', [
        awu('claude-opus-4-8'),
        res({ 'claude-opus-4-8': { contextWindow: 1_000_000 } }),
        awu('claude-opus-4-8'),
        res({ 'claude-opus-4-8': { contextWindow: 1_000_000 }, 'claude-haiku-4-5': { contextWindow: 200_000 } }),
        awu('claude-haiku-4-5'),
        awu('claude-opus-4-8'),
        res({ 'claude-opus-4-8': { contextWindow: 0 }, 'claude-sonnet': { contextWindow: -5 }, x: null, y: { contextWindow: '7' }, z: { contextWindow: 123.5 } }),
        awu('claude-opus-4-8'),
        awu('z'),
        awu('claude-sonnet'),
        c({ type: 'assistant', message: { role: 'assistant', model: 'claude-opus-4-8', content: [] } }),
        c({ type: 'assistant', message: { role: 'assistant', model: 'claude-opus-4-8', usage: { input_tokens: 1, output_tokens: 1, context_window: 5, service_tier: 'standard' }, content: [] } }),
    ]));
    cases.push(conv('ctx fresh: window ignored when 0', [
        res({ 'claude-opus-4-8': { contextWindow: 0 } }),
        awu('claude-opus-4-8'),
    ]));
    cases.push(conv('parent chain + reset + batch', [
        c({ type: 'user', parent_tool_use_id: null, message: { role: 'user', content: 'First' } }),
        c({ type: 'assistant', message: { role: 'assistant', content: [{ type: 'text', text: 'Second' }] } }),
        c({ type: 'user', parent_tool_use_id: null, message: { role: 'user', content: 'Third' } }),
        { op: 'reset' },
        c({ type: 'user', parent_tool_use_id: null, message: { role: 'user', content: 'Second' } }),
    ]));
    cases.push(conv('oneoff', [{ op: 'oneoff', msg: { type: 'user', parent_tool_use_id: null, message: { role: 'user', content: 'Test message' } } }]));
    cases.push(conv('mode: acceptEdits', [c({ type: 'user', parent_tool_use_id: null, message: { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'tool_123', content: 'Tool executed successfully' }] } })], { tool_123: { approved: true, mode: 'acceptEdits' } }));
    cases.push(conv('mode: missing', [c({ type: 'user', parent_tool_use_id: null, message: { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'tool_456', content: 'Tool result' }] } })], {}));
    cases.push(conv('mode: mixed + multiple + empty', [
        c({ type: 'user', parent_tool_use_id: null, message: { role: 'user', content: [{ type: 'text', text: 'Here is the result:' }, { type: 'tool_result', tool_use_id: 'tool_789', content: 'Tool output' }] } }),
        c({ type: 'user', message: { content: [{ type: 'tool_result', tool_use_id: 'tool_789' }, { type: 'tool_result', tool_use_id: 'tool_p' }, { type: 'tool_result', tool_use_id: 'tool_e' }] } }),
        c({ type: 'user', message: { content: [{ type: 'tool_result', tool_use_id: 'tool_e' }, 'str', 5] } }),
    ], { tool_789: { approved: true, mode: 'bypassPermissions' }, tool_p: { approved: false, mode: 'plan', reason: 'User rejected' }, tool_e: { approved: true, mode: '' } }));
    cases.push(conv('mode: oneoff with responses', [{ op: 'oneoff', msg: { type: 'user', parent_tool_use_id: null, message: { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'tool_abc', content: 'Permission denied' }] } } }], { tool_abc: { approved: false, mode: 'plan', reason: 'User rejected' } }));
    cases.push(conv('sidechains + interrupted + passthrough + errors', [
        c({ type: 'assistant', message: { content: [{ type: 'tool_use', id: 'task-1', name: 'Task', input: { prompt: 'p' } }] } }),
        { op: 'sidechainUser', toolUseId: 'task-1', content: 'p' },
        c({ type: 'assistant', parent_tool_use_id: 'task-1', message: { content: [{ type: 'text', text: 'child' }] } }),
        c({ type: 'user', parent_tool_use_id: 'task-1', isSynthetic: true, message: { content: [{ type: 'tool_result', tool_use_id: 'inner' }] } }),
        c({ type: 'assistant', parent_tool_use_id: 'task-2', message: { content: [] } }),
        { op: 'interrupted', toolUseId: 'inner-2', parentToolUseId: 'task-1' },
        { op: 'interrupted', toolUseId: 'task-1' },
        { op: 'interrupted', toolUseId: 'x', parentToolUseId: null },
        c({ type: 'user', isMeta: true, message: { content: 'meta' } }),
        c({ type: 'user', isMeta: 'yes', isSynthetic: false, message: { content: 'not meta' } }),
        c({ type: 'summary', summary: 's', leafUuid: 'l' }),
        c({ type: 'user', message: { content: 'after summary' } }),
        c({ type: 'stream_event', uuid: 'given', session_id: 'abc', event: { type: 'message_start' } }),
        c({ type: 'user', message: { content: 'after stream' } }),
        c({ notype: true }),
        c({ type: 'user' }),
        c({ type: 'user', message: null }),
        c({ type: 'user', message: { content: [null] } }),
        c({ type: 'user', message: { content: 'after errors' } }),
    ]));
    cases.push(conv('no gitBranch, nonexistent cwd, no version', [
        c({ type: 'user', message: { content: 'x' } }),
    ], undefined, { sessionId: 's', cwd: '/nonexistent/happy-rs-golden' }));
    return cases;
}

function fixtureCases(): Case[] {
    const dirs = [`${cli}/claude/utils/__fixtures__`, `${cli}/claude/__fixtures__/api-error`, `${cli}/claude/__fixtures__/goal-status`];
    const cases: Case[] = [];
    for (const dir of dirs) {
        for (const f of readdirSync(dir).filter((f) => f.endsWith('.jsonl')).sort()) {
            const rel = join(dir, f).slice(cli.length + 1);
            const msgs = readFileSync(join(dir, f), 'utf8').split('\n').flatMap((l) => {
                // Some fixtures contain non-JSON log lines; the session scanner skips those too.
                try { return [JSON.parse(l)]; } catch { return []; }
            });
            cases.push(mapperCase(`fixture mapper: ${rel}`, msgs, undefined, [{ op: 'close', status: 'completed' }]));
            cases.push({
                name: `fixture converter: ${rel}`, kind: 'converter',
                context: { sessionId: 'fixture-session', cwd: '/fixture', version: '9.9.9', gitBranch: 'main' },
                ops: msgs.map((msg) => ({ op: 'convert', msg })),
            });
        }
    }
    return cases;
}

const [mode, a, b] = process.argv.slice(2);
if (mode === 'build') {
    const cases = [...unitMapperCases(), ...unitConverterCases(), ...fixtureCases()];
    for (const c of cases) c.results = runCase(c);
    writeFileSync(a, stringify({ generator: 'tests/golden/gen.mts', cases }) + '\n');
} else if (mode === 'run') {
    const cases: Case[] = JSON.parse(readFileSync(a, 'utf8'));
    writeFileSync(b, stringify(cases.map(runCase)));
} else {
    console.error('usage: gen.mts build <out.json> | run <cases.json> <out.json>');
    process.exit(2);
}
