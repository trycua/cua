// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Native AT-SPI access over D-Bus via the `atspi` crate (zbus).
//!
//! Replaces the previous `python3 -c "import pyatspi; ..."` subprocess bridge:
//! no Python, `pyatspi`, or GObject-introspection typelibs are needed at
//! runtime. The zbus calls are async, so each public entry point drives a
//! small shared Tokio runtime via `block_on` (callers already invoke these
//! from `tokio::task::spawn_blocking`, so blocking here is safe).
//!
//! Element indices match the text produced by [`walk_tree`]: a depth-first,
//! pre-order traversal of the target application's windows, numbering the
//! nodes accepted by the shared [`is_indexable`] capability predicate.
//! `perform_action` and `set_value` index into that same ordered set.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use atspi::proxy::accessible::AccessibleProxy;
use atspi::proxy::action::ActionProxy;
use atspi::proxy::component::ComponentProxy;
use atspi::proxy::document::DocumentProxy;
use atspi::proxy::proxy_ext::ProxyExt;
use atspi::proxy::selection::SelectionProxy;
use atspi::proxy::text::TextProxy;
use atspi::proxy::value::ValueProxy;
use atspi::{CoordType, Interface, State, StateSet};
use atspi_connection::AccessibilityConnection;
use futures_util::StreamExt;

use super::{AtspiIdentity, AtspiNode};
use crate::session_bus::{runtime, Signals};
use crate::snapshot_queries::ReadAhead;
use crate::type_text_readback::{
    readback_text_range, READBACK_POLL_INTERVAL, READBACK_SETTLE_BUDGET,
};
use cua_driver_core::accessibility::Node;
use cua_driver_core::typed_text::{poll_readback, ReadbackValue, ReadbackVerdict};
use cua_driver_core::{
    accessibility::{
        walk::{anonymous_wrapper, child_depths, ParentChain},
        RowNote, RowText,
    },
    walk_budget::RowBudget,
};

pub(crate) mod browser_tabs;
pub mod hit;
pub(crate) mod hit_test;

/// Per-call D-Bus timeout: a single unresponsive accessible (common in large,
/// lazily-built trees like Chromium's) must not stall the whole walk.
const CALL_TIMEOUT: Duration = Duration::from_secs(3);
/// Overall budget for one tree walk / operation.
const OP_TIMEOUT: Duration = Duration::from_secs(25);
/// Startup may run before `serve` binds its socket or MCP reads stdin. A
/// reachable but wedged accessibility bus must not hold either entry point
/// forever. The worker is deliberately left running after this readiness
/// budget so a late registry reply can still establish the process-lifetime
/// listener.
const LISTENER_STARTUP_TIMEOUT: Duration = Duration::from_secs(3);

tokio::task_local! {
    /// Wall-clock deadline for the AT-SPI operation currently running on the
    /// runtime. Every [`call`] clamps its per-call timeout to what is left of
    /// it, so a 1 s tool budget really is 1 s even when a single node would
    /// otherwise be allowed the full [`CALL_TIMEOUT`]. Set via [`bounded_for`]
    /// / [`walk_tree_bounded_with_timeout`]; absent for legacy callers.
    static OP_DEADLINE: tokio::time::Instant;
}

/// Time left on the current operation's deadline, or [`CALL_TIMEOUT`] when no
/// deadline is in scope.
fn remaining_budget() -> Duration {
    OP_DEADLINE
        .try_with(|deadline| deadline.saturating_duration_since(tokio::time::Instant::now()))
        .unwrap_or(CALL_TIMEOUT)
}

/// True once the current operation's deadline has passed (never for callers
/// that did not set one).
fn deadline_passed() -> bool {
    OP_DEADLINE
        .try_with(|deadline| tokio::time::Instant::now() >= *deadline)
        .unwrap_or(false)
}

/// Run `fut` with [`CALL_TIMEOUT`] (clamped to the operation deadline when one
/// is in scope); `None` on timeout so the caller can skip the node and keep
/// walking rather than blocking forever.
async fn call<T>(fut: impl std::future::Future<Output = T>) -> Option<T> {
    let budget = remaining_budget().min(CALL_TIMEOUT);
    if budget.is_zero() {
        return None;
    }
    tokio::time::timeout(budget, fut).await.ok()
}

/// The AT-SPI role for `acc`, preferring the human-readable `GetRoleName`.
///
/// Some toolkits (AccessKit-backed ones such as GPUI apps) implement only
/// `GetRole` and the localized role name, so `GetRoleName` fails with
/// `UnknownMethod`. `libatspi` falls back to `GetRole` in that case; do the
/// same instead of reporting every element as having an empty role. A node
/// that timed out on `GetRoleName` is not asked again.
async fn accessible_role_name(acc: &AccessibleProxy<'_>) -> Option<Result<String, zbus::Error>> {
    match call(acc.get_role_name()).await {
        Some(Ok(name)) if !name.is_empty() => Some(Ok(name)),
        None => None,
        role_name => match call(acc.get_role()).await {
            Some(Ok(role)) => Some(Ok(role.name().to_owned())),
            Some(Err(error)) => Some(Err(error)),
            None => role_name,
        },
    }
}

/// [`accessible_role_name`] for a node of WebKitGTK's web process, whose
/// `GetRoleName` is blank for almost every node. The role it does name differs
/// from `GetRole` only for text, which `GetRole` calls `static`.
async fn web_process_role_name(acc: &AccessibleProxy<'_>) -> Option<Result<String, zbus::Error>> {
    match call(acc.get_role()).await? {
        Ok(role) if role != atspi::Role::Static => Some(Ok(role.name().to_owned())),
        _ => accessible_role_name(acc).await,
    }
}

/// [`call`] capped at half the remaining budget, for a step that another walk
/// may own: waiting on it must leave this walk time to walk.
async fn within_half_budget<T>(fut: impl std::future::Future<Output = T>) -> Option<T> {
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
async fn bounded_blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let budget = remaining_budget().min(CALL_TIMEOUT);
    if budget.is_zero() {
        return None;
    }
    match tokio::time::timeout(budget, tokio::task::spawn_blocking(f)).await {
        Ok(Ok(value)) => Some(value),
        _ => None,
    }
}

async fn before_snapshot_deadline<T>(
    deadline: tokio::time::Instant,
    work: impl std::future::Future<Output = T>,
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
fn bounded<T>(
    work: impl std::future::Future<Output = Result<T>>,
    on_timeout: impl FnOnce() -> Result<T>,
) -> Result<T> {
    bounded_for(OP_TIMEOUT, work, on_timeout)
}

/// [`bounded`] with an explicit budget. The budget is also installed as the
/// operation deadline, so every inner [`call`] shortens itself to what is
/// left and the walk returns *partial* results before the outer timeout fires
/// (the outer timeout is a backstop for un-wrapped awaits only).
fn bounded_for<T>(
    budget: Duration,
    work: impl std::future::Future<Output = Result<T>>,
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
const EDITABLE_WRITE_RESERVE: Duration = Duration::from_millis(250);
/// Budget a walk in front of an EditableText write leaves unspent: the toolkit
/// lookup gets what is above [`EDITABLE_WRITE_RESERVE`].
const EDITABLE_WALK_RESERVE: Duration = Duration::from_millis(500);

/// Emit a one-line diagnostic to stderr when `CUA_ATSPI_DEBUG` is set. The
/// driver's stderr is surfaced in the test logs, so this is how we see what the
/// native walk actually found in CI.
fn dbg_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("CUA_ATSPI_DEBUG").is_some())
}
macro_rules! dlog {
    ($($arg:tt)*) => {
        if dbg_enabled() { eprintln!("[cua-atspi] {}", format!($($arg)*)); }
    };
}

/// The event listener and the connection are driven by the session bus worker.
static SHARED_CONNECTION: tokio::sync::OnceCell<AccessibilityConnection> =
    tokio::sync::OnceCell::const_new();

/// Keep one AT-SPI connection and registry registration alive for the daemon
/// lifetime. WebKitGTK only publishes its WebProcess accessibility subtree
/// while the registry reports an interested listener.
async fn shared_connection() -> Result<&'static AccessibilityConnection> {
    SHARED_CONNECTION
        .get_or_try_init(|| async {
            let conn = connect_accessibility_bus()
                .await
                .map_err(|error| anyhow!("AT-SPI connect failed: {error}"))?;
            if let Err(error) = conn.add_registry_event::<atspi::ObjectEvents>().await {
                dlog!("AT-SPI object-event registration failed: {error}");
            }
            // Subscribe to focus changes so `focused_is_editable` / typing can
            // find the focused widget in O(1) instead of walking the tree.
            if let Err(error) = conn
                .register_event::<atspi::events::object::StateChangedEvent>()
                .await
            {
                dlog!("AT-SPI state-changed subscription failed: {error}");
            }
            // Grids (LibreOffice Calc) keep the focus on the table and report
            // the current cell as its active descendant.
            if let Err(error) = conn
                .register_event::<atspi::events::object::ActiveDescendantChangedEvent>()
                .await
            {
                dlog!("AT-SPI active-descendant subscription failed: {error}");
            }
            spawn_focus_tracker(conn.clone());
            Ok(conn)
        })
        .await
}

/// Join the accessibility bus the session's applications registered on.
/// libatspi, and with it every toolkit bridge and pyatspi, takes
/// `AT_SPI_BUS_ADDRESS` before it asks `org.a11y.Bus.GetAddress`. Asking only
/// `GetAddress` joined a bus without the applications' registry whenever the
/// two disagreed, so listener startup stalled and every walk timed out
/// (#4874).
async fn connect_accessibility_bus(
) -> std::result::Result<AccessibilityConnection, atspi::AtspiError> {
    if let Some(address) = session_accessibility_bus(std::env::var("AT_SPI_BUS_ADDRESS").ok()) {
        match address.parse() {
            Ok(parsed) => match AccessibilityConnection::from_address(parsed).await {
                Ok(conn) => return Ok(conn),
                Err(error) => {
                    dlog!("AT_SPI_BUS_ADDRESS {address} unreachable ({error}); asking org.a11y.Bus")
                }
            },
            Err(error) => {
                dlog!("AT_SPI_BUS_ADDRESS {address:?} invalid ({error}); asking org.a11y.Bus")
            }
        }
    }
    AccessibilityConnection::new().await
}

/// `AT_SPI_BUS_ADDRESS` as libatspi reads it: an empty value is unset.
fn session_accessibility_bus(environment: Option<String>) -> Option<String> {
    environment.filter(|address| !address.is_empty())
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

/// What the events of one application's bus said of its focus last.
#[derive(Default)]
struct FocusLog {
    /// Object path of the accessible that reported `focused=true`.
    focused: Option<String>,
    /// The active descendant (`object:active-descendant-changed`): the current
    /// cell of a focused grid.
    active: Option<String>,
}

/// The focus log of each bus. Maintained by [`spawn_focus_tracker`]; consulted
/// by the focus-aware typing paths.
fn focus_logs() -> std::sync::MutexGuard<'static, HashMap<String, FocusLog>> {
    static LOGS: LazyLock<Mutex<HashMap<String, FocusLog>>> = LazyLock::new(Default::default);
    LOGS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The object on `bus` that reported the focus last.
fn logged_focus(bus: &str) -> Option<String> {
    focus_logs().get(bus)?.focused.clone()
}

/// Record the focused-object path for `bus` from one `object:state-changed:focused` event.
fn note_focus_event(bus: &str, path: &str, enabled: bool) {
    let mut logs = focus_logs();
    if enabled {
        logs.entry(bus.to_owned()).or_default().focused = Some(path.to_owned());
    } else if let Some(log) = logs.get_mut(bus) {
        log.focused.take_if(|current| current == path);
    }
}

/// Consume the shared connection's event stream for the daemon lifetime,
/// remembering the last focused accessible per application bus.
fn spawn_focus_tracker(conn: AccessibilityConnection) {
    runtime().spawn(async move {
        use futures_util::StreamExt;
        let stream = conn.event_stream();
        futures_util::pin_mut!(stream);
        while let Some(event) = stream.next().await {
            if let Ok(atspi::Event::Object(atspi::ObjectEvents::ActiveDescendantChanged(active))) =
                &event
            {
                if let Some(bus) = active.item.name_as_str() {
                    let path = active.descendant.path_as_str().to_owned();
                    focus_logs().entry(bus.to_owned()).or_default().active = Some(path);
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
        dlog!("AT-SPI focus tracker stream ended");
    });
}

/// The accessible that currently holds keyboard focus inside `pid`'s
/// application, resolved from the focus-event log (no tree walk). `None` when
/// no focus event was seen for the app or the recorded object no longer
/// reports `Focused`.
async fn focused_accessible_via_events<'a>(
    conn: &'a AccessibilityConnection,
    pid: u32,
) -> Option<(AccessibleProxy<'a>, ObjectRef)> {
    let app = app_for_pid(conn, pid).await.ok()??;
    let bus = app.inner().destination().to_string();
    let path = logged_focus(&bus)?;
    let oref = RawObjectRef {
        name: bus.clone(),
        path: path.clone(),
    };
    let acc = call(accessible_for(conn, &oref)).await?.ok()?;
    let state = call(acc.get_state()).await?.ok()?;
    if !state.contains(State::Focused) {
        dlog!("focus log for {bus} is stale ({path} no longer focused)");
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

fn wait_for_listener_startup(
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

/// Most characters of Text content one walked node reads.
const TEXT_READ_CAP: i32 = 4096;

/// A terminal widget (VTE's `terminal` role) publishes its buffer through the
/// Text interface only: no EditableText, no Value. Its buffer is its value.
fn is_terminal_role(role_lower: &str) -> bool {
    role_lower == "terminal"
}

/// The `[start, end)` character range of a `count`-character Text the walk
/// reads: the first [`TEXT_READ_CAP`] characters, or for a terminal the last
/// ones, where its newest output is.
fn text_read_range(count: i32, terminal: bool) -> (i32, i32) {
    let count = count.max(0);
    if terminal {
        ((count - TEXT_READ_CAP).max(0), count)
    } else {
        (0, count.min(TEXT_READ_CAP))
    }
}

#[cfg(test)]
mod text_read_range_tests {
    use super::{text_read_range, TEXT_READ_CAP};

    #[test]
    fn terminal_reads_the_tail_of_a_long_buffer() {
        assert_eq!(
            text_read_range(10_000, true),
            (10_000 - TEXT_READ_CAP, 10_000)
        );
        assert_eq!(text_read_range(100, true), (0, 100));
    }

    #[test]
    fn other_text_reads_the_head() {
        assert_eq!(text_read_range(10_000, false), (0, TEXT_READ_CAP));
        assert_eq!(text_read_range(100, false), (0, 100));
    }
}

/// Whether a walked node's `Text`-interface content represents editable user
/// text that should be surfaced as `value`.
///
/// GTK and Qt publish `org.a11y.atspi.EditableText` in `GetInterfaces()`,
/// whereas Chromium and Electron (`AXPlatformNodeAuraLinux`) omit
/// `EditableText` from `GetInterfaces()` on `<input>`, `<textarea>`,
/// `role="textbox"`, and the browser omnibox and instead expose `role = "entry"`
/// with `State::Editable` in `GetState()`. `State::Editable` without
/// `Interface::EditableText` is restricted to `entry` nodes so child
/// paragraphs, links, and sections inside a Chromium `contenteditable` editor
/// (which also inherit `State::Editable`) do not repeat the editor's text as
/// their own `value`. Password fields never surface their text content.
fn is_editable_text_node(has_editable: bool, editable_state: bool, role_lower: &str) -> bool {
    (has_editable || (editable_state && role_lower == "entry")) && !is_password_role(role_lower)
}

/// Whether `text` consists solely of ATK embedded-object replacement
/// characters (`\u{fffc}`) and optional whitespace (for example, an empty
/// rich-text container exposing one `\u{fffc}` placeholder per child block).
/// Pure whitespace without `\u{fffc}` is not treated as a placeholder so
/// intentionally typed spaces stay valid values.
fn is_placeholder_only_text(text: &str) -> bool {
    text.contains('\u{fffc}')
        && text
            .trim_matches(|c: char| c.is_whitespace() || c == '\u{fffc}')
            .is_empty()
}

/// Normalizes `Text`-interface read-back after a write: an empty rich-text
/// container exposing only ATK embedded-object placeholders (`\u{fffc}`) reads
/// back as empty (`""`), matching an empty `<input>`.
fn normalize_text_readback(text: String) -> String {
    if is_placeholder_only_text(&text) {
        String::new()
    } else {
        text
    }
}

/// The `value` of one walked node: its Value-interface value, else, for an
/// editable text widget or a terminal without a Value interface, its
/// non-empty Text content (the typed string, or the terminal buffer). A
/// SpinButton implements Text and Value, so it keeps its numeric value.
/// Callers pass `is_editable_text: false` for password fields and `true` for a
/// terminal; ATK embedded-object placeholders (`\u{fffc}`) alone on an empty
/// rich-text container do not count as typed text.
fn editable_text_value(
    is_editable_text: bool,
    has_value: bool,
    value: Option<String>,
    text_content: &str,
) -> Option<String> {
    if value.is_some()
        || has_value
        || !is_editable_text
        || text_content.is_empty()
        || is_placeholder_only_text(text_content)
    {
        return value;
    }
    Some(text_content.to_owned())
}

/// Whether a lowercased AT-SPI role is a password field, whose Text is its
/// mask rather than its value.
fn is_password_role(role_lower: &str) -> bool {
    role_lower.contains("password")
}

/// The `(value, name)` the walk records for a node from its Text content.
///
/// An editable text widget's typed content is its value, reported separately
/// from its name (parity with macOS AXValue and the Windows ValuePattern).
/// Without it a named entry ("Note") hides what it holds from
/// `elements[].value`. A terminal's buffer is likewise its
/// value: VTE publishes it through Text alone (#7568). A password field's
/// content is never promoted to its value or name.
///
/// An unnamed text widget is also named after its Text content (unless it is a
/// password field or contains only whitespace / `\u{fffc}` embedded-object
/// placeholders). A value control (GtkSpinButton implements AtkText with its
/// formatted number) is not, or four spin buttons would all read "0.0". Nor is
/// a terminal: its buffer is already its value, and an indexed row does not
/// repeat it (see [`terminal_display_name`] for one that is not indexed).
fn promote_text_content(
    role_lower: &str,
    has_editable: bool,
    editable_state: bool,
    has_value: bool,
    value: Option<String>,
    text_content: String,
    mut name: String,
) -> (Option<String>, String) {
    let terminal = is_terminal_role(role_lower);
    let password = is_password_role(role_lower);
    let text_is_value =
        is_editable_text_node(has_editable, editable_state, role_lower) || (terminal && !password);
    let value = editable_text_value(text_is_value, has_value, value, &text_content);
    let has_display_text = !text_content
        .trim_matches(|c: char| c.is_whitespace() || c == '\u{fffc}')
        .is_empty();
    if name.trim().is_empty() && has_display_text && !has_value && !terminal && !password {
        name = text_content;
    }
    (value, name)
}

/// Whether [`promote_text_content`] can use a node's Text content at all, so
/// the walk reads it only then.
fn text_content_matters(
    role_lower: &str,
    has_editable: bool,
    editable_state: bool,
    has_value: bool,
    name: &str,
) -> bool {
    if has_value || is_password_role(role_lower) {
        return false;
    }
    let is_value = is_editable_text_node(has_editable, editable_state, role_lower)
        || is_terminal_role(role_lower);
    is_value || name.trim().is_empty()
}

/// The display name of a terminal once the walk knows whether it is indexed.
/// An indexed terminal shows its buffer as `value`. One that is not indexed
/// renders as a display-only row, which shows only its name, so an unnamed
/// one is named after its buffer as before rather than vanish.
fn terminal_display_name(
    terminal: bool,
    indexable: bool,
    name: String,
    value: Option<&str>,
) -> String {
    match value {
        Some(buffer) if terminal && !indexable && name.trim().is_empty() => buffer.to_owned(),
        _ => name,
    }
}

#[cfg(test)]
mod promote_text_content_tests {
    use super::{promote_text_content, terminal_display_name, text_content_matters};

    fn promote(role: &str, editable: bool, name: &str, text: &str) -> (Option<String>, String) {
        promote_text_content(role, editable, false, false, None, text.into(), name.into())
    }

    #[test]
    fn chromium_state_editable_entry_promotes_value_without_editable_text_iface() {
        assert_eq!(
            promote_text_content(
                "entry",
                false,
                true,
                false,
                None,
                "Emulation Desktop Proof".into(),
                "Customer name:".into(),
            ),
            (
                Some("Emulation Desktop Proof".into()),
                "Customer name:".into()
            )
        );
        // Child paragraphs/links inside a Chromium rich-text editor inherit
        // State::Editable without EditableText; only `entry` nodes promote it
        // to `value` so inner blocks do not repeat the editor's text.
        assert_eq!(
            promote_text_content(
                "paragraph",
                false,
                true,
                false,
                None,
                "Repeated paragraph".into(),
                "Repeated paragraph".into(),
            ),
            (None, "Repeated paragraph".into())
        );
        assert_eq!(
            promote_text_content(
                "password text",
                false,
                true,
                false,
                None,
                "secret".into(),
                "Password".into(),
            ),
            (None, "Password".into())
        );
    }

    #[test]
    fn terminal_buffer_is_the_value_not_the_name() {
        // VTE: role "terminal", Text only (no EditableText, no Value).
        assert_eq!(
            promote("terminal", false, "", "$ echo hi\nhi\n$ "),
            (Some("$ echo hi\nhi\n$ ".into()), String::new())
        );
        assert_eq!(
            promote("terminal", false, "Terminal", "$ ls\n"),
            (Some("$ ls\n".into()), "Terminal".into())
        );
    }

    #[test]
    fn non_editable_text_is_a_name_not_a_value() {
        assert_eq!(
            promote("label", false, "", "static"),
            (None, "static".into())
        );
    }

    #[test]
    fn editable_entry_keeps_value_and_name_fallback() {
        assert_eq!(
            promote("text", true, "", "typed"),
            (Some("typed".into()), "typed".into())
        );
        assert_eq!(
            promote("password text", true, "Password", "secret"),
            (None, "Password".into())
        );
    }

    #[test]
    fn text_content_is_read_whenever_it_would_show() {
        let mut skipped = 0;
        for role in [
            "label",
            "entry",
            "paragraph",
            "text",
            "password text",
            "terminal",
            "spin button",
        ] {
            for editable in [false, true] {
                for editable_state in [false, true] {
                    for has_value in [false, true] {
                        for name in ["", " ", "Named"] {
                            let node = |text: &str| {
                                let value = has_value.then(|| "1.0".to_owned());
                                promote_text_content(
                                    role,
                                    editable,
                                    editable_state,
                                    has_value,
                                    value,
                                    text.into(),
                                    name.into(),
                                )
                            };
                            if !text_content_matters(
                                role,
                                editable,
                                editable_state,
                                has_value,
                                name,
                            ) {
                                skipped += 1;
                                assert_eq!(
                                    node("content"),
                                    node(""),
                                    "{role} {editable} {editable_state} {has_value}"
                                );
                            }
                        }
                    }
                }
            }
        }
        assert!(skipped > 0);
        assert!(!text_content_matters("label", false, false, false, "Named"));
        assert!(text_content_matters(
            "entry",
            false,
            true,
            false,
            "Customer name:"
        ));
        assert!(!text_content_matters(
            "paragraph",
            false,
            true,
            false,
            "Named"
        ));
        assert!(!text_content_matters(
            "password text",
            false,
            true,
            false,
            ""
        ));
        assert!(!text_content_matters(
            "password text",
            true,
            false,
            false,
            ""
        ));
    }

    #[test]
    fn unnamed_password_field_never_leaks_text_into_name_or_value() {
        assert_eq!(
            promote_text_content(
                "password text",
                false,
                true,
                false,
                None,
                "secret".into(),
                String::new(),
            ),
            (None, String::new())
        );
        assert_eq!(
            promote("password text", true, "", "••••••"),
            (None, String::new())
        );
        assert_eq!(
            promote("password", true, "  ", "secret"),
            (None, "  ".into())
        );
    }

    #[test]
    fn placeholder_only_text_is_not_promoted_to_name_or_value() {
        assert_eq!(
            promote_text_content(
                "entry",
                false,
                true,
                false,
                None,
                "\u{fffc}".into(),
                String::new(),
            ),
            (None, String::new())
        );
        assert_eq!(
            promote_text_content(
                "entry",
                false,
                true,
                false,
                None,
                "\u{fffc}\n\u{fffc}".into(),
                String::new(),
            ),
            (None, String::new())
        );
        assert_eq!(
            promote_text_content(
                "section",
                false,
                false,
                false,
                None,
                "\u{fffc}".into(),
                String::new(),
            ),
            (None, String::new())
        );
        assert_eq!(
            promote_text_content(
                "entry",
                false,
                true,
                false,
                None,
                "   ".into(),
                String::new(),
            ),
            (Some("   ".into()), String::new())
        );
        assert_eq!(
            promote_text_content(
                "entry",
                false,
                true,
                false,
                None,
                "\u{fffc}hello".into(),
                String::new(),
            ),
            (Some("\u{fffc}hello".into()), "\u{fffc}hello".into())
        );
    }

    #[test]
    fn unindexed_unnamed_terminal_keeps_its_buffer_as_name() {
        assert_eq!(
            terminal_display_name(true, false, String::new(), Some("out")),
            "out"
        );
        assert_eq!(
            terminal_display_name(true, true, String::new(), Some("out")),
            ""
        );
        assert_eq!(
            terminal_display_name(true, false, "Term".into(), Some("out")),
            "Term"
        );
        assert_eq!(
            terminal_display_name(false, false, String::new(), Some("v")),
            ""
        );
    }
}

#[cfg(test)]
mod editable_text_value_tests {
    use super::{editable_text_value, is_editable_text_node, normalize_text_readback};

    #[test]
    fn chromium_state_editable_without_editable_text_iface_reports_value() {
        let editable = is_editable_text_node(false, true, "entry");
        assert!(editable);
        assert_eq!(
            editable_text_value(editable, false, None, "Emulation Desktop Proof").as_deref(),
            Some("Emulation Desktop Proof")
        );
        // Non-entry descendants inside Chromium rich-text editors inherit
        // State::Editable and must not duplicate the text as `value`, while
        // GTK/Qt nodes advertising Interface::EditableText still surface it.
        assert!(!is_editable_text_node(false, true, "paragraph"));
        assert!(!is_editable_text_node(false, true, "link"));
        assert!(!is_editable_text_node(false, true, "section"));
        assert!(is_editable_text_node(true, false, "text"));
    }

    #[test]
    fn password_fields_never_surface_value() {
        assert!(!is_editable_text_node(true, false, "password text"));
        assert!(!is_editable_text_node(false, true, "password text"));
        assert!(!is_editable_text_node(true, true, "password"));
    }

    #[test]
    fn empty_or_non_editable_text_has_no_value() {
        assert_eq!(editable_text_value(true, false, None, ""), None);
        assert_eq!(editable_text_value(true, false, None, "\u{fffc}"), None);
        assert_eq!(
            editable_text_value(true, false, None, "\u{fffc}\u{fffc}"),
            None
        );
        assert_eq!(
            editable_text_value(true, false, None, "\u{fffc} \n\u{fffc}"),
            None
        );
        assert_eq!(
            editable_text_value(true, false, None, "   ").as_deref(),
            Some("   ")
        );
        assert_eq!(
            editable_text_value(false, false, None, "static label"),
            None
        );
    }

    #[test]
    fn placeholder_only_readback_normalizes_to_empty_string() {
        assert_eq!(normalize_text_readback("\u{fffc}".into()), "");
        assert_eq!(normalize_text_readback("\u{fffc} \n\u{fffc}".into()), "");
        assert_eq!(normalize_text_readback(String::new()), "");
        assert_eq!(normalize_text_readback("   ".into()), "   ");
        assert_eq!(
            normalize_text_readback("\u{fffc}hello".into()),
            "\u{fffc}hello"
        );
        assert_eq!(normalize_text_readback("hello".into()), "hello");
    }

    #[test]
    fn value_interface_wins() {
        assert_eq!(
            editable_text_value(true, true, Some("3".into()), "3.0").as_deref(),
            Some("3")
        );
        assert_eq!(editable_text_value(true, true, None, "3.0"), None);
    }
}

/// A node discovered during the pre-order walk, with its proxy retained so the
/// per-index operations can act on it without re-walking the tree.
struct Visited<'a> {
    depth: usize,
    role: String,
    /// Display text: the accessible `name`, or — for editable/text widgets that
    /// expose no name — the Text-interface content (where typed text lives).
    name: String,
    /// AT-SPI `Description`, read for controls only: Qt publishes a control's
    /// tooltip there ("Play"/"Pause", "Look in"), GTK its tooltip text.
    description: String,
    value: Option<String>,
    document_uri: Option<String>,
    checked: Option<cua_driver_contract::CheckedState>,
    expanded: Option<bool>,
    enabled: Option<bool>,
    selected: Option<bool>,
    selectable: bool,
    editable_state: bool,
    /// False when the toolkit's state set is known and marks the widget
    /// neither `Showing` nor `Visible`: it exists in the tree but is hidden
    /// (a widget on an unmapped page). Unknown state sets count as showing.
    showing: bool,
    /// `Visible` but not `Showing`: listed and indexed, but not on screen
    /// right now (GTK3 drops `Showing` for a control scrolled out of its
    /// viewport, and for a revealer child such as Nautilus' hover-only eject
    /// buttons). The tree says so, so the caller can scroll it into view or
    /// prefer an on-screen control.
    offscreen: bool,
    /// Children this walk deliberately did not enumerate: the items of a
    /// menu that is not open (every closed LibreOffice menu would otherwise
    /// put ~500 frameless entries ahead of the document).
    collapsed_children: Option<usize>,
    actions: Vec<String>,
    has_editable: bool,
    has_value: bool,
    has_text: bool,
    has_component: bool,
    focused: bool,
    focused_state: Option<bool>,
    /// True when an ancestor is a web document (e.g. role "document web"),
    /// i.e. this node is page content rather than browser chrome.
    in_web_doc: bool,
    /// The WebKit web view this node belongs to, named by the walk's key for
    /// the view's topmost node. `Some` only in a separate WebProcess:
    /// Chromium keeps its document on the application's ordinary AT-SPI bus,
    /// where descendant Window extents already include the document origin.
    web_view: Option<u64>,
    /// Position of the application top-level (frame/window) this node descends
    /// from, in `app.get_children()` order. AT-SPI exposes one application per
    /// process, so a multi-window app publishes every window's controls in one
    /// tree; this is what lets a caller that named an exact native window prove
    /// which of those windows a node actually lives in.
    frame_ordinal: usize,
    /// D-Bus identity (bus name + object path) of this accessible, so a later
    /// per-index action can re-open it directly from a cached snapshot instead
    /// of re-walking the application.
    object_ref: ObjectRef,
    identity: Option<AtspiIdentity>,
    acc: AccessibleProxy<'a>,
}

/// Owned D-Bus identity of an accessible object: `(bus name, object path)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectRef {
    pub bus: String,
    pub path: String,
}

/// The exact accessible written by an AT-SPI text insert, together with the
/// value read from it immediately before the write (when available within the
/// pre-write reserve).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WrittenEditable {
    pub object_ref: ObjectRef,
    pub before: ReadbackValue,
}

/// Why a tree walk stopped before exhausting the application's tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Truncation {
    /// Machine-readable reason: `timeout`, `node_budget`, `app_unresponsive`,
    /// `app_lookup_timeout`.
    pub reason: &'static str,
    /// Nodes fully visited before the walk stopped.
    pub visited: usize,
    /// Nodes discovered but not yet visited when the walk stopped (lower bound
    /// on what is missing — their descendants are unknown).
    pub pending: usize,
}

/// Result of one bounded collection pass.
struct Collected<'a> {
    visited: Vec<Visited<'a>>,
    scoped_frame: Option<usize>,
    truncation: Option<Truncation>,
    web_content_pending: bool,
}

/// Role names that denote embedded web/document content. An editable beneath
/// one of these is page content (the field a user means when typing into a
/// background browser) rather than browser chrome like the address bar.
fn is_document_role(role: &str) -> bool {
    let r = role.to_ascii_lowercase();
    r.contains("document") || r == "embedded"
}

fn is_web_process_bus(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.contains("webkit") || name.contains("webprocess")
}

/// Build an `AccessibleProxy` for an arbitrary (bus name, path) in the tree.
/// Uses owned `String`s for destination/path so the resulting `BusName`/
/// `ObjectPath` are `'static` and the proxy borrows only the connection.
///
/// `cache_properties(No)` is load-bearing, not just an optimization: with the
/// zbus default (`Lazily`) the first property read on the proxy — our
/// `acc.name()` during the walk — makes zbus issue
/// `org.freedesktop.DBus.Properties.GetAll` (one argument: the interface name)
/// to warm the cache. Qt5's AT-SPI bridge (`AtSpiAdaptor::handleMessage`)
/// assumes every Properties call is `Get`/`Set` and unconditionally reads
/// `message.arguments().at(1)`; for a one-argument `GetAll` that index is out
/// of range, so the following `QVariant::toString()` dereferences garbage and
/// the Qt5 app *segfaults* (observed crash: `libQt5Core` via
/// `AtSpiAdaptor::handleMessage`). Qt6's bridge handles `GetAll`, which is why
/// only Qt5 crashed. Forcing `No` makes zbus issue per-property `Get` calls
/// (two arguments) instead, which Qt5 handles correctly — so the Qt5 window can
/// be walked and written without killing the app. `read_node` and the
/// sub-interface proxies read only the properties they need via `Get`.
/// `Properties.GetAll` can also evaluate `Locale` on a defunct LibreOffice
/// accessible and terminate the application, even after a successful `GetState`.
///
/// Build the proxy on the shared bus connection, never the peer socket.
async fn accessible_via_bus<'a>(
    conn: &'a AccessibilityConnection,
    oref: &RawObjectRef,
) -> Result<AccessibleProxy<'a>> {
    AccessibleProxy::builder(conn.connection())
        .cache_properties(atspi::zbus::proxy::CacheProperties::No)
        .destination(oref.name.clone())
        .map_err(|e| anyhow!("bad a11y destination: {e}"))?
        .path(oref.path.clone())
        .map_err(|e| anyhow!("bad a11y path: {e}"))?
        .build()
        .await
        .map_err(|e| anyhow!("AccessibleProxy build failed: {e}"))
}

async fn accessible_for<'a>(
    conn: &'a AccessibilityConnection,
    oref: &RawObjectRef,
) -> Result<AccessibleProxy<'a>> {
    // Always the session a11y bus. WebKitGTK's late WebProcess children use a
    // well-known name that only the explicit bus builder can address, and the
    // crate's peer-to-peer route is disabled (see Cargo.toml).
    accessible_via_bus(conn, oref).await
}

/// AT-SPI's `(so)` object references are documented as unique bus names, but
/// WebKitGTK uses its well-known WebProcess name for the embedded web tree.
/// Keep the wire values as strings while walking so zbus does not reject that
/// validly addressable well-known name before we can call it.
#[derive(Clone, Debug)]
struct RawObjectRef {
    name: String,
    path: String,
}

impl RawObjectRef {
    fn from_atspi(oref: &atspi::ObjectRefOwned) -> Option<Self> {
        Some(Self {
            name: oref.name_as_str()?.to_owned(),
            path: oref.path_as_str().to_owned(),
        })
    }
}

/// Containers with more children than this are not expanded. LibreOffice
/// Calc's spreadsheet accessible reports the whole sheet (rows x columns, in
/// the billions); a `GetChildren` on it makes the application enumerate every
/// cell, which stalls its accessibility bridge for minutes and wedges every
/// later call from this connection behind it. pyatspi/Orca never enumerate
/// such containers wholesale either. A caller-supplied `max_elements` above
/// this raises the cap (the walk cannot exceed the budget anyway).
pub(crate) const CHILD_ENUMERATION_CAP: usize = 2048;

/// Accessible.ChildCount: one cheap property read that tells a leaf (skip the
/// GetChildren round-trip entirely) from a container that must not be expanded.
async fn raw_child_count(conn: &atspi::zbus::Connection, oref: &RawObjectRef) -> Result<i32> {
    // `cache_properties(No)` is load-bearing (see `accessible_via_bus`): a
    // zbus proxy with the default lazy cache answers this one `ChildCount`
    // read with `Properties.GetAll`, which segfaults Qt5's AT-SPI bridge
    // (VLC died on the first get_window_state walk).
    let proxy = atspi::zbus::proxy::Builder::<atspi::zbus::Proxy<'_>>::new(conn)
        .cache_properties(atspi::zbus::proxy::CacheProperties::No)
        .destination(oref.name.as_str())
        .map_err(|e| anyhow!("bad a11y destination: {e}"))?
        .path(oref.path.as_str())
        .map_err(|e| anyhow!("bad a11y path: {e}"))?
        .interface("org.a11y.atspi.Accessible")
        .map_err(|e| anyhow!("bad a11y interface: {e}"))?
        .build()
        .await
        .map_err(|e| anyhow!("Accessible proxy unavailable: {e}"))?;
    proxy
        .get_property::<i32>("ChildCount")
        .await
        .map_err(|e| anyhow!("Accessible.ChildCount failed: {e}"))
}

/// [`identity_ref`] when it needs no round-trip; `None` when the owner of a
/// well-known name has not been looked up yet.
fn known_identity(
    raw: &RawObjectRef,
    owners: &std::collections::HashMap<String, Option<String>>,
) -> Option<Option<RawObjectRef>> {
    let owner = if raw.name.starts_with(':') {
        Some(&raw.name)
    } else {
        owners.get(&raw.name)?.as_ref()
    };
    Some(owner.map(|owner| RawObjectRef {
        name: owner.clone(),
        path: raw.path.clone(),
    }))
}

/// Pin well-known names to their current unique owner. A missing owner is
/// discovery-only: indexed clicks cannot use an unproven persistent identity.
async fn identity_ref(
    conn: &AccessibilityConnection,
    raw: &RawObjectRef,
    owners: &mut std::collections::HashMap<String, Option<String>>,
) -> Option<RawObjectRef> {
    if let Some(identity) = known_identity(raw, owners) {
        return identity;
    }
    let owner = async {
        let bus = atspi::zbus::fdo::DBusProxy::new(conn.connection())
            .await
            .ok()?;
        let name = atspi::zbus::names::BusName::try_from(raw.name.as_str()).ok()?;
        call(bus.get_name_owner(name))
            .await?
            .ok()
            .map(|name| name.to_string())
    }
    .await;
    owners.insert(raw.name.clone(), owner);
    known_identity(raw, owners).flatten()
}

/// Another interface of `acc`, which the caller knows from `GetInterfaces`
/// that it implements; `acc.proxies()` would ask the application again. Like
/// every proxy here it never caches properties (see [`accessible_via_bus`]).
async fn interface_of<'a, P>(acc: &AccessibleProxy<'a>) -> Option<P>
where
    P: atspi::zbus::proxy::Defaults + From<atspi::zbus::Proxy<'a>>,
{
    atspi::zbus::proxy::Builder::<'a, P>::new(acc.inner().connection())
        .cache_properties(atspi::zbus::proxy::CacheProperties::No)
        .destination(acc.inner().destination().clone())
        .ok()?
        .path(acc.inner().path().clone())
        .ok()?
        .build()
        .await
        .ok()
}

/// Read Accessible.GetChildren without deserializing the bus-name field as a
/// `UniqueName`. WebKitGTK's embedded WebProcess exposes a well-known name
/// containing a UUID; D-Bus can address it, but the stricter AT-SPI wrapper
/// rejects it as an invalid unique name.
async fn raw_children(
    conn: &atspi::zbus::Connection,
    oref: &RawObjectRef,
) -> Result<Vec<RawObjectRef>> {
    let proxy = atspi::zbus::Proxy::new(
        conn,
        oref.name.as_str(),
        oref.path.as_str(),
        "org.a11y.atspi.Accessible",
    )
    .await
    .map_err(|e| anyhow!("Accessible proxy unavailable: {e}"))?;
    let refs: Vec<(String, atspi::zbus::zvariant::OwnedObjectPath)> = proxy
        .call("GetChildren", &())
        .await
        .map_err(|e| anyhow!("Accessible.GetChildren failed: {e}"))?;
    Ok(refs
        .into_iter()
        .map(|(name, path)| RawObjectRef {
            name,
            path: path.to_string(),
        })
        .collect())
}

/// Hit tests descend into arbitrary containers, including a spreadsheet
/// reached through a stale tab's bounds. The peer does all the work of
/// GetChildren even if we time out or take only a prefix of its reply.
/// Skip the optional sibling search unless its size is known and bounded.
async fn hit_children(
    conn: &atspi::zbus::Connection,
    parent: &RawObjectRef,
) -> Option<Vec<RawObjectRef>> {
    let count = call(raw_child_count(conn, parent)).await?.ok()?;
    if !(1..=CHILD_ENUMERATION_CAP as i32).contains(&count) {
        return None;
    }
    call(raw_children(conn, parent)).await?.ok()
}

/// Resolve the process id behind an application accessible's D-Bus name.
async fn pid_of(
    dbus: &atspi::zbus::fdo::DBusProxy<'_>,
    oref: &atspi::ObjectRefOwned,
) -> Option<u32> {
    let bus = atspi::zbus::names::BusName::try_from(oref.name_as_str()?.to_owned()).ok()?;
    dbus.get_connection_unix_process_id(bus).await.ok()
}

/// Keep the first matching application as a compatibility fallback, but allow
/// a later registration with a real child tree to win. Some Qt processes
/// publish an empty application object before their populated one (#2678,
/// #2706).
struct ApplicationSelection<T> {
    target_pid: u32,
    fallback: Option<T>,
    populated: Vec<T>,
}

impl<T> ApplicationSelection<T> {
    fn new(target_pid: u32) -> Self {
        Self {
            target_pid,
            fallback: None,
            populated: Vec::new(),
        }
    }

    fn matches_pid(&self, candidate_pid: Option<u32>) -> bool {
        candidate_pid == Some(self.target_pid)
    }

    /// Retain every populated exact-PID candidate so resolution can reject an
    /// ambiguous registry instead of silently choosing whichever entry sorted
    /// first. The first childless candidate remains the compatibility fallback
    /// for applications that genuinely expose no top-level accessibles.
    fn consider_matching(&mut self, candidate: T, has_children: bool) {
        if has_children {
            self.populated.push(candidate);
        } else if self.fallback.is_none() {
            self.fallback = Some(candidate);
        }
    }

    fn into_selected(mut self) -> std::result::Result<Option<T>, usize> {
        match self.populated.len() {
            0 => Ok(self.fallback),
            1 => Ok(self.populated.pop()),
            count => Err(count),
        }
    }
}

/// An application accessible plus the top-level children its selection probe
/// already fetched (`None` when that probe timed out or failed), so callers do
/// not pay a second `GetChildren` round-trip — on an application that never
/// answers it, that was a second full CALL_TIMEOUT.
struct ResolvedApp<'a> {
    app: AccessibleProxy<'a>,
    children: Option<Vec<RawObjectRef>>,
    scoped_frame: Option<usize>,
}

const REGISTRATION_WINDOW_TAG: u64 = 1 << 52;

fn is_registration_window(xid: u64) -> bool {
    (REGISTRATION_WINDOW_TAG..2 * REGISTRATION_WINDOW_TAG).contains(&xid)
}

fn registration_window_id(pid: u32, bus: &str, frame: &RawObjectRef) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut key = DefaultHasher::new();
    (pid, bus, &frame.name, &frame.path).hash(&mut key);
    REGISTRATION_WINDOW_TAG | (key.finish() & (REGISTRATION_WINDOW_TAG - 1))
}

fn unique_match<T>(mut matches: impl Iterator<Item = T>) -> Option<T> {
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn registered_frames<'a>(
    apps: &'a [ResolvedApp<'_>],
) -> impl Iterator<Item = (usize, usize, &'a str, &'a RawObjectRef)> {
    apps.iter().enumerate().flat_map(|(app_index, app)| {
        let bus = app.app.inner().destination().as_str();
        app.children
            .as_deref()
            .unwrap_or_default()
            .iter()
            .enumerate()
            .map(move |(ordinal, frame)| (app_index, ordinal, bus, frame))
    })
}

fn registration_frame(pid: u32, xid: u64, apps: &[ResolvedApp<'_>]) -> Option<(usize, usize)> {
    unique_match(
        registered_frames(apps).filter_map(|(index, ordinal, bus, frame)| {
            (registration_window_id(pid, bus, frame) == xid).then_some((index, ordinal))
        }),
    )
}

fn is_window_role(role: &str) -> bool {
    matches!(
        role,
        "frame" | "window" | "dialog" | "alert" | "file chooser"
    )
}

async fn registered_window(
    conn: &AccessibilityConnection,
    pid: u32,
    xid: u64,
    apps: &[ResolvedApp<'_>],
) -> Option<(usize, usize)> {
    if is_registration_window(xid) {
        return registration_frame(pid, xid, apps);
    }
    let (locations, seeds): (Vec<_>, Vec<_>) = registered_frames(apps)
        .map(|(index, ordinal, _, frame)| ((index, ordinal), frame.clone()))
        .unzip();
    let matched = resolve_window_frame(conn, pid, xid, &seeds).await?;
    locations.get(matched).copied()
}

async fn application_frames(app: &AccessibleProxy<'_>) -> Option<Vec<RawObjectRef>> {
    let children = call(app.get_children()).await?.ok()?;
    Some(
        children
            .iter()
            .filter_map(RawObjectRef::from_atspi)
            .collect(),
    )
}

/// Locate the application accessible whose backing process is `pid`.
async fn app_for_pid<'a>(
    conn: &'a AccessibilityConnection,
    pid: u32,
) -> Result<Option<AccessibleProxy<'a>>> {
    Ok(resolve_app_for_pid(conn, pid, 0).await?.map(|r| r.app))
}

/// Best-effort executable/process name for `pid`, read from `/proc/<pid>/comm`
/// (Linux only; falls back to `None` on any error, e.g. the process already
/// exited or `/proc` is unavailable in a sandbox).
fn process_name(pid: u32) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

async fn resolve_app_for_pid<'a>(
    conn: &'a AccessibilityConnection,
    pid: u32,
    xid: u64,
) -> Result<Option<ResolvedApp<'a>>> {
    resolve_application(conn, pid, xid, PidMatch::OrProcessName).await
}

enum PidMatch {
    Exact,
    OrProcessName,
}

async fn resolve_application<'a>(
    conn: &'a AccessibilityConnection,
    pid: u32,
    xid: u64,
    pid_match: PidMatch,
) -> Result<Option<ResolvedApp<'a>>> {
    let zconn = conn.connection();
    // Every AT-SPI round-trip below can block on an app whose main loop isn't
    // servicing D-Bus — most commonly one holding a modal grab (an "Add/Edit/
    // Preferences" dialog). Without a bound, `GetConnectionUnixProcessID` stalls
    // on the zbus default (~25s) per such app, which made get_window_state and
    // type_text hang on real apps (#1936). Bound each step with CALL_TIMEOUT and
    // skip/return instead of stalling — for type_text this returns fast so the
    // tool falls back to XTEST, which still types into the focused dialog field.
    let root = match call(conn.root_accessible_on_registry()).await {
        Some(Ok(r)) => r,
        Some(Err(e)) => return Err(anyhow!("registry root unavailable: {e}")),
        None => {
            dlog!("registry root lookup timed out");
            return Ok(None);
        }
    };
    let dbus = atspi::zbus::fdo::DBusProxy::new(zconn)
        .await
        .map_err(|e| anyhow!("DBus proxy unavailable: {e}"))?;

    let apps = match call(root.get_children()).await {
        Some(r) => r.unwrap_or_default(),
        None => {
            dlog!("registry get_children timed out");
            return Ok(None);
        }
    };
    dlog!(
        "registry root has {} application(s); seeking pid {pid}",
        apps.len()
    );
    let mut selection = ApplicationSelection::new(pid);
    // Retained for a name-based fallback pass below (#2706-adjacent gap): a
    // blind prelaunched app whose AT-SPI application object registered under
    // a *different* pid than the one the caller targets (e.g. a launcher
    // shim re-execs into the real binary, or a toolkit forks once before
    // registering with the a11y bus) is otherwise invisible even though its
    // process name matches exactly.
    let mut other_apps: Vec<(atspi::ObjectRefOwned, u32)> = Vec::new();
    let dbus = &dbus;
    let apps = futures_util::stream::iter(apps)
        .map(|child| async move { (call(pid_of(dbus, &child)).await, child) })
        .buffered(crate::snapshot_queries::SNAPSHOT_QUERY_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;
    for (cpid, child) in apps {
        let cpid = match cpid {
            Some(p) => p,
            None => {
                dlog!(
                    "  pid_of timed out for bus={:?}, skipping",
                    child.name_as_str()
                );
                continue;
            }
        };
        dlog!("  app bus={:?} pid={:?}", child.name_as_str(), cpid);
        if !selection.matches_pid(cpid) {
            if let Some(cpid) = cpid {
                other_apps.push((child, cpid));
            }
            continue;
        }
        let child = match RawObjectRef::from_atspi(&child) {
            Some(child) => child,
            None => continue,
        };
        let app = match call(accessible_for(conn, &child)).await {
            Some(Ok(app)) => app,
            Some(Err(error)) => {
                dlog!("  accessible_for failed for pid {pid}: {error:#}");
                continue;
            }
            None => {
                dlog!("  accessible_for timed out for pid {pid}");
                continue;
            }
        };
        let children = application_frames(&app).await;
        let has_children = children.as_ref().is_some_and(|c| !c.is_empty());
        dlog!("  matching app has_children={has_children}");
        selection.consider_matching(
            ResolvedApp {
                app,
                children,
                scoped_frame: None,
            },
            has_children,
        );
    }
    if xid != 0
        && crate::wayland::is_wayland()
        && (is_registration_window(xid)
            || (selection.populated.len() > 1 && crate::wayland::kwin_capture::listed(xid)))
    {
        let count = selection.populated.len();
        if count == 0 {
            return Ok(None);
        }
        let Some((app_index, ordinal)) =
            registered_window(conn, pid, xid, &selection.populated).await
        else {
            anyhow::bail!("window_scope_unproven: window {xid} does not identify a unique frame among {count} AT-SPI applications for pid {pid}");
        };
        let mut selected = selection.populated.swap_remove(app_index);
        selected.scoped_frame = Some(ordinal);
        return Ok(Some(selected));
    }
    match selection.into_selected() {
        Ok(Some(app)) => Ok(Some(app)),
        Ok(None) if matches!(pid_match, PidMatch::Exact) => Ok(None),
        Ok(None) => {
            dlog!("no application accessible matched pid {pid} by exact pid; trying WM_CLASS/process-name fallback");
            // Exact-pid match failed. Fall back to matching by process
            // executable name across every OTHER AT-SPI-registered
            // application; accept it only when exactly one candidate shares
            // the target's process name, so an ambiguous match still
            // refuses rather than guessing.
            let Some(target_name) = process_name(pid) else {
                return Ok(None);
            };
            let mut name_matches: Vec<(atspi::ObjectRefOwned, u32)> = Vec::new();
            for (child, cpid) in other_apps {
                if process_name(cpid).as_deref() == Some(target_name.as_str()) {
                    name_matches.push((child, cpid));
                }
            }
            if name_matches.len() != 1 {
                dlog!(
                    "process-name fallback for pid {pid} ({target_name}) found {} candidate(s); refusing",
                    name_matches.len()
                );
                return Ok(None);
            }
            let (child, fallback_pid) = name_matches.into_iter().next().unwrap();
            dlog!("process-name fallback matched pid {pid} ({target_name}) to AT-SPI app pid {fallback_pid}");
            let child = match RawObjectRef::from_atspi(&child) {
                Some(child) => child,
                None => return Ok(None),
            };
            let app = match call(accessible_for(conn, &child)).await {
                Some(Ok(app)) => app,
                _ => return Ok(None),
            };
            let children = application_frames(&app).await;
            Ok(Some(ResolvedApp {
                app,
                children,
                scoped_frame: None,
            }))
        }
        Err(count) => Err(anyhow!(
            "ambiguous AT-SPI application selection for pid {pid}: \
             {count} populated application accessibles matched"
        )),
    }
}

/// Depth-first, pre-order walk of an application's windows. Mirrors the old
/// pyatspi `walk`/`collect` traversal so element indices stay stable.
#[allow(dead_code)]
async fn collect_visited<'a>(
    conn: &'a AccessibilityConnection,
    pid: u32,
) -> Result<Option<Vec<Visited<'a>>>> {
    collect_visited_bounded(conn, pid, 0, None, None)
        .await
        .map(|walked| walked.map(|collected| collected.visited))
}

/// Screen-space distance between an AT-SPI frame's extents and a native
/// window's geometry. Lower is a better correspondence; `None` when the frame
/// reports no usable extents.
fn frame_geometry_distance(
    frame: (i32, i32, i32, i32),
    window: &crate::x11::WindowInfo,
) -> Option<u64> {
    let (fx, fy, fw, fh) = frame;
    if fw <= 0 || fh <= 0 {
        return None;
    }
    let dx = i64::from(fx) - i64::from(window.x);
    let dy = i64::from(fy) - i64::from(window.y);
    let dw = i64::from(fw) - i64::from(window.width);
    let dh = i64::from(fh) - i64::from(window.height);
    Some(dx.unsigned_abs() + dy.unsigned_abs() + dw.unsigned_abs() + dh.unsigned_abs())
}

/// Server-side decorations offset a frame's reported origin from the native
/// window's outer geometry, so an exact match is not required. The correlation
/// must still be unambiguous: the best candidate has to be within this budget
/// AND either beat every other frame by [`FRAME_MATCH_MARGIN_PX`] or be the
/// only exact match while every close frame has the window's size.
const FRAME_MATCH_TOLERANCE_PX: u64 = 160;

/// How decisively the best frame must beat every other frame, unless it alone
/// matches the window exactly and every frame within this margin is the
/// window's size too, only moved, as a cascaded sibling is. A close frame of
/// another size may be the window's own frame reporting decorated bounds,
/// while a sibling's frame happens to equal the window's client rectangle.
/// Two windows of genuinely similar geometry are not disambiguated by this
/// heuristic, and a caller that needs proof of window identity must get a
/// refusal instead of a coin flip.
const FRAME_MATCH_MARGIN_PX: u64 = 24;

/// Pick the unique application top-level that corresponds to native window
/// `xid`, or `None` when the correspondence cannot be proven.
///
/// AT-SPI publishes one application per process: every window of a multi-window
/// app shares a single tree, and the protocol exposes no window handle to join
/// on. Geometry is the available bridge — `Component.GetExtents` in screen
/// coordinates against the X11 outer geometry the caller already named. This
/// refuses ties rather than guessing, because callers use the result to decide
/// which window they are about to act inside.
/// An AT-SPI frame ordinal and its screen extents (x, y, width, height).
type FrameExtents = (usize, (i32, i32, i32, i32));

fn correlate_frame_to_window(
    candidates: &[FrameExtents],
    window: &crate::x11::WindowInfo,
) -> Option<usize> {
    let mut scored: Vec<(u64, usize, (i32, i32))> = candidates
        .iter()
        .filter_map(|(ordinal, (x, y, width, height))| {
            frame_geometry_distance((*x, *y, *width, *height), window)
                .map(|distance| (distance, *ordinal, (*width, *height)))
        })
        .collect();
    scored.sort_by_key(|(distance, ordinal, _)| (*distance, *ordinal));
    let (best_distance, best_ordinal, _) = *scored.first()?;
    if best_distance > FRAME_MATCH_TOLERANCE_PX {
        return None;
    }
    let mut contenders = scored[1..]
        .iter()
        .filter(|(distance, ..)| distance.saturating_sub(best_distance) < FRAME_MATCH_MARGIN_PX)
        .peekable();
    if contenders.peek().is_some() {
        let exact = best_distance == 0
            && contenders.all(|&(distance, _, (width, height))| {
                distance > 0
                    && i64::from(width) == i64::from(window.width)
                    && i64::from(height) == i64::from(window.height)
            });
        if !exact {
            return None;
        }
    }
    Some(best_ordinal)
}

/// [`correlate_frame_to_window`], with an exact match confirmed before it
/// skips [`FRAME_MATCH_MARGIN_PX`]. A frame on the window's exact bounds is
/// another window's when one of the process's other native windows (`others`)
/// has the same bounds, or when the window moved while the extents were read
/// (`reread` reports its bounds afterwards): AT-SPI extents can lag a move,
/// leaving a sibling's frame on the window's bounds and the window's own frame
/// a few pixels away.
fn settled_frame_match(
    candidates: &[FrameExtents],
    window: &crate::x11::WindowInfo,
    others: &[crate::x11::WindowInfo],
    reread: impl FnOnce() -> Option<crate::x11::WindowInfo>,
) -> Option<usize> {
    let ordinal = correlate_frame_to_window(candidates, window)?;
    let exact = candidates.iter().any(|&(candidate, extents)| {
        candidate == ordinal && frame_geometry_distance(extents, window) == Some(0)
    });
    if !exact {
        return Some(ordinal);
    }
    let bounds = |w: &crate::x11::WindowInfo| (w.x, w.y, w.width, w.height);
    let shared = others
        .iter()
        .any(|other| other.xid != window.xid && bounds(other) == bounds(window));
    if !shared && reread().as_ref().map(bounds) == Some(bounds(window)) {
        Some(ordinal)
    } else {
        dlog!(
            "xid {} shares its bounds or moved while its frames were read; \
             refusing the exact match",
            window.xid
        );
        None
    }
}

#[derive(Debug)]
struct HyprlandFrame {
    ordinal: usize,
    title: String,
    browser_root: bool,
    size: Option<(i32, i32)>,
}

fn chromium_title_matches(accessible: &str, native: &str) -> bool {
    if native.is_empty() {
        return false;
    }
    accessible == native
        || accessible
            .strip_prefix(native)
            .and_then(|suffix| suffix.strip_prefix(" - "))
            .is_some_and(|profile| {
                !profile.trim().is_empty() && !profile.chars().any(char::is_control)
            })
}

/// An installed web app's native title is `<app name> - <page title>`, while
/// its BrowserRootView exposes only `<page title>`.
fn web_app_title_matches(accessible: &str, native: &str) -> bool {
    !accessible.is_empty()
        && native
            .strip_suffix(accessible)
            .and_then(|prefix| prefix.strip_suffix(" - "))
            .is_some_and(|app| !app.trim().is_empty() && !app.chars().any(char::is_control))
}

/// Chromium-family root view classes: Chromium's own and Brave's subclass.
fn is_browser_root_class(class: &str) -> bool {
    matches!(class, "BrowserRootView" | "BraveBrowserRootView")
}

/// Whether a native app id names a Chromium installed web app, which the
/// browser derives from the 32-letter (`a`-`p`) app id, for example
/// `brave-agimnkijcaahngcdmfeangaknmldooml-Default` or `chrome-<id>-Profile_1`.
fn is_chromium_web_app_id(app_id: &str) -> bool {
    let mut tokens = app_id.split('-');
    tokens
        .next()
        .is_some_and(crate::chromium::is_chromium_identity)
        && tokens
            .any(|token| token.len() == 32 && token.bytes().all(|b| (b'a'..=b'p').contains(&b)))
}

/// A native window as a correlation client: title, width, height, and whether
/// its app id marks a Chromium installed web app.
type FrameClient<'a> = (&'a str, u32, u32, bool);

fn correlate_hyprland_frame(
    frames: &[HyprlandFrame],
    clients: &[FrameClient<'_>],
    target: usize,
) -> Option<usize> {
    let &(title, _, _, _) = clients.get(target)?;
    if title.is_empty() || clients.iter().filter(|client| client.0 == title).count() != 1 {
        return None;
    }
    let matches = |frame: &HyprlandFrame, client: &FrameClient<'_>| {
        frame.title == client.0
            || (frame.browser_root
                && frame.size.is_some_and(|(width, height)| {
                    width > 0
                        && height > 0
                        && i64::from(width) == i64::from(client.1)
                        && i64::from(height) == i64::from(client.2)
                })
                && (chromium_title_matches(&frame.title, client.0)
                    || (client.3 && web_app_title_matches(&frame.title, client.0))))
    };
    let mut candidates = frames
        .iter()
        .filter(|frame| matches(frame, &clients[target]));
    let frame = candidates.next()?;
    if candidates.next().is_some()
        || clients
            .iter()
            .filter(|client| matches(frame, client))
            .count()
            != 1
    {
        return None;
    }
    Some(frame.ordinal)
}

/// A niri window as a correlation client: its title and size. Tiled windows
/// have a size but no placement; an unknown size (0x0) never matches.
fn niri_client(window: &crate::wayland::niri::Window) -> (String, u32, u32, bool) {
    let (width, height) = window.size.unwrap_or((0, 0));
    (
        window.title.clone(),
        width,
        height,
        is_chromium_web_app_id(&window.app_id),
    )
}

/// A process's native windows as correlation clients (title, width, height,
/// Chromium web app), and the position of the requested window among them.
type OwnedClients = (Vec<(String, u32, u32, bool)>, usize);

fn tree_clients(
    windows: &[crate::wayland::window_tree::Window],
    pid: u32,
    id: u64,
) -> Option<OwnedClients> {
    let owned: Vec<_> = windows.iter().filter(|window| window.pid == pid).collect();
    let target = owned.iter().position(|window| window.id == id)?;
    let owned = owned
        .iter()
        .map(|window| {
            (
                window.title.clone(),
                window.width,
                window.height,
                is_chromium_web_app_id(&window.app_id),
            )
        })
        .collect();
    Some((owned, target))
}

fn correlate_niri_frame(
    frames: &[HyprlandFrame],
    clients: &[FrameClient<'_>],
    target: usize,
    roots: usize,
) -> Option<usize> {
    if roots == 1 && clients.len() == 1 && target == 0 {
        return Some(0);
    }
    correlate_hyprland_frame(frames, clients, target)
}

/// Whether a toolkit frame's Window extents are niri's window size, give or
/// take a pixel of rounding. An unknown frame or window never fits.
fn niri_frame_fits(frame: Option<(i32, i32, i32, i32)>, window: Option<(u32, u32)>) -> bool {
    let (Some((_, _, width, height)), Some((window_width, window_height))) = (frame, window) else {
        return false;
    };
    (i64::from(width) - i64::from(window_width)).abs() <= 1
        && (i64::from(height) - i64::from(window_height)).abs() <= 1
}

/// Whether KWin's window geometry explains a toolkit frame whose Screen extents
/// start at (0,0): a native Wayland client does not know its place on screen and
/// reports positions relative to its own surface. Returns that surface's screen
/// origin, inside the title bar and equal side and bottom borders KWin draws.
/// `None` when the sizes don't fit, as with client-side shadows.
fn kwin_surface_origin(
    (x, y, width, height): (i32, i32, u32, u32),
    (frame_width, frame_height): (i32, i32),
) -> Option<(i32, i32)> {
    if frame_width <= 0 || frame_height <= 0 {
        return None;
    }
    let sides = i32::try_from(width).ok()?.checked_sub(frame_width)?;
    let border = sides / 2;
    let title_bar = i32::try_from(height)
        .ok()?
        .checked_sub(frame_height)?
        .checked_sub(border)?;
    if sides % 2 != 0 || !(0..=32).contains(&border) || !(0..=128).contains(&title_bar) {
        return None;
    }
    Some((x.checked_add(border)?, y.checked_add(title_bar)?))
}

/// Maximum allowed client-side shadow margin on any edge (in logical pixels),
/// keeping normal toolkit drop shadows while rejecting oversized `wl_buffer`
/// surfaces.
const MAX_SHADOW_MARGIN: i32 = 256;

/// [`kwin_surface_origin`] for a client that draws its own shadow around the
/// window, from where KWin's helper places its surface. The toolkit's frame is
/// either that whole surface (GTK 3, Chromium) or the window inside it
/// (Firefox); any other frame is not explained.
fn kwin_shadowed_surface_origin(
    listed: (i32, i32, u32, u32),
    frame: (i32, i32, i32, i32),
    placement: &crate::wayland::kwin_capture::Placement,
) -> Option<(i32, i32)> {
    if frame.0 < 0 || frame.1 < 0 || frame.2 <= 0 || frame.3 <= 0 {
        return None;
    }
    // KWin's geometry is fractional under a display scale.
    let near = |a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)| {
        a.0.abs_diff(b.0) <= 1
            && a.1.abs_diff(b.1) <= 1
            && a.2.abs_diff(b.2) <= 1
            && a.3.abs_diff(b.3) <= 1
    };
    let (window, surface) = (placement.frame, placement.surface?);
    let listed = (
        listed.0,
        listed.1,
        i32::try_from(listed.2).ok()?,
        i32::try_from(listed.3).ok()?,
    );
    // A window that moved or resized since it was listed proves nothing.
    if !near(listed, (window.x, window.y, window.w, window.h)) {
        return None;
    }
    let left = window.x.checked_sub(surface.x)?;
    let top = window.y.checked_sub(surface.y)?;
    let right = surface.w.checked_sub(left.checked_add(window.w)?)?;
    let bottom = surface.h.checked_sub(top.checked_add(window.h)?)?;
    let around = window.w > 0
        && window.h > 0
        && [left, top, right, bottom]
            .into_iter()
            .all(|margin| (0..=MAX_SHADOW_MARGIN).contains(&margin));
    let whole = (frame.0, frame.1) == (0, 0) && near(frame, (0, 0, surface.w, surface.h));
    (around && (whole || near(frame, (left, top, window.w, window.h))))
        .then_some((surface.x, surface.y))
}

/// Where a client's Window extents start on a GNOME desktop, from its toplevel's
/// own Screen extents and where Mutter puts that window. A native Wayland client
/// doesn't know its place on screen, so its toplevel starts at (0,0): with the
/// size of its whole surface, shadow included (GTK 3, Chromium), or of the
/// window Mutter manages (GTK 4). `None` for anything else, such as an XWayland
/// client, whose own Screen extents are right.
fn mutter_surface_origin(
    toplevel: (i32, i32, i32, i32),
    placement: crate::wayland::shell_helper::Placement,
) -> Option<(i32, i32)> {
    let (0, 0, width, height) = toplevel else {
        return None;
    };
    let (x, y, window_width, window_height) = placement.frame;
    let sides = width.checked_sub(i32::try_from(window_width).ok()?)?;
    let ends = height.checked_sub(i32::try_from(window_height).ok()?)?;
    // Mutter's geometry is rounded under a display scale.
    if sides.abs() <= 1 && ends.abs() <= 1 {
        return Some((x, y));
    }
    let left = x.checked_sub(placement.surface.0)?;
    let top = y.checked_sub(placement.surface.1)?;
    [left, top, sides.checked_sub(left)?, ends.checked_sub(top)?]
        .into_iter()
        .all(|margin| (0..=MAX_SHADOW_MARGIN).contains(&margin))
        .then_some(placement.surface)
}

/// [`mutter_surface_origin`] of the window `xid`. `None` off GNOME, or without
/// a Shell helper that places the window.
async fn mutter_origin(
    pid: u32,
    xid: u64,
    toplevel: Option<&AccessibleProxy<'_>>,
) -> Option<(i32, i32)> {
    let toplevel = toplevel?;
    let placement = bounded_blocking(move || {
        exact_wayland_origin_required(xid)
            .then(|| crate::wayland::shell_helper::window_placement(pid, xid))
            .flatten()
    })
    .await
    .flatten()?;
    mutter_surface_origin(extents_in(toplevel, CoordType::Screen).await?, placement)
}

/// The toplevel `acc` is in: its ancestor right below the application.
async fn toplevel_of<'a>(
    conn: &'a AccessibilityConnection,
    acc: &AccessibleProxy<'a>,
) -> Option<AccessibleProxy<'a>> {
    let mut node = acc.clone();
    for _ in 0..MAX_TOPLEVEL_DISTANCE {
        let parent = RawObjectRef::from_atspi(&call(node.parent()).await?.ok()?)?;
        let parent = call(accessible_for(conn, &parent)).await?.ok()?;
        if call(parent.get_role()).await?.ok()? == atspi::Role::Application {
            return Some(node);
        }
        node = parent;
    }
    None
}

/// Ancestors [`toplevel_of`] visits before it gives up on a broken tree.
const MAX_TOPLEVEL_DISTANCE: usize = 64;

/// The toplevel of the scoped window in a walk.
fn scoped_toplevel<'a, 'b>(
    visited: &'a [Visited<'b>],
    scoped_frame: Option<usize>,
) -> Option<&'a Visited<'b>> {
    let scope = scoped_frame?;
    visited
        .iter()
        .find(|node| node.frame_ordinal == scope && node.depth == 0 && node.has_component)
}

#[derive(Clone, Copy)]
struct KwinSurfaceGate {
    allowed: bool,
    is_popup: bool,
    native_wayland: bool,
}

/// Resolve a KWin window's native Wayland surface origin from a refreshed
/// listing and explicit gate checks. Fails closed when KWin capture is not
/// allowed, when `xid` is a popup, when the window is not confirmed native
/// Wayland (for example XWayland), when `pid` or `xid` is zero, when
/// `window.pid` or `placement.pid` does not match `pid`, or when neither
/// KWin's geometry nor the helper's `placement`, asked for only then, fits
/// `frame`.
fn resolve_kwin_native_surface(
    windows: &[crate::x11::WindowInfo],
    pid: u32,
    xid: u64,
    frame: (i32, i32, i32, i32),
    placement: impl FnOnce() -> Option<crate::wayland::kwin_capture::Placement>,
    gate: KwinSurfaceGate,
) -> Option<(i32, i32)> {
    if !gate.allowed || gate.is_popup || !gate.native_wayland || pid == 0 || xid == 0 {
        return None;
    }
    let window = windows
        .iter()
        .find(|window| window.xid == xid && window.pid == Some(pid))?;
    let window = (window.x, window.y, window.width, window.height);
    let decorated = match frame {
        (0, 0, width, height) => kwin_surface_origin(window, (width, height)),
        _ => None,
    };
    decorated.or_else(|| {
        let placement = placement()?;
        if placement.pid != pid {
            return None;
        }
        kwin_shadowed_surface_origin(window, frame, &placement)
    })
}

/// How an XWayland window's accessible extents map to KWin's logical pixels,
/// from its accessible `frame` and KWin's listing and `placement` of it. `None`
/// when they don't fit together, for example for a client scaled differently
/// from the display.
///
/// Firefox and GTK report physical pixels, which `display_scale` takes back to
/// logical ones. Chromium and Electron scale their own frame, so it fits as is.
fn resolve_kwin_xwayland_client(
    windows: &[crate::x11::WindowInfo],
    pid: u32,
    xid: u64,
    frame: (i32, i32, i32, i32),
    placement: impl FnOnce() -> Option<crate::wayland::kwin_capture::Placement>,
    display_scale: impl FnOnce() -> Option<f64>,
    gate: KwinSurfaceGate,
) -> Option<KwinOrigin> {
    if !gate.allowed || gate.is_popup || gate.native_wayland || pid == 0 || xid == 0 {
        return None;
    }
    if frame.2 <= 0 || frame.3 <= 0 {
        return None;
    }
    let window = windows
        .iter()
        .find(|window| window.xid == xid && window.pid == Some(pid))?;
    let window = (
        window.x,
        window.y,
        i32::try_from(window.width).ok()?,
        i32::try_from(window.height).ok()?,
    );
    // Asked only when the window's own geometry doesn't settle it.
    let surface = std::cell::LazyCell::new(|| {
        placement()
            .filter(|placement| placement.pid == pid)
            .and_then(|placement| placement.surface)
            .map(|surface| (surface.x, surface.y, surface.w, surface.h))
    });
    // GTK 4 doesn't know its place and always says this.
    let unplaced = (frame.0, frame.1) == (0, 0);
    let fit = |frame: (i32, i32, i32, i32), scale| {
        if unplaced {
            let origin = xwayland_surface_origin(window, || *surface, (frame.2, frame.3));
            if let Some(origin) = origin {
                return Some(KwinOrigin::Surface { origin, scale });
            }
        }
        xwayland_frame_fits(window, || *surface, frame).then_some(KwinOrigin::Screen { scale })
    };
    // As is first: a small logical frame could also fit scaled down, but a
    // physical one is too large to fit as is.
    fit(frame, None).or_else(|| {
        let scale = display_scale()?;
        fit(unscale_extents(frame, scale)?, Some(scale))
    })
}

/// Whether KWin puts a client's `frame` where the client says it is: inside
/// KWin's own title bar and borders, if any, or around KWin's window with the
/// shadow the client draws. Only the helper knows that `surface`; without it, an
/// even shadow that falls downwards has to do.
fn xwayland_frame_fits(
    window: (i32, i32, i32, i32),
    surface: impl FnOnce() -> Option<(i32, i32, i32, i32)>,
    frame: (i32, i32, i32, i32),
) -> bool {
    // How far `frame` is inside each edge. Both sides round under a display
    // scale, by at most a pixel an edge.
    let insets = |outer: (i32, i32, i32, i32)| {
        let (left, top) = (
            i64::from(frame.0) - i64::from(outer.0),
            i64::from(frame.1) - i64::from(outer.1),
        );
        let right = i64::from(outer.2) - left - i64::from(frame.2);
        let bottom = i64::from(outer.3) - top - i64::from(frame.3);
        [left, top, right, bottom]
    };
    let [left, top, right, bottom] = insets(window);
    // Bottom borders are no larger than title bars, and shadows fall downwards.
    let even = left.abs_diff(right) <= 2 && bottom <= top + 2;
    let border = -1..=32;
    let decorated = border.contains(&left)
        && border.contains(&right)
        && border.contains(&bottom)
        && (-1..=128).contains(&top);
    let shadowed = || match surface() {
        Some(surface) => insets(surface).iter().all(|edge| edge.abs() <= 1),
        None => {
            even && [left, top, right, bottom]
                .iter()
                .all(|edge| (-64..=1).contains(edge))
        }
    };
    (even && decorated) || shadowed()
}

/// Where the frame of a client that only knows its size starts: inside KWin's
/// title bar and equal side and bottom borders. The helper's `surface` says
/// exactly where, unless it is larger than the window and so has a shadow, which
/// GTK 4 leaves out of its frame.
fn xwayland_surface_origin(
    window: (i32, i32, i32, i32),
    surface: impl FnOnce() -> Option<(i32, i32, i32, i32)>,
    (width, height): (i32, i32),
) -> Option<(i32, i32)> {
    let fits_window = |surface: &(i32, i32, i32, i32)| {
        i64::from(surface.2) <= i64::from(window.2) + 1
            && i64::from(surface.3) <= i64::from(window.3) + 1
    };
    if let Some(surface) = surface().filter(fits_window) {
        let same = surface.2.abs_diff(width) <= 1 && surface.3.abs_diff(height) <= 1;
        return same.then_some((surface.0, surface.1));
    }
    let sides = window.2.checked_sub(width)?;
    let border = sides / 2;
    let title_bar = window.3.checked_sub(height)?.checked_sub(border)?;
    if !(-1..=64).contains(&sides) || !(-1..=128).contains(&title_bar) {
        return None;
    }
    Some((
        window.0.checked_add(border)?,
        window.1.checked_add(title_bar.max(0))?,
    ))
}

#[cfg(test)]
mod mutter_surface_origin_tests {
    use super::{mutter_surface_origin, MAX_SHADOW_MARGIN};
    use crate::wayland::shell_helper::Placement;

    // Toplevels of the harness apps on GNOME Shell 46, as measured.
    const GTK3: Placement = Placement {
        frame: (118, 128, 560, 757),
        surface: (92, 105),
    };
    const CHROMIUM: Placement = Placement {
        frame: (678, 128, 896, 736),
        surface: (656, 109),
    };
    const GTK4: Placement = Placement {
        frame: (118, 885, 420, 187),
        surface: (104, 873),
    };

    #[test]
    fn extents_start_where_the_rectangle_the_toolkit_means_does() {
        assert_eq!(
            mutter_surface_origin((0, 0, 612, 809), GTK3),
            Some((92, 105))
        );
        assert_eq!(
            mutter_surface_origin((0, 0, 940, 780), CHROMIUM),
            Some((656, 109))
        );
        assert_eq!(
            mutter_surface_origin((0, 0, 420, 187), GTK4),
            Some((118, 885))
        );
        // A maximized or tiled window has no shadow.
        let flush = Placement {
            frame: (0, 32, 1920, 1048),
            surface: (0, 32),
        };
        assert_eq!(
            mutter_surface_origin((0, 0, 1920, 1048), flush),
            Some((0, 32))
        );
    }

    #[test]
    fn a_client_that_knows_its_place_or_does_not_fit_has_no_origin_here() {
        let (x, y) = GTK3.surface;
        for toplevel in [
            (x, y, 612, 809),
            (0, 0, 0, 0),
            (0, 0, 585, 809),
            (0, 0, 612, 779),
            (0, 0, 560 + 26 + MAX_SHADOW_MARGIN + 1, 809),
            (0, 0, i32::MIN, i32::MAX),
        ] {
            assert_eq!(mutter_surface_origin(toplevel, GTK3), None, "{toplevel:?}");
        }
    }
}

#[cfg(test)]
mod kwin_surface_origin_tests {
    use super::{
        kwin_shadowed_surface_origin, kwin_surface_origin, resolve_kwin_native_surface,
        resolve_kwin_xwayland_client, screen_answer_overrides_window, KwinOrigin, KwinSurfaceGate,
    };
    use crate::wayland::kwin_capture::Placement;
    use crate::x11::WindowInfo;

    fn sample_window(
        xid: u64,
        pid: Option<u32>,
        (x, y, width, height): (i32, i32, u32, u32),
    ) -> WindowInfo {
        WindowInfo {
            xid,
            pid,
            app_name: "app".into(),
            title: "title".into(),
            is_on_screen: true,
            z_index: Some(0),
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn a_surface_starts_below_the_title_bar() {
        let window = (140, 32, 1000, 736);
        assert_eq!(kwin_surface_origin(window, (1000, 700)), Some((140, 68)));
        // Side and bottom borders of 4.
        assert_eq!(kwin_surface_origin(window, (992, 696)), Some((144, 68)));
        // Client-side decorations: KWin draws nothing.
        assert_eq!(kwin_surface_origin(window, (1000, 736)), Some((140, 32)));
    }

    #[test]
    fn a_frame_that_does_not_fit_has_no_origin() {
        let window = (140, 32, 1000, 736);
        for frame in [(1052, 788), (999, 700), (500, 350), (1000, 400), (0, 0)] {
            assert_eq!(kwin_surface_origin(window, frame), None, "{frame:?}");
        }
        // An unrealized frame reports no size, which a small window would fit.
        assert_eq!(kwin_surface_origin((10, 10, 60, 100), (0, 0)), None);
    }

    #[test]
    fn extreme_bounds_never_overflow() {
        for (window, frame) in [
            // Guard-false extremes that would panic under eager addition.
            ((i32::MAX, 0, 1000, 736), (1, 700)),
            ((i32::MIN, 0, 100, 736), (200, 700)),
            ((0, i32::MAX, 1000, 1000), (1000, 1)),
            ((0, i32::MIN, 1000, 100), (1000, 200)),
            // Guard-true offsets that overflow i32.
            ((i32::MAX, 32, 1000, 736), (992, 696)),
            ((i32::MAX - 3, 32, 1000, 736), (992, 696)),
            ((140, i32::MAX, 1000, 736), (1000, 700)),
            ((140, i32::MAX - 35, 1000, 736), (1000, 700)),
            // Unrepresentable sizes and negative frames.
            ((0, 0, u32::MAX, 736), (1000, 700)),
            ((0, 0, 1000, u32::MAX), (1000, 700)),
            ((0, 0, 1000, 736), (i32::MIN, i32::MIN)),
            ((i32::MAX, i32::MAX, 1000, 736), (i32::MAX, i32::MAX)),
        ] {
            assert_eq!(
                kwin_surface_origin(window, frame),
                None,
                "{window:?} / {frame:?}"
            );
        }
        assert_eq!(
            kwin_surface_origin((i32::MAX - 4, 32, 1000, 736), (992, 696)),
            Some((i32::MAX, 68))
        );
        assert_eq!(
            kwin_surface_origin((140, i32::MAX - 36, 1000, 736), (1000, 700)),
            Some((140, i32::MAX))
        );
        assert_eq!(
            kwin_surface_origin((i32::MAX, i32::MAX, 1000, 736), (1000, 736)),
            Some((i32::MAX, i32::MAX))
        );
        assert_eq!(
            kwin_surface_origin((i32::MIN, i32::MIN, 1000, 736), (992, 696)),
            Some((i32::MIN + 4, i32::MIN + 36))
        );
    }

    const WINDOW: (i32, i32, u32, u32) = (417, 249, 500, 347);
    const SURFACE: (i32, i32, i32, i32) = (391, 226, 552, 399);

    fn placed_with_pid(
        pid: u32,
        (x, y, w, h): (i32, i32, u32, u32),
        surface: Option<(i32, i32, i32, i32)>,
    ) -> Placement {
        let mut window =
            serde_json::json!({"uuid": "a", "pid": pid, "x": x, "y": y, "w": w, "h": h});
        if let Some((x, y, w, h)) = surface {
            window["surface"] = serde_json::json!({"x": x, "y": y, "w": w, "h": h});
        }
        serde_json::from_value(window).unwrap()
    }

    fn placed(window: (i32, i32, u32, u32), surface: Option<(i32, i32, i32, i32)>) -> Placement {
        placed_with_pid(42, window, surface)
    }

    #[test]
    fn a_shadowed_surface_starts_where_the_helper_says() {
        let origin =
            |frame| kwin_shadowed_surface_origin(WINDOW, frame, &placed(WINDOW, Some(SURFACE)));
        // GTK 3 and Chromium report the whole surface, Firefox the window in it.
        assert_eq!(origin((0, 0, 552, 399)), Some((391, 226)));
        assert_eq!(origin((26, 23, 500, 347)), Some((391, 226)));
        // A pixel of rounding under a display scale still fits; more doesn't.
        assert_eq!(origin((0, 0, 551, 400)), Some((391, 226)));
        for frame in [
            (0, 0, 550, 399),
            (0, 0, 500, 347),
            (-1, 0, 552, 399),
            (26, 23, 552, 399),
            (24, 23, 500, 347),
            (0, 0, 0, 0),
        ] {
            assert_eq!(origin(frame), None, "{frame:?}");
        }
    }

    #[test]
    fn a_surface_that_is_stale_or_not_around_its_window_is_refused() {
        let origin = |listed, window, surface| {
            kwin_shadowed_surface_origin(listed, (0, 0, 552, 399), &placed(window, surface))
        };
        // Unmaximized between the two reads.
        assert_eq!(origin((0, 0, 1920, 1080), WINDOW, Some(SURFACE)), None);
        assert_eq!(origin(WINDOW, WINDOW, None), None);
        for surface in [
            (418, 249, 552, 399),
            (391, 226, 552, 300),
            (391, 226, 0, 0),
            (i32::MIN, 226, 552, 399),
        ] {
            assert_eq!(origin(WINDOW, WINDOW, Some(surface)), None, "{surface:?}");
        }
        assert_eq!(
            kwin_shadowed_surface_origin(
                (5, 5, 0, 0),
                (0, 0, 1, 1),
                &placed((5, 5, 0, 0), Some((5, 5, 0, 0)))
            ),
            None
        );
    }

    #[test]
    fn shadowed_surface_rejects_partial_containment_bad_frames_and_huge_margins() {
        // Surface wider/taller than the window but shifted so its right or bottom
        // edge stops short of the window, or strictly smaller than the window.
        for surface in [
            (391, 226, 525, 399),
            (391, 226, 500, 399),
            (391, 226, 552, 369),
            (391, 226, 552, 347),
            (417, 249, 499, 347),
            (417, 249, 500, 346),
        ] {
            let frame = (0, 0, surface.2, surface.3);
            assert_eq!(
                kwin_shadowed_surface_origin(WINDOW, frame, &placed(WINDOW, Some(surface))),
                None,
                "surface {surface:?} does not contain window on right/bottom"
            );
        }

        // Unrealized (0, 0, 0, 0) frame against a 1x1 window/surface must fail
        // rather than match within the 1px display-scale tolerance.
        let tiny = placed((5, 5, 1, 1), Some((5, 5, 1, 1)));
        for frame in [(0, 0, 0, 0), (0, 0, 0, 1), (0, 0, 1, 0), (0, 0, -1, 1)] {
            assert_eq!(
                kwin_shadowed_surface_origin((5, 5, 1, 1), frame, &tiny),
                None,
                "{frame:?}"
            );
        }

        // Negative frame offsets are rejected even when left/top margins are 0.
        let tight = placed(WINDOW, Some((417, 249, 500, 347)));
        for frame in [(-1, 0, 500, 347), (0, -1, 500, 347), (-1, -1, 500, 347)] {
            assert_eq!(
                kwin_shadowed_surface_origin(WINDOW, frame, &tight),
                None,
                "{frame:?}"
            );
        }

        // Maximum shadow margin (256) on all four edges is accepted.
        let max_surface = (417 - 256, 249 - 256, 500 + 512, 347 + 512);
        assert_eq!(
            kwin_shadowed_surface_origin(
                WINDOW,
                (0, 0, max_surface.2, max_surface.3),
                &placed(WINDOW, Some(max_surface)),
            ),
            Some((161, -7))
        );
        assert_eq!(
            kwin_shadowed_surface_origin(
                WINDOW,
                (256, 256, 500, 347),
                &placed(WINDOW, Some(max_surface)),
            ),
            Some((161, -7))
        );

        // Any single margin above 256 is rejected (both whole-surface and
        // inner-window toolkit frames).
        for (surface, frame) in [
            ((417 - 257, 249, 500 + 257, 347), (0, 0, 500 + 257, 347)),
            ((417 - 257, 249, 500 + 257, 347), (257, 0, 500, 347)),
            ((417, 249 - 257, 500, 347 + 257), (0, 0, 500, 347 + 257)),
            ((417, 249, 500 + 257, 347), (0, 0, 500 + 257, 347)),
            ((417, 249, 500, 347 + 257), (0, 0, 500, 347 + 257)),
        ] {
            assert_eq!(
                kwin_shadowed_surface_origin(WINDOW, frame, &placed(WINDOW, Some(surface))),
                None,
                "oversized margin {surface:?} / {frame:?}"
            );
        }

        // Extreme dimensions must not overflow checked containment math.
        assert_eq!(
            kwin_shadowed_surface_origin(
                (0, 0, i32::MAX as u32, 10),
                (0, 0, i32::MAX, 10),
                &placed((0, 0, i32::MAX as u32, 10), Some((-1, 0, i32::MAX, 10))),
            ),
            None
        );
    }

    #[test]
    fn shadowed_surface_rejects_helper_placement_pid_mismatch() {
        let allow = KwinSurfaceGate {
            allowed: true,
            is_popup: false,
            native_wayland: true,
        };
        let xid = 0xE000_0001;
        let windows = [sample_window(xid, Some(42), WINDOW)];
        for placement_pid in [0, 43] {
            let mut asked = false;
            let origin = resolve_kwin_native_surface(
                &windows,
                42,
                xid,
                (0, 0, 552, 399),
                || {
                    asked = true;
                    Some(placed_with_pid(placement_pid, WINDOW, Some(SURFACE)))
                },
                allow,
            );
            assert_eq!(
                (origin, asked),
                (None, true),
                "placement pid {placement_pid}"
            );
        }
    }

    #[test]
    fn the_helper_is_asked_only_for_an_allowed_window_kwin_does_not_explain() {
        let allow = KwinSurfaceGate {
            allowed: true,
            is_popup: false,
            native_wayland: true,
        };
        let xid = 0xE000_0001;
        let windows = [sample_window(xid, Some(42), WINDOW)];
        let shadowed = (0, 0, 552, 399);
        let ask = |pid, frame, gate| {
            let mut asked = false;
            let placement = || {
                asked = true;
                Some(placed(WINDOW, Some(SURFACE)))
            };
            let origin = resolve_kwin_native_surface(&windows, pid, xid, frame, placement, gate);
            (origin, asked)
        };
        assert_eq!(ask(42, shadowed, allow), (Some((391, 226)), true));
        // A title bar, and GTK 4, which reports the window from its own corner.
        assert_eq!(ask(42, (0, 0, 500, 311), allow), (Some((417, 285)), false));
        assert_eq!(ask(42, (0, 0, 500, 347), allow), (Some((417, 249)), false));
        // A client that knows its place on screen keeps the general path.
        assert_eq!(ask(42, (417, 249, 500, 347), allow), (None, true));
        assert_eq!(ask(43, shadowed, allow), (None, false));
        for gate in [
            KwinSurfaceGate {
                allowed: false,
                ..allow
            },
            KwinSurfaceGate {
                is_popup: true,
                ..allow
            },
            KwinSurfaceGate {
                native_wayland: false,
                ..allow
            },
        ] {
            assert_eq!(ask(42, shadowed, gate), (None, false));
        }
    }

    #[test]
    fn native_surface_enforces_consent_popup_pid_and_xwayland_gates() {
        let allow_native = KwinSurfaceGate {
            allowed: true,
            is_popup: false,
            native_wayland: true,
        };
        let xid = 0xE000_0001;
        let windows = [sample_window(xid, Some(42), (140, 32, 1000, 736))];
        assert_eq!(
            resolve_kwin_native_surface(&windows, 42, xid, (0, 0, 992, 696), || None, allow_native),
            Some((144, 68))
        );
        // Consent denied / portal screenshot deny.
        assert_eq!(
            resolve_kwin_native_surface(
                &windows,
                42,
                xid,
                (0, 0, 992, 696),
                || None,
                KwinSurfaceGate {
                    allowed: false,
                    ..allow_native
                },
            ),
            None
        );
        // Popup handles are rejected even with matching PID and native flag.
        assert_eq!(
            resolve_kwin_native_surface(
                &windows,
                42,
                xid,
                (0, 0, 992, 696),
                || None,
                KwinSurfaceGate {
                    is_popup: true,
                    ..allow_native
                },
            ),
            None
        );
        // PID mismatch, missing PID, zero PID, and zero/unknown XID are rejected.
        assert_eq!(
            resolve_kwin_native_surface(&windows, 43, xid, (0, 0, 992, 696), || None, allow_native),
            None
        );
        let no_pid = [sample_window(xid, None, (140, 32, 1000, 736))];
        assert_eq!(
            resolve_kwin_native_surface(&no_pid, 42, xid, (0, 0, 992, 696), || None, allow_native),
            None
        );
        let zero_ids = [
            sample_window(xid, Some(0), (140, 32, 1000, 736)),
            sample_window(0, Some(42), (140, 32, 1000, 736)),
        ];
        assert_eq!(
            resolve_kwin_native_surface(&zero_ids, 0, xid, (0, 0, 992, 696), || None, allow_native),
            None
        );
        assert_eq!(
            resolve_kwin_native_surface(&zero_ids, 42, 0, (0, 0, 992, 696), || None, allow_native),
            None
        );
        assert_eq!(
            resolve_kwin_native_surface(
                &windows,
                42,
                xid + 1,
                (0, 0, 992, 696),
                || None,
                allow_native
            ),
            None
        );
        // XWayland windows fail closed, including a CSD window placed at (0, 0),
        // so origin_attested stays false and Screen extents remain authoritative.
        let xwayland_gate = KwinSurfaceGate {
            native_wayland: false,
            ..allow_native
        };
        assert_eq!(
            resolve_kwin_native_surface(
                &windows,
                42,
                xid,
                (0, 0, 992, 696),
                || None,
                xwayland_gate
            ),
            None
        );
        let at_origin = [sample_window(xid, Some(42), (0, 0, 1000, 736))];
        let xwayland_at_origin = resolve_kwin_native_surface(
            &at_origin,
            42,
            xid,
            (0, 0, 1000, 736),
            || None,
            xwayland_gate,
        );
        assert_eq!(xwayland_at_origin, None);
        assert!(screen_answer_overrides_window(
            (70, 110, 200, 40),
            None,
            xwayland_at_origin.is_some()
        ));
        // Native Wayland CSD window at (0, 0) still resolves.
        assert_eq!(
            resolve_kwin_native_surface(
                &at_origin,
                42,
                xid,
                (0, 0, 1000, 736),
                || None,
                allow_native
            ),
            Some((0, 0))
        );
    }

    #[test]
    fn a_decorated_xwayland_window_needs_neither_the_helper_nor_the_scale() {
        let id = 0xE000_0001;
        let gate = KwinSurfaceGate {
            allowed: true,
            is_popup: false,
            native_wayland: false,
        };
        // Electron under KWin's title bar, and Firefox at 100%.
        for (window, frame) in [
            ((660, 364, 600, 436), (660, 400, 600, 400)),
            ((830, 507, 700, 500), (830, 507, 700, 500)),
        ] {
            let origin = resolve_kwin_xwayland_client(
                &[sample_window(id, Some(42), window)],
                42,
                id,
                frame,
                || panic!("asked the helper"),
                || panic!("asked for the display scale"),
                gate,
            );
            assert_eq!(origin, Some(KwinOrigin::Screen { scale: None }));
        }
    }

    #[test]
    fn an_xwayland_client_is_placed_only_where_kwin_puts_it() {
        let id = 0xE000_0001;
        let place = |window, frame, surface: Option<_>, scale: f64, gate| {
            let windows = [sample_window(id, Some(42), window)];
            let placement = || surface.map(|surface| placed(window, Some(surface)));
            let scale = || Some(scale);
            resolve_kwin_xwayland_client(&windows, 42, id, frame, placement, scale, gate)
        };
        let gate = KwinSurfaceGate {
            allowed: true,
            is_popup: false,
            native_wayland: false,
        };
        let screen = |scale| Some(KwinOrigin::Screen { scale });
        let surface_at = |origin, scale| Some(KwinOrigin::Surface { origin, scale });

        // Electron under KWin's title bar, without a helper.
        let electron = (660, 364, 600, 436);
        let frame = (660, 400, 600, 400);
        assert_eq!(place(electron, frame, None, 1.0, gate), screen(None));
        // Chromium rounds its frame outwards on displays at 110% and 175%.
        for (window, frame, scale) in [
            ((571, 307, 601, 437), (570, 343, 602, 402), 1.1),
            ((430, 220, 601, 437), (429, 256, 602, 400), 1.75),
        ] {
            assert_eq!(place(window, frame, None, scale, gate), screen(None));
        }
        // Chromium with its own shadow, at 100% and with the display and the
        // client both at 125%, with and without a helper.
        for (window, frame, surface, scale) in [
            (
                (26, 20, 668, 458),
                (10, 10, 700, 500),
                (10, 10, 700, 500),
                1.0,
            ),
            (
                (26, 20, 669, 458),
                (9, 9, 702, 502),
                (10, 10, 701, 501),
                1.25,
            ),
        ] {
            for surface in [Some(surface), None] {
                assert_eq!(place(window, frame, surface, scale, gate), screen(None));
            }
            // The helper has the last word.
            let elsewhere = Some((surface.0 + 9, surface.1, surface.2, surface.3));
            assert_eq!(place(window, frame, elsewhere, scale, gate), None);
        }

        // Physical pixels on a display at 125%: Firefox inside its shadow, GTK 3
        // with its own and with KWin's title bar, and that with wide borders.
        for (window, frame) in [
            ((500, 264, 701, 501), (625, 330, 876, 626)),
            ((568, 341, 400, 278), (684, 403, 552, 399)),
            ((568, 341, 400, 277), (710, 426, 500, 346)),
            ((558, 336, 419, 286), (698, 420, 524, 358)),
        ] {
            assert_eq!(place(window, frame, None, 1.25, gate), screen(Some(1.25)));
            assert_eq!(place(window, frame, None, 1.0, gate), None);
        }

        // GTK 4 with its own and with KWin's title bar, at 100% and 125%.
        let physical = (0, 0, 500, 300);
        for (window, scale, client_scale, origin) in [
            ((710, 450, 500, 300), 1.0, None, (710, 450)),
            ((710, 432, 500, 336), 1.0, None, (710, 468)),
            ((568, 360, 400, 240), 1.25, Some(1.25), (568, 360)),
            ((568, 341, 400, 277), 1.25, Some(1.25), (568, 378)),
        ] {
            assert_eq!(
                place(window, physical, None, scale, gate),
                surface_at(origin, client_scale)
            );
        }
        // With wide borders the helper's surface is exact.
        assert_eq!(
            place(
                (558, 336, 419, 286),
                physical,
                Some((568, 373, 400, 240)),
                1.25,
                gate
            ),
            surface_at((568, 373), Some(1.25))
        );
        // A small one in physical pixels: as large as KWin's window with wide
        // borders, and as its own surface with the shadow in logical pixels.
        for (window, frame, surface, origin) in [
            (
                (552, 336, 160, 152),
                (0, 0, 160, 125),
                (568, 372, 128, 100),
                (568, 372),
            ),
            (
                (568, 360, 168, 164),
                (0, 0, 210, 205),
                (547, 342, 210, 205),
                (568, 360),
            ),
        ] {
            assert_eq!(
                place(window, frame, Some(surface), 1.25, gate),
                surface_at(origin, Some(1.25))
            );
        }
        // Chromium's shadow in the screen's corner isn't GTK 4 scaled down.
        assert_eq!(
            place((16, 10, 400, 400), (0, 0, 432, 442), None, 1.25, gate),
            screen(None)
        );
        // A small dialog in logical pixels on a scaled display stays as it is.
        assert_eq!(
            place((300, 200, 240, 136), (0, 0, 240, 100), None, 1.25, gate),
            surface_at((300, 236), None)
        );

        // Clients scaled to 125% and 110% on a display at 100%, one of them in
        // the screen's corner.
        let surface = Some((585, 350, 750, 500));
        let window = (585, 314, 750, 536);
        assert_eq!(
            place(window, (468, 280, 600, 400), surface, 1.0, gate),
            None
        );
        let window = (0, 0, 660, 476);
        assert_eq!(place(window, (0, 33, 600, 400), None, 1.0, gate), None);
        // Frames that neither KWin's title bar and borders nor a shadow explain.
        let window = (100, 100, 500, 400);
        for (frame, why) in [
            ((100, 100, 500, 372), "a gap below"),
            ((110, 130, 485, 370), "uneven borders"),
            ((140, 140, 420, 320), "borders too wide"),
            ((100, 300, 500, 200), "title bar too tall"),
            ((90, 90, 530, 440), "uneven shadow"),
            ((20, 20, 660, 560), "shadow too wide"),
            ((0, 0, 500, 200), "title bar too tall for GTK 4"),
        ] {
            assert_eq!(place(window, frame, None, 1.0, gate), None, "{why}");
        }
        // No size, and coordinates that would overflow.
        let corner = (0, 0, 20, 20);
        assert_eq!(place(corner, (0, 0, 0, 0), None, 1.0, gate), None);
        let extreme = (i32::MIN, i32::MAX, i32::MAX, i32::MAX);
        assert_eq!(place(electron, extreme, None, 1.25, gate), None);
        // Native clients, popups and denied windows are never placed here.
        for gate in [
            KwinSurfaceGate {
                native_wayland: true,
                ..gate
            },
            KwinSurfaceGate {
                is_popup: true,
                ..gate
            },
            KwinSurfaceGate {
                allowed: false,
                ..gate
            },
        ] {
            assert_eq!(place(electron, frame, None, 1.0, gate), None);
        }
    }
}

#[cfg(test)]
mod hyprland_frame_tests {
    use super::*;

    fn frame(title: &str) -> HyprlandFrame {
        HyprlandFrame {
            ordinal: 7,
            title: title.into(),
            browser_root: true,
            size: Some((800, 600)),
        }
    }

    #[test]
    fn binds_unique_chromium_profile_title() {
        assert_eq!(
            correlate_hyprland_frame(
                &[frame("Page - Google Chrome - Cua Test")],
                &[
                    ("Page - Google Chrome", 800, 600, false),
                    ("Other", 800, 600, false)
                ],
                0,
            ),
            Some(7)
        );
    }

    #[test]
    fn rejects_generic_prefixes_unknown_roots_and_wrong_sizes() {
        assert!(!chromium_title_matches("Pageant", "Page"));
        assert!(!chromium_title_matches("Page - ", "Page"));
        let mut candidate = frame("Page - Google Chrome - Cua Test");
        candidate.browser_root = false;
        assert_eq!(
            correlate_hyprland_frame(
                &[candidate],
                &[("Page - Google Chrome", 800, 600, false)],
                0
            ),
            None
        );
        assert_eq!(
            correlate_hyprland_frame(
                &[frame("Page - Google Chrome - Cua Test")],
                &[("Page - Google Chrome", 801, 600, false)],
                0,
            ),
            None
        );
    }

    #[test]
    fn rejects_ambiguous_native_and_accessibility_candidates() {
        assert_eq!(
            correlate_hyprland_frame(
                &[frame("Page - Google Chrome - Cua Test")],
                &[
                    ("Page - Google Chrome", 800, 600, false),
                    ("Page - Google Chrome - Cua Test", 800, 600, false),
                ],
                0,
            ),
            None
        );
        assert_eq!(
            correlate_hyprland_frame(
                &[
                    frame("Page - Google Chrome"),
                    frame("Page - Google Chrome - Cua Test"),
                ],
                &[("Page - Google Chrome", 800, 600, false)],
                0,
            ),
            None
        );
    }

    #[test]
    fn niri_binds_only_the_window_a_lone_root_belongs_to() {
        // niri lists A and B for the process; only B's root is exported yet.
        let mut b = frame("B");
        b.browser_root = false;
        b.size = None;
        let clients = [("A", 800, 600, false), ("B", 800, 600, false)];
        assert_eq!(correlate_niri_frame(&[b], &clients, 0, 1), None);
        let mut b = frame("B");
        b.browser_root = false;
        assert_eq!(correlate_niri_frame(&[b], &clients, 1, 1), Some(7));
        // With one window for the process, its lone root is that window's,
        // whatever the toolkit names it.
        assert_eq!(
            correlate_niri_frame(&[frame("untitled")], &[("A", 800, 600, false)], 0, 1),
            Some(0)
        );
    }

    #[test]
    fn niri_frames_publish_only_when_the_toolkit_frame_is_the_window() {
        // Measured in the nested niri lane: GTK 3's frame with client-side
        // decorations includes a 26 px shadow on every side of a 940x780
        // window, which put every element 26 px right and below its pixels.
        assert!(!niri_frame_fits(Some((0, 0, 992, 832)), Some((940, 780))));
        // With niri's prefer-no-csd the frame is the window.
        assert!(niri_frame_fits(Some((0, 0, 940, 780)), Some((940, 780))));
        // A pixel of rounding (fractional scale) and nothing more.
        assert!(niri_frame_fits(Some((0, 0, 627, 519)), Some((626, 520))));
        assert!(!niri_frame_fits(Some((0, 0, 942, 780)), Some((940, 780))));
        // An unknown frame or an unplaced window proves nothing.
        assert!(!niri_frame_fits(None, Some((940, 780))));
        assert!(!niri_frame_fits(Some((0, 0, 940, 780)), None));
    }

    #[test]
    fn niri_binds_a_tiled_chromium_root_by_size() {
        // niri reports no position for tiled windows, but their size still
        // identifies the BrowserRootView whose title carries the profile.
        let tiled = |id, title: &str, size| crate::wayland::niri::Window {
            id,
            pid: Some(42),
            title: title.into(),
            app_id: "chromium".into(),
            workspace: Some(1),
            focused: false,
            focus_rank: 0,
            on_screen: true,
            size: Some(size),
            placement: Err(crate::wayland::niri::Unplaced::Tiled),
        };
        let owned = [
            niri_client(&tiled(1, "Page - Google Chrome", (800, 600))),
            niri_client(&tiled(2, "Other - Google Chrome", (640, 480))),
        ];
        let clients = owned
            .iter()
            .map(|(title, width, height, web_app)| (title.as_str(), *width, *height, *web_app))
            .collect::<Vec<_>>();
        let mut other = frame("Other - Google Chrome - Cua Test");
        other.ordinal = 8;
        other.size = Some((640, 480));
        let frames = [frame("Page - Google Chrome - Cua Test"), other];
        assert_eq!(correlate_niri_frame(&frames, &clients, 0, 2), Some(7));
        assert_eq!(correlate_niri_frame(&frames, &clients, 1, 2), Some(8));
    }

    const BRAVE_APP: &str = "brave-agimnkijcaahngcdmfeangaknmldooml-Default";

    #[test]
    fn recognizes_brave_root_and_web_app_ids_only() {
        assert!(is_browser_root_class("BrowserRootView"));
        assert!(is_browser_root_class("BraveBrowserRootView"));
        assert!(!is_browser_root_class("RootView"));
        assert!(!is_browser_root_class("FakeBrowserRootView"));
        assert!(is_chromium_web_app_id(BRAVE_APP));
        assert!(is_chromium_web_app_id(
            "chrome-agimnkijcaahngcdmfeangaknmldooml-Profile_1"
        ));
        assert!(!is_chromium_web_app_id("brave-browser"));
        assert!(!is_chromium_web_app_id("chromium"));
        // A 32-letter token outside Chromium's a-p alphabet, or from a
        // non-Chromium product, is not an installed web app.
        assert!(!is_chromium_web_app_id(
            "brave-zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz-Default"
        ));
        assert!(!is_chromium_web_app_id(
            "firefox-agimnkijcaahngcdmfeangaknmldooml-Default"
        ));
    }

    #[test]
    fn binds_brave_web_app_with_app_name_prefix() {
        // #4239: Brave's native title is `X - <page>`, its root exposes `<page>`.
        assert_eq!(
            correlate_hyprland_frame(
                &[frame("Home")],
                &[("X - Home", 800, 600, true), ("Other", 800, 600, false)],
                0,
            ),
            Some(7)
        );
    }

    #[test]
    fn refuses_web_app_prefix_without_proof() {
        // Not an installed web app: the prefix form is not accepted.
        assert_eq!(
            correlate_hyprland_frame(&[frame("Home")], &[("X - Home", 800, 600, false)], 0),
            None
        );
        // Not a browser root.
        let mut candidate = frame("Home");
        candidate.browser_root = false;
        assert_eq!(
            correlate_hyprland_frame(&[candidate], &[("X - Home", 800, 600, true)], 0),
            None
        );
        // Mismatched geometry.
        assert_eq!(
            correlate_hyprland_frame(&[frame("Home")], &[("X - Home", 801, 600, true)], 0),
            None
        );
        // Unrelated prefixes: no separator, empty app name, or partial title.
        assert!(!web_app_title_matches("Home", "XHome"));
        assert!(!web_app_title_matches("Home", " - Home"));
        assert!(!web_app_title_matches("Home", "X - MyHome"));
        assert!(!web_app_title_matches("", "X - "));
        // Two web-app windows whose titles both end in the frame's title.
        assert_eq!(
            correlate_hyprland_frame(
                &[frame("Home")],
                &[("X - Home", 800, 600, true), ("Y - Home", 800, 600, true)],
                0,
            ),
            None
        );
        // Two roots that both fit the one window.
        let mut other = frame("X - Home");
        other.ordinal = 8;
        assert_eq!(
            correlate_hyprland_frame(&[frame("Home"), other], &[("X - Home", 800, 600, true)], 0,),
            None
        );
    }

    #[test]
    fn sway_binds_only_the_requested_containers_root() {
        // Measured on headless Sway 1.12 with Chrome 157: beside the
        // BrowserRootView titled as Sway names the container, Chrome exports
        // an untitled RootView popup, and its root is larger than the
        // container, so the title is what correlates.
        let window = |id, pid, title: &str| crate::wayland::window_tree::Window {
            id,
            pid,
            title: title.into(),
            app_id: "google-chrome".into(),
            x: 0,
            y: 0,
            width: 1600,
            height: 1000,
            surface: crate::wayland::window_tree::Surface::Sway { content: (2, 2) },
            focused: false,
            visible: true,
            fullscreen: false,
        };
        let windows = [
            window(5, 42, "Page - Google Chrome"),
            window(6, 43, "Page - Google Chrome"),
            window(9, 42, "Other - Google Chrome"),
        ];
        // Another process's container, or an X11 window id, keeps its route.
        assert_eq!(tree_clients(&windows, 42, 6), None);
        assert_eq!(tree_clients(&windows, 42, 0x1a0_0003), None);
        let mut root = frame("Page - Google Chrome");
        root.size = Some((1616, 1016));
        let popup = HyprlandFrame {
            ordinal: 8,
            title: String::new(),
            browser_root: false,
            size: None,
        };
        let frames = [root, popup];
        let correlate = |id| {
            let (owned, target) = tree_clients(&windows, 42, id)?;
            let clients = owned
                .iter()
                .map(|(title, width, height, web_app)| (title.as_str(), *width, *height, *web_app))
                .collect::<Vec<_>>();
            correlate_niri_frame(&frames, &clients, target, frames.len())
        };
        assert_eq!(correlate(5), Some(7));
        // No exported root carries the other container's title.
        assert_eq!(correlate(9), None);
    }

    #[test]
    fn preserves_exact_non_chromium_matching() {
        let mut candidate = frame("Editor");
        candidate.browser_root = false;
        candidate.size = None;
        assert_eq!(
            correlate_hyprland_frame(&[candidate], &[("Editor", 800, 600, false)], 0),
            Some(7)
        );
        assert_eq!(
            correlate_hyprland_frame(&[frame("")], &[("", 800, 600, false)], 0),
            None
        );
    }

    fn kwin_window(xid: u64, title: &str, app_name: &str) -> crate::x11::WindowInfo {
        crate::x11::WindowInfo {
            xid,
            pid: Some(42),
            app_name: app_name.into(),
            title: title.into(),
            is_on_screen: true,
            z_index: Some(0),
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        }
    }

    #[test]
    fn kwin_caption_names_the_frame_past_the_marker_and_suffix() {
        for (caption, frame) in [
            ("Alpha", "Alpha"),
            ("Alpha — DemoApp", "Alpha"),
            ("Alpha -- DemoApp", "Alpha"),
            ("Alpha — DemoApp", "Alpha — DemoApp"),
            // Only the last separator starts the suffix.
            ("a — b -- c — DemoApp", "a — b -- c"),
            ("a — b -- DemoApp", "a — b"),
            // KWin simplifies whitespace; the application's title keeps it.
            ("Alpha Beta — DemoApp", " Alpha \n Beta "),
            ("Alpha <2>", "Alpha"),
            ("Alpha <2>\u{200e}", "Alpha"),
            ("Alpha — DemoApp <12>\u{200e}", "Alpha"),
            ("Alpha — DemoApp <2>\u{200e}", "Alpha — DemoApp"),
            ("Alpha <2>", "Alpha <2>"),
        ] {
            assert!(kwin_caption_names(caption, frame), "{caption:?} {frame:?}");
        }
        for (caption, frame) in [
            ("", ""),
            ("  ", " "),
            ("Alpha", ""),
            (" — DemoApp", ""),
            ("Alpha — ", "Alpha"),
            ("Alpha - DemoApp", "Alpha"),
            ("a — b — DemoApp", "a"),
            ("Alpha <two>", "Alpha"),
            ("Alpha <>", "Alpha"),
            ("Alpha<2>", "Alpha"),
            ("Alpha", "Alpha — DemoApp"),
        ] {
            assert!(!kwin_caption_names(caption, frame), "{caption:?} {frame:?}");
        }
    }

    #[test]
    fn kwin_correlates_each_window_by_its_caption() {
        let first = kwin_window(0xE000_0001, "Alpha", "kate");
        let second = kwin_window(0xE000_0002, "Beta", "kate");
        let owned = [&first, &second];
        let frames = [(0, "frame", "Alpha"), (1, "frame", "Beta")];
        assert_eq!(correlate_kwin_frame(&frames, &owned, first.xid), Some(0));
        assert_eq!(correlate_kwin_frame(&frames, &owned, second.xid), Some(1));

        // QtQuick frames omit the suffix KWin shows, in every window.
        let first = kwin_window(0xE000_0003, "Alpha — DemoApp", "demoapp");
        let second = kwin_window(0xE000_0004, "Beta — DemoApp", "demoapp");
        let owned = [&first, &second];
        assert_eq!(correlate_kwin_frame(&frames, &owned, first.xid), Some(0));
        assert_eq!(correlate_kwin_frame(&frames, &owned, second.xid), Some(1));

        // The suffix is a display name, which need not resemble the app id,
        // and a top-level that is not a window does not compete for it.
        let solo = kwin_window(
            0xE000_0005,
            "Solo — System Monitor",
            "org.kde.plasma-systemmonitor",
        );
        assert_eq!(
            correlate_kwin_frame(
                &[(0, "tool tip", "Solo"), (1, "frame", "Solo")],
                &[&solo],
                solo.xid
            ),
            Some(1)
        );
        // A frame of any other name is not proven, even when it is alone.
        assert_eq!(
            correlate_kwin_frame(&[(0, "frame", "Other")], &[&solo], solo.xid),
            None
        );
    }

    #[test]
    fn kwin_duplicate_marker_matches_only_across_processes() {
        let other = crate::x11::WindowInfo {
            pid: Some(99),
            ..kwin_window(0xE000_0001, "x", "kate")
        };
        let marked = kwin_window(0xE000_0002, "x <2>\u{200e}", "kate");
        let all = [other, marked.clone()];
        let owned = kwin_owned_top_levels(&all, 42, |_| false);
        assert_eq!(
            correlate_kwin_frame(&[(0, "frame", "x")], &owned, marked.xid),
            Some(0)
        );

        // In one process nothing says which "x" is which, even while only one
        // of the two frames is published.
        let first = kwin_window(0xE000_0003, "x", "kate");
        let owned = [&first, &marked];
        let frames = [(0, "frame", "x"), (1, "frame", "x")];
        for frames in [&frames[..], &frames[..1]] {
            for window in owned {
                assert_eq!(correlate_kwin_frame(frames, &owned, window.xid), None);
            }
        }
    }

    #[test]
    fn kwin_exact_titles_do_not_outrank_suffixed_ones() {
        // One frame fits both windows.
        let plain = kwin_window(0xE000_0001, "Document", "kate");
        let suffixed = kwin_window(0xE000_0002, "Document — Kate", "kate");
        let owned = [&plain, &suffixed];
        for window in owned {
            assert_eq!(
                correlate_kwin_frame(&[(0, "frame", "Document")], &owned, window.xid),
                None
            );
        }
        // One window fits both frames.
        assert_eq!(
            correlate_kwin_frame(
                &[(0, "frame", "Document"), (1, "frame", "Document — Kate")],
                &[&suffixed],
                suffixed.xid
            ),
            None
        );
    }

    #[test]
    fn kwin_popup_filtering_keeps_top_level_single_and_unique() {
        let top = kwin_window(0xE000_0010, "Document — Kate", "org.kde.kate");
        let popup = kwin_window(0xE000_0011, "Document — Kate", "org.kde.kate");
        let other_pid = crate::x11::WindowInfo {
            pid: Some(99),
            ..kwin_window(0xE000_0012, "Document — Kate", "org.kde.kate")
        };
        let all = [top.clone(), popup.clone(), other_pid];
        let owned = kwin_owned_top_levels(&all, 42, |id| id == popup.xid);
        assert_eq!(owned.len(), 1);
        assert_eq!(owned[0].xid, top.xid);
        assert_eq!(
            correlate_kwin_frame(&[(0, "frame", "Document")], &owned, top.xid),
            Some(0)
        );
    }

    #[test]
    fn kwin_withholds_ambiguous_untitled_or_non_window_frames() {
        let dup_a = kwin_window(0xE000_0001, "Same", "kate");
        let dup_b = kwin_window(0xE000_0002, "Same", "kate");
        assert_eq!(
            correlate_kwin_frame(&[(0, "frame", "Same")], &[&dup_a, &dup_b], dup_a.xid),
            None
        );

        let untitled = kwin_window(0xE000_0003, "   ", "kate");
        assert_eq!(
            correlate_kwin_frame(&[(0, "frame", "")], &[&untitled], untitled.xid),
            None
        );

        let single = kwin_window(0xE000_0004, "Unique", "kate");
        // Two matching AT-SPI frames are ambiguous.
        assert_eq!(
            correlate_kwin_frame(
                &[(0, "frame", "Unique"), (1, "panel", "Unique")],
                &[&single],
                single.xid,
            ),
            None
        );
        // Non-window roles (e.g., menu / tooltip) are ignored.
        assert_eq!(
            correlate_kwin_frame(&[(0, "menu", "Unique")], &[&single], single.xid),
            None
        );
        // Qt filler/panel top-levels are accepted.
        assert_eq!(
            correlate_kwin_frame(&[(0, "filler", "Unique")], &[&single], single.xid),
            Some(0)
        );
    }
}

fn is_kwin_window_role(role: &str) -> bool {
    matches!(
        role,
        "frame" | "window" | "dialog" | "alert" | "file chooser" | "filler" | "panel"
    )
}

/// Whether KWin's `caption` is the caption of a window the application titles
/// `frame_name`. KWin simplifies whitespace and marks equal captions " <2>",
/// and QtQuick leaves the " — <display name>" suffix out of the frame's name.
fn kwin_caption_names(caption: &str, frame_name: &str) -> bool {
    let simplified = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let (caption, name) = (simplified(caption), simplified(frame_name));
    if name.is_empty() {
        return false;
    }
    let unmarked = without_kwin_duplicate_marker(&caption);
    let suffix_at = [" — ", " -- "]
        .iter()
        .filter_map(|separator| unmarked.rfind(separator))
        .max();
    // Simplified text never ends in a space, so a separator found here always
    // has a suffix after it.
    name == caption || name == unmarked || suffix_at.is_some_and(|at| name == unmarked[..at])
}

/// `caption` without the " <N>" KWin appends, with a left-to-right mark, to
/// tell windows of equal caption apart.
fn without_kwin_duplicate_marker(caption: &str) -> &str {
    caption
        .strip_suffix('\u{200e}')
        .unwrap_or(caption)
        .strip_suffix('>')
        .and_then(|rest| rest.rsplit_once(" <"))
        .filter(|(_, number)| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
        .map_or(caption, |(title, _)| title)
}

fn kwin_owned_top_levels(
    windows: &[crate::x11::WindowInfo],
    pid: u32,
    is_popup: impl Fn(u64) -> bool,
) -> Vec<&crate::x11::WindowInfo> {
    windows
        .iter()
        .filter(|w| w.pid == Some(pid) && !is_popup(w.xid))
        .collect()
}

/// Correlate a KWin top-level window against AT-SPI top-level `(ordinal, role, name)`
/// entries. The caption must name exactly one frame, and that frame's name must
/// fit no other window of the process.
fn correlate_kwin_frame(
    frames: &[(usize, &str, &str)],
    owned: &[&crate::x11::WindowInfo],
    xid: u64,
) -> Option<usize> {
    let target = owned.iter().find(|w| w.xid == xid)?;
    let mut matching = frames.iter().filter(|(_, role, name)| {
        is_kwin_window_role(role) && kwin_caption_names(&target.title, name)
    });
    let &(ordinal, _, name) = matching.next()?;
    let unique = matching.next().is_none()
        && owned
            .iter()
            .filter(|w| kwin_caption_names(&w.title, name))
            .count()
            == 1;
    unique.then_some(ordinal)
}

/// Resolve native window `xid` to the ordinal of the application top-level that
/// renders it, or `None` when that cannot be proven. `None` means the walk stays
/// application-wide except on KWin, which withholds ambiguous trees: callers
/// that merely want a tree carry on, and callers that need window identity must
/// refuse.
async fn resolve_window_frame(
    conn: &AccessibilityConnection,
    pid: u32,
    xid: u64,
    seeds: &[RawObjectRef],
) -> Option<usize> {
    if crate::wayland::kwin_capture::listed(xid) {
        use crate::wayland::kwin_capture;
        if !kwin_capture::knows_window(xid) {
            return None;
        }
        // Plasma gives exact window IDs, but Qt may expose client-local frames.
        // Match a unique caption on both sides instead of guessing by position.
        if kwin_capture::popup_owner(xid).is_some() {
            return None;
        }
        let windows = bounded_blocking(kwin_capture::list_windows).await?.ok()?;
        let owned =
            kwin_owned_top_levels(&windows, pid, |id| kwin_capture::popup_owner(id).is_some());
        let mut frames = Vec::new();
        for (ordinal, oref) in seeds.iter().enumerate() {
            let acc = call(accessible_for(conn, oref)).await?.ok()?;
            let role = accessible_role_name(&acc).await?.ok()?;
            if !is_kwin_window_role(&role) {
                continue;
            }
            let name = call(acc.name()).await?.ok()?;
            frames.push((ordinal, role, name));
        }
        let borrowed: Vec<_> = frames
            .iter()
            .map(|(ordinal, role, name)| (*ordinal, role.as_str(), name.as_str()))
            .collect();
        return correlate_kwin_frame(&borrowed, &owned, xid);
    }
    let hyprland = crate::wayland::is_wayland() && crate::wayland::hyprland::is_session();
    // Before the single-root shortcut: niri may list a window whose root is
    // not exported yet, and the one root then belongs to another window.
    let niri = !hyprland && crate::wayland::is_wayland() && crate::wayland::niri::is_session();
    // Sway names a native window by its container id. An id Sway does not
    // list for this pid keeps the routes below.
    let sway = if hyprland || niri || !crate::wayland::is_wayland() {
        None
    } else {
        crate::wayland::window_tree::snapshot().and_then(|windows| tree_clients(&windows, pid, xid))
    };
    let on_sway = sway.is_some();
    if hyprland || niri || on_sway {
        let (owned, target): OwnedClients = if let Some(sway) = sway {
            sway
        } else if hyprland {
            let windows = crate::wayland::hyprland::list_windows().ok()?;
            let owned: Vec<_> = windows.iter().filter(|window| window.pid == pid).collect();
            let target = owned.iter().position(|window| window.address == xid)?;
            let owned = owned
                .iter()
                .map(|window| {
                    (
                        window.title.clone(),
                        window.width,
                        window.height,
                        is_chromium_web_app_id(&window.app_id),
                    )
                })
                .collect();
            (owned, target)
        } else {
            // An X11 client's niri pid is xwayland-satellite's, so it never
            // matches and its walk stays unscoped.
            let windows = crate::wayland::niri::list_windows().ok()?;
            let owned: Vec<_> = windows
                .iter()
                .filter(|window| window.pid == Some(pid))
                .collect();
            let target = owned.iter().position(|window| window.id == xid)?;
            let owned = owned.iter().map(|window| niri_client(window)).collect();
            (owned, target)
        };
        let chromium = std::fs::read_link(format!("/proc/{pid}/exe"))
            .ok()
            .and_then(|path| {
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .is_some_and(|name| crate::chromium::is_chromium_identity(&name));
        let mut frames = Vec::new();
        for (ordinal, oref) in seeds.iter().enumerate() {
            let acc = call(accessible_for(conn, oref)).await?.ok()?;
            let role = accessible_role_name(&acc).await?.ok()?;
            if !is_window_role(&role) {
                continue;
            }
            let title = call(acc.name()).await?.ok()?;
            let browser_root = if chromium {
                call(acc.get_attributes())
                    .await?
                    .ok()?
                    .get("class")
                    .is_some_and(|class| is_browser_root_class(class))
            } else {
                false
            };
            let size = if browser_root {
                let proxies = call(acc.proxies()).await?.ok()?;
                let component = call(proxies.component()).await?.ok()?;
                let (_, _, width, height) =
                    call(component.get_extents(CoordType::Screen)).await?.ok()?;
                Some((width, height))
            } else {
                None
            };
            frames.push(HyprlandFrame {
                ordinal,
                title,
                browser_root,
                size,
            });
        }
        let clients = owned
            .iter()
            .map(|(title, width, height, web_app)| (title.as_str(), *width, *height, *web_app))
            .collect::<Vec<_>>();
        return if niri || on_sway {
            correlate_niri_frame(&frames, &clients, target, seeds.len())
        } else {
            correlate_hyprland_frame(&frames, &clients, target)
        };
    }
    if crate::wayland::is_wayland() && !crate::wayland::shell_helper::gnome_shell_session() {
        if let Some(ordinal) = (0..seeds.len()).find(|&i| accessibility_window_id(pid, i) == xid) {
            return Some(ordinal);
        }
    }
    if seeds.len() == 1 {
        // One top-level: on X11, and on compositors without a GNOME Shell,
        // the caller's window is the only thing this application could be
        // showing, and no geometry round-trip can make that more certain.
        // GNOME's AT-SPI tree can omit a window the Shell has mapped, so
        // there the Shell must vouch for it (`lone_top_level_renders`).
        let proven = !crate::wayland::is_wayland()
            || bounded_blocking(move || lone_top_level_proves_window(pid, xid))
                .await
                .unwrap_or(false);
        if proven {
            return Some(0);
        }
    }
    if crate::wayland::is_wayland() {
        return None;
    }
    // A popup menu / popover is an override-redirect window the WM's client
    // list never carries: describe it from the server directly, and let it
    // correlate with the toolkit's popup toplevels (role `window` for GTK
    // menus, `menu` / `popup menu` elsewhere).
    let natives = crate::x11::list_windows(Some(pid));
    let (window, popup) = match natives.iter().find(|candidate| candidate.xid == xid) {
        Some(window) => (window.clone(), false),
        None => (
            crate::x11::window_info(xid).filter(|w| w.is_on_screen)?,
            true,
        ),
    };
    let mut candidates: Vec<(usize, (i32, i32, i32, i32))> = Vec::new();
    for (ordinal, oref) in seeds.iter().enumerate() {
        let Some(Ok(acc)) = call(accessible_for(conn, oref)).await else {
            continue;
        };
        // Menus, tooltips and other transients are top-level accessibles too;
        // only real windows can correspond to a managed native window id.
        let role = match accessible_role_name(&acc).await {
            Some(Ok(role)) => role,
            _ => continue,
        };
        let real_window = is_window_role(&role);
        let popup_toplevel = matches!(role.as_str(), "window" | "menu" | "popup menu");
        if !(real_window || (popup && popup_toplevel)) {
            continue;
        }
        let Some(Ok(proxies)) = call(acc.proxies()).await else {
            continue;
        };
        let Some(Ok(component)) = call(proxies.component()).await else {
            continue;
        };
        if let Some(Ok(extents)) = call(component.get_extents(CoordType::Screen)).await {
            candidates.push((ordinal, extents));
        }
    }
    let resolved = settled_frame_match(&candidates, &window, &natives, || {
        crate::x11::window_info(xid)
    });
    if resolved.is_none() {
        dlog!(
            "could not correlate xid {xid} to one of pid {pid}'s {} top-level frame(s); \
             walk stays application-scoped",
            candidates.len()
        );
    }
    resolved
}

/// A node the walk has discovered but not visited yet.
struct Unvisited {
    /// Unique within the walk; names this node's read in [`ReadAhead`].
    key: u64,
    oref: RawObjectRef,
    depth: usize,
    /// What `max_depth` bounds: an anonymous wrapper passes its own to its
    /// children (see `is_anonymous_wrapper`).
    logical_depth: usize,
    /// Inherited from ancestors, so editables in page content can be told
    /// from browser chrome.
    in_web_doc: bool,
    /// See [`Visited::web_view`].
    web_view: Option<u64>,
    /// A direct child of a `menu bar`: a top-level menu whose popup is not
    /// open keeps its child count but is not descended into.
    under_menubar: bool,
    /// The top-level window this node belongs to: its position in the
    /// application's `get_children()` order.
    frame_ordinal: usize,
}

/// The web view of the node `key` on `bus`, given its parent's view and unique
/// bus name. WebKitGTK embeds a view by its process's well-known name, and
/// then names the nodes below by the unique one.
fn web_view_of(bus: &str, parent: Option<(u64, Option<&str>)>, key: u64) -> Option<u64> {
    let well_known = is_web_process_bus(bus);
    match parent {
        Some((view, owner)) if well_known || owner == Some(bus) => Some(view),
        _ => well_known.then_some(key),
    }
}

#[derive(Clone, Copy)]
struct ReadPlan {
    /// WebKitGTK's web process answers for this node.
    web_process: bool,
    child_cap: usize,
}

/// What the application answered about one node.
struct NodeFacts<'a> {
    acc: AccessibleProxy<'a>,
    ifaces: atspi::InterfaceSet,
    role: String,
    /// The accessible name, or the Text content or label standing in for it.
    name: String,
    state: Option<atspi::StateSet>,
    /// Empty for a leaf and for a container past the enumeration cap; `None`
    /// when the application did not answer in time.
    children: Option<Result<Vec<RawObjectRef>>>,
    child_count: usize,
    actions: Vec<String>,
    value: Option<String>,
    document_uri: Option<String>,
    description: String,
}

enum NodeRead<'a> {
    Facts(Box<NodeFacts<'a>>),
    /// A top-level of role `tool tip`, which is never read or entered.
    Tooltip,
    /// The node itself refused: it is gone, or its reference is unusable.
    Unreadable,
    TimedOut,
}

/// How many of one node's action names are asked for at once.
const ACTION_NAME_CONCURRENCY: usize = 4;

/// Ask the application everything the walk needs to know about one node, in
/// as few round-trip times as its answers allow. Decides nothing about the
/// tree, so the walk can run several of these at once.
async fn read_node<'a>(
    conn: &'a AccessibilityConnection,
    oref: RawObjectRef,
    identity: Option<RawObjectRef>,
    depth: usize,
    plan: ReadPlan,
) -> NodeRead<'a> {
    let zconn = conn.connection();
    // The first use of this proxy round-trips to the target app. On a
    // modal-grabbed (AT-SPI-unresponsive) app that is the await that actually
    // hangs, so every step here MUST carry the per-call timeout (#1936).
    let acc = match call(accessible_for(conn, identity.as_ref().unwrap_or(&oref))).await {
        Some(Ok(acc)) => acc,
        Some(Err(error)) => {
            dlog!("  accessible_for failed: {error:#}");
            return NodeRead::Unreadable;
        }
        None => return NodeRead::TimedOut,
    };
    // Pipeline individual property reads with GetState on every toolkit.
    // Never issue Properties.GetAll (see accessible_via_bus).
    let state_and_properties = async {
        tokio::join!(
            call(acc.get_state()),
            call(acc.name()),
            call(raw_child_count(zconn, &oref)),
        )
    };
    let role = async {
        let role = if plan.web_process {
            web_process_role_name(&acc).await
        } else {
            accessible_role_name(&acc).await
        };
        role.and_then(Result::ok)
    };
    // A toplevel transient of role `tool tip` is never read or entered: gail
    // (GTK2, e.g. GIMP 2.10) answers `name` on a tooltip-role popup whose
    // child is not a plain label with a `g_message` ("ATK_ROLE_TOOLTIP object
    // found, but doesn't look like a tooltip"), which GIMP shows as a "GIMP
    // Message" dialog. Such a popup exists only after the real pointer hovered
    // a widget (foreground delivery); it carries no actionable element, so
    // skipping it changes nothing else. One extra round-trip per toplevel, not
    // per node.
    let (ifaces, role, (state, name, count)) = if depth == 0 {
        let (ifaces, role) = tokio::join!(call(acc.get_interfaces()), role);
        if matches!(ifaces, Some(Ok(_))) && role.as_deref().is_some_and(is_tooltip_role) {
            return NodeRead::Tooltip;
        }
        (ifaces, role, state_and_properties.await)
    } else {
        tokio::join!(call(acc.get_interfaces()), role, state_and_properties)
    };
    // Unreachable and defunct nodes must not trigger any follow-up queries.
    let ifaces = match ifaces {
        Some(Ok(ifaces)) => ifaces,
        Some(Err(error)) => {
            dlog!("  get_interfaces failed: {error:#}");
            return NodeRead::Unreadable;
        }
        None => return NodeRead::TimedOut,
    };
    let state = state.and_then(Result::ok);
    if state.is_some_and(|s| s.contains(State::Defunct)) {
        return NodeRead::Unreadable;
    }
    let role = role.unwrap_or_default();
    let name = name.and_then(Result::ok).unwrap_or_default();
    let role_lower = role.to_ascii_lowercase();
    let has_editable = ifaces.contains(Interface::EditableText);
    let editable_state = state.as_ref().is_some_and(|s| s.contains(State::Editable));
    let has_value = ifaces.contains(Interface::Value);
    let child_count = match &count {
        Some(Ok(count)) => usize::try_from(*count).unwrap_or(0),
        _ => 0,
    };

    // Fetch the child list only for real containers within the cap: leaves
    // (the majority of nodes) save a round-trip, and a huge container is
    // never enumerated (see CHILD_ENUMERATION_CAP).
    let children = async {
        match count {
            Some(Ok(_)) if child_count == 0 || child_count > plan.child_cap => Some(Ok(Vec::new())),
            // Count unavailable (older bridges, error): fall back to the
            // historical unconditional fetch.
            Some(_) => call(raw_children(zconn, &oref)).await,
            None => None,
        }
    };
    let actions = async {
        if !ifaces.contains(Interface::Action) {
            return Vec::new();
        }
        let Some(action) = interface_of::<ActionProxy<'_>>(&acc).await else {
            return Vec::new();
        };
        // WebKit has exactly one action on every node, named or not.
        let count = if plan.web_process {
            1
        } else {
            call(action.n_actions())
                .await
                .and_then(Result::ok)
                .unwrap_or(0)
        };
        let action = &action;
        // Preserve the AT-SPI action index even when an individual name
        // lookup fails. `do_action` takes this original index, so compacting
        // the vector could otherwise actuate a different action than the name
        // we selected.
        futures_util::stream::iter(0..count)
            .map(|index| async move {
                call(action.get_name(index))
                    .await
                    .and_then(Result::ok)
                    .unwrap_or_default()
            })
            .buffered(ACTION_NAME_CONCURRENCY)
            .collect::<Vec<_>>()
            .await
    };
    let value = async {
        if has_value {
            let value = interface_of::<ValueProxy<'_>>(&acc).await?;
            let current = call(value.current_value()).await?.ok()?;
            Some(format_value(current))
        } else if role_lower == "combo box"
            && !has_editable
            && ifaces.contains(Interface::Selection)
        {
            // A closed, non-editable combo often has no Value or Text. Read
            // the current selection, just as set_value does for its readback.
            selected_child_name(conn, &interface_of(&acc).await?).await
        } else {
            None
        }
    };
    // Text content is where editable/entry text (the typed string) lives;
    // `name` is usually empty for such widgets.
    let text_content = async {
        if !ifaces.contains(Interface::Text)
            || !text_content_matters(&role_lower, has_editable, editable_state, has_value, &name)
        {
            return None;
        }
        let text = interface_of::<TextProxy<'_>>(&acc).await?;
        let count = call(text.character_count()).await?.ok()?;
        if count <= 0 {
            return None;
        }
        let (start, end) = text_read_range(count, is_terminal_role(&role_lower));
        call(text.get_text(start, end)).await?.ok()
    };
    let document_uri = async {
        // Chromium puts the Document interface on nearly every node; only a
        // document's own URI names the rendered page, so read it there alone.
        if !ifaces.contains(Interface::Document)
            || !matches!(role_lower.as_str(), "document web" | "document frame")
        {
            return None;
        }
        // Chromium maps AXTreeData.url to the standard ATK / AT-SPI Document
        // "URI" attribute. It is the rendered destination, unlike localized
        // names and titles.
        let document = interface_of::<DocumentProxy<'_>>(&acc).await?;
        call(document.get_attribute_value("URI"))
            .await?
            .ok()
            .filter(|uri| !uri.trim().is_empty())
    };
    // AT-SPI `Description` for controls (one `Get` per actionable node, never
    // for passive containers/labels): Qt reports tooltips there.
    let is_control = ifaces.contains(Interface::Action)
        || has_value
        || has_editable
        || (ifaces.contains(Interface::Component) && is_control_role(&role_lower));
    let description = async {
        if !is_control {
            return None;
        }
        call(acc.description()).await?.ok()
    };
    let (children, actions, value, text_content, document_uri, description) = tokio::join!(
        children,
        actions,
        value,
        text_content,
        document_uri,
        description
    );

    // Text content becomes the value of an editable widget or terminal, and
    // the display name of an unnamed text widget (see `promote_text_content`).
    let (value, mut name) = promote_text_content(
        &role_lower,
        has_editable,
        editable_state,
        has_value,
        value,
        text_content.unwrap_or_default(),
        name,
    );
    // An unnamed value/editable control: its `LABELLED_BY` relation names it
    // (GTK grids, Qt forms with buddies). One relation read plus one name
    // read, only for the controls that need it.
    if name.trim().is_empty() && (has_value || has_editable || is_control_role(&role_lower)) {
        if let Some(label) = labelled_by_name(conn, &acc).await {
            name = label;
        }
    }
    let description = description.unwrap_or_default().trim().to_owned();
    NodeRead::Facts(Box::new(NodeFacts {
        acc,
        ifaces,
        role,
        name,
        state,
        children,
        child_count,
        actions,
        value,
        document_uri,
        description,
    }))
}

#[cfg(test)]
mod node_read_tests {
    use super::input_dispatch_tests::{private_bus, PrivateBus};
    use super::*;
    use std::sync::Arc;

    const WEB_PROCESS: &str = "org.cua.Fake.Sandboxed.WebProcess-1";

    /// An application that answers from a script and logs what it was asked.
    struct App {
        _bus: PrivateBus,
        conn: AccessibilityConnection,
        name: String,
        log: Arc<Mutex<Vec<String>>>,
    }

    type Reply = zbus::Result<()>;

    /// Paths name what is special about a node; everything else about it is
    /// the same: a showing, enabled button with one child and two actions.
    async fn answer(
        conn: &zbus::Connection,
        call: &zbus::Message,
        log: &Mutex<Vec<String>>,
    ) -> Reply {
        let header = call.header();
        let path = header.path().unwrap().as_str().to_owned();
        let is = |what: &str| path.contains(what);
        let member = header.member().unwrap().as_str().to_owned();
        let body = call.body();
        let asked = match member.as_str() {
            "Get" => format!("Get:{}", body.deserialize::<(String, String)>().unwrap().1),
            "GetName" => format!("GetName:{}", body.deserialize::<i32>().unwrap()),
            _ => member,
        };
        log.lock().unwrap().push(asked.clone());
        let value = |value: zbus::zvariant::Value<'static>| (value,);
        match asked.as_str() {
            "GetInterfaces" => {
                let interfaces: &[&str] = if is("document") {
                    &["Accessible", "Document", "Text", "EditableText"]
                } else if is("value") {
                    &["Accessible", "Value", "Action"]
                } else if is("label") {
                    &["Accessible"]
                } else {
                    &["Accessible", "Component", "Action"]
                };
                let interfaces: Vec<_> = interfaces
                    .iter()
                    .map(|interface| format!("org.a11y.atspi.{interface}"))
                    .collect();
                conn.reply(&header, &interfaces).await
            }
            "GetRoleName" if is("document") => conn.reply(&header, &"document web").await,
            "GetRoleName" if is("label") => conn.reply(&header, &"label").await,
            "GetRoleName" if is("tooltip") => conn.reply(&header, &"tool tip").await,
            // WebKit's bridge names only its text nodes.
            "GetRoleName" if is("web") => {
                conn.reply(&header, &if is("static") { "text" } else { "" })
                    .await
            }
            "GetRoleName" => conn.reply(&header, &"push button").await,
            "GetRole" => {
                let role = if is("static") {
                    atspi::Role::Static
                } else {
                    atspi::Role::Button
                };
                conn.reply(&header, &(role as u32)).await
            }
            "GetState" if is("stateless") => {
                conn.reply_error(&header, "org.freedesktop.DBus.Error.Failed", &"no")
                    .await
            }
            "GetState" => {
                let mut state = StateSet::new(State::Enabled);
                state.insert(State::Showing);
                if is("defunct") {
                    state = StateSet::new(State::Defunct);
                }
                let bits = state.bits();
                conn.reply(&header, &vec![bits as u32, (bits >> 32) as u32])
                    .await
            }
            "Get:Name" => conn.reply(&header, &value("Save".into())).await,
            "Get:Description" => {
                conn.reply(&header, &value(" Writes the file ".into()))
                    .await
            }
            "Get:ChildCount" => conn.reply(&header, &value(1i32.into())).await,
            "Get:NActions" => conn.reply(&header, &value(2i32.into())).await,
            "GetName:0" => conn.reply(&header, &"click").await,
            "GetName:1" => conn.reply(&header, &"").await,
            "GetChildren" => {
                let child = zbus::zvariant::ObjectPath::try_from("/child").unwrap();
                conn.reply(&header, &vec![(":1.99", child)]).await
            }
            other => {
                let error = format!("unexpected {other}");
                conn.reply_error(&header, "org.freedesktop.DBus.Error.UnknownMethod", &error)
                    .await
            }
        }
    }

    /// Withhold the first replies until the whole expected round has arrived.
    /// A sequential read would time out before issuing the remaining calls.
    fn app(first_round: usize) -> Option<App> {
        let (bus, address) = private_bus()?;
        let log = Arc::new(Mutex::new(Vec::new()));
        let (conn, name) = runtime().block_on(async {
            let service = zbus::connection::Builder::address(address.as_str())
                .unwrap()
                .name(WEB_PROCESS)
                .unwrap()
                .build()
                .await
                .unwrap();
            let name = service.unique_name().unwrap().to_string();
            let mut calls = zbus::MessageStream::from(&service).filter_map(|message| {
                std::future::ready(
                    message
                        .ok()
                        .filter(|call| call.message_type() == zbus::message::Type::MethodCall),
                )
            });
            let log = log.clone();
            tokio::spawn(async move {
                let first = calls.by_ref().take(first_round).collect::<Vec<_>>().await;
                for call in first {
                    answer(&service, &call, &log).await.unwrap();
                }
                while let Some(call) = calls.next().await {
                    answer(&service, &call, &log).await.unwrap();
                }
            });
            let conn = AccessibilityConnection::from_address(address.parse().unwrap())
                .await
                .unwrap();
            (conn, name)
        });
        Some(App {
            _bus: bus,
            conn,
            name,
            log,
        })
    }

    const NATIVE: ReadPlan = ReadPlan {
        web_process: false,
        child_cap: CHILD_ENUMERATION_CAP,
    };
    const WEBKIT: ReadPlan = ReadPlan {
        web_process: true,
        ..NATIVE
    };

    impl App {
        fn read_at(&self, path: &str, depth: usize, plan: ReadPlan) -> (NodeRead<'_>, Vec<String>) {
            let oref = RawObjectRef {
                name: if plan.web_process {
                    WEB_PROCESS.into()
                } else {
                    self.name.clone()
                },
                path: path.into(),
            };
            let read = runtime().block_on(read_node(&self.conn, oref, None, depth, plan));
            let mut calls = std::mem::take(&mut *self.log.lock().unwrap());
            assert!(
                !calls.iter().any(|call| call == "GetAll"),
                "{path}: {calls:?}"
            );
            calls.sort();
            (read, calls)
        }

        fn read(&self, path: &str, plan: ReadPlan) -> (NodeFacts<'_>, Vec<String>) {
            let (read, calls) = self.read_at(path, 1, plan);
            let NodeRead::Facts(facts) = read else {
                panic!("{path} was not read");
            };
            (*facts, calls)
        }
    }

    #[test]
    fn controls_use_individual_properties_even_when_state_is_unavailable() {
        let Some(app) = app(5) else { return };
        for path in ["/button", "/stateless"] {
            let (facts, asked) = app.read(path, NATIVE);
            assert_eq!(facts.state.is_none(), path == "/stateless");
            assert_eq!(facts.name, "Save");
            assert_eq!(facts.description, "Writes the file");
            assert_eq!(facts.child_count, 1);
            assert_eq!(facts.children.unwrap().unwrap()[0].path, "/child");
            assert_eq!(
                facts.actions,
                ["click", ""],
                "a blank action keeps its index"
            );
            assert_eq!(
                asked,
                [
                    "Get:ChildCount",
                    "Get:Description",
                    "Get:NActions",
                    "Get:Name",
                    "GetChildren",
                    "GetInterfaces",
                    "GetName:0",
                    "GetName:1",
                    "GetRoleName",
                    "GetState",
                ]
            );
        }
    }

    #[test]
    fn passive_nodes_skip_description() {
        let Some(app) = app(5) else { return };
        let (facts, asked) = app.read("/label", NATIVE);
        assert!(facts.description.is_empty());
        assert!(!asked.iter().any(|call| call == "Get:Description"));
    }

    #[test]
    fn top_level_tooltips_are_skipped_before_reading_the_name() {
        let Some(app) = app(2) else { return };
        let (read, asked) = app.read_at("/tooltip", 0, NATIVE);
        assert!(matches!(read, NodeRead::Tooltip));
        assert_eq!(asked, ["GetInterfaces", "GetRoleName"]);
    }

    #[test]
    fn defunct_nodes_stop_after_the_initial_queries() {
        let Some(app) = app(2) else { return };
        for (path, plan, role_call) in [
            ("/defunct/value", NATIVE, "GetRoleName"),
            ("/defunct/document", NATIVE, "GetRoleName"),
            ("/web/defunct", WEBKIT, "GetRole"),
        ] {
            for depth in [0, 1] {
                let (read, asked) = app.read_at(path, depth, plan);
                assert!(matches!(read, NodeRead::Unreadable));
                assert_eq!(
                    asked,
                    [
                        "Get:ChildCount",
                        "Get:Name",
                        "GetInterfaces",
                        role_call,
                        "GetState"
                    ],
                    "{path} at depth {depth}"
                );
            }
        }
    }

    #[test]
    fn a_web_process_node_is_named_by_its_role() {
        let Some(app) = app(5) else { return };
        let (facts, asked) = app.read("/web/button", WEBKIT);
        assert_eq!(facts.role, "button");
        assert!(facts.state.is_some());
        assert_eq!(facts.name, "Save");
        assert_eq!(facts.description, "Writes the file");
        assert_eq!(facts.actions, ["click"]);
        assert_eq!(
            asked,
            [
                "Get:ChildCount",
                "Get:Description",
                "Get:Name",
                "GetChildren",
                "GetInterfaces",
                "GetName:0",
                "GetRole",
                "GetState",
            ]
        );
        // The one role whose own name is not the one `GetRole` maps to.
        let (facts, asked) = app.read("/web/static", WEBKIT);
        assert_eq!(facts.role, "text");
        assert!(asked.contains(&"GetRoleName".to_owned()));
    }

    #[test]
    fn a_web_view_keeps_one_identity_and_its_extents_only_move() {
        assert_eq!(web_view_of(":1.7", None, 3), None);
        assert_eq!(web_view_of(WEB_PROCESS, None, 3), Some(3));
        let parent = Some((3, Some(":1.7")));
        assert_eq!(web_view_of(WEB_PROCESS, parent, 9), Some(3));
        assert_eq!(web_view_of(":1.7", parent, 9), Some(3));
        // Whatever a page embeds from elsewhere is not WebKit's.
        assert_eq!(web_view_of(":1.8", parent, 9), None);
        assert_eq!(web_view_of(":1.7", Some((3, None)), 9), None);

        assert_eq!(
            translation((5, 45, 80, 60), (105, 145, 80, 60)),
            Some((100, 100))
        );
        // A scaled or empty answer proves nothing about the rest of the view.
        assert_eq!(translation((5, 45, 80, 60), (105, 145, 160, 120)), None);
        assert_eq!(translation((0, 0, 0, 0), (0, 0, 0, 0)), None);
        assert_eq!(translation((-1, 0, 1, 1), (i32::MAX, 0, 1, 1)), None);

        let shifts = HashMap::from([(3, (100, 100))]);
        let shift = |role, view, wanted| window_shift(role, view, wanted, &shifts);
        let (screen, window) = (CoordType::Screen, CoordType::Window);
        assert_eq!(shift("button", Some(3), screen), Some((100, 100)));
        assert_eq!(shift("button", Some(3), window), None);
        assert_eq!(shift("scroll bar", Some(3), screen), None);
        assert_eq!(shift("button", Some(4), screen), None);
        assert_eq!(shift("button", None, screen), None);
    }
}

/// Whether the entries of a menubar menu that is not marked open are on
/// screen after all.
///
/// LibreOffice VCL never sets EXPANDED on an open menubar menu; its items are
/// simply SHOWING. gail (GTK2, e.g. GIMP 2.10) never sets EXPANDED either and
/// never marks a menu entry SHOWING, open or not (its entries are VISIBLE
/// only, closed or open, and the leading tearoff item carries no state at
/// all); what it does publish is FOCUSED on the menubar menu that is popped
/// up, which the caller checks first. With the focus elsewhere (the caller's
/// window is not active) the open menu is a mapped override-redirect window of
/// this pid, and its entries' screen extents lie inside it.
async fn menu_entries_on_screen(
    conn: &AccessibilityConnection,
    pid: u32,
    entries: &[RawObjectRef],
    pid_popups: &mut Option<Vec<crate::input::PopupWindow>>,
) -> bool {
    let mut leading: Vec<AccessibleProxy<'_>> = Vec::new();
    for entry in entries.iter().take(MENU_PEEK_CHILDREN) {
        if let Some(Ok(entry)) = call(accessible_for(conn, entry)).await {
            if let Some(Ok(state)) = call(entry.get_state()).await {
                if is_showing_state(&state) {
                    return true;
                }
            }
            leading.push(entry);
        }
    }
    if pid_popups.is_none() {
        let popups = tokio::task::spawn_blocking(crate::input::mapped_popup_windows)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|popup| popup.pid.is_none_or(|popup_pid| popup_pid == pid))
            .collect::<Vec<_>>();
        *pid_popups = Some(popups);
    }
    let Some(popups) = pid_popups.as_ref().filter(|popups| !popups.is_empty()) else {
        return false;
    };
    for entry in &leading {
        let Some((ex, ey, ew, eh)) = extents_in(entry, CoordType::Screen).await else {
            continue;
        };
        if ew <= 0 || eh <= 0 || ex < -100_000 || ey < -100_000 {
            continue;
        }
        let (cx, cy) = (ex + ew / 2, ey + eh / 2);
        if popups.iter().any(|popup| {
            cx >= popup.x
                && cy >= popup.y
                && cx < popup.x + popup.width as i32
                && cy < popup.y + popup.height as i32
        }) {
            return true;
        }
    }
    false
}

/// `collect_visited` with caller-supplied caps.
/// - `max_elements = None` keeps the historical 5 000-node budget.
/// - `max_depth = None` keeps depth uncapped (the historical behaviour);
///   `Some(d)` skips enqueueing children whose depth would exceed `d`.
///
/// These caps protect against Electron / large web apps that produce
/// 10k+ element trees and blow context windows.
async fn collect_visited_bounded<'a>(
    conn: &'a AccessibilityConnection,
    pid: u32,
    xid: u64,
    max_elements: Option<usize>,
    max_depth: Option<usize>,
) -> Result<Option<Collected<'a>>> {
    collect_visited_bounded_opts(conn, pid, xid, max_elements, max_depth, false, None).await
}

/// [`collect_visited_bounded`] with `walk_closed_menus`: a targeted walk
/// (invoke_menu resolving a path segment by segment) descends into menus
/// the snapshot walk keeps collapsed, since a toolkit that never marks its
/// entries SHOWING (gail) cannot show the walk that a `doAction` opened one.
///
/// With a `query`, `max_elements` counts the rendered rows that match it
/// instead of indexed nodes, so a match past a long run of other rows is
/// still reached within the deadline (#6270).
async fn collect_visited_bounded_opts<'a>(
    conn: &'a AccessibilityConnection,
    pid: u32,
    xid: u64,
    max_elements: Option<usize>,
    max_depth: Option<usize>,
    walk_closed_menus: bool,
    query: Option<&str>,
) -> Result<Option<Collected<'a>>> {
    if still_unresponsive(pid) {
        return Ok(Some(unresponsive_collected()));
    }
    let ResolvedApp {
        app,
        children: probed,
        scoped_frame: registered_frame,
    } = match resolve_app_for_pid(conn, pid, xid).await? {
        Some(a) => a,
        None => {
            if deadline_passed() {
                // The registry / application did not answer inside the caller's
                // budget. Distinguish that from "no such application" so the
                // caller can report a timeout instead of an absent tree.
                return Err(anyhow!("app_lookup_timeout"));
            }
            return Ok(None);
        }
    };
    let zconn = conn.connection();
    // Mapped popups of this pid, read once and only when a menubar menu's
    // open state cannot be told from AT-SPI states alone (gail, focus elsewhere).
    let mut pid_popups: Option<Vec<crate::input::PopupWindow>> = None;

    // Seed the stack with the app's windows; push children reversed so
    // siblings pop left-to-right and each subtree completes before the next
    // sibling (pre-order).
    let seeds = match probed {
        Some(seeds) => Some(seeds),
        None => application_frames(&app).await,
    };
    let Some(seeds) = seeds else {
        // The application registered with AT-SPI but never answered
        // `GetChildren`: LibreOffice with its bridge half-initialised, or a
        // modal-grabbed app. Report it as unresponsive rather than as an
        // application without windows — the caller can retry later.
        dlog!("application for pid {pid} did not answer GetChildren");
        let bus = app.inner().destination().to_string();
        let path = app.inner().path().to_string();
        mark_unresponsive_until(pid, async move {
            if let Ok(conn) = shared_connection().await {
                let _ = tokio::time::timeout(
                    OP_TIMEOUT,
                    conn.connection().call_method(
                        Some(bus.as_str()),
                        path.as_str(),
                        Some("org.a11y.atspi.Accessible"),
                        "GetState",
                        &(),
                    ),
                )
                .await;
            }
        });
        return Ok(Some(unresponsive_collected()));
    };

    // Resolve which seed is the caller's window before walking, from the same
    // child list the walk is about to seed from. Re-reading `get_children()`
    // later could observe a different window set, and an ordinal resolved
    // against one list but applied to another names the wrong window.
    let scoped_frame = if registered_frame.is_some() || xid == 0 {
        registered_frame
    } else {
        resolve_window_frame(conn, pid, xid, &seeds).await
    };
    if scoped_frame.is_none() && crate::wayland::kwin_capture::listed(xid) {
        return Ok(Some(Collected {
            visited: Vec::new(),
            scoped_frame: None,
            truncation: None,
            web_content_pending: false,
        }));
    }
    // Wake the application once, then settle each window once. A concurrent
    // walk of the same pid or window waits for these, within half its own
    // budget, instead of walking a tree that is still empty.
    let app_ref = RawObjectRef {
        name: app.inner().destination().to_string(),
        path: app.inner().path().to_string(),
    };
    let mut woken = wake_once(pid, &app_ref.name, || {
        let (zconn, app_ref) = (zconn.clone(), app_ref.clone());
        async move {
            let _ = tokio::time::timeout(
                CALL_TIMEOUT,
                zconn.call_method(
                    Some(app_ref.name.as_str()),
                    app_ref.path.as_str(),
                    Some("org.a11y.atspi.Accessible"),
                    "GetAttributes",
                    &(),
                ),
            )
            .await;
        }
    });
    let root = scoped_frame.map(|i| &seeds[i]).unwrap_or(&app_ref);
    let settled = once_per(pid, root);
    // A walk that gave up waiting on the wake skips the settle: it would
    // poll a tree that is not on yet.
    let web_content_pending = if within_half_budget(woken.wait_for(|done| *done))
        .await
        .is_some()
    {
        match within_half_budget(settled.done.get_or_try_init(|| {
            let started = *settled.started.get_or_init(tokio::time::Instant::now);
            settle_woken_chromium_tree(conn, &app, root, started)
        }))
        .await
        {
            Some(Ok(_)) => false,
            Some(Err(SettlePending::Chromium)) => true,
            Some(Err(SettlePending::ToolkitUnknown)) | None => {
                crate::chromium::is_chromium_process(pid, None)
            }
        }
    } else {
        crate::chromium::is_chromium_process(pid, None)
    };

    // Walk the caller's window FIRST when it was resolved: under a short
    // budget an application-wide pre-order (main window, then dialogs) could
    // exhaust the budget before ever reaching the dialog the caller asked
    // about. Ordinals stay the application's own, so `render` still scopes
    // by the same identity; only the visiting order (and thus the index
    // space of this snapshot) changes.
    let mut keys = 0u64..;
    let mut ordered: Vec<Unvisited> = seeds
        .iter()
        .cloned()
        .zip(&mut keys)
        .enumerate()
        .map(|(ordinal, (oref, key))| Unvisited {
            key,
            web_view: web_view_of(&oref.name, None, key),
            oref,
            depth: 0,
            logical_depth: 0,
            in_web_doc: false,
            under_menubar: false,
            frame_ordinal: ordinal,
        })
        .collect();
    if let Some(scope) = scoped_frame {
        if let Some(position) = ordered.iter().position(|node| node.frame_ordinal == scope) {
            let scoped = ordered.remove(position);
            ordered.insert(0, scoped);
        }
    }
    let mut stack: Vec<Unvisited> = ordered.into_iter().rev().collect();

    let mut visited: Vec<Visited<'a>> = Vec::new();
    // For a query walk: each visited node's parent and how many indexed
    // nodes precede it, so it can be rendered as `render` will.
    let mut parent_chain = ParentChain::default();
    let mut walk_parents: Vec<Option<usize>> = Vec::new();
    let mut indexed_so_far = 0usize;
    let mut identity_owners = std::collections::HashMap::new();
    // Guard against pathological/looping trees. Defaults to 5 000 (the
    // historical hard-coded budget); callers can override via max_elements.
    let mut budget = RowBudget::new(max_elements.unwrap_or(5000), query);
    // Time budget alongside the node budget: when an app is unresponsive to
    // AT-SPI (most commonly because it holds a modal grab and isn't servicing
    // D-Bus), every per-node `call()` burns the full CALL_TIMEOUT before being
    // skipped, so the walk would otherwise grind for minutes. Callers that lack
    // their own OP_TIMEOUT (snapshot bounds, insert_text) relied on this
    // never happening — bound it here so the walk returns partial within
    // OP_TIMEOUT for every caller, instead of hanging get_window_state/type_text
    // on modal dialogs (#1936).
    // The caller's operation deadline (when one is in scope) wins over the
    // historical OP_TIMEOUT so a 1 s tool budget bounds the whole walk.
    let deadline = {
        let legacy = tokio::time::Instant::now() + OP_TIMEOUT;
        OP_DEADLINE.try_with(|d| (*d).min(legacy)).unwrap_or(legacy)
    };
    // Fast bail for an app that has stopped answering AT-SPI entirely (modal
    // grab): if several consecutive nodes each burn the full CALL_TIMEOUT, the
    // app is unresponsive and the remaining ~OP_TIMEOUT of walking would all
    // time out too. Give up after a few so type_text falls back to XTEST in a
    // few seconds rather than ~25s.
    let mut consecutive_timeouts = 0u32;
    let mut truncation: Option<&'static str> = None;
    // Containers left unexpanded because their child count exceeded the cap:
    // (child count, position in `visited` of the container).
    let mut huge_containers: Vec<(usize, usize)> = Vec::new();
    let child_cap = max_elements
        .map(|cap| cap.max(CHILD_ENUMERATION_CAP))
        .unwrap_or(CHILD_ENUMERATION_CAP);
    let plan = |node: &Unvisited| ReadPlan {
        web_process: node.web_view.is_some(),
        child_cap,
    };

    // The nodes at the top of the stack are the ones the walk visits next, so
    // their reads overlap with the current one's. Only the reads do: nodes are
    // still visited, indexed and charged one at a time, in pre-order.
    let mut ahead = ReadAhead::new();

    while let Some(next) = stack.pop() {
        if budget.exhausted() {
            dlog!("node budget exhausted; truncating walk");
            truncation = Some("node_budget");
            stack.push(next);
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            dlog!("collect_visited time budget exhausted; returning partial walk");
            truncation = Some("timeout");
            stack.push(next);
            break;
        }

        let object_identity = ahead
            .alongside(identity_ref(conn, &next.oref, &mut identity_owners))
            .await;
        let frame_identity = ahead
            .alongside(identity_ref(
                conn,
                &seeds[next.frame_ordinal],
                &mut identity_owners,
            ))
            .await;
        ahead.start(
            next.key,
            read_node(
                conn,
                next.oref.clone(),
                object_identity.clone(),
                next.depth,
                plan(&next),
            ),
        );
        for upcoming in stack.iter().rev().take(ahead.lookahead()) {
            if !ahead.has_room() {
                break;
            }
            // An owner that still has to be looked up waits for its turn.
            if let Some(identity) = known_identity(&upcoming.oref, &identity_owners) {
                ahead.start(
                    upcoming.key,
                    read_node(
                        conn,
                        upcoming.oref.clone(),
                        identity,
                        upcoming.depth,
                        plan(upcoming),
                    ),
                );
            }
        }
        let NodeFacts {
            acc,
            ifaces,
            role,
            mut name,
            state,
            children,
            child_count,
            actions,
            value,
            document_uri,
            description,
        } = match ahead.take(next.key).await {
            Some(NodeRead::Facts(facts)) => {
                consecutive_timeouts = 0;
                *facts
            }
            Some(NodeRead::Tooltip) => {
                consecutive_timeouts = 0;
                dlog!("skipping tooltip toplevel {}", next.oref.path);
                continue;
            }
            // A completed-but-errored call is node-specific; keep walking.
            Some(NodeRead::Unreadable) | None => continue,
            // A timeout means the app didn't answer in CALL_TIMEOUT. A run of
            // these means the whole app is wedged — bail so callers fall back.
            Some(NodeRead::TimedOut) => {
                if tokio::time::Instant::now() >= deadline {
                    truncation = Some("timeout");
                    stack.push(next);
                    break;
                }
                consecutive_timeouts += 1;
                if consecutive_timeouts >= 3 {
                    dlog!(
                        "{} consecutive AT-SPI timeouts; app unresponsive, bailing walk",
                        consecutive_timeouts
                    );
                    truncation = Some("app_unresponsive");
                    stack.push(next);
                    break;
                }
                continue;
            }
        };
        let Unvisited {
            oref,
            depth,
            logical_depth,
            in_web_doc: inherited_web_doc,
            web_view,
            under_menubar,
            frame_ordinal,
            ..
        } = next;
        if child_count > child_cap {
            huge_containers.push((child_count, visited.len()));
        }
        // WebKitGTK publishes its embedded page on a distinct WebProcess
        // D-Bus peer and can expose blank role names for the entire subtree.
        // The peer identity is therefore the reliable document boundary when
        // role-based AT-SPI discovery cannot identify one.
        let in_web_doc = inherited_web_doc || web_view.is_some();
        let has_editable = ifaces.contains(Interface::EditableText);
        let has_value = ifaces.contains(Interface::Value);
        let has_component = ifaces.contains(Interface::Component);
        let has_text = ifaces.contains(Interface::Text);
        let role_lower = role.to_ascii_lowercase();
        let state = state.as_ref();
        let focused = state.is_some_and(|state| state.contains(State::Focused));
        let state_flags = state.map(atspi_state_flags);
        let control_states = crate::atspi_state::resolve_control_states(&role_lower, state_flags);
        let checked = control_states.checked;
        let expanded = control_states.expanded;
        let selected = control_states.selected;
        let enabled = state.map(is_enabled_state);
        let selectable = state_flags.is_some_and(|flags| flags.selectable);
        let editable_state = state.is_some_and(|state| state.contains(State::Editable));
        let (showing, offscreen) =
            state.map_or((true, false), |state| listing_state(&role_lower, state));
        // Menu descent reads raw `State::Expanded` even if a toolkit omits
        // `State::Expandable`, while the exported `expanded` field requires it.
        let menu_expanded = state_flags.is_some_and(|flags| flags.expanded);

        // Children inherit web-document context, plus this node's own role.
        let child_in_web_doc = in_web_doc || is_document_role(&role);

        let indexable = showing
            && is_indexable_capabilities(
                &role,
                !actions.is_empty(),
                has_editable,
                has_value,
                selectable,
                editable_state,
                has_component,
                enabled,
            );

        name = terminal_display_name(
            is_terminal_role(&role_lower),
            indexable,
            name,
            value.as_deref(),
        );

        // Enqueue children (fetched above) before moving `acc` into `visited`.
        // Honor max_depth: skip enqueueing descendants whose logical depth
        // would exceed the cap. An anonymous wrapper spends none.
        let (descend, child_logical_depth) = descend_into_children(
            max_depth,
            logical_depth,
            is_anonymous_wrapper(
                &role_lower,
                &name,
                &description,
                value.as_deref(),
                !actions.is_empty() || has_editable,
                indexable,
            ),
        );
        // A menu that is not open (a menubar entry that is not expanded, or
        // any menu that is not showing) keeps its child count and is not
        // walked: its items are hidden, never indexed, and cost a round-trip
        // each. Open menus (expanded / showing popup contents) still descend.
        let mut closed_menu = !walk_closed_menus
            && role_lower == "menu"
            && (!showing || (under_menubar && !menu_expanded));
        if closed_menu && showing && under_menubar {
            // An open menu can also be one that is FOCUSED itself, or whose
            // entries are on screen: a few extra reads per menubar menu.
            closed_menu = !focused
                && !match &children {
                    Some(Ok(children)) => {
                        ahead
                            .alongside(menu_entries_on_screen(conn, pid, children, &mut pid_popups))
                            .await
                    }
                    _ => false,
                };
        }
        let mut collapsed_children = None;
        if descend && closed_menu {
            if let Some(Ok(children)) = &children {
                collapsed_children = Some(children.len());
            }
        }
        if descend && !closed_menu {
            match children {
                Some(Ok(children)) => {
                    let under_menubar = role_lower == "menu bar";
                    for (child, key) in children.into_iter().rev().zip(&mut keys) {
                        stack.push(Unvisited {
                            key,
                            web_view: web_view_of(
                                &child.name,
                                web_view.map(|view| {
                                    (view, object_identity.as_ref().map(|id| id.name.as_str()))
                                }),
                                key,
                            ),
                            oref: child,
                            depth: depth + 1,
                            logical_depth: child_logical_depth,
                            in_web_doc: child_in_web_doc,
                            under_menubar,
                            frame_ordinal,
                        });
                    }
                }
                Some(Err(error)) => dlog!("  get_children failed: {error:#}"),
                None => dlog!("  get_children timed out"),
            }
        }

        // Only nodes the caller can act on count against `max_elements`, so
        // a budget of N returns N elements rather than N visited containers.
        // A query read counts the rows of this window that match it instead,
        // once the node is in `visited` (below).
        visited.push(Visited {
            depth,
            role,
            name,
            description,
            value,
            document_uri,
            checked,
            expanded,
            enabled,
            selected,
            selectable,
            editable_state,
            showing,
            offscreen,
            collapsed_children,
            actions,
            has_editable,
            has_value,
            has_text,
            has_component,
            focused,
            focused_state: state.map(|state| state.contains(State::Focused)),
            in_web_doc,
            web_view,
            frame_ordinal,
            object_ref: ObjectRef {
                bus: oref.name.clone(),
                path: oref.path.clone(),
            },
            identity: object_identity
                .zip(frame_identity)
                .map(|(object, frame)| AtspiIdentity {
                    bus_name: object.name,
                    path: object.path,
                    frame_bus_name: frame.name,
                    frame_path: frame.path,
                }),
            acc,
        });
        let pos = visited.len() - 1;
        let parent = parent_chain.next(pos, depth, frame_ordinal);
        if budget.counts_matches() {
            walk_parents.push(parent);
            let v = &visited[pos];
            let row = if indexable {
                Some(indexed_row(&visited, &walk_parents, pos, indexed_so_far, false).line)
            } else if v.showing && !v.name.is_empty() {
                Some(display_row(&v.role, &v.name))
            } else {
                None
            };
            if let Some(row) =
                row.filter(|_| scoped_frame.is_none_or(|frame| frame == frame_ordinal))
            {
                budget.observe_row(&row);
            }
        }
        if indexable {
            budget.charge();
            indexed_so_far += 1;
        }
    }

    // Some Chromium windows publish the page in the ordinary tree but
    // not via Collection.GetMatches. A short walk would spend half its
    // budget polling again on every call. Seeing a child of the document
    // is direct evidence of publication. A different frame cannot settle
    // this one, and a cut-short probe alone still leaves the cell empty.
    if !settled.done.initialized()
        && visited
            .iter()
            .any(|v| v.in_web_doc && scoped_frame.is_none_or(|frame| v.frame_ordinal == frame))
    {
        let _ = settled.done.set(());
    }
    if truncation.is_none() && !huge_containers.is_empty() {
        for (count, at) in &huge_containers {
            dlog!(
                "container {:?} at node {at} has {count} children; not expanded",
                visited.get(*at).map(|v| v.role.as_str()).unwrap_or("?")
            );
        }
        truncation = Some("huge_container");
    }
    let truncation = truncation.map(|reason| Truncation {
        reason,
        visited: visited.len(),
        pending: stack.len(),
    });
    dlog!(
        "walked pid {pid}: {} node(s), truncation={:?}",
        visited.len(),
        truncation
    );
    Ok(Some(Collected {
        visited,
        scoped_frame,
        truncation,
        web_content_pending,
    }))
}

/// Roles whose Description / LABELLED_BY are worth a round-trip even when
/// the node exposes no Action / Value / EditableText interface.
fn is_control_role(role_lower: &str) -> bool {
    matches!(
        role_lower,
        "button"
            | "push button"
            | "toggle button"
            | "combo box"
            | "spin button"
            | "slider"
            | "check box"
            | "radio button"
            | "entry"
            | "text"
            | "password text"
    )
}

/// Value controls the model tells apart by their label; when nothing names
/// one, the tree says so instead of repeating the value as its name.
fn is_value_control_role(role_lower: &str) -> bool {
    matches!(
        role_lower,
        "spin button" | "slider" | "scroll bar" | "progress bar" | "combo box" | "entry" | "text"
    )
}

/// The name of the first `LABELLED_BY` target of `acc`, when it has one.
async fn labelled_by_name(
    conn: &AccessibilityConnection,
    acc: &AccessibleProxy<'_>,
) -> Option<String> {
    let relations = call(acc.get_relation_set()).await?.ok()?;
    for (kind, targets) in relations {
        if kind != atspi::RelationType::LabelledBy {
            continue;
        }
        for target in targets {
            let Some(raw) = RawObjectRef::from_atspi(&target) else {
                continue;
            };
            let Some(Ok(label)) = call(accessible_for(conn, &raw)).await else {
                continue;
            };
            if let Some(Ok(text)) = call(label.name()).await {
                let text = text.trim();
                if !text.is_empty() {
                    return Some(text.to_owned());
                }
            }
        }
    }
    None
}

/// Prefix of the description note an unnamed value control carries; the
/// element builder turns it into `unlabelled: true`.
pub const UNLABELLED_NOTE_PREFIX: &str = "unlabelled";

fn ordinal_word(n: usize) -> String {
    let suffix = match (n % 10, n % 100) {
        (1, 11) | (2, 12) | (3, 13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

/// The real AT-SPI parent of every visited node (its position in `visited`),
/// from the pre-order depth sequence: a node at depth `d` ends every open
/// subtree at depth >= `d`. Ancestry never spans two top-levels.
fn true_parents(visited: &[Visited<'_>]) -> Vec<Option<usize>> {
    let mut chain = ParentChain::default();
    visited
        .iter()
        .enumerate()
        .map(|(pos, v)| chain.next(pos, v.depth, v.frame_ordinal))
        .collect()
}

/// For an unnamed value control at `pos`: the nearest preceding sibling
/// label in the same container (a GTK grid row "Hue:" [spin]) — scanning
/// stops at another control of the same role, so the second row never
/// borrows the first row's label.
fn preceding_sibling_label(
    visited: &[Visited<'_>],
    parents: &[Option<usize>],
    pos: usize,
) -> Option<String> {
    let parent = parents[pos]?;
    let role = visited[pos].role.to_ascii_lowercase();
    for q in (0..pos).rev() {
        if visited[q].depth < visited[pos].depth {
            break;
        }
        if parents[q] != Some(parent) {
            continue;
        }
        let q_role = visited[q].role.to_ascii_lowercase();
        if q_role == role {
            return None;
        }
        if q_role == "label" && !visited[q].name.trim().is_empty() {
            return Some(visited[q].name.trim().to_owned());
        }
    }
    None
}

/// "3rd of 4 spin buttons in this window": the control's place among the
/// showing same-role controls of its top-level, in walk (= visual) order —
/// what a screenshot shows, so the model can map the rows it sees.
///
/// `with_total: false` gives the ordinal alone ("3rd"), for a walk that has
/// not yet seen the later siblings.
fn sibling_ordinal(
    visited: &[Visited<'_>],
    _parents: &[Option<usize>],
    pos: usize,
    with_total: bool,
) -> String {
    let role = visited[pos].role.to_ascii_lowercase();
    let same_role = |q: usize| {
        visited[q].frame_ordinal == visited[pos].frame_ordinal
            && visited[q].showing
            && visited[q].role.eq_ignore_ascii_case(&role)
    };
    let total = (0..visited.len()).filter(|q| same_role(*q)).count();
    let nth = (0..=pos).filter(|q| same_role(*q)).count();
    if !with_total {
        return ordinal_word(nth);
    }
    let plural = if total == 1 {
        role.clone()
    } else {
        format!("{role}s")
    };
    format!("{} of {total} {plural} in this window", ordinal_word(nth))
}

/// Preserve application-wide indices when scoping the emitted DFS rows.
/// `only_frame` restricts what is *emitted* to one application top-level while
/// leaving the index space application-wide. Element indices are the contract
/// between a snapshot and every actuator that later takes one
/// (`perform_action`, `focus_element`, `set_value`, …), and those resolve an
/// index against the whole application. Renumbering per window would make a
/// window-scoped snapshot's indices name different elements at actuation time.
/// One walk rendered three ways: the text of the tree, the indexed nodes, and
/// the display-only rows the tree shows without an index.
struct Rendered {
    /// Render only after the caller has selected the walk and applied its query.
    rows: Vec<(usize, RowText)>,
    nodes: Vec<AtspiNode>,
    observations: Vec<cua_driver_contract::WindowObservation>,
}

fn render(visited: &[Visited<'_>], only_frame: Option<usize>) -> Rendered {
    let mut rows: Vec<(usize, RowText)> = Vec::new();
    let mut nodes = Vec::new();
    let mut observations = Vec::new();
    let mut idx = 0usize;
    // The real AT-SPI parent of every node, so `parent_element_index` is the
    // nearest *indexed ancestor* — never a preceding cousin at a lower depth
    // (which parented GIMP's spin buttons to a push button).
    let parents = true_parents(visited);
    let mut index_of: Vec<Option<usize>> = vec![None; visited.len()];

    for (pos, v) in visited.iter().enumerate() {
        let emit = only_frame.is_none_or(|frame| frame == v.frame_ordinal);
        // Carry the nearest indexed ancestor through unindexed containers.
        let parent_element_index = parents[pos].and_then(|parent| index_of[parent]);
        let indexed = is_indexable(v);
        index_of[pos] = if indexed {
            Some(idx)
        } else {
            parent_element_index
        };
        if indexed {
            if !emit {
                // Consume the index without emitting: indices stay aligned with
                // the application-wide walk the actuators perform.
                idx += 1;
                continue;
            }
            let IndexedRow {
                line,
                name,
                unlabelled_note,
            } = indexed_row(visited, &parents, pos, idx, true);
            rows.push((v.depth, line));
            let mut description_parts: Vec<String> = Vec::new();
            if !v.description.is_empty() {
                description_parts.push(v.description.clone());
            }
            if let Some(n) = v.collapsed_children {
                description_parts.push(format!(
                    "closed menu with {n} items; not expanded: click it to open"
                ));
            }
            if let Some(note) = unlabelled_note {
                description_parts.push(note);
            }
            if v.offscreen {
                description_parts.push(OFFSCREEN_NOTE.to_owned());
            }
            nodes.push(AtspiNode {
                element_index: Some(idx),
                role: v.role.clone(),
                name: if name.trim().is_empty() {
                    None
                } else {
                    Some(name)
                },
                value: v.value.clone().filter(|s| !s.is_empty()),
                checked: v.checked,
                expanded: v.expanded,
                enabled: v.enabled,
                selected: v.selected,
                focused: v.focused_state,
                description: (!description_parts.is_empty()).then(|| description_parts.join("; ")),
                document_uri: v.document_uri.clone(),
                actions: v.actions.clone(),
                element_key: idx as u64,
                identity: v.identity.clone(),
                depth: v.depth,
                parent_element_index,
                in_web_content: v.in_web_doc,
                object_ref: Some(v.object_ref.clone()),
            });
            idx += 1;
        } else if emit && !v.name.is_empty() && v.showing {
            let line = display_row(&v.role, &v.name);
            rows.push((v.depth, line));
            observations.extend(
                Node {
                    role: &v.role,
                    depth: v.depth,
                    label: Some(&v.name),
                    value: v.value.as_deref(),
                    description: Some(&v.description),
                    parent: parent_element_index,
                    in_web_content: v.in_web_doc,
                    ..Default::default()
                }
                .observation(),
            );
        }
    }

    Rendered {
        rows,
        nodes,
        observations,
    }
}

fn display_row(role: &str, name: &str) -> RowText {
    Node {
        role,
        name: Some(name),
        ..Default::default()
    }
    .text(cua_driver_contract::Platform::Linux)
}

/// An indexed row as [`render`] prints it, without its indent.
struct IndexedRow {
    line: RowText,
    /// The name the row shows (borrowed from a label when it has none).
    name: String,
    unlabelled_note: Option<String>,
}

/// The row of the indexed node at `pos`, numbered `idx`. `parents` covers
/// `visited` (see [`true_parents`]). [`render`] prints it with `complete`,
/// and a query walk counts it without: the walk has not yet seen the later
/// siblings, so an unlabelled control's row stops after its ordinal ("3rd")
/// rather than guess the "of M" total. The walk then never charges a row the response
/// does not match; a row it misses is cut by the capped query filter
/// ([`super::AtspiTreeResult`]).
fn indexed_row(
    visited: &[Visited<'_>],
    parents: &[Option<usize>],
    pos: usize,
    idx: usize,
    complete: bool,
) -> IndexedRow {
    let v = &visited[pos];
    let role_lower = v.role.to_ascii_lowercase();
    // An unnamed value control: name it from the sibling label of its row
    // when there is one; otherwise say it is unlabelled and where it sits
    // among its same-role siblings, and never repeat its value as its name.
    let mut name = v.name.clone();
    let mut unlabelled_note = None;
    if name.trim().is_empty() && is_value_control_role(&role_lower) {
        if !v.description.trim().is_empty() {
            // GIMP's spin scales draw their label inside the widget and
            // publish it as the description.
            name = v.description.trim().to_owned();
        } else if let Some(label) = preceding_sibling_label(visited, parents, pos) {
            name = label;
        } else {
            unlabelled_note = Some(format!(
                "{UNLABELLED_NOTE_PREFIX} {}; {}",
                role_lower,
                sibling_ordinal(visited, parents, pos, complete)
            ));
        }
    }
    let menu = v.collapsed_children;
    let notes = menu.map(|items| RowNote::ClosedMenu { items });
    let unlabelled = unlabelled_note.as_deref();
    let unlabelled = unlabelled.map(|note| RowNote::Unlabelled {
        note,
        whole: complete,
    });
    let notes: Vec<_> = notes.into_iter().chain(unlabelled).collect();
    let line = Node {
        index: Some(idx),
        role: &v.role,
        name: Some(&name),
        description: Some(&v.description),
        value: v.value.as_deref(),
        checked: v.checked,
        expanded: v.expanded,
        enabled: v.enabled,
        actions: &v.actions,
        notes: &notes,
        ..Default::default()
    }
    .text(cua_driver_contract::Platform::Linux);
    IndexedRow {
        line,
        name,
        unlabelled_note,
    }
}

/// A generic container AT-SPI reports with nothing of its own: no name,
/// description, value, text entry or action, and no index. Chromium and
/// Electron expose every nested `<div>` as a `section`, and GTK nests
/// `panel`/`filler` boxes, so counting each one against `max_depth` spent the
/// depth budget before the walk reached the panes and toolbars inside
/// (#6270). Such a node spends no `max_depth`; its row and indent are
/// unchanged. The macOS walker collapses unnamed `AXGroup`/`AXScrollArea` the
/// same way.
fn is_anonymous_wrapper(
    role_lower: &str,
    name: &str,
    description: &str,
    value: Option<&str>,
    actionable: bool,
    indexable: bool,
) -> bool {
    anonymous_wrapper(
        matches!(
            role_lower,
            "panel" | "section" | "filler" | "grouping" | "scroll pane"
        ),
        [Some(name), Some(description), value],
        || actionable || indexable,
    )
}

/// Whether the walk descends into a node's children under `max_depth`, and
/// the logical depth they get: an anonymous wrapper passes its own on.
fn descend_into_children(
    max_depth: Option<usize>,
    logical_depth: usize,
    anonymous_wrapper: bool,
) -> (bool, usize) {
    let child = child_depths(0, logical_depth, anonymous_wrapper).1;
    (max_depth.is_none_or(|max| child <= max), child)
}

/// GTK, Qt, VCL and the browser bridges publish `Showing` for a widget that
/// is mapped on screen; a hidden widget keeps `Visible` at most. A state set
/// that carries neither is a hidden widget, not an old bridge.
fn is_showing_state(state: &StateSet) -> bool {
    state.contains(State::Showing)
}

/// Menu entries are the exception to the `Showing` gate: gail (GTK2, e.g.
/// GIMP 2.10) never publishes `Showing` on a menu item, open menu or not,
/// and an item in a closed menu is still reachable through its AT-SPI
/// `click` action (that is how a background click opens a GIMP dialog). A
/// `Visible` menu entry therefore stays indexed; a foreground click on one
/// that is not actually on screen takes the action route instead of the
/// pointer (see the click tool), so listing it is safe.
fn is_menu_entry_role(role_lower: &str) -> bool {
    matches!(
        role_lower,
        "menu" | "menu item" | "check menu item" | "radio menu item" | "tear off menu item"
    )
}

fn counts_as_showing(role_lower: &str, state: &StateSet) -> bool {
    is_showing_state(state) || (is_menu_entry_role(role_lower) && state.contains(State::Visible))
}

/// `(listed, offscreen)` for a node with a known state set. A hidden widget
/// (neither showing nor `Visible`) is left out of the tree and the index. A
/// `Visible` widget that is not showing stays listed — an element action can
/// still reach a control scrolled out of view, as on every other platform —
/// and is marked off-screen.
fn listing_state(role_lower: &str, state: &StateSet) -> (bool, bool) {
    if counts_as_showing(role_lower, state) {
        (true, false)
    } else if state.contains(State::Visible) {
        (true, true)
    } else {
        (false, false)
    }
}

/// Description note for an indexed element that is not on screen.
const OFFSCREEN_NOTE: &str =
    "off-screen: scroll it into view before a pixel action; element actions still reach it";

/// How many leading children of a menubar menu the closed-menu peek reads
/// (gail puts a state-less tearoff item first).
const MENU_PEEK_CHILDREN: usize = 3;

/// Format an AT-SPI numeric value like the historical `str(currentValue)`
/// (e.g. `1.0`), so `value="..."` fields stay byte-compatible.
fn format_value(v: f64) -> String {
    format!("{v:?}")
}

/// Project a native AT-SPI [`StateSet`] into the pure flags consumed by
/// [`crate::atspi_state::resolve_control_states`].
fn atspi_state_flags(state: &StateSet) -> crate::atspi_state::AtspiStateFlags {
    crate::atspi_state::AtspiStateFlags {
        checkable: state.contains(State::Checkable),
        checked: state.contains(State::Checked),
        indeterminate: state.contains(State::Indeterminate),
        expandable: state.contains(State::Expandable),
        expanded: state.contains(State::Expanded),
        selectable: state.contains(State::Selectable),
        selected: state.contains(State::Selected),
    }
}

/// Interpret the positive AT-SPI states that establish user operability.
///
/// GTK3 commonly publishes both `Enabled` and `Sensitive`. GTK4's native
/// exporter derives widget operability from its `disabled` accessibility state
/// and publishes `Sensitive` alone for an enabled widget. Either positive state
/// therefore establishes operability; an empty set still means disabled.
fn is_enabled_state(state: &StateSet) -> bool {
    state.contains(State::Enabled) || state.contains(State::Sensitive)
}

/// Whether a walked node is exposed as an indexed, usable element.
///
/// Historically this was "the node advertises AT-SPI Actions" (buttons, menu
/// items, links). That silently dropped Value-only widgets, editable text, and
/// selectable list rows. GTK list rows expose Component + Selectable state but
/// no Action even though a coordinate click on their bounds is operable. Keep
/// every such control in the shared index space so physical-input fallbacks can
/// address it without inventing pixels in the caller. Some GTK4 buttons expose
/// only Component plus their control role; include those too. AccessKit text
/// inputs (`entry` and `password text`) likewise expose Component plus
/// `State::Editable` without `Interface::EditableText` or `Interface::Action`;
/// include those while keeping read-only text roles, `State::Editable`
/// rich-text descendants (such as `paragraph` and `section`), passive
/// component-backed labels and containers, and nodes whose state set could not
/// be read outside the index.
///
/// A disabled control is indexed and published with `enabled: false`, as on
/// macOS: enablement is state the caller needs to read (a form's Save button),
/// not a reason to hide the row. The token writers refuse it
/// (`os::element::refuse_if_disabled`).
///
/// This predicate is the single source of truth for the element-index space and
/// MUST be applied identically in `render` and in every `action_nodes` filter
/// (`perform_action`, `set_value`, snapshot bounds);
/// any divergence would desync indices between the snapshot and the operations.
fn is_indexable(v: &Visited) -> bool {
    v.showing
        && is_indexable_capabilities(
            &v.role,
            !v.actions.is_empty(),
            v.has_editable,
            v.has_value,
            v.selectable,
            v.editable_state,
            v.has_component,
            v.enabled,
        )
}

#[allow(clippy::too_many_arguments)]
fn is_indexable_capabilities(
    role: &str,
    has_action: bool,
    has_editable: bool,
    has_value: bool,
    has_selectable_state: bool,
    has_editable_state: bool,
    has_component: bool,
    enabled: Option<bool>,
) -> bool {
    let normalized_role = role.trim().to_ascii_lowercase();
    let pixel_addressable_control = has_component
        && (matches!(normalized_role.as_str(), "button" | "push button")
            || (has_editable_state
                && matches!(normalized_role.as_str(), "entry" | "password text")));
    !is_passive_role(&normalized_role)
        && (has_action
            || has_editable
            || has_value
            || has_selectable_state
            || pixel_addressable_control)
        && enabled.is_some()
}

// ── Public (sync) entry points ───────────────────────────────────────────────

/// How long a woken Chromium tree gets to publish its page, counted from the
/// first walk that waited for it. A tab without content (about:blank) never
/// does, and costs this once per window.
const CHROMIUM_TREE_SETTLE: Duration = Duration::from_millis(500);
const CHROMIUM_TREE_POLL: Duration = Duration::from_millis(25);

/// Why a Chromium settle attempt did not finish and should be retried on the
/// next walk.
enum SettlePending {
    /// Confirmed `chromium` toolkit whose web document had no children before
    /// the bounded wait ran out or a probe failed.
    Chromium,
    /// `toolkit_name` did not answer in time.
    ToolkitUnknown,
}

/// Wait, bounded, for a Chromium tree that this walk just turned on to
/// publish the page under `root` (the caller's window, else the application).
///
/// Chromium, and so every Chromium browser and Electron app, keeps its tree
/// off on Linux until a client reads an object's attributes or relations, as
/// Orca does, so no `--force-renderer-accessibility` flag is needed. It then
/// builds the tree asynchronously: for a few tens of milliseconds the web
/// document exists with no children, and a walk started then returns only
/// the window chrome. Every probe shares the settle deadline, so a slow
/// accessibility service costs at most that, never the walk's budget.
///
/// `Err` when the page has had less than [`CHROMIUM_TREE_SETTLE`] since
/// `started` or gave no answer; the caller retries it on its next walk. A page
/// still empty after that (about:blank) is final.
async fn settle_woken_chromium_tree(
    conn: &AccessibilityConnection,
    app: &AccessibleProxy<'_>,
    root: &RawObjectRef,
    started: tokio::time::Instant,
) -> std::result::Result<(), SettlePending> {
    let window = CHROMIUM_TREE_SETTLE.min(remaining_budget() / 2);
    let until = tokio::time::Instant::now() + window;
    OP_DEADLINE
        .scope(until, async {
            match toolkit_of(app).await {
                Some(toolkit) if crate::chromium::is_chromium_toolkit(&toolkit) => {}
                Some(_) => return Ok(()),
                None => return Err(SettlePending::ToolkitUnknown),
            }
            poll_web_document(started, until, || web_document_populated(conn, root)).await
        })
        .await
}

/// Poll `populated` until it holds, `until` passes, or the page has had
/// [`CHROMIUM_TREE_SETTLE`] since `started`. A default 1 s walk cannot wait
/// that long itself, so its next walk ends the settle with one probe.
async fn poll_web_document<F>(
    started: tokio::time::Instant,
    until: tokio::time::Instant,
    mut populated: impl FnMut() -> F,
) -> std::result::Result<(), SettlePending>
where
    F: std::future::Future<Output = Option<bool>>,
{
    let settled_at = started + CHROMIUM_TREE_SETTLE;
    loop {
        match populated().await {
            Some(true) => return Ok(()),
            Some(false) => {}
            None => return Err(SettlePending::Chromium),
        }
        if tokio::time::Instant::now() + CHROMIUM_TREE_POLL >= settled_at.min(until) {
            dlog!("woken Chromium tree published no web content in time; walking it as is");
            return if until < settled_at {
                Err(SettlePending::Chromium)
            } else {
                Ok(())
            };
        }
        tokio::time::sleep(CHROMIUM_TREE_POLL).await;
    }
}

/// Whether any web document under `root` has children, found with one
/// `Collection.GetMatches` instead of a walk. `None` when `root` cannot
/// answer in time.
async fn web_document_populated(
    conn: &AccessibilityConnection,
    root: &RawObjectRef,
) -> Option<bool> {
    let collection = atspi::proxy::collection::CollectionProxy::builder(conn.connection())
        .cache_properties(zbus::proxy::CacheProperties::No)
        .destination(root.name.clone())
        .ok()?
        .path(root.path.clone())
        .ok()?
        .build()
        .await
        .ok()?;
    let rule = atspi::ObjectMatchRule::builder()
        .roles(&[atspi::Role::DocumentWeb], atspi::MatchType::Any)
        .build();
    let documents = call(collection.get_matches(rule, atspi::SortOrder::Canonical, 0, true))
        .await?
        .ok()?;
    for document in documents.iter().filter_map(RawObjectRef::from_atspi) {
        if call(raw_child_count(conn.connection(), &document))
            .await?
            .ok()?
            > 0
        {
            return Some(true);
        }
    }
    Some(false)
}

fn unresponsive_pids() -> &'static Mutex<HashSet<u32>> {
    static PIDS: OnceLock<Mutex<HashSet<u32>>> = OnceLock::new();
    PIDS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn unresponsive_collected<'a>() -> Collected<'a> {
    Collected {
        visited: Vec::new(),
        scoped_frame: None,
        truncation: Some(Truncation {
            reason: "app_unresponsive",
            visited: 0,
            pending: 0,
        }),
        web_content_pending: false,
    }
}

/// Mark `pid` unresponsive until `probe` ends. A probe that ends without a
/// reply also clears the mark, so a walk after an app resumes reads it again
/// instead of reporting a stale `app_unresponsive`.
fn mark_unresponsive_until(
    pid: u32,
    probe: impl std::future::Future<Output = ()> + Send + 'static,
) {
    if !unresponsive_pids().lock().unwrap().insert(pid) {
        return;
    }
    runtime().spawn(async move {
        probe.await;
        unresponsive_pids().lock().unwrap().remove(&pid);
    });
}

fn still_unresponsive(pid: u32) -> bool {
    unresponsive_pids().lock().unwrap().contains(&pid)
}

/// Send `pid`'s accessibility wake once per process, on its own task, and
/// return a flag that turns true once it is answered or timed out. A walk
/// whose budget runs out first leaves the wake in flight for the next walk
/// instead of sending it again.
fn wake_once<F>(pid: u32, bus: &str, wake: impl FnOnce() -> F) -> tokio::sync::watch::Receiver<bool>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    static WAKES: PerProcess<String, tokio::sync::watch::Receiver<bool>> = OnceLock::new();
    per_process(&WAKES, pid, bus.to_owned(), || {
        let (done, woken) = tokio::sync::watch::channel(false);
        let wake = wake();
        tokio::spawn(async move {
            wake.await;
            let _ = done.send(true);
        });
        woken
    })
}

/// A process, told apart from a later one with the same pid.
type ProcessInstance = (u32, Option<u64>);
/// What was done once for a part `K` of a process.
type PerProcess<K, V> = OnceLock<Mutex<HashMap<(ProcessInstance, K), V>>>;

/// More than the windows of one desktop. A long-lived app names a new object
/// for each window it opens.
const PER_PROCESS_LIMIT: usize = 512;

fn per_process<K: Eq + std::hash::Hash, V: Clone>(
    done: &PerProcess<K, V>,
    pid: u32,
    part: K,
    make: impl FnOnce() -> V,
) -> V {
    let instance = |pid| (pid, crate::proc_fs::process_instance_id(pid));
    let key = (instance(pid), part);
    let mut done = done.get_or_init(Default::default).lock().unwrap();
    if !done.contains_key(&key) {
        make_room(&mut done, PER_PROCESS_LIMIT, |(process, _)| {
            instance(process.0) == *process
        });
    }
    done.entry(key).or_insert_with(make).clone()
}

/// Forget the entries that are not `live`, and all of them at `limit`: doing
/// something a second time only costs its wait.
fn make_room<K, V>(entries: &mut HashMap<K, V>, limit: usize, live: impl Fn(&K) -> bool) {
    entries.retain(|key, _| live(key));
    if entries.len() >= limit {
        entries.clear();
    }
}

#[test]
fn once_entries_go_with_their_process_and_never_pass_the_limit() {
    let mut entries = HashMap::from([(1, "exited"), (2, "running")]);
    make_room(&mut entries, 2, |pid| *pid == 2);
    assert_eq!(entries, HashMap::from([(2, "running")]));
    entries.insert(3, "running");
    make_room(&mut entries, 2, |_| true);
    assert!(entries.is_empty());
}

/// The settle of one window or application root of a process, run once.
#[derive(Default)]
struct Settle {
    /// When a walk first waited for the page.
    started: OnceLock<tokio::time::Instant>,
    done: tokio::sync::OnceCell<()>,
}

fn once_per(pid: u32, root: &RawObjectRef) -> std::sync::Arc<Settle> {
    static ONCE: PerProcess<(String, String), std::sync::Arc<Settle>> = OnceLock::new();
    per_process(
        &ONCE,
        pid,
        (root.name.clone(), root.path.clone()),
        Default::default,
    )
}

/// One accessibility snapshot, plus whether it was provably narrowed to the
/// caller's window.
pub struct WalkedTree {
    /// The visited rows, `(depth, row)`, before applying the query.
    pub rows: Vec<(usize, RowText)>,
    pub nodes: Vec<AtspiNode>,
    /// Display-only rows of the walk (shown in the tree without an index).
    pub observations: Vec<cua_driver_contract::WindowObservation>,
    pub bounds: Vec<(usize, i32, i32, u32, u32)>,
    /// True when a non-zero `xid` was resolved to exactly one application
    /// top-level and the snapshot contains only that window's nodes. False
    /// means the snapshot spans every window the application publishes.
    pub window_scoped: bool,
    /// Set when the walk stopped before exhausting the tree.
    pub truncation: Option<Truncation>,
    /// False when the bounds phase ran out of time; some indexed elements
    /// then carry no frame even though they exist.
    pub bounds_complete: bool,
    /// Why frames were deliberately omitted (compositor identity, or niri
    /// client-side decoration margins), when the walk finished but published
    /// no frames.
    pub bounds_suppressed: Option<String>,
    /// True when this walk's Chromium/Electron accessibility wake or initial
    /// `DocumentWeb` settle did not finish within the budget, so the tree may
    /// hold browser chrome only.
    pub web_content_pending: bool,
    /// Wall time of the walk + bounds phases.
    pub elapsed: Duration,
}

/// Walk the AT-SPI tree with caller-supplied node + depth caps.
/// `max_elements = None` keeps the historical 5 000-node default; `max_depth
/// = None` keeps the historical unbounded depth.
pub fn walk_tree_bounded(
    pid: u32,
    xid: u64,
    max_elements: Option<usize>,
    max_depth: Option<usize>,
) -> Result<Option<WalkedTree>> {
    walk_tree_bounded_with_timeout(pid, xid, None, max_elements, max_depth, OP_TIMEOUT)
}

/// With a `query`, `max_elements` counts the rows that match it rather than
/// indexed nodes (see [`collect_visited_bounded_opts`]). The tree itself is
/// not filtered here.
pub(super) fn walk_tree_bounded_with_timeout(
    pid: u32,
    xid: u64,
    query: Option<&str>,
    max_elements: Option<usize>,
    max_depth: Option<usize>,
    timeout: Duration,
) -> Result<Option<WalkedTree>> {
    runtime().block_on(async {
        // Tree traversal and bounds collection form one snapshot. Keep one
        // deadline for both phases so a dead AT-SPI peer cannot outlive the
        // operation timeout while resolving geometry. The deadline is installed
        // as the task-local operation deadline so every per-node call clamps
        // to it and the walk returns *partial* results instead of being
        // dropped wholesale by the outer timeout.
        let walk_started = std::time::Instant::now();
        let deadline = tokio::time::Instant::now() + timeout;
        // Backstop only: the walk observes `deadline` itself and returns its
        // partial result; this guards the few un-wrapped awaits.
        let backstop = deadline + Duration::from_millis(500);
        let walk = OP_DEADLINE.scope(deadline, async {
            let conn = shared_connection().await?;
            collect_visited_bounded_opts(conn, pid, xid, max_elements, max_depth, false, query)
                .await
        });
        let walked = match before_snapshot_deadline(backstop, walk).await {
            Ok(Ok(result)) => result,
            Ok(Err(error)) if error.to_string() == "app_lookup_timeout" => {
                dlog!("walk_tree: application lookup timed out for pid {pid}");
                return Ok(Some(WalkedTree {
                    rows: Vec::new(),
                    nodes: Vec::new(),
                    observations: Vec::new(),
                    bounds: Vec::new(),
                    window_scoped: false,
                    truncation: Some(Truncation {
                        reason: "app_lookup_timeout",
                        visited: 0,
                        pending: 0,
                    }),
                    bounds_complete: false,
                    bounds_suppressed: None,
                    web_content_pending: false,
                    elapsed: walk_started.elapsed(),
                }));
            }
            Ok(Err(error)) => return Err(error),
            Err(_) => {
                dlog!("walk_tree timed out for pid {pid}");
                return Ok(Some(WalkedTree {
                    rows: Vec::new(),
                    nodes: Vec::new(),
                    observations: Vec::new(),
                    bounds: Vec::new(),
                    window_scoped: false,
                    truncation: Some(Truncation {
                        reason: "timeout",
                        visited: 0,
                        pending: 0,
                    }),
                    bounds_complete: false,
                    bounds_suppressed: None,
                    web_content_pending: false,
                    elapsed: walk_started.elapsed(),
                }));
            }
        };
        let Some(Collected {
            visited,
            scoped_frame,
            truncation,
            web_content_pending,
        }) = walked
        else {
            return Ok(None);
        };
        let walk_elapsed = walk_started.elapsed();
        let Rendered {
            rows,
            nodes,
            observations,
        } = render(&visited, scoped_frame);
        let bounds_started = std::time::Instant::now();
        // Bounds resolution shares the deadline, but a walk that consumed the
        // whole budget must still yield *some* frames (element-index clicks
        // resolve against them without a re-walk), so grant the bounds phase a
        // small grace of up to half the budget. The tool documents this.
        let bounds_deadline = deadline
            .max(tokio::time::Instant::now() + (timeout / 2).min(Duration::from_millis(1500)));
        let bounds_backstop = bounds_deadline + Duration::from_millis(500);
        let (bounds, display_bounds, bounds_complete, bounds_suppressed) =
            match before_snapshot_deadline(
                bounds_backstop,
                OP_DEADLINE.scope(
                    bounds_deadline,
                    element_and_display_bounds(&visited, pid, xid, scoped_frame, true),
                ),
            )
            .await
            {
                Ok((bounds, display, complete, suppressed)) => {
                    (bounds, display, complete, suppressed)
                }
                Err(_) => {
                    dlog!("element bounds timed out for pid {pid}");
                    (Vec::new(), Vec::new(), false, None)
                }
            };
        let mut observations = observations;
        for (ordinal, x, y, w, h) in display_bounds {
            if let Some(row) = observations.get_mut(ordinal) {
                row.frame = Some(cua_driver_contract::ElementFrame {
                    x: f64::from(x),
                    y: f64::from(y),
                    w: f64::from(w),
                    h: f64::from(h),
                });
            }
        }
        dlog!(
            "snapshot phases pid {pid}: walk_ms={} bounds_ms={} visited={} bounds={} complete={}",
            walk_elapsed.as_millis(),
            bounds_started.elapsed().as_millis(),
            visited.len(),
            bounds.len(),
            bounds_complete
        );
        // Bounds are keyed by the application-wide element index, so drop the
        // entries for windows this snapshot no longer shows.
        let bounds = if scoped_frame.is_some() {
            let emitted: std::collections::HashSet<usize> =
                nodes.iter().filter_map(|node| node.element_index).collect();
            bounds
                .into_iter()
                .filter(|(index, ..)| emitted.contains(index))
                .collect()
        } else {
            bounds
        };
        Ok(Some(WalkedTree {
            rows,
            nodes,
            observations,
            bounds,
            window_scoped: scoped_frame.is_some(),
            truncation,
            bounds_complete,
            bounds_suppressed,
            web_content_pending,
            elapsed: walk_started.elapsed(),
        }))
    })
}

/// Enumerate top-level windows from the AT-SPI registry — the window-listing
/// fallback for Wayland compositors that DON'T implement
/// `zwlr_foreign_toplevel_management` (GNOME Mutter, KDE KWin). Native Wayland
/// apps have no X11 XID and Mutter/KWin expose no foreign-toplevel list, so
/// `wayland::list_windows` comes back empty there and the whole element flow
/// (get_window_state -> click by element_index) is unreachable — even though the
/// AT-SPI tree itself is keyed by PID and works fine (see `walk_tree_bounded`,
/// whose walk ignores the xid). This bridges that gap: it returns one
/// [`WindowInfo`] per application top-level frame, with a SYNTHETIC but stable
/// `xid`. Downstream `get_window_state` / `click` walk the tree by PID and never
/// dereference the xid against X11, so the synthetic value only needs to be
/// non-zero and to round-trip back from the caller.
pub fn list_windows(filter_pid: Option<u32>) -> Vec<crate::x11::WindowInfo> {
    list_windows_checked(filter_pid).unwrap_or_default()
}

pub fn list_windows_checked(
    filter_pid: Option<u32>,
) -> anyhow::Result<Vec<crate::x11::WindowInfo>> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return std::thread::spawn(move || list_windows_blocking(filter_pid))
            .join()
            .map_err(|_| anyhow!("atspi list_windows worker panicked"))?;
    }
    list_windows_blocking(filter_pid)
}

/// Stacking position (`_NET_CLIENT_LIST_STACKING`, bottom-to-top) for an
/// AT-SPI frame, joined to the X11 toplevels of the same pid by title (the
/// AT-SPI xid is synthetic). `None` when X11 does not know the window.
fn z_index_from_stacking(
    stacking: &[crate::x11::WindowInfo],
    pid: u32,
    title: &str,
) -> Option<usize> {
    let same_pid: Vec<&crate::x11::WindowInfo> =
        stacking.iter().filter(|w| w.pid == Some(pid)).collect();
    same_pid
        .iter()
        .find(|w| w.title == title)
        .copied()
        .or_else(|| (same_pid.len() == 1).then(|| same_pid[0]))
        .and_then(|w| w.z_index)
}

fn list_windows_blocking(filter_pid: Option<u32>) -> anyhow::Result<Vec<crate::x11::WindowInfo>> {
    use crate::x11::WindowInfo;
    // X11 knows the stacking order the AT-SPI registry does not; on an X
    // session the frames get their `z_index` from it so callers can rank
    // an app's dialog above the main window it covers.
    let stacking: Vec<WindowInfo> = if crate::wayland::is_wayland() {
        Vec::new()
    } else {
        crate::x11::list_windows(filter_pid)
    };
    runtime().block_on(async {
        let work = async {
            let conn = shared_connection().await?;
            let zconn = conn.connection();
            let root = match call(conn.root_accessible_on_registry()).await {
                Some(Ok(r)) => r,
                Some(Err(e)) => return Err(anyhow!("AT-SPI registry root failed: {e}")),
                None => return Err(anyhow!("AT-SPI registry root timed out")),
            };
            let dbus = atspi::zbus::fdo::DBusProxy::new(zconn)
                .await
                .map_err(|e| anyhow!("DBus proxy unavailable: {e}"))?;
            let apps = match call(root.get_children()).await {
                Some(Ok(a)) => a,
                Some(Err(e)) => return Err(anyhow!("AT-SPI registry children failed: {e}")),
                None => return Err(anyhow!("AT-SPI registry children timed out")),
            };
            let mut out: Vec<WindowInfo> = Vec::new();
            let mut registrations = Vec::new();
            let mut counts = HashMap::<u32, usize>::new();
            for app_ref in apps {
                // Skip apps that can't answer the pid query (modal-grabbed) and
                // apps that don't match the filter.
                let cpid = match call(pid_of(&dbus, &app_ref)).await {
                    Some(Some(p)) => p,
                    _ => continue,
                };
                if let Some(want) = filter_pid {
                    if cpid != want {
                        continue;
                    }
                }
                *counts.entry(cpid).or_default() += 1;
                registrations.push((cpid, app_ref));
            }
            for (cpid, app_ref) in registrations {
                let app_ref = match RawObjectRef::from_atspi(&app_ref) {
                    Some(app_ref) => app_ref,
                    None => continue,
                };
                let app = match call(accessible_for(conn, &app_ref)).await {
                    Some(Ok(a)) => a,
                    _ => continue,
                };
                let app_name = call(app.name())
                    .await
                    .and_then(|r| r.ok())
                    .unwrap_or_default();
                let frames = match call(app.get_children()).await {
                    Some(Ok(c)) => c,
                    _ => Vec::new(),
                };
                let mut emitted = 0usize;
                for (i, frame_ref) in frames.iter().enumerate() {
                    let frame_ref = match RawObjectRef::from_atspi(frame_ref) {
                        Some(frame_ref) => frame_ref,
                        None => continue,
                    };
                    let frame = match call(accessible_for(conn, &frame_ref)).await {
                        Some(Ok(f)) => f,
                        _ => continue,
                    };
                    let role = accessible_role_name(&frame)
                        .await
                        .and_then(|r| r.ok())
                        .unwrap_or_default();
                    if !is_window_role(&role) {
                        continue;
                    }
                    let title = call(frame.name())
                        .await
                        .and_then(|r| r.ok())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| app_name.clone());
                    let geometry = match call(frame.proxies()).await {
                        Some(Ok(proxies)) => match call(proxies.component()).await {
                            Some(Ok(component)) => call(component.get_extents(CoordType::Screen))
                                .await
                                .and_then(|result| result.ok()),
                            _ => None,
                        },
                        _ => None,
                    };
                    let (observed_x, observed_y, width, height) = geometry
                        .filter(|(_, _, width, height)| *width > 0 && *height > 0)
                        .map(|(x, y, width, height)| {
                            (x, y, width.max(0) as u32, height.max(0) as u32)
                        })
                        .unwrap_or((0, 0, 0, 0));
                    // On native Wayland, AT-SPI frame extents can be a stale
                    // toolkit default even when the compositor has already
                    // placed the window elsewhere. Prefer compositor metadata
                    // by pid/title so list_windows and later element geometry
                    // share the same screen origin.
                    let (x, y) = prefer_authoritative_wayland_origin(
                        authoritative_wayland_origin(cpid, 0, Some(&title)),
                        Some((observed_x, observed_y)),
                    )
                    .unwrap_or((observed_x, observed_y));
                    let xid = if counts[&cpid] > 1 && crate::wayland::is_wayland() {
                        registration_window_id(cpid, &app_ref.name, &frame_ref)
                    } else {
                        accessibility_window_id(cpid, i)
                    };
                    let z_index = z_index_from_stacking(&stacking, cpid, &title);
                    out.push(WindowInfo {
                        xid,
                        pid: Some(cpid),
                        app_name: app_name.clone(),
                        title,
                        is_on_screen: width > 0 && height > 0,
                        z_index,
                        x,
                        y,
                        width,
                        height,
                    });
                    emitted += 1;
                }
                // App with no enumerable top-level frame still gets one handle so
                // the by-pid AT-SPI element flow stays reachable.
                if emitted == 0 {
                    out.push(WindowInfo {
                        xid: (cpid as u64).max(1),
                        pid: Some(cpid),
                        app_name: app_name.clone(),
                        title: app_name,
                        is_on_screen: true,
                        z_index: None,
                        x: 0,
                        y: 0,
                        width: 0,
                        height: 0,
                    });
                }
            }
            let framed: HashSet<_> = out
                .iter()
                .filter_map(|window| window.pid.filter(|&pid| window.xid != u64::from(pid)))
                .collect();
            out.retain(|window| {
                !window
                    .pid
                    .is_some_and(|pid| window.xid == u64::from(pid) && framed.contains(&pid))
            });
            Ok::<_, anyhow::Error>(out)
        };
        match tokio::time::timeout(OP_TIMEOUT, work).await {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => {
                dlog!("atspi list_windows failed: {e}");
                Err(e)
            }
            Err(_) => {
                dlog!("atspi list_windows timed out");
                Err(anyhow!("AT-SPI list_windows timed out"))
            }
        }
    })
}

fn pick_editable<'v, 'a>(visited: &'v [Visited<'a>], complete: bool) -> Option<&'v Visited<'a>> {
    let flags = visited.iter().map(|v| EditableFlags {
        editable: v.has_editable,
        focused: v.focused,
        in_web_doc: v.in_web_doc,
    });
    visited.get(pick_editable_index(flags, complete)?)
}

#[derive(Clone, Copy)]
struct EditableFlags {
    editable: bool,
    focused: bool,
    in_web_doc: bool,
}

/// Index of the sole editable node, or `None` when there are none or several.
fn only_editable(nodes: impl Iterator<Item = EditableFlags>) -> Option<usize> {
    let mut editables = nodes.enumerate().filter(|(_, n)| n.editable);
    match (editables.next(), editables.next()) {
        (Some((index, _)), None) => Some(index),
        _ => None,
    }
}

/// Index of the editable to write into, by priority:
///   1. the focused editable (if the toolkit exposes focus),
///   2. an editable inside web/document content — for a browser this is the
///      page's field, not the address bar (which sorts first in the tree but is
///      chrome),
///   3. the *only* editable, when the app has exactly one (covers single-field
///      apps like a GTK dialog entry, or a GTK4 GtkEntry).
///
/// Rule 3 used to take the first editable in tree order. In Geany that is the
/// toolbar search entry, several nodes above the document, so text written
/// while nothing reported focus landed in the search box and the write was
/// still reported as confirmed. With more than one candidate and no focus to
/// choose between them, no pick is safe, so this returns `None` and the caller
/// falls through to a route that follows the app's real focus.
///
/// `complete` says whether the nodes are the whole tree. A *partial* walk keeps
/// only rule 1: the focused field may not have been reached yet, and rules 2
/// and 3 would then write into an earlier field (a second page input, a search
/// box), a silent misdelivery.
fn pick_editable_index(
    nodes: impl Iterator<Item = EditableFlags> + Clone,
    complete: bool,
) -> Option<usize> {
    let first =
        |rule: fn(&EditableFlags) -> bool| nodes.clone().position(|n| n.editable && rule(&n));
    first(|n| n.focused).or_else(|| {
        complete
            .then(|| first(|n| n.in_web_doc).or_else(|| only_editable(nodes.clone())))
            .flatten()
    })
}

/// Try to write `text` into the best editable node in `visited` via AT-SPI
/// EditableText. Returns `Ok(Some(written))` when the toolkit accepted the
/// write (carrying the target `ObjectRef` and its pre-write snapshot), or
/// `Ok(None)` if no editable was found / the EditableText write was rejected.
async fn write_into_editable(
    req: crate::input::Request<'_>,
    conn: &AccessibilityConnection,
    visited: &[Visited<'_>],
    complete: bool,
    text: &str,
) -> Result<Option<WrittenEditable>> {
    let target = match pick_editable(visited, complete) {
        Some(t) => t,
        None => return Ok(None),
    };
    write_into_editable_target(req, conn, target, text).await
}

async fn write_into_editable_target(
    req: crate::input::Request<'_>,
    conn: &AccessibilityConnection,
    target: &Visited<'_>,
    text: &str,
) -> Result<Option<WrittenEditable>> {
    dlog!(
        "insert target: role={:?} in_web_doc={} focused={} has_component={}",
        target.role,
        target.in_web_doc,
        target.focused,
        target.has_component
    );
    let before = read_before_write(
        conn,
        &target.acc,
        &target.role,
        ValueRead {
            value: target.has_value,
            text: target.has_text,
            selection: false,
            anchor_caret: true,
        },
        text,
    )
    .await;
    if write_into_editable_acc(req, &target.acc, target.has_component, text).await? {
        Ok(Some(WrittenEditable {
            object_ref: target.object_ref.clone(),
            before,
        }))
    } else {
        Ok(None)
    }
}

/// EditableText write against a bare accessible (from a cached snapshot ref or
/// the focus-event log). `has_component` gates the GrabFocus retry.
async fn write_into_editable_acc(
    req: crate::input::Request<'_>,
    acc: &AccessibleProxy<'_>,
    has_component: bool,
    text: &str,
) -> Result<bool> {
    let target_has_component = has_component;
    let proxies = acc
        .proxies()
        .await
        .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?;
    let toolkit = editable_write_toolkit(acc).await?;
    let Some(len) = editable_insert_length(toolkit.as_deref(), text) else {
        dlog!("toolkit unknown, no safe InsertText length for non-ASCII text");
        return Ok(false);
    };

    // A focus-free EditableText write is the strongest background route. Try it
    // before GrabFocus: WebKitGTK can invalidate the original proxy when focus
    // changes, and writing through that stale object then returns false.
    if write_through_editable_proxies(req, &proxies, text, len).await? {
        return Ok(true);
    }

    // Try to grab focus on the widget via AT-SPI Component.GrabFocus.
    // This should give the widget internal keyboard focus without activating
    // the window, allowing GTK4 (and similar toolkits) to expose EditableText
    // on an unfocused window's focused widget.
    if target_has_component {
        if let Ok(comp) = proxies.component().await {
            req.admit(|| ())?;
            match call(comp.grab_focus()).await {
                Some(Ok(true)) => dlog!("GrabFocus succeeded"),
                Some(Ok(false)) => dlog!("GrabFocus returned false"),
                Some(Err(e)) => dlog!("GrabFocus failed: {}", e),
                None => dlog!("GrabFocus timed out"),
            }
        } else {
            dlog!("Component interface unavailable despite has_component=true");
        }
    } else {
        dlog!("Target has no Component interface, skipping GrabFocus");
    }

    write_through_editable_proxies(req, &proxies, text, len).await
}

/// The toolkit behind `acc`, read within [`before_write_reserve`], once an
/// `EditableText` write to it is known to be safe: never to a single-line
/// field of a Qt application ([`QtLineEditSetsText`]).
async fn editable_write_toolkit(acc: &AccessibleProxy<'_>) -> Result<Option<String>> {
    let toolkit = before_write_reserve(toolkit_of(acc)).await.flatten();
    if toolkit.as_deref().is_some_and(is_qt) && !is_multi_line(acc).await {
        return Err(QtLineEditSetsText.into());
    }
    Ok(toolkit)
}

async fn write_through_editable_proxies(
    req: crate::input::Request<'_>,
    proxies: &atspi::proxy::proxy_ext::Proxies<'_>,
    text: &str,
    len: i32,
) -> Result<bool> {
    let et = proxies
        .editable_text()
        .await
        .map_err(|e| anyhow!("EditableText unavailable: {e}"))?;

    let off = match proxies.text().await {
        Ok(tp) => tp.caret_offset().await.unwrap_or(0),
        Err(_) => 0,
    };
    write_editable_text(req, &et, off, text, len).await
}

/// Insert `text` at `offset`, or replace the contents when the toolkit declines
/// the insert. A `false` answer is the toolkit declining the write. A failed or
/// unanswered call may still have written, so it ends the attempt with
/// [`InputMayHaveLanded`] instead of writing the text again through
/// SetTextContents or after GrabFocus.
async fn write_editable_text(
    req: crate::input::Request<'_>,
    et: &atspi::proxy::editable_text::EditableTextProxy<'_>,
    offset: i32,
    text: &str,
    len: i32,
) -> Result<bool> {
    if send_input(
        req,
        "EditableText.InsertText",
        et.insert_text(offset, text, len),
    )
    .await?
    {
        return Ok(true);
    }
    send_input(
        req,
        "EditableText.SetTextContents",
        et.set_text_contents(text),
    )
    .await
}

/// Run `lookup` only while it leaves [`EDITABLE_WRITE_RESERVE`] of the budget
/// for the write; `None` once it would eat into it. A write that went out but
/// answered after the deadline would be retried as synthetic input and typed
/// twice.
async fn before_write_reserve<T>(lookup: impl std::future::Future<Output = T>) -> Option<T> {
    let budget = remaining_budget().saturating_sub(EDITABLE_WRITE_RESERVE);
    if budget.is_zero() {
        return None;
    }
    tokio::time::timeout(budget, lookup).await.ok()
}

/// Run a walk that finds the element to write into, so it stops early enough
/// for the toolkit lookup and the write. A big app's tree outlasts any budget,
/// and with none left the write would be skipped or answer past the deadline.
async fn walk_before_write<T>(walk: impl std::future::Future<Output = T>) -> T {
    let early = OP_DEADLINE
        .try_with(|deadline| deadline.checked_sub(EDITABLE_WALK_RESERVE))
        .ok()
        .flatten();
    match early {
        Some(deadline) => OP_DEADLINE.scope(deadline, walk).await,
        None => walk.await,
    }
}

/// `length` for `EditableText.InsertText`. The unit depends on the toolkit. Qt
/// resizes the string to exactly `length` UTF-16 units, so a shorter count drops
/// the tail and a longer one appends uninitialized memory. GTK3 reads bytes, the
/// unit AT-SPI documents. Every other toolkit gets bytes too because no count is
/// larger: one that ignores or clamps `length` still inserts the whole text, and
/// only one that reads a smaller unit exactly would over-read. ASCII is the same
/// in every unit. Any other text for an unknown toolkit has no safe length:
/// UTF-16 units cut GTK3 short and bytes over-read in Qt.
fn editable_insert_length(toolkit: Option<&str>, text: &str) -> Option<i32> {
    let length = match toolkit {
        _ if text.is_ascii() => text.len(),
        Some(name) if is_qt(name) => text.encode_utf16().count(),
        Some(_) => text.len(),
        None => return None,
    };
    i32::try_from(length).ok()
}

fn is_qt(toolkit: &str) -> bool {
    toolkit.trim().eq_ignore_ascii_case("qt")
}

/// Whether `acc` reports `MULTI_LINE`, read within [`before_write_reserve`] so
/// a slow answer never leaves the write without time to answer. No answer
/// counts as single-line, which sends nothing to a Qt field.
async fn is_multi_line(acc: &AccessibleProxy<'_>) -> bool {
    matches!(
        before_write_reserve(call(acc.get_state())).await.flatten(),
        Some(Ok(states)) if states.contains(State::MultiLine)
    )
}

/// The toolkit behind an element, from its application's root object.
async fn toolkit_of(acc: &AccessibleProxy<'_>) -> Option<String> {
    let inner = acc.inner();
    let application = atspi::proxy::application::ApplicationProxy::builder(inner.connection())
        .cache_properties(zbus::proxy::CacheProperties::No)
        .destination(inner.destination().to_owned())
        .ok()?
        .build()
        .await
        .ok()?;
    call(application.toolkit_name()).await?.ok()
}

pub fn insert_text(pid: u32, text: &str) -> Result<bool> {
    insert_text_target(crate::input::Request::default(), pid, text).map(|written| written.is_some())
}

/// Like [`insert_text`], returning the exact accessible written and its
/// pre-write snapshot so callers can verify read-back.
pub(crate) fn insert_text_target(
    req: crate::input::Request<'_>,
    pid: u32,
    text: &str,
) -> Result<Option<WrittenEditable>> {
    bounded_for(
        INPUT_QUERY_BUDGET,
        async {
            let conn = shared_connection().await?;
            if let Some(written) = write_into_focused_editable(req, conn, pid, text).await? {
                return Ok(Some(written));
            }
            let Collected {
                visited,
                truncation,
                ..
            } = match walk_before_write(collect_visited_bounded(conn, pid, 0, None, None)).await? {
                Some(v) => v,
                None => return Ok(None),
            };
            let complete = truncation.is_none();

            dlog!(
                "insert_text: {} node(s), {} editable, {} entry/text-role",
                visited.len(),
                visited.iter().filter(|v| v.has_editable).count(),
                visited
                    .iter()
                    .filter(|v| v.role.contains("entry") || v.role.contains("text"))
                    .count(),
            );

            // Primary attempt: write into an editable exposed by the current tree.
            // GrabFocus (inside write_into_editable) gives the widget internal
            // keyboard focus without activating the window, so toolkits that expose
            // EditableText on an unfocused window (Qt6, and GTK4 with GTK_A11Y=atspi)
            // accept the write here.
            if let Some(written) = write_into_editable(req, conn, &visited, complete, text).await? {
                return Ok(Some(written));
            }
            if !complete {
                // A partial walk cannot prove there is no better field further
                // down the tree; the click+type guess below would be a silent
                // misdelivery. Let the caller refuse honestly instead.
                dlog!("insert_text: walk incomplete; skipping the entry-guess fallback");
                return Ok(None);
            }

            // GTK3 fallback: the toolkit exposes entry/text nodes in the tree (so
            // get_text reads work) but gates EditableText on focus/activation. Try
            // finding an entry/text role with Component bounds and use X11 click+type.
            dlog!("AT-SPI EditableText unavailable; checking for entry/text with Component for X11 fallback");

            let entry_candidate = visited.iter().find(|v| {
                let r = v.role.to_ascii_lowercase();
                (r.contains("entry") || r.contains("text")) && v.has_component
            });

            if let Some(entry) = entry_candidate {
                dlog!(
                "GTK3 fallback: found entry role={:?} with Component; attempting X11 click+type",
                entry.role
            );

                // Get the entry widget's screen bounds via Component.GetExtents.
                if let Ok(proxies) = entry.acc.proxies().await {
                    if let Ok(comp) = proxies.component().await {
                        if let Some(Ok((x, y, w, h))) =
                            call(comp.get_extents(CoordType::Screen)).await
                        {
                            // Click the center of the entry to establish widget focus (not window focus).
                            let cx = x + (w.max(0) / 2);
                            let cy = y + (h.max(0) / 2);
                            dlog!("GTK3 fallback: entry bounds ({x},{y} {w}x{h}), clicking center ({cx},{cy})");

                            // Get the window XID for this app so we can send X11 events to it.
                            let Some(xid) = entry_find_window_xid(pid).await else {
                                dlog!("GTK3 fallback: could not find window XID");
                                return Ok(None);
                            };

                            // Translate screen coords to window-local coords for XSendEvent.
                            let Some((wx, wy)) = screen_to_window_coords(xid, cx, cy) else {
                                dlog!("GTK3 fallback: screen-to-window coord translation failed");
                                return Ok(None);
                            };

                            dlog!("GTK3 fallback: window XID {xid}, local coords ({wx},{wy})");

                            let before = read_before_write(
                                conn,
                                &entry.acc,
                                &entry.role,
                                ValueRead {
                                    value: entry.has_value,
                                    text: entry.has_text,
                                    selection: false,
                                    anchor_caret: true,
                                },
                                text,
                            )
                            .await;

                            // Click the entry to focus the widget (widget focus, not window focus).
                            if let Err(e) = crate::input::send_click(req, xid, wx, wy, 1, 1) {
                                dlog!("GTK3 fallback: click failed: {e}");
                                return Ok(None);
                            };

                            // Let the click move the widget focus.
                            crate::input::settle_client(xid, Duration::from_millis(150));

                            // Now type via X11 XSendEvent — the entry widget has internal focus
                            // so it should accept the keystrokes even though the window is unfocused.
                            if let Err(e) = crate::input::send_type_text(req, xid, text) {
                                dlog!("GTK3 fallback: send_type_text failed: {e}");
                                return Ok(None);
                            }

                            dlog!("GTK3 fallback: X11 click+type succeeded");
                            return Ok(Some(WrittenEditable {
                                object_ref: entry.object_ref.clone(),
                                before,
                            }));
                        }
                    }
                }
            }

            Ok(None)
        },
        || {
            dlog!("insert_text timed out for pid {pid}; falling back to synthetic typing");
            Ok(None)
        },
    )
}

/// Classify what holds keyboard focus in `pid`'s tree, so `type_text` can target
/// the thing the user just clicked rather than the first editable anywhere:
///   `Some(true)`  — a focused **editable** widget (a text entry/box). AT-SPI
///                   EditableText insertion targets it correctly.
///   `Some(false)` — a focused **non-editable** widget that still accepts typed
///                   input (a spreadsheet cell/grid, a terminal, a canvas). An
///                   AT-SPI editable search would grab the wrong field here (e.g.
///                   gnumeric's name box), so the caller should synth-type into
///                   the focused widget instead.
///   `None`        — nothing is focused (or the app is unreachable): fall back to
///                   the focus-free "first editable" path for background typing.
pub fn focused_is_editable(pid: u32) -> Result<Option<bool>> {
    bounded_for(
        INPUT_QUERY_BUDGET,
        async {
            let conn = shared_connection().await?;
            // O(1) answer from the focus-event log when available.
            if let Some((acc, _)) = focused_accessible_via_events(conn, pid).await {
                if let Some(Ok(ifaces)) = call(acc.get_interfaces()).await {
                    return Ok(Some(ifaces.contains(Interface::EditableText)));
                }
            }
            let visited = match collect_visited(conn, pid).await? {
                Some(v) => v,
                None => return Ok(None),
            };
            Ok(visited.iter().find(|v| v.focused).map(|v| v.has_editable))
        },
        || Ok(None),
    )
}

/// Role and name of the accessible holding the widget focus in `pid`, from
/// the focus-event log only (no walk): cheap enough to run after every
/// pointer press, so a grid click can name the cell it landed on
/// (LibreOffice reports "D2"). `None` when the log has nothing current.
pub fn focused_control(pid: u32) -> Option<(String, String)> {
    bounded_for(
        Duration::from_millis(400),
        async {
            let conn = shared_connection().await?;
            let Some((acc, focused_ref)) = focused_accessible_via_events(conn, pid).await else {
                return Ok(None);
            };
            let (role, name) = tokio::join!(accessible_role_name(&acc), call(acc.name()));
            let (Some(Ok(role)), Some(Ok(name))) = (role, name) else {
                return Ok(None);
            };
            // LibreOffice keeps the focus on the sheet's `table`; the current
            // cell is its active descendant (event log), else its selected
            // child.
            if role.eq_ignore_ascii_case("table") {
                let active = focus_logs()
                    .get(&focused_ref.bus)
                    .map(|log| log.active.clone());
                if let Some(path) = active.flatten() {
                    let raw = RawObjectRef {
                        name: focused_ref.bus.clone(),
                        path,
                    };
                    if let Some(Ok(cell)) = call(accessible_for(conn, &raw)).await {
                        let (cell_role, cell_name) =
                            tokio::join!(accessible_role_name(&cell), call(cell.name()));
                        if let (Some(Ok(cell_role)), Some(Ok(cell_name))) = (cell_role, cell_name) {
                            if !cell_name.trim().is_empty() {
                                return Ok(Some((cell_role, cell_name)));
                            }
                        }
                    }
                }
                if let Some(Ok(proxies)) = call(acc.proxies()).await {
                    if let Some(Ok(selection)) = call(proxies.selection()).await {
                        if let Some(Ok(n)) = call(selection.n_selected_children()).await {
                            if n > 0 {
                                if let Some(Ok(child)) = call(selection.get_selected_child(0)).await
                                {
                                    if let Some(raw) = RawObjectRef::from_atspi(&child) {
                                        if let Some(Ok(cell)) =
                                            call(accessible_for(conn, &raw)).await
                                        {
                                            let (cell_role, cell_name) = tokio::join!(
                                                accessible_role_name(&cell),
                                                call(cell.name())
                                            );
                                            if let (Some(Ok(cell_role)), Some(Ok(cell_name))) =
                                                (cell_role, cell_name)
                                            {
                                                return Ok(Some((cell_role, cell_name)));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Ok(Some((role, name)))
        },
        || Ok(None),
    )
    .ok()
    .flatten()
}

/// Text of the tooltips `pid` currently shows, read from its AT-SPI
/// top-levels of role `tool tip` (GTK, Qt and LibreOffice publish the tooltip
/// window there while it is mapped). Reads only the name of the tooltip and of
/// its first labelled descendants. A GTK2/gail application is skipped: a
/// gail tooltip-role object answers `name` with a `g_message` (the "GIMP
/// Message" dialog, see the walk's tooltip rule), so its tooltips are read
/// from pixels instead. Bounded by [`INPUT_QUERY_BUDGET`]; empty on any miss.
pub fn tooltip_texts(pid: u32) -> Vec<String> {
    bounded_for(
        INPUT_QUERY_BUDGET,
        async {
            let conn = shared_connection().await?;
            let Some(app) = app_for_pid(conn, pid).await? else {
                return Ok(Vec::new());
            };
            if toolkit_of(&app)
                .await
                .is_some_and(|toolkit| toolkit.eq_ignore_ascii_case("gail"))
            {
                return Ok(Vec::new());
            }
            let zconn = conn.connection();
            let root = RawObjectRef {
                name: app.inner().destination().to_string(),
                path: app.inner().path().to_string(),
            };
            let mut texts = Vec::new();
            for top in raw_children(zconn, &root).await.unwrap_or_default() {
                let Some(Ok(acc)) = call(accessible_for(conn, &top)).await else {
                    continue;
                };
                let Some(Ok(role)) = accessible_role_name(&acc).await else {
                    continue;
                };
                if !is_tooltip_role(&role) {
                    continue;
                }
                let mut text = call(acc.name())
                    .await
                    .and_then(Result::ok)
                    .unwrap_or_default();
                if text.trim().is_empty() {
                    for child in raw_children(zconn, &top).await.unwrap_or_default() {
                        if let Some(Ok(label)) = call(accessible_for(conn, &child)).await {
                            if let Some(Ok(name)) = call(label.name()).await {
                                if !name.trim().is_empty() {
                                    text = name;
                                    break;
                                }
                            }
                        }
                    }
                }
                if !text.trim().is_empty() {
                    texts.push(text.trim().to_owned());
                }
            }
            Ok(texts)
        },
        || Ok(Vec::new()),
    )
    .unwrap_or_default()
}

/// Find the window XID for a PID by listing its X11 windows.
async fn entry_find_window_xid(pid: u32) -> Option<u64> {
    use crate::x11::list_windows;

    // List X11 windows for that PID and return the first one.
    let windows = list_windows(Some(pid));
    let xid = windows.first()?.xid;
    Some(xid)
}

/// Translate screen coordinates to window-local coordinates.
fn screen_to_window_coords(xid: u64, screen_x: i32, screen_y: i32) -> Option<(i32, i32)> {
    use x11rb::protocol::xproto::*;
    use x11rb::rust_connection::RustConnection;

    let (conn, _) = RustConnection::connect(None).ok()?;
    let window = u32::try_from(xid).ok()?;

    // Get window geometry to find its screen position.
    let geom = conn.get_geometry(window).ok()?.reply().ok()?;

    // Translate to root coordinates (screen coords of window's origin).
    let trans = conn
        .translate_coordinates(window, geom.root, 0, 0)
        .ok()?
        .reply()
        .ok()?;

    // Window-local = screen - window_origin.
    Some((screen_x - trans.dst_x as i32, screen_y - trans.dst_y as i32))
}

/// Activation verbs an AT-SPI action name may carry. Compared against the
/// segment after the last `.`, because GTK4 exposes namespaced action names
/// (`buffer.delete-line`, `clipboard.copy`) while GTK3/Qt expose bare ones
/// (`click`, `activate`).
const ACTIVATION_VERBS: &[&str] = &[
    "click",
    // Chromium exposes this on a static/text node whose clickable target is an
    // ancestor. Dropping it would take away a working path.
    "clickancestor",
    "activate",
    "press",
    "invoke",
    "toggle",
    "open",
    "jump",
    "dodefault",
];

/// Chromium exposes these on checkboxes, radio buttons and ARIA toggle
/// buttons (an unchecked radio offers only `check`). They are not globally
/// safe activation names: an unrelated widget may advertise a namespaced
/// action ending in `check`, so the role gate is mandatory.
const CHECKABLE_ACTIVATION_VERBS: &[&str] = &["check", "uncheck"];

fn normalized_action_verb(name: &str) -> String {
    name.rsplit('.')
        .next()
        .unwrap_or(name)
        .trim()
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Is this action name an activation — the AT-SPI analogue of a click?
///
/// Position is not meaning. A GTK4 text view advertises fifteen actions whose
/// first is `buffer.delete-line`, so actuating "action 0" there deletes a line
/// of the user's document instead of placing a caret.
fn is_activation_action(name: &str) -> bool {
    let verb = normalized_action_verb(name);
    ACTIVATION_VERBS.contains(&verb.as_str())
}

/// Roles whose Chromium `check` / `uncheck` action is their click.
fn is_checkable_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "check box" | "checkbox" | "radio button" | "toggle button"
    )
}

/// Index of the action to actuate, or `None` when the element advertises no
/// activation. `None` must not fall back to index 0: firing an arbitrary
/// action is worse than reporting that there is nothing to fire.
fn activation_index(role: &str, actions: &[String]) -> Option<usize> {
    actions.iter().position(|action| {
        is_activation_action(action)
            || (is_checkable_role(role)
                && CHECKABLE_ACTIVATION_VERBS.contains(&normalized_action_verb(action).as_str()))
    })
}

/// Container roles whose `activate` / `open` / `menu` action acts on the
/// container's *current selection* (Nautilus' `layered pane "Icon View"`
/// opens the selected file; a GTK `list` activates its selected row). A
/// bubbling at-point walk must never fire these: the user clicked an item,
/// not "open whatever is selected".
pub(crate) fn is_container_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "layered pane"
            | "list"
            | "list box"
            | "table"
            | "tree"
            | "tree table"
            | "icon view"
            | "panel"
            | "scroll pane"
            | "viewport"
    )
}

fn is_cell_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "table cell" | "cell"
    )
}

/// Item roles a click selects rather than activates when they expose no
/// Action of their own (Nautilus file `canvas` items, GTK list rows / cells).
fn is_selectable_item_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "canvas" | "list item" | "table cell" | "cell" | "icon" | "tree item" | "table row" | "row"
    )
}

/// The at-point activation rule. The deepest node under the point may fire
/// any activation it advertises unless it is a container (a click on a
/// container's empty area must not open its current selection); an ancestor
/// may only be fired when it is neither a container nor a `canvas` (a drawing
/// surface whose `activate` means "open the selection" once it has children).
fn at_point_activation_index(
    role: &str,
    actions: &[String],
    is_deepest_hit: bool,
) -> Option<usize> {
    if is_container_role(role)
        || crate::at_point_policy::is_top_level_shell_role(role)
        || is_web_document_role(role)
    {
        return None;
    }
    if !is_deepest_hit && role.trim().eq_ignore_ascii_case("canvas") {
        return None;
    }
    activation_index(role, actions)
}

/// A web document's `doDefault` dispatches no DOM click (Chromium on X11
/// answers true and the page sees nothing), so it is never an at-point target.
pub(crate) fn is_web_document_role(role: &str) -> bool {
    role.trim().eq_ignore_ascii_case("document web")
}

/// What an at-point accessibility click did, for the tool result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtPointHit {
    /// AT-SPI action name fired (`activate`, `click`), or `select_child`
    /// when the item was selected through its container's Selection
    /// interface instead.
    pub action: String,
    pub role: String,
    pub name: String,
    /// D-Bus object path of the node acted on.
    pub path: String,
    /// Set on the Selection route: the item that is now selected.
    pub selected: Option<String>,
    /// Selection route only: `Selection.IsChildSelected` read back true.
    pub selection_verified: bool,
}

impl AtPointHit {
    pub fn fired(action: String, role: String, name: String, path: String) -> Self {
        Self {
            action,
            role,
            name,
            path,
            selected: None,
            selection_verified: false,
        }
    }

    /// `hit: push button "Restore" action=activate path=...` /
    /// `selected: canvas "file.txt" ...`.
    pub fn describe(&self) -> String {
        match &self.selected {
            Some(item) => format!(
                "selected: {} \"{}\" (Selection.SelectChild on its container{})",
                self.role,
                item,
                if self.selection_verified {
                    ", read back as selected"
                } else {
                    ", selection not read back"
                }
            ),
            None => format!(
                "hit: {} \"{}\" action={} path={}",
                self.role, self.name, self.action, self.path
            ),
        }
    }
}

fn is_menu_role(role: &str) -> bool {
    role.trim().to_ascii_lowercase().contains("menu")
}

fn exact_menu_path_matches(visited: &[Visited<'_>], path: &[String]) -> Vec<usize> {
    let mut parents = ParentChain::default();
    cua_driver_core::accessibility::menu_matches(
        path,
        visited.iter().enumerate().map(|(i, n)| {
            let parent = parents.next(i, n.depth, n.frame_ordinal);
            (
                parent,
                is_menu_role(&n.role).then_some(n.name.as_str()),
                n.enabled,
            )
        }),
    )
}

/// Whether [`invoke_menu_path_in`] may open intermediate menus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuOpening {
    /// Open each menu along the path when the final item cannot be reached
    /// directly (the window was activated for a foreground delivery).
    Allowed,
    /// Background delivery: never open a menu. An open GTK, Qt or VCL menu
    /// grabs the core keyboard and pointer, so the user's keystrokes land in
    /// the menu instead of their own window for as long as it stays open
    /// (trycua/cua#7371).
    Forbidden,
}

/// The final menu item cannot be reached without opening a menu, and the
/// delivery forbids opening one ([`MenuOpening::Forbidden`]). Nothing was
/// actuated.
#[derive(Debug)]
pub struct MenuMustOpen {
    pub detail: String,
}

impl std::fmt::Display for MenuMustOpen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the menu item is only reachable by opening a menu ({})",
            self.detail
        )
    }
}

impl std::error::Error for MenuMustOpen {}

/// The unique live node for `path` (all of it, or a prefix) in one walk;
/// `Ok(None)` when no node matches it.
fn resolve_menu_segment(
    visited: &[Visited<'_>],
    scoped_frame: Option<usize>,
    path: &[String],
) -> Result<Option<usize>> {
    let depth = path.len() - 1;
    let mut matches = exact_menu_path_matches(visited, path);
    if let Some(scope) = scoped_frame {
        matches.retain(|&index| visited[index].frame_ordinal == scope);
    }
    if matches.len() > 1 {
        matches = dedupe_menu_matches(visited, matches);
    }
    match matches.as_slice() {
        [index] => Ok(Some(*index)),
        [] => Ok(None),
        _ => anyhow::bail!(
            "menu path segment {depth} is ambiguous; read the window with get_window_state for \
             the exact menu titles"
        ),
    }
}

fn menu_segment_not_found(depth: usize) -> anyhow::Error {
    anyhow!(
        "menu path segment {depth} was not found; read the window with get_window_state for the \
         exact menu titles"
    )
}

/// A menu node that opens a submenu rather than running a command: GTK and
/// Qt give it the `menu` role, a command item is `menu item` / `check menu
/// item` / `radio menu item`.
fn opens_submenu(role: &str) -> bool {
    role.trim().eq_ignore_ascii_case("menu")
}

/// The decision for one resolved final item, before any action is fired.
#[derive(Debug, PartialEq, Eq)]
enum LeafPlan {
    /// Fire the item's own action; no menu opens.
    Direct,
    /// The item is itself a submenu: firing it opens a menu.
    OpensMenu,
}

fn leaf_plan(role: &str) -> LeafPlan {
    if opens_submenu(role) {
        LeafPlan::OpensMenu
    } else {
        LeafPlan::Direct
    }
}

/// The Action proxy and safe activation index of `target`.
async fn menu_node_action<'a>(
    target: &Visited<'a>,
    depth: usize,
) -> Result<(atspi::proxy::action::ActionProxy<'a>, i32)> {
    if target.enabled == Some(false) {
        anyhow::bail!("menu path segment {depth} is disabled");
    }
    let chosen = activation_index(&target.role, &target.actions)
        .ok_or_else(|| anyhow!("menu path segment {depth} has no safe activation action"))?;
    let proxies = target
        .acc
        .proxies()
        .await
        .map_err(|error| anyhow!("interface proxies unavailable: {error}"))?;
    let action = proxies
        .action()
        .await
        .map_err(|error| anyhow!("Action unavailable: {error}"))?;
    Ok((action, chosen as i32))
}

/// Fire the safe activation action of a menu on the path, to open it.
/// `Ok(false)` is the toolkit declining it.
async fn fire_menu_node(target: &Visited<'_>, depth: usize) -> Result<bool> {
    let (action, index) = menu_node_action(target, depth).await?;
    action
        .do_action(index)
        .await
        .map_err(|error| anyhow!("doAction failed: {error}"))
}

/// Resolve and invoke an application menu one live hierarchy level at a time.
/// Every hop re-walks AT-SPI after the preceding menu has materialized; no
/// snapshot index is retained across mutations. `Ok(false)`: the final
/// action was sent and did not answer in time (see [`run_menu_command`]).
///
/// The search is scoped to the caller's native window: when the same
/// menu path exists under several top-levels of the process (LibreOffice
/// publishes every document window's menubar in one AT-SPI application),
/// the hop under `xid`'s frame wins instead of the path being ambiguous.
///
/// GTK 3 and Qt publish closed menus, so the final item is usually in the
/// first walk: its action is fired directly and no menu ever opens (GTK runs
/// the item's `activate` and leaves its menus unposted). Only when the item
/// is missing or declines a closed-menu action does the path open each menu
/// in turn, and only when `opening` allows it; otherwise [`MenuMustOpen`] is
/// returned with nothing actuated.
pub fn invoke_menu_path_in(
    pid: u32,
    xid: u64,
    path: &[String],
    opening: MenuOpening,
) -> Result<bool> {
    bounded(
        async {
            let conn = shared_connection().await?;
            let walk = || async {
                let collected =
                    collect_visited_bounded_opts(conn, pid, xid, None, None, true, None)
                        .await?
                        .ok_or_else(|| anyhow!("no AT-SPI application for pid {pid}"))?;
                let scoped = collected.scoped_frame;
                if !menu_scope_proven(
                    requires_frame_identity(xid),
                    scoped,
                    window_scope_proven_async(pid, xid, scoped).await,
                ) {
                    anyhow::bail!(
                        "window_scope_unproven: cannot associate the menu with window {xid}"
                    );
                }
                Ok::<_, anyhow::Error>(collected)
            };
            let collected = walk().await?;
            let last = path.len() - 1;
            match resolve_menu_segment(&collected.visited, collected.scoped_frame, path)? {
                Some(index) => {
                    let target = &collected.visited[index];
                    if opening == MenuOpening::Forbidden
                        && leaf_plan(&target.role) == LeafPlan::OpensMenu
                    {
                        return Err(MenuMustOpen {
                            detail: format!(
                                "segment {last} is a submenu, and invoking it opens that menu"
                            ),
                        }
                        .into());
                    }
                    // The final item runs the command. Sent and answered, or
                    // sent and unanswered, it ends the call; an error reply is
                    // InputMayHaveLanded. Only a decline may open the menus.
                    let (action, chosen) = menu_node_action(target, last).await?;
                    match do_action(crate::input::Request::default(), &action, chosen).await? {
                        Some(true) => return Ok(true),
                        None => return Ok(false),
                        Some(false) => {}
                    }
                    if last == 0 {
                        anyhow::bail!("menu path segment {last} rejected its native action");
                    }
                    if opening == MenuOpening::Forbidden {
                        // Declined with its menu closed; the hop walk would
                        // open the menu. Nothing ran.
                        return Err(MenuMustOpen {
                            detail: "the app declines the item's action while its menu is closed"
                                .into(),
                        }
                        .into());
                    }
                }
                None if last == 0 => return Err(menu_segment_not_found(0)),
                None if opening == MenuOpening::Forbidden => {
                    return Err(MenuMustOpen {
                        detail: "the app does not publish the item until its menu opens".into(),
                    }
                    .into())
                }
                None => {}
            }
            drop(collected);
            for depth in 0..path.len() {
                let collected = walk().await?;
                let index = resolve_menu_segment(
                    &collected.visited,
                    collected.scoped_frame,
                    &path[..=depth],
                )?
                .ok_or_else(|| menu_segment_not_found(depth))?;
                let target = &collected.visited[index];
                if depth + 1 == path.len() {
                    let (action, chosen) = menu_node_action(target, depth).await?;
                    return run_menu_command(&action, chosen, depth).await;
                }
                if !fire_menu_node(target, depth).await? {
                    anyhow::bail!("menu path segment {depth} rejected its native action");
                }
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
            Ok(true)
        },
        || Err(anyhow!("invoke_menu timed out for pid {pid}")),
    )
}

/// Fire the menu item at the end of the path, the one that runs the command.
/// `Ok(true)` when the toolkit accepted it, `Ok(false)` when it did not answer
/// in time: an item whose command opens a dialog answers only once the dialog
/// closes, so the command was sent and must not be refused (and invoked
/// again). An error reply is [`InputMayHaveLanded`].
async fn run_menu_command(
    action: &atspi::proxy::action::ActionProxy<'_>,
    index: i32,
    depth: usize,
) -> Result<bool> {
    match do_action(crate::input::Request::default(), action, index).await? {
        Some(true) => Ok(true),
        Some(false) => Err(anyhow!(
            "menu path segment {depth} rejected its native action"
        )),
        None => Ok(false),
    }
}

#[cfg(test)]
mod menu_leaf_tests {
    use super::*;

    #[test]
    fn a_command_item_fires_directly_and_a_submenu_would_open_a_menu() {
        // trycua/cua#7371: background invoke_menu must never open a menu,
        // because an open menu grabs the user's keyboard. Command items run
        // through their own action; only a submenu node opens one.
        for role in [
            "menu item",
            "check menu item",
            "radio menu item",
            "Menu Item",
        ] {
            assert_eq!(leaf_plan(role), LeafPlan::Direct, "{role}");
        }
        for role in ["menu", "Menu", " menu "] {
            assert_eq!(leaf_plan(role), LeafPlan::OpensMenu, "{role}");
        }
    }
}

/// Several nodes matched one menu path segment inside the scoped frame.
/// LibreOffice publishes its menubar twice per document frame (the VCL
/// menubar and its accessible mirror), so the same item shows up under two
/// parents: prefer the SHOWING instances, then collapse nodes that share one
/// D-Bus object path, and when what is left still carries one role and name
/// take the first (they are the same menu).
fn dedupe_menu_matches(visited: &[Visited<'_>], matches: Vec<usize>) -> Vec<usize> {
    let showing: Vec<usize> = matches
        .iter()
        .copied()
        .filter(|index| visited[*index].showing && !visited[*index].offscreen)
        .collect();
    let mut candidates = if showing.is_empty() { matches } else { showing };
    let mut seen = std::collections::HashSet::new();
    candidates.retain(|index| {
        let node = &visited[*index];
        seen.insert((node.object_ref.bus.clone(), node.object_ref.path.clone()))
    });
    if candidates.len() > 1 {
        let first = &visited[candidates[0]];
        let same = candidates
            .iter()
            .all(|index| visited[*index].role == first.role && visited[*index].name == first.name);
        if same {
            candidates.truncate(1);
        }
    }
    candidates
}

pub fn perform_action(pid: u32, idx: usize) -> Result<(String, bool, bool)> {
    bounded_for(
        INDEX_RESOLVE_BUDGET,
        async {
            let conn = shared_connection().await?;
            let visited = collect_visited(conn, pid)
                .await?
                .ok_or_else(|| anyhow!("no AT-SPI application for pid {pid}"))?;
            let action_nodes: Vec<&Visited> = visited.iter().filter(|v| is_indexable(v)).collect();
            let target = action_nodes.get(idx).ok_or_else(|| {
                anyhow!("element {idx} not found (total: {})", action_nodes.len())
            })?;

            // Suspected no-op: actuating `do_action(0)` on a passive display role
            // (a `label`/`static`/`image` indexed only for its Value interface) or a
            // node that advertises no action at all is the AT-SPI analogue of macOS'
            // "element does not advertise this action" — the call returns success but
            // likely changes nothing. Reuses the same passive-role detector
            // `select_click_target` leans on for the coordinate paths. The caller
            // turns this into `effect: "suspected_noop"` + an escalation hint.
            let suspected_noop = target.actions.is_empty() || is_passive_role(&target.role);

            // Which action to actuate is decided by NAME, not by position. A
            // GTK4 text view advertises `buffer.delete-line` first, so firing
            // "action 0" there deletes a line of the user's document while
            // reporting an ordinary click. An element that advertises no
            // activation at all is a no-op the caller must escalate past —
            // not an invitation to fire whatever happens to be first.
            let chosen = activation_index(&target.role, &target.actions).ok_or_else(|| {
                anyhow!("element {idx} does not advertise a safe activation action")
            })?;

            let ap = target
                .acc
                .proxies()
                .await
                .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?
                .action()
                .await
                .map_err(|e| anyhow!("Action unavailable: {e}"))?;
            let action = target.actions.get(chosen).cloned().unwrap_or_default();
            // `doAction` answers a bool: `false` is the toolkit declining the
            // request (LibreOffice VCL menus answer it for a closed menu), not
            // a delivered click, so it is reported as a suspected no-op.
            // `unacknowledged` is distinct from `rejected`: the D-Bus call
            // never got a reply in time (the toolkit may still be processing
            // it — e.g. a nested dialog main loop), so we know neither
            // acceptance nor effect. This must never read as a plain
            // dispatched/confirmed success; the caller reports it as
            // `unverifiable` with an explicit "no acknowledgement received"
            // note, and — unlike a genuine `suspected_noop` — does not by
            // itself imply the toolkit declined anything.
            let mut unacknowledged = false;
            let before = before_action();
            let rejected =
                match do_action(crate::input::Request::default(), &ap, chosen as i32).await? {
                    Some(accepted) => !accepted,
                    None => {
                        dlog!("doAction dispatched but not acknowledged in time");
                        unacknowledged = true;
                        false
                    }
                };
            let suspected_noop = suspected_noop || rejected;
            if !unacknowledged && !rejected {
                after_action(before).await;
            }
            Ok((action, suspected_noop, unacknowledged))
        },
        || {
            Err(anyhow!(
                "perform_action timed out for pid {pid} (app unresponsive to AT-SPI)"
            ))
        },
    )
}

// ── Cached-reference fast paths ──────────────────────────────────────────────
//
// Every per-index entry point above re-walks the application to turn an
// `element_index` back into an accessible. On large trees (LibreOffice, GIMP,
// Nautilus) that walk is the multi-second stall the agent feels on every
// click. A `get_window_state` snapshot already knows each indexed node's D-Bus
// identity ([`AtspiNode::object_ref`]); these entry points act on that identity
// directly and let the caller fall back to the index walk only when the object
// is gone.

/// Budget for a single cached-object action: a handful of round-trips to one
/// live object, never a walk.
const REF_ACTION_BUDGET: Duration = Duration::from_secs(3);

fn raw_ref(object_ref: &ObjectRef) -> RawObjectRef {
    RawObjectRef {
        name: object_ref.bus.clone(),
        path: object_ref.path.clone(),
    }
}

/// Current action names of an Action proxy, index-aligned with `do_action`.
async fn action_names(ap: &atspi::proxy::action::ActionProxy<'_>) -> Vec<String> {
    let n = call(ap.n_actions()).await.and_then(|r| r.ok()).unwrap_or(0);
    let mut names = Vec::with_capacity(n.max(0) as usize);
    for i in 0..n {
        names.push(
            call(ap.get_name(i))
                .await
                .and_then(|r| r.ok())
                .unwrap_or_default(),
        );
    }
    names
}

/// The snapshot-cached object no longer answers on the bus (or never did):
/// the observation is stale and must not be retargeted by index.
#[derive(Debug)]
pub struct CachedElementGone(pub String);
impl std::fmt::Display for CachedElementGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for CachedElementGone {}

/// An AT-SPI request that changes the application (an `EditableText` write or
/// a `doAction`) was sent, and its call then failed or did not answer in time.
/// The application may have acted on it, so the caller must not send the same
/// input through another route or report it as undelivered.
#[derive(Debug)]
pub struct InputMayHaveLanded(pub String);
impl std::fmt::Display for InputMayHaveLanded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for InputMayHaveLanded {}

/// Qt applies an `EditableText` write to a single-line field (a line edit,
/// spin box or date edit) as `QLineEdit::setText`, which skips the field's
/// validator and input mask and is not a user edit. Nothing was sent.
#[derive(Debug)]
pub struct QtLineEditSetsText;
impl std::fmt::Display for QtLineEditSetsText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "Qt applies an accessibility write to a single-line field as setText, which skips \
             the field's validator and input mask",
        )
    }
}
impl std::error::Error for QtLineEditSetsText {}

/// Toolkits can queue work after accepting an accessibility action.
/// Observe a paint of this window or an owned structural change. Neither
/// counts as proof of delivery. Unobservable renderer work retains the
/// previous bounded grace, including on non-X11 desktops.
fn before_action() -> Option<cua_driver_core::desktop_state::DesktopSnapshot> {
    use cua_driver_core::desktop_state::{desktop, DesktopMode};
    (!DesktopMode::foreground()).then(|| desktop().snapshot())
}

async fn after_action(before: Option<cua_driver_core::desktop_state::DesktopSnapshot>) {
    let Some(before) = before else {
        return;
    };
    use cua_driver_core::desktop_state::{desktop, Dispatch};
    let target = Dispatch::current().target();
    let end = std::time::Instant::now() + Duration::from_millis(50);
    loop {
        let current = desktop().snapshot();
        let now = std::time::Instant::now();
        if now >= end || desktop().reaction_since(before, target, end) {
            break;
        }
        desktop().changed_since(current, end - now).await;
    }
}

/// Send one AT-SPI request that changes the application, bounded by the
/// operation deadline. Once the request is polled it may have reached the
/// application, so an error reply or a missing answer is
/// [`InputMayHaveLanded`], never a plain failure to route around.
async fn send_input<T, E: std::fmt::Display>(
    req: crate::input::Request<'_>,
    request: &str,
    call: impl std::future::Future<Output = std::result::Result<T, E>>,
) -> Result<T> {
    req.admit(|| ())?;
    match tokio::time::timeout(remaining_budget(), call).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(InputMayHaveLanded(format!("{request} failed: {error}")).into()),
        Err(_) => Err(InputMayHaveLanded(format!("{request} did not answer in time")).into()),
    }
}

/// Send `doAction(index)`. `Some(accepted)` is the toolkit's answer and `None`
/// an unanswered call (dispatched, outcome unknown). An error reply is
/// [`InputMayHaveLanded`]: the toolkit may have run the action before failing.
///
/// The app's pid is looked up before the action is sent (refusing to send
/// unheld if the daemon cannot identify the owner). For GTK 3 apps using the
/// ATK bridge, the hold is armed *before* dispatching `doAction`, with a `Drop`
/// guard that starts the single queued `GetState` probe once the call finishes
/// or is cancelled mid-await by an outer backstop.
async fn do_action(
    req: crate::input::Request<'_>,
    ap: &atspi::proxy::action::ActionProxy<'_>,
    index: i32,
) -> Result<Option<bool>> {
    req.admit(|| ())?;
    if remaining_budget().is_zero() {
        return Ok(None);
    }
    let Some(pid) = action_app_pid(ap).await else {
        return Err(anyhow!(
            "could not resolve pid for AT-SPI target {}; refusing to send doAction unheld",
            ap.inner().destination()
        ));
    };
    if remaining_budget().is_zero() {
        return Ok(None);
    }
    let hold = is_gtk3_process(pid).then(|| {
        ActionHoldGuard::arm(
            pid,
            HoldProbe::Dbus {
                conn: ap.inner().connection().clone(),
                bus: ap.inner().destination().to_string(),
                path: ap.inner().path().to_string(),
            },
        )
    });
    req.admit(|| ())?;
    let sent = call(ap.do_action(index)).await;
    drop(hold);
    match sent {
        Some(Ok(accepted)) => Ok(Some(accepted)),
        Some(Err(error)) => Err(InputMayHaveLanded(format!("doAction failed: {error}")).into()),
        None => Ok(None),
    }
}

/// GTK 3's ATK bridge answers `doAction` and then runs the action inside its
/// D-Bus dispatch. An action that runs a modal dialog (`gtk_dialog_run`)
/// keeps that dispatch open until the dialog closes: the app answers no
/// accessibility call, and the first key event it receives deadlocks it for
/// good in the bridge's key snooper (#7931). A pointer click or closing the
/// dialog's window is still safe and ends the hold.
const ACTION_HOLD_CAP: Duration = Duration::from_secs(60 * 60);

/// How long the pid lookup before an action may take. It goes to the bus
/// daemon, not the app, and has its own bound so that an operation budget
/// the action then uses up cannot leave the action's app unheld.
const ACTION_PID_LOOKUP_TIMEOUT: Duration = Duration::from_millis(500);

/// How often a hold rechecks that its app is alive while its probe waits.
const ACTION_HOLD_TICK: Duration = Duration::from_secs(1);

/// The pause before the next probe when the bus refused or lost the last one.
const ACTION_PROBE_BACKOFF: Duration = Duration::from_secs(2);

/// Maximum bytes read from `/proc/<pid>/maps` when checking for GTK 3.
const ACTION_HOLD_MAX_MAPS: u64 = 8 << 20;

fn exe_is_non_gtk3_browser(pid: u32) -> bool {
    let Some(name) = std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .and_then(|path| {
            path.file_name()
                .map(|file| file.to_string_lossy().into_owned())
        })
    else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    let base = lower.strip_suffix(" (deleted)").unwrap_or(&lower);
    matches!(
        base,
        "chrome"
            | "chromium"
            | "chromium-browser"
            | "electron"
            | "code"
            | "code-insiders"
            | "brave"
            | "msedge"
            | "vivaldi-bin"
            | "firefox"
            | "firefox-bin"
            | "firefox-esr"
            | "librewolf"
    )
}

/// True when `/proc/<pid>/maps` indicates a GTK 3 process using the ATK bridge,
/// excluding GTK 4, Qt (even with the GTK 3 platform theme), Chromium/Electron,
/// and Firefox so non-GTK3 toolkits pay no post-action hold cost or false key
/// refusals.
fn maps_indicate_gtk3_atk(maps: &str) -> bool {
    maps.contains("libgtk-3.so")
        && maps.contains("libatk-bridge-2.0.so")
        && !maps.contains("libgtk-4.so")
        && !maps.contains("libQt5Gui")
        && !maps.contains("libQt6Gui")
        && !maps.contains("libcef.so")
        && !maps.contains("libelectron")
        && !maps.contains("libxul.so")
}

fn is_gtk3_process(pid: u32) -> bool {
    use std::io::Read;
    if exe_is_non_gtk3_browser(pid) {
        return false;
    }
    let Ok(file) = std::fs::File::open(format!("/proc/{pid}/maps")) else {
        return false;
    };
    let mut maps = String::new();
    if file
        .take(ACTION_HOLD_MAX_MAPS)
        .read_to_string(&mut maps)
        .is_err()
    {
        return false;
    }
    maps_indicate_gtk3_atk(&maps)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeStatus {
    /// The app answered the probe, or is gone from the bus.
    Answered,
    /// The target process is no longer live (exited or zombie).
    Exited,
    /// [`ACTION_HOLD_CAP`] elapsed without an answer.
    TimedOut,
    /// A newer action arrived while probing; hand off to probe behind it.
    Superseded,
}

#[cfg(test)]
type ProbeFuture = std::pin::Pin<Box<dyn std::future::Future<Output = ProbeStatus> + Send>>;

enum HoldProbe {
    Dbus {
        conn: atspi::zbus::Connection,
        bus: String,
        path: String,
    },
    #[cfg(test)]
    Custom(Box<dyn FnOnce() -> ProbeFuture + Send>),
}

impl HoldProbe {
    async fn run(self, pid: u32, observed_gen: u64) -> ProbeStatus {
        match self {
            Self::Dbus { conn, bus, path } => {
                hold_until_answered_until(conn, bus, path, pid, move || {
                    is_superseded(pid, observed_gen)
                })
                .await
            }
            #[cfg(test)]
            Self::Custom(probe) => probe().await,
        }
    }
}

struct HeldApp {
    generation: u64,
    in_flight: usize,
    in_flight_tx: tokio::sync::watch::Sender<usize>,
    probe_running: bool,
    target: Option<HoldProbe>,
    done: tokio::sync::watch::Sender<bool>,
    answered: tokio::sync::watch::Receiver<bool>,
}

fn held_apps() -> &'static Mutex<HashMap<u32, HeldApp>> {
    static APPS: OnceLock<Mutex<HashMap<u32, HeldApp>>> = OnceLock::new();
    APPS.get_or_init(Default::default)
}

fn is_superseded(pid: u32, observed_gen: u64) -> bool {
    held_apps()
        .lock()
        .unwrap()
        .get(&pid)
        .is_some_and(|entry| entry.generation != observed_gen)
}

/// Arms an action hold before `doAction` is awaited and starts (or updates)
/// the single per-PID probe worker on drop, including cancellation mid-await.
struct ActionHoldGuard {
    armed: Option<(u32, HoldProbe)>,
}

impl ActionHoldGuard {
    fn arm(pid: u32, probe: HoldProbe) -> Self {
        arm_action_hold(pid);
        Self {
            armed: Some((pid, probe)),
        }
    }
}

impl Drop for ActionHoldGuard {
    fn drop(&mut self) {
        if let Some((pid, probe)) = self.armed.take() {
            finish_action_dispatch(pid, probe);
        }
    }
}

/// The pid of the process that owns the action's bus name, queried directly
/// from `org.freedesktop.DBus` without constructing a property-caching proxy.
async fn action_app_pid(ap: &atspi::proxy::action::ActionProxy<'_>) -> Option<u32> {
    let conn = ap.inner().connection();
    let dest = ap.inner().destination().as_str();
    let lookup = async {
        let reply = conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetConnectionUnixProcessID",
                &(dest,),
            )
            .await?;
        reply.body().deserialize::<u32>()
    };
    match tokio::time::timeout(ACTION_PID_LOOKUP_TIMEOUT, lookup).await {
        Ok(Ok(pid)) => Some(pid),
        Ok(Err(error)) => {
            dlog!("action app pid lookup failed: {error}");
            None
        }
        Err(_) => {
            dlog!("action app pid lookup timed out");
            None
        }
    }
}

/// What one `GetState` probe sent behind an action says about the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeReply {
    /// The app's dispatch answered, or the app is gone from the bus: the
    /// action has returned.
    Answered,
    /// The bus daemon gave up waiting for the app. The probe is no longer
    /// pending anywhere, so the next one can be sent.
    Expired,
    /// The bus refused the probe or the connection failed: the app's state
    /// is unknown. Wait before asking again.
    Unknown,
}

/// Classify a probe reply: `Ok` is an answer, `Err` carries the D-Bus error
/// name when the reply was an error message, `None` for a connection error.
/// Only explicit object-dispatch errors from the app or no-owner bus errors
/// release the hold; daemon timeouts expire the single probe, and all other
/// errors (such as `Disconnected`, `AccessDenied`, `Failed`, `IOError`, or
/// `LimitsExceeded`) stay `Unknown` so the hold is never falsely dropped.
fn probe_reply(reply: std::result::Result<(), Option<&str>>) -> ProbeReply {
    match reply {
        Ok(())
        | Err(Some(
            "org.freedesktop.DBus.Error.UnknownObject"
            | "org.freedesktop.DBus.Error.UnknownMethod"
            | "org.freedesktop.DBus.Error.UnknownInterface"
            | "org.freedesktop.DBus.Error.InvalidArgs"
            | "org.freedesktop.DBus.Error.UnknownProperty"
            | "org.freedesktop.DBus.Error.NameHasNoOwner"
            | "org.freedesktop.DBus.Error.ServiceUnknown",
        )) => ProbeReply::Answered,
        Err(Some(
            "org.freedesktop.DBus.Error.NoReply"
            | "org.freedesktop.DBus.Error.Timeout"
            | "org.freedesktop.DBus.Error.TimedOut",
        )) => ProbeReply::Expired,
        Err(_) => ProbeReply::Unknown,
    }
}

fn probe_error_name(error: &zbus::Error) -> Option<String> {
    match error {
        zbus::Error::MethodError(name, _, _) => Some(name.to_string()),
        zbus::Error::FDO(error) => Some(zbus::DBusError::name(&**error).to_string()),
        _ => None,
    }
}

#[cfg(test)]
async fn hold_until_answered(
    conn: atspi::zbus::Connection,
    bus: String,
    path: String,
    pid: u32,
) -> ProbeStatus {
    hold_until_answered_until(conn, bus, path, pid, || false).await
}

/// Resolve once a `GetState` call queued behind the action is answered, the
/// app exits, [`ACTION_HOLD_CAP`] passes, or `superseded()` becomes true after
/// the current in-flight probe completes. One probe is in flight at a time:
/// a probe dropped on a timeout would still sit in the wedged app's queue,
/// and hundreds of them would hit the daemon's pending-reply limit.
async fn hold_until_answered_until(
    conn: atspi::zbus::Connection,
    bus: String,
    path: String,
    pid: u32,
    superseded: impl Fn() -> bool,
) -> ProbeStatus {
    let started = std::time::Instant::now();
    let check_alive = || -> Option<ProbeStatus> {
        if !crate::proc_fs::is_process_live(pid) {
            return Some(ProbeStatus::Exited);
        }
        if started.elapsed() >= ACTION_HOLD_CAP {
            return Some(ProbeStatus::TimedOut);
        }
        None
    };
    loop {
        if let Some(status) = check_alive() {
            return status;
        }
        if superseded() {
            return ProbeStatus::Superseded;
        }
        let probe = conn.call_method(
            Some(bus.as_str()),
            path.as_str(),
            Some("org.a11y.atspi.Accessible"),
            "GetState",
            &(),
        );
        tokio::pin!(probe);
        let mut tick = tokio::time::interval(ACTION_HOLD_TICK);
        tick.tick().await;
        let reply = loop {
            tokio::select! {
                reply = &mut probe => break reply,
                _ = tick.tick() => {
                    if let Some(status) = check_alive() {
                        return status;
                    }
                }
            }
        };
        let verdict = match &reply {
            Ok(_) => probe_reply(Ok(())),
            Err(error) => probe_reply(Err(probe_error_name(error).as_deref())),
        };
        match verdict {
            ProbeReply::Answered => return ProbeStatus::Answered,
            ProbeReply::Expired => {
                if superseded() {
                    return ProbeStatus::Superseded;
                }
            }
            ProbeReply::Unknown => {
                dlog!(
                    "action hold probe for pid {pid} inconclusive: {:?}",
                    reply.err()
                );
                tokio::time::sleep(ACTION_PROBE_BACKOFF).await;
                if superseded() {
                    return ProbeStatus::Superseded;
                }
            }
        }
    }
}

fn arm_action_hold(pid: u32) {
    let mut apps = held_apps().lock().unwrap();
    if let Some(entry) = apps.get_mut(&pid) {
        entry.generation = entry.generation.wrapping_add(1);
        entry.in_flight += 1;
        let _ = entry.in_flight_tx.send_replace(entry.in_flight);
    } else {
        let (in_flight_tx, _) = tokio::sync::watch::channel(1usize);
        let (done, answered) = tokio::sync::watch::channel(false);
        apps.insert(
            pid,
            HeldApp {
                generation: 1,
                in_flight: 1,
                in_flight_tx,
                probe_running: false,
                target: None,
                done,
                answered,
            },
        );
    }
}

fn finish_action_dispatch(pid: u32, probe: HoldProbe) {
    let should_spawn = {
        let mut apps = held_apps().lock().unwrap();
        let Some(entry) = apps.get_mut(&pid) else {
            return;
        };
        entry.in_flight = entry.in_flight.saturating_sub(1);
        let _ = entry.in_flight_tx.send_replace(entry.in_flight);
        entry.target = Some(probe);
        if entry.in_flight == 0 && !entry.probe_running {
            entry.probe_running = true;
            true
        } else {
            false
        }
    };
    if should_spawn {
        runtime().spawn(run_hold_worker(pid));
    }
}

/// Strictly one worker task per held `pid`. Runs the latest queued probe once
/// no `doAction` is in flight, coalescing repeated actions without spawning
/// concurrent probe loops, and releases the hold only when the generation is
/// still unchanged (or the process exited) with no action in flight.
async fn run_hold_worker(pid: u32) {
    loop {
        let step = {
            let mut apps = held_apps().lock().unwrap();
            let Some(entry) = apps.get_mut(&pid) else {
                return;
            };
            if entry.in_flight > 0 {
                Err(entry.in_flight_tx.subscribe())
            } else if let Some(probe) = entry.target.take() {
                Ok((entry.generation, probe))
            } else {
                if let Some(removed) = apps.remove(&pid) {
                    let _ = removed.done.send(true);
                }
                return;
            }
        };
        let (observed_gen, probe) = match step {
            Ok(pair) => pair,
            Err(mut in_flight_rx) => {
                if in_flight_rx.wait_for(|&count| count == 0).await.is_err() {
                    return;
                }
                continue;
            }
        };
        let status = probe.run(pid, observed_gen).await;
        let done = {
            let mut apps = held_apps().lock().unwrap();
            let Some(entry) = apps.get_mut(&pid) else {
                return;
            };
            if entry.in_flight == 0
                && (entry.generation == observed_gen || matches!(status, ProbeStatus::Exited))
            {
                apps.remove(&pid).map(|removed| removed.done)
            } else {
                None
            }
        };
        if let Some(done) = done {
            let _ = done.send(true);
            return;
        }
    }
}

#[cfg(test)]
pub(crate) fn hold_app(pid: u32, probe: impl std::future::Future<Output = ()> + Send + 'static) {
    arm_action_hold(pid);
    finish_action_dispatch(
        pid,
        HoldProbe::Custom(Box::new(move || {
            Box::pin(async move {
                probe.await;
                ProbeStatus::Answered
            })
        })),
    );
}

/// True when any app currently has an active element-action hold (non-waiting).
pub fn has_held_apps() -> bool {
    !held_apps().lock().unwrap().is_empty()
}

/// True when `pid` currently has an active element-action hold (non-waiting).
pub fn is_app_held(pid: u32) -> bool {
    held_apps().lock().unwrap().contains_key(&pid)
}

/// True when an element action sent to `pid` has not returned after `wait`:
/// the app is most likely running a dialog inside that action.
pub async fn action_still_running(pid: u32, wait: Duration) -> bool {
    let Some(mut answered) = held_apps()
        .lock()
        .unwrap()
        .get(&pid)
        .map(|entry| entry.answered.clone())
    else {
        return false;
    };
    let returned = tokio::time::timeout(wait, answered.wait_for(|done| *done))
        .await
        .is_ok();
    !returned
}

/// The pids whose element action has still not returned after `wait`.
pub async fn apps_still_running_action(wait: Duration) -> Vec<u32> {
    let held: Vec<u32> = held_apps().lock().unwrap().keys().copied().collect();
    let deadline = tokio::time::Instant::now() + wait;
    let mut running = Vec::new();
    for pid in held {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if action_still_running(pid, left).await {
            running.push(pid);
        }
    }
    running
}

#[cfg(test)]
pub(crate) mod input_dispatch_tests {
    use super::{
        accessible_role_name, bounded_for, do_action, run_menu_command, runtime,
        write_editable_text, InputMayHaveLanded,
    };
    use std::io::BufRead;
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    const SERVICE: &str = "org.cua.FakeAccessible";
    const PATH: &str = "/org/a11y/atspi/accessible/1";

    pub(crate) struct PrivateBus {
        daemon: Child,
        _socket_dir: tempfile::TempDir,
    }
    impl Drop for PrivateBus {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
        }
    }

    /// A field whose toolkit answers by the text it is given. Every call that
    /// reaches it is logged: that log is what the user would see typed.
    struct Field(Arc<Mutex<Vec<String>>>);
    #[zbus::interface(name = "org.a11y.atspi.EditableText")]
    impl Field {
        async fn insert_text(
            &self,
            _position: i32,
            text: &str,
            _length: i32,
        ) -> zbus::fdo::Result<bool> {
            self.0.lock().unwrap().push(format!("insert:{text}"));
            match text {
                "raises" => Err(zbus::fdo::Error::Failed("raised after inserting".into())),
                "stalls" => {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    Ok(true)
                }
                "declined" => Ok(false),
                _ => Ok(true),
            }
        }
        fn set_text_contents(&self, new_contents: &str) -> bool {
            self.0.lock().unwrap().push(format!("set:{new_contents}"));
            true
        }
    }

    /// Action 0 runs, action 1 is declined, any other runs and then raises.
    struct Button(Arc<Mutex<Vec<String>>>);
    #[zbus::interface(name = "org.a11y.atspi.Action")]
    impl Button {
        #[zbus(property, name = "NActions")]
        fn n_actions(&self) -> i32 {
            1
        }
        fn get_name(&self, _index: i32) -> String {
            "press".into()
        }
        fn do_action(&self, index: i32) -> zbus::fdo::Result<bool> {
            self.0.lock().unwrap().push(format!("action:{index}"));
            match index {
                0 => Ok(true),
                1 => Ok(false),
                _ => Err(zbus::fdo::Error::Failed("raised after acting".into())),
            }
        }
    }

    /// Passive labels, one per `doAction` behavior, under [`LABELS`].
    const LABELS: &str = "/org/a11y/atspi/accessible/label";
    const LABEL_REPLIES: [&str; 4] = ["acts", "declines", "raises", "stalls"];

    struct ClickTarget(&'static str);
    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl ClickTarget {
        fn get_role_name(&self) -> String {
            self.0.into()
        }
        fn get_interfaces(&self) -> Vec<String> {
            vec![
                "org.a11y.atspi.Accessible".into(),
                "org.a11y.atspi.Action".into(),
            ]
        }
        #[zbus(property)]
        fn name(&self) -> String {
            self.0.into()
        }
    }

    /// An AccessKit-style accessible: `GetRole` is implemented, `GetRoleName`
    /// is not.
    const GET_ROLE_ONLY: &str = "/org/a11y/atspi/accessible/get_role_only";

    struct GetRoleOnly;
    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl GetRoleOnly {
        fn get_role(&self) -> u32 {
            atspi::Role::Button as u32
        }
    }

    /// The label's one action, `click`, answers as `reply` says.
    struct LabelAction {
        reply: &'static str,
        log: Arc<Mutex<Vec<String>>>,
    }
    #[zbus::interface(name = "org.a11y.atspi.Action")]
    impl LabelAction {
        #[zbus(property, name = "NActions")]
        fn n_actions(&self) -> i32 {
            1
        }
        fn get_name(&self, _index: i32) -> String {
            "click".into()
        }
        async fn do_action(&self, _index: i32) -> zbus::fdo::Result<bool> {
            self.log
                .lock()
                .unwrap()
                .push(format!("label:{}", self.reply));
            match self.reply {
                "declines" => Ok(false),
                "raises" => Err(zbus::fdo::Error::Failed("raised after acting".into())),
                "stalls" => {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    Ok(true)
                }
                _ => Ok(true),
            }
        }
    }

    /// A private session bus and its address. `None` when dbus-daemon is
    /// missing.
    pub(crate) fn private_bus() -> Option<(PrivateBus, String)> {
        // An explicit config: a sandbox (Nix) has no session.conf.
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("bus.conf");
        std::fs::write(
            &config,
            format!(
                "<busconfig><type>session</type>\
                 <listen>unix:dir={}</listen><auth>EXTERNAL</auth>\
                 <policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/>\
                 <allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>",
                dir.path().display()
            ),
        )
        .unwrap();
        let spawned = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .spawn();
        let mut bus = match spawned {
            Ok(daemon) => PrivateBus {
                daemon,
                _socket_dir: dir,
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("skipping: dbus-daemon is not installed");
                return None;
            }
            Err(error) => panic!("private test bus: {error}"),
        };
        let mut address = String::new();
        std::io::BufReader::new(bus.daemon.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        let address = address.trim().to_owned();
        assert!(!address.is_empty(), "dbus-daemon printed no address");
        Some((bus, address))
    }

    /// A private session bus with a fake accessible serving `Field` and
    /// `Button`, and the [`LABELS`], plus a client connection. `None` when
    /// dbus-daemon is missing.
    fn fake_accessible(
        log: Arc<Mutex<Vec<String>>>,
    ) -> Option<(PrivateBus, zbus::Connection, zbus::Connection)> {
        let (bus, address) = private_bus()?;
        // Built on the AT-SPI runtime, so its worker serves the fake while a
        // test thread blocks on that runtime.
        let (service, client) = runtime().block_on(async {
            let mut service = zbus::connection::Builder::address(address.as_str())
                .unwrap()
                .name(SERVICE)
                .unwrap()
                .serve_at(PATH, Field(log.clone()))
                .unwrap()
                .serve_at(PATH, Button(log.clone()))
                .unwrap();
            for reply in LABEL_REPLIES {
                let path = format!("{LABELS}/{reply}");
                service = service
                    .serve_at(path.clone(), ClickTarget("label"))
                    .unwrap()
                    .serve_at(
                        path,
                        LabelAction {
                            reply,
                            log: log.clone(),
                        },
                    )
                    .unwrap();
            }
            let service = service
                .serve_at(GET_ROLE_ONLY, GetRoleOnly)
                .unwrap()
                .build()
                .await
                .unwrap();
            let client = zbus::connection::Builder::address(address.as_str())
                .unwrap()
                .build()
                .await
                .unwrap();
            (service, client)
        });
        Some((bus, service, client))
    }

    /// A write that shows up only after the field announced it, and a popup
    /// elsewhere in the same application.
    #[test]
    fn a_change_is_waited_for_on_the_object_or_the_app_that_announces_it() {
        let Some((_bus, service, client)) = fake_accessible(Arc::default()) else {
            return;
        };
        runtime().block_on(async {
            const HOUR: Duration = Duration::from_secs(3600);
            const BRIEF: Duration = Duration::from_millis(30);
            let object = super::ObjectRef {
                bus: service.unique_name().unwrap().to_string(),
                path: PATH.into(),
            };
            let announce = async |path: &str| {
                let args = ("insert", 0, 1, "x");
                let interface = "org.a11y.atspi.Event.Object";
                let sent = service.emit_signal(None::<&str>, path, interface, "TextChanged", &args);
                sent.await.unwrap();
            };
            for (mut changes, app_wide) in [
                (super::Changes::of(&object), false),
                (super::Changes::of_app(&object), true),
            ] {
                // The first pause only subscribes: read again at once.
                let started = std::time::Instant::now();
                changes.pause_on(&client, HOUR, HOUR).await;
                let signals = changes.signals.as_mut().unwrap().as_mut().unwrap();
                assert!(!signals.next(BRIEF).await);
                let (noticed, ()) = tokio::join!(signals.next(HOUR), announce(PATH));
                assert!(noticed);
                let (noticed, ()) = tokio::join!(signals.next(BRIEF * 10), announce("/popup"));
                assert_eq!(noticed, app_wide);
                assert!(started.elapsed() < Duration::from_secs(60));
            }
        });
    }

    struct Container(i32, Arc<Mutex<Vec<String>>>);

    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl Container {
        #[zbus(property)]
        fn child_count(&self) -> i32 {
            self.0
        }

        fn get_children(&self) -> Vec<(String, zbus::zvariant::OwnedObjectPath)> {
            self.1.lock().unwrap().push(self.0.to_string());
            vec![(SERVICE.into(), PATH.try_into().unwrap())]
        }
    }

    #[test]
    fn point_lookups_never_request_every_cell_of_a_sheet() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let Some((_bus, service, client)) = fake_accessible(log.clone()) else {
            return;
        };
        runtime().block_on(async {
            for (i, count) in [1, 0, -1, super::CHILD_ENUMERATION_CAP as i32 + 1, i32::MAX]
                .into_iter()
                .enumerate()
            {
                let parent = super::RawObjectRef {
                    name: SERVICE.into(),
                    path: format!("{PATH}/table{i}"),
                };
                service
                    .object_server()
                    .at(parent.path.as_str(), Container(count, log.clone()))
                    .await
                    .unwrap();
                let children = super::hit_children(&client, &parent).await;
                assert_eq!(children.map(|v| v.len()), (count == 1).then_some(1));
            }
        });
        assert_eq!(*log.lock().unwrap(), ["1"]);
    }

    #[test]
    fn role_name_falls_back_to_get_role() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let Some((_bus, _service, client)) = fake_accessible(log) else {
            return;
        };
        let role = runtime().block_on(async {
            let acc = atspi::proxy::accessible::AccessibleProxy::builder(&client)
                .destination(SERVICE)
                .unwrap()
                .path(GET_ROLE_ONLY)
                .unwrap()
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await
                .unwrap();
            accessible_role_name(&acc).await
        });
        assert_eq!(role.unwrap().unwrap(), atspi::Role::Button.name());
    }

    #[test]
    fn a_frame_handle_survives_reordering_but_never_selects_another_registration() {
        use super::{registration_frame, registration_window_id, RawObjectRef, ResolvedApp};
        let Some((_bus, _service, client)) = fake_accessible(Default::default()) else {
            return;
        };
        let pid = 123;
        let frame = |bus: &str, path: &str| RawObjectRef {
            name: bus.into(),
            path: path.into(),
        };
        let make_app = |bus: &'static str| ResolvedApp {
            app: runtime()
                .block_on(
                    atspi::proxy::accessible::AccessibleProxy::builder(&client)
                        .destination(bus)
                        .unwrap()
                        .path(PATH)
                        .unwrap()
                        .cache_properties(zbus::proxy::CacheProperties::No)
                        .build(),
                )
                .unwrap(),
            children: Some(vec![frame(bus, PATH), frame(bus, GET_ROLE_ONLY)]),
            scoped_frame: None,
        };
        let mut apps = [make_app(":1.21"), make_app(":1.22")];
        let id = registration_window_id(pid, ":1.21", &frame(":1.21", PATH));
        assert!(super::is_registration_window(id));
        assert!(id < 1 << 53);
        assert!(!super::is_registration_window(
            super::accessibility_window_id(pid, 0)
        ));
        for a in 0..2 {
            for b in 0..2 {
                assert_eq!(registration_frame(pid, id, &apps), Some((a, b)));
                assert_eq!(registration_frame(pid + 1, id, &apps), None);
                apps[a].children.as_mut().unwrap().reverse();
            }
            apps.reverse();
        }
        assert_eq!(registration_frame(pid, id, &apps[1..]), None);
        apps[1] = make_app(":1.21");
        assert_eq!(registration_frame(pid, id, &apps), None);
    }

    fn landed(error: &anyhow::Error) -> bool {
        error.is::<InputMayHaveLanded>()
    }

    #[test]
    fn a_sent_write_or_action_that_fails_is_never_sent_again() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let Some((_bus, _service, client)) = fake_accessible(log.clone()) else {
            return;
        };
        let field = runtime().block_on(async {
            atspi::proxy::editable_text::EditableTextProxy::builder(&client)
                .destination(SERVICE)
                .unwrap()
                .path(PATH)
                .unwrap()
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await
                .unwrap()
        });
        let button = runtime().block_on(async {
            atspi::proxy::action::ActionProxy::builder(&client)
                .destination(SERVICE)
                .unwrap()
                .path(PATH)
                .unwrap()
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await
                .unwrap()
        });
        let write = |text: &str, budget: Duration| {
            bounded_for(
                budget,
                write_editable_text(
                    crate::input::Request::default(),
                    &field,
                    0,
                    text,
                    text.chars().count() as i32,
                ),
                || Err(anyhow::anyhow!("operation backstop")),
            )
        };
        let take = || std::mem::take(&mut *log.lock().unwrap());

        // Answered writes keep their rungs: an insert, or a declined insert
        // followed by SetTextContents.
        assert!(write("typed", Duration::from_secs(3)).unwrap());
        assert_eq!(take(), ["insert:typed"]);
        assert!(write("declined", Duration::from_secs(3)).unwrap());
        assert_eq!(take(), ["insert:declined", "set:declined"]);

        // An insert that raised may have written: the field gets it once.
        let raised = write("raises", Duration::from_secs(3)).unwrap_err();
        assert!(landed(&raised), "{raised:#}");
        assert_eq!(take(), ["insert:raises"]);

        // Same for an insert that never answers within the budget.
        let stalled = write("stalls", Duration::from_millis(300)).unwrap_err();
        assert!(landed(&stalled), "{stalled:#}");
        assert!(
            stalled.to_string().contains("did not answer"),
            "{stalled:#}"
        );
        assert_eq!(take(), ["insert:stalls"]);

        // doAction: the toolkit's answer is kept; an error reply may have
        // acted.
        let act = |index: i32| {
            bounded_for(
                Duration::from_secs(3),
                do_action(crate::input::Request::default(), &button, index),
                || Err(anyhow::anyhow!("operation backstop")),
            )
        };
        assert_eq!(act(0).unwrap(), Some(true));
        assert_eq!(act(1).unwrap(), Some(false));
        let raised = act(2).unwrap_err();
        assert!(landed(&raised), "{raised:#}");
        assert!(crate::atspi::input_may_have_landed(
            &raised.context("context added by a caller")
        ));
        assert_eq!(take(), ["action:0", "action:1", "action:2"]);
    }

    /// A GTK 3 app running a modal dialog inside an action: the bus daemon
    /// answers each `GetState` for it with the next of `errors`, then the app
    /// answers once the dialog closes.
    struct ModalApp {
        errors: Mutex<Vec<zbus::fdo::Error>>,
        dialog_closed: Arc<tokio::sync::Notify>,
        third_call: Arc<tokio::sync::Notify>,
        calls: Arc<Mutex<usize>>,
    }
    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl ModalApp {
        async fn get_state(&self) -> zbus::fdo::Result<Vec<u32>> {
            let call_no = {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                *calls
            };
            let error = self.errors.lock().unwrap().pop();
            if let Some(error) = error {
                return Err(error);
            }
            if call_no == 3 {
                self.third_call.notify_one();
            }
            self.dialog_closed.notified().await;
            Ok(vec![0, 0])
        }
    }

    #[test]
    fn a_hold_outlasts_bus_timeouts_and_limits_and_ends_when_the_app_answers() {
        let Some((_bus, service, client)) = fake_accessible(Arc::default()) else {
            return;
        };
        let dialog_closed = Arc::new(tokio::sync::Notify::new());
        let third_call = Arc::new(tokio::sync::Notify::new());
        let calls = Arc::new(Mutex::new(0));
        let path = format!("{PATH}/modal");
        runtime()
            .block_on(service.object_server().at(
                path.as_str(),
                ModalApp {
                    errors: Mutex::new(vec![
                        zbus::fdo::Error::LimitsExceeded("too many pending replies".into()),
                        zbus::fdo::Error::NoReply("no reply within the timeout".into()),
                    ]),
                    dialog_closed: dialog_closed.clone(),
                    third_call: third_call.clone(),
                    calls: calls.clone(),
                },
            ))
            .unwrap();
        let hold = runtime().spawn(super::hold_until_answered(
            client.clone(),
            SERVICE.into(),
            path,
            std::process::id(),
        ));
        // NoReply sends the next probe at once; LimitsExceeded waits out the
        // backoff first. Neither ends the hold.
        runtime()
            .block_on(async {
                tokio::time::timeout(
                    super::ACTION_PROBE_BACKOFF + Duration::from_secs(10),
                    third_call.notified(),
                )
                .await
            })
            .expect("third probe arrived after NoReply and LimitsExceeded backoff");
        assert!(!hold.is_finished(), "a bus error released the hold");
        assert_eq!(*calls.lock().unwrap(), 3, "one probe at a time");

        dialog_closed.notify_one();
        let status = runtime()
            .block_on(async { tokio::time::timeout(Duration::from_secs(10), hold).await })
            .expect("the app's answer released the hold")
            .unwrap();
        assert_eq!(status, super::ProbeStatus::Answered);
        assert_eq!(*calls.lock().unwrap(), 3);
    }

    #[test]
    fn an_action_that_uses_up_the_budget_still_finds_its_app() {
        let Some((_bus, _service, client)) = fake_accessible(Arc::default()) else {
            return;
        };
        let button = runtime().block_on(async {
            atspi::proxy::action::ActionProxy::builder(&client)
                .destination(SERVICE)
                .unwrap()
                .path(PATH)
                .unwrap()
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await
                .unwrap()
        });
        let pid = bounded_for(
            Duration::ZERO,
            async { Ok(super::action_app_pid(&button).await) },
            || Err(anyhow::anyhow!("operation backstop")),
        );
        assert_eq!(pid.unwrap(), Some(std::process::id()));
    }

    #[test]
    fn a_menu_command_that_was_sent_is_never_refused() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let Some((_bus, _service, client)) = fake_accessible(log.clone()) else {
            return;
        };
        let action_at = |path: String| {
            runtime().block_on(async {
                atspi::proxy::action::ActionProxy::builder(&client)
                    .destination(SERVICE)
                    .unwrap()
                    .path(path)
                    .unwrap()
                    .cache_properties(zbus::proxy::CacheProperties::No)
                    .build()
                    .await
                    .unwrap()
            })
        };
        let button = action_at(PATH.into());
        let stalling = action_at(format!("{LABELS}/stalls"));
        let run = |action: &atspi::proxy::action::ActionProxy<'_>, index: i32| {
            bounded_for(
                Duration::from_millis(600),
                run_menu_command(action, index, 2),
                || Err(anyhow::anyhow!("operation backstop")),
            )
        };

        assert!(run(&button, 0).unwrap(), "an accepted command answered");
        // A command that opens a dialog answers once it closes: it was sent,
        // so it is not refused.
        assert!(!run(&stalling, 0).unwrap());
        // An error reply may follow the command.
        assert!(landed(&run(&button, 2).unwrap_err()));
        // Only a declined command is refused.
        let declined = run(&button, 1).unwrap_err();
        assert!(!landed(&declined));
        assert!(declined.to_string().contains("rejected"), "{declined:#}");
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            ["action:0", "label:stalls", "action:2", "action:1"]
        );
    }

    async fn hit_node(client: &zbus::Connection, path: String) -> super::HitNode<'_> {
        let acc = super::AccessibleProxy::builder(client)
            .destination(SERVICE)
            .unwrap()
            .path(path.clone())
            .unwrap()
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .unwrap();
        super::HitNode {
            acc,
            oref: super::RawObjectRef {
                name: SERVICE.into(),
                path,
            },
        }
    }

    #[test]
    fn at_point_never_presses_focus_taking_controls() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let Some((_bus, service, client)) = fake_accessible(log.clone()) else {
            return;
        };
        runtime().block_on(async {
            for (i, role) in [
                "combo box",
                "entry",
                "text",
                "spin button",
                "table cell",
                "push button",
            ]
            .into_iter()
            .enumerate()
            {
                let path = format!("{PATH}/target{i}");
                let server = service.object_server();
                server.at(path.as_str(), ClickTarget(role)).await.unwrap();
                server.at(path.as_str(), Button(log.clone())).await.unwrap();
                let chain = [hit_node(&client, path).await];
                let hit = super::actuate_chain(crate::input::Request::default(), &chain, 380, 72)
                    .await
                    .unwrap();
                let sent = std::mem::take(&mut *log.lock().unwrap());
                if role == "push button" {
                    assert_eq!(hit.unwrap().action, "press");
                    assert_eq!(sent, ["action:0"]);
                } else {
                    assert!(hit.is_none(), "{role}");
                    assert!(sent.is_empty(), "{role}: {sent:?}");
                }
            }
        });
    }

    #[test]
    fn a_passive_hit_that_was_sent_never_reaches_the_full_walk() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let Some((_bus, _service, client)) = fake_accessible(log.clone()) else {
            return;
        };
        // One at-point click on a label: the GetAccessibleAtPoint tier fires
        // it, then the tier decision says whether the full walk runs.
        let click = |reply: &str| {
            let path = format!("{LABELS}/{reply}");
            let chain = [runtime().block_on(hit_node(&client, path))];
            let live = bounded_for(
                Duration::from_millis(600),
                super::actuate_chain(crate::input::Request::default(), &chain, 1, 1),
                || Ok(None),
            );
            let mut walked = false;
            let outcome = crate::atspi::walk_unless_fired(live, || {
                walked = true;
                Ok(None)
            });
            (outcome, walked, std::mem::take(&mut *log.lock().unwrap()))
        };

        // A doAction that does not answer was dispatched: a hit, so the
        // full walk, which would send it again, never runs.
        let (outcome, walked, sent) = click("stalls");
        let hit = outcome
            .unwrap()
            .expect("an unanswered passive action is a hit");
        assert_eq!((hit.action.as_str(), hit.role.as_str()), ("click", "label"));
        assert!(!walked, "the full walk ran after a dispatched action");
        assert_eq!(sent, ["label:stalls"]);

        // Same for an accepted action, and for an error reply, which may
        // have acted.
        let (outcome, walked, sent) = click("acts");
        assert!(outcome.unwrap().is_some());
        assert!(!walked);
        assert_eq!(sent, ["label:acts"]);
        let (outcome, walked, sent) = click("raises");
        assert!(landed(&outcome.unwrap_err()));
        assert!(!walked);
        assert_eq!(sent, ["label:raises"]);

        // Only a declined action fired nothing: the full walk runs.
        let (outcome, walked, sent) = click("declines");
        assert!(outcome.unwrap().is_none());
        assert!(
            walked,
            "a declined action must leave the point to the next tier"
        );
        assert_eq!(sent, ["label:declines"]);
    }
}

/// Open a cached accessible and prove it is still alive (one role read).
async fn live_accessible<'a>(
    conn: &'a AccessibilityConnection,
    object_ref: &ObjectRef,
) -> Result<(AccessibleProxy<'a>, String)> {
    let acc = match call(accessible_for(conn, &raw_ref(object_ref))).await {
        Some(Ok(acc)) => acc,
        Some(Err(error)) => {
            return Err(CachedElementGone(format!("cached element unreachable: {error}")).into())
        }
        None => return Err(anyhow!("cached element did not answer in time")),
    };
    let role = match accessible_role_name(&acc).await {
        Some(Ok(role)) => role,
        Some(Err(error)) => {
            return Err(CachedElementGone(format!("cached element is gone: {error}")).into())
        }
        None => return Err(anyhow!("cached element did not answer in time")),
    };
    Ok((acc, role))
}

/// [`perform_action`] on the exact object a snapshot observed. A stale
/// target yields [`CachedElementGone`], never a retry by live index.
/// [`InputMayHaveLanded`]: the action was sent and must not be repeated.
pub fn perform_action_observed(
    req: crate::input::Request<'_>,
    element: &super::snapshot::CachedElement,
) -> Result<(String, bool, bool)> {
    let object_ref = element.object()?;
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (acc, role) = live_accessible(conn, object_ref).await?;
            // Both token and pixel clicks chose this route using the snapshot.
            // A reused object path must not turn a safe press into a focus grab.
            if is_focus_taking_role(&role) && !is_focus_taking_role(&element.role) {
                return Err(CachedElementGone(format!("element changed role to {role}")).into());
            }
            let proxies = acc
                .proxies()
                .await
                .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?;
            let ap = proxies
                .action()
                .await
                .map_err(|e| anyhow!("Action unavailable: {e}"))?;
            let actions = action_names(&ap).await;
            let suspected_noop = actions.is_empty() || is_passive_role(&role);
            let chosen = activation_index(&role, &actions)
                .ok_or_else(|| anyhow!("element does not advertise a safe activation action"))?;
            // See `perform_action`'s `unacknowledged`: an unanswered doAction
            // is unknown, not dispatched-implies-success, and must not be
            // folded into `rejected`/`suspected_noop` (which would claim the
            // toolkit declined it) nor silently reported as a plain success.
            let mut unacknowledged = false;
            let before = before_action();
            let rejected = match do_action(req, &ap, chosen as i32).await? {
                Some(accepted) => !accepted,
                // The request was delivered; a GTK item whose action opens a
                // dialog (nested main loop) only replies once that dialog
                // closes. Treat the timeout as dispatched-but-unconfirmed:
                // falling back to another route would fire the item twice.
                None => {
                    dlog!("doAction dispatched but not acknowledged in time");
                    unacknowledged = true;
                    false
                }
            };
            if !unacknowledged && !rejected {
                after_action(before).await;
            }
            Ok((
                actions.get(chosen).cloned().unwrap_or_default(),
                suspected_noop || rejected,
                unacknowledged,
            ))
        },
        || Err(anyhow!("perform_action (cached element) timed out")),
    )
}

/// Screen bounds of a snapshot-cached element identity: one `GetExtents`
/// round-trip, no tree re-walk. `Err` when the object is gone or does not
/// answer within [`REF_ACTION_BUDGET`]; the caller decides whether to re-walk.
/// The X11 origin lookup runs on the caller's (blocking) thread before the
/// runtime is entered, so no synchronous X11 I/O happens under `block_on`.
pub fn element_bounds_ref(
    object_ref: &ObjectRef,
    pid: u32,
    xid: u64,
    in_web_content: bool,
) -> Result<(i32, i32, u32, u32)> {
    if in_web_content {
        return Err(anyhow!(
            "web-content bounds need the document origin; re-walk"
        ));
    }
    if crate::wayland::is_wayland() && crate::wayland::niri::is_session() {
        return Err(anyhow!(
            "niri element bounds need the window's frame size check; re-walk"
        ));
    }
    let (offset, x11_gtk) = window_to_screen_offset_with_x11_gtk(pid, xid, None);
    let on_gnome = exact_wayland_origin_required(xid);
    require_exact_origin(offset, xid, on_gnome)?;
    let coord = if offset.is_some() {
        CoordType::Window
    } else {
        CoordType::Screen
    };
    let display = (!crate::wayland::is_wayland())
        .then(x11_display_size)
        .flatten();
    let origin_attested = native_wayland_origin_attested(pid, xid);
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (acc, _) = live_accessible(conn, object_ref).await?;
            let proxies = match call(acc.proxies()).await {
                Some(Ok(proxies)) => proxies,
                Some(Err(e)) => return Err(anyhow!("interface proxies unavailable: {e}")),
                None => return Err(anyhow!("cached element did not answer in time")),
            };
            let component = match call(proxies.component()).await {
                Some(Ok(component)) => component,
                Some(Err(e)) => return Err(anyhow!("Component unavailable: {e}")),
                None => return Err(anyhow!("cached element did not answer in time")),
            };
            let mutter_surface = if on_gnome {
                let toplevel = toplevel_of(conn, &acc).await;
                mutter_origin(pid, xid, toplevel.as_ref()).await
            } else {
                None
            };
            let offset = mutter_surface.or(offset);
            let origin_attested = origin_attested || mutter_surface.is_some();
            if coord == CoordType::Window {
                if let Some(Ok(raw)) = call(component.get_extents(CoordType::Screen)).await {
                    if screen_answer_overrides_window(raw, display, origin_attested) {
                        return project_screen_extents(raw, (0, 0), None)
                            .ok_or_else(|| anyhow!("cached element reports no on-screen extents"));
                    }
                }
            }
            let extents = match call(component.get_extents(coord)).await {
                Some(Ok(extents)) => extents,
                Some(Err(e)) => return Err(anyhow!("getExtents failed: {e}")),
                None => return Err(anyhow!("getExtents did not answer in time")),
            };
            if coord == CoordType::Screen {
                if let Some(bounds) =
                    recover_collapsed_x11_screen_extents_for_window(&component, pid, xid, extents)
                        .await
                {
                    return Ok(bounds);
                }
            }
            let offset = if let Some(gtk) = x11_gtk {
                match toplevel_of(conn, &acc).await {
                    Some(toplevel) => {
                        resolve_x11_frame_offset(&toplevel, gtk.geometry, gtk.extents, display)
                            .await
                            .map(|resolved| resolved.origin)
                            .or(offset)
                    }
                    None => offset,
                }
            } else {
                offset
            };
            project_screen_extents(extents, offset.unwrap_or((0, 0)), None)
                .ok_or_else(|| anyhow!("cached element reports no on-screen extents"))
        },
        || Err(anyhow!("element_bounds (cached element) timed out")),
    )
}

/// Whether a snapshot-cached element is currently on screen: its own AT-SPI
/// state set carries `Showing` (a GTK menu item whose menu is closed, or a
/// widget on an unmapped notebook page, lacks it even though the object
/// still exists). `Ok(true)` when the toolkit exposes no state set.
pub fn element_showing_ref(object_ref: &ObjectRef) -> Result<bool> {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (acc, _) = live_accessible(conn, object_ref).await?;
            match call(acc.get_state()).await {
                Some(Ok(state)) => Ok(is_showing_state(&state)),
                Some(Err(_)) => Ok(true),
                None => Err(anyhow!("cached element did not answer in time")),
            }
        },
        || Err(anyhow!("element_showing (cached element) timed out")),
    )
}

/// A snapshot-cached element as a control of a security prompt, read now.
pub fn prompt_control_ref(
    object_ref: &ObjectRef,
) -> Result<cua_driver_core::security_prompt::PromptControl> {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (acc, role) = live_accessible(conn, object_ref).await?;
            match call(acc.name()).await {
                Some(Ok(name)) => Ok(cua_driver_core::security_prompt::PromptControl {
                    is_button: matches!(role.as_str(), "push button" | "button"),
                    closes_window: false,
                    label: Some(name),
                }),
                Some(Err(error)) => Err(anyhow!("the element's name is unavailable: {error}")),
                None => Err(anyhow!("cached element did not answer in time")),
            }
        },
        || Err(anyhow!("prompt_control (cached element) timed out")),
    )
}

/// Whether a snapshot-cached element is enabled right now, read from its own
/// state set ([`is_enabled_state`]). `Ok(None)` when the toolkit exposes no
/// state set.
pub fn element_enabled_ref(object_ref: &ObjectRef) -> Result<Option<bool>> {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (acc, _) = live_accessible(conn, object_ref).await?;
            match call(acc.get_state()).await {
                Some(Ok(state)) => Ok(Some(is_enabled_state(&state))),
                Some(Err(_)) => Ok(None),
                None => Err(anyhow!("cached element did not answer in time")),
            }
        },
        || Err(anyhow!("element_enabled (cached element) timed out")),
    )
}

async fn grab_focus(req: crate::input::Request<'_>, acc: &AccessibleProxy<'_>) -> Result<bool> {
    let proxies = acc
        .proxies()
        .await
        .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?;
    let component = proxies
        .component()
        .await
        .map_err(|e| anyhow!("Component interface unavailable: {e}"))?;
    req.admit(|| ())?;
    let accepted = match call(component.grab_focus()).await {
        Some(Ok(focused)) => focused,
        Some(Err(e)) => return Err(anyhow!("Component.GrabFocus failed: {e}")),
        None => return Err(anyhow!("Component.GrabFocus timed out")),
    };
    if !accepted {
        return Ok(false);
    }
    let settle_deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    while tokio::time::Instant::now() < settle_deadline {
        match tokio::time::timeout(Duration::from_millis(100), acc.get_state()).await {
            Ok(Ok(state)) if state.contains(State::Focused) => {
                note_focus_event(
                    acc.inner().destination().as_str(),
                    acc.inner().path().as_str(),
                    true,
                );
                return Ok(true);
            }
            _ => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
    Ok(false)
}

/// [`focus_element`] on a snapshot-cached element identity.
pub fn focus_element_ref(req: crate::input::Request<'_>, object_ref: &ObjectRef) -> Result<bool> {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (acc, _) = live_accessible(conn, object_ref).await?;
            grab_focus(req, &acc).await
        },
        || Err(anyhow!("focus_element (cached element) timed out")),
    )
}

/// Write `text` into `object_ref`, returning the exact accessible written and
/// its pre-write snapshot so callers can verify read-back.
pub(crate) fn type_into_editable_ref_target(
    req: crate::input::Request<'_>,
    object_ref: &ObjectRef,
    text: &str,
) -> Result<WrittenEditable> {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (acc, role) = live_accessible(conn, object_ref).await?;
            let ifaces = match call(acc.get_interfaces()).await {
                Some(Ok(ifaces)) => ifaces,
                _ => return Err(anyhow!("cached element interfaces unavailable")),
            };
            if !ifaces.contains(Interface::EditableText) {
                return Err(anyhow!("cached element is not editable"));
            }
            let before = read_before_write(
                conn,
                &acc,
                &role,
                ValueRead {
                    value: ifaces.contains(Interface::Value),
                    text: ifaces.contains(Interface::Text),
                    selection: false,
                    anchor_caret: true,
                },
                text,
            )
            .await;
            if write_into_editable_acc(req, &acc, ifaces.contains(Interface::Component), text)
                .await?
            {
                Ok(WrittenEditable {
                    object_ref: object_ref.clone(),
                    before,
                })
            } else {
                Err(anyhow!("EditableText write was rejected"))
            }
        },
        || Err(anyhow!("type_into_editable (cached element) timed out")),
    )
}

/// Write `text` into the focused widget known from the focus-event log, if it
/// is editable. `Ok(Some(written))` = accepted by the toolkit, `Ok(None)` = no
/// usable focus record, not editable, or write rejected. A write that may have
/// landed, or that Qt would apply past the field's validator, is an error, so
/// the caller does not write another field.
async fn write_into_focused_editable(
    req: crate::input::Request<'_>,
    conn: &AccessibilityConnection,
    pid: u32,
    text: &str,
) -> Result<Option<WrittenEditable>> {
    let Some((acc, oref)) = focused_accessible_via_events(conn, pid).await else {
        return Ok(None);
    };
    let Some(Ok(ifaces)) = call(acc.get_interfaces()).await else {
        return Ok(None);
    };
    if !ifaces.contains(Interface::EditableText) {
        dlog!("focused object {} is not editable", oref.path);
        return Ok(None);
    }
    let has_value = ifaces.contains(Interface::Value);
    let has_text = ifaces.contains(Interface::Text);
    let role = if text.trim().is_empty() || (!has_value && !has_text) {
        None
    } else {
        before_write_reserve(accessible_role_name(&acc))
            .await
            .flatten()
            .and_then(Result::ok)
    };
    // Require a known role before reading Text so a password field's mask is
    // never read back if GetRoleName timed out.
    let before = if let Some(role) = role {
        read_before_write(
            conn,
            &acc,
            &role,
            ValueRead {
                value: has_value,
                text: has_text,
                selection: false,
                anchor_caret: true,
            },
            text,
        )
        .await
    } else {
        ReadbackValue::Unavailable
    };
    match write_into_editable_acc(req, &acc, ifaces.contains(Interface::Component), text).await {
        Ok(true) => Ok(Some(WrittenEditable {
            object_ref: oref,
            before,
        })),
        Ok(false) => Ok(None),
        Err(error) if error.is::<InputMayHaveLanded>() || error.is::<QtLineEditSetsText>() => {
            Err(error)
        }
        Err(error) => {
            dlog!("focused editable write failed: {error:#}");
            Ok(None)
        }
    }
}

// ── Point hit-testing without a walk ─────────────────────────────────────────

/// One node of a `GetAccessibleAtPoint` descent.
struct HitNode<'a> {
    acc: AccessibleProxy<'a>,
    oref: RawObjectRef,
}

/// Descend from `start` through `Component.GetAccessibleAtPoint(Window)` until
/// the toolkit stops returning a deeper child. O(depth) round-trips instead of
/// a full tree walk — this is how AT-SPI clients are meant to hit-test.
///
/// `stacking` says how far the toolkit's answer can be trusted where siblings
/// overlap (see [`SiblingStacking`]).
async fn descend_at_point<'a>(
    conn: &'a AccessibilityConnection,
    start: RawObjectRef,
    x: i32,
    y: i32,
    stacking: SiblingStacking,
) -> Vec<HitNode<'a>> {
    let mut chain: Vec<HitNode<'a>> = Vec::new();
    let mut current = start;
    for _ in 0..64 {
        let Some(Ok(acc)) = call(accessible_for(conn, &current)).await else {
            break;
        };
        let next = match call(acc.proxies()).await {
            Some(Ok(proxies)) => match call(proxies.component()).await {
                Some(Ok(component)) => {
                    call(component.get_accessible_at_point(x, y, CoordType::Window)).await
                }
                _ => None,
            },
            _ => None,
        };
        chain.push(HitNode {
            acc,
            oref: current.clone(),
        });
        let Some(Ok(next)) = next else { break };
        let Some(next) = RawObjectRef::from_atspi(&next) else {
            break;
        };
        if next.path.ends_with("/null") || next == current {
            break;
        }
        let next = match stacking {
            SiblingStacking::FirstMatch => later_sibling_on_top(conn, &current, &next, x, y)
                .await
                .unwrap_or(next),
            SiblingStacking::Topmost => next,
        };
        current = next;
    }
    chain
}

/// How a toolkit's `GetAccessibleAtPoint` picks among overlapping children.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SiblingStacking {
    /// The answer is the child drawn on top.
    Topmost,
    /// ATK's container default (GTK 2 and 3): the *first* child, in child
    /// order, whose extents contain the point. A `GtkOverlay` lists its main
    /// child first and draws its overlays above it, so a banner shown over a
    /// button answers with the button underneath.
    FirstMatch,
}

impl SiblingStacking {
    fn of_toolkit(name: &str, version: &str) -> Self {
        let name = name.trim();
        let gtk3_or_older = version
            .trim()
            .split('.')
            .next()
            .and_then(|major| major.parse::<u32>().ok())
            .is_some_and(|major| major < 4);
        if name.eq_ignore_ascii_case("gail") || (name.eq_ignore_ascii_case("gtk") && gtk3_or_older)
        {
            Self::FirstMatch
        } else {
            Self::Topmost
        }
    }

    async fn of_app(app: &AccessibleProxy<'_>) -> Self {
        let inner = app.inner();
        let Some(application) = async {
            atspi::proxy::application::ApplicationProxy::builder(inner.connection())
                .cache_properties(zbus::proxy::CacheProperties::No)
                .destination(inner.destination().to_owned())
                .ok()?
                .build()
                .await
                .ok()
        }
        .await
        else {
            return Self::Topmost;
        };
        let name = call(application.toolkit_name()).await.and_then(Result::ok);
        let version = call(application.version()).await.and_then(Result::ok);
        match (name, version) {
            (Some(name), Some(version)) => Self::of_toolkit(&name, &version),
            _ => Self::Topmost,
        }
    }
}

/// Overlapping siblings of one parent the stacking check reads at most; a
/// container with more children (a list, a sheet) is not a stack.
const STACKED_SIBLINGS_CAP: i32 = 32;

/// For a [`SiblingStacking::FirstMatch`] toolkit: the last showing child of
/// `parent` after `hit` whose extents contain the point, which the toolkit
/// draws over `hit`. `None` keeps the toolkit's answer.
async fn later_sibling_on_top(
    conn: &AccessibilityConnection,
    parent: &RawObjectRef,
    hit: &RawObjectRef,
    x: i32,
    y: i32,
) -> Option<RawObjectRef> {
    let count = raw_child_count(conn.connection(), parent).await.ok()?;
    if !(2..=STACKED_SIBLINGS_CAP).contains(&count) {
        return None;
    }
    let index = call(accessible_for(conn, hit).await.ok()?.get_index_in_parent())
        .await?
        .ok()?;
    if index < 0 {
        return None;
    }
    let parent = accessible_for(conn, parent).await.ok()?;
    for sibling in (index + 1..count).rev() {
        let Some(Ok(child)) = call(parent.get_child_at_index(sibling)).await else {
            continue;
        };
        let Some(raw) = RawObjectRef::from_atspi(&child) else {
            continue;
        };
        let Ok(acc) = accessible_for(conn, &raw).await else {
            continue;
        };
        let Some(Ok(proxies)) = call(acc.proxies()).await else {
            continue;
        };
        let Some(Ok(component)) = call(proxies.component()).await else {
            continue;
        };
        if !matches!(
            call(component.contains(x, y, CoordType::Window)).await,
            Some(Ok(true))
        ) {
            continue;
        }
        if matches!(call(acc.get_state()).await, Some(Ok(state)) if is_showing_state(&state)) {
            return Some(raw);
        }
    }
    None
}

impl PartialEq for RawObjectRef {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.path == other.path
    }
}

/// Hit-test `(win_x, win_y)` (window-local) inside `pid`'s application via
/// the toolkit's own `GetAccessibleAtPoint` and actuate the deepest node on
/// the chain that advertises a safe activation, preferring a real actuator
/// over a passive label. `xid` (when non-zero and resolvable) restricts the
/// descent to that window's frame. `Ok(None)` = nothing actionable there.
pub fn perform_action_at_point_in(
    req: crate::input::Request<'_>,
    pid: u32,
    xid: u64,
    win_x: i32,
    win_y: i32,
) -> Result<Option<AtPointHit>> {
    bounded_for(
        INPUT_QUERY_BUDGET,
        async {
            let conn = shared_connection().await?;
            let Some(ResolvedApp {
                app,
                children,
                scoped_frame,
            }) = resolve_app_for_pid(conn, pid, xid).await?
            else {
                return Ok(None);
            };
            let seeds = children.unwrap_or_default();
            let scoped = if scoped_frame.is_some() || xid == 0 {
                scoped_frame
            } else {
                resolve_window_frame(conn, pid, xid, &seeds).await
            };
            if scoped.is_none() && requires_frame_identity(xid) {
                return Ok(None);
            }
            // The toolkit's `Window` coordinate frame is not always the X11
            // client window the caller's pixels are relative to: VCL
            // (LibreOffice) measures from the WM frame, title bar included,
            // so a client-local point hit-tests one or two rows too high.
            // Re-base the point on the frame's own screen origin.
            let (hit_x, hit_y) = match scoped {
                Some(ordinal) => {
                    let frame_origin = decoration_frame_origin(conn, &app, &seeds[ordinal]).await;
                    let client_origin = (!crate::wayland::is_wayland())
                        .then(|| x11_window_origin(xid))
                        .flatten();
                    at_point_toolkit_coords((win_x, win_y), client_origin, frame_origin)
                }
                None => (win_x, win_y),
            };
            if (hit_x, hit_y) != (win_x, win_y) {
                dlog!(
                    "at-point ({win_x},{win_y}) re-based to toolkit window coords ({hit_x},{hit_y})"
                );
            }
            let ordered: Vec<RawObjectRef> = match scoped {
                Some(ordinal) => seeds.get(ordinal).cloned().into_iter().collect(),
                None => seeds,
            };
            let stacking = SiblingStacking::of_app(&app).await;
            for seed in ordered {
                let chain = descend_at_point(conn, seed, hit_x, hit_y, stacking).await;
                if chain.len() <= 1 {
                    // The frame itself, or nothing: this top-level does not
                    // cover the point (or cannot hit-test). Try the next one.
                    continue;
                }
                return actuate_chain(req, &chain, hit_x, hit_y).await;
            }
            Ok(None)
        },
        || Ok(None),
    )
}

/// The frame origin to re-base an at-point query on: the top-level's screen
/// origin for VCL (LibreOffice), whose `Window` coordinates start at the WM
/// frame, and `None` for every other toolkit. GTK and Chromium measure
/// `Window` coordinates from their client window but report the top-level's
/// screen extents including server-side decorations (Openbox, XFCE), so
/// adding that inset would hit-test a title bar too low; under client-side
/// decorations (GNOME) the inset is zero anyway.
async fn decoration_frame_origin(
    conn: &AccessibilityConnection,
    app: &AccessibleProxy<'_>,
    frame: &RawObjectRef,
) -> Option<(i32, i32)> {
    if !toolkit_measures_from_frame(app).await {
        return None;
    }
    frame_screen_origin(conn, frame).await
}

async fn toolkit_measures_from_frame(app: &AccessibleProxy<'_>) -> bool {
    toolkit_of(app)
        .await
        .is_some_and(|name| is_frame_coordinate_toolkit(&name))
}

/// VCL (LibreOffice) measures `Window` coordinates from the WM frame, title
/// bar included; the other toolkits measure from the client window.
fn is_frame_coordinate_toolkit(toolkit_name: &str) -> bool {
    toolkit_name.trim().eq_ignore_ascii_case("vcl")
}

/// Screen origin of an application top-level as the toolkit reports it
/// (`Component.GetExtents(Screen)`), when that answer is trustworthy.
async fn frame_screen_origin(
    conn: &AccessibilityConnection,
    seed: &RawObjectRef,
) -> Option<(i32, i32)> {
    let acc = call(accessible_for(conn, seed)).await?.ok()?;
    let proxies = call(acc.proxies()).await?.ok()?;
    let component = call(proxies.component()).await?.ok()?;
    let raw = call(component.get_extents(CoordType::Screen)).await?.ok()?;
    let display = (!crate::wayland::is_wayland())
        .then(x11_display_size)
        .flatten();
    screen_extents_trusted(raw, display).then_some((raw.0, raw.1))
}

/// Largest offset between an X11 client origin and the toolkit's own frame
/// origin that still reads as decorations (a title bar, a border). Anything
/// larger is a mis-correlated frame, and the point is left alone.
const FRAME_DELTA_MAX_PX: i32 = 128;

/// Translate a client-window-local point into the toolkit's `Window`
/// coordinate frame for `GetAccessibleAtPoint`. The toolkit frame origin is
/// where the top-level accessible says it is on screen; the client origin is
/// the X11 window the caller's pixels are relative to. Their difference is
/// the decoration inset the toolkit folds into its frame (0 for GTK, the
/// title bar height for VCL). Unknown origins or an implausible delta leave
/// the point untouched.
pub(crate) fn at_point_toolkit_coords(
    (x, y): (i32, i32),
    client_origin: Option<(i32, i32)>,
    frame_origin: Option<(i32, i32)>,
) -> (i32, i32) {
    let (Some((cx, cy)), Some((fx, fy))) = (client_origin, frame_origin) else {
        return (x, y);
    };
    let (dx, dy) = (cx - fx, cy - fy);
    if dx.abs() > FRAME_DELTA_MAX_PX || dy.abs() > FRAME_DELTA_MAX_PX {
        return (x, y);
    }
    (x + dx, y + dy)
}

#[cfg(test)]
mod at_point_coords_tests {
    use super::at_point_toolkit_coords;

    #[test]
    fn only_gtk3_and_older_answer_at_point_with_the_first_matching_child() {
        use super::SiblingStacking::{FirstMatch, Topmost};
        let of = super::SiblingStacking::of_toolkit;
        assert_eq!(of("gtk", "3.24.49"), FirstMatch);
        assert_eq!(of("GAIL", "2.24.33"), FirstMatch);
        assert_eq!(of("GTK", "4.14.4"), Topmost);
        assert_eq!(of("gtk", ""), Topmost);
        assert_eq!(of("Qt", "5.15.13"), Topmost);
        assert_eq!(of("Chromium", "126.0"), Topmost);
        assert_eq!(of("VCL", "3.24"), Topmost);
    }

    #[test]
    fn vcl_title_bar_inset_is_added() {
        // Calc: X11 client at (70,64), VCL frame origin (70,27): +37 px.
        assert_eq!(
            at_point_toolkit_coords((315, 218), Some((70, 64)), Some((70, 27))),
            (315, 255)
        );
    }

    #[test]
    fn gtk_frame_equals_client_so_nothing_changes() {
        assert_eq!(
            at_point_toolkit_coords((315, 218), Some((70, 64)), Some((70, 64))),
            (315, 218)
        );
    }

    #[test]
    fn unknown_or_implausible_origins_leave_the_point() {
        assert_eq!(
            at_point_toolkit_coords((10, 20), None, Some((1, 2))),
            (10, 20)
        );
        assert_eq!(
            at_point_toolkit_coords((10, 20), Some((1, 2)), None),
            (10, 20)
        );
        assert_eq!(
            at_point_toolkit_coords((10, 20), Some((900, 64)), Some((70, 64))),
            (10, 20)
        );
    }
}

/// Fire the right thing on a `GetAccessibleAtPoint` chain (frame first,
/// deepest hit last). The deepest node with a safe activation wins; a
/// container ancestor is never fired for a click on one of its items (see
/// [`at_point_activation_index`]). An item that advertises no Action is
/// selected through its container's `Selection` interface, the way a plain
/// click selects a file in a file manager; when that is not possible either,
/// `Ok(None)` leaves the point to the caller's real pointer press.
async fn actuate_chain(
    req: crate::input::Request<'_>,
    chain: &[HitNode<'_>],
    win_x: i32,
    win_y: i32,
) -> Result<Option<AtPointHit>> {
    let deepest = chain.len() - 1;
    let mut deepest_role = String::new();
    let mut deepest_has_action = false;
    let mut passive_fallback: Option<(usize, String, String, Vec<String>)> = None;
    for (depth, node) in chain.iter().enumerate().rev() {
        let Some(Ok(role)) = accessible_role_name(&node.acc).await else {
            continue;
        };
        if is_focus_taking_role(&role) {
            // Neither selecting a cell nor firing an ancestor replaces a press.
            return Ok(None);
        }
        let Some(Ok(ifaces)) = call(node.acc.get_interfaces()).await else {
            continue;
        };
        let has_action = ifaces.contains(Interface::Action);
        if depth == deepest {
            deepest_role = role.clone();
            deepest_has_action = has_action;
        }
        if depth != deepest && !deepest_has_action && is_selectable_item_role(&role) {
            // The point is on a label / icon inside a file or list item: a
            // plain click selects that item.
            if let Some(hit) = select_item_in_chain(chain, depth).await {
                return Ok(Some(hit));
            }
            dlog!(
                "hit-test ({win_x},{win_y}) -> depth {depth} {role:?} is a selectable item that cannot be selected through Selection; leaving it to a real click"
            );
            return Ok(None);
        }
        if !has_action {
            continue;
        }
        let Some(Ok(proxies)) = call(node.acc.proxies()).await else {
            continue;
        };
        let Some(Ok(ap)) = call(proxies.action()).await else {
            continue;
        };
        let actions = action_names(&ap).await;
        if depth == deepest && is_selectable_item_role(&role) {
            // A file / list item under a plain click is SELECTED; its own
            // `open` / `activate` is the double-click (Nautilus canvas items
            // advertise `open`, which launched the file). Select it through
            // the container; only fall back to the item's action when the
            // container cannot select.
            if let Some(hit) = select_item_in_chain(chain, deepest).await {
                return Ok(Some(hit));
            }
            if actions.iter().any(|a| normalized_action_verb(a) == "open") {
                dlog!(
                    "hit-test ({win_x},{win_y}) -> {role:?} only offers `open`; leaving the selection to a real click"
                );
                return Ok(None);
            }
        }
        let Some(chosen) = at_point_activation_index(&role, &actions, depth == deepest) else {
            if depth != deepest
                && !deepest_has_action
                && activation_index(&role, &actions).is_some()
            {
                // The item under the point has no Action and this ancestor's
                // activation is a container's "open the selection": select
                // the item instead, else leave the point to a real pointer
                // press, which is what selects it.
                dlog!(
                    "hit-test ({win_x},{win_y}) -> depth {depth} role={role:?} is a container over {deepest_role:?}: not firing {:?}",
                    activation_index(&role, &actions).and_then(|i| actions.get(i))
                );
                return Ok(select_item_in_chain(chain, deepest).await);
            }
            continue;
        };
        let name = call(node.acc.name())
            .await
            .and_then(|r| r.ok())
            .unwrap_or_default();
        if is_passive_role(&role) {
            if passive_fallback.is_none() {
                passive_fallback = Some((depth, role.clone(), name, actions.clone()));
            }
            continue;
        }
        dlog!(
            "hit-test ({win_x},{win_y}) -> depth {depth} role={role:?} name={name:?} path={} action={:?}",
            node.oref.path,
            actions.get(chosen)
        );
        let hit = AtPointHit::fired(
            actions.get(chosen).cloned().unwrap_or_default(),
            role.clone(),
            name,
            node.oref.path.clone(),
        );
        let before = before_action();
        match do_action(req, &ap, chosen as i32).await? {
            Some(true) => {
                after_action(before).await;
                return Ok(Some(hit));
            }
            // Declined (a closed VCL menu answers false): nothing fired, so
            // the caller falls through to the real pointer press.
            Some(false) => {
                dlog!("hit-test doAction declined; falling through to the pointer route");
                return Ok(None);
            }
            // Dispatched; the reply waits on a nested main loop.
            None => return Ok(Some(hit)),
        }
    }
    if !deepest_has_action && is_selectable_item_role(&deepest_role) {
        if let Some(hit) = select_item_in_chain(chain, deepest).await {
            return Ok(Some(hit));
        }
    }
    if let Some((depth, role, name, actions)) = passive_fallback {
        let node = &chain[depth];
        let Some(chosen) = activation_index(&role, &actions) else {
            return Ok(None);
        };
        let Some(Ok(proxies)) = call(node.acc.proxies()).await else {
            return Ok(None);
        };
        let Some(Ok(ap)) = call(proxies.action()).await else {
            return Ok(None);
        };
        // As above: only a declined action fired nothing. An unanswered one
        // was dispatched, and a later tier would send it again.
        if do_action(req, &ap, chosen as i32).await? != Some(false) {
            return Ok(Some(AtPointHit::fired(
                actions.get(chosen).cloned().unwrap_or_default(),
                role,
                name,
                node.oref.path.clone(),
            )));
        }
    }
    Ok(None)
}

/// Select the item under the point through its parent's `Selection`
/// interface: scanning the hit chain upward from the deepest node, the first
/// node with a selectable item role whose parent selects (Nautilus: `icon`
/// label -> `canvas` item -> `layered pane` with Selection) is cleared-and-
/// selected (`ClearSelection` + `SelectChild(index_in_parent)`) and read back
/// with `IsChildSelected`. `None` when nothing on the chain selects, the
/// toolkit refused, or the item needs a real press to move the cell cursor.
async fn select_item_in_chain(chain: &[HitNode<'_>], from_depth: usize) -> Option<AtPointHit> {
    for item_depth in (1..=from_depth.min(chain.len() - 1)).rev() {
        let item = &chain[item_depth];
        let parent = &chain[item_depth - 1];
        let Some(Ok(item_role)) = accessible_role_name(&item.acc).await else {
            continue;
        };
        if !is_selectable_item_role(&item_role) {
            continue;
        }
        if is_cell_role(&item_role) {
            // `Selection.SelectChild` marks a Calc cell without moving the
            // cell cursor: a following type_text would land in the old
            // active cell. The caller's real press both selects and
            // focuses it.
            dlog!(
                "{item_role:?} under the point is a grid cell; leaving it to the real pointer press instead of Selection.SelectChild"
            );
            return None;
        }
        let Some(Ok(ifaces)) = call(parent.acc.get_interfaces()).await else {
            continue;
        };
        if !ifaces.contains(Interface::Selection) {
            continue;
        }
        let item_name = call(item.acc.name())
            .await
            .and_then(|r| r.ok())
            .unwrap_or_default();
        let index = call(item.acc.get_index_in_parent()).await?.ok()?;
        if index < 0 {
            return None;
        }
        let proxies = call(parent.acc.proxies()).await?.ok()?;
        let selection = call(proxies.selection()).await?.ok()?;
        // Best effort: some containers refuse ClearSelection while still
        // honouring SelectChild (which then replaces a single selection).
        let _ = call(selection.clear_selection()).await;
        let accepted = call(selection.select_child(index)).await?.ok()?;
        if !accepted {
            dlog!(
                "Selection.SelectChild({index}) refused by {}",
                parent.oref.path
            );
            return None;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let verified = matches!(
            call(selection.is_child_selected(index)).await,
            Some(Ok(true))
        );
        dlog!(
            "selected child {index} ({item_role:?} {item_name:?}) of {} verified={verified}",
            parent.oref.path
        );
        return Some(AtPointHit {
            action: "select_child".to_owned(),
            role: item_role,
            name: item_name.clone(),
            path: item.oref.path.clone(),
            selected: Some(item_name),
            selection_verified: verified,
        });
    }
    None
}

/// A mutation was attempted; callers must not replay through another route.
#[derive(Debug)]
pub struct ScrollProgress {
    pub acknowledged: u32,
    pub complete: bool,
    pub detail: Option<String>,
}

fn finish_scroll(result: Result<()>, attempted: bool, acknowledged: u32) -> Result<ScrollProgress> {
    match result {
        Ok(()) => Ok(ScrollProgress {
            acknowledged,
            complete: true,
            detail: None,
        }),
        Err(error) if attempted => Ok(ScrollProgress {
            acknowledged,
            complete: false,
            detail: Some(error.to_string()),
        }),
        Err(error) => Err(error),
    }
}

async fn scroll_sequence<D, DF, S, SF>(
    amount: usize,
    mut baseline: Option<Vec<(i64, i64)>>,
    attempted: &std::cell::Cell<bool>,
    acknowledged: &std::cell::Cell<u32>,
    mut dispatch: D,
    mut settle: S,
) -> Result<()>
where
    D: FnMut() -> DF,
    DF: std::future::Future<Output = Result<bool>>,
    S: FnMut(Vec<(i64, i64)>) -> SF,
    SF: std::future::Future<Output = Result<Vec<(i64, i64)>>>,
{
    for step in 0..amount.max(1) {
        dlog!(
            "scroll sequence dispatch step={} baseline={baseline:?}",
            step + 1
        );
        let deadline = tokio::time::Instant::now() + CALL_TIMEOUT;
        attempted.set(true);
        if !tokio::time::timeout_at(deadline, dispatch())
            .await
            .map_err(|_| anyhow!("scroll action timed out"))??
        {
            return Err(anyhow!("scroll action returned false"));
        }
        acknowledged.set(acknowledged.get() + 1);
        dlog!("scroll sequence acknowledged step={}", step + 1);
        if step + 1 < amount {
            if let Some(previous) = baseline.take() {
                baseline = Some(
                    tokio::time::timeout_at(deadline, settle(previous))
                        .await
                        .map_err(|_| anyhow!("scroll movement did not settle before deadline"))??,
                );
            }
        }
    }
    Ok(())
}

/// The `ActionProxy` and index of the action that scrolls `proxies`' element
/// in `direction`, if it has one.
async fn directional_scroll_action<'a>(
    proxies: &atspi::proxy::proxy_ext::Proxies<'a>,
    direction: &str,
) -> Option<(atspi::proxy::action::ActionProxy<'a>, i32)> {
    let wanted = match direction {
        "up" => ["scrollup", "scrollbackward"],
        "left" => ["scrollleft", "scrollbackward"],
        "right" => ["scrollright", "scrollforward"],
        _ => ["scrolldown", "scrollforward"],
    };
    let action = proxies.action().await.ok()?;
    let count = call(action.n_actions())
        .await
        .and_then(|result| result.ok())
        .unwrap_or(0);
    for action_index in 0..count {
        if let Some(Ok(name)) = call(action.get_name(action_index)).await {
            let normalized: String = name
                .chars()
                .filter(|ch| ch.is_ascii_alphanumeric())
                .flat_map(|ch| ch.to_lowercase())
                .collect();
            if wanted.iter().any(|candidate| *candidate == normalized) {
                return Some((action, action_index));
            }
        }
    }
    None
}

/// `target`'s ancestors, nearest first, from the walk's [`true_parents`]:
/// the chain stops at its top-level, never crossing into another frame.
fn ancestor_chain(parents: &[Option<usize>], target: usize) -> Vec<usize> {
    let mut ancestors = Vec::new();
    let mut next = parents.get(target).copied().flatten();
    while let Some(index) = next {
        ancestors.push(index);
        next = parents.get(index).copied().flatten();
    }
    ancestors
}

fn descendant_indices(depths: impl Iterator<Item = usize>, target: usize) -> Vec<usize> {
    let depths: Vec<_> = depths.collect();
    ((target + 1)..depths.len())
        .take_while(|&index| depths[index] > depths[target])
        .take(64)
        .collect()
}

fn relative_position(
    target: (i32, i32, i32, i32),
    probe: (i32, i32, i32, i32),
) -> Option<(i64, i64)> {
    let valid =
        |(x, y, w, h): (i32, i32, i32, i32)| x != i32::MIN && y != i32::MIN && w > 0 && h > 0;
    (valid(target) && valid(probe)).then(|| {
        (
            i64::from(probe.0) - i64::from(target.0),
            i64::from(probe.1) - i64::from(target.1),
        )
    })
}

struct PageMotion {
    baseline: Vec<(i64, i64)>,
    previous: Vec<(i64, i64)>,
    stable: usize,
}

impl PageMotion {
    fn new(baseline: Vec<(i64, i64)>) -> Self {
        Self {
            previous: baseline.clone(),
            baseline,
            stable: 0,
        }
    }

    fn observe(&mut self, sample: &[(i64, i64)], direction: &str) -> bool {
        if sample.len() != self.baseline.len() || sample.is_empty() {
            return false;
        }
        let axis = |point: (i64, i64)| {
            if matches!(direction, "left" | "right") {
                point.0
            } else {
                point.1
            }
        };
        let moved = sample.iter().zip(&self.baseline).any(|(&now, &before)| {
            if matches!(direction, "up" | "left") {
                axis(now) > axis(before)
            } else {
                axis(now) < axis(before)
            }
        });
        self.stable = if moved && sample == self.previous {
            self.stable + 1
        } else {
            0
        };
        self.previous = sample.to_vec();
        self.stable >= 2
    }
}

#[cfg(test)]
mod page_scroll_tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[test]
    fn ancestors_are_the_true_parent_chain_nearest_first() {
        let parents = |nodes: &[(usize, usize)]| {
            let mut chain = ParentChain::default();
            nodes
                .iter()
                .enumerate()
                .map(|(pos, (depth, frame))| chain.next(pos, *depth, *frame))
                .collect::<Vec<_>>()
        };
        // 0 frame, 1 document, 2 section, 3 sibling button, 4 target button.
        let page = parents(&[(0, 0), (1, 0), (2, 0), (3, 0), (3, 0)]);
        assert_eq!(ancestor_chain(&page, 4), vec![2, 1, 0]);
        // A sibling subtree before the target is not an ancestor.
        let sibling = parents(&[(0, 0), (1, 0), (2, 0), (3, 0), (1, 0), (2, 0)]);
        assert_eq!(ancestor_chain(&sibling, 5), vec![4, 0]);
        // Ancestry never crosses into an earlier top-level frame.
        let frames = parents(&[(0, 0), (1, 0), (2, 0), (1, 1), (2, 1)]);
        assert_eq!(ancestor_chain(&frames, 4), vec![3]);
        assert!(ancestor_chain(&page, 0).is_empty());
        assert!(ancestor_chain(&page, 9).is_empty());
    }

    #[test]
    fn probes_are_bounded_descendants_in_preorder() {
        assert_eq!(
            descendant_indices([0, 1, 2, 3, 2, 1, 2].into_iter(), 1),
            vec![2, 3, 4]
        );
        assert!(descendant_indices([0, 1, 1].into_iter(), 1).is_empty());
        assert_eq!(
            descendant_indices(std::iter::once(0).chain(std::iter::repeat_n(1, 100)), 0).len(),
            64
        );
    }

    #[test]
    fn relative_geometry_rejects_unrealized_and_window_motion() {
        assert_eq!(
            relative_position((10, 20, 200, 100), (30, 60, 10, 10)),
            Some((20, 40))
        );
        assert_eq!(
            relative_position((110, 220, 200, 100), (130, 260, 10, 10)),
            Some((20, 40))
        );
        assert!(relative_position((0, 0, 200, 100), (i32::MIN, 0, 10, 10)).is_none());
        assert!(relative_position((0, 0, 0, 100), (0, 0, 10, 10)).is_none());
        let mut motion = PageMotion::new(vec![(20, 40)]);
        for _ in 0..10 {
            assert!(!motion.observe(&[(20, 40)], "down"));
        }
    }

    #[test]
    fn directional_motion_requires_consecutive_stable_samples() {
        for (direction, moved) in [
            ("down", (20, 10)),
            ("up", (20, 70)),
            ("left", (50, 40)),
            ("right", (-10, 40)),
        ] {
            let mut motion = PageMotion::new(vec![(20, 40)]);
            assert!(!motion.observe(&[moved], direction));
            assert!(!motion.observe(&[moved], direction));
            assert!(motion.observe(&[moved], direction));
        }
        let mut motion = PageMotion::new(vec![(20, 40)]);
        for _ in 0..4 {
            assert!(!motion.observe(&[(20, 70)], "down"));
        }
        assert!(!motion.observe(&[], "down"));
    }

    #[tokio::test(start_paused = true)]
    async fn asynchronous_page_ack_waits_for_movement_and_stability() {
        let events = RefCell::new(Vec::new());
        let attempted = Cell::new(false);
        let acknowledged = Cell::new(0);
        scroll_sequence(
            2,
            Some(vec![(0, 100)]),
            &attempted,
            &acknowledged,
            || async {
                events.borrow_mut().push("ack");
                Ok(true)
            },
            |baseline| async {
                let mut motion = PageMotion::new(baseline);
                for (event, y) in [
                    ("unchanged", 100),
                    ("move", 0),
                    ("stable", 0),
                    ("stable", 0),
                ] {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    events.borrow_mut().push(event);
                    if motion.observe(&[(0, y)], "down") {
                        return Ok(vec![(0, y)]);
                    }
                }
                unreachable!()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            *events.borrow(),
            vec!["ack", "unchanged", "move", "stable", "stable", "ack"]
        );
        assert_eq!(acknowledged.get(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_or_timed_out_attempts_never_become_fallback() {
        for successful_before in [0, 1] {
            for timeout in [false, true] {
                let attempted = Cell::new(false);
                let acknowledged = Cell::new(0);
                let result = scroll_sequence(
                    2,
                    None,
                    &attempted,
                    &acknowledged,
                    || async {
                        if acknowledged.get() < successful_before {
                            return Ok(true);
                        }
                        if timeout {
                            std::future::pending::<()>().await;
                        }
                        Ok(false)
                    },
                    |baseline| async { Ok(baseline) },
                )
                .await;
                let outcome = finish_scroll(result, attempted.get(), acknowledged.get()).unwrap();
                assert!(!outcome.complete);
                assert_eq!(outcome.acknowledged, successful_before);
            }
        }
        assert!(finish_scroll(Err(anyhow!("unsupported before dispatch")), false, 0).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn missing_or_stalled_probe_stops_after_first_ack() {
        for timeout in [false, true] {
            let attempted = Cell::new(false);
            let acknowledged = Cell::new(0);
            let result = scroll_sequence(
                2,
                Some(vec![(0, 100)]),
                &attempted,
                &acknowledged,
                || async { Ok(true) },
                |_| async {
                    if timeout {
                        std::future::pending::<()>().await;
                    }
                    Err(anyhow!("probe disappeared"))
                },
            )
            .await;
            let outcome = finish_scroll(result, attempted.get(), acknowledged.get()).unwrap();
            assert!(!outcome.complete);
            assert_eq!(outcome.acknowledged, 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn overall_timeout_retains_progress() {
        let attempted = Cell::new(false);
        let acknowledged = Cell::new(0);
        let result = tokio::time::timeout(
            Duration::from_millis(1),
            scroll_sequence(
                2,
                Some(vec![(0, 100)]),
                &attempted,
                &acknowledged,
                || async { Ok(true) },
                |_| std::future::pending::<Result<Vec<(i64, i64)>>>(),
            ),
        )
        .await
        .map_err(|_| anyhow!("overall timeout"))
        .and_then(|r| r);
        let outcome = finish_scroll(result, attempted.get(), acknowledged.get()).unwrap();
        assert_eq!(outcome.acknowledged, 1);
        assert!(!outcome.complete);
    }
}

async fn sample_page_probes(
    target: &atspi::proxy::component::ComponentProxy<'_>,
    probes: &[atspi::proxy::component::ComponentProxy<'_>],
    coord: CoordType,
) -> Result<Vec<(i64, i64)>> {
    let before = call(target.get_extents(coord))
        .await
        .and_then(|r| r.ok())
        .ok_or_else(|| anyhow!("scroll target geometry unavailable"))?;
    let mut sample = Vec::new();
    for probe in probes {
        let bounds = call(probe.get_extents(coord))
            .await
            .and_then(|r| r.ok())
            .ok_or_else(|| anyhow!("scroll probe disappeared"))?;
        sample.push(
            relative_position(before, bounds)
                .ok_or_else(|| anyhow!("scroll probe geometry invalid"))?,
        );
    }
    let after = call(target.get_extents(coord)).await.and_then(|r| r.ok());
    if after != Some(before) {
        return Err(anyhow!("scroll target geometry changed during observation"));
    }
    Ok(sample)
}

/// Invoke the original target's semantic scroll action, its Value, or else
/// the nearest ancestor's scroll action, pacing multi-page requests with the
/// scrolled node's descendant motion. `Err` means no mutation was attempted;
/// an incomplete `ScrollProgress` preserves uncertainty after an attempted
/// mutation. An identity the fresh walk no longer has is
/// [`CachedElementGone`].
pub fn scroll_element(
    pid: u32,
    element: &WindowElement,
    direction: &str,
    amount: usize,
    by: cua_driver_contract::ScrollBy,
) -> Result<ScrollProgress> {
    let attempted = std::cell::Cell::new(false);
    let acknowledged = std::cell::Cell::new(0);
    let result = bounded(
        async {
            let conn = shared_connection().await?;
            let visited = collect_visited(conn, pid)
                .await?
                .ok_or_else(|| anyhow!("no AT-SPI application for pid {pid}"))?;
            let target = element.require(&visited)?;
            let target_proxies = target
                .acc
                .proxies()
                .await
                .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?;
            let target_index = visited
                .iter()
                .position(|node| std::ptr::eq(node, target))
                .expect("target found in this walk");
            // The element's own directional scroll action, else its Value
            // (a scroll bar or slider), else the nearest ancestor that scrolls
            // in that direction: what a wheel turned over the element moves.
            // Chromium gives a page's controls no scroll actions of their own;
            // only the document and scrollable regions carry them.
            let mut host = None;
            if let Some(found) = directional_scroll_action(&target_proxies, direction).await {
                host = Some((target_index, target_proxies.clone(), found));
            } else if !target.has_value {
                for index in ancestor_chain(&true_parents(&visited), target_index) {
                    let Some(Ok(proxies)) = call(visited[index].acc.proxies()).await else {
                        continue;
                    };
                    if let Some(found) = directional_scroll_action(&proxies, direction).await {
                        dlog!(
                            "scroll_element: element has no scroll route; scrolling ancestor {index}"
                        );
                        host = Some((index, proxies, found));
                        break;
                    }
                }
            }

            if let Some((host_index, proxies, (action, action_index))) = host {
                let mut observation = None;
                if by == cua_driver_contract::ScrollBy::Page && amount > 1 {
                    // Probe the node that actually scrolls: its descendants
                    // move relative to its own extents.
                    let component = proxies.component().await?;
                    let mut probes = Vec::new();
                    // Fix probe identities before dispatch; never replace vanished descendants.
                    for index in
                        descendant_indices(visited.iter().map(|node| node.depth), host_index)
                    {
                        if !visited[index].has_component {
                            continue;
                        }
                        if let Some(Ok(proxies)) = call(visited[index].acc.proxies()).await {
                            if let Some(Ok(probe)) = call(proxies.component()).await {
                                probes.push(probe);
                            }
                        }
                    }
                    for coord in [CoordType::Window, CoordType::Screen] {
                        let mut usable = Vec::new();
                        for probe in &probes {
                            if sample_page_probes(&component, std::slice::from_ref(probe), coord)
                                .await
                                .is_ok()
                            {
                                usable.push(probe.clone());
                                if usable.len() == 8 {
                                    break;
                                }
                            }
                        }
                        if !usable.is_empty() {
                            let baseline = sample_page_probes(&component, &usable, coord).await?;
                            observation = Some((component.clone(), usable, coord, baseline));
                            break;
                        }
                    }
                    if observation.is_none() {
                        return Err(anyhow!("no usable descendant scroll probes"));
                    }
                }
                scroll_sequence(
                    amount,
                    observation.as_ref().map(|o| o.3.clone()),
                    &attempted,
                    &acknowledged,
                    || async { action.do_action(action_index).await.map_err(Into::into) },
                    |baseline| async {
                        let (component, probes, coord, _) = observation
                            .as_ref()
                            .expect("page probes selected before dispatch");
                        let mut motion = PageMotion::new(baseline);
                        let started = tokio::time::Instant::now();
                        loop {
                            let sample = sample_page_probes(component, probes, *coord).await?;
                            let settled = motion.observe(&sample, direction);
                            dlog!(
                                "scroll sequence sample elapsed_ms={} positions={sample:?} settled={settled}",
                                started.elapsed().as_millis()
                            );
                            if settled {
                                return Ok(sample);
                            }
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                    },
                )
                .await?;
                return Ok(());
            }

            if target.has_value {
                let value = target_proxies
                    .value()
                    .await
                    .map_err(|e| anyhow!("Value interface unavailable: {e}"))?;
                let current = call(value.current_value())
                    .await
                    .and_then(|result| result.ok())
                    .ok_or_else(|| anyhow!("scroll value lookup timed out"))?;
                let minimum = call(value.minimum_value())
                    .await
                    .and_then(|result| result.ok())
                    .unwrap_or(current);
                let maximum = call(value.maximum_value())
                    .await
                    .and_then(|result| result.ok())
                    .unwrap_or(current);
                let increment = call(value.minimum_increment())
                    .await
                    .and_then(|result| result.ok())
                    .filter(|increment| *increment > 0.0)
                    .unwrap_or(1.0);
                let sign = if matches!(direction, "up" | "left") {
                    -1.0
                } else {
                    1.0
                };
                let next =
                    (current + sign * increment * amount.max(1) as f64).clamp(minimum, maximum);
                attempted.set(true);
                call(value.set_current_value(next))
                    .await
                    .and_then(|result| result.ok())
                    .ok_or_else(|| anyhow!("scroll value update timed out"))?;
                acknowledged.set(1);
                return Ok(());
            }

            Err(anyhow!(
                "neither the element nor any ancestor exposes a directional scroll action, \
                 and the element has no Value"
            ))
        },
        || Err(anyhow!("scroll_element timed out for pid {pid}")),
    );
    finish_scroll(result, attempted.get(), acknowledged.get())
}

/// Give an indexed element keyboard focus through AT-SPI Component.GrabFocus
/// without activating or raising its toplevel window.
///
/// `GrabFocus` acknowledges the request before Chromium/Electron necessarily
/// updates its renderer-owned focused control. Sending key events immediately
/// after the acknowledgement can therefore split one string between the old
/// and new controls. Wait for the target's Focused state to become observable;
/// an acknowledgement without read-back is not sufficient for global input.
pub fn focus_element(req: crate::input::Request<'_>, pid: u32, idx: usize) -> Result<bool> {
    bounded_for(
        INDEX_RESOLVE_BUDGET,
        async {
            let conn = shared_connection().await?;
            let visited = collect_visited(conn, pid)
                .await?
                .ok_or_else(|| anyhow!("no AT-SPI application for pid {pid}"))?;
            let target = visited
                .iter()
                .filter(|v| is_indexable(v))
                .nth(idx)
                .ok_or_else(|| anyhow!("element {idx} not found (total: {})", visited.len()))?;
            grab_focus(req, &target.acc).await
        },
        || Err(anyhow!("focus_element timed out for pid {pid}")),
    )
}

/// Resolve a window-local pixel `(win_x, win_y)` to the deepest actionable
/// AT-SPI element covering it and perform its primary action.
///
/// This is the no-focus-steal way to land a *pixel* click on toolkits that drop
/// synthetic X11 pointer events. GTK3/4 take input via XInput2, so neither the
/// background `XSendEvent` path (synthetic, `send_event=True` — toolkits ignore
/// it) nor XTEST (its core events don't reach an XI2-only client; on a headless
/// Xvfb it also can't move a real device) actually clicks a GTK button. AT-SPI
/// `doAction` does, without activating or raising the window — the same path the
/// `element_index` click already uses, here driven by coordinates instead.
///
/// Hit-testing uses `Component.GetExtents(CoordType::Window)` so the caller's
/// window-local coordinates are compared directly against window-local widget
/// bounds — no screen-origin guessing. The smallest-area containing node wins so
/// a click lands on the button, not its enclosing panel. Returns `Ok(Some(action))`
/// when an element was actuated, `Ok(None)` when no actionable element covers the
/// point (the caller then falls back to the synthetic X11 path).
pub fn perform_action_at_point(
    req: crate::input::Request<'_>,
    pid: u32,
    win_x: i32,
    win_y: i32,
) -> Result<Option<AtPointHit>> {
    bounded_for(
        INPUT_QUERY_BUDGET,
        async {
            let conn = shared_connection().await?;
            let visited = match collect_visited(conn, pid).await? {
                Some(v) => v,
                None => return Ok(None),
            };
            let web_document_origin = web_document_origin_for_visited(&visited, pid, 0, None)
                .await
                .unwrap_or((0, 0));

            // Collect actionable nodes whose window-local bounds contain the point,
            // then let `select_click_target` pick the innermost *real actuator* —
            // preferring a button over its slightly-smaller inner label (GTK4 nests
            // one inside every button; an area-only pick lands on the inert label
            // and `do_action` silently no-ops). Pre-order keeps containers ahead of
            // children, but the area/role split is what actually disambiguates.
            let mut frames: Vec<(usize, i32, i32, u32, u32, bool)> = Vec::new();
            for (i, v) in visited.iter().enumerate() {
                if v.actions.is_empty()
                    || !v.has_component
                    || v.enabled == Some(false)
                    || is_container_role(&v.role)
                    || is_web_document_role(&v.role)
                    || crate::at_point_policy::is_top_level_shell_role(&v.role)
                {
                    continue;
                }
                let Some(Ok(proxies)) = call(v.acc.proxies()).await else {
                    continue;
                };
                let Some(Ok(comp)) = call(proxies.component()).await else {
                    continue;
                };
                let Some(Ok((x, y, w, h))) = call(comp.get_extents(CoordType::Window)).await else {
                    continue;
                };
                if w <= 0 || h <= 0 {
                    continue;
                }
                let (document_x, document_y) = if v.in_web_doc {
                    web_document_origin
                } else {
                    (0, 0)
                };
                frames.push((
                    i,
                    x + document_x,
                    y + document_y,
                    w as u32,
                    h as u32,
                    is_passive_role(&v.role),
                ));
            }

            let Some(idx) = select_click_target(&frames, win_x, win_y) else {
                return Ok(None);
            };
            let target = &visited[idx];
            if is_focus_taking_role(&target.role) {
                return Ok(None);
            }
            if is_selectable_item_role(&target.role) {
                // A plain click on a file / list item selects it; its own
                // `open` / `activate` is the double-click. Leave it to the
                // caller's real pointer press.
                dlog!(
                    "full-walk hit {:?} {:?} is a selectable item; not firing",
                    target.role,
                    target.name
                );
                return Ok(None);
            }
            let Some(chosen) = activation_index(&target.role, &target.actions) else {
                return Ok(None);
            };
            let ap = target
                .acc
                .proxies()
                .await
                .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?
                .action()
                .await
                .map_err(|e| anyhow!("Action unavailable: {e}"))?;
            match do_action(req, &ap, chosen as i32).await? {
                Some(true) => {}
                Some(false) => {
                    dlog!("doAction declined at point; falling through to the pointer route");
                    return Ok(None);
                }
                None => dlog!("doAction dispatched but not acknowledged in time"),
            }
            Ok(Some(AtPointHit::fired(
                target.actions.get(chosen).cloned().unwrap_or_default(),
                target.role.clone(),
                target.name.clone(),
                target.object_ref.path.clone(),
            )))
        },
        || Ok(None),
    )
}

/// Vision/pixel click that actually lands — the Wayland answer (and a robust
/// GTK4 path generally). Maps a *screen* pixel to the smallest `element_index`
/// whose reconstructed screen frame covers it, then fires that element's
/// primary action via [`perform_action`].
///
/// Why not [`perform_action_at_point`]: that one hit-tests raw
/// `CoordType::Window` extents over an ad-hoc node set and `do_action`s the node
/// it resolves directly. On GTK4 that can land on an inner, non-actuating node
/// (a label inside the button) → a silent no-op that still returns `Some`
/// ("false success"). And on native Wayland there is no virtual-pointer click to
/// fall back to (Mutter drops synthetic pointer events). This routine instead
/// uses the SAME screen-frame reconstruction that `get_window_state` exposes to
/// the agent, via the GNOME Shell helper on Wayland and `_GTK_FRAME_EXTENTS` on
/// X11, and actuates by `element_index`, the click path already verified
/// working. So "click at pixel (x,y)" becomes "click the element the agent sees
/// there", with no pointer injection and no reliance on `CoordType::Screen`
/// (which GTK4 reports as (0,0)).
///
/// `screen_x`/`screen_y` are full-display screen pixels (what the vision
/// screenshot and `get_window_state` frames are in). Returns `Ok(Some(action))`
/// when AT-SPI accepts the action, `Ok(None)` when there is no target or the
/// action is rejected so the caller can fall back to its native injection path.
/// A `doAction` that fails after it was sent is [`InputMayHaveLanded`]: the
/// caller must not click again by another route.
pub fn perform_action_at_screen_point(
    req: crate::input::Request<'_>,
    pid: u32,
    xid: u64,
    screen_x: i32,
    screen_y: i32,
) -> Result<Option<String>> {
    bounded_for(
        INPUT_QUERY_BUDGET,
        async {
            let conn = shared_connection().await?;
            let Collected {
                visited,
                scoped_frame,
                ..
            } = match collect_visited_bounded(conn, pid, xid, None, None).await? {
                Some(walked) => walked,
                None => return Ok(None),
            };
            if !window_scope_proven_async(pid, xid, scoped_frame).await {
                return Err(WindowMembershipUnproven(WINDOW_SCOPE_UNPROVEN).into());
            }

            // Share snapshot correlation and geometry, including renderer-frame
            // rebasing and embedded WebProcess insets. Bounds retain application-
            // wide indices even when only the target window's nodes are emitted.
            let action_nodes: Vec<&Visited> = visited.iter().filter(|v| is_indexable(v)).collect();
            let frames: Vec<_> = element_bounds_for_visited(&visited, pid, xid, scoped_frame)
                .await
                .0
                .into_iter()
                .filter(|&(idx, ..)| {
                    !crate::at_point_policy::is_top_level_shell_role(&action_nodes[idx].role)
                        && action_nodes[idx].enabled != Some(false)
                })
                .map(|(idx, x, y, w, h)| {
                    (idx, x, y, w, h, is_passive_role(&action_nodes[idx].role))
                })
                .collect();

            let Some(idx) = select_click_target(&frames, screen_x, screen_y) else {
                return Ok(None);
            };
            let target = action_nodes[idx];
            let Some(chosen) = activation_index(&target.role, &target.actions) else {
                return Ok(None);
            };
            let ap = target
                .acc
                .proxies()
                .await
                .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?
                .action()
                .await
                .map_err(|e| anyhow!("Action unavailable: {e}"))?;
            match do_action(req, &ap, chosen as i32).await? {
                Some(true) => {}
                // Declined by the toolkit (a closed VCL menu): no accessible
                // hit, so the caller falls through to the real pointer press.
                Some(false) => {
                    dlog!("doAction declined at point; falling through to the pointer route");
                    return Ok(None);
                }
                None => dlog!("doAction dispatched but not acknowledged in time"),
            }
            Ok(target.actions.get(chosen).cloned())
        },
        || Ok(None),
    )
}

/// An X11 background click on these controls needs a pointer press.
/// An AT-SPI action can leave the caret elsewhere or open a combo box
/// popup that grabs the user's keyboard, even when no pointer is available.
pub fn is_focus_taking_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "table cell"
            | "spin button"
            | "text"
            | "entry"
            | "password text"
            | "slider"
            | "combo box"
            | "editbar"
            | "search box"
            | "textbox"
    )
}

/// AT-SPI role names a toolkit gives a tooltip popup (`tool tip` is the
/// canonical spelling; `tooltip` appears in some bridges).
pub(crate) fn is_tooltip_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "tool tip" | "tooltip"
    )
}

/// Roles that draw text/graphics but don't *do* anything when actuated. GTK4
/// nests a `label` inside every `button` with a near-identical (slightly
/// smaller) frame, so an area-only hit-test lands on the inert label —
/// `do_action` is a silent no-op (the "false success"). Treat these as
/// last-resort click targets.
pub(crate) fn is_passive_role(role: &str) -> bool {
    matches!(
        role,
        "label" | "static" | "static text" | "separator" | "filler" | "image" | "icon"
    )
}

/// Pick the `element_index` to actuate for a click at `(px, py)`. `frames` are
/// `(element_index, x, y, w, h, is_passive_label)` in the same coordinate space
/// as the point. Prefers the smallest covering *real actuator*; only falls back
/// to a passive label if nothing else covers the point. Smallest-area within a
/// class wins so the click lands on the button, not its enclosing panel.
/// Right/bottom edges are exclusive (`px < x + w`). `None` if nothing covers it.
pub(crate) fn select_click_target(
    frames: &[(usize, i32, i32, u32, u32, bool)],
    px: i32,
    py: i32,
) -> Option<usize> {
    let mut best_active: Option<(i64, usize)> = None;
    let mut best_passive: Option<(i64, usize)> = None;
    for &(idx, x, y, w, h, passive) in frames {
        let (w, h) = (w as i32, h as i32);
        if px >= x && px < x + w && py >= y && py < y + h {
            let area = (w as i64) * (h as i64);
            let slot = if passive {
                &mut best_passive
            } else {
                &mut best_active
            };
            if slot.map(|(a, _)| area < a).unwrap_or(true) {
                *slot = Some((area, idx));
            }
        }
    }
    best_active.or(best_passive).map(|(_, idx)| idx)
}

/// Error-message prefix when an element offers neither `EditableText` nor
/// `Value`: `os::value` turns to the keyboard on it.
pub const NO_VALUE_ROUTE: &str = "no_value_route";

pub fn is_no_value_route(error: &anyhow::Error) -> bool {
    error.to_string().starts_with(NO_VALUE_ROUTE)
}

/// Spin controls parse their numeric entry on activation. Activating an
/// ordinary text entry can submit its dialog or send a message.
async fn commit_spin_edit(role: &str, proxies: &atspi::proxy::proxy_ext::Proxies<'_>) {
    if !matches!(role, "spin button" | "spin scale") {
        return;
    }
    let Some(Ok(ap)) = call(proxies.action()).await else {
        return;
    };
    let names = action_names(&ap).await;
    if let Some(index) = names
        .iter()
        .position(|name| normalized_action_verb(name) == "activate")
    {
        let _ = call(ap.do_action(index as i32)).await;
    }
}

/// The focus-free write shared by the index and cached-ref entry points.
/// SetValue never calls Component.GrabFocus: GTK may activate and raise the
/// toplevel in response, violating the background contract. Toolkits that
/// expose EditableText only while focused get an honest `NO_VALUE_ROUTE`.
async fn set_value_on(
    acc: &AccessibleProxy<'_>,
    role: &str,
    has_value: bool,
    value: &str,
    label: &str,
) -> Result<()> {
    let proxies = acc
        .proxies()
        .await
        .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?;
    if let Ok(et) = proxies.editable_text().await {
        let toolkit = editable_write_toolkit(acc).await?;
        // Replace whole contents (parity with the Windows/macOS set_value,
        // which overwrite rather than insert at the caret).
        if et.set_text_contents(value).await.unwrap_or(false) {
            commit_spin_edit(role, &proxies).await;
            return Ok(());
        }
        // Some toolkits reject SetTextContents but accept an insert at the
        // caret offset; clear-then-insert as a fallback.
        let off = match proxies.text().await {
            Ok(tp) => tp.caret_offset().await.unwrap_or(0),
            Err(_) => 0,
        };
        match editable_insert_length(toolkit.as_deref(), value) {
            Some(len) if et.insert_text(off, value, len).await.unwrap_or(false) => {
                commit_spin_edit(role, &proxies).await;
                return Ok(());
            }
            Some(_) => {}
            None => dlog!("toolkit unknown, no safe InsertText length for non-ASCII value"),
        }
    }
    if has_value {
        let v: f64 = value
            .parse()
            .map_err(|_| anyhow!("value '{value}' is not numeric for a Value element"))?;
        proxies
            .value()
            .await
            .map_err(|e| anyhow!("Value unavailable: {e}"))?
            .set_current_value(v)
            .await
            .map_err(|e| anyhow!("setCurrentValue failed: {e}"))?;
        return Ok(());
    }
    Err(anyhow!(
        "{NO_VALUE_ROUTE}: {label} exposes neither EditableText nor Value"
    ))
}

pub fn set_value(pid: u32, idx: usize, value: &str) -> Result<()> {
    bounded_for(
        INDEX_RESOLVE_BUDGET,
        async {
            let conn = shared_connection().await?;
            let visited = walk_before_write(collect_visited(conn, pid))
                .await?
                .ok_or_else(|| anyhow!("no AT-SPI application for pid {pid}"))?;
            let action_nodes: Vec<&Visited> = visited.iter().filter(|v| is_indexable(v)).collect();
            let target = action_nodes.get(idx).ok_or_else(|| {
                anyhow!("element {idx} not found (total: {})", action_nodes.len())
            })?;
            set_value_on(
                &target.acc,
                &target.role,
                target.has_value,
                value,
                &format!("element {idx}"),
            )
            .await
        },
        || {
            Err(anyhow!(
                "set_value timed out for pid {pid} (app unresponsive to AT-SPI)"
            ))
        },
    )
}

/// [`set_value`] on a snapshot-cached element identity (the exact object the
/// caller's `element_index` named, not the same ordinal in a fresh walk).
pub fn set_value_ref(object_ref: &ObjectRef, value: &str) -> Result<()> {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (acc, role) = live_accessible(conn, object_ref).await?;
            let ifaces = match call(acc.get_interfaces()).await {
                Some(Ok(ifaces)) => ifaces,
                _ => return Err(anyhow!("cached element interfaces unavailable")),
            };
            set_value_on(
                &acc,
                &role,
                ifaces.contains(Interface::Value),
                value,
                "cached element",
            )
            .await
        },
        || Err(anyhow!("set_value (cached element) timed out")),
    )
}

/// Error prefix: a selection container (combo box, list) has no option
/// with the requested text.
pub const NO_SUCH_OPTION: &str = "no_such_option";

pub fn is_no_such_option(error: &anyhow::Error) -> bool {
    error.to_string().starts_with(NO_SUCH_OPTION)
}

/// Options scanned under one combo box or list.
const OPTION_SCAN_CAP: usize = 200;

fn is_option_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "menu item" | "check menu item" | "radio menu item" | "list item" | "option"
    )
}

/// A combo box's options live in a child menu (GTK) or list (Qt).
fn is_option_container_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "menu" | "popup menu" | "list" | "list box" | "window"
    )
}

/// Index of the option `value` names: an exact match first, then one that
/// differs only in case or surrounding space.
pub fn match_option(names: &[String], value: &str) -> Option<usize> {
    names.iter().position(|name| name == value).or_else(|| {
        let wanted = value.trim().to_lowercase();
        names
            .iter()
            .position(|name| name.trim().to_lowercase() == wanted)
    })
}

/// Outcome of picking an option of a selection container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OptionPick {
    /// The option was selected or activated.
    Picked { name: String },
    /// No option has that text; nothing was changed.
    NoMatch { options: Vec<String> },
    /// Every read of the element answered, and it lists no options.
    NoOptions,
    /// No options could be read (or selected): a read failed or timed out,
    /// or the element has no selection route.
    Unavailable,
}

/// A pick was sent to the toolkit, which then failed or did not answer in
/// time: the option may be set. Not a failure to route around
/// or report as "nothing changed".
#[derive(Debug)]
pub struct OptionPickSent(pub String);
impl std::fmt::Display for OptionPickSent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for OptionPickSent {}

/// Send a pick and read the toolkit's answer: `true` picked, `false` refused
/// (nothing changed). A reply saying the option is gone means it never ran.
/// Any other error reply, or no answer, is [`OptionPickSent`].
async fn send_pick(
    request: &str,
    name: &str,
    pick: impl std::future::Future<Output = atspi::zbus::Result<bool>>,
) -> Result<OptionPick> {
    // `call` gives up without sending once the deadline has passed.
    if deadline_passed() {
        return Err(anyhow!(
            "{request} for option {name:?} was not sent in time"
        ));
    }
    let error = match call(pick).await {
        Some(Ok(true)) => {
            return Ok(OptionPick::Picked {
                name: name.to_owned(),
            })
        }
        Some(Ok(false)) => return Err(anyhow!("{request} was refused for option {name:?}")),
        Some(Err(error)) => error,
        None => {
            return Err(OptionPickSent(format!(
                "{request} for option {name:?} did not answer in time"
            ))
            .into())
        }
    };
    let failed = format!("{request} for option {name:?} failed: {error}");
    match &error {
        atspi::zbus::Error::MethodError(reply, ..)
            if matches!(
                reply.as_str(),
                "org.freedesktop.DBus.Error.UnknownObject"
                    | "org.freedesktop.DBus.Error.UnknownMethod"
                    | "org.freedesktop.DBus.Error.UnknownInterface"
                    | "org.freedesktop.DBus.Error.ServiceUnknown"
            ) =>
        {
            Err(anyhow!(failed))
        }
        _ => Err(OptionPickSent(failed).into()),
    }
}

struct OptionNode {
    oref: RawObjectRef,
    name: String,
    /// Position among its container's children: the model row of a GTK
    /// combo box, which its `Selection.SelectChild` takes.
    index: i32,
}

/// The options [`list_options`] found, and whether every read it made
/// answered: an incomplete scan with no options proves nothing about the
/// element.
struct OptionScan {
    options: Vec<OptionNode>,
    complete: bool,
}

/// The options under `oref`: item children, or the items of its popup menu
/// or list child (one level down), in order.
async fn list_options(conn: &AccessibilityConnection, oref: &RawObjectRef) -> OptionScan {
    let zconn = conn.connection();
    let mut scan = OptionScan {
        options: Vec::new(),
        complete: true,
    };
    let Some(Ok(children)) = call(raw_children(zconn, oref)).await else {
        scan.complete = false;
        return scan;
    };
    for (position, child) in children.into_iter().enumerate() {
        if scan.options.len() >= OPTION_SCAN_CAP {
            break;
        }
        let Some(Ok(acc)) = call(accessible_for(conn, &child)).await else {
            scan.complete = false;
            continue;
        };
        let Some(Ok(role)) = accessible_role_name(&acc).await else {
            scan.complete = false;
            continue;
        };
        if is_option_role(&role) {
            let name = call(acc.name())
                .await
                .and_then(|r| r.ok())
                .unwrap_or_default();
            scan.options.push(OptionNode {
                oref: child,
                name,
                index: position as i32,
            });
            continue;
        }
        if !is_option_container_role(&role) {
            continue;
        }
        let Some(Ok(items)) = call(raw_children(zconn, &child)).await else {
            scan.complete = false;
            continue;
        };
        for (index, item) in items.into_iter().enumerate() {
            if scan.options.len() >= OPTION_SCAN_CAP {
                break;
            }
            let Some(Ok(item_acc)) = call(accessible_for(conn, &item)).await else {
                scan.complete = false;
                continue;
            };
            let Some(Ok(item_role)) = accessible_role_name(&item_acc).await else {
                scan.complete = false;
                continue;
            };
            if !is_option_role(&item_role) {
                continue;
            }
            let name = call(item_acc.name())
                .await
                .and_then(|r| r.ok())
                .unwrap_or_default();
            scan.options.push(OptionNode {
                oref: item,
                name,
                index: index as i32,
            });
        }
    }
    scan
}

/// Pick the option `value` names on a snapshot-cached selection container
/// (a GTK combo box) through its own `Selection.SelectChild`: the toolkit
/// sets the active row and emits its `changed` signal, focus-free and
/// without opening the popup.
pub fn select_option_ref(object_ref: &ObjectRef, value: &str) -> Result<OptionPick> {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (acc, role) = live_accessible(conn, object_ref).await?;
            let ifaces = match call(acc.get_interfaces()).await {
                Some(Ok(ifaces)) => ifaces,
                _ => return Ok(OptionPick::Unavailable),
            };
            if !ifaces.contains(Interface::Selection) {
                // Chromium exposes HTML options through the collapsed
                // combo's child menu. Their exact "select" action works
                // without opening a popup or moving keyboard focus.
                return if chromium_combo(&acc, &role).await {
                    activate_option(conn, object_ref, value, true).await
                } else {
                    Ok(OptionPick::Unavailable)
                };
            }
            let options = list_options(conn, &raw_ref(object_ref)).await.options;
            if options.is_empty() {
                return Ok(OptionPick::Unavailable);
            }
            let names: Vec<String> = options.iter().map(|o| o.name.clone()).collect();
            let Some(found) = match_option(&names, value) else {
                return Ok(OptionPick::NoMatch { options: names });
            };
            let option = &options[found];
            let proxies = acc
                .proxies()
                .await
                .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?;
            let selection = proxies
                .selection()
                .await
                .map_err(|e| anyhow!("Selection unavailable: {e}"))?;
            send_pick(
                &format!("Selection.SelectChild({})", option.index),
                &option.name,
                selection.select_child(option.index),
            )
            .await
        },
        || Err(anyhow!("select option (cached element) timed out")),
    )
}

async fn chromium_combo(acc: &AccessibleProxy<'_>, role: &str) -> bool {
    role.eq_ignore_ascii_case("combo box")
        && toolkit_of(acc)
            .await
            .is_some_and(|s| s.eq_ignore_ascii_case("Chromium"))
}

/// Chromium advertises a literal "select" on the menu items in an
/// HTML select. Only accept it for a matched menu option. It
/// must not become a general-purpose click verb (e.g. text.select).
fn option_activation_index(role: &str, actions: &[String]) -> Option<usize> {
    activation_index(role, actions).or_else(|| {
        if role.trim().eq_ignore_ascii_case("menu item") {
            actions
                .iter()
                .position(|a| a.trim().eq_ignore_ascii_case("select"))
        } else {
            None
        }
    })
}

/// Activate the option `value` names in the open popup of a snapshot-cached
/// combo box (its items exist and act only while it is open): the option's
/// own click/activate action selects it and closes the popup.
pub fn activate_option_ref(object_ref: &ObjectRef, value: &str) -> Result<OptionPick> {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            live_accessible(conn, object_ref).await?;
            activate_option(conn, object_ref, value, false).await
        },
        || Err(anyhow!("activate option (cached element) timed out")),
    )
}

async fn activate_option(
    conn: &AccessibilityConnection,
    object_ref: &ObjectRef,
    value: &str,
    closed: bool,
) -> Result<OptionPick> {
    let scan = list_options(conn, &raw_ref(object_ref)).await;
    if closed && (!scan.complete || scan.options.len() >= OPTION_SCAN_CAP) {
        return Err(anyhow!("incomplete list of options"));
    }
    let options = scan.options;
    if options.is_empty() {
        return Ok(if scan.complete {
            OptionPick::NoOptions
        } else {
            OptionPick::Unavailable
        });
    }
    let names: Vec<String> = options.iter().map(|o| o.name.clone()).collect();
    let Some(found) = match_option(&names, value) else {
        return Ok(OptionPick::NoMatch { options: names });
    };
    let option = &options[found];
    if closed
        && names
            .iter()
            .filter(|name| name.trim().eq_ignore_ascii_case(option.name.trim()))
            .count()
            > 1
    {
        return Err(anyhow!("ambiguous option {value:?}"));
    }
    let acc = match call(accessible_for(conn, &option.oref)).await {
        Some(Ok(acc)) => acc,
        _ => return Err(anyhow!("option {:?} is gone", option.name)),
    };
    let role = accessible_role_name(&acc)
        .await
        .and_then(|r| r.ok())
        .unwrap_or_default();
    let proxies = acc
        .proxies()
        .await
        .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?;
    let ap = proxies
        .action()
        .await
        .map_err(|e| anyhow!("option {:?} has no Action: {e}", option.name))?;
    let actions = action_names(&ap).await;
    let chosen = if closed {
        // Never use a generic click on a hidden control. Confirm the
        // matched object still names this enabled menu item before input.
        if !role.eq_ignore_ascii_case("menu item")
            || !matches!(call(acc.name()).await, Some(Ok(name)) if name == option.name)
            || !matches!(call(acc.get_state()).await, Some(Ok(state)) if is_enabled_state(&state))
        {
            return Err(anyhow!("option {value:?} changed or is disabled"));
        }
        actions
            .iter()
            .position(|a| a.eq_ignore_ascii_case("select"))
    } else {
        option_activation_index(&role, &actions)
    }
    .ok_or_else(|| anyhow!("option {:?} advertises no activation action", option.name))?;
    send_pick(
        "the option's action",
        &option.name,
        ap.do_action(chosen as i32),
    )
    .await
}

/// Whether a snapshot-cached combo box's popup is open: any of its options
/// is SHOWING.
pub fn options_showing_ref(object_ref: &ObjectRef) -> bool {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            for option in list_options(conn, &raw_ref(object_ref)).await.options {
                if let Some(Ok(acc)) = call(accessible_for(conn, &option.oref)).await {
                    if let Some(Ok(state)) = call(acc.get_state()).await {
                        if is_showing_state(&state) {
                            return Ok(true);
                        }
                    }
                }
            }
            Ok(false)
        },
        || Ok(false),
    )
    .unwrap_or(false)
}

/// Name of the selected child of a `Selection` element (a combo box's
/// active option), for observations and the `set_value` read-back.
async fn selected_child_name(
    conn: &AccessibilityConnection,
    selection: &SelectionProxy<'_>,
) -> Option<String> {
    if call(selection.n_selected_children()).await?.ok()? < 1 {
        return None;
    }
    let child = call(selection.get_selected_child(0)).await?.ok()?;
    let raw = RawObjectRef::from_atspi(&child)?;
    let acc = call(accessible_for(conn, &raw)).await?.ok()?;
    call(acc.name()).await?.ok()
}

#[derive(Clone, Copy)]
struct ValueRead {
    value: bool,
    text: bool,
    selection: bool,
    anchor_caret: bool,
}

async fn read_value_on(
    conn: &AccessibilityConnection,
    acc: &AccessibleProxy<'_>,
    role: &str,
    proxies: &atspi::proxy::proxy_ext::Proxies<'_>,
    object_ref: Option<&ObjectRef>,
    opts: ValueRead,
) -> ReadbackValue {
    if opts.value {
        if let Some(Ok(vp)) = call(proxies.value()).await {
            if let Some(Ok(v)) = call(vp.current_value()).await {
                return ReadbackValue::Complete(format_value(v));
            }
        }
    }
    let role_lower = role.to_ascii_lowercase();
    if opts.text && !is_password_role(&role_lower) {
        if let Some(Ok(tp)) = call(proxies.text()).await {
            // Require a real non-negative character count: defaulting an error
            // or timeout to 0 would fabricate an empty string and turn a lost
            // read into a false suspected_noop.
            if let Some(count) = call(tp.character_count())
                .await
                .and_then(Result::ok)
                .filter(|&count| count >= 0)
            {
                let terminal = is_terminal_role(&role_lower);
                let (start, end, truncated) = if opts.anchor_caret {
                    let caret = if count > TEXT_READ_CAP && !terminal {
                        call(tp.caret_offset()).await.and_then(Result::ok)
                    } else {
                        None
                    };
                    readback_text_range(count, caret, terminal, TEXT_READ_CAP)
                } else {
                    let (start, end) = text_read_range(count, terminal);
                    (start, end, count > TEXT_READ_CAP)
                };
                if let Some(Ok(t)) = call(tp.get_text(start, end)).await {
                    // Chromium can expose only the embedded menu object
                    // here, even after a successful selection. Try
                    // Selection below instead of reporting a mismatch.
                    if !role.eq_ignore_ascii_case("combo box") || t != "\u{fffc}" {
                        return if truncated {
                            ReadbackValue::Truncated(t)
                        } else {
                            ReadbackValue::Complete(normalize_text_readback(t))
                        };
                    }
                }
            }
        }
    }
    if opts.selection {
        let selected = match call(proxies.selection()).await {
            Some(Ok(selection)) => selected_child_name(conn, &selection).await,
            _ => None,
        };
        return selected.map_or(ReadbackValue::Unavailable, ReadbackValue::Complete);
    }
    if let Some(object_ref) = object_ref {
        if chromium_combo(acc, role).await {
            // Text is just the embedded-object marker on a select.
            for option in list_options(conn, &raw_ref(object_ref)).await.options {
                let Some(Ok(item)) = call(accessible_for(conn, &option.oref)).await else {
                    continue;
                };
                if matches!(call(item.get_state()).await, Some(Ok(state)) if state.contains(State::Selected))
                {
                    return ReadbackValue::Complete(option.name);
                }
            }
        }
    }
    ReadbackValue::Unavailable
}

async fn read_before_write(
    conn: &AccessibilityConnection,
    acc: &AccessibleProxy<'_>,
    role: &str,
    opts: ValueRead,
    text: &str,
) -> ReadbackValue {
    if text.trim().is_empty() || (!opts.value && !opts.text) {
        return ReadbackValue::Unavailable;
    }
    let read = async {
        let Some(Ok(proxies)) = call(acc.proxies()).await else {
            return ReadbackValue::Unavailable;
        };
        read_value_on(conn, acc, role, &proxies, None, opts).await
    };
    before_write_reserve(read)
        .await
        .unwrap_or(ReadbackValue::Unavailable)
}

/// Current value of a cached element for read-back after a write: the
/// `Value` interface's number, else the `Text` content. `None` when the
/// element exposes neither (or does not answer in time). A password field's
/// Text is its mask (Chromium's bullets), never what was typed, so as in
/// [`promote_text_content`] it is not read back as the value; placeholder-only
/// ATK `\u{fffc}` text on an empty rich-text container reads back as `""`.
pub fn read_value_ref(object_ref: &ObjectRef) -> Result<Option<String>> {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (acc, role) = live_accessible(conn, object_ref).await?;
            let ifaces = match call(acc.get_interfaces()).await {
                Some(Ok(ifaces)) => ifaces,
                _ => return Ok(None),
            };
            let proxies = match call(acc.proxies()).await {
                Some(Ok(proxies)) => proxies,
                _ => return Ok(None),
            };
            let opts = ValueRead {
                value: ifaces.contains(Interface::Value),
                text: ifaces.contains(Interface::Text),
                selection: ifaces.contains(Interface::Selection),
                anchor_caret: false,
            };
            Ok(
                read_value_on(conn, &acc, &role, &proxies, Some(object_ref), opts)
                    .await
                    .into_option(),
            )
        },
        || Err(anyhow!("read_value (cached element) timed out")),
    )
}

/// The AT-SPI object signals of one accessible, or of a whole application, as
/// reasons to read a fact again. Nothing is subscribed until a first read of
/// the fact did not hold.
pub(crate) struct Changes {
    bus: String,
    path: Option<String>,
    /// `Some(None)` once a subscription failed.
    signals: Option<Option<Signals>>,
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

    async fn subscribe(&self, connection: &zbus::Connection) -> zbus::Result<Signals> {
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
    async fn pause_on(&mut self, connection: &zbus::Connection, unfed: Duration, left: Duration) {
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

/// Poll `object_ref` briefly after an accepted AT-SPI text write and classify
/// whether `text` landed. Synchronous toolkits confirm on the first read with
/// no sleep; async toolkits (such as Firefox/Gecko e10s) are given up to
/// [`READBACK_SETTLE_BUDGET`] before a non-matching complete value is reported
/// as [`ReadbackVerdict::Mismatch`].
pub(crate) fn verify_typed_ref(
    object_ref: &ObjectRef,
    text: &str,
    before: &ReadbackValue,
) -> ReadbackVerdict {
    if text.trim().is_empty() {
        return ReadbackVerdict::Unverifiable;
    }
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (acc, role) = live_accessible(conn, object_ref).await?;
            let Some(Ok(ifaces)) = call(acc.get_interfaces()).await else {
                return Ok(ReadbackVerdict::Unverifiable);
            };
            let Some(Ok(proxies)) = call(acc.proxies()).await else {
                return Ok(ReadbackVerdict::Unverifiable);
            };
            let opts = ValueRead {
                value: ifaces.contains(Interface::Value),
                text: ifaces.contains(Interface::Text),
                selection: false,
                anchor_caret: true,
            };
            let budget = READBACK_SETTLE_BUDGET.min(remaining_budget());
            let mut changes = Changes::of(object_ref);
            Ok(poll_readback(
                text,
                before,
                budget,
                async |left| {
                    let bus = conn.connection();
                    changes.pause_on(bus, READBACK_POLL_INTERVAL, left).await;
                },
                || read_value_on(conn, &acc, &role, &proxies, None, opts),
            )
            .await)
        },
        || Ok(ReadbackVerdict::Unverifiable),
    )
    .unwrap_or(ReadbackVerdict::Unverifiable)
}

/// Resolve the unique AT-SPI top-level frame matching KWin window `(pid, xid)`.
///
/// Calling this before activation also initializes the shared AT-SPI connection
/// and focus tracker so subsequent `object:state-changed:focused` events are
/// recorded in [`logged_focus`]. Returns `None` for popups, absent AT-SPI buses,
/// unregistered processes, timeouts, or ambiguous window titles.
pub(crate) fn resolve_kwin_frame_ref(pid: u32, xid: u64, budget: Duration) -> Option<ObjectRef> {
    if pid == 0
        || xid == 0
        || budget.is_zero()
        || crate::wayland::kwin_capture::popup_owner(xid).is_some()
    {
        return None;
    }
    bounded_for(
        budget,
        async {
            let Ok(Ok(conn)) = tokio::time::timeout(remaining_budget(), shared_connection()).await
            else {
                return Ok(None);
            };
            let Ok(Some(resolved)) = resolve_app_for_pid(conn, pid, xid).await else {
                return Ok(None);
            };
            let Some(seeds) = (match resolved.children {
                Some(seeds) => Some(seeds),
                None => application_frames(&resolved.app).await,
            }) else {
                return Ok(None);
            };
            let ordinal = match resolved.scoped_frame {
                Some(ordinal) => ordinal,
                None => match resolve_window_frame(conn, pid, xid, &seeds).await {
                    Some(ordinal) => ordinal,
                    None => return Ok(None),
                },
            };
            let Some(frame) = seeds.get(ordinal) else {
                return Ok(None);
            };
            Ok(Some(ObjectRef {
                bus: frame.name.clone(),
                path: frame.path.clone(),
            }))
        },
        || Ok(None),
    )
    .ok()
    .flatten()
}

async fn has_focused_descendant(
    conn: &AccessibilityConnection,
    frame_acc: &AccessibleProxy<'_>,
    frame_raw: &RawObjectRef,
    max_nodes: usize,
) -> bool {
    let mut queue = std::collections::VecDeque::new();
    let mut seen = std::collections::HashSet::new();
    seen.insert(frame_raw.path.clone());
    if let Some(Ok(children)) = call(frame_acc.get_children()).await {
        for child in children {
            let Some(child_raw) = RawObjectRef::from_atspi(&child) else {
                continue;
            };
            if child_raw.name == frame_raw.name && seen.insert(child_raw.path.clone()) {
                queue.push_back(child_raw);
            }
        }
    }
    let mut visited = 0usize;
    while let Some(current) = queue.pop_front() {
        if visited >= max_nodes || deadline_passed() {
            break;
        }
        visited += 1;
        let Some(Ok(acc)) = call(accessible_for(conn, &current)).await else {
            continue;
        };
        if matches!(call(acc.get_state()).await, Some(Ok(state)) if state.contains(State::Focused))
        {
            note_focus_event(&frame_raw.name, &current.path, true);
            return true;
        }
        if let Some(Ok(children)) = call(acc.get_children()).await {
            for child in children {
                let Some(child_raw) = RawObjectRef::from_atspi(&child) else {
                    continue;
                };
                if child_raw.name == frame_raw.name && seen.insert(child_raw.path.clone()) {
                    queue.push_back(child_raw);
                }
            }
        }
    }
    false
}

/// Probe whether `frame` currently reports `State::Active` (or `State::Focused`),
/// or whether a verified descendant inside `frame` reports `State::Focused`.
///
/// Checks [`logged_focus`] first (O(1)). When [`logged_focus`] has no entry for the
/// application's bus (for example on cold start before `spawn_focus_tracker`
/// observes a focus transition), falls back to a tightly bounded BFS inside
/// `frame` so a live focused descendant does not report `Pending`.
pub(crate) fn probe_kwin_frame_focus(
    frame: &ObjectRef,
    budget: Duration,
) -> crate::kwin_input_ready::ClientFocus {
    probe_kwin_frame_focus_inner(frame, budget, true)
}

/// Perform a single bounded `GetState` round-trip against `frame` without
/// scanning descendants, so post-send focus-restore synchronization never walks
/// a large tree when the return value is unused.
pub(crate) fn sync_kwin_frame(frame: &ObjectRef, budget: Duration) {
    let _ = probe_kwin_frame_focus_inner(frame, budget, false);
}

fn probe_kwin_frame_focus_inner(
    frame: &ObjectRef,
    budget: Duration,
    check_descendants: bool,
) -> crate::kwin_input_ready::ClientFocus {
    use crate::kwin_input_ready::ClientFocus;
    use std::sync::atomic::{AtomicBool, Ordering};
    const MAX_FOCUS_PROBE_BFS_NODES: usize = 256;

    if budget.is_zero() {
        return ClientFocus::Unresponsive;
    }
    let frame = frame.clone();
    // Once `frame`'s `GetState` replies, the client's event loop is proven
    // alive; a subsequent timeout while scanning descendants must report
    // `Pending` rather than falsely flagging a healthy client `Unresponsive`.
    let frame_answered = AtomicBool::new(false);
    let answered_ref = &frame_answered;
    bounded_for(
        budget,
        async move {
            let Ok(Ok(conn)) = tokio::time::timeout(remaining_budget(), shared_connection()).await
            else {
                return Ok(ClientFocus::Unavailable);
            };
            let frame_raw = raw_ref(&frame);
            let Some(Ok(acc)) = call(accessible_for(conn, &frame_raw)).await else {
                return Ok(if deadline_passed() {
                    ClientFocus::Unresponsive
                } else {
                    ClientFocus::Unavailable
                });
            };
            match call(acc.get_state()).await {
                Some(Ok(state))
                    if state.contains(State::Active) || state.contains(State::Focused) =>
                {
                    return Ok(ClientFocus::Ready);
                }
                Some(Ok(_)) => answered_ref.store(true, Ordering::Relaxed),
                Some(Err(_)) => return Ok(ClientFocus::Unavailable),
                None => return Ok(ClientFocus::Unresponsive),
            }
            if !check_descendants {
                return Ok(ClientFocus::Pending);
            }
            let focused_path = logged_focus(&frame.bus);
            if let Some(path) = focused_path {
                let node_raw = RawObjectRef {
                    name: frame.bus.clone(),
                    path: path.clone(),
                };
                if let Some(Ok(node_acc)) = call(accessible_for(conn, &node_raw)).await {
                    if matches!(call(node_acc.get_state()).await, Some(Ok(state)) if state.contains(State::Focused))
                        && (path == frame.path
                            || hit_test::is_ancestor_of(conn, &frame_raw, &node_raw).await)
                    {
                        return Ok(ClientFocus::Ready);
                    }
                }
            } else if !deadline_passed()
                && has_focused_descendant(conn, &acc, &frame_raw, MAX_FOCUS_PROBE_BFS_NODES).await
            {
                return Ok(ClientFocus::Ready);
            }
            Ok(ClientFocus::Pending)
        },
        || {
            Ok(if frame_answered.load(Ordering::Relaxed) {
                ClientFocus::Pending
            } else {
                ClientFocus::Unresponsive
            })
        },
    )
    .unwrap_or(ClientFocus::Unavailable)
}

async fn editable_readback_snapshot(
    conn: &AccessibilityConnection,
    acc: &AccessibleProxy<'_>,
    state: &atspi::StateSet,
    object_ref: ObjectRef,
) -> Option<WrittenEditable> {
    if !state.contains(State::Editable) {
        return None;
    }
    let role = accessible_role_name(acc).await.and_then(Result::ok)?;
    let role_lower = role.to_ascii_lowercase();
    if is_password_role(&role_lower) || is_terminal_role(&role_lower) {
        return None;
    }
    let ifaces = call(acc.get_interfaces()).await?.ok()?;
    let has_value = ifaces.contains(Interface::Value);
    let has_text = ifaces.contains(Interface::Text);
    if !has_value && !has_text {
        return None;
    }
    let opts = ValueRead {
        value: has_value,
        text: has_text,
        selection: false,
        anchor_caret: true,
    };
    let proxies = call(acc.proxies()).await?.ok()?;
    let before = read_value_on(conn, acc, &role, &proxies, None, opts).await;
    if matches!(before, ReadbackValue::Unavailable) {
        return None;
    }
    Some(WrittenEditable { object_ref, before })
}

/// Snapshot the current readable value of an explicit cached accessible if it
/// is a writable editable (non-password, non-terminal).
pub(crate) fn snapshot_editable_ref(
    object_ref: &ObjectRef,
    text: &str,
    budget: Duration,
) -> Option<WrittenEditable> {
    if budget.is_zero() || !cua_driver_core::typed_text::supports_key_readback(text) {
        return None;
    }
    let object_ref = object_ref.clone();
    bounded_for(
        budget,
        async move {
            let Ok(Ok(conn)) = tokio::time::timeout(remaining_budget(), shared_connection()).await
            else {
                return Ok(None);
            };
            let raw = raw_ref(&object_ref);
            let Some(Ok(acc)) = call(accessible_for(conn, &raw)).await else {
                return Ok(None);
            };
            let Some(Ok(state)) = call(acc.get_state()).await else {
                return Ok(None);
            };
            Ok(editable_readback_snapshot(conn, &acc, &state, object_ref).await)
        },
        || Ok(None),
    )
    .ok()
    .flatten()
}

/// Snapshot the focused writable editable inside `frame` before sending keys.
///
/// Checks [`logged_focus`] first (O(1)) and falls back to a tightly bounded BFS
/// strictly inside `frame` (at most 256 nodes within `budget`) when the focus
/// event log has no live entry. Never picks an unfocused editable.
pub(crate) fn snapshot_focused_editable_in_frame(
    frame: &ObjectRef,
    text: &str,
    budget: Duration,
) -> Option<WrittenEditable> {
    const MAX_BFS_NODES: usize = 256;
    if budget.is_zero() || !cua_driver_core::typed_text::supports_key_readback(text) {
        return None;
    }
    let frame = frame.clone();
    bounded_for(
        budget,
        async move {
            let Ok(Ok(conn)) = tokio::time::timeout(remaining_budget(), shared_connection()).await
            else {
                return Ok(None);
            };
            let frame_raw = raw_ref(&frame);
            let logged = logged_focus(&frame.bus);
            if let Some(path) = logged {
                let node_raw = RawObjectRef {
                    name: frame.bus.clone(),
                    path: path.clone(),
                };
                if let Some(Ok(acc)) = call(accessible_for(conn, &node_raw)).await {
                    if let Some(Ok(state)) = call(acc.get_state()).await {
                        if state.contains(State::Focused)
                            && (path == frame.path
                                || hit_test::is_ancestor_of(conn, &frame_raw, &node_raw).await)
                        {
                            let oref = ObjectRef {
                                bus: frame.bus.clone(),
                                path: path.clone(),
                            };
                            let snapshot =
                                editable_readback_snapshot(conn, &acc, &state, oref).await;
                            if snapshot.is_some() || path != frame.path {
                                return Ok(snapshot);
                            }
                        }
                    }
                }
            }
            let mut queue = std::collections::VecDeque::new();
            let mut seen = std::collections::HashSet::new();
            seen.insert(frame_raw.path.clone());
            queue.push_back(frame_raw);
            let mut visited = 0usize;
            while let Some(current) = queue.pop_front() {
                if visited >= MAX_BFS_NODES || deadline_passed() {
                    break;
                }
                visited += 1;
                let Some(Ok(acc)) = call(accessible_for(conn, &current)).await else {
                    continue;
                };
                if let Some(Ok(state)) = call(acc.get_state()).await {
                    if state.contains(State::Focused) {
                        let oref = ObjectRef {
                            bus: current.name.clone(),
                            path: current.path.clone(),
                        };
                        if let Some(snapshot) =
                            editable_readback_snapshot(conn, &acc, &state, oref).await
                        {
                            return Ok(Some(snapshot));
                        }
                    }
                }
                if let Some(Ok(children)) = call(acc.get_children()).await {
                    for child in children {
                        let Some(child_raw) = RawObjectRef::from_atspi(&child) else {
                            continue;
                        };
                        if child_raw.name == frame.bus && seen.insert(child_raw.path.clone()) {
                            queue.push_back(child_raw);
                        }
                    }
                }
            }
            Ok(None)
        },
        || Ok(None),
    )
    .ok()
    .flatten()
}

/// Perform a single bounded read-back of `object_ref` without internal polling,
/// so callers on a blocking thread can interleave compositor focus checks
/// without blocking the single-threaded AT-SPI Tokio runtime.
pub(crate) fn read_readback_ref(object_ref: &ObjectRef, budget: Duration) -> ReadbackValue {
    if budget.is_zero() {
        return ReadbackValue::Unavailable;
    }
    let object_ref = object_ref.clone();
    bounded_for(
        budget,
        async move {
            let Ok(Ok(conn)) = tokio::time::timeout(remaining_budget(), shared_connection()).await
            else {
                return Ok(ReadbackValue::Unavailable);
            };
            let (acc, role) = live_accessible(conn, &object_ref).await?;
            let Some(Ok(ifaces)) = call(acc.get_interfaces()).await else {
                return Ok(ReadbackValue::Unavailable);
            };
            let Some(Ok(proxies)) = call(acc.proxies()).await else {
                return Ok(ReadbackValue::Unavailable);
            };
            let opts = ValueRead {
                value: ifaces.contains(Interface::Value),
                text: ifaces.contains(Interface::Text),
                selection: false,
                anchor_caret: true,
            };
            Ok(read_value_on(conn, &acc, &role, &proxies, None, opts).await)
        },
        || Ok(ReadbackValue::Unavailable),
    )
    .unwrap_or(ReadbackValue::Unavailable)
}

/// Resolve element `idx` against a fresh walk and read its screen bounds.
/// `xid != 0` walks the caller's window FIRST — the same visiting order (and
/// therefore the same index space) `get_window_state` used for the snapshot
/// the index came from; an application-wide pre-order would number a
/// multi-window app (GIMP's docks, LibreOffice dialogs) differently.
/// Screen bounds a walk resolved are usable for a pointer action only when
/// they have a real size and intersect the display. `display` is `None` when
/// the display size is unknown (Wayland); the size check still applies.
pub(crate) fn walk_bounds_usable(
    bounds: Option<(i32, i32, u32, u32)>,
    display: Option<(u32, u32)>,
) -> Option<(i32, i32, u32, u32)> {
    let (x, y, w, h) = bounds?;
    if w == 0 || h == 0 {
        return None;
    }
    if let Some((dw, dh)) = display {
        let right = i64::from(x) + i64::from(w);
        let bottom = i64::from(y) + i64::from(h);
        if x >= dw as i32 || y >= dh as i32 || right <= 0 || bottom <= 0 {
            return None;
        }
    }
    Some((x, y, w, h))
}

fn require_exact_origin(offset: Option<(i32, i32)>, xid: u64, required: bool) -> Result<()> {
    if offset.is_none() && required {
        return Err(anyhow!(
            "window {xid} has no exact frame from the GNOME Shell helper"
        ));
    }
    Ok(())
}

fn element_bounds_by_walk(
    pid: u32,
    xid: u64,
    element: &WindowElement,
) -> Result<(i32, i32, u32, u32)> {
    // Synchronous X11 lookups stay on the caller's blocking thread, outside
    // the AT-SPI runtime.
    let (offset, x11_gtk) = window_to_screen_offset_with_x11_gtk(pid, xid, None);
    require_exact_origin(offset, xid, exact_wayland_origin_required(xid))?;
    let display = (!crate::wayland::is_wayland())
        .then(x11_display_size)
        .flatten();
    bounded_for(
        INDEX_RESOLVE_BUDGET,
        async {
            let conn = shared_connection().await?;
            let Collected {
                visited,
                scoped_frame,
                ..
            } = collect_visited_bounded(conn, pid, xid, None, None)
                .await?
                .ok_or_else(|| anyhow!("no AT-SPI application for pid {pid}"))?;
            let toplevel = scoped_toplevel(&visited, scoped_frame).map(|node| &node.acc);
            let offset = mutter_origin(pid, xid, toplevel).await.or(offset);
            let web_document_origin = web_document_origin_for_visited(&visited, pid, xid, None)
                .await
                .unwrap_or((0, 0));
            let target = element.require(&visited)?;
            gnome_window_bound_element_async(pid, xid, target.frame_ordinal, scoped_frame).await?;
            let offset = if let Some(gtk) = x11_gtk {
                match unambiguous_top_level_frame(
                    &visited,
                    scoped_frame.or(Some(target.frame_ordinal)),
                ) {
                    Some(frame) => {
                        resolve_x11_frame_offset(&frame.acc, gtk.geometry, gtk.extents, display)
                            .await
                            .map(|resolved| resolved.origin)
                            .or(offset)
                    }
                    None => offset,
                }
            } else {
                offset
            };
            if !target.has_component {
                return Err(anyhow!("the element exposes no Component interface"));
            }
            let comp = target
                .acc
                .proxies()
                .await
                .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?
                .component()
                .await
                .map_err(|e| anyhow!("Component unavailable: {e}"))?;
            // Prefer WINDOW coords + a deterministic screen offset — fixes GTK4,
            // whose CoordType::Screen collapses every element to (0,0). Fall back to
            // Screen on Wayland / when no X11 window resolves (offset is None).
            match offset {
                Some((ox, oy)) => {
                    let raw = comp
                        .get_extents(CoordType::Window)
                        .await
                        .map_err(|e| anyhow!("getExtents failed: {e}"))?;
                    let document_origin = target.in_web_doc.then_some(web_document_origin);
                    // An unrealized widget (a menu item whose menu is closed)
                    // answers (0,0,0,0) in Window coordinates; projected onto
                    // the window origin that would be a "valid" centre at the
                    // window's top-left corner. Refuse it like the cached
                    // path does.
                    walk_bounds_usable(
                        project_screen_extents(raw, (ox, oy), document_origin),
                        display,
                    )
                    .ok_or_else(|| {
                        anyhow!(
                            "the element ({}) reports no usable on-screen extents                              (raw window extents {raw:?}); it may be inside a closed menu                              or an unmapped page",
                            target.role
                        )
                    })
                }
                None => {
                    let raw = comp
                        .get_extents(CoordType::Screen)
                        .await
                        .map_err(|e| anyhow!("getExtents failed: {e}"))?;
                    let projected = if !target.in_web_doc {
                        recover_collapsed_x11_screen_extents_for_window(&comp, pid, xid, raw).await
                    } else {
                        None
                    }
                    .or_else(|| project_screen_extents(raw, (0, 0), None));
                    walk_bounds_usable(projected, display).ok_or_else(|| {
                        anyhow!(
                            "the element ({}) reports no usable on-screen extents                                  (raw screen extents {raw:?})",
                            target.role
                        )
                    })
                }
            }
        },
        || {
            Err(anyhow!(
                "the element bounds lookup timed out for pid {pid} (app unresponsive to AT-SPI)"
            ))
        },
    )
}

/// Screen bounds of `element` from a fresh walk of the application, or of the
/// one window `xid`.
pub fn element_bounds(
    pid: u32,
    xid: Option<u64>,
    element: &WindowElement,
) -> Result<(i32, i32, u32, u32)> {
    if !crate::wayland::is_wayland() || !crate::wayland::hyprland::is_session() {
        return element_bounds_by_walk(pid, xid.unwrap_or(0), element);
    }
    let xid = match xid {
        Some(xid) => xid,
        None => {
            crate::wayland::hyprland::window_for_pid(pid)
                .context("Hyprland bounds require an exact window for multi-window apps")?
                .address
        }
    };
    bounded_for(
        INDEX_RESOLVE_BUDGET,
        async {
            let conn = shared_connection().await?;
            let Collected {
                visited,
                scoped_frame,
                ..
            } = collect_visited_bounded(conn, pid, xid, None, None)
                .await?
                .context("no AT-SPI application")?;
            let scope =
                scoped_frame.context("Hyprland accessibility window identity is unproven")?;
            let target = element.require(&visited)?;
            if target.frame_ordinal != scope {
                return Err(anyhow!("element does not belong to the requested window"));
            }
            let index = visited
                .iter()
                .filter(|v| is_indexable(v))
                .position(|v| std::ptr::eq(v, target))
                .context("the element is not indexed any more")?;
            element_bounds_for_visited(&visited, pid, xid, Some(scope))
                .await
                .0
                .into_iter()
                .find(|(at, ..)| *at == index)
                .map(|(_, x, y, w, h)| (x, y, w, h))
                .context("element has no compositor-attested screen bounds")
        },
        || Err(anyhow!("Hyprland element bounds timed out")),
    )
}

/// Real on-screen origin (root-relative top-left) of an X11 window, or `None`
/// if it can't be resolved. Mirrors `list_windows`' geometry path.
/// Size of the X11 display, for sanity-checking screen extents.
fn x11_display_size() -> Option<(u32, u32)> {
    use x11rb::connection::Connection as _;
    use x11rb::rust_connection::RustConnection;
    let (conn, screen_num) = RustConnection::connect(None).ok()?;
    let screen = &conn.setup().roots[screen_num];
    Some((
        u32::from(screen.width_in_pixels),
        u32::from(screen.height_in_pixels),
    ))
}

pub(crate) use crate::atspi_bounds::screen_extents_trusted;

/// Whether a `CoordType::Screen` answer may override the Window-relative
/// reconstruction. GTK3 on native Wayland reports window-local values as
/// `Screen` (no display bounds exist to reject them), so a compositor-attested
/// native client's origin plus `Window` extents must win. XWayland clients
/// report true screen extents and are never attested.
fn screen_answer_overrides_window(
    raw: (i32, i32, i32, i32),
    display: Option<(u32, u32)>,
    native_origin_attested: bool,
) -> bool {
    !native_origin_attested && screen_extents_trusted(raw, display)
}

/// True only when the compositor identifies this exact client (nonzero
/// window id `xid` AND `pid`) as native Wayland, not XWayland, with an origin.
/// Hyprland reports XWayland per client; under niri an X11 client belongs to
/// xwayland-satellite's pid, so a matching pid on a placed niri window is a
/// native client. The nested cua-compositor runs no XWayland, so a window
/// listed for this process whose origin the compositor reports is native.
/// Missing, mismatched, or unreported clients fail closed, so
/// `Screen` extents keep winning, which is correct for XWayland GTK and
/// LibreOffice. Performs blocking compositor IPC: async callers must use
/// `bounded_blocking`.
fn native_wayland_origin_attested(pid: u32, xid: u64) -> bool {
    xid != 0
        && crate::wayland::is_wayland()
        && if crate::wayland::is_inject_mode() {
            crate::wayland::window_was_listed_for_pid(pid, xid)
                && crate::wayland::inject_accessibility_offset(pid).is_some()
        } else if crate::wayland::hyprland::is_session() {
            crate::wayland::hyprland::native_client_attested(xid, pid)
        } else {
            crate::wayland::niri::is_session()
                && crate::wayland::niri::window_for_id(xid)
                    .is_ok_and(|window| window.pid == Some(pid) && window.placement.is_ok())
        }
}

pub(crate) fn x11_window_origin(xid: u64) -> Option<(i32, i32)> {
    x11_window_geometry(xid).map(|(x, y, _, _)| (x, y))
}

fn query_x11_window_geometry(
    conn: &x11rb::rust_connection::RustConnection,
    window: u32,
) -> Option<(i32, i32, i32, i32)> {
    use x11rb::protocol::xproto::ConnectionExt as _;

    let geom = conn.get_geometry(window).ok()?.reply().ok()?;
    let trans = conn
        .translate_coordinates(window, geom.root, 0, 0)
        .ok()?
        .reply()
        .ok()?;
    Some((
        i32::from(trans.dst_x),
        i32::from(trans.dst_y),
        i32::from(geom.width),
        i32::from(geom.height),
    ))
}

pub(crate) fn x11_window_geometry(xid: u64) -> Option<(i32, i32, i32, i32)> {
    let window = u32::try_from(xid).ok()?;
    let (conn, _) = x11rb::rust_connection::RustConnection::connect(None).ok()?;
    query_x11_window_geometry(&conn, window)
}

fn x11_top_level_geometry(xid: u64) -> Option<(i32, i32, i32, i32)> {
    use x11rb::protocol::xproto::*;
    use x11rb::rust_connection::RustConnection;

    let (conn, _) = RustConnection::connect(None).ok()?;
    let mut window = u32::try_from(xid).ok()?;
    loop {
        let tree = conn.query_tree(window).ok()?.reply().ok()?;
        if tree.parent == tree.root || tree.parent == x11rb::NONE {
            break;
        }
        window = tree.parent;
    }
    let geom = conn.get_geometry(window).ok()?.reply().ok()?;
    Some((
        i32::from(geom.x),
        i32::from(geom.y),
        i32::from(geom.width),
        i32::from(geom.height),
    ))
}

#[derive(Clone, Copy, Debug)]
struct X11GtkWindow {
    geometry: (i32, i32, i32, i32),
    extents: GtkFrameExtents,
}

/// Read the X11 `_GTK_FRAME_EXTENTS` property (`CARDINAL[4]` = left, right,
/// top, bottom) for `window` over an existing X11 connection.
///
/// Chromium, Electron, Firefox, GTK3, and GTK4 all set this property when
/// drawing client-side-decoration shadows; server-side-decorated and Qt
/// windows generally omit it. Returns `None` when the atom or property is
/// absent or malformed.
fn read_gtk_frame_extents(
    conn: &x11rb::rust_connection::RustConnection,
    window: u32,
) -> Option<GtkFrameExtents> {
    use x11rb::protocol::xproto::*;

    // only_if_exists=true → atom is 0 when no client ever set the property.
    let atom = conn
        .intern_atom(true, b"_GTK_FRAME_EXTENTS")
        .ok()?
        .reply()
        .ok()?
        .atom;
    if atom == 0 {
        return None;
    }
    let reply = conn
        .get_property(false, window, atom, AtomEnum::CARDINAL, 0, 4)
        .ok()?
        .reply()
        .ok()?;
    let vals: Vec<u32> = reply.value32()?.collect();
    GtkFrameExtents::from_cardinals(&vals)
}

/// Read the outer X11 window geometry and `_GTK_FRAME_EXTENTS` in one X11
/// connection, returning `None` immediately when `_GTK_FRAME_EXTENTS` is
/// absent or malformed so non-CSD windows stay on the `CoordType::Screen` path
/// without extra round trips.
fn x11_window_with_gtk_extents(xid: u64) -> Option<X11GtkWindow> {
    let window = u32::try_from(xid).ok()?;
    let (conn, _) = x11rb::rust_connection::RustConnection::connect(None).ok()?;
    let extents = read_gtk_frame_extents(&conn, window)?;
    let geometry = query_x11_window_geometry(&conn, window)?;
    Some(X11GtkWindow { geometry, extents })
}

#[derive(Clone, Copy, Debug)]
pub(super) struct X11WindowGeometry {
    pub(super) geometry: (i32, i32, i32, i32),
    pub(super) extents: Option<GtkFrameExtents>,
}

/// Read the outer X11 window geometry together with optional `_GTK_FRAME_EXTENTS`
/// over a single X11 connection (for callers that still need the client origin
/// when the property is absent).
fn x11_window_geometry_and_gtk_extents(xid: u64) -> Option<X11WindowGeometry> {
    let window = u32::try_from(xid).ok()?;
    let (conn, _) = x11rb::rust_connection::RustConnection::connect(None).ok()?;
    let geometry = query_x11_window_geometry(&conn, window)?;
    let extents = read_gtk_frame_extents(&conn, window);
    Some(X11WindowGeometry { geometry, extents })
}

#[cfg(test)]
fn parse_gtk_frame_extents(vals: &[u32]) -> Option<(i32, i32)> {
    GtkFrameExtents::from_cardinals(vals).map(|extents| (extents.left, extents.top))
}

/// Additive screen-coordinate offset that turns an element's
/// `CoordType::Window` extents into true screen coordinates:
/// `screen = x11_window_origin + _GTK_FRAME_EXTENTS.(left,top) + window_xy`.
///
/// AT-SPI `CoordType::Window` coords are relative to the toolkit's *content*
/// toplevel. The content's screen position is the X11 window's root-relative
/// origin plus the GTK4 CSD shadow inset (`_GTK_FRAME_EXTENTS`). This is
/// deterministic and replaces the old frame-(0,0)-detection heuristic; it fixes
/// GTK4, whose `CoordType::Screen` collapses *every* element to (0,0) so a
/// constant offset could never separate them (GNOME/gtk a11y rework, issues
/// #1564 / #1739) — `CoordType::Window` returns the distinct per-widget offsets
/// instead.
///
/// **Gated on `_GTK_FRAME_EXTENTS` presence**: toolkits without this property
/// (Qt, server-side-decorated windows) report correct Screen extents, so we
/// return `None` for them and callers keep the unchanged Screen path. Note that
/// Chromium, Firefox, GTK3, and GTK 4.6 also set `_GTK_FRAME_EXTENTS` while
/// rooting `CoordType::Window` outside the shadow inset; callers with access to
/// the top-level accessible frame use [`window_to_screen_offset_with_x11_gtk`]
/// and [`resolve_x11_gtk_window_offset`] to avoid double-counting the shadow.
/// Also returns `None` on native Wayland (when no compositor origin resolves)
/// or when no X11 window resolves.
fn window_to_screen_offset(pid: u32, xid: u64, title: Option<&str>) -> Option<(i32, i32)> {
    if crate::wayland::is_wayland() {
        if crate::wayland::hyprland::is_session() {
            // Never promote toolkit-local coordinates or a stale PID origin
            // to screen coordinates when native target geometry is missing.
            let window = if xid != 0 {
                crate::wayland::hyprland::window_for_address(xid)
            } else {
                crate::wayland::hyprland::window_for_pid(pid)
            }?;
            return (window.pid == pid).then_some((window.x, window.y));
        }
        if crate::wayland::niri::is_session() {
            // Only a placed floating niri window has an origin. A tiled one
            // has none, and no observed or default origin may stand in.
            let window = if xid != 0 {
                crate::wayland::niri::window_for_id(xid).ok()
            } else {
                crate::wayland::niri::window_for_pid(pid)
            }?;
            let placed = window.placement.ok()?;
            return (window.pid == Some(pid)).then_some((placed.rect.x, placed.rect.y));
        }
        // Native Wayland: clients can't query a window's screen origin, and
        // AT-SPI CoordType::Screen collapses to (0,0) on Mutter. The bundled
        // `org.cua.WinRects` GNOME Shell extension supplies the window's screen
        // origin (`meta_window.get_frame_rect()`); combined with the per-widget
        // CoordType::Window coords (which GTK4 reports correctly on Wayland too)
        // this reconstructs real screen coords — the GNOME analogue of the X11
        // `_GTK_FRAME_EXTENTS` path below. `None` (no extension) keeps the
        // legacy Screen path (still (0,0), but no worse than before).
        let authoritative = authoritative_wayland_origin(pid, xid, title);
        // AT-SPI discovery can only guess a native Wayland origin when the
        // compositor exposes no geometry. Keep that observation as the final
        // fallback so stale default placement cannot override Sway IPC or a
        // shell helper's authoritative frame.
        return wayland_window_origin(
            authoritative,
            || crate::wayland::observed_window_origin(pid),
            crate::wayland::shell_helper::available,
        );
    }
    let win_xid = x11_bounds_window(pid, xid)?;
    // `?` here is the CSD gate: no _GTK_FRAME_EXTENTS → keep the legacy Screen
    // path (which non-CSD toolkits report correctly).
    let gtk = x11_window_with_gtk_extents(win_xid)?;
    gtk.extents.content_origin(gtk.geometry)
}

/// Blocking pre-flight offset lookup paired with X11 window geometry and
/// `_GTK_FRAME_EXTENTS` when present. Async callers pass the paired
/// [`X11GtkWindow`] to [`resolve_x11_gtk_window_offset`] so Chromium, Firefox,
/// GTK3, and GTK 4.6 do not double-count `_GTK_FRAME_EXTENTS`, without opening
/// a second X11 connection. Returns `None` for the paired metadata on Wayland,
/// when `_GTK_FRAME_EXTENTS` is absent, or when `content_origin` overflows.
fn window_to_screen_offset_with_x11_gtk(
    pid: u32,
    xid: u64,
    title: Option<&str>,
) -> (Option<(i32, i32)>, Option<X11GtkWindow>) {
    if crate::wayland::is_wayland() {
        return (window_to_screen_offset(pid, xid, title), None);
    }
    let Some(gtk) = x11_bounds_window(pid, xid).and_then(x11_window_with_gtk_extents) else {
        return (None, None);
    };
    match gtk.extents.content_origin(gtk.geometry) {
        Some(origin) => (Some(origin), Some(gtk)),
        None => (None, None),
    }
}

/// Resolve a native Wayland window origin from compositor-owned metadata.
/// These sources are authoritative over AT-SPI's observed frame location,
/// which can remain at a toolkit default after Sway places the real window.
fn authoritative_wayland_origin(pid: u32, xid: u64, title: Option<&str>) -> Option<(i32, i32)> {
    if !crate::wayland::is_wayland() {
        return None;
    }
    use crate::wayland::{shell_helper, window_tree};
    if let Some(origin) = crate::wayland::inject_accessibility_offset(pid) {
        return Some(origin);
    }
    let tree = window_tree::snapshot();
    let windows = tree.as_deref().unwrap_or_default();
    window_tree::by_pid(windows, pid)
        .or_else(|| windows.iter().find(|w| xid != 0 && w.id == xid))
        .map(|w| (w.x, w.y))
        .or_else(|| {
            (xid != 0 && tree.is_some())
                .then(|| crate::wayland::window_geometry(xid))
                .flatten()
                .map(|(x, y, _, _)| (x, y))
        })
        .or_else(|| shell_helper::window_origin(pid, xid))
        .or_else(|| window_tree::by_title(windows, title?).map(|w| (w.x, w.y)))
}

fn prefer_authoritative_wayland_origin(
    authoritative: Option<(i32, i32)>,
    observed: Option<(i32, i32)>,
) -> Option<(i32, i32)> {
    authoritative.or(observed)
}

/// [`prefer_authoritative_wayland_origin`] for one window's element geometry.
/// The observation is keyed by PID alone, so it may be a sibling window's
/// origin. An attested GNOME Shell helper reports every window's exact frame;
/// when it has none for this window, the observation must not stand in.
fn wayland_window_origin(
    authoritative: Option<(i32, i32)>,
    observed: impl FnOnce() -> Option<(i32, i32)>,
    shell_reports_exact_frames: impl FnOnce() -> bool,
) -> Option<(i32, i32)> {
    if authoritative.is_some() || shell_reports_exact_frames() {
        return authoritative;
    }
    observed()
}

/// A window-bound geometry query that must refuse instead of falling back to
/// `CoordType::Screen`: the attested GNOME Shell helper reports exact frames,
/// and Mutter's Screen extents are not screen coordinates.
fn exact_wayland_origin_required(xid: u64) -> bool {
    xid != 0
        && crate::wayland::is_wayland()
        && !crate::wayland::hyprland::is_session()
        && crate::wayland::shell_helper::available()
}

fn combine_wayland_content_offsets(
    compositor: Option<(i32, i32)>,
    document: Option<(i32, i32)>,
    document_is_separate: bool,
) -> Option<(i32, i32)> {
    if !document_is_separate {
        // Chromium descendants' CoordType::Window extents are already rooted
        // below the document accessible. Adding that document's own (x,y)
        // double-counts its renderer inset. WebKitGTK exports page content on
        // a distinct WebProcess bus, so only that bridge needs the extra hop.
        return compositor;
    }
    match (compositor, document) {
        (Some((cx, cy)), Some((dx, dy))) => Some((cx + dx, cy + dy)),
        (Some(offset), None) | (None, Some(offset)) => Some(offset),
        (None, None) => None,
    }
}

fn hyprland_document_top_inset(
    target: (u64, u32),
    window: Option<(u64, u32, u32, u32)>,
    document: (i32, i32, i32, i32),
) -> Option<i32> {
    let (address, pid, window_width, window_height) = window?;
    let (x, y, width, height) = document;
    if target.0 == 0 || target != (address, pid) || x != 0 || y < 0 || width <= 0 || height <= 0 {
        return None;
    }
    let top = i64::from(window_height) - i64::from(height);
    // A full-width embedded document can omit GTK's CSD header from its
    // WINDOW origin. Reject partial panes and gaps larger than a title bar.
    if (i64::from(window_width) - i64::from(width)).abs() > 4 || !(1..=128).contains(&top) {
        return None;
    }
    Some(y.max(top as i32))
}

fn select_web_document<T>(
    candidates: impl Iterator<Item = (T, usize, bool)>,
    require_web_process_bus: bool,
) -> Option<T> {
    candidates
        .filter(|(_, _, on_web_process_bus)| !require_web_process_bus || *on_web_process_bus)
        .min_by_key(|(_, depth, _)| *depth)
        .map(|(document, _, _)| document)
}

/// Offset of embedded web content inside a captured Wayland toplevel.
/// Compositor decorations and toolkit document offsets are independent and
/// therefore additive: choosing one or the other leaves WebKit controls one
/// title bar away from the pixels shown to the caller.
async fn web_document_origin_for_visited(
    visited: &[Visited<'_>],
    pid: u32,
    xid: u64,
    scoped_frame: Option<usize>,
) -> Option<(i32, i32)> {
    if !crate::wayland::is_wayland() {
        return None;
    }
    use crate::wayland::window_tree::{by_pid, Surface};
    let tree = crate::wayland::sway_ipc::list_windows();
    let sway_window = tree.as_deref().and_then(|windows| by_pid(windows, pid));
    let compositor = sway_window.and_then(|window| match window.surface {
        Surface::Sway { content } => Some(content),
        _ => None,
    });
    let web_view = visited
        .iter()
        .filter(|node| scoped_frame.is_none_or(|scope| node.frame_ordinal == scope))
        .find_map(|node| node.web_view);
    let document_is_separate = web_view.is_some();
    if let Some(view) = web_view {
        if bounded_blocking(move || exact_wayland_origin_required(xid)).await? {
            let toplevel = top_level_component_node(visited, scoped_frame)?;
            let toplevel = extents_in(&toplevel.acc, CoordType::Screen).await?;
            let shifts = web_view_shifts(visited, scoped_frame).await;
            return web_view_origin(*shifts.get(&view)?, toplevel);
        }
    }
    // Only a correlated AX frame proves these document dimensions belong to
    // the named client; an application-wide walk could select a sibling.
    let hyprland_window = if document_is_separate
        && scoped_frame.is_some()
        && xid != 0
        && crate::wayland::hyprland::is_session()
    {
        crate::wayland::hyprland::accessibility_window(xid, pid)
            .map(|window| (window.address, window.pid, window.width, window.height))
    } else {
        None
    };
    // Hyprland's inferred inset must use dimensions from the WebProcess whose
    // descendants receive that inset, not a shallower application-bus document.
    let document = select_web_document(
        visited
            .iter()
            .filter(|node| scoped_frame.is_none_or(|scope| node.frame_ordinal == scope))
            .filter(|node| node.has_component)
            .filter(|node| is_document_role(&node.role) || node.in_web_doc)
            .map(|node| (node, node.depth, node.web_view.is_some())),
        hyprland_window.is_some(),
    );
    let document = if let Some(document) = document {
        match call(document.acc.proxies()).await {
            Some(Ok(proxies)) => match call(proxies.component()).await {
                Some(Ok(component)) => match call(component.get_extents(CoordType::Window)).await {
                    Some(Ok((x, y, width, height))) if x >= 0 && y >= 0 => {
                        dlog!(
                            "Wayland web document extents: target={xid:#x} pid={pid} document=({x},{y},{width},{height}) hyprland={hyprland_window:?}"
                        );
                        let inferred_top = match (compositor, sway_window) {
                            (Some((_, 0)), Some(window))
                                if width > 0
                                    && height > 0
                                    && (i64::from(window.width) - i64::from(width)).abs() <= 4
                                    && i64::from(window.height) > i64::from(height) =>
                            {
                                (i64::from(window.height) - i64::from(height))
                                    .min(i64::from(i32::MAX)) as i32
                            }
                            _ => 0,
                        };
                        let top = hyprland_document_top_inset(
                            (xid, pid),
                            hyprland_window,
                            (x, y, width, height),
                        )
                        .unwrap_or(y.max(inferred_top));
                        Some((x, top))
                    }
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        }
    } else {
        None
    };
    let combined = combine_wayland_content_offsets(compositor, document, document_is_separate);
    dlog!(
        "Wayland web content offset: compositor={compositor:?} document={document:?} separate_process={document_is_separate} combined={combined:?}"
    );
    combined
}

fn screen_extent_rebase(
    x11_window: (i32, i32, i32, i32),
    accessible_frame_extents: (i32, i32, i32, i32),
    top_level: Option<(i32, i32, i32, i32)>,
) -> Option<(i32, i32)> {
    if !crate::snapshot_queries::plausible_raw_extents(accessible_frame_extents) {
        return None;
    }
    let (frame_x, frame_y, _, _) = accessible_frame_extents;
    // Chromium's broken "Screen" provider is rooted at the renderer-local
    // origin. A legitimate screen provider may differ from the X11 client
    // origin by title-bar/CSD extents; rebasing that small decoration delta
    // would move otherwise-correct GTK coordinates off their controls.
    // A frame whose size differs from the target X11 window belongs to
    // another window (or is in DIPs under a device scale), so it is not
    // this window's renderer origin.
    if top_level == Some(accessible_frame_extents)
        || (accessible_frame_extents.2, accessible_frame_extents.3) != (x11_window.2, x11_window.3)
    {
        return None;
    }
    if frame_x.abs() <= 2 && frame_y.abs() <= 2 {
        Some((x11_window.0 - frame_x, x11_window.1 - frame_y))
    } else {
        None
    }
}

use crate::atspi_bounds::{
    collapsed_x11_window_origin, is_collapsed_screen_origin, rebase_renderer_window_offset,
    resolve_collapsed_x11_screen_extents, resolve_x11_gtk_window_offset,
    resolve_x11_hit_window_coords, GtkFrameExtents, X11WindowFallback, X11WindowOffset,
};

fn top_level_component_node<'a, 'b>(
    visited: &'a [Visited<'b>],
    scoped_frame: Option<usize>,
) -> Option<&'a Visited<'b>> {
    visited.iter().find(|node| {
        scoped_frame.is_none_or(|scope| node.frame_ordinal == scope)
            && node.has_component
            && matches!(
                node.role.to_ascii_lowercase().as_str(),
                "frame" | "window" | "dialog" | "alert" | "file chooser"
            )
    })
}

/// Top-level accessible frame that unambiguously belongs to `scoped_frame` (or
/// the sole top-level frame when unscoped). Avoids reading a sibling window's
/// `Screen`/`Window` extents in a multi-window process when scope is unknown.
fn unambiguous_top_level_frame<'a, 'b>(
    visited: &'a [Visited<'b>],
    scoped_frame: Option<usize>,
) -> Option<&'a Visited<'b>> {
    if let Some(scope) = scoped_frame {
        return scoped_toplevel(visited, Some(scope))
            .or_else(|| top_level_component_node(visited, Some(scope)));
    }
    let mut frames = visited.iter().filter(|node| {
        node.depth == 0
            && node.has_component
            && matches!(
                node.role.to_ascii_lowercase().as_str(),
                "frame" | "window" | "dialog" | "alert" | "file chooser"
            )
    });
    let first = frames.next()?;
    frames.next().is_none().then_some(first)
}

/// Query a top-level accessible frame's `Screen` and `Window` extents
/// concurrently and resolve its X11 `CoordType::Window -> CoordType::Screen`
/// offset via [`resolve_x11_gtk_window_offset`].
async fn resolve_x11_frame_offset(
    frame: &AccessibleProxy<'_>,
    x11_window: (i32, i32, i32, i32),
    extents: GtkFrameExtents,
    display: Option<(u32, u32)>,
) -> Option<X11WindowOffset> {
    let (frame_screen, frame_window) =
        tokio::join!(extents_in(frame, CoordType::Screen), window_extents(frame));
    resolve_x11_gtk_window_offset(x11_window, extents, frame_screen, frame_window, display)
}

fn x11_bounds_window(pid: u32, xid: u64) -> Option<u64> {
    // Guard `xid == 0`: `x11_window_origin(0)` would resolve the root window to
    // `(0, 0)` instead of `None`. Fall back to the pid's first window.
    if xid != 0 {
        Some(xid)
    } else {
        crate::x11::list_windows(Some(pid)).first().map(|w| w.xid)
    }
}

fn x11_collapsed_screen_fallback(pid: u32, xid: u64) -> Option<X11WindowFallback> {
    let win_xid = x11_bounds_window(pid, xid)?;
    let client_origin = x11_window_origin(win_xid)?;
    let top_level_origin = x11_top_level_geometry(win_xid).map(|(x, y, _, _)| (x, y));
    Some(X11WindowFallback {
        client_origin,
        top_level_origin,
        window_frame_origin: None,
        frame_screen_collapsed: false,
    })
}

/// Recover screen bounds from `CoordType::Window` on X11 when `raw_screen`
/// collapsed onto `(0, 0, w, h)` (for example GTK4 under a WM without
/// `_GTK_FRAME_EXTENTS` such as Openbox).
async fn recover_collapsed_x11_screen_extents(
    component: &atspi::proxy::component::ComponentProxy<'_>,
    raw_screen: (i32, i32, i32, i32),
    fallback: Option<X11WindowFallback>,
) -> Option<(i32, i32, u32, u32)> {
    let fallback = fallback?;
    if !is_collapsed_screen_origin(raw_screen) {
        return None;
    }
    let raw_window = call(component.get_extents(CoordType::Window)).await?.ok()?;
    resolve_collapsed_x11_screen_extents(raw_screen, raw_window, fallback)
}

async fn recover_collapsed_x11_screen_extents_for_window(
    component: &atspi::proxy::component::ComponentProxy<'_>,
    pid: u32,
    xid: u64,
    raw_screen: (i32, i32, i32, i32),
) -> Option<(i32, i32, u32, u32)> {
    if crate::wayland::is_wayland() || !is_collapsed_screen_origin(raw_screen) {
        return None;
    }
    let fallback = bounded_blocking(move || x11_collapsed_screen_fallback(pid, xid))
        .await
        .flatten();
    recover_collapsed_x11_screen_extents(component, raw_screen, fallback).await
}

/// Maximum display scale accepted when inferring Chromium/Electron web-content
/// scaling on KWin/Wayland (400%, an exact multiple of 1/120).
const MAX_WEB_CONTENT_SCALE: f64 = 4.0;
/// Minimum logical width and height (in pixels) of the enclosing view before a
/// document-to-view ratio can be treated as a display scale.
const MIN_WEB_CONTENT_VIEW_PX: i32 = 16;

/// The display scale at which a page is reported larger than the `view` that
/// shows it. Chromium on Wayland gives its window and controls in logical
/// pixels but web content in physical ones, and a page's `document` fills its
/// view. `None` when the page isn't larger than its view by one of Wayland's
/// scales, which are multiples of 1/120, or when the extents are implausible,
/// have negative origins, are smaller than [`MIN_WEB_CONTENT_VIEW_PX`], or
/// imply a scale above [`MAX_WEB_CONTENT_SCALE`].
fn web_content_scale(view: (i32, i32, i32, i32), document: (i32, i32, i32, i32)) -> Option<f64> {
    if view.0 < 0 || view.1 < 0 || document.0 < 0 || document.1 < 0 {
        return None;
    }
    screen_web_content_scale(view, document)
}

/// [`web_content_scale`] from screen positions, which are negative where a
/// window is partly off the screen's left or top edge.
fn screen_web_content_scale(
    view: (i32, i32, i32, i32),
    document: (i32, i32, i32, i32),
) -> Option<f64> {
    if !crate::snapshot_queries::plausible_raw_extents(view)
        || !crate::snapshot_queries::plausible_raw_extents(document)
        || view.2 < MIN_WEB_CONTENT_VIEW_PX
        || view.3 < MIN_WEB_CONTENT_VIEW_PX
    {
        return None;
    }
    let rounding = [
        (view.0, document.0),
        (view.1, document.1),
        (view.2, document.2),
        (view.3, document.3),
    ]
    .iter()
    .all(|(logical, physical)| logical.abs_diff(*physical) <= 1);
    if rounding {
        return None;
    }
    // The longer side has the least rounding in it.
    let (logical, physical) = if view.2 >= view.3 {
        (view.2, document.2)
    } else {
        (view.3, document.3)
    };
    let scale = (f64::from(physical) / f64::from(logical) * 120.0).round() / 120.0;
    if !scale.is_finite() || scale <= 1.0 || scale > MAX_WEB_CONTENT_SCALE {
        return None;
    }
    let fits = |logical: i32, physical: i32| {
        (f64::from(physical) / scale - f64::from(logical)).abs() <= 1.0
    };
    (fits(view.0, document.0)
        && fits(view.1, document.1)
        && fits(view.2, document.2)
        && fits(view.3, document.3))
    .then_some(scale)
}

fn unscale_extents((x, y, w, h): (i32, i32, i32, i32), scale: f64) -> Option<(i32, i32, i32, i32)> {
    if !crate::snapshot_queries::plausible_raw_extents((x, y, w, h))
        || !scale.is_finite()
        || scale <= 1.0
        || scale > MAX_WEB_CONTENT_SCALE
    {
        return None;
    }
    let logical = |value: i32| -> Option<i32> {
        let scaled = (f64::from(value) / scale).round();
        if !scaled.is_finite() || !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&scaled) {
            return None;
        }
        Some(scaled as i32)
    };
    Some((logical(x)?, logical(y)?, logical(w)?, logical(h)?))
}

fn project_scaled_screen_extents(
    raw: (i32, i32, i32, i32),
    scale: Option<f64>,
    offset: (i32, i32),
    document_origin: Option<(i32, i32)>,
) -> Option<(i32, i32, u32, u32)> {
    // Reject unrealized-widget sentinels before unscaling so values such as
    // `(-32768, -32768, ..)` cannot shrink inside the plausible range;
    // `project_screen_extents` still checks the unscaled size (`w <= 1 || h <= 1`).
    if !crate::snapshot_queries::plausible_raw_extents(raw) {
        return None;
    }
    let raw = match scale {
        Some(scale) => unscale_extents(raw, scale)?,
        None => raw,
    };
    project_screen_extents(raw, offset, document_origin)
}

fn web_content_scale_allowed(attested: bool, xid: u64, scoped_frame: Option<usize>) -> bool {
    attested && xid != 0 && scoped_frame.is_some()
}

/// [`web_content_scale`] of the scoped window's visible pages. Only for windows
/// on KWin with an attested [`KwinOrigin`], whose frame is then known to be in
/// logical pixels; unattested or revoked windows stay on the unscaled path.
async fn web_content_scale_for_visited(
    visited: &[Visited<'_>],
    xid: u64,
    scoped_frame: Option<usize>,
    attested: bool,
    coord: CoordType,
) -> Option<f64> {
    use crate::wayland::kwin_capture;
    if !web_content_scale_allowed(attested, xid, scoped_frame) {
        return None;
    }
    let scope = scoped_frame?;
    if !bounded_blocking(move || {
        kwin_capture::knows_window(xid) && kwin_capture::popup_owner(xid).is_none()
    })
    .await
    .unwrap_or(false)
    {
        return None;
    }
    // One surface has one scale, and its largest visible page has the least rounding.
    let mut largest = None;
    for node in visited.iter().filter(|node| {
        node.frame_ordinal == scope
            && node.showing
            && node.has_component
            && !node.in_web_doc
            && is_web_document_role(&node.role)
    }) {
        let Some(extents) = extents_in(&node.acc, coord).await else {
            continue;
        };
        if !crate::snapshot_queries::plausible_raw_extents(extents)
            || (coord == CoordType::Window && (extents.0 < 0 || extents.1 < 0))
        {
            continue;
        }
        let size = i64::from(extents.2) * i64::from(extents.3);
        if largest.is_none_or(|(_, _, most)| size > most) {
            largest = Some((node, extents, size));
        }
    }
    let (document, extents, _) = largest?;
    let view = RawObjectRef::from_atspi(&call(document.acc.parent()).await?.ok()?)?;
    if document.object_ref.bus.is_empty()
        || view.name != document.object_ref.bus
        || view.path.ends_with("/null")
    {
        return None;
    }
    let conn = shared_connection().await.ok()?;
    let view = call(accessible_for(conn, &view)).await?.ok()?;
    let view = extents_in(&view, coord).await?;
    let scale = match coord {
        CoordType::Screen => screen_web_content_scale(view, extents),
        _ => web_content_scale(view, extents),
    }?;
    dlog!("element bounds: web content is reported at {scale} times its size");
    Some(scale)
}

/// How many times too large a direct child of a native Wayland frame reports
/// its extents. LibreOffice's Qt plugin answers for the frame and Qt's own menu
/// bar in logical pixels, but for everything it draws itself in device pixels.
/// A child can't be wider than its frame, so one that spans a whole multiple of
/// the frame's width, and fits its height at that multiple, proves the scale.
fn device_pixel_child_scale(
    (frame_width, frame_height): (i32, i32),
    child: (i32, i32, i32, i32),
) -> Option<f64> {
    const ROUNDING: i32 = 2;
    let (x, y, width, height) = child;
    if frame_width <= 0
        || frame_height <= 0
        || !crate::snapshot_queries::plausible_raw_extents(child)
    {
        return None;
    }
    (2..=MAX_DEVICE_PIXEL_SCALE)
        .find(|scale| {
            let slack = ROUNDING * scale;
            let spans = (i64::from(width) - i64::from(frame_width) * i64::from(*scale)).abs()
                <= i64::from(slack);
            let bottom = i64::from(y) + i64::from(height);
            (0..=slack).contains(&x)
                && y >= 0
                && spans
                && bottom <= i64::from(frame_height) * i64::from(*scale) + i64::from(slack)
        })
        .map(f64::from)
}

/// Largest whole display scale [`device_pixel_child_scale`] looks for.
const MAX_DEVICE_PIXEL_SCALE: i32 = 3;

/// The parts of the scoped window whose extents are in device pixels: ranges of
/// `visited`, which is in pre-order, and the scale of each. See
/// [`device_pixel_child_scale`].
async fn device_pixel_subtrees(
    visited: &[Visited<'_>],
    scoped_frame: Option<usize>,
    coord: CoordType,
) -> Vec<(std::ops::Range<usize>, f64)> {
    let mut subtrees = Vec::new();
    let Some(root) = scoped_toplevel(visited, scoped_frame) else {
        return subtrees;
    };
    let Some(frame) = window_extents(&root.acc).await else {
        return subtrees;
    };
    // Screen extents can only be divided when they start at the window, as they
    // do for a native Wayland client, which doesn't know where it is.
    if coord == CoordType::Screen && extents_in(&root.acc, coord).await != Some(frame) {
        return subtrees;
    }
    let (_, _, width, height) = frame;
    for (start, node) in visited.iter().enumerate().filter(|(_, node)| {
        node.depth == 1
            && node.frame_ordinal == root.frame_ordinal
            && node.has_component
            && !node.in_web_doc
            && !is_web_document_role(&node.role)
    }) {
        let Some(scale) = window_extents(&node.acc)
            .await
            .and_then(|child| device_pixel_child_scale((width, height), child))
        else {
            continue;
        };
        let end = subtree_end(visited.iter().map(|node| node.depth), start);
        dlog!("element bounds: a child of the frame is reported at {scale} times its size");
        subtrees.push((start..end, scale));
    }
    subtrees
}

/// Where the subtree that starts at `start` ends in a pre-order list of depths.
fn subtree_end(depths: impl ExactSizeIterator<Item = usize> + Clone, start: usize) -> usize {
    let count = depths.len();
    let Some(depth) = depths.clone().nth(start) else {
        return count;
    };
    depths
        .skip(start + 1)
        .position(|other| other <= depth)
        .map_or(count, |offset| start + 1 + offset)
}

async fn window_extents(acc: &AccessibleProxy<'_>) -> Option<(i32, i32, i32, i32)> {
    extents_in(acc, CoordType::Window).await
}

async fn extents_in(acc: &AccessibleProxy<'_>, coord: CoordType) -> Option<(i32, i32, i32, i32)> {
    let component = interface_of::<ComponentProxy<'_>>(acc).await?;
    call(component.get_extents(coord)).await?.ok()
}

fn project_screen_extents(
    (x, y, w, h): (i32, i32, i32, i32),
    (offset_x, offset_y): (i32, i32),
    document_origin: Option<(i32, i32)>,
) -> Option<(i32, i32, u32, u32)> {
    // Reject unrealized-widget sentinels before applying any offsets.
    if !crate::snapshot_queries::plausible_raw_extents((x, y, w, h)) {
        return None;
    }
    let (document_x, document_y) = document_origin.unwrap_or((0, 0));
    let projected_x = x.checked_add(offset_x)?.checked_add(document_x)?;
    let projected_y = y.checked_add(offset_y)?.checked_add(document_y)?;
    Some((projected_x, projected_y, w as u32, h as u32))
}

fn scoped_component_nodes<'a, T>(
    nodes: &'a [T],
    scoped_frame: Option<usize>,
    component: impl Fn(&T) -> (usize, bool) + 'a,
) -> impl Iterator<Item = (usize, &'a T)> + 'a {
    // Filter after enumeration: public element indices belong to the whole app.
    nodes.iter().enumerate().filter(move |(_, node)| {
        let (frame, has_component) = component(node);
        has_component && scoped_frame.is_none_or(|scope| scope == frame)
    })
}

const WINDOW_SCOPE_UNPROVEN: &str = "the accessibility frame of this GNOME window is unproven \
     and its process has other windows";
const ELEMENT_OUTSIDE_WINDOW: &str = "element does not belong to the requested window";

/// A window-bound element request failed its window-membership proof. Callers
/// acting for an exact window refuse on it instead of acting elsewhere.
#[derive(Debug)]
pub struct WindowMembershipUnproven(&'static str);

impl std::fmt::Display for WindowMembershipUnproven {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for WindowMembershipUnproven {}

pub fn is_window_membership_unproven(error: &anyhow::Error) -> bool {
    error.downcast_ref::<WindowMembershipUnproven>().is_some()
}

/// The AT-SPI window list's handle for top-level `ordinal` of `pid`: stable,
/// non-zero and unique per (pid, ordinal).
pub(crate) fn accessibility_window_id(pid: u32, ordinal: usize) -> u64 {
    ((u64::from(pid) << 16) | ordinal as u64).max(1)
}

/// GNOME ties an AT-SPI top-level to a Shell window only through frame
/// correlation. Without it, a window-bound query would admit every same-PID
/// window's nodes and project them with the requested window's origin, so a
/// sibling's control could be hit-tested or bounded as the requested one.
///
/// A correlated `scoped_frame` is proof. Otherwise the attested Shell must
/// list exactly one window for the PID, the requested one. With no attested
/// Shell, a GNOME session proves nothing, except that the AT-SPI window list's
/// own handle for an application's first top-level names that top-level
/// (`accessibility_handle`). Compositors without a GNOME Shell keep their
/// route.
pub(crate) fn gnome_window_scope_proven(
    xid: u64,
    scoped_frame: Option<usize>,
    accessibility_handle: bool,
    gnome_session: impl FnOnce() -> bool,
    pid_shell_windows: impl FnOnce() -> Option<Vec<u64>>,
) -> bool {
    if xid == 0 || scoped_frame.is_some() {
        return true;
    }
    match pid_shell_windows() {
        Some(ids) => ids == [xid],
        None => accessibility_handle || !gnome_session(),
    }
}

/// Whether an application's lone AT-SPI top-level renders window `xid` on a
/// Wayland session outside Hyprland.
pub(crate) fn lone_top_level_renders(
    pid: u32,
    xid: u64,
    gnome_session: impl FnOnce() -> bool,
    pid_shell_windows: impl FnOnce() -> Option<Vec<u64>>,
) -> bool {
    gnome_window_scope_proven(
        xid,
        None,
        xid == accessibility_window_id(pid, 0),
        gnome_session,
        pid_shell_windows,
    )
}

fn lone_top_level_proves_window(pid: u32, xid: u64) -> bool {
    lone_top_level_renders(
        pid,
        xid,
        crate::wayland::shell_helper::gnome_shell_session,
        || crate::wayland::shell_helper::trusted_top_level_ids_for_pid(pid),
    )
}

/// An element answers a window-bound query only from a proven window scope,
/// and only from that window's top-level when one was correlated.
fn window_bound_element(
    element_frame: usize,
    scoped_frame: Option<usize>,
    scope_proven: impl FnOnce() -> bool,
) -> Result<()> {
    if !scope_proven() {
        return Err(WindowMembershipUnproven(WINDOW_SCOPE_UNPROVEN).into());
    }
    if scoped_frame.is_some_and(|scope| element_frame != scope) {
        return Err(WindowMembershipUnproven(ELEMENT_OUTSIDE_WINDOW).into());
    }
    Ok(())
}

/// The window-scope rule for a walk of window `xid`. X11 and Hyprland keep
/// their own routes.
fn window_scope_proven(pid: u32, xid: u64, scoped_frame: Option<usize>) -> bool {
    if !crate::wayland::is_wayland() || crate::wayland::hyprland::is_session() {
        return true;
    }
    gnome_window_scope_proven(
        xid,
        scoped_frame,
        false,
        crate::wayland::shell_helper::gnome_shell_session,
        || crate::wayland::shell_helper::trusted_top_level_ids_for_pid(pid),
    )
}

/// [`window_scope_proven`] from async code. Cases that need no Shell query
/// answer at once; the rest run off the runtime and refuse on timeout.
async fn window_scope_proven_async(pid: u32, xid: u64, scoped_frame: Option<usize>) -> bool {
    if xid == 0
        || scoped_frame.is_some()
        || !crate::wayland::is_wayland()
        || crate::wayland::hyprland::is_session()
    {
        return true;
    }
    bounded_blocking(move || window_scope_proven(pid, xid, scoped_frame))
        .await
        .unwrap_or(false)
}

/// [`window_bound_element`] where GNOME's rules apply: Wayland outside
/// Hyprland with an attested Shell helper or a GNOME session. X11, Hyprland
/// and compositors without a GNOME Shell keep their routes.
fn gnome_window_bound_element(
    pid: u32,
    xid: u64,
    element_frame: usize,
    scoped_frame: Option<usize>,
) -> Result<()> {
    if xid == 0 || !crate::wayland::is_wayland() || crate::wayland::hyprland::is_session() {
        return Ok(());
    }
    let shell_windows = crate::wayland::shell_helper::trusted_top_level_ids_for_pid(pid);
    if shell_windows.is_none() && !crate::wayland::shell_helper::gnome_shell_session() {
        return Ok(());
    }
    window_bound_element(element_frame, scoped_frame, || {
        gnome_window_scope_proven(xid, scoped_frame, false, || true, || shell_windows)
    })
}

async fn gnome_window_bound_element_async(
    pid: u32,
    xid: u64,
    element_frame: usize,
    scoped_frame: Option<usize>,
) -> Result<()> {
    if xid == 0 || !crate::wayland::is_wayland() || crate::wayland::hyprland::is_session() {
        return Ok(());
    }
    bounded_blocking(move || gnome_window_bound_element(pid, xid, element_frame, scoped_frame))
        .await
        .unwrap_or_else(|| {
            Err(WindowMembershipUnproven("the window-membership check timed out").into())
        })
}

/// Whether a snapshot of window `xid` may bind its elements to that window as
/// element tokens. Compositors addressed by exact window ids (Hyprland, niri)
/// need a correlated top-level, since an application-wide walk can include
/// another window of the same process. Elsewhere a native walk's correlated
/// top-level counts, or else the window-scope rule for an uncorrelated walk:
/// always on X11 and on compositors without a GNOME Shell, and on GNOME only
/// when the attested Shell lists exactly `xid` for the PID.
pub(crate) fn snapshot_binds_window(
    exact_window_ids: bool,
    window_scoped: bool,
    trusted: bool,
    unscoped_walk_proven: impl FnOnce() -> bool,
) -> bool {
    if exact_window_ids {
        return window_scoped;
    }
    (trusted && window_scoped) || unscoped_walk_proven()
}

fn requires_frame_identity(xid: u64) -> bool {
    is_registration_window(xid) || crate::wayland::kwin_capture::listed(xid)
}

/// Whether a menu walk may act for the requested window. KWin and registration
/// ids need their own frame; other ids follow the window-scope rule, which
/// also admits a walk no single frame was correlated in.
fn menu_scope_proven(
    exact_frame: bool,
    scoped_frame: Option<usize>,
    window_scope_proven: bool,
) -> bool {
    scoped_frame.is_some() || (!exact_frame && window_scope_proven)
}

pub fn snapshot_binds_window_for(pid: u32, xid: u64, window_scoped: bool, trusted: bool) -> bool {
    snapshot_binds_window(
        requires_frame_identity(xid)
            || crate::wayland::is_wayland()
                && (crate::wayland::hyprland::is_session() || crate::wayland::niri::is_session()),
        window_scoped,
        trusted,
        || window_scope_proven(pid, xid, None),
    )
}

/// The element a window-bound action names: an index into the walk the
/// action makes, or the AT-SPI identity a snapshot observed.
pub enum WindowElement {
    Index(usize),
    Identity(super::AtspiIdentity),
}

impl WindowElement {
    fn find<'v, 'a>(&self, visited: &'v [Visited<'a>]) -> Option<&'v Visited<'a>> {
        match self {
            Self::Index(idx) => visited.iter().filter(|v| is_indexable(v)).nth(*idx),
            Self::Identity(identity) => visited
                .iter()
                .find(|v| v.identity.as_ref() == Some(identity)),
        }
    }

    /// [`Self::find`], where an observed object that left the tree is
    /// [`CachedElementGone`].
    fn require<'v, 'a>(&self, visited: &'v [Visited<'a>]) -> Result<&'v Visited<'a>> {
        self.find(visited).ok_or_else(|| match self {
            Self::Index(idx) => anyhow!("element {idx} not found (total: {})", visited.len()),
            Self::Identity(_) => CachedElementGone(
                "the observed element is no longer in the application's accessibility tree".into(),
            )
            .into(),
        })
    }
}

/// Membership of an element found at `element_frame` (`None` when the fresh
/// walk no longer has it) in a window-bound walk.
pub(crate) fn window_element_membership(
    element_frame: Option<usize>,
    scoped_frame: Option<usize>,
    scope_proven: impl FnOnce() -> bool,
) -> Result<()> {
    let frame = element_frame.ok_or(WindowMembershipUnproven(
        "the element is no longer in the application's accessibility tree",
    ))?;
    window_bound_element(frame, scoped_frame, scope_proven)
}

/// Prove from a fresh walk that the element is still in window `xid`. X11,
/// Hyprland and compositors without a GNOME Shell need no proof.
pub fn require_window_element(pid: u32, xid: u64, element: WindowElement) -> Result<()> {
    let exact = requires_frame_identity(xid);
    let shell_windows = if exact {
        None
    } else {
        if xid == 0 || !crate::wayland::is_wayland() || crate::wayland::hyprland::is_session() {
            return Ok(());
        }
        let windows = crate::wayland::shell_helper::trusted_top_level_ids_for_pid(pid);
        if windows.is_none() && !crate::wayland::shell_helper::gnome_shell_session() {
            return Ok(());
        }
        windows
    };
    bounded_for(
        INDEX_RESOLVE_BUDGET,
        async move {
            let conn = shared_connection().await?;
            let Collected {
                visited,
                scoped_frame,
                ..
            } = collect_visited_bounded(conn, pid, xid, None, None)
                .await?
                .ok_or_else(|| anyhow!("no AT-SPI application for pid {pid}"))?;
            let element_frame = element.find(&visited).map(|v| v.frame_ordinal);
            window_element_membership(element_frame, scoped_frame, || {
                if exact {
                    scoped_frame.is_some()
                } else {
                    gnome_window_scope_proven(xid, scoped_frame, false, || true, || shell_windows)
                }
            })
        },
        || {
            Err(WindowMembershipUnproven(
                "the window-membership walk timed out (app unresponsive to AT-SPI)",
            )
            .into())
        },
    )
}

/// Screen-coordinate bounds for the exact visited sequence rendered into the
/// current snapshot. Nodes without a usable Component interface, or whose
/// extents query fails/times out, are omitted rather than borrowing another
/// live traversal's ordinal.
///
/// GTK4 caveat: GTK4's AT-SPI bridge returns `GetExtents(Screen)` as `(0,0)`
/// for every element (issue #1564 / the #1739 a11y rework), so a screen query
/// is useless. Instead we query `CoordType::Window` (which GTK4 *does* report
/// correctly, per-widget) and add a deterministic screen offset — the X11
/// window origin plus the GTK4 CSD shadow inset from `_GTK_FRAME_EXTENTS` (see
/// [`window_to_screen_offset`]). For GTK3/Qt the inset is absent, so the
/// offset is just the X11 origin and the result matches the old screen path.
///
/// Returns `(element_index, x, y, width, height)` tuples.
async fn element_bounds_for_visited(
    visited: &[Visited<'_>],
    pid: u32,
    xid: u64,
    scoped_frame: Option<usize>,
) -> (Vec<(usize, i32, i32, u32, u32)>, bool, Option<String>) {
    let (bounds, _display, complete, suppressed) =
        element_and_display_bounds(visited, pid, xid, scoped_frame, false).await;
    (bounds, complete, suppressed)
}

/// Screen extents of the display-only rows (`WindowObservation`s) are what a
/// text-only model needs to aim a hover at a label or a hot zone that has no
/// index. They are measured in the same pass and with the same projection as
/// the indexed elements, keyed by the display row's ordinal.
type DisplayBounds = Vec<(usize, i32, i32, u32, u32)>;

/// What KWin attests about where a window is. With a `scale`, the client reports
/// all its extents that many times too large.
#[derive(Clone, Copy, Debug, PartialEq)]
enum KwinOrigin {
    /// Where the surface starts that the client's Window extents are in.
    Surface {
        origin: (i32, i32),
        scale: Option<f64>,
    },
    /// That the client's own Screen extents are right.
    Screen { scale: Option<f64> },
}

/// The scoped window's [`KwinOrigin`]. `None` when KWin capture is disabled or
/// denied by the portal, for popups, for PID mismatches, for unattested windows,
/// or for a frame KWin's geometry does not explain; those keep the general path.
async fn kwin_origin(
    visited: &[Visited<'_>],
    pid: u32,
    xid: u64,
    scoped_frame: Option<usize>,
) -> Option<KwinOrigin> {
    use crate::wayland::kwin_capture;
    if pid == 0 || xid == 0 || !crate::wayland::is_wayland() {
        return None;
    }
    let root = scoped_toplevel(visited, scoped_frame)?;
    if !kwin_capture::listed(xid) || kwin_capture::popup_owner(xid).is_some() {
        return None;
    }
    // `knows_window` checks `kwin_access::allowed()`, which may query the
    // portal permission store synchronously when its 1s cache expires.
    if !bounded_blocking(move || kwin_capture::knows_window(xid))
        .await
        .unwrap_or(false)
    {
        return None;
    }
    let frame = extents_in(&root.acc, CoordType::Screen).await?;
    bounded_blocking(move || {
        if !kwin_capture::knows_window(xid) || kwin_capture::popup_owner(xid).is_some() {
            return None;
        }
        let windows = kwin_capture::list_windows().ok()?;
        let gate = KwinSurfaceGate {
            allowed: kwin_capture::knows_window(xid),
            is_popup: kwin_capture::popup_owner(xid).is_some(),
            native_wayland: kwin_capture::is_native_wayland(xid),
        };
        let placement = || kwin_capture::placement(xid);
        if gate.native_wayland {
            resolve_kwin_native_surface(&windows, pid, xid, frame, placement, gate).map(|origin| {
                KwinOrigin::Surface {
                    origin,
                    scale: None,
                }
            })
        } else {
            let display_scale = || {
                crate::wayland::logical_layout::largest_scale()
                    .ok()
                    .flatten()
            };
            resolve_kwin_xwayland_client(&windows, pid, xid, frame, placement, display_scale, gate)
        }
    })
    .await
    .flatten()
}

/// What turns the Window extents of each web view into Screen ones.
///
/// WebKit answers both from the same rectangle, translated once for the whole
/// view, but its Screen answer costs a synchronous call to the UI process. So
/// the view's topmost node is asked for both and the others only for Window.
/// A view whose two answers are not a plain translation has no entry.
async fn web_view_shifts(
    visited: &[Visited<'_>],
    scoped_frame: Option<usize>,
) -> HashMap<u64, (i32, i32)> {
    let mut shifts = HashMap::new();
    let mut asked = HashSet::new();
    for node in visited {
        let in_scope = scoped_frame.is_none_or(|scope| scope == node.frame_ordinal);
        let Some(view) = node.web_view.filter(|_| in_scope && node.has_component) else {
            continue;
        };
        if !asked.insert(view) {
            continue;
        }
        let (screen, window) = tokio::join!(
            extents_in(&node.acc, CoordType::Screen),
            extents_in(&node.acc, CoordType::Window)
        );
        if let Some(shift) = screen.zip(window).and_then(|(s, w)| translation(w, s)) {
            shifts.insert(view, shift);
        }
    }
    shifts
}

/// The offset from one rectangle to the other, if they are the same size.
fn translation(from: (i32, i32, i32, i32), to: (i32, i32, i32, i32)) -> Option<(i32, i32)> {
    if (from.2, from.3) != (to.2, to.3) || from.2 <= 0 || from.3 <= 0 {
        return None;
    }
    Some((to.0.checked_sub(from.0)?, to.1.checked_sub(from.1)?))
}

/// Where a web view is in its toplevel, from its entry in [`web_view_shifts`] and
/// the toplevel's Screen extents. A page's Window extents start at the view, not
/// at the toplevel like those of the widgets around it, so a GNOME window's
/// origin (see [`mutter_origin`]) leaves out the shadow and header bar the client
/// draws around the page.
fn web_view_origin(shift: (i32, i32), toplevel: (i32, i32, i32, i32)) -> Option<(i32, i32)> {
    Some((
        shift.0.checked_sub(toplevel.0)?,
        shift.1.checked_sub(toplevel.1)?,
    ))
}

/// What to add to a node's Window extents for its `wanted` ones, or `None` to
/// ask for `wanted` itself. A view's own scroll bars are outside its page and
/// answer Window like Screen, so the page's offset is not theirs.
fn window_shift(
    role: &str,
    web_view: Option<u64>,
    wanted: CoordType,
    shifts: &HashMap<u64, (i32, i32)>,
) -> Option<(i32, i32)> {
    if wanted != CoordType::Screen || role.eq_ignore_ascii_case("scroll bar") {
        return None;
    }
    shifts.get(&web_view?).copied()
}

/// Firefox answers GetExtents for page controls with -1, -1, -1, -1 until its
/// accessibility cache fills, and for hidden ones permanently. A real box
/// proves the cache is live, so only sentinels seen before one are asked again.
struct FirefoxExtents<'a> {
    live: std::cell::Cell<bool>,
    unanswered: std::cell::RefCell<Vec<usize>>,
    /// The page being asked again, if known.
    page: std::cell::Cell<Option<u64>>,
    /// Recent pages that had no real box even after a wait, oldest first.
    probed: &'a Mutex<VecDeque<u64>>,
}

impl<'a> FirefoxExtents<'a> {
    const MAX_PROBED: usize = 32;

    fn new(probed: &'a Mutex<VecDeque<u64>>) -> Self {
        Self {
            live: Default::default(),
            unanswered: Default::default(),
            page: Default::default(),
            probed,
        }
    }

    fn observe(&self, idx: usize, raw: (i32, i32, i32, i32)) {
        if crate::snapshot_queries::plausible_raw_extents(raw) {
            self.live.set(true);
        } else if raw == (-1, -1, -1, -1) && !self.live.get() {
            self.unanswered.borrow_mut().push(idx);
        }
    }

    fn probed(&self) -> std::sync::MutexGuard<'a, VecDeque<u64>> {
        self.probed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The controls to ask once more, after a short wait if none had a real
    /// box. Nothing if such a wait did not help the same page before.
    /// `page_of` names the page of a control, if known.
    async fn requery(
        &self,
        page_of: impl Fn(usize) -> Option<u64>,
        process: impl std::future::Future<Output = Option<String>>,
        deadline: tokio::time::Instant,
    ) -> Vec<usize> {
        const SETTLE: Duration = Duration::from_millis(5);
        let unanswered = self.unanswered.take();
        // Answers arrive in any order.
        let Some(&first) = unanswered.iter().min() else {
            return Vec::new();
        };
        let live = self.live.get();
        if !live {
            self.page.set(page_of(first));
            if self
                .page
                .get()
                .is_some_and(|page| self.probed().contains(&page))
            {
                return Vec::new();
            }
        }
        if !matches!(
            process.await.as_deref(),
            Some("firefox" | "firefox-bin" | "firefox-esr")
        ) {
            return Vec::new();
        }
        if !live {
            if tokio::time::Instant::now() + SETTLE >= deadline {
                return Vec::new();
            }
            tokio::time::sleep(SETTLE).await;
        }
        unanswered
    }

    /// Remembers the page if a second pass that was not cut short left it
    /// without a real box.
    fn remember_page(&self, deadline: tokio::time::Instant) {
        if self.live.get()
            || self.unanswered.borrow().is_empty()
            || tokio::time::Instant::now() >= deadline
        {
            return;
        }
        let Some(page) = self.page.get() else { return };
        let mut probed = self.probed();
        if !probed.contains(&page) {
            if probed.len() == Self::MAX_PROBED {
                probed.pop_front();
            }
            probed.push_back(page);
        }
    }
}

async fn element_and_display_bounds(
    visited: &[Visited<'_>],
    pid: u32,
    xid: u64,
    scoped_frame: Option<usize>,
    include_display: bool,
) -> (
    Vec<(usize, i32, i32, u32, u32)>,
    DisplayBounds,
    bool,
    Option<String>,
) {
    // Query WINDOW-relative extents and add a deterministic screen offset
    // (X11 window origin + GTK4 CSD inset). This fixes GTK4 — whose
    // CoordType::Screen reports every element at (0,0) — by using the
    // distinct per-widget WINDOW coords instead. On Wayland / when no X11
    // window resolves, `offset` is None and we keep the legacy Screen path
    // so non-X11 behaviour is unchanged.
    let window_title = visited.iter().find_map(|node| {
        (scoped_frame.is_none_or(|scope| node.frame_ordinal == scope)
            && matches!(
                node.role.to_ascii_lowercase().as_str(),
                "frame" | "window" | "dialog" | "alert" | "file chooser"
            ))
        .then_some(node.name.as_str())
    });
    // Wayland's `window_to_screen_offset` path never touches X11 (it reads
    // compositor IPC / AT-SPI state instead), so only the X11 branch risks an
    // un-timed blocking round-trip; still route both through `bounded_blocking`
    // so this single call site can't stall the walk past its budget (#42).
    let window_title_owned = window_title.map(str::to_owned);
    let (offset, x11_gtk) = bounded_blocking(move || {
        window_to_screen_offset_with_x11_gtk(pid, xid, window_title_owned.as_deref())
    })
    .await
    .unwrap_or((None, None));
    let (kwin_surface, screen_client, client_scale) =
        match kwin_origin(visited, pid, xid, scoped_frame).await {
            Some(KwinOrigin::Surface { origin, scale }) => (Some(origin), false, scale),
            Some(KwinOrigin::Screen { scale }) => (None, true, scale),
            None => (None, false, None),
        };
    let mutter_surface = mutter_origin(
        pid,
        xid,
        scoped_toplevel(visited, scoped_frame).map(|node| &node.acc),
    )
    .await;
    let offset = kwin_surface.or(mutter_surface).or(offset);
    if crate::wayland::is_wayland()
        && (crate::wayland::hyprland::is_session() || crate::wayland::niri::is_session())
        && (offset.is_none() || scoped_frame.is_none())
    {
        return (
            Vec::new(),
            Vec::new(),
            true,
            Some("the compositor window origin could not be proven; element frames are omitted. Use element_token clicks instead of pixel coordinates.".into()),
        );
    }
    if offset.is_none()
        && bounded_blocking(move || exact_wayland_origin_required(xid))
            .await
            .unwrap_or(true)
    {
        return (
            Vec::new(),
            Vec::new(),
            true,
            Some("the compositor window origin could not be proven; element frames are omitted. Use element_token clicks instead of pixel coordinates.".into()),
        );
    }
    if !window_scope_proven_async(pid, xid, scoped_frame).await {
        return (
            Vec::new(),
            Vec::new(),
            true,
            Some("the window scope could not be proven; element frames are omitted. Use element_token clicks instead of pixel coordinates.".into()),
        );
    }
    let coord = if offset.is_some() {
        CoordType::Window
    } else {
        CoordType::Screen
    };
    let display = if crate::wayland::is_wayland() {
        None
    } else {
        bounded_blocking(x11_display_size).await.flatten()
    };
    // Chromium on X11 labels its component extents as Screen while
    // returning coordinates relative to the renderer frame. Rebase
    // those values by comparing the top-level accessible frame with
    // the actual X11 window origin. Correct screen-coordinate providers
    // produce a zero delta; Chromium's local (0,0) frame produces the
    // required window-origin delta. GTK's explicit Window-coordinate
    // path above remains authoritative when available.
    let top_level_frame = top_level_component_node(visited, scoped_frame);
    let (x11_window, top_level, accessible_frame, screen_rebase) =
        if offset.is_none() && !crate::wayland::is_wayland() && xid != 0 {
            let x11_window = bounded_blocking(move || x11_window_geometry(xid))
                .await
                .flatten();
            let top_level = bounded_blocking(move || x11_top_level_geometry(xid))
                .await
                .flatten();
            let accessible_frame = match (x11_window, top_level_frame) {
                (Some(_), Some(frame)) => extents_in(&frame.acc, CoordType::Screen).await,
                _ => None,
            };
            let screen_rebase = match (x11_window, accessible_frame) {
                (Some(window), Some(frame)) => screen_extent_rebase(window, frame, top_level),
                _ => None,
            };
            (x11_window, top_level, accessible_frame, screen_rebase)
        } else {
            (None, None, None, None)
        };
    // Renderer bridges can expose Window coordinates relative to an internal
    // frame whose origin is not (0,0) (Chromium commonly reports a negative
    // title-bar offset). Normalize that frame to the compositor window origin
    // before adding the screen offset. Native GTK reports (0,0), so this is a
    // no-op there.
    let window_frame_extents = if offset.is_some() {
        match top_level_frame {
            Some(frame) => window_extents(&frame.acc).await,
            None => None,
        }
    } else {
        None
    };
    let window_frame_extents = match client_scale {
        Some(scale) => window_frame_extents.and_then(|extents| unscale_extents(extents, scale)),
        None => window_frame_extents,
    };
    let window_frame_origin = window_frame_extents.map(|(x, y, _, _)| (x, y));
    // Refine the X11 `_GTK_FRAME_EXTENTS` offset against the top-level frame's
    // own Screen/Window extents so Chromium, Firefox, GTK3, and GTK 4.6 do not
    // double-count their CSD shadow inset. Reuses `window_frame_extents` when
    // targeting the same node (on X11 `client_scale` is always `None`).
    let x11_resolved = if let Some(gtk) = x11_gtk {
        let (frame_screen, frame_window) = match unambiguous_top_level_frame(visited, scoped_frame)
        {
            Some(frame) if top_level_frame.is_some_and(|top| std::ptr::eq(top, frame)) => (
                extents_in(&frame.acc, CoordType::Screen).await,
                window_frame_extents,
            ),
            Some(frame) => {
                tokio::join!(
                    extents_in(&frame.acc, CoordType::Screen),
                    window_extents(&frame.acc),
                )
            }
            None => (None, None),
        };
        resolve_x11_gtk_window_offset(
            gtk.geometry,
            gtk.extents,
            frame_screen,
            frame_window,
            display,
        )
    } else {
        None
    };
    // GTK4 on X11 without `_GTK_FRAME_EXTENTS` (for example under Openbox, which
    // does not advertise that hint) stays on `CoordType::Screen` even though
    // `GetExtents(Screen)` returns `(0, 0, w, h)` for every widget. Recover
    // those elements from `CoordType::Window` plus the verified client origin
    // instead of shifting every control onto `(window_x, window_y)`.
    let collapsed_x11_fallback =
        match x11_window.and_then(|window| collapsed_x11_window_origin(window, accessible_frame)) {
            Some((client_origin, frame_screen_collapsed)) => {
                let collapsed_frame_origin = match top_level_frame {
                    Some(frame) => window_extents(&frame.acc).await.map(|(x, y, _, _)| (x, y)),
                    None => None,
                };
                Some(X11WindowFallback {
                    client_origin,
                    top_level_origin: top_level.map(|(x, y, _, _)| (x, y)),
                    window_frame_origin: collapsed_frame_origin,
                    frame_screen_collapsed,
                })
            }
            None => None,
        };
    // niri's origin is its window geometry. A toolkit's Window extents start
    // there only when its frame is that size: GTK 3 measures from its
    // client-side shadow, Chromium from its resize margins, and where the
    // window starts inside such a frame is not on the bus. Publish no frames
    // rather than shifted ones.
    if crate::wayland::is_wayland() && crate::wayland::niri::is_session() {
        let window = bounded_blocking(move || {
            if xid != 0 {
                crate::wayland::niri::window_for_id(xid).ok()
            } else {
                crate::wayland::niri::window_for_pid(pid)
            }
        })
        .await
        .flatten();
        let window_size = window
            .and_then(|window| window.placement.ok())
            .map(|placed| (placed.rect.width, placed.rect.height));
        if !niri_frame_fits(window_frame_extents, window_size) {
            dlog!(
                "element bounds: niri window {xid} is {window_size:?} but its accessible frame \
                 is {window_frame_extents:?}; publishing no frames"
            );
            return (
                Vec::new(),
                Vec::new(),
                true,
                Some(
                    "the toolkit frame includes client-side decoration margins and does not match niri's window size, so shifted element frames were not published. Use element_token clicks; to get frames, set niri's prefer-no-csd window rule for this app and re-read.".into(),
                ),
            );
        }
    }
    // Add compositor decorations and the embedded document origin for web
    // descendants only. Electron commonly contributes zero for both; WebKitGTK
    // under Sway needs the sum.
    let web_document_origin = if offset.is_some() {
        let origin = web_document_origin_for_visited(visited, pid, xid, scoped_frame).await;
        let scale = client_scale.unwrap_or(1.0);
        let logical = |value: i32| (f64::from(value) / scale).round() as i32;
        origin.map(|(x, y)| (logical(x), logical(y)))
    } else {
        None
    };
    let (offset_x, offset_y) = match x11_resolved {
        Some(resolved) => resolved.origin,
        None => rebase_renderer_window_offset(
            offset.or(screen_rebase).unwrap_or((0, 0)),
            window_frame_origin,
        ),
    };
    if let Some(resolved) = x11_resolved {
        dlog!(
            "element bounds: WINDOW coords + X11 offset ({},{}) ({:?})",
            resolved.origin.0,
            resolved.origin.1,
            resolved.source
        );
    } else if let Some((ox, oy)) = offset {
        dlog!("element bounds: WINDOW coords + screen offset ({ox},{oy})");
    } else if let Some((ox, oy)) = screen_rebase {
        dlog!("element bounds: SCREEN coords + X11 frame rebase ({ox},{oy})");
    }

    let mut action_nodes: Vec<&Visited> = visited.iter().filter(|v| is_indexable(v)).collect();
    let action_count = action_nodes.len();
    if include_display {
        // The rows `render` shows without an index, in the same order.
        action_nodes.extend(visited.iter().filter(|v| {
            scoped_frame.is_none_or(|frame| frame == v.frame_ordinal)
                && !is_indexable(v)
                && !v.name.is_empty()
                && v.showing
        }));
    }
    // Hard wall-clock budget for the whole collection: on pathological
    // trees individual D-Bus calls each burn up to CALL_TIMEOUT (geany's
    // unrealized nodes did exactly that). Return whatever was collected
    // in time, but do not impose an index-based node cap: a cap silently
    // stripped frames from valid controls later in renderer trees and
    // made PX targeting depend on DOM order.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20).min(remaining_budget());
    // Bounds are independent read-only queries. Overlap a bounded number of
    // calls instead of serializing thousands of unrealized menu components.
    // Preserve original indices, all extents checks, and per-call timeouts.
    let origin_attested = kwin_surface.is_some()
        || mutter_surface.is_some()
        || bounded_blocking(move || native_wayland_origin_attested(pid, xid))
            .await
            .unwrap_or(false);
    // Under a scale, Chromium's Window extents for a page on X11 are its physical
    // screen position less the frame's logical one. Its Screen extents are sound.
    let web_coord = if screen_client {
        CoordType::Screen
    } else {
        coord
    };
    let attested = kwin_surface.is_some() || screen_client;
    let web_scale = if attested && client_scale.is_none() {
        within_half_budget(web_content_scale_for_visited(
            visited,
            xid,
            scoped_frame,
            attested,
            web_coord,
        ))
        .await
        .flatten()
    } else {
        None
    };
    // Only LibreOffice mixes the two, so no other app pays for the extra queries.
    let device_pixels = if crate::wayland::is_wayland()
        && client_scale.is_none()
        && !screen_client
        && process_name(pid).as_deref() == Some("soffice.bin")
    {
        within_half_budget(device_pixel_subtrees(visited, scoped_frame, coord))
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let device_pixels = &device_pixels;
    let shifts = if coord == CoordType::Screen || screen_client {
        web_view_shifts(visited, scoped_frame).await
    } else {
        HashMap::new()
    };
    let shifts = &shifts;
    static PROBED: Mutex<VecDeque<u64>> = Mutex::new(VecDeque::new());
    let firefox = &FirefoxExtents::new(&PROBED);
    let action_nodes = &action_nodes;
    let query = |idx: usize| async move {
        let node = action_nodes[idx];
        let in_web_content = node.in_web_doc || is_web_document_role(&node.role);
        let scale = client_scale
            .or(web_scale.filter(|_| in_web_content))
            .or_else(|| {
                let position = visited.element_offset(node)?;
                device_pixels
                    .iter()
                    .find(|(subtree, _)| subtree.contains(&position))
                    .map(|(_, scale)| *scale)
            });
        let on_screen = screen_client && (in_web_content || client_scale.is_some());
        let comp = interface_of::<ComponentProxy<'_>>(&node.acc).await?;
        let comp = &comp;
        let extents = |wanted| async move {
            let shift = window_shift(&node.role, node.web_view, wanted, shifts);
            let space = if shift.is_some() {
                CoordType::Window
            } else {
                wanted
            };
            let raw = call(comp.get_extents(space)).await?.ok()?;
            if idx < action_count && node.in_web_doc {
                firefox.observe(idx, raw);
            }
            let (x, y, w, h) = raw;
            let (dx, dy) = shift.unwrap_or_default();
            Some((x.checked_add(dx)?, y.checked_add(dy)?, w, h))
        };
        // A trustworthy Screen answer wins over the Window reconstruction
        // (see `screen_extents_trusted`); web content keeps its document
        // origin path.
        if coord == CoordType::Window && !node.in_web_doc && scale.is_none() && !on_screen {
            if let Some(raw) = extents(CoordType::Screen).await {
                if screen_answer_overrides_window(raw, display, origin_attested) {
                    return project_screen_extents(raw, (0, 0), None).map(|bounds| (idx, bounds));
                }
            }
        }
        let (coord, offset) = if on_screen {
            (web_coord, (0, 0))
        } else {
            (coord, (offset_x, offset_y))
        };
        if let Some(raw) = extents(coord).await {
            if coord == CoordType::Screen && !node.in_web_doc && scale.is_none() {
                if let Some(bounds) =
                    recover_collapsed_x11_screen_extents(comp, raw, collapsed_x11_fallback).await
                {
                    return Some((idx, bounds));
                }
            }
            let document_origin = if node.in_web_doc && !on_screen {
                web_document_origin
            } else {
                None
            };
            return project_scaled_screen_extents(raw, scale, offset, document_origin)
                .map(|bounds| (idx, bounds));
        }
        None
    };
    let queries = scoped_component_nodes(action_nodes, scoped_frame, |node| {
        (node.frame_ordinal, node.has_component)
    })
    .map(|(idx, _)| query(idx));
    let mut collected = crate::snapshot_queries::collect_indexed(queries, deadline).await;
    let process = async { bounded_blocking(move || process_name(pid)).await.flatten() };
    // Page content directly follows its outermost document in tree order, and
    // iframe documents are themselves `in_web_doc`.
    let page_of = |idx: usize| {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let position = visited.element_offset(action_nodes[idx])?;
        let document = visited[..position]
            .iter()
            .rfind(|node| !node.in_web_doc)
            .filter(|node| is_web_document_role(&node.role))?;
        let mut key = DefaultHasher::new();
        pid.hash(&mut key);
        document.object_ref.bus.hash(&mut key);
        document.object_ref.path.hash(&mut key);
        Some(key.finish())
    };
    let unanswered = firefox.requery(page_of, process, deadline).await;
    if !unanswered.is_empty() {
        let queries = unanswered.into_iter().map(query);
        collected.extend(crate::snapshot_queries::collect_indexed(queries, deadline).await);
        collected.sort_unstable_by_key(|(idx, _)| *idx);
        firefox.remember_page(deadline);
    }
    let complete = tokio::time::Instant::now() < deadline;
    if !complete {
        dlog!(
            "snapshot bounds: time budget exhausted; returning {} bound(s)",
            collected.len()
        );
    }
    let (mut actions, mut display) = (Vec::new(), Vec::new());
    for (idx, (x, y, w, h)) in collected {
        if idx < action_count {
            actions.push((idx, x, y, w, h));
        } else {
            display.push((idx - action_count, x, y, w, h));
        }
    }
    (actions, display, complete, None)
}

#[cfg(test)]
mod web_content_scale_tests {
    use super::{
        device_pixel_child_scale, project_scaled_screen_extents, screen_web_content_scale,
        subtree_end, unscale_extents, web_content_scale, web_content_scale_allowed,
        web_content_scale_for_visited, MAX_WEB_CONTENT_SCALE, MIN_WEB_CONTENT_VIEW_PX,
    };

    #[test]
    fn a_page_reported_in_physical_pixels_gives_the_display_scale() {
        // Chromium 159 and Electron 39 at 125%.
        assert_eq!(
            web_content_scale((16, 97, 668, 371), (20, 121, 835, 464)),
            Some(1.25)
        );
        assert_eq!(
            web_content_scale((0, 29, 600, 371), (0, 36, 750, 464)),
            Some(1.25)
        );
        // 1.1 is 132/120; the sizes alone would give 1.1002.
        assert_eq!(
            web_content_scale((0, 0, 1897, 900), (0, 0, 2087, 990)),
            Some(1.1)
        );
        assert_eq!(
            web_content_scale((0, 0, 300, 700), (0, 0, 600, 1400)),
            Some(2.0)
        );
        assert_eq!(
            unscale_extents((50, 86, 250, 75), 1.25),
            Some((40, 69, 200, 60))
        );
    }

    #[test]
    fn a_window_partly_off_the_screen_still_gives_the_display_scale() {
        // Chromium and Electron 39 under XWayland at 125%, 23 pixels past the
        // left edge.
        for (view, document) in [
            ((-24, 106, 670, 373), (-30, 132, 838, 467)),
            ((-24, 309, 600, 371), (-30, 386, 750, 464)),
        ] {
            assert_eq!(screen_web_content_scale(view, document), Some(1.25));
            // A position in the window's own surface can't be negative.
            assert_eq!(web_content_scale(view, document), None);
        }
    }

    #[test]
    fn a_page_that_does_not_fill_its_view_at_one_scale_is_left_alone() {
        let view = (16, 97, 668, 371);
        for document in [
            view,
            // Within rounding of the same size.
            (16, 97, 669, 372),
            // A page as tall as its content.
            (16, 97, 668, 2400),
            // The right size in the wrong place, and the reverse.
            (16, 97, 835, 464),
            (20, 121, 835, 480),
            (20, 121, 0, 0),
            // Smaller than its view.
            (8, 49, 334, 186),
        ] {
            assert_eq!(web_content_scale(view, document), None, "{document:?}");
        }
        // A pixel of rounding is most of 1% in a small view.
        assert_eq!(
            web_content_scale((16, 97, 100, 80), (16, 97, 101, 81)),
            None
        );
        assert_eq!(
            web_content_scale((16, 97, 371, 668), (16, 97, 371, 2400)),
            None
        );
        assert_eq!(web_content_scale((0, 0, 0, 0), (0, 0, 835, 464)), None);
    }

    #[test]
    fn web_content_scale_rejects_tiny_huge_negative_and_sentinel_extents() {
        // Boundary acceptance at the minimum view size and maximum scale.
        assert_eq!(
            web_content_scale(
                (0, 0, MIN_WEB_CONTENT_VIEW_PX, MIN_WEB_CONTENT_VIEW_PX),
                (
                    0,
                    0,
                    MIN_WEB_CONTENT_VIEW_PX * 2,
                    MIN_WEB_CONTENT_VIEW_PX * 2
                ),
            ),
            Some(2.0)
        );
        assert_eq!(
            web_content_scale((0, 0, 120, 120), (0, 0, 480, 480)),
            Some(MAX_WEB_CONTENT_SCALE)
        );

        for (view, document) in [
            // Tiny views cannot reliably infer a scale.
            ((0, 0, 1, 1), (0, 0, 800, 600)),
            ((0, 0, 1, 1), (0, 0, 2, 2)),
            (
                (0, 0, MIN_WEB_CONTENT_VIEW_PX - 1, 100),
                (0, 0, (MIN_WEB_CONTENT_VIEW_PX - 1) * 2, 200),
            ),
            (
                (0, 0, 100, MIN_WEB_CONTENT_VIEW_PX - 1),
                (0, 0, 200, (MIN_WEB_CONTENT_VIEW_PX - 1) * 2),
            ),
            // Implied scale above MAX_WEB_CONTENT_SCALE (481/120, 5.0, huge).
            ((0, 0, 120, 120), (0, 0, 481, 481)),
            ((0, 0, 300, 200), (0, 0, 1500, 1000)),
            ((0, 0, 16, 16), (0, 0, i32::MAX, i32::MAX)),
            // Negative origins and unrealized-widget sentinels.
            ((-1, 0, 600, 400), (-2, 0, 1200, 800)),
            ((0, -1, 600, 400), (0, -2, 1200, 800)),
            ((-16384, -16384, 600, 400), (-32768, -32768, 1200, 800)),
            ((0, 0, 600, 400), (i32::MIN, 0, 1200, 800)),
            ((i32::MIN, 0, 600, 400), (0, 0, 1200, 800)),
        ] {
            assert_eq!(
                web_content_scale(view, document),
                None,
                "view={view:?} document={document:?}"
            );
        }
    }

    #[test]
    fn unscale_extents_rejects_invalid_scales_and_sentinels() {
        for bad_scale in [
            0.0,
            -0.0,
            -1.0,
            -2.5,
            0.5,
            1.0 - f64::EPSILON,
            1.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            MAX_WEB_CONTENT_SCALE + 0.01,
            100.0,
        ] {
            assert_eq!(
                unscale_extents((50, 86, 250, 75), bad_scale),
                None,
                "scale={bad_scale:?}"
            );
        }
        assert_eq!(
            unscale_extents((40, 80, 200, 60), MAX_WEB_CONTENT_SCALE),
            Some((10, 20, 50, 15))
        );
        assert_eq!(
            unscale_extents((-16384, -16384, 100, 100), 2.0),
            Some((-8192, -8192, 50, 50))
        );
        assert_eq!(
            unscale_extents((i32::MAX, i32::MAX, 100, 100), 2.0),
            Some((1_073_741_824, 1_073_741_824, 50, 50))
        );
    }

    #[test]
    fn libreoffice_panels_prove_their_device_scale() {
        // LibreOffice Draw 26 (Qt 6.12) on a Plasma display at 200%.
        let frame = (1646, 957);
        let panel = (0, 60, 3292, 1854);
        let menu_bar = (0, 0, 1646, 30);
        assert_eq!(device_pixel_child_scale(frame, panel), Some(2.0));
        assert_eq!(device_pixel_child_scale(frame, menu_bar), None);
        // Its toolbar button lands under the 30 pixel menu bar.
        assert_eq!(
            project_scaled_screen_extents((0, 60, 79, 41), Some(2.0), (100, 200), None),
            Some((100, 230, 40, 21))
        );
    }

    #[test]
    fn other_oversized_children_prove_no_device_scale() {
        let frame = (1000, 600);
        for child in [
            (0, 0, 1000, 600),    // the same pixels as the frame
            (0, 0, 1500, 900),    // not a whole scale
            (0, 0, 2000, 1400),   // too tall for the scale its width suggests
            (40, 0, 2000, 1000),  // doesn't start at the frame's edge
            (0, -50, 2000, 1000), // scrolled
            (0, 0, 4000, 2400),   // beyond any scale looked for
            (0, 0, 0, 0),
            (-32768, -32768, 2000, 1000),
        ] {
            assert_eq!(device_pixel_child_scale(frame, child), None, "{child:?}");
        }
        assert_eq!(device_pixel_child_scale((0, 0), (0, 0, 2, 2)), None);
    }

    #[test]
    fn a_subtree_ends_at_the_next_node_as_shallow() {
        // frame, panel, tool bar, button, menu bar, frame
        let depths = [0, 1, 2, 3, 1, 0];
        let end = |start| subtree_end(depths.iter().copied(), start);
        assert_eq!([end(1), end(2), end(4), end(5)], [4, 4, 5, 6]);
    }

    #[test]
    fn project_scaled_screen_extents_rejects_sentinels_before_unscaling() {
        for sentinel in [
            (-32768, -32768, 100, 100),
            (-16385, 0, 100, 100),
            (0, -16385, 100, 100),
            (i32::MIN, 0, 100, 100),
            (0, i32::MIN, 100, 100),
        ] {
            assert_eq!(
                unscale_extents(sentinel, 2.0),
                None,
                "sentinel={sentinel:?}"
            );
            assert_eq!(
                project_scaled_screen_extents(sentinel, Some(2.0), (100, 200), None),
                None,
                "sentinel={sentinel:?}"
            );
        }
        // Still rejects extents whose size shrinks to <= 1 after unscaling.
        assert_eq!(
            project_scaled_screen_extents((10, 20, 2, 2), Some(2.0), (0, 0), None),
            None
        );
        // Invalid scale fails closed instead of passing unscaled coordinates through.
        assert_eq!(
            project_scaled_screen_extents((50, 86, 250, 75), Some(f64::NAN), (0, 0), None),
            None
        );
        assert_eq!(
            project_scaled_screen_extents((50, 86, 250, 75), Some(1.0), (0, 0), None),
            None
        );
        // Valid scaled and unscaled extents project with the supplied offset.
        assert_eq!(
            project_scaled_screen_extents((50, 86, 250, 75), Some(1.25), (100, 200), None),
            Some((140, 269, 200, 60))
        );
        assert_eq!(
            project_scaled_screen_extents((50, 86, 250, 75), None, (100, 200), None),
            Some((150, 286, 250, 75))
        );
    }

    #[tokio::test]
    async fn web_content_scale_requires_attested_kwin_surface() {
        assert!(!web_content_scale_allowed(false, 0xE000_0001, Some(0)));
        assert!(!web_content_scale_allowed(true, 0, Some(0)));
        assert!(!web_content_scale_allowed(true, 0xE000_0001, None));
        assert!(web_content_scale_allowed(true, 0xE000_0001, Some(0)));
        assert_eq!(
            web_content_scale_for_visited(
                &[],
                0xE000_0001,
                Some(0),
                false,
                atspi::CoordType::Window
            )
            .await,
            None
        );
        assert_eq!(
            web_content_scale_for_visited(&[], 0, Some(0), true, atspi::CoordType::Window).await,
            None
        );
        assert_eq!(
            web_content_scale_for_visited(&[], 0xE000_0001, None, true, atspi::CoordType::Window)
                .await,
            None
        );
    }
}

#[cfg(test)]
mod walk_bounds_tests {
    use super::walk_bounds_usable;

    #[test]
    fn degenerate_window_origin_is_rejected() {
        // A closed menu item projects (0,0,0,0) onto the window origin.
        assert_eq!(
            walk_bounds_usable(Some((40, 60, 0, 0)), Some((1920, 1080))),
            None
        );
        assert_eq!(walk_bounds_usable(None, Some((1920, 1080))), None);
    }

    #[test]
    fn off_screen_bounds_are_rejected() {
        assert_eq!(
            walk_bounds_usable(Some((2000, 10, 50, 20)), Some((1920, 1080))),
            None
        );
        assert_eq!(
            walk_bounds_usable(Some((-80, 10, 50, 20)), Some((1920, 1080))),
            None
        );
    }

    #[test]
    fn real_bounds_pass_through() {
        assert_eq!(
            walk_bounds_usable(Some((100, 200, 80, 24)), Some((1920, 1080))),
            Some((100, 200, 80, 24))
        );
        assert_eq!(
            walk_bounds_usable(Some((100, 200, 80, 24)), None),
            Some((100, 200, 80, 24))
        );
    }
}

#[cfg(test)]
mod screen_extents_tests {
    use super::screen_extents_trusted;

    #[test]
    fn trusts_plausible_on_screen_extents() {
        assert!(screen_extents_trusted(
            (70, 110, 848, 433),
            Some((1920, 1080))
        ));
        assert!(screen_extents_trusted(
            (76, 1045, 43, 32),
            Some((1920, 1080))
        ));
    }

    #[test]
    fn rejects_sentinels_and_off_screen_answers() {
        // GTK4 (newer a11y) collapses every element to the origin.
        assert!(!screen_extents_trusted((0, 0, 100, 20), Some((1920, 1080))));
        // Unrealized widgets report INT_MIN.
        assert!(!screen_extents_trusted(
            (i32::MIN, i32::MIN, 1, 1),
            Some((1920, 1080))
        ));
        // Entirely off the display.
        assert!(!screen_extents_trusted(
            (2000, 10, 40, 20),
            Some((1920, 1080))
        ));
        assert!(!screen_extents_trusted(
            (-500, 10, 40, 20),
            Some((1920, 1080))
        ));
    }
}

#[cfg(test)]
mod screen_override_tests {
    use super::{
        project_screen_extents, screen_answer_overrides_window, translation, web_view_origin,
    };

    #[test]
    fn attested_origin_rejects_window_local_screen_answer() {
        // GTK3 on Hyprland reports window-local (12,211) as Screen; with no
        // display bounds it would otherwise pass `screen_extents_trusted`.
        let local = (12, 211, 917, 34);
        assert!(screen_answer_overrides_window(local, None, false));
        assert!(!screen_answer_overrides_window(local, None, true));
        // Window extents plus the attested nonzero origin give screen space.
        assert_eq!(
            project_screen_extents(local, (955, 349), None),
            Some((967, 560, 917, 34))
        );
    }

    #[test]
    fn xwayland_or_unattested_screen_answer_wins() {
        // XWayland GTK/LibreOffice report true screen extents; without an
        // exact native-client attestation they must not be discarded. A zero
        // address never attests, without consulting the compositor.
        assert!(!super::native_wayland_origin_attested(1, 0));
        assert!(super::screen_answer_overrides_window(
            (967, 560, 917, 34),
            None,
            super::native_wayland_origin_attested(1, 0)
        ));
    }

    #[test]
    fn x11_screen_answer_still_wins_with_display_bounds() {
        let screen = (70, 110, 848, 433);
        assert!(screen_answer_overrides_window(
            screen,
            Some((1920, 1080)),
            false
        ));
    }

    #[test]
    fn invalid_screen_answers_never_override() {
        for attested in [false, true] {
            assert!(!screen_answer_overrides_window(
                (i32::MIN, i32::MIN, 1, 1),
                None,
                attested
            ));
            assert!(!screen_answer_overrides_window(
                (0, 0, 100, 20),
                None,
                attested
            ));
        }
        assert_eq!(
            project_screen_extents((i32::MIN, i32::MIN, 1, 1), (955, 349), None),
            None
        );
    }

    #[test]
    fn a_page_on_gnome_is_below_its_windows_shadow_and_header_bar() {
        // A Tauri window on GNOME Shell 46: Mutter puts its surface at (33,92)
        // and the visible window, 26 px in and 23 px down, at (59,115).
        let toplevel = (0, 0, 952, 849);
        let shift = translation((0, 0, 900, 760), (26, 60, 900, 760)).unwrap();
        let view = web_view_origin(shift, toplevel);
        assert_eq!(
            project_screen_extents((0, 0, 900, 760), (33, 92), view),
            Some((59, 152, 900, 760))
        );
        // A client that knows its place says it for the toplevel too.
        let placed = web_view_origin((shift.0 + 300, shift.1 + 200), (300, 200, 952, 849));
        assert_eq!(placed, view);
        assert_eq!(web_view_origin((i32::MIN, 0), (1, 0, 1, 1)), None);
    }

    #[test]
    fn web_document_origin_is_added_after_window_offset() {
        assert_eq!(
            project_screen_extents((10, 20, 30, 40), (955, 349), Some((0, 80))),
            Some((965, 449, 30, 40))
        );
    }

    #[test]
    fn project_screen_extents_rejects_coordinate_overflow() {
        for (raw, offset, doc) in [
            ((i32::MAX, 0, 10, 10), (1, 0), None),
            ((0, i32::MAX, 10, 10), (0, 1), None),
            ((10, 20, 10, 10), (i32::MAX - 5, 0), None),
            ((10, 20, 10, 10), (0, 0), Some((i32::MAX, 0))),
            ((-16, 0, 10, 10), (i32::MIN, 0), None),
            ((0, -16, 10, 10), (0, 0), Some((0, i32::MIN))),
        ] {
            assert_eq!(
                project_screen_extents(raw, offset, doc),
                None,
                "{raw:?} + {offset:?} + {doc:?}"
            );
        }
    }
}

#[cfg(test)]
mod stacking_z_index_tests {
    use super::z_index_from_stacking;
    use crate::x11::WindowInfo;

    fn window(pid: u32, title: &str, z: usize) -> WindowInfo {
        WindowInfo {
            xid: 100 + z as u64,
            pid: Some(pid),
            app_name: "app".into(),
            title: title.into(),
            is_on_screen: true,
            z_index: Some(z),
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        }
    }

    #[test]
    fn frames_take_the_stacking_position_of_the_same_pid_and_title() {
        let stacking = vec![
            window(7, "GNU Image Manipulation Program", 2),
            window(9, "Other", 3),
            window(7, "Brightness-Contrast", 4),
        ];
        assert_eq!(
            z_index_from_stacking(&stacking, 7, "Brightness-Contrast"),
            Some(4)
        );
        assert_eq!(
            z_index_from_stacking(&stacking, 7, "GNU Image Manipulation Program"),
            Some(2)
        );
        // Unknown title with several candidates: no guess.
        assert_eq!(z_index_from_stacking(&stacking, 7, "Untitled"), None);
        // A pid with exactly one X toplevel maps regardless of the title.
        assert_eq!(z_index_from_stacking(&stacking, 9, "anything"), Some(3));
        assert_eq!(z_index_from_stacking(&stacking, 11, "anything"), None);
        assert_eq!(z_index_from_stacking(&[], 7, "anything"), None);
    }
}

#[cfg(test)]
mod frame_correlation_tests {
    use super::{correlate_frame_to_window, settled_frame_match, FRAME_MATCH_TOLERANCE_PX};
    use crate::x11::WindowInfo;

    fn window(x: i32, y: i32, width: u32, height: u32) -> WindowInfo {
        WindowInfo {
            xid: 4242,
            pid: Some(99),
            app_name: "Google-chrome".to_owned(),
            title: "Cua - Google Chrome".to_owned(),
            is_on_screen: true,
            z_index: Some(3),
            x,
            y,
            width,
            height,
        }
    }

    /// The configuration that made the existing-profile route unreachable: one
    /// browser process publishing three windows.
    #[test]
    fn picks_the_frame_matching_the_named_window_among_siblings() {
        let candidates = [
            (0usize, (144, 51, 1244, 953)),
            (1, (438, 80, 1050, 953)),
            (2, (550, 225, 500, 584)),
        ];
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(438, 80, 1050, 953)),
            Some(1)
        );
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(550, 225, 500, 584)),
            Some(2)
        );
    }

    /// Server-side decorations shift a frame's reported origin; a small offset
    /// must still resolve rather than fall back to an application-wide walk.
    #[test]
    fn tolerates_decoration_offsets() {
        let candidates = [(0usize, (440, 108, 1050, 925)), (1, (144, 51, 1244, 953))];
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(438, 80, 1050, 953)),
            Some(0)
        );
    }

    /// Two windows of the same geometry cannot be told apart this way, and the
    /// caller needs a refusal rather than a coin flip.
    #[test]
    fn refuses_when_two_frames_are_equally_plausible() {
        let candidates = [(0usize, (438, 80, 1050, 953)), (1, (438, 80, 1050, 953))];
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(438, 80, 1050, 953)),
            None
        );
    }

    #[test]
    fn an_exact_match_resolves_among_cascaded_windows_of_one_size() {
        let candidates = [(0usize, (10, 37, 1050, 753)), (1, (20, 47, 1050, 753))];
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(10, 37, 1050, 753)),
            Some(0)
        );
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(20, 47, 1050, 753)),
            Some(1)
        );
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(15, 42, 1050, 753)),
            None
        );
    }

    /// GTK3 under a WM with 1 px borders reports each frame's decorated
    /// bounds, so the second window's frame equals the first window's client
    /// rectangle while the first window's own frame is 2 px larger.
    #[test]
    fn refuses_an_exact_match_when_the_runner_up_may_be_the_decorated_window() {
        let candidates = [(0usize, (100, 100, 602, 402)), (1, (101, 101, 600, 400))];
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(101, 101, 600, 400)),
            None
        );
    }

    /// A same-size sibling closer than the decorated frame must not hide it.
    #[test]
    fn refuses_an_exact_match_when_any_close_frame_may_be_the_decorated_window() {
        let candidates = [
            (0usize, (100, 100, 602, 402)),
            (1, (101, 101, 600, 400)),
            (2, (103, 103, 600, 400)),
        ];
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(101, 101, 600, 400)),
            None
        );
    }

    /// Two stacked same-size windows: the target moved 2 px after its bounds
    /// were read, so the stationary sibling's frame sits exactly on the stale
    /// bounds. The exact match must not stand.
    #[test]
    fn refuses_an_exact_match_when_the_window_moved_while_frames_were_read() {
        let candidates = [(0usize, (100, 100, 600, 400)), (1, (102, 102, 600, 400))];
        let stale = window(100, 100, 600, 400);
        assert_eq!(
            settled_frame_match(&candidates, &stale, &[], || Some(window(
                102, 102, 600, 400
            ))),
            None
        );
        assert_eq!(
            settled_frame_match(&candidates, &stale, &[], || Some(window(
                100, 100, 600, 400
            ))),
            Some(0)
        );
        assert_eq!(settled_frame_match(&candidates, &stale, &[], || None), None);
    }

    /// The target moved onto a same-size sibling and AT-SPI still reports the
    /// target's old position: the sibling's frame is the exact match. Both
    /// native reads agree, so only the shared native bounds give it away.
    #[test]
    fn refuses_an_exact_match_when_another_native_window_shares_the_bounds() {
        let candidates = [(0usize, (100, 100, 600, 400)), (1, (110, 110, 600, 400))];
        let target = window(100, 100, 600, 400);
        let sibling = WindowInfo {
            xid: 7,
            ..window(100, 100, 600, 400)
        };
        let elsewhere = WindowInfo {
            xid: 7,
            ..window(300, 300, 600, 400)
        };
        assert_eq!(
            settled_frame_match(&candidates, &target, &[target.clone(), sibling], || {
                Some(target.clone())
            }),
            None
        );
        assert_eq!(
            settled_frame_match(&candidates, &target, &[target.clone(), elsewhere], || {
                Some(target.clone())
            }),
            Some(0)
        );
    }

    /// Zero-area extents are what a frame reports before it has been mapped;
    /// they must never be treated as a match for a real window.
    #[test]
    fn ignores_frames_without_usable_extents() {
        let candidates = [(0usize, (0, 0, 0, 0)), (1, (438, 80, 1050, 953))];
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(438, 80, 1050, 953)),
            Some(1)
        );
    }

    /// Being the only candidate is not evidence of correspondence. (The walk
    /// does short-circuit a genuinely single-top-level application before it
    /// reaches this function — see `resolve_window_frame`.)
    #[test]
    fn a_sole_candidate_still_has_to_be_close_enough() {
        let far_away = i32::try_from(FRAME_MATCH_TOLERANCE_PX).unwrap() + 500;
        let candidates = [(0usize, (far_away, far_away, 1050, 953))];
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(438, 80, 1050, 953)),
            None
        );
    }
}

#[cfg(test)]
mod coord_tests {
    use super::parse_gtk_frame_extents;
    use super::OP_DEADLINE;
    use super::{
        activation_index, atspi_state_flags, before_snapshot_deadline, bounded_blocking,
        combine_wayland_content_offsets, counts_as_showing, descend_into_children, display_row,
        hyprland_document_top_inset, is_activation_action, is_anonymous_wrapper,
        is_indexable_capabilities, listing_state, project_screen_extents,
        rebase_renderer_window_offset, scoped_component_nodes, screen_extent_rebase,
        select_click_target, select_web_document, wayland_window_origin, ApplicationSelection,
        Node, ParentChain, RowNote,
    };
    use atspi::{State, StateSet};
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::time::Duration;

    type Extents = (i32, i32, i32, i32);
    const UNANSWERED: Extents = (-1, -1, -1, -1);
    const REAL_BOX: Extents = (20, 30, 40, 50);

    const HIDDEN: (Extents, Extents) = (UNANSWERED, UNANSWERED);
    const WAITED: Duration = Duration::from_millis(5);

    /// One read of `controls`, given as (first answer, second answer), on
    /// `page`. Returns the controls asked again and the time waited for them.
    /// Panics on a process lookup if `app` is None.
    async fn firefox_read(
        probed: &Mutex<VecDeque<u64>>,
        page: Option<u64>,
        controls: &[(Extents, Extents)],
        app: Option<&str>,
        budget_ms: u64,
    ) -> (Vec<usize>, Duration) {
        let firefox = super::FirefoxExtents::new(probed);
        let start = tokio::time::Instant::now();
        for (idx, (first, _)) in controls.iter().enumerate() {
            firefox.observe(idx, *first);
        }
        let process = async { Some(app.expect("looked up the process").to_owned()) };
        let deadline = start + Duration::from_millis(budget_ms);
        let again = firefox.requery(|_| page, process, deadline).await;
        for &idx in &again {
            firefox.observe(idx, controls[idx].1);
        }
        firefox.remember_page(deadline);
        (again, start.elapsed())
    }

    #[tokio::test(start_paused = true)]
    async fn firefox_page_waits_once_while_its_hidden_controls_change() {
        let probed = Mutex::default();
        let one_pixel = ((20, 30, 1, 1), (20, 30, 1, 1));
        assert_eq!(
            firefox_read(&probed, Some(1), &[HIDDEN, HIDDEN], Some("firefox"), 1000).await,
            (vec![0, 1], WAITED)
        );
        for controls in [[HIDDEN, one_pixel], [HIDDEN, HIDDEN], [one_pixel, HIDDEN]] {
            assert_eq!(
                firefox_read(&probed, Some(1), &controls, None, 1000).await,
                (Vec::new(), Duration::ZERO)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn firefox_alternating_pages_wait_once_each() {
        let probed = Mutex::default();
        for page in [1, 2] {
            assert_eq!(
                firefox_read(&probed, Some(page), &[HIDDEN], Some("firefox"), 1000).await,
                (vec![0], WAITED)
            );
        }
        for page in [1, 2] {
            assert_eq!(
                firefox_read(&probed, Some(page), &[HIDDEN], None, 1000).await,
                (Vec::new(), Duration::ZERO)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn firefox_probed_pages_are_bounded_and_drop_the_oldest() {
        let probed = Mutex::default();
        let max = super::FirefoxExtents::MAX_PROBED as u64;
        for page in 0..=max {
            firefox_read(&probed, Some(page), &[HIDDEN], Some("firefox"), 1000).await;
        }
        assert!(probed.lock().unwrap().iter().copied().eq(1..=max));
    }

    #[tokio::test(start_paused = true)]
    async fn firefox_page_is_named_by_its_first_unanswered_control() {
        let probed = Mutex::default();
        let firefox = super::FirefoxExtents::new(&probed);
        for idx in [2, 1] {
            firefox.observe(idx, UNANSWERED);
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let process = async { Some("firefox".to_owned()) };
        let page_of = |idx| {
            assert_eq!(idx, 1);
            None
        };
        assert_eq!(firefox.requery(page_of, process, deadline).await.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn firefox_answered_unknown_or_cut_short_page_is_not_remembered() {
        let probed = Mutex::default();
        let answers = [HIDDEN, (UNANSWERED, REAL_BOX)];
        for (page, controls) in [(Some(1), &answers[..]), (None, &[HIDDEN])] {
            for _ in 0..2 {
                let (_, waited) =
                    firefox_read(&probed, page, controls, Some("firefox"), 1000).await;
                assert_eq!(waited, WAITED);
            }
        }
        let firefox = super::FirefoxExtents::new(&probed);
        firefox.page.set(Some(1));
        firefox.observe(0, UNANSWERED);
        firefox.remember_page(tokio::time::Instant::now());
        assert!(probed.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn firefox_real_box_requeries_only_earlier_controls_without_a_wait() {
        let probed = Mutex::default();
        let controls = [HIDDEN, (REAL_BOX, REAL_BOX), HIDDEN];
        for _ in 0..2 {
            assert_eq!(
                firefox_read(&probed, Some(1), &controls, Some("firefox"), 1000).await,
                (vec![0], Duration::ZERO)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn firefox_warm_page_does_not_look_up_the_process() {
        let controls = [(REAL_BOX, REAL_BOX), HIDDEN];
        assert_eq!(
            firefox_read(&Mutex::default(), Some(1), &controls, None, 1000).await,
            (Vec::new(), Duration::ZERO)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn firefox_requery_skips_other_apps_and_short_budgets() {
        let probed = Mutex::default();
        for (app, budget_ms) in [("chromium", 1000), ("firefox", 4)] {
            assert_eq!(
                firefox_read(&probed, Some(1), &[HIDDEN], Some(app), budget_ms).await,
                (Vec::new(), Duration::ZERO)
            );
        }
        assert!(probed.lock().unwrap().is_empty());
    }

    #[test]
    fn duplicate_pid_prefers_populated_application_after_empty_registration() {
        let target_pid = 4242;
        let candidates = [
            (Some(9000), "other-process", true),
            (Some(target_pid), "empty-root", false),
            (Some(target_pid), "live-tree", true),
        ];
        let mut selection = ApplicationSelection::new(target_pid);
        for (pid, app, has_children) in candidates {
            if selection.matches_pid(pid) {
                selection.consider_matching(app, has_children);
            }
        }

        assert_eq!(selection.into_selected(), Ok(Some("live-tree")));
    }

    #[test]
    fn childless_exact_pid_application_remains_the_fallback() {
        let mut selection = ApplicationSelection::new(4242);
        selection.consider_matching("first-empty", false);
        selection.consider_matching("second-empty", false);

        assert_eq!(selection.into_selected(), Ok(Some("first-empty")));
    }

    #[test]
    fn multiple_populated_exact_pid_applications_are_ambiguous() {
        let mut selection = ApplicationSelection::new(4242);
        selection.consider_matching("first-live-tree", true);
        selection.consider_matching("second-live-tree", true);

        assert_eq!(selection.into_selected(), Err(2));
    }

    #[tokio::test(start_paused = true)]
    async fn one_absolute_deadline_spans_traversal_and_bounds() {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(100);

        before_snapshot_deadline(deadline, tokio::time::sleep(Duration::from_millis(60)))
            .await
            .expect("traversal should fit the shared budget");
        before_snapshot_deadline(deadline, tokio::time::sleep(Duration::from_millis(60)))
            .await
            .expect_err("bounds must receive only the traversal's remaining budget");

        assert_eq!(tokio::time::Instant::now(), deadline);
    }

    // Regression coverage for #42: a synchronous, un-timed blocking call
    // (the shape of `window_to_screen_offset`/`x11_window_origin`'s raw X11
    // round-trips) executed directly inside the bounds phase must not be
    // able to hold the walk hostage past the operation's deadline, even
    // though the blocking work itself cannot be cancelled once started.
    #[tokio::test]
    async fn bounded_blocking_returns_none_once_the_operation_deadline_passes() {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(20);
        let started = std::time::Instant::now();

        let result = OP_DEADLINE
            .scope(deadline, async {
                // Simulates a wedged X11 socket read: a plain blocking sleep
                // with no cooperative await points of its own, far longer
                // than the operation's deadline.
                bounded_blocking(|| {
                    std::thread::sleep(Duration::from_secs(2));
                    "would-be X11 reply"
                })
                .await
            })
            .await;

        assert_eq!(
            result, None,
            "bounded_blocking must give up once the deadline passes rather than \
             waiting for the blocking closure to finish"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the caller must not be held up by the still-running blocking thread; \
             took {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn bounded_blocking_returns_none_immediately_once_budget_is_exhausted() {
        // A deadline already in the past means `remaining_budget()` is zero,
        // so `bounded_blocking` must refuse to even spawn the closure —
        // exercising the fast-bail branch the per-node `call()` helper shares.
        let deadline = tokio::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(1)).await;

        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ran_in_closure = ran.clone();
        let result = OP_DEADLINE
            .scope(deadline, async {
                bounded_blocking(move || {
                    ran_in_closure.store(true, std::sync::atomic::Ordering::SeqCst);
                    42
                })
                .await
            })
            .await;

        assert_eq!(result, None);
        assert!(
            !ran.load(std::sync::atomic::Ordering::SeqCst),
            "an already-exhausted budget must skip the closure entirely"
        );
    }

    #[test]
    fn operable_nodes_are_addressable() {
        assert!(is_indexable_capabilities(
            "entry",
            false,
            true,
            false,
            false,
            false,
            true,
            Some(true)
        ));
        assert!(is_indexable_capabilities(
            "button",
            true,
            false,
            false,
            false,
            false,
            false,
            Some(true)
        ));
        assert!(is_indexable_capabilities(
            "slider",
            false,
            false,
            true,
            false,
            false,
            true,
            Some(true)
        ));
        assert!(is_indexable_capabilities(
            "list item",
            false,
            false,
            false,
            true,
            false,
            true,
            Some(true)
        ));
        assert!(!is_indexable_capabilities(
            "label",
            false,
            false,
            false,
            false,
            false,
            true,
            Some(true)
        ));
        assert!(is_indexable_capabilities(
            "button",
            true,
            false,
            false,
            false,
            false,
            true,
            Some(false)
        ));
        assert!(!is_indexable_capabilities(
            "button", true, false, false, false, false, true, None
        ));
        assert!(!is_indexable_capabilities(
            "label",
            true,
            false,
            false,
            false,
            false,
            true,
            Some(true)
        ));
    }

    #[test]
    fn hidden_controls_are_not_listed_and_offscreen_ones_are_marked() {
        // A Visible-but-not-Showing control (scrolled out of its viewport, a
        // hover-only eject button) stays listed, marked off-screen; a hidden
        // one (not Visible) is left out.
        assert_eq!(
            listing_state(
                "push button",
                &StateSet::new(State::Enabled | State::Visible)
            ),
            (true, true)
        );
        assert_eq!(
            listing_state("push button", &StateSet::new(State::Enabled)),
            (false, false)
        );
        assert_eq!(
            listing_state(
                "push button",
                &StateSet::new(State::Enabled | State::Visible | State::Showing)
            ),
            (true, false)
        );
        // ...but a GTK2 menu item is never `Showing`, and stays indexed while `Visible`.
        assert!(!counts_as_showing(
            "push button",
            &StateSet::new(State::Enabled | State::Visible)
        ));
        assert!(counts_as_showing(
            "menu item",
            &StateSet::new(State::Enabled | State::Visible)
        ));
        assert!(counts_as_showing(
            "check menu item",
            &StateSet::new(State::Visible)
        ));
        assert!(!counts_as_showing(
            "menu item",
            &StateSet::new(State::Enabled)
        ));
    }

    #[test]
    fn a_disabled_control_row_says_so() {
        let row = |enabled, actions: &[String]| {
            Node {
                index: Some(1),
                role: "button",
                enabled,
                actions,
                name: Some("Save"),
                ..Default::default()
            }
            .text(cua_driver_contract::Platform::Linux)
        };
        let click = vec!["click".to_owned()];
        assert!(row(Some(false), &click).ends_with("[enabled=false actions=[\"click\"]]"));
        assert!(row(Some(true), &click).ends_with("[actions=[\"click\"]]"));
        assert!(row(None, &[]).ends_with("[actions=[]]"));
    }

    #[test]
    fn checkbox_state_is_distinct_from_the_action_catalogue() {
        use cua_driver_contract::CheckedState;

        let row = |checked, expanded| {
            Node {
                index: Some(1),
                role: "check box",
                checked,
                expanded,
                name: Some("Save"),
                ..Default::default()
            }
            .text(cua_driver_contract::Platform::Linux)
        };
        assert!(row(Some(CheckedState::Checked), None).contains(" checked=true [actions="));
        assert!(row(Some(CheckedState::Unchecked), None).contains(" checked=false [actions="));
        assert!(row(Some(CheckedState::Mixed), None).contains(" checked=mixed [actions="));
        assert!(!row(None, None).contains("checked="));
        assert!(row(None, Some(true)).contains(" expanded=true [actions="));
        assert!(row(None, Some(false)).contains(" expanded=false [actions="));
        assert!(!row(None, None).contains("expanded="));
    }

    #[test]
    fn atspi_state_flags_reads_checked_expanded_and_selected_bits() {
        use crate::atspi_state::{resolve_control_states, ControlStates};
        use cua_driver_contract::CheckedState;

        let resolve = |role, set| resolve_control_states(role, Some(atspi_state_flags(&set)));
        assert_eq!(
            resolve(
                "check box",
                StateSet::new(State::Checkable | State::Checked)
            ),
            ControlStates {
                checked: Some(CheckedState::Checked),
                expanded: None,
                selected: None,
            }
        );
        assert_eq!(
            resolve("check box", StateSet::new(State::Checkable)),
            ControlStates {
                checked: Some(CheckedState::Unchecked),
                expanded: None,
                selected: None,
            }
        );
        assert_eq!(
            resolve(
                "check box",
                StateSet::new(State::Checkable | State::Indeterminate)
            ),
            ControlStates {
                checked: Some(CheckedState::Mixed),
                expanded: None,
                selected: None,
            }
        );
        assert_eq!(
            resolve(
                "check box",
                StateSet::new(State::Checkable | State::Selected)
            ),
            ControlStates {
                checked: Some(CheckedState::Unchecked),
                expanded: None,
                selected: Some(true),
            }
        );
        assert_eq!(
            resolve("push button", StateSet::new(State::Enabled)),
            ControlStates::default()
        );
        assert_eq!(
            resolve(
                "tree item",
                StateSet::new(State::Expandable | State::Expanded)
            ),
            ControlStates {
                checked: None,
                expanded: Some(true),
                selected: None,
            }
        );
        assert_eq!(
            resolve("tree item", StateSet::new(State::Expandable)),
            ControlStates {
                checked: None,
                expanded: Some(false),
                selected: None,
            }
        );
        assert_eq!(
            resolve("tree item", StateSet::new(State::Expanded)),
            ControlStates::default()
        );
    }

    /// A query walk counts the row `render` prints, index and notes
    /// included, so a query for any part of it spends the budget (#6270).
    #[test]
    fn a_query_walk_counts_the_rendered_row() {
        let click = vec!["click".to_owned()];
        let row = Node {
            index: Some(4),
            role: "menu",
            name: Some("File"),
            description: Some("Apply the changes"),
            enabled: Some(true),
            actions: &click,
            notes: &[RowNote::ClosedMenu { items: 7 }],
            ..Default::default()
        }
        .text(cua_driver_contract::Platform::Linux);
        assert_eq!(
            &*row,
            "- [4] menu \"File\" (description \"Apply the changes\") [actions=[\"click\"]] \
             (closed menu, 7 items; click it to open)"
        );
        for query in ["closed menu", "[4]", "menu \"file"] {
            let query = cua_driver_core::element_query::Query::parse(query);
            assert!(query.matches(&row));
        }
        assert_eq!(&*display_row("label", "Status"), "- label = \"Status\"");
    }

    /// The walk's parents, one node at a time, are `true_parents`'.
    #[test]
    fn the_walk_tracks_each_nodes_true_parent() {
        let mut chain = ParentChain::default();
        let nodes = [(0, 0), (1, 0), (2, 0), (1, 0), (0, 1), (1, 1)];
        let parents: Vec<_> = nodes
            .iter()
            .enumerate()
            .map(|(pos, (depth, frame))| chain.next(pos, *depth, *frame))
            .collect();
        assert_eq!(
            parents,
            vec![None, Some(0), Some(1), Some(0), None, Some(4)]
        );
    }

    /// Nested anonymous wrappers (Electron's divs) spend no `max_depth`, so
    /// a shallow read reaches the pane inside them (#6270).
    #[test]
    fn anonymous_wrappers_spend_no_max_depth() {
        assert_eq!(descend_into_children(Some(2), 1, false), (true, 2));
        assert_eq!(descend_into_children(Some(2), 2, false), (false, 3));
        assert_eq!(descend_into_children(Some(2), 2, true), (true, 2));
        assert_eq!(descend_into_children(None, 40, false), (true, 41));
        // window(0) > three wrappers > pane: the pane stays at logical depth 1.
        let mut logical = 0;
        for wrapper in [false, true, true, true] {
            let (descend, child) = descend_into_children(Some(1), logical, wrapper);
            assert!(descend);
            logical = child;
        }
        assert_eq!(logical, 1);
    }

    #[test]
    fn only_generic_containers_with_nothing_of_their_own_are_wrappers() {
        for role in ["panel", "section", "filler", "grouping", "scroll pane"] {
            assert!(
                is_anonymous_wrapper(role, "", "", None, false, false),
                "{role}"
            );
        }
        assert!(is_anonymous_wrapper(
            "section",
            " ",
            "",
            Some(""),
            false,
            false
        ));
        assert!(!is_anonymous_wrapper(
            "panel", "Sidebar", "", None, false, false
        ));
        assert!(!is_anonymous_wrapper(
            "panel", "", "tip", None, false, false
        ));
        assert!(!is_anonymous_wrapper(
            "panel",
            "",
            "",
            Some("3"),
            false,
            false
        ));
        assert!(!is_anonymous_wrapper("section", "", "", None, true, false));
        assert!(!is_anonymous_wrapper("section", "", "", None, false, true));
        assert!(!is_anonymous_wrapper("list", "", "", None, false, false));
        assert!(!is_anonymous_wrapper(
            "document web",
            "",
            "",
            None,
            false,
            false
        ));
    }

    #[test]
    fn enabled_component_backed_buttons_are_pixel_addressable() {
        for role in ["button", "push button", " Button "] {
            assert!(is_indexable_capabilities(
                role,
                false,
                false,
                false,
                false,
                false,
                true,
                Some(true)
            ));
        }
    }

    #[test]
    fn component_role_fallback_rejects_unverified_or_passive_nodes() {
        assert!(!is_indexable_capabilities(
            "button", false, false, false, false, false, true, None
        ));
        // A disabled component-only button is indexed so its `enabled: false`
        // can be read.
        assert!(is_indexable_capabilities(
            "button",
            false,
            false,
            false,
            false,
            false,
            true,
            Some(false)
        ));
        assert!(!is_indexable_capabilities(
            "button",
            false,
            false,
            false,
            false,
            false,
            false,
            Some(true)
        ));
        for role in ["label", "application", "panel", "frame", "window"] {
            assert!(!is_indexable_capabilities(
                role,
                false,
                false,
                false,
                false,
                false,
                true,
                Some(true)
            ));
        }
    }

    #[test]
    fn editable_state_component_text_inputs_are_indexed() {
        for role in ["entry", "password text", " Entry ", "Password Text"] {
            assert!(
                is_indexable_capabilities(role, false, false, false, false, true, true, Some(true)),
                "{role}"
            );
            // Disabled editable text inputs stay indexed so callers can read
            // `enabled: false`, matching component-only buttons.
            assert!(
                is_indexable_capabilities(
                    role,
                    false,
                    false,
                    false,
                    false,
                    true,
                    true,
                    Some(false)
                ),
                "{role} disabled"
            );
        }
    }

    #[test]
    fn editable_state_fallback_rejects_readonly_non_input_and_boundless_nodes() {
        for role in ["entry", "password text"] {
            // Read-only inputs without State::Editable, EditableText, or Action.
            assert!(
                !is_indexable_capabilities(
                    role,
                    false,
                    false,
                    false,
                    false,
                    false,
                    true,
                    Some(true)
                ),
                "{role} read-only"
            );
            // Without Component, EditableText, or Action, the node has no route.
            assert!(
                !is_indexable_capabilities(
                    role,
                    false,
                    false,
                    false,
                    false,
                    true,
                    false,
                    Some(true)
                ),
                "{role} without component"
            );
            // Unreadable state set.
            assert!(
                !is_indexable_capabilities(role, false, false, false, false, true, true, None),
                "{role} missing enabled"
            );
        }
        // Read-only text nodes without State::Editable or EditableText.
        assert!(!is_indexable_capabilities(
            "text",
            false,
            false,
            false,
            false,
            false,
            true,
            Some(true)
        ));
        // Passive nodes and rich-text containers stay outside the index even
        // when they carry Component and inherit State::Editable.
        for role in [
            "label",
            "static",
            "static text",
            "separator",
            "filler",
            "image",
            "icon",
            "paragraph",
            "section",
            "panel",
        ] {
            for has_editable_state in [false, true] {
                assert!(
                    !is_indexable_capabilities(
                        role,
                        false,
                        false,
                        false,
                        false,
                        has_editable_state,
                        true,
                        Some(true)
                    ),
                    "{role} editable_state={has_editable_state}"
                );
            }
        }
    }

    #[test]
    fn screen_extents_are_rebased_from_accessible_frame_to_x11_origin() {
        let frame = Some((600, 50, 800, 600));
        assert_eq!(
            screen_extent_rebase((604, 80, 792, 566), (0, 0, 792, 566), frame),
            Some((604, 80))
        );
        assert_eq!(
            screen_extent_rebase((604, 100, 792, 566), (604, 80, 792, 566), frame),
            None
        );
        assert_eq!(
            screen_extent_rebase((604, 80, 792, 566), (604, 80, 792, 566), frame),
            None
        );
    }

    #[test]
    fn sentinel_frame_extents_are_not_a_renderer_origin() {
        assert_eq!(
            screen_extent_rebase((155, 149, 800, 600), (-1, -1, -1, -1), None),
            None
        );
        assert_eq!(
            screen_extent_rebase((155, 149, 800, 600), (0, 0, 0, 0), None),
            None
        );
    }

    #[test]
    fn a_renderer_local_frame_at_the_corner_keeps_its_rebase() {
        let window = (5, 29, 640, 480);
        assert_eq!(
            screen_extent_rebase(window, (0, 0, 640, 480), Some((0, 0, 650, 514))),
            Some((5, 29))
        );
        assert_eq!(
            screen_extent_rebase((5, 56, 640, 480), (0, 0, 640, 480), Some((0, 27, 650, 514))),
            Some((5, 56))
        );
        assert_eq!(
            screen_extent_rebase(window, (0, 0, 640, 480), None),
            Some((5, 29))
        );
    }

    #[test]
    fn a_gtk_frame_matching_its_window_manager_frame_at_the_corner_is_not_rebased() {
        assert_eq!(
            screen_extent_rebase((5, 29, 640, 480), (0, 0, 650, 514), Some((0, 0, 650, 514))),
            None
        );
    }

    #[test]
    fn a_frame_of_another_window_is_not_rebased_onto_a_popup() {
        let popup = (171, 205, 155, 33);
        assert_eq!(
            screen_extent_rebase(popup, (0, 0, 1280, 27), Some(popup)),
            None
        );
        let popup = (1086, 513, 173, 287);
        assert_eq!(
            screen_extent_rebase(popup, (0, 0, 1280, 800), Some(popup)),
            None
        );
    }

    #[test]
    fn a_chromium_frame_in_dips_under_device_scale_2_is_not_rebased() {
        let window = (604, 80, 1584, 1132);
        assert_eq!(
            screen_extent_rebase(window, (0, 0, 792, 566), Some((600, 50, 1600, 1200))),
            None
        );
        assert_eq!(screen_extent_rebase(window, (0, 0, 792, 566), None), None);
    }

    #[test]
    fn renderer_window_offset_only_rebases_negative_frame_origins() {
        assert_eq!(
            rebase_renderer_window_offset((100, 50), Some((-8, -29))),
            (108, 79)
        );
        assert_eq!(
            rebase_renderer_window_offset((100, 50), Some((0, 29))),
            (100, 50)
        );
    }

    #[test]
    fn point_hit_combines_negative_renderer_origin_and_web_process_inset() {
        let offset = rebase_renderer_window_offset((100, 50), Some((-8, -29)));
        let document = combine_wayland_content_offsets(None, Some((0, 47)), true);
        let (x, y, w, h) = project_screen_extents((450, 270, 40, 20), offset, document).unwrap();
        assert_eq!((x, y, w, h), (558, 396, 40, 20));
        // Keep the application-wide index and prefer the button over its label.
        let frames = [(82, x, y, w, h, false), (83, x + 1, y + 1, 38, 18, true)];
        assert_eq!(select_click_target(&frames, 569, 404), Some(82));
        assert_eq!(select_click_target(&frames, 569, 375), None);
        assert_eq!(
            project_screen_extents((450, 270, 40, 20), offset, None),
            Some((558, 349, 40, 20))
        );
    }

    #[test]
    fn point_hit_projection_rejects_unrealized_extents_before_offsets() {
        // The -16390 rows fall below the -16384 sentinel floor only before
        // the offsets are applied, so they fail if the check moves after them.
        for raw in [
            (i32::MIN, 0, 40, 20),
            (0, i32::MIN, 40, 20),
            (-16390, 0, 40, 20),
            (0, -16390, 40, 20),
            (0, 0, 1, 1),
        ] {
            assert_eq!(project_screen_extents(raw, (108, 79), Some((0, 47))), None);
        }
    }

    #[test]
    fn scoped_bounds_keep_application_indices_and_original_target_nodes() {
        let nodes = [
            (0, true, "sibling button"),
            (1, false, "target without geometry"),
            (1, true, "target button"),
            (0, true, "sibling entry"),
            (1, true, "target entry"),
        ];
        let scoped: Vec<_> = scoped_component_nodes(&nodes, Some(1), |node| (node.0, node.1))
            .map(|(index, node)| (index, node.2))
            .collect();
        assert_eq!(scoped, [(2, "target button"), (4, "target entry")]);
        assert_eq!(nodes[scoped[0].0].2, "target button");
        let all: Vec<_> = scoped_component_nodes(&nodes, None, |node| (node.0, node.1))
            .map(|(index, _)| index)
            .collect();
        assert_eq!(all, [0, 2, 3, 4]);
        assert_eq!(
            scoped_component_nodes(&nodes, Some(2), |node| (node.0, node.1)).count(),
            0
        );
    }

    #[test]
    fn an_attested_shell_without_the_exact_frame_admits_no_pid_observation() {
        let observed = || Some((120, 120));
        assert_eq!(
            wayland_window_origin(Some((600, 0)), observed, || true),
            Some((600, 0))
        );
        assert_eq!(wayland_window_origin(None, observed, || true), None);
        // Without a Shell helper (Sway, KDE, GNOME without it) the
        // observation stays the last fallback.
        assert_eq!(
            wayland_window_origin(None, observed, || false),
            Some((120, 120))
        );
        assert_eq!(
            wayland_window_origin(Some((0, 0)), observed, || false),
            Some((0, 0))
        );
    }

    #[test]
    fn wayland_compositor_and_document_offsets_are_additive() {
        assert_eq!(
            combine_wayland_content_offsets(Some((0, 47)), Some((0, 0)), true),
            Some((0, 47))
        );
        assert_eq!(
            combine_wayland_content_offsets(Some((2, 20)), Some((0, 47)), true),
            Some((2, 67))
        );
        assert_eq!(
            combine_wayland_content_offsets(None, Some((0, 47)), true),
            Some((0, 47))
        );
        assert_eq!(combine_wayland_content_offsets(None, None, true), None);
    }

    #[test]
    fn hyprland_document_selection_requires_its_own_web_process_bus() {
        let mixed_bus_documents = [("application", 1, false), ("web-process", 3, true)];
        assert_eq!(
            select_web_document(mixed_bus_documents.into_iter(), true),
            Some("web-process")
        );
        // Sway retains its existing shallowest-document selection.
        assert_eq!(
            select_web_document(mixed_bus_documents.into_iter(), false),
            Some("application")
        );
        assert_eq!(
            select_web_document([("application", 1, false)].into_iter(), true),
            None
        );
    }

    #[test]
    fn hyprland_document_infers_csd_without_double_counting() {
        let target = (0x1234_5678_9abc, 42);
        let window = Some((target.0, target.1, 940, 700));
        for y in [0, 20, 47] {
            assert_eq!(
                hyprland_document_top_inset(target, window, (0, y, 940, 653)),
                Some(47)
            );
        }
        assert_eq!(
            combine_wayland_content_offsets(None, Some((0, 47)), false),
            None
        );
    }

    #[test]
    fn hyprland_document_rejects_invalid_or_partial_dimensions() {
        let target = (0x1234_5678_9abc, 42);
        let window = Some((target.0, target.1, 940, 700));
        for document in [
            (0, 0, 0, 653),
            (0, 0, 940, 0),
            (0, 0, -1, 653),
            (0, 0, 940, -1),
            (0, 0, 935, 653),
            (0, 0, 945, 653),
            (0, 0, 940, 700),
            (0, 0, 940, 701),
            (0, 0, 940, 500),
            (1, 0, 940, 653),
            (0, -1, 940, 653),
        ] {
            assert_eq!(hyprland_document_top_inset(target, window, document), None);
        }
    }

    #[test]
    fn hyprland_document_requires_full_address_and_pid() {
        let target = (0x1234_5678_9abc, 42);
        let document = (0, 0, 940, 653);
        for window in [
            None,
            Some((0x5678_9abc, 42, 940, 700)),
            Some((0x1234_5678_9abd, 42, 940, 700)),
            Some((target.0, 43, 940, 700)),
        ] {
            assert_eq!(hyprland_document_top_inset(target, window, document), None);
        }
        assert_eq!(
            hyprland_document_top_inset((0, 42), Some((0, 42, 940, 700)), document),
            None
        );
    }

    #[test]
    fn chromium_window_extents_do_not_double_count_document_origin() {
        assert_eq!(
            combine_wayland_content_offsets(Some((2, 20)), Some((22, 55)), false),
            Some((2, 20))
        );
        assert_eq!(
            combine_wayland_content_offsets(None, Some((22, 55)), false),
            None
        );
    }

    #[test]
    fn click_target_prefers_button_over_its_inner_label() {
        // The exact live GTK4 gnome-calculator case this fixes: button "7"
        // (idx 6, role 'button', 82,331 64x44) wraps a slightly smaller inner
        // label (idx 7, role 'label', 82,331 56x40). A click at the shared
        // center must actuate the BUTTON (idx 6) — area alone would pick the
        // smaller inert label (idx 7) → silent no-op "false success".
        let frames = vec![
            (6usize, 82, 331, 64, 44, false), // button "7"
            (7usize, 82, 331, 56, 40, true),  // inner label "7"
        ];
        assert_eq!(select_click_target(&frames, 114, 353), Some(6));
    }

    #[test]
    fn click_target_smallest_active_over_enclosing_panel() {
        let frames = vec![
            (0usize, 0, 0, 400, 600, false),   // panel
            (3usize, 80, 320, 64, 44, false),  // button "7"
            (5usize, 150, 320, 64, 44, false), // button "8"
        ];
        assert_eq!(select_click_target(&frames, 100, 340), Some(3));
        assert_eq!(select_click_target(&frames, 180, 340), Some(5));
    }

    #[test]
    fn click_target_falls_back_to_label_when_no_actuator_covers() {
        // A lone clickable label (no button covers the point) is still a valid
        // last-resort target — don't drop the click entirely.
        let frames = vec![(9usize, 10, 10, 30, 20, true)];
        assert_eq!(select_click_target(&frames, 20, 15), Some(9));
    }

    #[test]
    fn click_target_edges_exclusive_and_misses_return_none() {
        let frames = vec![(7usize, 10, 10, 20, 20, false)];
        assert_eq!(select_click_target(&frames, 10, 10), Some(7)); // top-left inclusive
        assert_eq!(select_click_target(&frames, 29, 29), Some(7)); // inside
        assert_eq!(select_click_target(&frames, 30, 20), None); // right edge exclusive
        assert_eq!(select_click_target(&frames, 20, 30), None); // bottom edge exclusive
        assert_eq!(select_click_target(&frames, 5, 5), None); // outside
        assert_eq!(select_click_target(&[], 0, 0), None); // no frames
    }

    #[test]
    fn frame_extents_maps_left_and_top_not_right_or_bottom() {
        // _GTK_FRAME_EXTENTS = [left, right, top, bottom]; we need (left, top).
        assert_eq!(parse_gtk_frame_extents(&[61, 61, 55, 67]), Some((61, 55)));
        // Asymmetric values prove we don't accidentally read right([1])/bottom([3]).
        assert_eq!(parse_gtk_frame_extents(&[10, 20, 30, 40]), Some((10, 30)));
        // Maximized GTK4 window: zero inset, but property present.
        assert_eq!(parse_gtk_frame_extents(&[0, 0, 0, 0]), Some((0, 0)));
    }

    #[test]
    fn frame_extents_absent_or_short_is_none() {
        assert_eq!(parse_gtk_frame_extents(&[]), None);
        assert_eq!(parse_gtk_frame_extents(&[61, 61]), None);
        assert_eq!(parse_gtk_frame_extents(&[61, 61, 55]), None);
    }

    #[test]
    fn plain_activation_names_are_recognised() {
        for name in [
            "click",
            "activate",
            "press",
            "Toggle",
            "do default",
            "do-default",
        ] {
            assert!(is_activation_action(name), "{name} should activate");
        }
    }

    #[test]
    fn gtk4_namespaced_editing_actions_are_not_activations() {
        // Live capture from gnome-text-editor's GTK4 text view. `do_action(0)`
        // here deletes a line of the user's document.
        for name in [
            "buffer.delete-line",
            "buffer.select-line",
            "clipboard.copy",
            "clipboard.cut",
            "selection.delete",
            "text.clear",
            "menu.popup",
        ] {
            assert!(!is_activation_action(name), "{name} must not activate");
        }
    }

    #[test]
    fn a_qt_split_button_does_not_activate_its_popup_or_take_focus() {
        let actions = ["ShowMenu".into(), "SetFocus".into()];
        assert_eq!(activation_index("button menu", &actions), None);
        assert_eq!(activation_index("menu item", &["Press".into()]), Some(0));
    }

    #[test]
    fn a_text_view_action_list_has_no_activation_index() {
        let text_view: Vec<String> = [
            "buffer.delete-line",
            "buffer.select-line",
            "misc.insert-emoji",
            "clipboard.copy",
            "selection.select-all",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        assert_eq!(activation_index("text", &text_view), None);
    }

    #[test]
    fn chromium_action_names_stay_activatable() {
        // Live capture from Chromium on GNOME Wayland. These elements were
        // actuable before this change and must remain so; only
        // `showContextMenu` is not an activation.
        assert!(is_activation_action("activate")); // entry
        assert!(is_activation_action("press")); // button
        assert!(is_activation_action("clickAncestor")); // static in web content
        assert!(!is_activation_action("showContextMenu"));
        let entry = vec!["activate".to_owned(), "showContextMenu".to_owned()];
        let statisch = vec!["clickAncestor".to_owned(), "showContextMenu".to_owned()];
        assert_eq!(activation_index("entry", &entry), Some(0));
        assert_eq!(activation_index("static", &statisch), Some(0));
    }

    #[test]
    fn only_a_matched_popup_option_can_invoke_chromiums_select_action() {
        let actions = ["showContextMenu".to_owned(), "select".to_owned()];
        assert_eq!(
            super::option_activation_index("menu item", &actions),
            Some(1)
        );
        assert_eq!(super::option_activation_index("text", &actions), None);
        assert_eq!(
            super::option_activation_index("menu item", &["text.select".into()]),
            None
        );
        assert_eq!(activation_index("menu item", &actions), None);
    }

    #[test]
    fn chromium_checkable_verbs_are_role_gated() {
        let check = vec!["check".to_owned(), "showContextMenu".to_owned()];
        let uncheck = vec!["uncheck".to_owned(), "showContextMenu".to_owned()];

        assert_eq!(activation_index("check box", &check), Some(0));
        assert_eq!(activation_index("checkbox", &uncheck), Some(0));
        assert_eq!(activation_index("toggle button", &check), Some(0));
        assert_eq!(activation_index("toggle button", &uncheck), Some(0));
        // Chromium exposes only `check` on an unchecked radio button.
        assert_eq!(activation_index("radio button", &check), Some(0));
        assert_eq!(activation_index("radio button", &uncheck), Some(0));
        assert_eq!(activation_index("menu item", &check), None);
        assert_eq!(activation_index("push button", &check), None);
        assert_eq!(activation_index("text", &check), None);
        assert_eq!(activation_index("entry", &uncheck), None);
        assert!(!is_activation_action("check"));
        assert!(!is_activation_action("uncheck"));
    }

    #[test]
    fn a_button_activates_on_its_click_action() {
        let button = vec!["click".to_owned()];
        assert_eq!(activation_index("button", &button), Some(0));
        // Position is not meaning: the activation may sit anywhere.
        let mixed = vec!["clipboard.copy".to_owned(), "activate".to_owned()];
        assert_eq!(activation_index("button", &mixed), Some(1));
        // Failed action-name lookups are retained as empty placeholders so
        // the selected vector position is still the original AT-SPI index.
        let sparse = vec![
            String::new(),
            "buffer.delete-line".to_owned(),
            "activate".to_owned(),
        ];
        assert_eq!(activation_index("button", &sparse), Some(2));
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_walk_that_gives_up_on_the_wake_leaves_it_in_flight() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENT: AtomicUsize = AtomicUsize::new(0);
        let slow_wake = || async {
            SENT.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(300)).await;
        };
        let walk = move |budget: Duration| {
            OP_DEADLINE.scope(tokio::time::Instant::now() + budget, async move {
                let mut woken = wake_once(u32::MAX, ":1.1", slow_wake);
                let in_time = within_half_budget(woken.wait_for(|done| *done))
                    .await
                    .is_some();
                in_time
            })
        };
        assert!(
            !walk(Duration::from_millis(200)).await,
            "the first walk outlasted its half budget"
        );
        assert!(
            walk(Duration::from_secs(2)).await,
            "the next walk did not see the in-flight wake finish"
        );
        assert_eq!(SENT.load(Ordering::SeqCst), 1, "the wake was sent again");
    }

    #[tokio::test(start_paused = true)]
    async fn a_walk_waiting_on_another_walks_settle_keeps_half_its_budget() {
        let root = RawObjectRef {
            name: ":1.9".to_owned(),
            path: "/frame/1".to_owned(),
        };
        let pid = u32::MAX - 4;
        let owner = once_per(pid, &root);
        let settling = owner.done.get_or_try_init(|| async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok::<(), ()>(())
        });
        let joiner = once_per(pid, &root);
        let waiter = OP_DEADLINE.scope(
            tokio::time::Instant::now() + Duration::from_millis(400),
            async {
                let joined =
                    within_half_budget(joiner.done.get_or_try_init(|| async { Ok::<(), ()>(()) }))
                        .await;
                (joined.is_none(), remaining_budget())
            },
        );
        tokio::select! {
            biased;
            _ = settling => panic!("the owner's settle finished before the waiter gave up"),
            (gave_up, left) = waiter => {
                assert!(gave_up, "the waiter ran its own settle instead of joining the owner's");
                assert_eq!(left, Duration::from_millis(200));
            }
        }
    }

    #[tokio::test]
    async fn each_window_of_a_pid_settles_once() {
        let window = |path: &str| RawObjectRef {
            name: ":1.7".to_owned(),
            path: path.to_owned(),
        };
        let pid = u32::MAX - 2;
        once_per(pid, &window("/frame/1"))
            .done
            .get_or_init(|| async {})
            .await;
        assert!(once_per(pid, &window("/frame/1")).done.initialized());
        assert!(
            !once_per(pid, &window("/frame/2")).done.initialized(),
            "a second window of a woken pid must still get its own settle"
        );
    }

    #[tokio::test]
    async fn a_settle_cut_short_is_retried_by_the_next_walk() {
        let root = RawObjectRef {
            name: ":1.8".to_owned(),
            path: "/frame/1".to_owned(),
        };
        let pid = u32::MAX - 3;
        let _ = once_per(pid, &root)
            .done
            .get_or_try_init(|| async { Err::<(), ()>(()) })
            .await;
        assert!(!once_per(pid, &root).done.initialized());
        let _ = once_per(pid, &root)
            .done
            .get_or_try_init(|| async { Ok::<(), ()>(()) })
            .await;
        assert!(once_per(pid, &root).done.initialized());
    }

    #[tokio::test(start_paused = true)]
    async fn a_page_gets_the_full_settle_across_walks_and_is_then_final() {
        use tokio::time::Instant;
        let started = Instant::now();
        // A default 1 s walk waits just under half its budget and stays
        // pending, even when its last probe is within one poll of the settle.
        let cut_short = started + Duration::from_millis(490);
        assert!(matches!(
            poll_web_document(started, cut_short, || async { Some(false) }).await,
            Err(SettlePending::Chromium)
        ));
        tokio::time::sleep_until(started + CHROMIUM_TREE_SETTLE).await;
        let second = Instant::now();
        let until = second + Duration::from_millis(450);
        assert!(poll_web_document(started, until, || async { Some(false) })
            .await
            .is_ok());
        assert_eq!(
            second.elapsed(),
            Duration::ZERO,
            "the next walk waited again"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_page_published_late_in_the_settle_is_still_waited_for() {
        let started = tokio::time::Instant::now();
        let published = Duration::from_millis(425);
        let until = started + CHROMIUM_TREE_SETTLE;
        assert!(poll_web_document(started, until, || async {
            Some(started.elapsed() >= published)
        })
        .await
        .is_ok());
        assert!(
            started.elapsed() >= published,
            "the walk started before the page"
        );
    }

    #[test]
    fn focus_log_tracks_latest_focused_object_per_bus_and_clears_on_blur() {
        let bus = ":9.test-focus-log";
        note_focus_event(bus, "/a", true);
        assert_eq!(logged_focus(bus).as_deref(), Some("/a"));
        note_focus_event(bus, "/b", true);
        assert_eq!(logged_focus(bus).as_deref(), Some("/b"));
        // A blur for a stale object must not erase the newer focus.
        note_focus_event(bus, "/a", false);
        assert_eq!(logged_focus(bus).as_deref(), Some("/b"));
        note_focus_event(bus, "/b", false);
        assert_eq!(logged_focus(bus), None);
    }

    #[test]
    fn per_call_timeout_clamps_to_operation_deadline() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            // No deadline in scope: the historical per-call timeout applies.
            assert_eq!(remaining_budget(), CALL_TIMEOUT);
            assert!(!deadline_passed());
            let deadline = tokio::time::Instant::now() + Duration::from_millis(200);
            OP_DEADLINE
                .scope(deadline, async {
                    assert!(remaining_budget() <= Duration::from_millis(200));
                    // A call that would outlive the remaining budget is cut at
                    // the deadline, not at CALL_TIMEOUT.
                    let started = std::time::Instant::now();
                    let got = call(tokio::time::sleep(Duration::from_secs(10))).await;
                    assert!(got.is_none());
                    assert!(started.elapsed() < Duration::from_secs(2));
                    assert!(deadline_passed());
                    // Once the deadline has passed, calls short-circuit.
                    let started = std::time::Instant::now();
                    assert!(call(tokio::time::sleep(Duration::from_secs(10)))
                        .await
                        .is_none());
                    assert!(started.elapsed() < Duration::from_millis(50));
                })
                .await;
        });
    }

    #[test]
    fn bounded_for_returns_partial_via_on_timeout_when_work_ignores_deadline() {
        let started = std::time::Instant::now();
        let result: Result<&'static str> = bounded_for(
            Duration::from_millis(100),
            async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok("finished")
            },
            || Ok("partial"),
        );
        assert_eq!(result.unwrap(), "partial");
        // deadline + 500 ms backstop, well under the old 25 s.
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}

#[cfg(test)]
mod at_point_rules_tests {
    use super::*;

    fn acts(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn container_activation_never_bubbles() {
        // Nautilus: canvas item (no Action) under `layered pane "Icon View"`
        // [activate, menu]: the container is an ancestor -> not fired.
        assert_eq!(
            at_point_activation_index("layered pane", &acts(&["activate", "menu"]), false),
            None
        );
        for role in [
            "list",
            "table",
            "tree",
            "tree table",
            "icon view",
            "panel",
            "list box",
        ] {
            assert_eq!(
                at_point_activation_index(role, &acts(&["activate"]), false),
                None
            );
            // A click on the container's own empty area must not open its
            // current selection either.
            assert_eq!(
                at_point_activation_index(role, &acts(&["activate"]), true),
                None
            );
        }
        // A canvas is a surface: as an ancestor its activate is the
        // container's; as the deepest hit it is the widget itself.
        assert_eq!(
            at_point_activation_index("canvas", &acts(&["activate"]), false),
            None
        );
        assert_eq!(
            at_point_activation_index("canvas", &acts(&["activate"]), true),
            Some(0)
        );
    }

    #[test]
    fn top_level_frame_default_action_is_never_a_pixel_click() {
        // Chrome 151 on X11: the hit test over page content resolves only to
        // `frame "… - Google Chrome"` [doDefault]. Firing it changes nothing,
        // so it must not be reported as the click, as ancestor or deepest hit.
        for role in ["frame", "window", "application", "desktop frame"] {
            for deepest in [false, true] {
                assert_eq!(
                    at_point_activation_index(role, &acts(&["doDefault"]), deepest),
                    None,
                    "{role} deepest={deepest}"
                );
            }
        }
        // The page content itself remains actionable once exposed.
        assert_eq!(
            at_point_activation_index("push button", &acts(&["doDefault"]), true),
            Some(0)
        );
        // Its document is not: `doDefault` there dispatches no DOM click.
        for deepest in [false, true] {
            assert_eq!(
                at_point_activation_index("document web", &acts(&["doDefault"]), deepest),
                None
            );
        }
    }

    #[test]
    fn real_actuators_still_fire_from_any_depth() {
        assert_eq!(
            at_point_activation_index("push button", &acts(&["click"]), false),
            Some(0)
        );
        assert_eq!(
            at_point_activation_index("menu item", &acts(&["click"]), true),
            Some(0)
        );
        assert_eq!(
            at_point_activation_index("check box", &acts(&["check"]), true),
            Some(0)
        );
        // Non-activation verbs never fire, container or not.
        assert_eq!(
            at_point_activation_index("push button", &acts(&["buffer.delete-line"]), true),
            None
        );
    }
}

#[cfg(test)]
mod window_scope_tests {
    use super::{
        accessibility_window_id, gnome_window_scope_proven, lone_top_level_renders,
        project_screen_extents, scoped_component_nodes, select_click_target, window_bound_element,
        ELEMENT_OUTSIDE_WINDOW, WINDOW_SCOPE_UNPROVEN,
    };

    /// `(frame_ordinal, has_component, window-local extents)`.
    type Node = (usize, bool, (i32, i32, i32, i32));

    // One PID owns Shell windows 1 (sibling A, AT-SPI frame 0) and 2
    // (requested B, frame 1). Both frames have a button at window-local
    // (10,10); B sits at compositor origin (600,0).
    const PID: u32 = 6079;
    const SIBLING_A: u64 = 1;
    const REQUESTED_B: u64 = 2;
    const NODES: [Node; 2] = [(0, true, (10, 10, 20, 20)), (1, true, (10, 10, 40, 40))];
    const B_ORIGIN: (i32, i32) = (600, 0);

    fn project(
        nodes: &[Node],
        scoped_frame: Option<usize>,
    ) -> Vec<(usize, i32, i32, u32, u32, bool)> {
        scoped_component_nodes(nodes, scoped_frame, |node| (node.0, node.1))
            .filter_map(|(idx, node)| {
                project_screen_extents(node.2, B_ORIGIN, None)
                    .map(|(x, y, w, h)| (idx, x, y, w, h, false))
            })
            .collect()
    }

    /// `perform_action_at_screen_point` on window B in a GNOME session: the
    /// scope gate, then the projection of admitted nodes with B's origin,
    /// then the hit-test.
    fn click_b(
        nodes: &[Node],
        scoped_frame: Option<usize>,
        pid_shell_windows: Option<Vec<u64>>,
        x: i32,
        y: i32,
    ) -> Result<Option<usize>, &'static str> {
        if !gnome_window_scope_proven(
            REQUESTED_B,
            scoped_frame,
            false,
            || true,
            || pid_shell_windows,
        ) {
            return Err(WINDOW_SCOPE_UNPROVEN);
        }
        Ok(select_click_target(&project(nodes, scoped_frame), x, y))
    }

    #[test]
    fn unresolved_frame_with_a_same_pid_sibling_refuses() {
        for shell_windows in [
            Some(vec![SIBLING_A, REQUESTED_B]),
            Some(vec![REQUESTED_B, SIBLING_A]),
            Some(vec![REQUESTED_B, REQUESTED_B]),
            Some(vec![SIBLING_A]),
            Some(vec![]),
            None,
        ] {
            assert_eq!(
                click_b(&NODES, None, shell_windows.clone(), 615, 15),
                Err(WINDOW_SCOPE_UNPROVEN),
                "{shell_windows:?}"
            );
        }
    }

    #[test]
    fn proven_scope_selects_the_requested_window() {
        assert_eq!(
            click_b(&NODES, Some(1), Some(vec![SIBLING_A, REQUESTED_B]), 615, 15),
            Ok(Some(1))
        );
    }

    #[test]
    fn a_single_shell_window_keeps_the_unscoped_walk() {
        // One Shell window whose app publishes a second top-level (a popover)
        // that frame correlation cannot place.
        let nodes = [(0, true, (10, 10, 40, 40)), (1, true, (200, 200, 30, 30))];
        let single = Some(vec![REQUESTED_B]);
        assert_eq!(click_b(&nodes, None, single.clone(), 615, 15), Ok(Some(0)));
        assert_eq!(click_b(&nodes, None, single, 815, 215), Ok(Some(1)));
    }

    #[test]
    fn element_bounds_apply_the_same_rule() {
        let siblings = || {
            gnome_window_scope_proven(
                REQUESTED_B,
                None,
                false,
                || true,
                || Some(vec![SIBLING_A, REQUESTED_B]),
            )
        };
        for frame in [0, 1] {
            assert_eq!(
                window_bound_element(frame, None, siblings)
                    .unwrap_err()
                    .to_string(),
                WINDOW_SCOPE_UNPROVEN
            );
        }

        let correlated = || {
            gnome_window_scope_proven(
                REQUESTED_B,
                Some(1),
                false,
                || panic!("a correlated frame needs no session check"),
                || panic!("a correlated frame needs no Shell window list"),
            )
        };
        assert!(window_bound_element(1, Some(1), correlated).is_ok());
        assert_eq!(
            window_bound_element(0, Some(1), correlated)
                .unwrap_err()
                .to_string(),
            ELEMENT_OUTSIDE_WINDOW
        );

        let single = || {
            gnome_window_scope_proven(
                REQUESTED_B,
                None,
                false,
                || true,
                || Some(vec![REQUESTED_B]),
            )
        };
        assert!(window_bound_element(0, None, single).is_ok());

        // No window context keeps application-wide bounds.
        assert!(gnome_window_scope_proven(
            0,
            None,
            false,
            || panic!("no window, no session check"),
            || panic!("no window, no Shell query")
        ));
    }

    #[test]
    fn the_rule_follows_the_attested_shell_not_the_desktop_name() {
        // An attested Shell applies the rule whatever the session reports.
        let siblings = Some(vec![SIBLING_A, REQUESTED_B]);
        assert!(!gnome_window_scope_proven(
            REQUESTED_B,
            None,
            false,
            || false,
            || siblings
        ));
        // GNOME without an attested Shell refuses; compositors without a
        // GNOME Shell keep their own route.
        assert!(!gnome_window_scope_proven(
            REQUESTED_B,
            None,
            false,
            || true,
            || None
        ));
        assert!(gnome_window_scope_proven(
            REQUESTED_B,
            None,
            false,
            || false,
            || None
        ));
    }

    // AT-SPI exports one top-level (frame 0) for the PID. Window B's tree is
    // not exported, so when the Shell also lists sibling A, that top-level is
    // A's; its button at window-local (10,10) sits under B's click (615,15).
    const LONE_TOP_LEVEL: [Node; 1] = [(0, true, (10, 10, 20, 20))];

    /// `resolve_window_frame` for `xid` on a Wayland session outside
    /// Hyprland. Geometry correlation adds nothing: a Shell stable sequence
    /// names no X11 window.
    fn resolve(
        xid: u64,
        top_levels: usize,
        gnome_session: bool,
        pid_shell_windows: Option<Vec<u64>>,
    ) -> Option<usize> {
        (top_levels == 1
            && lone_top_level_renders(PID, xid, || gnome_session, || pid_shell_windows))
        .then_some(0)
    }

    /// The bounds check for an element of `frame` in B on GNOME.
    fn bounds_b(
        frame: usize,
        scoped_frame: Option<usize>,
        pid_shell_windows: Option<Vec<u64>>,
    ) -> Result<(), String> {
        window_bound_element(frame, scoped_frame, || {
            gnome_window_scope_proven(
                REQUESTED_B,
                scoped_frame,
                false,
                || true,
                || pid_shell_windows,
            )
        })
        .map_err(|error| error.to_string())
    }

    #[test]
    fn a_lone_top_level_proves_nothing_while_the_shell_lists_another_window() {
        for shell_windows in [
            vec![SIBLING_A, REQUESTED_B],
            vec![REQUESTED_B, SIBLING_A],
            vec![REQUESTED_B, REQUESTED_B],
            vec![SIBLING_A],
            vec![],
        ] {
            let scope = resolve(REQUESTED_B, 1, true, Some(shell_windows.clone()));
            assert_eq!(scope, None, "{shell_windows:?}");
            assert_eq!(
                click_b(&LONE_TOP_LEVEL, scope, Some(shell_windows.clone()), 615, 15),
                Err(WINDOW_SCOPE_UNPROVEN),
                "{shell_windows:?}"
            );
            assert_eq!(
                bounds_b(0, scope, Some(shell_windows.clone())),
                Err(WINDOW_SCOPE_UNPROVEN.to_owned()),
                "{shell_windows:?}"
            );
            // The attested Shell decides even when the session check says
            // the compositor is not GNOME.
            assert_eq!(
                resolve(REQUESTED_B, 1, false, Some(shell_windows.clone())),
                None,
                "{shell_windows:?}"
            );
        }
        // The AT-SPI handle for frame 0 is no proof while a Shell answers.
        let handle = accessibility_window_id(PID, 0);
        assert_eq!(resolve(handle, 1, true, Some(vec![SIBLING_A])), None);
    }

    #[test]
    fn a_lone_top_level_resolves_when_the_shell_lists_only_the_requested_window() {
        let only_b = Some(vec![REQUESTED_B]);
        let scope = resolve(REQUESTED_B, 1, true, only_b.clone());
        assert_eq!(scope, Some(0));
        assert_eq!(
            click_b(&LONE_TOP_LEVEL, scope, only_b.clone(), 615, 15),
            Ok(Some(0))
        );
        assert_eq!(bounds_b(0, scope, only_b), Ok(()));
    }

    #[test]
    fn without_an_attested_shell_gnome_trusts_only_the_accessibility_handle() {
        // A Shell sequence ID while no attested Shell answers proves nothing.
        let scope = resolve(REQUESTED_B, 1, true, None);
        assert_eq!(scope, None);
        assert_eq!(
            click_b(&LONE_TOP_LEVEL, scope, None, 615, 15),
            Err(WINDOW_SCOPE_UNPROVEN)
        );
        assert_eq!(
            bounds_b(0, scope, None),
            Err(WINDOW_SCOPE_UNPROVEN.to_owned())
        );
        // The AT-SPI window list's own handle for the PID's first top-level
        // names it, so a single-window app keeps working without the helper.
        assert_eq!(
            resolve(accessibility_window_id(PID, 0), 1, true, None),
            Some(0)
        );
        assert_eq!(
            resolve(accessibility_window_id(PID, 1), 1, true, None),
            None
        );
        assert_eq!(
            resolve(accessibility_window_id(PID + 1, 0), 1, true, None),
            None
        );
    }

    #[test]
    fn other_sessions_keep_the_lone_top_level_route() {
        // Sway and KDE have no GNOME session and no Shell helper.
        assert_eq!(resolve(REQUESTED_B, 1, false, None), Some(0));
    }

    #[test]
    fn accessibility_handles_match_the_window_list() {
        assert_eq!(accessibility_window_id(6079, 0), 6079 << 16);
        assert_eq!(accessibility_window_id(6079, 3), (6079 << 16) | 3);
        assert_eq!(accessibility_window_id(0, 0), 1);
    }
}

#[cfg(test)]
mod token_scope_tests {
    use super::{
        gnome_window_scope_proven, is_window_membership_unproven, lone_top_level_renders,
        menu_scope_proven, snapshot_binds_window, window_element_membership,
        ELEMENT_OUTSIDE_WINDOW, WINDOW_SCOPE_UNPROVEN,
    };

    // One PID owns Shell windows A and B; `get_window_state` reads B.
    const PID: u32 = 6079;
    const SIBLING_A: u64 = 1;
    const REQUESTED_B: u64 = 2;

    /// The binding decision `get_window_state` makes for B on GNOME with an
    /// attested Shell: the walk's frame resolution, then the token rule.
    fn binds_b(shell_windows: &[u64], top_levels: usize) -> bool {
        let shell = || Some(shell_windows.to_vec());
        let window_scoped =
            top_levels == 1 && lone_top_level_renders(PID, REQUESTED_B, || true, shell);
        snapshot_binds_window(false, window_scoped, true, || {
            gnome_window_scope_proven(REQUESTED_B, None, false, || true, shell)
        })
    }

    #[test]
    fn a_menu_walk_without_a_frame_follows_the_window_scope_rule() {
        let proven = |gnome: bool, shell: Option<Vec<u64>>| {
            gnome_window_scope_proven(REQUESTED_B, None, false, || gnome, || shell)
        };
        let lone = proven(true, Some(vec![REQUESTED_B]));
        assert!(menu_scope_proven(false, None, lone));
        assert!(menu_scope_proven(false, None, proven(false, None)));
        let sibling = proven(true, Some(vec![SIBLING_A, REQUESTED_B]));
        assert!(!menu_scope_proven(false, None, sibling));
        assert!(!menu_scope_proven(false, None, proven(true, None)));
        // A KWin or registration id needs its own frame whatever the session.
        assert!(!menu_scope_proven(true, None, true));
        assert!(menu_scope_proven(true, Some(1), true));
    }

    #[test]
    fn an_unproven_gnome_snapshot_binds_no_tokens() {
        for (shell_windows, top_levels) in [
            (&[SIBLING_A, REQUESTED_B][..], 1),
            (&[REQUESTED_B, SIBLING_A][..], 1),
            (&[SIBLING_A, REQUESTED_B][..], 2),
            (&[SIBLING_A][..], 1),
            (&[][..], 1),
        ] {
            assert!(
                !binds_b(shell_windows, top_levels),
                "{shell_windows:?} with {top_levels} top-level(s)"
            );
        }
    }

    #[test]
    fn a_single_window_snapshot_binds() {
        assert!(binds_b(&[REQUESTED_B], 1));
        // A popover top-level beside the window: the Shell still vouches.
        assert!(binds_b(&[REQUESTED_B], 2));
    }

    #[test]
    fn x11_hyprland_and_other_compositors_bind_as_before() {
        for window_scoped in [false, true] {
            for trusted in [false, true] {
                // X11 and compositors without a GNOME Shell: the uncorrelated
                // walk rule holds, so the previous `true` stands.
                assert!(snapshot_binds_window(false, window_scoped, trusted, || {
                    gnome_window_scope_proven(REQUESTED_B, None, false, || false, || None)
                }));
                // Hyprland and niri keep their correlated-top-level rule.
                assert_eq!(
                    snapshot_binds_window(true, window_scoped, trusted, || {
                        panic!("exact-id compositors ask no Shell")
                    }),
                    window_scoped
                );
            }
        }
    }

    #[test]
    fn action_time_membership_uses_the_bounds_rule() {
        let proven = |scoped: Option<usize>, shell: Vec<u64>| {
            move || gnome_window_scope_proven(REQUESTED_B, scoped, false, || true, || Some(shell))
        };
        let gone = window_element_membership(None, Some(0), || true).unwrap_err();
        assert!(is_window_membership_unproven(&gone));
        let sibling =
            window_element_membership(Some(0), None, proven(None, vec![SIBLING_A, REQUESTED_B]))
                .unwrap_err();
        assert!(is_window_membership_unproven(&sibling));
        assert_eq!(sibling.to_string(), WINDOW_SCOPE_UNPROVEN);
        let outside = window_element_membership(
            Some(0),
            Some(1),
            proven(Some(1), vec![SIBLING_A, REQUESTED_B]),
        )
        .unwrap_err();
        assert!(is_window_membership_unproven(&outside));
        assert_eq!(outside.to_string(), ELEMENT_OUTSIDE_WINDOW);
        assert!(window_element_membership(
            Some(1),
            Some(1),
            proven(Some(1), vec![SIBLING_A, REQUESTED_B])
        )
        .is_ok());
        assert!(window_element_membership(Some(0), None, proven(None, vec![REQUESTED_B])).is_ok());
    }
}

#[cfg(test)]
mod pick_editable_tests {
    use super::{pick_editable_index, EditableFlags};

    const ENTRY: EditableFlags = EditableFlags {
        editable: true,
        focused: false,
        in_web_doc: false,
    };
    const PAGE_FIELD: EditableFlags = EditableFlags {
        in_web_doc: true,
        ..ENTRY
    };
    const LABEL: EditableFlags = EditableFlags {
        editable: false,
        ..ENTRY
    };

    fn pick(nodes: &[EditableFlags], complete: bool) -> Option<usize> {
        pick_editable_index(nodes.iter().copied(), complete)
    }

    #[test]
    fn a_reached_focused_editable_wins_on_any_walk() {
        let focused = EditableFlags {
            focused: true,
            ..PAGE_FIELD
        };
        let tree = [ENTRY, PAGE_FIELD, LABEL, focused];
        assert_eq!(pick(&tree, true), Some(3));
        assert_eq!(pick(&tree, false), Some(3));
    }

    #[test]
    fn a_partial_walk_writes_nowhere_but_the_focused_editable() {
        // The focused field may sit past where the walk stopped, so neither an
        // earlier page field nor an earlier entry is a safe target.
        assert_eq!(pick(&[ENTRY, LABEL, PAGE_FIELD], false), None);
        assert_eq!(pick(&[PAGE_FIELD], false), None);
        assert_eq!(pick(&[ENTRY], false), None);
    }

    #[test]
    fn a_complete_walk_without_focus_prefers_page_content_then_the_only_editable() {
        assert_eq!(pick(&[ENTRY, LABEL, PAGE_FIELD], true), Some(2));
        assert_eq!(pick(&[LABEL, ENTRY, LABEL], true), Some(1));
        assert_eq!(pick(&[LABEL], true), None);
    }

    #[test]
    fn several_editables_with_no_focus_and_no_page_content_pick_nothing() {
        // Geany: the toolbar search entry sorts above the document, and tree
        // order is not a reason to write into it.
        assert_eq!(pick(&[LABEL, ENTRY, ENTRY], true), None);
        assert_eq!(pick(&[ENTRY, ENTRY], true), None);
    }

    #[test]
    fn focus_on_a_non_editable_node_is_not_a_target() {
        let focused_label = EditableFlags {
            focused: true,
            ..LABEL
        };
        assert_eq!(pick(&[focused_label, PAGE_FIELD], false), None);
        assert_eq!(pick(&[focused_label, PAGE_FIELD], true), Some(1));
    }
}

#[cfg(test)]
mod editable_insert_length_tests {
    use super::{
        before_write_reserve, deadline_passed, editable_insert_length, walk_before_write,
        EDITABLE_WRITE_RESERVE, INPUT_QUERY_BUDGET, OP_DEADLINE,
    };
    use std::time::Duration;
    use tokio::time::{sleep, Instant};

    async fn answers_after(delay: Duration, toolkit: &str) -> Option<String> {
        sleep(delay).await;
        Some(toolkit.to_owned())
    }

    /// The `length` an `EditableText` write sends for `text`: the toolkit read
    /// within the reserve, then its unit.
    async fn length_for(
        text: &str,
        lookup: impl std::future::Future<Output = Option<String>>,
    ) -> Option<i32> {
        let toolkit = before_write_reserve(lookup).await.flatten();
        editable_insert_length(toolkit.as_deref(), text)
    }

    #[tokio::test(start_paused = true)]
    async fn a_delayed_lookup_sends_no_length_and_leaves_the_write_its_reserve() {
        let deadline = Instant::now() + Duration::from_millis(400);
        OP_DEADLINE
            .scope(deadline, async {
                let lookup = answers_after(Duration::from_secs(1), "GTK");
                assert_eq!(length_for("ñ🙂ab", lookup).await, None);
                assert_eq!(deadline - Instant::now(), EDITABLE_WRITE_RESERVE);
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_walk_that_outlasts_the_budget_leaves_the_lookup_and_the_write_their_time() {
        let deadline = Instant::now() + INPUT_QUERY_BUDGET;
        OP_DEADLINE
            .scope(deadline, async {
                walk_before_write(async {
                    while !deadline_passed() {
                        sleep(Duration::from_millis(10)).await;
                    }
                })
                .await;
                assert!(!deadline_passed());
                let lookup = answers_after(Duration::from_millis(100), "Qt");
                assert_eq!(length_for("ñ🙂ab", lookup).await, Some(5));
                assert!(deadline - Instant::now() >= EDITABLE_WRITE_RESERVE);
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn no_lookup_runs_when_only_the_reserve_is_left() {
        let deadline = Instant::now() + EDITABLE_WRITE_RESERVE;
        OP_DEADLINE
            .scope(deadline, async {
                let lookup = answers_after(Duration::ZERO, "GTK");
                assert_eq!(length_for("ñ🙂ab", lookup).await, None);
                assert_eq!(Instant::now() + EDITABLE_WRITE_RESERVE, deadline);
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_lookup_sends_no_length_for_non_ascii_text() {
        OP_DEADLINE
            .scope(Instant::now() + Duration::from_secs(1), async {
                let failed = async { None };
                assert_eq!(length_for("ñ🙂ab", failed).await, None);
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_prompt_lookup_names_the_unit_and_ascii_needs_no_toolkit() {
        OP_DEADLINE
            .scope(Instant::now() + Duration::from_secs(1), async {
                let gtk = answers_after(Duration::from_millis(10), "GTK");
                assert_eq!(length_for("ñ🙂ab", gtk).await, Some(8));
                let qt = answers_after(Duration::from_millis(10), "Qt");
                assert_eq!(length_for("ñ🙂ab", qt).await, Some(5));
                let failed = async { None };
                assert_eq!(length_for("abc", failed).await, Some(3));
            })
            .await;
    }

    #[test]
    fn qt_gets_utf16_units_because_it_resizes_the_string_to_exactly_that() {
        // Measured on Qt 6: 4 drops the last character, 8 appends garbage.
        assert_eq!(editable_insert_length(Some("Qt"), "ñ🙂ab"), Some(5));
        assert_eq!(editable_insert_length(Some("qt"), "ok"), Some(2));
    }

    #[test]
    fn every_other_toolkit_gets_bytes() {
        for toolkit in ["GTK", "gail", "Chromium"] {
            assert_eq!(
                editable_insert_length(Some(toolkit), "ñ🙂ab"),
                Some(8),
                "{toolkit}"
            );
        }
    }

    #[test]
    fn an_unknown_toolkit_gets_no_length_for_text_the_units_disagree_on() {
        // GTK reads bytes (8) and Qt UTF-16 units (5): either guess breaks one.
        assert_eq!(editable_insert_length(None, "ñ🙂ab"), None);
        assert_eq!(editable_insert_length(None, "abc"), Some(3));
    }
}

#[cfg(test)]
mod action_hold_tests {
    use super::{
        action_still_running, hold_app, is_app_held, maps_indicate_gtk3_atk, probe_reply, runtime,
        ActionHoldGuard, HoldProbe, ProbeReply, ProbeStatus,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn only_the_app_or_a_bus_without_it_releases_a_hold() {
        for name in [
            "org.freedesktop.DBus.Error.NoReply",
            "org.freedesktop.DBus.Error.Timeout",
            "org.freedesktop.DBus.Error.TimedOut",
        ] {
            assert_eq!(probe_reply(Err(Some(name))), ProbeReply::Expired, "{name}");
        }
        for name in [
            "org.freedesktop.DBus.Error.LimitsExceeded",
            "org.freedesktop.DBus.Error.NoMemory",
            "org.freedesktop.DBus.Error.Disconnected",
            "org.freedesktop.DBus.Error.AccessDenied",
            "org.freedesktop.DBus.Error.Failed",
            "org.freedesktop.DBus.Error.IOError",
            "org.example.UnexpectedError",
        ] {
            assert_eq!(probe_reply(Err(Some(name))), ProbeReply::Unknown, "{name}");
        }
        assert_eq!(probe_reply(Err(None)), ProbeReply::Unknown);

        assert_eq!(probe_reply(Ok(())), ProbeReply::Answered);
        for name in [
            "org.freedesktop.DBus.Error.UnknownObject",
            "org.freedesktop.DBus.Error.UnknownMethod",
            "org.freedesktop.DBus.Error.UnknownInterface",
            "org.freedesktop.DBus.Error.InvalidArgs",
            "org.freedesktop.DBus.Error.UnknownProperty",
            "org.freedesktop.DBus.Error.ServiceUnknown",
            "org.freedesktop.DBus.Error.NameHasNoOwner",
        ] {
            assert_eq!(probe_reply(Err(Some(name))), ProbeReply::Answered, "{name}");
        }
    }

    #[test]
    fn gtk3_detection_excludes_other_toolkits_and_browsers() {
        let gtk3 = "7f00-7f10 r-xp 0 /usr/lib/libgtk-3.so.0.2409.32\n\
                    7f10-7f20 r-xp 0 /usr/lib/libatk-bridge-2.0.so.0.0.0\n";
        assert!(maps_indicate_gtk3_atk(gtk3));
        assert!(!maps_indicate_gtk3_atk(
            "7f00-7f10 r-xp 0 /usr/lib/libgtk-3.so.0\n"
        ));
        assert!(!maps_indicate_gtk3_atk(
            "7f10-7f20 r-xp 0 /usr/lib/libatk-bridge-2.0.so.0\n"
        ));
        assert!(!maps_indicate_gtk3_atk(
            "7f00-7f10 r-xp 0 /usr/lib/libgtk-4.so.1\n"
        ));
        assert!(!maps_indicate_gtk3_atk(&format!(
            "{gtk3}7f20-7f30 r-xp 0 /usr/lib/libgtk-4.so.1\n"
        )));
        assert!(!maps_indicate_gtk3_atk(&format!(
            "{gtk3}7f20-7f30 r-xp 0 /usr/lib/libQt6Gui.so.6\n"
        )));
        assert!(!maps_indicate_gtk3_atk(&format!(
            "{gtk3}7f20-7f30 r-xp 0 /usr/lib/libQt5Gui.so.5\n"
        )));
        assert!(!maps_indicate_gtk3_atk(&format!(
            "{gtk3}7f20-7f30 r-xp 0 /usr/lib/libcef.so\n"
        )));
        assert!(!maps_indicate_gtk3_atk(&format!(
            "{gtk3}7f20-7f30 r-xp 0 /usr/lib/electron/libelectron.so\n"
        )));
        assert!(!maps_indicate_gtk3_atk(&format!(
            "{gtk3}7f20-7f30 r-xp 0 /usr/lib/firefox/libxul.so\n"
        )));
        assert!(!maps_indicate_gtk3_atk(""));
    }

    #[test]
    fn an_app_is_held_until_its_latest_action_returns() {
        let pid = u32::MAX - 1;
        let still_running =
            || runtime().block_on(action_still_running(pid, Duration::from_millis(20)));
        assert!(!still_running());

        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));

        let (end_first, first_ended) = tokio::sync::oneshot::channel::<()>();
        let first_started = Arc::new(tokio::sync::Notify::new());
        let (first_done_tx, mut first_done_rx) = tokio::sync::watch::channel(false);
        {
            let active = active.clone();
            let max_active = max_active.clone();
            let first_started = first_started.clone();
            hold_app(pid, async move {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(now, Ordering::SeqCst);
                first_started.notify_one();
                let _ = first_ended.await;
                active.fetch_sub(1, Ordering::SeqCst);
                let _ = first_done_tx.send(true);
            });
        }
        runtime()
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(5), first_started.notified()).await
            })
            .expect("first probe started");
        assert!(still_running());

        let (end_second, second_ended) = tokio::sync::oneshot::channel::<()>();
        let second_started = Arc::new(tokio::sync::Notify::new());
        {
            let active = active.clone();
            let max_active = max_active.clone();
            let second_started = second_started.clone();
            hold_app(pid, async move {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(now, Ordering::SeqCst);
                second_started.notify_one();
                let _ = second_ended.await;
                active.fetch_sub(1, Ordering::SeqCst);
            });
        }
        // The second hold waits behind the first so only one probe runs at a time.
        assert_eq!(active.load(Ordering::SeqCst), 1);

        end_first.send(()).unwrap();
        runtime()
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(5), async {
                    first_done_rx.wait_for(|&done| done).await.unwrap();
                    second_started.notified().await;
                })
                .await
            })
            .expect("first probe completed and worker started second probe");
        assert!(
            still_running(),
            "an earlier action's return released a later one"
        );
        assert_eq!(max_active.load(Ordering::SeqCst), 1);

        end_second.send(()).unwrap();
        assert!(!runtime().block_on(action_still_running(pid, Duration::from_secs(5))));
        assert!(!is_app_held(pid));
    }

    #[test]
    fn repeated_holds_coalesce_to_one_probe_at_a_time() {
        let pid = u32::MAX - 2;
        let runs = Arc::new(AtomicUsize::new(0));
        let middle_ran = Arc::new(AtomicBool::new(false));
        let first_started = Arc::new(tokio::sync::Notify::new());
        let last_started = Arc::new(tokio::sync::Notify::new());
        let (end_first, first_ended) = tokio::sync::oneshot::channel::<()>();
        let (end_last, last_ended) = tokio::sync::oneshot::channel::<()>();

        {
            let runs = runs.clone();
            let first_started = first_started.clone();
            hold_app(pid, async move {
                runs.fetch_add(1, Ordering::SeqCst);
                first_started.notify_one();
                let _ = first_ended.await;
            });
        }
        runtime()
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(5), first_started.notified()).await
            })
            .expect("first probe started");

        {
            let runs = runs.clone();
            let middle_ran = middle_ran.clone();
            hold_app(pid, async move {
                middle_ran.store(true, Ordering::SeqCst);
                runs.fetch_add(1, Ordering::SeqCst);
            });
        }
        {
            let runs = runs.clone();
            let last_started = last_started.clone();
            hold_app(pid, async move {
                runs.fetch_add(1, Ordering::SeqCst);
                last_started.notify_one();
                let _ = last_ended.await;
            });
        }

        end_first.send(()).unwrap();
        runtime()
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(5), last_started.notified()).await
            })
            .expect("latest queued probe started");
        assert!(!middle_ran.load(Ordering::SeqCst));
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert!(is_app_held(pid));

        end_last.send(()).unwrap();
        assert!(!runtime().block_on(action_still_running(pid, Duration::from_secs(5))));
        assert!(!is_app_held(pid));
    }

    #[test]
    fn dropping_armed_hold_guard_on_cancel_starts_probe_and_keeps_holding() {
        let pid = u32::MAX - 3;
        let probe_started = Arc::new(tokio::sync::Notify::new());
        let (end_probe, probe_ended) = tokio::sync::oneshot::channel::<()>();
        let started_flag = Arc::new(AtomicBool::new(false));
        let guard = ActionHoldGuard::arm(
            pid,
            HoldProbe::Custom(Box::new({
                let probe_started = probe_started.clone();
                let started_flag = started_flag.clone();
                move || {
                    Box::pin(async move {
                        started_flag.store(true, Ordering::SeqCst);
                        probe_started.notify_one();
                        let _ = probe_ended.await;
                        ProbeStatus::Answered
                    })
                }
            })),
        );
        assert!(is_app_held(pid));
        assert!(runtime().block_on(action_still_running(pid, Duration::from_millis(20))));
        assert!(
            !started_flag.load(Ordering::SeqCst),
            "probe must not start until doAction completes or is cancelled"
        );

        let timed_out = runtime().block_on(async move {
            tokio::time::timeout(Duration::from_millis(10), async move {
                let _guard = guard;
                std::future::pending::<()>().await;
            })
            .await
            .is_err()
        });
        assert!(timed_out);
        runtime()
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(5), probe_started.notified()).await
            })
            .expect("probe started when cancelled guard dropped");
        assert!(is_app_held(pid));

        end_probe.send(()).unwrap();
        assert!(!runtime().block_on(action_still_running(pid, Duration::from_secs(5))));
        assert!(!is_app_held(pid));
    }
}

#[cfg(test)]
mod unresponsive_tests {
    use super::{mark_unresponsive_until, still_unresponsive};
    use std::time::{Duration, Instant};

    #[test]
    fn a_pid_stays_unresponsive_only_while_its_probe_is_pending() {
        let pid = u32::MAX;
        let (end_probe, probe_ended) = tokio::sync::oneshot::channel::<()>();
        mark_unresponsive_until(pid, async move {
            let _ = probe_ended.await;
        });
        mark_unresponsive_until(pid, std::future::ready(()));
        assert!(still_unresponsive(pid));

        end_probe.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while still_unresponsive(pid) {
            assert!(Instant::now() < deadline, "the mark outlived its probe");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
