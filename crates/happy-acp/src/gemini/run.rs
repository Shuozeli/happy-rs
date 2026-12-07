//! `gemini/runGemini.ts`: `happy gemini` — Gemini CLI over ACP served as a Happy session using the
//! legacy ACP agent-message format (`sendAgentMessage('gemini', ...)`: `task_started`, `tool-call`,
//! `tool-result`, `thinking`, accumulated `message`, `task_complete`, ...).
//!
//! The Ink `GeminiDisplay` is [`happy_tui::AgentDisplay`] fed by a [`MessageBuffer`]; what goes
//! into the buffer is in [`super::display`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_runtime::queue::MessageQueue;
use happy_client::push::NotificationKind;
use happy_client::session::SessionClientEvent;
use happy_client::{ApiClient, Config, SessionClient};
use happy_protocol::djson::{hash_object, HashEncoding};
use happy_protocol::messages::LegacyEvent;
use happy_protocol::state::PermissionMode;
use happy_protocol::Nullable;
use serde::Serialize;
use serde_json::{json, Map, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::config::{
    decode_jwt_payload, initial_gemini_model, read_gemini_local_config_at,
    save_gemini_model_to_config, GeminiPaths, ModelChoice, CHANGE_TITLE_INSTRUCTION,
};
use super::display::{self as ui, BufOp};
use super::utils::{
    format_options_xml, has_incomplete_options, parse_options_from_text, quota_reset_parts,
    uuid_gen, ConversationHistory, DiffProcessor, ReasoningProcessor,
};
use super::{create_gemini_backend, GeminiBackendOptions};
use crate::backend::{AcpBackend, AcpPermissionHandler, McpServerSpec};
use crate::jsonrpc::AcpError;
use crate::message::{AgentMessage, AgentStatus};
use crate::permission::{Flavor, PermissionHandler};
use crate::runtime::{self, CommonOptions, RunError};
use happy_tui::{AgentDisplay, MessageBuffer, MsgType};

pub const PROVIDER: &str = "gemini";

/// Options for [`run_gemini`] (`runGemini({credentials, startedBy})`).
#[derive(Debug, Clone, Default)]
pub struct GeminiRunOptions {
    pub common: CommonOptions,
    /// `gemini` executable (default `gemini` on PATH).
    pub gemini_command: Option<String>,
    /// Home directory holding `.gemini/` (default: the user's home).
    pub gemini_home: Option<std::path::PathBuf>,
}

/// `GeminiMode`.
#[derive(Debug, Clone, PartialEq)]
pub struct GeminiMode {
    pub permission_mode: PermissionMode,
    pub model: Option<String>,
    pub original_user_message: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ModeHash<'a> {
    permission_mode: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
}

fn mode_hash(m: &GeminiMode) -> String {
    hash_object(
        &ModeHash {
            permission_mode: m.permission_mode.as_str(),
            model: m.model.as_deref(),
        },
        HashEncoding::Hex,
    )
}

/// Turn state shared between the backend listener and the main loop.
#[derive(Default)]
struct Turn {
    accumulated: String,
    in_progress: bool,
    had_tool_call: bool,
    change_title_completed: bool,
    task_started_sent: bool,
}

struct Shared {
    client: SessionClient,
    api: ApiClient,
    thinking: AtomicBool,
    should_exit: AtomicBool,
    turn: Mutex<Turn>,
    reasoning: Mutex<ReasoningProcessor>,
    diffs: Mutex<DiffProcessor>,
    queue: MessageQueue<GeminiMode>,
    abort: Mutex<CancellationToken>,
    backend: Mutex<Option<AcpBackend>>,
    acp_session_id: Mutex<Option<String>>,
    displayed_model: Mutex<Option<String>>,
    paths: GeminiPaths,
    /// The Ink `messageBuffer`.
    buffer: MessageBuffer,
    /// TS `hasTTY` (the display is up).
    has_tty: AtomicBool,
}

fn uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

impl Shared {
    fn send(&self, data: Value) {
        self.client.send_agent_message(PROVIDER, data);
    }

    fn send_all(&self, msgs: Vec<Value>) {
        for m in msgs {
            self.send(m);
        }
    }

    fn keep_alive(&self) {
        self.client
            .keep_alive(self.thinking.load(Ordering::SeqCst), "remote");
    }

    /// `sendReady`.
    fn send_ready(&self) {
        self.client.send_session_event(LegacyEvent::Ready {});
        let mut data = Map::new();
        data.insert("sessionId".into(), json!(self.client.id()));
        data.insert("type".into(), json!("ready"));
        data.insert("provider".into(), json!(PROVIDER));
        self.api.send_session_notification(
            NotificationKind::Done,
            Some(&self.client.metadata()),
            data,
        );
    }

    /// `emitReadyIfIdle`.
    fn emit_ready_if_idle(&self) -> bool {
        if self.should_exit.load(Ordering::SeqCst)
            || self.thinking.load(Ordering::SeqCst)
            || self.turn.lock().unwrap().in_progress
            || !self.queue.is_empty()
        {
            return false;
        }
        self.send_ready();
        true
    }

    fn ui(&self, op: BufOp) {
        op.apply(&self.buffer);
    }

    /// `updateDisplayedModel(model, saveToConfig)`.
    fn update_displayed_model(&self, model: &str, save: bool) {
        let old = self
            .displayed_model
            .lock()
            .unwrap()
            .replace(model.to_owned());
        if save {
            save_gemini_model_to_config(&self.paths, model);
        }
        if let Some(op) =
            ui::model_marker(self.has_tty.load(Ordering::SeqCst), old.as_deref(), model)
        {
            self.ui(op);
        }
    }

    /// `setupGeminiMessageHandler` listener.
    fn on_message(&self, msg: &AgentMessage) {
        let in_progress = self.turn.lock().unwrap().in_progress;
        for op in ui::message_ops(msg, in_progress) {
            self.ui(op);
        }
        match msg {
            AgentMessage::ModelOutput {
                text_delta: Some(d),
                ..
            } if !d.is_empty() => {
                let mut t = self.turn.lock().unwrap();
                t.in_progress = true;
                t.accumulated.push_str(d);
            }
            AgentMessage::ModelOutput { .. } => {}
            AgentMessage::Status { status, detail } => {
                crate::debug!(
                    "[gemini] Status changed: {}{}",
                    status.as_str(),
                    detail
                        .as_deref()
                        .map(|d| format!(" - {d}"))
                        .unwrap_or_default()
                );
                if *status == AgentStatus::Error {
                    self.send(json!({"type": "turn_aborted", "id": uuid()}));
                }
                match status {
                    AgentStatus::Running => {
                        self.thinking.store(true, Ordering::SeqCst);
                        self.keep_alive();
                        let first = {
                            let mut t = self.turn.lock().unwrap();
                            !std::mem::replace(&mut t.task_started_sent, true)
                        };
                        if first {
                            self.send(json!({"type": "task_started", "id": uuid()}));
                        }
                    }
                    AgentStatus::Idle | AgentStatus::Stopped => {
                        let (_, msgs) = self.reasoning.lock().unwrap().complete();
                        self.send_all(msgs);
                    }
                    AgentStatus::Error => {
                        self.thinking.store(false, Ordering::SeqCst);
                        self.keep_alive();
                        {
                            let mut t = self.turn.lock().unwrap();
                            t.accumulated.clear();
                            t.in_progress = false;
                        }
                        let error_message = ui::status_error_message(detail.as_deref());
                        self.send(json!({"type": "message", "message": format!("Error: {error_message}")}));
                    }
                    AgentStatus::Starting => {}
                }
            }
            AgentMessage::ToolCall {
                tool_name,
                args,
                call_id,
            } => {
                self.turn.lock().unwrap().had_tool_call = true;
                crate::debug!("[gemini] Tool call received: {tool_name} ({call_id})");
                self.send(json!({"type": "tool-call", "name": tool_name, "callId": call_id, "input": args, "id": uuid()}));
            }
            AgentMessage::ToolResult {
                tool_name,
                result,
                call_id,
            } => {
                if tool_name == "change_title"
                    || call_id.contains("change_title")
                    || tool_name == "happy__change_title"
                {
                    self.turn.lock().unwrap().change_title_completed = true;
                }
                let is_error = matches!(result, Some(Value::Object(o)) if o.contains_key("error"));
                if !is_error {
                    let msgs = self.diffs.lock().unwrap().process_tool_result(
                        tool_name,
                        result.as_ref(),
                        call_id,
                    );
                    self.send_all(msgs);
                }
                let mut m = Map::new();
                m.insert("type".into(), json!("tool-result"));
                m.insert("callId".into(), json!(call_id));
                if let Some(r) = result {
                    m.insert("output".into(), r.clone());
                }
                m.insert("id".into(), json!(uuid()));
                self.send(Value::Object(m));
            }
            AgentMessage::FsEdit {
                description,
                diff,
                path,
            } => {
                let msgs = self.diffs.lock().unwrap().process_fs_edit(
                    path.as_deref().unwrap_or_default(),
                    Some(description),
                    diff.as_deref(),
                );
                self.send_all(msgs);
                let mut m = json!({"type": "file-edit", "description": description, "filePath": path.clone().filter(|p| !p.is_empty()).unwrap_or_else(|| "unknown".into()), "id": uuid()});
                if let Some(d) = diff {
                    m["diff"] = json!(d);
                }
                self.send(m);
            }
            AgentMessage::TokenCount(rest) => {
                // `{type: 'token_count', ...msg, id}`: the spread's `type` wins.
                let mut m = Map::new();
                m.insert("type".into(), json!("token-count"));
                for (k, v) in rest {
                    m.insert(k.clone(), v.clone());
                }
                m.insert("id".into(), json!(uuid()));
                self.send(Value::Object(m));
            }
            AgentMessage::TerminalOutput { data } => {
                self.send(json!({"type": "terminal-output", "data": data, "callId": uuid()}))
            }
            AgentMessage::PermissionRequest {
                id,
                reason,
                payload,
            } => {
                let payload = if session_mappers::js::truthy(Some(payload)) {
                    payload.clone()
                } else {
                    json!({})
                };
                let pick =
                    |v: Option<&Value>| v.filter(|x| session_mappers::js::truthy(Some(x))).cloned();
                let reason_v = Some(json!(reason)).filter(|_| !reason.is_empty());
                let tool_name = pick(payload.get("toolName"))
                    .or(reason_v.clone())
                    .unwrap_or_else(|| json!("unknown"));
                let description = reason_v
                    .or_else(|| pick(payload.get("toolName")))
                    .unwrap_or_else(|| json!(""));
                self.send(json!({"type": "permission-request", "permissionId": id, "toolName": tool_name, "description": description, "options": payload}));
            }
            AgentMessage::ExecApprovalRequest { call_id, rest } => {
                let cid = if call_id.is_empty() {
                    rest.get("callId")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(uuid)
                } else {
                    call_id.clone()
                };
                self.ui(ui::exec_approval(&cid));
                self.send(json!({"type": "tool-call", "name": "GeminiBash", "callId": cid, "input": rest, "id": uuid()}));
            }
            AgentMessage::PatchApplyBegin {
                call_id,
                auto_approved,
                changes,
            } => {
                let mut input = Map::new();
                if let Some(a) = auto_approved {
                    input.insert("auto_approved".into(), json!(a));
                }
                input.insert("changes".into(), Value::Object(changes.clone()));
                self.send(json!({"type": "tool-call", "name": "GeminiPatch", "callId": if call_id.is_empty() { uuid() } else { call_id.clone() }, "input": input, "id": uuid()}));
            }
            AgentMessage::PatchApplyEnd {
                call_id,
                stdout,
                stderr,
                success,
            } => {
                let mut out = Map::new();
                if let Some(s) = stdout {
                    out.insert("stdout".into(), json!(s));
                }
                if let Some(s) = stderr {
                    out.insert("stderr".into(), json!(s));
                }
                out.insert("success".into(), json!(success));
                self.send(json!({"type": "tool-result", "callId": if call_id.is_empty() { uuid() } else { call_id.clone() }, "output": out, "id": uuid()}));
            }
            AgentMessage::Event { name, payload } if name == "thinking" => {
                let text = match payload {
                    Value::Object(o) if o.contains_key("text") => match &o["text"] {
                        Value::String(s) => s.clone(),
                        v if !session_mappers::js::truthy(Some(v)) => String::new(),
                        v => v.to_string(),
                    },
                    _ => String::new(),
                };
                if !text.is_empty() {
                    let msgs = self.reasoning.lock().unwrap().process_chunk(&text);
                    self.send_all(msgs);
                    if let Some(op) = ui::thinking(&text) {
                        self.ui(op);
                    }
                }
                self.send(json!({"type": "thinking", "text": text}));
            }
            _ => {}
        }
    }
}

/// `handleAbort`.
async fn handle_abort(sh: &Shared) {
    crate::debug!("[Gemini] Abort requested - stopping current task");
    sh.send(json!({"type": "turn_aborted", "id": uuid()}));
    let msgs = sh.reasoning.lock().unwrap().abort();
    sh.send_all(msgs);
    sh.diffs.lock().unwrap().reset();
    let old = std::mem::take(&mut *sh.abort.lock().unwrap());
    old.cancel();
    sh.queue.reset();
    let backend = sh.backend.lock().unwrap().clone();
    let sid = sh.acp_session_id.lock().unwrap().clone();
    if let (Some(b), Some(s)) = (backend, sid) {
        b.cancel(&s).await;
    }
}

fn model_choice(model: &Option<String>) -> ModelChoice {
    match model {
        None => ModelChoice::Unset,
        Some(m) if m.is_empty() => ModelChoice::Reset,
        Some(m) => ModelChoice::Explicit(m.clone()),
    }
}

/// `errorDetails` (`err.data?.details || err.details || err.message || ''`).
fn error_details(e: &AcpError) -> String {
    match e {
        AcpError::Rpc { message, data, .. } => {
            let d = data
                .as_ref()
                .and_then(|d| d.get("details"))
                .filter(|v| session_mappers::js::truthy(Some(v)));
            match d {
                Some(Value::String(s)) => s.clone(),
                Some(v) => v.to_string(),
                None => message.clone(),
            }
        }
        other => other.message(),
    }
}

fn error_code(e: &AcpError) -> Option<i64> {
    match e {
        AcpError::Rpc { code, .. } => Some(*code),
        _ => None,
    }
}

/// The catch-block mapping from a failed turn to the user-facing message.
pub fn map_turn_error(e: &AcpError, displayed_model: Option<&str>) -> String {
    let (details, message, string) = match e {
        AcpError::Rpc { message, data, .. } => {
            let d = match data
                .as_ref()
                .and_then(|d| d.get("details"))
                .filter(|v| session_mappers::js::truthy(Some(v)))
            {
                Some(Value::String(s)) => s.clone(),
                Some(v) => v.to_string(),
                None => String::new(),
            };
            (d, message.clone(), "[object Object]".to_owned())
        }
        other => (
            String::new(),
            other.message(),
            format!("Error: {}", other.message()),
        ),
    };
    let code = error_code(e).filter(|c| *c != 0);
    let all = |w: &str| details.contains(w) || message.contains(w) || string.contains(w);
    if code == Some(404)
        || details.contains("notFound")
        || details.contains("404")
        || message.contains("not found")
        || message.contains("404")
    {
        return format!("Model \"{}\" not found. Available models: gemini-2.5-pro, gemini-2.5-flash, gemini-2.5-flash-lite", displayed_model.unwrap_or("gemini-2.5-pro"));
    }
    if code == Some(-32603)
        || details.contains("empty response")
        || details.contains("Model stream ended")
    {
        return "Gemini API returned empty response after retries. This is a temporary issue - please try again.".into();
    }
    if code == Some(429)
        || all("429")
        || details.contains("rateLimitExceeded")
        || details.contains("RESOURCE_EXHAUSTED")
        || message.contains("Rate limit exceeded")
        || message.contains("Resource exhausted")
        || string.contains("rateLimitExceeded")
        || string.contains("RESOURCE_EXHAUSTED")
    {
        return "Gemini API rate limit exceeded. Please wait a moment and try again. The API will retry automatically.".into();
    }
    if all("quota") || details.contains("exhausted") || details.contains("capacity") {
        let reset = quota_reset_parts(&format!("{details}{message}{string}"))
            .map(|p| format!(" Quota resets in {p}."))
            .unwrap_or_default();
        return format!("Gemini quota exceeded.{reset} Try using a different model (gemini-2.5-flash-lite) or wait for quota reset.");
    }
    if message.contains("Authentication required")
        || details.contains("Authentication required")
        || code == Some(-32000)
    {
        return "Authentication required. For Google Workspace accounts, you need to set a Google Cloud Project:\n  happy gemini project set <your-project-id>\nOr use a different Google account: happy connect gemini\nGuide: https://goo.gle/gemini-cli-auth-docs#workspace-gca".into();
    }
    // `Object.keys(error).length === 0`: plain `Error`s have no enumerable keys; spawn errors
    // (code/errno/syscall) and JSON-RPC error objects do.
    let has_keys = matches!(
        e,
        AcpError::Rpc { .. } | AcpError::Error { code: Some(_), .. }
    );
    if !has_keys {
        return "Failed to start Gemini. Is \"gemini\" CLI installed? Run: npm install -g @google/gemini-cli".into();
    }
    if !message.is_empty() {
        return if details.is_empty() { message } else { details };
    }
    "Process error occurred".into()
}

/// `runGemini`. Returns the process exit code.
pub async fn run_gemini(cfg: Config, opts: GeminiRunOptions) -> Result<i32, RunError> {
    crate::logger::init(&cfg.logs_dir());
    let paths = opts
        .gemini_home
        .clone()
        .map(|home| GeminiPaths { home })
        .unwrap_or_default();
    let boot = runtime::bootstrap_with(&cfg, PROVIDER, &opts.common, |api| async move {
        // Cloud token from `happy connect gemini`.
        let mut cloud_token = None;
        let mut email = None;
        match api.get_vendor_token("gemini").await {
            Ok(Some(v)) => {
                if let Some(t) = v["oauth"]["access_token"]
                    .as_str()
                    .filter(|t| !t.is_empty())
                {
                    cloud_token = Some(t.to_owned());
                    if let Some(id) = v["oauth"]["id_token"].as_str().filter(|t| !t.is_empty()) {
                        email = decode_jwt_payload(id).and_then(|p| {
                            p["email"]
                                .as_str()
                                .filter(|e| !e.is_empty())
                                .map(str::to_owned)
                        });
                    }
                }
            }
            Ok(None) => {}
            Err(e) => crate::debug!("[Gemini] Failed to fetch cloud token: {e}"),
        }
        (cloud_token, email)
    })
    .await?;
    let (cloud_token, current_user_email) = boot.extra;
    let boot = boot.boot;
    let client = boot.client.clone();
    let queue: MessageQueue<GeminiMode> = MessageQueue::new(mode_hash);
    let sh = Arc::new(Shared {
        client: client.clone(),
        api: boot.api.clone(),
        thinking: AtomicBool::new(false),
        should_exit: AtomicBool::new(false),
        turn: Default::default(),
        reasoning: Mutex::new(ReasoningProcessor::gemini(uuid_gen())),
        diffs: Mutex::new(DiffProcessor::new(uuid_gen())),
        queue: queue.clone(),
        abort: Mutex::new(CancellationToken::new()),
        backend: Mutex::new(None),
        acp_session_id: Mutex::new(None),
        displayed_model: Mutex::new(None),
        paths: paths.clone(),
        buffer: MessageBuffer::new(),
        has_tty: AtomicBool::new(false),
    });
    let history = Arc::new(Mutex::new(ConversationHistory::new(20, 50_000)));
    let local = read_gemini_local_config_at(&paths, true);
    *sh.displayed_model.lock().unwrap() = Some(initial_gemini_model(&local));

    client.keep_alive(false, "remote");
    let keep_alive = {
        let sh = sh.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                sh.keep_alive();
            }
        })
    };

    let happy_server = runtime::start_happy_server(&client).await?;
    let mcp: McpServerSpec =
        runtime::happy_mcp_spec(&happy_server.url, opts.common.mcp_bridge.as_ref());
    let perms = PermissionHandler::new(client.clone(), "[Gemini]", Flavor::Gemini);

    // Kill / abort / signals.
    let (exit_tx, mut exit_rx) = mpsc::unbounded_channel::<i32>();
    {
        let sh = sh.clone();
        client.rpc().register("abort", move |_| {
            let sh = sh.clone();
            async move {
                handle_abort(&sh).await;
                Ok(Value::Null)
            }
        });
    }
    {
        let (sh, tx) = (sh.clone(), exit_tx.clone());
        client.rpc().register("killSession", move |_| {
            let (sh, tx) = (sh.clone(), tx.clone());
            tokio::spawn(async move {
                crate::debug!("[Gemini] Kill session requested - terminating process");
                handle_abort(&sh).await;
                sh.client
                    .update_metadata(|mut m| {
                        m.lifecycle_state = Some("archived".into());
                        m.lifecycle_state_since = Some(happy_protocol::session::now_ms());
                        m.archived_by = Some("cli".into());
                        m.archive_reason = Some("User terminated".into());
                        m
                    })
                    .await;
                let _ = tx.send(0);
            });
            async { Ok(json!({"success": true, "message": "Killing happy-cli process"})) }
        });
    }
    let signal_task = {
        let sh = sh.clone();
        tokio::spawn(async move {
            runtime::termination_signal().await;
            sh.should_exit.store(true, Ordering::SeqCst);
            handle_abort(&sh).await;
        })
    };

    // Ink UI (`hasTTY`). Dropping it (every return below) unmounts it and restores cooked mode.
    let tui = {
        let initial_model = sh.displayed_model.lock().unwrap().clone();
        let (sh, rt) = (sh.clone(), tokio::runtime::Handle::current());
        AgentDisplay::start(
            happy_tui::Flavor::Gemini,
            sh.buffer.clone(),
            initial_model,
            move || {
                // onExit: `shouldExit = true; await handleAbort()`.
                crate::debug!("[gemini]: Exiting agent via Ctrl-C");
                let sh = sh.clone();
                rt.spawn(async move {
                    sh.should_exit.store(true, Ordering::SeqCst);
                    handle_abort(&sh).await;
                });
            },
        )
    };
    if tui.is_some() {
        sh.has_tty.store(true, Ordering::SeqCst);
        // Initial model so the status bar is right from the start.
        let initial = sh
            .displayed_model
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| "gemini-2.5-pro".into());
        sh.buffer
            .add_message(format!("[MODEL:{initial}]"), MsgType::System);
    }

    // session.onUserMessage
    let mut events = boot.events;
    let events_task = {
        let (sh, perms, history) = (sh.clone(), perms.clone(), history.clone());
        tokio::spawn(async move {
            let mut current_permission: Option<PermissionMode> = None;
            let mut current_model: Option<String> = None;
            let mut is_first = true;
            while let Some(ev) = events.recv().await {
                let SessionClientEvent::UserMessage(m) = ev else {
                    continue;
                };
                let meta = m.meta.clone().unwrap_or_default();
                let mut message_permission = current_permission;
                if let Some(p) = meta.permission_mode.as_deref().filter(|p| !p.is_empty()) {
                    match PermissionMode::parse(p).filter(|p| {
                        matches!(
                            p,
                            PermissionMode::Default
                                | PermissionMode::ReadOnly
                                | PermissionMode::SafeYolo
                                | PermissionMode::Yolo
                        )
                    }) {
                        Some(pm) => {
                            message_permission = Some(pm);
                            current_permission = Some(pm);
                            perms.set_permission_mode(pm);
                        }
                        None => crate::debug!("[Gemini] Invalid permission mode received: {p}"),
                    }
                }
                if current_permission.is_none() {
                    current_permission = Some(PermissionMode::Default);
                    perms.set_permission_mode(PermissionMode::Default);
                }
                let mut message_model = current_model.clone();
                match &meta.model {
                    Nullable::Null => {
                        message_model = None;
                        current_model = None;
                    }
                    Nullable::Value(v) if !v.is_empty() => {
                        let previous = current_model.clone();
                        message_model = Some(v.clone());
                        current_model = Some(v.clone());
                        if previous.as_deref() != Some(v) {
                            sh.update_displayed_model(v, true);
                            sh.buffer
                                .add_message(format!("Model changed to: {v}"), MsgType::System);
                            crate::debug!("[Gemini] Model changed from {previous:?} to {v}");
                        }
                    }
                    _ => {}
                }
                let original = m.content.text.clone();
                let mut full = original.clone();
                if let (true, Nullable::Value(asp)) = (is_first, &meta.append_system_prompt) {
                    if !asp.is_empty() {
                        full = format!("{asp}\n\n{original}\n\n{CHANGE_TITLE_INSTRUCTION}");
                        is_first = false;
                    }
                }
                let mode = GeminiMode {
                    permission_mode: message_permission.unwrap_or(PermissionMode::Default),
                    model: message_model,
                    original_user_message: Some(original.clone()),
                };
                let _ = sh.queue.push(full, mode);
                history.lock().unwrap().add_user_message(&original);
            }
        })
    };

    let ctx = LoopCtx {
        sh: sh.clone(),
        perms: perms.clone(),
        history,
        cloud_token,
        current_user_email,
        mcp,
        cwd: boot.cwd.clone(),
        command: opts.gemini_command.clone(),
        client_version: cfg.cli_version.clone(),
        paths,
    };
    let result = tokio::select! {
        r = main_loop(&ctx) => r.map(|_| 0),
        code = exit_rx.recv() => Ok(code.unwrap_or(0)),
    };

    // finally
    keep_alive.abort();
    signal_task.abort();
    events_task.abort();
    perms.flush().await;
    client.send_session_death();
    client.flush().await;
    client.close().await;
    let backend = sh.backend.lock().unwrap().take();
    if let Some(b) = backend {
        b.dispose().await;
    }
    happy_server.stop();
    // Clean up ink UI: setRawMode(false) + unmount, then messageBuffer.clear().
    if let Some(t) = tui {
        t.stop();
    }
    sh.buffer.clear();
    result
}

