//! `daemon/controlServer.ts`: the localhost HTTP API (`/session-started`, `/list`,
//! `/stop-session`, `/spawn-session`, `/stop`). Bodies, status codes and the fastify error
//! shapes (404 route-not-found, 400 validation) match the TS server.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use serde_json::{json, Value};

use crate::types::{SessionEncryption, SpawnSessionOptions, SpawnSessionResult, TrackedSession};

pub type BoxFut<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// What the control server needs from the daemon (the TS callback object).
pub trait ControlHandler: Send + Sync + 'static {
    fn children(&self) -> Vec<TrackedSession>;
    fn stop_session(&self, session_id: &str) -> bool;
    fn spawn_session(&self, options: SpawnSessionOptions) -> BoxFut<SpawnSessionResult>;
    fn request_shutdown(&self);
    fn on_session_webhook(&self, session_id: String, metadata: Value, encryption: Option<SessionEncryption>);
}

pub const AGENTS: &[&str] = &["claude", "codex", "gemini", "openclaw", "agy"];

fn reply(status: StatusCode, body: Value) -> Response {
    (status, [("content-type", "application/json; charset=utf-8")], body.to_string()).into_response()
}

fn bad_request(message: String) -> Response {
    reply(StatusCode::BAD_REQUEST, json!({ "statusCode": 400, "code": "FST_ERR_VALIDATION", "error": "Bad Request", "message": message }))
}

/// fastify body parsing: no body -> `None`; JSON content-type + empty body -> 400; bad JSON ->
/// 400; `text/plain` stays a string (and then fails object schemas); other types -> 415.
fn parse_body(headers: &HeaderMap, body: &Bytes) -> Result<Option<Value>, Response> {
    let ct = headers.get("content-type").and_then(|v| v.to_str().ok()).map(|ct| ct.to_ascii_lowercase());
    let is_json = ct.as_deref().is_some_and(|ct| ct.starts_with("application/json"));
    if body.is_empty() {
        if is_json {
            return Err(reply(
                StatusCode::BAD_REQUEST,
                json!({ "statusCode": 400, "code": "FST_ERR_CTP_EMPTY_JSON_BODY", "error": "Bad Request", "message": "Body cannot be empty when content-type is set to 'application/json'" }),
            ));
        }
        return Ok(None);
    }
    if is_json {
        return serde_json::from_slice::<Value>(body)
            .map(Some)
            .map_err(|e| reply(StatusCode::BAD_REQUEST, json!({ "statusCode": 400, "code": "FST_ERR_CTP_INVALID_JSON_BODY", "error": "Bad Request", "message": e.to_string() })));
    }
    match ct.as_deref() {
        Some(t) if t.starts_with("text/plain") => Ok(Some(Value::String(String::from_utf8_lossy(body).into_owned()))),
        other => Err(reply(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            json!({ "statusCode": 415, "code": "FST_ERR_CTP_INVALID_MEDIA_TYPE", "error": "Unsupported Media Type", "message": format!("Unsupported Media Type: {}", other.unwrap_or("undefined")) }),
        )),
    }
}

fn object(body: &Option<Value>) -> Result<&serde_json::Map<String, Value>, Response> {
    body.as_ref().and_then(Value::as_object).ok_or_else(|| bad_request("body: Expected object".into()))
}

fn req_str(o: &serde_json::Map<String, Value>, k: &str) -> Result<String, Response> {
    o.get(k).and_then(Value::as_str).map(str::to_owned).ok_or_else(|| bad_request(format!("body/{k}: Expected string")))
}

fn opt_str(o: &serde_json::Map<String, Value>, k: &str) -> Result<Option<String>, Response> {
    match o.get(k) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(bad_request(format!("body/{k}: Expected string"))),
    }
}

