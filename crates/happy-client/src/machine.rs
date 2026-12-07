//! `api/apiMachine.ts`: the daemon's machine-scoped sync client.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use happy_protocol::api::{CasAck, CasOutcome, MachineAlive, MachineUpdateMetadataRequest, MachineUpdateStateRequest};
use happy_protocol::messages::{UpdateBody, UpdateContainer};
use happy_protocol::state::{DaemonState, MachineMetadata};
use serde_json::{json, Value};
use socketio::{Auth, Data, Manager, ManagerOptions, Socket, SocketEvent, SocketOptions, TransportKind};
use tokio::sync::mpsc;

use crate::api::{ApiClient, Machine};
use crate::rpc::RpcRegistry;
use crate::sync::backoff;

#[derive(Debug, Clone)]
pub enum MachineClientEvent {
    Connected,
    Disconnected(String),
    MetadataUpdated,
    DaemonStateUpdated,
}

/// Called before each 20s keepalive; returning `Some(metadata)` triggers a metadata update
/// (TS re-detects CLI availability / resume support there).
pub type KeepaliveHook = Arc<dyn Fn(&Option<MachineMetadata>) -> Option<MachineMetadata> + Send + Sync>;

struct Inner {
    machine: Mutex<Machine>,
    manager: Manager,
    socket: Socket,
    rpc: RpcRegistry,
    events: mpsc::UnboundedSender<MachineClientEvent>,
    meta_lock: tokio::sync::Mutex<()>,
    state_lock: tokio::sync::Mutex<()>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    keepalive_hook: Mutex<Option<KeepaliveHook>>,
    http_port: Mutex<Option<u16>>,
}

#[derive(Clone)]
pub struct MachineClient {
    inner: Arc<Inner>,
}

impl MachineClient {
    pub fn new(api: &ApiClient, machine: Machine) -> (Self, mpsc::UnboundedReceiver<MachineClientEvent>) {
        let mut mo = ManagerOptions::default();
        mo.engine.path = "/v1/updates".into();
        mo.engine.transports = vec![TransportKind::Websocket];
        mo.reconnection = false;
        mo.auto_connect = false;
        let manager = Manager::new(&api.cfg.server_url, mo);
        let socket = manager.socket(
            "/",
            SocketOptions {
                auth: Auth::Static(json!({
                    "token": api.creds.token,
                    "clientType": "machine-scoped",
                    "machineId": machine.id,
                    "happyClient": api.cfg.client_header("cli-daemon"),
                })),
                ..Default::default()
            },
        );
        let (tx, rx) = mpsc::unbounded_channel();
        let inner = Arc::new(Inner {
            rpc: RpcRegistry::new(&machine.id, machine.key.clone()),
            machine: Mutex::new(machine),
            manager,
            socket,
            events: tx,
            meta_lock: Default::default(),
            state_lock: Default::default(),
            tasks: Default::default(),
            keepalive_hook: Mutex::new(None),
            http_port: Mutex::new(None),
        });
        (Self { inner }, rx)
    }

    pub fn rpc(&self) -> &RpcRegistry {
        &self.inner.rpc
    }

    pub fn machine(&self) -> Machine {
        self.inner.machine.lock().unwrap().clone()
    }

    pub fn set_keepalive_hook(&self, hook: KeepaliveHook) {
        *self.inner.keepalive_hook.lock().unwrap() = Some(hook);
    }

    /// Daemon control port reported in daemonState on connect.
    pub fn set_http_port(&self, port: u16) {
        *self.inner.http_port.lock().unwrap() = Some(port);
    }

    pub fn connect(&self) {
        let events = self.inner.socket.take_events().expect("connect once");
        let me = self.clone();
        tokio::spawn(async move { me.socket_loop(events).await });
        self.inner.socket.connect();
    }

    async fn socket_loop(self, mut events: mpsc::UnboundedReceiver<SocketEvent>) {
        let mut reconnect: Option<tokio::task::JoinHandle<()>> = None;
        let mut keepalive: Option<tokio::task::JoinHandle<()>> = None;
        while let Some(e) = events.recv().await {
            match e {
                SocketEvent::Connect { .. } => {
                    if let Some(h) = reconnect.take() {
                        h.abort();
                    }
                    let port = *self.inner.http_port.lock().unwrap();
                    let me = self.clone();
                    tokio::spawn(async move {
                        me.update_daemon_state(|s| {
                            let mut s = s.unwrap_or_default();
                            s.status = "running".into();
                            s.pid = Some(std::process::id());
                            s.http_port = port.or(s.http_port);
                            s.started_at = Some(happy_protocol::session::now_ms());
                            s
                        })
                        .await
                    });
                    self.inner.rpc.on_connect(&self.inner.socket);
                    if let Some(h) = keepalive.take() {
                        h.abort();
                    }
                    let me = self.clone();
                    keepalive = Some(tokio::spawn(async move {
                        let mut t = tokio::time::interval(Duration::from_secs(20));
                        loop {
                            t.tick().await;
                            me.send_keepalive();
                        }
                    }));
                    let _ = self.inner.events.send(MachineClientEvent::Connected);
                }
                SocketEvent::Disconnect { reason, .. } | SocketEvent::ConnectError { message: reason, .. } => {
                    self.inner.rpc.on_disconnect();
                    if let Some(h) = keepalive.take() {
                        h.abort();
                    }
                    let _ = self.inner.events.send(MachineClientEvent::Disconnected(reason));
                    if reconnect.as_ref().is_none_or(|h| h.is_finished()) {
                        let socket = self.inner.socket.clone();
                        reconnect = Some(tokio::spawn(async move {
                            if crate::net::should_reconnect() {
                                tokio::time::sleep(Duration::from_secs(1)).await;
                                if !socket.connected() {
                                    socket.connect();
                                }
                            }
                            let mut t = tokio::time::interval(Duration::from_secs(3));
                            t.tick().await;
                            loop {
                                t.tick().await;
                                if socket.connected() {
                                    return;
                                }
                                if crate::net::should_reconnect() {
                                    socket.connect();
                                }
                            }
                        }));
                    }
                }
                SocketEvent::Event { name, args, ack } => match name.as_str() {
                    "rpc-request" => self.inner.rpc.spawn_request(args, ack),
                    "update" => {
                        if let Some(v) = args.first().and_then(Data::to_json) {
                            self.on_update(v);
                        }
                    }
                    _ => {}
                },
            }
        }
    }

