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

/// What a call's input is serialized on: the process-wide desktop, text input
/// to one window of a process (window 0 is every window of it), or one window
/// by its [`Os::window_turn`](crate::os::Os::window_turn) key. Each refuses
/// with `input_busy` and its own `lane`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lane {
    Desktop,
    Pid(i64, u64),
    Window(u64),
}

impl Lane {
    /// The pid lane a call needs: `type_text` to one window of a process, or
    /// to the whole process without a window or on an OS with no window lanes.
    /// Desktop-scoped text input has no stable process identity and takes only
    /// the desktop.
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
            Lane::Window(window) => (
                format!("a previous call's input to window {window} is still finishing: its call ended, but its worker still holds the window; retry once it has stopped"),
                serde_json::json!({"kind": "window", "window_id": window}),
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
/// 3. [`Lane::Window`] last, on an OS whose background keyboard input can
///    leave the desktop lane. Every physical action on a window takes it, so
///    none interleaves with that input. Input that names no window can reach
///    any, so it takes every window in use and sends new input to the desktop
///    lane meanwhile. A call that holds only a window never waits for another
///    lane.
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
    window: Option<WindowCall>,
}

impl InputAdmission {
    /// Admit the call to `lane`. A pid lane refuses at once while other text
    /// input to that window runs. The desktop and window lanes wait their turn,
    /// and refuse only behind a worker that outlived its call.
    pub(crate) async fn admit(&mut self, lane: Lane) -> Result<(), ToolResult> {
        match lane {
            Lane::Pid(pid, window) => self.pid = Some(PidLane::claim(pid, window)?),
            Lane::Desktop => self.desktop = Some(DesktopCall::acquire().await?),
            Lane::Window(window) => {
                let lane = window_lanes().get(window);
                self.window = Some(WindowCall::acquire(vec![lane], None).await?);
            }
        }
        Ok(())
    }

    /// Admit input to `window` that needs no desktop lane, or say that it has
    /// to take that lane after all.
    pub(crate) async fn admit_off_desktop(&mut self, window: u64) -> Result<bool, ToolResult> {
        let Some(lane) = window_lanes().get_off_desktop(window) else {
            return Ok(false);
        };
        self.window = Some(WindowCall::acquire(vec![lane], None).await?);
        Ok(true)
    }

    /// Admit input that names no window and may reach any of them.
    pub(crate) async fn admit_every_window(&mut self) -> Result<(), ToolResult> {
        let (closed, lanes) = window_lanes().close();
        self.window = Some(WindowCall::acquire(lanes, Some(closed)).await?);
        Ok(())
    }

    pub(crate) fn window_lease(&self) -> Option<WindowLease> {
        Some(self.window.as_ref()?.0.clone())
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

/// One action at a time on what `lane` names.
struct InputLane {
    lane: Lane,
    lock: Arc<tokio::sync::Mutex<()>>,
    state: Mutex<LaneState>,
    orphaned: tokio::sync::Notify,
    generations: AtomicU64,
    stale_wait: Duration,
}

/// Who holds a lane. Only [`InputLane::acquire`], [`DesktopLease::try_claim`],
/// the end of the holding call and the drop of the hold's last lease change it.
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

fn desktop_lane() -> &'static Arc<InputLane> {
    static LANE: OnceLock<Arc<InputLane>> = OnceLock::new();
    LANE.get_or_init(|| Arc::new(InputLane::new(Lane::Desktop, STALE_LANE_WAIT)))
}

/// The lanes of the windows that calls hold or await.
#[derive(Default)]
struct WindowLanes(Mutex<OpenWindows>);

#[derive(Default)]
struct OpenWindows {
    lanes: HashMap<u64, Weak<InputLane>>,
    /// Alive while input that names no window waits or runs.
    closed: Weak<()>,
}

fn window_lanes() -> &'static WindowLanes {
    static LANES: OnceLock<WindowLanes> = OnceLock::new();
    LANES.get_or_init(WindowLanes::default)
}

impl WindowLanes {
    fn open(&self) -> std::sync::MutexGuard<'_, OpenWindows> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn get(&self, window: u64) -> Arc<InputLane> {
        self.open().lane(window)
    }

