// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use std::fmt::Write as _;

#[cfg(target_os = "windows")]
use async_trait::async_trait;
#[cfg(target_os = "windows")]
use cua_driver_core::tool::Tool;
use cua_driver_core::{protocol::ToolResult, tool::ToolDef};
use serde_json::{json, Value};

// ── check_permissions ─────────────────────────────────────────────────────────

const HIGH_IL_RID: u32 = 0x3000;

const EMBEDDED_NOTE: &str = "Embedded mode: this integrity level belongs to the embedding \
    host's driver process and reflects its Windows token, not a standalone `cua-driver serve` \
    daemon.";

const DIRECT_RUNTIME_NOTE: &str = "Direct runtime: this integrity level belongs to this process \
    (for example bare `cua-driver mcp`, `--direct`, or an in-process SDK host), which inherits \
    its launching process's Windows token without dropping privileges. One-shot `cua-driver call` \
    commands route to the `cua-driver serve` daemon instead, so their integrity level can differ. \
    Pass `--socket \\\\.\\pipe\\cua-driver` (or the local daemon's named pipe) to share the \
    running daemon's token, or launch the MCP host elevated.";

const DAEMON_NOTE: &str = "Standalone daemon: this integrity level belongs to the \
    `cua-driver serve` process answering `cua-driver call` and `--socket` clients. Its elevation \
    is set when the daemon starts (`RunLevel=Highest` under `cua-driver autostart`, or the \
    launching shell's token when started manually). Bare `cua-driver mcp` in an interactive \
    session owns a direct runtime and inherits its launcher's token instead.";

pub struct CheckPermissionsTool {
    host_owns_permission_ux: bool,
    host_bundle_id: Option<String>,
}

impl CheckPermissionsTool {
    pub fn new(host_owns_permission_ux: bool, host_bundle_id: Option<String>) -> Self {
        Self {
            host_owns_permission_ux,
            host_bundle_id,
        }
    }
}

static PERMS_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

