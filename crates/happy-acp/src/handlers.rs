//! `agent/acp/sessionUpdateHandlers.ts`: ACP `session/update` -> [`AgentMessage`]s, tool-call
//! tracking and idle detection.
//!
//! Handlers work on the (zod-normalized) update JSON and a [`HandlerCtx`], which owns the
//! tracking state and the two kinds of timers (the idle timer and per-tool-call timeouts). Timer
//! expiry is delivered back through [`idle_timeout_fired`] / [`tool_call_timeout_fired`], so the
//! same code runs with tokio timers in [`crate::backend`] and with a fake clock in tests.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

use crate::message::{AgentMessage, AgentStatus};
use crate::transport::TransportHandler;

pub const DEFAULT_IDLE_TIMEOUT_MS: u64 = 500;
pub const DEFAULT_TOOL_CALL_TIMEOUT_MS: u64 = 120_000;

/// Tool-call bookkeeping shared by the handlers (`activeToolCalls`, `toolCallStartTimes`,
/// `toolCallTimeouts` keys, `toolCallIdToNameMap`).
#[derive(Debug, Default, Clone)]
pub struct ToolTracking {
    pub active: HashSet<String>,
    pub start_times: HashMap<String, i64>,
    /// Tool call ids with a pending timeout (the timer handle lives in the context).
    pub timeouts: HashSet<String>,
    pub id_to_name: HashMap<String, String>,
}

/// `HandlerContext`.
pub trait HandlerCtx {
    fn transport(&self) -> &dyn TransportHandler;
    fn tools(&mut self) -> &mut ToolTracking;
    fn tool_call_count_since_prompt(&self) -> u64;
    fn emit(&mut self, msg: AgentMessage);
    /// `emitIdleStatus`: emit `status: idle` and resolve a pending `waitForResponseComplete`.
    fn emit_idle_status(&mut self);
    fn clear_idle_timeout(&mut self);
    /// Arms the idle timer; on expiry the owner calls [`idle_timeout_fired`].
    fn set_idle_timeout(&mut self, ms: u64);
    /// Arms a tool-call timeout; on expiry the owner calls [`tool_call_timeout_fired`].
    fn set_tool_call_timeout(&mut self, tool_call_id: &str, ms: u64);
    fn clear_tool_call_timeout(&mut self, tool_call_id: &str);
    fn now_ms(&self) -> i64;
}

/// `HandlerResult`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandlerResult {
    pub handled: bool,
    pub tool_call_count_since_prompt: Option<u64>,
}

impl HandlerResult {
    fn handled(h: bool) -> Self {
        Self {
            handled: h,
            tool_call_count_since_prompt: None,
        }
    }
}

fn truthy(v: Option<&Value>) -> bool {
    session_mappers::js::truthy(v)
}

/// `typeof x === 'string' ? x : undefined`.
fn str_of(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str)
}

/// `parseArgsFromContent`.
pub fn parse_args_from_content(content: Option<&Value>) -> Map<String, Value> {
    match content {
        Some(Value::Array(a)) => {
            let mut m = Map::new();
            m.insert("items".into(), Value::Array(a.clone()));
            m
        }
        Some(Value::Object(o)) => o.clone(),
        _ => Map::new(),
    }
}

