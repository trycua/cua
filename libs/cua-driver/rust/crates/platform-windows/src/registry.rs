// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Every tool of a Windows runtime. On other platforms this is the
//! contract-only registry from `cua_driver_core::unsupported_platform`, so the
//! crate still compiles there.

use cua_driver_core::{wire::ProtectedConsentProvider, wire::Wire};
use std::sync::Arc;

pub(crate) fn build_registry(
    provider: Option<Arc<dyn ProtectedConsentProvider>>,
    host_owns_permission_ux: bool,
    host_bundle_id: Option<String>,
    cursor_overlay_enabled: bool,
) -> Wire {
    #[cfg(target_os = "windows")]
    {
        let host = crate::os::permissions::Host {
            owns_permission_ux: host_owns_permission_ux,
            bundle_id: host_bundle_id,
        };
        native::build(provider, host, cursor_overlay_enabled)
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = (
            provider,
            host_owns_permission_ux,
            host_bundle_id,
            cursor_overlay_enabled,
        );
        Wire::new()
    }
}

#[cfg(target_os = "windows")]
pub(crate) mod native {
    use super::*;
    use crate::os::{
        backend::{Native, ToolState},
        permissions::Host,
        target::cursor_key,
    };
    use cua_driver_core::window_target::{TargetResolver, TokenPidResolver, WindowTargetCandidate};

    fn window_target_candidates_for_pid(
        windows: impl IntoIterator<Item = crate::win32::WindowInfo>,
        pid: u32,
    ) -> Vec<WindowTargetCandidate> {
        windows
            .into_iter()
            .filter(|window| window.pid == pid)
            .map(|window| WindowTargetCandidate {
                window_id: window.hwnd,
                transient_for: None,
                title: window.title,
                app_name: None,
                is_on_screen: window.is_on_screen,
            })
            .collect()
    }

    fn pid_window_target_candidates(pid: i64) -> Vec<WindowTargetCandidate> {
        let Ok(pid) = u32::try_from(pid) else {
            return Vec::new();
        };
        window_target_candidates_for_pid(crate::win32::list_windows_via_win32(Some(pid)), pid)
    }

    pub(crate) fn resolver(
        op: cua_driver_core::os_backend::Operation,
        token: TokenPidResolver,
    ) -> Option<TargetResolver> {
        use cua_driver_core::os_backend::Operation::*;
        matches!(
            op,
            Activate | Click | Hover | Drag | TypeText | PressKey | SetValue | Scroll
        )
        .then(|| {
            TargetResolver::new(Arc::new(pid_window_target_candidates))
                .with_owner_check(Arc::new(crate::win32::window_owner_pid))
                .with_token_pid_resolver(token)
        })
    }
    pub(super) fn build(
        provider: Option<Arc<dyn ProtectedConsentProvider>>,
        host: Host,
        cursor_overlay_enabled: bool,
    ) -> Wire {
        cua_driver_core::desktop_state::desktop().install(crate::events::watch);
        crate::pin_mta_or_warn();
        let mut r = Wire::new_with_protected_consent_provider(provider);
        let state = ToolState::new(None, cursor_overlay_enabled);
        r.install_desktop(
            Native {
                state: state.clone(),
                host,
            },
            Arc::new(crate::clipboard::WindowsClipboard::new()),
        );
        // Snapshot running PIDs directly from ToolHelp so `launch_app` ownership
        // tracking does not trigger `list_apps`'s uncached Start Menu and WinRT
        // package catalog scan on every launch (#9740). Fail closed (`None`) if
        // the snapshot returns no processes.
        r.set_running_pids_resolver(Arc::new(|| {
            let pids: std::collections::BTreeSet<i64> = crate::win32::list_processes()
                .into_iter()
                .filter_map(|p| (p.pid != 0).then_some(i64::from(p.pid)))
                .collect();
            (!pids.is_empty()).then(|| pids.into_iter().collect())
        }));
        cursor_overlay::tools::bind_sessions(&mut r, state.cursor_registry.clone());
        cua_driver_core::observations::register_runtime_store(&state.snapshots);
        cua_driver_core::video::set_video_backend(|output_path| {
            cua_driver_core::video::ffmpeg::record(
                output_path,
                30,
                crate::capture::screenshot_virtual_desktop,
            )
        });

        r.register_health(Arc::new(crate::health_report::WindowsHealthProvider));
        cua_driver_core::config_tools::register(
            &mut r,
            state.config.clone(),
            None,
            crate::os::observe::WALK_LIMITS,
            cursor_overlay::settings::SavedCursorDefaults,
            |args| {
                let call = cua_driver_core::command::Call::parse(args);
                cursor_overlay::OVERLAY.is_enabled(&cursor_key(&call))
            },
        );
        r.register_browser(Arc::new(crate::browser_platform::WindowsBrowserPlatform));
        r.register_recording_tools();
        r.register_session_tools();
        r
    }

    #[cfg(test)]
    mod pid_window_target_tests {
        use super::*;
        use cua_driver_core::window_target::{
            resolve_pid_window_target, PidWindowTargetResolution,
        };

        fn window(hwnd: u64, pid: u32) -> crate::win32::WindowInfo {
            crate::win32::WindowInfo {
                hwnd,
                pid,
                title: format!("Document {hwnd}"),
                x: 0,
                y: 0,
                width: 640,
                height: 480,
                is_on_screen: true,
                minimized: false,
            }
        }

        #[test]
        fn same_pid_sibling_windows_are_ambiguous() {
            let candidates =
                window_target_candidates_for_pid([window(7, 42), window(8, 42), window(9, 99)], 42);
            assert!(matches!(
                resolve_pid_window_target(candidates),
                PidWindowTargetResolution::Ambiguous(windows)
                    if windows.iter().map(|window| window.window_id).collect::<Vec<_>>() == [7, 8]
            ));
        }
    }
}
