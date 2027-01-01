// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Bounded UI Automation calls: the process-wide single-flight gate, the
//! desktop health probe, point/accelerator invocation and the pointer-shape
//! hit-test. Window listing does not use UIA (see `crate::win32::windows`).

// We pattern-match against `UIA_*ControlTypeId` constants from the `windows`
// crate, which use mixed case we can't rename. The lint's suggested rewrite
// (UIA_BUTTON_CONTROL_TYPE_ID) would silently shadow the external constant
// with a fresh local binding and break the match. Mirrors overlay.rs:12.
#![allow(non_upper_case_globals)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use cua_driver_core::single_flight::{run_within, Claim, Refusal, SingleFlight, Unanswered};

use anyhow::{bail, Context};
use windows::core::Interface;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Variant::{VT_ARRAY, VT_BSTR, VT_I4};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::WindowsAndMessaging::IsChild;

use super::{read_cached_bool_strict, root_belongs_to_window, snapshot::RetainedElement};

/// HRESULT for "COM already initialized in another mode on this thread."
/// Returned by `CoInitializeEx` when something else (a previous call in the
/// same task, or a library on the same OS thread) picked a different
/// apartment. Safe to ignore — COM is up either way.
const RPC_E_CHANGED_MODE: i32 = -2147417850; // 0x80010106
/// Subtree scans: keep the pre-existing interactive operation budget.
const SUBTREE_OP_TIMEOUT: Duration = Duration::from_secs(4);
/// Health probes run on their own single-flight gate with the same budget so
/// a cold COM/UIA activation can finish without blocking indefinitely.
const HEALTH_PROBE_TIMEOUT: Duration = SUBTREE_OP_TIMEOUT;

pub(crate) enum UiaDeadlineError {
    Timeout,
    Busy,
    Unavailable,
}

/// Process-wide gate for blocking UIA calls.
///
/// Windows offers no safe way to cancel a COM provider call in another thread.
/// The gate therefore remains owned by a timed-out worker until that worker
/// actually returns. Retries fail fast instead of stranding more threads, then
/// resume as soon as the provider call returns (no cooldown).
fn uia_single_flight() -> &'static Arc<SingleFlight> {
    static GATE: OnceLock<Arc<SingleFlight>> = OnceLock::new();
    GATE.get_or_init(|| Arc::new(SingleFlight::new(Duration::ZERO)))
}

/// Dedicated single-flight gate for the UIA health probe.
///
/// Kept separate from [`uia_single_flight`] so a slow diagnostic probe cannot
/// starve targeted UIA calls (click, hotkey, pointer shape), and an in-flight
/// call against one slow window cannot cause `doctor` or `health_report` to
/// report UI Automation as unavailable.
fn health_probe_single_flight() -> &'static Arc<SingleFlight> {
    static GATE: OnceLock<Arc<SingleFlight>> = OnceLock::new();
    GATE.get_or_init(|| Arc::new(SingleFlight::new(Duration::ZERO)))
}

/// The gate for one process's element reads, kept only while a worker holds it.
fn process_single_flight(pid: u32) -> Arc<SingleFlight> {
    static GATES: OnceLock<Mutex<HashMap<u32, Arc<SingleFlight>>>> = OnceLock::new();
    let mut gates = GATES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    gates.retain(|_, gate| Arc::strong_count(gate) > 1);
    gates
        .entry(pid)
        .or_insert_with(|| Arc::new(SingleFlight::new(Duration::ZERO)))
        .clone()
}

/// Run `f` on a dedicated thread under `gate`. `f` receives the flag that is
/// set when the caller's deadline fires, so it can skip side effects the
/// caller will no longer observe.
fn run_uia_single_flight<T, F>(
    gate: &Arc<SingleFlight>,
    stage: &'static str,
    timeout: Duration,
    fallback: &'static str,
    f: F,
) -> Result<T, UiaDeadlineError>
where
    T: Send + 'static,
    F: FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
{
    run_uia_for(gate, 0, stage, timeout, fallback, f).map_err(|(error, _)| error)
}

/// [`run_uia_single_flight`] for `target`. The error carries whether the call
/// it concerns is for `target`: always for a timeout, and for `Busy` only when
/// the call still holding the gate was admitted for that window.
fn run_uia_for<T, F>(
    gate: &Arc<SingleFlight>,
    target: u64,
    stage: &'static str,
    timeout: Duration,
    fallback: &'static str,
    f: F,
) -> Result<T, (UiaDeadlineError, bool)>
where
    T: Send + 'static,
    F: FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
{
    let name = format!("cua-uia-{stage}");
    let answer = gate.run_for(target, &name, timeout, |cancelled| {
        crate::dpi::owned_thread(move || f(cancelled))()
    });
    let failure = match answer {
        Ok(Ok(result)) => return Ok(result),
        Ok(Err(error)) => {
            tracing::warn!(target: "uia_windows_enum", "UIA {stage} thread did not run: {error}");
            UiaDeadlineError::Unavailable
        }
        Err(Unanswered::Refused(refusal)) => {
            tracing::debug!(
                target: "uia_windows_enum",
                "UIA {stage} skipped while another provider call is in flight"
            );
            let same = matches!(refusal, Refusal::Busy { target: holder, .. } if holder == target);
            return Err((UiaDeadlineError::Busy, same));
        }
        Err(Unanswered::NotStarted(e)) => {
            tracing::warn!(target: "uia_windows_enum", "failed to spawn UIA {stage} thread: {e}");
            UiaDeadlineError::Unavailable
        }
        Err(Unanswered::TimedOut) => {
            tracing::warn!(
                target: "uia_windows_enum",
                "UIA {stage} exceeded {}ms; falling back to {fallback}; no other UIA worker on this gate will start until this provider call returns",
                timeout.as_millis()
            );
            UiaDeadlineError::Timeout
        }
        Err(Unanswered::Lost) => {
            tracing::warn!(target: "uia_windows_enum", "UIA {stage} thread exited without a result");
            UiaDeadlineError::Unavailable
        }
    };
    Err((failure, true))
}

fn run_uia_with_deadline<T, F>(
    stage: &'static str,
    timeout: Duration,
    fallback: &'static str,
    f: F,
) -> Result<T, UiaDeadlineError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    run_uia_with_deadline_cancelable(stage, timeout, fallback, |_| f())
}

fn run_uia_with_deadline_cancelable<T, F>(
    stage: &'static str,
    timeout: Duration,
    fallback: &'static str,
    f: F,
) -> Result<T, UiaDeadlineError>
where
    T: Send + 'static,
    F: FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
{
    run_uia_single_flight(uia_single_flight(), stage, timeout, fallback, f)
}

/// How a deadline-bounded pattern action on a cached element ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PatternActionWait<T> {
    /// The worker returned before the deadline.
    Finished(T),
    /// The provider call started and has not returned. A synchronous pattern
    /// such as `Invoke` runs the app's handler before it returns, so a handler
    /// that opens a modal dialog keeps the call open until the dialog closes.
    Started,
    /// The provider did not reach the call before the deadline, and the call
    /// was cancelled, so nothing was sent.
    NotStarted,
}

/// Run a pattern action on its own COM (MTA) thread and wait at most `timeout`
/// for it. `f` begins its [`Claim`] right before the provider call and skips
/// the call when that answers `false`.
///
/// This stays outside the process-wide UIA gate: a handler blocked on a modal
/// dialog can hold its thread for as long as the dialog stays open, and the
/// gate would refuse every other UIA call for that whole time. The stranded
/// thread ends when the provider call returns.
pub(crate) fn run_pattern_action_with_deadline<T, F>(
    stage: &'static str,
    timeout: Duration,
    f: F,
) -> PatternActionWait<T>
where
    T: Send + 'static,
    F: FnOnce(&Claim) -> T + Send + 'static,
{
    let start = Claim::default();
    let worker_start = start.clone();
    let answer = run_within(
        &format!("cua-uia-{stage}"),
        timeout,
        crate::dpi::owned_thread(move || {
            // `f` releases every interface it holds before it returns, so
            // they all drop before CoUninitialize.
            let _com = ComInit::new();
            f(&worker_start)
        }),
    );
    match answer {
        Ok(Ok(result)) => return PatternActionWait::Finished(result),
        Err(Unanswered::NotStarted(e)) => {
            tracing::warn!(target: "uia_windows_enum", "failed to spawn UIA {stage} thread: {e}");
            return PatternActionWait::NotStarted;
        }
        _ => {}
    }
    if start.cancel() {
        tracing::warn!(
            target: "uia_windows_enum",
            "UIA {stage} provider did not answer within {}ms; nothing was sent",
            timeout.as_millis()
        );
        PatternActionWait::NotStarted
    } else {
        tracing::info!(
            target: "uia_windows_enum",
            "UIA {stage} has not returned after {}ms; its handler is still running",
            timeout.as_millis()
        );
        PatternActionWait::Started
    }
}

/// Deadline for one pattern action on a cached element. Matches the budget of
/// the coordinate Invoke route.
pub(crate) const PATTERN_ACTION_TIMEOUT: Duration = SUBTREE_OP_TIMEOUT;

/// Run a focused-document probe for `target` on its own gate. The error
/// carries whether the probe it concerns is for `target`.
pub(crate) fn run_focused_document_uia<T, F>(
    target: u64,
    f: F,
) -> Result<T, (UiaDeadlineError, bool)>
where
    T: Send + 'static,
    F: FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
{
    static GATE: OnceLock<Arc<SingleFlight>> = OnceLock::new();
    const FOCUSED_DOCUMENT_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
    run_uia_for(
        GATE.get_or_init(|| Arc::new(SingleFlight::new(Duration::ZERO))),
        target,
        "focused document typing",
        FOCUSED_DOCUMENT_PROBE_TIMEOUT,
        "an error without typing if no write started; otherwise an unknown-effect result without retry",
        f,
    )
}

struct ComInit {
    needs_uninit: bool,
}

impl ComInit {
    fn new() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_err() && hr.0 != RPC_E_CHANGED_MODE {
            tracing::debug!(target: "uia_windows_enum", "CoInitializeEx returned {hr:?}");
        }
        Self {
            needs_uninit: hr.is_ok(),
        }
    }
}

impl Drop for ComInit {
    fn drop(&mut self) {
        if self.needs_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

/// Build an IUIAutomation instance after COM is initialized.
fn create_uia() -> windows::core::Result<IUIAutomation> {
    let result = unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) };
    if let Err(ref e) = result {
        tracing::warn!(target: "uia_windows_enum", "CoCreateInstance(CUIAutomation) failed: {e}");
    }
    result
}

fn get_uia() -> Option<IUIAutomation> {
    create_uia().ok()
}

/// Verify that UI Automation can be activated and read the cached desktop root
/// element for `cua-driver doctor` and `health_report`.
///
/// Window listing uses Win32 exclusively (see `crate::win32::windows`), and
/// UIA tools target individual HWNDs, so the probe intentionally avoids
/// desktop-wide `FindAll(TreeScope_Children, ...)`: enumerating every
/// top-level child queries every window's provider (including invisible
/// background helper windows that do not service `WM_GETOBJECT`), causing a
/// single hung unrelated app to fail the health check even when UIA is healthy
/// (#3895).
pub(crate) fn probe_desktop_availability() -> Result<(), String> {
    probe_availability_with_gate(
        health_probe_single_flight(),
        HEALTH_PROBE_TIMEOUT,
        probe_desktop_availability_unbounded,
    )
}

