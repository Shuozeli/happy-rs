//! `daemon/doctor.ts` (process discovery / `doctor clean`) + `ui/doctor.ts`
//! (`happy doctor`, `happy daemon status`). Process listing reads `/proc` (Linux) or `ps`.

use std::time::Duration;

use happy_client::persistence::{read_credentials, read_daemon_state, read_settings};
use happy_client::Config;

use crate::control_client::{check_if_daemon_running_and_cleanup_stale_state, kill, pid_alive};

#[derive(Debug, Clone, PartialEq)]
pub struct ProcInfo {
    pub pid: u32,
    pub name: String,
    pub cmd: String,
}

/// All processes: `/proc` on Linux, `ps -axo pid=,comm=,args=` elsewhere.
pub fn list_processes() -> Vec<ProcInfo> {
    if let Ok(rd) = std::fs::read_dir("/proc") {
        return rd
            .filter_map(Result::ok)
            .filter_map(|e| {
                let pid: u32 = e.file_name().to_str()?.parse().ok()?;
                let cmd = std::fs::read(e.path().join("cmdline")).ok()?;
                let cmd = String::from_utf8_lossy(&cmd).split('\0').filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
                let name = std::fs::read_to_string(e.path().join("comm")).unwrap_or_default().trim().to_owned();
                Some(ProcInfo { pid, name, cmd })
            })
            .collect();
    }
    let Ok(o) = std::process::Command::new("ps").args(["-axo", "pid=,comm=,args="]).output() else { return vec![] };
    String::from_utf8_lossy(&o.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let pid = it.next()?.parse().ok()?;
            let comm = it.next()?.to_owned();
            let name = comm.rsplit('/').next().unwrap_or(&comm).to_owned();
            Some(ProcInfo { pid, name, cmd: it.collect::<Vec<_>>().join(" ") })
        })
        .collect()
}

/// `findAllHappyProcesses` classification; `None` = not a Happy process.
pub fn classify(p: &ProcInfo, current_pid: u32) -> Option<&'static str> {
    let (cmd, name) = (p.cmd.as_str(), p.name.as_str());
    let is_happy = name.contains("happy")
        || (name == "node" && (cmd.contains("happy-cli") || cmd.contains("dist/index.mjs")))
        || cmd.contains("happy.mjs")
        || cmd.contains("happy-coder")
        || cmd.contains("/happy/")
        || (cmd.contains("tsx") && cmd.contains("src/index.ts") && cmd.contains("happy-cli"));
    if !is_happy {
        return None;
    }
    let tsx = cmd.contains("tsx");
    Some(if p.pid == current_pid {
        "current"
    } else if cmd.contains("--version") {
        if tsx { "dev-daemon-version-check" } else { "daemon-version-check" }
    } else if cmd.contains("daemon start-sync") || cmd.contains("daemon start") {
        if tsx { "dev-daemon" } else { "daemon" }
    } else if cmd.contains("--started-by daemon") {
        if tsx { "dev-daemon-spawned" } else { "daemon-spawned-session" }
    } else if cmd.contains("doctor") {
        if tsx { "dev-doctor" } else { "doctor" }
    } else if cmd.contains("--yolo") {
        "dev-session"
    } else if tsx {
        "dev-related"
    } else {
        "user-session"
    })
}

pub fn find_all_happy_processes(procs: &[ProcInfo]) -> Vec<(ProcInfo, &'static str)> {
    let me = std::process::id();
    procs.iter().filter_map(|p| Some((p.clone(), classify(p, me)?))).collect()
}

const RUNAWAY: &[&str] = &["daemon", "dev-daemon", "daemon-spawned-session", "dev-daemon-spawned", "daemon-version-check", "dev-daemon-version-check"];

/// `findRunawayHappyProcesses`.
pub fn find_runaway(procs: &[ProcInfo]) -> Vec<ProcInfo> {
    let me = std::process::id();
    find_all_happy_processes(procs).into_iter().filter(|(p, t)| p.pid != me && RUNAWAY.contains(t)).map(|(p, _)| p).collect()
}

