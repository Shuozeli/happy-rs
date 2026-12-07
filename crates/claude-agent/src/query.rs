//! `Query` / `ProcessTransport`: spawn claude, run the control protocol, stream messages.

use std::collections::{BTreeMap, HashMap};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};

use crate::hooks::{HookCallback, HookEvent};
use crate::mcp::{McpServerConfig, SdkMcpServer};
use crate::messages::SdkMessage;
use crate::options::{Options, OptionsError, PermissionMode, ToolPermissionRequest};
use crate::CancellationToken;

#[derive(Debug, Clone, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Options(#[from] OptionsError),
    #[error("Failed to spawn Claude Code process: {0}")]
    Spawn(String),
    #[error("{0}")]
    Control(String),
    #[error("Claude Code process exited with code {0}")]
    Exit(i32),
    #[error("Claude Code process terminated by signal")]
    Signal,
    #[error("Claude Code returned an error result: {0}")]
    ResultError(String),
    #[error("Query closed")]
    Closed,
}

/// `prompt`: a single message (ends input after the first result) or streaming input.
#[derive(Debug, Clone)]
pub enum Prompt {
    Text(String),
    /// Caller sends messages with [`Query::send_user`] / [`Query::send`] and ends with
    /// [`Query::end_input`].
    Streaming,
}

type Pending = Arc<Mutex<HashMap<String, oneshot::Sender<Result<Value, Error>>>>>;

struct Shared {
    stdin_tx: mpsc::UnboundedSender<Option<String>>,
    pending: Pending,
    next_id: AtomicU64,
    closed: AtomicBool,
    sdk_servers: Mutex<BTreeMap<String, Arc<SdkMcpServer>>>,
}

impl Shared {
    fn write(&self, v: &Value) -> Result<(), Error> {
        self.stdin_tx.send(Some(format!("{v}\n"))).map_err(|_| Error::Closed)
    }
}

/// Cloneable handle for input and control requests from other tasks (TS passes the Query
/// object around for `setPermissionMode` and the streaming-input iterable).
#[derive(Clone)]
pub struct QueryHandle {
    shared: Arc<Shared>,
}

impl QueryHandle {
    pub fn send_user(&self, content: impl Into<Value>) -> Result<(), Error> {
        self.send(json!({"type": "user", "message": {"role": "user", "content": content.into()}, "parent_tool_use_id": null}))
    }

    pub fn send(&self, msg: Value) -> Result<(), Error> {
        self.shared.write(&msg)
    }

    pub fn end_input(&self) {
        let _ = self.shared.stdin_tx.send(None);
    }

    pub async fn request(&self, request: Value) -> Result<Value, Error> {
        let id = format!("req_{}_{}", self.shared.next_id.fetch_add(1, Ordering::Relaxed), rand_suffix());
        let (tx, rx) = oneshot::channel();
        self.shared.pending.lock().unwrap().insert(id.clone(), tx);
        if let Err(e) = self.shared.write(&json!({"request_id": id, "type": "control_request", "request": request})) {
            self.shared.pending.lock().unwrap().remove(&id);
            return Err(e);
        }
        rx.await.map_err(|_| Error::Closed)?
    }

    pub async fn interrupt(&self) -> Result<(), Error> {
        self.request(json!({"subtype": "interrupt"})).await.map(drop)
    }

    pub async fn set_permission_mode(&self, mode: PermissionMode) -> Result<(), Error> {
        self.request(json!({"subtype": "set_permission_mode", "mode": mode.as_str()})).await.map(drop)
    }

    pub async fn set_model(&self, model: Option<&str>) -> Result<(), Error> {
        self.request(json!({"subtype": "set_model", "model": model})).await.map(drop)
    }
}

/// A running query.
pub struct Query {
    shared: Arc<Shared>,
    child: Child,
    rx: mpsc::Receiver<Value>,
    init: Value,
    exit_error: Arc<Mutex<Option<Error>>>,
    last_error_result: Option<String>,
    single_turn: bool,
    done: bool,
}

struct Callbacks {
    opts: Options,
    hooks: HashMap<String, HookCallback>,
}

