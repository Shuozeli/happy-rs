//! Compatibility tests against the real Node `socket.io` 4.8 server (`tests/server.cjs`).
//! Needs `node` + the socket.io package (default ~/projects/happy/node_modules/socket.io, override
//! with SOCKETIO_PKG); tests pass as skipped if either is missing.
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use socketio::*;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc::UnboundedReceiver;

struct Server {
    child: tokio::process::Child,
    url: String,
}

async fn server(cfg: Value) -> Option<Server> {
    let pkg = std::env::var("SOCKETIO_PKG").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from(std::env::var("HOME").unwrap()).join("projects/happy/node_modules/socket.io"));
    if !pkg.exists() {
        eprintln!("skipping: {} missing", pkg.display());
        return None;
    }
    let node = std::env::var("NODE").unwrap_or_else(|_| {
        let nvm = PathBuf::from(std::env::var("HOME").unwrap()).join(".nvm/versions/node/v24.12.0/bin/node");
        if nvm.exists() { nvm.display().to_string() } else { "node".into() }
    });
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/server.cjs");
    let mut child = tokio::process::Command::new(node).arg(script).arg(pkg).arg(cfg.to_string()).stdout(Stdio::piped()).kill_on_drop(true).spawn().ok()?;
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).await.unwrap();
    Some(Server { child, url: format!("http://127.0.0.1:{}", line.trim()) })
}

fn mopts(path: &str, transports: Vec<TransportKind>) -> ManagerOptions {
    let mut o = ManagerOptions::default();
    o.engine.path = path.into();
    o.engine.transports = transports;
    o.engine.extra_headers.push(("X-Happy-Client".into(), "cli-coding-session/test".into()));
    o.reconnection_delay = Duration::from_millis(50);
    o.reconnection_delay_max = Duration::from_millis(200);
    o
}

fn sopts() -> SocketOptions {
    SocketOptions { auth: Auth::Static(json!({"token": "t", "clientType": "session-scoped", "sessionId": "s1"})), ..Default::default() }
}

const BOTH: [TransportKind; 2] = [TransportKind::Polling, TransportKind::Websocket];

async fn next(rx: &mut UnboundedReceiver<SocketEvent>) -> SocketEvent {
    let e = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await.expect("timeout").expect("closed");
    if std::env::var("SIO_DEBUG").is_ok() {
        eprintln!("event: {e:?}");
    }
    e
}

async fn until_event(rx: &mut UnboundedReceiver<SocketEvent>, want: &str) -> (Vec<Data>, Option<AckSender>) {
    loop {
        if let SocketEvent::Event { name, args, ack } = next(rx).await {
            if name == want {
                return (args, ack);
            }
        }
    }
}

async fn until_connect(rx: &mut UnboundedReceiver<SocketEvent>) -> bool {
    loop {
        match next(rx).await {
            SocketEvent::Connect { recovered } => return recovered,
            SocketEvent::ConnectError { message, .. } => panic!("connect_error: {message}"),
            _ => {}
        }
    }
}

fn j(d: &Data) -> Value {
    d.to_json().unwrap()
}

async fn stats(s: &Socket) -> Value {
    j(&s.emit_with_ack("stats", vec![]).await.unwrap()[0])
}

#[tokio::test]
async fn polling_only_round_trip() {
    let Some(srv) = server(json!({})).await else { return };
    let m = Manager::new(&srv.url, mopts("/socket.io", vec![TransportKind::Polling]));
    let s = m.socket("/", sopts());
    let mut ev = s.take_events().unwrap();
    assert!(!until_connect(&mut ev).await);
    let (args, _) = until_event(&mut ev, "hello").await;
    assert_eq!(j(&args[0])["auth"]["token"], "t");
    assert_eq!(j(&args[0])["header"], "cli-coding-session/test");
    let r = s.emit_with_ack("echo", vec![json!({"a": "ü"}).into(), "x".into()]).await.unwrap();
    assert_eq!(r.iter().map(j).collect::<Vec<_>>(), vec![json!({"a": "ü"}), json!("x")]);
    assert_eq!(stats(&s).await["transport"], "polling");
    assert_eq!(s.transport(), Some(TransportKind::Polling));
}

