//! `agent/acp/acpAgentConfig.ts`: `happy acp <agent>` / `happy acp -- <command> [args]`.

/// `KNOWN_ACP_AGENTS`.
pub const KNOWN_ACP_AGENTS: &[(&str, &str, &[&str])] = &[
    ("gemini", "gemini", &["--experimental-acp"]),
    ("opencode", "opencode", &["acp"]),
];

/// `ResolvedAcpAgentConfig`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAcpAgentConfig {
    pub agent_name: String,
    pub command: String,
    pub args: Vec<String>,
}

/// `resolveAcpAgentConfig`.
pub fn resolve_acp_agent_config(cli_args: &[String]) -> Result<ResolvedAcpAgentConfig, String> {
    let Some(first) = cli_args.first() else {
        return Err("Usage: happy acp <agent-name> or happy acp -- <command> [args]".into());
    };
    if first == "--" {
        let command = cli_args
            .get(1)
            .filter(|c| !c.is_empty())
            .ok_or("Missing command after \"--\". Usage: happy acp -- <command> [args]")?;
        return Ok(ResolvedAcpAgentConfig {
            agent_name: command.clone(),
            command: command.clone(),
            args: cli_args[2..].to_vec(),
        });
    }
    if let Some((_, command, args)) = KNOWN_ACP_AGENTS.iter().find(|(n, _, _)| n == first) {
        let passthrough = cli_args[1..]
            .iter()
            .filter(|a| !(first == "opencode" && *a == "--acp"))
            .cloned();
        return Ok(ResolvedAcpAgentConfig {
            agent_name: first.clone(),
            command: (*command).to_owned(),
            args: args
                .iter()
                .map(|s| (*s).to_owned())
                .chain(passthrough)
                .collect(),
        });
    }
    Ok(ResolvedAcpAgentConfig {
        agent_name: first.clone(),
        command: first.clone(),
        args: cli_args[1..].to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    // acpAgentConfig.test.ts
    #[test]
    fn cases() {
        assert_eq!(
            resolve_acp_agent_config(&a(&["gemini"])).unwrap(),
            ResolvedAcpAgentConfig {
                agent_name: "gemini".into(),
                command: "gemini".into(),
                args: a(&["--experimental-acp"])
            }
        );
        assert_eq!(
            resolve_acp_agent_config(&a(&["opencode", "--acp", "--port", "1"]))
                .unwrap()
                .args,
            a(&["acp", "--port", "1"])
        );
        assert_eq!(
            resolve_acp_agent_config(&a(&["--", "my-agent", "--acp"])).unwrap(),
            ResolvedAcpAgentConfig {
                agent_name: "my-agent".into(),
                command: "my-agent".into(),
                args: a(&["--acp"])
            }
        );
        assert_eq!(
            resolve_acp_agent_config(&a(&["custom", "x"])).unwrap(),
            ResolvedAcpAgentConfig {
                agent_name: "custom".into(),
                command: "custom".into(),
                args: a(&["x"])
            }
        );
        assert!(resolve_acp_agent_config(&[])
            .unwrap_err()
            .starts_with("Usage"));
        assert!(resolve_acp_agent_config(&a(&["--"]))
            .unwrap_err()
            .starts_with("Missing command"));
    }
}
