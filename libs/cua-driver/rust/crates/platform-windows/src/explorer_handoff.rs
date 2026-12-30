// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure path and ownership verification for delegating Windows File Explorer
//! (`CabinetWClass`) window handoffs.
//!
//! Kept outside the Windows-only `win32` module so its unit tests run on every
//! host without a Win32 runtime.

use crate::drive_path::{drive_components, same_components};

/// Top-level Win32 window class used by File Explorer windows.
pub(crate) const EXPLORER_WINDOW_CLASS: &str = "CabinetWClass";

/// AutomationId of the box around the address bar's text field. The search
/// box has another. Unlike the field's name, it is not translated.
pub(crate) const EXPLORER_ADDRESS_BAR: &str = "PART_AutoSuggestBox";

const EXPLORER_EXE: &str = "explorer.exe";

/// Return whether `image_path` refers directly to `<windows_dir>\explorer.exe`
/// using canonical, case-insensitive local-drive component matching.
///
/// Rejects relative paths, UNC/device/volume-GUID paths, `.` and `..` segments,
/// trailing separators on the executable path, alternate data streams, and any
/// binary outside `windows_dir` (including subdirectories such as `System32` or
/// `SysWOW64`). Fails closed if `windows_dir` is not a valid local drive path.
pub(crate) fn is_explorer_executable_path(image_path: &str, windows_dir: &str) -> bool {
    if image_path.ends_with(['\\', '/']) {
        return false;
    }
    let (Some(root), Some(candidate)) =
        (drive_components(windows_dir), drive_components(image_path))
    else {
        return false;
    };
    candidate.len() == root.len() + 1
        && same_components(&candidate[..root.len()], &root)
        && candidate[root.len()].eq_ignore_ascii_case(EXPLORER_EXE)
}

/// Verify that a `CabinetWClass` window's owning PID is non-zero, matches
/// `expected_pid` when given, runs `<windows_dir>\explorer.exe`, and still
/// passes `recheck(pid)` afterwards so an HWND recycled mid-probe cannot slip
/// through.
pub(crate) fn is_verified_explorer_owner_with(
    owner_pid: Option<u32>,
    expected_pid: Option<u32>,
    windows_dir: &str,
    image_path: impl FnOnce(u32) -> Option<String>,
    recheck: impl FnOnce(u32) -> bool,
) -> bool {
    let Some(pid) = owner_pid.filter(|&pid| pid != 0) else {
        return false;
    };
    if expected_pid.is_some_and(|expected| expected != pid) {
        return false;
    }
    let Some(path) = image_path(pid) else {
        return false;
    };
    is_explorer_executable_path(&path, windows_dir) && recheck(pid)
}

#[cfg(test)]
mod tests {
    use super::{is_explorer_executable_path, is_verified_explorer_owner_with};
    use std::cell::Cell;

