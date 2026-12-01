// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS side of `click` `verify_hit` (#6031): front the element's window,
//! hit-test its centre with the system-wide accessibility element, and post
//! the desktop pixel click there only when the hit element is the target or
//! inside it. The walk and the refusal mapping live in
//! `cua_driver_core::hit_check`.

use crate::ax::bindings::{
    kAXErrorAttributeUnsupported, kAXErrorNoValue, kAXErrorSuccess, kAXValueCGPointType,
    kAXValueCGSizeType, AXUIElementCopyAttributeValue, AXUIElementCopyElementAtPosition,
    AXUIElementCreateSystemWide, AXUIElementGetTypeID, AXUIElementRef,
    AXUIElementSetMessagingTimeout, AXValueGetValue, AXValueRef, AXValueType,
};
use crate::ax::snapshot::RetainedElement;
use core_foundation::base::{CFEqual, CFGetTypeID, CFRelease, CFTypeRef, TCFType};
use core_foundation::string::CFString;
use cua_driver_core::hit_check::{self, HitProbe, HitRefusal};
use cua_driver_core::protocol::ToolResult;
use cua_driver_core::security_prompt::PromptInput;

/// Per-message timeout for the hit test and the walk, so a hung app cannot
/// hold the click for the 6 s default.
const HIT_TIMEOUT_S: f32 = 1.0;

/// An AX element the probe owns (+1, released on drop) or borrows.
pub(super) struct AxElement {
    ptr: AXUIElementRef,
    owned: bool,
}

impl AxElement {
    fn borrowed(ptr: AXUIElementRef) -> Self {
        Self { ptr, owned: false }
    }
}

impl Drop for AxElement {
    fn drop(&mut self) {
        if self.owned && !self.ptr.is_null() {
            unsafe { CFRelease(self.ptr as CFTypeRef) };
        }
    }
}

struct AxProbe {
    system: AXUIElementRef,
}

impl AxProbe {
    fn new() -> Option<Self> {
        let system = unsafe { AXUIElementCreateSystemWide() };
        if system.is_null() {
            return None;
        }
        unsafe { AXUIElementSetMessagingTimeout(system, HIT_TIMEOUT_S) };
        Some(Self { system })
    }
}

impl Drop for AxProbe {
    fn drop(&mut self) {
        unsafe { CFRelease(self.system as CFTypeRef) };
    }
}

/// Read one AXValue attribute. `Ok(None)` when the element has no such value.
unsafe fn copy_value<T: Default>(
    element: AXUIElementRef,
    attribute: &str,
    kind: AXValueType,
) -> Result<Option<T>, String> {
    let name = CFString::new(attribute);
    let mut value: CFTypeRef = std::ptr::null();
    let err = AXUIElementCopyAttributeValue(element, name.as_concrete_TypeRef(), &mut value);
    if err == kAXErrorNoValue || err == kAXErrorAttributeUnsupported {
        return Ok(None);
    }
    if err != kAXErrorSuccess || value.is_null() {
        return Err(format!("{attribute} read failed (AX error {err})"));
    }
    let mut out = T::default();
    let ok = AXValueGetValue(
        value as AXValueRef,
        kind,
        &mut out as *mut T as *mut std::ffi::c_void,
    );
    CFRelease(value);
    if ok {
        Ok(Some(out))
    } else {
        Err(format!("{attribute} is not the expected value type"))
    }
}

#[repr(C)]
#[derive(Default)]
struct Pair {
    a: f64,
    b: f64,
}

impl HitProbe for AxProbe {
    type Element = AxElement;

    fn centre(&mut self, target: &AxElement) -> Result<Option<(f64, f64)>, String> {
        unsafe {
            let Some(position) = copy_value::<Pair>(target.ptr, "AXPosition", kAXValueCGPointType)?
            else {
                return Ok(None);
            };
            let Some(size) = copy_value::<Pair>(target.ptr, "AXSize", kAXValueCGSizeType)? else {
                return Ok(None);
            };
            if size.a <= 0.0 || size.b <= 0.0 {
                return Ok(None);
            }
            Ok(Some((position.a + size.a / 2.0, position.b + size.b / 2.0)))
        }
    }

