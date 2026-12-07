//! `daemon/install.ts` / `uninstall.ts` (+ `daemon/mac/*`): run the daemon under the OS
//! service manager. Linux (new): a systemd *user* unit, no root needed. macOS: the TS
//! LaunchDaemon plist (root, `/Library/LaunchDaemons/com.happy-cli.daemon.plist`).
//!
//! Rendering and file placement are separate from invoking `systemctl`/`launchctl` so they
//! can be exercised against a temp directory.

use std::path::{Path, PathBuf};

pub const SYSTEMD_UNIT_NAME: &str = "happy-rs-daemon.service";
pub const PLIST_LABEL: &str = "com.happy-cli.daemon";
pub const PLIST_FILE: &str = "/Library/LaunchDaemons/com.happy-cli.daemon.plist";

/// Environment carried into the service (the service manager starts with a bare one).
pub fn service_env() -> Vec<(String, String)> {
    ["HAPPY_HOME_DIR", "HAPPY_SERVER_URL", "HAPPY_WEBAPP_URL", "HAPPY_VARIANT", "HAPPY_DAEMON_SESSION_COMMAND", "PATH"]
        .iter()
        .filter_map(|k| Some((k.to_string(), std::env::var(k).ok().filter(|v| !v.is_empty())?)))
        .collect()
}

fn systemd_quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%"))
}

/// The unit file. `KillMode=process`: stopping the service stops the daemon only; sessions it
/// spawned keep running (`happy daemon stop` semantics).
pub fn render_systemd_unit(exe: &Path, env: &[(String, String)]) -> String {
    let mut s = String::from("[Unit]\nDescription=Happy daemon (happy-rs)\nAfter=network-online.target\nWants=network-online.target\n\n[Service]\nType=simple\n");
    s += &format!("ExecStart={} daemon start-sync\n", systemd_quote(&exe.display().to_string()));
    s += "Restart=on-failure\nRestartSec=5\nKillMode=process\n";
    for (k, v) in env {
        s += &format!("Environment={}\n", systemd_quote(&format!("{k}={v}")));
    }
    s += "\n[Install]\nWantedBy=default.target\n";
    s
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The TS plist, but starting `<exe> daemon start-sync` (TS passes a stale `happy-daemon` arg).
pub fn render_launchd_plist(exe: &Path, home: &Path) -> String {
    let (exe, home) = (xml_escape(&exe.display().to_string()), xml_escape(&home.display().to_string()));
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{PLIST_LABEL}</string>

    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>daemon</string>
        <string>start-sync</string>
    </array>

    <key>EnvironmentVariables</key>
    <dict>
        <key>HAPPY_DAEMON_MODE</key>
        <string>true</string>
    </dict>

    <key>RunAtLoad</key>
    <true/>

    <key>KeepAlive</key>
    <true/>

    <key>StandardErrorPath</key>
    <string>{home}/.happy/daemon.err</string>

    <key>StandardOutPath</key>
    <string>{home}/.happy/daemon.log</string>

    <key>WorkingDirectory</key>
    <string>/tmp</string>
</dict>
</plist>
"#
    )
}

/// `$XDG_CONFIG_HOME/systemd/user` (default `~/.config/systemd/user`).
pub fn default_systemd_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| happy_client::config::home_dir().join(".config")).join("systemd").join("user")
}

/// Where to install and whether to drive the service manager.
#[derive(Debug, Clone)]
pub struct InstallTarget {
    pub dir: PathBuf,
    pub manage_service: bool,
}

fn run(cmd: &str, args: &[&str]) -> Result<(), String> {
    let st = std::process::Command::new(cmd).args(args).status().map_err(|e| format!("{cmd}: {e}"))?;
    if st.success() {
        Ok(())
    } else {
        Err(format!("{cmd} {} failed ({st})", args.join(" ")))
    }
}

/// Install the systemd user unit; returns its path.
pub fn install_systemd(exe: &Path, target: &InstallTarget) -> Result<PathBuf, String> {
    std::fs::create_dir_all(&target.dir).map_err(|e| e.to_string())?;
    let path = target.dir.join(SYSTEMD_UNIT_NAME);
    if path.exists() && target.manage_service {
        let _ = run("systemctl", &["--user", "stop", SYSTEMD_UNIT_NAME]);
    }
    std::fs::write(&path, render_systemd_unit(exe, &service_env())).map_err(|e| e.to_string())?;
    if target.manage_service {
        run("systemctl", &["--user", "daemon-reload"])?;
        run("systemctl", &["--user", "enable", "--now", SYSTEMD_UNIT_NAME])?;
    }
    Ok(path)
}

