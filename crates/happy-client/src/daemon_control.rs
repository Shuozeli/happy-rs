//! `daemon/controlClient.ts`: talk to the local daemon's HTTP control port.

use std::time::Duration;

use serde_json::{json, Value};

use crate::config::Config;
use crate::persistence::{pid_alive, read_daemon_state};

/// `daemonPost(path, body)`: `Err(message)` mirrors TS `{error}` results.
pub async fn daemon_post(cfg: &Config, path: &str, body: &Value) -> Result<Value, String> {
    let state = read_daemon_state(cfg).ok_or("No daemon running, no state file found")?;
    if !pid_alive(state.pid) {
        return Err("Daemon is not running, file is stale".into());
    }
    let timeout = std::env::var("HAPPY_DAEMON_HTTP_TIMEOUT").ok().and_then(|v| v.parse().ok()).unwrap_or(10_000);
    let r = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{}{path}", state.http_port))
        .json(body)
        .timeout(Duration::from_millis(timeout))
        .send()
        .await
        .map_err(|e| format!("Request failed: {path}, {e}"))?;
    if !r.status().is_success() {
        return Err(format!("Request failed: {path}, HTTP {}", r.status().as_u16()));
    }
    r.json().await.map_err(|e| format!("Request failed: {path}, {e}"))
}

/// `notifyDaemonSessionStarted`: retry every 100ms for up to 3s.
pub async fn notify_session_started(cfg: &Config, session_id: &str, metadata: &Value, encryption: Option<&Value>) -> Result<Value, String> {
    let mut payload = json!({ "sessionId": session_id, "metadata": metadata });
    if let Some(e) = encryption {
        payload["encryption"] = e.clone();
    }
    let deadline = std::time::Instant::now() + Duration::from_millis(3000);
    loop {
        match daemon_post(cfg, "/session-started", &payload).await {
            Ok(v) => return Ok(v),
            Err(e) if std::time::Instant::now() >= deadline => return Err(e),
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

pub async fn list_sessions(cfg: &Config) -> Vec<Value> {
    daemon_post(cfg, "/list", &json!({})).await.ok().and_then(|v| v["children"].as_array().cloned()).unwrap_or_default()
}

pub async fn stop_session(cfg: &Config, session_id: &str) -> bool {
    daemon_post(cfg, "/stop-session", &json!({ "sessionId": session_id })).await.ok().and_then(|v| v["success"].as_bool()).unwrap_or(false)
}

pub async fn spawn_session(cfg: &Config, directory: &str, session_id: Option<&str>) -> Result<Value, String> {
    let mut body = json!({ "directory": directory });
    if let Some(s) = session_id {
        body["sessionId"] = json!(s);
    }
    daemon_post(cfg, "/spawn-session", &body).await
}
