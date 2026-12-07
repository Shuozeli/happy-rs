//! `CodexAppServerClient` against the fake `codex app-server` (tests/fake_codex/codex): the
//! behaviours of `codexAppServerClient.test.ts`, over a real child process and pipes.

mod fake;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use fake::FakeCodex;
use happy_codex::client::{ClientOptions, CodexAppServerClient, ThreadOptions, TurnOptions};
use happy_codex::protocol::{ApprovalKind, ApprovalRequest};
use happy_codex::types::{ApprovalPolicy, ReasoningEffort, ReviewDecision, SandboxMode};
use serde_json::{json, Value};

fn client(f: &FakeCodex) -> (CodexAppServerClient, Arc<Mutex<Vec<Value>>>) {
    let c = CodexAppServerClient::new(ClientOptions { program: f.program.clone(), client_version: "9.9.9-test".into(), ..Default::default() });
    let events: Arc<Mutex<Vec<Value>>> = Default::default();
    let e = events.clone();
    c.set_event_handler(move |m| e.lock().unwrap().push(m));
    (c, events)
}

fn types(events: &Arc<Mutex<Vec<Value>>>) -> Vec<String> {
    events.lock().unwrap().iter().map(|e| e["type"].as_str().unwrap_or("").to_owned()).collect()
}

async fn start(c: &CodexAppServerClient) -> String {
    c.connect().await.unwrap();
    c.start_thread(ThreadOptions { model: Some("gpt-test".into()), cwd: Some("/tmp/project".into()), approval_policy: Some(ApprovalPolicy::Never), sandbox: Some(SandboxMode::DangerFullAccess), mcp_servers: Some(json!({"happy": {"url": "http://127.0.0.1:1/"}})), ..Default::default() }).await.unwrap().thread_id
}

