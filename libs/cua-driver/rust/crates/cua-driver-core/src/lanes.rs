// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::protocol::ToolResult;
use serde_json::Value;
use std::sync::atomic::{AtomicU64, Ordering};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
tokio::task_local! { static DESKTOP_LEASE: DesktopLease; }
/// whose call already ended. It matches the base budget of one foreground
/// input call, so a waiting call never outlasts its own budget behind it.
const STALE_LANE_WAIT: Duration = Duration::from_secs(12);

/// What a call's input is serialized on: the process-wide desktop, or text
/// input to one process. Each refuses with `input_busy` and its own `lane`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lane {
    Desktop,
    Pid(i64),
}

impl Lane {
    /// The pid lane a call needs: `type_text` to one process. Desktop-scoped
    /// text input has no stable process identity and takes only the desktop.
    pub(crate) fn for_text_input(tool_name: &str, args: &Value) -> Option<Self> {
        if tool_name != "type_text" {
            return None;
        }
        args.get("pid")
            .and_then(Value::as_i64)
            .filter(|pid| *pid > 0)
            .map(Lane::Pid)
    }

    fn busy_refusal(self) -> ToolResult {
        let (message, lane) = match self {
            Lane::Desktop => (
                "a previous call's input is still finishing: its call ended, but its worker still holds the desktop; retry once it has stopped".to_owned(),
                serde_json::json!({"kind": "desktop"}),
            ),
            Lane::Pid(pid) => (
                format!("text input is already active for pid {pid}"),
                serde_json::json!({"kind": "pid", "pid": pid}),
            ),
        };
        ToolResult::error(message.clone()).with_structured(serde_json::json!({
            "status": "refused",
            "refusal": {
                "code": "input_busy",
                "message": message,
                "lane": lane,
            }
        }))
    }
}

/// A call's admission to the input lanes it needs. It is taken after
/// consent, so a call still being authorized holds no lane, and released
/// as one once the call's physical action returns.
///
/// The order is fixed so no two calls can wait on each other:
///
/// 1. [`Lane::Pid`] first. Claiming it never waits for its holder: a busy
///    pid is refused at once.
/// 2. [`Lane::Desktop`] last. It is the only lane that waits, and a call may
///    wait for it while holding a pid lane. That cannot deadlock, because
///    no call ever waits for a pid lane.
///
/// Browser tools take neither lane: they are not physical desktop actions,
/// so [`requires_desktop_coordination`] is false for them. The browser
/// operations that mutate a tab serialize on the browser engine's
/// `MutationGates` instead. Nothing takes the desktop lane and then a
/// browser gate.
#[derive(Default)]
pub(crate) struct InputAdmission {
    pid: Option<PidLane>,
    pub(crate) desktop: Option<DesktopCall>,
}

impl InputAdmission {
    /// Admit the call to `lane`. A pid lane refuses at once while other text
    /// input to that process runs. The desktop lane waits its turn, and
    /// refuses only behind a worker that outlived its call.
    pub(crate) async fn admit(&mut self, lane: Lane) -> Result<(), ToolResult> {
        match lane {
            Lane::Pid(pid) => self.pid = Some(PidLane::claim(pid)?),
            Lane::Desktop => self.desktop = Some(DesktopCall::acquire().await?),
        }
        Ok(())
    }
}

fn active_text_input_pids() -> &'static Mutex<HashSet<i64>> {
    static ACTIVE: OnceLock<Mutex<HashSet<i64>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Text input to one process, released on drop.
#[derive(Debug)]
struct PidLane(i64);

impl PidLane {
    fn claim(pid: i64) -> Result<Self, ToolResult> {
        let mut active = active_text_input_pids()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !active.insert(pid) {
            return Err(Lane::Pid(pid).busy_refusal());
        }
        Ok(Self(pid))
    }
}

impl Drop for PidLane {
    fn drop(&mut self) {
        active_text_input_pids()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.0);
    }
}

/// The process-wide physical input lane: one desktop action at a time.
struct DesktopLane {
    lock: Arc<tokio::sync::Mutex<()>>,
    state: Arc<Mutex<LaneState>>,
    orphaned: Arc<tokio::sync::Notify>,
    generations: AtomicU64,
    stale_wait: Duration,
}

/// Who holds the desktop lane. Only [`DesktopLane::acquire`], the drop of
/// the call's [`DesktopCall`] and the drop of the hold's last
/// [`DesktopLease`] change it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LaneState {
    Free,
    /// The call that took hold `gen` is still running.
    Held {
        gen: u64,
    },
    /// Hold `gen`'s call ended at `since`, but a worker it started, or
    /// cleanup that worker handed off, still holds a lease.
    Orphaned {
        gen: u64,
        since: tokio::time::Instant,
    },
}

fn desktop_lane() -> &'static DesktopLane {
    static LANE: OnceLock<DesktopLane> = OnceLock::new();
    LANE.get_or_init(|| DesktopLane::new(STALE_LANE_WAIT))
}

