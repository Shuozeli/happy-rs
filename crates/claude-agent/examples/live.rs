//! cargo run -p claude-agent --example live
//! Real `claude` (haiku): an in-process SDK MCP tool, a PreToolUse hook and can_use_tool.
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use claude_agent::hooks::{HookEvent, HookMatcher};
use claude_agent::messages::{Content, ContentBlock, SystemMessage};
use claude_agent::*;
use serde_json::json;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let hooks_fired = Arc::new(AtomicU32::new(0));
    let hf = hooks_fired.clone();
    let hook: HookCallback = Arc::new(move |input, _, _| {
        hf.fetch_add(1, Ordering::SeqCst);
        eprintln!("[hook] {} {}", input["hook_event_name"], input["tool_name"]);
        Box::pin(async { json!({"continue": true}) })
    });
    let mut hooks = BTreeMap::new();
    hooks.insert(HookEvent::PreToolUse, vec![HookMatcher::new(None, hook)]);
    let add = SdkTool::new("add", "Add two integers", json!({"type": "object", "properties": {"a": {"type": "integer"}, "b": {"type": "integer"}}, "required": ["a", "b"]}), |a| async move {
        eprintln!("[tool add] {a}");
        ToolResult::text((a["a"].as_i64().unwrap_or(0) + a["b"].as_i64().unwrap_or(0)).to_string())
    });
    let mut mcp = BTreeMap::new();
    mcp.insert("calc".to_string(), McpServerConfig::Sdk(SdkMcpServer::new("calc", "1.0.0", vec![add])));
    let can_use: CanUseToolFn = Arc::new(|r, _| {
        eprintln!("[can_use_tool] {} {}", r.tool_name, r.input);
        Box::pin(async { Ok(PermissionResult::allow()) })
    });
    let opts = Options {
        model: Some("haiku".into()),
        cwd: Some(std::env::temp_dir()),
        mcp_servers: mcp,
        hooks,
        can_use_tool: Some(can_use),
        allowed_tools: vec![],
        system_prompt: SystemPrompt::Preset { append: Some("Be terse.".into()), exclude_dynamic_sections: None },
        env_overrides: [("CLAUDE_CODE_ENTRYPOINT".to_string(), "sdk-rs".to_string())].into(),
        ..Default::default()
    };
    let mut q = query(Prompt::Text("Use the mcp__calc__add tool to add 19 and 23, then reply with only the number.".into()), opts).await.expect("spawn");
    while let Some(m) = q.next().await {
        match m {
            Ok(SdkMessage::System(SystemMessage::Init(i))) => eprintln!("[init] session={:?} mcp={}", i.session_id, json!(i.mcp_servers)),
            Ok(SdkMessage::Assistant(a)) => {
                if let Content::Blocks(b) = &a.message.content {
                    for b in b {
                        match b {
                            ContentBlock::Text { text, .. } => eprintln!("[assistant] {text}"),
                            ContentBlock::ToolUse { name, input, .. } => eprintln!("[tool_use] {name} {input}"),
                            _ => {}
                        }
                    }
                }
            }
            Ok(SdkMessage::Result(r)) => eprintln!("[result] {} {:?} cost={:?}", r.subtype, r.result, r.total_cost_usd),
            Ok(_) => {}
            Err(e) => eprintln!("[error] {e}"),
        }
    }
    eprintln!("hooks fired: {}", hooks_fired.load(Ordering::SeqCst));
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    eprintln!("{}", status.lines().filter(|l| l.starts_with("VmHWM")).collect::<String>());
}
