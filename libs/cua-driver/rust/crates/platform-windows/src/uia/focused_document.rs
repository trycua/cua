// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Conservative text insertion for the exact currently focused UIA Document.
//!
//! This is a capability probe for no-element foreground typing. It never
//! activates a window or selects a target. Before the write, every failed
//! predicate leaves the existing input route available. Once SetValue starts,
//! failures are unverifiable and must not be retried through another route.

use std::sync::{
    atomic::{AtomicBool, AtomicU8, Ordering},
    Arc,
};

use windows::core::Interface;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Accessibility::{
    IUIAutomationElement, IUIAutomationTextPattern, SupportedTextSelection_Single,
    TextPatternRangeEndpoint_End, TextPatternRangeEndpoint_Start, TextUnit_Character,
    UIA_DocumentControlTypeId, UIA_TextPatternId, UIA_ValuePatternId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetForegroundWindow, IsWindow, GA_ROOT,
};

use super::windows_enum::{run_focused_document_uia, UiaDeadlineError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FocusedDocumentTypeOutcome {
    NotApplicable,
    Unanswered,
    Confirmed,
    Unknown(&'static str),
}

const MAX_TYPED_DOCUMENT_UNITS: i32 = 1 << 20;

static PENDING_WRITE: AtomicBool = AtomicBool::new(false);

pub(crate) fn try_type_focused_document_append(
    target_hwnd: u64,
    expected_pid: Option<u32>,
    text: &str,
) -> FocusedDocumentTypeOutcome {
    if text.is_empty() {
        return FocusedDocumentTypeOutcome::NotApplicable;
    }

    let text = text.to_owned();
    let state = Arc::new(AtomicU8::new(0));
    let worker_state = Arc::clone(&state);
    match run_focused_document_uia(target_hwnd, move |cancelled| {
        let outcome = try_type_focused_document_append_unbounded(
            target_hwnd,
            expected_pid,
            &text,
            &cancelled,
            &worker_state,
        );
        PENDING_WRITE.store(false, Ordering::Release);
        outcome
    }) {
        Ok(outcome) => outcome,
        Err((error, probe_is_for_target)) => focused_document_worker_error(
            error,
            state
                .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire)
                .unwrap_or_else(|state| state),
            PENDING_WRITE.load(Ordering::Acquire),
            probe_is_for_target,
        ),
    }
}

fn try_type_focused_document_append_unbounded(
    target_hwnd: u64,
    expected_pid: Option<u32>,
    text: &str,
    cancelled: &AtomicBool,
    state: &AtomicU8,
) -> FocusedDocumentTypeOutcome {
    use windows::core::BSTR;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationValuePattern,
    };

    let thread_id = unsafe { GetCurrentThreadId() };
    let coinit = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if coinit.is_err() {
        return focused_document_not_applicable(thread_id, Some(coinit.0), "co_initialize_failed");
    }
    // Declared before UIA interfaces so they drop before CoUninitialize.
    let _com = ComApartment;
    if cancelled.load(Ordering::Acquire) {
        return focused_document_not_applicable(
            thread_id,
            Some(coinit.0),
            "cancelled_before_probe",
        );
    }

    let not_applicable = |stage| focused_document_not_applicable(thread_id, Some(coinit.0), stage);
    let outcome = (|| {
        let target = HWND(target_hwnd as *mut _);
        if !exact_foreground_target(target, expected_pid) {
            return not_applicable("target_not_exact_foreground");
        }
        let Some(target_pid) = crate::win32::windows::window_owner_pid(target_hwnd) else {
            return not_applicable("target_pid_unavailable");
        };
        if expected_pid.is_some_and(|pid| pid != target_pid) {
            return not_applicable("target_pid_mismatch");
        }

        let Ok(uia) = (unsafe {
            CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
        }) else {
            return not_applicable("uia_create_failed");
        };
        let Ok(focused) = (unsafe { uia.GetFocusedElement() }) else {
            return not_applicable("focused_element_unavailable");
        };
        if !focused_document_matches_target(&focused, target, target_pid) {
            return not_applicable("focused_element_not_exact_document");
        }

        let Ok(value_pattern) = (unsafe { focused.GetCurrentPattern(UIA_ValuePatternId) }) else {
            return not_applicable("value_pattern_unavailable");
        };
        let Ok(value_pattern) = value_pattern.cast::<IUIAutomationValuePattern>() else {
            return not_applicable("value_pattern_cast_failed");
        };
        let Ok(initial_read_only) = (unsafe { value_pattern.CurrentIsReadOnly() }) else {
            return not_applicable("value_read_only_state_unavailable");
        };
        let Ok(text_pattern) = (unsafe { focused.GetCurrentPattern(UIA_TextPatternId) }) else {
            return not_applicable("text_pattern_unavailable");
        };
        let Ok(text_pattern) = text_pattern.cast::<IUIAutomationTextPattern>() else {
            return not_applicable("text_pattern_cast_failed");
        };
        let probed = unsafe { text_pattern.DocumentRange() }
            .and_then(|range| unsafe { range.GetText(MAX_TYPED_DOCUMENT_UNITS + 1) });
        if !probed.is_ok_and(|text| within_size_cap(text.len())) {
            return not_applicable("document_over_size_cap");
        }
        let Ok(initial_value) = (unsafe { value_pattern.CurrentValue() }) else {
            return not_applicable("value_unavailable");
        };
        let initial_value = initial_value.to_string();
        let single_text_selection = unsafe { text_pattern.SupportedTextSelection() }
            .is_ok_and(|selection| selection == SupportedTextSelection_Single);
        let document_matches = unsafe { text_pattern.DocumentRange() }
            .and_then(|range| unsafe { range.GetText(-1) })
            .is_ok_and(|value| value == initial_value);
        let read_selection = || -> Option<(String, String)> {
            let selection = unsafe { text_pattern.GetSelection() }
                .ok()
                .filter(|selections| unsafe { selections.Length() }.ok() == Some(1))
                .and_then(|selections| unsafe { selections.GetElement(0) }.ok())?;
            let before = unsafe { text_pattern.DocumentRange() }
                .and_then(|document| unsafe { document.Clone() })
                .ok()?;
            unsafe {
                before.MoveEndpointByRange(
                    TextPatternRangeEndpoint_End,
                    &selection,
                    TextPatternRangeEndpoint_Start,
                )
            }
            .ok()?;
            let prefix = unsafe { before.GetText(-1) }.ok()?.to_string();
            let selected = unsafe { selection.GetText(-1) }.ok()?.to_string();
            Some((prefix, selected))
        };
        // SetValue rewrites the whole document as plain text. Only a control
        // that cannot hold formatting may have existing text rewritten.
        if !initial_value.is_empty()
            && !unsafe { focused.CurrentClassName() }
                .is_ok_and(|class| is_plain_text_document_class(&class.to_string()))
        {
            return not_applicable("document_not_plain_text");
        }
        let probed_selection = read_selection();
        let mapped = probed_selection
            .as_ref()
            .and_then(|(prefix, selected)| split_at_selection(&initial_value, prefix, selected));
        if !focused_document_eligible(
            exact_foreground_target(target, Some(target_pid)),
            !initial_read_only.as_bool(),
            mapped.is_some(),
            single_text_selection,
            document_matches,
        ) {
            return not_applicable("initial_eligibility_not_met");
        }

        let Ok(focused_before_write) = (unsafe { uia.GetFocusedElement() }) else {
            return not_applicable("focused_element_changed_before_write");
        };
        if !exact_foreground_target(target, Some(target_pid))
            || !unsafe { uia.CompareElements(&focused, &focused_before_write) }
                .is_ok_and(|same| same.as_bool())
            || !focused_document_matches_target(&focused_before_write, target, target_pid)
        {
            return not_applicable("target_or_focus_changed_before_write");
        }
        let Ok(read_only_before_write) = (unsafe { value_pattern.CurrentIsReadOnly() }) else {
            return not_applicable("value_read_only_state_unavailable_before_write");
        };
        let Ok(value_before_write) = (unsafe { value_pattern.CurrentValue() }) else {
            return not_applicable("value_unavailable_before_write");
        };
        if read_only_before_write.as_bool() || value_before_write != initial_value {
            return not_applicable("value_changed_or_read_only_before_write");
        }
        if !unsafe { text_pattern.DocumentRange() }
            .and_then(|range| unsafe { range.GetText(-1) })
            .is_ok_and(|value| value == initial_value)
        {
            return not_applicable("document_changed_before_write");
        }
        if !same_selection(probed_selection.as_ref(), read_selection().as_ref()) {
            return not_applicable("selection_changed_before_write");
        }
        // If the UIA deadline fired during pre-write checks, do not start a
        // write after the caller has already returned an unknown result.
        PENDING_WRITE.store(true, Ordering::Release);
        if cancelled.load(Ordering::Acquire)
            || state
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return not_applicable("cancelled_before_write");
        }

        let Some((prefix, rest)) = mapped else {
            return not_applicable("selection_not_mapped");
        };
        let caret_text = format!("{prefix}{text}");
        let expected_value = format!("{caret_text}{rest}");
        let write_result = (|| -> Result<(), &'static str> {
            let value = BSTR::from(expected_value.as_str());
            unsafe { value_pattern.SetValue(&value) }
                .map_err(|_| "ValuePattern.SetValue failed after dispatch")?;
            let actual_value = unsafe { value_pattern.CurrentValue() }
                .map_err(|_| "ValuePattern read-back failed after dispatch")?;
            if !normalized_text_matches(&expected_value, &actual_value.to_string()) {
                return Err("ValuePattern read-back did not match after dispatch");
            }

            let document_range = unsafe { text_pattern.DocumentRange() }
                .map_err(|_| "TextPattern DocumentRange failed after dispatch")?;
            let range_from_start = |units: i32| {
                let range = unsafe { document_range.Clone() }
                    .map_err(|_| "TextPattern range clone failed after dispatch")?;
                unsafe {
                    range.MoveEndpointByRange(
                        TextPatternRangeEndpoint_End,
                        &document_range,
                        TextPatternRangeEndpoint_Start,
                    )
                }
                .map_err(|_| "TextPattern caret collapse failed after dispatch")?;
                unsafe {
                    range.MoveEndpointByUnit(
                        TextPatternRangeEndpoint_End,
                        TextUnit_Character,
                        units,
                    )
                }
                .map_err(|_| "TextPattern caret move failed after dispatch")?;
                Ok(range)
            };
            let caret_range = if rest.is_empty() {
                unsafe { document_range.Clone() }
                    .map_err(|_| "TextPattern range clone failed after dispatch")?
            } else {
                let units = search_caret_units(&caret_text, |units| {
                    let range = range_from_start(units)?;
                    unsafe { range.GetText(-1) }
                        .map(|text| text.to_vec())
                        .map_err(|_| "TextPattern caret read-back failed after dispatch")
                })?
                .ok_or("TextPattern caret did not land after the typed text")?;
                range_from_start(units)?
            };
            unsafe {
                caret_range.MoveEndpointByRange(
                    TextPatternRangeEndpoint_Start,
                    &caret_range,
                    TextPatternRangeEndpoint_End,
                )
            }
            .map_err(|_| "TextPattern caret collapse failed after dispatch")?;
            unsafe { caret_range.Select() }
                .map_err(|_| "TextPattern caret placement failed after dispatch")?;

            let selections = unsafe { text_pattern.GetSelection() }
                .map_err(|_| "TextPattern selection read-back failed after dispatch")?;
            if unsafe { selections.Length() }
                .map_err(|_| "TextPattern selection count failed after dispatch")?
                != 1
            {
                return Err("TextPattern did not report exactly one caret after dispatch");
            }
            let selection = unsafe { selections.GetElement(0) }
                .map_err(|_| "TextPattern caret read-back failed after dispatch")?;
            let collapsed = unsafe {
                selection.CompareEndpoints(
                    TextPatternRangeEndpoint_Start,
                    &selection,
                    TextPatternRangeEndpoint_End,
                )
            }
            .map_err(|_| "TextPattern caret comparison failed after dispatch")?;
            let fresh_document_range = unsafe { text_pattern.DocumentRange() }
                .map_err(|_| "TextPattern verification range failed after dispatch")?;
            let before_caret = unsafe { fresh_document_range.Clone() }
                .map_err(|_| "TextPattern range clone failed after dispatch")?;
            unsafe {
                before_caret.MoveEndpointByRange(
                    TextPatternRangeEndpoint_End,
                    &selection,
                    TextPatternRangeEndpoint_Start,
                )
            }
            .map_err(|_| "TextPattern caret range failed after dispatch")?;
            let before_text = unsafe { before_caret.GetText(-1) }
                .map_err(|_| "TextPattern caret text failed after dispatch")?;
            if collapsed != 0 || !normalized_text_matches(&caret_text, &before_text.to_string()) {
                return Err("TextPattern caret was not right after the typed text after dispatch");
            }
            let final_value = unsafe { value_pattern.CurrentValue() }
                .map_err(|_| "Final ValuePattern read-back failed after dispatch")?;
            if !normalized_text_matches(&expected_value, &final_value.to_string()) {
                return Err("ValuePattern changed during caret placement");
            }
            if !exact_foreground_target(target, Some(target_pid)) {
                return Err("Foreground identity changed after dispatch");
            }
            let focused_after = unsafe { uia.GetFocusedElement() }
                .map_err(|_| "Focused element read-back failed after dispatch")?;
            let same_element = unsafe { uia.CompareElements(&focused, &focused_after) }
                .map_err(|_| "Focused element identity comparison failed after dispatch")?;
            if !same_element.as_bool()
                || !focused_document_matches_target(&focused_after, target, target_pid)
            {
                return Err("Focused Document target changed after dispatch");
            }
            Ok(())
        })();
        classify_focused_document_write(true, write_result)
    })();

    outcome
}

