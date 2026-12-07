//! `codex/utils/sessionProtocolMapper.ts`: Codex events / processor output / thread items ->
//! Happy session-protocol envelopes.
//!
//! Messages are untyped JSON (`serde_json::Value`), like the TS `Record<string, unknown>`; JS
//! semantics (truthiness, `String()`, UTF-16 lengths, `Object.entries` order) are reproduced.

use std::collections::HashMap;

use happy_protocol::messages::strip_leading_task_notification_wrappers;
use happy_protocol::session::{create_envelope, EnvelopeOptions, SessionEnvelope, SessionEvent, SessionRole, SessionUsage, TurnEndStatus};
use indexmap::IndexSet;
use serde_json::{json, Map, Value};
use session_mappers::js::{trim, utf16_len, utf16_prefix};
use sha2::{Digest, Sha256};

use crate::prompt::strip_happy_system_blocks;
use crate::reasoning::ProcessorMessage;
use crate::types::{as_record, js_entries, js_string, JsRecord};

/// `CodexTurnState` (all collections always present; the runner keeps one instance).
#[derive(Debug, Clone, Default)]
pub struct CodexTurnState {
    pub current_turn_id: Option<String>,
    pub started_subagents: IndexSet<String>,
    pub active_subagents: IndexSet<String>,
    pub provider_subagent_to_session_subagent: HashMap<String, String>,
    pub subagent_titles: HashMap<String, String>,
    pub collab_receiver_thread_ids_by_call: HashMap<String, Vec<String>>,
    pub collab_tool_by_call: HashMap<String, String>,
}

impl CodexTurnState {
    pub fn with_turn(turn: Option<&str>) -> Self {
        Self { current_turn_id: turn.map(str::to_owned), ..Default::default() }
    }
}

fn envelope(role: SessionRole, ev: SessionEvent, opts: EnvelopeOptions) -> SessionEnvelope {
    // Every option the mapper passes satisfies the schema refinements (subagents are cuid-like).
    create_envelope(role, ev, opts).expect("valid codex envelope")
}

fn agent(ev: SessionEvent, opts: EnvelopeOptions) -> SessionEnvelope {
    envelope(SessionRole::Agent, ev, opts)
}

fn with_subagent(opts: &EnvelopeOptions, subagent: &str) -> EnvelopeOptions {
    EnvelopeOptions { subagent: Some(subagent.to_owned()), ..opts.clone() }
}

fn with_id(opts: &EnvelopeOptions, id: String) -> EnvelopeOptions {
    EnvelopeOptions { id: Some(id), ..opts.clone() }
}

fn deterministic_session_subagent_id(provider_subagent: &str) -> String {
    let digest = Sha256::digest(format!("codex-subagent:{provider_subagent}").as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("c{}", &hex[..23])
}

fn ensure_session_subagent(provider: &str, map: &mut HashMap<String, String>) -> String {
    map.entry(provider.to_owned()).or_insert_with(|| deterministic_session_subagent_id(provider)).clone()
}

fn maybe_emit_subagent_start(subagent: Option<&str>, opts: &EnvelopeOptions, st: &mut CodexTurnState, out: &mut Vec<SessionEnvelope>) {
    let Some(subagent) = subagent.filter(|s| !s.is_empty()) else { return };
    if st.started_subagents.contains(subagent) {
        return;
    }
    let title = st.subagent_titles.get(subagent).filter(|t| !t.is_empty()).cloned();
    out.push(agent(SessionEvent::Start { title }, with_subagent(opts, subagent)));
    st.started_subagents.insert(subagent.to_owned());
    st.active_subagents.insert(subagent.to_owned());
}

fn maybe_emit_subagent_stop(subagent: &str, opts: &EnvelopeOptions, st: &mut CodexTurnState, out: &mut Vec<SessionEnvelope>) {
    if subagent.is_empty() || !st.active_subagents.contains(subagent) {
        return;
    }
    out.push(agent(SessionEvent::Stop {}, with_subagent(opts, subagent)));
    st.active_subagents.shift_remove(subagent);
}

fn emit_subagent_stops(opts: &EnvelopeOptions, st: &mut CodexTurnState) -> Vec<SessionEnvelope> {
    let out = st.active_subagents.iter().map(|s| agent(SessionEvent::Stop {}, with_subagent(opts, s))).collect();
    st.active_subagents.clear();
    st.started_subagents.clear();
    out
}

fn turn_opts(current_turn_id: Option<&str>, subagent: Option<&str>) -> EnvelopeOptions {
    EnvelopeOptions { turn: current_turn_id.map(str::to_owned), subagent: subagent.map(str::to_owned), ..Default::default() }
}

fn pick_token_count(m: &Map<String, Value>, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|k| match m.get(*k) {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f.trunc() as u64),
        _ => None,
    })
}

