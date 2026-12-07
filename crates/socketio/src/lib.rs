//! Socket.IO v4 client for Rust, matching `socket.io-client` 4.8 semantics.
//!
//! - **Engine.IO 4** ([`engine`]): HTTP long-polling and websocket, polling→websocket upgrade,
//!   heartbeat watchdog, maxPayload batching, cookie jar.
//! - **Socket.IO 5** ([`parser`]): binary attachments ([`Data::Binary`] anywhere in the args),
//!   namespaces multiplexed over one [`Manager`] connection.
//! - **Manager**: automatic reconnection with exponential backoff + jitter, attempt limits,
//!   connect timeout, `reconnect*` events.
//! - **Socket**: offline send buffer, receive buffer until connected, acks (with per-emit or default
//!   timeouts), `emitWithAck`, volatile emits, `retries` queue, connection state recovery
//!   (`pid` / `offset`), dynamic `auth`.
//!
//! Reserved event names cannot be emitted. Not supported: WebTransport, per-message deflate.

pub mod data;
pub mod engine;
pub mod parser;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

pub use data::Data;
pub use engine::{EngineOptions, TransportKind};
use engine::{EngineEvent, EngineHandle};
use parser::{Decoder, Packet, PacketType, RESERVED_EVENTS};

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum Error {
    #[error("\"{0}\" is a reserved event name")]
    Reserved(String),
    #[error("operation has timed out")]
    Timeout,
    #[error("socket has been disconnected")]
    Disconnected,
    #[error("manager is gone")]
    Closed,
    #[error("{0}")]
    Other(String),
}

/// `auth` option: sent in every CONNECT packet; a function is re-evaluated on each (re)connect.
#[derive(Clone, Default)]
pub enum Auth {
    #[default]
    None,
    Static(Value),
    Dynamic(Arc<dyn Fn() -> Value + Send + Sync>),
}

impl Auth {
    fn value(&self) -> Option<Value> {
        match self {
            Auth::None => None,
            Auth::Static(v) => Some(v.clone()),
            Auth::Dynamic(f) => Some(f()),
        }
    }
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Auth::None => "Auth::None",
            Auth::Static(_) => "Auth::Static(..)",
            Auth::Dynamic(_) => "Auth::Dynamic(..)",
        })
    }
}

#[derive(Debug, Clone)]
pub struct ManagerOptions {
    /// Engine options; `engine.path` defaults to `/socket.io`.
    pub engine: EngineOptions,
    pub reconnection: bool,
    /// `None` = Infinity.
    pub reconnection_attempts: Option<u32>,
    pub reconnection_delay: Duration,
    pub reconnection_delay_max: Duration,
    pub randomization_factor: f64,
    /// Connection timeout; `None` disables (JS `timeout: false`).
    pub timeout: Option<Duration>,
    pub auto_connect: bool,
}

