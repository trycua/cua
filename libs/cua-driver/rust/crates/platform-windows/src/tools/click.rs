// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_contract::ClickButton;
use cua_driver_core::{
    action_record::ActionTransport,
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_legacy_click_input,
};
use serde_json::{json, Value};
use std::sync::Arc;
use windows::Win32::UI::Accessibility::{UIA_ButtonControlTypeId, UIA_CONTROLTYPE_ID};

use crate::uia::snapshot::RetainedElement;

use super::gesture_focus::GestureFocus;
use super::impl_::{
    app_unresponsive_refusal, bitmap_to_screen, element_target_rect, is_windowless_desktop_action,
    minimized_element_refusal, overlay_glide_to, overlay_glide_to_target, pin_overlay_above,
    prepare_pixel_click, resolve_cursor_key, resolve_onscreen_point_with_scroll, screenshot_scale,
    winui3_background_gesture, ToolState,
};

fn structured_code(result: &ToolResult) -> Option<String> {
    result
        .structured_content
        .as_ref()
        .and_then(|structured| structured["code"].as_str())
        .map(str::to_owned)
}

fn unknown_effect_after_failed_calls(
    failed_calls: &[ActionTransport],
    cause_code: Option<&str>,
    message: impl FnOnce(&str) -> String,
) -> ToolResult {
    let failed: Vec<String> = failed_calls
        .iter()
        .map(|call| format!("{call:?}"))
        .collect();
    let mut structured = json!({
        "code": "background_unavailable",
        "reason": "earlier_call_failed",
        "effect": "unverifiable",
        "verified": false,
        "path": "ax",
        "failed_calls": failed,
    });
    if let Some(cause) = cause_code {
        structured["cause_code"] = json!(cause);
    }
    ToolResult::error(message(&failed.join(", "))).with_structured(structured)
}

fn background_click_refusal(
    refusal: ToolResult,
    failed_calls: &[ActionTransport],
    idx: usize,
) -> Box<ToolResult> {
    if failed_calls.is_empty() {
        return Box::new(refusal);
    }
    let cause = structured_code(&refusal);
    let shown = cause.as_deref().unwrap_or("refusal");
    Box::new(unknown_effect_after_failed_calls(
        failed_calls,
        cause.as_deref(),
        |failed| {
            format!(
                "Element [{idx}] was refused ({shown}) after an earlier pattern call failed \
                 ({failed}). No fallback input was sent. The click effect is unknown; read the \
                 window and check the target before another action."
            )
        },
    ))
}

fn background_send_failure(
    reply: ToolResult,
    failed_calls: &[ActionTransport],
    idx: usize,
) -> ToolResult {
    if failed_calls.is_empty() {
        return reply;
    }
    let cause = structured_code(&reply);
    let shown = cause.as_deref().unwrap_or("send error");
    unknown_effect_after_failed_calls(failed_calls, cause.as_deref(), |failed| {
        format!(
            "Element [{idx}]'s fallback click did not complete ({shown}) after an earlier \
             pattern call failed ({failed}). The click effect is unknown; read the window and \
             check the target before another action."
        )
    })
}

fn capture_admission_refusal(error: anyhow::Error) -> ToolResult {
    let code = cua_driver_core::capture_runtime::admission_error_code(&error);
    let hint = cua_driver_core::capture_runtime::admission_session_hint(&error);
    let mut structured = json!({
        "code": code,
        "effect": "refused",
        "detail": error.to_string(),
    });
    let message = match hint {
        Some(hint) => {
            structured["hint"] = json!(hint);
            format!("Capture-bound click refused: {error}. {hint}")
        }
        None => format!("Capture-bound click refused: {error}"),
    };
    ToolResult::error(message).with_structured(structured)
}

// ── click ─────────────────────────────────────────────────────────────────────

fn posted_pixel_click_result(pid: u32, click_word: &str) -> ToolResult {
    ToolResult::text(format!("✅ Posted {click_word} to pid {pid}.")).with_structured(json!({
        "path": "post_message",
        "verified": false,
        "effect": "unverifiable"
    }))
}

