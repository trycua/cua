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
    apply_messaging_timeout, clamped_timeout_seconds, classify_ipc_error, AxIpcStop,
    RawTimeoutReset, AX_MESSAGING_TIMEOUT_SECONDS,
};
use crate::element_effect::State;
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

    fn with_name<T>(self, read: impl FnOnce(&CFString) -> T) -> T {
        ATTRIBUTE_STRINGS.with(|names| read(&names[self as usize]))
    }

    fn index(self) -> isize {
        self as isize
    }
}

/// The attributes the digest reads on a page node.
pub(super) const PAGE_ATTRS: [NodeAttr; 10] = [
    NodeAttr::Role,
    NodeAttr::Subrole,
    NodeAttr::Value,
    NodeAttr::Enabled,
    NodeAttr::Selected,
    NodeAttr::Title,
    NodeAttr::Description,
    NodeAttr::Position,
    NodeAttr::Size,
    NodeAttr::Children,
];

/// Click validation and deferred menus use prefixes of the full layout.
/// The page digest needs a smaller, non-contiguous subset of the fields.
#[derive(Clone, Copy)]
enum Layout {
    Node,
    Page,
}

impl Layout {
    fn slot(self, attr: NodeAttr) -> Option<isize> {
        match self {
            Self::Node => Some(attr.index()),
            Self::Page => PAGE_ATTRS
                .iter()
                .position(|&a| a == attr)
                .map(|i| i as isize),
        }
    }
}

thread_local! {
    static ATTRIBUTE_STRINGS: [CFString; NodeAttr::ALL.len()] =
        NodeAttr::ALL.map(|attr| CFString::new(attr.name()));
    static ATTRIBUTE_NAMES: CFArray<CFString> =
        ATTRIBUTE_STRINGS.with(|names| CFArray::from_CFTypes(names));
    static ATTRIBUTE_NAMES_WITHOUT_CHILDREN: CFArray<CFString> =
        ATTRIBUTE_STRINGS.with(|names| CFArray::from_CFTypes(&names[..NodeAttr::Children as usize]));
    static CLICK_ATTRIBUTES: CFArray<CFString> =
        ATTRIBUTE_STRINGS.with(|names| CFArray::from_CFTypes(&names[..=NodeAttr::Size as usize]));
    static PAGE_NAMES: CFArray<CFString> = names(&PAGE_ATTRS);
    static PAGE_NAMES_WITHOUT_CHILDREN: CFArray<CFString> = names(&PAGE_ATTRS[..PAGE_ATTRS.len() - 1]);
    static LABEL_NAMES: CFArray<CFString> = names(&[NodeAttr::Value, NodeAttr::Title]);
    static ROW_ATTRIBUTES: CFArray<CFString> = CFArray::from_CFTypes(&[
        CFString::from_static_string("AXRows"),
        CFString::from_static_string("AXVisibleRows"),
    ]);
    static WINDOW_MINIMIZED_AND_FRAME_ATTRIBUTES: CFArray<CFString> = CFArray::from_CFTypes(&[
        CFString::from_static_string("AXMinimized"),
        CFString::from_static_string("AXPosition"),
        CFString::from_static_string("AXSize"),
    ]);
    static ROLE_AND_WINDOW_ATTRIBUTES: CFArray<CFString> = CFArray::from_CFTypes(&[
        CFString::from_static_string("AXRole"),
        CFString::from_static_string("AXWindow"),
    ]);
    static EFFECT_ATTRIBUTES: CFArray<CFString> = CFArray::from_CFTypes(
        &["AXRole", "AXWindow", "AXValue", "AXSelected", "AXTitle", "AXDescription"]
            .map(CFString::from_static_string),
    );
}

