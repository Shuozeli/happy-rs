//! Port of `agy/AgyBackend.test.ts`: drives `AgyBackend` with an injected fake spawn (Node-style
//! child events), plus a real-process check of `default_spawn` with a fake `agy` script.

use std::path::Path;
use std::sync::{Arc, Mutex};

use happy_acp::message::{AgentMessage, AgentStatus};
use happy_agy::backend::{
    AgyBackend, AgyBackendOptions, ChildEvent, KillSignal, SpawnOptions, SpawnedChild,
};
use tokio::sync::mpsc;

struct Ctl {
    args: Vec<String>,
    opts: SpawnOptions,
    tx: mpsc::UnboundedSender<ChildEvent>,
    kills: Arc<Mutex<Vec<KillSignal>>>,
}

impl Ctl {
    fn send(&self, e: ChildEvent) {
        self.tx.send(e).unwrap();
    }
}

struct Harness {
    backend: AgyBackend,
    spawns: mpsc::UnboundedReceiver<Ctl>,
    messages: Arc<Mutex<Vec<AgentMessage>>>,
    recorded: Arc<Mutex<Option<String>>>,
}

fn harness(initial: Option<&str>) -> Harness {
    let (stx, srx) = mpsc::unbounded_channel();
    let recorded = Arc::new(Mutex::new(initial.map(str::to_owned)));
    let mut o = AgyBackendOptions::new("/work", "default");
    o.agy_bin = Some("agy".into());
    o.spawn_fn = Some(Arc::new(
        move |_bin: &str, args: &[String], opts: &SpawnOptions| {
            let (tx, rx) = mpsc::unbounded_channel();
            let kills = Arc::new(Mutex::new(Vec::new()));
            let k = kills.clone();
            stx.send(Ctl {
                args: args.to_vec(),
                opts: opts.clone(),
                tx,
                kills,
            })
            .unwrap();
            SpawnedChild {
                events: rx,
                kill: Arc::new(move |s| k.lock().unwrap().push(s)),
            }
        },
    ));
    let r = recorded.clone();
    o.resolve_conversation_id = Some(Arc::new(move |_: &Path| r.lock().unwrap().clone()));
    let backend = AgyBackend::new(o);
    let messages = Arc::new(Mutex::new(Vec::new()));
    let m = messages.clone();
    backend.on_message(move |x| m.lock().unwrap().push(x.clone()));
    Harness {
        backend,
        spawns: srx,
        messages,
        recorded,
    }
}

impl Harness {
    async fn turn(&mut self, prompt: &str) -> (tokio::task::JoinHandle<Result<(), String>>, Ctl) {
        let b = self.backend.clone();
        let p = prompt.to_owned();
        let h = tokio::spawn(async move { b.send_prompt("/work", &p).await });
        let ctl = self.spawns.recv().await.unwrap();
        (h, ctl)
    }

    fn record(&self, v: Option<&str>) {
        *self.recorded.lock().unwrap() = v.map(str::to_owned);
    }

    /// Run a whole successful turn and return its argv.
    async fn ok_turn(&mut self, prompt: &str, record: Option<Option<&str>>) -> Vec<String> {
        let (h, ctl) = self.turn(prompt).await;
        if let Some(r) = record {
            self.record(r);
        }
        ctl.send(ChildEvent::Close(Some(0)));
        h.await.unwrap().unwrap();
        ctl.args
    }
}

fn conv_of(args: &[String]) -> Option<&str> {
    args.iter()
        .position(|a| a == "--conversation")
        .map(|i| args[i + 1].as_str())
}

#[tokio::test]
async fn maps_a_successful_turn() {
    let mut h = harness(None);
    assert_eq!(h.backend.start_session(), "/work");
    let (t, ctl) = h.turn("hi").await;
    ctl.send(ChildEvent::Stdout("Hello ".into()));
    ctl.send(ChildEvent::Stdout("world".into()));
    ctl.send(ChildEvent::Close(Some(0)));
    t.await.unwrap().unwrap();
    assert_eq!(ctl.opts.stdio, ["ignore", "pipe", "pipe"]);
    assert_eq!(
        ctl.args,
        [
            "--sandbox",
            "--add-dir",
            "/work",
            "--print-timeout",
            "10m",
            "--print",
            "hi"
        ]
    );
    let m = h.messages.lock().unwrap().clone();
    assert_eq!(m[0], AgentMessage::status(AgentStatus::Running));
    let outs: Vec<_> = m
        .iter()
        .filter(|x| x.kind() == "model-output")
        .cloned()
        .collect();
    assert_eq!(
        outs,
        vec![
            AgentMessage::ModelOutput {
                text_delta: Some("Hello ".into()),
                full_text: None
            },
            AgentMessage::ModelOutput {
                text_delta: Some("world".into()),
                full_text: None
            }
        ]
    );
    assert_eq!(m.last().unwrap(), &AgentMessage::status(AgentStatus::Idle));
}

