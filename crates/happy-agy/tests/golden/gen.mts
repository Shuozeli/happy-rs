// Golden-output generator for the `happy-agy` crate.
//
// Runs the REAL happy-cli TypeScript sources (`src/agy/*`) on the cases below and records their
// outputs; `tests/golden.rs` replays the same cases through the Rust port and compares.
//
// Usage (node >= 20, tsx from the happy checkout; run from packages/happy-cli so `@/` resolves):
//   cd ~/projects/happy/packages/happy-cli && tsx <crate>/tests/golden/gen.mts <crate>/tests/fixtures/golden.json
// HAPPY_ROOT overrides the happy checkout location (default ~/projects/happy).

import { mkdtempSync, writeFileSync, mkdirSync, symlinkSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { EventEmitter } from 'node:events';

const home = mkdtempSync(join(tmpdir(), 'happy-agy-golden-'));
process.env.HAPPY_HOME_DIR = home;
delete process.env.DEBUG;

const root = process.env.HAPPY_ROOT ?? `${process.env.HOME}/projects/happy`;
const cli = `${root}/packages/happy-cli/src`;

const { buildAgyArgs } = await import(`${cli}/agy/cliArgs.ts`);
const constants = await import(`${cli}/agy/constants.ts`);
const { readAgyConversationId } = await import(`${cli}/agy/conversationStore.ts`);
const { AgyBackend } = await import(`${cli}/agy/AgyBackend.ts`);

const out: any = {
  constants: {
    AGY_BIN: constants.AGY_BIN,
    AGY_MODELS: constants.AGY_MODELS,
    DEFAULT_AGY_MODEL: constants.DEFAULT_AGY_MODEL,
    AGY_PRINT_TIMEOUT: constants.AGY_PRINT_TIMEOUT,
    cacheSuffix: constants.AGY_CONVERSATIONS_CACHE.slice(process.env.HOME!.length),
  },
  buildArgs: [],
  conversationStore: [],
  backend: [],
};

// ------------------------------------------------------------------ buildAgyArgs

const argCases: any[] = [
  { prompt: 'hello world', permissionMode: 'default' },
  ...['yolo', 'safe-yolo', 'bypassPermissions', 'acceptEdits', 'plan', 'read-only', 'unknown', ''].map((m) => ({ prompt: 'p', permissionMode: m })),
  { prompt: 'p', permissionMode: 'default', model: 'Gemini 3.1 Pro (High)' },
  { prompt: 'p', permissionMode: 'default', model: '' },
  { prompt: 'p', permissionMode: 'default', conversationId: 'cid-123' },
  { prompt: 'p', permissionMode: 'default', conversationId: null },
  { prompt: 'p', permissionMode: 'default', conversationId: '' },
  { prompt: 'p', permissionMode: 'default', addDirs: ['/a', '/b'] },
  { prompt: 'p', permissionMode: 'default', addDirs: [] },
  { prompt: 'p', permissionMode: 'default', printTimeout: '10m' },
  { prompt: 'p', permissionMode: 'default', printTimeout: '' },
  { prompt: '--print -x "q"\nmulti', permissionMode: 'yolo', model: 'Claude Opus 4.6 (Thinking)', conversationId: 'c', addDirs: ['/w'], printTimeout: '1h' },
  { prompt: '', permissionMode: 'default' },
];
for (const c of argCases) out.buildArgs.push({ input: c, output: buildAgyArgs(c) });

// ------------------------------------------------------------------ readAgyConversationId
// Paths are templated: $REAL = an existing dir, $LINK = a symlink to it, $ROOT = their parent.

const storeCases: Array<{ cache: string | null; query: string }> = [
  { cache: null, query: '$REAL' },
  { cache: '{not json', query: '$REAL' },
  { cache: '{"$REAL": "a"}', query: '$REAL' },
  { cache: '{"$REAL": "a"}', query: '$LINK' },
  { cache: '{"$LINK": "b", "$REAL": "a"}', query: '$LINK' },
  { cache: '{"$REAL": 5}', query: '$REAL' },
  { cache: '{"$REAL": 5}', query: '$LINK' },
  { cache: '{"$REAL": ""}', query: '$REAL' },
  { cache: '{"$REAL": "a"}', query: '$ROOT/missing' },
  { cache: '{"$ROOT/missing": "m"}', query: '$ROOT/missing' },
  { cache: '[]', query: '$REAL' },
  { cache: '"str"', query: '$LINK' },
  { cache: '{}', query: '$LINK' },
  { cache: '{"$REAL": {"id": "x"}}', query: '$LINK' },
];
for (const c of storeCases) {
  const dir = mkdtempSync(join(tmpdir(), 'agy-store-'));
  mkdirSync(join(dir, 'real'));
  symlinkSync(join(dir, 'real'), join(dir, 'link'));
  const sub = (s: string) => s.replaceAll('$REAL', join(dir, 'real')).replaceAll('$LINK', join(dir, 'link')).replaceAll('$ROOT', dir);
  const cachePath = join(dir, 'cache.json');
  if (c.cache !== null) writeFileSync(cachePath, sub(c.cache));
  out.conversationStore.push({ ...c, output: readAgyConversationId(sub(c.query), cachePath) });
  rmSync(dir, { recursive: true, force: true });
}

// ------------------------------------------------------------------ AgyBackend (fake spawn)

type Ev = ['stdout' | 'stderr', string] | ['close', number | null] | ['error', string, string];
type TurnSpec = { prompt: string; mode?: string; model?: string | null; recordBefore?: string | null; record?: string | null; events: Ev[]; cancel?: boolean };
const backendCases: Array<{ name: string; init: { permissionMode: string; model?: string; printTimeout?: string; recorded: string | null }; turns: TurnSpec[] }> = [
  {
    name: 'success_two_chunks', init: { permissionMode: 'default', recorded: null },
    turns: [{ prompt: 'hi', events: [['stdout', 'Hello '], ['stdout', 'world'], ['stderr', 'warn: x\n\n'], ['stderr', '  \n'], ['stdout', ''], ['close', 0]] }],
  },
  {
    name: 'non_zero_exit', init: { permissionMode: 'default', model: 'Gemini 3.1 Pro (High)', recorded: null },
    turns: [{ prompt: 'hi', events: [['stdout', 'partial'], ['close', 1]] }],
  },
  {
    name: 'resume_captured', init: { permissionMode: 'default', recorded: null },
    turns: [
      { prompt: 'first', record: 'cid-xyz', events: [['close', 0]] },
      { prompt: 'second', events: [['close', 0]] },
    ],
  },
  {
    name: 'cross_resume_guard', init: { permissionMode: 'default', recorded: 'other-sessions-conversation' },
    turns: [
      { prompt: 'first', events: [['close', 0]] },
      { prompt: 'second', events: [['close', 0]] },
    ],
  },
  {
    name: 'adopt_over_stale', init: { permissionMode: 'default', recorded: 'stale-old' },
    turns: [
      { prompt: 'first', record: 'fresh-1', events: [['close', 0]] },
      { prompt: 'second', events: [['close', 0]] },
    ],
  },
  {
    name: 'resnapshot_while_unpinned', init: { permissionMode: 'default', recorded: 'stale-S' },
    turns: [
      { prompt: 'first', events: [['close', 0]] },
      { prompt: 'second', recordBefore: 'foreign-F', events: [['close', 0]] },
      { prompt: 'third', events: [['close', 0]] },
    ],
  },
  {
    name: 'keep_pinned', init: { permissionMode: 'default', recorded: null },
    turns: [
      { prompt: 'first', record: 'mine', events: [['close', 0]] },
      { prompt: 'second', recordBefore: 'theirs', events: [['close', 0]] },
      { prompt: 'third', events: [['close', 0]] },
    ],
  },
  {
    name: 'pin_after_failed_turn', init: { permissionMode: 'default', recorded: null },
    turns: [
      { prompt: 'first', record: 'made-then-failed', events: [['close', 2]] },
      { prompt: 'second', events: [['close', 0]] },
    ],
  },
  {
    name: 'enoent_then_close', init: { permissionMode: 'default', recorded: null },
    turns: [{ prompt: 'hi', events: [['error', 'ENOENT', 'spawn agy ENOENT'], ['close', null]] }],
  },
  {
    name: 'other_spawn_error', init: { permissionMode: 'default', recorded: null },
    turns: [{ prompt: 'hi', record: 'not-adopted-on-error', events: [['error', 'EACCES', 'spawn agy EACCES'], ['close', null]] }, { prompt: 'again', events: [['close', 0]] }],
  },
  {
    name: 'cancel_then_close_null', init: { permissionMode: 'default', recorded: null },
    turns: [{ prompt: 'hi', cancel: true, events: [['stdout', 'x'], ['close', null]] }],
  },
  {
    name: 'mode_model_switches', init: { permissionMode: 'default', model: 'Gemini 3.1 Pro (High)', printTimeout: '30s', recorded: null },
    turns: [
      { prompt: 'a', mode: 'yolo', events: [['close', 0]] },
      { prompt: 'b', mode: 'acceptEdits', model: 'Claude Sonnet 4.6 (Thinking)', events: [['close', 0]] },
      { prompt: 'c', mode: 'plan', model: null, events: [['close', 0]] },
    ],
  },
];

for (const c of backendCases) {
  let recorded: string | null = c.init.recorded;
  const spawns: any[] = [];
  let current: any = null;
  const spawnFn = ((bin: string, args: string[], opts: any) => {
    spawns.push({ args, stdio: opts.stdio, cwd: opts.cwd });
    return current.child;
  }) as any;
  const logs: string[] = [];
  const backend = new AgyBackend({
    cwd: '/work',
    permissionMode: c.init.permissionMode,
    model: c.init.model,
    printTimeout: c.init.printTimeout,
    spawnFn,
    resolveConversationId: () => recorded,
    log: (m: string) => logs.push(m),
  });
  const messages: any[] = [];
  backend.onMessage((m: any) => messages.push(m));
  const sessionId = await backend.startSession();
  const results: any[] = [];
  for (const t of c.turns) {
    if ('recordBefore' in t) recorded = t.recordBefore!;
    if (t.mode !== undefined) backend.setPermissionMode(t.mode);
    if (t.model !== undefined) backend.setModel(t.model ?? undefined);
    const stdout = new EventEmitter() as any; stdout.setEncoding = () => {};
    const stderr = new EventEmitter() as any; stderr.setEncoding = () => {};
    const child = new EventEmitter() as any;
    child.stdout = stdout; child.stderr = stderr;
    const kills: any[] = [];
    child.kill = (s?: string) => { kills.push(s ?? null); return true; };
    current = { child };
    const p = backend.sendPrompt(sessionId, t.prompt).then(() => ({ ok: true }), (e: Error) => ({ error: e.message }));
    if ('record' in t) recorded = t.record!;
    if (t.cancel) await backend.cancel();
    for (const ev of t.events) {
      if (ev[0] === 'stdout') stdout.emit('data', ev[1]);
      else if (ev[0] === 'stderr') stderr.emit('data', ev[1]);
      else if (ev[0] === 'close') child.emit('close', ev[1]);
      else { const e: any = new Error(ev[2]); e.code = ev[1]; child.emit('error', e); }
    }
    results.push({ ...(await p), kills });
  }
  out.backend.push({ ...c, sessionId, spawns, messages, logs, results });
}

const outPath = process.argv[2];
writeFileSync(outPath, JSON.stringify(out, null, 1) + '\n');
rmSync(home, { recursive: true, force: true });
console.log(`wrote ${outPath}`);