/// Remove the systemd user unit; `Ok(false)` when nothing was installed.
pub fn uninstall_systemd(target: &InstallTarget) -> Result<bool, String> {
    let path = target.dir.join(SYSTEMD_UNIT_NAME);
    if !path.exists() {
        return Ok(false);
    }
    if target.manage_service {
        let _ = run("systemctl", &["--user", "disable", "--now", SYSTEMD_UNIT_NAME]);
    }
    std::fs::remove_file(&path).map_err(|e| e.to_string())?;
    if target.manage_service {
        let _ = run("systemctl", &["--user", "daemon-reload"]);
    }
    Ok(true)
}

fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

/// `happy daemon install`.
pub fn install(exe: &Path) -> Result<String, String> {
    match happy_client::config::platform() {
        "linux" => install_systemd(exe, &InstallTarget { dir: default_systemd_dir(), manage_service: true }).map(|p| format!("Installed and started {} ({})", SYSTEMD_UNIT_NAME, p.display())),
        "darwin" => {
            if !is_root() {
                return Err("Daemon installation requires sudo privileges. Please run with sudo.".into());
            }
            if Path::new(PLIST_FILE).exists() {
                let _ = run("launchctl", &["unload", PLIST_FILE]);
            }
            std::fs::write(PLIST_FILE, render_launchd_plist(exe, &happy_client::config::home_dir())).map_err(|e| e.to_string())?;
            run("launchctl", &["load", PLIST_FILE])?;
            Ok(format!("Daemon installed and started successfully ({PLIST_FILE})"))
        }
        _ => Err("Daemon installation is currently only supported on macOS and Linux".into()),
    }
}

/// `happy daemon uninstall`.
pub fn uninstall() -> Result<String, String> {
    match happy_client::config::platform() {
        "linux" => Ok(if uninstall_systemd(&InstallTarget { dir: default_systemd_dir(), manage_service: true })? { "Daemon uninstalled successfully" } else { "Daemon unit not found. Nothing to uninstall." }.into()),
        "darwin" => {
            if !is_root() {
                return Err("Daemon uninstallation requires sudo privileges. Please run with sudo.".into());
            }
            if !Path::new(PLIST_FILE).exists() {
                return Ok("Daemon plist not found. Nothing to uninstall.".into());
            }
            let _ = run("launchctl", &["unload", PLIST_FILE]);
            std::fs::remove_file(PLIST_FILE).map_err(|e| e.to_string())?;
            Ok("Daemon uninstalled successfully".into())
        }
        _ => Err("Daemon uninstallation is currently only supported on macOS and Linux".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn systemd_unit_roundtrip_in_temp_dir() {
        let d = tempfile::tempdir().unwrap();
        let t = InstallTarget { dir: d.path().join("systemd/user"), manage_service: false };
        assert!(!uninstall_systemd(&t).unwrap());
        let p = install_systemd(Path::new("/opt/my bin/happy-rs"), &t).unwrap();
        let unit = std::fs::read_to_string(&p).unwrap();
        assert!(unit.contains("ExecStart=\"/opt/my bin/happy-rs\" daemon start-sync\n"));
        assert!(unit.contains("KillMode=process") && unit.contains("WantedBy=default.target"));
        assert!(uninstall_systemd(&t).unwrap());
        assert!(!p.exists());
    }

    #[test]
    fn unit_env_and_plist() {
        let u = render_systemd_unit(Path::new("/x"), &[("HAPPY_HOME_DIR".into(), "/h/100%\"q".into())]);
        assert!(u.contains("Environment=\"HAPPY_HOME_DIR=/h/100%%\\\"q\"\n"), "{u}");
        let pl = render_launchd_plist(Path::new("/usr/local/bin/happy-rs"), Path::new("/Users/a&b"));
        assert!(pl.contains("<string>/usr/local/bin/happy-rs</string>\n        <string>daemon</string>\n        <string>start-sync</string>"));
        assert!(pl.contains("<string>com.happy-cli.daemon</string>") && pl.contains("/Users/a&amp;b/.happy/daemon.log"));
    }
}
