// Golden-output generator for the `happy-codex` crate.
//
// Runs the REAL happy-cli TypeScript sources (codex sessionProtocolMapper, reasoning/diff
// processors, threadImageBackfill, CodexAppServerClient notification/approval handling, goal /
// prompt / policy / cli helpers) on operation sequences ("cases") and records raw outputs.
// Normalisation of random ids/times happens on the Rust side, identically for both outputs.
//
// The `live` kind replays the body of runCodex.ts's `client.setEventHandler(...)` (plus the
// main loop's per-turn / clear / abort processor resets) around the real mapper + processors.
//
// Usage (node >= 20, tsx from the happy checkout; TSX_TSCONFIG_PATH must point at
// packages/happy-cli/tsconfig.json for the `@/` aliases; HAPPY_HOME_DIR should be a temp dir):
//   tsx gen.mts build <out.json>            built-in cases
//   tsx gen.mts run <cases.json> <out.json> arbitrary cases (private real data; never committed)

import { readFileSync, writeFileSync, mkdirSync } from 'node:fs';
import { join } from 'node:path';

const root = process.env.HAPPY_ROOT ?? `${process.env.HOME}/projects/happy`;
const cli = `${root}/packages/happy-cli/src`;
const mapper = await import(`${cli}/codex/utils/sessionProtocolMapper.ts`);
const { ReasoningProcessor } = await import(`${cli}/codex/utils/reasoningProcessor.ts`);
const { DiffProcessor } = await import(`${cli}/codex/utils/diffProcessor.ts`);
const { buildCodexThreadBackfillEnvelopes } = await import(`${cli}/codex/utils/threadImageBackfill.ts`);
const { detectSupportedImageType, resolveCodexImageCacheDir } = await import(`${cli}/codex/utils/imageInput.ts`);
const { CodexAppServerClient } = await import(`${cli}/codex/codexAppServerClient.ts`);
const goal = await import(`${cli}/codex/codexGoalStatus.ts`);
const prompt = await import(`${cli}/codex/codexPrompt.ts`);
const policy = await import(`${cli}/codex/executionPolicy.ts`);
const { extractCodexResumeFlag } = await import(`${cli}/codex/cliArgs.ts`);
const { listCodexRewindPoints } = await import(`${cli}/codex/codexThreadFork.ts`);
const { isCodexClearText } = await import(`${cli}/codex/codexClearCommand.ts`);
const wire = await import(`${root}/packages/happy-cli/node_modules/@slopus/happy-wire/dist/index.mjs`);

type Op = Record<string, any>;
type Case = { name: string; kind: string; [k: string]: any };

function err(e: unknown) {
    return { error: String((e as Error)?.message ?? e) };
}

function hasCodexSubagentReference(message: Record<string, unknown>): boolean {
    for (const key of ['subagent', 'parent_call_id', 'parentCallId', 'agent_thread_id', 'agentThreadId']) {
        const value = message[key];
        if (typeof value === 'string' && value.length > 0) return true;
    }
    return false;
}

function describeCodexFailure(msg: any): string | null {
    const hasFailure = msg?.status === 'failed' || (msg?.error !== undefined && msg?.error !== null);
    if (!hasFailure) return null;
    const err = msg.error;
    if (typeof err === 'string' && err.length > 0) return err;
    if (err && typeof err === 'object' && typeof err.message === 'string' && err.message.length > 0) return err.message;
    return 'Unknown error';
}

function initState(init: any): any {
    return {
        currentTurnId: init?.currentTurnId ?? null,
        startedSubagents: new Set(init?.startedSubagents ?? []),
        activeSubagents: new Set(init?.activeSubagents ?? []),
        providerSubagentToSessionSubagent: new Map(init?.providerSubagentToSessionSubagent ?? []),
        subagentTitles: new Map(init?.subagentTitles ?? []),
        collabReceiverThreadIdsByCall: new Map(),
        collabToolByCall: new Map(),
    };
}

// runCodex.ts event handler + main-loop resets.
function makeLive(init: any) {
    const st = initState(init);
    let thinking = false;
    const sim = { outputs: [] as any[], handle: (_m: any) => {}, op: (_o: Op) => {} };
    const sendProcessor = (m: any) => {
        for (const e of mapper.mapCodexProcessorMessageToSessionEnvelopes(m, { currentTurnId: st.currentTurnId })) sim.outputs.push({ envelope: e });
    };
    const reasoning = new ReasoningProcessor(sendProcessor);
    const diff = new DiffProcessor(sendProcessor);
    sim.handle = (msg: any) => {
        const isSub = hasCodexSubagentReference(msg);
        if (msg.type === 'task_complete' || msg.type === 'turn_aborted') {
            const failure = describeCodexFailure(msg);
            if (failure) sim.outputs.push({ message: `Codex error: ${failure}` });
        }
        if (msg.type === 'task_started' && !thinking) {
            thinking = true;
            sim.outputs.push({ thinking: true });
        }
        if (msg.type === 'task_complete' || msg.type === 'turn_aborted') {
            if (thinking) {
                thinking = false;
                sim.outputs.push({ thinking: false });
            }
            diff.reset();
        }
        if (msg.type === 'agent_reasoning_section_break' && !isSub) reasoning.handleSectionBreak();
        if (msg.type === 'agent_reasoning_delta' && !isSub) reasoning.processDelta(msg.delta);
        if (msg.type === 'agent_reasoning' && !isSub) reasoning.complete(msg.text);
        if (msg.type === 'turn_diff' && msg.unified_diff) diff.processDiff(msg.unified_diff);
        if (msg.type === 'thread_goal_updated' || msg.type === 'thread_goal_cleared') sim.outputs.push({ goal: msg });
        const isReasoning = msg.type === 'agent_reasoning_delta' || msg.type === 'agent_reasoning' || msg.type === 'agent_reasoning_section_break';
        const fwd = isSub && msg.type === 'agent_reasoning';
        if (msg.type !== 'turn_diff' && (!isReasoning || fwd)) {
            const r = mapper.mapCodexMcpMessageToSessionEnvelopes(msg, st);
            Object.assign(st, {
                currentTurnId: r.currentTurnId,
                startedSubagents: r.startedSubagents,
                activeSubagents: r.activeSubagents,
                providerSubagentToSessionSubagent: r.providerSubagentToSessionSubagent,
                subagentTitles: r.subagentTitles,
                collabReceiverThreadIdsByCall: r.collabReceiverThreadIdsByCall,
                collabToolByCall: r.collabToolByCall,
            });
            for (const e of r.envelopes) sim.outputs.push({ envelope: e });
        }
    };
    sim.op = (op: Op) => {
        switch (op.op) {
            case 'event': sim.handle(op.msg); break;
            case 'finishTurn':
                reasoning.abort();
                diff.reset();
                thinking = false;
                sim.outputs.push({ thinking: false });
                break;
            case 'clear':
                Object.assign(st, initState(undefined));
                reasoning.abort();
                diff.reset();
                thinking = false;
                sim.outputs.push({ thinking: false });
                break;
            case 'abort': reasoning.abort(); break;
            default: throw new Error(`unknown op ${op.op}`);
        }
    };
    return sim;
}

function runLive(c: Case): any[] {
    const sim = makeLive(c.init);
    return c.ops.map((op: Op) => {
        sim.outputs = [];
        try {
            sim.op(op);
            return { outputs: sim.outputs };
        } catch (e) {
            return err(e);
        }
    });
}

