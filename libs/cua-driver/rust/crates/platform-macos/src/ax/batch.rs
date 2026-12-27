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
use super::responsiveness::{
    apply_messaging_timeout, classify_ipc_error, AxIpcStop, RawTimeoutReset,
    AX_MESSAGING_TIMEOUT_SECONDS,
};
use core_foundation::{
    array::{CFArray, CFArrayRef},
    base::{CFType, TCFType},
    string::CFString,
};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXUIElementCopyMultipleAttributeValues(
        element: AXUIElementRef,
        attributes: CFArrayRef,
        options: u32,
        values: *mut CFArrayRef,
    ) -> AXError;
}

/// The application did not answer within the messaging timeout. Asking again
/// attribute by attribute would only wait out the same timeout once per read.
const AX_ERROR_CANNOT_COMPLETE: AXError = -25204;

/// `kAXValueAXErrorType` tag used by macOS for per-slot error placeholders in
/// `AXUIElementCopyMultipleAttributeValues` replies.
const AX_VALUE_AX_ERROR_TYPE: AXValueType = 5;

unsafe fn slot_error(value: &CFType) -> Option<AXError> {
    ax_value_of(value, AX_VALUE_AX_ERROR_TYPE)
}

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
    static WINDOW_MINIMIZED_AND_FRAME_ATTRIBUTES: CFArray<CFString> = CFArray::from_CFTypes(&[
        CFString::from_static_string("AXMinimized"),
        CFString::from_static_string("AXPosition"),
        CFString::from_static_string("AXSize"),
    ]);
    static ROLE_AND_WINDOW_ATTRIBUTES: CFArray<CFString> = CFArray::from_CFTypes(&[
        CFString::from_static_string("AXRole"),
        CFString::from_static_string("AXWindow"),
    ]);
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
    Batch(CFArray),
    Single {
        element: AXUIElementRef,
        deadline: Option<Instant>,
        stop: Cell<Option<AxIpcStop>>,
    },
    Unanswered(AXError),
}

impl NodeAttributes {
    /// Read every [`NodeAttr`] of `element` in one round trip.
    ///
    /// # Safety
    ///
    /// `element` must be a valid, live `AXUIElementRef` for as long as the
    /// returned value is used.
    pub(crate) unsafe fn read(element: AXUIElementRef, children: ChildrenRead) -> Self {
        Self::read_within(element, children, None)
    }

    /// [`Self::read`] with any [`Self::Single`] fallback reads clamped to `deadline`.
    ///
    /// # Safety
    ///
    /// `element` must be a valid, live `AXUIElementRef` for as long as the
    /// returned value is used.
    pub(crate) unsafe fn read_within(
        element: AXUIElementRef,
        children: ChildrenRead,
        deadline: Option<Instant>,
    ) -> Self {
        let reply = match children {
            ChildrenRead::Batched => ATTRIBUTE_NAMES.with(|names| copy_multiple(element, names)),
            ChildrenRead::Deferred => {
                ATTRIBUTE_NAMES_WITHOUT_CHILDREN.with(|names| copy_multiple(element, names))
            }
        };
        Self::from_reply(element, reply, deadline)
    }

    /// Live identity and geometry only. Never reads children (which can
    /// open a menu), values, or unrelated control state during admission.
    pub(crate) unsafe fn for_click(element: AXUIElementRef) -> Self {
        Self::from_reply(
            element,
            CLICK_ATTRIBUTES.with(|names| copy_multiple(element, names)),
            None,
        )
    }

    fn from_reply(element: AXUIElementRef, reply: Reply, deadline: Option<Instant>) -> Self {
        match reply {
            Reply::Values(values) => NodeAttributes::Batch(values),
            Reply::Refused => NodeAttributes::Single {
                element,
                deadline,
                stop: Cell::new(None),
            },
            Reply::Unanswered(error) => NodeAttributes::Unanswered(error),
        }
    }

