// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::foreground_error::foreground_input_error;
use cua_driver_core::desktop_state::{desktop, spawn_blocking};
use cua_driver_core::{
    action_record::{ActionAttempt, ActionFallback, ActionTransport, ActualDelivery},
    os_backend::{DeliveryOutcome, Refusal},
};
use serde_json::json;

use windows::Win32::UI::Accessibility::{
    UIA_ButtonControlTypeId, UIA_PaneControlTypeId, UIA_CONTROLTYPE_ID,
};

use crate::uia::snapshot::RetainedElement;

use super::impl_::{
    app_unresponsive_refusal, bitmap_to_screen, minimized_element_refusal, pin_overlay_above,
    prepare_pixel_click, resolve_cursor_key, resolve_onscreen_point_with_scroll, screenshot_scale,
    winui3_background_gesture,
};

/// What to say when `refusal` ends an element click after `failed_calls` to its
/// UIA patterns, any of which may still have clicked it: the effect is unknown,
/// and no other rung is offered. `sending`: the fallback input itself failed.
fn after_failed_calls(
    refusal: Refusal,
    failed_calls: &[ActionTransport],
    idx: usize,
    sending: bool,
) -> Refusal {
    if failed_calls.is_empty() {
        return refusal;
    }
    let failed: Vec<String> = failed_calls
        .iter()
        .map(|call| format!("{call:?}"))
        .collect();
    let names = failed.join(", ");
    let cause = refusal.code();
    let message = if sending {
        let cause = cause.unwrap_or("send error");
        format!(
            "Element [{idx}]'s fallback click did not complete ({cause}) after an earlier \
             pattern call failed ({names}). The click effect is unknown; read the window and \
             check the target before another action."
        )
    } else {
        let cause = cause.unwrap_or("refusal");
        format!(
            "Element [{idx}] was refused ({cause}) after an earlier pattern call failed \
             ({names}). No fallback input was sent. The click effect is unknown; read the \
             window and check the target before another action."
        )
    };
    let mut fields = json!({
        "reason": "earlier_call_failed",
        "effect": "unverifiable",
        "verified": false,
        "path": "ax",
        "failed_calls": failed,
    });
    if let Some(cause) = cause {
        fields["cause_code"] = json!(cause);
    }
    Refusal::other("background_unavailable", message, fields)
}

fn capture_admission_refusal(error: anyhow::Error) -> Refusal {
    let code = cua_driver_core::capture_runtime::admission_error_code(&error);
    let hint = cua_driver_core::capture_runtime::admission_session_hint(&error);
    let mut fields = json!({"effect": "refused", "detail": error.to_string()});
    let message = match hint {
        Some(hint) => {
            fields["hint"] = json!(hint);
            format!("Capture-bound click refused: {error}. {hint}")
        }
        None => format!("Capture-bound click refused: {error}"),
    };
    Refusal::other(code, message, fields)
}

fn is_occluded_injection_error(error: &anyhow::Error) -> bool {
    !error.is::<crate::input::inject::StrokeInterrupted>()
        && error.to_string().to_ascii_lowercase().contains("occluded")
}

// ── click ─────────────────────────────────────────────────────────────────────

fn click_word(count: usize) -> &'static str {
    match count {
        2 => "double-click",
        3 => "triple-click",
        _ => "click",
    }
}

/// Send real input to `hwnd` off the async runtime, keeping the element it was
/// admitted for alive until it went out.
async fn send_input(
    hwnd: u64,
    held: Option<RetainedElement>,
    send: impl FnOnce() -> anyhow::Result<()> + Send + 'static,
) -> Result<(), Refusal> {
    let sent = spawn_blocking(move || {
        let _held = &held;
        send()
    });
    sent.await
        .map_err(Refusal::task)?
        .map_err(|error| foreground_input_error(error, hwnd))
}

/// Only a completed miss permits another transport. A provider may finish an
/// activation after the deadline, so errors must not replay the click.
fn finish_pixel_uia_attempt(
    outcome: crate::uia::windows_enum::PointInvokeOutcome,
    pid: u32,
    sx: i32,
    sy: i32,
) -> Result<Option<DeliveryOutcome>, Refusal> {
    use crate::uia::windows_enum::PointInvokeOutcome;
    let status = match outcome {
        PointInvokeOutcome::Miss => return Ok(None),
        PointInvokeOutcome::Invoked => {
            return Ok(Some(DeliveryOutcome::sent(
                ActionTransport::WindowsUiaInvoke,
                ActualDelivery::Background,
                format!("✅ Performed UIA Invoke at ({sx},{sy}) for pid {pid}."),
            )));
        }
        PointInvokeOutcome::Busy => "busy",
        PointInvokeOutcome::Timeout => "timeout",
        PointInvokeOutcome::Unavailable => "unavailable",
    };
    Err(Refusal::background(
        "background_unavailable",
        format!(
            "UIA pixel click {status} for pid {pid}. No fallback input was sent. \
             The click effect is unknown; inspect the target state before another action. \
             If the provider does not recover, retry this action with \
             delivery_mode:\"foreground\"."
        ),
        format!(
            "the UIA provider is {status}; retry this action with delivery_mode:\"foreground\"."
        ),
        json!({
            "uia_status": status,
            "path": "ax",
            "verified": false,
            "effect": "unverifiable",
        }),
    ))
}

/// How one UIA pattern action on a clicked element ended.
enum ElementPatternAction {
    /// The element does not offer the pattern.
    Unsupported,
    Done,
    Failed(String),
    /// The call started and the app's handler has not returned yet.
    HandlerRunning,
    /// The provider did not answer in time; nothing was sent.
    NoResponse,
}

/// Run one pattern action on `element` under the pattern-action deadline.
fn element_pattern_action<P: windows::core::Interface + 'static>(
    element: RetainedElement,
    hwnd: u64,
    pattern_id: windows::Win32::UI::Accessibility::UIA_PATTERN_ID,
    act: fn(&P) -> windows::core::Result<()>,
) -> ElementPatternAction {
    use crate::uia::windows_enum::{
        run_pattern_action_with_deadline, PatternActionWait, PATTERN_ACTION_TIMEOUT,
    };
    use windows::core::Interface;
    use windows::Win32::UI::Accessibility::IUIAutomationElement;
    let wait = run_pattern_action_with_deadline(
        "element pattern action",
        PATTERN_ACTION_TIMEOUT,
        move |start| {
            // `element` holds the reference; this view must not release it.
            let view = std::mem::ManuallyDrop::new(unsafe {
                IUIAutomationElement::from_raw(element.as_ptr() as *mut _)
            });
            let Some(pattern) = unsafe { view.GetCurrentPattern(pattern_id) }
                .ok()
                .and_then(|pattern| pattern.cast::<P>().ok())
            else {
                return ElementPatternAction::Unsupported;
            };
            if !start.begin() {
                return ElementPatternAction::NoResponse;
            }
            match crate::uia::fg_bypass::run_with_uwp_bypass(hwnd as isize, || act(&pattern)) {
                Ok(()) => ElementPatternAction::Done,
                Err(error) => ElementPatternAction::Failed(error.to_string()),
            }
        },
    );
    match wait {
        PatternActionWait::Finished(outcome) => outcome,
        PatternActionWait::Started => ElementPatternAction::HandlerRunning,
        PatternActionWait::NotStarted => ElementPatternAction::NoResponse,
    }
}