// App-server notification lines -> CodexAppServerClient -> runCodex event handler.
async function runStream(c: Case): Promise<any[]> {
    const sim = makeLive(undefined);
    const client: any = new CodexAppServerClient();
    const events: any[] = [];
    client.setEventHandler((e: any) => {
        events.push(e);
        sim.handle(e);
    });
    client.process = { stdin: { writable: true, write: () => true } };
    client._threadId = c.threadId ?? null;
    const results: any[] = [];
    for (const op of c.ops) {
        sim.outputs = [];
        try {
            switch (op.op) {
                case 'line': client.handleLine(JSON.stringify(op.msg)); break;
                case 'beginTurn': client.pendingTurnCompletion = { resolve: () => {}, turnId: null }; break;
                default: sim.op(op);
            }
            results.push({ events: events.splice(0), outputs: sim.outputs });
        } catch (e) {
            results.push(err(e));
        }
    }
    return results;
}

function runMapper(c: Case): any[] {
    const st = initState(c.init);
    return c.ops.map((op: Op) => {
        try {
            if (op.op === 'processor') {
                return { envelopes: mapper.mapCodexProcessorMessageToSessionEnvelopes(op.msg, { currentTurnId: op.currentTurnId ?? null }) };
            }
            const r = mapper.mapCodexMcpMessageToSessionEnvelopes(op.msg, st);
            Object.assign(st, r);
            delete (st as any).envelopes;
            return { currentTurnId: r.currentTurnId, envelopes: r.envelopes };
        } catch (e) {
            return err(e);
        }
    });
}

function fakeUpload(attachment: any, opts: any) {
    return wire.createEnvelope('user', { t: 'file', ref: `ref-${attachment.name}-${attachment.data.length}`, name: attachment.name, size: attachment.data.length, mimeType: attachment.mimeType }, opts);
}

function imageDir(): string {
    const dir = process.env.CODEX_GOLDEN_IMAGES!;
    mkdirSync(dir, { recursive: true });
    return dir;
}

function substImages(v: any): any {
    return JSON.parse(JSON.stringify(v).replaceAll('$IMGDIR', imageDir()));
}

async function runThread(c: Case): Promise<any[]> {
    if (c.kind === 'thread') {
        try {
            return [{ envelopes: mapper.mapCodexThreadToSessionEnvelopes(c.thread) }];
        } catch (e) {
            return [err(e)];
        }
    }
    for (const [name, bytes] of Object.entries(c.files ?? {})) {
        writeFileSync(join(imageDir(), name), Buffer.from(bytes as number[]));
    }
    try {
        return [{ envelopes: await buildCodexThreadBackfillEnvelopes({ thread: substImages(c.thread), uploadLocalImage: async (a: any, o: any) => {
            if (a.name.includes('fail')) throw new Error('upload failed');
            return fakeUpload(a, o);
        } }) }];
    } catch (e) {
        return [err(e)];
    }
}

const tick = () => new Promise((r) => setTimeout(r, 0));

async function runClient(c: Case): Promise<any[]> {
    const client: any = new CodexAppServerClient();
    const events: any[] = [];
    const approvals: any[] = [];
    const writes: any[] = [];
    const resolved: any[] = [];
    const holds: Array<(d: any) => void> = [];
    const decisions: any[] = [...(c.decisions ?? [])];
    client.setEventHandler((e: any) => events.push(e));
    client.process = { stdin: { writable: true, write: (l: string) => { writes.push(JSON.parse(l)); return true; } } };
    client.setApprovalHandler(async (p: any) => {
        approvals.push(p);
        const d = decisions.length > 0 ? decisions.shift() : 'approved';
        if (d === 'hold') return await new Promise((r) => holds.push(r));
        return d;
    });
    const results: any[] = [];
    for (const op of c.ops) {
        try {
            switch (op.op) {
                case 'setThread': client._threadId = op.id; break;
                case 'beginTurn': client.pendingTurnCompletion = { resolve: (a: boolean) => resolved.push(a), turnId: op.turnId ?? null }; break;
                case 'line': client.handleLine(typeof op.raw === 'string' ? op.raw : JSON.stringify(op.msg)); break;
                case 'release': holds.shift()!(op.decision); break;
                case 'clearThreadState': client.clearThreadState(); break;
                default: throw new Error(`unknown op ${op.op}`);
            }
            for (let i = 0; i < 4; i++) await tick();
            results.push({
                events: events.splice(0),
                approvals: approvals.splice(0),
                responses: writes.splice(0),
                resolved: resolved.splice(0),
                threadId: client._threadId,
                turnId: client._turnId,
                protocol: client.notificationProtocol,
            });
        } catch (e) {
            results.push(err(e));
        }
    }
    return results;
}

function runUnit(c: Case): any[] {
    return c.ops.map((op: Op) => {
        try {
            const a = op.args;
            let r: any;
            switch (op.fn) {
                case 'parseCodexGoalCommand': r = goal.parseCodexGoalCommand(a[0]); break;
                case 'parseCodexGoalActionParams': r = goal.parseCodexGoalActionParams(a[0]); break;
                case 'mapCodexGoalEventToAgentGoalStatus': {
                    const caps = goal.codexGoalActionCapabilities(Boolean(a[2]));
                    r = goal.mapCodexGoalEventToAgentGoalStatus(a[0], a[1], caps ? { capabilities: caps } : undefined);
                    break;
                }
                case 'buildCodexTurnPrompt': r = prompt.buildCodexTurnPrompt({ message: a[0], mode: { appendSystemPrompt: a[1] ?? undefined }, includeAppendSystemPrompt: a[2], includeTitleInstruction: a[3] }); break;
                case 'stripHappySystemBlocks': r = prompt.stripHappySystemBlocks(a[0]); break;
                case 'hashCodexEnhancedMode': r = prompt.hashCodexEnhancedMode(a[0]); break;
                case 'resolveCodexExecutionPolicy': r = policy.resolveCodexExecutionPolicy(a[0], a[1]); break;
                case 'shouldAutoApproveCodexApproval': r = policy.shouldAutoApproveCodexApproval(a[0], a[1]); break;
                case 'extractCodexResumeFlag': r = extractCodexResumeFlag(a[0]); break;
                case 'listCodexRewindPoints': r = listCodexRewindPoints(a[0]); break;
                case 'isCodexClearText': r = isCodexClearText(a[0]); break;
                case 'detectSupportedImageType': r = detectSupportedImageType(new Uint8Array(a[0])); break;
                case 'resolveCodexImageCacheDir': r = resolveCodexImageCacheDir({ sessionId: a[0], cacheRootDir: a[1] }); break;
                case 'localeSort': r = [...a[0]].sort((x: string, y: string) => x.localeCompare(y)); break;
                default: throw new Error(`unknown fn ${op.fn}`);
            }
            return { result: r === undefined ? null : r };
        } catch (e) {
            return err(e);
        }
    });
}

async function runCase(c: Case): Promise<any[]> {
    switch (c.kind) {
        case 'live': return runLive(c);
        case 'stream': return runStream(c);
        case 'mapper': return runMapper(c);
        case 'thread':
        case 'backfill': return runThread(c);
        case 'client': return runClient(c);
        case 'unit': return runUnit(c);
        default: throw new Error(`unknown kind ${c.kind}`);
    }
}