    fn hit(&mut self, x: f64, y: f64) -> Result<Option<AxElement>, String> {
        let mut element: AXUIElementRef = std::ptr::null_mut();
        let err = unsafe {
            AXUIElementCopyElementAtPosition(self.system, x as f32, y as f32, &mut element)
        };
        if err == kAXErrorSuccess && !element.is_null() {
            return Ok(Some(AxElement {
                ptr: element,
                owned: true,
            }));
        }
        if err == kAXErrorNoValue || (err == kAXErrorSuccess && element.is_null()) {
            return Ok(None);
        }
        Err(format!(
            "AXUIElementCopyElementAtPosition failed (AX error {err})"
        ))
    }

    fn parent(&mut self, element: &AxElement) -> Result<Option<AxElement>, String> {
        unsafe {
            AXUIElementSetMessagingTimeout(element.ptr, HIT_TIMEOUT_S);
            let name = CFString::new("AXParent");
            let mut value: CFTypeRef = std::ptr::null();
            let err =
                AXUIElementCopyAttributeValue(element.ptr, name.as_concrete_TypeRef(), &mut value);
            if err == kAXErrorNoValue || err == kAXErrorAttributeUnsupported {
                return Ok(None);
            }
            if err != kAXErrorSuccess {
                return Err(format!("AXParent read failed (AX error {err})"));
            }
            if value.is_null() {
                return Ok(None);
            }
            if CFGetTypeID(value) != AXUIElementGetTypeID() {
                CFRelease(value);
                return Ok(None);
            }
            Ok(Some(AxElement {
                ptr: value as AXUIElementRef,
                owned: true,
            }))
        }
    }

    fn same(&mut self, a: &AxElement, b: &AxElement) -> Result<bool, String> {
        Ok(unsafe { CFEqual(a.ptr as CFTypeRef, b.ptr as CFTypeRef) } != 0)
    }
}

/// Where the real pointer is, right before a press: the press goes there,
/// so that is the point the last hit test checks.
fn pointer_location() -> Result<(f64, f64), (HitRefusal, String)> {
    use core_graphics::event::CGEvent;
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
    CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .ok()
        .and_then(|source| CGEvent::new(source).ok())
        .map(|event| {
            let at = event.location();
            (at.x, at.y)
        })
        .ok_or_else(|| {
            (
                HitRefusal::HitCheckUnavailable,
                "the pointer position could not be read".to_owned(),
            )
        })
}

/// `Ok` while the real pointer is still where it was hit-tested.
fn pointer_unmoved(tested: (f64, f64)) -> Result<(), (HitRefusal, String)> {
    let now = pointer_location()?;
    if (now.0 - tested.0).abs() > 0.0 || (now.1 - tested.1).abs() > 0.0 {
        return Err((
            HitRefusal::HitMismatch,
            format!(
                "the pointer moved from ({:.0},{:.0}) to ({:.0},{:.0}) during the hit test",
                tested.0, tested.1, now.0, now.1
            ),
        ));
    }
    Ok(())
}

/// What the blocking part found.
enum Outcome {
    Clicked(f64, f64),
    Refused(HitRefusal, String),
    /// Some presses were posted, then a recheck failed and the rest were not.
    Stopped {
        sent: usize,
        refusal: HitRefusal,
        detail: String,
    },
    StaleToken,
    PostFailed(anyhow::Error),
}

