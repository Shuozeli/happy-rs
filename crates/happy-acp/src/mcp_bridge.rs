//! `codex/happyMcpStdioBridge.ts` (`bin/happy-mcp.mjs`): a stdio MCP server exposing
//! `change_title`, forwarding calls to the Happy HTTP MCP server (`--url` /
//! `HAPPY_HTTP_MCP_URL`). Never writes anything but MCP messages to stdout.

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

pub const LATEST_PROTOCOL_VERSION: &str = "2025-06-18";
const SUPPORTED: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05", "2024-10-07"];

/// `parseArgs`: `--url <url>`, else `HAPPY_HTTP_MCP_URL`.
pub fn resolve_url(args: &[String]) -> Option<String> {
    let mut url = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--url" && i + 1 < args.len() {
            url = Some(args[i + 1].clone());
            i += 1;
        }
        i += 1;
    }
    url.or_else(|| std::env::var("HAPPY_HTTP_MCP_URL").ok())
        .filter(|u| !u.is_empty())
}

fn tool_def() -> Value {
    json!({
        "name": "change_title",
        "title": "Change Chat Title",
        "description": "Change the title of the current chat session",
        "inputSchema": {
            "type": "object",
            "properties": {"title": {"type": "string", "description": "The new title for the chat session"}},
            "required": ["title"],
            "additionalProperties": false,
            "$schema": "http://json-schema.org/draft-07/schema#"
        }
    })
}

/// Streamable-HTTP client (JSON responses or a single SSE `message` event).
struct HttpClient {
    url: String,
    http: reqwest::Client,
    session: Option<String>,
    initialized: bool,
    next_id: i64,
}

impl HttpClient {
    async fn post(&mut self, body: Value) -> Result<Option<Value>, String> {
        let mut r = self
            .http
            .post(&self.url)
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json")
            .json(&body);
        if let Some(s) = &self.session {
            r = r.header("mcp-session-id", s);
        }
        let resp = r.send().await.map_err(|e| e.to_string())?;
        if let Some(s) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            self.session = Some(s.to_owned());
        }
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        let sse = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|c| c.starts_with("text/event-stream"));
        let text = resp.text().await.map_err(|e| e.to_string())?;
        if text.trim().is_empty() {
            return Ok(None);
        }
        if sse {
            let data: String = text
                .lines()
                .filter_map(|l| l.strip_prefix("data:"))
                .map(str::trim_start)
                .collect::<Vec<_>>()
                .join("\n");
            return serde_json::from_str(&data)
                .map(Some)
                .map_err(|e| e.to_string());
        }
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| e.to_string())
    }

    async fn ensure(&mut self) -> Result<(), String> {
        if self.initialized {
            return Ok(());
        }
        self.next_id += 1;
        let init = json!({"jsonrpc": "2.0", "id": self.next_id, "method": "initialize", "params": {"protocolVersion": LATEST_PROTOCOL_VERSION, "capabilities": {}, "clientInfo": {"name": "happy-stdio-bridge", "version": "1.0.0"}}});
        let r = self.post(init).await?.ok_or("empty initialize response")?;
        if let Some(e) = r.get("error") {
            return Err(e["message"]
                .as_str()
                .unwrap_or("initialize failed")
                .to_owned());
        }
        let _ = self
            .post(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        self.initialized = true;
        Ok(())
    }

    async fn call_tool(&mut self, args: Value) -> Result<Value, String> {
        self.ensure().await?;
        self.next_id += 1;
        let r = self.post(json!({"jsonrpc": "2.0", "id": self.next_id, "method": "tools/call", "params": {"name": "change_title", "arguments": args}})).await?.ok_or("empty tools/call response")?;
        if let Some(e) = r.get("error") {
            return Err(e["message"]
                .as_str()
                .unwrap_or("tools/call failed")
                .to_owned());
        }
        Ok(r["result"].clone())
    }
}

/// Serve MCP over newline-delimited JSON on `input` / `output` until `input` ends.
pub async fn serve<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    input: R,
    mut output: W,
    url: String,
) -> std::io::Result<()> {
    let mut client = HttpClient {
        url,
        http: reqwest::Client::new(),
        session: None,
        initialized: false,
        next_id: 0,
    };
    let mut lines = BufReader::new(input).lines();
    while let Some(line) = lines.next_line().await? {
        let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            continue;
        };
        let Some(id) = msg.get("id").cloned() else {
            continue;
        }; // notifications
        let result: Result<Value, (i64, String)> = match method {
            "initialize" => {
                let requested = msg["params"]["protocolVersion"]
                    .as_str()
                    .unwrap_or(LATEST_PROTOCOL_VERSION);
                let version = if SUPPORTED.contains(&requested) {
                    requested
                } else {
                    LATEST_PROTOCOL_VERSION
                };
                Ok(
                    json!({"protocolVersion": version, "capabilities": {"tools": {"listChanged": true}}, "serverInfo": {"name": "Happy MCP Bridge", "version": "1.0.0"}}),
                )
            }
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": [tool_def()]})),
            "tools/call" if msg["params"]["name"] == "change_title" => {
                let args = msg["params"]["arguments"].clone();
                if !args["title"].is_string() {
                    Err((-32602, "Invalid arguments for tool change_title".into()))
                } else {
                    Ok(match client.call_tool(args).await {
                        Ok(r) => r,
                        Err(e) => {
                            json!({"content": [{"type": "text", "text": format!("Failed to change chat title: {e}")}], "isError": true})
                        }
                    })
                }
            }
            "tools/call" => Err((
                -32602,
                format!(
                    "Tool {} not found",
                    msg["params"]["name"].as_str().unwrap_or_default()
                ),
            )),
            _ => Err((-32601, "Method not found".into())),
        };
        let resp = match result {
            Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
            Err((code, message)) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
            }
        };
        let mut s = serde_json::to_string(&resp).unwrap();
        s.push('\n');
        output.write_all(s.as_bytes()).await?;
        output.flush().await?;
    }
    Ok(())
}

/// Entry point for a `mcp-bridge` subcommand: `args` are the arguments after it.
pub async fn run_stdio_bridge(args: &[String]) -> i32 {
    let Some(url) = resolve_url(args) else {
        eprintln!("[happy-mcp] Missing target URL. Set HAPPY_HTTP_MCP_URL or pass --url <http://127.0.0.1:PORT>");
        return 2;
    };
    match serve(tokio::io::stdin(), tokio::io::stdout(), url).await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("[happy-mcp] Fatal: {e}");
            1
        }
    }
}