/// TS `query({prompt, options})`: spawn, initialize, and (for a text prompt) send it.
pub async fn query(prompt: Prompt, options: Options) -> Result<Query, Error> {
    // Hook callback ids: hook_0, hook_1, ... in event/matcher/hook order.
    let mut next = 0;
    let mut hook_ids: BTreeMap<HookEvent, Vec<Vec<String>>> = BTreeMap::new();
    let mut hooks = HashMap::new();
    for (ev, matchers) in &options.hooks {
        let mut per = Vec::new();
        for m in matchers {
            let mut ids = Vec::new();
            for h in &m.hooks {
                let id = format!("hook_{next}");
                next += 1;
                hooks.insert(id.clone(), h.clone());
                ids.push(id);
            }
            per.push(ids);
        }
        hook_ids.insert(*ev, per);
    }
    let sdk = options.sdk_servers();
    let sdk_names: Vec<String> = sdk.iter().map(|(n, _)| n.clone()).collect();
    let plan = options.plan(&hook_ids, &sdk_names)?;

    let mut cmd = Command::new(&plan.program);
    cmd.args(&plan.args).env_clear().envs(&plan.env).stdin(Stdio::piped()).stdout(Stdio::piped()).kill_on_drop(true);
    let want_stderr = options.stderr.is_some() || plan.env.contains_key("DEBUG_CLAUDE_AGENT_SDK");
    cmd.stderr(if want_stderr { Stdio::piped() } else { Stdio::null() });
    if let Some(cwd) = &plan.cwd {
        cmd.current_dir(cwd);
    }
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Error::Spawn(format!("Claude Code executable not found at {}. Is options.pathToClaudeCodeExecutable set?", plan.program))
        } else {
            Error::Spawn(e.to_string())
        }
    })?;
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    if let (Some(mut err), Some(cb)) = (child.stderr.take(), options.stderr.clone()) {
        tokio::spawn(async move {
            let mut buf = vec![0; 8192];
            while let Ok(n) = err.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                cb(String::from_utf8_lossy(&buf[..n]).into_owned());
            }
        });
    }
    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<Option<String>>();
    tokio::spawn(async move {
        while let Some(Some(line)) = stdin_rx.recv().await {
            if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                break;
            }
        }
        // `None` or channel closed -> end of input (stdin dropped).
    });
    let shared = Arc::new(Shared { stdin_tx, pending: Default::default(), next_id: AtomicU64::new(0), closed: AtomicBool::new(false), sdk_servers: Mutex::new(sdk.into_iter().collect()) });
    let (msg_tx, msg_rx) = mpsc::channel(1024);
    let cbs = Arc::new(Callbacks { opts: options, hooks });
    tokio::spawn(read_loop(stdout, shared.clone(), cbs, msg_tx));

    let mut q = Query { shared, child, rx: msg_rx, init: Value::Null, exit_error: Default::default(), last_error_result: None, single_turn: false, done: false };
    q.init = q.request(plan.initialize).await?;
    if let Prompt::Text(t) = prompt {
        q.single_turn = true;
        q.shared.write(&json!({"type": "user", "session_id": "", "message": {"role": "user", "content": [{"type": "text", "text": t}]}, "parent_tool_use_id": null}))?;
    }
    Ok(q)
}

impl Query {
    /// Next message. `None` once claude exited cleanly; a final `Err` reports a failed exit.
    pub async fn next(&mut self) -> Option<Result<SdkMessage, Error>> {
        self.next_raw().await.map(|r| r.map(SdkMessage::parse))
    }

