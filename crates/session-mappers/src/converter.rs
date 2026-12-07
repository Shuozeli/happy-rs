//! Port of `happy-cli/src/claude/utils/sdkToLogConverter.ts`.
//!
//! Converts Claude SDK stream messages into transcript lines (`RawJSONLines`). Output key order
//! matches the TS object literals / spreads exactly, and keys whose TS value is `undefined` are
//! omitted (as `JSON.stringify` does).
//!
//! Objects this module builds follow JS property order (array-index keys first, see
//! [`JsObj::into_value`]). Values copied through unchanged from the input keep the input's key
//! order, whereas a JS `JSON.parse` round trip would also hoist integer-like keys in nested
//! objects; only observable for inputs with numeric object keys.

use std::collections::HashMap;

use indexmap::IndexMap;
use serde_json::{Number, Value};

use crate::js::{self, JsObj};

/// TS `ConversionContext` minus `parentUuid` (which the TS class keeps but never reads).
#[derive(Debug, Clone, Default)]
pub struct ConversionContext {
    pub session_id: String,
    pub cwd: String,
    pub version: Option<String>,
    pub git_branch: Option<String>,
}

/// TS `Pick<PermissionResponse, 'approved' | 'mode' | 'reason'>`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PermissionResponseForLookup {
    pub approved: bool,
    pub mode: Option<String>,
    pub reason: Option<String>,
}

/// TS `PermissionResponseLookup` (`get` + `has` of a map keyed by tool-use id).
pub trait PermissionResponseLookup {
    fn get(&self, tool_use_id: &str) -> Option<PermissionResponseForLookup>;
    fn has(&self, tool_use_id: &str) -> bool {
        self.get(tool_use_id).is_some()
    }
}

impl PermissionResponseLookup for HashMap<String, PermissionResponseForLookup> {
    fn get(&self, tool_use_id: &str) -> Option<PermissionResponseForLookup> {
        HashMap::get(self, tool_use_id).cloned()
    }
}

/// Cases where the TS `convert` throws (property read on `null`/`undefined`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConvertError(pub &'static str);

impl std::fmt::Display for ConvertError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TypeError: {}", self.0)
    }
}

impl std::error::Error for ConvertError {}

/// TS `getGitBranch`: `git rev-parse --abbrev-ref HEAD` in `cwd`, trimmed, empty → undefined,
/// any failure → undefined.
fn get_git_branch(cwd: &str) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    let b = js::trim(&s);
    (!b.is_empty()).then(|| b.to_owned())
}

/// Map key for a JS `Map` keyed by an arbitrary truthy JSON value (in practice always a string).
fn js_key(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => format!("\u{0}{other}"),
    }
}

/// TS `SDKToLogConverter`.
pub struct SdkToLogConverter {
    last_uuid: Option<String>,
    /// `context.sessionId`; a JSON value because `updateSessionId` assigns `system.session_id`
    /// unchecked.
    session_id: Value,
    cwd: String,
    version: String,
    git_branch: Option<String>,
    responses: Option<Box<dyn PermissionResponseLookup + Send + Sync>>,
    sidechain_last_uuid: HashMap<String, String>,
    context_window_by_model: IndexMap<String, Number>,
}

impl SdkToLogConverter {
    pub fn new(context: ConversionContext, responses: Option<Box<dyn PermissionResponseLookup + Send + Sync>>) -> Self {
        let git_branch = context.git_branch.or_else(|| get_git_branch(&context.cwd));
        let version = context
            .version
            .or_else(|| std::env::var("npm_package_version").ok())
            .unwrap_or_else(|| "0.0.0".to_owned());
        Self {
            last_uuid: None,
            session_id: Value::String(context.session_id),
            cwd: context.cwd,
            version,
            git_branch,
            responses,
            sidechain_last_uuid: HashMap::new(),
            context_window_by_model: IndexMap::new(),
        }
    }

    /// Update session ID (for when session changes during resume).
    pub fn update_session_id(&mut self, session_id: impl Into<String>) {
        self.session_id = Value::String(session_id.into());
    }

    /// Reset parent chain.
    pub fn reset_parent_chain(&mut self) {
        self.last_uuid = None;
    }

    fn with_context_window(&self, message: Option<&Value>) -> Option<Value> {
        let msg = message?;
        let usage = msg.get("usage");
        if !js::truthy(usage) {
            return Some(msg.clone());
        }
        let Some(model) = js::as_str(msg.get("model")) else { return Some(msg.clone()) };
        let Some(context_window) = self.context_window_by_model.get(model) else { return Some(msg.clone()) };
        let mut usage_obj = JsObj::new();
        usage_obj.spread(usage);
        usage_obj.put("context_window", Value::Number(context_window.clone()));
        let mut out = JsObj::new();
        out.spread(Some(msg));
        out.put("usage", usage_obj.into_value());
        Some(out.into_value())
    }

