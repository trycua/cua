// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Session-owned agent cursor controls.

use super::ToolState;
use crate::ax::{
    bindings::{element_screen_rect, finite_screen_center, AXUIElementRef},
    snapshot::RetainedElement,
};
use serde_json::Value;

/// Resolve the cursor identity from the current session. The removed
/// `cursor_id` alias is intentionally not accepted by the new contract.
pub(crate) fn resolve_cursor_key(args: &Value) -> String {
    cua_driver_core::agent_cursor::input_cursor_key(args, cua_driver_contract::Platform::Macos)
}

async fn element_rect(element: &RetainedElement) -> Option<[f64; 4]> {
    let retained = element.clone();
    cua_driver_core::desktop_state::spawn_blocking(move || unsafe {
        element_screen_rect(retained.as_ptr() as AXUIElementRef)
    })
    .await
    .ok()
    .flatten()
}

pub(super) async fn position_element_cursor(
    state: &ToolState,
    args: &Value,
    window_id: u32,
    element: &RetainedElement,
) {
    let key = resolve_cursor_key(args);
    if !crate::cursor::overlay::draws_cursor(&key) {
        return;
    }
    let frame = element_rect(element).await;
    let Some((x, y)) = frame.and_then(finite_screen_center) else {
        return;
    };
    crate::cursor::overlay::send_command(
        key.clone(),
        cursor_overlay::OverlayCommand::PinAbove(window_id.into()),
    );
    crate::cursor::overlay::animate_cursor_to_target(key.clone(), x, y, frame);
    state.cursor_registry.update_position(&key, x, y);
}

/// Place and reveal a named session's cursor before keyboard or text input.
///
/// Use the targeted element's screen centre when the action has
/// one. Without it the cursor reuses its remembered position, then falls back
/// to the target window's centre, so the first keyboard action of a session
/// is visible, and last to the hardware pointer. Anonymous calls keep their
/// existing behavior. Geometry and overlay failures are observational and
/// never affect the input result.
pub(crate) async fn position_keyboard_cursor(
    state: &ToolState,
    args: &Value,
    window_id: Option<u32>,
    element: Option<&RetainedElement>,
) {
    let Some(cursor_key) = cursor_overlay::named_session_cursor_key(args) else {
        return;
    };
    let explicit = match element {
        Some(element) => element_rect(element).await.and_then(finite_screen_center),
        None => None,
    };
    let remembered = state
        .cursor_registry
        .get(&cursor_key)
        .and_then(|cursor| cursor.x.zip(cursor.y));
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

pub(super) fn controls(state: &ToolState) -> cursor_overlay::tools::SessionCursors {
    use crate::cursor::overlay;
    let reader = state.cursor_registry.clone();

    cursor_overlay::tools::SessionCursors {
        disabled: state.cursor_overlay_unavailable_reason,
        platform: cua_driver_contract::Platform::Macos,
        ensure_ready: || Box::pin(overlay::ensure_ready()),
        set_enabled: |key, enabled| Box::pin(overlay::set_enabled(key, enabled)),
        read: Box::new(move |key| {
            let cursor = reader.get(key);
            let enabled = cursor.as_ref().is_none_or(|c| c.config.enabled);
            let point = cursor.and_then(|c| c.x.zip(c.y));
            (enabled, point)
        }),
        send: cursor_overlay::tools::registry_sender(
            state.cursor_registry.clone(),
            overlay::send_command,
        ),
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
        use super::ToolState;
        use cua_driver_core::agent_cursor::{forget_input_origin, set_input_origin, InputOrigin};
        use cua_driver_core::{os_backend::Operation, tool::Tool};

        let state = std::sync::Arc::new(ToolState::new(true, true, None));
        let session = "macos-cursor-state-human-origin";
        set_input_origin(session, InputOrigin::Human);
        let query = state
            .tool(Operation::CursorState)
            .invoke(json!({"session":session}))
            .await;
        let enable = state
            .tool(Operation::SetCursor)
            .invoke(json!({"session":session,"enabled":true}))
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
