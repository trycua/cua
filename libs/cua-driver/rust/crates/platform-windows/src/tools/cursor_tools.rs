// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
};
use serde_json::{json, Value};
use std::sync::Arc;

use super::impl_::{resolve_cursor_key, ToolState};

// ── set_agent_cursor_enabled ──────────────────────────────────────────────────

pub struct SetAgentCursorEnabledV2Tool {
    pub(crate) state: Arc<ToolState>,
}

static CURSOR_ENABLED_V2_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[async_trait]
impl Tool for SetAgentCursorEnabledV2Tool {
    fn def(&self) -> &ToolDef {
        CURSOR_ENABLED_V2_DEF.get_or_init(|| canonical_cursor_def("set_agent_cursor_enabled"))
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let enabled = match args.get("enabled").and_then(Value::as_bool) {
            Some(value) => value,
            None => return ToolResult::error("Missing required boolean field `enabled`."),
        };
        let session = resolve_cursor_key(&args);
        if session.is_empty() {
            return ToolResult::error("`session` is required for agent cursor controls.");
        }
        if !self.state.cursor_overlay_enabled {
            return super::cursor_overlay_unavailable(
                cua_driver_core::agent_cursor::OverlayUnavailableReason::NotEnabledByHost,
            );
        }
        if let Err(reason) = crate::overlay::set_enabled(session.clone(), enabled).await {
            return super::cursor_overlay_unavailable(reason);
        }
        self.state.cursor_registry.set_enabled(&session, enabled);
        ToolResult::text(format!(
            "Agent cursor for session '{session}' {}.",
            if enabled { "enabled" } else { "disabled" }
        ))
        .with_structured(json!({"session":session,"enabled":enabled}))
    }
}

pub struct SetAgentCursorMotionV2Tool;

static CURSOR_MOTION_V2_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

fn cursor_number(value: Option<&Value>) -> Option<f64> {
    value.and_then(|value| {
        value
            .as_f64()
            .or_else(|| value.as_i64().map(|integer| integer as f64))
    })
}

#[async_trait]
impl Tool for SetAgentCursorMotionV2Tool {
    fn def(&self) -> &ToolDef {
        CURSOR_MOTION_V2_DEF.get_or_init(|| canonical_cursor_def("set_agent_cursor_motion"))
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let session = resolve_cursor_key(&args);
        if session.is_empty() {
            return ToolResult::error("`session` is required for agent cursor controls.");
        }
        let current = crate::overlay::current_motion(&session);
        let motion = current.with_overrides(
            cursor_number(args.get("start_handle")),
            cursor_number(args.get("end_handle")),
            cursor_number(args.get("arc_size")),
            cursor_number(args.get("arc_flow")),
            cursor_number(args.get("spring")),
            cursor_number(args.get("glide_duration_ms")),
            cursor_number(args.get("dwell_after_click_ms")),
            cursor_number(args.get("idle_hide_ms")),
            None,
            cursor_number(args.get("turn_radius")),
        );
        let motion = match motion.with_style_args(&args) {
            Ok(motion) => motion,
            Err(message) => return ToolResult::error(message),
        };
        crate::overlay::send_command(
            session.clone(),
            cursor_overlay::OverlayCommand::SetMotion(motion.clone()),
        );
        ToolResult::text(format!(
            "Agent cursor motion updated for session '{session}'."
        ))
        .with_structured(json!({"session":session,"motion":motion.output_json()}))
    }
}

pub struct SetAgentCursorThemeTool {
    pub(crate) state: Arc<ToolState>,
}

static CURSOR_THEME_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

fn cursor_reduced_motion(value: Option<&str>) -> cursor_overlay::ReducedMotion {
    match value {
        Some("on") => cursor_overlay::ReducedMotion::On,
        Some("off") => cursor_overlay::ReducedMotion::Off,
        _ => cursor_overlay::ReducedMotion::Auto,
    }
}