    /// `None` while input that names no window waits or runs.
    fn get_off_desktop(&self, window: u64) -> Option<Arc<InputLane>> {
        let mut open = self.open();
        (open.closed.strong_count() == 0).then(|| open.lane(window))
    }

    /// Send new input to the desktop lane until the token drops, and return
    /// the lanes of the input already admitted.
    fn close(&self) -> (Arc<()>, Vec<Arc<InputLane>>) {
        let mut open = self.open();
        let closed = open.closed.upgrade().unwrap_or_default();
        open.closed = Arc::downgrade(&closed);
        let lanes = open.lanes.values().filter_map(Weak::upgrade).collect();
        (closed, lanes)
    }
}

impl OpenWindows {
    fn lane(&mut self, window: u64) -> Arc<InputLane> {
        self.lanes.retain(|_, lane| lane.strong_count() > 0);
        if let Some(lane) = self.lanes.get(&window).and_then(Weak::upgrade) {
            return lane;
        }
        let lane = Arc::new(InputLane::new(Lane::Window(window), STALE_LANE_WAIT));
        self.lanes.insert(window, Arc::downgrade(&lane));
        lane
    }
}

fn lock_state(state: &Mutex<LaneState>) -> std::sync::MutexGuard<'_, LaneState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl InputLane {
    fn new(lane: Lane, stale_wait: Duration) -> Self {
        Self {
            lane,
            lock: Arc::new(tokio::sync::Mutex::new(())),
            state: Mutex::new(LaneState::Free),
            orphaned: tokio::sync::Notify::new(),
            generations: AtomicU64::new(0),
            stale_wait,
        }
    }

    /// Wait for the lane. Waiting behind a call still running is ordinary
    /// serialization; waiting behind a worker that outlived its call gives
    /// up after `stale_wait` with an `input_busy` refusal.
    async fn acquire(self: &Arc<Self>) -> Result<Arc<HeldLane>, ToolResult> {
        // Avoid yielding the dispatch task when the lane is uncontended. On
        // Windows, that yield creates a window in which the foreground target
        // can lose keyboard eligibility between the fixture's focus proof and
        // SendInput. Contended runtimes still wait and serialize through the
        // same mutex.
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
                            return Err(self.lane.busy_refusal());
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
        Ok(self.hold(guard))
    }

    fn hold(self: &Arc<Self>, guard: tokio::sync::OwnedMutexGuard<()>) -> Arc<HeldLane> {
        let gen = self.generations.fetch_add(1, Ordering::Relaxed) + 1;
        *lock_state(&self.state) = LaneState::Held { gen };
        Arc::new(HeldLane {
            _guard: guard,
            lane: self.clone(),
            gen,
        })
    }
}

/// It owns its lane, so [`WindowLanes`] cannot replace one that is still held.
/// The guard unlocks the lane before the lane is let go.
struct HeldLane {
    _guard: tokio::sync::OwnedMutexGuard<()>,
    lane: Arc<InputLane>,
    gen: u64,
}

impl HeldLane {
    /// The holding call ends. While a worker still has a lease, that orphans
    /// the hold.
    fn end_call(self: Arc<Self>) {
        let (lane, gen) = (self.lane.clone(), self.gen);
        // If this was the hold's last lease, the lane is free now, and a
        // successor may already hold it. If it was not, a worker still holds
        // the lane, unless it stopped since: then its drop freed it.
        drop(self);
        let mut state = lock_state(&lane.state);
        if matches!(*state, LaneState::Held { gen: current } if current == gen) {
            *state = LaneState::Orphaned {
                gen,
                since: tokio::time::Instant::now(),
            };
            lane.orphaned.notify_waiters();
        }
    }
}

impl Drop for HeldLane {
    fn drop(&mut self) {
        // Runs before `_guard` unlocks the lane for the next holder, so the
        // state is still this hold's.
        let mut state = lock_state(&self.lane.state);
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
            .map(|g| Self(lane.hold(g)))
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
        let held = desktop_lane().acquire().await?;
        crate::desktop_state::acquired();
        Ok(Self(Some(DesktopLease(held))))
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
        if let Some(DesktopLease(held)) = self.0.take() {
            held.end_call()
        }
    }
}

