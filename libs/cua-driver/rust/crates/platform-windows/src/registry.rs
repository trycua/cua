// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Every tool of a Windows runtime. On other platforms this is the
//! contract-only registry from `cua_driver_core::unsupported_platform`, so the
//! crate still compiles there.

use cua_driver_core::{consent::ProtectedConsentProvider, tool::ToolRegistry};
use std::sync::Arc;

pub(crate) fn build_registry(
    provider: Option<Arc<dyn ProtectedConsentProvider>>,
    host_owns_permission_ux: bool,
    host_bundle_id: Option<String>,
    cursor_overlay_enabled: bool,
) -> ToolRegistry {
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
        cua_driver_core::unsupported_platform::registry(
            cua_driver_contract::Platform::Windows,
            "Windows",
        )
    }
}

#[cfg(target_os = "windows")]
mod native {
    use super::*;
    use crate::os::{
        backend::{Native, ToolState},
        permissions::Host,
        target::cursor_key,
    };
    use cua_driver_core::{
        tool::Tool,
        window_target::{
            PidOnlyWindowTargetGuard, TokenPidResolver, WindowTargetCandidate,
            WindowTargetCandidates,
        },
    };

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

    type PidWindowGuardParts = (WindowTargetCandidates, TokenPidResolver);

    fn pid_window_guarded<T: Tool + 'static>(
        tool: T,
        (candidates, token_pid_resolver): &PidWindowGuardParts,
    ) -> Box<dyn Tool> {
        Box::new(
            PidOnlyWindowTargetGuard::new(Box::new(tool), candidates.clone())
                .with_owner_check(Arc::new(crate::win32::window_owner_pid))
                .with_token_pid_resolver(token_pid_resolver.clone()),
        )
    }

    pub(super) fn build(
        provider: Option<Arc<dyn ProtectedConsentProvider>>,
        host: Host,
        cursor_overlay_enabled: bool,
    ) -> ToolRegistry {
        cua_driver_core::desktop_state::desktop().install(crate::events::watch);
        crate::pin_mta_or_warn();
        let mut r = ToolRegistry::new_with_protected_consent_provider(provider);
        let state = ToolState::new(Some(r.capture_service()), cursor_overlay_enabled);
        r.set_observations(state.snapshots.clone());
        r.set_window_identity_resolver(Arc::new(|pid, window_id| {
            crate::win32::hosted_app_pid(u32::try_from(pid).ok()?, window_id).map(i64::from)
        }));
        // Snapshot running PIDs directly from ToolHelp so `launch_app` ownership
        // tracking does not trigger `list_apps`'s uncached Start Menu and WinRT
        // package catalog scan on every launch (#9740). Fail closed (`None`) if
        // the snapshot returns no processes.
        r.set_running_pids_resolver(Arc::new(|| {
            let pids: std::collections::BTreeSet<i64> = crate::win32::list_processes()
                .into_iter()
                .filter_map(|p| (p.pid != 0).then_some(i64::from(p.pid)))
                .collect();
            (!pids.is_empty()).then_some(pids)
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

        let pid_window_candidates: PidWindowGuardParts = (
            Arc::new(pid_window_target_candidates),
            state.snapshots.token_pid_resolver(),
        );
        use cua_driver_core::os_backend::{self, Operation::*};
        os_backend::register(
            &mut r,
            Native {
                state: state.clone(),
                host,
            },
            Arc::new(crate::clipboard::WindowsClipboard::new()),
            |tool| match tool.operation {
                Activate | Click | Hover | Drag | TypeText | PressKey | SetValue | Scroll => {
                    pid_window_guarded(tool, &pid_window_candidates)
                }
                _ => Box::new(tool),
            },
        );
        // `health_report` — single-call cross-platform driver diagnostics.
        // Stable schema_version="1" contract for downstream consumers. Windows skips
        // tcc_* and bundle_identity with "not applicable on Windows".
        r.register(Box::new(
            cua_driver_core::health_report::HealthReportTool::new(Arc::new(
                crate::health_report::WindowsHealthProvider,
            )),
        ));
        cua_driver_core::config_tools::register(
            &mut r,
            state.config.clone(),
            None,
            crate::os::observe::WALK_LIMITS,
            cursor_overlay::settings::SavedCursorDefaults,
            |args| {
                let call = cua_driver_core::call::Call::parse(args);
                cursor_overlay::OVERLAY.is_enabled(&cursor_key(&call))
            },
        );
        let browser_engine = cua_driver_core::browser::BrowserEngine::new_with_runtime_services(
            Arc::new(crate::browser_platform::WindowsBrowserPlatform),
            r.approval_broker(),
            r.protected_resource_ownership(),
        );
        let cursors = state.cursor_registry.clone();
        browser_engine.set_window_cursor(move |session, pid, window| {
            crate::browser_platform::indicate(&cursors, session, pid, window);
        });
        cua_driver_core::browser::register_browser_tools(&browser_engine, &mut r);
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
