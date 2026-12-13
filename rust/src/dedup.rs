//! Short-window `mode="task"` duplicate-retry idempotency guard.
//!
//! Keyed by `(model, sha256(prompt))`: coalesces simultaneous duplicate retries and
//! serves recently completed task results within `window` so rogue client retries
//! do not spawn duplicate persistent Gemini Tasks.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{watch, Mutex};

use crate::protocol::{sha256_hex, GwError, WorkerEnvelope};

const MAX_CACHE_ENTRIES: usize = 1024;

type SharedResult = Result<WorkerEnvelope, GwError>;

enum Entry {
    InFlight(watch::Receiver<Option<SharedResult>>),
    Completed {
        envelope: WorkerEnvelope,
        expires_at: Instant,
    },
}

#[derive(Clone)]
pub struct TaskDedupGuard {
    window: Duration,
    entries: Arc<Mutex<HashMap<(String, String), Entry>>>,
}

impl TaskDedupGuard {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            entries: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn is_enabled(&self) -> bool {
        !self.window.is_zero()
    }

    /// Execute `work` with short-window deduplication keyed by `(model, sha256(prompt))`.
    /// Returns `(result, was_dedup_hit)`.
    pub async fn execute<F, Fut>(
        &self,
        model: &str,
        prompt: &str,
        work: F,
    ) -> (SharedResult, bool)
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = SharedResult>,
    {
        if !self.is_enabled() {
            return (work().await, false);
        }

        let key = (model.to_string(), sha256_hex(prompt.as_bytes()));
        let now = Instant::now();

        let (tx, maybe_rx) = {
            let mut map = self.entries.lock().await;
            // Opportunistic expiration prune.
            if map.len() >= MAX_CACHE_ENTRIES {
                map.retain(|_, v| match v {
                    Entry::InFlight(_) => true,
                    Entry::Completed { expires_at, .. } => *expires_at > now,
                });
            }

            if let Some(existing) = map.get(&key) {
                match existing {
                    Entry::Completed {
                        envelope,
                        expires_at,
                    } if *expires_at > now => {
                        return (Ok(envelope.clone()), true);
                    }
                    Entry::InFlight(rx) => (None, Some(rx.clone())),
                    Entry::Completed { .. } => {
                        let (tx, rx) = watch::channel(None);
                        map.insert(key.clone(), Entry::InFlight(rx));
                        (Some(tx), None)
                    }
                }
            } else {
                let (tx, rx) = watch::channel(None);
                map.insert(key.clone(), Entry::InFlight(rx));
                (Some(tx), None)
            }
        };

        if let Some(mut rx) = maybe_rx {
            // Coalesce onto in-flight owner.
            loop {
                if let Some(res) = rx.borrow().clone() {
                    return (res, true);
                }
                if rx.changed().await.is_err() {
                    // Owner was cancelled; fall through and execute directly.
                    return (work().await, false);
                }
            }
        }

        let tx = tx.expect("owner watch sender");
        // Drop guard ensures that if owner is cancelled, the InFlight entry is cleaned up.
        struct OwnerCleanup {
            entries: Arc<Mutex<HashMap<(String, String), Entry>>>,
            key: (String, String),
            disarmed: bool,
        }
        impl Drop for OwnerCleanup {
            fn drop(&mut self) {
                if !self.disarmed {
                    let entries = self.entries.clone();
                    let key = self.key.clone();
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        handle.spawn(async move {
                            let mut map = entries.lock().await;
                            if matches!(map.get(&key), Some(Entry::InFlight(_))) {
                                map.remove(&key);
                            }
                        });
                    }
                }
            }
        }

        let mut cleanup = OwnerCleanup {
            entries: self.entries.clone(),
            key: key.clone(),
            disarmed: false,
        };

        let outcome = work().await;

        {
            let mut map = self.entries.lock().await;
            match &outcome {
                Ok(env) => {
                    map.insert(
                        key,
                        Entry::Completed {
                            envelope: env.clone(),
                            expires_at: Instant::now() + self.window,
                        },
                    );
                }
                Err(_) => {
                    map.remove(&key);
                }
            }
        }
        cleanup.disarmed = true;
        let _ = tx.send(Some(outcome.clone()));
        (outcome, false)
    }
}