/// Front, centre, hit and post, back to back on one thread.
fn run(
    pid: i32,
    window_id: u32,
    element: RetainedElement,
    count: usize,
    prompt: PromptInput,
) -> Outcome {
    if !element.observed_identity_is_current() {
        return Outcome::StaleToken;
    }
    let Some(mut probe) = AxProbe::new() else {
        return Outcome::Refused(
            HitRefusal::HitCheckUnavailable,
            "the system-wide accessibility element is unavailable".into(),
        );
    };
    let target = AxElement::borrowed(element.as_ptr() as AXUIElementRef);
    let mut checked: Option<Result<(f64, f64), (HitRefusal, String)>> = None;
    let mut stopped: Option<(usize, HitRefusal, String)> = None;
    let fronted = crate::input::skylight::with_foreground_hid_activation(pid, window_id, || {
        // First check before anything moves: a refusal here leaves the
        // pointer where it was.
        let (x, y) = match hit_check::check_settled(
            &mut probe,
            &target,
            hit_check::SETTLE_BUDGET,
            std::thread::sleep,
        ) {
            Ok(point) => point,
            Err(refusal) => {
                checked = Some(Err(refusal));
                return Ok(());
            }
        };
        // The click warps the pointer and lets it settle, which can open a
        // hover overlay at the point: check again right before every press.
        let mut late: Option<(usize, HitRefusal, String)> = None;
        let posted = crate::input::mouse::click_at_xy_desktop_after_check(
            prompt,
            x,
            y,
            count,
            // The press event carries the centre, and some toolkits route by
            // the hardware pointer instead: both must find the target.
            &mut |press| match hit_check::hit_at(&mut probe, &target, x, y)
                .and_then(|()| pointer_location())
                .and_then(|tested| {
                    hit_check::hit_at(&mut probe, &target, tested.0, tested.1)?;
                    // The hit test is a cross-process call: the pointer must
                    // not have moved during it.
                    pointer_unmoved(tested)
                }) {
                Ok(()) => Ok(()),
                Err((refusal, detail)) => {
                    late = Some((press, refusal, detail));
                    Err(anyhow::anyhow!("the hit test before the press failed"))
                }
            },
        );
        match late {
            Some((0, refusal, detail)) => {
                checked = Some(Err((
                    refusal,
                    format!(
                        "{detail}; the pointer was moved to the point, but no click was posted"
                    ),
                )));
                Ok(())
            }
            Some((sent, refusal, detail)) => {
                stopped = Some((sent, refusal, detail));
                Ok(())
            }
            None => {
                checked = Some(Ok((x, y)));
                posted
            }
        }
    });
    if let Some((sent, refusal, detail)) = stopped {
        return Outcome::Stopped {
            sent,
            refusal,
            detail,
        };
    }
    match (checked, fronted) {
        // The body never ran: the window did not come to the front.
        (None, Err(error)) => {
            Outcome::Refused(HitRefusal::ForegroundUnavailable, error.to_string())
        }
        (None, Ok(())) => Outcome::Refused(
            HitRefusal::ForegroundUnavailable,
            "the window was not fronted".into(),
        ),
        (Some(Err((refusal, detail))), _) => Outcome::Refused(refusal, detail),
        (Some(Ok((x, y))), Ok(())) => Outcome::Clicked(x, y),
        (Some(Ok(_)), Err(error)) => Outcome::PostFailed(error),
    }
}

/// `click` with `verify_hit: true` on an element token.
#[allow(clippy::too_many_arguments)]
pub(super) async fn click(
    state: &super::ToolState,
    cursor_key: String,
    pid: i32,
    index: usize,
    window_id: u32,
    element: RetainedElement,
    count: usize,
    prompt: PromptInput,
) -> ToolResult {
    let outcome = match tokio::task::spawn_blocking(move || {
        run(pid, window_id, element, count, prompt)
    })
    .await
    {
        Ok(outcome) => outcome,
        Err(error) => return ToolResult::error(format!("Task error: {error}")),
    };
    match outcome {
        Outcome::Clicked(x, y) => {
            state.cursor_registry.update_position(&cursor_key, x, y);
            state.cursor_registry.note_press(&cursor_key, x, y);
            ToolResult::text(format!(
                "✅ Hit test at element [{index}] centre ({x:.0},{y:.0}) found the element; \
                 posted a foreground left click there (verify_hit; the click's effect is not \
                 verified)."
            ))
            .with_structured(serde_json::json!({
                "path": "cgevent_hid",
                "verify_hit": true,
                "delivery_mode": "foreground",
                "verified": false,
                "effect": "unverifiable",
            }))
        }
        Outcome::Refused(refusal, detail) => hit_check::refusal(refusal, &detail),
        Outcome::StaleToken => {
            let message = cua_driver_core::element_token::STALE_TOKEN_ERROR;
            ToolResult::error(message).with_structured(serde_json::json!({
                "status": "refused",
                "refusal": { "code": "stale_element_token", "message": message }
            }))
        }
        Outcome::Stopped {
            sent,
            refusal,
            detail,
        } => hit_check::stopped(sent, count, refusal, &detail),
        Outcome::PostFailed(error) => crate::security_prompt::tool_result(&error)
            .unwrap_or_else(|| ToolResult::error(format!(
                "verify_hit click failed after the hit test passed; input may have been sent: {error}"
            ))),
    }
}
