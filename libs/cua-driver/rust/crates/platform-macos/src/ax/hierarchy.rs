// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Bulk macOS Accessibility hierarchy reader backed by `AXUIElementCopyHierarchy`.
//!
//! Walking a large Qt/Chromium accessibility tree node by node pays one or more
//! Mach round trips per element and can saturate the target app's main thread.
//! `AXUIElementCopyHierarchy` fetches a bounded subtree and all requested
//! attributes in a single cross-process call.
//!
//! Both the SPI symbol and its private option/result key constants are resolved
//! dynamically via `dlopen` + `dlsym` so callers always pass the real runtime
//! `CFStringRef` keys (e.g. `AXCHMAC`, `AXCHAA`) rather than C symbol names.
//! When the API is unavailable, the target app is busy (`-25204`), or the reply
//! is incomplete/malformed, the caller seamlessly falls back to the bounded
//! per-node walk.

use super::batch::{
    bool_value, number_value, screen_rect_from_values, string_value, url_value, NodeAttr,
};
use super::bindings::{
    coerce_stringish_value, kAXErrorAttributeUnsupported, kAXErrorCannotComplete, kAXErrorNoValue,
    kAXErrorSuccess, AXError, AXUIElementGetTypeID, AXUIElementRef, AXUIElementSetMessagingTimeout,
    StringishAttrValue,
};
use core_foundation::{
    array::{CFArray, CFArrayGetCount, CFArrayGetValueAtIndex, CFArrayRef},
    base::{kCFAllocatorDefault, CFGetTypeID, CFRelease, CFRetain, CFTypeRef, TCFType},
    boolean::CFBoolean,
    dictionary::{
        kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks, CFDictionary,
        CFDictionaryCreateMutable, CFDictionaryGetCount, CFDictionaryGetKeysAndValues,
        CFDictionaryGetValue, CFDictionaryRef, CFDictionarySetValue,
    },
    number::CFNumber,
    string::{CFString, CFStringRef},
};
use std::collections::HashSet;
use std::ffi::{c_void, CStr};
use std::sync::OnceLock;

/// Maximum children serialized per array attribute per parent.
/// Matches the proven bounded subtree limit so huge lists/tables never
/// stall the target app's main thread while still surfacing exact omitted counts.
pub(crate) const DEFAULT_MAX_ARRAY_COUNT: usize = 100;

/// Hard recursion guard against malformed/cyclic SPI graphs.
const MAX_RAW_HIERARCHY_DEPTH: usize = 200;

/// Minimum and maximum per-call messaging timeout (seconds) for the single
/// `AXUIElementCopyHierarchy` IPC.
const MIN_HIERARCHY_TIMEOUT_SECONDS: f32 = 0.05;
const MAX_HIERARCHY_TIMEOUT_SECONDS: f32 = 1.5;

const APPLICATION_SERVICES_PATH: &CStr =
    c"/System/Library/Frameworks/ApplicationServices.framework/ApplicationServices";

type CopyHierarchyFn = unsafe extern "C" fn(
    AXUIElementRef,
    CFArrayRef,
    CFDictionaryRef,
    *mut CFDictionaryRef,
) -> AXError;

#[derive(Clone, Copy)]
struct SyncCfString(CFStringRef);

// SAFETY: All stored CFStringRefs are immutable Apple framework globals or
// leaked static CFStrings valid for the lifetime of the process.
unsafe impl Send for SyncCfString {}
unsafe impl Sync for SyncCfString {}

impl SyncCfString {
    fn as_ptr(self) -> CFStringRef {
        self.0
    }

    #[cfg(test)]
    unsafe fn as_str_owned(self) -> String {
        CFString::wrap_under_get_rule(self.0).to_string()
    }
}

struct HierarchySpi {
    copy_hierarchy: Option<CopyHierarchyFn>,
    max_array_count_key: SyncCfString,
    truncate_strings_key: SyncCfString,
    skip_inspection_key: SyncCfString,
    array_attributes_key: SyncCfString,
    max_depth_key: SyncCfString,
    result_value_key: SyncCfString,
    result_count_key: SyncCfString,
    incomplete_result_key: SyncCfString,
    result_error_key: SyncCfString,
}

// SAFETY: Function pointer and immutable process-lifetime CFStringRefs.
unsafe impl Send for HierarchySpi {}
unsafe impl Sync for HierarchySpi {}

static HIERARCHY_SPI: OnceLock<HierarchySpi> = OnceLock::new();

unsafe fn resolve_cfstring_key(
    handle: *mut c_void,
    symbol: &CStr,
    fallback: &'static str,
) -> SyncCfString {
    if !handle.is_null() {
        let sym = libc::dlsym(handle, symbol.as_ptr());
        if !sym.is_null() {
            let value = *(sym as *const CFStringRef);
            if !value.is_null() {
                return SyncCfString(value);
            }
        }
    }
    let owned = CFString::from_static_string(fallback);
    let raw = owned.as_concrete_TypeRef();
    std::mem::forget(owned);
    SyncCfString(raw)
}