/// `killRunawayHappyProcesses`: SIGTERM, then SIGKILL after 1s. DESTRUCTIVE: every daemon and
/// daemon-spawned session on the machine, whichever home directory it uses.
pub async fn kill_runaway() -> (usize, Vec<(u32, String)>) {
    let mut killed = 0;
    let mut errors = vec![];
    for p in find_runaway(&list_processes()) {
        println!("Killing runaway process PID {}: {}", p.pid, p.cmd);
        if !kill(p.pid, libc::SIGTERM) {
            let e = std::io::Error::last_os_error().to_string();
            println!("Failed to kill process PID {}: {e}", p.pid);
            errors.push((p.pid, e));
            continue;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        if pid_alive(p.pid) {
            println!("Process PID {} ignored SIGTERM, using SIGKILL", p.pid);
            kill(p.pid, libc::SIGKILL);
        }
        println!("Successfully killed runaway process PID {}", p.pid);
        killed += 1;
    }
    (killed, errors)
}

async fn daemon_status_section(cfg: &Config) {
    println!("\n🤖 Daemon Status");
    let running = check_if_daemon_running_and_cleanup_stale_state(cfg).await;
    let state = read_daemon_state(cfg);
    match (&state, running) {
        (Some(s), true) => {
            println!("✓ Daemon is running");
            println!("  PID:     {}", s.pid);
            println!("  Port:    {}", s.http_port);
            println!("  Started: {}", s.start_time);
            println!("  Version: {}", s.started_with_cli_version);
        }
        (Some(_), false) => println!("⚠️  Daemon state exists but process not running (stale)"),
        _ => println!("❌ Daemon is not running"),
    }
    if let Some(s) = state {
        println!("\n📄 Daemon State:");
        println!("Location: {}", cfg.daemon_state_file().display());
        println!("{}", serde_json::to_string_pretty(&s).unwrap());
    }
}

/// `runDoctorDaemon` (`happy daemon status`).
pub async fn run_doctor_daemon(cfg: &Config) {
    daemon_status_section(cfg).await;
    println!("\nRun `happy-rs doctor` for full diagnostics.\n");
}

/// `runDoctorCommand` (`happy doctor`).
pub async fn run_doctor(cfg: &Config) {
    println!("\n🩺 Happy CLI Doctor (happy-rs)\n");
    let procs = find_all_happy_processes(&list_processes());
    if procs.is_empty() {
        println!("❌ No happy processes found");
    } else {
        println!("🔍 All Happy CLI Processes");
        let mut types: Vec<&str> = vec![];
        for (_, t) in &procs {
            if !types.contains(t) {
                types.push(t);
            }
        }
        for t in types {
            println!("\n{t}:");
            for (p, _) in procs.iter().filter(|(_, pt)| *pt == t) {
                println!("  PID {}: {}", p.pid, if p.cmd.is_empty() { &p.name } else { &p.cmd });
            }
        }
        if procs.len() > 1 {
            println!("\n💡 Process Management\nTo clean up runaway processes: happy-rs doctor clean");
        }
    }

    println!("\n📝 Log Files");
    let mut logs: Vec<(String, std::path::PathBuf, std::time::SystemTime)> = std::fs::read_dir(cfg.logs_dir())
        .map(|rd| {
            rd.filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().ends_with(".log"))
                .filter_map(|e| Some((e.file_name().to_string_lossy().into_owned(), e.path(), e.metadata().ok()?.modified().ok()?)))
                .collect()
        })
        .unwrap_or_default();
    logs.sort_by_key(|l| std::cmp::Reverse(l.2));
    if logs.is_empty() {
        println!("No log files found");
    } else {
        let (daemon, regular): (Vec<_>, Vec<_>) = logs.iter().partition(|(f, _, _)| f.contains("daemon"));
        if !regular.is_empty() {
            println!("\nRecent Logs:");
            for (f, p, _) in regular.iter().take(10) {
                println!("  {f}\n    {}", p.display());
            }
        }
        if daemon.is_empty() {
            println!("\nNo daemon log files found");
        } else {
            println!("\nDaemon Logs:");
            for (f, p, _) in daemon.iter().take(5) {
                println!("  {f}\n    {}", p.display());
            }
        }
    }

    println!("\n🌍 Environment Variables");
    for k in ["HAPPY_HOME_DIR", "HAPPY_SERVER_URL", "HAPPY_DAEMON_SESSION_COMMAND", "DEBUG"] {
        println!("{k}: {}", std::env::var(k).unwrap_or_else(|_| "not set".into()));
    }
    println!("\n📄 Settings (settings.json):\n{}", serde_json::to_string_pretty(&read_settings(cfg)).unwrap());

    println!("\n📋 Basic Information");
    println!("Happy CLI Version: {} (happy-rs {})", cfg.cli_version, env!("CARGO_PKG_VERSION"));
    println!("Platform: {} {}", happy_client::config::platform(), std::env::consts::ARCH);
    println!("\n⚙️  Configuration");
    println!("Happy Home: {}", cfg.home_dir.display());
    println!("Server URL: {}", cfg.server_url);
    println!("Logs Dir: {}", cfg.logs_dir().display());
    println!("\n🔐 Authentication");
    if read_credentials(cfg).is_some() {
        println!("✓ Authenticated (credentials found)");
    } else {
        println!("⚠️  Not authenticated (no credentials)");
    }
    daemon_status_section(cfg).await;
    println!("\n✅ Doctor diagnosis complete!\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: u32, name: &str, cmd: &str) -> ProcInfo {
        ProcInfo { pid, name: name.into(), cmd: cmd.into() }
    }

    #[test]
    fn classification() {
        let me = 1;
        assert_eq!(classify(&p(1, "happy-rs", "happy-rs doctor"), me), Some("current"));
        assert_eq!(classify(&p(2, "happy-rs", "/x/happy-rs daemon start-sync"), me), Some("daemon"));
        assert_eq!(classify(&p(3, "node", "node --no-warnings /n/lib/node_modules/happy/dist/index.mjs daemon start-sync"), me), Some("daemon"));
        assert_eq!(classify(&p(4, "happy-rs", "happy-rs claude --happy-starting-mode remote --started-by daemon"), me), Some("daemon-spawned-session"));
        assert_eq!(classify(&p(5, "node", "node tsx src/index.ts daemon start happy-cli"), me), Some("dev-daemon"));
        assert_eq!(classify(&p(6, "happy-rs", "happy-rs claude"), me), Some("user-session"));
        assert_eq!(classify(&p(7, "happy", "happy --version"), me), Some("daemon-version-check"));
        assert_eq!(classify(&p(8, "bash", "bash -l"), me), None);
        let all = vec![p(2, "happy-rs", "happy-rs daemon start-sync"), p(6, "happy-rs", "happy-rs claude"), p(9, "happy-rs", "happy-rs claude --started-by daemon")];
        assert_eq!(find_runaway(&all).iter().map(|p| p.pid).collect::<Vec<_>>(), vec![2, 9]);
    }

    #[test]
    fn lists_this_process() {
        let me = std::process::id();
        assert!(list_processes().iter().any(|p| p.pid == me && !p.cmd.is_empty()));
    }
}
