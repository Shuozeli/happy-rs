//! `sandbox/config.ts` + `sandbox/manager.ts`: Happy's sandbox settings -> Anthropic Sandbox
//! Runtime config, and command wrapping through the runtime's own CLI (`srt`), so isolation is
//! exactly the upstream implementation (bwrap / sandbox-exec, network proxy).

use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::rpc_common::resolve;

/// `SandboxConfigSchema` with its zod defaults.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SandboxConfig {
    pub enabled: bool,
    pub workspace_root: Option<String>,
    pub session_isolation: String,
    pub custom_write_paths: Vec<String>,
    pub deny_read_paths: Vec<String>,
    pub extra_write_paths: Vec<String>,
    pub deny_write_paths: Vec<String>,
    pub network_mode: String,
    pub allowed_domains: Vec<String>,
    pub denied_domains: Vec<String>,
    pub allow_local_binding: bool,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            workspace_root: None,
            session_isolation: "workspace".into(),
            custom_write_paths: vec![],
            deny_read_paths: vec!["~/.ssh".into(), "~/.aws".into(), "~/.gnupg".into()],
            extra_write_paths: vec!["/tmp".into()],
            deny_write_paths: vec![".env".into()],
            network_mode: "allowed".into(),
            allowed_domains: vec![],
            denied_domains: vec![],
            allow_local_binding: true,
        }
    }
}

fn home() -> String {
    std::env::var("HOME").unwrap_or_else(|_| "/".into())
}

/// `expandPath`: `~` / `~/...` -> home; relative -> under the session path.
fn expand(p: &str, session: &Path) -> String {
    let e = if p == "~" { home() } else if let Some(rest) = p.strip_prefix("~/") { format!("{}/{rest}", home()) } else { p.to_owned() };
    if Path::new(&e).is_absolute() {
        e
    } else {
        resolve(session, &e).display().to_string()
    }
}

fn uniq(v: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for x in v {
        if !out.contains(&x) {
            out.push(x);
        }
    }
    out
}

/// `buildSandboxRuntimeConfig(config, sessionPath)`.
pub fn build_runtime_config(c: &SandboxConfig, session: &Path) -> Value {
    let session_abs = resolve(&std::env::current_dir().unwrap_or_default(), &session.display().to_string()).display().to_string();
    let rp = |v: &[String]| v.iter().map(|p| expand(p, session)).collect::<Vec<_>>();
    let extra = rp(&c.extra_write_paths);
    let shared = vec![
        expand(&std::env::var("CODEX_HOME").unwrap_or_else(|_| "~/.codex".into()), session),
        expand(&std::env::var("CLAUDE_CONFIG_DIR").unwrap_or_else(|_| "~/.claude".into()), session),
    ];
    let allow_write = match c.session_isolation.as_str() {
        "strict" => uniq([vec![session_abs.clone()], extra, shared].concat()),
        "custom" => uniq([rp(&c.custom_write_paths), extra, shared].concat()),
        _ => {
            let root = c.workspace_root.as_deref().map(|w| expand(w, session)).unwrap_or_else(|| session_abs.clone());
            uniq([vec![root, session_abs.clone()], extra, shared].concat())
        }
    };
    let mut network = json!({"deniedDomains": [], "allowLocalBinding": c.allow_local_binding, "allowUnixSockets": []});
    match c.network_mode.as_str() {
        "blocked" => network["allowedDomains"] = json!([]),
        "custom" => {
            network["allowedDomains"] = json!(c.allowed_domains);
            network["deniedDomains"] = json!(c.denied_domains);
        }
        _ => {} // 'allowed': allowedDomains undefined
    }
    let mut v = json!({
        "allowPty": true,
        "network": network,
        "filesystem": {"denyRead": rp(&c.deny_read_paths), "allowWrite": allow_write, "denyWrite": rp(&c.deny_write_paths)},
    });
    if c.network_mode == "allowed" {
        v["enableWeakerNetworkIsolation"] = json!(true);
    }
    v
}

/// `@anthropic-ai/sandbox-runtime` package dir: `HAPPY_SANDBOX_RUNTIME_DIR` or
/// `<libDir>/node_modules/@anthropic-ai/sandbox-runtime`.
pub fn find_runtime(lib_dir: Option<&Path>) -> Option<PathBuf> {
    std::env::var_os("HAPPY_SANDBOX_RUNTIME_DIR")
        .map(PathBuf::from)
        .or_else(|| lib_dir.map(|d| d.join("node_modules/@anthropic-ai/sandbox-runtime")))
        .filter(|p| p.join("package.json").exists())
}

