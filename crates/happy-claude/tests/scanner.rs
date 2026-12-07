use std::io::Write;
use std::time::Duration;

use happy_claude::scanner::*;
use serde_json::json;

fn line(v: serde_json::Value) -> String {
    format!("{v}\n")
}

fn append(p: &std::path::Path, s: &str) {
    std::fs::OpenOptions::new().create(true).append(true).open(p).unwrap().write_all(s.as_bytes()).unwrap();
}

async fn drain(rx: &mut tokio::sync::mpsc::UnboundedReceiver<ScannerEvent>) -> Vec<String> {
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut out = vec![];
    while let Ok(e) = rx.try_recv() {
        out.push(match e {
            ScannerEvent::Message(v) => v["uuid"].as_str().or(v["leafUuid"].as_str()).unwrap().to_owned(),
            ScannerEvent::Goal(g) => format!("goal:{}", g.condition),
        });
    }
    out
}

#[test]
fn validation_matches_raw_jsonlines_schema() {
    assert!(validate_line(&json!({"type": "user", "uuid": "u", "message": {"content": "hi"}})).is_some());
    assert!(validate_line(&json!({"type": "user", "uuid": "u"})).is_none(), "user needs message");
    assert!(validate_line(&json!({"type": "user", "uuid": "u", "message": {}, "isSidechain": "yes"})).is_none());
    let (_, a) = validate_line(&json!({"type": "assistant", "uuid": "a", "message": {"usage": {"input_tokens": -1}}})).unwrap();
    assert!(a["message"].get("usage").is_none(), "invalid usage dropped (.catch)");
    assert_eq!(validate_line(&json!({"type": "summary", "summary": "s", "leafUuid": "l"})).unwrap().0, "summary: l: s");
    assert!(validate_line(&json!({"type": "system"})).is_none());
    assert!(validate_line(&json!({"type": "progress", "uuid": "x"})).is_none());
}

#[tokio::test]
async fn follows_sessions_and_dedupes() {
    let cfg = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("CLAUDE_CONFIG_DIR", cfg.path()) };
    let work = tempfile::tempdir().unwrap();
    let proj = happy_claude::util::project_path(work.path());
    std::fs::create_dir_all(&proj).unwrap();
    let s1 = proj.join("s1.jsonl");
    append(&s1, &line(json!({"type": "user", "uuid": "old", "message": {"content": "x"}})));
    let (sc, mut rx) = SessionScanner::start(Some("s1".into()), work.path(), Duration::from_millis(500));
    append(&s1, &line(json!({"type": "user", "uuid": "u1", "message": {"content": "x"}})));
    assert_eq!(drain(&mut rx).await, ["u1"], "initial content treated as processed");

    // Resume: new file repeats history (same uuids) plus new lines; old file keeps being followed.
    let s2 = proj.join("s2.jsonl");
    append(&s2, &(line(json!({"type": "user", "uuid": "old", "message": {"content": "x"}})) + &line(json!({"type": "user", "uuid": "u1", "message": {"content": "x"}}))));
    sc.on_new_session("s2", false);
    append(&s2, &line(json!({"type": "assistant", "uuid": "a2", "message": {}})));
    append(&s1, &line(json!({"type": "summary", "summary": "t", "leafUuid": "leaf"})));
    append(&s2, &line(json!({"type": "attachment", "uuid": "g1", "sessionId": "s2", "attachment": {"type": "goal_status", "met": false, "condition": "ship it"}})));
    let mut got = drain(&mut rx).await;
    got.sort();
    assert_eq!(got, ["a2", "goal:ship it", "leaf"]);

    // Phantom session never appears -> dropped after the timeout, others keep working.
    sc.on_new_session("ghost", false);
    tokio::time::sleep(Duration::from_millis(900)).await;
    sc.sync_now();
    append(&s2, &line(json!({"type": "user", "uuid": "u3", "message": {"content": "y"}})));
    assert_eq!(drain(&mut rx).await, ["u3"]);
    sc.stop();
    unsafe { std::env::remove_var("CLAUDE_CONFIG_DIR") };
}
