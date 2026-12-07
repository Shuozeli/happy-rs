//! Golden tests against outputs recorded from the real happy-cli TypeScript code
//! (`tests/fixtures/golden.json`, regenerated with
//! `cd ~/projects/happy/packages/happy-cli && tsx <crate>/tests/golden/gen.mts <crate>/tests/fixtures/golden.json`).

use std::path::Path;
use std::sync::{Arc, Mutex};

use happy_agy::backend::{
    AgyBackend, AgyBackendOptions, ChildEvent, KillSignal, SpawnOptions, SpawnedChild,
};
use happy_agy::cli_args::{build_agy_args, BuildAgyArgsOptions};
use happy_agy::constants::*;
use happy_agy::conversation_store::read_agy_conversation_id;
use serde_json::{json, Value};
use tokio::sync::mpsc;

fn golden() -> &'static Value {
    static G: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    G.get_or_init(|| serde_json::from_str(include_str!("fixtures/golden.json")).unwrap())
}

fn check(label: &str, ts: &Value, rs: &Value, f: &mut Vec<String>) {
    if ts != rs {
        f.push(format!("{label}\n   ts: {ts}\n   rs: {rs}"));
    }
}

fn finish(name: &str, n: usize, f: Vec<String>) {
    eprintln!("golden {name}: {} / {n} match", n - f.len());
    assert!(f.is_empty(), "{} mismatches:\n{}", f.len(), f.join("\n"));
}

#[test]
fn constants_match_ts() {
    let c = &golden()["constants"];
    let mut f = vec![];
    check("AGY_BIN", &c["AGY_BIN"], &json!(AGY_BIN), &mut f);
    check("AGY_MODELS", &c["AGY_MODELS"], &json!(AGY_MODELS), &mut f);
    check(
        "DEFAULT",
        &c["DEFAULT_AGY_MODEL"],
        &json!(DEFAULT_AGY_MODEL),
        &mut f,
    );
    check(
        "TIMEOUT",
        &c["AGY_PRINT_TIMEOUT"],
        &json!(AGY_PRINT_TIMEOUT),
        &mut f,
    );
    let suffix = agy_conversations_cache_in(Path::new("/H"))
        .display()
        .to_string()
        .trim_start_matches("/H")
        .to_owned();
    check("cache path", &c["cacheSuffix"], &json!(suffix), &mut f);
    finish("constants", 5, f);
}

#[test]
fn build_args_match_ts() {
    let mut f = vec![];
    let cases = golden()["buildArgs"].as_array().unwrap();
    for c in cases {
        let i = &c["input"];
        let dirs: Vec<String> = i["addDirs"]
            .as_array()
            .map(|a| a.iter().map(|x| x.as_str().unwrap().to_owned()).collect())
            .unwrap_or_default();
        let out = build_agy_args(&BuildAgyArgsOptions {
            prompt: i["prompt"].as_str().unwrap(),
            model: i["model"].as_str(),
            conversation_id: i["conversationId"].as_str(),
            permission_mode: i["permissionMode"].as_str().unwrap(),
            add_dirs: &dirs,
            print_timeout: i["printTimeout"].as_str(),
        });
        check(&format!("{i}"), &c["output"], &json!(out), &mut f);
    }
    finish("buildAgyArgs", cases.len(), f);
}

#[test]
fn conversation_store_matches_ts() {
    let mut f = vec![];
    let cases = golden()["conversationStore"].as_array().unwrap();
    for c in cases {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        std::fs::create_dir(d.join("real")).unwrap();
        std::os::unix::fs::symlink(d.join("real"), d.join("link")).unwrap();
        let sub = |s: &str| {
            s.replace("$REAL", &d.join("real").display().to_string())
                .replace("$LINK", &d.join("link").display().to_string())
                .replace("$ROOT", &d.display().to_string())
        };
        let cache = d.join("cache.json");
        if let Some(s) = c["cache"].as_str() {
            std::fs::write(&cache, sub(s)).unwrap();
        }
        let out = read_agy_conversation_id(Path::new(&sub(c["query"].as_str().unwrap())), &cache);
        check(
            &format!("{} {}", c["cache"], c["query"]),
            &c["output"],
            &json!(out),
            &mut f,
        );
    }
    finish("readAgyConversationId", cases.len(), f);
}

struct Ctl {
    tx: mpsc::UnboundedSender<ChildEvent>,
    kills: Arc<Mutex<Vec<KillSignal>>>,
}

