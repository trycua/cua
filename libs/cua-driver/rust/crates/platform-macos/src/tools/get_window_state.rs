// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_contract::Platform;
use cua_driver_core::accessibility::Projection;
use cua_driver_core::observations::{FrameUpdate, Rows, WindowGeometry};
use cua_driver_core::os_backend::WindowImage;

#[cfg(test)]
use cua_driver_core::tool::Tool;
use cua_driver_core::{protocol::Content, protocol::ToolResult};

#[cfg(test)]
use std::sync::Arc;

#[cfg(test)]
use super::ToolState;

/// Slack past `timeout_ms` before the walk task is abandoned: one in-flight AX
/// call may still be waiting on its messaging timeout.
const AX_WALK_BACKSTOP_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Log a single timing line whenever `get_window_state` exceeds this duration
/// or any capture backend attempt did not succeed.
const SLOW_WINDOW_STATE_LOG_MS: u64 = 3_000;

/// Small outer grace past the unified capture deadline when awaiting the
/// prefetched capture task, covering subprocess poll jitter and scheduler lag.
const PREFETCH_WAIT_GRACE: std::time::Duration = std::time::Duration::from_millis(250);

/// Wall-clock ceiling for post-capture diagnostic and metadata reads
/// (`describe_window`, display-scale lookup, screen-lock check, popup-host
/// lookup, and advisory `background_input` facts). Bounds `get_window_state`
/// once the AX walk and capture deadline have finished so WindowServer or AX
/// contention cannot stall the reply indefinitely.
const POST_CAPTURE_PROBE_BUDGET: std::time::Duration = std::time::Duration::from_millis(500);

/// Maximum share of [`POST_CAPTURE_PROBE_BUDGET`] spent on the off-Space AX
/// remote-token probe when building advisory `background_input` facts without
/// a prior tree walk (matches `ax::bindings::REMOTE_TOKEN_PROBE_DEADLINE`).
const BACKGROUND_FACTS_REMOTE_TOKEN_CAP: std::time::Duration =
    std::time::Duration::from_millis(300);

/// Hard ceiling on a single cache-miss `preflight_window_owner` lookup.
/// Reuses the default `capture_timeout_ms` so a large caller-supplied timeout
/// cannot stall preflight indefinitely behind WindowServer.
const MAX_PREFLIGHT_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(cua_driver_core::tool_schema::CAPTURE_TIMEOUT_MS_DEFAULT);

fn preflight_timeout_budget(
    should_capture: bool,
    want_tree: bool,
    timeout_ms: u64,
    capture_timeout_ms: u64,
) -> std::time::Duration {
    let raw_ms = match (should_capture, want_tree) {
        (true, _) => capture_timeout_ms,
        (false, true) => timeout_ms,
        (false, false) => timeout_ms.min(capture_timeout_ms),
    };
    std::time::Duration::from_millis(raw_ms).min(MAX_PREFLIGHT_TIMEOUT)
}

type PreflightResult = crate::windows::PreflightWindowOwner;
type PreflightOutcome = Result<PreflightResult, String>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreflightError {
    TimedOut { busy: bool },
    Failed(String),
}

struct InFlightPreflight {
    key: (i32, u32),
    token: (u64, u64),
    rx: tokio::sync::watch::Receiver<Option<PreflightOutcome>>,
}

/// Single-flight gate for blocking cache-miss `preflight_window_owner` workers.
/// Keeps at most one dedicated thread blocked inside WindowServer so stalled
/// callers cannot pile up threads or starve Tokio's blocking pool, while
/// coalescing concurrent or retried callers for the same `(pid, window_id)`
/// onto the active lookup via a shared `watch` channel when no invalidation
/// occurred since that lookup started.
struct PreflightGate {
    state: std::sync::Mutex<Option<InFlightPreflight>>,
    idle_tx: tokio::sync::watch::Sender<u64>,
}

impl PreflightGate {
    fn new() -> Self {
        let (idle_tx, _idle_rx) = tokio::sync::watch::channel(0u64);
        Self {
            state: std::sync::Mutex::new(None),
            idle_tx,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<InFlightPreflight>> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn is_busy(&self) -> bool {
        self.lock().is_some()
    }
}

struct PreflightFlightGuard {
    gate: std::sync::Arc<PreflightGate>,
    tx: tokio::sync::watch::Sender<Option<PreflightOutcome>>,
    outcome: Option<PreflightOutcome>,
}

impl Drop for PreflightFlightGuard {
    fn drop(&mut self) {
        let outcome = self
            .outcome
            .take()
            .unwrap_or_else(|| Err("preflight worker exited without a result".into()));
        // Clear the active slot and bump `idle_tx` before publishing on `tx`
        // so waiters that wake on `tx` immediately see the gate open, while
        // already-attached coalesced waiters still receive `outcome` on their
        // cloned `watch::Receiver`.
        {
            let mut state = self.gate.lock();
            *state = None;
            self.gate.idle_tx.send_modify(|v| *v = v.wrapping_add(1));
        }
        let _ = self.tx.send(Some(outcome));
    }
}

enum PreflightWaitTarget {
    Coalesce(tokio::sync::watch::Receiver<Option<PreflightOutcome>>),
    Idle(tokio::sync::watch::Receiver<u64>),
}

fn preflight_gate() -> &'static std::sync::Arc<PreflightGate> {
    static GATE: std::sync::OnceLock<std::sync::Arc<PreflightGate>> = std::sync::OnceLock::new();
    GATE.get_or_init(|| std::sync::Arc::new(PreflightGate::new()))
}

async fn await_preflight_rx(
    rx: &mut tokio::sync::watch::Receiver<Option<PreflightOutcome>>,
    remaining: std::time::Duration,
    reused: bool,
) -> Result<(PreflightResult, bool), PreflightError> {
    match tokio::time::timeout(remaining, rx.wait_for(Option::is_some)).await {
        Ok(Ok(guard)) => match guard.as_ref().expect("wait_for ensured Some").clone() {
            Ok(result) => Ok((result, reused)),
            Err(message) => Err(PreflightError::Failed(message)),
        },
        Ok(Err(_)) => Err(PreflightError::Failed(
            "preflight worker exited without a result".into(),
        )),
        Err(_) => Err(PreflightError::TimedOut { busy: reused }),
    }
}

async fn run_preflight_with_gate<C, F, L>(
    gate: &std::sync::Arc<PreflightGate>,
    key: (i32, u32),
    budget: std::time::Duration,
    allow_coalesce: bool,
    try_cached: C,
    fence_token: F,
    live_lookup: L,
) -> Result<(PreflightResult, bool), PreflightError>
where
    C: Fn() -> Option<PreflightResult>,
    F: Fn() -> (u64, u64),
    L: FnOnce() -> PreflightResult + Send + 'static,
{
    if let Some(hit) = try_cached() {
        return Ok((hit, true));
    }
    if budget.is_zero() {
        return Err(PreflightError::TimedOut {
            busy: gate.is_busy(),
        });
    }
    let deadline = std::time::Instant::now() + budget;
    let mut waited_busy = false;
    loop {
        if let Some(hit) = try_cached() {
            return Ok((hit, true));
        }
        let Some(remaining) = remaining_until(deadline) else {
            return Err(PreflightError::TimedOut {
                busy: gate.is_busy() || waited_busy,
            });
        };
        let token = fence_token();
        let action = {
            let mut state = gate.lock();
            if let Some(flight) = state.as_ref() {
                if allow_coalesce && flight.key == key && flight.token == token {
                    Err(PreflightWaitTarget::Coalesce(flight.rx.clone()))
                } else {
                    Err(PreflightWaitTarget::Idle(gate.idle_tx.subscribe()))
                }
            } else {
                let (tx, rx) = tokio::sync::watch::channel::<Option<PreflightOutcome>>(None);
                *state = Some(InFlightPreflight {
                    key,
                    token,
                    rx: rx.clone(),
                });
                Ok((tx, rx))
            }
        };
        match action {
            Ok((tx, mut rx)) => {
                let guard = PreflightFlightGuard {
                    gate: std::sync::Arc::clone(gate),
                    tx,
                    outcome: None,
                };
                if let Err(error) = std::thread::Builder::new()
                    .name("cua-window-preflight".into())
                    .spawn(move || {
                        let mut guard = guard;
                        guard.outcome = Some(Ok(live_lookup()));
                    })
                {
                    return Err(PreflightError::Failed(format!(
                        "could not spawn preflight worker: {error}"
                    )));
                }
                return await_preflight_rx(&mut rx, remaining, false).await;
            }
            Err(PreflightWaitTarget::Coalesce(mut rx)) => {
                return await_preflight_rx(&mut rx, remaining, true).await;
            }
            Err(PreflightWaitTarget::Idle(mut idle_rx)) => {
                waited_busy = true;
                if tokio::time::timeout(remaining, idle_rx.changed())
                    .await
                    .is_err()
                {
                    if let Some(hit) = try_cached() {
                        return Ok((hit, true));
                    }
                    return Err(PreflightError::TimedOut { busy: true });
                }
            }
        }
    }
}

async fn preflight_window_owner_bounded(
    pid: i32,
    window_id: u32,
    budget: std::time::Duration,
) -> Result<(PreflightResult, bool), PreflightError> {
    run_preflight_with_gate(
        preflight_gate(),
        (pid, window_id),
        budget,
        true,
        move || crate::windows::try_cached_preflight_window_owner(pid, window_id),
        move || crate::windows::window_description_invalidation_token(window_id),
        move || crate::windows::preflight_window_owner_live(pid, window_id),
    )
    .await
}

async fn preflight_window_owner_live_bounded(
    pid: i32,
    window_id: u32,
    budget: std::time::Duration,
) -> Result<PreflightResult, PreflightError> {
    run_preflight_with_gate(
        preflight_gate(),
        (pid, window_id),
        budget,
        false,
        || None,
        move || crate::windows::window_description_invalidation_token(window_id),
        move || crate::windows::preflight_window_owner_live(pid, window_id),
    )
    .await
    .map(|(result, _)| result)
}

const PREFLIGHT_TIMEOUT_SUGGESTION: &str = "WindowServer is temporarily busy; retry \
    get_window_state shortly or call list_windows once it responds.";

fn preflight_timeout_error(
    pid: i32,
    window_id: u32,
    budget: std::time::Duration,
    preflight_ms: u64,
    busy: bool,
) -> ToolResult {
    let budget_ms = budget.as_millis().min(u128::from(u64::MAX)) as u64;
    let reason = if busy {
        format!(
            "WindowServer was still busy with an earlier window ownership lookup after \
             {budget_ms} ms"
        )
    } else {
        format!(
            "window ownership preflight for window_id {window_id} timed out waiting for \
             WindowServer after {budget_ms} ms"
        )
    };
    ToolResult::error(format!("{reason}. {PREFLIGHT_TIMEOUT_SUGGESTION}")).with_structured(
        serde_json::json!({
            "code": "windowserver_busy",
            "reason": "preflight_timed_out",
            "preflight_timed_out": true,
            "retryable": true,
            "pid": pid,
            "window_id": window_id,
            "budget_ms": budget_ms,
            "preflight_ms": preflight_ms,
            "worker_busy": busy,
            "suggestion": PREFLIGHT_TIMEOUT_SUGGESTION,
            "timings_ms": {
                "preflight": preflight_ms,
                "revalidation": 0,
                "total": preflight_ms,
            },
        }),
    )
}

#[allow(clippy::too_many_arguments)]
fn preflight_revalidation_timeout_error(
    pid: i32,
    window_id: u32,
    budget: std::time::Duration,
    preflight_ms: u64,
    revalidation_ms: u64,
    ax_launch_wait_ms: u64,
    ax_walk_ms: u64,
    total_ms: u64,
    busy: bool,
) -> ToolResult {
    let budget_ms = budget.as_millis().min(u128::from(u64::MAX)) as u64;
    let reason = if busy {
        format!(
            "WindowServer was still busy with an earlier window ownership lookup during \
             cached-preflight revalidation after {budget_ms} ms"
        )
    } else {
        format!(
            "window ownership revalidation for window_id {window_id} timed out waiting for \
             WindowServer after {budget_ms} ms"
        )
    };
    ToolResult::error(format!("{reason}. {PREFLIGHT_TIMEOUT_SUGGESTION}")).with_structured(
        serde_json::json!({
            "code": "windowserver_busy",
            "reason": "preflight_revalidation_timed_out",
            "preflight_revalidation_timed_out": true,
            "retryable": true,
            "pid": pid,
            "window_id": window_id,
            "budget_ms": budget_ms,
            "preflight_ms": preflight_ms,
            "revalidation_ms": revalidation_ms,
            "worker_busy": busy,
            "suggestion": PREFLIGHT_TIMEOUT_SUGGESTION,
            "timings_ms": {
                "preflight": preflight_ms,
                "revalidation": revalidation_ms,
                "ax_launch_wait": ax_launch_wait_ms,
                "ax_walk": ax_walk_ms,
                "total": total_ms,
            },
        }),
    )
}

/// Decision for reconciling preflight ownership against a post-capture live
/// `WindowDescription` lookup (typically reused from `outcome.verified_window`).
/// A confirmed foreign owner fails closed even when preflight ran live; missing
/// and timed-out lookups remain gated on `preflight_from_cache`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CachedOwnershipCheck {
    Continue,
    InvalidateAndRefuse(crate::ax::WindowScope),
    RevalidationTimedOut,
}

fn check_cached_ownership_with_live_lookup(
    pid: i32,
    preflight_from_cache: bool,
    want_tree: bool,
    scope_matched: bool,
    capture_succeeded: bool,
    live_lookup: &BoundedRead<Option<crate::windows::WindowDescription>>,
) -> CachedOwnershipCheck {
    match live_lookup {
        BoundedRead::Resolved(Some(info)) if info.pid != pid => {
            CachedOwnershipCheck::InvalidateAndRefuse(crate::ax::WindowScope::OwnerPidMismatch {
                owner_pid: info.pid,
                owner_app_name: info.app_name.clone(),
            })
        }
        _ if !preflight_from_cache => CachedOwnershipCheck::Continue,
        BoundedRead::Resolved(None) if !want_tree || !scope_matched => {
            CachedOwnershipCheck::InvalidateAndRefuse(crate::ax::WindowScope::NotFound)
        }
        // When capture succeeded without a verified window description (e.g. a
        // fallback backend) and the AX walk did not corroborate ownership, fail
        // closed on a timed-out live lookup rather than returning an unverified
        // screenshot. When capture itself failed, preserve the capture error.
        BoundedRead::TimedOut if !scope_matched && capture_succeeded => {
            CachedOwnershipCheck::RevalidationTimedOut
        }
        BoundedRead::Resolved(_) | BoundedRead::TimedOut => CachedOwnershipCheck::Continue,
    }
}

/// For tree-only reads (`should_capture == false`), revalidate an unresolved
/// cached-preflight AX scope only when `AXWindows` completed cleanly without
/// containing the window. If the walk stopped on timeout or unresponsiveness,
/// skip revalidation (no snapshot element tokens are stored).
fn should_revalidate_tree_only_ax_unresolved(
    walk_stop: Option<cua_driver_core::walk_budget::WalkStop>,
) -> bool {
    use cua_driver_core::walk_budget::WalkStop;
    !matches!(
        walk_stop,
        Some(WalkStop::Timeout | WalkStop::AppLookupTimeout | WalkStop::AppUnresponsive)
    )
}

/// Await a live preflight lookup concurrently with an optional speculative AX
/// tree walk, returning immediately if preflight fails or refuses ownership so
/// callers fail closed without waiting for the walk.
async fn await_preflight_and_walk<P, W, T>(
    preflight: P,
    walk: Option<W>,
    preflight_started: std::time::Instant,
    ax_started: std::time::Instant,
    is_preflight_refusal: impl Fn(&PreflightResult) -> bool,
) -> (
    Result<(PreflightResult, bool), PreflightError>,
    u64,
    Option<(T, u64)>,
)
where
    P: std::future::Future<Output = Result<(PreflightResult, bool), PreflightError>>,
    W: std::future::Future<Output = T>,
{
    let Some(walk) = walk else {
        let pre = preflight.await;
        return (pre, elapsed_ms(preflight_started), None);
    };
    tokio::pin!(preflight);
    tokio::pin!(walk);
    tokio::select! {
        pre = &mut preflight => {
            let pre_ms = elapsed_ms(preflight_started);
            let fail_fast = match &pre {
                Err(_) => true,
                Ok((res, _)) => is_preflight_refusal(res),
            };
            if fail_fast {
                return (pre, pre_ms, None);
            }
            let walked = walk.await;
            (pre, pre_ms, Some((walked, elapsed_ms(ax_started))))
        }
        walked = &mut walk => {
            let ax_ms = elapsed_ms(ax_started);
            let pre = preflight.await;
            (pre, elapsed_ms(preflight_started), Some((walked, ax_ms)))
        }
    }
}

/// Outcome of a deadline-bounded blocking probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoundedRead<T> {
    Resolved(T),
    TimedOut,
}

fn remaining_until(deadline: std::time::Instant) -> Option<std::time::Duration> {
    let left = deadline.saturating_duration_since(std::time::Instant::now());
    (!left.is_zero()).then_some(left)
}

/// Run `op` on Tokio's blocking pool with a strict wall-clock ceiling.
/// Returns [`BoundedRead::TimedOut`] without spawning when `budget` is zero,
/// and on timeout or blocking-task failure so callers fail closed/safely.
async fn run_bounded<T, F>(budget: std::time::Duration, op: F) -> BoundedRead<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    if budget.is_zero() {
        return BoundedRead::TimedOut;
    }
    match tokio::time::timeout(budget, tokio::task::spawn_blocking(op)).await {
        Ok(Ok(value)) => BoundedRead::Resolved(value),
        Ok(Err(error)) => {
            tracing::warn!("get_window_state bounded probe task failed: {error}");
            BoundedRead::TimedOut
        }
        Err(_) => BoundedRead::TimedOut,
    }
}

/// The AX walker's own caps, which bound the saved walk defaults.
pub(crate) const WALK_LIMITS: cua_driver_core::walk_defaults::WalkLimits =
    cua_driver_core::walk_defaults::WalkLimits {
        max_elements: crate::ax::tree::DEFAULT_MAX_ELEMENTS,
        max_depth: Some(crate::ax::tree::DEFAULT_MAX_DEPTH),
    };

struct WindowCapture {
    image: WindowImage,
    bytes: Vec<u8>,
    bounds: crate::windows::WindowBounds,
    scale: f64,
}

type CaptureTaskOutput = (
    Result<WindowCapture, super::px_frame::PxFrameError>,
    CaptureTrace,
    u64,
);

fn unwrap_capture_task(
    window_id: u32,
    res: Result<CaptureTaskOutput, tokio::task::JoinError>,
) -> CaptureTaskOutput {
    res.unwrap_or_else(|e| {
        (
            Err(super::px_frame::PxFrameError::CaptureUnavailable {
                window_id,
                reason: format!("screenshot task failed: {e}"),
            }),
            CaptureTrace::default(),
            0,
        )
    })
}

fn screenshot_error_code(error: &super::px_frame::PxFrameError) -> &'static str {
    match error {
        super::px_frame::PxFrameError::WindowNotFound { .. } => "px_window_not_found",
        super::px_frame::PxFrameError::CaptureUnavailable { .. } => "px_capture_unavailable",
        super::px_frame::PxFrameError::FrameMismatch { .. } => "px_frame_mismatch",
    }
}

fn screenshot_unavailable_note(
    error: Option<&super::px_frame::PxFrameError>,
    capture_timed_out: bool,
) -> String {
    let code = error.map_or("px_capture_unavailable", screenshot_error_code);
    format!(
        "Screenshot unavailable ({code}, capture_timed_out={capture_timed_out}); \
         accessibility tree is valid, pixel actions require a fresh screenshot."
    )
}

fn append_screenshot_unavailable_note(
    content: &mut Vec<Content>,
    should_capture: bool,
    screenshot_present: bool,
    screenshot_frame_error: Option<&super::px_frame::PxFrameError>,
    capture_timed_out: bool,
) {
    if should_capture && !screenshot_present {
        content.push(Content::text(screenshot_unavailable_note(
            screenshot_frame_error,
            capture_timed_out,
        )));
    }
}

fn frame_update(
    screenshot_resize_scale: Option<f64>,
    geometry: Option<WindowGeometry>,
    screenshot_frame_error: Option<&super::px_frame::PxFrameError>,
    capture_timed_out: bool,
) -> FrameUpdate {
    let failed = screenshot_frame_error.map(|error| {
        let timed_out = capture_timed_out
            && matches!(
                error,
                super::px_frame::PxFrameError::CaptureUnavailable { .. }
            );
        (screenshot_error_code(error), timed_out)
    });
    FrameUpdate::of_read(screenshot_resize_scale, failed, geometry)
}

fn record_screenshot_only_failure(
    view: &cua_driver_core::os_backend::WindowView,
    snapshots: &crate::ax::snapshot::Snapshots,
    target: (i32, u32),
    session_id: Option<&str>,
    error: &super::px_frame::PxFrameError,
    capture_timed_out: bool,
) -> cua_driver_core::observations::SnapshotUpdate {
    view.snapshot(
        snapshots,
        (target.0, u64::from(target.1)),
        session_id,
        Rows::Keep,
        frame_update(None, None, Some(error), capture_timed_out),
    )
}

/// Choose which row update to pass to `Observations` for `window_scope`.
/// `NotFound` and `OwnerPidMismatch` must already have been refused before
/// reaching snapshot storage. `AxUnresolved` retires stale AX element tokens
/// while the caller still passes `frame_input` through unmodified so a
/// WindowServer-verified screenshot remains usable for pixel actions (and a
/// failed capture records `capture_failed` instead of `no_screenshot`).
fn scoped_snapshot_rows(
    window_scope: Option<&crate::ax::WindowScope>,
    prepared_snapshot: Option<crate::ax::snapshot::AxSnapshot>,
) -> Rows<crate::ax::snapshot::AxSnapshot> {
    debug_assert!(matches!(
        window_scope,
        None | Some(crate::ax::WindowScope::Matched | crate::ax::WindowScope::AxUnresolved { .. })
    ));
    if window_scope.is_none_or(crate::ax::WindowScope::is_matched) {
        prepared_snapshot.into()
    } else {
        Rows::Retire
    }
}

/// Publish a verified PNG screenshot to the capture registry when the read and
/// its captured frame were recorded, even when `update.id` is `None` (such as
/// `WindowScope::AxUnresolved`, which retires stale AX tokens, or a
/// screenshot-only read without a prior tree). JPEG reads, observation-only
/// reads, reads discarded for ended sessions, and reads without a newly
/// captured frame mint no `capture_id`.
fn publish_window_capture(
    bindings: &super::capture_binding::MacCaptureBindings,
    call: &cua_driver_core::call::Call,
    target: (i32, u32),
    update: &cua_driver_core::observations::SnapshotUpdate,
    jpeg: bool,
    screenshot: Option<&mut WindowCapture>,
) -> Result<Option<String>, ToolResult> {
    if !(update.recorded && update.frame_captured) {
        return Ok(None);
    }
    let Some(shot) = screenshot.filter(|_| !jpeg) else {
        return Ok(None);
    };
    bindings
        .publish_window(
            call,
            target.0,
            target.1,
            std::mem::take(&mut shot.bytes),
            shot.image.size,
            shot.image.original,
        )
        .map(Some)
}

fn ax_walk_backstop_error_message(
    pid: i32,
    timeout_ms: u64,
    backstop: std::time::Duration,
) -> String {
    format!(
        "AX tree walk for pid={pid} did not return within {} s: an \
         accessibility call stopped answering past the {timeout_ms} ms \
         timeout_ms budget. Retry, or act by pixel (x,y) off a \
         screenshot-only get_window_state (include_accessibility_tree:false).",
        backstop.as_secs()
    )
}

/// Handle expiry of the outer AX tree-walk backstop. When a screenshot was
/// requested (`should_capture`), synthesize an empty `AppUnresponsive` /
/// `AxUnresolved` result and carry the error message forward so a valid
/// prefetched screenshot degrades cleanly instead of being discarded.
fn backstop_timeout_fallback(
    pid: i32,
    timeout_ms: u64,
    backstop: std::time::Duration,
    should_capture: bool,
) -> Result<(crate::ax::tree::TreeWalkResult, String), ToolResult> {
    let message = ax_walk_backstop_error_message(pid, timeout_ms, backstop);
    if !should_capture {
        return Err(ToolResult::error(message));
    }
    let outcome = cua_driver_core::walk_budget::WalkOutcome {
        timeout_ms,
        stop: Some(cua_driver_core::walk_budget::WalkStop::AppUnresponsive),
        nodes_visited: 0,
        nodes_pending: 0,
        elapsed_ms: backstop.as_millis().min(u128::from(u64::MAX)) as u64,
    };
    let scope = Some(crate::ax::WindowScope::AxUnresolved {
        ax_window_count: 0,
        ax_windows_error: Some(crate::ax::bindings::kAXErrorCannotComplete),
    });
    Ok((
        crate::ax::tree::TreeWalkResult::empty(outcome, scope, 0),
        message,
    ))
}

fn finish_backstop_without_screenshot(
    view: &cua_driver_core::os_backend::WindowView,
    snapshots: &crate::ax::snapshot::Snapshots,
    target: (i32, u32),
    session_id: Option<&str>,
    screenshot_frame_error: Option<&super::px_frame::PxFrameError>,
    capture_timed_out: bool,
    message: String,
) -> ToolResult {
    if let Some(error) = screenshot_frame_error {
        view.snapshot(
            snapshots,
            (target.0, u64::from(target.1)),
            session_id,
            Rows::Retire,
            frame_update(None, None, Some(error), capture_timed_out),
        );
    }
    ToolResult::error(message)
}

fn apply_screenshot_frame_error(
    structured: &mut serde_json::Value,
    error: &super::px_frame::PxFrameError,
) {
    structured["screenshot_frame_valid"] = serde_json::json!(false);
    structured["screenshot_error"] = super::px_frame::error_structured(error);
}

/// Start `capture` on a blocking thread now, so it overlaps the AX walk of a
/// read that wants both. `None` when nothing would overlap: no screenshot is
/// wanted, or no tree is walked (the caller then captures in its own turn).
fn prefetch_capture<T: Send + 'static>(
    should_capture: bool,
    want_tree: bool,
    capture: impl FnOnce() -> T + Send + 'static,
) -> Option<tokio::task::JoinHandle<T>> {
    (should_capture && want_tree).then(|| tokio::task::spawn_blocking(capture))
}

#[derive(Debug, Clone, Default)]
struct CaptureTrace {
    backend: Option<crate::capture::CaptureBackend>,
    timed_out: bool,
    elapsed_ms: u64,
    attempts: Vec<crate::capture::CaptureAttempt>,
}

impl CaptureTrace {
    fn from_outcome(outcome: &crate::capture::WindowCaptureOutcome) -> Self {
        Self {
            backend: outcome.backend,
            timed_out: outcome.timed_out,
            elapsed_ms: outcome.elapsed_ms,
            attempts: outcome.attempts.clone(),
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize)]
struct WindowStateTimings {
    preflight: u64,
    revalidation: u64,
    ax_launch_wait: u64,
    ax_walk: u64,
    capture_total: u64,
    capture_attempts: Vec<crate::capture::CaptureAttempt>,
    encode: u64,
    total: u64,
}

fn elapsed_ms(started: std::time::Instant) -> u64 {
    started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

fn publish_capture_timings(
    structured: &mut serde_json::Value,
    timings: &WindowStateTimings,
    capture_backend: Option<crate::capture::CaptureBackend>,
    capture_attempted: bool,
    capture_timed_out: bool,
) {
    structured["timings_ms"] = serde_json::json!(timings);
    if let Some(backend) = capture_backend {
        structured["capture_backend"] = serde_json::json!(backend);
    }
    if capture_attempted {
        structured["capture_timed_out"] = serde_json::json!(capture_timed_out);
    }
}

fn should_log_window_state_timings(timings: &WindowStateTimings) -> bool {
    timings.total > SLOW_WINDOW_STATE_LOG_MS
        || timings
            .capture_attempts
            .iter()
            .any(|attempt| attempt.outcome != crate::capture::CaptureAttemptOutcome::Ok)
}

fn format_attempts_summary(attempts: &[crate::capture::CaptureAttempt]) -> String {
    attempts
        .iter()
        .map(|attempt| {
            let retake = if attempt.retake { "(retake)" } else { "" };
            format!(
                "{:?}{retake}:{:?}:{}ms",
                attempt.backend, attempt.outcome, attempt.ms
            )
        })
        .collect::<Vec<_>>()
        .join(",")
}

type VerifiedFrame = (crate::capture::CapturedImage, u32, u32, f64);
type VerifiedCaptureResult = (
    Result<VerifiedFrame, super::px_frame::PxFrameError>,
    CaptureTrace,
);

/// Validate a prefetched capture against `bounds` and retake at most once,
/// strictly when the image dimensions mismatch `bounds` and `deadline` still
/// has remaining budget. A failed or timed-out prefetch is final for this call.
fn verified_capture(
    window_id: u32,
    prefetched: Option<crate::capture::WindowCaptureOutcome>,
    bounds: &crate::windows::WindowBounds,
    deadline: std::time::Instant,
    capture: impl FnOnce(std::time::Instant) -> crate::capture::WindowCaptureOutcome,
) -> VerifiedCaptureResult {
    use super::px_frame::{validate_capture_frame, PxFrameError};
    let validate = |raw: anyhow::Result<crate::capture::CapturedImage>, native_size| {
        let (raw, w, h) = (|| -> anyhow::Result<_> {
            let raw = raw?;
            let (w, h) = crate::capture::native_dimensions(&raw, native_size)?;
            Ok((raw, w, h))
        })()
        .map_err(|e| PxFrameError::CaptureUnavailable {
            window_id,
            reason: e.to_string(),
        })?;
        let scale = validate_capture_frame(window_id, bounds, w, h)?;
        Ok((raw, w, h, scale))
    };
    if let Some(first) = prefetched {
        let mut trace = CaptureTrace {
            backend: first.backend,
            timed_out: first.timed_out,
            elapsed_ms: first.elapsed_ms,
            attempts: first.attempts,
        };
        return match validate(first.result, first.native_size) {
            Ok(frame) => (Ok(frame), trace),
            Err(
                e @ (PxFrameError::WindowNotFound { .. } | PxFrameError::CaptureUnavailable { .. }),
            ) => {
                trace.backend = None;
                (Err(e), trace)
            }
            Err(PxFrameError::FrameMismatch {
                bounds_width,
                bounds_height,
                capture_width,
                capture_height,
                ..
            }) => {
                if crate::capture::remaining_budget(deadline).is_none() {
                    trace.backend = None;
                    trace.timed_out = true;
                    return (
                        Err(PxFrameError::CaptureUnavailable {
                            window_id,
                            reason: format!(
                                "capture deadline expired before retaking mismatched frame \
                                 ({capture_width}x{capture_height} vs \
                                 {bounds_width:.0}x{bounds_height:.0} pt)"
                            ),
                        }),
                        trace,
                    );
                }
                let retake = capture(deadline);
                trace.elapsed_ms = trace.elapsed_ms.saturating_add(retake.elapsed_ms);
                trace.timed_out = retake.timed_out;
                trace
                    .attempts
                    .extend(retake.attempts.into_iter().map(|mut attempt| {
                        attempt.retake = true;
                        attempt
                    }));
                match validate(retake.result, retake.native_size) {
                    Ok(frame) => {
                        trace.backend = retake.backend;
                        (Ok(frame), trace)
                    }
                    Err(err) => {
                        trace.backend = None;
                        (Err(err), trace)
                    }
                }
            }
        };
    }
    let first = capture(deadline);
    let mut trace = CaptureTrace {
        backend: first.backend,
        timed_out: first.timed_out,
        elapsed_ms: first.elapsed_ms,
        attempts: first.attempts,
    };
    match validate(first.result, first.native_size) {
        Ok(frame) => (Ok(frame), trace),
        Err(err) => {
            trace.backend = None;
            (Err(err), trace)
        }
    }
}

/// Chromium stops painting and stops updating its accessibility tree while its
/// window is not visible, which includes sitting on another Space (CUA-1351,
/// cdb-v2-40: a click delivered off-Space only showed once the Space was shown).
/// Other apps that draw with their own renderer stop painting too; their
/// accessibility tree is the better signal but can lag as well (an Electron
/// app throttles it like Chromium). AppKit windows keep drawing, so they get
/// no note.
fn off_space_staleness_note(
    on_current_space: Option<bool>,
    chromium: bool,
    own_renderer: bool,
) -> Option<&'static str> {
    if on_current_space != Some(false) {
        return None;
    }
    if chromium {
        return Some(
            "This browser window is on another Space. Chromium pauses painting and \
             accessibility updates while its window is not visible, so this screenshot \
             and tree can show an older state. Actions are still delivered: confirm \
             their effect after the window is shown, not from this read.",
        );
    }
    own_renderer.then_some(
        "This window is on another Space and its app bundles a renderer that can pause \
         painting while hidden, so this screenshot may show an older state; the \
         accessibility tree is the better \
         signal but can lag too, so confirm an action's effect in a later read or after \
         the window is shown.",
    )
}

/// A Chromium or Electron app that accepted the accessibility opt-in but has
/// not built its page tree yet shows browser chrome only. A freshly launched
/// Chrome can take over a minute (#7698); say so instead of returning a
/// chrome-only tree with no explanation. Only a read that walked the tree and
/// found no page content gets the note.
fn web_content_pending_note(
    tree: Option<&[crate::ax::tree::AXNode]>,
    pending: bool,
) -> Option<&'static str> {
    (pending && !tree?.iter().any(crate::ax::tree::AXNode::is_page_content)).then_some(
        "This app has not exposed its page content to accessibility yet, so the tree \
         holds browser chrome only (toolbar, address bar, menus). The driver asked it \
         to build the page tree and checks again on every read; a freshly launched \
         browser can take over a minute. To get page content at once, relaunch the \
         app with --force-renderer-accessibility.",
    )
}

