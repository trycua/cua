// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Live session cursors. The three hosts only supply their overlay operations.
//! Saved cursor defaults belong to the separate driver configuration tools.

use crate::{CursorRegistry, CursorThemeState, MotionConfig, OverlayCommand, ReducedMotion};
use cua_driver_contract::{CursorReducedMotion, SetAgentCursorInput, ToolInput};
use cua_driver_core::{
    agent_cursor::{overlay_suppressed, OverlayUnavailableReason},
    protocol::ToolResult,
    tool::{ToolDef, ToolRegistry},
    tool_args::parse_typed_projection,
};
use serde_json::{json, Value};
use std::{future::Future, pin::Pin, sync::Arc};

type OverlayFuture = Pin<Box<dyn Future<Output = Result<(), OverlayUnavailableReason>> + Send>>;
type CursorReading = (bool, Option<(f64, f64)>);
type SendCommand = Box<dyn Fn(String, OverlayCommand) + Send + Sync>;

pub struct SessionCursors {
    pub disabled: Option<OverlayUnavailableReason>,
    pub unavailable: fn(OverlayUnavailableReason) -> ToolResult,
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

impl SessionCursors {
    pub fn register(self, registry: &mut ToolRegistry) {
        let controls = Arc::new(self);
        for name in ["set_agent_cursor", "get_agent_cursor_state"] {
            let contract = cua_driver_contract::tool_contract(name).expect("cursor contract");
            let controls = controls.clone();
            registry.register_handler(ToolDef::from_contract(&contract), move |args| {
                let controls = controls.clone();
                async move {
                    if name == "set_agent_cursor" {
                        controls.set(args).await
                    } else {
                        controls.get(&args).await
                    }
                }
            });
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

    pub async fn set(&self, args: Value) -> ToolResult {
        // Embedded providers may supply a trusted lifecycle key instead of
        // a public label. Use the same identity as pointer delivery.
        let mut args = args;
        if args.get("session").is_none() {
            if let Some(session) = crate::named_session_cursor_key(&args) {
                args["session"] = session.into();
            }
        }
        let input = match parse_typed_projection::<SetAgentCursorInput>("set_agent_cursor", &args) {
            Ok(input) => input,
            Err(error) => return error,
        };
        if let Err(error) = input.validate() {
            return ToolResult::error(error);
        }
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
            let motion = match (self.motion)(&session).with_motion_args(&args["motion"]) {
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
            return (self.unavailable)(reason);
        }
        if let Some(enabled) = input.enabled {
            output["enabled"] = json!(enabled);
            commands.push(OverlayCommand::SetEnabled(enabled));
        }
        for command in commands {
            (self.send)(session.clone(), command);
        }
        ToolResult::text(format!("Updated cursor for session '{session}'.")).with_structured(output)
    }

    pub async fn get(&self, args: &Value) -> ToolResult {
        let Some(key) = crate::named_session_cursor_key(args) else {
            return ToolResult::error("A cursor session is required.");
        };
        let session = key.as_str();
        if let Err(reason) = self.access(session, None).await {
            return (self.unavailable)(reason);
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

    fn controls(send: SendCommand) -> SessionCursors {
        SessionCursors {
            disabled: None,
            unavailable: |reason| {
                cua_driver_core::agent_cursor::cursor_overlay_unavailable(
                    "test",
                    reason,
                    "unavailable",
                )
            },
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
