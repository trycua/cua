// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Raw FFI bindings to the macOS Accessibility API (AXUIElement).
//!
//! We call the C-level AX API directly rather than using a crate wrapper,
//! because most available crates are incomplete or unmaintained.

#![allow(
    non_upper_case_globals,
    non_camel_case_types,
    non_snake_case,
    dead_code
)]

use core_foundation::{
    array::CFArrayRef,
    base::{CFIndex, CFRelease, CFRetain, CFTypeID, CFTypeRef},
    string::CFStringRef,
};
use std::os::raw::{c_int, c_void};

// ── AXUIElement opaque type ──────────────────────────────────────────────────

#[repr(C)]
pub struct __AXUIElement(c_void);
pub type AXUIElementRef = *mut __AXUIElement;

// ── AXError ──────────────────────────────────────────────────────────────────

pub type AXError = c_int;
pub const kAXErrorSuccess: AXError = 0;
pub const kAXErrorFailure: AXError = -25200;
pub const kAXErrorIllegalArgument: AXError = -25201;
pub const kAXErrorInvalidUIElement: AXError = -25202;
pub const kAXErrorInvalidUIElementObserver: AXError = -25203;
pub const kAXErrorCannotComplete: AXError = -25204;
pub const kAXErrorAttributeUnsupported: AXError = -25205;
pub const kAXErrorActionUnsupported: AXError = -25206;
pub const kAXErrorNotificationUnsupported: AXError = -25207;
pub const kAXErrorNotImplemented: AXError = -25208;
pub const kAXErrorNotificationAlreadyRegistered: AXError = -25209;
pub const kAXErrorNotificationNotRegistered: AXError = -25210;
pub const kAXErrorAPIDisabled: AXError = -25211;
pub const kAXErrorNoValue: AXError = -25212;
pub const kAXErrorParameterizedAttributeUnsupported: AXError = -25213;
pub const kAXErrorNotEnoughPrecision: AXError = -25214;

// ── AXValue opaque type ──────────────────────────────────────────────────────

#[repr(C)]
pub struct __AXValue(c_void);
pub type AXValueRef = *mut __AXValue;

pub type AXValueType = c_int;
pub const kAXValueCGPointType: AXValueType = 1;
pub const kAXValueCGSizeType: AXValueType = 2;
pub const kAXValueCGRectType: AXValueType = 3;
pub const kAXValueCFRangeType: AXValueType = 4;
pub const kAXValueIllegalType: AXValueType = 1_000;

// ── Link to AXUIElement functions ────────────────────────────────────────────
#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    pub fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
    pub fn AXUIElementCopyAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: *mut CFTypeRef,
    ) -> AXError;
    pub fn AXUIElementCopyAttributeValues(
        element: AXUIElementRef,
        attribute: CFStringRef,
        index: CFIndex,
        max_values: CFIndex,
        values: *mut CFArrayRef,
    ) -> AXError;
    pub fn AXUIElementCopyAttributeNames(
        element: AXUIElementRef,
        names: *mut CFArrayRef,
    ) -> AXError;
    pub fn AXUIElementCopyActionNames(element: AXUIElementRef, names: *mut CFArrayRef) -> AXError;
    pub fn AXUIElementCopyElementAtPosition(
        application: AXUIElementRef,
        x: f32,
        y: f32,
        element: *mut AXUIElementRef,
    ) -> AXError;
    pub fn AXUIElementPerformAction(element: AXUIElementRef, action: CFStringRef) -> AXError;
    pub fn AXUIElementSetAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: CFTypeRef,
    ) -> AXError;
    pub fn AXUIElementIsAttributeSettable(
        element: AXUIElementRef,
        attribute: CFStringRef,
        settable: *mut u8,
    ) -> AXError;
    pub fn AXUIElementSetMessagingTimeout(
        element: AXUIElementRef,
        timeout_in_seconds: f32,
    ) -> AXError;
    pub fn AXUIElementGetTypeID() -> CFTypeID;
    pub fn AXIsProcessTrusted() -> bool;
    /// `AXIsProcessTrustedWithOptions(options)` — when called with
    /// `{kAXTrustedCheckOptionPrompt: true}` raises the system Accessibility
    /// prompt if the process isn't already trusted.  Returns the post-prompt
    /// trust state (may still be false if the user dismissed the prompt).
    pub fn AXIsProcessTrustedWithOptions(
        options: core_foundation::dictionary::CFDictionaryRef,
    ) -> bool;

    /// Private SPI: maps an AX window element to its CGWindowID.
    /// Stable since macOS 10.9.
    pub fn _AXUIElementGetWindow(element: AXUIElementRef, window_id: *mut u32) -> AXError;

    /// Private SPI: materializes an AX element from its 20-byte remote token
    /// (pid, 0, `'coco'`, element id). Reaches windows on other Spaces, which
    /// `AXWindows` omits. Used by alt-tab-macos for the same purpose.
    pub fn _AXUIElementCreateWithRemoteToken(
        token: core_foundation::data::CFDataRef,
    ) -> AXUIElementRef;
}

/// Hit-test one process's accessibility tree at a screen point. The returned
/// element is retained and must be released by the caller.
///
/// # Safety
///
/// The caller must release any returned element exactly once with `CFRelease`.
pub unsafe fn element_at_screen_position(pid: i32, x: f64, y: f64) -> Option<AXUIElementRef> {
    let application = AXUIElementCreateApplication(pid);
    if application.is_null() {
        return None;
    }
    let mut element = std::ptr::null_mut();
    let error = AXUIElementCopyElementAtPosition(application, x as f32, y as f32, &mut element);
    CFRelease(application as CFTypeRef);
    (error == kAXErrorSuccess && !element.is_null()).then_some(element)
}

// ── AXValue functions ────────────────────────────────────────────────────────
#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    pub fn AXValueCreate(the_type: AXValueType, value_ptr: *const c_void) -> AXValueRef;
    pub fn AXValueGetType(value: AXValueRef) -> AXValueType;
    pub fn AXValueGetValue(
        value: AXValueRef,
        the_type: AXValueType,
        value_ptr: *mut c_void,
    ) -> bool;
}

#[repr(C)]
struct CGPointValue {
    x: f64,
    y: f64,
}

#[repr(C)]
struct CGSizeValue {
    width: f64,
    height: f64,
}

#[repr(C)]
struct CFRangeValue {
    location: isize,
    length: isize,
}

// ── Helper functions ──────────────────────────────────────────────────────────

use core_foundation::{array::CFArray, base::TCFType, string::CFString as CFStr};

/// Whether an AX attribute is currently writable on this element.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn is_attribute_settable(element: AXUIElementRef, attr_name: &str) -> bool {
    let attr = CFStr::new(attr_name);
    let mut settable = 0_u8;
    AXUIElementIsAttributeSettable(element, attr.as_concrete_TypeRef(), &mut settable)
        == kAXErrorSuccess
        && settable != 0
}

/// Copy a string attribute from an AX element. Returns `None` on any error.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn copy_string_attr(element: AXUIElementRef, attr_name: &str) -> Option<String> {
    let attr = CFStr::new(attr_name);
    let mut value: CFTypeRef = std::ptr::null();
    let err = AXUIElementCopyAttributeValue(element, attr.as_concrete_TypeRef(), &mut value);
    if err != kAXErrorSuccess || value.is_null() {
        return None;
    }
    let cf_string_type_id = CFStr::type_id();
    if core_foundation::base::CFGetTypeID(value) != cf_string_type_id {
        CFRelease(value);
        return None;
    }
    let s = CFStr::wrap_under_create_rule(value as _);
    Some(s.to_string())
}

/// Copy the `AXURL` attribute (a `CFURL`) as its absolute URL string.
/// Returns `None` on any error or if the attribute is not a `CFURL`.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn copy_url_attr(element: AXUIElementRef) -> Option<String> {
    use core_foundation::url::CFURL;
    let attr = CFStr::new("AXURL");
    let mut value: CFTypeRef = std::ptr::null();
    let err = AXUIElementCopyAttributeValue(element, attr.as_concrete_TypeRef(), &mut value);
    if err != kAXErrorSuccess || value.is_null() {
        return None;
    }
    if core_foundation::base::CFGetTypeID(value) != CFURL::type_id() {
        CFRelease(value);
        return None;
    }
    let url = CFURL::wrap_under_create_rule(value as _);
    Some(url.absolute().get_string().to_string())
}

/// Copy a finite numeric attribute from an AX element as an `f64`. Returns
/// `None` on any error, if the attribute is not a `CFNumber`, or if its value
/// is non-finite (`NaN` / `±Inf`). SwiftUI sliders expose a
/// readable numeric `AXValue` even when that value is not settable — this lets
/// the stepping fallback read the control's current position for feedback.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn copy_number_attr(element: AXUIElementRef, attr_name: &str) -> Option<f64> {
    copy_number_attr_checked(element, attr_name).ok()
}

/// Copy a finite numeric attribute from an AX element while preserving AX
/// errors. Returns `Err(kAXErrorFailure)` if the attribute succeeds with a null
/// or non-`CFNumber` value, or one that cannot convert to a finite `f64`
/// (`NaN` / `±Inf`).
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn copy_number_attr_checked(
    element: AXUIElementRef,
    attr_name: &str,
) -> Result<f64, AXError> {
    use core_foundation::number::CFNumber;
    let attr = CFStr::new(attr_name);
    let mut value: CFTypeRef = std::ptr::null();
    let err = AXUIElementCopyAttributeValue(element, attr.as_concrete_TypeRef(), &mut value);
    if err != kAXErrorSuccess || value.is_null() {
        if !value.is_null() {
            CFRelease(value);
        }
        return Err(if err == kAXErrorSuccess {
            kAXErrorFailure
        } else {
            err
        });
    }
    let cf_number_type_id = CFNumber::type_id();
    if core_foundation::base::CFGetTypeID(value) != cf_number_type_id {
        CFRelease(value);
        return Err(kAXErrorFailure);
    }
    let n = CFNumber::wrap_under_create_rule(value as _);
    n.to_f64().filter(|v| v.is_finite()).ok_or(kAXErrorFailure)
}