/// Read the control type and, for a dialog button, its current native
/// handle. Both reads share the pattern-action deadline.
fn click_control_info(
    element: RetainedElement,
    dialog: bool,
) -> Option<(UIA_CONTROLTYPE_ID, Option<u64>)> {
    use crate::uia::windows_enum::{
        run_pattern_action_with_deadline, PatternActionWait, PATTERN_ACTION_TIMEOUT,
    };
    use windows::core::Interface;
    use windows::Win32::UI::Accessibility::IUIAutomationElement;
    let wait = run_pattern_action_with_deadline(
        "element control type",
        PATTERN_ACTION_TIMEOUT,
        move |_| {
            // `element` holds the reference; this view must not release it.
            let view = std::mem::ManuallyDrop::new(unsafe {
                IUIAutomationElement::from_raw(element.as_ptr() as *mut _)
            });
            let kind = unsafe { view.CurrentControlType() }.unwrap_or_default();
            // The cached native handle alone cannot authorize a focus change.
            // Re-read it under the same provider deadline for dialog buttons.
            let button = if dialog
                && (kind == UIA_ButtonControlTypeId
                    || kind == UIA_PaneControlTypeId
                    || kind == UIA_CONTROLTYPE_ID(0))
            {
                element.native_window_handle()
            } else {
                None
            };
            (kind, button)
        },
    );
    match wait {
        PatternActionWait::Finished(control_type) => Some(control_type),
        PatternActionWait::Started | PatternActionWait::NotStarted => None,
    }
}

/// A modal shown without activation may leave the input queue empty or
/// pointing at its disabled owner. The first Invoke can then only set focus.
/// Ask the dialog to select the exact pushbutton on its own queue first.
/// Do not request foreground activation, attach input queues, or retry Invoke.
fn prepare_dialog_button(
    element: &RetainedElement,
    hwnd: u64,
    pid: u32,
    target: u64,
) -> anyhow::Result<()> {
    use crate::input::{delivery::read_class_name, keyboard::gui_thread_active_and_focus};
    use crate::win32::{window_owner, window_owner_pid};
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowLongW, GetWindowThreadProcessId, IsWindowVisible,
        PostMessageW, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, BS_TYPEMASK, GWL_STYLE, WM_NEXTDLGCTL,
    };

    let Some(owner) = window_owner(hwnd) else {
        return Ok(());
    };
    if element.read_while_minimized
        || element.in_web_content
        || element.cached_native_window_handle() != Some(target)
    {
        return Ok(());
    }
    let dialog = HWND(hwnd as *mut _);
    let button = HWND(target as *mut _);
    let parent = HWND(owner as *mut _);
    let thread = |h| unsafe { GetWindowThreadProcessId(h, None) };
    let tid = thread(dialog);
    let foreground = unsafe { GetForegroundWindow() };
    let eligible = || {
        tid != 0
            && !foreground.0.is_null()
            && thread(foreground) != tid
            && unsafe { GetForegroundWindow() } == foreground
            && thread(dialog) == tid
            && thread(button) == tid
            && thread(parent) == tid
            && window_owner_pid(hwnd) == Some(pid)
            && window_owner(hwnd) == Some(owner)
            && !unsafe { IsWindowEnabled(parent) }.as_bool()
            && unsafe { IsWindowEnabled(dialog) }.as_bool()
            && unsafe { IsWindowEnabled(button) }.as_bool()
            && unsafe { IsWindowVisible(button) }.as_bool()
            && super::press_key::native_parent(target) == hwnd
            && read_class_name(hwnd) == "#32770"
            && read_class_name(target).eq_ignore_ascii_case("Button")
            && matches!(
                unsafe { GetWindowLongW(button, GWL_STYLE) } & BS_TYPEMASK,
                BS_PUSHBUTTON | BS_DEFPUSHBUTTON
            )
            && crate::input::mouse::hits_control(hwnd, target, element.center.0, element.center.1)
    };
    if !eligible()
        || !needs_dialog_focus(
            owner,
            gui_thread_active_and_focus(dialog)
                .map(|(active, focus)| (active.0 as u64, focus.0 as u64)),
        )
    {
        return Ok(());
    }
    // With lParam = TRUE the message names an exact control, never a
    // relative tab stop. Wait for queue state before issuing any click.
    unsafe {
        PostMessageW(
            Some(dialog),
            WM_NEXTDLGCTL,
            WPARAM(target as usize),
            LPARAM(1),
        )?
    };
    let ms = Duration::from_millis;
    // The feed reports the focus change. `Some(false)` ends a wait that can no
    // longer succeed.
    let selected = desktop().await_fact(Instant::now() + ms(150), ms(5), ms(20), || {
        if !eligible() {
            return Some(false);
        }
        (gui_thread_active_and_focus(dialog) == Some((dialog, button))).then_some(true)
    });
    anyhow::ensure!(
        selected == Some(true),
        "the dialog did not select the requested button"
    );
    Ok(())
}

fn needs_dialog_focus(owner: u64, state: Option<(u64, u64)>) -> bool {
    matches!(state, Some((0, 0))) || state.is_some_and(|(active, _)| active == owner)
}

fn dialog_button_unavailable(reason: &str) -> Refusal {
    Refusal::background(
        "background_unavailable",
        format!(
            "Could not prepare the background dialog button: {reason}. No click was sent; read \
             the window with get_window_state, then retry."
        ),
        reason,
        json!({"event_kind": "mouse_click", "path": "ax"}),
    )
}

/// Click an element through the first UIA pattern that succeeds, in
/// `element_click_pattern_order` for its control type.
///
/// Each call is wrapped in the UWP foreground-steal bypass. PR #1699's WinUI3
/// control parity tests surfaced these pattern-dispatch gaps: PostMessage does
/// not reach WinUI3 CheckBox / RadioButton / ComboBox handlers (CoreInput
/// dispatcher).
///
/// Each call runs on its own thread with a deadline. Invoke runs the app's
/// handler before it returns, so a button that opens a modal dialog would
/// otherwise hold the click until the dialog closed. Each worker holds its own
/// retained reference, so the element outlives a call still running when the
/// click returns. `None` means no pattern performed the click.
fn click_element_patterns(
    element: &RetainedElement,
    hwnd: u64,
    idx: usize,
    (cx, cy): (i32, i32),
    dialog_pid: Option<u32>,
    failed_calls: &mut Vec<ActionTransport>,
) -> Result<Option<DeliveryOutcome>, Refusal> {
    let timeout_secs = crate::uia::windows_enum::PATTERN_ACTION_TIMEOUT.as_secs();
    let Some((control_type, button)) = click_control_info(element.clone(), dialog_pid.is_some())
    else {
        return Err(app_unresponsive_refusal(format!(
            "UIA provider for [{idx}] did not report its control type within \
             {timeout_secs}s; nothing was sent."
        )));
    };
    if let Some((pid, target)) = dialog_pid.zip(button) {
        prepare_dialog_button(element, hwnd, pid, target)
            .map_err(|error| dialog_button_unavailable(&error.to_string()))?;
    }
    for pattern in element_click_pattern_order(control_type) {
        let (name, transport, outcome) = pattern.run(element.clone(), hwnd);
        let message = match outcome {
            ElementPatternAction::Unsupported => continue,
            ElementPatternAction::Failed(error) => {
                tracing::debug!(target: "click", "UIA {name} on [{idx}]: {error}, trying the next pattern");
                failed_calls.push(transport);
                continue;
            }
            ElementPatternAction::NoResponse => {
                let refusal = app_unresponsive_refusal(format!(
                    "UIA provider for [{idx}] did not answer a {name} request within \
                     {timeout_secs}s; nothing was sent."
                ));
                return Err(after_failed_calls(refusal, failed_calls, idx, false));
            }
            ElementPatternAction::Done => {
                format!("✅ Performed UIA {name} on [{idx}] (screen ({cx},{cy})).")
            }
            ElementPatternAction::HandlerRunning => format!(
                "✅ Performed UIA {name} on [{idx}] (screen ({cx},{cy})). The app's handler \
                 had not returned after {timeout_secs}s, which usually means it opened a \
                 modal dialog; call get_window_state to see it."
            ),
        };
        return Ok(Some(background_click(message, transport, failed_calls)));
    }
    Ok(None)
}

