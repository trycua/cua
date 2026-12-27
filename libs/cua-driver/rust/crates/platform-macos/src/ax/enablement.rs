// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Process-lifetime Chromium/Electron accessibility enablement.
//!
//! Chromium-family apps (Arc, VS Code, Electron shells) ship their web-content
//! AX tree OFF and only build it once an assistive client asks for it. The
//! walker flips `AXManualAccessibility` (falling back to
//! `AXEnhancedUserInterface` only when the modern attribute is unsupported and
//! the app is Chromium or Electron —
//! see [`super::bindings::enable_chromium_accessibility`]) and waits for the
//! asynchronously-built tree to appear before it is read.
//!
//! It also brings a hidden or covered Chromium window's tree up to date before
//! a read ([`flush_pending_web_updates`]).
//!
//! The "already enabled" cache is keyed by the observed process lifetime
//! (pid + kernel start time), not by the numeric pid alone: pids are recycled,
//! and a relaunched Electron app must not inherit a stale "enabled" decision
//! that would skip enablement and return an empty web-content tree.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use super::bindings::{
    copy_children_checked, copy_element_attr, element_at_screen_position, element_screen_rect,
    enable_chromium_accessibility_within, read_attr, string_of, AXUIElementRef, AccessibilityOptIn,
    Ax,
};
use super::responsiveness::{
    apply_messaging_timeout, classify_ipc_error, AxIpcStop, ElementTimeoutReset, RawTimeoutReset,
    AX_MESSAGING_TIMEOUT_SECONDS,
};

const CHROMIUM_SETTLE_MAX_SECONDS: f64 = 0.5;
const CHROMIUM_SETTLE_POLL_SECONDS: f64 = 0.05;
const MATERIALIZE_TIMEOUT_SECONDS: f64 = WEB_CONTENT_WAIT.as_secs_f64();
/// How long a blocking read waits for a freshly opted-in Chromium process to
/// build its page tree. The wait keeps this window even when the caller's own
/// walk budget is shorter: a 1 s `get_window_state` cut it to 1 s, which a cold
/// browser cannot meet, so the first read held browser chrome only.
pub(crate) const WEB_CONTENT_WAIT: Duration = Duration::from_millis(4_000);
const MATERIALIZE_POLL_SECONDS: f64 = 0.1;
const MATERIALIZE_MAX_ATTEMPTS: u32 = 3;
const MATERIALIZE_RETRY_BACKOFF_SECONDS: f64 = 30.0;
// Chrome reports the opt-in as refused, yet turns its web tree on once two
// seconds pass with no further request, and every request restarts that
// countdown. The backoff has to outlast it.
const REFUSED_RETRY_BACKOFF_SECONDS: f64 = 3.0;
const RUN_LOOP_PUMPS_PER_POLL: u32 = 4;
const WEB_AREA_ROLE: &str = "AXWebArea";
const MENU_BAR_ROLE: &str = "AXMenuBar";
const WEB_AREA_MAX_DEPTH: u32 = 10;
const WEB_AREA_PROBE_NODES: u32 = 400;
const WEB_AREA_SETTLE_SAMPLE_CAP: u32 = 128;

pub(crate) type ProcessStartStamp = (u64, u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WebContent {
    Present { nodes: u32 },
    Absent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    Complete,
    /// Not Chromium or Electron: nothing was enabled and there is no web
    /// content to wait for or flush.
    NotNeeded,
    TimedOut {
        attempts: u32,
        attempted_at: Instant,
    },
    /// The opt-in was accepted, but the caller's deadline ended the wait for
    /// the page tree before [`WEB_CONTENT_WAIT`] ran. That is not a timeout
    /// of the app: the next read waits again at once.
    Interrupted {
        prior_timeouts: u32,
    },
    Refused {
        prior_timeouts: u32,
        attempted_at: Instant,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProcessEnablement {
    stamp: ProcessStartStamp,
    wait: Wait,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attempt {
    Skip,
    Run {
        prior_timeouts: u32,
    },
    /// A timed-out process that is not due a blocking wait: look for its web
    /// content once without waiting, and ask for it again when `reassert`.
    /// A fresh Chrome can take over a minute to build its page tree (#7698),
    /// so running out of blocking waits must not stop the driver noticing it.
    Check {
        reassert: bool,
    },
}

/// Chromium, CEF, Electron or WebView2: a Chromium-family name or bundle id,
/// or an app bundle that carries CEF, Electron or WebView2.
fn is_chromium_family(pid: i32) -> bool {
    crate::browser::platform::is_chromium(
        &crate::apps::get_app_name_for_pid(pid).unwrap_or_default(),
        &crate::apps::bundle_id_for_pid(pid).unwrap_or_default(),
    ) || crate::apps::bundles_chromium_runtime(pid)
}

fn read_process_bsdinfo(pid: i32) -> Option<libc::proc_bsdinfo> {
    if pid <= 0 {
        return None;
    }
    // SAFETY: proc_pidinfo writes at most `size` bytes into `info` and returns
    // the number of bytes filled (<= size) or <= 0 on failure.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let filled = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut _ as *mut libc::c_void,
            size,
        );
        if filled != size {
            return None;
        }
        Some(info)
    }
}

fn live_start_stamp_from_bsdinfo(info: &libc::proc_bsdinfo) -> Option<ProcessStartStamp> {
    if info.pbi_status == libc::SZOMB {
        return None;
    }
    Some((info.pbi_start_tvsec, info.pbi_start_tvusec))
}

/// Kernel start time of a process: `(pbi_start_tvsec, pbi_start_tvusec)`.
/// `None` when the process is gone or proc info is unreadable.
pub fn process_start_stamp(pid: i32) -> Option<ProcessStartStamp> {
    let info = read_process_bsdinfo(pid)?;
    Some((info.pbi_start_tvsec, info.pbi_start_tvusec))
}

/// Kernel start time of a live, non-zombie process accessible to this caller
/// via `PROC_PIDTBSDINFO`. Returns `None` for invalid PIDs, exited processes
/// (`ESRCH`), zombies (`SZOMB`), and cross-user processes whose BSD info
/// cannot be inspected (`EPERM`).
pub(crate) fn live_process_start_stamp(pid: i32) -> Option<ProcessStartStamp> {
    let info = read_process_bsdinfo(pid)?;
    live_start_stamp_from_bsdinfo(&info)
}

static ENABLEMENT_STATE: LazyLock<Mutex<HashMap<i32, ProcessEnablement>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn next_attempt(
    cached: Option<&ProcessEnablement>,
    observed: Option<ProcessStartStamp>,
    now: Instant,
) -> Attempt {
    let fresh = Attempt::Run { prior_timeouts: 0 };
    let (Some(cached), Some(observed)) = (cached, observed) else {
        return fresh;
    };
    if cached.stamp != observed {
        return fresh;
    }
    let (timeouts, attempted_at, backoff_seconds) = match cached.wait {
        Wait::Complete | Wait::NotNeeded => return Attempt::Skip,
        Wait::Interrupted { prior_timeouts } => return Attempt::Run { prior_timeouts },
        Wait::TimedOut {
            attempts,
            attempted_at,
        } => (attempts, attempted_at, MATERIALIZE_RETRY_BACKOFF_SECONDS),
        Wait::Refused {
            prior_timeouts,
            attempted_at,
        } => (prior_timeouts, attempted_at, REFUSED_RETRY_BACKOFF_SECONDS),
    };
    let backoff_elapsed =
        now.saturating_duration_since(attempted_at) >= Duration::from_secs_f64(backoff_seconds);
    match cached.wait {
        _ if timeouts < MATERIALIZE_MAX_ATTEMPTS && backoff_elapsed => Attempt::Run {
            prior_timeouts: timeouts,
        },
        Wait::TimedOut { .. } => Attempt::Check {
            reassert: backoff_elapsed,
        },
        _ => Attempt::Skip,
    }
}

/// What a non-blocking [`Attempt::Check`] leaves cached: `Complete` once web
/// content is present, otherwise the same timeout, restamped when the opt-in
/// was asked for again so the next request waits a full backoff.
fn check_outcome(
    content: WebContent,
    attempts: u32,
    reasserted_at: Option<Instant>,
    cached_at: Instant,
) -> Wait {
    match content {
        WebContent::Present { .. } => Wait::Complete,
        WebContent::Absent => Wait::TimedOut {
            attempts,
            attempted_at: reasserted_at.unwrap_or(cached_at),
        },
    }
}

/// How one blocking wait for the page tree ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TreeWait {
    Materialized,
    /// The whole [`WEB_CONTENT_WAIT`] window ran without page content.
    Exhausted,
    /// The caller's deadline ended the wait before that window ran.
    CutShort,
}

/// How long the blocking page-tree wait may run once the opt-in is accepted.
/// The non-blocking check and the opt-in itself always stay within the
/// caller's deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WebContentWaitBudget {
    /// A blocking tree read: the wait runs until the caller's deadline, but
    /// never shorter than [`WEB_CONTENT_WAIT`] from the moment it starts. The
    /// caller grants a fresh walk budget afterwards.
    FullWindow,
    /// A bounded probe that cannot overrun its deadline: the wait ends at the
    /// caller's deadline. A wait cut short this way is `Wait::Interrupted`,
    /// so the next tree read waits again.
    CallerDeadline,
    /// A snapshot under a hard deadline, such as the application state a
    /// trajectory recorder captures around each turn: the opt-in is sent and
    /// the page tree is probed once, but nothing blocks for it. A tree that
    /// is not there yet is `Wait::Interrupted`, so the next blocking read
    /// still gets its full [`WEB_CONTENT_WAIT`].
    Snapshot,
}

