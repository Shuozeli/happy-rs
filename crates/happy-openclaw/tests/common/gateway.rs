//! Scripted fake OpenClaw gateway (WebSocket), the Rust twin of `startGateway` in
//! `tests/golden/gen.mts`: on connect it sends `script.challenge`; every client frame is
//! recorded; each `req` gets the next queued response for its method (`script.responses[method]`,
//! the last one repeating; default `{ok: true, payload: {}}`) followed by the next batch of
//! `script.after[method]` frames (objects are JSON-encoded, strings sent raw).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

#[derive(Default)]
struct State {
    responses: HashMap<String, VecDeque<Value>>,
    after: HashMap<String, VecDeque<Vec<Value>>>,
}

#[allow(dead_code)]
pub struct FakeGateway {
    pub url: String,
    pub frames: Arc<Mutex<Vec<Value>>>,
    /// Push a frame to every connected client.
    pushers: Arc<Mutex<Vec<mpsc::UnboundedSender<Option<String>>>>>,
    tasks: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
}

#[allow(dead_code)]
impl FakeGateway {
    pub async fn start(script: &Value) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let mut st = State::default();
        if let Some(r) = script["responses"].as_object() {
            for (k, v) in r {
                st.responses
                    .insert(k.clone(), v.as_array().unwrap().iter().cloned().collect());
            }
        }
        if let Some(a) = script["after"].as_object() {
            for (k, v) in a {
                st.after.insert(
                    k.clone(),
                    v.as_array()
                        .unwrap()
                        .iter()
                        .map(|b| b.as_array().unwrap().clone())
                        .collect(),
                );
            }
        }
        let st = Arc::new(Mutex::new(st));
        let frames = Arc::new(Mutex::new(Vec::new()));
        let pushers: Arc<Mutex<Vec<mpsc::UnboundedSender<Option<String>>>>> = Default::default();
        let tasks: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>> = Default::default();
        let challenge = script["challenge"].to_string();
        let (f2, p2, t2) = (frames.clone(), pushers.clone(), tasks.clone());
        let accept = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let (st, frames, challenge) = (st.clone(), f2.clone(), challenge.clone());
                let (ptx, mut prx) = mpsc::unbounded_channel::<Option<String>>();
                p2.lock().unwrap().push(ptx);
                let conn = tokio::spawn(async move {
                    let Ok(ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    let (mut sink, mut stream) = ws.split();
                    let _ = sink.send(Message::text(challenge)).await;
                    loop {
                        tokio::select! {
                            p = prx.recv() => match p {
                                Some(Some(t)) => { let _ = sink.send(Message::text(t)).await; }
                                _ => { let _ = sink.close().await; return; }
                            },
                            m = stream.next() => {
                                let Some(Ok(m)) = m else { return };
                                let Message::Text(t) = m else { continue };
                                let f: Value = serde_json::from_str(t.as_str()).unwrap();
                                frames.lock().unwrap().push(f.clone());
                                if f["type"] != "req" {
                                    continue;
                                }
                                let method = f["method"].as_str().unwrap_or_default().to_owned();
                                let (resp, push) = {
                                    let mut s = st.lock().unwrap();
                                    let resp = match s.responses.get_mut(&method) {
                                        Some(q) if q.len() > 1 => q.pop_front().unwrap(),
                                        Some(q) if q.len() == 1 => q[0].clone(),
                                        _ => json!({"ok": true, "payload": {}}),
                                    };
                                    let push = s.after.get_mut(&method).and_then(|q| q.pop_front()).unwrap_or_default();
                                    (resp, push)
                                };
                                let mut r = json!({"type": "res", "id": f["id"]});
                                for (k, v) in resp.as_object().unwrap() {
                                    r[k] = v.clone();
                                }
                                let _ = sink.send(Message::text(r.to_string())).await;
                                for fr in push {
                                    let text = match fr { Value::String(s) => s, v => v.to_string() };
                                    let _ = sink.send(Message::text(text)).await;
                                }
                            }
                        }
                    }
                });
                t2.lock().unwrap().push(conn);
            }
        });
        tasks.lock().unwrap().push(accept);
        Self {
            url,
            frames,
            pushers,
            tasks,
        }
    }

    pub fn frames(&self) -> Vec<Value> {
        self.frames.lock().unwrap().clone()
    }

    /// Send a frame to all connected clients.
    pub fn push(&self, frame: &Value) {
        for p in self.pushers.lock().unwrap().iter() {
            let _ = p.send(Some(frame.to_string()));
        }
    }

    /// Close every client connection (the gateway keeps accepting).
    pub fn drop_clients(&self) {
        for p in self.pushers.lock().unwrap().drain(..) {
            let _ = p.send(None);
        }
    }

    pub fn close(&self) {
        for t in self.tasks.lock().unwrap().drain(..) {
            t.abort();
        }
    }
}

impl Drop for FakeGateway {
    fn drop(&mut self) {
        self.close();
    }
}
