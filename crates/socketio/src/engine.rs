//! Engine.IO v4 client (engine.io-client 6.x semantics): websocket and HTTP long-polling
//! transports, polling -> websocket upgrade (probe), heartbeat watchdog, write buffering with
//! drain, `maxPayload` batching for polling, optional cookie jar (`withCredentials`).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::Message;

const SEPARATOR: char = '\u{1e}';

/// An Engine.IO message payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EioData {
    Text(String),
    Binary(Vec<u8>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EioType {
    Open,
    Close,
    Ping,
    Pong,
    Message,
    Upgrade,
    Noop,
}

impl EioType {
    fn digit(self) -> char {
        match self {
            EioType::Open => '0',
            EioType::Close => '1',
            EioType::Ping => '2',
            EioType::Pong => '3',
            EioType::Message => '4',
            EioType::Upgrade => '5',
            EioType::Noop => '6',
        }
    }

    fn from_char(c: char) -> Option<Self> {
        Some(match c {
            '0' => EioType::Open,
            '1' => EioType::Close,
            '2' => EioType::Ping,
            '3' => EioType::Pong,
            '4' => EioType::Message,
            '5' => EioType::Upgrade,
            '6' => EioType::Noop,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EioPacket {
    pub kind: EioType,
    pub data: Option<EioData>,
}

impl EioPacket {
    pub fn new(kind: EioType, data: Option<EioData>) -> Self {
        Self { kind, data }
    }

    /// Websocket frame (binary data travels as a raw binary frame).
    fn to_ws(&self) -> Message {
        match &self.data {
            Some(EioData::Binary(b)) => Message::binary(b.clone()),
            Some(EioData::Text(t)) => Message::text(format!("{}{t}", self.kind.digit())),
            None => Message::text(self.kind.digit().to_string()),
        }
    }

    /// Polling form (binary as `b<base64>`).
    fn to_polling(&self) -> String {
        match &self.data {
            Some(EioData::Binary(b)) => format!("b{}", base64::engine::general_purpose::STANDARD.encode(b)),
            Some(EioData::Text(t)) => format!("{}{t}", self.kind.digit()),
            None => self.kind.digit().to_string(),
        }
    }

    fn byte_len(&self) -> usize {
        match &self.data {
            Some(EioData::Text(t)) => t.len(),
            Some(EioData::Binary(b)) => b.len(),
            None => 0,
        }
    }

    pub fn decode_text(s: &str) -> Option<Self> {
        let mut chars = s.chars();
        let c = chars.next()?;
        if c == 'b' {
            let b = base64::engine::general_purpose::STANDARD.decode(chars.as_str()).ok()?;
            return Some(EioPacket::new(EioType::Message, Some(EioData::Binary(b))));
        }
        let kind = EioType::from_char(c)?;
        let rest = chars.as_str();
        Some(EioPacket::new(kind, if rest.is_empty() { None } else { Some(EioData::Text(rest.to_owned())) }))
    }
}

/// `encodePayload`.
pub fn encode_payload(packets: &[EioPacket]) -> String {
    packets.iter().map(EioPacket::to_polling).collect::<Vec<_>>().join(&SEPARATOR.to_string())
}

/// `decodePayload`: stops at the first invalid packet (reported as `None`).
pub fn decode_payload(s: &str) -> Vec<Option<EioPacket>> {
    let mut out = Vec::new();
    for part in s.split(SEPARATOR) {
        let p = EioPacket::decode_text(part);
        let bad = p.is_none();
        out.push(p);
        if bad {
            break;
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    Polling,
    Websocket,
}

impl TransportKind {
    pub fn name(self) -> &'static str {
        match self {
            TransportKind::Polling => "polling",
            TransportKind::Websocket => "websocket",
        }
    }
}

/// engine.io-client options that apply to a Rust client.
#[derive(Debug, Clone)]
pub struct EngineOptions {
    /// Origin: `http(s)://host[:port]` (ws/wss accepted). Path/query in the URL are ignored; use
    /// `path` / `query`.
    pub url: String,
    pub path: String,
    pub add_trailing_slash: bool,
    pub query: Vec<(String, String)>,
    pub extra_headers: Vec<(String, String)>,
    /// Tried in order; default `[Polling, Websocket]` like the JS client.
    pub transports: Vec<TransportKind>,
    pub upgrade: bool,
    pub remember_upgrade: bool,
    pub try_all_transports: bool,
    /// `None` = JS default (polling: on, websocket: off).
    pub timestamp_requests: Option<bool>,
    pub timestamp_param: String,
    /// Keep cookies across requests (sticky sessions), JS `withCredentials` in Node.
    pub with_credentials: bool,
    pub request_timeout: Option<Duration>,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            url: "http://localhost".into(),
            path: "/engine.io".into(),
            add_trailing_slash: true,
            query: Vec::new(),
            extra_headers: Vec::new(),
            transports: vec![TransportKind::Polling, TransportKind::Websocket],
            upgrade: true,
            remember_upgrade: false,
            try_all_transports: false,
            timestamp_requests: None,
            timestamp_param: "t".into(),
            with_credentials: false,
            request_timeout: None,
        }
    }
}

/// Server handshake (`open` packet).
#[derive(Debug, Clone, PartialEq)]
pub struct Handshake {
    pub sid: String,
    pub upgrades: Vec<String>,
    pub ping_interval: u64,
    pub ping_timeout: u64,
    pub max_payload: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EngineEvent {
    Open(Handshake),
    Message(EioData),
    /// Server ping answered (`ping` event).
    Ping,
    Upgrading(TransportKind),
    Upgrade(TransportKind),
    UpgradeError(String),
    Error(String),
    /// Terminal: `reason` is one of "forced close", "transport close", "transport error",
    /// "ping timeout", "parse error".
    Close { reason: String, description: Option<String> },
}

struct Shared {
    writable: AtomicBool,
    ping_deadline: Mutex<Option<Instant>>,
    transport: Mutex<Option<TransportKind>>,
    sid: Mutex<Option<String>>,
}

static PRIOR_WEBSOCKET_SUCCESS: AtomicBool = AtomicBool::new(false);

/// Handle to a running engine connection.
#[derive(Clone)]
pub struct EngineHandle {
    cmd: mpsc::UnboundedSender<Cmd>,
    shared: Arc<Shared>,
}

enum Cmd {
    Send(EioPacket),
    Close,
}

impl EngineHandle {
    /// Queue a message (`socket.send`). Dropped silently once closing, like the JS client.
    pub fn send(&self, data: EioData) {
        let _ = self.cmd.send(Cmd::Send(EioPacket::new(EioType::Message, Some(data))));
    }

    pub fn close(&self) {
        let _ = self.cmd.send(Cmd::Close);
    }

    /// `transport.writable` (used for volatile emits).
    pub fn is_writable(&self) -> bool {
        self.shared.writable.load(Ordering::SeqCst)
    }

    /// `_hasPingExpired()`.
    pub fn has_ping_expired(&self) -> bool {
        self.shared.ping_deadline.lock().unwrap().is_some_and(|d| Instant::now() > d)
    }

    pub fn transport(&self) -> Option<TransportKind> {
        *self.shared.transport.lock().unwrap()
    }

    pub fn id(&self) -> Option<String> {
        self.shared.sid.lock().unwrap().clone()
    }
}

/// Start connecting. Events (including the final `Close`) arrive on the receiver.
pub fn open(opts: EngineOptions) -> (EngineHandle, mpsc::UnboundedReceiver<EngineEvent>) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let shared = Arc::new(Shared {
        writable: AtomicBool::new(false),
        ping_deadline: Mutex::new(None),
        transport: Mutex::new(None),
        sid: Mutex::new(None),
    });
    let task = Task::new(opts, shared.clone(), ev_tx);
    tokio::spawn(task.run(cmd_rx));
    (EngineHandle { cmd: cmd_tx, shared }, ev_rx)
}

// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Opening,
    Open,
    Closing,
    Closed,
}

/// Events from transport sub-tasks, tagged with the transport generation.
enum TEv {
    Packets(Vec<EioPacket>),
    Drain,
    PollComplete,
    Closed(String),
    Error(String),
}

type Jar = Arc<Mutex<Vec<(String, String)>>>;

struct Ws {
    out: mpsc::UnboundedSender<Option<Vec<EioPacket>>>,
}

struct Polling {
    http: reqwest::Client,
    paused: Arc<AtomicBool>,
    polling: bool,
}

enum Active {
    Ws(Ws),
    Polling(Polling),
}

type WsStream = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct Task {
    opts: EngineOptions,
    shared: Arc<Shared>,
    ev: mpsc::UnboundedSender<EngineEvent>,
    state: State,
    transports: Vec<TransportKind>,
    active: Option<(u64, TransportKind, Active)>,
    gen: u64,
    tev_tx: mpsc::UnboundedSender<(u64, TEv)>,
    tev_rx: mpsc::UnboundedReceiver<(u64, TEv)>,
    write_buffer: VecDeque<EioPacket>,
    prev_buffer_len: usize,
    writable: bool,
    upgrading: bool,
    pending_upgrade: Option<WsStream>,
    probe_rx: Option<oneshot::Receiver<Result<WsStream, String>>>,
    hs: Option<Handshake>,
    close_after_drain: bool,
    jar: Jar,
}

impl Task {
    fn new(mut opts: EngineOptions, shared: Arc<Shared>, ev: mpsc::UnboundedSender<EngineEvent>) -> Self {
        opts.path = format!("{}{}", opts.path.trim_end_matches('/'), if opts.add_trailing_slash { "/" } else { "" });
        let (tev_tx, tev_rx) = mpsc::unbounded_channel();
        Self {
            transports: opts.transports.clone(),
            opts,
            shared,
            ev,
            state: State::Opening,
            active: None,
            gen: 0,
            tev_tx,
            tev_rx,
            write_buffer: VecDeque::new(),
            prev_buffer_len: 0,
            writable: false,
            upgrading: false,
            pending_upgrade: None,
            probe_rx: None,
            hs: None,
            close_after_drain: false,
            jar: Default::default(),
        }
    }

    fn emit(&self, e: EngineEvent) {
        let _ = self.ev.send(e);
    }

    fn set_writable(&mut self, w: bool) {
        self.writable = w;
        self.shared.writable.store(w, Ordering::SeqCst);
    }

    async fn run(mut self, mut cmd_rx: mpsc::UnboundedReceiver<Cmd>) {
        if self.transports.is_empty() {
            self.emit(EngineEvent::Error("No transports available".into()));
            self.emit(EngineEvent::Close { reason: "transport error".into(), description: Some("No transports available".into()) });
            return;
        }
        let first = if self.opts.remember_upgrade
            && PRIOR_WEBSOCKET_SUCCESS.load(Ordering::SeqCst)
            && self.transports.contains(&TransportKind::Websocket)
        {
            TransportKind::Websocket
        } else {
            self.transports[0]
        };
        self.start_transport(first).await;

        let far = || Instant::now() + Duration::from_secs(86400 * 365);
        loop {
            if self.state == State::Closed {
                break;
            }
            let deadline = self.shared.ping_deadline.lock().unwrap().unwrap_or_else(far);
            tokio::select! {
                cmd = cmd_rx.recv() => match cmd {
                    Some(Cmd::Send(p)) => self.send_packet(p),
                    Some(Cmd::Close) | None => self.close(),
                },
                Some((gen, tev)) = self.tev_rx.recv() => {
                    if self.active.as_ref().is_some_and(|(g, _, _)| *g == gen) {
                        self.on_transport_event(tev).await;
                    }
                }
                res = async { self.probe_rx.as_mut().unwrap().await }, if self.probe_rx.is_some() => {
                    self.probe_rx = None;
                    self.on_probe_result(res.unwrap_or_else(|_| Err("probe task ended".into())));
                }
                _ = tokio::time::sleep_until(deadline) => {
                    self.on_close("ping timeout", None);
                }
            }
        }
    }

    // ---- transports ----

    fn uri(&self, kind: TransportKind) -> Result<url::Url, String> {
        build_uri(&self.opts, self.shared.sid.lock().unwrap().clone(), kind)
    }

    fn cookie_header(&self) -> Option<String> {
        let jar = self.jar.lock().unwrap();
        (self.opts.with_credentials && !jar.is_empty()).then(|| jar.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; "))
    }

    async fn start_transport(&mut self, kind: TransportKind) {
        self.gen += 1;
        let gen = self.gen;
        match kind {
            TransportKind::Websocket => match connect_ws(self.uri(kind), &self.opts.extra_headers, self.cookie_header()).await {
                Ok(ws) => {
                    let active = spawn_ws(ws, gen, self.tev_tx.clone());
                    self.set_active(gen, kind, Active::Ws(active));
                }
                Err(e) => {
                    self.active = Some((gen, kind, Active::Ws(Ws { out: mpsc::unbounded_channel().0 })));
                    self.on_error(format!("websocket error: {e}")).await;
                }
            },
            TransportKind::Polling => {
                let mut b = reqwest::Client::builder();
                if let Some(t) = self.opts.request_timeout {
                    b = b.timeout(t);
                }
                let http = b.build().expect("http client");
                let paused = Arc::new(AtomicBool::new(false));
                self.set_active(gen, kind, Active::Polling(Polling { http, paused, polling: false }));
                self.poll();
            }
        }
    }

    fn set_active(&mut self, gen: u64, kind: TransportKind, a: Active) {
        self.active = Some((gen, kind, a));
        *self.shared.transport.lock().unwrap() = Some(kind);
        // websocket is writable once open; polling becomes writable after the handshake arrives.
        self.set_writable(kind == TransportKind::Websocket);
    }

    /// One long-poll GET (polling transport `_poll`).
    fn poll(&mut self) {
        let Ok(uri) = self.uri(TransportKind::Polling) else { return };
        let headers = self.opts.extra_headers.clone();
        let cookie = self.cookie_header();
        let jar = self.opts.with_credentials.then(|| self.jar.clone());
        let Some((gen, _, Active::Polling(p))) = self.active.as_mut() else { return };
        p.polling = true;
        let (gen, http, tx) = (*gen, p.http.clone(), self.tev_tx.clone());
        tokio::spawn(async move {
            let mut req = http.get(uri.as_str()).header("Accept", "*/*");
            for (k, v) in &headers {
                req = req.header(k, v);
            }
            if let Some(c) = cookie {
                req = req.header("Cookie", c);
            }
            let ev = match req.send().await {
                Ok(r) if r.status().as_u16() == 200 => {
                    store_cookies(jar.as_ref(), r.headers());
                    match r.text().await {
                        Ok(body) => {
                            let mut packets = Vec::new();
                            for p in decode_payload(&body) {
                                match p {
                                    Some(p) => packets.push(p),
                                    None => {
                                        let _ = tx.send((gen, TEv::Error("parser error".into())));
                                        return;
                                    }
                                }
                            }
                            TEv::Packets(packets)
                        }
                        Err(e) => TEv::Error(format!("xhr poll error: {e}")),
                    }
                }
                Ok(r) => TEv::Error(format!("xhr poll error: status {}", r.status().as_u16())),
                Err(e) => TEv::Error(format!("xhr poll error: {e}")),
            };
            let ok = matches!(ev, TEv::Packets(_));
            let _ = tx.send((gen, ev));
            if ok {
                let _ = tx.send((gen, TEv::PollComplete));
            }
        });
    }

    fn write_transport(&mut self, packets: Vec<EioPacket>) {
        let Some((gen, _, active)) = self.active.as_mut() else { return };
        let gen = *gen;
        match active {
            Active::Ws(ws) => {
                let _ = ws.out.send(Some(packets));
            }
            Active::Polling(p) => {
                let Ok(uri) = build_uri(&self.opts, self.shared.sid.lock().unwrap().clone(), TransportKind::Polling) else { return };
                let (http, tx) = (p.http.clone(), self.tev_tx.clone());
                let headers = self.opts.extra_headers.clone();
                let cookie = {
                    let jar = self.jar.lock().unwrap();
                    (self.opts.with_credentials && !jar.is_empty()).then(|| jar.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; "))
                };
                let jar = self.opts.with_credentials.then(|| self.jar.clone());
                let body = encode_payload(&packets);
                tokio::spawn(async move {
                    let mut req = http.post(uri.as_str()).header("Content-type", "text/plain;charset=UTF-8").body(body);
                    for (k, v) in &headers {
                        req = req.header(k, v);
                    }
                    if let Some(c) = cookie {
                        req = req.header("Cookie", c);
                    }
                    let ev = match req.send().await {
                        Ok(r) if r.status().as_u16() == 200 => {
                            store_cookies(jar.as_ref(), r.headers());
                            TEv::Drain
                        }
                        Ok(r) => TEv::Error(format!("xhr post error: status {}", r.status().as_u16())),
                        Err(e) => TEv::Error(format!("xhr post error: {e}")),
                    };
                    let _ = tx.send((gen, ev));
                });
            }
        }
        self.set_writable(false);
    }

    // ---- engine socket logic ----

    async fn on_transport_event(&mut self, tev: TEv) {
        match tev {
            TEv::Packets(packets) => {
                for p in packets {
                    if self.state == State::Closed {
                        return;
                    }
                    let polling = matches!(self.active, Some((_, TransportKind::Polling, _)));
                    if polling && p.kind == EioType::Close {
                        self.on_close("transport close", Some("transport closed by the server".into()));
                        return;
                    }
                    self.on_packet(p);
                }
            }
            TEv::PollComplete => {
                if let Some((_, _, Active::Polling(p))) = self.active.as_mut() {
                    p.polling = false;
                    if self.state == State::Open && !p.paused.load(Ordering::SeqCst) {
                        self.poll();
                    }
                }
                self.try_finish_upgrade();
            }
            TEv::Drain => self.on_drain(),
            TEv::Closed(desc) => self.on_close("transport close", Some(desc)),
            TEv::Error(e) => self.on_error(e).await,
        }
    }

    fn on_packet(&mut self, p: EioPacket) {
        if !matches!(self.state, State::Opening | State::Open | State::Closing) {
            return;
        }
        match p.kind {
            EioType::Open => {
                let Some(EioData::Text(t)) = p.data else { return };
                let Ok(v) = serde_json::from_str::<Value>(&t) else {
                    self.on_close("parse error", Some("invalid handshake".into()));
                    return;
                };
                self.on_handshake(v);
            }
            EioType::Ping => {
                self.send_packet(EioPacket::new(EioType::Pong, p.data));
                self.emit(EngineEvent::Ping);
                self.reset_ping_timeout();
            }
            EioType::Message => {
                if let Some(d) = p.data {
                    self.emit(EngineEvent::Message(d));
                }
            }
            _ => {}
        }
    }

    fn on_handshake(&mut self, v: Value) {
        let hs = Handshake {
            sid: v["sid"].as_str().unwrap_or_default().to_owned(),
            upgrades: v["upgrades"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect()).unwrap_or_default(),
            ping_interval: v["pingInterval"].as_u64().unwrap_or(25_000),
            ping_timeout: v["pingTimeout"].as_u64().unwrap_or(20_000),
            max_payload: v["maxPayload"].as_u64().unwrap_or(0),
        };
        *self.shared.sid.lock().unwrap() = Some(hs.sid.clone());
        self.hs = Some(hs.clone());
        // onOpen
        self.state = State::Open;
        let kind = self.active.as_ref().map(|(_, k, _)| *k);
        PRIOR_WEBSOCKET_SUCCESS.store(kind == Some(TransportKind::Websocket), Ordering::SeqCst);
        if kind == Some(TransportKind::Polling) {
            self.set_writable(true);
        }
        self.emit(EngineEvent::Open(hs.clone()));
        self.flush();
        if self.state == State::Closed {
            return;
        }
        self.reset_ping_timeout();
        // probe upgrades
        if self.opts.upgrade && kind == Some(TransportKind::Polling) && hs.upgrades.iter().any(|u| u == "websocket") && self.transports.contains(&TransportKind::Websocket) {
            self.probe();
        }
    }

    fn reset_ping_timeout(&mut self) {
        if let Some(hs) = &self.hs {
            *self.shared.ping_deadline.lock().unwrap() = Some(Instant::now() + Duration::from_millis(hs.ping_interval + hs.ping_timeout));
        }
    }

    fn send_packet(&mut self, p: EioPacket) {
        if matches!(self.state, State::Closing | State::Closed) {
            return;
        }
        self.write_buffer.push_back(p);
        self.flush();
    }

    fn flush(&mut self) {
        if self.state != State::Closed && self.writable && !self.upgrading && !self.write_buffer.is_empty() && self.active.is_some() {
            let packets = self.writable_packets();
            self.prev_buffer_len = packets.len();
            self.write_transport(packets);
        }
    }

    /// `_getWritablePackets`: respect maxPayload for polling batches.
    fn writable_packets(&self) -> Vec<EioPacket> {
        let max = self.hs.as_ref().map(|h| h.max_payload).unwrap_or(0) as usize;
        let polling = matches!(self.active, Some((_, TransportKind::Polling, _)));
        if max == 0 || !polling || self.write_buffer.len() <= 1 {
            return self.write_buffer.iter().cloned().collect();
        }
        let mut size = 1;
        for (i, p) in self.write_buffer.iter().enumerate() {
            size += p.byte_len();
            if i > 0 && size > max {
                return self.write_buffer.iter().take(i).cloned().collect();
            }
            size += 2;
        }
        self.write_buffer.iter().cloned().collect()
    }

    fn on_drain(&mut self) {
        self.write_buffer.drain(..self.prev_buffer_len.min(self.write_buffer.len()));
        self.prev_buffer_len = 0;
        self.set_writable(true);
        // A paused polling transport completes the upgrade on drain even if more writes are
        // buffered (JS `pause()` waits for "drain", then the buffer flushes on the new transport).
        // Without this, buffered writes during an upgrade stalled polling forever -> ping timeout.
        if self.pending_upgrade.is_some() {
            self.try_finish_upgrade();
            return;
        }
        if self.write_buffer.is_empty() {
            if self.close_after_drain && !self.upgrading {
                self.do_close();
            }
        } else {
            self.flush();
        }
    }

    fn probe(&mut self) {
        let Ok(uri) = self.uri(TransportKind::Websocket) else { return };
        let headers = self.opts.extra_headers.clone();
        let cookie = self.cookie_header();
        let (tx, rx) = oneshot::channel();
        self.probe_rx = Some(rx);
        PRIOR_WEBSOCKET_SUCCESS.store(false, Ordering::SeqCst);
        tokio::spawn(async move {
            let res = async {
                let mut ws = connect_ws(Ok(uri), &headers, cookie).await?;
                ws.send(Message::text("2probe")).await.map_err(|e| e.to_string())?;
                loop {
                    match ws.next().await {
                        Some(Ok(Message::Text(t))) => {
                            return if t.as_str() == "3probe" { Ok(ws) } else { Err("probe error".to_string()) };
                        }
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                        Some(Ok(_)) => return Err("probe error".into()),
                        Some(Err(e)) => return Err(e.to_string()),
                        None => return Err("transport closed".into()),
                    }
                }
            }
            .await;
            let _ = tx.send(res);
        });
    }

    fn on_probe_result(&mut self, res: Result<WsStream, String>) {
        match res {
            Err(e) => self.emit(EngineEvent::UpgradeError(format!("probe error: {e}"))),
            Ok(ws) => {
                if self.state != State::Open {
                    return;
                }
                self.upgrading = true;
                self.emit(EngineEvent::Upgrading(TransportKind::Websocket));
                PRIOR_WEBSOCKET_SUCCESS.store(true, Ordering::SeqCst);
                if let Some((_, _, Active::Polling(p))) = self.active.as_mut() {
                    p.paused.store(true, Ordering::SeqCst);
                }
                self.pending_upgrade = Some(ws);
                self.try_finish_upgrade();
            }
        }
    }

    /// Polling `pause()` completes once no GET is in flight and writes have drained.
    fn try_finish_upgrade(&mut self) {
        if self.pending_upgrade.is_none() {
            return;
        }
        let idle = match &self.active {
            Some((_, _, Active::Polling(p))) => !p.polling && self.writable,
            _ => true,
        };
        if !idle || self.state == State::Closed {
            return;
        }
        let ws = self.pending_upgrade.take().unwrap();
        self.gen += 1;
        let gen = self.gen;
        let active = spawn_ws(ws, gen, self.tev_tx.clone());
        let _ = active.out.send(Some(vec![EioPacket::new(EioType::Upgrade, None)]));
        // The upgrade packet's own drain must not consume write_buffer entries.
        self.set_active(gen, TransportKind::Websocket, Active::Ws(active));
        self.prev_buffer_len = 0;
        self.set_writable(false);
        self.upgrading = false;
        self.emit(EngineEvent::Upgrade(TransportKind::Websocket));
    }

    async fn on_error(&mut self, e: String) {
        PRIOR_WEBSOCKET_SUCCESS.store(false, Ordering::SeqCst);
        if self.opts.try_all_transports && self.transports.len() > 1 && self.state == State::Opening {
            self.transports.remove(0);
            let next = self.transports[0];
            Box::pin(self.start_transport(next)).await;
            return;
        }
        self.emit(EngineEvent::Error(e.clone()));
        self.on_close("transport error", Some(e));
    }

    fn close(&mut self) {
        if matches!(self.state, State::Opening | State::Open) {
            self.state = State::Closing;
            if !self.write_buffer.is_empty() || self.upgrading {
                self.close_after_drain = true;
                if self.upgrading {
                    // Let the pending upgrade settle first; then close.
                    self.try_finish_upgrade();
                }
                if self.write_buffer.is_empty() {
                    self.do_close();
                }
            } else {
                self.do_close();
            }
        }
    }

    fn do_close(&mut self) {
        // Polling sends a close packet; websocket just closes.
        if let Some((_, TransportKind::Polling, _)) = self.active {
            if self.hs.is_some() {
                self.write_transport(vec![EioPacket::new(EioType::Close, None)]);
            }
        }
        self.on_close("forced close", None);
    }

    fn on_close(&mut self, reason: &str, description: Option<String>) {
        if !matches!(self.state, State::Opening | State::Open | State::Closing) {
            return;
        }
        if let Some((_, _, Active::Ws(ws))) = self.active.as_ref() {
            let _ = ws.out.send(None);
        }
        if let Some((_, _, Active::Polling(p))) = self.active.as_ref() {
            p.paused.store(true, Ordering::SeqCst);
        }
        self.active = None;
        self.state = State::Closed;
        *self.shared.sid.lock().unwrap() = None;
        *self.shared.ping_deadline.lock().unwrap() = None;
        self.set_writable(false);
        self.write_buffer.clear();
        self.prev_buffer_len = 0;
        self.emit(EngineEvent::Close { reason: reason.to_owned(), description });
    }
}

fn build_uri(opts: &EngineOptions, sid: Option<String>, kind: TransportKind) -> Result<url::Url, String> {
    let mut u = url::Url::parse(&opts.url).map_err(|e| e.to_string())?;
    let secure = matches!(u.scheme(), "https" | "wss");
    let scheme = match (kind, secure) {
        (TransportKind::Polling, false) => "http",
        (TransportKind::Polling, true) => "https",
        (TransportKind::Websocket, false) => "ws",
        (TransportKind::Websocket, true) => "wss",
    };
    u.set_scheme(scheme).map_err(|_| "bad scheme".to_string())?;
    u.set_path(&opts.path);
    let mut q: Vec<(String, String)> = opts.query.clone();
    q.push(("EIO".into(), "4".into()));
    q.push(("transport".into(), kind.name().into()));
    if let Some(sid) = sid {
        q.push(("sid".into(), sid));
    }
    if opts.timestamp_requests.unwrap_or(kind == TransportKind::Polling) {
        q.push((opts.timestamp_param.clone(), random_string()));
    }
    let qs = q.iter().map(|(k, v)| format!("{}={}", encode_uri_component(k), encode_uri_component(v))).collect::<Vec<_>>().join("&");
    u.set_query(Some(&qs));
    Ok(u)
}

async fn connect_ws(uri: Result<url::Url, String>, headers: &[(String, String)], cookie: Option<String>) -> Result<WsStream, String> {
    let uri = uri?;
    let mut req = uri.as_str().into_client_request().map_err(|e| e.to_string())?;
    for (k, v) in headers {
        let name: HeaderName = k.parse().map_err(|_| format!("bad header {k}"))?;
        req.headers_mut().insert(name, HeaderValue::from_str(v).map_err(|_| format!("bad header value for {k}"))?);
    }
    if let Some(c) = cookie {
        req.headers_mut().insert("cookie", HeaderValue::from_str(&c).map_err(|e| e.to_string())?);
    }
    let (ws, _) = tokio_tungstenite::connect_async(req).await.map_err(|e| e.to_string())?;
    Ok(ws)
}

fn spawn_ws(ws: WsStream, gen: u64, tx: mpsc::UnboundedSender<(u64, TEv)>) -> Ws {
    let (mut sink, mut stream) = ws.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Option<Vec<EioPacket>>>();
    let txw = tx.clone();
    tokio::spawn(async move {
        while let Some(batch) = out_rx.recv().await {
            let Some(batch) = batch else {
                let _ = sink.close().await;
                return;
            };
            for p in batch {
                if let Err(e) = sink.send(p.to_ws()).await {
                    let _ = txw.send((gen, TEv::Error(format!("websocket error: {e}"))));
                    return;
                }
            }
            let _ = txw.send((gen, TEv::Drain));
        }
    });
    tokio::spawn(async move {
        loop {
            let ev = match stream.next().await {
                Some(Ok(Message::Text(t))) => match EioPacket::decode_text(t.as_str()) {
                    Some(p) => TEv::Packets(vec![p]),
                    None => TEv::Error("parser error".into()),
                },
                Some(Ok(Message::Binary(b))) => TEv::Packets(vec![EioPacket::new(EioType::Message, Some(EioData::Binary(b.to_vec())))]),
                Some(Ok(Message::Close(_))) | None => {
                    let _ = tx.send((gen, TEv::Closed("websocket connection closed".into())));
                    return;
                }
                Some(Ok(_)) => continue,
                Some(Err(e)) => {
                    let _ = tx.send((gen, TEv::Error(format!("websocket error: {e}"))));
                    return;
                }
            };
            if tx.send((gen, ev)).is_err() {
                return;
            }
        }
    });
    Ws { out: out_tx }
}

fn store_cookies(jar: Option<&Jar>, headers: &reqwest::header::HeaderMap) {
    let Some(jar) = jar else { return };
    let mut jar = jar.lock().unwrap();
    for v in headers.get_all("set-cookie") {
        let Ok(v) = v.to_str() else { continue };
        let Some((name, value)) = v.split(';').next().and_then(|kv| kv.split_once('=')) else { continue };
        let (name, value) = (name.trim().to_owned(), value.trim().to_owned());
        jar.retain(|(k, _)| k != &name);
        if !value.is_empty() {
            jar.push((name, value));
        }
    }
}

/// JS `encodeURIComponent`.
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// engine.io-client `randomString()`: base64-ish timestamp + counter, only needs uniqueness.
fn random_string() -> String {
    use rand::Rng;
    let n: u64 = rand::thread_rng().gen();
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis();
    format!("{}{}", base36(ms as u64), base36(n % 1_000_000))
}

fn base36(mut n: u64) -> String {
    if n == 0 {
        return "0".into();
    }
    let mut s = Vec::new();
    while n > 0 {
        s.push(char::from_digit((n % 36) as u32, 36).unwrap());
        n /= 36;
    }
    s.iter().rev().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_codec() {
        let packets = vec![
            EioPacket::new(EioType::Message, Some(EioData::Text("2[\"a\"]".into()))),
            EioPacket::new(EioType::Message, Some(EioData::Binary(vec![1, 2, 3]))),
            EioPacket::new(EioType::Ping, None),
        ];
        let s = encode_payload(&packets);
        assert_eq!(s, "42[\"a\"]\u{1e}bAQID\u{1e}2");
        assert_eq!(decode_payload(&s), packets.into_iter().map(Some).collect::<Vec<_>>());
        assert_eq!(decode_payload("4x\u{1e}zz\u{1e}2").len(), 2, "stops after the first bad packet");
    }

    #[test]
    fn uri_component() {
        assert_eq!(encode_uri_component("a b/c?d=é"), "a%20b%2Fc%3Fd%3D%C3%A9");
    }
}
