// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What the three Wayland backends do for focus and pixels: the driver's own
//! nested compositor, the `ext-*` and `wlr-*` protocols, and the desktop
//! portal. [`crate::routes`] decides which of them serves a call.

use super::foreign_toplevel::{self, ForeignToplevelSession};
use super::{capture, cua_compositor, ext_toplevel, portal_screenshot};
use crate::capture::DisplayCoverage;
use crate::input::Request;
use crate::routes::{Backend, Outcome};
use crate::wlr_foreign_toplevel::SavePlan;
use anyhow::Result;
use cua_driver_core::desktop_state::Window;
use cua_driver_core::image_utils::CapturedImage;
use cursor_overlay::capture_exclusion::AgentOverlayCapture;
use std::time::Duration;

/// How long a compositor may take to apply and report a focus change.
pub(super) const FOCUS_CONFIRM_CAP: Duration = Duration::from_millis(500);

impl Backend {
    /// Capture window `id` itself. Pixels of another surface are never
    /// returned: a backend that can't name the window refuses.
    pub(crate) fn capture_window(
        self,
        id: u64,
        pid: Option<u32>,
    ) -> Result<(CapturedImage, Option<AgentOverlayCapture>)> {
        let image = match self {
            Self::X11 => {
                return crate::capture::screenshot_window_image_with_overlay_report(id)
                    .map(|(image, report)| (image, Some(report)))
            }
            Self::CuaCompositor => cua_compositor::capture_window(id, pid)?,
            Self::StandardWayland => ext_toplevel::capture_window(id, pid)?,
            Self::Portal => {
                return Err(capture::surface_identity_unproven(
                    id,
                    "the desktop portal captures whole displays",
                ))
            }
        };
        Ok((CapturedImage::Rgba(image), None))
    }

    /// Capture the display. A backend this session lacks leaves the next
    /// route its turn; a portal that refuses ends the call.
    pub(crate) fn capture_display(self) -> Outcome<(CapturedImage, DisplayCoverage)> {
        let image = match self {
            Self::X11 => return crate::capture::screenshot_display_x11().into(),
            Self::CuaCompositor => Outcome::NotApplicable,
            Self::StandardWayland => match capture::capture_output() {
                Ok(image) => Outcome::Done(image),
                Err(error) => {
                    tracing::debug!(%error, "output copy unavailable");
                    Outcome::NotApplicable
                }
            },
            Self::Portal => Outcome::optional(portal_screenshot::screenshot_via_portal())
                .map(CapturedImage::Png),
        };
        image.map(|image| (image, DisplayCoverage::Screen))
    }
}

/// Focus and raise window `id`, owned by `pid`, before input that follows
/// focus. `false` when the session can't address the window.
pub(super) fn activate(req: Request<'_>, id: u64, pid: Option<u32>) -> Result<bool> {
    if cua_compositor::is_inject_mode() {
        return cua_compositor::activate(req, pid).map(|()| true);
    }
    foreign_toplevel::activate(req, id)
}

/// Run `body` with exact window `target` focused and confirmed, then give the
/// prior focus back. The nested compositor has no such transaction, so it
/// refuses rather than let the generic protocol act in its session.
pub(crate) fn with_focus<T>(
    req: Request<'_>,
    target: Window,
    body: impl FnOnce(Request<'_>) -> Result<T>,
) -> Result<T> {
    let confirm = || req.deadline(FOCUS_CONFIRM_CAP);
    let session = if super::is_wayland() && !cua_compositor::is_inject_mode() {
        ForeignToplevelSession::open(target.pid, target.id, confirm())?
    } else {
        None
    };
    let Some(mut session) = session else {
        anyhow::bail!(
            "foreground_unavailable: this Wayland session offers no protocol to focus and confirm exact target window {} for pid {}; no global keyboard input was sent",
            target.id,
            target.pid
        )
    };
    crate::interaction::transaction(
        req,
        &mut session,
        |session| match session.save(confirm())? {
            SavePlan::AlreadyFocused => Ok(None),
            SavePlan::NeedsActivation { prior } => Ok(Some(prior)),
        },
        |session, _| session.focus(confirm()),
        body,
        |session, prior, cleanup| session.restore(prior, cleanup),
    )
}

/// Whether window `target` holds the focus now, `false` when the session
/// can't say.
pub fn holds_focus(target: Window) -> bool {
    let deadline = Request::default().deadline(FOCUS_CONFIRM_CAP);
    let focused = || {
        let Some(mut session) = ForeignToplevelSession::open(target.pid, target.id, deadline)?
        else {
            return Ok(false);
        };
        Ok::<_, anyhow::Error>(session.save(deadline)? == SavePlan::AlreadyFocused)
    };
    super::is_wayland() && !cua_compositor::is_inject_mode() && focused().unwrap_or(false)
}