/// Bundled frameworks of apps that draw with their own renderer, which can stop
/// painting while the window is not visible: ANGLE (Chromium-based apps,
/// WeChat), Electron, CEF and Qt.
const OWN_RENDERER_FRAMEWORKS: &[&str] = &[
    "Chromium Embedded Framework.framework",
    "Electron Framework.framework",
    "QtGui.framework",
    "libEGL.dylib",
];

fn bundles_own_renderer<'a>(frameworks: impl IntoIterator<Item = &'a str>) -> bool {
    frameworks
        .into_iter()
        .any(|name| OWN_RENDERER_FRAMEWORKS.contains(&name))
}

fn own_renderer_app(pid: i32) -> bool {
    let Some(bundle) = crate::apps::bundle_path_for_pid(pid) else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(bundle.join("Contents/Frameworks")) else {
        return false;
    };
    let names: Vec<String> = entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    bundles_own_renderer(names.iter().map(String::as_str))
}

fn chromium_browser_window(pid: i32) -> bool {
    let identity = format!(
        "{} {}",
        crate::apps::get_app_name_for_pid(pid).unwrap_or_default(),
        crate::apps::bundle_id_for_pid(pid).unwrap_or_default()
    )
    .to_ascii_lowercase();
    identity
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|token| {
            matches!(
                token,
                "chrome"
                    | "chromium"
                    | "brave"
                    | "edge"
                    | "vivaldi"
                    | "opera"
                    | "arc"
                    | "thorium"
                    | "iridium"
                    | "yandex"
                    | "helium"
            )
        })
}

/// Reuse the post-capture `WindowDescription` already verified by the capture
/// backend when available; otherwise run `lookup`.
async fn post_capture_window_description<F, Fut>(
    window_id: u32,
    prefetched: Option<&crate::capture::WindowCaptureOutcome>,
    lookup: F,
) -> (BoundedRead<Option<crate::windows::WindowDescription>>, u64)
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = BoundedRead<Option<crate::windows::WindowDescription>>>,
{
    if let Some(desc) = prefetched
        .filter(|outcome| outcome.result.is_ok())
        .and_then(|outcome| outcome.verified_window.as_ref())
        .filter(|desc| desc.window_id == window_id)
    {
        return (BoundedRead::Resolved(Some(desc.clone())), 0);
    }
    let started = std::time::Instant::now();
    let described = lookup().await;
    (described, elapsed_ms(started))
}

/// Validate the bounded `describe_window` result before verifying a screenshot.
///
/// A missing or zero-area window keeps `WindowNotFound` so callers do not bump
/// `capture_timeout_ms` for a closed window. A lookup timeout never claims the
/// window disappeared: if a prefetched capture already failed, its error and
/// trace are preserved; if a prefetched capture succeeded and `preflight` holds
/// valid bounds for `window_id`, validate the captured pixel dimensions at
/// `1x`/`2x` scale against `preflight.bounds` rather than discarding a valid
/// frame (returning `FrameMismatch` if they disagree); otherwise capture fails
/// closed with `CaptureUnavailable` and `timed_out = true`.
fn resolve_capture_bounds(
    window_id: u32,
    described: BoundedRead<Option<&crate::windows::WindowBounds>>,
    prefetched: Option<&crate::capture::WindowCaptureOutcome>,
    preflight: Option<&crate::windows::WindowDescription>,
    bounds_budget: std::time::Duration,
    lookup_elapsed_ms: u64,
) -> Result<crate::windows::WindowBounds, (super::px_frame::PxFrameError, CaptureTrace)> {
    match described {
        BoundedRead::Resolved(Some(bounds)) if bounds.width > 0.0 && bounds.height > 0.0 => {
            Ok(bounds.clone())
        }
        BoundedRead::Resolved(_) => {
            let trace = prefetched
                .map(CaptureTrace::from_outcome)
                .unwrap_or_default();
            Err((
                super::px_frame::PxFrameError::WindowNotFound { window_id },
                trace,
            ))
        }
        BoundedRead::TimedOut => {
            if let Some(outcome) = prefetched {
                let mut trace = CaptureTrace::from_outcome(outcome);
                trace.backend = None;
                match &outcome.result {
                    Err(err) => {
                        return Err((
                            super::px_frame::PxFrameError::CaptureUnavailable {
                                window_id,
                                reason: err.to_string(),
                            },
                            trace,
                        ));
                    }
                    Ok(image) => {
                        if let Some(pre) = preflight.filter(|pre| {
                            pre.window_id == window_id
                                && pre.bounds.width > 0.0
                                && pre.bounds.height > 0.0
                        }) {
                            if let Ok((w, h)) =
                                crate::capture::native_dimensions(image, outcome.native_size)
                            {
                                super::px_frame::validate_capture_frame(
                                    window_id,
                                    &pre.bounds,
                                    w,
                                    h,
                                )
                                .map_err(|err| (err, trace.clone()))?;
                                return Ok(pre.bounds.clone());
                            }
                        }
                    }
                }
                trace.timed_out = true;
                return Err((
                    super::px_frame::PxFrameError::CaptureUnavailable {
                        window_id,
                        reason: format!(
                            "window {window_id} bounds lookup timed out after {} ms",
                            bounds_budget.as_millis()
                        ),
                    },
                    trace,
                ));
            }
            Err((
                super::px_frame::PxFrameError::CaptureUnavailable {
                    window_id,
                    reason: format!(
                        "window {window_id} bounds lookup timed out after {} ms",
                        bounds_budget.as_millis()
                    ),
                },
                CaptureTrace {
                    backend: None,
                    timed_out: true,
                    elapsed_ms: lookup_elapsed_ms,
                    attempts: Vec::new(),
                },
            ))
        }
    }
}

/// Request-scoped AX resolution state already observed by `observe_window`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObservedAxState {
    /// No AX walk ran in this call (screenshot-only read).
    NotWalked,
    /// The AX walk stopped because the app stopped answering accessibility.
    AppUnresponsive,
    /// The AX walk found no `AXWindow` or `AXSheet` matching `window_id`.
    Unresolved,
    /// The AX walk matched `window_id` to an `AXWindow` or `AXSheet`.
    Matched,
}

fn observed_ax_state(
    tree_result: Option<&crate::ax::tree::TreeWalkResult>,
    window_scope: Option<&crate::ax::WindowScope>,
) -> ObservedAxState {
    let Some(tree) = tree_result else {
        return ObservedAxState::NotWalked;
    };
    if tree.walk.stop == Some(cua_driver_core::walk_budget::WalkStop::AppUnresponsive) {
        return ObservedAxState::AppUnresponsive;
    }
    match window_scope {
        Some(crate::ax::WindowScope::Matched) => ObservedAxState::Matched,
        Some(crate::ax::WindowScope::AxUnresolved { .. }) => ObservedAxState::Unresolved,
        _ => ObservedAxState::NotWalked,
    }
}

fn ownership_from_live(
    pid: i32,
    live: Option<&crate::windows::WindowDescription>,
) -> cua_driver_core::background_input::WindowServerOwnership {
    use cua_driver_core::background_input::WindowServerOwnership;
    match live {
        None => WindowServerOwnership::NotFound,
        Some(window) if window.pid == pid => WindowServerOwnership::SamePid,
        Some(window) => WindowServerOwnership::ForeignPid {
            owner_pid: window.pid,
        },
    }
}

fn short_circuit_background_facts(
    window_server: cua_driver_core::background_input::WindowServerOwnership,
    screen_locked: bool,
    app_unresponsive: bool,
) -> cua_driver_core::background_input::BackgroundTargetFacts {
    use cua_driver_core::background_input::{BackgroundTargetFacts, ElementAncestry};
    BackgroundTargetFacts {
        window_server,
        ax_window_present: false,
        target_minimized: None,
        app_hidden: None,
        competing_keyboard_destinations: 0,
        element: ElementAncestry::NotAddressed,
        screen_locked,
        // `background_input_capability_report` only evaluates
        // `decide_background_input` (never `decide_background_input_under_lock`),
        // so `locked_on_screen_siblings` is never read and its full-list
        // WindowServer scan is unnecessary here.
        locked_on_screen_siblings: None,
        app_unresponsive,
    }
}

/// Decision reached strictly from request-scoped observations before spawning a
/// bounded `background_input` probe.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FastBackgroundFacts {
    Ready(cua_driver_core::background_input::BackgroundTargetFacts),
    /// A required post-capture WindowServer read timed out; omit the optional
    /// advisory section rather than inventing a route availability or refusal.
    Unavailable,
    NeedsProbe {
        screen_locked: Option<bool>,
        ax_state: ObservedAxState,
        layer: i32,
        is_on_screen: bool,
    },
}

fn classify_observed_background_facts(
    pid: i32,
    live: &BoundedRead<Option<crate::windows::WindowDescription>>,
    screen_locked: Option<BoundedRead<bool>>,
    ax_state: ObservedAxState,
) -> FastBackgroundFacts {
    use cua_driver_core::background_input::WindowServerOwnership;
    let BoundedRead::Resolved(live) = live else {
        return FastBackgroundFacts::Unavailable;
    };
    let Some(window) = live.as_ref() else {
        return FastBackgroundFacts::Ready(short_circuit_background_facts(
            WindowServerOwnership::NotFound,
            false,
            false,
        ));
    };
    let ownership = ownership_from_live(pid, Some(window));
    if ownership != WindowServerOwnership::SamePid {
        return FastBackgroundFacts::Ready(short_circuit_background_facts(ownership, false, false));
    }
    let known_locked = match screen_locked {
        Some(BoundedRead::TimedOut) => return FastBackgroundFacts::Unavailable,
        Some(BoundedRead::Resolved(true)) => {
            return FastBackgroundFacts::Ready(short_circuit_background_facts(
                WindowServerOwnership::SamePid,
                true,
                false,
            ));
        }
        Some(BoundedRead::Resolved(false)) => Some(false),
        None => None,
    };
    if known_locked == Some(false) {
        match ax_state {
            ObservedAxState::AppUnresponsive => {
                return FastBackgroundFacts::Ready(short_circuit_background_facts(
                    WindowServerOwnership::SamePid,
                    false,
                    true,
                ));
            }
            ObservedAxState::Unresolved => {
                return FastBackgroundFacts::Ready(short_circuit_background_facts(
                    WindowServerOwnership::SamePid,
                    false,
                    false,
                ));
            }
            ObservedAxState::Matched | ObservedAxState::NotWalked => {}
        }
    }
    FastBackgroundFacts::NeedsProbe {
        screen_locked: known_locked,
        ax_state,
        layer: window.layer,
        is_on_screen: window.is_on_screen,
    }
}

/// Matches `ax::bindings::should_probe_off_space_window` + `windows::window_space_view`
/// using the already-observed window description and preflight Space membership
/// so the probe never repeats `window_space_view_by_id` or `SpaceQuery`.
fn needs_off_space_probe(layer: i32, is_on_screen: bool, on_current_space: Option<bool>) -> bool {
    layer == 0
        && match on_current_space {
            Some(false) => true,
            Some(true) => !is_on_screen,
            None => false,
        }
}

/// Matches `ax::exact_target::ax_mapped_window_rows` +
/// `count_competing_keyboard_destinations` visibility predicates.
fn is_visible_layer0_window(window: &crate::windows::WindowDescription, pid: i32) -> bool {
    window.layer == 0
        && window.pid == pid
        && window.is_on_screen
        && window.bounds.width >= 2.0
        && window.bounds.height >= 2.0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListedWindow<W> {
    Found(W),
    NotFound,
    ApiDisabled,
}

type MappedWindowUnion<W> = (Vec<(u32, W)>, bool);

trait BackgroundFactsSource {
    type Window;

    fn is_screen_locked(&mut self) -> BoundedRead<bool>;
    fn has_app(&mut self) -> BoundedRead<bool>;
    fn read_app_hidden(&mut self) -> BoundedRead<Option<bool>>;
    fn read_window_minimized(&mut self, window: &Self::Window) -> BoundedRead<Option<bool>>;
    fn find_listed_window(&mut self, window_id: u32) -> BoundedRead<ListedWindow<Self::Window>>;
    fn load_window_union(
        &mut self,
        window_id: u32,
        allow_off_space_probe: bool,
    ) -> BoundedRead<MappedWindowUnion<Self::Window>>;
    fn window_has_attached_sheet(
        &mut self,
        window: &Self::Window,
        sheet_window_id: u32,
    ) -> BoundedRead<bool>;
    fn target_is_focused_window(&mut self, window_id: u32) -> BoundedRead<bool>;
    fn sibling_is_visible_layer0(&mut self, sibling_id: u32, pid: i32) -> BoundedRead<bool>;
}

struct BackgroundFactsProbeRequest<W> {
    pid: i32,
    window_id: u32,
    screen_locked: Option<bool>,
    ax_state: ObservedAxState,
    keyboard_action: cua_driver_core::background_input::BackgroundAction,
    allow_off_space_probe: bool,
    matched_window: Option<W>,
}

fn matched_background_facts(
    app_hidden: Option<bool>,
    target_minimized: Option<bool>,
    competing_keyboard_destinations: usize,
) -> cua_driver_core::background_input::BackgroundTargetFacts {
    use cua_driver_core::background_input::{
        BackgroundTargetFacts, ElementAncestry, WindowServerOwnership,
    };
    BackgroundTargetFacts {
        window_server: WindowServerOwnership::SamePid,
        ax_window_present: true,
        target_minimized,
        app_hidden,
        competing_keyboard_destinations,
        element: ElementAncestry::NotAddressed,
        screen_locked: false,
        locked_on_screen_siblings: None,
        app_unresponsive: false,
    }
}

fn read_visibility_and_finish<S: BackgroundFactsSource>(
    source: &mut S,
    target: &S::Window,
) -> BoundedRead<cua_driver_core::background_input::BackgroundTargetFacts> {
    let app_hidden = match source.read_app_hidden() {
        BoundedRead::Resolved(value) => value,
        BoundedRead::TimedOut => return BoundedRead::TimedOut,
    };
    // `decide_background_input` fails closed whenever either attribute is not
    // `Some(false)`, so skip `AXMinimized` once `AXHidden` is not `Some(false)`.
    if app_hidden != Some(false) {
        return BoundedRead::Resolved(matched_background_facts(app_hidden, None, 0));
    }
    let target_minimized = match source.read_window_minimized(target) {
        BoundedRead::Resolved(value) => value,
        BoundedRead::TimedOut => return BoundedRead::TimedOut,
    };
    BoundedRead::Resolved(matched_background_facts(Some(false), target_minimized, 0))
}

fn locate_target_or_sheet_owner<S: BackgroundFactsSource>(
    source: &mut S,
    mapped: &[(u32, S::Window)],
    window_id: u32,
) -> BoundedRead<Option<usize>> {
    if let Some(index) = mapped.iter().position(|(id, _)| *id == window_id) {
        return BoundedRead::Resolved(Some(index));
    }
    let mut owner: Option<usize> = None;
    for (index, (_, window)) in mapped.iter().enumerate() {
        match source.window_has_attached_sheet(window, window_id) {
            BoundedRead::Resolved(true) => {
                if owner.is_some() {
                    // Two windows claiming one sheet prove nothing.
                    return BoundedRead::Resolved(None);
                }
                owner = Some(index);
            }
            BoundedRead::Resolved(false) => {}
            BoundedRead::TimedOut => return BoundedRead::TimedOut,
        }
    }
    BoundedRead::Resolved(owner)
}

/// Gather the minimal subset of `BackgroundTargetFacts` required for exact
/// classification parity with `background_input_capability_report`, stopping as
/// soon as an earlier precedence rule or the deadline decides the outcome.
fn resolve_background_facts_with<S: BackgroundFactsSource>(
    source: &mut S,
    request: BackgroundFactsProbeRequest<S::Window>,
) -> BoundedRead<cua_driver_core::background_input::BackgroundTargetFacts> {
    use cua_driver_core::background_input::{BackgroundAction, WindowServerOwnership};
    let locked = match request.screen_locked {
        Some(locked) => locked,
        None => match source.is_screen_locked() {
            BoundedRead::Resolved(locked) => locked,
            BoundedRead::TimedOut => return BoundedRead::TimedOut,
        },
    };
    if locked {
        return BoundedRead::Resolved(short_circuit_background_facts(
            WindowServerOwnership::SamePid,
            true,
            false,
        ));
    }
    match request.ax_state {
        ObservedAxState::AppUnresponsive => {
            return BoundedRead::Resolved(short_circuit_background_facts(
                WindowServerOwnership::SamePid,
                false,
                true,
            ));
        }
        ObservedAxState::Unresolved => {
            return BoundedRead::Resolved(short_circuit_background_facts(
                WindowServerOwnership::SamePid,
                false,
                false,
            ));
        }
        ObservedAxState::Matched | ObservedAxState::NotWalked => {}
    }
    let has_app = match source.has_app() {
        BoundedRead::Resolved(present) => present,
        BoundedRead::TimedOut => return BoundedRead::TimedOut,
    };
    if !has_app {
        return BoundedRead::Resolved(short_circuit_background_facts(
            WindowServerOwnership::SamePid,
            false,
            false,
        ));
    }

    let exact_keys = request.keyboard_action == BackgroundAction::ExactWindowKeys;
    if exact_keys {
        if let Some(target) = request.matched_window.as_ref() {
            return read_visibility_and_finish(source, target);
        }
        match source.find_listed_window(request.window_id) {
            BoundedRead::Resolved(ListedWindow::Found(target)) => {
                return read_visibility_and_finish(source, &target);
            }
            BoundedRead::Resolved(ListedWindow::ApiDisabled) => {
                return BoundedRead::Resolved(short_circuit_background_facts(
                    WindowServerOwnership::SamePid,
                    false,
                    false,
                ));
            }
            BoundedRead::Resolved(ListedWindow::NotFound) => {}
            BoundedRead::TimedOut => return BoundedRead::TimedOut,
        }
    }

    let (mapped, all_windows_read) =
        match source.load_window_union(request.window_id, request.allow_off_space_probe) {
            BoundedRead::Resolved(result) => result,
            BoundedRead::TimedOut => return BoundedRead::TimedOut,
        };
    let target_index = match locate_target_or_sheet_owner(source, &mapped, request.window_id) {
        BoundedRead::Resolved(Some(index)) => index,
        BoundedRead::Resolved(None) => {
            return BoundedRead::Resolved(short_circuit_background_facts(
                WindowServerOwnership::SamePid,
                false,
                false,
            ));
        }
        BoundedRead::TimedOut => return BoundedRead::TimedOut,
    };
    let (ax_target_id, ref target_window) = mapped[target_index];
    let mut facts = match read_visibility_and_finish(source, target_window) {
        BoundedRead::Resolved(facts) => facts,
        BoundedRead::TimedOut => return BoundedRead::TimedOut,
    };
    if exact_keys || facts.app_hidden != Some(false) || facts.target_minimized != Some(false) {
        return BoundedRead::Resolved(facts);
    }

    let target_is_key = match source.target_is_focused_window(request.window_id) {
        BoundedRead::Resolved(is_key) => is_key,
        BoundedRead::TimedOut => return BoundedRead::TimedOut,
    };
    if target_is_key {
        return BoundedRead::Resolved(facts);
    }
    if !all_windows_read {
        facts.competing_keyboard_destinations = 1;
        return BoundedRead::Resolved(facts);
    }

    // `background_input_capability_report` emits only the refusal code, never
    // the exact sibling count, so stop at the first competing sibling.
    let mut seen = std::collections::HashSet::new();
    for (sibling_id, sibling_window) in &mapped {
        if *sibling_id == ax_target_id || !seen.insert(*sibling_id) {
            continue;
        }
        let minimized = match source.read_window_minimized(sibling_window) {
            BoundedRead::Resolved(value) => value,
            BoundedRead::TimedOut => return BoundedRead::TimedOut,
        };
        if minimized == Some(true) {
            continue;
        }
        match source.sibling_is_visible_layer0(*sibling_id, request.pid) {
            BoundedRead::Resolved(true) => {
                facts.competing_keyboard_destinations = 1;
                break;
            }
            BoundedRead::Resolved(false) => {}
            BoundedRead::TimedOut => return BoundedRead::TimedOut,
        }
    }
    BoundedRead::Resolved(facts)
}

fn cap_ax_timeout(element: &crate::ax::bindings::Ax, deadline: std::time::Instant) -> bool {
    let Some(left) = remaining_until(deadline) else {
        return false;
    };
    // Clamp away from 0.0 because AX treats 0.0 as "restore global default".
    element.set_timeout(left.as_secs_f32().max(0.001));
    true
}

struct AxTimeoutReset<'a>(&'a crate::ax::bindings::Ax);

impl Drop for AxTimeoutReset<'_> {
    fn drop(&mut self) {
        self.0.set_timeout(0.0);
    }
}

enum AxWindowHandle {
    /// Freshly created for this probe and dropped when the probe ends.
    Owned(crate::ax::bindings::Ax),
    /// Cloned from the current call's AX walk result; its messaging timeout is
    /// reset to the process default after reading.
    Shared(crate::ax::bindings::Ax),
}

impl AxWindowHandle {
    fn as_ax(&self) -> &crate::ax::bindings::Ax {
        match self {
            Self::Owned(ax) | Self::Shared(ax) => ax,
        }
    }
}

unsafe fn read_bool_attr_bounded(
    element: &crate::ax::bindings::Ax,
    attr: &str,
    deadline: std::time::Instant,
) -> BoundedRead<Option<bool>> {
    if !cap_ax_timeout(element, deadline) {
        return BoundedRead::TimedOut;
    }
    let value = crate::ax::bindings::copy_bool_attr(**element, attr);
    if value.is_none() && remaining_until(deadline).is_none() {
        BoundedRead::TimedOut
    } else {
        BoundedRead::Resolved(value)
    }
}

struct LiveBackgroundFactsSource {
    pid: i32,
    deadline: std::time::Instant,
    app: Option<crate::ax::bindings::Ax>,
    ensure_chromium_ax: bool,
    chromium_ax_ensured: bool,
}

impl LiveBackgroundFactsSource {
    fn ensure_chromium_if_needed(&mut self) -> bool {
        if !self.ensure_chromium_ax || self.chromium_ax_ensured {
            return true;
        }
        let Some(ref app) = self.app else {
            return true;
        };
        if !cap_ax_timeout(app, self.deadline) {
            return false;
        }
        let outcome = unsafe {
            crate::ax::enablement::ensure_chromium_ax_enabled_within(
                self.pid,
                **app,
                Some(self.deadline),
                crate::ax::enablement::WebContentWaitBudget::CallerDeadline,
            )
        };
        self.chromium_ax_ensured = true;
        outcome.ipc_stop().is_none() && remaining_until(self.deadline).is_some()
    }
}

impl BackgroundFactsSource for LiveBackgroundFactsSource {
    type Window = AxWindowHandle;

    fn is_screen_locked(&mut self) -> BoundedRead<bool> {
        if remaining_until(self.deadline).is_none() {
            return BoundedRead::TimedOut;
        }
        let locked = crate::session::screen_locked();
        if !locked && remaining_until(self.deadline).is_none() {
            BoundedRead::TimedOut
        } else {
            BoundedRead::Resolved(locked)
        }
    }

    fn has_app(&mut self) -> BoundedRead<bool> {
        if self.app.is_some() {
            return BoundedRead::Resolved(true);
        }
        crate::ax::responsiveness::install_default_messaging_timeout();
        self.app = crate::ax::bindings::Ax::app(self.pid);
        BoundedRead::Resolved(self.app.is_some())
    }

    fn read_app_hidden(&mut self) -> BoundedRead<Option<bool>> {
        let Some(ref app) = self.app else {
            return BoundedRead::Resolved(None);
        };
        unsafe { read_bool_attr_bounded(app, "AXHidden", self.deadline) }
    }

    fn read_window_minimized(&mut self, window: &Self::Window) -> BoundedRead<Option<bool>> {
        match window {
            AxWindowHandle::Owned(ax) => unsafe {
                read_bool_attr_bounded(ax, "AXMinimized", self.deadline)
            },
            AxWindowHandle::Shared(ax) => {
                let _reset = AxTimeoutReset(ax);
                unsafe { read_bool_attr_bounded(ax, "AXMinimized", self.deadline) }
            }
        }
    }

    fn find_listed_window(&mut self, window_id: u32) -> BoundedRead<ListedWindow<Self::Window>> {
        if !self.ensure_chromium_if_needed() {
            return BoundedRead::TimedOut;
        }
        let Some(ref app) = self.app else {
            return BoundedRead::Resolved(ListedWindow::NotFound);
        };
        if !cap_ax_timeout(app, self.deadline) {
            return BoundedRead::TimedOut;
        }
        match unsafe { crate::ax::bindings::copy_ax_windows_or_error(**app) } {
            Ok(windows) => {
                for window in windows {
                    if !cap_ax_timeout(&window, self.deadline) {
                        return BoundedRead::TimedOut;
                    }
                    let id = unsafe { crate::ax::bindings::ax_get_window_id(*window) };
                    if id == Some(window_id) {
                        return BoundedRead::Resolved(ListedWindow::Found(AxWindowHandle::Owned(
                            window,
                        )));
                    }
                    if id.is_none() && remaining_until(self.deadline).is_none() {
                        return BoundedRead::TimedOut;
                    }
                }
                BoundedRead::Resolved(ListedWindow::NotFound)
            }
            Err(error) if error == crate::ax::bindings::kAXErrorAPIDisabled => {
                BoundedRead::Resolved(ListedWindow::ApiDisabled)
            }
            Err(_) => {
                if remaining_until(self.deadline).is_none() {
                    BoundedRead::TimedOut
                } else {
                    BoundedRead::Resolved(ListedWindow::NotFound)
                }
            }
        }
    }

    fn load_window_union(
        &mut self,
        window_id: u32,
        allow_off_space_probe: bool,
    ) -> BoundedRead<MappedWindowUnion<Self::Window>> {
        if !self.ensure_chromium_if_needed() {
            return BoundedRead::TimedOut;
        }
        let Some(ref app) = self.app else {
            return BoundedRead::Resolved((Vec::new(), false));
        };
        if !cap_ax_timeout(app, self.deadline) {
            return BoundedRead::TimedOut;
        }
        // Pass `None` so `copy_ax_window_union` skips `window_space_view_by_id`
        // and `SpaceQuery`; off-Space remote-token probing uses the already
        // observed preflight Space flag and live description instead.
        let (windows, complete) =
            unsafe { crate::ax::bindings::copy_ax_window_union(**app, self.pid, None) };
        if remaining_until(self.deadline).is_none() {
            return BoundedRead::TimedOut;
        }
        let had_windows = !windows.is_empty();
        let mut mapped = Vec::with_capacity(windows.len());
        let mut found_target = false;
        for window in windows {
            if !cap_ax_timeout(&window, self.deadline) {
                return BoundedRead::TimedOut;
            }
            let id = unsafe { crate::ax::bindings::ax_get_window_id(*window) };
            match id {
                Some(id) => {
                    found_target |= id == window_id;
                    mapped.push((id, AxWindowHandle::Owned(window)));
                }
                None if remaining_until(self.deadline).is_none() => {
                    return BoundedRead::TimedOut;
                }
                None => {}
            }
        }
        if !found_target && allow_off_space_probe && (complete || had_windows) {
            let probe_deadline = self
                .deadline
                .min(std::time::Instant::now() + BACKGROUND_FACTS_REMOTE_TOKEN_CAP);
            if let Some(window) = crate::ax::bindings::copy_ax_window_by_remote_token(
                self.pid,
                window_id,
                probe_deadline,
            ) {
                mapped.push((window_id, AxWindowHandle::Owned(window)));
            }
            if remaining_until(self.deadline).is_none() {
                return BoundedRead::TimedOut;
            }
        }
        BoundedRead::Resolved((mapped, complete))
    }

    fn window_has_attached_sheet(
        &mut self,
        window: &Self::Window,
        sheet_window_id: u32,
    ) -> BoundedRead<bool> {
        let ax = window.as_ax();
        let _reset = matches!(window, AxWindowHandle::Shared(_)).then(|| AxTimeoutReset(ax));
        if !cap_ax_timeout(ax, self.deadline) {
            return BoundedRead::TimedOut;
        }
        let sheets = unsafe { crate::ax::exact_target::attached_sheets(**ax) };
        if sheets.is_empty() && remaining_until(self.deadline).is_none() {
            return BoundedRead::TimedOut;
        }
        for sheet in sheets {
            if !cap_ax_timeout(&sheet, self.deadline) {
                return BoundedRead::TimedOut;
            }
            let id = unsafe { crate::ax::bindings::ax_get_window_id(*sheet) };
            if id == Some(sheet_window_id) {
                return BoundedRead::Resolved(true);
            }
            if id.is_none() && remaining_until(self.deadline).is_none() {
                return BoundedRead::TimedOut;
            }
        }
        BoundedRead::Resolved(false)
    }

