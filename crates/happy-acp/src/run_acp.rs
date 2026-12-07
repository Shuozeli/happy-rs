//! `agent/acp/runAcp.ts`: `happy acp <agent>` — any ACP agent served as a Happy session using the
//! session protocol (turn-start / text / tool-call-start|end / turn-end envelopes).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_runtime::queue::MessageQueue;
use happy_client::session::SessionClientEvent;
use happy_client::{Config, SessionClient};
use happy_protocol::djson::{hash_object, HashEncoding};
use happy_protocol::messages::LegacyEvent;
use happy_protocol::session::{SessionEnvelope, SessionEvent, TurnEndStatus};
use happy_protocol::Nullable;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::backend::{AcpBackend, AcpBackendOptions};
use crate::config_metadata::{
    extract_config_options_from_payload, extract_current_mode_id_from_payload,
    extract_mode_state_from_payload, extract_model_state_from_payload,
    merge_acp_session_config_into_metadata, AcpSessionConfigSnapshot,
};
use crate::message::AgentMessage;
use crate::permission::{Flavor, PermissionHandler};
use crate::runtime::{
    self, format_optional_detail, format_text, format_unknown, log_acp, CommonOptions, LogKind,
    MetadataUpdater, RunError, ACP_EVENT_PREVIEW_CHARS, ACP_RAW_PREVIEW_CHARS,
};
use crate::session_manager::AcpSessionManager;
use crate::transport::DefaultTransport;

pub const TURN_TIMEOUT_MS: u64 = 5 * 60 * 1000;

/// Options for [`run_acp`] (`runAcp(opts)`).
#[derive(Debug, Clone, Default)]
pub struct AcpRunOptions {
    pub agent_name: String,
    pub command: String,
    pub args: Vec<String>,
    pub verbose: bool,
    pub common: CommonOptions,
}

/// `AcpSwitchMode`; `model` keeps the undefined / null / value distinction.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpSwitchMode {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(skip_serializing_if = "Nullable::is_absent")]
    pub model: Nullable<String>,
}

/// `AcpSelectableOption` / `AcpConfigSelector`.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigSelector {
    pub config_id: String,
    pub current_code: String,
    pub options: Vec<(String, String)>,
}

/// `flattenSelectOptions` (code, value).
pub fn flatten_select_options(options: &Value) -> Vec<(String, String)> {
    crate::config_metadata::flatten_config_select_options(options)
        .into_iter()
        .map(|o| (o.code, o.value))
        .collect()
}

fn norm(s: &str) -> String {
    session_mappers::js::trim(s).to_lowercase()
}

fn js_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        o => o.to_string(),
    }
}

/// `extractConfigSelector(configOptions, category)`.
pub fn extract_config_selector(config_options: &[Value], category: &str) -> Option<ConfigSelector> {
    let matches = |o: &Value| -> bool {
        if o["category"] == category {
            return true;
        }
        let (id, name) = (norm(&js_str(&o["id"])), norm(&js_str(&o["name"])));
        if category == "model" {
            id.contains("model") || name.contains("model")
        } else {
            id.contains("mode")
                || id.contains("permission")
                || name.contains("mode")
                || name.contains("permission")
        }
    };
    config_options
        .iter()
        .find(|o| o["type"] == "select" && matches(o))
        .map(|o| ConfigSelector {
            config_id: js_str(&o["id"]),
            current_code: js_str(&o["currentValue"]),
            options: flatten_select_options(&o["options"]),
        })
}

/// `resolveRequestedCode`.
pub fn resolve_requested_code(options: &[(String, String)], requested: &str) -> Option<String> {
    if let Some((c, _)) = options
        .iter()
        .find(|(c, v)| c == requested || v == requested)
    {
        return Some(c.clone());
    }
    let r = norm(requested);
    options
        .iter()
        .find(|(c, v)| norm(c) == r || norm(v) == r)
        .map(|(c, _)| c.clone())
}

