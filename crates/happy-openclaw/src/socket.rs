//! `openclaw/OpenClawSocket.ts`: the OpenClaw gateway WebSocket client (protocol v3).
//!
//! Wire protocol (JSON text frames):
//! - gateway -> client `{"type":"event","event":"connect.challenge","payload":{"nonce":…}}`
//! - client -> gateway `{"type":"req","id":<uuid>,"method":"connect","params":{minProtocol,
//!   maxProtocol, client, role, scopes, device:{id, publicKey, signature, signedAt, nonce}, auth}}`
//!   where `signature` is the Ed25519 signature of the `v2|…` payload ([`crate::auth`]);
//! - gateway -> client `{"type":"res","id":…,"ok":true,"payload":<hello-ok>}` or
//!   `{"ok":false,"error":{"code","message"}}` (`NOT_PAIRED` -> pairing required);
//! - afterwards `req`/`res` RPCs (`chat.send`, `chat.abort`, `sessions.list`, …) and `event`
//!   frames (`payload`, or a JSON string in `payloadJSON`).
//!
//! Like the TS class it is not a singleton, reconnects 3 s after an unexpected close (except
//! while pairing is required) and reports status changes / events to listeners synchronously.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

use crate::auth::{self, DeviceAuthPayload};
use crate::types::{
    ConnectionStatus, GatewayConfig, DEFAULT_CLIENT_ID, DEFAULT_CLIENT_MODE, DEFAULT_DISPLAY_NAME,
    PROTOCOL_VERSION,
};

pub type LogFn = Arc<dyn Fn(&str) + Send + Sync>;
/// `(status, error, pairingRequestId)`.
pub type StatusHandler = Arc<dyn Fn(ConnectionStatus, Option<&str>, Option<&str>) + Send + Sync>;
/// `(event, payload)`; an absent payload is `Value::Null`.
pub type EventHandler = Arc<dyn Fn(&str, &Value) + Send + Sync>;

pub const RECONNECT_DELAY: Duration = Duration::from_millis(3000);
pub const CONNECT_TIMEOUT: Duration = Duration::from_millis(10_000);
pub const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 15_000;
pub const OPERATOR_ROLE: &str = "operator";
pub const OPERATOR_SCOPES: [&str; 3] = ["operator.admin", "operator.approvals", "operator.pairing"];

/// `OpenClawSocketOptions`.
#[derive(Clone, Default)]
pub struct SocketOptions {
    /// Where `openclaw/device-identity.json` / `device-auth-token.json` live.
    pub home_dir: PathBuf,
    pub client_id: Option<String>,
    pub client_mode: Option<String>,
    pub display_name: Option<String>,
    pub log: Option<LogFn>,
}

struct St {
    status: ConnectionStatus,
    config: Option<GatewayConfig>,
    main_session_key: Option<String>,
    server_host: Option<String>,
    pairing_request_id: Option<String>,
    device_id: Option<String>,
    connect_nonce: Option<String>,
    connect_sent: bool,
    disposed: bool,
    /// Bumped whenever the current WebSocket is replaced/closed; stale tasks check it.
    gen: u64,
    writer: Option<mpsc::UnboundedSender<Message>>,
    reader: Option<AbortHandle>,
    reconnect: Option<AbortHandle>,
}

type Pending = HashMap<String, oneshot::Sender<Result<Value, String>>>;

struct Inner {
    home_dir: PathBuf,
    client_id: String,
    client_mode: String,
    display_name: String,
    log: LogFn,
    st: Mutex<St>,
    pending: Mutex<Pending>,
    status_listeners: Mutex<Vec<(u64, StatusHandler)>>,
    event_listeners: Mutex<Vec<(u64, EventHandler)>>,
    next_listener: AtomicU64,
}

/// `OpenClawSocket`. Cheap to clone (shared state). Must be used inside a Tokio runtime.
#[derive(Clone)]
pub struct OpenClawSocket(Arc<Inner>);

/// JS truthiness of a JSON value (`undefined` = `None`).
pub(crate) fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

fn prefix(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// `requestId` extraction from a `NOT_PAIRED` error (`/requestId['":\s]+([a-f0-9-]+)/i`).
pub fn extract_pairing_request_id(error: &str) -> Option<String> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r#"(?i)requestId['":\s]+([a-f0-9-]+)"#).unwrap())
        .captures(error)
        .map(|c| c[1].to_owned())
}

