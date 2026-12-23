// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Batched attribute reads for the tree walker.
//!
//! Every attribute read is one Mach round trip to the target application,
//! which answers it on its main thread. Reading a node attribute by attribute
//! costs a dozen round trips per node; `AXUIElementCopyMultipleAttributeValues`
//! answers all of them in one. The conversions below mirror the single-read
//! helpers in [`super::bindings`] exactly, so a batched walk renders the
//! same tree as an attribute-by-attribute one. When the application refuses
//! the batched request, every read falls back to those helpers.

use super::bindings::*;
use core_foundation::{
    array::{CFArray, CFArrayGetCount, CFArrayGetValueAtIndex, CFArrayRef},
    base::{CFGetTypeID, CFRelease, CFRetain, CFTypeRef, TCFType},
    boolean::CFBoolean,
    number::CFNumber,
    string::CFString,
    url::CFURL,
};
use std::cell::Cell;
use std::time::Instant;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXUIElementCopyMultipleAttributeValues(
        element: AXUIElementRef,
        attributes: CFArrayRef,
        options: u32,
        values: *mut CFArrayRef,
    ) -> AXError;
    fn AXValueGetTypeID() -> core_foundation::base::CFTypeID;
}

/// The application did not answer within the messaging timeout. Asking again
/// attribute by attribute would only wait out the same timeout once per read.
const AX_ERROR_CANNOT_COMPLETE: AXError = -25204;

/// The attributes the walker reads for a node, in request order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NodeAttr {
    Role,
    Title,
    Description,
    Identifier,
    TitleUIElement,
    Position,
    Size,
    Value,
    PlaceholderValue,
    Subrole,
    Help,
    Enabled,
    Selected,
    ValueDescription,
    MinValue,
    MaxValue,
    Url,
    Children,
}

impl NodeAttr {
    const ALL: [NodeAttr; 18] = [
        NodeAttr::Role,
        NodeAttr::Title,
        NodeAttr::Description,
        NodeAttr::Identifier,
        NodeAttr::TitleUIElement,
        NodeAttr::Position,
        NodeAttr::Size,
        NodeAttr::Value,
        NodeAttr::PlaceholderValue,
        NodeAttr::Subrole,
        NodeAttr::Help,
        NodeAttr::Enabled,
        NodeAttr::Selected,
        NodeAttr::ValueDescription,
        NodeAttr::MinValue,
        NodeAttr::MaxValue,
        NodeAttr::Url,
        NodeAttr::Children,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            NodeAttr::Role => "AXRole",
            NodeAttr::Title => "AXTitle",
            NodeAttr::Value => "AXValue",
            NodeAttr::PlaceholderValue => "AXPlaceholderValue",
            NodeAttr::Subrole => "AXSubrole",
            NodeAttr::Description => "AXDescription",
            NodeAttr::Identifier => "AXIdentifier",
            NodeAttr::Help => "AXHelp",
            NodeAttr::Enabled => "AXEnabled",
            NodeAttr::Selected => "AXSelected",
            NodeAttr::Position => "AXPosition",
            NodeAttr::Size => "AXSize",
            NodeAttr::ValueDescription => "AXValueDescription",
            NodeAttr::MinValue => "AXMinValue",
            NodeAttr::MaxValue => "AXMaxValue",
            NodeAttr::Url => "AXURL",
            NodeAttr::TitleUIElement => "AXTitleUIElement",
            NodeAttr::Children => "AXChildren",
        }
    }

    fn index(self) -> isize {
        self as isize
    }
}

thread_local! {
    static ATTRIBUTE_NAMES: CFArray<CFString> = CFArray::from_CFTypes(
        &NodeAttr::ALL.map(|attr| CFString::new(attr.name())),
    );
    // These requests are prefixes, so each reply uses the same typed slots.
    static ATTRIBUTE_NAMES_WITHOUT_CHILDREN: CFArray<CFString> = names_through(NodeAttr::Url);
    static CLICK_ATTRIBUTES: CFArray<CFString> = names_through(NodeAttr::Size);
}

