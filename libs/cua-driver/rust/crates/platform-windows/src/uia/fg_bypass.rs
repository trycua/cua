// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Foreground-steal bypass for UWP / XAML / WinUI UIA activation calls.
//!
//! UWP/XAML/WinUI apps self-foreground during UIA `InvokePattern.Invoke`
//! (and `ExpandCollapse.Expand`, `Toggle.Toggle`, `SelectionItem.Select` —
//! anything the XAML message-loop processes as an input-like event). The
//! XAML host unconditionally calls `SetForegroundWindow(self)` when handling
//! those, stealing focus from whatever the user had on top.
//!
//! Wrapping the call in `EnableWindow(host, FALSE) / call / EnableWindow(host, TRUE)`
//! silently suppresses the self-activation while letting the UIA pattern call
//! still execute — UIA pattern delivery uses the kernel accessibility channel,
//! not the input queue gated by `EnableWindow`.
//!
//! Empirical evidence (`flash-repro/14-multi-uwp-v3.ps1`, 2026-05-24):
//!   - Baseline UIA Invoke against UWP Calculator num5 button: user's
//!     foreground window dropped below the target in 91% of poller samples.
//!   - With this bypass: 0/507 z-drops across Calculator, Clock, Settings.
//!
//! Chromium / Electron hosts (`Chrome_WidgetWin_*`) exhibit the identical
//! self-foreground during UIA `Invoke` and are covered by the same shield (the
//! gate also accepts `is_chromium_target_window`). On Windows their content
//! window calls `SetForegroundWindow(self)` from the Invoke handler — measured
//! 7/8 background ax-bg actions stole focus before this; the `EnableWindow`
//! shield blocks it because a disabled top-level cannot become foreground while
//! the Invoke still lands over the a11y channel.
//!
//! Non-UWP / non-Chromium classic Win32 apps don't exhibit the bug
//! (`flash-repro/15-non-uwp.ps1`, Notepad: 0/45 baseline z-drops). The bypass
//! is therefore gated on `is_xaml_host_hwnd || is_chromium_target_window` and is
//! a no-op for other hosts.

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GA_ROOT};

/// RAII guard that disables a window on construction and restores its
/// previous enabled-state on Drop. Always re-arms on Drop even if the
/// wrapped action panics.
pub struct DisabledHwndGuard {
    hwnd: HWND,
    was_enabled: bool,
    armed: bool,
}

impl DisabledHwndGuard {
    /// Disable `hwnd` for the lifetime of the guard. No-op for null HWND.
    pub fn disable(hwnd: HWND) -> Self {
        if hwnd.0.is_null() {
            return Self {
                hwnd,
                was_enabled: false,
                armed: false,
            };
        }
        // `EnableWindow` returns nonzero iff the window was *previously
        // disabled* — invert to get the "was enabled" state we want to
        // restore at Drop time.
        let was_disabled = unsafe { EnableWindow(hwnd, false).as_bool() };
        Self {
            hwnd,
            was_enabled: !was_disabled,
            armed: true,
        }
    }
}

impl Drop for DisabledHwndGuard {
    fn drop(&mut self) {
        if self.armed {
            unsafe {
                let _ = EnableWindow(self.hwnd, self.was_enabled);
            }
        }
    }
}

/// Wrap an activation closure (Invoke / Expand / Toggle / SelectionItem.Select)
/// in a UWP foreground-steal bypass.
///
/// `host_hwnd` is the top-level HWND of the window that contains the target
/// UIA element. When it identifies as an XAML host (`is_xaml_host_hwnd`), the
/// HWND is disabled for the duration of `action`. For non-XAML / classic
/// Win32 hosts the closure runs unmodified — empirically those don't
/// self-foreground via the input-queue path that EnableWindow gates.
///
/// **Known limitation, WPF Buttons / TextBoxes:** WPF's automation peers
/// call `UIElement.Focus()` synchronously during the UIA Invoke /
/// ValuePattern.SetValue handler. `Focus()` routes through
/// `SetForegroundWindow`, which is NOT gated by EnableWindow. The bypass
/// has no effect there, and the daemon WILL transiently steal foreground
/// from the user. Restoring foreground from a non-UIAccess process is
/// blocked by the foreground-lock, so the only mitigation is to spawn
/// cua-driver-uia.exe (UIAccess-manifested worker) and route UIA
/// activations through it. See PR #1699 bg-modality tests for the
/// regression guards.
pub fn run_with_uwp_bypass<T>(host_hwnd: isize, action: impl FnOnce() -> T) -> T {
    let _guard = make_guard(host_hwnd);
    action()
}

/// Disables the hidden helper windows of a Chromium process for the lifetime of
/// the guard.
///
/// While a Chromium frame is occluded it parks its renderer input window
/// (`Chrome_RenderWidgetHostHWND`, "Chrome Legacy Window") under a hidden
/// `Chrome_WidgetWin_0` holder. A UIA action that needs the renderer makes
/// Chromium show that window, and showing it activates it, which moves the
/// foreground window even though the frame itself is disabled. A disabled
/// window cannot be activated, so disabling just those hidden helpers (never a
/// visible window the user could type into) closes that path. Every window is
/// re-enabled on drop.
pub struct HiddenChromiumGuard {
    windows: Vec<HWND>,
    // Also marked WS_EX_NOACTIVATE for the same window, so a helper that
    // Chromium shows during the call still cannot take the foreground.
    _no_activate: Vec<crate::input::NoActivateGuard>,
}

