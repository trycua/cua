// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Conservative text insertion for the exact currently focused UIA Document.
//!
//! This is a capability probe for no-element foreground typing. It never
//! activates a window or selects a target. Before the write, every failed
//! predicate leaves the existing input route available. Once the write starts,
//! failures are unverifiable and must not be retried through another route.

use std::sync::atomic::{AtomicBool, Ordering};

use cua_driver_core::single_flight::Claim;
use cua_driver_core::typed_text::normalize_newlines;
use windows::core::Interface;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Accessibility::{
    IUIAutomationElement, IUIAutomationTextPattern, SupportedTextSelection_Single,
    TextPatternRangeEndpoint_End, TextPatternRangeEndpoint_Start, UIA_DocumentControlTypeId,
    UIA_TextPatternId, UIA_ValuePatternId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetForegroundWindow, IsWindow, GA_ROOT,
};

use super::windows_enum::{run_focused_document_uia, UiaDeadlineError};
use crate::win32::combo::{class_name, send, wide, window_text};
use crate::win32::edit::{text_for_edit, EM_REPLACESEL};

const EM_GETSEL: u32 = 0x00B0;
const PACKAGED_NOTEPAD_EDIT: &str = "RichEditD2DPT";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FocusedDocumentTypeOutcome {
    NotApplicable,
    Unanswered,
    Confirmed,
    Unknown(&'static str),
}

#[derive(Debug, PartialEq, Eq)]
struct Insertion {
    value: String,
    caret: u32,
}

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
    let write = Claim::default();
    let worker_write = write.clone();
    match run_focused_document_uia(target_hwnd, move |cancelled| {
        let outcome = try_type_focused_document_append_unbounded(
            target_hwnd,
            expected_pid,
            &text,
            &cancelled,
            &worker_write,
        );
        PENDING_WRITE.store(false, Ordering::Release);
        outcome
    }) {
        Ok(outcome) => outcome,
        Err((error, probe_is_for_target)) => focused_document_worker_error(
            error,
            !write.cancel(),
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
    write: &Claim,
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
        let Ok(initial_value) = (unsafe { value_pattern.CurrentValue() }) else {
            return not_applicable("value_unavailable");
        };
        let initial_value = initial_value.to_string();

        let Ok(text_pattern) = (unsafe { focused.GetCurrentPattern(UIA_TextPatternId) }) else {
            return not_applicable("text_pattern_unavailable");
        };
        let Ok(text_pattern) = text_pattern.cast::<IUIAutomationTextPattern>() else {
            return not_applicable("text_pattern_cast_failed");
        };
        let in_place_edit = in_place_edit(&focused);
        let single_text_selection = unsafe { text_pattern.SupportedTextSelection() }
            .is_ok_and(|selection| selection == SupportedTextSelection_Single);
        let document_matches = unsafe { text_pattern.DocumentRange() }
            .and_then(|range| unsafe { range.GetText(-1) })
            .is_ok_and(|value| value == initial_value);
        if !focused_document_eligible(
            exact_foreground_target(target, Some(target_pid)),
            !initial_read_only.as_bool(),
            initial_value.is_empty() || in_place_edit.is_some(),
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
        let in_place = match in_place_edit {
            Some(edit) => {
                let (Some(value), Some(selection)) = (window_text(edit), selection(edit)) else {
                    return not_applicable("text_or_selection_unavailable_before_write");
                };
                // Those reads wait on the target, so focus may have moved since.
                if !exact_foreground_target(target, Some(target_pid))
                    || !focused_document_matches_target(&focused, target, target_pid)
                {
                    return not_applicable("target_or_focus_changed_before_write");
                }
                Some((edit, plan_insertion(&value, selection, text)))
            }
            None => None,
        };
        // If the UIA deadline fired during pre-write checks, do not start a
        // write after the caller has already returned an unknown result.
        PENDING_WRITE.store(true, Ordering::Release);
        if cancelled.load(Ordering::Acquire) || !write.begin() {
            return not_applicable("cancelled_before_write");
        }

        if let Some((edit, insertion)) = in_place {
            return match insert_in_place(edit, text, insertion) {
                Ok(()) => FocusedDocumentTypeOutcome::Confirmed,
                Err(stage) => FocusedDocumentTypeOutcome::Unknown(stage),
            };
        }

        let expected_value = text.to_owned();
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
            let caret_range = unsafe { document_range.Clone() }
                .map_err(|_| "TextPattern range clone failed after dispatch")?;
            unsafe {
                caret_range.MoveEndpointByRange(
                    TextPatternRangeEndpoint_Start,
                    &document_range,
                    TextPatternRangeEndpoint_End,
                )
            }
            .map_err(|_| "TextPattern caret collapse failed after dispatch")?;
            unsafe { caret_range.Select() }
                .map_err(|_| "TextPattern caret placement failed after dispatch")?;

            let fresh_document_range = unsafe { text_pattern.DocumentRange() }
                .map_err(|_| "TextPattern verification range failed after dispatch")?;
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
            let start_at_end = unsafe {
                selection.CompareEndpoints(
                    TextPatternRangeEndpoint_Start,
                    &fresh_document_range,
                    TextPatternRangeEndpoint_End,
                )
            }
            .map_err(|_| "TextPattern caret start comparison failed after dispatch")?;
            let end_at_end = unsafe {
                selection.CompareEndpoints(
                    TextPatternRangeEndpoint_End,
                    &fresh_document_range,
                    TextPatternRangeEndpoint_End,
                )
            }
            .map_err(|_| "TextPattern caret end comparison failed after dispatch")?;
            if start_at_end != 0 || end_at_end != 0 {
                return Err("TextPattern caret was not at the document end after dispatch");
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
        match write_result {
            Ok(()) => FocusedDocumentTypeOutcome::Confirmed,
            Err(stage) => FocusedDocumentTypeOutcome::Unknown(stage),
        }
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
    keeps_existing_text: bool,
    single_text_selection: bool,
    document_matches: bool,
) -> bool {
    exact_target
        && writable_value
        && single_text_selection
        && keeps_existing_text
        && document_matches
}

fn in_place_edit(element: &IUIAutomationElement) -> Option<isize> {
    let hwnd = unsafe { element.CurrentNativeWindowHandle() }.ok()?.0 as isize;
    (class_name(hwnd) == PACKAGED_NOTEPAD_EDIT).then_some(hwnd)
}

fn selection(edit: isize) -> Option<(u32, u32)> {
    let (mut start, mut end) = (0u32, 0u32);
    send(
        edit,
        EM_GETSEL,
        &mut start as *mut u32 as usize,
        &mut end as *mut u32 as isize,
    )?;
    Some((start, end))
}

fn plan_insertion(value: &str, (start, end): (u32, u32), text: &str) -> Option<Insertion> {
    let value: Vec<u16> = normalize_newlines(value).encode_utf16().collect();
    let text: Vec<u16> = normalize_newlines(text).encode_utf16().collect();
    let before = value.get(..start as usize)?;
    let after = value.get(end as usize..)?;
    Some(Insertion {
        value: String::from_utf16(&[before, &text, after].concat()).ok()?,
        caret: start + text.len() as u32,
    })
}

fn insert_in_place(
    edit: isize,
    text: &str,
    expected: Option<Insertion>,
) -> Result<(), &'static str> {
    let text = wide(&text_for_edit(text, true));
    send(edit, EM_REPLACESEL, 1, text.as_ptr() as isize)
        .ok_or("EM_REPLACESEL was not answered after dispatch")?;
    let expected = expected.ok_or("selection did not fit the text before dispatch")?;
    let value = window_text(edit).ok_or("window text read-back failed after dispatch")?;
    if !normalized_text_matches(&expected.value, &value) {
        return Err("window text read-back did not match after dispatch");
    }
    if selection(edit) != Some((expected.caret, expected.caret)) {
        return Err("caret was not after the typed text after dispatch");
    }
    Ok(())
}

fn normalized_text_matches(expected: &str, actual: &str) -> bool {
    normalize_newlines(expected) == normalize_newlines(actual)
}

fn focused_document_worker_error(
    error: UiaDeadlineError,
    write_began: bool,
    pending_write: bool,
    probe_is_for_target: bool,
) -> FocusedDocumentTypeOutcome {
    if pending_write {
        return FocusedDocumentTypeOutcome::Unknown("focused UIA write is still in flight");
    }
    if !write_began {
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
        focused_document_eligible, focused_document_worker_error, normalized_text_matches,
        plan_insertion, FocusedDocumentTypeOutcome, Insertion,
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
    fn an_insertion_replaces_only_the_selection_and_counts_utf16_units() {
        let plan = |value, selection, text| {
            plan_insertion(value, selection, text).map(|plan| (plan.value, plan.caret))
        };
        let planned = |value: &str, caret| Some((value.to_owned(), caret));
        assert_eq!(plan("", (0, 0), "a/b"), planned("a/b", 3));
        assert_eq!(plan("one\r\ntwo", (4, 4), "x"), planned("one\nxtwo", 5));
        assert_eq!(plan("one WRONG end", (4, 9), "x"), planned("one x end", 5));
        assert_eq!(
            plan("\u{1f642} end", (3, 3), "\u{1f642}\r\nb"),
            planned("\u{1f642} \u{1f642}\nbend", 7)
        );
    }

    #[test]
    fn an_insertion_after_a_link_counts_its_hidden_field() {
        let value = "See HYPERLINK \"https://a.test\"the site.\r\nitem";
        assert_eq!(
            plan_insertion(value, (44, 44), "x"),
            Some(Insertion {
                value: "See HYPERLINK \"https://a.test\"the site.\nitemx".to_owned(),
                caret: 45,
            })
        );
    }

    #[test]
    fn a_selection_that_does_not_fit_the_value_plans_no_insertion() {
        assert_eq!(plan_insertion("abc", (4, 4), "x"), None);
        assert_eq!(plan_insertion("abc", (2, 9), "x"), None);
        assert_eq!(plan_insertion("\u{1f642}", (1, 1), "x"), None);
    }

    #[test]
    fn busy_during_pending_write_disallows_native_fallback() {
        assert!(matches!(
            focused_document_worker_error(UiaDeadlineError::Busy, false, true, true),
            FocusedDocumentTypeOutcome::Unknown(_)
        ));
    }

    #[test]
    fn an_unavailable_worker_before_the_write_allows_native_fallback() {
        assert_eq!(
            focused_document_worker_error(UiaDeadlineError::Unavailable, false, false, true),
            FocusedDocumentTypeOutcome::NotApplicable
        );
    }

    #[test]
    fn a_probe_past_its_deadline_or_still_running_before_the_write_sends_no_keys() {
        for error in [UiaDeadlineError::Timeout, UiaDeadlineError::Busy] {
            assert_eq!(
                focused_document_worker_error(error, false, false, true),
                FocusedDocumentTypeOutcome::Unanswered
            );
        }
    }

    #[test]
    fn a_probe_still_running_for_another_window_allows_native_fallback() {
        assert_eq!(
            focused_document_worker_error(UiaDeadlineError::Busy, false, false, false),
            FocusedDocumentTypeOutcome::NotApplicable
        );
    }

    #[test]
    fn worker_errors_after_write_never_enable_a_second_input_route() {
        for error in [UiaDeadlineError::Timeout, UiaDeadlineError::Unavailable] {
            assert!(matches!(
                focused_document_worker_error(error, true, false, true),
                FocusedDocumentTypeOutcome::Unknown(_)
            ));
        }
    }

    #[test]
    fn line_ending_checks_preserve_blank_lines_and_non_ascii_text() {
        assert!(normalized_text_matches(
            "one\r\n\r\ntwo\r\u{676d}\u{5dde}\u{4e1c}",
            "one\n\ntwo\n\u{676d}\u{5dde}\u{4e1c}"
        ));
        assert!(!normalized_text_matches("one\n\ntwo", "one\ntwo"));
    }
}
