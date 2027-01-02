// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Move and size a window through the X11 window manager or verified Wayland
//! compositor helper.

use super::observe::Window;
use crate::{
    desktop::{Compositor, Desktop},
    wayland::{self, shell_helper::WindowFrameFailure},
    x11,
};
use cua_driver_core::{
    action_record::ActionTransport,
    desktop_state::{desktop, foreground::operation_deadline},
    os::{whole_pixels, FrameReadback, Rect, Refusal, RefusalCode},
};
use std::time::{Duration, Instant};

/// How long the window manager may take to apply the frame, and the gap
/// between two reads while no event reports a move.
const SETTLE: Duration = Duration::from_millis(320);
const READ_GAP: Duration = Duration::from_millis(40);

pub(crate) fn route() -> ActionTransport {
    route_for_session(wayland::is_wayland())
}

fn route_for_session(on_wayland: bool) -> ActionTransport {
    if on_wayland {
        ActionTransport::LinuxWaylandShellHelper
    } else {
        ActionTransport::LinuxX11ConfigureWindow
    }
}

fn wayland_frame_supported(desktop: Desktop, session_has_helper: bool) -> bool {
    session_has_helper
        && matches!(desktop, Desktop::Wayland(compositor) if compositor != Compositor::Injected)
}

fn map_wayland_frame_failure(pid: u32, id: u64, failure: WindowFrameFailure) -> Refusal {
    match failure {
        WindowFrameFailure::HelperUnavailable => Refusal::new(
            RefusalCode::OperationFailed,
            "Wayland set_window_frame requires the GNOME Shell WinRects helper (API 15 or newer)",
        )
        .reason("not_supported"),
        WindowFrameFailure::HelperTooOld { api } => {
            let found = api.map_or_else(|| "unknown".to_owned(), |v| v.to_string());
            Refusal::new(
                RefusalCode::OperationFailed,
                format!(
                    "GNOME Shell WinRects helper API {found} does not support MoveResize \
                     (requires API 15; reinstall wayland-helper with --force and re-login)"
                ),
            )
            .reason("not_supported")
        }
        WindowFrameFailure::InvalidArguments(detail) => {
            Refusal::new(RefusalCode::InvalidArguments, detail)
        }
        WindowFrameFailure::WindowNotFound => Refusal::new(
            RefusalCode::WindowNotFound,
            format!("window {id} was not found for pid {pid}"),
        ),
        WindowFrameFailure::WindowPidMismatch { actual, detail } => {
            let message = match actual {
                Some(actual) => format!("window {id} belongs to pid {actual}, not pid {pid}"),
                None => {
                    detail.unwrap_or_else(|| format!("window {id} does not belong to pid {pid}"))
                }
            };
            Refusal::new(RefusalCode::WindowPidMismatch, message)
        }
        WindowFrameFailure::WindowMinimized(detail) => {
            Refusal::new(RefusalCode::WindowMinimized, detail)
        }
        WindowFrameFailure::FrameNotSettable { reason, detail } => {
            Refusal::new(RefusalCode::OperationFailed, detail).reason(reason)
        }
        WindowFrameFailure::Failed(detail) => {
            Refusal::failed(detail).reason("set_window_frame_failed")
        }
        WindowFrameFailure::Uncertain(detail) => {
            Refusal::uncertain(detail).reason("set_window_frame_failed")
        }
    }
}

