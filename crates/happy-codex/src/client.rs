//! `codexAppServerClient.ts`: drives `codex app-server --listen stdio://` over newline-delimited
//! JSON-RPC 2.0. Threads, turns (with completion tracking and a 10-minute timeout), interrupts
//! with a force-restart fallback, approvals (server -> client requests), goals, fork/read/
//! rollback/inject. Notification translation lives in [`crate::protocol`].

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::{FutureExt, Shared};
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::debug;
use crate::protocol::{classify_line, parse_codex_cli_version, ApprovalRequest, ClientCore, Line, NotificationProtocol, PendingTurn};
use crate::types::{ApprovalPolicy, ReasoningEffort, ReviewDecision, SandboxMode};

pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub const TURN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
pub const ABORT_GRACE: Duration = Duration::from_secs(3);

pub type EventHandler = Arc<dyn Fn(Value) + Send + Sync>;
pub type ApprovalFuture = Pin<Box<dyn Future<Output = ReviewDecision> + Send>>;
pub type ApprovalHandler = Arc<dyn Fn(ApprovalRequest) -> ApprovalFuture + Send + Sync>;
type InterruptFuture = Shared<Pin<Box<dyn Future<Output = ()> + Send>>>;

/// How to launch the app-server.
#[derive(Debug, Clone)]
pub struct ClientOptions {
    /// `codex` executable.
    pub program: PathBuf,
    /// Reported as `clientInfo.version`.
    pub client_version: String,
    /// `settings.sandboxConfig` (sandbox wrapping is not ported: see `sandbox_enabled`).
    pub sandbox_config: Option<Value>,
    pub request_timeout: Duration,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self { program: PathBuf::from("codex"), client_version: env!("CARGO_PKG_VERSION").into(), sandbox_config: None, request_timeout: REQUEST_TIMEOUT }
    }
}

#[derive(Debug, Clone, Default)]
struct ThreadDefaults {
    model: Option<String>,
    cwd: Option<String>,
    approval_policy: Option<ApprovalPolicy>,
    sandbox: Option<SandboxMode>,
    mcp_servers: Option<Value>,
}

/// Thread options (`startThread` / `resumeThread` / `forkThread`).
#[derive(Debug, Clone, Default)]
pub struct ThreadOptions {
    pub thread_id: Option<String>,
    pub model: Option<String>,
    pub cwd: Option<String>,
    pub approval_policy: Option<ApprovalPolicy>,
    pub sandbox: Option<SandboxMode>,
    pub mcp_servers: Option<Value>,
}

