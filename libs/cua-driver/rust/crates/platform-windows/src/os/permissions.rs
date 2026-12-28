// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Whose Windows token the driver uses, and at which integrity level.

use cua_driver_core::os_backend::PermissionReport;
use serde::Serialize;

/// The process that runs the driver, as it was configured.
#[derive(Clone, Default)]
pub(crate) struct Host {
    /// Bare interactive `cua-driver mcp`, `cua-driver mcp --direct`, a private
    /// worker or an in-process SDK host, not the standalone daemon.
    pub(crate) owns_permission_ux: bool,
    pub(crate) bundle_id: Option<String>,
}

#[derive(Serialize)]
struct Facts {
    elevated: bool,
    integrity_level: &'static str,
    integrity_level_rid: Option<u32>,
    uia: bool,
    post_message: bool,
    source: Source,
}

/// The process whose token this is.
#[derive(Default, Serialize)]
struct Source {
    attribution: &'static str,
    /// The environment can claim this, which is why it only ever lowers what
    /// the answer says.
    embedded: bool,
    /// Bare `cua-driver mcp`, a private worker, or an in-process SDK host.
    direct_runtime: bool,
    pid: u32,
    parent_pid: Option<u32>,
    session_id: Option<u32>,
    executable: String,
    note: &'static str,
    /// Of a host that is not the standalone daemon.
    #[serde(skip_serializing_if = "Option::is_none")]
    host_bundle_id: Option<String>,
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
    let embedded = cua_driver_core::embedded_mode();
    let direct_runtime = !embedded && host.owns_permission_ux;
    let host_bundle_id = (embedded || direct_runtime).then(|| {
        let from_environment = || std::env::var(cua_driver_core::HOST_BUNDLE_ID_ENV).ok();
        host.bundle_id.or_else(from_environment).unwrap_or_default()
    });
    let source = Source {
        embedded,
        direct_runtime,
        pid,
        parent_pid,
        session_id: crate::diagnostics::current_session_id(),
        executable,
        host_bundle_id,
        ..Source::default()
    };
    let (text, facts) = report(integrity, source);
    PermissionReport::new(text, facts)
}

fn integrity(rid: Option<u32>) -> (bool, &'static str) {
    let name = match rid {
        Some(0x0000) => "Untrusted",
        Some(0x1000) => "Low",
        Some(0x2000) => "Medium",
        Some(0x2100) => "Medium+",
        Some(0x3000) => "High",
        Some(0x4000) => "System",
        Some(_) => "Unknown",
        None => "Unavailable",
    };
    (rid.is_some_and(|rid| rid >= 0x3000), name)
}

fn report(rid: Option<u32>, mut source: Source) -> (String, Facts) {
    let (elevated, level) = integrity(rid);
    let measured = match rid {
        Some(rid) if elevated => format!("RID 0x{rid:04X}, elevated"),
        Some(rid) => format!("RID 0x{rid:04X}, non-elevated"),
        None => "token query failed".into(),
    };
    let mode;
    (source.attribution, mode, source.note) = if source.embedded {
        (
            "host",
            "embedded, ",
            "Embedded mode: this integrity level belongs to the embedding host's driver process \
             and reflects its Windows token, not a standalone `cua-driver serve` daemon.",
        )
    } else if source.direct_runtime {
        (
            "host",
            "direct runtime, ",
            "Direct runtime: this integrity level belongs to this process (for example bare \
             `cua-driver mcp`, `--direct`, or an in-process SDK host), which inherits its \
             launching process's Windows token without dropping privileges. One-shot `cua-driver \
             call` commands route to the `cua-driver serve` daemon instead, so their integrity \
             level can differ. Pass `--socket \\\\.\\pipe\\cua-driver` (or the local daemon's \
             named pipe) to share the running daemon's token, or launch the MCP host elevated.",
        )
    } else {
        (
            "driver-daemon",
            "",
            "Standalone daemon: this integrity level belongs to the `cua-driver serve` process \
             answering `cua-driver call` and `--socket` clients. Its elevation is set when the \
             daemon starts (`RunLevel=Highest` under `cua-driver autostart`, or the launching \
             shell's token when started manually). Bare `cua-driver mcp` in an interactive \
             session owns a direct runtime and inherits its launcher's token instead.",
        )
    };
    let session = source.session_id.map(|id| format!(", session {id}"));
    let mut text = format!(
        "Process integrity level: {level} ({measured})\n\
         UIA accessibility: available (no special permission needed)\n\
         PostMessage injection: available\n\
         Answering process: {} ({mode}pid {}{})",
        source.attribution,
        source.pid,
        session.unwrap_or_default(),
    );
    if source.host_bundle_id.is_some() {
        text += &format!("\nNote: {}", source.note);
    }
    let facts = Facts {
        elevated,
        integrity_level: level,
        integrity_level_rid: rid,
        uia: true,
        post_message: true,
        source,
    };
    (text, facts)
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

/// The integrity level (RID) of the process's token, such as `0x3000` for
/// High. `None` when PowerShell can't say.
///
/// Not the UAC flag `TokenIsElevated`: that is false for the built-in
/// Administrator and for a task that runs at `RunLevel=Highest`, whose level is
/// High all the same (#1640). And not the same three Win32 calls in process:
/// on a daemon at High they answered Medium, for a reason never found, while
/// this helper answered High (#1646). It costs a PowerShell start of 100-200
/// ms, which only a diagnostic that a user asks for pays.
fn read_self_integrity_level_via_powershell(pid: u32) -> Option<u32> {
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
    let said = String::from_utf8_lossy(&out.stdout);
    said.trim().parse().ok().filter(|_| out.status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integrity_levels_are_named_and_elevated_from_high() {
        for (rid, elevated, label) in [
            (Some(0x0000), false, "Untrusted"),
            (Some(0x2100), false, "Medium+"),
            (Some(0x3000), true, "High"),
            (Some(0x4000), true, "System"),
            (Some(0x2500), false, "Unknown"),
            (Some(0x3500), true, "Unknown"),
            (None, false, "Unavailable"),
        ] {
            assert_eq!(integrity(rid), (elevated, label), "{rid:?}");
        }
    }

    #[test]
    fn the_report_says_whose_token_this_is() {
        let said = |rid, source| {
            let (text, facts) = report(rid, source);
            (text, serde_json::to_value(facts).unwrap()["source"].take())
        };
        let source = || Source {
            pid: 100,
            session_id: Some(1),
            ..Source::default()
        };
        let (text, facts) = said(Some(0x3000), source());
        assert!(text.contains("High (RID 0x3000, elevated)"), "{text}");
        assert!(
            text.ends_with("driver-daemon (pid 100, session 1)"),
            "{text}"
        );
        assert!(facts.get("host_bundle_id").is_none());
        let host = Source {
            direct_runtime: true,
            host_bundle_id: Some(String::new()),
            ..source()
        };
        let (text, facts) = said(Some(0x2000), host);
        assert!(
            text.contains("host (direct runtime, pid 100, session 1)"),
            "{text}"
        );
        assert!(text.contains(r"--socket \\.\pipe\cua-driver"), "{text}");
        assert_eq!(facts["host_bundle_id"], "");
    }
}