    fn target_is_focused_window(&mut self, window_id: u32) -> BoundedRead<bool> {
        let Some(ref app) = self.app else {
            return BoundedRead::Resolved(false);
        };
        if !cap_ax_timeout(app, self.deadline) {
            return BoundedRead::TimedOut;
        }
        let focused = unsafe { crate::ax::bindings::copy_element_attr(**app, "AXFocusedWindow") };
        let Some(focused) = focused else {
            return if remaining_until(self.deadline).is_none() {
                BoundedRead::TimedOut
            } else {
                BoundedRead::Resolved(false)
            };
        };
        let Some(left) = remaining_until(self.deadline) else {
            return BoundedRead::TimedOut;
        };
        let owner = unsafe {
            crate::ax::exact_target::owning_window_id_with_timeout(
                *focused,
                left.as_secs_f32().max(0.001),
            )
        };
        if owner.is_none() && remaining_until(self.deadline).is_none() {
            return BoundedRead::TimedOut;
        }
        BoundedRead::Resolved(owner.is_some_and(|id| id.is(window_id)))
    }

    fn sibling_is_visible_layer0(&mut self, sibling_id: u32, pid: i32) -> BoundedRead<bool> {
        if remaining_until(self.deadline).is_none() {
            return BoundedRead::TimedOut;
        }
        let description = crate::windows::describe_window(sibling_id);
        if description.is_none() && remaining_until(self.deadline).is_none() {
            return BoundedRead::TimedOut;
        }
        BoundedRead::Resolved(
            description
                .as_ref()
                .is_some_and(|window| is_visible_layer0_window(window, pid)),
        )
    }
}

fn probe_background_facts_within(
    request: BackgroundFactsProbeRequest<crate::ax::bindings::Ax>,
    deadline: std::time::Instant,
) -> BoundedRead<cua_driver_core::background_input::BackgroundTargetFacts> {
    let mut source = LiveBackgroundFactsSource {
        pid: request.pid,
        deadline,
        app: None,
        ensure_chromium_ax: request.ax_state == ObservedAxState::NotWalked,
        chromium_ax_ensured: false,
    };
    let request = BackgroundFactsProbeRequest {
        pid: request.pid,
        window_id: request.window_id,
        screen_locked: request.screen_locked,
        ax_state: request.ax_state,
        keyboard_action: request.keyboard_action,
        allow_off_space_probe: request.allow_off_space_probe,
        matched_window: request.matched_window.map(AxWindowHandle::Shared),
    };
    resolve_background_facts_with(&mut source, request)
}

