// Golden-output generator for the `happy-openclaw` crate.
//
// Runs the REAL happy-cli TypeScript sources (`src/openclaw/*`, `AcpSessionManager`) and records:
// - auth: base64url, v2 payloads, deterministic Ed25519 identities/signatures, identity rewrite;
// - mapper: `OpenClawBackend.handleEvent/handleStatusChange` -> AgentMessage, and the full
//   AgentMessage -> AcpSessionManager envelope pipeline;
// - socket / backend: the real `OpenClawSocket` / `OpenClawBackend` against a scripted fake
//   gateway (`ws` server below; `tests/common/gateway.rs` implements the same script in Rust):
//   every frame the client sends, statuses, events, RPC results, stored token file, logs.
// `tests/golden.rs` replays everything through the Rust port and compares (ids / times normalized).
//
// Usage (node >= 20, tsx from the happy checkout; run from packages/happy-cli so `@/` resolves):
//   cd ~/projects/happy/packages/happy-cli && tsx <crate>/tests/golden/gen.mts <crate>/tests/fixtures/golden.json

import { mkdtempSync, writeFileSync, readFileSync, mkdirSync, existsSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const home = mkdtempSync(join(tmpdir(), 'happy-openclaw-golden-'));
process.env.HAPPY_HOME_DIR = home;
delete process.env.DEBUG;
// OpenClawBackend rejects `turnReady` on a chat `error` event even when nobody awaits it (in the
// real runner that is an unhandled rejection); keep the generator alive.
process.on('unhandledRejection', () => {});

const root = process.env.HAPPY_ROOT ?? `${process.env.HOME}/projects/happy`;
const cli = `${root}/packages/happy-cli/src`;

const auth = await import(`${cli}/openclaw/openclawAuth.ts`);
const { OpenClawSocket } = await import(`${cli}/openclaw/OpenClawSocket.ts`);
const { OpenClawBackend } = await import(`${cli}/openclaw/OpenClawBackend.ts`);
const { AcpSessionManager } = await import(`${cli}/agent/acp/AcpSessionManager.ts`);
const ed = await import(`${root}/node_modules/@noble/ed25519/index.js`);
const wsMod: any = await import(`${root}/node_modules/ws/index.js`);
const WebSocketServer = wsMod.default.Server;

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
const out: any = { auth: {}, mapper: [], pipeline: [], socket: [], backend: [] };

// ------------------------------------------------------------------ auth

const seeds = [Array.from({ length: 32 }, (_, i) => i + 1), Array(32).fill(7), Array(32).fill(0)];
out.auth.base64 = [[], [0], [0xfb, 0xff], [1, 2, 3, 4, 5], Array.from({ length: 64 }, (_, i) => i * 4)].map((b) => ({ bytes: b, enc: auth.base64UrlEncode(new Uint8Array(b)) }));
out.auth.decode = ['', 'AA', 'AQ==', '-_8', '+/8', 'AQIDBAU'].map((s) => ({ input: s, bytes: Array.from(auth.base64UrlDecode(s)) }));
out.auth.payloads = [
  { deviceId: 'abc123', clientId: 'node-host', clientMode: 'backend', role: 'operator', scopes: ['operator.admin'], signedAtMs: 1700000000000, token: null, nonce: 'testnonce' },
  { deviceId: 'abc123', clientId: 'node-host', clientMode: 'backend', role: 'operator', scopes: ['operator.admin', 'operator.approvals'], signedAtMs: 1700000000000, token: 'mytoken', nonce: 'n' },
  { deviceId: 'd', clientId: 'c', clientMode: 'm', role: 'r', scopes: [], signedAtMs: 0, nonce: '' },
].map((p) => ({ input: p, output: auth.buildDeviceAuthPayload(p) }));
out.auth.identities = [];
for (const s of seeds) {
  const sk = new Uint8Array(s);
  const pk = await ed.getPublicKeyAsync(sk);
  const privateKey = auth.base64UrlEncode(sk);
  const publicKey = auth.base64UrlEncode(pk);
  // Same derivation as loadOrCreateDeviceIdentity for a stored identity with a stale deviceId.
  const dir = mkdtempSync(join(tmpdir(), 'openclaw-id-'));
  mkdirSync(join(dir, 'openclaw'));
  writeFileSync(join(dir, 'openclaw', 'device-identity.json'), JSON.stringify({ version: 1, deviceId: 'stale', publicKey, privateKey, createdAtMs: 1, extra: [1] }));
  auth.resetIdentityCache();
  const identity = await auth.loadOrCreateDeviceIdentity(dir);
  const rewritten = readFileSync(join(dir, 'openclaw', 'device-identity.json'), 'utf8');
  const sigs = [];
  for (const msg of ['v2|x|node-host|backend|operator|operator.admin|1700000000000||n', '', 'ünïcödé ✓']) {
    sigs.push({ msg, sig: await auth.signPayload(privateKey, msg) });
  }
  out.auth.identities.push({ seed: s, identity, rewritten, sigs });
  rmSync(dir, { recursive: true, force: true });
}
auth.resetIdentityCache();

// ------------------------------------------------------------------ mapper (handleEvent / handleStatusChange)

const text = (t: string) => ({ role: 'assistant', content: [{ type: 'text', text: t }] });
const E = (payload: any) => ({ op: 'event', event: 'chat', payload });
const mapperCases: Array<{ name: string; ops: any[] }> = [
  {
    name: 'turn', ops: [
      { op: 'reset' },
      E({ runId: 'r', sessionKey: 'k', seq: 1, state: 'started' }),
      E({ state: 'thinking', message: text('Let me think') }),
      E({ state: 'thinking', message: { role: 'assistant', content: '' } }),
      E({ state: 'delta', message: text('Hel') }),
      E({ state: 'delta', message: text('Hello') }),
      E({ state: 'delta', message: text('Hello') }),
      E({ state: 'delta', message: { role: 'assistant', content: 'Hello, wor' } }),
      E({ state: 'delta', message: { role: 'assistant', content: [{ type: 'text', text: 'Hello, ' }, { type: 'image' }, { type: 'text', text: 'world😀' }, { type: 'text', text: '' }] } }),
      E({ state: 'tool', toolName: 'bash', toolArgs: { cmd: 'ls', n: [1, { a: null }] }, toolCallId: 'call-1' }),
      E({ state: 'tool', toolName: 'read' }),
      E({ state: 'tool' }),
      E({ state: 'tool', toolName: null, toolArgs: null, toolCallId: null }),
      E({ state: 'final', message: text('Hello, world😀!') }),
      E({ state: 'final', message: text('again') }),
      E({ state: 'final' }),
      E({ state: 'delta' }),
      E({ state: 'delta', delta: 'ignored delta field' }),
      E({ state: 'weird' }),
      E({ state: 'error', errorMessage: 'model overloaded' }),
      E({ state: 'error' }),
      { op: 'event', event: 'presence', payload: { state: 'delta', message: text('not chat') } },
      { op: 'event', event: 'agent', payload: {} },
    ],
  },
  {
    name: 'shrinking_cumulative', ops: [
      { op: 'reset' },
      E({ state: 'delta', message: text('abcdef') }),
      E({ state: 'delta', message: text('abc') }),
      E({ state: 'delta', message: text('abcxyz12') }),
      E({ state: 'final', message: text('ab') }),
      E({ state: 'delta', message: text('z') }),
      { op: 'reset' },
      E({ state: 'final', message: text('fresh') }),
    ],
  },
  {
    name: 'status', ops: [
      { op: 'status', status: 'connecting' },
      { op: 'status', status: 'connected' },
      { op: 'status', status: 'error', error: 'Connection failed' },
      { op: 'status', status: 'error' },
      { op: 'status', status: 'pairing_required', error: 'Device pairing required', details: { pairingRequestId: 'ab-12' } },
      { op: 'status', status: 'pairing_required' },
      { op: 'status', status: 'disconnected' },
    ],
  },
];

function runMapper(ops: any[], sm?: any) {
  const b: any = new OpenClawBackend({ homeDir: home, gatewayConfig: { url: 'ws://unused' } });
  const results: any[] = [];
  let cur: any[] = [];
  b.onMessage((m: any) => cur.push(m));
  for (const op of ops) {
    cur = [];
    if (op.op === 'reset') b.lastDeltaText = null;
    else if (op.op === 'event') b.handleEvent(op.event, op.payload);
    else if (op.op === 'status') b.handleStatusChange(op.status, op.error, op.details);
    else if (op.op === 'start') { results.push(sm.startTurn()); continue; }
    else if (op.op === 'end') { results.push(sm.endTurn(op.status)); continue; }
    if (sm) {
      results.push(cur.flatMap((m) => sm.mapMessage(m)));
    } else {
      results.push(cur);
    }
  }
  cur = []; // dispose() reports 'disconnected' (-> stopped); keep it out of the last op
  b.socket.dispose();
  return results;
}

for (const c of mapperCases) out.mapper.push({ ...c, results: runMapper(c.ops) });

// AgentMessage -> envelopes, with the turn bracketing runOpenClaw does.
const realNow = Date.now;
Date.now = () => 5000;
for (const c of mapperCases.slice(0, 2)) {
  const ops = [{ op: 'start' }, ...c.ops, { op: 'end', status: 'completed' }];
  out.pipeline.push({ name: c.name, ops, results: runMapper(ops, new AcpSessionManager()) });
}
Date.now = realNow;

// ------------------------------------------------------------------ fake gateway

type Script = {
  challenge: any; // the connect.challenge frame (raw object)
  responses: Record<string, any[]>; // method -> queue of {ok, payload?, error?} (last one repeats)
  after: Record<string, any[][]>; // method -> per-call list of frames (objects or raw strings) to push after the response
};

async function startGateway(script: Script) {
  const frames: any[] = [];
  const responses: Record<string, any[]> = JSON.parse(JSON.stringify(script.responses));
  const after: Record<string, any[][]> = JSON.parse(JSON.stringify(script.after));
  const wss = new WebSocketServer({ port: 0, host: '127.0.0.1' });
  wss.on('connection', (ws: any) => {
    ws.send(JSON.stringify(script.challenge));
    ws.on('message', (data: any) => {
      const f = JSON.parse(data.toString());
      frames.push(f);
      if (f.type !== 'req') return;
      const q = responses[f.method];
      const r = q && q.length ? (q.length > 1 ? q.shift() : q[0]) : { ok: true, payload: {} };
      ws.send(JSON.stringify({ type: 'res', id: f.id, ...r }));
      const a = after[f.method];
      const push = a && a.length ? a.shift()! : [];
      for (const fr of push) ws.send(typeof fr === 'string' ? fr : JSON.stringify(fr));
    });
  });
  await new Promise((r) => wss.on('listening', r));
  const port = (wss.address() as any).port;
  return { url: `ws://127.0.0.1:${port}`, frames, close: () => new Promise((r) => wss.close(r)) };
}

const CHALLENGE = { type: 'event', event: 'connect.challenge', payload: { nonce: 'nonce-0123456789' } };
const HELLO = { ok: true, payload: { server: { host: 'gw-host' }, snapshot: { sessionDefaults: { mainSessionKey: 'agent:main:main' } }, auth: { deviceToken: 'dev-tok', role: 'operator' } } };
const SEED = seeds[0];
const chat = (state: string, extra: any = {}) => ({ type: 'event', event: 'chat', seq: 1, payload: { runId: 'run-1', sessionKey: 'agent:main:main', seq: 1, state, ...extra } });

const socketCases: any[] = [
  {
    name: 'happy_path', config: { token: 'cfg-token' },
    script: {
      challenge: CHALLENGE,
      responses: {
        connect: [HELLO],
        'sessions.list': [{ ok: true, payload: { sessions: [{ key: 'agent:main:main', kind: 'direct', updatedAt: 1 }] } }, { ok: true, payload: {} }],
        'agents.list': [{ ok: false, error: { code: 'UNKNOWN_METHOD', message: 'no agents' } }],
        'chat.history': [{ ok: true, payload: { sessionKey: 'k', messages: [{ role: 'user', content: 'hi' }] } }],
        'chat.send': [{ ok: true, payload: { runId: 'run-1', status: 'started' } }],
        'chat.abort': [{ ok: true }],
        health: [{ ok: true, payload: { ok: true } }],
        custom: [{ ok: false, error: { code: 'BAD', message: 'nope' } }],
        weird: [{ ok: false }],
      },
      after: {
        'chat.send': [[
          chat('delta', { message: text('Hi') }),
          { type: 'event', event: 'chat', payloadJSON: JSON.stringify({ state: 'final', message: text('Hi!') }) },
          { type: 'event', event: 'tick', payload: null, payloadJSON: '{"n":1}' },
          { type: 'event', event: 'tick', payload: 0, payloadJSON: 'not json' },
          { type: 'event', event: 'connect.challenge', payload: { nonce: 'again' } },
          'not json at all',
          { type: 'res', id: 'unknown-id', ok: true },
          { type: 'other' },
        ]],
      },
    },
    ops: [['listSessions', 5], ['listSessions'], ['listAgents'], ['getHistory', 'agent:main:main'], ['sendMessage', 'agent:main:main', 'hello'], ['abortRun', 'agent:main:main'], ['abortRun', 'agent:main:main', 'run-1'], ['healthCheck'], ['request', 'custom', { a: 1 }], ['request', 'weird']],
  },
  {
    name: 'stored_token', config: {}, storedToken: { token: 'stored-tok', role: 'operator', scopes: ['operator.admin'], createdAtMs: 1 },
    script: { challenge: CHALLENGE, responses: { connect: [{ ok: true, payload: { snapshot: { sessionDefaults: { mainSessionKey: 'm' } }, auth: { deviceToken: 'new-tok', role: 'admin', scopes: ['x'] } } }], health: [{ ok: true, payload: {} }] }, after: {} },
    ops: [['healthCheck']],
  },
  {
    name: 'password', config: { password: 'pw' },
    script: { challenge: CHALLENGE, responses: { connect: [{ ok: true, payload: {} }], health: [{ ok: true, payload: { ok: false } }] }, after: {} },
    ops: [['healthCheck'], ['listSessions']],
  },
  {
    name: 'token_beats_password', config: { token: 't', password: 'pw' },
    script: { challenge: CHALLENGE, responses: { connect: [{ ok: true, payload: { snapshot: { sessionDefaults: { mainSessionKey: 'm' } } } }], health: [{ ok: true }] }, after: {} },
    ops: [['healthCheck']],
  },
  {
    name: 'not_paired', config: { token: 't' },
    script: { challenge: CHALLENGE, responses: { connect: [{ ok: false, error: { code: 'NOT_PAIRED', message: 'pairing required {"requestId":"0a1b-2c3d"}' } }] }, after: {} },
    ops: [['healthCheck'], ['listSessions']],
  },
  {
    name: 'no_nonce', config: { token: 't' },
    script: { challenge: { type: 'event', event: 'connect.challenge', payload: {} }, responses: {}, after: {} },
    ops: [],
  },
  {
    name: 'connect_error', config: { token: 't' },
    script: { challenge: CHALLENGE, responses: { connect: [{ ok: false, error: { code: 'AUTH_FAILED', message: 'bad token' } }] }, after: {} },
    ops: [['healthCheck']],
  },
  {
    name: 'payload_json_challenge', config: { token: 't' },
    script: { challenge: { type: 'event', event: 'connect.challenge', payloadJSON: '{"nonce":"pj-nonce"}' }, responses: { connect: [HELLO] }, after: {} },
    ops: [],
  },
];

async function prepHome(c: any) {
  const dir = mkdtempSync(join(tmpdir(), 'openclaw-sock-'));
  mkdirSync(join(dir, 'openclaw'));
  const sk = new Uint8Array(SEED);
  const pk = await ed.getPublicKeyAsync(sk);
  writeFileSync(join(dir, 'openclaw', 'device-identity.json'), JSON.stringify({ version: 1, deviceId: 'x', publicKey: auth.base64UrlEncode(pk), privateKey: auth.base64UrlEncode(sk), createdAtMs: 1 }));
  if (c.storedToken) writeFileSync(join(dir, 'openclaw', 'device-auth-token.json'), JSON.stringify(c.storedToken));
  auth.resetIdentityCache();
  return dir;
}

function readTokenFile(dir: string) {
  const p = join(dir, 'openclaw', 'device-auth-token.json');
  if (!existsSync(p)) return null;
  const v = JSON.parse(readFileSync(p, 'utf8'));
  return v;
}

const normLog = (url: string) => (m: string) => m.replaceAll(url, '<url>');

async function waitFor(pred: () => boolean, ms = 5000) {
  const end = Date.now() + ms;
  while (!pred() && Date.now() < end) await sleep(10);
}

for (const c of socketCases) {
  const dir = await prepHome(c);
  const gw = await startGateway(c.script);
  const statuses: any[] = [];
  const events: any[] = [];
  const logs: string[] = [];
  const socket = new OpenClawSocket({ homeDir: dir, log: (m: string) => logs.push(normLog(gw.url)(m)) });
  socket.onStatusChange((s: string, e?: string, d?: any) => statuses.push([s, e ?? null, d?.pairingRequestId ?? null]));
  socket.onEvent((e: string, p: any) => events.push([e, p ?? null]));
  socket.connect({ url: gw.url, ...c.config });
  await waitFor(() => statuses.some((s) => ['connected', 'pairing_required', 'error'].includes(s[0])));
  await sleep(100);
  const results: any[] = [];
  for (const [op, ...a] of c.ops) {
    try {
      let r: any;
      if (op === 'listSessions') r = await socket.listSessions(a[0]);
      else if (op === 'listAgents') r = await socket.listAgents();
      else if (op === 'getHistory') r = await socket.getHistory(a[0]);
      else if (op === 'sendMessage') r = await socket.sendMessage(a[0], a[1]);
      else if (op === 'abortRun') r = await socket.abortRun(a[0], a[1]);
      else if (op === 'healthCheck') r = await socket.healthCheck();
      else r = await socket.request(a[0], a[1]);
      results.push({ ok: r ?? null });
    } catch (e: any) {
      results.push({ err: e.message });
    }
  }
  await sleep(200);
  const state = { connected: socket.isConnected(), mainSessionKey: socket.getMainSessionKey(), serverHost: socket.getServerHost(), deviceId: socket.getDeviceId(), pairingRequestId: socket.getPairingRequestId() };
  socket.dispose();
  await gw.close();
  out.socket.push({ ...c, statuses, events, results, frames: gw.frames, logs, state, tokenFile: readTokenFile(dir) });
  rmSync(dir, { recursive: true, force: true });
}

// ------------------------------------------------------------------ backend over the fake gateway

const backendCases: any[] = [
  {
    name: 'two_turns', config: { token: 't' },
    script: {
      challenge: CHALLENGE,
      responses: { connect: [HELLO], 'chat.send': [{ ok: true, payload: { runId: 'run-1', status: 'started' } }, { ok: true, payload: { status: 'ok' } }], 'chat.abort': [{ ok: true }] },
      after: {
        'chat.send': [
          [chat('started'), chat('thinking', { message: text('hmm') }), chat('delta', { message: text('Hel') }), chat('delta', { message: text('Hello') }),
            chat('tool', { toolName: 'bash', toolArgs: { cmd: 'ls' }, toolCallId: 'tc-1' }), chat('tool', {}), chat('delta', { message: text('Hello there') }), chat('final', { message: text('Hello there!') })],
          [chat('delta', { message: text('partial') }), chat('error', { errorMessage: 'rate limited' })],
        ],
      },
    },
    ops: [['start'], ['prompt', 'hi'], ['wait'], ['prompt', 'again'], ['wait'], ['cancel'], ['wait']],
  },
  {
    name: 'pairing', config: { token: 't' },
    script: { challenge: CHALLENGE, responses: { connect: [{ ok: false, error: { code: 'NOT_PAIRED', message: 'requestId: dead-beef' } }] }, after: {} },
    ops: [['start'], ['prompt', 'x'], ['wait']],
  },
  {
    name: 'no_main_session', config: { token: 't' },
    script: { challenge: CHALLENGE, responses: { connect: [{ ok: true, payload: {} }] }, after: {} },
    ops: [['start']],
  },
  {
    name: 'refused', config: {}, refused: true,
    script: { challenge: CHALLENGE, responses: {}, after: {} },
    ops: [['start']],
  },
];

for (const c of backendCases) {
  const dir = await prepHome(c);
  const gw = await startGateway(c.script);
  const url = c.refused ? 'ws://127.0.0.1:1' : gw.url;
  const logs: string[] = [];
  const b: any = new OpenClawBackend({ homeDir: dir, gatewayConfig: { url, ...c.config }, log: (m: string) => logs.push(normLog(url)(m)) });
  const messages: any[] = [];
  b.onMessage((m: any) => messages.push(m));
  const results: any[] = [];
  let sessionId = 'none';
  for (const [op, ...a] of c.ops) {
    try {
      let r: any;
      if (op === 'start') { r = await b.startSession(); sessionId = r.sessionId; }
      else if (op === 'prompt') r = await b.sendPrompt(sessionId, a[0]);
      else if (op === 'wait') r = await b.waitForResponseComplete(3000);
      else if (op === 'cancel') r = await b.cancel(sessionId);
      results.push({ ok: r ?? null });
    } catch (e: any) {
      results.push({ err: e.message });
    }
    await sleep(50);
  }
  await sleep(200);
  await b.dispose();
  await gw.close();
  out.backend.push({ ...c, results, messages, frames: gw.frames, logs, deviceId: b.getDeviceId() });
  rmSync(dir, { recursive: true, force: true });
}

const outPath = process.argv[2];
writeFileSync(outPath, JSON.stringify(out, null, 1) + '\n');
rmSync(home, { recursive: true, force: true });
console.log(`wrote ${outPath}`);
process.exit(0);
