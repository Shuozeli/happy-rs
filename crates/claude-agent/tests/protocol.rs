use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use claude_agent::hooks::{HookEvent, HookMatcher};
use claude_agent::messages::{Content, ContentBlock, SystemMessage};
use claude_agent::*;
use serde_json::{json, Value};

fn fake() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fake_claude.py")
}

fn opts() -> Options {
    let can_use: CanUseToolFn = Arc::new(|req, cancel| {
        Box::pin(async move {
            if req.tool_name == "Write" {
                cancel.cancelled().await;
                return Ok(PermissionResult::Deny { message: "cancelled".into(), interrupt: false });
            }
            assert_eq!(req.suggestions, Some(json!([{"type": "addRules"}])));
            Ok(PermissionResult::Allow { updated_input: Some(json!({"command": "ls -la"})), updated_permissions: None })
        })
    });
    let hook: claude_agent::HookCallback = Arc::new(|input, tool_use_id, _| {
        Box::pin(async move { json!({"continue": true, "hookSpecificOutput": {"hookEventName": input["hook_event_name"], "permissionDecision": "allow", "seenToolUse": tool_use_id}}) })
    });
    let mut hooks = BTreeMap::new();
    hooks.insert(HookEvent::PreToolUse, vec![HookMatcher::new(Some("Bash"), hook)]);
    let add = SdkTool::new("add", "Add two numbers", json!({"type": "object", "properties": {"a": {"type": "number"}, "b": {"type": "number"}}}), |args| async move {
        ToolResult::text(format!("{}", args["a"].as_f64().unwrap() + args["b"].as_f64().unwrap()))
    });
    let mut mcp = BTreeMap::new();
    mcp.insert("tools".into(), McpServerConfig::Sdk(SdkMcpServer::new("tools", "1.0.0", vec![add])));
    let elicit: ElicitationFn = Arc::new(|req, _| Box::pin(async move { json!({"action": "accept", "content": {"picked": req["message"]}}) }));
    Options {
        path_to_claude_code_executable: Some(fake()),
        can_use_tool: Some(can_use),
        hooks,
        mcp_servers: mcp,
        on_elicitation: Some(elicit),
        system_prompt: SystemPrompt::Preset { append: Some("extra".into()), exclude_dynamic_sections: None },
        ..Default::default()
    }
}

async fn until_assistant_text(q: &mut Query) -> String {
    loop {
        match tokio::time::timeout(Duration::from_secs(10), q.next()).await.unwrap().unwrap().unwrap() {
            SdkMessage::Assistant(a) => {
                let Content::Blocks(b) = &a.message.content else { panic!() };
                let ContentBlock::Text { text, .. } = &b[0] else { panic!() };
                return text.clone();
            }
            _ => continue,
        }
    }
}

#[tokio::test]
async fn initialize_and_info() {
    let q = query(Prompt::Streaming, opts()).await.unwrap();
    let echo = &q.initialization_result()["echo"];
    assert_eq!(echo["appendSystemPrompt"], "extra");
    assert_eq!(echo["sdkMcpServers"], json!(["tools"]));
    assert_eq!(echo["hooks"], json!({"PreToolUse": [{"matcher": "Bash", "hookCallbackIds": ["hook_0"]}]}));
    assert_eq!(q.supported_commands(), &json!([{"name": "x"}]));
    assert_eq!(q.account_info()["email"], "e");
}

#[tokio::test]
async fn all_inbound_callbacks() {
    let mut q = query(Prompt::Streaming, opts()).await.unwrap();
    q.send_user("tools").unwrap();
    let got: Value = serde_json::from_str(&until_assistant_text(&mut q).await).unwrap();
    assert_eq!(got["c1"]["response"], json!({"behavior": "allow", "updatedInput": {"command": "ls -la"}, "toolUseID": "tu1"}));
    assert_eq!(got["c2"]["response"]["hookSpecificOutput"], json!({"hookEventName": "PreToolUse", "permissionDecision": "allow", "seenToolUse": "tu1"}));
    let init = &got["c3"]["response"]["mcp_response"];
    assert_eq!((init["id"].clone(), init["result"]["serverInfo"]["name"].clone(), init["result"]["protocolVersion"].clone()), (json!(1), json!("tools"), json!("2025-06-18")));
    assert_eq!(got["c4"]["response"]["mcp_response"]["result"]["tools"][0]["name"], "add");
    assert_eq!(got["c5"]["response"]["mcp_response"]["result"], json!({"content": [{"type": "text", "text": "5"}]}));
    assert_eq!(got["c6"]["response"]["mcp_response"], json!({"jsonrpc": "2.0", "result": {}, "id": 0}), "notification ack");
    assert_eq!(got["c7"]["response"], json!({"action": "accept", "content": {"picked": "pick"}}));
    assert_eq!((got["c8"]["subtype"].clone(), got["c8"]["error"].clone()), (json!("error"), json!("No hook callback found for ID: hook_99")));
    assert_eq!(got["c9"]["error"], "Unsupported control request subtype: teleport");
}