/// Copy a boolean attribute from an AX element. Returns `None` on any error
/// or if the attribute is neither a `CFBoolean` nor a `CFNumber` (some apps
/// report AXEnabled/AXSelected as a 0/1 CFNumber instead of a CFBoolean).
///
/// # Safety
///
/// `element` must be a valid Accessibility object reference for the duration
/// of this call.
pub unsafe fn copy_bool_attr(element: AXUIElementRef, attr_name: &str) -> Option<bool> {
    use core_foundation::boolean::CFBoolean;
    use core_foundation::number::CFNumber;
    let attr = CFStr::new(attr_name);
    let mut value: CFTypeRef = std::ptr::null();
    let err = AXUIElementCopyAttributeValue(element, attr.as_concrete_TypeRef(), &mut value);
    if err != kAXErrorSuccess || value.is_null() {
        return None;
    }
    let type_id = core_foundation::base::CFGetTypeID(value);
    if type_id == CFBoolean::type_id() {
        let b = CFBoolean::wrap_under_create_rule(value as _);
        return Some(b.into());
    }
    if type_id == CFNumber::type_id() {
        let n = CFNumber::wrap_under_create_rule(value as _);
        return n.to_f64().map(|f| f != 0.0);
    }
    CFRelease(value);
    None
}

unsafe fn coerce_binary_value(value: CFTypeRef) -> Option<bool> {
    use core_foundation::boolean::CFBoolean;
    use core_foundation::number::CFNumber;
    let type_id = core_foundation::base::CFGetTypeID(value);
    if type_id == CFBoolean::type_id() {
        return Some(CFBoolean::wrap_under_get_rule(value as _).into());
    }
    if type_id == CFNumber::type_id() {
        return match CFNumber::wrap_under_get_rule(value as _).to_f64()? {
            0.0 => Some(false),
            1.0 => Some(true),
            _ => None,
        };
    }
    None
}

/// Read a boolean-valued AX attribute (CFBoolean, or a 0/1 CFNumber).
///
/// # Safety
///
/// `element` must be a valid, retained `AXUIElementRef` for the duration of
/// the call.
pub unsafe fn copy_binary_attr(element: AXUIElementRef, attr_name: &str) -> Option<bool> {
    let attr = CFStr::new(attr_name);
    let mut value: CFTypeRef = std::ptr::null();
    let err = AXUIElementCopyAttributeValue(element, attr.as_concrete_TypeRef(), &mut value);
    if err != kAXErrorSuccess || value.is_null() {
        return None;
    }
    let result = coerce_binary_value(value);
    CFRelease(value);
    result
}

/// A copied AX attribute represented for both existing string-only consumers
/// and the wider structured control-state response.
#[derive(Debug, PartialEq, Eq)]
pub struct StringishAttrValue {
    /// Present only when the source value was a CFString.
    pub string_value: Option<String>,
    /// CFString as-is, CFNumber as text, or CFBoolean as `"1"` / `"0"`.
    pub state_value: String,
}

/// Convert a borrowed CF value without taking ownership of it.
pub(crate) unsafe fn coerce_stringish_value(value: CFTypeRef) -> Option<StringishAttrValue> {
    use core_foundation::boolean::CFBoolean;
    use core_foundation::number::CFNumber;
    let type_id = core_foundation::base::CFGetTypeID(value);
    if type_id == CFStr::type_id() {
        let string = CFStr::wrap_under_get_rule(value as _).to_string();
        return Some(StringishAttrValue {
            string_value: Some(string.clone()),
            state_value: string,
        });
    }
    if type_id == CFNumber::type_id() {
        let n = CFNumber::wrap_under_get_rule(value as _);
        let f = n.to_f64()?;
        let state_value = if f == f.trunc() && f.abs() < 1e15 {
            format!("{}", f as i64)
        } else {
            format!("{f}")
        };
        return Some(StringishAttrValue {
            string_value: None,
            state_value,
        });
    }
    if type_id == CFBoolean::type_id() {
        let b = CFBoolean::wrap_under_get_rule(value as _);
        return Some(StringishAttrValue {
            string_value: None,
            state_value: if bool::from(b) {
                "1".into()
            } else {
                "0".into()
            },
        });
    }
    None
}

/// Copy an attribute that may be a `CFString`, `CFNumber`, or `CFBoolean`.
///
/// The returned pair lets the tree walker preserve its historical CFString-only
/// markdown while using the same single AX read for structured control state.
/// Numbers render without a trailing `.0` when integral (`8`, not `8.0`), and
/// booleans render as `1`/`0` to match AppKit's two-state controls.
///
/// # Safety
///
/// `element` must be a valid Accessibility object reference for the duration
/// of this call.
pub unsafe fn copy_stringish_attr(
    element: AXUIElementRef,
    attr_name: &str,
) -> Option<StringishAttrValue> {
    let attr = CFStr::new(attr_name);
    let mut value: CFTypeRef = std::ptr::null();
    let err = AXUIElementCopyAttributeValue(element, attr.as_concrete_TypeRef(), &mut value);
    if err != kAXErrorSuccess || value.is_null() {
        return None;
    }
    let result = coerce_stringish_value(value);
    CFRelease(value);
    result
}

/// Whether a failed `AXUIElementCopyActionNames` call proves the element
/// exposes no actions, rather than failing to answer (timeout, stale handle,
/// API disabled, or generic failure).
pub(crate) fn is_absent_action_names_error(error: AXError) -> bool {
    matches!(
        error,
        kAXErrorNoValue
            | kAXErrorAttributeUnsupported
            | kAXErrorActionUnsupported
            | kAXErrorNotImplemented
    )
}

/// Get the action names for an AX element, preserving AX errors so callers can
/// distinguish an empty action list from an IPC failure or stale handle.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn copy_action_names_checked(element: AXUIElementRef) -> Result<Vec<String>, AXError> {
    let mut names: CFArrayRef = std::ptr::null_mut();
    let err = AXUIElementCopyActionNames(element, &mut names);
    if err != kAXErrorSuccess || names.is_null() {
        if !names.is_null() {
            CFRelease(names as CFTypeRef);
        }
        return Err(if err == kAXErrorSuccess {
            kAXErrorFailure
        } else {
            err
        });
    }
    // Use CFArray<CFStr> (the typed wrapper) to satisfy FromVoid bound.
    let arr = CFArray::<CFStr>::wrap_under_create_rule(names);
    Ok((0..arr.len())
        .filter_map(|i| {
            let cf = arr.get(i)?;
            Some(cf.to_string())
        })
        .collect())
}

/// Get the action names for an AX element.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn copy_action_names(element: AXUIElementRef) -> Vec<String> {
    copy_action_names_checked(element).unwrap_or_default()
}

/// Validate an AX screen frame `[x, y, width, height]`, rejecting non-finite
/// coordinates or dimensions and negative extents while preserving valid
/// negative multi-monitor origins and zero-extent slivers.
pub(crate) fn finite_screen_frame(x: f64, y: f64, w: f64, h: f64) -> Option<[f64; 4]> {
    (x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite() && w >= 0.0 && h >= 0.0)
        .then_some([x, y, w, h])
}

/// Validate a non-empty AX screen rect `[x, y, width, height]` with finite
/// components and extents of at least one point.
pub(crate) fn finite_screen_rect(x: f64, y: f64, w: f64, h: f64) -> Option<[f64; 4]> {
    finite_screen_frame(x, y, w, h).filter(|[_, _, w, h]| *w >= 1.0 && *h >= 1.0)
}

pub(crate) fn finite_screen_center([x, y, w, h]: [f64; 4]) -> Option<(f64, f64)> {
    let cx = x + w / 2.0;
    let cy = y + h / 2.0;
    (cx.is_finite() && cy.is_finite()).then_some((cx, cy))
}

/// Read the on-screen center of an AX element (AXPosition + AXSize → center).
/// Returns `(cx, cy)` in screen coordinates, or `None` if either attribute
/// is unavailable, non-finite, or the element is smaller than one point.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn element_screen_center(element: AXUIElementRef) -> Option<(f64, f64)> {
    element_screen_rect(element).and_then(finite_screen_center)
}

/// Read the on-screen bounding rect of an AX element.
/// Returns `[x, y, width, height]` in screen coordinates (top-left origin), or
/// `None` if either attribute is unavailable, non-finite, or smaller than one
/// point.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn element_screen_rect(element: AXUIElementRef) -> Option<[f64; 4]> {
    element_screen_frame(element).and_then(|[x, y, w, h]| finite_screen_rect(x, y, w, h))
}

/// Like [`element_screen_rect`] but keeps an empty frame. Chromium reports
/// an element scrolled out of its container as a zero-height (or 1 pt)
/// sliver clamped to the container's edge; reveal scrolling needs those.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn element_screen_frame(element: AXUIElementRef) -> Option<[f64; 4]> {
    // AXPosition → CGPoint
    let pos_attr = CFStr::new("AXPosition");
    let mut pos_ref: CFTypeRef = std::ptr::null();
    let err = AXUIElementCopyAttributeValue(element, pos_attr.as_concrete_TypeRef(), &mut pos_ref);
    if err != kAXErrorSuccess || pos_ref.is_null() {
        return None;
    }
    #[repr(C)]
    struct CGPoint {
        x: f64,
        y: f64,
    }
    let mut pos = CGPoint { x: 0.0, y: 0.0 };
    let ok = AXValueGetValue(
        pos_ref as AXValueRef,
        kAXValueCGPointType,
        &mut pos as *mut _ as *mut std::ffi::c_void,
    );
    CFRelease(pos_ref);
    if !ok {
        return None;
    }

    // AXSize → CGSize
    let sz_attr = CFStr::new("AXSize");
    let mut sz_ref: CFTypeRef = std::ptr::null();
    let err2 = AXUIElementCopyAttributeValue(element, sz_attr.as_concrete_TypeRef(), &mut sz_ref);
    if err2 != kAXErrorSuccess || sz_ref.is_null() {
        return None;
    }
    #[repr(C)]
    struct CGSize {
        w: f64,
        h: f64,
    }
    let mut sz = CGSize { w: 0.0, h: 0.0 };
    let ok2 = AXValueGetValue(
        sz_ref as AXValueRef,
        kAXValueCGSizeType,
        &mut sz as *mut _ as *mut std::ffi::c_void,
    );
    CFRelease(sz_ref);
    if !ok2 {
        return None;
    }

    finite_screen_frame(pos.x, pos.y, sz.w, sz.h)
}

