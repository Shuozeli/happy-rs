//! `agent/transport/*`: agent-specific transport behaviour (timeouts, stdout filtering, stderr
//! error detection, tool-name heuristics). [`DefaultTransport`] and [`GeminiTransport`].

use std::collections::HashSet;

use serde_json::Value;

use crate::message::{AgentMessage, AgentStatus};

/// `ToolPattern` (+ Gemini's `ExtendedToolPattern` fields).
#[derive(Debug, Clone, PartialEq)]
pub struct ToolPattern {
    pub name: &'static str,
    pub patterns: &'static [&'static str],
    pub input_fields: &'static [&'static str],
    pub empty_input_default: bool,
}

/// `StderrContext`.
pub struct StderrContext<'a> {
    pub active_tool_calls: &'a HashSet<String>,
    pub has_active_investigation: bool,
}

/// `ToolNameContext`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ToolNameContext {
    pub recent_prompt_had_change_title: bool,
    pub tool_call_count_since_prompt: u64,
}

/// `StderrResult`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StderrResult {
    pub message: Option<AgentMessage>,
    pub suppress: Option<bool>,
}

/// `TransportHandler`. Every method the TS interface marks optional has the "not implemented"
/// default the call sites fall back to (`?? DEFAULT_...`).
pub trait TransportHandler: Send + Sync {
    fn agent_name(&self) -> &str;
    fn init_timeout_ms(&self) -> u64;
    /// `filterStdoutLine`: `None` drops the line.
    fn filter_stdout_line(&self, line: &str) -> Option<String> {
        Some(line.to_owned())
    }
    fn handle_stderr(&self, _text: &str, _ctx: &StderrContext<'_>) -> StderrResult {
        StderrResult::default()
    }
    fn tool_patterns(&self) -> &'static [ToolPattern];
    fn is_investigation_tool(&self, _tool_call_id: &str, _tool_kind: Option<&str>) -> bool {
        false
    }
    /// `None` = not implemented (callers use `DEFAULT_TOOL_CALL_TIMEOUT_MS`).
    fn tool_call_timeout_ms(&self, _tool_call_id: &str, _tool_kind: Option<&str>) -> Option<u64> {
        None
    }
    fn extract_tool_name_from_id(&self, _tool_call_id: &str) -> Option<String> {
        None
    }
    fn determine_tool_name(
        &self,
        tool_name: &str,
        _tool_call_id: &str,
        _input: &Value,
        _ctx: ToolNameContext,
    ) -> String {
        tool_name.to_owned()
    }
    /// `None` = not implemented (callers use `DEFAULT_IDLE_TIMEOUT_MS`).
    fn idle_timeout_ms(&self) -> Option<u64> {
        None
    }
}

/// Lines that are a JSON object/array (what both transports keep).
pub fn is_json_object_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() || !(trimmed.starts_with('{') || trimmed.starts_with('[')) {
        return false;
    }
    matches!(
        serde_json::from_str::<Value>(trimmed),
        Ok(Value::Object(_) | Value::Array(_))
    )
}

/// `DefaultTransport`.
#[derive(Debug, Clone)]
pub struct DefaultTransport {
    agent_name: String,
}

impl DefaultTransport {
    pub const INIT_TIMEOUT_MS: u64 = 60_000;
    pub const TOOL_CALL_TIMEOUT_MS: u64 = 120_000;
    pub const THINK_TIMEOUT_MS: u64 = 30_000;

    pub fn new(agent_name: impl Into<String>) -> Self {
        Self {
            agent_name: agent_name.into(),
        }
    }
}

impl Default for DefaultTransport {
    fn default() -> Self {
        Self::new("generic-acp")
    }
}

impl TransportHandler for DefaultTransport {
    fn agent_name(&self) -> &str {
        &self.agent_name
    }
    fn init_timeout_ms(&self) -> u64 {
        Self::INIT_TIMEOUT_MS
    }
    fn filter_stdout_line(&self, line: &str) -> Option<String> {
        is_json_object_line(line).then(|| line.to_owned())
    }
    fn tool_patterns(&self) -> &'static [ToolPattern] {
        &[]
    }
    fn tool_call_timeout_ms(&self, _id: &str, kind: Option<&str>) -> Option<u64> {
        Some(if kind == Some("think") {
            Self::THINK_TIMEOUT_MS
        } else {
            Self::TOOL_CALL_TIMEOUT_MS
        })
    }
    fn extract_tool_name_from_id(&self, _id: &str) -> Option<String> {
        None
    }
}