#[async_trait]
impl Tool for SetAgentCursorThemeTool {
    fn def(&self) -> &ToolDef {
        CURSOR_THEME_DEF.get_or_init(|| canonical_cursor_def("set_agent_cursor_theme"))
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let Some(theme_id) = args.get("theme_id").and_then(Value::as_str) else {
            return ToolResult::error("Missing required string field `theme_id`.");
        };
        let session = resolve_cursor_key(&args);
        if session.is_empty() {
            return ToolResult::error("`session` is required for agent cursor controls.");
        }
        let resolved_theme = match cursor_overlay::resolve_theme_selection(theme_id) {
            Ok(theme) => theme,
            Err(error) => {
                return ToolResult::error(format!(
                    "Cursor theme '{theme_id}' cannot be selected: {error}"
                ));
            }
        };
        let (version, profile) = resolved_theme
            .as_deref()
            .map(|theme| (theme.version.as_str(), theme.profile.as_str()))
            .unwrap_or((
                cursor_overlay::DEFAULT_THEME_VERSION,
                cursor_overlay::THEME_PROFILE,
            ));
        let reduced_motion =
            cursor_reduced_motion(args.get("reduced_motion").and_then(Value::as_str));
        self.state
            .cursor_registry
            .update_config(&session, |config| {
                config.theme_id = theme_id.to_owned();
                config.reduced_motion = reduced_motion;
            });
        crate::overlay::send_command(
            session.clone(),
            cursor_overlay::OverlayCommand::SetTheme {
                theme_id: theme_id.to_owned(),
                reduced_motion,
            },
        );
        ToolResult::text(format!(
            "Agent cursor theme for session '{session}' set to '{theme_id}'."
        ))
        .with_structured(json!({"session":session,"theme":{
            "id":theme_id,
            "version":version,
            "profile":profile,
            "reduced_motion":reduced_motion,
            "fallback":null
        }}))
    }
}

pub struct SetAgentCursorBadgeTool;

static CURSOR_BADGE_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[async_trait]
impl Tool for SetAgentCursorBadgeTool {
    fn def(&self) -> &ToolDef {
        CURSOR_BADGE_DEF.get_or_init(|| canonical_cursor_def("set_agent_cursor_badge"))
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let Some(show_session_label) = args.get("show_session_label").and_then(Value::as_bool)
        else {
            return ToolResult::error("Missing required boolean field `show_session_label`.");
        };
        let session = resolve_cursor_key(&args);
        if session.is_empty() {
            return ToolResult::error("`session` is required for agent cursor controls.");
        }
        crate::overlay::send_command(
            session.clone(),
            cursor_overlay::OverlayCommand::SetSessionLabelVisible(show_session_label),
        );
        ToolResult::text(format!(
            "Agent cursor session label for session '{session}' {}.",
            if show_session_label {
                "shown"
            } else {
                "hidden"
            }
        ))
        .with_structured(json!({
            "session":session,
            "badge":{"show_session_label":show_session_label}
        }))
    }
}

pub struct GetAgentCursorStateV2Tool {
    pub(crate) state: Arc<ToolState>,
}

