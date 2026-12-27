// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The AT-SPI connection, its event subscription and the deadlines every call runs under.
//!
//! The connection and its subscription live as long as the process: toolkits
//! only publish events, and Chromium only builds its tree, while a client
//! listens. Waits end on those events, not on a timer.

use super::*;

/// Per-call D-Bus timeout: a single unresponsive accessible (common in large,
/// lazily-built trees like Chromium's) must not stall the whole walk.
pub(super) const CALL_TIMEOUT: Duration = Duration::from_secs(3);

/// Overall budget for one tree walk / operation.
pub(super) const OP_TIMEOUT: Duration = Duration::from_secs(25);

/// Startup may run before `serve` binds its socket or MCP reads stdin. A
/// reachable but wedged accessibility bus must not hold either entry point
/// forever. The worker is deliberately left running after this readiness
/// budget so a late registry reply can still establish the process-lifetime
/// listener.
pub(super) const LISTENER_STARTUP_TIMEOUT: Duration = Duration::from_secs(3);

tokio::task_local! {
    /// Wall-clock deadline for the AT-SPI operation currently running on the
    /// runtime. Every [`call`] clamps its per-call timeout to what is left of
    /// it, so a 1 s tool budget really is 1 s even when a single node would
    /// otherwise be allowed the full [`CALL_TIMEOUT`]. Set via [`bounded_for`]
    /// / [`walk_tree_bounded_with_timeout`]; absent for legacy callers.
    pub(super) static OP_DEADLINE: tokio::time::Instant;
}

/// Time left on the current operation's deadline, or [`CALL_TIMEOUT`] when no
/// deadline is in scope.
pub(super) fn remaining_budget() -> Duration {
    OP_DEADLINE
        .try_with(|deadline| deadline.saturating_duration_since(tokio::time::Instant::now()))
        .unwrap_or(CALL_TIMEOUT)
}

/// True once the current operation's deadline has passed (never for callers
/// that did not set one).
pub(super) fn deadline_passed() -> bool {
    OP_DEADLINE
        .try_with(|deadline| tokio::time::Instant::now() >= *deadline)
        .unwrap_or(false)
}

/// Run `fut` with [`CALL_TIMEOUT`] (clamped to the operation deadline when one
/// is in scope); `None` on timeout so the caller can skip the node and keep
/// walking rather than blocking forever.
pub(super) async fn call<T>(fut: impl Future<Output = T>) -> Option<T> {
    let budget = remaining_budget().min(CALL_TIMEOUT);
    if budget.is_zero() {
        return None;
    }
    tokio::time::timeout(budget, fut).await.ok()
}

/// [`call`] capped at half the remaining budget, for a step that another walk
/// may own: waiting on it must leave this walk time to walk.
pub(super) async fn within_half_budget<T>(fut: impl Future<Output = T>) -> Option<T> {
    let budget = remaining_budget().min(CALL_TIMEOUT) / 2;
    if budget.is_zero() {
        return None;
    }
    tokio::time::timeout(budget, fut).await.ok()
}

/// Run a *synchronous, blocking* closure (typically a raw X11 round-trip via
/// `x11rb::RustConnection`, which has no built-in socket timeout) off the
/// current task and bound how long the caller waits for it.
///
/// This exists because `tokio::time::timeout` around an `.await` only helps
/// when the wrapped future actually yields control back to the runtime at
/// its await points; a plain synchronous call made directly inside an async
/// fn (no `.await` inside it) blocks the executor thread for its full
/// duration regardless of any `timeout`/`timeout_at` wrapped around the
/// *outer* future, because that outer future never gets polled again until
/// the blocking call returns. `get_window_state`'s bounds phase hit exactly
/// this on LibreOffice: `window_to_screen_offset`/`x11_window_origin` open a
/// fresh X11 connection and block on `GetGeometry`/`TranslateCoordinates`
/// replies with no timeout, and when the X server is slow to answer (busy
/// servicing LibreOffice's own heavy repaint traffic) that single call could
/// run for many seconds — well past `timeout_ms` — with none of the AT-SPI
/// D-Bus deadline machinery able to see or bound it (#42).
///
/// `spawn_blocking` moves the closure to a dedicated blocking-pool thread so
/// the timeout here can make the *caller* proceed with `None`; the orphaned
/// thread may still be blocked on the X server afterward (there is no way to
/// cancel a live X11 socket read), but that no longer holds up the walk or
/// consumes the operation's wall-clock budget.
pub(super) async fn bounded_blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let budget = remaining_budget().min(CALL_TIMEOUT);
    if budget.is_zero() {
        return None;
    }
    match tokio::time::timeout(budget, tokio::task::spawn_blocking(f)).await {
        Ok(Ok(value)) => Some(value),
        _ => None,
    }
}

