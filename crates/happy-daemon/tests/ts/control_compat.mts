// Compatibility harness run with tsx from the happy-cli package (so `@/` aliases resolve):
//
//   diff <rust-stub-binary>   Start the TS control server (daemon/controlServer.ts) and the Rust
//                             one (examples/stub_control_server.rs) with identical stub callbacks,
//                             send the same request matrix to both, compare status, content-type,
//                             JSON bodies and the callback invocations. Prints a JSON report.
//   client <op> [args...]     Call the TS daemon/controlClient.ts function <op> against whatever
//                             daemon HAPPY_HOME_DIR/daemon.state.json points at; prints the result.
//
// HAPPY_HOME_DIR must point at a temp dir (configuration.ts reads it at import time).

import { spawn } from 'node:child_process';
import { createInterface } from 'node:readline';

const TS_SRC = process.env.HAPPY_CLI_SRC ?? `${process.env.HOME}/projects/happy/packages/happy-cli/src`;

if (!process.env.HAPPY_HOME_DIR || !process.env.HAPPY_HOME_DIR.includes('tmp')) {
    console.error('refusing to run without a temp HAPPY_HOME_DIR');
    process.exit(2);
}

type Case = { name: string; method?: string; path: string; body?: string; contentType?: string | null };

const enc = { encryptionKey: Buffer.alloc(32, 7).toString('base64'), encryptionVariant: 'dataKey', seq: 3, metadataVersion: 4, agentStateVersion: 5 };
const J = (v: unknown) => JSON.stringify(v);
const cases: Case[] = [
    { name: 'list {}', path: '/list', body: '{}' },
    { name: 'list no body', path: '/list', contentType: null },
    { name: 'list empty json body', path: '/list', body: '' },
    { name: 'list invalid json', path: '/list', body: '{nope' },
    { name: 'list text/plain', path: '/list', body: 'hello', contentType: 'text/plain' },
    { name: 'list application/xml', path: '/list', body: '<a/>', contentType: 'application/xml' },
    { name: 'stop-session application/xml', path: '/stop-session', body: '<a/>', contentType: 'application/xml' },
    { name: 'list json charset', path: '/list', body: '{}', contentType: 'application/json; charset=utf-8' },
    { name: 'GET list', method: 'GET', path: '/list', contentType: null },
    { name: 'unknown route', path: '/nope', body: '{}' },
    { name: 'stop-session known', path: '/stop-session', body: J({ sessionId: 'sess-a' }) },
    { name: 'stop-session unknown', path: '/stop-session', body: J({ sessionId: 'zzz' }) },
    { name: 'stop-session missing id', path: '/stop-session', body: '{}' },
    { name: 'stop-session numeric id', path: '/stop-session', body: J({ sessionId: 5 }) },
    { name: 'stop-session text/plain json', path: '/stop-session', body: J({ sessionId: 'sess-a' }), contentType: 'text/plain' },
    { name: 'stop-session no body', path: '/stop-session', contentType: null },
    { name: 'session-started full', path: '/session-started', body: J({ sessionId: 's1', metadata: { hostPid: 1, x: [1] }, encryption: enc }) },
    { name: 'session-started no encryption', path: '/session-started', body: J({ sessionId: 's2', metadata: { hostPid: 2 } }) },
    { name: 'session-started no metadata', path: '/session-started', body: J({ sessionId: 's3' }) },
    { name: 'session-started extra keys', path: '/session-started', body: J({ sessionId: 's4', metadata: null, junk: 1 }) },
    { name: 'session-started bad variant', path: '/session-started', body: J({ sessionId: 's5', metadata: {}, encryption: { ...enc, encryptionVariant: 'x' } }) },
    { name: 'session-started encryption null', path: '/session-started', body: J({ sessionId: 's6', metadata: {}, encryption: null }) },
    { name: 'session-started missing seq', path: '/session-started', body: J({ sessionId: 's7', metadata: {}, encryption: { ...enc, seq: undefined } }) },
    { name: 'session-started missing id', path: '/session-started', body: J({ metadata: {} }) },
    { name: 'spawn ok', path: '/spawn-session', body: J({ directory: '/ok' }) },
    { name: 'spawn full options', path: '/spawn-session', body: J({ directory: '/ok2', sessionId: 'x', agent: 'codex', permissionMode: 'yolo', modelMode: 'm', effortLevel: 'high', environmentVariables: { A: '1' }, approvedNewDirectoryCreation: false, token: 'ignored' }) },
    { name: 'spawn empty strings', path: '/spawn-session', body: J({ directory: '/ok3', permissionMode: '', modelMode: '' }) },
    { name: 'spawn needs approval', path: '/spawn-session', body: J({ directory: '/needs-approval' }) },
    { name: 'spawn fails', path: '/spawn-session', body: J({ directory: '/fails' }) },
    { name: 'spawn empty id', path: '/spawn-session', body: J({ directory: '/empty-id' }) },
    { name: 'spawn bad agent', path: '/spawn-session', body: J({ directory: '/ok', agent: 'bogus' }) },
    { name: 'spawn bad env', path: '/spawn-session', body: J({ directory: '/ok', environmentVariables: { A: 1 } }) },
    { name: 'spawn missing directory', path: '/spawn-session', body: '{}' },
    { name: 'stop', path: '/stop', body: '{}' },
];

