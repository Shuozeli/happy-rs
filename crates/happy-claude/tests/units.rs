use std::sync::{Arc, Mutex};
use std::time::Duration;

use happy_claude::outgoing::OutgoingQueue;
use happy_claude::usage_limits::*;
use happy_claude::util::*;
use happy_protocol::state::{UsageLimitStatus, UsageLimits};
use serde_json::json;

#[test]
fn helpers() {
    assert_eq!(trim_ident("\n    a\n      b\n\n"), "a\n  b");
    let args = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    assert_eq!(resume_from_args(&args(&["--resume", "aa-bb"])), Some("aa-bb".into()));
    assert_eq!(resume_from_args(&args(&["--resume", "--x"])), None);
    assert_eq!(consume_one_time_flags(&args(&["--continue", "--resume", "a-b", "--model", "x", "--resume"])), args(&["--model", "x"]));
    let mut env = std::collections::BTreeMap::new();
    env.insert("no_proxy".to_string(), "example.com,localhost".to_string());
    ensure_local_proxy_bypass(&mut env);
    assert_eq!(env["NO_PROXY"], "example.com,localhost,127.0.0.1,::1");
    assert_eq!(launch_failure_message(Some("\u{1b}[31mspawn   ENOENT\u{1}\n claude ")), "Process exited unexpectedly: spawn ENOENT claude");
    assert_eq!(launch_failure_message(None), "Process exited unexpectedly");
    assert!(launch_failure_message(Some(&"x".repeat(400))).ends_with("x…"));
    assert_eq!(detect_image_mime(b"\x89PNG...."), Some("image/png"));
    assert_eq!(detect_image_mime(b"RIFF\0\0\0\0WEBPx"), Some("image/webp"));
    assert_eq!(detect_image_mime(b"nope"), None);
    let m = json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "name": "AskUserQuestion", "id": "q1"}, {"type": "tool_use", "name": "Bash", "id": "b"}]}});
    assert_eq!(ask_user_question_ids(&m), vec!["q1"]);
    let p = project_path(std::path::Path::new("/home/x/my proj.v2"));
    assert!(p.ends_with("projects/-home-x-my-proj-v2"), "{}", p.display());
}

#[test]
fn check_session_streams() {
    let dir = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("CLAUDE_CONFIG_DIR", dir.path()) };
    let proj = project_path(std::path::Path::new("/w"));
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("s1.jsonl"), "\n{bad\n{\"type\":\"x\"}\n{\"uuid\":\"u\"}\n").unwrap();
    std::fs::write(proj.join("s2.jsonl"), "{\"uuid\":\"\"}\n").unwrap();
    assert!(claude_check_session("s1", std::path::Path::new("/w")));
    assert!(!claude_check_session("s2", std::path::Path::new("/w")));
    assert!(!claude_check_session("missing", std::path::Path::new("/w")));
    unsafe { std::env::remove_var("CLAUDE_CONFIG_DIR") };
}

#[test]
fn usage_limits() {
    let (w, u) = from_rate_limit_event(&json!({"status": "allowed_warning", "rateLimitType": "five_hour", "utilization": 0.913, "resetsAt": 1_700_000_000}));
    let w = w.unwrap();
    assert!(u.is_none());
    assert_eq!(serde_json::to_value(&w).unwrap(), json!({"id": "five_hour", "status": "allowed_warning", "utilization": 91.3, "resetsAt": 1_700_000_000_000i64}));
    let (_, u) = from_rate_limit_event(&json!({"status": "rejected"}));
    let u = u.unwrap();
    let ws = windows_from_get_usage(&json!({"five_hour": {"utilization": 40, "resets_at": "2025-01-01T00:00:00Z"}, "extra_usage": {"utilization": 1}, "seven_day": {"utilization": null, "resets_at": null}}));
    assert_eq!(serde_json::to_value(&ws).unwrap(), json!([{"id": "five_hour", "status": "allowed", "utilization": 40, "resetsAt": 1735689600000i64}, {"id": "seven_day", "utilization": null, "resetsAt": null}]));
    let merged = merge(None, &UsageLimitsPatch { captured_at: 1, windows: ws, unbound: Some(u), replace: false });
    assert_eq!(merged.windows[0].status, Some(UsageLimitStatus::Rejected), "unbound lands on the highest-utilization window");
    let again = merge(Some(&merged), &UsageLimitsPatch { captured_at: 2, windows: vec![w], unbound: None, replace: false });
    assert_eq!(again.windows.len(), 2, "same-id window replaced in place");
    assert_eq!(serde_json::to_value(&again.windows[0].utilization).unwrap(), json!(91.3));
    let replaced = merge(Some(&again), &UsageLimitsPatch { captured_at: 3, windows: vec![], unbound: None, replace: true });
    assert_eq!(replaced, UsageLimits { captured_at: 3, windows: vec![], extra: Default::default() });
    assert_eq!(parse_iso_ms("2024-02-29T12:30:00.5+02:00"), Some(1709202600500));
}