/// `resolveRequestedLegacyModeCode` / `...ModelCode` over `[(id, name)]`.
pub fn resolve_legacy(items: &[(String, String)], requested: &str) -> Option<String> {
    resolve_requested_code(items, requested)
}

fn legacy_items(state: &Value, list: &str, id: &str) -> Vec<(String, String)> {
    state[list]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|m| (js_str(&m[id]), js_str(&m["name"])))
                .collect()
        })
        .unwrap_or_default()
}

/// `resolveSessionFlavor`.
pub fn resolve_session_flavor(agent_name: &str) -> &'static str {
    match agent_name {
        "gemini" => "gemini",
        "opencode" => "opencode",
        _ => "acp",
    }
}

/// `formatAcpMessageForFrontend`.
pub fn format_for_frontend(
    agent: &str,
    msg: &AgentMessage,
    detailed: bool,
) -> Option<(LogKind, String)> {
    Some(match msg {
        AgentMessage::Status { .. } => return None,
        AgentMessage::ModelOutput {
            text_delta,
            full_text,
        } => (
            LogKind::Outgoing,
            format!(
                "Outgoing message: {}",
                format_text(
                    text_delta
                        .as_deref()
                        .or(full_text.as_deref())
                        .unwrap_or_default()
                )
            ),
        ),
        AgentMessage::ToolCall {
            tool_name, call_id, ..
        } => (
            LogKind::Tool,
            format!("Tool: {tool_name} started (callId={call_id})"),
        ),
        AgentMessage::ToolResult {
            tool_name, call_id, ..
        } => (
            LogKind::Tool,
            format!("Tool: {tool_name} completed (callId={call_id})"),
        ),
        AgentMessage::Event { name, payload } if name == "thinking" => {
            let t = match payload {
                Value::String(s) => s.clone(),
                Value::Object(o) => o
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                _ => String::new(),
            };
            (LogKind::Muted, format!("Thinking: {}", format_text(&t)))
        }
        _ if !detailed => return None,
        AgentMessage::PermissionRequest { id, reason, .. } => (
            LogKind::Muted,
            format!("Outgoing permission request from {agent}: id={id} reason={reason}"),
        ),
        AgentMessage::PermissionResponse { id, approved } => (
            LogKind::Muted,
            format!("Outgoing permission response from {agent}: id={id} approved={approved}"),
        ),
        AgentMessage::FsEdit { description, .. } => (
            LogKind::Muted,
            format!(
                "Outgoing fs edit from {agent}: description={}",
                format_text(description)
            ),
        ),
        AgentMessage::TerminalOutput { data } => (
            LogKind::Muted,
            format!(
                "Outgoing terminal output from {agent}: text={}",
                format_text(data)
            ),
        ),
        AgentMessage::Event { name, payload } => (
            LogKind::Muted,
            format!(
                "Outgoing event from {agent}: name={name} payload={}",
                format_unknown(payload, ACP_EVENT_PREVIEW_CHARS)
            ),
        ),
        AgentMessage::TokenCount(_) => (
            LogKind::Muted,
            format!(
                "Outgoing token count from {agent}: data={}",
                format_unknown(&msg.to_value(), ACP_EVENT_PREVIEW_CHARS)
            ),
        ),
        AgentMessage::ExecApprovalRequest { call_id, .. } => (
            LogKind::Muted,
            format!("Outgoing exec approval request from {agent}: callId={call_id}"),
        ),
        AgentMessage::PatchApplyBegin {
            call_id,
            auto_approved,
            ..
        } => (
            LogKind::Muted,
            format!(
                "Outgoing patch apply begin from {agent}: callId={call_id} autoApproved={}",
                *auto_approved == Some(true)
            ),
        ),
        AgentMessage::PatchApplyEnd {
            call_id, success, ..
        } => (
            LogKind::Muted,
            format!("Outgoing patch apply end from {agent}: callId={call_id} success={success}"),
        ),
    })
}

