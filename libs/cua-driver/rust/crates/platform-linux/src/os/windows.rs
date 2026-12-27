// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::{wayland, x11::WindowInfo};
use cua_driver_core::{
    accessibility::Frame,
    os_backend::{
        Pid, Refusal, WindowDetail, WindowId, WindowInventory, WindowRecord, WindowScope,
    },
};

impl From<&WindowInfo> for WindowRecord {
    fn from(window: &WindowInfo) -> Self {
        Self {
            id: WindowId(window.xid),
            pid: window.pid.map(Pid),
            app: window.app_name.clone(),
            title: window.title.clone(),
            frame: Frame::Pixels(window.x, window.y, window.width, window.height),
            on_screen: window.is_on_screen,
            z_index: window.z_index,
            native: WindowDetail::Linux,
        }
    }
}

pub(crate) fn list(scope: WindowScope<'_>) -> Result<WindowInventory, Refusal> {
    let (mut windows, kwin) = wayland::list_windows_checked_with_note(scope.pid)
        .map_err(|error| Refusal::failed(format!("{error:#}")))?;
    let unlisted = scope.pid.filter(|_| windows.is_empty());
    // An exited application can stay in AT-SPI and X11 as a zombie.
    windows.retain(|window| window.pid.is_none_or(crate::proc_fs::is_process_live));
    windows.retain(|window| window.is_on_screen || !scope.on_screen_only);
    windows.retain(|window| (scope.wanted)(window.pid.unwrap_or(0), &window.app_name));
    if wayland::is_wayland() {
        wayland::remember_observed_window_origins(&windows);
    }
    Ok(WindowInventory {
        windows: windows.iter().map(Into::into).collect(),
        current_space: None,
        notes: unlisted
            .and_then(crate::atspi::unlisted_window_note)
            .into_iter()
            .chain(kwin)
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use cua_driver_core::tool::Tool;
    use serde_json::json;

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
                "os::windows::tests::reports_error_when_no_display_is_configured",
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
                "os::windows::tests::reports_wayland_display_error_when_hyprland_has_no_wayland_display",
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
