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
    array::{CFArray, CFArrayRef},
    base::{
        CFEqual, CFHash, CFIndex, CFRange, CFRelease, CFRetain, CFType, CFTypeID, CFTypeRef,
        TCFType,
    },
    boolean::CFBoolean,
    number::CFNumber,
    string::{CFString as CFStr, CFStringGetCharacters, CFStringRef},
};
use std::os::raw::{c_int, c_void};

// ── AXUIElement opaque type ──────────────────────────────────────────────────

#[repr(C)]
pub struct __AXUIElement(c_void);
pub type AXUIElementRef = *mut __AXUIElement;

/// An AX element this process holds one reference to: retained when cloned,
/// released when dropped. Dereferences to the raw reference the AX calls take.
pub struct Ax(AXUIElementRef);

// An AX element is an immutable token, and CoreFoundation counts its
// references atomically.
unsafe impl Send for Ax {}
unsafe impl Sync for Ax {}

impl Ax {
    /// Take over a reference the caller owns; `None` for null.
    ///
    /// # Safety
    ///
    /// `element` must be null or a live element whose reference the caller
    /// gives up.
    pub unsafe fn adopt(element: AXUIElementRef) -> Option<Self> {
        // Lazily: a null `Self` would release null when dropped.
        (!element.is_null()).then(|| Self(element))
    }

    /// Take a new reference to a borrowed element; `None` for null.
    ///
    /// # Safety
    ///
    /// `element` must be null or live.
    pub unsafe fn retain(element: AXUIElementRef) -> Option<Self> {
        let element = Self::adopt(element)?;
        CFRetain(element.0 as CFTypeRef);
        Some(element)
    }

    /// `pid`'s application element.
    pub fn app(pid: i32) -> Option<Self> {
        unsafe { Self::adopt(AXUIElementCreateApplication(pid)) }
    }

    /// `pid`'s application element, whose reads give up after `seconds`.
    pub fn app_within(pid: i32, seconds: f32) -> Option<Self> {
        let app = Self::app(pid)?;
        app.set_timeout(seconds);
        Some(app)
    }

    /// The process that presents this element. A view that a helper process draws in an app's
    /// window names the app here; [`Self::drawing_pid`] names the helper.
    pub fn pid(&self) -> Option<i32> {
        let mut pid = 0;
        let error = unsafe { AXUIElementGetPid(self.0, &mut pid) };
        (error == kAXErrorSuccess && pid > 0).then_some(pid)
    }

    /// The process that answers for this element, whoever presents it. Reads only the reference,
    /// so it costs no call to any process. [`Self::pid`] where macOS has no such accessor.
    pub(crate) fn drawing_pid(&self) -> Option<i32> {
        let Some(actual_pid) = actual_pid_fn() else {
            return self.pid();
        };
        let mut pid = 0;
        let error = unsafe { actual_pid(self.0, &mut pid) };
        (error == kAXErrorSuccess && pid > 0).then_some(pid)
    }

    /// `pid`'s application element as `presenter` presents it in its own window.
    #[cfg(test)]
    pub(crate) fn presented(pid: i32, presenter: i32) -> Option<Self> {
        type Create = unsafe extern "C" fn(i32, i32) -> AXUIElementRef;
        let name = c"_AXUIElementCreateApplicationWithPresenterPid";
        unsafe {
            let symbol = libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr());
            if symbol.is_null() {
                return None;
            }
            let create = std::mem::transmute::<*mut c_void, Create>(symbol);
            Self::adopt(create(pid, presenter))
        }
    }

    /// The deepest element this application reports at a screen point.
    pub fn at(&self, x: f64, y: f64) -> Option<Self> {
        let mut element = std::ptr::null_mut();
        unsafe {
            let error = AXUIElementCopyElementAtPosition(self.0, x as f32, y as f32, &mut element);
            Self::adopt(element).filter(|_| error == kAXErrorSuccess)
        }
    }

    /// Bound each read of this element; 0 restores the system default.
    pub fn set_timeout(&self, seconds: f32) {
        unsafe { AXUIElementSetMessagingTimeout(self.0, seconds) };
    }
}

type ActualPid = unsafe extern "C" fn(AXUIElementRef, *mut i32) -> AXError;

/// `_AXUIElementGetActualPid`, a private accessor, resolved once.
fn actual_pid_fn() -> Option<ActualPid> {
    static SYMBOL: std::sync::OnceLock<Option<ActualPid>> = std::sync::OnceLock::new();
    *SYMBOL.get_or_init(|| {
        let name = c"_AXUIElementGetActualPid";
        let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
        // SAFETY: it has the signature of `AXUIElementGetPid`.
        (!symbol.is_null())
            .then(|| unsafe { std::mem::transmute::<*mut c_void, ActualPid>(symbol) })
    })
}

impl std::ops::Deref for Ax {
    type Target = AXUIElementRef;
    fn deref(&self) -> &AXUIElementRef {
        &self.0
    }
}

impl std::fmt::Debug for Ax {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Ax({:p})", self.0)
    }
}

/// Equal when both name the same control: AXChildren and AXWindows can hand out
/// different proxies for one native window.
impl PartialEq for Ax {
    fn eq(&self, other: &Self) -> bool {
        unsafe { CFEqual(self.0 as CFTypeRef, other.0 as CFTypeRef) != 0 }
    }
}

impl Eq for Ax {}

/// Agrees with [`PartialEq`]: CoreFoundation hashes equal elements alike.
impl std::hash::Hash for Ax {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_usize(unsafe { CFHash(self.0 as CFTypeRef) } as usize);
    }
}

impl Clone for Ax {
    fn clone(&self) -> Self {
        unsafe { CFRetain(self.0 as CFTypeRef) };
        Self(self.0)
    }
}

impl Drop for Ax {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0 as CFTypeRef) };
    }
}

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
pub const kAXValueCFRangeType: AXValueType = 4;

// ── Link to AXUIElement functions ────────────────────────────────────────────
#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    pub fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
    pub fn AXUIElementGetPid(element: AXUIElementRef, pid: *mut i32) -> AXError;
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

/// Hit-test one process's accessibility tree at a screen point.
pub fn element_at_screen_position(pid: i32, x: f64, y: f64) -> Option<Ax> {
    Ax::app(pid)?.at(x, y)
}

// ── AXValue functions ────────────────────────────────────────────────────────
#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    pub fn AXValueCreate(the_type: AXValueType, value_ptr: *const c_void) -> AXValueRef;
    pub fn AXValueGetTypeID() -> CFTypeID;
    pub fn AXValueGetValue(
        value: AXValueRef,
        the_type: AXValueType,
        value_ptr: *mut c_void,
    ) -> bool;
}

#[repr(C)]
#[derive(Default)]
struct CGPointValue {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Default)]
struct CGSizeValue {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Default)]
struct CFRangeValue {
    location: isize,
    length: isize,
}

// ── Helper functions ──────────────────────────────────────────────────────────

/// Whether an AX attribute is currently writable on this element.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn is_attribute_settable(element: AXUIElementRef, attr_name: &str) -> bool {
    is_attribute_settable_checked(element, &CFStr::new(attr_name)).unwrap_or(false)
}

/// [`is_attribute_settable`], preserving the `AXError` on failure so callers
/// can detect a timed-out or unresponsive application.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub(super) unsafe fn is_attribute_settable_checked(
    element: AXUIElementRef,
    attr: &CFStr,
) -> Result<bool, AXError> {
    let mut settable = 0_u8;
    let err = AXUIElementIsAttributeSettable(element, attr.as_concrete_TypeRef(), &mut settable);
    if err == kAXErrorSuccess {
        Ok(settable != 0)
    } else {
        Err(err)
    }
}

/// The value of an attribute, or `None` when the read succeeds with no value.
pub(crate) unsafe fn read_attr(
    element: AXUIElementRef,
    attr_name: &str,
) -> Result<Option<CFType>, AXError> {
    read_named_attr(element, &CFStr::new(attr_name))
}

/// Reuse the name from the batch on single-attribute fallback.
pub(super) unsafe fn read_named_attr(
    element: AXUIElementRef,
    attr: &CFStr,
) -> Result<Option<CFType>, AXError> {
    let mut value: CFTypeRef = std::ptr::null();
    let err = AXUIElementCopyAttributeValue(element, attr.as_concrete_TypeRef(), &mut value);
    let value = (!value.is_null()).then(|| CFType::wrap_under_create_rule(value));
    if err == kAXErrorSuccess {
        Ok(value)
    } else {
        Err(err)
    }
}

/// Whether an error says the element has no such value, as opposed to a read
/// that failed (a timeout, a stale element, no access).
pub(crate) fn is_absent_value_error(error: AXError) -> bool {
    error == kAXErrorNoValue || error == kAXErrorAttributeUnsupported
}

/// [`read_attr`], with an absent value read as `None`.
pub(crate) unsafe fn read_optional_attr(
    element: AXUIElementRef,
    attr_name: &str,
) -> Result<Option<CFType>, AXError> {
    match read_attr(element, attr_name) {
        Err(error) if is_absent_value_error(error) => Ok(None),
        read => read,
    }
}

/// The value of an attribute; a read that succeeds with no value is a failure.
unsafe fn copy_attr(element: AXUIElementRef, attr_name: &str) -> Result<CFType, AXError> {
    read_attr(element, attr_name)?.ok_or(kAXErrorFailure)
}

