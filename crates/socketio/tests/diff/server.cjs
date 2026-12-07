// Recording socket.io 4.8 server for the JS-vs-Rust differential test.
// Usage: node server.cjs <socket.io pkg dir> [recovery]   (prints the port)
// GET /__trace returns {engines:[{transport, query, upgraded, packets:[...]}]} and resets it.
const { Server } = require(process.argv[2]);
const http = require('http');
let engines = [];
const srv = http.createServer((req, res) => {
  if (req.url === '/__trace') {
    res.writeHead(200, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({ engines }));
    engines = [];
    return;
  }
});
const io = new Server(srv, {
  path: '/socket.io', transports: ['polling', 'websocket'], pingInterval: 60000, pingTimeout: 60000,
  ...(process.argv[3] === 'recovery' ? { connectionStateRecovery: { maxDisconnectionDuration: 60000, skipMiddlewares: true } } : {}),
});
io.engine.on('connection', (sock) => {
  const q = { ...sock.request._query }; delete q.t; delete q.sid;
  const rec = { transport: sock.transport.name, query: q, upgraded: false, packets: [] };
  engines.push(rec);
  sock.on('upgrade', () => { rec.upgraded = true; });
  sock.on('packet', (p) => {
    if (p.type === 'ping' || p.type === 'pong' || p.type === 'noop' || p.type === 'upgrade') return;
    rec.packets.push(typeof p.data === 'string' || p.data === undefined ? { type: p.type, data: p.data ?? null } : { type: p.type, bin: Buffer.from(p.data).toString('base64') });
  });
});
const auth = (socket, next) => {
  if (!socket.handshake.auth.token) return next(Object.assign(new Error('Missing authentication token'), { data: { code: 401 } }));
  next();
};
const handlers = (socket) => {
  socket.join('room');
  socket.on('echo', (...a) => { const cb = typeof a[a.length - 1] === 'function' ? a.pop() : null; cb ? cb(...a) : socket.emit('echoed', ...a); });
  socket.on('ask', () => socket.emit('question', 'q?', 42, (...ans) => socket.emit('answer', ...ans)));
  socket.on('bin', (cb) => cb(Buffer.from([1, 2, 3]), { nested: Buffer.from('hi'), list: [Buffer.from([0]), 'x'] }));
  socket.on('server-bin', () => socket.emit('bin-event', { blob: Buffer.from([9, 8, 7]) }, Buffer.alloc(0)));
  socket.on('kick', () => socket.disconnect(true));
  socket.on('kill-conn', () => socket.conn.close());
  socket.on('kill-and-emit', () => { socket.conn.close(); setTimeout(() => io.to('room').emit('missed', 'while-away'), 100); });
  socket.on('room-emit', (n) => { for (let i = 0; i < n; i++) io.to('room').emit('r', i); });
  socket.on('hello', () => socket.emit('hello-back', { auth: socket.handshake.auth, nsp: socket.nsp.name, recovered: socket.recovered }));
  let drops = 0;
  socket.on('flaky', (n, cb) => { if (drops++ < n) return; cb('ok-after', drops); });
  socket.on('nack', () => {});
};
io.use(auth); io.on('connection', handlers);
io.of('/admin').use(auth).on('connection', handlers);
srv.listen(0, '127.0.0.1', () => console.log(srv.address().port));
