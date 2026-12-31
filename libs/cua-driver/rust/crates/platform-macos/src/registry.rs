// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The macOS tools in one registry.

use crate::{
    clipboard::MacosClipboard,
    health_report::MacosHealthProvider,
    os::{cursor::resolve_cursor_key, Native, State},
};
use cua_driver_core::{agent_cursor::OverlayUnavailableReason, wire::Wire};
use std::sync::Arc;

fn admit_lock_state(
    scope: cua_driver_core::screen_lock::LockScope,
    state: &cua_driver_core::screen_lock::LockState,
) -> Result<(), cua_driver_core::os::Refusal> {
    cua_driver_core::screen_lock::admit(scope, state, None)
        .map_err(cua_driver_core::os::Refusal::from)
}

/// Register all macOS tools into the registry.
pub(crate) fn register_all(
    registry: &mut Wire,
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
    registry: &mut Wire,
    cursor_overlay_available: bool,
    cursor_overlay_unavailable_reason: Option<OverlayUnavailableReason>,
    host_owns_permission_ux: bool,
    host_bundle_id: Option<String>,
) {
    // Bound every accessibility request this process makes, including ones
    // from elements no caller sets a timeout on, so one blocked app cannot
    // hold a tool for the system's longer default.
    crate::ax::responsiveness::install_default_messaging_timeout();
    if crate::session::install_screen_lock_observer() {
        crate::session::prewarm_screen_lock_cache();
    }
    crate::windows::prewarm_panel_service_cache();
    cua_driver_core::desktop_state::desktop().install(crate::events::watch);
    let state = Arc::new(State::new_with_runtime_services(
        Arc::default(),
        cursor_overlay_available,
        cursor_overlay_unavailable_reason,
        host_owns_permission_ux,
        host_bundle_id,
    ));
    cua_driver_core::observations::register_runtime_store(&state.snapshots);
    registry.install_desktop(
        Native {
            state: state.clone(),
        },
        Arc::new(MacosClipboard::new()),
    );
    // Snapshot running PIDs directly from `proc_listallpids` so `launch_app`
    // ownership tracking skips the full application inventory (and its
    // `CGWindowListCopyWindowInfo` and installed-bundle scans). Fails closed
    // (`None`) when empty. Set after `install_desktop`, which replaces the services.
    registry.set_running_pids_resolver(Arc::new(crate::apps::running_pids_snapshot));
    registry.lock_probe = Some(Arc::new(|&scope| {
        admit_lock_state(scope, &crate::session::current_lock_state())
    }));
    registry.prompt_probe = Some(Arc::new(|target| {
        if let Some(pid) = target.pid.and_then(|n| i32::try_from(n).ok()) {
            crate::security_prompt::refuse_pid(target.prompt, pid)?;
        }
        Ok(())
    }));
    cursor_overlay::tools::bind_sessions(registry, state.cursor_registry.clone());
    cua_driver_core::video::set_video_backend(crate::video_sckit::start);

    let sessions = state.session_config.clone();
    registry.on_session_end(move |id| sessions.clear(id));
    registry.register_health(Arc::new(MacosHealthProvider));
    let cursors = state.cursor_registry.clone();
    cua_driver_core::config_tools::register(
        registry,
        state.config.clone(),
        Some(state.session_config.clone()),
        crate::os::observe::WALK_LIMITS,
        cursor_overlay::settings::SavedCursorDefaults,
        move |args| {
            cursors
                .get(&resolve_cursor_key(&cua_driver_core::command::Call::parse(
                    args,
                )))
                .or_else(|| cursors.get("default"))
                .is_none_or(|cursor| cursor.enabled)
        },
    );
    registry.register_browser(Arc::new(crate::browser::MacOsBrowserPlatform));
    // Recording and session lifecycle tools are platform-independent.
    registry.register_recording_tools();
    registry.register_session_tools();
}

#[cfg(test)]
mod security_prompt_target_tests {
    use super::*;
    use crate::security_prompt::fixture::{PromptShown, PROMPT_PID};
    use cua_driver_core::security_prompt::{PromptInput, SECURITY_PROMPT_PROTECTED};
    use cua_driver_core::wire::Operation;

