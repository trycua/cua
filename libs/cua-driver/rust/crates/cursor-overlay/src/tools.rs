// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Live session cursors. The three hosts only supply their overlay operations.
//! Saved cursor defaults belong to the separate driver configuration tools.

use crate::{CursorRegistry, CursorThemeState, MotionConfig, OverlayCommand, ReducedMotion};
use cua_driver_contract::{CursorReducedMotion, SetAgentCursorInput};
use cua_driver_core::{
    agent_cursor::{overlay_suppressed, OverlayUnavailableReason},
    os_backend::CursorCommand,
    protocol::ToolResult,
    session,
    tool::ToolRegistry,
};
use serde_json::{json, Value};
use std::{future::Future, pin::Pin, sync::Arc};

type OverlayFuture = Pin<Box<dyn Future<Output = Result<(), OverlayUnavailableReason>> + Send>>;
type CursorReading = (bool, Option<(f64, f64)>);
type SendCommand = Box<dyn Fn(String, OverlayCommand) + Send + Sync>;

pub struct SessionCursors {
    pub disabled: Option<OverlayUnavailableReason>,
    pub platform: cua_driver_contract::Platform,
    pub ensure_ready: fn() -> OverlayFuture,
    pub set_enabled: fn(String, bool) -> OverlayFuture,
    pub read: Box<dyn Fn(&str) -> CursorReading + Send + Sync>,
    pub send: SendCommand,
    pub motion: fn(&str) -> MotionConfig,
    pub label_visible: fn(&str) -> bool,
    pub theme: fn(&str) -> Option<CursorThemeState>,
}

/// Linux and Windows share the same in-memory cursor registry.
pub fn registry_sender(
    registry: Arc<CursorRegistry>,
    send: fn(String, OverlayCommand),
) -> SendCommand {
    Box::new(move |session, command| {
        match &command {
            // Visibility was already delivered to the renderer by set_enabled.
            OverlayCommand::SetEnabled(enabled) => return registry.set_enabled(&session, *enabled),
            OverlayCommand::SetTheme {
                theme_id,
                reduced_motion,
            } => {
                registry.update_config(&session, |config| {
                    config.theme_id.clone_from(theme_id);
                    config.reduced_motion = *reduced_motion;
                });
            }
            _ => {}
        }
        send(session, command);
    })
}

/// Retire a session’s metadata and visible cursor when the session ends.
/// A runtime only tears down its own keys.
pub fn bind_sessions(
    tools: &mut ToolRegistry,
    registry: Arc<CursorRegistry>,
    visible: fn(&str) -> bool,
    motion: fn(&str) -> MotionConfig,
    remove: fn(String),
    revive: fn(String),
) {
    let cursors = registry.clone();
    tools.retain_cursor_outcome_reader(session::register_scoped_cursor_outcome_reader(Arc::new(
        move |id| {
            let state = cursors.get(id);
            let count = cursors
                .all_states()
                .iter()
                .filter(|s| s.config.cursor_id != "default")
                .count()
                .max(1);
            session::bounded_cursor_outcome(
                state.is_some(),
                state.as_ref().is_some_and(|s| s.config.enabled),
                state.is_some() && visible(id),
                state.as_ref().map(|s| s.config.theme_id.as_str()),
                state.is_some() && motion(id) != MotionConfig::default(),
                count,
            )
        },
    )));
    let cursors = registry.clone();
    tools.retain_session_end_hook(session::register_scoped_session_end_hook(move |id| {
        cursors.remove(id);
        remove(id.into());
    }));
    tools.retain_session_revive_hook(session::register_scoped_session_revive_hook(move |id| {
        revive(id.into())
    }));
    if let Some(scope) = cua_driver_core::tool::current_dispatch_runtime_scope() {
        let prefix = format!("__cua_runtime_{scope}:");
        tools.retain_runtime_cleanup(move || {
            for cursor in registry
                .all_states()
                .into_iter()
                .filter(|s| s.config.cursor_id.starts_with(&prefix))
            {
                let id = cursor.config.cursor_id;
                registry.remove(&id);
                remove(id);
            }
        });
    }
}

impl SessionCursors {
    pub async fn apply(&self, command: CursorCommand) -> ToolResult {
        match command {
            CursorCommand::Set { input, motion } => self.update(*input, motion).await,
            CursorCommand::Get(key) => self.state(&key).await,
        }
    }

