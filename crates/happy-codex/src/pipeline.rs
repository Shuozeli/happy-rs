//! The body of runCodex.ts `client.setEventHandler(...)` plus the processor resets the main loop
//! performs, as a pure state machine: Codex event in, ordered session outputs out.

use happy_protocol::session::SessionEnvelope;
use serde_json::{Map, Value};

use crate::mapper::{has_codex_subagent_reference, map_codex_message_to_session_envelopes, map_codex_processor_message_to_session_envelopes, CodexTurnState};
use crate::reasoning::{DiffProcessor, ProcessorMessage, ReasoningProcessor};

/// One thing the runner must do with the session, in order.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum Output {
    Envelope(SessionEnvelope),
    /// `session.sendSessionEvent({type: 'message', message})`.
    Message(String),
    /// `session.keepAlive(thinking, 'remote')` after `thinking` changed.
    Thinking(bool),
    /// A `thread_goal_updated` / `thread_goal_cleared` event to apply to the agent state.
    Goal(Value),
}

/// `describeCodexFailure`: the error text of a failed task_complete / turn_aborted, if any.
pub fn describe_codex_failure(msg: &Map<String, Value>) -> Option<String> {
    let err = msg.get("error");
    let has_failure = msg.get("status").and_then(Value::as_str) == Some("failed") || err.is_some_and(|e| !e.is_null());
    if !has_failure {
        return None;
    }
    match err {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Object(o)) => match o.get("message") {
            Some(Value::String(m)) if !m.is_empty() => Some(m.clone()),
            _ => Some("Unknown error".into()),
        },
        _ => Some("Unknown error".into()),
    }
}

#[derive(Debug, Default)]
pub struct CodexEventPipeline {
    pub state: CodexTurnState,
    pub reasoning: ReasoningProcessor,
    pub diff: DiffProcessor,
    pub thinking: bool,
}

impl CodexEventPipeline {
    pub fn new() -> Self {
        Self::default()
    }

    fn processor(&self, msgs: Vec<ProcessorMessage>, out: &mut Vec<Output>) {
        for m in msgs {
            out.extend(map_codex_processor_message_to_session_envelopes(&m, self.state.current_turn_id.as_deref()).into_iter().map(Output::Envelope));
        }
    }

    fn set_thinking(&mut self, t: bool, out: &mut Vec<Output>) {
        if self.thinking != t {
            self.thinking = t;
            out.push(Output::Thinking(t));
        }
    }

    /// The event handler.
    pub fn handle_event(&mut self, msg: &Value) -> Vec<Output> {
        let mut out = Vec::new();
        let empty = Map::new();
        let m = msg.as_object().unwrap_or(&empty);
        let ty = m.get("type").and_then(Value::as_str).unwrap_or("");
        let subagent_scoped = has_codex_subagent_reference(m);

        if matches!(ty, "task_complete" | "turn_aborted") {
            if let Some(f) = describe_codex_failure(m) {
                out.push(Output::Message(format!("Codex error: {f}")));
            }
        }
        if ty == "task_started" {
            self.set_thinking(true, &mut out);
        }
        if matches!(ty, "task_complete" | "turn_aborted") {
            self.set_thinking(false, &mut out);
            self.diff.reset();
        }
        if ty == "agent_reasoning_section_break" && !subagent_scoped {
            let r = self.reasoning.handle_section_break();
            self.processor(r, &mut out);
        }
        if ty == "agent_reasoning_delta" && !subagent_scoped {
            // TS passes `msg.delta` through; a non-string delta concatenates as its String().
            let d = crate::types::js_string(m.get("delta"));
            let r = self.reasoning.process_delta(&d);
            self.processor(r, &mut out);
        }
        if ty == "agent_reasoning" && !subagent_scoped {
            let text = m.get("text").and_then(Value::as_str).map(str::to_owned);
            let r = match text {
                Some(t) => self.reasoning.complete(Some(&t)),
                // `complete(undefined)` falls back to the accumulator.
                None => self.reasoning.complete(None),
            };
            self.processor(r, &mut out);
        }
        if ty == "turn_diff" {
            if let Some(d) = m.get("unified_diff").and_then(Value::as_str).filter(|d| !d.is_empty()) {
                let r = self.diff.process_diff(d);
                self.processor(r, &mut out);
            }
        }
        if matches!(ty, "thread_goal_updated" | "thread_goal_cleared") {
            out.push(Output::Goal(msg.clone()));
        }

        let is_reasoning = matches!(ty, "agent_reasoning_delta" | "agent_reasoning" | "agent_reasoning_section_break");
        let forwardable_subagent_reasoning = subagent_scoped && ty == "agent_reasoning";
        if ty != "turn_diff" && (!is_reasoning || forwardable_subagent_reasoning) {
            out.extend(map_codex_message_to_session_envelopes(msg, &mut self.state).into_iter().map(Output::Envelope));
        }
        out
    }

    /// `reasoningProcessor.abort()` (abort RPC, end of every turn, /clear).
    pub fn abort_reasoning(&mut self) -> Vec<Output> {
        let mut out = Vec::new();
        let r = self.reasoning.abort();
        self.processor(r, &mut out);
        out
    }

    /// The main loop's per-turn `finally`: abort reasoning, reset the diff, thinking off.
    pub fn finish_turn(&mut self) -> Vec<Output> {
        let mut out = self.abort_reasoning();
        self.diff.reset();
        self.thinking = false;
        out.push(Output::Thinking(false));
        out
    }

    /// `/clear`: fresh mapper state (subagent maps included), processors reset, thinking off.
    pub fn clear(&mut self) -> Vec<Output> {
        self.state = CodexTurnState::default();
        let mut out = self.abort_reasoning();
        self.diff.reset();
        self.thinking = false;
        out.push(Output::Thinking(false));
        out
    }
}
