// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows platform backend for cua-driver-rs.
//!
//! Background automation on Windows via:
//! - UI Automation (UIA / MSAA) for accessibility tree walking
//! - PostMessage(WM_LBUTTONDOWN/WM_LBUTTONUP) for background mouse injection
//! - PostMessage(WM_CHAR / WM_KEYDOWN/UP) for keyboard events
//! - Win32 EnumWindows / CreateToolhelp32Snapshot for enumeration
//! - PrintWindow / GDI BitBlt for screenshots
//!
//! ## Provenance
//!
//! Derived in part from Interface-Agent (MIT) and trope-cua (MIT); see
//! THIRD_PARTY_NOTICES.md.

// Off Windows the crate still builds its stubs (so workspace-wide checks
// compile on every host) but the Win32 code is cfg'd out, which strands the
// shared helpers and parameters it uses. They are live on Windows, where these
// lints stay enforced.
#![cfg_attr(not(target_os = "windows"), allow(dead_code, unused_variables))]
// Tool helpers return `Result<_, ToolResult>`: the error arm is the finished
// tool reply (see the note in cua-driver-core), not a propagated error.
#![allow(clippy::result_large_err)]

use cua_driver_core::tool::ToolRegistry;

#[cfg(any(target_os = "windows", test))]
mod cmdline_quote;
pub mod diagnostics;
#[cfg(target_os = "windows")]
pub mod dpi;
#[cfg(any(target_os = "windows", test))]
mod events;
#[cfg(any(target_os = "windows", test))]
mod focus;
pub mod health_report;
pub mod overlay;
pub mod recording_hooks;
pub mod terminal;
pub mod tools;

// Cross-platform: pure math for MOUSEEVENTF_VIRTUALDESK absolute-coord
// normalization. Lives outside the Windows-only `input` module so its
// unit tests run on any host (no Win32 runtime needed) — see issue #1979,
// where the multi-monitor normalization bug was diagnosable by pure math.
pub mod virtualdesk;

#[cfg(any(target_os = "windows", test))]
mod keycodes;

// Cross-platform: pure math for packing `(x, y)` into the `LPARAM` payload
// every `WM_MOUSE*` / `WM_*BUTTON*` message carries. Lives outside the
// Windows-only `input` module for the same reason as `virtualdesk` — the
// receiver-side `GET_X_LPARAM` sign-extension contract is a pure-math
// property we want to pin with cross-platform unit tests (the #1979 audit
// pass that lives in this commit).
pub mod lparam;

#[cfg(target_os = "windows")]
pub mod pointer_shape;

