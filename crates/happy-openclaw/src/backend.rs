//! `openclaw/OpenClawBackend.ts`: an agent backend speaking the OpenClaw gateway protocol.
//!
//! Chat events -> [`AgentMessage`] ([`ChatEventMapper`]):
//! - `started`  -> `status: running`
//! - `thinking` -> `event thinking {text, streaming: true}`
//! - `delta`    -> `model-output {textDelta}` (the gateway sends cumulative text; the increment is
//!   computed against the previous delta, in UTF-16 units like `String.prototype.slice`)
//! - `tool`     -> `tool-call {toolName, args, callId}`
//! - `final`    -> remaining text as `model-output`, then `status: idle`
//! - `error`    -> `status: error {detail}`
//!
//! Connection status -> messages: `error` -> `status: error`, `pairing_required` ->
//! `event openclaw-pairing-required {pairingRequestId, deviceId}`, `disconnected` ->
//! `status: stopped`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use happy_acp::message::{AgentMessage, AgentStatus};
use serde_json::{json, Map, Value};
use tokio::sync::{oneshot, watch};

use crate::socket::{LogFn, OpenClawSocket, SocketOptions};
use crate::types::{ConnectionStatus, GatewayConfig};

pub type MessageHandler = Arc<dyn Fn(&AgentMessage) + Send + Sync>;

/// `extractTextFromMessage`: a string `content`, or the concatenated truthy `text` of
/// `type: 'text'` parts.
pub fn extract_text_from_message(message: Option<&Value>) -> String {
    let Some(m) = message.filter(|m| !m.is_null()) else {
        return String::new();
    };
    match &m["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter(|c| c["type"] == "text")
            .filter_map(|c| c["text"].as_str().filter(|t| !t.is_empty()))
            .collect(),
        _ => String::new(),
    }
}

/// `text.slice(prev.length)` with JS (UTF-16) lengths.
fn js_slice_from(text: &str, utf16_start: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().skip(utf16_start).collect();
    String::from_utf16_lossy(&units)
}

/// The pure event -> message mapping of `OpenClawBackend.handleEvent` (incl. the cumulative
/// delta state, `lastDeltaText`).
pub struct ChatEventMapper {
    last_delta_text: Option<String>,
    id_gen: Box<dyn FnMut() -> String + Send>,
}

impl Default for ChatEventMapper {
    fn default() -> Self {
        Self::new(Box::new(|| uuid::Uuid::new_v4().to_string()))
    }
}

/// What [`ChatEventMapper::map`] concluded about the turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnSignal {
    None,
    Final,
    Error(String),
}

impl ChatEventMapper {
    /// `id_gen` supplies `randomUUID()` for tool calls without `toolCallId`.
    pub fn new(id_gen: Box<dyn FnMut() -> String + Send>) -> Self {
        Self {
            last_delta_text: None,
            id_gen,
        }
    }

    /// `this.lastDeltaText = null` (start of a prompt).
    pub fn reset(&mut self) {
        self.last_delta_text = None;
    }

    fn increment(&self, text: &str) -> String {
        match &self.last_delta_text {
            Some(prev) => js_slice_from(text, prev.encode_utf16().count()),
            None => text.to_owned(),
        }
    }