fn parse_encryption(v: &Value) -> Result<Option<SessionEncryption>, Response> {
    let o = v.as_object().ok_or_else(|| bad_request("body/encryption: Expected object".into()))?;
    let key = req_str(o, "encryptionKey")?;
    let variant = req_str(o, "encryptionVariant")?;
    if variant != "legacy" && variant != "dataKey" {
        return Err(bad_request("body/encryption/encryptionVariant: Invalid enum value. Expected 'legacy' | 'dataKey'".into()));
    }
    let num = |k: &str| o.get(k).and_then(Value::as_f64).map(|f| f as u64).ok_or_else(|| bad_request(format!("body/encryption/{k}: Expected number")));
    let (seq, metadata_version, agent_state_version) = (num("seq")?, num("metadataVersion")?, num("agentStateVersion")?);
    // TS decodeBase64 is lenient; a key we cannot use is dropped rather than stored wrong.
    Ok(happy_protocol::b64::decode_array::<32>(&key).map(|key| SessionEncryption { key, variant, seq, metadata_version, agent_state_version }))
}

async fn session_started(h: Arc<dyn ControlHandler>, headers: HeaderMap, body: Bytes) -> Response {
    let run = || -> Result<Response, Response> {
        let body = parse_body(&headers, &body)?;
        let o = object(&body)?;
        let session_id = req_str(o, "sessionId")?;
        // `metadata: z.any()` still requires the key to be present (null is fine).
        if !o.contains_key("metadata") {
            return Err(bad_request("body/metadata: Required".into()));
        }
        let encryption = match o.get("encryption") {
            None => None,
            Some(v) => parse_encryption(v)?,
        };
        crate::dlog!("[CONTROL SERVER] Session started: {session_id}");
        h.on_session_webhook(session_id, o.get("metadata").cloned().unwrap_or(Value::Null), encryption);
        Ok(reply(StatusCode::OK, json!({ "status": "ok" })))
    };
    run().unwrap_or_else(|e| e)
}

async fn list(h: Arc<dyn ControlHandler>, headers: HeaderMap, body: Bytes) -> Response {
    if let Err(e) = parse_body(&headers, &body) {
        return e;
    }
    let children: Vec<Value> = h
        .children()
        .into_iter()
        .filter_map(|c| Some(json!({ "startedBy": c.started_by, "happySessionId": c.happy_session_id?, "pid": c.pid })))
        .collect();
    crate::dlog!("[CONTROL SERVER] Listing {} sessions", children.len());
    reply(StatusCode::OK, json!({ "children": children }))
}

async fn stop_session(h: Arc<dyn ControlHandler>, headers: HeaderMap, body: Bytes) -> Response {
    let run = || -> Result<Response, Response> {
        let body = parse_body(&headers, &body)?;
        let session_id = req_str(object(&body)?, "sessionId")?;
        crate::dlog!("[CONTROL SERVER] Stop session request: {session_id}");
        Ok(reply(StatusCode::OK, json!({ "success": h.stop_session(&session_id) })))
    };
    run().unwrap_or_else(|e| e)
}

/// Validate the `/spawn-session` body like the zod schema; unknown keys are stripped (so
/// `approvedNewDirectoryCreation` is never honoured here and defaults to `true`, as in TS).
fn spawn_options(headers: &HeaderMap, body: &Bytes) -> Result<SpawnSessionOptions, Response> {
    let body = parse_body(headers, body)?;
    let o = object(&body)?;
    let directory = req_str(o, "directory")?;
    let session_id = opt_str(o, "sessionId")?;
    let agent = opt_str(o, "agent")?;
    if let Some(a) = &agent {
        if !AGENTS.contains(&a.as_str()) {
            return Err(bad_request(format!("body/agent: Invalid enum value. Expected 'claude' | 'codex' | 'gemini' | 'openclaw' | 'agy', received '{a}'")));
        }
    }
    let (permission_mode, model_mode, effort_level) = (opt_str(o, "permissionMode")?, opt_str(o, "modelMode")?, opt_str(o, "effortLevel")?);
    let environment_variables = match o.get("environmentVariables") {
        None => None,
        Some(Value::Object(m)) => Some(
            m.iter()
                .map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())).ok_or_else(|| bad_request(format!("body/environmentVariables/{k}: Expected string"))))
                .collect::<Result<_, _>>()?,
        ),
        Some(_) => return Err(bad_request("body/environmentVariables: Expected object".into())),
    };
    let nonempty = |s: Option<String>| s.filter(|s| !s.is_empty());
    Ok(SpawnSessionOptions {
        directory,
        session_id: nonempty(session_id),
        approved_new_directory_creation: true,
        agent,
        permission_mode: nonempty(permission_mode),
        model_mode: nonempty(model_mode),
        effort_level: nonempty(effort_level),
        environment_variables,
        ..Default::default()
    })
}

