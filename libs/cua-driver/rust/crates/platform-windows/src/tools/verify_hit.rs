// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows side of `click` `verify_hit` (#6031): bring the element's window
//! to the foreground without injecting input, hit-test its centre with UIA
//! `ElementFromPoint`, and send the foreground SendInput click there only
//! when the hit element is the target or inside it (UIA `CompareElements` up
//! the control view). The walk and the refusal mapping live in
//! `cua_driver_core::hit_check`.

use crate::uia::snapshot::RetainedElement;
use cua_driver_core::hit_check::{self, HitProbe, HitRefusal};
use cua_driver_core::protocol::ToolResult;
use serde_json::json;
use windows::core::Interface;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationTreeWalker,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEINPUT,
    MOUSE_EVENT_FLAGS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId, SetCursorPos,
    GUITHREADINFO,
};

struct UiaProbe {
    uia: IUIAutomation,
    walker: IUIAutomationTreeWalker,
}

impl HitProbe for UiaProbe {
    type Element = IUIAutomationElement;

    fn centre(&mut self, target: &IUIAutomationElement) -> Result<Option<(f64, f64)>, String> {
        let rect = unsafe { target.CurrentBoundingRectangle() }
            .map_err(|error| format!("BoundingRectangle read failed: {error}"))?;
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return Ok(None);
        }
        let offscreen = unsafe { target.CurrentIsOffscreen() }
            .map_err(|error| format!("IsOffscreen read failed: {error}"))?;
        if offscreen.as_bool() {
            return Ok(None);
        }
        // Whole pixels: the hit test and SendInput see the same point.
        Ok(Some((
            ((rect.left + rect.right) / 2) as f64,
            ((rect.top + rect.bottom) / 2) as f64,
        )))
    }

    fn hit(&mut self, x: f64, y: f64) -> Result<Option<IUIAutomationElement>, String> {
        match unsafe {
            self.uia.ElementFromPoint(POINT {
                x: x as i32,
                y: y as i32,
            })
        } {
            Ok(element) => Ok(Some(element)),
            // A null element with S_OK: nothing at the point.
            Err(error) if error.code().is_ok() => Ok(None),
            Err(error) => Err(format!("ElementFromPoint failed: {error}")),
        }
    }

    fn parent(
        &mut self,
        element: &IUIAutomationElement,
    ) -> Result<Option<IUIAutomationElement>, String> {
        match unsafe { self.walker.GetParentElement(element) } {
            Ok(parent) => Ok(Some(parent)),
            // The root has no parent: UIA answers S_OK with a null element.
            Err(error) if error.code().is_ok() => Ok(None),
            Err(error) => Err(format!("GetParentElement failed: {error}")),
        }
    }

    fn same(&mut self, a: &IUIAutomationElement, b: &IUIAutomationElement) -> Result<bool, String> {
        unsafe { self.uia.CompareElements(a, b) }
            .map(|same| same.as_bool())
            .map_err(|error| format!("CompareElements failed: {error}"))
    }
}

/// What the blocking part found.
enum Outcome {
    Clicked(i32, i32),
    Refused(HitRefusal, String),
    /// Some presses were sent, then a recheck failed and the rest were not.
    Stopped {
        sent: usize,
        refusal: HitRefusal,
        detail: String,
    },
    PostFailed(anyhow::Error),
}

/// How long the placed pointer settles before the first press.
const POINTER_SETTLE: std::time::Duration = std::time::Duration::from_millis(40);
/// The gap between the presses of a double or triple click, as the
/// foreground SendInput click uses.
const PRESS_GAP: std::time::Duration = std::time::Duration::from_millis(80);

/// Front, centre, hit and send, back to back on one thread.
fn run(hwnd: u64, element: RetainedElement, count: usize) -> Outcome {
    if !element.is_uia() || element.as_ptr() == 0 {
        return Outcome::Refused(
            HitRefusal::HitCheckUnavailable,
            "the element is an MSAA element, which UIA cannot compare".into(),
        );
    }
    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    // Every COM interface drops inside this call, before CoUninitialize.
    let outcome = run_in_com(hwnd, &element, count);
    if com.is_ok() {
        unsafe { CoUninitialize() };
    }
    outcome
}

fn run_in_com(hwnd: u64, element: &RetainedElement, count: usize) -> Outcome {
    let raw = element.as_ptr() as *mut std::ffi::c_void;
    let Some(target) = (unsafe { IUIAutomationElement::from_raw_borrowed(&raw) }) else {
        return Outcome::Refused(
            HitRefusal::HitCheckUnavailable,
            "the element is no longer retained".into(),
        );
    };
    let uia: IUIAutomation =
        match unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) } {
            Ok(uia) => uia,
            Err(error) => {
                return Outcome::Refused(
                    HitRefusal::HitCheckUnavailable,
                    format!("UI Automation is unavailable: {error}"),
                )
            }
        };
    let walker = match unsafe { uia.ControlViewWalker() } {
        Ok(walker) => walker,
        Err(error) => {
            return Outcome::Refused(
                HitRefusal::HitCheckUnavailable,
                format!("the control view walker is unavailable: {error}"),
            )
        }
    };
    let mut probe = UiaProbe { uia, walker };

    let window = HWND(hwnd as *mut _);
    // AttachThreadInput activation only: the assisted variant can inject a
    // key to earn the foreground, which would be input before the check.
    if !unsafe { crate::input::force_foreground_attached(window) } {
        return Outcome::Refused(
            HitRefusal::ForegroundUnavailable,
            format!("Windows did not bring HWND 0x{hwnd:x} to the foreground"),
        );
    }
    let (x, y) = match hit_check::check_settled(
        &mut probe,
        target,
        hit_check::SETTLE_BUDGET,
        std::thread::sleep,
    ) {
        Ok((x, y)) => (x as i32, y as i32),
        Err((refusal, detail)) => return Outcome::Refused(refusal, detail),
    };
    send_checked_click(window, x, y, count, |x, y| {
        hit_check::hit_at(&mut probe, target, x as f64, y as f64)
    })
}