/// JS `JSON.stringify` of a JSON value (no `undefined` inside parsed JSON).
pub fn js_stringify(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

/// `extractErrorDetail`.
pub fn extract_error_detail(content: Option<&Value>) -> Option<String> {
    let content = content?;
    if !truthy(Some(content)) {
        return None;
    }
    match content {
        Value::String(s) => Some(s.clone()),
        Value::Object(obj) => {
            if truthy(obj.get("error")) {
                let error = &obj["error"];
                if let Value::String(s) = error {
                    return Some(s.clone());
                }
                if let Value::Object(e) = error {
                    if let Some(Value::String(m)) = e.get("message") {
                        return Some(m.clone());
                    }
                }
                return Some(js_stringify(error));
            }
            if let Some(Value::String(m)) = obj.get("message") {
                return Some(m.clone());
            }
            let status = str_of(obj.get("status")).filter(|s| !s.is_empty());
            let reason = str_of(obj.get("reason")).filter(|s| !s.is_empty());
            Some(
                status.or(reason).map(str::to_owned).unwrap_or_else(|| {
                    session_mappers::js::utf16_prefix(&js_stringify(content), 500)
                }),
            )
        }
        _ => None,
    }
}

/// `formatDuration`.
pub fn format_duration(start: Option<i64>, now: i64) -> String {
    match start.filter(|s| *s != 0) {
        None => "unknown".into(),
        Some(s) => format!("{:.2}s", (now - s) as f64 / 1000.0),
    }
}

/// `/^\*\*[^*]+\*\*\n/`
fn is_thinking_text(text: &str) -> bool {
    let Some(rest) = text.strip_prefix("**") else {
        return false;
    };
    let Some(end) = rest.find("**") else {
        return false;
    };
    end > 0 && !rest[..end].contains('*') && rest[end + 2..].starts_with('\n')
}

fn text_of_content(update: &Value) -> Option<&str> {
    // `!content || typeof content !== 'object' || !('text' in content)` then `typeof text === 'string'`.
    match update.get("content") {
        Some(Value::Object(o)) => o.get("text").and_then(Value::as_str),
        Some(Value::Array(_)) => None,
        _ => None,
    }
}

/// `handleAgentMessageChunk`.
pub fn handle_agent_message_chunk(update: &Value, ctx: &mut dyn HandlerCtx) -> HandlerResult {
    let Some(text) = text_of_content(update) else {
        return HandlerResult::handled(false);
    };
    let text = text.to_owned();
    if is_thinking_text(&text) {
        ctx.emit(AgentMessage::event(
            "thinking",
            serde_json::json!({"text": text, "streaming": true}),
        ));
    } else {
        crate::debug!(
            "[AcpBackend] Received message chunk (length: {})",
            session_mappers::js::utf16_len(&text)
        );
        ctx.emit(AgentMessage::ModelOutput {
            text_delta: Some(text),
            full_text: None,
        });
        ctx.clear_idle_timeout();
        let ms = ctx
            .transport()
            .idle_timeout_ms()
            .unwrap_or(DEFAULT_IDLE_TIMEOUT_MS);
        ctx.set_idle_timeout(ms);
    }
    HandlerResult::handled(true)
}

/// The idle timer callback armed by [`handle_agent_message_chunk`].
pub fn idle_timeout_fired(ctx: &mut dyn HandlerCtx) {
    if ctx.tools().active.is_empty() {
        crate::debug!("[AcpBackend] No more chunks received, emitting idle status");
        ctx.emit_idle_status();
    } else {
        let n = ctx.tools().active.len();
        crate::debug!("[AcpBackend] Delaying idle status - {n} active tool calls");
    }
}

/// `handleAgentThoughtChunk`.
pub fn handle_agent_thought_chunk(update: &Value, ctx: &mut dyn HandlerCtx) -> HandlerResult {
    let Some(text) = text_of_content(update) else {
        return HandlerResult::handled(false);
    };
    ctx.emit(AgentMessage::event(
        "thinking",
        serde_json::json!({"text": text, "streaming": true}),
    ));
    HandlerResult::handled(true)
}

/// `startToolCall`.
pub fn start_tool_call(
    tool_call_id: &str,
    tool_kind: Option<&Value>,
    update: &Value,
    ctx: &mut dyn HandlerCtx,
    source: &str,
) {
    let start = ctx.now_ms();
    let kind_str = str_of(tool_kind).filter(|s| !s.is_empty());
    let is_investigation = ctx
        .transport()
        .is_investigation_tool(tool_call_id, str_of(tool_kind));
    let extracted = ctx.transport().extract_tool_name_from_id(tool_call_id);
    let real_name = extracted.unwrap_or_else(|| kind_str.unwrap_or("unknown").to_owned());
    {
        let t = ctx.tools();
        t.id_to_name
            .insert(tool_call_id.to_owned(), real_name.clone());
        t.active.insert(tool_call_id.to_owned());
        t.start_times.insert(tool_call_id.to_owned(), start);
    }
    crate::debug!(
        "[AcpBackend] Tool call START: {tool_call_id} ({} -> {real_name}){} (from {source})",
        tool_kind
            .map(js_display)
            .unwrap_or_else(|| "undefined".into()),
        if is_investigation {
            " [INVESTIGATION TOOL]"
        } else {
            ""
        }
    );
    let timeout_ms = ctx
        .transport()
        .tool_call_timeout_ms(tool_call_id, str_of(tool_kind))
        .unwrap_or(DEFAULT_TOOL_CALL_TIMEOUT_MS);
    if !ctx.tools().timeouts.contains(tool_call_id) {
        ctx.tools().timeouts.insert(tool_call_id.to_owned());
        ctx.set_tool_call_timeout(tool_call_id, timeout_ms);
    } else {
        crate::debug!("[AcpBackend] Timeout already set for {tool_call_id}, skipping");
    }
    ctx.clear_idle_timeout();
    ctx.emit(AgentMessage::status(AgentStatus::Running));
    let mut args = parse_args_from_content(update.get("content"));
    if let Some(Value::Array(l)) = update.get("locations") {
        args.insert("locations".into(), Value::Array(l.clone()));
    }
    ctx.emit(AgentMessage::ToolCall {
        tool_name: kind_str.unwrap_or("unknown").to_owned(),
        args,
        call_id: tool_call_id.to_owned(),
    });
}

/// The per-tool-call timeout callback armed by [`start_tool_call`].
pub fn tool_call_timeout_fired(ctx: &mut dyn HandlerCtx, tool_call_id: &str) {
    crate::debug!("[AcpBackend] Tool call TIMEOUT: {tool_call_id}, removing from active set");
    let empty = {
        let t = ctx.tools();
        t.active.remove(tool_call_id);
        t.start_times.remove(tool_call_id);
        t.timeouts.remove(tool_call_id);
        t.active.is_empty()
    };
    if empty {
        ctx.emit_idle_status();
    }
}

/// JS template-literal rendering of a JSON value (`${x}`).
fn js_display(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        Value::Object(_) => "[object Object]".into(),
        Value::Array(a) => a
            .iter()
            .map(|x| {
                if x.is_null() {
                    String::new()
                } else {
                    js_display(x)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        other => other.to_string(),
    }
}

fn kind_or_unknown(tool_kind: Option<&Value>) -> String {
    str_of(tool_kind).unwrap_or("unknown").to_owned()
}

fn clear_tool(ctx: &mut dyn HandlerCtx, tool_call_id: &str) {
    let had = {
        let t = ctx.tools();
        t.active.remove(tool_call_id);
        t.start_times.remove(tool_call_id);
        t.timeouts.remove(tool_call_id)
    };
    if had {
        ctx.clear_tool_call_timeout(tool_call_id);
    }
}

/// `completeToolCall`.
pub fn complete_tool_call(
    tool_call_id: &str,
    tool_kind: Option<&Value>,
    content: Option<&Value>,
    ctx: &mut dyn HandlerCtx,
) {
    let kind = kind_or_unknown(tool_kind);
    clear_tool(ctx, tool_call_id);
    crate::debug!(
        "[AcpBackend] Tool call COMPLETED: {tool_call_id} ({kind}). Active tool calls: {}",
        ctx.tools().active.len()
    );
    ctx.emit(AgentMessage::ToolResult {
        tool_name: kind,
        result: content.cloned(),
        call_id: tool_call_id.to_owned(),
    });
    if ctx.tools().active.is_empty() {
        ctx.clear_idle_timeout();
        ctx.emit_idle_status();
    }
}

/// `failToolCall`.
pub fn fail_tool_call(
    tool_call_id: &str,
    status: &str,
    tool_kind: Option<&Value>,
    content: Option<&Value>,
    ctx: &mut dyn HandlerCtx,
) {
    let kind = kind_or_unknown(tool_kind);
    clear_tool(ctx, tool_call_id);
    let detail = extract_error_detail(content);
    crate::debug!(
        "[AcpBackend] Tool call {}: {tool_call_id} ({kind}) error={:?}",
        status.to_uppercase(),
        detail
    );
    let mut result = Map::new();
    result.insert(
        "error".into(),
        Value::String(detail.unwrap_or_else(|| format!("Tool call {status}"))),
    );
    result.insert("status".into(), Value::String(status.to_owned()));
    ctx.emit(AgentMessage::ToolResult {
        tool_name: kind,
        result: Some(Value::Object(result)),
        call_id: tool_call_id.to_owned(),
    });
    if ctx.tools().active.is_empty() {
        ctx.clear_idle_timeout();
        ctx.emit_idle_status();
    }
}

/// `update.kind || 'unknown'` (JS truthiness).
fn kind_or_unknown_value(update: &Value) -> Value {
    match update.get("kind") {
        Some(v) if truthy(Some(v)) => v.clone(),
        _ => Value::String("unknown".into()),
    }
}

/// `handleToolCallUpdate`.
pub fn handle_tool_call_update(update: &Value, ctx: &mut dyn HandlerCtx) -> HandlerResult {
    let status = str_of(update.get("status"));
    let Some(id) = str_of(update.get("toolCallId")).filter(|s| !s.is_empty()) else {
        crate::debug!("[AcpBackend] Tool call update without toolCallId");
        return HandlerResult::handled(false);
    };
    let id = id.to_owned();
    let kind = kind_or_unknown_value(update);
    let mut count = ctx.tool_call_count_since_prompt();
    match status {
        Some("in_progress" | "pending") if !ctx.tools().active.contains(&id) => {
            count += 1;
            start_tool_call(&id, Some(&kind), update, ctx, "tool_call_update");
        }
        Some("completed") => complete_tool_call(&id, Some(&kind), update.get("content"), ctx),
        Some(s @ ("failed" | "cancelled")) => {
            fail_tool_call(&id, s, Some(&kind), update.get("content"), ctx)
        }
        _ => {}
    }
    HandlerResult {
        handled: true,
        tool_call_count_since_prompt: Some(count),
    }
}

/// `handleToolCall`.
pub fn handle_tool_call(update: &Value, ctx: &mut dyn HandlerCtx) -> HandlerResult {
    let id = str_of(update.get("toolCallId")).filter(|s| !s.is_empty());
    let status = update.get("status");
    let in_progress = !truthy(status) || matches!(str_of(status), Some("in_progress" | "pending"));
    let Some(id) = id.filter(|_| in_progress) else {
        return HandlerResult::handled(false);
    };
    if ctx.tools().active.contains(id) {
        return HandlerResult::handled(true);
    }
    let id = id.to_owned();
    start_tool_call(&id, update.get("kind"), update, ctx, "tool_call");
    HandlerResult::handled(true)
}

/// `handleLegacyMessageChunk`.
pub fn handle_legacy_message_chunk(update: &Value, ctx: &mut dyn HandlerCtx) -> HandlerResult {
    if !truthy(update.get("messageChunk")) {
        return HandlerResult::handled(false);
    }
    match update["messageChunk"].get("textDelta") {
        Some(d) if truthy(Some(d)) => {
            // `textDelta?: string` at the type level; any truthy value is forwarded.
            let text = d
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| js_display(d));
            ctx.emit(AgentMessage::ModelOutput {
                text_delta: Some(text),
                full_text: None,
            });
            HandlerResult::handled(true)
        }
        _ => HandlerResult::handled(false),
    }
}

/// `handlePlanUpdate`.
pub fn handle_plan_update(update: &Value, ctx: &mut dyn HandlerCtx) -> HandlerResult {
    if !truthy(update.get("plan")) {
        return HandlerResult::handled(false);
    }
    ctx.emit(AgentMessage::event("plan", update["plan"].clone()));
    HandlerResult::handled(true)
}

/// `handleThinkingUpdate`.
pub fn handle_thinking_update(update: &Value, ctx: &mut dyn HandlerCtx) -> HandlerResult {
    if !truthy(update.get("thinking")) {
        return HandlerResult::handled(false);
    }
    ctx.emit(AgentMessage::event("thinking", update["thinking"].clone()));
    HandlerResult::handled(true)
}

/// `AcpBackend.handleSessionUpdate` dispatch (after the update was validated). Returns the new
/// `toolCallCountSincePrompt` when the dispatch changed it.
pub fn dispatch_session_update(update: &Value, ctx: &mut dyn HandlerCtx) -> Option<u64> {
    let kind = str_of(update.get("sessionUpdate"));
    match kind {
        Some("agent_message_chunk") => {
            handle_agent_message_chunk(update, ctx);
        }
        Some("tool_call_update") => {
            return handle_tool_call_update(update, ctx).tool_call_count_since_prompt
        }
        Some("agent_thought_chunk") => {
            handle_agent_thought_chunk(update, ctx);
        }
        Some("tool_call") => {
            handle_tool_call(update, ctx);
        }
        Some("available_commands_update") => {
            if let Some(c @ Value::Array(_)) = update.get("availableCommands") {
                ctx.emit(AgentMessage::event("available_commands", c.clone()));
            }
        }
        Some("config_option_update" | "config_options_update") => {
            if let Some(c @ Value::Array(_)) = update.get("configOptions") {
                ctx.emit(AgentMessage::event(
                    "config_options_update",
                    serde_json::json!({"configOptions": c}),
                ));
            }
        }
        Some("current_mode_update") => {
            if let Some(id) = str_of(update.get("currentModeId")).filter(|s| !s.is_empty()) {
                ctx.emit(AgentMessage::event(
                    "current_mode_update",
                    serde_json::json!({"currentModeId": id}),
                ));
            }
        }
        _ => {
            handle_legacy_message_chunk(update, ctx);
            handle_plan_update(update, ctx);
            handle_thinking_update(update, ctx);
            if kind.is_some()
                && !truthy(update.get("messageChunk"))
                && !truthy(update.get("plan"))
                && !truthy(update.get("thinking"))
            {
                crate::debug!(
                    "[AcpBackend] Unhandled session update type: {}",
                    kind.unwrap_or_default()
                );
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thinking_regex() {
        assert!(is_thinking_text("**Plan**\nrest"));
        assert!(!is_thinking_text("**Plan** rest\n"));
        assert!(!is_thinking_text("****\n"));
        assert!(!is_thinking_text("**a*b**\n"));
        assert!(!is_thinking_text("x**a**\n"));
    }

    #[test]
    fn error_detail() {
        use serde_json::json;
        assert_eq!(
            extract_error_detail(Some(&json!("boom"))),
            Some("boom".into())
        );
        assert_eq!(extract_error_detail(Some(&json!(""))), None);
        assert_eq!(
            extract_error_detail(Some(&json!({"error": {"message": "m"}}))),
            Some("m".into())
        );
        assert_eq!(
            extract_error_detail(Some(&json!({"error": {"code": 1}}))),
            Some("{\"code\":1}".into())
        );
        assert_eq!(
            extract_error_detail(Some(&json!({"status": "", "reason": "r"}))),
            Some("r".into())
        );
        assert_eq!(
            extract_error_detail(Some(&json!({"a": 1}))),
            Some("{\"a\":1}".into())
        );
        assert_eq!(extract_error_detail(Some(&json!([1]))), None);
    }
}
