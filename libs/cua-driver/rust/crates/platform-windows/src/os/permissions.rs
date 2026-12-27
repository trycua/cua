// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Whose Windows token the driver uses, and at which integrity level.

use cua_driver_core::os_backend::{PermissionReport, TokenOwner, WindowsPermissions};

/// The process that runs the driver, as it was configured.
#[derive(Clone, Default)]
pub(crate) struct Host {
    /// Bare interactive `cua-driver mcp`, `cua-driver mcp --direct`, a private
    /// worker or an in-process SDK host, not the standalone daemon.
    pub(crate) owns_permission_ux: bool,
    pub(crate) bundle_id: Option<String>,
}

pub(super) async fn read(host: Host) -> PermissionReport {
    let pid = std::process::id();
    let native = tokio::task::spawn_blocking(move || {
        let level = read_self_integrity_level_via_powershell(pid);
        (level, current_parent_pid(pid), current_executable(pid))
    });
    let (integrity, parent_pid, executable) = native.await.unwrap_or_default();
    // Embedded mode only ever downgrades attribution, so a caller-controlled
    // env var can never claim standalone `driver-daemon` identity.
    let owner = if cua_driver_core::embedded_mode() {
        TokenOwner::Embedded
    } else if host.owns_permission_ux {
        TokenOwner::DirectRuntime
    } else {
        TokenOwner::Daemon
    };
    let from_environment = || std::env::var(cua_driver_core::HOST_BUNDLE_ID_ENV).ok();
    PermissionReport::Windows(Box::new(WindowsPermissions {
        integrity,
        owner,
        host_bundle_id: host.bundle_id.or_else(from_environment),
        pid,
        parent_pid,
        session_id: crate::diagnostics::current_session_id(),
        executable,
    }))
}

fn current_parent_pid(pid: u32) -> Option<u32> {
    crate::win32::list_processes()
        .into_iter()
        .find(|proc_info| proc_info.pid == pid)
        .map(|proc_info| proc_info.parent_pid)
        .filter(|&parent_pid| parent_pid != 0)
}

fn current_executable(pid: u32) -> String {
    crate::win32::apps::process_executable_path(pid)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|path| path.to_str().map(str::to_owned))
        })
        .unwrap_or_default()
}

// `elevated` reports the answering process's actual token integrity
// level, NOT the legacy `TokenIsElevated` UAC-elevation flag. The two
// diverge in two important cases that matter to cua-driver:
//
//   1. RID-500 built-in Administrator — runs at High IL all the time
//      because RID 500 has no UAC split token (FilterAdministratorToken=0
//      default). `TokenIsElevated` returns false (never UAC-prompted)
//      but the IL is High and admin-level access works fine.
//
//   2. Task-Scheduler-spawned processes registered at RunLevel=Highest
//      and triggered by AtLogon — Task Scheduler hands out the user's
//      full admin token without going through the UAC prompt path, so
//      `TokenIsElevated` returns false while IL is High. This is the
//      common case for cua-driver's autostart task on non-RID-500
//      admin users — the daemon IS at High IL (cross-AppContainer UIA
//      works, Calculator-class UWP apps drive cleanly) but the legacy
//      flag reports it as a "standard user", which confused everyone
//      tracking #1602 / #1601. See issue #1640.
//
// #1646 / dogfood-iteration-3: PR #1647's in-process windows-rs
// implementation of TokenIntegrityLevel STILL misreported the IL.
// Verified externally on the cuademo dogfood VM: a daemon at
// demonstrably High IL (RID 0x3000 by direct PowerShell-C# Win32
// read against the daemon's pid) was reported by the daemon's own
// check_permissions as Medium IL (RID 0x2000). Both code paths used
// identical Win32 APIs (OpenProcess + OpenProcessToken +
// GetTokenInformation(TokenIntegrityLevel=25)), yet they disagreed.
// Root cause unclear — possibly a subtle interaction between the
// windows-rs crate's bindings and the named-pipe server's thread
// security context, possibly a Vec-buffer alignment issue that
// doesn't reproduce in standalone testing. RevertToSelf +
// OpenProcess(GetCurrentProcessId()) didn't help.
//
// Pragmatic workaround: shell out to PowerShell and run the same
// C# Win32 helper that's verified to return the correct IL. Cost
// is one PowerShell spawn (~100-200ms) per check_permissions call,
// which is acceptable — check_permissions is a low-frequency,
// user-initiated diagnostic, not a hot path.

/// Read the given process's token integrity level (RID) by shelling out
/// to PowerShell and running a P/Invoke-based C# helper.
///
/// Returns `Some(rid)` on success (e.g. `0x3000` for High), `None` if
/// PowerShell exits non-zero or stdout isn't a u32. Spawns one short-lived
/// `powershell.exe` process per call; only used from `check_permissions`,
/// which is a low-frequency, user-initiated diagnostic.
fn read_self_integrity_level_via_powershell(pid: u32) -> Option<u32> {
    // Inline the same C# helper we verified externally on the dogfood VM.
    // Heredoc-wrap (`@" ... "@`) avoids shell-escape acrobatics around the
    // C# braces / double-quotes. The `Write-Output` at the end is parsed
    // as a plain integer.
    let script = format!(
        r#"
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class IL {{
    [DllImport("kernel32.dll")] public static extern IntPtr OpenProcess(int a, bool i, int p);
    [DllImport("kernel32.dll")] public static extern bool CloseHandle(IntPtr h);
    [DllImport("advapi32.dll")] public static extern bool OpenProcessToken(IntPtr p, int a, out IntPtr t);
    [DllImport("advapi32.dll")] public static extern bool GetTokenInformation(IntPtr t, int c, IntPtr i, int l, out int n);
    [DllImport("advapi32.dll")] public static extern IntPtr GetSidSubAuthority(IntPtr s, int i);
    [DllImport("advapi32.dll")] public static extern IntPtr GetSidSubAuthorityCount(IntPtr s);
    public static uint? Rid(int pid) {{
        var h = OpenProcess(0x1000, false, pid); if (h == IntPtr.Zero) return null;
        try {{ IntPtr t; if (!OpenProcessToken(h, 0x8, out t)) return null;
            try {{ int n; GetTokenInformation(t, 25, IntPtr.Zero, 0, out n); if (n == 0) return null;
                var b = Marshal.AllocHGlobal(n); try {{ if (!GetTokenInformation(t, 25, b, n, out n)) return null;
                    var s = Marshal.ReadIntPtr(b); var c = Marshal.ReadByte(GetSidSubAuthorityCount(s));
                    return (uint)Marshal.ReadInt32(GetSidSubAuthority(s, c - 1)); }}
                finally {{ Marshal.FreeHGlobal(b); }} }}
            finally {{ CloseHandle(t); }} }}
        finally {{ CloseHandle(h); }}
    }}
}}
"@
$rid = [IL]::Rid({pid})
if ($null -ne $rid) {{ Write-Output ([int]$rid) }}
"#,
        pid = pid
    );
    use std::os::windows::process::CommandExt as _;
    use windows::Win32::System::Threading::CREATE_NO_WINDOW;
    let out = std::process::Command::new("powershell.exe")
        .creation_flags(CREATE_NO_WINDOW.0)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout.trim().parse::<u32>().ok()
}
