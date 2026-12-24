// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Session-owned agent cursor controls.

use serde_json::Value;

use super::ToolState;

/// Resolve the cursor identity from the current session. The removed
/// `cursor_id` alias is intentionally not accepted by the new contract.
pub(crate) fn resolve_cursor_key(args: &Value) -> String {
    use cua_driver_core::tool_args::ArgsExt;
    for key in ["session", "_session_id"] {
        if let Some(value) = args.opt_str(key) {
            if !value.is_empty() {
                return value;
            }
        }
    }
    default_cursor_session()
}

/// Place and reveal a named session's cursor before keyboard or text input.
///
/// `explicit` is the targeted element's screen centre when the action has
/// one. Without it the cursor reuses its remembered position, then falls back
/// to the target window's centre, so the first keyboard action of a session
/// is visible, and last to the hardware pointer. Anonymous calls keep their
/// existing behavior. Geometry and overlay failures are observational and
/// never affect the input result.
pub(crate) async fn position_keyboard_cursor(
    state: &ToolState,
    args: &Value,
    window_id: Option<u32>,
    explicit: Option<(f64, f64)>,
) {
    let Some(cursor_key) = cursor_overlay::named_session_cursor_key(args) else {
        return;
    };
    let remembered = state
        .cursor_registry
        .get(&cursor_key)
        .and_then(|cursor| cursor.position.map(|position| (position.x, position.y)));
    let (window_center, pointer) =
        if cursor_overlay::keyboard_cursor_target(explicit, remembered, None, None).is_none() {
            tokio::task::spawn_blocking(move || {
                let center = window_id
                    .and_then(crate::windows::window_bounds_by_id)
                    .and_then(|bounds| {
                        (bounds.width > 0.0 && bounds.height > 0.0).then_some((
                            bounds.x + bounds.width / 2.0,
                            bounds.y + bounds.height / 2.0,
                        ))
                    });
                let pointer = center.is_none().then(pointer_location).flatten();
                (center, pointer)
            })
            .await
            .unwrap_or((None, None))
        } else {
            (None, None)
        };
    let Some((x, y)) =
        cursor_overlay::keyboard_cursor_target(explicit, remembered, window_center, pointer)
    else {
        return;
    };
    if let Some(wid) = window_id {
        crate::cursor::overlay::send_command(
            cursor_key.clone(),
            cursor_overlay::OverlayCommand::PinAbove(u64::from(wid)),
        );
    }
    crate::cursor::overlay::animate_cursor_to(cursor_key.clone(), x, y).await;
    state.cursor_registry.update_position(&cursor_key, x, y);
}

/// Place a named session's cursor before a desktop-scope keyboard action
/// (no pid or window_id): the input goes to the frontmost app, so the cursor
/// goes to that app's focused window.
pub(crate) async fn position_desktop_keyboard_cursor(state: &ToolState, args: &Value) {
    if cursor_overlay::named_session_cursor_key(args).is_none() {
        return;
    }
    let window_id = tokio::task::spawn_blocking(|| {
        let pid = crate::apps::frontmost_pid()?;
        crate::ax::bindings::focused_window_id_of_pid(pid).map(|window| window.root)
    })
    .await
    .ok()
    .flatten();
    position_keyboard_cursor(state, args, window_id, None).await;
}

/// Current hardware pointer location in global display points.
pub(crate) fn pointer_location() -> Option<(f64, f64)> {
    use core_graphics::event::CGEvent;
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState).ok()?;
    let location = CGEvent::new(source).ok()?.location();
    Some((location.x, location.y))
}

fn default_cursor_session() -> String {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| format!("auto-{:x}", std::process::id()))
        .clone()
}

pub(super) fn controls(state: &ToolState) -> cursor_overlay::tools::SessionCursors {
    use crate::cursor::overlay;
    use cursor_overlay::OverlayCommand;
    let reader = state.cursor_registry.clone();
    let writer = reader.clone();
    cursor_overlay::tools::SessionCursors {
        disabled: state.cursor_overlay_unavailable_reason,
        unavailable: super::cursor_overlay_unavailable_with_reason,
        ensure_ready: || Box::pin(overlay::ensure_ready()),
        set_enabled: |key, enabled| Box::pin(overlay::set_enabled(key, enabled)),
        read: Box::new(move |key| {
            let cursor = reader.get(key);
            let enabled = cursor.as_ref().is_none_or(|c| c.config.enabled);
            let point = cursor.and_then(|c| c.position.map(|point| (point.x, point.y)));
            (enabled, point)
        }),
        send: Box::new(move |session, command| {
            match &command {
                OverlayCommand::SetEnabled(enabled) => {
                    return writer.set_enabled(&session, *enabled)
                }
                OverlayCommand::SetTheme {
                    theme_id,
                    reduced_motion,
                } => {
                    let mut state = writer.get_or_create(&session);
                    state.config.theme_id.clone_from(theme_id);
                    state.config.reduced_motion = *reduced_motion;
                    writer.update_config(state.config);
                }
                _ => {}
            }
            overlay::send_command(session, command);
        }),
        motion: overlay::current_motion,
        label_visible: overlay::current_show_session_label,
        theme: overlay::current_theme_state,
    }
}

#[cfg(test)]
mod tests {
    use super::resolve_cursor_key;
    use serde_json::json;

    #[test]
    fn anonymous_calls_share_a_stable_auto_session() {
        let first = resolve_cursor_key(&json!({}));
        let second = resolve_cursor_key(&json!({ "x": 1 }));
        assert!(first.starts_with("auto-"));
        assert_eq!(first, second);
    }

    #[test]
    fn explicit_session_wins_over_injected_session() {
        assert_eq!(
            resolve_cursor_key(&json!({
                "session": "explicit",
                "_session_id": "injected"
            })),
            "explicit"
        );
        assert_eq!(
            resolve_cursor_key(&json!({"_session_id": "implicit-lease"})),
            "implicit-lease"
        );
    }

    #[test]
    fn removed_cursor_id_alias_is_not_an_identity_source() {
        assert_ne!(
            resolve_cursor_key(&json!({ "cursor_id": "legacy" })),
            "legacy"
        );
    }

    #[tokio::test]
    async fn get_agent_cursor_state_refuses_human_origin_sessions() {
        use super::{controls, ToolState};
        use cua_driver_core::agent_cursor::{forget_input_origin, set_input_origin, InputOrigin};

        let state = ToolState::new(true, true, None);
        let session = "macos-cursor-state-human-origin";
        set_input_origin(session, InputOrigin::Human);
        let controls = controls(&state);
        let query = controls.get(&json!({ "session": session })).await;
        let enable = controls
            .set(json!({ "session": session, "enabled": true }))
            .await;
        forget_input_origin(session);

        assert_eq!(query.is_error, Some(true));
        let refusal = &query.structured_content.as_ref().unwrap()["refusal"];
        assert_eq!(refusal["code"], "facility_unavailable");
        assert_eq!(refusal["facility"], "macos_cursor_overlay");
        assert_eq!(refusal["reason"], "suppressed_for_session");
        assert_eq!(query.structured_content, enable.structured_content);
        assert!(state.cursor_registry.get(session).is_none());
    }
}
