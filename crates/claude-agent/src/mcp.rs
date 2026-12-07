//! MCP server configs and in-process SDK MCP tool servers (`createSdkMcpServer` + `tool()`),
//! served over `mcp_message` control requests (JSON-RPC 2.0).

use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::BoxFuture;

/// `CallToolResult`.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolResult {
    pub content: Vec<Value>,
    pub is_error: bool,
    pub structured_content: Option<Value>,
}

impl ToolResult {
    pub fn text(t: impl Into<String>) -> Self {
        Self { content: vec![json!({"type": "text", "text": t.into()})], is_error: false, structured_content: None }
    }

    pub fn error(t: impl Into<String>) -> Self {
        Self { is_error: true, ..Self::text(t) }
    }

    fn to_json(&self) -> Value {
        let mut v = json!({ "content": self.content });
        if self.is_error {
            v["isError"] = json!(true);
        }
        if let Some(s) = &self.structured_content {
            v["structuredContent"] = s.clone();
        }
        v
    }
}

pub type ToolHandler = Arc<dyn Fn(Value) -> BoxFuture<ToolResult> + Send + Sync>;

/// `tool(name, description, inputSchema, handler, extras)`. `input_schema` is a JSON Schema object.
#[derive(Clone)]
pub struct SdkTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    /// Human-readable `title` in `tools/list`.
    pub title: Option<String>,
    pub annotations: Option<Value>,
    pub handler: ToolHandler,
}

impl SdkTool {
    pub fn new<F, Fut>(name: &str, description: &str, input_schema: Value, f: F) -> Self
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ToolResult> + Send + 'static,
    {
        Self { name: name.into(), description: description.into(), input_schema, title: None, annotations: None, handler: Arc::new(move |v| Box::pin(f(v))) }
    }
}

/// `createSdkMcpServer({name, version, tools})`.
pub struct SdkMcpServer {
    pub name: String,
    pub version: String,
    pub tools: Vec<SdkTool>,
}

impl SdkMcpServer {
    pub fn new(name: &str, version: &str, tools: Vec<SdkTool>) -> Arc<Self> {
        Arc::new(Self { name: name.into(), version: version.into(), tools })
    }

    /// Handle one JSON-RPC message; `None` for notifications.
    pub async fn handle(&self, msg: &Value) -> Option<Value> {
        let id = msg.get("id").cloned().filter(|v| !v.is_null())?;
        let method = msg["method"].as_str().unwrap_or_default();
        let result: Result<Value, (i64, String)> = match method {
            "initialize" => Ok(json!({
                "protocolVersion": msg["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": {"tools": {"listChanged": true}},
                "serverInfo": {"name": self.name, "version": self.version},
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": self.tools.iter().map(|t| {
                let mut o = json!({"name": t.name, "description": t.description, "inputSchema": t.input_schema});
                if let Some(ti) = &t.title { o["title"] = json!(ti); }
                if let Some(a) = &t.annotations { o["annotations"] = a.clone(); }
                o
            }).collect::<Vec<_>>()})),
            "tools/call" => {
                let name = msg["params"]["name"].as_str().unwrap_or_default();
                match self.tools.iter().find(|t| t.name == name) {
                    Some(t) => Ok((t.handler)(msg["params"]["arguments"].clone()).await.to_json()),
                    None => Err((-32602, format!("Tool {name} not found"))),
                }
            }
            "resources/list" => Ok(json!({"resources": []})),
            "prompts/list" => Ok(json!({"prompts": []})),
            m => Err((-32601, format!("Method not found: {m}"))),
        };
        Some(match result {
            Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
            Err((code, message)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
        })
    }
}

/// `McpServerConfig`: external servers are passed through `--mcp-config`; SDK servers stay
/// in-process.
#[derive(Clone)]
pub enum McpServerConfig {
    /// `{type?:'stdio', command, args, env}`
    Stdio { command: String, args: Vec<String>, env: Map<String, Value> },
    Sse { url: String, headers: Map<String, Value> },
    Http { url: String, headers: Map<String, Value> },
    /// Any other JSON config, passed through verbatim.
    Raw(Value),
    Sdk(Arc<SdkMcpServer>),
}

impl McpServerConfig {
    pub(crate) fn external_json(&self) -> Option<Value> {
        Some(match self {
            Self::Stdio { command, args, env } => {
                let mut v = json!({"type": "stdio", "command": command, "args": args});
                if !env.is_empty() {
                    v["env"] = Value::Object(env.clone());
                }
                v
            }
            Self::Sse { url, headers } => with_headers(json!({"type": "sse", "url": url}), headers),
            Self::Http { url, headers } => with_headers(json!({"type": "http", "url": url}), headers),
            Self::Raw(v) => v.clone(),
            Self::Sdk(_) => return None,
        })
    }

    pub(crate) fn sdk_instance(&self) -> Option<Arc<SdkMcpServer>> {
        match self {
            Self::Sdk(s) => Some(s.clone()),
            _ => None,
        }
    }
}

fn with_headers(mut v: Value, h: &Map<String, Value>) -> Value {
    if !h.is_empty() {
        v["headers"] = Value::Object(h.clone());
    }
    v
}
