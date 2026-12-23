// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure AT-SPI control-state derivation, markdown labels, and JSON element
//! serialization for `checked`, `expanded`, and `selected`.
//!
//! Kept free of Linux-only AT-SPI types so its unit tests compile and run on
//! every host while [`crate::atspi::native`] and
//! [`crate::tools::get_window_state`] feed it live state bits on Linux.

use cua_driver_contract::CheckedState;
use serde_json::{json, Value};

/// Subset of AT-SPI `GetState` flags needed to derive semantic element states.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AtspiStateFlags {
    pub(crate) checkable: bool,
    pub(crate) checked: bool,
    pub(crate) indeterminate: bool,
    pub(crate) expandable: bool,
    pub(crate) expanded: bool,
    pub(crate) selectable: bool,
    pub(crate) selected: bool,
}

/// Resolved semantic element states for an AT-SPI node.
///
/// `None` means the platform did not report the state (never `false`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ControlStates {
    pub(crate) checked: Option<CheckedState>,
    pub(crate) expanded: Option<bool>,
    pub(crate) selected: Option<bool>,
}

/// Derive `checked` from `CHECKABLE`, `CHECKED`, and `INDETERMINATE`.
///
/// Only controls carrying `CHECKABLE` report a state; non-checkable controls
/// (including pulsing progress bars that set `INDETERMINATE` alone) return
/// `None`. When both `INDETERMINATE` and `CHECKED` are set, `Mixed` wins.
pub(crate) const fn checked_state(flags: AtspiStateFlags) -> Option<CheckedState> {
    if !flags.checkable {
        return None;
    }
    Some(if flags.indeterminate {
        CheckedState::Mixed
    } else if flags.checked {
        CheckedState::Checked
    } else {
        CheckedState::Unchecked
    })
}

/// Derive `expanded` from `EXPANDED` only when `EXPANDABLE` is set.
pub(crate) const fn expanded_state(flags: AtspiStateFlags) -> Option<bool> {
    if flags.expandable {
        Some(flags.expanded)
    } else {
        None
    }
}

/// Derive `selected` for a lowercased AT-SPI role name and state flags.
///
/// Roles containing `"check"` (such as `check box` and `check menu item`)
/// report only actual AT-SPI selection (`SELECTED` / `SELECTABLE`) rather than
/// conflating `CHECKED` into `selected`.
pub(crate) fn selected_state(role_lower: &str, flags: AtspiStateFlags) -> Option<bool> {
    if role_lower.contains("check") {
        if flags.selected {
            Some(true)
        } else if flags.selectable {
            Some(false)
        } else {
            None
        }
    } else if role_lower.contains("radio")
        || role_lower.contains("list item")
        || role_lower.contains("menu item")
        || matches!(role_lower, "tab" | "page tab" | "tab item")
    {
        Some(flags.selected || flags.checked)
    } else {
        None
    }
}

/// Resolve `checked`, `expanded`, and `selected` from an optional `GetState`
/// result. Missing state sets yield all `None`.
pub(crate) fn resolve_control_states(
    role_lower: &str,
    flags: Option<AtspiStateFlags>,
) -> ControlStates {
    let Some(flags) = flags else {
        return ControlStates::default();
    };
    ControlStates {
        checked: checked_state(flags),
        expanded: expanded_state(flags),
        selected: selected_state(role_lower, flags),
    }
}

/// Markdown suffix for `checked` on an indexed tree row.
pub(crate) const fn checked_markdown(checked: Option<CheckedState>) -> &'static str {
    match checked {
        Some(CheckedState::Checked) => " checked=true",
        Some(CheckedState::Unchecked) => " checked=false",
        Some(CheckedState::Mixed) => " checked=mixed",
        None => "",
    }
}

/// Markdown suffix for `expanded` on an indexed tree row.
pub(crate) const fn expanded_markdown(expanded: Option<bool>) -> &'static str {
    match expanded {
        Some(true) => " expanded=true",
        Some(false) => " expanded=false",
        None => "",
    }
}