    fn base_fields(&self, parent_uuid: Option<&str>, is_sidechain: bool, uuid: &str, timestamp: &str) -> JsObj {
        let mut o = JsObj::new();
        o.put("parentUuid", parent_uuid.map_or(Value::Null, |s| Value::String(s.to_owned())));
        o.put("isSidechain", is_sidechain);
        o.put("userType", "external");
        o.put("cwd", self.cwd.clone());
        o.put("sessionId", self.session_id.clone());
        o.put("version", self.version.clone());
        o.set("gitBranch", self.git_branch.clone().map(Value::String));
        o.put("uuid", uuid);
        o.put("timestamp", timestamp);
        o
    }

    /// TS `convert`. `Ok(None)` for `result` messages.
    pub fn convert(&mut self, sdk_message: &Value) -> Result<Option<Value>, ConvertError> {
        let uuid = uuid::Uuid::new_v4().to_string();
        let timestamp = js::iso_timestamp_now();
        if sdk_message.is_null() {
            return Err(ConvertError("sdkMessage is null"));
        }
        let mut parent_uuid = self.last_uuid.clone();
        let mut is_sidechain = false;
        let parent_tool_use_id = sdk_message.get("parent_tool_use_id");
        if js::truthy(parent_tool_use_id) {
            let key = js_key(parent_tool_use_id.unwrap());
            is_sidechain = true;
            parent_uuid = self.sidechain_last_uuid.get(&key).cloned();
            self.sidechain_last_uuid.insert(key, uuid.clone());
        }
        let mut log = self.base_fields(parent_uuid.as_deref(), is_sidechain, &uuid, &timestamp);
        let ty = sdk_message.get("type");

        let log_message: Option<JsObj> = match js::as_str(ty) {
            Some("user") => {
                let meta = sdk_message.get("isSynthetic") == Some(&Value::Bool(true))
                    || sdk_message.get("isMeta") == Some(&Value::Bool(true));
                log.put("type", "user");
                log.set("message", sdk_message.get("message").cloned());
                if js::truthy(parent_tool_use_id) {
                    log.set("parent_tool_use_id", parent_tool_use_id.cloned());
                }
                if meta {
                    log.put("isMeta", true);
                }
                let inner = match sdk_message.get("message") {
                    None | Some(Value::Null) => return Err(ConvertError("user message.message is null/undefined")),
                    Some(m) => m,
                };
                if let Some(Value::Array(contents)) = inner.get("content") {
                    for content in contents {
                        if content.is_null() {
                            return Err(ConvertError("user content block is null"));
                        }
                        if js::as_str(content.get("type")) != Some("tool_result") {
                            continue;
                        }
                        let Some(id) = js::non_empty_str(content.get("tool_use_id")) else { continue };
                        // Non-string truthy ids never match a string-keyed Map in TS either.
                        let Some(responses) = &self.responses else { continue };
                        if responses.has(id) {
                            if let Some(mode) = responses.get(id).and_then(|r| r.mode).filter(|m| !m.is_empty()) {
                                log.put("mode", mode);
                            }
                        }
                    }
                }
                Some(log)
            }
            Some("assistant") => {
                log.put("type", "assistant");
                log.set("message", self.with_context_window(sdk_message.get("message")));
                log.set("requestId", sdk_message.get("requestId").cloned());
                if js::truthy(sdk_message.get("isCompactSummary")) {
                    log.put("isCompactSummary", true);
                }
                if js::truthy(parent_tool_use_id) {
                    log.set("parent_tool_use_id", parent_tool_use_id.cloned());
                }
                Some(log)
            }
            Some("system") => {
                // TS: `systemMsg.subtype === 'init' && systemMsg.session_id` → updateSessionId.
                // The assignment happens after baseFields were built, so this line keeps the old id.
                if js::as_str(sdk_message.get("subtype")) == Some("init") && js::truthy(sdk_message.get("session_id")) {
                    self.session_id = sdk_message.get("session_id").cloned().unwrap();
                }
                log.put("type", "system");
                log.set("subtype", sdk_message.get("subtype").cloned());
                log.set("model", sdk_message.get("model").cloned());
                log.set("tools", sdk_message.get("tools").cloned());
                log.spread(Some(sdk_message));
                Some(log)
            }
            Some("result") => {
                let model_usage = sdk_message.get("modelUsage");
                let entries: Vec<(String, &Value)> = match model_usage {
                    Some(Value::Object(m)) => m.iter().map(|(k, v)| (k.clone(), v)).collect(),
                    Some(Value::Array(a)) => a.iter().enumerate().map(|(i, v)| (i.to_string(), v)).collect(),
                    _ => Vec::new(),
                };
                for (model, usage) in entries {
                    if let Some(Value::Number(n)) = usage.get("contextWindow") {
                        if n.as_f64().is_some_and(|f| f.is_finite() && f > 0.0) {
                            self.context_window_by_model.insert(model, n.clone());
                        }
                    }
                }
                None
            }
            _ => {
                log.spread(Some(sdk_message));
                log.set("type", ty.cloned());
                Some(log)
            }
        };

        let Some(log_message) = log_message else { return Ok(None) };
        if js::as_str(log_message.get("type")) != Some("summary") {
            self.last_uuid = Some(uuid);
        }
        Ok(Some(log_message.into_value()))
    }

