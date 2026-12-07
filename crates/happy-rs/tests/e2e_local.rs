//! End to end: the happy-rs binary serves a session on a local happy-server with real Claude,
//! driven by a simulated mobile app. Opt-in (costs a few cents): HAPPY_E2E=1, server at
//! HAPPY_TEST_SERVER (default http://127.0.0.1:3917).

use std::time::{Duration, Instant};

use happy_client::api::auth_get_token;
use happy_client::persistence::*;
use happy_client::Config;
use happy_protocol::crypto::{self, EncryptionKey, Variant};
use happy_protocol::b64;
use serde_json::{json, Value};

async fn wait<T>(what: &str, secs: u64, mut f: impl AsyncFnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f().await {
            return v;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn rss_kb(pid: u32) -> u64 {
    std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default().lines().find(|l| l.starts_with("VmRSS")).and_then(|l| l.split_whitespace().nth(1)?.parse().ok()).unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_session_with_real_claude() {
    if std::env::var("HAPPY_E2E").is_err() {
        eprintln!("skipping (set HAPPY_E2E=1)");
        return;
    }
    let url = std::env::var("HAPPY_TEST_SERVER").unwrap_or_else(|_| "http://127.0.0.1:3917".into());
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let cfg = Config::new(home.path(), &url, "1.2.6");
    // Account + dataKey credentials (the app holds the content secret).
    let secret: [u8; 32] = crypto::random_array();
    let token = auth_get_token(&cfg, &secret).await.unwrap();
    write_credentials(&cfg, &Credentials { token: token.clone(), keys: CredentialKeys::DataKey { public_key: crypto::content_public_key_from_seed(&secret), machine_key: crypto::random_array() } }).unwrap();
    happy_client::api::ensure_machine_id(&cfg, true).await.unwrap();

    let bin = env!("CARGO_BIN_EXE_happy-rs");
    let mut child = std::process::Command::new(bin)
        .args(["claude", "--happy-starting-mode", "remote", "--started-by", "terminal", "--model", "haiku", "--permission-mode", "default"])
        .current_dir(work.path())
        .env("HAPPY_HOME_DIR", home.path())
        .env("HAPPY_SERVER_URL", &url)
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("CLAUDE_CODE_EXECPATH")
        .spawn()
        .unwrap();
    let pid = child.id();
    let http = reqwest::Client::new();
    let get = |path: String| {
        let (http, url, token) = (http.clone(), url.clone(), token.clone());
        async move { http.get(format!("{url}{path}")).bearer_auth(&token).send().await.ok()?.json::<Value>().await.ok() }
    };

    // The app finds the session by hostPid and unwraps its key.
    let content_secret = crypto::content_secret_key_from_seed(&secret);
    let (sid, key) = wait("session", 30, async || {
        let v = get("/v1/sessions".into()).await?;
        for s in v["sessions"].as_array()? {
            let k = crypto::unwrap_data_key(&b64::decode(s["dataEncryptionKey"].as_str()?).ok()?, &content_secret)?;
            let key = EncryptionKey::new(k, Variant::DataKey);
            let md: Value = key.decrypt_b64(s["metadata"].as_str()?)?;
            if md["hostPid"] == pid {
                return Some((s["id"].as_str()?.to_owned(), key));
            }
        }
        None
    })
    .await;
    let session_state = |field: &'static str| {
        let (sid, key) = (sid.clone(), key.clone());
        async move {
            let v = get("/v1/sessions".into()).await?;
            let s = v["sessions"].as_array()?.iter().find(|s| s["id"] == sid.as_str())?.clone();
            key.decrypt_b64::<Value>(s[field].as_str()?)
        }
    };
    let md = session_state("metadata").await.unwrap();
    assert_eq!((md["flavor"].clone(), md["startedBy"].clone(), md["lifecycleState"].clone()), (json!("claude"), json!("terminal"), json!("running")));

    // App socket for RPC.
    let mut o = socketio::ManagerOptions::default();
    o.engine.path = "/v1/updates".into();
    o.engine.transports = vec![socketio::TransportKind::Websocket];
    let m = socketio::Manager::new(&url, o);
    let app = m.socket("/", socketio::SocketOptions { auth: socketio::Auth::Static(json!({"token": token, "clientType": "user-scoped"})), ..Default::default() });
    let mut aev = app.take_events().unwrap();
    while !matches!(aev.recv().await.unwrap(), socketio::SocketEvent::Connect { .. }) {}

    // Send a prompt that needs a Write permission.
    let user = json!({"role": "user", "content": {"type": "text", "text": "Use the Write tool to create hello.txt containing exactly: hi from happy-rs. Then reply with the single word DONE."}, "meta": {"sentFrom": "e2e", "permissionMode": "default"}});
    let r = http.post(format!("{url}/v3/sessions/{sid}/messages")).bearer_auth(&token).json(&json!({"messages": [{"content": key.encrypt_b64(&user), "localId": "e2e-1"}]})).send().await.unwrap();
    assert!(r.status().is_success());

    // Permission request appears in agentState; approve via RPC like the app.
    let req_id = wait("permission request", 120, async || {
        let st = session_state("agentState").await?;
        st["requests"].as_object()?.iter().find(|(_, r)| r["tool"] == "Write").map(|(k, _)| k.clone())
    })
    .await;
    let r = app
        .timeout(Duration::from_secs(10))
        .emit_with_ack("rpc-call", vec![json!({"method": format!("{sid}:permission"), "params": key.encrypt_b64(&json!({"id": req_id, "approved": true}))}).into()])
        .await
        .unwrap();
    assert_eq!(r[0].to_json().unwrap()["ok"], true);

    // Turn completes: file written, envelopes delivered.
    let envs = wait("turn-end", 120, async || {
        let v = get(format!("/v3/sessions/{sid}/messages?after_seq=0&limit=500")).await?;
        let bodies: Vec<Value> = v["messages"].as_array()?.iter().filter_map(|m| key.decrypt_b64(m["content"]["c"].as_str()?)).collect();
        let done = bodies.iter().any(|b| b["role"] == "session" && b["content"]["ev"]["t"] == "turn-end");
        done.then_some(bodies)
    })
    .await;
    assert_eq!(std::fs::read_to_string(work.path().join("hello.txt")).unwrap().trim(), "hi from happy-rs");
    let evs: Vec<String> = envs.iter().filter(|b| b["role"] == "session").map(|b| b["content"]["ev"]["t"].as_str().unwrap().to_owned()).collect();
    eprintln!("envelope kinds: {evs:?}");
    assert!(evs.contains(&"turn-start".to_string()) && evs.contains(&"tool-call-start".to_string()) && evs.contains(&"tool-call-end".to_string()));
    assert!(envs.iter().any(|b| b["content"]["ev"]["t"] == "text" && b["content"]["ev"]["text"].as_str().is_some_and(|t| t.contains("DONE"))));
    let st = session_state("agentState").await.unwrap();
    assert_eq!(st["completedRequests"][&req_id]["status"], "approved");
    let md = session_state("metadata").await.unwrap();
    assert!(md["claudeSessionId"].is_string() && md["tools"].as_array().is_some_and(|t| !t.is_empty()), "{md}");
    let rss = rss_kb(pid);
    eprintln!("happy-rs RSS after a turn: {} KB", rss);

    // killSession -> process exits, session archived.
    let r = app.timeout(Duration::from_secs(10)).emit_with_ack("rpc-call", vec![json!({"method": format!("{sid}:killSession"), "params": key.encrypt_b64(&json!({}))}).into()]).await.unwrap();
    assert_eq!(key.decrypt_b64::<Value>(r[0].to_json().unwrap()["result"].as_str().unwrap()).unwrap()["success"], true);
    let status = wait("exit", 30, async || child.try_wait().ok().flatten()).await;
    assert!(status.success());
    let md = session_state("metadata").await.unwrap();
    assert_eq!((md["lifecycleState"].clone(), md["archivedBy"].clone()), (json!("archived"), json!("cli")));
    assert!(rss < 40_000, "RSS {rss} KB");
}