/// `GEMINI_TIMEOUTS`.
pub mod gemini_timeouts {
    pub const INIT: u64 = 120_000;
    pub const TOOL_CALL: u64 = 120_000;
    pub const INVESTIGATION: u64 = 600_000;
    pub const THINK: u64 = 30_000;
    pub const IDLE: u64 = 500;
}

pub const GEMINI_TOOL_PATTERNS: &[ToolPattern] = &[
    ToolPattern {
        name: "change_title",
        patterns: &[
            "change_title",
            "change-title",
            "happy__change_title",
            "mcp__happy__change_title",
        ],
        input_fields: &["title"],
        empty_input_default: true,
    },
    ToolPattern {
        name: "save_memory",
        patterns: &["save_memory", "save-memory"],
        input_fields: &["memory", "content"],
        empty_input_default: false,
    },
    ToolPattern {
        name: "think",
        patterns: &["think"],
        input_fields: &["thought", "thinking"],
        empty_input_default: false,
    },
];

pub const GEMINI_AVAILABLE_MODELS: &[&str] = &[
    "gemini-2.5-pro",
    "gemini-2.5-flash",
    "gemini-2.5-flash-lite",
];

/// `GeminiTransport`.
#[derive(Debug, Clone, Default)]
pub struct GeminiTransport;

impl GeminiTransport {
    /// `isEmptyInput`.
    fn is_empty_input(input: &Value) -> bool {
        match input {
            Value::Null => true,
            Value::Array(a) => a.is_empty(),
            Value::Object(o) => o.is_empty(),
            _ => false,
        }
    }
}

