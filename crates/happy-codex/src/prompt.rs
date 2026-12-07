//! `codexPrompt.ts` (+ `CHANGE_TITLE_INSTRUCTION` from `gemini/constants.ts`).

use happy_protocol::djson::{hash_object, HashEncoding};
use happy_protocol::state::PermissionMode;
use serde_json::{Map, Value};
use session_mappers::js::is_js_whitespace;

use crate::types::ReasoningEffort;

pub const CHANGE_TITLE_INSTRUCTION: &str = "Based on this message, call functions.happy__change_title to change chat session title that would represent the current task. If chat idea would change dramatically - call this function again to update the title.";

pub const HAPPY_SYSTEM_BLOCK_OPEN: &str = "<happy-system>";
pub const HAPPY_SYSTEM_BLOCK_CLOSE: &str = "</happy-system>";

/// `CodexEnhancedMode`: the per-message mode the queue batches on.
#[derive(Debug, Clone, PartialEq)]
pub struct CodexEnhancedMode {
    pub permission_mode: PermissionMode,
    pub model: Option<String>,
    /// Happy app instructions appended to the first Codex prompt (option chips).
    pub append_system_prompt: Option<String>,
    pub effort: Option<ReasoningEffort>,
}

/// `hashCodexEnhancedMode`.
pub fn hash_codex_enhanced_mode(mode: &CodexEnhancedMode) -> String {
    let mut m = Map::new();
    m.insert("permissionMode".into(), Value::String(mode.permission_mode.as_str().into()));
    if let Some(v) = &mode.model {
        m.insert("model".into(), Value::String(v.clone()));
    }
    if let Some(v) = &mode.append_system_prompt {
        m.insert("appendSystemPrompt".into(), Value::String(v.clone()));
    }
    if let Some(v) = mode.effort {
        m.insert("effort".into(), Value::String(v.as_str().into()));
    }
    hash_object(&Value::Object(m), HashEncoding::Hex)
}

fn wrap_happy_system(text: &str) -> String {
    format!("{HAPPY_SYSTEM_BLOCK_OPEN}\n{text}\n{HAPPY_SYSTEM_BLOCK_CLOSE}")
}

/// `stripHappySystemBlocks`: `text.replace(/\s*<happy-system>[\s\S]*?<\/happy-system>\s*/g, '\n\n').trim()`.
pub fn strip_happy_system_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    while let Some(rel) = text[pos..].find(HAPPY_SYSTEM_BLOCK_OPEN) {
        let open = pos + rel;
        let Some(close_rel) = text[open + HAPPY_SYSTEM_BLOCK_OPEN.len()..].find(HAPPY_SYSTEM_BLOCK_CLOSE) else { break };
        let mut end = open + HAPPY_SYSTEM_BLOCK_OPEN.len() + close_rel + HAPPY_SYSTEM_BLOCK_CLOSE.len();
        // Leading `\s*`: the whitespace run right before the tag (not crossing the last match).
        let mut start = open;
        while let Some(c) = text[pos..start].chars().next_back().filter(|c| is_js_whitespace(*c)) {
            start -= c.len_utf8();
        }
        // Trailing `\s*` (greedy).
        while let Some(c) = text[end..].chars().next().filter(|c| is_js_whitespace(*c)) {
            end += c.len_utf8();
        }
        out.push_str(&text[pos..start]);
        out.push_str("\n\n");
        pos = end;
    }
    out.push_str(&text[pos..]);
    session_mappers::js::trim(&out).to_owned()
}

/// `buildCodexTurnPrompt`.
pub fn build_codex_turn_prompt(message: &str, append_system_prompt: Option<&str>, include_append_system_prompt: bool, include_title_instruction: bool) -> String {
    let mut parts = Vec::new();
    if include_append_system_prompt {
        if let Some(p) = append_system_prompt.filter(|p| !p.is_empty()) {
            parts.push(wrap_happy_system(p));
        }
    }
    parts.push(message.to_owned());
    if include_title_instruction {
        parts.push(wrap_happy_system(CHANGE_TITLE_INSTRUCTION));
    }
    parts.join("\n\n")
}

/// `isCodexClearText`: the message is exactly `/clear` (trimmed).
pub fn is_codex_clear_text(text: &str) -> bool {
    agent_runtime::commands::parse(text) == Some(agent_runtime::commands::SpecialCommand::Clear)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_roundtrip() {
        let p = build_codex_turn_prompt("hello\nworld", Some("chips"), true, true);
        assert_eq!(strip_happy_system_blocks(&p), "hello\nworld");
        assert_eq!(strip_happy_system_blocks("plain"), "plain");
        assert_eq!(strip_happy_system_blocks("a <happy-system>x"), "a <happy-system>x");
        assert_eq!(strip_happy_system_blocks("a  <happy-system>x</happy-system>  b"), "a\n\nb");
    }
}
