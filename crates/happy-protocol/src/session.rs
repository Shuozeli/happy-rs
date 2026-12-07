//! Session protocol envelopes (`happy-wire/src/sessionProtocol.ts`).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::cuid2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionRole {
    User,
    Agent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TurnEndStatus {
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileImage {
    pub width: serde_json::Number,
    pub height: serde_json::Number,
    /// Required in the wire schema for envelopes; optional on inbound app file events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbhash: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t")]
pub enum SessionEvent {
    #[serde(rename = "text")]
    Text {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thinking: Option<bool>,
    },
    #[serde(rename = "service")]
    Service { text: String },
    #[serde(rename = "tool-call-start")]
    ToolCallStart { call: String, name: String, title: String, description: String, args: Map<String, Value> },
    #[serde(rename = "tool-call-end")]
    ToolCallEnd { call: String },
    #[serde(rename = "file")]
    File {
        #[serde(rename = "ref")]
        reference: String,
        name: String,
        size: u64,
        #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image: Option<FileImage>,
    },
    #[serde(rename = "turn-start")]
    TurnStart {},
    #[serde(rename = "start")]
    Start {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    #[serde(rename = "turn-end")]
    TurnEnd { status: TurnEndStatus },
    #[serde(rename = "stop")]
    Stop {},
}

impl SessionEvent {
    pub fn tag(&self) -> &'static str {
        match self {
            SessionEvent::Text { .. } => "text",
            SessionEvent::Service { .. } => "service",
            SessionEvent::ToolCallStart { .. } => "tool-call-start",
            SessionEvent::ToolCallEnd { .. } => "tool-call-end",
            SessionEvent::File { .. } => "file",
            SessionEvent::TurnStart {} => "turn-start",
            SessionEvent::Start { .. } => "start",
            SessionEvent::TurnEnd { .. } => "turn-end",
            SessionEvent::Stop {} => "stop",
        }
    }

    pub fn text(text: impl Into<String>) -> Self {
        SessionEvent::Text { text: text.into(), thinking: None }
    }
}

/// Token usage; unknown keys pass through (zod `.passthrough()`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SessionUsage {
    pub input_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<u64>,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionEnvelope {
    pub id: String,
    pub time: i64,
    pub role: SessionRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<SessionUsage>,
    pub ev: SessionEvent,
}

/// Optional fields for [`create_envelope`] (TS `CreateEnvelopeOptions`). Empty strings are treated
/// as absent, like the TS truthiness checks.
#[derive(Debug, Clone, Default)]
pub struct EnvelopeOptions {
    pub id: Option<String>,
    pub time: Option<i64>,
    pub turn: Option<String>,
    pub subagent: Option<String>,
    pub claude_uuid: Option<String>,
    pub codex_item_id: Option<String>,
    pub usage: Option<SessionUsage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvelopeError(pub String);

impl std::fmt::Display for EnvelopeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for EnvelopeError {}

/// TS `createEnvelope(role, ev, opts)`, including the schema's refinements.
pub fn create_envelope(role: SessionRole, ev: SessionEvent, opts: EnvelopeOptions) -> Result<SessionEnvelope, EnvelopeError> {
    let nz = |s: Option<String>| s.filter(|s| !s.is_empty());
    let env = SessionEnvelope {
        id: opts.id.unwrap_or_else(cuid2::create_id),
        time: opts.time.unwrap_or_else(now_ms),
        role,
        turn: nz(opts.turn),
        subagent: nz(opts.subagent),
        claude_uuid: nz(opts.claude_uuid),
        codex_item_id: nz(opts.codex_item_id),
        usage: opts.usage,
        ev,
    };
    env.validate()?;
    Ok(env)
}

impl SessionEnvelope {
    /// The zod refinements on `sessionEnvelopeSchema`.
    pub fn validate(&self) -> Result<(), EnvelopeError> {
        if let Some(s) = &self.subagent {
            if !cuid2::is_cuid(s) {
                return Err(EnvelopeError("subagent must be a cuid2 value".into()));
            }
        }
        if self.claude_uuid.as_deref() == Some("") || self.codex_item_id.as_deref() == Some("") {
            return Err(EnvelopeError("claudeUuid/codexItemId must be non-empty".into()));
        }
        let agent_only = matches!(self.ev, SessionEvent::Service { .. } | SessionEvent::Start { .. } | SessionEvent::Stop {});
        if agent_only && self.role != SessionRole::Agent {
            let what = if matches!(self.ev, SessionEvent::Service { .. }) { "service" } else { self.ev.tag() };
            return Err(EnvelopeError(format!("{what} events must use role \"agent\"")));
        }
        Ok(())
    }
}

/// `Date.now()`.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64
}