/// `formatEnvelopeForServerLog`.
pub fn format_envelope(agent: &str, e: &SessionEnvelope) -> String {
    match &e.ev {
        SessionEvent::Text { text, thinking } => format!(
            "Incoming {} prompt for {agent}: {}",
            if *thinking == Some(true) {
                "thinking"
            } else {
                "text"
            },
            format_unknown(&json!(text), ACP_EVENT_PREVIEW_CHARS)
        ),
        SessionEvent::ToolCallStart {
            call, name, args, ..
        } => format!(
            "Tool start sent to server from {agent}: tool={name} callId={call} args={}",
            format_unknown(&Value::Object(args.clone()), ACP_EVENT_PREVIEW_CHARS)
        ),
        SessionEvent::ToolCallEnd { call } => {
            format!("Tool end sent to server from {agent}: callId={call}")
        }
        SessionEvent::TurnStart {} => format!("Incoming turn start for {agent}"),
        SessionEvent::TurnEnd { status } => format!(
            "Incoming turn end for {agent}: status={}",
            serde_json::to_value(status)
                .unwrap()
                .as_str()
                .unwrap_or_default()
        ),
        ev => format!(
            "Incoming {} for {agent}: {}",
            ev.tag(),
            format_unknown(&serde_json::to_value(ev).unwrap(), ACP_EVENT_PREVIEW_CHARS)
        ),
    }
}

#[derive(Default)]
struct Selectors {
    mode: Option<ConfigSelector>,
    model: Option<ConfigSelector>,
    legacy_modes: Option<Value>,
    legacy_models: Option<Value>,
    saw_slash_commands: bool,
    saw_modes: bool,
    saw_models: bool,
}

type PendingTurn = Arc<Mutex<Option<oneshot::Sender<Result<(), String>>>>>;

fn clear_pending_turn(p: &PendingTurn, err: Option<String>) {
    if let Some(tx) = p.lock().unwrap().take() {
        let _ = tx.send(match err {
            Some(e) => Err(e),
            None => Ok(()),
        });
    }
}

struct Shared {
    agent: String,
    verbose: bool,
    client: SessionClient,
    meta: MetadataUpdater,
    sm: Mutex<AcpSessionManager>,
    sel: Mutex<Selectors>,
    thinking: AtomicBool,
    should_exit: AtomicBool,
    pending_turn: PendingTurn,
    queue: MessageQueue<AcpSwitchMode>,
    abort: Mutex<CancellationToken>,
}

impl Shared {
    fn send_envelopes(&self, envs: Vec<SessionEnvelope>) {
        for e in &envs {
            if self.verbose {
                log_acp(LogKind::Muted, &format_envelope(&self.agent, e));
                log_acp(
                    LogKind::Muted,
                    &format!(
                        "Incoming raw envelope for {}: {}",
                        self.agent,
                        format_unknown(&serde_json::to_value(e).unwrap(), ACP_RAW_PREVIEW_CHARS)
                    ),
                );
            }
        }
        if !envs.is_empty() {
            self.client.send_envelopes(envs);
        }
    }

    fn stop_from_status(&self, status: &str, detail: Option<&str>) {
        let reason = match detail.filter(|d| !d.is_empty()) {
            Some(d) => format!("{} backend {status}: {d}", self.agent),
            None => format!("{} backend {status}", self.agent),
        };
        crate::debug!("[{}] {reason}; stopping ACP runner", self.agent);
        self.should_exit.store(true, Ordering::SeqCst);
        self.queue.close();
        clear_pending_turn(&self.pending_turn, Some(reason));
    }