/// Get the focused UI element of a running application by pid.
/// Returns a retained `AXUIElementRef` that the caller must release, or `None`.
///
/// # Safety
///
/// The caller must release any returned element exactly once with `CFRelease`.
pub unsafe fn focused_element_of_pid(pid: i32) -> Option<AXUIElementRef> {
    let app = AXUIElementCreateApplication(pid);
    if app.is_null() {
        return None;
    }
    let attr = CFStr::new("AXFocusedUIElement");
    let mut value: CFTypeRef = std::ptr::null();
    let err = AXUIElementCopyAttributeValue(app, attr.as_concrete_TypeRef(), &mut value);
    CFRelease(app as CFTypeRef);
    if err != kAXErrorSuccess || value.is_null() {
        return None;
    }
    let ax_type_id = AXUIElementGetTypeID();
    if core_foundation::base::CFGetTypeID(value) != ax_type_id {
        CFRelease(value);
        return None;
    }
    // Already retained by CopyAttributeValue — hand the raw pointer to the caller.
    Some(value as AXUIElementRef)
}

/// The application's focused AX window, as the ids it answers to: a focused
/// sheet (Finder's Go to Folder, a Save sheet) is both itself and the window
/// it is attached to, because keys addressed to that window go to the sheet.
///
/// This is a narrow read-only proof used before global keyboard delivery: an
/// already focused exact window must not be re-activated, because doing so can
/// make a focus-proxy renderer drop its current key target.
pub fn focused_window_id_of_pid(pid: i32) -> Option<super::exact_target::AxWindowId> {
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return None;
        }
        let window = copy_element_attr(app, "AXFocusedWindow");
        CFRelease(app as CFTypeRef);
        let window = window?;
        let window_id = super::exact_target::owning_window_id(window);
        CFRelease(window as CFTypeRef);
        window_id
    }
}

/// Put `pid`'s focused window (else its main window) back on top of the
/// window order through the app's own `AXRaise`.
///
/// For the frontmost app this reorders without an activation: the app orders
/// its own window, so it never resigns or regains active status and its key
/// window does not change. `NSRunningApplication.activate` from the daemon,
/// the alternative, is only a request under cooperative activation; Chromium
/// keeps its window above it, and when it is honoured the user's app gets a
/// fresh `didBecomeActive`.
///
/// When `pid` is this process, the raise runs on the AppKit main queue.
pub fn raise_focused_window_of_pid(pid: i32) -> bool {
    raise_focused_window_of_pid_if(pid, || true)
}

/// [`raise_focused_window_of_pid`], raising only if `proceed` still holds
/// once the window is found, right before `AXRaise`.
pub fn raise_focused_window_of_pid_if(
    pid: i32,
    proceed: impl Fn() -> bool + Send + 'static,
) -> bool {
    super::main_thread::run_ax_mutation(pid, OWN_WINDOW_RAISE_TIMEOUT, move || {
        raise_focused_window_of_pid_here(pid, &proceed)
    })
    .unwrap_or(false)
}

/// Bound on waiting for the main queue to raise one of this process's own
/// windows; a stalled main thread must not hang the calling worker.
const OWN_WINDOW_RAISE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

fn raise_focused_window_of_pid_here(pid: i32, proceed: &dyn Fn() -> bool) -> bool {
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return false;
        }
        // A busy app must not stall the caller's order watch.
        AXUIElementSetMessagingTimeout(app, 0.25);
        let window = copy_element_attr(app, "AXFocusedWindow")
            .or_else(|| copy_element_attr(app, "AXMainWindow"));
        CFRelease(app as CFTypeRef);
        let Some(window) = window else {
            return false;
        };
        AXUIElementSetMessagingTimeout(window, 0.25);
        let raised = proceed() && perform_action(window, "AXRaise") == kAXErrorSuccess;
        CFRelease(window as CFTypeRef);
        raised
    }
}

/// Raise exactly the window of `pid` whose CGWindowID is `window_id`, and ask
/// the app to make it main and focused. Within an already frontmost app this
/// is what moves the key window between siblings; a front-process change on
/// its own leaves AppKit's key window where it was. No other window of the
/// process is addressed.
///
/// When `pid` is this process, the raise runs on the AppKit main queue.
pub fn raise_exact_window_of_pid(pid: i32, window_id: u32) -> bool {
    super::main_thread::run_ax_mutation(pid, OWN_WINDOW_RAISE_TIMEOUT, move || {
        raise_exact_window_of_pid_here(pid, window_id)
    })
    .unwrap_or(false)
}

fn raise_exact_window_of_pid_here(pid: i32, window_id: u32) -> bool {
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return false;
        }
        let mut target = None;
        for window in copy_ax_windows(app) {
            if target.is_none() && ax_get_window_id(window) == Some(window_id) {
                target = Some(window);
            } else {
                CFRelease(window as CFTypeRef);
            }
        }
        CFRelease(app as CFTypeRef);
        let Some(target) = target else {
            return false;
        };
        let raised = perform_action(target, "AXRaise") == kAXErrorSuccess;
        let main = set_bool_attr_true(target, "AXMain") == kAXErrorSuccess;
        let focused = set_bool_attr_true(target, "AXFocused") == kAXErrorSuccess;
        CFRelease(target as CFTypeRef);
        raised || main || focused
    }
}

/// The CGWindowID of the window that holds `pid`'s focused UI element
/// (`AXFocusedUIElement` → `AXWindow`). `None` when the app reports no focused
/// element: a LibreOffice that has never been active names a focused window
/// but has no focused element, and drops every key posted to it.
pub fn focused_element_window_id_of_pid(pid: i32) -> Option<u32> {
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return None;
        }
        let element = copy_element_attr(app, "AXFocusedUIElement");
        CFRelease(app as CFTypeRef);
        let element = element?;
        let window = copy_element_attr(element, "AXWindow");
        CFRelease(element as CFTypeRef);
        let window = window?;
        let window_id = ax_get_window_id(window);
        CFRelease(window as CFTypeRef);
        window_id
    }
}

/// Whether `pid`'s keyboard focus is in an inline editor of `target`: a text
/// field drawn in its own WindowServer window whose parent is `target`.
/// Finder's rename field is one: its AX parent is the application (it has no
/// `AXWindow`), so only WindowServer's parent record ties it to the window.
pub fn inline_editor_open(pid: i32, target: u32) -> bool {
    let (role, window) = focused_role_and_window(pid);
    is_inline_editor(
        role.as_deref(),
        window,
        target,
        crate::input::skylight::window_parent_id,
    )
}

/// The role and own WindowServer window of `pid`'s focused element.
fn focused_role_and_window(pid: i32) -> (Option<String>, Option<u32>) {
    // Short reads: a busy app must not stretch foreground delivery.
    const READ_TIMEOUT_SECONDS: f32 = 0.2;
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return (None, None);
        }
        AXUIElementSetMessagingTimeout(app, READ_TIMEOUT_SECONDS);
        let element = copy_element_attr(app, "AXFocusedUIElement");
        CFRelease(app as CFTypeRef);
        let Some(element) = element else {
            return (None, None);
        };
        AXUIElementSetMessagingTimeout(element, READ_TIMEOUT_SECONDS);
        let role = copy_string_attr(element, "AXRole");
        let window = ax_get_window_id(element);
        CFRelease(element as CFTypeRef);
        (role, window)
    }
}

/// [`inline_editor_open`]'s decision, with an injectable WindowServer parent
/// lookup.
fn is_inline_editor(
    role: Option<&str>,
    window: Option<u32>,
    target: u32,
    parent_of: impl Fn(u32) -> Option<u32>,
) -> bool {
    role == Some("AXTextField")
        && window.is_some_and(|window| window != target && parent_of(window) == Some(target))
}

/// Get the children of an AX element.
///
/// # Safety
///
/// `element` must be valid, and the caller must release every returned element.
pub unsafe fn copy_children(element: AXUIElementRef) -> Vec<AXUIElementRef> {
    copy_children_checked(element).unwrap_or_default()
}

/// Copy children while preserving read failures for mutation admission.
///
/// # Safety
/// `element` must be valid; release every element in a successful result.
pub unsafe fn copy_children_checked(
    element: AXUIElementRef,
) -> Result<Vec<AXUIElementRef>, AXError> {
    copy_element_array_attr(element, "AXChildren")
}

/// Copy an attribute that holds an array of AX elements, such as `AXChildren`
/// or `AXVisibleRows`.
///
/// # Safety
/// `element` must be valid; release every element in a successful result.
pub(crate) unsafe fn copy_element_array_attr(
    element: AXUIElementRef,
    attr_name: &str,
) -> Result<Vec<AXUIElementRef>, AXError> {
    let attr = CFStr::new(attr_name);
    let mut value: CFTypeRef = std::ptr::null();
    let err = AXUIElementCopyAttributeValue(element, attr.as_concrete_TypeRef(), &mut value);
    if err != kAXErrorSuccess || value.is_null() {
        return Err(if err == kAXErrorSuccess {
            kAXErrorFailure
        } else {
            err
        });
    }
    retained_elements(value)
}

