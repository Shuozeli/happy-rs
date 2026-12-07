//! Real-data comparison: if Codex rollouts exist under `~/.codex/sessions` (override with
//! `CODEX_SESSIONS_DIR`), `codex` is installed and the happy checkout has tsx, this
//!
//! 1. replays each selected rollout's `event_msg` payloads (the EventMsg stream a legacy
//!    `codex/event` session delivers) through the runCodex event pipeline;
//! 2. loads the same threads through the REAL `codex app-server` (`thread/read`, via this
//!    crate's client — no model usage) and maps them with the fork-backfill thread mapper;
//! 3. re-plays those thread items as v2 `item/*` / `turn/*` notifications through the client
//!    translation + pipeline;
//!
//! running the identical inputs through the real TypeScript code (`gen.mts run`) and comparing
//! every output in memory. Nothing from the private transcripts is written to the repository.
//! Skips (passes) when a prerequisite is missing. `HAPPY_CODEX_REAL=0` disables it.

mod common;

use std::path::{Path, PathBuf};

use happy_codex::client::{ClientOptions, CodexAppServerClient};
use serde_json::{json, Value};

const MAX_STREAMS: usize = 4;
const MAX_SCANNED: usize = 200;
const EVENT_CAP: usize = 2000;
const ITEM_CAP: usize = 1000;

fn rollouts(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            rollouts(&p, out);
        } else if p.extension().is_some_and(|x| x == "jsonl") {
            out.push(p);
        }
    }
}

fn thread_id(p: &Path) -> Option<String> {
    let stem = p.file_stem()?.to_string_lossy().into_owned();
    (stem.len() >= 36).then(|| stem[stem.len() - 36..].to_owned())
}

/// The first `EVENT_CAP` `event_msg` payloads (streamed; rollouts can be hundreds of MB).
fn events(p: &Path) -> Vec<Value> {
    use std::io::BufRead;
    let Ok(f) = std::fs::File::open(p) else { return vec![] };
    let mut r = std::io::BufReader::new(f);
    let mut out = Vec::new();
    let mut buf = Vec::new();
    while out.len() < EVENT_CAP && r.read_until(b'\n', &mut buf).is_ok_and(|n| n > 0) {
        let line = String::from_utf8_lossy(&buf);
        if line.contains("\"type\":\"event_msg\"") {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                out.push(v["payload"].clone());
            }
        }
        buf.clear();
    }
    out
}

fn interest(evs: &[Value]) -> usize {
    let kinds: std::collections::HashSet<String> = evs.iter().map(|e| format!("{}/{}", e["type"].as_str().unwrap_or(""), e["item"]["type"].as_str().unwrap_or(""))).collect();
    kinds.len() * 1000 + evs.len().min(999)
}

fn live_ops(evs: &[Value]) -> Vec<Value> {
    let mut ops = Vec::new();
    for e in evs {
        ops.push(json!({ "op": "event", "msg": e }));
        if matches!(e["type"].as_str(), Some("task_complete" | "turn_aborted")) {
            ops.push(json!({ "op": "finishTurn" }));
        }
    }
    ops
}

fn truncate_thread(mut thread: Value) -> Value {
    let mut budget = ITEM_CAP;
    if let Some(turns) = thread.get_mut("turns").and_then(Value::as_array_mut) {
        let mut keep = 0;
        for t in turns.iter_mut() {
            if budget == 0 {
                break;
            }
            if let Some(items) = t.get_mut("items").and_then(Value::as_array_mut) {
                items.truncate(budget);
                budget -= items.len();
            }
            keep += 1;
        }
        turns.truncate(keep);
    }
    thread
}

/// v2 notifications an app-server would have streamed for this thread.
fn stream_ops(thread_id: &str, thread: &Value) -> Vec<Value> {
    let mut ops = Vec::new();
    for t in thread["turns"].as_array().into_iter().flatten() {
        let turn = t["id"].clone();
        ops.push(json!({ "op": "beginTurn" }));
        ops.push(json!({ "op": "line", "msg": { "method": "turn/started", "params": { "threadId": thread_id, "turn": { "id": turn, "status": "inProgress" } } } }));
        for item in t["items"].as_array().into_iter().flatten() {
            for m in ["item/started", "item/completed"] {
                ops.push(json!({ "op": "line", "msg": { "method": m, "params": { "threadId": thread_id, "turnId": turn, "item": item } } }));
            }
        }
        ops.push(json!({ "op": "line", "msg": { "method": "turn/completed", "params": { "threadId": thread_id, "turn": { "id": turn, "status": t["status"], "error": t["error"] } } } }));
        ops.push(json!({ "op": "finishTurn" }));
    }
    ops
}