impl super::backend::Native {
    pub(super) async fn observe_window(
        &self,
        request: cua_driver_core::os_backend::WindowRead,
    ) -> ToolResult {
        let cua_driver_core::os_backend::WindowRead {
            call,
            pid,
            window_id,
            timeout_ms,
            capture_timeout_ms,
            screenshot_out_file,
            should_capture,
            max_image_dimension,
            encoding,
            defaults: walk_defaults,
            view,
        } = request;
        let session_id = call.session().map(str::to_owned);
        let call_started = std::time::Instant::now();
        let max_elements = view.key.max_elements;
        let observation_only = view.observation_only;
        let want_tree = view.options.tree_read;
        let pid = match i32::try_from(pid) {
            Ok(pid) => pid,
            Err(_) => return ToolResult::error("pid is out of range for macOS."),
        };
        let window_id = window_id.expect("macOS window id checked at ingress") as u32;
        let max_depth = view
            .key
            .max_depth
            .unwrap_or(crate::ax::tree::DEFAULT_MAX_DEPTH);
        let timeout_ms = walk_defaults.resolve_timeout(timeout_ms, None);
        let jpeg = encoding != cua_driver_core::image_utils::ScreenshotEncoding::Png;
        // Issue #2237: pre-flight the requested window against WindowServer
        // BEFORE the (timeout_ms-bounded) AX walk. An id that no window carries, or
        // that another process owns, used to fall through the scoped filter and
        // return the app's MENU BAR as a healthy snapshot of the requested
        // window — with a screenshot of the requested window beside it. macOS
        // hosts every sandboxed app's Open/Save panel in
        // `com.apple.appkit.xpc.openAndSavePanelService`, so the owner-mismatch
        // shape is routine, and the caller must be told the real owner pid.
        let effective_max_dim = {
            let cfg = self.state.config.read().unwrap();
            self.state
                .session_config
                .effective_max_image_dimension(session_id.as_deref(), &cfg)
        };
        let max_dim = max_image_dimension.unwrap_or(effective_max_dim);
        // Read nothing before a click that was just sent has been handled. The
        // time limits below start after this.
        crate::input::order::FAST_CLICK
            .passed(crate::input::order::DISTANCE)
            .await;
        let capture_budget = std::time::Duration::from_millis(capture_timeout_ms);
        let preflight_started = std::time::Instant::now();
        let preflight_budget =
            preflight_timeout_budget(should_capture, want_tree, timeout_ms, capture_timeout_ms);
        // A launching app is waited on for up to `timeout_ms` before the walk's
        // own `timeout_ms` starts (see `ax::launch`), and a freshly opted-in
        // Chromium process gets `WEB_CONTENT_WAIT` to build its page tree.
        let backstop = std::time::Duration::from_millis(timeout_ms) * 2
            + crate::ax::enablement::WEB_CONTENT_WAIT
            + AX_WALK_BACKSTOP_GRACE;
        let spawn_walk = |walk_owner: crate::windows::WindowOwner| {
            let q = view.key.query.clone();
            // A search, a driver-internal check and a full read look at every
            // row; an ordinary read lists the rows a person could see.
            let every_row = observation_only
                || view.options.full_output
                || q.as_deref().is_some_and(|q| !q.trim().is_empty());
            // `timeout_ms` bounds the walk itself: it returns the partial tree
            // when the budget runs out. The outer deadline is only a backstop
            // for an AX call that ignores the per-element messaging timeout
            // (dropping a spawn_blocking JoinHandle cannot cancel it).
            let walk_future = tokio::task::spawn_blocking(move || {
                let tree = crate::ax::tree::walk_tree_reaching(
                    pid,
                    Some((window_id, walk_owner)),
                    q.as_deref(),
                    max_depth,
                    cua_driver_core::walk_budget::WalkBudget::new(timeout_ms, max_elements),
                    every_row,
                    crate::ax::tree::WalkPacing::Interactive,
                );
                let payload = crate::ax::snapshot::AxSnapshot::from_nodes(&tree.nodes);
                (tree, payload)
            });
            async move { tokio::time::timeout(backstop, walk_future).await }
        };
        let map_preflight_error = |err: PreflightError, elapsed: u64| match err {
            PreflightError::TimedOut { busy } => {
                tracing::warn!(
                    pid,
                    window_id,
                    budget_ms = preflight_budget.as_millis() as u64,
                    preflight_ms = elapsed,
                    worker_busy = busy,
                    "get_window_state preflight timed out"
                );
                preflight_timeout_error(pid, window_id, preflight_budget, elapsed, busy)
            }
            PreflightError::Failed(e) => ToolResult::error(format!(
                "window ownership lookup for window_id {window_id} failed: {e}"
            )),
        };

        let cached_preflight = crate::windows::cached_preflight_window_owner(pid, window_id);
        let (
            on_current_space,
            preflight_description,
            preflight_from_cache,
            preflight_ms,
            capture_deadline,
            prefetched_capture,
            ax_started,
            walk_completed,
        ) = match cached_preflight {
            crate::windows::CachedPreflight::Fresh((owner, on_space, desc)) => {
                let pre_ms = elapsed_ms(preflight_started);
                if let Some(scope) = crate::ax::window_scope::scope_from_owner(&owner) {
                    crate::windows::invalidate_window_description(window_id);
                    if let Some(refusal) = window_scope_refusal(pid, window_id, &scope) {
                        return refusal;
                    }
                }
                if let Some(ref desc) = desc {
                    crate::events::adopt_observed_window(desc);
                }
                let off_space = on_space == Some(false);
                // Start the screenshot grab before the tree walk so the two overlap:
                // ScreenCaptureKit and the accessibility walk use independent system
                // services, and the read otherwise pays for them one after the other.
                let deadline = (should_capture && want_tree)
                    .then(|| std::time::Instant::now() + capture_budget);
                let prefetched = deadline.and_then(|deadline| {
                    let preflight_for_capture = desc.clone();
                    prefetch_capture(true, true, move || {
                        crate::capture::screenshot_window_image_within(
                            window_id,
                            deadline,
                            off_space,
                            preflight_for_capture,
                            max_dim,
                        )
                    })
                });
                let ax_start = std::time::Instant::now();
                let walked = if want_tree {
                    Some((spawn_walk(owner).await, elapsed_ms(ax_start)))
                } else {
                    None
                };
                (
                    on_space, desc, true, pre_ms, deadline, prefetched, ax_start, walked,
                )
            }
            crate::windows::CachedPreflight::Stale((stale_owner, stale_on_space, stale_desc))
                if should_capture =>
            {
                // A past-TTL, non-invalidated entry matches `(pid, window_id)`.
                // Overlap speculative capture and AX walk with the live
                // single-flight preflight lookup, and enforce live ownership
                // before storing any snapshot or emitting any response.
                let speculative_off_space = stale_on_space == Some(false);
                let deadline = std::time::Instant::now() + capture_budget;
                let prefetched = prefetch_capture(true, true, move || {
                    crate::capture::screenshot_window_image_within(
                        window_id,
                        deadline,
                        speculative_off_space,
                        stale_desc,
                        max_dim,
                    )
                });
                let ax_start = std::time::Instant::now();
                let walk_fut = want_tree.then(|| spawn_walk(stale_owner));
                let (pre_res, pre_ms, walked) = await_preflight_and_walk(
                    preflight_window_owner_bounded(pid, window_id, preflight_budget),
                    walk_fut,
                    preflight_started,
                    ax_start,
                    |res| crate::ax::window_scope::scope_from_owner(&res.0).is_some(),
                )
                .await;
                let ((owner, on_space, desc), from_cache) = match pre_res {
                    Ok(preflight) => preflight,
                    Err(err) => return map_preflight_error(err, pre_ms),
                };
                if let Some(scope) = crate::ax::window_scope::scope_from_owner(&owner) {
                    crate::windows::invalidate_window_description(window_id);
                    if let Some(refusal) = window_scope_refusal(pid, window_id, &scope) {
                        return refusal;
                    }
                }
                if let Some(ref desc) = desc {
                    crate::events::adopt_observed_window(desc);
                }
                let live_off_space = on_space == Some(false);
                let prefetched = if live_off_space == speculative_off_space {
                    prefetched
                } else {
                    None
                };
                (
                    on_space,
                    desc,
                    from_cache,
                    pre_ms,
                    Some(deadline),
                    prefetched,
                    ax_start,
                    walked,
                )
            }
            crate::windows::CachedPreflight::Miss | crate::windows::CachedPreflight::Stale(_) => {
                let ((owner, on_space, desc), from_cache) =
                    match preflight_window_owner_bounded(pid, window_id, preflight_budget).await {
                        Ok(preflight) => preflight,
                        Err(err) => return map_preflight_error(err, elapsed_ms(preflight_started)),
                    };
                let pre_ms = elapsed_ms(preflight_started);
                if let Some(scope) = crate::ax::window_scope::scope_from_owner(&owner) {
                    crate::windows::invalidate_window_description(window_id);
                    if let Some(refusal) = window_scope_refusal(pid, window_id, &scope) {
                        return refusal;
                    }
                }
                if let Some(ref desc) = desc {
                    crate::events::adopt_observed_window(desc);
                }
                let off_space = on_space == Some(false);
                let deadline = (should_capture && want_tree)
                    .then(|| std::time::Instant::now() + capture_budget);
                let prefetched = deadline.and_then(|deadline| {
                    let preflight_for_capture = desc.clone();
                    prefetch_capture(true, true, move || {
                        crate::capture::screenshot_window_image_within(
                            window_id,
                            deadline,
                            off_space,
                            preflight_for_capture,
                            max_dim,
                        )
                    })
                });
                let ax_start = std::time::Instant::now();
                let walked = if want_tree {
                    Some((spawn_walk(owner).await, elapsed_ms(ax_start)))
                } else {
                    None
                };
                (
                    on_space, desc, from_cache, pre_ms, deadline, prefetched, ax_start, walked,
                )
            }
        };
        let off_space = on_current_space == Some(false);
        let mut backstop_error: Option<String> = None;
        let (tree_result, prepared_snapshot, ax_elapsed_ms) = match walk_completed {
            Some((Ok(Ok((tree, payload))), elapsed)) => (Some(tree), Some(payload), elapsed),
            Some((Ok(Err(e)), _)) => return ToolResult::error(format!("AX tree walk failed: {e}")),
            Some((Err(_elapsed), elapsed)) => {
                match backstop_timeout_fallback(pid, timeout_ms, backstop, should_capture) {
                    Ok((tree, message)) => {
                        backstop_error = Some(message);
                        (Some(tree), None, elapsed)
                    }
                    Err(error) => return error,
                }
            }
            None => (None, None, 0),
        };
        let ax_launch_wait_ms = tree_result.as_ref().map_or(0, |r| r.launch_wait_ms);
        let ax_walk_ms = ax_elapsed_ms.saturating_sub(ax_launch_wait_ms);

        // The window can close, or its CGWindow can be re-parented onto another
        // process, between the pre-flight and the walk. Re-apply the same
        // refusals against what the walk actually observed.
        let mut window_scope = tree_result.as_ref().and_then(|r| r.window_scope.clone());
        let mut revalidation_ms = 0u64;
        let mut live_lookup: Option<BoundedRead<Option<crate::windows::WindowDescription>>> = None;
        if preflight_from_cache
            && !should_capture
            && matches!(
                window_scope,
                Some(crate::ax::WindowScope::AxUnresolved { .. })
            )
            && should_revalidate_tree_only_ax_unresolved(
                tree_result.as_ref().and_then(|r| r.walk.stop),
            )
        {
            // For capture reads, ownership corroboration is deferred onto
            // `prefetched_raw` + `post_capture_window_description` below (which
            // reuses `outcome.verified_window` with zero extra IPCs). For
            // tree-only reads where AXWindows completed cleanly without finding
            // the window, run a bounded live check without speculatively
            // evicting the cache before mismatch or absence is confirmed.
            let verify_started = std::time::Instant::now();
            let verify_budget = preflight_budget.min(POST_CAPTURE_PROBE_BUDGET);
            match preflight_window_owner_live_bounded(pid, window_id, verify_budget).await {
                Ok((live_owner, _, live_desc)) => {
                    revalidation_ms = elapsed_ms(verify_started);
                    if let Some(live_scope) = crate::ax::window_scope::scope_from_owner(&live_owner)
                    {
                        window_scope = Some(live_scope);
                    } else if let Some(desc) = live_desc {
                        live_lookup = Some(BoundedRead::Resolved(Some(desc)));
                    }
                }
                Err(PreflightError::TimedOut { busy }) => {
                    let elapsed = elapsed_ms(verify_started);
                    tracing::warn!(
                        pid,
                        window_id,
                        budget_ms = verify_budget.as_millis() as u64,
                        preflight_ms,
                        revalidation_ms = elapsed,
                        worker_busy = busy,
                        "get_window_state cached-preflight ownership revalidation timed out"
                    );
                    return preflight_revalidation_timeout_error(
                        pid,
                        window_id,
                        verify_budget,
                        preflight_ms,
                        elapsed,
                        ax_launch_wait_ms,
                        ax_walk_ms,
                        elapsed_ms(call_started),
                        busy,
                    );
                }
                Err(PreflightError::Failed(e)) => {
                    return ToolResult::error(format!(
                        "window ownership lookup for window_id {window_id} failed: {e}"
                    ));
                }
            }
        }
        if let Some(ref scope) = window_scope {
            if let Some(refusal) = window_scope_refusal(pid, window_id, scope) {
                crate::windows::invalidate_window_description(window_id);
                return refusal;
            }
        }
        // `window_scope` is None only when no window_id was requested, which
        // this tool never does — so treat that as resolved.
        let scope_matched = window_scope.as_ref().is_none_or(|s| s.is_matched());

        // Capture the screenshot and deliver it alongside the tree — the
        // grounding frame the agent cross-checks the (sometimes-lying) tree
        // against. Skipped only when `include_screenshot:false` (and no
        // screenshot_out_file). With `screenshot_out_file` set, write to disk and
        // surface the path instead of embedding base64; otherwise embed base64.
        // Returns the exact delivered PNG bytes, optional file path, delivered
        // and native dimensions, the WindowServer bounds it was validated
        // against, and the raw capture's backing scale.
        let mut screenshot_frame_error = None;
        let mut screenshot_resize_scale = None;
        let mut capture_trace = CaptureTrace::default();
        let mut encode_ms = 0u64;
        let prefetched_raw = match (prefetched_capture, capture_deadline) {
            (Some(handle), Some(deadline)) => {
                let wait = crate::capture::remaining_budget(deadline)
                    .unwrap_or(std::time::Duration::ZERO)
                    .saturating_add(PREFETCH_WAIT_GRACE);
                let outcome = match tokio::time::timeout(wait, handle).await {
                    Ok(Ok(outcome)) => outcome,
                    Ok(Err(error)) => crate::capture::WindowCaptureOutcome {
                        result: Err(anyhow::anyhow!(error)),
                        native_size: None,
                        backend: None,
                        verified_window: None,
                        timed_out: false,
                        elapsed_ms: elapsed_ms(ax_started),
                        attempts: Vec::new(),
                    },
                    Err(_) => crate::capture::WindowCaptureOutcome {
                        result: Err(anyhow::anyhow!(
                            "window {window_id} capture timed out after {capture_timeout_ms} ms"
                        )),
                        native_size: None,
                        backend: None,
                        verified_window: None,
                        timed_out: true,
                        elapsed_ms: capture_timeout_ms,
                        attempts: Vec::new(),
                    },
                };
                Some(outcome)
            }
            _ => None,
        };
        let mut post_capture_deadline: Option<std::time::Instant> = None;
        let mut screenshot = if should_capture {
            let deadline =
                capture_deadline.unwrap_or_else(|| std::time::Instant::now() + capture_budget);
            let prefetch_failed = prefetched_raw
                .as_ref()
                .is_some_and(|outcome| outcome.result.is_err());
            let bounds_budget = if prefetch_failed {
                let pc_deadline = *post_capture_deadline
                    .get_or_insert_with(|| std::time::Instant::now() + POST_CAPTURE_PROBE_BUDGET);
                remaining_until(pc_deadline).unwrap_or(std::time::Duration::ZERO)
            } else {
                crate::capture::remaining_budget(deadline)
                    .unwrap_or(std::time::Duration::ZERO)
                    .max(POST_CAPTURE_PROBE_BUDGET)
            };
            let (described, lookup_elapsed_ms) =
                post_capture_window_description(window_id, prefetched_raw.as_ref(), || {
                    run_bounded(bounds_budget, move || {
                        crate::windows::describe_window(window_id)
                    })
                })
                .await;
            let described_bounds = match &described {
                BoundedRead::Resolved(info) => {
                    BoundedRead::Resolved(info.as_ref().map(|window| &window.bounds))
                }
                BoundedRead::TimedOut => BoundedRead::TimedOut,
            };
            let bounds_result = resolve_capture_bounds(
                window_id,
                described_bounds,
                prefetched_raw.as_ref(),
                preflight_description.as_ref(),
                bounds_budget,
                lookup_elapsed_ms,
            );
            if preflight_from_cache && !scope_matched && lookup_elapsed_ms > 0 {
                revalidation_ms = lookup_elapsed_ms;
            }
            let capture_succeeded = prefetched_raw
                .as_ref()
                .is_some_and(|outcome| outcome.result.is_ok());
            live_lookup = Some(described);
            if let Some(lookup) = live_lookup.as_ref() {
                match check_cached_ownership_with_live_lookup(
                    pid,
                    preflight_from_cache,
                    want_tree,
                    scope_matched,
                    capture_succeeded,
                    lookup,
                ) {
                    CachedOwnershipCheck::Continue => {}
                    CachedOwnershipCheck::InvalidateAndRefuse(scope) => {
                        crate::windows::invalidate_window_description(window_id);
                        if let Some(refusal) = window_scope_refusal(pid, window_id, &scope) {
                            return refusal;
                        }
                    }
                    CachedOwnershipCheck::RevalidationTimedOut => {
                        tracing::warn!(
                            pid,
                            window_id,
                            budget_ms = bounds_budget.as_millis() as u64,
                            preflight_ms,
                            revalidation_ms = lookup_elapsed_ms,
                            "get_window_state post-capture ownership revalidation timed out"
                        );
                        return preflight_revalidation_timeout_error(
                            pid,
                            window_id,
                            bounds_budget,
                            preflight_ms,
                            lookup_elapsed_ms,
                            ax_launch_wait_ms,
                            ax_walk_ms,
                            elapsed_ms(call_started),
                            false,
                        );
                    }
                }
            }
            match bounds_result {
                Err((error, trace)) => {
                    if matches!(
                        error,
                        super::px_frame::PxFrameError::FrameMismatch { .. }
                            | super::px_frame::PxFrameError::WindowNotFound { .. }
                    ) {
                        crate::windows::invalidate_window_description(window_id);
                    }
                    capture_trace = trace;
                    tracing::warn!(
                        "Screenshot frame could not be verified for window {window_id}: {error:?}"
                    );
                    screenshot_frame_error = Some(error);
                    None
                }
                Ok(bounds) => {
                    let capture_preflight = if prefetched_raw.is_none() {
                        match live_lookup.as_ref() {
                            Some(BoundedRead::Resolved(Some(desc))) => Some(desc.clone()),
                            _ => preflight_description.clone(),
                        }
                    } else {
                        None
                    };
                    let res = tokio::task::spawn_blocking(
                        move || -> (
                            Result<WindowCapture, super::px_frame::PxFrameError>,
                            CaptureTrace,
                            u64,
                        ) {
                            let (verified, trace) = verified_capture(
                                window_id,
                                prefetched_raw,
                                &bounds,
                                deadline,
                                |deadline| {
                                    crate::capture::screenshot_window_image_within(
                                        window_id,
                                        deadline,
                                        off_space,
                                        capture_preflight,
                                        max_dim,
                                    )
                                },
                            );
                            let (raw, orig_w, orig_h, scale) = match verified {
                                Ok(frame) => frame,
                                Err(err) => return (Err(err), trace, 0),
                            };
                            // Encode once from the raw pixels, resizing first unless
                            // ScreenCaptureKit already scaled them to this cap.
                            let encode_started = std::time::Instant::now();
                            let (png, w, h) = match raw.encode(max_dim, encoding) {
                                Ok(encoded) => encoded,
                                Err(e) => {
                                    return (
                                        Err(super::px_frame::PxFrameError::CaptureUnavailable {
                                            window_id,
                                            reason: e.to_string(),
                                        }),
                                        trace,
                                        elapsed_ms(encode_started),
                                    );
                                }
                            };
                            let image = match WindowImage::encode(
                                &png,
                                (w, h),
                                (orig_w, orig_h),
                                encoding,
                                screenshot_out_file,
                            ) {
                                Ok(image) => image,
                                Err(e) => {
                                    return (
                                        Err(super::px_frame::PxFrameError::CaptureUnavailable {
                                            window_id,
                                            reason: e.to_string(),
                                        }),
                                        trace,
                                        elapsed_ms(encode_started),
                                    );
                                }
                            };
                            let encode_elapsed = elapsed_ms(encode_started);
                            (
                                Ok(WindowCapture {
                                    image,
                                    bytes: png,
                                    bounds,
                                    scale,
                                }),
                                trace,
                                encode_elapsed,
                            )
                        },
                    )
                    .await;
                    match unwrap_capture_task(window_id, res) {
                        (Ok(shot), trace, encoded_ms) => {
                            capture_trace = trace;
                            encode_ms = encoded_ms;
                            if !observation_only {
                                screenshot_resize_scale = Some(shot.image.capture_scale());
                            }
                            Some(shot)
                        }
                        (Err(e), trace, encoded_ms) => {
                            if matches!(
                                e,
                                super::px_frame::PxFrameError::FrameMismatch { .. }
                                    | super::px_frame::PxFrameError::WindowNotFound { .. }
                            ) {
                                crate::windows::invalidate_window_description(window_id);
                            }
                            capture_trace = trace;
                            encode_ms = encoded_ms;
                            tracing::warn!(
                                "Screenshot frame could not be verified for window {window_id}: {e:?}"
                            );
                            screenshot_frame_error = Some(e);
                            None
                        }
                    }
                }
            }
        } else {
            None
        };
        if screenshot.is_none() {
            if let Some(message) = backstop_error {
                return finish_backstop_without_screenshot(
                    &view,
                    &self.state.snapshots,
                    (pid, window_id),
                    session_id.as_deref(),
                    screenshot_frame_error.as_ref(),
                    capture_trace.timed_out,
                    message,
                );
            }
        }
        let post_capture_deadline = post_capture_deadline
            .unwrap_or_else(|| std::time::Instant::now() + POST_CAPTURE_PROBE_BUDGET);

        let screenshot_dims = screenshot.as_ref().map(|shot| shot.image.size);
        let screenshot_frame = screenshot
            .as_ref()
            .map(|shot| (shot.bounds.clone(), shot.scale));
        let mut content = Vec::new();
        let nodes = tree_result
            .as_ref()
            .map(|r| r.nodes.as_slice())
            .unwrap_or_default();
        let element_count = nodes.iter().filter(|n| n.element_index.is_some()).count();
        let mut summary = format!("window_id={window_id} pid={pid}");
        if let Some(shot) = screenshot.as_mut() {
            content.extend(shot.image.take_content());
            let (w, h) = shot.image.size;
            summary.push_str(&format!(" size={w}x{h}"));
        }
        let tree_md = if let Some(r) = tree_result.as_ref() {
            summary.push_str(&format!(" elements={element_count}\n\n"));
            summary.push_str(&r.tree_markdown);
            r.tree_markdown.clone()
        } else if screenshot.is_some() {
            String::new()
        } else {
            let timings = WindowStateTimings {
                preflight: preflight_ms,
                revalidation: revalidation_ms,
                ax_launch_wait: ax_launch_wait_ms,
                ax_walk: ax_walk_ms,
                capture_total: capture_trace.elapsed_ms,
                capture_attempts: capture_trace.attempts,
                encode: encode_ms,
                total: elapsed_ms(call_started),
            };
            if should_log_window_state_timings(&timings) {
                tracing::warn!(
                    pid,
                    window_id,
                    capture_backend = ?capture_trace.backend,
                    capture_timed_out = capture_trace.timed_out,
                    preflight_ms = timings.preflight,
                    revalidation_ms = timings.revalidation,
                    ax_launch_wait_ms = timings.ax_launch_wait,
                    ax_walk_ms = timings.ax_walk,
                    capture_total_ms = timings.capture_total,
                    encode_ms = timings.encode,
                    total_ms = timings.total,
                    attempts = %format_attempts_summary(&timings.capture_attempts),
                    "get_window_state timing summary"
                );
            }
            let mut structured = serde_json::json!({
                "window_id": window_id,
                "pid": pid,
            });
            if let Some(ref error) = screenshot_frame_error {
                if scope_matched {
                    record_screenshot_only_failure(
                        &view,
                        &self.state.snapshots,
                        (pid, window_id),
                        session_id.as_deref(),
                        error,
                        capture_trace.timed_out,
                    );
                }
                apply_screenshot_frame_error(&mut structured, error);
            }
            publish_capture_timings(
                &mut structured,
                &timings,
                capture_trace.backend,
                should_capture,
                capture_trace.timed_out,
            );
            return ToolResult::error(
                "No content produced (neither AX tree nor screenshot succeeded)",
            )
            .with_structured(structured);
        };
        content.push(Content::text(summary));
        append_screenshot_unavailable_note(
            &mut content,
            should_capture,
            screenshot.is_some(),
            screenshot_frame_error.as_ref(),
            capture_trace.timed_out,
        );

        // WindowServer's word on the window now that the walk and the capture
        // are over: reuse the request-scoped description already fetched for
        // screenshot validation when `should_capture` ran, or perform one
        // bounded lookup off the async runtime (`on_current_space` was already
        // resolved during preflight).
        let live_lookup = match live_lookup {
            Some(lookup) => lookup,
            None => {
                let budget =
                    remaining_until(post_capture_deadline).unwrap_or(std::time::Duration::ZERO);
                run_bounded(budget, move || crate::windows::describe_window(window_id)).await
            }
        };
        let live = match &live_lookup {
            BoundedRead::Resolved(info) => info.as_ref(),
            BoundedRead::TimedOut => None,
        };
        if let Some(live_info) = live {
            if live_info.pid != pid {
                crate::windows::invalidate_window_description(window_id);
                let scope = crate::ax::WindowScope::OwnerPidMismatch {
                    owner_pid: live_info.pid,
                    owner_app_name: live_info.app_name.clone(),
                };
                if let Some(refusal) = window_scope_refusal(pid, window_id, &scope) {
                    return refusal;
                }
            } else {
                crate::events::adopt_observed_window(live_info);
            }
        } else if preflight_from_cache
            && matches!(live_lookup, BoundedRead::Resolved(None))
            && !scope_matched
        {
            crate::windows::invalidate_window_description(window_id);
            if let Some(refusal) =
                window_scope_refusal(pid, window_id, &crate::ax::WindowScope::NotFound)
            {
                return refusal;
            }
        }
        // The size the image was validated against, or the live one when this
        // read took no image. Both use the live display's scale; omit geometry
        // (fail closed) if the display-scale lookup exceeds the post-capture
        // budget.
        let geometry = if !observation_only && screenshot_frame_error.is_none() {
            if let Some(live_info) = live {
                let scale_target = live_info.clone();
                let budget =
                    remaining_until(post_capture_deadline).unwrap_or(std::time::Duration::ZERO);
                match run_bounded(budget, move || {
                    crate::capture::window_display_scale(&scale_target)
                })
                .await
                {
                    BoundedRead::Resolved(scale) => {
                        let bounds = screenshot_frame
                            .as_ref()
                            .map_or(&live_info.bounds, |(captured, _)| captured);
                        Some(WindowGeometry::new((bounds.width, bounds.height), scale))
                    }
                    BoundedRead::TimedOut => {
                        tracing::warn!(
                            pid,
                            window_id,
                            "window_display_scale timed out after capture; omitting geometry"
                        );
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };
        let frame_input = frame_update(
            screenshot_resize_scale,
            geometry,
            screenshot_frame_error.as_ref(),
            capture_trace.timed_out,
        );
        // A screenshot-only read adds an image but no new element rows, so it
        // refreshes the frame and keeps the current tokens valid. An unresolved
        // AX scope retires stale AX element tokens, while `frame_input` passes
        // through unmodified so a WindowServer-verified screenshot remains
        // usable for pixel actions (and failed captures record `capture_failed`).
        let rows = scoped_snapshot_rows(window_scope.as_ref(), prepared_snapshot);
        let update = view.snapshot(
            &self.state.snapshots,
            (pid, u64::from(window_id)),
            session_id.as_deref(),
            rows,
            frame_input,
        );
        let snapshot_id = update.id;
        // The capture registry holds PNG captures only; gate on recorded
        // capture state rather than `snapshot_id` so AxUnresolved and
        // tree-less reads still publish `capture_id` while tokens stay retired.
        let capture_id = match publish_window_capture(
            &self.state.capture_bindings,
            &call,
            (pid, window_id),
            &update,
            jpeg,
            screenshot.as_mut(),
        ) {
            Ok(capture_id) => capture_id,
            Err(error) => return error,
        };

        let mut tree = Projection::new(
            nodes
                .iter()
                .filter(|_| scope_matched)
                .map(crate::ax::tree::AXNode::row),
            snapshot_id,
            view.key.query.as_deref(),
            &tree_md,
        );
        if !scope_matched || tree_result.is_none() {
            tree.total = element_count;
            tree.observations = None;
        }
        if let (Some((bounds, _)), Some((width, _))) = (screenshot_frame.as_ref(), screenshot_dims)
        {
            if bounds.width > 0.0 {
                tree.elements = cua_driver_core::element_frame::with_screenshot_frames(
                    tree.elements,
                    (bounds.x, bounds.y),
                    f64::from(width) / bounds.width,
                );
            }
        }
        let mut structured = serde_json::json!({"window_id": window_id, "pid": pid});
        // AX child reads can fail independently of the element/depth caps.
        tree.publish(&mut structured, Platform::Macos, tree_md, false);
        if let Some(r) = tree_result.as_ref() {
            r.walk.apply(&mut structured);
        }
        update.append(&mut content, &mut structured);

        if let Some(summary) = tree_result
            .as_ref()
            .and_then(|result| result.ax_enumeration.as_ref())
        {
            structured["ax_enumeration"] = serde_json::json!({
                "children_count": summary.children_count,
                "windows_count": summary.windows_count,
                "union_count": summary.union_count,
                "ax_window_count": summary.ax_window_count,
                "mapped_window_count": summary.mapped_window_count,
            });
        }
        // Best-effort-background ladder, rung (2). Both rungs point the agent at
        // the same next move: an empty AX tree means element_index has nothing
        // to bind to, so the deliberate action is an element px action — read
        // the screenshot already in this response and click by pixel (x,y).
        // macOS can pixel-target in the background, so the recommendation is
        // `px`, not `foreground`.
        let degradation = degradation_for(
            tree_result.is_some(),
            element_count,
            window_scope.as_ref(),
            tree_result.as_ref().and_then(|r| r.walk.stop),
        );
        let observed_screen_locked = if !matches!(degradation, Degradation::None) {
            let budget =
                remaining_until(post_capture_deadline).unwrap_or(std::time::Duration::ZERO);
            Some(run_bounded(budget, crate::session::screen_locked_fresh).await)
        } else {
            None
        };
        let degradation = explain_locked_screen(
            degradation,
            observed_screen_locked == Some(BoundedRead::Resolved(true)),
        );
        match degradation {
            Degradation::None => {}
            Degradation::ScreenLocked => {
                structured["degraded"] = serde_json::json!(true);
                structured["degraded_reason"] = serde_json::json!(format!(
                    "screen_locked: window_id {window_id} has no accessibility tree because {}.",
                    cua_driver_core::background_input::SCREEN_LOCKED_HINT
                ));
                structured["escalation"] = serde_json::json!({
                    "recommended": "wait_for_unlock",
                    "reason": "observation-only while the screen is locked: no delivery \
                               mode can reach the app, and foreground input would go to \
                               the lock screen. Re-snapshot after the Mac is woken and \
                               unlocked."
                });
            }
            Degradation::AxTreeEmpty => {
                structured["degraded"] = serde_json::json!(true);
                structured["degraded_reason"] = serde_json::json!(
                    "ax_tree_empty: the AX walk returned no actionable elements. The \
                     window may be a non-AX surface (canvas/WebGL/custom-drawn) or its \
                     accessibility tree was not ready (Chromium/Electron require an \
                     AX-enable + settle). Do not treat element data as authoritative — \
                     re-snapshot if the app just launched, otherwise switch to the \
                     visual path."
                );
                structured["escalation"] = serde_json::json!({
                    "recommended": "px",
                    "reason": "non-AX surface — act by pixel (x,y) off the screenshot \
                               in this response (an element px action)."
                });
            }
            Degradation::AppUnresponsive => {
                structured["degraded"] = serde_json::json!(true);
                structured["degraded_reason"] =
                    serde_json::json!(crate::ax::responsiveness::unresponsive_reason(pid));
                structured["escalation"] = serde_json::json!({
                    "recommended": "wait",
                    "reason": "the app's main thread is not answering, so no delivery mode \
                               can reach it: background and foreground input both fail \
                               until it recovers. Re-snapshot in a moment; the screenshot \
                               in this response is still the requested window."
                });
            }
            Degradation::AxAppLaunching => {
                structured["degraded"] = serde_json::json!(true);
                structured["degraded_reason"] = serde_json::json!(format!(
                    "ax_app_launching: window_id {window_id} exists and is owned by pid \
                     {pid}, but that app has not finished launching and did not answer \
                     accessibility within the {timeout_ms} ms timeout_ms budget. The tree is \
                     returned EMPTY because the window's accessibility surface is not \
                     available yet."
                ));
                structured["escalation"] = serde_json::json!({
                    "recommended": "foreground",
                    "reason": "observation-only until the app finishes launching: re-snapshot \
                               in a moment or with a larger timeout_ms. Background input \
                               (including px) is refused while the window's AX surface is \
                               unresolved; act with delivery_mode:\"foreground\" only if \
                               you cannot wait."
                });
            }
            Degradation::AxWindowUnresolved {
                ax_window_count,
                ax_windows_error,
            } => {
                // An app's own popup (a menu in its own borderless window) is
                // held in the tree of the window that opened it (#7672).
                let host = if live.is_some_and(|info| info.pid == pid && info.is_on_screen) {
                    if let Some(budget) = remaining_until(post_capture_deadline) {
                        tokio::time::timeout(
                            budget,
                            crate::ax::popup_host::popup_host_window_bounded(pid, window_id),
                        )
                        .await
                        .ok()
                        .flatten()
                    } else {
                        None
                    }
                } else {
                    None
                };
                structured["degraded"] = serde_json::json!(true);
                structured["degraded_reason"] = serde_json::json!(ax_window_unresolved_reason(
                    window_id,
                    pid,
                    ax_window_count,
                    ax_windows_error,
                    host,
                ));
                structured["escalation"] = serde_json::json!({
                    "recommended": "foreground",
                    "reason": ax_window_unresolved_escalation(host),
                });
                if let Some(host) = host {
                    structured["ax_host_window_id"] = serde_json::json!(host);
                }
            }
        }
        // Additive read-only `background_input` capability section (macOS
        // background input v1): the same fresh facts that gate every
        // background mutation, reported per route so an agent can choose
        // before acting. Every action still revalidates — this is advisory,
        // not a promise. Old consumers ignore the extra field.
        // Reuse request-scoped observations from this call, skip full-list
        // WindowServer/Space scans not consumed by the report, and cap any
        // remaining probe to `post_capture_deadline` (omitting the advisory
        // section on timeout rather than stalling or fabricating availability).
        // A display-only frame cannot ground input, so skip the input probe:
        // previews poll several times a second.
        if !view.display_only
            && (observation_only || view.options.retains_background_input(&structured))
        {
            let capture_available = screenshot_dims.is_some();
            let keyboard_action = super::window_keyboard_action(
                cua_driver_core::background_input::BackgroundAction::GenericKey,
            );
            let ax_state = observed_ax_state(tree_result.as_ref(), window_scope.as_ref());
            let facts = match classify_observed_background_facts(
                pid,
                &live_lookup,
                observed_screen_locked,
                ax_state,
            ) {
                FastBackgroundFacts::Ready(facts) => Some(facts),
                FastBackgroundFacts::Unavailable => {
                    tracing::warn!(
                        pid,
                        window_id,
                        "omitting advisory background_input: post-capture probe timed out"
                    );
                    None
                }
                FastBackgroundFacts::NeedsProbe {
                    screen_locked,
                    ax_state,
                    layer,
                    is_on_screen,
                } => {
                    let allow_off_space_probe =
                        needs_off_space_probe(layer, is_on_screen, on_current_space);
                    let matched_window = (ax_state == ObservedAxState::Matched
                        && keyboard_action
                            == cua_driver_core::background_input::BackgroundAction::ExactWindowKeys)
                        .then(|| {
                            nodes
                                .iter()
                                .find(|n| {
                                    n.depth == 0 && n.role == "AXWindow" && n.element.is_some()
                                })
                                .and_then(|n| n.element.clone())
                        })
                        .flatten();
                    let budget =
                        remaining_until(post_capture_deadline).unwrap_or(std::time::Duration::ZERO);
                    match run_bounded(budget, move || {
                        probe_background_facts_within(
                            BackgroundFactsProbeRequest {
                                pid,
                                window_id,
                                screen_locked,
                                ax_state,
                                keyboard_action,
                                allow_off_space_probe,
                                matched_window,
                            },
                            post_capture_deadline,
                        )
                    })
                    .await
                    {
                        BoundedRead::Resolved(BoundedRead::Resolved(facts)) => Some(facts),
                        BoundedRead::Resolved(BoundedRead::TimedOut) | BoundedRead::TimedOut => {
                            tracing::warn!(
                                pid,
                                window_id,
                                "omitting advisory background_input: probe exceeded {} ms budget",
                                POST_CAPTURE_PROBE_BUDGET.as_millis()
                            );
                            None
                        }
                    }
                }
            };
            if let Some(facts) = facts {
                structured["background_input"] =
                    cua_driver_core::background_input::background_input_capability_report(
                        cua_driver_core::background_input::ExactWindowTarget { pid, window_id },
                        &facts,
                        keyboard_action,
                        Some(capture_available),
                    );
            }
        }
        if let Some(shot) = screenshot {
            shot.image.publish(&mut structured, &view, true, capture_id);
        }
        if let Some((bounds, scale)) = screenshot_frame {
            structured["window_bounds"] = serde_json::json!({
                "x": bounds.x,
                "y": bounds.y,
                "width": bounds.width,
                "height": bounds.height
            });
            structured["screenshot_scale"] = serde_json::json!(scale);
        }
        if let Some(error) = screenshot_frame_error {
            apply_screenshot_frame_error(&mut structured, &error);
        }
        // Window identity metadata (additive): the owning app and the window's
        // title for the requested window_id, which name the surface even on the
        // capture-only path, where no AX tree is present to identify it.
        // Omitted per-field when WindowServer reports an empty string.
        if let Some(info) = live {
            if !info.app_name.is_empty() {
                structured["app_name"] = serde_json::json!(info.app_name);
            }
            if !info.title.is_empty() {
                structured["window_title"] = serde_json::json!(info.title);
            }
        }
        if on_current_space == Some(false) {
            structured["on_current_space"] = serde_json::json!(false);
        }
        let chromium = chromium_browser_window(pid);
        // The framework scan reads the app bundle from disk, which can sit on a
        // slow volume: run it off the async worker, and drop the note when it
        // does not finish within the request's `timeout_ms`.
        let own_renderer = on_current_space == Some(false)
            && !chromium
            && matches!(
                tokio::time::timeout(
                    std::time::Duration::from_millis(timeout_ms),
                    tokio::task::spawn_blocking(move || own_renderer_app(pid)),
                )
                .await,
                Ok(Ok(true))
            );
        if let Some(note) = off_space_staleness_note(on_current_space, chromium, own_renderer) {
            structured["off_space_staleness"] = serde_json::json!(note);
            content.push(Content::text(note));
        }
        if nodes.iter().any(crate::ax::tree::AXNode::is_page_content) {
            crate::ax::enablement::web_content_seen(pid);
        }
        if let Some(note) = web_content_pending_note(
            tree_result.as_ref().map(|tree| tree.nodes.as_slice()),
            crate::ax::enablement::web_content_pending(pid),
        ) {
            structured["web_content_pending"] = serde_json::json!(note);
            content.push(Content::text(note));
        }
        cua_driver_core::window_inspection::mark_browser_chrome_capture_coverage(
            &mut structured,
            chromium.then_some(
                cua_driver_core::window_inspection::BrowserChromeCaptureCoverage::MayBeIncomplete,
            ),
        );

        let timings = WindowStateTimings {
            preflight: preflight_ms,
            revalidation: revalidation_ms,
            ax_launch_wait: ax_launch_wait_ms,
            ax_walk: ax_walk_ms,
            capture_total: capture_trace.elapsed_ms,
            capture_attempts: capture_trace.attempts,
            encode: encode_ms,
            total: elapsed_ms(call_started),
        };
        if should_log_window_state_timings(&timings) {
            tracing::warn!(
                pid,
                window_id,
                capture_backend = ?capture_trace.backend,
                capture_timed_out = capture_trace.timed_out,
                preflight_ms = timings.preflight,
                revalidation_ms = timings.revalidation,
                ax_launch_wait_ms = timings.ax_launch_wait,
                ax_walk_ms = timings.ax_walk,
                capture_total_ms = timings.capture_total,
                encode_ms = timings.encode,
                total_ms = timings.total,
                attempts = %format_attempts_summary(&timings.capture_attempts),
                "get_window_state timing summary"
            );
        }
        publish_capture_timings(
            &mut structured,
            &timings,
            capture_trace.backend,
            should_capture,
            capture_trace.timed_out,
        );

        let focus_probe = || focused_element_description(pid, tree_result.as_ref());
        view.finish(
            &self.state.snapshots,
            (pid, u64::from(window_id)),
            content,
            structured,
            Some(&focus_probe),
            None,
        )
    }
}

/// Describe the app's focused UI element as `[N] Role "title"` when it is one
/// of the indexed rows of this walk. Called only for a `since` read that found
/// no change.
fn focused_element_description(
    pid: i32,
    tree: Option<&crate::ax::tree::TreeWalkResult>,
) -> Option<String> {
    let focused = crate::ax::bindings::focused_element_of_pid(pid)?;
    let node = tree?
        .nodes
        .iter()
        .find(|node| node.element_index.is_some() && node.element.as_ref() == Some(&focused))?;
    let label = node
        .title
        .as_deref()
        .or(node.description.as_deref())
        .or(node.identifier.as_deref())
        .map(|label| format!(" \"{label}\""))
        .unwrap_or_default();
    Some(format!("[{}] {}{label}", node.element_index?, node.role))
}

/// Turn an unresolvable window scope into a structured refusal, or `None` when
/// the scope is one the caller can still be served (issue #2237).
///
/// Refusing is the point: the pre-fix behaviour returned the app's menu bar
/// under the requested `window_id`, which reads as a healthy snapshot and gets
/// clicked by `element_index`. Both refusals name the exact retry, matching the
/// remedy-in-the-refusal shape the rest of the driver uses.
///
/// The owner pid is REPORTED, not followed: `snapshots`, the element-token
/// registry and snapshot-owned screenshot transform are keyed on the caller-supplied pid, so
/// walking under `owner_pid` while echoing the requested pid would hand back
/// indices the caller replays against the wrong key. One retry with the named
/// pid is correct and cheap.
fn window_scope_refusal(
    pid: i32,
    window_id: u32,
    scope: &crate::ax::WindowScope,
) -> Option<ToolResult> {
    use crate::ax::WindowScope;
    match scope {
        // Resolved, or resolvable-as-degraded — the caller gets a response.
        WindowScope::Matched | WindowScope::AxUnresolved { .. } => None,
        WindowScope::NotFound => {
            // PID existence is a point-in-time observation, not proof of app identity.
            let alive = super::process_exists(pid);
            let suggestion = if alive {
                format!("Call list_windows with pid={pid} for current window_ids.")
            } else {
                format!(
                    "No process was found for pid {pid}. Call list_windows without the old pid \
                     and select the app's current pid and window_id."
                )
            };
            Some(
                ToolResult::error(format!(
                    "window_id {window_id} is not a live window (closed, or the id is stale). \
                     Refusing to return another window's accessibility tree. {suggestion}"
                ))
                .with_structured(serde_json::json!({
                    "code": "window_id_not_found",
                    "pid": pid,
                    "window_id": window_id,
                    "stale_pid_alive": alive,
                    "suggestion": suggestion,
                })),
            )
        }
        WindowScope::OwnerPidMismatch {
            owner_pid,
            owner_app_name,
        } => Some(
            ToolResult::error(format!(
                "window_id {window_id} is owned by pid {owner_pid} (\"{owner_app_name}\"), \
                 not pid {pid}. macOS hosts a sandboxed app's Open/Save panel \
                 out-of-process, so the panel's CGWindowID belongs to the panel service \
                 rather than the app that opened it. Refusing to return pid {pid}'s \
                 accessibility tree for it. Re-call get_window_state with pid={owner_pid} \
                 and the same window_id."
            ))
            .with_structured(serde_json::json!({
                "code": "window_owner_pid_mismatch",
                "pid": pid,
                "window_id": window_id,
                "owner_pid": owner_pid,
                "owner_app_name": owner_app_name,
                "suggestion": format!(
                    "window_id {window_id} is owned by pid {owner_pid}, not pid {pid} \
                     (macOS hosts sandboxed Open/Save panels out-of-process). Re-call \
                     get_window_state with pid={owner_pid} and the same window_id."
                )
            })),
        ),
    }
}

/// Which degradation rung a snapshot lands on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Degradation {
    /// Clean snapshot — no `degraded` field is emitted.
    None,
    /// A walk ran and produced no actionable elements.
    AxTreeEmpty,
    /// The requested window is live and owned by this pid, but no AXWindow
    /// claims its CGWindowID, so the walk deliberately covered nothing.
    AxWindowUnresolved {
        ax_window_count: usize,
        ax_windows_error: Option<crate::ax::bindings::AXError>,
    },
    /// The window scope is unresolved because the app is still launching and
    /// did not answer accessibility within the caller's budget.
    AxAppLaunching,
    /// The app stopped answering accessibility requests (its main thread is
    /// blocked), before or during the walk. Outranks the window-scope rungs:
    /// an unresolved window is then a symptom, not the cause (#9253).
    AppUnresponsive,
    /// The session's screen is locked (screen saver, display sleep or a
    /// lock). macOS then reports no AXWindows for any app, so an empty or
    /// unresolved tree has this cause rather than the app's own state.
    ScreenLocked,
}

/// Name the locked screen as the cause of an empty or unresolved tree.
/// `locked` is only probed when the walk already degraded.
fn explain_locked_screen(degradation: Degradation, locked: bool) -> Degradation {
    if locked && degradation != Degradation::None {
        Degradation::ScreenLocked
    } else {
        degradation
    }
}

/// Decide the degradation rung. Pure: `walk_attempted` is false in the
/// screenshot-only path (an empty tree is expected there, not degraded), and
/// the unresolved-scope rung outranks the generic empty-tree rung because it
/// explains *why* the tree is empty.
fn degradation_for(
    walk_attempted: bool,
    element_count: usize,
    scope: Option<&crate::ax::WindowScope>,
    walk_stop: Option<cua_driver_core::walk_budget::WalkStop>,
) -> Degradation {
    use cua_driver_core::walk_budget::WalkStop;
    if !walk_attempted {
        return Degradation::None;
    }
    if walk_stop == Some(WalkStop::AppUnresponsive) {
        return Degradation::AppUnresponsive;
    }
    let app_lookup_timed_out = walk_stop == Some(WalkStop::AppLookupTimeout);
    if let Some(crate::ax::WindowScope::AxUnresolved {
        ax_window_count,
        ax_windows_error,
    }) = scope
    {
        if app_lookup_timed_out {
            return Degradation::AxAppLaunching;
        }
        return Degradation::AxWindowUnresolved {
            ax_window_count: *ax_window_count,
            ax_windows_error: *ax_windows_error,
        };
    }
    if element_count == 0 {
        return Degradation::AxTreeEmpty;
    }
    Degradation::None
}

fn ax_window_unresolved_reason(
    window_id: u32,
    pid: i32,
    ax_window_count: usize,
    ax_windows_error: Option<crate::ax::bindings::AXError>,
    host_window_id: Option<u32>,
) -> String {
    let evidence = match ax_windows_error {
        Some(error) => format!(
            "reading that pid's AXWindows failed with AXError {error} ({})",
            crate::ax::bindings::ax_error_name(error)
        ),
        None => format!(
            "none of the {ax_window_count} AXWindow element(s) under that pid reports this \
             CGWindowID"
        ),
    };
    let unresolved = format!(
        "ax_window_unresolved: window_id {window_id} exists and is owned by pid {pid}, but \
         {evidence}. The tree is returned EMPTY on purpose: the accessibility elements \
         reachable under this pid belong to other surfaces (the menu bar, other windows), \
         not to the requested window, so presenting them would misground the next action."
    );
    match host_window_id {
        Some(host) => format!(
            "{unresolved} This window is a popup of the app whose elements are in the tree \
             of window_id {host} (ax_host_window_id): call get_window_state with window_id \
             {host} and act on the popup's items by element_token."
        ),
        None => unresolved,
    }
}

/// The `escalation.reason` of an unresolved window, naming the window whose
/// tree holds it when the window is one of the app's own popups.
fn ax_window_unresolved_escalation(host_window_id: Option<u32>) -> String {
    let refused = "observation-only: the screenshot in this response IS the requested \
                   window, but background input (including px) is refused while its AX \
                   surface is unresolved — events could reach a same-process sibling window.";
    match host_window_id {
        Some(host) => format!(
            "{refused} Its elements are in window_id {host}'s tree: snapshot that window and \
             act by element_token, or act with delivery_mode:\"foreground\"."
        ),
        None => format!(
            "{refused} Re-snapshot after the app settles, or act with \
             delivery_mode:\"foreground\"."
        ),
    }
}

#[cfg(test)]
mod window_scope_contract_tests {
    use super::*;
    use crate::ax::WindowScope;
    use cua_driver_core::walk_budget::WalkStop;

    fn panel_mismatch() -> WindowScope {
        WindowScope::OwnerPidMismatch {
            owner_pid: 900,
            owner_app_name: "Open and Save Panel Service".into(),
        }
    }

    fn structured(result: ToolResult) -> serde_json::Value {
        assert_eq!(result.is_error, Some(true), "must be an error result");
        result
            .structured_content
            .expect("refusals carry structured content")
    }

    #[test]
    fn stale_window_id_reports_whether_the_requested_pid_still_exists() {
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let exited = child.id() as i32;
        child.wait().unwrap();

        for (pid, alive) in [(std::process::id() as i32, true), (exited, false)] {
            let s = structured(
                window_scope_refusal(pid, 67340, &WindowScope::NotFound).expect("must refuse"),
            );
            assert_eq!(s["code"], "window_id_not_found");
            assert_eq!(s["pid"], pid);
            assert_eq!(s["window_id"], 67340);
            assert_eq!(s["stale_pid_alive"], alive);
            assert!(s["suggestion"].as_str().unwrap().contains("list_windows"));
        }
    }

    /// Issue #2237's reported case: TextEdit's Open panel window belongs to the
    /// out-of-process panel service. The refusal must name the real owner pid
    /// so the caller can retry, and must NOT redirect on its own (the element
    /// caches are keyed on the caller-supplied pid).
    #[test]
    fn owner_pid_mismatch_names_the_owner_and_the_retry() {
        let refusal = window_scope_refusal(800, 67340, &panel_mismatch()).expect("must refuse");
        let text = format!("{:?}", refusal.content);
        let s = structured(refusal);
        assert_eq!(s["code"], "window_owner_pid_mismatch");
        assert_eq!(s["owner_pid"], 900);
        assert_eq!(s["owner_app_name"], "Open and Save Panel Service");
        assert_eq!(s["pid"], 800, "the requested pid is echoed, not replaced");
        assert!(
            s["suggestion"].as_str().unwrap().contains("pid=900"),
            "the retry must name the owner pid: {}",
            s["suggestion"]
        );
        assert!(
            !text.contains("AXMenuBar"),
            "the refusal must never carry menu-bar content"
        );
    }

    #[test]
    fn resolvable_scopes_are_not_refused() {
        assert!(window_scope_refusal(800, 11, &WindowScope::Matched).is_none());
        assert!(
            window_scope_refusal(
                800,
                11,
                &WindowScope::AxUnresolved {
                    ax_window_count: 2,
                    ax_windows_error: None
                }
            )
            .is_none(),
            "a live same-pid window degrades; it does not error"
        );
    }

    /// The reported failure signature: a wrong-surface walk returns a healthy
    /// non-zero element count, so the pre-fix `element_count == 0` rung stayed
    /// silent. An unresolved scope now degrades on its own evidence.
    #[test]
    fn unresolved_scope_degrades_with_its_own_reason() {
        assert_eq!(
            degradation_for(
                true,
                0,
                Some(&WindowScope::AxUnresolved {
                    ax_window_count: 3,
                    ax_windows_error: None
                }),
                None
            ),
            Degradation::AxWindowUnresolved {
                ax_window_count: 3,
                ax_windows_error: None
            }
        );
    }

    #[test]
    fn an_ax_windows_read_error_is_named_instead_of_a_zero_window_count() {
        let error = Some(crate::ax::bindings::kAXErrorCannotComplete);
        let degradation = degradation_for(
            true,
            0,
            Some(&WindowScope::AxUnresolved {
                ax_window_count: 0,
                ax_windows_error: error,
            }),
            None,
        );
        assert_eq!(
            degradation,
            Degradation::AxWindowUnresolved {
                ax_window_count: 0,
                ax_windows_error: error
            }
        );
        let reason = ax_window_unresolved_reason(800, 11, 0, error, None);
        assert!(reason.contains("AXError -25204 (kAXErrorCannotComplete)"));
        assert!(!reason.contains("none of the 0 AXWindow"));
        assert!(
            ax_window_unresolved_reason(800, 11, 2, None, None).contains("none of the 2 AXWindow")
        );
    }

    /// #7672: an app's own popup window resolves to no AXWindow, but its
    /// elements are in another window's tree. The reason and the escalation
    /// name that window so the agent snapshots it instead of the empty popup.
    #[test]
    fn an_unresolved_popup_names_the_window_whose_tree_holds_it() {
        let reason = ax_window_unresolved_reason(501, 11, 1, None, Some(77));
        assert!(reason.starts_with("ax_window_unresolved: window_id 501"));
        assert!(reason.contains("tree of window_id 77 (ax_host_window_id)"));
        assert!(reason.contains("get_window_state with window_id 77"));
        assert!(ax_window_unresolved_escalation(Some(77)).contains("window_id 77's tree"));
        let plain = ax_window_unresolved_reason(501, 11, 1, None, None);
        assert!(!plain.contains("ax_host_window_id"));
        assert!(ax_window_unresolved_escalation(None).contains("Re-snapshot after the app settles"));
    }

    /// A window that exists before its app answers accessibility is not an
    /// unscoped window: the degradation names the launch instead.
    #[test]
    fn a_launch_that_outlasts_the_budget_degrades_as_app_launching() {
        assert_eq!(
            degradation_for(
                true,
                0,
                Some(&WindowScope::AxUnresolved {
                    ax_window_count: 0,
                    ax_windows_error: None
                }),
                Some(WalkStop::AppLookupTimeout)
            ),
            Degradation::AxAppLaunching
        );
        // A walk cut short for another reason after resolving keeps its rung.
        assert_eq!(
            degradation_for(
                true,
                0,
                Some(&WindowScope::Matched),
                Some(WalkStop::AppLookupTimeout)
            ),
            Degradation::AxTreeEmpty
        );
    }

    /// Screen saver or display sleep: every AXWindows list is empty, so the
    /// window reads as unresolved. The reason names the lock instead, and a
    /// healthy tree is never relabelled.
    #[test]
    fn a_locked_screen_explains_an_empty_or_unresolved_tree() {
        let unresolved = degradation_for(
            true,
            0,
            Some(&WindowScope::AxUnresolved {
                ax_window_count: 0,
                ax_windows_error: None,
            }),
            None,
        );
        assert_eq!(
            explain_locked_screen(unresolved, true),
            Degradation::ScreenLocked
        );
        assert_eq!(explain_locked_screen(unresolved, false), unresolved);
        assert_eq!(
            explain_locked_screen(Degradation::None, true),
            Degradation::None
        );
    }

    #[test]
    fn empty_tree_still_degrades_as_ax_tree_empty() {
        // Back-compat with the pre-existing rung.
        assert_eq!(
            degradation_for(true, 0, Some(&WindowScope::Matched), None),
            Degradation::AxTreeEmpty
        );
    }

    #[test]
    fn resolved_window_with_elements_is_not_degraded() {
        assert_eq!(
            degradation_for(true, 42, Some(&WindowScope::Matched), None),
            Degradation::None
        );
    }

    #[test]
    fn screenshot_only_path_does_not_degrade() {
        assert_eq!(degradation_for(false, 0, None, None), Degradation::None);
    }

    /// #9253: an app whose main thread is blocked read as an unresolved
    /// window (and then as off-Space). The degradation names the real cause,
    /// whether the walk found nothing or stopped part-way.
    #[test]
    fn an_unresponsive_app_degrades_as_app_unresponsive() {
        let unresolved = WindowScope::AxUnresolved {
            ax_window_count: 0,
            ax_windows_error: Some(crate::ax::bindings::kAXErrorCannotComplete),
        };
        assert_eq!(
            degradation_for(true, 0, Some(&unresolved), Some(WalkStop::AppUnresponsive)),
            Degradation::AppUnresponsive
        );
        assert_eq!(
            degradation_for(
                true,
                244,
                Some(&WindowScope::Matched),
                Some(WalkStop::AppUnresponsive)
            ),
            Degradation::AppUnresponsive,
            "a walk the app stopped answering part-way is degraded too"
        );
        // A plain timeout of a responsive app keeps its old rung.
        assert_eq!(
            degradation_for(
                true,
                244,
                Some(&WindowScope::Matched),
                Some(WalkStop::Timeout)
            ),
            Degradation::None
        );
        assert_eq!(
            explain_locked_screen(Degradation::AppUnresponsive, false),
            Degradation::AppUnresponsive
        );
        // A locked screen outranks app_unresponsive, matching
        // `decide_background_input`'s precedence.
        assert_eq!(
            explain_locked_screen(Degradation::AppUnresponsive, true),
            Degradation::ScreenLocked
        );
    }

    /// The capture-only fold-in: get_window_state advertises the new
    /// `include_accessibility_tree` / `max_image_dimension` controls, keeps pid +
    /// window_id required (schema not loosened), and documents the degenerate
    /// both-false case in its description.
    #[test]
    fn schema_advertises_capture_only_controls() {
        let d = cua_driver_core::os_backend::Operation::Window
            .definition(cua_driver_contract::Platform::Macos);
        let props = &d.input_schema["properties"];
        assert!(
            props.get("include_accessibility_tree").is_some(),
            "schema must advertise include_accessibility_tree"
        );
        assert_eq!(props["max_image_dimension"]["minimum"], 0);
        let required: Vec<&str> = d.input_schema["required"]
            .as_array()
            .expect("required array")
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(
            required.contains(&"pid") && required.contains(&"window_id"),
            "pid and window_id must stay required: {required:?}"
        );
    }

    #[test]
    fn schema_advertises_single_tree_and_diff_controls() {
        let d = cua_driver_core::os_backend::Operation::Window
            .definition(cua_driver_contract::Platform::Macos);
        let props = &d.input_schema["properties"];
        assert_eq!(
            props["tree_format"]["enum"],
            serde_json::json!(["markdown", "elements", "both"])
        );
        for name in ["since", "verbose", "full_output"] {
            assert!(props.get(name).is_some(), "schema must advertise {name}");
        }
        assert_eq!(d.input_schema["additionalProperties"], false);
        let capture_timeout = &props["capture_timeout_ms"];
        assert_eq!(capture_timeout["type"], "integer");
        assert_eq!(capture_timeout["minimum"], 500);
        assert_eq!(capture_timeout["maximum"], 30_000);
        assert_eq!(capture_timeout["default"], 5_000);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok_outcome(
        image: crate::capture::CapturedImage,
        backend: crate::capture::CaptureBackend,
        ms: u64,
    ) -> crate::capture::WindowCaptureOutcome {
        crate::capture::WindowCaptureOutcome {
            result: Ok(image),
            native_size: None,
            backend: Some(backend),
            verified_window: None,
            timed_out: false,
            elapsed_ms: ms,
            attempts: vec![crate::capture::CaptureAttempt {
                backend,
                ms,
                outcome: crate::capture::CaptureAttemptOutcome::Ok,
                retake: false,
                detail: None,
            }],
        }
    }

    fn err_outcome(reason: &str, timed_out: bool, ms: u64) -> crate::capture::WindowCaptureOutcome {
        crate::capture::WindowCaptureOutcome {
            result: Err(anyhow::anyhow!("{reason}")),
            native_size: None,
            backend: None,
            verified_window: None,
            timed_out,
            elapsed_ms: ms,
            attempts: vec![crate::capture::CaptureAttempt {
                backend: crate::capture::CaptureBackend::Screencapturekit,
                ms,
                outcome: if timed_out {
                    crate::capture::CaptureAttemptOutcome::Timeout
                } else {
                    crate::capture::CaptureAttemptOutcome::Error
                },
                retake: false,
                detail: Some(reason.into()),
            }],
        }
    }

    /// Clicks map through the native size, so a frame the GPU already scaled
    /// must report the same frame, size and scale as one the encoder resized.
    #[test]
    fn a_gpu_downscaled_capture_keeps_the_native_coordinate_frame() {
        use crate::capture::{CaptureBackend, CapturedImage};
        use cua_driver_core::image_utils::{capped_dimensions, RgbaFrame, ScreenshotEncoding};

        const MAX_DIM: u32 = 156;
        let bounds = crate::windows::WindowBounds {
            x: 40.0,
            y: 25.0,
            width: 151.0,
            height: 94.5,
        };
        let native = (302, 189);
        let raw = |(width, height): (u32, u32)| {
            CapturedImage::Rgba(RgbaFrame {
                width,
                height,
                rgba: vec![255; (width * height * 4) as usize],
            })
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let capture = |size, native_size| {
            let outcome = crate::capture::WindowCaptureOutcome {
                native_size,
                ..ok_outcome(raw(size), CaptureBackend::Screencapturekit, 1)
            };
            let retake = |_: std::time::Instant| err_outcome("no retake expected", false, 1);
            let (frame, _) = verified_capture(7, Some(outcome), &bounds, deadline, retake);
            let (image, w, h, scale) = frame.expect("verified");
            let (_, out_w, out_h) = image.encode(MAX_DIM, ScreenshotEncoding::Png).unwrap();
            ((w, h), scale, (out_w, out_h))
        };

        let scaled = capped_dimensions(native.0, native.1, MAX_DIM);
        assert_eq!(scaled, (156, 98));
        let resized_by_encoder = capture(native, None);
        assert_eq!(resized_by_encoder, (native, 2.0, scaled));
        assert_eq!(capture(scaled, Some(native)), resized_by_encoder);
    }

    #[test]
    fn verified_capture_retakes_only_on_dimension_mismatch_within_budget() {
        use super::super::px_frame::PxFrameError;
        use crate::capture::{CaptureBackend, CapturedImage};
        use std::time::{Duration, Instant};
        use std::{cell::Cell, io::Cursor};

        let png = |w, h| {
            let mut bytes = Cursor::new(Vec::new());
            image::DynamicImage::new_rgba8(w, h)
                .write_to(&mut bytes, image::ImageFormat::Png)
                .unwrap();
            bytes.into_inner()
        };
        let raw = |w: u32, h: u32| {
            CapturedImage::Rgba(cua_driver_core::image_utils::RgbaFrame {
                width: w,
                height: h,
                rgba: vec![0; (w * h * 4) as usize],
            })
        };
        let bounds = crate::windows::WindowBounds {
            x: 0.0,
            y: 0.0,
            width: 4.0,
            height: 4.0,
        };
        let valid = CapturedImage::Png(png(4, 4));
        let budget = Instant::now() + Duration::from_secs(5);

        // Valid prefetch is reused with zero retake calls.
        for prefetched in [valid.clone(), raw(4, 4)] {
            let calls = Cell::new(0);
            let (frame, trace) = verified_capture(
                7,
                Some(ok_outcome(
                    prefetched.clone(),
                    CaptureBackend::Screencapturekit,
                    25,
                )),
                &bounds,
                budget,
                |_| {
                    calls.set(calls.get() + 1);
                    ok_outcome(valid.clone(), CaptureBackend::Screencapture, 10)
                },
            );
            assert_eq!(frame.unwrap(), (prefetched, 4, 4, 1.0));
            assert_eq!(calls.get(), 0);
            assert_eq!(trace.backend, Some(CaptureBackend::Screencapturekit));
            assert!(!trace.timed_out);
            assert_eq!(trace.attempts.len(), 1);
        }

        // Failed, timed-out, or undecodable prefetch is final: never run the chain twice.
        for (prefetched, expect_timeout) in [
            (err_outcome("prefetch failed", false, 40), false),
            (err_outcome("capture timed out", true, 5000), true),
            (
                ok_outcome(
                    CapturedImage::Png(vec![0]),
                    CaptureBackend::Screencapture,
                    15,
                ),
                false,
            ),
        ] {
            let calls = Cell::new(0);
            let (res, trace) = verified_capture(7, Some(prefetched), &bounds, budget, |_| {
                calls.set(calls.get() + 1);
                ok_outcome(valid.clone(), CaptureBackend::Screencapture, 10)
            });
            assert!(matches!(res, Err(PxFrameError::CaptureUnavailable { .. })));
            assert_eq!(calls.get(), 0);
            assert_eq!(trace.backend, None);
            assert_eq!(trace.timed_out, expect_timeout);
        }

        // Dimension mismatch triggers exactly one retake when budget remains.
        let calls = Cell::new(0);
        let (frame, trace) = verified_capture(
            7,
            Some(ok_outcome(raw(3, 4), CaptureBackend::Screencapturekit, 20)),
            &bounds,
            budget,
            |_| {
                calls.set(calls.get() + 1);
                ok_outcome(valid.clone(), CaptureBackend::Screencapture, 35)
            },
        );
        assert_eq!(frame.unwrap(), (valid.clone(), 4, 4, 1.0));
        assert_eq!(calls.get(), 1);
        assert_eq!(trace.backend, Some(CaptureBackend::Screencapture));
        assert_eq!(trace.elapsed_ms, 55);
        assert_eq!(trace.attempts.len(), 2);
        assert!(!trace.attempts[0].retake);
        assert!(trace.attempts[1].retake);

        // Persistent dimension mismatch stops after one retake and returns FrameMismatch.
        let calls = Cell::new(0);
        let (res, trace) = verified_capture(
            7,
            Some(ok_outcome(raw(3, 4), CaptureBackend::Screencapturekit, 20)),
            &bounds,
            budget,
            |_| {
                calls.set(calls.get() + 1);
                ok_outcome(raw(3, 4), CaptureBackend::Screencapturekit, 20)
            },
        );
        assert_eq!(
            res.unwrap_err(),
            PxFrameError::FrameMismatch {
                window_id: 7,
                bounds_width: 4.0,
                bounds_height: 4.0,
                capture_width: 3,
                capture_height: 4,
                scale_x: 0.75,
                scale_y: 1.0,
            }
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(trace.backend, None);
        assert!(!trace.timed_out);

        // Dimension mismatch with an expired deadline fails closed without retaking.
        let expired = Instant::now()
            .checked_sub(Duration::from_millis(1))
            .unwrap();
        let calls = Cell::new(0);
        let (res, trace) = verified_capture(
            7,
            Some(ok_outcome(
                raw(3, 4),
                CaptureBackend::Screencapturekit,
                5000,
            )),
            &bounds,
            expired,
            |_| {
                calls.set(calls.get() + 1);
                ok_outcome(valid.clone(), CaptureBackend::Screencapturekit, 10)
            },
        );
        assert!(matches!(res, Err(PxFrameError::CaptureUnavailable { .. })));
        assert_eq!(calls.get(), 0);
        assert_eq!(trace.backend, None);
        assert!(trace.timed_out);

        // Without prefetch, capture runs once and returns its error on failure.
        let calls = Cell::new(0);
        let (res, trace) = verified_capture(7, None, &bounds, budget, |_| {
            calls.set(calls.get() + 1);
            err_outcome("fresh error", false, 12)
        });
        assert_eq!(
            res.unwrap_err(),
            PxFrameError::CaptureUnavailable {
                window_id: 7,
                reason: "fresh error".into(),
            }
        );
        assert_eq!(calls.get(), 1);
        assert!(!trace.timed_out);
    }

    #[test]
    fn timings_publish_on_success_timeout_and_trigger_slow_or_failure_logging() {
        use crate::capture::{CaptureAttempt, CaptureAttemptOutcome, CaptureBackend};

        let ok_timings = WindowStateTimings {
            preflight: 2,
            revalidation: 0,
            ax_launch_wait: 0,
            ax_walk: 40,
            capture_total: 120,
            capture_attempts: vec![CaptureAttempt {
                backend: CaptureBackend::Screencapturekit,
                ms: 120,
                outcome: CaptureAttemptOutcome::Ok,
                retake: false,
                detail: None,
            }],
            encode: 8,
            total: 140,
        };
        assert!(!should_log_window_state_timings(&ok_timings));

        let mut ok_payload = serde_json::json!({});
        publish_capture_timings(
            &mut ok_payload,
            &ok_timings,
            Some(CaptureBackend::Screencapturekit),
            true,
            false,
        );
        assert_eq!(ok_payload["capture_backend"], "screencapturekit");
        assert_eq!(ok_payload["capture_timed_out"], false);
        assert_eq!(ok_payload["timings_ms"]["preflight"], 2);
        assert_eq!(ok_payload["timings_ms"]["ax_launch_wait"], 0);
        assert_eq!(ok_payload["timings_ms"]["ax_walk"], 40);
        assert_eq!(ok_payload["timings_ms"]["capture_total"], 120);
        assert_eq!(ok_payload["timings_ms"]["encode"], 8);
        assert_eq!(ok_payload["timings_ms"]["total"], 140);
        assert_eq!(
            ok_payload["timings_ms"]["capture_attempts"][0]["outcome"],
            "ok"
        );

        let timeout_timings = WindowStateTimings {
            preflight: 1,
            revalidation: 0,
            ax_launch_wait: 15,
            ax_walk: 30,
            capture_total: 5000,
            capture_attempts: vec![
                CaptureAttempt {
                    backend: CaptureBackend::Screencapturekit,
                    ms: 5000,
                    outcome: CaptureAttemptOutcome::Timeout,
                    retake: false,
                    detail: Some("timed out".into()),
                },
                CaptureAttempt {
                    backend: CaptureBackend::Screencapture,
                    ms: 0,
                    outcome: CaptureAttemptOutcome::SkippedBudget,
                    retake: false,
                    detail: Some("capture deadline expired".into()),
                },
            ],
            encode: 0,
            total: 5010,
        };
        assert!(should_log_window_state_timings(&timeout_timings));

        let mut fail_payload = serde_json::json!({
            "screenshot_frame_valid": false,
            "screenshot_error": super::super::px_frame::error_structured(
                &super::super::px_frame::PxFrameError::CaptureUnavailable {
                    window_id: 7,
                    reason: "timed out".into(),
                }
            )
        });
        publish_capture_timings(&mut fail_payload, &timeout_timings, None, true, true);
        assert_eq!(fail_payload["screenshot_frame_valid"], false);
        assert_eq!(
            fail_payload["screenshot_error"]["code"],
            "px_capture_unavailable"
        );
        assert_eq!(fail_payload["capture_timed_out"], true);
        assert!(fail_payload.get("capture_backend").is_none());
        assert_eq!(fail_payload["timings_ms"]["capture_total"], 5000);

        // Even a fast call logs when a backend attempt did not succeed.
        let fallback_ok = WindowStateTimings {
            capture_attempts: vec![
                CaptureAttempt {
                    backend: CaptureBackend::Screencapturekit,
                    ms: 10,
                    outcome: CaptureAttemptOutcome::Error,
                    retake: false,
                    detail: Some("unavailable".into()),
                },
                CaptureAttempt {
                    backend: CaptureBackend::Screencapture,
                    ms: 80,
                    outcome: CaptureAttemptOutcome::Ok,
                    retake: false,
                    detail: None,
                },
            ],
            total: 100,
            ..Default::default()
        };
        assert!(should_log_window_state_timings(&fallback_ok));
    }

    #[test]
    fn default_view_preserves_timings_and_timeout_metadata_on_tree_only_reply() {
        use cua_driver_core::window_state_view::{self, ViewContext, ViewKey, ViewOptions};

        let opts = ViewOptions::from_args(&json!({})).expect("default view options");
        let ctx = ViewContext {
            pid: 42,
            window_id: 7,
            key: ViewKey {
                query: None,
                max_elements: 250,
                max_depth: Some(25),
            },
            focus_probe: None,
        };
        let mut content = vec![Content::text(
            "window_id=7 pid=42 elements=1\n\n- [0] AXButton \"OK\"",
        )];
        let mut structured = json!({
            "window_id": 7,
            "pid": 42,
            "element_count": 1,
            "tree_markdown": "- [0] AXButton \"OK\"",
            "elements": [],
            "screenshot_frame_valid": false,
            "screenshot_error": super::super::px_frame::error_structured(
                &super::super::px_frame::PxFrameError::CaptureUnavailable {
                    window_id: 7,
                    reason: "window 7 capture failed: capture deadline expired".into(),
                }
            ),
            "_note": "trimmed by default",
        });
        let timings = WindowStateTimings {
            preflight: 1,
            revalidation: 0,
            ax_launch_wait: 0,
            ax_walk: 20,
            capture_total: 5000,
            capture_attempts: vec![],
            encode: 0,
            total: 5005,
        };
        publish_capture_timings(&mut structured, &timings, None, true, true);
        let store =
            cua_driver_core::observations::Observations::<crate::ax::snapshot::AxSnapshot>::new();
        window_state_view::apply(&store, &opts, &ctx, &mut content, &mut structured);

        assert!(structured.get("_note").is_none());
        assert_eq!(structured["capture_timed_out"], true);
        assert_eq!(structured["timings_ms"]["capture_total"], 5000);
        assert_eq!(
            structured["screenshot_error"]["code"],
            "px_capture_unavailable"
        );
        assert_eq!(structured["tree_markdown"], "- [0] AXButton \"OK\"");
        assert!(content
            .iter()
            .all(|part| matches!(part, Content::Text { .. })));
    }

    const GEOMETRY: Option<WindowGeometry> = Some(WindowGeometry {
        width: 800.0,
        height: 600.0,
        display_scale: 2.0,
    });

    #[test]
    fn failed_capture_keeps_tree_valid_emits_notice_and_records_capture_failed() {
        use super::super::px_frame::{self, PxFrameError};
        use crate::ax::snapshot::AxSnapshot;
        use cua_driver_core::{
            element_token::format_snapshot_id,
            os_backend::WindowView,
            window_state_view::{ViewKey, ViewOptions},
        };

        // Keep screenshot_error_code aligned with px_frame::error_structured for every variant.
        for error in [
            PxFrameError::WindowNotFound { window_id: 7 },
            PxFrameError::CaptureUnavailable {
                window_id: 7,
                reason: "timed out".into(),
            },
            PxFrameError::FrameMismatch {
                window_id: 7,
                bounds_width: 100.0,
                bounds_height: 100.0,
                capture_width: 50,
                capture_height: 100,
                scale_x: 0.5,
                scale_y: 1.0,
            },
        ] {
            assert_eq!(
                px_frame::error_structured(&error)["code"],
                screenshot_error_code(&error)
            );
        }

        // Omitted or present screenshot does not append the unavailable notice.
        let mut omitted_content = vec![Content::text(
            "window_id=7 pid=42 elements=1\n\n- [0] AXButton \"OK\"",
        )];
        append_screenshot_unavailable_note(&mut omitted_content, false, false, None, false);
        append_screenshot_unavailable_note(&mut omitted_content, true, true, None, false);
        assert_eq!(omitted_content.len(), 1);
        assert_eq!(
            frame_update(Some(2.0), GEOMETRY, None, false),
            FrameUpdate::Captured {
                scale: 2.0,
                geometry: GEOMETRY,
            }
        );
        assert_eq!(
            frame_update(None, GEOMETRY, None, false),
            FrameUpdate::Omitted { geometry: GEOMETRY }
        );

        let state = ToolState::new(false, false, None);
        // Seed a prior captured frame at the same logical size to verify a failed
        // capture does not carry it over.
        state.snapshots.record_read(
            42,
            7,
            Some("s1"),
            Rows::Replace(AxSnapshot::from_nodes(&[])),
            frame_update(Some(2.0), GEOMETRY, None, false),
        );

        for (timed_out, error, expected_code) in [
            (
                true,
                PxFrameError::CaptureUnavailable {
                    window_id: 7,
                    reason: "capture deadline expired".into(),
                },
                "px_capture_unavailable",
            ),
            (
                false,
                PxFrameError::FrameMismatch {
                    window_id: 7,
                    bounds_width: 800.0,
                    bounds_height: 600.0,
                    capture_width: 400,
                    capture_height: 600,
                    scale_x: 0.5,
                    scale_y: 1.0,
                },
                "px_frame_mismatch",
            ),
        ] {
            let view = WindowView {
                options: ViewOptions::from_args(&json!({})).expect("default view options"),
                key: ViewKey {
                    query: None,
                    max_elements: 250,
                    max_depth: Some(25),
                },
                observation_only: false,
                display_only: false,
            };
            let mut content = vec![Content::text(
                "window_id=7 pid=42 elements=1\n\n- [0] AXButton \"OK\"",
            )];
            append_screenshot_unavailable_note(&mut content, true, false, Some(&error), timed_out);
            let frame_input = frame_update(None, None, Some(&error), timed_out);
            let update = view.snapshot(
                &state.snapshots,
                (42, 7),
                Some("s1"),
                Some(AxSnapshot::from_nodes(&[])),
                frame_input,
            );
            let sid = update.id.expect("snapshot recorded");
            let mut structured = json!({
                "window_id": 7,
                "pid": 42,
                "element_count": 1,
                "tree_markdown": "- [0] AXButton \"OK\"",
                "elements": [],
                "snapshot_id": format_snapshot_id(sid),
            });
            update.append(&mut content, &mut structured);
            apply_screenshot_frame_error(&mut structured, &error);
            publish_capture_timings(
                &mut structured,
                &WindowStateTimings::default(),
                None,
                true,
                timed_out,
            );

            let result = view.finish(&state.snapshots, (42, 7), content, structured, None, None);
            assert_ne!(result.is_error, Some(true));
            let body = result.structured_content.expect("structured content");
            assert_eq!(body["screenshot_frame_valid"], false);
            assert_eq!(body["screenshot_error"]["code"], expected_code);
            assert_eq!(body["capture_timed_out"], timed_out);

            let combined_text: String = result
                .content
                .iter()
                .filter_map(|part| match part {
                    Content::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                combined_text.contains("- [0] AXButton \"OK\""),
                "{combined_text}"
            );
            let expected_notice = format!(
                "Screenshot unavailable ({expected_code}, capture_timed_out={timed_out}); \
                 accessibility tree is valid, pixel actions require a fresh screenshot."
            );
            assert!(combined_text.contains(&expected_notice), "{combined_text}");

            let refusal = state
                .snapshots
                .screenshot_context(42, Some(7), Some("s1"))
                .expect_err("failed capture must retire pixel frame");
            let refusal_body = refusal.structured_content.expect("refusal structured");
            assert_eq!(refusal_body["code"], "screenshot_context_missing");
            assert_eq!(refusal_body["effect"], "refused");
            assert_eq!(refusal_body["reason"], "capture_failed");
            assert_eq!(refusal_body["capture_error_code"], expected_code);
            assert_eq!(refusal_body["capture_timed_out"], timed_out);
        }
    }

    #[tokio::test]
    async fn capture_task_join_error_populates_screenshot_error_and_capture_failed() {
        use super::super::px_frame::PxFrameError;
        use crate::ax::snapshot::AxSnapshot;
        use cua_driver_core::{
            os_backend::WindowView,
            window_state_view::{ViewKey, ViewOptions},
        };

        let join_res = tokio::task::spawn_blocking(|| -> CaptureTaskOutput {
            panic!("simulated screenshot worker panic");
        })
        .await;
        let (res, trace, encode_ms) = unwrap_capture_task(7, join_res);
        assert_eq!(encode_ms, 0);
        assert!(trace.backend.is_none());
        assert!(!trace.timed_out);
        let error = res.err().expect("join error must map to PxFrameError");
        assert!(
            matches!(
                &error,
                PxFrameError::CaptureUnavailable { window_id: 7, reason }
                    if reason.contains("screenshot task failed")
            ),
            "unexpected error: {error:?}"
        );

        let mut structured = json!({});
        apply_screenshot_frame_error(&mut structured, &error);
        assert_eq!(structured["screenshot_frame_valid"], false);
        assert_eq!(
            structured["screenshot_error"]["code"],
            "px_capture_unavailable"
        );

        let state = ToolState::new(false, false, None);
        let view = WindowView {
            options: ViewOptions::from_args(&json!({})).expect("default view options"),
            key: ViewKey {
                query: None,
                max_elements: 250,
                max_depth: Some(25),
            },
            observation_only: false,
            display_only: false,
        };
        view.snapshot(
            &state.snapshots,
            (42, 7),
            Some("s1"),
            Some(AxSnapshot::from_nodes(&[])),
            frame_update(None, None, Some(&error), trace.timed_out),
        );
        let refusal = state
            .snapshots
            .screenshot_context(42, Some(7), Some("s1"))
            .expect_err("join error must record CaptureFailed");
        let body = refusal.structured_content.expect("refusal structured");
        assert_eq!(body["code"], "screenshot_context_missing");
        assert_eq!(body["reason"], "capture_failed");
        assert_eq!(body["capture_error_code"], "px_capture_unavailable");
        assert_eq!(body["capture_timed_out"], false);
    }

    #[test]
    fn screenshot_only_failure_retires_stale_frame_and_preserves_semantic_tokens() {
        use super::super::px_frame::PxFrameError;
        use crate::ax::snapshot::AxSnapshot;
        use cua_driver_core::{
            element_token::{token_for, ResolvedElement},
            os_backend::WindowView,
            window_state_view::{ViewKey, ViewOptions},
        };

        // Only CaptureUnavailable propagates timed_out = true into FrameUpdate::Failed.
        assert_eq!(
            frame_update(
                None,
                None,
                Some(&PxFrameError::WindowNotFound { window_id: 7 }),
                true,
            ),
            FrameUpdate::Failed {
                code: "px_window_not_found".into(),
                timed_out: false,
            }
        );
        assert_eq!(
            frame_update(
                None,
                None,
                Some(&PxFrameError::FrameMismatch {
                    window_id: 7,
                    bounds_width: 800.0,
                    bounds_height: 600.0,
                    capture_width: 400,
                    capture_height: 600,
                    scale_x: 0.5,
                    scale_y: 1.0,
                }),
                true,
            ),
            FrameUpdate::Failed {
                code: "px_frame_mismatch".into(),
                timed_out: false,
            }
        );
        assert_eq!(
            frame_update(
                None,
                None,
                Some(&PxFrameError::CaptureUnavailable {
                    window_id: 7,
                    reason: "capture deadline expired".into(),
                }),
                true,
            ),
            FrameUpdate::Failed {
                code: "px_capture_unavailable".into(),
                timed_out: true,
            }
        );

        let make_view = |observation_only: bool| WindowView {
            options: ViewOptions::from_args(&json!({"include_accessibility_tree": false}))
                .expect("screenshot-only view options"),
            key: ViewKey {
                query: None,
                max_elements: 250,
                max_depth: Some(25),
            },
            observation_only,
            display_only: false,
        };

        let state = ToolState::new(false, false, None);
        let nodes = vec![node(Some(0), "AXButton", Some("OK"), 0, None, None, vec![])];
        let [sid, _] = ["s1", "s2"].map(|session| {
            let rows = AxSnapshot::from_nodes(&nodes);
            let published =
                state
                    .snapshots
                    .publish_for_session(42, 7, rows, Some(session), Some(2.0));
            published.expect("publish snapshot").0
        });

        let unavailable = PxFrameError::CaptureUnavailable {
            window_id: 7,
            reason: "capture deadline expired".into(),
        };

        // observation_only stays a no-op and keeps s1's captured frame intact.
        let obs_update = record_screenshot_only_failure(
            &make_view(true),
            &state.snapshots,
            (42, 7),
            Some("s1"),
            &unavailable,
            true,
        );
        assert!(
            obs_update.id.is_none() && !obs_update.refreshed && obs_update.invalidated.is_empty()
        );
        assert_eq!(
            state
                .snapshots
                .screenshot_context(42, Some(7), Some("s1"))
                .expect("observation_only must keep prior frame")
                .scale,
            2.0
        );

        // Normal screenshot-only failure retires s1's stale frame in place while
        // keeping its semantic element tokens valid and leaving s2 untouched.
        let update = record_screenshot_only_failure(
            &make_view(false),
            &state.snapshots,
            (42, 7),
            Some("s1"),
            &unavailable,
            true,
        );
        assert!(update.id.is_none() && !update.refreshed && update.invalidated.is_empty());
        let refusal = state
            .snapshots
            .screenshot_context(42, Some(7), Some("s1"))
            .expect_err("screenshot-only failure must retire stale frame");
        let body = refusal.structured_content.expect("refusal structured");
        assert_eq!(body["code"], "screenshot_context_missing");
        assert_eq!(body["effect"], "refused");
        assert_eq!(body["reason"], "capture_failed");
        assert_eq!(body["capture_error_code"], "px_capture_unavailable");
        assert_eq!(body["capture_timed_out"], true);
        assert!(matches!(
            state
                .snapshots
                .resolve(
                    42,
                    &json!({ "element_token": token_for(sid, 0), "_session_id": "s1" }),
                )
                .expect("semantic token must remain valid"),
            ResolvedElement::Element {
                window_id: 7,
                element_index: 0,
                ..
            }
        ));
        assert_eq!(
            state
                .snapshots
                .screenshot_context(42, Some(7), Some("s2"))
                .expect("other session frame stays intact")
                .scale,
            2.0
        );

        // WindowNotFound after a timed-out prefetch never suggests bumping capture_timeout_ms.
        record_screenshot_only_failure(
            &make_view(false),
            &state.snapshots,
            (42, 7),
            Some("s1"),
            &PxFrameError::WindowNotFound { window_id: 7 },
            true,
        );
        let gone = state
            .snapshots
            .screenshot_context(42, Some(7), Some("s1"))
            .expect_err("window_not_found keeps frame missing");
        let gone_body = gone.structured_content.expect("refusal structured");
        assert_eq!(gone_body["reason"], "capture_failed");
        assert_eq!(gone_body["capture_error_code"], "px_window_not_found");
        assert_eq!(gone_body["capture_timed_out"], false);
        let gone_text: String = gone
            .content
            .iter()
            .filter_map(|part| match part {
                Content::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(!gone_text.contains("capture_timeout_ms"), "{gone_text}");
    }

    #[test]
    fn a_capture_is_prefetched_only_when_a_tree_walk_can_overlap_it() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            assert!(prefetch_capture(true, false, || 1).is_none());
            assert!(prefetch_capture(false, true, || 1).is_none());
            assert!(prefetch_capture(false, false, || 1).is_none());
            let handle = prefetch_capture(true, true, || 7).expect("prefetched");
            assert_eq!(handle.await.unwrap(), 7);
        });
    }

    /// Each side waits for the other to have started. They can only both
    /// finish if the capture is running while the walk runs; a capture that
    /// follows the walk would leave both waiting out the timeout.
    #[test]
    fn a_prefetched_capture_overlaps_the_tree_walk() {
        use std::sync::mpsc;
        use std::time::Duration;
        const LIMIT: Duration = Duration::from_secs(10);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (capture_started, capture_seen) = mpsc::channel::<()>();
        let (walk_started, walk_seen) = mpsc::channel::<()>();
        let (capture_ok, walk_ok) = rt.block_on(async {
            let capture = prefetch_capture(true, true, move || {
                capture_started.send(()).unwrap();
                walk_seen.recv_timeout(LIMIT).is_ok()
            })
            .unwrap();
            let walk = tokio::task::spawn_blocking(move || {
                walk_started.send(()).unwrap();
                capture_seen.recv_timeout(LIMIT).is_ok()
            })
            .await
            .unwrap();
            (capture.await.unwrap(), walk)
        });
        assert!(capture_ok, "the capture never saw the walk start");
        assert!(walk_ok, "the walk never saw the capture start");
    }

    #[test]
    fn only_off_space_chromium_windows_get_the_staleness_note() {
        assert!(off_space_staleness_note(Some(false), true, false).is_some());
        assert!(off_space_staleness_note(Some(false), false, false).is_none());
        assert!(off_space_staleness_note(Some(true), true, false).is_none());
        assert!(off_space_staleness_note(None, true, false).is_none());
    }

    #[test]
    fn only_a_pending_web_app_whose_tree_holds_no_page_gets_the_page_tree_note() {
        let row = |role: &str, in_web_content| crate::ax::tree::AXNode {
            in_web_content,
            ..node(None, role, None, 0, None, None, vec![])
        };
        let chrome = [row("AXToolbar", false), row("AXWebArea", true)];
        let note = web_content_pending_note(Some(&chrome), true).unwrap();
        assert!(note.contains("--force-renderer-accessibility"));
        assert!(note.contains("checks again on every read"));
        assert!(web_content_pending_note(None, true).is_none());
        assert!(web_content_pending_note(Some(&chrome), false).is_none());
        // #10314: the note claimed a page was missing above its own headings.
        let page = [row("AXWebArea", true), row("AXHeading", true)];
        assert!(web_content_pending_note(Some(&page), true).is_none());
    }

    #[test]
    fn an_off_space_own_renderer_window_gets_a_pixels_only_note() {
        let note = off_space_staleness_note(Some(false), false, true).unwrap();
        assert!(note.contains("accessibility tree is the better signal but can lag too"));
        assert!(off_space_staleness_note(Some(true), false, true).is_none());
        assert!(off_space_staleness_note(Some(false), true, true)
            .unwrap()
            .contains("Chromium"));
    }

    /// WeChat 4 bundles ANGLE and no Qt; TextEdit bundles nothing.
    #[test]
    fn bundled_angle_electron_cef_or_qt_marks_an_own_renderer() {
        let wechat = [
            "andromeda.framework",
            "libEGL.dylib",
            "libGLESv2.dylib",
            "owl.framework",
        ];
        assert!(bundles_own_renderer(wechat));
        assert!(bundles_own_renderer(["Electron Framework.framework"]));
        assert!(bundles_own_renderer([
            "QtGui.framework",
            "QtCore.framework"
        ]));
        assert!(!bundles_own_renderer(["Sparkle.framework"]));
        assert!(!bundles_own_renderer(std::iter::empty()));
    }
    use crate::ax::tree::AXNode;
    use serde_json::json;

    #[tokio::test]
    async fn display_only_refuses_accessibility_snapshot_requests() {
        let tool = Arc::new(ToolState::new(false, false, None))
            .tool(cua_driver_core::os_backend::Operation::Window);
        for tree in [None, Some(true)] {
            let mut args = serde_json::json!({"pid": 42, "window_id": 7, "display_only": true});
            if let Some(tree) = tree {
                args["include_accessibility_tree"] = serde_json::json!(tree);
            }
            let result = tool.invoke(args).await;
            assert_eq!(
                serde_json::to_value(result).unwrap(),
                serde_json::to_value(cua_driver_core::protocol::ToolResult::error(
                    "display_only requires include_accessibility_tree:false"
                ))
                .unwrap()
            );
        }
    }

    #[tokio::test]
    async fn invalid_capture_timeout_ms_returns_invalid_arguments() {
        let tool = Arc::new(ToolState::new(false, false, None))
            .tool(cua_driver_core::os_backend::Operation::Window);
        for bad in [json!(499), json!(30_001), json!("5000")] {
            let result = tool
                .invoke(json!({"pid": 42, "window_id": 7, "capture_timeout_ms": bad}))
                .await;
            assert_eq!(result.is_error, Some(true));
            let structured = result.structured_content.expect("structured error");
            assert_eq!(structured["code"], "invalid_arguments");
        }
    }

    fn project(nodes: &[crate::ax::tree::AXNode], snapshot: Option<u32>) -> Projection<'static> {
        Projection::new(
            nodes.iter().map(crate::ax::tree::AXNode::row),
            snapshot,
            None,
            "",
        )
    }

    fn node(
        idx: Option<usize>,
        role: &str,
        title: Option<&str>,
        depth: usize,
        parent: Option<usize>,
        frame: Option<[f64; 4]>,
        actions: Vec<String>,
    ) -> AXNode {
        AXNode {
            element_index: idx,
            role: role.into(),
            title: title.map(|s| s.to_string()),
            value: None,
            description: None,
            placeholder: None,
            subrole: None,
            identifier: None,
            help: None,
            actions,
            custom_actions: vec![],
            element: None,
            depth,
            parent_element_index: parent,
            frame,
            value_state: None,
            value_description: None,
            min_value: None,
            max_value: None,
            enabled: None,
            selected: None,
            url: None,
            in_web_content: false,
        }
    }

    #[test]
    fn elements_match_indexed_node_count() {
        // Mix of indexed + non-indexed nodes; only indexed should surface.
        let nodes = vec![
            node(
                Some(0),
                "AXWindow",
                Some("Doc"),
                0,
                None,
                Some([0.0, 0.0, 800.0, 600.0]),
                vec![],
            ),
            node(None, "AXStaticText", Some("hint"), 1, Some(0), None, vec![]),
            node(
                Some(1),
                "AXButton",
                Some("OK"),
                1,
                Some(0),
                Some([10.0, 20.0, 60.0, 24.0]),
                vec![],
            ),
            node(
                Some(2),
                "AXButton",
                Some("Cancel"),
                1,
                Some(0),
                Some([80.0, 20.0, 60.0, 24.0]),
                vec![],
            ),
        ];
        let elements = project(&nodes, None).elements;
        assert_eq!(
            elements.len(),
            3,
            "non-actionable rows must be filtered out"
        );
        let indices: Vec<u64> = elements
            .iter()
            .map(|e| e["element_index"].as_u64().unwrap())
            .collect();
        assert_eq!(
            indices,
            vec![0, 1, 2],
            "ordering must match DFS / element_index assignment"
        );
    }

    #[test]
    fn display_only_rows_are_observations_without_action_handles() {
        // #2958 / #4526: a label-less static text whose content lives in
        // AXValue is not addressable, so it stays out of `elements` and is
        // published as an observation instead.
        let mut text = node(None, "AXStaticText", None, 1, Some(0), None, vec![]);
        text.value = Some("\u{200e}6".into());
        text.frame = Some([10.0, 20.0, 30.0, 40.0]);
        let mut sheet = node(None, "AXSheet", None, 1, Some(0), None, vec![]);
        sheet.title = None;
        let nodes = vec![
            node(Some(0), "AXGroup", Some("Form"), 0, None, None, vec![]),
            text,
            sheet,
            node(Some(1), "AXButton", Some("OK"), 1, Some(0), None, vec![]),
        ];

        let elements = project(&nodes, Some(3)).elements;
        assert_eq!(elements.len(), 2);
        assert!(elements.iter().all(|e| e.get("display_only").is_none()));

        let observations = project(&nodes, None).observations.unwrap();
        assert_eq!(
            observations.len(),
            1,
            "a text-less sheet row is not an observation"
        );
        let wire = serde_json::to_value(&observations[0]).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({
                "role": "AXStaticText",
                "depth": 1,
                "label": "\u{200e}6",
                "value": "\u{200e}6",
                "frame": {"x": 10.0, "y": 20.0, "w": 30.0, "h": 40.0},
                "parent_index": 0
            })
        );
    }

    #[test]
    fn actionless_axlink_publishes_token_and_metadata_without_enabled_false() {
        let mut inline_link = node(
            Some(0),
            "AXLink",
            Some("Manage Hide My Email..."),
            2,
            None,
            Some([100.0, 200.0, 160.0, 16.0]),
            vec![],
        );
        inline_link.description = Some("Opens Hide My Email".into());
        inline_link.url =
            Some("x-apple.systempreferences:com.apple.preferences.AppleIDPrefPane".into());
        inline_link.enabled = None;

        let mut disabled_link = node(
            Some(1),
            "AXLink",
            Some("Disabled Link"),
            2,
            None,
            Some([100.0, 230.0, 120.0, 16.0]),
            vec!["AXPress".into()],
        );
        disabled_link.enabled = Some(false);

        let zero_size_link = node(None, "AXLink", Some("Hidden Link"), 2, None, None, vec![]);

        let nodes = vec![inline_link, disabled_link, zero_size_link];
        let elements = project(&nodes, Some(5)).elements;
        assert_eq!(elements.len(), 2);
        assert!(elements[0]["element_token"].as_str().is_some());
        assert_eq!(elements[0]["role"], "AXLink");
        assert_eq!(elements[0]["title"], "Manage Hide My Email...");
        assert_eq!(elements[0]["description"], "Opens Hide My Email");
        assert_eq!(elements[0]["label"], "Manage Hide My Email...");
        assert_eq!(
            elements[0]["url"],
            "x-apple.systempreferences:com.apple.preferences.AppleIDPrefPane"
        );
        assert!(elements[0].get("enabled").is_none());
        assert_eq!(elements[1]["enabled"], false);
        assert_eq!(elements[1]["actions"], serde_json::json!(["AXPress"]));

        let observations = project(&nodes, None).observations.unwrap();
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].label.as_deref(), Some("Hidden Link"));
    }

    #[test]
    fn rows_carry_their_ax_identifier_as_automation_id() {
        // Two labels that read alike apart from their text: the identifier
        // tells a caller which one is the staff id.
        let mut caption = node(
            None,
            "AXStaticText",
            Some("Agent:"),
            1,
            Some(0),
            None,
            vec![],
        );
        caption.identifier = Some(String::new());
        let mut agent = node(
            None,
            "AXStaticText",
            Some("RP-20417"),
            1,
            Some(0),
            None,
            vec![],
        );
        agent.identifier = Some("lblAgent".into());
        let mut field = node(
            Some(0),
            "AXTextField",
            Some("Return"),
            1,
            None,
            None,
            vec![],
        );
        field.identifier = Some("dtReturn".into());
        let nodes = vec![field, caption, agent];

        let elements = project(&nodes, Some(3)).elements;
        assert_eq!(elements[0]["automation_id"], "dtReturn");

        let observations = project(&nodes, None).observations.unwrap();
        assert_eq!(
            observations[0].automation_id, None,
            "an empty identifier is absent"
        );
        assert_eq!(observations[1].automation_id.as_deref(), Some("lblAgent"));
        assert_eq!(
            serde_json::to_value(&observations[1]).unwrap()["automation_id"],
            "lblAgent"
        );
    }

    #[test]
    fn elements_shape_carries_role_label_frame_parent_depth() {
        let nodes = vec![node(
            Some(7),
            "AXButton",
            Some("Go"),
            3,
            Some(2),
            Some([1.5, 2.5, 33.0, 44.0]),
            vec![],
        )];
        let entry = &project(&nodes, None).elements[0];
        assert_eq!(entry["element_index"], 7);
        assert_eq!(entry["role"], "AXButton");
        assert_eq!(entry["label"], "Go");
        assert_eq!(entry["depth"], 3);
        assert_eq!(entry["parent_index"], 2);
        let frame = &entry["frame"];
        assert_eq!(frame["x"], 1.5);
        assert_eq!(frame["y"], 2.5);
        assert_eq!(frame["w"], 33.0);
        assert_eq!(frame["h"], 44.0);
    }

    #[test]
    fn non_finite_frames_and_ranges_are_omitted_so_contract_validation_succeeds() {
        let mut bad_element = node(
            Some(0),
            "AXTextArea",
            Some("Body"),
            1,
            None,
            Some([f64::NAN, 10.0, 200.0, 40.0]),
            vec![],
        );
        bad_element.min_value = Some(0.0);
        bad_element.max_value = Some(f64::INFINITY);

        let mut bad_observation = node(
            None,
            "AXStaticText",
            Some("Heading"),
            1,
            Some(0),
            Some([10.0, f64::INFINITY, 120.0, 24.0]),
            vec![],
        );
        bad_observation.value = Some("Heading".into());

        let valid_element = node(
            Some(1),
            "AXButton",
            Some("Save"),
            1,
            None,
            Some([-1200.0, 40.0, 80.0, 28.0]),
            vec![],
        );

        let nodes = vec![bad_element, bad_observation, valid_element];
        let elements = project(&nodes, Some(7)).elements;
        assert!(elements[0].get("frame").is_none());
        assert!(elements[0].get("min").is_none());
        assert!(elements[0].get("max").is_none());
        assert_eq!(
            elements[1]["frame"],
            serde_json::json!({ "x": -1200.0, "y": 40.0, "w": 80.0, "h": 28.0 })
        );

        let observations = project(&nodes, None).observations.unwrap();
        assert_eq!(observations.len(), 1);
        assert!(observations[0].frame.is_none());

        let mut structured = serde_json::json!({
            "window_id": 456,
            "pid": 123,
            "element_count": elements.len(),
            "total_element_count": elements.len(),
            "returned_element_count": elements.len(),
            "elements_complete": false,
            "tree_markdown": "",
            "elements": elements,
        });
        cua_driver_core::element_query::publish_observations(&mut structured, observations, None);
        assert_eq!(
            cua_driver_contract::validate_success_output("get_window_state", structured),
            Ok(true),
            "omitting non-finite frames must pass get_window_state output validation"
        );
    }

    #[test]
    fn elements_surface_value_separately_from_label() {
        // A field with BOTH a title and a value (e.g. WhatsApp's "Compose
        // message" box holding typed text): label is the title, but the typed
        // value must ALSO be exposed so the caller can verify what landed.
        let mut nodes = vec![node(
            Some(0),
            "AXTextArea",
            Some("Compose message"),
            1,
            None,
            None,
            vec![],
        )];
        nodes[0].value = Some("i love u".into());
        let entry = &project(&nodes, None).elements[0];
        assert_eq!(entry["label"], "Compose message", "label stays the title");
        assert_eq!(
            entry["value"], "i love u",
            "value must be surfaced separately"
        );
    }

    #[test]
    fn elements_surface_control_state_fields() {
        // A slider whose AXValue is a CFNumber: `value` comes from the
        // coerced value_state, alongside value_description, min/max,
        // enabled, and selected.
        let mut nodes = vec![node(
            Some(0),
            "AXSlider",
            Some("Stationary noise suppression"),
            1,
            None,
            None,
            vec![],
        )];
        nodes[0].value_state = Some("8".into());
        nodes[0].value_description = Some("8 dB".into());
        nodes[0].min_value = Some(2.0);
        nodes[0].max_value = Some(8.0);
        nodes[0].enabled = Some(true);
        nodes[0].selected = Some(false);
        let entry = &project(&nodes, None).elements[0];
        assert_eq!(
            entry["value"], "8",
            "numeric AXValue surfaces via value_state"
        );
        assert_eq!(entry["value_description"], "8 dB");
        assert_eq!(entry["min"], 2.0);
        assert_eq!(entry["max"], 8.0);
        assert_eq!(entry["enabled"], true);
        assert_eq!(entry["selected"], false);
    }

    #[test]
    fn elements_publish_a_disabled_control() {
        let mut nodes = vec![node(
            Some(0),
            "AXCheckBox",
            Some("Reset"),
            1,
            None,
            Some([10.0, 20.0, 16.0, 16.0]),
            vec!["AXPress".into()],
        )];
        nodes[0].enabled = Some(false);
        let elements = project(&nodes, Some(3)).elements;
        assert_eq!(elements.len(), 1);
        assert_eq!(elements[0]["label"], "Reset");
        assert_eq!(elements[0]["enabled"], false);
        assert_eq!(elements[0]["element_token"], "s00000003:0");
        assert!(elements[0]["frame"].is_object());
    }

    #[test]
    fn elements_surface_inherited_web_content_trust_marker() {
        let mut nodes = vec![node(
            Some(0),
            "AXButton",
            Some("Renderer button"),
            2,
            None,
            None,
            vec![],
        )];
        nodes[0].in_web_content = true;
        let entry = &project(&nodes, None).elements[0];
        assert_eq!(entry["in_web_content"], true);
    }

    #[test]
    fn checkbox_value_state_normalizes_to_selected() {
        let mut nodes = vec![node(
            Some(0),
            "AXCheckBox",
            Some("I agree"),
            0,
            None,
            None,
            vec![],
        )];
        nodes[0].value_state = Some("0".into());
        let entry = &project(&nodes, None).elements[0];
        assert_eq!(entry["selected"], false);
    }

    #[test]
    fn elements_control_state_fields_omitted_when_absent() {
        // Stock behaviour is unchanged for elements without control state.
        let nodes = vec![node(Some(0), "AXButton", Some("OK"), 0, None, None, vec![])];
        let entry = &project(&nodes, None).elements[0];
        for key in [
            "value_description",
            "min",
            "max",
            "enabled",
            "selected",
            "url",
        ] {
            assert!(entry.get(key).is_none(), "{key} must be omitted");
        }
    }

    #[test]
    fn search_field_identities_survive_protocol_conformance() {
        let mut search = node(Some(0), "AXTextField", None, 1, None, None, vec![]);
        search.title = Some("  Search title  ".into());
        search.description = Some("\nSearch description\t".into());
        search.placeholder = Some("  Search chatrooms, participants\n".into());
        search.subrole = Some("\tAXSearchField  ".into());
        search.value = Some("Search-like AXValue".into());
        search.value_state = search.value.clone();

        let entry = search.row().element(None).unwrap();
        let wire = cua_driver_core::mcp_result::conforming_tool_result(
            "get_window_state",
            serde_json::json!({
                "content": [],
                "isError": false,
                "structuredContent": {
                    "pid": 7,
                    "window_id": 9,
                    "elements": [entry],
                }
            }),
        );
        assert_eq!(wire["isError"], false, "{wire}");
        let element = &wire["structuredContent"]["elements"][0];
        assert_eq!(element["title"], "Search title");
        assert_eq!(element["description"], "Search description");
        assert_eq!(element["placeholder"], "Search chatrooms, participants");
        assert_eq!(element["subrole"], "AXSearchField");
        assert_eq!(element["value"], "Search-like AXValue");
    }

    #[test]
    fn element_help_survives_protocol_conformance() {
        for help in [Some("  Open settings\n"), Some("Open"), Some(" \n\t"), None] {
            let mut button = node(Some(0), "AXButton", Some("Open"), 1, None, None, vec![]);
            button.description = Some("Open".into());
            button.help = help.map(str::to_owned);
            let wire = cua_driver_core::mcp_result::conforming_tool_result(
                "get_window_state",
                serde_json::json!({
                    "content": [],
                    "isError": false,
                    "structuredContent": {
                        "pid": 7,
                        "window_id": 9,
                        "elements": [button.row().element(None).unwrap()],
                    }
                }),
            );
            assert_eq!(wire["isError"], false, "{wire}");
            let element = &wire["structuredContent"]["elements"][0];
            match help.map(str::trim).filter(|value| !value.is_empty()) {
                Some(expected) => assert_eq!(element["help"], expected),
                None => assert!(element.get("help").is_none()),
            }
        }
    }

    #[test]
    fn search_field_names_and_send_guard_negatives_keep_distinct_identities() {
        let placeholder_only = {
            let mut field = node(Some(0), "AXTextField", None, 1, None, None, vec![]);
            field.placeholder = Some(" Search chatrooms, participants ".into());
            field.row().element(None).unwrap()
        };
        assert_eq!(
            placeholder_only["placeholder"],
            "Search chatrooms, participants"
        );
        assert!(placeholder_only.get("title").is_none());
        assert!(placeholder_only.get("description").is_none());
        assert!(placeholder_only.get("subrole").is_none());

        let subrole_only = {
            let mut field = node(Some(1), "AXTextField", None, 1, None, None, vec![]);
            field.subrole = Some(" AXSearchField ".into());
            field.row().element(None).unwrap()
        };
        assert_eq!(subrole_only["subrole"], "AXSearchField");
        assert!(subrole_only.get("placeholder").is_none());

        let composer = {
            let mut field = node(
                Some(2),
                "AXTextArea",
                Some("Enter public message"),
                1,
                None,
                None,
                vec![],
            );
            field.placeholder = Some(" Message ".into());
            field.value = Some("Search chatrooms, participants".into());
            field.value_state = field.value.clone();
            field.row().element(None).unwrap()
        };
        assert_eq!(composer["label"], "Enter public message");
        assert_eq!(composer["title"], "Enter public message");
        assert_eq!(composer["placeholder"], "Message");
        assert_eq!(composer["value"], "Search chatrooms, participants");
        assert!(composer.get("subrole").is_none());

        let unnamed = {
            let mut field = node(Some(3), "AXTextField", None, 1, None, None, vec![]);
            field.value = Some("Search chatrooms, participants".into());
            field.value_state = field.value.clone();
            field.row().element(None).unwrap()
        };
        assert_eq!(unnamed["label"], "Search chatrooms, participants");
        assert_eq!(unnamed["value"], "Search chatrooms, participants");
        for key in ["title", "description", "placeholder", "subrole"] {
            assert!(
                unnamed.get(key).is_none(),
                "{key} must not come from AXValue"
            );
        }

        let send_button = node(
            Some(4),
            "AXButton",
            Some("Send"),
            1,
            None,
            Some([600.0, 800.0, 44.0, 32.0]),
            vec!["AXPress".into()],
        )
        .row()
        .element(None)
        .unwrap();
        assert_eq!(send_button["role"], "AXButton");
        assert_eq!(send_button["title"], "Send");
        assert_eq!(
            send_button["frame"],
            serde_json::json!({"x":600.0,"y":800.0,"w":44.0,"h":32.0})
        );
        for key in ["description", "placeholder", "subrole"] {
            assert!(send_button.get(key).is_none());
        }
    }

    #[test]
    fn elements_omit_degenerate_min_max_range() {
        // WebKit reports AXMinValue/AXMaxValue as 0.0/0.0 on non-range
        // controls (checkboxes, radios) — a degenerate range is omitted.
        let mut nodes = vec![node(
            Some(0),
            "AXCheckBox",
            Some("On"),
            0,
            None,
            None,
            vec![],
        )];
        nodes[0].min_value = Some(0.0);
        nodes[0].max_value = Some(0.0);
        let entry = &project(&nodes, None).elements[0];
        assert!(entry.get("min").is_none(), "degenerate min must be omitted");
        assert!(entry.get("max").is_none(), "degenerate max must be omitted");
    }

    #[test]
    fn elements_value_state_falls_back_to_string_value() {
        // String-valued elements keep their `value` even with no value_state.
        let mut nodes = vec![node(Some(0), "AXComboBox", None, 0, None, None, vec![])];
        nodes[0].value = Some("Search".into());
        let entry = &project(&nodes, None).elements[0];
        assert_eq!(entry["value"], "Search");
    }

    #[test]
    fn elements_omit_empty_value() {
        // An empty AXValue must not emit a `value` field (matches the other
        // optional fields' omit-when-absent contract).
        let mut nodes = vec![node(Some(0), "AXButton", Some("OK"), 0, None, None, vec![])];
        nodes[0].value = Some(String::new());
        let entry = &project(&nodes, None).elements[0];
        assert!(entry.get("value").is_none(), "empty value must be omitted");
    }

    #[test]
    fn elements_report_placeholder_apart_from_the_value() {
        // #3786: an empty field's hint is its own field, never its `value`.
        let mut nodes = vec![
            node(Some(0), "AXTextField", None, 0, None, None, vec![]),
            node(Some(1), "AXTextField", None, 0, None, None, vec![]),
        ];
        nodes[0].placeholder = Some("Type here…".into());
        nodes[1].value = Some("hello".into());
        let elements = project(&nodes, None).elements;
        assert!(
            elements[0].get("value").is_none(),
            "an empty field has no value"
        );
        assert_eq!(elements[0]["placeholder"], "Type here…");
        assert_eq!(
            elements[0]["label"], "Type here…",
            "the hint still names it"
        );
        assert_eq!(elements[1]["value"], "hello");
        assert!(elements[1].get("placeholder").is_none());
    }

    #[test]
    fn elements_omit_optional_fields_when_missing() {
        let nodes = vec![node(Some(0), "AXUnknown", None, 0, None, None, vec![])];
        let entry = &project(&nodes, None).elements[0];
        assert!(
            entry.get("label").is_none(),
            "label must be omitted when title/value/desc/id are all empty"
        );
        assert!(
            entry.get("frame").is_none(),
            "frame must be omitted when no rect was captured"
        );
        assert!(
            entry.get("parent_index").is_none(),
            "parent_index must be omitted at the root"
        );
        assert_eq!(entry["role"], "AXUnknown");
        assert_eq!(entry["depth"], 0);
    }

    #[test]
    fn elements_label_fallback_chain() {
        // title missing → description → value → identifier
        let nodes = vec![
            node(Some(0), "AXButton", None, 0, None, None, vec![]),
            node(Some(1), "AXButton", None, 0, None, None, vec![]),
            node(Some(2), "AXButton", None, 0, None, None, vec![]),
        ];
        let mut nodes = nodes;
        nodes[0].description = Some("from-desc".into());
        nodes[1].value = Some("from-val".into());
        nodes[2].identifier = Some("from-id".into());
        let elements = project(&nodes, None).elements;
        assert_eq!(elements[0]["label"], "from-desc");
        assert_eq!(elements[1]["label"], "from-val");
        assert_eq!(elements[2]["label"], "from-id");
    }

    #[test]
    fn build_elements_array_with_token_emits_actions_when_present() {
        let nodes = vec![node(
            Some(0),
            "AXButton",
            Some("OK"),
            1,
            None,
            None,
            vec!["AXPress".to_owned(), "AXShowMenu".to_owned()],
        )];
        let entries = project(&nodes, None).elements;
        assert_eq!(entries[0]["actions"], json!(["AXPress", "AXShowMenu"]));
    }

    #[test]
    fn build_elements_array_with_token_omits_actions_when_empty() {
        let nodes = vec![node(Some(0), "AXButton", Some("OK"), 1, None, None, vec![])];
        let entries = project(&nodes, None).elements;
        assert!(entries[0].get("actions").is_none());
    }

    #[test]
    fn build_elements_array_with_token_emits_element_token_per_row() {
        let cache = crate::ax::snapshot::Snapshots::new();
        let pid = 0x6abc_0001_i32;
        let nodes = vec![
            node(Some(0), "AXButton", Some("A"), 1, None, None, vec![]),
            node(Some(1), "AXButton", Some("B"), 1, None, None, vec![]),
            node(Some(2), "AXButton", Some("C"), 1, None, None, vec![]),
        ];
        let sid = cache.publish(pid, 9, crate::ax::snapshot::AxSnapshot::from_nodes(&nodes));
        let entries = project(&nodes, Some(sid)).elements;
        assert_eq!(entries.len(), 3);
        // Every entry must have BOTH fields (additive contract).
        for e in &entries {
            assert!(
                e.get("element_index").is_some(),
                "element_index must remain"
            );
            let tok = e
                .get("element_token")
                .and_then(|v| v.as_str())
                .expect("element_token must be a string");
            assert!(tok.starts_with('s'), "token must use the 's' prefix: {tok}");
            assert!(tok.contains(':'), "token must be `s{{hex}}:{{idx}}`: {tok}");
        }
        for e in &entries {
            let idx = e["element_index"].as_u64().unwrap() as usize;
            let tok = e["element_token"].as_str().unwrap();
            let (resolved_idx, wid, _) = cache
                .resolve(pid, &serde_json::json!({ "element_token": tok }))
                .expect("token must resolve")
                .into_parts(None);
            assert_eq!(wid, Some(9));
            assert_eq!(resolved_idx, Some(idx));
        }
    }

    #[test]
    fn build_elements_array_with_token_observation_only_has_actions_no_token() {
        let nodes = vec![node(
            Some(0),
            "AXButton",
            Some("OK"),
            1,
            None,
            None,
            vec!["AXPress".to_owned(), "AXShowMenu".to_owned()],
        )];
        let entries = project(&nodes, None).elements;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["actions"], json!(["AXPress", "AXShowMenu"]));
        assert!(
            entries[0].get("element_token").is_none(),
            "observation-only entries must not emit unregistered element_token: {}",
            entries[0]
        );
    }