    // Native set_enabled verifies readiness and delivery together. Never wait
    // for the host twice or publish a registry change after failed delivery.
    async fn access(
        &self,
        session: &str,
        enabled: Option<bool>,
    ) -> Result<(), OverlayUnavailableReason> {
        if let Some(reason) = self.disabled {
            return Err(reason);
        }
        if let Some(enabled) = enabled {
            return (self.set_enabled)(session.into(), enabled).await;
        }
        if overlay_suppressed(session) {
            return Err(OverlayUnavailableReason::SuppressedForSession);
        }
        (self.ensure_ready)().await
    }

    async fn update(&self, input: SetAgentCursorInput, motion: Value) -> ToolResult {
        let session = input.session;
        // Resolve every fallible setting before changing any live state.
        let mut commands = Vec::new();
        let mut output = json!({"session":session});
        if let Some(theme) = input.theme {
            let theme_id = theme.theme_id;
            let selected = match crate::resolve_theme_selection(&theme_id) {
                Ok(theme) => theme,
                Err(error) => {
                    return ToolResult::error(format!(
                        "Cursor theme '{theme_id}' cannot be selected: {error}"
                    ))
                }
            };
            let (version, profile) = selected
                .as_deref()
                .map(|theme| (theme.version.as_str(), theme.profile.as_str()))
                .unwrap_or((crate::DEFAULT_THEME_VERSION, crate::THEME_PROFILE));
            let reduced_motion = match theme.reduced_motion {
                CursorReducedMotion::On => ReducedMotion::On,
                CursorReducedMotion::Off => ReducedMotion::Off,
                CursorReducedMotion::Auto => ReducedMotion::Auto,
            };
            output["theme"] = json!({
                "id":theme_id, "version":version, "profile":profile,
                "reduced_motion":reduced_motion, "fallback":null
            });
            commands.push(OverlayCommand::SetTheme {
                theme_id,
                reduced_motion,
            });
        }
        if input.motion.is_some() {
            let motion = match (self.motion)(&session).with_motion_args(&motion) {
                Ok(motion) => motion,
                Err(error) => return ToolResult::error(error),
            };
            output["motion"] = motion.output_json();
            commands.push(OverlayCommand::SetMotion(motion));
        }
        if let Some(visible) = input.badge.and_then(|b| b.show_session_label) {
            output["badge"] = json!({"show_session_label":visible});
            commands.push(OverlayCommand::SetSessionLabelVisible(visible));
        }
        if let Err(reason) = self.access(&session, input.enabled).await {
            return reason.refusal(self.platform);
        }
        if let Some(enabled) = input.enabled {
            cua_driver_core::agent_cursor::set_explicit_cursor(&session, enabled);
            output["enabled"] = json!(enabled);
            commands.push(OverlayCommand::SetEnabled(enabled));
        }
        for command in commands {
            (self.send)(session.clone(), command);
        }
        ToolResult::text(format!("Updated cursor for session '{session}'.")).with_structured(output)
    }

