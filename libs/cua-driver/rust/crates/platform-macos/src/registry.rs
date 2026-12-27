// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The macOS tools in one registry.

use crate::{
    clipboard::MacosClipboard,
    health_report::MacosHealthProvider,
    os::{
        cursor::resolve_cursor_key,
        native::{Native, State},
        window_target::{pid_keyboard_guarded, pid_window_guarded, pid_window_target_candidates},
    },
};
use cua_driver_core::{
    agent_cursor::OverlayUnavailableReason, tool::ToolRegistry,
    window_target::WindowTargetCandidates,
};
use std::sync::Arc;

/// Register all macOS tools into the registry.
pub(crate) fn register_all(
    registry: &mut ToolRegistry,
    cursor_overlay_available: bool,
    host_owns_permission_ux: bool,
    host_bundle_id: Option<String>,
) {
    register_all_with_overlay_reason(
        registry,
        cursor_overlay_available,
        None,
        host_owns_permission_ux,
        host_bundle_id,
    );
}

pub(crate) fn register_all_with_overlay_reason(
    registry: &mut ToolRegistry,
    cursor_overlay_available: bool,
    cursor_overlay_unavailable_reason: Option<OverlayUnavailableReason>,
    host_owns_permission_ux: bool,
    host_bundle_id: Option<String>,
) {
    // Bound every accessibility request this process makes, including ones
    // from elements no caller sets a timeout on, so one blocked app cannot
    // hold a tool for the system's longer default.
    crate::ax::responsiveness::install_default_messaging_timeout();
    crate::session::install_screen_lock_observer();
    cua_driver_core::desktop_state::desktop().install(crate::events::watch);
    let state = Arc::new(State::new_with_runtime_services(
        registry.capture_service(),
        cursor_overlay_available,
        cursor_overlay_unavailable_reason,
        host_owns_permission_ux,
        host_bundle_id,
    ));
    registry.set_observations(state.snapshots.clone());
    cursor_overlay::tools::bind_sessions(registry, state.cursor_registry.clone());
    if cua_driver_core::tool::current_dispatch_runtime_scope().is_some() {
        let bindings = state.capture_bindings.clone();
        registry.retain_runtime_cleanup(move || bindings.retire_runtime());
    }
    cua_driver_core::observations::register_runtime_store(&state.snapshots);
    cua_driver_core::video::set_video_backend(crate::video_sckit::start);

    let sessions = state.session_config.clone();
    let bindings = state.capture_bindings.clone();
    registry.retain_hook(cua_driver_core::session::register_scoped_session_end_hook(
        move |id| {
            sessions.clear(id);
            bindings.retire_session(id);
        },
    ));

    let pid_window_candidates: WindowTargetCandidates = Arc::new(pid_window_target_candidates);
    use cua_driver_core::os_backend::{self, Operation::*};
    os_backend::register(
        registry,
        Native {
            state: state.clone(),
        },
        Arc::new(MacosClipboard::new()),
        |tool| match tool.operation {
            TypeText | PressKey => pid_keyboard_guarded(tool, &pid_window_candidates),
            Activate | Click | Hover | Drag | SetValue | Scroll => {
                pid_window_guarded(tool, &pid_window_candidates)
            }
            _ => Box::new(tool),
        },
    );
    // `health_report` — single-call end-to-end diagnostics. Stable
    // schema_version="1" contract aimed at downstream consumers who must
    // not have to know cua-driver internals. Provider is platform-specific; tool plumbing is in
    // `cua_driver_core::health_report`.
    registry.register(Box::new(
        cua_driver_core::health_report::HealthReportTool::new(Arc::new(MacosHealthProvider)),
    ));
    let cursors = state.cursor_registry.clone();
    cua_driver_core::config_tools::register(
        registry,
        state.config.clone(),
        Some(state.session_config.clone()),
        crate::os::observe::WALK_LIMITS,
        cursor_overlay::settings::SavedCursorDefaults,
        move |args| {
            cursors
                .get(&resolve_cursor_key(&cua_driver_core::call::Call::parse(
                    args,
                )))
                .or_else(|| cursors.get("default"))
                .is_none_or(|cursor| cursor.enabled)
        },
    );
    let browser_engine = cua_driver_core::browser::BrowserEngine::new_with_runtime_services(
        Arc::new(crate::browser::MacOsBrowserPlatform),
        registry.approval_broker(),
        registry.protected_resource_ownership(),
    );
    cua_driver_core::browser::register_browser_tools(&browser_engine, registry);
    // Recording and session lifecycle tools are platform-independent.
    registry.register_recording_tools();
    registry.register_session_tools();
}

