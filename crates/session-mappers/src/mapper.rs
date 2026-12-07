//! Port of `happy-cli/src/claude/utils/sessionProtocolMapper.ts`.
//!
//! Maps Claude transcript lines (`RawJSONLines`, as `serde_json::Value`) to Happy session-protocol
//! envelopes. Ordering of emitted envelopes, branching and optional-field omission follow the TS
//! code line by line; function names mirror the TS ones in snake_case.

use happy_protocol::cuid2;
use happy_protocol::session::{
    create_envelope, EnvelopeError, EnvelopeOptions, SessionEnvelope, SessionEvent, SessionRole, SessionUsage,
    TurnEndStatus,
};
use indexmap::{IndexMap, IndexSet};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::js;

/// TS `ClaudeSessionProtocolState`. The TS optional maps/sets are lazily created; here they are
/// always present (empty == absent). Insertion-ordered containers reproduce JS `Map`/`Set`
/// iteration order (which matters for `task_prompt_to_subagents` and `active_subagents`).
#[derive(Debug, Clone, Default)]
pub struct ClaudeSessionProtocolState {
    pub current_turn_id: Option<String>,
    pub uuid_to_provider_subagent: IndexMap<String, String>,
    pub task_prompt_to_subagents: IndexMap<String, Vec<String>>,
    pub provider_subagent_to_session_subagent: IndexMap<String, String>,
    pub subagent_titles: IndexMap<String, String>,
    pub buffered_subagent_messages: IndexMap<String, Vec<Value>>,
    pub hidden_parent_tool_calls: IndexSet<String>,
    pub started_subagents: IndexSet<String>,
    pub active_subagents: IndexSet<String>,
}

/// TS `ClaudeMapperResult`.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeMapperResult {
    pub current_turn_id: Option<String>,
    pub envelopes: Vec<SessionEnvelope>,
}

/// Cases where the TS function throws.
#[derive(Debug, Clone, PartialEq)]
pub enum MapError {
    /// JS `TypeError` (property read on `null`/`undefined`).
    TypeError(&'static str),
    /// `createEnvelope` schema validation failure (zod).
    Envelope(EnvelopeError),
}

impl std::fmt::Display for MapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MapError::TypeError(s) => write!(f, "TypeError: {s}"),
            MapError::Envelope(e) => write!(f, "envelope: {e}"),
        }
    }
}

impl std::error::Error for MapError {}

impl From<EnvelopeError> for MapError {
    fn from(e: EnvelopeError) -> Self {
        MapError::Envelope(e)
    }
}

type Res<T> = Result<T, MapError>;

fn is_subagent_tool(name: &str) -> bool {
    name == "Task" || name == "Agent"
}

fn should_hide_parent_tool_call(name: &str) -> bool {
    name == "Task"
}

fn current_turn(state: &ClaudeSessionProtocolState) -> Option<&str> {
    state.current_turn_id.as_deref().filter(|s| !s.is_empty())
}

fn pick_provider_subagent(message: &Value) -> Option<String> {
    js::non_empty_str(message.get("parent_tool_use_id"))
        .or_else(|| js::non_empty_str(message.get("parentToolUseId")))
        .map(str::to_owned)
}