    /// The value of `attr`: its slot of the batched reply, or a read of its own
    /// when the application refused the batch. Unsupported attributes come
    /// back as an AXError value or kCFNull; the typed readers below reject
    /// both. A single read that waits out the messaging timeout (see
    /// [`super::responsiveness::waited_out_timeout`]) is the last one, so a
    /// blocked app does not stack 2s per attribute.
    unsafe fn value(&self, attr: NodeAttr) -> Option<CFType> {
        match self {
            Self::Batch(values) => {
                let value = *values.get(attr.index())?;
                (!value.is_null()).then(|| CFType::wrap_under_get_rule(value))
            }
            Self::Single {
                element,
                deadline,
                stop,
            } => {
                if stop.get().is_some() {
                    return None;
                }
                let Some(applied) =
                    apply_messaging_timeout(*element, *deadline, AX_MESSAGING_TIMEOUT_SECONDS)
                else {
                    stop.set(Some(AxIpcStop::Timeout));
                    return None;
                };
                let _reset = deadline.map(|_| RawTimeoutReset::new(*element));
                let started = Instant::now();
                read_attr(*element, attr.name()).unwrap_or_else(|error| {
                    if let Some(ipc_stop) = classify_ipc_error(
                        error,
                        started.elapsed(),
                        applied,
                        *deadline,
                        Instant::now(),
                    ) {
                        stop.set(Some(ipc_stop));
                    }
                    None
                })
            }
            Self::Unanswered(_) => None,
        }
    }

    /// [`copy_string_attr`].
    pub(crate) unsafe fn string(&self, attr: NodeAttr) -> Option<String> {
        string_of(&self.value(attr)?)
    }

    /// [`copy_stringish_attr`].
    pub(crate) unsafe fn stringish(&self, attr: NodeAttr) -> Option<StringishAttrValue> {
        stringish_of(&self.value(attr)?)
    }

    /// [`copy_bool_attr`].
    pub(crate) unsafe fn bool(&self, attr: NodeAttr) -> Option<bool> {
        bool_of(&self.value(attr)?)
    }

    /// [`copy_number_attr`].
    pub(crate) unsafe fn number(&self, attr: NodeAttr) -> Option<f64> {
        number_of(&self.value(attr)?)
    }

    /// [`copy_url_attr`].
    pub(crate) unsafe fn url(&self, attr: NodeAttr) -> Option<String> {
        url_of(&self.value(attr)?)
    }

    /// The label naming the element. Only unnamed controls need its text.
    pub(crate) unsafe fn title_element(&self) -> Option<Ax> {
        element_of(&self.value(NodeAttr::TitleUIElement)?)
    }

    /// [`element_screen_rect`]: `[x, y, width, height]`, or `None` when either
    /// value is missing, non-finite, or the element is smaller than one point.
    pub(crate) unsafe fn screen_rect(&self) -> Option<[f64; 4]> {
        let position = self.value(NodeAttr::Position)?;
        let [x, y, w, h] = frame_of(&position, || self.value(NodeAttr::Size))?;
        finite_screen_rect(x, y, w, h)
    }