pub(crate) fn def() -> &'static ToolDef {
    PERMS_DEF.get_or_init(|| ToolDef {
        name: "check_permissions".into(),
        description: "Report the answering process's Windows integrity level, UIA/PostMessage \
            availability, and `source` attribution (standalone `driver-daemon` vs direct or \
            embedded `host`, with `pid`, `parent_pid`, `session_id`, and `executable`). Bare \
            `cua-driver mcp` in an interactive session owns a direct runtime that inherits its \
            launcher's token, while `cua-driver call` and `cua-driver mcp --socket` execute in \
            the `cua-driver serve` daemon."
            .into(),
        input_schema: json!({"type":"object","properties":{"prompt":{"type":"boolean","description":"Accepted and ignored: Windows has no permission prompts, so the call only reports state."}},"additionalProperties":false}),
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProcessIdentity {
    pid: u32,
    parent_pid: Option<u32>,
    session_id: Option<u32>,
    executable: String,
}

fn integrity_level_info(il_rid: Option<u32>) -> (bool, &'static str) {
    let is_elevated = il_rid.is_some_and(|r| r >= HIGH_IL_RID);
    let il_name = match il_rid {
        Some(0x0000) => "Untrusted",
        Some(0x1000) => "Low",
        Some(0x2000) => "Medium",
        Some(0x2100) => "Medium+",
        Some(0x3000) => "High",
        Some(0x4000) => "System",
        Some(_) => "Unknown",
        None => "Unavailable",
    };
    (is_elevated, il_name)
}

/// Which Windows process and runtime topology the integrity level in this
/// response belongs to.
///
/// Mirrors the macOS `source` attribution shape:
///   - `host` (`direct_runtime: true`, `embedded: false`) for bare interactive
///     `cua-driver mcp`, `cua-driver mcp --direct`, private workers, and
///     in-process SDK hosts.
///   - `host` (`embedded: true`, `direct_runtime: false`) when
///     `CUA_DRIVER_EMBEDDED=1` / `--embedded` is active. Embedded mode only ever
///     downgrades attribution, so a caller-controlled env var can never claim
///     standalone `driver-daemon` identity.
///   - `driver-daemon` (`embedded: false`, `direct_runtime: false`) for the
///     standalone `cua-driver serve` daemon serving `cua-driver call` and
///     `--socket` clients.
fn permission_source_for(
    host_owns_permission_ux: bool,
    embedded: bool,
    host_bundle_id: Option<&str>,
    process: &ProcessIdentity,
) -> Value {
    if host_owns_permission_ux || embedded {
        let direct_runtime = host_owns_permission_ux && !embedded;
        let note = if direct_runtime {
            DIRECT_RUNTIME_NOTE
        } else {
            EMBEDDED_NOTE
        };
        return json!({
            "attribution": "host",
            "host_bundle_id": host_bundle_id.unwrap_or_default(),
            "embedded": embedded,
            "direct_runtime": direct_runtime,
            "pid": process.pid,
            "parent_pid": process.parent_pid,
            "session_id": process.session_id,
            "executable": process.executable,
            "note": note,
        });
    }
    json!({
        "attribution": "driver-daemon",
        "embedded": false,
        "direct_runtime": false,
        "pid": process.pid,
        "parent_pid": process.parent_pid,
        "session_id": process.session_id,
        "executable": process.executable,
        "note": DAEMON_NOTE,
    })
}

fn build_tool_result(il_rid: Option<u32>, source: Value) -> ToolResult {
    let (is_elevated, il_name) = integrity_level_info(il_rid);
    // Distinguish the unavailable case from a real measurement — don't
    // render a fake RID 0x0000 or a fake elevation status when the lookup
    // failed. See CodeRabbit review on PR #1641.
    let mut status_text = match il_rid {
        Some(rid) => format!(
            "Process integrity level: {il_name} (RID 0x{rid:04X}, {})\n\
             UIA accessibility: available (no special permission needed)\n\
             PostMessage injection: available",
            if is_elevated {
                "elevated"
            } else {
                "non-elevated"
            }
        ),
        None => format!(
            "Process integrity level: {il_name} (token query failed)\n\
             UIA accessibility: available (no special permission needed)\n\
             PostMessage injection: available"
        ),
    };
    let attribution = source
        .get("attribution")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let pid = source.get("pid").and_then(Value::as_u64).unwrap_or(0);
    let embedded = source
        .get("embedded")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let direct_runtime = source
        .get("direct_runtime")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mode_prefix = if embedded {
        "embedded, "
    } else if direct_runtime {
        "direct runtime, "
    } else {
        ""
    };
    let _ = write!(
        status_text,
        "\nAnswering process: {attribution} ({mode_prefix}pid {pid}"
    );
    if let Some(session_id) = source.get("session_id").and_then(Value::as_u64) {
        let _ = write!(status_text, ", session {session_id}");
    }
    status_text.push(')');
    if attribution == "host" {
        if let Some(note) = source.get("note").and_then(Value::as_str) {
            let _ = write!(status_text, "\nNote: {note}");
        }
    }
    ToolResult::text(status_text).with_structured(json!({
        "elevated": is_elevated,
        "integrity_level": il_name,
        "integrity_level_rid": il_rid,
        "uia": true,
        "post_message": true,
        "source": source,
    }))
}

#[cfg(target_os = "windows")]
fn permission_source(
    host_owns_permission_ux: bool,
    configured_host_bundle_id: Option<&str>,
    process: &ProcessIdentity,
) -> Value {
    let embedded = cua_driver_core::embedded_mode();
    let host_bundle_id = configured_host_bundle_id
        .map(str::to_owned)
        .or_else(|| std::env::var(cua_driver_core::HOST_BUNDLE_ID_ENV).ok());
    permission_source_for(
        host_owns_permission_ux,
        embedded,
        host_bundle_id.as_deref(),
        process,
    )
}

#[cfg(target_os = "windows")]
fn current_parent_pid(pid: u32) -> Option<u32> {
    crate::win32::list_processes()
        .into_iter()
        .find(|proc_info| proc_info.pid == pid)
        .map(|proc_info| proc_info.parent_pid)
        .filter(|&parent_pid| parent_pid != 0)
}

#[cfg(target_os = "windows")]
fn current_executable(pid: u32) -> String {
    crate::win32::apps::process_executable_path(pid)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|path| path.to_str().map(str::to_owned))
        })
        .unwrap_or_default()
}