    /// `onBackendMessage`.
    fn on_backend_message(&self, msg: &AgentMessage) {
        let agent = &self.agent;
        if self.verbose {
            log_acp(
                LogKind::Muted,
                &format!(
                    "Outgoing raw backend message from {agent}: {}",
                    format_unknown(&msg.to_value(), ACP_RAW_PREVIEW_CHARS)
                ),
            );
        }
        if let AgentMessage::Event { name, payload } = msg {
            match name.as_str() {
                "available_commands" => {
                    let commands = payload.as_array().cloned().unwrap_or_default();
                    let names: Vec<String> = commands.iter().map(|c| js_str(&c["name"])).collect();
                    self.sel.lock().unwrap().saw_slash_commands = !commands.is_empty();
                    if self.verbose {
                        log_acp(
                            LogKind::Muted,
                            &format!("Outgoing slash commands from {agent} ({}):", commands.len()),
                        );
                        for c in &commands {
                            log_acp(
                                LogKind::Muted,
                                &format!(
                                    "  /{}{}",
                                    js_str(&c["name"]),
                                    format_optional_detail(c["description"].as_str(), 160)
                                ),
                            );
                        }
                    }
                    self.meta.update(move |mut m| {
                        m.slash_commands = Some(names.clone());
                        m
                    });
                }
                "config_options_update" => {
                    if let Some(opts) = extract_config_options_from_payload(payload) {
                        if self.verbose {
                            log_acp(
                                LogKind::Muted,
                                &format!("Outgoing config options from {agent} ({}):", opts.len()),
                            );
                            for o in &opts {
                                let cat = o["category"].as_str().unwrap_or("unknown");
                                if o["type"] == "select" {
                                    log_acp(
                                        LogKind::Muted,
                                        &format!(
                                            "  config={} category={cat} current={} options={}",
                                            js_str(&o["id"]),
                                            js_str(&o["currentValue"]),
                                            flatten_select_options(&o["options"]).len()
                                        ),
                                    );
                                } else {
                                    log_acp(
                                        LogKind::Muted,
                                        &format!(
                                            "  config={} type={} category={cat}",
                                            js_str(&o["id"]),
                                            js_str(&o["type"])
                                        ),
                                    );
                                }
                            }
                        }
                        {
                            let mut s = self.sel.lock().unwrap();
                            s.mode = extract_config_selector(&opts, "mode");
                            s.model = extract_config_selector(&opts, "model");
                            if self.verbose {
                                let (mode, model) = (s.mode.clone(), s.model.clone());
                                s.saw_modes |= mode.is_some();
                                s.saw_models |= model.is_some();
                                for (label, sel) in [("mode", mode), ("model", model)] {
                                    match sel {
                                        Some(sel) => {
                                            log_acp(LogKind::Muted, &format!("Outgoing {label} options from {agent} ({}), current={}:", sel.options.len(), sel.current_code));
                                            for (c, v) in &sel.options {
                                                log_acp(LogKind::Muted, &format!("  {label}={c} label={v}"));
                                            }
                                        }
                                        None => log_acp(LogKind::Muted, &format!("Outgoing {label} options from {agent}: not reported in config options")),
                                    }
                                }
                            }
                        }
                        self.meta.update(move |m| {
                            merge_acp_session_config_into_metadata(
                                &m,
                                &AcpSessionConfigSnapshot {
                                    config_options: Some(opts.clone()),
                                    ..Default::default()
                                },
                            )
                        });
                    }
                }
                "modes_update" => {
                    if let Some(modes) = extract_mode_state_from_payload(payload) {
                        {
                            let mut s = self.sel.lock().unwrap();
                            s.legacy_modes = Some(modes.clone());
                            s.saw_modes = true;
                        }
                        if self.verbose {
                            let items = modes["availableModes"]
                                .as_array()
                                .cloned()
                                .unwrap_or_default();
                            log_acp(
                                LogKind::Muted,
                                &format!(
                                    "Outgoing modes from {agent} ({}), current={}:",
                                    items.len(),
                                    js_str(&modes["currentModeId"])
                                ),
                            );
                            for m in &items {
                                log_acp(
                                    LogKind::Muted,
                                    &format!(
                                        "  mode={} name={}{}",
                                        js_str(&m["id"]),
                                        js_str(&m["name"]),
                                        format_optional_detail(m["description"].as_str(), 160)
                                    ),
                                );
                            }
                        }
                        self.meta.update(move |m| {
                            merge_acp_session_config_into_metadata(
                                &m,
                                &AcpSessionConfigSnapshot {
                                    modes: Some(modes.clone()),
                                    ..Default::default()
                                },
                            )
                        });
                    }
                }
                "models_update" => {
                    if let Some(models) = extract_model_state_from_payload(payload) {
                        {
                            let mut s = self.sel.lock().unwrap();
                            s.legacy_models = Some(models.clone());
                            s.saw_models = true;
                        }
                        if self.verbose {
                            let items = models["availableModels"]
                                .as_array()
                                .cloned()
                                .unwrap_or_default();
                            log_acp(
                                LogKind::Muted,
                                &format!(
                                    "Outgoing models from {agent} ({}), current={}:",
                                    items.len(),
                                    js_str(&models["currentModelId"])
                                ),
                            );
                            for m in &items {
                                log_acp(
                                    LogKind::Muted,
                                    &format!(
                                        "  model={} name={}",
                                        js_str(&m["modelId"]),
                                        js_str(&m["name"])
                                    ),
                                );
                            }
                        }
                        self.meta.update(move |m| {
                            merge_acp_session_config_into_metadata(
                                &m,
                                &AcpSessionConfigSnapshot {
                                    models: Some(models.clone()),
                                    ..Default::default()
                                },
                            )
                        });
                    }
                }
                "current_mode_update" => {
                    if let Some(id) =
                        extract_current_mode_id_from_payload(payload).filter(|s| !s.is_empty())
                    {
                        {
                            let mut s = self.sel.lock().unwrap();
                            if let Some(m) = s.mode.as_mut() {
                                m.current_code = id.clone();
                            }
                            if let Some(l) = s.legacy_modes.as_mut() {
                                l["currentModeId"] = json!(id);
                            }
                        }
                        self.meta.update(move |m| {
                            merge_acp_session_config_into_metadata(
                                &m,
                                &AcpSessionConfigSnapshot {
                                    current_mode_id: Some(id.clone()),
                                    ..Default::default()
                                },
                            )
                        });
                    }
                }
                _ => {}
            }
        }
        if let AgentMessage::Status { status, detail } = msg {
            let suffix = detail
                .as_deref()
                .filter(|d| !d.is_empty())
                .map(|d| format!(": {d}"))
                .unwrap_or_default();
            log_acp(
                LogKind::Muted,
                &format!("Status: {}{suffix}", status.as_str()),
            );
            let next = status.as_str() == "running";
            if self.thinking.swap(next, Ordering::SeqCst) != next {
                self.client.keep_alive(next, "remote");
            }
            match status.as_str() {
                "idle" => clear_pending_turn(&self.pending_turn, None),
                s @ ("error" | "stopped") => self.stop_from_status(s, detail.as_deref()),
                _ => {}
            }
        }
        if let Some((kind, text)) = format_for_frontend(agent, msg, self.verbose) {
            log_acp(kind, &text);
        }
        let envs = self.sm.lock().unwrap().map_message(msg);
        self.send_envelopes(envs);
    }
}

