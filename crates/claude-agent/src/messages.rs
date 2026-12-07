//! Typed SDK messages (TS `SDKMessage`, 32 variants). Every struct keeps unknown fields in
//! `extra`, and unknown types/subtypes land in `Unknown` / `SystemMessage::Other`, so nothing
//! the CLI sends is lost.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiMessage {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    pub role: String,
    pub content: Content,
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub usage: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Message content: a string or content blocks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Content {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ContentBlock {
    #[serde(rename = "text")]
    Text {
        text: String,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    #[serde(rename = "thinking")]
    Thinking {
        thinking: String,
        #[serde(default)]
        signature: Option<String>,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    #[serde(rename = "redacted_thinking")]
    RedactedThinking { data: String },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: Value,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        tool_use_id: String,
        #[serde(default)]
        content: Value,
        #[serde(default)]
        is_error: Option<bool>,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    #[serde(rename = "image")]
    Image {
        source: Value,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    #[serde(untagged)]
    Other(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssistantMessage {
    pub message: ApiMessage,
    pub parent_tool_use_id: Option<String>,
    #[serde(default)]
    pub error: Option<Value>,
    #[serde(default)]
    pub uuid: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserMessage {
    pub message: ApiMessage,
    #[serde(default)]
    pub parent_tool_use_id: Option<String>,
    #[serde(rename = "isSynthetic", default)]
    pub is_synthetic: Option<bool>,
    #[serde(default)]
    pub tool_use_result: Option<Value>,
    #[serde(rename = "isReplay", default)]
    pub is_replay: Option<bool>,
    #[serde(default)]
    pub uuid: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `result` (subtype `success` or one of the `error_*` subtypes).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResultMessage {
    pub subtype: String,
    #[serde(default)]
    pub duration_ms: Option<f64>,
    #[serde(default)]
    pub duration_api_ms: Option<f64>,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default)]
    pub num_turns: Option<u64>,
    #[serde(default)]
    pub result: Option<String>,
    #[serde(default)]
    pub errors: Option<Vec<String>>,
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub total_cost_usd: Option<f64>,
    #[serde(default)]
    pub usage: Option<Value>,
    #[serde(rename = "modelUsage", default)]
    pub model_usage: Option<Value>,
    #[serde(default)]
    pub permission_denials: Option<Value>,
    #[serde(default)]
    pub structured_output: Option<Value>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub uuid: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ResultMessage {
    /// TS: the error text used for exit errors (`result` for success-subtype errors, else `errors`).
    pub fn error_text(&self) -> Option<String> {
        if !self.is_error {
            return None;
        }
        Some(if self.subtype == "success" { self.result.clone().unwrap_or_default() } else { self.errors.clone().unwrap_or_default().join("; ") })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InitMessage {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(rename = "permissionMode", default)]
    pub permission_mode: Option<String>,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub mcp_servers: Vec<Value>,
    #[serde(default)]
    pub slash_commands: Vec<String>,
    #[serde(default)]
    pub skills: Vec<Value>,
    #[serde(default)]
    pub agents: Option<Vec<String>>,
    #[serde(default)]
    pub claude_code_version: Option<String>,
    #[serde(rename = "apiKeySource", default)]
    pub api_key_source: Option<String>,
    #[serde(default)]
    pub output_style: Option<String>,
    #[serde(default)]
    pub uuid: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `system` messages by subtype. Fields beyond the discriminator live in the map.
#[derive(Debug, Clone, PartialEq)]
pub enum SystemMessage {
    Init(Box<InitMessage>),
    CompactBoundary(Map<String, Value>),
    Status(Map<String, Value>),
    ApiRetry(Map<String, Value>),
    LocalCommandOutput(Map<String, Value>),
    HookStarted(Map<String, Value>),
    HookProgress(Map<String, Value>),
    HookResponse(Map<String, Value>),
    PluginInstall(Map<String, Value>),
    TaskNotification(Map<String, Value>),
    TaskStarted(Map<String, Value>),
    TaskUpdated(Map<String, Value>),
    TaskProgress(Map<String, Value>),
    ThinkingTokens(Map<String, Value>),
    SessionStateChanged(Map<String, Value>),
    CommandsChanged(Map<String, Value>),
    Notification(Map<String, Value>),
    FilesPersisted(Map<String, Value>),
    MemoryRecall(Map<String, Value>),
    ElicitationComplete(Map<String, Value>),
    PermissionDenied(Map<String, Value>),
    MirrorError(Map<String, Value>),
    Other { subtype: String, fields: Map<String, Value> },
}

#[derive(Debug, Clone, PartialEq)]
pub enum SdkMessage {
    Assistant(Box<AssistantMessage>),
    User(Box<UserMessage>),
    Result(Box<ResultMessage>),
    System(SystemMessage),
    /// `stream_event` (partial assistant message, with `includePartialMessages`).
    StreamEvent(Map<String, Value>),
    ToolProgress(Map<String, Value>),
    AuthStatus(Map<String, Value>),
    ToolUseSummary(Map<String, Value>),
    RateLimitEvent(Map<String, Value>),
    PromptSuggestion(Map<String, Value>),
    /// Anything else (or a known type that failed to parse), verbatim.
    Unknown(Value),
}

impl SdkMessage {
    pub fn parse(v: Value) -> SdkMessage {
        let ty = v.get("type").and_then(Value::as_str).unwrap_or_default().to_owned();
        let obj = |v: &Value| v.as_object().cloned().unwrap_or_default();
        let typed = |v: &Value| -> Option<SdkMessage> {
            Some(match ty.as_str() {
                "assistant" => SdkMessage::Assistant(Box::new(serde_json::from_value(strip_type(v)).ok()?)),
                "user" => SdkMessage::User(Box::new(serde_json::from_value(strip_type(v)).ok()?)),
                "result" => SdkMessage::Result(Box::new(serde_json::from_value(strip_type(v)).ok()?)),
                "system" => {
                    let sub = v.get("subtype").and_then(Value::as_str).unwrap_or_default().to_owned();
                    let mut m = obj(v);
                    m.remove("type");
                    m.remove("subtype");
                    SdkMessage::System(match sub.as_str() {
                        "init" => SystemMessage::Init(Box::new(serde_json::from_value(Value::Object(m)).ok()?)),
                        "compact_boundary" => SystemMessage::CompactBoundary(m),
                        "status" => SystemMessage::Status(m),
                        "api_retry" => SystemMessage::ApiRetry(m),
                        "local_command_output" => SystemMessage::LocalCommandOutput(m),
                        "hook_started" => SystemMessage::HookStarted(m),
                        "hook_progress" => SystemMessage::HookProgress(m),
                        "hook_response" => SystemMessage::HookResponse(m),
                        "plugin_install" => SystemMessage::PluginInstall(m),
                        "task_notification" => SystemMessage::TaskNotification(m),
                        "task_started" => SystemMessage::TaskStarted(m),
                        "task_updated" => SystemMessage::TaskUpdated(m),
                        "task_progress" => SystemMessage::TaskProgress(m),
                        "thinking_tokens" => SystemMessage::ThinkingTokens(m),
                        "session_state_changed" => SystemMessage::SessionStateChanged(m),
                        "commands_changed" => SystemMessage::CommandsChanged(m),
                        "notification" => SystemMessage::Notification(m),
                        "files_persisted" => SystemMessage::FilesPersisted(m),
                        "memory_recall" => SystemMessage::MemoryRecall(m),
                        "elicitation_complete" => SystemMessage::ElicitationComplete(m),
                        "permission_denied" => SystemMessage::PermissionDenied(m),
                        "mirror_error" => SystemMessage::MirrorError(m),
                        _ => SystemMessage::Other { subtype: sub, fields: m },
                    })
                }
                "stream_event" => SdkMessage::StreamEvent(obj(v)),
                "tool_progress" => SdkMessage::ToolProgress(obj(v)),
                "auth_status" => SdkMessage::AuthStatus(obj(v)),
                "tool_use_summary" => SdkMessage::ToolUseSummary(obj(v)),
                "rate_limit_event" => SdkMessage::RateLimitEvent(obj(v)),
                "prompt_suggestion" => SdkMessage::PromptSuggestion(obj(v)),
                _ => return None,
            })
        };
        typed(&v).unwrap_or(SdkMessage::Unknown(v))
    }

    /// `session_id`, when the message carries one.
    pub fn session_id(&self) -> Option<&str> {
        match self {
            SdkMessage::Assistant(m) => m.session_id.as_deref(),
            SdkMessage::User(m) => m.session_id.as_deref(),
            SdkMessage::Result(m) => m.session_id.as_deref(),
            SdkMessage::System(SystemMessage::Init(m)) => m.session_id.as_deref(),
            _ => None,
        }
    }
}

fn strip_type(v: &Value) -> Value {
    let mut v = v.clone();
    if let Some(o) = v.as_object_mut() {
        o.remove("type");
    }
    v
}
