// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::protocol::ToolResult;
use crate::{action_record::RequestedDelivery, command::Target};
use std::sync::atomic::{AtomicU64, Ordering};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};
tokio::task_local! { static DESKTOP_LEASE: DesktopLease; }
/// whose call already ended. It matches the base budget of one foreground
/// input call, so a waiting call never outlasts its own budget behind it.
const STALE_LANE_WAIT: Duration = Duration::from_secs(12);

/// What a call's input is serialized on: the process-wide desktop, or text
/// input to one window of a process (window 0 is every window of it). Each
/// refuses with `input_busy` and its own `lane`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lane {
    Desktop,
    Pid(i64, u64),
}

impl Lane {
    /// The pid lane a call needs: `type_text` to one window of a process (or
    /// the whole process when no window is named). Desktop-scoped text input
    /// has no stable process identity and takes only the desktop.
    pub(crate) fn for_text_input(
        tool_name: &str,
        pid: Option<i64>,
        window_id: Option<u64>,
    ) -> Option<Self> {
        if tool_name != "type_text" {
            return None;
        }
        pid.filter(|pid| *pid > 0)
            .map(|pid| Lane::Pid(pid, window_id.unwrap_or_default()))
    }

    fn busy_refusal(self) -> ToolResult {
        let (message, lane) = match self {
            Lane::Desktop => (
                "a previous call's input is still finishing: its call ended, but its worker still holds the desktop; retry once it has stopped".to_owned(),
                serde_json::json!({"kind": "desktop"}),
            ),
            Lane::Pid(pid, 0) => (
                format!("text input is already active for pid {pid}"),
                serde_json::json!({"kind": "pid", "pid": pid}),
            ),
            Lane::Pid(pid, window) => (
                format!("text input is already active for pid {pid} window {window}"),
                serde_json::json!({"kind": "pid", "pid": pid, "window_id": window}),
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
///    window (or whole-process claim) is refused at once.
/// 2. [`Lane::Desktop`] next, when the action needs the shared desktop lane.
/// 3. Per-window turn last, so physical actions in one window never interleave
///    even when one of them bypassed the shared desktop lane.
///
/// Browser tools take no desktop lane: they are not physical desktop actions,
/// so [`requires_desktop_coordination`] is false for them. The browser
/// operations that mutate a tab serialize on the browser engine's
/// `MutationGates` instead. Nothing takes the desktop lane and then a
/// browser gate.
#[derive(Default)]
pub(crate) struct InputAdmission {
    pid: Option<PidLane>,
    pub(crate) desktop: Option<DesktopCall>,
    window: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl InputAdmission {
    /// Admit the call to `lane`. A pid lane refuses at once while other text
    /// input to that window runs. The desktop lane waits its turn, and
    /// refuses only behind a worker that outlived its call.
    pub(crate) async fn admit(&mut self, lane: Lane) -> Result<(), ToolResult> {
        match lane {
            Lane::Pid(pid, window) => self.pid = Some(PidLane::claim(pid, window)?),
            Lane::Desktop => self.desktop = Some(DesktopCall::acquire().await?),
        }
        Ok(())
    }

    /// Serialize physical actions targeting the same `window` handle.
    pub(crate) async fn admit_window(&mut self, window: u64) {
        self.window = Some(window_turn(window).await);
    }
}

fn active_text_input_pids() -> &'static Mutex<HashSet<(i64, u64)>> {
    static ACTIVE: OnceLock<Mutex<HashSet<(i64, u64)>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Text input to one window of a process, released on drop.
#[derive(Debug)]
struct PidLane(i64, u64);

impl PidLane {
    fn claim(pid: i64, window: u64) -> Result<Self, ToolResult> {
        let mut active = active_text_input_pids()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let overlaps = |&(p, w): &(i64, u64)| p == pid && (w == window || w == 0 || window == 0);
        if active.iter().any(overlaps) {
            return Err(Lane::Pid(pid, window).busy_refusal());
        }
        active.insert((pid, window));
        Ok(Self(pid, window))
    }
}

impl Drop for PidLane {
    fn drop(&mut self) {
        active_text_input_pids()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&(self.0, self.1));
    }
}

async fn window_turn(window: u64) -> tokio::sync::OwnedMutexGuard<()> {
    type Turns = HashMap<u64, Weak<tokio::sync::Mutex<()>>>;
    static TURNS: OnceLock<Mutex<Turns>> = OnceLock::new();
    let turn = {
        let mut turns = TURNS
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        turns.retain(|_, turn| turn.strong_count() > 0);
        match turns.get(&window).and_then(Weak::upgrade) {
            Some(turn) => turn,
            None => {
                let turn = Arc::default();
                turns.insert(window, Arc::downgrade(&turn));
                turn
            }
        }
    };
    match turn.clone().try_lock_owned() {
        Ok(guard) => guard,
        Err(_) => turn.lock_owned().await,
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
    target: &Target,
    independent_lane: bool,
) -> bool {
    if !is_physical_desktop_action(tool) {
        return false;
    }
    // Only an implementation-attested, exact-window background route can
    // leave the shared lane. Explicit desktop and foreground calls never do.
    let exact_background_window = target.pid.is_some_and(|pid| pid > 0)
        && target.window_id.is_some_and(|id| id > 0)
        && target.scope != crate::screen_lock::LockScope::DesktopInput
        && target.delivery != Some(RequestedDelivery::Foreground);
    !(independent_lane && exact_background_window)
}

#[cfg(test)]
mod tests {
    use super::{window_turn, InputAdmission, Lane};
    use std::time::Duration;
    use tokio::time::timeout;

    #[tokio::test]
    async fn text_input_to_different_windows_of_one_pid_runs_side_by_side() {
        let pid = 8_675_420;
        let whole = Lane::for_text_input("type_text", Some(pid), None)
            .expect("pid-scoped text input takes a pid lane");
        assert_eq!(whole, Lane::Pid(pid, 0));
        assert_eq!(Lane::for_text_input("type_text", Some(0), None), None);
        let window = |w: u64| {
            Lane::for_text_input("type_text", Some(pid), Some(w))
                .expect("window-scoped text input takes a lane")
        };
        assert_eq!(window(11), Lane::Pid(pid, 11));

        let mut first = InputAdmission::default();
        first.admit(window(11)).await.unwrap();
        let mut second = InputAdmission::default();
        second
            .admit(window(12))
            .await
            .expect("another window of the same pid has its own lane");

        let refusal = InputAdmission::default()
            .admit(window(11))
            .await
            .expect_err("two typists in one window still take turns");
        assert_eq!(
            refusal.structured_content.as_ref().unwrap()["refusal"]["lane"],
            serde_json::json!({"kind": "pid", "pid": pid, "window_id": 11})
        );
        let whole_refusal = InputAdmission::default()
            .admit(whole)
            .await
            .expect_err("a whole-process claim overlaps every window");
        assert_eq!(
            whole_refusal.structured_content.as_ref().unwrap()["refusal"]["lane"],
            serde_json::json!({"kind": "pid", "pid": pid})
        );

        drop((first, second));
        let mut all = InputAdmission::default();
        all.admit(whole).await.expect("every window is free again");
        InputAdmission::default()
            .admit(window(11))
            .await
            .expect_err("a window overlaps a whole-process claim");
    }

    #[tokio::test]
    async fn actions_in_one_window_take_turns_and_other_windows_do_not_wait() {
        let (window, other) = (8_675_421, 8_675_422);
        let held = window_turn(window).await;
        let soon = Duration::from_millis(50);
        assert!(timeout(soon, window_turn(window)).await.is_err());
        assert!(timeout(soon, window_turn(other)).await.is_ok());
        drop(held);
        assert!(timeout(soon, window_turn(window)).await.is_ok());
    }
}