fn probe_availability_with_gate<F>(
    gate: &Arc<SingleFlight>,
    timeout: Duration,
    probe: F,
) -> Result<(), String>
where
    F: FnOnce() -> Result<(), String> + Send + 'static,
{
    match run_uia_single_flight(
        gate,
        "health probe",
        timeout,
        "unverified UIA health",
        |_| probe(),
    ) {
        Ok(result) => result,
        Err(UiaDeadlineError::Timeout) => Err(
            crate::diagnostics::ui_automation_probe_timeout_error(timeout),
        ),
        Err(UiaDeadlineError::Busy) => {
            Err(crate::diagnostics::UIA_HEALTH_PROBE_BUSY_ERROR.to_owned())
        }
        Err(UiaDeadlineError::Unavailable) => {
            Err("UI Automation health worker is unavailable".to_owned())
        }
    }
}

fn probe_desktop_availability_unbounded() -> Result<(), String> {
    // Declared first so UIA interfaces are released before COM is uninitialized.
    let _com = ComInit::new();
    let automation =
        create_uia().map_err(|e| format!("CoCreateInstance(CUIAutomation) failed: {e}"))?;
    unsafe {
        let cache_req = automation
            .CreateCacheRequest()
            .map_err(|e| format!("CreateCacheRequest: {e}"))?;
        cache_req
            .SetTreeScope(TreeScope_Element)
            .map_err(|e| format!("SetTreeScope(TreeScope_Element): {e}"))?;
        cache_req
            .AddProperty(UIA_ControlTypePropertyId)
            .map_err(|e| format!("AddProperty(ControlType): {e}"))?;
        let root = automation
            .GetRootElementBuildCache(&cache_req)
            .map_err(|e| format!("GetRootElementBuildCache: {e}"))?;
        let _ = root
            .CachedControlType()
            .map_err(|e| format!("CachedControlType: {e}"))?;
    }
    Ok(())
}

/// Invoke on these roles preserves the requested action anywhere in the rect.
/// A canvas or other surface needs the exact pixel instead (#1621).
fn is_coord_independent_role(ct: UIA_CONTROLTYPE_ID) -> bool {
    matches!(
        ct,
        UIA_ButtonControlTypeId
            | UIA_MenuItemControlTypeId
            | UIA_HyperlinkControlTypeId
            | UIA_TabItemControlTypeId
            | UIA_ListItemControlTypeId
            | UIA_CheckBoxControlTypeId
            | UIA_RadioButtonControlTypeId
            | UIA_SplitButtonControlTypeId
            | UIA_TreeItemControlTypeId
    )
}

fn point_pattern_available<T>(
    result: windows::core::Result<T>,
) -> Result<bool, PointInvokeOutcome> {
    match result {
        Ok(_) => Ok(true),
        // GetCurrentPattern returns a null interface for an unsupported pattern;
        // windows-rs represents that successful null result as Error::empty().
        Err(error)
            if error.code().is_ok()
                || error.code() == windows::Win32::Foundation::E_NOINTERFACE
                || error.code().0 as u32 == UIA_E_NOTSUPPORTED =>
        {
            Ok(false)
        }
        Err(_) => Err(PointInvokeOutcome::Unavailable),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PointInvokeOutcome {
    Invoked,
    Miss,
    Busy,
    Timeout,
    Unavailable,
}

impl PointInvokeOutcome {
    fn from_worker(result: Result<Self, UiaDeadlineError>) -> Self {
        match result {
            Ok(outcome) => outcome,
            Err(UiaDeadlineError::Busy) => Self::Busy,
            Err(UiaDeadlineError::Timeout) => Self::Timeout,
            Err(UiaDeadlineError::Unavailable) => Self::Unavailable,
        }
    }
}

/// Search the requested HWND's subtree, including hosted UWP controls.
/// Desktop hit-testing can pick a covering window or the outer host pane.
/// The smallest actionable rectangle approximates the deepest match. Only
/// a completed miss (including a verified native Qt button) permits posting.
pub(crate) fn try_invoke_in_window_at_point(hwnd: isize, sx: i32, sy: i32) -> PointInvokeOutcome {
    if hwnd == 0 {
        return PointInvokeOutcome::Unavailable;
    }
    // Skip before taking the UIA gate or starting COM: walking a higher-integrity
    // window's tree can crash uiautomationcore.dll (#3656). Return `Miss` (not
    // `Unavailable`) so `os::click` does not claim the effect is unknown and
    // falls through to PostMessage, which refuses a confirmed higher level.
    if let Some(bar) = crate::input::uia_barrier(hwnd as u64) {
        tracing::debug!(target: "click", "skipping UIA hit-test invoke: {}", bar.why);
        return PointInvokeOutcome::Miss;
    }
    PointInvokeOutcome::from_worker(run_uia_with_deadline_cancelable(
        "window hit-test invoke",
        SUBTREE_OP_TIMEOUT,
        "an unknown-effect error without another input attempt",
        move |cancelled| try_invoke_in_window_at_point_unbounded(hwnd, sx, sy, &cancelled),
    ))
}

fn try_invoke_in_window_at_point_unbounded(
    hwnd: isize,
    sx: i32,
    sy: i32,
    cancelled: &AtomicBool,
) -> PointInvokeOutcome {
    use PointInvokeOutcome::{Invoked, Miss, Timeout, Unavailable};
    use QtLiveClickTarget::*;
    // Keep this first so COM interfaces drop before CoUninitialize.
    let _com = ComInit::new();
    if hwnd == 0 {
        return Unavailable;
    }
    let Some(uia) = get_uia() else {
        return Unavailable;
    };
    unsafe {
        let root = match uia.ElementFromHandle(HWND(hwnd as *mut _)) {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!(target: "click", "ElementFromHandle(0x{hwnd:x}) failed: {e}");
                return Unavailable;
            }
        };
        let cond = match uia.CreateTrueCondition() {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!(target: "click", "CreateTrueCondition failed: {e}");
                return Unavailable;
            }
        };
        let arr = match root.FindAll(TreeScope_Subtree, &cond) {
            Ok(a) => a,
            Err(e) => {
                tracing::debug!(target: "click", "FindAll(Subtree) on 0x{hwnd:x} failed: {e}");
                return Unavailable;
            }
        };
        let Ok(n) = arr.Length() else {
            return Unavailable;
        };
        let mut best: Option<(IUIAutomationElement, i64)> = None;
        for i in 0..n {
            if cancelled.load(Ordering::Acquire) {
                return Timeout;
            }
            let Ok(elem) = arr.GetElement(i) else {
                return Unavailable;
            };
            let Ok(rect) = elem.CurrentBoundingRectangle() else {
                return Unavailable;
            };
            if !point_in_rect_half_open((sx, sy), rect) {
                continue;
            }
            let has_invoke =
                match point_pattern_available(elem.GetCurrentPattern(UIA_InvokePatternId)) {
                    Ok(available) => available,
                    Err(outcome) => return outcome,
                };
            let has_expand = match point_pattern_available(
                elem.GetCurrentPattern(UIA_ExpandCollapsePatternId),
            ) {
                Ok(available) => available,
                Err(outcome) => return outcome,
            };
            if !has_invoke && !has_expand {
                continue;
            }
            match elem.CurrentControlType() {
                Ok(role) if is_coord_independent_role(role) => {}
                Ok(_) => continue,
                Err(_) => return Unavailable,
            }
            let w = (i64::from(rect.right) - i64::from(rect.left)).max(0);
            let h = (i64::from(rect.bottom) - i64::from(rect.top)).max(0);
            let area = w.saturating_mul(h);
            if best.as_ref().is_none_or(|(_, prev)| area < *prev) {
                best = Some((elem, area));
            }
        }
        let Some((winner, _)) = best else {
            tracing::debug!(target: "click", "no Invoke/ExpandCollapse descendant of 0x{hwnd:x} contains screen ({sx},{sy}) (scanned {n} elems)");
            return Miss;
        };
        if cancelled.load(Ordering::Acquire) {
            tracing::debug!(target: "click", "UIA hit-test invoke cancelled before activation");
            return Timeout;
        }
        // Qt menu items can expose both patterns, but only Expand opens the menu.
        let winner_has_expand =
            match point_pattern_available(winner.GetCurrentPattern(UIA_ExpandCollapsePatternId)) {
                Ok(available) => available,
                Err(outcome) => return outcome,
            };
        let qt = (!winner_has_expand && crate::input::delivery::is_qt_native_window(hwnd as u64))
            .then(|| {
                qt_native_cached_target(&uia, hwnd as u64, &winner, Some((sx, sy)), cancelled)
            });
        if cancelled.load(Ordering::Acquire) {
            return Timeout;
        }
        match qt {
            Some(Onscreen(_)) => {
                tracing::debug!(target: "click", "skipping Qt Invoke at ({sx},{sy})");
                return Miss;
            }
            Some(Unreadable) => return Unavailable,
            Some(Disabled | OffscreenOrClipped) | None => {}
        }
        crate::uia::fg_bypass::run_with_uwp_bypass(hwnd, || {
            if cancelled.load(Ordering::Acquire) {
                return Timeout;
            }
            if winner_has_expand {
                // A failed activation may already have taken effect. Do not replay it.
                let Ok(ec) = winner
                    .GetCurrentPattern(UIA_ExpandCollapsePatternId)
                    .and_then(|p| p.cast::<IUIAutomationExpandCollapsePattern>())
                else {
                    return Unavailable;
                };
                if cancelled.load(Ordering::Acquire) {
                    return Timeout;
                }
                return if ec.Expand().is_ok() {
                    Invoked
                } else {
                    Unavailable
                };
            }
            let Ok(inv) = winner
                .GetCurrentPattern(UIA_InvokePatternId)
                .and_then(|p| p.cast::<IUIAutomationInvokePattern>())
            else {
                return Unavailable;
            };
            if cancelled.load(Ordering::Acquire) {
                return Timeout;
            }
            match inv.Invoke() {
                Ok(()) => Invoked,
                Err(e) => {
                    tracing::debug!(target: "click", "UIA Invoke (windowed) at ({sx},{sy}) failed: {e}");
                    Unavailable
                }
            }
        })
    }
}

fn point_in_rect_half_open((x, y): (i32, i32), rect: RECT) -> bool {
    (rect.left..rect.right).contains(&x) && (rect.top..rect.bottom).contains(&y)
}

#[derive(Clone)]
struct QtScaleProbe {
    j: i64,
    dpi: u32,
    left_edge: bool,
    edge_point: (i32, i32),
    edge_hit_runtime_id: Vec<i32>,
    hit_runtime_id: Vec<i32>,
}

#[derive(Clone, Default)]
struct QtCachedNode {
    runtime_id: Option<Vec<i32>>,
    rect: Option<RECT>,
    offscreen: Option<bool>,
    role: Option<UIA_CONTROLTYPE_ID>,
    native: Option<HWND>,
    enabled: Option<bool>,
    invoke: Option<bool>,
    toggle: Option<bool>,
    selection: Option<bool>,
    expand: Option<bool>,
}

struct QtCachedLevel {
    node: QtCachedNode,
    children: Vec<QtCachedNode>,
}

fn qt_ancestor_allows_posting(role: UIA_CONTROLTYPE_ID) -> bool {
    !is_coord_independent_role(role)
        && !matches!(
            role,
            UIA_DocumentControlTypeId
                | UIA_TableControlTypeId
                | UIA_DataGridControlTypeId
                | UIA_ListControlTypeId
                | UIA_TreeControlTypeId
        )
}

