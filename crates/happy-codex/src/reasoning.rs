//! `utils/BaseReasoningProcessor.ts` + `codex/utils/reasoningProcessor.ts` (tool name
//! `CodexReasoning`) and `codex/utils/diffProcessor.ts` (`CodexDiff`). Instead of a callback the
//! methods return the messages they would have emitted, in order.

use serde_json::{json, Map, Value};
use session_mappers::js::trim;

/// What the processors emit (the TS `ReasoningOutput | DiffToolCall | DiffToolResult`).
#[derive(Debug, Clone, PartialEq)]
pub enum ProcessorMessage {
    ToolCall { call_id: String, name: String, input: Map<String, Value> },
    ToolResult { call_id: String, content: Option<String>, status: Option<String> },
    Reasoning { message: String },
}

pub const REASONING_TOOL_NAME: &str = "CodexReasoning";

#[derive(Debug, Default)]
pub struct ReasoningProcessor {
    accumulator: String,
    in_title_capture: bool,
    title_buffer: String,
    content_buffer: String,
    has_title: bool,
    current_call_id: Option<String>,
    tool_call_started: bool,
    current_title: Option<String>,
}

fn uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

impl ReasoningProcessor {
    pub fn new() -> Self {
        Self::default()
    }

    /// `handleSectionBreak()`.
    pub fn handle_section_break(&mut self) -> Vec<ProcessorMessage> {
        let out = self.finish_current_tool_call("canceled");
        self.reset_state();
        out
    }

    /// `processDelta(delta)`.
    pub fn process_delta(&mut self, input: &str) -> Vec<ProcessorMessage> {
        let mut out = Vec::new();
        self.accumulator.push_str(input);
        if !self.in_title_capture && !self.has_title && self.content_buffer.is_empty() {
            if self.accumulator.starts_with("**") {
                self.in_title_capture = true;
                self.title_buffer = self.accumulator[2..].to_owned();
            } else if !self.accumulator.is_empty() {
                self.content_buffer = self.accumulator.clone();
            }
        } else if self.in_title_capture {
            self.title_buffer = self.accumulator.get(2..).unwrap_or("").to_owned();
            if let Some(end) = self.title_buffer.find("**") {
                let title = self.title_buffer[..end].to_owned();
                let after = self.title_buffer[end + 2..].to_owned();
                self.has_title = true;
                self.in_title_capture = false;
                self.current_title = Some(title.clone());
                self.content_buffer = after;
                self.current_call_id = Some(uuid());
                out.extend(self.send_tool_call_start(&title));
            }
        } else if self.has_title {
            if let Some(start) = self.accumulator.find("**") {
                let idx = start + 2 + self.current_title.as_deref().unwrap_or("").len() + 2;
                self.content_buffer = self.accumulator.get(idx..).unwrap_or("").to_owned();
            }
        } else {
            self.content_buffer = self.accumulator.clone();
        }
        out
    }

    fn send_tool_call_start(&mut self, title: &str) -> Vec<ProcessorMessage> {
        let Some(id) = self.current_call_id.clone().filter(|_| !self.tool_call_started) else { return vec![] };
        let mut input = Map::new();
        input.insert("title".into(), json!(title));
        self.tool_call_started = true;
        vec![ProcessorMessage::ToolCall { call_id: id, name: REASONING_TOOL_NAME.into(), input }]
    }

    /// `complete(fullText)` (`completeReasoning`).
    pub fn complete(&mut self, full_text: Option<&str>) -> Vec<ProcessorMessage> {
        let text = full_text.map(str::to_owned).unwrap_or_else(|| self.accumulator.clone());
        if trim(&text).is_empty() && !self.tool_call_started {
            return vec![];
        }
        let mut out = Vec::new();
        let mut title = None;
        let mut content = text.clone();
        if let Some(rest) = text.strip_prefix("**") {
            if let Some(end) = rest.find("**") {
                title = Some(rest[..end].to_owned());
                content = trim(&rest[end + 2..]).to_owned();
            }
        }
        if let Some(t) = title.as_deref().filter(|t| !t.is_empty()) {
            if !self.tool_call_started {
                if self.current_call_id.is_none() {
                    self.current_call_id = Some(uuid());
                }
                out.extend(self.send_tool_call_start(t));
            }
        }
        match self.current_call_id.clone().filter(|_| self.tool_call_started) {
            Some(id) => out.push(ProcessorMessage::ToolResult { call_id: id, content: Some(content), status: Some("completed".into()) }),
            None if !trim(&content).is_empty() => out.push(ProcessorMessage::Reasoning { message: content }),
            None => {}
        }
        self.reset_state();
        out
    }

    /// `abort()` / `reset()`.
    pub fn abort(&mut self) -> Vec<ProcessorMessage> {
        let out = self.finish_current_tool_call("canceled");
        self.reset_state();
        out
    }

    fn finish_current_tool_call(&self, status: &str) -> Vec<ProcessorMessage> {
        match self.current_call_id.clone().filter(|_| self.tool_call_started) {
            Some(id) => vec![ProcessorMessage::ToolResult { call_id: id, content: Some(self.content_buffer.clone()), status: Some(status.into()) }],
            None => vec![],
        }
    }

    fn reset_state(&mut self) {
        *self = Self::default();
    }
}

/// `DiffProcessor`: emits a `CodexDiff` tool call + result whenever the turn diff changes.
#[derive(Debug, Default)]
pub struct DiffProcessor {
    previous: Option<String>,
}

impl DiffProcessor {
    pub fn process_diff(&mut self, unified_diff: &str) -> Vec<ProcessorMessage> {
        let mut out = Vec::new();
        if self.previous.as_deref() != Some(unified_diff) {
            let call_id = uuid();
            let mut input = Map::new();
            input.insert("unified_diff".into(), json!(unified_diff));
            out.push(ProcessorMessage::ToolCall { call_id: call_id.clone(), name: "CodexDiff".into(), input });
            out.push(ProcessorMessage::ToolResult { call_id, content: None, status: Some("completed".into()) });
        }
        self.previous = Some(unified_diff.to_owned());
        out
    }

    pub fn reset(&mut self) {
        self.previous = None;
    }

    pub fn current(&self) -> Option<&str> {
        self.previous.as_deref()
    }
}