fn names_through(last: NodeAttr) -> CFArray<CFString> {
    CFArray::from_CFTypes(
        &NodeAttr::ALL[..=last.index() as usize]
            .iter()
            .map(|attr| CFString::new(attr.name()))
            .collect::<Vec<_>>(),
    )
}

/// Whether a node's batched read asks for its `AXChildren` too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChildrenRead {
    /// Ask for the children in the same round trip.
    Batched,
    /// Leave them out: the node may be a closed menu, whose children AppKit
    /// builds by running the app's menu delegate (see
    /// [`super::tree`]). [`NodeAttributes::children_of`] reads them later, only
    /// when the walk decides to descend.
    Deferred,
}

/// One node's attributes: a single batched reply, or the element itself when
/// the application refused the batch and each read goes to it separately.
pub(crate) enum NodeAttributes {
    Batch(CFArrayRef),
    Single {
        element: AXUIElementRef,
        circuit_broken: Cell<bool>,
    },
    Unanswered(AXError),
}

/// Copy one attribute value while preserving the AX error code. Returns
/// `Ok(value)` (possibly null when no value exists) on success or benign
/// errors, `Err(error)` on failures that indicate the application stopped
/// answering (`kAXErrorCannotComplete`, `kAXErrorFailure`, etc.).
unsafe fn copy_attribute_value_checked(
    element: AXUIElementRef,
    attr_name: &str,
) -> Result<CFTypeRef, AXError> {
    let attr = CFString::new(attr_name);
    let mut value: CFTypeRef = std::ptr::null();
    let error = AXUIElementCopyAttributeValue(element, attr.as_concrete_TypeRef(), &mut value);
    if error == kAXErrorSuccess {
        Ok(value)
    } else if is_failed_read(error) {
        Err(error)
    } else {
        Ok(std::ptr::null())
    }
}

impl Drop for NodeAttributes {
    fn drop(&mut self) {
        if let NodeAttributes::Batch(values) = self {
            unsafe { CFRelease(*values as CFTypeRef) };
        }
    }
}

impl NodeAttributes {
    /// Read every [`NodeAttr`] of `element` in one round trip.
    ///
    /// # Safety
    ///
    /// `element` must be a valid, live `AXUIElementRef` for as long as the
    /// returned value is used.
    pub(crate) unsafe fn read(element: AXUIElementRef, children: ChildrenRead) -> Self {
        let reply = match children {
            ChildrenRead::Batched => ATTRIBUTE_NAMES.with(|names| copy_multiple(element, names)),
            ChildrenRead::Deferred => {
                ATTRIBUTE_NAMES_WITHOUT_CHILDREN.with(|names| copy_multiple(element, names))
            }
        };
        Self::from_reply(element, reply)
    }

    /// Live identity and geometry only. Never reads children (which can
    /// open a menu), values, or unrelated control state during admission.
    pub(crate) unsafe fn for_click(element: AXUIElementRef) -> Self {
        Self::from_reply(
            element,
            CLICK_ATTRIBUTES.with(|names| copy_multiple(element, names)),
        )
    }

    fn from_reply(element: AXUIElementRef, reply: Reply) -> Self {
        match reply {
            Reply::Values(values) => NodeAttributes::Batch(values),
            Reply::Refused => NodeAttributes::Single {
                element,
                circuit_broken: Cell::new(false),
            },
            Reply::Unanswered(error) => NodeAttributes::Unanswered(error),
        }
    }

    /// Read one attribute through the per-attribute fallback, stopping on the
    /// first timed-out read so a blocked app does not stack 2s per attribute.
    ///
    /// The closure returns `Result<Option<T>, AXError>`: `Ok` for a
    /// successful read (with or without a value) and `Err` when the
    /// accessibility call itself failed (`kAXErrorCannotComplete`, etc.).
    /// The circuit breaker trips only when the error satisfies
    /// [`super::responsiveness::waited_out_timeout`], meaning the application
    /// waited out most of the messaging timeout with `kAXErrorCannotComplete`.
    unsafe fn single_read<T>(
        element: AXUIElementRef,
        circuit_broken: &Cell<bool>,
        read: impl FnOnce(AXUIElementRef) -> Result<Option<T>, AXError>,
    ) -> Option<T> {
        if circuit_broken.get() {
            return None;
        }
        let started = Instant::now();
        match read(element) {
            Ok(value) => value,
            Err(error) => {
                if super::responsiveness::waited_out_timeout(error, started.elapsed()) {
                    circuit_broken.set(true);
                }
                None
            }
        }
    }