function stringify(v: unknown): string {
    return JSON.stringify(v, (_k, val) => (typeof val === 'string' ? val.toWellFormed() : val));
}

// ---------------------------------------------------------------------------------------------
// Built-in cases

const ev = (msg: any): Op => ({ op: 'event', msg });
const line = (msg: any): Op => ({ op: 'line', msg });
const CUID_A = 'tz4a98xxat96iws9zmbrgj3a';
const NOTIFICATION = `<task-notification>
<task-id>agent-123</task-id>
<status>completed</status>
<result>already rendered in the subagent sidechain</result>
<usage><subagent_tokens>29207</subagent_tokens></usage>
</task-notification>`;

function mapperCases(): Case[] {
    const m = (name: string, msgs: any[], init?: any): Case => ({ name, kind: 'mapper', init, ops: msgs.map((msg) => ({ op: 'map', msg })) });
    const cases: Case[] = [];
    cases.push(m('task lifecycle', [{ type: 'task_started' }, { type: 'task_complete' }]));
    cases.push(m('abort lifecycle', [{ type: 'turn_aborted' }], { currentTurnId: 'turn-1' }));
    cases.push(m('agent text', [{ type: 'agent_message', message: 'hello' }], { currentTurnId: 'turn-1' }));
    cases.push(m('drops task-notification text', [{ type: 'agent_message', message: NOTIFICATION, agent_thread_id: 'provider-child-thread' }], { currentTurnId: 'turn-1' }));
    cases.push(m('parent call linkage', [{ type: 'agent_message', message: 'subagent hello', parent_call_id: 'parent-call-1' }], { currentTurnId: 'turn-1' }));
    cases.push(m('collab begin + child text', [
        { type: 'collab_agent_begin', call_id: 'collab-1', tool: 'spawnAgent', status: 'inProgress', sender_thread_id: 'parent-thread', receiver_thread_ids: ['provider-child-thread'], prompt: 'Inspect auth flow', model: 'gpt-test' },
        { type: 'agent_message', message: 'found auth handler', agent_thread_id: 'provider-child-thread' },
    ], { currentTurnId: 'turn-1' }));
    cases.push(m('stable provider mapping across turns', [
        { type: 'task_started' },
        { type: 'agent_message', message: 'first child output', agent_thread_id: 'provider-child-thread' },
        { type: 'task_complete' },
        { type: 'task_started' },
        { type: 'agent_message', message: 'second child output', agent_thread_id: 'provider-child-thread' },
    ]));
    cases.push(m('sparse collab end uses remembered receivers', [
        { type: 'collab_agent_begin', call_id: 'spawn-1', tool: 'spawnAgent', status: 'inProgress', receiver_thread_ids: ['provider-child-thread'], prompt: 'Inspect auth flow' },
        { type: 'collab_agent_begin', call_id: 'close-1', tool: 'closeAgent', status: 'inProgress', receiver_thread_ids: ['provider-child-thread'] },
        { type: 'collab_agent_end', call_id: 'close-1', status: 'completed' },
    ], { currentTurnId: 'turn-1' }));
    cases.push(m('subagent reasoning sidechain', [
        { type: 'subagent_activity', kind: 'started', agent_thread_id: 'provider-child-thread', agent_path: 'Auth explorer' },
        { type: 'agent_reasoning', text: 'checking auth flow', agent_thread_id: 'provider-child-thread' },
    ], { currentTurnId: 'turn-1' }));
    cases.push(m('collab state messages', [
        { type: 'collab_agent_begin', call_id: 'collab-1', tool: 'spawnAgent', status: 'inProgress', receiver_thread_ids: ['provider-child-thread'], prompt: 'Inspect auth flow' },
        { type: 'collab_agent_end', call_id: 'collab-1', tool: 'spawnAgent', status: 'completed', agents_states: { 'provider-child-thread': { status: 'completed', message: 'found auth handler' } } },
    ], { currentTurnId: 'turn-1' }));
    cases.push(m('subagent activity markers', [
        { type: 'subagent_activity', kind: 'started', agent_thread_id: 'provider-child-thread', agent_path: 'Auth explorer' },
        { type: 'subagent_activity', kind: 'interrupted', agent_thread_id: 'provider-child-thread' },
    ], { currentTurnId: 'turn-1' }));
    cases.push(m('stops before turn-end', [{ type: 'task_complete' }], { currentTurnId: 'turn-1', activeSubagents: [CUID_A], startedSubagents: [CUID_A] }));
    cases.push(m('exec begin', [{ type: 'exec_command_begin', call_id: 'call-1', command: 'ls -la', cwd: '/tmp' }], { currentTurnId: 'turn-1' }));
    cases.push(m('token_count total only', [{ type: 'token_count', total_tokens: 10 }], { currentTurnId: 'turn-1' }));
    cases.push(m('token_count camelCase', [{ type: 'token_count', inputTokens: 1200, outputTokens: 50, cacheCreationInputTokens: 20, cacheReadInputTokens: 300 }]));
    cases.push(m('token_count nested last', [{
        type: 'token_count',
        total: { totalTokens: 1157682, inputTokens: 1151131, cachedInputTokens: 1030784, outputTokens: 6551, reasoningOutputTokens: 276 },
        last: { totalTokens: 126098, inputTokens: 123958, cachedInputTokens: 113536, outputTokens: 2140, reasoningOutputTokens: 44 },
        modelContextWindow: 258400,
    }], { currentTurnId: 'turn-1' }));
    // Extra edge cases.
    const long = 'x'.repeat(76) + '😀😀 and a long tail so this exceeds eighty code units for sure';
    cases.push(m('edge: commands and patches', [
        { type: 'exec_command_begin', callId: 'c-arr', command: ['bash', '-lc', 7, null, true, { a: 1 }, [1, 2]], description: 'desc' },
        { type: 'exec_command_begin', call_id: '', command: '   ' },
        { type: 'exec_command_begin', call_id: 'c-long', command: long, parent_call_id: 'p-1' },
        { type: 'exec_command_end', call_id: 'c-long', parent_call_id: 'p-1' },
        { type: 'patch_apply_begin', call_id: 'pa-1', auto_approved: true, changes: { 'a.txt': { add: { content: 'x' } } } },
        { type: 'patch_apply_begin', call_id: 'pa-2', changes: { 'a.txt': {}, 'b.txt': {} } },
        { type: 'patch_apply_begin', call_id: 'pa-3' },
        { type: 'patch_apply_begin', call_id: 'pa-4', changes: 'str' },
        { type: 'patch_apply_end', callId: 'pa-1', success: true },
        { type: 'unknown_thing', agentThreadId: 'side-effect-thread' },
        { type: 'agent_message', message: 'uses side effect', agentThreadId: 'side-effect-thread' },
    ], { currentTurnId: 'turn-1' }));
    cases.push(m('edge: reasoning / message variants', [
        { type: 'agent_reasoning', text: '' },
        { type: 'agent_reasoning_delta', delta: 'partial' },
        { type: 'agent_reasoning', text: 42, delta: 'fallback delta' },
        { type: 'agent_message', message: 42 },
        { type: 'agent_message', message: '<happy-system>\nhidden\n</happy-system>\n\nvisible' },
        { type: 'agent_message', message: '   ' },
        { type: 'agent_message', message: `${NOTIFICATION}\n\nreal text after` },
    ], { currentTurnId: 'turn-1' }));
    cases.push(m('edge: turn end statuses', [
        { type: 'task_started' }, { type: 'task_complete', status: 'failed' },
        { type: 'task_started' }, { type: 'task_complete', error: 'boom' },
        { type: 'task_started' }, { type: 'task_complete', status: 'canceled' },
        { type: 'task_started' }, { type: 'turn_aborted', reason: 'interrupted' },
        { type: 'task_started' }, { type: 'turn_aborted', reason: 'Model ERROR happened' },
        { type: 'task_started' }, { type: 'turn_aborted', error: { message: 'x' } },
        { type: 'task_started' }, { type: 'turn_aborted', error: '' },
        { type: 'task_started' }, { type: 'turn_aborted', status: 'completed', error: 'ignored' },
        { type: 'task_complete' },
    ]));
    cases.push(m('edge: token usage', [
        { type: 'token_count', input_tokens: 100, output_tokens: 20, total_tokens: 120, cached_input_tokens: 30, service_tier: 'priority', context_window: 1000.7 },
        { type: 'token_count', prompt_tokens: 5.9, completion_tokens: -1, totalTokens: 50, serviceTier: 'flex' },
        { type: 'token_count', last: [1], total: { usedTokens: 77, cacheCreation: 4, cacheRead: 3 } },
        { type: 'token_count', info: { total_token_usage: { input_tokens: 1 } } },
        { type: 'token_count', input: 3, output: 4, total_tokens: 7 },
    ], { currentTurnId: 'turn-1' }));
    cases.push(m('edge: collab variants', [
        { type: 'collab_agent_begin', call_id: 'k1', tool: '  sendInput ', status: 'inProgress', receiverThreadIds: ['r1', 'r2', '', 5], prompt: 'p'.repeat(130), reasoningEffort: 'high', agentsStates: { r1: { status: 'running' }, r2: 'bad', r3: { message: null } } },
        { type: 'collab_agent_end', call_id: 'k1', agents_states: { r1: { status: 'completed', message: ' done ' }, r2: { message: 'no status' }, '10': { status: 'x', message: 'numeric key' } } },
        { type: 'collab_agent_begin', tool: 'wait', agents_states: { '2': { status: 's' }, z: {} } },
        { type: 'collab_agent_begin', call_id: 'k3', tool: 'resumeAgent' },
        { type: 'collab_agent_end', call_id: 'k3', tool: 'closeAgent' },
        { type: 'collab_agent_begin', call_id: 'k4', tool: 'mystery', prompt: '   ' },
        { type: 'subagent_activity', kind: 'interacted', agentThreadId: 'r1' },
        { type: 'subagent_activity', kind: 'started', agent_thread_id: '  ' },
        { type: 'task_complete' },
    ], { currentTurnId: 'turn-1' }));
    cases.push({ name: 'processor messages', kind: 'mapper', ops: [
        { op: 'processor', currentTurnId: 'turn-1', msg: { type: 'tool-call', callId: 'reasoning-1', name: 'CodexReasoning', input: { title: 'Plan changes' }, id: 'x' } },
        { op: 'processor', currentTurnId: 'turn-1', msg: { type: 'tool-call-result', callId: 'reasoning-1', output: { content: 'Step 1, Step 2', status: 'completed' }, id: 'y' } },
        { op: 'processor', currentTurnId: 'turn-1', msg: { type: 'reasoning', message: 'Working through options', id: 'z' } },
        { op: 'processor', currentTurnId: null, msg: { type: 'tool-call', callId: 'd-1', name: 'CodexDiff', input: { unified_diff: '@@' }, id: 'x' } },
        { op: 'processor', currentTurnId: null, msg: { type: 'tool-call-result', callId: 'd-1', output: { status: 'completed' }, id: 'x' } },
        { op: 'processor', currentTurnId: 't', msg: { type: 'tool-call', callId: 'n-1', name: '', input: {}, id: 'x' } },
        { op: 'processor', currentTurnId: 't', msg: { type: 'tool-call-result', callId: 'n-1', output: { content: '   ', status: 'canceled' }, id: 'x' } },
    ] });
    return cases;
}

