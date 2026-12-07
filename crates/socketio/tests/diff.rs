//! One-to-one discrepancy check: every scenario in `tests/diff/scenarios.json` runs through the
//! reference JS `socket.io-client` 4.8 (`tests/diff/client.cjs`) and through this crate, against
//! the same recording `socket.io` 4.8 server (`tests/diff/server.cjs`). Compared:
//!   1. the client-observed trace (connect / connect_error / disconnect / events / acks /
//!      manager reconnect events / emit errors / final transport), per socket, in order;
//!   2. the server-observed wire trace: per engine connection the transport, handshake query,
//!      whether it upgraded, and every Engine.IO packet the client sent (minus heartbeats).
//!
//! Nondeterministic values (pids, recovery offsets) are normalized. Prints a report and fails on
//! any discrepancy. Skipped if node / the packages are missing.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use serde_json::{json, Value};
use socketio::*;
use tokio::io::{AsyncBufReadExt, BufReader};

fn node() -> String {
    let nvm = PathBuf::from(std::env::var("HOME").unwrap()).join(".nvm/versions/node/v24.12.0/bin/node");
    std::env::var("NODE").unwrap_or_else(|_| if nvm.exists() { nvm.display().to_string() } else { "node".into() })
}

fn pkg(name: &str) -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap()).join("projects/happy/node_modules").join(name)
}

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/diff")
}

// ---------------- Rust runner (mirror of client.cjs) ----------------

fn enc(d: &Data) -> Value {
    match d {
        Data::Binary(b) => json!({"$bin": base64::engine::general_purpose::STANDARD.encode(b)}),
        Data::Array(a) => Value::Array(a.iter().map(enc).collect()),
        Data::Object(o) => Value::Object(o.iter().map(|(k, v)| (k.clone(), enc(v))).collect()),
        other => other.to_json().unwrap(),
    }
}

fn dec(v: &Value) -> Data {
    match v {
        Value::Object(o) if o.contains_key("$bin") => Data::Binary(base64::engine::general_purpose::STANDARD.decode(o["$bin"].as_str().unwrap()).unwrap()),
        Value::Array(a) => Data::Array(a.iter().map(dec).collect()),
        Value::Object(o) => Data::Object(o.iter().map(|(k, v)| (k.clone(), dec(v))).collect()),
        other => Data::from(other.clone()),
    }
}

type Trace = Arc<Mutex<Vec<Value>>>;

fn count(t: &Trace, pred: &dyn Fn(&Value) -> bool) -> usize {
    t.lock().unwrap().iter().filter(|e| pred(e)).count()
}