    /// The batched value of `attr`, borrowed from the reply. Unsupported
    /// attributes come back as an AXError value or kCFNull; the typed readers
    /// below reject both.
    unsafe fn raw(&self, attr: NodeAttr) -> Option<CFTypeRef> {
        match self {
            NodeAttributes::Batch(values) => {
                let values = *values;
                if attr.index() >= CFArrayGetCount(values) {
                    return None;
                }
                let value = CFArrayGetValueAtIndex(values, attr.index()) as CFTypeRef;
                (!value.is_null()).then_some(value)
            }
            _ => None,
        }
    }

    /// [`copy_string_attr`].
    pub(crate) unsafe fn string(&self, attr: NodeAttr) -> Option<String> {
        match self {
            NodeAttributes::Single {
                element,
                circuit_broken,
            } => Self::single_read(*element, circuit_broken, |el| {
                let value = copy_attribute_value_checked(el, attr.name())?;
                if value.is_null() {
                    return Ok(None);
                }
                if CFGetTypeID(value) != CFString::type_id() {
                    CFRelease(value);
                    return Ok(None);
                }
                Ok(Some(
                    CFString::wrap_under_create_rule(value as _).to_string(),
                ))
            }),
            NodeAttributes::Unanswered(_) => None,
            NodeAttributes::Batch(_) => string_value(self.raw(attr)?),
        }
    }

    /// [`copy_stringish_attr`].
    pub(crate) unsafe fn stringish(&self, attr: NodeAttr) -> Option<StringishAttrValue> {
        match self {
            NodeAttributes::Single {
                element,
                circuit_broken,
            } => Self::single_read(*element, circuit_broken, |el| {
                let value = copy_attribute_value_checked(el, attr.name())?;
                if value.is_null() {
                    return Ok(None);
                }
                let result = coerce_stringish_value(value);
                CFRelease(value);
                Ok(result)
            }),
            NodeAttributes::Unanswered(_) => None,
            NodeAttributes::Batch(_) => coerce_stringish_value(self.raw(attr)?),
        }
    }

    /// [`copy_bool_attr`]: a CFBoolean, or a CFNumber read as non-zero.
    pub(crate) unsafe fn bool(&self, attr: NodeAttr) -> Option<bool> {
        match self {
            NodeAttributes::Single {
                element,
                circuit_broken,
            } => Self::single_read(*element, circuit_broken, |el| {
                let value = copy_attribute_value_checked(el, attr.name())?;
                if value.is_null() {
                    return Ok(None);
                }
                let type_id = CFGetTypeID(value);
                if type_id == CFBoolean::type_id() {
                    let b: bool = CFBoolean::wrap_under_create_rule(value as _).into();
                    return Ok(Some(b));
                }
                if type_id == CFNumber::type_id() {
                    return Ok(CFNumber::wrap_under_create_rule(value as _)
                        .to_f64()
                        .map(|f| f != 0.0));
                }
                CFRelease(value);
                Ok(None)
            }),
            NodeAttributes::Unanswered(_) => None,
            NodeAttributes::Batch(_) => {
                let value = self.raw(attr)?;
                let type_id = CFGetTypeID(value);
                if type_id == CFBoolean::type_id() {
                    return Some(CFBoolean::wrap_under_get_rule(value as _).into());
                }
                if type_id == CFNumber::type_id() {
                    return CFNumber::wrap_under_get_rule(value as _)
                        .to_f64()
                        .map(|f| f != 0.0);
                }
                None
            }
        }
    }