#[tokio::test]
async fn backend_matches_ts() {
    let mut f = vec![];
    let cases = golden()["backend"].as_array().unwrap();
    let mut n = 0;
    for c in cases {
        let name = c["name"].as_str().unwrap();
        let init = &c["init"];
        let recorded = Arc::new(Mutex::new(init["recorded"].as_str().map(str::to_owned)));
        let spawns = Arc::new(Mutex::new(Vec::<Value>::new()));
        let (ctx, mut crx) = mpsc::unbounded_channel::<Ctl>();
        let mut o = AgyBackendOptions::new("/work", init["permissionMode"].as_str().unwrap());
        o.model = init["model"].as_str().map(str::to_owned);
        o.print_timeout = init["printTimeout"].as_str().map(str::to_owned);
        o.agy_bin = Some("agy".into());
        let sp = spawns.clone();
        o.spawn_fn = Some(Arc::new(
            move |_bin: &str, args: &[String], opts: &SpawnOptions| {
                sp.lock().unwrap().push(json!({"args": args, "stdio": opts.stdio, "cwd": opts.cwd.display().to_string()}));
                let (tx, rx) = mpsc::unbounded_channel();
                let kills = Arc::new(Mutex::new(Vec::new()));
                let k = kills.clone();
                ctx.send(Ctl { tx, kills }).unwrap();
                SpawnedChild {
                    events: rx,
                    kill: Arc::new(move |s| k.lock().unwrap().push(s)),
                }
            },
        ));
        let r = recorded.clone();
        o.resolve_conversation_id = Some(Arc::new(move |_: &Path| r.lock().unwrap().clone()));
        let logs = Arc::new(Mutex::new(Vec::<String>::new()));
        let l = logs.clone();
        o.log = Some(Arc::new(move |m: &str| {
            l.lock().unwrap().push(m.to_owned())
        }));
        let backend = AgyBackend::new(o);
        let msgs = Arc::new(Mutex::new(Vec::<Value>::new()));
        let m = msgs.clone();
        backend.on_message(move |x| m.lock().unwrap().push(x.to_value()));
        let session_id = backend.start_session();
        let mut results = vec![];
        for t in c["turns"].as_array().unwrap() {
            if let Some(v) = t.get("recordBefore") {
                *recorded.lock().unwrap() = v.as_str().map(str::to_owned);
            }
            if let Some(m) = t["mode"].as_str() {
                backend.set_permission_mode(m);
            }
            if let Some(m) = t.get("model") {
                backend.set_model(m.as_str().map(str::to_owned));
            }
            let b = backend.clone();
            let (sid, prompt) = (session_id.clone(), t["prompt"].as_str().unwrap().to_owned());
            let h = tokio::spawn(async move { b.send_prompt(&sid, &prompt).await });
            let ctl = crx.recv().await.unwrap();
            if let Some(v) = t.get("record") {
                *recorded.lock().unwrap() = v.as_str().map(str::to_owned);
            }
            if t["cancel"] == true {
                backend.cancel();
            }
            for ev in t["events"].as_array().unwrap() {
                let e = match ev[0].as_str().unwrap() {
                    "stdout" => ChildEvent::Stdout(ev[1].as_str().unwrap().into()),
                    "stderr" => ChildEvent::Stderr(ev[1].as_str().unwrap().into()),
                    "close" => ChildEvent::Close(ev[1].as_i64().map(|c| c as i32)),
                    _ => ChildEvent::Error {
                        not_found: ev[1] == "ENOENT",
                        message: ev[2].as_str().unwrap().into(),
                    },
                };
                let _ = ctl.tx.send(e);
            }
            let res = h.await.unwrap();
            let kills: Vec<&str> = ctl
                .kills
                .lock()
                .unwrap()
                .iter()
                .map(|k| match k {
                    KillSignal::Term => "SIGTERM",
                    KillSignal::Kill => "SIGKILL",
                })
                .collect();
            results.push(match res {
                Ok(()) => json!({"ok": true, "kills": kills}),
                Err(e) => json!({"error": e, "kills": kills}),
            });
        }
        let label = |x: &str| format!("backend {name} {x}");
        check(
            &label("sessionId"),
            &c["sessionId"]["sessionId"],
            &json!(session_id),
            &mut f,
        );
        check(
            &label("spawns"),
            &c["spawns"],
            &json!(*spawns.lock().unwrap()),
            &mut f,
        );
        check(
            &label("messages"),
            &c["messages"],
            &json!(*msgs.lock().unwrap()),
            &mut f,
        );
        check(
            &label("logs"),
            &c["logs"],
            &json!(*logs.lock().unwrap()),
            &mut f,
        );
        check(&label("results"), &c["results"], &json!(results), &mut f);
        n += 5;
    }
    finish("AgyBackend", n, f);
}