/// Only a completed miss permits another transport. A provider may finish an
/// activation after the deadline, so errors must not replay the click.
fn finish_pixel_uia_attempt(
    outcome: crate::uia::windows_enum::PointInvokeOutcome,
    pid: u32,
    sx: i32,
    sy: i32,
) -> Option<ToolResult> {
    use crate::uia::windows_enum::PointInvokeOutcome;
    let status = match outcome {
        PointInvokeOutcome::Miss => return None,
        PointInvokeOutcome::Invoked => {
            return Some(
                ToolResult::text(format!(
                    "✅ Performed UIA Invoke at ({sx},{sy}) for pid {pid}."
                ))
                .with_structured(json!({
                    "path": "ax", "verified": false, "effect": "unverifiable"
                })),
            );
        }
        PointInvokeOutcome::Busy => "busy",
        PointInvokeOutcome::Timeout => "timeout",
        PointInvokeOutcome::Unavailable => "unavailable",
    };
    Some(cua_driver_core::delivery::background_unavailable_result(
        format!(
            "UIA pixel click {status} for pid {pid}. No fallback input was sent. \
         The click effect is unknown; inspect the target state before another action. \
         If the provider does not recover, retry this action with delivery_mode:\"foreground\"."
        ),
        "background_unavailable",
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
            let button = if dialog && kind == UIA_ButtonControlTypeId {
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
    let end = Instant::now() + Duration::from_millis(150);
    while Instant::now() < end {
        if !eligible() {
            break;
        }
        if gui_thread_active_and_focus(dialog) == Some((dialog, button)) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    anyhow::bail!("the dialog did not select the requested button")
}

fn needs_dialog_focus(owner: u64, state: Option<(u64, u64)>) -> bool {
    matches!(state, Some((0, 0))) || state.is_some_and(|(active, _)| active == owner)
}

fn dialog_button_unavailable(reason: &str) -> ToolResult {
    cua_driver_core::delivery::background_unavailable_result(
        format!("Could not prepare the background dialog button: {reason}. No click was sent."),
        "background_unavailable",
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
) -> anyhow::Result<Option<BackgroundElementClick>> {
    use windows::Win32::UI::Accessibility::{
        IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern,
        IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern, UIA_ExpandCollapsePatternId,
        UIA_InvokePatternId, UIA_SelectionItemPatternId, UIA_TogglePatternId,
    };
    type Attempt = fn(RetainedElement, u64) -> ElementPatternAction;
    let attempts: [(&str, ActionTransport, Attempt); 4] = [
        (
            "Invoke",
            ActionTransport::WindowsUiaInvoke,
            |element, hwnd| {
                element_pattern_action::<IUIAutomationInvokePattern>(
                    element,
                    hwnd,
                    UIA_InvokePatternId,
                    |p| unsafe { p.Invoke() },
                )
            },
        ),
        (
            "Toggle",
            ActionTransport::WindowsUiaToggle,
            |element, hwnd| {
                element_pattern_action::<IUIAutomationTogglePattern>(
                    element,
                    hwnd,
                    UIA_TogglePatternId,
                    |p| unsafe { p.Toggle() },
                )
            },
        ),
        (
            "SelectionItem.Select",
            ActionTransport::WindowsUiaSelection,
            |element, hwnd| {
                element_pattern_action::<IUIAutomationSelectionItemPattern>(
                    element,
                    hwnd,
                    UIA_SelectionItemPatternId,
                    |p| unsafe { p.Select() },
                )
            },
        ),
        (
            "ExpandCollapse.Expand",
            ActionTransport::WindowsUiaExpandCollapse,
            |element, hwnd| {
                element_pattern_action::<IUIAutomationExpandCollapsePattern>(
                    element,
                    hwnd,
                    UIA_ExpandCollapsePatternId,
                    |p| unsafe { p.Expand() },
                )
            },
        ),
    ];
    let timeout_secs = crate::uia::windows_enum::PATTERN_ACTION_TIMEOUT.as_secs();
    let Some((control_type, button)) = click_control_info(element.clone(), dialog_pid.is_some())
    else {
        return Ok(Some(BackgroundElementClick::Refused(Box::new(
            app_unresponsive_refusal(format!(
                "UIA provider for [{idx}] did not report its control type within \
                 {timeout_secs}s; nothing was sent."
            )),
        ))));
    };
    if let Some((pid, target)) = dialog_pid.zip(button) {
        if let Err(error) = prepare_dialog_button(element, hwnd, pid, target) {
            return Ok(Some(BackgroundElementClick::DialogUnavailable(
                error.to_string(),
            )));
        }
    }
    for pattern in element_click_pattern_order(control_type) {
        let (name, transport, attempt) = attempts[pattern as usize];
        let message = match attempt(element.clone(), hwnd) {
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
                return Ok(Some(BackgroundElementClick::Refused(
                    background_click_refusal(refusal, failed_calls, idx),
                )));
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
        return Ok(Some(BackgroundElementClick::Semantic {
            message,
            transport,
            failed_calls: std::mem::take(failed_calls),
        }));
    }
    Ok(None)
}

enum BackgroundElementClick {
    DialogUnavailable(String),
    Semantic {
        message: String,
        transport: ActionTransport,
        failed_calls: Vec<ActionTransport>,
    },
    Inject {
        x: i32,
        y: i32,
        failed_calls: Vec<ActionTransport>,
    },
    Post {
        x: i32,
        y: i32,
        failed_calls: Vec<ActionTransport>,
    },
    Refused(Box<ToolResult>),
}

/// Discriminants index `click_element_patterns`' attempts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ElementClickPattern {
    Invoke = 0,
    Toggle,
    SelectionItem,
    ExpandCollapse,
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

fn background_element_click_result(
    message: String,
    transport: ActionTransport,
    failed_calls: Vec<ActionTransport>,
) -> ToolResult {
    use cua_driver_core::action_record::{
        ActionAttempt, ActionEffect, ActionExecutionRecord, ActionFallback, ActualDelivery,
        RequestedDelivery,
    };
    let path = match transport {
        ActionTransport::WindowsTargetedInjection => "pixel",
        ActionTransport::WindowsPostMessage => "post_message",
        _ => "ax",
    };
    let mut record = ActionExecutionRecord::new(
        ActionEffect::Unverifiable,
        transport,
        RequestedDelivery::Background,
    );
    record.actual_delivery = Some(ActualDelivery::Background);
    for (index, attempted) in failed_calls.iter().copied().enumerate() {
        record.attempts.push(ActionAttempt {
            transport: attempted,
            delivery: ActualDelivery::Background,
            detail: Some("UIA provider action returned an error".into()),
        });
        record.fallbacks.push(ActionFallback {
            from: attempted,
            to: failed_calls.get(index + 1).copied().unwrap_or(transport),
            reason: "Previous UIA provider action failed".into(),
        });
    }
    ToolResult::text(message)
        .with_structured(json!({ "path": path, "verified": false, "effect": "unverifiable" }))
        .with_action_record(record)
}

pub struct ClickTool {
    pub(crate) state: Arc<ToolState>,
}

static CLICK_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[async_trait]
impl Tool for ClickTool {
    fn def(&self) -> &ToolDef {
        CLICK_DEF.get_or_init(|| ToolDef {
            name: "click".into(),
            // Description matches Swift `ClickTool.swift` semantics (left-click
            // primitive with two addressing modes — element_token via UIA, or
            // window-local pixel coords via PostMessage).  Windows-only schema
            // extras (`button`; `action` limited to "expand"; no
            // `debug_image_out`) apply here.
            description: "Left-click against a target pid. **Prefer `element_token` over \
                pixel coordinates** — element_token works on backgrounded / minimized / \
                hidden / off-desktop windows, surfaces a stable handle that survives \
                rebuilds, and tells you what you're clicking via the cached element's \
                role + label. Reach for `x, y` only when the target is a canvas / video / \
                WebGL / custom-drawn surface that doesn't appear in the UIA tree.\n\n\
                Two addressing modes:\n\n\
                - `element_token` (from the last `get_window_state` snapshot \
                of that window) — performs the UIA Invoke pattern on the cached element via \
                PostMessage. No cursor move, no focus steal. Requires a prior \
                `get_window_state(pid, window_id)` in this turn; the token is stale once \
                the next snapshot of the same window replaces it.\n\n\
                - `x`, `y` (window-local screenshot pixels, top-left origin of the PNG \
                returned by `get_window_state`). On `delivery_mode:\"background\"` (the \
                default), cua-driver FIRST does a UIA hit-test at the resolved \
                screen position: if the deepest invokable element under that point exposes \
                `InvokePattern`, it's invoked through the accessibility channel — same \
                background-safe path as the `element_token` mode, no foreground swap, no \
                visible flash. **This makes pixel clicks on UWP / WinUI3 / Win11 packaged \
                apps work flash-free out of the box** — agents should default to \
                `delivery_mode:\"background\"` even on XAML hosts whose CoreInput dispatcher \
                drops raw PostMessage. The PostMessage(WM_LBUTTONDOWN/UP) fallback only \
                runs when the UIA hit-test misses (canvas / video / WebGL / custom-drawn \
                surfaces with no UIA peer), and on those targets `delivery_mode:\"background\"` \
                returns a structured `background_unavailable` error if PostMessage is \
                known to drop too — at which point you switch to `delivery_mode:\"foreground\"`. \
                **Always try the default `background` click first and let that error be \
                your signal — do NOT pass `foreground` preemptively because the target \
                'looks like' GTK/Chromium/etc. The driver decides when background is \
                impossible; a guessed foreground click needlessly steals the user's focus.** \
                `count: 2` posts two down/up pairs for a double-click. Pixel clicks need \
                a visible on-screen window to anchor the coordinate conversion (errors \
                with `pid X has no on-screen window` otherwise).\n\n\
                Exactly one of `element_token` or (`x` AND `y`) must be provided. \
                `pid` is required for window scope and omitted for desktop scope. After a `zoom` call, \
                pass `from_zoom=true` to auto-translate zoom-image coords back to \
                full-window space.\n\n\
                Windows-only convenience: `button: \"left\"|\"right\"|\"middle\"` switches \
                the mouse button (Swift exposes right-click as a separate `right_click` \
                tool). `action: \"expand\"` on an `element_token` opens the element \
                through UIA ExpandCollapsePattern (the dropdown half of an MSAA split \
                button); other actions use the default invoke. `debug_image_out` isn't \
                supported yet.".into(),
            input_schema: json!({
                "type":"object","properties":{
                    "session": cua_driver_core::tool_schema::session_schema(),
                    "pid":{"type":"integer","description":"Target process ID for window scope. Optional with element_token (the token carries the pid). Omit with scope=desktop for screen-absolute coordinates from get_desktop_state."},
                    "window_id":{"type":"integer","description":"HWND of the target window. Omit when element_token is supplied (the token carries it)."},
                    "element_token": cua_driver_core::tool_schema::element_token_schema(),
                    "action":{"type":"string","description":"Accessibility action for an element_token target. \"expand\" opens the element through UIA ExpandCollapsePattern, or clicks the dropdown half of an MSAA split button. Omit for the default invoke."},
                    "capture_id":{"type":"string","minLength":1,"description":"Optional ID from get_window_state or get_desktop_state. When present, x and y are admitted against that exact capture and the ID is consumed before native dispatch."},
                    "x":{"type":"number","description":"X in window-local screenshot pixels — same space as the PNG get_window_state returns. Must be provided together with y."},
                    "y":{"type":"number","description":"Y in window-local screenshot pixels. Must be provided together with x."},
                    "button": cua_driver_core::tool_schema::button_schema(),
                    "count":{"type":"integer","minimum":1,"maximum":3,"description":"Click count — 1 (single), 2 (double), 3 (triple). Default 1."},
                    "modifier": cua_driver_core::tool_schema::modifier_schema(),
                    "from_zoom":{"type":"boolean","description":"When true, x and y are pixel coordinates in the last `zoom` image for this pid. The driver maps them back to window coords."},
                    "scope":{"type":"string","enum":["window","desktop"],"default":"window","description":"Coordinate frame (default \"window\"). Pass \"desktop\" with x,y and no pid/window_id for a screen-absolute click in get_desktop_state coordinates."},
                    "delivery_mode": crate::input::delivery::delivery_mode_schema()
                },"additionalProperties":false
            }),
            read_only: false, destructive: true, idempotent: false, open_world: true,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use crate::input::delivery::{DeliveryMode, EventKind};
        use crate::uia::snapshot::SnapshotKind;
        use cua_driver_core::tool_args::ArgsExt;
        let cursor_key = resolve_cursor_key(&args);

        // ── Window-less screen-absolute branch (desktop target) ───────────────
        // When the caller gives x,y with NO pid/window_id, treat x,y as TRUE
        // SCREEN pixels. The core registry has already enforced the session's
        // effective capture scope; this local check validates the action form.
        let has_pid = args.get("pid").map(|v| !v.is_null()).unwrap_or(false);
        let has_window_id = args.get("window_id").map(|v| !v.is_null()).unwrap_or(false);
        let has_xy = args.get("x").map(|v| v.is_number()).unwrap_or(false)
            && args.get("y").map(|v| v.is_number()).unwrap_or(false);
        if !has_pid && !has_window_id && has_xy {
            if !is_windowless_desktop_action(&args) {
                return ToolResult::error(
                    "click: x,y given with no pid/window_id requires scope=\"desktop\"; \
                     use get_desktop_state to pick coordinates, or pass a pid/window_id.",
                )
                .with_structured(json!({
                    "code": "desktop_coordinate_scope_required",
                    "suggestion": "pass scope=desktop",
                }));
            }
            let input = match parse_legacy_click_input(&args) {
                Ok(input) => input,
                Err(result) => return result,
            };
            let button = input
                .button
                .unwrap_or(ClickButton::Left)
                .as_str()
                .to_owned();
            let count = input.count.unwrap_or(1) as usize;
            if count == 0 {
                return ToolResult::error("click.count must be at least 1.")
                    .with_structured(json!({ "code": "invalid_arguments" }));
            }
            let modifiers: Vec<String> = args.str_array("modifier");
            let capture_point = match self.state.capture_bridge.as_ref() {
                Some(bridge) => match bridge.admit_click(
                    &args,
                    crate::capture_admission::WindowsCaptureTarget::PrimaryDesktop,
                    input.x,
                    input.y,
                ) {
                    Ok(point) => point,
                    Err(error) => return capture_admission_refusal(error),
                },
                None if args.get("capture_id").is_some() => {
                    return capture_admission_refusal(anyhow::anyhow!(
                        "capture service is unavailable"
                    ))
                }
                None => None,
            };
            let (sx, sy) = match capture_point {
                Some((action_x, action_y)) => {
                    match crate::capture_admission::round_action_point(action_x, action_y) {
                        Ok(point) => point,
                        Err(error) => return capture_admission_refusal(error),
                    }
                }
                None => (input.x as i32, input.y as i32),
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
                    return ToolResult::error(format!("No window under screen point ({sx},{sy})."));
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
            overlay_glide_to(&cursor_key, sx as f64, sy as f64).await;
            crate::overlay::send_command(
                cursor_key.clone(),
                cursor_overlay::OverlayCommand::ClickPulse {
                    x: sx as f64,
                    y: sy as f64,
                },
            );

            // Click the HWND that owned the pixel before the driver overlay
            // moved there. The active SendInput path performs the foreground
            // swap and UIPI checks needed for Chromium and retained-mode apps.
            let send_result = tokio::task::spawn_blocking(move || -> anyhow::Result<u64> {
                let mod_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                crate::input::send_click_synthesized_desktop_mods(
                    hwnd_u, sx, sy, count, &button, &mod_refs,
                )?;
                Ok(hwnd_u)
            })
            .await;
            return match send_result {
                Ok(Ok(hwnd_u)) => {
                    let click_word = match count {
                        2 => "double-click",
                        3 => "triple-click",
                        _ => "click",
                    };
                    let note = if crate::win32::window_closed_or_hidden(hwnd_u) {
                        " The window closed or hid."
                    } else {
                        ""
                    };
                    ToolResult::text(format!(
                        "✅ Sent {click_word} via SendInput at screen ({sx},{sy}) on HWND 0x{hwnd_u:x} (desktop scope).{note}"
                    ))
                    // SendInput dispatched but is not driver-verifiable (no read-back).
                    .with_structured(json!({ "path": "pixel", "verified": false, "effect": "unverifiable" }))
                }
                Ok(Err(e)) => ToolResult::error(e.to_string()),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }

        let pid = match args.require_u32("pid") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let resolved = match self.state.snapshots.resolve(pid as i32, &args) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let (elem_idx, hwnd_opt, admitted) = resolved.into_parts(args.opt_u64("window_id"));
        if let Some(refusal) = super::impl_::refuse_if_disabled(pid, &admitted, "click").await {
            return refusal;
        }
        let x = args.opt_f64("x");
        let y = args.opt_f64("y");
        // Surface 5: explicit rejection of unknown buttons so a typo doesn't fall
        // through to the SendInput `_ => MOUSEEVENTF_LEFTDOWN/UP` default and
        // silently emit a left-click. Empty / missing keeps back-compat.
        let button_raw = args.str_or("button", "left").to_lowercase();
        if !matches!(button_raw.as_str(), "" | "left" | "right" | "middle") {
            return ToolResult::error(format!(
                "click: unknown button \"{button_raw}\" — expected one of left, right, middle."
            ));
        }
        let button = if button_raw.is_empty() {
            "left".to_string()
        } else {
            button_raw
        };
        let count = args.u64_or("count", 1) as usize;
        // macOS click `modifier` surface: held keys (cmd/shift/option/ctrl). Only
        // the SendInput rung (delivery_mode:"foreground" pixel tap, and the
        // window-less desktop-scope click above) can hold them; the background
        // UIA-Invoke / PostMessage rungs have no keyboard state to carry them, so
        // a modifier passed to a background click is necessarily ignored there.
        let modifiers: Vec<String> = args.str_array("modifier");
        let delivery = DeliveryMode::from_args(&args);
        if !modifiers.is_empty() && delivery != DeliveryMode::Foreground {
            return ToolResult::error(
                "click modifiers require delivery_mode:\"foreground\" on Windows; UIA and \
                 PostMessage cannot carry live modifier-key state",
            )
            .with_structured(json!({
                "code": "background_unavailable",
                "effect": "refused",
                "escalation": {
                    "recommended": "foreground",
                    "reason": "Windows modifier clicks require SendInput so the target observes live modifier state"
                }
            }));
        }
        // Optional `action` arg picks among the actions exposed in the
        // accessibility tree. Today this only changes behavior for MSAA
        // BUTTONDROPDOWN: `"expand"` clicks the right-edge (dropdown arrow
        // half) instead of the center (press half). Defaults to first
        // action in the element's `actions=[...]` list, which preserves
        // existing semantics for UIA elements.
        let action_req = args
            .get("action")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        // Resolve HWND: explicit, or auto from pid.
        let hwnd = match hwnd_opt {
            Some(h) => h,
            None => {
                let windows = tokio::task::spawn_blocking({
                    let admitted = admitted.clone();
                    move || {
                        let _admission = &admitted;
                        crate::win32::list_windows_via_win32(Some(pid))
                    }
                })
                .await
                .unwrap_or_default();
                match windows.first() {
                    Some(w) => w.hwnd,
                    None => {
                        return ToolResult::error(format!(
                            "No windows found for pid {pid}. Provide window_id."
                        ))
                    }
                }
            }
        };
        let capture_point = if args.get("capture_id").is_some() {
            if elem_idx.is_some()
                || x.is_none()
                || y.is_none()
                || hwnd_opt.is_none()
                || args.get("from_zoom").and_then(Value::as_bool) == Some(true)
            {
                return capture_admission_refusal(anyhow::anyhow!(
                    "capture_id requires x, y, and an exact window_id; element and zoom coordinates are not capture-bound"
                ));
            }
            let Some(bridge) = &self.state.capture_bridge else {
                return capture_admission_refusal(anyhow::anyhow!(
                    "capture service is unavailable"
                ));
            };
            match bridge.admit_click(
                &args,
                crate::capture_admission::WindowsCaptureTarget::Window {
                    pid,
                    window_id: hwnd,
                },
                x.unwrap(),
                y.unwrap(),
            ) {
                Ok(Some(point)) => Some(point),
                Ok(None) => unreachable!("capture_id was present"),
                Err(error) => return capture_admission_refusal(error),
            }
        } else {
            None
        };

        // Arm this only after capture admission so stale or mismatched IDs have
        // no native side effect before the click is refused.
        let _noact =
            match super::impl_::background_guard(hwnd_opt, delivery != DeliveryMode::Foreground)
                .await
            {
                Ok(guard) => guard,
                Err(refusal) => return refusal,
            };

        if let Some(idx) = elem_idx {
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
            if let Some((SnapshotKind::Msaa, role)) = admitted
                .as_ref()
                .map(|element| (element.kind, element.msaa_role))
            {
                const ROLE_BUTTONDROPDOWN: i32 = 0x38;
                const ROLE_BUTTONMENU: i32 = 0x39;
                const ROLE_BUTTONDROPDOWNGRID: i32 = 0x3A;
                const ROLE_SPLITBUTTON: i32 = 0x3E;
                let want_expand = action_req.as_deref() == Some("expand");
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
                    match admitted.as_ref().and_then(|element| element.rect) {
                        Some((_l, t, r, b)) => {
                            // Right-edge of the SplitButton — the dropdown
                            // arrow half. -4 puts the click safely inside
                            // the arrow region for the typical ~12-16 px
                            // arrow width VCL uses.
                            (r - 4, (t + b) / 2)
                        }
                        None => {
                            return ToolResult::error(format!(
                                "MSAA element [{idx}] has no cached rect — \
                                 cannot dispatch action:\"expand\". Re-run \
                                 get_window_state to refresh the cache."
                            ));
                        }
                    }
                } else if want_expand && !is_dropdown_role {
                    return ToolResult::error(format!(
                        "action:\"expand\" requested for MSAA element [{idx}] \
                         but its role ({role:?}) is not a dropdown button. \
                         Use action:\"invoke\" or omit the action arg."
                    ));
                } else {
                    match admitted.as_ref().map(|element| element.center) {
                        Some(v) => v,
                        None => {
                            return ToolResult::error(format!(
                                "MSAA element [{idx}] not in cache for hwnd={hwnd}. \
                             Call get_window_state first."
                            ))
                        }
                    }
                };
                if admitted
                    .as_ref()
                    .is_some_and(|element| element.read_while_minimized)
                {
                    if let Err(refusal) =
                        resolve_onscreen_point_with_scroll(&admitted, hwnd, idx, tx, ty, "clicking")
                    {
                        return refusal;
                    }
                }
                pin_overlay_above(&cursor_key, hwnd);
                overlay_glide_to_target(
                    &cursor_key,
                    tx as f64,
                    ty as f64,
                    element_target_rect(admitted.as_ref(), (0, 0)),
                )
                .await;
                if let Some(refusal) =
                    super::impl_::refuse_blocked_window(pid, hwnd, admitted.as_ref(), "click")
                {
                    return refusal;
                }
                crate::overlay::send_command(
                    cursor_key.clone(),
                    cursor_overlay::OverlayCommand::ClickPulse {
                        x: tx as f64,
                        y: ty as f64,
                    },
                );
                let btn_fg = button.clone();
                let focus = GestureFocus::capture(hwnd, pid);
                let mods_owned = modifiers.clone();
                let activate = delivery == DeliveryMode::Foreground;
                let send_result = tokio::task::spawn_blocking({
                    let admitted = admitted.clone();
                    move || {
                        let _admission = &admitted;
                        let mod_refs: Vec<&str> = mods_owned.iter().map(String::as_str).collect();
                        if activate {
                            crate::input::send_click_synthesized_active_mods(
                                hwnd, tx, ty, count, &btn_fg, &mod_refs,
                            )
                        } else {
                            crate::input::send_click_synthesized_mods(
                                hwnd, tx, ty, count, &btn_fg, &mod_refs,
                            )
                        }
                    }
                })
                .await;
                focus.restore_after_gesture();
                let half = if want_expand { "dropdown" } else { "press" };
                return match send_result {
                    Ok(Ok(())) => ToolResult::text(format!(
                        "✅ Performed SendInput click on MSAA [{idx}] {half} half at ({tx},{ty})."
                    ))
                    .with_structured(
                        json!({ "path": "msaa", "verified": false, "effect": "unverifiable" }),
                    ),
                    Ok(Err(e)) => ToolResult::error(e.to_string()),
                    Err(e) => ToolResult::error(format!("Task error: {e}")),
                };
            }

            // UIA path: get cached center (no COM call needed — captured at walk time).
            let (cx, cy) = match admitted.as_ref().map(|element| element.center) {
                Some(v) => v,
                None => {
                    return ToolResult::error(format!(
                        "Element {idx} not in cache for hwnd={hwnd}. Call get_window_state first."
                    ))
                }
            };
            // NB: the off-screen guard is applied per-delivery-path below (the
            // foreground SendInput tap and the background coordinate injection),
            // NOT here — a background UIA Invoke fires the element's handler
            // regardless of whether the element is scrolled into view, so a broad
            // guard would wrongly block legitimate actions like opening a modal
            // from an off-screen button.
            // Step 2: pin overlay to target window, then animate to screen coords.
            pin_overlay_above(&cursor_key, hwnd);
            overlay_glide_to_target(
                &cursor_key,
                cx as f64,
                cy as f64,
                element_target_rect(admitted.as_ref(), (0, 0)),
            )
            .await;
            if let Some(refusal) =
                super::impl_::refuse_blocked_window(pid, hwnd, admitted.as_ref(), "click")
            {
                return refusal;
            }
            // Step 3: click pulse + actual click.
            crate::overlay::send_command(
                cursor_key.clone(),
                cursor_overlay::OverlayCommand::ClickPulse {
                    x: cx as f64,
                    y: cy as f64,
                },
            );
            let btn = button.clone();

            // An explicit accessibility action is a semantic request, not a
            // pixel gesture hint. Route expand through ExpandCollapsePattern
            // even when foreground delivery was allowed; this reliably opens
            // WPF/WinUI menus and tree nodes whose visual click target is
            // transient or scroll-adjusted.
            if action_req.as_deref() == Some("expand") {
                let expand = tokio::task::spawn_blocking({
                    let admitted = admitted.clone();
                    move || -> anyhow::Result<()> {
                        let _admission = &admitted;
                        use windows::core::Interface;
                        use windows::Win32::UI::Accessibility::{
                            IUIAutomationElement, IUIAutomationExpandCollapsePattern,
                            UIA_ExpandCollapsePatternId,
                        };

                        let retained = admitted.as_ref().ok_or_else(|| {
                            anyhow::anyhow!("element [{idx}] is not in the UIA cache")
                        })?;
                        if !retained.is_uia() {
                            anyhow::bail!("element [{idx}] is not a UIA element");
                        }
                        let element = std::mem::ManuallyDrop::new(unsafe {
                            IUIAutomationElement::from_raw(retained.as_ptr() as *mut _)
                        });
                        let pattern = unsafe {
                            element
                                .GetCurrentPattern(UIA_ExpandCollapsePatternId)
                                .and_then(|value| {
                                    value.cast::<IUIAutomationExpandCollapsePattern>()
                                })
                        }
                        .map_err(|error| {
                            anyhow::anyhow!("ExpandCollapsePattern unavailable: {error}")
                        })?;
                        let result =
                            crate::uia::fg_bypass::run_with_uwp_bypass(hwnd as isize, || unsafe {
                                pattern.Expand()
                            });
                        result.map_err(|error| {
                            anyhow::anyhow!("ExpandCollapse.Expand failed: {error}")
                        })
                    }
                })
                .await;
                return match expand {
                    Ok(Ok(())) => ToolResult::text(format!(
                        "✅ Expanded UIA element [{idx}] via ExpandCollapsePattern."
                    ))
                    .with_structured(json!({ "path": "uia_expand_collapse", "verified": false, "effect": "unverifiable" })),
                    Ok(Err(error)) => ToolResult::error(error.to_string()),
                    Err(error) => ToolResult::error(format!("Task error: {error}")),
                };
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
                let scrolled =
                    admitted
                        .as_ref()
                        .filter(|_| !modifiers.is_empty())
                        .map(|retained| {
                            crate::uia::windows_enum::scroll_into_view_bounded(hwnd, retained)
                        });
                let (cx, cy) = match scrolled {
                    Some(Err(())) => {
                        return app_unresponsive_refusal(format!(
                            "Element [{idx}] did not answer whether it scrolled into view within \
                             4 s (its app took longer, or has not returned an earlier UI \
                             Automation call), so a foreground click was refused before any \
                             input. Retry once the app responds."
                        ));
                    }
                    Some(Ok(Some(point))) => point,
                    _ => (cx, cy),
                };
                let (cx, cy) = match resolve_onscreen_point_with_scroll(
                    &admitted,
                    hwnd,
                    idx,
                    cx,
                    cy,
                    "a foreground click",
                ) {
                    Ok(p) => p,
                    Err(result) => return result,
                };
                if (cx, cy) != recorded_center {
                    crate::recording_hooks::capture_dispatch_click_target(hwnd, pid, cx, cy);
                }
                if let Some(refusal) =
                    super::impl_::refuse_covered_control(hwnd, idx, admitted.as_ref(), cx, cy)
                {
                    return refusal;
                }
                let btn_fg = btn.clone();
                let mods_owned = modifiers.clone();
                let focus = GestureFocus::capture(hwnd, pid);
                let send_result = tokio::task::spawn_blocking({
                    let admitted = admitted.clone();
                    move || {
                        let _admission = &admitted;
                        let mod_refs: Vec<&str> = mods_owned.iter().map(String::as_str).collect();
                        crate::input::send_click_synthesized_active_mods(
                            hwnd, cx, cy, count, &btn_fg, &mod_refs,
                        )
                    }
                })
                .await;
                focus.restore_after_gesture();
                return match send_result {
                    Ok(Ok(())) => ToolResult::text(format!(
                        "✅ Performed SendInput click on [{idx}] at screen ({cx},{cy}) (delivery_mode:foreground)."
                    ))
                    .with_structured(json!({ "path": "pixel", "verified": false, "effect": "unverifiable" })),
                    Ok(Err(e)) => ToolResult::error(e.to_string()),
                    Err(e) => ToolResult::error(format!("Task error: {e}")),
                };
            }
            // UIA and posted-message routes can report success without a
            // user-visible effect on an iconic target. Refuse before any
            // background route selects or dispatches its transport.
            if let Some(result) = minimized_element_refusal(hwnd, idx, cx, cy, "clicking") {
                return result;
            }
            // delivery_mode:"background" on WinUI3 for double / right / middle: single
            // left falls through to the UIA Invoke path below (already drives
            // WinUI3). Double-left lands via a double UIA Invoke; right/middle
            // can't both land and hold the contract → structured error.
            if delivery.is_background() && (count > 1 || btn == "right" || btn == "middle") {
                if let Some(r) =
                    winui3_background_gesture(&admitted, pid, hwnd, Some(idx), count, &btn).await
                {
                    return r;
                }
            }
            // Chromium's UIA Invoke raises a fully occluded renderer, while a
            // targeted PostMessage left click reaches the renderer without
            // changing foreground, z-order, or the real cursor. Keep AX for
            // target resolution and use the posted-message transport only for
            // the empirically verified single-left-click shape.
            if delivery.is_background()
                && btn == "left"
                && count == 1
                && crate::input::is_chromium_target_window(hwnd)
            {
                // This route posts at the cached center without
                // `resolve_onscreen_point_with_scroll`, so check it here.
                if admitted
                    .as_ref()
                    .is_some_and(|element| element.read_while_minimized)
                {
                    let message = format!(
                        "Element [{idx}] resolves to ({cx},{cy}), which was read while \
                         window 0x{hwnd:x} was minimized. Re-snapshot with get_window_state \
                         before retrying."
                    );
                    return ToolResult::error(message.clone()).with_structured(json!({
                        "status": "refused",
                        "code": "element_not_visible",
                        "effect": "refused",
                        "refusal": {
                            "code": "element_not_visible",
                            "message": message,
                        }
                    }));
                }
                let posted = tokio::task::spawn_blocking({
                    let admitted = admitted.clone();
                    move || {
                        let _admission = &admitted;
                        crate::input::post_click_screen(hwnd, cx, cy, count, &btn)
                    }
                })
                .await;
                return match posted {
                    Ok(Ok(())) => background_element_click_result(
                        format!(
                            "✅ Posted click on Chromium element [{idx}] at screen ({cx},{cy}) \
                         (background, no foreground swap)."
                        ),
                        ActionTransport::WindowsPostMessage,
                        vec![],
                    ),
                    Ok(Err(error)) => ToolResult::error(error.to_string()),
                    Err(error) => ToolResult::error(format!("Task error: {error}")),
                };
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
            let use_uia_invoke = (btn == "left" || btn == "middle") && count == 1;
            let result = tokio::task::spawn_blocking({
                let admitted = admitted.clone();
                move || -> anyhow::Result<BackgroundElementClick> {
                    let _admission = &admitted;
                    let mut failed_calls = Vec::new();
                    // Direct Chromium UIA Invoke can return S_OK without firing a
                    // DOM event while occluded. Try the honest coordinate actuator
                    // first: it lands while visible and reports occlusion without
                    // raising the window when hidden.
                    if delivery.is_background() && crate::input::is_chromium_target_window(hwnd) {
                        let (cx, cy) = match resolve_onscreen_point_with_scroll(
                            &admitted, hwnd, idx, cx, cy, "clicking",
                        ) {
                            Ok(point) => point,
                            Err(refusal) => {
                                return Ok(BackgroundElementClick::Refused(Box::new(refusal)))
                            }
                        };
                        return Ok(BackgroundElementClick::Inject {
                            x: cx,
                            y: cy,
                            failed_calls,
                        });
                    }
                    if use_uia_invoke {
                        if let Some(element) = admitted.as_ref() {
                            let dialog_pid = (delivery.is_background()
                                && btn == "left"
                                && crate::input::delivery::read_class_name(hwnd) == "#32770")
                                .then_some(pid);
                            if let Some(done) = click_element_patterns(
                                element,
                                hwnd,
                                idx,
                                (cx, cy),
                                dialog_pid,
                                &mut failed_calls,
                            )? {
                                return Ok(done);
                            }
                        }
                    }
                    if delivery.is_background()
                        && crate::input::delivery::would_be_silently_dropped(
                            hwnd,
                            EventKind::MouseClick,
                        )
                    {
                        let (cx, cy) = match resolve_onscreen_point_with_scroll(
                            &admitted, hwnd, idx, cx, cy, "clicking",
                        ) {
                            Ok(point) => point,
                            Err(refusal) => {
                                return Ok(BackgroundElementClick::Refused(
                                    background_click_refusal(refusal, &failed_calls, idx),
                                ))
                            }
                        };
                        return Ok(BackgroundElementClick::Inject {
                            x: cx,
                            y: cy,
                            failed_calls,
                        });
                    }
                    if admitted
                        .as_ref()
                        .is_some_and(|element| element.read_while_minimized)
                    {
                        let (x, y) = match resolve_onscreen_point_with_scroll(
                            &admitted, hwnd, idx, cx, cy, "clicking",
                        ) {
                            Ok(point) => point,
                            Err(refusal) => {
                                return Ok(BackgroundElementClick::Refused(
                                    background_click_refusal(refusal, &failed_calls, idx),
                                ))
                            }
                        };
                        return Ok(BackgroundElementClick::Post { x, y, failed_calls });
                    }
                    Ok(BackgroundElementClick::Post {
                        x: cx,
                        y: cy,
                        failed_calls,
                    })
                }
            })
            .await;
            let plan = match result {
                Ok(Ok(plan)) => plan,
                Ok(Err(e)) => return ToolResult::error(e.to_string()),
                Err(e) => return ToolResult::error(format!("Task error: {e}")),
            };
            let (x, y, failed_calls, inject) = match plan {
                BackgroundElementClick::DialogUnavailable(reason) => {
                    return dialog_button_unavailable(&reason);
                }
                BackgroundElementClick::Semantic {
                    message,
                    transport,
                    failed_calls,
                } => {
                    return background_element_click_result(message, transport, failed_calls);
                }
                BackgroundElementClick::Inject { x, y, failed_calls } => (x, y, failed_calls, true),
                BackgroundElementClick::Post { x, y, failed_calls } => (x, y, failed_calls, false),
                BackgroundElementClick::Refused(refusal) => return *refusal,
            };
            // Return to the dispatch task before capturing: task-local recording
            // context does not propagate into the blocking scroll resolver.
            if (x, y) != (cx, cy) {
                crate::recording_hooks::capture_dispatch_click_target(hwnd, pid, x, y);
            }
            let btn = button.clone();
            let action_name = if btn == "right" {
                "ShowMenu"
            } else {
                "PostMessage click"
            };
            // A failed pattern or a scroll can also outlive the original owner state.
            if let Some(refusal) = super::impl_::refuse_blocked_window(pid, hwnd, None, "click") {
                return *background_click_refusal(refusal, &failed_calls, idx);
            }
            let sent = tokio::task::spawn_blocking({
                let admitted = admitted.clone();
                move || {
                    let _admission = &admitted;
                    if inject {
                        crate::input::inject_click_screen(hwnd, x, y, count, &btn)
                    } else {
                        crate::input::post_click_screen(hwnd, x, y, count, &btn)
                    }
                }
            })
            .await;
            match sent {
                Ok(Ok(())) => {
                    let (message, transport) = if inject {
                        (format!("✅ Injected click on [{idx}] (screen ({x},{y}), background, no foreground swap)."),
                            ActionTransport::WindowsTargetedInjection)
                    } else {
                        (
                            format!("✅ Performed {action_name} on [{idx}] (screen ({x},{y}))."),
                            ActionTransport::WindowsPostMessage,
                        )
                    };
                    background_element_click_result(message, transport, failed_calls)
                }
                Ok(Err(error)) if inject => background_send_failure(
                    crate::input::delivery::background_injection_error(
                        hwnd,
                        EventKind::MouseClick,
                        &error,
                    ),
                    &failed_calls,
                    idx,
                ),
                Ok(Err(error)) => background_send_failure(
                    ToolResult::error(error.to_string()),
                    &failed_calls,
                    idx,
                ),
                Err(error) => background_send_failure(
                    ToolResult::error(format!("Task error: {error}")),
                    &failed_calls,
                    idx,
                ),
            }
        } else if let (Some(mut px), Some(mut py)) = (x, y) {
            let from_zoom = args
                .get("from_zoom")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if let Some((mapped_x, mapped_y)) = capture_point {
                let (mapped_x, mapped_y) =
                    match crate::capture_admission::round_action_point(mapped_x, mapped_y) {
                        Ok(point) => point,
                        Err(error) => return capture_admission_refusal(error),
                    };
                px = f64::from(mapped_x);
                py = f64::from(mapped_y);
            } else if from_zoom {
                match self.state.zoom_context(&args, pid, Some(hwnd)) {
                    Ok(ctx) => {
                        let (wx, wy) = ctx.zoom_to_window(px, py);
                        px = wx;
                        py = wy;
                    }
                    Err(refusal) => return refusal,
                }
            } else if !args.bool_or("_native_coordinates", false) {
                let ratio = match screenshot_scale(&self.state, &args, pid, Some(hwnd)) {
                    Ok(ratio) => ratio,
                    Err(refusal) => return refusal,
                };
                px *= ratio;
                py *= ratio;
            }
            // px/py are bitmap pixels — see `bitmap_to_screen` for the
            // mapping (DWM-frame top-left + 1-px inset, NOT ClientToScreen).
            let (sx_i, sy_i) = bitmap_to_screen(hwnd, px as i32, py as i32);
            let (sx, sy) = (sx_i as f64, sy_i as f64);
            if let Some(refusal) =
                prepare_pixel_click(pid, hwnd, &cursor_key, (sx_i, sy_i), "click").await
            {
                return refusal;
            }
            crate::overlay::send_command(
                cursor_key.clone(),
                cursor_overlay::OverlayCommand::ClickPulse { x: sx, y: sy },
            );
            let btn = button.clone();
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
                let focus = GestureFocus::capture(hwnd, pid);
                let mods_owned = modifiers.clone();
                let send_result = tokio::task::spawn_blocking({
                    let admitted = admitted.clone();
                    move || {
                        let _admission = &admitted;
                        let mod_refs: Vec<&str> = mods_owned.iter().map(String::as_str).collect();
                        crate::input::send_click_synthesized_active_mods(
                            hwnd, sx as i32, sy as i32, count, &btn, &mod_refs,
                        )
                    }
                })
                .await;
                focus.restore_after_gesture();
                return match send_result {
                    Ok(Ok(())) => {
                        let click_word = match count {
                            2 => "double-click",
                            3 => "triple-click",
                            _ => "click",
                        };
                        ToolResult::text(format!(
                            "✅ Sent {click_word} via SendInput to pid {pid} at ({sx},{sy}) (delivery_mode:foreground)."
                        ))
                        .with_structured(json!({ "path": "pixel", "verified": false, "effect": "unverifiable" }))
                    }
                    Ok(Err(e)) => ToolResult::error(e.to_string()),
                    Err(e) => ToolResult::error(format!("Task error: {e}")),
                };
            }

            // delivery_mode:"background" on WinUI3 for double / right / middle (pixel
            // path, no element_token → no cached element to UIA-Invoke): these
            // can't both land and hold the contract on WinUI3 (posted input is
            // ignored, the pen injector steals foreground) → structured error.
            if delivery.is_background() && (count > 1 || btn == "right" || btn == "middle") {
                if let Some(r) =
                    winui3_background_gesture(&admitted, pid, hwnd, None, count, &btn).await
                {
                    return r;
                }
            }
            // Match the AX-addressed Chromium route above: the point remains
            // PX-resolved, but transport uses the background-safe posted
            // message path proven against the fully occluded fixture.
            if delivery.is_background()
                && btn == "left"
                && count == 1
                && crate::input::is_chromium_target_window(hwnd)
            {
                let posted = tokio::task::spawn_blocking({
                    let admitted = admitted.clone();
                    move || {
                        let _admission = &admitted;
                        crate::input::post_click_screen(hwnd, sx_i, sy_i, count, &btn)
                    }
                })
                .await;
                return match posted {
                    Ok(Ok(())) => ToolResult::text(format!(
                        "✅ Posted click to Chromium pid {pid} at ({sx},{sy}) \
                         (background, no foreground swap)."
                    ))
                    .with_structured(json!({
                        "path": "post_message",
                        "verified": false,
                        "effect": "unverifiable"
                    })),
                    Ok(Err(error)) => ToolResult::error(error.to_string()),
                    Err(error) => ToolResult::error(format!("Task error: {error}")),
                };
            }
            // As above, bypass Chromium's false-positive UIA Invoke and use
            // the coordinate actuator before attempting any accessibility hit
            // test. The actuator itself distinguishes visible delivery from a
            // fully occluded structured refusal.
            if delivery.is_background() && crate::input::is_chromium_target_window(hwnd) {
                let btn2 = btn.clone();
                let inj = tokio::task::spawn_blocking({
                    let admitted = admitted.clone();
                    move || {
                        let _admission = &admitted;
                        crate::input::inject_click_screen(hwnd, sx as i32, sy as i32, count, &btn2)
                    }
                })
                .await;
                return match inj {
                    Ok(Ok(())) => ToolResult::text(format!(
                        "✅ Injected click to pid {pid} at ({sx},{sy}) (background, no foreground swap)."
                    ))
                    .with_structured(json!({ "path": "pixel", "verified": false, "effect": "unverifiable" })),
                    Ok(Err(error)) => crate::input::delivery::background_injection_error(
                        hwnd,
                        EventKind::MouseClick,
                        &error,
                    ),
                    Err(error) => ToolResult::error(format!("Task error: {error}")),
                };
            }
            let use_uia = (btn == "left" || btn == "middle") && count == 1;
            if use_uia {
                let outcome = tokio::task::spawn_blocking({
                    let admitted = admitted.clone();
                    move || {
                        let _admission = &admitted;
                        crate::uia::windows_enum::try_invoke_in_window_at_point(
                            hwnd as isize,
                            sx as i32,
                            sy as i32,
                        )
                    }
                })
                .await
                .unwrap_or(crate::uia::windows_enum::PointInvokeOutcome::Unavailable);
                if let Some(result) = finish_pixel_uia_attempt(outcome, pid, sx_i, sy_i) {
                    return result;
                }
            }

            // UIA completed with a miss or was not applicable. Known dropped surfaces other than direct
            // Chromium (handled above) get one targeted injection attempt.
            if delivery.is_background()
                && crate::input::delivery::would_be_silently_dropped(hwnd, EventKind::MouseClick)
            {
                let btn2 = btn.clone();
                let inj = tokio::task::spawn_blocking({
                    let admitted = admitted.clone();
                    move || {
                        let _admission = &admitted;
                        crate::input::inject_click_screen(hwnd, sx as i32, sy as i32, count, &btn2)
                    }
                })
                .await;
                return match inj {
                    Ok(Ok(())) => ToolResult::text(format!(
                        "✅ Injected click to pid {pid} at ({sx},{sy}) (background, no foreground swap)."
                    ))
                    .with_structured(json!({ "path": "pixel", "verified": false, "effect": "unverifiable" })),
                    Ok(Err(error)) => crate::input::delivery::background_injection_error(
                        hwnd,
                        EventKind::MouseClick,
                        &error,
                    ),
                    Err(error) => ToolResult::error(format!("Task error: {error}")),
                };
            }

            // delivery_mode:"background", non-dropped + non-UIA click. This
            // includes plain Win32 targets with no invokable UIA element.
            // Attempt PostMessage without a
            // foreground swap; the caller must verify the resulting fixture state.
            // Foreground was handled at the top, and known dropped surfaces use
            // the targeted-injection path above.

            // bitmap pixels -> screen (DWM-frame origin + inset). Use
            // post_click_screen so we don't double-ClientToScreen.
            let result = tokio::task::spawn_blocking({
                let admitted = admitted.clone();
                move || {
                    let _admission = &admitted;
                    crate::input::post_click_screen(hwnd, sx_i, sy_i, count, &btn)
                }
            })
            .await;
            match result {
                Ok(Ok(())) => {
                    // Match Swift text format: "✅ Posted click/double-click/triple-click to pid X."
                    let click_word = match count {
                        2 => "double-click",
                        3 => "triple-click",
                        _ => "click",
                    };
                    posted_pixel_click_result(pid, click_word)
                }
                Ok(Err(e)) => ToolResult::error(e.to_string()),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            }
        } else {
            // Match Swift's error wording for the missing-target case.
            ToolResult::error("Provide element_token or (x, y) to address the click target.")
        }
    }
}

#[cfg(test)]
mod dialog_button_tests {
    #[test]
    fn failed_dialog_selection_is_a_typed_background_refusal() {
        let result = super::dialog_button_unavailable("selection failed");
        assert_eq!(result.is_error, Some(true));
        let data = result.structured_content.unwrap();
        assert_eq!(data["code"], "background_unavailable");
        assert_eq!(data["effect"], "refused");
        assert_eq!(data["escalation"]["reason"], "selection failed");
    }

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
mod pixel_click_transport_tests {
    use super::{finish_pixel_uia_attempt, posted_pixel_click_result};
    use crate::uia::windows_enum::PointInvokeOutcome;
    use cua_driver_core::action_record::{
        ActionExecutionRecord, ActionTransport, ActualDelivery, RequestedDelivery,
    };

    #[test]
    fn uia_unavailable_errors_advertise_foreground_escalation() {
        use cua_driver_core::action_record::EscalationKind;
        use cua_driver_core::protocol::Content;
        for (outcome, status) in [
            (PointInvokeOutcome::Busy, "busy"),
            (PointInvokeOutcome::Timeout, "timeout"),
            (PointInvokeOutcome::Unavailable, "unavailable"),
        ] {
            let result = finish_pixel_uia_attempt(outcome, 7, 3, 4)
                .expect("unavailable UIA must stop the route without fallback");
            assert!(result.is_error.unwrap_or(false), "{outcome:?}");
            let data = result
                .structured_content
                .as_ref()
                .expect("structured error");
            assert_eq!(data["code"], "background_unavailable");
            assert_eq!(data["uia_status"], status);
            assert_eq!(data["path"], "ax");
            assert_eq!(data["effect"], "unverifiable");
            assert_eq!(
                data["suggestion"].as_str(),
                Some("Retry this action with delivery_mode:\"foreground\"."),
                "{outcome:?}"
            );
            assert_eq!(
                data["escalation"]["recommended"].as_str(),
                Some("foreground"),
                "{outcome:?}"
            );
            let reason = data["escalation"]["reason"]
                .as_str()
                .expect("escalation reason");
            assert!(
                reason.contains(status),
                "reason must name the UIA status: {reason}"
            );
            assert!(
                reason.contains("delivery_mode:\"foreground\""),
                "reason must name the next rung: {reason}"
            );
            let text = match &result.content[0] {
                Content::Text { text, .. } => text,
                _ => panic!("expected text content for {outcome:?}"),
            };
            assert!(
                text.contains("No fallback input was sent"),
                "text must keep the no-replay guarantee: {text}"
            );
            assert!(
                text.contains("delivery_mode:\"foreground\""),
                "text must surface the escalation: {text}"
            );
            let record = ActionExecutionRecord::from_legacy(
                "click",
                &serde_json::json!({ "delivery_mode": "background" }),
                data,
            )
            .expect("UIA refusal should normalize into the public action contract");
            let public = serde_json::to_value(record.public_result().expect("valid ActionResult"))
                .expect("serialize ActionResult");
            assert_eq!(public["effect"], "unverifiable", "{outcome:?}");
        }
        // The completed-miss boundary is unchanged: only Miss falls through,
        // and a delivered Invoke carries no escalation hint.
        assert!(finish_pixel_uia_attempt(PointInvokeOutcome::Miss, 7, 3, 4).is_none());
        let ok = finish_pixel_uia_attempt(PointInvokeOutcome::Invoked, 7, 3, 4)
            .expect("invoked click reports success");
        assert!(!ok.is_error.unwrap_or(false));
        let ok_data = ok.structured_content.as_ref().expect("structured success");
        assert_eq!(ok_data["path"], "ax");
        assert!(ok_data.get("escalation").is_none());
        assert!(ok_data.get("suggestion").is_none());
        let ok_record = ActionExecutionRecord::from_legacy(
            "click",
            &serde_json::json!({ "delivery_mode": "background" }),
            ok_data,
        )
        .expect("UIA invoke should normalize into the public action contract");
        let ok_public =
            serde_json::to_value(ok_record.public_result().expect("valid ActionResult"))
                .expect("serialize ActionResult");
        assert_eq!(ok_public["effect"], "unverifiable");
        // The hint must flow into the existing escalation pipeline, not sit
        // as inert metadata: Timeout (the #3621 case) normalizes to a
        // foreground-delivery escalation on the internal record.
        let timeout_data = finish_pixel_uia_attempt(PointInvokeOutcome::Timeout, 7, 3, 4)
            .expect("timeout stops the route")
            .structured_content
            .expect("structured error");
        let timeout_record = ActionExecutionRecord::from_legacy(
            "click",
            &serde_json::json!({ "delivery_mode": "background" }),
            &timeout_data,
        )
        .expect("UIA timeout should normalize into the public action contract");
        assert_eq!(
            timeout_record.escalation.map(|escalation| escalation.kind),
            Some(EscalationKind::RetryWithForegroundDelivery)
        );
    }

    #[test]
    fn post_message_pixel_click_reports_synthetic_transport() {
        let result = posted_pixel_click_result(42, "click");
        let structured = result
            .structured_content
            .as_ref()
            .expect("posted click should expose legacy transport metadata");
        assert_eq!(structured["path"], "post_message");

        let record = ActionExecutionRecord::from_legacy(
            "click",
            &serde_json::json!({ "delivery_mode": "background" }),
            structured,
        )
        .expect("posted click should normalize into the public action contract");
        assert_eq!(record.transport, ActionTransport::WindowsPostMessage);
        assert_eq!(record.requested_delivery, RequestedDelivery::Background);
        assert_eq!(record.actual_delivery, Some(ActualDelivery::Background));

        let public = serde_json::to_value(record.public_result().expect("valid ActionResult"))
            .expect("serialize ActionResult");
        assert_eq!(public["route"], "synthetic_events");
        assert_eq!(public["delivery"]["mode"], "background");
    }
}

#[cfg(test)]
mod background_click_refusal_tests {
    use super::{background_click_refusal, ActionTransport};
    use cua_driver_core::protocol::{Content, ToolResult};
    use serde_json::json;

    fn refusal(code: &str) -> ToolResult {
        ToolResult::error(format!(
            "refused: {code}. Retry this action with delivery_mode:\"foreground\"."
        ))
        .with_structured(json!({
            "status": "refused",
            "code": code,
            "effect": "refused",
            "escalation": {"recommended": "foreground", "reason": "r"},
        }))
    }

    fn assert_unknown_effect(result: &ToolResult, cause: &str, failed: serde_json::Value) {
        let text: String = result
            .content
            .iter()
            .filter_map(|content| match content {
                Content::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(!text.contains("foreground"), "{text}");
        let structured = result
            .structured_content
            .as_ref()
            .expect("structured reply");
        assert!(
            !structured.to_string().contains("foreground"),
            "{structured}"
        );
        assert!(structured.get("escalation").is_none(), "{structured}");
        assert!(structured.get("suggestion").is_none(), "{structured}");
        assert_eq!(structured["code"], "background_unavailable");
        assert_eq!(structured["reason"], "earlier_call_failed");
        assert_eq!(structured["effect"], "unverifiable");
        assert_eq!(structured["path"], "ax");
        assert_eq!(structured["cause_code"], cause);
        assert_eq!(structured["failed_calls"], failed);
    }

    #[test]
    fn a_refusal_before_any_pattern_call_reaches_the_caller_unchanged() {
        for code in ["app_unresponsive", "element_not_visible"] {
            let carried = background_click_refusal(refusal(code), &[], 4);
            assert_eq!(carried.structured_content, refusal(code).structured_content);
        }
    }

    #[test]
    fn a_refusal_after_a_failed_pattern_call_has_an_unknown_effect() {
        for code in [
            "app_unresponsive",
            "element_not_visible",
            "element_disabled",
        ] {
            let carried =
                background_click_refusal(refusal(code), &[ActionTransport::WindowsUiaInvoke], 4);
            assert_unknown_effect(&carried, code, json!(["WindowsUiaInvoke"]));
        }
    }

    #[test]
    fn a_failed_send_after_a_failed_pattern_call_has_an_unknown_effect() {
        let kept = super::background_send_failure(refusal("background_occluded"), &[], 4);
        assert_eq!(
            kept.structured_content,
            refusal("background_occluded").structured_content
        );

        let wrapped = super::background_send_failure(
            refusal("background_occluded"),
            &[
                ActionTransport::WindowsUiaInvoke,
                ActionTransport::WindowsUiaToggle,
            ],
            4,
        );
        assert_unknown_effect(
            &wrapped,
            "background_occluded",
            json!(["WindowsUiaInvoke", "WindowsUiaToggle"]),
        );
    }
}

#[cfg(test)]
mod background_element_click_record_tests {
    use super::{background_element_click_result, ActionTransport};

    #[test]
    fn raw_fallback_reports_its_physical_transport() {
        for (transport, path) in [
            (ActionTransport::WindowsTargetedInjection, "pixel"),
            (ActionTransport::WindowsPostMessage, "post_message"),
        ] {
            let result = background_element_click_result(
                "physical fallback".into(),
                transport,
                vec![ActionTransport::WindowsUiaInvoke],
            );
            assert_eq!(result.structured_content.as_ref().unwrap()["path"], path);
            let record = result.action_record.unwrap();
            assert_eq!(record.transport, transport);
            let truth = record.debug_json();
            assert_ne!(truth["route"], "accessibility");
            assert_eq!(
                record.attempts[0].transport,
                ActionTransport::WindowsUiaInvoke
            );
            assert_eq!(record.fallbacks[0].to, transport);
        }
    }

    #[test]
    fn failed_provider_calls_disqualify_single_action_marker_exemption() {
        let result = background_element_click_result(
            "semantic success after provider failure".into(),
            ActionTransport::WindowsUiaToggle,
            vec![ActionTransport::WindowsUiaInvoke],
        );
        let record = result.action_record.unwrap();
        assert_eq!(record.transport, ActionTransport::WindowsUiaToggle);
        assert_eq!(record.attempts.len(), 1);
        assert_eq!(record.fallbacks.len(), 1);
        assert_eq!(record.fallbacks[0].from, ActionTransport::WindowsUiaInvoke);
        assert_eq!(record.fallbacks[0].to, ActionTransport::WindowsUiaToggle);
        // Point-free recording requires an empty fallback journal.
        assert!(!record.debug_json()["fallbacks"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn single_provider_success_has_no_invented_attempts() {
        for transport in [
            ActionTransport::WindowsUiaInvoke,
            ActionTransport::WindowsUiaToggle,
            ActionTransport::WindowsUiaSelection,
            ActionTransport::WindowsUiaExpandCollapse,
        ] {
            let result =
                background_element_click_result("semantic success".into(), transport, vec![]);
            assert_eq!(result.structured_content.as_ref().unwrap()["path"], "ax");
            let record = result.action_record.unwrap();
            assert_eq!(record.transport, transport);
            assert!(record.attempts.is_empty());
            assert!(record.fallbacks.is_empty());
        }
    }
}

#[cfg(test)]
mod click_capture_id_schema_tests {
    use super::ClickTool;
    use cua_driver_core::tool::Tool;

    /// The portable click contract pins `button` and the other accepted
    /// fields. A live schema may broaden `capture_id`, which the subset gate
    /// allows, so the non-empty bound is pinned here.
    #[test]
    fn schema_requires_non_empty_capture_id() {
        let tool = ClickTool {
            state: super::ToolState::new(None),
        };
        let d = tool.def();
        let props = d.input_schema.get("properties").expect("properties");
        let capture_id = props.get("capture_id").expect("capture_id field present");
        assert_eq!(capture_id["type"], "string");
        assert_eq!(capture_id["minLength"], 1);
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
        let data = refusal.structured_content.unwrap();
        assert_eq!(data["code"], "capture_generation_mismatch");
        assert_eq!(data["effect"], "refused");
        assert_eq!(data["hint"], CAPTURE_SESSION_HINT);

        let refusal = capture_admission_refusal(anyhow::Error::new(
            CaptureActionError::NativeActionFrameMismatch,
        ));
        let data = refusal.structured_content.unwrap();
        assert_eq!(data["code"], "capture_frame_mismatch");
        assert!(data.get("hint").is_none());
    }
}
