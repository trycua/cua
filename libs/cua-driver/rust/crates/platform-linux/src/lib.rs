// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Linux platform backend for cua-driver-rs.
//!
//! Background automation on Linux via:
//! - /proc filesystem for process enumeration
//! - X11 _NET_CLIENT_LIST for window enumeration
//! - X11 XSendEvent for background mouse/keyboard injection (no focus steal)
//! - AT-SPI D-Bus protocol for accessibility tree (via subprocess bridge)
//! - xwd/scrot/import for window screenshots
//!
//! Wayland: falls back to xdg-output and virtual-keyboard protocols when
//! running under a Wayland compositor with XWayland support.

// Off Linux the crate still builds (so workspace-wide checks compile on every
// host) but its native backends are cfg'd out, which strands the shared
// helpers they call. They are live on Linux, where dead_code stays enforced.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]
use cua_driver_core::wire::Wire;

// Un-gated so its unit tests run on every host.
#[cfg(any(target_os = "linux", all(test, unix)))]
mod child_stdio;
pub mod health_report;
pub mod overlay;
pub mod overlay_capture;
pub mod registry;

#[cfg(target_os = "linux")]
pub mod x11;

#[cfg(any(target_os = "linux", test))]
mod x11_client_pid;

// Pure X11 spare-keycode planning, contiguous keymap-run batching, and
// non-ASCII typing pacing; un-gated so its unit tests run on every host.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) mod x11_text_plan;

// Pure X11 MPX master/uinput-slave pooling and hotplug-guard decisions;
// un-gated so its unit tests run on every host.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) mod x11_mpx_pool;

#[cfg(target_os = "linux")]
pub mod input;

#[cfg(target_os = "linux")]
mod os;

#[cfg(target_os = "linux")]
mod toolkit;
#[cfg(target_os = "linux")]
pub mod tty;
#[cfg(target_os = "linux")]
mod window_target;

#[cfg(target_os = "linux")]
pub mod proc_fs;

#[cfg(target_os = "linux")]
pub mod browser_platform;

#[cfg(target_os = "linux")]
pub mod installed_apps;

#[cfg(target_os = "linux")]
pub mod capture;
#[cfg(target_os = "linux")]
mod clipboard;
// Un-gated so its unit tests run on every host.
#[cfg(any(target_os = "linux", all(test, unix)))]
mod clipboard_file;
#[cfg(target_os = "linux")]
mod interaction;

#[cfg(target_os = "linux")]
pub mod atspi;

// Pure AT-SPI checked/expanded/selected state derivation and formatting;
// un-gated so its unit tests run on every host.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) mod atspi_state;

// AT-SPI cold-bridge retry policy; un-gated so its unit tests run on every
// host.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) mod atspi_bridge_retry;

// Chromium/Electron identity matching; un-gated so its unit tests run on every
// host.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) mod chromium;

#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) mod atspi_bounds;

#[cfg(any(target_os = "linux", test))]
mod snapshot_queries;

#[cfg(target_os = "linux")]
pub mod a11y;

#[cfg(target_os = "linux")]
pub mod recording_hooks;
#[cfg(target_os = "linux")]
pub mod security_prompt;

#[cfg(target_os = "linux")]
mod video;

#[cfg(target_os = "linux")]
pub mod wayland;

// Pure WAYLAND_DISPLAY validation and missing-display diagnostics; un-gated so
// their unit tests run on every host.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) mod wayland_display;

// Pure generic-Wayland foreign-toplevel PID correlation, systemd user unit
// parsing, XDG desktop-entry Exec parsing, and capture ownership verification;
// un-gated so its unit tests run on every host.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) mod foreign_toplevel_pid;

// Pure generic wlroots foreign-toplevel target selection, ownership checks,
// activation confirmation, and focus-restore decisions; un-gated so unit tests
// run on every host.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) mod wlr_foreign_toplevel;

pub mod desktop;

// Pure KWin desktop-entry registration diagnostics; un-gated so their unit
// tests run on every host.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub mod kwin_registration;

mod routes;

#[cfg(target_os = "linux")]
pub mod pointer_shape;

