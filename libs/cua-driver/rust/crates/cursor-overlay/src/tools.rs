// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `set_agent_cursor`, `get_agent_cursor_state`, and the cursor's part in a
//! session's life, the same on every platform.

use std::sync::Arc;

use crate::{CursorRegistry, OverlayCommand, OVERLAY};
use cua_driver_contract::{Platform, SetAgentCursorInput};
use cua_driver_core::{
    agent_cursor::{overlay_suppressed, set_explicit_cursor, OverlayUnavailableReason},
    os_backend::{CursorAnswer, CursorCommand, Refusal},
    session,
    wire::Wire,
};

/// The live cursor controls of one tool runtime.
pub struct SessionCursors {
    /// Why this runtime has no overlay although the process may.
    pub disabled: Option<OverlayUnavailableReason>,
    pub platform: Platform,
    pub registry: Arc<CursorRegistry>,
}

/// Retire a session's record and cursor when the session ends. A runtime only
/// tears down its own sessions.
pub fn bind_sessions(tools: &mut Wire, registry: Arc<CursorRegistry>) {
    let records = registry.clone();
    tools.retain_hook(session::register_scoped_cursor_visibility(Arc::new(
        move |id| records.get(id).is_some_and(|record| record.enabled) && OVERLAY.is_visible(id),
    )));
    let records = registry.clone();
    tools.on_session_end(move |id| {
        records.remove(id);
        OVERLAY.remove(id);
    });
    let prefix = tools.runtime_session_key("");
    tools.retain_runtime_cleanup(move || {
        for id in registry
            .sessions()
            .into_iter()
            .filter(|id| id.starts_with(&prefix))
        {
            registry.remove(&id);
            OVERLAY.remove(&id);
        }
    });
}

impl SessionCursors {
    pub async fn apply(&self, command: CursorCommand) -> Result<CursorAnswer, Refusal> {
        let answered = match command {
            CursorCommand::Set(input) => self.update(*input).await,
            CursorCommand::Get(session) => self.state(&session).await,
        };
        answered.map_err(|reason| reason.refusal(self.platform))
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
    ) -> Result<CursorAnswer, OverlayUnavailableReason> {
        let session = input.session;
        self.ready(&session).await?;
        let label = input.badge.and_then(|badge| badge.show_session_label);
        if let Some(visible) = label {
            OVERLAY.send(&session, OverlayCommand::SetSessionLabelVisible(visible));
        }
        if let Some(enabled) = input.enabled {
            OVERLAY.set_enabled(&session, enabled).await?;
            self.registry.set_enabled(&session, enabled);
            set_explicit_cursor(&session, enabled);
        }
        Ok(CursorAnswer::Updated {
            session,
            label,
            enabled: input.enabled,
        })
    }

    async fn state(&self, session: &str) -> Result<CursorAnswer, OverlayUnavailableReason> {
        self.ready(session).await?;
        Ok(CursorAnswer::State {
            session: session.to_owned(),
            enabled: OVERLAY.is_enabled(session),
            label: OVERLAY.shows_label(session),
            position: OVERLAY
                .resting_position(session)
                .or_else(|| self.registry.position(session)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn runtime_cleanup_only_removes_its_own_cursors() {
        let registry = Arc::new(CursorRegistry::new());
        let mut wire = Wire::new();
        bind_sessions(&mut wire, registry.clone());
        let own = wire.runtime_session_key("test");
        let other = Wire::new().runtime_session_key("test");
        // Simulate stale entries with no live session to drive per-session cleanup.
        let insert = |id: &str| {
            registry.records.lock().unwrap().insert(
                id.to_owned(),
                crate::CursorRecord {
                    enabled: true,
                    position: None,
                },
            );
        };
        insert(&own);
        insert(&other);
        wire.drain().await;
        assert!(registry.get(&own).is_none());
        insert(&own);
        drop(wire);
        assert!(registry.get(&own).is_none());
        assert!(registry.get(&other).is_some());
    }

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
        for expected in ["not_enabled_by_host", "suppressed_for_session"] {
            for command in [
                CursorCommand::set(change.clone(), Some(session)),
                CursorCommand::get(Some(session)),
            ] {
                let refused = cursors.apply(command.ok().unwrap()).await.unwrap_err();
                assert_eq!(refused.fault().unwrap().reason, Some(expected));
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
            assert!(CursorCommand::set(args, None).is_err());
        }
    }
}
