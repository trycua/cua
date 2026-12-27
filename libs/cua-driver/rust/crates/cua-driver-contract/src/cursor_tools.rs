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
            "Update the visibility or badge of one session's cursor. Omitted settings are unchanged.",
            &["agent_cursor.set_enabled", "agent_cursor.set_badge"],
            false,
        ),
        contract::<GetAgentCursorStateInput, GetAgentCursorStateOutput>(
            "get_agent_cursor_state",
            "Return the session cursor's position, visibility and badge settings.",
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
        CursorBadgeOutput, CursorBadgeSelection, GetAgentCursorStateOutput, SetAgentCursorInput,
        StartSessionInput, ToolInput,
    };
    use serde_json::json;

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
            "position": null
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
    fn retired_theme_and_motion_settings_are_refused_by_name() {
        for field in ["theme", "motion"] {
            let error = serde_json::from_value::<SetAgentCursorInput>(
                json!({"session": "s", "enabled": true, field: {}}),
            )
            .unwrap_err();
            assert!(error.to_string().contains(field), "{error}");
        }
        for field in ["cursor_theme", "cursor_motion"] {
            assert!(serde_json::from_value::<StartSessionInput>(json!({field: {}})).is_err());
        }
    }
}
