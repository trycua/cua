// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Where Linux draws the agent cursors of [`cursor_overlay::OVERLAY`].
//!
//! - X11: one small click-through window per cursor.
//! - Wayland with `zwlr_layer_shell_v1`: one click-through layer per output.
//! - GNOME: the bundled Shell helper draws the cursor inside the compositor.
//!
//! An X11 window never covers a Wayland desktop correctly, so a session that
//! takes the X11 input routes through XWayland draws nothing.

use cua_driver_core::agent_cursor::OverlayUnavailableReason;
pub use cursor_overlay::{draws_cursor, OverlayCommand, OVERLAY};

use crate::desktop::Desktop;

#[cfg(target_os = "linux")]
pub(crate) mod x11;

/// Start the overlay with `config`. It opens nothing until a cursor shows.
pub fn init(config: cursor_overlay::CursorConfig) {
    OVERLAY.init(config);
    OVERLAY.start(|| open(crate::desktop::desktop()));
}

fn open(desktop: Desktop) -> cursor_overlay::Opened {
    match desktop {
        #[cfg(target_os = "linux")]
        Desktop::X11 => x11::X11Surface::open(),
        #[cfg(target_os = "linux")]
        Desktop::Wayland(_) => {
            use crate::wayland::{overlay::LayerSurface, shell_cursor::ShellCursor, shell_helper};
            if shell_helper::semantic_cursor_available() {
                return Ok(Box::new(ShellCursor::semantic()));
            }
            LayerSurface::open().or_else(|reason| {
                if shell_helper::available() {
                    Ok(Box::new(ShellCursor::legacy()))
                } else {
                    Err(reason)
                }
            })
        }
        _ => Err(OverlayUnavailableReason::UnsupportedCompositor),
    }
}

/// The title of every X11 cursor window, the name of the Windows overlay's class.
const X11_TITLE: &str = "Cua.AgentCursorOverlay";

/// Whether `title` is that of an agent cursor, of this or another driver. Those
/// of earlier releases end in the cursor's name.
pub(crate) fn is_overlay_title(title: &str) -> bool {
    title.starts_with(X11_TITLE)
}

/// Whether `window` belongs to the overlay's X11 connection. The focus guard
/// skips it: it is override-redirect but grabs nothing.
pub(crate) fn is_x11_overlay_window(window: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        x11::owns(window)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = window;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::Compositor;

    #[test]
    fn an_x11_window_is_never_opened_over_a_wayland_desktop() {
        for compositor in [Compositor::Hyprland, Compositor::Niri, Compositor::Other] {
            assert!(matches!(
                open(Desktop::XWayland(compositor)),
                Err(OverlayUnavailableReason::UnsupportedCompositor)
            ));
        }
    }
}