/// Per-turn options (`sendTurn`).
#[derive(Debug, Clone, Default)]
pub struct TurnOptions {
    pub model: Option<String>,
    pub cwd: Option<String>,
    pub approval_policy: Option<ApprovalPolicy>,
    pub sandbox: Option<SandboxMode>,
    pub effort: Option<ReasoningEffort>,
    pub extra_input_items: Vec<Value>,
    pub turn_timeout: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedThread {
    pub thread_id: String,
    pub model: String,
    pub thread: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AbortResult {
    pub had_active_turn: bool,
    pub aborted: bool,
    pub forced_restart: bool,
    pub resumed_thread: bool,
}

struct PendingRequest {
    tx: oneshot::Sender<Result<Value, String>>,
    method: String,
    epoch: u64,
}

struct Proc {
    epoch: u64,
    stdin: mpsc::UnboundedSender<String>,
    pid: Option<u32>,
    exited: Arc<AtomicBool>,
}

struct Inner {
    opts: ClientOptions,
    core: Mutex<ClientCore>,
    proc: Mutex<Option<Proc>>,
    epoch: AtomicU64,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, PendingRequest>>,
    connected: AtomicBool,
    sandbox_enabled: AtomicBool,
    defaults: Mutex<Option<ThreadDefaults>>,
    event_handler: Mutex<Option<EventHandler>>,
    approval_handler: Mutex<Option<ApprovalHandler>>,
    pending_interrupt: Mutex<Option<InterruptFuture>>,
    version: Mutex<Option<(u64, u64, u64)>>,
}

/// Cheap to clone handle.
#[derive(Clone)]
pub struct CodexAppServerClient {
    inner: Arc<Inner>,
}

fn opt_str(v: &Option<String>) -> Value {
    v.as_ref().map(|s| json!(s)).unwrap_or(Value::Null)
}

impl CodexAppServerClient {
    pub fn new(opts: ClientOptions) -> Self {
        Self {
            inner: Arc::new(Inner {
                opts,
                core: Mutex::new(ClientCore::default()),
                proc: Mutex::new(None),
                epoch: AtomicU64::new(0),
                next_id: AtomicU64::new(1),
                pending: Mutex::new(HashMap::new()),
                connected: AtomicBool::new(false),
                sandbox_enabled: AtomicBool::new(false),
                defaults: Mutex::new(None),
                event_handler: Mutex::new(None),
                approval_handler: Mutex::new(None),
                pending_interrupt: Mutex::new(None),
                version: Mutex::new(None),
            }),
        }
    }

    pub fn thread_id(&self) -> Option<String> {
        self.inner.core.lock().unwrap().thread_id.clone()
    }

    pub fn turn_id(&self) -> Option<String> {
        self.inner.core.lock().unwrap().turn_id.clone()
    }

    pub fn is_connected(&self) -> bool {
        self.inner.connected.load(Ordering::SeqCst)
    }

    /// `sandboxEnabled`: always false — the TS sandbox-runtime wrapper is not ported, which is
    /// the TS fallback when sandbox initialization fails.
    pub fn sandbox_enabled(&self) -> bool {
        self.inner.sandbox_enabled.load(Ordering::SeqCst)
    }

    pub fn has_active_thread(&self) -> bool {
        self.inner.core.lock().unwrap().thread_id.is_some()
    }

    pub fn has_pending_turn(&self) -> bool {
        self.inner.core.lock().unwrap().pending_turn.is_some()
    }

    /// The protocol the app-server speaks (`unknown` until the first event).
    pub fn notification_protocol(&self) -> NotificationProtocol {
        self.inner.core.lock().unwrap().notification_protocol
    }

    pub fn pid(&self) -> Option<u32> {
        self.inner.proc.lock().unwrap().as_ref().and_then(|p| p.pid)
    }

    /// `codex --version` of the binary (read on connect / first use).
    pub async fn codex_version(&self) -> Option<(u64, u64, u64)> {
        if let Some(v) = *self.inner.version.lock().unwrap() {
            return Some(v);
        }
        let out = tokio::process::Command::new(&self.inner.opts.program).arg("--version").stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).output().await.ok()?;
        let v = parse_codex_cli_version(String::from_utf8_lossy(&out.stdout).trim())?;
        *self.inner.version.lock().unwrap() = Some(v);
        Some(v)
    }

    /// `supportsGoalActions()`: `thread/goal/set|clear` exist since Codex 0.140.
    pub fn supports_goal_actions(&self) -> bool {
        self.inner.version.lock().unwrap().is_some_and(|(major, minor, _)| major > 0 || minor >= 140)
    }

    pub fn set_event_handler(&self, f: impl Fn(Value) + Send + Sync + 'static) {
        *self.inner.event_handler.lock().unwrap() = Some(Arc::new(f));
    }

    pub fn set_approval_handler<F, Fut>(&self, f: F)
    where
        F: Fn(ApprovalRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ReviewDecision> + Send + 'static,
    {
        *self.inner.approval_handler.lock().unwrap() = Some(Arc::new(move |r| Box::pin(f(r))));
    }

    /// Run `f` on the protocol core, then wake any turn waiters it resolved.
    fn with_core<T>(&self, f: impl FnOnce(&mut ClientCore) -> T) -> T {
        let (r, res) = {
            let mut c = self.inner.core.lock().unwrap();
            let r = f(&mut c);
            (r, c.take_resolutions())
        };
        crate::protocol::deliver(res);
        r
    }

    fn emit(&self, events: Vec<Value>) {
        if events.is_empty() {
            return;
        }
        let h = self.inner.event_handler.lock().unwrap().clone();
        if let Some(h) = h {
            for e in events {
                h(e);
            }
        }
    }

    // ---------------------------------------------------------------- lifecycle

    /// `connect()`: spawn the app-server and run the `initialize` handshake.
    pub async fn connect(&self) -> Result<(), String> {
        if self.is_connected() {
            return Ok(());
        }
        let available = self.codex_version().await.is_some_and(|(major, minor, _)| major > 0 || minor >= 100);
        if !available {
            return Err("Codex CLI is not installed\n\nPlease install Codex CLI using one of these methods:\n\nOption 1 - npm (recommended):\n  npm install -g @openai/codex\n\nOption 2 - Homebrew (macOS):\n  brew install --cask codex\n\nAlternatively, use Claude Code:\n  happy claude".into());
        }
        self.inner.sandbox_enabled.store(false, Ordering::SeqCst);
        if self.inner.opts.sandbox_config.as_ref().is_some_and(|s| s["enabled"] == true) {
            debug!("sandbox requested but the sandbox wrapper is not ported; continuing without");
        }
        let mut cmd = tokio::process::Command::new(&self.inner.opts.program);
        cmd.args(["app-server", "--listen", "stdio://"]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(false);
        // Mute noisy rollout list logging.
        let filter = "codex_core::rollout::list=off";
        match std::env::var("RUST_LOG").ok().filter(|v| !v.is_empty()) {
            None => {
                cmd.env("RUST_LOG", filter);
            }
            Some(v) if !v.contains("codex_core::rollout::list=") => {
                cmd.env("RUST_LOG", format!("{v},{filter}"));
            }
            Some(_) => {}
        }
        let epoch = self.inner.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let mut child = cmd.spawn().map_err(|e| format!("failed to spawn {}: {e}", self.inner.opts.program.display()))?;
        let pid = child.id();
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
            let _ = stdin.shutdown().await;
        });
        let exited = Arc::new(AtomicBool::new(false));
        *self.inner.proc.lock().unwrap() = Some(Proc { epoch, stdin: tx, pid, exited: exited.clone() });
        let (reader_done_tx, reader_done_rx) = oneshot::channel::<()>();
        {
            let me = self.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if !me.is_current(epoch) {
                        continue;
                    }
                    me.handle_line(&line, epoch);
                }
                let _ = reader_done_tx.send(());
            });
        }
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                debug!("[CodexAppServer:stderr] {l}");
            }
        });
        {
            let me = self.clone();
            tokio::spawn(async move {
                let status = child.wait().await;
                exited.store(true, Ordering::SeqCst);
                let _ = tokio::time::timeout(Duration::from_millis(500), reader_done_rx).await;
                debug!("[CodexAppServer] process exited: {status:?}");
                me.on_exit(epoch, status.ok().and_then(|s| s.code()));
            });
        }
        self.request("initialize", json!({ "clientInfo": { "name": "happy-codex", "title": "Happy Codex Client", "version": self.inner.opts.client_version }, "capabilities": { "experimentalApi": true } }), None).await?;
        self.notify("initialized", None);
        self.inner.connected.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn is_current(&self, epoch: u64) -> bool {
        self.inner.proc.lock().unwrap().as_ref().is_some_and(|p| p.epoch == epoch) && self.inner.epoch.load(Ordering::SeqCst) == epoch
    }

    fn on_exit(&self, epoch: u64, code: Option<i32>) {
        if !self.is_current(epoch) {
            return; // stale process from a previous generation
        }
        self.inner.connected.store(false, Ordering::SeqCst);
        self.fail_pending(epoch, |m| format!("Codex process exited (code={}) while waiting for {m}", code.map(|c| c.to_string()).unwrap_or_else(|| "null".into())));
        self.with_core(|c| c.resolve_pending_turn(true));
    }

    fn fail_pending(&self, epoch: u64, msg: impl Fn(&str) -> String) {
        let failed: Vec<PendingRequest> = {
            let mut p = self.inner.pending.lock().unwrap();
            let ids: Vec<u64> = p.iter().filter(|(_, r)| r.epoch == epoch).map(|(id, _)| *id).collect();
            ids.into_iter().filter_map(|id| p.remove(&id)).collect()
        };
        for r in failed {
            let m = msg(&r.method);
            let _ = r.tx.send(Err(m));
        }
    }

    async fn disconnect_internal(&self, preserve_thread_state: bool) {
        let proc = self.inner.proc.lock().unwrap().take();
        if !self.is_connected() && proc.is_none() {
            return;
        }
        let epoch = self.inner.epoch.load(Ordering::SeqCst);
        if let Some(p) = proc {
            drop(p.stdin); // closes stdin after queued writes
            if let Some(pid) = p.pid {
                terminate(pid, p.exited);
            }
        }
        self.inner.connected.store(false, Ordering::SeqCst);
        {
            let mut core = self.inner.core.lock().unwrap();
            core.turn_id = None;
            core.notification_protocol = NotificationProtocol::Unknown;
            core.completed_turn_ids.clear();
            if !preserve_thread_state {
                core.thread_id = None;
            }
        }
        if !preserve_thread_state {
            *self.inner.defaults.lock().unwrap() = None;
        }
        self.fail_pending(epoch, |m| format!("Codex process disconnected while waiting for {m}"));
        self.with_core(|c| c.resolve_pending_turn(true));
        self.inner.sandbox_enabled.store(false, Ordering::SeqCst);
    }

    /// `disconnect()`.
    pub async fn disconnect(&self) {
        self.disconnect_internal(false).await;
    }

    // ---------------------------------------------------------------- transport

    fn write(&self, msg: &Value) -> bool {
        let p = self.inner.proc.lock().unwrap();
        match p.as_ref() {
            Some(p) if !p.exited.load(Ordering::SeqCst) => p.stdin.send(format!("{msg}\n")).is_ok(),
            _ => false,
        }
    }

    /// JSON-RPC request with a timeout (default 30 s).
    pub async fn request(&self, method: &str, params: Value, timeout: Option<Duration>) -> Result<Value, String> {
        let timeout = timeout.unwrap_or(self.inner.opts.request_timeout);
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        let epoch = self.inner.epoch.load(Ordering::SeqCst);
        if self.inner.proc.lock().unwrap().as_ref().is_none_or(|p| p.exited.load(Ordering::SeqCst)) {
            return Err(format!("Cannot send {method}: stdin not writable"));
        }
        self.inner.pending.lock().unwrap().insert(id, PendingRequest { tx, method: method.into(), epoch });
        debug!("[CodexAppServer] -> {method} (id={id})");
        if !self.write(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })) {
            self.inner.pending.lock().unwrap().remove(&id);
            return Err(format!("Cannot send {method}: stdin not writable"));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(format!("{method}: request dropped")),
            Err(_) => {
                self.inner.pending.lock().unwrap().remove(&id);
                Err(format!("{method} timed out after {}ms (id={id})", timeout.as_millis()))
            }
        }
    }

    fn notify(&self, method: &str, params: Option<Value>) {
        let mut m = Map::new();
        m.insert("jsonrpc".into(), json!("2.0"));
        m.insert("method".into(), json!(method));
        if let Some(p) = params {
            m.insert("params".into(), p);
        }
        self.write(&Value::Object(m));
    }

    fn respond(&self, id: &Value, result: Value) {
        self.write(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    fn handle_line(&self, line: &str, epoch: u64) {
        let Some(l) = classify_line(line) else { return };
        match l {
            Line::Response { id, result, error } => {
                let Some(id) = id.as_u64() else { return };
                let pending = {
                    let mut p = self.inner.pending.lock().unwrap();
                    match p.get(&id) {
                        Some(r) if r.epoch != epoch => return,
                        Some(_) => p.remove(&id),
                        None => None,
                    }
                };
                let Some(r) = pending else { return };
                let res = match error.filter(|e| session_mappers::js::truthy(Some(e))) {
                    Some(e) => Err(format!("{}: {} (code={})", r.method, crate::types::js_string(e.get("message")), crate::types::js_string(e.get("code")))),
                    None => Ok(result.unwrap_or(Value::Null)),
                };
                let _ = r.tx.send(res);
            }
            Line::ServerRequest { id, method, params } => {
                let me = self.clone();
                tokio::spawn(async move { me.handle_server_request(id, method, params).await });
            }
            Line::Notification { method, params } => {
                let (events, res) = {
                    let mut c = self.inner.core.lock().unwrap();
                    let e = c.handle_notification(&method, &params);
                    (e, c.take_resolutions())
                };
                self.emit(events);
                crate::protocol::deliver(res);
            }
            Line::Other => {}
        }
    }

    async fn handle_server_request(&self, id: Value, method: String, params: Value) {
        let prepared = self.inner.core.lock().unwrap().prepare_server_request(&id, &method, &params);
        let Some(prepared) = prepared else {
            debug!("[CodexAppServer] unknown server request {method}");
            self.respond(&id, json!({}));
            return;
        };
        let handler = self.inner.approval_handler.lock().unwrap().clone();
        let decision = match handler {
            Some(h) => h(prepared.request.clone()).await,
            None => ReviewDecision::Denied,
        };
        let result = self.inner.core.lock().unwrap().finish_approval(&prepared, &decision);
        self.respond(&id, result);
    }

    // ---------------------------------------------------------------- threads

    fn remember_defaults(&self, o: &ThreadOptions) {
        *self.inner.defaults.lock().unwrap() = Some(ThreadDefaults { model: o.model.clone(), cwd: o.cwd.clone(), approval_policy: o.approval_policy, sandbox: o.sandbox, mcp_servers: o.mcp_servers.clone() });
    }

    fn merged(&self, o: &ThreadOptions) -> ThreadOptions {
        let d = self.inner.defaults.lock().unwrap().clone().unwrap_or_default();
        ThreadOptions {
            thread_id: o.thread_id.clone(),
            model: o.model.clone().or(d.model),
            cwd: o.cwd.clone().or(d.cwd),
            approval_policy: o.approval_policy.or(d.approval_policy),
            sandbox: o.sandbox.or(d.sandbox),
            mcp_servers: o.mcp_servers.clone().or(d.mcp_servers),
        }
    }

    fn thread_config(mcp: &Option<Value>) -> Value {
        mcp.as_ref().map(|m| json!({ "mcp_servers": m })).unwrap_or(Value::Null)
    }

    fn cwd_or_process(cwd: &Option<String>) -> String {
        cwd.clone().unwrap_or_else(|| std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default())
    }

    fn adopt_thread(&self, result: &Value) -> Result<StartedThread, String> {
        let id = result.pointer("/thread/id").and_then(Value::as_str).ok_or("app-server returned no thread id")?.to_owned();
        {
            let mut core = self.inner.core.lock().unwrap();
            core.thread_id = Some(id.clone());
            core.turn_id = None;
        }
        Ok(StartedThread { thread_id: id, model: result.get("model").and_then(Value::as_str).unwrap_or_default().to_owned(), thread: result.get("thread").cloned().unwrap_or(Value::Null) })
    }

    /// `startThread` (`thread/start`).
    pub async fn start_thread(&self, o: ThreadOptions) -> Result<StartedThread, String> {
        let params = json!({
            "model": opt_str(&o.model), "modelProvider": null, "profile": null, "cwd": Self::cwd_or_process(&o.cwd),
            "approvalPolicy": o.approval_policy.map(|p| json!(p.as_str())).unwrap_or(Value::Null),
            "sandbox": o.sandbox.map(|s| json!(s.as_str())).unwrap_or(Value::Null),
            "config": Self::thread_config(&o.mcp_servers), "baseInstructions": null, "developerInstructions": null,
            "compactPrompt": null, "includeApplyPatchTool": null, "experimentalRawEvents": false, "persistExtendedHistory": true,
        });
        let r = self.request("thread/start", params, None).await?;
        let t = self.adopt_thread(&r)?;
        self.inner.core.lock().unwrap().raw_subagent_activity_signatures.clear();
        self.remember_defaults(&o);
        Ok(t)
    }

    /// `resumeThread` (`thread/resume`), falling back to remembered thread defaults.
    pub async fn resume_thread(&self, o: ThreadOptions) -> Result<StartedThread, String> {
        let thread_id = o.thread_id.clone().or_else(|| self.thread_id()).ok_or("No thread available to resume.")?;
        let m = self.merged(&o);
        let params = json!({
            "threadId": thread_id, "model": opt_str(&m.model), "modelProvider": null, "cwd": Self::cwd_or_process(&m.cwd),
            "approvalPolicy": m.approval_policy.map(|p| json!(p.as_str())).unwrap_or(Value::Null),
            "sandbox": m.sandbox.map(|s| json!(s.as_str())).unwrap_or(Value::Null),
            "config": Self::thread_config(&m.mcp_servers), "baseInstructions": null, "developerInstructions": null, "persistExtendedHistory": true,
        });
        let r = self.request("thread/resume", params, None).await?;
        let t = self.adopt_thread(&r)?;
        self.inner.core.lock().unwrap().raw_subagent_activity_signatures.clear();
        self.remember_defaults(&m);
        Ok(t)
    }

    /// `forkThread` (`thread/fork`).
    pub async fn fork_thread(&self, o: ThreadOptions) -> Result<StartedThread, String> {
        let thread_id = o.thread_id.clone().ok_or("forkThread requires a threadId")?;
        let m = self.merged(&o);
        let params = json!({
            "threadId": thread_id, "model": opt_str(&m.model), "modelProvider": null, "cwd": Self::cwd_or_process(&m.cwd),
            "approvalPolicy": m.approval_policy.map(|p| json!(p.as_str())).unwrap_or(Value::Null),
            "sandbox": m.sandbox.map(|s| json!(s.as_str())).unwrap_or(Value::Null),
            "config": Self::thread_config(&m.mcp_servers), "baseInstructions": null, "developerInstructions": null,
            "ephemeral": false, "threadSource": null,
        });
        let r = self.request("thread/fork", params, None).await?;
        let t = self.adopt_thread(&r)?;
        self.remember_defaults(&m);
        Ok(t)
    }

    /// `readThread` (`thread/read`): `{ thread }`.
    pub async fn read_thread(&self, thread_id: &str, include_turns: bool) -> Result<Value, String> {
        self.request("thread/read", json!({ "threadId": thread_id, "includeTurns": include_turns }), None).await
    }

    /// `rollbackThread` (`thread/rollback`): `{ thread }`.
    pub async fn rollback_thread(&self, thread_id: &str, num_turns: usize) -> Result<Value, String> {
        self.request("thread/rollback", json!({ "threadId": thread_id, "numTurns": num_turns }), None).await
    }

    /// `injectItems` (`thread/inject_items`).
    pub async fn inject_items(&self, thread_id: &str, items: Vec<Value>) -> Result<Value, String> {
        self.request("thread/inject_items", json!({ "threadId": thread_id, "items": items }), None).await
    }

    /// `setGoal` (`thread/goal/set`): `{ goal }`.
    pub async fn set_goal(&self, thread_id: &str, objective: &str) -> Result<Value, String> {
        self.request("thread/goal/set", json!({ "threadId": thread_id, "objective": objective }), None).await
    }

    /// `clearGoal` (`thread/goal/clear`): `{ cleared }`.
    pub async fn clear_goal(&self, thread_id: &str) -> Result<Value, String> {
        self.request("thread/goal/clear", json!({ "threadId": thread_id }), None).await
    }

    /// `reconnectAndResumeThread`: restart the app-server and resume the current thread.
    pub async fn reconnect_and_resume_thread(&self) -> Result<bool, String> {
        let thread_id = self.thread_id();
        self.disconnect_internal(thread_id.is_some()).await;
        self.connect().await?;
        let Some(thread_id) = thread_id else { return Ok(false) };
        match self.resume_thread(ThreadOptions { thread_id: Some(thread_id), ..Default::default() }).await {
            Ok(_) => Ok(true),
            Err(e) => {
                debug!("[CodexAppServer] failed to resume thread after reconnect: {e}");
                self.inner.core.lock().unwrap().thread_id = None;
                *self.inner.defaults.lock().unwrap() = None;
                Ok(false)
            }
        }
    }

    /// `clearThreadState()` (/clear): the next prompt starts a fresh thread.
    pub fn clear_thread_state(&self) {
        self.with_core(|c| c.clear_thread_state());
        *self.inner.defaults.lock().unwrap() = None;
    }

    // ---------------------------------------------------------------- turns

    /// `sendTurn` (`turn/start`; completion arrives through events).
    pub async fn send_turn(&self, prompt: &str, o: &TurnOptions) -> Result<(), String> {
        let thread_id = self.thread_id().ok_or("No active thread. Call startThread first.")?;
        let mut input = Vec::new();
        if !prompt.is_empty() || o.extra_input_items.is_empty() {
            input.push(json!({ "type": "text", "text": prompt }));
        }
        input.extend(o.extra_input_items.iter().cloned());
        let mut p = Map::new();
        p.insert("threadId".into(), json!(thread_id));
        p.insert("input".into(), Value::Array(input));
        if let Some(c) = o.cwd.as_ref().filter(|c| !c.is_empty()) {
            p.insert("cwd".into(), json!(c));
        }
        if let Some(a) = o.approval_policy {
            p.insert("approvalPolicy".into(), json!(a.as_str()));
        }
        if let Some(m) = o.model.as_ref().filter(|m| !m.is_empty()) {
            p.insert("model".into(), json!(m));
        }
        if let Some(e) = o.effort {
            p.insert("effort".into(), json!(e.as_str()));
        }
        if let Some(s) = o.sandbox {
            p.insert("sandboxPolicy".into(), s.turn_policy());
        }
        let r = self.request("turn/start", Value::Object(p), None).await?;
        if let Some(t) = r.pointer("/turn/id").and_then(Value::as_str).filter(|t| !t.is_empty()) {
            let mut core = self.inner.core.lock().unwrap();
            // The reader may already have processed the whole (fast) turn: keep it finished.
            if core.completed_turn_ids.contains(t) {
                return Ok(());
            }
            core.turn_id = Some(t.to_owned());
            if let Some(p) = core.pending_turn.as_mut() {
                p.turn_id = Some(t.to_owned());
            }
        }
        Ok(())
    }

    /// `sendTurnAndWait`: `Ok(aborted)` once the turn completes, aborts or times out.
    pub async fn send_turn_and_wait(&self, prompt: &str, o: TurnOptions) -> Result<bool, String> {
        let pending_interrupt = self.inner.pending_interrupt.lock().unwrap().clone();
        if let Some(f) = pending_interrupt {
            f.await;
            tokio::task::yield_now().await;
        }
        let (tx, rx) = oneshot::channel();
        self.inner.core.lock().unwrap().pending_turn = Some(PendingTurn { tx: Some(tx), turn_id: None });
        if let Err(e) = self.send_turn(prompt, &o).await {
            self.inner.core.lock().unwrap().pending_turn = None;
            return Err(e);
        }
        match tokio::time::timeout(o.turn_timeout.unwrap_or(TURN_TIMEOUT), rx).await {
            Ok(r) => Ok(r.unwrap_or(true)),
            Err(_) => {
                debug!("[CodexAppServer] turn timed out — treating as abort");
                self.with_core(|c| c.resolve_pending_turn(true));
                Ok(true)
            }
        }
    }

    /// `interruptTurn` (`turn/interrupt` for the current turn, errors ignored).
    pub async fn interrupt_turn(&self, timeout: Option<Duration>) {
        let (thread, turn) = {
            let c = self.inner.core.lock().unwrap();
            (c.thread_id.clone(), c.turn_id.clone())
        };
        let (Some(thread), Some(turn)) = (thread, turn) else { return };
        let me = self.clone();
        let fut: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(async move {
            if let Err(e) = me.request("turn/interrupt", json!({ "threadId": thread, "turnId": turn }), timeout).await {
                debug!("[CodexAppServer] interruptTurn error (may be expected): {e}");
            }
            *me.inner.pending_interrupt.lock().unwrap() = None;
        });
        let shared = fut.shared();
        *self.inner.pending_interrupt.lock().unwrap() = Some(shared.clone());
        shared.await;
    }

    async fn wait_for_turn_completion(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while self.has_pending_turn() {
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        true
    }

    /// `abortTurnWithFallback`: interrupt, and force-restart the app-server (resuming the thread)
    /// if the turn does not settle within the grace period.
    pub async fn abort_turn_with_fallback(&self, grace: Duration, force_restart_on_timeout: bool) -> AbortResult {
        if !self.has_pending_turn() {
            return AbortResult::default();
        }
        {
            let me = self.clone();
            let t = grace.max(Duration::from_millis(1));
            tokio::spawn(async move { me.interrupt_turn(Some(t)).await });
        }
        if self.wait_for_turn_completion(grace).await {
            return AbortResult { had_active_turn: true, aborted: true, ..Default::default() };
        }
        if !force_restart_on_timeout {
            return AbortResult { had_active_turn: true, ..Default::default() };
        }
        debug!("[CodexAppServer] interrupt did not settle turn in {grace:?}; force-restarting app-server");
        let ev = {
            let c = self.inner.core.lock().unwrap();
            c.pending_turn.as_ref().map(|p| {
                let mut ev = Map::new();
                ev.insert("type".into(), json!("turn_aborted"));
                ev.insert("reason".into(), json!("interrupted"));
                if let Some(t) = p.turn_id.clone().or_else(|| c.turn_id.clone()) {
                    ev.insert("turn_id".into(), json!(t));
                }
                ev.insert("forced_restart".into(), json!(true));
                Value::Object(ev)
            })
        };
        if let Some(ev) = ev {
            self.emit(vec![ev]);
        }
        let resumed = self.reconnect_and_resume_thread().await.unwrap_or(false);
        AbortResult { had_active_turn: true, aborted: true, forced_restart: true, resumed_thread: resumed }
    }
}

/// SIGTERM now, SIGKILL after 2 s if still alive.
fn terminate(pid: u32, exited: Arc<AtomicBool>) {
    #[cfg(unix)]
    {
        let pid = pid as libc::pid_t;
        if exited.load(Ordering::SeqCst) {
            return;
        }
        // SAFETY: plain signal syscalls on our own (not yet reaped) child.
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(2));
            if !exited.load(Ordering::SeqCst) {
                // SAFETY: as above; the waiter has not reaped it, so the pid is still ours.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        });
    }
    #[cfg(not(unix))]
    let _ = (pid, exited);
}
