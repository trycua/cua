// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! GNOME Shell as a [`WaylandCompositor`]: Mutter exposes no client protocol
//! for windows or their pixels, so the bundled Shell helper answers for both.

use super::*;
use crate::input::Request;
use crate::routes::Outcome;
use crate::wayland::capture::surface_identity_unproven;
use crate::wayland::compositor::{
    focus_pair, Focused, Listing, WaylandCompositor, FOCUSED_PID_CAP,
};

/// Shell reports focus before the client has it; input that follows waits.
const ACTIVATION_SETTLE: Duration = Duration::from_millis(60);

pub(in crate::wayland) struct Adapter;

impl WaylandCompositor for Adapter {
    fn detect(&self) -> bool {
        available()
    }

    fn list_windows(&self, pid: Option<u32>) -> Outcome<Listing> {
        Outcome::optional(list_windows_checked(pid)).map(|windows| (windows, None))
    }

    fn window_pid(&self, id: u64) -> Outcome<Option<u32>> {
        Outcome::when(available(), || {
            let windows = list_windows(None).unwrap_or_default();
            let window = windows.into_iter().find(|window| window.xid == id);
            Ok(window.and_then(|window| window.pid))
        })
    }

    fn focused_pid(&self) -> Outcome<Option<u32>> {
        Outcome::when(available(), || {
            let focus = trusted_focus(operation_deadline(FOCUSED_PID_CAP));
            Ok(focus.ok().flatten().and_then(|(pid, _)| pid))
        })
    }

    fn activate(&self, req: Request<'_>, id: u64, _pid: Option<u32>) -> Outcome<()> {
        if !activate_window(id) {
            return Outcome::NotApplicable;
        }
        req.pause(ACTIVATION_SETTLE);
        Outcome::Done(())
    }

    fn focus(
        &self,
        req: Request<'_>,
        target: cua_driver_core::desktop_state::Window,
    ) -> Outcome<Focused> {
        let Some(ids) = trusted_window_ids_for_pid(target.pid) else {
            return Outcome::NotApplicable;
        };
        if ids.iter().filter(|&&id| id == target.id).count() != 1 {
            return Outcome::Done(Focused::NotListed);
        }
        focus_pair(
            req,
            target,
            |deadline| prior_focus_for_restore(trusted_focus(deadline)?, target),
            trusted_focus_window,
        )
    }

    fn capture_window(&self, id: u64, pid: Option<u32>) -> Outcome<RgbaFrame> {
        Outcome::optional(window_capture(id, screenshot_window(id, pid)).transpose())
    }

    fn preview_window(&self, id: u64, pid: u32, max_dimension: u32) -> Outcome<RawCapture> {
        screenshot_window_preview(id, pid, max_dimension)
            .map_or(Outcome::NotApplicable, Outcome::Done)
    }

    fn capture_display(&self) -> Outcome<RgbaFrame> {
        Outcome::optional(display_capture(available(), screenshot_display).transpose())
    }

    fn activates_by_helper(&self) -> bool {
        list_windows(None).is_some()
    }
}

/// A verified GNOME helper is the only GNOME window route: its `CaptureWindow`
/// (API 9) snapshots the window's own actor, so a covering window never shows.
/// An older helper and a refused capture both refuse; a stage crop would show
/// whatever covers the window. `None` means no verified helper, so the caller
/// takes another route.
fn window_capture(xid: u64, capture: WindowCapture) -> Option<anyhow::Result<RgbaFrame>> {
    match capture {
        WindowCapture::Frame(frame) => Some(Ok(frame)),
        WindowCapture::Unavailable => Some(Err(surface_identity_unproven(
            xid,
            "the GNOME helper could not capture this window (minimized, closed, \
             or the screen is locked)",
        ))),
        WindowCapture::HelperTooOld { api } => Some(Err(surface_identity_unproven(
            xid,
            helper_too_old_reason(api),
        ))),
        WindowCapture::NoHelper => None,
    }
}

