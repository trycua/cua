// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `set_value` on a LibreOffice Calc cell or its Name Box. Calc accepts an AX value write and
//! ignores it, but takes keys posted to its window: Cmd+Shift+F5, the address key by key (a Unicode
//! payload garbles the Name Box), Return, then the value and Return, each step read back.

use super::refuse::bad_argument;
use crate::ax::bindings::{
    ancestry, copy_element_attr, copy_string_attr, focused_element_of_pid, AXUIElementRef, Ax,
};
use crate::events::{AxSignal, AxWait};
use crate::input::pointer_toolkit::PointerReadingToolkit;
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery, EvidenceKind},
    os_backend::{notes, DeliveryOutcome, Refusal},
};
use std::time::Duration;

/// The Name Box's accessibility identifier.
const NAME_BOX_ID: &str = "pos_window";
/// How long each step waits for its read-back.
const STEP_WAIT: Duration = Duration::from_millis(1500);

/// What a Calc `set_value` addresses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CalcTarget {
    /// A sheet cell: go to `address`, then type the value into it.
    Cell { address: String },
    /// The Name Box: the value is the address to go to.
    NameBox,
}

/// A single-cell address such as `H9` or `ab120`, upper-cased: one to three
/// column letters, then a row number without a leading zero.
fn cell_address(text: &str) -> Option<String> {
    let text = text.trim();
    let letters = text.chars().take_while(char::is_ascii_alphabetic).count();
    let row = &text[letters..];
    let row_ok = !row.is_empty()
        && row.len() <= 7
        && row.chars().all(|c| c.is_ascii_digit())
        && !row.starts_with('0');
    ((1..=3).contains(&letters) && row_ok).then(|| text.to_ascii_uppercase())
}

/// Text a cell takes as one entry: Tab and Return would commit it and move
/// on, so a value carrying them is not a single cell's value.
fn single_entry(value: &str) -> bool {
    !value.chars().any(|c| matches!(c, '\n' | '\r' | '\t'))
}

/// Set `target`, `element` being its cell. The caller holds the window as the
/// app's key window.
pub(super) fn set(
    pid: i32,
    element: AXUIElementRef,
    target: CalcTarget,
    value: &str,
) -> Result<DeliveryOutcome, Refusal> {
    let (address, text) = match target {
        CalcTarget::NameBox => match cell_address(value) {
            Some(address) => (address, None),
            None => return Err(bad_argument("the Name Box takes one cell address, like H9")),
        },
        CalcTarget::Cell { .. } if !single_entry(value) => {
            return Err(bad_argument(
                "a cell takes one entry, without Tab or Return",
            ))
        }
        CalcTarget::Cell { address } => (address, Some(value)),
    };
    go_to_and_type(pid, &address, text)
        .map_err(|error| Refusal::uncertain(format!("{error} (cell {address})")))?;
    let sent = DeliveryOutcome::sent(ActionTransport::MacosCgEventPid, ActualDelivery::Background)
        .by("the Name Box and keys");
    let proof = EvidenceKind::AccessibilityReadback;
    let Some(text) = text else {
        return Ok(sent.verified(proof, format!("the Name Box shows {address}")));
    };
    Ok(match unsafe { read_back(pid, element, text) } {
        Some(shown) if shown == text => sent.verified(
            proof,
            format!("the Name Box shows {address} and the cell reads the value"),
        ),
        shown => sent.noted(shown.map(|shown| notes::reads_back(&shown))),
    })
}

/// Classify an element from its attributes. Calc names a cell by its address in title or
/// description.
fn classify(
    role: &str,
    parent_role: Option<&str>,
    identifier: Option<&str>,
    names: [Option<&str>; 2],
) -> Option<CalcTarget> {
    match role {
        "AXComboBox" if identifier == Some(NAME_BOX_ID) => Some(CalcTarget::NameBox),
        "AXTextField" if parent_role == Some("AXTable") => names
            .into_iter()
            .flatten()
            .find_map(cell_address)
            .map(|address| CalcTarget::Cell { address }),
        _ => None,
    }
}

/// [`classify`] on a live element. Only LibreOffice (VCL) targets qualify.
pub(super) unsafe fn target_of(pid: i32, element: AXUIElementRef) -> Option<CalcTarget> {
    let role = copy_string_attr(element, "AXRole")?;
    if role != "AXTextField" && role != "AXComboBox" {
        return None;
    }
    let parent_role = copy_element_attr(element, "AXParent")
        .and_then(|parent| copy_string_attr(*parent, "AXRole"));
    let identifier = copy_string_attr(element, "AXIdentifier");
    let title = copy_string_attr(element, "AXTitle");
    let description = copy_string_attr(element, "AXDescription");
    let target = classify(
        &role,
        parent_role.as_deref(),
        identifier.as_deref(),
        [title.as_deref(), description.as_deref()],
    )?;
    (crate::input::pointer_toolkit::detect(pid) == Some(PointerReadingToolkit::Vcl))
        .then_some(target)
}

/// The Name Box when it has keyboard focus. Focus sits on the combo box
/// itself or on its text area.
fn focused_name_box(pid: i32) -> Option<Ax> {
    let focused = focused_element_of_pid(pid)?;
    unsafe {
        ancestry(*focused, 2)
            .find(|e| copy_string_attr(**e, "AXIdentifier").as_deref() == Some(NAME_BOX_ID))
    }
}