#[cfg(test)]
mod security_prompt_target_tests {
    use super::*;
    use crate::security_prompt::fixture::{PromptShown, PROMPT_PID};
    use cua_driver_core::os_backend::Operation;
    use cua_driver_core::security_prompt::{ALLOW_ARG, SECURITY_PROMPT_PROTECTED};
    use cua_driver_core::tool::Tool;

    fn tools() -> Vec<(&'static str, Box<dyn Tool>, serde_json::Value)> {
        let state = Arc::new(State::new(false, false, None));
        let pid = PROMPT_PID;
        vec![
            (
                "click",
                Box::new(state.tool(Operation::Click)),
                serde_json::json!({"pid": pid, "window_id": 1, "x": 5, "y": 5}),
            ),
            (
                "hover",
                Box::new(state.tool(Operation::Hover)),
                serde_json::json!({"pid": pid, "window_id": 1, "x": 5, "y": 5}),
            ),
            (
                "scroll",
                Box::new(state.tool(Operation::Scroll)),
                serde_json::json!({"pid": pid, "window_id": 1, "direction": "down"}),
            ),
            (
                "drag",
                Box::new(state.tool(Operation::Drag)),
                serde_json::json!({
                    "pid": pid,
                    "window_id": 1,
                    "from_x": 1,
                    "from_y": 1,
                    "to_x": 2,
                    "to_y": 2,
                }),
            ),
            (
                "type_text",
                Box::new(state.tool(Operation::TypeText)),
                serde_json::json!({"pid": pid, "window_id": 1, "text": "x"}),
            ),
            (
                "press_key",
                Box::new(state.tool(Operation::PressKey)),
                serde_json::json!({"pid": pid, "window_id": 1, "key": "return"}),
            ),
            (
                "set_value",
                Box::new(state.tool(Operation::SetValue)),
                serde_json::json!({"pid": pid, "window_id": 1, "element_index": 0, "value": "x"}),
            ),
            (
                "invoke_menu",
                Box::new(state.tool(Operation::Menu)),
                serde_json::json!({"pid": pid, "window_id": 1, "path": ["File", "Close"]}),
            ),
        ]
    }

