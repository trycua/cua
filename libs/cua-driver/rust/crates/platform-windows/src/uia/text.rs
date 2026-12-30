// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Reading and writing text through UI Automation, off the input queue.

use super::{
    fg_bypass::run_with_uwp_bypass,
    snapshot::{nearest_native_window, RetainedElement},
};
use crate::input::mouse::root_of;
use cua_driver_core::{
    desktop_state::Dispatch,
    os::{Refusal, RefusalCode},
};
use std::mem::ManuallyDrop;
use windows::core::{Interface, BOOL, BSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Accessibility::{
    IUIAutomationElement, IUIAutomationRangeValuePattern, IUIAutomationTextPattern,
    IUIAutomationValuePattern, TextPatternRangeEndpoint_End, TextPatternRangeEndpoint_Start,
    UIA_ComboBoxControlTypeId, UIA_IsReadOnlyAttributeId, UIA_RangeValuePatternId,
    UIA_TextPatternId, UIA_ValuePatternId,
};

pub(crate) struct ValueWrite {
    before: String,
    insertion: ValueInsertion,
    /// SetValue returned an error and may still have applied the text.
    pub(crate) provider_failed: bool,
}

pub(crate) enum ValueAttempt {
    Written(ValueWrite),
    /// The field's current value could not be read, so nothing was written.
    Unreadable,
}

/// What a value write reads back as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ValueReadback {
    Confirmed,
    /// The value is there, but where the caret was is a guess.
    CaretUnknown,
    /// The provider may still publish it after this call returns.
    Pending,
}

/// Insert `text` into `element` through ValuePattern, where typing would put
/// it. `None` when the element has no writable ValuePattern: nothing was
/// written, and WM_CHAR may still work.
pub(crate) fn insert(element: &RetainedElement, hwnd: u64, text: &str) -> Option<ValueAttempt> {
    if !element.is_uia() {
        return None;
    }
    let elem = view(element);
    let pattern = unsafe { elem.GetCurrentPattern(UIA_ValuePatternId) }
        .and_then(|pattern| pattern.cast::<IUIAutomationValuePattern>())
        .ok()
        // Read-only controls can still handle WM_CHAR. Skip SetValue
        // before dispatch only when the provider confirms read-only.
        .filter(|vp| !unsafe { vp.CurrentIsReadOnly() }.is_ok_and(|flag| flag.as_bool()));
    attempt_value_write(pattern, |vp| {
        // Shield the SetValue against host self-foreground. A
        // Chromium/Electron (or XAML) ValuePattern.SetValue handler
        // calls SetForegroundWindow(self), which WS_EX_NOACTIVATE
        // does NOT stop; the EnableWindow shield does (disabled
        // top-level can't be foregrounded) while the a11y-channel
        // SetValue still lands. Same fix as the UIA Invoke path.
        run_with_uwp_bypass(hwnd as isize, || unsafe {
            // ValuePattern has no caret/selection insertion API. Read
            // the caret or selection from TextPattern and splice the
            // text in there, replacing a selection the way a keystroke
            // would (a Save dialog preselects the file name). When the
            // selection is unreadable, append, and say so in the result.
            // A value that cannot be read is never written: the write
            // would replace the whole document.
            let current = vp.CurrentValue().ok()?.to_string();
            let split = read_text_selection_split(&elem);
            let insertion = plan_value_insertion(
                &current,
                split
                    .as_ref()
                    .map(|(p, sel, sfx)| (p.as_str(), sel.as_str(), sfx.as_str())),
                text,
            );
            let status = vp.SetValue(&BSTR::from(insertion.value.as_str()));
            Some((current, insertion, status))
        })
    })
}

impl ValueWrite {
    /// Read the value back by element handle — focus-independent (works
    /// regardless of which window is foreground), proving the a11y write
    /// actually took rather than trusting SetValue's return alone.
    pub(crate) fn read_back(&self, element: &RetainedElement) -> ValueReadback {
        self.classify(read_element_value(element).as_deref())
    }

