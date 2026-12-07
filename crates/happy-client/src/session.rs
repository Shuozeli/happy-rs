//! `api/apiSession.ts`: one coding session's sync client.
//!
//! Websocket-only Socket.IO (`/v1/updates`, session-scoped auth, no built-in reconnection) with
//! the TS "smart reconnect" loop; encrypted RPC; serialized compare-and-swap updates of metadata
//! and agent state with backoff; v3 message outbox (localId dedupe, newest-50-first batches) and
//! catch-up fetch by seq; inbound routing of user messages / file events; archive signal;
//! keepalive, session-end, usage reports, attachments, flush.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use happy_protocol::api::*;
use happy_protocol::crypto::{self, EncryptionKey, Variant};
use happy_protocol::messages::{Inbound, InboundFile, LegacyEvent, MessageContent, UpdateBody, UpdateContainer, UserMessage};
use happy_protocol::session::{create_envelope, EnvelopeOptions, SessionEnvelope, SessionEvent, SessionRole};
use happy_protocol::state::{AgentState, Metadata};
use happy_protocol::{b64, EncryptionKey as Key};
use serde_json::{json, Value};
use socketio::{Auth, Data, Manager, ManagerOptions, Socket, SocketEvent, SocketOptions, TransportKind};
use tokio::sync::mpsc;

use crate::api::{check, json as parse, ApiClient, ApiError, Session};
use crate::pricing;
use crate::rpc::RpcRegistry;
use crate::sync::{backoff, InvalidateSync};

/// What the session client surfaces to the agent runtime.
#[derive(Debug, Clone)]
pub enum SessionClientEvent {
    UserMessage(UserMessage),
    File(InboundFile),
    /// Any other decrypted body or unknown update body.
    Message(Value),
    /// Metadata `lifecycleState` became archiveRequested/archived (not suppressed).
    Archived,
    Connected,
    Disconnected(String),
}

struct State {
    metadata: Metadata,
    metadata_version: u64,
    agent_state: Option<AgentState>,
    agent_state_version: u64,
    last_seq: u64,
    outbox: Vec<OutgoingMessage>,
    ignore_archive: bool,
    skip_initial: bool,
    blob_key: Option<[u8; 32]>,
}

struct Inner {
    api: ApiClient,
    id: String,
    key: EncryptionKey,
    state: Mutex<State>,
    manager: Manager,
    socket: Socket,
    rpc: RpcRegistry,
    events: mpsc::UnboundedSender<SessionClientEvent>,
    send_sync: OnceLock<InvalidateSync>,
    receive_sync: OnceLock<InvalidateSync>,
    metadata_lock: tokio::sync::Mutex<()>,
    state_lock: tokio::sync::Mutex<()>,
    reconnecting: Mutex<Option<tokio::task::JoinHandle<()>>>,
    closed: std::sync::atomic::AtomicBool,
}

/// Cheap to clone handle.
#[derive(Clone)]
pub struct SessionClient {
    inner: Arc<Inner>,
}

pub const MAX_OUTBOX_BATCH: usize = 50;

