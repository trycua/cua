// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::protocol::ToolResult;
#[cfg(test)]
use cua_driver_core::tool::Tool;
#[cfg(test)]
use serde_json::json;

use super::impl_::window_record_json;
use crate::x11::WindowInfo;

/// Apply the tool's filters, then rank the surviving stacked windows `0..n`
/// in their stacking order. Backends number before these filters (KWin and
/// the shell helper report raw stacking values), so ranking first would leave
/// gaps.
fn retain_listed(
    windows: &mut Vec<WindowInfo>,
    on_screen_only: bool,
    app: Option<&str>,
    is_live: impl Fn(u32) -> bool,
) {
    // Exited applications can remain visible in AT-SPI/X11 as zombies;
    // never return those stale targets to callers.
    windows.retain(|window| window.pid.is_none_or(&is_live));
    if on_screen_only {
        windows.retain(|window| window.is_on_screen);
    }
    if let Some(filter) = app {
        windows.retain(|window| {
            cua_driver_core::tool_args::app_filter_matches(filter, &[&window.app_name], None)
        });
    }
    let mut stacked: Vec<usize> = windows.iter().filter_map(|w| w.z_index).collect();
    stacked.sort_unstable();
    stacked.dedup();
    for window in windows {
        window.z_index = window.z_index.and_then(|z| stacked.binary_search(&z).ok());
    }
}

use cua_driver_core::os_backend::{WindowFilter, WindowList};

pub(super) fn windows(filter: WindowFilter) -> Result<WindowList, ToolResult> {
    let filter_pid = filter.pid;
    let on_screen_only = filter.on_screen_only;
    let (mut windows, kwin_note) = crate::wayland::list_windows_checked_with_note(filter_pid)
        .map_err(|error| ToolResult::error(format!("{error:#}")))?;
    let none_listed = windows.is_empty();
    retain_listed(
        &mut windows,
        on_screen_only,
        filter.app.as_deref(),
        crate::proc_fs::is_process_live,
    );
    if crate::wayland::is_wayland() {
        crate::wayland::remember_observed_window_origins(&windows);
    }
    let mut notes = Vec::new();
    if none_listed {
        notes.extend(filter_pid.and_then(crate::atspi::unlisted_window_note));
    }
    notes.extend(kwin_note);
    Ok(WindowList {
        records: windows.iter().map(window_record_json).collect(),
        notes,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(xid: u64, pid: u32, app: &str, on_screen: bool, z: Option<usize>) -> WindowInfo {
        WindowInfo {
            xid,
            pid: Some(pid),
            app_name: app.into(),
            title: String::new(),
            is_on_screen: on_screen,
            z_index: z,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        }
    }

    fn listed(
        mut windows: Vec<WindowInfo>,
        on_screen_only: bool,
        app: Option<&str>,
    ) -> Vec<(u64, Option<usize>)> {
        // pid 99 has exited.
        retain_listed(&mut windows, on_screen_only, app, |pid| pid != 99);
        windows.iter().map(|w| (w.xid, w.z_index)).collect()
    }

    #[test]
    fn filtered_z_indices_are_dense_and_keep_stacking_order() {
        // Raw stacking values as a backend reports them, front window last.
        let windows = vec![
            window(1, 10, "Firefox", true, Some(0)),
            window(2, 99, "Firefox", true, Some(1)),
            window(3, 10, "Firefox", false, Some(4)),
            window(4, 11, "gedit", true, Some(5)),
            window(5, 10, "Firefox", true, None),
            window(6, 10, "Firefox", true, Some(9)),
        ];
        assert_eq!(
            listed(windows.clone(), true, Some("firefox")),
            vec![(1, Some(0)), (5, None), (6, Some(1))]
        );
        assert_eq!(
            listed(windows, false, None),
            vec![
                (1, Some(0)),
                (3, Some(1)),
                (4, Some(2)),
                (5, None),
                (6, Some(3))
            ]
        );
    }

    #[test]
    fn unordered_windows_stay_null() {
        let windows = vec![
            window(1, 10, "a", true, None),
            window(2, 10, "b", true, None),
        ];
        assert_eq!(listed(windows, false, None), vec![(1, None), (2, None)]);
    }

    #[tokio::test]
    async fn reports_error_when_no_display_is_configured() {
        const CHILD: &str = "CUA_TEST_LIST_WINDOWS_NO_DISPLAY";
        if std::env::var_os(CHILD).is_some() {
            let result = crate::tools::impl_::ToolState::new()
                .tool(cua_driver_core::os_backend::Operation::ListWindows)
                .invoke(json!({}))
                .await;
            assert_eq!(result.is_error, Some(true), "{result:?}");
            assert!(result.structured_content.is_none());
            let text = serde_json::to_value(result).unwrap()["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned();
            assert!(
                text.contains("X11 window enumeration unavailable"),
                "{text}"
            );
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "tools::list_windows::tests::reports_error_when_no_display_is_configured",
            ])
            .env_clear()
            .env("HOME", dir.path())
            .env(CHILD, "1");
        if let Some(ld_library_path) = std::env::var_os("LD_LIBRARY_PATH") {
            child.env("LD_LIBRARY_PATH", ld_library_path);
        }
        let result = child.output().unwrap();
        assert!(result.status.success(), "{result:?}");
        assert!(
            String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn reports_wayland_display_error_when_hyprland_has_no_wayland_display() {
        const CHILD: &str = "CUA_TEST_LIST_WINDOWS_HYPRLAND_NO_WAYLAND";
        if std::env::var_os(CHILD).is_some() {
            let result = crate::tools::impl_::ToolState::new()
                .tool(cua_driver_core::os_backend::Operation::ListWindows)
                .invoke(json!({}))
                .await;
            assert_eq!(result.is_error, Some(true), "{result:?}");
            assert!(result.structured_content.is_none());
            let text = serde_json::to_value(result).unwrap()["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned();
            if crate::desktop::wayland_choice() == Some(false) {
                assert!(
                    text.contains("X11 window enumeration unavailable"),
                    "{text}"
                );
                return;
            }
            assert!(
                text.contains("Hyprland window enumeration unavailable")
                    && text.contains("WAYLAND_DISPLAY"),
                "{text}"
            );
            return;
        }
        // By default and opted in, the missing variable is named; opted out,
        // the X11 route answers for itself.
        for choice in ["", "1", "0"] {
            let dir = tempfile::tempdir().unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
            .args([
                "--exact",
                "tools::list_windows::tests::reports_wayland_display_error_when_hyprland_has_no_wayland_display",
            ])
            .env_clear()
            .env("HOME", dir.path())
            .env("XDG_RUNTIME_DIR", dir.path())
            .env("CUA_DRIVER_RS_ENABLE_WAYLAND", choice)
            .env("HYPRLAND_INSTANCE_SIGNATURE", "test_sig")
            .env(CHILD, "1");
            if let Some(ld_library_path) = std::env::var_os("LD_LIBRARY_PATH") {
                child.env("LD_LIBRARY_PATH", ld_library_path);
            }
            let result = child.output().unwrap();
            assert!(result.status.success(), "{choice:?}: {result:?}");
            assert!(
                String::from_utf8_lossy(&result.stdout).contains("1 passed"),
                "{result:?}"
            );
        }
    }
}
