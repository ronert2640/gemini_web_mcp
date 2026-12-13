//! Short-window `mode="task"` duplicate-retry idempotency guard.
//!
//! Keyed by `(model, sha256(prompt))`:
//! - Runs the shared worker call in a detached `tokio::spawn` task with waiter refcounting
//!   (cancelling only when `waiters == 0`, so owner disconnect/timeout never kills coalesced waiters).
//! - Enforces each waiter's own `req_timeout` via `tokio::time::timeout`.
//! - Gates `expect_json` hits using `validated_json || is_valid_json_object(&envelope.response)`
//!   so prose cached by an `expect_json=false` call never poisons an `expect_json=true` caller,
//!   while valid JSON responses are reused without spawning duplicate tasks.
//! - Tracks consumed `/raw/` `GW_PROMPT_REF` sidecars so rogue `mode="task"` retries coalesce cleanly.
//! - Enforces strict `MAX_CACHE_ENTRIES` upper bound via earliest-expiring eviction.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tokio::task::AbortHandle;

use crate::protocol::{is_valid_json_object, sha256_hex, GwError, WorkerEnvelope, CANCELLED};

pub const MAX_CACHE_ENTRIES: usize = 1024;
const MAX_REF_ENTRIES: usize = MAX_CACHE_ENTRIES * 2;

type SharedResult = Result<WorkerEnvelope, GwError>;
type DedupKey = (String, String);
type RefKey = (String, String, String);

struct InFlightEntry {
    rx: watch::Receiver<Option<SharedResult>>,
    waiters: usize,
    abort: AbortHandle,
    task_id: u64,
    expect_json: bool,
}

struct CompletedEntry {
    envelope: WorkerEnvelope,
    expires_at: Instant,
    validated_json: bool,
}

struct DedupState {
    next_task_id: u64,
    inflight: HashMap<DedupKey, InFlightEntry>,
    completed: HashMap<DedupKey, CompletedEntry>,
    refs: HashMap<RefKey, (Option<Instant>, DedupKey)>,
}

impl DedupState {
    fn new() -> Self {
        Self {
            next_task_id: 1,
            inflight: HashMap::new(),
            completed: HashMap::new(),
            refs: HashMap::new(),
        }
    }

    fn prune(&mut self, now: Instant) {
        self.completed.retain(|_, v| v.expires_at > now);
        self.refs.retain(|_, (exp, dk)| {
            if self.inflight.contains_key(dk) {
                return true;
            }
            match exp {
                Some(e) => *e > now,
                None => true,
            }
        });
    }

    fn insert_completed(&mut self, key: DedupKey, entry: CompletedEntry, now: Instant) {
        self.prune(now);
        if let Some(existing) = self.completed.get(&key) {
            if existing.expires_at > now && existing.validated_json && !entry.validated_json {
                return;
            }
        }
        if !self.completed.contains_key(&key) {
            while self.completed.len() >= MAX_CACHE_ENTRIES {
                if let Some(evict_key) = self
                    .completed
                    .iter()
                    .min_by_key(|(_, v)| v.expires_at)
                    .map(|(k, _)| k.clone())
                {
                    self.completed.remove(&evict_key);
                    self.refs.retain(|_, (_, dk)| {
                        *dk != evict_key || self.inflight.contains_key(dk)
                    });
                } else {
                    break;
                }
            }
        }
        self.completed.insert(key, entry);
    }

    fn remember_ref_inner(&mut self, model: &str, ref_id: &str, sha256: &str, window: Duration) {
        let now = Instant::now();
        self.prune(now);
        let rkey = (model.to_string(), ref_id.to_string(), sha256.to_string());
        if !self.refs.contains_key(&rkey) && self.refs.len() >= MAX_REF_ENTRIES {
            if let Some(evict) = self
                .refs
                .iter()
                .filter(|(_, (_, dk))| !self.inflight.contains_key(dk))
                .min_by_key(|(_, (exp, _))| *exp)
                .map(|(k, _)| k.clone())
            {
                self.refs.remove(&evict);
            }
        }
        self.refs
            .insert(rkey, (Some(now + window), (model.to_string(), sha256.to_string())));
    }
}