#[tokio::test(flavor = "multi_thread")]
async fn handshake_thread_and_echo_turn() {
    let f = FakeCodex::new("0.174.0");
    let (c, events) = client(&f);
    let tid = start(&c).await;
    assert_eq!(c.thread_id().as_deref(), Some(tid.as_str()));
    assert!(c.supports_goal_actions());
    let aborted = c
        .send_turn_and_wait("hello", TurnOptions { model: Some("gpt-test".into()), approval_policy: Some(ApprovalPolicy::Untrusted), sandbox: Some(SandboxMode::WorkspaceWrite), effort: Some(ReasoningEffort::High), ..Default::default() })
        .await
        .unwrap();
    assert!(!aborted);
    let t = types(&events);
    assert!(t.starts_with(&["task_started".into()]), "{t:?}");
    assert!(t.contains(&"token_count".to_string()) && t.contains(&"agent_message".to_string()));
    assert_eq!(t.iter().filter(|x| *x == "task_complete").count(), 1, "turn completion deduplicated: {t:?}");
    assert_eq!(events.lock().unwrap().iter().find(|e| e["type"] == "agent_message").unwrap()["message"], "echo: hello");

    let init = &f.requests("initialize")[0]["params"];
    assert_eq!(init["clientInfo"], json!({"name": "happy-codex", "title": "Happy Codex Client", "version": "9.9.9-test"}));
    assert_eq!(init["capabilities"]["experimentalApi"], true);
    assert_eq!(f.requests("initialized").len(), 1);
    let ts = &f.requests("thread/start")[0]["params"];
    assert_eq!((ts["model"].clone(), ts["approvalPolicy"].clone(), ts["sandbox"].clone(), ts["persistExtendedHistory"].clone(), ts["experimentalRawEvents"].clone()), (json!("gpt-test"), json!("never"), json!("danger-full-access"), json!(true), json!(false)));
    assert_eq!(ts["config"], json!({"mcp_servers": {"happy": {"url": "http://127.0.0.1:1/"}}}));
    let turn = &f.requests("turn/start")[0]["params"];
    assert_eq!(turn["input"], json!([{"type": "text", "text": "hello"}]));
    assert_eq!((turn["effort"].clone(), turn["sandboxPolicy"].clone(), turn["approvalPolicy"].clone(), turn["model"].clone()), (json!("high"), json!({"type": "workspaceWrite"}), json!("untrusted"), json!("gpt-test")));
    assert!(turn.get("cwd").is_none());
    c.disconnect().await;
    assert!(!c.is_connected() && c.thread_id().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn image_only_turn_omits_empty_text() {
    let f = FakeCodex::new("0.174.0");
    let (c, events) = client(&f);
    start(&c).await;
    c.send_turn_and_wait("", TurnOptions { extra_input_items: vec![json!({"type": "localImage", "path": "/tmp/a.png"})], ..Default::default() }).await.unwrap();
    assert_eq!(f.requests("turn/start")[0]["params"]["input"], json!([{"type": "localImage", "path": "/tmp/a.png"}]));
    assert!(events.lock().unwrap().iter().any(|e| e["message"] == "echo:  [images=1]"));
    c.send_turn_and_wait("hello", TurnOptions::default()).await.unwrap();
    assert_eq!(f.requests("turn/start")[1]["params"]["input"], json!([{"type": "text", "text": "hello"}]));
    c.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn approvals_round_trip() {
    let f = FakeCodex::new("0.174.0");
    let (c, events) = client(&f);
    let seen: Arc<Mutex<Vec<ApprovalRequest>>> = Default::default();
    let s = seen.clone();
    c.set_approval_handler(move |r: ApprovalRequest| {
        let s = s.clone();
        async move {
            let d = match r.kind {
                ApprovalKind::Exec => ReviewDecision::ApprovedForSession,
                ApprovalKind::Patch => ReviewDecision::Denied,
                ApprovalKind::Mcp => ReviewDecision::Approved,
            };
            s.lock().unwrap().push(r);
            d
        }
    });
    let tid = start(&c).await;
    c.send_turn_and_wait("[exec-approval] run", TurnOptions::default()).await.unwrap();
    c.send_turn_and_wait("[patch-approval] edit", TurnOptions::default()).await.unwrap();
    c.send_turn_and_wait("[elicit] title", TurnOptions::default()).await.unwrap();
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 3);
    assert_eq!((seen[0].kind, seen[0].call_id.clone(), seen[0].command.clone()), (ApprovalKind::Exec, format!("{tid}:cmd-1"), Some(json!(["touch approved.txt"]))));
    assert_eq!((seen[1].kind, seen[1].call_id.clone()), (ApprovalKind::Patch, format!("{tid}:patch-1")));
    assert_eq!(seen[1].file_changes, Some(json!({"a.md": {"kind": {"type": "add"}, "diff": "+hi"}})), "hydrated from the raw item");
    assert_eq!((seen[2].kind, seen[2].tool_name.as_deref(), seen[2].input.clone()), (ApprovalKind::Mcp, Some("change_title"), Some(json!({"title": "x"}))));
    let msgs: Vec<String> = events.lock().unwrap().iter().filter(|e| e["type"] == "agent_message").map(|e| e["message"].as_str().unwrap().to_owned()).collect();
    assert_eq!(msgs, ["exec decision: acceptForSession", "patch decision: decline", "elicit action: accept"]);
    let r = f.responses();
    assert_eq!(r[2]["result"], json!({"action": "accept", "content": {}, "_meta": null}));
    // The exec item carries the same scoped id as its approval (permission <-> tool join).
    assert!(events.lock().unwrap().iter().any(|e| e["type"] == "exec_command_begin" && e["callId"] == format!("{tid}:cmd-1")));
    c.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn interrupt_settles_within_grace() {
    let f = FakeCodex::new("0.174.0");
    let (c, events) = client(&f);
    start(&c).await;
    let c2 = c.clone();
    let turn = tokio::spawn(async move { c2.send_turn_and_wait("[hang] forever", TurnOptions::default()).await });
    tokio::time::timeout(Duration::from_secs(10), async {
        while c.turn_id().is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let r = c.abort_turn_with_fallback(Duration::from_secs(5), true).await;
    assert!(r.had_active_turn && r.aborted && !r.forced_restart, "{r:?}");
    assert!(turn.await.unwrap().unwrap(), "turn resolves as aborted");
    assert!(types(&events).contains(&"turn_aborted".to_string()));
    assert_eq!(f.requests("turn/interrupt").len(), 1);
    // Nothing to abort now.
    assert!(!c.abort_turn_with_fallback(Duration::from_secs(1), true).await.had_active_turn);
    c.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn force_restart_resumes_thread_when_interrupt_hangs() {
    let f = FakeCodex::new("0.174.0");
    let (c, events) = client(&f);
    let tid = start(&c).await;
    c.send_turn_and_wait("first", TurnOptions::default()).await.unwrap();
    let pid1 = c.pid();
    let c2 = c.clone();
    let turn = tokio::spawn(async move { c2.send_turn_and_wait("[hang-hard] stuck", TurnOptions::default()).await });
    tokio::time::timeout(Duration::from_secs(10), async {
        while c.turn_id().is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let r = c.abort_turn_with_fallback(Duration::from_millis(500), true).await;
    assert!(r.forced_restart && r.resumed_thread && r.aborted, "{r:?}");
    assert!(turn.await.unwrap().unwrap());
    assert!(events.lock().unwrap().iter().any(|e| e["type"] == "turn_aborted" && e["forced_restart"] == true));
    assert_ne!(c.pid(), pid1, "a new app-server process");
    assert_eq!(c.thread_id().as_deref(), Some(tid.as_str()));
    let resume = &f.requests("thread/resume")[0]["params"];
    assert_eq!((resume["threadId"].clone(), resume["model"].clone(), resume["cwd"].clone()), (json!(tid), json!("gpt-test"), json!("/tmp/project")), "resumed with remembered defaults");
    assert!(!c.send_turn_and_wait("follow up after reconnect", TurnOptions::default()).await.unwrap());
    c.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn fork_read_rollback_inject_and_goals() {
    let f = FakeCodex::new("0.174.0");
    let (c, events) = client(&f);
    let tid = start(&c).await;
    c.send_turn_and_wait("one", TurnOptions::default()).await.unwrap();
    c.send_turn_and_wait("two", TurnOptions::default()).await.unwrap();
    let read = c.read_thread(&tid, true).await.unwrap();
    assert_eq!(read["thread"]["turns"].as_array().unwrap().len(), 2);
    let points = happy_codex::fork::list_codex_rewind_points(&read["thread"]);
    assert_eq!(points.iter().map(|p| p["text"].as_str().unwrap()).collect::<Vec<_>>(), ["one", "two"]);
    let cut = points[1]["itemId"].as_str().unwrap().to_owned();
    let new_id = happy_codex::fork::fork_codex_thread(&c, &tid, Some("/tmp/fork"), Some(&cut)).await.unwrap();
    assert_ne!(new_id, tid);
    assert_eq!(f.requests("thread/rollback")[0]["params"], json!({"threadId": new_id, "numTurns": 1}));
    assert_eq!(f.requests("thread/inject_items")[0]["params"]["items"], json!([{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "two"}]}]));
    assert_eq!(f.requests("thread/fork")[0]["params"]["cwd"], "/tmp/fork");
    let missing = happy_codex::fork::fork_codex_thread(&c, &tid, None, Some("nope")).await.unwrap_err();
    assert!(matches!(missing, happy_codex::fork::ForkError::RewindPointNotFound { .. }));

    let g = c.set_goal(&new_id, "finish the task").await.unwrap();
    assert_eq!(g["goal"]["objective"], "finish the task");
    assert_eq!(c.clear_goal(&new_id).await.unwrap(), json!({"cleared": true}));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let t = types(&events);
    assert!(t.contains(&"thread_goal_updated".into()) && t.contains(&"thread_goal_cleared".into()), "{t:?}");

    c.clear_thread_state();
    assert!(!c.has_active_thread());
    let next = c.start_thread(ThreadOptions::default()).await.unwrap().thread_id;
    assert_ne!(next, new_id);
    c.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn machine_rpcs_and_version_gate() {
    let f = FakeCodex::new("0.174.0");
    let (c, _) = client(&f);
    let tid = start(&c).await;
    c.send_turn_and_wait("only", TurnOptions::default()).await.unwrap();
    c.disconnect().await;
    let opts = ClientOptions { program: f.program.clone(), ..Default::default() };
    let r = happy_codex::fork::rpc_codex_list_rewind_points(opts.clone(), json!({"codexThreadId": tid})).await.unwrap();
    assert_eq!(r["points"][0]["text"], "only");
    let r = happy_codex::fork::rpc_codex_fork_thread(opts.clone(), json!({"directory": "/w", "codexThreadId": tid})).await.unwrap();
    assert_eq!(r["type"], "success");
    let e = happy_codex::fork::rpc_codex_duplicate_thread(opts.clone(), json!({"directory": "/w", "codexThreadId": tid, "cutAfterItemId": "missing"})).await.unwrap_err();
    assert!(e.contains("no longer present"), "{e}");
    assert_eq!(happy_codex::fork::rpc_codex_fork_thread(opts, json!({"codexThreadId": tid})).await.unwrap_err(), "directory is required");

    let old = FakeCodex::new("0.99.0");
    let (c, _) = client(&old);
    assert!(c.connect().await.unwrap_err().starts_with("Codex CLI is not installed"));
    let mid = FakeCodex::new("0.130.0");
    let (c, _) = client(&mid);
    c.connect().await.unwrap();
    assert!(!c.supports_goal_actions());
    c.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn process_exit_fails_pending_and_resolves_turn() {
    let f = FakeCodex::new("0.174.0");
    let (c, _) = client(&f);
    start(&c).await;
    let c2 = c.clone();
    let turn = tokio::spawn(async move { c2.send_turn_and_wait("[hang] x", TurnOptions::default()).await });
    tokio::time::timeout(Duration::from_secs(10), async {
        while c.turn_id().is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let pid = c.pid().unwrap();
    // SAFETY: killing our own child process.
    unsafe {
        libc::kill(pid as i32, libc::SIGKILL);
    }
    assert!(tokio::time::timeout(Duration::from_secs(5), turn).await.unwrap().unwrap().unwrap(), "pending turn treated as aborted");
    assert!(!c.is_connected());
    assert!(c.read_thread("x", true).await.is_err());
    c.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn legacy_codex_event_protocol() {
    let f = FakeCodex::new("0.174.0");
    let (c, events) = client(&f);
    start(&c).await;
    assert!(!c.send_turn_and_wait("[legacy] hi", TurnOptions::default()).await.unwrap());
    let t = types(&events);
    assert_eq!(t, ["task_started", "agent_reasoning_delta", "agent_reasoning_delta", "agent_reasoning", "agent_message", "token_count", "task_complete"], "turn/completed after a legacy task_complete is deduplicated");
    assert_eq!(c.notification_protocol(), happy_codex::protocol::NotificationProtocol::Legacy);
    c.disconnect().await;
}