/// Copy a string attribute from an AX element. Returns `None` on any error.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn copy_string_attr(element: AXUIElementRef, attr_name: &str) -> Option<String> {
    string_of(&copy_attr(element, attr_name).ok()?)
}

/// A CFString's text, with U+FFFD for each unpaired surrogate. An app can cut an
/// emoji in half, and `to_string` panics on the half that is left.
pub(crate) fn lossy_string(string: &CFStr) -> String {
    // Most roles, action names and labels fit in a small scratch buffer.
    // Use the exact UTF-16 length even for strings with interior NULs.
    let length = string.char_len() as usize;
    let mut short = [0u16; 64];
    let mut long;
    let utf16 = if length <= short.len() {
        &mut short[..length]
    } else {
        long = vec![0u16; length];
        &mut long[..]
    };
    unsafe {
        CFStringGetCharacters(
            string.as_concrete_TypeRef(),
            CFRange::init(0, length as CFIndex),
            utf16.as_mut_ptr(),
        );
    }
    String::from_utf16_lossy(utf16)
}

/// A CFString, empty included; anything else (a number, kCFNull, the AXError
/// of a batched reply) is `None`, as with the conversions below.
pub(crate) fn string_of(value: &CFType) -> Option<String> {
    Some(lossy_string(&value.downcast::<CFStr>()?))
}

/// A CFBoolean, or a CFNumber read as non-zero.
pub(crate) fn bool_of(value: &CFType) -> Option<bool> {
    if let Some(boolean) = value.downcast::<CFBoolean>() {
        return Some(boolean.into());
    }
    Some(value.downcast::<CFNumber>()?.to_f64()? != 0.0)
}

/// A finite CFNumber.
pub(super) fn number_of(value: &CFType) -> Option<f64> {
    let number = value.downcast::<CFNumber>()?.to_f64()?;
    number.is_finite().then_some(number)
}

/// A CFURL as its absolute string.
pub(super) fn url_of(value: &CFType) -> Option<String> {
    let url = value.downcast::<core_foundation::url::CFURL>()?;
    Some(url.absolute().get_string().to_string())
}

/// Copy the `AXURL` attribute (a `CFURL`) as its absolute URL string.
/// Returns `None` on any error or if the attribute is not a `CFURL`.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn copy_url_attr(element: AXUIElementRef) -> Option<String> {
    url_of(&copy_attr(element, "AXURL").ok()?)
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
    number_of(&copy_attr(element, attr_name)?).ok_or(kAXErrorFailure)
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
    bool_of(&copy_attr(element, attr_name).ok()?)
}

fn coerce_binary_value(value: &CFType) -> Option<bool> {
    if let Some(boolean) = value.downcast::<CFBoolean>() {
        return Some(boolean.into());
    }
    match value.downcast::<CFNumber>()?.to_f64()? {
        0.0 => Some(false),
        1.0 => Some(true),
        _ => None,
    }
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

pub(super) fn stringish_of(value: &CFType) -> Option<StringishAttrValue> {
    if let Some(string) = value.downcast::<CFStr>() {
        let string = lossy_string(&string);
        return Some(StringishAttrValue {
            string_value: Some(string.clone()),
            state_value: string,
        });
    }
    let state_value = if let Some(boolean) = value.downcast::<CFBoolean>() {
        if bool::from(boolean) { "1" } else { "0" }.to_owned()
    } else {
        let number = value.downcast::<CFNumber>()?.to_f64()?;
        if number == number.trunc() && number.abs() < 1e15 {
            format!("{}", number as i64)
        } else {
            format!("{number}")
        }
    };
    Some(StringishAttrValue {
        string_value: None,
        state_value,
    })
}

/// Copy an attribute that may be a `CFString`, `CFNumber`, or `CFBoolean`.
///
/// The returned pair lets the tree walker preserve its historical CFString-only
/// text while using the same single AX read for structured control state.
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
    stringish_of(&copy_attr(element, attr_name).ok()?)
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
    let names = (!names.is_null()).then(|| CFArray::<CFStr>::wrap_under_create_rule(names));
    match names {
        Some(names) if err == kAXErrorSuccess => {
            Ok(names.iter().map(|name| lossy_string(&name)).collect())
        }
        _ if err == kAXErrorSuccess => Err(kAXErrorFailure),
        _ => Err(err),
    }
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
    let position = copy_attr(element, "AXPosition").ok()?;
    let [x, y, w, h] = frame_of(&position, || copy_attr(element, "AXSize").ok())?;
    finite_screen_frame(x, y, w, h)
}

/// An `AXPosition` value and, read only if that is one, an `AXSize` value as
/// `[x, y, width, height]`.
pub(super) unsafe fn frame_of(
    position: &CFType,
    size: impl FnOnce() -> Option<CFType>,
) -> Option<[f64; 4]> {
    let position: CGPointValue = ax_value_of(position, kAXValueCGPointType)?;
    let size: CGSizeValue = ax_value_of(&size()?, kAXValueCGSizeType)?;
    Some([position.x, position.y, size.width, size.height])
}

/// Unpack an `AXValue` attribute of type `kind` into its C struct `T`.
unsafe fn copy_ax_value<T: Default>(
    element: AXUIElementRef,
    attr_name: &str,
    kind: AXValueType,
) -> Option<T> {
    ax_value_of(&copy_attr(element, attr_name).ok()?, kind)
}

/// The C struct `T` packed in an `AXValue` of type `kind`.
pub(super) unsafe fn ax_value_of<T: Default>(value: &CFType, kind: AXValueType) -> Option<T> {
    let mut out = T::default();
    (value.type_of() == AXValueGetTypeID()
        && AXValueGetValue(
            value.as_CFTypeRef() as AXValueRef,
            kind,
            (&raw mut out).cast(),
        ))
    .then_some(out)
}

/// Get the focused UI element of a running application by pid.
pub fn focused_element_of_pid(pid: i32) -> Option<Ax> {
    unsafe { copy_element_attr(*Ax::app(pid)?, "AXFocusedUIElement") }
}

/// The application's focused AX window, as the ids it answers to: a focused
/// sheet (Finder's Go to Folder, a Save sheet) is both itself and the window
/// it is attached to, because keys addressed to that window go to the sheet.
///
/// This is a narrow read-only proof used before global keyboard delivery: an
/// already focused exact window must not be re-activated, because doing so can
/// make a focus-proxy renderer drop its current key target.
pub fn focused_window_id_of_pid(pid: i32) -> Option<super::exact_target::AxWindowId> {
    let app = Ax::app(pid)?;
    unsafe { super::exact_target::owning_window_id(*copy_element_attr(*app, "AXFocusedWindow")?) }
}

/// Like [`focused_window_id_of_pid`], clamping each AX IPC to `deadline` and
/// returning `None` immediately when `cancel` is set or `deadline` has elapsed.
pub(crate) fn focused_window_id_of_pid_within(
    pid: i32,
    deadline: Option<std::time::Instant>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Option<super::exact_target::AxWindowId> {
    use super::responsiveness::{
        apply_messaging_timeout, ElementTimeoutReset, AX_MESSAGING_TIMEOUT_SECONDS,
    };
    if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
        return None;
    }
    let app = Ax::app(pid)?;
    let _reset_app = deadline.map(|_| ElementTimeoutReset::new(&app));
    unsafe { apply_messaging_timeout(*app, deadline, AX_MESSAGING_TIMEOUT_SECONDS)? };
    let window = unsafe { copy_element_attr(*app, "AXFocusedWindow")? };
    let _reset_window = deadline.map(|_| ElementTimeoutReset::new(&window));
    unsafe { super::exact_target::owning_window_id_within(*window, deadline, cancel) }
        .ok()
        .flatten()
}