async function send(port: number, c: Case) {
    const headers: Record<string, string> = {};
    const ct = c.contentType === undefined ? 'application/json' : c.contentType;
    if (ct) headers['Content-Type'] = ct;
    const r = await fetch(`http://127.0.0.1:${port}${c.path}`, { method: c.method ?? 'POST', headers, body: c.method === 'GET' ? undefined : c.body });
    const text = await r.text();
    let body: any = text;
    try { body = JSON.parse(text); } catch { }
    return { status: r.status, contentType: r.headers.get('content-type'), body };
}

/** Validation/parse errors: messages are library-specific (zod vs hand-written); compare the shape. */
function normalize(res: { status: number; contentType: string | null; body: any }) {
    if (res.status >= 400 && res.body && typeof res.body === 'object' && 'message' in res.body && res.status !== 404) {
        return { ...res, body: { ...res.body, message: '<message>' } };
    }
    return res;
}

async function diff(rustBin: string) {
    const { startDaemonControlServer } = await import(`${TS_SRC}/daemon/controlServer.ts`);
    const tsEvents: any[] = [];
    const ts = await startDaemonControlServer({
        getChildren: () => [
            { startedBy: 'daemon', happySessionId: 'sess-a', pid: 101 },
            { startedBy: 'daemon', pid: 102 },
            { startedBy: 'happy directly - likely by user from terminal', happySessionId: 'sess-b', pid: 103, message: 'hidden' },
        ],
        stopSession: (id: string) => id === 'sess-a',
        spawnSession: async (o: any) => {
            tsEvents.push({ spawn: { directory: o.directory, agent: o.agent ?? null, approved: o.approvedNewDirectoryCreation ?? true, permissionMode: o.permissionMode || null, modelMode: o.modelMode || null, effortLevel: o.effortLevel || null, env: o.environmentVariables ?? null } });
            switch (o.directory) {
                case '/needs-approval': return { type: 'requestToApproveDirectoryCreation', directory: o.directory };
                case '/fails': return { type: 'error', errorMessage: 'boom' };
                case '/empty-id': return { type: 'success', sessionId: '' };
                default: return { type: 'success', sessionId: 'new-sess' };
            }
        },
        requestShutdown: () => tsEvents.push({ shutdown: true }),
        onHappySessionWebhook: (sessionId: string, metadata: any, e: any) => tsEvents.push({ webhook: { sessionId, metadata: metadata ?? null, encryption: e ? { variant: e.encryptionVariant, seq: e.seq, metadataVersion: e.metadataVersion, agentStateVersion: e.agentStateVersion } : null } }),
    });

    const rust = spawn(rustBin, [], { stdio: ['pipe', 'pipe', 'inherit'] });
    const rustEvents: any[] = [];
    let rustPort = 0;
    await new Promise<void>((resolve) => {
        createInterface({ input: rust.stdout! }).on('line', (line) => {
            const v = JSON.parse(line);
            if (v.port) { rustPort = v.port; resolve(); } else rustEvents.push(v);
        });
    });

    const mismatches: any[] = [];
    const results: any[] = [];
    for (const c of cases) {
        const [a, b] = [normalize(await send(ts.port, c)), normalize(await send(rustPort, c))];
        results.push({ name: c.name, ts: a, rust: b });
        if (J(a) !== J(b)) mismatches.push({ name: c.name, ts: a, rust: b });
    }
    await new Promise((r) => setTimeout(r, 200)); // /stop fires its callback after 50ms
    if (J(tsEvents) !== J(rustEvents)) mismatches.push({ name: 'callbacks', ts: tsEvents, rust: rustEvents });
    rust.stdin!.end();
    await ts.stop();
    console.log(J({ cases: cases.length, callbacks: tsEvents.length, mismatches, results }));
    process.exit(mismatches.length ? 1 : 0);
}

async function client(op: string, args: string[]) {
    const c = await import(`${TS_SRC}/daemon/controlClient.ts`);
    let result: unknown;
    switch (op) {
        case 'check': result = await c.checkIfDaemonRunningAndCleanupStaleState(); break;
        case 'versionMatches': result = await c.isDaemonRunningCurrentlyInstalledHappyVersion(); break;
        case 'list': result = await c.listDaemonSessions(); break;
        case 'spawn': result = await c.spawnDaemonSession(args[0], args[1]); break;
        case 'stopSession': result = await c.stopDaemonSession(args[0]); break;
        case 'notify': result = await c.notifyDaemonSessionStarted(args[0], JSON.parse(args[1]), args[2] ? JSON.parse(args[2]) : undefined); break;
        case 'stopDaemon': result = await c.stopDaemon(); break;
        default: throw new Error(`unknown op ${op}`);
    }
    console.log(J({ result: result ?? null }));
    process.exit(0);
}

const [mode, ...rest] = process.argv.slice(2);
if (mode === 'diff') await diff(rest[0]);
else if (mode === 'client') await client(rest[0], rest.slice(1));
else { console.error('usage: diff <bin> | client <op> ...'); process.exit(2); }
