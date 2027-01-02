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
    let (mut windows, kwin, frame) = wayland::list_windows_checked_with_note(scope.pid, true)
        .map_err(|error| Refusal::failed(format!("{error:#}")))?;
    let unlisted = scope.pid.filter(|_| windows.is_empty());
    // An exited application can stay in AT-SPI and X11 as a zombie.
    windows.retain(|window| window.pid.is_none_or(crate::proc_fs::is_process_live));
    windows.retain(|window| window.is_on_screen || !scope.on_screen_only);
    windows.retain(|window| (scope.wanted)(window.pid.unwrap_or(0), &window.app_name));
    let mut note = None;
    if wayland::is_wayland() {
        wayland::remember_observed_window_origins(&windows);
        if windows.iter().any(|w| w.width > 0 && w.height > 0) {
            let fallback = || wayland::logical_layout::desktop_frame().transpose();
            match frame.or_else(|| fallback().map(|r| r.map(|f| (f.x, f.y)))) {
                Some(Ok(o)) if o != (0, 0) => super::screen::rebase_windows(&mut windows, o),
                Some(Err(e)) => note = Some(format!("Using compositor-layout coordinates. {e:#}")),
                _ => {}
            }
        }
    }
    Ok(WindowInventory {
        windows: windows.iter().map(Into::into).collect(),
        current_space: None,
        notes: unlisted
            .and_then(crate::atspi::unlisted_window_note)
            .into_iter()
            .chain(kwin)
            .chain(note)
            .collect(),
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::{test_env, wayland::ENABLE_WAYLAND_ENV, wayland_display::IpcCompositor};
    use cua_driver_core::wire::Operation;
    use serde_json::{json, Value};
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::net::UnixListener,
        path::PathBuf,
        sync::mpsc,
    };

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

    /// Run each layout with its own pinned compositor and display socket.
    pub(in crate::os) fn session(
        test: &str,
        backend: IpcCompositor,
        cases: &[&str],
    ) -> Option<(UnixListener, UnixListener, String)> {
        const CASE: &str = "CUA_TEST_WINDOW_FRAME";
        if let Ok(case) = std::env::var(CASE) {
            let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
            let display = UnixListener::bind(runtime.join("wayland-7")).unwrap();
            let socket = if backend == IpcCompositor::Hyprland {
                let dir = runtime.join("hypr/test");
                std::fs::create_dir_all(&dir).unwrap();
                dir.join(".socket.sock")
            } else {
                runtime.join("ipc.sock")
            };
            return Some((display, UnixListener::bind(socket).unwrap(), case));
        }
        for case in cases {
            let dir = tempfile::tempdir().unwrap();
            let mut child = test_env::child(test, dir.path());
            let socket = if backend == IpcCompositor::Hyprland {
                PathBuf::from("test")
            } else {
                dir.path().join("ipc.sock")
            };
            child
                .env("WAYLAND_DISPLAY", "wayland-7")
                .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
                .env(backend.socket_env_var(), socket)
                .env(ENABLE_WAYLAND_ENV, "1")
                .env(CASE, case);
            test_env::assert_passes(&mut child);
        }
        None
    }

    fn inventory() -> WindowInventory {
        list(WindowScope {
            pid: Some(std::process::id()),
            on_screen_only: false,
            wanted: &|_, _| true,
        })
        .unwrap()
    }

    #[test]
    fn wayland_list_rebases_bounds_into_desktop_frame_and_keeps_layout_origin_cache() {
        use crate::wayland::niri::test_support as niri;
        let test =
            "os::windows::tests::wayland_list_rebases_bounds_into_desktop_frame_and_keeps_layout_origin_cache";
        let Some((_display, ipc, _)) = session(test, IpcCompositor::Niri, &["moving"]) else {
            return;
        };
        let pid = std::process::id();
        let mut window = niri::floating(7, 1, (100.0, 60.0), (300, 200));
        window["pid"] = json!(pid);
        let mut fake = niri::Fake {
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
        };
        let (log, requests) = mpsc::channel();
        std::thread::spawn(move || {
            for stream in ipc.incoming().flatten() {
                for request in BufReader::new(&stream).lines().map_while(Result::ok) {
                    let reply = fake.reply(&request);
                    if request == r#""Outputs""# {
                        fake.outputs[0]["logical"]["x"] = json!(-1280);
                    }
                    log.send(request).unwrap();
                    writeln!(&stream, "{reply}").unwrap();
                }
            }
        });

        for origin in [(2020, -670), (-1180, -670)] {
            let listed = inventory();
            assert_eq!(listed.windows.len(), 1);
            assert_eq!(listed.windows[0].frame, Frame::Pixels(100, 60, 300, 200));
            assert!(listed.notes.is_empty());
            assert_eq!(wayland::observed_window_origin(pid), Some(origin));
            assert_eq!(
                requests.try_iter().collect::<Vec<_>>(),
                [
                    r#""Windows""#,
                    r#""Workspaces""#,
                    r#""Outputs""#,
                    r#""OverviewState""#
                ]
            );
        }
    }

    /// Hyprland sends a command per socket, Umbriel a JSON line. Attestation
    /// probes close the connection without sending a command.
    pub(in crate::os) fn serve_queries(
        ipc: UnixListener,
        replies: [(&'static str, Value); 2],
    ) -> mpsc::Receiver<String> {
        let (log, requests) = mpsc::channel();
        std::thread::spawn(move || {
            for stream in ipc.incoming().flatten() {
                let mut reader = BufReader::new(&stream);
                let bytes = reader.fill_buf().unwrap();
                let request = match bytes.first() {
                    None => continue,
                    Some(b'{') => {
                        let mut line = String::new();
                        reader.read_line(&mut line).unwrap();
                        line.trim_end().to_owned()
                    }
                    _ => std::str::from_utf8(bytes).unwrap().to_owned(),
                };
                let (_, reply) = replies.iter().find(|(name, _)| *name == request).unwrap();
                log.send(request).unwrap();
                writeln!(&stream, "{reply}").unwrap();
            }
        });
        requests
    }

    fn check_listing_and_aim(
        requests: &mpsc::Receiver<String>,
        expected: [&str; 2],
        error: Option<&str>,
        backend: IpcCompositor,
    ) {
        let listed = inventory();
        assert_eq!(requests.try_iter().collect::<Vec<_>>(), expected);
        assert_eq!(listed.windows.len(), 1);
        let window = &listed.windows[0];
        assert!(window.on_screen);
        assert_eq!(
            wayland::observed_window_origin(std::process::id()),
            Some((2020, -670))
        );
        if let Some(error) = error {
            assert_eq!(window.frame, Frame::Pixels(2020, -670, 300, 200));
            assert_eq!(listed.notes.len(), 1);
            let note = &listed.notes[0];
            assert!(
                note.contains(error) && note.contains("compositor-layout coordinates"),
                "{note}"
            );
        } else {
            assert_eq!(window.frame, Frame::Pixels(100, 60, 300, 200));
            assert!(listed.notes.is_empty());
        }

        let raw = wayland::list_windows_checked(None).unwrap();
        assert_eq!((raw[0].x, raw[0].y), (2020, -670));
        assert_eq!(requests.try_iter().collect::<Vec<_>>(), expected);

        let (aimed, frame) = wayland::aim_window(window.id.0, (10, 20), true).unwrap();
        assert_eq!(aimed.point, (2030, -650));
        assert_eq!(frame, error.is_none().then_some((110, 80)));
        assert_eq!(requests.try_iter().collect::<Vec<_>>(), expected);

        wayland::remember_foreign_handle(998, "Editor", "app");
        let foreign = wayland::aim_window(998, (10, 20), true);
        if backend == IpcCompositor::Umbriel {
            assert_eq!(foreign.unwrap(), (aimed, frame));
        } else {
            assert_eq!(
                foreign.unwrap_err().to_string(),
                "foreground_unavailable: window 998 has no on-screen geometry"
            );
        }
        assert_eq!(requests.try_iter().collect::<Vec<_>>(), expected);

        let missing = wayland::aim_window(999, (10, 20), true).unwrap_err();
        assert_eq!(
            missing.to_string(),
            "foreground_unavailable: window 999 has no on-screen geometry"
        );
        assert_eq!(requests.try_iter().collect::<Vec<_>>(), expected);
    }

    #[test]
    fn hyprland_list_and_aim_use_the_workspace_monitors_for_the_frame() {
        let test =
            "os::windows::tests::hyprland_list_and_aim_use_the_workspace_monitors_for_the_frame";
        let Some((_display, ipc, case)) = session(
            test,
            IpcCompositor::Hyprland,
            &[
                "{}",
                r#"{"mirrorOf":123}"#,
                r#"{"mirrorOf":null}"#,
                r#"{"disabled":null}"#,
                r#"{"name":null}"#,
                r#"{"width":null}"#,
                r#"{"width":"bad"}"#,
                r#"{"id":"bad"}"#,
            ],
        ) else {
            return;
        };
        let mut monitors = json!([{
            "activeWorkspace": {"id": 1}, "specialWorkspace": {},
            "name": "DP-2", "x": 1920, "y": -730, "width": 2560, "height": 1440,
            "scale": 1.0, "transform": 0
        }]);
        let fields: serde_json::Map<_, _> = serde_json::from_str(&case).unwrap();
        let error = (!fields.is_empty()).then_some("invalid Hyprland monitor geometry");
        monitors[0].as_object_mut().unwrap().extend(fields);
        let clients = json!([{
            "address": "0x123456789", "pid": std::process::id(), "title": "Editor",
            "mapped": true, "hidden": false, "workspace": {"id": 1},
            "class": "app", "at": [2020, -670], "size": [300, 200]
        }]);
        let requests = serve_queries(ipc, [("j/monitors", monitors), ("j/clients", clients)]);
        check_listing_and_aim(
            &requests,
            ["j/monitors", "j/clients"],
            error,
            IpcCompositor::Hyprland,
        );
        assert_eq!(wayland::hyprland::screen_report().is_err(), error.is_some());
        assert_eq!(requests.try_recv().unwrap(), "j/monitors");
        let windows = wayland::hyprland::list_windows().unwrap();
        assert_eq!(windows.len(), 1);
        assert!(windows[0].visible);
        assert_eq!(
            requests.try_iter().collect::<Vec<_>>(),
            ["j/monitors", "j/clients"]
        );
    }

    #[test]
    fn umbriel_list_and_aim_reuse_outputs_even_when_the_frame_is_unavailable() {
        let test = "os::windows::tests::umbriel_list_and_aim_reuse_outputs_even_when_the_frame_is_unavailable";
        let Some((_display, ipc, case)) = session(
            test,
            IpcCompositor::Umbriel,
            &["offset", "standby", "missing"],
        ) else {
            return;
        };
        let windows = json!({"ok": [{
            "id": "df194953e4aec9a9b0418a8b2a5f9992", "pid": std::process::id(),
            "title": "Editor", "app_id": "app", "output": "DP-2", "visible": true,
            "x": 2020, "y": -670, "w": 300, "h": 200
        }]});
        let mut outputs = json!({"ok": [{
            "name": "DP-2", "enabled": true, "powered": case != "standby",
            "position": {"x": 1920, "y": -730}, "logical_size": {"width": 2560, "height": 1440}
        }]});
        let error = match case.as_str() {
            "standby" => Some("Umbriel has no enabled powered output"),
            "missing" => {
                outputs = json!({"err": "outputs unavailable"});
                Some("outputs unavailable")
            }
            _ => None,
        };
        let commands = [r#"{"cmd":"windows"}"#, r#"{"cmd":"outputs"}"#];
        let requests = serve_queries(ipc, [(commands[0], windows), (commands[1], outputs)]);
        check_listing_and_aim(&requests, commands, error, IpcCompositor::Umbriel);
    }

    #[test]
    fn aim_does_not_repeat_a_refused_owner_listing() {
        let test = "os::windows::tests::aim_does_not_repeat_a_refused_owner_listing";
        let Some((_display, ipc, _)) = session(test, IpcCompositor::Umbriel, &["refused"]) else {
            return;
        };
        let windows = r#"{"cmd":"windows"}"#;
        let requests = serve_queries(
            ipc,
            [
                (windows, json!({"err":"unavailable"})),
                (r#"{"cmd":"outputs"}"#, json!({"ok":[]})),
            ],
        );
        let error = wayland::aim_window(7, (10, 20), true).unwrap_err();
        assert_eq!(
            error.to_string(),
            "foreground_unavailable: window 7 geometry: Umbriel window enumeration unavailable: Umbriel IPC error: unavailable"
        );
        assert_eq!(requests.try_iter().collect::<Vec<_>>(), [windows]);
    }
}