pub(super) async fn before_snapshot_deadline<T>(
    deadline: tokio::time::Instant,
    work: impl Future<Output = T>,
) -> std::result::Result<T, tokio::time::error::Elapsed> {
    tokio::time::timeout_at(deadline, work).await
}

/// Drive an AT-SPI op `work` on the runtime, bounded by [`OP_TIMEOUT`].
///
/// Individual interface calls are each bounded by [`call`], and `app_for_pid` /
/// `collect_visited` carry their own deadlines — but not every internal await is
/// wrapped (e.g. the EditableText writes in `write_into_editable`, the proxy
/// builds in `app_for_pid`), and an app that holds a modal grab can leave one of
/// those unwrapped round-trips pending indefinitely. `walk_tree` already guards
/// itself this way; this helper applies the same backstop to every other public
/// entry point so a modal/wedged app can never hang the caller (the daemon, an
/// MCP client) past OP_TIMEOUT (#1936). On timeout it yields `on_timeout` — the
/// graceful "couldn't complete" value, so e.g. `type_text` falls back to XTEST.
pub(super) fn bounded<T>(
    work: impl Future<Output = Result<T>>,
    on_timeout: impl FnOnce() -> Result<T>,
) -> Result<T> {
    bounded_for(OP_TIMEOUT, work, on_timeout)
}

/// [`bounded`] with an explicit budget. The budget is also installed as the
/// operation deadline, so every inner [`call`] shortens itself to what is
/// left and the walk returns *partial* results before the outer timeout fires
/// (the outer timeout is a backstop for un-wrapped awaits only).
pub(super) fn bounded_for<T>(
    budget: Duration,
    work: impl Future<Output = Result<T>>,
    on_timeout: impl FnOnce() -> Result<T>,
) -> Result<T> {
    runtime().block_on(async move {
        let deadline = tokio::time::Instant::now() + budget;
        let backstop = deadline + Duration::from_millis(500);
        match tokio::time::timeout_at(backstop, OP_DEADLINE.scope(deadline, work)).await {
            Ok(r) => r,
            Err(_) => on_timeout(),
        }
    })
}

/// Budget for AT-SPI queries that run *inside* an input action (hit-testing a
/// pixel click, classifying the focused widget, locating an editable). These
/// must never stall the action on a slow app: a miss simply falls through to
/// the next delivery rung.
pub(crate) const INPUT_QUERY_BUDGET: Duration = Duration::from_millis(1500);

/// Budget for resolving an element index against a fresh walk when no cached
/// snapshot answers it. Larger than [`INPUT_QUERY_BUDGET`] because the caller
/// named a specific element and a miss is an error, not a fallback.
pub(crate) const INDEX_RESOLVE_BUDGET: Duration = Duration::from_secs(6);

/// Budget the toolkit lookup in front of an EditableText write leaves unspent,
/// so the write itself still answers before the operation's deadline.
pub(super) const EDITABLE_WRITE_RESERVE: Duration = Duration::from_millis(250);

/// Budget a walk in front of an EditableText write leaves unspent: the toolkit
/// lookup gets what is above [`EDITABLE_WRITE_RESERVE`].
pub(super) const EDITABLE_WALK_RESERVE: Duration = Duration::from_millis(500);

/// The event listener and the connection are driven by the session bus worker.
pub(super) static SHARED_CONNECTION: tokio::sync::OnceCell<AccessibilityConnection> =
    tokio::sync::OnceCell::const_new();

