//! `modules/common/registerCommonHandlers.ts` + `pathSecurity.ts`: file, shell and search RPCs
//! the app uses (bash, readFile, writeFile, listDirectory, getDirectoryTree, ripgrep, difftastic).

use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, UNIX_EPOCH};

use base64::Engine;
use happy_client::rpc::RpcRegistry;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

const EXEC_MAX_BUFFER: usize = 1024 * 1024;

/// `path.resolve(base, target)` (lexical, no symlink resolution).
pub fn resolve(base: &Path, target: &str) -> PathBuf {
    let joined = if Path::new(target).is_absolute() { PathBuf::from(target) } else { base.join(target) };
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

/// `validatePath`: inside the working directory (or equal to it).
pub fn validate_path(target: &str, working_dir: Option<&Path>) -> Result<PathBuf, String> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let Some(wd) = working_dir else { return Ok(resolve(&cwd, target)) };
    let resolved = resolve(&cwd, &resolve(wd, target).display().to_string());
    let root = resolve(&cwd, &wd.display().to_string());
    // Component-wise prefix == TS `startsWith(root + sep) || === root`.
    if resolved.starts_with(&root) {
        return Ok(resolved);
    }
    Err(format!("Access denied: Path '{target}' is outside the working directory"))
}

fn ms(t: std::io::Result<std::time::SystemTime>) -> Option<u64> {
    t.ok()?.duration_since(UNIX_EPOCH).ok().map(|d| d.as_millis() as u64)
}

/// Approximation of JS `localeCompare` for file names: case-insensitive, then by code points.
fn locale_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| b.cmp(a))
}

fn sort_entries(v: &mut [Value]) {
    v.sort_by(|a, b| {
        let (ad, bd) = (a["type"] == "directory", b["type"] == "directory");
        bd.cmp(&ad).then_with(|| locale_cmp(a["name"].as_str().unwrap_or(""), b["name"].as_str().unwrap_or("")))
    });
}

/// Run a command, capturing output with the exec `maxBuffer` limit and a timeout.
async fn run_capture(mut cmd: tokio::process::Command, timeout: Option<Duration>) -> Result<(Option<i32>, String, String, bool), String> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let read = async move {
        let (mut a, mut b) = (Vec::new(), Vec::new());
        let _ = tokio::join!(so.read_to_end(&mut a), se.read_to_end(&mut b));
        (a, b)
    };
    let fut = async {
        let (a, b) = read.await;
        let status = child.wait().await.ok();
        (status.and_then(|s| s.code()), a, b)
    };
    let (code, out, err, timed_out) = match timeout {
        Some(t) => match tokio::time::timeout(t, fut).await {
            Ok((c, a, b)) => (c, a, b, false),
            Err(_) => (None, vec![], vec![], true),
        },
        None => {
            let (c, a, b) = fut.await;
            (c, a, b, false)
        }
    };
    Ok((code, String::from_utf8_lossy(&out).into_owned(), String::from_utf8_lossy(&err).into_owned(), timed_out))
}

/// Locate a bundled tool (`<happyToolsDir>/<name>`), falling back to PATH.
pub fn tool_path(tools_dir: Option<&Path>, name: &str) -> PathBuf {
    if let Some(d) = tools_dir {
        let p = d.join(name);
        if p.exists() {
            return p;
        }
    }
    PathBuf::from(name)
}