/// Wait, for at most `within`, until `pid`'s main thread has turned its run
/// loop: it answers accessibility requests there, between other work, so what
/// it was handling when asked is done once it answers. This orders the caller
/// after work the app already started, such as an activation it announced or an
/// action it performed; input still on its way to the app is not covered.
pub(crate) fn main_thread_turn(pid: i32, within: std::time::Duration) {
    if within.is_zero() {
        return;
    }
    // macOS treats `0.0` as resetting to the default (~6 s) timeout.
    let seconds = within
        .as_secs_f32()
        .max(super::responsiveness::MIN_AX_MESSAGING_TIMEOUT_SECONDS);
    if let Some(app) = Ax::app_within(pid, seconds) {
        let _ = unsafe { copy_bool_attr(*app, "AXFrontmost") };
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
    super::main_thread::run_ax_mutation(pid, OWN_WINDOW_RAISE_TIMEOUT, move || {
        raise_focused_window_of_pid_here(pid)
    })
    .unwrap_or(false)
}

/// Bound on waiting for the main queue to raise one of this process's own
/// windows; a stalled main thread must not hang the calling worker.
const OWN_WINDOW_RAISE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

fn raise_focused_window_of_pid_here(pid: i32) -> bool {
    // A busy app must not stall the caller's order watch.
    const TIMEOUT_SECONDS: f32 = 0.25;
    let Some(app) = Ax::app_within(pid, TIMEOUT_SECONDS) else {
        return false;
    };
    unsafe {
        let Some(window) = copy_element_attr(*app, "AXFocusedWindow")
            .or_else(|| copy_element_attr(*app, "AXMainWindow"))
        else {
            return false;
        };
        window.set_timeout(TIMEOUT_SECONDS);
        crate::input::skylight::invalidate_primed_key_windows_for_pid(pid);
        let ok = perform_action(*window, "AXRaise") == kAXErrorSuccess;
        crate::input::skylight::invalidate_primed_key_windows_for_pid(pid);
        ok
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
        let Some(target) = Ax::app(pid).and_then(|app| listed_window(*app, window_id)) else {
            return false;
        };
        crate::input::skylight::invalidate_primed_key_windows_for_pid(pid);
        let raised = perform_action(*target, "AXRaise") == kAXErrorSuccess;
        let main = set_bool_attr_true(*target, "AXMain") == kAXErrorSuccess;
        let focused = set_bool_attr_true(*target, "AXFocused") == kAXErrorSuccess;
        crate::input::skylight::invalidate_primed_key_windows_for_pid(pid);
        raised || main || focused
    }
}

/// Bound on each AX call that reads or clears a window's minimized state, and
/// on finding the window.
const MINIMIZED_TIMEOUT_SECONDS: f32 = 1.0;

/// One window of `pid`, found once for repeated reads and writes of its
/// `AXMinimized`, so that a poll does not list every window of the app each
/// time. It is looked up again only when the app says the element is gone.
pub(crate) struct DockWindow {
    pid: i32,
    window_id: u32,
    window: Option<Ax>,
}

impl DockWindow {
    pub(crate) fn new(pid: i32, window_id: u32) -> Self {
        Self {
            pid,
            window_id,
            window: None,
        }
    }

    /// Whether the window sits in the Dock. `None` when the app does not
    /// answer, exposes no such window, or gives it no `AXMinimized`.
    pub(crate) fn minimized(&mut self) -> Option<bool> {
        self.ask(|window| unsafe { read_minimized(**window) })
            .ok()
            .flatten()
    }

    /// Ask the app to take the window out of the Dock. `AXRaise`, `AXMain`
    /// and `AXFocused` leave a minimized window there. The answer to the write
    /// is only a receipt: read [`Self::minimized`] for the effect.
    ///
    /// When the window is this process's own, the write runs on the AppKit
    /// main queue.
    pub(crate) fn unminimize(&mut self) {
        let pid = self.pid;
        let _ = self.ask(|window| {
            let window = window.clone();
            let error =
                super::main_thread::run_ax_mutation(pid, OWN_WINDOW_RAISE_TIMEOUT, move || {
                    crate::input::skylight::invalidate_primed_key_windows_for_pid(pid);
                    let error = unsafe { set_bool_attr(*window, "AXMinimized", false) };
                    crate::input::skylight::invalidate_primed_key_windows_for_pid(pid);
                    error
                })
                .unwrap_or(kAXErrorCannotComplete);
            (error == kAXErrorSuccess).then_some(()).ok_or(error)
        });
    }

    fn ask<T>(&mut self, call: impl Fn(&Ax) -> Result<T, AXError>) -> Result<T, AXError> {
        let (pid, window_id) = (self.pid, self.window_id);
        ask_resolved(&mut self.window, || find_dock_window(pid, window_id), call)
    }
}

/// Call the held element, finding it first when there is none or when the
/// app answers that the held one no longer exists.
fn ask_resolved<W, T>(
    held: &mut Option<W>,
    find: impl FnOnce() -> Option<W>,
    call: impl Fn(&W) -> Result<T, AXError>,
) -> Result<T, AXError> {
    if let Some(window) = held {
        match call(window) {
            Err(kAXErrorInvalidUIElement) => *held = None,
            answer => return answer,
        }
    }
    call(held.insert(find().ok_or(kAXErrorInvalidUIElement)?))
}

fn find_dock_window(pid: i32, window_id: u32) -> Option<Ax> {
    let app = Ax::app(pid)?;
    // Without a deadline the lookup allows each call its own longer timeout.
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_secs_f32(MINIMIZED_TIMEOUT_SECONDS);
    let read = unsafe { copy_ax_windows_including_within(*app, pid, window_id, Some(deadline)) };
    let (window, _) = read
        .windows
        .into_iter()
        .find(|(_, id)| *id == Some(Some(window_id)))?;
    window.set_timeout(MINIMIZED_TIMEOUT_SECONDS);
    Some(window)
}

/// `AXMinimized` in one call; `None` when the element has no such value.
unsafe fn read_minimized(window: AXUIElementRef) -> Result<Option<bool>, AXError> {
    Ok(read_optional_attr(window, "AXMinimized")?.and_then(|value| bool_of(&value)))
}

/// What a window in the Dock is to its app, the one to restore first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum DockRank {
    Main,
    Standard,
    /// A dialog or a panel.
    Other,
}

/// The windows an app lists, by whether they sit in the Dock.
#[derive(Debug, Default)]
pub(crate) struct DockScan {
    /// In the order the app lists them. One without an id can't be addressed.
    pub(crate) minimized: Vec<(Option<u64>, DockRank)>,
    pub(crate) open: Vec<u64>,
    /// The list and the state of every window in it could be read.
    pub(crate) complete: bool,
}

/// Which windows of `pid` sit in the Dock, as `AXWindows` lists them.
pub(crate) fn scan_dock_windows(pid: i32) -> DockScan {
    let Some(app) = Ax::app_within(pid, MINIMIZED_TIMEOUT_SECONDS) else {
        return DockScan::default();
    };
    unsafe {
        let (minimized, open, complete) =
            sort_by_minimized(copy_ax_windows_or_error(*app), |window| {
                window.set_timeout(MINIMIZED_TIMEOUT_SECONDS);
                read_minimized(**window)
            });
        // Only a minimized window has to be told from the main one.
        let main = (!minimized.is_empty())
            .then(|| copy_element_attr(*app, "AXMainWindow"))
            .flatten();
        DockScan {
            minimized: minimized
                .iter()
                .filter_map(|window| {
                    let window_id = match ax_get_window_id_checked(**window) {
                        // It closed after it was read.
                        Err(kAXErrorInvalidUIElement) => return None,
                        answer => answer.ok().flatten(),
                    };
                    let subrole = copy_string_attr(**window, "AXSubrole");
                    let rank = if main.as_ref() == Some(window) {
                        DockRank::Main
                    } else if subrole.as_deref() == Some("AXStandardWindow") {
                        DockRank::Standard
                    } else {
                        DockRank::Other
                    };
                    Some((window_id.map(u64::from), rank))
                })
                .collect(),
            open: open
                .iter()
                .filter_map(|window| ax_get_window_id(**window).map(u64::from))
                .collect(),
            complete,
        }
    }
}

/// Split `windows` into the minimized and the open ones, and say whether
/// every one of them could be read.
fn sort_by_minimized<W>(
    windows: Result<Vec<W>, AXError>,
    mut minimized: impl FnMut(&W) -> Result<Option<bool>, AXError>,
) -> (Vec<W>, Vec<W>, bool) {
    let (mut docked, mut open) = (Vec::new(), Vec::new());
    let windows = match windows {
        Ok(windows) => windows,
        // An app without the attribute has no windows to minimize.
        Err(error) => return (docked, open, is_absent_value_error(error)),
    };
    let mut complete = true;
    for window in windows {
        let started = std::time::Instant::now();
        match minimized(&window) {
            Ok(Some(true)) => docked.push(window),
            // A window without the attribute cannot be minimized.
            Ok(_) => open.push(window),
            // It closed after it was listed.
            Err(kAXErrorInvalidUIElement) => {}
            Err(error) => {
                complete = false;
                // Every further read would wait out its timeout as well.
                let stopped_answering = super::responsiveness::classify_ipc_error(
                    error,
                    started.elapsed(),
                    MINIMIZED_TIMEOUT_SECONDS,
                    None,
                    std::time::Instant::now(),
                );
                if stopped_answering.is_some() {
                    break;
                }
            }
        }
    }
    (docked, open, complete)
}

/// The window `AXWindows` of `app` lists under `window_id`.
///
/// # Safety
///
/// `app` must be a valid application element.
pub unsafe fn listed_window(app: AXUIElementRef, window_id: u32) -> Option<Ax> {
    copy_ax_windows(app)
        .into_iter()
        .find(|window| ax_get_window_id(**window) == Some(window_id))
}

/// Like [`listed_window`], clamping `app` and each queried window handle to
/// `deadline` and stopping early when `cancel` is set or `deadline` expires.
///
/// # Safety
///
/// `app` must be a valid application element.
pub(crate) unsafe fn listed_window_within(
    app: AXUIElementRef,
    window_id: u32,
    deadline: Option<std::time::Instant>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Option<Ax> {
    use super::responsiveness::{
        apply_messaging_timeout, ElementTimeoutReset, RawTimeoutReset, AX_MESSAGING_TIMEOUT_SECONDS,
    };
    let is_cancelled = || cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire));
    if is_cancelled() {
        return None;
    }
    let _reset_app = deadline.map(|_| RawTimeoutReset::new(app));
    apply_messaging_timeout(app, deadline, AX_MESSAGING_TIMEOUT_SECONDS)?;
    for window in copy_ax_windows(app) {
        if is_cancelled() {
            return None;
        }
        let matched = {
            let _reset_win = deadline.map(|_| ElementTimeoutReset::new(&window));
            apply_messaging_timeout(*window, deadline, AX_MESSAGING_TIMEOUT_SECONDS)?;
            ax_get_window_id(*window) == Some(window_id)
        };
        if matched {
            return Some(window);
        }
    }
    None
}