    #[test]
    fn accepts_legitimate_windows_explorer_paths() {
        for (image, windows_dir) in [
            (r"C:\Windows\explorer.exe", r"C:\Windows"),
            (r"c:\WINDOWS\Explorer.EXE", r"C:\Windows"),
            (r"C:\Windows\explorer.exe", r"C:\Windows\"),
            (r"\\?\C:\Windows\explorer.exe", r"C:\Windows"),
            (r"C:\Windows\explorer.exe", r"\\?\C:\Windows"),
            (r"\??\C:\Windows\explorer.exe", r"C:\Windows"),
            ("C:/Windows/explorer.exe", r"C:\Windows"),
            (r"D:\WINNT\explorer.exe", r"d:\winnt"),
            (r"C:\explorer.exe", r"C:\"),
        ] {
            assert!(
                is_explorer_executable_path(image, windows_dir),
                "{image} should match {windows_dir}"
            );
        }
    }

    #[test]
    fn rejects_spoofed_or_non_canonical_explorer_paths() {
        for (image, windows_dir) in [
            (r"C:\Users\alice\explorer.exe", r"C:\Windows"),
            (r"C:\Temp\explorer.exe", r"C:\Windows"),
            (r"C:\Windows\System32\explorer.exe", r"C:\Windows"),
            (r"C:\Windows\SysWOW64\explorer.exe", r"C:\Windows"),
            (r"C:\Windows\notepad.exe", r"C:\Windows"),
            (r"C:\Windows\explorer.exe.bak", r"C:\Windows"),
            (r"C:\WindowsFake\explorer.exe", r"C:\Windows"),
            (r"D:\Windows\explorer.exe", r"C:\Windows"),
            (r"C:\Windows\..\Temp\explorer.exe", r"C:\Windows"),
            (r"C:\Windows\.\explorer.exe", r"C:\Windows"),
            (r"C:\Windows\\explorer.exe", r"C:\Windows"),
            (r"C:\Windows\explorer.exe\", r"C:\Windows"),
            ("C:\\Windows\\explorer.exe/", r"C:\Windows"),
            (r"C:\Windows\explorer.exe ", r"C:\Windows"),
            (r"C:\Windows\explorer.exe:stream", r"C:\Windows"),
            (r"\\server\share\Windows\explorer.exe", r"C:\Windows"),
            (r"\\?\UNC\server\share\explorer.exe", r"C:\Windows"),
            (
                r"\\?\Volume{12345678-1234-1234-1234-1234567890ab}\Windows\explorer.exe",
                r"C:\Windows",
            ),
            (
                r"\\?\GLOBALROOT\Device\HarddiskVolume1\Windows\explorer.exe",
                r"C:\Windows",
            ),
            (r"\\?\C:/Windows/explorer.exe", r"C:\Windows"),
            ("explorer.exe", r"C:\Windows"),
            ("", r"C:\Windows"),
            (r"C:\Windows\explorer.exe", ""),
            (r"C:\Windows\explorer.exe", r"\\server\Windows"),
            (r"C:\Windows\explorer.exe", r"C:\Windows\..\Windows"),
            (r"C:\Windows\explorer.exe", "Windows"),
        ] {
            assert!(
                !is_explorer_executable_path(image, windows_dir),
                "{image} should be rejected against {windows_dir}"
            );
        }
    }

    #[test]
    fn owner_verification_checks_pid_image_and_recheck() {
        let probed = Cell::new(0);
        let rechecked = Cell::new(0);
        assert!(is_verified_explorer_owner_with(
            Some(4242),
            Some(4242),
            r"C:\Windows",
            |pid| {
                assert_eq!(pid, 4242);
                probed.set(probed.get() + 1);
                Some(r"C:\Windows\explorer.exe".into())
            },
            |pid| {
                assert_eq!(pid, 4242);
                rechecked.set(rechecked.get() + 1);
                true
            },
        ));
        assert_eq!((probed.get(), rechecked.get()), (1, 1));

        // Spoofed process image fails closed without calling recheck.
        rechecked.set(0);
        assert!(!is_verified_explorer_owner_with(
            Some(9999),
            Some(9999),
            r"C:\Windows",
            |_| Some(r"C:\Temp\explorer.exe".into()),
            |_| {
                rechecked.set(rechecked.get() + 1);
                true
            },
        ));
        assert_eq!(rechecked.get(), 0);

        // Missing or unreadable image fails closed without calling recheck.
        assert!(!is_verified_explorer_owner_with(
            Some(9999),
            None,
            r"C:\Windows",
            |_| None,
            |_| {
                rechecked.set(rechecked.get() + 1);
                true
            },
        ));
        assert_eq!(rechecked.get(), 0);

        // Missing PID, PID 0, and PID mismatch fail before opening the process.
        probed.set(0);
        for (owner, expected) in [(None, None), (Some(0), None), (Some(100), Some(200))] {
            assert!(!is_verified_explorer_owner_with(
                owner,
                expected,
                r"C:\Windows",
                |_| {
                    probed.set(probed.get() + 1);
                    Some(r"C:\Windows\explorer.exe".into())
                },
                |_| true,
            ));
        }
        assert_eq!(probed.get(), 0);

        // Failed post-check (recycled HWND) rejects even a matching image path.
        assert!(!is_verified_explorer_owner_with(
            Some(4242),
            Some(4242),
            r"C:\Windows",
            |_| Some(r"C:\Windows\explorer.exe".into()),
            |_| false,
        ));
    }
}
