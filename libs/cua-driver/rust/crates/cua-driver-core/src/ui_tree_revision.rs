// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Per-window UI-tree revision (#3586).
//!
//! Every `get_window_state` tree read records its rendered rows with the
//! runtime's [`Observations`](crate::observations::Observations). A
//! window's `ui_tree_revision` stays the same while reads of the same view
//! (query, max_elements, max_depth) return the same rows, and moves to a new,
//! larger value when they change. A `since` read that answers `no_change`
//! therefore keeps the revision, and a `diff` moves it.
//!
//! An action may carry [`UI_TREE_REVISION_ARG`], the revision its target was
//! computed from. Dispatch reads it with [`parse`] and, once the action holds
//! its input lanes, checks it with [`check`]: the action is refused with
//! `stale_revision` before delivery when a later read of that window saw the
//! tree change, or when this driver has no revision for the window. The check
//! covers changes a read has observed: the window is not watched between
//! reads.

use serde_json::{json, Value};

use crate::observations::ReadLog;
use crate::protocol::ToolResult;

/// The per-call action argument and the `get_window_state` output field.
pub const UI_TREE_REVISION_ARG: &str = "ui_tree_revision";

/// Actions that accept [`UI_TREE_REVISION_ARG`].
pub const UI_TREE_REVISION_TOOLS: &[&str] = &[
    "click",
    "drag",
    "scroll",
    "type_text",
    "press_key",
    "set_value",
];

/// Whether `tool` accepts [`UI_TREE_REVISION_ARG`].
pub fn accepts(tool: &str) -> bool {
    UI_TREE_REVISION_TOOLS.contains(&tool)
}

/// The JSON schema of [`UI_TREE_REVISION_ARG`].
pub fn schema() -> Value {
    json!({
        "type": "integer",
        "minimum": 0,
        "description": "Revision from get_window_state. A later read showing changes, or a missing revision, causes stale_revision before input. Changes between reads are not monitored."
    })
}

/// Read an action's [`UI_TREE_REVISION_ARG`]. `Err` carries the
/// `invalid_arguments` refusal for a value that is not a non-negative integer.
pub fn parse(tool: &str, args: &Value) -> Result<Option<u64>, ToolResult> {
    let Some(value) = args.get(UI_TREE_REVISION_ARG) else {
        return Ok(None);
    };
    value.as_u64().map(Some).ok_or_else(|| {
        let detail = format!("ui_tree_revision must be a non-negative integer, got {value}");
        ToolResult::error(format!("{tool}: {detail}")).with_structured(json!({
            "code": "invalid_arguments",
            "tool": tool,
            "detail": detail,
        }))
    })
}