impl Default for ManagerOptions {
    fn default() -> Self {
        Self {
            engine: EngineOptions { path: "/socket.io".into(), ..EngineOptions::default() },
            reconnection: true,
            reconnection_attempts: None,
            reconnection_delay: Duration::from_millis(1000),
            reconnection_delay_max: Duration::from_millis(5000),
            randomization_factor: 0.5,
            timeout: Some(Duration::from_millis(20_000)),
            auto_connect: true,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SocketOptions {
    pub auth: Auth,
    /// Default ack timeout for emits with acks.
    pub ack_timeout: Option<Duration>,
    /// Enable the retry queue: every non-volatile emit is acked and retried up to `retries` times.
    pub retries: Option<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ManagerEvent {
    Open,
    Close { reason: String, description: Option<String> },
    Error(String),
    Ping,
    Upgrade(TransportKind),
    ReconnectAttempt(u32),
    Reconnect(u32),
    ReconnectError(String),
    ReconnectFailed,
}

#[derive(Debug, Clone)]
pub enum SocketEvent {
    Connect { recovered: bool },
    ConnectError { message: String, data: Option<Data> },
    Disconnect { reason: String, description: Option<String> },
    /// Server event. Numeric event names are rendered as strings.
    Event { name: String, args: Vec<Data>, ack: Option<AckSender> },
}

/// Reply handle for a server event that asked for an ack. Only the first `send` is delivered
/// (shared across all subscribers, like the JS `ack` function).
#[derive(Clone)]
pub struct AckSender {
    nsp: String,
    id: u64,
    sent: Arc<AtomicBool>,
    tx: mpsc::UnboundedSender<Cmd>,
}

impl std::fmt::Debug for AckSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AckSender({}#{})", self.nsp, self.id)
    }
}

impl AckSender {
    pub fn send(&self, args: Vec<Data>) {
        if !self.sent.swap(true, Ordering::SeqCst) {
            let _ = self.tx.send(Cmd::AckReply { nsp: self.nsp.clone(), id: self.id, args });
        }
    }
}

type Callback = Box<dyn FnOnce(Vec<Data>) + Send>;

enum AckKind {
    /// `emitWithAck` / timeout acks: resolved with Err on timeout or disconnect.
    WithError(oneshot::Sender<Result<Vec<Data>, Error>>),
    /// Plain callback: kept across disconnects, never errors.
    Plain(Callback),
    /// Internal ack of a retry-queue entry.
    Queue(u64),
}

#[derive(Clone, Copy, Default)]
struct Flags {
    volatile: bool,
    timeout: Option<Duration>,
    from_queue: bool,
}

enum Cmd {
    NewSocket { nsp: String, opts: SocketOptions, events: mpsc::UnboundedSender<SocketEvent>, shared: Arc<NspShared> },
    Connect(String),
    Disconnect(String),
    Emit { nsp: String, event: String, args: Vec<Data>, ack: Option<AckKind>, flags: Flags },
    AckReply { nsp: String, id: u64, args: Vec<Data> },
    AckTimeout { nsp: String, id: u64 },
    Subscribe(String, mpsc::UnboundedSender<SocketEvent>),
    SubscribeManager(mpsc::UnboundedSender<ManagerEvent>),
    Open,
    Close,
    ReconnectTimer(u64),
    OpenTimeout(u64),
}

#[derive(Default)]
struct NspShared {
    connected: AtomicBool,
    recovered: AtomicBool,
    id: Mutex<Option<String>>,
}

struct ManagerShared {
    engine: Mutex<Option<EngineHandle>>,
}

/// A Socket.IO connection (one engine) multiplexing namespaces. Cheap to clone.
#[derive(Clone)]
pub struct Manager {
    tx: mpsc::UnboundedSender<Cmd>,
    shared: Arc<ManagerShared>,
    sockets: Arc<Mutex<HashMap<String, Socket>>>,
}

impl Manager {
    /// `new Manager(url, opts)`. With `auto_connect` the engine opens immediately.
    pub fn new(url: impl Into<String>, mut opts: ManagerOptions) -> Self {
        opts.engine.url = url.into();
        let (tx, rx) = mpsc::unbounded_channel();
        let shared = Arc::new(ManagerShared { engine: Mutex::new(None) });
        let actor = Actor::new(opts.clone(), tx.clone(), shared.clone());
        tokio::spawn(actor.run(rx));
        if opts.auto_connect {
            let _ = tx.send(Cmd::Open);
        }
        Self { tx, shared, sockets: Default::default() }
    }

    /// `manager.socket(nsp, opts)`: cached per namespace.
    pub fn socket(&self, nsp: &str, opts: SocketOptions) -> Socket {
        let nsp = if nsp.is_empty() { "/".to_owned() } else { nsp.to_owned() };
        let mut sockets = self.sockets.lock().unwrap();
        if let Some(s) = sockets.get(&nsp) {
            let _ = self.tx.send(Cmd::Connect(nsp.clone()));
            return s.clone();
        }
        let (etx, erx) = mpsc::unbounded_channel();
        let shared = Arc::new(NspShared::default());
        let _ = self.tx.send(Cmd::NewSocket { nsp: nsp.clone(), opts, events: etx, shared: shared.clone() });
        let s = Socket { nsp: nsp.clone(), tx: self.tx.clone(), shared, events: Arc::new(Mutex::new(Some(erx))), manager: self.shared.clone() };
        sockets.insert(nsp, s.clone());
        s
    }

    pub fn open(&self) {
        let _ = self.tx.send(Cmd::Open);
    }

    /// Close the connection and stop reconnecting (`manager.disconnect()`).
    pub fn disconnect(&self) {
        let _ = self.tx.send(Cmd::Close);
    }

    pub fn subscribe(&self) -> mpsc::UnboundedReceiver<ManagerEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = self.tx.send(Cmd::SubscribeManager(tx));
        rx
    }

    /// Current engine transport, if connected.
    pub fn transport(&self) -> Option<TransportKind> {
        self.shared.engine.lock().unwrap().as_ref().and_then(EngineHandle::transport)
    }
}

/// `io(url, opts)`: a Manager plus the socket for the namespace in the URL path.
pub fn connect(url: &str, opts: ManagerOptions, socket_opts: SocketOptions) -> Result<(Manager, Socket), Error> {
    let u = url::Url::parse(url).map_err(|e| Error::Other(e.to_string()))?;
    let nsp = match u.path() {
        "" | "/" => "/".to_owned(),
        p => p.to_owned(),
    };
    let origin = u.origin().ascii_serialization();
    let mut opts = opts;
    opts.engine.query.extend(u.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())));
    let m = Manager::new(origin, opts);
    let s = m.socket(&nsp, socket_opts);
    Ok((m, s))
}

