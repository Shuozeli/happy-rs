//! Golden tests against outputs recorded from the real happy-cli TypeScript code
//! (`tests/fixtures/golden.json`, regenerated with
//! `cd ~/projects/happy/packages/happy-cli && tsx <crate>/tests/golden/gen.mts <crate>/tests/fixtures/golden.json`).
//! UUIDs / envelope ids are normalized by order of first appearance; `device.signedAt` is
//! normalized after checking that `device.signature` verifies (for both TS and Rust frames).

mod common;

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::gateway::FakeGateway;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use happy_acp::message::AgentMessage;
use happy_acp::session_manager::{AcpSessionManager, Env};
use happy_openclaw::auth::*;
use happy_openclaw::backend::{
    map_status, ChatEventMapper, OpenClawBackend, OpenClawBackendOptions,
};
use happy_openclaw::socket::{OpenClawSocket, SocketOptions};
use happy_openclaw::types::{ConnectionStatus, GatewayConfig};
use happy_protocol::session::TurnEndStatus;
use serde_json::{json, Value};

fn golden() -> &'static Value {
    static G: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    G.get_or_init(|| serde_json::from_str(include_str!("fixtures/golden.json")).unwrap())
}

fn check(label: &str, ts: &Value, rs: &Value, f: &mut Vec<String>) {
    if ts != rs {
        f.push(format!("{label}\n   ts: {ts}\n   rs: {rs}"));
    }
}

fn finish(name: &str, n: usize, f: Vec<String>) {
    eprintln!("golden {name}: {} / {n} match", n - f.len());
    assert!(f.is_empty(), "{} mismatches:\n{}", f.len(), f.join("\n"));
}

#[derive(Default)]
struct Norm {
    ids: HashMap<String, String>,
}

fn is_uuid(s: &str) -> bool {
    let p: Vec<&str> = s.split('-').collect();
    p.len() == 5
        && [8, 4, 4, 4, 12]
            .iter()
            .zip(&p)
            .all(|(n, x)| x.len() == *n && x.chars().all(|c| c.is_ascii_hexdigit()))
}

impl Norm {
    fn id(&mut self, s: &str) -> String {
        let n = self.ids.len();
        self.ids
            .entry(s.to_owned())
            .or_insert_with(|| format!("<id{n}>"))
            .clone()
    }
    fn uuids(&mut self, v: &Value) -> Value {
        match v {
            Value::String(s) if is_uuid(s) => Value::String(self.id(s)),
            Value::Array(a) => Value::Array(a.iter().map(|x| self.uuids(x)).collect()),
            Value::Object(o) => {
                Value::Object(o.iter().map(|(k, x)| (k.clone(), self.uuids(x))).collect())
            }
            other => other.clone(),
        }
    }
}

fn bytes(v: &Value) -> Vec<u8> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|b| b.as_u64().unwrap() as u8)
        .collect()
}

// ---------------------------------------------------------------- auth

