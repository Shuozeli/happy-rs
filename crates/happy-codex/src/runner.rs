//! `codex/runCodex.ts`: bootstrap a Happy session and serve it with `codex app-server`.
//!
//! The Ink `CodexDisplay` is [`happy_tui::AgentDisplay`] fed by a [`MessageBuffer`].
//!
//! Not ported: the sandbox-runtime wrapper around the app-server (sessions run as if sandbox initialization had failed).

use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_runtime::queue::{Attachment, MessageQueue};
use futures_util::future::{FutureExt, Shared};
use happy_client::config::{detect_cli_availability, hostname, platform};
use happy_client::push::NotificationKind;
use happy_client::session::{session_from_resume, SessionClientEvent};
use happy_client::{ApiClient, Config, SessionClient};
use happy_protocol::messages::LegacyEvent;
use happy_protocol::state::{AgentState, MachineMetadata, Metadata, PermissionDecision, PermissionMode};
use happy_protocol::Nullable;
use serde_json::{json, Map, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::cli::CodexStartOptions;
use crate::client::{ClientOptions, CodexAppServerClient, ThreadOptions, TurnOptions, ABORT_GRACE};
use crate::goal::{codex_goal_action_capabilities, map_codex_goal_event_to_agent_goal_status, parse_codex_goal_action_params, parse_codex_goal_command, CodexGoalCommand};
use crate::permission::CodexPermissionHandler;
use crate::pipeline::{CodexEventPipeline, Output};
use crate::policy::{resolve_codex_execution_policy, should_auto_approve_codex_approval};
use crate::prompt::{build_codex_turn_prompt, hash_codex_enhanced_mode, CodexEnhancedMode};
use crate::protocol::{ApprovalKind, ApprovalRequest};
use crate::types::{ReasoningEffort, ReviewDecision};
use crate::updates::StateUpdates;
use crate::{debug, display, images, skills};
use happy_tui::{AgentDisplay, Flavor, MessageBuffer, MsgType};

pub const DEFAULT_CODEX_MODEL: &str = "gpt-5.5";
pub const DEFAULT_CODEX_EFFORT: ReasoningEffort = ReasoningEffort::Medium;
pub const DEFAULT_CODEX_PERMISSION_MODE: PermissionMode = PermissionMode::Yolo;

/// Permission modes the app may pick for Codex (`VALID_REMOTE_PERMISSION_MODES`).
pub const VALID_REMOTE_PERMISSION_MODES: [PermissionMode; 4] = [PermissionMode::Default, PermissionMode::ReadOnly, PermissionMode::SafeYolo, PermissionMode::Yolo];

pub const CODEX_NOT_INSTALLED: &str = "\n\x1b[1m\x1b[33mCodex CLI is not installed\x1b[0m\n\nPlease install Codex CLI using one of these methods:\n\n\x1b[1mOption 1 - npm (recommended):\x1b[0m\n  \x1b[36mnpm install -g @openai/codex\x1b[0m\n\n\x1b[1mOption 2 - Homebrew (macOS):\x1b[0m\n  \x1b[36mbrew install --cask codex\x1b[0m\n\nAlternatively, use Claude Code:\n  \x1b[36mhappy claude\x1b[0m\n";

#[derive(Debug)]
pub enum RunError {
    CodexNotInstalled,
    NotAuthenticated,
    Api(String),
    /// A runtime failure after the session was set up (resume failure, app-server start...).
    Codex(String),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::CodexNotInstalled => f.write_str(CODEX_NOT_INSTALLED),
            RunError::NotAuthenticated => f.write_str("Not authenticated: run `happy auth login` first"),
            RunError::Api(e) | RunError::Codex(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for RunError {}

/// Mode state that user-message `meta` mutates (`current*` in runCodex).
#[derive(Debug, Clone)]
struct ModeState {
    permission: PermissionMode,
    initial_permission: PermissionMode,
    /// True only while `permission` reflects an explicit user pick (not the launch default or an
    /// abort reset): only explicit picks may wave through approvals mid-turn.
    explicitly_set: bool,
    model: Option<String>,
    effort: Option<ReasoningEffort>,
    append_system_prompt: Option<String>,
}

impl ModeState {
    /// `resetCurrentModeDefaults` (after abort): model and effort deliberately survive.
    fn reset(&mut self) {
        self.permission = self.initial_permission;
        self.explicitly_set = false;
        self.append_system_prompt = None;
    }

    /// Apply a user message's `meta` and return the message's mode.
    fn apply(&mut self, meta: Option<&happy_protocol::messages::MessageMeta>) -> CodexEnhancedMode {
        if let Some(meta) = meta {
            if let Some(pm) = meta.permission_mode.as_deref().filter(|p| !p.is_empty()) {
                match PermissionMode::parse(pm).filter(|m| VALID_REMOTE_PERMISSION_MODES.contains(m)) {
                    Some(m) => {
                        self.permission = m;
                        self.explicitly_set = true;
                    }
                    None => debug!("[Codex] ignoring invalid permission mode from user message: {pm}"),
                }
            }
            match &meta.model {
                Nullable::Absent => {}
                Nullable::Null => self.model = None,
                Nullable::Value(v) => self.model = Some(v.clone()).filter(|v| !v.is_empty()),
            }
            match &meta.effort {
                Nullable::Absent => {}
                Nullable::Null => self.effort = None,
                Nullable::Value(e) => match ReasoningEffort::parse(e) {
                    Some(e) => self.effort = Some(e),
                    None => debug!("[Codex] ignoring invalid effort from user message: {e}"),
                },
            }
            match &meta.append_system_prompt {
                Nullable::Absent => {}
                Nullable::Null => self.append_system_prompt = None,
                Nullable::Value(v) => self.append_system_prompt = Some(v.clone()).filter(|v| !v.is_empty()),
            }
        }
        CodexEnhancedMode { permission_mode: self.permission, model: self.model.clone(), append_system_prompt: self.append_system_prompt.clone(), effort: self.effort }
    }
}

type AbortFuture = Shared<Pin<Box<dyn std::future::Future<Output = ()> + Send>>>;

/// Everything the handlers share.
struct Ctx {
    api: ApiClient,
    session: SessionClient,
    updates: StateUpdates,
    client: CodexAppServerClient,
    permissions: Arc<CodexPermissionHandler>,
    pipeline: Mutex<CodexEventPipeline>,
    mode: Mutex<ModeState>,
    active_turn_permission: Mutex<Option<PermissionMode>>,
    queue: MessageQueue<CodexEnhancedMode>,
    abort_token: Mutex<CancellationToken>,
    abort_in_progress: Mutex<Option<AbortFuture>>,
    should_exit: AtomicBool,
    happy_home: PathBuf,
    /// The Ink `messageBuffer` (filled whether or not a display is attached, like TS).
    buffer: MessageBuffer,
}

/// Why the runner stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Exit {
    /// `killSession` RPC: abort, archive, exit.
    Kill,
    /// SIGINT / SIGTERM.
    Signal,
    /// Double Ctrl-C in the display (`onExit`: `shouldExit = true; await handleAbort()`).
    Display,
}

impl Ctx {
    fn apply(&self, outputs: Vec<Output>) {
        let mut envs = Vec::new();
        for o in outputs {
            match o {
                Output::Envelope(e) => envs.push(e),
                other => {
                    if !envs.is_empty() {
                        self.session.send_envelopes(std::mem::take(&mut envs));
                    }
                    match other {
                        Output::Message(m) => self.session.send_session_event(LegacyEvent::Message { message: m }),
                        Output::Thinking(t) => self.session.keep_alive(t, "remote"),
                        Output::Goal(msg) => self.update_goal_state(&msg),
                        Output::Envelope(_) => unreachable!(),
                    }
                }
            }
        }
        if !envs.is_empty() {
            self.session.send_envelopes(envs);
        }
    }

    fn message(&self, m: &str) {
        self.session.send_session_event(LegacyEvent::Message { message: m.into() });
    }

    fn thinking(&self) -> bool {
        self.pipeline.lock().unwrap().thinking
    }

    /// `sendReady`: ready event + "done" push.
    fn send_ready(&self) {
        self.session.send_session_event(LegacyEvent::Ready {});
        let mut data = Map::new();
        data.insert("sessionId".into(), json!(self.session.id()));
        data.insert("type".into(), json!("ready"));
        data.insert("provider".into(), json!("codex"));
        self.api.send_session_notification(NotificationKind::Done, Some(&self.session.metadata()), data);
    }

    /// `emitReadyIfIdle` (the TS `pending` is always null at its call sites).
    fn emit_ready_if_idle(&self) -> bool {
        if self.should_exit.load(Ordering::SeqCst) || !self.queue.is_empty() {
            return false;
        }
        self.send_ready();
        true
    }

    /// `updateCodexGoalState`.
    fn update_goal_state(&self, msg: &Value) {
        let caps = codex_goal_action_capabilities(self.client.supports_goal_actions());
        let Some(status) = map_codex_goal_event_to_agent_goal_status(msg, self.client.thread_id().as_deref(), caps) else { return };
        self.updates.agent_state(move |mut st: AgentState| {
            st.agent_goal_status = Some(status.clone());
            st
        });
    }

    /// `handleCodexGoalCommand`: false when the goal API failed (fall back to a normal turn).
    async fn handle_goal_command(&self, cmd: &CodexGoalCommand, thread_id: &str) -> bool {
        match cmd {
            CodexGoalCommand::Clear => match self.client.clear_goal(thread_id).await {
                Ok(r) => {
                    if r.get("cleared") != Some(&Value::Bool(false)) {
                        self.update_goal_state(&json!({ "type": "thread_goal_cleared", "threadId": thread_id }));
                    }
                    self.buffer.add_message("Goal cleared", MsgType::Status);
                    true
                }
                Err(e) => {
                    debug!("[Codex] goal clear failed: {e}");
                    false
                }
            },
            CodexGoalCommand::Set(objective) => match self.client.set_goal(thread_id, objective).await {
                Ok(r) => {
                    let mut ev = json!({ "type": "thread_goal_updated", "threadId": thread_id });
                    if let Some(g) = r.get("goal") {
                        ev["goal"] = g.clone();
                    }
                    self.update_goal_state(&ev);
                    self.buffer.add_message("Goal updated", MsgType::Status);
                    true
                }
                Err(e) => {
                    debug!("[Codex] goal set failed: {e}");
                    false
                }
            },
        }
    }

    /// `handleAbort`: stop the current turn, keep the session.
    async fn handle_abort(self: &Arc<Self>) {
        let existing = self.abort_in_progress.lock().unwrap().clone();
        if let Some(f) = existing {
            f.await;
            return;
        }
        let me = self.clone();
        let fut: Pin<Box<dyn std::future::Future<Output = ()> + Send>> = Box::pin(async move {
            me.permissions.abort_all();
            let r = me.client.abort_turn_with_fallback(ABORT_GRACE, true).await;
            if r.forced_restart {
                me.message(if r.resumed_thread {
                    "Force-stopped active task after interrupt timeout. Codex backend was restarted and the previous thread was resumed."
                } else {
                    "Force-stopped active task after interrupt timeout. Codex backend was restarted, but the previous thread could not be resumed."
                });
            }
            let out = me.pipeline.lock().unwrap().abort_reasoning();
            me.apply(out);
            me.mode.lock().unwrap().reset();
            let old = std::mem::take(&mut *me.abort_token.lock().unwrap());
            old.cancel();
        });
        let shared = fut.shared();
        *self.abort_in_progress.lock().unwrap() = Some(shared.clone());
        shared.await;
        *self.abort_in_progress.lock().unwrap() = None;
    }

    /// The approval handler (`client.setApprovalHandler`).
    async fn on_approval(self: Arc<Self>, req: ApprovalRequest) -> ReviewDecision {
        let tool = match req.kind {
            ApprovalKind::Exec => "CodexBash".to_owned(),
            ApprovalKind::Patch => "CodexPatch".to_owned(),
            ApprovalKind::Mcp => req.tool_name.clone().unwrap_or_else(|| "McpTool".into()),
        };
        let input = match req.kind {
            ApprovalKind::Exec => {
                let mut m = Map::new();
                m.insert("command".into(), req.command.clone().unwrap_or(json!([])));
                if let Some(c) = &req.cwd {
                    m.insert("cwd".into(), c.clone());
                }
                Value::Object(m)
            }
            ApprovalKind::Patch => match &req.file_changes {
                Some(fc) => json!({ "changes": fc }),
                None => json!({}),
            },
            ApprovalKind::Mcp => req.input.clone().unwrap_or_else(|| json!({})),
        };
        let (active, latest) = {
            let m = self.mode.lock().unwrap();
            let active = self.active_turn_permission.lock().unwrap().unwrap_or(m.permission);
            (active, m.explicitly_set.then_some(m.permission))
        };
        let sandbox = self.client.sandbox_enabled();
        if should_auto_approve_codex_approval(active, sandbox) || latest.is_some_and(|l| should_auto_approve_codex_approval(l, sandbox)) {
            debug!("[Codex] auto-approving {} approval in {active:?} mode", req.kind.as_str());
            return ReviewDecision::Approved;
        }
        match self.permissions.handle_tool_call(&req.call_id, &tool, input).await {
            Ok(PermissionDecision::Approved) => ReviewDecision::Approved,
            Ok(PermissionDecision::ApprovedForSession) => ReviewDecision::ApprovedForSession,
            Ok(PermissionDecision::Denied) => ReviewDecision::Denied,
            Ok(PermissionDecision::Abort) => ReviewDecision::Abort,
            Err(_) => ReviewDecision::Denied,
        }
    }

    /// One queued batch (the body of the main loop's `try`).
    async fn run_turn(&self, batch: &agent_runtime::queue::Batch<CodexEnhancedMode>, cwd: &str, mcp_servers: &Value, first: &mut bool, append_injected: &mut bool) -> Result<(), String> {
        let mode = &batch.mode;
        let (approval, sandbox) = resolve_codex_execution_policy(mode.permission_mode, self.client.sandbox_enabled());
        *self.active_turn_permission.lock().unwrap() = Some(mode.permission_mode);
        let thread_id = match self.client.thread_id() {
            Some(t) => t,
            None => {
                let t = self
                    .client
                    .start_thread(ThreadOptions { model: mode.model.clone(), cwd: Some(cwd.into()), approval_policy: Some(approval), sandbox: Some(sandbox), mcp_servers: Some(mcp_servers.clone()), ..Default::default() })
                    .await?;
                let id = t.thread_id.clone();
                self.updates.metadata(move |mut m: Metadata| {
                    m.codex_thread_id = Some(id.clone());
                    m
                });
                t.thread_id
            }
        };
        if let Some(cmd) = parse_codex_goal_command(&batch.message) {
            if self.handle_goal_command(&cmd, &thread_id).await {
                return Ok(());
            }
        }
        let include_append = mode.append_system_prompt.as_deref().is_some_and(|p| !p.is_empty()) && !*append_injected;
        let cache = images::resolve_codex_image_cache_dir(&self.happy_home, self.session.id(), None);
        let imgs = images::prepare_codex_image_input_items(&batch.attachments, &cache).await;
        let has_text = !batch.message.trim().is_empty();
        if !batch.attachments.is_empty() && imgs.input_items.is_empty() && !has_text {
            self.message("No supported images were available to send to Codex.");
            return Ok(());
        }
        let prompt = build_codex_turn_prompt(&batch.message, mode.append_system_prompt.as_deref(), include_append, *first);
        let aborted = self
            .client
            .send_turn_and_wait(&prompt, TurnOptions { model: mode.model.clone(), approval_policy: Some(approval), sandbox: Some(sandbox), effort: mode.effort, extra_input_items: imgs.input_items, ..Default::default() })
            .await?;
        *first = false;
        if include_append {
            *append_injected = true;
        }
        if aborted {
            debug!("[Codex] turn aborted");
        }
        Ok(())
    }
}

fn git_branch(cwd: &std::path::Path) -> Option<String> {
    let out = std::process::Command::new("git").args(["rev-parse", "--abbrev-ref", "HEAD"]).current_dir(cwd).stderr(std::process::Stdio::null()).output().ok()?;
    let b = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (out.status.success() && !b.is_empty() && b != "HEAD").then_some(b)
}

/// Runs the session until killed or signalled. Returns the process exit code.
///
/// Environment honoured (all set by the daemon): `HAPPY_RECONNECT_SESSION_ID` /
/// `_ENCRYPTION_KEY` / `_ENCRYPTION_VARIANT` / `_SEQ` / `_METADATA_VERSION` /
/// `_AGENT_STATE_VERSION` (resume in place), `HAPPY_FORKED_FROM_SESSION_ID`,
/// `HAPPY_FORKED_FROM_MESSAGE_ID`, `HAPPY_SIDE_CHAT`, `HAPPY_FORK_CODEX_THREAD_ID`.
pub async fn run_codex(cfg: Config, opts: CodexStartOptions) -> Result<i32, RunError> {
    let program = opts.codex_path.clone().unwrap_or_else(|| PathBuf::from("codex"));
    let installed = tokio::process::Command::new(&program).arg("--version").stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().await.is_ok_and(|s| s.success());
    if !installed {
        return Err(RunError::CodexNotInstalled);
    }

    let creds = happy_client::persistence::read_credentials(&cfg).ok_or(RunError::NotAuthenticated)?;
    let api = ApiClient::new(cfg.clone(), creds);
    let settings = happy_client::persistence::read_settings(&cfg);
    let machine_id = match settings.machine_id.clone() {
        Some(m) => m,
        None => happy_client::api::ensure_machine_id(&cfg, false).await.map_err(|e| RunError::Api(e.to_string()))?,
    };
    let cwd = opts.working_directory.clone().unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let cwd_str = cwd.display().to_string();
    let sandbox = if opts.no_sandbox { None } else { settings.sandbox_config.clone() };
    let sandbox_enabled = sandbox.as_ref().is_some_and(|s| s["enabled"] == true);
    let home = happy_client::config::home_dir();
    let lib_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(|p| p.to_path_buf())).unwrap_or_default();

    let host_suffix = if std::env::var("HAPPY_VARIANT").as_deref() == Ok("dev") { "-dev" } else { "" };
    let machine_md = MachineMetadata {
        host: format!("{}{host_suffix}", hostname()),
        platform: platform().into(),
        happy_cli_version: cfg.cli_version.clone(),
        home_dir: home.display().to_string(),
        happy_home_dir: cfg.home_dir.display().to_string(),
        happy_lib_dir: lib_dir.display().to_string(),
        cli_availability: Some(detect_cli_availability()),
        resume_support: None,
        extra: Default::default(),
    };
    let _ = api.get_or_create_machine(&machine_id, &machine_md, None).await;

    // createSessionMetadata({flavor: 'codex', ...})
    let initial_permission = opts.permission_mode.unwrap_or(DEFAULT_CODEX_PERMISSION_MODE);
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let is_side_chat = env("HAPPY_SIDE_CHAT").as_deref() == Some("1");
    let fork_thread_env = env("HAPPY_FORK_CODEX_THREAD_ID");
    let mut metadata = Metadata {
        path: cwd_str.clone(),
        host: hostname(),
        version: Some(cfg.cli_version.clone()),
        os: Some(platform().into()),
        machine_id: Some(machine_id.clone()),
        home_dir: home.display().to_string(),
        happy_home_dir: cfg.home_dir.display().to_string(),
        happy_lib_dir: lib_dir.display().to_string(),
        happy_tools_dir: lib_dir.join("tools").join("unpacked").display().to_string(),
        started_from_daemon: Some(opts.started_by_daemon),
        host_pid: Some(std::process::id()),
        started_by: Some(if opts.started_by_daemon { "daemon" } else { "terminal" }.into()),
        lifecycle_state: Some("running".into()),
        lifecycle_state_since: Some(happy_protocol::session::now_ms()),
        flavor: Some("codex".into()),
        sandbox: if sandbox_enabled { Nullable::Value(sandbox.clone().unwrap()) } else { Nullable::Null },
        dangerously_skip_permissions: Nullable::Value(matches!(initial_permission, PermissionMode::Yolo | PermissionMode::BypassPermissions)),
        git_branch: git_branch(&cwd),
        parent_session_id: env("HAPPY_FORKED_FROM_SESSION_ID"),
        forked_from_message_id: env("HAPPY_FORKED_FROM_MESSAGE_ID"),
        is_side_chat: is_side_chat.then_some(true),
        ..Default::default()
    };
    let skill_commands = skills::discover_codex_skill_commands(&cwd, None, &home);
    if !skill_commands.is_empty() {
        metadata.slash_commands = Some(skill_commands.clone());
        metadata.skills = Some(skill_commands);
    }
    let state = AgentState { controlled_by_user: Nullable::Value(false), ..Default::default() };

    // Session: reconnect-in-place or create (offline -> retry until the server is back).
    let reconnect_id = env("HAPPY_RECONNECT_SESSION_ID");
    let session = match (&reconnect_id, env("HAPPY_RECONNECT_ENCRYPTION_KEY"), env("HAPPY_RECONNECT_ENCRYPTION_VARIANT")) {
        (Some(id), Some(k), Some(v)) => {
            let mv = env("HAPPY_RECONNECT_METADATA_VERSION").and_then(|v| v.parse().ok()).unwrap_or(0);
            let av = env("HAPPY_RECONNECT_AGENT_STATE_VERSION").and_then(|v| v.parse().ok()).unwrap_or(0);
            let mut s = session_from_resume(id, &k, &v, metadata.clone(), mv, av).ok_or_else(|| RunError::Api("bad HAPPY_RECONNECT_ENCRYPTION_KEY".into()))?;
            s.seq = env("HAPPY_RECONNECT_SEQ").and_then(|v| v.parse().ok()).unwrap_or(0);
            s.agent_state = Some(state.clone());
            s
        }
        _ => loop {
            match api.get_or_create_session(&uuid::Uuid::new_v4().to_string(), &metadata, Some(&state)).await {
                Ok(Some(s)) => break s,
                Ok(None) => tokio::time::sleep(Duration::from_secs(5)).await,
                Err(e) => return Err(RunError::Api(e.to_string())),
            }
        },
    };
    metadata = session.metadata.clone();
    let enc = json!({
        "encryptionKey": happy_protocol::b64::encode(&session.key.key),
        "encryptionVariant": session.key.variant.as_str(),
        "seq": session.seq, "metadataVersion": session.metadata_version, "agentStateVersion": session.agent_state_version,
    });
    let reconnect_seq = session.seq;
    let (session, mut events) = SessionClient::connect(api.clone(), session);
    let updates = StateUpdates::new(session.clone());
    if reconnect_id.is_some() {
        session.set_last_seq(reconnect_seq);
        session.suppress_next_archive_signal();
        session.skip_existing_messages();
        updates.metadata(|mut m| {
            m.lifecycle_state = Some("running".into());
            m.archived_by = None;
            m
        });
    }
    let _ = happy_client::daemon_control::notify_session_started(&cfg, session.id(), &serde_json::to_value(&metadata).unwrap(), Some(&enc)).await;
    agent_runtime::rpc_common::register(session.rpc(), Some(cwd.clone()), Some(lib_dir.join("tools").join("unpacked")));

    let queue: MessageQueue<CodexEnhancedMode> = MessageQueue::new(hash_codex_enhanced_mode);
    let client = CodexAppServerClient::new(ClientOptions { program: program.clone(), client_version: cfg.cli_version.clone(), sandbox_config: sandbox.clone(), ..Default::default() });
    let permissions = CodexPermissionHandler::new(session.rpc(), updates.clone());
    // Drop requests left in agent state by a previous CLI process that died mid-prompt.
    permissions.reset("Previous CLI process exited before responding");
    let ctx = Arc::new(Ctx {
        api: api.clone(),
        session: session.clone(),
        updates: updates.clone(),
        client: client.clone(),
        permissions,
        pipeline: Mutex::new(CodexEventPipeline::new()),
        mode: Mutex::new(ModeState { permission: initial_permission, initial_permission, explicitly_set: false, model: opts.model.clone().or_else(|| Some(DEFAULT_CODEX_MODEL.into())), effort: opts.effort.or(Some(DEFAULT_CODEX_EFFORT)), append_system_prompt: None }),
        active_turn_permission: Mutex::new(None),
        queue: queue.clone(),
        abort_token: Mutex::new(CancellationToken::new()),
        abort_in_progress: Mutex::new(None),
        should_exit: AtomicBool::new(false),
        happy_home: cfg.home_dir.clone(),
        buffer: MessageBuffer::new(),
    });

    // Exit plumbing.
    let (exit_tx, mut exit_rx) = mpsc::unbounded_channel::<Exit>();

    // Inbound: user messages (serially, attachments first), file attachments.
    {
        let (ctx, queue) = (ctx.clone(), queue.clone());
        let downloads: Arc<Mutex<Vec<tokio::task::JoinHandle<Option<Attachment>>>>> = Default::default();
        tokio::spawn(async move {
            while let Some(ev) = events.recv().await {
                match ev {
                    SessionClientEvent::File(f) => {
                        if let happy_protocol::session::SessionEvent::File { reference, name, mime_type, .. } = f.ev {
                            let c = ctx.session.clone();
                            downloads.lock().unwrap().push(tokio::spawn(async move {
                                let data = c.download_attachment(&reference).await.ok().flatten()?;
                                Some(Attachment { data, mime_type: mime_type.unwrap_or_else(|| "image/jpeg".into()), name })
                            }));
                        }
                    }
                    SessionClientEvent::UserMessage(m) => {
                        let pending: Vec<_> = downloads.lock().unwrap().drain(..).collect();
                        let mut attachments = Vec::new();
                        for d in pending {
                            if let Ok(Some(a)) = d.await {
                                attachments.push(a);
                            }
                        }
                        let mode = ctx.mode.lock().unwrap().apply(m.meta.as_ref());
                        let text = m.content.text;
                        // enqueueCodexUserText: /clear is isolated and drops queued work.
                        let _ = if crate::prompt::is_codex_clear_text(&text) { queue.push_isolate_and_clear(text, mode, attachments) } else { queue.push_with_attachments(text, mode, attachments) };
                    }
                    // The TS Codex runner does not exit on the archive signal (only Claude does).
                    _ => {}
                }
            }
        });
    }

    session.keep_alive(false, "remote");
    let keep_alive = {
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let mut t = tokio::time::interval(Duration::from_secs(2));
            loop {
                t.tick().await;
                ctx.session.keep_alive(ctx.thinking(), "remote");
            }
        })
    };

    {
        let ctx2 = ctx.clone();
        session.rpc().register("abort", move |_| {
            let ctx = ctx2.clone();
            async move {
                ctx.handle_abort().await;
                Ok(Value::Null)
            }
        });
        let tx = exit_tx.clone();
        session.rpc().register("killSession", move |_| {
            let tx = tx.clone();
            async move {
                let _ = tx.send(Exit::Kill);
                Ok(json!({ "success": true, "message": "Killing happy-cli process" }))
            }
        });
        let ctx2 = ctx.clone();
        session.rpc().register("goal-action", move |params| {
            let ctx = ctx2.clone();
            async move {
                let cmd = parse_codex_goal_action_params(&params).ok_or("Unsupported Codex goal action")?;
                let thread = ctx.client.thread_id().ok_or("No active Codex thread")?;
                if !ctx.handle_goal_command(&cmd, &thread).await {
                    return Err("Codex goal actions are not supported by this runtime".into());
                }
                Ok(json!({ "ok": true }))
            }
        });
    }

    // Ink UI (`hasTTY`): None without a terminal on stdin and stdout. Dropping it (every return
    // below) unmounts it and restores cooked mode.
    let tui = {
        let tx = exit_tx.clone();
        AgentDisplay::start(Flavor::Codex, ctx.buffer.clone(), None, move || {
            debug!("[codex]: Exiting agent via Ctrl-C");
            let _ = tx.send(Exit::Display);
        })
    };

    {
        let tx = exit_tx.clone();
        tokio::spawn(async move {
            #[cfg(unix)]
            {
                use tokio::signal::unix::{signal, SignalKind};
                let (mut term, mut int) = (signal(SignalKind::terminate()).unwrap(), signal(SignalKind::interrupt()).unwrap());
                tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
            }
            #[cfg(not(unix))]
            let _ = tokio::signal::ctrl_c().await;
            let _ = tx.send(Exit::Signal);
        });
    }

    {
        let ctx2 = ctx.clone();
        client.set_event_handler(move |msg| {
            debug!("[Codex] event: {msg}");
            if let Some((text, kind)) = display::event_message(&msg) {
                ctx2.buffer.add_message(text, kind);
            }
            let out = ctx2.pipeline.lock().unwrap().handle_event(&msg);
            ctx2.apply(out);
        });
        let ctx2 = ctx.clone();
        client.set_approval_handler(move |req| ctx2.clone().on_approval(req));
    }

    // Happy MCP server (change_title) and its registration with Codex.
    let title_sender = Arc::new(happy_claude::sender::ClaudeSender::new(session.clone()));
    let happy_server = {
        let s = title_sender.clone();
        happy_claude::happy_mcp::HappyMcpServer::start(move |title| {
            s.send(&json!({ "type": "summary", "summary": title, "leafUuid": uuid::Uuid::new_v4().to_string() }));
            Ok(())
        })
        .await
        .map_err(|e| RunError::Api(e.to_string()))?
    };
    let mcp_servers = match &opts.happy_mcp_bridge {
        Some(argv) if !argv.is_empty() => {
            let mut args: Vec<String> = argv[1..].to_vec();
            args.extend(["--url".to_string(), happy_server.url.clone()]);
            json!({ "happy": { "command": argv[0], "args": args } })
        }
        _ => json!({ "happy": { "url": happy_server.url } }),
    };

    let main_loop = {
        let (ctx, client, mcp_servers, cwd_str, resume) = (ctx.clone(), client.clone(), mcp_servers.clone(), cwd_str.clone(), opts.resume_thread_id.clone());
        let fork_id = fork_thread_env.filter(|_| reconnect_id.is_none());
        tokio::spawn(async move {
            let mut first = true;
            let mut append_injected = false;
            client.connect().await?;
            if let Some(tid) = resume {
                // resumeExistingThread
                let r = client.resume_thread(ThreadOptions { thread_id: Some(tid.clone()), cwd: Some(cwd_str.clone()), mcp_servers: Some(mcp_servers.clone()), ..Default::default() }).await.map_err(|e| format!("Failed to resume Codex thread {tid}: {e}"))?;
                let id = r.thread_id.clone();
                ctx.updates.metadata(move |mut m: Metadata| {
                    m.codex_thread_id = Some(id.clone());
                    m
                });
                ctx.buffer.add_message(display::resumed_thread(&r.thread_id), MsgType::Status);
                if !is_side_chat {
                    ctx.message(&format!("Resumed Codex thread {}", r.thread_id));
                }
                first = false;
                append_injected = true;
            }
            if let Some(fid) = fork_id {
                // Side chats keep the forked context in the model but start with an empty UI.
                if !is_side_chat {
                    match client.read_thread(&fid, true).await {
                        Ok(r) => {
                            let s = ctx.session.clone();
                            let envs = crate::backfill::build_codex_thread_backfill_envelopes(&r["thread"], |a, o| {
                                let s = s.clone();
                                async move { s.upload_attachment(&a.name, &a.mime_type, &a.data, o).await.map_err(|e| e.to_string()) }
                            })
                            .await;
                            debug!("[CODEX FORK BACKFILL] replayed {} envelopes", envs.len());
                            ctx.session.send_envelopes(envs);
                        }
                        Err(e) => debug!("[CODEX FORK BACKFILL] failed to read thread {fid}: {e}"),
                    }
                }
                ctx.updates.metadata(move |mut m: Metadata| {
                    m.codex_thread_id = Some(fid.clone());
                    m
                });
            }

            while !ctx.should_exit.load(Ordering::SeqCst) {
                let token = ctx.abort_token.lock().unwrap().clone();
                let Some(batch) = ctx.queue.next_batch(Some(&token)).await else {
                    if token.is_cancelled() && !ctx.should_exit.load(Ordering::SeqCst) {
                        continue; // abort while idle
                    }
                    break;
                };
                if crate::prompt::is_codex_clear_text(&batch.message) {
                    ctx.client.clear_thread_state();
                    ctx.permissions.reset("Session reset");
                    let out = ctx.pipeline.lock().unwrap().clear();
                    ctx.apply(out);
                    append_injected = false;
                    ctx.buffer.add_message("Context was reset", MsgType::Status);
                    ctx.message("Context was reset");
                    ctx.updates.metadata(|mut m: Metadata| {
                        m.codex_thread_id = None;
                        m
                    });
                    ctx.emit_ready_if_idle();
                    continue;
                }
                if !session_mappers::js::trim(&batch.message).is_empty() {
                    ctx.buffer.add_message(batch.message.clone(), MsgType::User);
                }
                if let Err(e) = ctx.run_turn(&batch, &cwd_str, &mcp_servers, &mut first, &mut append_injected).await {
                    debug!("[Codex] error in codex session: {e}");
                    ctx.buffer.add_message("Process exited unexpectedly", MsgType::Status);
                    ctx.message("Process exited unexpectedly");
                }
                // finally
                ctx.permissions.reset("Session reset");
                let out = ctx.pipeline.lock().unwrap().finish_turn();
                ctx.apply(out);
                *ctx.active_turn_permission.lock().unwrap() = None;
                ctx.emit_ready_if_idle();
            }
            Ok::<(), String>(())
        })
    };

    let (kill, loop_result) = tokio::select! {
        r = exit_rx.recv() => (r, None),
        r = main_loop => (None, Some(r.unwrap_or_else(|e| Err(e.to_string())))),
    };
    ctx.should_exit.store(true, Ordering::SeqCst);
    if kill == Some(Exit::Display) {
        ctx.handle_abort().await;
    }
    if kill == Some(Exit::Kill) {
        // handleKillSession
        ctx.handle_abort().await;
        ctx.updates.metadata(|mut m: Metadata| {
            m.lifecycle_state = Some("archived".into());
            m.lifecycle_state_since = Some(happy_protocol::session::now_ms());
            m.archived_by = Some("cli".into());
            m.archive_reason = Some("User terminated".into());
            m
        });
    }
    ctx.queue.close();
    let _ = tokio::time::timeout(Duration::from_secs(10), ctx.updates.settle()).await;
    session.send_session_death();
    session.flush().await;
    session.close().await;
    client.disconnect().await;
    happy_server.stop();
    // Clean up ink UI: unmount + setRawMode(false), then messageBuffer.clear().
    if let Some(t) = tui {
        t.stop();
    }
    ctx.buffer.clear();
    keep_alive.abort();
    match loop_result {
        Some(Err(e)) => Err(RunError::Codex(e)),
        _ => Ok(0),
    }
}