/// A namespace socket. Cheap to clone; all clones share state.
#[derive(Clone)]
pub struct Socket {
    nsp: String,
    tx: mpsc::UnboundedSender<Cmd>,
    shared: Arc<NspShared>,
    events: Arc<Mutex<Option<mpsc::UnboundedReceiver<SocketEvent>>>>,
    manager: Arc<ManagerShared>,
}

impl Socket {
    pub fn nsp(&self) -> &str {
        &self.nsp
    }

    /// The event stream created with the socket (sees every event since creation). Once only.
    pub fn take_events(&self) -> Option<mpsc::UnboundedReceiver<SocketEvent>> {
        self.events.lock().unwrap().take()
    }

    /// An additional event stream, from now on.
    pub fn subscribe(&self) -> mpsc::UnboundedReceiver<SocketEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        let _ = self.tx.send(Cmd::Subscribe(self.nsp.clone(), tx));
        rx
    }

    pub fn connect(&self) {
        let _ = self.tx.send(Cmd::Connect(self.nsp.clone()));
    }

    pub fn disconnect(&self) {
        let _ = self.tx.send(Cmd::Disconnect(self.nsp.clone()));
    }

    pub fn connected(&self) -> bool {
        self.shared.connected.load(Ordering::SeqCst)
    }

    pub fn recovered(&self) -> bool {
        self.shared.recovered.load(Ordering::SeqCst)
    }

    pub fn id(&self) -> Option<String> {
        self.shared.id.lock().unwrap().clone()
    }

    /// Engine transport currently in use.
    pub fn transport(&self) -> Option<TransportKind> {
        self.manager.engine.lock().unwrap().as_ref().and_then(EngineHandle::transport)
    }

    fn emitter(&self) -> Emitter<'_> {
        Emitter { socket: self, flags: Flags::default() }
    }

    pub fn volatile(&self) -> Emitter<'_> {
        self.emitter().volatile()
    }

    pub fn timeout(&self, d: Duration) -> Emitter<'_> {
        self.emitter().timeout(d)
    }

    pub fn emit(&self, event: &str, args: Vec<Data>) -> Result<(), Error> {
        self.emitter().emit(event, args)
    }

    pub async fn emit_with_ack(&self, event: &str, args: Vec<Data>) -> Result<Vec<Data>, Error> {
        self.emitter().emit_with_ack(event, args).await
    }

    pub fn emit_with_callback(&self, event: &str, args: Vec<Data>, cb: impl FnOnce(Vec<Data>) + Send + 'static) -> Result<(), Error> {
        self.emitter().emit_with_callback(event, args, cb)
    }
}

/// Emit with flags (`socket.volatile`, `socket.timeout(ms)`).
pub struct Emitter<'a> {
    socket: &'a Socket,
    flags: Flags,
}

impl Emitter<'_> {
    pub fn volatile(mut self) -> Self {
        self.flags.volatile = true;
        self
    }

    pub fn timeout(mut self, d: Duration) -> Self {
        self.flags.timeout = Some(d);
        self
    }

    fn send(&self, event: &str, args: Vec<Data>, ack: Option<AckKind>) -> Result<(), Error> {
        if RESERVED_EVENTS.contains(&event) {
            return Err(Error::Reserved(event.to_owned()));
        }
        self.socket
            .tx
            .send(Cmd::Emit { nsp: self.socket.nsp.clone(), event: event.to_owned(), args, ack, flags: self.flags })
            .map_err(|_| Error::Closed)
    }

    pub fn emit(&self, event: &str, args: Vec<Data>) -> Result<(), Error> {
        self.send(event, args, None)
    }

    /// `emitWithAck`: resolves with the server's ack args.
    pub async fn emit_with_ack(&self, event: &str, args: Vec<Data>) -> Result<Vec<Data>, Error> {
        let (tx, rx) = oneshot::channel();
        self.send(event, args, Some(AckKind::WithError(tx)))?;
        rx.await.map_err(|_| Error::Closed)?
    }

    pub fn emit_with_callback(&self, event: &str, args: Vec<Data>, cb: impl FnOnce(Vec<Data>) + Send + 'static) -> Result<(), Error> {
        self.send(event, args, Some(AckKind::Plain(Box::new(cb))))
    }
}