fn spi() -> &'static HierarchySpi {
    HIERARCHY_SPI.get_or_init(|| unsafe {
        let handle = libc::dlopen(APPLICATION_SERVICES_PATH.as_ptr(), libc::RTLD_LAZY);
        let copy_hierarchy = if handle.is_null() {
            None
        } else {
            let sym = libc::dlsym(handle, c"AXUIElementCopyHierarchy".as_ptr());
            (!sym.is_null()).then(|| std::mem::transmute::<*mut c_void, CopyHierarchyFn>(sym))
        };
        HierarchySpi {
            copy_hierarchy,
            max_array_count_key: resolve_cfstring_key(
                handle,
                c"kAXUIElementCopyHierarchyMaxArrayCountKey",
                "AXCHMAC",
            ),
            truncate_strings_key: resolve_cfstring_key(
                handle,
                c"kAXUIElementCopyHierarchyTruncateStringsKey",
                "AXTRUNC",
            ),
            skip_inspection_key: resolve_cfstring_key(
                handle,
                c"kAXUIElementCopyHierarchySkipInspectionForAttributesKey",
                "AXCHSIA",
            ),
            array_attributes_key: resolve_cfstring_key(
                handle,
                c"kAXUIElementCopyHierarchyArrayAttributesKey",
                "AXCHAA",
            ),
            max_depth_key: resolve_cfstring_key(
                handle,
                c"kAXUIElementCopyHierarchyMaxDepthKey",
                "AXCHMD",
            ),
            result_value_key: resolve_cfstring_key(
                handle,
                c"kAXUIElementCopyHierarchyResultValueKey",
                "value",
            ),
            result_count_key: resolve_cfstring_key(
                handle,
                c"kAXUIElementCopyHierarchyResultCountKey",
                "count",
            ),
            incomplete_result_key: resolve_cfstring_key(
                handle,
                c"kAXUIElementCopyHierarchyIncompleteResultKey",
                "incmplt",
            ),
            result_error_key: resolve_cfstring_key(
                handle,
                c"kAXUIElementCopyHierarchyResultErrorKey",
                "error",
            ),
        }
    })
}

/// Options for one `AXUIElementCopyHierarchy` attempt.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CopyHierarchyOptions {
    pub max_array_count: usize,
    pub timeout_seconds: f32,
    pub restore_timeout_seconds: f32,
    pub max_depth: Option<usize>,
}

impl CopyHierarchyOptions {
    /// Derive a bounded bulk-fetch configuration from the walk's node and time
    /// budget, leaving room for a bounded per-node fallback if the target app
    /// is busy (`-25204`).
    pub(crate) fn for_budget(
        max_elements: usize,
        remaining_time: Option<std::time::Duration>,
        restore_timeout_seconds: f32,
    ) -> Self {
        let max_array_count = max_elements.clamp(1, DEFAULT_MAX_ARRAY_COUNT);
        let timeout_seconds = match remaining_time {
            Some(rem) => {
                let rem_secs = rem.as_secs_f32();
                let cap = rem_secs.min(MAX_HIERARCHY_TIMEOUT_SECONDS);
                let share = if rem_secs > 0.25 {
                    rem_secs * 0.6
                } else {
                    rem_secs
                };
                share.clamp(
                    MIN_HIERARCHY_TIMEOUT_SECONDS.min(cap),
                    cap.max(MIN_HIERARCHY_TIMEOUT_SECONDS),
                )
            }
            None => MAX_HIERARCHY_TIMEOUT_SECONDS,
        };
        Self {
            max_array_count,
            timeout_seconds,
            restore_timeout_seconds,
            max_depth: None,
        }
    }
}

/// Why `AXUIElementCopyHierarchy` did not produce a usable snapshot and the
/// walker should fall back to the bounded per-node walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyHierarchyError {
    Unavailable,
    Busy,
    AxError(AXError),
    Empty,
    MissingRoot,
    Incomplete,
    MissingChildHandles,
}

/// One prefetched node from `AXUIElementCopyHierarchy`.
#[derive(Debug)]
pub(crate) struct HierarchyNode {
    pub element: Option<AXUIElementRef>,
    pub role: String,
    pub title: Option<String>,
    pub value: Option<StringishAttrValue>,
    pub placeholder: Option<String>,
    pub subrole: Option<String>,
    pub description: Option<String>,
    pub identifier: Option<String>,
    pub help: Option<String>,
    pub enabled: Option<bool>,
    pub selected: Option<bool>,
    pub frame: Option<[f64; 4]>,
    pub value_description: Option<String>,
    pub min_value: Option<f64>,
    pub max_value: Option<f64>,
    pub url: Option<String>,
    pub title_element_text: Option<String>,
    pub has_unresolved_title_element: bool,
    pub children: Vec<usize>,
    /// Children omitted server-side when `AXChildren.count > returned.len()`.
    pub omitted_children: usize,
}

/// Flat arena of nodes returned by one `AXUIElementCopyHierarchy` call.
/// Retains any live `AXUIElementRef` handles and releases them on drop.
#[derive(Debug)]
pub(crate) struct HierarchySnapshot {
    pub nodes: Vec<HierarchyNode>,
    pub has_unhandled_children: bool,
}

impl HierarchySnapshot {
    pub(crate) fn root(&self) -> Option<usize> {
        (!self.nodes.is_empty()).then_some(0)
    }
}

impl Drop for HierarchySnapshot {
    fn drop(&mut self) {
        for node in &mut self.nodes {
            if let Some(element) = node.element.take() {
                if !element.is_null() {
                    unsafe { CFRelease(element as CFTypeRef) };
                }
            }
        }
    }
}

struct OwnedCfDict(CFDictionaryRef);

impl Drop for OwnedCfDict {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0 as CFTypeRef) };
        }
    }
}

thread_local! {
    static HIERARCHY_ATTRIBUTE_NAMES: CFArray<CFString> = {
        let mut names: Vec<CFString> = NodeAttr::ALL
            .iter()
            .map(|attr| CFString::new(attr.name()))
            .collect();
        names.push(CFString::new("AXTitleUIElement"));
        CFArray::from_CFTypes(&names)
    };
    static ARRAY_ATTRIBUTE_NAMES: CFArray<CFString> = CFArray::from_CFTypes(&[
        CFString::new("AXChildren"),
        CFString::new("AXSelectedRows"),
        CFString::new("AXSelectedCells"),
        CFString::new("AXSelectedChildren"),
    ]);
    static EMPTY_ATTRIBUTE_NAMES: CFArray<CFString> = CFArray::from_CFTypes(&[]);
}