#[tokio::test(flavor = "multi_thread")]
async fn real_codex_data_matches_typescript() {
    if std::env::var("HAPPY_CODEX_REAL").as_deref() == Ok("0") {
        eprintln!("SKIP: HAPPY_CODEX_REAL=0");
        return;
    }
    let dir = std::env::var_os("CODEX_SESSIONS_DIR").map(PathBuf::from).unwrap_or_else(|| common::home().join(".codex/sessions"));
    let mut files = Vec::new();
    rollouts(&dir, &mut files);
    // The most recent rollouts only (the directory can hold gigabytes).
    files.sort_by_key(|f| std::cmp::Reverse(f.file_name().map(|n| n.to_owned())));
    files.truncate(MAX_SCANNED);
    if files.is_empty() {
        eprintln!("SKIP: no rollouts under {}", dir.display());
        return;
    }
    let mut ranked: Vec<(usize, PathBuf, Vec<Value>)> = files.into_iter().map(|f| (0, f.clone(), events(&f))).filter(|(_, _, e)| !e.is_empty()).map(|(_, f, e)| (interest(&e), f, e)).collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    ranked.truncate(MAX_STREAMS);

    let mut cases = Vec::new();
    for (_, f, evs) in &ranked {
        let name = f.file_name().unwrap().to_string_lossy().into_owned();
        cases.push(json!({ "name": format!("live {name}"), "kind": "live", "ops": live_ops(evs) }));
    }

    // Threads through the real app-server (read-only RPCs).
    let codex_ok = std::process::Command::new("codex").arg("--version").output().is_ok_and(|o| o.status.success());
    let mut threads = 0;
    if codex_ok {
        let client = CodexAppServerClient::new(ClientOptions::default());
        match client.connect().await {
            Ok(()) => {
                for (_, f, _) in &ranked {
                    let Some(tid) = thread_id(f) else { continue };
                    match client.read_thread(&tid, true).await {
                        Ok(r) => {
                            let thread = truncate_thread(r["thread"].clone());
                            let name = f.file_name().unwrap().to_string_lossy().into_owned();
                            cases.push(json!({ "name": format!("thread {name}"), "kind": "thread", "thread": { "turns": thread["turns"] } }));
                            cases.push(json!({ "name": format!("stream {name}"), "kind": "stream", "threadId": tid, "ops": stream_ops(&tid, &thread) }));
                            threads += 1;
                        }
                        Err(e) => eprintln!("  thread/read {tid} failed: {e}"),
                    }
                }
            }
            Err(e) => eprintln!("  codex app-server unavailable: {e}"),
        }
        client.disconnect().await;
    }

    let t0 = std::time::Instant::now();
    let Some(ts) = common::run_ts(&cases) else {
        eprintln!("SKIP: tsx / happy checkout not found");
        return;
    };
    eprintln!("  (typescript run: {:?})", t0.elapsed());
    let t0 = std::time::Instant::now();
    let mut failures = Vec::new();
    let mut total = 0;
    for (case, ts) in cases.iter().zip(&ts) {
        let name = case["name"].as_str().unwrap();
        match common::compare_case(case, ts).await {
            Ok(n) => {
                total += n;
                eprintln!("  {name}: {} ops, {n} outputs identical", ts.len());
            }
            Err(e) => failures.push(format!("[{name}] {e}")),
        }
    }
    eprintln!("  (rust compare: {:?})", t0.elapsed());
    let _ = std::fs::remove_dir_all(common::image_dir());
    eprintln!("real data: {} rollouts, {threads} threads via app-server, {} cases, {total} outputs compared", ranked.len(), cases.len());
    assert!(failures.is_empty(), "{} failing case(s):\n{}", failures.len(), failures.join("\n"));
}
