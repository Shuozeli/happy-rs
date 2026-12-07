//! `daemon/types.ts` + `SpawnSessionOptions` / `SpawnSessionResult` from
//! `modules/common/registerCommonHandlers.ts`.

use std::collections::BTreeMap;

use serde_json::{json, Value};

/// JS truthiness of a JSON value.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

fn opt_str(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SpawnSessionOptions {
    pub machine_id: Option<String>,
    pub directory: String,
    pub session_id: Option<String>,
    /// TS default `true` applies only when the field is absent.
    pub approved_new_directory_creation: bool,
    /// Raw agent name (`None` = claude); unknown names produce the TS "Unsupported agent" error.
    pub agent: Option<String>,
    pub permission_mode: Option<String>,
    pub model_mode: Option<String>,
    pub effort_level: Option<String>,
    pub environment_variables: Option<BTreeMap<String, String>>,
    pub token: Option<String>,
    pub resume_claude_session_id: Option<String>,
    pub resume_codex_thread_id: Option<String>,
    pub parent_session_id: Option<String>,
    pub forked_from_message_id: Option<String>,
    pub is_side_chat: bool,
}

impl SpawnSessionOptions {
    /// Lenient decode of RPC params (TS destructures whatever arrives).
    pub fn from_json(v: &Value) -> Self {
        Self {
            machine_id: opt_str(v, "machineId"),
            directory: v.get("directory").and_then(Value::as_str).unwrap_or_default().to_owned(),
            session_id: opt_str(v, "sessionId"),
            approved_new_directory_creation: v.get("approvedNewDirectoryCreation").is_none_or(truthy),
            agent: v.get("agent").and_then(Value::as_str).map(str::to_owned),
            permission_mode: opt_str(v, "permissionMode"),
            model_mode: opt_str(v, "modelMode"),
            effort_level: opt_str(v, "effortLevel"),
            environment_variables: v.get("environmentVariables").and_then(Value::as_object).map(|m| m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect()),
            token: opt_str(v, "token"),
            resume_claude_session_id: opt_str(v, "resumeClaudeSessionId"),
            resume_codex_thread_id: opt_str(v, "resumeCodexThreadId"),
            parent_session_id: opt_str(v, "parentSessionId"),
            forked_from_message_id: opt_str(v, "forkedFromMessageId"),
            is_side_chat: v.get("isSideChat").is_some_and(truthy),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SpawnSessionResult {
    Success { session_id: String },
    RequestToApproveDirectoryCreation { directory: String },
    Error { error_message: String },
}

impl SpawnSessionResult {
    pub fn error(m: impl Into<String>) -> Self {
        Self::Error { error_message: m.into() }
    }

    /// The TS object shape (`{type:'success', sessionId}` etc.).
    pub fn to_json(&self) -> Value {
        match self {
            Self::Success { session_id } => json!({ "type": "success", "sessionId": session_id }),
            Self::RequestToApproveDirectoryCreation { directory } => json!({ "type": "requestToApproveDirectoryCreation", "directory": directory }),
            Self::Error { error_message } => json!({ "type": "error", "errorMessage": error_message }),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionEncryption {
    pub key: [u8; 32],
    /// `legacy` | `dataKey`
    pub variant: String,
    pub seq: u64,
    pub metadata_version: u64,
    pub agent_state_version: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TrackedSession {
    /// `daemon` | `happy directly - likely by user from terminal` | `persisted`
    pub started_by: String,
    pub happy_session_id: Option<String>,
    pub metadata: Option<Value>,
    pub encryption: Option<SessionEncryption>,
    pub pid: u32,
    /// TS `childProcess` present: we spawned (and reap) it.
    pub is_child: bool,
    pub directory_created: bool,
    pub message: Option<String>,
    /// `session:window`
    pub tmux_session_id: Option<String>,
}

impl TrackedSession {
    pub fn new(started_by: &str, pid: u32) -> Self {
        Self { started_by: started_by.into(), happy_session_id: None, metadata: None, encryption: None, pid, is_child: false, directory_created: false, message: None, tmux_session_id: None }
    }
}

pub const STARTED_BY_DAEMON: &str = "daemon";
pub const STARTED_BY_EXTERNAL: &str = "happy directly - likely by user from terminal";
pub const STARTED_BY_PERSISTED: &str = "persisted";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_decode() {
        let o = SpawnSessionOptions::from_json(&json!({"directory": "/w", "agent": "codex", "environmentVariables": {"A": "1", "B": 2}, "isSideChat": 1, "permissionMode": ""}));
        assert_eq!(o.directory, "/w");
        assert!(o.approved_new_directory_creation && o.is_side_chat);
        assert_eq!(o.agent.as_deref(), Some("codex"));
        assert_eq!(o.permission_mode, None);
        assert_eq!(o.environment_variables.unwrap().len(), 1);
        assert!(!SpawnSessionOptions::from_json(&json!({"directory": "/w", "approvedNewDirectoryCreation": false})).approved_new_directory_creation);
        assert!(!SpawnSessionOptions::from_json(&json!({"directory": "/w", "approvedNewDirectoryCreation": null})).approved_new_directory_creation);
    }

    #[test]
    fn result_shapes() {
        assert_eq!(SpawnSessionResult::Success { session_id: "s".into() }.to_json(), json!({"type": "success", "sessionId": "s"}));
        assert_eq!(SpawnSessionResult::RequestToApproveDirectoryCreation { directory: "/d".into() }.to_json(), json!({"type": "requestToApproveDirectoryCreation", "directory": "/d"}));
        assert_eq!(SpawnSessionResult::error("x").to_json(), json!({"type": "error", "errorMessage": "x"}));
    }
}
