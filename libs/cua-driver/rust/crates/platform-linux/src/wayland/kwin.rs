// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! KWin as a [`WaylandCompositor`]: Plasma window management lists windows,
//! ScreenShot2 copies them, and input is bound to one window by the KWin
//! helper's input gate.

use super::capture::{surface_identity_unproven, WindowMinimized};
use super::compositor::{with_registration_hint, Body, Focused, Listing, WaylandCompositor};
use super::{gate, kwin_access, kwin_capture, kwin_gate, kwin_helper};
use crate::capture::DisplayCoverage;
use crate::input::Request;
use crate::routes::Outcome;
use crate::x11::WindowInfo;
use anyhow::Result;
use cua_driver_core::desktop_state::Window;
use cua_driver_core::image_utils::CapturedImage;

pub(super) struct Adapter;

impl WaylandCompositor for Adapter {
    fn detect(&self) -> bool {
        super::is_wayland() && kwin_capture::may_be_session()
    }

    fn list_windows(&self, pid: Option<u32>) -> Outcome<Listing> {
        Outcome::optional(windows())
            .map(|(windows, note): Listing| (super::windows::apply_pid_filter(windows, pid), note))
    }

    fn window_pid(&self, id: u64) -> Outcome<Option<u32>> {
        let listed = if kwin_capture::may_be_session() && kwin_access::allowed() {
            kwin_capture::list_windows().ok()
        } else {
            None
        };
        let Some(windows) = listed.or_else(kwin_helper::list_window_infos) else {
            return Outcome::NotApplicable;
        };
        let window = windows.into_iter().find(|window| window.xid == id);
        Outcome::Done(window.and_then(|window| window.pid))
    }

    fn raise(&self, id: u64, pid: Option<u32>) -> Outcome<()> {
        Outcome::when(kwin_capture::knows_window(id), || {
            kwin_capture::activate(id, pid)
        })
    }

    /// Only under the window's own input gate, which holds back whatever
    /// would reach another window if focus moves again.
    fn activate(&self, req: Request<'_>, id: u64, pid: Option<u32>) -> Outcome<()> {
        Outcome::when(kwin_capture::knows_window(id), || {
            gate::armed(req, id)?.activate(req, pid)
        })
    }

    fn with_focus(
        &self,
        req: Request<'_>,
        target: Window,
        body: &mut Body<'_>,
    ) -> Outcome<Focused> {
        let id = target.id;
        if kwin_capture::knows_window(id) {
            if !kwin_gate::ready(id) {
                return Outcome::Refused(kwin_gate::unavailable(id));
            }
            // Activation runs inside the input gate, so focus confirmed for
            // the target stays bound to it: input that would reach another
            // window if focus moves again is held back and fails the call.
            return crate::interaction::transaction(
                req,
                &mut (),
                |()| {
                    let owner = kwin_capture::popup_owner(id)
                        .and_then(|uuid| kwin_capture::known_id_for(&uuid));
                    let prior = restore_target(id, kwin_gate::active_window()?, owner);
                    Ok(Some(prior))
                },
                |(), _| Ok(()),
                |req| {
                    kwin_gate::gated(req, id, |req| {
                        gate::armed(req, id)?.activate(req, Some(target.pid))?;
                        body(req)
                    })
                },
                |(), prior, _cleanup| {
                    prior.map_or(Ok(()), |prior| kwin_capture::activate(prior, None))
                },
            )
            .map(|()| Focused::Ran)
            .into();
        }
        let helper = kwin_helper::list_windows();
        if helper.as_ref().is_some_and(|windows| {
            windows
                .iter()
                .any(|window| window.pid == target.pid && window.token == id)
        }) {
            // A helper token has no activation route; KWin input goes through
            // the window handles above.
            return Outcome::Refused(with_registration_hint(
                "foreground_unavailable: the target window is verified, but this compositor offers only focus-bound input; refusing raw input until a target-bound input path exists".to_owned(),
                kwin_access::input_refusal_hint(),
            ));
        }
        if helper.is_some() || kwin_capture::is_confirmed_session() {
            Outcome::Done(Focused::NotListed)
        } else {
            Outcome::NotApplicable
        }
    }