fn pick_token_usage(message: &Map<String, Value>) -> Option<SessionUsage> {
    let source = as_record(message.get("last")).or_else(|| as_record(message.get("total"))).unwrap_or(message);
    let input = pick_token_count(source, &["input_tokens", "inputTokens", "input", "prompt_tokens", "promptTokens"]);
    let output = pick_token_count(source, &["output_tokens", "outputTokens", "output", "completion_tokens", "completionTokens"]);
    let cache_creation = pick_token_count(source, &["cache_creation_input_tokens", "cacheCreationInputTokens", "cacheCreation", "cache_write_input_tokens", "cacheWriteInputTokens"]);
    let cache_read = pick_token_count(source, &["cache_read_input_tokens", "cacheReadInputTokens", "cacheRead", "cached_input_tokens", "cachedInputTokens"]);
    let total = pick_token_count(source, &["total_tokens", "totalTokens", "tokensUsed", "usedTokens"]);
    let context_window = pick_token_count(message, &["context_window", "contextWindow", "model_context_window", "modelContextWindow"]);
    if input.is_none() && output.is_none() && cache_creation.is_none() && cache_read.is_none() && total.is_none() {
        return None;
    }
    let output_tokens = output.unwrap_or(0) as i128;
    let cc = cache_creation.unwrap_or(0) as i128;
    let cr = cache_read.unwrap_or(0) as i128;
    let include_cache = matches!((input, total), (Some(i), Some(t)) if t as i128 == i as i128 + output_tokens);
    let input_tokens = match input {
        Some(i) if include_cache => (i as i128 - cc - cr).max(0),
        Some(i) => i as i128,
        None => (total.unwrap_or(0) as i128 - output_tokens - cc - cr).max(0),
    };
    let service_tier = message.get("service_tier").and_then(Value::as_str).or_else(|| message.get("serviceTier").and_then(Value::as_str)).filter(|s| !s.is_empty());
    Some(SessionUsage {
        input_tokens: input_tokens as u64,
        output_tokens: output_tokens as u64,
        cache_creation_input_tokens: cache_creation,
        cache_read_input_tokens: cache_read,
        context_window,
        service_tier: service_tier.map(str::to_owned),
        extra: Map::new(),
    })
}

fn pick_provider_subagent(m: &Map<String, Value>) -> Option<&str> {
    ["subagent", "parent_call_id", "parentCallId", "agent_thread_id", "agentThreadId"].iter().find_map(|k| m.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()))
}

/// `hasCodexSubagentReference` (runCodex.ts).
pub fn has_codex_subagent_reference(m: &Map<String, Value>) -> bool {
    pick_provider_subagent(m).is_some()
}

fn resolve_session_subagent(m: &Map<String, Value>, map: &mut HashMap<String, String>) -> Option<String> {
    pick_provider_subagent(m).map(|p| ensure_session_subagent(p, map))
}

fn pick_call_id(m: &Map<String, Value>) -> String {
    let v = match m.get("call_id") {
        None | Some(Value::Null) => m.get("callId"),
        v => v,
    };
    match v {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => uuid::Uuid::new_v4().to_string(),
    }
}

/// `pickString`: trimmed non-empty string.
fn pick_string(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// `a ?? b` on JSON values (`null` and absent both fall through).
fn coalesce<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    match a {
        None | Some(Value::Null) => b,
        v => v,
    }
}

fn pick_string_array(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned).collect()).unwrap_or_default()
}

fn short_text(v: &str, max: usize) -> String {
    if utf16_len(v) > max {
        format!("{}...", utf16_prefix(v, max - 3))
    } else {
        v.to_owned()
    }
}

fn collab_tool_title(tool: Option<&str>, prompt: Option<&str>) -> String {
    if let Some(p) = prompt {
        return short_text(p, 80);
    }
    match tool {
        Some("spawnAgent") => "Spawn Codex subagent",
        Some("sendInput") => "Send input to Codex subagent",
        Some("resumeAgent") => "Resume Codex subagent",
        Some("wait") => "Wait for Codex subagent",
        Some("closeAgent") => "Close Codex subagent",
        _ => "Codex subagent",
    }
    .into()
}

fn collab_tool_description(tool: Option<&str>, prompt: Option<&str>) -> String {
    let title = collab_tool_title(tool, prompt);
    let Some(p) = prompt else { return title };
    match tool {
        Some("spawnAgent") => format!("Spawn Codex subagent: {}", short_text(p, 120)),
        Some("sendInput") => format!("Send input to Codex subagent: {}", short_text(p, 120)),
        _ => title,
    }
}

fn agents_states(m: &Map<String, Value>) -> Option<&Map<String, Value>> {
    as_record(coalesce(m.get("agents_states"), m.get("agentsStates")))
}