/// Keep one AT-SPI connection and registry registration alive for the daemon
/// lifetime. WebKitGTK only publishes its WebProcess accessibility subtree
/// while the registry reports an interested listener.
pub(super) async fn shared_connection() -> Result<&'static AccessibilityConnection> {
    SHARED_CONNECTION
        .get_or_try_init(|| async {
            let conn = connect_accessibility_bus()
                .await
                .map_err(|error| anyhow!("AT-SPI connect failed: {error}"))?;
            if let Err(error) = conn.add_registry_event::<atspi::ObjectEvents>().await {
                tracing::debug!("AT-SPI object-event registration failed: {error}");
            }
            // Subscribe to focus changes so `focused_is_editable` / typing can
            // find the focused widget in O(1) instead of walking the tree.
            if let Err(error) = conn
                .register_event::<atspi::events::object::StateChangedEvent>()
                .await
            {
                tracing::debug!("AT-SPI state-changed subscription failed: {error}");
            }
            // Grids (LibreOffice Calc) keep the focus on the table and report
            // the current cell as its active descendant.
            if let Err(error) = conn
                .register_event::<atspi::events::object::ActiveDescendantChangedEvent>()
                .await
            {
                tracing::debug!("AT-SPI active-descendant subscription failed: {error}");
            }
            Ok(conn)
        })
        .await
        .inspect(|conn| {
            static TRACKER: OnceLock<()> = OnceLock::new();
            TRACKER.get_or_init(|| spawn_focus_tracker(conn));
        })
}

/// Join the accessibility bus the session's applications registered on.
/// libatspi, and with it every toolkit bridge and pyatspi, takes
/// `AT_SPI_BUS_ADDRESS` before it asks `org.a11y.Bus.GetAddress`. Asking only
/// `GetAddress` joined a bus without the applications' registry whenever the
/// two disagreed, so listener startup stalled and every walk timed out
/// (#4874).
pub(super) async fn connect_accessibility_bus(
) -> std::result::Result<AccessibilityConnection, atspi::AtspiError> {
    if let Some(address) = session_accessibility_bus(std::env::var("AT_SPI_BUS_ADDRESS").ok()) {
        match address.parse() {
            Ok(parsed) => {
                match AccessibilityConnection::from_address(parsed).await {
                    Ok(conn) => return Ok(conn),
                    Err(error) => {
                        tracing::debug!("AT_SPI_BUS_ADDRESS {address} unreachable ({error}); asking org.a11y.Bus")
                    }
                }
            }
            Err(error) => {
                tracing::debug!(
                    "AT_SPI_BUS_ADDRESS {address:?} invalid ({error}); asking org.a11y.Bus"
                )
            }
        }
    }
    AccessibilityConnection::new().await
}

/// `AT_SPI_BUS_ADDRESS` as libatspi reads it: an empty value is unset.
pub(super) fn session_accessibility_bus(environment: Option<String>) -> Option<String> {
    environment.filter(|address| !address.is_empty())
}

/// Object path of the accessible that most recently reported `focused=true`,
/// keyed by the emitting application's bus name. Maintained by
/// [`spawn_focus_tracker`]; consulted by the focus-aware typing paths.
pub(super) fn focus_map() -> &'static std::sync::Mutex<std::collections::HashMap<String, String>> {
    static MAP: OnceLock<std::sync::Mutex<std::collections::HashMap<String, String>>> =
        OnceLock::new();
    MAP.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Object path of the active descendant most recently reported per bus
