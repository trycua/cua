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

pub(crate) mod delivery;
pub(crate) mod inject;
pub(crate) mod keyboard;
pub(crate) mod menu_shortcut;
pub mod mouse;

pub(crate) use inject::{
    point_in_window_bounds, point_on_virtual_desktop, window_is_iconic, NoActivateGuard,
};
pub(crate) use keyboard::{has_xaml_descendant_window, is_xaml_host_hwnd};
pub(crate) use mouse::{has_chromium_descendant, is_chromium_target_window};

use cua_driver_core::os_backend::{IntegrityBar, Refusal, RefusalCode};
use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, HANDLE, HWND};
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
pub(crate) mod il {
    pub const UNTRUSTED: u32 = 0x0000;
    pub const LOW: u32 = 0x1000;
    pub const MEDIUM: u32 = 0x2000;
    pub const MEDIUM_PLUS: u32 = 0x2100;
    pub const HIGH: u32 = 0x3000;
    pub const SYSTEM: u32 = 0x4000;
    /// `SECURITY_MANDATORY_PROTECTED_PROCESS_RID`.
    pub const PROTECTED: u32 = 0x5000;
}

fn il_name(rid: u32) -> &'static str {
    match rid {
        il::UNTRUSTED..il::LOW => "Untrusted",
        il::LOW..il::MEDIUM => "Low",
        il::MEDIUM..il::MEDIUM_PLUS => "Medium",
        il::MEDIUM_PLUS..il::HIGH => "Medium+",
        il::HIGH..il::SYSTEM => "High",
        il::SYSTEM..il::PROTECTED => "System",
        il::PROTECTED.. => "Protected",
    }
}

/// Read the mandatory integrity level (the last sub-authority of the
/// integrity SID) from an open `TOKEN_QUERY` handle. Returns `None` on any API
/// failure or truncated response.
unsafe fn token_integrity_rid(token: HANDLE) -> Option<u32> {
    const LABEL_SIZE: usize = std::mem::size_of::<TOKEN_MANDATORY_LABEL>();
    const _: () =
        assert!(std::mem::align_of::<u64>() >= std::mem::align_of::<TOKEN_MANDATORY_LABEL>());

    let mut needed: u32 = 0;
    // First call: probe required buffer size. Returns ERROR_INSUFFICIENT_BUFFER
    // and writes `needed`; we don't check the error because we always need a
    // second call to actually populate `buf`.
    let _ = GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut needed);
    if (needed as usize) < LABEL_SIZE {
        return None;
    }
    let mut buf = vec![0u64; (needed as usize).div_ceil(std::mem::size_of::<u64>())];
    let mut returned: u32 = 0;
    let ok = GetTokenInformation(
        token,
        TokenIntegrityLevel,
        Some(buf.as_mut_ptr().cast()),
        needed,
        &mut returned,
    )
    .is_ok();
    if !ok || (returned as usize) < LABEL_SIZE {
        return None;
    }
    let tml = &*buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>();
    let sid = tml.Label.Sid;
    if sid.is_invalid() {
        return None;
    }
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

/// Whether an open `TOKEN_QUERY` handle carries UIAccess. `None` when the
/// token information cannot be read.
unsafe fn token_has_ui_access(token: HANDLE) -> Option<bool> {
    let mut ui_access: u32 = 0;
    let mut returned: u32 = 0;
    let ok = GetTokenInformation(
        token,
        TokenUIAccess,
        Some(std::ptr::from_mut(&mut ui_access).cast()),
        std::mem::size_of::<u32>() as u32,
        &mut returned,
    )
    .is_ok();
    (ok && (returned as usize) >= std::mem::size_of::<u32>()).then_some(ui_access != 0)
}

/// Read the current process's integrity RID and UIAccess flag in a single
/// `OpenProcessToken` call. Returns `None` when the token or integrity level
/// cannot be read.
unsafe fn current_process_integrity() -> Option<(u32, bool)> {
    let mut token = HANDLE::default();
    if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
        return None;
    }
    let ui_access = token_has_ui_access(token).unwrap_or(false);
    let rid = token_integrity_rid(token);
    let _ = CloseHandle(token);
    rid.map(|rid| (rid, ui_access))
}

/// Outcome of querying a target window owner's mandatory integrity level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetIntegrity {
    Level(u32),
    /// `OpenProcess` or `OpenProcessToken` returned `ERROR_ACCESS_DENIED`
    /// (typically a cross-user elevated, `System`, or Protected Process / PPL).
    AccessDenied,
    /// Any other lookup failure (for example `ERROR_INVALID_PARAMETER` after
    /// the owning process exited).
    Unavailable,
}

fn is_access_denied(err: &windows::core::Error) -> bool {
    err.code() == ERROR_ACCESS_DENIED.to_hresult()
}

