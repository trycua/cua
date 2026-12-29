// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which Linux processes are Chromium or Electron, and what a read of their
//! AT-SPI tree says when its web content is not published yet.
//!
//! Chromium keeps its AT-SPI tree off until the first `GetAttributes` wake,
//! then publishes `DocumentWeb` children asynchronously, so its first read
//! gets the longer budget of `cua_driver_core::walk_budget::cold_start`.
//!
//! Kept free of X11, AT-SPI, and `/proc` I/O (aside from the small Linux-only
//! [`is_chromium_process`] wrapper) so its unit tests run on every host.

use std::path::Path;

pub(crate) fn is_chromium_identity(name: &str) -> bool {
    // "helium" is also an ordinary word, so match only the executable itself.
    let file = Path::new(name).file_name();
    if file.is_some_and(|file| file.eq_ignore_ascii_case("helium")) {
        return true;
    }
    let name = name.to_ascii_lowercase();
    let products = [
        "chrome", "chromium", "electron", "brave", "edge", "msedge", "vivaldi", "opera", "arc",
        "thorium", "iridium", "yandex",
    ];
    name.split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|token| products.contains(&token))
}

pub(crate) fn is_chromium(name: &str) -> bool {
    // BrowserOS neo ships as browserclaw. Match the executable only, not a
    // directory token or a helper name, and keep product-specific setup off.
    Path::new(name)
        .file_name()
        .is_some_and(|file| file == "browserclaw")
        || is_chromium_identity(name)
}

/// Whether an AT-SPI `Application.ToolkitName` reports Chromium (covers
/// Chromium browsers, Electron apps, and CEF embedders).
pub(crate) fn is_chromium_toolkit(toolkit: &str) -> bool {
    toolkit.trim().eq_ignore_ascii_case("chromium")
}

/// Whether a process is Chromium- or Electron-based from single-process facts:
/// its executable path (including packaged Electron layouts via
/// `is_electron_app_layout`), process name, window/compositor app name, or
/// single-process Chromium helper argv.
pub(crate) fn is_chromium_or_electron(
    executable: Option<&Path>,
    process_name: Option<&str>,
    window_app_name: Option<&str>,
    cmdline: Option<&[u8]>,
) -> bool {
    if executable.is_some_and(cua_driver_core::browser::is_electron_app_layout) {
        return true;
    }
    if executable.is_some_and(|path| is_chromium(&path.to_string_lossy())) {
        return true;
    }
    if process_name.is_some_and(is_chromium) {
        return true;
    }
    if window_app_name.is_some_and(is_chromium) {
        return true;
    }
    cmdline.is_some_and(crate::at_point_policy::cmdline_is_chromium_helper)
}

/// Read single-process `/proc` facts for `pid` (never walks unrelated PIDs) to
/// decide whether it is a Chromium or Electron process.
#[cfg(target_os = "linux")]
pub(crate) fn is_chromium_process(pid: u32, window_app_name: Option<&str>) -> bool {
    let executable = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
    let process_name = crate::proc_fs::live_process_name(pid);
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok();
    is_chromium_or_electron(
        executable.as_deref(),
        process_name.as_deref(),
        window_app_name,
        cmdline.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chromium_and_electron_detection_matches_browsers_layouts_and_helpers() {
        for name in [
            "chrome",
            "google-chrome",
            "chromium",
            "chromium-browser",
            "electron",
            "CuaTestHarness.Electron",
            "brave-browser",
            "msedge",
            "microsoft-edge",
            "vivaldi-bin",
            "opera",
            "helium",
            "/opt/browserclaw/browserclaw",
        ] {
            assert!(
                is_chromium_or_electron(None, Some(name), None, None),
                "{name}"
            );
        }
        assert!(is_chromium_or_electron(
            None,
            Some("flatpak-app"),
            Some("chromium"),
            None
        ));
        assert!(is_chromium_or_electron(
            Some(Path::new("/usr/lib/chromium/chromium (deleted)")),
            None,
            None,
            None
        ));
        assert!(is_chromium_or_electron(
            None,
            Some("custom-shell"),
            None,
            Some(b"/opt/app/shell\0--type=renderer\0")
        ));
        for non_chromium in [
            "firefox",
            "gedit",
            "kate",
            "soffice.bin",
            "gimp-3.0",
            "gnome-terminal",
            "search-worker",
            "ledger-service",
            "helium-helper",
            "browserclaw-helper",
        ] {
            assert!(
                !is_chromium_or_electron(None, Some(non_chromium), None, None),
                "{non_chromium}"
            );
        }

        // Packaged Electron app with an arbitrary executable name (e.g. `code`).
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("code");
        std::fs::write(&exe, b"").unwrap();
        assert!(!is_chromium_or_electron(
            Some(&exe),
            Some("code"),
            None,
            None
        ));
        let resources = dir.path().join("resources");
        std::fs::create_dir_all(&resources).unwrap();
        std::fs::write(resources.join("app.asar"), b"").unwrap();
        assert!(is_chromium_or_electron(
            Some(&exe),
            Some("code"),
            None,
            None
        ));

        assert!(is_chromium_toolkit("chromium"));
        assert!(is_chromium_toolkit(" Chromium "));
        assert!(!is_chromium_toolkit("GTK"));
        assert!(!is_chromium_toolkit("Qt"));
    }
}