function liveCases(): Case[] {
    const cases: Case[] = [];
    cases.push({ name: 'live: reasoning stream with title', kind: 'live', ops: [
        ev({ type: 'task_started', turn_id: 't1' }),
        ev({ type: 'agent_reasoning_delta', delta: '**Plan' }),
        ev({ type: 'agent_reasoning_delta', delta: 'ning** step one' }),
        ev({ type: 'agent_reasoning_delta', delta: ' and two' }),
        ev({ type: 'agent_reasoning', text: '**Planning** step one and two' }),
        ev({ type: 'agent_reasoning_section_break' }),
        ev({ type: 'agent_reasoning_delta', delta: 'untitled thoughts' }),
        ev({ type: 'agent_reasoning', text: 'untitled thoughts' }),
        ev({ type: 'agent_reasoning_delta', delta: '**Dangling** title' }),
        ev({ type: 'agent_message', message: 'answer' }),
        ev({ type: 'task_complete', turn_id: 't1' }),
        { op: 'finishTurn' },
    ] });
    cases.push({ name: 'live: diffs, exec, failure', kind: 'live', ops: [
        ev({ type: 'task_started' }),
        ev({ type: 'exec_command_begin', call_id: 'th:1', callId: 'th:1', command: '/bin/zsh -lc pwd', cwd: '/tmp', description: '/bin/zsh -lc pwd' }),
        ev({ type: 'exec_command_end', call_id: 'th:1', callId: 'th:1', output: '/tmp\n', exit_code: 0, duration_ms: null, status: 'completed' }),
        ev({ type: 'turn_diff', unified_diff: 'diff --git a b' }),
        ev({ type: 'turn_diff', unified_diff: 'diff --git a b' }),
        ev({ type: 'turn_diff', unified_diff: 'diff --git a b c' }),
        ev({ type: 'turn_diff', unified_diff: '' }),
        ev({ type: 'patch_apply_begin', call_id: 'p1', changes: { 'a.md': { kind: { type: 'update' } } } }),
        ev({ type: 'patch_apply_end', call_id: 'p1', status: 'completed' }),
        ev({ type: 'task_complete', status: 'failed', error: { message: 'model overloaded' } }),
        { op: 'finishTurn' },
        ev({ type: 'task_started' }),
        ev({ type: 'turn_aborted', reason: 'interrupted', forced_restart: true }),
        { op: 'finishTurn' },
        ev({ type: 'task_complete', error: {} }),
    ] });
    cases.push({ name: 'live: subagent reasoning + goals + abort + clear', kind: 'live', ops: [
        ev({ type: 'task_started' }),
        ev({ type: 'collab_agent_begin', call_id: 'c1', tool: 'spawnAgent', status: 'inProgress', receiver_thread_ids: ['child'], prompt: 'Explore' }),
        ev({ type: 'agent_reasoning_delta', delta: 'sub delta', agent_thread_id: 'child' }),
        ev({ type: 'agent_reasoning', text: 'sub final', agent_thread_id: 'child' }),
        ev({ type: 'agent_reasoning_section_break', agent_thread_id: 'child' }),
        ev({ type: 'agent_reasoning_delta', delta: '**Main** thinking' }),
        { op: 'abort' },
        ev({ type: 'thread_goal_updated', threadId: 'th', goal: { objective: 'x', status: 'active' } }),
        ev({ type: 'thread_goal_cleared', threadId: 'th' }),
        ev({ type: 'agent_reasoning_delta', delta: '**Again** more' }),
        { op: 'clear' },
        ev({ type: 'agent_message', message: 'after clear', agent_thread_id: 'child' }),
        ev({ type: 'task_complete' }),
        { op: 'finishTurn' },
    ] });
    return cases;
}

