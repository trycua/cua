// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::{wayland, x11::WindowInfo};
use cua_driver_core::{
    accessibility::Frame,
    os::{Pid, Refusal, WindowDetail, WindowId, WindowInventory, WindowRecord, WindowScope},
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
        // Keep the cache in compositor-layout coordinates for input
        // fallbacks; only the returned geometry is rebased.
        wayland::remember_observed_window_origins(&windows);
        wayland::rebase_windows_to_desktop_frame(&mut windows).map_err(|error| {
            Refusal::failed(format!("Could not read the desktop frame: {error:#}"))
        })?;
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
    use cua_driver_core::wire::Operation;
    use serde_json::json;

    #[tokio::test]
    async fn an_unreachable_display_is_an_error_that_names_it() {
        const SAID: &str = "CUA_TEST_LIST_WINDOWS_SAID";
        if let Ok(said) = std::env::var(SAID) {
            let tool = crate::registry::State::new().tool(Operation::ListWindows);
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

    #[test]
    fn wayland_list_rebases_bounds_into_desktop_frame_and_keeps_layout_origin_cache() {
        use crate::wayland::{
            fake_pointer::{serve, OutputSpec},
            niri::test_support as niri,
        };
        use cua_driver_core::{accessibility::Frame, os::WindowScope};
        use std::{
            io::{BufRead, BufReader, Write},
            os::unix::net::UnixListener,
            path::Path,
            sync::{Arc, Mutex},
        };

        const CASE: &str = "CUA_TEST_LIST_WINDOWS_REBASE";
        if std::env::var_os(CASE).is_none() {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("niri.sock");
            let test =
                "os::windows::tests::wayland_list_rebases_bounds_into_desktop_frame_and_keeps_layout_origin_cache";
            let mut child = test_env::child(test, dir.path());
            child
                .env("WAYLAND_DISPLAY", "wayland-7")
                .env("NIRI_SOCKET", &socket)
                .env("DISPLAY", ":4242")
                .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
                .env(ENABLE_WAYLAND_ENV, "1")
                .env(CASE, "1");
            test_env::assert_passes(&mut child);
            return;
        }

        let runtime = Path::new(&std::env::var_os("XDG_RUNTIME_DIR").unwrap()).to_path_buf();
        let display = UnixListener::bind(runtime.join("wayland-7")).unwrap();
        std::thread::spawn(move || {
            for stream in display.incoming().flatten() {
                std::thread::spawn(move || {
                    let output = OutputSpec {
                        name: "DP-2",
                        transform: 0,
                        modes: vec![(1, 2560, 1440)],
                    };
                    let _ = serve(stream, vec![output], Vec::new());
                });
            }
        });

        let pid = std::process::id();
        let mut window = niri::floating(7, 1, (100.0, 60.0), (300, 200));
        window["pid"] = json!(pid);
        let fake = Arc::new(Mutex::new(niri::Fake {
            windows: vec![window],
            workspaces: vec![niri::workspace(1, "DP-2", true, Some(7))],
            outputs: vec![niri::output(
                "DP-2",
                1920,
                -730,
                (2560, 1440),
                1.0,
                "Normal",
            )],
            ..Default::default()
        }));
        let ipc = UnixListener::bind(runtime.join("niri.sock")).unwrap();
        std::thread::spawn(move || {
            for stream in ipc.incoming().flatten() {
                let fake = fake.clone();
                std::thread::spawn(move || {
                    for request in BufReader::new(&stream).lines().map_while(Result::ok) {
                        let reply = fake.lock().unwrap().reply(&request);
                        writeln!(&stream, "{reply}").unwrap();
                    }
                });
            }
        });

        let wanted = |_: u32, _: &str| true;
        let inventory = super::list(WindowScope {
            pid: Some(pid),
            on_screen_only: false,
            wanted: &wanted,
        })
        .unwrap();
        assert_eq!(inventory.windows.len(), 1);
        assert_eq!(inventory.windows[0].frame, Frame::Pixels(100, 60, 300, 200));
        assert_eq!(
            crate::wayland::observed_window_origin(pid),
            Some((2020, -670))
        );
    }
}
