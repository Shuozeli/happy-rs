//! Runner tests: `run_agy` in-process against the local happy-server (skipped when it is not
//! reachable) with a fake `agy` executable, driven by a simulated app. Temp HAPPY home and a
//! temp conversation cache; never touches `~/.happy` or `~/.gemini`.

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::app::*;
use happy_agy::{run_agy, AgyOptions};
use serde_json::{json, Value};

/// A fake `agy`: logs `{args, cwd}` per call, streams "Hello " + "from agy", records a new
/// conversation id for the cwd in the cache when not resuming; prompt `fail` exits 1, prompt
/// `sleep` execs `sleep 30` (so SIGTERM hits it directly).
fn fake_agy(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let (bin, log, cache) = (
        dir.join("agy"),
        dir.join("agy.log"),
        dir.join("last_conversations.json"),
    );
    let script = format!(
        r#"#!/usr/bin/env python3
import json, os, sys, time
args = sys.argv[1:]
with open({log:?}, 'a') as f:
    f.write(json.dumps({{"args": args, "cwd": os.getcwd(), "stdin_eof": sys.stdin.read() == ""}}) + "\n")
prompt = args[args.index('--print') + 1]
if prompt == 'sleep':
    sys.stdout.flush()
    os.execvp('sleep', ['sleep', '30'])
sys.stdout.write("Hello "); sys.stdout.flush(); time.sleep(0.05)
sys.stdout.write("from agy"); sys.stdout.flush()
sys.stderr.write("some log\n")
cache = {cache:?}
c = json.load(open(cache)) if os.path.exists(cache) else {{}}
if '--conversation' not in args:
    c[os.getcwd()] = 'conv-%d' % (len(c) + 1)
    json.dump(c, open(cache, 'w'))
sys.exit(1 if prompt == 'fail' else 0)
"#,
        log = log.display().to_string(),
        cache = cache.display().to_string()
    );
    std::fs::write(&bin, script).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    (bin, log, cache)
}

fn calls(log: &Path) -> Vec<Value> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn args_of(v: &Value) -> Vec<String> {
    v["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agy_turns_resume_fail_abort_kill() {
    if !server_up().await {
        eprintln!("skipping: no happy-server at {}", server());
        return;
    }
    let app = App::new().await;
    let work = tempfile::tempdir().unwrap();
    let tools = tempfile::tempdir().unwrap();
    let (bin, log, cache) = fake_agy(tools.path());
    let mut o = AgyOptions {
        agy_bin: Some(bin.display().to_string()),
        conversations_cache: Some(cache.clone()),
        ..Default::default()
    };
    o.common.started_by = Some("daemon".into());
    o.common.working_directory = Some(work.path().to_path_buf());
    let runner = tokio::spawn(run_agy(app.cfg.clone(), o));
    let s = app.find_session(work.path()).await;
    let md = app.state(&s, "metadata").await.unwrap();
    assert_eq!(md["flavor"], "agy");
    assert_eq!(md["startedBy"], "daemon");
    assert_eq!(md["startedFromDaemon"], true);

    // Turn 1: meta switches mode + model.
    app.send_user(
        &s,
        "hi there",
        json!({"permissionMode": "yolo", "model": "Gemini 3.5 Flash (High)"}),
        "m1",
    )
    .await;
    let bodies = app.wait_turn_ends(&s, 1).await;
    let evs = session_events(&bodies);
    let kinds: Vec<&str> = evs.iter().map(|e| e["t"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["turn-start", "text", "turn-end"]);
    assert_eq!(evs[1]["text"], "Hello from agy");
    assert_eq!(evs[2]["status"], "completed");
    let c = calls(&log);
    let wd = std::fs::canonicalize(work.path())
        .unwrap()
        .display()
        .to_string();
    assert_eq!(c[0]["cwd"], wd.as_str());
    assert_eq!(c[0]["stdin_eof"], true);
    assert_eq!(
        args_of(&c[0]),
        [
            "--model",
            "Gemini 3.5 Flash (High)",
            "--dangerously-skip-permissions",
            "--add-dir",
            &work.path().display().to_string(),
            "--print-timeout",
            "10m",
            "--print",
            "hi there"
        ]
    );

    // Turn 2 resumes the conversation turn 1 created (cache keyed by cwd); default meta keeps
    // the previous mode/model.
    app.send_user(&s, "fail", json!({}), "m2").await;
    let bodies = app.wait_turn_ends(&s, 2).await;
    let evs = session_events(&bodies);
    assert_eq!(evs.last().unwrap()["status"], "failed");
    let a = args_of(&calls(&log)[1]);
    assert_eq!(
        &a[..4],
        [
            "--conversation",
            "conv-1",
            "--model",
            "Gemini 3.5 Flash (High)"
        ]
    );

    // Turn 3: a non-skip mode -> --sandbox; aborted mid-turn (SIGTERM) -> failed turn.
    app.send_user(&s, "sleep", json!({"permissionMode": "default"}), "m3")
        .await;
    wait("sleep turn spawned", 20, async || {
        (calls(&log).len() >= 3).then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(args_of(&calls(&log)[2]).contains(&"--sandbox".to_owned()));
    app.rpc(&s, "abort", json!({})).await;
    let bodies = app.wait_turn_ends(&s, 3).await;
    assert_eq!(session_events(&bodies).last().unwrap()["status"], "failed");
    assert!(ready_count(&bodies) >= 2);

    // The runner survives failed turns; killSession ends it.
    let k = app.rpc(&s, "killSession", json!({})).await;
    assert_eq!(k["success"], true);
    let code = tokio::time::timeout(Duration::from_secs(20), runner)
        .await
        .expect("runner exits")
        .unwrap();
    assert_eq!(code.unwrap(), 0);
    let md = app.wait_archived(&s).await;
    assert_eq!(md["archivedBy"], "cli");
}