fn helper_too_old_reason(api: Option<u32>) -> String {
    let loaded = match api {
        Some(api) => format!("the loaded GNOME helper is API {api}"),
        None => "the loaded GNOME helper did not report its API version".to_owned(),
    };
    format!(
        "{loaded}; window capture needs API {} or newer. Re-run the Cua Driver \
         installer, then log out and back in so GNOME Shell loads the new helper",
        WINDOW_CAPTURE_API_VERSION
    )
}

fn display_capture(
    available: bool,
    capture: impl FnOnce() -> Option<RgbaFrame>,
) -> Option<anyhow::Result<RgbaFrame>> {
    available
        .then(|| capture().ok_or_else(|| anyhow::anyhow!("GNOME compositor helper capture failed")))
}

/// Resolve the prior focus target to restore after a temporary foreground
/// action. When no window currently holds focus (`None`, e.g. GNOME Shell is in
/// Overview or every window is unfocused), `Ok(None)` lets `focus_pair` focus
/// `target` with nothing to restore afterwards. Only a currently focused
/// foreign window without an attributable PID refuses fail-closed.
fn prior_focus_for_restore(
    prior: Option<(Option<u32>, u64)>,
    target: cua_driver_core::desktop_state::Window,
) -> anyhow::Result<Option<(u32, u64)>> {
    match prior {
        None => Ok(None),
        Some((Some(pid), id)) => Ok(Some((pid, id))),
        Some((None, id)) if id == target.id => Ok(Some((target.pid, id))),
        Some((None, _)) => Err(anyhow::anyhow!(
            "foreground_unavailable: the compositor exposes no restorable prior focus, so nothing was focused"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wayland::is_surface_identity_unproven;

    #[test]
    fn gnome_window_capture_refuses_helpers_below_api_9() {
        for (api, loaded) in [
            (Some(8), "the loaded GNOME helper is API 8;"),
            (
                None,
                "the loaded GNOME helper did not report its API version;",
            ),
        ] {
            let error = window_capture(0x2962, WindowCapture::HelperTooOld { api })
                .expect("an older helper must not fall through to another route")
                .expect_err("an older helper has no per-window capture");
            assert!(is_surface_identity_unproven(&error));
            let message = error.to_string();
            assert!(message.contains(loaded), "{message}");
            assert!(message.contains("needs API 9 or newer"), "{message}");
            assert!(
                message.contains("Re-run the Cua Driver installer, then log out and back in"),
                "{message}"
            );
        }
        let refused = window_capture(0x2962, WindowCapture::Unavailable)
            .expect("a refused capture must not fall through to another route")
            .expect_err("a refused capture has no image");
        assert!(is_surface_identity_unproven(&refused));
        let frame = RgbaFrame {
            width: 1,
            height: 1,
            format: Default::default(),
            pixels: vec![1; 4],
        };
        assert_eq!(
            window_capture(0x2962, WindowCapture::Frame(frame.clone())).map(Result::unwrap),
            Some(frame)
        );
        assert!(window_capture(0x2962, WindowCapture::NoHelper).is_none());
    }

    #[test]
    fn shell_helper_capture_failure_is_terminal() {
        let result = display_capture(true, || None)
            .expect("available helper must produce a terminal result");
        assert_eq!(
            result.unwrap_err().to_string(),
            "GNOME compositor helper capture failed"
        );
    }

    #[test]
    fn unavailable_shell_helper_does_not_attempt_capture() {
        let called = std::cell::Cell::new(false);
        let result = display_capture(false, || {
            called.set(true);
            None
        });
        assert!(result.is_none());
        assert!(!called.get());
    }

    #[test]
    fn prior_focus_allows_unfocused_desktop_and_refuses_unattributed_foreign_window() {
        let target = cua_driver_core::desktop_state::Window { pid: 100, id: 20 };
        assert_eq!(prior_focus_for_restore(None, target).unwrap(), None);
        assert_eq!(
            prior_focus_for_restore(Some((Some(200), 21)), target).unwrap(),
            Some((200, 21))
        );
        assert_eq!(
            prior_focus_for_restore(Some((None, 20)), target).unwrap(),
            Some((100, 20))
        );
        assert!(prior_focus_for_restore(Some((None, 99)), target).is_err());
    }
}