/// `'c' + sha256hex("claude-subagent:" + providerSubagent)[0..23]` — a valid cuid2.
pub fn deterministic_session_subagent_id(provider_subagent: &str) -> String {
    let digest = Sha256::digest(format!("claude-subagent:{provider_subagent}").as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("c{}", &hex[..23])
}

fn get_session_subagent(state: &ClaudeSessionProtocolState, provider_subagent: &str) -> Option<String> {
    state.provider_subagent_to_session_subagent.get(provider_subagent).filter(|s| !s.is_empty()).cloned()
}

fn ensure_session_subagent(state: &mut ClaudeSessionProtocolState, provider_subagent: &str) -> String {
    if let Some(existing) = get_session_subagent(state, provider_subagent) {
        return existing;
    }
    let created = deterministic_session_subagent_id(provider_subagent);
    state.provider_subagent_to_session_subagent.insert(provider_subagent.to_owned(), created.clone());
    created
}

fn buffer_subagent_message(state: &mut ClaudeSessionProtocolState, subagent: &str, message: &Value) {
    state.buffered_subagent_messages.entry(subagent.to_owned()).or_default().push(message.clone());
}

fn consume_buffered_subagent_messages(state: &mut ClaudeSessionProtocolState, subagent: &str) -> Vec<Value> {
    state.buffered_subagent_messages.shift_remove(subagent).unwrap_or_default()
}

fn pick_uuid(message: &Value) -> Option<String> {
    js::non_empty_str(message.get("uuid")).map(str::to_owned)
}

fn pick_parent_uuid(message: &Value) -> Option<String> {
    js::non_empty_str(message.get("parentUuid"))
        .or_else(|| js::non_empty_str(message.get("parentUUID")))
        .map(str::to_owned)
}

fn is_sidechain_message(message: &Value) -> bool {
    message.get("isSidechain") == Some(&Value::Bool(true))
}

fn normalize_prompt(prompt: &str) -> &str {
    js::trim(prompt)
}

fn queue_task_prompt_subagent(state: &mut ClaudeSessionProtocolState, prompt: &str, subagent: &str) {
    let normalized = normalize_prompt(prompt);
    if normalized.is_empty() {
        return;
    }
    let queue = state.task_prompt_to_subagents.entry(normalized.to_owned()).or_default();
    if !queue.iter().any(|s| s == subagent) {
        queue.push(subagent.to_owned());
    }
}

fn consume_task_prompt_subagent(state: &mut ClaudeSessionProtocolState, prompt: &str) -> Option<String> {
    let normalized = normalize_prompt(prompt);
    if normalized.is_empty() {
        return None;
    }
    let queue = state.task_prompt_to_subagents.get_mut(normalized)?;
    if queue.is_empty() {
        return None;
    }
    let subagent = queue.remove(0);
    if queue.is_empty() {
        state.task_prompt_to_subagents.shift_remove(normalized);
    }
    Some(subagent)
}

fn consume_single_pending_task_subagent(state: &mut ClaudeSessionProtocolState) -> Option<String> {
    let mut candidate: Option<(String, String)> = None;
    for (prompt, queue) in &state.task_prompt_to_subagents {
        if queue.is_empty() {
            continue;
        }
        if candidate.is_some() {
            return None;
        }
        candidate = Some((prompt.clone(), queue[0].clone()));
    }
    let (key, subagent) = candidate?;
    if key.is_empty() || subagent.is_empty() {
        return None;
    }
    let queue = state.task_prompt_to_subagents.get_mut(&key)?;
    queue.remove(0);
    if queue.is_empty() {
        state.task_prompt_to_subagents.shift_remove(&key);
    }
    Some(subagent)
}

fn pick_sidechain_root_prompt(message: &Value) -> Option<String> {
    if js::as_str(message.get("type")) != Some("user") {
        return None;
    }
    let content = message.get("message").and_then(|m| m.get("content"));
    let normalized = normalize_prompt(js::as_str(content)?);
    (!normalized.is_empty()).then(|| normalized.to_owned())
}

fn resolve_provider_subagent(message: &Value, state: &mut ClaudeSessionProtocolState) -> Option<String> {
    if let Some(explicit) = pick_provider_subagent(message) {
        return Some(explicit);
    }

    let parent_uuid = pick_parent_uuid(message);
    if let Some(parent) = &parent_uuid {
        if let Some(inherited) = state.uuid_to_provider_subagent.get(parent).filter(|s| !s.is_empty()) {
            return Some(inherited.clone());
        }
    }

    if !is_sidechain_message(message) {
        return None;
    }

    if let Some(prompt) = pick_sidechain_root_prompt(message) {
        if let Some(matched) = consume_task_prompt_subagent(state, &prompt) {
            return Some(matched);
        }
    }

    if parent_uuid.is_none() {
        return consume_single_pending_task_subagent(state);
    }
    None
}

fn remember_subagent_for_message(message: &Value, state: &mut ClaudeSessionProtocolState, provider_subagent: Option<&str>) {
    let Some(provider_subagent) = provider_subagent else { return };
    let Some(uuid) = pick_uuid(message) else { return };
    state.uuid_to_provider_subagent.insert(uuid, provider_subagent.to_owned());
}

fn plain_object(input: Option<&Value>) -> Option<&Map<String, Value>> {
    input.and_then(Value::as_object)
}

fn pick_task_prompt(input: Option<&Value>) -> Option<String> {
    let prompt = js::as_str(plain_object(input)?.get("prompt"))?;
    let normalized = normalize_prompt(prompt);
    (!normalized.is_empty()).then(|| normalized.to_owned())
}

fn pick_task_title(input: Option<&Value>) -> Option<String> {
    let obj = plain_object(input)?;
    for key in ["description", "title", "subagent_type"] {
        if let Some(value) = js::as_str(obj.get(key)) {
            let t = js::trim(value);
            if !t.is_empty() {
                return Some(t.to_owned());
            }
        }
    }
    None
}

fn set_subagent_title(state: &mut ClaudeSessionProtocolState, subagent: &str, title: Option<&str>) {
    let Some(title) = title else { return };
    let t = js::trim(title);
    if t.is_empty() {
        return;
    }
    state.subagent_titles.insert(subagent.to_owned(), t.to_owned());
}

fn env(role: SessionRole, ev: SessionEvent, turn: Option<&str>, subagent: Option<&str>, claude_uuid: Option<&str>) -> Res<SessionEnvelope> {
    Ok(create_envelope(
        role,
        ev,
        EnvelopeOptions {
            turn: turn.map(str::to_owned),
            subagent: subagent.map(str::to_owned),
            claude_uuid: claude_uuid.map(str::to_owned),
            ..Default::default()
        },
    )?)
}

fn maybe_emit_subagent_start(
    state: &mut ClaudeSessionProtocolState,
    turn: &str,
    subagent: Option<&str>,
    envelopes: &mut Vec<SessionEnvelope>,
) -> Res<()> {
    let Some(subagent) = subagent else { return Ok(()) };
    if state.started_subagents.contains(subagent) {
        return Ok(());
    }
    let title = state.subagent_titles.get(subagent).filter(|t| !t.is_empty()).cloned();
    envelopes.push(env(SessionRole::Agent, SessionEvent::Start { title }, Some(turn), Some(subagent), None)?);
    state.started_subagents.insert(subagent.to_owned());
    state.active_subagents.insert(subagent.to_owned());
    Ok(())
}

fn maybe_emit_subagent_stop(
    state: &mut ClaudeSessionProtocolState,
    turn: &str,
    subagent: &str,
    envelopes: &mut Vec<SessionEnvelope>,
) -> Res<()> {
    if !state.active_subagents.contains(subagent) {
        return Ok(());
    }
    envelopes.push(env(SessionRole::Agent, SessionEvent::Stop {}, Some(turn), Some(subagent), None)?);
    state.active_subagents.shift_remove(subagent);
    Ok(())
}

fn emit_active_subagent_stops(state: &mut ClaudeSessionProtocolState, turn: &str, envelopes: &mut Vec<SessionEnvelope>) -> Res<()> {
    for subagent in &state.active_subagents {
        envelopes.push(env(SessionRole::Agent, SessionEvent::Stop {}, Some(turn), Some(subagent), None)?);
    }
    state.active_subagents.clear();
    Ok(())
}

fn clear_subagent_tracking(state: &mut ClaudeSessionProtocolState) {
    state.uuid_to_provider_subagent.clear();
    state.task_prompt_to_subagents.clear();
    state.provider_subagent_to_session_subagent.clear();
    state.subagent_titles.clear();
    state.buffered_subagent_messages.clear();
    state.hidden_parent_tool_calls.clear();
    state.started_subagents.clear();
    state.active_subagents.clear();
}

fn ensure_turn(state: &mut ClaudeSessionProtocolState, envelopes: &mut Vec<SessionEnvelope>) -> Res<String> {
    if let Some(turn) = current_turn(state) {
        return Ok(turn.to_owned());
    }
    let turn_id = cuid2::create_id();
    envelopes.push(env(SessionRole::Agent, SessionEvent::TurnStart {}, Some(&turn_id), None, None)?);
    state.current_turn_id = Some(turn_id.clone());
    Ok(turn_id)
}

/// TS `usageFromClaudeMessage`: `{ ...usage, service_tier: usage.service_tier ?? undefined }`.
///
/// Divergence (unrepresentable in the typed [`SessionUsage`]): TS forwards *any* truthy `usage`
/// value unvalidated; here a usage block that does not fit `SessionUsage` (missing/non-integer
/// `input_tokens`/`output_tokens`, non-string `service_tier`, …) yields no usage. Real Claude
/// transcripts always carry well-formed usage.
fn usage_from_claude_message(message: &Value) -> Option<SessionUsage> {
    if js::as_str(message.get("type")) != Some("assistant") {
        return None;
    }
    let usage = message.get("message").and_then(|m| m.get("usage"));
    if !js::truthy(usage) {
        return None;
    }
    let mut obj = usage?.as_object()?.clone();
    if obj.get("service_tier") == Some(&Value::Null) {
        obj.remove("service_tier");
    }
    serde_json::from_value(Value::Object(obj)).ok()
}

fn can_carry_usage(envelope: &SessionEnvelope) -> bool {
    !matches!(
        envelope.ev,
        SessionEvent::TurnStart {} | SessionEvent::TurnEnd { .. } | SessionEvent::Start { .. } | SessionEvent::Stop {}
    )
}

/// Attaches usage to the last usage-capable envelope at or after `first_candidate_index`.
// TS quirk kept: the scan also covers envelopes produced by replaying buffered subagent messages,
// so a parent assistant message's usage can overwrite the usage of a replayed child envelope.
fn attach_usage_to_last_envelope(envelopes: &mut [SessionEnvelope], first_candidate_index: usize, usage: Option<SessionUsage>) {
    let Some(usage) = usage else { return };
    for e in envelopes[first_candidate_index..].iter_mut().rev() {
        if can_carry_usage(e) {
            e.usage = Some(usage);
            return;
        }
    }
}

fn close_turn(state: &mut ClaudeSessionProtocolState, status: TurnEndStatus, envelopes: &mut Vec<SessionEnvelope>) -> Res<()> {
    let Some(turn) = current_turn(state).map(str::to_owned) else { return Ok(()) };
    emit_active_subagent_stops(state, &turn, envelopes)?;
    envelopes.push(env(SessionRole::Agent, SessionEvent::TurnEnd { status }, Some(&turn), None, None)?);
    state.current_turn_id = None;
    clear_subagent_tracking(state);
    Ok(())
}

fn tool_title(name: &str, input: Option<&Value>) -> String {
    if let Some(Value::String(description)) = input.and_then(|i| i.get("description")) {
        if !js::trim(description).is_empty() {
            return if js::utf16_len(description) > 80 {
                format!("{}...", js::utf16_prefix(description, 77))
            } else {
                description.clone()
            };
        }
    }
    format!("{name} call")
}

fn to_tool_args(input: Option<&Value>) -> Map<String, Value> {
    match input {
        Some(Value::Object(m)) => m.clone(),
        None => Map::new(),
        Some(other) => {
            let mut m = Map::new();
            m.insert("input".into(), other.clone());
            m
        }
    }
}

/// TS `closeClaudeTurnWithStatus`.
pub fn close_claude_turn_with_status(state: &mut ClaudeSessionProtocolState, status: TurnEndStatus) -> Result<ClaudeMapperResult, MapError> {
    let mut envelopes = Vec::new();
    close_turn(state, status, &mut envelopes)?;
    Ok(ClaudeMapperResult { current_turn_id: state.current_turn_id.clone(), envelopes })
}

/// TS `mapClaudeLogMessageToSessionEnvelopes`.
pub fn map_claude_log_message_to_session_envelopes(message: &Value, state: &mut ClaudeSessionProtocolState) -> Result<ClaudeMapperResult, MapError> {
    let envelopes = map_internal(message, state)?;
    Ok(ClaudeMapperResult { current_turn_id: state.current_turn_id.clone(), envelopes })
}

fn replay_buffered(state: &mut ClaudeSessionProtocolState, call: &str, envelopes: &mut Vec<SessionEnvelope>) -> Res<()> {
    for buffered in consume_buffered_subagent_messages(state, call) {
        envelopes.extend(map_internal(&buffered, state)?);
    }
    Ok(())
}

fn map_internal(message: &Value, state: &mut ClaudeSessionProtocolState) -> Res<Vec<SessionEnvelope>> {
    if message.is_null() {
        return Err(MapError::TypeError("message is null"));
    }
    let mut envelopes: Vec<SessionEnvelope> = Vec::new();
    let claude_uuid = pick_uuid(message);
    let claude_uuid = claude_uuid.as_deref();
    let provider_subagent = resolve_provider_subagent(message, state);
    let subagent = provider_subagent.as_deref().and_then(|p| get_session_subagent(state, p));
    let subagent = subagent.as_deref();
    remember_subagent_for_message(message, state, provider_subagent.as_deref());

    if let (Some(p), None) = (&provider_subagent, subagent) {
        buffer_subagent_message(state, p, message);
        return Ok(Vec::new());
    }

    let ty = js::as_str(message.get("type"));
    if ty == Some("summary") || ty == Some("system") || js::truthy(message.get("isCompactSummary")) {
        return Ok(envelopes);
    }

    if ty == Some("assistant") {
        let first_usage_candidate_index = envelopes.len();
        let usage = usage_from_claude_message(message);
        let turn_id = ensure_turn(state, &mut envelopes)?;
        let turn = Some(turn_id.as_str());
        maybe_emit_subagent_start(state, &turn_id, subagent, &mut envelopes)?;
        let empty = Vec::new();
        let blocks = match message.get("message").and_then(|m| m.get("content")) {
            Some(Value::Array(a)) => a,
            _ => &empty,
        };

        for block in blocks {
            if block.is_null() {
                return Err(MapError::TypeError("assistant content block is null"));
            }
            let btype = js::as_str(block.get("type"));
            if btype == Some("text") {
                if let Some(text) = js::as_str(block.get("text")) {
                    envelopes.push(env(SessionRole::Agent, SessionEvent::text(text), turn, subagent, claude_uuid)?);
                    continue;
                }
            }
            if btype == Some("thinking") {
                if let Some(thinking) = js::as_str(block.get("thinking")) {
                    let ev = SessionEvent::Text { text: thinking.to_owned(), thinking: Some(true) };
                    envelopes.push(env(SessionRole::Agent, ev, turn, subagent, claude_uuid)?);
                    continue;
                }
            }
            if btype == Some("tool_use") {
                let call = js::non_empty_str(block.get("id")).map(str::to_owned).unwrap_or_else(cuid2::create_id);
                let name = js::non_empty_str(block.get("name")).unwrap_or("unknown").to_owned();
                let input = block.get("input");
                let base_args = to_tool_args(input);
                let title = tool_title(&name, input);
                let session_subagent_for_call = ensure_session_subagent(state, &call);
                if is_subagent_tool(&name) {
                    let prompt = pick_task_prompt(input);
                    if let Some(p) = &prompt {
                        queue_task_prompt_subagent(state, p, &call);
                    }
                    let title = pick_task_title(input).or(prompt);
                    set_subagent_title(state, &session_subagent_for_call, title.as_deref());
                }
                if should_hide_parent_tool_call(&name) {
                    state.hidden_parent_tool_calls.insert(call.clone());
                    replay_buffered(state, &call, &mut envelopes)?;
                    continue;
                }
                let mut args = base_args;
                if is_subagent_tool(&name) {
                    args.insert("sessionSubagent".into(), Value::String(session_subagent_for_call));
                }
                let ev = SessionEvent::ToolCallStart { call: call.clone(), name, title: title.clone(), description: title, args };
                envelopes.push(env(SessionRole::Agent, ev, turn, subagent, None)?);
                replay_buffered(state, &call, &mut envelopes)?;
            }
        }

        attach_usage_to_last_envelope(&mut envelopes, first_usage_candidate_index, usage);
        return Ok(envelopes);
    }

    if ty == Some("user") {
        // SDK-injected synthetic user messages (isMeta) are never shown.
        if js::truthy(message.get("isMeta")) {
            return Ok(envelopes);
        }
        let inner = match message.get("message") {
            None | Some(Value::Null) => return Err(MapError::TypeError("user message.message is null/undefined")),
            Some(m) => m,
        };
        let content = inner.get("content");
        // Note: `isSidechain` is a truthiness check here but `=== true` in resolve_provider_subagent
        // (TS inconsistency, kept).
        let is_sidechain = js::truthy(message.get("isSidechain"));
        if let Some(text) = js::as_str(content) {
            if is_sidechain {
                let turn_id = ensure_turn(state, &mut envelopes)?;
                maybe_emit_subagent_start(state, &turn_id, subagent, &mut envelopes)?;
                envelopes.push(env(SessionRole::Agent, SessionEvent::text(text), Some(&turn_id), subagent, claude_uuid)?);
            } else {
                close_turn(state, TurnEndStatus::Completed, &mut envelopes)?;
                envelopes.push(env(SessionRole::User, SessionEvent::text(text), None, None, claude_uuid)?);
            }
            return Ok(envelopes);
        }

        let empty = Vec::new();
        let blocks = match content {
            Some(Value::Array(a)) => a,
            _ => &empty,
        };
        if blocks.is_empty() {
            return Ok(envelopes);
        }

        let has_tool_result = blocks.iter().any(|b| js::as_str(b.get("type")) == Some("tool_result"));
        if !is_sidechain && !has_tool_result {
            close_turn(state, TurnEndStatus::Completed, &mut envelopes)?;
            for block in blocks {
                if block.is_null() {
                    return Err(MapError::TypeError("user content block is null"));
                }
                if js::as_str(block.get("type")) == Some("text") {
                    if let Some(text) = js::as_str(block.get("text")) {
                        if !js::trim(text).is_empty() {
                            envelopes.push(env(SessionRole::User, SessionEvent::text(text), None, None, claude_uuid)?);
                        }
                    }
                }
            }
            return Ok(envelopes);
        }

        let turn_id = ensure_turn(state, &mut envelopes)?;
        if is_sidechain {
            maybe_emit_subagent_start(state, &turn_id, subagent, &mut envelopes)?;
        }
        for block in blocks {
            if block.is_null() {
                return Err(MapError::TypeError("user content block is null"));
            }
            let btype = js::as_str(block.get("type"));
            if btype == Some("tool_result") {
                if let Some(tool_use_id) = js::non_empty_str(block.get("tool_use_id")) {
                    let session_subagent_for_tool_result = get_session_subagent(state, tool_use_id);
                    if !is_sidechain {
                        if state.hidden_parent_tool_calls.contains(tool_use_id) {
                            if let Some(s) = &session_subagent_for_tool_result {
                                maybe_emit_subagent_stop(state, &turn_id, s, &mut envelopes)?;
                            }
                            state.hidden_parent_tool_calls.shift_remove(tool_use_id);
                            continue;
                        }
                        if let Some(s) = &session_subagent_for_tool_result {
                            maybe_emit_subagent_stop(state, &turn_id, s, &mut envelopes)?;
                        }
                    }
                    let ev = SessionEvent::ToolCallEnd { call: tool_use_id.to_owned() };
                    envelopes.push(env(SessionRole::Agent, ev, Some(&turn_id), subagent, None)?);
                    continue;
                }
            }
            if btype == Some("text") {
                if let Some(text) = js::as_str(block.get("text")) {
                    if !js::trim(text).is_empty() {
                        envelopes.push(env(SessionRole::Agent, SessionEvent::text(text), Some(&turn_id), subagent, claude_uuid)?);
                    }
                }
            }
        }
        return Ok(envelopes);
    }

    Ok(envelopes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subagent_id_is_cuid() {
        let id = deterministic_session_subagent_id("toolu_1");
        assert_eq!(id.len(), 24);
        assert!(cuid2::is_cuid(&id));
    }
}