    fn classify(&self, value: Option<&str>) -> ValueReadback {
        let expected = self.insertion.value.as_str();
        match value {
            // The field holds what the driver wrote, but the driver guessed where
            // the caret was. Reading the planned value back proves nothing about
            // whether it is the value typing would have produced.
            Some(value)
                if value == expected && value != self.before && !self.insertion.insertion_known =>
            {
                ValueReadback::CaretUnknown
            }
            Some(value) if value == expected && value != self.before => ValueReadback::Confirmed,
            // Even after a COM error, a provider may publish its new value only
            // after this tool call unwinds, so an old or unreadable synchronous value
            // is pending verification, not evidence that the write failed.
            _ => ValueReadback::Pending,
        }
    }
}

/// How UI Automation took a whole new value.
pub(crate) enum ValueSet {
    ValuePattern,
    /// ValuePattern on a combo box that has no native Win32 window.
    ComboBox,
    RangeValuePattern,
}

/// Why UI Automation did not take a value.
pub(crate) enum ValueRefused {
    /// The element has neither pattern, or its provider refused the write.
    NoRoute(String),
    Failed(Refusal),
}

/// Hand a write to the provider, unless the request was cancelled while the
/// element was being read.
fn send<T>(shield_hwnd: isize, write: impl FnOnce() -> T) -> Result<T, ValueRefused> {
    let admitted = Dispatch::current().check();
    admitted.map_err(|error| ValueRefused::Failed(error.into()))?;
    Ok(run_with_uwp_bypass(shield_hwnd, write))
}

/// Replace the element's value through ValuePattern, or RangeValuePattern.
///
/// When `shield` is true, wraps the call in the `EnableWindow` foreground-steal
/// bypass (for background writes, or foreground writes whose window is not yet
/// in front).
pub(crate) fn set(
    element: &RetainedElement,
    hwnd: u64,
    value: &str,
    shield: bool,
) -> Result<ValueSet, ValueRefused> {
    let elem = view(element);
    let is_combo = unsafe { elem.CurrentControlType() }
        .is_ok_and(|control_type| control_type == UIA_ComboBoxControlTypeId);
    let shield_hwnd = if shield { hwnd as isize } else { 0 };
    // Try ValuePattern first (text inputs, editable combos, etc).
    // When shielded, the SetValue uses the EnableWindow bypass: a
    // Chromium/Electron (or XAML) SetValue handler self-foregrounds via
    // SetForegroundWindow, which WS_EX_NOACTIVATE alone does not stop;
    // disabling the host for the duration does, while the a11y-channel
    // write still lands. (No-op shield for non-XAML/non-Chromium hosts.)
    let mut refused = None;
    if let Ok(pattern) = unsafe { elem.GetCurrentPattern(UIA_ValuePatternId) } {
        if let Ok(vp) = pattern.cast::<IUIAutomationValuePattern>() {
            let value = BSTR::from(value);
            let set = send(shield_hwnd, || unsafe { vp.SetValue(&value) })?;
            match set {
                Ok(()) if is_combo => return Ok(ValueSet::ComboBox),
                Ok(()) => return Ok(ValueSet::ValuePattern),
                Err(error) => refused = Some(error),
            }
        }
    }
    // Fall through to RangeValuePattern for Sliders / ProgressBars /
    // numeric ranges. RangeValue.SetValue takes a double, so coerce
    // the string. Documented gap-closer (PR #1699 harness exposed).
    if let Ok(pattern) = unsafe { elem.GetCurrentPattern(UIA_RangeValuePatternId) } {
        if let Ok(rv) = pattern.cast::<IUIAutomationRangeValuePattern>() {
            let parsed: f64 = value.parse().map_err(|_| {
                let detail = format!("the element is a numeric range, and {value:?} is no number");
                ValueRefused::Failed(Refusal::new(RefusalCode::InvalidArguments, detail))
            })?;
            send(shield_hwnd, || unsafe { rv.SetValue(parsed) })?
                .map_err(|error| ValueRefused::Failed(Refusal::failed(error.to_string())))?;
            return Ok(ValueSet::RangeValuePattern);
        }
    }
    Err(ValueRefused::NoRoute(match refused {
        Some(error) => format!("its UIA ValuePattern refused the write ({error})"),
        None => "it has no UIA ValuePattern or RangeValuePattern".into(),
    }))
}