/// Install the Windows presence pointer-shape backend (UIA hit-test,
/// `GetCursorInfo` readout, `SetCursorPos` warp) into
/// `cua_driver_core::pointer_shape`. Returns false off Windows or when a
/// backend was already installed.
pub fn install_pointer_shape_backend() -> bool {
    #[cfg(target_os = "windows")]
    {
        pointer_shape::install()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

#[cfg(any(target_os = "windows", test))]
mod process_selection;

// Typed foreground input failures; cfg-independent so their tests run on any host.
#[cfg(any(target_os = "windows", test))]
mod foreground_error;

// Pure restore rule for foreground input turns; runs its table test on any host.
#[cfg(any(target_os = "windows", test))]
mod typing_turn;

// Pure target-aware Chromium classification for hybrid native windows (e.g.
// Win32/WPF/Office frames embedding CEF/WebView2 children); cfg-independent so
// its unit tests run on any host.
#[cfg(any(target_os = "windows", test))]
mod hybrid_chromium;

// Pure routing and refusal contract for untargeted background `type_text` on an
// unfocused window; cfg-independent so its unit tests run on any host.
#[cfg(any(target_os = "windows", test))]
mod unfocused_text;

#[cfg(target_os = "windows")]
pub mod win32;

#[cfg(target_os = "windows")]
pub mod browser_platform;

// Pure isolated-browser selection decision; cfg-independent so its unit
// tests run on any host.
#[cfg(any(target_os = "windows", test))]
mod browser_isolated_selection;

// Machine policy that forces extensions on an isolated browser; the key
// choice and policy assembly are cfg-independent so their unit tests run on
// any host.
#[cfg(any(target_os = "windows", test))]
mod browser_managed_policy;

// Pure path normalization and reparse-point resolution for the isolated
// browser installation check; cfg-independent so its unit tests run on any
// host.
#[cfg(any(target_os = "windows", test))]
mod browser_installation_path;

// Pure executable-path and owner verification for delegating File Explorer
// (`CabinetWClass`) window handoffs; cfg-independent so its unit tests run on
// any host.
#[cfg(any(target_os = "windows", test))]
mod explorer_handoff;

// Pure packaged-app window discovery and bounded polling loop; cfg-independent
// so its unit tests run on any host.
#[cfg(any(target_os = "windows", test))]
mod packaged_launch;

// Pure launch-token decision and command-line quoting for isolated browsers;
// cfg-independent so its unit tests run on any host.
#[cfg(any(target_os = "windows", test))]
mod browser_launch_token;

// Pure foreground-guard state machine for isolated browser launches;
// cfg-independent so its unit tests run on any host.
#[cfg(any(target_os = "windows", test))]
mod browser_launch_focus;

#[cfg(target_os = "windows")]
mod browser_standard_user;

// De-elevated `launch_app` for an elevated Driver (#3607).
#[cfg(target_os = "windows")]
pub mod standard_user_launch;

#[cfg(target_os = "windows")]
mod browser_consent_ui;
#[cfg(target_os = "windows")]
mod browser_setup_ui;

#[cfg(target_os = "windows")]
pub mod uia;

#[cfg(target_os = "windows")]
pub mod msaa;

#[cfg(target_os = "windows")]
pub mod input;

#[cfg(target_os = "windows")]
pub mod capture;
mod capture_admission;
#[cfg(any(target_os = "windows", test))]
mod capture_scale;
#[cfg(any(target_os = "windows", test))]
mod capture_source;
#[cfg(target_os = "windows")]
mod clipboard;

#[cfg(target_os = "windows")]
pub mod wgc;

// DXGI Desktop Duplication fast path for fullscreen flip-model Direct3D
// windows, whose content DWM does not keep up to date for PrintWindow.
#[cfg(target_os = "windows")]
mod dxgi_duplication;

#[cfg(target_os = "windows")]
pub mod launch_uwp;

#[cfg(any(target_os = "windows", test))]
struct RetryablePin {
    pinned: std::sync::atomic::AtomicBool,
    guard: std::sync::Mutex<()>,
}

#[cfg(any(target_os = "windows", test))]
impl RetryablePin {
    const fn new() -> Self {
        Self {
            pinned: std::sync::atomic::AtomicBool::new(false),
            guard: std::sync::Mutex::new(()),
        }
    }

    fn ensure<E>(&self, acquire: impl FnOnce() -> Result<(), E>) -> Result<(), E> {
        use std::sync::atomic::Ordering;

        if self.pinned.load(Ordering::Acquire) {
            return Ok(());
        }
        let _lock = self.guard.lock().unwrap_or_else(|e| e.into_inner());
        if self.pinned.load(Ordering::Acquire) {
            return Ok(());
        }
        acquire()?;
        self.pinned.store(true, Ordering::Release);
        Ok(())
    }
}

/// Hold one process-lifetime COM MTA reference via `CoIncrementMTAUsage` so
/// retiring Tokio blocking threads cannot tear down the MTA and unload
/// `uiautomationcore.dll` while retained UIA snapshots are still alive.
/// Transient failures are not cached so subsequent callers can retry.
#[cfg(target_os = "windows")]
pub fn keep_mta_alive() -> windows::core::Result<()> {
    use windows::Win32::System::Com::CoIncrementMTAUsage;

    static PINNED: RetryablePin = RetryablePin::new();
    PINNED.ensure(|| unsafe { CoIncrementMTAUsage().map(|_| ()) })
}

#[cfg(target_os = "windows")]
pub(crate) fn pin_mta_or_warn() {
    if let Err(error) = keep_mta_alive() {
        tracing::warn!(
            target: "platform_windows",
            "CoIncrementMTAUsage failed; COM MTA will not stay pinned across worker exits: {error}"
        );
    }
}

pub fn register_tools() -> ToolRegistry {
    tools::build_registry()
}

pub fn register_tools_with_cursor(cfg: cursor_overlay::CursorConfig) -> ToolRegistry {
    register_tools_with_cursor_and_provider(None, cfg, false, None)
}

pub fn register_tools_with_cursor_and_provider(
    provider: Option<std::sync::Arc<dyn cua_driver_core::consent::ProtectedConsentProvider>>,
    cfg: cursor_overlay::CursorConfig,
    host_owns_permission_ux: bool,
    host_bundle_id: Option<String>,
) -> ToolRegistry {
    let cursor_overlay_enabled = cfg.enabled;
    if cursor_overlay_enabled {
        overlay::init(cfg);
        overlay::run_on_thread();
    }
    tools::build_registry_with_provider_and_overlay(
        provider,
        host_owns_permission_ux,
        host_bundle_id,
        cursor_overlay_enabled,
    )
}

#[cfg(test)]
mod mta_pin_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    use super::RetryablePin;

    #[test]
    fn retries_after_transient_error_then_pins_once() {
        let pin = RetryablePin::new();
        let calls = AtomicUsize::new(0);

        let err = pin
            .ensure(|| {
                calls.fetch_add(1, Ordering::SeqCst);
                Err::<(), &str>("transient")
            })
            .unwrap_err();
        assert_eq!(err, "transient");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        pin.ensure(|| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok::<(), &str>(())
        })
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        pin.ensure(|| {
            calls.fetch_add(1, Ordering::SeqCst);
            Err::<(), &str>("must not run once pinned")
        })
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn concurrent_callers_acquire_at_most_once() {
        let pin = Arc::new(RetryablePin::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(8));

        let handles: Vec<_> = (0..8)
            .map(|_| {
                let pin = Arc::clone(&pin);
                let calls = Arc::clone(&calls);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    pin.ensure(|| {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Ok::<(), ()>(())
                    })
                    .unwrap();
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
