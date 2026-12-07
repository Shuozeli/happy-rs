//! `run_codex` end to end against the local happy-server (HAPPY_TEST_SERVER, default
//! http://127.0.0.1:3917; skipped if unreachable) with the FAKE `codex app-server`, driven by a
//! simulated app: prompts, per-message mode/model/effort, approvals through the `permission`
//! RPC, abort, goal-action, /clear, ready events and killSession.

mod app;
mod fake;

use std::time::Duration;

use app::{account, server, wait};
use fake::FakeCodex;
use happy_codex::{run_codex, CodexStartOptions};
use serde_json::{json, Value};

fn texts(envs: &[Value]) -> Vec<String> {
    envs.iter().filter(|e| e["ev"]["t"] == "text").filter_map(|e| e["ev"]["text"].as_str().map(str::to_owned)).collect()
}

fn count(envs: &[Value], t: &str) -> usize {
    envs.iter().filter(|e| e["ev"]["t"] == t).count()
}

#[tokio::test(flavor = "multi_thread")]
async fn codex_session_with_fake_app_server() {
    let Some(url) = server().await else { return };
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let f = FakeCodex::new("0.174.0");
    let (cfg, mut app) = account(&url, home.path()).await;
    let opts = CodexStartOptions { started_by_daemon: true, codex_path: Some(f.program.clone()), working_directory: Some(work.path().to_path_buf()), model: Some("gpt-start".into()), ..Default::default() };
    let runner = tokio::spawn(run_codex(cfg, opts));
    let path = work.path().display().to_string();
    app.attach(|md| md["path"] == path.as_str()).await;

    let md = app.state("metadata").await.unwrap();
    assert_eq!((md["flavor"].clone(), md["startedBy"].clone(), md["lifecycleState"].clone(), md["dangerouslySkipPermissions"].clone()), (json!("codex"), json!("daemon"), json!("running"), json!(true)));
    let st = wait("agent state", 10, async || app.state("agentState").await).await;
    // permissionHandler.reset() at startup (the server ignores agentState on create, like TS).
    assert_eq!(st, json!({"requests": {}, "completedRequests": {}}));

    // 1. Plain prompt in the launch mode (yolo, gpt-start, medium).
    app.send("hello", json!({})).await;
    let envs = wait("first turn", 30, async || {
        let e = app.envelopes().await;
        (count(&e, "turn-end") >= 1).then_some(e)
    })
    .await;
    assert_eq!(texts(&envs), ["echo: hello"]);
    assert_eq!(count(&envs, "turn-start"), 1);
    assert!(envs.iter().any(|e| e["ev"]["t"] == "service" && e["usage"]["input_tokens"] == 60 && e["usage"]["cache_read_input_tokens"] == 40), "token usage envelope");
    let ts = &f.requests("thread/start")[0]["params"];
    assert_eq!((ts["model"].clone(), ts["approvalPolicy"].clone(), ts["sandbox"].clone(), ts["cwd"].clone()), (json!("gpt-start"), json!("never"), json!("danger-full-access"), json!(path)));
    assert!(ts["config"]["mcp_servers"]["happy"]["url"].as_str().unwrap().starts_with("http://127.0.0.1:"));
    let turn = &f.requests("turn/start")[0]["params"];
    assert_eq!((turn["model"].clone(), turn["effort"].clone(), turn["sandboxPolicy"].clone()), (json!("gpt-start"), json!("medium"), json!({"type": "dangerFullAccess"})));
    let prompt = turn["input"][0]["text"].as_str().unwrap();
    assert!(prompt.starts_with("hello\n\n<happy-system>\n") && prompt.contains("happy__change_title"), "first prompt carries the title instruction: {prompt}");
    let tid = f.requests("thread/start").len();
    assert_eq!(tid, 1);
    let thread_id = wait("codexThreadId", 10, async || app.state("metadata").await?["codexThreadId"].as_str().map(str::to_owned)).await;
    wait("ready", 10, async || app.events().await.iter().any(|e| e["type"] == "ready").then_some(())).await;

    // 2. Per-message mode: default -> untrusted/workspace-write; approval via the permission RPC.
    app.send("[exec-approval] please", json!({"permissionMode": "default", "model": "gpt-x", "effort": "low", "appendSystemPrompt": "CHIPS"})).await;
    let req_id = wait("permission request", 30, async || {
        let st = app.state("agentState").await?;
        st["requests"].as_object()?.iter().find(|(_, r)| r["tool"] == "CodexBash").map(|(k, _)| k.clone())
    })
    .await;
    assert_eq!(req_id, format!("{thread_id}:cmd-1"));
    let st = app.state("agentState").await.unwrap();
    assert_eq!(st["requests"][&req_id]["arguments"], json!({"command": ["touch approved.txt"], "cwd": "/tmp"}));
    assert_eq!(app.rpc("permission", json!({"id": req_id, "approved": true, "decision": "approved"})).await, Value::Null);
    let envs = wait("approved turn", 30, async || {
        let e = app.envelopes().await;
        (count(&e, "turn-end") >= 2).then_some(e)
    })
    .await;
    assert!(texts(&envs).contains(&"exec decision: accept".to_string()), "{:?}", texts(&envs));
    assert!(envs.iter().any(|e| e["ev"]["t"] == "tool-call-start" && e["ev"]["call"] == req_id.as_str() && e["ev"]["name"] == "CodexBash"), "tool call id == permission id");
    let st = wait("completed request", 10, async || app.state("agentState").await.filter(|s| s["completedRequests"][&req_id]["status"] == "approved")).await;
    assert_eq!(st["completedRequests"][&req_id]["decision"], "approved");
    let turn = &f.requests("turn/start")[1]["params"];
    assert_eq!((turn["model"].clone(), turn["effort"].clone(), turn["approvalPolicy"].clone(), turn["sandboxPolicy"].clone()), (json!("gpt-x"), json!("low"), json!("untrusted"), json!({"type": "workspaceWrite"})));
    let p2 = turn["input"][0]["text"].as_str().unwrap();
    assert!(p2.starts_with("<happy-system>\nCHIPS\n</happy-system>\n\n[exec-approval] please") && !p2.contains("change_title"), "{p2}");

    // 3. Deny keeps the mode; a decline goes back to Codex.
    app.send("[exec-approval] again", json!({})).await;
    let req2 = wait("second permission", 30, async || {
        let st = app.state("agentState").await?;
        st["requests"].as_object()?.keys().next().cloned()
    })
    .await;
    app.rpc("permission", json!({"id": req2, "approved": false, "decision": "denied"})).await;
    wait("denied turn", 30, async || texts(&app.envelopes().await).contains(&"exec decision: decline".to_string()).then_some(())).await;

    // 4. Abort a hanging turn.
    app.send("[hang] wait for me", json!({})).await;
    wait("hang turn started", 30, async || (f.requests("turn/start").len() >= 4 && count(&app.envelopes().await, "turn-start") >= 4).then_some(())).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    app.rpc("abort", json!({})).await;
    let envs = wait("cancelled turn-end", 30, async || {
        let e = app.envelopes().await;
        e.iter().any(|e| e["ev"]["t"] == "turn-end" && e["ev"]["status"] == "cancelled").then_some(e)
    })
    .await;
    assert_eq!(count(&envs, "turn-end"), 4);
    assert_eq!(f.requests("turn/interrupt").len(), 1);

    // 5. Goal action RPC.
    let r = app.rpc("goal-action", json!({"action": "edit", "objective": "ship it"})).await;
    assert_eq!(r, json!({"ok": true}));
    let st = wait("goal status", 10, async || app.state("agentState").await.filter(|s| s["agentGoalStatus"]["status"] == "active")).await;
    assert_eq!((st["agentGoalStatus"]["text"].clone(), st["agentGoalStatus"]["source"].clone(), st["agentGoalStatus"]["capabilities"].clone()), (json!("ship it"), json!("codex"), json!({"clear": true, "edit": true})));
    assert!(app.rpc("goal-action", json!({"action": "pause"})).await["error"].as_str().unwrap().contains("Unsupported Codex goal action"));
    // `/goal clear` typed as a message uses the goal API instead of a turn.
    let turns_before = f.requests("turn/start").len();
    app.send("/goal clear", json!({})).await;
    wait("goal cleared", 10, async || app.state("agentState").await.filter(|s| s["agentGoalStatus"]["status"] == "inactive").map(|_| ())).await;
    assert_eq!(f.requests("turn/start").len(), turns_before);

    // 6. /clear resets the thread.
    app.send("/clear", json!({})).await;
    wait("context reset", 15, async || app.events().await.iter().any(|e| e["message"] == "Context was reset").then_some(())).await;
    wait("codexThreadId removed", 10, async || app.state("metadata").await.filter(|m| m.get("codexThreadId").is_none()).map(|_| ())).await;
    // (the abort reset the append prompt; send a new one: injected again after the reset)
    app.send("after clear", json!({"appendSystemPrompt": "CHIPS2"})).await;
    wait("new thread", 30, async || (f.requests("thread/start").len() == 2 && texts(&app.envelopes().await).iter().any(|t| t.starts_with("echo: after clear"))).then_some(())).await;
    let p = f.requests("turn/start").last().unwrap()["params"]["input"][0]["text"].as_str().unwrap().to_owned();
    assert!(p.starts_with("<happy-system>\nCHIPS2\n</happy-system>\n\nafter clear") && !p.contains("change_title"), "{p}");

    // 7. The abort restored the launch mode (yolo: auto-approve); invalid remote values are
    //    ignored, model/effort survive the abort.
    app.send("[exec-approval] yolo now", json!({"permissionMode": "totally_unsafe", "effort": "ultra"})).await;
    wait("auto-approved turn", 30, async || texts(&app.envelopes().await).iter().filter(|t| *t == "exec decision: accept").count().eq(&2).then_some(())).await;
    assert!(app.state("agentState").await.unwrap()["requests"].as_object().is_none_or(|r| r.is_empty()));
    let turn = f.requests("turn/start").last().unwrap()["params"].clone();
    assert_eq!((turn["effort"].clone(), turn["model"].clone(), turn["approvalPolicy"].clone()), (json!("low"), json!("gpt-x"), json!("never")));

    // 8. killSession -> exit 0, archived.
    let r = app.rpc("killSession", json!({})).await;
    assert_eq!(r["success"], true);
    let code = tokio::time::timeout(Duration::from_secs(30), runner).await.unwrap().unwrap().unwrap();
    assert_eq!(code, 0);
    let md = app.state("metadata").await.unwrap();
    assert_eq!((md["lifecycleState"].clone(), md["archivedBy"].clone(), md["archiveReason"].clone()), (json!("archived"), json!("cli"), json!("User terminated")));

    // 9. Daemon-style fork: a new session resumes the (forked) thread and backfills its history.
    //    (Only test in this binary, so the process env is ours.)
    std::env::set_var("HAPPY_FORK_CODEX_THREAD_ID", &thread_id);
    let home2 = tempfile::tempdir().unwrap();
    let (cfg2, mut app2) = account(&url, home2.path()).await;
    let opts = CodexStartOptions { started_by_daemon: true, codex_path: Some(f.program.clone()), working_directory: Some(work.path().to_path_buf()), resume_thread_id: Some(thread_id.clone()), ..Default::default() };
    let runner = tokio::spawn(run_codex(cfg2, opts));
    app2.attach(|md| md["path"] == path.as_str()).await;
    std::env::remove_var("HAPPY_FORK_CODEX_THREAD_ID");
    let envs = wait("backfill", 30, async || {
        let e = app2.envelopes().await;
        (count(&e, "turn-end") >= 4).then_some(e)
    })
    .await;
    let users: Vec<&str> = envs.iter().filter(|e| e["role"] == "user").filter_map(|e| e["ev"]["text"].as_str()).collect();
    assert_eq!(users, ["hello", "[exec-approval] please", "[exec-approval] again", "[hang] wait for me"], "Happy scaffolding stripped from replayed prompts");
    assert!(envs.iter().all(|e| e["id"].as_str().is_some()) && envs[0]["id"].as_str().unwrap().ends_with(":start"));
    assert!(texts(&envs).contains(&"echo: hello".to_string()));
    wait("resume notice", 10, async || app2.events().await.iter().any(|e| e["message"] == format!("Resumed Codex thread {thread_id}").as_str()).then_some(())).await;
    assert_eq!(wait("fork thread id", 10, async || app2.state("metadata").await.and_then(|m| m["codexThreadId"].as_str().map(str::to_owned))).await, thread_id);
    // The next prompt continues the resumed thread without the title instruction.
    app2.send("continued", json!({})).await;
    wait("continued", 30, async || texts(&app2.envelopes().await).contains(&"echo: continued".to_string()).then_some(())).await;
    let last = f.requests("turn/start").last().unwrap()["params"].clone();
    assert_eq!((last["threadId"].clone(), last["input"][0]["text"].clone()), (json!(thread_id), json!("continued")));
    app2.rpc("killSession", json!({})).await;
    assert_eq!(tokio::time::timeout(Duration::from_secs(30), runner).await.unwrap().unwrap().unwrap(), 0);
}
