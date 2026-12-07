//! End-to-end conformance against a real happy-server (standalone/PGlite):
//!   DATA_DIR=... HANDY_MASTER_SECRET=x PORT=3917 tsx sources/standalone.ts serve
//! Set HAPPY_TEST_SERVER (default http://127.0.0.1:3917). Skipped if unreachable.
//! The test also plays the mobile app with a user-scoped socket on the same account.

use std::time::Duration;

use happy_client::api::{auth_get_token, AuthPoll, TerminalAuth};
use happy_client::*;
use happy_protocol::crypto::{self, EncryptionKey, Variant};
use happy_protocol::messages::LegacyEvent;
use happy_protocol::session::{create_envelope, SessionEvent, SessionRole};
use happy_protocol::state::{AgentState, Metadata, PermissionRequest, Summary};
use happy_protocol::b64;
use serde_json::{json, Value};
use socketio::{Auth, Data, Manager, ManagerOptions, SocketEvent, SocketOptions, TransportKind};

async fn server() -> Option<String> {
    let url = std::env::var("HAPPY_TEST_SERVER").unwrap_or_else(|_| "http://127.0.0.1:3917".into());
    match reqwest::get(&url).await {
        Ok(r) if r.status().is_success() => Some(url),
        _ => {
            eprintln!("skipping: no happy-server at {url}");
            None
        }
    }
}

fn metadata(path: &str) -> Metadata {
    Metadata {
        path: path.into(),
        host: "test-host".into(),
        home_dir: "/home/t".into(),
        happy_home_dir: "/home/t/.happy".into(),
        happy_lib_dir: "/lib".into(),
        happy_tools_dir: "/lib/tools/unpacked".into(),
        flavor: Some("claude".into()),
        lifecycle_state: Some("running".into()),
        ..Default::default()
    }
}

struct App {
    socket: socketio::Socket,
    events: tokio::sync::mpsc::UnboundedReceiver<SocketEvent>,
    _m: Manager,
}

/// The "mobile app": user-scoped socket on the same account.
async fn app(url: &str, token: &str) -> App {
    let mut o = ManagerOptions::default();
    o.engine.path = "/v1/updates".into();
    o.engine.transports = vec![TransportKind::Websocket];
    let m = Manager::new(url, o);
    let s = m.socket("/", SocketOptions { auth: Auth::Static(json!({"token": token, "clientType": "user-scoped"})), ..Default::default() });
    let mut events = s.take_events().unwrap();
    loop {
        if let SocketEvent::Connect { .. } = tokio::time::timeout(Duration::from_secs(10), events.recv()).await.unwrap().unwrap() {
            break;
        }
    }
    App { socket: s, events, _m: m }
}

async fn next_client_event(rx: &mut tokio::sync::mpsc::UnboundedReceiver<SessionClientEvent>, pred: impl Fn(&SessionClientEvent) -> bool) -> SessionClientEvent {
    loop {
        let e = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await.expect("timeout").expect("closed");
        if pred(&e) {
            return e;
        }
    }
}