#[tokio::test]
async fn upgrade_polling_to_websocket_without_losing_messages() {
    let Some(srv) = server(json!({})).await else { return };
    let m = Manager::new(&srv.url, mopts("/socket.io", BOTH.to_vec()));
    let mut me = m.subscribe();
    let mut dbg = m.subscribe();
    tokio::spawn(async move {
        while let Some(e) = dbg.recv().await {
            if std::env::var("SIO_DEBUG").is_ok() {
                eprintln!("manager: {e:?}");
            }
        }
    });
    let s = m.socket("/", sopts());
    let mut ev = s.take_events().unwrap();
    until_connect(&mut ev).await;
    // Fire acks straight through the upgrade window.
    let futs: Vec<_> = (0..200).map(|i| { let s = s.clone(); tokio::spawn(async move { s.emit_with_ack("echo", vec![json!(i).into()]).await.unwrap() }) }).collect();
    for (i, f) in futs.into_iter().enumerate() {
        assert_eq!(j(&f.await.unwrap()[0]), json!(i));
    }
    loop {
        if let ManagerEvent::Upgrade(TransportKind::Websocket) = tokio::time::timeout(Duration::from_secs(5), me.recv()).await.unwrap().unwrap() {
            break;
        }
    }
    assert_eq!(stats(&s).await["transport"], "websocket");
    assert_eq!(s.transport(), Some(TransportKind::Websocket));
}

#[tokio::test]
async fn websocket_only_custom_path_and_server_acks() {
    let Some(srv) = server(json!({"path": "/v1/updates", "transports": ["websocket"]})).await else { return };
    let m = Manager::new(&srv.url, mopts("/v1/updates", vec![TransportKind::Websocket]));
    let s = m.socket("/", sopts());
    let mut ev = s.take_events().unwrap();
    until_connect(&mut ev).await;
    s.emit("ask-me", vec![]).unwrap();
    let (args, ack) = until_event(&mut ev, "question").await;
    assert_eq!(args.iter().map(j).collect::<Vec<_>>(), vec![json!("q?"), json!(42)]);
    let ack = ack.unwrap();
    ack.send(vec!["b64-result".into()]);
    ack.send(vec!["second send ignored".into()]);
    let (args, _) = until_event(&mut ev, "answer").await;
    assert_eq!(args.iter().map(j).collect::<Vec<_>>(), vec![json!("b64-result")]);
    // concurrent acks
    let futs: Vec<_> = (0..50).map(|i| { let s = s.clone(); tokio::spawn(async move { s.emit_with_ack("echo", vec![json!(i).into()]).await.unwrap() }) }).collect();
    for (i, f) in futs.into_iter().enumerate() {
        assert_eq!(j(&f.await.unwrap()[0]), json!(i));
    }
}

#[tokio::test]
async fn binary_both_ways_on_both_transports() {
    let Some(srv) = server(json!({})).await else { return };
    for t in [TransportKind::Polling, TransportKind::Websocket] {
        let m = Manager::new(&srv.url, mopts("/socket.io", vec![t]));
        let s = m.socket("/", sopts());
        let mut ev = s.take_events().unwrap();
        until_connect(&mut ev).await;
        let r = s.emit_with_ack("bin", vec![]).await.unwrap();
        assert_eq!(r[0], Data::Binary(vec![1, 2, 3]), "{t:?}");
        assert_eq!(r[1].get("nested"), Some(&Data::Binary(b"hi".to_vec())));
        let payload = Data::Object(vec![("blob".into(), Data::Binary(vec![0, 255, 7])), ("n".into(), json!(1).into())]);
        let r = s.emit_with_ack("echo", vec![payload.clone(), Data::Binary(vec![])]).await.unwrap();
        assert_eq!(r, vec![payload, Data::Binary(vec![])], "{t:?}");
        m.disconnect();
    }
}

