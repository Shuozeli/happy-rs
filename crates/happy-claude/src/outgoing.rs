//! `claude/utils/OutgoingMessageQueue.ts`: in-order delivery of transcript lines where an
//! assistant message with tool calls is held up to `delay` (released early by the permission
//! request or tool result for one of its tool calls). `system` lines are never sent.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

struct Item {
    id: u64,
    msg: Value,
    tool_call_ids: Vec<String>,
    released: bool,
}

type Sender = Arc<dyn Fn(Value) + Send + Sync>;

#[derive(Clone)]
pub struct OutgoingQueue {
    inner: Arc<Mutex<(Vec<Item>, u64)>>,
    send: Sender,
}

impl OutgoingQueue {
    pub fn new(send: impl Fn(Value) + Send + Sync + 'static) -> Self {
        Self { inner: Arc::new(Mutex::new((Vec::new(), 1))), send: Arc::new(send) }
    }

    pub fn enqueue(&self, msg: Value) {
        self.enqueue_delayed(msg, None, vec![]);
    }

    /// `enqueue(msg, {delay, toolCallIds})`.
    pub fn enqueue_delayed(&self, msg: Value, delay: Option<Duration>, tool_call_ids: Vec<String>) {
        let id = {
            let mut g = self.inner.lock().unwrap();
            let id = g.1;
            g.1 += 1;
            g.0.push(Item { id, msg, tool_call_ids, released: delay.is_none() });
            id
        };
        if let Some(d) = delay {
            let me = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(d).await;
                me.release(|i| i.id == id);
            });
        }
        self.process();
    }

    /// `releaseToolCall(id)`.
    pub fn release_tool_call(&self, tool_call_id: &str) {
        self.release(|i| i.tool_call_ids.iter().any(|t| t == tool_call_id));
    }

    fn release(&self, pred: impl Fn(&Item) -> bool) {
        {
            let mut g = self.inner.lock().unwrap();
            for i in g.0.iter_mut().filter(|i| pred(i)) {
                i.released = true;
            }
        }
        self.process();
    }

    fn process(&self) {
        let ready: Vec<Value> = {
            let mut g = self.inner.lock().unwrap();
            let n = g.0.iter().take_while(|i| i.released).count();
            g.0.drain(..n).map(|i| i.msg).collect()
        };
        for m in ready {
            if m["type"] != "system" {
                (self.send)(m);
            }
        }
    }

    /// `flush()`: release everything and send in order.
    pub fn flush(&self) {
        self.release(|_| true);
    }

    pub fn pending(&self) -> usize {
        self.inner.lock().unwrap().0.len()
    }
}
