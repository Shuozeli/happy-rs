//! What `runGemini.ts` writes into its Ink `messageBuffer` (rendered by `GeminiDisplay`), as pure
//! functions so the strings can be checked against the TS ones.

use happy_tui::{MessageBuffer, MsgType};
use serde_json::Value;
use session_mappers::js::{utf16_len, utf16_prefix};

use crate::message::{AgentMessage, AgentStatus};

/// One `messageBuffer.*` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BufOp {
    Add(String, MsgType),
    Update(String, MsgType),
    RemoveLast(MsgType),
}

impl BufOp {
    pub fn apply(self, b: &MessageBuffer) {
        match self {
            BufOp::Add(t, k) => b.add_message(t, k),
            BufOp::Update(t, k) => b.update_last_message(&t, k),
            BufOp::RemoveLast(k) => {
                b.remove_last_message(k);
            }
        }
    }
}

fn add(t: impl Into<String>, k: MsgType) -> BufOp {
    BufOp::Add(t.into(), k)
}

/// `${v}` in a JS template literal.
fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Object(_) => "[object Object]".into(),
        Value::Array(a) => a
            .iter()
            .map(|e| {
                if e.is_null() {
                    String::new()
                } else {
                    js_string(e)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        v => v.to_string(),
    }
}

/// The error text of a `status: 'error'` message (shown in the UI and sent to the app).
pub fn status_error_message(detail: Option<&str>) -> String {
    let m = detail.filter(|d| !d.is_empty()).unwrap_or("Unknown error");
    if m.contains("Authentication required") {
        return "Authentication required.\nFor Google Workspace accounts, run: happy gemini project set <project-id>\nOr use a different Google account: happy connect gemini\nGuide: https://goo.gle/gemini-cli-auth-docs#workspace-gca".into();
    }
    m.to_owned()
}

/// The `messageBuffer` calls of `setupGeminiMessageHandler` (runGemini.ts:550-880) for one
/// backend message. `in_progress` is `isResponseInProgress` before this message.
pub fn message_ops(msg: &AgentMessage, in_progress: bool) -> Vec<BufOp> {
    match msg {
        AgentMessage::ModelOutput {
            text_delta: Some(d),
            ..
        } if !d.is_empty() => {
            if in_progress {
                vec![BufOp::Update(d.clone(), MsgType::Assistant)]
            } else {
                // Remove "Thinking..." (it is replaced by the actual response).
                vec![
                    BufOp::RemoveLast(MsgType::System),
                    add(d.clone(), MsgType::Assistant),
                ]
            }
        }
        AgentMessage::Status {
            status: AgentStatus::Running,
            ..
        } => vec![add("Thinking...", MsgType::System)],
        AgentMessage::Status {
            status: AgentStatus::Error,
            detail,
        } => vec![add(
            format!("Error: {}", status_error_message(detail.as_deref())),
            MsgType::Status,
        )],
        AgentMessage::ToolCall {
            tool_name, args, ..
        } => {
            // `msg.args ? JSON.stringify(msg.args).substring(0, 100) : ''` (an object is truthy).
            let args = utf16_prefix(&Value::Object(args.clone()).to_string(), 100);
            let more = if utf16_len(&args) >= 100 { "..." } else { "" };
            vec![add(
                format!("Executing: {tool_name} {args}{more}"),
                MsgType::Tool,
            )]
        }
        AgentMessage::ToolResult { result, .. } => {
            // `JSON.stringify(undefined).substring` throws in TS: nothing is shown.
            let Some(result) = result else {
                return vec![];
            };
            if let Value::Object(o) = result {
                if let Some(e) = o.get("error") {
                    let e = if session_mappers::js::truthy(Some(e)) {
                        js_string(e)
                    } else {
                        "Tool call failed".into()
                    };
                    return vec![add(format!("Error: {e}"), MsgType::Status)];
                }
            }
            let truncated = match result {
                Value::String(s) => {
                    let more = if utf16_len(s) > 200 { "..." } else { "" };
                    format!("{}{more}", utf16_prefix(s, 200))
                }
                v => utf16_prefix(&v.to_string(), 200),
            };
            vec![add(format!("Result: {truncated}"), MsgType::Result)]
        }
        AgentMessage::FsEdit { description, .. } => {
            vec![add(format!("File edit: {description}"), MsgType::Tool)]
        }
        AgentMessage::TerminalOutput { data } => vec![add(data.clone(), MsgType::Result)],
        AgentMessage::ExecApprovalRequest { .. } => vec![], // needs the resolved call id: see exec_approval
        AgentMessage::PatchApplyBegin { changes, .. } => {
            let n = changes.len();
            let files = if n == 1 {
                "1 file".to_owned()
            } else {
                format!("{n} files")
            };
            vec![add(format!("Modifying {files}..."), MsgType::Tool)]
        }
        AgentMessage::PatchApplyEnd {
            stdout,
            stderr,
            success,
            ..
        } => {
            let pick = |v: &Option<String>, d: &str| {
                v.clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| d.into())
            };
            if *success {
                vec![add(
                    utf16_prefix(&pick(stdout, "Files modified successfully"), 200),
                    MsgType::Result,
                )]
            } else {
                vec![add(
                    format!(
                        "Error: {}",
                        utf16_prefix(&pick(stderr, "Failed to modify files"), 200)
                    ),
                    MsgType::Result,
                )]
            }
        }
        _ => vec![],
    }
}

/// `Exec approval requested: ${callId}`.
pub fn exec_approval(call_id: &str) -> BufOp {
    add(format!("Exec approval requested: {call_id}"), MsgType::Tool)
}

