//! `agent/adapters/MessageAdapter.ts` + `MobileMessageFormat.ts`: [`AgentMessage`] -> the
//! normalized mobile payload (`NormalizedMobilePayload`) wrapped as an agent message.

use serde_json::{json, Map, Value};

use crate::message::AgentMessage;

/// `MobileAgentType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MobileAgentType {
    Gemini,
    Codex,
    Claude,
    Opencode,
}

impl MobileAgentType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gemini => "gemini",
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Opencode => "opencode",
        }
    }
}

/// `MobileSessionEvent`.
pub fn mobile_session_event_ready() -> Value {
    json!({"type": "ready"})
}

/// `MessageAdapterConfig` / `MessageAdapter`.
#[derive(Debug, Clone, Copy)]
pub struct MessageAdapter {
    pub agent_type: MobileAgentType,
    pub include_raw: bool,
}

impl MessageAdapter {
    pub fn new(agent_type: MobileAgentType) -> Self {
        Self {
            agent_type,
            include_raw: false,
        }
    }

    /// `toMobile(msg)`: `{role:'agent', content:{type, data}, meta:{sentFrom:'cli'}}`.
    pub fn to_mobile(&self, msg: &AgentMessage) -> Value {
        json!({"role": "agent", "content": {"type": self.agent_type.as_str(), "data": self.normalize(msg)}, "meta": {"sentFrom": "cli"}})
    }

    /// `normalize(msg)`. Keys whose TS value is `undefined` are omitted.
    pub fn normalize(&self, msg: &AgentMessage) -> Value {
        let mut o = Map::new();
        o.insert("type".into(), json!(msg.kind()));
        if self.include_raw {
            o.insert("_raw".into(), msg.to_value());
        }
        let mut put = |k: &str, v: Option<Value>| {
            if let Some(v) = v {
                o.insert(k.into(), v);
            }
        };
        let s = |x: &Option<String>| x.as_ref().map(|v| json!(v));
        match msg {
            AgentMessage::ModelOutput {
                text_delta,
                full_text,
            } => put("text", s(text_delta).or(s(full_text))),
            AgentMessage::Status { status, detail } => {
                put("status", Some(json!(status.as_str())));
                put("statusDetail", s(detail));
            }
            AgentMessage::ToolCall {
                tool_name,
                args,
                call_id,
            } => {
                put("toolName", Some(json!(tool_name)));
                put("toolArgs", Some(Value::Object(args.clone())));
                put("toolCallId", Some(json!(call_id)));
            }
            AgentMessage::ToolResult {
                tool_name,
                result,
                call_id,
            } => {
                put("toolName", Some(json!(tool_name)));
                put("toolResult", result.clone());
                put("toolCallId", Some(json!(call_id)));
            }
            AgentMessage::PermissionRequest {
                id,
                reason,
                payload,
            } => {
                put("permissionId", Some(json!(id)));
                put("permissionReason", Some(json!(reason)));
                put("permissionPayload", Some(payload.clone()));
            }
            AgentMessage::PermissionResponse { id, approved } => {
                put("permissionId", Some(json!(id)));
                put("permissionApproved", Some(json!(approved)));
            }
            AgentMessage::FsEdit {
                description,
                diff,
                path,
            } => {
                put("editDescription", Some(json!(description)));
                put("editDiff", s(diff));
                put("editPath", s(path));
            }
            AgentMessage::TerminalOutput { data } => put("terminalData", Some(json!(data))),
            AgentMessage::Event { name, payload } => {
                put("eventName", Some(json!(name)));
                put("eventPayload", Some(payload.clone()));
            }
            AgentMessage::TokenCount(_) => put("tokenCount", Some(msg.to_value())),
            AgentMessage::ExecApprovalRequest { call_id, .. } => {
                put("toolCallId", Some(json!(call_id)));
                put("toolName", Some(json!("exec")));
                put("toolArgs", Some(msg.to_value()));
            }
            AgentMessage::PatchApplyBegin {
                call_id,
                auto_approved,
                changes,
            } => {
                put("toolCallId", Some(json!(call_id)));
                put("toolName", Some(json!("patch")));
                let mut args = Map::new();
                args.insert("changes".into(), Value::Object(changes.clone()));
                if let Some(a) = auto_approved {
                    args.insert("autoApproved".into(), json!(a));
                }
                put("toolArgs", Some(Value::Object(args)));
            }
            AgentMessage::PatchApplyEnd {
                call_id,
                stdout,
                stderr,
                success,
            } => {
                put("toolCallId", Some(json!(call_id)));
                let mut r = Map::new();
                r.insert("success".into(), json!(success));
                if let Some(x) = stdout {
                    r.insert("stdout".into(), json!(x));
                }
                if let Some(x) = stderr {
                    r.insert("stderr".into(), json!(x));
                }
                put("toolResult", Some(Value::Object(r)));
            }
        }
        Value::Object(o)
    }
}

/// `createMessageAdapter(agentType, options)`.
pub fn create_message_adapter(agent_type: MobileAgentType, include_raw: bool) -> MessageAdapter {
    MessageAdapter {
        agent_type,
        include_raw,
    }
}