#[tokio::test]
async fn outgoing_queue_holds_tool_calls_in_order() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let s2 = sent.clone();
    let q = OutgoingQueue::new(move |m| s2.lock().unwrap().push(m["n"].as_i64().unwrap()));
    q.enqueue(json!({"type": "user", "n": 1}));
    q.enqueue_delayed(json!({"type": "assistant", "n": 2}), Some(Duration::from_millis(250)), vec!["t1".into()]);
    q.enqueue(json!({"type": "system", "n": 99}));
    q.enqueue(json!({"type": "user", "n": 3}));
    assert_eq!(*sent.lock().unwrap(), vec![1], "held behind the delayed assistant");
    q.release_tool_call("t1");
    assert_eq!(*sent.lock().unwrap(), vec![1, 2, 3], "released early, system dropped, order kept");
    q.enqueue_delayed(json!({"type": "assistant", "n": 4}), Some(Duration::from_millis(50)), vec!["t2".into()]);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(sent.lock().unwrap().last(), Some(&4), "timer release");
    q.enqueue_delayed(json!({"type": "assistant", "n": 5}), Some(Duration::from_secs(10)), vec![]);
    q.flush();
    assert_eq!(sent.lock().unwrap().last(), Some(&5));
    assert_eq!(q.pending(), 0);
}

#[tokio::test]
async fn happy_mcp_server_change_title() {
    use happy_claude::happy_mcp::HappyMcpServer;
    let titles = Arc::new(Mutex::new(Vec::new()));
    let t2 = titles.clone();
    let srv = HappyMcpServer::start(move |t| {
        t2.lock().unwrap().push(t);
        Ok(())
    })
    .await
    .unwrap();
    let http = reqwest::Client::new();
    let rpc = |body: serde_json::Value| {
        let (http, url) = (http.clone(), srv.url.clone());
        async move { http.post(url).header("Accept", "application/json, text/event-stream").json(&body).send().await.unwrap() }
    };
    let init: serde_json::Value = rpc(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}})).await.json().await.unwrap();
    assert_eq!(init["result"]["serverInfo"]["name"], "Happy MCP");
    assert_eq!(rpc(json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await.status(), 202);
    let list: serde_json::Value = rpc(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).await.json().await.unwrap();
    assert_eq!(list["result"]["tools"][0]["name"], "change_title");
    assert_eq!(list["result"]["tools"][0]["title"], "Change Chat Title");
    let call: serde_json::Value = rpc(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "change_title", "arguments": {"title": "Fix login bug"}}})).await.json().await.unwrap();
    assert_eq!(call["result"]["content"][0]["text"], "Successfully changed chat title to: \"Fix login bug\"");
    assert_eq!(*titles.lock().unwrap(), vec!["Fix login bug".to_string()]);
}

#[tokio::test]
async fn hook_server_and_settings() {
    use happy_claude::hook_server::*;
    let got = Arc::new(Mutex::new(Vec::new()));
    let g2 = got.clone();
    let srv = HookServer::start(move |sid, data| g2.lock().unwrap().push((sid, data["source"].clone()))).await.unwrap();
    let http = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{}/hook/session-start", srv.port);
    assert_eq!(http.post(&url).body(r#"{"session_id":"abc","source":"startup"}"#).send().await.unwrap().text().await.unwrap(), "ok");
    http.post(&url).body(r#"{"sessionId":"def"}"#).send().await.unwrap();
    http.post(&url).body("not json").send().await.unwrap();
    assert_eq!(http.get(format!("http://127.0.0.1:{}/x", srv.port)).send().await.unwrap().status(), 404);
    assert_eq!(*got.lock().unwrap(), vec![("abc".to_string(), json!("startup")), ("def".to_string(), json!(null))]);
    let home = tempfile::tempdir().unwrap();
    let p = generate_settings_file(home.path(), srv.port, "\"/bin/happy-rs\" hook-forward").unwrap();
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
    assert_eq!(v["hooks"]["SessionStart"][0]["hooks"][0]["command"], format!("\"/bin/happy-rs\" hook-forward {}", srv.port));
    cleanup_settings_file(&p);
    assert!(!p.exists());
}

#[test]
fn remote_display_keys_match_ts() {
    use happy_claude::remote_display::{interpret, Confirmation as C, KeyAction as A};
    assert_eq!(interpret(None, false, " ", false), A::ConfirmSwitch);
    assert_eq!(interpret(Some(C::Switch), false, " ", false), A::Switch);
    assert_eq!(interpret(None, false, "t", true), A::Switch, "Ctrl-T switches immediately");
    assert_eq!(interpret(None, false, "c", true), A::ConfirmExit);
    assert_eq!(interpret(Some(C::Exit), false, "c", true), A::Exit);
    assert_eq!(interpret(Some(C::Switch), false, "x", false), A::Reset, "other key cancels");
    assert_eq!(interpret(None, false, "x", false), A::None);
    assert_eq!(interpret(Some(C::Exit), true, "c", true), A::None, "ignored while an action runs");
}
