//! `Options` and their translation to CLI args / env / `initialize` (TS `Kx` + `ProcessTransport`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::hooks::{HookEvent, HookMatcher};
use crate::mcp::{McpServerConfig, SdkMcpServer};
use crate::{BoxFuture, CancellationToken};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionMode {
    Default,
    AcceptEdits,
    BypassPermissions,
    Plan,
    DontAsk,
    Auto,
}

impl PermissionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::AcceptEdits => "acceptEdits",
            Self::BypassPermissions => "bypassPermissions",
            Self::Plan => "plan",
            Self::DontAsk => "dontAsk",
            Self::Auto => "auto",
        }
    }
}

/// `effort` (CLI `--effort`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// `thinking` option.
#[derive(Debug, Clone, PartialEq)]
pub enum Thinking {
    Adaptive { display: Option<String> },
    Enabled { budget_tokens: Option<u64>, display: Option<String> },
    Disabled,
}

/// `systemPrompt`. TS default (`None` here) is an *empty* system prompt.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum SystemPrompt {
    #[default]
    Empty,
    Custom(String),
    Parts(Vec<String>),
    /// `{type:'preset', preset:'claude_code', append?, excludeDynamicSections?}`
    Preset { append: Option<String>, exclude_dynamic_sections: Option<bool> },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Tools {
    /// `tools: []` -> `--tools ""`
    List(Vec<String>),
    /// `{type:'preset', preset:'claude_code'}` -> `--tools default`
    Default,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Skills {
    All,
    List(Vec<String>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Settings {
    /// Path or JSON string.
    Raw(String),
    Object(Value),
}

/// `canUseTool` request (TS `CanUseTool` args).
#[derive(Debug, Clone)]
pub struct ToolPermissionRequest {
    pub tool_name: String,
    pub input: Value,
    pub tool_use_id: Option<String>,
    pub agent_id: Option<String>,
    pub suggestions: Option<Value>,
    pub blocked_path: Option<String>,
    pub decision_reason: Option<String>,
    pub title: Option<String>,
    pub display_name: Option<String>,
    pub description: Option<String>,
    pub raw: Value,
}

/// `PermissionResult`.
#[derive(Debug, Clone, PartialEq)]
pub enum PermissionResult {
    Allow { updated_input: Option<Value>, updated_permissions: Option<Value> },
    Deny { message: String, interrupt: bool },
}

impl PermissionResult {
    pub fn allow() -> Self {
        Self::Allow { updated_input: None, updated_permissions: None }
    }

    pub(crate) fn to_json(&self, tool_use_id: Option<&str>, original_input: &Value) -> Value {
        let mut v = match self {
            Self::Allow { updated_input, updated_permissions } => {
                let mut v = json!({"behavior": "allow", "updatedInput": updated_input.clone().unwrap_or_else(|| original_input.clone())});
                if let Some(p) = updated_permissions {
                    v["updatedPermissions"] = p.clone();
                }
                v
            }
            Self::Deny { message, interrupt } => {
                let mut v = json!({"behavior": "deny", "message": message});
                if *interrupt {
                    v["interrupt"] = json!(true);
                }
                v
            }
        };
        if let Some(id) = tool_use_id {
            v["toolUseID"] = json!(id);
        }
        v
    }
}

/// Returning `Err(msg)` makes the CLI see an error control response (TS: the callback threw).
pub type CanUseToolFn = Arc<dyn Fn(ToolPermissionRequest, CancellationToken) -> BoxFuture<Result<PermissionResult, String>> + Send + Sync>;
/// `onElicitation(request) -> {action:'accept'|'decline'|'cancel', content?}`
pub type ElicitationFn = Arc<dyn Fn(Value, CancellationToken) -> BoxFuture<Value> + Send + Sync>;
/// `onUserDialog({dialogKind, payload, toolUseID}) -> result`
pub type UserDialogFn = Arc<dyn Fn(Value, CancellationToken) -> BoxFuture<Value> + Send + Sync>;
/// `getOAuthToken` / `getHostAuthToken`
pub type TokenFn = Arc<dyn Fn(CancellationToken) -> BoxFuture<Option<String>> + Send + Sync>;
pub type StderrFn = Arc<dyn Fn(String) + Send + Sync>;

/// Every TS `Options` field relevant outside a JS runtime. Callback fields are `Arc` closures.
#[derive(Clone, Default)]
pub struct Options {
    pub additional_directories: Vec<String>,
    pub agent: Option<String>,
    /// `agents` (sent in `initialize`).
    pub agents: Option<Value>,
    pub allowed_tools: Vec<String>,
    pub can_use_tool: Option<CanUseToolFn>,
    /// `continue`
    pub continue_conversation: bool,
    pub cwd: Option<PathBuf>,
    pub disallowed_tools: Vec<String>,
    pub tool_aliases: Option<Value>,
    pub tools: Option<Tools>,
    /// Replaces the inherited environment entirely when set (TS semantics).
    pub env: Option<BTreeMap<String, String>>,
    /// Convenience: merged on top of the inherited (or `env`) environment.
    pub env_overrides: BTreeMap<String, String>,
    /// For `.js` CLI paths: runtime and its args.
    pub executable: Option<String>,
    pub executable_args: Vec<String>,
    /// `--key value` (`None` = bare flag), in order.
    pub extra_args: Vec<(String, Option<String>)>,
    pub fallback_model: Option<String>,
    pub enable_file_checkpointing: bool,
    /// `toolConfig` (only `askUserQuestion.previewFormat` reaches the CLI, via env).
    pub tool_config: Option<Value>,
    pub fork_session: bool,
    pub betas: Vec<String>,
    pub hooks: BTreeMap<HookEvent, Vec<HookMatcher>>,
    pub on_elicitation: Option<ElicitationFn>,
    pub on_user_dialog: Option<UserDialogFn>,
    /// `false` -> `--no-session-persistence`.
    pub persist_session: Option<bool>,
    pub include_hook_events: bool,
    pub include_partial_messages: bool,
    pub forward_subagent_text: Option<bool>,
    pub thinking: Option<Thinking>,
    pub effort: Option<Effort>,
    /// Legacy: 0 disables thinking, n enables with that budget.
    pub max_thinking_tokens: Option<u64>,
    pub max_turns: Option<u32>,
    pub max_budget_usd: Option<f64>,
    pub task_budget: Option<u64>,
    /// External MCP servers (`--mcp-config`) and in-process SDK servers (`initialize`).
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    pub model: Option<String>,
    /// `outputFormat: {type:'json_schema', schema}` -> the schema.
    pub json_schema: Option<Value>,
    pub path_to_claude_code_executable: Option<PathBuf>,
    /// TS default `default`.
    pub permission_mode: Option<PermissionMode>,
    pub plan_mode_instructions: Option<String>,
    pub append_subagent_system_prompt: Option<String>,
    pub allow_dangerously_skip_permissions: bool,
    pub permission_prompt_tool_name: Option<String>,
    /// Local plugin directories (`--plugin-dir`).
    pub plugins: Vec<String>,
    pub prompt_suggestions: Option<bool>,
    pub agent_progress_summaries: Option<bool>,
    pub resume: Option<String>,
    pub session_id: Option<String>,
    pub resume_session_at: Option<String>,
    /// `sandbox` settings, merged into `--settings`.
    pub sandbox: Option<Value>,
    pub settings: Option<Settings>,
    pub managed_settings: Option<Value>,
    pub setting_sources: Option<Vec<String>>,
    pub skills: Option<Skills>,
    pub debug: bool,
    pub debug_file: Option<String>,
    pub stderr: Option<StderrFn>,
    pub strict_mcp_config: bool,
    pub system_prompt: SystemPrompt,
    pub title: Option<String>,
    pub web_search_isolation_exempt_mcp_servers: Option<Vec<String>>,
    pub get_oauth_token: Option<TokenFn>,
    pub get_host_auth_token: Option<TokenFn>,
    /// `workload` (extra arg).
    pub workload: Option<String>,
}

impl std::fmt::Debug for Options {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Options").field("cwd", &self.cwd).field("model", &self.model).field("resume", &self.resume).finish_non_exhaustive()
    }
}

/// Fully resolved spawn plan.
#[derive(Debug, Clone, PartialEq)]
pub struct SpawnPlan {
    pub program: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<PathBuf>,
    pub initialize: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct OptionsError(pub String);

impl Options {
    /// Resolve the command line, environment and `initialize` request exactly like the TS SDK.
    pub fn plan(&self, hook_ids: &BTreeMap<HookEvent, Vec<Vec<String>>>, sdk_servers: &[String]) -> Result<SpawnPlan, OptionsError> {
        if self.can_use_tool.is_some() && self.permission_prompt_tool_name.is_some() {
            return Err(OptionsError("canUseTool callback cannot be used with permissionPromptToolName. Please use one or the other.".into()));
        }
        if let (Some(m), Some(fb)) = (&self.model, &self.fallback_model) {
            if m == fb {
                return Err(OptionsError("Fallback model cannot be the same as the main model. Please specify a different model for fallbackModel option.".into()));
            }
        }
        // skills -> allowedTools
        let mut allowed = self.allowed_tools.clone();
        if let Some(sk) = &self.skills {
            let extra: Vec<String> = match sk {
                Skills::All => vec!["Skill".into()],
                Skills::List(l) => l.iter().map(|s| format!("Skill({s})")).collect(),
            };
            for e in extra {
                if !allowed.contains(&e) {
                    allowed.push(e);
                }
            }
        }
        let thinking = match (&self.thinking, self.max_thinking_tokens) {
            (Some(t), _) => Some(t.clone()),
            (None, Some(0)) => Some(Thinking::Disabled),
            (None, Some(n)) => Some(Thinking::Enabled { budget_tokens: Some(n), display: None }),
            _ => None,
        };

        let mut a: Vec<String> = ["--output-format", "stream-json", "--verbose", "--input-format", "stream-json"].map(String::from).to_vec();
        let mut push = |xs: &[&str]| a.extend(xs.iter().map(|s| s.to_string()));
        if let Some(t) = &thinking {
            match t {
                Thinking::Enabled { budget_tokens: None, .. } | Thinking::Adaptive { .. } => push(&["--thinking", "adaptive"]),
                Thinking::Enabled { budget_tokens: Some(b), .. } => push(&["--max-thinking-tokens", &b.to_string()]),
                Thinking::Disabled => push(&["--thinking", "disabled"]),
            }
            if let Thinking::Adaptive { display: Some(d) } | Thinking::Enabled { display: Some(d), .. } = t {
                push(&["--thinking-display", d]);
            }
        }
        if let Some(e) = self.effort {
            push(&["--effort", e.as_str()]);
        }
        if let Some(n) = self.max_turns {
            push(&["--max-turns", &n.to_string()]);
        }
        if let Some(b) = self.max_budget_usd {
            push(&["--max-budget-usd", &js_num(b)]);
        }
        if let Some(t) = self.task_budget {
            push(&["--task-budget", &t.to_string()]);
        }
        if let Some(m) = &self.model {
            push(&["--model", m]);
        }
        if let Some(ag) = &self.agent {
            push(&["--agent", ag]);
        }
        if !self.betas.is_empty() {
            push(&["--betas", &self.betas.join(",")]);
        }
        if let Some(s) = &self.json_schema {
            push(&["--json-schema", &s.to_string()]);
        }
        if let Some(f) = &self.debug_file {
            push(&["--debug-file", f]);
        } else if self.debug {
            push(&["--debug"]);
        }
        if self.can_use_tool.is_some() {
            push(&["--permission-prompt-tool", "stdio"]);
        } else if let Some(n) = &self.permission_prompt_tool_name {
            push(&["--permission-prompt-tool", n]);
        }
        if self.continue_conversation {
            push(&["--continue"]);
        }
        if let Some(r) = &self.resume {
            push(&["--resume", r]);
        }
        if !allowed.is_empty() {
            push(&["--allowedTools", &allowed.join(",")]);
        }
        if !self.disallowed_tools.is_empty() {
            push(&["--disallowedTools", &self.disallowed_tools.join(",")]);
        }
        match &self.tools {
            Some(Tools::List(l)) => push(&["--tools", &l.join(",")]),
            Some(Tools::Default) => push(&["--tools", "default"]),
            None => {}
        }
        let external: Map<String, Value> = self.mcp_servers.iter().filter_map(|(k, v)| v.external_json().map(|j| (k.clone(), j))).collect();
        if !external.is_empty() {
            push(&["--mcp-config", &json!({ "mcpServers": external }).to_string()]);
        }
        if let Some(src) = &self.setting_sources {
            a.push(format!("--setting-sources={}", src.join(",")));
        }
        let mut push = |xs: &[&str]| a.extend(xs.iter().map(|s| s.to_string()));
        if self.strict_mcp_config {
            push(&["--strict-mcp-config"]);
        }
        push(&["--permission-mode", self.permission_mode.unwrap_or(PermissionMode::Default).as_str()]);
        if self.allow_dangerously_skip_permissions {
            push(&["--allow-dangerously-skip-permissions"]);
        }
        if let Some(fb) = &self.fallback_model {
            push(&["--fallback-model", fb]);
        }
        if self.include_hook_events {
            push(&["--include-hook-events"]);
        }
        if self.include_partial_messages {
            push(&["--include-partial-messages"]);
        }
        for d in &self.additional_directories {
            push(&["--add-dir", d]);
        }
        for p in &self.plugins {
            push(&["--plugin-dir", p]);
        }
        if self.fork_session {
            push(&["--fork-session"]);
        }
        if let Some(r) = &self.resume_session_at {
            push(&["--resume-session-at", r]);
        }
        if let Some(s) = &self.session_id {
            push(&["--session-id", s]);
        }
        if self.persist_session == Some(false) {
            push(&["--no-session-persistence"]);
        }
        if let Some(m) = &self.managed_settings {
            push(&["--managed-settings", &m.to_string()]);
        }
        // extraArgs (+ workload, + settings merged with sandbox), in insertion order like JS.
        let mut extra: Vec<(String, Option<String>)> = self.extra_args.clone();
        if let Some(w) = &self.workload {
            extra.push(("workload".into(), Some(w.clone())));
        }
        let settings_str = self.settings.as_ref().map(|s| match s {
            Settings::Raw(r) => r.clone(),
            Settings::Object(o) => o.to_string(),
        });
        let settings_str = match (&self.sandbox, settings_str) {
            (Some(sb), s) => {
                let mut sb = sb.clone();
                if sb.get("enabled") == Some(&Value::Bool(true)) && sb.get("failIfUnavailable").is_none() {
                    sb["failIfUnavailable"] = json!(true);
                }
                let mut merged = json!({ "sandbox": sb });
                if let Some(s) = &s {
                    match serde_json::from_str::<Value>(s) {
                        Ok(Value::Object(mut o)) => {
                            o.insert("sandbox".into(), merged["sandbox"].take());
                            merged = Value::Object(o);
                        }
                        _ if looks_like_path(s) => {
                            return Err(OptionsError("Cannot use both a settings file path and the sandbox option. Include the sandbox configuration in your settings file instead.".into()))
                        }
                        _ => {}
                    }
                }
                Some(merged.to_string())
            }
            (None, s) => s,
        };
        if let Some(s) = settings_str {
            // JS object semantics: an existing `settings` key keeps its position.
            match extra.iter_mut().find(|(k, _)| k == "settings") {
                Some(slot) => slot.1 = Some(s),
                None => extra.push(("settings".into(), Some(s))),
            }
        }
        for (k, v) in extra {
            a.push(format!("--{k}"));
            if let Some(v) = v {
                a.push(v);
            }
        }

        // env
        let mut env: BTreeMap<String, String> = match &self.env {
            Some(e) => e.clone(),
            None => std::env::vars().collect(),
        };
        env.extend(self.env_overrides.clone());
        env.entry("CLAUDE_CODE_ENTRYPOINT".into()).or_insert_with(|| "sdk-ts".into());
        env.entry("CLAUDE_AGENT_SDK_VERSION".into()).or_insert_with(|| crate::SDK_VERSION.into());
        if self.enable_file_checkpointing {
            env.insert("CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING".into(), "true".into());
        }
        if self.get_oauth_token.is_some() {
            env.insert("CLAUDE_CODE_SDK_HAS_OAUTH_REFRESH".into(), "1".into());
        }
        if self.get_host_auth_token.is_some() {
            env.insert("CLAUDE_CODE_SDK_HAS_HOST_AUTH_REFRESH".into(), "1".into());
        }
        if let Some(pf) = self.tool_config.as_ref().and_then(|t| t["askUserQuestion"]["previewFormat"].as_str()) {
            env.insert("CLAUDE_CODE_QUESTION_PREVIEW_FORMAT".into(), pf.into());
        }
        env.remove("NODE_OPTIONS");
        if env.get("DEBUG_CLAUDE_AGENT_SDK").is_some_and(|v| truthy(v)) {
            env.insert("DEBUG".into(), "1".into());
        } else {
            env.remove("DEBUG");
        }

        // program
        let path = self.path_to_claude_code_executable.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "claude".into());
        let is_js = [".js", ".mjs", ".cjs", ".ts", ".tsx"].iter().any(|e| path.ends_with(e));
        let (program, args) = if is_js {
            let mut full = self.executable_args.clone();
            full.push(path);
            full.extend(a);
            (self.executable.clone().unwrap_or_else(|| "node".into()), full)
        } else {
            (path, a)
        };

        Ok(SpawnPlan { program, args, env, cwd: self.cwd.clone(), initialize: self.initialize_request(hook_ids, sdk_servers) })
    }

    fn initialize_request(&self, hook_ids: &BTreeMap<HookEvent, Vec<Vec<String>>>, sdk_servers: &[String]) -> Value {
        let mut r = Map::new();
        r.insert("subtype".into(), json!("initialize"));
        if !self.hooks.is_empty() {
            let mut h = Map::new();
            for (ev, matchers) in &self.hooks {
                if matchers.is_empty() {
                    continue;
                }
                let ids = &hook_ids[ev];
                let arr: Vec<Value> = matchers
                    .iter()
                    .zip(ids)
                    .map(|(m, ids)| {
                        let mut o = Map::new();
                        if let Some(mt) = &m.matcher {
                            o.insert("matcher".into(), json!(mt));
                        }
                        o.insert("hookCallbackIds".into(), json!(ids));
                        if let Some(t) = m.timeout {
                            o.insert("timeout".into(), json!(t));
                        }
                        Value::Object(o)
                    })
                    .collect();
                h.insert(ev.as_str().into(), Value::Array(arr));
            }
            r.insert("hooks".into(), Value::Object(h));
        }
        if !sdk_servers.is_empty() {
            r.insert("sdkMcpServers".into(), json!(sdk_servers));
        }
        let mut opt = |k: &str, v: Option<Value>| {
            if let Some(v) = v {
                r.insert(k.into(), v);
            }
        };
        opt("jsonSchema", self.json_schema.clone());
        let (sp, append, excl) = match &self.system_prompt {
            SystemPrompt::Empty => (Some(json!([""])), None, None),
            SystemPrompt::Custom(s) => (Some(json!([s])), None, None),
            SystemPrompt::Parts(p) => (Some(json!(p)), None, None),
            SystemPrompt::Preset { append, exclude_dynamic_sections } => (None, append.clone().map(Value::String), exclude_dynamic_sections.map(Value::Bool)),
        };
        opt("systemPrompt", sp);
        opt("appendSystemPrompt", append);
        opt("planModeInstructions", self.plan_mode_instructions.clone().map(Value::String));
        opt("appendSubagentSystemPrompt", self.append_subagent_system_prompt.clone().map(Value::String));
        opt("toolAliases", self.tool_aliases.clone());
        opt("excludeDynamicSections", excl);
        opt("agents", self.agents.clone());
        opt("title", self.title.clone().map(Value::String));
        // TS: `skills: Array.isArray(skills) ? skills : undefined` ('all' only expands allowedTools).
        opt(
            "skills",
            self.skills.as_ref().and_then(|s| match s {
                Skills::All => None,
                Skills::List(l) => Some(json!(l)),
            }),
        );
        opt("webSearchIsolationExemptMcpServers", self.web_search_isolation_exempt_mcp_servers.clone().map(|v| json!(v)));
        opt("promptSuggestions", self.prompt_suggestions.map(Value::Bool));
        opt("agentProgressSummaries", self.agent_progress_summaries.map(Value::Bool));
        opt("forwardSubagentText", self.forward_subagent_text.map(Value::Bool));
        Value::Object(r)
    }

    /// In-process SDK MCP servers declared in `mcp_servers`.
    pub fn sdk_servers(&self) -> Vec<(String, Arc<SdkMcpServer>)> {
        self.mcp_servers.iter().filter_map(|(k, v)| v.sdk_instance().map(|s| (k.clone(), s))).collect()
    }
}

fn truthy(v: &str) -> bool {
    matches!(v.to_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

fn looks_like_path(s: &str) -> bool {
    !s.trim_start().starts_with('{')
}

/// JS number -> string for CLI values (e.g. `--max-budget-usd 1.5`, `2` not `2.0`).
fn js_num(f: f64) -> String {
    if f.fract() == 0.0 && f.abs() < 1e21 {
        format!("{}", f as i64)
    } else {
        format!("{f}")
    }
}