/// Get at most the first `max` children of an AX element. Only those are
/// read from the application.
///
/// # Safety
///
/// `element` must be valid, and the caller must release every returned element.
pub unsafe fn copy_children_limited(element: AXUIElementRef, max: usize) -> Vec<AXUIElementRef> {
    let attr = CFStr::new("AXChildren");
    let mut value: CFArrayRef = std::ptr::null();
    let err = AXUIElementCopyAttributeValues(
        element,
        attr.as_concrete_TypeRef(),
        0,
        CFIndex::try_from(max).unwrap_or(CFIndex::MAX),
        &mut value,
    );
    if err != kAXErrorSuccess || value.is_null() {
        return vec![];
    }
    retained_elements(value as CFTypeRef).unwrap_or_default()
}

/// The AX elements of a +1 `CFArray`, each retained for the caller. Consumes
/// `value`; anything else is released and is an error.
unsafe fn retained_elements(value: CFTypeRef) -> Result<Vec<AXUIElementRef>, AXError> {
    let cf_array_type_id = CFArray::<CFTypeRef>::type_id();
    if core_foundation::base::CFGetTypeID(value) != cf_array_type_id {
        CFRelease(value);
        return Err(kAXErrorFailure);
    }
    let arr = CFArray::<CFTypeRef>::wrap_under_create_rule(value as _);
    let ax_type_id = AXUIElementGetTypeID();
    Ok((0..arr.len())
        .filter_map(|i| {
            let item = *arr.get(i)?;
            if core_foundation::base::CFGetTypeID(item) == ax_type_id {
                // Retain so we own it — caller is responsible for releasing.
                CFRetain(item);
                Some(item as AXUIElementRef)
            } else {
                None
            }
        })
        .collect())
}

/// Copy an AX element-valued attribute. The returned element is retained and
/// must be released by the caller.
///
/// # Safety
///
/// `element` must be valid, and the caller must release any returned element.
pub unsafe fn copy_element_attr(
    element: AXUIElementRef,
    attr_name: &str,
) -> Option<AXUIElementRef> {
    let attr = CFStr::new(attr_name);
    let mut value: CFTypeRef = std::ptr::null();
    let err = AXUIElementCopyAttributeValue(element, attr.as_concrete_TypeRef(), &mut value);
    if err != kAXErrorSuccess || value.is_null() {
        return None;
    }
    if core_foundation::base::CFGetTypeID(value) != AXUIElementGetTypeID() {
        CFRelease(value);
        return None;
    }
    Some(value as AXUIElementRef)
}

/// Whether `element` answers a read of `attr_name` with no value or as
/// unsupported. A failed read is not an absence.
///
/// # Safety
///
/// `element` must be a valid `AXUIElementRef`.
pub unsafe fn attr_is_absent(element: AXUIElementRef, attr_name: &str) -> bool {
    let attr = CFStr::new(attr_name);
    let mut value: CFTypeRef = std::ptr::null();
    let err = AXUIElementCopyAttributeValue(element, attr.as_concrete_TypeRef(), &mut value);
    if !value.is_null() {
        CFRelease(value);
    }
    err == kAXErrorNoValue || err == kAXErrorAttributeUnsupported
}

/// Whether `element` no longer exists: a read answers `kAXErrorInvalidUIElement`.
///
/// # Safety
///
/// `element` must be a valid (retained) `AXUIElementRef`.
pub unsafe fn element_destroyed(element: AXUIElementRef) -> bool {
    let attr = CFStr::new("AXRole");
    let mut value: CFTypeRef = std::ptr::null();
    let err = AXUIElementCopyAttributeValue(element, attr.as_concrete_TypeRef(), &mut value);
    if !value.is_null() {
        CFRelease(value);
    }
    err == kAXErrorInvalidUIElement
}

/// Perform an AX action using a string attribute name.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn perform_action(element: AXUIElementRef, action_name: &str) -> AXError {
    let action = CFStr::new(action_name);
    AXUIElementPerformAction(element, action.as_concrete_TypeRef())
}

/// Set an AX attribute to a CFString value.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn set_string_attr(element: AXUIElementRef, attr_name: &str, value: &str) -> AXError {
    let attr = CFStr::new(attr_name);
    let cf_value = CFStr::new(value);
    AXUIElementSetAttributeValue(element, attr.as_concrete_TypeRef(), cf_value.as_CFTypeRef())
}

/// Set an AX attribute to a CFNumber (double) value. Numeric controls — most
/// notably `AXSlider` (NSSlider) and `AXStepper` — expose a numeric `AXValue`
/// reject a `CFString` write — `-25200` (kAXErrorFailure, observed live on a
/// SwiftUI `AXSlider`) or `-25201` (kAXErrorIllegalArgument); only a `CFNumber`
/// is accepted. Text fields, by contrast, take a `CFString`.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn set_number_attr(element: AXUIElementRef, attr_name: &str, value: f64) -> AXError {
    use core_foundation::number::CFNumber;
    let attr = CFStr::new(attr_name);
    let cf_value = CFNumber::from(value);
    AXUIElementSetAttributeValue(element, attr.as_concrete_TypeRef(), cf_value.as_CFTypeRef())
}

/// Set an AX CGPoint attribute such as `AXPosition`.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn set_point_attr(element: AXUIElementRef, attr_name: &str, x: f64, y: f64) -> AXError {
    let attr = CFStr::new(attr_name);
    let point = CGPointValue { x, y };
    let value = AXValueCreate(
        kAXValueCGPointType,
        &point as *const CGPointValue as *const c_void,
    );
    if value.is_null() {
        return kAXErrorFailure;
    }
    let result =
        AXUIElementSetAttributeValue(element, attr.as_concrete_TypeRef(), value as CFTypeRef);
    CFRelease(value as CFTypeRef);
    result
}

/// Set an AX CGSize attribute such as `AXSize`.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn set_size_attr(
    element: AXUIElementRef,
    attr_name: &str,
    width: f64,
    height: f64,
) -> AXError {
    let attr = CFStr::new(attr_name);
    let size = CGSizeValue { width, height };
    let value = AXValueCreate(
        kAXValueCGSizeType,
        &size as *const CGSizeValue as *const c_void,
    );
    if value.is_null() {
        return kAXErrorFailure;
    }
    let result =
        AXUIElementSetAttributeValue(element, attr.as_concrete_TypeRef(), value as CFTypeRef);
    CFRelease(value as CFTypeRef);
    result
}

/// Set an AX CFRange attribute such as `AXSelectedTextRange`.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn set_range_attr(
    element: AXUIElementRef,
    attr_name: &str,
    location: isize,
    length: isize,
) -> AXError {
    let attr = CFStr::new(attr_name);
    let range = CFRangeValue { location, length };
    let value = AXValueCreate(
        kAXValueCFRangeType,
        &range as *const CFRangeValue as *const c_void,
    );
    if value.is_null() {
        return kAXErrorFailure;
    }
    let result =
        AXUIElementSetAttributeValue(element, attr.as_concrete_TypeRef(), value as CFTypeRef);
    CFRelease(value as CFTypeRef);
    result
}

/// Set an AX attribute to a CFBoolean true value.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn set_bool_attr_true(element: AXUIElementRef, attr_name: &str) -> AXError {
    set_bool_attr(element, attr_name, true)
}

