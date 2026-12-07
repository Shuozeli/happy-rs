//! Sandbox config builder vs the real TS `buildSandboxRuntimeConfig` (runs tsx; skipped if absent).
use agent_runtime::sandbox::*;
use serde_json::Value;

#[test]
fn matches_ts_config_builder() {
    let root = std::path::PathBuf::from(std::env::var("HOME").unwrap()).join("projects/happy");
    let tsx = root.join("node_modules/.bin/tsx");
    if !tsx.exists() {
        return;
    }
    let node = std::path::PathBuf::from(std::env::var("HOME").unwrap()).join(".nvm/versions/node/v24.12.0/bin");
    let out = std::process::Command::new(&tsx)
        .env("PATH", format!("{}:{}", node.display(), std::env::var("PATH").unwrap_or_default()))
        .env_remove("CODEX_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/sandbox/gen.mts"))
        .arg(&root)
        .current_dir(root.join("packages/happy-cli"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let cases: Vec<Value> = serde_json::from_slice(out.stdout.split(|b| *b == b'\n').find(|l| l.starts_with(b"[")).unwrap()).unwrap();
    for c in cases {
        let cfg: SandboxConfig = serde_json::from_value(c["input"].clone()).unwrap();
        let ours = build_runtime_config(&cfg, std::path::Path::new("/work/proj"));
        assert_eq!(ours, c["output"], "input {}", c["input"]);
    }
}

#[test]
fn library_shim_initializes_or_reports_like_ts() {
    assert_eq!(shell_quote("it's"), "'it'\\''s'");
    let lib = std::path::PathBuf::from(std::env::var("HOME").unwrap()).join("projects/happy");
    let node = std::path::PathBuf::from(std::env::var("HOME").unwrap()).join(".nvm/versions/node/v24.12.0/bin/node");
    if !lib.join("node_modules/@anthropic-ai/sandbox-runtime").exists() || !node.exists() {
        return;
    }
    let r = Sandbox::initialize(&SandboxConfig { enabled: true, ..Default::default() }, std::path::Path::new("/tmp"), Some(&lib), Some(&node));
    match r {
        // Real runtime available: the wrapped command is a bwrap/sandbox-exec invocation.
        Ok(sb) => {
            let w = sb.wrap_command("echo hi").unwrap();
            assert!(w.contains("bwrap") || w.contains("sandbox-exec"), "{w}");
        }
        // Missing system deps (e.g. socat): same error TS gets from SandboxManager.initialize.
        Err(e) => assert!(e.contains("not available") || e.contains("not installed"), "{e}"),
    }
}

/// Real enforcement through the sandbox runtime (bwrap + socat). Needs socat on PATH or in
/// HAPPY_TEST_SOCAT_DIR; skipped otherwise.
#[test]
fn sandbox_enforces_fs_and_network() {
    let h = std::path::PathBuf::from(std::env::var("HOME").unwrap());
    let (lib, node) = (h.join("projects/happy"), h.join(".nvm/versions/node/v24.12.0/bin"));
    if !lib.join("node_modules/@anthropic-ai/sandbox-runtime").exists() || !node.exists() {
        return;
    }
    let mut path = format!("{}:{}", node.display(), std::env::var("PATH").unwrap_or_default());
    if let Ok(d) = std::env::var("HAPPY_TEST_SOCAT_DIR") {
        path = format!("{d}:{path}");
    }
    if !std::env::split_paths(&path).any(|d| d.join("socat").is_file()) {
        eprintln!("skipping: socat not available");
        return;
    }
    // Ubuntu's kernel.apparmor_restrict_unprivileged_userns=1 stops bwrap for every caller
    // (TS included); enforcement can only be checked where user namespaces are allowed.
    let probe = std::process::Command::new("bwrap").args(["--ro-bind", "/", "/", "true"]).output();
    if !probe.as_ref().is_ok_and(|o| o.status.success()) {
        eprintln!("skipping: bwrap cannot create user namespaces on this host: {:?}", probe.map(|o| String::from_utf8_lossy(&o.stderr).into_owned()));
        return;
    }
    unsafe { std::env::set_var("PATH", &path) };
    let session = tempfile::Builder::new().prefix("sbx-session").tempdir_in(&h).unwrap();
    let secret = tempfile::Builder::new().prefix("sbx-secret").tempdir_in(&h).unwrap();
    std::fs::write(secret.path().join("key"), "TOPSECRET").unwrap();
    let outside = h.join(format!("sbx-outside-{}", std::process::id()));
    let cfg = SandboxConfig {
        enabled: true,
        session_isolation: "strict".into(),
        deny_read_paths: vec![secret.path().display().to_string()],
        network_mode: std::env::var("HAPPY_TEST_SANDBOX_NET").unwrap_or_else(|_| "blocked".into()),
        ..Default::default()
    };
    let net_blocked = cfg.network_mode == "blocked";
    let sb = Sandbox::initialize(&cfg, session.path(), Some(&lib), Some(&node.join("node"))).expect("sandbox init");
    let script = format!(
        "echo in > {s}/inside && echo W_IN_OK; echo x > {o} 2>/dev/null && echo W_OUT_OK; cat {k} 2>/dev/null; curl -s -m 5 -o /dev/null https://example.com && echo NET_OK; echo DONE",
        s = session.path().display(),
        o = outside.display(),
        k = secret.path().join("key").display()
    );
    let wrapped = sb.wrap_command(&script).unwrap();
    let out = std::process::Command::new("/bin/sh").arg("-c").arg(&wrapped).current_dir(session.path()).output().unwrap();
    let so = String::from_utf8_lossy(&out.stdout);
    let _ = std::fs::remove_file(&outside);
    assert!(so.contains("DONE"), "sandboxed command did not run: {so}\n{}", String::from_utf8_lossy(&out.stderr));
    assert!(so.contains("W_IN_OK"), "write inside session dir must work: {so}");
    assert!(!so.contains("W_OUT_OK"), "write outside allowWrite must fail: {so}");
    assert!(!so.contains("TOPSECRET"), "denyRead must hide the file: {so}");
    if net_blocked {
        assert!(!so.contains("NET_OK"), "network blocked mode must block: {so}");
    }
    // Same command unsandboxed does all of it (proves the checks are meaningful).
    let raw = std::process::Command::new("/bin/sh").arg("-c").arg(&script).output().unwrap();
    let rs = String::from_utf8_lossy(&raw.stdout);
    let _ = std::fs::remove_file(&outside);
    assert!(rs.contains("W_OUT_OK") && rs.contains("TOPSECRET"), "{rs}");
}
