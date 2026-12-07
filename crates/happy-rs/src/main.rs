//! happy-rs: drop-in for `happy` (happy-cli).
//!
//!   happy-rs claude [--happy-starting-mode local|remote] [--started-by daemon|terminal]
//!                   [--model M] [--permission-mode P] [--effort E] [--claude-env K=V]
//!                   [--yolo] [--no-sandbox] [claude args...]
//!   happy-rs hook-forward <port>      (internal: Claude SessionStart hook)
//!   happy-rs daemon start|start-sync|stop|status|list|stop-session <id>|logs|install|uninstall
//!   happy-rs doctor [clean]

mod auth;

use std::collections::BTreeMap;

use happy_claude::mode::parse_effort;
use happy_claude::runner::{run_claude, StartOptions};
use happy_protocol::state::PermissionMode;

/// Version reported to the relay/app; matches the TS CLI line we replace.
const REPORTED_VERSION: &str = "1.2.6";

fn usage() -> ! {
    eprintln!("usage: happy-rs claude [--happy-starting-mode local|remote] [--started-by daemon|terminal] [--model M] [--permission-mode P] [--effort E] [--claude-env K=V] [--yolo] [--no-sandbox] [claude args...]\n       happy-rs daemon start|start-sync|stop|status|list|stop-session <id>|logs|install|uninstall\n       happy-rs codex|gemini|acp <agent> [...]   happy-rs connect gemini   happy-rs mcp-bridge --url <u>\n       happy-rs auth login [--force]|logout|status\n       happy-rs doctor [clean]\n       happy-rs hook-forward <port> [event]");
    std::process::exit(2)
}

/// TS `index.ts` claude argument parsing: Happy flags are consumed, the rest passes through.
fn parse_claude_args(args: &[String]) -> Result<StartOptions, String> {
    let mut o = StartOptions::default();
    let mut pass = Vec::new();
    let mut env = BTreeMap::new();
    let mut i = 0;
    let next = |i: &mut usize| -> Result<String, String> {
        *i += 1;
        args.get(*i).cloned().ok_or_else(|| format!("missing value for {}", args[*i - 1]))
    };
    let mut explicit_mode: Option<bool> = None;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--no-sandbox" => o.no_sandbox = true,
            "--happy-starting-mode" => {
                let m = next(&mut i)?;
                explicit_mode = Some(match m.as_str() {
                    "local" => true,
                    "remote" => false,
                    _ => return Err(format!("invalid --happy-starting-mode {m}")),
                });
            }
            "--yolo" => pass.push("--dangerously-skip-permissions".to_string()),
            "--model" => o.model = Some(next(&mut i)?),
            "--permission-mode" => {
                let m = next(&mut i)?;
                o.permission_mode = Some(PermissionMode::parse(&m).ok_or_else(|| format!("invalid --permission-mode {m}"))?);
            }
            "--effort" => {
                let e = next(&mut i)?;
                o.effort = Some(parse_effort(&e).ok_or_else(|| format!("invalid --effort {e}"))?);
            }
            "--started-by" => o.started_by_daemon = next(&mut i)? == "daemon",
            "--js-runtime" => {
                next(&mut i)?;
            }
            "--claude-env" => {
                let kv = next(&mut i)?;
                let (k, v) = kv.split_once('=').ok_or_else(|| format!("Invalid --claude-env format: {kv}. Expected KEY=VALUE"))?;
                env.insert(k.to_owned(), v.to_owned());
            }
            "--chrome" | "--no-chrome" => {}
            "--settings" => {
                next(&mut i)?;
                eprintln!("⚠️  Warning: --settings is used internally by Happy for session tracking; ignored.");
            }
            _ => {
                pass.push(a.to_owned());
                if i + 1 < args.len() && !args[i + 1].starts_with('-') {
                    i += 1;
                    pass.push(args[i].clone());
                }
            }
        }
        i += 1;
    }
    // TS loop default is local; daemon-spawned sessions must be remote.
    o.start_local = explicit_mode.unwrap_or(!o.started_by_daemon && std::io::IsTerminal::is_terminal(&std::io::stdin()));
    if o.started_by_daemon && o.start_local {
        return Err("Daemon-spawned sessions cannot use local/interactive mode. Use --happy-starting-mode remote or spawn sessions directly from terminal.".into());
    }
    o.claude_args = pass;
    o.claude_env_vars = env;
    Ok(o)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("hook-forward") => {
            let port = args.get(1).and_then(|p| p.parse().ok()).unwrap_or_else(|| usage());
            match args.get(2).map(String::as_str) {
                Some("event") => happy_claude::hook_server::forward_stdin_to(port, "/hook/event"),
                _ => happy_claude::hook_server::forward_stdin(port),
            }
        }
        Some("claude") | None => {
            let rest = if args.is_empty() { &[][..] } else { &args[1..] };
            let mut opts = parse_claude_args(rest).unwrap_or_else(|e| {
                eprintln!("{e}");
                std::process::exit(2)
            });
            let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "happy-rs".into());
            opts.hook_forwarder = format!("\"{exe}\" hook-forward");
            let cfg = happy_client::Config::from_env(REPORTED_VERSION);
            let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
            let code = rt.block_on(async move {
                // TS: authAndSetupMachineIfNeeded() before the first terminal session.
                if happy_client::persistence::read_credentials(&cfg).is_none() && std::io::IsTerminal::is_terminal(&std::io::stdin()) && !opts.started_by_daemon {
                    if let Err(e) = auth::login_interactive(&cfg).await {
                        eprintln!("Authentication failed: {e}");
                        return 1;
                    }
                }
                match run_claude(cfg, opts).await {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("{e}");
                        1
                    }
                }
            });
            std::process::exit(code);
        }
        Some("auth") => {
            let cfg = happy_client::Config::from_env(REPORTED_VERSION);
            let rest = args[1..].to_vec();
            let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
            std::process::exit(rt.block_on(auth::auth_command(cfg, &rest)));
        }
        Some(cmd @ ("daemon" | "doctor")) => {
            let cfg = happy_client::Config::from_env(REPORTED_VERSION);
            let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
            let rest = args[1..].to_vec();
            let code = rt.block_on(async move {
                if cmd == "daemon" {
                    happy_daemon::cli::daemon_command(cfg, &rest).await
                } else {
                    happy_daemon::cli::doctor_command(cfg, &rest).await
                }
            });
            std::process::exit(code);
        }
        Some(sub @ ("codex" | "gemini" | "acp" | "mcp-bridge" | "connect" | "openclaw" | "agy")) => {
            let cfg = happy_client::Config::from_env(REPORTED_VERSION);
            let rest = args[1..].to_vec();
            let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "happy-rs".into());
            let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
            let code = rt.block_on(async move { run_agent_command(sub, cfg, rest, exe).await });
            std::process::exit(code);
        }
        Some("--version" | "-v") => println!("happy-rs {} (reports {REPORTED_VERSION})", env!("CARGO_PKG_VERSION")),
        _ => usage(),
    }
}