    /// [`copy_number_attr`].
    pub(crate) unsafe fn number(&self, attr: NodeAttr) -> Option<f64> {
        match self {
            NodeAttributes::Single {
                element,
                circuit_broken,
            } => Self::single_read(*element, circuit_broken, |el| {
                let value = copy_attribute_value_checked(el, attr.name())?;
                if value.is_null() {
                    return Ok(None);
                }
                if CFGetTypeID(value) != CFNumber::type_id() {
                    CFRelease(value);
                    return Ok(None);
                }
                Ok(CFNumber::wrap_under_create_rule(value as _)
                    .to_f64()
                    .filter(|n| n.is_finite()))
            }),
            NodeAttributes::Unanswered(_) => None,
            NodeAttributes::Batch(_) => {
                let value = self.raw(attr)?;
                if CFGetTypeID(value) != CFNumber::type_id() {
                    return None;
                }
                CFNumber::wrap_under_get_rule(value as _)
                    .to_f64()
                    .filter(|n| n.is_finite())
            }
        }
    }

    /// [`copy_url_attr`]: the absolute string of a CFURL.
    pub(crate) unsafe fn url(&self, attr: NodeAttr) -> Option<String> {
        match self {
            NodeAttributes::Single {
                element,
                circuit_broken,
            } => Self::single_read(*element, circuit_broken, |el| {
                let value = copy_attribute_value_checked(el, "AXURL")?;
                if value.is_null() {
                    return Ok(None);
                }
                if CFGetTypeID(value) != CFURL::type_id() {
                    CFRelease(value);
                    return Ok(None);
                }
                let url = CFURL::wrap_under_create_rule(value as _);
                Ok(Some(url.absolute().get_string().to_string()))
            }),
            NodeAttributes::Unanswered(_) => None,
            NodeAttributes::Batch(_) => url_value(self.raw(attr)?),
        }
    }

    /// A retained label, like `copy_element_attr`. Only unnamed controls
    /// need its text. A refused batch still uses the single-read breaker.
    pub(crate) unsafe fn title_element(&self) -> Option<AXUIElementRef> {
        match self {
            Self::Batch(_) => {
                let label = self.raw(NodeAttr::TitleUIElement)?;
                (CFGetTypeID(label) == AXUIElementGetTypeID())
                    .then(|| CFRetain(label) as AXUIElementRef)
            }
            Self::Single {
                element,
                circuit_broken,
            } => Self::single_read(*element, circuit_broken, |el| {
                let label = copy_attribute_value_checked(el, "AXTitleUIElement")?;
                if label.is_null() {
                    return Ok(None);
                }
                if CFGetTypeID(label) != AXUIElementGetTypeID() {
                    CFRelease(label);
                    return Ok(None);
                }
                Ok(Some(label as AXUIElementRef))
            }),
            Self::Unanswered(_) => None,
        }
    }

    /// [`element_screen_rect`]: `[x, y, width, height]`, or `None` when either
    /// value is missing, non-finite, or the element is smaller than one point.
    pub(crate) unsafe fn screen_rect(&self) -> Option<[f64; 4]> {
        match self {
            NodeAttributes::Single {
                element,
                circuit_broken,
            } => Self::single_read(*element, circuit_broken, |el| {
                let pos = copy_attribute_value_checked(el, "AXPosition")?;
                if pos.is_null() {
                    return Ok(None);
                }
                let mut point = [0.0_f64; 2];
                let pos_ok = AXValueGetValue(
                    pos as AXValueRef,
                    kAXValueCGPointType,
                    point.as_mut_ptr().cast(),
                );
                CFRelease(pos);
                if !pos_ok {
                    return Ok(None);
                }
                let sz = copy_attribute_value_checked(el, "AXSize")?;
                if sz.is_null() {
                    return Ok(None);
                }
                let mut size = [0.0_f64; 2];
                let size_ok = AXValueGetValue(
                    sz as AXValueRef,
                    kAXValueCGSizeType,
                    size.as_mut_ptr().cast(),
                );
                CFRelease(sz);
                if !size_ok {
                    return Ok(None);
                }
                Ok(finite_screen_rect(point[0], point[1], size[0], size[1]))
            }),
            NodeAttributes::Unanswered(_) => None,
            NodeAttributes::Batch(_) => {
                let mut point = [0.0_f64; 2];
                let mut size = [0.0_f64; 2];
                if !self.ax_value(NodeAttr::Position, kAXValueCGPointType, &mut point)
                    || !self.ax_value(NodeAttr::Size, kAXValueCGSizeType, &mut size)
                {
                    return None;
                }
                finite_screen_rect(point[0], point[1], size[0], size[1])
            }
        }
    }

