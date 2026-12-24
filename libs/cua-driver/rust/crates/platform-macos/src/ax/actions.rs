// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomAction {
    pub name: String,
    pub raw: String,
}

#[derive(Debug, Default)]
pub struct ElementActions {
    pub standard: Vec<String>,
    pub custom: Vec<CustomAction>,
}

impl ElementActions {
    pub fn is_empty(&self) -> bool {
        self.standard.is_empty() && self.custom.is_empty()
    }
}

/// The name `AXPerformAction` takes for a caller's `action`. A standard name
/// wins over a custom action that shares it, so a default `press` stays
/// AXPress on a row that also advertises a custom "Press"; that custom action
/// is still reachable by its raw envelope.
pub fn wire_name<'a>(advertised: &'a [String], action: &str) -> anyhow::Result<&'a str> {
    match crate::input::ax_actions::map_action(action) {
        Ok(standard) => Ok(standard),
        Err(error) => custom_wire_name(advertised, action).ok_or(error),
    }
}

fn custom_wire_name<'a>(advertised: &'a [String], action: &str) -> Option<&'a str> {
    advertised
        .iter()
        .filter(|raw| !raw.starts_with("AX"))
        .find(|raw| raw.as_str() == action || custom_action_name(raw) == action)
        .map(String::as_str)
}

pub fn split(mut advertised: Vec<String>) -> ElementActions {
    let mut custom: Vec<CustomAction> = Vec::new();
    advertised.retain_mut(|raw| {
        if raw.starts_with("AX") {
            return true;
        }
        let name = custom_action_name(raw);
        if !name.is_empty() && !custom.iter().any(|action| action.raw == *raw) {
            custom.push(CustomAction {
                name: name.to_owned(),
                raw: std::mem::take(raw),
            });
        }
        false
    });
    ElementActions {
        standard: advertised,
        custom,
    }
}

/// Whether `advertised` contains at least one usable action name (any standard
/// `AX*` action, or a custom action with a non-empty name). Matches
/// `!split(advertised).is_empty()` without allocating.
pub(crate) fn has_any(advertised: &[String]) -> bool {
    advertised
        .iter()
        .any(|raw| raw.starts_with("AX") || !custom_action_name(raw).is_empty())
}

/// Whether the result of `copy_action_names_checked` reflects the element's
/// real action set (including an explicitly empty or unsupported action list),
/// rather than an IPC failure such as a timeout or stale handle.
pub(crate) fn read_is_confirmed(result: Result<&[String], super::bindings::AXError>) -> bool {
    match result {
        Ok(_) => true,
        Err(error) => super::bindings::is_absent_action_names_error(error),
    }
}

/// Whether the result of `copy_action_names_checked` proves the element
/// advertises no usable actions (failing closed on IPC errors/timeouts).
pub(crate) fn confirmed_empty(result: Result<&[String], super::bindings::AXError>) -> bool {
    read_is_confirmed(result) && !result.is_ok_and(has_any)
}

/// Whether `role` is an `AXLink` that exposes no advertised actions.
///
/// Inline SwiftUI links (such as links inside `Text` exposed as `AXLink`
/// children of `AXStaticText`) advertise no AX actions and report
/// `AXEnabled=false` even though clicking them opens the link. Links that
/// advertise any action (including `AXShowMenu` or a custom action) are not
/// matched, so a genuinely disabled link keeps its `AXEnabled=false` state.
pub(crate) fn is_actionless_link(role: &str, actions_empty: bool) -> bool {
    role == "AXLink" && actions_empty
}