fn evaluate_qt_cached_chain(
    root_hwnd: HWND,
    requested_point: Option<(i32, i32)>,
    probe: Option<&QtScaleProbe>,
    levels: &[QtCachedLevel],
    in_bounds: impl Fn((i32, i32)) -> bool,
    belongs_to_root: impl Fn(HWND) -> bool,
) -> QtLiveClickTarget {
    use QtLiveClickTarget::*;
    let Some(button) = levels.last() else {
        return OffscreenOrClipped;
    };
    let node = &button.node;
    if node.enabled == Some(false) {
        return Disabled;
    }
    let Some(pt) = node.rect.and_then(|r| {
        requested_point
            .or_else(|| control_center(r))
            .filter(|&p| point_in_rect_half_open(p, r))
    }) else {
        return Unreadable;
    };
    let Some(parent) = levels.len().checked_sub(2).map(|i| &levels[i]) else {
        return OffscreenOrClipped;
    };
    let Some(probe) = probe.filter(|p| {
        (1..=i64::from(i32::MAX)).contains(&p.j)
            && p.dpi >= 96
            && !p.edge_hit_runtime_id.is_empty()
            && !p.hit_runtime_id.is_empty()
    }) else {
        return OffscreenOrClipped;
    };
    let Some(probe_point) = i32::try_from(probe.j).ok().and_then(|j| {
        if probe.left_edge {
            probe
                .edge_point
                .0
                .checked_sub(j)
                .map(|x| (x, probe.edge_point.1))
        } else {
            probe
                .edge_point
                .1
                .checked_sub(j)
                .map(|y| (probe.edge_point.0, y))
        }
    }) else {
        return OffscreenOrClipped;
    };
    let probe_ok = node.runtime_id.as_deref() == Some(probe.edge_hit_runtime_id.as_slice())
        && node.runtime_id.as_deref() != Some(probe.hit_runtime_id.as_slice())
        && node.rect.is_some_and(|r| {
            if probe.left_edge {
                r.left == probe.edge_point.0 && (r.top..r.bottom).contains(&probe.edge_point.1)
            } else {
                r.top == probe.edge_point.1 && (r.left..r.right).contains(&probe.edge_point.0)
            }
        })
        && levels[..levels.len() - 1].iter().all(|l| {
            l.node.rect.is_some_and(|r| {
                point_in_rect_half_open(probe_point, r)
                    && point_in_rect_half_open(probe.edge_point, r)
            })
        })
        && (parent.node.runtime_id.as_deref() == Some(probe.hit_runtime_id.as_slice())
            || parent.children.iter().any(|c| {
                c.runtime_id.as_deref() == Some(probe.hit_runtime_id.as_slice())
                    && c.offscreen != Some(true)
                    && c.role.is_some_and(|role| {
                        !matches!(
                            role,
                            UIA_CheckBoxControlTypeId | UIA_RadioButtonControlTypeId
                        )
                    })
                    && c.rect
                        .is_some_and(|sr| !point_in_rect_half_open(probe.edge_point, sr))
            }));
    if !probe_ok {
        return OffscreenOrClipped;
    }
    // An accepted ElementFromPoint probe at `edge_point` (hitting the button) and
    // `left - j` / `top - j` (leaving it) bounds Qt's effective scale by `2*j + 2`.
    let scale = 2 * probe.j + 2;
    let (pad, lead, trail, min_span) = (scale + 1, scale + 1, 2 * scale, 3 * scale + 2);
    // QToolButton::MenuButtonPopup exposes the same UIA properties as a plain button;
    // keep horizontal edges outside PM_MenuButtonIndicator on both LTR and RTL sides.
    let menu_margin = (19 * i64::from(probe.dpi) + 95) / 96;
    let (px, py) = (i64::from(pt.0), i64::from(pt.1));
    let hit_with = |r: RECT, x_lead: i64, x_trail: i64| {
        let (l, t, right, b) = (
            i64::from(r.left),
            i64::from(r.top),
            i64::from(r.right),
            i64::from(r.bottom),
        );
        right - l >= min_span
            && b - t >= min_span
            && (l + x_lead..right - x_trail).contains(&px)
            && (t + lead..b - trail).contains(&py)
    };
    let button_hit = |r: RECT| hit_with(r, lead.max(menu_margin), trail.max(menu_margin));
    let hit = |r: RECT| hit_with(r, lead, trail);
    let overlaps = |r: RECT| {
        (i64::from(r.left) - pad..i64::from(r.right) + pad).contains(&px)
            && (i64::from(r.top) - pad..i64::from(r.bottom) + pad).contains(&py)
    };

    // QWidget containers can expose Invoke even when they have no primary action.
    let plain = |n: &QtCachedNode| {
        n.native
            .is_some_and(|h| h.0.is_null() || belongs_to_root(h))
            && [n.toggle, n.selection, n.expand] == [Some(false); 3]
    };
    // QCheckBox and QRadioButton report only their indicator+label rect, not
    // the full QWidget geometry that intercepts pointer clicks.
    let clear = |child: &QtCachedNode| {
        child.rect.is_some_and(|r| {
            child.offscreen == Some(true)
                || (!overlaps(r)
                    && child.role.is_some_and(|role| {
                        !matches!(
                            role,
                            UIA_CheckBoxControlTypeId | UIA_RadioButtonControlTypeId
                        )
                    }))
        })
    };
    if !in_bounds(pt)
        || root_hwnd.0.is_null()
        || levels[0].node.native != Some(root_hwnd)
        || !node.rect.is_some_and(button_hit)
        || !plain(node)
        || node.enabled != Some(true)
        || node.offscreen != Some(false)
        || node.role != Some(UIA_ButtonControlTypeId)
        || node.invoke != Some(true)
        || node.runtime_id.as_ref().is_none_or(Vec::is_empty)
        || !button.children.iter().all(clear)
    {
        return OffscreenOrClipped;
    }
    for [level, next] in levels.array_windows() {
        let parent = &level.node;
        if !plain(parent)
            || !parent.role.is_some_and(qt_ancestor_allows_posting)
            || !parent.rect.is_some_and(hit)
        {
            return OffscreenOrClipped;
        }
        let mut found = false;
        for child in &level.children {
            if child.runtime_id.as_ref().is_none_or(Vec::is_empty) {
                return OffscreenOrClipped;
            }
            if child.runtime_id == next.node.runtime_id {
                if !child.rect.is_some_and(hit) {
                    return OffscreenOrClipped;
                }
                found = true;
            } else if !clear(child) {
                return OffscreenOrClipped;
            }
        }
        if !found {
            return OffscreenOrClipped;
        }
    }
    Onscreen(pt)
}

unsafe fn variant_runtime_id(v: windows::Win32::System::Variant::VARIANT) -> Option<Vec<i32>> {
    (v.vt() == (VT_ARRAY | VT_I4))
        // The VARIANT owns this array.
        .then(|| super::read_i32_safearray(v.Anonymous.Anonymous.Anonymous.parray))
        .flatten()
}

unsafe fn qt_cached_hit(element: &IUIAutomationElement) -> QtCachedNode {
    QtCachedNode {
        runtime_id: element
            .GetCachedPropertyValue(UIA_RuntimeIdPropertyId)
            .ok()
            .and_then(|v| variant_runtime_id(v)),
        rect: element.CachedBoundingRectangle().ok(),
        offscreen: read_cached_bool_strict(element, UIA_IsOffscreenPropertyId),
        role: element.CachedControlType().ok(),
        ..Default::default()
    }
}

unsafe fn qt_cached_levels(
    uia: &IUIAutomation,
    element: &IUIAutomationElement,
    root: HWND,
    dpi: u32,
    belongs: impl Fn(HWND) -> bool,
    cancelled: &AtomicBool,
) -> Option<(Vec<QtCachedLevel>, QtScaleProbe)> {
    let check = || (!cancelled.load(Ordering::Acquire)).then_some(());
    // Exclude documents and potentially huge item views before requesting any children.
    check()?;
    (!root.0.is_null()).then_some(())?;
    let j = i64::from(dpi.div_ceil(96)) / 2 + 1;
    let walker = uia.ControlViewWalker().ok()?;
    let mut chain = Vec::new();
    let mut node = element.clone();
    loop {
        check()?;
        let role = node.CurrentControlType().ok()?;
        if (chain.is_empty() && role != UIA_ButtonControlTypeId)
            || (!chain.is_empty() && !qt_ancestor_allows_posting(role))
        {
            return None;
        }
        check()?;
        let native = node.CurrentNativeWindowHandle().ok()?;
        if !native.0.is_null() && !belongs(native) {
            return None;
        }
        chain.push(node);
        if native == root {
            break;
        }
        if chain.len() == 64 {
            return None;
        }
        check()?;
        node = walker.GetParentElement(chain.last()?).ok()?;
    }
    let j_px = i32::try_from(j).ok()?;
    let parent = chain.get(1)?;
    check()?;
    let parent_rect = parent.CurrentBoundingRectangle().ok()?;
    check()?;
    let btn_rect = element.CurrentBoundingRectangle().ok()?;
    let mid = control_center(btn_rect)?;
    let (left_edge, probe_pt, edge_point) = if let Some(x) = btn_rect
        .left
        .checked_sub(j_px)
        .filter(|&x| point_in_rect_half_open((x, mid.1), parent_rect))
    {
        (true, (x, mid.1), (btn_rect.left, mid.1))
    } else {
        let y = btn_rect
            .top
            .checked_sub(j_px)
            .filter(|&y| point_in_rect_half_open((mid.0, y), parent_rect))?;
        (false, (mid.0, y), (mid.0, btn_rect.top))
    };
    let hit_id_at = |(x, y)| {
        check()?;
        let hit = uia
            .ElementFromPoint(windows::Win32::Foundation::POINT { x, y })
            .ok()?;
        check()?;
        variant_runtime_id(hit.GetCurrentPropertyValue(UIA_RuntimeIdPropertyId).ok()?)
    };
    let probe = QtScaleProbe {
        j,
        dpi,
        left_edge,
        edge_point,
        edge_hit_runtime_id: hit_id_at(edge_point)?,
        hit_runtime_id: hit_id_at(probe_pt)?,
    };
    let cache = uia.CreateCacheRequest().ok()?;
    let filter = uia.ControlViewCondition().ok()?;
    let scope = TreeScope(TreeScope_Element.0 | TreeScope_Children.0);
    cache.SetTreeScope(scope).ok()?;
    cache.SetTreeFilter(&filter).ok()?;
    for id in [
        UIA_ControlTypePropertyId,
        UIA_BoundingRectanglePropertyId,
        UIA_IsEnabledPropertyId,
        UIA_IsOffscreenPropertyId,
        UIA_NativeWindowHandlePropertyId,
        UIA_RuntimeIdPropertyId,
        UIA_IsInvokePatternAvailablePropertyId,
        UIA_IsTogglePatternAvailablePropertyId,
        UIA_IsSelectionItemPatternAvailablePropertyId,
        UIA_IsExpandCollapsePatternAvailablePropertyId,
    ] {
        cache.AddProperty(id).ok()?;
    }

    // One provider read per level, with the button's own state fetched last.
    let mut levels = Vec::with_capacity(chain.len());
    for node in chain.iter().rev() {
        check()?;
        let updated = node.BuildUpdatedCache(&cache).ok()?;
        let cached = super::nav::elements(updated.GetCachedChildren()).ok()?;
        let children = cached.iter().map(|c| qt_cached_hit(c)).collect();
        let flag = |id| read_cached_bool_strict(&updated, id);
        levels.push(QtCachedLevel {
            node: QtCachedNode {
                native: updated.CachedNativeWindowHandle().ok(),
                enabled: flag(UIA_IsEnabledPropertyId),
                invoke: flag(UIA_IsInvokePatternAvailablePropertyId),
                toggle: flag(UIA_IsTogglePatternAvailablePropertyId),
                selection: flag(UIA_IsSelectionItemPatternAvailablePropertyId),
                expand: flag(UIA_IsExpandCollapsePatternAvailablePropertyId),
                ..qt_cached_hit(&updated)
            },
            children,
        });
    }
    Some((levels, probe))
}