impl SessionClient {
    /// Connect the session socket. Inbound events arrive on the returned receiver (buffered until
    /// read, like the TS pending queues).
    pub fn connect(api: ApiClient, session: Session) -> (Self, mpsc::UnboundedReceiver<SessionClientEvent>) {
        let mut mo = ManagerOptions::default();
        mo.engine.path = "/v1/updates".into();
        mo.engine.transports = vec![TransportKind::Websocket];
        mo.engine.with_credentials = true;
        mo.reconnection = false;
        mo.auto_connect = false;
        let manager = Manager::new(&api.cfg.server_url, mo);
        let socket = manager.socket(
            "/",
            SocketOptions {
                auth: Auth::Static(json!({
                    "token": api.creds.token,
                    "clientType": "session-scoped",
                    "sessionId": session.id,
                    "happyClient": api.cfg.client_header("cli-coding-session"),
                })),
                ..Default::default()
            },
        );
        let (tx, rx) = mpsc::unbounded_channel();
        let inner = Arc::new(Inner {
            rpc: RpcRegistry::new(&session.id, session.key.clone()),
            id: session.id.clone(),
            key: session.key.clone(),
            state: Mutex::new(State {
                metadata: session.metadata,
                metadata_version: session.metadata_version,
                agent_state: session.agent_state,
                agent_state_version: session.agent_state_version,
                last_seq: 0,
                outbox: Vec::new(),
                ignore_archive: false,
                skip_initial: false,
                blob_key: None,
            }),
            api,
            manager,
            socket: socket.clone(),
            events: tx,
            send_sync: OnceLock::new(),
            receive_sync: OnceLock::new(),
            metadata_lock: Default::default(),
            state_lock: Default::default(),
            reconnecting: Mutex::new(None),
            closed: Default::default(),
        });
        let weak = Arc::downgrade(&inner);
        let _ = inner.send_sync.set(InvalidateSync::new(move || {
            let w = weak.clone();
            async move {
                match w.upgrade() {
                    Some(i) => SessionClient { inner: i }.flush_outbox().await,
                    None => Ok(()),
                }
            }
        }));
        let weak = Arc::downgrade(&inner);
        let _ = inner.receive_sync.set(InvalidateSync::new(move || {
            let w = weak.clone();
            async move {
                match w.upgrade() {
                    Some(i) => SessionClient { inner: i }.fetch_messages().await,
                    None => Ok(()),
                }
            }
        }));
        let me = SessionClient { inner };
        let events = socket.take_events().expect("fresh socket");
        tokio::spawn(me.clone().socket_loop(events));
        socket.connect();
        (me, rx)
    }

    pub fn id(&self) -> &str {
        &self.inner.id
    }

    pub fn key(&self) -> &EncryptionKey {
        &self.inner.key
    }

    pub fn rpc(&self) -> &RpcRegistry {
        &self.inner.rpc
    }

    pub fn socket(&self) -> &Socket {
        &self.inner.socket
    }

    pub fn is_connected(&self) -> bool {
        self.inner.socket.connected()
    }

    pub fn metadata(&self) -> Metadata {
        self.inner.state.lock().unwrap().metadata.clone()
    }

    pub fn agent_state(&self) -> Option<AgentState> {
        self.inner.state.lock().unwrap().agent_state.clone()
    }

    pub fn versions(&self) -> (u64, u64, u64) {
        let s = self.inner.state.lock().unwrap();
        (s.last_seq, s.metadata_version, s.agent_state_version)
    }

    /// Reconnect-in-place (`HAPPY_RECONNECT_*`): start from a known seq.
    pub fn set_last_seq(&self, seq: u64) {
        self.inner.state.lock().unwrap().last_seq = seq;
    }

    /// `suppressNextArchiveSignal()`
    pub fn suppress_next_archive_signal(&self) {
        self.inner.state.lock().unwrap().ignore_archive = true;
    }

    /// `skipExistingMessages()`: the next catch-up only advances `lastSeq`.
    pub fn skip_existing_messages(&self) {
        self.inner.state.lock().unwrap().skip_initial = true;
    }

    // ---------------- socket ----------------

    async fn socket_loop(self, mut events: mpsc::UnboundedReceiver<SocketEvent>) {
        while let Some(e) = events.recv().await {
            match e {
                SocketEvent::Connect { .. } => {
                    if let Some(h) = self.inner.reconnecting.lock().unwrap().take() {
                        h.abort();
                    }
                    self.inner.rpc.on_connect(&self.inner.socket);
                    self.inner.receive_sync.get().unwrap().invalidate();
                    let _ = self.inner.events.send(SessionClientEvent::Connected);
                }
                SocketEvent::Disconnect { reason, .. } => {
                    self.inner.rpc.on_disconnect();
                    let _ = self.inner.events.send(SessionClientEvent::Disconnected(reason));
                    self.start_smart_reconnect();
                }
                SocketEvent::ConnectError { message, .. } => {
                    self.inner.rpc.on_disconnect();
                    let _ = self.inner.events.send(SessionClientEvent::Disconnected(message));
                    self.start_smart_reconnect();
                }
                SocketEvent::Event { name, args, ack } => match name.as_str() {
                    "rpc-request" => self.inner.rpc.spawn_request(args, ack),
                    "update" => {
                        if let Some(v) = args.first().and_then(Data::to_json) {
                            self.on_update(v);
                        }
                    }
                    _ => {}
                },
            }
        }
    }

