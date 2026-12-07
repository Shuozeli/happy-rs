//! `index.ts` dispatch for `happy daemon <sub>` and `happy doctor [clean]`.

use std::time::Duration;

use happy_client::Config;

use crate::control_client::check_if_daemon_running_and_cleanup_stale_state;
use crate::run::{spawn_detached, start_daemon, DaemonOptions};

const DAEMON_HELP: &str = "
happy-rs daemon - Daemon management

Usage:
  happy-rs daemon start              Start the daemon (detached)
  happy-rs daemon start-sync         Run the daemon in the foreground
  happy-rs daemon stop               Stop the daemon (sessions stay alive)
  happy-rs daemon status             Show daemon status
  happy-rs daemon list               List active sessions
  happy-rs daemon stop-session <id>  Stop one session
  happy-rs daemon logs               Print the latest daemon log path
  happy-rs daemon install            Install as a service (systemd user unit / launchd)
  happy-rs daemon uninstall          Remove the service

  If you want to kill all happy related processes run
  happy-rs doctor clean

Note: The daemon runs in the background and manages Claude sessions.
";

/// `happy daemon ...`; returns the exit code.
pub async fn daemon_command(cfg: Config, args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("list") => {
            let sessions = happy_client::daemon_control::list_sessions(&cfg).await;
            if sessions.is_empty() {
                println!("No active sessions this daemon is aware of (they might have been started by a previous version of the daemon)");
            } else {
                println!("Active sessions:");
                println!("{}", serde_json::to_string_pretty(&sessions).unwrap());
            }
            0
        }
        Some("stop-session") => {
            let Some(id) = args.get(1) else {
                eprintln!("Session ID required");
                return 1;
            };
            let ok = happy_client::daemon_control::stop_session(&cfg, id).await;
            println!("{}", if ok { "Session stopped" } else { "Failed to stop session" });
            0
        }
        Some("start") => {
            let exe = std::env::current_exe().unwrap_or_else(|_| "happy-rs".into());
            if let Err(e) = spawn_detached(&exe, &["daemon".into(), "start-sync".into()], None, &crate::env::sanitize(&crate::env::process_env())) {
                eprintln!("Failed to start daemon: {e}");
                return 1;
            }
            for _ in 0..50 {
                if check_if_daemon_running_and_cleanup_stale_state(&cfg).await {
                    println!("Daemon started successfully");
                    return 0;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            eprintln!("Failed to start daemon");
            1
        }
        Some("start-sync") => start_daemon(DaemonOptions::from_env(cfg)).await,
        Some("stop") => {
            crate::control_client::stop_daemon(&cfg).await;
            0
        }
        Some("status") => {
            crate::doctor::run_doctor_daemon(&cfg).await;
            0
        }
        Some("logs") => {
            let recorded = happy_client::persistence::read_daemon_state(&cfg).and_then(|s| s.daemon_log_path);
            match crate::logger::list_daemon_logs(&cfg.logs_dir(), recorded.as_deref()).first() {
                Some(p) => println!("{}", p.display()),
                None => println!("No daemon logs found"),
            }
            0
        }
        Some("install") => {
            let exe = std::env::current_exe().unwrap_or_else(|_| "happy-rs".into());
            report(crate::install::install(&exe))
        }
        Some("uninstall") => report(crate::install::uninstall()),
        _ => {
            println!("{DAEMON_HELP}");
            0
        }
    }
}

fn report(r: Result<String, String>) -> i32 {
    match r {
        Ok(m) => {
            println!("{m}");
            0
        }
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    }
}

/// `happy doctor [clean]`.
pub async fn doctor_command(cfg: Config, args: &[String]) -> i32 {
    if args.first().map(String::as_str) == Some("clean") {
        if args[1..].iter().any(|a| a == "--help" || a == "-h") {
            println!("\nhappy-rs doctor clean - Kill all happy-related processes (daemon + sessions)\n\nWarning: This is destructive — it terminates the daemon and every running session.\n");
            return 0;
        }
        let (killed, errors) = crate::doctor::kill_runaway().await;
        println!("Cleaned up {killed} runaway processes");
        if !errors.is_empty() {
            println!("Errors: {errors:?}");
        }
        return 0;
    }
    crate::doctor::run_doctor(&cfg).await;
    0
}
