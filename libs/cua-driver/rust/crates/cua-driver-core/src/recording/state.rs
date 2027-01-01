// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The accessibility walk of one turn phase: bounded, retried, and never run
//! twice at once for the same application.
//!
//! Every platform walks its own accessibility API under the shared
//! [`WalkBudget`](crate::walk_budget::WalkBudget) and reports the shared walk
//! fields in its payload. The recorder also stops waiting at a hard backstop,
//! so a provider that ignores the budget cannot hold the action for longer
//! than `timeout_ms` plus a fixed grace.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::EvidenceSource;

/// Default wall-clock budget for one per-turn application-state walk. Matches
/// the default `timeout_ms` of `get_window_state` on every platform.
pub const TURN_STATE_TIMEOUT_MS_DEFAULT: u64 = crate::tool_schema::TIMEOUT_MS_DEFAULT;

/// Slack past the budget before the recorder stops waiting for a state hook:
/// one in-flight accessibility request plus serialization.
pub const TURN_STATE_BACKSTOP_GRACE: Duration = Duration::from_millis(1000);

/// Budget handed to the platform application-state hook for one turn phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StateCaptureBudget {
    pub timeout_ms: u64,
}

impl StateCaptureBudget {
    /// The recorder stops waiting for the hook at this point.
    pub fn backstop(self) -> Duration {
        Duration::from_millis(self.timeout_ms) + TURN_STATE_BACKSTOP_GRACE
    }
}

impl Default for StateCaptureBudget {
    fn default() -> Self {
        Self {
            timeout_ms: TURN_STATE_TIMEOUT_MS_DEFAULT,
        }
    }
}

/// A state walk in flight for one target pid. At most one exists per pid, so
/// a hung accessibility provider cannot accumulate threads and two turns
/// cannot walk the same application at once.
#[derive(Debug, Clone, Copy)]
pub(super) enum Worker {
    /// The turn that started the walk is still waiting for it.
    Running,
    /// The turn gave up at its backstop; the thread is left to finish.
    Abandoned { since: Instant },
}

/// Per-pid state workers. Every check, insert, transition and removal holds
/// this lock, which guards nothing else. It is process-wide on purpose: the
/// limit protects the target application, which several runtimes in this
/// process (SDK hosts) can be recording at once.
static STATE_CAPTURE_WORKERS: Mutex<BTreeMap<i64, Worker>> = Mutex::new(BTreeMap::new());

pub(super) fn state_capture_workers() -> MutexGuard<'static, BTreeMap<i64, Worker>> {
    STATE_CAPTURE_WORKERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Outcome of one phase's application-state capture.
#[derive(Debug, Default)]
pub(super) struct StateCapture {
    pub bytes: Option<Vec<u8>>,
    /// Stable classification when `bytes` is absent for a known reason.
    pub classification: Option<&'static str>,
    /// `not_applicable` instead of `unavailable` (deliberate skip).
    pub not_applicable: bool,
    /// Shared walk fields copied from the payload for the evidence manifest.
    pub walk: Option<serde_json::Map<String, Value>>,
    /// Classification of each attempt that failed and was retried, in order,
    /// so the evidence says a retry happened rather than hiding it. The
    /// published attempt count is one more than its length.
    pub retried_after: Vec<&'static str>,
}

impl StateCapture {
    pub fn skipped(classification: &'static str) -> Self {
        Self {
            classification: Some(classification),
            not_applicable: true,
            ..Self::default()
        }
    }

    pub fn unavailable(classification: &'static str) -> Self {
        Self {
            classification: Some(classification),
            ..Self::default()
        }
    }

    pub fn captured(bytes: Vec<u8>) -> Self {
        let walk = walk_fields(&bytes);
        Self {
            bytes: Some(bytes),
            walk,
            ..Self::default()
        }
    }
}

/// Copy the shared walk fields (see [`crate::walk_budget::WalkOutcome::apply`])
/// out of a state payload so the manifest can say when the tree is partial.
fn walk_fields(bytes: &[u8]) -> Option<serde_json::Map<String, Value>> {
    const KEYS: [&str; 6] = [
        "truncated",
        "truncation_reason",
        "nodes_visited",
        "nodes_pending",
        "walk_elapsed_ms",
        "timeout_ms",
    ];
    let payload: Value = serde_json::from_slice(bytes).ok()?;
    let fields: serde_json::Map<String, Value> = KEYS
        .iter()
        .filter_map(|key| {
            payload
                .get(*key)
                .map(|value| ((*key).to_owned(), value.clone()))
        })
        .collect();
    (!fields.is_empty()).then_some(fields)
}

