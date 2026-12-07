//! `agent/acp/AcpBackend.ts`: spawns an ACP agent process and drives it over ACP (initialize,
//! session/new, prompts, permissions, cancel, mode/model/config options), translating
//! `session/update` notifications into [`AgentMessage`]s for listeners.
//!
//! Listener callbacks run synchronously and in emission order (like the TS `emit`), on whatever
//! task produced the message. They must not call back into the backend synchronously.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt};
use tokio::sync::{oneshot, watch};

use agent_client_protocol::{AGENT_METHOD_NAMES as AGENT, CLIENT_METHOD_NAMES as CLIENT};

use crate::handlers::{self, HandlerCtx, ToolTracking};
use crate::jsonrpc::{AcpError, BoxFuture, Connection, IncomingHandler, RpcError};
use crate::message::{AgentMessage, AgentStatus, McpServerConfig};
use crate::schema;
use crate::transport::{DefaultTransport, StderrContext, ToolNameContext, TransportHandler};

/// `RETRY_CONFIG`.
pub const RETRY_MAX_ATTEMPTS: u32 = 3;
pub const RETRY_BASE_DELAY_MS: u64 = 1000;
pub const RETRY_MAX_DELAY_MS: u64 = 5000;

/// A permission decision (`PermissionResult.decision`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionDecision {
    Approved,
    ApprovedForSession,
    Denied,
    Abort,
}

impl PermissionDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::ApprovedForSession => "approved_for_session",
            Self::Denied => "denied",
            Self::Abort => "abort",
        }
    }
}

/// `AcpPermissionHandler`. `Err` = the promise rejected (e.g. "Session reset").
pub trait AcpPermissionHandler: Send + Sync {
    fn handle_tool_call(
        &self,
        tool_call_id: String,
        tool_name: String,
        input: Value,
    ) -> BoxFuture<Result<PermissionDecision, String>>;
}

/// An MCP server offered to the agent in `session/new`.
#[derive(Debug, Clone, PartialEq)]
pub enum McpServerSpec {
    /// What happy-cli sends: a stdio server (`{name, command, args, env:[{name,value}]}`).
    Stdio {
        name: String,
        config: McpServerConfig,
    },
    /// Streamable-HTTP server when the agent advertises `mcpCapabilities.http`, otherwise the
    /// stdio fallback (if any).
    PreferHttp {
        name: String,
        url: String,
        fallback: Option<McpServerConfig>,
    },
}

pub type ChangeTitleDetector = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// `AcpBackendOptions`.
#[derive(Clone)]
pub struct AcpBackendOptions {
    pub agent_name: String,
    pub cwd: PathBuf,
    pub command: String,
    pub args: Vec<String>,
    /// Added on top of the inherited environment.
    pub env: Vec<(String, String)>,
    pub mcp_servers: Vec<McpServerSpec>,
    pub permission_handler: Option<Arc<dyn AcpPermissionHandler>>,
    pub transport: Arc<dyn TransportHandler>,
    pub has_change_title_instruction: Option<ChangeTitleDetector>,
    pub verbose: bool,
    /// `clientInfo.version` (happy-cli `package.json` version).
    pub client_version: String,
}

impl AcpBackendOptions {
    pub fn new(
        agent_name: impl Into<String>,
        cwd: impl Into<PathBuf>,
        command: impl Into<String>,
        args: Vec<String>,
    ) -> Self {
        let agent_name = agent_name.into();
        Self {
            transport: Arc::new(DefaultTransport::new(agent_name.clone())),
            agent_name,
            cwd: cwd.into(),
            command: command.into(),
            args,
            env: vec![],
            mcp_servers: vec![],
            permission_handler: None,
            has_change_title_instruction: None,
            verbose: false,
            client_version: "0.0.0".into(),
        }
    }
}

pub type Listener = Arc<dyn Fn(&AgentMessage) + Send + Sync>;

#[derive(Default)]
struct State {
    disposed: bool,
    conn: Option<Connection>,
    pid: Option<u32>,
    exited: Option<watch::Receiver<bool>>,
    acp_session_id: Option<String>,
    tools: ToolTracking,
    tool_timers: HashMap<String, (u64, tokio::task::JoinHandle<()>)>,
    idle_timer: Option<(u64, tokio::task::JoinHandle<()>)>,
    tool_call_count_since_prompt: u64,
    recent_prompt_had_change_title: bool,
    idle_resolver: Option<oneshot::Sender<()>>,
    waiting_for_response: bool,
    agent_capabilities: Value,
}

struct Inner {
    opts: AcpBackendOptions,
    /// Serializes "mutate state + run listeners" so emissions keep their causal order.
    serial: Mutex<()>,
    state: Mutex<State>,
    listeners: Mutex<Vec<(u64, Listener)>>,
    next_id: AtomicU64,
}

enum Effect {
    Emit(AgentMessage),
    ResolveIdle,
}

/// [`HandlerCtx`] over the locked state; timers are tokio tasks that re-enter via the weak ref.
struct Ctx<'a> {
    inner: &'a Arc<Inner>,
    st: &'a mut State,
    fx: Vec<Effect>,
}