    fn registration_hint(&self) -> Option<String> {
        kwin_capture::is_confirmed_session()
            .then(kwin_access::input_refusal_hint)
            .flatten()
    }

    fn capture_window(&self, id: u64, pid: Option<u32>) -> Outcome<CapturedImage> {
        Outcome::when(kwin_capture::knows_window(id), || {
            let captured = kwin_capture::capture(id, pid).map_err(|error| {
                tracing::debug!("KWin window capture refused: {error:#}");
                if error.is::<WindowMinimized>() {
                    return error;
                }
                surface_identity_unproven(id, "KWin could not capture this exact window")
            })?;
            Ok(CapturedImage::Rgba(captured))
        })
    }

    fn capture_display(&self) -> Outcome<CapturedImage> {
        workspace_capture(
            kwin_capture::may_be_session(),
            kwin_access::allowed,
            kwin_capture::capture_workspace,
        )
        .map_or(Outcome::NotApplicable, |frame| {
            Outcome::Done(CapturedImage::Rgba(frame))
        })
    }

    fn display_coverage(&self) -> DisplayCoverage {
        if kwin_capture::hides_caller_windows() {
            DisplayCoverage::ScreenWithoutOwnWindows
        } else {
            DisplayCoverage::Screen
        }
    }

    /// KWin's portal/libei input goes to whatever holds focus when it lands,
    /// so a KWin handle takes input only through the helper's input gate.
    fn gates_input(&self, id: u64) -> bool {
        kwin_capture::knows_window(id)
    }

    fn gate_unavailable(&self, id: u64) -> anyhow::Error {
        kwin_gate::unavailable(id)
    }

    fn gated(&self, req: Request<'_>, id: u64, body: &mut Body<'_>) -> Result<()> {
        kwin_gate::gated(req, id, body)
    }

    fn health_note(&self) -> Option<String> {
        kwin_access::health_note()
    }

    fn activates_by_helper(&self) -> bool {
        kwin_helper::available()
    }
}

/// Which previously active KWin window to re-activate after an action on
/// `window_id`. Re-activating `window_id` itself is a no-op, and re-activating
/// a popup's verified owning top-level can dismiss a submenu or steal focus
/// from a dialog opened by the action.
fn restore_target(window_id: u64, prior: Option<u64>, popup_owner: Option<u64>) -> Option<u64> {
    prior.filter(|prior| *prior != window_id && Some(*prior) != popup_owner)
}

/// The KWin tier. It never runs past the operator's switch, which also keeps a
/// saved portal Deny: ScreenShot2 doesn't ask the portal, so skipping the switch
/// would capture a desktop the user refused. A failure falls through to the
/// tiers below.
fn workspace_capture<T>(
    may_be_kwin: bool,
    allowed: impl FnOnce() -> bool,
    capture: impl FnOnce() -> Result<T>,
) -> Option<T> {
    if !may_be_kwin || !allowed() {
        return None;
    }
    capture()
        .inspect_err(|e| tracing::debug!("KWin workspace capture unavailable: {e:#}"))
        .ok()
}

