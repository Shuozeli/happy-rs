//! Runner tests: `run_openclaw` in-process against the local happy-server (skipped when it is not
//! reachable) and the scripted fake gateway, driven by a simulated app. Temp HAPPY home, temp
//! device-identity home; never touches `~/.happy`, `~/openclaw` or `~/.openclaw`.

mod common;

use std::time::Duration;

use common::app::*;
use common::gateway::FakeGateway;
use happy_openclaw::{run_openclaw, OpenClawOptions};
use serde_json::{json, Value};

const MAIN: &str = "agent:main:main";

fn hello() -> Value {
    json!({"ok": true, "payload": {"server": {"host": "gw"}, "snapshot": {"sessionDefaults": {"mainSessionKey": MAIN}}, "auth": {"deviceToken": "dev-tok"}}})
}

fn chat(state: &str, extra: Value) -> Value {
    let mut p = json!({"runId": "run-1", "sessionKey": MAIN, "seq": 1, "state": state});
    for (k, v) in extra.as_object().unwrap() {
        p[k] = v.clone();
    }
    json!({"type": "event", "event": "chat", "payload": p})
}

fn text(t: &str) -> Value {
    json!({"message": {"role": "assistant", "content": [{"type": "text", "text": t}]}})
}

struct Run {
    work: tempfile::TempDir,
    _ident: tempfile::TempDir,
    runner: tokio::task::JoinHandle<Result<i32, happy_openclaw::RunError>>,
}

fn start(app: &App, url: &str) -> Run {
    let work = tempfile::tempdir().unwrap();
    let ident = tempfile::tempdir().unwrap();
    let mut o = OpenClawOptions {
        gateway_url: Some(url.to_owned()),
        gateway_token: Some("gw-token".into()),
        identity_home: Some(ident.path().to_path_buf()),
        openclaw_bin: Some("/nonexistent/openclaw".into()),
        ..Default::default()
    };
    o.common.started_by = Some("terminal".into());
    o.common.working_directory = Some(work.path().to_path_buf());
    let runner = tokio::spawn(run_openclaw(app.cfg.clone(), o));
    Run {
        work,
        _ident: ident,
        runner,
    }
}