impl HandlerCtx for Ctx<'_> {
    fn transport(&self) -> &dyn TransportHandler {
        self.inner.opts.transport.as_ref()
    }
    fn tools(&mut self) -> &mut ToolTracking {
        &mut self.st.tools
    }
    fn tool_call_count_since_prompt(&self) -> u64 {
        self.st.tool_call_count_since_prompt
    }
    fn emit(&mut self, msg: AgentMessage) {
        self.fx.push(Effect::Emit(msg));
    }
    fn emit_idle_status(&mut self) {
        self.fx
            .push(Effect::Emit(AgentMessage::status(AgentStatus::Idle)));
        self.fx.push(Effect::ResolveIdle);
    }
    fn clear_idle_timeout(&mut self) {
        if let Some((_, h)) = self.st.idle_timer.take() {
            h.abort();
        }
    }
    fn set_idle_timeout(&mut self, ms: u64) {
        let gen = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        let weak = Arc::downgrade(self.inner);
        let h = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            if let Some(inner) = weak.upgrade() {
                inner.with_ctx(|ctx| {
                    if ctx.st.idle_timer.as_ref().map(|t| t.0) == Some(gen) {
                        ctx.st.idle_timer = None;
                        handlers::idle_timeout_fired(ctx);
                    }
                });
            }
        });
        if let Some((_, old)) = self.st.idle_timer.replace((gen, h)) {
            // TS overwrites the handle without clearing it; callers always clear first.
            drop(old);
        }
    }
    fn set_tool_call_timeout(&mut self, id: &str, ms: u64) {
        let gen = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        let weak = Arc::downgrade(self.inner);
        let tid = id.to_owned();
        let h = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            if let Some(inner) = weak.upgrade() {
                inner.with_ctx(|ctx| {
                    if ctx.st.tool_timers.get(&tid).map(|t| t.0) == Some(gen) {
                        ctx.st.tool_timers.remove(&tid);
                        handlers::tool_call_timeout_fired(ctx, &tid);
                    }
                });
            }
        });
        self.st.tool_timers.insert(id.to_owned(), (gen, h));
    }
    fn clear_tool_call_timeout(&mut self, id: &str) {
        if let Some((_, h)) = self.st.tool_timers.remove(id) {
            h.abort();
        }
    }
    fn now_ms(&self) -> i64 {
        happy_protocol::session::now_ms()
    }
}

