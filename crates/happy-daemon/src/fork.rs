//! `claude/utils/claudeSessionFork.ts` + `claude/utils/path.ts`: copy / truncate / list the
//! on-disk Claude JSONL for the app's fork and duplicate flows.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ClaudeRewindPoint {
    pub uuid: String,
    pub text: String,
    pub timestamp: i64,
}

#[derive(Debug)]
pub enum ForkError {
    /// `ForkSourceMissingError`
    SourceMissing(PathBuf),
    /// `ForkTruncateUuidNotFoundError`
    TruncateUuidNotFound { cut_after_uuid: String, source: PathBuf },
    Io(std::io::Error),
}

impl std::fmt::Display for ForkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SourceMissing(p) => write!(f, "Source Claude session JSONL not found: {}", p.display()),
            Self::TruncateUuidNotFound { cut_after_uuid, source } => write!(f, "Truncation UUID {cut_after_uuid} not found in {}", source.display()),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

fn io_err(e: std::io::Error, src: &Path) -> ForkError {
    if e.kind() == std::io::ErrorKind::NotFound {
        ForkError::SourceMissing(src.to_owned())
    } else {
        ForkError::Io(e)
    }
}

/// `getProjectPath(workingDirectory)`.
pub fn project_path(working_directory: &str) -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let resolved = agent_runtime::rpc_common::resolve(&cwd, working_directory).display().to_string();
    let id: String = resolved.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' }).collect();
    let base = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| happy_client::config::home_dir().join(".claude"));
    base.join("projects").join(id)
}

fn jsonl(project_dir: &Path, id: &str) -> PathBuf {
    project_dir.join(format!("{id}.jsonl"))
}

fn is_user_prompt(v: &Value) -> bool {
    v["type"] == "user" && !crate::types::truthy(&v["isSidechain"]) && v["message"]["content"].is_string()
}

/// `forkSession`: exact copy under a new UUID.
pub fn fork_session(project_dir: &Path, source_id: &str) -> Result<String, ForkError> {
    let new_id = uuid::Uuid::new_v4().to_string();
    let src = jsonl(project_dir, source_id);
    std::fs::copy(&src, jsonl(project_dir, &new_id)).map_err(|e| io_err(e, &src))?;
    Ok(new_id)
}

