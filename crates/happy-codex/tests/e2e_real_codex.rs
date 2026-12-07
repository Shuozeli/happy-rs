//! Opt-in end to end (HAPPY_E2E=1): `run_codex` with the REAL `codex` binary on a local
//! happy-server (HAPPY_TEST_SERVER, default http://127.0.0.1:3917), driven by a simulated app.
//! One short turn that needs a shell approval (costs a few cents; model via
//! HAPPY_E2E_CODEX_MODEL, default gpt-6-luna at low effort), then a resume of the same thread
//! without a turn. Uses a temp HAPPY_HOME_DIR; never touches ~/.happy.

mod app;

use std::time::Duration;

use app::{account, server, wait};
use happy_codex::types::ReasoningEffort;
use happy_codex::{run_codex, CodexStartOptions};
use happy_protocol::state::PermissionMode;
use serde_json::{json, Value};

#[tokio::test(flavor = "multi_thread")]
async fn real_codex_session_end_to_end() {
    if std::env::var("HAPPY_E2E").is_err() {
        eprintln!("skipping (set HAPPY_E2E=1)");
        return;
    }
    if !std::process::Command::new("sh").args(["-c", "command -v codex"]).output().is_ok_and(|o| o.status.success()) {
        eprintln!("skipping: codex not installed");
        return;
    }
    let Some(url) = server().await else { return };
    let model = std::env::var("HAPPY_E2E_CODEX_MODEL").unwrap_or_else(|_| "gpt-6-luna".into());
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let (cfg, mut app) = account(&url, home.path()).await;
    let opts = CodexStartOptions {
        working_directory: Some(work.path().to_path_buf()),
        model: Some(model.clone()),
        effort: Some(ReasoningEffort::Low),
        permission_mode: Some(PermissionMode::Default),
        ..Default::default()
    };
    let runner = tokio::spawn(run_codex(cfg.clone(), opts.clone()));
    let path = work.path().display().to_string();
    app.attach(|md| md["path"] == path.as_str() && md["flavor"] == "codex").await;

    app.send("Run the shell command `touch e2e_marker.txt` in the current directory (it needs approval; request it). Then reply with exactly: DONE", json!({"permissionMode": "default"})).await;
    let req = wait("permission request", 180, async || {
        let st = app.state("agentState").await?;
        st["requests"].as_object()?.iter().find(|(_, r)| r["tool"] == "CodexBash").map(|(k, r)| (k.clone(), r.clone()))
    })
    .await;
    eprintln!("permission request {} {}", req.0, req.1);
    assert_eq!(app.rpc("permission", json!({"id": req.0, "approved": true, "decision": "approved"})).await, Value::Null);
    let envs = wait("turn-end", 240, async || {
        let e = app.envelopes().await;
        e.iter().any(|e| e["ev"]["t"] == "turn-end").then_some(e)
    })
    .await;
    let kinds: Vec<String> = envs.iter().map(|e| e["ev"]["t"].as_str().unwrap_or("").to_owned()).collect();
    eprintln!("envelope kinds: {kinds:?}");
    assert!(work.path().join("e2e_marker.txt").exists(), "approved command ran");
    assert!(envs.iter().any(|e| e["ev"]["t"] == "tool-call-start" && e["ev"]["call"] == req.0.as_str()), "tool call carries the permission id");
    assert!(envs.iter().any(|e| e["ev"]["t"] == "text" && e["ev"]["text"].as_str().is_some_and(|t| t.contains("DONE"))));
    assert!(envs.iter().any(|e| e["usage"]["input_tokens"].as_u64().is_some_and(|n| n > 0)), "usage envelope");
    let st = app.state("agentState").await.unwrap();
    assert_eq!(st["completedRequests"][&req.0]["status"], "approved");
    let md = wait("codexThreadId", 10, async || app.state("metadata").await.filter(|m| m["codexThreadId"].is_string())).await;
    let thread_id = md["codexThreadId"].as_str().unwrap().to_owned();
    match wait_opt(&app, 30).await {
        Some(t) => eprintln!("title via Happy MCP change_title: {t}"),
        None => panic!("the model never changed the title through the Happy MCP server"),
    }
    wait("ready", 30, async || app.events().await.iter().any(|e| e["type"] == "ready").then_some(())).await;

    assert_eq!(app.rpc("killSession", json!({})).await["success"], true);
    assert_eq!(tokio::time::timeout(Duration::from_secs(60), runner).await.unwrap().unwrap().unwrap(), 0);
    assert_eq!(app.state("metadata").await.unwrap()["lifecycleState"], "archived");

    // Resume the thread in a new session (`happy codex --resume <id>`), no model call.
    let runner = tokio::spawn(run_codex(cfg, CodexStartOptions { resume_thread_id: Some(thread_id.clone()), ..opts }));
    let sid1 = app.sid.clone();
    app.attach(|md| md["path"] == path.as_str() && md["lifecycleState"] == "running").await;
    assert_ne!(app.sid, sid1);
    wait("resume notice", 60, async || app.events().await.iter().any(|e| e["message"] == format!("Resumed Codex thread {thread_id}").as_str()).then_some(())).await;
    assert_eq!(wait("codexThreadId", 10, async || app.state("metadata").await.and_then(|m| m["codexThreadId"].as_str().map(str::to_owned))).await, thread_id);
    assert_eq!(app.rpc("killSession", json!({})).await["success"], true);
    assert_eq!(tokio::time::timeout(Duration::from_secs(60), runner).await.unwrap().unwrap().unwrap(), 0);
}

async fn wait_opt(app: &app::App, secs: u64) -> Option<String> {
    let end = std::time::Instant::now() + Duration::from_secs(secs);
    while std::time::Instant::now() < end {
        if let Some(t) = app.state("metadata").await.and_then(|m| m["summary"]["text"].as_str().map(str::to_owned)) {
            return Some(t);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    None
}