function threadCases(): Case[] {
    const t = (name: string, thread: any, fuzzyTime = false): Case => ({ name, kind: 'thread', thread, fuzzyTime });
    const cases: Case[] = [];
    cases.push(t('thread: basic', { turns: [{ id: 'turn-1', startedAt: 100, completedAt: 101, status: 'completed', items: [
        { id: 'user-1', type: 'userMessage', content: [{ type: 'text', text: 'hello codex' }] },
        { id: 'agent-1', type: 'agentMessage', text: 'hello human' },
    ] }] }));
    cases.push(t('thread: task-notification wrappers', { turns: [{ id: 'turn-1', startedAt: 100, completedAt: 101, status: 'completed', items: [
        { id: 'notification-only', type: 'userMessage', content: [{ type: 'text', text: NOTIFICATION }] },
        { id: 'notification-with-text', type: 'userMessage', content: [{ type: 'text', text: `${NOTIFICATION}\nContinue with the fix` }] },
        { id: 'agent-notification', type: 'agentMessage', text: NOTIFICATION },
    ] }] }));
    cases.push(t('thread: command (fallback timestamps)', { turns: [{ id: 'turn-1', startedAt: 100, items: [
        { id: 'cmd-1', type: 'commandExecution', command: 'pnpm test', cwd: '/tmp/project', aggregatedOutput: 'ok' },
    ] }] }));
    cases.push(t('thread: collab + activity', { turns: [{ id: 'turn-1', startedAt: 100, completedAt: 101, status: 'completed', items: [
        { id: 'collab-1', type: 'collabAgentToolCall', tool: 'spawnAgent', status: 'completed', senderThreadId: 'parent-thread', receiverThreadIds: ['provider-child-thread'], prompt: 'Inspect auth flow', model: 'gpt-test', reasoningEffort: null, agentsStates: {} },
        { id: 'activity-1', type: 'subAgentActivity', kind: 'interacted', agentThreadId: 'provider-child-thread', agentPath: 'Auth explorer' },
    ] }] }));
    cases.push(t('thread: in-progress collab', { turns: [{ id: 'turn-active', startedAt: 100, status: 'inProgress', items: [
        { id: 'collab-active', type: 'collabAgentToolCall', tool: 'spawnAgent', status: 'inProgress', receiverThreadIds: ['provider-child-thread'], prompt: 'Inspect auth flow' },
    ] }] }));
    cases.push(t('thread: subagent reasoning + messages', { turns: [{ id: 'turn-1', startedAt: 100, completedAt: 101, status: 'completed', items: [
        { id: 'activity-1', type: 'subAgentActivity', kind: 'started', agentThreadId: 'provider-child-thread', agentPath: 'Auth explorer' },
        { id: 'reasoning-1', type: 'reasoning', summary: ['checking auth flow'], agentThreadId: 'provider-child-thread' },
        { id: 'agent-1', type: 'agentMessage', text: 'found auth handler', agentThreadId: 'provider-child-thread' },
    ] }] }));
    cases.push(t('thread: stable ids across turns', { turns: [
        { id: 'turn-1', startedAt: 100, completedAt: 101, status: 'completed', items: [{ id: 'collab-1', type: 'collabAgentToolCall', tool: 'spawnAgent', status: 'completed', receiverThreadIds: ['child'], prompt: 'Inspect' }] },
        { id: 'turn-2', startedAt: 200, completedAt: 201, status: 'completed', items: [{ id: 'agent-2', type: 'agentMessage', text: 'later', agentThreadId: 'child' }] },
    ] }));
    cases.push(t('thread: fallback timestamps without provider times', { turns: [{ id: 'turn-1', items: [
        { id: 'cmd-1', type: 'commandExecution', command: 'ls', aggregatedOutput: '' },
        { id: 'patch-1', type: 'fileChange', changes: [{ path: 'a' }], status: 'completed' },
    ] }] }, true));
    cases.push(t('thread: every item kind', { turns: [
        { id: 'turn-a', startedAt: 1700000000, completedAt: 1700000005.5, status: 'failed', items: [
            { id: 'u', type: 'userMessage', content: [{ type: 'text', text: '<happy-system>\nsys\n</happy-system>\n\nreal prompt\n\n<happy-system>\ntitle\n</happy-system>' }, { type: 'localImage', path: '/nope.png' }, { type: 'text', text: 'second part' }] },
            { id: 'u2', type: 'userMessage', content: [{ type: 'localImage', path: '/x.png' }] },
            { id: 'u3', type: 'userMessage', content: 'not an array' },
            { id: 'r', type: 'reasoning', summary: ['  ', 'a'], content: ['b', 3] },
            { id: 'r2', type: 'reasoning' },
            { id: 'm1', type: 'mcpToolCall', server: 'happy', tool: 'change_title', arguments: { title: 't' }, result: { content: [] } },
            { id: 'm2', type: 'mcpToolCall', server: 'gh', tool: 'search', error: 'denied', result: 'ignored' },
            { id: 'm3', type: 'mcpToolCall', tool: 'noserver', result: 'plain result' },
            { id: 'f', type: 'fileChange', changes: [{ path: 'x', kind: { type: 'add' } }] },
            { id: 'c', type: 'commandExecution', command: 'c'.repeat(100), aggregatedOutput: null, cwd: null },
            { id: 'w', type: 'webSearch', query: 'q' },
            { id: 'k1', type: 'collabAgentToolCall', tool: 'closeAgent', status: 'completed', receiverThreadIds: ['child'], agentsStates: { child: { status: 'shutdown', message: 'bye' } } },
            { id: 'sa', type: 'subAgentActivity', kind: 'interrupted', agent_thread_id: 'other', agent_path: 'P' },
            { id: 'sb', type: 'subAgentActivity', kind: 'started' },
        ] },
        { id: 'turn-b', startedAt: 1700000010, status: 'interrupted', items: [] },
        { id: 'turn-c', completedAt: 1700000020, status: 'canceled', items: [{ id: 'am', type: 'agentMessage', text: '  spaced  ', parentCallId: 'pc' }] },
        { id: 'turn-d', startedAt: 1700000030, completedAt: 1700000031, status: 'weird' },
    ] }));
    cases.push(t('thread: empty', {}));
    // Backfill with images.
    const png = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 1];
    cases.push({ name: 'backfill: images before text', kind: 'backfill', files: { 'input.png': png, 'second.png': png, 'bad.txt': [1, 2, 3] }, thread: { turns: [{ id: 'turn-1', startedAt: 100, completedAt: 101, status: 'completed', items: [
        { id: 'user-1', type: 'userMessage', content: [{ type: 'text', text: 'inspect this' }, { type: 'localImage', path: '$IMGDIR/input.png' }, { type: 'localImage', path: '$IMGDIR/missing.png' }, { type: 'localImage', path: '$IMGDIR/bad.txt' }, { type: 'localImage', path: '$IMGDIR/second.png' }, { type: 'image', url: 'https://x/y.png' }] },
        { id: 'user-2', type: 'userMessage', content: [{ type: 'localImage', path: '$IMGDIR/input.png' }] },
        { id: 'agent-1', type: 'agentMessage', text: 'looks fine' },
    ] }, { id: 'turn-2', startedAt: 200, status: 'inProgress', items: [
        { id: 'collab-1', type: 'collabAgentToolCall', tool: 'spawnAgent', status: 'inProgress', receiverThreadIds: ['child'], prompt: 'Look' },
    ] }, { id: 'turn-3', startedAt: 300, completedAt: 301, items: [
        { id: 'collab-2', type: 'collabAgentToolCall', tool: 'spawnAgent', status: 'completed', receiverThreadIds: ['child2'], prompt: 'Look again' },
    ] }] } });
    return cases;
}

