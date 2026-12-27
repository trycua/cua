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
    use crate::{test_env, wayland::ENABLE_WAYLAND_ENV};
    use cua_driver_core::{os_backend::Operation, tool::Tool};
    use serde_json::json;

    #[tokio::test]
    async fn an_unreachable_display_is_an_error_that_names_it() {
        const SAID: &str = "CUA_TEST_LIST_WINDOWS_SAID";
        if let Ok(said) = std::env::var(SAID) {
            let tool = crate::registry::ToolState::new().tool(Operation::ListWindows);
            let result = tool.invoke(json!({})).await;
            assert_eq!(result.is_error, Some(true), "{result:?}");
            let result = serde_json::to_value(result).unwrap();
            assert_eq!(result["structuredContent"]["code"], "operation_failed");
            let text = result["content"][0]["text"].as_str().unwrap();
            assert!(said.split('|').all(|part| text.contains(part)), "{text}");
            return;
        }
        let x11 = "X11 window enumeration unavailable";
        let hyprland = "Hyprland window enumeration unavailable|WAYLAND_DISPLAY";
        let signature = ("HYPRLAND_INSTANCE_SIGNATURE", "test_sig");
        let switch = |value| (ENABLE_WAYLAND_ENV, value);
        // By default and opted in, the missing variable is named; opted out,
        // the X11 route answers for itself.
        for (session, said) in [
            (&[][..], x11),
            (&[signature, switch("")], hyprland),
            (&[signature, switch("1")], hyprland),
            (&[signature, switch("0")], x11),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let test = "os::windows::tests::an_unreachable_display_is_an_error_that_names_it";
            let mut child = test_env::child(test, dir.path());
            test_env::assert_passes(child.envs(session.iter().copied()).env(SAID, said));
        }
    }
}