/// The deadline for the blocking page-tree wait: the caller's `deadline`, but
/// never sooner than [`WEB_CONTENT_WAIT`] after `now`. Each AX call in the wait
/// is still clamped to it, so a hung app stays bounded.
fn web_content_wait_deadline(deadline: Option<Instant>, now: Instant) -> Option<Instant> {
    deadline.map(|deadline| deadline.max(now + WEB_CONTENT_WAIT))
}

fn wait_outcome(
    opt_in: AccessibilityOptIn,
    prior_timeouts: u32,
    attempted_at: Instant,
    await_tree: impl FnOnce(bool) -> TreeWait,
) -> Option<Wait> {
    match opt_in {
        AccessibilityOptIn::NotAccepted => None,
        AccessibilityOptIn::NotNeeded => Some(Wait::NotNeeded),
        AccessibilityOptIn::Refused => Some(Wait::Refused {
            prior_timeouts,
            attempted_at,
        }),
        // Chrome builds its web tree asynchronously after any of these, so
        // all wait for it. Returning at once for `AXEnhancedUserInterface`
        // let the first read return browser chrome only (CUA-1766).
        AccessibilityOptIn::EnhancedUserInterface
        | AccessibilityOptIn::ManualAccessibility
        | AccessibilityOptIn::Deferred => {
            // Writing a deferred opt-in again restarts the app's countdown.
            let reassert = opt_in != AccessibilityOptIn::Deferred;
            Some(match await_tree(reassert) {
                TreeWait::Materialized => Wait::Complete,
                TreeWait::Exhausted => Wait::TimedOut {
                    attempts: prior_timeouts + 1,
                    attempted_at,
                },
                TreeWait::CutShort => Wait::Interrupted { prior_timeouts },
            })
        }
    }
}

