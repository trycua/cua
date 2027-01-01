// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Find the control an action names, or the text an `expect` waits for, in
//! fresh reads of the view's window. The element token found is then sent
//! through the same dispatch as a numbered row. The reads use the lookup
//! session and `full_output`, so they never replace the view's numbered rows
//! or the baseline of a later diff.

use super::{call, program::Action, program::Control, structured, Driver, View};
use anyhow::Result;
use cua_driver_core::{desktop_state::desktop, typed_text::normalize_newlines};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::time::Instant;

const CONTROL_WAIT: Duration = Duration::from_secs(3);
const TEXT_WAIT: Duration = Duration::from_millis(1500);
/// First pause after a change, for a control that joins the tree just after
/// the change that announced it. Every quiet pause after it is twice as long.
const FIRST_PAUSE: Duration = Duration::from_millis(15);
/// Longest pause of a window whose changes nobody reports.
const UNWATCHED_PAUSE: Duration = Duration::from_millis(100);
/// Longest pause of one whose changes end the pause: a tree can also change
/// without a repaint.
const WATCHED_PAUSE: Duration = Duration::from_millis(400);
const AMBIGUOUS: &str = "Ambiguous name. No input sent for this action. Choose a numbered row \
                         from the new view or use a more exact name.";

#[derive(Debug, PartialEq)]
enum Miss {
    /// A later read can still show it.
    Absent(String),
    Refused(String),
}

/// The pause between two reads. A change ends it early.
struct Pauses(Duration);

impl Pauses {
    /// The next pause, after a read that took `cost`. `changed` when the
    /// desktop changed since the last one began. A slow tree is read no more
    /// often than it takes.
    fn next(&mut self, changed: bool, watched: bool, cost: Duration) -> Duration {
        let longest = if watched {
            WATCHED_PAUSE
        } else {
            UNWATCHED_PAUSE
        };
        if changed {
            self.0 = FIRST_PAUSE;
        }
        let pause = self.0.min(longest);
        self.0 = pause * 2;
        pause.max(cost.min(UNWATCHED_PAUSE))
    }
}

/// Wait for what `action` names. Puts the control's token in `step`, or
/// returns why the action must not run. `streamed` when every repaint of the
/// window reaches the desktop state.
pub(super) async fn resolve(
    driver: &Driver,
    view: &View,
    action: &Action,
    step: &mut Value,
    deadline: Instant,
    streamed: bool,
) -> Result<Option<String>> {
    let wait = match (action, action.control()) {
        (Action::Expect(_), _) => TEXT_WAIT,
        (_, Some(Control::Name { .. })) => CONTROL_WAIT,
        _ => return Ok(None),
    };
    let begun = Instant::now();
    let end = (begun + wait).min(deadline);
    let mut pauses = Pauses(FIRST_PAUSE);
    let mut seen = desktop().snapshot().sequence;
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
        // Read again only when that read can still finish in time.
        let cost = started.elapsed();
        let left = end
            .saturating_duration_since(Instant::now())
            .saturating_sub(cost);
        if left.is_zero() {
            let waited = begun.elapsed().as_millis();
            return Ok(Some(format!("{miss} (waited {waited} ms)")));
        }
        let changed = std::mem::replace(&mut seen, before.sequence) != before.sequence;
        let pause = pauses.next(changed, streamed && before.connected, cost);
        desktop().changed_since(before, pause.min(left)).await;
    }
}

/// The token of the one control `action` names in this read, or `None` when
/// the text it expects is shown.
fn find(action: &Action, data: &Value) -> Result<Option<String>, Miss> {
    let rows = data["tree_markdown"].as_str().unwrap_or_default().lines();
    let mut rows = rows.map(fold).filter(|row| row.starts_with("- "));
    let asked = match (action, action.control()) {
        (Action::Expect(text), _) => {
            let wanted = fold(&normalize_newlines(text));
            return if rows.any(|row| row.contains(&wanted)) || in_multiline_text(data, &wanted) {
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

/// Whether an element's multi-line text contains `wanted`. Only the first line
/// of such a text is on its `- ` row, and the lines after it look like the
/// notes below the tree, so the structured rows are searched instead.
fn in_multiline_text(data: &Value, wanted: &str) -> bool {
    ["elements", "observations"]
        .into_iter()
        .filter_map(|rows| data[rows].as_array())
        .flatten()
        .flat_map(|row| ["label", "value", "title", "description"].map(|key| row[key].as_str()))
        .flatten()
        .filter(|text| text.contains(['\n', '\r']))
        .any(|text| fold(&normalize_newlines(text)).contains(wanted))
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

    /// The reply comes from the driver's own renderer, so the rows are split
    /// into lines as in a real read.
    #[test]
    fn expected_text_is_found_on_any_line_of_a_multi_line_element() {
        use cua_driver_contract::Platform;
        use cua_driver_core::accessibility::{Node, Projection, TreeText};

        let note = Node {
            index: Some(0),
            role: "text area",
            label: Some("Notes"),
            name: Some("Notes"),
            value: Some("Buy milk\r\n\r\nCall Ada\rDone"),
            ..Node::default()
        };
        let toggle = Node {
            index: Some(1),
            role: "check box",
            label: Some("Wrap"),
            name: Some("Wrap"),
            value_description: Some("enabled"),
            ..Node::default()
        };
        let caption = Node {
            role: "label",
            label: Some("Saved\nJust now"),
            name: Some("Saved\nJust now"),
            ..Node::default()
        };
        for platform in [Platform::Macos, Platform::Windows, Platform::Linux] {
            let nodes = [note.clone(), toggle.clone(), caption.clone()];
            let rows = nodes.each_ref().map(|node| (0, node.text(platform)));
            let markdown = TreeText::of(&rows).out_of_view(4).to_string();
            let mut data = json!({});
            Projection::new(nodes, Some(1), None, None, false)
                .publish(&mut data, platform, markdown, true);
            let expect = |text: &str| find(&action(json!({"expect":text})), &data);
            for shown in [
                "buy milk",
                "Call Ada",
                "done",
                "Call Ada\nDone",
                "Call Ada\r\nDone",
                "just now",
            ] {
                assert_eq!(expect(shown), Ok(None), "{shown:?}");
            }
            // The note below the tree is not text of the window.
            for absent in ["Call Bob", "scrolled out of view", "Done\nCall Ada"] {
                assert!(matches!(expect(absent), Err(Miss::Absent(_))), "{absent:?}");
            }
        }
    }

    #[test]
    fn pauses_grow_while_nothing_changes_and_start_over_on_a_change() {
        let ms = Duration::from_millis;
        let mut pauses = Pauses(FIRST_PAUSE);
        let mut quiet = |changed, watched| pauses.next(changed, watched, Duration::ZERO);
        let unwatched = [15, 30, 60, 100, 100].map(ms);
        assert_eq!([(); 5].map(|()| quiet(false, false)), unwatched);
        assert_eq!(quiet(true, true), ms(15));
        let watched = [30, 60, 120, 240, 400, 400].map(ms);
        assert_eq!([(); 6].map(|()| quiet(false, true)), watched);
        // Reports that stop bring the short pauses back at once.
        assert_eq!(quiet(false, false), ms(100));
        // A slow tree is not read back to back, nor put off by its cost.
        assert_eq!(pauses.next(true, true, ms(70)), ms(70));
        assert_eq!(pauses.next(true, true, ms(900)), ms(100));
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