impl OpenClawSocket {
    pub fn new(options: SocketOptions) -> Self {
        Self(Arc::new(Inner {
            home_dir: options.home_dir,
            client_id: options
                .client_id
                .unwrap_or_else(|| DEFAULT_CLIENT_ID.into()),
            client_mode: options
                .client_mode
                .unwrap_or_else(|| DEFAULT_CLIENT_MODE.into()),
            display_name: options
                .display_name
                .unwrap_or_else(|| DEFAULT_DISPLAY_NAME.into()),
            log: options.log.unwrap_or_else(|| Arc::new(|_| {})),
            st: Mutex::new(St {
                status: ConnectionStatus::Disconnected,
                config: None,
                main_session_key: None,
                server_host: None,
                pairing_request_id: None,
                device_id: None,
                connect_nonce: None,
                connect_sent: false,
                disposed: false,
                gen: 0,
                writer: None,
                reader: None,
                reconnect: None,
            }),
            pending: Mutex::new(HashMap::new()),
            status_listeners: Mutex::new(Vec::new()),
            event_listeners: Mutex::new(Vec::new()),
            next_listener: AtomicU64::new(1),
        }))
    }

    fn st(&self) -> std::sync::MutexGuard<'_, St> {
        self.0.st.lock().unwrap()
    }

    fn log(&self, msg: &str) {
        (self.0.log)(msg)
    }

    pub fn status(&self) -> ConnectionStatus {
        self.st().status
    }

    pub fn main_session_key(&self) -> Option<String> {
        self.st().main_session_key.clone()
    }

    pub fn server_host(&self) -> Option<String> {
        self.st().server_host.clone()
    }

    pub fn is_connected(&self) -> bool {
        self.status() == ConnectionStatus::Connected
    }

    pub fn device_id(&self) -> Option<String> {
        self.st().device_id.clone()
    }

    pub fn pairing_request_id(&self) -> Option<String> {
        self.st().pairing_request_id.clone()
    }

    /// `connect(config)`.
    pub fn connect(&self, config: GatewayConfig) {
        {
            let mut st = self.st();
            st.config = Some(config);
            st.pairing_request_id = None;
        }
        self.do_connect();
    }

    /// `disconnect()`.
    pub fn disconnect(&self) {
        self.st().config = None;
        self.clear_reconnect_timer();
        self.close_socket();
        self.update_status(ConnectionStatus::Disconnected, None, None);
        let mut st = self.st();
        st.main_session_key = None;
        st.server_host = None;
        st.pairing_request_id = None;
    }

    /// `dispose()`.
    pub fn dispose(&self) {
        self.st().disposed = true;
        self.disconnect();
        self.0.status_listeners.lock().unwrap().clear();
        self.0.event_listeners.lock().unwrap().clear();
    }

    /// `retryConnect()`.
    pub fn retry_connect(&self) {
        let has_config = {
            let mut st = self.st();
            if st.config.is_some() {
                st.pairing_request_id = None;
            }
            st.config.is_some()
        };
        if has_config {
            self.do_connect();
        }
    }

    /// `onStatusChange(handler)`: called immediately with the current status. Returns an id for
    /// [`Self::off_status_change`].
    pub fn on_status_change(&self, handler: StatusHandler) -> u64 {
        let id = self.0.next_listener.fetch_add(1, Ordering::SeqCst);
        self.0
            .status_listeners
            .lock()
            .unwrap()
            .push((id, handler.clone()));
        let (status, pairing) = {
            let st = self.st();
            (st.status, st.pairing_request_id.clone())
        };
        handler(status, None, pairing.as_deref());
        id
    }

    pub fn off_status_change(&self, id: u64) {
        self.0
            .status_listeners
            .lock()
            .unwrap()
            .retain(|(i, _)| *i != id);
    }

    /// `onEvent(handler)`.
    pub fn on_event(&self, handler: EventHandler) -> u64 {
        let id = self.0.next_listener.fetch_add(1, Ordering::SeqCst);
        self.0.event_listeners.lock().unwrap().push((id, handler));
        id
    }

    pub fn off_event(&self, id: u64) {
        self.0
            .event_listeners
            .lock()
            .unwrap()
            .retain(|(i, _)| *i != id);
    }

    fn send_text(&self, text: String) -> bool {
        match &self.st().writer {
            Some(w) => w.send(Message::text(text)).is_ok(),
            None => false,
        }
    }

    /// `request(method, params, timeoutMs)`: `params: None` omits the key (TS `undefined`).
    pub async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout_ms: u64,
    ) -> Result<Value, String> {
        {
            let st = self.st();
            if st.writer.is_none() || st.status != ConnectionStatus::Connected {
                return Err("Not connected to gateway".into());
            }
        }
        let id = uuid::Uuid::new_v4().to_string();
        let mut frame = json!({"type": "req", "id": id, "method": method});
        if let Some(p) = params {
            frame["params"] = p;
        }
        let (tx, rx) = oneshot::channel();
        self.0.pending.lock().unwrap().insert(id.clone(), tx);
        self.send_text(frame.to_string());
        match tokio::time::timeout(Duration::from_millis(timeout_ms), rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err("Connection closed".into()),
            Err(_) => {
                self.0.pending.lock().unwrap().remove(&id);
                Err(format!("Request timeout: {method}"))
            }
        }
    }

    /// `listSessions(limit)` -> `result.sessions ?? []`.
    pub async fn list_sessions(&self, limit: Option<u64>) -> Result<Vec<Value>, String> {
        let mut p = json!({"includeGlobal": true, "includeUnknown": false});
        if let Some(l) = limit {
            p["limit"] = json!(l);
        }
        let r = self
            .request("sessions.list", Some(p), DEFAULT_REQUEST_TIMEOUT_MS)
            .await?;
        Ok(r["sessions"].as_array().cloned().unwrap_or_default())
    }

    /// `listAgents()` (errors -> `[]`).
    pub async fn list_agents(&self) -> Vec<Value> {
        match self
            .request("agents.list", None, DEFAULT_REQUEST_TIMEOUT_MS)
            .await
        {
            Ok(r) => r["agents"].as_array().cloned().unwrap_or_default(),
            Err(_) => vec![],
        }
    }

    /// `getHistory(sessionKey)` -> `result.messages ?? []`.
    pub async fn get_history(&self, session_key: &str) -> Result<Vec<Value>, String> {
        let r = self
            .request(
                "chat.history",
                Some(json!({"sessionKey": session_key})),
                DEFAULT_REQUEST_TIMEOUT_MS,
            )
            .await?;
        Ok(r["messages"].as_array().cloned().unwrap_or_default())
    }

    /// `sendMessage(sessionKey, message, {thinking, attachments})` -> `OpenClawChatSendResult`.
    pub async fn send_message(
        &self,
        session_key: &str,
        message: &str,
        thinking: Option<&str>,
        attachments: Option<Vec<Value>>,
    ) -> Result<Value, String> {
        let mut p = json!({
            "sessionKey": session_key,
            "message": message,
            "thinking": thinking.unwrap_or("low"),
        });
        if let Some(a) = attachments {
            p["attachments"] = Value::Array(a);
        }
        p["timeoutMs"] = json!(30000);
        p["idempotencyKey"] = json!(uuid::Uuid::new_v4().to_string());
        self.request("chat.send", Some(p), 35_000).await
    }

    /// `abortRun(sessionKey, runId)`.
    pub async fn abort_run(&self, session_key: &str, run_id: Option<&str>) -> Result<(), String> {
        let mut p = json!({"sessionKey": session_key});
        if let Some(r) = run_id {
            p["runId"] = json!(r);
        }
        self.request("chat.abort", Some(p), 10_000)
            .await
            .map(|_| ())
    }

    /// `healthCheck()`: `result.ok !== false`; errors (and a missing result) -> `false`.
    pub async fn health_check(&self) -> bool {
        match self.request("health", None, 5000).await {
            Ok(Value::Null) | Err(_) => false,
            Ok(r) => r.get("ok") != Some(&Value::Bool(false)),
        }
    }

    // ------------------------------------------------------------------ private

    fn update_status(&self, status: ConnectionStatus, error: Option<&str>, pairing: Option<&str>) {
        self.st().status = status;
        let listeners: Vec<StatusHandler> = self
            .0
            .status_listeners
            .lock()
            .unwrap()
            .iter()
            .map(|(_, h)| h.clone())
            .collect();
        for h in listeners {
            h(status, error, pairing);
        }
    }

    fn is_current(&self, gen: u64) -> bool {
        self.st().gen == gen
    }

    fn do_connect(&self) {
        let url = {
            let st = self.st();
            match &st.config {
                Some(c) if !st.disposed => c.url.clone(),
                _ => return,
            }
        };
        self.update_status(ConnectionStatus::Connecting, None, None);
        self.close_socket();
        let gen = {
            let mut st = self.st();
            st.connect_nonce = None;
            st.connect_sent = false;
            st.gen += 1;
            st.gen
        };
        self.log(&format!("Connecting to gateway: {url}"));
        let req = match url.as_str().into_client_request() {
            Ok(r) => r,
            Err(e) => {
                self.log(&format!("Failed to create WebSocket: {e}"));
                self.update_status(
                    ConnectionStatus::Error,
                    Some("Failed to create connection"),
                    None,
                );
                self.schedule_reconnect();
                return;
            }
        };
        let me = self.clone();
        let h = tokio::spawn(async move { me.run_connection(gen, req).await });
        let mut st = self.st();
        if st.gen == gen {
            st.reader = Some(h.abort_handle());
        } else {
            h.abort();
        }
    }

    async fn run_connection(
        self,
        gen: u64,
        req: tokio_tungstenite::tungstenite::handshake::client::Request,
    ) {
        let ws = match tokio_tungstenite::connect_async(req).await {
            Ok((ws, _)) => ws,
            Err(e) => {
                if !self.is_current(gen) {
                    return;
                }
                self.on_ws_error(&e.to_string());
                self.on_closed(1006, "");
                return;
            }
        };
        let (mut sink, mut stream) = ws.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
        {
            let mut st = self.st();
            if st.gen != gen {
                return;
            }
            st.writer = Some(tx);
        }
        tokio::spawn(async move {
            while let Some(m) = rx.recv().await {
                if sink.send(m).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        });
        self.log("WebSocket opened, waiting for challenge...");
        let (mut code, mut reason) = (1005u16, String::new());
        while let Some(msg) = stream.next().await {
            if !self.is_current(gen) {
                return;
            }
            match msg {
                Ok(Message::Text(t)) => self.handle_message(gen, t.as_str()),
                Ok(Message::Binary(b)) => self.handle_message(gen, &String::from_utf8_lossy(&b)),
                Ok(Message::Close(f)) => {
                    if let Some(f) = f {
                        code = f.code.into();
                        reason = f.reason.to_string();
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    self.on_ws_error(&e.to_string());
                    code = 1006;
                    break;
                }
            }
        }
        if self.is_current(gen) {
            self.on_closed(code, &reason);
        }
    }

    fn on_ws_error(&self, e: &str) {
        self.log(&format!("WebSocket error: {e}"));
        if self.status() == ConnectionStatus::Connecting {
            self.update_status(ConnectionStatus::Error, Some("Connection failed"), None);
        }
    }

    fn on_closed(&self, code: u16, reason: &str) {
        self.log(&format!("WebSocket closed: {code} {reason}"));
        self.fail_all_pending("Connection closed");
        let reconnect = {
            let st = self.st();
            st.config.is_some() && st.status != ConnectionStatus::PairingRequired && !st.disposed
        };
        if reconnect {
            self.schedule_reconnect();
        }
    }

    fn handle_message(&self, gen: u64, data: &str) {
        let frame: Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(_) => {
                self.log(&format!("Invalid JSON: {}", prefix(data, 100)));
                return;
            }
        };
        match frame["type"].as_str() {
            Some("res") => {
                let Some(id) = frame["id"].as_str() else {
                    return;
                };
                let Some(p) = self.0.pending.lock().unwrap().remove(id) else {
                    return;
                };
                if truthy(frame.get("ok")) {
                    let _ = p.send(Ok(frame.get("payload").cloned().unwrap_or(Value::Null)));
                } else {
                    let err = &frame["error"];
                    let code = err["code"].as_str().unwrap_or("ERROR");
                    let message = err["message"].as_str().unwrap_or("Request failed");
                    let _ = p.send(Err(format!("{code}: {message}")));
                }
            }
            Some("event") => {
                let mut payload = frame.get("payload").cloned().unwrap_or(Value::Null);
                if !truthy(Some(&payload)) {
                    if let Some(s) = frame["payloadJSON"].as_str().filter(|s| !s.is_empty()) {
                        if let Ok(p) = serde_json::from_str(s) {
                            payload = p;
                        }
                    }
                }
                let event = frame["event"].as_str().unwrap_or_default();
                if event == "connect.challenge" && !self.st().connect_sent {
                    let Some(nonce) = payload["nonce"].as_str().filter(|n| !n.is_empty()) else {
                        self.log("Gateway sent challenge without nonce — unsupported protocol");
                        self.update_status(
                            ConnectionStatus::Error,
                            Some("Gateway challenge missing nonce"),
                            None,
                        );
                        self.close_socket();
                        return;
                    };
                    self.log(&format!(
                        "Received challenge nonce: {}...",
                        prefix(nonce, 8)
                    ));
                    self.st().connect_nonce = Some(nonce.to_owned());
                    let me = self.clone();
                    tokio::spawn(async move { me.send_connect(gen).await });
                    return;
                }
                let listeners: Vec<EventHandler> = self
                    .0
                    .event_listeners
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|(_, h)| h.clone())
                    .collect();
                for h in listeners {
                    h(event, &payload);
                }
            }
            _ => {}
        }
    }

    async fn send_connect(&self, gen: u64) {
        let (config, nonce) = {
            let mut st = self.st();
            if st.writer.is_none() || st.connect_sent || st.gen != gen {
                return;
            }
            let Some(config) = st.config.clone() else {
                return;
            };
            st.connect_sent = true;
            (config, st.connect_nonce.clone())
        };
        let scopes: Vec<String> = OPERATOR_SCOPES.iter().map(|s| s.to_string()).collect();
        let result = self.connect_handshake(&config, nonce, &scopes).await;
        match result {
            Ok(()) => {}
            Err(msg) => {
                self.log(&format!("Connect failed: {msg}"));
                if msg.contains("NOT_PAIRED") {
                    let id = extract_pairing_request_id(&msg);
                    self.st().pairing_request_id = id.clone();
                    self.update_status(
                        ConnectionStatus::PairingRequired,
                        Some("Device pairing required"),
                        id.as_deref(),
                    );
                    self.close_socket();
                    return;
                }
                self.update_status(ConnectionStatus::Error, Some(&msg), None);
                self.close_socket();
                self.schedule_reconnect();
            }
        }
    }

    async fn connect_handshake(
        &self,
        config: &GatewayConfig,
        nonce: Option<String>,
        scopes: &[String],
    ) -> Result<(), String> {
        let home = &self.0.home_dir;
        let identity = auth::load_or_create_device_identity(home).map_err(|e| e.to_string())?;
        self.st().device_id = Some(identity.device_id.clone());
        self.log(&format!(
            "Using device ID: {}...",
            prefix(&identity.device_id, 16)
        ));
        let stored = auth::load_device_auth_token(home);
        let (client_id, client_mode) = (&self.0.client_id, &self.0.client_mode);
        let signed_at_ms = happy_protocol::session::now_ms();
        let auth_token: Option<String> = config.token.clone().or(stored.map(|s| s.token));
        let payload = auth::build_device_auth_payload(&DeviceAuthPayload {
            device_id: &identity.device_id,
            client_id,
            client_mode,
            role: OPERATOR_ROLE,
            scopes,
            signed_at_ms,
            token: auth_token.as_deref(),
            nonce: nonce.as_deref().unwrap_or_default(),
        });
        let signature = auth::sign_payload(&identity.private_key, &payload)?;
        let mut device = json!({
            "id": identity.device_id,
            "publicKey": identity.public_key,
            "signature": signature,
            "signedAt": signed_at_ms,
        });
        if let Some(n) = &nonce {
            device["nonce"] = json!(n);
        }
        let mut params = json!({
            "minProtocol": PROTOCOL_VERSION,
            "maxProtocol": PROTOCOL_VERSION,
            "client": {
                "id": client_id,
                "displayName": self.0.display_name,
                "version": "1.0.0",
                "platform": happy_client::config::platform(),
                "mode": client_mode,
            },
            "role": OPERATOR_ROLE,
            "scopes": scopes,
            "device": device,
        });
        if let Some(t) = auth_token.as_deref().filter(|t| !t.is_empty()) {
            params["auth"] = json!({"token": t});
        } else if let Some(p) = config.password.as_deref().filter(|p| !p.is_empty()) {
            params["auth"] = json!({"password": p});
        }
        let id = uuid::Uuid::new_v4().to_string();
        let frame = json!({"type": "req", "id": id, "method": "connect", "params": params});
        let (tx, rx) = oneshot::channel();
        self.0.pending.lock().unwrap().insert(id.clone(), tx);
        self.send_text(frame.to_string());
        let hello = match tokio::time::timeout(CONNECT_TIMEOUT, rx).await {
            Ok(Ok(r)) => r?,
            Ok(Err(_)) => return Err("Connection closed".into()),
            Err(_) => {
                self.0.pending.lock().unwrap().remove(&id);
                return Err("Connect timeout".into());
            }
        };
        let auth = &hello["auth"];
        if let Some(tok) = auth["deviceToken"].as_str().filter(|t| !t.is_empty()) {
            self.log("Storing device auth token");
            let role = auth["role"].as_str().unwrap_or(OPERATOR_ROLE);
            let sc: Vec<String> = match auth["scopes"].as_array() {
                Some(a) => a
                    .iter()
                    .filter_map(|s| s.as_str().map(str::to_owned))
                    .collect(),
                None => scopes.to_vec(),
            };
            auth::store_device_auth_token(home, tok, role, &sc).map_err(|e| e.to_string())?;
        }
        let main = hello["snapshot"]["sessionDefaults"]["mainSessionKey"]
            .as_str()
            .map(str::to_owned);
        let host = hello["server"]["host"].as_str().map(str::to_owned);
        {
            let mut st = self.st();
            st.main_session_key = main.clone();
            st.server_host = host.clone();
        }
        self.update_status(ConnectionStatus::Connected, None, None);
        self.log(&format!(
            "Connected! Server: {}, Main session: {}",
            host.as_deref().unwrap_or("null"),
            main.as_deref().unwrap_or("null")
        ));
        Ok(())
    }

    fn close_socket(&self) {
        let mut st = self.st();
        st.gen += 1;
        st.writer = None; // dropping the sender closes the socket (close frame)
        if let Some(r) = st.reader.take() {
            r.abort();
        }
    }

    fn fail_all_pending(&self, error: &str) {
        let drained: Vec<_> = self.0.pending.lock().unwrap().drain().collect();
        for (_, p) in drained {
            let _ = p.send(Err(error.to_owned()));
        }
    }

    fn schedule_reconnect(&self) {
        {
            let st = self.st();
            if st.config.is_none() || st.disposed {
                return;
            }
        }
        self.clear_reconnect_timer();
        self.update_status(ConnectionStatus::Disconnected, None, None);
        let me = self.clone();
        let h = tokio::spawn(async move {
            tokio::time::sleep(RECONNECT_DELAY).await;
            me.do_connect();
        });
        self.st().reconnect = Some(h.abort_handle());
    }

    fn clear_reconnect_timer(&self) {
        if let Some(h) = self.st().reconnect.take() {
            h.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_id() {
        assert_eq!(
            extract_pairing_request_id(r#"NOT_PAIRED: pairing required {"requestId":"ab-12"}"#)
                .as_deref(),
            Some("ab-12")
        );
        assert_eq!(
            extract_pairing_request_id("NOT_PAIRED: REQUESTID: FF00").as_deref(),
            Some("FF00")
        );
        assert_eq!(extract_pairing_request_id("NOT_PAIRED"), None);
    }

    #[test]
    fn js_truthy() {
        assert!(!truthy(None));
        assert!(!truthy(Some(&json!(0))));
        assert!(!truthy(Some(&json!(""))));
        assert!(truthy(Some(&json!({}))));
        assert!(truthy(Some(&json!([]))));
    }
}
