//! Decrypted message bodies and server update containers
//! (`happy-wire/src/{messages,legacyProtocol,messageMeta}.ts`, `happy-cli/src/api/types.ts`).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::nullable::Nullable;
use crate::session::{SessionEnvelope, SessionEvent};

/// Per-message settings sent by the app. `Nullable::Null` means "reset to default".
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Nullable::is_absent")]
    pub model: Nullable<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Nullable::is_absent")]
    pub fallback_model: Nullable<String>,
    #[serde(default, skip_serializing_if = "Nullable::is_absent")]
    pub custom_system_prompt: Nullable<String>,
    #[serde(default, skip_serializing_if = "Nullable::is_absent")]
    pub append_system_prompt: Nullable<String>,
    #[serde(default, skip_serializing_if = "Nullable::is_absent")]
    pub allowed_tools: Nullable<Vec<String>>,
    #[serde(default, skip_serializing_if = "Nullable::is_absent")]
    pub disallowed_tools: Nullable<Vec<String>>,
    #[serde(default, skip_serializing_if = "Nullable::is_absent")]
    pub effort: Nullable<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_text: Option<String>,
}

impl MessageMeta {
    pub fn from_cli() -> Self {
        Self { sent_from: Some("cli".into()), ..Default::default() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename = "text")]
pub struct TextContent {
    pub text: String,
}

/// `{role:'user', content:{type:'text', text}, localKey?, meta?}`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserMessage {
    pub content: TextContent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<MessageMeta>,
}

/// `{role:'agent', content:{type, ...passthrough}, meta?}`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentMessage {
    pub content: AgentContent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<MessageMeta>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentContent {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(flatten)]
    pub rest: Map<String, Value>,
}

/// `{role:'session', content: SessionEnvelope, meta?}`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionProtocolMessage {
    pub content: SessionEnvelope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<MessageMeta>,
}

/// happy-wire `MessageContentSchema`: discriminated by `role`.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub enum MessageContent {
    User(UserMessage),
    Agent(AgentMessage),
    Session(SessionProtocolMessage),
}

impl MessageContent {
    /// What the CLI posts for agent output: role session + `meta.sentFrom = 'cli'` (apiSession.ts:781-791).
    pub fn cli_envelope(envelope: SessionEnvelope) -> Self {
        MessageContent::Session(SessionProtocolMessage { content: envelope, meta: Some(MessageMeta::from_cli()) })
    }

    /// Legacy `{role:'agent', content:{id, type:'event', data}}` with no meta (apiSession.ts:832-850).
    pub fn legacy_event(event: LegacyEvent) -> Self {
        let mut rest = Map::new();
        rest.insert("id".into(), Value::String(uuid::Uuid::new_v4().to_string()));
        rest.insert("data".into(), serde_json::to_value(event).unwrap());
        MessageContent::Agent(AgentMessage { content: AgentContent { kind: "event".into(), rest }, meta: None })
    }
}

/// Payload of a legacy `event` agent message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum LegacyEvent {
    #[serde(rename = "switch")]
    Switch { mode: String },
    #[serde(rename = "message")]
    Message { message: String },
    #[serde(rename = "permission-mode-changed")]
    PermissionModeChanged { mode: String },
    #[serde(rename = "ready")]
    Ready {},
}

/// What the app can send to a session: user text, or a file event in the app's
/// `{role:'session', content:{type:'session', data:{...}}}` wrapper (api/types.ts FileEventMessage).
#[derive(Debug, Clone, PartialEq)]
pub enum Inbound {
    User(UserMessage),
    File(InboundFile),
    /// Anything else (agent echoes, envelopes, unknown): routed as raw.
    Other(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InboundFile {
    pub id: String,
    pub time: i64,
    /// File event (`ev.t == 'file'`).
    pub ev: SessionEvent,
}

impl Inbound {
    /// Route a decrypted message body like `apiSession.ts:551-579`.
    pub fn classify(body: Value) -> Self {
        match body.get("role").and_then(Value::as_str) {
            Some("user") => match serde_json::from_value::<MessageContent>(body.clone()) {
                Ok(MessageContent::User(u)) => Inbound::User(u),
                _ => Inbound::Other(body),
            },
            Some("session") if body["content"]["type"] == "session" && body["content"]["data"]["role"] == "user" => {
                match serde_json::from_value::<InboundFile>(body["content"]["data"].clone()) {
                    Ok(f) if matches!(f.ev, SessionEvent::File { .. }) => Inbound::File(f),
                    _ => Inbound::Other(body),
                }
            }
            _ => Inbound::Other(body),
        }
    }
}

/// `{t:'encrypted', c}`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename = "encrypted")]
pub struct EncryptedContent {
    pub c: String,
}

/// A stored message (v3 fetch result, `new-message` update).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMessage {
    pub id: String,
    pub seq: u64,
    #[serde(default)]
    pub local_id: Option<String>,
    pub content: EncryptedContent,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Versioned<T> {
    pub version: u64,
    pub value: T,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t")]
pub enum UpdateBody {
    #[serde(rename = "new-message")]
    NewMessage { sid: String, message: SessionMessage },
    #[serde(rename = "update-session")]
    UpdateSession {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metadata: Option<Versioned<String>>,
        #[serde(rename = "agentState", default, skip_serializing_if = "Option::is_none")]
        agent_state: Option<Versioned<Option<String>>>,
    },
    #[serde(rename = "update-machine")]
    UpdateMachine {
        #[serde(rename = "machineId")]
        machine_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metadata: Option<Versioned<String>>,
        #[serde(rename = "daemonState", default, skip_serializing_if = "Option::is_none")]
        daemon_state: Option<Versioned<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active: Option<bool>,
        #[serde(rename = "activeAt", default, skip_serializing_if = "Option::is_none")]
        active_at: Option<i64>,
    },
}

/// The `update` socket event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateContainer {
    pub id: String,
    pub seq: u64,
    pub body: Value,
    pub created_at: i64,
}

impl UpdateContainer {
    /// Typed body; `None` for update kinds this crate does not know (forward compatible).
    pub fn typed_body(&self) -> Option<UpdateBody> {
        serde_json::from_value(self.body.clone()).ok()
    }
}

const TASK_OPEN: &str = "<task-notification>";
const TASK_CLOSE: &str = "</task-notification>";

fn leading_task_notification_end(text: &str) -> Option<usize> {
    if !text.starts_with(TASK_OPEN) {
        return None;
    }
    let (mut depth, mut cursor) = (1, TASK_OPEN.len());
    while depth > 0 {
        let next_close = text[cursor..].find(TASK_CLOSE).map(|i| i + cursor)?;
        match text[cursor..].find(TASK_OPEN).map(|i| i + cursor) {
            Some(o) if o < next_close => {
                depth += 1;
                cursor = o + TASK_OPEN.len();
            }
            _ => {
                depth -= 1;
                cursor = next_close + TASK_CLOSE.len();
            }
        }
    }
    Some(cursor)
}

/// happy-wire `stripLeadingTaskNotificationWrappers`.
pub fn strip_leading_task_notification_wrappers(text: &str) -> String {
    let mut rest = js_trim_start(text);
    let mut stripped = false;
    while rest.starts_with(TASK_OPEN) {
        let Some(end) = leading_task_notification_end(rest) else { break };
        stripped = true;
        rest = js_trim_start(&rest[end..]);
    }
    if stripped { rest.to_owned() } else { text.to_owned() }
}

/// JS `String.prototype.trimStart` (whitespace + line terminators, incl. U+FEFF).
pub fn js_trim_start(s: &str) -> &str {
    s.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}