async fn run_rust(url: &str, sc: &Value) -> Vec<Value> {
    let trace: Trace = Default::default();
    let mut manager: Option<Manager> = None;
    let mut sockets: BTreeMap<String, Socket> = BTreeMap::new();
    let autoack = sc["autoack"].as_object().cloned().unwrap_or_default();
    for (i, step) in sc["steps"].as_array().unwrap().iter().enumerate() {
        let s_name = step["s"].as_str().unwrap_or_default().to_owned();
        match step["op"].as_str().unwrap() {
            "manager" => {
                let o = &step["opts"];
                let mut mo = ManagerOptions { randomization_factor: 0.0, ..Default::default() };
                if let Some(t) = o["transports"].as_array() {
                    mo.engine.transports = t.iter().map(|x| if x == "polling" { TransportKind::Polling } else { TransportKind::Websocket }).collect();
                }
                if let Some(v) = o["reconnectionDelay"].as_u64() {
                    mo.reconnection_delay = Duration::from_millis(v);
                }
                if let Some(v) = o["reconnectionDelayMax"].as_u64() {
                    mo.reconnection_delay_max = Duration::from_millis(v);
                }
                if let Some(v) = o["reconnectionAttempts"].as_u64() {
                    mo.reconnection_attempts = Some(v as u32);
                }
                if let Some(v) = o["reconnection"].as_bool() {
                    mo.reconnection = v;
                }
                if let Some(v) = o["autoConnect"].as_bool() {
                    mo.auto_connect = v;
                }
                let m = Manager::new(url, mo);
                let mut rx = m.subscribe();
                let t = trace.clone();
                tokio::spawn(async move {
                    while let Some(e) = rx.recv().await {
                        let name = match e {
                            ManagerEvent::ReconnectAttempt(_) => "reconnect_attempt",
                            ManagerEvent::Reconnect(_) => "reconnect",
                            ManagerEvent::ReconnectFailed => "reconnect_failed",
                            ManagerEvent::ReconnectError(_) => "reconnect_error",
                            _ => continue,
                        };
                        t.lock().unwrap().push(json!({"t": "manager", "name": name}));
                    }
                });
                manager = Some(m);
            }
            "socket" => {
                let auth = match &step["auth"] {
                    Value::String(s) if s == "dynamic" => {
                        let n = Arc::new(std::sync::atomic::AtomicU64::new(0));
                        Auth::Dynamic(Arc::new(move || json!({"token": "t", "n": n.fetch_add(1, std::sync::atomic::Ordering::SeqCst)})))
                    }
                    Value::Null => Auth::None,
                    v => Auth::Static(v.clone()),
                };
                let so = SocketOptions { auth, ack_timeout: step["ackTimeout"].as_u64().map(Duration::from_millis), retries: step["retries"].as_u64().map(|r| r as u32) };
                let s = manager.as_ref().unwrap().socket(step["nsp"].as_str().unwrap_or("/"), so);
                let mut ev = s.take_events().unwrap();
                let (t, name, sock, autoack) = (trace.clone(), s_name.clone(), s.clone(), autoack.clone());
                tokio::spawn(async move {
                    while let Some(e) = ev.recv().await {
                        let entry = match e {
                            SocketEvent::Connect { .. } => json!({"t": "connect", "s": name, "recovered": sock.recovered()}),
                            SocketEvent::ConnectError { message, data } => json!({"t": "connect_error", "s": name, "message": message, "data": data.map(|d| enc(&d)).unwrap_or(Value::Null)}),
                            SocketEvent::Disconnect { reason, .. } => json!({"t": "disconnect", "s": name, "reason": reason}),
                            SocketEvent::Event { name: ev_name, args, ack } => {
                                let entry = json!({"t": "event", "s": name, "name": ev_name, "args": enc(&Data::Array(args)), "ack": ack.is_some()});
                                if let (Some(a), Some(reply)) = (ack, autoack.get(&ev_name)) {
                                    let Data::Array(r) = dec(reply) else { unreachable!() };
                                    a.send(r);
                                }
                                entry
                            }
                        };
                        t.lock().unwrap().push(entry);
                    }
                });
                sockets.insert(s_name, s);
            }
            "connect" => sockets[&s_name].connect(),
            "disconnect" => sockets[&s_name].disconnect(),
            "close_manager" => manager.as_ref().unwrap().disconnect(),
            "emit" => {
                let s = sockets[&s_name].clone();
                let args: Vec<Data> = step["args"].as_array().map(|a| a.iter().map(dec).collect()).unwrap_or_default();
                let ev = step["event"].as_str().unwrap().to_owned();
                let (volatile, timeout, ack) = (step["volatile"] == true, step["timeout"].as_u64(), step["ack"] == true);
                if ack {
                    let t = trace.clone();
                    let sn = s_name.clone();
                    tokio::spawn(async move {
                        let mut em = if volatile { s.volatile() } else { s.timeout(Duration::from_secs(3600)) };
                        if let Some(ms) = timeout {
                            em = em.timeout(Duration::from_millis(ms));
                        }
                        // Without an explicit timeout JS waits forever; mirror with no timeout.
                        let r = if timeout.is_none() && !volatile { s.emit_with_ack(&ev, args).await } else { em.emit_with_ack(&ev, args).await };
                        let entry = match r {
                            Ok(v) => json!({"t": "ack", "s": sn, "step": i, "value": v.first().map(enc).unwrap_or(Value::Null)}),
                            Err(e) => json!({"t": "ack", "s": sn, "step": i, "error": e.to_string()}),
                        };
                        t.lock().unwrap().push(entry);
                    });
                } else {
                    let r = if volatile { s.volatile().emit(&ev, args) } else { s.emit(&ev, args) };
                    if let Err(e) = r {
                        trace.lock().unwrap().push(json!({"t": "emit_error", "s": s_name, "error": e.to_string()}));
                    }
                }
            }
            "wait" => {
                let f = step["for"].as_str().unwrap();
                let (kind, name) = f.split_once(':').unwrap_or((f, ""));
                let (kind, name, sock) = (kind.to_owned(), name.to_owned(), step["s"].as_str().map(str::to_owned));
                let pred = move |e: &Value| -> bool {
                    match kind.as_str() {
                        "event" => e["t"] == "event" && e["name"] == name.as_str() && sock.as_ref().is_none_or(|s| e["s"] == s.as_str()),
                        "manager" => e["t"] == "manager" && e["name"] == name.as_str(),
                        "ack" => e["t"] == "ack" && e["step"] == name.parse::<u64>().unwrap(),
                        k => e["t"] == k && sock.as_ref().is_none_or(|s| e["s"] == s.as_str()),
                    }
                };
                let n = step["n"].as_u64().unwrap_or(1) as usize;
                let end = tokio::time::Instant::now() + Duration::from_secs(10);
                while count(&trace, &pred) < n {
                    if tokio::time::Instant::now() > end {
                        trace.lock().unwrap().push(json!({"t": "timeout", "what": f}));
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
            "sleep" => tokio::time::sleep(Duration::from_millis(step["ms"].as_u64().unwrap())).await,
            "transport" => {
                let t = manager.as_ref().unwrap().transport().map(|k| k.name());
                trace.lock().unwrap().push(json!({"t": "transport", "name": t}));
            }
            op => panic!("unknown op {op}"),
        }
    }
    tokio::time::sleep(Duration::from_millis(sc["settle"].as_u64().unwrap_or(300))).await;
    if let Some(m) = &manager {
        m.disconnect();
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let t = trace.lock().unwrap().clone();
    t
}

// ---------------- normalization + comparison ----------------

fn norm_str(s: &str) -> String {
    let mut out = s.to_owned();
    for key in ["pid", "offset", "sid"] {
        let pat = format!("\"{key}\":\"");
        let mut from = 0;
        while let Some(i) = out[from..].find(&pat) {
            let start = from + i + pat.len();
            let end = start + out[start..].find('"').unwrap_or(0);
            out.replace_range(start..end, &format!("<{key}>"));
            from = start;
        }
    }
    out
}

/// Client trace grouped by socket (in order), plus manager / misc streams.
fn group(trace: &[Value]) -> BTreeMap<String, Vec<Value>> {
    let mut g: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for e in trace {
        let mut e = e.clone();
        // Broadcasts with recovery enabled carry the offset as the last argument.
        // JS sets `socket.recovered = pid && this._pid === pid`, i.e. `undefined` when the server
        // has no recovery (the key vanishes from JSON); Rust reports `false`. Same truthiness.
        if e["t"] == "connect" && e.get("recovered").is_none() {
            e["recovered"] = json!(false);
        }
        let is_broadcast = e["t"] == "event" && matches!(e["name"].as_str(), Some("r" | "missed"));
        if is_broadcast {
            if let Some(last) = e["args"].as_array_mut().and_then(|a| a.last_mut()) {
                *last = json!("<offset>");
            }
        }
        let key = match e["t"].as_str() {
            Some("manager") => "~manager".to_owned(),
            Some("transport") | Some("timeout") => "~misc".to_owned(),
            _ => format!("socket:{}", e["s"].as_str().unwrap_or("?")),
        };
        g.entry(key).or_default().push(e);
    }
    g
}

fn norm_server(v: &Value) -> Value {
    let mut v = v.clone();
    for e in v["engines"].as_array_mut().unwrap() {
        for p in e["packets"].as_array_mut().unwrap() {
            if let Some(d) = p["data"].as_str() {
                p["data"] = json!(norm_str(d));
            }
        }
    }
    v
}

async fn start_server(mode: &str) -> (tokio::process::Child, String) {
    let mut srv = tokio::process::Command::new(node()).arg(dir().join("server.cjs")).arg(pkg("socket.io")).arg(mode).stdout(Stdio::piped()).kill_on_drop(true).spawn().expect("node");
    let mut line = String::new();
    BufReader::new(srv.stdout.take().unwrap()).read_line(&mut line).await.unwrap();
    (srv, format!("http://127.0.0.1:{}", line.trim()))
}

async fn trace_of(url: &str) -> Value {
    reqwest::get(format!("{url}/__trace")).await.unwrap().json().await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn js_vs_rust_one_to_one() {
    if !pkg("socket.io").exists() || !pkg("socket.io-client").exists() {
        eprintln!("skipping: socket.io / socket.io-client packages missing");
        return;
    }
    let scenarios: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(dir().join("scenarios.json")).unwrap()).unwrap();
    let only = std::env::var("DIFF_ONLY").ok();
    let mut report = Vec::new();
    let mut failures = 0;
    for sc in &scenarios {
        let name = sc["name"].as_str().unwrap();
        if only.as_deref().is_some_and(|o| o != name) {
            continue;
        }
        let mode = sc["server"].as_str().unwrap_or("plain");
        // Fresh server per run: socket.io ack ids and other counters are server-global.
        let (_srv, url) = start_server(mode).await;
        let out = tokio::process::Command::new(node()).arg(dir().join("client.cjs")).arg(pkg("socket.io-client")).arg(&url).arg(sc.to_string()).output().await.unwrap();
        let js: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{name}: js runner: {e}\n{}", String::from_utf8_lossy(&out.stderr)));
        tokio::time::sleep(Duration::from_millis(200)).await;
        let js_srv = norm_server(&trace_of(&url).await);
        let (_srv2, url) = start_server(mode).await;
        let rs = run_rust(&url, sc).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let rs_srv = norm_server(&trace_of(&url).await);

        let (gj, gr) = (group(&js), group(&rs));
        let mut diffs = Vec::new();
        for k in gj.keys().chain(gr.keys().filter(|k| !gj.contains_key(*k))) {
            let (a, b) = (gj.get(k).cloned().unwrap_or_default(), gr.get(k).cloned().unwrap_or_default());
            if a != b {
                diffs.push(format!("  client {k}:\n    js  : {}\n    rust: {}", Value::Array(a), Value::Array(b)));
            }
        }
        if js_srv != rs_srv {
            diffs.push(format!("  server wire:\n    js  : {js_srv}\n    rust: {rs_srv}"));
        }
        let packets: usize = js_srv["engines"].as_array().unwrap().iter().map(|e| e["packets"].as_array().unwrap().len()).sum();
        let status = if diffs.is_empty() { "MATCH" } else { "DIFF " };
        report.push(format!("{status} {name:45} client events: {:3}  engines: {}  wire packets: {packets}", js.len(), js_srv["engines"].as_array().unwrap().len()));
        if !diffs.is_empty() {
            failures += 1;
            report.push(diffs.join("\n"));
        }
    }
    eprintln!("\n=== socket.io JS vs Rust discrepancy report ===\n{}\n", report.join("\n"));
    assert_eq!(failures, 0, "{failures} scenario(s) differ (see report)");
}