/// (`object:active-descendant-changed`): the current cell of a focused grid.
pub(super) fn active_descendant_map(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, String>> {
    static MAP: OnceLock<std::sync::Mutex<std::collections::HashMap<String, String>>> =
        OnceLock::new();
    MAP.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Record the focused-object path for `bus` from one `object:state-changed:focused` event.
pub(super) fn note_focus_event(bus: &str, path: &str, enabled: bool) {
    let mut map = focus_map().lock().unwrap();
    if enabled {
        map.insert(bus.to_owned(), path.to_owned());
    } else if map.get(bus).is_some_and(|current| current == path) {
        map.remove(bus);
    }
}

/// Consume the shared connection's event stream for the daemon lifetime,
/// remembering the last focused accessible per application bus.
pub(super) fn spawn_focus_tracker(conn: &'static AccessibilityConnection) {
    runtime().spawn(async move {
        use futures_util::StreamExt;
        let stream = conn.event_stream();
        futures_util::pin_mut!(stream);
        while let Some(event) = stream.next().await {
            if let Ok(atspi::Event::Object(atspi::ObjectEvents::ActiveDescendantChanged(active))) =
                &event
            {
                if let Some(bus) = active.item.name_as_str() {
                    active_descendant_map()
                        .lock()
                        .unwrap()
                        .insert(bus.to_owned(), active.descendant.path_as_str().to_owned());
                }
                continue;
            }
            let Ok(atspi::Event::Object(atspi::ObjectEvents::StateChanged(changed))) = event else {
                continue;
            };
            if changed.state != State::Focused {
                continue;
            }
            let Some(bus) = changed.item.name_as_str() else {
                continue;
            };
            note_focus_event(bus, changed.item.path_as_str(), changed.enabled);
        }
        tracing::debug!("AT-SPI focus tracker stream ended");
    });
}

/// The accessible that currently holds keyboard focus inside `pid`'s
/// application, resolved from the focus-event log (no tree walk). `None` when
/// no focus event was seen for the app or the recorded object no longer
/// reports `Focused`.
pub(super) async fn focused_accessible_via_events<'a>(
    conn: &'a AccessibilityConnection,
    pid: u32,
) -> Option<(AccessibleProxy<'a>, ObjectRef)> {
    let app = app_for_pid(conn, pid).await.ok()??;
    let bus = app.inner().destination().to_string();
    let path = focus_map().lock().unwrap().get(&bus).cloned()?;
    let oref = RawObjectRef {
        name: bus.clone(),
        path: path.clone(),
    };
    let acc = call(accessible_for(conn, &oref)).await?.ok()?;
    let state = call(acc.get_state()).await?.ok()?;
    if !state.contains(State::Focused) {
        tracing::debug!("focus log for {bus} is stale ({path} no longer focused)");
        return None;
    }
    Some((acc, ObjectRef { bus, path }))
}

/// Establish the process-lifetime listener before accessibility-aware apps are
/// launched. Idempotent; later calls reuse the same connection.
pub fn ensure_listener_active() -> Result<()> {
    wait_for_listener_startup(LISTENER_STARTUP_TIMEOUT, || {
        runtime().block_on(async { shared_connection().await.map(|_| ()) })
    })
}

pub(super) fn wait_for_listener_startup(
    timeout: Duration,
    connect: impl FnOnce() -> Result<()> + Send + 'static,
) -> Result<()> {
    let (completed_tx, completed_rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("cua-atspi-listener".into())
        .spawn(move || {
            let _ = completed_tx.send(connect());
        })
        .map_err(|error| anyhow!("could not spawn AT-SPI listener initialization: {error}"))?;

    match completed_rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(anyhow!(
            "AT-SPI listener initialization did not complete within {} ms; continuing in the background",
            timeout.as_millis()
        )),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err(anyhow!("AT-SPI listener initialization thread panicked"))
        }
    }
}

/// The AT-SPI object signals of one accessible, or of a whole application, as
/// reasons to read a fact again. Nothing is subscribed until a first read of
/// the fact did not hold.
pub(crate) struct Changes {
    pub(super) bus: String,
    pub(super) path: Option<String>,
    /// `Some(None)` once a subscription failed.
    pub(super) signals: Option<Option<Signals>>,
}

impl Changes {
    pub(crate) fn of(object: &ObjectRef) -> Self {
        Self {
            path: Some(object.path.clone()),
            ..Self::of_app(object)
        }
    }

    /// Changes anywhere in the application that owns `object`.
    pub(crate) fn of_app(object: &ObjectRef) -> Self {
        Self {
            bus: object.bus.clone(),
            path: None,
            signals: None,
        }
    }