#[cfg(target_os = "windows")]
fn current_process_identity() -> ProcessIdentity {
    let pid = std::process::id();
    ProcessIdentity {
        pid,
        parent_pid: current_parent_pid(pid),
        session_id: crate::diagnostics::current_session_id(),
        executable: current_executable(pid),
    }
}

#[cfg(target_os = "windows")]
#[async_trait]
impl Tool for CheckPermissionsTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, _args: Value) -> ToolResult {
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
        let process = current_process_identity();
        let il_rid: Option<u32> = read_self_integrity_level_via_powershell(process.pid);
        let source = permission_source(
            self.host_owns_permission_ux,
            self.host_bundle_id.as_deref(),
            &process,
        );
        build_tool_result(il_rid, source)
    }
}

/// Read the given process's token integrity level (RID) by shelling out
/// to PowerShell and running a P/Invoke-based C# helper. See the long
/// comment in `CheckPermissionsTool::invoke` for why the in-process
/// windows-rs approach was abandoned (issue #1646 / dogfood iteration 3).
///
/// Returns `Some(rid)` on success (e.g. `0x3000` for High), `None` if
/// PowerShell exits non-zero or stdout isn't a u32. Spawns one short-lived
/// `powershell.exe` process per call; only used from `check_permissions`,
/// which is a low-frequency, user-initiated diagnostic.
#[cfg(target_os = "windows")]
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

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::protocol::Content;

    fn sample_process(
        pid: u32,
        parent_pid: Option<u32>,
        session_id: Option<u32>,
    ) -> ProcessIdentity {
        ProcessIdentity {
            pid,
            parent_pid,
            session_id,
            executable: r"C:\Users\alice\.cua-driver\cua-driver.exe".to_owned(),
        }
    }

    fn text_of(result: &ToolResult) -> &str {
        match result.content.first().expect("text block") {
            Content::Text { text, .. } => text,
            other => panic!("expected text content, got {other:?}"),
        }
    }

    #[test]
    fn integrity_level_classification_matches_windows_rids() {
        for (rid, elevated, label) in [
            (Some(0x0000), false, "Untrusted"),
            (Some(0x1000), false, "Low"),
            (Some(0x2000), false, "Medium"),
            (Some(0x2100), false, "Medium+"),
            (Some(0x3000), true, "High"),
            (Some(0x4000), true, "System"),
            (Some(0x2500), false, "Unknown"),
            (Some(0x3500), true, "Unknown"),
            (None, false, "Unavailable"),
        ] {
            assert_eq!(integrity_level_info(rid), (elevated, label), "{rid:?}");
        }
    }

    #[test]
    fn standalone_daemon_and_direct_mcp_report_distinct_sources() {
        let daemon_source =
            permission_source_for(false, false, None, &sample_process(100, Some(50), Some(1)));
        let daemon = build_tool_result(Some(0x3000), daemon_source);
        let daemon_sc = daemon.structured_content.as_ref().expect("structured");
        assert_eq!(daemon_sc["elevated"], true);
        assert_eq!(daemon_sc["integrity_level"], "High");
        assert_eq!(daemon_sc["integrity_level_rid"], 0x3000);
        assert_eq!(daemon_sc["uia"], true);
        assert_eq!(daemon_sc["post_message"], true);
        assert_eq!(daemon_sc["source"]["attribution"], "driver-daemon");
        assert_eq!(daemon_sc["source"]["embedded"], false);
        assert_eq!(daemon_sc["source"]["direct_runtime"], false);
        assert_eq!(daemon_sc["source"]["pid"], 100);
        assert_eq!(daemon_sc["source"]["parent_pid"], 50);
        assert_eq!(daemon_sc["source"]["session_id"], 1);
        assert!(daemon_sc["source"].get("host_bundle_id").is_none());
        let daemon_text = text_of(&daemon);
        assert!(daemon_text.contains("Process integrity level: High (RID 0x3000, elevated)"));
        assert!(daemon_text.contains("Answering process: driver-daemon (pid 100, session 1)"));
        assert!(!daemon_text.contains("\nNote:"));

        let mcp_source =
            permission_source_for(true, false, None, &sample_process(200, Some(150), Some(1)));
        let mcp = build_tool_result(Some(0x2000), mcp_source);
        let mcp_sc = mcp.structured_content.as_ref().expect("structured");
        assert_eq!(mcp_sc["elevated"], false);
        assert_eq!(mcp_sc["integrity_level"], "Medium");
        assert_eq!(mcp_sc["integrity_level_rid"], 0x2000);
        assert_eq!(mcp_sc["source"]["attribution"], "host");
        assert_eq!(mcp_sc["source"]["embedded"], false);
        assert_eq!(mcp_sc["source"]["direct_runtime"], true);
        assert_eq!(mcp_sc["source"]["host_bundle_id"], "");
        assert_eq!(mcp_sc["source"]["pid"], 200);
        assert_eq!(mcp_sc["source"]["parent_pid"], 150);
        let note = mcp_sc["source"]["note"].as_str().expect("note");
        assert!(note.contains(r"--socket \\.\pipe\cua-driver"), "{note}");
        assert!(note.contains("without dropping privileges"), "{note}");
        let mcp_text = text_of(&mcp);
        assert!(mcp_text.contains("Process integrity level: Medium (RID 0x2000, non-elevated)"));
        assert!(mcp_text.contains("Answering process: host (direct runtime, pid 200, session 1)"));
        assert!(mcp_text.contains("\nNote: Direct runtime:"));
    }

    #[test]
    fn embedded_mode_always_downgrades_attribution_to_host() {
        for host_owns in [false, true] {
            let source = permission_source_for(
                host_owns,
                true,
                Some("com.example.host"),
                &sample_process(300, None, None),
            );
            assert_eq!(source["attribution"], "host");
            assert_eq!(source["embedded"], true);
            assert_eq!(source["direct_runtime"], false);
            assert_eq!(source["host_bundle_id"], "com.example.host");
            assert!(source["parent_pid"].is_null());
            assert!(source["session_id"].is_null());

            let result = build_tool_result(None, source);
            let sc = result.structured_content.as_ref().expect("structured");
            assert_eq!(sc["elevated"], false);
            assert_eq!(sc["integrity_level"], "Unavailable");
            assert!(sc["integrity_level_rid"].is_null());
            let text = text_of(&result);
            assert!(text.contains("Process integrity level: Unavailable (token query failed)"));
            assert!(text.contains("Answering process: host (embedded, pid 300)"));
            assert!(!text.contains("session "));
            assert!(text.contains("\nNote: Embedded mode:"));
        }
    }

    #[test]
    fn tool_definition_and_constructor_expose_expected_metadata() {
        let tool = CheckPermissionsTool::new(true, Some("com.example.app".to_owned()));
        assert!(tool.host_owns_permission_ux);
        assert_eq!(tool.host_bundle_id.as_deref(), Some("com.example.app"));

        let tool_def = def();
        assert_eq!(tool_def.name, "check_permissions");
        assert!(tool_def.read_only);
        assert!(!tool_def.destructive);
        assert!(tool_def.idempotent);
        assert!(!tool_def.open_world);
        assert_eq!(tool_def.input_schema["additionalProperties"], false);
        assert_eq!(
            tool_def.input_schema["properties"]["prompt"]["type"],
            "boolean"
        );
        assert!(tool_def.description.contains("`source`"));
        assert!(tool_def.description.contains("`driver-daemon`"));
        assert!(tool_def.description.contains("`cua-driver serve`"));
        assert!(!tool_def.description.contains('\u{2014}'));
    }
}