/// Run a state hook with a hard deadline. The hook runs on its own thread; if
/// it has not answered by `budget.backstop()` the turn proceeds without state
/// (classified `state_capture_timeout`) and the thread is left to finish on
/// its own. Its late result is discarded.
pub(super) fn run_state_hook(
    source: Arc<dyn EvidenceSource>,
    window_id: Option<u64>,
    pid: Option<i64>,
    budget: StateCaptureBudget,
) -> StateCapture {
    use std::collections::btree_map::Entry;
    let key = pid.unwrap_or(-1);
    let busy = match state_capture_workers().entry(key) {
        Entry::Occupied(worker) => Some(*worker.get()),
        Entry::Vacant(slot) => {
            slot.insert(Worker::Running);
            None
        }
    };
    if let Some(worker) = busy {
        if let Worker::Abandoned { since } = worker {
            tracing::debug!(
                target: "recording",
                "application-state capture for pid {key} skipped; a walk abandoned {} ms ago \
                 is still running",
                since.elapsed().as_millis()
            );
        }
        return StateCapture::unavailable("state_capture_busy");
    }
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let spawned = std::thread::Builder::new()
        .name("cua-recording-state".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                source.app_state(window_id, pid, budget)
            }))
            .unwrap_or(None);
            let mut workers = state_capture_workers();
            if let Some(Worker::Abandoned { .. }) = workers.get(&key) {
                workers.remove(&key);
            } else {
                let _ = sender.send(result);
            }
        });
    if spawned.is_err() {
        state_capture_workers().remove(&key);
        return StateCapture::unavailable("capture_failed");
    }
    let received = match receiver.recv_timeout(budget.backstop()) {
        Ok(result) => Some(result),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => None,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            let mut workers = state_capture_workers();
            // The worker sends under this lock, so a result is either here
            // now or the worker will see `Abandoned` and clean up itself.
            match receiver.try_recv() {
                Ok(result) => Some(result),
                Err(_) => {
                    workers.insert(
                        key,
                        Worker::Abandoned {
                            since: Instant::now(),
                        },
                    );
                    drop(workers);
                    tracing::warn!(
                        target: "recording",
                        "application-state capture for pid {key} exceeded its {} ms budget; \
                         recording the turn without state",
                        budget.timeout_ms
                    );
                    return StateCapture::unavailable("state_capture_timeout");
                }
            }
        }
    };
    state_capture_workers().remove(&key);
    match received.flatten() {
        Some(bytes) => StateCapture::captured(bytes),
        None => StateCapture::unavailable("capture_failed"),
    }
}

/// Most walk attempts per phase. A single transient accessibility timeout (an
/// application's main loop busy for a moment, for example a Chromium helper
/// window while the screen is being recorded) must not cost the turn its
/// evidence; a failure that persists across all attempts still does.
pub const STATE_CAPTURE_MAX_ATTEMPTS: u32 = 3;

/// Pause before retry number `n` (1-based): 150 ms, then 300 ms.
pub(super) const STATE_CAPTURE_RETRY_BACKOFF: Duration = Duration::from_millis(150);

/// Budget for attempt `attempt` (0-based): doubles each retry, capped at the
/// tool-wide maximum, so a retry gives a slow provider longer to answer.
fn retry_budget(base: StateCaptureBudget, attempt: u32) -> StateCaptureBudget {
    StateCaptureBudget {
        timeout_ms: base
            .timeout_ms
            .saturating_mul(1u64 << attempt.min(8))
            .min(crate::tool_schema::TIMEOUT_MS_MAX.max(base.timeout_ms)),
    }
}

/// Run the state hook, retrying with bounded backoff and a longer budget when
/// the walk comes back empty (`capture_failed`). A hung provider
/// (`state_capture_timeout`) or a walk already in flight (`state_capture_busy`)
/// is not retried: the first would only stack abandoned threads, the second
/// is answered by the walk that is still running. Shared by every platform.
pub(super) fn capture_state_with_retry(
    source: &Arc<dyn EvidenceSource>,
    window_id: Option<u64>,
    pid: Option<i64>,
    budget: StateCaptureBudget,
    backoff: Duration,
) -> StateCapture {
    let mut retried_after = Vec::new();
    for attempt in 0..STATE_CAPTURE_MAX_ATTEMPTS {
        let mut capture = run_state_hook(
            source.clone(),
            window_id,
            pid,
            retry_budget(budget, attempt),
        );
        let retryable = capture.bytes.is_none() && capture.classification == Some("capture_failed");
        if !retryable || attempt + 1 == STATE_CAPTURE_MAX_ATTEMPTS {
            capture.retried_after = retried_after;
            return capture;
        }
        tracing::warn!(
            target: "recording",
            "application-state capture attempt {} of {STATE_CAPTURE_MAX_ATTEMPTS} for pid {} \
             returned no tree; retrying",
            attempt + 1,
            pid.unwrap_or(-1)
        );
        retried_after.push("capture_failed");
        std::thread::sleep(backoff * (attempt + 1));
    }
    unreachable!("the loop returns on its last attempt")
}

/// How a turn phase should treat the application-state walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StatePlan {
    /// Walk under this budget.
    Capture(StateCaptureBudget),
    /// Deliberately skipped: recorded as `not_applicable` with this reason.
    Skip(&'static str),
}

/// Classification for application state that was not walked because the
/// action was refused before any input was dispatched.
pub const STATE_SKIPPED_REFUSED: &str = "action_refused_before_dispatch";
/// Classification for application state disabled by `start_recording`.
pub const STATE_SKIPPED_DISABLED: &str = "state_capture_disabled";
/// Classification for before-state skipped on a predicted refusal that the
/// tool did not in fact refuse.
pub const STATE_SKIPPED_PREDICTION_MISSED: &str = "skipped_predicted_refusal";
