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
use windows::Win32::System::Variant::VT_BSTR;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern,
    IUIAutomationTogglePattern, TreeScope_Element, TreeScope_Subtree, UIA_AcceleratorKeyPropertyId,
    UIA_ButtonControlTypeId, UIA_CheckBoxControlTypeId, UIA_ControlTypePropertyId,
    UIA_DocumentControlTypeId, UIA_ExpandCollapsePatternId, UIA_HyperlinkControlTypeId,
    UIA_InvokePatternId, UIA_IsOffscreenPropertyId, UIA_ListItemControlTypeId,
    UIA_MenuItemControlTypeId, UIA_RadioButtonControlTypeId, UIA_SelectionItemPatternId,
    UIA_SplitButtonControlTypeId, UIA_TabItemControlTypeId, UIA_TogglePatternId,
    UIA_TreeItemControlTypeId, UIA_CONTROLTYPE_ID, UIA_PATTERN_ID, UIA_PROPERTY_ID,
};
use windows::Win32::UI::WindowsAndMessaging::IsChild;

use super::{root_belongs_to_window, snapshot::RetainedElement};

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

/// Hit-test screen point `(sx, sy)` against the UIA subtree rooted at
/// `hwnd` and fire `Invoke` on the deepest descendant whose bounding
/// rect contains the point AND which supports `InvokePattern`. Returns
/// `true` iff such an element was found and `Invoke()` succeeded.
///
/// Why a windowed walk and not desktop-wide `ElementFromPoint`:
///
/// 1. Z-order — if the desktop's topmost element at `(sx, sy)` is some
///    other window (a terminal, a chrome window covering the target),
///    `ElementFromPoint` returns *that* element, not anything inside
///    `hwnd`. The (x, y) caller already knows the intended HWND; we
///    should trust it.
///
/// 2. UWP / packaged-app hosting — `ApplicationFrameHost.exe` is the
///    outer host process; the actual UWP content lives in a separate
///    process (e.g. `CalculatorApp.exe`). `ElementFromPoint` has been
///    observed returning the frame's outer Pane (no `InvokePattern`)
///    instead of descending into the cross-process child. Rooting the
///    search at the frame's UIA element and walking with
///    `TreeScope_Subtree` does cross that boundary.
///
/// 3. Vision-mode contract — the agent screenshotted a specific window
///    and is addressing pixels of that window. We respect that
///    intent: the click goes to that window's tree, period.
///
/// Used by the click tool's `(x, y)` path as the **no-focus-steal**
/// route for UWP / WebView2 / packaged-app targets, where
/// `PostMessage(WM_LBUTTONDOWN)` silently no-ops because UWP routes
/// input through `Windows.UI.Input` rather than the HWND message
/// queue. Callers fall back to PostMessage only after a completed miss
/// (e.g. plain Win32 native controls with no UIA InvokePattern at
/// the hit point, or apps with no useful UIA tree at all).
///
/// Implementation: `ElementFromHandle(hwnd)` resolves the root,
/// `FindAll(TreeScope_Subtree, TrueCondition)` enumerates the
/// subtree (including the root, so single-element windows are still
/// hit-testable), and we pick the smallest-area element whose
/// `CurrentBoundingRectangle` contains the point AND which exposes
/// `InvokePattern`. Smallest-area approximates "deepest" without
/// having to track tree depth explicitly.
/// Returns `true` when the element's control type has a *coord-independent*
/// primary action — i.e. a UIA `Invoke()` on it does something semantically
/// equivalent to "click the element" regardless of where inside its bounding
/// rectangle the click was requested.
///
/// Used by the `x, y` click path to decide whether to take the UIA Invoke
/// route or fall through to PostMessage with the literal coords. The split
/// matters for canvases, panes, and custom-drawn surfaces where Invoke would
/// fire `mousedown` at the element centre — losing the caller's pixel
/// precision (see #1621).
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

fn is_coord_independent_action(elem: &IUIAutomationElement) -> windows::core::Result<bool> {
    Ok(is_coord_independent_role(unsafe {
        elem.CurrentControlType()
    }?))
}

