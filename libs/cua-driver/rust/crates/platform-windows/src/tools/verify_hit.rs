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
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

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
    PostFailed(anyhow::Error),
}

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
    // The sender re-activates only when the window lost the foreground, and
    // that activation may inject a key: refuse here instead.
    if unsafe { GetForegroundWindow() } != window {
        return Outcome::Refused(
            HitRefusal::ForegroundUnavailable,
            format!("HWND 0x{hwnd:x} lost the foreground before the click"),
        );
    }
    // From here input may have been sent, so every failure is reported as
    // one, never as "nothing was sent".
    match crate::input::send_click_synthesized_active_mods(hwnd, x, y, count, "left", &[]) {
        Ok(()) => Outcome::Clicked(x, y),
        Err(error) => Outcome::PostFailed(error),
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
        Ok(Outcome::PostFailed(error)) => ToolResult::error(format!(
            "verify_hit click failed after the hit test passed; input may have been sent: {error}"
        )),
        Err(error) => ToolResult::error(format!("Task error: {error}")),
    }
}