/// Install the Linux [`cua_driver_core::pointer_shape::PointerShapeBackend`]
/// (and the X11 real-cursor probe for `cursor_shape`). False off Linux, when
/// no display is reachable, or when a backend is already installed.
pub fn install_pointer_shape_backend() -> bool {
    #[cfg(target_os = "linux")]
    {
        pointer_shape::install()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

// `terminal` is OS-independent (pure string matching + a thin x11 hook).
// Keeping it un-gated lets the unit tests run on any host.
pub mod terminal;

// Pure background pixel-click routing facts; un-gated so their unit tests run
// on every host.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod at_point_policy;

// Pure post-write AT-SPI type_text read-back classification, settling, and
// result formatting; un-gated so its unit tests run on every host.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) mod type_text_readback;

// Pure screen-lock probe ordering, session matching, admission decisions, and
// guard wrapper; un-gated so their unit tests run on every host.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod screen_lock;

// Pure X11 foreground keyboard focus-readiness policy and state machine;
// un-gated so its unit tests run on every host.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) mod x11_focus_ready;

// Pure KWin Wayland foreground keyboard readiness, gate-verdict, and
// focus-guarded read-back state machines; un-gated so unit tests run on every
// host.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) mod kwin_input_ready;

#[cfg(target_os = "linux")]
pub mod xauth;

#[cfg(target_os = "linux")]
pub mod session_bus;

/// Process-environment overrides for unit tests. Every lib test that changes
/// display variables must go through [`test_env::unreachable_x11_display`] so
/// writers are serialized and the prior values are restored even on panic.
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod test_env {
    use std::{
        ffi::OsString,
        path::Path,
        process::{Child, Command, Stdio},
        sync::{Mutex, MutexGuard},
    };

    const CHILD: &str = "CUA_TEST_CHILD";

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// `test` run again in a child process, in the session of `runtime` and
    /// without the host's session variables. The child must not start another:
    /// one that misses its own case would run itself again without end.
    pub(crate) fn child(test: &str, runtime: &Path) -> Command {
        assert!(std::env::var_os(CHILD).is_none(), "{test} missed its case");
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", test, "--nocapture"])
            .env_clear()
            .env(CHILD, "1")
            .env("HOME", runtime)
            .env("XDG_RUNTIME_DIR", runtime);
        if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
            child.env("LD_LIBRARY_PATH", path);
        }
        child
    }

    /// Wait for a [`child`], which has to run its test and pass it.
    pub(crate) fn assert_passes(child: &mut Command) {
        let result = child.output().unwrap();
        let said = String::from_utf8_lossy(&result.stdout);
        let passed = result.status.success() && said.contains("1 passed");
        let errors = String::from_utf8_lossy(&result.stderr);
        assert!(passed, "{child:?}: {said}{errors}");
    }

    /// A private X server without a window manager, stopped when dropped.
    pub(crate) struct Xvfb {
        process: Child,
        pub(crate) display: String,
    }

    impl Xvfb {
        /// One client owns every window it creates, whatever `_NET_WM_PID` it
        /// sets. A test whose client plays several processes needs a server
        /// that cannot tell: this passes as `args`.
        pub(crate) const TRUSTS_NET_WM_PID: &'static [&'static str] = &["-extension", "X-Resource"];

        pub(crate) fn start(args: &[&str]) -> Self {
            use std::io::{BufRead as _, BufReader};
            let mut process = Command::new("Xvfb")
                .args(["-displayfd", "1", "-nolisten", "tcp"])
                .args(args)
                .stdout(Stdio::piped())
                .spawn()
                .expect("install xvfb to run X11 tests");
            let mut number = String::new();
            BufReader::new(process.stdout.take().unwrap())
                .read_line(&mut number)
                .unwrap();
            let display = format!(":{}", number.trim());
            Self { process, display }
        }
    }

    impl Drop for Xvfb {
        fn drop(&mut self) {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }

    /// Whether this process is the run of the ignored `test` that has an
    /// [`Xvfb`] of its own. The first process starts that run, waits for it to
    /// pass and gets `false`.
    pub(crate) fn has_own_xvfb(test: &str, args: &[&str]) -> bool {
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        let (server, home) = (Xvfb::start(args), tempfile::tempdir().unwrap());
        let mut run = child(test, home.path());
        assert_passes(run.arg("--ignored").env("DISPLAY", &server.display));
        false
    }

    static X11_FOCUS_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Serialize live-X11 unit tests that share the process `DISPLAY` and
    /// mutate input focus, window mapping, or root EWMH properties.
    pub(crate) fn x11_focus_lock() -> &'static tokio::sync::Mutex<()> {
        &X11_FOCUS_LOCK
    }

    pub(crate) struct DisplayOverride {
        display: Option<OsString>,
        wayland_display: Option<OsString>,
        _lock: MutexGuard<'static, ()>,
    }

    /// Point `DISPLAY` at a server that cannot exist and hide
    /// `WAYLAND_DISPLAY`, so the X11 path is taken and its connect fails
    /// regardless of the host session.
    pub(crate) fn unreachable_x11_display() -> DisplayOverride {
        x11_display(":9999999")
    }

    /// Point `DISPLAY` at `display` and hide `WAYLAND_DISPLAY`.
    pub(crate) fn x11_display(display: &str) -> DisplayOverride {
        let lock = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let guard = DisplayOverride {
            display: std::env::var_os("DISPLAY"),
            wayland_display: std::env::var_os("WAYLAND_DISPLAY"),
            _lock: lock,
        };
        std::env::set_var("DISPLAY", display);
        std::env::remove_var("WAYLAND_DISPLAY");
        crate::desktop::reclassify();
        guard
    }

    impl Drop for DisplayOverride {
        fn drop(&mut self) {
            for (name, value) in [
                ("DISPLAY", self.display.take()),
                ("WAYLAND_DISPLAY", self.wayland_display.take()),
            ] {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
            crate::desktop::reclassify();
        }
    }
}

/// Pure WSL-detection predicate, split out from `is_wsl` so both branches
/// are unit-testable without the process-global env / `OnceLock` cache.
/// `wsl_env` mirrors `$WSL_DISTRO_NAME`/`$WSL_INTEROP` being set; `osrelease`
/// is the `/proc/sys/kernel/osrelease` contents.
fn detect_wsl(wsl_env_set: bool, osrelease: Option<&str>) -> bool {
    if wsl_env_set {
        return true;
    }
    osrelease
        .map(|s| {
            let s = s.to_ascii_lowercase();
            s.contains("microsoft") || s.contains("wsl")
        })
        .unwrap_or(false)
}

/// True when this process is running under WSL (Windows Subsystem for Linux).
/// WSL leaks its identity through the kernel release string ("microsoft" /
/// "WSL") and `/proc/sys/kernel/osrelease`.
fn is_wsl() -> bool {
    let env_set =
        std::env::var_os("WSL_DISTRO_NAME").is_some() || std::env::var_os("WSL_INTEROP").is_some();
    let osrelease = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok();
    detect_wsl(env_set, osrelease.as_deref())
}

/// Actionable hint appended to "no usable display" errors. Tailored for WSL,
/// where the common failure is "no real X/Wayland display, or WSLg geometry
/// isn't resolvable". Kept as a trailing fragment so callers can splice it
/// onto a more specific message. See issue #2005.
pub fn no_display_hint() -> String {
    let neither_display_set =
        std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none();
    if is_wsl() {
        " — no usable display detected (WSL). WSLg provides $DISPLAY/$WAYLAND_DISPLAY \
         under a recent Windows 11 + 'wsl --update'; on older setups install an X server \
         (e.g. VcXsrv) and export DISPLAY. cua-driver needs a real display to capture and \
         report screen size."
            .to_owned()
    } else if neither_display_set {
        " — no usable display detected: neither $DISPLAY (X11) nor $WAYLAND_DISPLAY is set. \
         Start an X server / Wayland compositor (or Xvfb for headless) before running cua-driver."
            .to_owned()
    } else {
        String::new()
    }
}

pub fn register_tools() -> Wire {
    #[cfg(target_os = "linux")]
    wayland::ensure_nested_session();
    registry::build_registry()
}

pub fn register_tools_with_cursor(cfg: cursor_overlay::CursorConfig) -> Wire {
    register_tools_with_cursor_and_provider(None, cfg)
}

pub fn register_tools_with_cursor_and_provider(
    provider: Option<std::sync::Arc<dyn cua_driver_core::wire::ProtectedConsentProvider>>,
    cfg: cursor_overlay::CursorConfig,
) -> Wire {
    #[cfg(target_os = "linux")]
    wayland::ensure_nested_session();
    let cursor_overlay_enabled = cfg.enabled;
    if cursor_overlay_enabled {
        overlay::init(cfg);
    }
    registry::build_registry_with_provider_and_overlay(provider, cursor_overlay_enabled)
}

/// Standalone daemon startup recovery. Keep this out of registry construction:
/// read-only commands such as describe/list-tools must not mutate X11 devices.
#[cfg(target_os = "linux")]
pub fn recover_orphaned_mpx_devices() {
    input::release_orphaned_master_pairs();
}

/// Release any MPX master pairs still held by this process during clean shutdown.
#[cfg(target_os = "linux")]
pub fn shutdown_mpx_devices() {
    input::release_all_master_pairs();
}

#[cfg(test)]
mod display_detection_tests {
    use super::detect_wsl;

    #[test]
    fn wsl_env_var_short_circuits() {
        // $WSL_DISTRO_NAME / $WSL_INTEROP present → WSL regardless of osrelease.
        assert!(detect_wsl(true, None));
        assert!(detect_wsl(true, Some("6.1.0-generic")));
    }

    #[test]
    fn wsl2_osrelease_microsoft_tag_detected() {
        // Real WSL2 kernel release string (verified live on a WSL2 box).
        assert!(detect_wsl(false, Some("6.18.33.1-microsoft-standard-WSL2")));
    }

    #[test]
    fn wsl1_osrelease_microsoft_tag_detected() {
        // WSL1 kernels also carry the Microsoft tag, mixed-case.
        assert!(detect_wsl(false, Some("4.4.0-19041-Microsoft")));
    }

    #[test]
    fn plain_linux_is_not_wsl() {
        assert!(!detect_wsl(false, Some("6.8.0-39-generic")));
        assert!(!detect_wsl(false, None));
    }
}