// ------------------------------------------------------------------------------------------------

/// socket.io-client `Backoff` (backo2).
struct Backoff {
    ms: f64,
    max: f64,
    factor: f64,
    jitter: f64,
    attempts: u32,
}

impl Backoff {
    fn duration(&mut self) -> Duration {
        use rand::Rng;
        let mut ms = self.ms * self.factor.powi(self.attempts as i32);
        self.attempts += 1;
        if self.jitter > 0.0 {
            let rand: f64 = rand::thread_rng().gen();
            let deviation = (rand * self.jitter * ms).floor();
            ms = if ((rand * 10.0).floor() as i64) & 1 == 0 { ms - deviation } else { ms + deviation };
        }
        Duration::from_millis(ms.min(self.max).max(0.0) as u64)
    }
}

struct QueueEntry {
    qid: u64,
    try_count: u32,
    pending: bool,
    event: String,
    args: Vec<Data>,
    flags: Flags,
    done: Option<AckKind>,
}

struct Nsp {
    opts: SocketOptions,
    shared: Arc<NspShared>,
    subscribers: Vec<mpsc::UnboundedSender<SocketEvent>>,
    active: bool,
    connected: bool,
    pid: Option<String>,
    last_offset: Option<String>,
    send_buffer: Vec<Packet>,
    receive_buffer: Vec<(String, Vec<Data>, Option<AckSender>)>,
    acks: HashMap<u64, AckKind>,
    ids: u64,
    queue: VecDeque<QueueEntry>,
    queue_seq: u64,
}

impl Nsp {
    fn emit(&mut self, e: SocketEvent) {
        self.subscribers.retain(|s| s.send(e.clone()).is_ok());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ready {
    Closed,
    Opening,
    Open,
}

struct Actor {
    opts: ManagerOptions,
    tx: mpsc::UnboundedSender<Cmd>,
    shared: Arc<ManagerShared>,
    /// Insertion-ordered: JS (re)sends CONNECT in socket creation order.
    nsps: indexmap::IndexMap<String, Nsp>,
    subscribers: Vec<mpsc::UnboundedSender<ManagerEvent>>,
    ready: Ready,
    engine: Option<(EngineHandle, mpsc::UnboundedReceiver<EngineEvent>)>,
    /// Bumped to invalidate timers and stale engines.
    gen: u64,
    open_is_reconnect: bool,
    reconnecting: bool,
    skip_reconnect: bool,
    backoff: Backoff,
    decoder: Decoder,
}

impl Actor {
    fn new(opts: ManagerOptions, tx: mpsc::UnboundedSender<Cmd>, shared: Arc<ManagerShared>) -> Self {
        let backoff = Backoff {
            ms: opts.reconnection_delay.as_millis() as f64,
            max: opts.reconnection_delay_max.as_millis() as f64,
            factor: 2.0,
            jitter: if opts.randomization_factor > 0.0 && opts.randomization_factor <= 1.0 { opts.randomization_factor } else { 0.0 },
            attempts: 0,
        };
        Self {
            skip_reconnect: !opts.reconnection,
            opts,
            tx,
            shared,
            nsps: indexmap::IndexMap::new(),
            subscribers: Vec::new(),
            ready: Ready::Closed,
            engine: None,
            gen: 0,
            open_is_reconnect: false,
            reconnecting: false,
            backoff,
            decoder: Decoder::default(),
        }
    }

    fn memit(&mut self, e: ManagerEvent) {
        self.subscribers.retain(|s| s.send(e.clone()).is_ok());
    }

    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Cmd>) {
        loop {
            let ev = async {
                match self.engine.as_mut() {
                    Some((_, erx)) => erx.recv().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                cmd = rx.recv() => match cmd {
                    Some(cmd) => self.on_cmd(cmd),
                    None => {
                        self.close_manager();
                        return;
                    }
                },
                ev = ev => match ev {
                    Some(ev) => self.on_engine(ev),
                    None => self.engine = None,
                },
            }
        }
    }

    fn after(&self, d: Duration, cmd: Cmd) {
        let tx = self.tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(d).await;
            let _ = tx.send(cmd);
        });
    }