unsafe fn copy_children_within(
    element: AXUIElementRef,
    deadline: Option<Instant>,
    stop: &mut Option<AxIpcStop>,
) -> Vec<Ax> {
    if stop.is_some() {
        return Vec::new();
    }
    let Some(applied) = apply_messaging_timeout(element, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
    else {
        *stop = Some(AxIpcStop::Timeout);
        return Vec::new();
    };
    let _reset = deadline.map(|_| RawTimeoutReset::new(element));
    let started = Instant::now();
    match copy_children_checked(element) {
        Ok(children) => children,
        Err(error) => {
            if let Some(ipc_stop) =
                classify_ipc_error(error, started.elapsed(), applied, deadline, Instant::now())
            {
                *stop = Some(ipc_stop);
            }
            Vec::new()
        }
    }
}

unsafe fn copy_role_within(
    element: AXUIElementRef,
    deadline: Option<Instant>,
    stop: &mut Option<AxIpcStop>,
) -> Option<String> {
    if stop.is_some() {
        return None;
    }
    let Some(applied) = apply_messaging_timeout(element, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
    else {
        *stop = Some(AxIpcStop::Timeout);
        return None;
    };
    let _reset = deadline.map(|_| RawTimeoutReset::new(element));
    let started = Instant::now();
    match read_attr(element, "AXRole") {
        Ok(value) => value.as_ref().and_then(string_of),
        Err(error) => {
            if let Some(ipc_stop) =
                classify_ipc_error(error, started.elapsed(), applied, deadline, Instant::now())
            {
                *stop = Some(ipc_stop);
            }
            None
        }
    }
}

unsafe fn count_web_area_descendants(
    element: AXUIElementRef,
    depth: u32,
    cap: &mut u32,
    deadline: Option<Instant>,
    stop: &mut Option<AxIpcStop>,
) -> u32 {
    if depth == 0 || *cap == 0 || stop.is_some() {
        return 0;
    }
    let mut total = 0u32;
    for child in copy_children_within(element, deadline, stop) {
        if *cap == 0 || stop.is_some() {
            break;
        }
        *cap -= 1;
        total += 1 + count_web_area_descendants(*child, depth - 1, cap, deadline, stop);
    }
    total
}

unsafe fn find_populated_web_area(
    element: AXUIElementRef,
    depth: u32,
    visits: &mut u32,
    deadline: Option<Instant>,
    stop: &mut Option<AxIpcStop>,
) -> u32 {
    if depth == 0 || stop.is_some() {
        return 0;
    }
    for child in copy_children_within(element, deadline, stop) {
        if *visits == 0 || stop.is_some() {
            break;
        }
        *visits -= 1;
        let populated_nodes = match copy_role_within(*child, deadline, stop).as_deref() {
            // Menu items are numerous and never hold web content.
            Some(MENU_BAR_ROLE) => 0,
            // An AXWebArea with no children is a stub: Chrome has not
            // built the page tree yet, so it does not count as content.
            Some(WEB_AREA_ROLE) => {
                let mut sample_cap = WEB_AREA_SETTLE_SAMPLE_CAP;
                count_web_area_descendants(*child, 4, &mut sample_cap, deadline, stop)
            }
            _ => find_populated_web_area(*child, depth - 1, visits, deadline, stop),
        };
        if populated_nodes > 0 || stop.is_some() {
            return populated_nodes;
        }
    }
    0
}

unsafe fn probe_web_content_within(
    app_element: AXUIElementRef,
    deadline: Option<Instant>,
) -> (WebContent, Option<AxIpcStop>) {
    let mut visits = WEB_AREA_PROBE_NODES;
    let mut stop = None;
    let nodes = find_populated_web_area(
        app_element,
        WEB_AREA_MAX_DEPTH,
        &mut visits,
        deadline,
        &mut stop,
    );
    let content = if nodes > 0 {
        WebContent::Present { nodes }
    } else {
        WebContent::Absent
    };
    (content, stop)
}

/// Wait `seconds`, turning the main run loop a bounded number of times so
/// AppKit can act, then sleeping out the rest. Off the main thread it sleeps.
pub(crate) fn pump_for(seconds: f64) {
    pump_bounded(seconds, |remaining| {
        crate::permissions::panel::pump_run_loop_briefly(remaining)
    });
}

fn pump_bounded(seconds: f64, mut pump: impl FnMut(f64)) {
    let deadline = Instant::now() + Duration::from_secs_f64(seconds.max(0.0));
    for _ in 0..RUN_LOOP_PUMPS_PER_POLL {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        pump(remaining.as_secs_f64());
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    if !remaining.is_zero() {
        std::thread::sleep(remaining);
    }
}

/// Pure gate ensuring `is_chromium` is evaluated before `enable` issues any
/// `AXManualAccessibility` IPC. Non-Chromium apps receive `NotNeeded` and
/// perform zero AX calls.
fn resolve_chromium_opt_in(
    is_chromium: impl FnOnce() -> bool,
    enable: impl FnOnce() -> (AccessibilityOptIn, Option<AxIpcStop>),
) -> (AccessibilityOptIn, Option<AxIpcStop>) {
    if !is_chromium() {
        return (AccessibilityOptIn::NotNeeded, None);
    }
    enable()
}

#[cfg(test)]
fn await_web_content(
    probe: impl FnMut() -> WebContent,
    reassert: impl FnMut(),
    settle: impl FnMut(f64),
) -> bool {
    await_web_content_until(None, Instant::now, probe, reassert, settle)
}

fn await_web_content_until(
    deadline: Option<Instant>,
    mut now: impl FnMut() -> Instant,
    mut probe: impl FnMut() -> WebContent,
    mut reassert: impl FnMut(),
    mut settle: impl FnMut(f64),
) -> bool {
    let steps = (MATERIALIZE_TIMEOUT_SECONDS / MATERIALIZE_POLL_SECONDS).round() as u32;
    let reassert_step = steps / 2;
    let settle_slices = (CHROMIUM_SETTLE_MAX_SECONDS / CHROMIUM_SETTLE_POLL_SECONDS).round() as u32;
    let remaining_secs = |deadline: Option<Instant>, now: Instant| {
        deadline.map(|d| d.saturating_duration_since(now).as_secs_f64())
    };
    for step in 0..=steps {
        if remaining_secs(deadline, now()).is_some_and(|rem| rem <= 0.0) {
            return false;
        }
        match probe() {
            WebContent::Present { nodes: initial } => {
                if remaining_secs(deadline, now()).is_none_or(|rem| rem > 0.0) {
                    reassert();
                }
                // Poll in bounded 50 ms slices up to 500 ms rather than paying
                // a blind 500 ms sleep when the AXWebArea subtree is already
                // populated and stable.
                let mut prev = initial;
                for slice in 0..settle_slices {
                    let wait = match remaining_secs(deadline, now()) {
                        Some(rem) if rem <= 0.0 => break,
                        Some(rem) => CHROMIUM_SETTLE_POLL_SECONDS.min(rem),
                        None => CHROMIUM_SETTLE_POLL_SECONDS,
                    };
                    settle(wait);
                    if slice + 1 == settle_slices
                        || remaining_secs(deadline, now()).is_some_and(|rem| rem <= 0.0)
                    {
                        break;
                    }
                    if let WebContent::Present { nodes: current } = probe() {
                        if current > 0 && current == prev {
                            break;
                        }
                        prev = current;
                    }
                }
                return true;
            }
            WebContent::Absent => {}
        }
        if step == reassert_step {
            if remaining_secs(deadline, now()).is_some_and(|rem| rem <= 0.0) {
                return false;
            }
            reassert();
        }
        if step < steps {
            let wait = match remaining_secs(deadline, now()) {
                Some(rem) if rem <= 0.0 => return false,
                Some(rem) => MATERIALIZE_POLL_SECONDS.min(rem),
                None => MATERIALIZE_POLL_SECONDS,
            };
            settle(wait);
        }
    }
    false
}

/// Outcome of [`ensure_chromium_ax_enabled_within`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub(crate) enum ChromiumEnablement {
    /// Returned without running the blocking web-content wait (cache hit,
    /// non-Chromium app, refused or unaccepted opt-in, or non-blocking `Check`
    /// probe). Callers keep sharing their existing setup deadline.
    Immediate,
    /// Ran the Chromium web-content wait and the page tree materialized.
    /// Callers should grant a fresh budget to subsequent tree setup and walk
    /// so the wait does not starve them.
    Waited,
    /// Ran the Chromium web-content wait and hit the wait deadline (or
    /// materialization cap) before page content appeared. When the process
    /// lifetime is readable, `Wait::TimedOut` is recorded after a full
    /// [`WEB_CONTENT_WAIT`] (later reads probe again without blocking) and
    /// `Wait::Interrupted` after a caller deadline cut the wait short (the next
    /// read waits again); callers should grant a fresh budget to read native
    /// window controls.
    WebContentTimedOut,
    /// Stopped fail-closed on an AX IPC failure (such as an unresponsive
    /// application, a timed-out opt-in, or a timed-out non-blocking check).
    /// Callers must not cascade into further AX reads on the same attempt.
    Stopped(AxIpcStop),
}

#[allow(clippy::too_many_arguments)]
fn run_chromium_enablement(
    cached: Option<ProcessEnablement>,
    stamp: Option<ProcessStartStamp>,
    deadline: Option<Instant>,
    budget: WebContentWaitBudget,
    mut now: impl FnMut() -> Instant,
    is_chromium: impl FnOnce() -> bool,
    mut enable: impl FnMut(Option<Instant>) -> (AccessibilityOptIn, Option<AxIpcStop>),
    mut probe: impl FnMut(Option<Instant>) -> (WebContent, Option<AxIpcStop>),
    mut settle: impl FnMut(f64),
) -> (Option<Wait>, ChromiumEnablement) {
    let attempted_at = now();
    let prior_timeouts = match next_attempt(cached.as_ref(), stamp, attempted_at) {
        Attempt::Skip => return (None, ChromiumEnablement::Immediate),
        Attempt::Run { prior_timeouts } => prior_timeouts,
        Attempt::Check { reassert } => {
            let (
                Some(_stamp),
                Some(ProcessEnablement {
                    wait:
                        Wait::TimedOut {
                            attempts,
                            attempted_at: cached_at,
                        },
                    ..
                }),
            ) = (stamp, cached)
            else {
                return (None, ChromiumEnablement::Immediate);
            };
            let (content, probe_stop) = probe(deadline);
            if let Some(stop) = probe_stop {
                return (None, ChromiumEnablement::Stopped(stop));
            }
            let reasserted_at = if reassert && content == WebContent::Absent {
                let (_, stop) = enable(deadline);
                if let Some(stop) = stop {
                    return (None, ChromiumEnablement::Stopped(stop));
                }
                Some(attempted_at)
            } else {
                None
            };
            let wait = check_outcome(content, attempts, reasserted_at, cached_at);
            return (Some(wait), ChromiumEnablement::Immediate);
        }
    };
    let (opt_in, initial_stop) = resolve_chromium_opt_in(is_chromium, || enable(deadline));
    if let Some(stop) = initial_stop {
        return (None, ChromiumEnablement::Stopped(stop));
    }
    let ipc_stop = std::cell::Cell::new(None);
    let outcome = wait_outcome(opt_in, prior_timeouts, attempted_at, |reassert| {
        // Only the wait itself may outlast the caller's deadline. Its window
        // and its classification share one start instant, so a full window
        // that ran out is never mistaken for one the caller cut short.
        let wait_started = now();
        let wait_deadline = match budget {
            WebContentWaitBudget::FullWindow => web_content_wait_deadline(deadline, wait_started),
            WebContentWaitBudget::CallerDeadline => deadline,
            WebContentWaitBudget::Snapshot => {
                let (content, stop) = probe(deadline);
                ipc_stop.set(stop);
                return match content {
                    WebContent::Present { .. } if stop.is_none() => TreeWait::Materialized,
                    _ => TreeWait::CutShort,
                };
            }
        };
        let materialized = std::cell::Cell::new(false);
        let _ = await_web_content_until(
            wait_deadline,
            &mut now,
            || {
                if ipc_stop.get().is_some() {
                    return WebContent::Absent;
                }
                let (content, stop) = probe(wait_deadline);
                if stop.is_some() {
                    ipc_stop.set(stop);
                    return WebContent::Absent;
                }
                if matches!(content, WebContent::Present { .. }) {
                    materialized.set(true);
                }
                content
            },
            || {
                if reassert && ipc_stop.get().is_none() {
                    let (_, stop) = enable(wait_deadline);
                    if stop.is_some() {
                        ipc_stop.set(stop);
                    }
                }
            },
            |secs| {
                if ipc_stop.get().is_none() {
                    settle(secs);
                }
            },
        );
        if materialized.get() && ipc_stop.get() != Some(AxIpcStop::AppUnresponsive) {
            TreeWait::Materialized
        } else if wait_deadline.is_some_and(|d| d < wait_started + WEB_CONTENT_WAIT) {
            TreeWait::CutShort
        } else {
            TreeWait::Exhausted
        }
    });
    if ipc_stop.get() == Some(AxIpcStop::AppUnresponsive) {
        return (
            None,
            ChromiumEnablement::Stopped(AxIpcStop::AppUnresponsive),
        );
    }
    // `AxIpcStop::Timeout` during the optional web-content wait means the wait
    // deadline expired (or a short clamped tail slice < 0.5 s timed out) rather
    // than proving the app is unresponsive. Record the `Wait` outcome and let
    // the caller proceed with a fresh, clamped walk budget instead of starving
    // native controls on cold Chromium windows.
    let result = match outcome {
        Some(Wait::Complete) => ChromiumEnablement::Waited,
        Some(Wait::TimedOut { .. } | Wait::Interrupted { .. }) => {
            ChromiumEnablement::WebContentTimedOut
        }
        Some(Wait::NotNeeded | Wait::Refused { .. }) | None => ChromiumEnablement::Immediate,
    };
    (outcome, result)
}

/// [`ensure_chromium_ax_enabled`] bounded by `deadline`; `budget` says whether
/// the blocking page-tree wait may run its full [`WEB_CONTENT_WAIT`]. Checks
/// [`is_chromium_family`] before sending any `AXManualAccessibility` IPC and
/// returns a [`ChromiumEnablement`] distinguishing immediate returns,
/// completed or timed-out web-content waits, and fail-closed [`AxIpcStop`]
/// failures.
///
/// # Safety
///
/// `app_element` must be a valid application `AXUIElementRef` for `pid`.
pub(crate) unsafe fn ensure_chromium_ax_enabled_within(
    pid: i32,
    app_element: AXUIElementRef,
    deadline: Option<Instant>,
    budget: WebContentWaitBudget,
) -> ChromiumEnablement {
    let stamp = process_start_stamp(pid);
    let cached = ENABLEMENT_STATE
        .lock()
        .ok()
        .and_then(|state| state.get(&pid).copied());
    let (next_wait, outcome) = run_chromium_enablement(
        cached,
        stamp,
        deadline,
        budget,
        Instant::now,
        || is_chromium_family(pid),
        |deadline| enable_chromium_accessibility_within(app_element, deadline, || true),
        |deadline| probe_web_content_within(app_element, deadline),
        pump_for,
    );
    if let (Some(stamp), Some(wait)) = (stamp, next_wait) {
        if let Ok(mut state) = ENABLEMENT_STATE.lock() {
            state.insert(pid, ProcessEnablement { stamp, wait });
        }
    }
    outcome
}

/// Whether the cached entry is an accepted opt-in of the process lifetime observed now.
fn opted_in(cached: Option<&ProcessEnablement>, observed: Option<ProcessStartStamp>) -> bool {
    matches!(
        (cached, observed),
        (Some(cached), Some(observed))
            if cached.stamp == observed
                && !matches!(cached.wait, Wait::NotNeeded | Wait::Refused { .. })
    )
}

/// Whether the cached entry says this process lifetime accepted the opt-in
/// but its last look found no web content.
fn pending(cached: Option<&ProcessEnablement>, observed: Option<ProcessStartStamp>) -> bool {
    matches!(
        (cached, observed),
        (Some(cached), Some(observed))
            if cached.stamp == observed
                && matches!(cached.wait, Wait::TimedOut { .. } | Wait::Interrupted { .. })
    )
}

/// Whether `pid` is a Chromium or Electron process that accepted the
/// accessibility opt-in yet, at the driver's last look, had built no web
/// content tree: its windows show browser chrome only. The driver keeps
/// checking on every read, so this clears once the page tree appears.
pub fn web_content_pending(pid: i32) -> bool {
    let cached = ENABLEMENT_STATE
        .lock()
        .ok()
        .and_then(|state| state.get(&pid).copied());
    pending(cached.as_ref(), process_start_stamp(pid))
}

/// A window read found page content, so the app has built its page tree
/// whatever the app-wide look said: that one misses windows on another Space
/// (#10314). Later reads stop waiting for the tree and asking for it again.
pub fn web_content_seen(pid: i32) {
    let stamp = process_start_stamp(pid);
    if let Ok(mut state) = ENABLEMENT_STATE.lock() {
        if let Some(cached) = state.get_mut(&pid) {
            if pending(Some(cached), stamp) {
                cached.wait = Wait::Complete;
            }
        }
    }
}

/// Whether this process lifetime accepted the Chromium accessibility opt-in,
/// i.e. its windows hold Chromium web content.
pub(super) fn chromium_web_process(pid: i32) -> bool {
    let cached = ENABLEMENT_STATE
        .lock()
        .ok()
        .and_then(|state| state.get(&pid).copied());
    opted_in(cached.as_ref(), process_start_stamp(pid))
}

/// The point to hit-test for a web area: the middle of the part of it inside
/// its window, or of the whole area when the window frame is unknown or the
/// two do not overlap.
fn hit_test_point(web_area: [f64; 4], window: Option<[f64; 4]>) -> (f64, f64) {
    let [x, y, w, h] = web_area;
    if let Some([wx, wy, ww, wh]) = window {
        let left = x.max(wx);
        let top = y.max(wy);
        let right = (x + w).min(wx + ww);
        let bottom = (y + h).min(wy + wh);
        if right - left >= 1.0 && bottom - top >= 1.0 {
            return ((left + right) / 2.0, (top + bottom) / 2.0);
        }
    }
    (x + w / 2.0, y + h / 2.0)
}

/// First `AXWebArea` under `element` within a bounded walk.
unsafe fn find_web_area(
    element: AXUIElementRef,
    depth: u32,
    visits: &mut u32,
    deadline: Option<Instant>,
    stop: &mut Option<AxIpcStop>,
) -> Option<Ax> {
    if depth == 0 || stop.is_some() {
        return None;
    }
    for child in copy_children_within(element, deadline, stop) {
        if *visits == 0 || stop.is_some() {
            break;
        }
        *visits -= 1;
        let found = match copy_role_within(*child, deadline, stop).as_deref() {
            Some(MENU_BAR_ROLE) => None,
            Some(WEB_AREA_ROLE) => return Some(child),
            _ => find_web_area(*child, depth - 1, visits, deadline, stop),
        };
        if found.is_some() || stop.is_some() {
            return found;
        }
    }
    None
}

/// Bring the browser-side accessibility tree of `window`'s web content up to
/// date before it is read. Returns whether a flush was sent.
///
/// Chromium sends a page's accessibility changes to the browser process on a
/// rendering pass, and a hidden or fully covered window gets none. After an
/// action changes the page (a press, a value write), every accessibility read
/// of that window keeps returning the tree from before the action, so a
/// working press looks like it did nothing and the next press appears to
/// apply the previous one. Any accessibility request the page receives makes
/// it send its pending changes first; a hit-test is the request with no effect
/// on the page, so one at the web area makes the next read current. A no-op
/// for processes that never accepted the Chromium opt-in (native apps).
///
/// # Safety
///
/// `window` must be a valid `AXUIElementRef` of a window of `pid`.
pub unsafe fn flush_pending_web_updates(pid: i32, window: AXUIElementRef) -> bool {
    flush_pending_web_updates_within(pid, window, None).0
}

/// [`flush_pending_web_updates`] clamped to `deadline`.
///
/// # Safety
///
/// `window` must be a valid `AXUIElementRef` of a window of `pid`.
pub(crate) unsafe fn flush_pending_web_updates_within(
    pid: i32,
    window: AXUIElementRef,
    deadline: Option<Instant>,
) -> (bool, Option<AxIpcStop>) {
    if !chromium_web_process(pid) {
        return (false, None);
    }
    let mut visits = WEB_AREA_PROBE_NODES;
    let mut stop = None;
    let Some(web_area) =
        find_web_area(window, WEB_AREA_MAX_DEPTH, &mut visits, deadline, &mut stop)
    else {
        return (false, stop);
    };
    if apply_messaging_timeout(*web_area, deadline, AX_MESSAGING_TIMEOUT_SECONDS).is_none() {
        return (false, Some(AxIpcStop::Timeout));
    }
    let _web_area_reset = deadline.map(|_| ElementTimeoutReset::new(&web_area));
    let Some(area) = element_screen_rect(*web_area) else {
        return (
            false,
            deadline
                .is_some_and(|d| Instant::now() >= d)
                .then_some(AxIpcStop::Timeout),
        );
    };
    if apply_messaging_timeout(window, deadline, AX_MESSAGING_TIMEOUT_SECONDS).is_none() {
        return (false, Some(AxIpcStop::Timeout));
    }
    let _window_reset = deadline.map(|_| RawTimeoutReset::new(window));
    let (x, y) = hit_test_point(area, element_screen_rect(window));
    let flushed = match deadline {
        Some(deadline) => {
            let Some(applied) = super::responsiveness::clamped_timeout_seconds(
                deadline,
                Instant::now(),
                AX_MESSAGING_TIMEOUT_SECONDS,
            ) else {
                return (false, Some(AxIpcStop::Timeout));
            };
            Ax::app_within(pid, applied)
                .and_then(|app| app.at(x, y))
                .is_some()
        }
        None => element_at_screen_position(pid, x, y).is_some(),
    };
    (
        flushed,
        deadline
            .is_some_and(|d| Instant::now() >= d)
            .then_some(AxIpcStop::Timeout),
    )
}

/// [`flush_pending_web_updates`] for the window holding `element`.
///
/// # Safety
///
/// `element` must be a valid `AXUIElementRef` of `pid`.
pub unsafe fn flush_pending_web_updates_for_element(pid: i32, element: AXUIElementRef) -> bool {
    chromium_web_process(pid)
        && copy_element_attr(element, "AXWindow")
            .is_some_and(|window| flush_pending_web_updates(pid, *window))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    fn drive(script: Vec<WebContent>) -> (bool, Vec<String>) {
        let log = RefCell::new(Vec::new());
        let mut remaining = script.into_iter();
        let materialized = await_web_content(
            || {
                let next = remaining.next().unwrap_or(WebContent::Absent);
                log.borrow_mut().push(format!("probe:{next:?}"));
                next
            },
            || log.borrow_mut().push("reassert".to_string()),
            |seconds| log.borrow_mut().push(format!("settle:{seconds}")),
        );
        (materialized, log.into_inner())
    }

    #[test]
    fn a_busy_run_loop_bounds_pumps_and_still_waits_the_whole_interval() {
        let pumps = Cell::new(0u32);
        let started = Instant::now();
        pump_bounded(0.2, |_| pumps.set(pumps.get() + 1));
        assert!(
            pumps.get() <= RUN_LOOP_PUMPS_PER_POLL,
            "a poll interval must not re-enter the run loop unboundedly: {} pumps",
            pumps.get()
        );
        assert!(
            started.elapsed() >= Duration::from_secs_f64(0.2),
            "a poll interval must not return early: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn start_stamp_reads_the_current_process_and_rejects_dead_pids() {
        let own = process_start_stamp(std::process::id() as i32);
        assert!(own.is_some(), "own process start time must be readable");
        assert_eq!(live_process_start_stamp(std::process::id() as i32), own);
        // Pid 0 is the kernel idle task; proc info for it is not readable from
        // user space, so lifetime keying must fail closed (None).
        assert_eq!(process_start_stamp(0), None);
        assert_eq!(live_process_start_stamp(0), None);
        assert_eq!(live_process_start_stamp(-1), None);

        // Zombie status must be rejected even if `proc_pidinfo` returns a struct.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        info.pbi_start_tvsec = 123;
        info.pbi_start_tvusec = 456;
        info.pbi_status = libc::SZOMB;
        assert_eq!(live_start_stamp_from_bsdinfo(&info), None);
        info.pbi_status = libc::SRUN;
        assert_eq!(live_start_stamp_from_bsdinfo(&info), Some((123, 456)));
    }

    #[test]
    fn distinct_lifetimes_do_not_alias() {
        // Two different processes must not produce identical (pid, stamp)
        // cache keys. Use launchd (pid 1) vs our own process.
        let own_pid = std::process::id() as i32;
        let own = process_start_stamp(own_pid);
        let launchd = process_start_stamp(1);
        if let (Some(own), Some(launchd)) = (own, launchd) {
            assert_ne!(
                (own_pid, own),
                (1, launchd),
                "cache keys must differ across processes"
            );
        }
    }

    #[test]
    fn only_the_opted_in_process_lifetime_gets_web_flushes() {
        let now = Instant::now();
        let launch = (100, 10);
        for wait in [
            Wait::Complete,
            Wait::TimedOut {
                attempts: 1,
                attempted_at: now,
            },
        ] {
            let cached = ProcessEnablement {
                stamp: launch,
                wait,
            };
            assert!(opted_in(Some(&cached), Some(launch)));
            assert!(
                !opted_in(Some(&cached), Some((101, 20))),
                "a relaunched process at a recycled pid is unknown"
            );
            assert!(
                !opted_in(Some(&cached), None),
                "unreadable lifetime fails closed"
            );
        }
        assert!(
            !opted_in(None, Some(launch)),
            "a process that never accepted the opt-in (native app) gets no flush"
        );
        let native = ProcessEnablement {
            stamp: launch,
            wait: Wait::NotNeeded,
        };
        assert!(
            !opted_in(Some(&native), Some(launch)),
            "a native app that needed no opt-in gets no flush"
        );
        assert_eq!(
            next_attempt(Some(&native), Some(launch), now + Duration::from_secs(3600)),
            Attempt::Skip,
            "a native app is classified once per process lifetime"
        );
        let refused = ProcessEnablement {
            stamp: launch,
            wait: Wait::Refused {
                prior_timeouts: 0,
                attempted_at: now,
            },
        };
        assert!(
            !opted_in(Some(&refused), Some(launch)),
            "a process that refused the opt-in gets no flush"
        );
    }

    #[test]
    fn the_flush_hit_test_lands_inside_the_visible_part_of_the_web_area() {
        // Web area fully inside the window: its middle.
        assert_eq!(
            hit_test_point(
                [100.0, 100.0, 200.0, 100.0],
                Some([0.0, 0.0, 1000.0, 800.0])
            ),
            (200.0, 150.0)
        );
        // Web area running past the window's right edge: middle of the overlap.
        assert_eq!(
            hit_test_point(
                [40.0, 60.0, 1120.0, 600.0],
                Some([40.0, 30.0, 960.0, 640.0])
            ),
            (520.0, 360.0)
        );
        // No window frame, or no overlap: the web area's own middle.
        assert_eq!(hit_test_point([0.0, 0.0, 10.0, 20.0], None), (5.0, 10.0));
        assert_eq!(
            hit_test_point([0.0, 0.0, 10.0, 20.0], Some([50.0, 50.0, 10.0, 10.0])),
            (5.0, 10.0)
        );
    }

    #[test]
    fn cache_hit_requires_the_same_readable_process_lifetime() {
        let now = Instant::now();
        let first_launch = (100, 10);
        let relaunched = (101, 20);
        let cached = ProcessEnablement {
            stamp: first_launch,
            wait: Wait::Complete,
        };

        assert_eq!(
            next_attempt(Some(&cached), Some(first_launch), now),
            Attempt::Skip
        );
        assert_eq!(
            next_attempt(Some(&cached), Some(relaunched), now),
            Attempt::Run { prior_timeouts: 0 },
            "a relaunched process must not inherit the prior enablement cache entry"
        );
        assert_eq!(
            next_attempt(Some(&cached), None, now),
            Attempt::Run { prior_timeouts: 0 }
        );
        assert_eq!(
            next_attempt(None, Some(first_launch), now),
            Attempt::Run { prior_timeouts: 0 }
        );
    }

    #[test]
    fn chromium_opt_ins_wait_for_web_content_and_others_do_not() {
        let now = Instant::now();
        for (opt_in, may_reassert) in [
            (AccessibilityOptIn::EnhancedUserInterface, true),
            (AccessibilityOptIn::ManualAccessibility, true),
            (AccessibilityOptIn::Deferred, false),
        ] {
            let polls = Cell::new(0u32);
            let ready = wait_outcome(opt_in, 0, now, |reassert| {
                polls.set(polls.get() + 1);
                assert_eq!(
                    reassert, may_reassert,
                    "{opt_in:?}: writing a deferred opt-in again restarts Chrome's countdown"
                );
                TreeWait::Materialized
            });
            assert_eq!(ready, Some(Wait::Complete));
            assert_eq!(polls.get(), 1, "{opt_in:?} must wait for the web tree");
            assert_eq!(
                wait_outcome(opt_in, 1, now, |_| TreeWait::Exhausted),
                Some(Wait::TimedOut {
                    attempts: 2,
                    attempted_at: now
                }),
                "{opt_in:?}: a tree that never appears is a timeout, not Complete"
            );
            assert_eq!(
                wait_outcome(opt_in, 1, now, |_| TreeWait::CutShort),
                Some(Wait::Interrupted { prior_timeouts: 1 }),
                "{opt_in:?}: a wait the caller cut short is not a timeout of the app"
            );
        }
        let polls = Cell::new(0u32);
        assert_eq!(
            wait_outcome(AccessibilityOptIn::NotNeeded, 0, now, |_| {
                polls.set(polls.get() + 1);
                TreeWait::Exhausted
            }),
            Some(Wait::NotNeeded),
            "a native app needs no enablement"
        );
        assert_eq!(
            wait_outcome(AccessibilityOptIn::NotAccepted, 0, now, |_| {
                polls.set(polls.get() + 1);
                TreeWait::Exhausted
            }),
            None
        );
        assert_eq!(polls.get(), 0, "native apps must not pay the wait");
    }

    #[test]
    fn a_refused_opt_in_is_not_repeated_until_chrome_had_time_to_act_on_it() {
        let now = Instant::now();
        let stamp = (100, 10);
        let backoff = Duration::from_secs_f64(REFUSED_RETRY_BACKOFF_SECONDS);
        let polls = Cell::new(0u32);
        let wait = wait_outcome(AccessibilityOptIn::Refused, 1, now, |_| {
            polls.set(polls.get() + 1);
            TreeWait::Exhausted
        });
        assert_eq!(polls.get(), 0, "a refusal must not pay the wait");

        let refused = ProcessEnablement {
            stamp,
            wait: wait.expect("a refusal must be cached"),
        };
        assert_eq!(
            next_attempt(Some(&refused), Some(stamp), now + backoff / 2),
            Attempt::Skip,
            "a repeated request restarts Chrome's countdown, so its web tree never appears"
        );
        assert_eq!(
            next_attempt(Some(&refused), Some(stamp), now + backoff),
            Attempt::Run { prior_timeouts: 1 },
            "a refusal must keep the timeouts already paid for this process"
        );
    }

    #[test]
    fn a_materialized_tree_is_cached_for_the_process_lifetime() {
        let now = Instant::now();
        let stamp = (100, 10);

        let wait = wait_outcome(AccessibilityOptIn::ManualAccessibility, 0, now, |_| {
            TreeWait::Materialized
        });
        assert_eq!(wait, Some(Wait::Complete));

        let cached = ProcessEnablement {
            stamp,
            wait: wait.unwrap(),
        };
        assert_eq!(
            next_attempt(Some(&cached), Some(stamp), now + Duration::from_secs(3600)),
            Attempt::Skip,
            "a materialized process must be enabled once per lifetime"
        );
    }

    #[test]
    fn a_timed_out_tree_is_retried_after_a_backoff_and_only_a_bounded_number_of_times() {
        let now = Instant::now();
        let stamp = (100, 10);
        let backoff = Duration::from_secs_f64(MATERIALIZE_RETRY_BACKOFF_SECONDS);

        let wait = wait_outcome(AccessibilityOptIn::ManualAccessibility, 0, now, |_| {
            TreeWait::Exhausted
        });
        assert_eq!(
            wait,
            Some(Wait::TimedOut {
                attempts: 1,
                attempted_at: now
            })
        );

        let timed_out = ProcessEnablement {
            stamp,
            wait: wait.unwrap(),
        };
        assert_eq!(
            next_attempt(Some(&timed_out), Some(stamp), now),
            Attempt::Check { reassert: false },
            "a timed-out process must not re-pay the wait on the next walk"
        );
        assert_eq!(
            next_attempt(Some(&timed_out), Some(stamp), now + backoff),
            Attempt::Run { prior_timeouts: 1 },
            "a timed-out process must be retried once the backoff elapsed"
        );
    }

    #[test]
    fn a_tree_that_appears_after_the_waits_ran_out_is_still_noticed() {
        // #7698: a fresh Chrome built its page tree only after the driver had
        // paid every blocking wait. Later reads must keep looking, without
        // waiting, and keep asking at the backoff cadence.
        let now = Instant::now();
        let stamp = (100, 10);
        let backoff = Duration::from_secs_f64(MATERIALIZE_RETRY_BACKOFF_SECONDS);
        let mut cached = ProcessEnablement {
            stamp,
            wait: Wait::TimedOut {
                attempts: MATERIALIZE_MAX_ATTEMPTS,
                attempted_at: now,
            },
        };
        assert!(pending(Some(&cached), Some(stamp)));

        let early = now + backoff / 2;
        assert_eq!(
            next_attempt(Some(&cached), Some(stamp), early),
            Attempt::Check { reassert: false }
        );
        cached.wait = check_outcome(WebContent::Absent, MATERIALIZE_MAX_ATTEMPTS, None, now);
        assert_eq!(
            cached.wait,
            Wait::TimedOut {
                attempts: MATERIALIZE_MAX_ATTEMPTS,
                attempted_at: now
            },
            "a look that asks nothing keeps the backoff running"
        );

        let due = now + backoff;
        assert_eq!(
            next_attempt(Some(&cached), Some(stamp), due),
            Attempt::Check { reassert: true },
            "the blocking wait is paid a bounded number of times per process lifetime"
        );
        cached.wait = check_outcome(WebContent::Absent, MATERIALIZE_MAX_ATTEMPTS, Some(due), now);
        assert_eq!(
            next_attempt(Some(&cached), Some(stamp), due + backoff / 2),
            Attempt::Check { reassert: false },
            "asking again restarts the backoff instead of asking on every read"
        );

        cached.wait = check_outcome(
            WebContent::Present { nodes: 12 },
            MATERIALIZE_MAX_ATTEMPTS,
            None,
            now,
        );
        assert_eq!(cached.wait, Wait::Complete);
        assert!(!pending(Some(&cached), Some(stamp)));
        assert_eq!(
            next_attempt(Some(&cached), Some(stamp), due + backoff * 10),
            Attempt::Skip,
            "once the page tree appears the process needs nothing more"
        );
    }

    /// #10314: the page tree of a window on another Space.
    #[test]
    fn page_content_found_by_a_read_ends_the_wait_for_it() {
        let pid = std::process::id() as i32;
        let timed_out = ProcessEnablement {
            stamp: process_start_stamp(pid).unwrap(),
            wait: Wait::TimedOut {
                attempts: 1,
                attempted_at: Instant::now(),
            },
        };
        let previous = ENABLEMENT_STATE.lock().unwrap().insert(pid, timed_out);
        assert!(web_content_pending(pid));
        web_content_seen(pid);
        assert!(!web_content_pending(pid));
        let mut state = ENABLEMENT_STATE.lock().unwrap();
        assert_eq!(state.remove(&pid).unwrap().wait, Wait::Complete);
        state.extend(previous.map(|previous| (pid, previous)));
    }

    #[test]
    fn only_a_timed_out_opt_in_of_this_lifetime_is_pending() {
        let now = Instant::now();
        let stamp = (100, 10);
        let timed_out = ProcessEnablement {
            stamp,
            wait: Wait::TimedOut {
                attempts: 1,
                attempted_at: now,
            },
        };
        assert!(pending(Some(&timed_out), Some(stamp)));
        assert!(!pending(Some(&timed_out), Some((101, 20))));
        assert!(!pending(Some(&timed_out), None));
        assert!(!pending(None, Some(stamp)));
        for wait in [
            Wait::Complete,
            Wait::NotNeeded,
            Wait::Refused {
                prior_timeouts: 1,
                attempted_at: now,
            },
        ] {
            assert!(
                !pending(Some(&ProcessEnablement { stamp, wait }), Some(stamp)),
                "{wait:?} is not a page tree the driver is still waiting for"
            );
        }
    }

    #[test]
    fn an_already_materialized_tree_is_re_asserted_without_polling() {
        let (materialized, log) = drive(vec![
            WebContent::Present { nodes: 42 },
            WebContent::Present { nodes: 42 },
        ]);
        assert!(materialized);
        assert_eq!(
            log,
            vec![
                "probe:Present { nodes: 42 }".to_string(),
                "reassert".to_string(),
                format!("settle:{CHROMIUM_SETTLE_POLL_SECONDS}"),
                "probe:Present { nodes: 42 }".to_string(),
            ],
            "an already-stable AXWebArea exits after one 50ms check instead of sleeping 500ms"
        );
    }

    #[test]
    fn a_slow_tree_is_polled_then_re_asserted() {
        let (materialized, log) = drive(vec![
            WebContent::Absent,
            WebContent::Absent,
            WebContent::Present { nodes: 5 },
            WebContent::Present { nodes: 28 },
            WebContent::Present { nodes: 28 },
        ]);
        assert!(materialized);
        assert_eq!(
            log,
            vec![
                "probe:Absent".to_string(),
                format!("settle:{MATERIALIZE_POLL_SECONDS}"),
                "probe:Absent".to_string(),
                format!("settle:{MATERIALIZE_POLL_SECONDS}"),
                "probe:Present { nodes: 5 }".to_string(),
                "reassert".to_string(),
                format!("settle:{CHROMIUM_SETTLE_POLL_SECONDS}"),
                "probe:Present { nodes: 28 }".to_string(),
                format!("settle:{CHROMIUM_SETTLE_POLL_SECONDS}"),
                "probe:Present { nodes: 28 }".to_string(),
            ],
            "materialization and stabilization must be detected by polling, not a blind 500ms sleep"
        );
    }

    #[test]
    fn a_continuously_growing_tree_is_bounded_by_max_settle_budget() {
        let mut script = Vec::new();
        for n in 1..=20 {
            script.push(WebContent::Present { nodes: n });
        }
        let (materialized, log) = drive(script);
        assert!(materialized);
        let settles = log
            .iter()
            .filter(|e| *e == &format!("settle:{CHROMIUM_SETTLE_POLL_SECONDS}"))
            .count();
        assert_eq!(
            (settles as f64 * CHROMIUM_SETTLE_POLL_SECONDS * 1000.0).round(),
            (CHROMIUM_SETTLE_MAX_SECONDS * 1000.0).round()
        );
    }

    #[test]
    fn nothing_appearing_re_asserts_once_midway_and_gives_up_on_budget() {
        let (materialized, log) = drive(vec![]);
        assert!(!materialized, "a timeout must not claim enablement");

        let probes = log.iter().filter(|e| e.starts_with("probe")).count();
        let polls = log
            .iter()
            .filter(|e| *e == &format!("settle:{MATERIALIZE_POLL_SECONDS}"))
            .count();
        let reasserts = log.iter().filter(|e| *e == "reassert").count();
        assert_eq!(reasserts, 1, "exactly one mid-budget re-assertion");
        assert_eq!(probes, polls + 1, "every wait is followed by a probe");
        assert_eq!(
            polls as f64 * MATERIALIZE_POLL_SECONDS,
            MATERIALIZE_TIMEOUT_SECONDS,
            "the wait must be bounded by the materialization budget"
        );
        assert!(
            !log.iter()
                .any(|e| e == &format!("settle:{CHROMIUM_SETTLE_POLL_SECONDS}")),
            "no post-materialization settle when nothing materialized"
        );
    }

    #[test]
    fn non_chromium_app_skips_manual_accessibility_ipc() {
        let events = RefCell::new(Vec::new());
        let (opt_in, stop) = resolve_chromium_opt_in(
            || {
                events.borrow_mut().push("is_chromium");
                false
            },
            || {
                events.borrow_mut().push("enable");
                panic!("non-Chromium apps must not issue AXManualAccessibility IPCs");
            },
        );
        assert_eq!(*events.borrow(), vec!["is_chromium"]);
        assert_eq!(opt_in, AccessibilityOptIn::NotNeeded);
        assert_eq!(stop, None);
        assert_eq!(
            wait_outcome(opt_in, 0, Instant::now(), |_| {
                panic!("NotNeeded must not poll for web content")
            }),
            Some(Wait::NotNeeded)
        );

        let chromium_events = RefCell::new(Vec::new());
        let (opt_in, stop) = resolve_chromium_opt_in(
            || {
                chromium_events.borrow_mut().push("is_chromium");
                true
            },
            || {
                chromium_events.borrow_mut().push("enable");
                (AccessibilityOptIn::ManualAccessibility, None)
            },
        );
        assert_eq!(*chromium_events.borrow(), vec!["is_chromium", "enable"]);
        assert_eq!(opt_in, AccessibilityOptIn::ManualAccessibility);
        assert_eq!(stop, None);
    }

    #[test]
    fn await_web_content_until_stops_at_expired_deadline() {
        let now = Instant::now();
        let materialized = await_web_content_until(
            Some(now),
            || now,
            || panic!("expired deadline must not probe"),
            || panic!("expired deadline must not reassert"),
            |_| panic!("expired deadline must not sleep"),
        );
        assert!(!materialized);
    }

    #[test]
    fn web_content_wait_exhausting_deadline_records_timeout_and_requests_fresh_walk_budget() {
        let stamp = (100, 10);
        let budget = WEB_CONTENT_WAIT;

        // Case 1: polling sleeps across the entire WEB_CONTENT_WAIT deadline
        // without finding web content. Records Wait::TimedOut and returns
        // WebContentTimedOut so the walker refreshes the budget for native
        // controls, and the follow-up read takes the non-blocking Check path.
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let deadline = Some(t0 + budget);
        let enables = Cell::new(0u32);
        let settles = Cell::new(0u32);
        let (next_wait, outcome) = run_chromium_enablement(
            None,
            Some(stamp),
            deadline,
            WebContentWaitBudget::FullWindow,
            || clock.get(),
            || true,
            |_| {
                enables.set(enables.get() + 1);
                clock.set(clock.get() + Duration::from_millis(5));
                (AccessibilityOptIn::ManualAccessibility, None)
            },
            |_| (WebContent::Absent, None),
            |secs| {
                settles.set(settles.get() + 1);
                clock.set(clock.get() + Duration::from_secs_f64(secs));
            },
        );
        let expected_wait = Wait::TimedOut {
            attempts: 1,
            attempted_at: t0,
        };
        assert_eq!(next_wait, Some(expected_wait));
        assert_eq!(outcome, ChromiumEnablement::WebContentTimedOut);
        assert_eq!(enables.get(), 2, "the opt-in, then one re-assert midway");
        assert!(settles.get() >= 1);
        assert!(clock.get() >= t0 + budget);

        let cached = Some(ProcessEnablement {
            stamp,
            wait: expected_wait,
        });
        let check_probes = Cell::new(0u32);
        let (check_wait, check_outcome) = run_chromium_enablement(
            cached,
            Some(stamp),
            Some(clock.get() + budget),
            WebContentWaitBudget::FullWindow,
            || clock.get(),
            || panic!("cached TimedOut entry must not re-check is_chromium"),
            |_| panic!("Check before backoff must not reassert opt-in"),
            |_| {
                check_probes.set(check_probes.get() + 1);
                (WebContent::Absent, None)
            },
            |_| panic!("Check path must not sleep"),
        );
        assert_eq!(check_probes.get(), 1);
        assert_eq!(check_wait, Some(expected_wait));
        assert_eq!(check_outcome, ChromiumEnablement::Immediate);

        // Case 2: deadline expires mid-probe (AxIpcStop::Timeout). Still
        // records Wait::TimedOut and returns WebContentTimedOut without
        // issuing extra probes or sleeps.
        let t1 = Instant::now();
        let clock = Cell::new(t1);
        let probes = Cell::new(0u32);
        let (next_wait, outcome) = run_chromium_enablement(
            None,
            Some(stamp),
            Some(t1 + budget),
            WebContentWaitBudget::FullWindow,
            || clock.get(),
            || true,
            |_| (AccessibilityOptIn::ManualAccessibility, None),
            |_| {
                probes.set(probes.get() + 1);
                clock.set(t1 + budget + Duration::from_millis(5));
                (WebContent::Absent, Some(AxIpcStop::Timeout))
            },
            |_| panic!("must not sleep after probe hit the wait deadline"),
        );
        assert_eq!(probes.get(), 1);
        assert_eq!(
            next_wait,
            Some(Wait::TimedOut {
                attempts: 1,
                attempted_at: t1,
            })
        );
        assert_eq!(outcome, ChromiumEnablement::WebContentTimedOut);

        // Case 3: web content materializes, then the trailing settle probe
        // crosses the deadline with AxIpcStop::Timeout. Records Wait::Complete
        // and reports Waited so the walker still gets a fresh budget.
        let t2 = Instant::now();
        let clock = Cell::new(t2);
        let probes = Cell::new(0u32);
        let (next_wait, outcome) = run_chromium_enablement(
            None,
            Some(stamp),
            Some(t2 + budget),
            WebContentWaitBudget::FullWindow,
            || clock.get(),
            || true,
            |_| (AccessibilityOptIn::ManualAccessibility, None),
            |_| {
                let n = probes.get();
                probes.set(n + 1);
                if n == 0 {
                    clock.set(t2 + Duration::from_millis(900));
                    (WebContent::Present { nodes: 12 }, None)
                } else {
                    clock.set(t2 + budget + Duration::from_millis(2));
                    (WebContent::Absent, Some(AxIpcStop::Timeout))
                }
            },
            |secs| clock.set(clock.get() + Duration::from_secs_f64(secs)),
        );
        assert_eq!(next_wait, Some(Wait::Complete));
        assert_eq!(outcome, ChromiumEnablement::Waited);

        // Case 4: cached, non-Chromium, refused, and unaccepted paths return
        // Immediate so callers keep sharing their existing setup deadline.
        let complete = Some(ProcessEnablement {
            stamp,
            wait: Wait::Complete,
        });
        assert_eq!(
            run_chromium_enablement(
                complete,
                Some(stamp),
                Some(t2 + budget),
                WebContentWaitBudget::FullWindow,
                || t2,
                || panic!("cache hit must not check is_chromium"),
                |_| panic!("cache hit must not call enable"),
                |_| panic!("cache hit must not probe"),
                |_| panic!("cache hit must not settle"),
            ),
            (None, ChromiumEnablement::Immediate)
        );
        for (is_chromium, opt_in) in [
            (false, AccessibilityOptIn::NotNeeded),
            (true, AccessibilityOptIn::Refused),
            (true, AccessibilityOptIn::NotAccepted),
        ] {
            let (_, outcome) = run_chromium_enablement(
                None,
                Some(stamp),
                Some(t2 + budget),
                WebContentWaitBudget::FullWindow,
                || t2,
                || is_chromium,
                |_| (opt_in, None),
                |_| panic!("{opt_in:?} must not probe"),
                |_| panic!("{opt_in:?} must not settle"),
            );
            assert_eq!(outcome, ChromiumEnablement::Immediate, "{opt_in:?}");
        }
    }

    #[test]
    fn a_short_caller_budget_does_not_shorten_the_page_tree_wait() {
        let t0 = Instant::now();
        assert_eq!(web_content_wait_deadline(None, t0), None);
        assert_eq!(
            web_content_wait_deadline(Some(t0 + Duration::from_secs(1)), t0),
            Some(t0 + WEB_CONTENT_WAIT),
            "a 1 s walk budget still gives the page tree the whole wait"
        );
        let long = t0 + WEB_CONTENT_WAIT + Duration::from_secs(5);
        assert_eq!(web_content_wait_deadline(Some(long), t0), Some(long));

        // A cold browser that builds its page tree 2.5 s after the opt-in is
        // found by a read whose own budget is the 1 s default.
        let stamp = (100, 10);
        let clock = Cell::new(t0);
        let appears_at = t0 + Duration::from_millis(2_500);
        let (next_wait, outcome) = run_chromium_enablement(
            None,
            Some(stamp),
            Some(t0 + Duration::from_secs(1)),
            WebContentWaitBudget::FullWindow,
            || clock.get(),
            || true,
            |_| (AccessibilityOptIn::ManualAccessibility, None),
            |_| {
                if clock.get() >= appears_at {
                    (WebContent::Present { nodes: 40 }, None)
                } else {
                    (WebContent::Absent, None)
                }
            },
            |secs| clock.set(clock.get() + Duration::from_secs_f64(secs)),
        );
        assert_eq!(next_wait, Some(Wait::Complete));
        assert_eq!(outcome, ChromiumEnablement::Waited);
    }

    #[test]
    fn a_wait_cut_short_by_the_caller_waits_again_on_the_next_read() {
        // The background-facts probe has a 500 ms deadline it must not overrun.
        let stamp = (100, 10);
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let (next_wait, outcome) = run_chromium_enablement(
            None,
            Some(stamp),
            Some(t0 + Duration::from_millis(500)),
            WebContentWaitBudget::CallerDeadline,
            || clock.get(),
            || true,
            |_| (AccessibilityOptIn::ManualAccessibility, None),
            |_| (WebContent::Absent, None),
            |secs| clock.set(clock.get() + Duration::from_secs_f64(secs)),
        );
        let interrupted = Wait::Interrupted { prior_timeouts: 0 };
        assert_eq!(next_wait, Some(interrupted));
        assert_eq!(outcome, ChromiumEnablement::WebContentTimedOut);
        assert!(
            clock.get() <= t0 + Duration::from_millis(500),
            "a caller-bounded wait ends at the caller's deadline"
        );
        let cached = ProcessEnablement {
            stamp,
            wait: interrupted,
        };
        assert!(
            pending(Some(&cached), Some(stamp)),
            "page content is still pending"
        );
        assert!(
            opted_in(Some(&cached), Some(stamp)),
            "the opt-in was accepted"
        );
        assert_eq!(
            next_attempt(Some(&cached), Some(stamp), clock.get()),
            Attempt::Run { prior_timeouts: 0 },
            "the next read waits again at once, with no backoff"
        );

        // The next blocking read gets the whole window and finds the tree.
        let t1 = clock.get();
        let appears_at = t1 + Duration::from_secs(2);
        let (next_wait, outcome) = run_chromium_enablement(
            Some(cached),
            Some(stamp),
            Some(t1 + Duration::from_secs(1)),
            WebContentWaitBudget::FullWindow,
            || clock.get(),
            || true,
            |_| (AccessibilityOptIn::ManualAccessibility, None),
            |_| {
                if clock.get() >= appears_at {
                    (WebContent::Present { nodes: 40 }, None)
                } else {
                    (WebContent::Absent, None)
                }
            },
            |secs| clock.set(clock.get() + Duration::from_secs_f64(secs)),
        );
        assert_eq!(next_wait, Some(Wait::Complete));
        assert_eq!(outcome, ChromiumEnablement::Waited);
    }

    #[test]
    fn a_snapshot_of_a_cold_browser_never_blocks_and_leaves_the_full_wait_to_the_next_read() {
        // The trajectory recorder walks a freshly launched Edge window before
        // the agent has read it (release gate, standalone browser with remote
        // debugging off). Its state capture gives up after timeout_ms plus a
        // 1 s grace, so a 4 s page-tree wait here left the walk running past
        // that backstop and the next capture of the same app found it busy.
        let stamp = (100, 10);
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let enables = Cell::new(0u32);
        let probes = Cell::new(0u32);
        let (next_wait, outcome) = run_chromium_enablement(
            None,
            Some(stamp),
            Some(t0 + Duration::from_millis(1_000)),
            WebContentWaitBudget::Snapshot,
            || clock.get(),
            || true,
            |_| {
                enables.set(enables.get() + 1);
                (AccessibilityOptIn::ManualAccessibility, None)
            },
            |_| {
                probes.set(probes.get() + 1);
                (WebContent::Absent, None)
            },
            |_| panic!("a snapshot must not sleep for the page tree"),
        );
        assert_eq!(clock.get(), t0, "a snapshot spends no time waiting");
        assert_eq!(enables.get(), 1, "the opt-in is still sent");
        assert_eq!(probes.get(), 1, "the page tree is probed once");
        let interrupted = Wait::Interrupted { prior_timeouts: 0 };
        assert_eq!(next_wait, Some(interrupted));
        assert_eq!(outcome, ChromiumEnablement::WebContentTimedOut);
        let cached = ProcessEnablement {
            stamp,
            wait: interrupted,
        };
        assert_eq!(
            next_attempt(Some(&cached), Some(stamp), clock.get()),
            Attempt::Run { prior_timeouts: 0 },
            "a snapshot must not use up the next read's wait"
        );

        // The agent's own read still gets the whole WEB_CONTENT_WAIT under its
        // 1 s budget, and finds the long editor the page builds after 2 s.
        let appears_at = t0 + Duration::from_secs(2);
        let (next_wait, outcome) = run_chromium_enablement(
            Some(cached),
            Some(stamp),
            Some(t0 + Duration::from_secs(1)),
            WebContentWaitBudget::FullWindow,
            || clock.get(),
            || true,
            |_| (AccessibilityOptIn::ManualAccessibility, None),
            |_| {
                if clock.get() >= appears_at {
                    (WebContent::Present { nodes: 40 }, None)
                } else {
                    (WebContent::Absent, None)
                }
            },
            |secs| clock.set(clock.get() + Duration::from_secs_f64(secs)),
        );
        assert_eq!(next_wait, Some(Wait::Complete));
        assert_eq!(outcome, ChromiumEnablement::Waited);
        assert!(clock.get() >= appears_at);
    }

    #[test]
    fn a_snapshot_that_finds_the_page_tree_records_it_complete_without_settling() {
        let stamp = (100, 10);
        let t0 = Instant::now();
        let (next_wait, outcome) = run_chromium_enablement(
            None,
            Some(stamp),
            Some(t0 + Duration::from_millis(1_000)),
            WebContentWaitBudget::Snapshot,
            || t0,
            || true,
            |_| (AccessibilityOptIn::ManualAccessibility, None),
            |_| (WebContent::Present { nodes: 40 }, None),
            |_| panic!("a snapshot must not sleep for the page tree"),
        );
        assert_eq!(next_wait, Some(Wait::Complete));
        assert_eq!(outcome, ChromiumEnablement::Waited);
    }

    #[test]
    fn a_snapshot_stops_fail_closed_on_an_unresponsive_app() {
        let t0 = Instant::now();
        let (next_wait, outcome) = run_chromium_enablement(
            None,
            Some((100, 10)),
            Some(t0 + Duration::from_millis(1_000)),
            WebContentWaitBudget::Snapshot,
            || t0,
            || true,
            |_| (AccessibilityOptIn::ManualAccessibility, None),
            |_| (WebContent::Absent, Some(AxIpcStop::AppUnresponsive)),
            |_| panic!("a snapshot must not sleep for the page tree"),
        );
        assert_eq!(next_wait, None);
        assert_eq!(
            outcome,
            ChromiumEnablement::Stopped(AxIpcStop::AppUnresponsive)
        );
    }

    #[test]
    fn a_full_window_that_runs_out_is_a_timeout_even_when_the_clock_moved_before_it() {
        // The opt-in and the steps before it take time, so the wait starts
        // after `attempted_at`. A whole window that runs out must still be
        // Wait::TimedOut, never Wait::Interrupted, or every read would block
        // for WEB_CONTENT_WAIT again.
        let stamp = (100, 10);
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let caller_deadline = Some(t0 + Duration::from_millis(1_000));
        let probe_deadlines = RefCell::new(Vec::new());
        let (next_wait, outcome) = run_chromium_enablement(
            None,
            Some(stamp),
            caller_deadline,
            WebContentWaitBudget::FullWindow,
            || clock.get(),
            || {
                clock.set(clock.get() + Duration::from_nanos(1));
                true
            },
            |_| {
                clock.set(clock.get() + Duration::from_millis(3));
                (AccessibilityOptIn::ManualAccessibility, None)
            },
            |deadline| {
                probe_deadlines.borrow_mut().push(deadline);
                (WebContent::Absent, None)
            },
            |secs| clock.set(clock.get() + Duration::from_secs_f64(secs)),
        );
        let timed_out = Wait::TimedOut {
            attempts: 1,
            attempted_at: t0,
        };
        assert_eq!(next_wait, Some(timed_out));
        assert_eq!(outcome, ChromiumEnablement::WebContentTimedOut);
        let wait_started = t0 + Duration::from_nanos(1) + Duration::from_millis(3);
        assert!(clock.get() >= wait_started + WEB_CONTENT_WAIT);
        assert!(
            probe_deadlines
                .borrow()
                .iter()
                .all(|d| *d == Some(wait_started + WEB_CONTENT_WAIT)),
            "every probe in the wait uses the window measured from its start"
        );

        // The next read only checks, without waiting, until the backoff ends.
        let cached = ProcessEnablement {
            stamp,
            wait: timed_out,
        };
        assert_eq!(
            next_attempt(Some(&cached), Some(stamp), clock.get()),
            Attempt::Check { reassert: false }
        );
        let t1 = clock.get();
        let (check_wait, check_outcome) = run_chromium_enablement(
            Some(cached),
            Some(stamp),
            Some(t1 + Duration::from_millis(1_000)),
            WebContentWaitBudget::FullWindow,
            || clock.get(),
            || panic!("Check must not call is_chromium"),
            |_| panic!("Check before backoff must not reassert"),
            |_| (WebContent::Absent, None),
            |_| panic!("Check must not wait"),
        );
        assert_eq!(check_wait, Some(timed_out));
        assert_eq!(check_outcome, ChromiumEnablement::Immediate);
        assert_eq!(clock.get(), t1, "the follow-up read does not stall");
    }

    #[test]
    fn the_check_and_the_opt_in_stay_within_a_short_caller_deadline() {
        let stamp = (100, 10);
        let t0 = Instant::now();

        // A first read with a 200 ms budget: the opt-in gets the caller's
        // deadline; only the wait after it gets the full window.
        let clock = Cell::new(t0);
        let short = Some(t0 + Duration::from_millis(200));
        let enable_deadlines = RefCell::new(Vec::new());
        let probe_deadlines = RefCell::new(Vec::new());
        let _ = run_chromium_enablement(
            None,
            Some(stamp),
            short,
            WebContentWaitBudget::FullWindow,
            || clock.get(),
            || true,
            |deadline| {
                enable_deadlines.borrow_mut().push(deadline);
                clock.set(clock.get() + Duration::from_millis(50));
                (AccessibilityOptIn::ManualAccessibility, None)
            },
            |deadline| {
                probe_deadlines.borrow_mut().push(deadline);
                (WebContent::Absent, None)
            },
            |secs| clock.set(clock.get() + Duration::from_secs_f64(secs)),
        );
        let wait_deadline = Some(t0 + Duration::from_millis(50) + WEB_CONTENT_WAIT);
        let enables = enable_deadlines.borrow();
        assert_eq!(
            enables.first(),
            Some(&short),
            "the opt-in uses the caller deadline"
        );
        assert!(
            enables[1..].iter().all(|d| *d == wait_deadline),
            "re-asserts inside the wait use the wait deadline"
        );
        assert!(probe_deadlines.borrow().iter().all(|d| *d == wait_deadline));

        // A cached timeout: the non-blocking check and its re-assert after the
        // backoff use the caller's 1000 ms deadline, not a stretched one.
        let cached = Some(ProcessEnablement {
            stamp,
            wait: Wait::TimedOut {
                attempts: MATERIALIZE_MAX_ATTEMPTS,
                attempted_at: t0,
            },
        });
        let due = t0 + Duration::from_secs_f64(MATERIALIZE_RETRY_BACKOFF_SECONDS);
        assert_eq!(
            next_attempt(cached.as_ref(), Some(stamp), due),
            Attempt::Check { reassert: true }
        );
        let caller = Some(due + Duration::from_millis(1_000));
        let enable_deadlines = RefCell::new(Vec::new());
        let probe_deadlines = RefCell::new(Vec::new());
        let (_, outcome) = run_chromium_enablement(
            cached,
            Some(stamp),
            caller,
            WebContentWaitBudget::FullWindow,
            || due,
            || panic!("Check must not call is_chromium"),
            |deadline| {
                enable_deadlines.borrow_mut().push(deadline);
                (AccessibilityOptIn::ManualAccessibility, None)
            },
            |deadline| {
                probe_deadlines.borrow_mut().push(deadline);
                (WebContent::Absent, None)
            },
            |_| panic!("Check must not wait"),
        );
        assert_eq!(outcome, ChromiumEnablement::Immediate);
        assert_eq!(*probe_deadlines.borrow(), vec![caller]);
        assert_eq!(*enable_deadlines.borrow(), vec![caller]);
    }

    #[test]
    fn real_ax_ipc_stop_fails_closed_without_caching_wait() {
        let stamp = (100, 10);
        let budget = Duration::from_secs(1);
        let t0 = Instant::now();

        // Initial opt-in failure (either AppUnresponsive or Timeout) stops
        // immediately without probing, sleeping, or caching a wait state.
        for stop in [AxIpcStop::AppUnresponsive, AxIpcStop::Timeout] {
            assert_eq!(
                run_chromium_enablement(
                    None,
                    Some(stamp),
                    Some(t0 + budget),
                    WebContentWaitBudget::FullWindow,
                    || t0,
                    || true,
                    |_| (AccessibilityOptIn::NotAccepted, Some(stop)),
                    |_| panic!("initial {stop:?} must not probe"),
                    |_| panic!("initial {stop:?} must not settle"),
                ),
                (None, ChromiumEnablement::Stopped(stop)),
                "initial {stop:?}"
            );
        }

        // AppUnresponsive during web-content probe stops fail-closed with no
        // further probes, no sleeps, and no cached Wait.
        let probes = Cell::new(0u32);
        assert_eq!(
            run_chromium_enablement(
                None,
                Some(stamp),
                Some(t0 + budget),
                WebContentWaitBudget::FullWindow,
                || t0,
                || true,
                |_| (AccessibilityOptIn::ManualAccessibility, None),
                |_| {
                    probes.set(probes.get() + 1);
                    (WebContent::Absent, Some(AxIpcStop::AppUnresponsive))
                },
                |_| panic!("AppUnresponsive probe must not sleep"),
            ),
            (
                None,
                ChromiumEnablement::Stopped(AxIpcStop::AppUnresponsive)
            )
        );
        assert_eq!(probes.get(), 1);

        // AppUnresponsive during post-materialization reassert stops fail-closed
        // without caching Wait::Complete.
        let enables = Cell::new(0u32);
        assert_eq!(
            run_chromium_enablement(
                None,
                Some(stamp),
                Some(t0 + budget),
                WebContentWaitBudget::FullWindow,
                || t0,
                || true,
                |_| {
                    let n = enables.get();
                    enables.set(n + 1);
                    if n == 0 {
                        (AccessibilityOptIn::ManualAccessibility, None)
                    } else {
                        (
                            AccessibilityOptIn::NotAccepted,
                            Some(AxIpcStop::AppUnresponsive),
                        )
                    }
                },
                |_| (WebContent::Present { nodes: 8 }, None),
                |_| panic!("AppUnresponsive reassert must not sleep"),
            ),
            (
                None,
                ChromiumEnablement::Stopped(AxIpcStop::AppUnresponsive)
            )
        );

        // Non-blocking Check (both probe and reassert) stops fail-closed on
        // either AxIpcStop without modifying the cached entry.
        let cached = Some(ProcessEnablement {
            stamp,
            wait: Wait::TimedOut {
                attempts: MATERIALIZE_MAX_ATTEMPTS,
                attempted_at: t0,
            },
        });
        let due = t0 + Duration::from_secs_f64(MATERIALIZE_RETRY_BACKOFF_SECONDS);
        for stop in [AxIpcStop::AppUnresponsive, AxIpcStop::Timeout] {
            assert_eq!(
                run_chromium_enablement(
                    cached,
                    Some(stamp),
                    Some(t0 + budget),
                    WebContentWaitBudget::FullWindow,
                    || t0,
                    || panic!("Check must not call is_chromium"),
                    |_| panic!("Check probe stop must not call enable"),
                    |_| (WebContent::Absent, Some(stop)),
                    |_| panic!("Check must not sleep"),
                ),
                (None, ChromiumEnablement::Stopped(stop)),
                "Check probe {stop:?}"
            );
            assert_eq!(
                run_chromium_enablement(
                    cached,
                    Some(stamp),
                    Some(due + budget),
                    WebContentWaitBudget::FullWindow,
                    || due,
                    || panic!("Check must not call is_chromium"),
                    |_| (AccessibilityOptIn::NotAccepted, Some(stop)),
                    |_| (WebContent::Absent, None),
                    |_| panic!("Check must not sleep"),
                ),
                (None, ChromiumEnablement::Stopped(stop)),
                "Check reassert {stop:?}"
            );
        }
    }
}