enum BackgroundElementClick {
    Sent(Box<DeliveryOutcome>),
    /// No pattern did it: click this point, by injection or a posted message.
    Fallback {
        point: (i32, i32),
        inject: bool,
        failed_calls: Vec<ActionTransport>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ElementClickPattern {
    Invoke,
    Toggle,
    SelectionItem,
    ExpandCollapse,
    /// Only an explicit `action:"collapse"` runs this.
    Collapse,
}

impl ElementClickPattern {
    fn run(
        self,
        element: RetainedElement,
        hwnd: u64,
    ) -> (&'static str, ActionTransport, ElementPatternAction) {
        use windows::Win32::UI::Accessibility::{
            IUIAutomationExpandCollapsePattern as ExpandCollapse,
            IUIAutomationInvokePattern as Invoke, IUIAutomationSelectionItemPattern as Selection,
            IUIAutomationTogglePattern as Toggle, UIA_ExpandCollapsePatternId, UIA_InvokePatternId,
            UIA_SelectionItemPatternId, UIA_TogglePatternId,
        };
        match self {
            Self::Invoke => (
                "Invoke",
                ActionTransport::WindowsUiaInvoke,
                element_pattern_action(element, hwnd, UIA_InvokePatternId, |p: &Invoke| unsafe {
                    p.Invoke()
                }),
            ),
            Self::Toggle => (
                "Toggle",
                ActionTransport::WindowsUiaToggle,
                element_pattern_action(element, hwnd, UIA_TogglePatternId, |p: &Toggle| unsafe {
                    p.Toggle()
                }),
            ),
            Self::SelectionItem => (
                "SelectionItem.Select",
                ActionTransport::WindowsUiaSelection,
                element_pattern_action(
                    element,
                    hwnd,
                    UIA_SelectionItemPatternId,
                    |p: &Selection| unsafe { p.Select() },
                ),
            ),
            Self::ExpandCollapse => (
                "ExpandCollapse.Expand",
                ActionTransport::WindowsUiaExpandCollapse,
                element_pattern_action(
                    element,
                    hwnd,
                    UIA_ExpandCollapsePatternId,
                    |p: &ExpandCollapse| unsafe { p.Expand() },
                ),
            ),
            Self::Collapse => (
                "ExpandCollapse.Collapse",
                ActionTransport::WindowsUiaExpandCollapse,
                element_pattern_action(
                    element,
                    hwnd,
                    UIA_ExpandCollapsePatternId,
                    |p: &ExpandCollapse| unsafe { p.Collapse() },
                ),
            ),
        }
    }
}

fn pattern_performed(name: &str, idx: usize, outcome: &ElementPatternAction) -> String {
    let mut message = format!("✅ Performed UIA {name} on [{idx}].");
    if matches!(outcome, ElementPatternAction::HandlerRunning) {
        message.push_str(" The app had not returned yet; call get_window_state to see the result.");
    }
    message
}

/// The pattern for an explicit `action` on a UIA element.
/// Select replaces the whole selection, so a modified, repeated or non-left
/// select stays a real click.
fn explicit_action_pattern(action: &str, plain_click: bool) -> Option<ElementClickPattern> {
    match action {
        "select" if plain_click => Some(ElementClickPattern::SelectionItem),
        "expand" => Some(ElementClickPattern::ExpandCollapse),
        "collapse" => Some(ElementClickPattern::Collapse),
        _ => None,
    }
}

/// Whether `action` has no MSAA equivalent. A non-plain select is a real click.
fn action_needs_uia(action: &str, plain_click: bool) -> bool {
    action == "collapse" || (action == "select" && plain_click)
}

/// Whether an element click may run UIA patterns instead of real input.
fn click_uses_patterns(action: &str, button: &str, count: usize, plain_click: bool) -> bool {
    matches!(button, "left" | "middle") && count == 1 && (action != "select" || plain_click)
}

/// The order in which a single element click tries UIA patterns. A click on a
/// list, tree or tab item selects it, so those try SelectionItem first. Their
/// Invoke runs the item's default action, not a click: WinForms and the MSAA
/// proxy give every list item an Invoke, and a WinForms ListBox item's Invoke
/// only focuses it, so Invoke-first reported success with nothing selected. Everything
/// else keeps Invoke first: buttons and links, then Toggle for checkboxes, then
/// SelectionItem for radio buttons, then ExpandCollapse for combo boxes.
fn element_click_pattern_order(
    control_type: windows::Win32::UI::Accessibility::UIA_CONTROLTYPE_ID,
) -> [ElementClickPattern; 4] {
    use windows::Win32::UI::Accessibility::{
        UIA_ListItemControlTypeId, UIA_TabItemControlTypeId, UIA_TreeItemControlTypeId,
    };
    use ElementClickPattern::*;
    if [
        UIA_ListItemControlTypeId,
        UIA_TreeItemControlTypeId,
        UIA_TabItemControlTypeId,
    ]
    .contains(&control_type)
    {
        [SelectionItem, Invoke, Toggle, ExpandCollapse]
    } else {
        [Invoke, Toggle, SelectionItem, ExpandCollapse]
    }
}

/// A background element click, with the pattern calls that failed before it.
fn background_click(
    message: String,
    transport: ActionTransport,
    failed_calls: &[ActionTransport],
) -> DeliveryOutcome {
    let mut sent = DeliveryOutcome::sent(transport, ActualDelivery::Background, message);
    for (index, attempted) in failed_calls.iter().copied().enumerate() {
        sent.record.attempts.push(ActionAttempt {
            transport: attempted,
            delivery: ActualDelivery::Background,
            detail: Some("UIA provider action returned an error".into()),
        });
        sent.record.fallbacks.push(ActionFallback {
            from: attempted,
            to: failed_calls.get(index + 1).copied().unwrap_or(transport),
            reason: "Previous UIA provider action failed".into(),
        });
    }
    sent
}

impl super::backend::Native {
    /// Button presses and overlay-only hovers share the capture bitmap frame.
    pub(super) fn window_point(
        &self,
        call: &cua_driver_core::call::Call,
        pid: u32,
        hwnd: u64,
        (x, y): (f64, f64),
        capture_point: Option<(f64, f64)>,
    ) -> Result<(i32, i32), Refusal> {
        let (px, py) = if let Some((mapped_x, mapped_y)) = capture_point {
            crate::capture_admission::round_action_point(mapped_x, mapped_y)
                .map_err(capture_admission_refusal)?
        } else {
            let ratio = screenshot_scale(&self.state, call, pid, Some(hwnd))?;
            ((x * ratio) as i32, (y * ratio) as i32)
        };
        Ok(bitmap_to_screen(hwnd, px, py))
    }
}

impl super::backend::Native {
    pub(super) async fn deliver_click(
        &self,
        input: cua_driver_core::os_backend::Input<Self, cua_driver_core::os_backend::Click>,
    ) -> Result<DeliveryOutcome, Refusal> {
        use crate::input::delivery::{DeliveryMode, EventKind};
        use crate::uia::snapshot::SnapshotKind;
        use cua_driver_core::os_backend::{Click, Input};
        let Input {
            call,
            desktop,
            pid,
            window_id,
            element: resolved,
            point,
            action:
                Click {
                    button,
                    count,
                    modifiers,
                    action,
                    recorded,
                    ..
                },
        } = input;
        // The recorder already photographed the point the call named. When
        // scrolling moved it, show where the input lands instead.
        let record_moved_aim = |hwnd: u64, x: i32, y: i32| {
            if let Some(recorded) = &recorded {
                recorded.capture(hwnd, i64::from(pid), || {
                    crate::capture::screenshot_window_click_target(hwnd, x, y)
                });
            }
        };
        let delivery = call.delivery;
        let cursor_key = resolve_cursor_key(&call);
        if desktop {
            let (x, y) = point.expect("desktop click requires a point");
            let capture_point = match self.state.capture_bridge.as_ref() {
                Some(bridge) => bridge
                    .admit_click(
                        &call,
                        crate::capture_admission::WindowsCaptureTarget::PrimaryDesktop,
                        x,
                        y,
                    )
                    .map_err(capture_admission_refusal)?,
                None if call.capture_id.is_some() => {
                    return Err(capture_admission_refusal(anyhow::anyhow!(
                        "capture service is unavailable"
                    )))
                }
                None => None,
            };
            let (sx, sy) = match capture_point {
                Some((x, y)) => crate::capture_admission::round_action_point(x, y)
                    .map_err(capture_admission_refusal)?,
                None => (x as i32, y as i32),
            };

            // Resolve the application window before moving the agent cursor.
            // WindowFromPoint can return a transparent layered overlay, and the
            // cursor overlay is about to occupy this exact screen point.
            let root = unsafe {
                use windows::Win32::Foundation::POINT;
                use windows::Win32::UI::WindowsAndMessaging::{
                    GetAncestor, WindowFromPoint, GA_ROOT,
                };
                let target = WindowFromPoint(POINT { x: sx, y: sy });
                if target.0.is_null() {
                    return Err(Refusal::failed(format!(
                        "No window under screen point ({sx},{sy})."
                    )));
                }
                let root = GetAncestor(target, GA_ROOT);
                if root.0.is_null() {
                    target
                } else {
                    root
                }
            };
            let hwnd_u = root.0 as u64;

            // Animate the agent cursor to the screen point, then click.
            self.state
                .cursor_registry
                .aim(&cursor_key, sx as f64, sy as f64);
            self.state
                .cursor_registry
                .click(&cursor_key, sx as f64, sy as f64);

            // Click the HWND that owned the pixel before the driver overlay
            // moved there. The desktop SendInput path keeps the UIPI check but
            // does not activate or restack the window: Windows routes the point
            // and owns any focus change, as it does for a physical click.
            send_input(hwnd_u, None, move || {
                let modifiers: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                crate::input::send_click_synthesized_desktop_mods(
                    hwnd_u, sx, sy, count, &button, &modifiers,
                )
            })
            .await?;
            let note = if crate::win32::window_closed_or_hidden(hwnd_u) {
                " The window closed or hid."
            } else {
                ""
            };
            return Ok(DeliveryOutcome::untargeted(
                ActionTransport::WindowsSendInput,
                format!(
                    "✅ Sent {} via SendInput at screen ({sx},{sy}) on HWND 0x{hwnd_u:x} \
                     (desktop scope).{note}",
                    click_word(count)
                ),
            ));
        }

        let (elem_idx, hwnd_opt, admitted) = resolved.into_parts(window_id);
        let plain_click = modifiers.is_empty() && count == 1 && button == "left";
        // Optional `action` arg picks among the actions exposed in the
        // accessibility tree. `explicit_action_pattern` maps it for UIA
        // elements. On an MSAA BUTTONDROPDOWN, `"expand"` clicks the
        // right-edge (dropdown arrow half) instead of the center (press half).
        let explicit = explicit_action_pattern(&action, plain_click);
        // An opening dialog can finish animating after the snapshot. This
        // button's enabled state and center are read together after the glide.
        let button_target = admitted.as_ref().filter(|target| {
            delivery.is_background()
                && plain_click
                && explicit.is_none()
                && !target.read_while_minimized
                && target.cached_control_type() == Some(UIA_ButtonControlTypeId)
                && hwnd_opt.is_some_and(crate::input::is_chromium_target_window)
        });
        if button_target.is_none() {
            if let Some(refusal) = super::impl_::refuse_if_disabled(pid, &admitted, "click").await {
                return Err(refusal);
            }
        }
        if !modifiers.is_empty() && delivery != DeliveryMode::Foreground {
            return Err(Refusal::other(
                "background_unavailable",
                "click modifiers require delivery_mode:\"foreground\" on Windows; UIA and \
                 PostMessage cannot carry live modifier-key state",
                json!({
                    "effect": "refused",
                    "escalation": {
                        "recommended": "foreground",
                        "reason": "Windows modifier clicks require SendInput so the target observes live modifier state"
                    }
                }),
            ));
        }
        // Resolve HWND: explicit, or auto from pid.
        let hwnd = match hwnd_opt {
            Some(h) => h,
            None => {
                let windows =
                    spawn_blocking(move || crate::win32::list_windows_via_win32(Some(pid)))
                        .await
                        .unwrap_or_default();
                let window = windows.first().ok_or_else(|| {
                    Refusal::failed(format!(
                        "No windows found for pid {pid}. Provide window_id."
                    ))
                })?;
                window.hwnd
            }
        };
        let capture_point = if call.capture_id.is_some() {
            let (None, Some((x, y)), Some(_)) = (elem_idx, point, hwnd_opt) else {
                return Err(capture_admission_refusal(anyhow::anyhow!(
                    "capture_id requires x, y, and an exact window_id; element actions are not capture-bound"
                )));
            };
            let bridge = self.state.capture_bridge.as_ref().ok_or_else(|| {
                capture_admission_refusal(anyhow::anyhow!("capture service is unavailable"))
            })?;
            bridge
                .admit_click(
                    &call,
                    crate::capture_admission::WindowsCaptureTarget::Window {
                        pid,
                        window_id: hwnd,
                    },
                    x,
                    y,
                )
                .map_err(capture_admission_refusal)?
        } else {
            None
        };

        // Arm this only after capture admission so stale or mismatched IDs have
        // no native side effect before the click is refused.
        let _noact =
            super::impl_::background_guard(hwnd_opt, delivery != DeliveryMode::Foreground).await?;

        if let (Some(idx), Some(element)) = (elem_idx, admitted.as_ref()) {
            // ── MSAA dispatch (SAL/VCL targets) ────────────────────────────
            // For MSAA elements, route by role:
            //   - `action:"expand"` on BUTTONDROPDOWN → SendInput at the
            //     cached rect's right-edge (the dropdown arrow half).
            //     Opens the picker (e.g. LO Writer Font Color → SALTMPSUBFRAME).
            //   - default action / `"invoke"` → SendInput at center
            //     (matches `accDoDefaultAction` semantics for VCL controls
            //     and works through delivery_mode:"foreground"). We DO NOT call
            //     `accDoDefaultAction` here because LO's MSAA impl applies
            //     the change asynchronously and returns S_OK either way,
            //     so the visible behavior is the same as a center click.
            if element.kind == SnapshotKind::Msaa {
                let role = element.msaa_role;
                if action_needs_uia(&action, plain_click) {
                    return Err(Refusal::failed(format!(
                        "action:{action:?} requires a UIA element, but element [{idx}] is MSAA."
                    )));
                }
                const ROLE_BUTTONDROPDOWN: i32 = 0x38;
                const ROLE_BUTTONMENU: i32 = 0x39;
                const ROLE_BUTTONDROPDOWNGRID: i32 = 0x3A;
                const ROLE_SPLITBUTTON: i32 = 0x3E;
                let want_expand = action == "expand";
                let is_dropdown_role = matches!(
                    role,
                    Some(
                        ROLE_BUTTONDROPDOWN
                            | ROLE_BUTTONMENU
                            | ROLE_BUTTONDROPDOWNGRID
                            | ROLE_SPLITBUTTON
                    )
                );
                let (tx, ty) = if want_expand && is_dropdown_role {
                    let Some((_l, t, r, b)) = element.rect else {
                        return Err(Refusal::failed(format!(
                            "MSAA element [{idx}] has no cached rect — \
                             cannot dispatch action:\"expand\". Re-run \
                             get_window_state to refresh the cache."
                        )));
                    };
                    // Right-edge of the SplitButton — the dropdown arrow half.
                    // -4 puts the click safely inside the arrow region for the
                    // typical ~12-16 px arrow width VCL uses.
                    (r - 4, (t + b) / 2)
                } else if want_expand {
                    return Err(Refusal::failed(format!(
                        "action:\"expand\" requested for MSAA element [{idx}] \
                         but its role ({role:?}) is not a dropdown button. \
                         Use action:\"invoke\" or omit the action arg."
                    )));
                } else {
                    element.center
                };
                if element.read_while_minimized {
                    resolve_onscreen_point_with_scroll(&admitted, hwnd, idx, tx, ty, "clicking")?;
                }
                pin_overlay_above(&cursor_key, hwnd);
                self.state
                    .cursor_registry
                    .aim(&cursor_key, tx as f64, ty as f64);
                if let Some(refusal) =
                    super::impl_::refuse_blocked_window(pid, hwnd, Some(element), "click")
                {
                    return Err(refusal);
                }
                self.state
                    .cursor_registry
                    .click(&cursor_key, tx as f64, ty as f64);
                let activate = delivery == DeliveryMode::Foreground;
                send_input(hwnd, admitted.clone(), move || {
                    let modifiers: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                    if activate {
                        crate::input::send_click_synthesized_active_mods(
                            hwnd, tx, ty, count, &button, &modifiers,
                        )
                    } else {
                        crate::input::send_click_synthesized_mods(
                            hwnd, tx, ty, count, &button, &modifiers,
                        )
                    }
                })
                .await?;
                let half = if want_expand { "dropdown" } else { "press" };
                return Ok(DeliveryOutcome::sent(
                    ActionTransport::WindowsMsaaAction,
                    delivery,
                    format!(
                        "✅ Performed SendInput click on MSAA [{idx}] {half} half at ({tx},{ty})."
                    ),
                ));
            }

            // Cached center (no COM call needed — captured at walk time).
            let (cx, cy) = element.center;
            // NB: the off-screen guard is applied per-delivery-path below (the
            // foreground SendInput tap and the background coordinate injection),
            // NOT here — a background UIA Invoke fires the element's handler
            // regardless of whether the element is scrolled into view, so a broad
            // guard would wrongly block legitimate actions like opening a modal
            // from an off-screen button.
            // Step 2: pin overlay to target window, then animate to screen coords.
            pin_overlay_above(&cursor_key, hwnd);
            self.state
                .cursor_registry
                .aim(&cursor_key, cx as f64, cy as f64);
            if let Some(refusal) =
                super::impl_::refuse_blocked_window(pid, hwnd, Some(element), "click")
            {
                return Err(refusal);
            }
            // Use the live center for both the pulse and the post.
            let (cx, cy) = if let Some(target) = button_target.cloned() {
                let read = spawn_blocking(move || {
                    crate::uia::windows_enum::enabled_center_bounded(pid, hwnd, &target)
                })
                .await
                .unwrap_or(Err(()));
                if let Some(refusal) = super::impl_::is_enabled_refusal(
                    read.map(|(enabled, _)| enabled),
                    true,
                    pid,
                    "click",
                ) {
                    return Err(refusal);
                }
                let Some(live) = read.ok().and_then(|(_, center)| center) else {
                    return Err(super::impl_::element_not_visible(format!(
                        "Button [{idx}] moved out of view or is unavailable. No click was sent. Refresh the window state."
                    )));
                };
                if live != (cx, cy) {
                    record_moved_aim(hwnd, live.0, live.1);
                }
                live
            } else {
                (cx, cy)
            };
            // Step 3: click pulse + actual click.
            self.state
                .cursor_registry
                .click(&cursor_key, cx as f64, cy as f64);
            // An explicit accessibility action is a semantic request, not a
            // pixel gesture hint. Route it through the element's UIA pattern
            // even when foreground delivery was allowed; this reliably opens
            // WPF/WinUI menus and tree nodes whose visual click target is
            // transient or scroll-adjusted.
            if let Some(pattern) = explicit {
                let retained = element.clone();
                let (name, transport, outcome) =
                    spawn_blocking(move || pattern.run(retained, hwnd))
                        .await
                        .map_err(Refusal::task)?;
                let timeout_secs = crate::uia::windows_enum::PATTERN_ACTION_TIMEOUT.as_secs();
                let is_native_radio = || {
                    element.cached_native_window_handle().is_some_and(|handle| {
                        !crate::win32::windows::window_closed_or_hidden(handle)
                            && crate::uia::inspect_win32_control_role(handle as isize)
                                == Some("RadioButton")
                    })
                };
                let failure = match outcome {
                    ElementPatternAction::Done | ElementPatternAction::HandlerRunning => {
                        return Ok(DeliveryOutcome::sent(
                            transport,
                            delivery,
                            pattern_performed(name, idx, &outcome),
                        ));
                    }
                    // `win32_fallback_action` advertises select on native radio
                    // buttons without the pattern; the click below selects them.
                    ElementPatternAction::Unsupported
                        if action == "select" && is_native_radio() =>
                    {
                        // The UIA call can outlive the original owner state.
                        if let Some(refusal) =
                            super::impl_::refuse_blocked_window(pid, hwnd, None, "click")
                        {
                            return Err(refusal);
                        }
                        None
                    }
                    ElementPatternAction::Unsupported => Some(format!(
                        "Element [{idx}] does not support UIA {name}, or no longer exists."
                    )),
                    ElementPatternAction::Failed(error) => {
                        Some(format!("UIA {name} on [{idx}] failed: {error}"))
                    }
                    ElementPatternAction::NoResponse => Some(format!(
                        "UIA provider for [{idx}] did not answer a {name} request within \
                         {timeout_secs}s; nothing was sent."
                    )),
                };
                if let Some(message) = failure {
                    return Err(Refusal::failed(message));
                }
            }

            // delivery_mode:"foreground" — skip UIA Invoke and use SendInput at the
            // cached element center. The caller explicitly chose foreground
            // delivery; UIA Invoke would be background-safe (which they
            // rejected) and might fail on elements that don't support
            // InvokePattern anyway.
            if delivery == DeliveryMode::Foreground {
                // Foreground delivery is a real SendInput tap at (cx,cy); if the
                // element is off-screen, scroll it into view and re-resolve so the
                // tap doesn't land on the taskbar, else keep the clean failure.
                // Modified selection needs one stronger preflight: some WPF
                // ScrollViewers report a clipped item as on-screen because its
                // stale rectangle is still inside the outer HWND. Ask the item
                // to scroll itself into view before trusting that rectangle.
                let recorded_center = (cx, cy);
                let scrolled = (!modifiers.is_empty())
                    .then(|| crate::uia::windows_enum::scroll_into_view_bounded(hwnd, element));
                let (cx, cy) = match scrolled {
                    Some(Err(())) => {
                        return Err(app_unresponsive_refusal(format!(
                            "Element [{idx}] did not answer whether it scrolled into view within \
                             4 s (its app took longer, or has not returned an earlier UI \
                             Automation call), so a foreground click was refused before any \
                             input. Retry once the app responds."
                        )));
                    }
                    Some(Ok(Some(point))) => point,
                    _ => (cx, cy),
                };
                let (cx, cy) = resolve_onscreen_point_with_scroll(
                    &admitted,
                    hwnd,
                    idx,
                    cx,
                    cy,
                    "a foreground click",
                )?;
                if (cx, cy) != recorded_center {
                    record_moved_aim(hwnd, cx, cy);
                }
                if let Some(refusal) =
                    super::impl_::refuse_covered_control(hwnd, idx, Some(element), cx, cy)
                {
                    return Err(refusal);
                }
                send_input(hwnd, admitted.clone(), move || {
                    let modifiers: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                    crate::input::send_click_synthesized_active_mods(
                        hwnd, cx, cy, count, &button, &modifiers,
                    )
                })
                .await?;
                return Ok(DeliveryOutcome::sent(
                    ActionTransport::WindowsSendInput,
                    delivery,
                    format!(
                        "✅ Performed SendInput click on [{idx}] at screen ({cx},{cy}) \
                         (delivery_mode:foreground)."
                    ),
                ));
            }
            // UIA and posted-message routes can report success without a
            // user-visible effect on an iconic target. Refuse before any
            // background route selects or dispatches its transport.
            if let Some(refusal) = minimized_element_refusal(hwnd, idx, cx, cy, "clicking") {
                return Err(refusal);
            }
            // delivery_mode:"background" on WinUI3 for double / right / middle: single
            // left falls through to the UIA Invoke path below (already drives
            // WinUI3). Double-left lands via a double UIA Invoke; right/middle
            // can't both land and hold the contract → structured error.
            if count > 1 || button == "right" || button == "middle" {
                let gesture =
                    winui3_background_gesture(&admitted, pid, hwnd, Some(idx), count, &button);
                if let Some(done) = gesture.await {
                    return done;
                }
            }
            let chromium = crate::input::is_chromium_target_window(hwnd);
            // Prefer honest synthetic pointer injection (`PT_PEN` + `NoActivateGuard`)
            // on visible Chromium/Electron windows (where `PostMessage` can silently
            // drop clicks), and fall back to `post_click_screen` only when the target
            // point is occluded so occluded renderers stay background-deliverable.
            if chromium && button == "left" && count == 1 {
                // This route posts at the element center without
                // `resolve_onscreen_point_with_scroll`, so check it here.
                if element.read_while_minimized {
                    let message = format!(
                        "Element [{idx}] resolves to ({cx},{cy}), which was read while \
                         window 0x{hwnd:x} was minimized. Re-snapshot with get_window_state \
                         before retrying."
                    );
                    let fields = json!({
                        "status": "refused",
                        "effect": "refused",
                        "refusal": {"code": "element_not_visible", "message": message},
                    });
                    return Err(Refusal::other("element_not_visible", message, fields));
                }
                let mut failed_calls = Vec::new();
                // A posted click may not activate a background browser tab;
                // Select does. Other host items stay on the posted click:
                // Select may only highlight an address-bar suggestion.
                if element.is_browser_tab() {
                    let tab = element.clone();
                    let pattern = ElementClickPattern::SelectionItem;
                    let (name, transport, outcome) = spawn_blocking(move || pattern.run(tab, hwnd))
                        .await
                        .map_err(Refusal::task)?;
                    match outcome {
                        ElementPatternAction::Done | ElementPatternAction::HandlerRunning => {
                            let message = pattern_performed(name, idx, &outcome);
                            return Ok(background_click(message, transport, &[]));
                        }
                        ElementPatternAction::Failed(_) => failed_calls.push(transport),
                        ElementPatternAction::Unsupported | ElementPatternAction::NoResponse => {}
                    }
                    // The UIA call can outlive the original owner state.
                    if let Some(refusal) =
                        super::impl_::refuse_blocked_window(pid, hwnd, None, "click")
                    {
                        return Err(after_failed_calls(refusal, &failed_calls, idx, false));
                    }
                }
                if button_target.is_some() {
                    if let Some(refusal) =
                        super::impl_::refuse_blocked_window(pid, hwnd, button_target, "click")
                            .or_else(|| {
                                super::impl_::refuse_covered_control(
                                    hwnd,
                                    idx,
                                    button_target,
                                    cx,
                                    cy,
                                )
                            })
                    {
                        return Err(refusal);
                    }
                }
                let sent = spawn_blocking({
                    let admitted = admitted.clone();
                    let button = button.clone();
                    move || -> anyhow::Result<ActionTransport> {
                        let _admission = &admitted;
                        anyhow::ensure!(
                            crate::win32::window_owner_pid(hwnd) == Some(pid),
                            "Click target changed. No click was sent."
                        );
                        match crate::input::inject_click_screen(hwnd, cx, cy, count, &button) {
                            Ok(()) => Ok(ActionTransport::WindowsTargetedInjection),
                            Err(error) if is_occluded_injection_error(&error) => {
                                crate::input::post_click_screen(hwnd, cx, cy, count, &button)?;
                                Ok(ActionTransport::WindowsPostMessage)
                            }
                            Err(error) => Err(error),
                        }
                    }
                })
                .await
                .map_err(Refusal::task)?;
                let transport = match sent {
                    Ok(transport) => transport,
                    Err(error) => {
                        let refusal = if error
                            .to_string()
                            .contains("Click target changed. No click was sent.")
                        {
                            error.into()
                        } else {
                            crate::input::delivery::background_injection_error(
                                hwnd,
                                EventKind::MouseClick,
                                &error,
                            )
                        };
                        return Err(after_failed_calls(refusal, &failed_calls, idx, true));
                    }
                };
                let message = if transport == ActionTransport::WindowsTargetedInjection {
                    format!(
                        "✅ Injected click on Chromium element [{idx}] at screen ({cx},{cy}) \
                         (background, no foreground swap)."
                    )
                } else {
                    format!(
                        "✅ Posted click on occluded Chromium element [{idx}] at screen ({cx},{cy}) \
                         (background, no foreground swap)."
                    )
                };
                return Ok(background_click(message, transport, &failed_calls));
            }
            // Try UIA Invoke first (it works for UWP / modern XAML / web
            // content where PostMessage(WM_LBUTTONDOWN) hits the outer
            // HWND but never reaches the inner XAML/composition element).
            // Fall through to PostMessage when:
            //   - element doesn't support InvokePattern (most text inputs,
            //     non-interactive elements)
            //   - right-click (UIA's ExpandCollapse / ShowContextMenu are
            //     different patterns; keep PostMessage for now)
            //   - count > 1 (double-click semantics aren't an Invoke
            //     concept — PostMessage produces the actual WM_LBUTTONDBLCLK)
            //   - `select` with a middle button, which stays a real click
            //
            // Direct Chromium UIA Invoke can return S_OK without firing a DOM
            // event while occluded. It gets the honest coordinate actuator at
            // once: that lands while visible and reports occlusion without
            // raising the window when hidden.
            let use_uia_invoke =
                !chromium && click_uses_patterns(&action, &button, count, plain_click);
            let left = button == "left";
            let retained = element.clone();
            let plan = spawn_blocking(move || -> Result<BackgroundElementClick, Refusal> {
                let mut failed_calls = Vec::new();
                if use_uia_invoke {
                    let dialog = left && crate::input::delivery::read_class_name(hwnd) == "#32770";
                    if let Some(sent) = click_element_patterns(
                        &retained,
                        hwnd,
                        idx,
                        (cx, cy),
                        dialog.then_some(pid),
                        &mut failed_calls,
                    )? {
                        return Ok(BackgroundElementClick::Sent(Box::new(sent)));
                    }
                }
                let inject = chromium
                    || crate::input::delivery::would_be_silently_dropped(
                        hwnd,
                        EventKind::MouseClick,
                    );
                let point = if inject || retained.read_while_minimized {
                    resolve_onscreen_point_with_scroll(
                        &Some(retained),
                        hwnd,
                        idx,
                        cx,
                        cy,
                        "clicking",
                    )
                    .map_err(|refusal| after_failed_calls(refusal, &failed_calls, idx, false))?
                } else {
                    (cx, cy)
                };
                Ok(BackgroundElementClick::Fallback {
                    point,
                    inject,
                    failed_calls,
                })
            })
            .await
            .map_err(Refusal::task)??;
            let ((x, y), inject, failed_calls) = match plan {
                BackgroundElementClick::Sent(sent) => return Ok(*sent),
                BackgroundElementClick::Fallback {
                    point,
                    inject,
                    failed_calls,
                } => (point, inject, failed_calls),
            };
            if (x, y) != (cx, cy) {
                record_moved_aim(hwnd, x, y);
            }
            // A failed pattern or a scroll can also outlive the original owner state.
            if let Some(refusal) = super::impl_::refuse_blocked_window(pid, hwnd, None, "click") {
                return Err(after_failed_calls(refusal, &failed_calls, idx, false));
            }
            let action_name = if button == "right" {
                "ShowMenu"
            } else {
                "PostMessage click"
            };
            let sent = spawn_blocking({
                let admitted = admitted.clone();
                move || {
                    let _admission = &admitted;
                    if inject {
                        crate::input::inject_click_screen(hwnd, x, y, count, &button)
                    } else {
                        crate::input::post_click_screen(hwnd, x, y, count, &button)
                    }
                }
            })
            .await;
            let failure = match sent {
                Ok(Ok(())) => None,
                Ok(Err(error)) if inject => {
                    Some(crate::input::delivery::background_injection_error(
                        hwnd,
                        EventKind::MouseClick,
                        &error,
                    ))
                }
                Ok(Err(error)) => Some(error.into()),
                Err(error) => Some(Refusal::task(error)),
            };
            if let Some(refusal) = failure {
                return Err(after_failed_calls(refusal, &failed_calls, idx, true));
            }
            let (message, transport) = if inject {
                (
                    format!(
                        "✅ Injected click on [{idx}] (screen ({x},{y}), background, no \
                         foreground swap)."
                    ),
                    ActionTransport::WindowsTargetedInjection,
                )
            } else {
                (
                    format!("✅ Performed {action_name} on [{idx}] (screen ({x},{y}))."),
                    ActionTransport::WindowsPostMessage,
                )
            };
            Ok(background_click(message, transport, &failed_calls))
        } else {
            let (x, y) = point.expect("a click has an element or a point");
            let (sx, sy) = self.window_point(&call, pid, hwnd, (x, y), capture_point)?;
            if let Some(refusal) =
                prepare_pixel_click(&self.state, pid, hwnd, &cursor_key, (sx, sy), "click").await
            {
                return Err(refusal);
            }
            self.state
                .cursor_registry
                .click(&cursor_key, f64::from(sx), f64::from(sy));
            // Vision-mode (x, y) dispatch is **layered**:
            //
            //   1. UIA hit-test in the target HWND's subtree. If the
            //      deepest InvokePattern-bearing element at (sx, sy) is
            //      found, fire `Invoke()`. Works occluded, no focus
            //      steal, and is the **only** path that lands on UWP /
            //      WebView2 / DirectComposition surfaces — those route
            //      input through `Windows.UI.Input`, not WM_LBUTTONDOWN.
            //
            //   2. If UIA completes with a miss (no Invokable element under the
            //      pixel inside `hwnd`, or `hwnd` has no useful UIA
            //      tree at all), fall through to
            //      `PostMessage(WM_LBUTTONDOWN/UP)` against the deepest
            //      child HWND at the screen point. Covers plain Win32
            //      controls without UIA InvokePattern (most edit
            //      fields, custom-drawn widgets, native containers) and
            //      apps that don't expose UIA at all.
            //
            // The combination closes the gap macOS gets for free from
            // `CGEventPostToPSN` (per-pid event routing): UIA covers
            // UWP-style targets without z-order tricks, PostMessage
            // covers plain Win32 without z-order tricks. Neither path
            // moves the OS cursor or activates the receiver.
            //
            // UIA path runs only for single left/middle clicks —
            // right-click (UIA has no by-coord `ShowContextMenu`) and
            // multi-click (`Invoke()` is single-fire by definition)
            // skip directly to PostMessage.
            // delivery_mode:"foreground" short-circuit — caller explicitly chose
            // foreground delivery. Skip the UIA hit-test (UIA Invoke is
            // background-safe and would deliver the click without the
            // foreground swap the caller asked for).
            if delivery == DeliveryMode::Foreground {
                send_input(hwnd, None, move || {
                    let modifiers: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                    crate::input::send_click_synthesized_active_mods(
                        hwnd, sx, sy, count, &button, &modifiers,
                    )
                })
                .await?;
                return Ok(DeliveryOutcome::sent(
                    ActionTransport::WindowsSendInput,
                    delivery,
                    format!(
                        "✅ Sent {} via SendInput to pid {pid} at ({sx},{sy}) \
                         (delivery_mode:foreground).",
                        click_word(count)
                    ),
                ));
            }

            // delivery_mode:"background" on WinUI3 for double / right / middle (pixel
            // path, no element_token → no cached element to UIA-Invoke): these
            // can't both land and hold the contract on WinUI3 (posted input is
            // ignored, the pen injector steals foreground) → structured error.
            if count > 1 || button == "right" || button == "middle" {
                let gesture = winui3_background_gesture(&None, pid, hwnd, None, count, &button);
                if let Some(done) = gesture.await {
                    return done;
                }
            }
            // Bypass Chromium's false-positive UIA Invoke. Try the honest
            // coordinate actuator first so visible Chromium/Electron targets do
            // not silently drop posted clicks; fall back to `post_click_screen`
            // only for occluded background single left-clicks.
            let chromium = crate::input::is_chromium_target_window(hwnd);
            let inject = if chromium {
                true
            } else {
                if matches!(button.as_str(), "left" | "middle") && count == 1 {
                    let outcome = spawn_blocking(move || {
                        crate::uia::windows_enum::try_invoke_in_window_at_point(
                            hwnd as isize,
                            sx,
                            sy,
                        )
                    })
                    .await
                    .unwrap_or(crate::uia::windows_enum::PointInvokeOutcome::Unavailable);
                    if let Some(sent) = finish_pixel_uia_attempt(outcome, pid, sx, sy)? {
                        return Ok(sent);
                    }
                }
                // UIA completed with a miss or was not applicable. A surface
                // known to drop posted clicks gets one targeted injection.
                crate::input::delivery::would_be_silently_dropped(hwnd, EventKind::MouseClick)
            };
            if inject {
                let occluded_post_fallback = chromium && button == "left" && count == 1;
                let btn_inject = button.clone();
                let inj = spawn_blocking(move || {
                    crate::input::inject_click_screen(hwnd, sx, sy, count, &btn_inject)
                })
                .await
                .map_err(Refusal::task)?;
                match inj {
                    Ok(()) => {
                        return Ok(DeliveryOutcome::sent(
                            ActionTransport::WindowsTargetedInjection,
                            ActualDelivery::Background,
                            format!(
                                "✅ Injected click to pid {pid} at ({sx},{sy}) (background, no \
                                 foreground swap)."
                            ),
                        ));
                    }
                    Err(error) if occluded_post_fallback && is_occluded_injection_error(&error) => {
                    }
                    Err(error) => {
                        return Err(crate::input::delivery::background_injection_error(
                            hwnd,
                            EventKind::MouseClick,
                            &error,
                        ));
                    }
                }
            }

            // Everything else, plain Win32 targets with no invokable UIA element
            // included, takes a posted message without a foreground swap; the
            // caller must verify the resulting state. `sx`, `sy` are screen
            // pixels, so post_click_screen doesn't double-ClientToScreen.
            spawn_blocking(move || crate::input::post_click_screen(hwnd, sx, sy, count, &button))
                .await
                .map_err(Refusal::task)??;
            let message = if chromium {
                format!(
                    "✅ Posted click to Chromium pid {pid} at ({sx},{sy}) (background, no \
                     foreground swap)."
                )
            } else {
                format!("✅ Posted {} to pid {pid}.", click_word(count))
            };
            Ok(DeliveryOutcome::sent(
                ActionTransport::WindowsPostMessage,
                ActualDelivery::Background,
                message,
            ))
        }
    }
}

#[cfg(test)]
mod dialog_button_tests {
    #[test]
    fn only_an_idle_or_disabled_owner_queue_needs_dialog_focus() {
        use super::needs_dialog_focus;
        assert!(needs_dialog_focus(9, Some((9, 11))));
        assert!(needs_dialog_focus(9, Some((0, 0))));
        assert!(!needs_dialog_focus(9, Some((0, 11))));
        assert!(!needs_dialog_focus(9, Some((10, 11))));
        assert!(!needs_dialog_focus(9, None));
    }
}

#[cfg(test)]
mod pixel_uia_attempt_tests {
    use super::finish_pixel_uia_attempt;
    use crate::uia::windows_enum::PointInvokeOutcome;

    #[test]
    fn only_a_completed_miss_permits_another_transport() {
        let finish = |outcome| finish_pixel_uia_attempt(outcome, 7, 3, 4);
        assert!(finish(PointInvokeOutcome::Miss).unwrap().is_none());
        assert!(finish(PointInvokeOutcome::Invoked).unwrap().is_some());
        for (outcome, status) in [
            (PointInvokeOutcome::Busy, "busy"),
            (PointInvokeOutcome::Timeout, "timeout"),
            (PointInvokeOutcome::Unavailable, "unavailable"),
        ] {
            let refusal = finish(outcome).unwrap_err();
            let data = refusal.fields();
            assert_eq!(data["code"], "background_unavailable");
            assert_eq!(data["uia_status"], status);
            assert_eq!(data["effect"], "unverifiable");
            assert_eq!(data["escalation"]["recommended"], "foreground");
            let text = refusal.to_string();
            assert!(text.contains("No fallback input was sent"), "{text}");
        }
    }
}

#[cfg(test)]
mod after_failed_calls_tests {
    use super::{after_failed_calls, background_click, ActionTransport, Refusal};
    use serde_json::json;

    fn refusal(code: &'static str) -> Refusal {
        Refusal::background(code, format!("Refused: {code}."), "r", json!({}))
    }

    #[test]
    fn a_refusal_before_any_pattern_call_reaches_the_caller_unchanged() {
        for sending in [false, true] {
            let carried = after_failed_calls(refusal("app_unresponsive"), &[], 4, sending);
            assert_eq!(carried.to_string(), "Refused: app_unresponsive.");
            assert_eq!(carried.fields(), refusal("app_unresponsive").fields());
        }
    }

    /// Neither the reply nor its fields may offer a retry or claim that
    /// nothing was sent: the failed call may have clicked.
    #[test]
    fn a_refusal_after_a_failed_pattern_call_has_an_unknown_effect() {
        let failed = [
            ActionTransport::WindowsUiaInvoke,
            ActionTransport::WindowsUiaToggle,
        ];
        let mut expected = json!({
            "code": "background_unavailable",
            "reason": "earlier_call_failed",
            "effect": "unverifiable",
            "verified": false,
            "path": "ax",
            "failed_calls": ["WindowsUiaInvoke", "WindowsUiaToggle"],
            "cause_code": "element_disabled",
        });
        for sending in [false, true] {
            let disabled = crate::tools::impl_::element_disabled_refusal(7, "click");
            let carried = after_failed_calls(disabled, &failed, 4, sending);
            assert_eq!(carried.fields(), &expected);
            let text = carried.to_string();
            assert!(text.contains("The click effect is unknown"), "{text}");
            assert!(!text.contains("Nothing was sent"), "{text}");
        }
        expected.as_object_mut().unwrap().remove("cause_code");
        let lost = after_failed_calls(Refusal::failed("lost"), &failed, 4, true);
        assert_eq!(lost.fields(), &expected);
        assert!(lost.to_string().contains("(send error)"));
    }

    /// Point-free recording requires an empty fallback journal.
    #[test]
    fn a_click_keeps_the_pattern_calls_that_failed_before_it() {
        let (invoke, toggle, posted) = (
            ActionTransport::WindowsUiaInvoke,
            ActionTransport::WindowsUiaToggle,
            ActionTransport::WindowsPostMessage,
        );
        let record = background_click("sent".into(), posted, &[invoke, toggle]).record;
        assert_eq!(record.transport, posted);
        let attempts: Vec<_> = record.attempts.iter().map(|a| a.transport).collect();
        assert_eq!(attempts, [invoke, toggle]);
        let steps: Vec<_> = record.fallbacks.iter().map(|f| (f.from, f.to)).collect();
        assert_eq!(steps, [(invoke, toggle), (toggle, posted)]);

        let record = background_click("sent".into(), invoke, &[]).record;
        assert!(record.attempts.is_empty() && record.fallbacks.is_empty());
    }
}

#[cfg(test)]
mod explicit_action_tests {
    use super::{
        action_needs_uia, click_uses_patterns, explicit_action_pattern, ElementClickPattern::*,
    };

    #[test]
    fn each_explicit_action_runs_its_own_pattern() {
        for (action, expected) in [
            ("select", Some(SelectionItem)),
            ("expand", Some(ExpandCollapse)),
            ("collapse", Some(Collapse)),
            ("invoke", None),
            ("", None),
        ] {
            assert_eq!(explicit_action_pattern(action, true), expected, "{action}");
        }
    }

    #[test]
    fn a_select_that_is_not_a_plain_click_stays_real_input() {
        assert_eq!(explicit_action_pattern("select", false), None);
        assert!(!action_needs_uia("select", false));
        assert!(action_needs_uia("select", true));
        assert!(action_needs_uia("collapse", false));
        assert!(!action_needs_uia("expand", true));
        assert!(!click_uses_patterns("select", "middle", 1, false));
        assert!(click_uses_patterns("select", "left", 1, true));
        assert!(click_uses_patterns("", "middle", 1, false));
        assert!(!click_uses_patterns("", "left", 2, false));
        assert!(!click_uses_patterns("", "right", 1, false));
    }
}

#[cfg(test)]
mod element_click_pattern_order_tests {
    use super::{element_click_pattern_order, ElementClickPattern::*};
    use windows::Win32::UI::Accessibility::{
        UIA_ButtonControlTypeId, UIA_CheckBoxControlTypeId, UIA_ListItemControlTypeId,
        UIA_RadioButtonControlTypeId, UIA_TabItemControlTypeId, UIA_TreeItemControlTypeId,
    };

    #[test]
    fn item_clicks_select_before_invoking() {
        for item in [
            UIA_ListItemControlTypeId,
            UIA_TreeItemControlTypeId,
            UIA_TabItemControlTypeId,
        ] {
            assert_eq!(
                element_click_pattern_order(item),
                [SelectionItem, Invoke, Toggle, ExpandCollapse]
            );
        }
        for control in [
            UIA_ButtonControlTypeId,
            UIA_CheckBoxControlTypeId,
            UIA_RadioButtonControlTypeId,
        ] {
            assert_eq!(
                element_click_pattern_order(control),
                [Invoke, Toggle, SelectionItem, ExpandCollapse]
            );
        }
    }
}

#[cfg(test)]
mod capture_admission_refusal_tests {
    use super::capture_admission_refusal;
    use cua_driver_core::capture_runtime::{
        CaptureActionError, CaptureLookupError, CAPTURE_SESSION_HINT,
    };

    #[test]
    fn session_explained_misses_carry_the_session_hint() {
        let refusal = capture_admission_refusal(anyhow::Error::new(CaptureActionError::Lookup(
            CaptureLookupError::GenerationMismatch,
        )));
        let data = refusal.fields();
        assert_eq!(data["code"], "capture_generation_mismatch");
        assert_eq!(data["effect"], "refused");
        assert_eq!(data["hint"], CAPTURE_SESSION_HINT);

        let refusal = capture_admission_refusal(anyhow::Error::new(
            CaptureActionError::NativeActionFrameMismatch,
        ));
        let data = refusal.fields();
        assert_eq!(data["code"], "capture_frame_mismatch");
        assert!(data.get("hint").is_none());
    }
}
