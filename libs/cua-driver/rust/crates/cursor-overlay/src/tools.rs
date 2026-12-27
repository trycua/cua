// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `set_agent_cursor`, `get_agent_cursor_state`, and the cursor's part in a
//! session's life, the same on every platform.

use std::sync::Arc;

use cua_driver_contract::{Platform, SetAgentCursorInput};
use cua_driver_core::{
    agent_cursor::{overlay_suppressed, set_explicit_cursor, OverlayUnavailableReason},
    os_backend::CursorCommand,
    protocol::ToolResult,
    session,
    tool::ToolRegistry,
};
use serde_json::json;

use crate::{CursorRegistry, OverlayCommand, DEFAULT_CURSOR_KEY, OVERLAY};

/// The live cursor controls of one tool runtime.
pub struct SessionCursors {
    /// Why this runtime has no overlay although the process may.
    pub disabled: Option<OverlayUnavailableReason>,
    pub platform: Platform,
    pub registry: Arc<CursorRegistry>,
}

/// Retire a session's record and cursor when the session ends. A runtime only
/// tears down its own sessions.
pub fn bind_sessions(tools: &mut ToolRegistry, registry: Arc<CursorRegistry>) {
    let records = registry.clone();
    tools.retain_hook(session::register_scoped_cursor_outcome_reader(Arc::new(
        move |id| {
            let record = records.get(id);
            let sessions = records.sessions();
            let count = sessions.iter().filter(|s| *s != DEFAULT_CURSOR_KEY).count();
            session::bounded_cursor_outcome(
                record.is_some(),
                record.is_some_and(|record| record.enabled),
                OVERLAY.is_visible(id),
                count.max(1),
            )
        },
    )));
    let records = registry.clone();
    tools.retain_hook(session::register_scoped_session_end_hook(move |id| {
        records.remove(id);
        OVERLAY.remove(id);
    }));
    if let Some(scope) = cua_driver_core::tool::current_dispatch_runtime_scope() {
        let prefix = format!("__cua_runtime_{scope}:");
        tools.retain_runtime_cleanup(move || {
            for id in registry.sessions() {
                if id.starts_with(&prefix) {
                    registry.remove(&id);
                    OVERLAY.remove(&id);
                }
            }
        });
    }
}

impl SessionCursors {
    pub async fn apply(&self, command: CursorCommand) -> ToolResult {
        let result = match command {
            CursorCommand::Set(input) => self.update(*input).await,
            CursorCommand::Get(session) => self.state(&session).await,
        };
        result.unwrap_or_else(|reason| reason.refusal(self.platform))
    }

    /// Refuse before anything changes, so a refusal has no effect.
    async fn ready(&self, session: &str) -> Result<(), OverlayUnavailableReason> {
        if let Some(reason) = self.disabled {
            return Err(reason);
        }
        if overlay_suppressed(session) {
            return Err(OverlayUnavailableReason::SuppressedForSession);
        }
        OVERLAY.ensure_ready().await
    }

    async fn update(
        &self,
        input: SetAgentCursorInput,
    ) -> Result<ToolResult, OverlayUnavailableReason> {
        let session = input.session;
        self.ready(&session).await?;
        let mut output = json!({"session": session});
        if let Some(visible) = input.badge.and_then(|badge| badge.show_session_label) {
            OVERLAY.send(&session, OverlayCommand::SetSessionLabelVisible(visible));
            output["badge"] = json!({"show_session_label": visible});
        }
        if let Some(enabled) = input.enabled {
            OVERLAY.set_enabled(&session, enabled).await?;
            self.registry.set_enabled(&session, enabled);
            set_explicit_cursor(&session, enabled);
            output["enabled"] = json!(enabled);
        }
        let text = format!("Updated cursor for session '{session}'.");
        Ok(ToolResult::text(text).with_structured(output))
    }

    async fn state(&self, session: &str) -> Result<ToolResult, OverlayUnavailableReason> {
        self.ready(session).await?;
        let position = OVERLAY
            .resting_position(session)
            .or_else(|| self.registry.position(session))
            .map(|(x, y)| json!({"x": x, "y": y}));
        let output = json!({
            "session": session,
            "enabled": OVERLAY.is_enabled(session),
            "position": position,
            "badge": {"show_session_label": OVERLAY.shows_label(session)},
        });
        let text = format!("Agent cursor state for session '{session}'.");
        Ok(ToolResult::text(text).with_structured(output))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_refused_control_reports_why_and_changes_nothing() {
        use cua_driver_core::agent_cursor::{forget_input_origin, set_input_origin, InputOrigin};

        let session = "controls-human";
        let registry = Arc::new(CursorRegistry::new());
        let mut cursors = SessionCursors {
            disabled: Some(OverlayUnavailableReason::NotEnabledByHost),
            platform: Platform::Linux,
            registry: registry.clone(),
        };
        let change = json!({"session": session, "enabled": false});
        for reason in ["not_enabled_by_host", "suppressed_for_session"] {
            for command in [
                CursorCommand::set(change.clone()),
                CursorCommand::get(&change),
            ] {
                let refused = cursors.apply(command.ok().unwrap()).await;
                assert_eq!(refused.is_error, Some(true));
                let refusal = refused.structured_content.unwrap();
                assert_eq!(refusal["refusal"]["reason"], reason);
            }
            cursors.disabled = None;
            set_input_origin(session, InputOrigin::Human);
        }
        forget_input_origin(session);
        assert_eq!(registry.get(session), None);
    }

    #[test]
    fn an_update_has_to_change_something() {
        for args in [
            json!({"session": "A"}),
            json!({"session": "A", "badge": {}}),
        ] {
            assert!(CursorCommand::set(args).is_err());
        }
    }
}