    fn code(result: &cua_driver_core::protocol::ToolResult) -> Option<String> {
        let structured = result.structured_content.as_ref()?;
        structured
            .pointer("/refusal/code")
            .or_else(|| structured.get("code"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    }

    #[tokio::test]
    async fn input_addressed_to_a_prompt_owner_is_refused() {
        let _prompt = PromptShown::start();
        for (name, tool, args) in tools() {
            let result = tool.invoke(args).await;
            assert_eq!(result.is_error, Some(true), "{name}");
            assert_eq!(
                code(&result).as_deref(),
                Some(SECURITY_PROMPT_PROTECTED),
                "{name}: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn unrestricted_mode_lets_the_call_past_the_prompt_guard() {
        let _prompt = PromptShown::start();
        for (name, tool, mut args) in tools() {
            args[ALLOW_ARG] = serde_json::json!(true);
            let result = tool.invoke(args).await;
            // The fixture pid is not a real process, so the call fails later
            // for that reason; it must not fail for the prompt.
            assert_ne!(
                code(&result).as_deref(),
                Some(SECURITY_PROMPT_PROTECTED),
                "{name}: {result:?}"
            );
        }
    }
}

#[cfg(test)]
mod cursor_overlay_facility_tests {
    use super::*;
    use cua_driver_core::os_backend::Operation;
    use cua_driver_core::tool::Tool;

    fn assert_facility_unavailable(result: cua_driver_core::protocol::ToolResult) {
        assert_eq!(result.is_error, Some(true));
        let refusal = result
            .structured_content
            .and_then(|value| value.get("refusal").cloned())
            .expect("structured refusal");
        assert_eq!(refusal["code"], "facility_unavailable");
        assert_eq!(refusal["facility"], "macos_cursor_overlay");
    }

    #[tokio::test]
    async fn cursor_control_refuses_without_main_thread_host_facility() {
        let state = Arc::new(State::new(false, true, None));
        let result = state
            .tool(Operation::SetCursor)
            .invoke(serde_json::json!({"enabled": true, "session": "test"}))
            .await;
        assert_facility_unavailable(result);
        assert!(
            state.cursor_registry.get("test").is_none(),
            "refused enable must not mutate cursor_registry"
        );

        let state_result = state
            .tool(Operation::CursorState)
            .invoke(serde_json::json!({"session": "test"}))
            .await;
        let refusal = state_result
            .structured_content
            .as_ref()
            .and_then(|value| value.get("refusal"))
            .expect("structured refusal");
        assert_eq!(refusal["reason"], "not_enabled_by_host");
        assert_facility_unavailable(state_result);
    }

    #[tokio::test]
    async fn cursor_control_reports_no_graphic_access_reason_when_headless() {
        use cua_driver_core::agent_cursor::OverlayUnavailableReason;
        let state = Arc::new(State::new_with_runtime_services(
            Arc::new(cua_driver_core::capture_runtime::CaptureService::default()),
            false,
            Some(OverlayUnavailableReason::NoGraphicAccess),
            false,
            None,
        ));
        let enabled = state
            .tool(Operation::SetCursor)
            .invoke(serde_json::json!({"enabled": true, "session": "headless"}))
            .await;
        assert_eq!(
            enabled.structured_content.as_ref().unwrap()["refusal"]["reason"],
            "no_graphic_access"
        );
        assert_facility_unavailable(enabled);

        let queried = state
            .tool(Operation::CursorState)
            .invoke(serde_json::json!({"session": "headless"}))
            .await;
        assert_eq!(
            queried.structured_content.as_ref().unwrap()["refusal"]["reason"],
            "no_graphic_access"
        );
        assert_facility_unavailable(queried);
    }

    #[tokio::test]
    async fn window_cursor_move_refuses_without_main_thread_host_facility() {
        let state = Arc::new(State::new(false, true, None));
        let result = state
            .tool(Operation::Hover)
            .invoke(serde_json::json!({"x": 10, "y": 20, "session": "test"}))
            .await;
        assert_facility_unavailable(result);
    }
}

// The core crate's test binary has no CoreGraphics linkage, and `start()`
// samples the pointer.
#[cfg(test)]
mod recording_start_guard_tests {
    use cua_driver_core::recording::{RecordingSession, StopBy};
    use cua_driver_core::session::fire_session_end;

    #[test]
    fn start_refuses_for_ended_session_owner() {
        // THE FIX (recording side): an in-flight start_recording owned by a
        // session that already ended would leak an ffmpeg/SCStream process owned
        // by a dead session that is never reaped. start() must refuse.
        let rec = RecordingSession::new();
        let sid = "wb-recording-ended-W4X5Y6";
        fire_session_end(sid);
        assert!(cua_driver_core::session::is_session_ended(sid));

        let dir = std::env::temp_dir().join("wb-rec-ended");
        let err = rec.start(dir.to_str().unwrap(), false, Some(sid));
        assert!(err.is_err(), "start for an ended session owner must error");
        assert!(
            !rec.current_state().enabled,
            "no recording may start for a dead session"
        );
    }

    #[test]
    fn start_succeeds_for_live_session_owner() {
        let rec = RecordingSession::new();
        let sid = "wb-recording-live-Z7A8B9";
        assert!(!cua_driver_core::session::is_session_ended(sid));
        let dir = std::env::temp_dir().join("wb-rec-live");
        // record_video=false avoids spawning ffmpeg in the test.
        let ok = rec.start(dir.to_str().unwrap(), false, Some(sid));
        assert!(ok.is_ok(), "start for a live session owner must succeed");
        assert!(rec.current_state().enabled);
        let _ = rec.stop(StopBy::Owner(sid));
    }

    #[test]
    fn start_succeeds_for_anonymous_owner() {
        // owner = None (CLI one-shot / legacy shim) is never gated.
        let rec = RecordingSession::new();
        let dir = std::env::temp_dir().join("wb-rec-anon");
        let ok = rec.start(dir.to_str().unwrap(), false, None);
        assert!(ok.is_ok(), "anonymous start must never be gated");
        assert!(rec.current_state().enabled);
        let _ = rec.stop(StopBy::Anyone);
    }
}