unsafe fn qt_native_cached_target(
    uia: &IUIAutomation,
    hwnd: u64,
    element: &IUIAutomationElement,
    requested_point: Option<(i32, i32)>,
    cancelled: &AtomicBool,
) -> QtLiveClickTarget {
    let root = HWND(hwnd as *mut _);
    let dpi = match (
        windows::Win32::UI::HiDpi::GetDpiForWindow(root),
        crate::win32::window_monitor_dpi(root),
    ) {
        (w, Some((mx, my))) if w >= 96 && mx >= 96 && my >= 96 => w.max(mx).max(my),
        _ => return QtLiveClickTarget::OffscreenOrClipped,
    };
    let belongs =
        |native| root_belongs_to_window(root, Some(native), |p, c| IsChild(p, c).as_bool());
    let Some((levels, probe)) = qt_cached_levels(uia, element, root, dpi, belongs, cancelled)
    else {
        return QtLiveClickTarget::OffscreenOrClipped;
    };
    let in_bounds = |(x, y)| {
        crate::input::point_in_window_bounds(hwnd, x, y)
            && crate::input::point_on_virtual_desktop(x, y)
    };
    evaluate_qt_cached_chain(
        root,
        requested_point,
        Some(&probe),
        &levels,
        in_bounds,
        belongs,
    )
}

/// Find a descendant of `hwnd` whose UIA `AcceleratorKey` property matches
/// `combo` (e.g. `ctrl+s`) and fire its `InvokePattern`.
///
/// Modern XAML / WinUI / UWP apps ignore posted WM_KEYDOWN/WM_KEYUP messages;
/// their keyboard accelerators are surfaced through UI Automation instead.
/// This helper keeps that routing narrow by requiring an advertised
/// AcceleratorKey match before invoking anything.
pub fn try_invoke_accelerator_in_window(hwnd: isize, combo: &str) -> anyhow::Result<(bool, usize)> {
    if hwnd == 0 {
        bail!("invalid target hwnd 0");
    }
    // Refuse before taking the UIA gate or starting COM: walking a higher-integrity
    // window's tree can crash uiautomationcore.dll (#3656). Returning the
    // refusal as an error avoids falsely reporting an empty scan or unknown effect.
    crate::input::refuse_uipi(hwnd as u64)?;
    if let Some(bar) = crate::input::uia_barrier(hwnd as u64) {
        bail!(bar.why);
    }
    let combo = combo.to_owned();
    run_uia_with_deadline_cancelable(
        "accelerator invoke",
        SUBTREE_OP_TIMEOUT,
        "keyboard message delivery",
        move |cancelled| try_invoke_accelerator_in_window_unbounded(hwnd, &combo, &cancelled),
    )
    .unwrap_or_else(|_| {
        Err(anyhow::anyhow!(
            "UIA accelerator scan exceeded {}ms; a UIA provider in the target app is likely unresponsive",
            SUBTREE_OP_TIMEOUT.as_millis()
        ))
    })
}

fn try_invoke_accelerator_in_window_unbounded(
    hwnd: isize,
    combo: &str,
    cancelled: &AtomicBool,
) -> anyhow::Result<(bool, usize)> {
    // Keep this first so COM interfaces drop before CoUninitialize.
    let _com = ComInit::new();
    if hwnd == 0 {
        bail!("invalid target hwnd 0");
    }
    let target = canonical_accelerator(combo)
        .ok_or_else(|| anyhow::anyhow!("invalid accelerator combo `{combo}`"))?;
    let uia = get_uia().ok_or_else(|| anyhow::anyhow!("UI Automation is unavailable"))?;

    unsafe {
        let root = uia
            .ElementFromHandle(HWND(hwnd as *mut _))
            .with_context(|| format!("ElementFromHandle(0x{hwnd:x}) failed"))?;
        let cond = uia
            .CreateTrueCondition()
            .context("CreateTrueCondition failed")?;
        let arr = root
            .FindAll(TreeScope_Subtree, &cond)
            .with_context(|| format!("FindAll(TreeScope_Subtree) on 0x{hwnd:x} failed"))?;
        let count = arr.Length().unwrap_or(0);
        let mut matched_failure: Option<String> = None;

        for i in 0..count {
            let elem = match arr.GetElement(i) {
                Ok(e) => e,
                Err(e) => {
                    tracing::debug!(
                        target: "uia_windows_enum",
                        "GetElement({i}) failed while scanning accelerator {combo}: {e}"
                    );
                    continue;
                }
            };
            // Primary match: the UIA AcceleratorKey property — the conventional
            // place a WinUI / XAML control advertises its shortcut.
            let mut accelerator: Option<String> =
                read_current_bstr(&elem, UIA_AcceleratorKeyPropertyId);
            // Fallback match: many shipping XAML apps (e.g. modern Notepad)
            // don't set AcceleratorKey at all and instead encode the shortcut
            // in the visible element name as a parenthetical hint like
            // "Bold (Ctrl+B)". Scan the Name property for that pattern so
            // toolbar buttons remain reachable via hotkey.
            if accelerator.is_none() {
                if let Some(name) =
                    read_current_bstr(&elem, windows::Win32::UI::Accessibility::UIA_NamePropertyId)
                {
                    if let Some(extracted) = extract_shortcut_from_name(&name) {
                        accelerator = Some(extracted);
                    }
                }
            }
            let accelerator = match accelerator {
                Some(a) => a,
                None => continue,
            };
            let Some(candidate) = canonical_accelerator(&accelerator) else {
                continue;
            };
            if candidate != target {
                continue;
            }

            if cancelled.load(Ordering::Acquire) {
                tracing::debug!(
                    target: "uia_windows_enum",
                    "UIA accelerator invoke cancelled before activation"
                );
                return Ok((false, count as usize));
            }
            // Pattern fallback chain. Different XAML controls expose
            // different "activation" patterns: a Save button uses Invoke, a
            // Bold toggle uses Toggle, a list item uses SelectionItem. Try
            // Invoke first (the conventional shortcut handler), then Toggle
            // (Bold/Italic/etc.). The Notepad toolbar in particular has Bold
            // as a TogglePattern button — calling .Invoke on it returns the
            // misleading "operation completed successfully (0x00000000)"
            // error because Invoke isn't supported on the element.
            match try_invoke_via_patterns(&elem, hwnd, cancelled) {
                Ok(true) => return Ok((true, count as usize)),
                Ok(false) => {
                    matched_failure = Some(format!(
                        "matched AcceleratorKey `{accelerator}`, but the element exposes \
                         neither InvokePattern nor TogglePattern"
                    ));
                }
                Err(e) => {
                    matched_failure = Some(format!(
                        "matched AcceleratorKey `{accelerator}`, but Invoke / Toggle failed: {e}"
                    ));
                }
            }
        }

        if let Some(reason) = matched_failure {
            bail!("{reason}");
        }
        Ok((false, count as usize))
    }
}

fn read_current_bstr(
    element: &IUIAutomationElement,
    property_id: UIA_PROPERTY_ID,
) -> Option<String> {
    unsafe {
        let variant = element.GetCurrentPropertyValue(property_id).ok()?;
        if variant.vt() == VT_BSTR {
            let s = variant.Anonymous.Anonymous.Anonymous.bstrVal.to_string();
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        } else {
            None
        }
    }
}

fn canonical_accelerator(value: &str) -> Option<String> {
    let mut modifiers: Vec<String> = Vec::new();
    let mut keys: Vec<String> = Vec::new();

    for raw in value.split('+') {
        let token = canonical_accelerator_token(raw);
        if token.is_empty() {
            continue;
        }
        if accelerator_modifier_rank(&token).is_some() {
            modifiers.push(token);
        } else {
            keys.push(token);
        }
    }

    if keys.is_empty() {
        return None;
    }

    modifiers.sort_by_key(|m| accelerator_modifier_rank(m).unwrap_or(usize::MAX));
    modifiers.dedup();
    modifiers.extend(keys);
    Some(modifiers.join("+"))
}

fn canonical_accelerator_token(value: &str) -> String {
    if value == " " {
        return "space".to_owned();
    }
    let compact = value.trim().to_ascii_lowercase().replace([' ', '-'], "");
    match compact.as_str() {
        "control" => "ctrl".to_owned(),
        "windows" | "window" | "meta" | "cmd" | "command" => "win".to_owned(),
        "return" => "enter".to_owned(),
        "esc" => "escape".to_owned(),
        "del" => "delete".to_owned(),
        "ins" => "insert".to_owned(),
        "pgup" => "pageup".to_owned(),
        "pgdn" => "pagedown".to_owned(),
        "spacebar" => "space".to_owned(),
        _ => compact,
    }
}

fn accelerator_modifier_rank(value: &str) -> Option<usize> {
    match value {
        "ctrl" => Some(0),
        "shift" => Some(1),
        "alt" => Some(2),
        "win" => Some(3),
        _ => None,
    }
}

/// Try to "activate" a UIA element via the conventional patterns in priority
/// order: InvokePattern (for buttons / menu items that fire an action), then
/// TogglePattern (for Bold / Italic / etc. that flip a binary state).
///
/// `host_hwnd` is the top-level HWND containing the element; it gates the
/// UWP foreground-steal bypass (see `crate::uia::fg_bypass`). Pass `0` if
/// unknown — the bypass becomes a no-op and Invoke/Toggle run unwrapped.
///
/// Returns `Ok(true)` if a pattern was found AND its Invoke/Toggle call
/// succeeded. `Ok(false)` means the element exposes neither pattern (caller
/// should surface an actionable error). `Err` means a pattern was found but
/// its call failed (caller should surface the underlying error).
unsafe fn try_invoke_via_patterns(
    elem: &IUIAutomationElement,
    host_hwnd: isize,
    cancelled: &AtomicBool,
) -> anyhow::Result<bool> {
    // Invoke first — that's what most accelerator-targeted controls advertise.
    if let Ok(pattern) = elem.GetCurrentPattern(UIA_InvokePatternId) {
        if let Ok(inv) = pattern.cast::<IUIAutomationInvokePattern>() {
            if cancelled.load(Ordering::Acquire) {
                return Ok(false);
            }
            return crate::uia::fg_bypass::run_with_uwp_bypass(host_hwnd, || {
                if cancelled.load(Ordering::Acquire) {
                    return Ok(false);
                }
                inv.Invoke()
                    .map(|()| true)
                    .map_err(|e| anyhow::anyhow!("InvokePattern.Invoke: {e}"))
            });
        }
    }
    // Toggle next — Bold/Italic/Underline-style toolbar buttons sit here.
    if let Ok(pattern) = elem.GetCurrentPattern(UIA_TogglePatternId) {
        if let Ok(tog) = pattern.cast::<IUIAutomationTogglePattern>() {
            if cancelled.load(Ordering::Acquire) {
                return Ok(false);
            }
            return crate::uia::fg_bypass::run_with_uwp_bypass(host_hwnd, || {
                if cancelled.load(Ordering::Acquire) {
                    return Ok(false);
                }
                tog.Toggle()
                    .map(|()| true)
                    .map_err(|e| anyhow::anyhow!("TogglePattern.Toggle: {e}"))
            });
        }
    }
    Ok(false)
}

/// Extract a shortcut hint from a UIA element name like `"Bold (Ctrl+B)"`,
/// `"Italic (Ctrl+I)"`, `"Save (Ctrl+S)"` — modern XAML apps (notably modern
/// Notepad) don't set `AcceleratorKey` but encode the shortcut in the visible
/// name. Returns the parenthesized accelerator string if one is present and
/// contains a modifier-like token; otherwise `None`.
fn extract_shortcut_from_name(name: &str) -> Option<String> {
    let open = name.rfind('(')?;
    let close = name[open..].find(')')?;
    let inner = name[open + 1..open + close].trim();
    if inner.is_empty() {
        return None;
    }
    // Require at least one modifier-like token to avoid matching arbitrary
    // parentheticals (e.g. "(2)" or "(beta)").
    let has_modifier = inner.split('+').any(|tok| {
        let t = tok.trim().to_ascii_lowercase();
        matches!(
            t.as_str(),
            "ctrl" | "control" | "shift" | "alt" | "win" | "windows" | "meta" | "cmd" | "command"
        )
    });
    if has_modifier {
        Some(inner.to_owned())
    } else {
        None
    }
}

