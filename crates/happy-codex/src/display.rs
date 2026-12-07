//! What `runCodex.ts` writes into its Ink `messageBuffer` (rendered by `CodexDisplay`), as pure
//! functions so the strings can be checked against the TS ones.

use happy_tui::MsgType;
use serde_json::{Map, Value};
use session_mappers::js::{truthy, utf16_len, utf16_prefix};

use crate::mapper::has_codex_subagent_reference;
use crate::pipeline::describe_codex_failure;

/// `${v}` in a JS template literal (`undefined` for a missing key).
fn js_string(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a.iter().map(|e| if e.is_null() { String::new() } else { js_string(Some(e)) }).collect::<Vec<_>>().join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
        Some(v) => v.to_string(),
    }
}

/// `a || b || c` over JSON values, stringified.
fn js_or(m: &Map<String, Value>, keys: &[&str], fallback: &str) -> String {
    keys.iter().map(|k| m.get(*k)).find(|v| truthy(*v)).map(js_string).unwrap_or_else(|| fallback.to_owned())
}

/// The `messageBuffer.addMessage` calls of `client.setEventHandler` (runCodex.ts:729-807).
/// Every branch is exclusive on `type`, so an event yields at most one message.
pub fn event_message(msg: &Value) -> Option<(String, MsgType)> {
    let empty = Map::new();
    let m = msg.as_object().unwrap_or(&empty);
    let ty = m.get("type").and_then(Value::as_str).unwrap_or("");
    let subagent_scoped = has_codex_subagent_reference(m);
    Some(match ty {
        "agent_message" => (js_string(m.get("message")), MsgType::Assistant),
        "agent_reasoning" if !subagent_scoped => (format!("[Thinking] {}...", utf16_prefix(&js_string(m.get("text")), 100)), MsgType::System),
        "exec_command_begin" => (format!("Executing: {}", js_string(m.get("command"))), MsgType::Tool),
        "exec_command_end" => {
            let output = js_or(m, &["output", "error"], "Command completed");
            let ellipsis = if utf16_len(&output) > 200 { "..." } else { "" };
            (format!("Result: {}{ellipsis}", utf16_prefix(&output, 200)), MsgType::Result)
        }
        "task_started" => ("Starting task...".into(), MsgType::Status),
        "task_complete" => match describe_codex_failure(m) {
            Some(f) => (format!("Task failed: {f}"), MsgType::Status),
            None => ("Task completed".into(), MsgType::Status),
        },
        "turn_aborted" => match describe_codex_failure(m) {
            Some(f) => (format!("Turn aborted: {f}"), MsgType::Status),
            None => ("Turn aborted".into(), MsgType::Status),
        },
        "patch_apply_begin" => {
            let n = m.get("changes").and_then(Value::as_object).map_or(0, Map::len);
            let files = if n == 1 { "1 file".to_owned() } else { format!("{n} files") };
            (format!("Modifying {files}..."), MsgType::Tool)
        }
        "patch_apply_end" => {
            if truthy(m.get("success")) {
                (utf16_prefix(&js_or(m, &["stdout"], "Files modified successfully"), 200), MsgType::Result)
            } else {
                (format!("Error: {}", utf16_prefix(&js_or(m, &["stderr"], "Failed to modify files"), 200)), MsgType::Result)
            }
        }
        _ => return None,
    })
}

/// `resumeExistingThread`: `Resumed thread ${trimIdent(threadId)}`.
pub fn resumed_thread(thread_id: &str) -> String {
    format!("Resumed thread {}", happy_claude::util::trim_ident(thread_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ev(v: Value) -> Option<(String, MsgType)> {
        event_message(&v)
    }

    #[test]
    fn maps_events_like_ts() {
        assert_eq!(ev(json!({"type": "agent_message", "message": "hi"})), Some(("hi".into(), MsgType::Assistant)));
        assert_eq!(ev(json!({"type": "agent_reasoning_delta", "delta": "x"})), None);
        let long = "a".repeat(150);
        assert_eq!(ev(json!({"type": "agent_reasoning", "text": long})), Some((format!("[Thinking] {}...", "a".repeat(100)), MsgType::System)));
        assert_eq!(ev(json!({"type": "agent_reasoning", "text": "t", "subagent": "s1"})), None, "subagent reasoning is skipped");
        assert_eq!(ev(json!({"type": "exec_command_begin", "command": "ls -la"})), Some(("Executing: ls -la".into(), MsgType::Tool)));
        assert_eq!(ev(json!({"type": "exec_command_end", "output": ""})), Some(("Result: Command completed".into(), MsgType::Result)));
        assert_eq!(ev(json!({"type": "exec_command_end", "output": "", "error": "boom"})).unwrap().0, "Result: boom");
        assert_eq!(ev(json!({"type": "exec_command_end", "output": "b".repeat(201)})).unwrap().0, format!("Result: {}...", "b".repeat(200)));
        assert_eq!(ev(json!({"type": "exec_command_end", "output": "b".repeat(200)})).unwrap().0, format!("Result: {}", "b".repeat(200)));
        assert_eq!(ev(json!({"type": "task_started"})), Some(("Starting task...".into(), MsgType::Status)));
        assert_eq!(ev(json!({"type": "task_complete"})).unwrap().0, "Task completed");
        assert_eq!(ev(json!({"type": "task_complete", "status": "failed", "error": {"message": "rate"}})).unwrap().0, "Task failed: rate");
        assert_eq!(ev(json!({"type": "turn_aborted"})).unwrap().0, "Turn aborted");
        assert_eq!(ev(json!({"type": "turn_aborted", "error": "x"})).unwrap().0, "Turn aborted: x");
        assert_eq!(ev(json!({"type": "patch_apply_begin", "changes": {"a": {}}})), Some(("Modifying 1 file...".into(), MsgType::Tool)));
        assert_eq!(ev(json!({"type": "patch_apply_begin", "changes": {}})).unwrap().0, "Modifying 0 files...");
        assert_eq!(ev(json!({"type": "patch_apply_end", "success": true, "stdout": ""})), Some(("Files modified successfully".into(), MsgType::Result)));
        assert_eq!(ev(json!({"type": "patch_apply_end", "success": false, "stderr": "c".repeat(300)})).unwrap().0, format!("Error: {}", "c".repeat(200)));
        assert_eq!(ev(json!({"type": "turn_diff", "unified_diff": "x"})), None);
    }

    #[test]
    fn resume_notice() {
        assert_eq!(resumed_thread("thr_1"), "Resumed thread thr_1");
    }
}