    /// `handleEvent(event, payload)`.
    pub fn map(&mut self, event: &str, payload: &Value) -> (Vec<AgentMessage>, TurnSignal) {
        let mut out = Vec::new();
        if event != "chat" || !payload.is_object() {
            return (out, TurnSignal::None);
        }
        let message = payload.get("message");
        match payload["state"].as_str() {
            Some("started") => out.push(AgentMessage::status(AgentStatus::Running)),
            Some("thinking") => {
                let text = extract_text_from_message(message);
                if !text.is_empty() {
                    out.push(AgentMessage::event(
                        "thinking",
                        json!({"text": text, "streaming": true}),
                    ));
                }
            }
            Some("delta") => {
                let text = extract_text_from_message(message);
                if !text.is_empty() {
                    let inc = self.increment(&text);
                    self.last_delta_text = Some(text);
                    if !inc.is_empty() {
                        out.push(AgentMessage::ModelOutput {
                            text_delta: Some(inc),
                            full_text: None,
                        });
                    }
                }
            }
            Some("tool") => {
                let tool_name = match &payload["toolName"] {
                    Value::Null => "unknown".to_owned(),
                    v => js_string(v),
                };
                let args: Map<String, Value> = match &payload["toolArgs"] {
                    Value::Object(o) => o.clone(),
                    _ => Map::new(),
                };
                let call_id = match &payload["toolCallId"] {
                    Value::Null => (self.id_gen)(),
                    Value::String(s) => s.clone(),
                    other => js_string(other),
                };
                out.push(AgentMessage::ToolCall {
                    tool_name,
                    args,
                    call_id,
                });
            }
            Some("final") => {
                let text = extract_text_from_message(message);
                if !text.is_empty() {
                    let remaining = self.increment(&text);
                    if !remaining.is_empty() {
                        out.push(AgentMessage::ModelOutput {
                            text_delta: Some(remaining),
                            full_text: None,
                        });
                    }
                }
                self.last_delta_text = None;
                out.push(AgentMessage::status(AgentStatus::Idle));
                return (out, TurnSignal::Final);
            }
            Some("error") => {
                let detail = match &payload["errorMessage"] {
                    Value::Null => "Unknown error".to_owned(),
                    Value::String(s) => s.clone(),
                    other => js_string(other),
                };
                out.push(AgentMessage::status_detail(
                    AgentStatus::Error,
                    detail.clone(),
                ));
                return (out, TurnSignal::Error(detail));
            }
            _ => {}
        }
        (out, TurnSignal::None)
    }
}

fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `handleStatusChange` messages (without the connection-promise side effects).
pub fn map_status(
    status: ConnectionStatus,
    error: Option<&str>,
    pairing_request_id: Option<&str>,
    device_id: Option<&str>,
) -> Option<AgentMessage> {
    match status {
        ConnectionStatus::Error => Some(AgentMessage::Status {
            status: AgentStatus::Error,
            detail: error.map(str::to_owned),
        }),
        ConnectionStatus::PairingRequired => Some(AgentMessage::event(
            "openclaw-pairing-required",
            json!({"pairingRequestId": pairing_request_id, "deviceId": device_id}),
        )),
        ConnectionStatus::Disconnected => Some(AgentMessage::status(AgentStatus::Stopped)),
        _ => None,
    }
}

/// `OpenClawBackendOptions`.
#[derive(Clone, Default)]
pub struct OpenClawBackendOptions {
    pub home_dir: PathBuf,
    pub gateway_config: GatewayConfig,
    pub client_id: Option<String>,
    pub client_mode: Option<String>,
    pub display_name: Option<String>,
    pub log: Option<LogFn>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Turn {
    None,
    Pending,
    Done,
    Failed(String),
}

struct Inner {
    socket: OpenClawSocket,
    gateway_config: GatewayConfig,
    log: LogFn,
    handlers: Mutex<Vec<(u64, MessageHandler)>>,
    next_handler: AtomicU64,
    session_key: Mutex<Option<String>>,
    mapper: Mutex<ChatEventMapper>,
    connection: Mutex<Option<oneshot::Sender<Result<(), String>>>>,
    turn: watch::Sender<Turn>,
}

/// `OpenClawBackend`. Cheap to clone.
#[derive(Clone)]
pub struct OpenClawBackend(Arc<Inner>);

impl OpenClawBackend {
    pub fn new(opts: OpenClawBackendOptions) -> Self {
        let log = opts.log.clone().unwrap_or_else(|| Arc::new(|_| {}));
        let socket = OpenClawSocket::new(SocketOptions {
            home_dir: opts.home_dir,
            client_id: opts.client_id,
            client_mode: opts.client_mode,
            display_name: opts.display_name,
            log: opts.log,
        });
        let inner = Arc::new(Inner {
            socket: socket.clone(),
            gateway_config: opts.gateway_config,
            log,
            handlers: Mutex::new(Vec::new()),
            next_handler: AtomicU64::new(1),
            session_key: Mutex::new(None),
            mapper: Mutex::new(ChatEventMapper::default()),
            connection: Mutex::new(None),
            turn: watch::channel(Turn::None).0,
        });
        let weak: Weak<Inner> = Arc::downgrade(&inner);
        socket.on_status_change(Arc::new(move |status, error, pairing| {
            if let Some(i) = weak.upgrade() {
                OpenClawBackend(i).handle_status_change(status, error, pairing);
            }
        }));
        let weak: Weak<Inner> = Arc::downgrade(&inner);
        socket.on_event(Arc::new(move |event, payload| {
            if let Some(i) = weak.upgrade() {
                OpenClawBackend(i).handle_event(event, payload);
            }
        }));
        Self(inner)
    }