/// The `/spawn-session` result -> (status, body) mapping.
pub fn spawn_reply(result: &SpawnSessionResult) -> (StatusCode, Value) {
    match result {
        SpawnSessionResult::Success { session_id } if session_id.is_empty() => (StatusCode::INTERNAL_SERVER_ERROR, json!({ "success": false, "error": "Failed to spawn session: no session ID returned" })),
        SpawnSessionResult::Success { session_id } => (StatusCode::OK, json!({ "success": true, "sessionId": session_id, "approvedNewDirectoryCreation": true })),
        SpawnSessionResult::RequestToApproveDirectoryCreation { directory } => {
            (StatusCode::CONFLICT, json!({ "success": false, "requiresUserApproval": true, "actionRequired": "CREATE_DIRECTORY", "directory": directory }))
        }
        SpawnSessionResult::Error { error_message } => (StatusCode::INTERNAL_SERVER_ERROR, json!({ "success": false, "error": error_message })),
    }
}

async fn spawn_session(h: Arc<dyn ControlHandler>, headers: HeaderMap, body: Bytes) -> Response {
    let opts = match spawn_options(&headers, &body) {
        Ok(o) => o,
        Err(e) => return e,
    };
    crate::dlog!("[CONTROL SERVER] Spawn session request: dir={}, sessionId={}, agent={}", opts.directory, opts.session_id.as_deref().unwrap_or("new"), opts.agent.as_deref().unwrap_or("default"));
    let (status, body) = spawn_reply(&h.spawn_session(opts).await);
    reply(status, body)
}

async fn stop(h: Arc<dyn ControlHandler>, headers: HeaderMap, body: Bytes) -> Response {
    if let Err(e) = parse_body(&headers, &body) {
        return e;
    }
    crate::dlog!("[CONTROL SERVER] Stop daemon request received");
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        h.request_shutdown();
    });
    reply(StatusCode::OK, json!({ "status": "stopping" }))
}

async fn not_found(method: Method, uri: Uri) -> Response {
    reply(StatusCode::NOT_FOUND, json!({ "message": format!("Route {method}:{} not found", uri.path()), "error": "Not Found", "statusCode": 404 }))
}

pub fn router(h: Arc<dyn ControlHandler>) -> Router {
    macro_rules! route {
        ($f:ident) => {{
            let h = h.clone();
            post(move |headers: HeaderMap, body: Bytes| $f(h.clone(), headers, body))
        }};
    }
    Router::new()
        .route("/session-started", route!(session_started))
        .route("/list", route!(list))
        .route("/stop-session", route!(stop_session))
        .route("/spawn-session", route!(spawn_session))
        .route("/stop", route!(stop))
        .fallback(not_found)
        .method_not_allowed_fallback(not_found)
}

pub struct ControlServer {
    pub port: u16,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl ControlServer {
    /// `startDaemonControlServer`: listen on 127.0.0.1 with an ephemeral port.
    pub async fn start(h: Arc<dyn ControlHandler>) -> std::io::Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, router(h))
                .with_graceful_shutdown(async move {
                    let _ = rx.await;
                })
                .await;
        });
        crate::dlog!("[CONTROL SERVER] Started on port {port}");
        Ok(Self { port, stop: Some(tx), task: Some(task) })
    }

    pub async fn stop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if let Some(mut t) = self.task.take() {
            if tokio::time::timeout(Duration::from_secs(1), &mut t).await.is_err() {
                t.abort();
            }
        }
        crate::dlog!("[CONTROL SERVER] Server stopped");
    }
}
