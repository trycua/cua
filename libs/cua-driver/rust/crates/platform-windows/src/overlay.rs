// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Where Windows draws the agent cursors of [`cursor_overlay::OVERLAY`].

#[cfg(target_os = "windows")]
mod layered;

#[cfg(target_os = "windows")]
pub use layered::{CaptureExcluder, CAPTURE_EXCLUSION_METHOD};

/// Start the overlay with `config`. It opens nothing until a cursor shows.
pub fn init(config: cursor_overlay::CursorConfig) {
    cursor_overlay::OVERLAY.init(config);
    cursor_overlay::OVERLAY.start(open);
}

fn open() -> cursor_overlay::Opened {
    #[cfg(target_os = "windows")]
    {
        layered::LayeredSurface::open()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err(cua_driver_core::agent_cursor::OverlayUnavailableReason::InitializationFailed)
    }
}
