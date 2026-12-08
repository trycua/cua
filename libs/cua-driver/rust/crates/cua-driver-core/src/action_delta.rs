// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The post-action state delta: what a single action tool returns, in the
//! same reply, about how its window changed.
//!
//! Without it a model clicks, gets "sent, effect not verified" and then spends
//! a second round trip on `get_window_state({since:"latest"})`. With it the
//! dispatch boundary performs that read itself, through the same accessibility
//! path as `get_window_state` (so it never foregrounds anything), and attaches
//! the result as `state_delta`. Only a successful, unbatched action of a
//! [`TOOLS`] tool gets one; a batch has `run_steps`'s `observe` for this. The
//! caller opts out per call with `state_delta:false`.
//!
//! The read replays the view (query, node budget, depth) of the window's last
//! read, so `since:"latest"` finds a baseline and returns a small diff instead
//! of a full tree. A window without a remembered read has nothing to diff
//! against and gets `status:"no_baseline"` and no read.
//!
//! Cost is bounded: one tree read (tens of ms), at most one more
//! [`SETTLE_RETRY`] later when the first read saw nothing change, and text of
//! at most [`MAX_TEXT_CHARS`] characters.

use std::time::Duration;

use serde_json::{json, Value};

use crate::protocol::{Content, ToolResult};

/// The per-call argument name.
pub const STATE_DELTA_ARG: &str = "state_delta";

/// Single action tools whose reply carries the delta.
pub const TOOLS: &[&str] = &[
    "click",
    "double_click",
    "right_click",
    "drag",
    "scroll",
    "type_text",
    "press_key",
    "hotkey",
    "set_value",
];

/// Longest delta text attached to a reply, in characters.
pub const MAX_TEXT_CHARS: usize = 1500;

/// How long to wait before the single re-read when the first one saw no
/// change: the application may not have repainted yet.
pub const SETTLE_RETRY: Duration = Duration::from_millis(80);

/// Whether `tool` accepts [`STATE_DELTA_ARG`].
pub fn accepts(tool: &str) -> bool {
    TOOLS.contains(&tool)
}

/// How much of the delta a reply carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// No delta.
    Off,
    /// A one-line summary and the few changed rows, only when the reply
    /// would otherwise send the model to a follow-up read (default).
    Compact,
    /// The capped diff text, on every action.
    Full,
}

/// The JSON schema of [`STATE_DELTA_ARG`].
pub fn schema() -> Value {
    json!({
        "oneOf": [{"type": "boolean"}, {"type": "string", "enum": ["full"]}],
        "description": "Default true: when an action is unconfirmed, the reply carries \
                        `state_delta` (changed-row counts, the few changed rows, the new \
                        snapshot_id, window_set_changed) instead of sending you to \
                        get_window_state. \"full\" always returns the capped diff text. false \
                        returns the bare action result."
    })
}

/// Read the caller's choice. `Err` carries the message and structured content
/// of the `invalid_arguments` refusal.
pub fn requested(tool: &str, args: &Value) -> Result<Mode, (String, Value)> {
    match args.get(STATE_DELTA_ARG) {
        None | Some(Value::Bool(true)) => Ok(Mode::Compact),
        Some(Value::Bool(false)) => Ok(Mode::Off),
        Some(Value::String(s)) if s == "full" => Ok(Mode::Full),
        Some(other) => {
            let detail = format!("state_delta must be true, false or \"full\", got {other}");
            Err((
                format!("{tool}: {detail}"),
                json!({ "code": "invalid_arguments", "tool": tool, "detail": detail }),
            ))
        }
    }
}

/// Whether the reply still sends the model to `get_window_state` with
/// `since:"latest"`: the one situation in which a delta replaces a read.
pub fn has_reread_pointer(result: &ToolResult) -> bool {
    result
        .structured_content
        .as_ref()
        .and_then(|s| s.get("next_call"))
        .is_some_and(|next| {
            next.get("tool").and_then(Value::as_str) == Some("get_window_state")
                && next
                    .get("arguments")
                    .and_then(|a| a.get("since"))
                    .and_then(Value::as_str)
                    == Some("latest")
        })
}

/// Most changed rows a compact delta lists, and the longest row.
pub const COMPACT_MAX_ROWS: usize = 4;
pub const COMPACT_ROW_CHARS: usize = 140;

/// The window named by `pid` and `window_id` in `args`.
pub fn window_of_args(args: &Value) -> Option<(i32, u64)> {
    let pid = args.get("pid").and_then(Value::as_i64)?;
    let window = args.get("window_id").and_then(Value::as_u64)?;
    Some((i32::try_from(pid).ok()?, window))
}

