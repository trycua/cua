// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows tool implementations.
//!
//! On Windows, delegates to real win32/uia/input/capture implementations.
//! On other platforms, builds the contract-only registry from
//! `cua_driver_core::unsupported_platform` so the crate still compiles.

use cua_driver_core::tool::ToolRegistry;

#[cfg(target_os = "windows")]
mod bring_to_front;
#[cfg(any(target_os = "windows", test))]
mod check_permissions;
#[cfg(target_os = "windows")]
mod click;
#[cfg(target_os = "windows")]
mod cursor_tools;
#[cfg(target_os = "windows")]
mod debug_window_info;
#[cfg(target_os = "windows")]
mod double_click;
#[cfg(target_os = "windows")]
mod drag;
#[cfg(target_os = "windows")]
#[cfg(target_os = "windows")]
mod get_config;
#[cfg(target_os = "windows")]
mod get_cursor_position;
#[cfg(target_os = "windows")]
mod get_desktop_state;
#[cfg(target_os = "windows")]
mod get_screen_size;
#[cfg(target_os = "windows")]
mod get_window_state;
#[cfg(target_os = "windows")]
mod hotkey;
#[cfg(target_os = "windows")]
mod impl_;
#[cfg(target_os = "windows")]
mod invoke_menu;
#[cfg(target_os = "windows")]
mod kill_app;
#[cfg(target_os = "windows")]
mod launch_app;
#[cfg(target_os = "windows")]
mod list_apps;
#[cfg(target_os = "windows")]
mod list_windows;
#[cfg(target_os = "windows")]
mod move_cursor;
#[cfg(target_os = "windows")]
pub(crate) mod page;
#[cfg(target_os = "windows")]
mod press_key;
#[cfg(target_os = "windows")]
mod right_click;
#[cfg(target_os = "windows")]
mod scroll;
mod scroll_coordinates;
#[cfg(target_os = "windows")]
mod set_config;
#[cfg(target_os = "windows")]
mod set_value;
#[cfg(target_os = "windows")]
mod set_window_frame;
#[cfg(target_os = "windows")]
mod type_text;
#[cfg(target_os = "windows")]
mod zoom;

pub(crate) fn cursor_overlay_unavailable(
    reason: cua_driver_core::agent_cursor::OverlayUnavailableReason,
) -> cua_driver_core::protocol::ToolResult {
    use cua_driver_core::agent_cursor::OverlayUnavailableReason;
    let detail = match reason {
        OverlayUnavailableReason::NotEnabledByHost => {
            "this runtime was started without a cursor overlay renderer (for example an embedded \
             SDK runtime or `--no-overlay`); use a private worker or daemon-backed host when a \
             visible agent cursor is required"
        }
        OverlayUnavailableReason::NoDisplay => {
            "the Windows virtual screen reported non-positive bounds (no active display)"
        }
        OverlayUnavailableReason::SpawnFailed => "failed to spawn the Windows overlay thread",
        OverlayUnavailableReason::InitializationFailed => {
            "the Windows overlay thread could not initialize its layered window or render timer"
        }
        OverlayUnavailableReason::RendererNotStarted => {
            "the Windows overlay thread did not finish starting in time"
        }
        OverlayUnavailableReason::RendererStopped => {
            "the Windows overlay thread or layered window has stopped"
        }
        OverlayUnavailableReason::CommandQueueFull => {
            "the Windows overlay command queue is full and not draining"
        }
        OverlayUnavailableReason::SuppressedForSession => {
            "the agent cursor overlay is suppressed for this human-origin session"
        }
        OverlayUnavailableReason::NoGraphicAccess
        | OverlayUnavailableReason::UnsupportedCompositor => {
            "no interactive desktop is available to render the cursor overlay"
        }
    };
    cua_driver_core::agent_cursor::cursor_overlay_unavailable(
        "windows_cursor_overlay",
        reason,
        format!("Windows agent cursor overlay is unavailable: {detail}"),
    )
}

pub fn build_registry() -> ToolRegistry {
    build_registry_with_provider(None, false, None)
}

pub fn build_registry_with_provider(
    provider: Option<std::sync::Arc<dyn cua_driver_core::consent::ProtectedConsentProvider>>,
    host_owns_permission_ux: bool,
    host_bundle_id: Option<String>,
) -> ToolRegistry {
    build_registry_with_provider_and_overlay(
        provider,
        host_owns_permission_ux,
        host_bundle_id,
        false,
    )
}

pub(crate) fn build_registry_with_provider_and_overlay(
    provider: Option<std::sync::Arc<dyn cua_driver_core::consent::ProtectedConsentProvider>>,
    host_owns_permission_ux: bool,
    host_bundle_id: Option<String>,
    cursor_overlay_enabled: bool,
) -> ToolRegistry {
    #[cfg(target_os = "windows")]
    {
        cua_driver_core::desktop_state::desktop().install(crate::events::watch);
        impl_::build_registry_with_provider_and_overlay(
            provider,
            host_owns_permission_ux,
            host_bundle_id,
            cursor_overlay_enabled,
        )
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
