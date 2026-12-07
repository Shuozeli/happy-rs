//! `agy/constants.ts`: binary resolution, model names, defaults and the conversation cache path.

use std::path::{Path, PathBuf};

/// Default command name for the agy binary (looked up on PATH).
pub const AGY_BIN: &str = "agy";

/// Model display names accepted by `agy --model`, as printed by `agy models`.
pub const AGY_MODELS: [&str; 8] = [
    "Gemini 3.5 Flash (Medium)",
    "Gemini 3.5 Flash (High)",
    "Gemini 3.5 Flash (Low)",
    "Gemini 3.1 Pro (Low)",
    "Gemini 3.1 Pro (High)",
    "Claude Sonnet 4.6 (Thinking)",
    "Claude Opus 4.6 (Thinking)",
    "GPT-OSS 120B (Medium)",
];

/// Default agy model (a Gemini model on purpose: agy is the fallback when Claude is limited).
pub const DEFAULT_AGY_MODEL: &str = "Gemini 3.1 Pro (High)";

/// Timeout passed to `agy --print-timeout` for a single print turn.
pub const AGY_PRINT_TIMEOUT: &str = "10m";

/// `AGY_CONVERSATIONS_CACHE`: `~/.gemini/antigravity-cli/cache/last_conversations.json`, where agy
/// records the most recent conversation id per cwd.
pub fn agy_conversations_cache() -> PathBuf {
    agy_conversations_cache_in(&happy_client::config::home_dir())
}

pub fn agy_conversations_cache_in(home: &Path) -> PathBuf {
    home.join(".gemini")
        .join("antigravity-cli")
        .join("cache")
        .join("last_conversations.json")
}

/// `resolveAgyBin()`: `HAPPY_AGY_PATH` (when it exists) > `agy` on PATH > `~/.local/bin/agy` >
/// the bare name (so spawning surfaces a clear ENOENT).
pub fn resolve_agy_bin() -> String {
    resolve_agy_bin_with(
        std::env::var("HAPPY_AGY_PATH").ok().as_deref(),
        happy_client::config::command_exists(AGY_BIN),
        &happy_client::config::home_dir(),
    )
}

pub fn resolve_agy_bin_with(override_path: Option<&str>, on_path: bool, home: &Path) -> String {
    if let Some(o) = override_path.filter(|o| !o.is_empty() && Path::new(o).exists()) {
        return o.to_owned();
    }
    if on_path {
        return AGY_BIN.to_owned();
    }
    let local = home.join(".local").join("bin").join(AGY_BIN);
    if local.exists() {
        return local.display().to_string();
    }
    AGY_BIN.to_owned()
}

/// `parsePrintTimeoutMs` (AgyBackend.ts): `"10m"`, `"30s"`, `"1h"` -> ms; anything else -> 10 min.
pub fn parse_print_timeout_ms(value: &str) -> u64 {
    let v = value.trim();
    let digits: String = v.chars().take_while(|c| c.is_ascii_digit()).collect();
    let rest = v[digits.len()..].trim_start_matches(|c: char| c.is_whitespace());
    let n: Option<u64> = (!digits.is_empty()).then(|| digits.parse().ok()).flatten();
    match (n, rest) {
        (Some(n), "h") => n.saturating_mul(3_600_000),
        (Some(n), "m") => n.saturating_mul(60_000),
        (Some(n), "s") => n.saturating_mul(1_000),
        _ => 10 * 60_000,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_bin() {
        let home = tempfile::tempdir().unwrap();
        let exe = std::env::current_exe().unwrap().display().to_string();
        assert_eq!(resolve_agy_bin_with(Some(&exe), false, home.path()), exe);
        let bogus = "/nonexistent/path/to/agy-should-not-resolve";
        assert_ne!(resolve_agy_bin_with(Some(bogus), false, home.path()), bogus);
        assert_eq!(resolve_agy_bin_with(Some(bogus), true, home.path()), "agy");
        assert_eq!(resolve_agy_bin_with(None, false, home.path()), "agy");
        let local = home.path().join(".local/bin");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(local.join("agy"), "").unwrap();
        assert_eq!(
            resolve_agy_bin_with(None, false, home.path()),
            local.join("agy").display().to_string()
        );
        assert_eq!(resolve_agy_bin_with(None, true, home.path()), "agy");
    }

    #[test]
    fn print_timeout() {
        assert_eq!(parse_print_timeout_ms("10m"), 600_000);
        assert_eq!(parse_print_timeout_ms(" 30 s "), 30_000);
        assert_eq!(parse_print_timeout_ms("2h"), 7_200_000);
        assert_eq!(parse_print_timeout_ms("0s"), 0);
        assert_eq!(parse_print_timeout_ms("5"), 600_000);
        assert_eq!(parse_print_timeout_ms("1.5m"), 600_000);
        assert_eq!(parse_print_timeout_ms("m"), 600_000);
    }
}
