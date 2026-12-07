//! `RpcHandlerManager`: encrypted RPC handlers registered as `"<scope>:<method>"`.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use happy_protocol::EncryptionKey;
use serde_json::{json, Value};
use socketio::{Data, Socket};

pub type RpcResult = Result<Value, String>;
pub type RpcHandler = Arc<dyn Fn(Value) -> Pin<Box<dyn Future<Output = RpcResult> + Send>> + Send + Sync>;

#[derive(Clone)]
pub struct RpcRegistry {
    scope: String,
    key: EncryptionKey,
    handlers: Arc<Mutex<HashMap<String, RpcHandler>>>,
    socket: Arc<Mutex<Option<Socket>>>,
}

impl RpcRegistry {
    pub fn new(scope: impl Into<String>, key: EncryptionKey) -> Self {
        Self { scope: scope.into(), key, handlers: Default::default(), socket: Default::default() }
    }

    pub fn prefixed(&self, method: &str) -> String {
        format!("{}:{method}", self.scope)
    }

    /// Register (or replace) a handler. If connected, announces it immediately.
    pub fn register<F, Fut>(&self, method: &str, f: F)
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = RpcResult> + Send + 'static,
    {
        let m = self.prefixed(method);
        self.handlers.lock().unwrap().insert(m.clone(), Arc::new(move |v| Box::pin(f(v))));
        if let Some(s) = self.socket.lock().unwrap().as_ref() {
            let _ = s.emit("rpc-register", vec![json!({ "method": m }).into()]);
        }
    }

    pub fn unregister(&self, method: &str) {
        let m = self.prefixed(method);
        self.handlers.lock().unwrap().remove(&m);
        if let Some(s) = self.socket.lock().unwrap().as_ref() {
            let _ = s.emit("rpc-unregister", vec![json!({ "method": m }).into()]);
        }
    }

    pub fn has(&self, method: &str) -> bool {
        self.handlers.lock().unwrap().contains_key(&self.prefixed(method))
    }

    pub fn count(&self) -> usize {
        self.handlers.lock().unwrap().len()
    }

    pub fn clear(&self) {
        self.handlers.lock().unwrap().clear();
    }

    /// On every (re)connect: remember the socket and re-register every handler.
    pub fn on_connect(&self, socket: &Socket) {
        *self.socket.lock().unwrap() = Some(socket.clone());
        for m in self.handlers.lock().unwrap().keys() {
            let _ = socket.emit("rpc-register", vec![json!({ "method": m }).into()]);
        }
    }

    pub fn on_disconnect(&self) {
        *self.socket.lock().unwrap() = None;
    }

    /// `handleRequest`: decrypt params, run, encrypt the result (or `{error}`) as base64.
    pub async fn handle(&self, method: &str, params_b64: &str) -> String {
        let handler = self.handlers.lock().unwrap().get(method).cloned();
        let Some(handler) = handler else {
            return self.key.encrypt_b64(&json!({ "error": "Method not found" }));
        };
        let params: Value = self.key.decrypt_b64(params_b64).unwrap_or(Value::Null);
        match handler(params).await {
            Ok(v) => self.key.encrypt_b64(&v),
            Err(e) => self.key.encrypt_b64(&json!({ "error": e })),
        }
    }

    /// Answer an `rpc-request` socket event (`{method, params}` + ack).
    pub fn spawn_request(&self, args: Vec<Data>, ack: Option<socketio::AckSender>) {
        let Some(req) = args.first().and_then(Data::to_json) else { return };
        let (method, params) = (req["method"].as_str().unwrap_or_default().to_owned(), req["params"].as_str().unwrap_or_default().to_owned());
        let this = self.clone();
        tokio::spawn(async move {
            let res = this.handle(&method, &params).await;
            if let Some(ack) = ack {
                ack.send(vec![Data::String(res)]);
            }
        });
    }
}
