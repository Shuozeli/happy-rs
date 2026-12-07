//! cargo run -p socketio --example relay_ping [server_url]
//! Connects to the Happy relay as a user-scoped client using ~/.happy/access.key (websocket only,
//! like happy-cli), calls the `ping` ack handler, listens for 20s, prints counts only.
use std::time::{Duration, Instant};

use socketio::*;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let url = std::env::args().nth(1).unwrap_or_else(|| "https://api.cluster-fluster.com".into());
    let home = std::env::var("HOME").unwrap();
    let key: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(format!("{home}/.happy/access.key")).unwrap()).unwrap();
    for transports in [vec![TransportKind::Websocket], vec![TransportKind::Polling, TransportKind::Websocket]] {
        let mut o = ManagerOptions::default();
        o.engine.path = "/v1/updates".into();
        o.engine.transports = transports.clone();
        let m = Manager::new(&url, o);
        let mut me = m.subscribe();
        let s = m.socket("/", SocketOptions {
            auth: Auth::Static(serde_json::json!({"token": key["token"], "clientType": "user-scoped", "happyClient": "happy-rs/socketio-test"})),
            ..Default::default()
        });
        let mut ev = s.take_events().unwrap();
        let t = Instant::now();
        loop {
            match ev.recv().await.unwrap() {
                SocketEvent::Connect { .. } => break,
                SocketEvent::ConnectError { message, .. } => panic!("{message}"),
                _ => {}
            }
        }
        println!("[{transports:?}] connected in {:?}", t.elapsed());
        let t = Instant::now();
        let r = s.timeout(Duration::from_secs(10)).emit_with_ack("ping", vec![]).await;
        println!("  ping ack {:?} in {:?}", r.map(|v| v.len()), t.elapsed());
        let end = tokio::time::sleep(Duration::from_secs(20));
        tokio::pin!(end);
        let (mut n, mut pings, mut upgraded) = (0, 0, false);
        loop {
            tokio::select! {
                e = ev.recv() => match e {
                    Some(SocketEvent::Event { .. }) => n += 1,
                    Some(SocketEvent::Disconnect { reason, .. }) => { println!("  disconnected: {reason}"); break; }
                    _ => {}
                },
                e = me.recv() => match e {
                    Some(ManagerEvent::Ping) => pings += 1,
                    Some(ManagerEvent::Upgrade(_)) => upgraded = true,
                    _ => {}
                },
                _ = &mut end => break,
            }
        }
        println!("  after 20s: connected={} transport={:?} upgraded={upgraded} server_pings={pings} events={n}", s.connected(), s.transport());
        m.disconnect();
    }
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    println!("{}", status.lines().filter(|l| l.starts_with("VmHWM")).collect::<String>());
}