/// Whether keys can give the element a value that can be read back: it is
/// enabled, takes the focus and is writable. What a password field holds is
/// not readable.
pub(crate) fn takes_typing(element: &RetainedElement) -> bool {
    let elem = view(element);
    let yes = |flag: windows::core::Result<BOOL>| flag.is_ok_and(|flag| flag.as_bool());
    unsafe {
        if !yes(elem.CurrentIsEnabled())
            || !yes(elem.CurrentIsKeyboardFocusable())
            || !elem.CurrentIsPassword().is_ok_and(|flag| !flag.as_bool())
        {
            return false;
        }
        if let Some(value) = elem
            .GetCurrentPattern(UIA_ValuePatternId)
            .ok()
            .and_then(|pattern| pattern.cast::<IUIAutomationValuePattern>().ok())
        {
            return value.CurrentIsReadOnly().is_ok_and(|flag| !flag.as_bool());
        }
        elem.GetCurrentPattern(UIA_TextPatternId)
            .and_then(|pattern| pattern.cast::<IUIAutomationTextPattern>())
            .and_then(|pattern| pattern.DocumentRange())
            .and_then(|range| range.GetAttributeValue(UIA_IsReadOnlyAttributeId))
            .and_then(|read_only| bool::try_from(&read_only))
            .is_ok_and(|read_only| !read_only)
    }
}

/// The element's own native window, which UI Automation reads live.
pub(crate) fn native_handle(element: &RetainedElement) -> Option<isize> {
    unsafe { view(element).CurrentNativeWindowHandle() }
        .ok()
        .map(|handle| handle.0 as isize)
}

/// `element` holds the reference; the view must not release it.
fn view(element: &RetainedElement) -> ManuallyDrop<IUIAutomationElement> {
    ManuallyDrop::new(unsafe { IUIAutomationElement::from_raw(element.as_ptr() as *mut _) })
}

// Only the absence of a writable pattern permits WM_CHAR fallback. A provider
// can apply the write and then return a COM error, so every attempt needs a
// fresh read-back. A dispatch that returns None wrote nothing: its field's value
// was unreadable.
fn attempt_value_write<P, E>(
    pattern: Option<P>,
    dispatch: impl FnOnce(P) -> Option<(String, ValueInsertion, Result<(), E>)>,
) -> Option<ValueAttempt> {
    Some(match dispatch(pattern?) {
        Some((before, insertion, status)) => ValueAttempt::Written(ValueWrite {
            before,
            insertion,
            provider_failed: status.is_err(),
        }),
        None => ValueAttempt::Unreadable,
    })
}

/// The value a ValuePattern write sets so that `text` lands where typing
/// would put it.
#[derive(Debug, PartialEq, Eq)]
struct ValueInsertion {
    value: String,
    /// Whether the caret or selection was read. False when the field held text
    /// and the write had to assume the caret sat at the end.
    insertion_known: bool,
}

/// Plan a ValuePattern write from the field's `current` value and its
/// TextPattern selection split as `(before, selected, after)`. The text
/// replaces the selection (or goes in at a collapsed caret). A split that does
/// not add up to `current` is stale and ignored; without one, the text is
/// appended, which is only certain when the field is empty.
fn plan_value_insertion(
    current: &str,
    selection: Option<(&str, &str, &str)>,
    text: &str,
) -> ValueInsertion {
    match selection {
        Some((before, selected, after)) if format!("{before}{selected}{after}") == current => {
            ValueInsertion {
                value: format!("{before}{text}{after}"),
                insertion_known: true,
            }
        }
        _ => ValueInsertion {
            value: format!("{current}{text}"),
            insertion_known: current.is_empty(),
        },
    }
}

/// Split a UIA element's text at its single selection (or caret) into
/// `(before, selected, after)` through TextPattern. `None` when the element has
/// no TextPattern or does not report exactly one selection range.
fn read_text_selection_split(elem: &IUIAutomationElement) -> Option<(String, String, String)> {
    unsafe {
        let pattern: IUIAutomationTextPattern = elem
            .GetCurrentPattern(UIA_TextPatternId)
            .ok()?
            .cast()
            .ok()?;
        let document = pattern.DocumentRange().ok()?;
        let selections = pattern.GetSelection().ok()?;
        if selections.Length().ok()? != 1 {
            return None;
        }
        let selection = selections.GetElement(0).ok()?;
        let before = document.Clone().ok()?;
        before
            .MoveEndpointByRange(
                TextPatternRangeEndpoint_End,
                &selection,
                TextPatternRangeEndpoint_Start,
            )
            .ok()?;
        let after = document.Clone().ok()?;
        after
            .MoveEndpointByRange(
                TextPatternRangeEndpoint_Start,
                &selection,
                TextPatternRangeEndpoint_End,
            )
            .ok()?;
        Some((
            before.GetText(-1).ok()?.to_string(),
            selection.GetText(-1).ok()?.to_string(),
            after.GetText(-1).ok()?.to_string(),
        ))
    }
}