#[test]
fn auth_matches_ts() {
    let a = &golden()["auth"];
    let mut f = vec![];
    let mut n = 0;
    for c in a["base64"].as_array().unwrap() {
        check(
            "b64 enc",
            &c["enc"],
            &json!(base64_url_encode(&bytes(&c["bytes"]))),
            &mut f,
        );
        n += 1;
    }
    for c in a["decode"].as_array().unwrap() {
        let d = base64_url_decode(c["input"].as_str().unwrap()).unwrap();
        check(
            &format!("b64 dec {}", c["input"]),
            &c["bytes"],
            &json!(d),
            &mut f,
        );
        n += 1;
    }
    for c in a["payloads"].as_array().unwrap() {
        let i = &c["input"];
        let scopes: Vec<String> = i["scopes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap().to_owned())
            .collect();
        let p = build_device_auth_payload(&DeviceAuthPayload {
            device_id: i["deviceId"].as_str().unwrap(),
            client_id: i["clientId"].as_str().unwrap(),
            client_mode: i["clientMode"].as_str().unwrap(),
            role: i["role"].as_str().unwrap(),
            scopes: &scopes,
            signed_at_ms: i["signedAtMs"].as_i64().unwrap(),
            token: i["token"].as_str(),
            nonce: i["nonce"].as_str().unwrap(),
        });
        check(&format!("payload {i}"), &c["output"], &json!(p), &mut f);
        n += 1;
    }
    for c in a["identities"].as_array().unwrap() {
        let seed: [u8; 32] = bytes(&c["seed"]).try_into().unwrap();
        let id = identity_from_secret(&seed);
        let rs = json!({"deviceId": id.device_id, "publicKey": id.public_key, "privateKey": id.private_key});
        check("identity", &c["identity"], &rs, &mut f);
        // loadOrCreateDeviceIdentity on a stored identity with a stale deviceId.
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("openclaw")).unwrap();
        let p = home.path().join("openclaw/device-identity.json");
        std::fs::write(&p, json!({"version": 1, "deviceId": "stale", "publicKey": id.public_key, "privateKey": id.private_key, "createdAtMs": 1, "extra": [1]}).to_string()).unwrap();
        let loaded = load_or_create_device_identity(home.path()).unwrap();
        check(
            "loaded",
            &c["identity"],
            &json!({"deviceId": loaded.device_id, "publicKey": loaded.public_key, "privateKey": loaded.private_key}),
            &mut f,
        );
        check(
            "rewritten file",
            &c["rewritten"],
            &json!(std::fs::read_to_string(&p).unwrap()),
            &mut f,
        );
        for s in c["sigs"].as_array().unwrap() {
            let sig = sign_payload(&id.private_key, s["msg"].as_str().unwrap()).unwrap();
            check(&format!("sig {}", s["msg"]), &s["sig"], &json!(sig), &mut f);
            n += 1;
        }
        n += 3;
    }
    finish("auth", n, f);
}

// ---------------------------------------------------------------- mapper / pipeline

struct FakeEnv(u64);
impl Env for FakeEnv {
    fn now_ms(&mut self) -> i64 {
        5000
    }
    fn create_id(&mut self) -> String {
        self.0 += 1;
        format!("rs-id-{}", self.0)
    }
}

fn status_of(s: &str) -> ConnectionStatus {
    match s {
        "connecting" => ConnectionStatus::Connecting,
        "connected" => ConnectionStatus::Connected,
        "error" => ConnectionStatus::Error,
        "pairing_required" => ConnectionStatus::PairingRequired,
        _ => ConnectionStatus::Disconnected,
    }
}

fn map_op(m: &mut ChatEventMapper, op: &Value) -> Option<Vec<AgentMessage>> {
    match op["op"].as_str().unwrap() {
        "reset" => {
            m.reset();
            Some(vec![])
        }
        "event" => Some(m.map(op["event"].as_str().unwrap(), &op["payload"]).0),
        "status" => Some(
            map_status(
                status_of(op["status"].as_str().unwrap()),
                op["error"].as_str(),
                op["details"]["pairingRequestId"].as_str(),
                None,
            )
            .into_iter()
            .collect(),
        ),
        _ => None,
    }
}

fn norm_envelopes(n: &mut Norm, v: &Value) -> Value {
    let mut v = v.clone();
    for e in v.as_array_mut().unwrap() {
        for k in ["id", "turn"] {
            if let Some(s) = e.get(k).and_then(Value::as_str).map(str::to_owned) {
                e[k] = json!(n.id(&s));
            }
        }
        if let Some(s) = e["ev"]
            .get("call")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            e["ev"]["call"] = json!(n.id(&s));
        }
    }
    v
}

#[test]
fn mapper_matches_ts() {
    let mut f = vec![];
    let mut n = 0;
    for c in golden()["mapper"].as_array().unwrap() {
        let mut m = ChatEventMapper::default();
        let (mut nt, mut nr) = (Norm::default(), Norm::default());
        for (i, (op, ts)) in c["ops"]
            .as_array()
            .unwrap()
            .iter()
            .zip(c["results"].as_array().unwrap())
            .enumerate()
        {
            let rs = json!(map_op(&mut m, op).unwrap());
            check(
                &format!("mapper {} op#{i} {op}", c["name"]),
                &nt.uuids(ts),
                &nr.uuids(&rs),
                &mut f,
            );
            n += 1;
        }
    }
    finish("mapper", n, f);
}