/// The SendInput click for `verify_hit`: it never activates a window and
/// sends no pointer move. The pointer is placed with a cursor warp and
/// allowed to settle (a hover overlay can open under it). Right before every
/// press the hit test at the point must still find the target, and then the
/// window must still be in the foreground, no window may hold mouse capture,
/// and the real pointer must be at the checked point (a `ClipCursor`
/// confinement can hold it elsewhere).
fn send_checked_click(
    window: HWND,
    x: i32,
    y: i32,
    count: usize,
    mut recheck: impl FnMut(i32, i32) -> Result<(), (HitRefusal, String)>,
) -> Outcome {
    let hwnd = window.0 as usize as u64;
    if let Some(message) = crate::input::post_message_blocked_by_uipi(hwnd) {
        return Outcome::Refused(HitRefusal::ForegroundUnavailable, message);
    }
    let button = |flags: MOUSE_EVENT_FLAGS| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let events = [button(MOUSEEVENTF_LEFTDOWN), button(MOUSEEVENTF_LEFTUP)];
    let size = std::mem::size_of::<INPUT>() as i32;

    let _ = unsafe { SetCursorPos(x, y) };
    std::thread::sleep(POINTER_SETTLE);
    let presses = hit_check::press_each(
        count,
        |press| {
            // The gap between presses comes before the check, so the check
            // stays right before its press.
            if press > 0 {
                std::thread::sleep(PRESS_GAP);
            }
            recheck(x, y)?;
            // The hit test is a cross-process call: read the foreground
            // and the pointer after it, right before the press.
            if unsafe { GetForegroundWindow() } != window {
                return Err((
                    HitRefusal::ForegroundUnavailable,
                    format!("HWND 0x{hwnd:x} lost the foreground before the press"),
                ));
            }
            // A window holding mouse capture (a drag in progress) receives
            // the press wherever the pointer is.
            let mut gui = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            let thread = unsafe { GetWindowThreadProcessId(window, None) };
            if thread == 0 || unsafe { GetGUIThreadInfo(thread, &mut gui) }.is_err() {
                return Err((
                    HitRefusal::HitCheckUnavailable,
                    "the window's mouse capture could not be read".into(),
                ));
            }
            if !gui.hwndCapture.0.is_null() {
                return Err((
                    HitRefusal::HitMismatch,
                    format!(
                        "HWND 0x{:x} holds mouse capture and would take the press",
                        gui.hwndCapture.0 as usize
                    ),
                ));
            }
            let mut at = POINT::default();
            if unsafe { GetCursorPos(&mut at) }.is_err() {
                return Err((
                    HitRefusal::HitCheckUnavailable,
                    "the pointer position could not be read".into(),
                ));
            }
            if (at.x, at.y) != (x, y) {
                return Err((
                    HitRefusal::HitMismatch,
                    format!(
                        "the pointer is held at ({},{}), not at the checked point ({x},{y})",
                        at.x, at.y
                    ),
                ));
            }
            Ok(())
        },
        |press| {
            let sent = unsafe { SendInput(&events, size) };
            if sent as usize == events.len() {
                Ok(())
            } else {
                Err(format!(
                    "SendInput inserted {sent} of {} events for press {}",
                    events.len(),
                    press + 1
                ))
            }
        },
    );
    match presses {
        hit_check::Presses::Sent => Outcome::Clicked(x, y),
        hit_check::Presses::Refused(refusal, detail) => Outcome::Refused(
            refusal,
            format!("{detail}; the pointer was moved to the point, but no click was sent"),
        ),
        hit_check::Presses::Stopped {
            sent,
            refusal,
            detail,
        } => Outcome::Stopped {
            sent,
            refusal,
            detail,
        },
        hit_check::Presses::Failed { sent, error } => {
            Outcome::PostFailed(anyhow::anyhow!("{error} (after {sent} complete presses)"))
        }
    }
}

/// `click` with `verify_hit: true` on an element token.
pub(super) async fn click(
    pid: u32,
    index: usize,
    hwnd: u64,
    element: RetainedElement,
    count: usize,
) -> ToolResult {
    let prior_foreground = unsafe { GetForegroundWindow().0 as usize };
    let outcome = tokio::task::spawn_blocking(move || run(hwnd, element, count)).await;
    tokio::spawn(super::impl_::restore_foreground_polling_best_effort(
        prior_foreground,
        pid,
    ));
    match outcome {
        Ok(Outcome::Clicked(x, y)) => ToolResult::text(format!(
            "✅ Hit test at element [{index}] centre ({x},{y}) found the element; sent a \
             foreground left click there via SendInput (verify_hit; the click's effect is not \
             verified)."
        ))
        .with_structured(json!({
            "path": "pixel",
            "verify_hit": true,
            "delivery_mode": "foreground",
            "verified": false,
            "effect": "unverifiable",
        })),
        Ok(Outcome::Refused(refusal, detail)) => hit_check::refusal(refusal, &detail),
        Ok(Outcome::Stopped {
            sent,
            refusal,
            detail,
        }) => hit_check::stopped(sent, count, refusal, &detail),
        Ok(Outcome::PostFailed(error)) => ToolResult::error(format!(
            "verify_hit click failed after the hit test passed; input may have been sent: {error}"
        )),
        Err(error) => ToolResult::error(format!("Task error: {error}")),
    }
}
