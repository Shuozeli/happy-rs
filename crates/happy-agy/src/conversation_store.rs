//! `agy/conversationStore.ts`: read the conversation id agy recorded for a cwd.

use std::path::Path;

use serde_json::Value;

/// `readAgyConversationId(cwd, cachePath)`: the entry for `cwd` as given, else for its realpath
/// (macOS `/tmp` vs `/private/tmp`). `None` when the cache is missing/unreadable or has no string
/// entry for either.
pub fn read_agy_conversation_id(cwd: &Path, cache_path: &Path) -> Option<String> {
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(cache_path).ok()?).ok()?;
    let raw = raw.as_object()?;
    if let Some(Value::String(s)) = raw.get(&cwd.display().to_string()) {
        return Some(s.clone());
    }
    let real = std::fs::canonicalize(cwd).ok()?;
    match raw.get(&real.display().to_string()) {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

/// [`read_agy_conversation_id`] on the default cache (`~/.gemini/antigravity-cli/...`).
pub fn read_agy_conversation_id_default(cwd: &Path) -> Option<String> {
    read_agy_conversation_id(cwd, &crate::constants::agy_conversations_cache())
}