/// Plasma window management when this executable may use it, else the
/// read-only KWin helper with a note naming what to change.
fn windows() -> Result<Option<Listing>> {
    let failure = if kwin_capture::may_be_session() && kwin_access::allowed() {
        match kwin_capture::list_windows() {
            Ok(ws) => {
                kwin_capture::mark_session_recognized();
                return Ok(Some((ws, None)));
            }
            Err(error) => Some(error),
        }
    } else {
        None
    };
    let hint = |error: &anyhow::Error| {
        kwin_capture::is_protocol_unavailable(error)
            .then(kwin_access::enumeration_fallback_hint)
            .flatten()
    };
    if let Some(ws) = kwin_helper::list_window_infos_checked()? {
        kwin_capture::mark_session_recognized();
        let note = failure.and_then(|error| {
            let hint = hint(&error);
            tracing::warn!("KWin window enumeration unavailable ({error:#}); fell back to the read-only KWin helper. {}", hint.as_deref().unwrap_or_default());
            hint.map(|hint| crate::kwin_registration::helper_fallback_note(&hint))
        });
        return Ok(Some((ws, note)));
    }
    if let Some(error) = failure {
        if kwin_capture::is_confirmed_session() {
            let context = crate::kwin_registration::append_hint(
                "KWin window enumeration unavailable",
                hint(&error).as_deref(),
            );
            tracing::warn!("{context}: {error:#}");
            return Err(error.context(context));
        }
        tracing::debug!("KWin window enumeration unavailable: {error:#}");
    }
    Ok(None)
}

/// The window a KWin handle names in a recording: KWin handles outlive one
/// connection, and a KWin tree covers only its own window. A popup has no tree,
/// so its owner stands in for it.
pub(super) fn window_for_recording(windows: &[WindowInfo], window_id: u64) -> Option<&WindowInfo> {
    if !kwin_capture::listed(window_id) {
        return None;
    }
    let target = match kwin_capture::popup_owner(window_id) {
        Some(owner) => kwin_capture::known_id_for(&owner)?,
        None => window_id,
    };
    windows.iter().find(|window| window.xid == target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kwin_restore_skips_the_target_and_a_popups_verified_owner() {
        assert_eq!(restore_target(10, Some(10), None), None);
        assert_eq!(restore_target(10, Some(20), None), Some(20));
        assert_eq!(restore_target(10, Some(20), Some(20)), None);
        assert_eq!(restore_target(10, Some(30), Some(20)), Some(30));
        assert_eq!(restore_target(10, None, Some(20)), None);
    }

    #[test]
    fn a_kwin_recording_reads_the_window_acted_on() {
        let window = |xid| WindowInfo {
            xid,
            pid: Some(7),
            app_name: "app".into(),
            title: "t".into(),
            is_on_screen: true,
            z_index: None,
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        let first = kwin_capture::register_window("recorded-first");
        let second = kwin_capture::register_window("recorded-second");
        let popup = kwin_capture::register_popup("recorded-popup", "recorded-second");
        let windows = [window(first), window(second), window(popup)];
        let recorded = |id| window_for_recording(&windows, id).map(|w| w.xid);
        assert_eq!(recorded(first), Some(first));
        assert_eq!(recorded(second), Some(second));
        assert_eq!(recorded(popup), Some(second));
        // Another adapter's id, or a window that has closed.
        assert_eq!(recorded(1), None);
        let closed = kwin_capture::register_window("recorded-closed");
        assert_eq!(recorded(closed), None);
    }

    #[test]
    fn kwin_desktop_capture_runs_only_on_kwin_with_the_switch_on() {
        let unasked = || -> bool { panic!("the switch is not read") };
        let uncaptured = || -> anyhow::Result<Vec<u8>> { panic!("KWin is not asked") };
        assert_eq!(workspace_capture(false, unasked, uncaptured), None);
        // Off, or on with a saved portal Deny: the portal tier decides.
        assert_eq!(workspace_capture(true, || false, uncaptured), None);
        let shot = || Ok(b"kwin".to_vec());
        assert_eq!(
            workspace_capture(true, || true, shot),
            Some(b"kwin".to_vec())
        );
        // A KWin that refuses leaves the rest of the cascade to run.
        let refused = || -> anyhow::Result<Vec<u8>> { anyhow::bail!("not authorized") };
        assert_eq!(workspace_capture(true, || true, refused), None);
    }
}
