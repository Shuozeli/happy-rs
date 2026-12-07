// Generates TS -> Rust vectors from the real happy-cli / happy-wire sources.
// Usage: tsx gen.mts <happy repo root> > ts_vectors.json
const root = process.argv[2];
const enc = await import(`${root}/packages/happy-cli/src/api/encryption.ts`);
const dk = await import(`${root}/packages/happy-cli/src/utils/deriveKey.ts`);
const dj = await import(`${root}/packages/happy-cli/src/utils/deterministicJson.ts`);
const wire = await import(`${root}/packages/happy-wire/src/index.ts`);
const cuid = (await import(`${root}/node_modules/@paralleldrive/cuid2/index.js`)).default;

const b64 = (u: Uint8Array) => enc.encodeBase64(u);
const bytes = (n: number, start = 1) => Uint8Array.from({ length: n }, (_, i) => (start + i) & 255);

const value = { text: 'héllo 你好 🚀', n: 42, f: 0.5, arr: [1, null, true], nested: { a: 'b' } };
const secret = bytes(32, 1);
const dataKey = bytes(32, 100);
const seed = bytes(32, 7);
const recipientPub = enc.libsodiumPublicKeyFromSecretKey(seed);
const sessionKey = bytes(32, 200);

const hashCases: any[] = [
  { isPlan: false, model: 'opus', effort: 'medium' },
  { isPlan: true, model: undefined, allowedTools: ['Bash(ls:*)', 'Read'], disallowedTools: [], customSystemPrompt: 'x\n"y"\t\u0001' },
  { b: 1, a: 2, B: 3, 'é': 4, '\u{1F600}': 5, '｡': 6, aa: [3, 2, 1] },
  { nums: [0, -0, 0.1, 1e21, 1e-7, 1.5e-7, 123456789012345680000, 5e-324, -1.25, 1e300, 2 ** 53, 100, 0.000001] },
  { deep: { z: { y: [{ b: 1, a: [] }, {}] }, a: null } },
];

const envelope = wire.createEnvelope('agent', { t: 'tool-call-start', call: 'tu1', name: 'Bash', title: 'Run ls', description: 'Run ls', args: { command: 'ls' } },
  { id: 'cid0000000000000000000001', time: 1700000000000, turn: 'tturn', subagent: 'c0ffee', claudeUuid: 'uuid-1', usage: { input_tokens: 1, output_tokens: 2, cache_read_input_tokens: 3, foo: 'bar' } as any });

const authC = enc.authChallenge(seed);

const out = {
  legacy: { key: b64(secret), plaintext: value, bundle: b64(enc.encrypt(secret, 'legacy', value)) },
  dataKey: { key: b64(dataKey), plaintext: value, bundle: b64(enc.encrypt(dataKey, 'dataKey', value)) },
  blob: { key: b64(secret), data: b64(bytes(100, 3)), bundle: b64(enc.encryptBlob(bytes(100, 3), secret)) },
  sealed: { seed: b64(seed), recipientPub: b64(recipientPub), data: b64(bytes(40, 9)), bundle: b64(enc.libsodiumEncryptForPublicKey(bytes(40, 9), recipientPub)) },
  wrappedDataKey: { seed: b64(seed), key: b64(sessionKey), wrapped: b64(new Uint8Array([0, ...enc.libsodiumEncryptForPublicKey(sessionKey, recipientPub)])) },
  auth: { seed: b64(seed), challenge: b64(authC.challenge), publicKey: b64(authC.publicKey), signature: b64(authC.signature) },
  deriveKey: await Promise.all([
    [secret, 'Happy Blobs', ['master']], [sessionKey, 'Happy Blobs', ['session']], [seed, 'Happy EnCoder', []], [seed, 'X', ['a', 'bb', '你']],
  ].map(async ([m, u, p]: any) => ({ master: b64(m), usage: u, path: p, key: Buffer.from(await dk.deriveKey(m, u, p)).toString('hex') }))),
  hashes: hashCases.map((v) => ({ value: v, json: dj.deterministicStringify(v), hex: dj.hashObject(v), b64url: dj.objectKey(v) })),
  undefinedHash: { input: 'model undefined omitted', hex: dj.hashObject({ isPlan: false, model: undefined }) },
  cuids: Array.from({ length: 20 }, () => cuid.createId()),
  isCuid: ['abc', 'a', 'ABC', 'c0ffee', 'x'.repeat(32), 'x'.repeat(33), 'a-b'].map((s) => ({ s, ok: cuid.isCuid(s) })),
  envelope,
  strip: ['<task-notification>a</task-notification> hi', '  <task-notification><task-notification>x</task-notification></task-notification>\n<task-notification>y</task-notification>rest', '<task-notification>unclosed', 'plain'].map((s) => ({ s, out: wire.stripLeadingTaskNotificationWrappers(s) })),
};
console.log(JSON.stringify(out, null, 1));