impl TransportHandler for GeminiTransport {
    fn agent_name(&self) -> &str {
        "gemini"
    }
    fn init_timeout_ms(&self) -> u64 {
        gemini_timeouts::INIT
    }
    fn filter_stdout_line(&self, line: &str) -> Option<String> {
        is_json_object_line(line).then(|| line.to_owned())
    }
    fn handle_stderr(&self, text: &str, ctx: &StderrContext<'_>) -> StderrResult {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return StderrResult {
                message: None,
                suppress: Some(true),
            };
        }
        if trimmed.contains("status 429")
            || trimmed.contains("code\":429")
            || trimmed.contains("rateLimitExceeded")
            || trimmed.contains("RESOURCE_EXHAUSTED")
        {
            return StderrResult {
                message: None,
                suppress: Some(false),
            };
        }
        if trimmed.contains("status 404") || trimmed.contains("code\":404") {
            let detail = format!(
                "Model not found. Available models: {}",
                GEMINI_AVAILABLE_MODELS.join(", ")
            );
            return StderrResult {
                message: Some(AgentMessage::status_detail(AgentStatus::Error, detail)),
                suppress: None,
            };
        }
        if ctx.has_active_investigation
            && ["timeout", "Timeout", "failed", "Failed", "error", "Error"]
                .iter()
                .any(|w| trimmed.contains(w))
        {
            return StderrResult {
                message: None,
                suppress: Some(false),
            };
        }
        StderrResult::default()
    }
    fn tool_patterns(&self) -> &'static [ToolPattern] {
        GEMINI_TOOL_PATTERNS
    }
    fn is_investigation_tool(&self, tool_call_id: &str, tool_kind: Option<&str>) -> bool {
        let lower = tool_call_id.to_lowercase();
        lower.contains("codebase_investigator")
            || lower.contains("investigator")
            || tool_kind.is_some_and(|k| k.contains("investigator"))
    }
    fn tool_call_timeout_ms(&self, tool_call_id: &str, tool_kind: Option<&str>) -> Option<u64> {
        Some(if self.is_investigation_tool(tool_call_id, tool_kind) {
            gemini_timeouts::INVESTIGATION
        } else if tool_kind == Some("think") {
            gemini_timeouts::THINK
        } else {
            gemini_timeouts::TOOL_CALL
        })
    }
    fn idle_timeout_ms(&self) -> Option<u64> {
        Some(gemini_timeouts::IDLE)
    }
    fn extract_tool_name_from_id(&self, tool_call_id: &str) -> Option<String> {
        let lower = tool_call_id.to_lowercase();
        GEMINI_TOOL_PATTERNS
            .iter()
            .find(|p| {
                p.patterns
                    .iter()
                    .any(|pat| lower.contains(&pat.to_lowercase()))
            })
            .map(|p| p.name.to_owned())
    }
    fn determine_tool_name(
        &self,
        tool_name: &str,
        tool_call_id: &str,
        input: &Value,
        _ctx: ToolNameContext,
    ) -> String {
        if tool_name != "other" && tool_name != "Unknown tool" {
            return tool_name.to_owned();
        }
        if let Some(n) = self.extract_tool_name_from_id(tool_call_id) {
            return n;
        }
        if let Value::Object(o) = input {
            let keys: Vec<String> = o.keys().map(|k| k.to_lowercase()).collect();
            for p in GEMINI_TOOL_PATTERNS {
                if p.input_fields
                    .iter()
                    .any(|f| keys.iter().any(|k| *k == f.to_lowercase()))
                {
                    return p.name.to_owned();
                }
            }
        }
        if Self::is_empty_input(input) && tool_name == "other" {
            if let Some(p) = GEMINI_TOOL_PATTERNS.iter().find(|p| p.empty_input_default) {
                return p.name.to_owned();
            }
        }
        let keys = match input {
            Value::Object(o) => o.keys().cloned().collect::<Vec<_>>(),
            Value::Array(a) => (0..a.len()).map(|i| i.to_string()).collect(),
            _ => vec![],
        };
        crate::debug!(
            "[GeminiTransport] Unknown tool pattern - toolCallId: \"{tool_call_id}\", toolName: \"{tool_name}\", inputKeys: [{}]. Consider adding a new pattern to GEMINI_TOOL_PATTERNS if this tool appears frequently.",
            keys.join(", ")
        );
        tool_name.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn filter_lines() {
        let t = DefaultTransport::default();
        assert_eq!(
            t.filter_stdout_line("{\"a\":1}").as_deref(),
            Some("{\"a\":1}")
        );
        assert_eq!(t.filter_stdout_line("  [1] "), Some("  [1] ".into()));
        assert_eq!(t.filter_stdout_line("105887304"), None);
        assert_eq!(t.filter_stdout_line("Loaded experiments"), None);
        assert_eq!(t.filter_stdout_line("{oops"), None);
        assert_eq!(t.filter_stdout_line("   "), None);
    }

    #[test]
    fn gemini_tool_names() {
        let g = GeminiTransport;
        let c = ToolNameContext::default();
        assert_eq!(
            g.determine_tool_name("execute", "x", &json!({}), c),
            "execute"
        );
        assert_eq!(
            g.determine_tool_name("other", "change_title-123", &json!([1]), c),
            "change_title"
        );
        assert_eq!(
            g.determine_tool_name("other", "abc", &json!({"Memory": 1}), c),
            "save_memory"
        );
        assert_eq!(
            g.determine_tool_name("other", "abc", &json!([]), c),
            "change_title"
        );
        assert_eq!(
            g.determine_tool_name("Unknown tool", "abc", &json!({}), c),
            "Unknown tool"
        );
        assert_eq!(
            g.determine_tool_name("other", "abc", &json!([{"type": "content"}]), c),
            "other"
        );
        assert_eq!(
            g.tool_call_timeout_ms("codebase_investigator-1", None),
            Some(600_000)
        );
        assert_eq!(g.tool_call_timeout_ms("x", Some("think")), Some(30_000));
    }

    #[test]
    fn gemini_stderr() {
        let g = GeminiTransport;
        let set = HashSet::new();
        let ctx = StderrContext {
            active_tool_calls: &set,
            has_active_investigation: false,
        };
        assert_eq!(g.handle_stderr("  ", &ctx).suppress, Some(true));
        assert!(g
            .handle_stderr("got status 404 from api", &ctx)
            .message
            .is_some());
        assert!(g.handle_stderr("status 429", &ctx).message.is_none());
    }
}
