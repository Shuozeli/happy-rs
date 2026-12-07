//! `daemon/controlClient.ts` (the parts not already in `happy_client::daemon_control`):
//! liveness + version checks, stale-state cleanup, stopping a daemon (ours or TS).

use std::time::{Duration, Instant};

use happy_client::persistence::{clear_daemon_state, read_daemon_state};
use happy_client::Config;

/// `process.kill(pid, 0)` without spawning `kill(1)`.
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    // SAFETY: signal 0 only performs the existence/permission check.
    let r = unsafe { libc::kill(pid as i32, 0) };
    r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// `process.kill(pid, sig)`.
pub fn kill(pid: u32, sig: i32) -> bool {
    pid > 0 && pid <= i32::MAX as u32 && unsafe { libc::kill(pid as i32, sig) } == 0
}

/// `cleanupDaemonState`.
pub fn cleanup_daemon_state(cfg: &Config) {
    clear_daemon_state(cfg);
}

/// `checkIfDaemonRunningAndCleanupStaleState`.
pub async fn check_if_daemon_running_and_cleanup_stale_state(cfg: &Config) -> bool {
    let Some(state) = read_daemon_state(cfg) else { return false };
    if !pid_alive(state.pid) {
        cleanup_daemon_state(cfg);
        return false;
    }
    // PID alive: verify it is really our daemon (PID reuse) with a /list ping.
    if state.http_port != 0 {
        let r = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{}/list", state.http_port))
            .header("Content-Type", "application/json")
            .body("{}")
            .timeout(Duration::from_secs(2))
            .send()
            .await;
        match r {
            Ok(resp) if resp.status().is_success() => return true,
            Ok(_) => {}
            Err(_) => {
                cleanup_daemon_state(cfg);
                return false;
            }
        }
    }
    true
}

/// `isDaemonRunningCurrentlyInstalledHappyVersion`: the running daemon recorded our version.
pub async fn is_daemon_running_current_version(cfg: &Config) -> bool {
    if !check_if_daemon_running_and_cleanup_stale_state(cfg).await {
        return false;
    }
    read_daemon_state(cfg).is_some_and(|s| s.started_with_cli_version == cfg.cli_version)
}

async fn wait_for_process_death(pid: u32, timeout: Duration) -> bool {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if !pid_alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

/// `stopDaemon`: HTTP `/stop`, wait up to 2s, else SIGKILL.
pub async fn stop_daemon(cfg: &Config) {
    let Some(state) = read_daemon_state(cfg) else { return };
    crate::dlog!("Stopping daemon with PID {}", state.pid);
    // `stopDaemonHttp` never throws (errors come back as `{error}`), so TS always waits.
    let _ = happy_client::daemon_control::daemon_post(cfg, "/stop", &serde_json::json!({})).await;
    if wait_for_process_death(state.pid, Duration::from_secs(2)).await {
        crate::dlog!("Daemon stopped gracefully via HTTP");
        return;
    }
    kill(state.pid, libc::SIGKILL);
    crate::dlog!("Force killed daemon");
}

/// `ensureDaemonRunning`: start `daemon start-sync` detached when no daemon with our version
/// runs, then wait up to 5s for it to answer.
pub async fn ensure_daemon_running(cfg: &Config, exe: &std::path::Path) -> bool {
    if is_daemon_running_current_version(cfg).await {
        return true;
    }
    if crate::run::spawn_detached(exe, &["daemon".into(), "start-sync".into()], None, &crate::env::sanitize(&crate::env::process_env())).is_err() {
        return false;
    }
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end {
        if check_if_daemon_running_and_cleanup_stale_state(cfg).await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use happy_client::persistence::{write_daemon_state, DaemonLocalState};

    #[tokio::test]
    async fn stale_state_is_cleaned() {
        let d = tempfile::tempdir().unwrap();
        let cfg = Config::new(d.path(), "http://x", "1.2.6");
        assert!(!check_if_daemon_running_and_cleanup_stale_state(&cfg).await);
        // Dead PID: state + lock removed.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        write_daemon_state(&cfg, &DaemonLocalState { pid: dead, http_port: 1, start_time: "x".into(), started_with_cli_version: "1.2.6".into(), last_heartbeat: None, daemon_log_path: None }).unwrap();
        std::fs::write(cfg.daemon_lock_file(), dead.to_string()).unwrap();
        assert!(!check_if_daemon_running_and_cleanup_stale_state(&cfg).await);
        assert!(!cfg.daemon_state_file().exists() && !cfg.daemon_lock_file().exists());
        // Live PID (ours) but nothing listening on the port: stale too.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        write_daemon_state(&cfg, &DaemonLocalState { pid: std::process::id(), http_port: port, start_time: "x".into(), started_with_cli_version: "1.2.6".into(), last_heartbeat: None, daemon_log_path: None }).unwrap();
        assert!(!is_daemon_running_current_version(&cfg).await);
        assert!(!cfg.daemon_state_file().exists());
        assert!(pid_alive(std::process::id()) && !pid_alive(dead) && !pid_alive(0));
    }
}