/// The CGWindowID of the window that holds `pid`'s focused UI element
/// (`AXFocusedUIElement` → `AXWindow`). `None` when the app reports no focused
/// element: a LibreOffice that has never been active names a focused window
/// but has no focused element, and drops every key posted to it.
pub fn focused_element_window_id_of_pid(pid: i32) -> Option<u32> {
    let element = focused_element_of_pid(pid)?;
    unsafe { ax_get_window_id(*copy_element_attr(*element, "AXWindow")?) }
}

/// Like [`focused_element_window_id_of_pid`], clamping each AX IPC to `deadline`
/// and returning `None` immediately when `cancel` is set or `deadline` expires.
pub(crate) fn focused_element_window_id_of_pid_within(
    pid: i32,
    deadline: Option<std::time::Instant>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Option<u32> {
    use super::responsiveness::{
        apply_messaging_timeout, ElementTimeoutReset, AX_MESSAGING_TIMEOUT_SECONDS,
    };
    let is_cancelled = || cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire));
    if is_cancelled() {
        return None;
    }
    let app = Ax::app(pid)?;
    let _reset_app = deadline.map(|_| ElementTimeoutReset::new(&app));
    unsafe { apply_messaging_timeout(*app, deadline, AX_MESSAGING_TIMEOUT_SECONDS)? };
    let element = unsafe { copy_element_attr(*app, "AXFocusedUIElement")? };
    if is_cancelled() {
        return None;
    }
    let _reset_element = deadline.map(|_| ElementTimeoutReset::new(&element));
    unsafe { apply_messaging_timeout(*element, deadline, AX_MESSAGING_TIMEOUT_SECONDS)? };
    let window = unsafe { copy_element_attr(*element, "AXWindow")? };
    if is_cancelled() {
        return None;
    }
    let _reset_window = deadline.map(|_| ElementTimeoutReset::new(&window));
    unsafe { apply_messaging_timeout(*window, deadline, AX_MESSAGING_TIMEOUT_SECONDS)? };
    unsafe { ax_get_window_id(*window) }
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
    let focused = Ax::app_within(pid, READ_TIMEOUT_SECONDS)
        .and_then(|app| unsafe { copy_element_attr(*app, "AXFocusedUIElement") });
    let Some(element) = focused else {
        return (None, None);
    };
    element.set_timeout(READ_TIMEOUT_SECONDS);
    unsafe {
        (
            copy_string_attr(*element, "AXRole"),
            ax_get_window_id(*element),
        )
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
/// `element` must be valid.
pub unsafe fn copy_children(element: AXUIElementRef) -> Vec<Ax> {
    copy_children_checked(element).unwrap_or_default()
}

/// Copy children while preserving read failures for mutation admission.
///
/// # Safety
///
/// `element` must be valid.
pub unsafe fn copy_children_checked(element: AXUIElementRef) -> Result<Vec<Ax>, AXError> {
    elements_of(&copy_attr(element, "AXChildren")?).ok_or(kAXErrorFailure)
}

/// Get at most the first `max` children of an AX element. Only those are
/// read from the application.
///
/// # Safety
///
/// `element` must be valid.
pub unsafe fn copy_children_limited(element: AXUIElementRef, max: usize) -> Vec<Ax> {
    copy_elements_limited(element, "AXChildren", max).unwrap_or_default()
}

/// As for `copy_children_limited`, preserving failures so a bounded, partial
/// walk cannot be mistaken for a complete inventory of the browser chrome.
pub(super) unsafe fn copy_elements_limited(
    element: AXUIElementRef,
    name: &str,
    max: usize,
) -> Result<Vec<Ax>, AXError> {
    let attr = CFStr::new(name);
    let mut value: CFArrayRef = std::ptr::null();
    let err = AXUIElementCopyAttributeValues(
        element,
        attr.as_concrete_TypeRef(),
        0,
        CFIndex::try_from(max).unwrap_or(CFIndex::MAX),
        &mut value,
    );
    if is_absent_value_error(err) {
        return Ok(Vec::new());
    }
    if err != kAXErrorSuccess || value.is_null() {
        return Err(err);
    }
    elements_of(&CFType::wrap_under_create_rule(value as CFTypeRef)).ok_or(kAXErrorFailure)
}

/// The AX elements of an array; `None` when `value` is not one.
pub(crate) unsafe fn elements_of(value: &CFType) -> Option<Vec<Ax>> {
    let array = value.downcast::<CFArray>()?;
    Some(
        array
            .iter()
            .filter_map(|item| element_of(&CFType::wrap_under_get_rule(*item)))
            .collect(),
    )
}

/// A new reference to `value` when it is an AX element.
pub(super) unsafe fn element_of(value: &CFType) -> Option<Ax> {
    (value.type_of() == AXUIElementGetTypeID())
        .then(|| Ax::retain(value.as_CFTypeRef() as AXUIElementRef))
        .flatten()
}

/// Copy an AX element-valued attribute.
///
/// # Safety
///
/// `element` must be valid.
pub unsafe fn copy_element_attr(element: AXUIElementRef, attr_name: &str) -> Option<Ax> {
    element_of(&copy_attr(element, attr_name).ok()?)
}

/// `element` and its `AXParent` chain, at most `max` elements, each read only
/// when it is reached.
///
/// # Safety
///
/// `element` must be valid.
pub unsafe fn ancestry(element: AXUIElementRef, max: usize) -> impl Iterator<Item = Ax> {
    let start = Ax::retain(element);
    let mut last: Option<Ax> = None;
    std::iter::from_fn(move || {
        last = match &last {
            Some(current) => copy_element_attr(**current, "AXParent"),
            None => start.clone(),
        };
        last.clone()
    })
    .take(max)
    .fuse()
}

/// Whether `hit` is `target` or a descendant within a few ancestors.
///
/// # Safety
///
/// Both must be valid `AXUIElementRef`s.
pub(crate) unsafe fn is_self_or_ancestor(hit: AXUIElementRef, target: AXUIElementRef) -> bool {
    const MAX_ANCESTORS: usize = 5;
    Ax::retain(target)
        .is_some_and(|target| ancestry(hit, MAX_ANCESTORS + 1).any(|element| element == target))
}

/// Whether `element` answers a read of `attr_name` with no value or as
/// unsupported. A failed read is not an absence.
///
/// # Safety
///
/// `element` must be a valid `AXUIElementRef`.
pub unsafe fn attr_is_absent(element: AXUIElementRef, attr_name: &str) -> bool {
    matches!(
        read_attr(element, attr_name),
        Err(kAXErrorNoValue | kAXErrorAttributeUnsupported)
    )
}

/// Whether `element` no longer exists: a read answers `kAXErrorInvalidUIElement`.
///
/// # Safety
///
/// `element` must be a valid (retained) `AXUIElementRef`.
pub unsafe fn element_destroyed(element: AXUIElementRef) -> bool {
    matches!(read_attr(element, "AXRole"), Err(kAXErrorInvalidUIElement))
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

/// Set an attribute to any CF value.
unsafe fn set_attr(element: AXUIElementRef, attr_name: &str, value: CFTypeRef) -> AXError {
    let attr = CFStr::new(attr_name);
    AXUIElementSetAttributeValue(element, attr.as_concrete_TypeRef(), value)
}

/// Set an attribute to the C struct `value`, packed as an `AXValue` of `kind`.
unsafe fn set_ax_value<T>(
    element: AXUIElementRef,
    attr_name: &str,
    kind: AXValueType,
    value: &T,
) -> AXError {
    let value = AXValueCreate(kind, (&raw const *value).cast());
    if value.is_null() {
        return kAXErrorFailure;
    }
    let value = CFType::wrap_under_create_rule(value as CFTypeRef);
    set_attr(element, attr_name, value.as_CFTypeRef())
}

/// Set an AX attribute to a CFString value.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn set_string_attr(element: AXUIElementRef, attr_name: &str, value: &str) -> AXError {
    set_attr(element, attr_name, CFStr::new(value).as_CFTypeRef())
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
    set_attr(element, attr_name, CFNumber::from(value).as_CFTypeRef())
}

/// Set an AX element attribute such as `AXFocusedWindow`.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn set_element_attr(element: AXUIElementRef, attr_name: &str, value: &Ax) -> AXError {
    set_attr(element, attr_name, **value as CFTypeRef)
}

/// Set an AX CGPoint attribute such as `AXPosition`.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn set_point_attr(element: AXUIElementRef, attr_name: &str, x: f64, y: f64) -> AXError {
    set_ax_value(
        element,
        attr_name,
        kAXValueCGPointType,
        &CGPointValue { x, y },
    )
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
    let size = CGSizeValue { width, height };
    set_ax_value(element, attr_name, kAXValueCGSizeType, &size)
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
    let range = CFRangeValue { location, length };
    set_ax_value(element, attr_name, kAXValueCFRangeType, &range)
}

/// Read an AX CFRange attribute as `(location, length)`.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub unsafe fn copy_range_attr(element: AXUIElementRef, attr_name: &str) -> Option<(isize, isize)> {
    let range: CFRangeValue = copy_ax_value(element, attr_name, kAXValueCFRangeType)?;
    Some((range.location, range.length))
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
    set_attr(element, attr_name, CFBoolean::from(value).as_CFTypeRef())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessibilityOptIn {
    ManualAccessibility,
    EnhancedUserInterface,
    /// The app is neither Chromium nor Electron: nothing was written, and
    /// nothing needs enabling.
    NotNeeded,
    /// The app rejected the `AXEnhancedUserInterface` write, yet reads it back as set.
    Deferred,
    /// The app rejected both attributes.
    Refused,
    NotAccepted,
}