    // ---- manager ----

    fn open(&mut self, reconnect: bool) {
        if self.ready != Ready::Closed {
            return;
        }
        self.gen += 1;
        let (h, erx) = engine::open(self.opts.engine.clone());
        *self.shared.engine.lock().unwrap() = Some(h.clone());
        self.engine = Some((h, erx));
        self.ready = Ready::Opening;
        self.open_is_reconnect = reconnect;
        if !reconnect {
            self.skip_reconnect = !self.opts.reconnection;
        }
        if let Some(t) = self.opts.timeout {
            self.after(t, Cmd::OpenTimeout(self.gen));
        }
    }

    fn on_open_error(&mut self, err: String) {
        // Manager.open onError
        self.cleanup();
        self.ready = Ready::Closed;
        self.memit(ManagerEvent::Error(err.clone()));
        self.socket_errors(&err);
        if self.open_is_reconnect {
            self.reconnecting = false;
            self.reconnect();
            self.memit(ManagerEvent::ReconnectError(err));
        } else if !self.reconnecting && self.opts.reconnection && !self.skip_reconnect && self.backoff.attempts == 0 {
            self.reconnect();
        }
    }

    /// Detach from the current engine (timers are invalidated by `gen`).
    fn cleanup(&mut self) {
        self.gen += 1;
        if let Some((h, _)) = self.engine.take() {
            h.close();
        }
        *self.shared.engine.lock().unwrap() = None;
        self.decoder.reset();
    }

    fn on_engine(&mut self, ev: EngineEvent) {
        match ev {
            EngineEvent::Open(_) => {
                if self.ready != Ready::Opening {
                    return;
                }
                self.gen += 1; // cancels the open timeout
                self.ready = Ready::Open;
                self.memit(ManagerEvent::Open);
                if self.open_is_reconnect {
                    let attempt = self.backoff.attempts;
                    self.reconnecting = false;
                    self.backoff.attempts = 0;
                    self.memit(ManagerEvent::Reconnect(attempt));
                }
                let active: Vec<String> = self.nsps.iter().filter(|(_, n)| n.active).map(|(k, _)| k.clone()).collect();
                for nsp in active {
                    self.socket_onopen(&nsp);
                }
            }
            EngineEvent::Message(d) => match self.decoder.add(d) {
                Ok(Some(p)) => self.on_packet(p),
                Ok(None) => {}
                Err(e) => self.on_close("parse error", Some(e.0)),
            },
            EngineEvent::Ping => self.memit(ManagerEvent::Ping),
            EngineEvent::Upgrade(k) => self.memit(ManagerEvent::Upgrade(k)),
            EngineEvent::Upgrading(_) | EngineEvent::UpgradeError(_) => {}
            EngineEvent::Error(e) => {
                if self.ready == Ready::Opening {
                    self.on_open_error(e);
                } else {
                    self.memit(ManagerEvent::Error(e.clone()));
                    self.socket_errors(&e);
                }
            }
            EngineEvent::Close { reason, description } => {
                if self.ready == Ready::Open {
                    self.on_close(&reason, description);
                } else if self.ready == Ready::Opening {
                    self.on_open_error(description.unwrap_or(reason));
                }
            }
        }
    }

    fn on_close(&mut self, reason: &str, description: Option<String>) {
        self.cleanup();
        self.backoff.attempts = 0;
        self.ready = Ready::Closed;
        self.memit(ManagerEvent::Close { reason: reason.into(), description: description.clone() });
        let active: Vec<String> = self.nsps.iter().filter(|(_, n)| n.active).map(|(k, _)| k.clone()).collect();
        for nsp in active {
            self.socket_onclose(&nsp, reason, description.clone());
        }
        if self.opts.reconnection && !self.skip_reconnect {
            self.reconnect();
        }
    }

    fn reconnect(&mut self) {
        if self.reconnecting || self.skip_reconnect {
            return;
        }
        if self.opts.reconnection_attempts.is_some_and(|max| self.backoff.attempts >= max) {
            self.backoff.attempts = 0;
            self.memit(ManagerEvent::ReconnectFailed);
            self.reconnecting = false;
        } else {
            let delay = self.backoff.duration();
            self.reconnecting = true;
            self.after(delay, Cmd::ReconnectTimer(self.gen));
        }
    }

    fn close_manager(&mut self) {
        // Manager._close
        // JS always runs onclose here, even when already closed: active sockets get a
        // "forced close" disconnect.
        self.skip_reconnect = true;
        self.reconnecting = false;
        self.on_close("forced close", None);
    }

