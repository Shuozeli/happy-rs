//! A simulated Happy mobile app against a local happy-server (account, session discovery,
//! encrypted messages, RPC), shared by the runner tests.

#![allow(dead_code)]

use std::time::{Duration, Instant};

use happy_client::api::auth_get_token;
use happy_client::persistence::*;
use happy_client::Config;
use happy_protocol::b64;
use happy_protocol::crypto::{self, EncryptionKey, Variant};
use serde_json::{json, Value};

pub async fn server() -> Option<String> {
    let url = std::env::var("HAPPY_TEST_SERVER").unwrap_or_else(|_| "http://127.0.0.1:3917".into());
    match reqwest::get(&url).await {
        Ok(r) if r.status().is_success() => Some(url),
        _ => {
            eprintln!("skipping: no happy-server at {url}");
            None
        }
    }
}

pub async fn wait<T>(what: &str, secs: u64, mut f: impl AsyncFnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f().await {
            return v;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

pub struct App {
    pub url: String,
    pub token: String,
    pub secret: [u8; 32],
    pub http: reqwest::Client,
    pub socket: Option<socketio::Socket>,
    pub sid: String,
    pub key: Option<EncryptionKey>,
    local: std::sync::atomic::AtomicU64,
}

/// A fresh account with dataKey credentials written into `home` (temp `HAPPY_HOME_DIR`).
pub async fn account(url: &str, home: &std::path::Path) -> (Config, App) {
    let cfg = Config::new(home, url, "1.2.6");
    let secret: [u8; 32] = crypto::random_array();
    let token = auth_get_token(&cfg, &secret).await.unwrap();
    write_credentials(&cfg, &Credentials { token: token.clone(), keys: CredentialKeys::DataKey { public_key: crypto::content_public_key_from_seed(&secret), machine_key: crypto::random_array() } }).unwrap();
    happy_client::api::ensure_machine_id(&cfg, true).await.unwrap();
    (cfg, App { url: url.into(), token, secret, http: reqwest::Client::new(), socket: None, sid: String::new(), key: None, local: Default::default() })
}

impl App {
    pub async fn get(&self, path: &str) -> Option<Value> {
        self.http.get(format!("{}{path}", self.url)).bearer_auth(&self.token).send().await.ok()?.json::<Value>().await.ok()
    }

    /// Find the session whose metadata matches, unwrap its key and connect the app socket.
    pub async fn attach(&mut self, mut pred: impl FnMut(&Value) -> bool) {
        let content_secret = crypto::content_secret_key_from_seed(&self.secret);
        let (sid, key) = wait("session", 60, async || {
            let v = self.get("/v1/sessions").await?;
            for s in v["sessions"].as_array()? {
                let k = crypto::unwrap_data_key(&b64::decode(s["dataEncryptionKey"].as_str()?).ok()?, &content_secret)?;
                let key = EncryptionKey::new(k, Variant::DataKey);
                let md: Value = key.decrypt_b64(s["metadata"].as_str()?)?;
                if pred(&md) {
                    return Some((s["id"].as_str()?.to_owned(), key));
                }
            }
            None
        })
        .await;
        self.sid = sid;
        self.key = Some(key);
        let mut o = socketio::ManagerOptions::default();
        o.engine.path = "/v1/updates".into();
        o.engine.transports = vec![socketio::TransportKind::Websocket];
        let m = socketio::Manager::new(&self.url, o);
        let app = m.socket("/", socketio::SocketOptions { auth: socketio::Auth::Static(json!({"token": self.token, "clientType": "user-scoped"})), ..Default::default() });
        let mut ev = app.take_events().unwrap();
        while !matches!(ev.recv().await.unwrap(), socketio::SocketEvent::Connect { .. }) {}
        tokio::spawn(async move { while ev.recv().await.is_some() {} });
        std::mem::forget(m);
        self.socket = Some(app);
    }

    pub fn key(&self) -> &EncryptionKey {
        self.key.as_ref().unwrap()
    }

    pub async fn state(&self, field: &str) -> Option<Value> {
        let v = self.get("/v1/sessions").await?;
        let s = v["sessions"].as_array()?.iter().find(|s| s["id"] == self.sid.as_str())?.clone();
        self.key().decrypt_b64::<Value>(s[field].as_str()?)
    }

    pub async fn bodies(&self) -> Vec<Value> {
        let Some(v) = self.get(&format!("/v3/sessions/{}/messages?after_seq=0&limit=500", self.sid)).await else { return vec![] };
        v["messages"].as_array().map(|a| a.iter().filter_map(|m| self.key().decrypt_b64(m["content"]["c"].as_str()?)).collect()).unwrap_or_default()
    }

    /// Session-protocol envelopes the CLI posted.
    pub async fn envelopes(&self) -> Vec<Value> {
        self.bodies().await.into_iter().filter(|b| b["role"] == "session").map(|b| b["content"].clone()).collect()
    }

    /// Legacy `event` messages (`message`, `ready`, ...).
    pub async fn events(&self) -> Vec<Value> {
        self.bodies().await.into_iter().filter(|b| b["role"] == "agent" && b["content"]["type"] == "event").map(|b| b["content"]["data"].clone()).collect()
    }

    pub async fn send(&self, text: &str, meta: Value) {
        let mut m = json!({"sentFrom": "e2e"});
        for (k, v) in meta.as_object().unwrap() {
            m[k] = v.clone();
        }
        let user = json!({"role": "user", "content": {"type": "text", "text": text}, "meta": m});
        let n = self.local.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let r = self.http.post(format!("{}/v3/sessions/{}/messages", self.url, self.sid)).bearer_auth(&self.token).json(&json!({"messages": [{"content": self.key().encrypt_b64(&user), "localId": format!("app-{}-{n}", uuid::Uuid::new_v4())}]})).send().await.unwrap();
        assert!(r.status().is_success());
    }

    /// Session-scoped RPC like the app; returns the decrypted result (or `{error}`).
    pub async fn rpc(&self, method: &str, params: Value) -> Value {
        let r = self
            .socket
            .as_ref()
            .unwrap()
            .timeout(Duration::from_secs(30))
            .emit_with_ack("rpc-call", vec![json!({"method": format!("{}:{method}", self.sid), "params": self.key().encrypt_b64(&params)}).into()])
            .await
            .unwrap();
        let v = r[0].to_json().unwrap();
        match v["result"].as_str() {
            Some(c) => self.key().decrypt_b64(c).unwrap_or(Value::Null),
            None => v,
        }
    }
}