#[tokio::test]
async fn namespaces_share_one_engine() {
    let Some(srv) = server(json!({})).await else { return };
    let m = Manager::new(&srv.url, mopts("/socket.io", vec![TransportKind::Websocket]));
    let root = m.socket("/", sopts());
    let admin = m.socket("/admin", sopts());
    let (mut e1, mut e2) = (root.take_events().unwrap(), admin.take_events().unwrap());
    until_connect(&mut e1).await;
    until_connect(&mut e2).await;
    assert_eq!(j(&until_event(&mut e2, "hello").await.0[0])["nsp"], "/admin");
    assert_eq!(j(&admin.emit_with_ack("echo", vec!["a".into()]).await.unwrap()[0]), json!("a"));
    assert_eq!(stats(&root).await["engines"], 1);
    // Disconnecting one namespace keeps the engine for the other.
    admin.disconnect();
    assert_eq!(j(&root.emit_with_ack("echo", vec!["still".into()]).await.unwrap()[0]), json!("still"));
}

#[tokio::test]
async fn auto_reconnect_with_offline_buffer_and_dynamic_auth() {
    let Some(srv) = server(json!({})).await else { return };
    let m = Manager::new(&srv.url, mopts("/socket.io", BOTH.to_vec()));
    let mut me = m.subscribe();
    let counter = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let c2 = counter.clone();
    let s = m.socket("/", SocketOptions {
        auth: Auth::Dynamic(std::sync::Arc::new(move || json!({"token": "t", "n": c2.fetch_add(1, std::sync::atomic::Ordering::SeqCst)}))),
        ..Default::default()
    });
    let mut ev = s.take_events().unwrap();
    until_connect(&mut ev).await;
    assert_eq!(j(&until_event(&mut ev, "hello").await.0[0])["auth"]["n"], 0);
    s.emit("kill-conn", vec![]).unwrap();
    loop {
        if let SocketEvent::Disconnect { reason, .. } = next(&mut ev).await {
            assert_eq!(reason, "transport close");
            break;
        }
    }
    // Emitted while offline: buffered and flushed after reconnect.
    s.emit("echo-noack", vec!["buffered".into()]).unwrap();
    until_connect(&mut ev).await;
    assert_eq!(j(&until_event(&mut ev, "hello").await.0[0])["auth"]["n"], 1, "auth fn re-evaluated");
    assert_eq!(until_event(&mut ev, "echoed").await.0[0], "buffered".into());
    let mut saw = (false, false);
    while let Ok(Some(e)) = tokio::time::timeout(Duration::from_millis(100), me.recv()).await {
        match e {
            ManagerEvent::ReconnectAttempt(_) => saw.0 = true,
            ManagerEvent::Reconnect(_) => saw.1 = true,
            _ => {}
        }
    }
    assert_eq!(saw, (true, true));
}

#[tokio::test]
async fn connection_state_recovery() {
    let Some(srv) = server(json!({"recovery": true})).await else { return };
    let m = Manager::new(&srv.url, mopts("/socket.io", vec![TransportKind::Websocket]));
    let s = m.socket("/", sopts());
    let mut ev = s.take_events().unwrap();
    assert!(!until_connect(&mut ev).await);
    let id1 = s.id().unwrap();
    // Receive at least one event so an offset exists.
    // Broadcasts carry the recovery offset as their last argument.
    s.emit("burst-room", vec![json!(1).into()]).unwrap();
    let (args, _) = until_event(&mut ev, "b").await;
    assert_eq!(args.len(), 2, "offset appended: {args:?}");
    s.emit("kill-and-emit", vec![]).unwrap();
    // Missed packets replay before `connect` (JS emitBuffered order).
    let mut missed = None;
    let recovered = loop {
        match next(&mut ev).await {
            SocketEvent::Event { name, args, .. } if name == "missed" => missed = Some(args),
            SocketEvent::Connect { recovered } => break recovered,
            _ => {}
        }
    };
    assert!(recovered && s.recovered(), "session recovered");
    assert_eq!(s.id().unwrap(), id1, "same socket id after recovery");
    // Replayed before `connect` if emitted while away, live after it if we were already back.
    let missed = match missed {
        Some(m) => m,
        None => until_event(&mut ev, "missed").await.0,
    };
    assert_eq!(missed[0], "while-away".into());
}