    fn start_smart_reconnect(&self) {
        if self.inner.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let mut slot = self.inner.reconnecting.lock().unwrap();
        if slot.as_ref().is_some_and(|h| !h.is_finished()) {
            return;
        }
        let socket = self.inner.socket.clone();
        *slot = Some(tokio::spawn(async move {
            if crate::net::should_reconnect() {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if !socket.connected() {
                    socket.connect();
                }
            }
            let mut tick = tokio::time::interval(Duration::from_secs(3));
            tick.tick().await;
            loop {
                tick.tick().await;
                if socket.connected() {
                    return;
                }
                if crate::net::should_reconnect() {
                    socket.connect();
                }
            }
        }));
    }

    fn on_update(&self, v: Value) {
        let Ok(c) = serde_json::from_value::<UpdateContainer>(v) else { return };
        match c.typed_body() {
            Some(UpdateBody::NewMessage { message, .. }) => {
                let expected = self.inner.state.lock().unwrap().last_seq + 1;
                if message.seq != expected {
                    self.inner.receive_sync.get().unwrap().invalidate();
                    return;
                }
                let body = self.inner.key.decrypt_b64::<Value>(&message.content.c).unwrap_or(Value::Null);
                self.route(body);
                self.inner.state.lock().unwrap().last_seq = message.seq;
            }
            Some(UpdateBody::UpdateSession { metadata, agent_state, .. }) => {
                let mut archived = false;
                {
                    let mut s = self.inner.state.lock().unwrap();
                    if let Some(m) = metadata.filter(|m| m.version > s.metadata_version) {
                        if let Some(md) = self.inner.key.decrypt_b64::<Metadata>(&m.value) {
                            s.metadata = md;
                        }
                        s.metadata_version = m.version;
                        if s.metadata.is_archive_signal() {
                            if s.ignore_archive {
                                s.ignore_archive = false;
                            } else {
                                archived = true;
                            }
                        }
                    }
                    if let Some(a) = agent_state.filter(|a| a.version > s.agent_state_version) {
                        s.agent_state = a.value.as_deref().and_then(|c| self.inner.key.decrypt_b64(c));
                        s.agent_state_version = a.version;
                    }
                }
                if archived {
                    let _ = self.inner.events.send(SessionClientEvent::Archived);
                }
            }
            Some(UpdateBody::UpdateMachine { .. }) => {}
            None => {
                let _ = self.inner.events.send(SessionClientEvent::Message(c.body));
            }
        }
    }

    fn route(&self, body: Value) {
        let ev = match Inbound::classify(body) {
            Inbound::User(u) => SessionClientEvent::UserMessage(u),
            Inbound::File(f) => SessionClientEvent::File(f),
            Inbound::Other(v) => SessionClientEvent::Message(v),
        };
        let _ = self.inner.events.send(ev);
    }

    // ---------------- messages ----------------

    async fn fetch_messages(&self) -> Result<(), String> {
        let skip = std::mem::take(&mut self.inner.state.lock().unwrap().skip_initial);
        let mut after = self.inner.state.lock().unwrap().last_seq;
        loop {
            let api = &self.inner.api;
            let url = api.url(&format!("/v3/sessions/{}/messages", socketio::engine::encode_uri_component(&self.inner.id)));
            let r = check(api.authed(api.http.get(url), "cli-coding-session").query(&[("after_seq", after.to_string()), ("limit", "100".into())]).timeout(Duration::from_secs(60)).send().await)
                .await
                .map_err(|e| e.to_string())?;
            let page: GetMessagesResponse = parse(r).await.map_err(|e| e.to_string())?;
            let mut max = after;
            for m in &page.messages {
                max = max.max(m.seq);
                if skip {
                    continue;
                }
                if let Some(body) = self.inner.key.decrypt_b64::<Value>(&m.content.c) {
                    self.route(body);
                }
            }
            {
                let mut s = self.inner.state.lock().unwrap();
                s.last_seq = s.last_seq.max(max);
            }
            if page.has_more && max == after {
                break; // pagination stalled
            }
            after = max;
            if !page.has_more {
                break;
            }
        }
        Ok(())
    }