struct ComApartment;

impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe { windows::Win32::System::Com::CoUninitialize() };
    }
}

fn focused_document_not_applicable(
    thread_id: u32,
    coinit_hresult: Option<i32>,
    stage: &'static str,
) -> FocusedDocumentTypeOutcome {
    tracing::debug!(
        target: "focused_document_type",
        thread_id,
        coinit_hresult = ?coinit_hresult.map(|hr| format!("0x{:08X}", hr as u32)),
        stage,
        "focused UIA type path not applicable"
    );
    FocusedDocumentTypeOutcome::NotApplicable
}

fn focused_document_matches_target(
    element: &IUIAutomationElement,
    target: HWND,
    target_pid: u32,
) -> bool {
    if unsafe { element.CurrentProcessId() }.ok() != Some(target_pid as i32)
        || !unsafe { element.CurrentControlType() }
            .is_ok_and(|control_type| control_type.0 == UIA_DocumentControlTypeId.0)
        || !unsafe { element.CurrentIsEnabled() }.is_ok_and(|enabled| enabled.as_bool())
        || !unsafe { element.CurrentHasKeyboardFocus() }.is_ok_and(|focused| focused.as_bool())
    {
        return false;
    }
    let Ok(element_hwnd) = (unsafe { element.CurrentNativeWindowHandle() }) else {
        return false;
    };
    !element_hwnd.0.is_null()
        && crate::win32::windows::window_owner_pid(element_hwnd.0 as usize as u64)
            == Some(target_pid)
        && unsafe { GetAncestor(element_hwnd, GA_ROOT) } == target
}

