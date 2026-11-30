// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background input synthesis for Windows.
//!
//! Strategy:
//! - Mouse: PostMessageW(WM_LBUTTONDOWN/UP) with packed LPARAM(x,y).
//!   PostMessage is async and does NOT activate the target window.
//! - Keyboard text: PostMessageW(WM_CHAR) per character.
//! - Key press: PostMessageW(WM_KEYDOWN) + PostMessageW(WM_KEYUP).
//!
//! For clicks, coordinates are window-client-relative (ScreenToClient applied
//! if screen coords are given). We pack with MAKELPARAM(x,y).

pub mod delivery;
pub mod inject;
pub mod keyboard;
pub(crate) mod menu_shortcut;
pub mod mouse;

pub(crate) use inject::{force_foreground_assisted, force_foreground_attached, hold_foreground};
pub use inject::{
    inject_click_screen, point_in_window_bounds, point_on_virtual_desktop, window_is_iconic,
    NoActivateGuard,
};
pub use keyboard::{
    exe_path_routes_as_xaml, has_xaml_descendant_window, is_packaged_exe_path, is_xaml_host_class,
    is_xaml_host_hwnd, post_key, post_type_text, post_type_text_with_delay, send_key_synthesized,
    send_key_synthesized_after_focus, send_text_synthesized, send_text_synthesized_after_focus,
    send_text_synthesized_paced_after_focus, wait_for_focused_descendant,
};
pub use mouse::{
    has_chromium_descendant, is_chromium_target_window, post_click, post_click_screen,
    send_click_synthesized, send_click_synthesized_active_mods,
    send_click_synthesized_desktop_mods, send_click_synthesized_mods, send_wheel_synthesized,
};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
    TokenUIAccess, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

/// Windows mandatory integrity-level RIDs. Higher = more privileged. See
/// https://learn.microsoft.com/en-us/windows/win32/secauthz/mandatory-integrity-control
#[allow(dead_code)]
mod il {
    pub const UNTRUSTED: u32 = 0x0000;
    pub const LOW: u32 = 0x1000;
    pub const MEDIUM: u32 = 0x2000;
    pub const MEDIUM_PLUS: u32 = 0x2100;
    pub const HIGH: u32 = 0x3000;
    pub const SYSTEM: u32 = 0x4000;
}

fn il_name(rid: u32) -> &'static str {
    match rid {
        il::UNTRUSTED => "Untrusted",
        il::LOW => "Low",
        il::MEDIUM => "Medium",
        il::MEDIUM_PLUS => "Medium+",
        il::HIGH => "High",
        il::SYSTEM => "System",
        _ => "unknown",
    }
}

/// Read the mandatory integrity level (the last sub-authority of the
/// integrity SID) of a process handle. Returns `None` on any API failure.
unsafe fn process_integrity_rid(process: HANDLE) -> Option<u32> {
    let mut token = HANDLE::default();
    if OpenProcessToken(process, TOKEN_QUERY, &mut token).is_err() {
        return None;
    }
    let mut needed: u32 = 0;
    // First call: probe required buffer size. Returns ERROR_INSUFFICIENT_BUFFER
    // and writes `needed`; we don't check the error because we always need a
    // second call to actually populate `buf`.
    let _ = GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut needed);
    if needed == 0 {
        let _ = CloseHandle(token);
        return None;
    }
    let mut buf = vec![0u8; needed as usize];
    let ok = GetTokenInformation(
        token,
        TokenIntegrityLevel,
        Some(buf.as_mut_ptr() as _),
        needed,
        &mut needed,
    )
    .is_ok();
    let _ = CloseHandle(token);
    if !ok {
        return None;
    }
    let tml = &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
    let sid = tml.Label.Sid;
    let count_ptr = GetSidSubAuthorityCount(sid);
    if count_ptr.is_null() {
        return None;
    }
    let count = *count_ptr;
    if count == 0 {
        return None;
    }
    let rid_ptr = GetSidSubAuthority(sid, (count - 1) as u32);
    if rid_ptr.is_null() {
        return None;
    }
    Some(*rid_ptr)
}

/// Integrity levels of the Driver and of the process that owns a window,
/// recorded when that process runs above the Driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IntegrityGap {
    pub pid: u32,
    pub target_rid: u32,
    pub own_rid: u32,
}

/// Whether UIPI separates a Driver at `own_rid` from a target at `target_rid`.
/// A Driver token with UIAccess is exempt from UIPI.
fn integrity_gap(
    pid: u32,
    own_rid: u32,
    own_ui_access: bool,
    target_rid: u32,
) -> Option<IntegrityGap> {
    (!own_ui_access && target_rid > own_rid).then_some(IntegrityGap {
        pid,
        target_rid,
        own_rid,
    })
}

/// Whether the current process token carries UIAccess. `None` when the token
/// cannot be read.
unsafe fn process_has_ui_access(process: HANDLE) -> Option<bool> {
    let mut token = HANDLE::default();
    if OpenProcessToken(process, TOKEN_QUERY, &mut token).is_err() {
        return None;
    }
    let mut ui_access: u32 = 0;
    let mut needed: u32 = 0;
    let ok = GetTokenInformation(
        token,
        TokenUIAccess,
        Some(std::ptr::from_mut(&mut ui_access).cast()),
        std::mem::size_of::<u32>() as u32,
        &mut needed,
    )
    .is_ok();
    let _ = CloseHandle(token);
    ok.then_some(ui_access != 0)
}