impl Inner {
    fn with_ctx<R>(self: &Arc<Self>, f: impl FnOnce(&mut Ctx<'_>) -> R) -> R {
        let _serial = self.serial.lock().unwrap();
        let (r, fx) = {
            let mut st = self.state.lock().unwrap();
            let mut ctx = Ctx {
                inner: self,
                st: &mut st,
                fx: Vec::new(),
            };
            let r = f(&mut ctx);
            (r, std::mem::take(&mut ctx.fx))
        };
        for e in fx {
            match e {
                Effect::Emit(m) => self.dispatch(&m),
                Effect::ResolveIdle => {
                    let mut st = self.state.lock().unwrap();
                    if let Some(tx) = st.idle_resolver.take() {
                        crate::debug!("[AcpBackend] Resolving idle waiter");
                        st.waiting_for_response = false;
                        let _ = tx.send(());
                    }
                }
            }
        }
        r
    }

    fn dispatch(&self, msg: &AgentMessage) {
        if self.state.lock().unwrap().disposed {
            return;
        }
        let ls: Vec<Listener> = self
            .listeners
            .lock()
            .unwrap()
            .iter()
            .map(|(_, l)| l.clone())
            .collect();
        for l in ls {
            l(msg);
        }
    }

    fn emit(self: &Arc<Self>, msg: AgentMessage) {
        self.with_ctx(|ctx| ctx.emit(msg));
    }

    fn emit_idle_status(self: &Arc<Self>) {
        self.with_ctx(|ctx| ctx.emit_idle_status());
    }

    fn handle_session_update(self: &Arc<Self>, update: &Value) {
        crate::debug!(
            "[AcpBackend] sessionUpdate: {} {}",
            update["sessionUpdate"].as_str().unwrap_or("undefined"),
            update
        );
        if self.opts.verbose {
            log_acp_backend_muted(&format!(
                "Incoming raw session update from {}: {}",
                self.opts.agent_name, update
            ));
        }
        self.with_ctx(|ctx| {
            if let Some(c) = handlers::dispatch_session_update(update, ctx) {
                ctx.st.tool_call_count_since_prompt = c;
            }
        });
    }

    /// `Client.requestPermission`.
    async fn request_permission(self: Arc<Self>, params: Value) -> Value {
        let tool_call = params.get("toolCall").filter(|v| v.is_object());
        let truthy = |v: Option<&Value>| session_mappers::js::truthy(v);
        let pick = |vals: [Option<&Value>; 3], fallback: &str| -> String {
            vals.into_iter()
                .find(|v| truthy(*v))
                .flatten()
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| v.to_string())
                })
                .unwrap_or_else(|| fallback.to_owned())
        };
        let initial_name = pick(
            [
                tool_call.and_then(|t| t.get("kind")),
                tool_call.and_then(|t| t.get("toolName")),
                params.get("kind"),
            ],
            "Unknown tool",
        );
        let tool_call_id = tool_call
            .and_then(|t| t.get("id"))
            .filter(|v| truthy(Some(v)))
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| v.to_string())
            })
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let permission_id = tool_call_id.clone();
        let src = tool_call.unwrap_or(&params);
        let input = ["input", "arguments", "content"]
            .iter()
            .map(|k| src.get(*k))
            .find(|v| truthy(*v))
            .flatten()
            .cloned()
            .unwrap_or_else(|| json!({}));
        let ctx = {
            let st = self.state.lock().unwrap();
            ToolNameContext {
                recent_prompt_had_change_title: st.recent_prompt_had_change_title,
                tool_call_count_since_prompt: st.tool_call_count_since_prompt,
            }
        };
        let tool_name =
            self.opts
                .transport
                .determine_tool_name(&initial_name, &tool_call_id, &input, ctx);
        if tool_name != initial_name {
            crate::debug!(
                "[AcpBackend] Detected tool name: {tool_name} from toolCallId: {tool_call_id}"
            );
        }
        self.state.lock().unwrap().tool_call_count_since_prompt += 1;
        let options: Vec<Value> = params
            .get("options")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        crate::debug!("[AcpBackend] Permission request: tool={tool_name}, toolCallId={tool_call_id}, input={input}");
        let mut payload = params.as_object().cloned().unwrap_or_default();
        payload.insert("permissionId".into(), json!(permission_id));
        payload.insert("toolCallId".into(), json!(tool_call_id));
        payload.insert("toolName".into(), json!(tool_name));
        payload.insert("input".into(), input.clone());
        let mapped: Vec<Value> = options
            .iter()
            .map(|o| {
                let mut m = Map::new();
                for (to, from) in [("id", "optionId"), ("name", "name"), ("kind", "kind")] {
                    if let Some(v) = o.get(from) {
                        m.insert(to.into(), v.clone());
                    }
                }
                Value::Object(m)
            })
            .collect();
        payload.insert("options".into(), Value::Array(mapped));
        self.emit(AgentMessage::PermissionRequest {
            id: permission_id.clone(),
            reason: tool_name.clone(),
            payload: Value::Object(payload),
        });

        let opt_id = |o: &Value| {
            o.get("optionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let name_has = |o: &Value, w: &str| {
            o.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.to_lowercase().contains(w))
        };
        let find = |id: &str, w: &str| {
            options
                .iter()
                .find(|o| o.get("optionId").and_then(Value::as_str) == Some(id) || name_has(o, w))
        };
        let selected = |id: String| json!({"outcome": {"outcome": "selected", "optionId": id}});

        let Some(handler) = self.opts.permission_handler.clone() else {
            let once = find("proceed_once", "once");
            let id = once
                .and_then(opt_id)
                .or_else(|| options.first().and_then(opt_id))
                .unwrap_or_else(|| "proceed_once".into());
            return selected(id);
        };
        match handler
            .handle_tool_call(tool_call_id.clone(), tool_name.clone(), input)
            .await
        {
            Ok(decision) => {
                let mut option_id = "cancel".to_owned();
                if matches!(
                    decision,
                    PermissionDecision::Approved | PermissionDecision::ApprovedForSession
                ) {
                    let once = find("proceed_once", "once");
                    let always = find("proceed_always", "always");
                    if let (PermissionDecision::ApprovedForSession, Some(a)) = (decision, always) {
                        option_id = opt_id(a).unwrap_or_else(|| "proceed_always".into());
                    } else if let Some(o) = once {
                        option_id = opt_id(o).unwrap_or_else(|| "proceed_once".into());
                    } else if let Some(first) = options.first() {
                        option_id = opt_id(first).unwrap_or_else(|| "proceed_once".into());
                    }
                    self.emit(AgentMessage::ToolResult {
                        tool_name,
                        result: Some(json!({"status": "approved", "decision": decision.as_str()})),
                        call_id: permission_id,
                    });
                } else {
                    if let Some(c) = find("cancel", "cancel") {
                        option_id = opt_id(c).unwrap_or_else(|| "cancel".into());
                    }
                    self.emit(AgentMessage::ToolResult {
                        tool_name,
                        result: Some(json!({"status": "denied", "decision": decision.as_str()})),
                        call_id: permission_id,
                    });
                }
                selected(option_id)
            }
            Err(e) => {
                crate::debug!("[AcpBackend] Error in permission handler: {e}");
                selected("cancel".into())
            }
        }
    }
}

/// The client half of the connection (`Client` implementation).
struct ClientHandler {
    inner: Weak<Inner>,
}

