// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::{
    os_backend::{TokenOwner, WindowsPermissions},
    protocol::ToolResult,
};
use serde_json::json;
use std::fmt::Write as _;

const HIGH_INTEGRITY: u32 = 0x3000;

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
    (rid.is_some_and(|rid| rid >= HIGH_INTEGRITY), name)
}

fn note(owner: TokenOwner) -> &'static str {
    match owner {
        TokenOwner::Embedded => {
            "Embedded mode: this integrity level belongs to the embedding host's driver process \
             and reflects its Windows token, not a standalone `cua-driver serve` daemon."
        }
        TokenOwner::DirectRuntime => {
            "Direct runtime: this integrity level belongs to this process (for example bare \
             `cua-driver mcp`, `--direct`, or an in-process SDK host), which inherits its \
             launching process's Windows token without dropping privileges. One-shot `cua-driver \
             call` commands route to the `cua-driver serve` daemon instead, so their integrity \
             level can differ. Pass `--socket \\\\.\\pipe\\cua-driver` (or the local daemon's \
             named pipe) to share the running daemon's token, or launch the MCP host elevated."
        }
        TokenOwner::Daemon => {
            "Standalone daemon: this integrity level belongs to the `cua-driver serve` process \
             answering `cua-driver call` and `--socket` clients. Its elevation is set when the \
             daemon starts (`RunLevel=Highest` under `cua-driver autostart`, or the launching \
             shell's token when started manually). Bare `cua-driver mcp` in an interactive \
             session owns a direct runtime and inherits its launcher's token instead."
        }
    }
}

pub(super) fn report(found: WindowsPermissions) -> ToolResult {
    let (elevated, level) = integrity(found.integrity);
    let measured = match found.integrity {
        Some(rid) if elevated => format!("RID 0x{rid:04X}, elevated"),
        Some(rid) => format!("RID 0x{rid:04X}, non-elevated"),
        None => "token query failed".into(),
    };
    let (attribution, mode) = match found.owner {
        TokenOwner::Daemon => ("driver-daemon", ""),
        TokenOwner::DirectRuntime => ("host", "direct runtime, "),
        TokenOwner::Embedded => ("host", "embedded, "),
    };
    let note = note(found.owner);
    let mut text = format!(
        "Process integrity level: {level} ({measured})\n\
         UIA accessibility: available (no special permission needed)\n\
         PostMessage injection: available\n\
         Answering process: {attribution} ({mode}pid {}",
        found.pid
    );
    if let Some(session) = found.session_id {
        let _ = write!(text, ", session {session}");
    }
    text.push(')');
    let mut source = json!({
        "attribution": attribution,
        "embedded": found.owner == TokenOwner::Embedded,
        "direct_runtime": found.owner == TokenOwner::DirectRuntime,
        "pid": found.pid,
        "parent_pid": found.parent_pid,
        "session_id": found.session_id,
        "executable": found.executable,
        "note": note,
    });
    if found.owner != TokenOwner::Daemon {
        source["host_bundle_id"] = json!(found.host_bundle_id.unwrap_or_default());
        let _ = write!(text, "\nNote: {note}");
    }
    ToolResult::text(text).with_structured(json!({
        "elevated": elevated,
        "integrity_level": level,
        "integrity_level_rid": found.integrity,
        "uia": true,
        "post_message": true,
        "source": source,
    }))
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
        let report = |owner, integrity, session_id| {
            let shown = report(WindowsPermissions {
                integrity,
                owner,
                host_bundle_id: None,
                pid: 100,
                parent_pid: None,
                session_id,
                executable: String::new(),
            });
            let shown = serde_json::to_value(shown).unwrap();
            let text = shown["content"][0]["text"].as_str().unwrap().to_owned();
            (text, shown["structuredContent"]["source"].clone())
        };
        let (text, source) = report(TokenOwner::Daemon, Some(0x3000), Some(1));
        assert!(text.contains("High (RID 0x3000, elevated)"), "{text}");
        assert!(
            text.ends_with("driver-daemon (pid 100, session 1)"),
            "{text}"
        );
        assert!(source.get("host_bundle_id").is_none());
        let (text, source) = report(TokenOwner::DirectRuntime, Some(0x2000), Some(1));
        assert!(
            text.contains("host (direct runtime, pid 100, session 1)"),
            "{text}"
        );
        assert!(text.contains(r"--socket \\.\pipe\cua-driver"), "{text}");
        assert_eq!(source["host_bundle_id"], "");
        let (text, source) = report(TokenOwner::Embedded, None, None);
        assert!(text.contains("Unavailable (token query failed)"), "{text}");
        assert!(
            text.contains("host (embedded, pid 100)\nNote: Embedded mode:"),
            "{text}"
        );
        assert_eq!(
            (&source["embedded"], &source["direct_runtime"]),
            (&json!(true), &json!(false))
        );
    }
}
