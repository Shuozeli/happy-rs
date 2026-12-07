//! `gemini/utils/{optionsParser,promptUtils,conversationHistory,diffProcessor}.ts` and
//! `utils/BaseReasoningProcessor.ts` (+ `GeminiReasoningProcessor`).

use std::collections::{HashMap, VecDeque};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};
use session_mappers::js;

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).unwrap())
}

// ---------------------------------------------------------------- optionsParser

/// `hasIncompleteOptions`.
pub fn has_incomplete_options(text: &str) -> bool {
    static O: OnceLock<Regex> = OnceLock::new();
    static C: OnceLock<Regex> = OnceLock::new();
    re(&O, "(?i)<options>").is_match(text) && !re(&C, "(?i)</options>").is_match(text)
}

static OPTIONS_BLOCK: OnceLock<Regex> = OnceLock::new();

fn options_block() -> &'static Regex {
    // JS `/<options>\s*([\s\S]*?)\s*<\/options>/i`
    re(&OPTIONS_BLOCK, r"(?i)<options>\s*([\s\S]*?)\s*</options>")
}

/// `parseOptionsFromText` -> (text without the options block, options).
pub fn parse_options_from_text(text: &str) -> (String, Vec<String>) {
    let Some(m) = options_block().captures(text) else {
        return (js::trim(text).to_owned(), vec![]);
    };
    static OPT: OnceLock<Regex> = OnceLock::new();
    // JS `/<option>(.*?)<\/option>/gi`: `.` excludes line terminators.
    let opt = re(&OPT, r"(?i)<option>([^\n\r\u{2028}\u{2029}]*?)</option>");
    let options = opt
        .captures_iter(&m[1])
        .map(|c| js::trim(&c[1]).to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let without = options_block().replacen(text, 1, "");
    (js::trim(&without).to_owned(), options)
}

/// `formatOptionsXml`.
pub fn format_options_xml(options: &[String]) -> String {
    if options.is_empty() {
        return String::new();
    }
    format!(
        "\n<options>\n{}\n</options>",
        options
            .iter()
            .map(|o| format!("    <option>{o}</option>"))
            .collect::<Vec<_>>()
            .join("\n")
    )
}

/// `hasChangeTitleInstruction` (promptUtils.ts).
pub fn has_change_title_instruction(prompt: &str) -> bool {
    let l = prompt.to_lowercase();
    l.contains("change_title") || l.contains("happy__change_title")
}

/// The detector `createGeminiBackend` passes to the backend.
pub fn gemini_change_title_detector(prompt: &str) -> bool {
    let l = prompt.to_lowercase();
    l.contains("change_title")
        || l.contains("change title")
        || l.contains("set title")
        || l.contains("mcp__happy__change_title")
}

/// `/reset after (\d+h)?(\d+m)?(\d+s)?/i` -> the concatenated matched parts.
pub fn quota_reset_parts(text: &str) -> Option<String> {
    static R: OnceLock<Regex> = OnceLock::new();
    let c = re(&R, r"(?i)reset after (\d+h)?(\d+m)?(\d+s)?").captures(text)?;
    Some(
        (1..=3)
            .filter_map(|i| c.get(i))
            .map(|m| m.as_str())
            .collect(),
    )
}

// ---------------------------------------------------------------- ConversationHistory

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationMessage {
    pub role: &'static str,
    pub content: String,
    pub timestamp: i64,
    pub model: Option<String>,
}

/// `ConversationHistory`.
#[derive(Debug, Clone)]
pub struct ConversationHistory {
    messages: VecDeque<ConversationMessage>,
    max_messages: usize,
    max_characters: usize,
    current_model: Option<String>,
}

impl Default for ConversationHistory {
    fn default() -> Self {
        Self::new(20, 50_000)
    }
}

fn collapse_ws(s: &str) -> String {
    // JS `/\s+/g` -> ' '
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for c in s.chars() {
        if js::is_js_whitespace(c) {
            if !in_ws {
                out.push(' ');
            }
            in_ws = true;
        } else {
            out.push(c);
            in_ws = false;
        }
    }
    out
}

impl ConversationHistory {
    pub fn new(max_messages: usize, max_characters: usize) -> Self {
        Self {
            messages: VecDeque::new(),
            max_messages,
            max_characters,
            current_model: None,
        }
    }

    pub fn set_current_model(&mut self, model: Option<String>) {
        self.current_model = model;
    }

    fn is_duplicate(&self, role: &str, content: &str) -> bool {
        match self.messages.iter().rev().find(|m| m.role == role) {
            Some(m) => collapse_ws(js::trim(content)) == collapse_ws(&m.content),
            None => false,
        }
    }

    fn add(&mut self, role: &'static str, content: &str) {
        let trimmed = js::trim(content);
        if trimmed.is_empty() || self.is_duplicate(role, trimmed) {
            return;
        }
        let model = if role == "assistant" {
            self.current_model.clone()
        } else {
            None
        };
        self.messages.push_back(ConversationMessage {
            role,
            content: trimmed.to_owned(),
            timestamp: happy_protocol::session::now_ms(),
            model,
        });
        self.trim_history();
    }

    pub fn add_user_message(&mut self, content: &str) {
        self.add("user", content);
    }

    pub fn add_assistant_message(&mut self, content: &str) {
        self.add("assistant", content);
    }

    pub fn size(&self) -> usize {
        self.messages.len()
    }

    pub fn has_history(&self) -> bool {
        !self.messages.is_empty()
    }

    pub fn clear(&mut self) {
        self.messages.clear();
    }

    pub fn messages(&self) -> impl Iterator<Item = &ConversationMessage> {
        self.messages.iter()
    }

    /// `getContextForNewSession`.
    pub fn context_for_new_session(&self) -> String {
        if self.messages.is_empty() {
            return String::new();
        }
        let formatted = self
            .messages
            .iter()
            .map(|m| {
                let role = if m.role == "user" {
                    "User"
                } else {
                    "Assistant"
                };
                let content = if js::utf16_len(&m.content) > 2000 {
                    format!("{}... [truncated]", js::utf16_prefix(&m.content, 2000))
                } else {
                    m.content.clone()
                };
                format!("{role}: {content}")
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        format!("[PREVIOUS CONVERSATION CONTEXT]\nThe following is our previous conversation. Continue from where we left off:\n\n{formatted}\n\n[END OF PREVIOUS CONTEXT]\n\n")
    }

    fn trim_history(&mut self) {
        while self.messages.len() > self.max_messages {
            self.messages.pop_front();
        }
        let mut total: usize = self
            .messages
            .iter()
            .map(|m| js::utf16_len(&m.content))
            .sum();
        while total > self.max_characters && self.messages.len() > 1 {
            if let Some(r) = self.messages.pop_front() {
                total -= js::utf16_len(&r.content);
            }
        }
    }

    /// `getSummary`.
    pub fn summary(&self) -> String {
        let total: usize = self
            .messages
            .iter()
            .map(|m| js::utf16_len(&m.content))
            .sum();
        let users = self.messages.iter().filter(|m| m.role == "user").count();
        format!(
            "{} messages ({users} user, {} assistant), {total} chars",
            self.messages.len(),
            self.messages.len() - users
        )
    }
}

// ---------------------------------------------------------------- GeminiDiffProcessor

/// Ids for emitted messages (`randomUUID`), injectable for tests.
pub type IdGen = Box<dyn FnMut() -> String + Send>;

pub fn uuid_gen() -> IdGen {
    Box::new(|| uuid::Uuid::new_v4().to_string())
}

/// `GeminiDiffProcessor`: file edits -> `GeminiDiff` tool call + immediate result.
pub struct DiffProcessor {
    previous: HashMap<String, String>,
    ids: IdGen,
}

impl DiffProcessor {
    pub fn new(ids: IdGen) -> Self {
        Self {
            previous: HashMap::new(),
            ids,
        }
    }

    /// `processFsEdit`.
    pub fn process_fs_edit(
        &mut self,
        path: &str,
        description: Option<&str>,
        diff: Option<&str>,
    ) -> Vec<Value> {
        match diff.filter(|d| !d.is_empty()) {
            Some(d) => self.process_diff(path, d, description.map(|s| json!(s))),
            None => {
                let simple = format!(
                    "File edited: {path}{}",
                    description
                        .filter(|d| !d.is_empty())
                        .map(|d| format!(" - {d}"))
                        .unwrap_or_default()
                );
                self.process_diff(path, &simple, description.map(|s| json!(s)))
            }
        }
    }

    /// `processToolResult`.
    pub fn process_tool_result(
        &mut self,
        _tool_name: &str,
        result: Option<&Value>,
        _call_id: &str,
    ) -> Vec<Value> {
        let Some(Value::Object(r)) = result else {
            return vec![];
        };
        let t = |k: &str| r.get(k).filter(|v| js::truthy(Some(v)));
        let diff = t("diff")
            .or_else(|| t("unified_diff"))
            .or_else(|| t("patch"));
        let path = t("path").or_else(|| t("file"));
        if let (Some(d), Some(p)) = (diff, path) {
            return self.process_diff(&js_string(p), &js_string(d), r.get("description").cloned());
        }
        let mut out = vec![];
        if let Some(Value::Object(changes)) = t("changes") {
            for (file, change) in changes {
                let cd = change
                    .get("diff")
                    .filter(|v| js::truthy(Some(v)))
                    .or_else(|| change.get("unified_diff").filter(|v| js::truthy(Some(v))))
                    .map(js_string)
                    .unwrap_or_else(|| serde_json::to_string(change).unwrap());
                out.extend(self.process_diff(file, &cd, change.get("description").cloned()));
            }
        }
        out
    }

    fn process_diff(&mut self, path: &str, diff: &str, description: Option<Value>) -> Vec<Value> {
        let mut out = vec![];
        if self.previous.get(path).map(String::as_str) != Some(diff) {
            let call_id = (self.ids)();
            let mut input = serde_json::Map::new();
            input.insert("unified_diff".into(), json!(diff));
            input.insert("path".into(), json!(path));
            if let Some(d) = description {
                input.insert("description".into(), d);
            }
            out.push(json!({"type": "tool-call", "name": "GeminiDiff", "callId": call_id, "input": input, "id": (self.ids)()}));
            out.push(json!({"type": "tool-call-result", "callId": call_id, "output": {"status": "completed"}, "id": (self.ids)()}));
        }
        self.previous.insert(path.to_owned(), diff.to_owned());
        out
    }

    pub fn reset(&mut self) {
        self.previous.clear();
    }

    pub fn current_diff(&self, path: &str) -> Option<&str> {
        self.previous.get(path).map(String::as_str)
    }
}

/// JS string coercion of a JSON value used as a string.
fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------- BaseReasoningProcessor

/// `BaseReasoningProcessor` with `GeminiReasoningProcessor`'s tool name. Methods return the
/// messages TS would pass to `onMessage`, in order.
pub struct ReasoningProcessor {
    tool_name: &'static str,
    accumulator: String,
    in_title_capture: bool,
    title_buffer: String,
    content_buffer: String,
    has_title: bool,
    current_call_id: Option<String>,
    tool_call_started: bool,
    current_title: Option<String>,
    ids: IdGen,
}

/// JS `s.substring(n)` on UTF-16 units.
fn utf16_from(s: &str, n: usize) -> String {
    let u: Vec<u16> = s.encode_utf16().skip(n).collect();
    String::from_utf16_lossy(&u)
}

fn utf16_find(s: &str, pat: &str, from: usize) -> Option<usize> {
    let u: Vec<u16> = s.encode_utf16().collect();
    let p: Vec<u16> = pat.encode_utf16().collect();
    if p.is_empty() {
        return Some(from.min(u.len()));
    }
    (from..u.len().saturating_sub(p.len() - 1)).find(|&i| u[i..i + p.len()] == p[..])
}

fn utf16_slice(s: &str, a: usize, b: usize) -> String {
    let u: Vec<u16> = s.encode_utf16().collect();
    let (a, b) = (a.min(u.len()), b.min(u.len()));
    String::from_utf16_lossy(&u[a..b.max(a)])
}

impl ReasoningProcessor {
    pub fn gemini(ids: IdGen) -> Self {
        Self::new("GeminiReasoning", ids)
    }

    pub fn new(tool_name: &'static str, ids: IdGen) -> Self {
        // The constructor calls reset(), which has nothing to finish yet.
        Self {
            tool_name,
            accumulator: String::new(),
            in_title_capture: false,
            title_buffer: String::new(),
            content_buffer: String::new(),
            has_title: false,
            current_call_id: None,
            tool_call_started: false,
            current_title: None,
            ids,
        }
    }

    /// `processChunk` / `processInput`.
    pub fn process_chunk(&mut self, input: &str) -> Vec<Value> {
        let mut out = vec![];
        self.accumulator.push_str(input);
        if !self.in_title_capture && !self.has_title && self.content_buffer.is_empty() {
            if self.accumulator.starts_with("**") {
                self.in_title_capture = true;
                self.title_buffer = utf16_from(&self.accumulator, 2);
            } else if !self.accumulator.is_empty() {
                self.content_buffer = self.accumulator.clone();
            }
        } else if self.in_title_capture {
            self.title_buffer = utf16_from(&self.accumulator, 2);
            if let Some(end) = utf16_find(&self.title_buffer, "**", 0) {
                let title = utf16_slice(&self.title_buffer, 0, end);
                let after = utf16_from(&self.title_buffer, end + 2);
                self.has_title = true;
                self.in_title_capture = false;
                self.current_title = Some(title.clone());
                self.content_buffer = after;
                self.current_call_id = Some((self.ids)());
                out.extend(self.send_tool_call_start(&title));
            }
        } else if self.has_title {
            if let Some(start) = utf16_find(&self.accumulator, "**", 0) {
                let tl = js::utf16_len(self.current_title.as_deref().unwrap_or_default());
                self.content_buffer = utf16_from(&self.accumulator, start + 2 + tl + 2);
            }
        } else {
            self.content_buffer = self.accumulator.clone();
        }
        out
    }

    fn send_tool_call_start(&mut self, title: &str) -> Vec<Value> {
        let Some(call_id) = self
            .current_call_id
            .clone()
            .filter(|_| !self.tool_call_started)
        else {
            return vec![];
        };
        self.tool_call_started = true;
        vec![
            json!({"type": "tool-call", "name": self.tool_name, "callId": call_id, "input": {"title": title}, "id": (self.ids)()}),
        ]
    }

    /// `complete()` / `completeReasoning()`: `(completed, messages)`.
    pub fn complete(&mut self) -> (bool, Vec<Value>) {
        let text = self.accumulator.clone();
        if js::trim(&text).is_empty() && !self.tool_call_started {
            return (false, vec![]);
        }
        let mut out = vec![];
        let mut title = None;
        let mut content = text.clone();
        if text.starts_with("**") {
            if let Some(end) = utf16_find(&text, "**", 2) {
                title = Some(utf16_slice(&text, 2, end));
                content = js::trim(&utf16_from(&text, end + 2)).to_owned();
            }
        }
        if let Some(t) = title.as_deref().filter(|t| !t.is_empty()) {
            if !self.tool_call_started {
                if self.current_call_id.is_none() {
                    self.current_call_id = Some((self.ids)());
                }
                out.extend(self.send_tool_call_start(t));
            }
        }
        if let (true, Some(cid)) = (self.tool_call_started, self.current_call_id.clone()) {
            out.push(json!({"type": "tool-call-result", "callId": cid, "output": {"content": content, "status": "completed"}, "id": (self.ids)()}));
        } else if !js::trim(&content).is_empty() {
            out.push(json!({"type": "reasoning", "message": content, "id": (self.ids)()}));
        }
        self.reset_state();
        (true, out)
    }

    /// `abort()` / `reset()` / `handleSectionBreak()`.
    pub fn abort(&mut self) -> Vec<Value> {
        let out = self.finish_current_tool_call("canceled");
        self.reset_state();
        out
    }

    fn finish_current_tool_call(&mut self, status: &str) -> Vec<Value> {
        match (self.tool_call_started, self.current_call_id.clone()) {
            (true, Some(cid)) => vec![
                json!({"type": "tool-call-result", "callId": cid, "output": {"content": self.content_buffer, "status": status}, "id": (self.ids)()}),
            ],
            _ => vec![],
        }
    }

    fn reset_state(&mut self) {
        self.accumulator.clear();
        self.in_title_capture = false;
        self.title_buffer.clear();
        self.content_buffer.clear();
        self.has_title = false;
        self.current_call_id = None;
        self.tool_call_started = false;
        self.current_title = None;
    }

    pub fn current_call_id(&self) -> Option<&str> {
        self.current_call_id.as_deref()
    }

    pub fn has_started_tool_call(&self) -> bool {
        self.tool_call_started
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options() {
        let (t, o) = parse_options_from_text("Pick one:\n<OPTIONS>\n  <option> A </option>\n<option>B</option><option></option>\n</options>\n");
        assert_eq!(t, "Pick one:");
        assert_eq!(o, vec!["A", "B"]);
        assert_eq!(
            format_options_xml(&o),
            "\n<options>\n    <option>A</option>\n    <option>B</option>\n</options>"
        );
        assert!(has_incomplete_options("x <options> <option>a"));
        assert_eq!(
            parse_options_from_text("  plain  "),
            ("plain".into(), vec![])
        );
        assert_eq!(
            quota_reset_parts("Your quota will reset after 3h20m35s."),
            Some("3h20m35s".into())
        );
        assert_eq!(quota_reset_parts("reset after 5m"), Some("5m".into()));
    }

    #[test]
    fn history() {
        let mut h = ConversationHistory::new(3, 50_000);
        h.add_user_message("  hi   there ");
        h.add_user_message("hi there");
        assert_eq!(h.size(), 1);
        h.set_current_model(Some("m".into()));
        h.add_assistant_message("yo");
        h.add_user_message("a");
        h.add_user_message("b");
        assert_eq!(h.size(), 3);
        assert_eq!(h.summary(), "3 messages (2 user, 1 assistant), 4 chars");
        assert!(h.context_for_new_session().starts_with("[PREVIOUS CONVERSATION CONTEXT]\nThe following is our previous conversation. Continue from where we left off:\n\nAssistant: yo\n\nUser: a\n\nUser: b\n\n[END OF PREVIOUS CONTEXT]\n\n"));
    }

    fn ids() -> IdGen {
        let mut n = 0;
        Box::new(move || {
            n += 1;
            format!("id{n}")
        })
    }

    #[test]
    fn reasoning_titled() {
        let mut r = ReasoningProcessor::gemini(ids());
        assert!(r.process_chunk("**Plan").is_empty());
        let start = r.process_chunk("ning** do things");
        assert_eq!(
            start,
            vec![
                json!({"type": "tool-call", "name": "GeminiReasoning", "callId": "id1", "input": {"title": "Planning"}, "id": "id2"})
            ]
        );
        let (done, msgs) = r.complete();
        assert!(done);
        assert_eq!(
            msgs,
            vec![
                json!({"type": "tool-call-result", "callId": "id1", "output": {"content": "do things", "status": "completed"}, "id": "id3"})
            ]
        );
        assert_eq!(r.complete(), (false, vec![]));
        r.process_chunk("plain thought");
        assert_eq!(
            r.complete().1,
            vec![json!({"type": "reasoning", "message": "plain thought", "id": "id4"})]
        );
        // The title is only detected on a later chunk (TS quirk): a single chunk never starts one.
        r.process_chunk("**T** x");
        assert!(r.abort().is_empty());
        r.process_chunk("**T");
        r.process_chunk("** x");
        assert_eq!(
            r.abort().last().unwrap()["output"],
            json!({"content": " x", "status": "canceled"})
        );
    }

    #[test]
    fn diffs() {
        let mut d = DiffProcessor::new(ids());
        let m = d.process_fs_edit("a.rs", Some("desc"), None);
        assert_eq!(
            m[0]["input"],
            json!({"unified_diff": "File edited: a.rs - desc", "path": "a.rs", "description": "desc"})
        );
        assert!(d.process_fs_edit("a.rs", Some("desc"), None).is_empty());
        let m = d.process_tool_result(
            "edit",
            Some(&json!({"changes": {"b.rs": {"diff": "@@"}}})),
            "c",
        );
        assert_eq!(m.len(), 2);
        d.reset();
        assert!(d.current_diff("b.rs").is_none());
    }
}
