//! `claude/claudeRemote.ts`: one claude process serving consecutive same-mode turns.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agent_runtime::commands::{parse, SpecialCommand};
use agent_runtime::permission_mode::to_claude;
use claude_agent::messages::SystemMessage;
use claude_agent::{query, CanUseToolFn, McpServerConfig, Options, Prompt, QueryHandle, SdkMessage, Settings, SystemPrompt};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::mode::EnhancedMode;
use crate::usage_limits::{from_rate_limit_event, UsageLimitsPatch};
use crate::util::{await_file_exist, claude_check_session, ensure_local_proxy_bypass, project_path, resume_from_args, system_prompt};

pub type BoxFut<T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>;

/// A user turn: plain text or content blocks (images + text), with its mode.
pub struct NextMessage {
    pub content: Value,
    pub mode: EnhancedMode,
}

#[derive(Debug, Clone, Default)]
pub struct SdkMetadata {
    pub tools: Vec<String>,
    pub slash_commands: Vec<String>,
    pub mcp_servers: Vec<(String, String)>,
    pub skills: Vec<String>,
}

/// Callbacks (TS `claudeRemote` opts).
#[derive(Clone)]
pub struct RemoteCallbacks {
    pub next_message: Arc<dyn Fn() -> BoxFut<Option<NextMessage>> + Send + Sync>,
    pub on_ready: Arc<dyn Fn() + Send + Sync>,
    pub is_aborted: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    pub on_session_found: Arc<dyn Fn(String) + Send + Sync>,
    pub on_thinking_change: Arc<dyn Fn(bool) + Send + Sync>,
    pub on_message: Arc<dyn Fn(&Value) + Send + Sync>,
    pub on_completion_event: Arc<dyn Fn(String) + Send + Sync>,
    pub on_session_reset: Arc<dyn Fn() + Send + Sync>,
    pub on_sdk_metadata: Arc<dyn Fn(SdkMetadata) + Send + Sync>,
    pub on_usage_limits: Arc<dyn Fn(UsageLimitsPatch) + Send + Sync>,
    pub on_query_ready: Arc<dyn Fn(QueryHandle) + Send + Sync>,
}

pub struct RemoteOptions {
    pub session_id: Option<String>,
    pub path: PathBuf,
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    pub claude_env_vars: BTreeMap<String, String>,
    pub claude_args: Vec<String>,
    pub allowed_tools: Vec<String>,
    pub can_use_tool: CanUseToolFn,
    pub hook_settings_path: Option<PathBuf>,
    /// Defaults to `claude` (or `HAPPY_CLAUDE_PATH` if it exists).
    pub claude_path: Option<PathBuf>,
    pub abort: CancellationToken,
}

const MISSING_TRANSCRIPT: &str = "⚠️ Claude session did not produce a transcript — the agent may be unresponsive. Try sending your message again.";