function clientCases(): Case[] {
    const cases: Case[] = [];
    const n = (method: string, params: any) => line({ method, params });
    cases.push({ name: 'client: raw item notifications', kind: 'client', ops: [
        { op: 'setThread', id: 'thread-raw-1' },
        { op: 'beginTurn' },
        n('turn/started', { threadId: 'thread-raw-1', turn: { id: 'turn-raw-1', items: [], status: 'inProgress', error: null } }),
        n('item/started', { threadId: 'thread-raw-1', turnId: 'turn-raw-1', item: { type: 'commandExecution', id: 'call-1', command: '/bin/zsh -lc pwd', cwd: '/tmp/project', status: 'inProgress' } }),
        n('item/completed', { threadId: 'thread-raw-1', turnId: 'turn-raw-1', item: { type: 'commandExecution', id: 'call-1', command: '/bin/zsh -lc pwd', cwd: '/tmp/project', aggregatedOutput: '/tmp/project\n', exitCode: 0, durationMs: 1, status: 'completed' } }),
        n('item/started', { threadId: 'thread-raw-1', turnId: 'turn-raw-1', item: { type: 'collabAgentToolCall', id: 'collab-1', tool: 'spawnAgent', status: 'inProgress', senderThreadId: 'thread-raw-1', receiverThreadIds: ['thread-child-1'], prompt: 'Inspect auth flow', model: 'gpt-test', reasoningEffort: 'medium', agentsStates: {} } }),
        n('item/completed', { threadId: 'thread-raw-1', turnId: 'turn-raw-1', item: { type: 'collabAgentToolCall', id: 'collab-1', tool: 'spawnAgent', status: 'completed', senderThreadId: 'thread-raw-1', receiverThreadIds: ['thread-child-1'], prompt: 'Inspect auth flow', model: 'gpt-test', reasoningEffort: 'medium', agentsStates: { 'thread-child-1': { status: 'completed', message: 'done' } } } }),
        n('item/started', { threadId: 'thread-raw-1', turnId: 'turn-raw-1', item: { type: 'subAgentActivity', id: 'activity-1', kind: 'started', agentThreadId: 'thread-child-1', agentPath: 'Auth explorer' } }),
        n('item/completed', { threadId: 'thread-raw-1', turnId: 'turn-raw-1', item: { type: 'subAgentActivity', id: 'activity-1', kind: 'started', agentThreadId: 'thread-child-1', agentPath: 'Auth explorer' } }),
        n('item/completed', { threadId: 'thread-raw-1', turnId: 'turn-raw-1', item: { type: 'subAgentActivity', id: 'activity-1', kind: 'interrupted', agentThreadId: 'thread-child-1', agentPath: 'Auth explorer' } }),
        n('thread/tokenUsage/updated', { threadId: 'thread-raw-1', tokenUsage: { total: { inputTokens: 5 }, last: { inputTokens: 5, outputTokens: 1 }, modelContextWindow: 1000 } }),
        n('item/agentMessage/delta', { threadId: 'thread-raw-1', delta: 'do' }),
        n('item/completed', { threadId: 'thread-raw-1', turnId: 'turn-raw-1', item: { type: 'agentMessage', id: 'msg-1', text: 'done', phase: 'final_answer' } }),
        n('thread/status/changed', { threadId: 'thread-raw-1', status: { type: 'idle' } }),
        n('turn/completed', { threadId: 'thread-raw-1', turn: { id: 'turn-raw-1', items: [], status: 'completed', error: null } }),
        n('mcpServer/startupStatus/updated', { name: 'happy', status: 'ready' }),
        n('thread/started', { thread: { id: 'x' } }),
    ] });
    cases.push({ name: 'client: file change + approvals', kind: 'client', decisions: ['approved', 'approved_for_session', 'denied', 'abort', { approved_execpolicy_amendment: { proposed_execpolicy_amendment: ['npm', 'test'] } }, 'approved', 'denied'], ops: [
        { op: 'setThread', id: 'thread-raw-3' },
        { op: 'beginTurn' },
        n('turn/started', { threadId: 'thread-raw-3', turn: { id: 'turn-raw-3' } }),
        n('item/started', { threadId: 'thread-raw-3', turnId: 'turn-raw-3', item: { type: 'fileChange', id: 'patch-1', status: 'inProgress', changes: [
            { path: 'README.md', kind: { type: 'update', move_path: null }, diff: '@@ -1 +1 @@' },
            { path: 'MONETIZATION.md', type: 'add', content: '# Monetization\n\nPaid plans.\n' },
            { path: 'OLD.md', type: 'delete', content: 'bye' },
            { path: 'MOD.md', type: 'update', oldContent: 'a', new_content: 'b', move_path: 'NEW.md' },
            { path: 'U.md', unified_diff: '@@', add: { content: 'x' }, modify: [1], delete: { content: 'y' } },
            { path: '' }, 'junk', null, { path: 'K.md', kind: 'string-kind' },
        ] } }),
        line({ id: 99, method: 'item/fileChange/requestApproval', params: { threadId: 'thread-raw-3', turnId: 'turn-raw-3', itemId: 'patch-1', reason: null, grantRoot: null } }),
        n('item/completed', { threadId: 'thread-raw-3', turnId: 'turn-raw-3', item: { type: 'fileChange', id: 'patch-1', status: 'completed', changes: [] } }),
        line({ id: 100, method: 'item/fileChange/requestApproval', params: { threadId: 'thread-raw-3', itemId: 'patch-1' } }),
        line({ id: 101, method: 'item/commandExecution/requestApproval', params: { threadId: 'thread-raw-3', turnId: 'turn-raw-3', itemId: 'cmd-1', approvalId: 'ap-1', command: 'npm test', cwd: '/tmp/project', reason: 'needs network' } }),
        line({ id: 102, method: 'execCommandApproval', params: { conversationId: 'conv-1', callId: 'legacy-call', approvalId: null, command: ['ls'], cwd: '/', reason: null, parsedCmd: [] } }),
        line({ id: 103, method: 'item/commandExecution/requestApproval', params: { itemId: 'cmd-2', command: ['a', 'b'] } }),
        line({ id: 104, method: 'applyPatchApproval', params: { conversationId: 'conv-1', callId: 'legacy-patch', fileChanges: { 'a.txt': { type: 'add', content: 'x' } }, reason: null, grantRoot: null } }),
        line({ id: 'str-id', method: 'item/commandExecution/requestApproval', params: { threadId: 't2' } }),
        line({ id: 105, method: 'item/tool/requestUserInput', params: { questions: [] } }),
        n('item/completed', { threadId: 'thread-raw-3', turnId: 'turn-raw-3', item: { type: 'agentMessage', id: 'msg-3', text: 'patched', phase: 'final_answer' } }),
        n('turn/completed', { threadId: 'thread-raw-3', turn: { id: 'turn-raw-3', status: 'completed' } }),
    ] });
    cases.push({ name: 'client: concurrent approvals get suffixes', kind: 'client', decisions: ['hold', 'hold', 'approved', 'hold'], ops: [
        { op: 'setThread', id: 'thread-a' },
        line({ id: 1, method: 'item/commandExecution/requestApproval', params: { threadId: 'thread-a', itemId: 'cmd', approvalId: 'first' } }),
        line({ id: 2, method: 'item/commandExecution/requestApproval', params: { threadId: 'thread-a', itemId: 'cmd', approvalId: 'second' } }),
        line({ id: 3, method: 'item/fileChange/requestApproval', params: { threadId: 'thread-a', itemId: 'cmd' } }),
        line({ id: 4, method: 'item/fileChange/requestApproval', params: { threadId: 'thread-b', itemId: 'cmd' } }),
        { op: 'release', decision: 'approved' },
        { op: 'release', decision: 'abort' },
        line({ id: 5, method: 'item/commandExecution/requestApproval', params: { threadId: 'thread-a', itemId: 'cmd', approvalId: 'third' } }),
        { op: 'release', decision: 'denied' },
    ] });
    cases.push({ name: 'client: elicitation', kind: 'client', decisions: ['approved', 'denied', 'abort', 'approved_for_session'], ops: [
        { op: 'setThread', id: 'thread-raw-7' },
        line({ id: 77, method: 'mcpServer/elicitation/request', params: { threadId: 'thread-raw-7', turnId: 'turn-raw-7', serverName: 'happy', mode: 'form', _meta: { codex_approval_kind: 'mcp_tool_call', tool_params: { title: 'Casual Greeting' } }, message: 'Allow the happy MCP server to run tool "change_title"?', requestedSchema: { type: 'object', properties: {} } } }),
        line({ id: 78, method: 'mcpServer/elicitation/request', params: { message: 'Do it?' } }),
        line({ id: 79, method: 'mcpServer/elicitation/request', params: { serverName: 'gh', mode: 'url', message: 'TOOL "Search"' } }),
        line({ id: 80, method: 'mcpServer/elicitation/request', params: { serverName: 'gh', _meta: { tool_params: null } } }),
    ] });
    cases.push({ name: 'client: legacy codex/event protocol', kind: 'client', ops: [
        { op: 'setThread', id: 'th' },
        { op: 'beginTurn' },
        n('codex/event/task_started', { msg: { type: 'task_started', turn_id: 'tl-1' } }),
        n('item/started', { threadId: 'th', item: { type: 'commandExecution', id: 'x', command: 'ignored' } }),
        n('turn/started', { turn: { id: 'tl-1' } }),
        n('codex/event/agent_message', { msg: { type: 'agent_message', message: 'hi' } }),
        n('codex/event', { msg: null }),
        n('codex/event/task_complete', { msg: { type: 'task_complete', turn_id: 'tl-1', last_agent_message: 'hi' } }),
        n('turn/completed', { turn: { id: 'tl-1', status: 'completed' } }),
        { op: 'beginTurn', turnId: 'expected' },
        n('turn/completed', { turn: { id: 'other', status: 'interrupted', error: { message: 'x' } } }),
        n('codex/event/turn_aborted', { msg: { type: 'turn_aborted', turnId: 'expected', reason: 'interrupted' } }),
        n('codex/event/task_started', { msg: { type: 'task_started' } }),
    ] });
    cases.push({ name: 'client: turn completion edge cases', kind: 'client', ops: [
        { op: 'setThread', id: 'th' },
        n('turn/completed', { turn: { id: 'no-pending', status: 'completed' } }),
        n('turn/completed', { turn: { id: 'no-pending', status: 'completed' } }),
        { op: 'beginTurn' },
        n('item/completed', { threadId: 'th', item: { type: 'agentMessage', id: 'm', text: '', phase: 'commentary' } }),
        n('item/completed', { threadId: 'th', turnId: 'tx', item: { type: 'agentMessage', id: 'm', text: '', phase: 'final_answer' } }),
        { op: 'beginTurn' },
        n('turn/started', { turnId: 't-2' }),
        n('thread/status/changed', { status: { type: 'active' } }),
        n('thread/status/changed', { status: { type: 'idle' } }),
        { op: 'beginTurn' },
        n('turn/completed', { turn_id: 't-3', status: 'cancelled', error: 'stopped' }),
        { op: 'beginTurn' },
        n('turn/completed', { status: 'failed', error: { message: 'boom' } }),
        n('thread/goal/updated', { threadId: 'th', turnId: 'tg', goal: { threadId: 'th', objective: 'finish', status: 'active', updatedAt: 5 } }),
        n('thread/goal/updated', { goal: { threadId: 'gth' } }),
        n('thread/goal/cleared', { threadId: 'th' }),
        n('thread/goal/cleared', {}),
        n('thread/tokenUsage/updated', { tokenUsage: null }),
        n('item/started', { item: null }),
        n('item/started', { threadId: 'other', item: { type: 'commandExecution', command: 'no id' } }),
        n('item/updated', { item: { type: 'fileChange', id: 'fc', changes: [{ path: 'p', diff: 'd' }] } }),
        line({ id: 7, method: 'item/fileChange/requestApproval', params: { itemId: 'fc' } }),
        { op: 'beginTurn' },
        { op: 'clearThreadState' },
        { op: 'line', raw: 'not json' },
        { op: 'line', raw: '   ' },
        line({ id: 1, result: { ok: true } }),
        line({ foo: 'bar' }),
    ] });
    return cases;
}