/// `happy codex|gemini|acp|mcp-bridge|connect ...` (index.ts dispatch for non-Claude agents).
async fn run_agent_command(sub: &str, cfg: happy_client::Config, rest: Vec<String>, exe: String) -> i32 {
    let fail = |e: String| {
        eprintln!("Error: {e}");
        1
    };
    match sub {
        "codex" => match happy_codex::parse_codex_args(&rest) {
            Err(e) => fail(e),
            Ok(opts) => match happy_codex::run_codex(cfg, opts).await {
                Ok(c) => c,
                Err(e) => fail(e.to_string()),
            },
        },
        "gemini" => {
            let cmd = happy_acp::cli::parse_gemini_args(&rest);
            if let Some(code) = happy_acp::gemini::cli::run_subcommand(&cfg, &cmd, &Default::default()).await {
                return code;
            }
            let happy_acp::cli::GeminiCommand::Run { started_by } = cmd else { return 2 };
            let common = happy_acp::CommonOptions { started_by, mcp_bridge: Some(vec![exe, "mcp-bridge".into()]), ..Default::default() };
            match happy_acp::run_gemini(cfg, happy_acp::GeminiRunOptions { common, ..Default::default() }).await {
                Ok(c) => c,
                Err(e) => fail(e.to_string()),
            }
        }
        "acp" => match happy_acp::cli::parse_acp_args(&rest) {
            Err(e) => fail(e),
            Ok(a) => {
                let common = happy_acp::CommonOptions { started_by: a.started_by, mcp_bridge: Some(vec![exe, "mcp-bridge".into()]), ..Default::default() };
                match happy_acp::run_acp(cfg, happy_acp::AcpRunOptions { agent_name: a.agent.agent_name, command: a.agent.command, args: a.agent.args, verbose: a.verbose, common }).await {
                    Ok(c) => c,
                    Err(e) => fail(e.to_string()),
                }
            }
        },
        "openclaw" => match happy_openclaw::parse_openclaw_args(&rest) {
            Err(e) => fail(e),
            Ok(opts) => match happy_openclaw::run_openclaw(cfg, opts).await {
                Ok(c) => c,
                Err(e) => fail(e.to_string()),
            },
        },
        "agy" => match happy_agy::parse_agy_args(&rest) {
            Err(e) => fail(e),
            Ok(opts) => match happy_agy::run_agy(cfg, opts).await {
                Ok(c) => c,
                Err(e) => fail(e.to_string()),
            },
        },
        "mcp-bridge" => happy_acp::mcp_bridge::run_stdio_bridge(&rest).await,
        "connect" => match rest.first().map(String::as_str) {
            Some("gemini") => happy_acp::gemini::connect::connect_gemini(&cfg).await,
            other => fail(format!("happy-rs connect {}: not supported yet (only gemini)", other.unwrap_or(""))),
        },
        _ => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn daemon_spawn_args() {
        let o = parse_claude_args(&a(&["--happy-starting-mode", "remote", "--started-by", "daemon", "--permission-mode", "yolo", "--model", "sonnet", "--effort", "high", "--resume", "abc-def"])).unwrap();
        assert!(o.started_by_daemon);
        assert_eq!((o.model.as_deref(), o.permission_mode, o.effort), (Some("sonnet"), Some(PermissionMode::Yolo), Some(claude_agent::Effort::High)));
        assert_eq!(o.claude_args, a(&["--resume", "abc-def"]));
    }

    #[test]
    fn passthrough_and_env() {
        let o = parse_claude_args(&a(&["--yolo", "--claude-env", "A=b=c", "--verbose", "--add-dir", "/x", "--no-sandbox"])).unwrap();
        assert_eq!(o.claude_args, a(&["--dangerously-skip-permissions", "--verbose", "--add-dir", "/x"]));
        assert_eq!(o.claude_env_vars["A"], "b=c");
        assert!(o.no_sandbox);
        assert!(parse_claude_args(&a(&["--happy-starting-mode", "local"])).unwrap().start_local);
        assert!(parse_claude_args(&a(&["--happy-starting-mode", "local", "--started-by", "daemon"])).is_err());
        assert!(!parse_claude_args(&a(&["--started-by", "daemon"])).unwrap().start_local);
    }
}