unsafe fn build_hierarchy_options(options: CopyHierarchyOptions) -> OwnedCfDict {
    let s = spi();
    let dict = CFDictionaryCreateMutable(
        kCFAllocatorDefault,
        0,
        &kCFTypeDictionaryKeyCallBacks,
        &kCFTypeDictionaryValueCallBacks,
    );
    let max_count = CFNumber::from(options.max_array_count.min(i32::MAX as usize) as i32);
    let trunc = CFBoolean::true_value();
    CFDictionarySetValue(
        dict,
        s.max_array_count_key.as_ptr().cast(),
        max_count.as_CFTypeRef(),
    );
    CFDictionarySetValue(
        dict,
        s.truncate_strings_key.as_ptr().cast(),
        trunc.as_CFTypeRef(),
    );
    EMPTY_ATTRIBUTE_NAMES.with(|empty| {
        CFDictionarySetValue(
            dict,
            s.skip_inspection_key.as_ptr().cast(),
            empty.as_CFTypeRef(),
        );
    });
    ARRAY_ATTRIBUTE_NAMES.with(|array_attrs| {
        CFDictionarySetValue(
            dict,
            s.array_attributes_key.as_ptr().cast(),
            array_attrs.as_CFTypeRef(),
        );
    });
    if let Some(depth) = options.max_depth {
        let max_depth = CFNumber::from(depth.min(i32::MAX as usize) as i32);
        CFDictionarySetValue(
            dict,
            s.max_depth_key.as_ptr().cast(),
            max_depth.as_CFTypeRef(),
        );
    }
    OwnedCfDict(dict as CFDictionaryRef)
}

/// Fetch a bounded subtree under `root` in a single `AXUIElementCopyHierarchy`
/// cross-process call.
///
/// # Safety
///
/// `root` must be a valid, live `AXUIElementRef` for the duration of this call.
pub(crate) unsafe fn copy_hierarchy(
    root: AXUIElementRef,
    options: CopyHierarchyOptions,
) -> Result<HierarchySnapshot, CopyHierarchyError> {
    let Some(copy_fn) = spi().copy_hierarchy else {
        return Err(CopyHierarchyError::Unavailable);
    };
    copy_hierarchy_with_invoker(root, options, |elem, attrs, opts| {
        let mut result: CFDictionaryRef = std::ptr::null();
        let _ = AXUIElementSetMessagingTimeout(elem, options.timeout_seconds);
        let err = copy_fn(elem, attrs, opts, &mut result);
        let _ = AXUIElementSetMessagingTimeout(elem, options.restore_timeout_seconds);
        (err, result)
    })
}

unsafe fn copy_hierarchy_with_invoker<F>(
    root: AXUIElementRef,
    options: CopyHierarchyOptions,
    invoke: F,
) -> Result<HierarchySnapshot, CopyHierarchyError>
where
    F: FnOnce(AXUIElementRef, CFArrayRef, CFDictionaryRef) -> (AXError, CFDictionaryRef),
{
    let opts_dict = build_hierarchy_options(options);
    let (err, raw_result) = HIERARCHY_ATTRIBUTE_NAMES
        .with(|attrs| invoke(root, attrs.as_concrete_TypeRef(), opts_dict.0));
    if err != kAXErrorSuccess {
        if !raw_result.is_null() {
            CFRelease(raw_result as CFTypeRef);
        }
        return Err(if err == kAXErrorCannotComplete {
            CopyHierarchyError::Busy
        } else {
            CopyHierarchyError::AxError(err)
        });
    }
    if raw_result.is_null() {
        return Err(CopyHierarchyError::Empty);
    }
    let owned_result = OwnedCfDict(raw_result);
    let snapshot = parse_hierarchy_dict(owned_result.0, root)?;
    if snapshot.has_unhandled_children {
        return Err(CopyHierarchyError::MissingChildHandles);
    }
    Ok(snapshot)
}

unsafe fn dict_type_id() -> core_foundation::base::CFTypeID {
    CFDictionary::<*const c_void, *const c_void>::type_id()
}

unsafe fn is_dict(value: CFTypeRef) -> bool {
    !value.is_null() && CFGetTypeID(value) == dict_type_id()
}

unsafe fn dict_get_str(dict: CFDictionaryRef, name: &str) -> CFTypeRef {
    let key = CFString::new(name);
    CFDictionaryGetValue(dict, key.as_concrete_TypeRef().cast()) as CFTypeRef
}

unsafe fn wrapper_value(wrapper: CFDictionaryRef) -> Option<CFTypeRef> {
    let val = CFDictionaryGetValue(wrapper, spi().result_value_key.as_ptr().cast()) as CFTypeRef;
    (!val.is_null()).then_some(val)
}

unsafe fn wrapper_count(wrapper: CFDictionaryRef) -> Option<usize> {
    let val = CFDictionaryGetValue(wrapper, spi().result_count_key.as_ptr().cast()) as CFTypeRef;
    if val.is_null() || CFGetTypeID(val) != CFNumber::type_id() {
        return None;
    }
    let count = CFNumber::wrap_under_get_rule(val as _).to_i64()?;
    (count >= 0).then_some(count as usize)
}

