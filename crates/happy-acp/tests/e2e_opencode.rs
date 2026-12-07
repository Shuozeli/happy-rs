//! End to end with a real ACP agent through the generic runner: `run_acp` (`happy acp opencode`)
//! on the local happy-server, driven by a simulated app. Opt-in: `HAPPY_E2E=1` and `opencode` on
//! PATH (or `~/.opencode/bin/opencode`); one short prompt with opencode's configured default model.

use std::time::{Duration, Instant};

use happy_acp::agent_config::resolve_acp_agent_config;
use happy_acp::run_acp::{run_acp, AcpRunOptions};
use happy_acp::runtime::CommonOptions;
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
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn opencode_session_via_run_acp() {
    if std::env::var("HAPPY_E2E").is_err() {
        eprintln!("skipping (set HAPPY_E2E=1)");
        return;
    }
    let bin = if happy_client::config::command_exists("opencode") {
        "opencode".to_owned()
    } else {
        let p = happy_client::config::home_dir().join(".opencode/bin/opencode");
        if !p.exists() {
            eprintln!("skipping: opencode not installed");
            return;
        }
        p.display().to_string()
    };
    let url = std::env::var("HAPPY_TEST_SERVER").unwrap_or_else(|_| "http://127.0.0.1:3917".into());
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let cfg = Config::new(home.path(), &url, "1.2.6");
    let secret: [u8; 32] = crypto::random_array();
    let token = auth_get_token(&cfg, &secret).await.unwrap();
    write_credentials(
        &cfg,
        &Credentials {
            token: token.clone(),
            keys: CredentialKeys::DataKey {
                public_key: crypto::content_public_key_from_seed(&secret),
                machine_key: crypto::random_array(),
            },
        },
    )
    .unwrap();
    happy_client::api::ensure_machine_id(&cfg, true)
        .await
        .unwrap();

    let mut resolved = resolve_acp_agent_config(&["opencode".to_owned()]).unwrap();
    resolved.command = bin;
    let common = CommonOptions {
        started_by: Some("terminal".into()),
        working_directory: Some(work.path().to_path_buf()),
        lib_dir: None,
        mcp_bridge: None,
    };
    let runner = tokio::spawn(run_acp(
        cfg.clone(),
        AcpRunOptions {
            agent_name: resolved.agent_name,
            command: resolved.command,
            args: resolved.args,
            verbose: false,
            common,
        },
    ));

    let http = reqwest::Client::new();
    let get = {
        let (http, url, token) = (http.clone(), url.clone(), token.clone());
        move |path: String| {
            let (http, url, token) = (http.clone(), url.clone(), token.clone());
            async move {
                http.get(format!("{url}{path}"))
                    .bearer_auth(&token)
                    .send()
                    .await
                    .ok()?
                    .json::<Value>()
                    .await
                    .ok()
            }
        }
    };
    let content_secret = crypto::content_secret_key_from_seed(&secret);
    let (sid, key) = wait("session", 30, async || {
        let v = get("/v1/sessions".into()).await?;
        for s in v["sessions"].as_array()? {
            let k = crypto::unwrap_data_key(
                &b64::decode(s["dataEncryptionKey"].as_str()?).ok()?,
                &content_secret,
            )?;
            let key = EncryptionKey::new(k, Variant::DataKey);
            let md: Value = key.decrypt_b64(s["metadata"].as_str()?)?;
            if md["path"] == work.path().display().to_string() {
                return Some((s["id"].as_str()?.to_owned(), key));
            }
        }
        None
    })
    .await;
    let metadata = {
        let (sid, key, get) = (sid.clone(), key.clone(), get.clone());
        move || {
            let (sid, key, get) = (sid.clone(), key.clone(), get.clone());
            async move {
                let v = get("/v1/sessions".into()).await?;
                let s = v["sessions"]
                    .as_array()?
                    .iter()
                    .find(|s| s["id"] == sid.as_str())?
                    .clone();
                key.decrypt_b64::<Value>(s["metadata"].as_str()?)
            }
        }
    };
    let md = wait("model options in metadata", 60, async || {
        metadata().await.filter(|m| m["models"].is_array())
    })
    .await;
    assert_eq!(md["flavor"], "opencode");
    eprintln!(
        "opencode current model: {} ({} models), slash commands: {}",
        md["currentModelCode"],
        md["models"].as_array().unwrap().len(),
        md["slashCommands"]
    );

    let user = json!({"role": "user", "content": {"type": "text", "text": "Reply with exactly the single word PONG and nothing else. Do not use any tools."}, "meta": {"sentFrom": "e2e"}});
    let r = http
        .post(format!("{url}/v3/sessions/{sid}/messages"))
        .bearer_auth(&token)
        .json(&json!({"messages": [{"content": key.encrypt_b64(&user), "localId": "e2e-o1"}]}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success());
    let evs = wait("turn-end", 240, async || {
        let v = get(format!("/v3/sessions/{sid}/messages?after_seq=0&limit=500")).await?;
        let bodies: Vec<Value> = v["messages"]
            .as_array()?
            .iter()
            .filter_map(|m| key.decrypt_b64(m["content"]["c"].as_str()?))
            .collect();
        let evs: Vec<Value> = bodies
            .iter()
            .filter(|b| b["role"] == "session")
            .map(|b| b["content"]["ev"].clone())
            .collect();
        evs.iter().any(|e| e["t"] == "turn-end").then_some(evs)
    })
    .await;
    for e in &evs {
        eprintln!(
            "  {}",
            serde_json::to_string(e)
                .unwrap()
                .chars()
                .take(200)
                .collect::<String>()
        );
    }
    assert_eq!(evs.first().unwrap()["t"], "turn-start");
    let end = evs.iter().find(|e| e["t"] == "turn-end").unwrap();
    assert_eq!(end["status"], "completed");
    assert!(
        evs.iter().any(|e| e["t"] == "text"
            && e["thinking"].is_null()
            && e["text"].as_str().is_some_and(|t| t.contains("PONG"))),
        "no PONG text"
    );

    let (app_sid, app_key) = (sid.clone(), key.clone());
    let mut o = socketio::ManagerOptions::default();
    o.engine.path = "/v1/updates".into();
    o.engine.transports = vec![socketio::TransportKind::Websocket];
    let m = socketio::Manager::new(&url, o);
    let app = m.socket(
        "/",
        socketio::SocketOptions {
            auth: socketio::Auth::Static(json!({"token": token, "clientType": "user-scoped"})),
            ..Default::default()
        },
    );
    let mut aev = app.take_events().unwrap();
    while !matches!(
        aev.recv().await.unwrap(),
        socketio::SocketEvent::Connect { .. }
    ) {}
    tokio::spawn(async move { while aev.recv().await.is_some() {} });
    let r = app.timeout(Duration::from_secs(10)).emit_with_ack("rpc-call", vec![json!({"method": format!("{app_sid}:killSession"), "params": app_key.encrypt_b64(&json!({}))}).into()]).await.unwrap();
    assert_eq!(
        app_key
            .decrypt_b64::<Value>(r[0].to_json().unwrap()["result"].as_str().unwrap())
            .unwrap()["success"],
        true
    );
    let code = tokio::time::timeout(Duration::from_secs(30), runner)
        .await
        .expect("runner exits")
        .unwrap();
    assert_eq!(code.unwrap(), 0);
    let md = metadata().await.unwrap();
    assert_eq!(
        (md["lifecycleState"].clone(), md["archiveReason"].clone()),
        (json!("archived"), json!("Session ended"))
    );
}