    fn on_cmd(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::NewSocket { nsp, opts, events, shared } => {
                self.nsps.insert(
                    nsp.clone(),
                    Nsp {
                        opts,
                        shared,
                        subscribers: vec![events],
                        active: false,
                        connected: false,
                        pid: None,
                        last_offset: None,
                        send_buffer: Vec::new(),
                        receive_buffer: Vec::new(),
                        acks: HashMap::new(),
                        ids: 0,
                        queue: VecDeque::new(),
                        queue_seq: 0,
                    },
                );
                if self.opts.auto_connect {
                    self.socket_connect(&nsp);
                }
            }
            Cmd::Connect(nsp) => self.socket_connect(&nsp),
            Cmd::Disconnect(nsp) => self.socket_disconnect(&nsp),
            Cmd::Emit { nsp, event, args, ack, flags } => self.socket_emit(&nsp, event, args, ack, flags),
            Cmd::AckReply { nsp, id, args } => {
                if self.nsps.contains_key(&nsp) {
                    let mut p = Packet::new(PacketType::Ack, &nsp, Some(Data::Array(args)));
                    p.id = Some(id);
                    self.packet(p);
                }
            }
            Cmd::AckTimeout { nsp, id } => {
                let Some(n) = self.nsps.get_mut(&nsp) else { return };
                if let Some(ack) = n.acks.remove(&id) {
                    n.send_buffer.retain(|p| p.id != Some(id));
                    self.resolve_ack(&nsp, ack, Err(Error::Timeout));
                }
            }
            Cmd::Subscribe(nsp, tx) => {
                if let Some(n) = self.nsps.get_mut(&nsp) {
                    n.subscribers.push(tx);
                }
            }
            Cmd::SubscribeManager(tx) => self.subscribers.push(tx),
            Cmd::Open => {
                self.skip_reconnect = !self.opts.reconnection;
                self.open(false)
            }
            Cmd::Close => self.close_manager(),
            Cmd::ReconnectTimer(gen) => {
                if gen != self.gen || self.skip_reconnect {
                    return;
                }
                let attempt = self.backoff.attempts;
                self.memit(ManagerEvent::ReconnectAttempt(attempt));
                if self.skip_reconnect {
                    return;
                }
                self.open(true);
            }
            Cmd::OpenTimeout(gen) => {
                if gen == self.gen && self.ready == Ready::Opening {
                    self.on_open_error("timeout".into());
                }
            }
        }
    }

    // ---- sockets ----

    fn engine_handle(&self) -> Option<&EngineHandle> {
        self.engine.as_ref().map(|(h, _)| h)
    }

    fn packet(&mut self, mut p: Packet) {
        if p.nsp.is_empty() {
            p.nsp = "/".into();
        }
        if let Some(h) = self.engine_handle() {
            for frame in p.encode() {
                h.send(frame);
            }
        }
    }

    fn socket_connect(&mut self, nsp: &str) {
        let Some(n) = self.nsps.get_mut(nsp) else { return };
        if n.connected {
            return;
        }
        n.active = true;
        if !self.reconnecting && self.ready == Ready::Closed {
            self.open(false);
        }
        if self.ready == Ready::Open {
            self.socket_onopen(nsp);
        }
    }

    fn socket_onopen(&mut self, nsp: &str) {
        let Some(n) = self.nsps.get(nsp) else { return };
        let auth = n.opts.auth.value();
        let data = match &n.pid {
            Some(pid) => {
                let mut m = serde_json::Map::new();
                m.insert("pid".into(), json!(pid));
                // JS: `{pid, offset: this._lastOffset, ...auth}`; JSON.stringify drops an undefined offset.
                if let Some(off) = &n.last_offset {
                    m.insert("offset".into(), json!(off));
                }
                if let Some(Value::Object(a)) = auth {
                    m.extend(a);
                }
                Some(Value::Object(m))
            }
            None => auth,
        };
        self.packet(Packet::new(PacketType::Connect, nsp, data.map(Data::from)));
    }

    fn socket_errors(&mut self, err: &str) {
        for n in self.nsps.values_mut() {
            if n.active && !n.connected {
                n.emit(SocketEvent::ConnectError { message: err.to_owned(), data: None });
            }
        }
    }

    fn socket_onclose(&mut self, nsp: &str, reason: &str, description: Option<String>) {
        let Some(n) = self.nsps.get_mut(nsp) else { return };
        n.connected = false;
        n.shared.connected.store(false, Ordering::SeqCst);
        *n.shared.id.lock().unwrap() = None;
        n.emit(SocketEvent::Disconnect { reason: reason.to_owned(), description });
        // _clearAcks: error-aware acks not waiting in the send buffer fail now.
        let ids: Vec<u64> = n.acks.iter().filter(|(id, a)| !matches!(a, AckKind::Plain(_)) && !n.send_buffer.iter().any(|p| p.id == Some(**id))).map(|(id, _)| *id).collect();
        let acks: Vec<AckKind> = ids.iter().filter_map(|id| n.acks.remove(id)).collect();
        for a in acks {
            self.resolve_ack(nsp, a, Err(Error::Disconnected));
        }
    }

    fn socket_destroy(&mut self, nsp: &str) {
        if let Some(n) = self.nsps.get_mut(nsp) {
            n.active = false;
        }
        // Manager._destroy: close once no socket is active.
        if !self.nsps.values().any(|n| n.active) {
            self.close_manager();
        }
    }

    fn socket_disconnect(&mut self, nsp: &str) {
        let Some(n) = self.nsps.get(nsp) else { return };
        let was_connected = n.connected;
        if was_connected {
            self.packet(Packet::new(PacketType::Disconnect, nsp, None));
        }
        self.socket_destroy(nsp);
        if was_connected {
            self.socket_onclose(nsp, "io client disconnect", None);
        }
    }

    fn socket_emit(&mut self, nsp: &str, event: String, args: Vec<Data>, ack: Option<AckKind>, flags: Flags) {
        let writable = self.engine_handle().is_some_and(EngineHandle::is_writable);
        let ping_expired = self.engine_handle().is_some_and(EngineHandle::has_ping_expired);
        let Some(n) = self.nsps.get_mut(nsp) else { return };
        if n.opts.retries.is_some() && !flags.from_queue && !flags.volatile {
            let qid = n.queue_seq;
            n.queue_seq += 1;
            n.queue.push_back(QueueEntry { qid, try_count: 0, pending: false, event, args, flags: Flags { from_queue: true, ..flags }, done: ack });
            self.drain_queue(nsp, false);
            return;
        }
        let mut data = vec![Data::String(event)];
        data.extend(args);
        let mut p = Packet::new(PacketType::Event, nsp, Some(Data::Array(data)));
        if let Some(ack) = ack {
            let id = n.ids;
            n.ids += 1;
            let timeout = flags.timeout.or(n.opts.ack_timeout);
            // Plain callbacks only become error-aware when a timeout applies.
            let ack = match (ack, timeout) {
                (AckKind::Plain(cb), Some(_)) => {
                    let (tx, rx) = oneshot::channel::<Result<Vec<Data>, Error>>();
                    tokio::spawn(async move {
                        if let Ok(Ok(v)) = rx.await {
                            cb(v)
                        }
                    });
                    AckKind::WithError(tx)
                }
                (a, _) => a,
            };
            n.acks.insert(id, ack);
            if let Some(t) = timeout {
                self.after(t, Cmd::AckTimeout { nsp: nsp.to_owned(), id });
            }
            p.id = Some(id);
        }
        let n = self.nsps.get_mut(nsp).unwrap();
        let connected = n.connected && !ping_expired;
        if flags.volatile && !writable {
            // discarded
        } else if connected {
            self.packet(p);
        } else {
            n.send_buffer.push(p);
        }
    }

    fn drain_queue(&mut self, nsp: &str, force: bool) {
        let Some(n) = self.nsps.get_mut(nsp) else { return };
        if !n.connected {
            return;
        }
        let Some(head) = n.queue.front_mut() else { return };
        if head.pending && !force {
            return;
        }
        head.pending = true;
        head.try_count += 1;
        let (event, args, flags, qid) = (head.event.clone(), head.args.clone(), head.flags, head.qid);
        self.socket_emit(nsp, event, args, Some(AckKind::Queue(qid)), flags);
    }

    fn on_queue_ack(&mut self, nsp: &str, qid: u64, res: Result<Vec<Data>, Error>) {
        let Some(n) = self.nsps.get_mut(nsp) else { return };
        let retries = n.opts.retries.unwrap_or(0);
        let Some(pos) = n.queue.iter().position(|e| e.qid == qid) else { return };
        let mut finished = None;
        match res {
            Err(e) => {
                if n.queue[pos].try_count > retries {
                    let entry = n.queue.remove(pos).unwrap();
                    finished = entry.done.map(|d| (d, Err(e)));
                } else {
                    n.queue[pos].pending = false;
                }
            }
            Ok(v) => {
                let entry = n.queue.remove(pos).unwrap();
                finished = entry.done.map(|d| (d, Ok(v)));
            }
        }
        if let Some((d, r)) = finished {
            self.resolve_ack(nsp, d, r);
        }
        self.drain_queue(nsp, false);
    }

    fn resolve_ack(&mut self, nsp: &str, ack: AckKind, res: Result<Vec<Data>, Error>) {
        match ack {
            AckKind::WithError(tx) => {
                let _ = tx.send(res);
            }
            AckKind::Plain(cb) => {
                if let Ok(v) = res {
                    cb(v)
                }
            }
            AckKind::Queue(qid) => self.on_queue_ack(nsp, qid, res),
        }
    }

    fn on_packet(&mut self, p: Packet) {
        let nsp = p.nsp.clone();
        let Some(n) = self.nsps.get_mut(&nsp) else { return };
        if !n.active {
            return;
        }
        match p.kind {
            PacketType::Connect => {
                let sid = p.data.as_ref().and_then(|d| d.get("sid")).and_then(Data::as_str).map(str::to_owned);
                let Some(sid) = sid else {
                    n.emit(SocketEvent::ConnectError {
                        message: "It seems you are trying to reach a Socket.IO server in v2.x with a v3.x client, but they are not compatible".into(),
                        data: None,
                    });
                    return;
                };
                let pid = p.data.as_ref().and_then(|d| d.get("pid")).and_then(Data::as_str).map(str::to_owned);
                let recovered = pid.is_some() && n.pid == pid;
                n.pid = pid;
                n.connected = true;
                n.shared.connected.store(true, Ordering::SeqCst);
                n.shared.recovered.store(recovered, Ordering::SeqCst);
                *n.shared.id.lock().unwrap() = Some(sid);
                // emitBuffered
                let received = std::mem::take(&mut n.receive_buffer);
                for (name, args, ack) in received {
                    Self::deliver(n, name, args, ack);
                }
                let sent = std::mem::take(&mut n.send_buffer);
                for pk in sent {
                    self.packet(pk);
                }
                self.drain_queue(&nsp, true);
                if let Some(n) = self.nsps.get_mut(&nsp) {
                    n.emit(SocketEvent::Connect { recovered });
                }
            }
            PacketType::Event | PacketType::BinaryEvent => {
                let Some(Data::Array(mut args)) = p.data else { return };
                if args.is_empty() {
                    return;
                }
                let name = match args.remove(0) {
                    Data::String(s) => s,
                    Data::Number(num) => num.to_string(),
                    _ => return,
                };
                let ack = p.id.map(|id| AckSender { nsp: nsp.clone(), id, sent: Arc::new(AtomicBool::new(false)), tx: self.tx.clone() });
                if n.connected {
                    Self::deliver(n, name, args, ack);
                } else {
                    n.receive_buffer.push((name, args, ack));
                }
            }
            PacketType::Ack | PacketType::BinaryAck => {
                let Some(id) = p.id else { return };
                let Some(ack) = n.acks.remove(&id) else { return };
                let args = match p.data {
                    Some(Data::Array(a)) => a,
                    _ => vec![],
                };
                self.resolve_ack(&nsp, ack, Ok(args));
            }
            PacketType::Disconnect => {
                self.socket_destroy(&nsp);
                self.socket_onclose(&nsp, "io server disconnect", None);
            }
            PacketType::ConnectError => {
                self.socket_destroy(&nsp);
                let (message, data) = match p.data {
                    Some(Data::String(s)) => (s, None),
                    Some(d) => (d.get("message").and_then(Data::as_str).unwrap_or_default().to_owned(), d.get("data").cloned()),
                    None => (String::new(), None),
                };
                if let Some(n) = self.nsps.get_mut(&nsp) {
                    n.emit(SocketEvent::ConnectError { message, data });
                }
            }
        }
    }

    /// `emitEvent`: deliver and track the recovery offset (last string arg when `pid` is set).
    fn deliver(n: &mut Nsp, name: String, args: Vec<Data>, ack: Option<AckSender>) {
        if n.pid.is_some() {
            if let Some(Data::String(off)) = args.last() {
                n.last_offset = Some(off.clone());
            }
        }
        n.emit(SocketEvent::Event { name, args, ack });
    }
}