struct LoopCtx {
    sh: Arc<Shared>,
    perms: Arc<PermissionHandler>,
    history: Arc<Mutex<ConversationHistory>>,
    cloud_token: Option<String>,
    current_user_email: Option<String>,
    mcp: McpServerSpec,
    cwd: std::path::PathBuf,
    command: Option<String>,
    client_version: String,
    paths: GeminiPaths,
}

impl LoopCtx {
    fn create_backend(&self, model: &Option<String>) -> (AcpBackend, String) {
        let r = create_gemini_backend(GeminiBackendOptions {
            cwd: self.cwd.clone(),
            cloud_token: self.cloud_token.clone(),
            current_user_email: self.current_user_email.clone(),
            model: Some(model_choice(model)),
            mcp_servers: vec![self.mcp.clone()],
            permission_handler: Some(self.perms.clone() as Arc<dyn AcpPermissionHandler>),
            command: self.command.clone(),
            client_version: self.client_version.clone(),
            local_config: Some(read_gemini_local_config_at(&self.paths, true)),
            ..Default::default()
        });
        let sh = self.sh.clone();
        r.backend.on_message(move |m| sh.on_message(m));
        crate::debug!(
            "[gemini] Backend created, model will be: {} (from {})",
            r.model,
            r.model_source
        );
        (r.backend, r.model)
    }
}

