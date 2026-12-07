//! Simulated Happy app for runner tests (copied from `happy-acp/tests/runner.rs`): a fresh
//! account + credentials in a temp HAPPY home against the local happy-server
//! (`HAPPY_TEST_SERVER`, default http://127.0.0.1:3917), REST for messages/state and a
//! user-scoped socket for RPC.
#![allow(dead_code)]

use std::path::Path;
use std::time::{Duration, Instant};

use happy_client::api::auth_get_token;
use happy_client::persistence::*;
use happy_client::Config;
use happy_protocol::b64;
use happy_protocol::crypto::{self, EncryptionKey, Variant};
use serde_json::{json, Value};

pub fn server() -> String {
    std::env::var("HAPPY_TEST_SERVER").unwrap_or_else(|_| "http://127.0.0.1:3917".into())
}

pub async fn server_up() -> bool {
    reqwest::Client::new()
        .get(server())
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .is_ok_and(|r| r.status().is_success())
}

pub async fn wait<T>(what: &str, secs: u64, mut f: impl AsyncFnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f().await {
            return v;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}
/// A fresh account + credentials in a temp HAPPY home, and the app's view of it.
pub struct App {
    pub url: String,
    pub token: String,
    pub secret: [u8; 32],
    pub http: reqwest::Client,
    pub cfg: Config,
    _home: tempfile::TempDir,
}

pub struct AppSession {
    pub id: String,
    pub key: EncryptionKey,
    pub socket: socketio::Socket,
}

impl App {
    pub async fn new() -> Self {
        let url = server();
        let home = tempfile::tempdir().unwrap();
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
        Self {
            url,
            token,
            secret,
            http: reqwest::Client::new(),
            cfg,
            _home: home,
        }
    }

    pub async fn get(&self, path: &str) -> Option<Value> {
        self.http
            .get(format!("{}{path}", self.url))
            .bearer_auth(&self.token)
            .send()
            .await
            .ok()?
            .json()
            .await
            .ok()
    }

    /// The session whose metadata path is `cwd`.
    pub async fn find_session(&self, cwd: &Path) -> AppSession {
        let content_secret = crypto::content_secret_key_from_seed(&self.secret);
        let (id, key) = wait("session", 30, async || {
            let v = self.get("/v1/sessions").await?;
            for s in v["sessions"].as_array()? {
                let k = crypto::unwrap_data_key(
                    &b64::decode(s["dataEncryptionKey"].as_str()?).ok()?,
                    &content_secret,
                )?;
                let key = EncryptionKey::new(k, Variant::DataKey);
                let md: Value = key.decrypt_b64(s["metadata"].as_str()?)?;
                if md["path"] == cwd.display().to_string() {
                    return Some((s["id"].as_str()?.to_owned(), key));
                }
            }
            None
        })
        .await;
        let mut o = socketio::ManagerOptions::default();
        o.engine.path = "/v1/updates".into();
        o.engine.transports = vec![socketio::TransportKind::Websocket];
        let m = socketio::Manager::new(&self.url, o);
        let socket = m.socket(
            "/",
            socketio::SocketOptions {
                auth: socketio::Auth::Static(
                    json!({"token": self.token, "clientType": "user-scoped"}),
                ),
                ..Default::default()
            },
        );
        let mut ev = socket.take_events().unwrap();
        while !matches!(
            ev.recv().await.unwrap(),
            socketio::SocketEvent::Connect { .. }
        ) {}
        tokio::spawn(async move { while ev.recv().await.is_some() {} });
        AppSession { id, key, socket }
    }

    pub async fn state(&self, s: &AppSession, field: &str) -> Option<Value> {
        let v = self.get("/v1/sessions").await?;
        let x = v["sessions"]
            .as_array()?
            .iter()
            .find(|x| x["id"] == s.id.as_str())?
            .clone();
        s.key.decrypt_b64::<Value>(x[field].as_str()?)
    }

    pub async fn send_user(&self, s: &AppSession, text: &str, meta: Value, local_id: &str) {
        let mut m = json!({"sentFrom": "e2e"});
        m.as_object_mut()
            .unwrap()
            .extend(meta.as_object().unwrap().clone());
        let user = json!({"role": "user", "content": {"type": "text", "text": text}, "meta": m});
        let r = self
            .http
            .post(format!("{}/v3/sessions/{}/messages", self.url, s.id))
            .bearer_auth(&self.token)
            .json(
                &json!({"messages": [{"content": s.key.encrypt_b64(&user), "localId": local_id}]}),
            )
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success());
    }

    pub async fn messages(&self, s: &AppSession) -> Vec<Value> {
        let Some(v) = self
            .get(&format!(
                "/v3/sessions/{}/messages?after_seq=0&limit=500",
                s.id
            ))
            .await
        else {
            return vec![];
        };
        v["messages"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|m| s.key.decrypt_b64(m["content"]["c"].as_str()?))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub async fn rpc(&self, s: &AppSession, method: &str, params: Value) -> Value {
        let r = s.socket.timeout(Duration::from_secs(10)).emit_with_ack("rpc-call", vec![json!({"method": format!("{}:{method}", s.id), "params": s.key.encrypt_b64(&params)}).into()]).await.unwrap();
        let v = r[0].to_json().unwrap();
        assert_eq!(v["ok"], true, "{v}");
        v["result"]
            .as_str()
            .and_then(|x| s.key.decrypt_b64::<Value>(x))
            .unwrap_or(Value::Null)
    }
}

/// The `ev` of every session-protocol envelope, and the raw decrypted bodies.
pub fn session_events(bodies: &[Value]) -> Vec<Value> {
    bodies
        .iter()
        .filter(|b| b["role"] == "session")
        .map(|b| b["content"]["ev"].clone())
        .collect()
}

pub fn ready_count(bodies: &[Value]) -> usize {
    bodies
        .iter()
        .filter(|b| {
            b["role"] == "agent"
                && b["content"]["type"] == "event"
                && b["content"]["data"]["type"] == "ready"
        })
        .count()
}

impl App {
    /// Wait until `n` turn-end envelopes exist; returns all bodies.
    pub async fn wait_turn_ends(&self, s: &AppSession, n: usize) -> Vec<Value> {
        wait(&format!("{n} turn-end(s)"), 60, async || {
            let b = self.messages(s).await;
            (session_events(&b)
                .iter()
                .filter(|e| e["t"] == "turn-end")
                .count()
                >= n)
                .then_some(b)
        })
        .await
    }

    pub async fn wait_archived(&self, s: &AppSession) -> Value {
        wait("archived metadata", 20, async || {
            self.state(s, "metadata")
                .await
                .filter(|m| m["lifecycleState"] == "archived")
        })
        .await
    }
}