    fn default_test_view() -> cua_driver_core::os_backend::WindowView {
        use cua_driver_core::{
            os_backend::WindowView,
            window_state_view::{ViewKey, ViewOptions},
        };
        WindowView {
            options: ViewOptions::from_args(&json!({})).expect("default view options"),
            key: ViewKey {
                query: None,
                max_elements: 250,
                max_depth: Some(25),
            },
            observation_only: false,
            display_only: false,
        }
    }

    #[test]
    fn unresolved_ax_scope_with_verified_screenshot_records_captured_frame_and_retires_rows() {
        use crate::ax::snapshot::AxSnapshot;
        use crate::ax::WindowScope;
        use cua_driver_core::element_token::token_for;

        let state = ToolState::new(false, false, None);
        let nodes = vec![node(Some(0), "AXButton", Some("OK"), 0, None, None, vec![])];
        let (prior_sid, _) = state
            .snapshots
            .publish_for_session(42, 7, AxSnapshot::from_nodes(&nodes), Some("s1"), Some(2.0))
            .expect("seed prior snapshot");

        let scope = WindowScope::AxUnresolved {
            ax_window_count: 1,
            ax_windows_error: None,
        };
        let frame_input = frame_update(Some(1.0), GEOMETRY, None, false);
        let rows = scoped_snapshot_rows(Some(&scope), Some(AxSnapshot::from_nodes(&[])));
        let update =
            default_test_view().snapshot(&state.snapshots, (42, 7), Some("s1"), rows, frame_input);

        assert_eq!(
            update.id, None,
            "unresolved AX scope must not mint a new snapshot id"
        );
        assert!(update.recorded && update.frame_captured);
        assert_eq!(update.invalidated, vec![prior_sid]);

        let token_err = state
            .snapshots
            .resolve(
                42,
                &json!({ "element_token": token_for(prior_sid, 0), "_session_id": "s1" }),
            )
            .expect_err("prior AX token must be retired");
        let token_body = token_err
            .structured_content
            .expect("token error structured");
        assert_eq!(token_body["refusal"]["code"], "stale_element_token");

        let ctx = state
            .snapshots
            .screenshot_context(42, Some(7), Some("s1"))
            .expect("verified screenshot must remain recorded for pixel actions");
        assert_eq!(ctx.scale, 1.0);
    }

