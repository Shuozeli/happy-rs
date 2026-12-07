//! `claude/utils/startHappyServer.ts`: the "Happy MCP" server (`change_title`) on
//! `127.0.0.1:<random>`, MCP streamable HTTP in stateless mode (JSON responses).

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use claude_agent::{SdkMcpServer, SdkTool, ToolResult};
use serde_json::{json, Value};

pub const TOOL_NAMES: &[&str] = &["change_title"];

pub struct HappyMcpServer {
    pub url: String,
    handle: tokio::task::JoinHandle<()>,
}

impl HappyMcpServer {
    /// `on_title(title)` returns `Err(reason)` on failure (reported back to Claude).
    pub async fn start(on_title: impl Fn(String) -> Result<(), String> + Send + Sync + 'static) -> std::io::Result<Self> {
        let on_title = Arc::new(on_title);
        let mut tool = SdkTool::new(
            "change_title",
            "Change the title of the current chat session",
            json!({
                "type": "object",
                "properties": {"title": {"type": "string", "description": "The new title for the chat session"}},
                "required": ["title"],
                "additionalProperties": false,
                "$schema": "http://json-schema.org/draft-07/schema#"
            }),
            move |args| {
                let on_title = on_title.clone();
                async move {
                    let title = args["title"].as_str().unwrap_or_default().to_owned();
                    match on_title(title.clone()) {
                        Ok(()) => ToolResult::text(format!("Successfully changed chat title to: \"{title}\"")),
                        Err(e) => ToolResult::error(format!("Failed to change chat title: {e}")),
                    }
                }
            },
        );
        tool.title = Some("Change Chat Title".into());
        let server = SdkMcpServer::new("Happy MCP", "1.0.0", vec![tool]);
        let app = Router::new().route("/", post(handle).get(not_allowed).delete(not_allowed)).with_state(server);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://127.0.0.1:{}/", listener.local_addr()?.port());
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self { url, handle })
    }

    pub fn stop(&self) {
        self.handle.abort();
    }
}

impl Drop for HappyMcpServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn not_allowed() -> Response {
    (StatusCode::METHOD_NOT_ALLOWED, Json(json!({"jsonrpc": "2.0", "error": {"code": -32000, "message": "Method not allowed."}, "id": null}))).into_response()
}

async fn handle(State(server): State<Arc<SdkMcpServer>>, _headers: HeaderMap, Json(body): Json<Value>) -> Response {
    // A JSON-RPC batch or a single message; notifications get 202 Accepted.
    let msgs: Vec<Value> = match body {
        Value::Array(a) => a,
        v => vec![v],
    };
    let batch = msgs.len() > 1;
    let mut out = Vec::new();
    for m in &msgs {
        if let Some(r) = server.handle(m).await {
            out.push(r);
        }
    }
    if out.is_empty() {
        return StatusCode::ACCEPTED.into_response();
    }
    if batch { Json(Value::Array(out)).into_response() } else { Json(out.remove(0)).into_response() }
}
