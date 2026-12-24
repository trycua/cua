// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::{
    GetAgentCursorStateInput, GetAgentCursorStateOutput, Platform, SchemaMode, SetAgentCursorInput,
    SetAgentCursorOutput, ToolAnnotations, ToolContract, ToolInput, ToolOutput,
};

const ALL_PLATFORMS: [Platform; 3] = [Platform::Macos, Platform::Windows, Platform::Linux];

pub fn contracts() -> Vec<ToolContract> {
    vec![
        contract::<SetAgentCursorInput, SetAgentCursorOutput>(
            "set_agent_cursor",
            "Update visibility, motion, installed theme or badge for one session's cursor. Omitted settings are unchanged.",
            &["agent_cursor.set_enabled", "agent_cursor.set_motion", "agent_cursor.set_theme", "agent_cursor.set_badge"],
            false,
        ),
        contract::<GetAgentCursorStateInput, GetAgentCursorStateOutput>(
            "get_agent_cursor_state",
            "Return the session cursor's theme, semantic playback, position, visibility, motion, and badge settings.",
            &["agent_cursor.state"],
            true,
        ),
    ]
}

fn contract<I: ToolInput, O: ToolOutput>(
    name: &str,
    description: &str,
    capabilities: &[&str],
    read_only: bool,
) -> ToolContract {
    assert_eq!(name, I::TOOL_NAME, "typed input is bound to the wrong tool");
    ToolContract {
        name: name.into(),
        description: description.into(),
        platforms: ALL_PLATFORMS.to_vec(),
        aliases: Vec::new(),
        capabilities: capabilities.iter().map(|value| (*value).into()).collect(),
        annotations: ToolAnnotations {
            read_only,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        schema_mode: SchemaMode::CanonicalRuntime,
        cursor_semantics: None,
        input_schema: I::input_schema(),
        success_output_schema: Some(O::output_schema()),
        error_output_schema: None,
        output_validator: crate::validate_typed_output::<O>,
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        CursorBadgeOutput, CursorBadgeSelection, CursorEffectSetting, CursorMotionStyle,
        GetAgentCursorStateOutput, SetAgentCursorInput, StartSessionInput, ToolInput,
    };
    use serde_json::json;

    #[test]
    fn motion_style_schema_lists_public_names_and_accepts_lab_ids() {
        let schema = SetAgentCursorInput::input_schema();
        let names: Vec<&str> = schema["properties"]["motion"]["properties"]["style"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|value| value.as_str())
            .collect();
        assert_eq!(names, CursorMotionStyle::ALL.map(CursorMotionStyle::as_str));
        for (alias, style) in [
            ("dc-signature-arc", CursorMotionStyle::SignatureArc),
            ("dc-spring-settle", CursorMotionStyle::SpringSettle),
            ("dc-magnetic", CursorMotionStyle::Magnetic),
            ("dc-comet-swoop", CursorMotionStyle::CometSwoop),
            ("adaptive-auto", CursorMotionStyle::Adaptive),
            ("dubins-glide", CursorMotionStyle::Classic),
        ] {
            let input: SetAgentCursorInput =
                serde_json::from_value(json!({"session": "s", "motion": {"style": alias}}))
                    .unwrap();
            assert_eq!(input.motion.unwrap().style, Some(style));
        }
        assert!(serde_json::from_value::<SetAgentCursorInput>(
            json!({"session": "s", "motion": {"effects": {"sparkle": true}}})
        )
        .is_err());
    }

    #[test]
    fn explicit_null_effect_reset_survives_typed_tool_inputs() {
        let set: SetAgentCursorInput = serde_json::from_value(json!({
            "session": "s",
            "motion": {"effects": {"trail": null, "glow": true}}
        }))
        .unwrap();
        let effects = set
            .motion
            .as_ref()
            .unwrap()
            .effects
            .as_ref()
            .expect("effects object");
        assert_eq!(effects.trail, Some(CursorEffectSetting::Default));
        assert_eq!(effects.glow, Some(CursorEffectSetting::On));
        assert_eq!(effects.magnet, None);
        assert_eq!(
            serde_json::to_value(&set).unwrap()["motion"]["effects"],
            json!({"trail": "default", "glow": "on"})
        );

        let started: StartSessionInput = serde_json::from_value(json!({
            "session": "s",
            "cursor_motion": {"effects": {"trail": null}}
        }))
        .unwrap();
        assert_eq!(
            serde_json::to_value(&started).unwrap()["cursor_motion"]["effects"],
            json!({"trail": "default"})
        );
    }

    #[test]
    fn session_label_visibility_round_trips_and_is_optional_on_older_daemons() {
        let started: StartSessionInput = serde_json::from_value(json!({
            "session": "s",
            "cursor_badge": {"show_session_label": false}
        }))
        .unwrap();
        assert_eq!(
            started.cursor_badge,
            Some(CursorBadgeSelection {
                show_session_label: Some(false)
            })
        );
        assert_eq!(
            serde_json::to_value(&started).unwrap()["cursor_badge"],
            json!({"show_session_label": false})
        );
        let omitted: StartSessionInput = serde_json::from_value(json!({"session": "s"})).unwrap();
        assert!(serde_json::to_value(&omitted)
            .unwrap()
            .get("cursor_badge")
            .is_none());

        let schema = SetAgentCursorInput::input_schema();
        assert_eq!(schema["required"], json!(["session"]));
        assert_eq!(
            schema["properties"]["badge"]["properties"]["show_session_label"]["type"],
            "boolean"
        );
        assert!(serde_json::from_value::<SetAgentCursorInput>(
            json!({"session":"s", "badge": {"show_session_label": 1}})
        )
        .is_err());

        let mut state = json!({
            "session": "s",
            "enabled": true,
            "position": null,
            "theme": {
                "id": "cua.default",
                "version": "1",
                "profile": "p",
                "reduced_motion": "auto",
                "fallback": null
            },
            "visual_state": {
                "requested_action": "idle",
                "resolved_action": "idle",
                "modifiers": [],
                "phase": "idle",
                "frame": 0,
                "preempted_count": 0
            },
            "motion": {
                "start_handle": 0.3,
                "end_handle": 0.3,
                "arc_size": 0.25,
                "arc_flow": 0.0,
                "spring": 0.72,
                "glide_duration_ms": 0.0,
                "dwell_after_click_ms": 80.0,
                "idle_hide_ms": 15000.0,
                "turn_radius": 80.0
            }
        });
        let older: GetAgentCursorStateOutput = serde_json::from_value(state.clone()).unwrap();
        assert_eq!(older.badge, None);
        state["badge"] = json!({"show_session_label": false});
        let current: GetAgentCursorStateOutput = serde_json::from_value(state).unwrap();
        assert_eq!(
            current.badge,
            Some(CursorBadgeOutput {
                show_session_label: false
            })
        );
    }

    #[test]
    fn unset_effects_are_omitted_on_the_wire() {
        let input: SetAgentCursorInput = serde_json::from_value(
            json!({"session": "s", "motion": {"effects": {"trail": false}}}),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&input).unwrap()["motion"]["effects"],
            json!({"trail": "off"})
        );
    }
}