fn exact_foreground_target(target: HWND, expected_pid: Option<u32>) -> bool {
    !target.0.is_null()
        && unsafe { IsWindow(Some(target)) }.as_bool()
        && unsafe { GetForegroundWindow() } == target
        && crate::win32::windows::window_owner_pid(target.0 as usize as u64)
            .is_some_and(|pid| expected_pid.is_none_or(|expected| expected == pid))
}

fn focused_document_eligible(
    exact_target: bool,
    writable_value: bool,
    selection_mapped: bool,
    single_text_selection: bool,
    document_matches: bool,
) -> bool {
    exact_target && writable_value && single_text_selection && selection_mapped && document_matches
}

fn is_plain_text_document_class(class: &str) -> bool {
    class == "RichEditD2DPT"
}

/// Finds how many provider character units from the document start reach
/// the end of `expected`. Providers differ in what one unit covers (UTF-16
/// units, scalar values, graphemes, a CRLF pair), so the count is searched
/// rather than computed: a read shorter than `expected` is a prefix of it,
/// and a longer one runs past it. Reads stay UTF-16 so a read that ends
/// inside a surrogate pair still compares as a prefix.
fn search_caret_units<E>(
    expected: &str,
    mut read: impl FnMut(i32) -> Result<Vec<u16>, E>,
) -> Result<Option<i32>, E> {
    const CR: u16 = b'\r' as u16;
    const LF: u16 = b'\n' as u16;
    let expected = normalize_line_ending_units(&expected.encode_utf16().collect::<Vec<_>>());
    let newlines = expected.iter().filter(|&&unit| unit == LF).count();
    let mut low = 0i32;
    let mut high = (expected.len() + newlines) as i32;
    while low <= high {
        let units = low + (high - low) / 2;
        let raw = read(units)?;
        let reached = normalize_line_ending_units(&raw);
        if reached == expected {
            // A provider that stores CRLF as two units would otherwise leave
            // the caret between them.
            if raw.last() == Some(&CR)
                && read(units + 1)?
                    .strip_prefix(raw.as_slice())
                    .is_some_and(|next| next.first() == Some(&LF))
            {
                return Ok(Some(units + 1));
            }
            return Ok(Some(units));
        }
        if reached.len() < expected.len() && expected.starts_with(&reached) {
            low = units + 1;
        } else {
            high = units - 1;
        }
    }
    Ok(None)
}