pub(crate) fn set(window: &Window, to: Rect) -> Result<FrameReadback, Refusal> {
    let target = window.target();
    let (pid, id) = (target.pid.0, target.window.0);
    let on_wayland = wayland::is_wayland();
    if on_wayland
        && !wayland_frame_supported(
            crate::desktop::desktop(),
            wayland::shell_helper::session_has_helper(),
        )
    {
        return Err(map_wayland_frame_failure(
            pid,
            id,
            WindowFrameFailure::HelperUnavailable,
        ));
    }
    let to = whole_pixels(to)?;
    let read = |deadline: Option<Instant>| {
        let windows = if on_wayland {
            wayland::shell_helper::list_windows_within(Some(pid), deadline?)?
        } else {
            x11::list_windows(Some(pid))
        };
        let seen = windows.into_iter().find(|window| window.xid == id)?;
        Some([
            f64::from(seen.x),
            f64::from(seen.y),
            f64::from(seen.width),
            f64::from(seen.height),
        ])
    };
    let (before, lost) = if on_wayland {
        let before = wayland::shell_helper::request_window_frame(id, pid, to)
            .map_err(|failure| map_wayland_frame_failure(pid, id, failure))?;
        (Some(before), None)
    } else {
        let before = read(None);
        let lost = x11::request_window_frame(id, pid, to).map_err(|error| {
            Refusal::failed(error.to_string()).reason("set_window_frame_failed")
        })?;
        (before, lost)
    };
    let requested = to.map(f64::from);
    let after = if lost.is_some() {
        read(None)
    } else {
        let settle_deadline = operation_deadline(SETTLE);
        settle_after(settle_deadline, requested, || read(Some(settle_deadline)))
    };
    Ok(FrameReadback {
        requested,
        before,
        after,
        tolerance: 0.0,
        errors: lost.into_iter().collect(),
    })
}

