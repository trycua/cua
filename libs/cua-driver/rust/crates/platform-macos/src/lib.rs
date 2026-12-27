// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS platform backend for cua-driver-rs.
//!
//! Provides background automation on macOS via:
//! - Accessibility (AX) API for UI tree walking and element interaction
//! - CGEvent / SkyLight SPI for background mouse and keyboard injection
//! - NSRunningApplication / NSWorkspace for app enumeration and lifecycle
//! - CGWindow / ScreenCaptureKit for window enumeration and screenshots

// Native steps return `Result<_, Refusal>`: the error arm is the whole answer,
// built once per call and handed to core, not an error that propagates through
// a hot path.
#![allow(clippy::result_large_err)]

#[cfg(target_os = "macos")]
pub mod apple_events;
#[cfg(target_os = "macos")]
pub mod apps;
#[cfg(target_os = "macos")]
pub mod ax;
#[cfg(target_os = "macos")]
pub mod browser;
#[cfg(target_os = "macos")]
pub mod capture;
#[cfg(target_os = "macos")]
mod capture_binding;
#[cfg(target_os = "macos")]
pub mod capture_consent;
#[cfg(target_os = "macos")]
mod clipboard;
#[cfg(target_os = "macos")]
pub mod cursor;
#[cfg(target_os = "macos")]
pub mod display_awake;
#[cfg(target_os = "macos")]
pub mod document_edit;
#[cfg(target_os = "macos")]
mod event_cache;
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub mod events;
// Asks the system for nothing, so its tests run on every host.
#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub mod focus;
#[cfg(target_os = "macos")]
pub mod focus_steal;
#[cfg(target_os = "macos")]
pub mod grant_prompt;
#[cfg(target_os = "macos")]
mod health_report;
#[cfg(target_os = "macos")]
pub mod hid_activity;
#[cfg(target_os = "macos")]
pub mod input;
#[cfg(target_os = "macos")]
pub mod key_focus_guard;
#[cfg(target_os = "macos")]
mod os;
#[cfg(target_os = "macos")]
mod permission_observation;
#[cfg(target_os = "macos")]
pub mod permissions;
#[cfg(target_os = "macos")]
pub mod pointer_shape;
#[cfg(target_os = "macos")]
pub mod recording_hooks;
#[cfg(target_os = "macos")]
mod registry;
#[cfg(target_os = "macos")]
pub mod running_image;
#[cfg(target_os = "macos")]
pub mod security_prompt;
#[cfg(target_os = "macos")]
pub mod session;
#[cfg(target_os = "macos")]
pub mod terminal;
#[cfg(target_os = "macos")]
pub mod video_sckit;
#[cfg(target_os = "macos")]
pub mod virtual_display;
#[cfg(target_os = "macos")]
pub mod window_change_detector;
#[cfg(target_os = "macos")]
mod window_kind;
#[cfg(target_os = "macos")]
pub mod windows;

#[cfg(target_os = "macos")]
pub use ax::main_thread::{run_main_runloop, stop_main_runloop};

use cua_driver_core::tool::ToolRegistry;

/// Install the macOS presence pointer-shape backend (AX hit-test, NSCursor
/// readout, pointer warp) into `cua_driver_core::pointer_shape`. Returns
/// false off macOS or when a backend was already installed.
pub fn install_pointer_shape_backend() -> bool {
    #[cfg(target_os = "macos")]
    {
        pointer_shape::install()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Register all macOS tools.  For programs that don't restructure `main`
/// (e.g. test harnesses), the overlay is skipped.
pub fn register_tools() -> ToolRegistry {
    #[cfg(target_os = "macos")]
    {
        let mut r = ToolRegistry::new();
        registry::register_all(&mut r, false, false, None);
        r
    }
    #[cfg(not(target_os = "macos"))]
    {
        ToolRegistry::new()
    }
}

/// Register all macOS tools and initialise the cursor overlay channel.
///
/// After calling this, `main()` must call
/// `platform_macos::cursor::overlay::run_on_main_thread()` on the OS
/// main thread to actually display the overlay.
pub fn register_tools_with_cursor(
    cfg: cursor_overlay::CursorConfig,
    host_owns_permission_ux: bool,
    host_bundle_id: Option<String>,
) -> ToolRegistry {
    register_tools_with_cursor_and_provider(None, cfg, host_owns_permission_ux, host_bundle_id)
}

/// Register all macOS tools with a constructor-installed protected host.
///
/// This is used by the canonical SDK runtime. The original public constructor
/// remains unchanged for callers that do not host protected consent.
pub fn register_tools_with_cursor_and_provider(
    provider: Option<std::sync::Arc<dyn cua_driver_core::consent::ProtectedConsentProvider>>,
    cfg: cursor_overlay::CursorConfig,
    host_owns_permission_ux: bool,
    host_bundle_id: Option<String>,
) -> ToolRegistry {
    #[cfg(target_os = "macos")]
    {
        let graphic_access = session::has_graphic_access();
        let cursor_overlay_unavailable_reason = if !cfg.enabled {
            Some(cua_driver_core::agent_cursor::OverlayUnavailableReason::NotEnabledByHost)
        } else if !graphic_access {
            Some(cua_driver_core::agent_cursor::OverlayUnavailableReason::NoGraphicAccess)
        } else {
            None
        };
        let cursor_overlay_available =
            cursor_overlay_facility_available(cfg.enabled, graphic_access);
        if cursor_overlay_available {
            cursor::overlay::init(cfg);
        }
        // System cursor shape reporting is independent of the agent-cursor
        // overlay: a remote viewer wants the I-beam even when Cua draws no
        // cursor of its own. It needs only a Window Server session, so it is
        // gated on graphic access rather than on `cfg.enabled`.
        if session::has_graphic_access() {
            cursor::shape::install();
        }
        // Keep the display awake while tools run, so the screen saver and
        // display sleep do not lock the session mid-task.
        display_awake::install();
        let mut r = ToolRegistry::new_with_protected_consent_provider(provider);
        registry::register_all_with_overlay_reason(
            &mut r,
            cursor_overlay_available,
            cursor_overlay_unavailable_reason,
            host_owns_permission_ux,
            host_bundle_id,
        );
        r
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = cfg;
        let _ = host_owns_permission_ux;
        let _ = host_bundle_id;
        let _ = provider;
        ToolRegistry::new()
    }
}

#[cfg(target_os = "macos")]
fn cursor_overlay_facility_available(enabled: bool, graphic_access: bool) -> bool {
    enabled && graphic_access
}
