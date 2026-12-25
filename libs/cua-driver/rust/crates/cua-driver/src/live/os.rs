// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What the live layer needs to know about the operating system. The rules
//! that use these facts are platform-neutral, so every platform builds and
//! tests them. Input, capture and accessibility stay in the native SDK;
//! capture backends are in `source` and process identity in `target`.

use std::time::Duration;

/// The modifier of application shortcuts.
pub const PRIMARY: &str = if cfg!(target_os = "macos") {
    "cmd"
} else {
    "ctrl"
};

/// AppKit shows hover feedback only in the active app. There a hover needs
/// foreground delivery, and it activates the view's window first.
pub const HOVER_ACTIVATES: bool = cfg!(target_os = "macos");

/// Check the native receipt for this exact window. On X11, bring_to_front
/// reports the requested ID and the old active window, so independently
/// read the keyboard focus (including focused descendants) after the call.
pub async fn activation_verified(data: &serde_json::Value, pid: u32, id: u64) -> bool {
    if data["activated"] == true
        && data["pid"] == pid
        && data["window_id"] == id
        && data["exact_window_effect"]["verified"] == true
    {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        use platform_linux::{wayland, x11};
        if wayland::is_wayland() {
            return tokio::task::spawn_blocking(move || {
                wayland::hyprland::is_session()
                    && wayland::hyprland::target_is_active(id, Some(pid)).unwrap_or(false)
            })
            .await
            .unwrap_or(false);
        }
        data["window_id"] == id
            && tokio::task::spawn_blocking(move || x11::focused_window_among(&[id]) == Some(id))
                .await
                .unwrap_or(false)
    }
    #[cfg(target_os = "windows")]
    {
        let expected = format!("0x{id:x}");
        data["landed_on_target"] == true
            && data["target_hwnd"] == expected
            && data["now_fg_hwnd"] == expected
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    false
}

/// The accessibility role of a native tooltip that is its own window. Its
/// image is shown read only and never becomes the actor's window.
pub const TOOLTIP_ROLE: Option<&str> = if cfg!(target_os = "macos") {
    Some("AXHelpTag")
} else {
    None
};

/// macOS window bounds are in points. Windows reports physical pixels and
/// the Wayland desktop frame uses logical pixels.
pub const BOUNDS_IN_POINTS: bool = cfg!(target_os = "macos");

/// How long an app needs to register a pointer move as a hover where the
/// native move returns first. The X11 SDK dwells inside its own move
/// (`move_dwell_ms`).
pub fn hover_dwell() -> Option<Duration> {
    #[cfg(target_os = "windows")]
    {
        Some(platform_windows::input::mouse::hover_dwell())
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// The dwell a desktop pointer move asks of the SDK. On X11 a desktop move
/// observes hover effects only with one, so use the SDK default.
pub fn move_dwell_ms() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        (!platform_linux::wayland::is_wayland())
            .then(|| platform_linux::input::clamp_hover_dwell(None))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// On X11 a field can read back immediately and still post a validation
/// dialog on a later event-loop turn. Respect a shorter host observation
/// budget, including zero.
pub fn edit_window_wait() -> Duration {
    #[cfg(target_os = "linux")]
    if !platform_linux::wayland::is_wayland() {
        return cua_driver_core::window_observation::window_change_timeout()
            .min(Duration::from_millis(300));
    }
    Duration::ZERO
}

/// Whether an app's windows can be open but out of reach of the on-screen
/// window list, on another macOS Space.
pub const SPACES: bool = cfg!(target_os = "macos");

/// The budget of the single read-only retry after a cold accessibility
/// provider returned no control within the default walk. The first Windows
/// UIA call can still be loading COM or connecting to the provider.
pub const COLD_TREE_RETRY_MS: Option<u64> = if cfg!(target_os = "windows") {
    Some(5_000)
} else {
    None
};

/// Whether native menus fit the session's delivery. The X11 menu tool binds
/// the window and honors background delivery. Other native menu routes may
/// activate a window, so they need foreground delivery.
pub fn menus(foreground: bool) -> bool {
    #[cfg(target_os = "linux")]
    {
        let _ = foreground;
        platform_linux::desktop::desktop() == platform_linux::desktop::Desktop::X11
    }
    #[cfg(not(target_os = "linux"))]
    {
        foreground
    }
}

/// Report only the selected window. AX focus is scoped to this process.
/// An unknown fact (including Wayland without a focus source) is None.
pub fn focus(_pid: u32, window: u64) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        (!platform_linux::wayland::is_wayland())
            .then(|| platform_linux::x11::focused_window_among(&[window]))
            .flatten()
    }
    #[cfg(target_os = "windows")]
    {
        platform_windows::input::mouse::foreground_window()
            .ok()
            .filter(|id| *id == window)
    }
    #[cfg(target_os = "macos")]
    {
        platform_macos::ax::bindings::focused_window_id_of_pid(_pid as i32)
            .map(|id| u64::from(id.own))
            .filter(|id| *id == window)
    }
}

/// The Windows SDK's owned_windows list can include another process's dialog.
pub fn owned_by(_pid: u32, _window: u64) -> bool {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::{Foundation::HWND, UI::WindowsAndMessaging::GetWindowThreadProcessId};
        let mut actual = 0;
        // SAFETY: GetWindowThreadProcessId checks the handle. The out pointer
        // is writable and lives until this synchronous query returns.
        unsafe {
            GetWindowThreadProcessId(HWND(_window as *mut _), Some(&mut actual)) != 0
                && actual == _pid
        }
    }
    #[cfg(not(target_os = "windows"))]
    false
}

/// Only classify a visible process and resolve its profile path from process
/// metadata. Never connects to a debugger, reads a profile, enumerates private
/// tabs, or initiates browser approval.
pub async fn browser_info(
    pid: u32,
) -> Option<(
    cua_driver_core::browser::BrowserClassification,
    Option<std::path::PathBuf>,
)> {
    use cua_driver_core::browser::{profile_directory, BrowserPlatform};
    #[cfg(target_os = "linux")]
    use platform_linux::browser_platform::LinuxBrowserPlatform as Platform;
    #[cfg(target_os = "macos")]
    use platform_macos::browser::MacOsBrowserPlatform as Platform;
    #[cfg(target_os = "windows")]
    use platform_windows::browser_platform::WindowsBrowserPlatform as Platform;
    let process = Platform.process(i64::from(pid)).await.ok()?;
    if !process.classification.is_browser() {
        return None;
    }
    let profile = profile_directory(&Platform, &process);
    Some((process.classification, profile))
}

pub async fn browser(pid: u32) -> Option<cua_driver_core::browser::BrowserClassification> {
    browser_info(pid).await.map(|(class, _)| class)
}