/// # Safety
/// The element must remain live throughout the call.
pub(crate) unsafe fn set_bool_attr(
    element: AXUIElementRef,
    attr_name: &str,
    value: bool,
) -> AXError {
    use core_foundation::boolean::CFBoolean;
    let attr = CFStr::new(attr_name);
    let boolean = CFBoolean::from(value);
    AXUIElementSetAttributeValue(element, attr.as_concrete_TypeRef(), boolean.as_CFTypeRef())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessibilityOptIn {
    ManualAccessibility,
    EnhancedUserInterface,
    /// `AXManualAccessibility` is unsupported and the app is neither Chromium
    /// nor Electron: nothing was written, and nothing needs enabling.
    NotNeeded,
    /// The app rejected the `AXEnhancedUserInterface` write, yet reads it back as set.
    Deferred,
    /// The app rejected both attributes.
    Refused,
    NotAccepted,
}

/// Signal to a Chromium/Electron application root that a real assistive client
/// is present so it materializes its full web-content accessibility tree.
///
/// `AXManualAccessibility` is the modern opt-in with no screen-reader side
/// effects; `AXEnhancedUserInterface` is the legacy fallback some Electron
/// builds expose instead (the modern attribute returns
/// `kAXErrorAttributeUnsupported` on those builds). Native AppKit and Catalyst
/// apps also accept the legacy attribute and switch into screen-reader mode
/// for the rest of their life, so it is written only when
/// `is_chromium_family` says the app is Chromium or Electron.
///
/// # Safety
///
/// `app_element` must be a valid, live application `AXUIElementRef`.
pub unsafe fn enable_chromium_accessibility(
    app_element: AXUIElementRef,
    is_chromium_family: impl FnOnce() -> bool,
) -> AccessibilityOptIn {
    choose_accessibility_opt_in(
        |attr| set_bool_attr_true(app_element, attr),
        is_chromium_family,
        |attr| copy_bool_attr(app_element, attr) == Some(true),
    )
}

fn choose_accessibility_opt_in(
    mut set_true: impl FnMut(&str) -> AXError,
    is_chromium_family: impl FnOnce() -> bool,
    reads_true: impl FnOnce(&str) -> bool,
) -> AccessibilityOptIn {
    let manual = set_true("AXManualAccessibility");
    if manual == kAXErrorSuccess {
        return AccessibilityOptIn::ManualAccessibility;
    }
    if manual != kAXErrorAttributeUnsupported {
        // A transient error (e.g. timeout / app busy) rather than a hard
        // "this app has no such attribute" — don't bother with the legacy
        // fallback, and don't claim enablement happened.
        return AccessibilityOptIn::NotAccepted;
    }
    if !is_chromium_family() {
        return AccessibilityOptIn::NotNeeded;
    }
    if set_true("AXEnhancedUserInterface") == kAXErrorSuccess {
        AccessibilityOptIn::EnhancedUserInterface
    } else if reads_true("AXEnhancedUserInterface") {
        AccessibilityOptIn::Deferred
    } else {
        AccessibilityOptIn::Refused
    }
}

/// Get the CGWindowID of an AX window element via the private `_AXUIElementGetWindow` SPI.
/// Returns `None` if the element is not a composited window.
///
/// # Safety
///
/// `element` must be a valid, live window `AXUIElementRef`.
pub unsafe fn ax_get_window_id(element: AXUIElementRef) -> Option<u32> {
    let mut wid: u32 = 0;
    let err = _AXUIElementGetWindow(element, &mut wid);
    if err == kAXErrorSuccess && wid != 0 {
        Some(wid)
    } else {
        None
    }
}

/// Read the `AXWindows` attribute of an application element.
/// Unlike `AXChildren`, this returns the window list regardless of whether
/// the app is frontmost. Returns a Vec of retained AXUIElementRefs.
///
/// # Safety
///
/// `element` must be valid, and the caller must release every returned element.
pub unsafe fn copy_ax_windows(element: AXUIElementRef) -> Vec<AXUIElementRef> {
    copy_ax_windows_or_error(element).unwrap_or_default()
}

/// # Safety
///
/// `element` must be valid, and the caller must release every returned element.
pub unsafe fn copy_ax_windows_or_error(
    element: AXUIElementRef,
) -> Result<Vec<AXUIElementRef>, AXError> {
    let attr = CFStr::new("AXWindows");
    let mut value: CFTypeRef = std::ptr::null();
    let err = AXUIElementCopyAttributeValue(element, attr.as_concrete_TypeRef(), &mut value);
    if err != kAXErrorSuccess {
        return Err(err);
    }
    if value.is_null() {
        return Ok(vec![]);
    }
    let cf_array_type_id = CFArray::<CFTypeRef>::type_id();
    if core_foundation::base::CFGetTypeID(value) != cf_array_type_id {
        CFRelease(value);
        return Ok(vec![]);
    }
    let arr = CFArray::<CFTypeRef>::wrap_under_create_rule(value as _);
    let ax_type_id = AXUIElementGetTypeID();
    Ok((0..arr.len())
        .filter_map(|i| {
            let item = *arr.get(i)?;
            if core_foundation::base::CFGetTypeID(item) == ax_type_id {
                CFRetain(item);
                Some(item as AXUIElementRef)
            } else {
                None
            }
        })
        .collect())
}

pub fn ax_error_name(error: AXError) -> &'static str {
    match error {
        kAXErrorFailure => "kAXErrorFailure",
        kAXErrorIllegalArgument => "kAXErrorIllegalArgument",
        kAXErrorInvalidUIElement => "kAXErrorInvalidUIElement",
        kAXErrorInvalidUIElementObserver => "kAXErrorInvalidUIElementObserver",
        kAXErrorCannotComplete => "kAXErrorCannotComplete",
        kAXErrorAttributeUnsupported => "kAXErrorAttributeUnsupported",
        kAXErrorActionUnsupported => "kAXErrorActionUnsupported",
        kAXErrorNotificationUnsupported => "kAXErrorNotificationUnsupported",
        kAXErrorNotImplemented => "kAXErrorNotImplemented",
        kAXErrorNotificationAlreadyRegistered => "kAXErrorNotificationAlreadyRegistered",
        kAXErrorNotificationNotRegistered => "kAXErrorNotificationNotRegistered",
        kAXErrorAPIDisabled => "kAXErrorAPIDisabled",
        kAXErrorNoValue => "kAXErrorNoValue",
        kAXErrorParameterizedAttributeUnsupported => "kAXErrorParameterizedAttributeUnsupported",
        kAXErrorNotEnoughPrecision => "kAXErrorNotEnoughPrecision",
        _ => "unknown AXError",
    }
}

/// CGWindowIDs of `pid`'s `AXWindows`, or `None` when that list cannot be
/// read: the process is not trusted for Accessibility, the app does not
/// answer within a short timeout, or AX reports an error. `None` means
/// "unknown", never "no windows", so callers must not treat it as proof that a
/// window lacks an AX counterpart.
pub fn ax_window_ids_of_pid(pid: i32) -> Option<std::collections::HashSet<u32>> {
    unsafe {
        if !AXIsProcessTrusted() {
            return None;
        }
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return None;
        }
        AXUIElementSetMessagingTimeout(app, AX_WINDOW_IDS_TIMEOUT_SECONDS);
        let attr = CFStr::new("AXWindows");
        let mut value: CFTypeRef = std::ptr::null();
        let err = AXUIElementCopyAttributeValue(app, attr.as_concrete_TypeRef(), &mut value);
        CFRelease(app as CFTypeRef);
        if err != kAXErrorSuccess || value.is_null() {
            return None;
        }
        if core_foundation::base::CFGetTypeID(value) != CFArray::<CFTypeRef>::type_id() {
            CFRelease(value);
            return None;
        }
        let arr = CFArray::<CFTypeRef>::wrap_under_create_rule(value as _);
        let ax_type_id = AXUIElementGetTypeID();
        Some(
            (0..arr.len())
                .filter_map(|i| {
                    let item = *arr.get(i)?;
                    (core_foundation::base::CFGetTypeID(item) == ax_type_id)
                        .then(|| ax_get_window_id(item as AXUIElementRef))
                        .flatten()
                })
                .collect(),
        )
    }
}

/// AX messaging timeout for [`ax_window_ids_of_pid`], in seconds. Window
/// enumeration calls it once per app, so a hung app must not stall it.
const AX_WINDOW_IDS_TIMEOUT_SECONDS: f32 = 0.25;

/// Highest AX element id probed when looking for an off-Space window.
/// Window elements are allocated early in an app's lifetime (Calculator's
/// main window is id 42); alt-tab-macos probes the same order of magnitude.
const MAX_REMOTE_TOKEN_ELEMENT_ID: u64 = 2_000;

/// Wall-clock ceiling for finding an off-Space window, shared by the attribute
/// lookup and the remote-token probe, so an unresponsive app cannot stall a
/// snapshot or an action decision.
const REMOTE_TOKEN_PROBE_DEADLINE: std::time::Duration = std::time::Duration::from_millis(300);

/// Per-candidate AX messaging timeout during the probe, in seconds.
const REMOTE_TOKEN_CANDIDATE_TIMEOUT_SECONDS: f32 = 0.05;

/// The 20-byte remote token AX uses to identify one element of `pid`.
fn remote_token_bytes(pid: i32, element_id: u64) -> [u8; 20] {
    const COCOA_TOKEN_MAGIC: i32 = 0x636f_636f; // 'coco'
    let mut token = [0u8; 20];
    token[0..4].copy_from_slice(&pid.to_ne_bytes());
    token[8..12].copy_from_slice(&COCOA_TOKEN_MAGIC.to_ne_bytes());
    token[12..20].copy_from_slice(&element_id.to_ne_bytes());
    token
}

/// Sets `element`'s AX messaging timeout to the time left before `deadline`,
/// at most `ceiling` seconds when given. Returns false, leaving the timeout
/// alone, once the deadline has passed.
///
/// # Safety
///
/// `element` must be a valid AX element.
unsafe fn cap_messaging_timeout(
    element: AXUIElementRef,
    deadline: std::time::Instant,
    ceiling: Option<f32>,
) -> bool {
    let left = deadline.saturating_duration_since(std::time::Instant::now());
    if left.is_zero() {
        return false;
    }
    let seconds = left.as_secs_f32();
    AXUIElementSetMessagingTimeout(element, ceiling.map_or(seconds, |c| seconds.min(c)));
    true
}

/// Whether `element` is an `AXWindow` whose CGWindowID is `window_id`, with
/// each of the two reads capped to the time left before `deadline`.
///
/// # Safety
///
/// `element` must be a valid AX element.
unsafe fn is_window_with_id(
    element: AXUIElementRef,
    window_id: u32,
    deadline: std::time::Instant,
    ceiling: Option<f32>,
) -> bool {
    cap_messaging_timeout(element, deadline, ceiling)
        && copy_string_attr(element, "AXRole").as_deref() == Some("AXWindow")
        && cap_messaging_timeout(element, deadline, ceiling)
        && ax_get_window_id(element) == Some(window_id)
}

/// Find the `AXWindow` element for `window_id` when `AXWindows` omits it —
/// macOS drops windows on other Spaces from that list. Probes the app's AX
/// element ids through `_AXUIElementCreateWithRemoteToken` and returns only an
/// element whose role is `AXWindow` AND whose `_AXUIElementGetWindow` equals
/// `window_id`, so the result is exactly as strong as an `AXWindows` match.
/// Returns a retained element the caller must release.
///
/// # Safety
///
/// The caller must release any returned element exactly once with `CFRelease`.
pub unsafe fn copy_ax_window_by_remote_token(
    pid: i32,
    window_id: u32,
    deadline: std::time::Instant,
) -> Option<AXUIElementRef> {
    for element_id in 0..MAX_REMOTE_TOKEN_ELEMENT_ID {
        if std::time::Instant::now() > deadline {
            return None;
        }
        let token =
            core_foundation::data::CFData::from_buffer(&remote_token_bytes(pid, element_id));
        let element = _AXUIElementCreateWithRemoteToken(token.as_concrete_TypeRef());
        if element.is_null() {
            continue;
        }
        if is_window_with_id(
            element,
            window_id,
            deadline,
            Some(REMOTE_TOKEN_CANDIDATE_TIMEOUT_SECONDS),
        ) {
            // The snapshot walk reads the whole subtree through this element;
            // restore the system default so slow apps are not cut off at the
            // probe's per-candidate timeout (issue #4082).
            AXUIElementSetMessagingTimeout(element, 0.0);
            return Some(element);
        }
        CFRelease(element as CFTypeRef);
    }
    None
}

