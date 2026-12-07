//! `codexGoalStatus.ts`: Codex thread goals <-> `agentState.agentGoalStatus`, `/goal` parsing.

use happy_protocol::state::AgentGoalStatus;
use serde_json::{json, Map, Value};
use session_mappers::js::trim;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexGoalCommand {
    Set(String),
    Clear,
}

const ACTIVE: &[&str] = &["active", "paused", "blocked", "usageLimited", "budgetLimited"];

fn non_empty_trim(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// `codexGoalActionCapabilities(supported)`.
pub fn codex_goal_action_capabilities(supported: bool) -> Option<Value> {
    supported.then(|| json!({ "clear": true, "edit": true }))
}

fn base(thread_id: &str, status: &str, source_revision: Option<Value>) -> AgentGoalStatus {
    AgentGoalStatus {
        source: "codex".into(),
        observed_at: happy_protocol::session::now_ms(),
        status: status.into(),
        source_session_id: Some(thread_id.into()),
        source_revision,
        reason: None,
        text: None,
        capabilities: None,
        progress: None,
        extra: Map::new(),
    }
}

/// `mapCodexGoalEventToAgentGoalStatus(message, currentThreadId, {capabilities})`.
pub fn map_codex_goal_event_to_agent_goal_status(message: &Value, current_thread_id: Option<&str>, capabilities: Option<Value>) -> Option<AgentGoalStatus> {
    let ty = message.get("type").and_then(Value::as_str)?;
    if ty != "thread_goal_updated" && ty != "thread_goal_cleared" {
        return None;
    }
    let goal = message.get("goal").and_then(Value::as_object);
    let event_thread = non_empty_trim(message.get("threadId"))
        .or_else(|| non_empty_trim(message.get("thread_id")))
        .or_else(|| goal.and_then(|g| non_empty_trim(g.get("threadId"))))
        .or_else(|| goal.and_then(|g| non_empty_trim(g.get("thread_id"))));
    let thread_id = event_thread.or_else(|| current_thread_id.map(str::to_owned))?;
    if thread_id.is_empty() {
        return None;
    }
    if let Some(c) = current_thread_id.filter(|c| !c.is_empty()) {
        if thread_id != c {
            return None;
        }
    }
    if ty == "thread_goal_cleared" {
        return Some(AgentGoalStatus { reason: Some("cleared".into()), ..base(&thread_id, "inactive", None) });
    }
    let Some(goal) = goal else {
        return Some(AgentGoalStatus { reason: Some("malformed".into()), ..base(&thread_id, "unavailable", None) });
    };
    let objective = non_empty_trim(goal.get("objective"));
    let revision = goal.get("updatedAt").filter(|v| v.as_f64().is_some_and(f64::is_finite)).cloned();
    let status = non_empty_trim(goal.get("status"));
    if status.as_deref() == Some("complete") {
        return Some(AgentGoalStatus { reason: Some("completed".into()), ..base(&thread_id, "inactive", revision) });
    }
    match (status, objective) {
        (Some(s), Some(o)) if ACTIVE.contains(&s.as_str()) => Some(AgentGoalStatus { text: Some(o), capabilities, ..base(&thread_id, "active", revision) }),
        _ => Some(AgentGoalStatus { reason: Some("malformed".into()), ..base(&thread_id, "unavailable", revision) }),
    }
}

/// `parseCodexGoalCommand`: `/goal <objective>` or `/goal clear` (case-insensitive `/goal`).
pub fn parse_codex_goal_command(text: &str) -> Option<CodexGoalCommand> {
    let t = trim(text);
    if !t.get(..5).is_some_and(|h| h.eq_ignore_ascii_case("/goal")) {
        return None;
    }
    let rest = &t[5..];
    // `(?:\s+([\s\S]+))?$`: nothing, or whitespace followed by at least one char.
    if !rest.is_empty() && !rest.starts_with(session_mappers::js::is_js_whitespace) {
        return None;
    }
    let objective = trim(rest);
    if objective.is_empty() {
        return None;
    }
    if objective.to_lowercase() == "clear" {
        return Some(CodexGoalCommand::Clear);
    }
    Some(CodexGoalCommand::Set(objective.to_owned()))
}

/// `parseCodexGoalActionParams` (`goal-action` RPC).
pub fn parse_codex_goal_action_params(params: &Value) -> Option<CodexGoalCommand> {
    match params.get("action").and_then(Value::as_str) {
        Some("clear") => Some(CodexGoalCommand::Clear),
        Some("edit") => non_empty_trim(params.get("objective")).map(CodexGoalCommand::Set),
        _ => None,
    }
}