function unitCases(): Case[] {
    const u = (fn: string, ...argsList: any[][]): Op[] => argsList.map((args) => ({ fn, args }));
    const goalMsg = { type: 'thread_goal_updated', threadId: 'th', goal: { threadId: 'th', objective: ' finish the task ', status: 'active', tokenBudget: null, tokensUsed: 11, timeUsedSeconds: 3, createdAt: 1781680000, updatedAt: 1781680003 } };
    const ops: Op[] = [
        ...u('parseCodexGoalCommand', ['/goal ship it'], ['  /GOAL   clear  '], ['/goal'], ['/goal   '], ['/goals x'], ['hello /goal x'], ['/goal\nmulti\nline'], ['/goal Clear'], ['/Goal x y']),
        ...u('parseCodexGoalActionParams', [{ action: 'clear' }], [{ action: 'edit', objective: ' new ' }], [{ action: 'edit', objective: '  ' }], [{ action: 'pause' }], [{}]),
        ...u('mapCodexGoalEventToAgentGoalStatus', [goalMsg, 'th', true], [goalMsg, 'th', false], [goalMsg, 'other', true], [goalMsg, null, false],
            [{ ...goalMsg, goal: { ...goalMsg.goal, status: 'paused' } }, 'th', true],
            [{ ...goalMsg, goal: { ...goalMsg.goal, status: 'budgetLimited' } }, 'th', false],
            [{ ...goalMsg, goal: { ...goalMsg.goal, status: 'complete' } }, 'th', true],
            [{ ...goalMsg, goal: { ...goalMsg.goal, status: 'weird' } }, 'th', true],
            [{ ...goalMsg, goal: { ...goalMsg.goal, objective: '' } }, 'th', true],
            [{ type: 'thread_goal_updated', threadId: 'th', goal: 'bad' }, 'th', true],
            [{ type: 'thread_goal_updated', goal: { thread_id: 'g', objective: 'o', status: 'active', updatedAt: 'x' } }, null, false],
            [{ type: 'thread_goal_cleared', thread_id: 'th' }, null, false],
            [{ type: 'thread_goal_cleared' }, null, false],
            [{ type: 'user_message', message: '/goal x' }, 'th', true]),
        ...u('buildCodexTurnPrompt', ['hi', 'chips', true, true], ['hi', 'chips', false, true], ['hi', null, true, true], ['hi', 'chips', true, false], ['', '', true, false]),
        ...u('stripHappySystemBlocks', ['<happy-system>\nA\n</happy-system>\n\nhello\nworld\n\n<happy-system>\nB\n</happy-system>'], ['a\n<happy-system>x</happy-system>b'], ['plain  '], ['<happy-system>unclosed'], [' x <happy-system></happy-system> <happy-system>y</happy-system> z ']),
        ...u('hashCodexEnhancedMode', [{ permissionMode: 'yolo', model: 'gpt-5.5', effort: 'medium' }], [{ permissionMode: 'default' }], [{ permissionMode: 'safe-yolo', model: 'm', appendSystemPrompt: 'chips\n"quoted"', effort: 'xhigh' }]),
        ...['default', 'read-only', 'safe-yolo', 'yolo', 'bypassPermissions', 'acceptEdits', 'plan'].flatMap((m) => [
            ...u('resolveCodexExecutionPolicy', [m, false], [m, true]),
            ...u('shouldAutoApproveCodexApproval', [m, false], [m, true]),
        ]),
        ...u('extractCodexResumeFlag', [['--model', 'x']], [['--resume', 't1', '--yolo']], [['-r', 't1']], [['--resume=  t2 ']], [['--resume']], [['--resume', '-x']], [['--resume=']], [['-r', 'a', '--resume=b']]),
        ...u('listCodexRewindPoints', [{ turns: [{ id: 't', startedAt: 10, items: [{ id: 'u1', type: 'userMessage', content: [{ type: 'text', text: ' a ' }, { type: 'text', text: 'b' }] }, { id: 'u2', type: 'userMessage', content: [{ type: 'localImage', path: '/x' }] }, { id: 'a', type: 'agentMessage', text: 'no' }] }, { id: 't2', startedAt: 20, items: [{ id: 'u3', type: 'userMessage', content: [{ type: 'text', text: 'c' }] }] }] }], [{}]),
        ...u('isCodexClearText', ['/clear'], [' /clear '], ['/CLEAR'], ['/clear now'], ['/compact']),
        ...u('detectSupportedImageType', [[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]], [[0xff, 0xd8, 0xff]], [[...Buffer.from('GIF87a')]], [[...Buffer.from('RIFF\0\0\0\0WEBP')]], [[...Buffer.from('RIFF\0\0\0\0WEBQ')]], [[1, 2]]),
        ...u('resolveCodexImageCacheDir', ['abc', '/r'], ['../../etc', '/r'], [' a/b\\\\c..d é😀 ', '/r'], ['...', '/r'], ['', '/r']),
        ...u('localeSort', [['b', 'A', 'a', '_x', 'a-b', 'a:b', 'ab', '1z', 'Z', 'plugin:skill', 'plugin-skill', 'plugin_skill', 'Plugin', 'pdf', 'docx', 'skill-creator', 'Skill2', 'skill10', 'skill1']]),
    ];
    return [{ name: 'units', kind: 'unit', ops }];
}

