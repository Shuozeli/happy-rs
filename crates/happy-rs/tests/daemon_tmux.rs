//! Live tmux path: the daemon spawns a happy-rs session into a tmux window (isolated tmux server
//! via TMUX_TMPDIR), the session reaches the server, the window runs it, stop-session ends it.
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use happy_client::api::auth_get_token;
use happy_client::persistence::*;
use happy_client::Config;
use happy_protocol::crypto::{self, EncryptionKey, Variant};
use serde_json::{json, Value};

fn pid_alive(pid: u64) -> bool {
    Command::new("kill").args(["-0", &pid.to_string()]).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success())
}

#[tokio::test(flavor = "multi_thread")]
async fn daemon_spawns_session_in_tmux() {
    let url = std::env::var("HAPPY_TEST_SERVER").unwrap_or_else(|_| "http://127.0.0.1:3917".into());
    if reqwest::get(&url).await.is_err() || Command::new("tmux").arg("-V").output().is_err() {
        eprintln!("skipping: needs local happy-server + tmux");
        return;
    }
    let home_dir = tempfile::Builder::new().prefix("happy-tmux-e2e").tempdir_in("/tmp").unwrap();
    let (tmuxdir, work) = (tempfile::Builder::new().prefix("tmx").tempdir_in("/tmp").unwrap(), tempfile::tempdir().unwrap());
    let home: PathBuf = home_dir.path().into();
    let cfg = Config::new(&home, &url, "1.2.6");
    let secret: [u8; 32] = crypto::random_array();
    let token = auth_get_token(&cfg, &secret).await.unwrap();
    write_credentials(&cfg, &Credentials { token: token.clone(), keys: CredentialKeys::Legacy { secret } }).unwrap();
    let machine_id = happy_client::api::ensure_machine_id(&cfg, true).await.unwrap();
    let tmux = |args: &[&str]| {
        let o = Command::new("tmux").args(args).env("TMUX_TMPDIR", tmuxdir.path()).env_remove("TMUX").output().unwrap();
        (o.status.success(), String::from_utf8_lossy(&o.stdout).into_owned())
    };
    struct Cleanup(PathBuf, PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = Command::new("tmux").arg("kill-server").env("TMUX_TMPDIR", &self.1).env_remove("TMUX").status();
            if let Some(pid) = std::fs::read_to_string(self.0.join("daemon.state.json")).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()).and_then(|v| v["pid"].as_u64()) {
                let _ = Command::new("kill").arg(pid.to_string()).status();
            }
        }
    }
    let _c = Cleanup(home.clone(), tmuxdir.path().into());
    let out = Command::new(env!("CARGO_BIN_EXE_happy-rs"))
        .args(["daemon", "start"])
        .env("HAPPY_HOME_DIR", &home)
        .env("HAPPY_SERVER_URL", &url)
        .env("TMUX_TMPDIR", tmuxdir.path())
        .env_remove("TMUX")
        .env_remove("HAPPY_DAEMON_SESSION_COMMAND")
        .env_remove("CLAUDECODE")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    // App side: machine-scoped RPC over the user socket.
    let mut o = socketio::ManagerOptions::default();
    o.engine.path = "/v1/updates".into();
    o.engine.transports = vec![socketio::TransportKind::Websocket];
    let m = socketio::Manager::new(&url, o);
    let app = m.socket("/", socketio::SocketOptions { auth: socketio::Auth::Static(json!({"token": token, "clientType": "user-scoped"})), ..Default::default() });
    let mut ev = app.take_events().unwrap();
    while !matches!(ev.recv().await.unwrap(), socketio::SocketEvent::Connect { .. }) {}
    tokio::spawn(async move { while ev.recv().await.is_some() {} });
    let key = EncryptionKey::new(secret, Variant::Legacy);
    let rpc = |method: &str, params: Value| {
        let (app, key, m) = (app.clone(), key.clone(), format!("{machine_id}:{method}"));
        async move {
            let end = Instant::now() + Duration::from_secs(30);
            loop {
                let r = app.timeout(Duration::from_secs(60)).emit_with_ack("rpc-call", vec![json!({"method": m, "params": key.encrypt_b64(&params)}).into()]).await.unwrap();
                let r = r[0].to_json().unwrap();
                if r["ok"] == true {
                    return key.decrypt_b64::<Value>(r["result"].as_str().unwrap()).unwrap();
                }
                assert!(Instant::now() < end, "{m}: {r}"); // daemon may not have registered yet
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    };
    let dir = work.path().join("proj");
    std::fs::create_dir_all(&dir).unwrap();
    let r = rpc("spawn-happy-session", json!({"directory": dir, "agent": "claude", "environmentVariables": {"TMUX_SESSION_NAME": "happy-e2e"}})).await;
    assert_eq!(r["type"], "success", "{r}");
    let sid = r["sessionId"].as_str().unwrap().to_owned();

    // tmux: session + window exist; the pane runs happy-rs claude in remote mode, in `dir`.
    let (ok, wins) = tmux(&["list-windows", "-t", "happy-e2e", "-F", "#{window_name} #{pane_pid} #{pane_current_path}"]);
    assert!(ok, "no tmux session");
    let line = wins.lines().find(|l| l.starts_with("happy-")).unwrap_or_else(|| panic!("{wins}")).to_owned();
    let parts: Vec<&str> = line.split(' ').collect();
    assert!(parts[0].ends_with("-claude") && parts[2] == dir.to_str().unwrap(), "{line}");
    let pane_pid: u64 = parts[1].parse().unwrap();
    let cmdline = std::fs::read_to_string(format!("/proc/{pane_pid}/cmdline")).unwrap().replace('\0', " ");
    assert!(cmdline.contains("happy-rs claude --happy-starting-mode remote --started-by daemon"), "pane runs `exec`'d session: {cmdline}");

    // Server: session metadata hostPid == tmux pane pid (exec).
    let http = reqwest::Client::new();
    let v: Value = http.get(format!("{url}/v1/sessions")).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    let s = v["sessions"].as_array().unwrap().iter().find(|s| s["id"] == sid.as_str()).unwrap().clone();
    let md: Value = key.decrypt_b64(s["metadata"].as_str().unwrap()).unwrap();
    assert_eq!((md["hostPid"].as_u64(), md["startedBy"].as_str()), (Some(pane_pid), Some("daemon")));
    let list = happy_client::daemon_control::list_sessions(&cfg).await;
    assert!(list.iter().any(|c| c["happySessionId"] == sid.as_str() && c["pid"].as_u64() == Some(pane_pid)), "{list:?}");

    // stop-session kills the pane process.
    assert_eq!(rpc("stop-session", json!({"sessionId": sid})).await, json!({"message": "Session stopped"}));
    let end = Instant::now() + Duration::from_secs(30);
    while pid_alive(pane_pid) {
        assert!(Instant::now() < end, "pane process survived stop-session");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let _ = rpc("stop-daemon", json!({})).await;
}