fn resolve_collab_provider_ids(call: &str, m: &Map<String, Value>, st: &mut CodexTurnState) -> Vec<String> {
    let receivers = pick_string_array(coalesce(m.get("receiver_thread_ids"), m.get("receiverThreadIds")));
    if !receivers.is_empty() {
        st.collab_receiver_thread_ids_by_call.insert(call.to_owned(), receivers.clone());
        return receivers;
    }
    if let Some(r) = st.collab_receiver_thread_ids_by_call.get(call).filter(|r| !r.is_empty()) {
        return r.clone();
    }
    let state_ids: Vec<String> = agents_states(m).map(|s| js_entries(s).into_iter().map(|(k, _)| k.clone()).filter(|k| !k.is_empty()).collect()).unwrap_or_default();
    if !state_ids.is_empty() {
        st.collab_receiver_thread_ids_by_call.insert(call.to_owned(), state_ids.clone());
        return state_ids;
    }
    vec![call.to_owned()]
}

fn resolve_collab_tool(call: &str, m: &Map<String, Value>, st: &mut CodexTurnState) -> Option<String> {
    if let Some(t) = pick_string(m.get("tool")) {
        st.collab_tool_by_call.insert(call.to_owned(), t.clone());
        return Some(t);
    }
    st.collab_tool_by_call.get(call).cloned()
}

fn collab_agent_states(m: &Map<String, Value>, subs: &JsRecord) -> Vec<Value> {
    let Some(raw) = agents_states(m) else { return vec![] };
    let mut out = Vec::new();
    for (provider, state) in js_entries(raw) {
        let (Some(session), Some(rec)) = (subs.get(provider), state.as_object()) else { continue };
        let mut o = Map::new();
        o.insert("sessionSubagent".into(), json!(session));
        if let Some(Value::String(s)) = rec.get("status") {
            o.insert("status".into(), json!(s));
        }
        if let Some(v @ (Value::String(_) | Value::Null)) = rec.get("message") {
            o.insert("message".into(), v.clone());
        }
        out.push(Value::Object(o));
    }
    out
}

fn emit_collab_agent_state_messages(out: &mut Vec<SessionEnvelope>, m: &Map<String, Value>, subs: &JsRecord, opts: &EnvelopeOptions) {
    let Some(raw) = agents_states(m) else { return };
    for (provider, state) in js_entries(raw) {
        let (Some(session), Some(rec)) = (subs.get(provider), state.as_object()) else { continue };
        let status = pick_string(rec.get("status"));
        let Some(msg) = pick_string(rec.get("message")) else { continue };
        let prefix = match status {
            Some(s) => format!("Codex subagent {s}"),
            None => "Codex subagent".into(),
        };
        out.push(agent(SessionEvent::Service { text: format!("{prefix}: {msg}") }, with_subagent(opts, session)));
    }
}

fn subagent_activity_service_text(kind: Option<&Value>, agent_path: Option<&str>) -> Option<String> {
    match kind.and_then(Value::as_str) {
        Some("started") => Some(match agent_path {
            Some(p) => format!("Codex subagent started: {p}"),
            None => "Codex subagent started".into(),
        }),
        Some("interrupted") => Some("Codex subagent interrupted".into()),
        _ => None,
    }
}

fn register_codex_subagents(provider_ids: &[String], title: Option<&str>, st: &mut CodexTurnState) -> (Option<String>, JsRecord) {
    let mut subs = JsRecord::default();
    let mut primary = None;
    for p in provider_ids {
        let s = ensure_session_subagent(p, &mut st.provider_subagent_to_session_subagent);
        subs.set(p, s.clone());
        if primary.is_none() {
            primary = Some(s.clone());
        }
        if let Some(t) = title.filter(|t| !t.is_empty()) {
            st.subagent_titles.insert(s, t.to_owned());
        }
    }
    (primary, subs)
}

fn collab_args(m: &Map<String, Value>, primary: Option<&str>, subs: &JsRecord) -> Map<String, Value> {
    let values = subs.values();
    let mut a = Map::new();
    a.insert("tool".into(), json!(pick_string(m.get("tool")).unwrap_or_else(|| "unknown".into())));
    a.insert("status".into(), json!(pick_string(m.get("status")).unwrap_or_else(|| "unknown".into())));
    a.insert("prompt".into(), json!(pick_string(m.get("prompt"))));
    a.insert("model".into(), json!(pick_string(m.get("model"))));
    a.insert("reasoningEffort".into(), json!(pick_string(coalesce(m.get("reasoning_effort"), m.get("reasoningEffort")))));
    a.insert("agentStates".into(), Value::Array(collab_agent_states(m, subs)));
    if let Some(p) = primary {
        a.insert("sessionSubagent".into(), json!(p));
    }
    if !values.is_empty() {
        a.insert("sessionSubagents".into(), json!(values));
    }
    a
}