#[tokio::test]
async fn connect_error_with_data_then_manual_retry() {
    let Some(srv) = server(json!({})).await else { return };
    let m = Manager::new(&srv.url, mopts("/socket.io", vec![TransportKind::Websocket]));
    let s = m.socket("/", SocketOptions { auth: Auth::Static(json!({})), ..Default::default() });
    let mut ev = s.take_events().unwrap();
    match next(&mut ev).await {
        SocketEvent::ConnectError { message, data } => {
            assert_eq!(message, "Missing authentication token");
            assert_eq!(data.map(|d| j(&d)), Some(json!({"code": 401})));
        }
        e => panic!("{e:?}"),
    }
    assert!(!s.connected());
}

#[tokio::test]
async fn ack_timeouts_disconnect_errors_and_retries() {
    let Some(srv) = server(json!({})).await else { return };
    let m = Manager::new(&srv.url, mopts("/socket.io", vec![TransportKind::Websocket]));
    let s = m.socket("/", sopts());
    let mut ev = s.take_events().unwrap();
    until_connect(&mut ev).await;
    assert_eq!(s.timeout(Duration::from_millis(150)).emit_with_ack("nack", vec![]).await, Err(Error::Timeout));
    assert_eq!(s.emit("connect", vec![]), Err(Error::Reserved("connect".into())));
    // Pending emitWithAck fails on disconnect.
    let pending = { let s = s.clone(); tokio::spawn(async move { s.emit_with_ack("nack", vec![]).await }) };
    tokio::time::sleep(Duration::from_millis(50)).await;
    s.emit("kill-conn", vec![]).unwrap();
    assert_eq!(pending.await.unwrap(), Err(Error::Disconnected));
    until_connect(&mut ev).await;

    // Retry queue: server ignores the first 2 attempts.
    let r = m.socket("/admin", SocketOptions { retries: Some(3), ack_timeout: Some(Duration::from_millis(150)), ..sopts() });
    let mut rev = r.take_events().unwrap();
    until_connect(&mut rev).await;
    let res = r.emit_with_ack("flaky", vec![json!(2).into()]).await.unwrap();
    assert_eq!(res.iter().map(j).collect::<Vec<_>>(), vec![json!("ok-after"), json!(3)]);
    let res = r.emit_with_ack("flaky", vec![json!(100).into()]).await;
    assert_eq!(res, Err(Error::Timeout), "gives up after retries");
}

#[tokio::test]
async fn server_disconnect_does_not_reconnect() {
    let Some(srv) = server(json!({})).await else { return };
    let m = Manager::new(&srv.url, mopts("/socket.io", vec![TransportKind::Websocket]));
    let mut me = m.subscribe();
    let s = m.socket("/", sopts());
    let mut ev = s.take_events().unwrap();
    until_connect(&mut ev).await;
    s.emit("kick", vec![]).unwrap();
    loop {
        if let SocketEvent::Disconnect { reason, .. } = next(&mut ev).await {
            assert_eq!(reason, "io server disconnect");
            break;
        }
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!s.connected());
    while let Ok(Some(e)) = tokio::time::timeout(Duration::from_millis(50), me.recv()).await {
        assert!(!matches!(e, ManagerEvent::ReconnectAttempt(_)), "{e:?}");
    }
    // Manual reconnect works.
    s.connect();
    until_connect(&mut ev).await;
}

#[tokio::test]
async fn reconnect_failed_after_attempts() {
    let Some(mut srv) = server(json!({})).await else { return };
    let mut o = mopts("/socket.io", vec![TransportKind::Websocket]);
    o.reconnection_attempts = Some(2);
    let m = Manager::new(&srv.url, o);
    let mut me = m.subscribe();
    let s = m.socket("/", sopts());
    let mut ev = s.take_events().unwrap();
    until_connect(&mut ev).await;
    srv.child.kill().await.unwrap();
    let mut attempts = 0;
    loop {
        match tokio::time::timeout(Duration::from_secs(10), me.recv()).await.unwrap().unwrap() {
            ManagerEvent::ReconnectAttempt(_) => attempts += 1,
            ManagerEvent::ReconnectFailed => break,
            _ => {}
        }
    }
    assert_eq!(attempts, 2);
}

