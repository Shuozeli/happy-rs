//! The JSON-RPC 2.0 over newline-delimited JSON subset of `@agentclientprotocol/sdk`'s
//! `Connection` / `ndJsonStream` that a client needs.
//!
//! - Outgoing requests get ids `0, 1, 2, ...`; a response resolves with `result` or rejects with
//!   the raw `error` object (TS rejects with the plain object, not an `Error`).
//! - Incoming lines are processed strictly in order. Notifications are handled synchronously
//!   (like the SDK, whose handlers run before the next line is read); incoming requests run
//!   concurrently and their responses are written when ready.
//! - Unparseable lines are logged and skipped. When the stream ends, pending requests fail with
//!   [`AcpError::ConnectionClosed`] (the TS SDK leaves them pending forever; see the crate docs).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

/// A failed ACP call.
#[derive(Debug, Clone, PartialEq)]
pub enum AcpError {
    /// JSON-RPC error object from the agent (`{code, message, data?}`).
    Rpc {
        code: i64,
        message: String,
        data: Option<Value>,
    },
    /// A JS `Error` (timeouts, spawn failures, "Session not started", ...). `code` mirrors
    /// `NodeJS.ErrnoException.code` for spawn errors (`ENOENT`, `EACCES`).
    Error {
        message: String,
        code: Option<String>,
    },
    ConnectionClosed,
}

impl AcpError {
    pub fn msg(m: impl Into<String>) -> Self {
        AcpError::Error {
            message: m.into(),
            code: None,
        }
    }

    /// `error.message` (also present on RPC error objects).
    pub fn message(&self) -> String {
        match self {
            AcpError::Rpc { message, .. } | AcpError::Error { message, .. } => message.clone(),
            AcpError::ConnectionClosed => "ACP connection closed".into(),
        }
    }

    /// The thrown value as JSON (`{code, message, data}` for RPC errors).
    pub fn to_value(&self) -> Value {
        match self {
            AcpError::Rpc {
                code,
                message,
                data,
            } => {
                let mut v = json!({"code": code, "message": message});
                if let Some(d) = data {
                    v["data"] = d.clone();
                }
                v
            }
            other => json!({"message": other.message()}),
        }
    }

    pub fn is_error_instance(&self) -> bool {
        !matches!(self, AcpError::Rpc { .. })
    }
}

impl std::fmt::Display for AcpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AcpError::Rpc { .. } => {
                f.write_str(&serde_json::to_string(&self.to_value()).unwrap_or_default())
            }
            other => f.write_str(&other.message()),
        }
    }
}

impl std::error::Error for AcpError {}

/// JSON-RPC error returned by a local request handler.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn method_not_found(method: &str) -> Self {
        Self {
            code: -32601,
            message: format!("\"Method not found\": {method}"),
            data: Some(json!({"method": method})),
        }
    }
    pub fn invalid_params(details: impl Into<String>) -> Self {
        Self {
            code: -32602,
            message: "Invalid params".into(),
            data: Some(json!({"details": details.into()})),
        }
    }
    pub fn internal(details: impl Into<String>) -> Self {
        Self {
            code: -32603,
            message: "Internal error".into(),
            data: Some(json!({"details": details.into()})),
        }
    }
}

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// The client side (`Client` in the SDK).
pub trait IncomingHandler: Send + Sync + 'static {
    fn on_notification(&self, method: &str, params: Value);
    fn on_request(&self, method: &str, params: Value) -> BoxFuture<Result<Value, RpcError>>;
}

type Pending = Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Value, AcpError>>>>>;

/// One ACP connection. Cheap to clone.
#[derive(Clone)]
pub struct Connection {
    out: mpsc::UnboundedSender<(String, Option<oneshot::Sender<()>>)>,
    pending: Pending,
    next_id: Arc<AtomicI64>,
    closed: Arc<AtomicBool>,
}