fn lock_state(state: &Mutex<LaneState>) -> std::sync::MutexGuard<'_, LaneState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl DesktopLane {
    fn new(stale_wait: Duration) -> Self {
        Self {
            lock: Arc::new(tokio::sync::Mutex::new(())),
            state: Arc::new(Mutex::new(LaneState::Free)),
            orphaned: Arc::default(),
            generations: AtomicU64::new(0),
            stale_wait,
        }
    }

    /// Wait for the lane. Waiting behind a call still running is ordinary
    /// serialization; waiting behind a worker that outlived its call gives
    /// up after `stale_wait` with an `input_busy` refusal.
    async fn acquire(&self) -> Result<DesktopCall, ToolResult> {
        // Avoid yielding the dispatch task when the process-wide input
        // lane is uncontended. On Windows, that yield creates a window in
        // which the foreground target can lose keyboard eligibility
        // between the fixture's focus proof and SendInput. Contended
        // runtimes still wait and serialize through the same mutex.
        let guard = match self.lock.clone().try_lock_owned() {
            Ok(guard) => guard,
            Err(_) => {
                let wait = self.lock.clone().lock_owned();
                tokio::pin!(wait);
                loop {
                    // The call can drop just before we park. Register
                    // first and wait for a real release or orphan deadline.
                    let dropped = self.orphaned.notified();
                    let state = *lock_state(&self.state);
                    if let LaneState::Orphaned { since, .. } = state {
                        if tokio::time::Instant::now() >= since + self.stale_wait {
                            return Err(Lane::Desktop.busy_refusal());
                        }
                        tokio::select! {
                            guard = &mut wait => break guard,
                            _ = tokio::time::sleep_until(since + self.stale_wait) => {}
                        }
                    } else {
                        tokio::select! {
                            guard = &mut wait => break guard,
                            _ = dropped => {}
                        }
                    }
                }
            }
        };
        let lease = self.hold(guard);
        if std::ptr::eq(self, desktop_lane()) {
            crate::desktop_state::acquired();
        }
        Ok(DesktopCall(Some(lease)))
    }

    fn hold(&self, guard: tokio::sync::OwnedMutexGuard<()>) -> DesktopLease {
        let gen = self.generations.fetch_add(1, Ordering::Relaxed) + 1;
        *lock_state(&self.state) = LaneState::Held { gen };
        DesktopLease(Arc::new(HeldLane {
            state: self.state.clone(),
            orphaned: self.orphaned.clone(),
            gen,
            _guard: guard,
        }))
    }
}

struct HeldLane {
    state: Arc<Mutex<LaneState>>,
    orphaned: Arc<tokio::sync::Notify>,
    gen: u64,
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

impl Drop for HeldLane {
    fn drop(&mut self) {
        // Runs before `_guard` unlocks the lane for the next holder, so the
        // state is still this hold's.
        let mut state = lock_state(&self.state);
        debug_assert!(matches!(
            *state,
            LaneState::Held { gen } | LaneState::Orphaned { gen, .. } if gen == self.gen
        ));
        *state = LaneState::Free;
    }
}

/// One physical desktop action's hold on the process-wide input lane, freed
/// once every clone is dropped. A platform worker that outlives its call (it
/// timed out, or its caller went away) keeps a clone, as does any cleanup it
/// hands off, so the next desktop action waits until both have stopped
/// instead of overlapping their late input, for at most [`STALE_LANE_WAIT`].
#[derive(Clone)]
pub struct DesktopLease(Arc<HeldLane>);

impl DesktopLease {
    /// Late background reactions may act only on a still-idle desktop.
    pub(crate) fn try_claim() -> Option<Self> {
        let lane = desktop_lane();
        lane.lock
            .clone()
            .try_lock_owned()
            .ok()
            .map(|g| lane.hold(g))
    }

    /// The lease of the desktop action this task runs, if it holds one.
    pub fn current() -> Option<Self> {
        DESKTOP_LEASE.try_with(Clone::clone).ok()
    }
}

/// The dispatching call's own hold on the desktop lane. Dropping it while a
/// worker still holds a [`DesktopLease`] clone orphans the hold.
pub struct DesktopCall(pub(crate) Option<DesktopLease>);

impl DesktopCall {
    /// Wait for the process-wide input lane, or refuse with `input_busy`
    /// once a worker that outlived its call has held it too long.
    pub async fn acquire() -> Result<Self, ToolResult> {
        desktop_lane().acquire().await
    }

    /// Run `action` as the desktop action holding this lane, so that
    /// [`DesktopLease::current`] returns it.
    pub async fn scope<F: std::future::Future>(&self, action: F) -> F::Output {
        let lease = self
            .0
            .clone()
            .expect("a call holds its lease until it drops");
        DESKTOP_LEASE.scope(lease, action).await
    }
}

impl Drop for DesktopCall {
    fn drop(&mut self) {
        let Some(DesktopLease(held)) = self.0.take() else {
            return;
        };
        let (state, gen, orphaned) = (held.state.clone(), held.gen, held.orphaned.clone());
        // If this was the hold's last lease, the lane is free now, and a
        // successor may already hold it. If it was not, a worker still holds
        // the lane, unless it stopped since: then its drop freed it.
        drop(held);
        let mut state = lock_state(&state);
        if matches!(*state, LaneState::Held { gen: current } if current == gen) {
            *state = LaneState::Orphaned {
                gen,
                since: tokio::time::Instant::now(),
            };
            orphaned.notify_waiters();
        }
    }
}
pub(crate) fn is_physical_desktop_action(tool: &str) -> bool {
    cua_driver_contract::is_desktop_action_result_tool(tool) || tool == "bring_to_front"
}

pub(crate) fn requires_desktop_coordination(
    tool: &str,
    args: &Value,
    independent_lane: bool,
) -> bool {
    if !is_physical_desktop_action(tool) {
        return false;
    }
    // Only an implementation-attested, exact-window background route can
    // leave the shared lane. Explicit desktop and foreground calls never do.
    let exact_background_window = args["pid"].as_u64().is_some_and(|pid| pid > 0)
        && args["window_id"].as_u64().is_some_and(|id| id > 0)
        && args["scope"] != "desktop"
        && args.pointer("/target/kind").and_then(Value::as_str) != Some("desktop")
        && args["delivery_mode"] != "foreground";
    !(independent_lane && exact_background_window)
}
