//! `index.ts` argument handling for `happy gemini ...` and `happy acp ...`.

use crate::agent_config::{resolve_acp_agent_config, ResolvedAcpAgentConfig};

/// What `happy gemini <args>` does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GeminiCommand {
    /// `gemini model set <model>`
    ModelSet(String),
    /// `gemini model get`
    ModelGet,
    /// `gemini project set <project-id>`
    ProjectSet(String),
    /// `gemini project get`
    ProjectGet,
    /// `gemini project` (usage)
    ProjectHelp,
    /// Start a Gemini session. Only `--started-by <v>` is interpreted (like TS); every other
    /// argument (e.g. the daemon's `--happy-starting-mode remote`) is ignored.
    Run { started_by: Option<String> },
}

/// `parse_gemini_args(args)`: `args` are the arguments after `gemini`.
pub fn parse_gemini_args(args: &[String]) -> GeminiCommand {
    let a = |i: usize| args.get(i).map(String::as_str);
    match (a(0), a(1), a(2)) {
        (Some("model"), Some("set"), Some(m)) if !m.is_empty() => {
            return GeminiCommand::ModelSet(m.to_owned())
        }
        (Some("model"), Some("get"), _) => return GeminiCommand::ModelGet,
        (Some("project"), Some("set"), Some(p)) if !p.is_empty() => {
            return GeminiCommand::ProjectSet(p.to_owned())
        }
        (Some("project"), Some("get"), _) => return GeminiCommand::ProjectGet,
        (Some("project"), None | Some(""), _) => return GeminiCommand::ProjectHelp,
        _ => {}
    }
    let mut started_by = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--started-by" {
            i += 1;
            started_by = args.get(i).cloned();
        }
        i += 1;
    }
    GeminiCommand::Run { started_by }
}

/// Parsed `happy acp <args>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpArgs {
    pub started_by: Option<String>,
    pub verbose: bool,
    pub agent: ResolvedAcpAgentConfig,
}

/// `parse_acp_args(args)`: `args` are the arguments after `acp`. `--started-by` / `--verbose`
/// are consumed until `--`; everything else goes to `resolveAcpAgentConfig`.
pub fn parse_acp_args(args: &[String]) -> Result<AcpArgs, String> {
    let mut started_by = None;
    let mut verbose = false;
    let mut rest = Vec::new();
    let mut custom = false;
    let mut i = 0;
    while i < args.len() {
        let x = &args[i];
        if !custom && x == "--started-by" {
            i += 1;
            started_by = args.get(i).cloned();
            i += 1;
            continue;
        }
        if !custom && x == "--verbose" {
            verbose = true;
            i += 1;
            continue;
        }
        if x == "--" {
            custom = true;
        }
        rest.push(x.clone());
        i += 1;
    }
    Ok(AcpArgs {
        started_by,
        verbose,
        agent: resolve_acp_agent_config(&rest)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn gemini() {
        assert_eq!(
            parse_gemini_args(&a(&[
                "--happy-starting-mode",
                "remote",
                "--started-by",
                "daemon"
            ])),
            GeminiCommand::Run {
                started_by: Some("daemon".into())
            }
        );
        assert_eq!(
            parse_gemini_args(&[]),
            GeminiCommand::Run { started_by: None }
        );
        assert_eq!(
            parse_gemini_args(&a(&["model", "set", "gemini-2.5-flash"])),
            GeminiCommand::ModelSet("gemini-2.5-flash".into())
        );
        assert_eq!(
            parse_gemini_args(&a(&["model", "set"])),
            GeminiCommand::Run { started_by: None }
        );
        assert_eq!(
            parse_gemini_args(&a(&["model", "get"])),
            GeminiCommand::ModelGet
        );
        assert_eq!(
            parse_gemini_args(&a(&["project", "set", "p"])),
            GeminiCommand::ProjectSet("p".into())
        );
        assert_eq!(
            parse_gemini_args(&a(&["project", "get"])),
            GeminiCommand::ProjectGet
        );
        assert_eq!(
            parse_gemini_args(&a(&["project"])),
            GeminiCommand::ProjectHelp
        );
        assert_eq!(
            parse_gemini_args(&a(&["project", "x"])),
            GeminiCommand::Run { started_by: None }
        );
    }

    #[test]
    fn acp() {
        let r = parse_acp_args(&a(&[
            "--started-by",
            "daemon",
            "--verbose",
            "opencode",
            "--acp",
        ]))
        .unwrap();
        assert_eq!(
            (r.started_by.as_deref(), r.verbose, r.agent.args.clone()),
            (Some("daemon"), true, a(&["acp"]))
        );
        let r = parse_acp_args(&a(&["--", "my", "--verbose", "--started-by", "x"])).unwrap();
        assert_eq!(r.agent.command, "my");
        assert_eq!(r.agent.args, a(&["--verbose", "--started-by", "x"]));
        assert!(!r.verbose);
        assert!(parse_acp_args(&[]).is_err());
    }
}
