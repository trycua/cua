// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A virtual modifier routes an entire operation away from native key delivery.
//! Only the live episode owns the text. No system clipboard backend is involved.

use crate::protocol::ToolResult;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edit {
    Copy,
    Cut,
    Paste,
    Invalid,
}

impl Edit {
    /// Even malformed virtual chords must never reach the ordinary key path.
    pub fn from_args(args: &Value) -> Option<Self> {
        let hotkey = args.get("keys").is_some();
        let keys = args[if hotkey { "keys" } else { "modifiers" }].as_array()?;
        let virtual_key = |v: &Value| {
            v.as_str()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("session"))
        };
        if !keys.iter().any(virtual_key) {
            return None;
        }
        let key = match keys.as_slice() {
            [modifier, key] if hotkey && virtual_key(modifier) => key,
            [_] if !hotkey => &args["key"],
            _ => return Some(Self::Invalid),
        };
        Some(
            match key
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str()
            {
                "c" => Self::Copy,
                "x" => Self::Cut,
                "v" => Self::Paste,
                _ => Self::Invalid,
            },
        )
    }
}

pub fn refusal(code: &str) -> ToolResult {
    let effect = if code == "session_clipboard_unverified" {
        "unverifiable"
    } else {
        "refused"
    };
    ToolResult::error(format!("Session clipboard: {code}")).with_structured(json!({
        "code": code, "effect": effect, "path": "session_clipboard"
    }))
}

#[derive(Default)]
pub struct SessionClipboard(Mutex<Option<String>>);

impl std::fmt::Debug for SessionClipboard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionClipboard([redacted])")
    }
}

pub struct Selection {
    pub value: String,
    pub selected: String,
    pub start_utf16: usize,
    pub length_utf16: usize,
}

impl SessionClipboard {
    pub fn for_call(args: &Value) -> Option<Arc<Self>> {
        crate::session::session_clipboard(args.get("_session_id")?.as_str()?)
    }

    /// Serialize clipboard changes within this episode, never across sessions.
    /// The adapter must replace only the selection and read the same field back.
    pub fn apply(
        &self,
        edit: Edit,
        field: Selection,
        replace: impl FnOnce(&str, &Selection) -> Result<String, &'static str>,
    ) -> Result<(), &'static str> {
        let mut slot = self.0.lock().map_err(|_| "session_clipboard_unavailable")?;
        let invalid = "session_clipboard_invalid_selection";
        let units: Vec<_> = field.value.encode_utf16().collect();
        let start = field.start_utf16;
        let end = start.checked_add(field.length_utf16).ok_or(invalid)?;
        if !units
            .get(start..end)
            .ok_or(invalid)?
            .iter()
            .copied()
            .eq(field.selected.encode_utf16())
        {
            return Err(invalid);
        }
        if field.selected.is_empty() && edit != Edit::Paste {
            return Err("session_clipboard_no_selection");
        }
        let replacement = match edit {
            Edit::Copy => {
                *slot = Some(field.selected);
                return Ok(());
            }
            Edit::Cut => "",
            Edit::Paste => slot.as_deref().ok_or("session_clipboard_empty")?,
            Edit::Invalid => return Err("session_clipboard_invalid_chord"),
        };
        let mut expected = String::from_utf16(&units[..start]).map_err(|_| invalid)?;
        expected.push_str(replacement);
        expected.push_str(&String::from_utf16(&units[end..]).map_err(|_| invalid)?);
        if expected == field.value {
            return Err("session_clipboard_no_change");
        }
        if replace(replacement, &field)? != expected {
            return Err("session_clipboard_unverified");
        }
        if edit == Edit::Cut {
            *slot = Some(field.selected);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{
        activate_or_revive_session_for_owner, end_session_for_owner, SessionClientKind,
        SessionTransport,
    };

    fn field(selected: &str) -> Selection {
        Selection {
            value: format!("😀{selected}!"),
            selected: selected.into(),
            start_utf16: 2,
            length_utf16: selected.encode_utf16().count(),
        }
    }

    #[test]
    fn clipboard_belongs_to_one_live_episode() {
        let open = |id: &str| {
            activate_or_revive_session_for_owner(
                id,
                Some(id),
                id,
                false,
                SessionTransport::McpHttp,
                SessionClientKind::Mcp,
                None,
            )
            .unwrap();
            SessionClipboard::for_call(&json!({"_session_id":id})).unwrap()
        };
        let a = "clipboard-episode-a";
        let b = "clipboard-episode-b";
        let first = open(a);
        let second = open(b);
        first
            .apply(Edit::Copy, field("private"), |_, _| unreachable!())
            .unwrap();
        let paste =
            |c: &SessionClipboard| c.apply(Edit::Paste, field(""), |s, _| Ok(format!("😀{s}!")));
        assert_eq!(paste(&second), Err("session_clipboard_empty"));
        assert_eq!(
            first.apply(Edit::Cut, field("lost"), |_, _| Ok("unchanged".into())),
            Err("session_clipboard_unverified")
        );
        first
            .apply(Edit::Paste, field("replace me"), |s, _| {
                assert_eq!(s, "private");
                Ok("😀private!".into())
            })
            .unwrap();
        first
            .apply(Edit::Cut, field("🍎"), |s, _| {
                assert_eq!(s, "");
                Ok("😀!".into())
            })
            .unwrap();
        first
            .apply(Edit::Paste, field(""), |s, _| {
                assert_eq!(s, "🍎");
                Ok("😀🍎!".into())
            })
            .unwrap();
        assert!(end_session_for_owner(a, a));
        assert!(SessionClipboard::for_call(&json!({"_session_id":a})).is_none());
        assert_eq!(paste(&open(a)), Err("session_clipboard_empty"));
        assert!(end_session_for_owner(a, a));
        assert!(end_session_for_owner(b, b));
    }

    #[test]
    fn refuses_inconsistent_or_empty_selections_before_writing() {
        let c = SessionClipboard::default();
        let cut = |s| c.apply(Edit::Cut, s, |_, _| unreachable!());
        assert_eq!(cut(field("")), Err("session_clipboard_no_selection"));
        for start_utf16 in [1, 3, usize::MAX] {
            assert_eq!(
                cut(Selection {
                    start_utf16,
                    ..field("x")
                }),
                Err("session_clipboard_invalid_selection")
            );
        }
    }

    #[test]
    fn virtual_modifier_is_opt_in_and_never_mixed_with_native_modifiers() {
        assert_eq!(Edit::from_args(&json!({"keys":["cmd","c"]})), None);
        assert_eq!(
            Edit::from_args(&json!({"modifiers":["ctrl"],"key":"v"})),
            None
        );
        assert_eq!(
            Edit::from_args(&json!({"keys":["session","C"]})),
            Some(Edit::Copy)
        );
        assert_eq!(
            Edit::from_args(&json!({"key":"x","modifiers":["session"]})),
            Some(Edit::Cut)
        );
        assert_eq!(
            Edit::from_args(&json!({"keys":["session","v"]})),
            Some(Edit::Paste)
        );
        assert_eq!(
            Edit::from_args(&json!({"keys":["session","cmd","v"]})),
            Some(Edit::Invalid)
        );
    }
}
