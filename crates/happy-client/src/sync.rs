//! `utils/time.ts` backoff and `utils/sync.ts` InvalidateSync.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rand::Rng;
use tokio::sync::{oneshot, Notify};

/// `exponentialBackoffDelay`: random in [0, min + (max-min)/maxFailures * min(failures, maxFailures)].
pub fn backoff_delay(failures: u32, min: Duration, max: Duration, max_failures: u32) -> Duration {
    let (min, max) = (min.as_millis() as f64, max.as_millis() as f64);
    let ceiling = min + ((max - min) / max_failures as f64) * failures.min(max_failures) as f64;
    Duration::from_millis((rand::thread_rng().gen::<f64>() * ceiling).round() as u64)
}

/// `backoff(callback)` with the default 250ms..1s / 50 failures curve: retry forever.
pub async fn backoff<T, E: std::fmt::Display, F, Fut>(mut f: F) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let mut failures = 0;
    loop {
        match f().await {
            Ok(v) => return v,
            Err(_e) => {
                if failures < 50 {
                    failures += 1;
                }
                tokio::time::sleep(backoff_delay(failures, Duration::from_millis(250), Duration::from_millis(1000), 50)).await;
            }
        }
    }
}

type Command = Arc<dyn Fn() -> std::pin::Pin<Box<dyn Future<Output = Result<(), String>> + Send>> + Send + Sync>;

#[derive(Default)]
struct State {
    invalidated: bool,
    double: bool,
    stopped: bool,
    pendings: Vec<oneshot::Sender<()>>,
}

/// Coalescing sync runner: `invalidate()` runs the command (with backoff); invalidations while
/// running schedule exactly one more run.
#[derive(Clone)]
pub struct InvalidateSync {
    state: Arc<Mutex<State>>,
    command: Command,
    stopped: Arc<Notify>,
}

impl InvalidateSync {
    pub fn new<F, Fut>(command: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), String>> + Send + 'static,
    {
        Self { state: Default::default(), command: Arc::new(move || Box::pin(command())), stopped: Arc::new(Notify::new()) }
    }

    pub fn invalidate(&self) {
        let mut s = self.state.lock().unwrap();
        if s.stopped {
            return;
        }
        if !s.invalidated {
            s.invalidated = true;
            s.double = false;
            drop(s);
            self.spawn_sync();
        } else {
            s.double = true;
        }
    }

    pub async fn invalidate_and_await(&self) {
        let rx = {
            let mut s = self.state.lock().unwrap();
            if s.stopped {
                return;
            }
            let (tx, rx) = oneshot::channel();
            s.pendings.push(tx);
            rx
        };
        self.invalidate();
        let _ = rx.await;
    }

    pub fn stop(&self) {
        let mut s = self.state.lock().unwrap();
        if s.stopped {
            return;
        }
        for p in s.pendings.drain(..) {
            let _ = p.send(());
        }
        s.stopped = true;
        self.stopped.notify_waiters();
    }

    fn spawn_sync(&self) {
        let this = self.clone();
        tokio::spawn(async move {
            loop {
                let cmd = this.command.clone();
                let stopped = this.stopped.clone();
                let st = this.state.clone();
                tokio::select! {
                    _ = backoff(|| {
                        let cmd = cmd.clone();
                        let st = st.clone();
                        async move {
                            if st.lock().unwrap().stopped {
                                return Ok(());
                            }
                            cmd().await
                        }
                    }) => {}
                    _ = stopped.notified() => {}
                }
                let mut s = this.state.lock().unwrap();
                if s.stopped {
                    for p in s.pendings.drain(..) {
                        let _ = p.send(());
                    }
                    return;
                }
                if s.double {
                    s.double = false;
                    continue;
                }
                s.invalidated = false;
                for p in s.pendings.drain(..) {
                    let _ = p.send(());
                }
                return;
            }
        });
    }
}
