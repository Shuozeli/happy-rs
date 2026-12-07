//! `configuration.ts`: home dir, server/webapp URLs, file locations.

use std::path::{Path, PathBuf};

pub const DEFAULT_SERVER_URL: &str = "https://api.cluster-fluster.com";
pub const DEFAULT_WEBAPP_URL: &str = "https://app.happy.engineering";

#[derive(Debug, Clone)]
pub struct Config {
    pub home_dir: PathBuf,
    pub server_url: String,
    pub webapp_url: String,
    /// Reported as `<client>/<version>` in `X-Happy-Client` and metadata.
    pub cli_version: String,
    pub is_experimental: bool,
    pub disable_caffeinate: bool,
}

impl Config {
    /// Resolve like TS: `HAPPY_HOME_DIR` (leading `~` expanded) else `~/.happy`; server URL from
    /// `HAPPY_SERVER_URL` > settings `serverUrl` > default; same for the webapp URL. Creates the
    /// home and logs directories.
    pub fn from_env(cli_version: &str) -> Self {
        let home = home_dir();
        let home_dir = match std::env::var("HAPPY_HOME_DIR") {
            Ok(v) if !v.is_empty() => PathBuf::from(expand_tilde(&v, &home)),
            _ => home.join(".happy"),
        };
        let settings = home_dir.join("settings.json");
        let from_settings = |key: &str| -> Option<String> {
            let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&settings).ok()?).ok()?;
            v.get(key)?.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
        };
        let env_flag = |k: &str| std::env::var(k).is_ok_and(|v| ["true", "1", "yes"].contains(&v.to_lowercase().as_str()));
        let cfg = Self {
            server_url: std::env::var("HAPPY_SERVER_URL").ok().filter(|s| !s.is_empty()).or_else(|| from_settings("serverUrl")).unwrap_or_else(|| DEFAULT_SERVER_URL.into()),
            webapp_url: std::env::var("HAPPY_WEBAPP_URL").ok().filter(|s| !s.is_empty()).or_else(|| from_settings("webappUrl")).unwrap_or_else(|| DEFAULT_WEBAPP_URL.into()),
            home_dir,
            cli_version: cli_version.to_owned(),
            is_experimental: env_flag("HAPPY_EXPERIMENTAL"),
            disable_caffeinate: env_flag("HAPPY_DISABLE_CAFFEINATE"),
        };
        let _ = std::fs::create_dir_all(cfg.logs_dir());
        cfg
    }

    /// For tests / embedding: explicit home and server.
    pub fn new(home_dir: impl Into<PathBuf>, server_url: impl Into<String>, cli_version: &str) -> Self {
        Self {
            home_dir: home_dir.into(),
            server_url: server_url.into(),
            webapp_url: DEFAULT_WEBAPP_URL.into(),
            cli_version: cli_version.into(),
            is_experimental: false,
            disable_caffeinate: false,
        }
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.home_dir.join("logs")
    }
    pub fn settings_file(&self) -> PathBuf {
        self.home_dir.join("settings.json")
    }
    pub fn private_key_file(&self) -> PathBuf {
        self.home_dir.join("access.key")
    }
    pub fn daemon_state_file(&self) -> PathBuf {
        self.home_dir.join("daemon.state.json")
    }
    pub fn daemon_lock_file(&self) -> PathBuf {
        self.home_dir.join("daemon.state.json.lock")
    }
    pub fn sessions_file(&self) -> PathBuf {
        self.home_dir.join("sessions.json")
    }

    /// `X-Happy-Client` value for a client kind (`cli-coding-session`, `cli-daemon`, `cli`).
    pub fn client_header(&self, kind: &str) -> String {
        format!("{kind}/{}", self.cli_version)
    }
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

fn expand_tilde(p: &str, home: &Path) -> String {
    match p.strip_prefix('~') {
        Some(rest) => format!("{}{rest}", home.display()),
        None => p.to_owned(),
    }
}

/// `os.hostname()`.
pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_owned())
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::process::Command::new("hostname").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned()))
        .unwrap_or_else(|| "localhost".into())
}

/// `os.platform()`.
pub fn platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

/// `command -v <cmd>`.
pub fn command_exists(cmd: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(cmd).is_file()))
}

/// `detectCLIAvailability()`.
pub fn detect_cli_availability() -> happy_protocol::state::CliAvailability {
    let home = home_dir();
    happy_protocol::state::CliAvailability {
        claude: command_exists("claude"),
        codex: command_exists("codex"),
        gemini: command_exists("gemini"),
        openclaw: command_exists("openclaw") || home.join(".openclaw/openclaw.json").exists() || std::env::var_os("OPENCLAW_GATEWAY_URL").is_some(),
        agy: Some(command_exists("agy")),
        detected_at: happy_protocol::session::now_ms(),
        extra: Default::default(),
    }
}