/// Thinking chunk: untitled reasoning updates the last system message (usually "Thinking...").
pub fn thinking(text: &str) -> Option<BufOp> {
    (!text.is_empty() && !text.starts_with("**")).then(|| {
        BufOp::Update(
            format!("[Thinking] {}...", utf16_prefix(text, 100)),
            MsgType::System,
        )
    })
}

/// `updateDisplayedModel`'s `[MODEL:x]` marker (only with a TTY and when the model changed).
pub fn model_marker(has_tty: bool, old: Option<&str>, new: &str) -> Option<BufOp> {
    (has_tty && old != Some(new)).then(|| add(format!("[MODEL:{new}]"), MsgType::System))
}

/// The mode-change banner (runGemini.ts:932-941).
pub fn mode_change(history_size: Option<usize>) -> Vec<BufOp> {
    let second = match history_size {
        Some(n) => format!("Switching model (preserving {n} messages of context)..."),
        None => "Starting new Gemini session (mode changed)...".into(),
    };
    vec![
        add("═".repeat(40), MsgType::Status),
        add(second, MsgType::Status),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Map};

    fn add_(t: &str, k: MsgType) -> BufOp {
        BufOp::Add(t.into(), k)
    }

    #[test]
    fn output_replaces_thinking_then_appends() {
        let first = AgentMessage::ModelOutput {
            text_delta: Some("Hel".into()),
            full_text: None,
        };
        assert_eq!(
            message_ops(&first, false),
            vec![
                BufOp::RemoveLast(MsgType::System),
                add_("Hel", MsgType::Assistant)
            ]
        );
        assert_eq!(
            message_ops(&first, true),
            vec![BufOp::Update("Hel".into(), MsgType::Assistant)]
        );
        let b = MessageBuffer::new();
        for op in message_ops(&AgentMessage::status(AgentStatus::Running), false)
            .into_iter()
            .chain(thinking("plan"))
            .chain(message_ops(&first, false))
        {
            op.apply(&b);
        }
        let m = b.messages();
        assert_eq!(m.len(), 1, "Thinking... removed: {m:?}");
        assert_eq!(m[0].content, "Hel");
    }

    #[test]
    fn status_and_tools() {
        assert_eq!(
            message_ops(&AgentMessage::status(AgentStatus::Idle), false),
            vec![]
        );
        assert_eq!(
            message_ops(
                &AgentMessage::status_detail(AgentStatus::Error, "boom"),
                false
            ),
            vec![add_("Error: boom", MsgType::Status)]
        );
        assert_eq!(
            message_ops(&AgentMessage::status(AgentStatus::Error), false),
            vec![add_("Error: Unknown error", MsgType::Status)]
        );
        let mut args = Map::new();
        args.insert("path".into(), json!("a.txt"));
        let call = |args: Map<String, Value>| AgentMessage::ToolCall {
            tool_name: "read_file".into(),
            args,
            call_id: "c1".into(),
        };
        assert_eq!(
            message_ops(&call(args), false),
            vec![add_(
                "Executing: read_file {\"path\":\"a.txt\"}",
                MsgType::Tool
            )]
        );
        let mut big = Map::new();
        big.insert("x".into(), json!("y".repeat(200)));
        let BufOp::Add(t, _) = &message_ops(&call(big), false)[0] else {
            panic!()
        };
        assert!(t.ends_with("...") && t.len() == "Executing: read_file ".len() + 103);
        let res = |r: Option<Value>| AgentMessage::ToolResult {
            tool_name: "t".into(),
            result: r,
            call_id: "c".into(),
        };
        assert_eq!(
            message_ops(&res(Some(json!("z".repeat(250)))), false),
            vec![add_(
                &format!("Result: {}...", "z".repeat(200)),
                MsgType::Result
            )]
        );
        assert_eq!(
            message_ops(&res(Some(json!({"ok": 1}))), false),
            vec![add_("Result: {\"ok\":1}", MsgType::Result)]
        );
        assert_eq!(
            message_ops(&res(Some(json!({"error": ""}))), false),
            vec![add_("Error: Tool call failed", MsgType::Status)]
        );
        assert_eq!(
            message_ops(&res(Some(json!({"error": "nope"}))), false),
            vec![add_("Error: nope", MsgType::Status)]
        );
        assert_eq!(message_ops(&res(None), false), vec![]);
        assert_eq!(
            message_ops(
                &AgentMessage::PatchApplyEnd {
                    call_id: "p".into(),
                    stdout: None,
                    stderr: None,
                    success: false
                },
                false
            ),
            vec![add_("Error: Failed to modify files", MsgType::Result)]
        );
    }

    #[test]
    fn thinking_model_and_mode_change() {
        assert_eq!(thinking("**Title**"), None);
        assert_eq!(thinking(""), None);
        assert_eq!(
            thinking(&"q".repeat(120)),
            Some(BufOp::Update(
                format!("[Thinking] {}...", "q".repeat(100)),
                MsgType::System
            ))
        );
        assert_eq!(
            model_marker(true, Some("a"), "b"),
            Some(add_("[MODEL:b]", MsgType::System))
        );
        assert_eq!(model_marker(true, Some("b"), "b"), None);
        assert_eq!(model_marker(false, Some("a"), "b"), None);
        assert_eq!(
            mode_change(Some(4))[1],
            add_(
                "Switching model (preserving 4 messages of context)...",
                MsgType::Status
            )
        );
        assert_eq!(mode_change(None)[0], add_(&"═".repeat(40), MsgType::Status));
    }
}