    fn test_window_capture(
        size: (u32, u32),
        original: (u32, u32),
        encoding: cua_driver_core::image_utils::ScreenshotEncoding,
    ) -> WindowCapture {
        use cua_driver_core::image_utils::ScreenshotEncoding;
        let rgba = image::RgbaImage::from_pixel(size.0, size.1, image::Rgba([1, 2, 3, 255]));
        let mut cursor = std::io::Cursor::new(Vec::new());
        match encoding {
            ScreenshotEncoding::Png => {
                image::DynamicImage::ImageRgba8(rgba)
                    .write_to(&mut cursor, image::ImageFormat::Png)
                    .expect("encode test PNG");
            }
            ScreenshotEncoding::Jpeg { .. } => {
                image::DynamicImage::ImageRgba8(rgba)
                    .to_rgb8()
                    .write_to(&mut cursor, image::ImageFormat::Jpeg)
                    .expect("encode test JPEG");
            }
        }
        let bytes = cursor.into_inner();
        let image = WindowImage::encode(&bytes, size, original, encoding, None)
            .expect("wrap test WindowImage");
        WindowCapture {
            image,
            bytes,
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            scale: 2.0,
        }
    }

    #[test]
    fn unresolved_ax_scope_publishes_capture_id_while_retiring_tokens() {
        use crate::ax::snapshot::AxSnapshot;
        use crate::ax::WindowScope;
        use cua_driver_core::{
            call::Call, element_token::token_for, image_utils::ScreenshotEncoding,
            os_backend::WindowView,
        };

        let state = ToolState::new(false, false, None);
        let session = format!("ax-unresolved-capture-{}", uuid::Uuid::new_v4());
        let call = Call::parse(&json!({ "_session_id": session }));
        let nodes = vec![node(Some(0), "AXButton", Some("OK"), 0, None, None, vec![])];
        let (prior_sid, _) = state
            .snapshots
            .publish_for_session(
                42,
                7,
                AxSnapshot::from_nodes(&nodes),
                call.session(),
                Some(1.0),
            )
            .expect("seed prior snapshot");

        let scope = WindowScope::AxUnresolved {
            ax_window_count: 1,
            ax_windows_error: None,
        };
        let view = default_test_view();
        let rows = scoped_snapshot_rows(Some(&scope), Some(AxSnapshot::from_nodes(&[])));
        let update = view.snapshot(
            &state.snapshots,
            (42, 7),
            call.session(),
            rows,
            frame_update(Some(2.0), GEOMETRY, None, false),
        );
        assert_eq!(update.id, None);
        assert!(update.recorded);
        assert!(update.frame_captured);
        assert_eq!(update.invalidated, vec![prior_sid]);

        // Prior AX element tokens remain retired.
        let token_err = state
            .snapshots
            .resolve(
                42,
                &json!({ "element_token": token_for(prior_sid, 0), "_session_id": session }),
            )
            .expect_err("prior AX token must remain retired");
        assert_eq!(
            token_err.structured_content.expect("structured")["refusal"]["code"],
            "stale_element_token"
        );

        // Verified PNG screenshot still publishes capture_id and is admissible.
        let mut shot = test_window_capture((4, 3), (8, 6), ScreenshotEncoding::Png);
        let capture_id = publish_window_capture(
            &state.capture_bindings,
            &call,
            (42, 7),
            &update,
            false,
            Some(&mut shot),
        )
        .expect("publish should succeed")
        .expect("AxUnresolved verified PNG must mint capture_id");
        assert!(!capture_id.is_empty());
        assert_eq!(
            state
                .capture_bindings
                .admit_window_click(&capture_id, &call, 42, 7, (8, 6), (1.0, 2.0))
                .expect("published capture_id must admit clicks for the target window"),
            (2.0, 4.0)
        );

        // JPEG reads still mint no capture_id.
        let mut jpeg_shot =
            test_window_capture((4, 3), (8, 6), ScreenshotEncoding::Jpeg { quality: 85 });
        let jpeg_id = publish_window_capture(
            &state.capture_bindings,
            &call,
            (42, 7),
            &update,
            true,
            Some(&mut jpeg_shot),
        )
        .expect("JPEG path should succeed");
        assert_eq!(jpeg_id, None);
        assert!(!jpeg_shot.bytes.is_empty());

        // Surface structured and header capture_id without minting snapshot_id.
        let mut content = vec![Content::text("window_id=7 pid=42 size=4x3 elements=0\n\n")];
        let mut structured = json!({
            "window_id": 7,
            "pid": 42,
            "element_count": 0,
            "tree_markdown": "",
            "elements": [],
        });
        update.append(&mut content, &mut structured);
        shot.image
            .publish(&mut structured, &view, true, Some(capture_id.clone()));
        let result = view.finish(&state.snapshots, (42, 7), content, structured, None, None);
        let body = result.structured_content.expect("structured content");
        assert_eq!(body["capture_id"], capture_id);
        assert!(body.get("snapshot_id").is_none());
        let header = match &result.content[0] {
            Content::Text { text, .. } => text.as_str(),
            other => panic!("expected text header, got {other:?}"),
        };
        assert!(
            header.contains(&format!("capture_id={capture_id}")),
            "{header}"
        );

        // Observation-only reads remain unrecorded and mint no capture_id.
        let obs_view = WindowView {
            observation_only: true,
            ..default_test_view()
        };
        let obs_update = obs_view.snapshot(
            &state.snapshots,
            (42, 7),
            call.session(),
            scoped_snapshot_rows(Some(&scope), None),
            frame_update(None, None, None, false),
        );
        assert!(!obs_update.recorded && !obs_update.frame_captured);
        let mut obs_shot = test_window_capture((4, 3), (8, 6), ScreenshotEncoding::Png);
        assert_eq!(
            publish_window_capture(
                &state.capture_bindings,
                &call,
                (42, 7),
                &obs_update,
                false,
                Some(&mut obs_shot),
            )
            .expect("observation-only path should succeed"),
            None
        );
    }