/// Whether to run the remote-token probe for a window `AXWindows` omitted.
///
/// Windows WindowServer reports on another Space qualify. So does a window it
/// places on the current Space but reports off screen: that combination is a
/// stale or mid-transition Space view (issue #4437), in which AX drops the
/// window from `AXWindows` exactly as it does for an off-Space one. An
/// on-screen current-Space or unknown window that AX cannot map fails fast
/// instead of paying the probe's deadline on every call (issue #4083). The
/// WindowServer view is only queried for unlisted windows, so listed windows
/// skip that read.
fn should_probe_off_space_window(
    listed_in_ax_windows: bool,
    space_view: impl FnOnce() -> Option<crate::windows::WindowSpaceView>,
) -> bool {
    if listed_in_ax_windows {
        return false;
    }
    match space_view() {
        Some(view) => match view.on_current_space {
            Some(false) => true,
            Some(true) => !view.is_on_screen,
            None => false,
        },
        None => false,
    }
}

/// `AXWindows` of `pid`'s application element, plus the requested window when
/// `AXWindows` does not list it. Some apps expose an on-screen window only
/// through `AXChildren`, `AXFocusedWindow` or `AXMainWindow` (LibreOffice
/// reuses one document frame that way), and macOS drops windows on other
/// Spaces from the list. See [`find_unlisted_window`] for the lookup order;
/// every source admits only an `AXWindow` whose `_AXUIElementGetWindow` is
/// exactly `window_id`. Returns retained elements the caller must release.
///
/// # Safety
///
/// `app` must be the valid application element of `pid`, and the caller must
/// release every returned element.
pub unsafe fn copy_ax_windows_including(
    app: AXUIElementRef,
    pid: i32,
    window_id: u32,
) -> Vec<AXUIElementRef> {
    copy_ax_windows_including_or_error(app, pid, window_id).0
}

/// # Safety
///
/// `app` must be the valid application element of `pid`, and the caller must
/// release every returned element.
pub unsafe fn copy_ax_windows_including_or_error(
    app: AXUIElementRef,
    pid: i32,
    window_id: u32,
) -> (Vec<AXUIElementRef>, Option<AXError>) {
    let (mut windows, error) = match copy_ax_windows_or_error(app) {
        Ok(windows) => (windows, None),
        // Accessibility is off for this process: every other AX read fails
        // the same way, so don't spend the deadline proving it again.
        Err(error) if error == kAXErrorAPIDisabled => return (Vec::new(), Some(error)),
        Err(error) => (Vec::new(), Some(error)),
    };
    let listed = windows
        .iter()
        .any(|&window| ax_get_window_id(window) == Some(window_id));
    let deadline = std::time::Instant::now() + REMOTE_TOKEN_PROBE_DEADLINE;
    windows.extend(find_unlisted_window(
        listed,
        || copy_app_window_by_attribute(pid, window_id, deadline),
        || {
            should_probe_off_space_window(false, || {
                crate::windows::window_space_view_by_id(window_id)
            })
        },
        || copy_ax_window_by_remote_token(pid, window_id, deadline),
    ));
    (windows, error)
}

/// Every `AXWindow` of `pid`'s application: `AXWindows` ∪ `AXChildren` ∪
/// `AXFocusedWindow` ∪ `AXMainWindow` ∪ the focused element's `AXWindow`,
/// deduplicated by CGWindowID. When `requested` is given and none of those
/// sources holds it, the remote-token probe looks for it if it is off-Space
/// (see [`should_probe_off_space_window`]).
///
/// Unlike [`copy_ax_windows_including`], which adds only the requested
/// window, this keeps every unlisted sibling too, so a caller that counts or
/// searches windows sees the same top-level set the snapshot walks: an app
/// may leave several on-screen windows out of `AXWindows` (LibreOffice
/// reuses one document frame that way). A source other than `AXWindows`
/// contributes only an element whose role is `AXWindow` and whose
/// `_AXUIElementGetWindow` resolves. Those reads share one deadline, so an
/// app that stops answering cannot hold the lookup past it. Returns retained
/// elements the caller must release; every rejected or duplicate element is
/// released here. The flag is false when the set may be missing a window:
/// `AXWindows` or `AXChildren` failed or timed out, or the deadline cut a
/// read short. A caller counting siblings must treat that as unproven.
///
/// # Safety
///
/// `app` must be the valid application element of `pid`, and the caller must
/// release every returned element.
pub unsafe fn copy_ax_window_union(
    app: AXUIElementRef,
    pid: i32,
    requested: Option<u32>,
) -> (Vec<AXUIElementRef>, bool) {
    let complete = std::cell::Cell::new(true);
    let listed = match copy_ax_windows_or_error(app) {
        Ok(windows) => windows,
        // Accessibility is off for this process: every other read fails too.
        Err(error) if error == kAXErrorAPIDisabled => return (Vec::new(), false),
        Err(_) => {
            complete.set(false);
            Vec::new()
        }
    };
    let deadline = std::time::Instant::now() + REMOTE_TOKEN_PROBE_DEADLINE;
    // A fresh application element, so capping its messaging timeout to the
    // deadline leaves the caller's element alone.
    let reader = AXUIElementCreateApplication(pid);
    let within_deadline = |element: AXUIElementRef| {
        let within = cap_messaging_timeout(element, deadline, None);
        if !within {
            complete.set(false);
        }
        within
    };
    if reader.is_null() {
        complete.set(false);
    }
    let read_app = |attribute: &str| {
        if !reader.is_null() && within_deadline(reader) {
            copy_element_attr(reader, attribute)
        } else {
            None
        }
    };
    let children = || {
        if reader.is_null() || !within_deadline(reader) {
            return Vec::new();
        }
        match copy_children_checked(reader) {
            Ok(children) => children,
            // No children is an answer; a timeout is not.
            Err(error) => {
                if error == kAXErrorCannotComplete {
                    complete.set(false);
                }
                Vec::new()
            }
        }
    };
    let focused_element_window = || {
        let element = read_app("AXFocusedUIElement")?;
        let window = if within_deadline(element) {
            copy_element_attr(element, "AXWindow")
        } else {
            None
        };
        CFRelease(element as CFTypeRef);
        window
    };
    let exposed = std::iter::once_with(children)
        .flatten()
        .chain(std::iter::once_with(|| read_app("AXFocusedWindow")).flatten())
        .chain(std::iter::once_with(|| read_app("AXMainWindow")).flatten())
        .chain(std::iter::once_with(focused_element_window).flatten());
    let exposed_window_id = |&element: &AXUIElementRef| {
        let id = (within_deadline(element)
            && copy_string_attr(element, "AXRole").as_deref() == Some("AXWindow")
            && within_deadline(element))
        .then(|| ax_get_window_id(element))
        .flatten();
        if id.is_some() {
            // Callers read attributes and subtrees through the element; give
            // it the system default timeout, as the remote-token probe does.
            AXUIElementSetMessagingTimeout(element, 0.0);
        }
        id
    };
    let windows = union_ax_windows(
        listed,
        exposed,
        |&window: &AXUIElementRef| ax_get_window_id(window),
        exposed_window_id,
        requested,
        |window_id| {
            if should_probe_off_space_window(false, || {
                crate::windows::window_space_view_by_id(window_id)
            }) {
                copy_ax_window_by_remote_token(pid, window_id, deadline)
            } else {
                None
            }
        },
        |window: AXUIElementRef| CFRelease(window as CFTypeRef),
    );
    if !reader.is_null() {
        CFRelease(reader as CFTypeRef);
    }
    (windows, complete.get())
}

/// The window set of [`copy_ax_window_union`]: every `listed` element (an
/// `AXWindows` entry) and every `exposed` element `exposed_window_id` maps,
/// keeping the first element of each CGWindowID. An `exposed` element it does
/// not map, and any later element of an id already kept, goes to `release`.
/// `probe_off_space` runs only when `requested` is given and still missing;
/// it decides itself whether the window qualifies for the costly probe.
pub(crate) fn union_ax_windows<E>(
    listed: Vec<E>,
    exposed: impl Iterator<Item = E>,
    listed_window_id: impl Fn(&E) -> Option<u32>,
    exposed_window_id: impl Fn(&E) -> Option<u32>,
    requested: Option<u32>,
    probe_off_space: impl FnOnce(u32) -> Option<E>,
    release: impl Fn(E),
) -> Vec<E> {
    let mut seen = std::collections::HashSet::new();
    let mut windows = Vec::new();
    for window in listed {
        match listed_window_id(&window) {
            Some(id) if !seen.insert(id) => release(window),
            _ => windows.push(window),
        }
    }
    for window in exposed {
        match exposed_window_id(&window) {
            Some(id) if seen.insert(id) => windows.push(window),
            _ => release(window),
        }
    }
    if let Some(requested) = requested.filter(|id| !seen.contains(id)) {
        windows.extend(probe_off_space(requested));
    }
    windows
}

/// The requested window when `AXWindows` did not list it.
///
/// The cheap lookup (`AXFocusedWindow`, `AXMainWindow`, the focused element's
/// window, then the application's `AXChildren`) runs for every unlisted
/// window: an app may keep an on-screen window out of `AXWindows` while still
/// exposing it there, and the snapshot already reads `AXChildren`, so input
/// must resolve the same window the snapshot showed. The remote-token probe
/// is costly and runs only when `should_probe` says the window is off-Space
/// (see [`should_probe_off_space_window`]). Each source returns only an
/// element that is exactly the requested window, so a sibling window is never
/// returned in its place.
pub(crate) fn find_unlisted_window<E>(
    listed: bool,
    by_reference: impl FnOnce() -> Option<E>,
    should_probe: impl FnOnce() -> bool,
    by_remote_token: impl FnOnce() -> Option<E>,
) -> Option<E> {
    if listed {
        return None;
    }
    by_reference().or_else(|| {
        if should_probe() {
            by_remote_token()
        } else {
            None
        }
    })
}