/// What to do after the action, decided before it runs.
pub enum Plan {
    /// The action names no window and no live token.
    NoWindow,
    /// The window has no earlier read to diff against.
    NoBaseline { pid: i32, window_id: u64 },
    /// Re-read `view` of the window; `before` is the process's window ids
    /// before the action, when the platform listed them.
    Read {
        pid: i32,
        window_id: u64,
        view: crate::window_state_view::ViewKey,
        before: Option<std::collections::BTreeSet<u64>>,
    },
}

/// The window ids a `list_windows` result names; `None` for an error or an
/// unrecognizable result.
pub fn window_ids(list: &ToolResult) -> Option<std::collections::BTreeSet<u64>> {
    if list.is_error == Some(true) {
        return None;
    }
    let windows = list
        .structured_content
        .as_ref()?
        .get("windows")?
        .as_array()?;
    Some(
        windows
            .iter()
            .filter_map(|w| w.get("window_id").and_then(Value::as_u64))
            .collect(),
    )
}

/// The reply of an action that named no window.
pub fn attach_skipped(result: &mut ToolResult) {
    attach(
        result,
        json!({ "status": "skipped", "reason": "no_window", "window_set_changed": false }),
        "state_delta: skipped (the action named no window_id or element_token); \
         get_window_state for the new state."
            .to_owned(),
    );
}

/// The reply for a window with no earlier read.
pub fn attach_no_baseline(result: &mut ToolResult, pid: i32, window_id: u64) {
    attach(
        result,
        json!({
            "status": "no_baseline",
            "window_set_changed": false,
            "next_call": {
                "tool": "get_window_state",
                "arguments": { "pid": pid, "window_id": window_id },
            },
        }),
        "state_delta: no baseline (this window has no earlier read to diff against); \
         get_window_state for the new state."
            .to_owned(),
    );
}

/// The `get_window_state` arguments that replay `view` against the window's
/// latest read.
pub fn read_args(
    pid: i32,
    window_id: u64,
    view: &crate::window_state_view::ViewKey,
    session: Option<&str>,
) -> Value {
    let mut read = json!({
        "pid": pid,
        "window_id": window_id,
        "since": crate::window_state_view::SINCE_LATEST,
        "include_screenshot": false,
        "max_elements": view.max_elements,
    });
    if let Some(query) = &view.query {
        read["query"] = json!(query);
    }
    if let Some(depth) = view.max_depth {
        read["max_depth"] = json!(depth);
    }
    if let Some(session) = session {
        read["session"] = json!(session);
    }
    read
}

/// Cut `text` to at most `max` characters at a line boundary. The flag says
/// whether anything was cut.
pub fn cap_text(text: &str, max: usize) -> (String, bool) {
    if text.chars().count() <= max {
        return (text.to_owned(), false);
    }
    let cut: String = text.chars().take(max).collect();
    let end = cut.rfind('\n').unwrap_or(cut.len());
    (cut[..end].to_owned(), true)
}

/// The status a read reports: its `since_status`, or `error`.
pub fn status_of(read: &ToolResult) -> String {
    if read.is_error == Some(true) {
        return "error".to_owned();
    }
    read.structured_content
        .as_ref()
        .and_then(|s| s.get("since_status"))
        .and_then(Value::as_str)
        .unwrap_or("full")
        .to_owned()
}

/// Whether a read saw nothing change, so a re-read after a settle is worth it.
pub fn is_unchanged(read: &ToolResult) -> bool {
    status_of(read) == "no_change"
}