/// The integrity gap between the Driver and the process that owns `hwnd`, when
/// that process runs at a higher integrity level than the Driver. `None` when
/// the levels allow the Driver to reach the window or cannot be read.
pub(crate) fn higher_integrity_owner(hwnd: u64) -> Option<IntegrityGap> {
    let h = HWND(hwnd as *mut _);
    let mut pid: u32 = 0;
    if unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) } == 0 || pid == 0 {
        return None;
    }
    let own = unsafe { process_integrity_rid(GetCurrentProcess()) }?;
    let own_ui_access = unsafe { process_has_ui_access(GetCurrentProcess()) }.unwrap_or(false);
    let target_handle =
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let target = unsafe { process_integrity_rid(target_handle) };
    let _ = unsafe { CloseHandle(target_handle) };
    integrity_gap(pid, own, own_ui_access, target?)
}

/// Machine-readable code for a UI Automation read refused because the target
/// runs above the Driver's integrity level.
pub const UIA_UIPI_BLOCKED: &str = "uia_uipi_blocked";

/// If the window's process runs above the Driver's integrity level, return the
/// refusal a UI Automation tree read reports instead of walking it.
///
/// UIPI denies a lower-integrity UIA client most of a higher-integrity
/// provider's tree, and walking such a tree has crashed `uiautomationcore.dll`
/// inside the Driver (0xC0000005, #3656), which takes the daemon and every
/// session down with it. The Driver therefore never starts that walk.
pub fn uia_walk_blocked_by_uipi(hwnd: u64) -> Option<String> {
    higher_integrity_owner(hwnd).map(|gap| uia_walk_refusal(hwnd, gap))
}

fn uia_walk_refusal(hwnd: u64, gap: IntegrityGap) -> String {
    format!(
        "{UIA_UIPI_BLOCKED}: window 0x{hwnd:x} (pid {}) runs at {} integrity and \
         Cua Driver runs at {} integrity, so UIPI blocks its UI Automation tree. \
         Cua Driver did not walk it. Run Cua Driver at the target's integrity \
         level (elevated) to read its elements, or act by pixel off the screenshot.",
        gap.pid,
        il_name(gap.target_rid),
        il_name(gap.own_rid),
    )
}

/// If posting messages from the current process to `hwnd` would be silently
/// blocked by UIPI (User Interface Privilege Isolation), return a diagnostic
/// string the caller should surface as an actionable error. Otherwise `None`.
///
/// UIPI blocks `PostMessage` / `SendMessage` of input-class messages
/// (`WM_KEYDOWN`, `WM_KEYUP`, `WM_CHAR`, `WM_LBUTTONDOWN`, etc.) from a
/// lower-integrity process to a higher-integrity window. Crucially, the
/// `PostMessage` call still returns `TRUE` — the message is queued but the
/// elevated target's message pump filters it out before delivery. The lower-
/// integrity sender has no way to detect this from the return value, so
/// without an explicit check upstream, `type_text` / `press_key` / `click`
/// silently no-op against elevated apps.
///
/// Returning a diagnostic string before the `PostMessage` call is the
/// minimum honest behavior: the caller learns it can't drive this target
/// and why. Long-term fix is to route through `SendInput` (system input
/// queue, UIPI-permitted) from the UIAccess'd worker — out of scope here.
pub fn post_message_blocked_by_uipi(hwnd: u64) -> Option<String> {
    let gap = higher_integrity_owner(hwnd)?;
    Some(format!(
        "UIPI: target hwnd 0x{hwnd:x} (pid {}) is at {} integrity; \
         cua-driver is at {} integrity. PostMessage to a higher-integrity \
         window is silently dropped by the target's message pump — the \
         call would return success but no input would land. Common cause: \
         a Win32 app whose application manifest requests \
         `requireAdministrator` (most Program-Files installs of Notepad++, \
         VS Code system-scope, etc. land at High integrity). Run the \
         daemon elevated to drive these, or use a non-elevated copy of \
         the target. See https://learn.microsoft.com/en-us/windows/win32/winauto/uipi",
        gap.pid,
        il_name(gap.target_rid),
        il_name(gap.own_rid),
    ))
}

#[cfg(test)]
mod integrity_tests {
    use super::*;

    #[test]
    fn only_a_higher_integrity_target_is_separated_by_uipi() {
        assert_eq!(
            integrity_gap(42, il::MEDIUM, false, il::HIGH),
            Some(IntegrityGap {
                pid: 42,
                target_rid: il::HIGH,
                own_rid: il::MEDIUM,
            })
        );
        // An elevated Driver reads an elevated target, and any Driver reads a
        // target at or below its own level.
        assert_eq!(integrity_gap(42, il::HIGH, false, il::HIGH), None);
        assert_eq!(integrity_gap(42, il::HIGH, false, il::MEDIUM), None);
        assert_eq!(integrity_gap(42, il::MEDIUM, false, il::LOW), None);
    }

    #[test]
    fn a_ui_access_driver_is_not_separated_by_uipi() {
        assert_eq!(integrity_gap(42, il::MEDIUM, true, il::HIGH), None);
    }

    #[test]
    fn the_uia_refusal_names_its_code_and_both_levels() {
        let refusal = uia_walk_refusal(
            0x1234,
            IntegrityGap {
                pid: 42,
                target_rid: il::HIGH,
                own_rid: il::MEDIUM,
            },
        );
        assert!(
            refusal.starts_with(&format!("{UIA_UIPI_BLOCKED}: window 0x1234 (pid 42)")),
            "{refusal}"
        );
        assert!(refusal.contains("runs at High integrity"), "{refusal}");
        assert!(
            refusal.contains("Cua Driver runs at Medium integrity"),
            "{refusal}"
        );
    }

    #[test]
    fn the_driver_reads_its_own_integrity_and_ui_access() {
        let own = unsafe { process_integrity_rid(GetCurrentProcess()) };
        assert!(matches!(own, Some(rid) if rid >= il::LOW), "{own:?}");
        assert!(unsafe { process_has_ui_access(GetCurrentProcess()) }.is_some());
    }
}
