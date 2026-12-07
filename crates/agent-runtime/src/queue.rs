//! `utils/MessageQueue2.ts`: user messages grouped into batches of identical mode hash.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub data: Vec<u8>,
    pub mime_type: String,
    pub name: String,
}

#[derive(Debug, Clone)]
struct Item<T> {
    message: String,
    mode: T,
    hash: String,
    isolate: bool,
    attachments: Vec<Attachment>,
}

/// One batch: consecutive same-hash messages joined with `\n` (or a single isolated message).
#[derive(Debug, Clone, PartialEq)]
pub struct Batch<T> {
    pub message: String,
    pub mode: T,
    pub hash: String,
    pub isolate: bool,
    pub attachments: Vec<Attachment>,
}

type Hasher<T> = Arc<dyn Fn(&T) -> String + Send + Sync>;
type OnMessage<T> = Arc<dyn Fn(&str, &T) + Send + Sync>;

struct Inner<T> {
    queue: VecDeque<Item<T>>,
    closed: bool,
    on_message: Option<OnMessage<T>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueClosed;

/// Cheap to clone; all clones share the queue.
pub struct MessageQueue<T> {
    inner: Arc<Mutex<Inner<T>>>,
    hasher: Hasher<T>,
    notify: Arc<Notify>,
}

impl<T> Clone for MessageQueue<T> {
    fn clone(&self) -> Self {
        Self { inner: self.inner.clone(), hasher: self.hasher.clone(), notify: self.notify.clone() }
    }
}

impl<T: Clone + Send + 'static> MessageQueue<T> {
    pub fn new(hasher: impl Fn(&T) -> String + Send + Sync + 'static) -> Self {
        Self { inner: Arc::new(Mutex::new(Inner { queue: VecDeque::new(), closed: false, on_message: None })), hasher: Arc::new(hasher), notify: Arc::new(Notify::new()) }
    }

    pub fn set_on_message(&self, f: Option<impl Fn(&str, &T) + Send + Sync + 'static>) {
        self.inner.lock().unwrap().on_message = f.map(|f| Arc::new(f) as OnMessage<T>);
    }

    fn add(&self, message: String, mode: T, isolate: bool, attachments: Vec<Attachment>, how: How) -> Result<(), QueueClosed> {
        let hash = (self.hasher)(&mode);
        let cb = {
            let mut i = self.inner.lock().unwrap();
            if i.closed {
                return Err(QueueClosed);
            }
            let item = Item { message: message.clone(), mode: mode.clone(), hash, isolate, attachments };
            match how {
                How::Back => i.queue.push_back(item),
                How::Front => i.queue.push_front(item),
                How::Replace => {
                    i.queue.clear();
                    i.queue.push_back(item);
                }
            }
            i.on_message.clone()
        };
        if let Some(cb) = cb {
            cb(&message, &mode);
        }
        self.notify.notify_waiters();
        self.notify.notify_one();
        Ok(())
    }

    pub fn push(&self, message: impl Into<String>, mode: T) -> Result<(), QueueClosed> {
        self.add(message.into(), mode, false, vec![], How::Back)
    }

    pub fn push_with_attachments(&self, message: impl Into<String>, mode: T, attachments: Vec<Attachment>) -> Result<(), QueueClosed> {
        self.add(message.into(), mode, false, attachments, How::Back)
    }

    /// `pushImmediate` (same as push in the TS implementation).
    pub fn push_immediate(&self, message: impl Into<String>, mode: T) -> Result<(), QueueClosed> {
        self.add(message.into(), mode, false, vec![], How::Back)
    }

    /// `pushIsolated`: processed alone.
    pub fn push_isolated(&self, message: impl Into<String>, mode: T, attachments: Vec<Attachment>) -> Result<(), QueueClosed> {
        self.add(message.into(), mode, true, attachments, How::Back)
    }

    /// `pushIsolateAndClear`: drop everything queued, then an isolated message.
    pub fn push_isolate_and_clear(&self, message: impl Into<String>, mode: T, attachments: Vec<Attachment>) -> Result<(), QueueClosed> {
        self.add(message.into(), mode, true, attachments, How::Replace)
    }

    pub fn unshift(&self, message: impl Into<String>, mode: T) -> Result<(), QueueClosed> {
        self.add(message.into(), mode, false, vec![], How::Front)
    }

    pub fn reset(&self) {
        let mut i = self.inner.lock().unwrap();
        i.queue.clear();
        i.closed = false;
    }

    pub fn close(&self) {
        self.inner.lock().unwrap().closed = true;
        self.notify.notify_waiters();
    }

    pub fn is_closed(&self) -> bool {
        self.inner.lock().unwrap().closed
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Peek the mode hash of the next batch.
    pub fn next_hash(&self) -> Option<String> {
        self.inner.lock().unwrap().queue.front().map(|i| i.hash.clone())
    }

    /// `waitForMessagesAndGetAsString`: next batch, or `None` if closed / cancelled while empty.
    pub async fn next_batch(&self, cancel: Option<&CancellationToken>) -> Option<Batch<T>> {
        loop {
            let notified = self.notify.notified();
            {
                let mut i = self.inner.lock().unwrap();
                if let Some(b) = collect(&mut i.queue) {
                    return Some(b);
                }
                if i.closed || cancel.is_some_and(|c| c.is_cancelled()) {
                    return None;
                }
            }
            match cancel {
                Some(c) => tokio::select! {
                    _ = notified => {}
                    _ = c.cancelled() => return None,
                },
                None => notified.await,
            }
        }
    }
}

enum How {
    Back,
    Front,
    Replace,
}

fn collect<T: Clone>(q: &mut VecDeque<Item<T>>) -> Option<Batch<T>> {
    let first = q.front()?.clone();
    let mut messages = Vec::new();
    let mut attachments = Vec::new();
    if first.isolate {
        let it = q.pop_front().unwrap();
        messages.push(it.message);
        attachments.extend(it.attachments);
    } else {
        while q.front().is_some_and(|i| i.hash == first.hash && !i.isolate) {
            let it = q.pop_front().unwrap();
            messages.push(it.message);
            attachments.extend(it.attachments);
        }
    }
    Some(Batch { message: messages.join("\n"), mode: first.mode, hash: first.hash, isolate: first.isolate, attachments })
}