    fn on_update(&self, v: Value) {
        let Ok(c) = serde_json::from_value::<UpdateContainer>(v) else { return };
        if let Some(UpdateBody::UpdateMachine { machine_id, metadata, daemon_state, .. }) = c.typed_body() {
            let mut m = self.inner.machine.lock().unwrap();
            if machine_id != m.id {
                return;
            }
            if let Some(md) = metadata {
                m.metadata = m.key.decrypt_b64(&md.value);
                m.metadata_version = md.version;
                let _ = self.inner.events.send(MachineClientEvent::MetadataUpdated);
            }
            if let Some(ds) = daemon_state {
                m.daemon_state = m.key.decrypt_b64(&ds.value);
                m.daemon_state_version = ds.version;
                let _ = self.inner.events.send(MachineClientEvent::DaemonStateUpdated);
            }
        }
    }

    fn send_keepalive(&self) {
        let id = self.inner.machine.lock().unwrap().id.clone();
        let _ = self.inner.socket.emit("machine-alive", vec![serde_json::to_value(MachineAlive { machine_id: id, time: happy_protocol::session::now_ms() }).unwrap().into()]);
        let hook = self.inner.keepalive_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            let current = self.inner.machine.lock().unwrap().metadata.clone();
            if let Some(updated) = hook(&current) {
                let me = self.clone();
                tokio::spawn(async move { me.update_metadata(move |_| updated.clone()).await });
            }
        }
    }

    async fn cas(&self, event: &str, payload: Value) -> Result<CasAck, String> {
        let r = self.inner.socket.emit_with_ack(event, vec![payload.into()]).await.map_err(|e| e.to_string())?;
        serde_json::from_value(r.first().and_then(Data::to_json).ok_or("empty ack")?).map_err(|e| e.to_string())
    }

    pub async fn update_metadata(&self, f: impl Fn(Option<MachineMetadata>) -> MachineMetadata + Send + Sync) {
        let _g = self.inner.meta_lock.lock().await;
        backoff(|| async {
            let (req, key) = {
                let m = self.inner.machine.lock().unwrap();
                (MachineUpdateMetadataRequest { machine_id: m.id.clone(), metadata: m.key.encrypt_b64(&f(m.metadata.clone())), expected_version: m.metadata_version }, m.key.clone())
            };
            let ack = self.cas("machine-update-metadata", serde_json::to_value(req).unwrap()).await?;
            let mut m = self.inner.machine.lock().unwrap();
            match ack.outcome("metadata") {
                CasOutcome::Success { version, value } => {
                    m.metadata = value.as_deref().and_then(|v| key.decrypt_b64(v));
                    m.metadata_version = version;
                    Ok(())
                }
                CasOutcome::VersionMismatch { version, value } => {
                    if version > m.metadata_version {
                        m.metadata_version = version;
                        m.metadata = value.as_deref().and_then(|v| key.decrypt_b64(v));
                    }
                    Err("Metadata version mismatch".to_string())
                }
                CasOutcome::Error => Ok(()),
            }
        })
        .await
    }

    pub async fn update_daemon_state(&self, f: impl Fn(Option<DaemonState>) -> DaemonState + Send + Sync) {
        let _g = self.inner.state_lock.lock().await;
        backoff(|| async {
            let (req, key) = {
                let m = self.inner.machine.lock().unwrap();
                (MachineUpdateStateRequest { machine_id: m.id.clone(), daemon_state: m.key.encrypt_b64(&f(m.daemon_state.clone())), expected_version: m.daemon_state_version }, m.key.clone())
            };
            let ack = self.cas("machine-update-state", serde_json::to_value(req).unwrap()).await?;
            let mut m = self.inner.machine.lock().unwrap();
            match ack.outcome("daemonState") {
                CasOutcome::Success { version, value } => {
                    m.daemon_state = value.as_deref().and_then(|v| key.decrypt_b64(v));
                    m.daemon_state_version = version;
                    Ok(())
                }
                CasOutcome::VersionMismatch { version, value } => {
                    if version > m.daemon_state_version {
                        m.daemon_state_version = version;
                        m.daemon_state = value.as_deref().and_then(|v| key.decrypt_b64(v));
                    }
                    Err("Daemon state version mismatch".to_string())
                }
                CasOutcome::Error => Ok(()),
            }
        })
        .await
    }

    pub fn shutdown(&self) {
        for t in self.inner.tasks.lock().unwrap().drain(..) {
            t.abort();
        }
        self.inner.socket.disconnect();
        self.inner.manager.disconnect();
    }
}