    fn tools() -> Vec<(
        &'static str,
        Box<cua_driver_core::wire::TestOperation<Native>>,
        serde_json::Value,
    )> {
        let state = Arc::new(State::new(false, false, None));
        let pid = PROMPT_PID;
        vec![
            (
                "click",
                Box::new(state.tool(Operation::Click)),
                serde_json::json!({"pid": pid, "window_id": 1, "x": 5, "y": 5, "button": "right"}),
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

    /// Escape can only dismiss, so it passes the guard and fails later: the
    /// fixture pid is not a real process.
    #[tokio::test]
    async fn escape_passes_the_prompt_guard() {
        let _prompt = PromptShown::start();
        let tool = State::new(false, false, None);
        let tool = Arc::new(tool).tool(Operation::PressKey);
        let key = |key: &str| serde_json::json!({"pid": PROMPT_PID, "window_id": 1, "key": key});
        let escape = tool.invoke(key("escape")).await;
        assert_ne!(code(&escape).as_deref(), Some(SECURITY_PROMPT_PROTECTED));
        let enter = tool.invoke(key("return")).await;
        assert_eq!(code(&enter).as_deref(), Some(SECURITY_PROMPT_PROTECTED));
    }

    #[tokio::test]
    async fn unrestricted_mode_lets_the_call_past_the_prompt_guard() {
        let _prompt = PromptShown::start();
        for (name, tool, args) in tools() {
            let result = tool.invoke_with_prompt(args, PromptInput::Allow).await;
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
    use cua_driver_core::agent_cursor::OverlayUnavailableReason;
    use cua_driver_core::wire::Operation;
    use serde_json::json;

    #[tokio::test]
    async fn cursor_tools_refuse_without_an_overlay_and_say_why() {
        for (missing, reason) in [
            (None, "not_enabled_by_host"),
            (
                Some(OverlayUnavailableReason::NoGraphicAccess),
                "no_graphic_access",
            ),
        ] {
            let state = Arc::new(State::new_with_runtime_services(
                Default::default(),
                false,
                missing,
                false,
                None,
            ));
            for (tool, args) in [
                (
                    Operation::SetCursor,
                    json!({"enabled": true, "session": "test"}),
                ),
                (Operation::CursorState, json!({"session": "test"})),
                (
                    Operation::Hover,
                    json!({"x": 10, "y": 20, "session": "test"}),
                ),
            ] {
                let refused = state.tool(tool).invoke(args).await;
                assert_eq!(refused.is_error, Some(true));
                let refusal = refused.structured_content.unwrap();
                assert_eq!(refusal["code"], "facility_unavailable");
                assert_eq!(refusal["reason"], reason);
            }
            // A refused enable changes nothing.
            assert!(state.cursor_registry.get("test").is_none());
        }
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

#[cfg(test)]
mod lock_probe_tests {
    use super::admit_lock_state;
    use cua_driver_core::screen_lock::{LockScope, LockState};

    #[test]
    fn unknown_lock_state_admits_capture_and_never_emits_screen_locked() {
        let scopes = [
            LockScope::Capture,
            LockScope::TargetBoundInput,
            LockScope::DesktopInput,
            LockScope::WindowInput,
        ];
        for scope in scopes {
            assert!(admit_lock_state(scope, &LockState::Unlocked).is_ok());
            let locked =
                admit_lock_state(scope, &LockState::Locked("screen locked".into())).unwrap_err();
            assert_eq!(locked.code(), "screen_locked", "{scope:?}");
        }

        let unknown = LockState::Unknown("an earlier screen-lock probe is still stalled".into());
        assert!(admit_lock_state(LockScope::Capture, &unknown).is_ok());
        for scope in [
            LockScope::TargetBoundInput,
            LockScope::DesktopInput,
            LockScope::WindowInput,
        ] {
            let refused = admit_lock_state(scope, &unknown).unwrap_err();
            assert_eq!(refused.code(), "foreground_unavailable", "{scope:?}");
            assert_ne!(refused.code(), "screen_locked", "{scope:?}");
        }
    }
}

#[cfg(test)]
mod running_pids_resolver_tests {
    #[test]
    fn macos_registry_resolves_running_pids_without_the_window_list() {
        let registry = crate::register_tools();
        let resolver = registry
            .running_pids_resolver()
            .expect("macOS installs a running-pids resolver");
        crate::windows::reset_thread_ipc_counters_for_test();
        let pids = resolver().expect("the kernel process table is non-empty");
        assert!(pids.contains(&i64::from(std::process::id())));
        assert_eq!(crate::windows::thread_ipc_counters_for_test(), (0, 0));
    }
}