fn names(attrs: &[NodeAttr]) -> CFArray<CFString> {
    ATTRIBUTE_STRINGS.with(|names| {
        CFArray::from_CFTypes(
            &attrs
                .iter()
                .map(|&attr| names[attr as usize].clone())
                .collect::<Vec<_>>(),
        )
    })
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

/// Only a successful setter on this exact reference can cover the next call.
/// A different proxy for the same control has its own timeout.
#[derive(Default)]
struct AppliedTimeout {
    seconds: Cell<Option<f32>>,
}

impl AppliedTimeout {
    fn apply(&self, seconds: f32, set: impl FnOnce(f32) -> AXError) {
        if self.seconds.get() != Some(seconds) {
            self.seconds
                .set((set(seconds) == kAXErrorSuccess).then_some(seconds));
        }
    }
}

/// The reply and subsequent reads of one element during a single visit.
/// The walker owns the reset guard until the last read, including on error.
pub(crate) struct NodeAttributes<'a> {
    pub(super) element: &'a Ax,
    reply: Reply,
    layout: Layout,
    deadline: Option<Instant>,
    ceiling: f32,
    timeout: AppliedTimeout,
    stop: Cell<Option<AxIpcStop>>,
}

impl<'a> NodeAttributes<'a> {
    fn new(element: &'a Ax, reply: Reply) -> Self {
        Self {
            element,
            reply,
            layout: Layout::Node,
            deadline: None,
            ceiling: AX_MESSAGING_TIMEOUT_SECONDS,
            timeout: AppliedTimeout::default(),
            stop: Cell::new(None),
        }
    }

    /// The digest is unknown if even the batch failed. Never do a scalar
    /// fallback or fetch control metadata the digest cannot observe.
    pub(super) unsafe fn for_page(
        element: &'a Ax,
        children: ChildrenRead,
        timeout: f32,
    ) -> Option<Self> {
        let attrs = Self::read(element, Layout::Page, children, None, timeout);
        matches!(attrs.reply, Reply::Values(_)).then_some(attrs)
    }

    /// Use the caller's initial clamp for the batch. Every subsequent IPC
    /// checks the remaining budget again, even when the setter is redundant.
    pub(super) unsafe fn read_within(
        element: &'a Ax,
        children: ChildrenRead,
        deadline: Option<Instant>,
        applied: f32,
    ) -> Self {
        Self::read(element, Layout::Node, children, deadline, applied)
    }

    unsafe fn read(
        element: &'a Ax,
        layout: Layout,
        children: ChildrenRead,
        deadline: Option<Instant>,
        applied: f32,
    ) -> Self {
        let timeout = AppliedTimeout::default();
        timeout.apply(applied, |s| AXUIElementSetMessagingTimeout(**element, s));
        let started = Instant::now();
        let names = match (layout, children) {
            (Layout::Node, ChildrenRead::Batched) => &ATTRIBUTE_NAMES,
            (Layout::Node, ChildrenRead::Deferred) => &ATTRIBUTE_NAMES_WITHOUT_CHILDREN,
            (Layout::Page, ChildrenRead::Batched) => &PAGE_NAMES,
            (Layout::Page, ChildrenRead::Deferred) => &PAGE_NAMES_WITHOUT_CHILDREN,
        };
        let reply = names.with(|names| copy_multiple(**element, names));
        let stop = match reply {
            Reply::Unanswered(error) => {
                classify_ipc_error(error, started.elapsed(), applied, deadline, Instant::now())
            }
            _ => None,
        };
        Self {
            element,
            reply,
            layout,
            deadline,
            // A deferred menu read must not raise the page probe's shorter timeout.
            ceiling: applied,
            timeout,
            stop: Cell::new(stop),
        }
    }

    /// Live identity and geometry only. Never reads children (which can
    /// open a menu), values, or unrelated control state during admission.
    pub(crate) unsafe fn for_click(element: &'a Ax) -> Self {
        Self::new(
            element,
            CLICK_ATTRIBUTES.with(|names| copy_multiple(**element, names)),
        )
    }

    /// Preserve non-terminal errors for callers that distinguish unsupported
    /// actions from an unconfirmed read. A stop prevents every later request.
    unsafe fn request<T>(
        &self,
        op: impl FnOnce(AXUIElementRef) -> Result<T, AXError>,
    ) -> Option<Result<T, AXError>> {
        let element = **self.element;
        self.request_with(
            |s| AXUIElementSetMessagingTimeout(element, s),
            || op(element),
        )
    }