static CURSOR_STATE_V2_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[async_trait]
impl Tool for GetAgentCursorStateV2Tool {
    fn def(&self) -> &ToolDef {
        CURSOR_STATE_V2_DEF.get_or_init(|| canonical_cursor_def("get_agent_cursor_state"))
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let session = resolve_cursor_key(&args);
        if session.is_empty() {
            return ToolResult::error("`session` is required for agent cursor controls.");
        }
        if !self.state.cursor_overlay_enabled {
            return super::cursor_overlay_unavailable(
                cua_driver_core::agent_cursor::OverlayUnavailableReason::NotEnabledByHost,
            );
        }
        if cua_driver_core::agent_cursor::overlay_suppressed(&session) {
            return super::cursor_overlay_unavailable(
                cua_driver_core::agent_cursor::OverlayUnavailableReason::SuppressedForSession,
            );
        }
        if let Err(reason) = crate::overlay::ensure_ready().await {
            return super::cursor_overlay_unavailable(reason);
        }
        let enabled = crate::overlay::is_enabled(&session);
        let motion = crate::overlay::current_motion(&session);
        let show_session_label = crate::overlay::current_show_session_label(&session);
        let (theme_id, version, profile, fallback, visual) =
            crate::overlay::current_theme_state(&session).unwrap_or_else(|| {
                (
                    cursor_overlay::DEFAULT_THEME_ID.into(),
                    cursor_overlay::DEFAULT_THEME_VERSION.into(),
                    cursor_overlay::THEME_PROFILE.into(),
                    None,
                    cursor_overlay::CursorVisualState::default(),
                )
            });
        let modifiers: Vec<&str> = [
            visual.delivery.map(|value| value.as_str()),
            visual.target.map(|value| value.as_str()),
        ]
        .into_iter()
        .flatten()
        .collect();
        let remembered = self
            .state
            .cursor_registry
            .get(&session)
            .and_then(|cursor| cursor.x.zip(cursor.y));
        let position = crate::overlay::session_hotspot(&session, remembered)
            .map(|(x, y)| json!({"x": x, "y": y}));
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

fn canonical_cursor_def(name: &str) -> ToolDef {
    let contract = cua_driver_contract::tool_contract(name)
        .unwrap_or_else(|| panic!("missing canonical cursor contract for {name}"));
    ToolDef::from_contract(&contract)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn set_enabled_and_get_state_refuse_without_overlay() {
        let state = ToolState::new(None);
        let enable = SetAgentCursorEnabledV2Tool {
            state: Arc::clone(&state),
        }
        .invoke(json!({"session": "embedded", "enabled": true}))
        .await;
        assert_eq!(enable.is_error, Some(true));
        let refusal = &enable.structured_content.unwrap()["refusal"];
        assert_eq!(refusal["code"], "facility_unavailable");
        assert_eq!(refusal["facility"], "windows_cursor_overlay");
        assert_eq!(refusal["reason"], "not_enabled_by_host");
        assert!(
            state.cursor_registry.get("embedded").is_none(),
            "refused enable must not mutate cursor_registry"
        );

        let query = GetAgentCursorStateV2Tool { state }
            .invoke(json!({"session": "embedded"}))
            .await;
        assert_eq!(query.is_error, Some(true));
        let refusal = &query.structured_content.unwrap()["refusal"];
        assert_eq!(refusal["code"], "facility_unavailable");
        assert_eq!(refusal["facility"], "windows_cursor_overlay");
        assert_eq!(refusal["reason"], "not_enabled_by_host");
    }

    #[tokio::test]
    async fn get_agent_cursor_state_refuses_human_origin_sessions() {
        use cua_driver_core::agent_cursor::{forget_input_origin, set_input_origin, InputOrigin};

        let state = ToolState::new_with_overlay(None, true);
        let session = "windows-cursor-state-human-origin";
        set_input_origin(session, InputOrigin::Human);
        let query = GetAgentCursorStateV2Tool {
            state: Arc::clone(&state),
        }
        .invoke(json!({ "session": session }))
        .await;
        let enable = SetAgentCursorEnabledV2Tool {
            state: Arc::clone(&state),
        }
        .invoke(json!({ "session": session, "enabled": true }))
        .await;
        forget_input_origin(session);

        assert_eq!(query.is_error, Some(true));
        let refusal = &query.structured_content.as_ref().unwrap()["refusal"];
        assert_eq!(refusal["code"], "facility_unavailable");
        assert_eq!(refusal["facility"], "windows_cursor_overlay");
        assert_eq!(refusal["reason"], "suppressed_for_session");
        assert_eq!(query.structured_content, enable.structured_content);
        assert!(state.cursor_registry.get(session).is_none());
    }
}