    #[test]
    fn ended_session_and_unrecorded_frame_omit_capture_id() {
        use super::super::px_frame::PxFrameError;
        use crate::ax::WindowScope;
        use cua_driver_core::{call::Call, image_utils::ScreenshotEncoding};

        let state = ToolState::new(false, false, None);
        let ended_session = format!("ax-unresolved-ended-{}", uuid::Uuid::new_v4());
        assert!(cua_driver_core::session::fire_session_end(&ended_session));
        let ended_call = Call::parse(&json!({ "_session_id": ended_session }));
        let scope = WindowScope::AxUnresolved {
            ax_window_count: 0,
            ax_windows_error: None,
        };

        let ended_update = default_test_view().snapshot(
            &state.snapshots,
            (42, 7),
            ended_call.session(),
            scoped_snapshot_rows(Some(&scope), None),
            frame_update(Some(2.0), GEOMETRY, None, false),
        );
        assert_eq!(ended_update.id, None);
        assert!(!ended_update.recorded);
        assert!(!ended_update.frame_captured);
        let mut shot = test_window_capture((4, 3), (8, 6), ScreenshotEncoding::Png);
        let ended_capture_id = publish_window_capture(
            &state.capture_bindings,
            &ended_call,
            (42, 7),
            &ended_update,
            false,
            Some(&mut shot),
        )
        .expect("ended session should skip publication without error");
        assert_eq!(ended_capture_id, None);
        assert!(!shot.bytes.is_empty());

        // A live session whose capture failed also mints no capture_id.
        let live_session = format!("ax-unresolved-failed-{}", uuid::Uuid::new_v4());
        let live_call = Call::parse(&json!({ "_session_id": live_session }));
        let err = PxFrameError::CaptureUnavailable {
            window_id: 7,
            reason: "capture failed".into(),
        };
        let failed_update = default_test_view().snapshot(
            &state.snapshots,
            (42, 7),
            live_call.session(),
            scoped_snapshot_rows(Some(&scope), None),
            frame_update(None, None, Some(&err), false),
        );
        assert_eq!(failed_update.id, None);
        assert!(failed_update.recorded);
        assert!(!failed_update.frame_captured);
        assert_eq!(
            publish_window_capture(
                &state.capture_bindings,
                &live_call,
                (42, 7),
                &failed_update,
                false,
                Some(&mut shot),
            )
            .expect("failed capture should skip publication without error"),
            None
        );
    }

    #[test]
    fn unresolved_ax_scope_with_failed_screenshot_records_capture_failed() {
        use super::super::px_frame::PxFrameError;
        use crate::ax::snapshot::AxSnapshot;
        use crate::ax::WindowScope;

        let state = ToolState::new(false, false, None);
        state
            .snapshots
            .publish_for_session(42, 7, AxSnapshot::from_nodes(&[]), Some("s1"), Some(2.0))
            .expect("seed prior snapshot");

        let scope = WindowScope::AxUnresolved {
            ax_window_count: 0,
            ax_windows_error: Some(crate::ax::bindings::kAXErrorCannotComplete),
        };
        let err = PxFrameError::CaptureUnavailable {
            window_id: 7,
            reason: "capture timed out".into(),
        };
        let frame_input = frame_update(None, None, Some(&err), true);
        let rows = scoped_snapshot_rows(Some(&scope), None);
        let update =
            default_test_view().snapshot(&state.snapshots, (42, 7), Some("s1"), rows, frame_input);
        assert_eq!(update.id, None);
        assert!(update.recorded && !update.frame_captured);

        let refusal = state
            .snapshots
            .screenshot_context(42, Some(7), Some("s1"))
            .expect_err("failed capture must refuse pixel actions");
        let body = refusal.structured_content.expect("refusal structured");
        assert_eq!(body["code"], "screenshot_context_missing");
        assert_eq!(body["reason"], "capture_failed");
        assert_eq!(body["capture_error_code"], "px_capture_unavailable");
        assert_eq!(body["capture_timed_out"], true);
    }

    #[test]
    fn not_found_and_foreign_pid_still_refuse_before_snapshot_write() {
        use crate::ax::snapshot::AxSnapshot;
        use crate::ax::WindowScope;

        let state = ToolState::new(false, false, None);
        let (sid, _) = state
            .snapshots
            .publish_for_session(42, 7, AxSnapshot::from_nodes(&[]), Some("s1"), Some(2.0))
            .expect("seed prior snapshot");
        let prior_ctx = state
            .snapshots
            .screenshot_context(42, Some(7), Some("s1"))
            .expect("prior screenshot context");

        for (scope, expected_code) in [
            (WindowScope::NotFound, "window_id_not_found"),
            (
                WindowScope::OwnerPidMismatch {
                    owner_pid: 99,
                    owner_app_name: "OtherApp".into(),
                },
                "window_owner_pid_mismatch",
            ),
        ] {
            let refusal = window_scope_refusal(42, 7, &scope)
                .expect("NotFound and OwnerPidMismatch must refuse before snapshot write");
            let body = refusal.structured_content.expect("refusal structured");
            assert_eq!(body["code"], expected_code);
            let after_ctx = state
                .snapshots
                .screenshot_context(42, Some(7), Some("s1"))
                .expect("prior snapshot must remain untouched on refusal");
            assert_eq!(after_ctx, prior_ctx);
            assert!(sid > 0);
        }
    }

    #[test]
    fn backstop_timeout_preserves_prefetched_screenshot_as_degraded_snapshot() {
        use crate::ax::WindowScope;
        use cua_driver_core::image_utils::ScreenshotEncoding;
        use cua_driver_core::os_backend::WindowImage;
        use cua_driver_core::walk_budget::WalkStop;

        let backstop = std::time::Duration::from_secs(7);

        // When no screenshot was requested, hitting the backstop returns an error.
        let err = backstop_timeout_fallback(42, 1_000, backstop, false)
            .err()
            .expect("should_capture=false must error on backstop timeout");
        assert_eq!(err.is_error, Some(true));

        // When a screenshot was requested and succeeded, backstop produces an
        // AppUnresponsive + AxUnresolved degraded snapshot with a recorded frame.
        let (tree, message) = backstop_timeout_fallback(42, 1_000, backstop, true)
            .expect("should_capture=true must yield degraded fallback");
        assert!(message.contains("did not return within 7 s"), "{message}");
        assert!(!message.contains("  "), "{message}");
        assert_eq!(tree.walk.stop, Some(WalkStop::AppUnresponsive));
        assert_eq!(
            tree.window_scope,
            Some(WindowScope::AxUnresolved {
                ax_window_count: 0,
                ax_windows_error: Some(crate::ax::bindings::kAXErrorCannotComplete),
            })
        );

        let degradation = degradation_for(true, 0, tree.window_scope.as_ref(), tree.walk.stop);
        assert_eq!(degradation, Degradation::AppUnresponsive);

        let state = ToolState::new(false, false, None);
        let view = default_test_view();
        let rows = scoped_snapshot_rows(tree.window_scope.as_ref(), None);
        let update = view.snapshot(
            &state.snapshots,
            (42, 7),
            Some("s1"),
            rows,
            frame_update(Some(2.0), GEOMETRY, None, false),
        );
        assert_eq!(update.id, None);
        assert_eq!(
            state
                .snapshots
                .screenshot_context(42, Some(7), Some("s1"))
                .expect("degraded backstop snapshot must retain valid screenshot context")
                .scale,
            2.0
        );

        let image = WindowImage::encode(
            &[0x89, b'P', b'N', b'G'],
            (800, 600),
            (1600, 1200),
            ScreenshotEncoding::Png,
            None,
        )
        .expect("encode image");
        let mut structured = json!({
            "window_id": 7,
            "pid": 42,
            "degraded": true,
            "degraded_reason": crate::ax::responsiveness::unresponsive_reason(42),
        });
        image.publish(&mut structured, &view, true, None);
        assert_eq!(structured["degraded"], true);
        assert_eq!(structured["screenshot_frame_valid"], true);
        assert!(structured["degraded_reason"]
            .as_str()
            .unwrap()
            .starts_with("app_unresponsive:"));

        // When the prefetched capture also failed, return the backstop error
        // while retiring rows and recording `capture_failed`.
        let cap_err = super::super::px_frame::PxFrameError::CaptureUnavailable {
            window_id: 7,
            reason: "capture timed out".into(),
        };
        let failed = finish_backstop_without_screenshot(
            &view,
            &state.snapshots,
            (42, 7),
            Some("s1"),
            Some(&cap_err),
            true,
            message.clone(),
        );
        assert_eq!(failed.is_error, Some(true));
        let refusal = state
            .snapshots
            .screenshot_context(42, Some(7), Some("s1"))
            .expect_err("failed capture after backstop must retire prior frame");
        assert_eq!(
            refusal.structured_content.expect("structured")["reason"],
            "capture_failed"
        );
    }
}

#[cfg(test)]
mod post_capture_facts_tests {
    use super::*;
    use crate::ax::WindowScope;
    use crate::capture::{CaptureAttempt, CaptureAttemptOutcome, CaptureBackend, CapturedImage};
    use crate::windows::{WindowBounds, WindowDescription};
    use cua_driver_core::{
        background_input::{
            background_input_capability_report, BackgroundAction, BackgroundTargetFacts,
            ElementAncestry, ExactWindowTarget, WindowServerOwnership,
        },
        walk_budget::{WalkOutcome, WalkStop},
    };
    use std::collections::HashMap;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use std::time::{Duration, Instant};

    const PID: i32 = 42;
    const WID: u32 = 700;

    fn target() -> ExactWindowTarget {
        ExactWindowTarget {
            pid: PID,
            window_id: WID,
        }
    }

    fn report_for(
        facts: &BackgroundTargetFacts,
        action: BackgroundAction,
        capture_available: bool,
    ) -> serde_json::Value {
        background_input_capability_report(target(), facts, action, Some(capture_available))
    }

    fn reference_facts(
        window_server: WindowServerOwnership,
        screen_locked: bool,
        app_unresponsive: bool,
        ax_window_present: bool,
        target_minimized: Option<bool>,
        app_hidden: Option<bool>,
        competing_keyboard_destinations: usize,
    ) -> BackgroundTargetFacts {
        BackgroundTargetFacts {
            window_server,
            ax_window_present,
            target_minimized,
            app_hidden,
            competing_keyboard_destinations,
            element: ElementAncestry::NotAddressed,
            screen_locked,
            locked_on_screen_siblings: screen_locked.then_some(3),
            app_unresponsive,
        }
    }

    fn desc(window_id: u32, pid: i32, layer: i32, is_on_screen: bool) -> WindowDescription {
        WindowDescription {
            window_id,
            pid,
            app_name: "TestApp".into(),
            title: "Main".into(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 600.0,
            },
            layer,
            is_on_screen,
            alpha: 1.0,
        }
    }

    #[derive(Default)]
    struct FakeSource {
        screen_locked: Option<BoundedRead<bool>>,
        has_app: Option<BoundedRead<bool>>,
        app_hidden: Option<BoundedRead<Option<bool>>>,
        listed: Option<BoundedRead<ListedWindow<u32>>>,
        union: Option<BoundedRead<MappedWindowUnion<u32>>>,
        minimized: HashMap<u32, BoundedRead<Option<bool>>>,
        sheets: HashMap<u32, BoundedRead<Vec<u32>>>,
        focused_is_target: Option<BoundedRead<bool>>,
        visible_siblings: HashMap<u32, BoundedRead<bool>>,
        screen_lock_calls: usize,
        listed_calls: usize,
        union_calls: usize,
        last_allow_off_space_probe: Option<bool>,
        app_hidden_calls: usize,
        minimized_calls: Vec<u32>,
        sheet_calls: Vec<u32>,
        focused_calls: usize,
        describe_sibling_calls: Vec<u32>,
    }

    impl FakeSource {
        fn new() -> Self {
            Self {
                screen_locked: Some(BoundedRead::Resolved(false)),
                has_app: Some(BoundedRead::Resolved(true)),
                app_hidden: Some(BoundedRead::Resolved(Some(false))),
                listed: Some(BoundedRead::Resolved(ListedWindow::Found(WID))),
                union: Some(BoundedRead::Resolved((vec![(WID, WID)], true))),
                minimized: HashMap::from([(WID, BoundedRead::Resolved(Some(false)))]),
                sheets: HashMap::new(),
                focused_is_target: Some(BoundedRead::Resolved(true)),
                visible_siblings: HashMap::new(),
                ..Self::default()
            }
        }
    }

    impl BackgroundFactsSource for FakeSource {
        type Window = u32;

        fn is_screen_locked(&mut self) -> BoundedRead<bool> {
            self.screen_lock_calls += 1;
            self.screen_locked
                .expect("unexpected is_screen_locked call")
        }

        fn has_app(&mut self) -> BoundedRead<bool> {
            self.has_app.expect("unexpected has_app call")
        }

        fn read_app_hidden(&mut self) -> BoundedRead<Option<bool>> {
            self.app_hidden_calls += 1;
            self.app_hidden.expect("unexpected read_app_hidden call")
        }

        fn read_window_minimized(&mut self, window: &u32) -> BoundedRead<Option<bool>> {
            self.minimized_calls.push(*window);
            *self
                .minimized
                .get(window)
                .unwrap_or(&BoundedRead::Resolved(None))
        }

        fn find_listed_window(&mut self, _window_id: u32) -> BoundedRead<ListedWindow<u32>> {
            self.listed_calls += 1;
            self.listed.expect("unexpected find_listed_window call")
        }

        fn load_window_union(
            &mut self,
            _window_id: u32,
            allow_off_space_probe: bool,
        ) -> BoundedRead<MappedWindowUnion<u32>> {
            self.union_calls += 1;
            self.last_allow_off_space_probe = Some(allow_off_space_probe);
            self.union
                .clone()
                .expect("unexpected load_window_union call")
        }

        fn window_has_attached_sheet(
            &mut self,
            window: &u32,
            sheet_window_id: u32,
        ) -> BoundedRead<bool> {
            self.sheet_calls.push(*window);
            match self.sheets.get(window) {
                Some(BoundedRead::Resolved(ids)) => {
                    BoundedRead::Resolved(ids.contains(&sheet_window_id))
                }
                Some(BoundedRead::TimedOut) => BoundedRead::TimedOut,
                None => BoundedRead::Resolved(false),
            }
        }

        fn target_is_focused_window(&mut self, _window_id: u32) -> BoundedRead<bool> {
            self.focused_calls += 1;
            self.focused_is_target
                .expect("unexpected target_is_focused_window call")
        }

        fn sibling_is_visible_layer0(&mut self, sibling_id: u32, _pid: i32) -> BoundedRead<bool> {
            self.describe_sibling_calls.push(sibling_id);
            *self
                .visible_siblings
                .get(&sibling_id)
                .unwrap_or(&BoundedRead::Resolved(false))
        }
    }

    fn base_request(
        keyboard_action: BackgroundAction,
        ax_state: ObservedAxState,
        matched_window: Option<u32>,
    ) -> BackgroundFactsProbeRequest<u32> {
        BackgroundFactsProbeRequest {
            pid: PID,
            window_id: WID,
            screen_locked: None,
            ax_state,
            keyboard_action,
            allow_off_space_probe: false,
            matched_window,
        }
    }

    #[test]
    fn post_capture_probe_budget_is_bounded_at_most_500ms() {
        assert!(POST_CAPTURE_PROBE_BUDGET > Duration::ZERO);
        assert!(POST_CAPTURE_PROBE_BUDGET <= Duration::from_millis(500));
        assert!(BACKGROUND_FACTS_REMOTE_TOKEN_CAP <= POST_CAPTURE_PROBE_BUDGET);
    }

    #[tokio::test]
    async fn run_bounded_resolves_fast_calls_and_enforces_deadline() {
        assert_eq!(
            run_bounded(Duration::from_millis(200), || 42).await,
            BoundedRead::Resolved(42)
        );

        // Zero budget returns TimedOut without spawning or calling the closure.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);
        assert_eq!(
            run_bounded(Duration::ZERO, move || {
                calls_clone.fetch_add(1, Ordering::SeqCst);
                1
            })
            .await,
            BoundedRead::TimedOut
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // A stalled blocking probe returns TimedOut promptly within the budget.
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let started = Instant::now();
        let outcome = run_bounded(Duration::from_millis(40), move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
            99
        })
        .await;
        let elapsed = started.elapsed();
        assert_eq!(outcome, BoundedRead::TimedOut);
        assert!(
            elapsed < Duration::from_millis(300),
            "bounded probe waited {elapsed:?} past its 40 ms deadline"
        );
        let _ = started_rx.recv_timeout(Duration::from_millis(200));
        let _ = release_tx.send(());

        // A panicking blocking probe degrades cleanly to TimedOut.
        assert_eq!(
            run_bounded(Duration::from_millis(200), || -> u32 {
                panic!("simulated probe panic")
            })
            .await,
            BoundedRead::TimedOut
        );
    }

    #[test]
    fn resolve_capture_bounds_preserves_not_found_and_fails_closed_on_timeout() {
        use super::super::px_frame::PxFrameError;

        let valid = WindowBounds {
            x: 10.0,
            y: 20.0,
            width: 300.0,
            height: 200.0,
        };
        let zero = WindowBounds {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 200.0,
        };
        let budget = Duration::from_millis(500);
        let failed_prefetch = crate::capture::WindowCaptureOutcome {
            result: Err(anyhow::anyhow!("capture deadline expired")),
            native_size: None,
            backend: None,
            verified_window: None,
            timed_out: true,
            elapsed_ms: 5000,
            attempts: vec![CaptureAttempt {
                backend: CaptureBackend::Screencapturekit,
                ms: 5000,
                outcome: CaptureAttemptOutcome::Timeout,
                retake: false,
                detail: Some("timed out".into()),
            }],
        };
        let ok_prefetch = crate::capture::WindowCaptureOutcome {
            result: Ok(CapturedImage::Png(vec![1, 2, 3])),
            native_size: None,
            backend: Some(CaptureBackend::Screencapturekit),
            verified_window: None,
            timed_out: false,
            elapsed_ms: 120,
            attempts: vec![],
        };

        assert_eq!(
            resolve_capture_bounds(
                WID,
                BoundedRead::Resolved(Some(&valid)),
                None,
                None,
                budget,
                1,
            )
            .unwrap(),
            valid
        );

        for missing in [
            BoundedRead::Resolved(None),
            BoundedRead::Resolved(Some(&zero)),
        ] {
            let (err, trace) =
                resolve_capture_bounds(WID, missing, Some(&failed_prefetch), None, budget, 2)
                    .unwrap_err();
            assert_eq!(err, PxFrameError::WindowNotFound { window_id: WID });
            assert_eq!(trace.elapsed_ms, 5000);
            assert_eq!(trace.attempts.len(), 1);
        }

        // Timed-out lookup after a failed prefetch keeps CaptureUnavailable and its error.
        let (err, trace) = resolve_capture_bounds(
            WID,
            BoundedRead::TimedOut,
            Some(&failed_prefetch),
            None,
            budget,
            500,
        )
        .unwrap_err();
        assert_eq!(
            err,
            PxFrameError::CaptureUnavailable {
                window_id: WID,
                reason: "capture deadline expired".into(),
            }
        );
        assert!(trace.timed_out);
        assert_eq!(trace.backend, None);
        assert_eq!(trace.elapsed_ms, 5000);

        // Timed-out lookup after a successful prefetch without preflight bounds fails closed.
        let (err, trace) = resolve_capture_bounds(
            WID,
            BoundedRead::TimedOut,
            Some(&ok_prefetch),
            None,
            budget,
            500,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            PxFrameError::CaptureUnavailable { window_id: WID, ref reason }
                if reason.contains("bounds lookup timed out")
        ));
        assert!(trace.timed_out);
        assert_eq!(trace.backend, None);