    async fn flush_outbox(&self) -> Result<(), String> {
        loop {
            let batch: Vec<OutgoingMessage> = {
                let s = self.inner.state.lock().unwrap();
                if s.outbox.is_empty() {
                    return Ok(());
                }
                let n = s.outbox.len().min(MAX_OUTBOX_BATCH);
                s.outbox[s.outbox.len() - n..].to_vec()
            };
            let api = &self.inner.api;
            let url = api.url(&format!("/v3/sessions/{}/messages", socketio::engine::encode_uri_component(&self.inner.id)));
            let r = check(api.authed(api.http.post(url), "cli-coding-session").timeout(Duration::from_secs(60)).json(&PostMessagesRequest { messages: batch.clone() }).send().await)
                .await
                .map_err(|e| e.to_string())?;
            let resp: PostMessagesResponse = parse(r).await.map_err(|e| e.to_string())?;
            let mut s = self.inner.state.lock().unwrap();
            s.last_seq = resp.messages.iter().map(|m| m.seq).fold(s.last_seq, u64::max);
            let sent: std::collections::HashSet<&str> = batch.iter().map(|m| m.local_id.as_str()).collect();
            s.outbox.retain(|m| !sent.contains(m.local_id.as_str()));
        }
    }

    /// Encrypt and queue any message body.
    pub fn enqueue(&self, content: &impl serde::Serialize, invalidate: bool) {
        let c = self.inner.key.encrypt_b64(content);
        self.inner.state.lock().unwrap().outbox.push(OutgoingMessage { content: c, local_id: uuid::Uuid::new_v4().to_string() });
        if invalidate {
            self.inner.send_sync.get().unwrap().invalidate();
        }
    }

    pub fn pending_outbox(&self) -> usize {
        self.inner.state.lock().unwrap().outbox.len()
    }

    /// `role: session` envelopes with `meta.sentFrom = 'cli'`; one send at the end.
    pub fn send_envelopes(&self, envelopes: Vec<SessionEnvelope>) {
        let n = envelopes.len();
        for (i, e) in envelopes.into_iter().enumerate() {
            self.enqueue(&MessageContent::cli_envelope(e), i + 1 == n);
        }
    }

    pub fn send_envelope(&self, envelope: SessionEnvelope) {
        self.send_envelopes(vec![envelope]);
    }

    /// Legacy `{role:'agent', content:{id, type:'event', data}}`.
    pub fn send_session_event(&self, event: LegacyEvent) {
        self.enqueue(&MessageContent::legacy_event(event), true);
    }

    /// `sendCodexMessage`: `{role:'agent', content:{type:'codex', data}, meta:{sentFrom:'cli'}}`.
    pub fn send_codex_message(&self, data: Value) {
        self.enqueue(&json!({"role": "agent", "content": {"type": "codex", "data": data}, "meta": {"sentFrom": "cli"}}), true);
    }

    /// `sendAgentMessage(provider, body)`: ACP-style agent output.
    pub fn send_agent_message(&self, provider: &str, data: Value) {
        self.enqueue(&json!({"role": "agent", "content": {"type": "acp", "provider": provider, "data": data}, "meta": {"sentFrom": "cli"}}), true);
    }

    // ---------------- socket emits ----------------

    pub fn keep_alive(&self, thinking: bool, mode: &str) {
        let p = SessionAlive { sid: self.inner.id.clone(), time: happy_protocol::session::now_ms(), thinking, mode: Some(mode.into()) };
        let _ = self.inner.socket.volatile().emit("session-alive", vec![serde_json::to_value(p).unwrap().into()]);
    }

    pub fn send_session_death(&self) {
        let p = SessionEnd { sid: self.inner.id.clone(), time: happy_protocol::session::now_ms() };
        let _ = self.inner.socket.emit("session-end", vec![serde_json::to_value(p).unwrap().into()]);
    }

    /// `sendUsageData(usage, model)`.
    pub fn send_usage(&self, input: u64, output: u64, cache_creation: u64, cache_read: u64, model: Option<&str>) {
        let cost = pricing::calculate_cost(input, output, cache_creation, cache_read, model);
        let report = json!({
            "key": "claude-session",
            "sessionId": self.inner.id,
            "tokens": {"total": input + output + cache_creation + cache_read, "input": input, "output": output, "cache_creation": cache_creation, "cache_read": cache_read},
            "cost": {"total": cost.total, "input": cost.input, "output": cost.output},
        });
        let _ = self.inner.socket.emit("usage-report", vec![report.into()]);
    }

    // ---------------- CAS updates ----------------

