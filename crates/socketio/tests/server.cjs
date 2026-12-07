// Real socket.io server for compat tests.
// Usage: node server.cjs <socket.io pkg dir> '<json config>'
// config: { path, transports, pingInterval, pingTimeout, recovery, maxHttpBufferSize, cookie, failAuthFirst }
const { Server } = require(process.argv[2]);
const http = require('http');
const cfg = JSON.parse(process.argv[3] || '{}');
const srv = http.createServer();
const opts = {
  path: cfg.path || '/socket.io',
  transports: cfg.transports || ['polling', 'websocket'],
  pingInterval: cfg.pingInterval || 1000,
  pingTimeout: cfg.pingTimeout || 2000,
  maxHttpBufferSize: cfg.maxHttpBufferSize || 1e6,
  cookie: cfg.cookie ? { name: 'io', httpOnly: true, path: '/' } : false,
};
if (cfg.recovery) opts.connectionStateRecovery = { maxDisconnectionDuration: 60000, skipMiddlewares: true };
const io = new Server(srv, opts);
let authCalls = 0;
const cookiesSeen = [];
io.engine.on('initial_headers', (headers) => { if (cfg.cookie) headers['set-cookie'] = ['sticky=abc123; Path=/']; });
io.engine.on('headers', (headers, req) => { if (req.headers.cookie) cookiesSeen.push(req.headers.cookie); });
const handlers = (socket) => {
  socket.join('room');
  socket.emit('hello', { auth: socket.handshake.auth, nsp: socket.nsp.name, recovered: socket.recovered, header: socket.handshake.headers['x-happy-client'] || null });
  socket.on('echo', (...args) => { const cb = args.pop(); cb(...args); });
  socket.on('echo-noack', (...args) => socket.emit('echoed', ...args));
  socket.on('ask-me', () => socket.emit('question', 'q?', 42, (...ans) => socket.emit('answer', ...ans)));
  socket.on('bin', (cb) => cb(Buffer.from([1, 2, 3]), { nested: Buffer.from('hi') }));
  socket.on('kick', () => socket.disconnect(true));
  socket.on('kill-conn', () => socket.conn.close());
  socket.on('kill-and-emit', () => { socket.conn.close(); setTimeout(() => io.to('room').emit('missed', 'while-away'), 50); });
  let drops = 0;
  socket.on('flaky', (n, cb) => { if (drops++ < n) return; cb('ok-after', drops); });
  socket.on('stats', (cb) => cb({ engines: io.engine.clientsCount, transport: socket.conn.transport.name, authCalls, cookies: cookiesSeen }));
  socket.on('nack', () => {});
  socket.on('burst', (n) => { for (let i = 0; i < n; i++) socket.emit('b', i); });
  socket.on('burst-room', (n) => { for (let i = 0; i < n; i++) io.to('room').emit('b', i); });
};
const auth = (socket, next) => {
  authCalls++;
  if (!socket.handshake.auth.token) return next(Object.assign(new Error('Missing authentication token'), { data: { code: 401 } }));
  if (cfg.failAuthFirst && authCalls === 1) return next(new Error('try again'));
  next();
};
io.use(auth);
io.on('connection', handlers);
io.of('/admin').use(auth).on('connection', handlers);
srv.listen(0, '127.0.0.1', () => console.log(srv.address().port));
