// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The Linux tool registry: core's tools over the native backend, with the
//! guards and session hooks this OS needs. Off Linux it only has the contract,
//! so that the crate builds on every host.

use cua_driver_core::wire::Wire;
#[cfg(target_os = "linux")]
use {
    crate::{
        atspi::Snapshots,
        os::{backend::Native, observe::WALK_LIMITS},
        window_target,
    },
    cua_driver_core::{
        capture_runtime::CaptureService, config_tools::DriverConfig, os_backend::Operation,
        window_target::TargetResolver,
    },
    cursor_overlay::{CursorRegistry, OVERLAY},
    std::sync::{Arc, RwLock},
};

type ConsentProvider = Option<std::sync::Arc<dyn cua_driver_core::wire::ProtectedConsentProvider>>;

pub fn build_registry() -> Wire {
    build_registry_with_provider(None)
}

pub fn build_registry_with_provider(provider: ConsentProvider) -> Wire {
    build_registry_with_provider_and_overlay(provider, false)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn build_registry_with_provider_and_overlay(
    _provider: ConsentProvider,
    _cursor_overlay_enabled: bool,
) -> Wire {
    let mut wire = Wire::new();
    wire.describe(
        cua_driver_core::os_backend::Operation::Menu
            .definition(cua_driver_contract::Platform::Linux),
    );
    wire
}

/// What one registry's tools share.
#[cfg(target_os = "linux")]
#[derive(Clone)]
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
    pub(crate) fn tool(
        self: &Arc<Self>,
        operation: Operation,
    ) -> cua_driver_core::os_backend::TestOperation<Native> {
        let state = self.clone();
        cua_driver_core::os_backend::TestOperation::new(Native { state }, operation)
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn resolver(snapshots: &Arc<Snapshots>, op: Operation) -> Option<TargetResolver> {
    use Operation::*;
    if !matches!(
        op,
        Activate | Click | Hover | Drag | TypeText | PressKey | SetValue | Scroll
    ) {
        return None;
    }
    Some(
        TargetResolver::new(Arc::new(window_target::pid_window_target_candidates))
            .with_point_resolver(window_target::desktop_point_window_resolver())
            .with_fallback_resolver(window_target::pid_fallback_window_resolver())
            .with_snapshot_resolver(snapshots.snapshot_window_resolver())
            .with_token_pid_resolver(snapshots.token_pid_resolver())
            .with_not_found_note(Arc::new(|pid| {
                crate::atspi::unlisted_window_note(u32::try_from(pid).ok()?)
            })),
    )
}
#[cfg(target_os = "linux")]
pub(crate) fn build_registry_with_provider_and_overlay(
    provider: ConsentProvider,
    cursor_overlay_enabled: bool,
) -> Wire {
    cua_driver_core::desktop_state::desktop().install(|_| {
        if crate::desktop::desktop() == crate::desktop::Desktop::X11 {
            crate::input::focus_guard::events::start();
        }
    });
    let mut r = Wire::new_with_protected_consent_provider(provider);
    let state = ToolState::with_captures(Arc::default(), cursor_overlay_enabled);
    r.install_desktop(
        Native {
            state: state.clone(),
        },
        Arc::new(crate::clipboard::LinuxClipboard::new()),
    );
    r.lock_probe = Some(Arc::new(|args| {
        use cua_driver_core::screen_lock::{admit, scope_for_args};
        let scope = scope_for_args(args);
        if scope.needs_probe() {
            admit(scope, &crate::interaction::lock_probe::locked(), None)
                .map_err(cua_driver_core::os_backend::Refusal::from)?;
        }
        Ok(())
    }));
    r.prompt_probe = Some(Arc::new(crate::security_prompt::check));

    cua_driver_core::video::set_video_backend(crate::video::start);
    cursor_overlay::tools::bind_sessions(&mut r, state.cursor_registry.clone());
    r.on_session_end(|id| {
        crate::input::forget_master_pointer(id);
        crate::wayland::agent_seat::end_session(id);
    });
    r.register_health(Arc::new(crate::health_report::LinuxHealthProvider));
    cua_driver_core::config_tools::register(
        &mut r,
        state.config.clone(),
        None,
        WALK_LIMITS,
        cursor_overlay::settings::SavedCursorDefaults,
        |args| {
            let call = cua_driver_core::command::Call::parse(args);
            OVERLAY.is_enabled(&crate::os::cursor::key(&call))
        },
    );
    r.register_browser(Arc::new(crate::browser_platform::LinuxBrowserPlatform));
    r.register_recording_tools();
    r.register_session_tools();
    r
}