fn normalize_line_ending_units(units: &[u16]) -> Vec<u16> {
    const CR: u16 = b'\r' as u16;
    const LF: u16 = b'\n' as u16;
    let mut normalized = Vec::with_capacity(units.len());
    let mut iter = units.iter().copied().peekable();
    while let Some(unit) = iter.next() {
        if unit == CR {
            if iter.peek() == Some(&LF) {
                iter.next();
            }
            normalized.push(LF);
        } else {
            normalized.push(unit);
        }
    }
    normalized
}

fn within_size_cap(probed_units: usize) -> bool {
    probed_units <= MAX_TYPED_DOCUMENT_UNITS as usize
}

fn same_selection(probed: Option<&(String, String)>, now: Option<&(String, String)>) -> bool {
    probed.is_some() && probed == now
}

fn split_at_selection(value: &str, prefix: &str, selected: &str) -> Option<(String, String)> {
    let rest = value.strip_prefix(prefix)?.strip_prefix(selected)?;
    Some((prefix.to_owned(), rest.to_owned()))
}

fn classify_focused_document_write(
    set_value_attempted: bool,
    result: Result<(), &'static str>,
) -> FocusedDocumentTypeOutcome {
    if !set_value_attempted {
        return FocusedDocumentTypeOutcome::NotApplicable;
    }
    match result {
        Ok(()) => FocusedDocumentTypeOutcome::Confirmed,
        Err(stage) => FocusedDocumentTypeOutcome::Unknown(stage),
    }
}

