//! `codex/happyMcpStdioBridge.ts`: a minimal STDIO MCP server exposing `change_title`, forwarding
//! calls to the Happy HTTP MCP server. Never writes anything but protocol to stdout.
//!
//! Wire it as a subcommand (e.g. `happy-rs codex-mcp-bridge --url <url>`) and pass that argv as
//! [`crate::cli::CodexStartOptions::happy_mcp_bridge`] to use it instead of Codex's native
//! streamable-HTTP MCP client.

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// `--url <url>` (else `HAPPY_HTTP_MCP_URL`).
pub fn bridge_url(argv: &[String]) -> Option<String> {
    let mut url = None;
    let mut i = 0;
    while i < argv.len() {
        if argv[i] == "--url" && i + 1 < argv.len() {
            url = Some(argv[i + 1].clone());
            i += 1;
        }
        i += 1;
    }
    url.or_else(|| std::env::var("HAPPY_HTTP_MCP_URL").ok()).filter(|u| !u.is_empty())
}

fn tool() -> Value {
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

async fn forward(http: &reqwest::Client, url: &str, args: &Value) -> Value {
    let req = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "change_title", "arguments": args } });
    let res = async {
        let r = http.post(url).header("Accept", "application/json, text/event-stream").json(&req).send().await.map_err(|e| e.to_string())?;
        let v: Value = r.json().await.map_err(|e| e.to_string())?;
        match (v.get("result"), v.get("error")) {
            (Some(r), _) => Ok(r.clone()),
            (_, Some(e)) => Err(e["message"].as_str().unwrap_or("MCP error").to_owned()),
            _ => Err("empty MCP response".to_owned()),
        }
    }
    .await;
    res.unwrap_or_else(|e| json!({ "content": [{ "type": "text", "text": format!("Failed to change chat title: {e}") }], "isError": true }))
}

/// Serve MCP over stdin/stdout until stdin closes. Returns the process exit code.
pub async fn run_happy_mcp_stdio_bridge(url: &str) -> i32 {
    let http = reqwest::Client::new();
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(id) = msg.get("id").filter(|v| !v.is_null()).cloned() else { continue };
        let method = msg["method"].as_str().unwrap_or_default();
        let reply = match method {
            "initialize" => {
                let pv = msg.pointer("/params/protocolVersion").cloned().unwrap_or(json!("2025-06-18"));
                json!({ "jsonrpc": "2.0", "id": id, "result": { "protocolVersion": pv, "capabilities": { "tools": { "listChanged": true } }, "serverInfo": { "name": "Happy MCP Bridge", "version": "1.0.0" } } })
            }
            "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
            "tools/list" => json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": [tool()] } }),
            "tools/call" if msg.pointer("/params/name").and_then(Value::as_str) == Some("change_title") => {
                let args = msg.pointer("/params/arguments").cloned().unwrap_or(json!({}));
                json!({ "jsonrpc": "2.0", "id": id, "result": forward(&http, url, &args).await })
            }
            "tools/call" => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32602, "message": "Tool not found" } }),
            _ => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "Method not found" } }),
        };
        if stdout.write_all(format!("{reply}\n").as_bytes()).await.is_err() || stdout.flush().await.is_err() {
            break;
        }
    }
    0
}