fn summarize_command(command: Option<&Value>) -> Option<String> {
    match command {
        Some(Value::String(s)) if !trim(s).is_empty() => Some(s.clone()),
        Some(Value::Array(a)) => {
            let joined = a.iter().map(|v| js_string(Some(v))).collect::<Vec<_>>().join(" ");
            let t = trim(&joined);
            (!t.is_empty()).then(|| t.to_owned())
        }
        _ => None,
    }
}

fn command_to_title(command: Option<&str>) -> String {
    match command.filter(|c| !c.is_empty()) {
        None => "Run command".into(),
        Some(c) => {
            let short = if utf16_len(c) > 80 { format!("{}...", utf16_prefix(c, 77)) } else { c.to_owned() };
            format!("Run `{short}`")
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Historical thread items (fork / duplicate / side-chat backfill)

fn seconds_to_ms(v: Option<&Value>) -> Option<i64> {
    v.and_then(Value::as_f64).filter(|f| f.is_finite()).map(|s| (s * 1000.0).round() as i64)
}

/// `turnTimestampMs`: `(startedAt ?? completedAt) * 1000`, else now.
pub fn turn_timestamp_ms(turn: &Value) -> i64 {
    seconds_to_ms(coalesce(turn.get("startedAt"), turn.get("completedAt"))).unwrap_or_else(happy_protocol::session::now_ms)
}

/// `completedTimestampMs`: `(completedAt ?? startedAt) * 1000`, else now.
pub fn completed_timestamp_ms(turn: &Value) -> i64 {
    seconds_to_ms(coalesce(turn.get("completedAt"), turn.get("startedAt"))).unwrap_or_else(happy_protocol::session::now_ms)
}

fn text_from_input_items(items: Option<&Value>) -> Option<String> {
    let items = items?.as_array()?;
    let joined = items.iter().filter(|i| i["type"] == "text").filter_map(|i| i["text"].as_str()).collect::<Vec<_>>().join("\n");
    let t = trim(&joined);
    (!t.is_empty()).then(|| t.to_owned())
}

/// `visibleCodexMessageText`.
pub fn visible_codex_message_text(text: &str) -> Option<String> {
    let visible = strip_leading_task_notification_wrappers(&strip_happy_system_blocks(text));
    (!trim(&visible).is_empty()).then_some(visible)
}

fn reasoning_text(item: &Value) -> Option<String> {
    let mut parts = Vec::new();
    for key in ["summary", "content"] {
        if let Some(a) = item.get(key).and_then(Value::as_array) {
            parts.extend(a.iter().filter_map(Value::as_str).filter(|s| !trim(s).is_empty()));
        }
    }
    let joined = parts.join("\n");
    let t = trim(&joined);
    (!t.is_empty()).then(|| t.to_owned())
}

/// `turnStatus`.
pub fn turn_status(turn: &Value) -> TurnEndStatus {
    match turn.get("status").and_then(Value::as_str) {
        Some("failed") => TurnEndStatus::Failed,
        Some("cancelled" | "canceled" | "aborted" | "interrupted") => TurnEndStatus::Cancelled,
        _ => TurnEndStatus::Completed,
    }
}

/// `isCodexTurnInProgress`.
pub fn is_codex_turn_in_progress(turn: &Value) -> bool {
    matches!(turn.get("status").and_then(Value::as_str), Some("inProgress" | "running" | "active" | "pending"))
}

fn item_id(item: &Value) -> String {
    // `item.id` is required by the thread schema; a missing id stringifies like JS templates.
    match item.get("id") {
        Some(Value::String(s)) => s.clone(),
        other => js_string(other),
    }
}

fn opt_item_id(item: &Value) -> Option<String> {
    item.get("id").and_then(Value::as_str).map(str::to_owned)
}

#[allow(clippy::too_many_arguments)]
fn emit_historical_tool_call(out: &mut Vec<SessionEnvelope>, turn_id: &str, item: &Value, name: &str, title: String, args: Map<String, Value>, output: Option<String>, started_at: i64, completed_at: i64) {
    let id = item_id(item);
    let opts = EnvelopeOptions { turn: Some(turn_id.to_owned()), time: Some(started_at), codex_item_id: opt_item_id(item), ..Default::default() };
    out.push(agent(SessionEvent::ToolCallStart { call: id.clone(), name: name.into(), title: title.clone(), description: title, args }, with_id(&opts, format!("{id}:start"))));
    if let Some(o) = output.filter(|o| !trim(o).is_empty()) {
        out.push(agent(SessionEvent::Text { text: o, thinking: Some(true) }, with_id(&opts, format!("{id}:output"))));
    }
    out.push(agent(SessionEvent::ToolCallEnd { call: id.clone() }, EnvelopeOptions { id: Some(format!("{id}:end")), time: Some(completed_at), ..opts }));
}

/// `mapCodexThreadItemToSessionEnvelopes(turn, item, {startedAt, completedAt}, state)`.
pub fn map_codex_thread_item_to_session_envelopes(turn: &Value, item: &Value, started_at: i64, completed_at: i64, st: &mut CodexTurnState) -> Vec<SessionEnvelope> {
    let turn_id = js_string(turn.get("id"));
    let Some(rec) = item.as_object() else { return vec![] };
    let mut out = Vec::new();
    match rec.get("type").and_then(Value::as_str) {
        Some("userMessage") => {
            let visible = text_from_input_items(rec.get("content")).and_then(|t| visible_codex_message_text(&t));
            if let Some(v) = visible {
                out.push(envelope(SessionRole::User, SessionEvent::text(v), EnvelopeOptions { id: opt_item_id(item), time: Some(started_at), codex_item_id: opt_item_id(item), ..Default::default() }));
            }
        }
        Some("agentMessage") => {
            let text = rec.get("text").and_then(Value::as_str).map(trim).unwrap_or("");
            if let Some(visible) = visible_codex_message_text(text) {
                let subagent = resolve_session_subagent(rec, &mut st.provider_subagent_to_session_subagent);
                let opts = EnvelopeOptions { id: opt_item_id(item), turn: Some(turn_id), time: Some(completed_at), codex_item_id: opt_item_id(item), subagent: subagent.clone(), ..Default::default() };
                maybe_emit_subagent_start(subagent.as_deref(), &opts, st, &mut out);
                out.push(agent(SessionEvent::text(visible), opts));
            }
        }
        Some("reasoning") => {
            if let Some(text) = reasoning_text(item) {
                let subagent = resolve_session_subagent(rec, &mut st.provider_subagent_to_session_subagent);
                let opts = EnvelopeOptions { id: opt_item_id(item), turn: Some(turn_id), time: Some(started_at), codex_item_id: opt_item_id(item), subagent: subagent.clone(), ..Default::default() };
                maybe_emit_subagent_start(subagent.as_deref(), &opts, st, &mut out);
                out.push(agent(SessionEvent::Text { text, thinking: Some(true) }, opts));
            }
        }
        Some("commandExecution") => {
            let command = rec.get("command").and_then(Value::as_str).unwrap_or("").to_owned();
            let mut args = Map::new();
            args.insert("command".into(), json!(command));
            crate::types::copy_present(&mut args, "cwd", rec, "cwd");
            let output = rec.get("aggregatedOutput").and_then(Value::as_str).map(str::to_owned);
            emit_historical_tool_call(&mut out, &turn_id, item, "CodexBash", command_to_title(Some(&command)), args, output, started_at, completed_at);
        }
        Some("fileChange") => {
            let mut args = Map::new();
            crate::types::copy_present(&mut args, "changes", rec, "changes");
            crate::types::copy_present(&mut args, "status", rec, "status");
            emit_historical_tool_call(&mut out, &turn_id, item, "CodexPatch", "Apply patch".into(), args, None, started_at, completed_at);
        }
        Some("mcpToolCall") => {
            let title = format!("{}.{}", js_string(rec.get("server")), js_string(rec.get("tool")));
            let output = match (rec.get("error"), rec.get("result")) {
                (Some(e), _) if !e.is_null() => Some(js_string(Some(e))),
                (_, Some(r)) if !r.is_null() => Some(js_string(Some(r))),
                _ => None,
            };
            let mut args = Map::new();
            crate::types::copy_present(&mut args, "server", rec, "server");
            crate::types::copy_present(&mut args, "tool", rec, "tool");
            crate::types::copy_present(&mut args, "arguments", rec, "arguments");
            emit_historical_tool_call(&mut out, &turn_id, item, "McpTool", title, args, output, started_at, completed_at);
        }
        Some("collabAgentToolCall") => {
            let id = item_id(item);
            let tool = resolve_collab_tool(&id, rec, st);
            let prompt = pick_string(rec.get("prompt"));
            let title = collab_tool_title(tool.as_deref(), prompt.as_deref());
            let providers = resolve_collab_provider_ids(&id, rec, st);
            let (primary, subs) = register_codex_subagents(&providers, Some(&title), st);
            let start_opts = EnvelopeOptions { turn: Some(turn_id.clone()), time: Some(started_at), codex_item_id: opt_item_id(item), ..Default::default() };
            let end_opts = EnvelopeOptions { time: Some(completed_at), ..start_opts.clone() };
            out.push(agent(
                SessionEvent::ToolCallStart {
                    call: id.clone(),
                    name: "CodexSubagent".into(),
                    title,
                    description: collab_tool_description(tool.as_deref(), prompt.as_deref()),
                    args: collab_args(rec, primary.as_deref(), &subs),
                },
                with_id(&start_opts, format!("{id}:start")),
            ));
            for s in subs.values() {
                maybe_emit_subagent_start(Some(&s), &start_opts, st, &mut out);
            }
            if pick_string(rec.get("status")).as_deref() != Some("inProgress") {
                emit_collab_agent_state_messages(&mut out, rec, &subs, &end_opts);
                out.push(agent(SessionEvent::ToolCallEnd { call: id.clone() }, with_id(&end_opts, format!("{id}:end"))));
                if tool.as_deref() == Some("closeAgent") {
                    for s in subs.values() {
                        maybe_emit_subagent_stop(&s, &end_opts, st, &mut out);
                    }
                }
                st.collab_receiver_thread_ids_by_call.remove(&id);
                st.collab_tool_by_call.remove(&id);
            }
        }
        Some("subAgentActivity") => {
            let Some(provider) = pick_string(coalesce(rec.get("agentThreadId"), rec.get("agent_thread_id"))) else { return out };
            let session = ensure_session_subagent(&provider, &mut st.provider_subagent_to_session_subagent);
            let agent_path = pick_string(coalesce(rec.get("agentPath"), rec.get("agent_path")));
            if let Some(p) = &agent_path {
                st.subagent_titles.insert(session.clone(), p.clone());
            }
            let opts = EnvelopeOptions { turn: Some(turn_id), time: Some(started_at), codex_item_id: opt_item_id(item), ..Default::default() };
            maybe_emit_subagent_start(Some(&session), &opts, st, &mut out);
            if let Some(text) = subagent_activity_service_text(rec.get("kind"), agent_path.as_deref()) {
                out.push(agent(SessionEvent::Service { text }, with_subagent(&opts, &session)));
            }
            if rec.get("kind").and_then(Value::as_str) == Some("interrupted") {
                maybe_emit_subagent_stop(&session, &opts, st, &mut out);
            }
        }
        _ => {}
    }
    out
}

/// Per-thread replay state: subagent maps shared across turns, start/active sets per turn.
#[derive(Debug, Default)]
pub struct ThreadReplay {
    pub state: CodexTurnState,
}

impl ThreadReplay {
    /// Envelopes opening `turn` (resets the per-turn subagent sets).
    pub fn begin_turn(&mut self, turn: &Value) -> (SessionEnvelope, i64, i64) {
        let started_at = turn_timestamp_ms(turn);
        let completed_at = completed_timestamp_ms(turn);
        let turn_id = js_string(turn.get("id"));
        self.state.current_turn_id = Some(turn_id.clone());
        self.state.started_subagents.clear();
        self.state.active_subagents.clear();
        let env = agent(SessionEvent::TurnStart {}, EnvelopeOptions { id: Some(format!("{turn_id}:start")), turn: Some(turn_id), time: Some(started_at), ..Default::default() });
        (env, started_at, completed_at)
    }

    /// Envelopes closing `turn` (nothing for in-progress turns).
    pub fn end_turn(&mut self, turn: &Value, completed_at: i64) -> Vec<SessionEnvelope> {
        if is_codex_turn_in_progress(turn) {
            return vec![];
        }
        let turn_id = js_string(turn.get("id"));
        let mut out = emit_subagent_stops(&EnvelopeOptions { turn: Some(turn_id.clone()), time: Some(completed_at), ..Default::default() }, &mut self.state);
        out.push(agent(SessionEvent::TurnEnd { status: turn_status(turn) }, EnvelopeOptions { id: Some(format!("{turn_id}:end")), turn: Some(turn_id), time: Some(completed_at), ..Default::default() }));
        out
    }
}

/// `mapCodexThreadToSessionEnvelopes(thread)`.
pub fn map_codex_thread_to_session_envelopes(thread: &Value) -> Vec<SessionEnvelope> {
    let mut out = Vec::new();
    let mut replay = ThreadReplay::default();
    for turn in thread.get("turns").and_then(Value::as_array).into_iter().flatten() {
        let (start, s, c) = replay.begin_turn(turn);
        out.push(start);
        for item in turn.get("items").and_then(Value::as_array).into_iter().flatten() {
            out.extend(map_codex_thread_item_to_session_envelopes(turn, item, s, c, &mut replay.state));
        }
        out.extend(replay.end_turn(turn, c));
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Live events

fn patch_description(changes: Option<&Value>) -> String {
    let n = match changes {
        Some(Value::Object(m)) => m.len(),
        Some(Value::Array(a)) => a.len(),
        _ => return "Applying patch".into(),
    };
    if n == 1 {
        "Applying patch to 1 file".into()
    } else {
        format!("Applying patch to {n} files")
    }
}

/// JS `/(fail|error)/i.test(s)`.
fn looks_failed(s: &str) -> bool {
    let l = s.to_lowercase();
    l.contains("fail") || l.contains("error")
}

fn pick_turn_end_status(m: &Map<String, Value>, ty: Option<&str>) -> TurnEndStatus {
    match m.get("status").and_then(Value::as_str) {
        Some("completed") => return TurnEndStatus::Completed,
        Some("failed") => return TurnEndStatus::Failed,
        Some("cancelled" | "canceled") => return TurnEndStatus::Cancelled,
        _ => {}
    }
    if ty == Some("turn_aborted") {
        let reason_failed = m.get("reason").and_then(Value::as_str).is_some_and(looks_failed);
        let err = m.get("error");
        let err_failed = matches!(err, Some(Value::String(s)) if !s.is_empty()) || matches!(err, Some(Value::Object(_) | Value::Array(_)));
        return if reason_failed || err_failed { TurnEndStatus::Failed } else { TurnEndStatus::Cancelled };
    }
    if m.get("error").is_some_and(|e| !e.is_null()) {
        return TurnEndStatus::Failed;
    }
    TurnEndStatus::Completed
}

/// `mapCodexMcpMessageToSessionEnvelopes(message, state)`: mutates `state` in place (the TS
/// returns the next state, which the runner stores back).
pub fn map_codex_message_to_session_envelopes(message: &Value, st: &mut CodexTurnState) -> Vec<SessionEnvelope> {
    let empty = Map::new();
    let m = message.as_object().unwrap_or(&empty);
    let ty = m.get("type").and_then(Value::as_str);
    let current = st.current_turn_id.clone();

    match ty {
        Some("task_started") => {
            let turn_id = happy_protocol::cuid2::create_id();
            let env = agent(SessionEvent::TurnStart {}, turn_opts(Some(&turn_id), None));
            st.started_subagents.clear();
            st.active_subagents.clear();
            st.collab_receiver_thread_ids_by_call.clear();
            st.collab_tool_by_call.clear();
            st.current_turn_id = Some(turn_id);
            return vec![env];
        }
        Some("task_complete" | "turn_aborted") => {
            let Some(turn) = current.filter(|t| !t.is_empty()) else {
                st.current_turn_id = None;
                return vec![];
            };
            let opts = turn_opts(Some(&turn), None);
            st.collab_receiver_thread_ids_by_call.clear();
            st.collab_tool_by_call.clear();
            let mut out = emit_subagent_stops(&opts, st);
            out.push(agent(SessionEvent::TurnEnd { status: pick_turn_end_status(m, ty) }, opts));
            st.current_turn_id = None;
            return out;
        }
        Some("token_count") => {
            // Deliberately NO turn id (older apps render turn-bearing service envelopes as rows).
            return pick_token_usage(m).map(|usage| vec![agent(SessionEvent::Service { text: String::new() }, EnvelopeOptions { usage: Some(usage), ..Default::default() })]).unwrap_or_default();
        }
        Some(t @ ("collab_agent_begin" | "collab_agent_end")) => {
            let call = pick_call_id(m);
            let tool = resolve_collab_tool(&call, m, st);
            let prompt = pick_string(m.get("prompt"));
            let title = collab_tool_title(tool.as_deref(), prompt.as_deref());
            let providers = resolve_collab_provider_ids(&call, m, st);
            let (primary, subs) = register_codex_subagents(&providers, Some(&title), st);
            let opts = turn_opts(current.as_deref(), None);
            let mut out = Vec::new();
            if t == "collab_agent_begin" {
                out.push(agent(
                    SessionEvent::ToolCallStart { call, name: "CodexSubagent".into(), title, description: collab_tool_description(tool.as_deref(), prompt.as_deref()), args: collab_args(m, primary.as_deref(), &subs) },
                    opts.clone(),
                ));
                for s in subs.values() {
                    maybe_emit_subagent_start(Some(&s), &opts, st, &mut out);
                }
            } else {
                emit_collab_agent_state_messages(&mut out, m, &subs, &opts);
                out.push(agent(SessionEvent::ToolCallEnd { call: call.clone() }, opts.clone()));
                if tool.as_deref() == Some("closeAgent") {
                    for s in subs.values() {
                        maybe_emit_subagent_stop(&s, &opts, st, &mut out);
                    }
                }
                st.collab_receiver_thread_ids_by_call.remove(&call);
                st.collab_tool_by_call.remove(&call);
            }
            return out;
        }
        Some("subagent_activity") => {
            let Some(provider) = pick_string(coalesce(m.get("agent_thread_id"), m.get("agentThreadId"))) else { return vec![] };
            let session = ensure_session_subagent(&provider, &mut st.provider_subagent_to_session_subagent);
            let agent_path = pick_string(coalesce(m.get("agent_path"), m.get("agentPath")));
            if let Some(p) = &agent_path {
                st.subagent_titles.insert(session.clone(), p.clone());
            }
            let opts = turn_opts(current.as_deref(), None);
            let mut out = Vec::new();
            maybe_emit_subagent_start(Some(&session), &opts, st, &mut out);
            if let Some(text) = subagent_activity_service_text(m.get("kind"), agent_path.as_deref()) {
                out.push(agent(SessionEvent::Service { text }, with_subagent(&opts, &session)));
            }
            if m.get("kind").and_then(Value::as_str) == Some("interrupted") {
                maybe_emit_subagent_stop(&session, &opts, st, &mut out);
            }
            return out;
        }
        _ => {}
    }

    let subagent = resolve_session_subagent(m, &mut st.provider_subagent_to_session_subagent);
    let opts = turn_opts(current.as_deref(), subagent.as_deref());
    let mut out = Vec::new();
    match ty {
        Some("agent_message") => {
            let Some(text) = m.get("message").and_then(Value::as_str) else { return out };
            let Some(visible) = visible_codex_message_text(text) else { return out };
            maybe_emit_subagent_start(subagent.as_deref(), &opts, st, &mut out);
            out.push(agent(SessionEvent::text(visible), opts));
        }
        Some("agent_reasoning" | "agent_reasoning_delta") => {
            let text = m.get("text").and_then(Value::as_str).or_else(|| m.get("delta").and_then(Value::as_str));
            let Some(text) = text.filter(|t| !t.is_empty()) else { return out };
            maybe_emit_subagent_start(subagent.as_deref(), &opts, st, &mut out);
            out.push(agent(SessionEvent::Text { text: text.to_owned(), thinking: Some(true) }, opts));
        }
        Some("exec_command_begin") => {
            let call = pick_call_id(m);
            let mut args = m.clone();
            for k in ["call_id", "callId", "type"] {
                args.shift_remove(k);
            }
            let command = summarize_command(args.get("command"));
            let description = match args.get("description") {
                Some(Value::String(d)) => d.clone(),
                _ => command.clone().unwrap_or_else(|| "Execute command".into()),
            };
            maybe_emit_subagent_start(subagent.as_deref(), &opts, st, &mut out);
            out.push(agent(SessionEvent::ToolCallStart { call, name: "CodexBash".into(), title: command_to_title(command.as_deref()), description, args }, opts));
        }
        Some("exec_command_end" | "patch_apply_end") => {
            let call = pick_call_id(m);
            maybe_emit_subagent_start(subagent.as_deref(), &opts, st, &mut out);
            out.push(agent(SessionEvent::ToolCallEnd { call }, opts));
        }
        Some("patch_apply_begin") => {
            let call = pick_call_id(m);
            let changes = m.get("changes");
            let mut args = Map::new();
            crate::types::copy_present(&mut args, "auto_approved", m, "auto_approved");
            crate::types::copy_present(&mut args, "changes", m, "changes");
            maybe_emit_subagent_start(subagent.as_deref(), &opts, st, &mut out);
            out.push(agent(SessionEvent::ToolCallStart { call, name: "CodexPatch".into(), title: "Apply patch".into(), description: patch_description(changes), args }, opts));
        }
        _ => {}
    }
    out
}

/// `mapCodexProcessorMessageToSessionEnvelopes(message, {currentTurnId})`.
pub fn map_codex_processor_message_to_session_envelopes(message: &ProcessorMessage, current_turn_id: Option<&str>) -> Vec<SessionEnvelope> {
    let opts = turn_opts(current_turn_id, None);
    match message {
        ProcessorMessage::Reasoning { message } => vec![agent(SessionEvent::Text { text: message.clone(), thinking: Some(true) }, opts)],
        ProcessorMessage::ToolCall { call_id, name, input } => {
            let title = match input.get("title") {
                Some(Value::String(t)) => t.clone(),
                _ => format!("{} call", if name.is_empty() { "Tool" } else { name }),
            };
            let name = if name.is_empty() { "unknown".to_owned() } else { name.clone() };
            vec![agent(SessionEvent::ToolCallStart { call: call_id.clone(), name, title: title.clone(), description: title, args: input.clone() }, opts)]
        }
        ProcessorMessage::ToolResult { call_id, content, .. } => {
            let mut out = Vec::new();
            if let Some(c) = content.as_deref().filter(|c| !trim(c).is_empty()) {
                out.push(agent(SessionEvent::Text { text: c.to_owned(), thinking: Some(true) }, opts.clone()));
            }
            out.push(agent(SessionEvent::ToolCallEnd { call: call_id.clone() }, opts));
            out
        }
    }
}