    /// `updateMetadata(handler)`: serialized; on version mismatch adopts the server copy and
    /// retries with backoff. Returns once stored (or the server answered `error`).
    pub async fn update_metadata(&self, f: impl Fn(Metadata) -> Metadata + Send + Sync) {
        let _g = self.inner.metadata_lock.lock().await;
        backoff(|| async {
            let (current, version) = {
                let s = self.inner.state.lock().unwrap();
                (s.metadata.clone(), s.metadata_version)
            };
            let req = UpdateMetadataRequest { sid: self.inner.id.clone(), expected_version: version, metadata: self.inner.key.encrypt_b64(&f(current)) };
            let ack = self.cas("update-metadata", serde_json::to_value(req).unwrap()).await?;
            let mut s = self.inner.state.lock().unwrap();
            match ack.outcome("metadata") {
                CasOutcome::Success { version, value } => {
                    if let Some(md) = value.as_deref().and_then(|v| self.inner.key.decrypt_b64(v)) {
                        s.metadata = md;
                    }
                    s.metadata_version = version;
                    Ok(())
                }
                CasOutcome::VersionMismatch { version, value } => {
                    if version > s.metadata_version {
                        s.metadata_version = version;
                        if let Some(md) = value.as_deref().and_then(|v| self.inner.key.decrypt_b64(v)) {
                            s.metadata = md;
                        }
                    }
                    Err("Metadata version mismatch".to_string())
                }
                CasOutcome::Error => Ok(()),
            }
        })
        .await
    }

    /// `updateAgentState(handler)`: same protocol; `null` state is allowed.
    pub async fn update_agent_state(&self, f: impl Fn(AgentState) -> AgentState + Send + Sync) {
        let _g = self.inner.state_lock.lock().await;
        backoff(|| async {
            let (current, version) = {
                let s = self.inner.state.lock().unwrap();
                (s.agent_state.clone().unwrap_or_default(), s.agent_state_version)
            };
            let req = UpdateStateRequest { sid: self.inner.id.clone(), expected_version: version, agent_state: Some(self.inner.key.encrypt_b64(&f(current))) };
            let ack = self.cas("update-state", serde_json::to_value(req).unwrap()).await?;
            let mut s = self.inner.state.lock().unwrap();
            match ack.outcome("agentState") {
                CasOutcome::Success { version, value } => {
                    s.agent_state = value.as_deref().and_then(|v| self.inner.key.decrypt_b64(v));
                    s.agent_state_version = version;
                    Ok(())
                }
                CasOutcome::VersionMismatch { version, value } => {
                    if version > s.agent_state_version {
                        s.agent_state_version = version;
                        s.agent_state = value.as_deref().and_then(|v| self.inner.key.decrypt_b64(v));
                    }
                    Err("Agent state version mismatch".to_string())
                }
                CasOutcome::Error => Ok(()),
            }
        })
        .await
    }

    async fn cas(&self, event: &str, payload: Value) -> Result<CasAck, String> {
        let r = self.inner.socket.emit_with_ack(event, vec![payload.into()]).await.map_err(|e| e.to_string())?;
        let v = r.first().and_then(Data::to_json).ok_or("empty ack")?;
        serde_json::from_value(v).map_err(|e| e.to_string())
    }

    // ---------------- attachments ----------------

    pub fn blob_key(&self) -> [u8; 32] {
        let mut s = self.inner.state.lock().unwrap();
        *s.blob_key.get_or_insert_with(|| crypto::blob_key(&self.inner.key))
    }