async fn wait_for<T>(mut f: impl FnMut() -> Option<T>) -> T {
    for _ in 0..200 {
        if let Some(v) = f() {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("condition not reached");
}

async fn run_session_flow(url: &str, variant: Variant) {
    let home = tempfile::tempdir().unwrap();
    let cfg = Config::new(home.path(), url, "0.0.0-test");
    let account_secret: [u8; 32] = crypto::random_array();
    let token = auth_get_token(&cfg, &account_secret).await.unwrap();
    let keys = match variant {
        Variant::Legacy => CredentialKeys::Legacy { secret: account_secret },
        Variant::DataKey => CredentialKeys::DataKey { public_key: crypto::content_public_key_from_seed(&account_secret), machine_key: crypto::random_array() },
    };
    let api = ApiClient::new(cfg.clone(), Credentials { token: token.clone(), keys });

    // --- create (idempotent by tag) ---
    let tag = uuid::Uuid::new_v4().to_string();
    let s = api.get_or_create_session(&tag, &metadata("/work/proj"), None).await.unwrap().expect("online");
    assert_eq!(s.key.variant, variant);
    assert_eq!(s.metadata.path, "/work/proj");
    if variant == Variant::Legacy {
        let again = api.get_or_create_session(&tag, &metadata("/ignored"), None).await.unwrap().unwrap();
        assert_eq!(again.id, s.id, "same tag -> same session");
    } else {
        // A dataKey session is wrapped for a fresh random key; re-creating by tag cannot recover it
        // (same as TS, which always uses a fresh tag).
        let err = api.get_or_create_session(&tag, &metadata("/ignored"), None).await.unwrap_err();
        assert!(err.to_string().contains("different key"), "{err}");
    }

    // The app can open the session key (dataKey: unwrap with the account content secret).
    let raw: Value = api.http.get(format!("{url}/v1/sessions")).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    let rs = raw["sessions"].as_array().unwrap().iter().find(|x| x["id"] == s.id.as_str()).unwrap().clone();
    let app_key = match variant {
        Variant::Legacy => EncryptionKey::new(account_secret, Variant::Legacy),
        Variant::DataKey => {
            let k = crypto::unwrap_data_key(&b64::decode(rs["dataEncryptionKey"].as_str().unwrap()).unwrap(), &crypto::content_secret_key_from_seed(&account_secret)).unwrap();
            EncryptionKey::new(k, Variant::DataKey)
        }
    };
    assert_eq!(app_key.decrypt_b64::<Metadata>(rs["metadata"].as_str().unwrap()).unwrap().path, "/work/proj");

    let mut app = app(url, &token).await;
    let (client, mut rx) = SessionClient::connect(api.clone(), s.clone());
    next_client_event(&mut rx, |e| matches!(e, SessionClientEvent::Connected)).await;

    // --- RPC: the app calls a handler registered by the session ---
    client.rpc().register("echo", |params| async move { Ok(json!({"got": params})) });
    client.rpc().register("fail", |_| async move { Err("boom".to_string()) });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let call = |method: &str, params: Value| {
        let s = app.socket.clone();
        let (key, method) = (app_key.clone(), format!("{}:{method}", client.id()));
        async move {
            let r = s.timeout(Duration::from_secs(10)).emit_with_ack("rpc-call", vec![json!({"method": method, "params": key.encrypt_b64(&params)}).into()]).await.unwrap();
            let r = r[0].to_json().unwrap();
            assert_eq!(r["ok"], true, "{r}");
            key.decrypt_b64::<Value>(r["result"].as_str().unwrap()).unwrap()
        }
    };
    assert_eq!(call("echo", json!({"x": 1})).await, json!({"got": {"x": 1}}));
    assert_eq!(call("fail", json!(null)).await, json!({"error": "boom"}));

    // --- CAS: metadata + concurrent agent-state updates all land ---
    client.update_metadata(|mut m| {
        m.summary = Some(Summary { text: "hello".into(), updated_at: 1, extra: Default::default() });
        m
    })
    .await;
    let futs: Vec<_> = (0..5)
        .map(|i| {
            let c = client.clone();
            tokio::spawn(async move {
                c.update_agent_state(move |mut st: AgentState| {
                    st.requests.get_or_insert_with(Default::default).insert(format!("r{i}"), PermissionRequest { tool: "Bash".into(), arguments: json!({}), created_at: i, tool_use_id: None, extra: Default::default() });
                    st
                })
                .await
            })
        })
        .collect();
    for f in futs {
        f.await.unwrap();
    }
    assert_eq!(client.agent_state().unwrap().requests.unwrap().len(), 5);
    assert_eq!(client.metadata().summary.unwrap().text, "hello");
    // A concurrent writer (the app) bumps metadata; our next update must merge on top.
    let (_, mv, _) = client.versions();
    let mut app_md = client.metadata();
    app_md.name = Some("renamed-by-app".into());
    let ack = app.socket.emit_with_ack("update-metadata", vec![json!({"sid": client.id(), "expectedVersion": mv, "metadata": app_key.encrypt_b64(&app_md)}).into()]).await.unwrap();
    assert_eq!(ack[0].to_json().unwrap()["result"], "success");
    client.update_metadata(|mut m| {
        m.git_branch = Some("main".into());
        m
    })
    .await;
    let md = client.metadata();
    assert_eq!((md.name.as_deref(), md.git_branch.as_deref()), (Some("renamed-by-app"), Some("main")), "CAS merged app's concurrent edit");

    // --- outbox: >50 messages, batched, all stored once ---
    let envs: Vec<_> = (0..120).map(|i| create_envelope(SessionRole::Agent, SessionEvent::text(format!("m{i}")), Default::default()).unwrap()).collect();
    client.send_envelopes(envs);
    client.send_session_event(LegacyEvent::Ready {});
    client.flush().await;
    assert_eq!(client.pending_outbox(), 0);
    let msgs: Value = api.http.get(format!("{url}/v3/sessions/{}/messages?after_seq=0&limit=500", client.id())).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    let bodies: Vec<Value> = msgs["messages"].as_array().unwrap().iter().map(|m| app_key.decrypt_b64(m["content"]["c"].as_str().unwrap()).unwrap()).collect();
    let texts: std::collections::BTreeSet<String> = bodies.iter().filter(|b| b["role"] == "session").map(|b| b["content"]["ev"]["text"].as_str().unwrap().to_owned()).collect();
    assert_eq!(texts.len(), 120);
    assert!(bodies.iter().all(|b| b["role"] != "session" || b["meta"] == json!({"sentFrom": "cli"})));
    assert!(bodies.iter().any(|b| b["content"]["type"] == "event" && b["content"]["data"] == json!({"type": "ready"})));
    let (last_seq, _, _) = client.versions();
    assert_eq!(last_seq as usize, bodies.len(), "lastSeq follows posted seqs");

    // --- inbound: the app sends a user message -> socket new-message -> UserMessage ---
    let user = json!({"role": "user", "content": {"type": "text", "text": "hi from app"}, "localKey": "lk1", "meta": {"sentFrom": "ios", "permissionMode": "yolo", "model": null}});
    let r = api
        .http
        .post(format!("{url}/v3/sessions/{}/messages", client.id()))
        .bearer_auth(&token)
        .json(&json!({"messages": [{"content": app_key.encrypt_b64(&user), "localId": uuid::Uuid::new_v4().to_string()}]}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success());
    let SessionClientEvent::UserMessage(u) = next_client_event(&mut rx, |e| matches!(e, SessionClientEvent::UserMessage(_))).await else { unreachable!() };
    assert_eq!(u.content.text, "hi from app");
    assert_eq!(u.meta.unwrap().model, happy_protocol::Nullable::Null);

    // --- keepalive reaches the app as an ephemeral activity ---
    client.keep_alive(true, "remote");
    let act = loop {
        if let SocketEvent::Event { name, args, .. } = tokio::time::timeout(Duration::from_secs(5), app.events.recv()).await.unwrap().unwrap() {
            if name == "ephemeral" && args[0].get("id").and_then(Data::as_str) == Some(client.id()) {
                break args[0].to_json().unwrap();
            }
        }
    };
    assert_eq!((act["type"].clone(), act["active"].clone(), act["thinking"].clone()), (json!("activity"), json!(true), json!(true)));

    // --- attachments: encrypt + upload, download + decrypt ---
    let env = client.upload_attachment("a.png", "image/png", b"\x89PNG fake", Default::default()).await.unwrap();
    let SessionEvent::File { reference, size, .. } = &env.ev else { panic!() };
    assert_eq!(*size, 9);
    assert_eq!(client.download_attachment(reference).await.unwrap().unwrap(), b"\x89PNG fake");

    // --- reconnect: kill the transport from the server side, client comes back and re-registers RPC ---
    // (the app forcing a disconnect is not possible; drop the session socket via close+reconnect instead)
    client.socket().disconnect();
    next_client_event(&mut rx, |e| matches!(e, SessionClientEvent::Disconnected(_))).await;
    client.socket().connect();
    next_client_event(&mut rx, |e| matches!(e, SessionClientEvent::Connected)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(call("echo", json!(2)).await, json!({"got": 2}), "RPC re-registered after reconnect");

    // --- archive signal from the app ---
    let (_, mv, _) = client.versions();
    let mut archived = client.metadata();
    archived.lifecycle_state = Some("archiveRequested".into());
    app.socket.emit_with_ack("update-metadata", vec![json!({"sid": client.id(), "expectedVersion": mv, "metadata": app_key.encrypt_b64(&archived)}).into()]).await.unwrap();
    next_client_event(&mut rx, |e| matches!(e, SessionClientEvent::Archived)).await;

    client.send_session_death();
    client.flush().await;
    api.archive_session(client.id()).await.unwrap();
    client.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn session_flow_legacy() {
    let Some(url) = server().await else { return };
    run_session_flow(&url, Variant::Legacy).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn session_flow_datakey() {
    let Some(url) = server().await else { return };
    run_session_flow(&url, Variant::DataKey).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn machine_flow_and_terminal_auth() {
    let Some(url) = server().await else { return };
    let home = tempfile::tempdir().unwrap();
    let cfg = Config::new(home.path(), &url, "0.0.0-test");

    // Terminal auth: the "app" (an already-authenticated account) approves our request.
    let account_secret: [u8; 32] = crypto::random_array();
    let app_token = auth_get_token(&cfg, &account_secret).await.unwrap();
    for v2 in [false, true] {
        let ta = TerminalAuth::start(&cfg).await.unwrap();
        assert!(ta.mobile_url().starts_with("happy://terminal?"));
        assert_eq!(ta.poll().await.unwrap(), AuthPoll::Pending);
        let content_pub = crypto::content_public_key_from_seed(&account_secret);
        let payload: Vec<u8> = if v2 { [vec![0u8], content_pub.to_vec()].concat() } else { account_secret.to_vec() };
        let sealed = crypto::seal_for_public_key(&payload, &ta.public_key);
        let r = reqwest::Client::new()
            .post(format!("{url}/v1/auth/response"))
            .bearer_auth(&app_token)
            .json(&json!({"publicKey": b64::encode(&ta.public_key), "response": b64::encode(&sealed)}))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "{}", r.text().await.unwrap());
        let creds = ta.wait().await.unwrap();
        match (&creds.keys, v2) {
            (CredentialKeys::Legacy { secret }, false) => assert_eq!(secret, &account_secret),
            (CredentialKeys::DataKey { public_key, .. }, true) => assert_eq!(public_key, &content_pub),
            other => panic!("{other:?}"),
        }
        assert_eq!(persistence::read_credentials(&cfg).unwrap(), creds, "written to access.key");
    }

    // Machine registration + machine socket.
    let creds = persistence::read_credentials(&cfg).unwrap();
    let api = ApiClient::new(cfg.clone(), creds);
    let machine_id = api::ensure_machine_id(&cfg, false).await.unwrap();
    assert_eq!(persistence::read_settings(&cfg).machine_id.as_deref(), Some(machine_id.as_str()));
    let md = happy_protocol::state::MachineMetadata { host: "h".into(), platform: "linux".into(), happy_cli_version: "0.0.0-test".into(), home_dir: "/h".into(), happy_home_dir: "/h/.happy".into(), happy_lib_dir: "/l".into(), ..Default::default() };
    let (machine, warn) = api.get_or_create_machine(&machine_id, &md, None).await.unwrap();
    assert!(warn.is_none());
    assert_eq!(machine.metadata.as_ref().unwrap().host, "h");
    let (mc, mut mrx) = MachineClient::new(&api, machine);
    mc.set_http_port(4242);
    mc.rpc().register("ping-machine", |_| async move { Ok(json!("pong")) });
    mc.connect();
    loop {
        if let MachineClientEvent::Connected = tokio::time::timeout(Duration::from_secs(10), mrx.recv()).await.unwrap().unwrap() {
            break;
        }
    }
    let st = wait_for(|| mc.machine().daemon_state.filter(|d| d.status == "running")).await;
    assert_eq!((st.pid, st.http_port), (Some(std::process::id()), Some(4242)));
    mc.update_metadata(|m| {
        let mut m = m.unwrap();
        m.host = "renamed".into();
        m
    })
    .await;
    assert_eq!(mc.machine().metadata.unwrap().host, "renamed");
    // App calls the machine RPC.
    let app = app(&url, &api.creds.token).await;
    let key = mc.machine().key;
    let r = app.socket.timeout(Duration::from_secs(10)).emit_with_ack("rpc-call", vec![json!({"method": format!("{machine_id}:ping-machine"), "params": key.encrypt_b64(&json!({}))}).into()]).await.unwrap();
    let r = r[0].to_json().unwrap();
    assert_eq!(key.decrypt_b64::<Value>(r["result"].as_str().unwrap()).unwrap(), json!("pong"));
    mc.shutdown();
}
