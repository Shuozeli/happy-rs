//! `commands/codexCommand.ts` + `codex/cliArgs.ts` + `utils/sandboxFlags.ts`: `happy codex` args.

use std::path::PathBuf;

use happy_protocol::state::PermissionMode;

use crate::types::ReasoningEffort;

/// Options of [`crate::runner::run_codex`] (TS `runCodex(opts)` + Rust-only knobs).
#[derive(Debug, Clone, Default)]
pub struct CodexStartOptions {
    /// `--started-by daemon` (default terminal).
    pub started_by_daemon: bool,
    /// `--no-sandbox`: ignore `settings.sandboxConfig`.
    pub no_sandbox: bool,
    /// `--resume <thread-id>` / `-r` / `--resume=<id>`.
    pub resume_thread_id: Option<String>,
    pub permission_mode: Option<PermissionMode>,
    pub model: Option<String>,
    pub effort: Option<ReasoningEffort>,
    /// Working directory of the session (default: process cwd).
    pub working_directory: Option<PathBuf>,
    /// The `codex` executable (default `codex` on PATH).
    pub codex_path: Option<PathBuf>,
    /// argv prefix of a stdio MCP bridge (TS: `node happy-mcp.mjs`); `--url <happy MCP url>` is
    /// appended. `None` registers the Happy MCP server with Codex as a streamable-HTTP server.
    pub happy_mcp_bridge: Option<Vec<String>>,
}

/// `extractNoSandboxFlag`.
pub fn extract_no_sandbox_flag(args: &[String]) -> (bool, Vec<String>) {
    let no = args.iter().any(|a| a == "--no-sandbox");
    (no, args.iter().filter(|a| *a != "--no-sandbox").cloned().collect())
}

/// `extractCodexResumeFlag`.
pub fn extract_codex_resume_flag(args: &[String]) -> Result<(Option<String>, Vec<String>), String> {
    const ONCE: &str = "Codex resume flag can only be provided once.";
    const NEEDS_ID: &str = "Codex resume requires a thread ID: happy codex --resume <thread-id>";
    let mut rest = Vec::new();
    let mut id: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--resume" || a == "-r" {
            if id.is_some() {
                return Err(ONCE.into());
            }
            match args.get(i + 1) {
                Some(n) if !n.is_empty() && !n.starts_with('-') => id = Some(n.clone()),
                _ => return Err(NEEDS_ID.into()),
            }
            i += 2;
            continue;
        }
        if let Some(v) = a.strip_prefix("--resume=") {
            if id.is_some() {
                return Err(ONCE.into());
            }
            let v = session_mappers::js::trim(v);
            if v.is_empty() {
                return Err(NEEDS_ID.into());
            }
            id = Some(v.to_owned());
            i += 1;
            continue;
        }
        rest.push(a.clone());
        i += 1;
    }
    Ok((id, rest))
}

/// `happy codex [--started-by daemon|terminal] [--permission-mode M] [--model M] [--effort E]
/// [--yolo] [--resume <thread>] [--no-sandbox]` (`handleCodexCommand`). Unknown args are ignored
/// like the TS loop; invalid mode/effort values are rejected (TS forwards them unchecked).
pub fn parse_codex_args(args: &[String]) -> Result<CodexStartOptions, String> {
    let (no_sandbox, args) = extract_no_sandbox_flag(args);
    let (resume, args) = extract_codex_resume_flag(&args)?;
    let mut o = CodexStartOptions { no_sandbox, resume_thread_id: resume, ..Default::default() };
    let mut i = 0;
    while i < args.len() {
        let next = |i: &mut usize| -> Option<String> {
            *i += 1;
            args.get(*i).cloned()
        };
        match args[i].as_str() {
            "--started-by" => o.started_by_daemon = next(&mut i).as_deref() == Some("daemon"),
            "--permission-mode" => {
                o.permission_mode = match next(&mut i) {
                    Some(m) => Some(PermissionMode::parse(&m).ok_or_else(|| format!("invalid --permission-mode {m}"))?),
                    None => None,
                }
            }
            "--model" => o.model = next(&mut i),
            "--effort" => {
                o.effort = match next(&mut i) {
                    Some(e) => Some(ReasoningEffort::parse(&e).ok_or_else(|| format!("invalid --effort {e}"))?),
                    None => None,
                }
            }
            "--yolo" => o.permission_mode = Some(PermissionMode::Yolo),
            _ => {}
        }
        i += 1;
    }
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn resume_flag() {
        assert_eq!(extract_codex_resume_flag(&a(&["--model", "x"])).unwrap(), (None, a(&["--model", "x"])));
        assert_eq!(extract_codex_resume_flag(&a(&["--resume", "t1", "--yolo"])).unwrap(), (Some("t1".into()), a(&["--yolo"])));
        assert_eq!(extract_codex_resume_flag(&a(&["-r", "t1"])).unwrap().0.as_deref(), Some("t1"));
        assert_eq!(extract_codex_resume_flag(&a(&["--resume=t2"])).unwrap().0.as_deref(), Some("t2"));
        assert!(extract_codex_resume_flag(&a(&["--resume"])).is_err());
        assert!(extract_codex_resume_flag(&a(&["--resume", "--yolo"])).is_err());
        assert!(extract_codex_resume_flag(&a(&["--resume="])).is_err());
        assert!(extract_codex_resume_flag(&a(&["-r", "a", "-r", "b"])).is_err());
    }

    #[test]
    fn daemon_args() {
        let o = parse_codex_args(&a(&["--resume", "th", "--started-by", "daemon", "--permission-mode", "safe-yolo", "--model", "gpt-5.5", "--effort", "high", "--no-sandbox"])).unwrap();
        assert!(o.started_by_daemon && o.no_sandbox);
        assert_eq!((o.resume_thread_id.as_deref(), o.permission_mode, o.model.as_deref(), o.effort), (Some("th"), Some(PermissionMode::SafeYolo), Some("gpt-5.5"), Some(ReasoningEffort::High)));
        assert_eq!(parse_codex_args(&a(&["--yolo"])).unwrap().permission_mode, Some(PermissionMode::Yolo));
        assert!(parse_codex_args(&a(&["--effort", "ultra"])).is_err());
        assert!(!parse_codex_args(&a(&["--started-by", "terminal", "--unknown"])).unwrap().started_by_daemon);
    }
}