/// `updateDisplayedModel(model, false)`.
fn update_displayed_model(sh: &Shared, model: &str) {
    sh.update_displayed_model(model, false);
}

async fn main_loop(c: &LoopCtx) -> Result<(), RunError> {
    let sh = &c.sh;
    let mut first = true;
    let mut was_session_created = false;
    let mut current_mode_hash: Option<String> = None;
    while !sh.should_exit.load(Ordering::SeqCst) {
        let token = sh.abort.lock().unwrap().clone();
        let Some(message) = sh.queue.next_batch(Some(&token)).await else {
            if token.is_cancelled() && !sh.should_exit.load(Ordering::SeqCst) {
                continue;
            }
            break;
        };
        let mut inject_history = false;
        if was_session_created
            && current_mode_hash
                .as_ref()
                .is_some_and(|h| *h != message.hash)
        {
            crate::debug!("[Gemini] Mode changed – restarting Gemini session");
            let size = {
                let h = c.history.lock().unwrap();
                h.has_history().then(|| h.size())
            };
            inject_history = size.is_some();
            for op in ui::mode_change(size) {
                sh.ui(op);
            }
            c.perms.reset("Session reset");
            let msgs = sh.reasoning.lock().unwrap().abort();
            sh.send_all(msgs);
            let old = sh.backend.lock().unwrap().take();
            if let Some(b) = old {
                b.dispose().await;
            }
            let (backend, model) = c.create_backend(&message.mode.model);
            *sh.backend.lock().unwrap() = Some(backend.clone());
            c.history
                .lock()
                .unwrap()
                .set_current_model(Some(model.clone()));
            backend
                .start_session(None)
                .await
                .map_err(|e| RunError::Agent(e.message()))?;
            *sh.acp_session_id.lock().unwrap() = backend.acp_session_id();
            update_displayed_model(sh, &model);
            c.perms.set_permission_mode(message.mode.permission_mode);
            was_session_created = true;
            first = false;
        }
        current_mode_hash = Some(message.hash.clone());
        // Show only the original user message, not the full prompt with the system prompt.
        let to_show = message
            .mode
            .original_user_message
            .clone()
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| message.message.clone());
        sh.buffer.add_message(to_show, MsgType::User);

        let turn = async {
            if first || !was_session_created {
                let existing = sh.backend.lock().unwrap().clone();
                let backend = match existing {
                    Some(b) => b,
                    None => {
                        let (b, model) = c.create_backend(&message.mode.model);
                        *sh.backend.lock().unwrap() = Some(b.clone());
                        update_displayed_model(sh, &model);
                        c.history.lock().unwrap().set_current_model(Some(model));
                        b
                    }
                };
                if sh.acp_session_id.lock().unwrap().is_none() {
                    c.perms.set_permission_mode(message.mode.permission_mode);
                    backend.start_session(None).await?;
                    *sh.acp_session_id.lock().unwrap() = backend.acp_session_id();
                    was_session_created = true;
                    current_mode_hash = Some(message.hash.clone());
                }
            }
            let sid = sh
                .acp_session_id
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| AcpError::msg("ACP session not started"))?;
            {
                let mut t = sh.turn.lock().unwrap();
                t.accumulated.clear();
                t.in_progress = false;
                t.had_tool_call = false;
                t.task_started_sent = false;
                t.change_title_completed = false;
            }
            let backend = sh
                .backend
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| AcpError::msg("Gemini backend or session not initialized"))?;
            let mut prompt = message.message.clone();
            if inject_history {
                let h = c.history.lock().unwrap();
                if h.has_history() {
                    prompt = h.context_for_new_session() + &prompt;
                }
            }
            const MAX_RETRIES: u32 = 3;
            for attempt in 1..=MAX_RETRIES {
                let r = async {
                    backend.send_prompt(&sid, &prompt).await?;
                    backend.wait_for_response_complete(120_000).await
                }
                .await;
                let Err(e) = r else { break };
                let details = error_details(&e);
                if details.contains("exhausted")
                    || details.contains("quota")
                    || details.contains("capacity")
                {
                    let reset = quota_reset_parts(&details)
                        .map(|p| format!(" Quota resets in {p}."))
                        .unwrap_or_default();
                    let quota_msg = format!("Gemini quota exceeded.{reset} Try using a different model (gemini-2.5-flash-lite) or wait for quota reset.");
                    sh.buffer.add_message(quota_msg.clone(), MsgType::Status);
                    sh.send(json!({"type": "message", "message": quota_msg}));
                    return Err(e);
                }
                let retryable = details.contains("empty response")
                    || details.contains("Model stream ended")
                    || error_code(&e) == Some(-32603);
                if retryable && attempt < MAX_RETRIES {
                    crate::debug!(
                        "[gemini] Retryable error on attempt {attempt}/{MAX_RETRIES}: {details}"
                    );
                    sh.buffer.add_message(
                        format!(
                            "Gemini returned empty response, retrying ({attempt}/{MAX_RETRIES})..."
                        ),
                        MsgType::Status,
                    );
                    tokio::time::sleep(Duration::from_millis(2000 * attempt as u64)).await;
                    continue;
                }
                return Err(e);
            }
            Ok::<(), AcpError>(())
        };
        match turn.await {
            Ok(()) => first = false,
            Err(e) => {
                crate::debug!("[gemini] Error in gemini session: {e}");
                let displayed = sh.displayed_model.lock().unwrap().clone();
                let error_msg = map_turn_error(&e, displayed.as_deref());
                sh.buffer.add_message(error_msg.clone(), MsgType::Status);
                sh.send(json!({"type": "message", "message": error_msg}));
            }
        }
        // finally
        c.perms.reset("Session reset");
        let msgs = sh.reasoning.lock().unwrap().abort();
        sh.send_all(msgs);
        sh.diffs.lock().unwrap().reset();
        let accumulated = sh.turn.lock().unwrap().accumulated.clone();
        if !session_mappers::js::trim(&accumulated).is_empty() {
            let (text, options) = parse_options_from_text(&accumulated);
            c.history.lock().unwrap().add_assistant_message(&text);
            let mut final_text = text.clone();
            if !options.is_empty() {
                final_text.push_str(&format_options_xml(&options));
            } else if has_incomplete_options(&accumulated) {
                crate::debug!("[gemini] Warning: Incomplete options block detected");
            }
            let mut payload = json!({"type": "message", "message": final_text, "id": uuid()});
            if !options.is_empty() {
                payload["options"] = json!(options);
            }
            sh.send(payload);
            let mut t = sh.turn.lock().unwrap();
            t.accumulated.clear();
            t.in_progress = false;
        }
        sh.send(json!({"type": "task_complete", "id": uuid()}));
        {
            let mut t = sh.turn.lock().unwrap();
            t.had_tool_call = false;
            t.change_title_completed = false;
            t.task_started_sent = false;
        }
        sh.thinking.store(false, Ordering::SeqCst);
        sh.keep_alive();
        sh.emit_ready_if_idle();
    }
    Ok(())
}