async fn handle_abort(sh: &Shared, backend: &AcpBackend, perms: &PermissionHandler) {
    if let Some(sid) = backend.acp_session_id() {
        backend.cancel(&sid).await;
    }
    perms.reset("Session reset");
    let old = std::mem::take(&mut *sh.abort.lock().unwrap());
    old.cancel();
}

async fn switch_permission_mode(sh: &Shared, backend: &AcpBackend, requested: &str) {
    let sel = sh.sel.lock().unwrap().mode.clone();
    if let Some(sel) = sel {
        let Some(resolved) = resolve_requested_code(&sel.options, requested) else {
            crate::debug!(
                "[{}] Ignoring unknown ACP permission mode request: {requested}",
                sh.agent
            );
            return;
        };
        if resolved == sel.current_code {
            return;
        }
        if backend
            .set_session_config_option(&sel.config_id, &resolved)
            .await
        {
            if let Some(m) = sh.sel.lock().unwrap().mode.as_mut() {
                m.current_code = resolved;
            }
            return;
        }
    }
    let Some(legacy) = sh.sel.lock().unwrap().legacy_modes.clone() else {
        return;
    };
    let Some(resolved) = resolve_legacy(&legacy_items(&legacy, "availableModes", "id"), requested)
    else {
        crate::debug!(
            "[{}] Ignoring unknown ACP legacy mode request: {requested}",
            sh.agent
        );
        return;
    };
    if legacy["currentModeId"] == resolved.as_str() {
        return;
    }
    if backend.set_session_mode(&resolved).await {
        if let Some(l) = sh.sel.lock().unwrap().legacy_modes.as_mut() {
            l["currentModeId"] = json!(resolved);
        }
    }
}