/// [`enable_chromium_accessibility`] with every AX IPC clamped to `deadline`.
/// Returns any [`super::responsiveness::AxIpcStop`] caused by deadline expiry
/// or a waited-out timeout so callers can short-circuit instead of cascading
/// into subsequent AX calls.
///
/// # Safety
///
/// `app_element` must be a valid, live application `AXUIElementRef`.
pub(crate) unsafe fn enable_chromium_accessibility_within(
    app_element: AXUIElementRef,
    deadline: Option<std::time::Instant>,
    is_chromium_family: impl FnOnce() -> bool,
) -> (AccessibilityOptIn, Option<super::responsiveness::AxIpcStop>) {
    use super::responsiveness::{
        apply_messaging_timeout, classify_ipc_error, AxIpcStop, RawTimeoutReset,
        AX_MESSAGING_TIMEOUT_SECONDS,
    };
    let stop = std::cell::Cell::new(None);
    let opt_in = choose_accessibility_opt_in(
        |attr| {
            let Some(applied) =
                apply_messaging_timeout(app_element, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
            else {
                if stop.get().is_none() {
                    stop.set(Some(AxIpcStop::Timeout));
                }
                return kAXErrorCannotComplete;
            };
            let _reset = deadline.map(|_| RawTimeoutReset::new(app_element));
            let started = std::time::Instant::now();
            let err = set_bool_attr_true(app_element, attr);
            if err != kAXErrorSuccess {
                if let Some(ipc_stop) = classify_ipc_error(
                    err,
                    started.elapsed(),
                    applied,
                    deadline,
                    std::time::Instant::now(),
                ) {
                    stop.set(Some(ipc_stop));
                }
            }
            err
        },
        is_chromium_family,
        |attr| {
            if stop.get().is_some() {
                return false;
            }
            let Some(applied) =
                apply_messaging_timeout(app_element, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
            else {
                if stop.get().is_none() {
                    stop.set(Some(AxIpcStop::Timeout));
                }
                return false;
            };
            let _reset = deadline.map(|_| RawTimeoutReset::new(app_element));
            let started = std::time::Instant::now();
            match read_attr(app_element, attr) {
                Ok(value) => value.as_ref().and_then(bool_of) == Some(true),
                Err(err) => {
                    if let Some(ipc_stop) = classify_ipc_error(
                        err,
                        started.elapsed(),
                        applied,
                        deadline,
                        std::time::Instant::now(),
                    ) {
                        stop.set(Some(ipc_stop));
                    }
                    false
                }
            }
        },
    );
    let stop = stop.get();
    let opt_in = if stop.is_some() && opt_in == AccessibilityOptIn::Refused {
        AccessibilityOptIn::NotAccepted
    } else {
        opt_in
    };
    (opt_in, stop)
}

fn choose_accessibility_opt_in(
    mut set_true: impl FnMut(&str) -> AXError,
    is_chromium_family: impl FnOnce() -> bool,
    reads_true: impl FnOnce(&str) -> bool,
) -> AccessibilityOptIn {
    if !is_chromium_family() {
        return AccessibilityOptIn::NotNeeded;
    }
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
    ax_get_window_id_checked(element).ok().flatten()
}

/// [`ax_get_window_id`], preserving the `AXError` on failure so callers can
/// distinguish a missing window id from a timed-out or unresponsive app.
///
/// # Safety
///
/// `element` must be a valid, live window `AXUIElementRef`.
pub(crate) unsafe fn ax_get_window_id_checked(
    element: AXUIElementRef,
) -> Result<Option<u32>, AXError> {
    let mut wid: u32 = 0;
    let err = _AXUIElementGetWindow(element, &mut wid);
    if err == kAXErrorSuccess {
        Ok((wid != 0).then_some(wid))
    } else {
        Err(err)
    }
}

/// Read the `AXWindows` attribute of an application element.
/// Unlike `AXChildren`, this returns the window list regardless of whether
/// the app is frontmost.
///
/// # Safety
///
/// `element` must be valid.
pub unsafe fn copy_ax_windows(element: AXUIElementRef) -> Vec<Ax> {
    copy_ax_windows_or_error(element).unwrap_or_default()
}

/// # Safety
///
/// `element` must be valid.
pub unsafe fn copy_ax_windows_or_error(element: AXUIElementRef) -> Result<Vec<Ax>, AXError> {
    let value = read_attr(element, "AXWindows")?;
    Ok(value
        .and_then(|value| elements_of(&value))
        .unwrap_or_default())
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
    let max_seconds = ceiling.unwrap_or(super::responsiveness::AX_MESSAGING_TIMEOUT_SECONDS);
    super::responsiveness::clamp_messaging_timeout(element, deadline, max_seconds).is_some()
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
pub fn copy_ax_window_by_remote_token(
    pid: i32,
    window_id: u32,
    deadline: std::time::Instant,
) -> Option<Ax> {
    for element_id in 0..MAX_REMOTE_TOKEN_ELEMENT_ID {
        if std::time::Instant::now() > deadline {
            return None;
        }
        let token =
            core_foundation::data::CFData::from_buffer(&remote_token_bytes(pid, element_id));
        let element = unsafe {
            Ax::adopt(_AXUIElementCreateWithRemoteToken(
                token.as_concrete_TypeRef(),
            ))
        };
        let Some(element) = element else {
            continue;
        };
        if unsafe {
            is_window_with_id(
                *element,
                window_id,
                deadline,
                Some(REMOTE_TOKEN_CANDIDATE_TIMEOUT_SECONDS),
            )
        } {
            // The snapshot walk reads the whole subtree through this element;
            // restore the system default so slow apps are not cut off at the
            // probe's per-candidate timeout (issue #4082).
            element.set_timeout(0.0);
            return Some(element);
        }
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

/// The `AXWindow` of `pid`'s application under `window_id`, also when
/// `AXWindows` does not list it. Some apps expose an on-screen window only
/// through `AXChildren`, `AXFocusedWindow` or `AXMainWindow` (LibreOffice
/// reuses one document frame that way), and macOS drops windows on other
/// Spaces from the list. See [`find_unlisted_window`] for the lookup order;
/// every source admits only an `AXWindow` whose `_AXUIElementGetWindow` is
/// exactly `window_id`.
///
/// # Safety
///
/// `app` must be the valid application element of `pid`.
pub unsafe fn window_of_app(app: AXUIElementRef, pid: i32, window_id: u32) -> Option<Ax> {
    copy_ax_windows_including_or_error(app, pid, window_id)
        .0
        .into_iter()
        .find(|window| ax_get_window_id(**window) == Some(window_id))
}

/// Result of [`copy_ax_windows_including_within`], preserving each already-
/// queried `_AXUIElementGetWindow` result so callers (`scope_top_level`) do not
/// issue a second IPC for the same window element.
pub(crate) struct AxWindowsRead {
    /// `(window, known_window_id)` where `Some(id)` records an already-queried
    /// `_AXUIElementGetWindow` result and `None` means it has not been queried yet.
    pub(crate) windows: Vec<(Ax, Option<Option<u32>>)>,
    pub(crate) error: Option<AXError>,
    pub(crate) stop: Option<super::responsiveness::AxIpcStop>,
}

fn should_short_circuit_unlisted_probe(
    error: AXError,
    waited: std::time::Duration,
    applied_timeout_s: f32,
    deadline: Option<std::time::Instant>,
    now: std::time::Instant,
) -> (bool, Option<super::responsiveness::AxIpcStop>) {
    if error == kAXErrorAPIDisabled {
        return (true, None);
    }
    let stop =
        super::responsiveness::classify_ipc_error(error, waited, applied_timeout_s, deadline, now);
    (stop.is_some(), stop)
}

#[allow(clippy::type_complexity)]
fn collect_ax_windows_including<W>(
    requested: u32,
    initial: Result<(Vec<W>, Option<AXError>), (AXError, Option<super::responsiveness::AxIpcStop>)>,
    mut window_id_of: impl FnMut(&W) -> Result<Option<u32>, super::responsiveness::AxIpcStop>,
    find_unlisted: impl FnOnce() -> Option<W>,
) -> (
    Vec<(W, Option<Option<u32>>)>,
    Option<AXError>,
    Option<super::responsiveness::AxIpcStop>,
) {
    let (raw_windows, error) = match initial {
        Ok(ok) => ok,
        Err((error, stop)) => return (Vec::new(), Some(error), stop),
    };
    let mut listed = false;
    let mut stop = None;
    let mut windows = Vec::with_capacity(raw_windows.len());
    for window in raw_windows {
        if !listed && stop.is_none() {
            match window_id_of(&window) {
                Ok(id) => {
                    if id == Some(requested) {
                        listed = true;
                    }
                    windows.push((window, Some(id)));
                    continue;
                }
                Err(ipc_stop) => {
                    stop = Some(ipc_stop);
                }
            }
        }
        windows.push((window, None));
    }
    if stop.is_some() || listed {
        return (windows, error, stop);
    }
    if let Some(found) = find_unlisted() {
        windows.push((found, Some(Some(requested))));
    }
    (windows, error, None)
}

/// [`copy_ax_windows_including_or_error`] bounded by `deadline`. Short-circuits
/// without probing unlisted windows when `AXWindows` returns `kAXErrorAPIDisabled`
/// or waits out its messaging timeout (or `deadline` expires).
///
/// # Safety
///
/// `app` must be the valid application element of `pid`.
pub(crate) unsafe fn copy_ax_windows_including_within(
    app: AXUIElementRef,
    pid: i32,
    window_id: u32,
    deadline: Option<std::time::Instant>,
) -> AxWindowsRead {
    use super::responsiveness::{
        apply_messaging_timeout, classify_ipc_error, AxIpcStop, ElementTimeoutReset,
        RawTimeoutReset, AX_MESSAGING_TIMEOUT_SECONDS,
    };
    let Some(applied) = apply_messaging_timeout(app, deadline, AX_MESSAGING_TIMEOUT_SECONDS) else {
        return AxWindowsRead {
            windows: Vec::new(),
            error: None,
            stop: Some(AxIpcStop::Timeout),
        };
    };
    let _app_reset = deadline.map(|_| RawTimeoutReset::new(app));
    let started = std::time::Instant::now();
    let initial = match copy_ax_windows_or_error(app) {
        Ok(windows) => {
            if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                return AxWindowsRead {
                    windows: windows.into_iter().map(|w| (w, None)).collect(),
                    error: None,
                    stop: Some(AxIpcStop::Timeout),
                };
            }
            Ok((windows, None))
        }
        Err(error) => {
            let now = std::time::Instant::now();
            let (short_circuit, stop) = should_short_circuit_unlisted_probe(
                error,
                started.elapsed(),
                applied,
                deadline,
                now,
            );
            if short_circuit {
                Err((error, stop))
            } else {
                Ok((Vec::new(), Some(error)))
            }
        }
    };
    let (windows, error, mut stop) = collect_ax_windows_including(
        window_id,
        initial,
        |window| {
            let Some(applied) =
                apply_messaging_timeout(**window, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
            else {
                return Err(AxIpcStop::Timeout);
            };
            let _reset = deadline.map(|_| ElementTimeoutReset::new(window));
            let started = std::time::Instant::now();
            match ax_get_window_id_checked(**window) {
                Ok(id) => Ok(id),
                Err(error) => {
                    if let Some(ipc_stop) = classify_ipc_error(
                        error,
                        started.elapsed(),
                        applied,
                        deadline,
                        std::time::Instant::now(),
                    ) {
                        Err(ipc_stop)
                    } else {
                        Ok(None)
                    }
                }
            }
        },
        || {
            let now = std::time::Instant::now();
            let probe_cap = now + REMOTE_TOKEN_PROBE_DEADLINE;
            let probe_deadline = deadline.map_or(probe_cap, |d| d.min(probe_cap));
            if now >= probe_deadline {
                return None;
            }
            find_unlisted_window(
                false,
                || copy_app_window_by_attribute(pid, window_id, probe_deadline),
                || {
                    should_probe_off_space_window(false, || {
                        crate::windows::window_space_view_by_id(window_id)
                    })
                },
                || copy_ax_window_by_remote_token(pid, window_id, probe_deadline),
            )
        },
    );
    if stop.is_none() && deadline.is_some_and(|d| std::time::Instant::now() >= d) {
        stop = Some(AxIpcStop::Timeout);
    }
    AxWindowsRead {
        windows,
        error,
        stop,
    }
}

/// `AXWindows` of `pid`'s application element, plus the requested window when
/// `AXWindows` does not list it (see [`window_of_app`]).
///
/// # Safety
///
/// `app` must be the valid application element of `pid`.
pub unsafe fn copy_ax_windows_including_or_error(
    app: AXUIElementRef,
    pid: i32,
    window_id: u32,
) -> (Vec<Ax>, Option<AXError>) {
    let read = copy_ax_windows_including_within(app, pid, window_id, None);
    (
        read.windows.into_iter().map(|(window, _)| window).collect(),
        read.error,
    )
}

/// Cached `_AXUIElementGetWindow` result for an `AXWindows` entry: `Some(id)`
/// reuses a prior read (including `Some(None)` for an unmappable element);
/// `None` requests a fresh lookup.
pub(crate) type CachedAxWindowId = Option<Option<u32>>;

/// Pre-fetched `AXWindows` list paired with optional cached window ids.
pub(crate) type ListedAxWindows = Result<Vec<(Ax, CachedAxWindowId)>, AXError>;

/// Result of [`copy_ax_window_union_from_listed`]: deduplicated `(element,
/// cached_window_id)` pairs (avoiding a second `_AXUIElementGetWindow` IPC),
/// completeness flag, and `AXFocusedWindow` if `referenced_windows` already
/// read it.
pub(crate) struct AxWindowUnion {
    pub(crate) windows: Vec<(Ax, Option<u32>)>,
    pub(crate) complete: bool,
    pub(crate) focused_window: Option<Ax>,
}

/// Every `AXWindow` of `pid`'s application: `AXWindows` ∪ `AXChildren` ∪
/// `AXFocusedWindow` ∪ `AXMainWindow` ∪ the focused element's `AXWindow`,
/// deduplicated by CGWindowID. When `requested` is given and none of those
/// sources holds it, the remote-token probe looks for it if it is off-Space
/// (see [`should_probe_off_space_window`]).
///
/// Unlike [`copy_ax_windows_including_or_error`], which adds only the requested
/// window, this keeps every unlisted sibling too, so a caller that counts or
/// searches windows sees the same top-level set the snapshot walks: an app
/// may leave several on-screen windows out of `AXWindows` (LibreOffice
/// reuses one document frame that way). A source other than `AXWindows`
/// contributes only an element whose role is `AXWindow` and whose
/// `_AXUIElementGetWindow` resolves. Those reads share one deadline, so an
/// app that stops answering cannot hold the lookup past it. The flag is false
/// when the set may be missing a window:
/// `AXWindows` or `AXChildren` failed or timed out, or the deadline cut a
/// read short. A caller counting siblings must treat that as unproven.
///
/// # Safety
///
/// `app` must be the valid application element of `pid`.
pub unsafe fn copy_ax_window_union(
    app: AXUIElementRef,
    pid: i32,
    requested: Option<u32>,
) -> (Vec<Ax>, bool) {
    let listed = copy_ax_windows_or_error(app)
        .map(|windows| windows.into_iter().map(|window| (window, None)).collect());
    let union = copy_ax_window_union_from_listed(pid, listed, requested);
    (
        union
            .windows
            .into_iter()
            .map(|(window, _)| window)
            .collect(),
        union.complete,
    )
}

/// [`copy_ax_window_union`] starting from an already-fetched `AXWindows` read
/// whose elements may carry cached `Option<Option<u32>>` window ids (`Some(id)`
/// reuses a prior `_AXUIElementGetWindow` result including `Some(None)`; `None`
/// queries `_AXUIElementGetWindow` once).
/// Reuses the single `AXFocusedWindow` read performed while scanning
/// `referenced_windows` so callers do not issue a duplicate IPC.
///
/// # Safety
///
/// Every element in `listed` must be a valid `AXUIElementRef` belonging to `pid`.
pub(crate) unsafe fn copy_ax_window_union_from_listed(
    pid: i32,
    listed: ListedAxWindows,
    requested: Option<u32>,
) -> AxWindowUnion {
    copy_ax_window_union_from_listed_within(pid, listed, requested, None)
}

/// [`copy_ax_window_union_from_listed`] with its probe deadline clamped to
/// `caller_deadline.min(now + REMOTE_TOKEN_PROBE_DEADLINE)`.
///
/// # Safety
///
/// Every element in `listed` must be a valid `AXUIElementRef` belonging to `pid`.
pub(crate) unsafe fn copy_ax_window_union_from_listed_within(
    pid: i32,
    listed: ListedAxWindows,
    requested: Option<u32>,
    caller_deadline: Option<std::time::Instant>,
) -> AxWindowUnion {
    let mut complete = true;
    let listed = match listed {
        Ok(windows) => windows,
        // Accessibility is off for this process: every other read fails too.
        Err(error) if error == kAXErrorAPIDisabled => {
            return AxWindowUnion {
                windows: Vec::new(),
                complete: false,
                focused_window: None,
            };
        }
        Err(_) => {
            complete = false;
            Vec::new()
        }
    };
    let now = std::time::Instant::now();
    let cap = now + REMOTE_TOKEN_PROBE_DEADLINE;
    let deadline = caller_deadline.map_or(cap, |d| d.min(cap));
    if now >= deadline {
        return AxWindowUnion {
            windows: Vec::new(),
            complete: false,
            focused_window: None,
        };
    }
    let reader = AppReader::new(pid, deadline);
    let children = || match reader.as_ref().map(AppReader::children) {
        Some(Ok(children)) => children,
        _ => Vec::new(),
    };
    let exposed = std::iter::once_with(children)
        .flatten()
        .chain(reader.iter().flat_map(|reader| reader.referenced_windows()));
    let exposed_window_id = |element: &Ax| {
        let reader = reader.as_ref()?;
        let id = (reader.within(**element)
            && copy_string_attr(**element, "AXRole").as_deref() == Some("AXWindow")
            && reader.within(**element))
        .then(|| ax_get_window_id(**element))
        .flatten();
        if id.is_some() {
            // Callers read attributes and subtrees through the element; give
            // it the system default timeout, as the remote-token probe does.
            element.set_timeout(0.0);
        }
        id
    };
    let windows = union_ax_windows_with_ids(
        listed,
        exposed,
        |window| {
            let reader = reader.as_ref()?;
            if !reader.within(**window) {
                return None;
            }
            let _reset = super::responsiveness::RawTimeoutReset::new(**window);
            ax_get_window_id(**window)
        },
        exposed_window_id,
        requested,
        |window_id| {
            should_probe_off_space_window(false, || {
                crate::windows::window_space_view_by_id(window_id)
            })
            .then(|| copy_ax_window_by_remote_token(pid, window_id, deadline))
            .flatten()
        },
    );
    let (complete, focused_window) = match reader {
        Some(reader) => {
            let complete = complete && !reader.cut_short.get();
            let focused = reader.focused_window.into_inner();
            if let Some(ref fw) = focused {
                // Restore default messaging timeout after deadline-capped read.
                fw.set_timeout(0.0);
            }
            (complete, focused)
        }
        None => (false, None),
    };
    AxWindowUnion {
        windows,
        complete,
        focused_window,
    }
}

/// Reads of one application's window references that share a deadline, through
/// an application element of their own, so capping its timeout to the time
/// left leaves the caller's element alone.
struct AppReader {
    app: Ax,
    deadline: std::time::Instant,
    /// The deadline or a timeout kept some read from answering.
    cut_short: std::cell::Cell<bool>,
    /// Retained copy of `AXFocusedWindow` if read by [`Self::referenced_windows`].
    focused_window: std::cell::RefCell<Option<Ax>>,
}

impl AppReader {
    fn new(pid: i32, deadline: std::time::Instant) -> Option<Self> {
        Some(Self {
            app: Ax::app(pid)?,
            deadline,
            cut_short: false.into(),
            focused_window: std::cell::RefCell::new(None),
        })
    }

    /// Cap `element`'s reads to the time left; false once there is none.
    fn within(&self, element: AXUIElementRef) -> bool {
        let within = unsafe { cap_messaging_timeout(element, self.deadline, None) };
        if !within {
            self.cut_short.set(true);
        }
        within
    }

    fn element(&self, of: &Ax, attribute: &str) -> Option<Ax> {
        self.within(**of)
            .then(|| unsafe { copy_element_attr(**of, attribute) })
            .flatten()
    }

    fn children(&self) -> Result<Vec<Ax>, AXError> {
        if !self.within(*self.app) {
            return Err(kAXErrorCannotComplete);
        }
        // No children is an answer; a timeout is not.
        unsafe { copy_children_checked(*self.app) }.inspect_err(|&error| {
            if error == kAXErrorCannotComplete {
                self.cut_short.set(true);
            }
        })
    }

    /// The focused window, the main window and the focused element's window,
    /// each read only when the one before it was not taken.
    fn referenced_windows(&self) -> impl Iterator<Item = Ax> + '_ {
        let focused_element_window = move || {
            let element = self.element(&self.app, "AXFocusedUIElement")?;
            self.element(&element, "AXWindow")
        };
        ["AXFocusedWindow", "AXMainWindow"]
            .into_iter()
            .filter_map(move |attribute| {
                let element = self.element(&self.app, attribute)?;
                if attribute == "AXFocusedWindow" {
                    *self.focused_window.borrow_mut() = Some(element.clone());
                }
                Some(element)
            })
            .chain(std::iter::once_with(focused_element_window).flatten())
    }
}

/// The window set of [`copy_ax_window_union`]: every `listed` element (an
/// `AXWindows` entry, optionally carrying a pre-resolved `Option<u32>`
/// CGWindowID) and every `exposed` element `exposed_window_id` maps, keeping
/// the first element of each CGWindowID alongside its resolved id.
/// `probe_off_space` runs only when `requested` is given and still missing;
/// it decides itself whether the window qualifies for the costly probe.
pub(crate) fn union_ax_windows_with_ids<E>(
    listed: Vec<(E, CachedAxWindowId)>,
    exposed: impl Iterator<Item = E>,
    listed_window_id: impl Fn(&E) -> Option<u32>,
    exposed_window_id: impl Fn(&E) -> Option<u32>,
    requested: Option<u32>,
    probe_off_space: impl FnOnce(u32) -> Option<E>,
) -> Vec<(E, Option<u32>)> {
    let mut seen = std::collections::HashSet::new();
    let mut windows = Vec::new();
    for (window, cached_id) in listed {
        let id = cached_id.unwrap_or_else(|| listed_window_id(&window));
        if id.is_none_or(|id| seen.insert(id)) {
            windows.push((window, id));
        }
    }
    for window in exposed {
        if let Some(id) = exposed_window_id(&window) {
            if seen.insert(id) {
                windows.push((window, Some(id)));
            }
        }
    }
    if let Some(requested) = requested.filter(|id| !seen.contains(id)) {
        if let Some(probed) = probe_off_space(requested) {
            windows.push((probed, Some(requested)));
        }
    }
    windows
}

/// The window set of [`copy_ax_window_union`]: every `listed` element (an
/// `AXWindows` entry) and every `exposed` element `exposed_window_id` maps,
/// keeping the first element of each CGWindowID.
/// `probe_off_space` runs only when `requested` is given and still missing;
/// it decides itself whether the window qualifies for the costly probe.
#[cfg(test)]
pub(crate) fn union_ax_windows<E>(
    listed: Vec<E>,
    exposed: impl Iterator<Item = E>,
    listed_window_id: impl Fn(&E) -> Option<u32>,
    exposed_window_id: impl Fn(&E) -> Option<u32>,
    requested: Option<u32>,
    probe_off_space: impl FnOnce(u32) -> Option<E>,
) -> Vec<E> {
    union_ax_windows_with_ids(
        listed.into_iter().map(|window| (window, None)).collect(),
        exposed,
        listed_window_id,
        exposed_window_id,
        requested,
        probe_off_space,
    )
    .into_iter()
    .map(|(window, _)| window)
    .collect()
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
/// so an app that stops answering cannot hold the lookup past it.
pub(crate) fn copy_app_window_by_attribute(
    pid: i32,
    window_id: u32,
    deadline: std::time::Instant,
) -> Option<Ax> {
    let reader = AppReader::new(pid, deadline)?;
    let is_target = |window: &Ax| unsafe { is_window_with_id(**window, window_id, deadline, None) };
    let found = reader
        .referenced_windows()
        .find(is_target)
        .or_else(|| reader.children().ok()?.into_iter().find(is_target))?;
    // The snapshot walk reads the whole subtree through this element; give it
    // the system default timeout, as the remote-token probe does.
    found.set_timeout(0.0);
    Some(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::windows::WindowSpaceView;
    use core_foundation::string::CFStringCreateWithCharacters;

    /// A fake AX element: (AXRole, `_AXUIElementGetWindow`).
    type Fake = (&'static str, Option<u32>);

    fn union_of(
        listed: Vec<Fake>,
        exposed: Vec<Fake>,
        requested: Option<u32>,
        probe: Option<Fake>,
    ) -> (Vec<Fake>, bool) {
        let mut probed = false;
        let windows = union_ax_windows(
            listed,
            exposed.into_iter(),
            |w: &Fake| w.1,
            |w: &Fake| (w.0 == "AXWindow").then_some(w.1).flatten(),
            requested,
            |_| {
                probed = true;
                probe
            },
        );
        (windows, probed)
    }

    #[test]
    fn short_and_long_ax_strings_preserve_embedded_nuls_and_unicode() {
        for n in [0, 58, 59, 60, 61, 62, 63, 64, 4096] {
            let text = format!("{}\0中😀", "x".repeat(n));
            assert_eq!(lossy_string(&CFStr::new(&text)), text);
        }
    }

    #[test]
    fn half_an_emoji_reads_as_a_replacement_character() {
        for (utf16, expected) in [
            (&[0x48, 0x69, 0xD83D][..], "Hi\u{FFFD}"),
            (&[0xDE00, 0x48, 0x69][..], "\u{FFFD}Hi"),
            (&[0x48, 0xD83D, 0xDE00][..], "H\u{1F600}"),
            (&[][..], ""),
        ] {
            let value = unsafe {
                CFStr::wrap_under_create_rule(CFStringCreateWithCharacters(
                    std::ptr::null(),
                    utf16.as_ptr(),
                    utf16.len() as CFIndex,
                ))
            }
            .into_CFType();
            assert_eq!(string_of(&value).as_deref(), Some(expected));
            let stringish = stringish_of(&value).unwrap();
            assert_eq!(stringish.string_value.as_deref(), Some(expected));
            assert_eq!(stringish.state_value, expected);
        }
    }

    /// Every unlisted `AXWindow` the app exposes joins the set, not only the
    /// requested one, and each CGWindowID appears once.
    #[test]
    fn the_union_keeps_every_unlisted_window_once() {
        let (windows, probed) = union_of(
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
        assert!(!probed, "a requested window already found is not probed");
    }

    /// The off-Space probe runs only for a requested window no source holds.
    #[test]
    fn the_union_probes_only_for_a_missing_requested_window() {
        let (windows, probed) = union_of(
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
        let (windows, probed) = union_of(
            vec![("AXWindow", Some(3))],
            vec![("AXWindow", Some(8))],
            None,
            None,
        );
        assert!(!probed, "no requested window, no probe");
        assert_eq!(windows, [("AXWindow", Some(3)), ("AXWindow", Some(8))]);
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
        // A native/WebKit app (Safari, TextEdit, Calculator) is skipped before
        // any AXManualAccessibility or AXEnhancedUserInterface IPC is issued.
        assert_eq!(
            run(kAXErrorAttributeUnsupported, false),
            (AccessibilityOptIn::NotNeeded, Vec::new())
        );
        assert_eq!(
            run(kAXErrorSuccess, false),
            (AccessibilityOptIn::NotNeeded, Vec::new())
        );
        // A Chromium-family app gets the modern opt-in first.
        assert_eq!(
            run(kAXErrorSuccess, true),
            (AccessibilityOptIn::ManualAccessibility, manual_only.clone())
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
            run(kAXErrorFailure, true),
            (AccessibilityOptIn::NotAccepted, manual_only)
        );
    }

    #[test]
    fn a_dock_window_is_found_once_and_again_only_when_its_element_is_gone() {
        let finds = std::cell::Cell::new(0);
        let mut held = None;
        let mut ask = |answer: fn(u32) -> Result<bool, AXError>| {
            let find = || {
                finds.set(finds.get() + 1);
                Some(finds.get())
            };
            ask_resolved(&mut held, find, |window| answer(*window))
        };
        for _ in 0..50 {
            assert_eq!(ask(|_| Ok(true)), Ok(true));
        }
        assert_eq!(
            ask(|_| Err(kAXErrorCannotComplete)),
            Err(kAXErrorCannotComplete)
        );
        assert_eq!(finds.get(), 1, "a slow answer keeps the element");

        let stale = |window| match window {
            1 => Err(kAXErrorInvalidUIElement),
            _ => Ok(false),
        };
        assert_eq!(ask(stale), Ok(false));
        assert_eq!(finds.get(), 2);
        assert_eq!(ask(stale), Ok(false));
        assert_eq!(finds.get(), 2);

        let none = ask_resolved(&mut None::<u32>, || None, |_| Ok(true));
        assert_eq!(none, Err(kAXErrorInvalidUIElement));
    }

    #[test]
    fn an_app_without_ax_windows_has_none_minimized_but_a_refused_read_is_unknown() {
        let sort =
            |windows| sort_by_minimized::<u32>(windows, |_| panic!("there is no window to read"));
        for (windows, complete) in [
            (Ok(Vec::new()), true),
            (Err(kAXErrorNoValue), true),
            (Err(kAXErrorAttributeUnsupported), true),
            (Err(kAXErrorAPIDisabled), false),
            (Err(kAXErrorCannotComplete), false),
        ] {
            assert_eq!(sort(windows), (Vec::new(), Vec::new(), complete));
        }
    }

    #[test]
    fn a_window_that_closes_or_fails_mid_scan_does_not_hide_a_minimized_one() {
        let mut reads = 0;
        let sorted = sort_by_minimized(Ok(vec![1, 2, 3, 4]), |window| {
            reads += 1;
            match window {
                1 => Err(kAXErrorInvalidUIElement),
                2 => Ok(None),
                3 => Ok(Some(false)),
                _ => Ok(Some(true)),
            }
        });
        assert_eq!(sorted, (vec![4], vec![2, 3], true));
        assert_eq!(reads, 4, "each window is read once");

        // Another failure leaves the scan incomplete, and still goes on.
        for error in [kAXErrorFailure, kAXErrorCannotComplete] {
            let sorted = sort_by_minimized(Ok(vec![1, 2]), |window| match window {
                1 => Err(error),
                _ => Ok(Some(true)),
            });
            assert_eq!(sorted, (vec![2], Vec::new(), false));
        }
    }

    #[test]
    fn a_scan_stops_at_an_app_that_stopped_answering_and_keeps_what_it_found() {
        let sorted = sort_by_minimized(Ok(vec![1, 2, 3]), |window| match window {
            1 => Ok(Some(true)),
            2 => {
                std::thread::sleep(std::time::Duration::from_millis(800));
                Err(kAXErrorCannotComplete)
            }
            _ => panic!("the app no longer answers"),
        });
        assert_eq!(sorted, (vec![1], Vec::new(), false));
    }

    #[test]
    fn remote_token_layout_is_pid_zero_coco_element_id() {
        let token = remote_token_bytes(0x0102_0304, 42);
        assert_eq!(&token[0..4], &0x0102_0304i32.to_ne_bytes());
        assert_eq!(&token[4..8], &[0, 0, 0, 0]);
        assert_eq!(&token[8..12], &0x636f_636fi32.to_ne_bytes());
        assert_eq!(&token[12..20], &42u64.to_ne_bytes());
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
        let not_off_space: Option<Fake> =
            find_unlisted_window(false, || None, || false, || panic!("probe must not run"));
        assert_eq!(not_off_space, None);
        let off_space =
            find_unlisted_window(false, || None, || true, || Some(("AXWindow", Some(7))));
        assert_eq!(off_space, Some(("AXWindow", Some(7))));
        let listed: Option<Fake> = find_unlisted_window(
            true,
            || panic!("a listed window needs no lookup"),
            || panic!("a listed window needs no Space view"),
            || panic!("a listed window needs no probe"),
        );
        assert_eq!(listed, None);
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

        assert_eq!(coerce_binary_value(&true_value.as_CFType()), Some(true));
        assert_eq!(coerce_binary_value(&false_value.as_CFType()), Some(false));
        assert_eq!(coerce_binary_value(&zero.as_CFType()), Some(false));
        assert_eq!(coerce_binary_value(&one.as_CFType()), Some(true));
        assert_eq!(coerce_binary_value(&fractional.as_CFType()), None);
        assert_eq!(coerce_binary_value(&other.as_CFType()), None);
        assert_eq!(coerce_binary_value(&string.as_CFType()), None);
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
                coerce_binary_value(&number.as_CFType()),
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

        let string_result = stringish_of(&string.as_CFType()).unwrap();
        assert_eq!(string_result.string_value.as_deref(), Some("Search"));
        assert_eq!(string_result.state_value, "Search");

        let integer_result = stringish_of(&integer.as_CFType()).unwrap();
        assert_eq!(integer_result.string_value, None);
        assert_eq!(integer_result.state_value, "8");

        let decimal_result = stringish_of(&decimal.as_CFType()).unwrap();
        assert_eq!(decimal_result.string_value, None);
        assert_eq!(decimal_result.state_value, "2.5");

        let true_result = stringish_of(&true_value.as_CFType()).unwrap();
        assert_eq!(true_result.string_value, None);
        assert_eq!(true_result.state_value, "1");

        let false_result = stringish_of(&false_value.as_CFType()).unwrap();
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

    #[test]
    fn copy_ax_windows_short_circuits_unlisted_probe_after_timeout() {
        use super::super::responsiveness::{AxIpcStop, AX_MESSAGING_TIMEOUT_SECONDS};
        use std::time::{Duration, Instant};

        let now = Instant::now();
        // Waiting out AXWindows with kAXErrorCannotComplete short-circuits as AppUnresponsive.
        assert_eq!(
            should_short_circuit_unlisted_probe(
                kAXErrorCannotComplete,
                Duration::from_millis(1_800),
                AX_MESSAGING_TIMEOUT_SECONDS,
                None,
                now,
            ),
            (true, Some(AxIpcStop::AppUnresponsive))
        );
        // Clamped tail / expired deadline short-circuits as Timeout.
        assert_eq!(
            should_short_circuit_unlisted_probe(
                kAXErrorCannotComplete,
                Duration::from_millis(100),
                0.1,
                Some(now),
                now,
            ),
            (true, Some(AxIpcStop::Timeout))
        );
        // kAXErrorAPIDisabled still short-circuits with no unresponsive stop.
        assert_eq!(
            should_short_circuit_unlisted_probe(
                kAXErrorAPIDisabled,
                Duration::from_millis(1),
                AX_MESSAGING_TIMEOUT_SECONDS,
                None,
                now,
            ),
            (true, None)
        );
        // Fast kAXErrorCannotComplete before deadline does not short-circuit.
        assert_eq!(
            should_short_circuit_unlisted_probe(
                kAXErrorCannotComplete,
                Duration::from_millis(2),
                AX_MESSAGING_TIMEOUT_SECONDS,
                Some(now + Duration::from_secs(1)),
                now,
            ),
            (false, None)
        );

        // collect_ax_windows_including skips find_unlisted when AXWindows timed out.
        let (windows, error, stop) = collect_ax_windows_including::<&str>(
            42,
            Err((kAXErrorCannotComplete, Some(AxIpcStop::AppUnresponsive))),
            |_| panic!("window_id_of must not run after short-circuit"),
            || panic!("find_unlisted_window must not run after timeout"),
        );
        assert!(windows.is_empty());
        assert_eq!(error, Some(kAXErrorCannotComplete));
        assert_eq!(stop, Some(AxIpcStop::AppUnresponsive));

        // It also skips find_unlisted and later windows when window_id_of times out.
        let mut queried = Vec::new();
        let (windows, _, stop) = collect_ax_windows_including(
            42,
            Ok((vec!["w1", "w2"], None)),
            |w| {
                queried.push(*w);
                Err(AxIpcStop::Timeout)
            },
            || panic!("find_unlisted_window must not run when window_id lookup timed out"),
        );
        assert_eq!(queried, vec!["w1"]);
        assert_eq!(windows, vec![("w1", None), ("w2", None)]);
        assert_eq!(stop, Some(AxIpcStop::Timeout));

        // When the first window matches, later windows stay unqueried (None) and
        // already-queried ids are preserved so scope_top_level does not re-query them.
        let mut queried = Vec::new();
        let (windows, _, stop) = collect_ax_windows_including(
            42,
            Ok((vec!["w1", "w2"], None)),
            |w| {
                queried.push(*w);
                Ok(Some(42))
            },
            || panic!("listed window must not run find_unlisted_window"),
        );
        assert_eq!(queried, vec!["w1"]);
        assert_eq!(windows, vec![("w1", Some(Some(42))), ("w2", None)]);
        assert_eq!(stop, None);
    }
}
