// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

mod consent_ui;
mod electron;
mod managed_policy;
pub mod platform;
mod setup_ui;

pub(crate) use electron::execute_main;
pub use electron::is_electron;
pub use platform::MacOsBrowserPlatform;

use crate::ax::bindings::{kAXErrorSuccess, perform_action, Ax};
use crate::ax::tree::AXNode;

/// What an accessibility row says: its title, value, description and help.
fn texts(node: &AXNode) -> [Option<&str>; 4] {
    [&node.title, &node.value, &node.description, &node.help].map(|text| text.as_deref())
}

/// The row at `index` and everything below it.
fn subtree(nodes: &[AXNode], index: usize) -> &[AXNode] {
    let below = &nodes[index + 1..];
    let end = below
        .iter()
        .position(|node| node.depth <= nodes[index].depth)
        .unwrap_or(below.len());
    &nodes[index..=index + end]
}

/// Press `element`; false when it became stale or refused.
fn press(element: &Ax) -> bool {
    unsafe { perform_action(**element, "AXPress") == kAXErrorSuccess }
}

const MACOS_LSOF_PATH: &str = "/usr/sbin/lsof";

fn resolve_lsof_program_with(exists: impl FnOnce(&std::path::Path) -> bool) -> &'static str {
    if exists(std::path::Path::new(MACOS_LSOF_PATH)) {
        MACOS_LSOF_PATH
    } else {
        "lsof"
    }
}

/// Resolve macOS's `/usr/sbin/lsof` directly so minimal caller `PATH`
/// environments that omit `/usr/sbin` still find it, falling back to `lsof`
/// on `PATH` when the standard system binary is absent.
pub(super) fn lsof_program() -> &'static str {
    resolve_lsof_program_with(|path| path.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lsof_program_executes_without_usr_sbin_on_path() {
        if !std::path::Path::new(MACOS_LSOF_PATH).is_file() {
            return;
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let port = listener.local_addr().expect("listener addr").port();
        let pid = std::process::id().to_string();

        let output = tokio::process::Command::new(lsof_program())
            .env("PATH", "/usr/bin:/bin")
            .args(["-a", "-n", "-p", &pid, "-iTCP", "-sTCP:LISTEN", "-Fn", "-P"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .await
            .expect("lsof should spawn without /usr/sbin on PATH");

        assert!(
            output.status.success(),
            "lsof exited with {}",
            output.status
        );
        let ports = platform::parse_loopback_lsof_ports(&String::from_utf8_lossy(&output.stdout));
        assert!(
            ports.contains(&port),
            "expected bound loopback port {port} in {ports:?}"
        );
    }
}