    unsafe fn ax_value(&self, attr: NodeAttr, kind: AXValueType, out: &mut [f64; 2]) -> bool {
        let Some(value) = self.raw(attr) else {
            return false;
        };
        CFGetTypeID(value) == AXValueGetTypeID()
            && AXValueGetValue(value as AXValueRef, kind, out.as_mut_ptr().cast())
    }

    /// Whether the batched read of `attr` came back as an error other than
    /// "no such attribute" or "no value": the application failed to answer it.
    pub(crate) unsafe fn read_failed(&self, attr: NodeAttr) -> bool {
        const AX_VALUE_AX_ERROR_TYPE: AXValueType = 5;
        let Some(value) = self.raw(attr) else {
            return false;
        };
        if CFGetTypeID(value) != AXValueGetTypeID()
            || AXValueGetType(value as AXValueRef) != AX_VALUE_AX_ERROR_TYPE
        {
            return false;
        }
        let mut error: AXError = kAXErrorSuccess;
        AXValueGetValue(
            value as AXValueRef,
            AX_VALUE_AX_ERROR_TYPE,
            (&mut error as *mut AXError).cast(),
        );
        is_failed_read(error)
    }

    /// The AXError when the application did not answer, preserving the actual
    /// error code from the batched read. `None` when the application answered
    /// (the read succeeded or was refused).
    pub(crate) fn unanswered_error(&self) -> Option<AXError> {
        match self {
            NodeAttributes::Unanswered(error) => Some(*error),
            _ => None,
        }
    }

    /// Whether a [`NodeAttributes::Single`] fallback has tripped its circuit
    /// breaker (a single-attribute read waited out the messaging timeout).
    /// Always false for `Batch` and `Unanswered` (those are handled by their
    /// own paths).
    pub(crate) fn timed_out(&self) -> bool {
        match self {
            NodeAttributes::Single { circuit_broken, .. } => circuit_broken.get(),
            _ => false,
        }
    }

    /// [`Self::children`], reading them from `element` now when the batch
    /// deferred them ([`ChildrenRead::Deferred`]). Returns `(children, timed_out)`:
    /// `timed_out` is true when the deferred read waited out most of the
    /// messaging timeout with `kAXErrorCannotComplete`, indicating the
    /// application's main thread is blocked (not a VM/CPU pause that returned
    /// `kAXErrorSuccess` with 0 children).
    ///
    /// # Safety
    ///
    /// `element` must be the element this reply was read from.
    pub(crate) unsafe fn children_of(
        &self,
        element: AXUIElementRef,
    ) -> (Vec<AXUIElementRef>, bool) {
        match self {
            NodeAttributes::Batch(values)
                if NodeAttr::Children.index() >= CFArrayGetCount(*values) =>
            {
                let started = Instant::now();
                match copy_children_checked(element) {
                    Ok(children) => (children, false),
                    Err(error) => {
                        let timed_out =
                            super::responsiveness::waited_out_timeout(error, started.elapsed());
                        (Vec::new(), timed_out)
                    }
                }
            }
            NodeAttributes::Single { circuit_broken, .. } => {
                let children = self.children();
                (children, circuit_broken.get())
            }
            _ => (self.children(), false),
        }
    }