unsafe fn target_process_integrity(pid: u32) -> TargetIntegrity {
    let target_handle = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
        Ok(handle) => handle,
        Err(err) if is_access_denied(&err) => return TargetIntegrity::AccessDenied,
        Err(_) => return TargetIntegrity::Unavailable,
    };
    let mut token = HANDLE::default();
    let opened = OpenProcessToken(target_handle, TOKEN_QUERY, &mut token);
    let _ = CloseHandle(target_handle);
    match opened {
        Ok(()) => {}
        Err(err) if is_access_denied(&err) => return TargetIntegrity::AccessDenied,
        Err(_) => return TargetIntegrity::Unavailable,
    }
    let rid = token_integrity_rid(token);
    let _ = CloseHandle(token);
    rid.map_or(TargetIntegrity::Unavailable, TargetIntegrity::Level)
}

/// Why the Driver does not walk a window's UI Automation tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IntegrityGap {
    /// The target's integrity RID was read and is strictly above the Driver's.
    Higher {
        pid: u32,
        target_rid: u32,
        own_rid: u32,
    },
    /// Windows returned `ERROR_ACCESS_DENIED` when querying the target's
    /// process or token while the Driver lacks UIAccess and runs below `System`
    /// integrity. The level is unknown: the target may be a cross-user elevated
    /// process, or one at the Driver's own level with a restrictive DACL. Only
    /// the UIA walk is refused, because it can crash the Driver; input is not.
    AccessDenied { pid: u32, own_rid: u32 },
}

/// The gap between a Driver at `own_rid` and a target with `target`. A Driver
/// token with UIAccess is exempt from UIPI. `AccessDenied` is a gap below
/// `System` integrity; `Unavailable` (such as an exited PID) is not.
fn integrity_gap(
    pid: u32,
    own_rid: u32,
    own_ui_access: bool,
    target: TargetIntegrity,
) -> Option<IntegrityGap> {
    if own_ui_access {
        return None;
    }
    match target {
        TargetIntegrity::Level(target_rid) if target_rid > own_rid => Some(IntegrityGap::Higher {
            pid,
            target_rid,
            own_rid,
        }),
        TargetIntegrity::AccessDenied if own_rid < il::SYSTEM => {
            Some(IntegrityGap::AccessDenied { pid, own_rid })
        }
        TargetIntegrity::Level(_)
        | TargetIntegrity::AccessDenied
        | TargetIntegrity::Unavailable => None,
    }
}

/// The integrity gap between the Driver and the process that owns `hwnd`, when
/// that process runs above the Driver or denies process/token access while the
/// Driver runs below `System` integrity without UIAccess. `None` when UIAccess
/// is held, the levels allow the Driver to reach the window, or the lookup
/// fails with a non-access-denied error (such as an exited PID).
pub(crate) fn higher_integrity_owner(hwnd: u64) -> Option<IntegrityGap> {
    let h = HWND(hwnd as *mut _);
    let mut pid: u32 = 0;
    if unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) } == 0 || pid == 0 {
        return None;
    }
    let (own_rid, own_ui_access) = unsafe { current_process_integrity() }?;
    if own_ui_access {
        return None;
    }
    let target = unsafe { target_process_integrity(pid) };
    integrity_gap(pid, own_rid, own_ui_access, target)
}

/// Why the window's UI Automation tree must not be walked, if its process runs
/// above the Driver or denies access to its token.
///
/// UIPI denies a lower-integrity UIA client most of a higher-integrity
/// provider's tree, and walking such a tree has crashed `uiautomationcore.dll`
/// inside the Driver (0xC0000005, #3656), which takes the daemon and every
/// session down with it. The Driver therefore never starts that walk.
pub(crate) fn uia_barrier(hwnd: u64) -> Option<IntegrityBar> {
    higher_integrity_owner(hwnd).map(|gap| integrity_bar(hwnd, gap))
}

fn integrity_bar(hwnd: u64, gap: IntegrityGap) -> IntegrityBar {
    match gap {
        IntegrityGap::Higher {
            pid,
            target_rid,
            own_rid,
        } => IntegrityBar {
            higher: true,
            why: format!(
                "uia_uipi_blocked: window 0x{hwnd:x} (pid {pid}) runs at {} integrity and Cua \
                 Driver at {}, so Windows blocks its UI Automation tree and all input. Read it \
                 by screenshot, or run Cua Driver elevated.",
                il_name(target_rid),
                il_name(own_rid),
            ),
        },
        IntegrityGap::AccessDenied { pid, own_rid } => IntegrityBar {
            higher: false,
            why: format!(
                "uia_integrity_unknown: window 0x{hwnd:x} (pid {pid}) denied access to its \
                 integrity level, and Cua Driver runs at {}. Act by pixel and check the effect \
                 in a new screenshot, or run Cua Driver elevated.",
                il_name(own_rid),
            ),
        },
    }
}

/// UIPI drops input-class messages from a lower-integrity process to a
/// higher-integrity window, while `PostMessage` still returns `TRUE`. So ask
/// before posting. A target whose integrity can't be read is not refused,
/// because input to it may land.
pub(crate) fn refuse_uipi(hwnd: u64) -> Result<(), Refusal> {
    let Some(gap @ IntegrityGap::Higher { pid, .. }) = higher_integrity_owner(hwnd) else {
        return Ok(());
    };
    let why = integrity_bar(hwnd, gap).why;
    Err(Refusal::new(RefusalCode::BackgroundUipiBlocked, why).target(pid, hwnd))
}

