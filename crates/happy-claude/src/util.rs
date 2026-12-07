//! Small helpers from `claude/utils/*` and `utils/*`.

use std::io::BufRead;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// `trimIdent`.
pub fn trim_ident(text: &str) -> String {
    let mut lines: Vec<&str> = text.split('\n').collect();
    while lines.first().is_some_and(|l| l.trim().is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    let min = lines.iter().filter(|l| !l.trim().is_empty()).map(|l| l.len() - l.trim_start().len()).min().unwrap_or(0);
    lines.iter().map(|l| l.get(min..).unwrap_or("")).collect::<Vec<_>>().join("\n")
}

const BASE_SYSTEM_PROMPT: &str = "ALWAYS when you start a new chat - you must call a tool \"mcp__happy__change_title\" to set a chat title. When you think chat title is not relevant anymore - call the tool again to change it. When chat name is too generic and you have a change to make it more specific - call the tool again to change it. This title is needed to easily find the chat in the future. Help human.";

const CO_AUTHORED_CREDITS: &str = "When making commit messages, instead of just giving co-credit to Claude, also give credit to Happy like so:\n\n<main commit message>\n\nGenerated with [Claude Code](https://claude.ai/code)\nvia [Happy](https://happy.engineering)\n\nCo-Authored-By: Claude <noreply@anthropic.com>\nCo-Authored-By: Happy <yesreply@happy.engineering>";

/// `CLAUDE_CONFIG_DIR` or `~/.claude`.
pub fn claude_config_dir() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| happy_client::config::home_dir().join(".claude"))
}

/// `shouldIncludeCoAuthoredBy`: Claude settings `includeCoAuthoredBy` (default true).
pub fn should_include_co_authored_by() -> bool {
    std::fs::read_to_string(claude_config_dir().join("settings.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("includeCoAuthoredBy").and_then(Value::as_bool))
        .unwrap_or(true)
}

/// `systemPrompt` (Happy's appended instructions).
pub fn system_prompt() -> String {
    if should_include_co_authored_by() {
        format!("{BASE_SYSTEM_PROMPT}\n\n{CO_AUTHORED_CREDITS}")
    } else {
        BASE_SYSTEM_PROMPT.to_owned()
    }
}

/// `getProjectPath(cwd)`: `<claude config>/projects/<resolved cwd with [^a-zA-Z0-9-] -> '-'>`.
pub fn project_path(working_directory: &Path) -> PathBuf {
    let abs = if working_directory.is_absolute() { working_directory.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(working_directory) };
    let resolved = agent_runtime::rpc_common::resolve(Path::new("/"), &abs.display().to_string());
    let id: String = resolved.display().to_string().chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' }).collect();
    claude_config_dir().join("projects").join(id)
}

/// `claudeCheckSession`: transcript exists and has at least one line with uuid / messageId /
/// leafUuid. Streams the file and stops at the first match (TS reads the whole file).
pub fn claude_check_session(session_id: &str, path: &Path) -> bool {
    let Ok(f) = std::fs::File::open(project_path(path).join(format!("{session_id}.jsonl"))) else { return false };
    std::io::BufReader::new(f).lines().map_while(Result::ok).any(|l| {
        if l.trim().is_empty() {
            return false;
        }
        let Ok(v) = serde_json::from_str::<Value>(&l) else { return false };
        ["uuid", "messageId", "leafUuid"].iter().any(|k| v.get(*k).and_then(Value::as_str).is_some_and(|s| !s.is_empty()))
    })
}

/// `--resume <uuid>` from passthrough claude args (value must not start with '-' and contain '-').
pub fn resume_from_args(args: &[String]) -> Option<String> {
    let i = args.iter().position(|a| a == "--resume")?;
    args.get(i + 1).filter(|n| !n.starts_with('-') && n.contains('-')).cloned()
}

/// `consumeOneTimeFlags`: drop `--continue` and `--resume [uuid]`.
pub fn consume_one_time_flags(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--continue" {
            i += 1;
            continue;
        }
        if a == "--resume" {
            if args.get(i + 1).is_some_and(|n| !n.starts_with('-') && n.contains('-')) {
                i += 1;
            }
            i += 1;
            continue;
        }
        out.push(a.clone());
        i += 1;
    }
    out
}

/// `ensureLocalProxyBypass`: add 127.0.0.1, localhost, ::1 to NO_PROXY / no_proxy.
pub fn ensure_local_proxy_bypass(env: &mut std::collections::BTreeMap<String, String>) {
    let existing = env.get("NO_PROXY").or_else(|| env.get("no_proxy")).cloned().unwrap_or_default();
    let entries: Vec<&str> = existing.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
    let add: Vec<&str> = ["127.0.0.1", "localhost", "::1"].into_iter().filter(|h| !entries.contains(h)).collect();
    if add.is_empty() {
        return;
    }
    let updated = if existing.is_empty() { add.join(",") } else { format!("{existing},{}", add.join(",")) };
    env.insert("NO_PROXY".into(), updated.clone());
    env.insert("no_proxy".into(), updated);
}

pub const MAX_LAUNCH_FAILURE_DETAIL: usize = 300;

/// `launchFailureMessage(error)`.
pub fn launch_failure_message(error: Option<&str>) -> String {
    const BASE: &str = "Process exited unexpectedly";
    let Some(e) = error else { return BASE.into() };
    let mut s = String::new();
    let mut chars = e.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            while let Some(&n) = chars.peek() {
                chars.next();
                if n.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        let cp = c as u32;
        if (cp <= 0x08) || cp == 0x0b || cp == 0x0c || (0x0e..=0x1f).contains(&cp) || cp == 0x7f {
            continue;
        }
        s.push(c);
    }
    let detail = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if detail.is_empty() {
        return BASE.into();
    }
    let truncated = if detail.encode_utf16().count() > MAX_LAUNCH_FAILURE_DETAIL {
        let units: Vec<u16> = detail.encode_utf16().take(MAX_LAUNCH_FAILURE_DETAIL).collect();
        format!("{}…", String::from_utf16_lossy(&units))
    } else {
        detail
    };
    format!("{BASE}: {truncated}")
}

/// `getAskUserQuestionToolCallIds`.
pub fn ask_user_question_ids(message: &Value) -> Vec<String> {
    if message["type"] != "assistant" {
        return vec![];
    }
    message["message"]["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "tool_use" && b["name"] == "AskUserQuestion")
        .filter_map(|b| b["id"].as_str().filter(|s| !s.is_empty()).map(str::to_owned))
        .collect()
}

/// `detectClaudeImageMime`.
pub fn detect_image_mime(b: &[u8]) -> Option<&'static str> {
    if b.len() >= 4 && b[..4] == [0x89, 0x50, 0x4e, 0x47] {
        return Some("image/png");
    }
    if b.len() >= 3 && b[..3] == [0xff, 0xd8, 0xff] {
        return Some("image/jpeg");
    }
    if b.len() >= 4 && b[..4] == [0x47, 0x49, 0x46, 0x38] {
        return Some("image/gif");
    }
    if b.len() >= 12 && b[..4] == *b"RIFF" && b[8..12] == *b"WEBP" {
        return Some("image/webp");
    }
    None
}

/// `awaitFileExist(file, timeout)`: poll every second.
pub async fn await_file_exist(path: &Path, timeout: std::time::Duration) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        if path.exists() {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    false
}