async fn exit_code(r: Run) -> Result<i32, happy_openclaw::RunError> {
    tokio::time::timeout(Duration::from_secs(20), r.runner)
        .await
        .expect("runner exits")
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn openclaw_turn_abort_kill() {
    if !server_up().await {
        eprintln!("skipping: no happy-server at {}", server());
        return;
    }
    let app = App::new().await;
    let gw = FakeGateway::start(&json!({
        "challenge": {"type": "event", "event": "connect.challenge", "payload": {"nonce": "n-1"}},
        "responses": {"connect": [hello()], "chat.send": [{"ok": true, "payload": {"runId": "run-1", "status": "started"}}]},
        "after": {"chat.send": [[
            chat("started", json!({})),
            chat("thinking", text("Considering")),
            chat("delta", text("Hello")),
            chat("tool", json!({"toolName": "bash", "toolArgs": {"cmd": "ls"}, "toolCallId": "tc-1"})),
            chat("delta", text("Hello there")),
            chat("final", text("Hello there!")),
        ]]}
    }))
    .await;
    let run = start(&app, &gw.url);
    let s = app.find_session(run.work.path()).await;
    let md = app.state(&s, "metadata").await.unwrap();
    assert_eq!(md["flavor"], "openclaw");
    assert_eq!(md["startedBy"], "terminal");

    app.send_user(&s, "say hi", json!({}), "m1").await;
    let bodies = app.wait_turn_ends(&s, 1).await;
    let evs = session_events(&bodies);
    let kinds: Vec<&str> = evs.iter().map(|e| e["t"].as_str().unwrap()).collect();
    eprintln!("envelopes: {kinds:?}");
    assert_eq!(kinds.first(), Some(&"turn-start"));
    assert!(evs
        .iter()
        .any(|e| e["t"] == "text" && e["thinking"] == true && e["text"] == "Considering"));
    let start = evs.iter().find(|e| e["t"] == "tool-call-start").unwrap();
    assert_eq!(
        (start["name"].clone(), start["args"].clone()),
        (json!("bash"), json!({"cmd": "ls"}))
    );
    // Text before the tool call is flushed by it; the rest arrives as one block at turn end.
    let texts: Vec<&str> = evs
        .iter()
        .filter(|e| e["t"] == "text" && e["thinking"].is_null())
        .map(|e| e["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["Hello", " there!"]);
    assert_eq!(evs.last().unwrap()["status"], "completed");
    wait("ready event", 10, async || {
        (ready_count(&app.messages(&s).await) >= 1).then_some(())
    })
    .await;

    // Gateway saw a signed connect with the CLI token and the prompt on the main session.
    let frames = gw.frames();
    let connect = frames.iter().find(|f| f["method"] == "connect").unwrap();
    assert_eq!(connect["params"]["auth"], json!({"token": "gw-token"}));
    assert_eq!(connect["params"]["device"]["nonce"], "n-1");
    assert_eq!(connect["params"]["client"]["id"], "node-host");
    let send = frames.iter().find(|f| f["method"] == "chat.send").unwrap();
    assert_eq!(send["params"]["sessionKey"], MAIN);
    assert_eq!(send["params"]["message"], "say hi");
    assert_eq!(send["params"]["thinking"], "low");

    // abort RPC -> chat.abort for the main session.
    app.rpc(&s, "abort", json!({})).await;
    wait("chat.abort", 10, async || {
        gw.frames()
            .iter()
            .find(|f| f["method"] == "chat.abort")
            .map(|f| f["params"].clone())
    })
    .await;
    assert_eq!(
        gw.frames()
            .iter()
            .find(|f| f["method"] == "chat.abort")
            .unwrap()["params"],
        json!({"sessionKey": MAIN})
    );

    let k = app.rpc(&s, "killSession", json!({})).await;
    assert_eq!(k["success"], true);
    assert_eq!(exit_code(run).await.unwrap(), 0);
    let md = app.wait_archived(&s).await;
    assert_eq!(
        (md["archivedBy"].clone(), md["archiveReason"].clone()),
        (json!("cli"), json!("Session ended"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn openclaw_chat_error_stops_runner() {
    if !server_up().await {
        eprintln!("skipping: no happy-server at {}", server());
        return;
    }
    let app = App::new().await;
    let gw = FakeGateway::start(&json!({
        "challenge": {"type": "event", "event": "connect.challenge", "payload": {"nonce": "n"}},
        "responses": {"connect": [hello()]},
        "after": {"chat.send": [[chat("delta", text("partial")), chat("error", json!({"errorMessage": "rate limited"}))]]}
    }))
    .await;
    let run = start(&app, &gw.url);
    let s = app.find_session(run.work.path()).await;
    app.send_user(&s, "go", json!({}), "m1").await;
    let bodies = app.wait_turn_ends(&s, 1).await;
    let evs = session_events(&bodies);
    assert!(evs
        .iter()
        .any(|e| e["t"] == "text" && e["text"] == "partial"));
    assert_eq!(evs.last().unwrap()["status"], "failed");
    // status:error stops the runner after the failed turn (TS: shouldExit).
    assert_eq!(exit_code(run).await.unwrap(), 0);
    app.wait_archived(&s).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn openclaw_gateway_disconnect_stops_runner() {
    if !server_up().await {
        eprintln!("skipping: no happy-server at {}", server());
        return;
    }
    let app = App::new().await;
    let gw = FakeGateway::start(&json!({
        "challenge": {"type": "event", "event": "connect.challenge", "payload": {"nonce": "n"}},
        "responses": {"connect": [hello()]}, "after": {}
    }))
    .await;
    let run = start(&app, &gw.url);
    let s = app.find_session(run.work.path()).await;
    wait("connected", 10, async || {
        gw.frames()
            .iter()
            .any(|f| f["method"] == "connect")
            .then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    gw.drop_clients();
    assert_eq!(exit_code(run).await.unwrap(), 0);
    app.wait_archived(&s).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn openclaw_pairing_required_fails() {
    if !server_up().await {
        eprintln!("skipping: no happy-server at {}", server());
        return;
    }
    let app = App::new().await;
    let gw = FakeGateway::start(&json!({
        "challenge": {"type": "event", "event": "connect.challenge", "payload": {"nonce": "n"}},
        "responses": {"connect": [{"ok": false, "error": {"code": "NOT_PAIRED", "message": "requestId: abcd-1234"}}]}, "after": {}
    }))
    .await;
    let run = start(&app, &gw.url);
    let s = app.find_session(run.work.path()).await;
    let e = exit_code(run).await.unwrap_err();
    assert_eq!(e.to_string(), "Device pairing required");
    // The `openclaw-pairing-required` event is dropped by AcpSessionManager (as in TS); the
    // session is archived on the way out.
    app.wait_archived(&s).await;
    // Identity was created in the temp identity home only.
    assert_eq!(
        gw.frames()[0]["params"]["device"]["id"]
            .as_str()
            .unwrap()
            .len(),
        64
    );
}