/// Build the structured `state_delta` and the text block for `read`.
pub fn render(
    read: &ToolResult,
    pid: i32,
    window_id: u64,
    window_set_changed: bool,
    settled_ms: u64,
    mode: Mode,
) -> (Value, String) {
    let status = status_of(read);
    let structured = read.structured_content.clone().unwrap_or(Value::Null);
    let mut delta = json!({
        "status": status,
        "window_set_changed": window_set_changed,
        "settled_ms": settled_ms,
    });
    if status == "error" {
        delta["next_call"] = json!({
            "tool": "get_window_state",
            "arguments": { "pid": pid, "window_id": window_id, "since": "latest" },
        });
        let message = read
            .content
            .iter()
            .find_map(|c| match c {
                Content::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .unwrap_or("");
        let (message, _) = cap_text(message, 300);
        delta["message"] = json!(message);
        return (delta, format!("state_delta: read failed ({message})"));
    }
    for key in [
        "snapshot_id",
        "ui_tree_revision",
        "since",
        "diff_counts",
        "focused_element",
    ] {
        if let Some(value) = structured.get(key) {
            delta[key] = value.clone();
        }
    }
    if mode == Mode::Compact {
        return render_compact(
            delta,
            &structured,
            &status,
            pid,
            window_id,
            window_set_changed,
        );
    }
    let body: String = read
        .content
        .iter()
        .filter_map(|c| match c {
            Content::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let (body, truncated) = cap_text(&body, MAX_TEXT_CHARS);
    delta["truncated"] = json!(truncated);
    if truncated {
        delta["next_call"] = json!({
            "tool": "get_window_state",
            "arguments": { "pid": pid, "window_id": window_id },
        });
    }
    let mut text = format!("state_delta ({status}):\n{body}");
    if truncated {
        text.push_str("\n... cut; get_window_state for the rest.");
    }
    if window_set_changed {
        text.push_str(
            "\nThe action opened or changed a window (a dialog, sheet, menu or new window): see \
             new_windows, and list_windows for the set.",
        );
    }
    (delta, text)
}

/// The compact form: one summary line, then the changed rows when there are
/// few of them.
fn render_compact(
    mut delta: Value,
    structured: &Value,
    status: &str,
    pid: i32,
    window_id: u64,
    window_set_changed: bool,
) -> (Value, String) {
    let sid = structured
        .get("snapshot_id")
        .and_then(Value::as_str)
        .unwrap_or("?");
    let count = |key: &str| {
        structured
            .get("diff_counts")
            .and_then(|c| c.get(key))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    let (added, changed, removed) = (count("added"), count("changed"), count("removed"));
    let rows: Vec<String> = structured
        .get("tree_diff")
        .and_then(Value::as_str)
        .map(|diff| {
            diff.lines()
                .filter(|l| l.starts_with("+ ") || l.starts_with("~ ") || l.starts_with("- "))
                .map(|l| cap_text(l, COMPACT_ROW_CHARS).0)
                .collect()
        })
        .unwrap_or_default();
    let mut text = match status {
        "no_change" => format!("state_delta: no change (snapshot {sid})."),
        "diff" => format!(
            "state_delta: {added} added, {changed} changed, {removed} removed (snapshot {sid}; \
             tokens {sid}:N)."
        ),
        other => format!(
            "state_delta: the window changed too much to summarise ({other}); \
             get_window_state for it."
        ),
    };
    let show = status == "diff" && !rows.is_empty() && rows.len() <= COMPACT_MAX_ROWS;
    if show {
        text.push('\n');
        text.push_str(&rows.join("\n"));
    } else if status == "diff" {
        text.push_str(" Too many rows to list: state_delta:\"full\" or get_window_state.");
    }
    if window_set_changed {
        text.push_str(" A window opened or closed (dialog, sheet or menu): list_windows.");
    }
    delta["snapshot_id"] = json!(sid);
    delta["truncated"] = json!(status == "diff" && !show);
    if status != "diff" && status != "no_change" {
        delta["next_call"] = json!({
            "tool": "get_window_state",
            "arguments": { "pid": pid, "window_id": window_id },
        });
    }
    delta["window_set_changed"] = json!(window_set_changed);
    (delta, text)
}

/// Attach `delta` and `text` to the action's `result`. When the result still
/// points at the read the delta replaces (`next_call` of get_window_state with
/// `since:"latest"`), that pointer is dropped and the hint says so.
pub fn attach(result: &mut ToolResult, delta: Value, text: String) {
    result.content.push(Content::text(text));
    let map = match result.structured_content.as_mut() {
        Some(Value::Object(map)) => map,
        _ => {
            result.structured_content = Some(json!({}));
            result
                .structured_content
                .as_mut()
                .and_then(Value::as_object_mut)
                .expect("object")
        }
    };
    map.insert(STATE_DELTA_ARG.to_owned(), delta);
}

/// Drop the "re-read with get_window_state since:latest" pointer an action
/// result carries, now that its `state_delta` is that read. Run after the
/// recovery hint is added.
pub fn retire_reread_pointer(result: &mut ToolResult) {
    let Some(Value::Object(map)) = result.structured_content.as_mut() else {
        return;
    };
    let status = map
        .get(STATE_DELTA_ARG)
        .and_then(|d| d.get("status"))
        .and_then(Value::as_str);
    // Only a delivered read replaces the pointer; with no read the model
    // still has to make it.
    if matches!(status, None | Some("error" | "no_baseline" | "skipped")) {
        return;
    }
    let is_reread = map.get("next_call").is_some_and(|next| {
        next.get("tool").and_then(Value::as_str) == Some("get_window_state")
            && next
                .get("arguments")
                .and_then(|a| a.get("since"))
                .and_then(Value::as_str)
                == Some("latest")
    });
    if !is_reread {
        return;
    }
    map.remove("next_call");
    if let Some(Value::String(hint)) = map.get_mut("hint") {
        hint.push_str(" This reply's state_delta is that read; do not repeat it.");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omitted_and_true_ask_for_the_delta_false_opts_out() {
        assert_eq!(requested("click", &json!({})).unwrap(), Mode::Compact);
        assert_eq!(
            requested("click", &json!({"state_delta": true})).unwrap(),
            Mode::Compact
        );
        assert_eq!(
            requested("click", &json!({"state_delta": false})).unwrap(),
            Mode::Off
        );
        assert_eq!(
            requested("click", &json!({"state_delta": "full"})).unwrap(),
            Mode::Full
        );
    }

    #[test]
    fn a_non_boolean_is_refused_with_the_exact_detail() {
        for (value, shown) in [
            (json!("no"), "\"no\""),
            (json!(0), "0"),
            (json!(null), "null"),
        ] {
            let (message, structured) =
                requested("click", &json!({"state_delta": value})).unwrap_err();
            let detail = format!("state_delta must be true, false or \"full\", got {shown}");
            assert_eq!(message, format!("click: {detail}"));
            assert_eq!(
                structured,
                json!({"code": "invalid_arguments", "tool": "click", "detail": detail})
            );
        }
    }

    #[test]
    fn the_read_replays_the_last_view() {
        let view = crate::window_state_view::ViewKey {
            query: Some("Save".into()),
            max_elements: 40,
            max_depth: Some(6),
        };
        let args = read_args(7, 9, &view, Some("s1"));
        assert_eq!(
            args,
            json!({"pid": 7, "window_id": 9, "since": "latest", "include_screenshot": false,
                   "max_elements": 40, "query": "Save", "max_depth": 6, "session": "s1"})
        );
    }

    #[test]
    fn text_is_cut_at_a_line_boundary() {
        let text = "aaaa\nbbbb\ncccc";
        assert_eq!(cap_text(text, 100), (text.to_owned(), false));
        assert_eq!(cap_text(text, 11), ("aaaa\nbbbb".to_owned(), true));
    }

    #[test]
    fn only_a_reply_that_sends_the_model_to_a_reread_gets_a_compact_delta() {
        let reread = json!({"tool": "get_window_state",
            "arguments": {"pid": 7, "window_id": 9, "since": "latest"}});
        let with = ToolResult::text("sent").with_structured(json!({"next_call": reread}));
        assert!(has_reread_pointer(&with));
        let confirmed = ToolResult::text("done").with_structured(json!({"effect": "confirmed"}));
        assert!(!has_reread_pointer(&confirmed));
        let other = ToolResult::text("sent").with_structured(json!({"next_call":
            {"tool": "list_windows", "arguments": {"pid": 7}}}));
        assert!(!has_reread_pointer(&other));
        let full_read = ToolResult::text("sent").with_structured(json!({"next_call":
            {"tool": "get_window_state", "arguments": {"pid": 7, "window_id": 9}}}));
        assert!(!has_reread_pointer(&full_read));
    }

    #[test]
    fn the_compact_delta_is_one_line_plus_a_few_rows() {
        let read = ToolResult::text("ignored").with_structured(json!({
            "snapshot_id": "s00000002", "since_status": "diff",
            "diff_counts": {"added": 1, "changed": 1, "removed": 0},
            "tree_diff": "since s00000001: 1 added, 1 changed, 0 removed.\n+ [3] AXButton \"Clear\"\n~ AXStaticText = \"7\"",
        }));
        let (delta, text) = render(&read, 7, 9, false, 5, Mode::Compact);
        assert_eq!(
            text,
            "state_delta: 1 added, 1 changed, 0 removed (snapshot s00000002; tokens \
             s00000002:N).\n+ [3] AXButton \"Clear\"\n~ AXStaticText = \"7\""
        );
        assert_eq!(delta["truncated"], false);
        assert_eq!(delta["snapshot_id"], "s00000002");

        // Too many rows: counts only, and where to expand.
        let rows: String = (0..9)
            .map(|i| format!("~ [{i}] AXButton \"b\"\n"))
            .collect();
        let many = ToolResult::text("x").with_structured(json!({
            "snapshot_id": "s00000003", "since_status": "diff",
            "diff_counts": {"added": 0, "changed": 9, "removed": 0},
            "tree_diff": format!("since s00000002: 0 added, 9 changed, 0 removed.\n{rows}"),
        }));
        let (delta, text) = render(&many, 7, 9, true, 5, Mode::Compact);
        assert_eq!(
            text,
            "state_delta: 0 added, 9 changed, 0 removed (snapshot s00000003; tokens \
             s00000003:N). Too many rows to list: state_delta:\"full\" or get_window_state. \
             A window opened or closed (dialog, sheet or menu): list_windows."
        );
        assert_eq!(delta["truncated"], true);
        assert_eq!(delta["window_set_changed"], true);

        let same = ToolResult::text("x")
            .with_structured(json!({"snapshot_id": "s4", "since_status": "no_change"}));
        assert_eq!(
            render(&same, 7, 9, false, 0, Mode::Compact).1,
            "state_delta: no change (snapshot s4)."
        );
    }

    #[test]
    fn window_ids_come_from_a_list_windows_result() {
        let list = ToolResult::text("2 windows").with_structured(
            json!({"windows": [{"window_id": 3}, {"window_id": 9}, {"title": "x"}]}),
        );
        assert_eq!(window_ids(&list), Some([3, 9].into()));
        assert_eq!(window_ids(&ToolResult::error("no")), None);
        assert_eq!(window_ids(&ToolResult::text("?")), None);
    }

    #[test]
    fn a_diff_read_becomes_a_capped_delta() {
        let read =
            ToolResult::text("window_id=9 pid=7 snapshot_id=s00000002\n~ [3] AXButton \"Go\"")
                .with_structured(json!({"snapshot_id": "s00000002", "since_status": "diff",
                "since": "s00000001", "diff_counts": {"added": 0, "changed": 1, "removed": 0}}));
        let (delta, text) = render(&read, 7, 9, true, 80, Mode::Full);
        assert_eq!(delta["status"], "diff");
        assert_eq!(delta["snapshot_id"], "s00000002");
        assert_eq!(delta["window_set_changed"], true);
        assert_eq!(delta["truncated"], false);
        assert_eq!(delta["settled_ms"], 80);
        assert!(text.starts_with("state_delta (diff):\n"), "{text}");
        assert!(text.contains("list_windows"), "{text}");
    }

    #[test]
    fn a_long_read_is_truncated_and_points_at_the_full_read() {
        let body: String = (0..400)
            .map(|i| format!("+ [{i}] AXButton \"b{i}\"\n"))
            .collect();
        let read = ToolResult::text(body).with_structured(
            json!({"snapshot_id": "s00000003", "since_status": "too_much_changed"}),
        );
        let (delta, text) = render(&read, 7, 9, false, 0, Mode::Full);
        assert_eq!(delta["truncated"], true);
        assert_eq!(delta["status"], "too_much_changed");
        assert_eq!(
            delta["next_call"],
            json!({"tool": "get_window_state", "arguments": {"pid": 7, "window_id": 9}})
        );
        assert!(
            text.chars().count() < MAX_TEXT_CHARS + 120,
            "{}",
            text.len()
        );
    }

    #[test]
    fn a_failed_read_says_so_and_points_at_the_read() {
        let read = ToolResult::error("get_window_state: window gone");
        let (delta, text) = render(&read, 7, 9, false, 0, Mode::Full);
        assert_eq!(delta["status"], "error");
        assert_eq!(delta["message"], "get_window_state: window gone");
        assert_eq!(
            text,
            "state_delta: read failed (get_window_state: window gone)"
        );
        assert_eq!(delta["next_call"]["tool"], "get_window_state");
    }

    #[test]
    fn the_reread_pointer_is_retired_only_when_the_delta_replaces_it() {
        let reread = json!({"tool": "get_window_state",
            "arguments": {"pid": 7, "window_id": 9, "since": "latest"}});
        let mut result = ToolResult::text("sent")
            .with_structured(json!({"hint": "Read what changed.", "next_call": reread.clone()}));
        attach(
            &mut result,
            json!({"status": "diff"}),
            "state_delta (diff):\n".into(),
        );
        retire_reread_pointer(&mut result);
        let s = result.structured_content.unwrap();
        assert!(s.get("next_call").is_none());
        assert_eq!(
            s["hint"],
            "Read what changed. This reply's state_delta is that read; do not repeat it."
        );

        let mut errored =
            ToolResult::text("sent").with_structured(json!({"next_call": reread.clone()}));
        attach(&mut errored, json!({"status": "error"}), "x".into());
        retire_reread_pointer(&mut errored);
        assert_eq!(errored.structured_content.unwrap()["next_call"], reread);
    }
}