async fn switch_model(sh: &Shared, backend: &AcpBackend, requested: &str) {
    let sel = sh.sel.lock().unwrap().model.clone();
    if let Some(sel) = sel {
        let Some(resolved) = resolve_requested_code(&sel.options, requested) else {
            crate::debug!(
                "[{}] Ignoring unknown ACP model request: {requested}",
                sh.agent
            );
            return;
        };
        if resolved == sel.current_code {
            return;
        }
        if backend
            .set_session_config_option(&sel.config_id, &resolved)
            .await
        {
            if let Some(m) = sh.sel.lock().unwrap().model.as_mut() {
                m.current_code = resolved;
            }
            return;
        }
    }
    let Some(legacy) = sh.sel.lock().unwrap().legacy_models.clone() else {
        return;
    };
    let Some(resolved) = resolve_legacy(
        &legacy_items(&legacy, "availableModels", "modelId"),
        requested,
    ) else {
        crate::debug!(
            "[{}] Ignoring unknown ACP legacy model request: {requested}",
            sh.agent
        );
        return;
    };
    if legacy["currentModelId"] == resolved.as_str() {
        return;
    }
    if backend.set_session_model(&resolved).await {
        if let Some(l) = sh.sel.lock().unwrap().legacy_models.as_mut() {
            l["currentModelId"] = json!(resolved);
        }
    }
}