/// Read a **specific cached element's** text value, for type_text read-back
/// verification. Tries `ValuePattern.CurrentValue`, then `TextPattern`
/// document text, then `WM_GETTEXT` for non-password native Win32 `Edit`
/// controls, then the number of a slider. Unlike [`read_focused_value`] this is **focus-independent**: it
/// reads the exact element the caller typed into, so it works whether or not
/// the target is the foreground window. `None` if no text source is available.
pub(crate) fn read_element_value(element: &RetainedElement) -> Option<String> {
    if !element.is_uia() {
        return None;
    }
    let elem = view(element);
    unsafe {
        elem.GetCurrentPattern(UIA_ValuePatternId)
            .ok()
            .and_then(|p| p.cast::<IUIAutomationValuePattern>().ok())
            .and_then(|vp| vp.CurrentValue().ok())
            .map(|b| b.to_string())
            .or_else(|| {
                elem.GetCurrentPattern(UIA_TextPatternId)
                    .ok()
                    .and_then(|p| p.cast::<IUIAutomationTextPattern>().ok())
                    .and_then(|tp| tp.DocumentRange().ok())
                    .and_then(|r| r.GetText(-1).ok())
                    .map(|b| b.to_string())
            })
            .or_else(|| {
                if elem.CurrentIsPassword().is_ok_and(|flag| flag.as_bool()) {
                    return None;
                }
                let native = elem
                    .CurrentNativeWindowHandle()
                    .ok()
                    .map(|h| h.0 as isize)
                    .filter(|&h| h != 0)?;
                crate::uia::read_win32_edit_text(native)
            })
            .or_else(|| {
                let pattern = elem.GetCurrentPattern(UIA_RangeValuePatternId).ok()?;
                let range = pattern.cast::<IUIAutomationRangeValuePattern>().ok()?;
                Some(range.CurrentValue().ok()?.to_string())
            })
    }
}

/// Read the currently-focused UIA element's `ValuePattern` value **iff it
/// is in `window`** of `expect_pid`, for type_text read-back verification.
/// Returns `None` if UIA is unreachable, nothing is
/// focused, the focused element is in another process or window (e.g. the
/// target is backgrounded and system focus is on the user's foreground app —
/// we must NOT read that element's value) or its window cannot be told, or the
/// focused element exposes no
/// `ValuePattern` (most rich-text/document surfaces). Callers treat `None` as
/// "could not confirm" rather than failure.
pub(crate) fn read_focused_value(expect_pid: u32, window: u64) -> Option<String> {
    let read = crate::uia::nav::with_client(|client| unsafe {
        let focused = client.automation.GetFocusedElement().ok()?;
        if focused.CurrentProcessId().ok()? as u32 != expect_pid {
            return None;
        }
        let root = |hwnd: u64| root_of(HWND(hwnd as *mut _));
        if root(nearest_native_window(&focused)?) != root(window) {
            return None;
        }
        let pattern = focused.GetCurrentPattern(UIA_ValuePatternId).ok()?;
        let pattern: IUIAutomationValuePattern = pattern.cast().ok()?;
        Some(pattern.CurrentValue().ok()?.to_string())
    });
    read.ok().flatten()
}

#[cfg(test)]
mod value_write_readback_tests {
    use super::{plan_value_insertion, ValueInsertion, ValueReadback, ValueWrite};

    fn readback(value: Option<&str>, before: &str, value_set: &str, known: bool) -> ValueReadback {
        let write = ValueWrite {
            before: before.into(),
            insertion: ValueInsertion {
                value: value_set.into(),
                insertion_known: known,
            },
            provider_failed: false,
        };
        write.classify(value)
    }