        // Timed-out lookup with no prefetch also fails closed with elapsed_ms.
        let (err, trace) =
            resolve_capture_bounds(WID, BoundedRead::TimedOut, None, None, budget, 500)
                .unwrap_err();
        assert!(matches!(
            err,
            PxFrameError::CaptureUnavailable { window_id: WID, .. }
        ));
        assert!(trace.timed_out);
        assert_eq!(trace.elapsed_ms, 500);
    }

    #[tokio::test]
    async fn prefetched_ok_with_verified_window_skips_fourth_describe_window() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let verified = desc(WID, PID, 0, true);
        let outcome = crate::capture::WindowCaptureOutcome {
            result: Ok(CapturedImage::Rgba(crate::capture::RgbaFrame {
                width: 800,
                height: 600,
                rgba: vec![255; 800 * 600 * 4],
            })),
            native_size: None,
            backend: Some(CaptureBackend::Screencapturekit),
            verified_window: Some(verified.clone()),
            timed_out: false,
            elapsed_ms: 42,
            attempts: vec![],
        };
        let lookups = AtomicUsize::new(0);
        let (described, elapsed) = post_capture_window_description(WID, Some(&outcome), || async {
            lookups.fetch_add(1, Ordering::Relaxed);
            BoundedRead::TimedOut
        })
        .await;
        assert_eq!(lookups.load(Ordering::Relaxed), 0);
        assert_eq!(elapsed, 0);
        assert_eq!(described, BoundedRead::Resolved(Some(verified.clone())));

        // When verified_window is absent (fallback backend), the lookup runs.
        let fallback_outcome = crate::capture::WindowCaptureOutcome {
            result: Ok(CapturedImage::Rgba(crate::capture::RgbaFrame {
                width: 800,
                height: 600,
                rgba: vec![255; 800 * 600 * 4],
            })),
            native_size: None,
            backend: Some(CaptureBackend::Skylight),
            verified_window: None,
            timed_out: false,
            elapsed_ms: 95,
            attempts: vec![],
        };
        let (described, _) =
            post_capture_window_description(WID, Some(&fallback_outcome), || async {
                lookups.fetch_add(1, Ordering::Relaxed);
                BoundedRead::Resolved(Some(verified.clone()))
            })
            .await;
        assert_eq!(lookups.load(Ordering::Relaxed), 1);
        assert_eq!(described, BoundedRead::Resolved(Some(verified)));
    }

    #[test]
    fn prefetched_ok_falls_back_to_preflight_bounds_on_post_capture_lookup_timeout() {
        use super::super::px_frame::PxFrameError;

        let rgba = |w: u32, h: u32| {
            CapturedImage::Rgba(crate::capture::RgbaFrame {
                width: w,
                height: h,
                rgba: vec![255; (w * h * 4) as usize],
            })
        };
        let skylight_ok = |image: CapturedImage| crate::capture::WindowCaptureOutcome {
            result: Ok(image),
            native_size: None,
            backend: Some(CaptureBackend::Skylight),
            verified_window: None,
            timed_out: false,
            elapsed_ms: 950,
            attempts: vec![CaptureAttempt {
                backend: CaptureBackend::Skylight,
                ms: 950,
                outcome: CaptureAttemptOutcome::Ok,
                retake: false,
                detail: None,
            }],
        };

        let mut preflight = desc(WID, PID, 0, true);
        preflight.bounds = WindowBounds {
            x: 10.0,
            y: 20.0,
            width: 300.0,
            height: 200.0,
        };
        let budget = Duration::from_millis(500);

        // 1x and 2x captures matching preflight bounds are preserved.
        let one_x = skylight_ok(rgba(300, 200));
        let bounds_1x = resolve_capture_bounds(
            WID,
            BoundedRead::TimedOut,
            Some(&one_x),
            Some(&preflight),
            budget,
            500,
        )
        .expect("1x match preserves capture");
        assert_eq!(bounds_1x, preflight.bounds);
        let (verified, trace) = verified_capture(
            WID,
            Some(one_x),
            &bounds_1x,
            std::time::Instant::now() + Duration::from_secs(1),
            |_| panic!("valid capture must not retake"),
        );
        let (_, w, h, scale) = verified.expect("verified 1x frame");
        assert_eq!((w, h, scale), (300, 200, 1.0));
        assert_eq!(trace.backend, Some(CaptureBackend::Skylight));

        let two_x = skylight_ok(rgba(600, 400));
        assert_eq!(
            resolve_capture_bounds(
                WID,
                BoundedRead::TimedOut,
                Some(&two_x),
                Some(&preflight),
                budget,
                500,
            )
            .expect("2x match preserves capture"),
            preflight.bounds
        );

        // Mismatched dimensions fail closed with FrameMismatch.
        let mismatched = skylight_ok(rgba(450, 300));
        let (err, trace) = resolve_capture_bounds(
            WID,
            BoundedRead::TimedOut,
            Some(&mismatched),
            Some(&preflight),
            budget,
            500,
        )
        .unwrap_err();
        assert!(
            matches!(
                err,
                PxFrameError::FrameMismatch {
                    window_id: WID,
                    capture_width: 450,
                    capture_height: 300,
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(trace.backend, None);

        // A resolved None (closed window) still returns WindowNotFound even with matching preflight.
        let matching_for_closed = skylight_ok(rgba(300, 200));
        let (err, _) = resolve_capture_bounds(
            WID,
            BoundedRead::Resolved(None),
            Some(&matching_for_closed),
            Some(&preflight),
            budget,
            5,
        )
        .unwrap_err();
        assert_eq!(err, PxFrameError::WindowNotFound { window_id: WID });

        // Undecodable image bytes still fail closed with CaptureUnavailable on timeout.
        let corrupt = skylight_ok(CapturedImage::Png(vec![1, 2, 3]));
        let (err, trace) = resolve_capture_bounds(
            WID,
            BoundedRead::TimedOut,
            Some(&corrupt),
            Some(&preflight),
            budget,
            500,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            PxFrameError::CaptureUnavailable { window_id: WID, .. }
        ));
        assert!(trace.timed_out);
    }

    #[test]
    fn observed_ax_state_maps_walk_outcome_and_scope() {
        let make_tree = |stop: Option<WalkStop>| crate::ax::tree::TreeWalkResult {
            tree_markdown: String::new(),
            nodes: Vec::new(),
            truncated: stop.is_some(),
            walk: WalkOutcome {
                timeout_ms: 5000,
                stop,
                nodes_visited: 0,
                nodes_pending: 0,
                elapsed_ms: 10,
            },
            window_scope: None,
            ax_enumeration: None,
            launch_wait_ms: 0,
        };
        let unresolved = WindowScope::AxUnresolved {
            ax_window_count: 1,
            ax_windows_error: None,
        };
        assert_eq!(observed_ax_state(None, None), ObservedAxState::NotWalked);
        assert_eq!(
            observed_ax_state(
                Some(&make_tree(Some(WalkStop::AppUnresponsive))),
                Some(&WindowScope::Matched)
            ),
            ObservedAxState::AppUnresponsive
        );
        assert_eq!(
            observed_ax_state(Some(&make_tree(None)), Some(&unresolved)),
            ObservedAxState::Unresolved
        );
        assert_eq!(
            observed_ax_state(
                Some(&make_tree(Some(WalkStop::AppLookupTimeout))),
                Some(&unresolved)
            ),
            ObservedAxState::Unresolved
        );
        assert_eq!(
            observed_ax_state(Some(&make_tree(None)), Some(&WindowScope::Matched)),
            ObservedAxState::Matched
        );
    }

    #[test]
    fn classify_observed_background_facts_matches_capability_report_parity() {
        let same = BoundedRead::Resolved(Some(desc(WID, PID, 0, true)));
        let foreign = BoundedRead::Resolved(Some(desc(WID, PID + 1, 0, true)));
        let missing = BoundedRead::Resolved(None);

        assert_eq!(
            classify_observed_background_facts(
                PID,
                &BoundedRead::TimedOut,
                Some(BoundedRead::Resolved(false)),
                ObservedAxState::Matched,
            ),
            FastBackgroundFacts::Unavailable
        );
        assert_eq!(
            classify_observed_background_facts(
                PID,
                &same,
                Some(BoundedRead::TimedOut),
                ObservedAxState::Unresolved,
            ),
            FastBackgroundFacts::Unavailable
        );

        let FastBackgroundFacts::Ready(facts) = classify_observed_background_facts(
            PID,
            &missing,
            Some(BoundedRead::Resolved(true)),
            ObservedAxState::Matched,
        ) else {
            panic!("missing window must short-circuit");
        };
        for action in [
            BackgroundAction::ExactWindowKeys,
            BackgroundAction::GenericKey,
        ] {
            assert_eq!(
                report_for(&facts, action, false),
                report_for(
                    &reference_facts(
                        WindowServerOwnership::NotFound,
                        true,
                        true,
                        true,
                        Some(false),
                        Some(false),
                        2,
                    ),
                    action,
                    false,
                )
            );
        }

        let FastBackgroundFacts::Ready(facts) = classify_observed_background_facts(
            PID,
            &foreign,
            Some(BoundedRead::Resolved(true)),
            ObservedAxState::Matched,
        ) else {
            panic!("foreign window must short-circuit");
        };
        for action in [
            BackgroundAction::ExactWindowKeys,
            BackgroundAction::GenericKey,
        ] {
            assert_eq!(
                report_for(&facts, action, false),
                report_for(
                    &reference_facts(
                        WindowServerOwnership::ForeignPid { owner_pid: PID + 1 },
                        true,
                        false,
                        true,
                        Some(false),
                        Some(false),
                        0,
                    ),
                    action,
                    false,
                )
            );
        }

        // Screen lock outranks app_unresponsive and unresolved and omits the locked sibling scan.
        for ax_state in [
            ObservedAxState::AppUnresponsive,
            ObservedAxState::Unresolved,
            ObservedAxState::Matched,
            ObservedAxState::NotWalked,
        ] {
            let FastBackgroundFacts::Ready(facts) = classify_observed_background_facts(
                PID,
                &same,
                Some(BoundedRead::Resolved(true)),
                ax_state,
            ) else {
                panic!("locked screen must short-circuit");
            };
            assert_eq!(facts.locked_on_screen_siblings, None);
            for action in [
                BackgroundAction::ExactWindowKeys,
                BackgroundAction::GenericKey,
            ] {
                assert_eq!(
                    report_for(&facts, action, true),
                    report_for(
                        &reference_facts(
                            WindowServerOwnership::SamePid,
                            true,
                            true,
                            false,
                            None,
                            None,
                            4,
                        ),
                        action,
                        true,
                    )
                );
            }
        }

        let FastBackgroundFacts::Ready(facts) = classify_observed_background_facts(
            PID,
            &same,
            Some(BoundedRead::Resolved(false)),
            ObservedAxState::AppUnresponsive,
        ) else {
            panic!("unresponsive app must short-circuit");
        };
        assert_eq!(
            report_for(&facts, BackgroundAction::GenericKey, false),
            report_for(
                &reference_facts(
                    WindowServerOwnership::SamePid,
                    false,
                    true,
                    false,
                    None,
                    None,
                    0,
                ),
                BackgroundAction::GenericKey,
                false,
            )
        );

        let FastBackgroundFacts::Ready(facts) = classify_observed_background_facts(
            PID,
            &same,
            Some(BoundedRead::Resolved(false)),
            ObservedAxState::Unresolved,
        ) else {
            panic!("unresolved window must short-circuit");
        };
        assert_eq!(
            report_for(&facts, BackgroundAction::ExactWindowKeys, true),
            report_for(
                &reference_facts(
                    WindowServerOwnership::SamePid,
                    false,
                    false,
                    false,
                    None,
                    None,
                    0,
                ),
                BackgroundAction::ExactWindowKeys,
                true,
            )
        );

        assert_eq!(
            classify_observed_background_facts(PID, &same, None, ObservedAxState::Matched),
            FastBackgroundFacts::NeedsProbe {
                screen_locked: None,
                ax_state: ObservedAxState::Matched,
                layer: 0,
                is_on_screen: true,
            }
        );
    }

    #[test]
    fn needs_off_space_probe_matches_layer0_and_space_rules() {
        assert!(needs_off_space_probe(0, false, Some(false)));
        assert!(needs_off_space_probe(0, true, Some(false)));
        assert!(needs_off_space_probe(0, false, Some(true)));
        assert!(!needs_off_space_probe(0, true, Some(true)));
        assert!(!needs_off_space_probe(0, false, None));
        assert!(!needs_off_space_probe(8, false, Some(false)));
        assert!(!needs_off_space_probe(-1, false, Some(true)));
    }

    #[test]
    fn exact_window_keys_reuses_matched_window_without_window_list_or_sibling_scans() {
        let mut source = FakeSource::new();
        let mut request = base_request(
            BackgroundAction::ExactWindowKeys,
            ObservedAxState::Matched,
            Some(WID),
        );
        request.screen_locked = Some(false);
        let BoundedRead::Resolved(facts) = resolve_background_facts_with(&mut source, request)
        else {
            panic!("expected resolved facts");
        };
        assert_eq!(source.screen_lock_calls, 0);
        assert_eq!(source.listed_calls, 0);
        assert_eq!(source.union_calls, 0);
        assert_eq!(source.focused_calls, 0);
        assert!(source.describe_sibling_calls.is_empty());
        assert_eq!(source.app_hidden_calls, 1);
        assert_eq!(source.minimized_calls, vec![WID]);
        assert_eq!(
            report_for(&facts, BackgroundAction::ExactWindowKeys, true),
            report_for(
                &reference_facts(
                    WindowServerOwnership::SamePid,
                    false,
                    false,
                    true,
                    Some(false),
                    Some(false),
                    5,
                ),
                BackgroundAction::ExactWindowKeys,
                true,
            )
        );
    }

    #[test]
    fn probe_short_circuits_on_hidden_app_locked_screen_and_unlisted_windows() {
        // Hidden or unreadable AXHidden skips AXMinimized and fails closed for pointer/keyboard.
        for hidden in [Some(true), None] {
            let mut source = FakeSource::new();
            source.app_hidden = Some(BoundedRead::Resolved(hidden));
            let request = base_request(
                BackgroundAction::ExactWindowKeys,
                ObservedAxState::Matched,
                Some(WID),
            );
            let BoundedRead::Resolved(facts) = resolve_background_facts_with(&mut source, request)
            else {
                panic!("expected resolved facts");
            };
            assert!(source.minimized_calls.is_empty());
            assert_eq!(
                report_for(&facts, BackgroundAction::ExactWindowKeys, true),
                report_for(
                    &reference_facts(
                        WindowServerOwnership::SamePid,
                        false,
                        false,
                        true,
                        Some(false),
                        hidden,
                        0,
                    ),
                    BackgroundAction::ExactWindowKeys,
                    true,
                )
            );
        }

        // Screen lock discovered during probe skips every AX read.
        let mut source = FakeSource::new();
        source.screen_locked = Some(BoundedRead::Resolved(true));
        source.has_app = None;
        let request = base_request(
            BackgroundAction::GenericKey,
            ObservedAxState::NotWalked,
            None,
        );
        let BoundedRead::Resolved(facts) = resolve_background_facts_with(&mut source, request)
        else {
            panic!("expected resolved facts");
        };
        assert_eq!(source.screen_lock_calls, 1);
        assert_eq!(source.app_hidden_calls, 0);
        assert_eq!(source.union_calls, 0);
        assert!(facts.screen_locked);
        assert_eq!(facts.locked_on_screen_siblings, None);

        // API disabled skips union scan and reports ax_unresolved.
        let mut source = FakeSource::new();
        source.listed = Some(BoundedRead::Resolved(ListedWindow::ApiDisabled));
        source.union = None;
        let request = base_request(
            BackgroundAction::ExactWindowKeys,
            ObservedAxState::NotWalked,
            None,
        );
        let BoundedRead::Resolved(facts) = resolve_background_facts_with(&mut source, request)
        else {
            panic!("expected resolved facts");
        };
        assert_eq!(source.listed_calls, 1);
        assert_eq!(source.union_calls, 0);
        assert!(!facts.ax_window_present);
    }

    #[test]
    fn generic_key_sibling_scan_preserves_parity_and_stops_at_first_competitor() {
        // Minimized sibling 701 is skipped; visible sibling 702 stops before 703.
        let mut source = FakeSource::new();
        source.union = Some(BoundedRead::Resolved((
            vec![(WID, WID), (701, 701), (702, 702), (703, 703)],
            true,
        )));
        source.focused_is_target = Some(BoundedRead::Resolved(false));
        source
            .minimized
            .insert(701, BoundedRead::Resolved(Some(true)));
        source.minimized.insert(702, BoundedRead::Resolved(None));
        source
            .minimized
            .insert(703, BoundedRead::Resolved(Some(false)));
        source
            .visible_siblings
            .insert(702, BoundedRead::Resolved(true));
        source
            .visible_siblings
            .insert(703, BoundedRead::Resolved(true));

        let request = base_request(
            BackgroundAction::GenericKey,
            ObservedAxState::Matched,
            Some(WID),
        );
        let BoundedRead::Resolved(facts) = resolve_background_facts_with(&mut source, request)
        else {
            panic!("expected resolved facts");
        };
        assert_eq!(source.describe_sibling_calls, vec![702]);
        assert_eq!(
            report_for(&facts, BackgroundAction::GenericKey, true),
            report_for(
                &reference_facts(
                    WindowServerOwnership::SamePid,
                    false,
                    false,
                    true,
                    Some(false),
                    Some(false),
                    2,
                ),
                BackgroundAction::GenericKey,
                true,
            )
        );

        // Incomplete window union fails closed as ambiguous without describing siblings.
        let mut source = FakeSource::new();
        source.union = Some(BoundedRead::Resolved((vec![(WID, WID), (701, 701)], false)));
        source.focused_is_target = Some(BoundedRead::Resolved(false));
        let BoundedRead::Resolved(facts) = resolve_background_facts_with(
            &mut source,
            base_request(
                BackgroundAction::GenericKey,
                ObservedAxState::NotWalked,
                None,
            ),
        ) else {
            panic!("expected resolved facts");
        };
        assert!(source.describe_sibling_calls.is_empty());
        assert_eq!(facts.competing_keyboard_destinations, 1);

        // Focused target skips all sibling checks even when the union is incomplete.
        let mut source = FakeSource::new();
        source.union = Some(BoundedRead::Resolved((vec![(WID, WID), (701, 701)], false)));
        source.focused_is_target = Some(BoundedRead::Resolved(true));
        let BoundedRead::Resolved(facts) = resolve_background_facts_with(
            &mut source,
            base_request(
                BackgroundAction::GenericKey,
                ObservedAxState::NotWalked,
                None,
            ),
        ) else {
            panic!("expected resolved facts");
        };
        assert!(source.describe_sibling_calls.is_empty());
        assert_eq!(source.minimized_calls, vec![WID]);
        assert_eq!(facts.competing_keyboard_destinations, 0);
    }

    #[test]
    fn sheet_owner_resolution_and_mid_probe_timeouts_match_contract() {
        // Unique sheet parent window resolves and does not count parent as a competing sibling.
        let mut source = FakeSource::new();
        source.listed = Some(BoundedRead::Resolved(ListedWindow::NotFound));
        source.union = Some(BoundedRead::Resolved((vec![(500, 500)], true)));
        source.sheets.insert(500, BoundedRead::Resolved(vec![WID]));
        source
            .minimized
            .insert(500, BoundedRead::Resolved(Some(false)));
        source.focused_is_target = Some(BoundedRead::Resolved(false));
        let BoundedRead::Resolved(facts) = resolve_background_facts_with(
            &mut source,
            base_request(
                BackgroundAction::GenericKey,
                ObservedAxState::NotWalked,
                None,
            ),
        ) else {
            panic!("expected resolved facts");
        };
        assert!(facts.ax_window_present);
        assert_eq!(source.minimized_calls, vec![500]);
        assert!(source.describe_sibling_calls.is_empty());
        assert_eq!(facts.competing_keyboard_destinations, 0);

        // Two windows claiming one sheet stays unresolved.
        let mut source = FakeSource::new();
        source.union = Some(BoundedRead::Resolved((vec![(500, 500), (501, 501)], true)));
        source.sheets.insert(500, BoundedRead::Resolved(vec![WID]));
        source.sheets.insert(501, BoundedRead::Resolved(vec![WID]));
        let BoundedRead::Resolved(facts) = resolve_background_facts_with(
            &mut source,
            base_request(
                BackgroundAction::GenericKey,
                ObservedAxState::NotWalked,
                None,
            ),
        ) else {
            panic!("expected resolved facts");
        };
        assert!(!facts.ax_window_present);
        assert_eq!(source.app_hidden_calls, 0);

        // Mid-probe timeouts propagate as TimedOut so `background_input` is omitted safely.
        let mut source = FakeSource::new();
        source.app_hidden = Some(BoundedRead::TimedOut);
        assert_eq!(
            resolve_background_facts_with(
                &mut source,
                base_request(
                    BackgroundAction::ExactWindowKeys,
                    ObservedAxState::Matched,
                    Some(WID),
                ),
            ),
            BoundedRead::TimedOut
        );

        let mut source = FakeSource::new();
        source.focused_is_target = Some(BoundedRead::TimedOut);
        assert_eq!(
            resolve_background_facts_with(
                &mut source,
                base_request(
                    BackgroundAction::GenericKey,
                    ObservedAxState::Matched,
                    Some(WID),
                ),
            ),
            BoundedRead::TimedOut
        );

        // `allow_off_space_probe` is forwarded when `load_window_union` runs.
        let mut source = FakeSource::new();
        source.listed = Some(BoundedRead::Resolved(ListedWindow::NotFound));
        source.union = Some(BoundedRead::Resolved((vec![(WID, WID)], true)));
        let mut request = base_request(
            BackgroundAction::ExactWindowKeys,
            ObservedAxState::NotWalked,
            None,
        );
        request.allow_off_space_probe = true;
        assert!(matches!(
            resolve_background_facts_with(&mut source, request),
            BoundedRead::Resolved(_)
        ));
        assert_eq!(source.last_allow_off_space_probe, Some(true));
    }

    #[test]
    fn visible_layer0_window_matches_exact_target_bounds_and_layer() {
        assert!(is_visible_layer0_window(&desc(1, PID, 0, true), PID));
        assert!(!is_visible_layer0_window(&desc(1, PID + 1, 0, true), PID));
        assert!(!is_visible_layer0_window(&desc(1, PID, 8, true), PID));
        assert!(!is_visible_layer0_window(&desc(1, PID, 0, false), PID));
        let mut tiny = desc(1, PID, 0, true);
        tiny.bounds.width = 1.9;
        assert!(!is_visible_layer0_window(&tiny, PID));
    }

    #[test]
    fn preflight_timeout_budget_tracks_call_budget_and_caps_at_default_capture_timeout() {
        assert_eq!(
            preflight_timeout_budget(true, true, 1_000, 5_000),
            std::time::Duration::from_millis(5_000)
        );
        assert_eq!(
            preflight_timeout_budget(true, true, 1_000, 1_500),
            std::time::Duration::from_millis(1_500)
        );
        assert_eq!(
            preflight_timeout_budget(true, false, 1_000, 30_000),
            MAX_PREFLIGHT_TIMEOUT
        );
        assert_eq!(
            preflight_timeout_budget(false, true, 1_000, 5_000),
            std::time::Duration::from_millis(1_000)
        );
        assert_eq!(
            preflight_timeout_budget(false, true, 120_000, 5_000),
            MAX_PREFLIGHT_TIMEOUT
        );
    }

    #[tokio::test]
    async fn preflight_with_gate_returns_cached_hit_without_acquiring_or_calling_live() {
        let gate = Arc::new(PreflightGate::new());
        let expected = desc(WID, PID, 0, true);
        let expected_clone = expected.clone();
        // Hold the single-flight slot with an unrelated key to prove cached hits bypass it.
        {
            let (_tx, rx) = tokio::sync::watch::channel::<Option<PreflightOutcome>>(None);
            *gate.lock() = Some(InFlightPreflight {
                key: (PID + 1, WID + 1),
                token: (0, 0),
                rx,
            });
        }
        let (result, from_cache) = run_preflight_with_gate(
            &gate,
            (PID, WID),
            std::time::Duration::from_millis(50),
            true,
            move || {
                Some((
                    crate::windows::WindowOwner::SamePid,
                    Some(true),
                    Some(expected_clone.clone()),
                ))
            },
            || (0, 0),
            || panic!("cached preflight hit must not invoke live lookup"),
        )
        .await
        .expect("cached hit");
        assert!(from_cache);
        assert_eq!(
            result,
            (
                crate::windows::WindowOwner::SamePid,
                Some(true),
                Some(expected)
            )
        );
    }

    #[tokio::test]
    async fn preflight_with_gate_bounds_stalled_miss_and_prevents_thread_pileup() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;

        let gate = Arc::new(PreflightGate::new());
        let spawns = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let s1 = Arc::clone(&spawns);
        let started = std::time::Instant::now();
        let first = run_preflight_with_gate(
            &gate,
            (PID, WID),
            std::time::Duration::from_millis(50),
            true,
            || None,
            || (0, 0),
            move || {
                s1.fetch_add(1, Ordering::AcqRel);
                let _ = entered_tx.send(());
                let _ = release_rx.recv_timeout(std::time::Duration::from_secs(2));
                (crate::windows::WindowOwner::Unknown, None, None)
            },
        )
        .await;
        assert_eq!(first, Err(PreflightError::TimedOut { busy: false }));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();

        // Concurrent caller while the single worker is stalled times out as busy
        // without spawning a second thread.
        let s2 = Arc::clone(&spawns);
        let second_started = std::time::Instant::now();
        let second = run_preflight_with_gate(
            &gate,
            (PID, WID),
            std::time::Duration::from_millis(40),
            true,
            || None,
            || (0, 0),
            move || {
                s2.fetch_add(1, Ordering::AcqRel);
                (crate::windows::WindowOwner::Unknown, None, None)
            },
        )
        .await;
        assert_eq!(second, Err(PreflightError::TimedOut { busy: true }));
        assert!(second_started.elapsed() < std::time::Duration::from_secs(1));
        assert_eq!(spawns.load(Ordering::Acquire), 1);

        let err = preflight_timeout_error(PID, WID, std::time::Duration::from_millis(40), 40, true);
        assert_eq!(err.is_error, Some(true));
        let structured = err.structured_content.expect("structured timeout payload");
        assert_eq!(structured["code"], "windowserver_busy");
        assert_eq!(structured["reason"], "preflight_timed_out");
        assert_eq!(structured["preflight_timed_out"], true);
        assert_eq!(structured["retryable"], true);
        assert_eq!(structured["worker_busy"], true);
        assert_eq!(structured["budget_ms"], 40);

        // A retry that arrives before the stalled worker finishes joins the active
        // watch channel and receives its result without spawning a second worker.
        let retry_gate = Arc::clone(&gate);
        let retry_spawns = Arc::clone(&spawns);
        let retry = tokio::spawn(async move {
            run_preflight_with_gate(
                &retry_gate,
                (PID, WID),
                std::time::Duration::from_secs(2),
                true,
                || None,
                || (0, 0),
                move || {
                    retry_spawns.fetch_add(1, Ordering::AcqRel);
                    panic!("retry for same key must join active single-flight lookup");
                },
            )
            .await
        });
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let _ = release_tx.send(());
        let (retry_out, retry_reused) = retry.await.unwrap().expect("retry joins active worker");
        assert!(retry_reused);
        assert_eq!(retry_out.0, crate::windows::WindowOwner::Unknown);
        assert_eq!(spawns.load(Ordering::Acquire), 1);

        // Once the stalled worker exits, the gate opens for subsequent lookups.
        let recovered = run_preflight_with_gate(
            &gate,
            (PID, WID),
            std::time::Duration::from_secs(2),
            true,
            || None,
            || (0, 0),
            || (crate::windows::WindowOwner::SamePid, Some(true), None),
        )
        .await
        .expect("gate recovered after worker exit");
        assert!(!recovered.1);
    }

    #[tokio::test]
    async fn preflight_gate_coalesces_same_key_and_skips_coalesce_after_invalidation() {
        use std::sync::{
            atomic::{AtomicU64, AtomicUsize, Ordering},
            mpsc,
        };

        let gate = Arc::new(PreflightGate::new());
        let live_calls = Arc::new(AtomicUsize::new(0));
        let token = Arc::new(AtomicU64::new(1));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let first_result = (
            crate::windows::WindowOwner::SamePid,
            Some(true),
            Some(desc(WID, PID, 0, true)),
        );

        let g1 = Arc::clone(&gate);
        let l1 = Arc::clone(&live_calls);
        let tok1 = Arc::clone(&token);
        let r1 = first_result.clone();
        let t1 = tokio::spawn(async move {
            run_preflight_with_gate(
                &g1,
                (PID, WID),
                std::time::Duration::from_secs(2),
                true,
                || None,
                move || (tok1.load(Ordering::Acquire), 0),
                move || {
                    l1.fetch_add(1, Ordering::AcqRel);
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv_timeout(std::time::Duration::from_secs(2));
                    r1
                },
            )
            .await
        });
        entered_rx.await.unwrap();

        // Same key + same invalidation token coalesces via watch without cache population.
        let g2 = Arc::clone(&gate);
        let l2 = Arc::clone(&live_calls);
        let tok2 = Arc::clone(&token);
        let t2 = tokio::spawn(async move {
            run_preflight_with_gate(
                &g2,
                (PID, WID),
                std::time::Duration::from_secs(2),
                true,
                || None,
                move || (tok2.load(Ordering::Acquire), 0),
                move || {
                    l2.fetch_add(1, Ordering::AcqRel);
                    panic!("same-token caller must coalesce onto active watch channel");
                },
            )
            .await
        });
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Advance invalidation token: a new caller must NOT coalesce onto the older flight.
        token.store(2, Ordering::Release);
        let g3 = Arc::clone(&gate);
        let l3 = Arc::clone(&live_calls);
        let tok3 = Arc::clone(&token);
        let t3 = tokio::spawn(async move {
            run_preflight_with_gate(
                &g3,
                (PID, WID),
                std::time::Duration::from_secs(2),
                true,
                || None,
                move || (tok3.load(Ordering::Acquire), 0),
                move || {
                    l3.fetch_add(1, Ordering::AcqRel);
                    (crate::windows::WindowOwner::Unknown, None, None)
                },
            )
            .await
        });
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let _ = release_tx.send(());

        let (out1, hit1) = t1.await.unwrap().unwrap();
        let (out2, hit2) = t2.await.unwrap().unwrap();
        let (out3, hit3) = t3.await.unwrap().unwrap();
        assert!(!hit1);
        assert!(hit2);
        assert!(!hit3);
        assert_eq!(out1, first_result);
        assert_eq!(out2, first_result);
        assert_eq!(out3.0, crate::windows::WindowOwner::Unknown);
        assert_eq!(live_calls.load(Ordering::Acquire), 2);
    }

    #[tokio::test]
    async fn ax_unresolved_reuses_verified_window_and_refuses_mismatch_or_preserves_capture_error()
    {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cached = desc(WID, PID, 0, true);

        // 1. Cached preflight + AxUnresolved + matching verified_window -> 0 live describe_window calls.
        let live_calls = Arc::new(AtomicUsize::new(0));
        let outcome = crate::capture::WindowCaptureOutcome {
            result: Ok(crate::capture::CapturedImage::Png(b"ok".to_vec())),
            native_size: Some((800, 600)),
            backend: Some(crate::capture::CaptureBackend::Screencapturekit),
            verified_window: Some(cached.clone()),
            timed_out: false,
            elapsed_ms: 40,
            attempts: Vec::new(),
        };
        let lc = Arc::clone(&live_calls);
        let (described, elapsed) =
            post_capture_window_description(WID, Some(&outcome), move || async move {
                lc.fetch_add(1, Ordering::AcqRel);
                BoundedRead::Resolved(None)
            })
            .await;
        assert_eq!(live_calls.load(Ordering::Acquire), 0);
        assert_eq!(elapsed, 0);

        let _serial = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::windows::invalidate_window_description_cache();
        crate::windows::record_window_description_for_test(cached.clone());
        let token_before = crate::windows::window_description_invalidation_token(WID);
        assert_eq!(
            check_cached_ownership_with_live_lookup(PID, true, true, false, true, &described),
            CachedOwnershipCheck::Continue
        );
        assert!(crate::windows::cached_window_description(WID).is_some());

        // 2. verified_window owned by a different PID -> OwnerPidMismatch refusal.
        let mut foreign = cached.clone();
        foreign.pid = PID + 77;
        foreign.app_name = "OtherApp".into();
        assert_eq!(
            check_cached_ownership_with_live_lookup(
                PID,
                true,
                true,
                false,
                true,
                &BoundedRead::Resolved(Some(foreign)),
            ),
            CachedOwnershipCheck::InvalidateAndRefuse(crate::ax::WindowScope::OwnerPidMismatch {
                owner_pid: PID + 77,
                owner_app_name: "OtherApp".into(),
            })
        );

        // 3. Resolved(None) on unresolved cached preflight -> NotFound refusal.
        assert_eq!(
            check_cached_ownership_with_live_lookup(
                PID,
                true,
                true,
                false,
                false,
                &BoundedRead::Resolved(None),
            ),
            CachedOwnershipCheck::InvalidateAndRefuse(crate::ax::WindowScope::NotFound)
        );

        // 4. Failed prefetch + TimedOut live lookup -> preserve capture error (not revalidation timeout)
        //    and keep the cache entry and invalidation generation intact.
        let failed_outcome = crate::capture::WindowCaptureOutcome {
            result: Err(anyhow::anyhow!("sck timed out")),
            native_size: None,
            backend: None,
            verified_window: None,
            timed_out: true,
            elapsed_ms: 5_000,
            attempts: Vec::new(),
        };
        assert_eq!(
            check_cached_ownership_with_live_lookup(
                PID,
                true,
                true,
                false,
                false,
                &BoundedRead::TimedOut,
            ),
            CachedOwnershipCheck::Continue
        );
        let bounds_err = resolve_capture_bounds(
            WID,
            BoundedRead::TimedOut,
            Some(&failed_outcome),
            Some(&cached),
            POST_CAPTURE_PROBE_BUDGET,
            500,
        )
        .expect_err("failed prefetch must preserve capture error");
        assert!(matches!(
            bounds_err.0,
            super::super::px_frame::PxFrameError::CaptureUnavailable { .. }
        ));
        assert!(crate::windows::cached_window_description(WID).is_some());
        assert_eq!(
            crate::windows::window_description_invalidation_token(WID),
            token_before
        );

        // 5. Successful unverified capture + AxUnresolved + TimedOut -> fail closed as RevalidationTimedOut.
        assert_eq!(
            check_cached_ownership_with_live_lookup(
                PID,
                true,
                true,
                false,
                true,
                &BoundedRead::TimedOut,
            ),
            CachedOwnershipCheck::RevalidationTimedOut
        );

        // 6. Tree-only AxUnresolved revalidates unless the walk stopped on timeout or unresponsiveness.
        assert!(should_revalidate_tree_only_ax_unresolved(None));
        assert!(should_revalidate_tree_only_ax_unresolved(Some(
            cua_driver_core::walk_budget::WalkStop::NodeBudget
        )));
        assert!(!should_revalidate_tree_only_ax_unresolved(Some(
            cua_driver_core::walk_budget::WalkStop::Timeout
        )));
        assert!(!should_revalidate_tree_only_ax_unresolved(Some(
            cua_driver_core::walk_budget::WalkStop::AppLookupTimeout
        )));
        assert!(!should_revalidate_tree_only_ax_unresolved(Some(
            cua_driver_core::walk_budget::WalkStop::AppUnresponsive
        )));
    }

    #[test]
    fn post_capture_owner_pid_mismatch_fails_closed_when_preflight_was_live() {
        let same_owner = crate::windows::WindowDescription {
            window_id: WID,
            pid: PID,
            app_name: "Demo".into(),
            title: "Main".into(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            layer: 0,
            is_on_screen: true,
            alpha: 1.0,
        };
        let mut foreign = same_owner.clone();
        foreign.pid = PID + 77;
        foreign.app_name = "OtherApp".into();
        let expected =
            CachedOwnershipCheck::InvalidateAndRefuse(crate::ax::WindowScope::OwnerPidMismatch {
                owner_pid: PID + 77,
                owner_app_name: "OtherApp".into(),
            });

        // Confirmed PID mismatch (e.g. stale-preflight overlap or live-preflight ABA)
        // must fail closed even when preflight_from_cache is false.
        for (want_tree, scope_matched, capture_succeeded) in [
            (true, false, true),
            (true, true, true),
            (false, false, true),
            (true, false, false),
        ] {
            assert_eq!(
                check_cached_ownership_with_live_lookup(
                    PID,
                    false,
                    want_tree,
                    scope_matched,
                    capture_succeeded,
                    &BoundedRead::Resolved(Some(foreign.clone())),
                ),
                expected
            );
        }

        // Same owner, missing window, and timed-out lookup still pass through when
        // preflight_from_cache is false.
        assert_eq!(
            check_cached_ownership_with_live_lookup(
                PID,
                false,
                true,
                false,
                true,
                &BoundedRead::Resolved(Some(same_owner)),
            ),
            CachedOwnershipCheck::Continue
        );
        assert_eq!(
            check_cached_ownership_with_live_lookup(
                PID,
                false,
                true,
                false,
                true,
                &BoundedRead::Resolved(None),
            ),
            CachedOwnershipCheck::Continue
        );
        assert_eq!(
            check_cached_ownership_with_live_lookup(
                PID,
                false,
                true,
                false,
                true,
                &BoundedRead::TimedOut,
            ),
            CachedOwnershipCheck::Continue
        );
    }

    #[tokio::test]
    async fn await_preflight_and_walk_fails_fast_on_foreign_owner_without_waiting_for_walk() {
        let started = std::time::Instant::now();
        let (res, _pre_ms, walked) = await_preflight_and_walk(
            async {
                Ok((
                    (
                        crate::windows::WindowOwner::ForeignPid {
                            owner_pid: PID + 1,
                            owner_app_name: "Panel".into(),
                        },
                        None,
                        None,
                    ),
                    false,
                ))
            },
            Some(async {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                "should-not-finish"
            }),
            started,
            started,
            |r| crate::ax::window_scope::scope_from_owner(&r.0).is_some(),
        )
        .await;
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert!(walked.is_none());
        assert!(matches!(
            res,
            Ok((
                (crate::windows::WindowOwner::ForeignPid { .. }, None, None),
                false
            ))
        ));

        // When preflight confirms SamePid after walk completes, both results are returned.
        let (ok_res, _, ok_walked) = await_preflight_and_walk(
            async {
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                Ok((
                    (crate::windows::WindowOwner::SamePid, Some(true), None),
                    false,
                ))
            },
            Some(async { "walk-done" }),
            std::time::Instant::now(),
            std::time::Instant::now(),
            |r| crate::ax::window_scope::scope_from_owner(&r.0).is_some(),
        )
        .await;
        assert!(matches!(
            ok_res,
            Ok((
                (crate::windows::WindowOwner::SamePid, Some(true), None),
                false
            ))
        ));
        assert_eq!(ok_walked.map(|(v, _)| v), Some("walk-done"));

        // A panicking worker releases the gate and wakes the caller with PreflightError::Failed.
        let gate = Arc::new(PreflightGate::new());
        let panic_res = run_preflight_with_gate(
            &gate,
            (PID, WID),
            std::time::Duration::from_secs(1),
            false,
            || None,
            || (0, 0),
            || panic!("simulated worker panic"),
        )
        .await;
        assert!(matches!(panic_res, Err(PreflightError::Failed(_))));
        assert!(!gate.is_busy());
    }

    #[test]
    fn preflight_timeout_error_has_no_double_spaces_and_distinguishes_revalidation() {
        for busy in [true, false] {
            let err =
                preflight_timeout_error(PID, WID, std::time::Duration::from_millis(125), 125, busy);
            let msg = err
                .content
                .iter()
                .find_map(|part| match part {
                    Content::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .expect("timeout error text");
            assert!(!msg.contains("  "), "busy={busy} msg={msg:?}");
            assert!(!msg.contains('\n'), "busy={busy} msg={msg:?}");
            let structured = err.structured_content.expect("structured payload");
            assert_eq!(structured["reason"], "preflight_timed_out");
            let suggestion = structured["suggestion"].as_str().expect("suggestion");
            assert!(
                !suggestion.contains("  "),
                "busy={busy} suggestion={suggestion:?}"
            );

            let reval = preflight_revalidation_timeout_error(
                PID,
                WID,
                std::time::Duration::from_millis(500),
                0,
                500,
                0,
                1_000,
                1_500,
                busy,
            );
            let reval_msg = reval
                .content
                .iter()
                .find_map(|part| match part {
                    Content::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .expect("revalidation timeout error text");
            assert!(!reval_msg.contains("  "), "busy={busy} msg={reval_msg:?}");
            assert!(!reval_msg.contains('\n'), "busy={busy} msg={reval_msg:?}");
            let rs = reval.structured_content.expect("revalidation payload");
            assert_eq!(rs["code"], "windowserver_busy");
            assert_eq!(rs["reason"], "preflight_revalidation_timed_out");
            assert_eq!(rs["preflight_revalidation_timed_out"], true);
            assert!(rs.get("preflight_timed_out").is_none());
            assert_eq!(rs["revalidation_ms"], 500);
            assert_eq!(rs["timings_ms"]["revalidation"], 500);
            assert_eq!(rs["timings_ms"]["preflight"], 0);
            assert_eq!(rs["timings_ms"]["ax_walk"], 1_000);
            assert_eq!(rs["timings_ms"]["total"], 1_500);
        }
    }
}
