//! `codexAppServerTypes.ts`: the enums of the app-server protocol the integration uses, plus a
//! few JavaScript-semantics helpers shared by the ported modules.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalPolicy {
    #[serde(rename = "untrusted")]
    Untrusted,
    #[serde(rename = "on-failure")]
    OnFailure,
    #[serde(rename = "on-request")]
    OnRequest,
    #[serde(rename = "never")]
    Never,
}

impl ApprovalPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Untrusted => "untrusted",
            Self::OnFailure => "on-failure",
            Self::OnRequest => "on-request",
            Self::Never => "never",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SandboxMode {
    #[serde(rename = "read-only")]
    ReadOnly,
    #[serde(rename = "workspace-write")]
    WorkspaceWrite,
    #[serde(rename = "danger-full-access")]
    DangerFullAccess,
}

impl SandboxMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::DangerFullAccess => "danger-full-access",
        }
    }

    /// `turn/start` takes the camelCase `sandboxPolicy` object.
    pub fn turn_policy(self) -> Value {
        let t = match self {
            Self::WorkspaceWrite => "workspaceWrite",
            Self::DangerFullAccess => "dangerFullAccess",
            Self::ReadOnly => "readOnly",
        };
        serde_json::json!({ "type": t })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
}

impl ReasoningEffort {
    pub const ALL: [ReasoningEffort; 6] = [Self::None, Self::Minimal, Self::Low, Self::Medium, Self::High, Self::Xhigh];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|e| e.as_str() == s)
    }
}

/// `ReviewDecision`: what an approval handler answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewDecision {
    Approved,
    ApprovedForSession,
    Denied,
    Abort,
    /// `{ approved_execpolicy_amendment: { proposed_execpolicy_amendment: [...] } }`
    ApprovedExecpolicyAmendment(Vec<String>),
}

impl ReviewDecision {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::ApprovedForSession => "approved_for_session",
            Self::Denied => "denied",
            Self::Abort => "abort",
            Self::ApprovedExecpolicyAmendment(_) => "approved_execpolicy_amendment",
        }
    }

    pub fn parse(v: &Value) -> Option<Self> {
        match v.as_str()? {
            "approved" => Some(Self::Approved),
            "approved_for_session" => Some(Self::ApprovedForSession),
            "denied" => Some(Self::Denied),
            "abort" => Some(Self::Abort),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// JS helpers

/// `typeof v === 'string' && v.length > 0 ? v : null` (`stringOrNull`).
pub fn non_empty(v: Option<&Value>) -> Option<&str> {
    match v {
        Some(Value::String(s)) if !s.is_empty() => Some(s),
        _ => None,
    }
}

/// `String(v)` for a JSON value (`None` = `undefined`).
pub fn js_string(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => match n.as_i64() {
            Some(i) => i.to_string(),
            None => happy_protocol::djson::js_number(n.as_f64().unwrap_or(f64::NAN)),
        },
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a.iter().map(|v| if v.is_null() { String::new() } else { js_string(Some(v)) }).collect::<Vec<_>>().join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
    }
}

/// `v && typeof v === 'object' && !Array.isArray(v)`.
pub fn as_record(v: Option<&Value>) -> Option<&Map<String, Value>> {
    v.and_then(Value::as_object)
}

/// ECMAScript array-index property name (canonical decimal `0..=2^32-2`).
fn array_index(k: &str) -> Option<u32> {
    if k.is_empty() || (k.len() > 1 && k.starts_with('0')) || !k.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    k.parse::<u32>().ok().filter(|i| *i != u32::MAX)
}

/// `Object.entries(obj)` order: integer-like keys ascending, then the rest in insertion order.
pub fn js_entries(m: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut idx: Vec<(u32, &String, &Value)> = Vec::new();
    let mut rest = Vec::new();
    for (k, v) in m {
        match array_index(k) {
            Some(i) => idx.push((i, k, v)),
            None => rest.push((k, v)),
        }
    }
    idx.sort_by_key(|(i, _, _)| *i);
    idx.into_iter().map(|(_, k, v)| (k, v)).chain(rest).collect()
}

/// A JS `Record<string, string>` built by assignment: same ordering rules as [`js_entries`].
#[derive(Debug, Clone, Default)]
pub struct JsRecord(indexmap::IndexMap<String, String>);

impl JsRecord {
    pub fn set(&mut self, k: &str, v: String) {
        self.0.insert(k.to_owned(), v);
    }

    pub fn get(&self, k: &str) -> Option<&String> {
        self.0.get(k)
    }

    pub fn entries(&self) -> Vec<(&String, &String)> {
        let mut idx: Vec<(u32, &String, &String)> = Vec::new();
        let mut rest = Vec::new();
        for (k, v) in &self.0 {
            match array_index(k) {
                Some(i) => idx.push((i, k, v)),
                None => rest.push((k, v)),
            }
        }
        idx.sort_by_key(|(i, _, _)| *i);
        idx.into_iter().map(|(_, k, v)| (k, v)).chain(rest).collect()
    }

    pub fn values(&self) -> Vec<String> {
        self.entries().into_iter().map(|(_, v)| v.clone()).collect()
    }
}

/// `{ ...src }` restricted to keys present in `src` (copies JSON `null` but not absent keys).
pub fn copy_present(dst: &mut Map<String, Value>, key: &str, src: &Map<String, Value>, src_key: &str) {
    if let Some(v) = src.get(src_key) {
        dst.insert(key.to_owned(), v.clone());
    }
}

/// Process-wide debug logging (stderr, only with `DEBUG` set) — the TS logger writes a file.
pub fn debug_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DEBUG").is_some())
}

#[macro_export]
macro_rules! debug {
    ($($t:tt)*) => {
        if $crate::types::debug_enabled() {
            eprintln!("[happy-codex] {}", format!($($t)*));
        }
    };
}
