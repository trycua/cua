// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows probes: the desktop session, UI Automation and visible windows.

use super::{count, Probe, Report};
use platform_windows::diagnostics as diag;

pub(super) fn append_platform_probes(report: &mut Report) {
    let desktop = diag::desktop_state();
    let in_session_0 = desktop.session_id == Some(0);
    report.push(session_probe(&desktop));
    let automation = diag::ui_automation_available();
    let degraded =
        matches!(&automation, Err(error) if diag::is_degraded_ui_automation_error(error));
    report.push(ui_automation_probe(automation, degraded));

    // Session 0 almost always has no visible windows; saying so here keeps
    // that from looking like a second problem.
    let visible = platform_windows::win32::list_windows(None).len();
    let probe = Probe::ok("EnumWindows visible", count(visible, "window"));
    report.push(if visible == 0 && in_session_0 {
        probe.with_detail(
            "consistent with the Session 0 warning above — EnumWindows is scoped to the calling session's desktop.",
        )
    } else {
        probe
    });
}

/// SSH and most services land in Session 0, which has no interactive desktop,
/// so every window tool silently finds nothing there.
fn session_probe(desktop: &diag::DesktopState) -> Probe {
    let label = "interactive session";
    let summary = desktop.summary();
    let session = match desktop.session_id {
        None => {
            return Probe::warn(
                label,
                format!("ProcessIdToSessionId failed — cannot determine session id ({summary})"),
            );
        }
        Some(0) => {
            return Probe::warn(
                label,
                "running in Session 0 (services); window-driving tools (list_windows, click, type_text, get_window_state, get_desktop_state) will return empty results — these APIs need an attached interactive desktop.",
            )
            .with_detail(
                "re-run cua-driver from an interactive logon (RDP, console, or a scheduled task in the user's session) for the GUI tools to function.",
            );
        }
        Some(session) => session,
    };
    if desktop.has_foreground_window() {
        return Probe::ok(
            label,
            format!("session {session} has an attached interactive desktop ({summary})"),
        );
    }
    if desktop.input_desktop_is_default() {
        return Probe::warn(
            label,
            format!(
                "session {session}: Default input desktop is reachable but no window is foreground ({summary})"
            ),
        )
        .with_detail(
            "GUI tests can seed foreground by launching their focus sentinel; unattended runners should still validate that the sentinel becomes foreground.",
        );
    }
    Probe::warn(
        label,
        format!("session {session}: input desktop is not the user Default desktop ({summary})"),
    )
    .with_detail(
        "this usually means the RDP/console session is locked or disconnected; reconnect, use tscon-to-console, or boot the disposable GUI VM with an unlocked console session.",
    )
}

/// A health check that only timed out is a warning: window listing uses Win32.
fn ui_automation_probe(result: Result<(), String>, degraded: bool) -> Probe {
    let label = "UI Automation";
    match result {
        Ok(()) => Probe::ok(label, "CoCreateInstance(CUIAutomation) succeeded"),
        Err(error) if degraded => Probe::warn(label, error),
        Err(error) => Probe::err(label, error),
    }
}

#[cfg(test)]
mod tests {
    use super::super::Status;
    use super::*;

    #[test]
    fn only_a_genuine_ui_automation_failure_fails_doctor() {
        assert_eq!(ui_automation_probe(Ok(()), false).status, Status::Ok);
        for error in [
            "UI Automation health probe exceeded 4000ms; UI Automation did not answer in time. Window listing still uses Win32, and targeted UIA tools remain unaffected while this probe is running.",
            "UI Automation is busy with an earlier timed-out health probe; window listing still uses Win32.",
        ] {
            assert!(diag::is_degraded_ui_automation_error(error), "{error}");
            let probe = ui_automation_probe(Err(error.to_owned()), true);
            assert_eq!((probe.status, probe.message.as_str()), (Status::Warn, error));
        }
        for error in [
            "CoCreateInstance(CUIAutomation) failed: Class not registered (0x80040154)",
            "GetRootElementBuildCache: 0x80004005",
            "UI Automation health worker is unavailable",
        ] {
            assert!(!diag::is_degraded_ui_automation_error(error), "{error}");
            let probe = ui_automation_probe(Err(error.to_owned()), false);
            assert_eq!((probe.status, probe.message.as_str()), (Status::Err, error));
        }
    }
}