    /// TS `convertMany` (`Err` if any conversion throws, like the TS `map`).
    pub fn convert_many(&mut self, sdk_messages: &[Value]) -> Result<Vec<Value>, ConvertError> {
        let mut out = Vec::new();
        for m in sdk_messages {
            if let Some(v) = self.convert(m)? {
                out.push(v);
            }
        }
        Ok(out)
    }

    /// TS `convertSidechainUserMessage`: the Task tool sub-agent prompt as a sidechain user line.
    pub fn convert_sidechain_user_message(&mut self, tool_use_id: &str, content: &str) -> Value {
        let uuid = uuid::Uuid::new_v4().to_string();
        let timestamp = js::iso_timestamp_now();
        self.sidechain_last_uuid.insert(tool_use_id.to_owned(), uuid.clone());
        let mut o = JsObj::new();
        o.put("parentUuid", Value::Null);
        o.put("isSidechain", true);
        o.put("parent_tool_use_id", tool_use_id);
        o.put("userType", "external");
        o.put("cwd", self.cwd.clone());
        o.put("sessionId", self.session_id.clone());
        o.put("version", self.version.clone());
        o.set("gitBranch", self.git_branch.clone().map(Value::String));
        o.put("type", "user");
        o.put("message", serde_json::json!({ "role": "user", "content": content }));
        o.put("uuid", uuid);
        o.put("timestamp", timestamp);
        o.into_value()
    }

    /// TS `generateInterruptedToolResult`: synthetic error tool result for an aborted tool call.
    pub fn generate_interrupted_tool_result(&mut self, tool_use_id: &str, parent_tool_use_id: Option<&str>) -> Value {
        let uuid = uuid::Uuid::new_v4().to_string();
        let timestamp = js::iso_timestamp_now();
        let error_message = "[Request interrupted by user for tool use]";
        let parent_tool_use_id = parent_tool_use_id.filter(|s| !s.is_empty());

        let mut is_sidechain = false;
        let mut parent_uuid = self.last_uuid.clone();
        if let Some(p) = parent_tool_use_id {
            is_sidechain = true;
            parent_uuid = self.sidechain_last_uuid.get(p).cloned();
            self.sidechain_last_uuid.insert(p.to_owned(), uuid.clone());
        }

        let mut o = JsObj::new();
        o.put("type", "user");
        o.put("isSidechain", is_sidechain);
        if let Some(p) = parent_tool_use_id {
            o.put("parent_tool_use_id", p);
        }
        o.put("uuid", uuid.clone());
        o.put(
            "message",
            serde_json::json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "content": error_message,
                    "is_error": true,
                    "tool_use_id": tool_use_id,
                }],
            }),
        );
        o.put("parentUuid", parent_uuid.map_or(Value::Null, Value::String));
        o.put("userType", "external");
        o.put("cwd", self.cwd.clone());
        o.put("sessionId", self.session_id.clone());
        o.put("version", self.version.clone());
        o.set("gitBranch", self.git_branch.clone().map(Value::String));
        o.put("timestamp", timestamp);
        o.put("toolUseResult", format!("Error: {error_message}"));

        self.last_uuid = Some(uuid);
        o.into_value()
    }
}

/// TS `convertSDKToLog` (one-off conversion with a fresh converter).
pub fn convert_sdk_to_log(
    sdk_message: &Value,
    context: ConversionContext,
    responses: Option<Box<dyn PermissionResponseLookup + Send + Sync>>,
) -> Result<Option<Value>, ConvertError> {
    SdkToLogConverter::new(context, responses).convert(sdk_message)
}