unsafe fn wrapper_has_fatal_error(wrapper: CFDictionaryRef) -> bool {
    let val = CFDictionaryGetValue(wrapper, spi().result_error_key.as_ptr().cast()) as CFTypeRef;
    if val.is_null() || CFGetTypeID(val) != CFNumber::type_id() {
        return false;
    }
    let Some(code) = CFNumber::wrap_under_get_rule(val as _).to_i32() else {
        return false;
    };
    code != kAXErrorSuccess && code != kAXErrorNoValue && code != kAXErrorAttributeUnsupported
}

unsafe fn is_incomplete_flag(dict: CFDictionaryRef) -> bool {
    if dict.is_null() {
        return false;
    }
    let val = CFDictionaryGetValue(dict, spi().incomplete_result_key.as_ptr().cast()) as CFTypeRef;
    !val.is_null()
        && CFGetTypeID(val) == CFBoolean::type_id()
        && bool::from(CFBoolean::wrap_under_get_rule(val as _))
}

unsafe fn is_incomplete_sentinel(dict: CFDictionaryRef) -> bool {
    !dict.is_null() && CFDictionaryGetCount(dict) == 1 && is_incomplete_flag(dict)
}

unsafe fn is_node_dict(value: CFTypeRef) -> bool {
    if !is_dict(value) {
        return false;
    }
    let dict = value as CFDictionaryRef;
    is_dict(dict_get_str(dict, "AXRole")) || is_dict(dict_get_str(dict, "AXChildren"))
}

unsafe fn node_attr(node: CFDictionaryRef, name: &str) -> Option<CFTypeRef> {
    let inner = dict_get_str(node, name);
    if !is_dict(inner) {
        return None;
    }
    wrapper_value(inner as CFDictionaryRef)
}

unsafe fn resolve_child_entry(
    result: CFDictionaryRef,
    child: CFTypeRef,
) -> (Option<AXUIElementRef>, Option<CFDictionaryRef>) {
    if child.is_null() {
        return (None, None);
    }
    let type_id = CFGetTypeID(child);
    if type_id == AXUIElementGetTypeID() {
        let elem = child as AXUIElementRef;
        let attrs = CFDictionaryGetValue(result, child.cast()) as CFTypeRef;
        let attrs_dict = is_dict(attrs).then_some(attrs as CFDictionaryRef);
        return (Some(elem), attrs_dict);
    }
    if type_id == dict_type_id() {
        let child_dict = child as CFDictionaryRef;
        if is_node_dict(child) {
            return (None, Some(child_dict));
        }
        if let Some(nested) = wrapper_value(child_dict) {
            if is_node_dict(nested) {
                return (None, Some(nested as CFDictionaryRef));
            }
            if CFGetTypeID(nested) == AXUIElementGetTypeID() {
                let elem = nested as AXUIElementRef;
                let attrs = CFDictionaryGetValue(result, nested.cast()) as CFTypeRef;
                let attrs_dict = is_dict(attrs).then_some(attrs as CFDictionaryRef);
                return (Some(elem), attrs_dict);
            }
        }
        return (None, Some(child_dict));
    }
    (None, None)
}

unsafe fn find_root_in_flat_map(
    result: CFDictionaryRef,
) -> Option<(AXUIElementRef, CFDictionaryRef)> {
    let count = CFDictionaryGetCount(result);
    if count <= 0 {
        return None;
    }
    let len = count as usize;
    let mut keys: Vec<*const c_void> = vec![std::ptr::null(); len];
    let mut values: Vec<*const c_void> = vec![std::ptr::null(); len];
    CFDictionaryGetKeysAndValues(result, keys.as_mut_ptr(), values.as_mut_ptr());

    let ax_type = AXUIElementGetTypeID();
    let arr_type = CFArray::<CFTypeRef>::type_id();
    let mut child_handles: HashSet<usize> = HashSet::new();
    for &val in &values {
        let val_ref = val as CFTypeRef;
        if !is_dict(val_ref) {
            continue;
        }
        let children_inner = dict_get_str(val_ref as CFDictionaryRef, "AXChildren");
        if !is_dict(children_inner) {
            continue;
        }
        let Some(arr_val) = wrapper_value(children_inner as CFDictionaryRef) else {
            continue;
        };
        if CFGetTypeID(arr_val) != arr_type {
            continue;
        }
        let arr = arr_val as CFArrayRef;
        for index in 0..CFArrayGetCount(arr) {
            let child = CFArrayGetValueAtIndex(arr, index) as CFTypeRef;
            if !child.is_null() && CFGetTypeID(child) == ax_type {
                child_handles.insert(child as usize);
            }
        }
    }

    for index in 0..len {
        let key = keys[index] as CFTypeRef;
        let val = values[index] as CFTypeRef;
        if !key.is_null()
            && CFGetTypeID(key) == ax_type
            && is_node_dict(val)
            && !child_handles.contains(&(key as usize))
        {
            return Some((key as AXUIElementRef, val as CFDictionaryRef));
        }
    }
    None
}

unsafe fn resolve_title_element_text(
    result: CFDictionaryRef,
    node: CFDictionaryRef,
) -> (Option<String>, bool) {
    let Some(label) = node_attr(node, "AXTitleUIElement") else {
        return (None, false);
    };
    let label_dict = if CFGetTypeID(label) == AXUIElementGetTypeID() {
        let mapped = CFDictionaryGetValue(result, label.cast()) as CFTypeRef;
        let Some(dict) = is_dict(mapped).then_some(mapped as CFDictionaryRef) else {
            return (None, true);
        };
        dict
    } else if is_dict(label) {
        label as CFDictionaryRef
    } else {
        return (None, false);
    };
    let value = node_attr(label_dict, "AXValue").and_then(|v| string_value(v));
    let title = node_attr(label_dict, "AXTitle").and_then(|v| string_value(v));
    (value.filter(|v| !v.trim().is_empty()).or(title), false)
}