/// The app's focused window, main window, focused element's window, or an
/// `AXWindow` in the app's `AXChildren`, when it is `window_id`. AX keeps the
/// first three for a window on another Space, so they find the usual target
/// (the window the user last worked in) without the remote-token probe, whose
/// id range and deadline a large app can exceed. `AXChildren` covers an
/// on-screen window the app lists there but not in `AXWindows`.
/// It shares the probe's `deadline`: each read waits at most the time left,
/// so an app that stops answering cannot hold the lookup past it. Returns a
/// retained element the caller must release.
///
/// # Safety
///
/// The caller must release any returned element exactly once with `CFRelease`.
unsafe fn copy_app_window_by_attribute(
    pid: i32,
    window_id: u32,
    deadline: std::time::Instant,
) -> Option<AXUIElementRef> {
    let within_deadline = |element: AXUIElementRef| cap_messaging_timeout(element, deadline, None);
    let app = AXUIElementCreateApplication(pid);
    if app.is_null() {
        return None;
    }
    let read_app = |attribute: &str| {
        if within_deadline(app) {
            copy_element_attr(app, attribute)
        } else {
            None
        }
    };
    let focused_element_window = || {
        let element = read_app("AXFocusedUIElement")?;
        let window = if within_deadline(element) {
            copy_element_attr(element, "AXWindow")
        } else {
            None
        };
        CFRelease(element as CFTypeRef);
        window
    };
    let candidates = std::iter::once_with(|| read_app("AXFocusedWindow"))
        .chain(std::iter::once_with(|| read_app("AXMainWindow")))
        .chain(std::iter::once_with(focused_element_window));
    let is_target = |&window: &AXUIElementRef| is_window_with_id(window, window_id, deadline, None);
    let release = |window: AXUIElementRef| CFRelease(window as CFTypeRef);
    let found = first_matching_window(candidates, is_target, release).or_else(|| {
        if !within_deadline(app) {
            return None;
        }
        first_matching_window_in(copy_children(app), is_target, release)
    });
    CFRelease(app as CFTypeRef);
    // The snapshot walk reads the whole subtree through this element; give it
    // the system default timeout, as the remote-token probe does.
    if let Some(window) = found {
        AXUIElementSetMessagingTimeout(window, 0.0);
    }
    found
}

/// The first present candidate that `is_target` accepts, releasing every
/// other one it reads. Later candidates are not read once one matches.
fn first_matching_window<E>(
    candidates: impl Iterator<Item = Option<E>>,
    is_target: impl Fn(&E) -> bool,
    release: impl Fn(E),
) -> Option<E> {
    for candidate in candidates.flatten() {
        if is_target(&candidate) {
            return Some(candidate);
        }
        release(candidate);
    }
    None
}