#[test]
fn pipeline_matches_ts() {
    let mut f = vec![];
    let mut n = 0;
    for c in golden()["pipeline"].as_array().unwrap() {
        let mut m = ChatEventMapper::default();
        let mut sm = AcpSessionManager::with_env(Box::new(FakeEnv(0)));
        let (mut nt, mut nr) = (Norm::default(), Norm::default());
        for (i, (op, ts)) in c["ops"]
            .as_array()
            .unwrap()
            .iter()
            .zip(c["results"].as_array().unwrap())
            .enumerate()
        {
            let envs = match op["op"].as_str().unwrap() {
                "start" => sm.start_turn(),
                "end" => sm.end_turn(
                    serde_json::from_value::<TurnEndStatus>(op["status"].clone()).unwrap(),
                ),
                _ => map_op(&mut m, op)
                    .unwrap()
                    .iter()
                    .flat_map(|msg| sm.map_message(msg))
                    .collect(),
            };
            let rs = norm_envelopes(&mut nr, &serde_json::to_value(envs).unwrap());
            check(
                &format!("pipeline {} op#{i} {op}", c["name"]),
                &norm_envelopes(&mut nt, ts),
                &rs,
                &mut f,
            );
            n += 1;
        }
    }
    finish("pipeline", n, f);
}

// ---------------------------------------------------------------- socket / backend vs fake gateway

const SEED: [u8; 32] = {
    let mut s = [0u8; 32];
    let mut i = 0;
    while i < 32 {
        s[i] = i as u8 + 1;
        i += 1;
    }
    s
};

fn prep_home(c: &Value) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("openclaw")).unwrap();
    let id = identity_from_secret(&SEED);
    std::fs::write(
        dir.path().join("openclaw/device-identity.json"),
        json!({"version": 1, "deviceId": "x", "publicKey": id.public_key, "privateKey": id.private_key, "createdAtMs": 1}).to_string(),
    )
    .unwrap();
    if !c["storedToken"].is_null() {
        std::fs::write(
            dir.path().join("openclaw/device-auth-token.json"),
            c["storedToken"].to_string(),
        )
        .unwrap();
    }
    dir
}

fn token_file(dir: &Path) -> Value {
    std::fs::read_to_string(dir.join("openclaw/device-auth-token.json"))
        .ok()
        .map(|s| {
            let mut v: Value = serde_json::from_str(&s).unwrap();
            v["createdAtMs"] = json!(0);
            v
        })
        .unwrap_or(Value::Null)
}

/// Verify `device.signature` of a connect frame, then normalize ids / signedAt / signature.
fn norm_frames(n: &mut Norm, frames: &[Value], f: &mut Vec<String>, label: &str) -> Value {
    let mut out = vec![];
    for fr in frames {
        let mut fr = fr.clone();
        if fr["method"] == "connect" {
            let p = &fr["params"];
            let d = &p["device"];
            let scopes: Vec<String> = p["scopes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s.as_str().unwrap().to_owned())
                .collect();
            let payload = build_device_auth_payload(&DeviceAuthPayload {
                device_id: d["id"].as_str().unwrap(),
                client_id: p["client"]["id"].as_str().unwrap(),
                client_mode: p["client"]["mode"].as_str().unwrap(),
                role: p["role"].as_str().unwrap(),
                scopes: &scopes,
                signed_at_ms: d["signedAt"].as_i64().unwrap(),
                token: p["auth"]["token"].as_str(),
                nonce: d["nonce"].as_str().unwrap_or_default(),
            });
            let pk: [u8; 32] = base64_url_decode(d["publicKey"].as_str().unwrap())
                .unwrap()
                .try_into()
                .unwrap();
            let sig = Signature::from_slice(
                &base64_url_decode(d["signature"].as_str().unwrap()).unwrap(),
            )
            .unwrap();
            if VerifyingKey::from_bytes(&pk)
                .unwrap()
                .verify(payload.as_bytes(), &sig)
                .is_err()
            {
                f.push(format!("{label}: bad signature for {payload}"));
            }
            fr["params"]["device"]["signedAt"] = json!(0);
            fr["params"]["device"]["signature"] = json!("<sig>");
        }
        out.push(n.uuids(&fr));
    }
    Value::Array(out)
}

fn norm_logs(url: &str, logs: &[String]) -> Value {
    json!(logs
        .iter()
        .map(|l| {
            let l = l.replace(url, "<url>");
            if l.starts_with("WebSocket error: ") {
                "WebSocket error: <e>".to_owned()
            } else {
                l
            }
        })
        .collect::<Vec<_>>())
}

fn norm_ts_logs(logs: &Value) -> Value {
    let v: Vec<String> = logs
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l.as_str().unwrap().to_owned())
        .collect();
    norm_logs("\u{0}", &v)
}

