//! `agent/core/AgentMessage.ts` / `AgentBackend.ts`: the backend-agnostic messages an agent
//! backend emits. Serializes to exactly the TS object shapes (`type` tag, camelCase fields,
//! `undefined` fields omitted).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// `AgentStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentStatus {
    Starting,
    Running,
    Idle,
    Stopped,
    Error,
}

impl AgentStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Idle => "idle",
            Self::Stopped => "stopped",
            Self::Error => "error",
        }
    }
}

/// The TS `AgentMessage` union.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum AgentMessage {
    #[serde(rename = "model-output", rename_all = "camelCase")]
    ModelOutput {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text_delta: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        full_text: Option<String>,
    },
    #[serde(rename = "status")]
    Status {
        status: AgentStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    #[serde(rename = "tool-call", rename_all = "camelCase")]
    ToolCall {
        tool_name: String,
        args: Map<String, Value>,
        call_id: String,
    },
    /// `result: unknown`; `None` = `undefined` (key omitted), `Some(Null)` = `null`.
    #[serde(rename = "tool-result", rename_all = "camelCase")]
    ToolResult {
        tool_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        call_id: String,
    },
    #[serde(rename = "permission-request")]
    PermissionRequest {
        id: String,
        reason: String,
        payload: Value,
    },
    #[serde(rename = "permission-response")]
    PermissionResponse { id: String, approved: bool },
    #[serde(rename = "fs-edit")]
    FsEdit {
        description: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diff: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    #[serde(rename = "terminal-output")]
    TerminalOutput { data: String },
    #[serde(rename = "event")]
    Event { name: String, payload: Value },
    #[serde(rename = "token-count")]
    TokenCount(Map<String, Value>),
    #[serde(rename = "exec-approval-request")]
    ExecApprovalRequest {
        call_id: String,
        #[serde(flatten)]
        rest: Map<String, Value>,
    },
    #[serde(rename = "patch-apply-begin")]
    PatchApplyBegin {
        call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auto_approved: Option<bool>,
        changes: Map<String, Value>,
    },
    #[serde(rename = "patch-apply-end")]
    PatchApplyEnd {
        call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stdout: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stderr: Option<String>,
        success: bool,
    },
}

impl AgentMessage {
    pub fn status(status: AgentStatus) -> Self {
        AgentMessage::Status {
            status,
            detail: None,
        }
    }

    pub fn status_detail(status: AgentStatus, detail: impl Into<String>) -> Self {
        AgentMessage::Status {
            status,
            detail: Some(detail.into()),
        }
    }

    pub fn event(name: impl Into<String>, payload: Value) -> Self {
        AgentMessage::Event {
            name: name.into(),
            payload,
        }
    }

    /// The `type` discriminator.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::ModelOutput { .. } => "model-output",
            Self::Status { .. } => "status",
            Self::ToolCall { .. } => "tool-call",
            Self::ToolResult { .. } => "tool-result",
            Self::PermissionRequest { .. } => "permission-request",
            Self::PermissionResponse { .. } => "permission-response",
            Self::FsEdit { .. } => "fs-edit",
            Self::TerminalOutput { .. } => "terminal-output",
            Self::Event { .. } => "event",
            Self::TokenCount(_) => "token-count",
            Self::ExecApprovalRequest { .. } => "exec-approval-request",
            Self::PatchApplyBegin { .. } => "patch-apply-begin",
            Self::PatchApplyEnd { .. } => "patch-apply-end",
        }
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).expect("AgentMessage serializes")
    }
}

/// `getMessageText`.
pub fn message_text(text_delta: Option<&str>, full_text: Option<&str>) -> String {
    text_delta.or(full_text).unwrap_or_default().to_owned()
}

/// `McpServerConfig` (stdio).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct McpServerConfig {
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn shapes() {
        assert_eq!(
            AgentMessage::ModelOutput {
                text_delta: Some("x".into()),
                full_text: None
            }
            .to_value(),
            json!({"type": "model-output", "textDelta": "x"})
        );
        assert_eq!(
            AgentMessage::ToolResult {
                tool_name: "t".into(),
                result: None,
                call_id: "c".into()
            }
            .to_value(),
            json!({"type": "tool-result", "toolName": "t", "callId": "c"})
        );
        assert_eq!(
            AgentMessage::ToolResult {
                tool_name: "t".into(),
                result: Some(Value::Null),
                call_id: "c".into()
            }
            .to_value(),
            json!({"type": "tool-result", "toolName": "t", "result": null, "callId": "c"})
        );
        let mut tc = Map::new();
        tc.insert("input".into(), json!(1));
        assert_eq!(
            AgentMessage::TokenCount(tc).to_value(),
            json!({"type": "token-count", "input": 1})
        );
        let v = json!({"type": "exec-approval-request", "call_id": "a", "command": "ls"});
        let m: AgentMessage = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(m.to_value(), v);
    }
}
