// Rust -> TS check: decrypts / recomputes everything in a Rust-produced file with the TS code.
// Usage: tsx verify.mts <happy repo root> <rust_vectors.json>
import { readFileSync } from 'node:fs';
const root = process.argv[2];
const v = JSON.parse(readFileSync(process.argv[3], 'utf8'));
const enc = await import(`${root}/packages/happy-cli/src/api/encryption.ts`);
const dj = await import(`${root}/packages/happy-cli/src/utils/deterministicJson.ts`);
const tweetnacl = (await import(`${root}/node_modules/tweetnacl/nacl-fast.js`)).default;
const d = enc.decodeBase64;
const res: Record<string, any> = {};
res.legacy = enc.decrypt(d(v.legacy.key), 'legacy', d(v.legacy.bundle));
res.dataKey = enc.decrypt(d(v.dataKey.key), 'dataKey', d(v.dataKey.bundle));
res.blob = enc.encodeBase64(enc.decryptBlob(d(v.blob.bundle), d(v.blob.key)));
// Open the Rust-wrapped key with tweetnacl, as the app would.
const seedSk = new Uint8Array((await import('node:crypto')).createHash('sha512').update(d(v.wrap.seed)).digest()).slice(0, 32);
const w = d(v.wrap.wrapped);
const opened = tweetnacl.box.open(w.slice(1 + 32 + 24), w.slice(1 + 32, 1 + 32 + 24), w.slice(1, 1 + 32), seedSk);
res.wrap = opened ? enc.encodeBase64(opened) : null;
res.authValid = tweetnacl.sign.detached.verify(d(v.auth.challenge), d(v.auth.signature), d(v.auth.publicKey));
res.authPubMatches = enc.encodeBase64(tweetnacl.sign.keyPair.fromSeed(d(v.auth.seed)).publicKey) === v.auth.publicKey;
res.hashes = v.hashes.map((h: any) => ({ json: dj.deterministicStringify(h.value), hex: dj.hashObject(h.value) }));
console.log(JSON.stringify(res));
