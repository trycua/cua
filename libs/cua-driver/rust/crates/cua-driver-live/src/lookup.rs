// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Find the control an action names, or the text an `expect` waits for, in
//! fresh reads of the view's window. The element token found is then sent
//! through the same dispatch as a numbered row. The reads use the lookup
//! session and `full_output`, so they never replace the view's numbered rows
//! or the baseline of a later diff.

use super::{call, program::Action, program::Control, structured, Driver, View};
use anyhow::Result;
use cua_driver_core::desktop_state::desktop;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::time::Instant;

const CONTROL_WAIT: Duration = Duration::from_secs(3);
const TEXT_WAIT: Duration = Duration::from_millis(1500);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// First pauses, for a control that appears just after the first read.
const EARLY_PAUSES: [Duration; 3] = [
    Duration::from_millis(15),
    Duration::from_millis(30),
    Duration::from_millis(60),
];
const AMBIGUOUS: &str = "Ambiguous name. No input sent for this action. Choose a numbered row \
                         from the new view or use a more exact name.";

#[derive(Debug, PartialEq)]
enum Miss {
    /// A later read can still show it.
    Absent(String),
    Refused(String),
}

/// Wait for what `action` names. Puts the control's token in `step`, or
/// returns why the action must not run.
pub(super) async fn resolve(
    driver: &Driver,
    view: &View,
    action: &Action,
    step: &mut Value,
    deadline: Instant,
) -> Result<Option<String>> {
    let wait = match (action, action.control()) {
        (Action::Expect(_), _) => TEXT_WAIT,
        (_, Some(Control::Name { .. })) => CONTROL_WAIT,
        _ => return Ok(None),
    };
    let begun = Instant::now();
    let end = (begun + wait).min(deadline);
    let mut pauses = EARLY_PAUSES.into_iter();
    loop {
        // Sampled before the read, so a change during it ends the pause.
        let before = desktop().snapshot();
        let started = Instant::now();
        let args = json!({
            "pid":view.pid, "window_id":view.window, "session":action.session(),
            "full_output":true, "include_screenshot":false
        });
        let reply = call(driver, "get_window_state", args).await?;
        if reply.is_error {
            return Ok(Some(reply.text.chars().take(1100).collect()));
        }
        let miss = match find(action, &structured(&reply)?) {
            Ok(token) => {
                if let (Some(token), Some(args)) = (
                    token,
                    step.as_object_mut().and_then(|s| s.values_mut().next()),
                ) {
                    let args = args.as_object_mut().expect("compiled arguments");
                    args.remove("name");
                    args.insert("element_token".into(), token.into());
                }
                return Ok(None);
            }
            Err(Miss::Refused(reason)) => return Ok(Some(reason)),
            Err(Miss::Absent(reason)) => reason,
        };
        // Read a slow tree no more often than it takes, and only when the
        // next read can still finish in time.
        let cost = started.elapsed();
        let left = end
            .saturating_duration_since(Instant::now())
            .saturating_sub(cost);
        if left.is_zero() {
            let waited = begun.elapsed().as_millis();
            return Ok(Some(format!("{miss} (waited {waited} ms)")));
        }
        let pause = pauses.next().unwrap_or(POLL_INTERVAL);
        let pause = pause.max(cost.min(POLL_INTERVAL)).min(left);
        desktop().changed_since(before, pause).await;
    }
}

/// The token of the one control `action` names in this read, or `None` when
/// the text it expects is shown.
fn find(action: &Action, data: &Value) -> Result<Option<String>, Miss> {
    let rows = data["tree_markdown"].as_str().unwrap_or_default().lines();
    let mut rows = rows.map(fold).filter(|row| row.starts_with("- "));
    let asked = match (action, action.control()) {
        (Action::Expect(text), _) => {
            let wanted = fold(text);
            return if rows.any(|row| row.contains(&wanted)) {
                Ok(None)
            } else {
                Err(Miss::Absent(format!(
                    "no element with text {}",
                    quoted(text)
                )))
            };
        }
        (_, Some(Control::Name { name, .. })) => name,
        _ => return Ok(None),
    };
    let name = fold(asked);
    let labelled = |matches: &dyn Fn(&str) -> bool| -> Vec<&Value> {
        let elements = data["elements"].as_array().into_iter().flatten();
        elements
            .filter(|e| e["display_only"] != true)
            .filter(|e| matches(&fold(e["label"].as_str().unwrap_or_default())))
            .collect()
    };
    let mut found = labelled(&|label| label == name);
    if found.is_empty() {
        found = labelled(&|label| starts_word(label, &name));
    }
    let edits = matches!(action, Action::Set(_) | Action::Type(_));
    // A visible control before a collapsed one, then one the action can use:
    // a field rather than its caption, a button rather than its icon.
    let usable: fn(&Value) -> bool = if edits { is_editable } else { is_control };
    for rule in [has_area, usable] {
        let kept: Vec<&Value> = found.iter().copied().filter(|e| rule(e)).collect();
        if found.len() > 1 && !kept.is_empty() {
            found = kept;
        }
    }
    match found[..] {
        [] if rows.any(|row| starts_word(&row, &name)) => Err(Miss::Refused(format!(
            "{} is shown but is not a control. No input sent. Use its point.",
            quoted(asked)
        ))),
        [] => Err(Miss::Absent(format!("no element named {}", quoted(asked)))),
        [element] => match element["element_token"].as_str() {
            Some(token) => Ok(Some(token.to_owned())),
            None => Err(Miss::Refused(format!(
                "{} cannot be addressed. No input sent. Use its point.",
                quoted(asked)
            ))),
        },
        _ => Err(Miss::Refused(AMBIGUOUS.into())),
    }
}