/// Check the revision an action was planned from against its target
/// window's current revision. `Err` carries the `stale_revision` refusal.
/// The window comes from `pid` + `window_id`, or from the read that produced
/// `element_token`.
pub(crate) fn check(
    reads: &dyn ReadLog,
    tool: &str,
    expected: u64,
    args: &Value,
) -> Result<(), ToolResult> {
    let window = match (
        args.get("pid").and_then(Value::as_i64),
        args.get("window_id").and_then(Value::as_u64),
    ) {
        // A pid no process can have names a window this driver never read.
        (Some(pid), Some(window_id)) => Some((i32::try_from(pid).unwrap_or(-1), window_id)),
        _ => args
            .get("element_token")
            .and_then(Value::as_str)
            .and_then(crate::element_token::parse_token)
            .and_then(|(snapshot, _)| reads.window_of(snapshot)),
    };
    let now = window.and_then(|window| reads.revision(window));
    if now == Some(expected) {
        return Ok(());
    }
    let (reason, message) = match (window, now) {
        (None, _) => (
            "unknown_window",
            format!(
                "{tool} refused: ui_tree_revision {expected} names no window. Pass pid and \
                 window_id, or an element_token from a get_window_state read this driver \
                 still remembers."
            ),
        ),
        (Some(_), None) => (
            "no_revision",
            format!(
                "{tool} refused: this driver has no ui_tree_revision for the window. Read it \
                 with get_window_state and plan the action from that read."
            ),
        ),
        (Some(_), Some(current)) => (
            "changed",
            format!(
                "{tool} refused: the window's tree changed since ui_tree_revision {expected} \
                 (now {current}). Read it again with get_window_state (since: <snapshot_id>) \
                 and plan the action from that read."
            ),
        ),
    };
    Err(ToolResult::error(message.clone()).with_structured(json!({
        "status": "refused",
        "refusal": {
            "code": "stale_revision",
            "message": message,
            "reason": reason,
            "expected": expected,
            "current": now,
        }
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::element_token::token_for;
    use crate::observations::Observations;
    use crate::window_state_view::ViewKey;

    fn view(max_elements: usize) -> ViewKey {
        ViewKey {
            query: None,
            max_elements,
            max_depth: None,
        }
    }

    const OK: &str = "- [1] Button \"OK\"";
    const DONE: &str = "- [1] Button \"Done\"";

    #[test]
    fn same_rows_keep_the_revision_and_changed_rows_move_it() {
        let store = Observations::<()>::new();
        let first = store.revise((1, 1), &view(250), OK);
        assert_eq!(store.revise((1, 1), &view(250), OK), first);
        let changed = store.revise((1, 1), &view(250), DONE);
        assert!(changed > first, "{changed} > {first}");
        assert_eq!(store.revision((1, 1)), Some(changed));
    }

    #[test]
    fn a_new_view_keeps_the_revision_and_its_own_change_moves_it() {
        let store = Observations::<()>::new();
        let short = "- [1] Button \"OK\" (short)";
        let first = store.revise((1, 1), &view(250), OK);
        assert_eq!(store.revise((1, 1), &view(10), short), first);
        // Alternating views with unchanged rows never moves it.
        assert_eq!(store.revise((1, 1), &view(250), OK), first);
        assert_eq!(store.revise((1, 1), &view(10), short), first);
        assert!(store.revise((1, 1), &view(10), DONE) > first);
    }

    #[test]
    fn windows_have_their_own_revisions() {
        let store = Observations::<()>::new();
        let a = store.revise((1, 1), &view(250), OK);
        let b = store.revise((1, 2), &view(250), OK);
        assert_ne!(a, b);
        assert_eq!(store.revision((1, 1)), Some(a));
        assert_eq!(store.revision((1, 3)), None);
    }

    fn refusal(result: ToolResult) -> Value {
        assert_eq!(result.is_error, Some(true));
        result.structured_content.unwrap()["refusal"].clone()
    }

    #[test]
    fn a_current_revision_passes_and_a_moved_one_is_refused() {
        let store = Observations::<()>::new();
        let token = token_for(store.publish(1, 7, ()), 1);
        let planned = store.revise((1, 7), &view(250), OK);
        let targets = [
            json!({"pid": 1, "window_id": 7}),
            json!({"element_token": token}),
        ];
        for args in &targets {
            assert!(check(&store, "click", planned, args).is_ok());
        }

        // The window is found from the token after its snapshot is replaced.
        store.publish(1, 7, ());
        let now = store.revise((1, 7), &view(250), DONE);
        for args in &targets {
            let r = refusal(check(&store, "click", planned, args).unwrap_err());
            assert_eq!(r["code"], "stale_revision");
            assert_eq!(r["reason"], "changed");
            assert_eq!(r["expected"], planned);
            assert_eq!(r["current"], now);
        }
    }

    #[test]
    fn an_unread_or_unnamed_window_is_refused() {
        let store = Observations::<()>::new();
        for pid in [1_i64, i64::MAX] {
            let args = json!({"pid": pid, "window_id": 1});
            let r = refusal(check(&store, "click", 5, &args).unwrap_err());
            assert_eq!(r["code"], "stale_revision");
            assert_eq!(r["reason"], "no_revision");
            assert_eq!(r["current"], Value::Null);
        }
        let args = json!({"element_token": "s000910f:1"});
        let r = refusal(check(&store, "press_key", 5, &args).unwrap_err());
        assert_eq!(r["code"], "stale_revision");
        assert_eq!(r["reason"], "unknown_window");
    }

    #[test]
    fn parse_reads_the_argument_and_refuses_malformed_values() {
        assert_eq!(parse("click", &json!({})).unwrap(), None);
        assert_eq!(
            parse("click", &json!({"ui_tree_revision": 7})).unwrap(),
            Some(7)
        );
        for value in [json!(-1), json!("3"), json!(1.5), json!(null)] {
            let result = parse("click", &json!({"ui_tree_revision": value})).unwrap_err();
            assert_eq!(
                result.structured_content.unwrap()["code"],
                "invalid_arguments",
                "{value}"
            );
        }
    }
}