impl HiddenChromiumGuard {
    pub fn disable_for(top: HWND) -> Self {
        use windows::core::BOOL;
        use windows::Win32::Foundation::{LPARAM, TRUE};
        use windows::Win32::UI::WindowsAndMessaging::{
            EnumChildWindows, EnumWindows, GetClassNameW, GetWindowThreadProcessId, IsWindowVisible,
        };

        struct Scan {
            pid: u32,
            found: Vec<HWND>,
        }
        fn consider(scan: &mut Scan, window: HWND) {
            use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
            let mut buf = [0u16; 64];
            let n = unsafe { GetClassNameW(window, &mut buf) };
            if n <= 0 {
                return;
            }
            let class = String::from_utf16_lossy(&buf[..n as usize]);
            let chromium_helper =
                class.starts_with("Chrome_WidgetWin_") || class == "Chrome_RenderWidgetHostHWND";
            if chromium_helper
                && !unsafe { IsWindowVisible(window) }.as_bool()
                && unsafe { IsWindowEnabled(window) }.as_bool()
            {
                scan.found.push(window);
            }
        }
        unsafe extern "system" fn child_cb(child: HWND, lparam: LPARAM) -> BOOL {
            consider(&mut *(lparam.0 as *mut Scan), child);
            TRUE
        }
        unsafe extern "system" fn top_cb(window: HWND, lparam: LPARAM) -> BOOL {
            let scan = &mut *(lparam.0 as *mut Scan);
            let mut pid = 0u32;
            GetWindowThreadProcessId(window, Some(&mut pid));
            if pid == scan.pid {
                consider(scan, window);
                let _ = EnumChildWindows(Some(window), Some(child_cb), lparam);
            }
            TRUE
        }

        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(top, Some(&mut pid)) };
        let mut scan = Scan {
            pid,
            found: Vec::new(),
        };
        if pid != 0 {
            unsafe {
                let _ = EnumWindows(Some(top_cb), LPARAM(&mut scan as *mut Scan as isize));
            }
        }
        let no_activate = scan
            .found
            .iter()
            .map(|window| crate::input::NoActivateGuard::arm(*window))
            .collect();
        for window in &scan.found {
            unsafe {
                let _ = EnableWindow(*window, false);
            }
        }
        Self {
            windows: scan.found,
            _no_activate: no_activate,
        }
    }
}

impl Drop for HiddenChromiumGuard {
    fn drop(&mut self) {
        for window in &self.windows {
            unsafe {
                let _ = EnableWindow(*window, true);
            }
        }
    }
}

/// The shield held around a UIA activation call.
pub struct ShieldGuard {
    _hidden: Option<HiddenChromiumGuard>,
    _top: DisabledHwndGuard,
}

fn make_guard(host_hwnd: isize) -> Option<ShieldGuard> {
    if host_hwnd == 0 {
        return None;
    }
    // XAML/UWP/WinUI hosts self-foreground during UIA pattern handling (the
    // original case). Chromium/Electron hosts (`Chrome_WidgetWin_*`) exhibit the
    // SAME bug: their UIA `InvokePattern.Invoke` handler reaches the browser's
    // focus path and calls `SetForegroundWindow(self)`, stealing focus from the
    // user's window on a *background* click (measured 7/8 ax-bg actions stole on
    // Windows — Chromium-specific; macOS WKWebView / Linux Electron hold).
    // `WS_EX_NOACTIVATE` (the injection path's `NoActivateGuard`) does NOT stop
    // an explicit self-`SetForegroundWindow`, but the `EnableWindow` shield does:
    // a *disabled* top-level cannot be made the foreground window, while the UIA
    // Invoke still lands (it's delivered over the kernel accessibility channel,
    // not the input queue `EnableWindow` gates). Same mechanism, same 0-z-drop
    // result as UWP — so gate the shield on Chromium too.
    let shielded = crate::input::is_xaml_host_hwnd(host_hwnd as u64)
        || crate::input::is_chromium_target_window(host_hwnd as u64);
    if !shielded {
        return None;
    }
    let h = HWND(host_hwnd as *mut _);
    // Defensive: walk up to the root in case the caller handed us a child
    // HWND inside the XAML host's HWND tree. UWP elements always disable
    // cleanly via the AppFrame root.
    let root = unsafe { GetAncestor(h, GA_ROOT) };
    let target = if root.0.is_null() { h } else { root };
    let hidden = crate::input::is_chromium_target_window(host_hwnd as u64)
        .then(|| HiddenChromiumGuard::disable_for(target));
    Some(ShieldGuard {
        _hidden: hidden,
        _top: DisabledHwndGuard::disable(target),
    })
}