/// The caller's own words, short enough for one receipt line.
fn quoted(text: &str) -> String {
    let mut chars = text.trim().chars();
    let shown: String = chars.by_ref().take(120).collect();
    let cut = if chars.next().is_some() { "..." } else { "" };
    format!("\"{shown}{cut}\"")
}

fn fold(text: &str) -> String {
    text.trim().to_lowercase()
}

/// "ok" starts a word of "ok, continue" but not of "bookmark".
fn starts_word(text: &str, needle: &str) -> bool {
    text.match_indices(needle)
        .any(|(at, _)| !text[..at].ends_with(char::is_alphanumeric))
}

fn has_area(element: &Value) -> bool {
    ["w", "h"]
        .iter()
        .all(|side| element["frame"][side].as_f64().unwrap_or(1.0) > 0.0)
}

/// A role of any platform's tree as one word: "AXTextField", "text field".
fn role(element: &Value) -> String {
    let role = element["role"].as_str().unwrap_or_default();
    let role: String = role.chars().filter(char::is_ascii_alphanumeric).collect();
    let role = role.to_ascii_lowercase();
    role.strip_prefix("ax").unwrap_or(&role).to_owned()
}

fn is_editable(element: &Value) -> bool {
    matches!(
        role(element).as_str(),
        "textfield"
            | "textarea"
            | "textbox"
            | "edit"
            | "entry"
            | "input"
            | "searchfield"
            | "securetextfield"
            | "passwordtext"
            | "text"
            | "popupbutton"
            | "combobox"
            | "menubutton"
            | "dropdown"
            | "select"
            | "checkbox"
            | "checkbutton"
            | "check"
            | "slider"
    )
}

fn is_control(element: &Value) -> bool {
    !matches!(
        role(element).as_str(),
        "statictext" | "label" | "static" | "image" | "img" | "icon" | "group"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action(wire: Value) -> Action {
        serde_json::from_value(wire).unwrap()
    }

    fn click(name: &str) -> Action {
        action(json!({"click":{"name":name}}))
    }

    fn tree(elements: &[(&str, &str)]) -> Value {
        let elements: Vec<_> = elements
            .iter()
            .enumerate()
            .map(|(i, (role, label))| {
                json!({"role":role, "label":label, "element_token":format!("s1:{i}"),
                    "frame":{"x":0, "y":0, "w":10, "h":10}})
            })
            .collect();
        json!({"elements":elements, "tree_markdown":"- AXStaticText = \"Total: 42\"\n"})
    }

    fn token(action: &Action, data: &Value) -> Result<String, Miss> {
        find(action, data).map(Option::unwrap)
    }

    #[test]
    fn an_exact_name_wins_over_one_that_only_starts_a_word() {
        let data = tree(&[
            ("AXButton", "Save As"),
            ("AXButton", " save "),
            ("AXButton", "Bookmark"),
        ]);
        assert_eq!(token(&click("Save"), &data).unwrap(), "s1:1");
        assert_eq!(token(&click("as"), &data).unwrap(), "s1:0");
        assert!(matches!(token(&click("mark"), &data), Err(Miss::Absent(_))));
    }

    #[test]
    fn a_name_shared_with_its_caption_means_the_usable_control() {
        let data = tree(&[("AXStaticText", "Title"), ("AXTextField", "Title")]);
        assert_eq!(token(&click("Title"), &data).unwrap(), "s1:1");
        for edit in ["set", "type"] {
            let edit = action(json!({edit:{"name":"Title","value":"Draft"}}));
            assert_eq!(token(&edit, &data).unwrap(), "s1:1");
        }
        let mut data = tree(&[("push button", "Apply"), ("push button", "Apply")]);
        assert_eq!(
            token(&click("Apply"), &data),
            Err(Miss::Refused(AMBIGUOUS.into()))
        );
        data["elements"][0]["frame"]["h"] = json!(0);
        assert_eq!(token(&click("Apply"), &data).unwrap(), "s1:1");
    }

    #[test]
    fn shown_text_is_checked_but_never_clicked() {
        let data = tree(&[("AXButton", "Save")]);
        assert_eq!(
            find(&action(json!({"expect":"total: 42"})), &data),
            Ok(None)
        );
        assert!(matches!(
            token(&click("Total"), &data),
            Err(Miss::Refused(reason)) if reason.contains("point")
        ));
        let mut hidden = tree(&[("AXButton", "Save")]);
        hidden["elements"][0]["display_only"] = json!(true);
        assert!(matches!(
            token(&click("Save"), &hidden),
            Err(Miss::Absent(_))
        ));
        assert_eq!(find(&action(json!({"key":"tab"})), &data), Ok(None));
    }

    /// The live smoke test reads the first of these from the reply.
    #[test]
    fn a_miss_quotes_what_was_looked_for() {
        let data = tree(&[("AXButton", "Save")]);
        assert_eq!(
            find(&action(json!({"expect":"Count: -1"})), &data),
            Err(Miss::Absent("no element with text \"Count: -1\"".into()))
        );
        assert_eq!(
            token(&click("Send"), &data),
            Err(Miss::Absent("no element named \"Send\"".into()))
        );
        assert_eq!(quoted(&"x".repeat(121)).len(), 125);
    }
}