/// Long-lived shim: SandboxManager.initialize(config) in this process (its proxies must outlive
/// the sandboxed command, as in TS), then one JSON line per wrap request.
const SHIM: &str = r#"
const [pkg, cfgPath] = process.argv.slice(2);
const { SandboxManager } = await import(pkg + '/dist/index.js');
const fs = await import('node:fs');
const readline = await import('node:readline');
try {
  await SandboxManager.initialize(JSON.parse(fs.readFileSync(cfgPath, 'utf8')));
  process.stdout.write(JSON.stringify({ ready: true }) + '\n');
} catch (e) {
  process.stdout.write(JSON.stringify({ error: String(e && e.message || e) }) + '\n');
  process.exit(1);
}
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', async (cmd) => {
  try { process.stdout.write(JSON.stringify({ wrapped: await SandboxManager.wrapWithSandbox(cmd) }) + '\n'); }
  catch (e) { process.stdout.write(JSON.stringify({ error: String(e && e.message || e) }) + '\n'); }
});
rl.on('close', async () => { try { await SandboxManager.reset(); } catch {} process.exit(0); });
"#;

/// An initialized sandbox (`initializeSandbox`); dropping it resets the runtime.
pub struct Sandbox {
    child: std::sync::Mutex<std::process::Child>,
    out: std::sync::Mutex<std::io::BufReader<std::process::ChildStdout>>,
    _files: (tempfile_lite::TempFile, tempfile_lite::TempFile),
}

impl Sandbox {
    /// `Err(reason)` mirrors TS "Failed to initialize sandbox; continuing without sandbox."
    pub fn initialize(c: &SandboxConfig, session: &Path, lib_dir: Option<&Path>, node: Option<&Path>) -> Result<Self, String> {
        use std::io::BufRead;
        let pkg = find_runtime(lib_dir).ok_or("sandbox runtime (@anthropic-ai/sandbox-runtime) not found")?;
        let cfg = tempfile_lite::TempFile::write(&build_runtime_config(c, session).to_string()).map_err(|e| e.to_string())?;
        let shim = tempfile_lite::TempFile::write_ext(SHIM, "mjs").map_err(|e| e.to_string())?;
        let mut child = std::process::Command::new(node.map(Path::to_path_buf).unwrap_or_else(|| "node".into()))
            .arg(&shim.path)
            .arg(pkg.display().to_string())
            .arg(&cfg.path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("node: {e}"))?;
        let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        out.read_line(&mut line).map_err(|e| e.to_string())?;
        let v: Value = serde_json::from_str(&line).map_err(|_| "sandbox shim did not start".to_string())?;
        if let Some(e) = v["error"].as_str() {
            let _ = child.kill();
            return Err(e.to_owned());
        }
        Ok(Self { child: std::sync::Mutex::new(child), out: std::sync::Mutex::new(out), _files: (cfg, shim) })
    }

    /// `wrapCommand(command)`: shell command line running `command` inside the sandbox.
    pub fn wrap_command(&self, command: &str) -> Result<String, String> {
        use std::io::{BufRead, Write};
        let mut child = self.child.lock().unwrap();
        let stdin = child.stdin.as_mut().ok_or("sandbox closed")?;
        writeln!(stdin, "{}", command.replace('\n', " ")).map_err(|e| e.to_string())?;
        let mut line = String::new();
        self.out.lock().unwrap().read_line(&mut line).map_err(|e| e.to_string())?;
        let v: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
        v["wrapped"].as_str().map(str::to_owned).ok_or_else(|| v["error"].as_str().unwrap_or("wrap failed").to_owned())
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let mut c = self.child.lock().unwrap();
        drop(c.stdin.take()); // shim resets the runtime and exits
        let _ = c.wait();
    }
}

/// `quoteShellArg`.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

mod tempfile_lite {
    pub struct TempFile {
        pub path: std::path::PathBuf,
    }
    impl TempFile {
        pub fn write(content: &str) -> std::io::Result<Self> {
            Self::write_ext(content, "json")
        }
        pub fn write_ext(content: &str, ext: &str) -> std::io::Result<Self> {
            let path = std::env::temp_dir().join(format!("happy-rs-sandbox-{}-{}.{ext}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
            std::fs::write(&path, content)?;
            Ok(Self { path })
        }
    }
    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}