/// Go to `address` through the Name Box, then type `text` into the cell and commit it. The caller
/// holds the window key. Errors name the step that did not take.
fn go_to_and_type(pid: i32, address: &str, text: Option<&str>) -> anyhow::Result<()> {
    use crate::input::keyboard::{press_key, type_text_with_delay};
    let wait = AxWait::arm(pid, &[AxSignal::FocusedElement]);
    press_key(pid, "f5", &["cmd", "shift"])?;
    let Some(name_box) = wait.until(STEP_WAIT, |_| focused_name_box(pid)) else {
        anyhow::bail!("the Name Box did not take focus after Cmd+Shift+F5");
    };
    press_key(pid, "a", &["cmd"])?;
    for ch in address.chars() {
        press_key(pid, &ch.to_ascii_lowercase().to_string(), &[])?;
    }
    let wait = AxWait::arm(pid, &[AxSignal::FocusedElement, AxSignal::ValueChanged]);
    press_key(pid, "return", &[])?;
    let shown = || unsafe { copy_string_attr(*name_box, "AXValue") };
    let arrived = wait.until(STEP_WAIT, |_| {
        (focused_name_box(pid).is_none()
            && shown().is_some_and(|shown| shown.eq_ignore_ascii_case(address)))
        .then_some(())
    });
    if arrived.is_none() {
        let shown = shown().unwrap_or_default();
        anyhow::bail!("the Name Box shows {shown:?} instead of {address} after Return");
    }
    match text {
        // Forward Delete clears the cell's contents without a dialog.
        Some("") => press_key(pid, "forward_delete", &[])?,
        Some(text) => {
            type_text_with_delay(pid, text, 0)?;
            press_key(pid, "return", &[])?;
        }
        None => {}
    }
    Ok(())
}

/// Wait for `element`'s value to read `expected`; returns the last value read. A missing value
/// reads as empty only while the element still answers.
unsafe fn read_back(pid: i32, element: AXUIElementRef, expected: &str) -> Option<String> {
    let mut last = None;
    AxWait::arm(pid, &[AxSignal::ValueChanged]).until(STEP_WAIT, |_| {
        last = cell_text(
            copy_string_attr(element, "AXValue"),
            copy_string_attr(element, "AXRole").is_some(),
        );
        (last.as_deref() == Some(expected)).then_some(())
    });
    last
}

/// A cell's text from its value and whether the element still answers.
fn cell_text(value: Option<String>, answers: bool) -> Option<String> {
    value.or_else(|| answers.then(String::new))
}

#[cfg(test)]
mod tests {
    use super::{cell_address, cell_text, classify, single_entry, CalcTarget};

    #[test]
    fn a_missing_value_is_empty_only_while_the_cell_answers() {
        assert_eq!(cell_text(None, true).as_deref(), Some(""));
        assert_eq!(cell_text(None, false), None);
        assert_eq!(cell_text(Some("x".into()), true).as_deref(), Some("x"));
    }

    #[test]
    fn cell_addresses_are_column_letters_then_a_row() {
        assert_eq!(cell_address("H9").as_deref(), Some("H9"));
        assert_eq!(cell_address(" ab120 ").as_deref(), Some("AB120"));
        for not_one in [
            "",
            "9",
            "H",
            "H09",
            "ABCD1",
            "A1:B2",
            "Sheet1.A1",
            "$A$1",
            "H 9",
        ] {
            assert_eq!(cell_address(not_one), None, "{not_one:?}");
        }
    }

    #[test]
    fn a_table_text_field_named_by_address_is_a_cell() {
        assert_eq!(
            classify("AXTextField", Some("AXTable"), None, [Some("C14"), None]),
            Some(CalcTarget::Cell {
                address: "C14".into()
            })
        );
        assert_eq!(
            classify("AXTextField", Some("AXTable"), None, [None, Some("j3")]),
            Some(CalcTarget::Cell {
                address: "J3".into()
            })
        );
        // Outside a table, or not named by an address: an ordinary field.
        assert_eq!(
            classify("AXTextField", Some("AXGroup"), None, [Some("C14"), None]),
            None
        );
        assert_eq!(
            classify("AXTextField", Some("AXTable"), None, [Some("Total"), None]),
            None
        );
    }

    #[test]
    fn only_the_combo_box_with_the_name_box_id_is_the_name_box() {
        assert_eq!(
            classify(
                "AXComboBox",
                Some("AXToolbar"),
                Some("pos_window"),
                [Some("A1"), None]
            ),
            Some(CalcTarget::NameBox)
        );
        assert_eq!(
            classify(
                "AXComboBox",
                Some("AXToolbar"),
                Some("font_name"),
                [None, None]
            ),
            None
        );
    }

    #[test]
    fn a_value_with_tab_or_return_is_not_one_entry() {
        assert!(single_entry("=SUM(A1:A4)"));
        assert!(single_entry("1,248.60"));
        for many in ["a\tb", "a\nb", "a\r"] {
            assert!(!single_entry(many), "{many:?}");
        }
    }
}
