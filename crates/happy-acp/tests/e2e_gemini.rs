//! End to end with the real Gemini CLI: `run_gemini` serves a session on the local happy-server,
//! driven by a simulated app. Opt-in (uses the local Gemini account, one short prompt):
//! `HAPPY_E2E=1`, `gemini` on PATH and `~/.gemini/oauth_creds.json` present. Server at
//! `HAPPY_TEST_SERVER` (default http://127.0.0.1:3917). `HAPPY_E2E_GEMINI_MODEL` picks the model
//! (default gemini-2.5-flash). The Happy home is a temp dir; `~/.gemini` is only read (Gemini
//! itself may refresh its OAuth token there).

use std::time::{Duration, Instant};

use happy_acp::gemini::run::{run_gemini, GeminiRunOptions};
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
async fn gemini_session_with_real_cli() {
    if std::env::var("HAPPY_E2E").is_err() {
        eprintln!("skipping (set HAPPY_E2E=1)");
        return;
    }
    if !happy_client::config::command_exists("gemini")
        || !happy_client::config::home_dir()
            .join(".gemini/oauth_creds.json")
            .exists()
    {
        eprintln!("skipping: gemini CLI not installed / not authenticated");
        return;
    }
    let url = std::env::var("HAPPY_TEST_SERVER").unwrap_or_else(|_| "http://127.0.0.1:3917".into());
    let model =
        std::env::var("HAPPY_E2E_GEMINI_MODEL").unwrap_or_else(|_| "gemini-2.5-flash".into());
    // Only this test runs in this binary: setting the env var is race-free here.
    unsafe { std::env::set_var("GEMINI_MODEL", &model) };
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

    let common = CommonOptions {
        started_by: Some("terminal".into()),
        working_directory: Some(work.path().to_path_buf()),
        lib_dir: None,
        mcp_bridge: None,
    };
    let runner = tokio::spawn(run_gemini(
        cfg.clone(),
        GeminiRunOptions {
            common,
            gemini_command: None,
            gemini_home: None,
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
    let state = {
        let (sid, key, get) = (sid.clone(), key.clone(), get.clone());
        move |field: &'static str| {
            let (sid, key, get) = (sid.clone(), key.clone(), get.clone());
            async move {
                let v = get("/v1/sessions".into()).await?;
                let s = v["sessions"]
                    .as_array()?
                    .iter()
                    .find(|s| s["id"] == sid.as_str())?
                    .clone();
                key.decrypt_b64::<Value>(s[field].as_str()?)
            }
        }
    };
    let md = state("metadata").await.unwrap();
    assert_eq!(md["flavor"], "gemini");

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
    let rpc = {
        let (app, sid, key) = (app.clone(), sid.clone(), key.clone());
        move |method: &'static str, params: Value| {
            let (app, sid, key) = (app.clone(), sid.clone(), key.clone());
            async move {
                let r = app.timeout(Duration::from_secs(10)).emit_with_ack("rpc-call", vec![json!({"method": format!("{sid}:{method}"), "params": key.encrypt_b64(&params)}).into()]).await.unwrap();
                let v = r[0].to_json().unwrap();
                v["result"]
                    .as_str()
                    .and_then(|x| key.decrypt_b64::<Value>(x))
                    .unwrap_or(Value::Null)
            }
        }
    };
    // Approve anything Gemini asks for (the prompt does not need tools besides change_title).
    let approver = {
        let (state, rpc) = (state.clone(), rpc.clone());
        tokio::spawn(async move {
            let mut seen = std::collections::HashSet::new();
            loop {
                if let Some(st) = state("agentState").await {
                    for (id, r) in st["requests"].as_object().cloned().unwrap_or_default() {
                        if seen.insert(id.clone()) {
                            eprintln!("approving permission {id}: {}", r["tool"]);
                            rpc("permission", json!({"id": id, "approved": true})).await;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        })
    };

    let user = json!({"role": "user", "content": {"type": "text", "text": "Reply with exactly the single word PONG and nothing else."}, "meta": {"sentFrom": "e2e", "permissionMode": "default", "appendSystemPrompt": "You are running inside an automated test."}});
    let r = http
        .post(format!("{url}/v3/sessions/{sid}/messages"))
        .bearer_auth(&token)
        .json(&json!({"messages": [{"content": key.encrypt_b64(&user), "localId": "e2e-g1"}]}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success());

    let msgs = wait("task_complete", 240, async || {
        let v = get(format!("/v3/sessions/{sid}/messages?after_seq=0&limit=500")).await?;
        let bodies: Vec<Value> = v["messages"]
            .as_array()?
            .iter()
            .filter_map(|m| key.decrypt_b64(m["content"]["c"].as_str()?))
            .collect();
        let acp: Vec<Value> = bodies
            .iter()
            .filter(|b| b["content"]["type"] == "acp")
            .map(|b| b["content"]["data"].clone())
            .collect();
        acp.iter()
            .any(|m| m["type"] == "task_complete")
            .then_some(acp)
    })
    .await;
    let types: Vec<&str> = msgs
        .iter()
        .map(|m| m["type"].as_str().unwrap_or("?"))
        .collect();
    eprintln!("gemini acp messages: {types:?}");
    for m in &msgs {
        eprintln!(
            "  {}",
            serde_json::to_string(m)
                .unwrap()
                .chars()
                .take(300)
                .collect::<String>()
        );
    }
    let text = msgs
        .iter()
        .filter(|m| m["type"] == "message")
        .filter_map(|m| m["message"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if text.contains("Authentication required") {
        // Google retired Gemini CLI for some account tiers ("This client is no longer supported
        // for Gemini Code Assist for individuals"): session/new answers -32000. TS reports it as
        // turn_aborted + "Error: [object Object]" (status detail of a JSON-RPC error object) + the
        // auth help text, then task_complete; the port must do the same.
        eprintln!("NOTE: the Gemini account cannot open ACP sessions (auth_required); verified the error path only");
        assert_eq!(
            types,
            vec!["turn_aborted", "message", "message", "task_complete"]
        );
        assert_eq!(msgs[1]["message"], "Error: [object Object]");
    } else {
        assert_eq!(types.first(), Some(&"task_started"));
        assert!(text.contains("PONG"), "final message: {text:?}");
    }
    wait("ready event", 30, async || {
        let v = get(format!("/v3/sessions/{sid}/messages?after_seq=0&limit=500")).await?;
        v["messages"]
            .as_array()?
            .iter()
            .filter_map(|m| key.decrypt_b64::<Value>(m["content"]["c"].as_str()?))
            .any(|b| b["content"]["type"] == "event" && b["content"]["data"]["type"] == "ready")
            .then_some(())
    })
    .await;
    let md = state("metadata").await.unwrap();
    eprintln!("summary after turn: {}", md["summary"]);

    approver.abort();
    let k = rpc("killSession", json!({})).await;
    assert_eq!(k["success"], true);
    let code = tokio::time::timeout(Duration::from_secs(30), runner)
        .await
        .expect("runner exits")
        .unwrap();
    assert_eq!(code.unwrap(), 0);
    let md = state("metadata").await.unwrap();
    assert_eq!(
        (md["lifecycleState"].clone(), md["archivedBy"].clone()),
        (json!("archived"), json!("cli"))
    );
}