fn point_pattern_available<T>(
    result: windows::core::Result<T>,
) -> Result<bool, PointInvokeOutcome> {
    match result {
        Ok(_) => Ok(true),
        // GetCurrentPattern returns a null interface for an unsupported pattern;
        // windows-rs 0.58 represents that successful null result as Error::empty().
        Err(error)
            if error.code().is_ok()
                || error.code() == windows::Win32::Foundation::E_NOINTERFACE
                || error.code().0 as u32
                    == windows::Win32::UI::Accessibility::UIA_E_NOTSUPPORTED =>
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
    // Keep this first so COM interfaces drop before CoUninitialize.
    let _com = ComInit::new();
    if hwnd == 0 {
        return Unavailable;
    }
    let uia = match get_uia() {
        Some(u) => u,
        None => return Unavailable,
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
        let n = match arr.Length() {
            Ok(n) => n,
            Err(_) => return Unavailable,
        };
        let mut best: Option<(IUIAutomationElement, i64)> = None;
        for i in 0..n {
            let elem = match arr.GetElement(i) {
                Ok(e) => e,
                Err(_) => return Unavailable,
            };
            let rect = match elem.CurrentBoundingRectangle() {
                Ok(r) => r,
                Err(_) => return Unavailable,
            };
            if sx < rect.left || sx > rect.right || sy < rect.top || sy > rect.bottom {
                continue;
            }
            // Accept elements that support EITHER InvokePattern OR
            // ExpandCollapsePattern. Qt menu-bar items advertise both —
            // Invoke does nothing on them, only Expand opens the submenu.
            // (See FreeCAD finding 2026-05-21: clicking File menu via Invoke
            // returned ✅ but the menu never opened.)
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
            // For coordinate-addressed clicks, only accept elements whose
            // control type has a *coord-independent* primary action. UIA
            // `Invoke()` fires the element's default action at its centre,
            // ignoring the requested (sx, sy). For container surfaces
            // (Pane, Image, Custom, Document, Group, etc.) that means the
            // caller's pixel precision is silently lost — see #1621, where
            // `click(canvas, x=110, y=677)` reported success but actually
            // fired the canvas's `mousedown` at its centre (152, 77).
            // Buttons / MenuItems / Hyperlinks / TabItems / ListItems /
            // CheckBoxes / RadioButtons / SplitButtons / TreeItems all
            // have a single primary action whose location is the element
            // itself — Invoke is the right path for those. Everything
            // else falls through to PostMessage with the literal coords.
            match is_coord_independent_action(&elem) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => return Unavailable,
            }
            let w = (rect.right - rect.left).max(0) as i64;
            let h = (rect.bottom - rect.top).max(0) as i64;
            let area = w.saturating_mul(h);
            match &best {
                None => best = Some((elem, area)),
                Some((_, prev)) if area < *prev => best = Some((elem, area)),
                _ => {}
            }
        }
        let (winner, _) = match best {
            Some(b) => b,
            None => {
                tracing::debug!(
                    target: "click",
                    "no Invoke/ExpandCollapse descendant of 0x{hwnd:x} contains screen ({sx},{sy}) (scanned {n} elems)"
                );
                return Miss;
            }
        };
        if cancelled.load(Ordering::Acquire) {
            tracing::debug!(target: "click", "UIA hit-test invoke cancelled before activation");
            return Timeout;
        }
        // Pattern preference for menu items: when both Invoke AND
        // ExpandCollapse are advertised, the element is almost always a
        // top-level MenuItem whose intended click behaviour is "open the
        // submenu" — Invoke would be a no-op. Prefer ExpandCollapse.Expand
        // in that case. Pure-Invoke leaves (buttons, links, etc.) go
        // through Invoke as before.
        let winner_has_expand = match point_pattern_available(
            winner
                .GetCurrentPattern(windows::Win32::UI::Accessibility::UIA_ExpandCollapsePatternId),
        ) {
            Ok(available) => available,
            Err(outcome) => return outcome,
        };
        let qt = !winner_has_expand && crate::input::delivery::is_qt_native_window(hwnd as u64);
        let enabled = || {
            !cancelled.load(Ordering::Acquire)
                && winner.CurrentIsEnabled().is_ok_and(|e| e.as_bool())
        };
        let clear = qt
            && enabled()
            && qt_native_target_clear(&uia, hwnd as u64, &winner, (sx, sy), cancelled)
            && enabled();
        let recheck = (clear && !cancelled.load(Ordering::Acquire))
            .then(|| winner.CurrentBoundingRectangle());
        if cancelled.load(Ordering::Acquire) {
            return Timeout;
        }
        if let Some(bounds) = recheck {
            if !bounds.is_ok_and(|r| point_in_rect_half_open((sx, sy), r))
                || !crate::input::point_in_window_bounds(hwnd as u64, sx, sy)
                || !crate::input::point_on_virtual_desktop(sx, sy)
            {
                return Unavailable;
            }
            tracing::debug!(target: "click", "skipping Qt Invoke at ({sx},{sy})");
            return Miss;
        }
        // UWP foreground-steal bypass: gate the entire activation block on
        // `is_xaml_host_hwnd(hwnd)`. For non-XAML hosts the closure is a
        // straight passthrough.
        crate::uia::fg_bypass::run_with_uwp_bypass(hwnd, || {
            if cancelled.load(Ordering::Acquire) {
                return Timeout;
            }
            if winner_has_expand {
                // A failed activation may already have taken effect. Do not replay it.
                if let Ok(pat) = winner.GetCurrentPattern(UIA_ExpandCollapsePatternId) {
                    if let Ok(ec) = pat
                        .cast::<windows::Win32::UI::Accessibility::IUIAutomationExpandCollapsePattern>()
                    {
                        if cancelled.load(Ordering::Acquire) {
                            return Timeout;
                        }
                        return if ec.Expand().is_ok() { Invoked } else { Unavailable };
                    }
                }
                return Unavailable;
            }
            let pattern = match winner.GetCurrentPattern(UIA_InvokePatternId) {
                Ok(p) => p,
                Err(_) => return Unavailable,
            };
            let inv: IUIAutomationInvokePattern = match pattern.cast() {
                Ok(i) => i,
                Err(_) => return Unavailable,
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

const QT_NON_PLAIN_PATTERNS: [UIA_PATTERN_ID; 3] = [
    UIA_TogglePatternId,
    UIA_SelectionItemPatternId,
    UIA_ExpandCollapsePatternId,
];

fn plain_button(role: Option<UIA_CONTROLTYPE_ID>, absent: impl Fn(UIA_PATTERN_ID) -> bool) -> bool {
    role == Some(UIA_ButtonControlTypeId) && QT_NON_PLAIN_PATTERNS.into_iter().all(absent)
}

unsafe fn live_plain_button(element: &IUIAutomationElement, cancelled: &AtomicBool) -> bool {
    let alive = || !cancelled.load(Ordering::Acquire);
    let pat =
        |id, want| alive() && point_pattern_available(element.GetCurrentPattern(id)) == Ok(want);
    let role = alive().then(|| element.CurrentControlType().ok()).flatten();
    plain_button(role, |id| pat(id, false)) && pat(UIA_InvokePatternId, true)
}

unsafe fn qt_native_target_clear(
    uia: &IUIAutomation,
    hwnd: u64,
    element: &IUIAutomationElement,
    point: (i32, i32),
    cancelled: &AtomicBool,
) -> bool {
    let alive = || !cancelled.load(Ordering::Acquire);
    let onscreen = || alive() && read_current_offscreen(element) == Some(false);
    alive()
        && crate::input::point_in_window_bounds(hwnd, point.0, point.1)
        && crate::input::point_on_virtual_desktop(point.0, point.1)
        && onscreen()
        && qt_native_ancestry(uia, hwnd, element, point, cancelled).is_some()
        && onscreen()
        && live_plain_button(element, cancelled)
}

fn point_in_rect_half_open((x, y): (i32, i32), rect: RECT) -> bool {
    (rect.left..rect.right).contains(&x) && (rect.top..rect.bottom).contains(&y)
}

unsafe fn read_current_offscreen(element: &IUIAutomationElement) -> Option<bool> {
    let value = element.GetCurrentPropertyValueEx(UIA_IsOffscreenPropertyId, true);
    super::variant_bool(&value.ok()?)
}

fn qt_children_clear<T>(
    node: &T,
    came_from: Option<&T>,
    depth: u8,
    cancelled: &impl Fn() -> bool,
    step: &impl Fn(&T, bool) -> windows::core::Result<T>,
    check: &impl Fn(&T, Option<&T>) -> Option<()>,
) -> Option<()> {
    let mut child = (!cancelled()).then(|| step(node, true))?;
    loop {
        let c = match child {
            _ if cancelled() => return None,
            Ok(c) => c,
            Err(e) => return e.code().is_ok().then_some(()),
        };
        check(&c, came_from)?;
        if came_from.is_none() {
            qt_children_clear(&c, None, depth.checked_sub(1)?, cancelled, step, check)?;
        }
        child = (!cancelled()).then(|| step(&c, false))?;
    }
}

fn qt_overlap_clear(is_self: Option<bool>, offscreen: impl FnOnce() -> Option<bool>) -> Option<()> {
    (is_self? || offscreen() == Some(true)).then_some(())
}

/// Qt containers expose `Invoke` via `QAccessibleActionInterface`; block only interactive roles/patterns.
fn qt_ancestor_allows_posting(
    role: UIA_CONTROLTYPE_ID,
    pattern_absent: impl Fn(UIA_PATTERN_ID) -> bool,
) -> bool {
    role != UIA_DocumentControlTypeId
        && !is_coord_independent_role(role)
        && QT_NON_PLAIN_PATTERNS.into_iter().all(pattern_absent)
}

unsafe fn qt_native_ancestry(
    uia: &IUIAutomation,
    hwnd: u64,
    element: &IUIAutomationElement,
    point: (i32, i32),
    cancelled: &AtomicBool,
) -> Option<()> {
    let root = HWND(hwnd as *mut _);
    let stop = || cancelled.load(Ordering::Acquire);
    let walker = (!root.0.is_null() && !stop()).then(|| uia.ControlViewWalker().ok())??;
    let step = |n: &IUIAutomationElement, first: bool| match first {
        true => walker.GetFirstChildElement(n),
        false => walker.GetNextSiblingElement(n),
    };
    let (mut node, mut came_from, mut ancestors) = (element.clone(), None, Vec::new());
    for _ in 0..64 {
        let ok = if came_from.is_none() {
            live_plain_button(&node, cancelled)
        } else {
            let role = (!stop()).then(|| node.CurrentControlType().ok())??;
            qt_ancestor_allows_posting(role, |id| {
                !stop() && point_pattern_available(node.GetCurrentPattern(id)) == Ok(false)
            })
        };
        let native = (ok && !stop()).then(|| node.CurrentNativeWindowHandle().ok())??;
        if !native.0.is_null()
            && !root_belongs_to_window(root, Some(native), |p, c| IsChild(p, c).as_bool())
        {
            return None;
        }
        qt_children_clear(&node, came_from.as_ref(), 64, &stop, &step, &|c, prev| {
            let rect = (!stop()).then(|| c.CurrentBoundingRectangle().ok())??;
            if !point_in_rect_half_open(point, rect) {
                return Some(());
            }
            let same = prev.map_or(Some(false), |p| {
                (!stop()).then(|| uia.CompareElements(c, p).ok().map(|b| b.as_bool()))?
            });
            qt_overlap_clear(same, || (!stop()).then(|| read_current_offscreen(c))?)
        })?;
        if native == root {
            return ancestors_contain_point(
                point,
                &ancestors,
                &stop,
                |a: &IUIAutomationElement| a.CurrentBoundingRectangle().ok(),
            );
        }
        let parent = (!stop()).then(|| walker.GetParentElement(&node).ok())??;
        let rect = (!stop()).then(|| parent.CurrentBoundingRectangle().ok())??;
        if !point_in_rect_half_open(point, rect) {
            return None;
        }
        ancestors.push(parent.clone());
        came_from = Some(node);
        node = parent;
    }
    None
}

fn ancestors_contain_point<T>(
    point: (i32, i32),
    ancestors: &[T],
    stop: &impl Fn() -> bool,
    rect_of: impl Fn(&T) -> Option<RECT>,
) -> Option<()> {
    for ancestor in ancestors {
        let rect = (!stop()).then(|| rect_of(ancestor))??;
        if !point_in_rect_half_open(point, rect) {
            return None;
        }
    }
    (!stop()).then_some(())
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

fn classify_qt_live_target(
    enabled: Option<bool>,
    center: Option<(i32, i32)>,
    rechecked_center: Option<(i32, i32)>,
    clear: bool,
) -> QtLiveClickTarget {
    use QtLiveClickTarget::*;
    match (enabled, center, clear) {
        (Some(false), ..) => Disabled,
        (_, None, _) => Unreadable,
        (Some(true), Some(point), true) if rechecked_center == center => Onscreen(point),
        (Some(true), _, true) => Unreadable,
        _ => OffscreenOrClipped,
    }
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
        move |ret, c| unsafe {
            let alive = || !c.load(Ordering::Acquire);
            let raw = alive().then_some(ret.as_ptr() as *mut _)?;
            let el = IUIAutomationElement::from_raw_borrowed(&raw)?;
            let enabled = ret.element_is_enabled();
            let read_center = || {
                let r = alive().then(|| el.CurrentBoundingRectangle().ok())??;
                control_center(r).filter(|&pt| point_in_rect_half_open(pt, r))
            };
            let center = (enabled != Some(false)).then(read_center).flatten();
            let clear = enabled == Some(true)
                && alive()
                && get_uia()
                    .zip(center)
                    .is_some_and(|(u, pt)| qt_native_target_clear(&u, hwnd, el, pt, c));
            let enabled = if enabled == Some(true) && center.is_some() && alive() {
                ret.element_is_enabled()
            } else {
                enabled
            };
            let recheck = (clear && enabled == Some(true)).then(read_center).flatten();
            alive().then(|| classify_qt_live_target(enabled, center, recheck, clear))
        },
    )
    .map(|read| read.unwrap_or(QtLiveClickTarget::Unreadable))
}

fn center_in_window(hwnd: u64, element: &IUIAutomationElement) -> Option<(i32, i32)> {
    let (x, y) = control_center(unsafe { element.CurrentBoundingRectangle() }.ok()?)?;
    crate::input::point_in_window_bounds(hwnd, x, y).then_some((x, y))
}

fn control_center(rect: windows::Win32::Foundation::RECT) -> Option<(i32, i32)> {
    let mid = |a: i32, b: i32| a.wrapping_add((b.wrapping_sub(a) as u32 / 2) as i32);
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
    use windows::Win32::UI::Accessibility::{
        IUIAutomationValuePattern, UIA_TextPatternId, UIA_ValuePatternId,
    };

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

    #[test]
    fn qt_post_requires_a_live_plain_button() {
        let button = Some(UIA_ButtonControlTypeId);
        assert!(plain_button(button, |_| true));
        for role in [
            Some(UIA_CheckBoxControlTypeId),
            Some(UIA_MenuItemControlTypeId),
            None,
        ] {
            assert!(!plain_button(role, |_| true));
        }
        for pattern in [
            UIA_TogglePatternId,
            UIA_SelectionItemPatternId,
            UIA_ExpandCollapsePatternId,
        ] {
            let clear = plain_button(button, |id| id != pattern);
            assert!(!clear);
            assert_eq!(
                classify_qt_live_target(Some(true), Some((50, 60)), None, clear),
                QtLiveClickTarget::OffscreenOrClipped
            );
        }
    }

    #[test]
    fn collapsed_qt_viewports_clip_the_button() {
        let mut viewport = RECT {
            left: 10,
            top: 10,
            right: 200,
            bottom: 10,
        };
        assert!(!point_in_rect_half_open((50, 10), viewport));
        assert!(!point_in_rect_half_open((50, 60), viewport));
        viewport.bottom = 11;
        assert!(point_in_rect_half_open((50, 10), viewport));
        viewport.right = 10;
        assert!(!point_in_rect_half_open((10, 10), viewport));
        // A viewport that shrinks during traversal must fail post-walk
        // ancestor revalidation on both token and coordinate paths.
        let root = RECT {
            left: 0,
            top: 0,
            right: 400,
            bottom: 300,
        };
        let initial_vp = RECT {
            left: 10,
            top: 10,
            right: 200,
            bottom: 200,
        };
        let shrunk_vp = RECT {
            bottom: 40,
            ..initial_vp
        };
        assert_eq!(
            ancestors_contain_point((50, 60), &[initial_vp, root], &|| false, |&r| Some(r)),
            Some(())
        );
        let clear = ancestors_contain_point((50, 60), &[shrunk_vp, root], &|| false, |&r| Some(r))
            .is_some();
        assert!(!clear);
        assert_eq!(
            classify_qt_live_target(Some(true), Some((50, 60)), None, clear),
            QtLiveClickTarget::OffscreenOrClipped
        );
        assert_eq!(
            ancestors_contain_point((50, 60), &[initial_vp, root], &|| true, |&r| Some(r)),
            None
        );
    }

    #[test]
    fn qt_checks_both_sides_of_the_button_and_its_whole_subtree() {
        use windows::core::Error;
        // A stacked page may be raised on either side of the button in UIA
        // order. The button's child can also contain a covering grandchild.
        let step = |node: &u8, first: bool| match (node, first) {
            (0, true) => Ok(1),
            (2, true) => Ok(4),
            (4, true) => Ok(5),
            (1 | 2, false) => Ok(node + 1),
            _ => Err(Error::empty()),
        };
        let clear = |cover, offscreen, depth| {
            let check = |child: &u8, prev: Option<&u8>| {
                if *child != cover && Some(child) != prev {
                    return Some(());
                }
                qt_overlap_clear(Some(Some(child) == prev), || {
                    assert_ne!(*child, 2, "never check the button against itself");
                    offscreen
                })
            };
            qt_children_clear(&2, None, depth, &|| false, &step, &check)?;
            qt_children_clear(&0, Some(&2), depth, &|| false, &step, &check)
        };
        assert_eq!(clear(2, None, 4), Some(()));
        assert_eq!(clear(2, None, 1), None, "subtree recursion is depth-capped");
        for cover in [1, 3, 4, 5] {
            assert_eq!(clear(cover, Some(false), 4), None, "cover {cover}");
            assert_eq!(clear(cover, None, 4), None, "unknown visibility {cover}");
            assert_eq!(clear(cover, Some(true), 4), Some(()), "offscreen {cover}");
        }
        // Large non-overlapping sibling toolbars (>256 buttons) must not trip
        // an artificial sibling count cap.
        let step_wide = |node: &u16, first: bool| match (*node, first) {
            (0, true) => Ok(1),
            (n, false) if n < 300 => Ok(n + 1),
            _ => Err(Error::empty()),
        };
        let visited = std::cell::Cell::new(0u16);
        assert_eq!(
            qt_children_clear(&0, Some(&150), 64, &|| false, &step_wide, &|_, _| {
                visited.set(visited.get() + 1);
                Some(())
            }),
            Some(())
        );
        assert_eq!(visited.get(), 300);
    }

    #[test]
    fn qt_failed_identity_navigation_or_cancellation_blocks_posting() {
        use windows::core::Error;
        use windows::Win32::Foundation::E_FAIL;
        assert_eq!(qt_overlap_clear(None, || Some(true)), None);
        let clear = |_: &u8, _: Option<&u8>| Some(());
        assert_eq!(
            qt_children_clear(
                &0,
                None,
                4,
                &|| false,
                &|_, _| Err(Error::from_hresult(E_FAIL)),
                &clear
            ),
            None
        );
        assert_eq!(
            qt_children_clear(
                &0,
                Some(&1),
                4,
                &|| false,
                &|_, first| if first {
                    Ok(1)
                } else {
                    Err(Error::from_hresult(E_FAIL))
                },
                &clear
            ),
            None
        );
        assert_eq!(
            qt_children_clear(&0, None, 4, &|| true, &|_, _| Err(Error::empty()), &clear),
            None
        );
    }

    #[test]
    fn qt_posts_only_a_stable_live_center() {
        use QtLiveClickTarget::*;
        let center = Some((50, 60));
        let moved = Some((50, 120));
        let classify = |first, last| classify_qt_live_target(Some(true), first, last, true);
        assert_eq!(classify(center, center), Onscreen((50, 60)));
        assert_eq!(classify(center, moved), Unreadable);
        assert_eq!(classify(center, None), Unreadable);
        assert_eq!(classify(moved, moved), Onscreen((50, 120)));
    }

    #[test]
    fn qt_readable_but_hidden_buttons_keep_semantic_delivery() {
        use QtLiveClickTarget::*;
        let center = Some((50, 60));
        let classify = classify_qt_live_target;
        assert_eq!(classify(Some(false), None, None, false), Disabled);
        assert_eq!(classify(Some(false), center, None, true), Disabled);
        let empty = control_center(RECT::default());
        assert_eq!(classify(Some(true), empty, None, false), Unreadable);
        assert_eq!(classify(None, center, None, false), OffscreenOrClipped);
        assert_eq!(
            classify(Some(true), center, None, false),
            OffscreenOrClipped
        );
    }

    #[test]
    fn qt_scroll_clips_exclude_far_edges_and_point_hits_recheck_the_original_pixel() {
        let rect = RECT {
            left: -20,
            top: 10,
            right: 40,
            bottom: 60,
        };
        assert!(point_in_rect_half_open((-20, 10), rect));
        assert!(!point_in_rect_half_open((40, 30), rect));
        assert!(!point_in_rect_half_open((-10, 60), rect));
        assert!(!point_in_rect_half_open((0, 0), RECT::default()));
        assert!(point_in_rect_half_open((39, 59), rect));
        let moved = RECT {
            left: 41,
            right: 101,
            ..rect
        };
        assert!(!point_in_rect_half_open((39, 59), moved));
    }

    #[test]
    fn negative_one_pixel_center_stays_inside_half_open_bounds() {
        let one_px = RECT {
            left: -358,
            top: -20,
            right: -357,
            bottom: -19,
        };
        let center = control_center(one_px).expect("non-empty rect");
        assert_eq!(center, (-358, -20));
        assert!(point_in_rect_half_open(center, one_px));
        let full = RECT {
            left: i32::MIN,
            top: -1,
            right: i32::MAX,
            bottom: 0,
        };
        let full_center = control_center(full).expect("wide rect");
        assert!(point_in_rect_half_open(full_center, full));
    }

    #[test]
    fn clickable_or_document_ancestors_keep_semantic_delivery() {
        use windows::Win32::UI::Accessibility::{
            UIA_GroupControlTypeId, UIA_PaneControlTypeId, UIA_ToolBarControlTypeId,
            UIA_WindowControlTypeId,
        };
        // Issue #11784 hierarchy: Qt QWidget containers expose Invoke via
        // QAccessibleActionInterface, so Invoke on a container must still allow
        // posting to a plain child QToolButton.
        for container in [
            UIA_WindowControlTypeId,
            UIA_PaneControlTypeId,
            UIA_GroupControlTypeId,
            UIA_ToolBarControlTypeId,
        ] {
            assert!(qt_ancestor_allows_posting(container, |id| {
                id != UIA_InvokePatternId
            }));
            for pattern in [
                UIA_TogglePatternId,
                UIA_SelectionItemPatternId,
                UIA_ExpandCollapsePatternId,
            ] {
                assert!(
                    !qt_ancestor_allows_posting(container, |id| id != pattern),
                    "ancestor with {pattern:?} must not post"
                );
            }
        }
        for interactive in [
            UIA_DocumentControlTypeId,
            UIA_ButtonControlTypeId,
            UIA_CheckBoxControlTypeId,
            UIA_MenuItemControlTypeId,
        ] {
            assert!(!qt_ancestor_allows_posting(interactive, |_| true));
        }
    }
}