    /// [`copy_children`]: every child element, retained; release each.
    pub(crate) unsafe fn children(&self) -> Vec<AXUIElementRef> {
        match self {
            NodeAttributes::Single {
                element,
                circuit_broken,
            } => {
                if circuit_broken.get() {
                    return Vec::new();
                }
                let started = Instant::now();
                match copy_children_checked(*element) {
                    Ok(children) => children,
                    Err(error) => {
                        if super::responsiveness::waited_out_timeout(error, started.elapsed()) {
                            circuit_broken.set(true);
                        }
                        Vec::new()
                    }
                }
            }
            NodeAttributes::Unanswered(_) => Vec::new(),
            NodeAttributes::Batch(_) => {
                let Some(value) = self.raw(NodeAttr::Children) else {
                    return Vec::new();
                };
                if CFGetTypeID(value) != CFArray::<CFTypeRef>::type_id() {
                    return Vec::new();
                }
                let array = value as CFArrayRef;
                let ax_type_id = AXUIElementGetTypeID();
                (0..CFArrayGetCount(array))
                    .filter_map(|index| {
                        let item = CFArrayGetValueAtIndex(array, index) as CFTypeRef;
                        (!item.is_null() && CFGetTypeID(item) == ax_type_id).then(|| {
                            CFRetain(item);
                            item as AXUIElementRef
                        })
                    })
                    .collect()
            }
        }
    }
}

/// The reply to one `AXUIElementCopyMultipleAttributeValues` request.
enum Reply {
    /// One value per requested name, owned by the caller.
    Values(CFArrayRef),
    /// The application refused the batch; single reads may still answer.
    Refused,
    /// The application did not answer in time; the actual `AXError` is
    /// preserved so callers can inspect the precise failure.
    Unanswered(AXError),
}

unsafe fn copy_multiple(element: AXUIElementRef, names: &CFArray<CFString>) -> Reply {
    let mut values: CFArrayRef = std::ptr::null();
    let error = AXUIElementCopyMultipleAttributeValues(
        element,
        names.as_concrete_TypeRef(),
        0,
        &mut values,
    );
    if error == kAXErrorSuccess && !values.is_null() {
        if CFArrayGetCount(values) == names.len() {
            return Reply::Values(values);
        }
        CFRelease(values as CFTypeRef);
    }
    if error == AX_ERROR_CANNOT_COMPLETE {
        Reply::Unanswered(error)
    } else {
        Reply::Refused
    }
}

/// [`copy_string_attr`] of one batched slot: a CFString, empty included;
/// anything else (an AXError value, kCFNull, a number) is `None`.
unsafe fn string_value(value: CFTypeRef) -> Option<String> {
    (CFGetTypeID(value) == CFString::type_id())
        .then(|| CFString::wrap_under_get_rule(value as _).to_string())
}

/// [`copy_url_attr`] of one batched slot: a CFURL as its absolute string;
/// anything else (an AXError value, kCFNull, a CFString) is `None`.
unsafe fn url_value(value: CFTypeRef) -> Option<String> {
    (CFGetTypeID(value) == CFURL::type_id()).then(|| {
        CFURL::wrap_under_get_rule(value as _)
            .absolute()
            .get_string()
            .to_string()
    })
}

unsafe fn string_values<const N: usize>(values: CFArrayRef) -> [Option<String>; N] {
    std::array::from_fn(|index| {
        let value = CFArrayGetValueAtIndex(values, index as isize) as CFTypeRef;
        if value.is_null() {
            None
        } else {
            string_value(value)
        }
    })
}

/// [`copy_string_attr`] of each of `names`, in one round trip instead of one
/// per name. An application that refuses the batch is read name by name; one
/// that does not answer in time reads as every attribute missing, as each
/// single read would after waiting out the same timeout.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub(crate) unsafe fn copy_string_attrs<const N: usize>(
    element: AXUIElementRef,
    names: [&str; N],
) -> [Option<String>; N] {
    let cf_names = CFArray::from_CFTypes(&names.map(CFString::new));
    match copy_multiple(element, &cf_names) {
        Reply::Values(values) => {
            let strings = string_values(values);
            CFRelease(values as CFTypeRef);
            strings
        }
        Reply::Refused => names.map(|name| copy_string_attr(element, name)),
        Reply::Unanswered(_) => std::array::from_fn(|_| None),
    }
}

/// Whether an AXError in a batched reply means the read failed, as opposed to
/// the element having no such attribute or no value for it.
fn is_failed_read(error: AXError) -> bool {
    error != kAXErrorNoValue && error != kAXErrorAttributeUnsupported
}