struct WaiterGuard {
    state: Arc<Mutex<DedupState>>,
    key: DedupKey,
    task_id: u64,
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let should_remove = if let Some(entry) = st.inflight.get_mut(&self.key) {
            if entry.task_id == self.task_id {
                entry.waiters = entry.waiters.saturating_sub(1);
                entry.waiters == 0
            } else {
                false
            }
        } else {
            false
        };
        if should_remove {
            if let Some(removed) = st.inflight.remove(&self.key) {
                removed.abort.abort();
            }
        }
    }
}

async fn await_watch(
    mut rx: watch::Receiver<Option<SharedResult>>,
    req_timeout: Duration,
) -> Result<SharedResult, GwError> {
    let fut = async {
        loop {
            if let Some(res) = rx.borrow().clone() {
                return res;
            }
            if rx.changed().await.is_err() {
                return Err(GwError::new(502, CANCELLED));
            }
        }
    };
    tokio::time::timeout(req_timeout, fut)
        .await
        .map_err(|_| GwError::timeout())
}

#[derive(Clone)]
pub struct TaskDedupGuard {
    window: Duration,
    state: Arc<Mutex<DedupState>>,
}

impl TaskDedupGuard {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            state: Arc::new(Mutex::new(DedupState::new())),
        }
    }

    pub fn is_enabled(&self) -> bool {
        !self.window.is_zero()
    }

    /// Number of currently cached `Completed` entries (for testing memory bounds).
    pub fn cached_len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .completed
            .len()
    }

    /// Abort all detached in-flight tasks (used on gateway SIGINT/SIGTERM shutdown).
    pub fn cancel_all(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for (_, entry) in st.inflight.drain() {
            entry.abort.abort();
        }
    }

    /// Check whether a consumed `/raw/` `GW_PROMPT_REF` for `mode="task"` still has an
    /// active in-flight or short-window completed entry.
    pub fn has_consumed_ref(&self, model: &str, ref_id: &str, sha256: &str) -> bool {
        if !self.is_enabled() {
            return false;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        st.prune(now);
        let rkey = (model.to_string(), ref_id.to_string(), sha256.to_string());
        let Some((_, dk)) = st.refs.get(&rkey).cloned() else {
            return false;
        };
        st.inflight.contains_key(&dk)
            || st
                .completed
                .get(&dk)
                .map(|c| c.expires_at > now)
                .unwrap_or(false)
    }

    /// Record a consumed `/raw/` `GW_PROMPT_REF` sidecar before executing the `mode="task"` call.
    pub fn remember_ref(&self, model: &str, ref_id: &str, sha256: &str) {
        if !self.is_enabled() {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.remember_ref_inner(model, ref_id, sha256, self.window);
    }

    /// Coalesce onto an existing in-flight or short-window cached entry for an already-consumed
    /// `GW_PROMPT_REF` sidecar (fails closed with 400 if expired or `expect_json` validation fails).
    pub async fn await_existing(
        &self,
        model: &str,
        prompt_sha256: &str,
        req_timeout: Duration,
        expect_json: bool,
    ) -> (SharedResult, bool) {
        let key = (model.to_string(), prompt_sha256.to_string());
        let inflight_wait = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            st.prune(now);
            if let Some(c) = st.completed.get(&key) {
                if c.expires_at > now {
                    if !expect_json || c.validated_json || is_valid_json_object(&c.envelope.response)
                    {
                        return (Ok(c.envelope.clone()), true);
                    }
                    return (Err(GwError::bad_request()), false);
                }
            }
            if let Some(entry) = st.inflight.get_mut(&key) {
                entry.waiters += 1;
                Some((entry.rx.clone(), entry.task_id, entry.expect_json))
            } else {
                None
            }
        };

        let Some((rx, task_id, inflight_expect_json)) = inflight_wait else {
            return (Err(GwError::bad_request()), false);
        };

        let _waiter = WaiterGuard {
            state: self.state.clone(),
            key,
            task_id,
        };
        match await_watch(rx, req_timeout).await {
            Ok(Ok(env)) => {
                if !expect_json || inflight_expect_json || is_valid_json_object(&env.response) {
                    (Ok(env), true)
                } else {
                    (Err(GwError::bad_request()), false)
                }
            }
            Ok(Err(e)) => (Err(e), true),
            Err(timeout_err) => (Err(timeout_err), false),
        }
    }

    /// Compute the canonical single-user / verbatim deduplication key `(model, sha256(identity))`.
    /// Keeps exact SHA-256 parity with `/raw/` `GW_PROMPT_REF` sidecars.
    pub fn key(model: &str, dedup_identity: &str) -> (String, String) {
        (model.to_string(), sha256_hex(dedup_identity.as_bytes()))
    }

    /// Compute a domain-separated deduplication key for canonical multi-turn transcripts.
    /// Prefixed with `"transcript:"` so it is formally disjoint from any 64-hex single-user
    /// verbatim or `GW_PROMPT_REF` digest, even if a single-user prompt literally begins with
    /// `GWM_CANONICAL_TRANSCRIPT:`.
    pub fn transcript_key(model: &str, canonical_transcript: &str) -> (String, String) {
        (
            model.to_string(),
            format!("transcript:{}", sha256_hex(canonical_transcript.as_bytes())),
        )
    }

    /// Execute `work` with short-window deduplication keyed by `(model, sha256(dedup_identity))`.
    /// Returns `(result, was_dedup_hit)`.
    pub async fn execute<F, Fut>(
        &self,
        model: &str,
        dedup_identity: &str,
        req_timeout: Duration,
        expect_json: bool,
        work: F,
    ) -> (SharedResult, bool)
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = SharedResult> + Send + 'static,
    {
        self.execute_with_key(
            Self::key(model, dedup_identity),
            req_timeout,
            expect_json,
            work,
        )
        .await
    }

    /// Execute `work` with short-window deduplication under an explicit precomputed `key`.
    /// Returns `(result, was_dedup_hit)`.
    pub async fn execute_with_key<F, Fut>(
        &self,
        key: (String, String),
        req_timeout: Duration,
        expect_json: bool,
        work: F,
    ) -> (SharedResult, bool)
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = SharedResult> + Send + 'static,
    {
        if !self.is_enabled() {
            let res = tokio::time::timeout(req_timeout, work())
                .await
                .unwrap_or_else(|_| Err(GwError::timeout()));
            return (res, false);
        }

        let start = Instant::now();
        let mut work_opt = Some(work);

        // Phase 1: check completed cache or coalesce onto an existing in-flight task.
        let maybe_coalesce = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.prune(start);
            if let Some(c) = st.completed.get(&key) {
                if c.expires_at > start
                    && (!expect_json
                        || c.validated_json
                        || is_valid_json_object(&c.envelope.response))
                {
                    return (Ok(c.envelope.clone()), true);
                }
            }
            if let Some(entry) = st.inflight.get_mut(&key) {
                entry.waiters += 1;
                Some((entry.rx.clone(), entry.task_id, entry.expect_json))
            } else {
                None
            }
        };

        if let Some((rx, task_id, inflight_expect_json)) = maybe_coalesce {
            let waited = {
                let _waiter = WaiterGuard {
                    state: self.state.clone(),
                    key: key.clone(),
                    task_id,
                };
                await_watch(rx, req_timeout).await
            };
            match waited {
                Ok(Ok(env)) => {
                    if !expect_json || inflight_expect_json || is_valid_json_object(&env.response) {
                        return (Ok(env), true);
                    }
                    // Coalesced task returned prose while we require a strict JSON object;
                    // fall through to spawn with `expect_json = true` using remaining budget.
                }
                Ok(Err(e)) => return (Err(e), true),
                Err(timeout_err) => return (Err(timeout_err), false),
            }
        }

        let remaining = req_timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return (Err(GwError::timeout()), false);
        }

        // Phase 2: become the owner by spawning a detached task with waiter refcounting.
        let (rx, task_id, was_hit) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            st.prune(now);

            // Re-check after lock re-acquisition in case another caller just completed/started.
            if let Some(c) = st.completed.get(&key) {
                if c.expires_at > now
                    && (!expect_json
                        || c.validated_json
                        || is_valid_json_object(&c.envelope.response))
                {
                    return (Ok(c.envelope.clone()), true);
                }
            }
            if let Some(entry) = st.inflight.get_mut(&key) {
                if !expect_json || entry.expect_json {
                    entry.waiters += 1;
                    (entry.rx.clone(), entry.task_id, true)
                } else {
                    // Spawn our own task if an incompatible non-JSON task is already running.
                    let (tx, rx) = watch::channel(None);
                    let tid = st.next_task_id;
                    st.next_task_id += 1;
                    let fut = (work_opt.take().unwrap())();
                    let state_clone = self.state.clone();
                    let key_clone = key.clone();
                    let window = self.window;
                    let handle = tokio::spawn(async move {
                        let outcome = fut.await;
                        Self::finish_task(&state_clone, &key_clone, tid, expect_json, window, &outcome);
                        let _ = tx.send(Some(outcome));
                    });
                    st.inflight.insert(
                        key.clone(),
                        InFlightEntry {
                            rx: rx.clone(),
                            waiters: 1,
                            abort: handle.abort_handle(),
                            task_id: tid,
                            expect_json,
                        },
                    );
                    (rx, tid, false)
                }
            } else {
                let (tx, rx) = watch::channel(None);
                let tid = st.next_task_id;
                st.next_task_id += 1;
                let fut = (work_opt.take().unwrap())();
                let state_clone = self.state.clone();
                let key_clone = key.clone();
                let window = self.window;
                let handle = tokio::spawn(async move {
                    let outcome = fut.await;
                    Self::finish_task(&state_clone, &key_clone, tid, expect_json, window, &outcome);
                    let _ = tx.send(Some(outcome));
                });
                st.inflight.insert(
                    key.clone(),
                    InFlightEntry {
                        rx: rx.clone(),
                        waiters: 1,
                        abort: handle.abort_handle(),
                        task_id: tid,
                        expect_json,
                    },
                );
                (rx, tid, false)
            }
        };

        let _waiter = WaiterGuard {
            state: self.state.clone(),
            key,
            task_id,
        };
        match await_watch(rx, remaining).await {
            Ok(res) => (res, was_hit),
            Err(timeout_err) => (Err(timeout_err), false),
        }
    }

    fn finish_task(
        state: &Arc<Mutex<DedupState>>,
        key: &DedupKey,
        task_id: u64,
        expect_json: bool,
        window: Duration,
        outcome: &SharedResult,
    ) {
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        if st.inflight.get(key).map(|e| e.task_id) == Some(task_id) {
            st.inflight.remove(key);
        }
        let now = Instant::now();
        st.prune(now);
        if let Ok(env) = outcome {
            let validated_json = expect_json || is_valid_json_object(&env.response);
            st.insert_completed(
                key.clone(),
                CompletedEntry {
                    envelope: env.clone(),
                    expires_at: now + window,
                    validated_json,
                },
                now,
            );
            let new_exp = now + window;
            for (exp, dk) in st.refs.values_mut() {
                if dk == key {
                    *exp = Some(new_exp);
                }
            }
        }
    }
}