impl IncomingHandler for ClientHandler {
    fn on_notification(&self, method: &str, params: Value) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        if method != CLIENT.session_update {
            crate::debug!("[AcpBackend] Error handling notification {method}: Method not found");
            return;
        }
        match schema::parse("SessionNotification", &params) {
            Ok(n) => inner.handle_session_update(&n["update"]),
            Err(e) => crate::debug!(
                "[AcpBackend] Error handling notification session/update: invalid params: {e}"
            ),
        }
    }

    fn on_request(&self, method: &str, params: Value) -> BoxFuture<Result<Value, RpcError>> {
        let inner = self.inner.clone();
        let method = method.to_owned();
        Box::pin(async move {
            let def = match method.as_str() {
                m if m == CLIENT.session_request_permission => "RequestPermissionRequest",
                m if m == CLIENT.fs_write_text_file => "WriteTextFileRequest",
                m if m == CLIENT.fs_read_text_file => "ReadTextFileRequest",
                m if m == CLIENT.terminal_create => "CreateTerminalRequest",
                m if m == CLIENT.terminal_output => "TerminalOutputRequest",
                m if m == CLIENT.terminal_release => "ReleaseTerminalRequest",
                m if m == CLIENT.terminal_wait_for_exit => "WaitForTerminalExitRequest",
                m if m == CLIENT.terminal_kill => "KillTerminalCommandRequest",
                _ => return Err(RpcError::method_not_found(&method)),
            };
            let validated = schema::parse(def, &params).map_err(RpcError::invalid_params)?;
            match method.as_str() {
                m if m == CLIENT.session_request_permission => {
                    let Some(inner) = inner.upgrade() else {
                        return Ok(
                            json!({"outcome": {"outcome": "selected", "optionId": "cancel"}}),
                        );
                    };
                    Ok(inner.request_permission(validated).await)
                }
                // The client does not implement fs/terminal (capabilities are off): `client.x?.()`.
                m if m == CLIENT.terminal_release || m == CLIENT.terminal_kill => Ok(json!({})),
                _ => Ok(Value::Null),
            }
        })
    }
}

/// `StartSessionResult`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartSessionResult {
    pub session_id: String,
}

/// The ACP backend. Cheap to clone.
#[derive(Clone)]
pub struct AcpBackend {
    inner: Arc<Inner>,
}

/// Handle returned by [`AcpBackend::on_message`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListenerId(u64);

fn spawn_error_message(command: &str, e: &std::io::Error) -> (String, Option<String>) {
    let code = match e.kind() {
        std::io::ErrorKind::NotFound => Some("ENOENT"),
        std::io::ErrorKind::PermissionDenied => Some("EACCES"),
        _ => None,
    };
    match code {
        Some(c) => (format!("spawn {command} {c}"), Some(c.to_owned())),
        None => (format!("spawn {command}: {e}"), None),
    }
}

/// `summarizeSessionMetadataPayload`.
pub fn summarize_session_metadata_payload(payload: &Value) -> String {
    if !payload.is_object() {
        return "invalid payload".into();
    }
    let len = |v: &Value| v.as_array().map(Vec::len).unwrap_or(0);
    format!(
        "configOptions={} modes={} models={}",
        len(&payload["configOptions"]),
        len(&payload["modes"]["availableModes"]),
        len(&payload["models"]["availableModels"])
    )
}

fn use_color() -> bool {
    match std::env::var("FORCE_COLOR") {
        Ok(v) if v == "0" => false,
        Ok(_) => true,
        Err(_) => {
            std::io::IsTerminal::is_terminal(&std::io::stdout())
                || std::io::IsTerminal::is_terminal(&std::io::stderr())
        }
    }
}

/// `logAcpBackendMuted` (console output).
pub fn log_acp_backend_muted(message: &str) {
    let line = format!("[{}] {message}", chrono::Local::now().format("%H:%M"));
    if use_color() {
        println!("\u{1b}[90m{line}\u{1b}[0m");
    } else {
        println!("{line}");
    }
}

/// `errorDetail` computed by `sendPrompt` for the `status: error` message.
pub fn prompt_error_detail(e: &AcpError) -> String {
    match e {
        AcpError::Rpc { code, message, .. } => {
            let fallback = if message.is_empty() {
                "[object Object]".to_owned()
            } else {
                message.clone()
            };
            serde_json::to_string(&json!({"code": code, "message": fallback})).unwrap()
        }
        other => other.message(),
    }
}

impl AcpBackend {
    pub fn new(opts: AcpBackendOptions) -> Self {
        Self {
            inner: Arc::new(Inner {
                opts,
                serial: Mutex::new(()),
                state: Mutex::new(State::default()),
                listeners: Mutex::new(vec![]),
                next_id: AtomicU64::new(1),
            }),
        }
    }

    pub fn options(&self) -> &AcpBackendOptions {
        &self.inner.opts
    }

    pub fn on_message(&self, f: impl Fn(&AgentMessage) + Send + Sync + 'static) -> ListenerId {
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        self.inner.listeners.lock().unwrap().push((id, Arc::new(f)));
        ListenerId(id)
    }

    pub fn off_message(&self, id: ListenerId) {
        self.inner
            .listeners
            .lock()
            .unwrap()
            .retain(|(i, _)| *i != id.0);
    }

    /// The agent's `agentCapabilities` from the initialize response (`null` before).
    pub fn agent_capabilities(&self) -> Value {
        self.inner.state.lock().unwrap().agent_capabilities.clone()
    }

    pub fn acp_session_id(&self) -> Option<String> {
        self.inner.state.lock().unwrap().acp_session_id.clone()
    }