/// `runAcp`. `Ok(0)` when the runner stopped normally; `Err` mirrors the TS rejection (the CLI
/// prints `Error: <message>` and exits 1).
pub async fn run_acp(cfg: Config, opts: AcpRunOptions) -> Result<i32, RunError> {
    let agent = opts.agent_name.clone();
    let verbose = opts.verbose;
    crate::logger::init(&cfg.logs_dir());
    let boot = runtime::bootstrap(&cfg, resolve_session_flavor(&agent), &opts.common).await?;
    log_acp(
        LogKind::Muted,
        &format!("Happy Session ID: {}", boot.client.id()),
    );
    let client = boot.client.clone();
    let perms = PermissionHandler::new(client.clone(), format!("[{agent}]"), Flavor::Generic);
    perms.reset("Previous CLI process exited before responding");
    let queue: MessageQueue<AcpSwitchMode> =
        MessageQueue::new(|m: &AcpSwitchMode| hash_object(m, HashEncoding::Hex));
    let sh = Arc::new(Shared {
        agent: agent.clone(),
        verbose,
        client: client.clone(),
        meta: MetadataUpdater::new(client.clone()),
        sm: Mutex::new(AcpSessionManager::new()),
        sel: Mutex::new(Selectors::default()),
        thinking: AtomicBool::new(false),
        should_exit: AtomicBool::new(false),
        pending_turn: Default::default(),
        queue: queue.clone(),
        abort: Mutex::new(CancellationToken::new()),
    });

    let happy_server = runtime::start_happy_server(&client).await?;
    let mut bo = AcpBackendOptions::new(
        agent.clone(),
        boot.cwd.clone(),
        opts.command.clone(),
        opts.args.clone(),
    );
    bo.mcp_servers = vec![runtime::happy_mcp_spec(
        &happy_server.url,
        opts.common.mcp_bridge.as_ref(),
    )];
    bo.permission_handler = Some(perms.clone());
    bo.transport = Arc::new(DefaultTransport::new(agent.clone()));
    bo.verbose = verbose;
    bo.client_version = cfg.cli_version.clone();
    let backend = AcpBackend::new(bo);
    let listener = {
        let sh = sh.clone();
        backend.on_message(move |m| sh.on_backend_message(m))
    };

    // session.onUserMessage
    let mut events = boot.events;
    let events_task = {
        let (sh, queue) = (sh.clone(), queue.clone());
        tokio::spawn(async move {
            let (mut perm_mode, mut model): (Option<String>, Nullable<String>) =
                (None, Nullable::Absent);
            while let Some(ev) = events.recv().await {
                let SessionClientEvent::UserMessage(m) = ev else {
                    continue;
                };
                if m.content.text.is_empty() {
                    continue;
                }
                if let Some(meta) = &m.meta {
                    if let Some(p) = &meta.permission_mode {
                        perm_mode = Some(p.clone());
                        crate::debug!("[{}] Requested ACP permission mode: {p}", sh.agent);
                    }
                    match &meta.model {
                        Nullable::Absent => {}
                        Nullable::Null => model = Nullable::Null,
                        Nullable::Value(v) => model = Nullable::Value(v.clone()),
                    }
                }
                let _ = queue.push(
                    m.content.text.clone(),
                    AcpSwitchMode {
                        permission_mode: perm_mode.clone(),
                        model: model.clone(),
                    },
                );
            }
        })
    };
    client.keep_alive(false, "remote");
    let keep_alive = {
        let sh = sh.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                sh.client
                    .keep_alive(sh.thinking.load(Ordering::SeqCst), "remote");
            }
        })
    };
    {
        let (sh, backend, perms) = (sh.clone(), backend.clone(), perms.clone());
        client.rpc().register("abort", move |_| {
            let (sh, backend, perms) = (sh.clone(), backend.clone(), perms.clone());
            async move {
                handle_abort(&sh, &backend, &perms).await;
                Ok(Value::Null)
            }
        });
    }
    let kill = {
        let (sh, backend, perms) = (sh.clone(), backend.clone(), perms.clone());
        move || {
            let (sh, backend, perms) = (sh.clone(), backend.clone(), perms.clone());
            async move {
                sh.should_exit.store(true, Ordering::SeqCst);
                sh.queue.close();
                clear_pending_turn(&sh.pending_turn, Some("Session terminated".into()));
                handle_abort(&sh, &backend, &perms).await;
            }
        }
    };
    {
        let kill = kill.clone();
        client.rpc().register("killSession", move |_| {
            tokio::spawn(kill());
            async { Ok(json!({"success": true, "message": "Killing happy-cli process"})) }
        });
    }
    let signal_task = {
        let kill = kill.clone();
        tokio::spawn(async move {
            runtime::termination_signal().await;
            kill().await;
        })
    };

    let result = run_loop(&sh, &backend).await;

    // finally
    keep_alive.abort();
    signal_task.abort();
    events_task.abort();
    clear_pending_turn(&sh.pending_turn, Some("ACP runner shutting down".into()));
    perms.reset("Session reset");
    backend.off_message(listener);
    backend.dispose().await;
    happy_server.stop();
    sh.meta
        .update_and_wait(|mut m| {
            m.lifecycle_state = Some("archived".into());
            m.lifecycle_state_since = Some(happy_protocol::session::now_ms());
            m.archived_by = Some("cli".into());
            m.archive_reason = Some("Session ended".into());
            m
        })
        .await;
    perms.flush().await;
    client.send_session_death();
    client.flush().await;
    client.close().await;
    result
}