/// Parse a `CFDictionaryRef` produced by `AXUIElementCopyHierarchy` into an
/// owned [`HierarchySnapshot`] arena.
///
/// # Safety
///
/// `result` must be a valid `CFDictionaryRef` and `root` (if non-null) a valid
/// `AXUIElementRef`.
pub(crate) unsafe fn parse_hierarchy_dict(
    result: CFDictionaryRef,
    root: AXUIElementRef,
) -> Result<HierarchySnapshot, CopyHierarchyError> {
    if result.is_null() || CFDictionaryGetCount(result) <= 0 {
        return Err(CopyHierarchyError::Empty);
    }

    let (root_elem, root_dict) = if !root.is_null() {
        let exact = CFDictionaryGetValue(result, root.cast()) as CFTypeRef;
        if is_node_dict(exact) {
            (Some(root), exact as CFDictionaryRef)
        } else if is_node_dict(result as CFTypeRef) {
            (Some(root), result)
        } else if let Some((found_elem, found_dict)) = find_root_in_flat_map(result) {
            (Some(found_elem), found_dict)
        } else {
            return Err(CopyHierarchyError::MissingRoot);
        }
    } else if is_node_dict(result as CFTypeRef) {
        (None, result)
    } else if let Some((found_elem, found_dict)) = find_root_in_flat_map(result) {
        (Some(found_elem), found_dict)
    } else {
        return Err(CopyHierarchyError::MissingRoot);
    };

    let mut builder = HierarchyBuilder {
        result,
        nodes: Vec::new(),
        ancestors: HashSet::new(),
        unsafe_incomplete: false,
        any_bounded_subset: false,
        has_unhandled_children: false,
    };
    builder.walk(root_dict, root_elem, 0, true);

    if builder.nodes.is_empty() {
        return Err(CopyHierarchyError::Empty);
    }
    if builder.unsafe_incomplete {
        return Err(CopyHierarchyError::Incomplete);
    }
    if is_incomplete_flag(result) && !builder.any_bounded_subset {
        return Err(CopyHierarchyError::Incomplete);
    }
    Ok(HierarchySnapshot {
        nodes: builder.nodes,
        has_unhandled_children: builder.has_unhandled_children,
    })
}

struct HierarchyBuilder {
    result: CFDictionaryRef,
    nodes: Vec<HierarchyNode>,
    ancestors: HashSet<usize>,
    unsafe_incomplete: bool,
    any_bounded_subset: bool,
    has_unhandled_children: bool,
}