    /// `startSession(initialPrompt?)`.
    pub async fn start_session(
        &self,
        initial_prompt: Option<String>,
    ) -> Result<StartSessionResult, AcpError> {
        let inner = &self.inner;
        if inner.state.lock().unwrap().disposed {
            return Err(AcpError::msg("Backend has been disposed"));
        }
        let session_id = uuid::Uuid::new_v4().to_string();
        inner.emit(AgentMessage::status(AgentStatus::Starting));
        let mut status_error_emitted = false;
        let r = self.start_session_inner(&mut status_error_emitted).await;
        match r {
            Ok(()) => {
                if let Some(p) = initial_prompt {
                    let me = self.clone();
                    let sid = session_id.clone();
                    tokio::spawn(async move {
                        if let Err(e) = me.send_prompt(&sid, &p).await {
                            me.inner.emit(AgentMessage::status_detail(
                                AgentStatus::Error,
                                e.to_string(),
                            ));
                        }
                    });
                }
                Ok(StartSessionResult { session_id })
            }
            Err(e) => {
                crate::debug!("[AcpBackend] Error starting session: {e}");
                if !status_error_emitted {
                    // `error instanceof Error ? error.message : String(error)`.
                    let detail = if e.is_error_instance() {
                        e.message()
                    } else {
                        "[object Object]".into()
                    };
                    inner.emit(AgentMessage::status_detail(AgentStatus::Error, detail));
                }
                Err(e)
            }
        }
    }

