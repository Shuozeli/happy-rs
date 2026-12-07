//! Daemon session lifecycle without a server: a `Daemon` + control server in-process, with a
//! fake session launcher (`sh -c`) that reports itself over `/session-started` exactly like a
//! real session (hostPid = its own PID), then sleeps. Also runs the TS-vs-Rust control-server
//! differential harness when node/tsx are available.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use happy_client::Config;
use happy_daemon::control_server::ControlServer;
use happy_daemon::run::{Daemon, DaemonControl, DaemonOptions, Launcher, ShutdownSource};
use happy_daemon::types::*;
use serde_json::{json, Value};

/// Fake session: `$DAEMON_PORT` from the spawn's environmentVariables; `$MODE` = report|exit|silent.
const FAKE_SESSION: &str = r#"
case "$MODE" in
  exit) exit 3 ;;
  silent) exec sleep 30 ;;
esac
KEY=$(printf 'k%.0s' $(seq 32) | base64 -w0)
curl -s -o /dev/null -X POST "http://127.0.0.1:$DAEMON_PORT/session-started" -H 'content-type: application/json' \
  -d "{\"sessionId\":\"sess-$$\",\"metadata\":{\"hostPid\":$$,\"startedBy\":\"daemon\",\"path\":\"$PWD\",\"flavor\":\"claude\",\"args\":\"$*\",\"fork\":\"${HAPPY_FORK_CLAUDE_SESSION_ID:-}\",\"tok\":\"${CLAUDE_CODE_OAUTH_TOKEN:-}\",\"exp\":\"${EXPANDED:-}\"},\"encryption\":{\"encryptionKey\":\"$KEY\",\"encryptionVariant\":\"dataKey\",\"seq\":1,\"metadataVersion\":2,\"agentStateVersion\":3}}"
exec sleep 30
"#;

fn opts(home: &std::path::Path) -> DaemonOptions {
    let mut o = DaemonOptions::from_env(Config::new(home, "http://127.0.0.1:9", "1.2.6"));
    o.launcher = Launcher { program: "sh".into(), prefix_args: vec!["-c".into(), FAKE_SESSION.into(), "fake".into()] };
    o.webhook_timeout = Duration::from_secs(2);
    o
}

async fn post(port: u16, path: &str, body: Value) -> (u16, Value) {
    let r = reqwest::Client::new().post(format!("http://127.0.0.1:{port}{path}")).json(&body).send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap())
}

