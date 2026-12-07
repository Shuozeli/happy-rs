use super::*;
use std::fs::{self, OpenOptions};
use std::io::Write;

fn user(uuid: &str, text: &str) -> String {
    format!("{}\n", serde_json::json!({"type":"user","uuid":uuid,"message":{"role":"user","content":text}}))
}

fn texts(entries: &[Entry]) -> Vec<String> {
    entries.iter().map(|e| e.value["message"]["content"].as_str().unwrap().to_owned()).collect()
}

fn append(path: &Path, bytes: &[u8]) {
    OpenOptions::new().create(true).append(true).open(path).unwrap().write_all(bytes).unwrap();
}

#[test]
fn missing_file_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let mut t = DedupTailer::new(dir.path().join("nope.jsonl"));
    assert!(t.poll().unwrap().is_empty());
}

#[test]
fn emits_only_appended_lines() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("s.jsonl");
    append(&p, user("u1", "one").as_bytes());
    let mut t = DedupTailer::new(&p);
    assert_eq!(texts(&t.poll().unwrap()), ["one"]);
    assert!(t.poll().unwrap().is_empty());
    append(&p, (user("u2", "two") + &user("u3", "three")).as_bytes());
    assert_eq!(texts(&t.poll().unwrap()), ["two", "three"]);
}

#[test]
fn waits_for_line_end_across_split_utf8() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("s.jsonl");
    let line = user("u1", "你好 world");
    let cut = line.find('你').unwrap() + 1; // inside the 3-byte sequence
    append(&p, &line.as_bytes()[..cut]);
    let mut t = DedupTailer::new(&p);
    assert!(t.poll().unwrap().is_empty());
    append(&p, &line.as_bytes()[cut..]);
    assert_eq!(texts(&t.poll().unwrap()), ["你好 world"]);
}

#[test]
fn skip_existing_then_tail() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("s.jsonl");
    append(&p, user("u1", "old").as_bytes());
    let mut t = DedupTailer::new(&p);
    t.skip_existing().unwrap();
    append(&p, user("u2", "new").as_bytes());
    assert_eq!(texts(&t.poll().unwrap()), ["new"]);
}

#[test]
fn replaced_file_same_size_rereads_without_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("s.jsonl");
    append(&p, (user("u1", "one") + &user("u2", "two")).as_bytes());
    let mut t = DedupTailer::new(&p);
    assert_eq!(texts(&t.poll().unwrap()), ["one", "two"]);
    // Same length rewrite, possibly same inode.
    fs::remove_file(&p).unwrap();
    append(&p, (user("u1", "one") + &user("u4", "fou")).as_bytes());
    assert_eq!(texts(&t.poll().unwrap()), ["fou"]);
}

#[test]
fn truncated_file_rereads() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("s.jsonl");
    append(&p, (user("u1", "one") + &user("u2", "two")).as_bytes());
    let mut t = DedupTailer::new(&p);
    t.poll().unwrap();
    fs::write(&p, user("u3", "x")).unwrap();
    assert_eq!(texts(&t.poll().unwrap()), ["x"]);
}

#[test]
fn skips_internal_and_garbage_lines() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("s.jsonl");
    append(&p, b"{\"type\":\"file-history-snapshot\",\"uuid\":\"f\"}\nnot json\n\n");
    append(&p, user("u1", "ok").as_bytes());
    let mut t = DedupTailer::new(&p);
    assert_eq!(texts(&t.poll().unwrap()), ["ok"]);
}

#[test]
fn lines_larger_than_chunk() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("s.jsonl");
    let big = "x".repeat(CHUNK * 2 + 17);
    append(&p, (user("u1", &big) + &user("u2", "after")).as_bytes());
    let mut t = DedupTailer::new(&p);
    let got = t.poll().unwrap();
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].value["message"]["content"].as_str().unwrap().len(), big.len());
    assert_eq!(texts(&got[1..]), ["after"]);
}