    async fn start_session_inner(&self, status_error_emitted: &mut bool) -> Result<(), AcpError> {
        let inner = self.inner.clone();
        let o = &inner.opts;
        crate::debug!("[AcpBackend] Starting session");
        let mut cmd = tokio::process::Command::new(&o.command);
        cmd.args(&o.args)
            .current_dir(&o.cwd)
            .envs(o.env.iter().map(|(k, v)| (k, v)))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let (message, code) = spawn_error_message(&o.command, &e);
                crate::debug!("[AcpBackend] Process error: {message}");
                *status_error_emitted = true;
                inner.emit(AgentMessage::status_detail(
                    AgentStatus::Error,
                    message.clone(),
                ));
                return Err(AcpError::Error { message, code });
            }
        };
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(AcpError::msg("Failed to create stdio pipes"));
        };
        let pid = child.id();
        let (failure_tx, failure_rx) = watch::channel::<Option<AcpError>>(None);
        let (exited_tx, exited_rx) = watch::channel(false);
        {
            let mut st = inner.state.lock().unwrap();
            st.pid = pid;
            st.exited = Some(exited_rx.clone());
        }
        // Exit watcher (`process.on('exit')`).
        {
            let weak = Arc::downgrade(&inner);
            let failure_tx = failure_tx.clone();
            tokio::spawn(async move {
                let status = child.wait().await;
                let _ = exited_tx.send(true);
                let Some(inner) = weak.upgrade() else { return };
                let code = status.ok().and_then(|s| s.code());
                if let Some(code) = code.filter(|c| *c != 0) {
                    if !inner.state.lock().unwrap().disposed {
                        let msg = format!("Exit code: {code}");
                        failure_tx.send_if_modified(|f| {
                            if f.is_none() {
                                *f = Some(AcpError::msg(msg.clone()));
                                true
                            } else {
                                false
                            }
                        });
                        crate::debug!("[AcpBackend] Process exited with code {code}");
                        inner.emit(AgentMessage::status_detail(AgentStatus::Stopped, msg));
                    }
                }
            });
        }
        // stderr -> transport handler.
        {
            let weak = Arc::downgrade(&inner);
            let mut stderr = stderr;
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                loop {
                    let n = match stderr.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    let Some(inner) = weak.upgrade() else { break };
                    let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                    if text.trim().is_empty() {
                        continue;
                    }
                    let msg = {
                        let st = inner.state.lock().unwrap();
                        let t = &inner.opts.transport;
                        let has_inv = st
                            .tools
                            .active
                            .iter()
                            .any(|id| t.is_investigation_tool(id, None));
                        crate::debug!(
                            "[AcpBackend] Agent stderr{}: {}",
                            if has_inv {
                                " (during investigation)"
                            } else {
                                ""
                            },
                            text.trim()
                        );
                        t.handle_stderr(
                            &text,
                            &StderrContext {
                                active_tool_calls: &st.tools.active,
                                has_active_investigation: has_inv,
                            },
                        )
                        .message
                    };
                    if let Some(m) = msg {
                        inner.emit(m);
                    }
                }
            });
        }
        let (conn, mut sink) = Connection::new(
            stdin,
            Arc::new(ClientHandler {
                inner: Arc::downgrade(&inner),
            }),
        );
        inner.state.lock().unwrap().conn = Some(conn.clone());
        // stdout -> transport filter -> ndjson.
        {
            let transport = inner.opts.transport.clone();
            tokio::spawn(async move {
                let mut reader = tokio::io::BufReader::new(stdout);
                let mut raw = Vec::new();
                let mut filtered = 0usize;
                loop {
                    raw.clear();
                    match reader.read_until(b'\n', &mut raw).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    let complete = raw.last() == Some(&b'\n');
                    let text = String::from_utf8_lossy(if complete {
                        &raw[..raw.len() - 1]
                    } else {
                        &raw[..]
                    })
                    .into_owned();
                    if text.trim().is_empty() {
                        continue;
                    }
                    match transport.filter_stdout_line(&text) {
                        Some(l) => sink.line(&l),
                        None => filtered += 1,
                    }
                }
                if filtered > 0 {
                    crate::debug!(
                        "[AcpBackend] Filtered out {filtered} non-JSON lines from {} stdout",
                        transport.agent_name()
                    );
                }
                sink.finish();
            });
        }

        let init_timeout = o.transport.init_timeout_ms();
        let agent = o.transport.agent_name().to_owned();
        let init_request = json!({
            "protocolVersion": agent_client_protocol::ProtocolVersion::V1,
            "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}},
            "clientInfo": {"name": "happy-cli", "version": o.client_version},
        });
        crate::debug!("[AcpBackend] Initializing connection (timeout: {init_timeout}ms)...");
        let init = with_retry("Initialize", &failure_rx, || {
            let (conn, req, failure_rx, exited, agent) = (
                conn.clone(),
                init_request.clone(),
                failure_rx.clone(),
                exited_rx.clone(),
                agent.clone(),
            );
            async move {
                race_startup(
                    conn.request(AGENT.initialize, req),
                    failure_rx,
                    exited,
                    init_timeout,
                    format!("Initialize timeout after {init_timeout}ms - {agent} did not respond"),
                )
                .await
            }
        })
        .await?;
        crate::debug!("[AcpBackend] Initialize completed");
        if o.verbose {
            log_acp_backend_muted(&format!(
                "Incoming initialize response from {}: {}",
                o.agent_name,
                summarize_session_metadata_payload(&init)
            ));
        }
        let caps = init
            .get("agentCapabilities")
            .cloned()
            .unwrap_or(Value::Null);
        inner.state.lock().unwrap().agent_capabilities = caps.clone();
        let http_ok = caps["mcpCapabilities"]["http"] == true;
        let mcp_servers: Vec<Value> = o
            .mcp_servers
            .iter()
            .filter_map(|s| match s {
                McpServerSpec::Stdio { name, config } => Some(stdio_server_json(name, config)),
                McpServerSpec::PreferHttp { name, url, .. } if http_ok => Some(json!({"type": "http", "name": name, "url": url, "headers": []})),
                McpServerSpec::PreferHttp { name, fallback: Some(c), .. } => Some(stdio_server_json(name, c)),
                McpServerSpec::PreferHttp { name, .. } => {
                    crate::debug!("[AcpBackend] {agent} has no HTTP MCP support and no stdio bridge is configured; not offering MCP server {name}");
                    None
                }
            })
            .collect();
        let new_session = json!({"cwd": o.cwd.display().to_string(), "mcpServers": mcp_servers});
        crate::debug!("[AcpBackend] Creating new session...");
        let resp = with_retry("NewSession", &failure_rx, || {
            let (conn, req, failure_rx, exited, agent) = (
                conn.clone(),
                new_session.clone(),
                failure_rx.clone(),
                exited_rx.clone(),
                agent.clone(),
            );
            async move {
                race_startup(
                    conn.request(AGENT.session_new, req),
                    failure_rx,
                    exited,
                    init_timeout,
                    format!("New session timeout after {init_timeout}ms - {agent} did not respond"),
                )
                .await
            }
        })
        .await?;
        let sid = match &resp["sessionId"] {
            Value::String(s) => s.clone(),
            Value::Null => return Err(AcpError::msg("session/new returned no sessionId")),
            other => other.to_string(),
        };
        crate::debug!("[AcpBackend] Session created: {sid}");
        inner.state.lock().unwrap().acp_session_id = Some(sid);
        if o.verbose {
            log_acp_backend_muted(&format!(
                "Incoming newSession response from {}: {}",
                o.agent_name,
                summarize_session_metadata_payload(&resp)
            ));
        }
        // emitInitialSessionMetadata
        inner.with_ctx(|ctx| {
            if let Some(c @ Value::Array(_)) = resp.get("configOptions") {
                ctx.emit(AgentMessage::event(
                    "config_options_update",
                    json!({"configOptions": c}),
                ));
            }
            if session_mappers::js::truthy(resp.get("modes")) {
                ctx.emit(AgentMessage::event("modes_update", resp["modes"].clone()));
                let mut p = Map::new();
                if let Some(id) = resp["modes"].get("currentModeId") {
                    p.insert("currentModeId".into(), id.clone());
                }
                ctx.emit(AgentMessage::event("current_mode_update", Value::Object(p)));
            }
            if session_mappers::js::truthy(resp.get("models")) {
                ctx.emit(AgentMessage::event("models_update", resp["models"].clone()));
            }
        });
        inner.emit_idle_status();
        Ok(())
    }

    /// `sendPrompt(sessionId, prompt)`: resolves when the agent answers the `session/prompt`
    /// request (the turn may still be streaming; see [`Self::wait_for_response_complete`]).
    pub async fn send_prompt(&self, _session_id: &str, prompt: &str) -> Result<(), AcpError> {
        let inner = &self.inner;
        let has_title = inner
            .opts
            .has_change_title_instruction
            .as_ref()
            .is_some_and(|f| f(prompt));
        let (conn, sid) = {
            let mut st = inner.state.lock().unwrap();
            st.tool_call_count_since_prompt = 0;
            st.recent_prompt_had_change_title = has_title;
            if st.disposed {
                return Err(AcpError::msg("Backend has been disposed"));
            }
            match (st.conn.clone(), st.acp_session_id.clone()) {
                (Some(c), Some(s)) => (c, s),
                _ => return Err(AcpError::msg("Session not started")),
            }
        };
        inner.emit(AgentMessage::status(AgentStatus::Running));
        inner.state.lock().unwrap().waiting_for_response = true;
        crate::debug!(
            "[AcpBackend] Sending prompt (length: {})",
            session_mappers::js::utf16_len(prompt)
        );
        let req = json!({"sessionId": sid, "prompt": [{"type": "text", "text": prompt}]});
        match conn.request(AGENT.session_prompt, req).await {
            Ok(_) => {
                crate::debug!("[AcpBackend] Prompt request sent to ACP connection");
                Ok(())
            }
            Err(e) => {
                crate::debug!("[AcpBackend] Error sending prompt: {e}");
                inner.state.lock().unwrap().waiting_for_response = false;
                inner.emit(AgentMessage::status_detail(
                    AgentStatus::Error,
                    prompt_error_detail(&e),
                ));
                Err(e)
            }
        }
    }

    fn conn_and_session(&self) -> Option<(Connection, String)> {
        let st = self.inner.state.lock().unwrap();
        if st.disposed {
            return None;
        }
        Some((st.conn.clone()?, st.acp_session_id.clone()?))
    }

    /// `setSessionConfigOption(configId, value)`.
    pub async fn set_session_config_option(&self, config_id: &str, value: &str) -> bool {
        let Some((conn, sid)) = self.conn_and_session() else {
            return false;
        };
        match conn
            .request(
                AGENT.session_set_config_option,
                json!({"sessionId": sid, "configId": config_id, "value": value}),
            )
            .await
        {
            Ok(resp) => {
                if let Some(c @ Value::Array(_)) = resp.get("configOptions") {
                    self.inner.emit(AgentMessage::event(
                        "config_options_update",
                        json!({"configOptions": c}),
                    ));
                }
                true
            }
            Err(e) => {
                crate::debug!(
                    "[AcpBackend] Failed to set session config option: {config_id}={value} {e}"
                );
                false
            }
        }
    }

    /// `setSessionMode(modeId)`.
    pub async fn set_session_mode(&self, mode_id: &str) -> bool {
        let Some((conn, sid)) = self.conn_and_session() else {
            return false;
        };
        match conn
            .request(
                AGENT.session_set_mode,
                json!({"sessionId": sid, "modeId": mode_id}),
            )
            .await
        {
            Ok(_) => {
                self.inner.emit(AgentMessage::event(
                    "current_mode_update",
                    json!({"currentModeId": mode_id}),
                ));
                true
            }
            Err(e) => {
                crate::debug!("[AcpBackend] Failed to set session mode: {mode_id} {e}");
                false
            }
        }
    }

    /// `setSessionModel(modelId)` (unstable `session/set_model`).
    pub async fn set_session_model(&self, model_id: &str) -> bool {
        let Some((conn, sid)) = self.conn_and_session() else {
            return false;
        };
        match conn
            .request(
                AGENT.session_set_model,
                json!({"sessionId": sid, "modelId": model_id}),
            )
            .await
        {
            Ok(_) => true,
            Err(e) => {
                crate::debug!("[AcpBackend] Failed to set session model: {model_id} {e}");
                false
            }
        }
    }

    /// `waitForResponseComplete(timeoutMs)`.
    pub async fn wait_for_response_complete(&self, timeout_ms: u64) -> Result<(), AcpError> {
        let rx = {
            let mut st = self.inner.state.lock().unwrap();
            if !st.waiting_for_response {
                return Ok(());
            }
            let (tx, rx) = oneshot::channel();
            st.idle_resolver = Some(tx);
            rx
        };
        match tokio::time::timeout(Duration::from_millis(timeout_ms), rx).await {
            Ok(_) => Ok(()),
            Err(_) => {
                let mut st = self.inner.state.lock().unwrap();
                st.idle_resolver = None;
                st.waiting_for_response = false;
                Err(AcpError::msg("Timeout waiting for response to complete"))
            }
        }
    }

    /// `cancel(sessionId)`: `session/cancel`, then `status: stopped`.
    pub async fn cancel(&self, _session_id: &str) {
        let (conn, sid) = {
            let st = self.inner.state.lock().unwrap();
            match (st.conn.clone(), st.acp_session_id.clone()) {
                (Some(c), Some(s)) => (c, s),
                _ => return,
            }
        };
        conn.notify(AGENT.session_cancel, json!({"sessionId": sid}))
            .await;
        self.inner.emit(AgentMessage::status_detail(
            AgentStatus::Stopped,
            "Cancelled by user",
        ));
    }

    /// `respondToPermission`: UI-only `permission-response` event.
    pub async fn respond_to_permission(&self, request_id: &str, approved: bool) {
        self.inner.emit(AgentMessage::PermissionResponse {
            id: request_id.to_owned(),
            approved,
        });
    }

    /// `dispose()`: cancel, SIGTERM (SIGKILL after 1s), clear all state.
    pub async fn dispose(&self) {
        let (conn, sid, pid, exited) = {
            let mut st = self.inner.state.lock().unwrap();
            if st.disposed {
                return;
            }
            crate::debug!("[AcpBackend] Disposing backend");
            st.disposed = true;
            (
                st.conn.clone(),
                st.acp_session_id.clone(),
                st.pid,
                st.exited.clone(),
            )
        };
        if let (Some(c), Some(s)) = (&conn, &sid) {
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                c.notify(AGENT.session_cancel, json!({"sessionId": s})),
            )
            .await;
        }
        if let Some(pid) = pid {
            let mut exited = exited;
            let already = exited.as_ref().is_some_and(|e| *e.borrow());
            if !already {
                signal(pid, Sig::Term);
                let waited = match exited.as_mut() {
                    Some(rx) => tokio::time::timeout(Duration::from_secs(1), rx.wait_for(|e| *e))
                        .await
                        .is_ok(),
                    None => false,
                };
                if !waited {
                    crate::debug!("[AcpBackend] Force killing process");
                    signal(pid, Sig::Kill);
                }
            }
        }
        let mut st = self.inner.state.lock().unwrap();
        if let Some((_, h)) = st.idle_timer.take() {
            h.abort();
        }
        for (_, (_, h)) in st.tool_timers.drain() {
            h.abort();
        }
        if let Some(c) = st.conn.take() {
            c.close_output();
        }
        st.acp_session_id = None;
        st.tools = ToolTracking::default();
        st.pid = None;
        drop(st);
        self.inner.listeners.lock().unwrap().clear();
    }

    pub fn is_disposed(&self) -> bool {
        self.inner.state.lock().unwrap().disposed
    }

    /// Test hook: feed a validated `session/update` payload as if it came from the agent.
    pub fn inject_session_update(&self, update: &Value) {
        self.inner.handle_session_update(update);
    }
}