/// One physical action's hold on its window, or on every window. The call's
/// [`Dispatch`](crate::desktop_state::Dispatch) hands a clone to each blocking
/// worker, so the windows stay busy until the last of them stops.
#[derive(Clone)]
pub(crate) struct WindowLease {
    held: Vec<Arc<HeldLane>>,
    _closed: Option<Arc<()>>,
}

/// The dispatching call's own hold on its windows, like [`DesktopCall`].
struct WindowCall(WindowLease);

impl WindowCall {
    async fn acquire(
        lanes: Vec<Arc<InputLane>>,
        closed: Option<Arc<()>>,
    ) -> Result<Self, ToolResult> {
        let mut call = Self(WindowLease {
            held: Vec::with_capacity(lanes.len()),
            _closed: closed,
        });
        for lane in lanes {
            call.0.held.push(lane.acquire().await?);
        }
        Ok(call)
    }
}

impl Drop for WindowCall {
    fn drop(&mut self) {
        for held in self.0.held.drain(..) {
            held.end_call()
        }
    }
}

pub(crate) fn is_physical_desktop_action(tool: &str) -> bool {
    cua_driver_contract::is_desktop_action_result_tool(tool)
        || matches!(tool, "bring_to_front" | "select_browser_tab")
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
    use super::{InputAdmission, Lane, WindowCall, WindowLanes, STALE_LANE_WAIT};
    use crate::desktop_state::{spawn_blocking, Dispatch};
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

    async fn turn(lanes: &WindowLanes, window: u64) -> WindowCall {
        let lanes = vec![lanes.get(window)];
        WindowCall::acquire(lanes, None).await.unwrap()
    }

    #[tokio::test]
    async fn actions_in_one_window_take_turns_and_other_windows_do_not_wait() {
        let lanes = WindowLanes::default();
        let held = turn(&lanes, 1).await;
        let soon = Duration::from_millis(50);
        assert!(timeout(soon, turn(&lanes, 1)).await.is_err());
        assert!(timeout(soon, turn(&lanes, 2)).await.is_ok());
        drop(held);
        assert!(timeout(soon, turn(&lanes, 1)).await.is_ok());
    }

    #[tokio::test]
    async fn input_that_names_no_window_waits_for_every_window_and_admits_none() {
        let lanes = WindowLanes::default();
        let typing = [turn(&lanes, 1).await, turn(&lanes, 2).await];
        let (closed, open) = lanes.close();
        let every = WindowCall::acquire(open, Some(closed));
        tokio::pin!(every);
        for typist in typing {
            assert!(futures_util::poll!(every.as_mut()).is_pending());
            assert!(lanes.get_off_desktop(3).is_none());
            drop(typist);
        }
        let every = every.await.unwrap();
        let worker = every.0.clone();
        drop(every);
        assert!(lanes.get_off_desktop(3).is_none(), "its worker still runs");
        drop(worker);
        assert!(lanes.get_off_desktop(3).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_worker_that_outlives_its_call_keeps_the_window_busy() {
        let lanes = WindowLanes::default();
        let window = 8_675_423;
        let call = turn(&lanes, window).await;
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let worker = Dispatch::current()
            .holding(Some(call.0.clone()))
            .run(|| spawn_blocking(move || stopped.recv()));
        let lane = std::sync::Arc::downgrade(&lanes.get(window));
        drop(call);
        assert!(
            std::ptr::eq(lane.as_ptr(), &*lanes.get(window)),
            "a lane still held is never replaced"
        );

        {
            let waiting = WindowCall::acquire(vec![lanes.get(window)], None);
            tokio::pin!(waiting);
            assert!(futures_util::poll!(waiting.as_mut()).is_pending());
            tokio::time::advance(STALE_LANE_WAIT - Duration::from_millis(1)).await;
            assert!(futures_util::poll!(waiting.as_mut()).is_pending());
            tokio::time::advance(Duration::from_millis(1)).await;
            let refusal = waiting.await.err().unwrap().structured_content.unwrap();
            assert_eq!(refusal["refusal"]["code"], "input_busy");
            assert_eq!(
                refusal["refusal"]["lane"],
                serde_json::json!({"kind": "window", "window_id": window})
            );
        }

        stop.send(()).unwrap();
        worker.await.unwrap().unwrap();
        drop(turn(&lanes, window).await);
        assert!(lane.upgrade().is_none(), "an idle lane is forgotten");
    }
}