fn custom_action_name(raw: &str) -> &str {
    let first_line = raw.lines().next().unwrap_or_default();
    first_line
        .strip_prefix("Name:")
        .unwrap_or(first_line)
        .trim()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn advertised(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn a_custom_action_is_read_out_of_its_envelope_and_kept_invocable() {
        let actions = split(advertised(&[
            "AXShowMenu",
            "Name:Move Down\nTarget:0x0\nSelector:(null)",
        ]));
        assert_eq!(actions.standard, vec!["AXShowMenu".to_owned()]);
        assert_eq!(
            actions.custom,
            vec![CustomAction {
                name: "Move Down".to_owned(),
                raw: "Name:Move Down\nTarget:0x0\nSelector:(null)".to_owned(),
            }]
        );
    }

    #[test]
    fn a_published_custom_action_is_addressable_by_its_name_or_its_envelope() {
        let envelope = "Name:Move Down\nTarget:0x0\nSelector:(null)";
        let names = advertised(&["AXShowMenu", envelope]);
        assert_eq!(custom_wire_name(&names, envelope), Some(envelope));
        assert_eq!(custom_wire_name(&names, "Move Down"), Some(envelope));
        assert_eq!(custom_wire_name(&names, "AXShowMenu"), None);
        assert_eq!(custom_wire_name(&names, "Move Up"), None);
    }

    #[test]
    fn a_standard_name_wins_over_a_custom_action_that_shares_it() {
        let envelope = "Name:Press\nTarget:0x0\nSelector:(null)";
        let names = advertised(&["AXPress", envelope]);
        assert_eq!(wire_name(&names, "press").unwrap(), "AXPress");
        assert_eq!(wire_name(&names, "Press").unwrap(), "AXPress");
        assert_eq!(wire_name(&names, envelope).unwrap(), envelope);
        assert!(wire_name(&names, "Pin List").is_err());
    }

    #[test]
    fn a_cell_that_lists_the_same_custom_action_twice_publishes_it_once() {
        let actions = split(advertised(&[
            "Name:Pin List\nTarget:0x0\nSelector:(null)",
            "Name:Details\nTarget:0x0\nSelector:(null)",
            "Name:Pin List\nTarget:0x0\nSelector:(null)",
        ]));
        assert_eq!(
            actions
                .custom
                .iter()
                .map(|action| action.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Pin List", "Details"]
        );
    }

    #[test]
    fn a_nameless_envelope_is_not_published_as_an_action() {
        let actions = split(advertised(&["Name:\nTarget:0x0", "  ", ""]));
        assert!(actions.is_empty());
    }

    #[test]
    fn an_unenveloped_name_is_still_custom_and_keeps_its_wire_form() {
        let actions = split(advertised(&["Flag"]));
        assert_eq!(
            actions.custom,
            vec![CustomAction {
                name: "Flag".to_owned(),
                raw: "Flag".to_owned(),
            }]
        );
        assert!(actions.standard.is_empty());
    }

    #[test]
    fn actionless_link_detection_matches_only_links_with_confirmed_empty_actions() {
        use super::super::bindings::{
            kAXErrorActionUnsupported, kAXErrorCannotComplete, kAXErrorFailure,
            kAXErrorInvalidUIElement, kAXErrorNoValue,
        };
        assert!(!has_any(&advertised(&[])));
        assert!(!has_any(&advertised(&["Name:\nTarget:0x0", "  ", ""])));
        assert!(has_any(&advertised(&["AXPress"])));
        assert!(has_any(&advertised(&["AXShowMenu"])));
        assert!(has_any(&advertised(&["Flag"])));

        let empty = advertised(&[]);
        let nameless = advertised(&["Name:\nTarget:0x0"]);
        let press = advertised(&["AXPress"]);
        assert!(read_is_confirmed(Ok(&empty)));
        assert!(read_is_confirmed(Err(kAXErrorNoValue)));
        assert!(read_is_confirmed(Err(kAXErrorActionUnsupported)));
        assert!(!read_is_confirmed(Err(kAXErrorCannotComplete)));
        assert!(!read_is_confirmed(Err(kAXErrorFailure)));
        assert!(!read_is_confirmed(Err(kAXErrorInvalidUIElement)));

        assert!(confirmed_empty(Ok(&empty)));
        assert!(confirmed_empty(Ok(&nameless)));
        assert!(confirmed_empty(Err(kAXErrorNoValue)));
        assert!(!confirmed_empty(Ok(&press)));
        assert!(!confirmed_empty(Err(kAXErrorCannotComplete)));
        assert!(!confirmed_empty(Err(kAXErrorFailure)));

        assert!(is_actionless_link("AXLink", true));
        assert!(!is_actionless_link("AXLink", false));
        assert!(!is_actionless_link("AXButton", true));
        assert!(!is_actionless_link("AXStaticText", true));
    }
}