/// The one candidate of an already-read list that `is_target` accepts,
/// releasing every other one, including those after the match.
pub(crate) fn first_matching_window_in<E>(
    candidates: Vec<E>,
    is_target: impl Fn(&E) -> bool,
    release: impl Fn(E),
) -> Option<E> {
    let mut found = None;
    for candidate in candidates {
        if found.is_none() && is_target(&candidate) {
            found = Some(candidate);
        } else {
            release(candidate);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::windows::WindowSpaceView;
    use core_foundation::{boolean::CFBoolean, number::CFNumber};

    /// A fake AX element: (AXRole, `_AXUIElementGetWindow`).
    type Fake = (&'static str, Option<u32>);

    fn union_of(
        listed: Vec<Fake>,
        exposed: Vec<Fake>,
        requested: Option<u32>,
        probe: Option<Fake>,
    ) -> (Vec<Fake>, Vec<Fake>, bool) {
        use std::cell::{Cell, RefCell};
        let released = RefCell::new(Vec::new());
        let probed = Cell::new(false);
        let windows = union_ax_windows(
            listed,
            exposed.into_iter(),
            |w: &Fake| w.1,
            |w: &Fake| (w.0 == "AXWindow").then_some(w.1).flatten(),
            requested,
            |_| {
                probed.set(true);
                probe
            },
            |w| released.borrow_mut().push(w),
        );
        (windows, released.into_inner(), probed.get())
    }

    /// Every unlisted `AXWindow` the app exposes joins the set, not only the
    /// requested one, and each CGWindowID appears once. Every element not
    /// kept is released exactly once.
    #[test]
    fn the_union_keeps_every_unlisted_window_once_and_releases_the_rest() {
        let (windows, released, probed) = union_of(
            vec![
                ("AXWindow", Some(3)),
                ("AXWindow", None),
                ("AXWindow", Some(3)),
            ],
            vec![
                ("AXMenuBar", None),
                ("AXWindow", Some(7)),
                ("AXWindow", Some(3)),
                ("AXGroup", Some(9)),
                ("AXWindow", Some(8)),
                ("AXWindow", None),
                ("AXWindow", Some(8)),
            ],
            Some(7),
            None,
        );
        assert_eq!(
            windows,
            [
                ("AXWindow", Some(3)),
                ("AXWindow", None),
                ("AXWindow", Some(7)),
                ("AXWindow", Some(8)),
            ]
        );
        assert_eq!(
            released,
            [
                ("AXWindow", Some(3)),
                ("AXMenuBar", None),
                ("AXWindow", Some(3)),
                ("AXGroup", Some(9)),
                ("AXWindow", None),
                ("AXWindow", Some(8)),
            ]
        );
        assert!(!probed, "a requested window already found is not probed");
    }

    /// The off-Space probe runs only for a requested window no source holds.
    #[test]
    fn the_union_probes_only_for_a_missing_requested_window() {
        let (windows, _, probed) = union_of(
            vec![("AXWindow", Some(3))],
            vec![("AXWindow", Some(8))],
            Some(7),
            Some(("AXWindow", Some(7))),
        );
        assert!(probed);
        assert_eq!(
            windows,
            [
                ("AXWindow", Some(3)),
                ("AXWindow", Some(8)),
                ("AXWindow", Some(7))
            ]
        );
        let (windows, _, probed) = union_of(
            vec![("AXWindow", Some(3))],
            vec![("AXWindow", Some(8))],
            None,
            None,
        );
        assert!(!probed, "no requested window, no probe");
        assert_eq!(windows, [("AXWindow", Some(3)), ("AXWindow", Some(8))]);
    }

    /// The lookup takes the first candidate that is the target, releases
    /// every other one it read, and reads no further.
    #[test]
    fn the_first_matching_window_wins_and_the_rest_are_released() {
        use std::cell::{Cell, RefCell};
        let read = Cell::new(0);
        let released = RefCell::new(Vec::new());
        let candidates = [None, Some(7_u32), Some(42), Some(9)]
            .into_iter()
            .inspect(|_| {
                read.set(read.get() + 1);
            });
        let found =
            first_matching_window(candidates, |&w| w == 42, |w| released.borrow_mut().push(w));
        assert_eq!(found, Some(42));
        assert_eq!(*released.borrow(), [7]);
        assert_eq!(read.get(), 3, "the candidate after the match is not read");
        let released = RefCell::new(Vec::new());
        let none = first_matching_window(
            [Some(1_u32), None, Some(2)].into_iter(),
            |&w| w == 42,
            |w| released.borrow_mut().push(w),
        );
        assert_eq!(none, None);
        assert_eq!(*released.borrow(), [1, 2]);
    }

    /// Window 70 is a child of window 7; 71 is a child of 70.
    fn parent_of(window: u32) -> Option<u32> {
        match window {
            70 => Some(7),
            71 => Some(70),
            _ => None,
        }
    }

    #[test]
    fn a_focused_text_field_in_a_child_window_is_an_inline_editor() {
        assert!(is_inline_editor(
            Some("AXTextField"),
            Some(70),
            7,
            parent_of
        ));
    }

    #[test]
    fn other_focus_is_not_an_inline_editor() {
        // A field in the window itself (a toolbar search field), a button in
        // the child, a field in another window's child, a field in an
        // unrelated window, an unknown window, an unreadable role.
        for (role, window) in [
            (Some("AXTextField"), Some(7)),
            (Some("AXButton"), Some(70)),
            (Some("AXTextField"), Some(71)),
            (Some("AXTextField"), Some(80)),
            (Some("AXTextField"), None),
            (None, Some(70)),
        ] {
            assert!(!is_inline_editor(role, window, 7, parent_of));
        }
        // The parent lookup failed.
        assert!(!is_inline_editor(Some("AXTextField"), Some(70), 7, |_| {
            None
        }));
    }

    /// The legacy attribute is written only to Chromium or Electron apps.
    #[test]
    fn enhanced_user_interface_is_written_only_for_chromium_family_apps() {
        let run = |manual: AXError, chromium: bool| {
            let mut written = Vec::new();
            let opt_in = choose_accessibility_opt_in(
                |attr| {
                    written.push(attr.to_string());
                    if attr == "AXManualAccessibility" {
                        manual
                    } else {
                        kAXErrorSuccess
                    }
                },
                || chromium,
                |_| false,
            );
            (opt_in, written)
        };
        let manual_only = vec!["AXManualAccessibility".to_string()];
        // A native app (TextEdit, Calculator, Stocks) rejects the modern
        // attribute and must not get the legacy one.
        assert_eq!(
            run(kAXErrorAttributeUnsupported, false),
            (AccessibilityOptIn::NotNeeded, manual_only.clone())
        );
        // An Electron build without the modern attribute keeps the fallback.
        assert_eq!(
            run(kAXErrorAttributeUnsupported, true),
            (
                AccessibilityOptIn::EnhancedUserInterface,
                vec![
                    "AXManualAccessibility".to_string(),
                    "AXEnhancedUserInterface".to_string()
                ]
            )
        );
        assert_eq!(
            run(kAXErrorSuccess, false),
            (AccessibilityOptIn::ManualAccessibility, manual_only.clone())
        );
        assert_eq!(
            run(kAXErrorFailure, true),
            (AccessibilityOptIn::NotAccepted, manual_only)
        );
    }

    #[test]
    fn remote_token_layout_is_pid_zero_coco_element_id() {
        let token = remote_token_bytes(0x0102_0304, 42);
        assert_eq!(&token[0..4], &0x0102_0304i32.to_ne_bytes());
        assert_eq!(&token[4..8], &[0, 0, 0, 0]);
        assert_eq!(&token[8..12], &0x636f_636fi32.to_ne_bytes());
        assert_eq!(&token[12..20], &42u64.to_ne_bytes());
    }

    /// A fake AX element: (AXRole, `_AXUIElementGetWindow`).
    type FakeElement = (&'static str, Option<u32>);

    fn is_window_7(element: &FakeElement) -> bool {
        element.0 == "AXWindow" && element.1 == Some(7)
    }

    /// An on-screen window that `AXWindows` omits but `AXFocusedWindow`,
    /// `AXMainWindow` or `AXChildren` exposes resolves without the off-Space
    /// probe: the cheap lookup runs for every unlisted window.
    #[test]
    fn an_unlisted_on_screen_window_resolves_through_the_cheap_lookup() {
        let found = find_unlisted_window(
            false,
            || Some(("AXWindow", Some(7))),
            || false,
            || panic!("an on-screen window must not pay for the remote-token probe"),
        );
        assert_eq!(found, Some(("AXWindow", Some(7))));
    }

    #[test]
    fn the_remote_token_probe_runs_only_for_off_space_windows() {
        let not_off_space: Option<FakeElement> =
            find_unlisted_window(false, || None, || false, || panic!("probe must not run"));
        assert_eq!(not_off_space, None);
        let off_space =
            find_unlisted_window(false, || None, || true, || Some(("AXWindow", Some(7))));
        assert_eq!(off_space, Some(("AXWindow", Some(7))));
        let listed: Option<FakeElement> = find_unlisted_window(
            true,
            || panic!("a listed window needs no lookup"),
            || panic!("a listed window needs no Space view"),
            || panic!("a listed window needs no probe"),
        );
        assert_eq!(listed, None);
    }

    /// `AXChildren` yields the exact `AXWindow` only; the menu bar, sibling
    /// windows and a non-window with the same id are released, not returned.
    #[test]
    fn app_children_yield_only_the_exact_window() {
        use std::cell::RefCell;
        let released = RefCell::new(Vec::new());
        let children = vec![
            ("AXMenuBar", None),
            ("AXWindow", Some(8)),
            ("AXGroup", Some(7)),
            ("AXWindow", Some(7)),
            ("AXWindow", Some(9)),
        ];
        let found =
            first_matching_window_in(children, is_window_7, |e| released.borrow_mut().push(e));
        assert_eq!(found, Some(("AXWindow", Some(7))));
        assert_eq!(
            *released.borrow(),
            [
                ("AXMenuBar", None),
                ("AXWindow", Some(8)),
                ("AXGroup", Some(7)),
                ("AXWindow", Some(9)),
            ]
        );

        let released = RefCell::new(Vec::new());
        let siblings = vec![("AXWindow", Some(8)), ("AXWindow", Some(9))];
        let none =
            first_matching_window_in(siblings, is_window_7, |e| released.borrow_mut().push(e));
        assert_eq!(
            none, None,
            "a sibling window never stands in for the target"
        );
        assert_eq!(released.borrow().len(), 2);
    }

    fn space_view(on_current_space: Option<bool>, is_on_screen: bool) -> WindowSpaceView {
        WindowSpaceView {
            on_current_space,
            is_on_screen,
        }
    }

    #[test]
    fn off_space_probe_runs_only_for_unlisted_off_space_windows() {
        assert!(should_probe_off_space_window(false, || Some(space_view(
            Some(false),
            false
        ))));
        assert!(!should_probe_off_space_window(false, || Some(space_view(
            Some(true),
            true
        ))));
        assert!(!should_probe_off_space_window(false, || None));
        assert!(!should_probe_off_space_window(false, || Some(space_view(
            None, false
        ))));
        assert!(!should_probe_off_space_window(true, || {
            panic!("listed windows must not query Space membership")
        }));
    }

    /// Issue #4437: WindowServer placed a visible window on the reported
    /// current Space yet marked it off screen, and AX omitted it. That stale
    /// Space view must re-resolve through the exact-id probe rather than
    /// refuse the window as `ax_unresolved`.
    #[test]
    fn off_space_probe_runs_for_a_current_space_window_reported_off_screen() {
        assert!(should_probe_off_space_window(false, || Some(space_view(
            Some(true),
            false
        ))));
    }

    #[test]
    fn binary_value_accepts_booleans_and_exact_zero_or_one() {
        let true_value = CFBoolean::true_value();
        let false_value = CFBoolean::false_value();
        let zero = CFNumber::from(0.0);
        let one = CFNumber::from(1.0);
        let fractional = CFNumber::from(0.5);
        let other = CFNumber::from(2.0);
        let string = CFStr::new("1");

        assert_eq!(
            unsafe { coerce_binary_value(true_value.as_CFTypeRef()) },
            Some(true)
        );
        assert_eq!(
            unsafe { coerce_binary_value(false_value.as_CFTypeRef()) },
            Some(false)
        );
        assert_eq!(
            unsafe { coerce_binary_value(zero.as_CFTypeRef()) },
            Some(false)
        );
        assert_eq!(
            unsafe { coerce_binary_value(one.as_CFTypeRef()) },
            Some(true)
        );
        assert_eq!(
            unsafe { coerce_binary_value(fractional.as_CFTypeRef()) },
            None
        );
        assert_eq!(unsafe { coerce_binary_value(other.as_CFTypeRef()) }, None);
        assert_eq!(unsafe { coerce_binary_value(string.as_CFTypeRef()) }, None);
    }

    #[test]
    fn binary_value_rejects_near_binary_and_non_finite_numbers() {
        for value in [
            1e-20,
            -1e-20,
            f64::from_bits(1),
            -f64::from_bits(1),
            f64::from_bits(1.0_f64.to_bits() - 1),
            f64::from_bits(1.0_f64.to_bits() + 1),
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            let number = CFNumber::from(value);
            assert_eq!(
                unsafe { coerce_binary_value(number.as_CFTypeRef()) },
                None,
                "unexpected binary state for {value:?}"
            );
        }
    }

    #[test]
    fn stringish_value_coerces_cfstring_cfnumber_and_cfboolean() {
        let string = CFStr::new("Search");
        let integer = CFNumber::from(8.0);
        let decimal = CFNumber::from(2.5);
        let true_value = CFBoolean::true_value();
        let false_value = CFBoolean::false_value();

        let string_result = unsafe { coerce_stringish_value(string.as_CFTypeRef()) }.unwrap();
        assert_eq!(string_result.string_value.as_deref(), Some("Search"));
        assert_eq!(string_result.state_value, "Search");

        let integer_result = unsafe { coerce_stringish_value(integer.as_CFTypeRef()) }.unwrap();
        assert_eq!(integer_result.string_value, None);
        assert_eq!(integer_result.state_value, "8");

        let decimal_result = unsafe { coerce_stringish_value(decimal.as_CFTypeRef()) }.unwrap();
        assert_eq!(decimal_result.string_value, None);
        assert_eq!(decimal_result.state_value, "2.5");

        let true_result = unsafe { coerce_stringish_value(true_value.as_CFTypeRef()) }.unwrap();
        assert_eq!(true_result.string_value, None);
        assert_eq!(true_result.state_value, "1");

        let false_result = unsafe { coerce_stringish_value(false_value.as_CFTypeRef()) }.unwrap();
        assert_eq!(false_result.string_value, None);
        assert_eq!(false_result.state_value, "0");
    }

    #[test]
    fn screen_frame_and_rect_reject_non_finite_values_and_preserve_valid_geometry() {
        for bad in [
            [f64::NAN, 10.0, 80.0, 24.0],
            [10.0, f64::NAN, 80.0, 24.0],
            [f64::INFINITY, 10.0, 80.0, 24.0],
            [10.0, f64::NEG_INFINITY, 80.0, 24.0],
            [10.0, 20.0, f64::NAN, 24.0],
            [10.0, 20.0, f64::INFINITY, 24.0],
            [10.0, 20.0, 80.0, f64::NEG_INFINITY],
            [10.0, 20.0, -1.0, 24.0],
            [10.0, 20.0, 80.0, -0.5],
        ] {
            assert_eq!(
                finite_screen_frame(bad[0], bad[1], bad[2], bad[3]),
                None,
                "frame must reject {bad:?}"
            );
            assert_eq!(
                finite_screen_rect(bad[0], bad[1], bad[2], bad[3]),
                None,
                "rect must reject {bad:?}"
            );
        }

        // Negative origins are valid on secondary displays left of or above the primary display.
        assert_eq!(
            finite_screen_rect(-1440.0, -200.0, 120.0, 32.0),
            Some([-1440.0, -200.0, 120.0, 32.0])
        );
        // Zero-height slivers are kept by finite_screen_frame for reveal scrolling, not by rect.
        assert_eq!(
            finite_screen_frame(10.0, 20.0, 100.0, 0.0),
            Some([10.0, 20.0, 100.0, 0.0])
        );
        assert_eq!(finite_screen_rect(10.0, 20.0, 100.0, 0.0), None);
        // Center rejects overflow to infinity when x + w/2 exceeds f64::MAX.
        assert_eq!(finite_screen_center([f64::MAX, 0.0, f64::MAX, 10.0]), None);
        assert_eq!(
            finite_screen_center([-100.0, 20.0, 40.0, 10.0]),
            Some((-80.0, 25.0))
        );
    }

    #[test]
    fn only_explicit_absence_errors_confirm_empty_action_names() {
        for absent in [
            kAXErrorNoValue,
            kAXErrorAttributeUnsupported,
            kAXErrorActionUnsupported,
            kAXErrorNotImplemented,
        ] {
            assert!(is_absent_action_names_error(absent), "{absent}");
        }
        for failure in [
            kAXErrorSuccess,
            kAXErrorFailure,
            kAXErrorIllegalArgument,
            kAXErrorInvalidUIElement,
            kAXErrorCannotComplete,
            kAXErrorAPIDisabled,
        ] {
            assert!(!is_absent_action_names_error(failure), "{failure}");
        }
    }
}
