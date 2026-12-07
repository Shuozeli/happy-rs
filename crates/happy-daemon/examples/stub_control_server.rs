//! Control server with deterministic stub callbacks, for differential testing against the TS
//! `startDaemonControlServer` (see tests/ts/control_compat.mts). Prints the port, then serves
//! until stdin closes. Received webhooks / stop requests are echoed to stdout as JSON lines.

use std::io::Read;
use std::sync::Arc;

use happy_daemon::control_server::{BoxFut, ControlHandler, ControlServer};
use happy_daemon::types::*;
use serde_json::{json, Value};

struct Stub;

impl ControlHandler for Stub {
    fn children(&self) -> Vec<TrackedSession> {
        vec![
            TrackedSession { happy_session_id: Some("sess-a".into()), ..TrackedSession::new(STARTED_BY_DAEMON, 101) },
            TrackedSession::new(STARTED_BY_DAEMON, 102),
            TrackedSession { happy_session_id: Some("sess-b".into()), message: Some("hidden".into()), ..TrackedSession::new(STARTED_BY_EXTERNAL, 103) },
        ]
    }
    fn stop_session(&self, session_id: &str) -> bool {
        session_id == "sess-a"
    }
    fn spawn_session(&self, o: SpawnSessionOptions) -> BoxFut<SpawnSessionResult> {
        println!("{}", json!({"spawn": {"directory": o.directory, "agent": o.agent, "approved": o.approved_new_directory_creation, "permissionMode": o.permission_mode, "modelMode": o.model_mode, "effortLevel": o.effort_level, "env": o.environment_variables}}));
        Box::pin(async move {
            match o.directory.as_str() {
                "/needs-approval" => SpawnSessionResult::RequestToApproveDirectoryCreation { directory: o.directory },
                "/fails" => SpawnSessionResult::error("boom"),
                "/empty-id" => SpawnSessionResult::Success { session_id: String::new() },
                _ => SpawnSessionResult::Success { session_id: "new-sess".into() },
            }
        })
    }
    fn request_shutdown(&self) {
        println!("{}", json!({"shutdown": true}));
    }
    fn on_session_webhook(&self, session_id: String, metadata: Value, encryption: Option<SessionEncryption>) {
        println!("{}", json!({"webhook": {"sessionId": session_id, "metadata": metadata, "encryption": encryption.map(|e| json!({"variant": e.variant, "seq": e.seq, "metadataVersion": e.metadata_version, "agentStateVersion": e.agent_state_version}))}}));
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut server = ControlServer::start(Arc::new(Stub)).await.unwrap();
    println!("{}", json!({"port": server.port}));
    tokio::task::spawn_blocking(|| {
        let mut sink = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut sink);
    })
    .await
    .unwrap();
    server.stop().await;
}