impl HierarchyBuilder {
    unsafe fn walk(
        &mut self,
        node_dict: CFDictionaryRef,
        element: Option<AXUIElementRef>,
        depth: usize,
        is_root: bool,
    ) -> Option<usize> {
        if depth > MAX_RAW_HIERARCHY_DEPTH {
            self.unsafe_incomplete = true;
            return None;
        }
        let cycle_key = element
            .map(|ptr| ptr as usize)
            .unwrap_or(node_dict as usize);
        if !self.ancestors.insert(cycle_key) {
            return None;
        }

        if !is_root && element.is_none() {
            self.has_unhandled_children = true;
        }
        let retained_element = element.filter(|ptr| !ptr.is_null()).inspect(|&ptr| {
            CFRetain(ptr as CFTypeRef);
        });

        let role = node_attr(node_dict, NodeAttr::Role.name())
            .and_then(|v| string_value(v))
            .unwrap_or_else(|| "AXUnknown".into());
        let title = node_attr(node_dict, NodeAttr::Title.name()).and_then(|v| string_value(v));
        let value =
            node_attr(node_dict, NodeAttr::Value.name()).and_then(|v| coerce_stringish_value(v));
        let placeholder =
            node_attr(node_dict, NodeAttr::PlaceholderValue.name()).and_then(|v| string_value(v));
        let subrole = node_attr(node_dict, NodeAttr::Subrole.name()).and_then(|v| string_value(v));
        let description =
            node_attr(node_dict, NodeAttr::Description.name()).and_then(|v| string_value(v));
        let identifier =
            node_attr(node_dict, NodeAttr::Identifier.name()).and_then(|v| string_value(v));
        let help = node_attr(node_dict, NodeAttr::Help.name()).and_then(|v| string_value(v));
        let enabled = node_attr(node_dict, NodeAttr::Enabled.name()).and_then(|v| bool_value(v));
        let selected = node_attr(node_dict, NodeAttr::Selected.name()).and_then(|v| bool_value(v));
        let frame = screen_rect_from_values(
            node_attr(node_dict, NodeAttr::Position.name()),
            node_attr(node_dict, NodeAttr::Size.name()),
        );
        let value_description =
            node_attr(node_dict, NodeAttr::ValueDescription.name()).and_then(|v| string_value(v));
        let min_value =
            node_attr(node_dict, NodeAttr::MinValue.name()).and_then(|v| number_value(v));
        let max_value =
            node_attr(node_dict, NodeAttr::MaxValue.name()).and_then(|v| number_value(v));
        let url = node_attr(node_dict, NodeAttr::Url.name()).and_then(|v| url_value(v));
        let (title_element_text, has_unresolved_title_element) =
            resolve_title_element_text(self.result, node_dict);

        let idx = self.nodes.len();
        self.nodes.push(HierarchyNode {
            element: retained_element,
            role,
            title,
            value,
            placeholder,
            subrole,
            description,
            identifier,
            help,
            enabled,
            selected,
            frame,
            value_description,
            min_value,
            max_value,
            url,
            title_element_text,
            has_unresolved_title_element,
            children: Vec::new(),
            omitted_children: 0,
        });

        let children_inner = dict_get_str(node_dict, NodeAttr::Children.name());
        if is_dict(children_inner) {
            let children_wrapper = children_inner as CFDictionaryRef;
            if wrapper_has_fatal_error(children_wrapper) {
                self.unsafe_incomplete = true;
            }
            if let Some(arr_val) = wrapper_value(children_wrapper) {
                if CFGetTypeID(arr_val) == CFArray::<CFTypeRef>::type_id() {
                    let arr = arr_val as CFArrayRef;
                    let alen = CFArrayGetCount(arr).max(0) as usize;
                    let reported_count = wrapper_count(children_wrapper).unwrap_or(alen);
                    let omitted = reported_count.saturating_sub(alen);
                    let bounded_subset = omitted > 0;
                    if bounded_subset {
                        self.nodes[idx].omitted_children = omitted;
                        self.any_bounded_subset = true;
                    }
                    if !bounded_subset
                        && (is_incomplete_flag(node_dict) || is_incomplete_flag(children_wrapper))
                    {
                        self.unsafe_incomplete = true;
                    }

                    let mut child_indices = Vec::with_capacity(alen);
                    for pos in 0..alen {
                        let raw_child = CFArrayGetValueAtIndex(arr, pos as isize) as CFTypeRef;
                        let (child_elem, child_dict) = resolve_child_entry(self.result, raw_child);
                        let Some(child_dict) = child_dict else {
                            self.unsafe_incomplete = true;
                            continue;
                        };
                        if !is_node_dict(child_dict as CFTypeRef) {
                            let _ = is_incomplete_sentinel(child_dict);
                            self.unsafe_incomplete = true;
                            continue;
                        }
                        if let Some(child_idx) = self.walk(child_dict, child_elem, depth + 1, false)
                        {
                            child_indices.push(child_idx);
                        }
                    }
                    self.nodes[idx].children = child_indices;
                } else {
                    self.unsafe_incomplete = true;
                }
            } else if is_incomplete_flag(node_dict)
                || is_incomplete_flag(children_wrapper)
                || wrapper_count(children_wrapper).is_some_and(|count| count > 0)
            {
                self.unsafe_incomplete = true;
            }
        } else if !children_inner.is_null() || is_incomplete_flag(node_dict) {
            self.unsafe_incomplete = true;
        }

        self.ancestors.remove(&cycle_key);
        Some(idx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ax::bindings::{
        kAXValueCGPointType, kAXValueCGSizeType, AXUIElementCreateApplication, AXValueCreate,
    };
    use core_foundation::base::CFType;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::url::CFURL;

    fn wrapped(val: CFType) -> CFDictionary<CFString, CFType> {
        let key = unsafe { CFString::wrap_under_get_rule(spi().result_value_key.as_ptr()) };
        CFDictionary::from_CFType_pairs(&[(key, val)])
    }

    fn wrapped_children(
        children: &[CFType],
        reported_count: Option<i64>,
    ) -> CFDictionary<CFString, CFType> {
        let arr = CFArray::from_CFTypes(children);
        let val_key = unsafe { CFString::wrap_under_get_rule(spi().result_value_key.as_ptr()) };
        let mut pairs = vec![(val_key, arr.as_CFType())];
        if let Some(count) = reported_count {
            let cnt_key = unsafe { CFString::wrap_under_get_rule(spi().result_count_key.as_ptr()) };
            pairs.push((cnt_key, CFNumber::from(count).as_CFType()));
        }
        CFDictionary::from_CFType_pairs(&pairs)
    }

    fn node_dict(
        entries: Vec<(&str, CFDictionary<CFString, CFType>)>,
    ) -> CFDictionary<CFString, CFType> {
        let pairs: Vec<(CFString, CFType)> = entries
            .into_iter()
            .map(|(k, v)| (CFString::new(k), v.as_CFType()))
            .collect();
        CFDictionary::from_CFType_pairs(&pairs)
    }

    fn make_ax_point(x: f64, y: f64) -> CFType {
        let pt = [x, y];
        let raw = unsafe { AXValueCreate(kAXValueCGPointType, pt.as_ptr().cast()) };
        assert!(!raw.is_null());
        unsafe { CFType::wrap_under_create_rule(raw as CFTypeRef) }
    }

    fn make_ax_size(w: f64, h: f64) -> CFType {
        let sz = [w, h];
        let raw = unsafe { AXValueCreate(kAXValueCGSizeType, sz.as_ptr().cast()) };
        assert!(!raw.is_null());
        unsafe { CFType::wrap_under_create_rule(raw as CFTypeRef) }
    }

    #[test]
    fn dlsym_resolves_copy_hierarchy_and_runtime_option_keys() {
        let resolved = spi();
        assert!(
            resolved.copy_hierarchy.is_some(),
            "AXUIElementCopyHierarchy should resolve from ApplicationServices on macOS"
        );
        let max_array = unsafe { resolved.max_array_count_key.as_str_owned() };
        let truncate = unsafe { resolved.truncate_strings_key.as_str_owned() };
        let skip_inspection = unsafe { resolved.skip_inspection_key.as_str_owned() };
        let array_attrs = unsafe { resolved.array_attributes_key.as_str_owned() };
        let max_depth = unsafe { resolved.max_depth_key.as_str_owned() };
        let result_val = unsafe { resolved.result_value_key.as_str_owned() };
        let result_cnt = unsafe { resolved.result_count_key.as_str_owned() };
        let incomplete = unsafe { resolved.incomplete_result_key.as_str_owned() };
        let result_err = unsafe { resolved.result_error_key.as_str_owned() };
        // Must resolve runtime CFStringRef values, never the C symbol names.
        assert_ne!(max_array, "AXCopyHierarchyMaxArrayCount");
        assert_ne!(max_array, "kAXUIElementCopyHierarchyMaxArrayCountKey");
        assert_eq!(max_array, "AXCHMAC");
        assert_eq!(truncate, "AXTRUNC");
        assert_eq!(skip_inspection, "AXCHSIA");
        assert_eq!(array_attrs, "AXCHAA");
        assert_eq!(max_depth, "AXCHMD");
        assert_eq!(result_val, "value");
        assert_eq!(result_cnt, "count");
        assert_eq!(incomplete, "incmplt");
        assert_eq!(result_err, "error");
    }

    #[test]
    fn build_options_dict_sets_array_cap_array_attributes_and_empty_skip_list() {
        let opts = CopyHierarchyOptions::for_budget(
            250,
            Some(std::time::Duration::from_millis(1000)),
            2.0,
        );
        assert_eq!(opts.max_array_count, DEFAULT_MAX_ARRAY_COUNT);
        assert!((opts.timeout_seconds - 0.6).abs() < 0.01);

        let tight =
            CopyHierarchyOptions::for_budget(25, Some(std::time::Duration::from_millis(100)), 2.0);
        assert_eq!(tight.max_array_count, 25);
        assert!(tight.timeout_seconds <= 0.101);

        let dict = unsafe { build_hierarchy_options(opts) };
        let s = spi();
        unsafe {
            let max_val =
                CFDictionaryGetValue(dict.0, s.max_array_count_key.as_ptr().cast()) as CFTypeRef;
            assert_eq!(number_value(max_val), Some(DEFAULT_MAX_ARRAY_COUNT as f64));

            let trunc_val =
                CFDictionaryGetValue(dict.0, s.truncate_strings_key.as_ptr().cast()) as CFTypeRef;
            assert_eq!(bool_value(trunc_val), Some(true));

            let skip_val =
                CFDictionaryGetValue(dict.0, s.skip_inspection_key.as_ptr().cast()) as CFTypeRef;
            assert!(!skip_val.is_null());
            assert_eq!(CFArrayGetCount(skip_val as CFArrayRef), 0);

            let arr_val =
                CFDictionaryGetValue(dict.0, s.array_attributes_key.as_ptr().cast()) as CFTypeRef;
            assert!(!arr_val.is_null());
            assert_eq!(CFArrayGetCount(arr_val as CFArrayRef), 4);
        }
    }

    #[test]
    fn parse_nested_dict_extracts_attributes_bounds_and_omitted_children_count() {
        let url = CFURL::from_path("/docs/guide", false).unwrap();
        let link_child = node_dict(vec![
            ("AXRole", wrapped(CFString::new("AXLink").as_CFType())),
            ("AXTitle", wrapped(CFString::new("Open Guide").as_CFType())),
            ("AXURL", wrapped(url.as_CFType())),
            ("AXEnabled", wrapped(CFBoolean::true_value().as_CFType())),
            ("AXPosition", wrapped(make_ax_point(12.0, 24.0))),
            ("AXSize", wrapped(make_ax_size(120.0, 32.0))),
        ]);
        let root_node = node_dict(vec![
            ("AXRole", wrapped(CFString::new("AXWindow").as_CFType())),
            ("AXTitle", wrapped(CFString::new("Player").as_CFType())),
            (
                "AXChildren",
                wrapped_children(&[link_child.as_CFType()], Some(250)),
            ),
        ]);

        let snapshot =
            unsafe { parse_hierarchy_dict(root_node.as_concrete_TypeRef(), std::ptr::null_mut()) }
                .expect("nested dict parses");
        assert_eq!(snapshot.nodes.len(), 2);
        assert!(snapshot.has_unhandled_children);
        assert_eq!(snapshot.nodes[0].role, "AXWindow");
        assert_eq!(snapshot.nodes[0].title.as_deref(), Some("Player"));
        assert_eq!(snapshot.nodes[0].omitted_children, 249);
        assert_eq!(snapshot.nodes[0].children, vec![1]);

        assert_eq!(snapshot.nodes[1].role, "AXLink");
        assert_eq!(snapshot.nodes[1].title.as_deref(), Some("Open Guide"));
        assert_eq!(snapshot.nodes[1].url.as_deref(), Some("file:///docs/guide"));
        assert_eq!(snapshot.nodes[1].enabled, Some(true));
        assert_eq!(snapshot.nodes[1].frame, Some([12.0, 24.0, 120.0, 32.0]));
    }

    #[test]
    fn flat_map_resolves_live_handles_and_title_ui_element_without_extra_ipc() {
        let root_handle = unsafe { AXUIElementCreateApplication(1001) };
        let toggle_handle = unsafe { AXUIElementCreateApplication(1002) };
        let label_handle = unsafe { AXUIElementCreateApplication(1003) };
        assert!(!root_handle.is_null() && !toggle_handle.is_null() && !label_handle.is_null());

        let label_dict = node_dict(vec![
            ("AXRole", wrapped(CFString::new("AXStaticText").as_CFType())),
            (
                "AXValue",
                wrapped(CFString::new("Launch at login").as_CFType()),
            ),
        ]);
        let toggle_dict = node_dict(vec![
            ("AXRole", wrapped(CFString::new("AXCheckBox").as_CFType())),
            ("AXValue", wrapped(CFNumber::from(1).as_CFType())),
            (
                "AXTitleUIElement",
                wrapped(unsafe { CFType::wrap_under_get_rule(label_handle as CFTypeRef) }),
            ),
        ]);
        let root_dict = node_dict(vec![
            ("AXRole", wrapped(CFString::new("AXWindow").as_CFType())),
            (
                "AXChildren",
                wrapped_children(
                    &[
                        unsafe { CFType::wrap_under_get_rule(toggle_handle as CFTypeRef) },
                        unsafe { CFType::wrap_under_get_rule(label_handle as CFTypeRef) },
                    ],
                    Some(2),
                ),
            ),
        ]);

        let flat = CFDictionary::from_CFType_pairs(&[
            (
                unsafe { CFType::wrap_under_get_rule(root_handle as CFTypeRef) },
                root_dict.as_CFType(),
            ),
            (
                unsafe { CFType::wrap_under_get_rule(toggle_handle as CFTypeRef) },
                toggle_dict.as_CFType(),
            ),
            (
                unsafe { CFType::wrap_under_get_rule(label_handle as CFTypeRef) },
                label_dict.as_CFType(),
            ),
        ]);

        let snapshot = unsafe {
            copy_hierarchy_with_invoker(
                root_handle,
                CopyHierarchyOptions::for_budget(50, None, 2.0),
                |_elem, _attrs, _opts| {
                    CFRetain(flat.as_CFTypeRef());
                    (kAXErrorSuccess, flat.as_concrete_TypeRef())
                },
            )
        }
        .expect("flat map succeeds with live handles");

        assert!(!snapshot.has_unhandled_children);
        assert_eq!(snapshot.nodes.len(), 3);
        assert_eq!(snapshot.nodes[0].element, Some(root_handle));
        assert_eq!(snapshot.nodes[1].element, Some(toggle_handle));
        assert_eq!(
            snapshot.nodes[1].title_element_text.as_deref(),
            Some("Launch at login")
        );
        assert_eq!(
            snapshot.nodes[1]
                .value
                .as_ref()
                .map(|v| v.state_value.as_str()),
            Some("1")
        );

        drop(snapshot);
        unsafe {
            CFRelease(root_handle as CFTypeRef);
            CFRelease(toggle_handle as CFTypeRef);
            CFRelease(label_handle as CFTypeRef);
        }
    }

    #[test]
    fn busy_25204_empty_and_unexplained_incomplete_trigger_clean_fallback_errors() {
        let root_handle = unsafe { AXUIElementCreateApplication(1004) };
        let opts = CopyHierarchyOptions::for_budget(100, None, 2.0);

        let busy = unsafe {
            copy_hierarchy_with_invoker(root_handle, opts, |_, _, _| {
                (kAXErrorCannotComplete, std::ptr::null())
            })
        };
        assert_eq!(busy.unwrap_err(), CopyHierarchyError::Busy);

        let empty = unsafe {
            copy_hierarchy_with_invoker(root_handle, opts, |_, _, _| {
                (kAXErrorSuccess, std::ptr::null())
            })
        };
        assert_eq!(empty.unwrap_err(), CopyHierarchyError::Empty);

        let incmplt_key =
            unsafe { CFString::wrap_under_get_rule(spi().incomplete_result_key.as_ptr()) };
        let sentinel = CFDictionary::from_CFType_pairs(&[(
            incmplt_key.clone(),
            CFBoolean::true_value().as_CFType(),
        )]);
        let root_with_incomplete_child = node_dict(vec![
            ("AXRole", wrapped(CFString::new("AXWindow").as_CFType())),
            (
                "AXChildren",
                wrapped_children(&[sentinel.as_CFType()], Some(1)),
            ),
        ]);
        let incomplete = unsafe {
            parse_hierarchy_dict(
                root_with_incomplete_child.as_concrete_TypeRef(),
                root_handle,
            )
        };
        assert_eq!(incomplete.unwrap_err(), CopyHierarchyError::Incomplete);

        let err_key = unsafe { CFString::wrap_under_get_rule(spi().result_error_key.as_ptr()) };
        let err_children = CFDictionary::from_CFType_pairs(&[(
            err_key,
            CFNumber::from(kAXErrorCannotComplete).as_CFType(),
        )]);
        let root_with_err_children = node_dict(vec![
            ("AXRole", wrapped(CFString::new("AXWindow").as_CFType())),
            ("AXChildren", err_children),
        ]);
        let err_parsed = unsafe {
            parse_hierarchy_dict(root_with_err_children.as_concrete_TypeRef(), root_handle)
        };
        assert_eq!(err_parsed.unwrap_err(), CopyHierarchyError::Incomplete);

        let cnt_key = unsafe { CFString::wrap_under_get_rule(spi().result_count_key.as_ptr()) };
        let count_only_children =
            CFDictionary::from_CFType_pairs(&[(cnt_key, CFNumber::from(3_i64).as_CFType())]);
        let root_with_missing_children_value = node_dict(vec![
            ("AXRole", wrapped(CFString::new("AXWindow").as_CFType())),
            ("AXChildren", count_only_children),
        ]);
        let missing_val_parsed = unsafe {
            parse_hierarchy_dict(
                root_with_missing_children_value.as_concrete_TypeRef(),
                root_handle,
            )
        };
        assert_eq!(
            missing_val_parsed.unwrap_err(),
            CopyHierarchyError::Incomplete
        );

        let root_with_non_array_children = node_dict(vec![
            ("AXRole", wrapped(CFString::new("AXWindow").as_CFType())),
            (
                "AXChildren",
                wrapped(CFString::new("unexpected").as_CFType()),
            ),
        ]);
        let non_array_parsed = unsafe {
            parse_hierarchy_dict(
                root_with_non_array_children.as_concrete_TypeRef(),
                root_handle,
            )
        };
        assert_eq!(
            non_array_parsed.unwrap_err(),
            CopyHierarchyError::Incomplete
        );

        unsafe { CFRelease(root_handle as CFTypeRef) };
    }
}