#[cfg(test)]
mod tests {
    use super::NodeAttr;

    #[test]
    fn only_an_unanswered_attribute_is_a_failed_read() {
        use super::super::bindings::*;
        assert!(!super::is_failed_read(kAXErrorNoValue));
        assert!(!super::is_failed_read(kAXErrorAttributeUnsupported));
        for error in [
            kAXErrorFailure,
            kAXErrorCannotComplete,
            kAXErrorInvalidUIElement,
            kAXErrorIllegalArgument,
        ] {
            assert!(super::is_failed_read(error), "{error}");
        }
    }

    #[test]
    fn string_slots_read_like_single_string_reads() {
        use super::super::bindings::*;
        use core_foundation::{
            array::CFArray,
            base::{CFRelease, CFTypeRef, TCFType},
            number::CFNumber,
            string::CFString,
        };
        let label = CFString::new("Submit");
        let empty = CFString::new("");
        let number = CFNumber::from(8);
        let error = kAXErrorAttributeUnsupported;
        let unsupported = unsafe { AXValueCreate(5, (&error as *const AXError).cast()) };
        assert!(!unsupported.is_null());
        let reply = CFArray::from_copyable(&[
            label.as_CFTypeRef(),
            empty.as_CFTypeRef(),
            unsupported as CFTypeRef,
            number.as_CFTypeRef(),
        ]);
        let strings: [Option<String>; 4] =
            unsafe { super::string_values(reply.as_concrete_TypeRef()) };
        unsafe { CFRelease(unsupported as CFTypeRef) };
        // A present-but-empty label stays distinct from a missing one, and a
        // non-string value is missing, exactly as `copy_string_attr` reads them.
        assert_eq!(
            strings,
            [Some("Submit".into()), Some(String::new()), None, None]
        );
    }

    #[test]
    fn url_slots_read_like_single_url_reads() {
        use core_foundation::{
            base::{kCFAllocatorDefault, TCFType},
            string::CFString,
            url::{CFURLCreateWithString, CFURL},
        };
        let base = CFURL::from_path("/docs/", true).expect("file URL");
        let link: CFURL = unsafe {
            TCFType::wrap_under_create_rule(CFURLCreateWithString(
                kCFAllocatorDefault,
                CFString::new("guide?page=2").as_concrete_TypeRef(),
                base.as_concrete_TypeRef(),
            ))
        };
        let text = CFString::new("https://example.com/");
        // A relative CFURL resolves against its base, as `copy_url_attr` does,
        // and a string slot is not a URL.
        assert_eq!(
            unsafe { super::url_value(link.as_CFTypeRef()) }.as_deref(),
            Some("file:///docs/guide?page=2")
        );
        assert_eq!(unsafe { super::url_value(text.as_CFTypeRef()) }, None);
    }

    #[test]
    fn click_batch_excludes_children_and_retains_only_a_real_title_element() {
        use super::super::bindings::{AXUIElementCreateApplication, AXUIElementGetTypeID};
        use core_foundation::{
            array::CFArray,
            base::{CFGetTypeID, CFRelease, CFType, CFTypeRef, TCFType},
            string::CFString,
        };
        let count = super::CLICK_ATTRIBUTES.with(|names| names.len() as usize);
        assert_eq!(count, NodeAttr::Size.index() as usize + 1);
        let batch = |slots: &[CFType]| {
            let array = CFArray::from_CFTypes(slots);
            let raw = array.as_concrete_TypeRef();
            std::mem::forget(array);
            super::NodeAttributes::Batch(raw)
        };
        let mut slots = vec![CFString::new("").as_CFType(); count];
        let missing = batch(&slots);
        assert!(unsafe { missing.title_element() }.is_none());
        assert!(unsafe { missing.raw(NodeAttr::Children) }.is_none());

        // A local proxy needs no Accessibility privileges or live target.
        let label = unsafe { AXUIElementCreateApplication(std::process::id() as i32) };
        assert!(!label.is_null());
        slots[NodeAttr::TitleUIElement.index() as usize] =
            unsafe { CFType::wrap_under_create_rule(label as CFTypeRef) };
        let retained = unsafe { batch(&slots).title_element().unwrap() };
        drop(slots);
        unsafe {
            assert_eq!(CFGetTypeID(retained as CFTypeRef), AXUIElementGetTypeID());
            CFRelease(retained as CFTypeRef);
        }
    }