#[tokio::test]
async fn cancel_request() {
    let mut q = query(Prompt::Streaming, opts()).await.unwrap();
    q.send_user("cancel").unwrap();
    let got: Value = serde_json::from_str(&until_assistant_text(&mut q).await).unwrap();
    assert_eq!(got["k1"]["response"]["message"], "cancelled");
}

#[tokio::test]
async fn typed_messages_and_forward_compat() {
    let mut q = query(Prompt::Text("hello".into()), opts()).await.unwrap();
    let mut kinds = vec![];
    while let Some(m) = q.next().await {
        let m = m.unwrap();
        kinds.push(match &m {
            SdkMessage::System(SystemMessage::Init(i)) => {
                assert_eq!((i.session_id.as_deref(), i.tools.clone(), i.extra["future"].clone()), (Some("sess-1"), vec!["Bash".to_string()], json!(1)));
                "init".to_string()
            }
            SdkMessage::Assistant(a) => {
                let Content::Blocks(b) = &a.message.content else { panic!() };
                assert!(matches!(&b[1], ContentBlock::ToolUse { name, .. } if name == "Bash"));
                assert_eq!(m.session_id(), Some("sess-1"));
                "assistant".into()
            }
            SdkMessage::System(SystemMessage::Other { subtype, .. }) => format!("system:{subtype}"),
            SdkMessage::Unknown(v) => format!("unknown:{}", v["type"].as_str().unwrap()),
            SdkMessage::Result(r) => {
                assert_eq!((r.result.as_deref(), r.total_cost_usd, r.is_error), (Some("ok"), Some(0.01), false));
                "result".into()
            }
            other => panic!("{other:?}"),
        });
    }
    // Text prompt -> input ends after the first result -> clean exit -> stream ends with None.
    assert_eq!(kinds, ["init", "assistant", "system:brand_new_subtype", "unknown:totally_new_type", "result"]);
}

#[tokio::test]
async fn error_result_and_exit_code() {
    let mut q = query(Prompt::Text("fail".into()), opts()).await.unwrap();
    let mut last = None;
    while let Some(m) = q.next().await {
        last = Some(m);
    }
    match last.unwrap() {
        Err(Error::ResultError(t)) => assert_eq!(t, "boom; bang"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn control_methods() {
    let mut q = query(Prompt::Streaming, opts()).await.unwrap();
    q.interrupt().await.unwrap();
    q.set_permission_mode(PermissionMode::AcceptEdits).await.unwrap();
    q.set_model(None).await.unwrap();
    assert_eq!(q.mcp_server_status().await.unwrap(), json!([{"name": "tools", "status": "connected"}]));
    assert!(q.background_tasks(None).await.unwrap(), "defaults to true");
    q.stop_task("t1").await.unwrap();
    let r = q.rewind_files("u1", None).await.unwrap();
    assert_eq!(r["got"], json!({"subtype": "rewind_files", "user_message_id": "u1"}), "undefined fields omitted");
    let r = q.set_mcp_servers({
        let mut m = BTreeMap::new();
        m.insert("new".into(), McpServerConfig::Sdk(SdkMcpServer::new("new", "1", vec![])));
        m.insert("ext".into(), McpServerConfig::Http { url: "http://x".into(), headers: Default::default() });
        m
    })
    .await
    .unwrap();
    assert_eq!(r["got"]["servers"], json!({"ext": {"type": "http", "url": "http://x"}, "new": {"type": "sdk", "name": "new"}}));
    match q.get_context_usage().await {
        Err(Error::Control(m)) => assert_eq!(m, "nope: get_context_usage"),
        other => panic!("{other:?}"),
    }
    assert!(q.read_file("/x", None, None).await.is_none(), "readFile swallows errors");
    q.end_input();
    while q.next().await.is_some() {}
    assert!(matches!(q.interrupt().await, Err(Error::Closed)));
}

#[tokio::test]
async fn spawn_errors() {
    let o = Options { path_to_claude_code_executable: Some("/nonexistent/claude".into()), ..Default::default() };
    match query(Prompt::Streaming, o).await {
        Err(Error::Spawn(m)) => assert!(m.contains("not found"), "{m}"),
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("spawned"),
    }
}