/// Hit chain (nearest first), each node's bounds `[x, y, w, h]`, and whether
/// the hit is inside a `Document`.
pub(crate) type PointShapeChain = (
    Vec<cua_driver_core::pointer_shape_map::UiaHitNode>,
    Vec<Option<[f64; 4]>>,
    bool,
);

/// Budget for the presence hit-test's UIA work. Short: a hover cursor that
/// misses its deadline just falls back to the arrow.
const POINT_SHAPE_TIMEOUT: Duration = Duration::from_millis(150);
/// An element action's read of the element's state.
const ELEMENT_READ_TIMEOUT: Duration = Duration::from_secs(2);
/// An element action's scroll of an off-screen element into view.
const SCROLL_INTO_VIEW_TIMEOUT: Duration = Duration::from_secs(4);
/// How far up to look for an enclosing `Document` from page text.
const POINT_SHAPE_DOCUMENT_DEPTH: usize = 16;

/// The element under screen point `(sx, sy)` and up to three generic
/// ancestors, as [`cua_driver_core::pointer_shape_map::UiaHitNode`]s, plus whether the
/// hit sits inside a `Document` and each node's bounding rectangle
/// (`[x, y, w, h]`).
///
/// Uses desktop-wide `ElementFromPoint`, which is the right question here
/// ("what is under the pointer", whatever window it belongs to). Where it
/// stops at an outer host pane (UWP frames, see
/// [`try_invoke_in_window_at_point`]), the answer degrades to the arrow.
/// `None` when UIA is unavailable, busy with another call, or over budget.
pub(crate) fn point_shape_chain(sx: i32, sy: i32) -> Option<PointShapeChain> {
    run_uia_with_deadline(
        "pointer shape hit-test",
        POINT_SHAPE_TIMEOUT,
        "the arrow",
        move || point_shape_chain_unbounded(sx, sy),
    )
    .ok()
    .flatten()
}

/// Run `read` on `element` on a worker thread within `timeout`, under `pid`'s
/// gate: `Ok(None)` for an MSAA element or when UI Automation gives no answer,
/// `Err` when the gate is busy or the read is late.
fn read_element_bounded<T, F>(
    pid: u32,
    element: &RetainedElement,
    stage: &'static str,
    timeout: Duration,
    read: F,
) -> Result<Option<T>, ()>
where
    T: Send + 'static,
    F: FnOnce(&RetainedElement, &AtomicBool) -> Option<T> + Send + 'static,
{
    if !element.is_uia() || element.as_ptr() == 0 {
        return Ok(None);
    }
    let element = element.clone();
    run_uia_single_flight(
        &process_single_flight(pid),
        stage,
        timeout,
        "a refusal before any input",
        move |cancelled| {
            let _com = ComInit::new();
            // Moved in after `_com`, so its COM reference drops before CoUninitialize.
            let element = element;
            read(&element, &cancelled)
        },
    )
    .map_err(|_| ())
}

/// Live `IsEnabled` and center; `None` where the read failed.
pub(crate) type EnabledCenter = (Option<bool>, Option<(i32, i32)>);