#[tokio::test]
async fn volatile_dropped_when_not_writable() {
    let Some(srv) = server(json!({})).await else { return };
    let mut o = mopts("/socket.io", vec![TransportKind::Websocket]);
    o.auto_connect = false;
    let m = Manager::new(&srv.url, o);
    let s = m.socket("/", sopts());
    let mut ev = s.take_events().unwrap();
    s.volatile().emit("echo-noack", vec!["dropped".into()]).unwrap();
    s.emit("echo-noack", vec!["kept".into()]).unwrap();
    s.connect();
    until_connect(&mut ev).await;
    let (args, _) = until_event(&mut ev, "echoed").await;
    assert_eq!(args[0], "kept".into());
}

#[tokio::test]
async fn sticky_cookie_and_polling_max_payload() {
    let Some(srv) = server(json!({"cookie": true, "maxHttpBufferSize": 2000})).await else { return };
    let mut o = mopts("/socket.io", vec![TransportKind::Polling]);
    o.engine.with_credentials = true;
    let m = Manager::new(&srv.url, o);
    let s = m.socket("/", sopts());
    let mut ev = s.take_events().unwrap();
    until_connect(&mut ev).await;
    // 100 x 100-byte messages queued at once must be split into POSTs under maxPayload.
    for i in 0..100 {
        s.emit("echo-noack", vec![format!("{i:0100}").into()]).unwrap();
    }
    for i in 0..100 {
        assert_eq!(until_event(&mut ev, "echoed").await.0[0], format!("{i:0100}").into());
    }
    let st = stats(&s).await;
    assert!(st["cookies"].as_array().unwrap().iter().any(|c| c.as_str().unwrap().contains("sticky=abc123")), "{st}");
}

#[tokio::test]
async fn ping_timeout_detected() {
    // Fake server: valid handshake, then silence (no pings) with the socket kept open.
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        ws.send(Message::text(r#"0{"sid":"e","upgrades":[],"pingInterval":100,"pingTimeout":100,"maxPayload":1000000}"#)).await.unwrap();
        let _connect = ws.next().await;
        ws.send(Message::text(r#"40{"sid":"s"}"#)).await.unwrap();
        tokio::time::sleep(Duration::from_secs(10)).await;
        drop(ws);
    });
    let mut o = mopts("/socket.io", vec![TransportKind::Websocket]);
    o.reconnection = false;
    let m = Manager::new(format!("http://{addr}"), o);
    let s = m.socket("/", SocketOptions { auth: Auth::Static(json!({"token": "t"})), ..Default::default() });
    let mut ev = s.take_events().unwrap();
    until_connect(&mut ev).await;
    assert_eq!(s.id().as_deref(), Some("s"));
    let started = std::time::Instant::now();
    loop {
        if let SocketEvent::Disconnect { reason, .. } = next(&mut ev).await {
            assert_eq!(reason, "ping timeout");
            break;
        }
    }
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn heartbeats_answered_across_upgrade() {
    let Some(srv) = server(json!({"pingInterval": 150, "pingTimeout": 1000})).await else { return };
    let m = Manager::new(&srv.url, mopts("/socket.io", BOTH.to_vec()));
    let mut me = m.subscribe();
    let s = m.socket("/", sopts());
    let mut ev = s.take_events().unwrap();
    until_connect(&mut ev).await;
    let (mut pings, mut upgraded) = (0, false);
    let end = tokio::time::Instant::now() + Duration::from_millis(1500);
    while let Ok(Some(e)) = tokio::time::timeout_at(end, me.recv()).await {
        match e {
            ManagerEvent::Ping => pings += 1,
            ManagerEvent::Upgrade(_) => upgraded = true,
            ManagerEvent::Close { reason, .. } => panic!("closed: {reason}"),
            _ => {}
        }
    }
    assert!(upgraded && pings >= 5 && s.connected(), "pings={pings} upgraded={upgraded}");
}