fn spawn_opts(dir: &str, port: u16, mode: &str) -> SpawnSessionOptions {
    SpawnSessionOptions {
        directory: dir.into(),
        approved_new_directory_creation: true,
        environment_variables: Some([("DAEMON_PORT".to_string(), port.to_string()), ("MODE".into(), mode.into())].into()),
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn spawn_track_stop_persist() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::env::set_var("Z_SECRET_FOR_TEST", "expanded-value");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let o = opts(home.path());
    let daemon = Daemon::new(&o, tx);
    let mut server = ControlServer::start(Arc::new(DaemonControl(daemon.clone()))).await.unwrap();
    let port = server.port;

    // 1. HTTP spawn: new directory is created (HTTP never asks for approval), webhook resolves it.
    let new_dir = work.path().join("created/sub");
    let (status, body) = post(port, "/spawn-session", json!({"directory": new_dir, "environmentVariables": {"DAEMON_PORT": port.to_string(), "MODE": "report"}, "modelMode": "haiku", "permissionMode": "default"})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["success"], true);
    assert_eq!(body["approvedNewDirectoryCreation"], true);
    let sid = body["sessionId"].as_str().unwrap().to_owned();
    assert!(new_dir.is_dir());
    let tracked = daemon.children().into_iter().find(|c| c.happy_session_id.as_deref() == Some(sid.as_str())).unwrap();
    assert_eq!((tracked.started_by.as_str(), tracked.is_child, tracked.directory_created), ("daemon", true, true));
    let md = tracked.metadata.unwrap();
    assert_eq!(md["path"], new_dir.to_str().unwrap());
    // argv: agent + daemon flags; claude 'default' permission mode is not forwarded.
    assert_eq!(md["args"], "claude --happy-starting-mode remote --started-by daemon --model haiku");

    // 2. RPC-style spawn with fork/token/env expansion.
    let mut so = spawn_opts(work.path().to_str().unwrap(), port, "report");
    so.token = Some("oauth-tok".into());
    so.resume_claude_session_id = Some("c0ffee".into());
    so.environment_variables.as_mut().unwrap().insert("EXPANDED".into(), "${Z_SECRET_FOR_TEST}".into());
    so.environment_variables.as_mut().unwrap().insert("HAPPY_RECONNECT_SESSION_ID".into(), "must-be-dropped".into());
    let SpawnSessionResult::Success { session_id: sid2 } = daemon.spawn_session(so).await else { panic!() };
    let md2 = daemon.children().into_iter().find(|c| c.happy_session_id.as_deref() == Some(sid2.as_str())).unwrap().metadata.unwrap();
    assert_eq!((md2["fork"].as_str(), md2["tok"].as_str(), md2["exp"].as_str()), (Some("c0ffee"), Some("oauth-tok"), Some("expanded-value")));
    assert!(md2["args"].as_str().unwrap().ends_with("--resume c0ffee"));

    // 3. /list (TS shape), externally-started sessions are tracked too.
    let (_, ext) = post(port, "/session-started", json!({"sessionId": "external-1", "metadata": {"hostPid": std::process::id()}})).await;
    assert_eq!(ext, json!({"status": "ok"}));
    let (_, list) = post(port, "/list", json!({})).await;
    let children = list["children"].as_array().unwrap();
    assert_eq!(children.len(), 3);
    assert_eq!(children[0], json!({"startedBy": "daemon", "happySessionId": sid, "pid": tracked.pid}));
    assert_eq!(children[2]["startedBy"], "happy directly - likely by user from terminal");

    // 4. sessions.json has both encrypted sessions (TS format), not the unencrypted external one.
    let persisted: Value = serde_json::from_str(&std::fs::read_to_string(home.path().join("sessions.json")).unwrap()).unwrap();
    assert_eq!(persisted["sessions"][&sid]["encryptionVariant"], "dataKey");
    assert_eq!(persisted["sessions"][&sid]["metadataVersion"], 2);
    assert!(persisted["sessions"].get("external-1").is_none());

    // 5. stop-session by id kills the process; exited session stays resumable.
    let (_, r) = post(port, "/stop-session", json!({"sessionId": sid})).await;
    assert_eq!(r, json!({"success": true}));
    let (_, r) = post(port, "/stop-session", json!({"sessionId": sid})).await;
    assert_eq!(r, json!({"success": false}));
    for _ in 0..50 {
        if !happy_daemon::control_client::pid_alive(tracked.pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!happy_daemon::control_client::pid_alive(tracked.pid));
    // stop by PID-<n>
    let pid2 = daemon.children().into_iter().find(|c| c.happy_session_id.as_deref() == Some(sid2.as_str())).unwrap().pid;
    assert!(daemon.stop_session(&format!("PID-{pid2}")));

    // 6. Failures keep the TS shapes.
    let r = daemon.spawn_session(spawn_opts(work.path().to_str().unwrap(), port, "exit")).await;
    assert!(matches!(&r, SpawnSessionResult::Error { error_message } if error_message.contains("exited before reporting")), "{r:?}");
    let r = daemon.spawn_session(spawn_opts(work.path().to_str().unwrap(), port, "silent")).await;
    assert!(matches!(&r, SpawnSessionResult::Error { error_message } if error_message.starts_with("Session webhook timeout for PID ")), "{r:?}");
    let mut so = spawn_opts(work.path().join("nope").to_str().unwrap(), port, "report");
    so.approved_new_directory_creation = false;
    assert_eq!(daemon.spawn_session(so).await, SpawnSessionResult::RequestToApproveDirectoryCreation { directory: work.path().join("nope").display().to_string() });
    let mut so = spawn_opts(work.path().to_str().unwrap(), port, "report");
    so.agent = Some("cursor".into());
    assert_eq!(daemon.spawn_session(so).await, SpawnSessionResult::error("Unsupported agent type: 'cursor'. Please update your CLI to the latest version."));
    let mut so = spawn_opts(work.path().to_str().unwrap(), port, "report");
    so.environment_variables.as_mut().unwrap().insert("ANTHROPIC_AUTH_TOKEN".into(), "${UNSET_VAR_FOR_HAPPY_TEST}".into());
    let SpawnSessionResult::Error { error_message } = daemon.spawn_session(so).await else { panic!() };
    assert!(error_message.starts_with("Session environment is invalid - environment variables not found in daemon: ANTHROPIC_AUTH_TOKEN references ${UNSET_VAR_FOR_HAPPY_TEST} which is not defined."));
    let file = work.path().join("file");
    std::fs::write(&file, "").unwrap();
    let SpawnSessionResult::Error { error_message } = daemon.spawn_session(spawn_opts(file.join("x").to_str().unwrap(), port, "report")).await else { panic!() };
    assert!(error_message.contains("A file already exists at this path"), "{error_message}");

    // 7. Resume: like TS, a session removed by stop-session is no longer known to this daemon...
    assert!(matches!(daemon.resume_session(&sid, None, None).await, SpawnSessionResult::Error { error_message } if error_message.contains("is not tracked by this daemon")));
    // ...but a new daemon instance reloads sessions.json; without a claudeSessionId (and no
    // server to ask) resume fails with the TS message.
    let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();
    let d2 = Daemon::new(&o, tx2);
    let f = d2.finished(&sid).unwrap();
    assert_eq!((f.started_by.as_str(), f.encryption.as_ref().unwrap().agent_state_version), ("persisted", 3));
    let SpawnSessionResult::Error { error_message } = d2.resume_session(&sid, None, None).await else { panic!() };
    assert_eq!(error_message, format!("Failed to resume session: Happy session {sid} is missing its Claude session ID."));

    // 9. /stop requests shutdown (source happy-cli).
    let (_, r) = post(port, "/stop", json!({})).await;
    assert_eq!(r, json!({"status": "stopping"}));
    let (src, _) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap();
    assert_eq!(src, ShutdownSource::HappyCli);
    server.stop().await;
    for c in daemon.children().into_iter().filter(|c| c.is_child) {
        happy_daemon::control_client::kill(c.pid, 15);
    }
}

fn tsx() -> Option<(PathBuf, PathBuf)> {
    let home = PathBuf::from(std::env::var("HOME").ok()?);
    let tsx = home.join("projects/happy/node_modules/.bin/tsx");
    let pkg = home.join("projects/happy/packages/happy-cli");
    let node_bin = home.join(".nvm/versions/node/v24.12.0/bin");
    (tsx.exists() && pkg.exists() && node_bin.exists()).then_some((tsx, pkg))
}

/// Differential test: TS `startDaemonControlServer` vs the Rust control server, same stubs.
#[test]
fn control_server_matches_ts() {
    let Some((tsx, pkg)) = tsx() else {
        eprintln!("skipping: tsx / happy-cli sources not found");
        return;
    };
    let exe = std::env::current_exe().unwrap();
    let stub = exe.parent().unwrap().parent().unwrap().join("examples").join("stub_control_server");
    assert!(stub.exists(), "build the example first: {}", stub.display());
    let home = tempfile::Builder::new().prefix("hdtest").tempdir_in("/tmp").unwrap();
    let path = format!("{}/.nvm/versions/node/v24.12.0/bin:{}", std::env::var("HOME").unwrap(), std::env::var("PATH").unwrap_or_default());
    let out = std::process::Command::new(tsx)
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/ts/control_compat.mts"))
        .args(["diff", stub.to_str().unwrap()])
        .current_dir(pkg)
        .env("PATH", path)
        .env("HAPPY_HOME_DIR", home.path())
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)));
    assert_eq!(report["mismatches"], json!([]), "{report:#}");
    assert!(report["cases"].as_u64().unwrap() >= 30 && report["callbacks"].as_u64().unwrap() >= 10);
    eprintln!("TS vs Rust control server: {} cases, {} callbacks, identical", report["cases"], report["callbacks"]);
}