async fn run_loop(sh: &Arc<Shared>, backend: &AcpBackend) -> Result<i32, RunError> {
    let agent = sh.agent.clone();
    backend
        .start_session(None)
        .await
        .map_err(|e| RunError::Agent(e.message()))?;
    let acp_session_id = backend.acp_session_id();
    if sh.verbose {
        let s = sh.sel.lock().unwrap();
        if !s.saw_slash_commands {
            log_acp(
                LogKind::Muted,
                &format!("Outgoing slash commands from {agent}: not reported yet"),
            );
        }
        if !s.saw_modes {
            log_acp(
                LogKind::Muted,
                &format!("Outgoing modes from {agent}: not reported yet"),
            );
        }
        if !s.saw_models {
            log_acp(
                LogKind::Muted,
                &format!("Outgoing models from {agent}: not reported yet"),
            );
        }
    }
    while !sh.should_exit.load(Ordering::SeqCst) {
        let token = sh.abort.lock().unwrap().clone();
        let Some(batch) = sh.queue.next_batch(Some(&token)).await else {
            if sh.should_exit.load(Ordering::SeqCst) {
                break;
            }
            if token.is_cancelled() {
                continue;
            }
            break;
        };
        let Some(sid) = acp_session_id.clone() else {
            return Err(RunError::Agent("ACP session is not started".into()));
        };
        log_acp(
            LogKind::Incoming,
            &format!(
                "Incoming prompt: {}",
                format_unknown(&json!(batch.message), ACP_EVENT_PREVIEW_CHARS)
            ),
        );
        let envs = sh.sm.lock().unwrap().start_turn();
        sh.send_envelopes(envs);
        // waitForTurnEnd: armed before the prompt is sent.
        let (tx, rx) = oneshot::channel();
        *sh.pending_turn.lock().unwrap() = Some(tx);
        let turn = async {
            if let Some(p) = batch
                .mode
                .permission_mode
                .as_deref()
                .filter(|p| !p.is_empty())
            {
                switch_permission_mode(sh, backend, p).await;
            }
            if let Nullable::Value(m) = &batch.mode.model {
                if !m.is_empty() {
                    switch_model(sh, backend, m).await;
                }
            }
            backend
                .send_prompt(&sid, &batch.message)
                .await
                .map_err(|e| e.message())?;
            match tokio::time::timeout(Duration::from_millis(TURN_TIMEOUT_MS), rx).await {
                Ok(Ok(r)) => r,
                Ok(Err(_)) => Err(format!("Timed out waiting for {agent} to finish the turn")),
                Err(_) => {
                    sh.pending_turn.lock().unwrap().take();
                    Err(format!("Timed out waiting for {agent} to finish the turn"))
                }
            }
        };
        match turn.await {
            Ok(()) => {
                let envs = sh.sm.lock().unwrap().end_turn(TurnEndStatus::Completed);
                sh.send_envelopes(envs);
                sh.client.send_session_event(LegacyEvent::Ready {});
                if sh.verbose {
                    log_acp(
                        LogKind::Muted,
                        &format!("Outgoing prompt completion from {agent}"),
                    );
                }
            }
            Err(e) => {
                let envs = sh.sm.lock().unwrap().end_turn(TurnEndStatus::Failed);
                sh.send_envelopes(envs);
                sh.client.send_session_event(LegacyEvent::Ready {});
                log_acp(LogKind::Error, &format!("Prompt error from {agent}: {e}"));
                clear_pending_turn(&sh.pending_turn, Some(e.clone()));
                return Err(RunError::Agent(e));
            }
        }
    }
    Ok(0)
}
