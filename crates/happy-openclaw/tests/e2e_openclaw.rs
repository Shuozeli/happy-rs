//! End to end with a real OpenClaw gateway: `run_openclaw` serves a session on the local
//! happy-server, driven by a simulated app. Opt-in: `HAPPY_E2E=1` and a gateway resolvable the
//! way `happy openclaw` resolves it (`OPENCLAW_GATEWAY_URL`/`_TOKEN`, or `openclaw` on PATH +
//! its config). One short prompt. The device identity lives in a temp dir (like the TS
//! integration test), so a gateway that requires pairing reports `pairing required` -> skipped.
//! The openclaw config is only read.

mod common;

use std::time::Duration;

use common::app::*;
use happy_openclaw::{run_openclaw, OpenClawOptions};
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn openclaw_session_with_real_gateway() {
    if std::env::var("HAPPY_E2E").is_err() {
        eprintln!("skipping (set HAPPY_E2E=1)");
        return;
    }
    let base = OpenClawOptions::default();
    let Ok(gw) = happy_openclaw::run::resolve_gateway_config(&base) else {
        eprintln!(
            "skipping: no OpenClaw gateway (openclaw not installed / OPENCLAW_GATEWAY_URL unset)"
        );
        return;
    };
    if !server_up().await {
        eprintln!("skipping: no happy-server at {}", server());
        return;
    }
    eprintln!("gateway: {}", gw.url);
    let app = App::new().await;
    let work = tempfile::tempdir().unwrap();
    let ident = tempfile::tempdir().unwrap();
    let mut o = OpenClawOptions {
        identity_home: Some(ident.path().to_path_buf()),
        ..Default::default()
    };
    o.common.working_directory = Some(work.path().to_path_buf());
    let runner = tokio::spawn(run_openclaw(app.cfg.clone(), o));
    let s = app.find_session(work.path()).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    if runner.is_finished() {
        let r = runner.await.unwrap();
        eprintln!("skipping: runner ended early: {r:?} (pairing required? approve via `openclaw devices list`)");
        return;
    }
    app.send_user(
        &s,
        "Say exactly: \"happy rs ok\". Nothing else.",
        json!({}),
        "m1",
    )
    .await;
    let b = app.wait_turn_ends(&s, 1).await;
    let evs = session_events(&b);
    eprintln!("envelopes: {evs:?}");
    assert!(evs.iter().any(|e| e["t"] == "text"));
    app.rpc(&s, "killSession", json!({})).await;
    let code = tokio::time::timeout(Duration::from_secs(20), runner)
        .await
        .expect("runner exits")
        .unwrap();
    assert_eq!(code.unwrap(), 0);
    app.wait_archived(&s).await;
}
