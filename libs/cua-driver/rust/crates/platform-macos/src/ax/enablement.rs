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
const MATERIALIZE_TIMEOUT_SECONDS: f64 = 4.0;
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

type ProcessStartStamp = (u64, u64);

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

/// Kernel start time of a process: `(pbi_start_tvsec, pbi_start_tvusec)`.
/// `None` when the process is gone or proc info is unreadable.
pub fn process_start_stamp(pid: i32) -> Option<ProcessStartStamp> {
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
        Some((info.pbi_start_tvsec, info.pbi_start_tvusec))
    }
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

fn wait_outcome(
    opt_in: AccessibilityOptIn,
    prior_timeouts: u32,
    attempted_at: Instant,
    await_tree: impl FnOnce(bool) -> bool,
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
            Some(if await_tree(reassert) {
                Wait::Complete
            } else {
                Wait::TimedOut {
                    attempts: prior_timeouts + 1,
                    attempted_at,
                }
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

/// # Safety
///
/// `app_element` must be a valid application `AXUIElementRef` for `pid`.
pub unsafe fn ensure_chromium_ax_enabled(pid: i32, app_element: AXUIElementRef) {
    let _ = ensure_chromium_ax_enabled_within(pid, app_element, None);
}

/// [`ensure_chromium_ax_enabled`] bounded by `deadline`. Checks
/// [`is_chromium_family`] before sending any `AXManualAccessibility` IPC and
/// returns any [`AxIpcStop`] immediately so callers do not cascade into
/// subsequent AX calls after a timeout or unresponsive application.
///
/// # Safety
///
/// `app_element` must be a valid application `AXUIElementRef` for `pid`.
pub(crate) unsafe fn ensure_chromium_ax_enabled_within(
    pid: i32,
    app_element: AXUIElementRef,
    deadline: Option<Instant>,
) -> Option<AxIpcStop> {
    let stamp = process_start_stamp(pid);
    let cached = ENABLEMENT_STATE
        .lock()
        .ok()
        .and_then(|state| state.get(&pid).copied());
    let attempted_at = Instant::now();
    let prior_timeouts = match next_attempt(cached.as_ref(), stamp, attempted_at) {
        Attempt::Skip => return None,
        Attempt::Run { prior_timeouts } => prior_timeouts,
        Attempt::Check { reassert } => {
            let (
                Some(stamp),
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
                return None;
            };
            let (content, probe_stop) = probe_web_content_within(app_element, deadline);
            if probe_stop.is_some() {
                return probe_stop;
            }
            let reasserted_at = if reassert && content == WebContent::Absent {
                let (_, stop) =
                    enable_chromium_accessibility_within(app_element, deadline, || true);
                if stop.is_some() {
                    return stop;
                }
                Some(attempted_at)
            } else {
                None
            };
            let wait = check_outcome(content, attempts, reasserted_at, cached_at);
            if let Ok(mut state) = ENABLEMENT_STATE.lock() {
                state.insert(pid, ProcessEnablement { stamp, wait });
            }
            return None;
        }
    };
    let (opt_in, initial_stop) = resolve_chromium_opt_in(
        || is_chromium_family(pid),
        || enable_chromium_accessibility_within(app_element, deadline, || true),
    );
    if initial_stop.is_some() {
        return initial_stop;
    }
    let ipc_stop = std::cell::Cell::new(None);
    let outcome = wait_outcome(opt_in, prior_timeouts, attempted_at, |reassert| {
        let materialized = std::cell::Cell::new(false);
        let _ = await_web_content_until(
            deadline,
            Instant::now,
            || {
                if ipc_stop.get().is_some() {
                    return WebContent::Absent;
                }
                let (content, stop) = probe_web_content_within(app_element, deadline);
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
                    let (_, stop) =
                        enable_chromium_accessibility_within(app_element, deadline, || true);
                    if stop.is_some() {
                        ipc_stop.set(stop);
                    }
                }
            },
            |secs| {
                if ipc_stop.get().is_none() {
                    pump_for(secs);
                }
            },
        );
        materialized.get() && ipc_stop.get() != Some(AxIpcStop::AppUnresponsive)
    });
    let ipc_stop = ipc_stop.get();
    if ipc_stop == Some(AxIpcStop::AppUnresponsive) {
        return ipc_stop;
    }
    if let (Some(stamp), Some(wait)) = (stamp, outcome) {
        if let Ok(mut state) = ENABLEMENT_STATE.lock() {
            state.insert(pid, ProcessEnablement { stamp, wait });
        }
    }
    ipc_stop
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
            if cached.stamp == observed && matches!(cached.wait, Wait::TimedOut { .. })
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
        // Pid 0 is the kernel idle task; proc info for it is not readable from
        // user space, so lifetime keying must fail closed (None).
        assert_eq!(process_start_stamp(0), None);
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
                true
            });
            assert_eq!(ready, Some(Wait::Complete));
            assert_eq!(polls.get(), 1, "{opt_in:?} must wait for the web tree");
            assert_eq!(
                wait_outcome(opt_in, 1, now, |_| false),
                Some(Wait::TimedOut {
                    attempts: 2,
                    attempted_at: now
                }),
                "{opt_in:?}: a tree that never appears is a timeout, not Complete"
            );
        }
        let polls = Cell::new(0u32);
        assert_eq!(
            wait_outcome(AccessibilityOptIn::NotNeeded, 0, now, |_| {
                polls.set(polls.get() + 1);
                false
            }),
            Some(Wait::NotNeeded),
            "a native app needs no enablement"
        );
        assert_eq!(
            wait_outcome(AccessibilityOptIn::NotAccepted, 0, now, |_| {
                polls.set(polls.get() + 1);
                false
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
            false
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

        let wait = wait_outcome(AccessibilityOptIn::ManualAccessibility, 0, now, |_| true);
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

        let wait = wait_outcome(AccessibilityOptIn::ManualAccessibility, 0, now, |_| false);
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
}