#[tokio::test]
async fn error_on_non_zero_exit() {
    let mut h = harness(None);
    let (t, ctl) = h.turn("hi").await;
    ctl.send(ChildEvent::Close(Some(1)));
    let e = t.await.unwrap().unwrap_err();
    assert!(e.contains("exited with code 1"), "{e}");
    assert_eq!(
        h.messages.lock().unwrap().last().unwrap(),
        &AgentMessage::status_detail(AgentStatus::Error, "agy exited with code 1")
    );
}

#[tokio::test]
async fn resumes_the_captured_conversation() {
    let mut h = harness(None);
    let a1 = h.ok_turn("first", Some(Some("cid-xyz"))).await;
    assert_eq!(conv_of(&a1), None);
    let a2 = h.ok_turn("second", None).await;
    assert_eq!(conv_of(&a2), Some("cid-xyz"));
}

#[tokio::test]
async fn cross_resume_guard() {
    let mut h = harness(Some("other-sessions-conversation"));
    assert_eq!(conv_of(&h.ok_turn("first", None).await), None);
    assert_eq!(conv_of(&h.ok_turn("second", None).await), None);
}

#[tokio::test]
async fn adopts_id_recorded_during_first_turn_over_stale() {
    let mut h = harness(Some("stale-old"));
    assert_eq!(
        conv_of(&h.ok_turn("first", Some(Some("fresh-1"))).await),
        None
    );
    assert_eq!(conv_of(&h.ok_turn("second", None).await), Some("fresh-1"));
}

#[tokio::test]
async fn resnapshots_while_unpinned() {
    let mut h = harness(Some("stale-S"));
    let mut calls = vec![h.ok_turn("first", None).await];
    h.record(Some("foreign-F"));
    calls.push(h.ok_turn("second", None).await);
    calls.push(h.ok_turn("third", None).await);
    for c in calls {
        assert_eq!(conv_of(&c), None);
    }
}

#[tokio::test]
async fn keeps_pinned_conversation() {
    let mut h = harness(None);
    h.ok_turn("first", Some(Some("mine"))).await;
    h.record(Some("theirs"));
    for p in ["second", "third"] {
        assert_eq!(conv_of(&h.ok_turn(p, None).await), Some("mine"));
    }
}

#[tokio::test]
async fn single_error_on_error_then_close() {
    let mut h = harness(None);
    let (t, ctl) = h.turn("hi").await;
    ctl.send(ChildEvent::Error {
        not_found: true,
        message: "spawn agy ENOENT".into(),
    });
    let _ = ctl.tx.send(ChildEvent::Close(None));
    let e = t.await.unwrap().unwrap_err();
    assert!(e.contains("ENOENT"));
    let m = h.messages.lock().unwrap().clone();
    let errs: Vec<_> = m
        .iter()
        .filter(|x| {
            matches!(
                x,
                AgentMessage::Status {
                    status: AgentStatus::Error,
                    ..
                }
            )
        })
        .collect();
    assert_eq!(errs.len(), 1);
    assert_eq!(
        errs[0],
        &AgentMessage::status_detail(AgentStatus::Error, happy_agy::backend::AGY_NOT_FOUND_DETAIL)
    );
}