    fn request_with<T>(
        &self,
        set_timeout: impl FnOnce(f32) -> AXError,
        op: impl FnOnce() -> Result<T, AXError>,
    ) -> Option<Result<T, AXError>> {
        if self.stop.get().is_some() {
            return None;
        }
        let applied = match self.deadline {
            Some(deadline) => {
                let Some(seconds) = clamped_timeout_seconds(deadline, Instant::now(), self.ceiling)
                else {
                    self.stop.set(Some(AxIpcStop::Timeout));
                    return None;
                };
                seconds
            }
            None => self.ceiling,
        };
        self.timeout.apply(applied, set_timeout);
        let started = Instant::now();
        let result = op();
        if let Err(error) = result {
            if let Some(stop) = classify_ipc_error(
                error,
                started.elapsed(),
                applied,
                self.deadline,
                Instant::now(),
            ) {
                self.stop.set(Some(stop));
                return None;
            }
        }
        Some(result)
    }

    pub(super) unsafe fn action_names(&self) -> Option<Result<Vec<String>, AXError>> {
        self.request(|element| copy_action_names_checked(element))
    }

    pub(super) unsafe fn value_settable(&self) -> Option<bool> {
        Some(
            self.request(|element| {
                NodeAttr::Value.with_name(|name| is_attribute_settable_checked(element, name))
            })?
            .unwrap_or(false),
        )
    }