    async fn state(&self, session: &str) -> ToolResult {
        if let Err(reason) = self.access(session, None).await {
            return reason.refusal(self.platform);
        }
        let (enabled, point) = (self.read)(session);
        let position = point.map(|(x, y)| json!({"x":x,"y":y}));
        let motion = (self.motion)(session);
        let show_session_label = (self.label_visible)(session);
        let (theme_id, version, profile, fallback, visual) =
            (self.theme)(session).unwrap_or_else(|| {
                (
                    crate::DEFAULT_THEME_ID.into(),
                    crate::DEFAULT_THEME_VERSION.into(),
                    crate::THEME_PROFILE.into(),
                    None,
                    crate::CursorVisualState::default(),
                )
            });
        let modifiers: Vec<&str> = [
            visual.delivery.map(|value| value.as_str()),
            visual.target.map(|value| value.as_str()),
        ]
        .into_iter()
        .flatten()
        .collect();
        ToolResult::text(format!("Agent cursor state for session '{session}'.")).with_structured(
            json!({
                "session":session,
                "enabled":enabled,
                "position":position,
                "theme":{
                    "id":theme_id,
                    "version":version,
                    "profile":profile,
                    "reduced_motion":visual.reduced_motion,
                    "fallback":fallback
                },
                "visual_state":{
                    "requested_action":visual.requested_action,
                    "resolved_action":visual.resolved_action,
                    "modifiers":modifiers,
                    "phase":visual.phase(),
                    "frame":visual.frame(),
                    "preempted_count":visual.preempted_count
                },
                "motion":motion.output_json(),
                "badge":{"show_session_label":show_session_label}
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    impl SessionCursors {
        async fn set(&self, args: Value) -> ToolResult {
            match CursorCommand::set(args) {
                Ok(cmd) => self.apply(cmd).await,
                Err(e) => e,
            }
        }
        async fn get(&self, args: &Value) -> ToolResult {
            self.apply(CursorCommand::get(args).unwrap()).await
        }
    }
    fn controls(send: SendCommand) -> SessionCursors {
        SessionCursors {
            disabled: None,
            platform: cua_driver_contract::Platform::Linux,
            ensure_ready: || Box::pin(std::future::ready(Ok(()))),
            set_enabled: |_, _| Box::pin(std::future::ready(Ok(()))),
            read: Box::new(|_| (true, None)),
            send,
            motion: |_| MotionConfig::default(),
            label_visible: |_| true,
            theme: |_| None,
        }
    }

    #[tokio::test]
    async fn unavailable_or_suppressed_cursors_refuse_reads_and_changes_without_mutation() {
        use cua_driver_core::agent_cursor::{forget_input_origin, set_input_origin, InputOrigin};

        let session = "overlay-controls-human";
        let mut cursors = controls(Box::new(|_, _| panic!("refused cursor update")));
        cursors.disabled = Some(OverlayUnavailableReason::NotEnabledByHost);
        let query = json!({"session":session});
        let change = json!({"session":session, "enabled":true});
        let read = cursors.get(&query).await;
        let set = cursors.set(change).await;
        assert_eq!(read.structured_content, set.structured_content);
        assert_eq!(
            set.structured_content.unwrap()["refusal"]["reason"],
            "not_enabled_by_host"
        );

        cursors.disabled = None;
        set_input_origin(session, InputOrigin::Human);
        let read = cursors.get(&query).await;
        let set = cursors
            .set(json!({"session":session, "badge":{"show_session_label":true}}))
            .await;
        forget_input_origin(session);
        assert_eq!(read.structured_content, set.structured_content);
        assert_eq!(
            set.structured_content.unwrap()["refusal"]["reason"],
            "suppressed_for_session"
        );
    }

    #[tokio::test]
    async fn changes_reach_only_the_selected_cursor_after_all_settings_validate() {
        let commands = Arc::new(Mutex::new(Vec::new()));
        let sent = commands.clone();
        let mut cursors = controls(Box::new(move |session, command| {
            sent.lock().unwrap().push((session, command))
        }));
        for args in [
            json!({"session":"A"}),
            json!({"session":"A","badge":{}}),
            json!({"session":"A","enabled":false,"motion":{"style":"unknown"}}),
            json!({"session":"A","enabled":false,"theme":{"theme_id":"../missing"}}),
        ] {
            assert_eq!(cursors.set(args).await.is_error, Some(true));
        }
        let healthy = cursors.set_enabled;
        cursors.set_enabled = |_, _| {
            Box::pin(std::future::ready(Err(
                OverlayUnavailableReason::RendererStopped,
            )))
        };
        let failed = cursors
            .set(json!({
                "session":"A", "enabled":true, "badge":{"show_session_label":false}
            }))
            .await;
        assert_eq!(failed.is_error, Some(true));
        assert!(commands.lock().unwrap().is_empty());
        cursors.set_enabled = healthy;
        let result = cursors
            .set(json!({
                "session":"A","_session_id":"private","enabled":false,
                "badge":{"show_session_label":false},
                "motion":{"style":"classic","arc_size":0.4,"spring":0.85,
                          "glide_duration_ms":500,"dwell_after_click_ms":200,"idle_hide_ms":5000}
            }))
            .await;
        let output = result.structured_content.unwrap();
        assert_eq!(output["session"], "A");
        assert_eq!(output["enabled"], false);
        assert_eq!(output["motion"]["style"], "classic");
        assert_eq!(output["motion"]["arc_size"].as_f64(), Some(0.4));
        assert_eq!(output["motion"]["glide_duration_ms"].as_f64(), Some(500.0));
        assert_eq!(output["motion"]["idle_hide_ms"].as_f64(), Some(5000.0));
        assert_eq!(output["badge"]["show_session_label"], false);
        let result = cursors.set(json!({"_session_id":"B","enabled":true})).await;
        assert_eq!(result.structured_content.unwrap()["session"], "B");
        let commands = commands.lock().unwrap();
        assert!(matches!(commands.as_slice(), [
            (a, OverlayCommand::SetMotion(_)),
            (b, OverlayCommand::SetSessionLabelVisible(false)),
            (c, OverlayCommand::SetEnabled(false)),
            (d, OverlayCommand::SetEnabled(true))
        ] if a == "A" && b == "A" && c == "A" && d == "B"));
    }
}