#[tokio::test]
async fn cancel_kills_the_running_child() {
    let mut h = harness(None);
    let (t, ctl) = h.turn("hi").await;
    h.backend.cancel();
    assert_eq!(*ctl.kills.lock().unwrap(), vec![KillSignal::Term]);
    ctl.send(ChildEvent::Close(None));
    assert_eq!(t.await.unwrap().unwrap_err(), "agy exited with code null");
    // Nothing left to kill.
    h.backend.cancel();
    assert_eq!(ctl.kills.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn mode_and_model_updates_apply_to_next_turn() {
    let mut h = harness(None);
    h.backend.set_permission_mode("yolo");
    h.backend.set_model(Some("Gemini 3.5 Flash (High)".into()));
    let a = h.ok_turn("x", None).await;
    assert_eq!(
        a,
        [
            "--model",
            "Gemini 3.5 Flash (High)",
            "--dangerously-skip-permissions",
            "--add-dir",
            "/work",
            "--print-timeout",
            "10m",
            "--print",
            "x"
        ]
    );
}

/// `default_spawn` with a real process: stdout chunks, stderr, exit code, stdin at EOF, SIGTERM.
#[cfg(unix)]
#[tokio::test]
async fn default_spawn_real_process() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let bin = d.path().join("fake-agy");
    std::fs::write(
        &bin,
        "#!/bin/sh\ncat >/dev/null\nprintf 'out:%s|' \"$@\"\necho err >&2\npwd > \"$(dirname \"$0\")/cwd\"\nif [ \"$2\" = sleep ]; then exec sleep 30; fi\nexit 3\n",
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let work = tempfile::tempdir().unwrap();
    let mut o = AgyBackendOptions::new(work.path(), "default");
    o.agy_bin = Some(bin.display().to_string());
    o.resolve_conversation_id = Some(Arc::new(|_: &Path| None));
    let logs = Arc::new(Mutex::new(Vec::<String>::new()));
    let l = logs.clone();
    o.log = Some(Arc::new(move |m: &str| {
        l.lock().unwrap().push(m.to_owned())
    }));
    let b = AgyBackend::new(o);
    let msgs = Arc::new(Mutex::new(Vec::new()));
    let m = msgs.clone();
    b.on_message(move |x| m.lock().unwrap().push(x.clone()));
    let e = tokio::time::timeout(std::time::Duration::from_secs(10), b.send_prompt("", "p"))
        .await
        .expect("stdin must be at EOF")
        .unwrap_err();
    assert_eq!(e, "agy exited with code 3");
    let out: String = msgs
        .lock()
        .unwrap()
        .iter()
        .filter_map(|x| match x {
            AgentMessage::ModelOutput { text_delta, .. } => text_delta.clone(),
            _ => None,
        })
        .collect();
    assert!(out.starts_with("out:--sandbox|out:--add-dir|"), "{out}");
    assert!(out.ends_with("out:--print|out:p|"), "{out}");
    assert!(logs.lock().unwrap().contains(&"stderr: err".to_owned()));
    let cwd = std::fs::read_to_string(d.path().join("cwd")).unwrap();
    assert_eq!(
        std::fs::canonicalize(cwd.trim()).unwrap(),
        std::fs::canonicalize(work.path()).unwrap()
    );

    // cancel() -> SIGTERM -> close(null). argv[1] ("$2") is "sleep" when model = "sleep".
    b.set_model(Some("sleep".into()));
    let b2 = b.clone();
    let t = tokio::spawn(async move { b2.send_prompt("", "p").await });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    b.cancel();
    let e = tokio::time::timeout(std::time::Duration::from_secs(10), t)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(e, "agy exited with code null");

    // Missing binary -> ENOENT hint.
    let mut o = AgyBackendOptions::new(work.path(), "default");
    o.agy_bin = Some("/nonexistent/agy".into());
    o.resolve_conversation_id = Some(Arc::new(|_: &Path| None));
    let b = AgyBackend::new(o);
    let msgs = Arc::new(Mutex::new(Vec::new()));
    let m = msgs.clone();
    b.on_message(move |x| m.lock().unwrap().push(x.clone()));
    let e = b.send_prompt("", "p").await.unwrap_err();
    assert_eq!(e, "spawn /nonexistent/agy ENOENT");
    assert_eq!(
        msgs.lock().unwrap().last().unwrap(),
        &AgentMessage::status_detail(AgentStatus::Error, happy_agy::backend::AGY_NOT_FOUND_DETAIL)
    );
}

/// The watchdog SIGKILLs a turn that outlives `--print-timeout` + 30 s.
#[tokio::test(start_paused = true)]
async fn watchdog_kills_overdue_turn() {
    let (stx, mut srx) = mpsc::unbounded_channel();
    let mut o = AgyBackendOptions::new("/work", "default");
    o.agy_bin = Some("agy".into());
    o.print_timeout = Some("1s".into());
    o.resolve_conversation_id = Some(Arc::new(|_: &Path| None));
    o.spawn_fn = Some(Arc::new(move |_: &str, _: &[String], _: &SpawnOptions| {
        let (tx, rx) = mpsc::unbounded_channel();
        let kills = Arc::new(Mutex::new(Vec::new()));
        let k = kills.clone();
        stx.send((tx, kills)).unwrap();
        SpawnedChild {
            events: rx,
            kill: Arc::new(move |s| k.lock().unwrap().push(s)),
        }
    }));
    let b = AgyBackend::new(o);
    let b2 = b.clone();
    let t = tokio::spawn(async move { b2.send_prompt("", "p").await });
    let (tx, kills) = srx.recv().await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(30_500)).await;
    assert!(kills.lock().unwrap().is_empty());
    tokio::time::sleep(std::time::Duration::from_millis(1_000)).await;
    assert_eq!(*kills.lock().unwrap(), vec![KillSignal::Kill]);
    tx.send(ChildEvent::Close(None)).unwrap();
    assert_eq!(t.await.unwrap().unwrap_err(), "agy exited with code null");
}