    /// The slot of the batched reply, or a separate read when the application
    /// refused the batch. Typed readers reject error placeholders and kCFNull.
    unsafe fn value(&self, attr: NodeAttr) -> Option<CFType> {
        match &self.reply {
            Reply::Values(values) => {
                let value = *values.get(self.layout.slot(attr)?)?;
                (!value.is_null()).then(|| CFType::wrap_under_get_rule(value))
            }
            Reply::Refused => self
                .request(|element| attr.with_name(|name| read_named_attr(element, name)))?
                .ok()
                .flatten(),
            Reply::Unanswered(_) => None,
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

    /// A separate label can itself be a proxy for the current element.
    /// Reading it may reset the timeout on that exact reference.
    pub(super) unsafe fn title_element(&self) -> Option<Ax> {
        let label = element_of(&self.value(NodeAttr::TitleUIElement)?)?;
        if *label == **self.element {
            self.timeout.seconds.set(None);
        }
        Some(label)
    }

    /// Resolve the linked label inside the same walk deadline. A cached
    /// string needs no AX call. Never substitute a cached empty value for
    /// the label's own title.
    pub(super) unsafe fn title_text(
        &self,
        known: impl FnOnce(&Ax) -> Option<String>,
    ) -> Option<String> {
        let label = self.title_element()?;
        if let Some(value) = known(&label) {
            return Some(value);
        }
        let (text, stop) = title_element_text_within(label, self.deadline);
        if let Some(stop) = stop {
            self.stop.set(Some(stop));
        }
        text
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
        matches!(self.reply, Reply::Values(_))
            && self
                .value(attr)
                .and_then(|value| slot_error(&value))
                .is_some_and(|error| !is_absent_value_error(error))
    }

    pub(crate) fn ipc_stop(&self) -> Option<AxIpcStop> {
        self.stop.get()
    }

    /// Both row lists must be present to filter a native table. Refusal
    /// leaves its children untouched, as for an incomplete pair of slots.
    pub(super) unsafe fn rows(&self) -> Result<Option<RowPair>, AxIpcStop> {
        let reply = self.request(|element| {
            match ROW_ATTRIBUTES.with(|names| copy_multiple(element, names)) {
                Reply::Values(values) => Ok(Some(values)),
                Reply::Refused => Ok(None),
                Reply::Unanswered(error) => Err(error),
            }
        });
        if let Some(stop) = self.ipc_stop() {
            return Err(stop);
        }
        let Some(Ok(Some(values))) = reply else {
            return Ok(None);
        };
        let rows = |index| {
            let value = *values.get(index)?;
            (!value.is_null())
                .then(|| elements_of(&CFType::wrap_under_get_rule(value)))
                .flatten()
        };
        Ok(rows(0).zip(rows(1)))
    }

    /// Only read deferred children after the caller has checked the menu.
    pub(crate) unsafe fn children_of(&self) -> Result<Vec<Ax>, AxIpcStop> {
        let slot = self.layout.slot(NodeAttr::Children);
        let children = match &self.reply {
            Reply::Values(values) if slot == Some(values.len()) => self
                .request(|element| copy_children_checked(element))
                .and_then(Result::ok)
                .unwrap_or_default(),
            _ => self.children(),
        };
        self.ipc_stop().map_or(Ok(children), Err)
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
    if error == kAXErrorCannotComplete {
        Reply::Unanswered(error)
    } else {
        Reply::Refused
    }
}

impl State<Ax> {
    /// Read the control and its scope together, without walking children or
    /// following a linked label. A refused batch shares one deadline across
    /// all scalar reads. Never retry a timed-out batch.
    pub(crate) fn read(element: &Ax, until: Instant) -> Option<Self> {
        EFFECT_ATTRIBUTES.with(|names| unsafe {
            let reply = element.read_until(until, |el| Some(copy_multiple(el, names)))?;
            let slot = |i| match &reply {
                Reply::Values(values) => {
                    let value = *values.get(i)?;
                    (!value.is_null()).then(|| CFType::wrap_under_get_rule(value))
                }
                Reply::Refused => element.read_until(until, |el| {
                    let name = names.get(i)?;
                    read_named_attr(el, &name).ok().flatten()
                }),
                Reply::Unanswered(_) => None,
            };
            let state = Self::from_effect_attributes(slot)?;
            (Instant::now() < until).then_some(state)
        })
    }

    fn from_effect_attributes(slot: impl Fn(isize) -> Option<CFType>) -> Option<Self> {
        Some(Self {
            role: string_of(&slot(0)?)?,
            window: unsafe { element_of(&slot(1)?) }?,
            value: slot(2)
                .as_ref()
                .and_then(stringish_of)
                .map(|v| v.state_value),
            selected: slot(3).as_ref().and_then(bool_of),
            title: slot(4).as_ref().and_then(string_of),
            description: slot(5).as_ref().and_then(string_of),
        })
    }
}

/// A label's AXValue (static text) or AXTitle.
pub(super) unsafe fn title_element_text_within(
    label: Ax,
    deadline: Option<Instant>,
) -> (Option<String>, Option<AxIpcStop>) {
    let ([value, title], stop) =
        LABEL_NAMES.with(|names| read_strings(*label, names, deadline, None));
    (value.filter(|v| !v.trim().is_empty()).or(title), stop)
}

unsafe fn string_values<const N: usize>(values: &CFArray) -> [Option<String>; N] {
    std::array::from_fn(|index| {
        let value = *values.get(index as isize)?;
        (!value.is_null())
            .then(|| string_of(&CFType::wrap_under_get_rule(value)))
            .flatten()
    })
}

/// Read the named strings in one round trip. Clamp the batch and each
/// single-attribute fallback to the remaining budget.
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
    let names = CFArray::from_CFTypes(&names.map(CFString::new));
    read_strings(element, &names, deadline, cancel)
}

unsafe fn read_strings<const N: usize>(
    element: AXUIElementRef,
    names: &CFArray<CFString>,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> ([Option<String>; N], Option<AxIpcStop>) {
    debug_assert_eq!(names.len() as usize, N);
    let cancelled = || cancel.is_some_and(|c| c.load(Ordering::Acquire));
    if cancelled() {
        return (std::array::from_fn(|_| None), Some(AxIpcStop::Timeout));
    }
    let Some(applied) = apply_messaging_timeout(element, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
    else {
        return (std::array::from_fn(|_| None), Some(AxIpcStop::Timeout));
    };
    let _reset = deadline.map(|_| RawTimeoutReset::new(element));
    let started = Instant::now();
    match copy_multiple(element, names) {
        Reply::Values(values) => (string_values(&values), None),
        Reply::Refused => {
            let mut out = std::array::from_fn(|_| None);
            for (slot, name) in out.iter_mut().zip(names.iter()) {
                if cancelled() {
                    return (out, Some(AxIpcStop::Timeout));
                }
                let Some(applied) =
                    apply_messaging_timeout(element, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
                else {
                    return (out, Some(AxIpcStop::Timeout));
                };
                let started = Instant::now();
                match read_named_attr(element, &name) {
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

type RowPair = (Vec<Ax>, Vec<Ax>);

#[cfg(test)]
mod tests {
    use super::NodeAttr;

    #[test]
    fn a_visit_reuses_only_an_identical_successful_timeout() {
        use super::super::responsiveness::MIN_AX_MESSAGING_TIMEOUT_SECONDS;
        use super::*;

        let deadline = Instant::now() + Duration::from_secs(5);
        let timeout = AppliedTimeout::default();
        let mut sets = Vec::new();
        // Batch, actions, writability, then the shrinking tail and two
        // requests inside the minimum slice. The deadline itself admits none.
        for ms in [5000, 4800, 4000, 900, 800, 49, 1, 0] {
            let now = deadline - Duration::from_millis(ms);
            if let Some(seconds) =
                clamped_timeout_seconds(deadline, now, AX_MESSAGING_TIMEOUT_SECONDS)
            {
                timeout.apply(seconds, |s| {
                    sets.push(s);
                    kAXErrorSuccess
                });
            }
        }
        assert_eq!(
            sets,
            [
                AX_MESSAGING_TIMEOUT_SECONDS,
                0.9,
                0.8,
                MIN_AX_MESSAGING_TIMEOUT_SECONDS
            ]
        );

        let mut attempts = 0;
        for result in [kAXErrorFailure, kAXErrorSuccess, kAXErrorSuccess] {
            timeout.apply(0.25, |_| {
                attempts += 1;
                result
            });
        }
        assert_eq!(attempts, 2, "a failed setter must be retried");
    }

    #[test]
    fn a_display_leaf_needs_one_timeout_for_batch_and_actions() {
        use super::*;
        let element = Ax::app(std::process::id() as i32).unwrap();
        let attrs = NodeAttributes::new(&element, Reply::Refused);
        let setters = Cell::new(0);
        let set = |seconds| {
            assert_eq!(seconds, AX_MESSAGING_TIMEOUT_SECONDS);
            setters.set(setters.get() + 1);
            kAXErrorSuccess
        };
        attrs.timeout.apply(attrs.ceiling, set);
        // A refused batch still needs the scalar label and a real check
        // for custom actions. Neither should reinstall the same timeout.
        assert_eq!(
            attrs.request_with(set, || Ok("AXStaticText")),
            Some(Ok("AXStaticText"))
        );
        assert_eq!(attrs.request_with(set, || Ok("Label")), Some(Ok("Label")));
        assert_eq!(
            attrs.request_with(set, || Ok(Vec::<String>::new())),
            Some(Ok(vec![]))
        );
        assert_eq!(setters.get(), 1);
    }

    #[test]
    fn deferred_page_reads_do_not_raise_the_probe_timeout() {
        use super::*;
        let element = Ax::app(std::process::id() as i32).unwrap();
        let attrs = NodeAttributes {
            layout: Layout::Page,
            ceiling: 0.25,
            ..NodeAttributes::new(
                &element,
                Reply::Values(PAGE_NAMES_WITHOUT_CHILDREN.with(|names| names.to_untyped())),
            )
        };
        attrs.timeout.apply(0.25, |_| kAXErrorSuccess);
        assert_eq!(
            attrs.request_with(|s| panic!("unexpected timeout {s}"), || Ok(1)),
            Some(Ok(1))
        );
    }

    #[test]
    fn expiry_stops_every_followup_and_the_next_visit_starts_fresh() {
        use super::*;
        let element = Ax::app(std::process::id() as i32).unwrap();
        let mut attrs = NodeAttributes::new(&element, Reply::Refused);
        attrs.deadline = Some(Instant::now());
        unsafe {
            assert_eq!(attrs.request::<()>(|_| panic!("expired request")), None);
            assert_eq!(attrs.ipc_stop(), Some(AxIpcStop::Timeout));
            assert_eq!(attrs.action_names(), None);
            assert_eq!(attrs.value_settable(), None);
            assert_eq!(attrs.children_of(), Err(AxIpcStop::Timeout));
            assert_eq!(attrs.rows(), Err(AxIpcStop::Timeout));
            let next = NodeAttributes::new(&element, Reply::Refused);
            let _reset = super::super::responsiveness::ElementTimeoutReset::new(&element);
            assert_eq!(next.request(|_| Ok(42)), Some(Ok(42)));
            assert_eq!(next.ipc_stop(), None);
        }
    }

    #[test]
    fn page_slots_match_the_digest_and_defer_only_children() {
        use super::*;
        let element = Ax::app(std::process::id() as i32).unwrap();
        assert_eq!(PAGE_ATTRS.last(), Some(&NodeAttr::Children));
        for (names, count) in [(&PAGE_NAMES, 10), (&PAGE_NAMES_WITHOUT_CHILDREN, 9)] {
            // Echo the actual request names back in their reply slots.
            let values = names.with(|names| names.to_untyped());
            assert_eq!(values.len(), count);
            let attrs = NodeAttributes {
                layout: Layout::Page,
                ..NodeAttributes::new(&element, Reply::Values(values))
            };
            for attr in NodeAttr::ALL {
                let expected = PAGE_ATTRS[..count as usize]
                    .contains(&attr)
                    .then(|| attr.name());
                assert_eq!(
                    unsafe { attrs.string(attr) }.as_deref(),
                    expected,
                    "{attr:?}"
                );
                attr.with_name(|name| assert_eq!(name.to_string(), attr.name()));
            }
        }
    }

    #[test]
    fn only_an_unanswered_attribute_is_a_failed_read() {
        use super::super::bindings::*;
        assert!(is_absent_value_error(kAXErrorNoValue));
        assert!(is_absent_value_error(kAXErrorAttributeUnsupported));
        for error in [
            kAXErrorFailure,
            kAXErrorCannotComplete,
            kAXErrorInvalidUIElement,
            kAXErrorIllegalArgument,
        ] {
            assert!(!is_absent_value_error(error), "{error}");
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
        let element = Ax::app(std::process::id() as i32).unwrap();
        let attrs = NodeAttributes::new(&element, super::Reply::Values(reply.to_untyped()));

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
    fn effect_slots_preserve_window_and_typed_control_state() {
        use super::*;
        use core_foundation::{boolean::CFBoolean, number::CFNumber};

        let window = Ax::app(std::process::id() as i32).unwrap();
        let state = EFFECT_ATTRIBUTES
            .with(|names| {
                State::from_effect_attributes(|i| {
                    Some(match names.get(i)?.to_string().as_str() {
                        "AXRole" => CFString::new("AXButton").as_CFType(),
                        "AXWindow" => unsafe { CFType::wrap_under_get_rule((*window).cast()) },
                        "AXValue" => CFNumber::from(1_i32).as_CFType(),
                        "AXSelected" => CFBoolean::false_value().as_CFType(),
                        "AXTitle" => CFString::new("Pause").as_CFType(),
                        "AXDescription" => CFString::new("Mute").as_CFType(),
                        name => panic!("unexpected effect attribute {name}"),
                    })
                })
            })
            .unwrap();
        assert_eq!(state.window, window);
        assert_eq!(state.role, "AXButton");
        assert_eq!(state.value.as_deref(), Some("1"));
        assert_eq!(state.selected, Some(false));
        assert_eq!(state.title.as_deref(), Some("Pause"));
        assert_eq!(state.description.as_deref(), Some("Mute"));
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
        let element = Ax::app(std::process::id() as i32).unwrap();
        let batch = |slots: &[CFType]| {
            super::NodeAttributes::new(
                &element,
                super::Reply::Values(CFArray::from_CFTypes(slots).into_untyped()),
            )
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
        // A label read can reset the timeout if the label refers back to
        // the very same AXUIElementRef. The next request must reapply it.
        slots[NodeAttr::TitleUIElement.index() as usize] =
            unsafe { CFType::wrap_under_get_rule(*element as CFTypeRef) };
        let alias = batch(&slots);
        alias.timeout.seconds.set(Some(0.25));
        assert_eq!(unsafe { alias.title_element() }.as_ref(), Some(&element));
        assert_eq!(alias.timeout.seconds.get(), None);
        drop(alias);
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

        let element = super::Ax::app(std::process::id() as i32).unwrap();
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

            super::NodeAttributes::new(
                &element,
                super::Reply::Values(CFArray::from_CFTypes(&slots).into_untyped()),
            )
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
