use std::time::Duration;

use agent_runtime::commands::{parse, SpecialCommand};
use agent_runtime::permission::{descriptor, Decision, Rules};
use agent_runtime::permission_mode::*;
use agent_runtime::queue::MessageQueue;
use happy_protocol::state::PermissionMode as M;
use serde_json::json;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn queue_batches_by_mode_hash() {
    let q: MessageQueue<&'static str> = MessageQueue::new(|m: &&str| m.to_string());
    q.push("a", "x").unwrap();
    q.push("b", "x").unwrap();
    q.push("c", "y").unwrap();
    q.push_isolated("d", "y", vec![]).unwrap();
    q.push("e", "y").unwrap();
    let b = q.next_batch(None).await.unwrap();
    assert_eq!((b.message.as_str(), b.mode, b.isolate), ("a\nb", "x", false));
    assert_eq!(q.next_batch(None).await.unwrap().message, "c");
    let b = q.next_batch(None).await.unwrap();
    assert_eq!((b.message.as_str(), b.isolate), ("d", true));
    assert_eq!(q.next_batch(None).await.unwrap().message, "e");
    q.push("f", "x").unwrap();
    q.push_isolate_and_clear("g", "x", vec![]).unwrap();
    assert_eq!(q.len(), 1);
    q.unshift("first", "z").unwrap();
    assert_eq!(q.next_batch(None).await.unwrap().message, "first");
}

#[tokio::test]
async fn queue_waits_cancels_and_closes() {
    let q: MessageQueue<u8> = MessageQueue::new(|m: &u8| m.to_string());
    let q2 = q.clone();
    let h = tokio::spawn(async move { q2.next_batch(None).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    q.push("late", 1).unwrap();
    assert_eq!(h.await.unwrap().unwrap().message, "late");
    let c = CancellationToken::new();
    let (q3, c2) = (q.clone(), c.clone());
    let h = tokio::spawn(async move { q3.next_batch(Some(&c2)).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    c.cancel();
    assert!(h.await.unwrap().is_none());
    q.close();
    assert!(q.next_batch(None).await.is_none());
    assert!(q.push("x", 1).is_err());
}

#[test]
fn special_commands() {
    assert_eq!(parse("  /compact  "), Some(SpecialCommand::Compact("/compact".into())));
    assert_eq!(parse("/compact keep tests"), Some(SpecialCommand::Compact("/compact keep tests".into())));
    assert_eq!(parse("/compactx"), None);
    assert_eq!(parse("/clear"), Some(SpecialCommand::Clear));
    assert_eq!(parse("/MCP"), Some(SpecialCommand::Mcp));
    assert_eq!(parse("/skills"), Some(SpecialCommand::Skills));
    assert_eq!(parse("/clear now"), None);
}

#[test]
fn permission_modes() {
    let args = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    assert_eq!(to_claude(M::Yolo), claude_agent::PermissionMode::BypassPermissions);
    assert_eq!(to_claude(M::ReadOnly), claude_agent::PermissionMode::Default);
    assert_eq!(extract_from_claude_args(&args(&["--permission-mode", "plan", "--permission-mode=bogus"])), Some(M::Plan));
    assert_eq!(resolve_initial(Some(M::Default), &args(&["--dangerously-skip-permissions"])), Some(M::BypassPermissions));
    assert_eq!(resolve_remote(Some(M::Yolo), Some(M::Default), false), Some(M::Yolo), "default never downgrades yolo");
    assert_eq!(resolve_remote(Some(M::Default), Some(M::Plan), true), Some(M::BypassPermissions), "sandbox forces bypass");
    assert_eq!(resolve_remote(Some(M::Plan), None, false), Some(M::Plan));
}

#[test]
fn permission_rules() {
    let mut r = Rules::default();
    let bash = |c: &str| json!({"command": c});
    assert_eq!(r.decide("Read", &json!({})), Decision::Ask);
    assert_eq!(r.decide("AskUserQuestion", &json!({})), Decision::Ask);
    r.add_allow_tools(&["Bash(ls -la)".into(), "Bash(git:*)".into(), "Read".into(), "Bash".into()]);
    assert_eq!(r.decide("Bash", &bash("ls -la")), Decision::Allow);
    assert_eq!(r.decide("Bash", &bash("git status")), Decision::Allow);
    assert_eq!(r.decide("Bash", &bash("rm -rf /")), Decision::Ask);
    assert_eq!(r.decide("Read", &json!({})), Decision::Allow);
    r.mode = Some(M::Yolo);
    assert_eq!(r.decide("Bash", &bash("rm")), Decision::Allow);
    assert_eq!(r.decide("ExitPlanMode", &json!({})), Decision::Ask, "exit plan always asks");
    r.mode = Some(M::AcceptEdits);
    assert_eq!(r.decide("Write", &json!({})), Decision::Allow);
    assert_eq!(r.decide("Bash", &bash("rm")), Decision::Ask);
    r.mode = Some(M::Plan);
    assert_eq!(r.decide("Grep", &json!({})), Decision::Allow);
    assert_eq!(r.decide("Edit", &json!({})), Decision::Ask);
    assert!(descriptor("NotebookEdit").edit && descriptor("Bash").dangerous && descriptor("exit_plan_mode").exit_plan);
}