    /// Next message as raw JSON.
    pub async fn next_raw(&mut self) -> Option<Result<Value, Error>> {
        if self.done {
            return None;
        }
        match self.rx.recv().await {
            Some(v) => {
                if v["type"] == "result" {
                    let is_err = v["is_error"].as_bool().unwrap_or(false);
                    self.last_error_result = is_err.then(|| {
                        if v["subtype"] == "success" {
                            v["result"].as_str().unwrap_or_default().to_owned()
                        } else {
                            v["errors"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; ")).unwrap_or_default()
                        }
                    });
                    if self.single_turn {
                        self.end_input();
                    }
                }
                Some(Ok(v))
            }
            None => {
                self.done = true;
                let status = self.child.wait().await.ok();
                let err = match status {
                    Some(s) if s.success() => None,
                    Some(s) => Some(match (s.code(), &self.last_error_result) {
                        (_, Some(text)) => Error::ResultError(text.clone()),
                        (Some(c), None) => Error::Exit(c),
                        (None, None) => Error::Signal,
                    }),
                    None => None,
                };
                if self.shared.closed.load(Ordering::SeqCst) {
                    return None;
                }
                *self.exit_error.lock().unwrap() = err.clone();
                err.map(Err)
            }
        }
    }

    /// The `initialize` response (`SDKControlInitializeResponse`).
    pub fn initialization_result(&self) -> &Value {
        &self.init
    }
    pub fn supported_commands(&self) -> &Value {
        &self.init["commands"]
    }
    pub fn supported_models(&self) -> &Value {
        &self.init["models"]
    }
    pub fn supported_agents(&self) -> &Value {
        &self.init["agents"]
    }
    pub fn account_info(&self) -> &Value {
        &self.init["account"]
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    /// Cloneable input/control handle.
    pub fn handle(&self) -> QueryHandle {
        QueryHandle { shared: self.shared.clone() }
    }

    // ----- input -----

    /// Send a user turn (`content`: string or content blocks).
    pub fn send_user(&self, content: impl Into<Value>) -> Result<(), Error> {
        self.send(json!({"type": "user", "message": {"role": "user", "content": content.into()}, "parent_tool_use_id": null}))
    }

    /// Send a raw `SDKUserMessage`.
    pub fn send(&self, msg: Value) -> Result<(), Error> {
        self.shared.write(&msg)
    }

    /// End input (close stdin); claude finishes and exits.
    pub fn end_input(&self) {
        let _ = self.shared.stdin_tx.send(None);
    }

    // ----- control requests -----

    /// Send any control request; resolves with the `response` payload.
    pub async fn request(&self, request: Value) -> Result<Value, Error> {
        self.handle().request(request).await
    }

    async fn req(&self, v: Value) -> Result<Value, Error> {
        self.request(strip_nulls(v)).await
    }

    pub async fn interrupt(&self) -> Result<(), Error> {
        self.req(json!({"subtype": "interrupt"})).await.map(drop)
    }
    pub async fn set_permission_mode(&self, mode: PermissionMode) -> Result<(), Error> {
        self.req(json!({"subtype": "set_permission_mode", "mode": mode.as_str()})).await.map(drop)
    }
    /// `None` resets to the default model.
    pub async fn set_model(&self, model: Option<&str>) -> Result<(), Error> {
        self.request(json!({"subtype": "set_model", "model": model})).await.map(drop)
    }
    pub async fn set_max_thinking_tokens(&self, n: Option<u64>) -> Result<(), Error> {
        self.request(json!({"subtype": "set_max_thinking_tokens", "max_thinking_tokens": n})).await.map(drop)
    }
    pub async fn apply_flag_settings(&self, settings: Value) -> Result<(), Error> {
        self.req(json!({"subtype": "apply_flag_settings", "settings": settings})).await.map(drop)
    }
    pub async fn get_settings(&self) -> Result<Value, Error> {
        self.req(json!({"subtype": "get_settings"})).await
    }
    pub async fn mcp_server_status(&self) -> Result<Value, Error> {
        Ok(self.req(json!({"subtype": "mcp_status"})).await?["mcpServers"].take())
    }
    pub async fn get_context_usage(&self) -> Result<Value, Error> {
        self.req(json!({"subtype": "get_context_usage"})).await
    }
    /// `readFile` (TS swallows errors -> `None`).
    pub async fn read_file(&self, path: &str, max_bytes: Option<u64>, encoding: Option<&str>) -> Option<Value> {
        self.req(json!({"subtype": "read_file", "path": path, "max_bytes": max_bytes, "encoding": encoding})).await.ok()
    }
    pub async fn reload_plugins(&self) -> Result<Value, Error> {
        self.req(json!({"subtype": "reload_plugins"})).await
    }
    pub async fn reload_skills(&self) -> Result<Value, Error> {
        self.req(json!({"subtype": "reload_skills"})).await
    }
    pub async fn rewind_files(&self, user_message_id: &str, dry_run: Option<bool>) -> Result<Value, Error> {
        self.req(json!({"subtype": "rewind_files", "user_message_id": user_message_id, "dry_run": dry_run})).await
    }
    pub async fn cancel_async_message(&self, message_uuid: &str) -> Result<bool, Error> {
        Ok(self.req(json!({"subtype": "cancel_async_message", "message_uuid": message_uuid})).await?["cancelled"].as_bool().unwrap_or(false))
    }
    pub async fn seed_read_state(&self, path: &str, mtime: f64) -> Result<(), Error> {
        self.req(json!({"subtype": "seed_read_state", "path": path, "mtime": mtime})).await.map(drop)
    }
    pub async fn enable_remote_control(&self, enabled: bool, name: Option<&str>) -> Result<Value, Error> {
        self.req(json!({"subtype": "remote_control", "enabled": enabled, "name": name})).await
    }
    pub async fn submit_feedback(&self, description: &str, surface: Option<&str>) -> Result<Value, Error> {
        self.req(json!({"subtype": "submit_feedback", "description": description, "surface": surface})).await
    }
    pub async fn generate_session_title(&self, description: &str, persist: Option<bool>) -> Result<Value, Error> {
        self.req(json!({"subtype": "generate_session_title", "description": description, "persist": persist})).await
    }
    pub async fn message_rated(&self, message_uuid: &str, sentiment: &str, surface: Option<&str>, cleared: bool) -> Result<(), Error> {
        self.req(json!({"subtype": "message_rated", "messageUuid": message_uuid, "sentiment": sentiment, "surface": surface, "cleared": cleared})).await.map(drop)
    }
    pub async fn reconnect_mcp_server(&self, name: &str) -> Result<(), Error> {
        self.req(json!({"subtype": "mcp_reconnect", "serverName": name})).await.map(drop)
    }
    pub async fn toggle_mcp_server(&self, name: &str, enabled: bool) -> Result<(), Error> {
        self.req(json!({"subtype": "mcp_toggle", "serverName": name, "enabled": enabled})).await.map(drop)
    }
    pub async fn enable_channel(&self, name: &str) -> Result<(), Error> {
        self.req(json!({"subtype": "channel_enable", "serverName": name})).await.map(drop)
    }
    pub async fn mcp_authenticate(&self, name: &str, redirect_uri: Option<&str>) -> Result<Value, Error> {
        self.req(json!({"subtype": "mcp_authenticate", "serverName": name, "redirectUri": redirect_uri})).await
    }
    pub async fn mcp_clear_auth(&self, name: &str) -> Result<Value, Error> {
        self.req(json!({"subtype": "mcp_clear_auth", "serverName": name})).await
    }
    pub async fn mcp_submit_oauth_callback_url(&self, name: &str, url: &str) -> Result<Value, Error> {
        self.req(json!({"subtype": "mcp_oauth_callback_url", "serverName": name, "callbackUrl": url})).await
    }
    pub async fn claude_authenticate(&self, login_with_claude_ai: bool) -> Result<Value, Error> {
        self.req(json!({"subtype": "claude_authenticate", "loginWithClaudeAi": login_with_claude_ai})).await
    }
    pub async fn claude_oauth_callback(&self, code: &str, state: &str) -> Result<Value, Error> {
        self.req(json!({"subtype": "claude_oauth_callback", "authorizationCode": code, "state": state})).await
    }
    pub async fn claude_oauth_wait_for_completion(&self) -> Result<Value, Error> {
        self.req(json!({"subtype": "claude_oauth_wait_for_completion"})).await
    }
    pub async fn stop_task(&self, task_id: &str) -> Result<(), Error> {
        self.req(json!({"subtype": "stop_task", "task_id": task_id})).await.map(drop)
    }
    /// `backgroundTasks(toolUseId?)` -> backgrounded (default true).
    pub async fn background_tasks(&self, tool_use_id: Option<&str>) -> Result<bool, Error> {
        Ok(self.req(json!({"subtype": "background_tasks", "tool_use_id": tool_use_id})).await?["backgrounded"].as_bool().unwrap_or(true))
    }
    pub async fn launch_ultrareview(&self, args: Value, confirm: bool) -> Result<Value, Error> {
        self.req(json!({"subtype": "ultrareview_launch", "args": args, "confirm": confirm})).await
    }

    /// `setMcpServers(servers)`: SDK servers stay in-process (announced as `{type:'sdk', name}`).
    pub async fn set_mcp_servers(&self, servers: BTreeMap<String, McpServerConfig>) -> Result<Value, Error> {
        let mut wire = Map::new();
        let mut sdk = BTreeMap::new();
        for (name, cfg) in servers {
            match cfg {
                McpServerConfig::Sdk(s) => {
                    wire.insert(name.clone(), json!({"type": "sdk", "name": name}));
                    sdk.insert(name, s);
                }
                other => {
                    if let Some(j) = other_json(&other) {
                        wire.insert(name, j);
                    }
                }
            }
        }
        *self.shared.sdk_servers.lock().unwrap() = sdk;
        self.req(json!({"subtype": "mcp_set_servers", "servers": wire})).await
    }

    /// `close()`: end input, then SIGTERM, then SIGKILL after 5s.
    pub async fn close(&mut self) {
        self.shared.closed.store(true, Ordering::SeqCst);
        self.end_input();
        if tokio::time::timeout(Duration::from_millis(2000), self.child.wait()).await.is_ok() {
            return;
        }
        if let Some(pid) = self.child.id() {
            let _ = std::process::Command::new("kill").arg("-TERM").arg(pid.to_string()).status();
        }
        if tokio::time::timeout(Duration::from_secs(5), self.child.wait()).await.is_err() {
            let _ = self.child.kill().await;
        }
    }

    pub async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.child.wait().await
    }
}

fn other_json(c: &McpServerConfig) -> Option<Value> {
    match c {
        McpServerConfig::Sdk(_) => None,
        c => {
            let mut m = BTreeMap::new();
            m.insert("x".to_owned(), c.clone());
            let o = Options { mcp_servers: m, ..Default::default() };
            let plan = o.plan(&BTreeMap::new(), &[]).ok()?;
            let i = plan.args.iter().position(|a| a == "--mcp-config")?;
            let v: Value = serde_json::from_str(&plan.args[i + 1]).ok()?;
            Some(v["mcpServers"]["x"].clone())
        }
    }
}

fn strip_nulls(v: Value) -> Value {
    match v {
        Value::Object(o) => Value::Object(o.into_iter().filter(|(_, v)| !v.is_null()).collect()),
        v => v,
    }
}

fn rand_suffix() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64);
    format!("{:x}", h.finish() & 0xffff_ffff)
}

