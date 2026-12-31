// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What the dispatch boundary tells the cursor overlay about each tool call.
//!
//! Events follow authorization and scope validation. Failures and a missing
//! subscriber are intentionally invisible to the tool result.

use cua_driver_contract::{classify_cursor_semantics, CursorAction, CursorBadgeSelection};
use serde_json::Value;
use std::sync::{Arc, OnceLock, RwLock};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorEvent {
    SetSessionLabel {
        session: String,
        label: String,
    },
    /// Initial `start_session.cursor_badge.show_session_label`. Not emitted
    /// when the call omits it, so the session keeps its current value.
    SetSessionLabelVisible {
        session: String,
        visible: bool,
    },
    /// The session began or finished an action, so its cursor is not idle.
    Action {
        session: String,
        /// What the session began to do. `None` when it finished.
        doing: Option<CursorAction>,
    },
}

pub trait CursorEventSink: Send + Sync + 'static {
    fn emit(&self, event: CursorEvent);
}

impl<F> CursorEventSink for F
where
    F: Fn(CursorEvent) + Send + Sync + 'static,
{
    fn emit(&self, event: CursorEvent) {
        self(event);
    }
}

fn sink_slot() -> &'static RwLock<Option<Arc<dyn CursorEventSink>>> {
    static SLOT: OnceLock<RwLock<Option<Arc<dyn CursorEventSink>>>> = OnceLock::new();
    SLOT.get_or_init(|| RwLock::new(None))
}

/// Install the process-owned overlay sink. Reinstalling replaces a stale sink
/// from an embedded runtime that has already shut down.
pub fn install_cursor_event_sink(sink: Arc<dyn CursorEventSink>) {
    *sink_slot()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(sink);
}

pub fn clear_cursor_event_sink() {
    *sink_slot()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

fn explicit_session(args: &Value) -> Option<String> {
    args.get("session")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|session| !session.is_empty())
        .map(ToOwned::to_owned)
}

pub fn begin_tool(name: &str, args: &Value) -> Option<String> {
    begin_tool_with(name, args, emit)
}

fn begin_tool_with(name: &str, args: &Value, mut emit: impl FnMut(CursorEvent)) -> Option<String> {
    let session = explicit_session(args)?;
    Activity::decode(name, args).begin(&session, None, &mut emit)
}

#[derive(Clone, Copy)]
pub(crate) struct Activity {
    doing: Option<CursorAction>,
    show_label: Option<bool>,
}

impl Activity {
    /// Direct inventory, permission and process operations are all cursor
    /// actions. Only a wire start_session can set an initial badge.
    pub(crate) const ACTION: Self = Self {
        doing: Some(CursorAction::App),
        show_label: None,
    };

    pub(crate) fn decode(name: &str, args: &Value) -> Self {
        let show_label = if name == "start_session" {
            args.get("cursor_badge")
                .cloned()
                .and_then(|v| serde_json::from_value::<CursorBadgeSelection>(v).ok())
                .and_then(|badge| badge.show_session_label)
        } else {
            None
        };
        Self {
            doing: classify_cursor_semantics(name, args).map(|cue| cue.action),
            show_label,
        }
    }

    pub(crate) fn for_session(self, session: &str, label: Option<&str>) -> Option<String> {
        self.begin(session, label, emit)
    }

    fn begin(
        self,
        key: &str,
        label: Option<&str>,
        mut emit: impl FnMut(CursorEvent),
    ) -> Option<String> {
        let session = key.to_owned();
        if let Some(label) = label {
            emit(CursorEvent::SetSessionLabel {
                session: session.clone(),
                label: label.to_owned(),
            });
        }
        if let Some(visible) = self.show_label {
            emit(CursorEvent::SetSessionLabelVisible {
                session: session.clone(),
                visible,
            });
        }
        self.doing?;
        emit(CursorEvent::Action {
            session: session.clone(),
            doing: self.doing,
        });
        Some(session)
    }
}

/// Finish the action [`begin_tool`] named.
pub fn end_tool(active: Option<String>) {
    if let Some(session) = active {
        emit(CursorEvent::Action {
            session,
            doing: None,
        });
    }
}

/// Finishes an action when it is dropped, so that one whose caller went away
/// ends too.
pub(crate) struct Ending(pub Option<String>);

impl Drop for Ending {
    fn drop(&mut self) {
        end_tool(self.0.take());
    }
}

fn emit(event: CursorEvent) {
    let sink = sink_slot()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    if let Some(sink) = sink {
        sink.emit(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn emits_only_for_explicit_session_and_known_tool() {
        let mut events = Vec::new();
        for (name, args) in [
            ("click", json!({"x":1,"y":2})),
            ("unknown", json!({"session":"run"})),
            ("set_agent_cursor", json!({"session":"run"})),
        ] {
            assert!(begin_tool_with(name, &args, |e| events.push(e)).is_none());
        }
        assert!(events.is_empty());
        let args = json!({"session":"run","x":1,"y":2});
        let active = begin_tool_with("click", &args, |e| events.push(e));
        assert_eq!(active.as_deref(), Some("run"));
        let session = "run".into();
        let doing = Some(CursorAction::Click);
        assert_eq!(events, [CursorEvent::Action { session, doing }]);
    }

    #[test]
    fn start_session_label_visibility_is_emitted_only_when_set() {
        let mut events = Vec::new();
        begin_tool_with(
            "start_session",
            &json!({"session":"run","cursor_badge":{"show_session_label":false}}),
            |e| events.push(e),
        );
        // Omitted fields keep the session's current value.
        begin_tool_with("start_session", &json!({"session":"run"}), |e| {
            events.push(e)
        });
        begin_tool_with(
            "start_session",
            &json!({"session":"run","cursor_badge":{}}),
            |e| events.push(e),
        );
        begin_tool_with(
            "start_session",
            &json!({"session":"run","cursor_badge":{"show_session_label":"no"}}),
            |e| events.push(e),
        );
        let visibility: Vec<_> = events
            .iter()
            .filter(|event| matches!(event, CursorEvent::SetSessionLabelVisible { .. }))
            .collect();
        assert_eq!(
            visibility,
            vec![&CursorEvent::SetSessionLabelVisible {
                session: "run".into(),
                visible: false,
            }]
        );
        // Queued ahead of the action that first shows the cursor.
        assert!(matches!(
            events[0],
            CursorEvent::SetSessionLabelVisible { .. }
        ));
    }

    #[test]
    fn public_label_metadata_is_emitted_separately_from_private_cursor_key() {
        let mut events = Vec::new();
        Activity::decode("click", &json!({"x":1,"y":2})).begin(
            "__cua_runtime_private:research",
            Some("Research run"),
            |e| events.push(e),
        );

        assert!(matches!(
            &events[0],
            CursorEvent::SetSessionLabel { session, label }
                if session == "__cua_runtime_private:research" && label == "Research run"
        ));
        assert!(matches!(
            &events[1],
            CursorEvent::Action { session, .. }
                if session == "__cua_runtime_private:research"
        ));
    }
}