    #[test]
    fn every_attribute_has_a_distinct_slot_and_name() {
        let mut names: Vec<&str> = NodeAttr::ALL.iter().map(|attr| attr.name()).collect();
        for (slot, attr) in NodeAttr::ALL.iter().enumerate() {
            assert_eq!(attr.index(), slot as isize);
        }
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), NodeAttr::ALL.len());
    }

    #[test]
    fn children_is_the_last_attribute_in_all() {
        assert_eq!(
            NodeAttr::ALL.last(),
            Some(&NodeAttr::Children),
            "NodeAttr::Children must be last so deferred-children reads \
             keep every other attribute's slot index stable"
        );
    }

    #[test]
    fn batched_screen_rect_and_number_reject_non_finite_values() {
        use super::super::bindings::{kAXValueCGPointType, kAXValueCGSizeType, AXValueCreate};
        use core_foundation::{
            array::CFArray,
            base::{CFType, CFTypeRef, TCFType},
            number::CFNumber,
            string::CFString,
        };

        let make_batch = |point: [f64; 2], size: [f64; 2], min_val: f64, max_val: f64| {
            let placeholder = CFString::new("").as_CFType();
            let pos = unsafe { AXValueCreate(kAXValueCGPointType, point.as_ptr().cast()) };
            let sz = unsafe { AXValueCreate(kAXValueCGSizeType, size.as_ptr().cast()) };
            assert!(!pos.is_null() && !sz.is_null());
            let pos = unsafe { CFType::wrap_under_create_rule(pos as CFTypeRef) };
            let sz = unsafe { CFType::wrap_under_create_rule(sz as CFTypeRef) };

            let mut slots = vec![placeholder; NodeAttr::ALL.len()];
            slots[NodeAttr::Position.index() as usize] = pos;
            slots[NodeAttr::Size.index() as usize] = sz;
            slots[NodeAttr::MinValue.index() as usize] = CFNumber::from(min_val).as_CFType();
            slots[NodeAttr::MaxValue.index() as usize] = CFNumber::from(max_val).as_CFType();

            let array = CFArray::from_CFTypes(&slots);
            let raw = array.as_concrete_TypeRef();
            std::mem::forget(array);
            super::NodeAttributes::Batch(raw)
        };

        for (point, size) in [
            ([f64::NAN, 10.0], [80.0, 24.0]),
            ([10.0, f64::INFINITY], [80.0, 24.0]),
            ([f64::NEG_INFINITY, 10.0], [80.0, 24.0]),
            ([10.0, 20.0], [f64::NAN, 24.0]),
            ([10.0, 20.0], [f64::INFINITY, 24.0]),
            ([10.0, 20.0], [80.0, f64::NEG_INFINITY]),
            ([10.0, 20.0], [0.5, 24.0]),
        ] {
            let batch = make_batch(point, size, f64::NAN, f64::INFINITY);
            assert_eq!(
                unsafe { batch.screen_rect() },
                None,
                "batched screen_rect must reject point={point:?} size={size:?}"
            );
            assert_eq!(unsafe { batch.number(NodeAttr::MinValue) }, None);
            assert_eq!(unsafe { batch.number(NodeAttr::MaxValue) }, None);
        }

        // Valid negative multi-monitor origin and finite range bounds survive intact.
        let valid = make_batch([-1440.0, -200.0], [120.0, 32.0], 0.0, 100.0);
        assert_eq!(
            unsafe { valid.screen_rect() },
            Some([-1440.0, -200.0, 120.0, 32.0])
        );
        assert_eq!(unsafe { valid.number(NodeAttr::MinValue) }, Some(0.0));
        assert_eq!(unsafe { valid.number(NodeAttr::MaxValue) }, Some(100.0));
    }
}
