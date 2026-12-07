//! Ordered, fire-and-forget metadata / agent-state updates (the TS `updateMetadata` /
//! `updateAgentState` calls are not awaited but apply in call order).

use happy_client::SessionClient;
use happy_protocol::state::{AgentState, Metadata};
use tokio::sync::{mpsc, oneshot};

enum Update {
    Metadata(Box<dyn Fn(Metadata) -> Metadata + Send + Sync>),
    AgentState(Box<dyn Fn(AgentState) -> AgentState + Send + Sync>),
    Barrier(oneshot::Sender<()>),
}

#[derive(Clone)]
pub struct StateUpdates {
    tx: mpsc::UnboundedSender<Update>,
}

impl StateUpdates {
    pub fn new(client: SessionClient) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<Update>();
        tokio::spawn(async move {
            while let Some(u) = rx.recv().await {
                match u {
                    Update::Metadata(f) => client.update_metadata(f).await,
                    Update::AgentState(f) => client.update_agent_state(f).await,
                    Update::Barrier(tx) => {
                        let _ = tx.send(());
                    }
                }
            }
        });
        Self { tx }
    }

    pub fn metadata(&self, f: impl Fn(Metadata) -> Metadata + Send + Sync + 'static) {
        let _ = self.tx.send(Update::Metadata(Box::new(f)));
    }

    pub fn agent_state(&self, f: impl Fn(AgentState) -> AgentState + Send + Sync + 'static) {
        let _ = self.tx.send(Update::AgentState(Box::new(f)));
    }

    /// Wait until every update queued so far has been applied (or given up on).
    pub async fn settle(&self) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Update::Barrier(tx)).is_ok() {
            let _ = rx.await;
        }
    }
}