/// Runs until the queue yields nothing (mode change / isolate -> caller respawns), a denied tool
/// aborts the turn, or `abort` fires. `Err` = launch/process failure.
pub async fn claude_remote(opts: RemoteOptions, cb: RemoteCallbacks) -> Result<(), String> {
    let mut start_from = opts.session_id.clone().filter(|s| claude_check_session(s, &opts.path));
    if start_from.is_none() {
        start_from = resume_from_args(&opts.claude_args);
    }
    let Some(initial) = (cb.next_message)().await else { return Ok(()) };
    let initial_text = match &initial.content {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().find(|b| b["type"] == "text").and_then(|b| b["text"].as_str()).unwrap_or_default().to_owned(),
        _ => String::new(),
    };
    let mut is_compact = false;
    match parse(&initial_text) {
        Some(SpecialCommand::Clear) => {
            (cb.on_completion_event)("Context was reset".into());
            (cb.on_session_reset)();
            (cb.on_ready)();
            return Ok(());
        }
        Some(SpecialCommand::Compact(_)) => {
            is_compact = true;
            (cb.on_completion_event)("Compaction started".into());
        }
        _ => {}
    }

    let m = &initial.mode;
    let sp = system_prompt();
    let system = match &m.custom_system_prompt {
        Some(c) => SystemPrompt::Custom(format!("{c}\n\n{sp}")),
        None => SystemPrompt::Preset { append: Some(match &m.append_system_prompt { Some(a) => format!("{a}\n\n{sp}"), None => sp }), exclude_dynamic_sections: None },
    };
    let mut allowed = m.allowed_tools.clone().unwrap_or_default();
    allowed.extend(opts.allowed_tools.iter().cloned());
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    env.extend(opts.claude_env_vars.clone());
    let ep = env.get("CLAUDE_CODE_ENTRYPOINT").filter(|v| !v.is_empty()).cloned().unwrap_or_else(|| "remote_mobile".into());
    env.insert("CLAUDE_CODE_ENTRYPOINT".into(), ep);
    if !opts.mcp_servers.is_empty() {
        ensure_local_proxy_bypass(&mut env);
    }
    let claude_path = opts.claude_path.clone().or_else(|| std::env::var_os("HAPPY_CLAUDE_PATH").map(PathBuf::from).filter(|p| p.exists()));
    let sdk = Options {
        cwd: Some(opts.path.clone()),
        resume: start_from,
        mcp_servers: opts.mcp_servers.clone(),
        permission_mode: Some(to_claude(m.permission_mode)),
        model: m.model.clone(),
        fallback_model: m.fallback_model.clone(),
        system_prompt: system,
        allowed_tools: allowed,
        disallowed_tools: m.disallowed_tools.clone().unwrap_or_default(),
        effort: m.effort,
        can_use_tool: Some(opts.can_use_tool.clone()),
        settings: opts.hook_settings_path.as_ref().map(|p| Settings::Raw(p.display().to_string())),
        path_to_claude_code_executable: claude_path,
        env: Some(env),
        ..Default::default()
    };

    let mut q = query(Prompt::Streaming, sdk).await.map_err(|e| e.to_string())?;
    let handle = q.handle();
    (cb.on_query_ready)(handle.clone());
    handle.send(json!({"type": "user", "parent_tool_use_id": null, "message": {"role": "user", "content": initial.content}})).map_err(|e| e.to_string())?;

    let mut thinking = false;
    let set_thinking = |t: bool, thinking: &mut bool| {
        if *thinking != t {
            *thinking = t;
            (cb.on_thinking_change)(t);
        }
    };
    set_thinking(true, &mut thinking);
    let mut pending_windows: Vec<happy_protocol::state::UsageLimitWindow> = Vec::new();
    let mut pending_unbound = None;
    let mut last_signature: Option<String> = None;
    let mut last_emitted = std::time::Instant::now() - Duration::from_secs(3600);

    let result = loop {
        let msg = tokio::select! {
            m = q.next_raw() => m,
            _ = opts.abort.cancelled() => {
                q.close().await;
                break Ok(());
            }
        };
        let Some(msg) = msg else { break Ok(()) };
        let mut msg = match msg {
            Ok(m) => m,
            Err(e) => break Err(e.to_string()),
        };
        let ty = msg["type"].as_str().unwrap_or_default().to_owned();
        if is_compact && ty == "assistant" {
            msg["isCompactSummary"] = json!(true);
        }
        (cb.on_message)(&msg);
        match SdkMessage::parse(msg.clone()) {
            SdkMessage::System(SystemMessage::Init(init)) => {
                set_thinking(true, &mut thinking);
                (cb.on_sdk_metadata)(SdkMetadata {
                    tools: init.tools.clone(),
                    slash_commands: init.slash_commands.clone(),
                    mcp_servers: init.mcp_servers.iter().map(|s| (s["name"].as_str().unwrap_or_default().into(), s["status"].as_str().unwrap_or_default().into())).collect(),
                    skills: init.skills.iter().filter_map(|s| s.as_str().map(str::to_owned).or_else(|| s["name"].as_str().map(str::to_owned))).collect(),
                });
                if let Some(sid) = init.session_id.clone() {
                    let file = project_path(&opts.path).join(format!("{sid}.jsonl"));
                    if !await_file_exist(&file, Duration::from_secs(30)).await {
                        (cb.on_completion_event)(MISSING_TRANSCRIPT.into());
                    }
                    (cb.on_session_found)(sid);
                }
            }
            SdkMessage::RateLimitEvent(m) => {
                if let Some(info) = m.get("rate_limit_info") {
                    let (w, u) = from_rate_limit_event(info);
                    if let Some(w) = w {
                        pending_windows.retain(|x| x.id != w.id);
                        pending_windows.push(w);
                    } else if u.is_some() {
                        pending_unbound = u;
                    }
                }
            }
            SdkMessage::Result(_) => {
                set_thinking(false, &mut thinking);
                if !pending_windows.is_empty() || pending_unbound.is_some() {
                    let patch = UsageLimitsPatch { captured_at: happy_protocol::session::now_ms(), windows: std::mem::take(&mut pending_windows), unbound: pending_unbound.take(), replace: false };
                    let sig = serde_json::to_string(&(serde_json::to_value(&patch.windows).unwrap(), patch.unbound.as_ref().map(|u| format!("{u:?}")))).unwrap();
                    if last_signature.as_deref() != Some(sig.as_str()) || last_emitted.elapsed() >= Duration::from_secs(300) {
                        last_signature = Some(sig);
                        last_emitted = std::time::Instant::now();
                        (cb.on_usage_limits)(patch);
                    }
                }
                if is_compact {
                    (cb.on_completion_event)("Compaction completed".into());
                    is_compact = false;
                }
                (cb.on_ready)();
                let (h, next) = (handle.clone(), cb.next_message.clone());
                tokio::spawn(async move {
                    match next().await {
                        Some(n) => {
                            let _ = h.send(json!({"type": "user", "parent_tool_use_id": null, "message": {"role": "user", "content": n.content}}));
                        }
                        None => h.end_input(),
                    }
                });
            }
            SdkMessage::User(u) => {
                if let claude_agent::messages::Content::Blocks(blocks) = &u.message.content {
                    let denied = blocks.iter().any(|b| matches!(b, claude_agent::messages::ContentBlock::ToolResult { tool_use_id, .. } if (cb.is_aborted)(tool_use_id)));
                    if denied {
                        q.close().await;
                        break Ok(());
                    }
                }
            }
            _ => {}
        }
    };
    set_thinking(false, &mut thinking);
    result
}
