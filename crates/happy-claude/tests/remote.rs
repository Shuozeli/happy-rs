use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use claude_agent::{CanUseToolFn, PermissionResult};
use happy_claude::mode::EnhancedMode;
use happy_claude::remote::*;
use happy_protocol::state::PermissionMode;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

fn mode() -> EnhancedMode {
    EnhancedMode { permission_mode: PermissionMode::Default, model: Some("opus".into()), fallback_model: None, custom_system_prompt: None, append_system_prompt: None, allowed_tools: None, disallowed_tools: None, effort: None }
}

#[tokio::test]
async fn turn_loop_against_fake_claude() {
    let cfg = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("CLAUDE_CONFIG_DIR", cfg.path()) };
    let work = tempfile::tempdir().unwrap();
    let proj = happy_claude::util::project_path(work.path());
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("sess-1.jsonl"), "").unwrap();

    let queue = Arc::new(Mutex::new(VecDeque::from(vec![json!("first"), json!("second")])));
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let ev = |s: &str| {
        let e = events.clone();
        let s = s.to_owned();
        move || e.lock().unwrap().push(s.clone())
    };
    let q2 = queue.clone();
    let e_msg = events.clone();
    let e_found = events.clone();
    let e_think = events.clone();
    let e_meta = events.clone();
    let ready = ev("ready");
    let cb = RemoteCallbacks {
        next_message: Arc::new(move || {
            let q = q2.clone();
            Box::pin(async move { q.lock().unwrap().pop_front().map(|c| NextMessage { content: c, mode: mode() }) })
        }),
        on_ready: Arc::new(ready),
        is_aborted: Arc::new(|_| false),
        on_session_found: Arc::new(move |s| e_found.lock().unwrap().push(format!("found:{s}"))),
        on_thinking_change: Arc::new(move |t| e_think.lock().unwrap().push(format!("thinking:{t}"))),
        on_message: Arc::new(move |m: &Value| e_msg.lock().unwrap().push(format!("msg:{}", m["type"].as_str().unwrap()))),
        on_completion_event: Arc::new(|_| {}),
        on_session_reset: Arc::new(|| {}),
        on_sdk_metadata: Arc::new(move |m| e_meta.lock().unwrap().push(format!("meta:{}", m.tools.join(",")))),
        on_usage_limits: Arc::new(|_| {}),
        on_query_ready: Arc::new(|_| {}),
    };
    let can: CanUseToolFn = Arc::new(|_, _| Box::pin(async { Ok(PermissionResult::allow()) }));
    let opts = RemoteOptions {
        session_id: None,
        path: work.path().to_path_buf(),
        mcp_servers: Default::default(),
        claude_env_vars: Default::default(),
        claude_args: vec![],
        allowed_tools: vec!["mcp__happy__change_title".into()],
        can_use_tool: can,
        hook_settings_path: None,
        claude_path: Some(std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../claude-agent/tests/fake_claude.py"))),
        abort: CancellationToken::new(),
    };
    claude_remote(opts, cb).await.unwrap();
    let ev = events.lock().unwrap().clone();
    // Two turns on one process; init per turn from the fake; ready after each result; ends when the queue is empty.
    assert_eq!(ev.iter().filter(|e| *e == "ready").count(), 2, "{ev:?}");
    assert!(ev.contains(&"found:sess-1".to_string()) && ev.contains(&"meta:Bash".to_string()));
    assert_eq!(ev.first().unwrap(), "thinking:true");
    // TS order on result: thinking(false) then onReady; the final thinking(false) is a no-op.
    assert_eq!(&ev[ev.len() - 2..], ["thinking:false", "ready"]);
    assert!(queue.lock().unwrap().is_empty());
    unsafe { std::env::remove_var("CLAUDE_CONFIG_DIR") };
}
