//! `agent/acp/AcpSessionManager.ts`: [`AgentMessage`]s -> session-protocol envelopes (turns,
//! buffered text/thinking, tool-call start/end with cuid2 call ids).

use std::collections::HashMap;

use happy_protocol::cuid2::create_id;
use happy_protocol::session::{
    create_envelope, EnvelopeOptions, SessionEnvelope, SessionEvent, SessionRole, TurnEndStatus,
};
use serde_json::Value;

use crate::message::AgentMessage;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    Thinking,
    Output,
}

/// Clock + id source, injectable for deterministic tests.
pub trait Env: Send {
    fn now_ms(&mut self) -> i64;
    fn create_id(&mut self) -> String;
}

pub struct RealEnv;

impl Env for RealEnv {
    fn now_ms(&mut self) -> i64 {
        happy_protocol::session::now_ms()
    }
    fn create_id(&mut self) -> String {
        create_id()
    }
}

pub struct AcpSessionManager {
    current_turn_id: Option<String>,
    acp_call_to_session_call: HashMap<String, String>,
    last_time: i64,
    pending_text: String,
    pending_type: Option<Pending>,
    env: Box<dyn Env>,
}

impl Default for AcpSessionManager {
    fn default() -> Self {
        Self::new()
    }
}

/// `text.replace(/^\n+|\n+$/g, '')`.
fn trim_newlines(s: &str) -> &str {
    s.trim_matches('\n')
}

fn parse_thinking_payload(payload: &Value) -> (String, bool) {
    match payload {
        Value::String(s) => (s.clone(), false),
        Value::Object(o) => (
            o.get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            o.get("streaming") == Some(&Value::Bool(true)),
        ),
        _ => (String::new(), false),
    }
}

impl AcpSessionManager {
    pub fn new() -> Self {
        Self::with_env(Box::new(RealEnv))
    }

    pub fn with_env(env: Box<dyn Env>) -> Self {
        Self {
            current_turn_id: None,
            acp_call_to_session_call: HashMap::new(),
            last_time: 0,
            pending_text: String::new(),
            pending_type: None,
            env,
        }
    }

    pub fn current_turn_id(&self) -> Option<&str> {
        self.current_turn_id.as_deref()
    }

    fn next_time(&mut self) -> i64 {
        self.last_time = (self.last_time + 1).max(self.env.now_ms());
        self.last_time
    }

    fn envelope(&mut self, ev: SessionEvent, turn: Option<String>) -> SessionEnvelope {
        let time = self.next_time();
        let id = self.env.create_id();
        create_envelope(
            SessionRole::Agent,
            ev,
            EnvelopeOptions {
                id: Some(id),
                time: Some(time),
                turn,
                ..Default::default()
            },
        )
        .expect("agent envelope")
    }

    fn turn_env(&mut self, ev: SessionEvent) -> SessionEnvelope {
        let turn = self.current_turn_id.clone();
        self.envelope(ev, turn)
    }

    fn ensure_session_call_id(&mut self, acp_call_id: &str) -> String {
        if let Some(c) = self
            .acp_call_to_session_call
            .get(acp_call_id)
            .filter(|c| !c.is_empty())
        {
            return c.clone();
        }
        let created = self.env.create_id();
        self.acp_call_to_session_call
            .insert(acp_call_id.to_owned(), created.clone());
        created
    }

    fn flush(&mut self) -> Vec<SessionEnvelope> {
        let Some(ty) = self.pending_type.filter(|_| !self.pending_text.is_empty()) else {
            return vec![];
        };
        let text = trim_newlines(&self.pending_text).to_owned();
        self.pending_text.clear();
        self.pending_type = None;
        if text.is_empty() {
            return vec![];
        }
        let ev = match ty {
            Pending::Thinking => SessionEvent::Text {
                text,
                thinking: Some(true),
            },
            Pending::Output => SessionEvent::Text {
                text,
                thinking: None,
            },
        };
        vec![self.turn_env(ev)]
    }

    /// `startTurn()`.
    pub fn start_turn(&mut self) -> Vec<SessionEnvelope> {
        if self.current_turn_id.is_some() {
            return vec![];
        }
        let id = self.env.create_id();
        self.current_turn_id = Some(id.clone());
        self.acp_call_to_session_call.clear();
        vec![self.envelope(SessionEvent::TurnStart {}, Some(id))]
    }

    /// `endTurn(status)`.
    pub fn end_turn(&mut self, status: TurnEndStatus) -> Vec<SessionEnvelope> {
        let mut out = self.flush();
        let Some(turn) = self.current_turn_id.take() else {
            return out;
        };
        self.acp_call_to_session_call.clear();
        out.push(self.envelope(SessionEvent::TurnEnd { status }, Some(turn)));
        out
    }

    /// `mapMessage(msg)`.
    pub fn map_message(&mut self, msg: &AgentMessage) -> Vec<SessionEnvelope> {
        match msg {
            AgentMessage::Event { name, payload } if name == "thinking" => {
                let (text, streaming) = parse_thinking_payload(payload);
                if text.is_empty() {
                    return vec![];
                }
                if streaming {
                    let flushed = if self.pending_type != Some(Pending::Thinking) {
                        self.flush()
                    } else {
                        vec![]
                    };
                    self.pending_type = Some(Pending::Thinking);
                    self.pending_text.push_str(&text);
                    return flushed;
                }
                let trimmed = trim_newlines(&text).to_owned();
                if trimmed.is_empty() {
                    return self.flush();
                }
                let mut out = self.flush();
                out.push(self.turn_env(SessionEvent::Text {
                    text: trimmed,
                    thinking: Some(true),
                }));
                out
            }
            AgentMessage::Status { .. } => vec![],
            AgentMessage::ModelOutput { text_delta, .. } => {
                let text = text_delta.clone().unwrap_or_default();
                if text.is_empty() {
                    return vec![];
                }
                let flushed = if self.pending_type != Some(Pending::Output) {
                    self.flush()
                } else {
                    vec![]
                };
                self.pending_type = Some(Pending::Output);
                self.pending_text.push_str(&text);
                flushed
            }
            AgentMessage::ToolCall {
                tool_name,
                args,
                call_id,
            } => {
                let mut out = self.flush();
                let call = self.ensure_session_call_id(call_id);
                out.push(self.turn_env(SessionEvent::ToolCallStart {
                    call,
                    name: tool_name.clone(),
                    title: tool_name.clone(),
                    description: format!("Running {tool_name}"),
                    args: args.clone(),
                }));
                out
            }
            AgentMessage::ToolResult { call_id, .. } => {
                let mut out = self.flush();
                let call = self.ensure_session_call_id(call_id);
                out.push(self.turn_env(SessionEvent::ToolCallEnd { call }));
                out
            }
            _ => vec![],
        }
    }
}