    pub fn socket(&self) -> &OpenClawSocket {
        &self.0.socket
    }

    /// The gateway session key (`startSession` result), if started.
    pub fn session_key(&self) -> Option<String> {
        self.0.session_key.lock().unwrap().clone()
    }

    /// `startSession()`: connects and resolves with the gateway's main session key.
    pub async fn start_session(&self) -> Result<String, String> {
        let (tx, rx) = oneshot::channel();
        *self.0.connection.lock().unwrap() = Some(tx);
        self.0.socket.connect(self.0.gateway_config.clone());
        match rx.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err("OpenClaw backend disposed".into()),
        }
        let key = self
            .0
            .socket
            .main_session_key()
            .ok_or("No main session key from gateway")?;
        *self.0.session_key.lock().unwrap() = Some(key.clone());
        (self.0.log)(&format!("Session started: {key}"));
        Ok(key)
    }

    /// `sendPrompt(sessionId, prompt)`: resolves once `chat.send` is acknowledged (the turn ends
    /// with a later `final` / `error` chat event).
    pub async fn send_prompt(&self, session_id: &str, prompt: &str) -> Result<(), String> {
        if !self.0.socket.is_connected() {
            return Err("Not connected to OpenClaw gateway".into());
        }
        self.0.mapper.lock().unwrap().reset();
        self.0.turn.send_replace(Turn::Pending);
        self.emit(&AgentMessage::status(AgentStatus::Running));
        let r = self
            .0
            .socket
            .send_message(session_id, prompt, None, None)
            .await?;
        let run_id = match &r["runId"] {
            Value::Null => "undefined".to_owned(),
            v => js_string(v),
        };
        (self.0.log)(&format!("Sent prompt, runId: {run_id}"));
        Ok(())
    }

    /// `cancel()`: `chat.abort` for the session key.
    pub async fn cancel(&self) -> Result<(), String> {
        let key = self.session_key();
        match key {
            Some(k) => self.0.socket.abort_run(&k, None).await,
            None => Ok(()),
        }
    }

    /// `waitForResponseComplete(timeoutMs)`.
    pub async fn wait_for_response_complete(&self, timeout_ms: u64) -> Result<(), String> {
        let mut rx = self.0.turn.subscribe();
        if *rx.borrow() == Turn::None {
            return Ok(());
        }
        let wait = async {
            loop {
                match rx.borrow_and_update().clone() {
                    Turn::Done | Turn::None => return Ok(()),
                    Turn::Failed(e) => return Err(e),
                    Turn::Pending => {}
                }
                if rx.changed().await.is_err() {
                    return Ok(());
                }
            }
        };
        tokio::time::timeout(Duration::from_millis(timeout_ms), wait)
            .await
            .unwrap_or_else(|_| Err("OpenClaw turn timed out".into()))
    }

    /// `onMessage(handler)`; returns an id for [`Self::off_message`].
    pub fn on_message(&self, handler: impl Fn(&AgentMessage) + Send + Sync + 'static) -> u64 {
        let id = self.0.next_handler.fetch_add(1, Ordering::SeqCst);
        self.0
            .handlers
            .lock()
            .unwrap()
            .push((id, Arc::new(handler)));
        id
    }

    pub fn off_message(&self, id: u64) {
        self.0.handlers.lock().unwrap().retain(|(i, _)| *i != id);
    }

    /// `dispose()`.
    pub fn dispose(&self) {
        self.0.socket.dispose();
        self.0.handlers.lock().unwrap().clear();
    }