    /// Encrypt, upload (PUT, or multipart POST with form fields) and return the `file` envelope
    /// (`uploadLocalImageAttachmentEnvelope`).
    pub async fn upload_attachment(&self, name: &str, mime_type: &str, data: &[u8], opts: EnvelopeOptions) -> Result<SessionEnvelope, ApiError> {
        let encrypted = crypto::secretbox_seal(&self.blob_key(), data);
        let api = &self.inner.api;
        let url = api.url(&format!("/v1/sessions/{}/attachments/request-upload", socketio::engine::encode_uri_component(&self.inner.id)));
        let r = check(api.authed(api.http.post(url), "cli-coding-session").timeout(Duration::from_secs(30)).json(&AttachmentUploadRequest { filename: name.into(), size: encrypted.len() as u64 }).send().await).await?;
        let up: AttachmentUploadResult = parse(r).await?;
        match up.method.as_deref().unwrap_or("PUT") {
            "POST" => {
                let boundary = format!("----happy-cli-{}", uuid::Uuid::new_v4());
                let esc = |s: &str| s.replace(['\r', '\n'], "").replace('"', "%22");
                let mut body = Vec::new();
                for (k, v) in up.form_fields.iter().flatten() {
                    body.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{}\r\n", esc(k), v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string())).as_bytes());
                }
                body.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"blob\"\r\nContent-Type: application/octet-stream\r\n\r\n").as_bytes());
                body.extend(&encrypted);
                body.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
                check(api.http.post(&up.upload_url).header("Content-Type", format!("multipart/form-data; boundary={boundary}")).timeout(Duration::from_secs(60)).body(body).send().await).await?;
            }
            "PUT" => {
                let mut rb = api.http.put(&up.upload_url).header("Content-Type", "application/octet-stream").timeout(Duration::from_secs(60)).body(encrypted);
                if up.upload_url.starts_with(&api.cfg.server_url) {
                    rb = rb.bearer_auth(&api.creds.token);
                }
                check(rb.send().await).await?;
            }
            m => return Err(ApiError::Invalid(format!("request-upload returned method {m}"))),
        }
        create_envelope(
            SessionRole::User,
            SessionEvent::File { reference: up.reference, name: name.into(), size: data.len() as u64, mime_type: Some(mime_type.into()), image: None },
            opts,
        )
        .map_err(|e| ApiError::Invalid(e.0))
    }

    /// `downloadAndDecryptAttachment(ref)`.
    pub async fn download_attachment(&self, reference: &str) -> Result<Option<Vec<u8>>, ApiError> {
        let api = &self.inner.api;
        let r = check(
            api.http
                .post(api.url(&format!("/v1/sessions/{}/attachments/request-download", self.inner.id)))
                .bearer_auth(&api.creds.token)
                .timeout(Duration::from_secs(30))
                .json(&AttachmentDownloadRequest { reference: reference.into() })
                .send()
                .await,
        )
        .await?;
        let d: AttachmentDownloadResponse = parse(r).await?;
        let mut rb = api.http.get(&d.download_url).timeout(Duration::from_secs(60));
        if d.download_url.starts_with(&api.cfg.server_url) {
            rb = rb.bearer_auth(&api.creds.token);
        }
        let bytes = check(rb.send().await).await?.bytes().await.map_err(|e| ApiError::Network(e.to_string()))?;
        Ok(crypto::secretbox_open(&self.blob_key(), &bytes))
    }

    // ---------------- lifecycle ----------------

    /// `flush()`: drain the outbox (max 10s), then a socket round-trip (max 10s).
    pub async fn flush(&self) {
        let _ = tokio::time::timeout(Duration::from_secs(10), self.inner.send_sync.get().unwrap().invalidate_and_await()).await;
        if !self.inner.socket.connected() {
            return;
        }
        let _ = tokio::time::timeout(Duration::from_secs(10), self.inner.socket.emit_with_ack("ping", vec![])).await;
    }

    pub async fn close(&self) {
        self.inner.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        self.inner.send_sync.get().unwrap().stop();
        self.inner.receive_sync.get().unwrap().stop();
        if let Some(h) = self.inner.reconnecting.lock().unwrap().take() {
            h.abort();
        }
        self.inner.socket.disconnect();
        self.inner.manager.disconnect();
    }

    /// Data the daemon needs to resume this session in place (`/session-started` body, `sessions.json`).
    pub fn resume_info(&self) -> Value {
        let s = self.inner.state.lock().unwrap();
        json!({
            "encryptionKey": b64::encode(&self.inner.key.key),
            "encryptionVariant": self.inner.key.variant.as_str(),
            "seq": s.last_seq,
            "metadataVersion": s.metadata_version,
            "agentStateVersion": s.agent_state_version,
        })
    }
}

/// Rebuild a [`Session`] for reconnect-in-place from `HAPPY_RECONNECT_*` style values.
pub fn session_from_resume(id: &str, key_b64: &str, variant: &str, metadata: Metadata, metadata_version: u64, agent_state_version: u64) -> Option<Session> {
    let key: [u8; 32] = b64::decode_array(key_b64)?;
    let variant = if variant == "legacy" { Variant::Legacy } else { Variant::DataKey };
    Some(Session { id: id.into(), seq: 0, key: Key::new(key, variant), metadata, metadata_version, agent_state: None, agent_state_version })
}