async fn read_loop(stdout: tokio::process::ChildStdout, shared: Arc<Shared>, cbs: Arc<Callbacks>, msg_tx: mpsc::Sender<Value>) {
    let cancels: Arc<Mutex<HashMap<String, CancellationToken>>> = Default::default();
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        match v.get("type").and_then(Value::as_str) {
            Some("control_response") => {
                let resp = &v["response"];
                let Some(id) = resp.get("request_id").and_then(Value::as_str) else { continue };
                let Some(tx) = shared.pending.lock().unwrap().remove(id) else { continue };
                let r = if resp["subtype"] == "success" {
                    Ok(resp.get("response").cloned().unwrap_or(Value::Null))
                } else {
                    Err(Error::Control(resp["error"].as_str().unwrap_or("unknown error").to_owned()))
                };
                let _ = tx.send(r);
                // `pending_permission_requests` riding on a response are handled like new requests.
                if let Some(reqs) = resp.get("pending_permission_requests").and_then(Value::as_array) {
                    for r in reqs.clone() {
                        if r["request"]["subtype"] == "can_use_tool" {
                            spawn_control(r, shared.clone(), cbs.clone(), cancels.clone());
                        }
                    }
                }
            }
            Some("control_request") => spawn_control(v, shared.clone(), cbs.clone(), cancels.clone()),
            Some("control_cancel_request") => {
                if let Some(t) = v["request_id"].as_str().and_then(|id| cancels.lock().unwrap().remove(id)) {
                    t.cancel();
                }
            }
            Some("keep_alive") | Some("transcript_mirror") => {}
            _ => {
                let _ = msg_tx.send(v).await;
            }
        }
    }
    for (_, tx) in shared.pending.lock().unwrap().drain() {
        let _ = tx.send(Err(Error::Closed));
    }
}