fn stdio_server_json(name: &str, c: &McpServerConfig) -> Value {
    json!({
        "name": name,
        "command": c.command,
        "args": c.args,
        "env": c.env.iter().map(|(k, v)| json!({"name": k, "value": v})).collect::<Vec<_>>(),
    })
}

enum Sig {
    Term,
    Kill,
}

fn signal(pid: u32, s: Sig) {
    #[cfg(unix)]
    unsafe {
        let sig = match s {
            Sig::Term => libc::SIGTERM,
            Sig::Kill => libc::SIGKILL,
        };
        // The agent runs in its own process group (process_group(0)): signal the whole group so
        // helper processes it spawned (MCP bridges, shells) go away too.
        if libc::kill(-(pid as i32), sig) != 0 {
            libc::kill(pid as i32, sig);
        }
    }
    #[cfg(not(unix))]
    let _ = (pid, s);
}

/// `Promise.race([startupFailure, request, timeout])`. The SDK never fails a request when the
/// agent's stdout closes, so a closed connection waits for the exit status: a non-zero exit is the
/// startup failure (like TS); any other exit ends the attempt with `ConnectionClosed` instead of
/// waiting for the timeout.
async fn race_startup(
    req: impl std::future::Future<Output = Result<Value, AcpError>>,
    mut failure: watch::Receiver<Option<AcpError>>,
    mut exited: watch::Receiver<bool>,
    timeout_ms: u64,
    timeout_msg: String,
) -> Result<Value, AcpError> {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let mut f2 = failure.clone();
    let failed = async move {
        loop {
            if let Some(e) = f2.borrow().clone() {
                return e;
            }
            if f2.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    };
    let r = tokio::select! {
        biased;
        e = failed => return Err(e),
        r = req => r,
        _ = tokio::time::sleep_until(deadline) => return Err(AcpError::msg(timeout_msg)),
    };
    match r {
        Err(AcpError::ConnectionClosed) => {
            let _ = tokio::time::timeout_at(deadline, exited.wait_for(|e| *e)).await;
            // Give the exit watcher a moment to publish the failure.
            let _ = tokio::time::timeout(
                Duration::from_millis(200),
                failure.wait_for(|f| f.is_some()),
            )
            .await;
            let f = failure.borrow().clone();
            Err(f.unwrap_or(AcpError::ConnectionClosed))
        }
        other => other,
    }
}

/// `withRetry`: exponential backoff; startup failures and ENOENT/EACCES/EPIPE are final.
async fn with_retry<F, Fut>(
    name: &str,
    failure: &watch::Receiver<Option<AcpError>>,
    mut op: F,
) -> Result<Value, AcpError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Value, AcpError>>,
{
    let mut attempt = 1;
    loop {
        match op().await {
            Ok(v) => return Ok(v),
            Err(e) => {
                let startup = failure.borrow().clone();
                let non_retryable = startup.as_ref() == Some(&e)
                    || e == AcpError::ConnectionClosed
                    || matches!(&e, AcpError::Error { code: Some(c), .. } if ["ENOENT", "EACCES", "EPIPE"].contains(&c.as_str()));
                if attempt < RETRY_MAX_ATTEMPTS && !non_retryable {
                    let delay =
                        (RETRY_BASE_DELAY_MS * 2u64.pow(attempt - 1)).min(RETRY_MAX_DELAY_MS);
                    crate::debug!("[AcpBackend] {name} failed (attempt {attempt}/{RETRY_MAX_ATTEMPTS}): {e}. Retrying in {delay}ms...");
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    attempt += 1;
                } else {
                    return Err(e);
                }
            }
        }
    }
}
