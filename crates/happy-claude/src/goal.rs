//! `claude/claudeGoalStatus.ts`: `/goal` status from transcript attachments.

use happy_protocol::state::AgentGoalStatus;
use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq)]
pub struct GoalEvent {
    pub uuid: String,
    pub source_session_id: String,
    pub met: bool,
    pub condition: String,
    pub sentinel: Option<bool>,
}

fn non_empty(v: &Value) -> Option<String> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// `parseClaudeGoalStatusTranscriptEvent`.
pub fn parse_event(v: &Value) -> Option<GoalEvent> {
    if v["type"] != "attachment" {
        return None;
    }
    let a = &v["attachment"];
    if a["type"] != "goal_status" {
        return None;
    }
    let met = a["met"].as_bool()?;
    Some(GoalEvent { uuid: non_empty(&v["uuid"])?, source_session_id: non_empty(&v["sessionId"])?, met, condition: non_empty(&a["condition"])?, sentinel: a["sentinel"].as_bool() })
}

/// `mapClaudeGoalStatusEventToAgentGoalStatus`; `capabilities` = `{clear?, edit?}`.
pub fn to_agent_status(e: &GoalEvent, current_session: Option<&str>, capabilities: Option<Value>) -> Option<AgentGoalStatus> {
    if current_session.is_some_and(|c| c != e.source_session_id) {
        return None;
    }
    let mut v = json!({"source": "claude", "observedAt": happy_protocol::session::now_ms(), "sourceSessionId": e.source_session_id, "sourceRevision": e.uuid});
    if e.met {
        v["status"] = json!("inactive");
        v["reason"] = json!(if e.sentinel == Some(true) { "cleared" } else { "completed" });
    } else {
        v["status"] = json!("active");
        v["text"] = json!(e.condition);
        if let Some(c) = capabilities {
            v["capabilities"] = c;
        }
    }
    serde_json::from_value(v).ok()
}

/// `claudeGoalActionCapabilities` with the confirmed actions (clear + edit).
pub fn capabilities(goal_command_supported: bool, observed: bool) -> Option<Value> {
    (goal_command_supported && observed).then(|| json!({"clear": true, "edit": true}))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalCommand {
    Set(String),
    Clear,
}

/// `parseClaudeGoalActionParams`.
pub fn parse_action(p: &Value) -> Option<GoalCommand> {
    match p["action"].as_str()? {
        "clear" => Some(GoalCommand::Clear),
        "edit" => non_empty(&p["objective"]).map(GoalCommand::Set),
        _ => None,
    }
}