fn normalize_document_line_endings(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn normalized_text_matches(expected: &str, actual: &str) -> bool {
    normalize_document_line_endings(expected) == normalize_document_line_endings(actual)
}

fn focused_document_worker_error(
    error: UiaDeadlineError,
    state: u8,
    pending_write: bool,
    probe_is_for_target: bool,
) -> FocusedDocumentTypeOutcome {
    if pending_write {
        return FocusedDocumentTypeOutcome::Unknown("focused UIA write is still in flight");
    }
    if state == 0 {
        return match error {
            UiaDeadlineError::Timeout => FocusedDocumentTypeOutcome::Unanswered,
            UiaDeadlineError::Busy if probe_is_for_target => FocusedDocumentTypeOutcome::Unanswered,
            UiaDeadlineError::Busy | UiaDeadlineError::Unavailable => {
                FocusedDocumentTypeOutcome::NotApplicable
            }
        };
    }
    match error {
        UiaDeadlineError::Busy => FocusedDocumentTypeOutcome::NotApplicable,
        UiaDeadlineError::Timeout => {
            FocusedDocumentTypeOutcome::Unknown("focused UIA call timed out")
        }
        UiaDeadlineError::Unavailable => {
            FocusedDocumentTypeOutcome::Unknown("focused UIA worker ended without a result")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        classify_focused_document_write, focused_document_eligible, focused_document_worker_error,
        is_plain_text_document_class, normalize_document_line_endings, normalized_text_matches,
        same_selection, search_caret_units, split_at_selection, within_size_cap,
        FocusedDocumentTypeOutcome, MAX_TYPED_DOCUMENT_UNITS,
    };
    use crate::uia::windows_enum::UiaDeadlineError;

    #[test]
    fn focused_document_requires_exact_target_and_safe_value_selection() {
        assert!(focused_document_eligible(true, true, true, true, true));
        assert!(!focused_document_eligible(false, true, true, true, true));
        assert!(!focused_document_eligible(true, false, true, true, true));
        assert!(!focused_document_eligible(true, true, true, false, true));
        assert!(!focused_document_eligible(true, true, true, true, false));
        assert!(!focused_document_eligible(true, true, false, true, true));
        assert!(!focused_document_eligible(true, true, false, true, false));
        assert!(!focused_document_eligible(true, true, false, false, true));
        assert!(!focused_document_eligible(false, true, false, true, true));
        assert!(!focused_document_eligible(true, false, false, true, true));
    }

    #[test]
    fn the_size_probe_admits_the_cap_and_refuses_one_unit_more() {
        let cap = MAX_TYPED_DOCUMENT_UNITS as usize;
        assert!(within_size_cap(0));
        assert!(within_size_cap(cap));
        assert!(!within_size_cap(cap + 1));
    }

    #[test]
    fn a_selection_that_moved_before_the_write_sends_the_text_by_keys() {
        let world = ("hello ".to_owned(), "world".to_owned());
        let caret = ("hello world".to_owned(), String::new());
        assert!(same_selection(Some(&world), Some(&world.clone())));
        assert!(!same_selection(Some(&world), Some(&caret)));
        assert!(!same_selection(Some(&world), None));
        assert!(!same_selection(None, None));
    }

    fn provider(units: Vec<Vec<u16>>) -> impl FnMut(i32) -> Result<Vec<u16>, ()> {
        move |count| {
            Ok(units
                .iter()
                .take(count.max(0) as usize)
                .flatten()
                .copied()
                .collect())
        }
    }

    fn units(parts: &[&str]) -> Vec<Vec<u16>> {
        parts
            .iter()
            .map(|part| part.encode_utf16().collect())
            .collect()
    }

    #[test]
    fn the_caret_search_lands_after_the_text_whatever_a_provider_unit_covers() {
        let graphemes = units(&["a", "e\u{301}", "\r", "b", "t", "a", "i", "l"]);
        assert_eq!(
            search_caret_units("ae\u{301}\nb", provider(graphemes)),
            Ok(Some(4))
        );
        let scalars = units(&["x", "\u{1f642}", "y", "z"]);
        assert_eq!(
            search_caret_units("x\u{1f642}y", provider(scalars)),
            Ok(Some(3))
        );
        let utf16 = vec![
            vec![u16::from(b'a')],
            vec![0xD83D],
            vec![0xDE42],
            vec![u16::from(b'b')],
        ];
        assert_eq!(
            search_caret_units("a\u{1f642}", provider(utf16)),
            Ok(Some(3))
        );
        let crlf_pair = units(&["a", "\r\n", "b", "c"]);
        assert_eq!(search_caret_units("a\nb", provider(crlf_pair)), Ok(Some(3)));
        let crlf_units = units(&["a", "\r", "\n", "b"]);
        assert_eq!(search_caret_units("a\n", provider(crlf_units)), Ok(Some(3)));
        let lone_cr = units(&["a", "\r", "b"]);
        assert_eq!(search_caret_units("a\n", provider(lone_cr)), Ok(Some(2)));
        let other = units(&["a", "x", "c"]);
        assert_eq!(search_caret_units("ab", provider(other)), Ok(None));
    }

    #[test]
    fn only_a_plain_text_rich_edit_document_may_have_existing_text_rewritten() {
        assert!(is_plain_text_document_class("RichEditD2DPT"));
        assert!(!is_plain_text_document_class("RichEditD2D"));
        assert!(!is_plain_text_document_class("RICHEDIT50W"));
        assert!(!is_plain_text_document_class(""));
    }

    #[test]
    fn a_selection_maps_onto_the_value_only_when_prefix_selection_and_rest_rebuild_it() {
        assert_eq!(
            split_at_selection("line1\rab", "line1\rab", ""),
            Some(("line1\rab".to_owned(), String::new()))
        );
        assert_eq!(
            split_at_selection("hello world", "hello ", ""),
            Some(("hello ".to_owned(), "world".to_owned()))
        );
        assert_eq!(
            split_at_selection("xyz tail", "", "xyz"),
            Some((String::new(), " tail".to_owned()))
        );
        assert_eq!(split_at_selection("hello", "help", ""), None);
        assert_eq!(split_at_selection("hello", "he", "x"), None);
    }

    #[test]
    fn only_fully_verified_post_write_state_is_confirmed() {
        assert_eq!(
            classify_focused_document_write(false, Err("probe failed")),
            FocusedDocumentTypeOutcome::NotApplicable
        );
        assert_eq!(
            classify_focused_document_write(true, Err("caret failed")),
            FocusedDocumentTypeOutcome::Unknown("caret failed")
        );
        assert_eq!(
            classify_focused_document_write(true, Ok(())),
            FocusedDocumentTypeOutcome::Confirmed
        );
    }

    #[test]
    fn busy_during_pending_write_disallows_native_fallback() {
        assert!(matches!(
            focused_document_worker_error(UiaDeadlineError::Busy, 0, true, true),
            FocusedDocumentTypeOutcome::Unknown(_)
        ));
    }

    #[test]
    fn an_unavailable_worker_before_the_write_allows_native_fallback() {
        assert_eq!(
            focused_document_worker_error(UiaDeadlineError::Unavailable, 0, false, true),
            FocusedDocumentTypeOutcome::NotApplicable
        );
    }

    #[test]
    fn a_probe_past_its_deadline_or_still_running_before_the_write_sends_no_keys() {
        for error in [UiaDeadlineError::Timeout, UiaDeadlineError::Busy] {
            assert_eq!(
                focused_document_worker_error(error, 0, false, true),
                FocusedDocumentTypeOutcome::Unanswered
            );
        }
    }

    #[test]
    fn a_probe_still_running_for_another_window_allows_native_fallback() {
        assert_eq!(
            focused_document_worker_error(UiaDeadlineError::Busy, 0, false, false),
            FocusedDocumentTypeOutcome::NotApplicable
        );
    }

    #[test]
    fn worker_errors_after_write_never_enable_a_second_input_route() {
        for error in [UiaDeadlineError::Timeout, UiaDeadlineError::Unavailable] {
            assert!(matches!(
                focused_document_worker_error(error, 1, false, true),
                FocusedDocumentTypeOutcome::Unknown(_)
            ));
        }
    }

    #[test]
    fn line_ending_checks_preserve_blank_lines_and_non_ascii_text() {
        assert_eq!(
            normalize_document_line_endings("one\r\n\r\ntwo\rthree\n"),
            "one\n\ntwo\nthree\n"
        );
        assert!(normalized_text_matches(
            "one\r\n\r\ntwo\r\u{676d}\u{5dde}\u{4e1c}",
            "one\n\ntwo\n\u{676d}\u{5dde}\u{4e1c}"
        ));
        assert!(!normalized_text_matches("one\n\ntwo", "one\ntwo"));
    }
}