    #[test]
    fn set_value_error_after_applying_text_still_requires_readback() {
        let mut field = String::from("100");
        let write = super::attempt_value_write(Some(&mut field), |field| {
            let before = field.clone();
            let insertion = plan_value_insertion(&before, Some(("100", "", "")), "Q");
            field.clone_from(&insertion.value);
            Some((before, insertion, Err("E_FAIL")))
        })
        .expect("an attempted SetValue must not fall through to WM_CHAR");
        let super::ValueAttempt::Written(write) = write else {
            panic!("a readable value is written");
        };
        assert!(write.provider_failed);
        assert_eq!(field, "100Q");
        for (observed, expected) in [
            (Some(field.as_str()), ValueReadback::Confirmed),
            (Some("100"), ValueReadback::Pending),
            (None, ValueReadback::Pending),
        ] {
            assert_eq!(write.classify(observed), expected);
        }
    }

    #[test]
    fn an_unreadable_value_is_never_written() {
        let attempt = super::attempt_value_write::<(), ()>(Some(()), |()| None)
            .expect("a pattern that exists never falls through to WM_CHAR");
        assert!(matches!(attempt, super::ValueAttempt::Unreadable));
    }

    #[test]
    fn missing_value_pattern_allows_character_fallback() {
        assert!(super::attempt_value_write::<(), ()>(None, |_| unreachable!()).is_none());
    }

    // #7695: a Save dialog opens with the file name selected. Typing replaces
    // the selection; it must not be appended after the preselected name.
    #[test]
    fn typed_text_replaces_a_preselected_value() {
        assert_eq!(
            plan_value_insertion("report", Some(("", "report", "")), r"C:\out\repro.txt"),
            ValueInsertion {
                value: r"C:\out\repro.txt".into(),
                insertion_known: true,
            }
        );
        assert_eq!(
            plan_value_insertion("report.txt", Some(("", "report", ".txt")), "notes"),
            ValueInsertion {
                value: "notes.txt".into(),
                insertion_known: true,
            }
        );
    }

    #[test]
    fn typed_text_goes_in_at_a_collapsed_caret() {
        assert_eq!(
            plan_value_insertion("hello world", Some(("hello", "", " world")), ","),
            ValueInsertion {
                value: "hello, world".into(),
                insertion_known: true,
            }
        );
        assert_eq!(
            plan_value_insertion("abc", Some(("abc", "", "")), "d").value,
            "abcd"
        );
    }

    #[test]
    fn unknown_or_stale_selection_appends_and_is_known_only_for_an_empty_field() {
        assert_eq!(
            plan_value_insertion("report", None, "x"),
            ValueInsertion {
                value: "reportx".into(),
                insertion_known: false,
            }
        );
        // A selection read that does not add up to the value is stale.
        assert_eq!(
            plan_value_insertion("report", Some(("", "old", "")), "x"),
            ValueInsertion {
                value: "reportx".into(),
                insertion_known: false,
            }
        );
        assert_eq!(
            plan_value_insertion("", None, "x"),
            ValueInsertion {
                value: "x".into(),
                insertion_known: true,
            }
        );
    }

    #[test]
    fn a_guessed_insertion_point_is_never_confirmed() {
        let verify = readback(Some("reportx"), "report", "reportx", false);
        assert_eq!(verify, ValueReadback::CaretUnknown);
    }

    #[test]
    fn confirms_when_the_expected_value_replaces_the_prior_value() {
        assert_eq!(
            readback(Some("beforeinserted"), "before", "beforeinserted", true),
            ValueReadback::Confirmed
        );
    }

    #[test]
    fn treats_stale_or_unreadable_value_as_pending() {
        assert_eq!(
            readback(Some("old value"), "old value", "old valueinserted", true),
            ValueReadback::Pending
        );
        assert_eq!(
            readback(None, "old value", "old valueinserted", true),
            ValueReadback::Pending
        );
    }

    #[test]
    fn does_not_confirm_when_stale_value_contains_the_typed_text() {
        assert_eq!(
            readback(Some("10.00"), "10.00", "10.000", true),
            ValueReadback::Pending
        );
    }

    #[test]
    fn does_not_confirm_an_empty_write() {
        assert_eq!(
            readback(Some("unchanged"), "unchanged", "unchanged", true),
            ValueReadback::Pending
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_cancelled_request_sends_no_value() {
        let live = async { (Dispatch::current(), send(0, || ()).is_ok()) };
        let (request, sent) = cua_driver_core::desktop_state::request(live).await.unwrap();
        assert!(sent);
        // The request is over, so its worker may no longer write.
        let late = request.run(|| send(0, || panic!("a cancelled request wrote")));
        assert!(matches!(late, Err(ValueRefused::Failed(_))));
    }
}