fn config_of(c: &Value, url: &str) -> GatewayConfig {
    GatewayConfig {
        url: url.to_owned(),
        token: c["config"]["token"].as_str().map(str::to_owned),
        password: c["config"]["password"].as_str().map(str::to_owned),
    }
}

fn res<T: serde::Serialize>(r: Result<T, String>) -> Value {
    match r {
        Ok(v) => json!({"ok": v}),
        Err(e) => json!({"err": e}),
    }
}

async fn wait_for(secs: u64, mut pred: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !pred() && Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn socket_matches_ts() {
    let mut f = vec![];
    let mut n = 0;
    for c in golden()["socket"].as_array().unwrap() {
        let name = c["name"].as_str().unwrap();
        let dir = prep_home(c);
        let gw = FakeGateway::start(&c["script"]).await;
        let statuses = Arc::new(Mutex::new(Vec::<Value>::new()));
        let events = Arc::new(Mutex::new(Vec::<Value>::new()));
        let logs = Arc::new(Mutex::new(Vec::<String>::new()));
        let l = logs.clone();
        let socket = OpenClawSocket::new(SocketOptions {
            home_dir: dir.path().to_path_buf(),
            log: Some(Arc::new(move |m: &str| {
                l.lock().unwrap().push(m.to_owned())
            })),
            ..Default::default()
        });
        let s = statuses.clone();
        socket.on_status_change(Arc::new(move |st, e, p| {
            s.lock().unwrap().push(json!([st.as_str(), e, p]))
        }));
        let e = events.clone();
        socket.on_event(Arc::new(move |ev, p| {
            e.lock().unwrap().push(json!([ev, p]))
        }));
        socket.connect(config_of(c, &gw.url));
        wait_for(5, || {
            statuses.lock().unwrap().iter().any(|s| {
                ["connected", "pairing_required", "error"].contains(&s[0].as_str().unwrap())
            })
        })
        .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut results = vec![];
        for op in c["ops"].as_array().unwrap() {
            let a = |i: usize| op[i].as_str().unwrap();
            let r = match a(0) {
                "listSessions" => res(socket.list_sessions(op[1].as_u64()).await),
                "listAgents" => json!({"ok": socket.list_agents().await}),
                "getHistory" => res(socket.get_history(a(1)).await),
                "sendMessage" => res(socket.send_message(a(1), a(2), None, None).await),
                "abortRun" => res(socket.abort_run(a(1), op[2].as_str()).await),
                "healthCheck" => json!({"ok": socket.health_check().await}),
                _ => res(socket.request(a(1), op.get(2).cloned(), 15_000).await),
            };
            results.push(r);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let state = json!({
            "connected": socket.is_connected(), "mainSessionKey": socket.main_session_key(),
            "serverHost": socket.server_host(), "deviceId": socket.device_id(),
            "pairingRequestId": socket.pairing_request_id(),
        });
        socket.dispose();
        gw.close();
        let label = |x: &str| format!("socket {name} {x}");
        let (mut nt, mut nr) = (Norm::default(), Norm::default());
        check(
            &label("statuses"),
            &c["statuses"],
            &json!(*statuses.lock().unwrap()),
            &mut f,
        );
        check(
            &label("events"),
            &c["events"],
            &json!(*events.lock().unwrap()),
            &mut f,
        );
        check(&label("results"), &c["results"], &json!(results), &mut f);
        let tsf = norm_frames(
            &mut nt,
            c["frames"].as_array().unwrap(),
            &mut f,
            &label("ts frames"),
        );
        let rsf = norm_frames(&mut nr, &gw.frames(), &mut f, &label("rs frames"));
        check(&label("frames"), &tsf, &rsf, &mut f);
        check(
            &label("logs"),
            &norm_ts_logs(&c["logs"]),
            &norm_logs(&gw.url, &logs.lock().unwrap()),
            &mut f,
        );
        check(&label("state"), &c["state"], &state, &mut f);
        let mut tf = c["tokenFile"].clone();
        if tf.is_object() {
            tf["createdAtMs"] = json!(0);
        }
        check(&label("tokenFile"), &tf, &token_file(dir.path()), &mut f);
        n += 7;
    }
    finish("socket", n, f);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backend_matches_ts() {
    let mut f = vec![];
    let mut n = 0;
    for c in golden()["backend"].as_array().unwrap() {
        let name = c["name"].as_str().unwrap();
        let dir = prep_home(c);
        let gw = FakeGateway::start(&c["script"]).await;
        let url = if c["refused"] == true {
            "ws://127.0.0.1:1".to_owned()
        } else {
            gw.url.clone()
        };
        let logs = Arc::new(Mutex::new(Vec::<String>::new()));
        let l = logs.clone();
        let b = OpenClawBackend::new(OpenClawBackendOptions {
            home_dir: dir.path().to_path_buf(),
            gateway_config: config_of(c, &url),
            log: Some(Arc::new(move |m: &str| {
                l.lock().unwrap().push(m.to_owned())
            })),
            ..Default::default()
        });
        let msgs = Arc::new(Mutex::new(Vec::<Value>::new()));
        let m = msgs.clone();
        b.on_message(move |x| m.lock().unwrap().push(x.to_value()));
        let mut results = vec![];
        let mut session_id = "none".to_owned();
        for op in c["ops"].as_array().unwrap() {
            let r = match op[0].as_str().unwrap() {
                "start" => match b.start_session().await {
                    Ok(k) => {
                        session_id = k.clone();
                        json!({"ok": {"sessionId": k}})
                    }
                    Err(e) => json!({"err": e}),
                },
                "prompt" => res(b.send_prompt(&session_id, op[1].as_str().unwrap()).await),
                "wait" => res(b.wait_for_response_complete(3000).await),
                _ => res(b.cancel().await),
            };
            results.push(r);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let device_id = b.device_id();
        b.dispose();
        gw.close();
        let label = |x: &str| format!("backend {name} {x}");
        let (mut nt, mut nr) = (Norm::default(), Norm::default());
        check(&label("results"), &c["results"], &json!(results), &mut f);
        check(
            &label("messages"),
            &nt.uuids(&c["messages"]),
            &nr.uuids(&json!(*msgs.lock().unwrap())),
            &mut f,
        );
        let (mut nt, mut nr) = (Norm::default(), Norm::default());
        let tsf = norm_frames(
            &mut nt,
            c["frames"].as_array().unwrap(),
            &mut f,
            &label("ts frames"),
        );
        let rsf = norm_frames(&mut nr, &gw.frames(), &mut f, &label("rs frames"));
        check(&label("frames"), &tsf, &rsf, &mut f);
        check(
            &label("logs"),
            &norm_ts_logs(&c["logs"]),
            &norm_logs(&url, &logs.lock().unwrap()),
            &mut f,
        );
        check(
            &label("deviceId"),
            &c["deviceId"],
            &json!(device_id),
            &mut f,
        );
        n += 5;
    }
    finish("backend", n, f);
}