#[cfg(test)]
pub(crate) mod integrity_tests {
    use super::*;
    use windows::Win32::Foundation::ERROR_INVALID_PARAMETER;

    #[test]
    fn only_a_higher_integrity_target_is_separated_by_uipi() {
        assert_eq!(
            integrity_gap(42, il::MEDIUM, false, TargetIntegrity::Level(il::HIGH)),
            Some(IntegrityGap::Higher {
                pid: 42,
                target_rid: il::HIGH,
                own_rid: il::MEDIUM,
            })
        );
        // An elevated Driver reads an elevated target, and any Driver reads a
        // target at or below its own level.
        assert_eq!(
            integrity_gap(42, il::HIGH, false, TargetIntegrity::Level(il::HIGH)),
            None
        );
        assert_eq!(
            integrity_gap(42, il::HIGH, false, TargetIntegrity::Level(il::MEDIUM)),
            None
        );
        assert_eq!(
            integrity_gap(42, il::MEDIUM, false, TargetIntegrity::Level(il::LOW)),
            None
        );
        // Even System is separated from Protected Process (0x5000).
        assert_eq!(
            integrity_gap(42, il::SYSTEM, false, TargetIntegrity::Level(il::PROTECTED)),
            Some(IntegrityGap::Higher {
                pid: 42,
                target_rid: il::PROTECTED,
                own_rid: il::SYSTEM,
            })
        );
    }

    #[test]
    fn a_ui_access_driver_is_not_separated_by_uipi() {
        assert_eq!(
            integrity_gap(42, il::MEDIUM, true, TargetIntegrity::Level(il::HIGH)),
            None
        );
        assert_eq!(
            integrity_gap(42, il::MEDIUM, true, TargetIntegrity::AccessDenied),
            None
        );
    }

    #[test]
    fn access_denied_is_a_gap_below_system_without_ui_access() {
        assert_eq!(
            integrity_gap(42, il::MEDIUM, false, TargetIntegrity::AccessDenied),
            Some(IntegrityGap::AccessDenied {
                pid: 42,
                own_rid: il::MEDIUM,
            })
        );
        assert_eq!(
            integrity_gap(42, il::HIGH, false, TargetIntegrity::AccessDenied),
            Some(IntegrityGap::AccessDenied {
                pid: 42,
                own_rid: il::HIGH,
            })
        );
        assert_eq!(
            integrity_gap(42, il::SYSTEM, false, TargetIntegrity::AccessDenied),
            None
        );
        assert_eq!(
            integrity_gap(42, il::PROTECTED, false, TargetIntegrity::AccessDenied),
            None
        );
    }

    #[test]
    fn unavailable_target_such_as_exited_pid_stays_fail_open() {
        assert_eq!(
            integrity_gap(42, il::MEDIUM, false, TargetIntegrity::Unavailable),
            None
        );
        assert!(is_access_denied(&windows::core::Error::from_hresult(
            ERROR_ACCESS_DENIED.to_hresult()
        )));
        assert!(!is_access_denied(&windows::core::Error::from_hresult(
            ERROR_INVALID_PARAMETER.to_hresult()
        )));
    }

    #[test]
    fn a_barred_tree_names_its_code_and_only_the_unknown_level_offers_a_pixel() {
        let bar = |gap| integrity_bar(0x1234, gap);
        let higher = bar(IntegrityGap::Higher {
            pid: 42,
            target_rid: il::HIGH,
            own_rid: il::MEDIUM,
        });
        assert!(higher.higher);
        assert!(higher
            .why
            .starts_with("uia_uipi_blocked: window 0x1234 (pid 42) runs at High"));
        assert!(!higher.why.contains("pixel"), "{}", higher.why);
        let unknown = bar(IntegrityGap::AccessDenied {
            pid: 99,
            own_rid: il::MEDIUM,
        });
        assert!(!unknown.higher);
        assert!(unknown
            .why
            .starts_with("uia_integrity_unknown: window 0x1234 (pid 99)"));
        assert!(unknown.why.contains("Act by pixel"), "{}", unknown.why);
    }

    #[test]
    fn il_name_covers_protected_and_intermediate_rids() {
        for (rid, expected) in [
            (il::UNTRUSTED, "Untrusted"),
            (0x0500, "Untrusted"),
            (il::LOW, "Low"),
            (0x1100, "Low"),
            (il::MEDIUM, "Medium"),
            (0x2010, "Medium"),
            (il::MEDIUM_PLUS, "Medium+"),
            (0x2500, "Medium+"),
            (il::HIGH, "High"),
            (0x3500, "High"),
            (il::SYSTEM, "System"),
            (0x4500, "System"),
            (il::PROTECTED, "Protected"),
            (0x5500, "Protected"),
        ] {
            assert_eq!(il_name(rid), expected, "rid 0x{rid:x}");
        }
    }

    #[test]
    fn the_driver_reads_its_own_integrity_and_ui_access() {
        let own = unsafe { current_process_integrity() };
        assert!(matches!(own, Some((rid, _)) if rid >= il::LOW), "{own:?}");
    }
}