function streamCases(): Case[] {
    const n = (method: string, params: any) => line({ method, params });
    const p = { threadId: 'th', turnId: 'tu' };
    return [{ name: 'stream: v2 notifications through client + pipeline', kind: 'stream', threadId: 'th', ops: [
        { op: 'beginTurn' },
        n('turn/started', { threadId: 'th', turn: { id: 'tu', status: 'inProgress' } }),
        n('item/started', { ...p, item: { type: 'userMessage', id: 'u1', content: [{ type: 'text', text: 'hi' }] } }),
        n('item/started', { ...p, item: { type: 'commandExecution', id: 'c1', command: 'ls', cwd: '/w', status: 'inProgress' } }),
        n('item/completed', { ...p, item: { type: 'commandExecution', id: 'c1', command: 'ls', cwd: '/w', status: 'completed', aggregatedOutput: 'a\n', exitCode: 0 } }),
        n('item/started', { ...p, item: { type: 'fileChange', id: 'f1', status: 'inProgress', changes: [{ path: 'a.md', kind: { type: 'add' }, diff: '+x' }] } }),
        n('item/completed', { ...p, item: { type: 'fileChange', id: 'f1', status: 'completed', changes: [{ path: 'a.md', kind: { type: 'add' }, diff: '+x' }] } }),
        n('item/started', { ...p, item: { type: 'collabAgentToolCall', id: 'k1', tool: 'spawnAgent', status: 'inProgress', receiverThreadIds: ['child'], prompt: 'Explore' } }),
        n('item/completed', { ...p, item: { type: 'subAgentActivity', id: 's1', kind: 'started', agentThreadId: 'child', agentPath: '/root/explore' } }),
        n('item/completed', { ...p, item: { type: 'collabAgentToolCall', id: 'k1', tool: 'spawnAgent', status: 'completed', receiverThreadIds: ['child'], agentsStates: { child: { status: 'completed', message: 'found it' } } } }),
        n('thread/tokenUsage/updated', { threadId: 'th', tokenUsage: { last: { inputTokens: 10, cachedInputTokens: 4, outputTokens: 2, totalTokens: 12 }, modelContextWindow: 100 } }),
        n('item/completed', { ...p, item: { type: 'agentMessage', id: 'm1', text: 'done', phase: 'final_answer' } }),
        n('turn/completed', { threadId: 'th', turn: { id: 'tu', status: 'completed', error: null } }),
        { op: 'finishTurn' },
        { op: 'beginTurn' },
        n('turn/started', { threadId: 'th', turn: { id: 'tu2', status: 'inProgress' } }),
        n('turn/completed', { threadId: 'th', turn: { id: 'tu2', status: 'interrupted' } }),
        { op: 'finishTurn' },
    ] }];
}

function builtinCases(): Case[] {
    return [...mapperCases(), ...liveCases(), ...streamCases(), ...threadCases(), ...clientCases(), ...unitCases()];
}

async function runAll(cases: Case[]): Promise<any[][]> {
    const out: any[][] = [];
    for (const c of cases) out.push(await runCase(c));
    return out;
}

const [mode, a, b] = process.argv.slice(2);
if (mode === 'build') {
    const cases = builtinCases();
    const results = await runAll(cases);
    const withResults = cases.map((c, i) => ({ ...c, results: results[i] }));
    writeFileSync(a, stringify({ generatedBy: 'tests/golden/gen.mts', cases: withResults }) + '\n');
    console.error(`wrote ${cases.length} cases to ${a}`);
} else if (mode === 'run') {
    const cases: Case[] = JSON.parse(readFileSync(a, 'utf8'));
    writeFileSync(b, stringify(await runAll(cases)));
} else {
    console.error('usage: gen.mts build <out.json> | run <cases.json> <out.json>');
    process.exit(2);
}
process.exit(0);