    pub fn device_id(&self) -> Option<String> {
        self.0.socket.device_id()
    }

    pub fn pairing_request_id(&self) -> Option<String> {
        self.0.socket.pairing_request_id()
    }

    /// `retryConnect()` (the `openclaw-retry-pairing` RPC).
    pub fn retry_connect(&self) {
        self.0.socket.retry_connect();
    }

    fn emit(&self, msg: &AgentMessage) {
        let hs: Vec<MessageHandler> = self
            .0
            .handlers
            .lock()
            .unwrap()
            .iter()
            .map(|(_, h)| h.clone())
            .collect();
        for h in hs {
            h(msg);
        }
    }

    fn settle_connection(&self, r: Result<(), String>) {
        if let Some(tx) = self.0.connection.lock().unwrap().take() {
            let _ = tx.send(r);
        }
    }

    fn handle_status_change(
        &self,
        status: ConnectionStatus,
        error: Option<&str>,
        pairing: Option<&str>,
    ) {
        match status {
            ConnectionStatus::Connected => self.settle_connection(Ok(())),
            ConnectionStatus::Error => self.settle_connection(Err(format!(
                "OpenClaw connection error: {}",
                error.unwrap_or("unknown")
            ))),
            ConnectionStatus::PairingRequired => {
                self.settle_connection(Err("Device pairing required".into()))
            }
            _ => {}
        }
        let device_id = self.0.socket.device_id();
        if let Some(m) = map_status(status, error, pairing, device_id.as_deref()) {
            self.emit(&m);
        }
    }

    fn handle_event(&self, event: &str, payload: &Value) {
        let (msgs, signal) = self.0.mapper.lock().unwrap().map(event, payload);
        for m in &msgs {
            self.emit(m);
        }
        match signal {
            TurnSignal::None => {}
            TurnSignal::Final => {
                self.0.turn.send_if_modified(|t| {
                    let pending = *t == Turn::Pending;
                    if pending {
                        *t = Turn::Done;
                    }
                    pending
                });
            }
            TurnSignal::Error(e) => {
                self.0.turn.send_if_modified(|t| {
                    let pending = *t == Turn::Pending;
                    if pending {
                        *t = Turn::Failed(e.clone());
                    }
                    pending
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delta(s: &str) -> AgentMessage {
        AgentMessage::ModelOutput {
            text_delta: Some(s.into()),
            full_text: None,
        }
    }

    #[test]
    fn cumulative_deltas() {
        let mut m = ChatEventMapper::new(Box::new(|| "uuid".into()));
        let ev = |state: &str, text: &str| json!({"state": state, "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}});
        assert_eq!(m.map("chat", &ev("delta", "He")).0, vec![delta("He")]);
        assert_eq!(m.map("chat", &ev("delta", "He😀l")).0, vec![delta("😀l")]);
        assert_eq!(m.map("chat", &ev("delta", "He😀l")).0, vec![]);
        let (out, sig) = m.map("chat", &ev("final", "He😀llo"));
        assert_eq!(
            out,
            vec![delta("lo"), AgentMessage::status(AgentStatus::Idle)]
        );
        assert_eq!(sig, TurnSignal::Final);
        assert_eq!(m.map("chat", &ev("final", "x")).0[0], delta("x"));
        assert_eq!(m.map("other", &ev("delta", "x")).0, vec![]);
        let (out, _) = m.map("chat", &json!({"state": "tool"}));
        assert_eq!(
            out,
            vec![AgentMessage::ToolCall {
                tool_name: "unknown".into(),
                args: Map::new(),
                call_id: "uuid".into()
            }]
        );
    }

    #[test]
    fn text_extraction() {
        assert_eq!(extract_text_from_message(None), "");
        assert_eq!(
            extract_text_from_message(Some(&json!({"content": "plain"}))),
            "plain"
        );
        assert_eq!(
            extract_text_from_message(Some(
                &json!({"content": [{"type": "text", "text": "a"}, {"type": "image"}, {"type": "text", "text": ""}, {"type": "text", "text": "b"}]})
            )),
            "ab"
        );
    }
}
