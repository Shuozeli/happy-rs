// Reference runner: executes a scenario with socket.io-client 4.8 and prints the client trace.
// Usage: node client.cjs <socket.io-client pkg dir> <url> '<scenario json>'
const { Manager } = require(process.argv[2]);
const url = process.argv[3];
const scenario = JSON.parse(process.argv[4]);
const trace = [];
const sockets = {};
let manager;
const enc = (v) => {
  if (Buffer.isBuffer(v) || v instanceof ArrayBuffer || ArrayBuffer.isView(v)) return { $bin: Buffer.from(v).toString('base64') };
  if (Array.isArray(v)) return v.map(enc);
  if (v && typeof v === 'object') return Object.fromEntries(Object.entries(v).map(([k, x]) => [k, enc(x)]));
  return v;
};
const dec = (v) => {
  if (v && typeof v === 'object' && !Array.isArray(v) && '$bin' in v) return Buffer.from(v.$bin, 'base64');
  if (Array.isArray(v)) return v.map(dec);
  if (v && typeof v === 'object') return Object.fromEntries(Object.entries(v).map(([k, x]) => [k, dec(x)]));
  return v;
};
const count = (pred) => trace.filter(pred).length;
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
async function waitFor(pred, n, what) {
  const end = Date.now() + 10000;
  while (count(pred) < n) { if (Date.now() > end) { trace.push({ t: 'timeout', what }); return; } await sleep(10); }
}
(async () => {
  for (const [i, step] of scenario.steps.entries()) {
    switch (step.op) {
      case 'manager': {
        manager = new Manager(url, { randomizationFactor: 0, ...step.opts });
        for (const ev of ['reconnect_attempt', 'reconnect', 'reconnect_failed', 'reconnect_error']) manager.on(ev, () => trace.push({ t: 'manager', name: ev }));
        break;
      }
      case 'socket': {
        let n = 0;
        const auth = step.auth === 'dynamic' ? (cb) => cb({ token: 't', n: n++ }) : step.auth;
        const s = manager.socket(step.nsp || '/', { auth, ackTimeout: step.ackTimeout, retries: step.retries });
        sockets[step.s] = s;
        s.on('connect', () => trace.push({ t: 'connect', s: step.s, recovered: s.recovered }));
        s.on('connect_error', (e) => trace.push({ t: 'connect_error', s: step.s, message: e.message, data: e.data ?? null }));
        s.on('disconnect', (reason) => trace.push({ t: 'disconnect', s: step.s, reason }));
        s.onAny((name, ...args) => {
          const cb = typeof args[args.length - 1] === 'function' ? args.pop() : null;
          trace.push({ t: 'event', s: step.s, name, args: enc(args), ack: !!cb });
          const auto = (scenario.autoack || {})[name];
          if (cb && auto) cb(...dec(auto));
        });
        break;
      }
      case 'connect': sockets[step.s].connect(); break;
      case 'disconnect': sockets[step.s].disconnect(); break;
      case 'close_manager': manager._close(); break;
      case 'emit': {
        const s = sockets[step.s];
        let target = s;
        if (step.volatile) target = target.volatile;
        const args = dec(step.args || []);
        try {
          if (step.ack) {
            const em = step.timeout ? target.timeout(step.timeout) : target;
            em.emitWithAck(step.event, ...args).then((r) => trace.push({ t: 'ack', s: step.s, step: i, value: enc(r === undefined ? null : r) }), (e) => trace.push({ t: 'ack', s: step.s, step: i, error: e.message }));
          } else target.emit(step.event, ...args);
        } catch (e) { trace.push({ t: 'emit_error', s: step.s, error: e.message }); }
        break;
      }
      case 'wait': {
        const [kind, name] = step.for.split(':');
        const pred = kind === 'event' ? (e) => e.t === 'event' && e.name === name && (!step.s || e.s === step.s)
          : kind === 'manager' ? (e) => e.t === 'manager' && e.name === name
          : kind === 'ack' ? (e) => e.t === 'ack' && e.step === Number(name)
          : (e) => e.t === kind && (!step.s || e.s === step.s);
        await waitFor(pred, step.n || 1, step.for);
        break;
      }
      case 'sleep': await sleep(step.ms); break;
      case 'transport': trace.push({ t: 'transport', name: manager.engine && manager.engine.transport ? manager.engine.transport.name : null }); break;
    }
  }
  await sleep(scenario.settle ?? 300);
  if (manager) manager._close();
  console.log(JSON.stringify(trace));
  process.exit(0);
})();