/// `forkAndTruncateSession`: keep everything up to and including the turn started by
/// `cut_after_uuid`, dropping the next user prompt and all that follows. Atomic rename.
pub fn fork_and_truncate_session(project_dir: &Path, source_id: &str, cut_after_uuid: &str) -> Result<String, ForkError> {
    let new_id = uuid::Uuid::new_v4().to_string();
    let src = jsonl(project_dir, source_id);
    let dst = jsonl(project_dir, &new_id);
    let tmp = PathBuf::from(format!("{}.tmp-{}-{}", dst.display(), std::process::id(), happy_protocol::session::now_ms()));
    let input = std::fs::File::open(&src).map_err(|e| io_err(e, &src))?;
    let result = (|| -> Result<bool, ForkError> {
        let mut out = std::io::BufWriter::new(std::fs::File::create(&tmp).map_err(ForkError::Io)?);
        let mut found = false;
        for line in BufReader::new(input).lines() {
            let line = line.map_err(ForkError::Io)?;
            if line.is_empty() {
                continue;
            }
            let parsed: Option<Value> = serde_json::from_str(&line).ok();
            if found && parsed.as_ref().is_some_and(is_user_prompt) {
                break;
            }
            writeln!(out, "{line}").map_err(ForkError::Io)?;
            if !found && parsed.as_ref().is_some_and(|p| p["uuid"].as_str() == Some(cut_after_uuid)) {
                found = true;
            }
        }
        out.flush().map_err(ForkError::Io)?;
        Ok(found)
    })();
    match result {
        Ok(true) => {
            std::fs::rename(&tmp, &dst).map_err(ForkError::Io)?;
            Ok(new_id)
        }
        Ok(false) => {
            let _ = std::fs::remove_file(&tmp);
            Err(ForkError::TruncateUuidNotFound { cut_after_uuid: cut_after_uuid.into(), source: src })
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// `Date.parse` for the ISO timestamps Claude writes.
fn parse_ts(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s).ok().map(|d| d.timestamp_millis())
}

/// `listClaudeRewindPoints`: non-sidechain user prompts with string content.
pub fn list_rewind_points(project_dir: &Path, id: &str) -> Result<Vec<ClaudeRewindPoint>, ForkError> {
    let path = jsonl(project_dir, id);
    let raw = std::fs::read_to_string(&path).map_err(|e| io_err(e, &path))?;
    let now = happy_protocol::session::now_ms();
    let mut points = Vec::new();
    for line in raw.split('\n').filter(|l| !l.is_empty()) {
        let Ok(p) = serde_json::from_str::<Value>(line) else { continue };
        if p["type"] != "user" || crate::types::truthy(&p["isSidechain"]) {
            continue;
        }
        let Some(uuid) = p["uuid"].as_str().filter(|u| !u.is_empty()) else { continue };
        let Some(content) = p["message"]["content"].as_str() else { continue };
        if content.trim().is_empty() {
            continue;
        }
        let timestamp = match &p["timestamp"] {
            Value::String(s) => parse_ts(s).unwrap_or(now),
            Value::Number(n) => n.as_f64().map(|f| f as i64).unwrap_or(now),
            _ => now,
        };
        points.push(ClaudeRewindPoint { uuid: uuid.into(), text: content.into(), timestamp });
    }
    Ok(points)
}

/// `UUID_RE` in apiMachine.ts.
pub fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36 && b.iter().enumerate().all(|(i, c)| if [8, 13, 18, 23].contains(&i) { *c == b'-' } else { c.is_ascii_hexdigit() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write_session(dir: &Path, id: &str) -> Vec<String> {
        let lines = [
            json!({"type": "summary", "summary": "x"}),
            json!({"type": "user", "uuid": "u1", "message": {"content": "first"}, "timestamp": "2026-01-01T00:00:00.000Z"}),
            json!({"type": "assistant", "uuid": "a1", "message": {"content": [{"type": "text", "text": "hi"}]}}),
            json!({"type": "user", "uuid": "t1", "message": {"content": [{"type": "tool_result"}]}}),
            json!({"type": "user", "uuid": "s1", "isSidechain": true, "message": {"content": "side"}}),
            json!({"type": "user", "uuid": "u2", "message": {"content": "second"}, "timestamp": 5}),
            json!({"type": "assistant", "uuid": "a2", "message": {"content": []}}),
        ]
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>();
        std::fs::write(jsonl(dir, id), lines.join("\n") + "\n\nnot json\n").unwrap();
        lines
    }

    #[test]
    fn fork_truncate_list() {
        let d = tempfile::tempdir().unwrap();
        let lines = write_session(d.path(), "src");
        let pts = list_rewind_points(d.path(), "src").unwrap();
        assert_eq!(pts.iter().map(|p| p.uuid.as_str()).collect::<Vec<_>>(), vec!["u1", "u2"]);
        assert_eq!((pts[0].timestamp, pts[1].timestamp), (1767225600000, 5));
        assert_eq!(serde_json::to_value(&pts[0]).unwrap(), json!({"uuid": "u1", "text": "first", "timestamp": 1767225600000i64}));

        let copy = fork_session(d.path(), "src").unwrap();
        assert!(is_uuid(&copy));
        assert_eq!(std::fs::read(jsonl(d.path(), &copy)).unwrap(), std::fs::read(jsonl(d.path(), "src")).unwrap());

        let cut = fork_and_truncate_session(d.path(), "src", "u1").unwrap();
        assert_eq!(std::fs::read_to_string(jsonl(d.path(), &cut)).unwrap(), lines[..5].join("\n") + "\n");
        let cut2 = fork_and_truncate_session(d.path(), "src", "u2").unwrap();
        assert_eq!(std::fs::read_to_string(jsonl(d.path(), &cut2)).unwrap(), lines.join("\n") + "\nnot json\n");

        assert!(matches!(fork_and_truncate_session(d.path(), "src", "nope"), Err(ForkError::TruncateUuidNotFound { .. })));
        assert!(matches!(fork_session(d.path(), "missing"), Err(ForkError::SourceMissing(_))));
        assert!(matches!(fork_and_truncate_session(d.path(), "missing", "u1"), Err(ForkError::SourceMissing(_))));
        assert!(matches!(list_rewind_points(d.path(), "missing"), Err(ForkError::SourceMissing(_))));
        // No temp files left behind.
        assert_eq!(std::fs::read_dir(d.path()).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains(".tmp-")).count(), 0);
    }

    #[test]
    fn project_path_and_uuid() {
        let p = project_path("/home/u/my proj.x");
        assert!(p.ends_with("projects/-home-u-my-proj-x"), "{}", p.display());
        assert!(is_uuid("0f3c5e2a-1b2c-4d5e-8f90-abcdefABCDEF"));
        assert!(!is_uuid("0f3c5e2a1b2c-4d5e-8f90-abcdefabcdef0") && !is_uuid("x"));
    }
}