fn spawn_control(v: Value, shared: Arc<Shared>, cbs: Arc<Callbacks>, cancels: Arc<Mutex<HashMap<String, CancellationToken>>>) {
    let Some(id) = v["request_id"].as_str().map(str::to_owned) else { return };
    let token = CancellationToken::new();
    cancels.lock().unwrap().insert(id.clone(), token.clone());
    tokio::spawn(async move {
        let result = handle_control(&cbs, &shared, v["request"].clone(), token).await;
        cancels.lock().unwrap().remove(&id);
        if shared.closed.load(Ordering::SeqCst) {
            return;
        }
        let response = match result {
            Ok(r) => json!({"subtype": "success", "request_id": id, "response": r}),
            Err(e) => json!({"subtype": "error", "request_id": id, "error": e}),
        };
        let _ = shared.write(&json!({"type": "control_response", "response": response}));
    });
}

async fn handle_control(cbs: &Callbacks, shared: &Shared, req: Value, token: CancellationToken) -> Result<Value, String> {
    let s = |k: &str| req.get(k).and_then(Value::as_str).map(str::to_owned);
    match req["subtype"].as_str().unwrap_or_default() {
        "can_use_tool" => {
            let f = cbs.opts.can_use_tool.as_ref().ok_or("canUseTool callback is not provided.")?;
            let input = req.get("input").cloned().unwrap_or(Value::Null);
            let r = ToolPermissionRequest {
                tool_name: s("tool_name").unwrap_or_default(),
                input: input.clone(),
                tool_use_id: s("tool_use_id"),
                agent_id: s("agent_id"),
                suggestions: req.get("permission_suggestions").cloned(),
                blocked_path: s("blocked_path"),
                decision_reason: s("decision_reason"),
                title: s("title"),
                display_name: s("display_name"),
                description: s("description"),
                raw: req.clone(),
            };
            let tool_use_id = r.tool_use_id.clone();
            Ok(f(r, token).await?.to_json(tool_use_id.as_deref(), &input))
        }
        "hook_callback" => {
            let id = s("callback_id").unwrap_or_default();
            let h = cbs.hooks.get(&id).ok_or_else(|| format!("No hook callback found for ID: {id}"))?;
            Ok(h(req.get("input").cloned().unwrap_or(Value::Null), s("tool_use_id"), token).await)
        }
        "mcp_message" => {
            let name = s("server_name").unwrap_or_default();
            let server = shared.sdk_servers.lock().unwrap().get(&name).cloned().ok_or_else(|| format!("SDK MCP server not found: {name}"))?;
            let msg = &req["message"];
            match server.handle(msg).await {
                Some(resp) => Ok(json!({"mcp_response": resp})),
                None => Ok(json!({"mcp_response": {"jsonrpc": "2.0", "result": {}, "id": 0}})),
            }
        }
        "elicitation" => match &cbs.opts.on_elicitation {
            Some(f) => Ok(f(
                json!({
                    "serverName": req["mcp_server_name"], "message": req["message"], "mode": req["mode"], "url": req["url"],
                    "elicitationId": req["elicitation_id"], "requestedSchema": req["requested_schema"], "title": req["title"],
                    "displayName": req["display_name"], "description": req["description"],
                }),
                token,
            )
            .await),
            None => Ok(json!({"action": "decline"})),
        },
        "request_user_dialog" => match &cbs.opts.on_user_dialog {
            Some(f) => Ok(f(json!({"dialogKind": req["dialog_kind"], "payload": req["payload"], "toolUseID": req["tool_use_id"]}), token).await),
            None => Ok(json!({"behavior": "cancelled"})),
        },
        "oauth_token_refresh" => {
            let f = cbs.opts.get_oauth_token.as_ref().ok_or("getOAuthToken callback is not provided.")?;
            Ok(json!({"accessToken": f(token).await}))
        }
        "host_auth_token_refresh" => {
            let f = cbs.opts.get_host_auth_token.as_ref().ok_or("getHostAuthToken callback is not provided.")?;
            Ok(json!({"authToken": f(token).await}))
        }
        other => Err(format!("Unsupported control request subtype: {other}")),
    }
}