impl Connection {
    /// Starts the writer; feed incoming (already filtered) lines with the returned [`LineSink`].
    pub fn new<W: AsyncWrite + Unpin + Send + 'static>(
        mut writer: W,
        handler: Arc<dyn IncomingHandler>,
    ) -> (Self, LineSink) {
        let (tx, mut rx) = mpsc::unbounded_channel::<(String, Option<oneshot::Sender<()>>)>();
        tokio::spawn(async move {
            while let Some((line, done)) = rx.recv().await {
                if writer.write_all(line.as_bytes()).await.is_err() || writer.flush().await.is_err()
                {
                    crate::debug!("[AcpBackend] Error writing to stdin");
                }
                if let Some(d) = done {
                    let _ = d.send(());
                }
            }
            let _ = writer.shutdown().await;
        });
        let conn = Self {
            out: tx,
            pending: Default::default(),
            next_id: Default::default(),
            closed: Default::default(),
        };
        let sink = LineSink {
            conn: conn.clone(),
            handler,
            buf: String::new(),
        };
        (conn, sink)
    }

    fn send(&self, msg: &Value) {
        self.send_with(msg, None);
    }

    fn send_with(&self, msg: &Value, done: Option<oneshot::Sender<()>>) {
        let mut s = serde_json::to_string(msg).unwrap_or_default();
        s.push('\n');
        let _ = self.out.send((s, done));
    }

    /// `sendRequest`.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, AcpError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(AcpError::ConnectionClosed);
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        rx.await.unwrap_or(Err(AcpError::ConnectionClosed))
    }

    /// `sendNotification`: resolves once the line was written to the agent.
    pub async fn notify(&self, method: &str, params: Value) {
        let (tx, rx) = oneshot::channel();
        self.send_with(
            &json!({"jsonrpc": "2.0", "method": method, "params": params}),
            Some(tx),
        );
        let _ = rx.await;
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Stop writing (closes the agent's stdin once queued lines are flushed).
    pub fn close_output(&self) {
        // Dropping all senders ends the writer task; clones may still exist, so send nothing more.
        self.closed.store(true, Ordering::SeqCst);
    }

    fn fail_pending(&self) {
        self.closed.store(true, Ordering::SeqCst);
        for (_, tx) in self.pending.lock().unwrap().drain() {
            let _ = tx.send(Err(AcpError::ConnectionClosed));
        }
    }
}

/// `ndJsonStream` readable side + `Connection.#receive`.
pub struct LineSink {
    conn: Connection,
    handler: Arc<dyn IncomingHandler>,
    buf: String,
}

impl LineSink {
    /// Feed one complete line (without the trailing newline).
    pub fn line(&mut self, line: &str) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                crate::debug!("[AcpBackend] Failed to parse JSON message: {trimmed} {e}");
                return;
            }
        };
        self.process(msg);
    }

    /// Feed raw text chunks (split on `\n`, remainder buffered).
    pub fn chunk(&mut self, text: &str) {
        self.buf.push_str(text);
        while let Some(i) = self.buf.find('\n') {
            let line: String = self.buf.drain(..=i).collect();
            self.line(&line[..line.len() - 1]);
        }
    }

    fn process(&self, msg: Value) {
        let Value::Object(m) = &msg else {
            crate::debug!("[AcpBackend] Invalid message {msg}");
            return;
        };
        let method = m.get("method").and_then(Value::as_str);
        let has_id = m.contains_key("id");
        match (method, has_id) {
            (Some(method), true) => {
                let id = m["id"].clone();
                let fut = self
                    .handler
                    .on_request(method, m.get("params").cloned().unwrap_or(Value::Null));
                let conn = self.conn.clone();
                tokio::spawn(async move {
                    let resp = match fut.await {
                        Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
                        Err(e) => {
                            let mut err = json!({"code": e.code, "message": e.message});
                            if let Some(d) = e.data {
                                err["data"] = d;
                            }
                            json!({"jsonrpc": "2.0", "id": id, "error": err})
                        }
                    };
                    conn.send(&resp);
                });
            }
            (Some(method), false) => self
                .handler
                .on_notification(method, m.get("params").cloned().unwrap_or(Value::Null)),
            (None, true) => {
                let Some(id) = m["id"].as_i64() else {
                    crate::debug!("[AcpBackend] Got response to unknown request {}", m["id"]);
                    return;
                };
                let Some(tx) = self.conn.pending.lock().unwrap().remove(&id) else {
                    crate::debug!("[AcpBackend] Got response to unknown request {id}");
                    return;
                };
                if let Some(r) = m.get("result") {
                    let _ = tx.send(Ok(r.clone()));
                } else if let Some(e) = m.get("error") {
                    let _ = tx.send(Err(AcpError::Rpc {
                        code: e.get("code").and_then(Value::as_i64).unwrap_or(0),
                        message: e
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        data: e.get("data").cloned(),
                    }));
                } else {
                    // Neither result nor error: the SDK leaves the request pending; resolve with null.
                    let _ = tx.send(Ok(Value::Null));
                }
            }
            (None, false) => crate::debug!("[AcpBackend] Invalid message {msg}"),
        }
    }

    /// End of stream: flush a trailing partial line, then fail pending requests.
    pub fn finish(&mut self) {
        let rest = std::mem::take(&mut self.buf);
        if !rest.trim().is_empty() {
            self.line(&rest);
        }
        self.conn.fail_pending();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo(Mutex<Vec<(String, Value)>>);
    impl IncomingHandler for Echo {
        fn on_notification(&self, method: &str, params: Value) {
            self.0.lock().unwrap().push((method.into(), params));
        }
        fn on_request(&self, method: &str, params: Value) -> BoxFuture<Result<Value, RpcError>> {
            let m = method.to_owned();
            Box::pin(async move {
                if m == "ok" {
                    Ok(params)
                } else {
                    Err(RpcError::method_not_found(&m))
                }
            })
        }
    }

    #[tokio::test]
    async fn roundtrip() {
        let (client_w, mut agent_r) = tokio::io::duplex(1 << 16);
        let h = Arc::new(Echo(Mutex::new(vec![])));
        let (conn, mut sink) = Connection::new(client_w, h.clone());
        let c2 = conn.clone();
        let req = tokio::spawn(async move { c2.request("initialize", json!({"a": 1})).await });
        let mut buf = vec![0u8; 4096];
        use tokio::io::AsyncReadExt;
        let n = agent_r.read(&mut buf).await.unwrap();
        let sent: Value = serde_json::from_slice(&buf[..n]).unwrap();
        assert_eq!(
            sent,
            json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"a": 1}})
        );
        sink.chunk("noise\n{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"x\":1}}\n{\"jsonrpc\":\"2.0\",\"id\":0,\"res");
        sink.chunk("ult\":{\"ok\":true}}\n");
        assert_eq!(req.await.unwrap(), Ok(json!({"ok": true})));
        assert_eq!(h.0.lock().unwrap().len(), 1);
        sink.line("{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"nope\",\"params\":{}}");
        let n = agent_r.read(&mut buf).await.unwrap();
        let resp: Value = serde_json::from_slice(&buf[..n]).unwrap();
        assert_eq!(resp["id"], 7);
        assert_eq!(resp["error"]["code"], -32601);
        let c3 = conn.clone();
        let pending = tokio::spawn(async move { c3.request("session/prompt", json!({})).await });
        tokio::task::yield_now().await;
        let _ = agent_r.read(&mut buf).await.unwrap();
        sink.line("{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32603,\"message\":\"Internal error\",\"data\":{\"details\":\"x\"}}}");
        assert_eq!(
            pending.await.unwrap(),
            Err(AcpError::Rpc {
                code: -32603,
                message: "Internal error".into(),
                data: Some(json!({"details": "x"}))
            })
        );
        let c4 = conn.clone();
        let dangling = tokio::spawn(async move { c4.request("session/prompt", json!({})).await });
        tokio::task::yield_now().await;
        sink.finish();
        assert_eq!(dangling.await.unwrap(), Err(AcpError::ConnectionClosed));
    }
}
