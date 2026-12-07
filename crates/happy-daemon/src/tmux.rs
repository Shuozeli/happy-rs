//! The slice of `utils/tmux.ts` the daemon uses: spawn a session command in a new tmux window
//! and learn its pane PID.

use crate::env::Env;

pub async fn is_available() -> bool {
    tokio::process::Command::new("tmux").arg("-V").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().await.is_ok_and(|s| s.success())
}

async fn tmux(args: &[String]) -> Option<(i32, String, String)> {
    let o = tokio::process::Command::new("tmux").args(args).output().await.ok()?;
    Some((o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned()))
}

pub struct TmuxSpawn {
    /// `session:window`
    pub session_id: String,
    pub pid: u32,
}

/// Valid tmux `-e` names (`/^[A-Z_][A-Z0-9_]*$/i`).
fn valid_env_name(k: &str) -> bool {
    let mut c = k.chars();
    c.next().is_some_and(|f| f.is_ascii_alphabetic() || f == '_') && c.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// `TmuxUtilities.spawnInTmux`: empty session name = first existing session (else `happy`);
/// the session is created if missing; returns the pane PID (`-P -F '#{pane_pid}'`).
pub async fn spawn_in_tmux(command: &str, session_name: &str, window_name: &str, cwd: &str, env: &Env) -> Result<TmuxSpawn, String> {
    let session = if session_name.is_empty() {
        match tmux(&["list-sessions".into(), "-F".into(), "#{session_name}".into()]).await {
            Some((0, out, _)) if !out.trim().is_empty() => out.trim().lines().next().unwrap().to_owned(),
            _ => "happy".to_owned(),
        }
    } else {
        session_name.to_owned()
    };
    if !matches!(tmux(&["has-session".into(), "-t".into(), session.clone()]).await, Some((0, _, _))) {
        tmux(&["new-session".into(), "-d".into(), "-s".into(), session.clone()]).await.ok_or("tmux not available")?;
    }
    let mut args: Vec<String> = vec!["new-window".into(), "-t".into(), format!("{session}:"), "-n".into(), window_name.into(), "-c".into(), cwd.into()];
    for (k, v) in env {
        if valid_env_name(k) {
            args.push("-e".into());
            args.push(format!("{k}={v}"));
        }
    }
    args.extend(["-P".into(), "-F".into(), "#{pane_pid}".into(), command.into()]);
    let (code, out, err) = tmux(&args).await.ok_or("tmux not available")?;
    if code != 0 {
        return Err(format!("Failed to create tmux window: {err}"));
    }
    let pid = out.trim().parse().map_err(|_| format!("Failed to extract PID from tmux output: {out}"))?;
    Ok(TmuxSpawn { session_id: format!("{session}:{window_name}"), pid })
}

#[cfg(test)]
mod tests {
    #[test]
    fn env_names() {
        assert!(super::valid_env_name("ANTHROPIC_AUTH_TOKEN") && super::valid_env_name("_x1"));
        assert!(!super::valid_env_name("1A") && !super::valid_env_name("A-B") && !super::valid_env_name(""));
    }
}
