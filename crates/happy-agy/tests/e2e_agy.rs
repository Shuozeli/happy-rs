//! End to end with the real agy (Antigravity CLI): `run_agy` serves a session on the local
//! happy-server, driven by a simulated app. Opt-in (uses the local agy account, two short
//! prompts): `HAPPY_E2E=1`, agy resolvable (`HAPPY_AGY_PATH` / PATH / `~/.local/bin/agy`) and
//! `~/.gemini/antigravity-cli/antigravity-oauth-token` present. The Happy home is a temp dir;
//! agy itself records the temp work dir in its own conversation cache, as it always does.
//! `HAPPY_E2E_AGY_MODEL` picks the model (default "Gemini 4 Neon (Low)").

mod common;

use std::time::Duration;

use common::app::*;
use happy_agy::{run_agy, AgyOptions};
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agy_session_with_real_cli() {
    if std::env::var("HAPPY_E2E").is_err() {
        eprintln!("skipping (set HAPPY_E2E=1)");
        return;
    }
    let bin = happy_agy::constants::resolve_agy_bin();
    let home = happy_client::config::home_dir();
    let resolvable = bin != "agy" || happy_client::config::command_exists("agy");
    if !resolvable
        || !home
            .join(".gemini/antigravity-cli/antigravity-oauth-token")
            .exists()
    {
        eprintln!("skipping: agy not installed / not authenticated");
        return;
    }
    if !server_up().await {
        eprintln!("skipping: no happy-server at {}", server());
        return;
    }
    let model =
        std::env::var("HAPPY_E2E_AGY_MODEL").unwrap_or_else(|_| "Gemini 4 Neon (Low)".into());
    let app = App::new().await;
    let work = tempfile::tempdir().unwrap();
    let mut o = AgyOptions::default();
    o.common.working_directory = Some(work.path().to_path_buf());
    let runner = tokio::spawn(run_agy(app.cfg.clone(), o));
    let s = app.find_session(work.path()).await;

    app.send_user(
        &s,
        "Remember the codeword PAPAYA. Reply with exactly: OK",
        json!({"model": model}),
        "m1",
    )
    .await;
    let b = app.wait_turn_ends(&s, 1).await;
    let evs = session_events(&b);
    eprintln!("turn 1: {evs:?}");
    assert_eq!(evs.last().unwrap()["status"], "completed");
    assert!(evs.iter().any(|e| e["t"] == "text"));

    // Turn 2 must resume the pinned conversation to know the codeword.
    app.send_user(
        &s,
        "What codeword did I ask you to remember? Reply with just the word.",
        json!({}),
        "m2",
    )
    .await;
    let b = app.wait_turn_ends(&s, 2).await;
    let evs = session_events(&b);
    eprintln!("turn 2: {:?}", &evs[evs.len().saturating_sub(3)..]);
    assert_eq!(evs.last().unwrap()["status"], "completed");
    let last_text = evs.iter().rev().find(|e| e["t"] == "text").unwrap();
    assert!(
        last_text["text"]
            .as_str()
            .unwrap()
            .to_uppercase()
            .contains("PAPAYA"),
        "{last_text}"
    );

    app.rpc(&s, "killSession", json!({})).await;
    let code = tokio::time::timeout(Duration::from_secs(20), runner)
        .await
        .expect("runner exits")
        .unwrap();
    assert_eq!(code.unwrap(), 0);
    app.wait_archived(&s).await;
}
