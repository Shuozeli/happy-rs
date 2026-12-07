//! End to end: `happy-rs daemon` against a local happy-server (standalone/PGlite, default
//! http://127.0.0.1:3917 or HAPPY_TEST_SERVER; skipped when unreachable), with a simulated
//! mobile app on a user-scoped socket. Spawns real `happy-rs claude` sessions but never sends
//! them a prompt (no model usage). Everything lives in a temp HAPPY_HOME_DIR.
//!
//! When node + tsx + the happy-cli sources are present, the TS `daemon/controlClient.ts`
//! functions are also driven against the running Rust daemon.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use happy_client::api::auth_get_token;
use happy_client::persistence::*;
use happy_client::Config;
use happy_protocol::b64;
use happy_protocol::crypto::{self, EncryptionKey, Variant};
use serde_json::{json, Value};

async fn wait<T>(what: &str, secs: u64, mut f: impl AsyncFnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f().await {
            return v;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

fn pid_alive(pid: u64) -> bool {
    Path::new(&format!("/proc/{pid}")).exists() && !std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default().contains(") Z ")
}

/// Kills anything we started if the test fails half-way.
struct Cleanup {
    home: PathBuf,
    pids: Vec<u64>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let state: Option<Value> = std::fs::read_to_string(self.home.join("daemon.state.json")).ok().and_then(|s| serde_json::from_str(&s).ok());
        let mut pids = self.pids.clone();
        pids.extend(state.and_then(|s| s["pid"].as_u64()));
        for p in pids {
            let _ = Command::new("kill").arg(p.to_string()).stderr(std::process::Stdio::null()).status();
        }
    }
}

struct Env {
    home: PathBuf,
    url: String,
    extra: Vec<(String, String)>,
}

impl Env {
    fn cmd(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_happy-rs"))
            .args(args)
            .env("HAPPY_HOME_DIR", &self.home)
            .env("HAPPY_SERVER_URL", &self.url)
            .env("HAPPY_DAEMON_HEARTBEAT_INTERVAL", "1000")
            .env_remove("HAPPY_DAEMON_SESSION_COMMAND")
            .env_remove("CLAUDECODE")
            .env_remove("CLAUDE_CODE_ENTRYPOINT")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("CLAUDE_CODE_EXECPATH")
            .envs(self.extra.iter().cloned())
            .output()
            .unwrap()
    }

    fn state(&self) -> Option<Value> {
        serde_json::from_str(&std::fs::read_to_string(self.home.join("daemon.state.json")).ok()?).ok()
    }
}

/// TS controlClient.ts call via tsx, or `None` when the toolchain is unavailable.
fn ts_client(home: &Path, op: &[&str]) -> Option<Value> {
    let h = PathBuf::from(std::env::var("HOME").ok()?);
    let (tsx, pkg, node) = (h.join("projects/happy/node_modules/.bin/tsx"), h.join("projects/happy/packages/happy-cli"), h.join(".nvm/versions/node/v24.12.0/bin"));
    if !(tsx.exists() && pkg.exists() && node.exists()) {
        return None;
    }
    let out = Command::new(tsx)
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/../happy-daemon/tests/ts/control_compat.mts"))
        .arg("client")
        .args(op)
        .current_dir(pkg)
        .env("PATH", format!("{}:{}", node.display(), std::env::var("PATH").unwrap_or_default()))
        .env("HAPPY_HOME_DIR", home)
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("ts client {op:?}: {}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)));
    Some(v["result"].clone())
}

#[tokio::test(flavor = "multi_thread")]
async fn daemon_against_local_server() {
    let url = std::env::var("HAPPY_TEST_SERVER").unwrap_or_else(|_| "http://127.0.0.1:3917".into());
    if !reqwest::get(&url).await.is_ok_and(|r| r.status().is_success()) {
        eprintln!("skipping: no happy-server at {url}");
        return;
    }
    let home_dir = tempfile::Builder::new().prefix("happy-daemon-e2e").tempdir_in("/tmp").unwrap();
    let work = tempfile::tempdir().unwrap();
    let home = home_dir.path().to_path_buf();
    let mut cleanup = Cleanup { home: home.clone(), pids: vec![] };
    let env = Env { home: home.clone(), url: url.clone(), extra: vec![] };
    let cfg = Config::new(&home, &url, "1.2.6");

    // Account + dataKey credentials + machine id, like a logged-in CLI.
    let secret: [u8; 32] = crypto::random_array();
    let token = auth_get_token(&cfg, &secret).await.unwrap();
    write_credentials(&cfg, &Credentials { token: token.clone(), keys: CredentialKeys::DataKey { public_key: crypto::content_public_key_from_seed(&secret), machine_key: crypto::random_array() } }).unwrap();
    let machine_id = happy_client::api::ensure_machine_id(&cfg, true).await.unwrap();
    let content_secret = crypto::content_secret_key_from_seed(&secret);

    // ---- start (detached) ----
    let out = env.cmd(&["daemon", "start"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "Daemon started successfully");
    let state = env.state().unwrap();
    let (daemon_pid, port) = (state["pid"].as_u64().unwrap(), state["httpPort"].as_u64().unwrap());
    // daemon.state.json: TS key order and fields.
    let keys: Vec<&str> = state.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(&keys[..4], ["pid", "httpPort", "startTime", "startedWithCliVersion"]);
    assert_eq!(state["startedWithCliVersion"], "1.2.6");
    assert!(state["daemonLogPath"].as_str().unwrap().ends_with("-daemon.log"));
    assert_eq!(std::fs::read_to_string(home.join("daemon.state.json.lock")).unwrap(), daemon_pid.to_string());

    // ---- the app sees the machine ----
    let http = reqwest::Client::new();
    let get = |path: String| {
        let (http, url, token) = (http.clone(), url.clone(), token.clone());
        async move { http.get(format!("{url}{path}")).bearer_auth(&token).send().await.ok()?.json::<Value>().await.ok() }
    };
    let (mkey, md, ds) = wait("machine daemonState running", 20, async || {
        let ms = get("/v1/machines".into()).await?;
        let m = ms.as_array()?.iter().find(|m| m["id"] == machine_id.as_str())?.clone();
        let k = EncryptionKey::new(crypto::unwrap_data_key(&b64::decode(m["dataEncryptionKey"].as_str()?).ok()?, &content_secret)?, Variant::DataKey);
        let ds: Value = k.decrypt_b64(m["daemonState"].as_str()?)?;
        let md: Value = k.decrypt_b64(m["metadata"].as_str()?)?;
        (ds["status"] == "running").then_some((k, md, ds))
    })
    .await;
    assert_eq!((ds["pid"].as_u64(), ds["httpPort"].as_u64()), (Some(daemon_pid), Some(port)));
    assert!(ds["startedAt"].is_number());
    assert_eq!(md["happyCliVersion"], "1.2.6");
    assert_eq!(md["happyHomeDir"], home.to_str().unwrap());
    assert_eq!(md["platform"], "linux");
    assert_eq!(md["resumeSupport"]["rpcAvailable"], true);
    assert!(md["cliAvailability"]["claude"].is_boolean() && md["host"].is_string());

    let mut o = socketio::ManagerOptions::default();
    o.engine.path = "/v1/updates".into();
    o.engine.transports = vec![socketio::TransportKind::Websocket];
    let m = socketio::Manager::new(&url, o);
    let app = m.socket("/", socketio::SocketOptions { auth: socketio::Auth::Static(json!({"token": token, "clientType": "user-scoped"})), ..Default::default() });
    let mut aev = app.take_events().unwrap();
    while !matches!(aev.recv().await.unwrap(), socketio::SocketEvent::Connect { .. }) {}
    tokio::spawn(async move { while aev.recv().await.is_some() {} });
    // Machine RPC: Ok(decrypted result) or Err(error string).
    let rpc = |method: &str, params: Value| {
        let (app, mkey, m) = (app.clone(), mkey.clone(), format!("{machine_id}:{method}"));
        async move {
            let r = app.timeout(Duration::from_secs(30)).emit_with_ack("rpc-call", vec![json!({"method": m, "params": mkey.encrypt_b64(&params)}).into()]).await.unwrap();
            let r = r[0].to_json().unwrap();
            assert_eq!(r["ok"], true, "{m}: {r}");
            let v: Value = mkey.decrypt_b64(r["result"].as_str().unwrap()).unwrap();
            match v.get("error").and_then(Value::as_str) {
                Some(e) => Err(e.to_owned()),
                None => Ok(v),
            }
        }
    };

    // ---- spawn-happy-session ----
    let dir = work.path().join("proj");
    assert_eq!(rpc("spawn-happy-session", json!({})).await.unwrap_err(), "Directory is required");
    let r = rpc("spawn-happy-session", json!({"directory": dir, "approvedNewDirectoryCreation": false})).await.unwrap();
    assert_eq!(r, json!({"type": "requestToApproveDirectoryCreation", "directory": dir}));
    let r = rpc("spawn-happy-session", json!({"directory": dir, "machineId": machine_id, "approvedNewDirectoryCreation": true, "agent": "claude", "modelMode": "haiku", "permissionMode": "default"})).await.unwrap();
    assert_eq!(r["type"], "success", "{r}");
    let sid = r["sessionId"].as_str().unwrap().to_owned();
    assert!(dir.is_dir());

    // The session exists on the server, started by the daemon, in that directory.
    let (smd, skey) = wait("session on server", 10, async || {
        let v = get("/v1/sessions".into()).await?;
        let s = v["sessions"].as_array()?.iter().find(|s| s["id"] == sid.as_str())?.clone();
        let k = EncryptionKey::new(crypto::unwrap_data_key(&b64::decode(s["dataEncryptionKey"].as_str()?).ok()?, &content_secret)?, Variant::DataKey);
        Some((k.decrypt_b64::<Value>(s["metadata"].as_str()?)?, k))
    })
    .await;
    assert_eq!((smd["startedBy"].as_str(), smd["startedFromDaemon"].as_bool(), smd["path"].as_str(), smd["machineId"].as_str()), (Some("daemon"), Some(true), dir.to_str(), Some(machine_id.as_str())));
    let session_pid = smd["hostPid"].as_u64().unwrap();
    cleanup.pids.push(session_pid);

    // Tracked in /list (Rust client).
    let list = happy_client::daemon_control::list_sessions(&cfg).await;
    assert!(list.contains(&json!({"startedBy": "daemon", "happySessionId": sid, "pid": session_pid})), "{list:?}");

    // sessions.json carries the resume data (TS format) for that session's key.
    let persisted: Value = serde_json::from_str(&std::fs::read_to_string(home.join("sessions.json")).unwrap()).unwrap();
    let rec = &persisted["sessions"][&sid];
    assert_eq!((rec["encryptionVariant"].as_str(), rec["metadata"]["hostPid"].as_u64()), (Some("dataKey"), Some(session_pid)));
    assert_eq!(b64::decode(rec["encryptionKey"].as_str().unwrap()).unwrap(), skey.key.to_vec());

    // Machine-scope common RPCs (working dir = null) and fork-handler validation.
    let r = rpc("bash", json!({"command": "pwd", "cwd": dir})).await.unwrap();
    assert_eq!((r["success"].as_bool(), r["stdout"].as_str().map(str::trim)), (Some(true), dir.to_str()));
    assert_eq!(rpc("claude-list-rewind-points", json!({"directory": dir, "claudeSessionId": "x"})).await.unwrap_err(), "claudeSessionId must be a valid UUID");
    assert_eq!(rpc("claude-fork-session", json!({"directory": dir, "claudeSessionId": uuid_like()})).await.unwrap_err(), "Claude session file not found on this machine");

    // ---- TS controlClient against the Rust daemon ----
    let ts = ts_client(&home, &["check"]).is_some();
    if ts {
        assert_eq!(ts_client(&home, &["check"]).unwrap(), json!(true));
        let ts_list = ts_client(&home, &["list"]).unwrap();
        assert_eq!(ts_list, json!(happy_client::daemon_control::list_sessions(&cfg).await));
        // External session reported via the TS notify helper (hostPid = a sleeper we own).
        let mut sleeper = Command::new("sleep").arg("60").spawn().unwrap();
        let ext_md = json!({"hostPid": sleeper.id(), "path": "/x", "startedBy": "terminal"}).to_string();
        let enc = json!({"encryptionKey": b64::encode(&[9u8; 32]), "encryptionVariant": "legacy", "seq": 1, "metadataVersion": 1, "agentStateVersion": 1}).to_string();
        assert_eq!(ts_client(&home, &["notify", "ext-1", &ext_md, &enc]).unwrap(), json!({"status": "ok"}));
        let ts_list = ts_client(&home, &["list"]).unwrap();
        assert!(ts_list.as_array().unwrap().contains(&json!({"startedBy": "happy directly - likely by user from terminal", "happySessionId": "ext-1", "pid": sleeper.id()})));
        assert_eq!(ts_client(&home, &["stopSession", "ext-1"]).unwrap(), json!(true));
        assert_eq!(ts_client(&home, &["stopSession", "ext-1"]).unwrap(), json!(false));
        assert!(sleeper.wait().unwrap().signal().is_some());
        // Spawn through the TS helper: real second session, `{success, sessionId, approvedNewDirectoryCreation}`.
        let r = ts_client(&home, &["spawn", work.path().join("ts-spawned").to_str().unwrap()]).unwrap();
        assert_eq!((r["success"].as_bool(), r["approvedNewDirectoryCreation"].as_bool()), (Some(true), Some(true)), "{r}");
        let sid2 = r["sessionId"].as_str().unwrap().to_owned();
        let pid2 = happy_client::daemon_control::list_sessions(&cfg).await.iter().find(|c| c["happySessionId"] == sid2.as_str()).unwrap()["pid"].as_u64().unwrap();
        cleanup.pids.push(pid2);
        assert_eq!(ts_client(&home, &["stopSession", &sid2]).unwrap(), json!(true));
        wait("ts-spawned session exit", 10, async || (!pid_alive(pid2)).then_some(())).await;
        assert!(persisted_has(&home, &sid2));
    } else {
        eprintln!("note: tsx / happy-cli sources not found; skipping TS controlClient checks");
    }

    // ---- stop-session (RPC) ----
    assert_eq!(rpc("stop-session", json!({"sessionId": sid})).await.unwrap(), json!({"message": "Session stopped"}));
    wait("session process exit", 10, async || (!pid_alive(session_pid)).then_some(())).await;
    assert_eq!(rpc("stop-session", json!({"sessionId": sid})).await.unwrap_err(), "Session not found or failed to stop");
    assert!(!happy_client::daemon_control::list_sessions(&cfg).await.iter().any(|c| c["happySessionId"] == sid.as_str()));
    assert!(rpc("resume-happy-session", json!({"sessionId": sid})).await.unwrap_err().contains("is not tracked by this daemon"));

    // ---- stop the daemon: TS stopDaemon when available, else `happy-rs daemon stop` ----
    if ts {
        assert_eq!(ts_client(&home, &["stopDaemon"]).unwrap(), Value::Null);
    } else {
        assert!(env.cmd(&["daemon", "stop"]).status.success());
    }
    assert!(!pid_alive(daemon_pid), "daemon still alive");
    assert!(!home.join("daemon.state.json").exists() && !home.join("daemon.state.json.lock").exists());
    let shutdown_state = |k: EncryptionKey| {
        let mid = machine_id.clone();
        async move {
            let ms = get("/v1/machines".into()).await?;
            let m = ms.as_array()?.iter().find(|m| m["id"] == mid.as_str())?.clone();
            k.decrypt_b64::<Value>(m["daemonState"].as_str()?)
        }
    };
    let ds = wait("shutting-down", 10, async || shutdown_state(mkey.clone()).await.filter(|d| d["status"] == "shutting-down")).await;
    assert_eq!(ds["shutdownSource"], "happy-cli");
    assert!(ds["shutdownRequestedAt"].is_number());

    // ---- restart: a new daemon reloads sessions.json; resume reaches the launch stage ----
    let out = env.cmd(&["daemon", "start"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let pid_b = env.state().unwrap()["pid"].as_u64().unwrap();
    assert_ne!(pid_b, daemon_pid);
    wait("running again", 20, async || shutdown_state(mkey.clone()).await.filter(|d| d["status"] == "running" && d["pid"].as_u64() == Some(pid_b))).await;
    let status = String::from_utf8_lossy(&env.cmd(&["daemon", "status"]).stdout).into_owned();
    assert!(status.contains("✓ Daemon is running") && status.contains(&format!("PID:     {pid_b}")), "{status}");
    let log = String::from_utf8_lossy(&env.cmd(&["daemon", "logs"]).stdout).trim().to_owned();
    assert!(log.ends_with("-daemon.log") && Path::new(&log).exists() && log.contains(&format!("-pid-{pid_b}-")), "{log}");
    // The session never received a prompt, so it has no claudeSessionId even on the server.
    assert_eq!(rpc("resume-happy-session", json!({"sessionId": sid})).await.unwrap_err(), format!("Failed to resume session: Happy session {sid} is missing its Claude session ID."));
    // `daemon start` again: a daemon with our version already runs -> success, same daemon.
    assert!(env.cmd(&["daemon", "start"]).status.success());
    assert_eq!(env.state().unwrap()["pid"].as_u64(), Some(pid_b));

    // ---- stop-daemon via RPC from the app ----
    assert_eq!(rpc("stop-daemon", json!({})).await.unwrap(), json!({"message": "Daemon stop request acknowledged, starting shutdown sequence..."}));
    wait("daemon exit", 10, async || (!pid_alive(pid_b) && !home.join("daemon.state.json").exists()).then_some(())).await;
    let ds = wait("shutting-down (app)", 10, async || shutdown_state(mkey.clone()).await.filter(|d| d["status"] == "shutting-down" && d["pid"].as_u64() == Some(pid_b))).await;
    assert_eq!(ds["shutdownSource"], "happy-app");
    assert!(!home.join("daemon.state.json.lock").exists());
    let out = env.cmd(&["daemon", "stop"]);
    assert!(out.status.success());
    let out = env.cmd(&["daemon", "list"]);
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("No active sessions"));
    drop(cleanup);
}

/// The Rust daemon launching the TS CLI (`HAPPY_DAEMON_SESSION_COMMAND`). Opt-in:
/// HAPPY_TS_CLI_ENTRY=<path to happy dist/index.mjs of the version we report (1.2.6)>.
/// The TS session runs `ensureDaemonRunning()`, so this also proves TS accepts the Rust
/// daemon's state file as a matching daemon (it would otherwise replace it).
#[tokio::test(flavor = "multi_thread")]
async fn daemon_spawns_ts_cli_session() {
    let Ok(entry) = std::env::var("HAPPY_TS_CLI_ENTRY") else {
        eprintln!("skipping (set HAPPY_TS_CLI_ENTRY)");
        return;
    };
    let url = std::env::var("HAPPY_TEST_SERVER").unwrap_or_else(|_| "http://127.0.0.1:3917".into());
    if !reqwest::get(&url).await.is_ok_and(|r| r.status().is_success()) {
        eprintln!("skipping: no happy-server at {url}");
        return;
    }
    let home_dir = tempfile::Builder::new().prefix("happy-daemon-e2e-ts").tempdir_in("/tmp").unwrap();
    let home = home_dir.path().to_path_buf();
    let work = tempfile::tempdir().unwrap();
    let mut cleanup = Cleanup { home: home.clone(), pids: vec![] };
    let cfg = Config::new(&home, &url, "1.2.6");
    let secret: [u8; 32] = crypto::random_array();
    let token = auth_get_token(&cfg, &secret).await.unwrap();
    write_credentials(&cfg, &Credentials { token: token.clone(), keys: CredentialKeys::DataKey { public_key: crypto::content_public_key_from_seed(&secret), machine_key: crypto::random_array() } }).unwrap();
    let machine_id = happy_client::api::ensure_machine_id(&cfg, true).await.unwrap();
    let content_secret = crypto::content_secret_key_from_seed(&secret);
    let node_bin = format!("{}/.nvm/versions/node/v24.12.0/bin", std::env::var("HOME").unwrap());
    let env = Env {
        home: home.clone(),
        url: url.clone(),
        extra: vec![
            ("HAPPY_DAEMON_SESSION_COMMAND".into(), json!(["node", "--no-warnings", "--no-deprecation", entry]).to_string()),
            ("PATH".into(), format!("{node_bin}:{}", std::env::var("PATH").unwrap())),
        ],
    };
    let out = env.cmd(&["daemon", "start"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let daemon_pid = env.state().unwrap()["pid"].as_u64().unwrap();

    let r = happy_client::daemon_control::spawn_session(&cfg, work.path().to_str().unwrap(), None).await.unwrap();
    assert_eq!((r["success"].as_bool(), r["approvedNewDirectoryCreation"].as_bool()), (Some(true), Some(true)), "{r}");
    let sid = r["sessionId"].as_str().unwrap().to_owned();
    let http = reqwest::Client::new();
    let v: Value = http.get(format!("{url}/v1/sessions")).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    let s = v["sessions"].as_array().unwrap().iter().find(|s| s["id"] == sid.as_str()).unwrap().clone();
    let k = EncryptionKey::new(crypto::unwrap_data_key(&b64::decode(s["dataEncryptionKey"].as_str().unwrap()).unwrap(), &content_secret).unwrap(), Variant::DataKey);
    let md: Value = k.decrypt_b64(s["metadata"].as_str().unwrap()).unwrap();
    eprintln!("TS session metadata: version={} startedBy={} flavor={} machineId={}", md["version"], md["startedBy"], md["flavor"], md["machineId"]);
    assert_eq!((md["startedBy"].as_str(), md["machineId"].as_str(), md["path"].as_str()), (Some("daemon"), Some(machine_id.as_str()), work.path().to_str()));
    let pid = md["hostPid"].as_u64().unwrap();
    cleanup.pids.push(pid);
    // Give the TS session time to run ensureDaemonRunning: our daemon must survive it.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(env.state().unwrap()["pid"].as_u64(), Some(daemon_pid));
    assert!(happy_client::daemon_control::stop_session(&cfg, &sid).await);
    wait("TS session exit", 15, async || (!pid_alive(pid)).then_some(())).await;
    assert!(env.cmd(&["daemon", "stop"]).status.success());
    assert!(!pid_alive(daemon_pid) && env.state().is_none());
    drop(cleanup);
}

fn persisted_has(home: &Path, sid: &str) -> bool {
    std::fs::read_to_string(home.join("sessions.json")).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()).is_some_and(|v| v["sessions"].get(sid).is_some())
}

fn uuid_like() -> String {
    "0f3c5e2a-1b2c-4d5e-8f90-abcdefabcdef".into()
}

use std::os::unix::process::ExitStatusExt;
