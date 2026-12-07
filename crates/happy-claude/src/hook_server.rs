//! `startHookServer.ts` + `generateHookSettings.ts` + `session_hook_forwarder.cjs`:
//! Claude's SessionStart hook reports the Claude session id to Happy.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::Router;
use serde_json::{json, Value};

type OnHook = Arc<dyn Fn(String, Value) + Send + Sync>;
type OnEvent = Arc<dyn Fn(String, Value) + Send + Sync>;

#[derive(Clone)]
struct Handlers {
    session: OnHook,
    event: Arc<std::sync::Mutex<Option<OnEvent>>>,
}

pub struct HookServer {
    pub port: u16,
    handle: tokio::task::JoinHandle<()>,
    event: Arc<std::sync::Mutex<Option<OnEvent>>>,
}

impl HookServer {
    /// `on_session_hook(session_id, data)` for each SessionStart hook with a `session_id`/`sessionId`.
    pub async fn start(on_session_hook: impl Fn(String, Value) + Send + Sync + 'static) -> std::io::Result<Self> {
        let h = Handlers { session: Arc::new(on_session_hook), event: Default::default() };
        let event_slot = h.event.clone();
        let app = Router::new()
            .route("/hook/session-start", post(session_start))
            .route("/hook/event", post(hook_event))
            .fallback(|| async { (StatusCode::NOT_FOUND, "not found") })
            .with_state(h);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self { port, handle, event: event_slot })
    }

    /// Other hook events (`hook_event_name`, data): used for local-mode thinking detection.
    pub fn set_event_handler(&self, f: impl Fn(String, Value) + Send + Sync + 'static) {
        *self.event.lock().unwrap() = Some(Arc::new(f));
    }

    pub fn clear_event_handler(&self) {
        *self.event.lock().unwrap() = None;
    }

    pub fn stop(&self) {
        self.handle.abort();
    }
}

impl Drop for HookServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn session_start(State(h): State<Handlers>, body: Bytes) -> (StatusCode, &'static str) {
    let data: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    let sid = data.get("session_id").or_else(|| data.get("sessionId")).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    if let Some(sid) = sid {
        (h.session)(sid, data);
    }
    (StatusCode::OK, "ok")
}

async fn hook_event(State(h): State<Handlers>, body: Bytes) -> (StatusCode, &'static str) {
    let data: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    let name = data["hook_event_name"].as_str().unwrap_or_default().to_owned();
    let f = h.event.lock().unwrap().clone();
    if let Some(f) = f {
        f(name, data);
    }
    (StatusCode::OK, "ok")
}

/// `generateHookSettingsFile(port)`: `<happyHome>/tmp/hooks/session-hook-<pid>.json`.
/// `forwarder` is the command prefix that forwards stdin to the port (e.g.
/// `"/path/happy-rs" hook-forward`).
pub fn generate_settings_file(happy_home: &Path, port: u16, forwarder: &str) -> std::io::Result<PathBuf> {
    let dir = happy_home.join("tmp").join("hooks");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("session-hook-{}.json", std::process::id()));
    // SessionStart as in TS; the event hooks replace TS's fetch-interception thinking signal
    // (which cannot work with the native claude binary).
    let ev = |name: &str| json!([{"matcher": "*", "hooks": [{"type": "command", "command": format!("{forwarder} {port} event")}]}]).as_array().cloned().map(|a| (name.to_owned(), Value::Array(a)));
    let mut hooks = serde_json::Map::new();
    hooks.insert("SessionStart".into(), json!([{"matcher": "*", "hooks": [{"type": "command", "command": format!("{forwarder} {port}")}]}]));
    for name in ["UserPromptSubmit", "Stop", "StopFailure"] {
        if let Some((k, v)) = ev(name) {
            hooks.insert(k, v);
        }
    }
    let settings = json!({ "hooks": hooks });
    std::fs::write(&path, serde_json::to_string_pretty(&settings).unwrap())?;
    Ok(path)
}

pub fn cleanup_settings_file(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// The forwarder itself (`happy-rs hook-forward <port> [event]`): POST stdin to the hook server
/// (`/hook/session-start`, or `/hook/event`). Never fails loudly: Claude must not be disturbed
/// by a dead Happy process.
pub fn forward_stdin(port: u16) {
    forward_stdin_to(port, "/hook/session-start")
}

pub fn forward_stdin_to(port: u16, path: &str) {
    let mut body = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut body);
    let Ok(mut s) = std::net::TcpStream::connect(("127.0.0.1", port)) else { return };
    use std::io::Write;
    let _ = s.set_write_timeout(Some(std::time::Duration::from_secs(5)));
    let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    let head = format!("POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    let _ = s.write_all(head.as_bytes()).and_then(|_| s.write_all(&body));
    let mut sink = Vec::new();
    let _ = s.read_to_end(&mut sink);
}
