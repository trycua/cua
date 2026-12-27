// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The Linux tool registry: core's tools over the native backend, with the
//! guards and session hooks this OS needs. Off Linux it only has the contract,
//! so that the crate builds on every host.

use cua_driver_core::tool::ToolRegistry;
#[cfg(target_os = "linux")]
use {
    crate::{
        atspi::Snapshots,
        os::{backend::Native, observe::WALK_LIMITS},
        window_target,
    },
    cua_driver_core::{
        capture_runtime::CaptureService,
        config_tools::DriverConfig,
        os_backend::{self, Operation},
        tool::Tool,
        window_target::{
            DesktopPointWindowResolver, PidFallbackWindowResolver, PidOnlyWindowTargetGuard,
            SnapshotWindowResolver, TokenPidResolver, WindowTargetCandidates,
        },
    },
    cursor_overlay::{CursorRegistry, OVERLAY},
    std::sync::{Arc, RwLock},
};

type ConsentProvider =
    Option<std::sync::Arc<dyn cua_driver_core::consent::ProtectedConsentProvider>>;

pub fn build_registry() -> ToolRegistry {
    build_registry_with_provider(None)
}

pub fn build_registry_with_provider(provider: ConsentProvider) -> ToolRegistry {
    build_registry_with_provider_and_overlay(provider, false)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn build_registry_with_provider_and_overlay(
    _provider: ConsentProvider,
    _cursor_overlay_enabled: bool,
) -> ToolRegistry {
    cua_driver_core::unsupported_platform::registry(cua_driver_contract::Platform::Linux, "Linux")
}

/// What one registry's tools share.
#[cfg(target_os = "linux")]
pub struct ToolState {
    pub snapshots: Arc<Snapshots>,
    pub cursor_registry: Arc<CursorRegistry>,
    pub capture_service: Arc<CaptureService>,
    pub config: Arc<RwLock<DriverConfig>>,
    /// Whether this runtime enabled the Linux cursor-overlay renderer.
    pub(crate) cursor_overlay_enabled: bool,
}

#[cfg(target_os = "linux")]
impl ToolState {
    fn with_captures(
        capture_service: Arc<CaptureService>,
        cursor_overlay_enabled: bool,
    ) -> Arc<Self> {
        let snapshots = Arc::new(Snapshots::new());
        cua_driver_core::observations::register_runtime_store(&snapshots);
        Arc::new(Self {
            snapshots,
            cursor_registry: Arc::new(CursorRegistry::new()),
            capture_service,
            cursor_overlay_enabled,
            config: Arc::new(RwLock::new(DriverConfig::load(WALK_LIMITS, 1568))),
        })
    }

    /// Production registries share one capture service.
    #[cfg(test)]
    pub(crate) fn new() -> Arc<Self> {
        Self::new_with_overlay(false)
    }

    #[cfg(test)]
    pub(crate) fn new_with_overlay(cursor_overlay_enabled: bool) -> Arc<Self> {
        Self::with_captures(Arc::default(), cursor_overlay_enabled)
    }

    #[cfg(test)]
    pub(crate) fn tool(self: &Arc<Self>, operation: Operation) -> os_backend::DesktopTool<Native> {
        let state = self.clone();
        os_backend::DesktopTool::new(Native { state }, operation)
    }
}

#[cfg(target_os = "linux")]
struct WindowGuard {
    candidates: WindowTargetCandidates,
    at_point: DesktopPointWindowResolver,
    fallback: PidFallbackWindowResolver,
    of_snapshot: SnapshotWindowResolver,
    of_token: TokenPidResolver,
}

#[cfg(target_os = "linux")]
impl WindowGuard {
    fn new(snapshots: &Arc<Snapshots>) -> Self {
        Self {
            candidates: Arc::new(window_target::pid_window_target_candidates),
            at_point: window_target::desktop_point_window_resolver(),
            fallback: window_target::pid_fallback_window_resolver(),
            of_snapshot: snapshots.snapshot_window_resolver(),
            of_token: snapshots.token_pid_resolver(),
        }
    }

    fn around(&self, tool: impl Tool + 'static) -> PidOnlyWindowTargetGuard {
        PidOnlyWindowTargetGuard::new(Box::new(tool), self.candidates.clone())
            .with_point_resolver(self.at_point.clone())
            .with_fallback_resolver(self.fallback.clone())
            .with_snapshot_resolver(self.of_snapshot.clone())
            .with_token_pid_resolver(self.of_token.clone())
            .with_not_found_note(Arc::new(|pid| {
                crate::atspi::unlisted_window_note(u32::try_from(pid).ok()?)
            }))
    }
}

#[cfg(target_os = "linux")]
fn screen_lock_guarded(tool: impl Tool + 'static) -> Box<dyn Tool> {
    Box::new(cua_driver_core::screen_lock::ScreenLockGuardTool::new(
        tool,
        crate::interaction::lock_probe::locked,
    ))
}

#[cfg(target_os = "linux")]
pub(crate) fn build_registry_with_provider_and_overlay(
    provider: ConsentProvider,
    cursor_overlay_enabled: bool,
) -> ToolRegistry {
    cua_driver_core::desktop_state::desktop().install(|_| {
        if crate::desktop::desktop() == crate::desktop::Desktop::X11 {
            crate::input::focus_guard::events::start();
        }
    });
    let mut r = ToolRegistry::new_with_protected_consent_provider(provider);
    let state = ToolState::with_captures(r.capture_service(), cursor_overlay_enabled);
    r.set_observations(state.snapshots.clone());
    cua_driver_core::video::set_video_backend(crate::video::start);
    cursor_overlay::tools::bind_sessions(&mut r, state.cursor_registry.clone());
    r.retain_hook(cua_driver_core::session::register_scoped_session_end_hook(
        |id| {
            crate::input::forget_master_pointer(id);
            crate::wayland::agent_seat::end_session(id);
        },
    ));
    if let Some(scope) = cua_driver_core::tool::current_dispatch_runtime_scope() {
        let service = state.capture_service.clone();
        r.retain_runtime_cleanup(move || {
            crate::capture_action_frame::retire_runtime(&service);
            crate::wayland::agent_seat::end_runtime(&format!("__cua_runtime_{scope}:"));
        });
    }
    let window = WindowGuard::new(&state.snapshots);
    os_backend::register(
        &mut r,
        Native {
            state: state.clone(),
        },
        Arc::new(crate::clipboard::LinuxClipboard::new()),
        |tool| {
            use Operation::*;
            match tool.operation {
                Activate => Box::new(window.around(tool)),
                Menu | ParallelDrag => screen_lock_guarded(crate::security_prompt::guard(tool)),
                Click | Hover | Drag | TypeText | PressKey | SetValue | Scroll => {
                    screen_lock_guarded(window.around(crate::security_prompt::guard(tool)))
                }
                _ => Box::new(tool),
            }
        },
    );
    r.register(Box::new(
        cua_driver_core::health_report::HealthReportTool::new(Arc::new(
            crate::health_report::LinuxHealthProvider,
        )),
    ));
    cua_driver_core::config_tools::register(
        &mut r,
        state.config.clone(),
        None,
        WALK_LIMITS,
        cursor_overlay::settings::SavedCursorDefaults,
        |args| {
            let call = cua_driver_core::call::Call::parse(args);
            OVERLAY.is_enabled(&crate::os::cursor::key(&call))
        },
    );
    let browser_engine = cua_driver_core::browser::BrowserEngine::new_with_runtime_services(
        Arc::new(crate::browser_platform::LinuxBrowserPlatform),
        r.approval_broker(),
        r.protected_resource_ownership(),
    );
    cua_driver_core::browser::register_browser_tools(&browser_engine, &mut r);
    r.register_recording_tools();
    r.register_session_tools();
    r
}