/// Attach known semantic state fields to a structured `get_window_state`
/// element object, omitting any `None` field.
pub(crate) fn write_state_fields(
    entry: &mut Value,
    enabled: Option<bool>,
    selected: Option<bool>,
    checked: Option<CheckedState>,
    expanded: Option<bool>,
) {
    if let Some(enabled) = enabled {
        entry["enabled"] = json!(enabled);
    }
    if let Some(selected) = selected {
        entry["selected"] = json!(selected);
    }
    if let Some(checked) = checked {
        entry["checked"] = json!(checked);
    }
    if let Some(expanded) = expanded {
        entry["expanded"] = json!(expanded);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_contract::WindowElement;

    #[test]
    fn checked_requires_checkable_and_maps_tri_state() {
        assert_eq!(
            checked_state(AtspiStateFlags {
                checkable: true,
                checked: true,
                ..Default::default()
            }),
            Some(CheckedState::Checked)
        );
        assert_eq!(
            checked_state(AtspiStateFlags {
                checkable: true,
                ..Default::default()
            }),
            Some(CheckedState::Unchecked)
        );
        assert_eq!(
            checked_state(AtspiStateFlags {
                checkable: true,
                indeterminate: true,
                ..Default::default()
            }),
            Some(CheckedState::Mixed)
        );
        assert_eq!(
            checked_state(AtspiStateFlags {
                checkable: true,
                checked: true,
                indeterminate: true,
                ..Default::default()
            }),
            Some(CheckedState::Mixed)
        );
        assert_eq!(checked_state(AtspiStateFlags::default()), None);
        assert_eq!(
            checked_state(AtspiStateFlags {
                checked: true,
                ..Default::default()
            }),
            None
        );
        assert_eq!(
            checked_state(AtspiStateFlags {
                indeterminate: true,
                ..Default::default()
            }),
            None
        );
    }

    #[test]
    fn expanded_requires_expandable() {
        assert_eq!(
            expanded_state(AtspiStateFlags {
                expandable: true,
                expanded: true,
                ..Default::default()
            }),
            Some(true)
        );
        assert_eq!(
            expanded_state(AtspiStateFlags {
                expandable: true,
                expanded: false,
                ..Default::default()
            }),
            Some(false)
        );
        assert_eq!(expanded_state(AtspiStateFlags::default()), None);
        assert_eq!(
            expanded_state(AtspiStateFlags {
                expanded: true,
                ..Default::default()
            }),
            None
        );
    }

    #[test]
    fn checkbox_selected_is_not_conflated_with_checked() {
        let checked_box = resolve_control_states(
            "check box",
            Some(AtspiStateFlags {
                checkable: true,
                checked: true,
                ..Default::default()
            }),
        );
        assert_eq!(checked_box.checked, Some(CheckedState::Checked));
        assert_eq!(checked_box.selected, None);

        let unchecked_box = resolve_control_states(
            "check box",
            Some(AtspiStateFlags {
                checkable: true,
                ..Default::default()
            }),
        );
        assert_eq!(unchecked_box.checked, Some(CheckedState::Unchecked));
        assert_eq!(unchecked_box.selected, None);

        let mixed_box = resolve_control_states(
            "check box",
            Some(AtspiStateFlags {
                checkable: true,
                indeterminate: true,
                ..Default::default()
            }),
        );
        assert_eq!(mixed_box.checked, Some(CheckedState::Mixed));
        assert_eq!(mixed_box.selected, None);

        let selected_box = resolve_control_states(
            "check box",
            Some(AtspiStateFlags {
                checkable: true,
                checked: false,
                selectable: true,
                selected: true,
                ..Default::default()
            }),
        );
        assert_eq!(selected_box.checked, Some(CheckedState::Unchecked));
        assert_eq!(selected_box.selected, Some(true));

        let selectable_unselected_box = resolve_control_states(
            "check box",
            Some(AtspiStateFlags {
                checkable: true,
                checked: true,
                selectable: true,
                selected: false,
                ..Default::default()
            }),
        );
        assert_eq!(
            selectable_unselected_box.checked,
            Some(CheckedState::Checked)
        );
        assert_eq!(selectable_unselected_box.selected, Some(false));

        let checked_menu_item = resolve_control_states(
            "check menu item",
            Some(AtspiStateFlags {
                checkable: true,
                checked: true,
                ..Default::default()
            }),
        );
        assert_eq!(checked_menu_item.checked, Some(CheckedState::Checked));
        assert_eq!(checked_menu_item.selected, None);

        let selected_menu_item = resolve_control_states(
            "check menu item",
            Some(AtspiStateFlags {
                checkable: true,
                checked: true,
                selected: true,
                ..Default::default()
            }),
        );
        assert_eq!(selected_menu_item.checked, Some(CheckedState::Checked));
        assert_eq!(selected_menu_item.selected, Some(true));
    }

    #[test]
    fn non_check_roles_keep_selection_and_support_checkable_and_missing_states() {
        let selected_list_item = resolve_control_states(
            "list item",
            Some(AtspiStateFlags {
                selectable: true,
                selected: true,
                ..Default::default()
            }),
        );
        assert_eq!(selected_list_item.checked, None);
        assert_eq!(selected_list_item.selected, Some(true));

        let unselected_list_item = resolve_control_states(
            "list item",
            Some(AtspiStateFlags {
                selectable: true,
                ..Default::default()
            }),
        );
        assert_eq!(unselected_list_item.checked, None);
        assert_eq!(unselected_list_item.selected, Some(false));

        let checkable_toggle = resolve_control_states(
            "toggle button",
            Some(AtspiStateFlags {
                checkable: true,
                checked: true,
                ..Default::default()
            }),
        );
        assert_eq!(checkable_toggle.checked, Some(CheckedState::Checked));
        assert_eq!(checkable_toggle.selected, None);

        let radio = resolve_control_states(
            "radio button",
            Some(AtspiStateFlags {
                checkable: true,
                checked: true,
                ..Default::default()
            }),
        );
        assert_eq!(radio.checked, Some(CheckedState::Checked));
        assert_eq!(radio.selected, Some(true));

        let tab = resolve_control_states(
            "page tab",
            Some(AtspiStateFlags {
                selectable: true,
                selected: true,
                ..Default::default()
            }),
        );
        assert_eq!(tab.selected, Some(true));
        assert_eq!(tab.checked, None);

        assert_eq!(
            resolve_control_states("check box", None),
            ControlStates::default()
        );
    }

    #[test]
    fn markdown_suffixes_and_json_fields_match_contract_schema() {
        assert_eq!(
            checked_markdown(Some(CheckedState::Checked)),
            " checked=true"
        );
        assert_eq!(
            checked_markdown(Some(CheckedState::Unchecked)),
            " checked=false"
        );
        assert_eq!(
            checked_markdown(Some(CheckedState::Mixed)),
            " checked=mixed"
        );
        assert_eq!(checked_markdown(None), "");

        assert_eq!(expanded_markdown(Some(true)), " expanded=true");
        assert_eq!(expanded_markdown(Some(false)), " expanded=false");
        assert_eq!(expanded_markdown(None), "");

        for (checked, expected_json) in [
            (Some(CheckedState::Checked), Some(json!(true))),
            (Some(CheckedState::Unchecked), Some(json!(false))),
            (Some(CheckedState::Mixed), Some(json!("mixed"))),
            (None, None),
        ] {
            let mut entry = json!({
                "element_index": 0,
                "role": "check box",
                "depth": 1,
            });
            write_state_fields(&mut entry, Some(true), None, checked, None);
            assert_eq!(entry.get("checked").cloned(), expected_json);
            assert!(entry.get("expanded").is_none());
            assert!(entry.get("selected").is_none());
            let parsed: WindowElement = serde_json::from_value(entry).unwrap();
            assert_eq!(parsed.checked, checked);
            assert_eq!(parsed.expanded, None);
            assert_eq!(parsed.selected, None);
        }

        for (expanded, expected_json) in [
            (Some(true), Some(json!(true))),
            (Some(false), Some(json!(false))),
            (None, None),
        ] {
            let mut entry = json!({
                "element_index": 1,
                "role": "tree item",
                "depth": 2,
            });
            write_state_fields(&mut entry, Some(true), None, None, expanded);
            assert_eq!(entry.get("expanded").cloned(), expected_json);
            assert!(entry.get("checked").is_none());
            let parsed: WindowElement = serde_json::from_value(entry).unwrap();
            assert_eq!(parsed.expanded, expanded);
            assert_eq!(parsed.checked, None);
        }
    }
}