/// Whether the retained element is enabled, and its live center when that lies
/// inside `hwnd`, in one bounded call. Whether the element is off screen is not
/// read: a covered window still takes posted clicks. A failed read never yields
/// the cached center, which may now hold another control.
pub(crate) fn enabled_center_bounded(
    pid: u32,
    hwnd: u64,
    target: &RetainedElement,
) -> Result<EnabledCenter, ()> {
    read_element_bounded(
        pid,
        target,
        "enabled and bounds read",
        ELEMENT_READ_TIMEOUT,
        move |retained, _| {
            // SAFETY: read_element_bounded owns a reference on this COM thread.
            let element = std::mem::ManuallyDrop::new(unsafe {
                IUIAutomationElement::from_raw(retained.as_ptr() as *mut _)
            });
            Some((
                retained.element_is_enabled(),
                center_in_window(hwnd, &element),
            ))
        },
    )
    .map(Option::unwrap_or_default)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum QtLiveClickTarget {
    Disabled,
    Unreadable,
    OffscreenOrClipped,
    Onscreen((i32, i32)),
}

pub(crate) fn qt_native_live_click_target_bounded(
    pid: u32,
    hwnd: u64,
    target: &RetainedElement,
) -> Result<QtLiveClickTarget, ()> {
    read_element_bounded(
        pid,
        target,
        "Qt button read",
        ELEMENT_READ_TIMEOUT,
        move |retained, cancelled| unsafe {
            let check = || (!cancelled.load(Ordering::Acquire)).then_some(());
            check()?;
            let enabled = retained.element_is_enabled();
            check()?;
            if enabled == Some(false) {
                return Some(QtLiveClickTarget::Disabled);
            }
            let uia = get_uia()?;
            let raw = retained.as_ptr() as *mut _;
            let element = IUIAutomationElement::from_raw_borrowed(&raw)?;
            let outcome = qt_native_cached_target(&uia, hwnd, element, None, cancelled);
            check()?;
            Some(outcome)
        },
    )
    .map(|read| read.unwrap_or(QtLiveClickTarget::Unreadable))
}

fn center_in_window(hwnd: u64, element: &IUIAutomationElement) -> Option<(i32, i32)> {
    let (x, y) = control_center(unsafe { element.CurrentBoundingRectangle() }.ok()?)?;
    crate::input::point_in_window_bounds(hwnd, x, y).then_some((x, y))
}

fn control_center(rect: RECT) -> Option<(i32, i32)> {
    let mid = |a: i32, b: i32| (i64::from(a) + i64::from(b)).div_euclid(2) as i32;
    (rect.right > rect.left && rect.bottom > rect.top)
        .then(|| (mid(rect.left, rect.right), mid(rect.top, rect.bottom)))
}

#[test]
fn button_center_tracks_the_settled_layout_and_rejects_empty_bounds() {
    use windows::Win32::Foundation::RECT;
    let initial = RECT {
        left: -220,
        top: 338,
        right: -152,
        bottom: 372,
    };
    let settled = RECT {
        top: 302,
        bottom: 336,
        ..initial
    };
    assert_eq!(control_center(initial), Some((-186, 355)));
    assert_eq!(control_center(settled), Some((-186, 319)));
    assert_eq!(control_center(RECT::default()), None);
}

/// `element`'s live `IsEnabled` within [`ELEMENT_READ_TIMEOUT`].
pub(crate) fn element_is_enabled_bounded(
    pid: u32,
    element: &RetainedElement,
) -> Result<Option<bool>, ()> {
    read_element_bounded(
        pid,
        element,
        "is-enabled read",
        ELEMENT_READ_TIMEOUT,
        |element, _| element.element_is_enabled(),
    )
}

/// `element`'s live `IsOffscreen` within [`ELEMENT_READ_TIMEOUT`], under the
/// gate of `hwnd`'s process.
pub(crate) fn element_is_offscreen_bounded(
    hwnd: u64,
    element: &RetainedElement,
) -> Result<Option<bool>, ()> {
    read_element_bounded(
        crate::win32::window_owner_pid(hwnd).unwrap_or(0),
        element,
        "off-screen read",
        ELEMENT_READ_TIMEOUT,
        // SAFETY: the worker's `element` holds its own reference for the whole call.
        |element, _| unsafe { crate::uia::scroll::element_is_offscreen(element.as_ptr()) },
    )
}

/// [`crate::uia::scroll::scroll_into_view_and_recenter`] within
/// [`SCROLL_INTO_VIEW_TIMEOUT`], under the gate of `host_hwnd`'s process.
pub(crate) fn scroll_into_view_bounded(
    host_hwnd: u64,
    element: &RetainedElement,
) -> Result<Option<(i32, i32)>, ()> {
    read_element_bounded(
        crate::win32::window_owner_pid(host_hwnd).unwrap_or(0),
        element,
        "scroll into view",
        SCROLL_INTO_VIEW_TIMEOUT,
        // SAFETY: the worker's `element` holds its own reference for the whole call.
        move |element, _| unsafe {
            crate::uia::scroll::scroll_into_view_and_recenter(host_hwnd, element.as_ptr())
        },
    )
}

fn point_shape_chain_unbounded(sx: i32, sy: i32) -> Option<PointShapeChain> {
    use cua_driver_core::pointer_shape_map::{control_type, is_generic_control, UiaHitNode};
    use windows::Win32::Foundation::POINT;

    // Keep this first so COM interfaces drop before CoUninitialize.
    let _com = ComInit::new();
    let uia = get_uia()?;
    unsafe {
        let hit = uia.ElementFromPoint(POINT { x: sx, y: sy }).ok()?;
        let walker = uia.ControlViewWalker().ok()?;
        let node_of = |e: &IUIAutomationElement| -> UiaHitNode {
            let control_type = e.CurrentControlType().map(|c| c.0).unwrap_or(0);
            let value_read_only = e
                .GetCurrentPattern(UIA_ValuePatternId)
                .and_then(|p| p.cast::<IUIAutomationValuePattern>())
                .and_then(|p| p.CurrentIsReadOnly())
                .ok()
                .map(|b| b.as_bool());
            let text_pattern = matches!(control_type, control_type::DOCUMENT | control_type::EDIT)
                && e.GetCurrentPattern(UIA_TextPatternId).is_ok();
            UiaHitNode {
                control_type,
                enabled: e.CurrentIsEnabled().ok().map(|b| b.as_bool()),
                value_read_only,
                text_pattern,
            }
        };
        let rect_of = |e: &IUIAutomationElement| -> Option<[f64; 4]> {
            let r = e.CurrentBoundingRectangle().ok()?;
            let (w, h) = (r.right - r.left, r.bottom - r.top);
            (w > 0 && h > 0).then_some([r.left as f64, r.top as f64, w as f64, h as f64])
        };

        let mut elements = vec![hit];
        let mut chain = vec![node_of(&elements[0])];
        while elements.len() < 4 && is_generic_control(chain[chain.len() - 1].control_type) {
            let Ok(parent) = walker.GetParentElement(&elements[elements.len() - 1]) else {
                break;
            };
            chain.push(node_of(&parent));
            elements.push(parent);
        }
        let in_document = chain[0].control_type == control_type::TEXT && {
            let mut found = chain
                .iter()
                .any(|n| n.control_type == control_type::DOCUMENT);
            let mut current = elements[elements.len() - 1].clone();
            let mut depth = elements.len();
            while !found && depth < POINT_SHAPE_DOCUMENT_DEPTH {
                let Ok(parent) = walker.GetParentElement(&current) else {
                    break;
                };
                found =
                    parent.CurrentControlType().map(|c| c.0).unwrap_or(0) == control_type::DOCUMENT;
                current = parent;
                depth += 1;
            }
            found
        };
        let rects = elements.iter().map(rect_of).collect();
        Some((chain, rects, in_document))
    }
}

#[cfg(test)]
pub(crate) fn hold_process_gate(pid: u32) -> std::sync::mpsc::Sender<()> {
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let held = run_uia_single_flight(
        &process_single_flight(pid),
        "test hold",
        Duration::from_millis(20),
        "test",
        move |_| {
            let _ = release_rx.recv();
        },
    );
    assert!(matches!(held, Err(UiaDeadlineError::Timeout)));
    release_tx
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::AtomicUsize, mpsc};
    use std::thread;
    use std::time::Instant;

    #[test]
    fn pattern_action_returns_while_its_handler_still_runs() {
        let (release, wait) = mpsc::channel::<()>();
        let started = Instant::now();
        let outcome = run_pattern_action_with_deadline(
            "test modal handler",
            Duration::from_secs(1),
            move |start| {
                assert!(start.begin());
                let _ = wait.recv();
            },
        );
        assert_eq!(outcome, PatternActionWait::Started);
        assert!(started.elapsed() < Duration::from_secs(10));
        release.send(()).unwrap();
    }

    #[test]
    fn pattern_action_skips_a_call_its_provider_reached_too_late() {
        let (release, wait) = mpsc::channel::<()>();
        let (report, reported) = mpsc::channel::<bool>();
        let outcome = run_pattern_action_with_deadline(
            "test silent provider",
            Duration::from_millis(50),
            move |start| {
                let _ = wait.recv();
                let _ = report.send(start.begin());
            },
        );
        assert_eq!(outcome, PatternActionWait::NotStarted);
        release.send(()).unwrap();
        assert_eq!(
            reported.recv_timeout(Duration::from_secs(5)),
            Ok(false),
            "a cancelled action must not reach its provider call"
        );
    }

    #[test]
    fn pattern_action_reports_a_prompt_result() {
        let outcome =
            run_pattern_action_with_deadline("test prompt", Duration::from_secs(5), |start| {
                start.begin()
            });
        assert_eq!(outcome, PatternActionWait::Finished(true));
    }

    #[test]
    fn point_invoke_preserves_worker_outcomes() {
        for outcome in [PointInvokeOutcome::Invoked, PointInvokeOutcome::Miss] {
            assert_eq!(PointInvokeOutcome::from_worker(Ok(outcome)), outcome);
        }
        for (error, expected) in [
            (UiaDeadlineError::Busy, PointInvokeOutcome::Busy),
            (UiaDeadlineError::Timeout, PointInvokeOutcome::Timeout),
            (
                UiaDeadlineError::Unavailable,
                PointInvokeOutcome::Unavailable,
            ),
        ] {
            assert_eq!(PointInvokeOutcome::from_worker(Err(error)), expected);
        }
    }

    #[test]
    fn point_patterns_distinguish_unsupported_from_provider_failure() {
        use windows::core::{Error, HRESULT};
        use windows::Win32::Foundation::{E_FAIL, E_NOINTERFACE, E_POINTER};
        assert_eq!(point_pattern_available(Ok(())), Ok(true));
        assert_eq!(
            point_pattern_available::<()>(Err(Error::empty())),
            Ok(false)
        );
        for code in [E_NOINTERFACE, HRESULT(0x80040204u32 as i32)] {
            assert_eq!(
                point_pattern_available::<()>(Err(Error::from_hresult(code))),
                Ok(false)
            );
        }
        for code in [E_FAIL, E_POINTER] {
            assert_eq!(
                point_pattern_available::<()>(Err(Error::from_hresult(code))),
                Err(PointInvokeOutcome::Unavailable),
            );
        }
    }

    #[test]
    fn a_busy_focused_document_probe_names_the_window_it_was_admitted_for() {
        const TARGET: u64 = 0x1234;
        const OTHER: u64 = 0x5678;
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let first = thread::spawn(move || {
            run_focused_document_uia(TARGET, move |_| {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                7
            })
        });
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        assert!(matches!(
            run_focused_document_uia(TARGET, |_| 0),
            Err((UiaDeadlineError::Busy, true))
        ));
        assert!(matches!(
            run_focused_document_uia(OTHER, |_| 0),
            Err((UiaDeadlineError::Busy, false))
        ));

        release_tx.send(()).unwrap();
        let _ = first.join().unwrap();
    }

    #[test]
    fn wedged_provider_has_bounded_worker_growth_and_recovers_immediately() {
        let gate = Arc::new(SingleFlight::new(Duration::ZERO));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let starts = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let side_effects = Arc::new(AtomicUsize::new(0));

        let first_start = Instant::now();
        let result =
            run_uia_single_flight(&gate, "test wedge", Duration::from_millis(20), "test", {
                let starts = Arc::clone(&starts);
                let active = Arc::clone(&active);
                let max_active = Arc::clone(&max_active);
                let side_effects = Arc::clone(&side_effects);
                move |cancelled| {
                    starts.fetch_add(1, Ordering::AcqRel);
                    let current = active.fetch_add(1, Ordering::AcqRel) + 1;
                    max_active.fetch_max(current, Ordering::AcqRel);
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    if !cancelled.load(Ordering::Acquire) {
                        side_effects.fetch_add(1, Ordering::AcqRel);
                    }
                    active.fetch_sub(1, Ordering::AcqRel);
                }
            });
        assert!(matches!(result, Err(UiaDeadlineError::Timeout)));
        assert_eq!(
            PointInvokeOutcome::from_worker(result.map(|()| PointInvokeOutcome::Miss)),
            PointInvokeOutcome::Timeout,
        );
        assert!(first_start.elapsed() < Duration::from_millis(500));
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        let retries_start = Instant::now();
        for _ in 0..100 {
            let starts = Arc::clone(&starts);
            let retry = run_uia_single_flight(
                &gate,
                "test retry",
                Duration::from_secs(1),
                "test",
                move |_| {
                    starts.fetch_add(1, Ordering::AcqRel);
                },
            );
            assert!(matches!(retry, Err(UiaDeadlineError::Busy)));
            assert_eq!(
                PointInvokeOutcome::from_worker(retry.map(|()| PointInvokeOutcome::Miss)),
                PointInvokeOutcome::Busy,
            );
        }
        assert!(retries_start.elapsed() < Duration::from_millis(500));
        assert_eq!(starts.load(Ordering::Acquire), 1);
        assert_eq!(max_active.load(Ordering::Acquire), 1);

        release_tx.send(()).unwrap();
        let recovery_deadline = Instant::now() + Duration::from_secs(1);
        while gate.is_in_flight() && Instant::now() < recovery_deadline {
            thread::yield_now();
        }
        assert!(!gate.is_in_flight());
        assert_eq!(side_effects.load(Ordering::Acquire), 0);

        let recovered =
            run_uia_single_flight(&gate, "test recovery", Duration::from_secs(1), "test", {
                let starts = Arc::clone(&starts);
                let active = Arc::clone(&active);
                let max_active = Arc::clone(&max_active);
                move |_| {
                    starts.fetch_add(1, Ordering::AcqRel);
                    let current = active.fetch_add(1, Ordering::AcqRel) + 1;
                    max_active.fetch_max(current, Ordering::AcqRel);
                    active.fetch_sub(1, Ordering::AcqRel);
                    42
                }
            });
        assert!(matches!(recovered, Ok(42)));
        assert_eq!(starts.load(Ordering::Acquire), 2);
        assert_eq!(max_active.load(Ordering::Acquire), 1);
    }

    fn wait_for_gate_open(gate: &SingleFlight) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while gate.is_in_flight() && Instant::now() < deadline {
            thread::yield_now();
        }
        assert!(!gate.is_in_flight(), "gate did not reopen after release");
    }

    #[test]
    fn health_probe_gate_is_isolated_from_interaction_gate() {
        assert!(
            !Arc::ptr_eq(health_probe_single_flight(), uia_single_flight()),
            "health probe must not share the interaction single-flight gate"
        );

        let probe_gate = Arc::new(SingleFlight::new(Duration::ZERO));
        let interaction_gate = Arc::new(SingleFlight::new(Duration::ZERO));

        // A wedged interaction call must not make the health probe report busy.
        let (int_started_tx, int_started_rx) = mpsc::channel();
        let (int_release_tx, int_release_rx) = mpsc::channel::<()>();
        let timed_out = run_uia_single_flight(
            &interaction_gate,
            "test interaction",
            Duration::from_millis(20),
            "test",
            move |_| {
                int_started_tx.send(()).unwrap();
                let _ = int_release_rx.recv();
            },
        );
        assert!(matches!(timed_out, Err(UiaDeadlineError::Timeout)));
        int_started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(
            probe_availability_with_gate(&probe_gate, Duration::from_secs(1), || Ok(())),
            Ok(())
        );
        int_release_tx.send(()).unwrap();
        wait_for_gate_open(&interaction_gate);

        // A wedged health probe returns degraded timeout/busy without blocking
        // targeted interaction calls on the interaction gate.
        let (probe_started_tx, probe_started_rx) = mpsc::channel();
        let (probe_release_tx, probe_release_rx) = mpsc::channel::<()>();
        let timeout_err =
            probe_availability_with_gate(&probe_gate, Duration::from_millis(20), move || {
                probe_started_tx.send(()).unwrap();
                let _ = probe_release_rx.recv();
                Ok(())
            })
            .unwrap_err();
        assert!(timeout_err.starts_with(crate::diagnostics::UIA_HEALTH_PROBE_TIMEOUT_PREFIX));
        assert!(crate::diagnostics::is_degraded_ui_automation_error(
            &timeout_err
        ));
        probe_started_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap();

        let busy_err = probe_availability_with_gate(&probe_gate, Duration::from_secs(1), || Ok(()))
            .unwrap_err();
        assert_eq!(busy_err, crate::diagnostics::UIA_HEALTH_PROBE_BUSY_ERROR);
        assert!(crate::diagnostics::is_degraded_ui_automation_error(
            &busy_err
        ));

        let interaction = run_uia_single_flight(
            &interaction_gate,
            "test interaction",
            Duration::from_secs(1),
            "test",
            |_| 7,
        );
        assert!(matches!(interaction, Ok(7)));

        probe_release_tx.send(()).unwrap();
        wait_for_gate_open(&probe_gate);

        // Hard activation failures propagate verbatim and are not degraded.
        let activation_err =
            "CoCreateInstance(CUIAutomation) failed: Class not registered (0x80040154)";
        let err = probe_availability_with_gate(&probe_gate, Duration::from_secs(1), move || {
            Err(activation_err.to_owned())
        })
        .unwrap_err();
        assert_eq!(err, activation_err);
        assert!(!crate::diagnostics::is_degraded_ui_automation_error(&err));
        assert_eq!(
            probe_availability_with_gate(&probe_gate, Duration::from_secs(1), || Ok(())),
            Ok(())
        );
    }

    const HUNG_HIDDEN_HOST_ENV: &str = "CUA_TEST_UIA_PROBE_HUNG_HOST";

    /// Child-process half of [`probe_ignores_hung_hidden_top_level_windows`]:
    /// creates hidden top-level windows whose threads never pump messages so
    /// cross-process `WM_GETOBJECT` queries against them stall.
    #[test]
    #[ignore = "spawned by probe_ignores_hung_hidden_top_level_windows"]
    fn hung_hidden_windows_host() {
        use std::io::Write;
        use windows::core::w;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, WINDOW_EX_STYLE, WINDOW_STYLE,
        };

        if std::env::var_os(HUNG_HIDDEN_HOST_ENV).is_none() {
            return;
        }
        const WINDOW_COUNT: usize = 3;
        let (ready_tx, ready_rx) = mpsc::channel();
        for _ in 0..WINDOW_COUNT {
            let tx = ready_tx.clone();
            thread::spawn(move || {
                let _hwnd = unsafe {
                    CreateWindowExW(
                        WINDOW_EX_STYLE(0),
                        w!("STATIC"),
                        w!(""),
                        WINDOW_STYLE(0),
                        0,
                        0,
                        0,
                        0,
                        None,
                        None,
                        None,
                        None,
                    )
                }
                .expect("create hidden unpumped top-level window");
                let _ = tx.send(());
                thread::sleep(Duration::from_secs(120));
            });
        }
        for _ in 0..WINDOW_COUNT {
            ready_rx
                .recv_timeout(Duration::from_secs(30))
                .expect("hidden window thread ready");
        }
        println!("ready={WINDOW_COUNT}");
        let _ = std::io::stdout().flush();
        thread::sleep(Duration::from_secs(120));
    }

    struct KillChildOnDrop(std::process::Child);

    impl Drop for KillChildOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// #3895: hidden top-level windows whose threads do not pump messages must
    /// not cause the UIA health probe to time out.
    #[test]
    #[ignore = "spawns unpumped hidden top-level windows in a child process; ci-rust-windows.yml selects it"]
    fn probe_ignores_hung_hidden_top_level_windows() {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};

        let host_test = module_path!()
            .split_once("::")
            .map(|(_, path)| format!("{path}::hung_hidden_windows_host"))
            .expect("crate-qualified module path");
        let mut child = Command::new(std::env::current_exe().expect("test binary"))
            .args([host_test.as_str(), "--exact", "--ignored", "--nocapture"])
            .env(HUNG_HIDDEN_HOST_ENV, "1")
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn hung hidden window host");
        let stdout = child.stdout.take().expect("host stdout");
        let _host = KillChildOnDrop(child);

        let (ready_tx, ready_rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if line.trim() == "ready=3" {
                    let _ = ready_tx.send(());
                    return;
                }
            }
        });
        ready_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("hung hidden window host ready");

        let mut result = probe_desktop_availability();
        for _ in 0..100 {
            match &result {
                Err(e) if e.contains("UI Automation is busy") => {
                    thread::sleep(Duration::from_millis(100));
                    result = probe_desktop_availability();
                }
                _ => break,
            }
        }
        if let Err(e) = result {
            let non_interactive = crate::diagnostics::current_session_id() == Some(0)
                || crate::diagnostics::is_non_interactive_error(&e);
            assert!(
                non_interactive,
                "UIA health probe failed while unpumped hidden windows were present: {e}"
            );
        }
    }

    #[test]
    fn a_stuck_process_gate_admits_other_processes_and_is_dropped_once_free() {
        let (stuck, other, pruner) = (u32::MAX - 1, u32::MAX - 2, u32::MAX - 3);
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel();
        let gate = process_single_flight(stuck);
        let result = run_uia_single_flight(
            &gate,
            "test stuck",
            Duration::from_millis(20),
            "test",
            move |_| {
                let _ = release_rx.recv();
                done_tx.send(()).unwrap();
            },
        );
        assert!(matches!(result, Err(UiaDeadlineError::Timeout)));

        let admitted = run_uia_single_flight(
            &process_single_flight(other),
            "test other",
            Duration::from_secs(1),
            "test",
            |_| 7,
        );
        assert!(matches!(admitted, Ok(7)));

        let weak = Arc::downgrade(&gate);
        drop(gate);
        drop(process_single_flight(pruner));
        let held = process_single_flight(stuck);
        assert!(Arc::ptr_eq(&held, &weak.upgrade().unwrap()));
        let retry =
            run_uia_single_flight(&held, "test retry", Duration::from_secs(1), "test", |_| ());
        assert!(matches!(retry, Err(UiaDeadlineError::Busy)));
        drop(held);

        release_tx.send(()).unwrap();
        done_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            drop(process_single_flight(pruner));
            if weak.upgrade().is_none() || Instant::now() >= deadline {
                break;
            }
            thread::yield_now();
        }
        assert!(weak.upgrade().is_none());
    }

    mod qt {
        use super::*;
        use QtLiveClickTarget::*;

        const ROOT: HWND = HWND(0x100 as *mut _);
        const CHILD: HWND = HWND(0x200 as *mut _);
        const BUTTON: RECT = rect(40, 50, 80, 74);
        const VIEW: RECT = rect(-400, -100, 400, 200);

        const fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
            RECT {
                left,
                top,
                right,
                bottom,
            }
        }

        fn chain() -> [QtCachedLevel; 3] {
            let mut levels = [
                UIA_WindowControlTypeId,
                UIA_GroupControlTypeId,
                UIA_ButtonControlTypeId,
            ]
            .map(|role| QtCachedLevel {
                node: QtCachedNode {
                    runtime_id: Some(vec![42, role.0]),
                    rect: Some(VIEW),
                    offscreen: Some(false),
                    role: Some(role),
                    native: Some(HWND::default()),
                    enabled: Some(true),
                    invoke: Some(true),
                    toggle: Some(false),
                    selection: Some(false),
                    expand: Some(false),
                },
                children: vec![],
            });
            let [root, widget, button] = &mut levels;
            root.node.native = Some(ROOT);
            button.node.rect = Some(BUTTON);
            root.children.push(widget.node.clone());
            widget.children.push(button.node.clone());
            levels
        }

        fn probe_for(levels: &[QtCachedLevel], j: i64, dpi: u32) -> Option<QtScaleProbe> {
            let button = levels.last()?.node.rect?;
            let btn_id = levels.last()?.node.runtime_id.clone()?;
            let mid = control_center(button)?;
            let parent = levels.len().checked_sub(2).map(|i| &levels[i])?;
            let parent_rect = parent.node.rect?;
            let parent_id = parent.node.runtime_id.clone()?;
            let j_px = i32::try_from(j).ok()?;
            let (left_edge, edge_point) = if button
                .left
                .checked_sub(j_px)
                .is_some_and(|x| point_in_rect_half_open((x, mid.1), parent_rect))
            {
                (true, (button.left, mid.1))
            } else {
                button
                    .top
                    .checked_sub(j_px)
                    .filter(|&y| point_in_rect_half_open((mid.0, y), parent_rect))?;
                (false, (mid.0, button.top))
            };
            Some(QtScaleProbe {
                j,
                dpi,
                left_edge,
                edge_point,
                edge_hit_runtime_id: btn_id,
                hit_runtime_id: parent_id,
            })
        }

        fn evaluate(levels: &[QtCachedLevel], point: Option<(i32, i32)>) -> QtLiveClickTarget {
            let probe = probe_for(levels, 1, 96);
            evaluate_with_probe(levels, point, probe.as_ref())
        }

        fn evaluate_with_probe(
            levels: &[QtCachedLevel],
            point: Option<(i32, i32)>,
            probe: Option<&QtScaleProbe>,
        ) -> QtLiveClickTarget {
            evaluate_qt_cached_chain(
                ROOT,
                point,
                probe,
                levels,
                |_| true,
                |h| h == ROOT || h == CHILD,
            )
        }

        #[track_caller]
        fn semantic(change: impl FnOnce(&mut [QtCachedLevel; 3])) {
            let mut levels = chain();
            change(&mut levels);
            assert_eq!(evaluate(&levels, None), OffscreenOrClipped);
            assert_eq!(evaluate(&levels, Some((60, 62))), OffscreenOrClipped);
        }

        #[test]
        fn invokable_qwidget_allows_a_plain_qtoolbutton_on_a_wide_toolbar() {
            // #11784: QWidget exposes Invoke through QAccessibleActionInterface.
            let mut levels = chain();
            levels[1].node.native = Some(CHILD);
            levels[1].children.extend((0..300).map(|x| QtCachedNode {
                runtime_id: Some(vec![42, x]),
                rect: Some(rect(x, 80, x + 1, 100)),
                role: Some(UIA_ButtonControlTypeId),
                ..Default::default()
            }));
            for role in [
                UIA_GroupControlTypeId,
                UIA_PaneControlTypeId,
                UIA_ToolBarControlTypeId,
            ] {
                levels[1].node.role = Some(role);
                assert_eq!(evaluate(&levels, None), Onscreen((60, 62)));
                assert_eq!(evaluate(&levels, Some((59, 55))), Onscreen((59, 55)));
            }
        }

        #[test]
        fn earlier_and_later_siblings_and_button_children_can_cover_the_point() {
            for (level, at) in [(0, 0), (0, 1), (1, 0), (1, 1), (2, 0)] {
                for (rect, offscreen, expected) in [
                    (Some(BUTTON), Some(false), OffscreenOrClipped),
                    (Some(BUTTON), None, OffscreenOrClipped),
                    (Some(BUTTON), Some(true), Onscreen((60, 62))),
                    (None, Some(true), OffscreenOrClipped),
                ] {
                    let mut levels = chain();
                    let cover = QtCachedNode {
                        runtime_id: Some(vec![42, 99]),
                        rect,
                        offscreen,
                        role: Some(UIA_ButtonControlTypeId),
                        ..Default::default()
                    };
                    levels[level].children.insert(at, cover);
                    assert_eq!(
                        evaluate(&levels, None),
                        expected,
                        "level {level}, index {at}, {offscreen:?}"
                    );
                }
            }
        }

        #[test]
        fn coverage_uses_the_requested_pixel_or_the_button_center() {
            let mut levels = chain();
            let wide = rect(40, 50, 120, 98);
            levels[1].children[0].rect = Some(wide);
            levels[2].node.rect = Some(wide);
            levels[1].children.push(QtCachedNode {
                runtime_id: Some(vec![42, 99]),
                rect: Some(rect(40, 50, 65, 98)),
                offscreen: Some(false),
                role: Some(UIA_ButtonControlTypeId),
                ..Default::default()
            });
            assert_eq!(evaluate(&levels, None), Onscreen((80, 74)));
            assert_eq!(evaluate(&levels, Some((60, 74))), OffscreenOrClipped);
        }

        #[test]
        fn checkbox_radio_and_unknown_role_siblings_keep_semantic_delivery() {
            let far = Some(rect(10, 10, 20, 20));
            for level in [0, 1, 2] {
                for role in [
                    Some(UIA_CheckBoxControlTypeId),
                    Some(UIA_RadioButtonControlTypeId),
                    None,
                ] {
                    for (offscreen, expected) in [
                        (Some(false), OffscreenOrClipped),
                        (None, OffscreenOrClipped),
                        (Some(true), Onscreen((60, 62))),
                    ] {
                        let mut levels = chain();
                        levels[level].children.push(QtCachedNode {
                            runtime_id: Some(vec![42, 99]),
                            rect: far,
                            offscreen,
                            role,
                            ..Default::default()
                        });
                        assert_eq!(evaluate(&levels, None), expected);
                        assert_eq!(
                            evaluate(&levels, Some((60, 62))),
                            expected,
                            "level {level}, role {role:?}, offscreen {offscreen:?}"
                        );
                    }
                }
            }
        }

        #[test]
        fn half_open_bounds_select_adjacent_buttons_at_shared_edges() {
            let left = rect(110, 110, 150, 135);
            let right = rect(150, 110, 200, 135);
            let below = rect(110, 135, 150, 165);
            assert!(point_in_rect_half_open((149, 122), left));
            assert!(!point_in_rect_half_open((150, 122), left));
            assert!(point_in_rect_half_open((150, 122), right));
            assert!(point_in_rect_half_open((130, 134), left));
            assert!(!point_in_rect_half_open((130, 135), left));
            assert!(point_in_rect_half_open((130, 135), below));
        }

        #[test]
        fn clipped_or_interactive_ancestors_keep_semantic_delivery() {
            for bottom in [VIEW.top, 60] {
                semantic(|l| l[1].node.rect = Some(RECT { bottom, ..VIEW }));
            }
            semantic(|l| l[1].node.rect = None);
            for role in [
                UIA_DocumentControlTypeId,
                UIA_TableControlTypeId,
                UIA_DataGridControlTypeId,
                UIA_ListControlTypeId,
                UIA_TreeControlTypeId,
                UIA_CheckBoxControlTypeId,
                UIA_MenuItemControlTypeId,
                UIA_ButtonControlTypeId,
            ] {
                semantic(|l| l[1].node.role = Some(role));
            }
            // Includes checkable QGroupBox and a QToolButton that became a toggle.
            for i in 0..3 {
                semantic(|l| l[i].node.role = None);
                for value in [Some(true), None] {
                    semantic(|l| l[i].node.toggle = value);
                    semantic(|l| l[i].node.selection = value);
                    semantic(|l| l[i].node.expand = value);
                }
            }
        }

        #[test]
        fn every_parent_must_still_contain_the_same_child_and_pixel() {
            assert_eq!(evaluate(&[], None), OffscreenOrClipped);
            semantic(|l| l[0].node.native = Some(CHILD));
            for i in 0..3 {
                semantic(|l| l[i].node.native = Some(HWND(0x300 as *mut _)));
                semantic(|l| l[i].node.native = None);
            }
            for i in 0..2 {
                semantic(|l| l[i].children.clear());
                semantic(|l| l[i].children[0].runtime_id = Some(vec![42, 99]));
                semantic(|l| l[i].children[0].rect = Some(rect(40, 50, 50, 70)));
                for id in [None, Some(vec![])] {
                    semantic(|l| l[i + 1].node.runtime_id = id.clone());
                    semantic(|l| l[i].children[0].runtime_id = id.clone());
                    semantic(|l| {
                        l[i].children.push(QtCachedNode {
                            runtime_id: id,
                            rect: Some(RECT::default()),
                            role: Some(UIA_ButtonControlTypeId),
                            ..Default::default()
                        })
                    });
                }
            }
        }

        #[test]
        fn root_only_button_keeps_semantic_delivery_without_probe_parent() {
            let [_, _, mut button] = chain();
            button.node.native = Some(ROOT);
            let levels = [button];
            assert_eq!(evaluate(&levels, None), OffscreenOrClipped);
        }

        #[test]
        fn last_button_read_controls_activation_and_refusal() {
            semantic(|l| l[2].node.role = Some(UIA_CheckBoxControlTypeId));
            semantic(|l| l[2].node.enabled = None);
            for value in [Some(false), None] {
                semantic(|l| l[2].node.invoke = value);
            }
            for value in [Some(true), None] {
                semantic(|l| l[2].node.offscreen = value);
            }
            let mut levels = chain();
            let probe = probe_for(&levels, 1, 96);
            for point in [None, Some((60, 62))] {
                assert_eq!(
                    evaluate_qt_cached_chain(
                        ROOT,
                        point,
                        probe.as_ref(),
                        &levels,
                        |_| false,
                        |_| true,
                    ),
                    OffscreenOrClipped
                );
            }
            for rect in [Some(BUTTON), None, Some(RECT::default())] {
                levels[2].node.rect = rect;
                levels[2].node.enabled = Some(false);
                assert_eq!(evaluate(&levels, None), Disabled);
                assert_eq!(evaluate(&levels, Some((60, 62))), Disabled);
                if rect != Some(BUTTON) {
                    levels[2].node.enabled = Some(true);
                    assert_eq!(evaluate(&levels, None), Unreadable);
                    assert_eq!(evaluate(&levels, Some((60, 62))), Unreadable);
                }
            }
        }

        #[test]
        fn coordinates_must_remain_inside_the_last_half_open_button_rect() {
            let mut levels = chain();
            assert_eq!(evaluate(&levels, Some((60, 62))), Onscreen((60, 62)));
            assert_eq!(evaluate(&levels, Some((79, 73))), OffscreenOrClipped);
            for point in [(39, 62), (60, 49), (80, 62), (60, 74)] {
                assert_eq!(evaluate(&levels, Some(point)), Unreadable);
            }
            levels[2].node.rect = Some(rect(61, 50, 101, 74));
            assert_eq!(evaluate(&levels, Some((60, 62))), Unreadable);
            assert_eq!(evaluate(&levels, None), OffscreenOrClipped);
        }

        #[test]
        fn token_midpoint_rounds_down_without_overflow() {
            assert_eq!(
                control_center(rect(-358, -20, -357, -19)),
                Some((-358, -20))
            );
            assert_eq!(
                control_center(rect(i32::MIN, -1, i32::MAX, 0)),
                Some((-1, -1))
            );
            for (rect, center) in [
                (rect(-383, -35, -332, -4), (-358, -20)),
                (rect(i32::MIN, -10, i32::MAX, 10), (-1, 0)),
            ] {
                let mut levels = chain();
                levels[1].children[0].rect = Some(rect);
                levels[2].node.rect = Some(rect);
                assert_eq!(evaluate(&levels, None), Onscreen(center));
            }
        }

        #[test]
        fn scale_probe_and_padding_guard_independent_qt_scaling() {
            let mut levels = chain();
            let view = rect(0, 0, 500, 400);
            let button = rect(224, 224, 304, 272);
            levels[0].node.rect = Some(view);
            levels[0].children[0].rect = Some(view);
            levels[1].node.rect = Some(view);
            levels[1].children[0].rect = Some(button);
            levels[2].node.rect = Some(button);

            // j=1 (96 DPI -> S=4, pad=5, h_margin=19, v_trail=8) guards both
            // QT_SCALE_FACTOR=2 and MenuButtonPopup dropdown edges.
            let p1 = probe_for(&levels, 1, 96).unwrap();
            assert_eq!(
                evaluate_with_probe(&levels, None, Some(&p1)),
                Onscreen((264, 248))
            );
            for edge in [(242, 248), (285, 248), (302, 248), (264, 264), (264, 270)] {
                assert_eq!(
                    evaluate_with_probe(&levels, Some(edge), Some(&p1)),
                    OffscreenOrClipped,
                    "edge {edge:?}"
                );
            }
            for safe in [(243, 248), (284, 248), (264, 263)] {
                assert_eq!(
                    evaluate_with_probe(&levels, Some(safe), Some(&p1)),
                    Onscreen(safe),
                    "safe {safe:?}"
                );
            }

            // Probe hitting button at outside point, missing button at edge_point
            // (e.g. textInterface ancestor or covering sibling), unknown window,
            // invalid j/dpi, or stale edge keeps semantic delivery.
            assert_eq!(evaluate_with_probe(&levels, None, None), OffscreenOrClipped);
            for bad in [
                QtScaleProbe {
                    hit_runtime_id: levels[2].node.runtime_id.clone().unwrap(),
                    ..p1.clone()
                },
                QtScaleProbe {
                    edge_hit_runtime_id: levels[1].node.runtime_id.clone().unwrap(),
                    ..p1.clone()
                },
                QtScaleProbe {
                    hit_runtime_id: vec![99, 99],
                    ..p1.clone()
                },
                QtScaleProbe {
                    edge_point: (225, 248),
                    ..p1.clone()
                },
                QtScaleProbe { j: 0, ..p1.clone() },
                QtScaleProbe {
                    dpi: 72,
                    ..p1.clone()
                },
            ] {
                assert_eq!(
                    evaluate_with_probe(&levels, None, Some(&bad)),
                    OffscreenOrClipped
                );
            }

            // Top-edge probe on immediate parent is accepted; outer container
            // (e.g. from a partly clipped button) is rejected.
            let outer_probe = QtScaleProbe {
                j: 1,
                dpi: 96,
                left_edge: true,
                edge_point: (224, 248),
                edge_hit_runtime_id: levels[2].node.runtime_id.clone().unwrap(),
                hit_runtime_id: levels[0].node.runtime_id.clone().unwrap(),
            };
            assert_eq!(
                evaluate_with_probe(&levels, None, Some(&outer_probe)),
                OffscreenOrClipped
            );
            let top_probe = QtScaleProbe {
                j: 1,
                dpi: 96,
                left_edge: false,
                edge_point: (264, 224),
                edge_hit_runtime_id: levels[2].node.runtime_id.clone().unwrap(),
                hit_runtime_id: levels[1].node.runtime_id.clone().unwrap(),
            };
            assert_eq!(
                evaluate_with_probe(&levels, None, Some(&top_probe)),
                Onscreen((264, 248))
            );
            // Probe point clipped by an intermediate ancestor is rejected even
            // if hit_runtime_id matches the immediate parent.
            let mut clipped = chain();
            clipped[0].node.rect = Some(view);
            clipped[0].children[0].rect = Some(rect(224, 200, 500, 400));
            clipped[1].node.rect = Some(rect(224, 200, 500, 400));
            clipped[1].children[0].rect = Some(button);
            clipped[2].node.rect = Some(button);
            assert_eq!(
                evaluate_with_probe(&clipped, None, Some(&p1)),
                OffscreenOrClipped
            );
            let mut with_left_sib = chain();
            with_left_sib[0].node.rect = Some(view);
            with_left_sib[0].children[0].rect = Some(view);
            with_left_sib[1].node.rect = Some(view);
            with_left_sib[1].children[0].rect = Some(button);
            with_left_sib[2].node.rect = Some(button);
            with_left_sib[1].children.push(QtCachedNode {
                runtime_id: Some(vec![42, 77]),
                rect: Some(rect(144, 224, 224, 272)),
                offscreen: Some(false),
                role: Some(UIA_ButtonControlTypeId),
                ..Default::default()
            });
            let sib_probe = QtScaleProbe {
                hit_runtime_id: vec![42, 77],
                ..p1.clone()
            };
            assert_eq!(
                evaluate_with_probe(&with_left_sib, None, Some(&sib_probe)),
                Onscreen((264, 248))
            );
            // Sibling overlapping the probed edge is rejected.
            with_left_sib[1].children[1].rect = Some(rect(144, 224, 225, 272));
            assert_eq!(
                evaluate_with_probe(&with_left_sib, None, Some(&sib_probe)),
                OffscreenOrClipped
            );

            // Odd-origin overlapping sibling B at 266 rejects A's midpoint (265,248)
            // even at j=1 (96 DPI + QT_SCALE_FACTOR=2).
            let mut overlap = chain();
            let a = rect(224, 224, 306, 272);
            overlap[0].node.rect = Some(view);
            overlap[0].children[0].rect = Some(view);
            overlap[1].node.rect = Some(view);
            overlap[1].children[0].rect = Some(a);
            overlap[2].node.rect = Some(a);
            overlap[1].children.push(QtCachedNode {
                runtime_id: Some(vec![42, 99]),
                rect: Some(rect(266, 224, 306, 272)),
                offscreen: Some(false),
                role: Some(UIA_ButtonControlTypeId),
                ..Default::default()
            });
            let p_overlap = probe_for(&overlap, 1, 96).unwrap();
            assert_eq!(
                evaluate_with_probe(&overlap, None, Some(&p_overlap)),
                OffscreenOrClipped
            );
            assert_eq!(
                evaluate_with_probe(&overlap, Some((265, 248)), Some(&p_overlap)),
                OffscreenOrClipped
            );
            // Adjacent non-overlapping toolbar sibling still allows A's center.
            overlap[1].children[1].rect = Some(rect(306, 224, 386, 272));
            assert_eq!(
                evaluate_with_probe(&overlap, None, Some(&p_overlap)),
                Onscreen((265, 248))
            );

            // Narrow split-button candidates (20x24 MenuButtonPopup) and 1-2 px
            // buttons keep semantic delivery on both routes.
            for (thin, pt, j, dpi) in [
                (rect(40, 50, 60, 74), (50, 62), 1, 96),
                (rect(224, 224, 264, 272), (244, 248), 2, 192),
                (rect(304, 224, 306, 272), (304, 248), 2, 192),
                (rect(224, 224, 228, 272), (226, 248), 1, 96),
                (rect(224, 272, 304, 274), (264, 272), 2, 192),
                (rect(224, 224, 304, 228), (264, 226), 1, 96),
                (rect(40, 50, 41, 70), (40, 60), 1, 96),
                (rect(40, 50, 60, 51), (50, 50), 1, 96),
            ] {
                levels[1].children[0].rect = Some(thin);
                levels[2].node.rect = Some(thin);
                let pt_probe = probe_for(&levels, j, dpi);
                assert_eq!(
                    evaluate_with_probe(&levels, None, pt_probe.as_ref()),
                    OffscreenOrClipped
                );
                assert_eq!(
                    evaluate_with_probe(&levels, Some(pt), pt_probe.as_ref()),
                    OffscreenOrClipped
                );
            }
        }
    }
}