fn settle_after(
    deadline: Instant,
    requested: Rect,
    mut read: impl FnMut() -> Option<Rect>,
) -> Option<Rect> {
    let mut after = None;
    desktop().await_fact(deadline, READ_GAP, READ_GAP, || {
        if Instant::now() > deadline {
            return None;
        }
        let observed = read();
        if Instant::now() > deadline {
            return None;
        }
        after = observed.or(after);
        (after == Some(requested)).then_some(())
    });
    after
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::{os::Effect, protocol::ToolResult};

    #[test]
    fn late_matches_preserve_the_last_in_budget_frame() {
        let requested = [10.0, 20.0, 800.0, 600.0];
        for prior in [None, Some([0.0, 0.0, 640.0, 480.0])] {
            let mut reads = 0;
            let deadline = Instant::now() + SETTLE;
            let after = settle_after(deadline, requested, || {
                reads += 1;
                if reads == 1 && prior.is_some() {
                    return prior;
                }
                std::thread::sleep(SETTLE);
                Some(requested)
            });
            assert_eq!(after, prior);
            assert_eq!(reads, 1 + usize::from(prior.is_some()));
        }
    }

    #[test]
    fn matching_frame_finishes_on_the_first_in_budget_read() {
        let requested = [10.0, 20.0, 800.0, 600.0];
        let mut reads = 0;
        let deadline = Instant::now() + SETTLE;
        let after = settle_after(deadline, requested, || {
            reads += 1;
            Some(requested)
        });
        assert_eq!(after, Some(requested));
        assert_eq!(reads, 1);
        assert!(Instant::now() < deadline);
    }

    #[test]
    fn expired_settle_deadline_never_starts_a_read() {
        let expired = Instant::now() - Duration::from_millis(1);
        let after = settle_after(expired, [10.0, 20.0, 800.0, 600.0], || {
            panic!("started a frame read past the deadline")
        });
        assert_eq!(after, None);
    }

    #[test]
    fn frame_route_distinguishes_wayland_from_x11() {
        assert_eq!(
            route_for_session(true),
            ActionTransport::LinuxWaylandShellHelper
        );
        assert_eq!(
            route_for_session(false),
            ActionTransport::LinuxX11ConfigureWindow
        );
    }

    #[test]
    fn wayland_frames_require_an_observed_helper_outside_injected_sessions() {
        assert!(!wayland_frame_supported(
            Desktop::Wayland(Compositor::Injected),
            true
        ));
        for compositor in [Compositor::Other, Compositor::Hyprland, Compositor::Niri] {
            let desktop = Desktop::Wayland(compositor);
            assert!(!wayland_frame_supported(desktop, false));
            assert!(wayland_frame_supported(desktop, true));
        }
    }

    #[test]
    fn an_uncertain_wayland_write_reports_an_unknown_effect() {
        let refusal = map_wayland_frame_failure(
            42,
            7,
            WindowFrameFailure::Uncertain("MoveResize reply was lost".into()),
        );
        assert_eq!(refusal.fault().unwrap().effect, Effect::Uncertain);
        let result: ToolResult = refusal.into();
        let fields = result.structured_content.unwrap();
        assert_eq!(fields["code"], "operation_failed");
        assert_eq!(fields["reason"], "set_window_frame_failed");
        assert_eq!(fields["effect"], "unknown");
    }

    #[test]
    fn maps_wayland_frame_failures_to_structured_refusals() {
        let unavailable: ToolResult =
            map_wayland_frame_failure(42, 7, WindowFrameFailure::HelperUnavailable).into();
        let fields = unavailable.structured_content.unwrap();
        assert_eq!(fields["code"], "operation_failed");
        assert_eq!(fields["reason"], "not_supported");

        let outdated: ToolResult =
            map_wayland_frame_failure(42, 7, WindowFrameFailure::HelperTooOld { api: Some(14) })
                .into();
        let fields = outdated.structured_content.unwrap();
        assert_eq!(fields["code"], "operation_failed");
        assert_eq!(fields["reason"], "not_supported");
        assert!(fields["refusal"]["message"]
            .as_str()
            .unwrap()
            .contains("API 14"));

        let unknown_api: ToolResult =
            map_wayland_frame_failure(42, 7, WindowFrameFailure::HelperTooOld { api: None }).into();
        let fields = unknown_api.structured_content.unwrap();
        assert_eq!(fields["code"], "operation_failed");
        assert_eq!(fields["reason"], "not_supported");
        assert!(fields["refusal"]["message"]
            .as_str()
            .unwrap()
            .contains("API unknown"));

        let missing: ToolResult =
            map_wayland_frame_failure(42, 7, WindowFrameFailure::WindowNotFound).into();
        assert_eq!(
            missing.structured_content.unwrap()["code"],
            "window_not_found"
        );

        let mismatch: ToolResult = map_wayland_frame_failure(
            42,
            7,
            WindowFrameFailure::WindowPidMismatch {
                actual: Some(99),
                detail: None,
            },
        )
        .into();
        let fields = mismatch.structured_content.unwrap();
        assert_eq!(fields["code"], "window_pid_mismatch");
        assert!(fields["refusal"]["message"]
            .as_str()
            .unwrap()
            .contains("pid 99"));

        let mismatch_detail: ToolResult = map_wayland_frame_failure(
            42,
            7,
            WindowFrameFailure::WindowPidMismatch {
                actual: None,
                detail: Some("Window 7 belongs to another owner".into()),
            },
        )
        .into();
        let fields = mismatch_detail.structured_content.unwrap();
        assert_eq!(fields["code"], "window_pid_mismatch");
        assert!(fields["refusal"]["message"]
            .as_str()
            .unwrap()
            .contains("another owner"));

        let invalid: ToolResult = map_wayland_frame_failure(
            42,
            7,
            WindowFrameFailure::InvalidArguments("bad size".into()),
        )
        .into();
        assert_eq!(
            invalid.structured_content.unwrap()["code"],
            "invalid_arguments"
        );

        let minimized: ToolResult = map_wayland_frame_failure(
            42,
            7,
            WindowFrameFailure::WindowMinimized(
                "Minimized window cannot be moved or resized".into(),
            ),
        )
        .into();
        assert_eq!(
            minimized.structured_content.unwrap()["code"],
            "window_minimized"
        );

        let fullscreen: ToolResult = map_wayland_frame_failure(
            42,
            7,
            WindowFrameFailure::FrameNotSettable {
                reason: "window_fullscreen",
                detail: "Fullscreen window cannot be moved or resized".into(),
            },
        )
        .into();
        let fields = fullscreen.structured_content.unwrap();
        assert_eq!(fields["code"], "operation_failed");
        assert_eq!(fields["reason"], "window_fullscreen");

        let maximized: ToolResult = map_wayland_frame_failure(
            42,
            7,
            WindowFrameFailure::FrameNotSettable {
                reason: "window_maximized",
                detail: "Maximized window cannot be moved or resized; restore it first".into(),
            },
        )
        .into();
        let fields = maximized.structured_content.unwrap();
        assert_eq!(fields["code"], "operation_failed");
        assert_eq!(fields["reason"], "window_maximized");

        let fixed: ToolResult = map_wayland_frame_failure(
            42,
            7,
            WindowFrameFailure::FrameNotSettable {
                reason: "frame_not_settable",
                detail: "Window does not allow moving".into(),
            },
        )
        .into();
        let fields = fixed.structured_content.unwrap();
        assert_eq!(fields["code"], "operation_failed");
        assert_eq!(fields["reason"], "frame_not_settable");
    }
}