    /// Whether the batched read of `attr` came back as an error other than
    /// "no such attribute" or "no value": the application failed to answer it.
    pub(crate) unsafe fn read_failed(&self, attr: NodeAttr) -> bool {
        matches!(self, Self::Batch(_))
            && self
                .value(attr)
                .and_then(|value| slot_error(&value))
                .is_some_and(is_failed_read)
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
    /// The stop reason if a [`NodeAttributes::Single`] fallback tripped on a
    /// deadline or waited-out timeout.
    pub(crate) fn ipc_stop(&self) -> Option<AxIpcStop> {
        match self {
            NodeAttributes::Single { stop, .. } => stop.get(),
            _ => None,
        }
    }

    pub(crate) fn timed_out(&self) -> bool {
        self.ipc_stop().is_some()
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
    pub(crate) unsafe fn children_of(&self, element: AXUIElementRef) -> (Vec<Ax>, bool) {
        let (children, stop) = self.children_of_within(element, None);
        (children, stop.is_some())
    }

    /// [`Self::children_of`], clamping any deferred read to `deadline` and
    /// returning the scaled [`AxIpcStop`] when the deadline expires or the IPC
    /// waits out its timeout.
    ///
    /// # Safety
    ///
    /// `element` must be the element this reply was read from.
    pub(crate) unsafe fn children_of_within(
        &self,
        element: AXUIElementRef,
        deadline: Option<Instant>,
    ) -> (Vec<Ax>, Option<AxIpcStop>) {
        match self {
            Self::Batch(values) if NodeAttr::Children.index() >= values.len() => {
                let Some(applied) =
                    apply_messaging_timeout(element, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
                else {
                    return (Vec::new(), Some(AxIpcStop::Timeout));
                };
                let _reset = deadline.map(|_| RawTimeoutReset::new(element));
                let started = Instant::now();
                match copy_children_checked(element) {
                    Ok(children) => (children, None),
                    Err(error) => (
                        Vec::new(),
                        classify_ipc_error(
                            error,
                            started.elapsed(),
                            applied,
                            deadline,
                            Instant::now(),
                        ),
                    ),
                }
            }
            _ => (self.children(), self.ipc_stop()),
        }
    }

    /// [`copy_children`]: every child element.
    pub(crate) unsafe fn children(&self) -> Vec<Ax> {
        self.value(NodeAttr::Children)
            .and_then(|value| elements_of(&value))
            .unwrap_or_default()
    }
}

/// The reply to one `AXUIElementCopyMultipleAttributeValues` request.
enum Reply {
    /// One value per requested name, owned by the caller.
    Values(CFArray),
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
    let values = (!values.is_null()).then(|| CFArray::wrap_under_create_rule(values));
    if let Some(values) =
        values.filter(|values| error == kAXErrorSuccess && values.len() == names.len())
    {
        return Reply::Values(values);
    }
    if error == AX_ERROR_CANNOT_COMPLETE {
        Reply::Unanswered(error)
    } else {
        Reply::Refused
    }
}

unsafe fn string_values<const N: usize>(values: &CFArray) -> [Option<String>; N] {
    std::array::from_fn(|index| {
        let value = *values.get(index as isize)?;
        (!value.is_null())
            .then(|| string_of(&CFType::wrap_under_get_rule(value)))
            .flatten()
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
    copy_string_attrs_within(element, names, None).0
}

/// [`copy_string_attrs`] with the batched request and each single-attribute
/// fallback read clamped to `deadline`, stopping immediately on expiry or a
/// waited-out timeout.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub(crate) unsafe fn copy_string_attrs_within<const N: usize>(
    element: AXUIElementRef,
    names: [&str; N],
    deadline: Option<Instant>,
) -> ([Option<String>; N], Option<AxIpcStop>) {
    copy_string_attrs_within_cancellable(element, names, deadline, None)
}

/// [`copy_string_attrs_within`] with cooperative cancellation checked before
/// the batched request and before each single-attribute fallback read.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub(crate) unsafe fn copy_string_attrs_within_cancellable<const N: usize>(
    element: AXUIElementRef,
    names: [&str; N],
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> ([Option<String>; N], Option<AxIpcStop>) {
    let cancelled = || cancel.is_some_and(|c| c.load(Ordering::Acquire));
    if cancelled() {
        return (std::array::from_fn(|_| None), Some(AxIpcStop::Timeout));
    }
    let Some(applied) = apply_messaging_timeout(element, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
    else {
        return (std::array::from_fn(|_| None), Some(AxIpcStop::Timeout));
    };
    let _reset = deadline.map(|_| RawTimeoutReset::new(element));
    let cf_names = CFArray::from_CFTypes(&names.map(CFString::new));
    let started = Instant::now();
    match copy_multiple(element, &cf_names) {
        Reply::Values(values) => (string_values(&values), None),
        Reply::Refused => {
            let mut out = std::array::from_fn(|_| None);
            for (slot, name) in out.iter_mut().zip(names) {
                if cancelled() {
                    return (out, Some(AxIpcStop::Timeout));
                }
                let Some(applied) =
                    apply_messaging_timeout(element, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
                else {
                    return (out, Some(AxIpcStop::Timeout));
                };
                let started = Instant::now();
                match read_attr(element, name) {
                    Ok(value) => *slot = value.as_ref().and_then(string_of),
                    Err(error) => {
                        if let Some(stop) = classify_ipc_error(
                            error,
                            started.elapsed(),
                            applied,
                            deadline,
                            Instant::now(),
                        ) {
                            return (out, Some(stop));
                        }
                        if cancelled() {
                            return (out, Some(AxIpcStop::Timeout));
                        }
                    }
                }
            }
            (out, None)
        }
        Reply::Unanswered(error) => {
            let stop =
                classify_ipc_error(error, started.elapsed(), applied, deadline, Instant::now())
                    .or_else(|| cancelled().then_some(AxIpcStop::Timeout));
            (std::array::from_fn(|_| None), stop)
        }
    }
}

/// Decode the two-slot `["AXRole", "AXWindow"]` reply of
/// `AXUIElementCopyMultipleAttributeValues`, classifying per-slot `AXError`
/// placeholders (so a waited-out `kAXErrorCannotComplete` returns
/// `Err(AxIpcStop::AppUnresponsive)` rather than `Ok((None, None))`).
unsafe fn decode_role_and_window_values(
    values: &CFArray,
    waited: Duration,
    applied: f32,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
    now: Instant,
) -> Result<(Option<String>, Option<Ax>), AxIpcStop> {
    let slot = |index: isize| {
        let raw = *values.get(index)?;
        (!raw.is_null()).then(|| CFType::wrap_under_get_rule(raw))
    };
    let role_slot = slot(0);
    let window_slot = slot(1);
    let mut slot_stop = None;
    for raw_slot in [role_slot.as_ref(), window_slot.as_ref()] {
        if let Some(error) = raw_slot.and_then(|value| slot_error(value)) {
            if let Some(stop) = classify_ipc_error(error, waited, applied, deadline, now) {
                if stop == AxIpcStop::AppUnresponsive {
                    return Err(AxIpcStop::AppUnresponsive);
                }
                slot_stop = Some(stop);
            }
        }
    }
    if let Some(stop) = slot_stop {
        return Err(stop);
    }
    let role = role_slot.as_ref().and_then(string_of);
    let window = window_slot.as_ref().and_then(|value| element_of(value));
    if (role.is_none() || window.is_none())
        && (cancel.is_some_and(|c| c.load(Ordering::Acquire)) || deadline.is_some_and(|d| now >= d))
    {
        return Err(AxIpcStop::Timeout);
    }
    Ok((role, window))
}

/// Read `AXRole` and `AXWindow` for `element` in a single
/// `AXUIElementCopyMultipleAttributeValues` IPC clamped to `deadline`, falling
/// back to deadline-clamped single-attribute reads only when the application
/// refuses the batch. Returns `Err(AxIpcStop)` on cancellation, deadline
/// expiry, or a waited-out timeout instead of collapsing to `(None, None)`.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub(crate) unsafe fn read_role_and_window_within(
    element: AXUIElementRef,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> Result<(Option<String>, Option<Ax>), AxIpcStop> {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err(AxIpcStop::Timeout);
    }
    let Some(applied) = apply_messaging_timeout(element, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
    else {
        return Err(AxIpcStop::Timeout);
    };
    let _reset = deadline.map(|_| RawTimeoutReset::new(element));
    let started = Instant::now();
    match ROLE_AND_WINDOW_ATTRIBUTES.with(|names| copy_multiple(element, names)) {
        Reply::Values(values) => {
            let now = Instant::now();
            decode_role_and_window_values(
                &values,
                now.saturating_duration_since(started),
                applied,
                deadline,
                cancel,
                now,
            )
        }
        Reply::Refused => {
            let read_single = |name: &str| -> Result<Option<CFType>, AxIpcStop> {
                if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                    return Err(AxIpcStop::Timeout);
                }
                let Some(applied) =
                    apply_messaging_timeout(element, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
                else {
                    return Err(AxIpcStop::Timeout);
                };
                let started = Instant::now();
                match read_optional_attr(element, name) {
                    Ok(value) => Ok(value),
                    Err(error) => {
                        if let Some(stop) = classify_ipc_error(
                            error,
                            started.elapsed(),
                            applied,
                            deadline,
                            Instant::now(),
                        ) {
                            Err(stop)
                        } else if cancel.is_some_and(|c| c.load(Ordering::Acquire))
                            || deadline.is_some_and(|d| Instant::now() >= d)
                        {
                            Err(AxIpcStop::Timeout)
                        } else {
                            Ok(None)
                        }
                    }
                }
            };
            let role = read_single("AXRole")?.as_ref().and_then(string_of);
            let window = read_single("AXWindow")?
                .as_ref()
                .and_then(|value| element_of(value));
            Ok((role, window))
        }
        Reply::Unanswered(error) => {
            if let Some(stop) =
                classify_ipc_error(error, started.elapsed(), applied, deadline, Instant::now())
            {
                Err(stop)
            } else if cancel.is_some_and(|c| c.load(Ordering::Acquire))
                || deadline.is_some_and(|d| Instant::now() >= d)
            {
                Err(AxIpcStop::Timeout)
            } else {
                Ok((None, None))
            }
        }
    }
}

/// Read `AXMinimized`, `AXPosition`, and `AXSize` for a window element in one
/// `AXUIElementCopyMultipleAttributeValues` IPC clamped to `deadline`, falling
/// back to deadline-clamped single-attribute reads when the app refuses the
/// batch and recording any [`AxIpcStop`] in `stop`.
///
/// # Safety
///
/// `window` must be a valid, live `AXUIElementRef` for the duration of the call.
pub(crate) unsafe fn read_window_minimized_and_frame(
    window: AXUIElementRef,
    deadline: Option<Instant>,
    stop: &mut Option<AxIpcStop>,
) -> (Option<bool>, Option<[f64; 4]>) {
    if stop.is_some() {
        return (None, None);
    }
    let Some(applied) = apply_messaging_timeout(window, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
    else {
        *stop = Some(AxIpcStop::Timeout);
        return (None, None);
    };
    let _reset = deadline.map(|_| RawTimeoutReset::new(window));
    let started = Instant::now();
    let finite_pos = |[x, y, w, h]: [f64; 4]| {
        (x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0)
            .then_some([x, y, w, h])
    };
    match WINDOW_MINIMIZED_AND_FRAME_ATTRIBUTES.with(|names| copy_multiple(window, names)) {
        Reply::Values(values) => {
            let slot = |index: isize| {
                let raw = *values.get(index)?;
                (!raw.is_null()).then(|| CFType::wrap_under_get_rule(raw))
            };
            let minimized = slot(0).as_ref().and_then(bool_of);
            let frame = slot(1)
                .and_then(|pos| frame_of(&pos, || slot(2)))
                .and_then(finite_pos);
            (minimized, frame)
        }
        Reply::Refused => {
            let mut read_single = |name: &str| -> Option<CFType> {
                if stop.is_some() {
                    return None;
                }
                let Some(applied) =
                    apply_messaging_timeout(window, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
                else {
                    *stop = Some(AxIpcStop::Timeout);
                    return None;
                };
                let started = Instant::now();
                match read_attr(window, name) {
                    Ok(value) => value,
                    Err(error) => {
                        if let Some(ipc_stop) = classify_ipc_error(
                            error,
                            started.elapsed(),
                            applied,
                            deadline,
                            Instant::now(),
                        ) {
                            *stop = Some(ipc_stop);
                        }
                        None
                    }
                }
            };
            let minimized = read_single("AXMinimized").as_ref().and_then(bool_of);
            let frame = read_single("AXPosition")
                .and_then(|pos| frame_of(&pos, || read_single("AXSize")))
                .and_then(finite_pos);
            (minimized, frame)
        }
        Reply::Unanswered(error) => {
            *stop = classify_ipc_error(error, started.elapsed(), applied, deadline, Instant::now());
            (None, None)
        }
    }
}

/// The `AXRows` of a table, list or outline and its `AXVisibleRows`, in one
/// round trip clamped to `deadline`; `None` when it does not publish both.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub(crate) type RowPair = (Vec<Ax>, Vec<Ax>);

pub(crate) unsafe fn copy_rows_within(
    element: AXUIElementRef,
    deadline: Option<Instant>,
) -> (Option<RowPair>, Option<AxIpcStop>) {
    let Some(applied) = apply_messaging_timeout(element, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
    else {
        return (None, Some(AxIpcStop::Timeout));
    };
    let _reset = deadline.map(|_| RawTimeoutReset::new(element));
    let names = CFArray::from_CFTypes(&["AXRows", "AXVisibleRows"].map(CFString::new));
    let started = Instant::now();
    let values = match copy_multiple(element, &names) {
        Reply::Values(values) => values,
        Reply::Refused => return (None, None),
        Reply::Unanswered(error) => {
            return (
                None,
                classify_ipc_error(error, started.elapsed(), applied, deadline, Instant::now()),
            );
        }
    };
    let rows = |index| {
        let value = *values.get(index)?;
        (!value.is_null())
            .then(|| elements_of(&CFType::wrap_under_get_rule(value)))
            .flatten()
    };
    let pair = match (rows(0), rows(1)) {
        (Some(all), Some(visible)) => Some((all, visible)),
        _ => None,
    };
    (pair, None)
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

    /// A batched reply as an application sends it for a Calculator-style digit
    /// button: AXTitle unsupported, AXDescription "2", AXIdentifier present but
    /// empty, AXHelp set, a numeric AXValue and a boolean AXEnabled. Every slot
    /// the reply leaves unanswered is an AXError placeholder.
    #[test]
    fn batched_labels_keep_absent_empty_and_typed_values_apart() {
        use super::super::bindings::*;
        use super::NodeAttributes;
        use core_foundation::{
            array::CFArray,
            base::{CFType, CFTypeRef, TCFType},
            boolean::CFBoolean,
            number::CFNumber,
            string::CFString,
        };

        const AX_VALUE_AX_ERROR_TYPE: AXValueType = 5;
        let unsupported = kAXErrorAttributeUnsupported;
        let placeholder = unsafe {
            AXValueCreate(
                AX_VALUE_AX_ERROR_TYPE,
                (&unsupported as *const AXError).cast(),
            )
        };
        assert!(!placeholder.is_null());
        let placeholder = unsafe { CFType::wrap_under_create_rule(placeholder as CFTypeRef) };

        let slots: Vec<CFType> = NodeAttr::ALL
            .iter()
            .map(|attr| match attr {
                NodeAttr::Role => CFString::new("AXButton").as_CFType(),
                NodeAttr::Description => CFString::new("2").as_CFType(),
                NodeAttr::Identifier => CFString::new("").as_CFType(),
                NodeAttr::Help => CFString::new("Digit two").as_CFType(),
                NodeAttr::Value => CFNumber::from(1_i32).as_CFType(),
                NodeAttr::Enabled => CFBoolean::true_value().as_CFType(),
                _ => placeholder.clone(),
            })
            .collect();
        let reply = CFArray::from_CFTypes(&slots);
        // NodeAttributes owns its CFArray and releases it on drop; `to_untyped`
        // retains a separate reference so `reply` stays alive for the check below.
        let attrs = NodeAttributes::Batch(reply.to_untyped());

        unsafe {
            assert_eq!(attrs.string(NodeAttr::Role).as_deref(), Some("AXButton"));
            assert_eq!(attrs.string(NodeAttr::Title), None);
            assert_eq!(attrs.string(NodeAttr::Description).as_deref(), Some("2"));
            assert_eq!(attrs.string(NodeAttr::Identifier).as_deref(), Some(""));
            assert_eq!(attrs.string(NodeAttr::Help).as_deref(), Some("Digit two"));
            assert_eq!(attrs.string(NodeAttr::PlaceholderValue), None);
            // A typed value is not a string label, but its state survives.
            assert_eq!(attrs.string(NodeAttr::Value), None);
            let value = attrs.stringish(NodeAttr::Value).expect("numeric AXValue");
            assert_eq!(value.string_value, None);
            assert_eq!(value.state_value, "1");
            assert_eq!(attrs.bool(NodeAttr::Enabled), Some(true));
            assert_eq!(attrs.bool(NodeAttr::Selected), None);
            // An unsupported attribute is absent, not a failed read.
            assert!(!attrs.read_failed(NodeAttr::Title));
        }
        drop(attrs);
        // The reply outlives the drop with exactly the reference we kept.
        assert_eq!(reply.retain_count(), 1);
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
        let strings: [Option<String>; 4] = unsafe { super::string_values(&reply) };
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
            super::url_of(&link.as_CFType()).as_deref(),
            Some("file:///docs/guide?page=2")
        );
        assert_eq!(super::url_of(&text.as_CFType()), None);
    }

    #[test]
    fn click_batch_excludes_children_and_retains_only_a_real_title_element() {
        use super::super::bindings::Ax;
        use core_foundation::{
            array::CFArray,
            base::{CFType, CFTypeRef, TCFType},
            string::CFString,
        };
        let count = super::CLICK_ATTRIBUTES.with(|names| names.len() as usize);
        assert_eq!(count, NodeAttr::Size.index() as usize + 1);
        let batch = |slots: &[CFType]| {
            super::NodeAttributes::Batch(CFArray::from_CFTypes(slots).into_untyped())
        };
        let mut slots = vec![CFString::new("").as_CFType(); count];
        let missing = batch(&slots);
        assert!(unsafe { missing.title_element() }.is_none());
        assert!(unsafe { missing.value(NodeAttr::Children) }.is_none());

        // A local proxy needs no Accessibility privileges or live target.
        let label = Ax::app(std::process::id() as i32).unwrap();
        slots[NodeAttr::TitleUIElement.index() as usize] =
            unsafe { CFType::wrap_under_get_rule(*label as CFTypeRef) };
        let retained = unsafe { batch(&slots).title_element().unwrap() };
        drop(slots);
        assert_eq!(retained, label);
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

            super::NodeAttributes::Batch(CFArray::from_CFTypes(&slots).into_untyped())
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

    #[test]
    fn read_role_and_window_within_returns_timeout_on_cancel_or_expired_deadline() {
        use super::read_role_and_window_within;
        use crate::ax::bindings::Ax;
        use crate::ax::responsiveness::AxIpcStop;
        use std::sync::atomic::AtomicBool;
        use std::time::{Duration, Instant};

        let app = Ax::app(std::process::id() as i32).expect("self AXUIElement");
        let cancelled = AtomicBool::new(true);
        assert_eq!(
            unsafe { read_role_and_window_within(*app, None, Some(&cancelled)) },
            Err(AxIpcStop::Timeout)
        );
        let expired = Instant::now() - Duration::from_millis(10);
        let active = AtomicBool::new(false);
        assert_eq!(
            unsafe { read_role_and_window_within(*app, Some(expired), Some(&active)) },
            Err(AxIpcStop::Timeout)
        );
    }

    #[test]
    fn decode_role_and_window_values_classifies_waited_out_slot_cannot_complete() {
        use super::super::bindings::{
            kAXErrorAttributeUnsupported, kAXErrorCannotComplete, kAXErrorNoValue, AXError,
            AXValueCreate, Ax,
        };
        use super::super::responsiveness::AxIpcStop;
        use super::{decode_role_and_window_values, AX_VALUE_AX_ERROR_TYPE};
        use core_foundation::{
            array::CFArray,
            base::{CFType, CFTypeRef, TCFType},
            string::CFString,
        };
        use std::sync::atomic::AtomicBool;
        use std::time::{Duration, Instant};

        let make_err = |code: AXError| {
            let raw =
                unsafe { AXValueCreate(AX_VALUE_AX_ERROR_TYPE, (&code as *const AXError).cast()) };
            assert!(!raw.is_null());
            unsafe { CFType::wrap_under_create_rule(raw as CFTypeRef) }
        };
        let make_pair = |a: CFType, b: CFType| CFArray::from_CFTypes(&[a, b]).into_untyped();

        let now = Instant::now();
        let future = now + Duration::from_millis(3_500); // remaining > 2.0 s
        let active = AtomicBool::new(false);
        let cannot_complete = make_err(kAXErrorCannotComplete);

        // Both slots `kAXErrorCannotComplete` after 2.0 s stall with remaining > 2.0 s.
        let both_stalled = make_pair(cannot_complete.clone(), cannot_complete.clone());
        assert_eq!(
            unsafe {
                decode_role_and_window_values(
                    &both_stalled,
                    Duration::from_secs(2),
                    2.0,
                    Some(future),
                    Some(&active),
                    now,
                )
            },
            Err(AxIpcStop::AppUnresponsive)
        );

        // Only `AXWindow` slot `kAXErrorCannotComplete` after 1.6 s stall.
        let win_stalled = make_pair(
            CFString::new("AXPopUpButton").as_CFType(),
            cannot_complete.clone(),
        );
        assert_eq!(
            unsafe {
                decode_role_and_window_values(
                    &win_stalled,
                    Duration::from_millis(1_600),
                    2.0,
                    Some(future),
                    Some(&active),
                    now,
                )
            },
            Err(AxIpcStop::AppUnresponsive)
        );

        // `AppUnresponsive` takes precedence over plain `Timeout` when deadline also elapsed.
        let past = now - Duration::from_millis(1);
        let mixed = make_pair(make_err(kAXErrorNoValue), cannot_complete.clone());
        assert_eq!(
            unsafe {
                decode_role_and_window_values(
                    &mixed,
                    Duration::from_secs(2),
                    2.0,
                    Some(past),
                    Some(&active),
                    now,
                )
            },
            Err(AxIpcStop::AppUnresponsive)
        );

        // Fast `kAXErrorCannotComplete` (did not wait out timeout) stays `Ok((None, None))`.
        assert_eq!(
            unsafe {
                decode_role_and_window_values(
                    &both_stalled,
                    Duration::from_millis(2),
                    2.0,
                    Some(future),
                    Some(&active),
                    now,
                )
            },
            Ok((None, None))
        );

        // Clamped tail-slice `kAXErrorCannotComplete` maps to `Timeout`.
        assert_eq!(
            unsafe {
                decode_role_and_window_values(
                    &both_stalled,
                    Duration::from_millis(200),
                    0.25,
                    Some(future),
                    Some(&active),
                    now,
                )
            },
            Err(AxIpcStop::Timeout)
        );

        // Absent-attribute error placeholders do not falsely trigger `AppUnresponsive`.
        let absent = make_pair(
            make_err(kAXErrorAttributeUnsupported),
            make_err(kAXErrorNoValue),
        );
        assert_eq!(
            unsafe {
                decode_role_and_window_values(
                    &absent,
                    Duration::from_secs(2),
                    2.0,
                    Some(future),
                    Some(&active),
                    now,
                )
            },
            Ok((None, None))
        );

        // Valid role + window survives intact.
        let app = Ax::app(std::process::id() as i32).expect("self AXUIElement");
        let valid = make_pair(CFString::new("AXTextField").as_CFType(), unsafe {
            CFType::wrap_under_get_rule(*app as CFTypeRef)
        });
        assert_eq!(
            unsafe {
                decode_role_and_window_values(
                    &valid,
                    Duration::from_millis(1),
                    2.0,
                    Some(future),
                    Some(&active),
                    now,
                )
            },
            Ok((Some("AXTextField".into()), Some(app.clone())))
        );

        // `copy_string_attrs_within_cancellable` stops immediately when cancelled or expired.
        let cancelled = AtomicBool::new(true);
        assert_eq!(
            unsafe {
                super::copy_string_attrs_within_cancellable(
                    *app,
                    ["AXValue", "AXTitle"],
                    Some(future),
                    Some(&cancelled),
                )
            },
            ([None, None], Some(AxIpcStop::Timeout))
        );
        assert_eq!(
            unsafe {
                super::copy_string_attrs_within_cancellable(
                    *app,
                    ["AXValue", "AXTitle"],
                    Some(past),
                    Some(&active),
                )
            },
            ([None, None], Some(AxIpcStop::Timeout))
        );
    }
}