    pub(super) async fn subscribe(&self, connection: &zbus::Connection) -> zbus::Result<Signals> {
        let mut rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(self.bus.as_str())?
            .interface("org.a11y.atspi.Event.Object")?;
        if let Some(path) = &self.path {
            rule = rule.path(path.as_str())?;
        }
        Signals::subscribe(connection, rule.build()).await
    }

    /// Pause between two reads of the fact, for at most `left`, until a change
    /// is announced. Without signals the pause is `unfed`. The first call only
    /// subscribes, because the change may have come before the subscription.
    pub(super) async fn pause_on(
        &mut self,
        connection: &zbus::Connection,
        unfed: Duration,
        left: Duration,
    ) {
        match &mut self.signals {
            Some(signals) => Signals::pause(signals, unfed, left).await,
            None => {
                let signals = tokio::time::timeout(left, self.subscribe(connection)).await;
                self.signals = Some(signals.ok().and_then(zbus::Result::ok));
            }
        }
    }

    /// [`Self::pause_on`] on the shared connection, blocking.
    pub(crate) fn pause(&mut self, unfed: Duration, left: Duration) {
        runtime().block_on(async {
            match tokio::time::timeout(left, shared_connection()).await {
                Ok(Ok(shared)) => self.pause_on(shared.connection(), unfed, left).await,
                _ => tokio::time::sleep(unfed.min(left)).await,
            }
        });
    }
}

#[cfg(test)]
mod session_accessibility_bus_tests {
    use super::session_accessibility_bus;

    #[test]
    fn unset_or_empty_leaves_org_a11y_bus_to_answer() {
        assert_eq!(session_accessibility_bus(None), None);
        assert_eq!(session_accessibility_bus(Some(String::new())), None);
    }
}

#[cfg(test)]
mod listener_startup_tests {
    use super::wait_for_listener_startup;
    use anyhow::anyhow;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    };
    use std::time::{Duration, Instant};

    #[test]
    fn healthy_listener_initialization_completes_before_readiness_returns() {
        let initialized = Arc::new(AtomicBool::new(false));
        let initialized_in_worker = initialized.clone();

        wait_for_listener_startup(Duration::from_secs(1), move || {
            initialized_in_worker.store(true, Ordering::SeqCst);
            Ok(())
        })
        .expect("healthy listener startup");

        assert!(initialized.load(Ordering::SeqCst));
    }

    #[test]
    fn unreachable_listener_initialization_returns_its_error() {
        let error = wait_for_listener_startup(Duration::from_secs(1), || {
            Err(anyhow!("synthetic AT-SPI connection failure"))
        })
        .expect_err("unreachable listener must fail");

        assert!(error
            .to_string()
            .contains("synthetic AT-SPI connection failure"));
    }

    #[test]
    fn stalled_listener_is_bounded_and_keeps_initializing_in_background() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let gate_in_worker = gate.clone();
        let completed = Arc::new(AtomicBool::new(false));
        let completed_in_worker = completed.clone();
        let started_at = Instant::now();

        let error = wait_for_listener_startup(Duration::from_millis(50), move || {
            let (lock, ready) = &*gate_in_worker;
            let released = lock.lock().expect("listener gate lock");
            drop(
                ready
                    .wait_while(released, |released| !*released)
                    .expect("listener gate wait"),
            );
            completed_in_worker.store(true, Ordering::SeqCst);
            Ok(())
        })
        .expect_err("stalled listener must exceed the readiness budget");

        assert!(error.to_string().contains("continuing in the background"));
        assert!(
            started_at.elapsed() < Duration::from_secs(1),
            "stalled initialization exceeded its bounded wait"
        );
        let (lock, ready) = &*gate;
        *lock.lock().expect("release listener gate") = true;
        ready.notify_one();

        let completion_deadline = Instant::now() + Duration::from_secs(1);
        while !completed.load(Ordering::SeqCst) && Instant::now() < completion_deadline {
            std::thread::yield_now();
        }
        assert!(
            completed.load(Ordering::SeqCst),
            "timed-out initialization worker was not allowed to finish"
        );
    }
}