/// Register the common handlers. `working_dir = None` disables path confinement (machine scope).
pub fn register(rpc: &RpcRegistry, working_dir: Option<PathBuf>, tools_dir: Option<PathBuf>) {
    let wd = working_dir.clone();
    rpc.register("bash", move |p| {
        let wd = wd.clone();
        async move {
            let command = p["command"].as_str().unwrap_or_default().to_owned();
            let mut cwd = p["cwd"].as_str().map(str::to_owned);
            if let Some(c) = cwd.clone().filter(|c| c != "/") {
                match validate_path(&c, wd.as_deref()) {
                    Ok(r) => cwd = Some(r.display().to_string()),
                    Err(e) => return Ok(json!({"success": false, "error": e})),
                }
            }
            let timeout = Duration::from_millis(p["timeout"].as_u64().filter(|t| *t > 0).unwrap_or(30_000));
            let mut cmd = tokio::process::Command::new("/bin/sh");
            cmd.arg("-c").arg(&command);
            if let Some(c) = cwd.filter(|c| c != "/") {
                cmd.current_dir(c);
            }
            Ok(match run_capture(cmd, Some(timeout)).await {
                Err(e) => json!({"success": false, "stdout": "", "stderr": e, "exitCode": 1, "error": e}),
                Ok((_, out, err, true)) => json!({"success": false, "stdout": out, "stderr": err, "exitCode": -1, "error": "Command timed out"}),
                Ok((_, out, _, false)) if out.len() > EXEC_MAX_BUFFER => {
                    json!({"success": false, "stdout": "", "stderr": "stdout maxBuffer length exceeded", "exitCode": 1, "error": "stdout maxBuffer length exceeded"})
                }
                Ok((Some(0), out, err, false)) => json!({"success": true, "stdout": out, "stderr": err, "exitCode": 0}),
                Ok((code, out, err, false)) => {
                    let msg = format!("Command failed: {command}\n{err}");
                    json!({"success": false, "stdout": out, "stderr": if err.is_empty() { msg.clone() } else { err }, "exitCode": code.unwrap_or(1), "error": msg})
                }
            })
        }
    });

    let wd = working_dir.clone();
    rpc.register("readFile", move |p| {
        let wd = wd.clone();
        async move {
            let path = match validate_path(p["path"].as_str().unwrap_or_default(), wd.as_deref()) {
                Ok(p) => p,
                Err(e) => return Ok(json!({"success": false, "error": e})),
            };
            Ok(match tokio::fs::read(&path).await {
                Ok(b) => json!({"success": true, "content": base64::engine::general_purpose::STANDARD.encode(b)}),
                Err(e) => json!({"success": false, "error": e.to_string()}),
            })
        }
    });

    let wd = working_dir.clone();
    rpc.register("writeFile", move |p| {
        let wd = wd.clone();
        async move {
            let path = match validate_path(p["path"].as_str().unwrap_or_default(), wd.as_deref()) {
                Ok(p) => p,
                Err(e) => return Ok(json!({"success": false, "error": e})),
            };
            match p["expectedHash"].as_str() {
                Some(expected) => match tokio::fs::read(&path).await {
                    Ok(existing) => {
                        let actual = hex(&Sha256::digest(&existing));
                        if actual != expected {
                            return Ok(json!({"success": false, "error": format!("File hash mismatch. Expected: {expected}, Actual: {actual}")}));
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(json!({"success": false, "error": "File does not exist but hash was provided"})),
                    Err(e) => return Ok(json!({"success": false, "error": e.to_string()})),
                },
                None => {
                    if tokio::fs::metadata(&path).await.is_ok() {
                        return Ok(json!({"success": false, "error": "File already exists but was expected to be new"}));
                    }
                }
            }
            let bytes = base64::engine::general_purpose::STANDARD.decode(p["content"].as_str().unwrap_or_default()).unwrap_or_default();
            Ok(match tokio::fs::write(&path, &bytes).await {
                Ok(()) => json!({"success": true, "hash": hex(&Sha256::digest(&bytes))}),
                Err(e) => json!({"success": false, "error": e.to_string()}),
            })
        }
    });

    let wd = working_dir.clone();
    rpc.register("listDirectory", move |p| {
        let wd = wd.clone();
        async move {
            let dir = match validate_path(p["path"].as_str().unwrap_or_default(), wd.as_deref()) {
                Ok(p) => p,
                Err(e) => return Ok(json!({"success": false, "error": e})),
            };
            let mut rd = match tokio::fs::read_dir(&dir).await {
                Ok(r) => r,
                Err(e) => return Ok(json!({"success": false, "error": e.to_string()})),
            };
            let mut entries = Vec::new();
            while let Ok(Some(e)) = rd.next_entry().await {
                let ft = e.file_type().await.ok();
                let ty = match ft {
                    Some(t) if t.is_dir() => "directory",
                    Some(t) if t.is_file() => "file",
                    _ => "other",
                };
                let mut o = json!({"name": e.file_name().to_string_lossy(), "type": ty});
                if let Ok(m) = tokio::fs::metadata(e.path()).await {
                    o["size"] = json!(m.len());
                    if let Some(t) = ms(m.modified()) {
                        o["modified"] = json!(t);
                    }
                }
                entries.push(o);
            }
            sort_entries(&mut entries);
            Ok(json!({"success": true, "entries": entries}))
        }
    });

    let wd = working_dir.clone();
    rpc.register("getDirectoryTree", move |p| {
        let wd = wd.clone();
        async move {
            let root = match validate_path(p["path"].as_str().unwrap_or_default(), wd.as_deref()) {
                Ok(p) => p,
                Err(e) => return Ok(json!({"success": false, "error": e})),
            };
            let max_depth = p["maxDepth"].as_i64().unwrap_or(0);
            if max_depth < 0 {
                return Ok(json!({"success": false, "error": "maxDepth must be non-negative"}));
            }
            let name = if root == Path::new("/") { "/".to_owned() } else { root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| root.display().to_string()) };
            Ok(match tokio::task::spawn_blocking(move || build_tree(&root, &name, 0, max_depth)).await.ok().flatten() {
                Some(tree) => json!({"success": true, "tree": tree}),
                None => json!({"success": false, "error": "Failed to access the specified path"}),
            })
        }
    });

    for (method, bin) in [("ripgrep", "rg"), ("difftastic", "difft")] {
        let (wd, td) = (working_dir.clone(), tools_dir.clone());
        rpc.register(method, move |p| {
            let (wd, td) = (wd.clone(), td.clone());
            async move {
                let mut cwd = None;
                if let Some(c) = p["cwd"].as_str() {
                    match validate_path(c, wd.as_deref()) {
                        Ok(r) => cwd = Some(r),
                        Err(e) => return Ok(json!({"success": false, "error": e})),
                    }
                }
                let args: Vec<String> = p["args"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect()).unwrap_or_default();
                let mut cmd = tokio::process::Command::new(tool_path(td.as_deref(), bin));
                cmd.args(&args);
                if let Some(c) = cwd {
                    cmd.current_dir(c);
                }
                Ok(match run_capture(cmd, None).await {
                    Ok((code, out, err, _)) => json!({"success": true, "exitCode": code.unwrap_or(0), "stdout": out, "stderr": err}),
                    Err(e) => json!({"success": false, "error": e}),
                })
            }
        });
    }
}

fn build_tree(path: &Path, name: &str, depth: i64, max_depth: i64) -> Option<Value> {
    let m = std::fs::metadata(path).ok()?;
    let mut node = json!({
        "name": name,
        "path": path.display().to_string(),
        "type": if m.is_dir() { "directory" } else { "file" },
        "size": m.len(),
    });
    if let Some(t) = ms(m.modified()) {
        node["modified"] = json!(t);
    }
    if m.is_dir() && depth < max_depth {
        let mut children = Vec::new();
        for e in std::fs::read_dir(path).ok()?.flatten() {
            if e.file_type().map(|t| t.is_symlink()).unwrap_or(false) {
                continue;
            }
            if let Some(c) = build_tree(&e.path(), &e.file_name().to_string_lossy(), depth + 1, max_depth) {
                children.push(c);
            }
        }
        sort_entries(&mut children);
        node["children"] = Value::Array(children);
    }
    Some(node)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}
