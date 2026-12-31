// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The one contract between the driver and a Wayland compositor.
//!
//! An adapter implements [`WaylandCompositor`] for what its compositor does
//! its own way: its IPC, its private protocols, and its quirks. Everything
//! else (route order, window joins, crops, key encoding, the foreground
//! transaction) is shared, and callers outside `wayland/` never name a
//! compositor. The order adapters are asked in is a table in
//! [`crate::routes`]; [`owner`] is the compositor whose IPC names this
//! session's windows.

use super::frame::{DesktopFrame, DesktopSnapshot};
use super::gate::{AimedPoint, InputGate, PointerTarget};
use super::keyboard_route::{Keyboard, KeyboardVia};
use crate::capture::DisplayCoverage;
use crate::input::Request;
use crate::interaction::{take_focus, GiveBack};
use crate::routes::{
    allow_generic_foreground, try_routes, Backend, Outcome, FOREGROUND_ROUTES, INPUT_GATES,
    SESSION_OWNERS,
};
use crate::x11::WindowInfo;
use anyhow::{Context, Result};
use cua_driver_core::desktop_state::foreground::{identity, operation_deadline};
use cua_driver_core::desktop_state::Window;
use cua_driver_core::image_utils::RgbaFrame;
use cua_driver_core::os::Monitor;
use cua_driver_core::os::RawCapture;
use std::time::{Duration, Instant};

/// `(x, y, width, height)` in layout coordinates.
pub(super) type Bounds = (i32, i32, u32, u32);

/// Enumerated windows, and a note for the caller when the list is degraded.
pub(super) type Listing = (Vec<WindowInfo>, Option<String>);

/// The input an adapter runs while it holds an input gate.
pub(super) type Body<'a> = dyn FnMut(Request<'_>) -> Result<()> + 'a;

/// What a compositor running this session made of a foreground target.
pub(super) enum Focused {
    /// The target has the focus, or gets it inside its input gate.
    Held(Option<GiveBack>),
    /// The compositor runs the session but does not list the target, so no
    /// less specific adapter may guess at it.
    NotListed,
}

/// One Wayland compositor, or one compositor-neutral protocol family. A
/// method an adapter leaves out answers that it does not serve the call.
pub(super) trait WaylandCompositor: Sync {
    /// Whether this adapter's compositor runs the session.
    fn detect(&self) -> bool;

    // ── Windows ──────────────────────────────────────────────────────────

    fn list_windows(&self, _pid: Option<u32>) -> Outcome<Listing> {
        Outcome::NotApplicable
    }

    /// The place of window `id`, `None` when the compositor reports none.
    /// Asked only of the [`owner`], whose answer is final.
    fn window_bounds(&self, _id: u64) -> Outcome<Option<Bounds>> {
        Outcome::NotApplicable
    }

    fn window_pid(&self, _id: u64) -> Outcome<Option<u32>> {
        Outcome::NotApplicable
    }

    /// The process that receives keyboard input.
    fn focused_pid(&self) -> Outcome<Option<u32>> {
        Outcome::NotApplicable
    }

    /// The window of `pid` a call that names no window means.
    fn window_in_use(&self, _pid: u32) -> Outcome<Option<u64>> {
        Outcome::NotApplicable
    }

    /// Why window `id` has no place, when a caller should hear that instead
    /// of being asked for a screenshot it cannot get.
    fn unplaced_refusal(&self, _id: u64) -> Option<anyhow::Error> {
        None
    }

    /// Why a desktop-frame point can't be mapped into window `id`, when its
    /// id must not reach the X11 translation.
    fn desktop_frame_refusal(&self, _id: u64) -> Option<anyhow::Error> {
        None
    }

    /// The bounds of window `id` as Chromium reports them, where that is not
    /// its place in the layout.
    fn browser_bounds(&self, _id: u64) -> Outcome<Option<[f64; 4]>> {
        Outcome::NotApplicable
    }

    // ── Focus ────────────────────────────────────────────────────────────

    /// Bring window `id` forward for its own sake, `NotApplicable` when that
    /// takes no other route than [`Self::activate`].
    fn raise(&self, _id: u64, _pid: Option<u32>) -> Outcome<()> {
        Outcome::NotApplicable
    }

    /// Focus and raise window `id` before input that follows focus.
    fn activate(&self, _req: Request<'_>, _id: u64, _pid: Option<u32>) -> Outcome<()> {
        Outcome::NotApplicable
    }

    /// Focus `target` and say how to give the prior focus back.
    fn focus(&self, _req: Request<'_>, _target: Window) -> Outcome<Focused> {
        if self.detect() {
            Outcome::Done(Focused::NotListed)
        } else {
            Outcome::NotApplicable
        }
    }

    /// Whether window `id` holds the keyboard, `None` when it can't be read.
    /// A lock surface can take the keyboard without moving window focus.
    fn holds_keyboard(&self, _id: u64) -> Option<bool> {
        Some(true)
    }

    /// What to change so this compositor offers window-bound input.
    fn registration_hint(&self) -> Option<String> {
        None
    }

    /// Whether a loaded helper lets the driver activate an exact window.
    fn activates_by_helper(&self) -> bool {
        false
    }

    /// What the health report should say about this session's compositor.
    fn health_note(&self) -> Option<String> {
        None
    }

    // ── Capture ──────────────────────────────────────────────────────────

    fn capture_window(&self, _id: u64, _pid: Option<u32>) -> Outcome<RgbaFrame> {
        Outcome::NotApplicable
    }

    /// [`capture_window`](Self::capture_window) with the window's logical size,
    /// for an adapter that copies the output pixels of a scaled window.
    fn capture_window_pixels(&self, id: u64, pid: Option<u32>) -> Outcome<RawCapture> {
        self.capture_window(id, pid).and_then(RawCapture::whole)
    }

    /// Pixels of window `id` scaled down by the compositor to `max_dimension`,
    /// with the window's logical size.
    fn preview_window(&self, _id: u64, _pid: u32, _max_dimension: u32) -> Outcome<RawCapture> {
        Outcome::NotApplicable
    }

    fn capture_display(&self) -> Outcome<RgbaFrame> {
        Outcome::NotApplicable
    }

    /// What [`Self::capture_display`] shows, asked after it succeeded.
    fn display_coverage(&self) -> DisplayCoverage {
        DisplayCoverage::Screen
    }

    /// The pixels of one output, oriented to the layout.
    fn capture_output(&self, _name: &str) -> Outcome<image::RgbaImage> {
        Outcome::NotApplicable
    }

    /// The `wl_output` transform the generic output copy still has to undo.
    fn display_transform(&self) -> Result<u32> {
        Ok(0)
    }

    // ── Layout ───────────────────────────────────────────────────────────

    /// Preferred enabled output name for single-output recording: focused,
    /// else primary or active, else the first enabled output.
    fn preferred_output(&self) -> Option<String> {
        None
    }

    /// The desktop frame and the pointer layout from one snapshot.
    fn desktop_snapshot(&self) -> Result<DesktopSnapshot> {
        anyhow::bail!("this compositor reports no desktop layout")
    }

    /// The desktop frame, and whether capturing it composes its outputs.
    fn capture_layout(&self) -> Result<(DesktopFrame, bool)> {
        let frame = self.desktop_snapshot()?.frame;
        let composite = frame.outputs.len() > 1;
        Ok((frame, composite))
    }

    fn screen_report(&self) -> Result<(DesktopFrame, Vec<Monitor>)> {
        Ok(self.desktop_snapshot()?.frame.screen_report())
    }

    /// The layout rectangle `motion_absolute` spans.
    fn pointer_space(&self) -> Result<Option<Bounds>> {
        Ok(self.desktop_snapshot()?.pointer)
    }

    /// The real pointer in desktop-frame coordinates.
    fn cursor_position(&self) -> Outcome<(i32, i32)> {
        Outcome::NotApplicable
    }

    /// Whether recordings keep the image of the whole desktop here, and not one
    /// window's.
    fn records_desktop(&self) -> bool {
        false
    }

    /// Where the real pointer is, and what it is over.
    fn pointer_probe(&self) -> Option<&dyn PointerProbe> {
        None
    }

    // ── Input ────────────────────────────────────────────────────────────

    /// This compositor's name when every connection is proven to reach it.
    /// Round trips are then bounded, and a route that finds its own server
    /// (libei, `grim`) is refused instead of tried.
    fn attests_connections(&self) -> Option<&'static str> {
        None
    }

    /// A Wayland connection for capture or pointer input.
    fn connect(&self) -> Result<wayland_client::Connection> {
        Ok(wayland_client::Connection::connect_to_env()?)
    }

    /// Layout point of window-local `(x, y)`; `None` aims at the centre.
    fn aim(&self, _id: u64, _local: Option<(i32, i32)>) -> Outcome<AimedPoint> {
        Outcome::NotApplicable
    }

    /// Whether [`Self::raise_for_pointer`] or the pointer gate focuses the
    /// window a pointer action addresses, so that its id never enters the
    /// generic foreign-toplevel match.
    fn raises_for_pointer(&self) -> bool {
        false
    }

    /// Raise window `id` before virtual-pointer input.
    fn raise_for_pointer(&self, _id: u64) -> Result<()> {
        Ok(())
    }

    /// Admit one pointer action on the current layout. `None` means nothing
    /// is checked again before its later events.
    fn pointer_gate(
        &self,
        _req: Request<'_>,
        _target: PointerTarget,
        _space: Bounds,
        _points: &[AimedPoint],
    ) -> Result<Option<Box<dyn InputGate>>> {
        Ok(None)
    }

    /// Whether input for window `id` goes out only inside [`Self::gated`].
    fn gates_input(&self, _id: u64) -> bool {
        false
    }

    /// The refusal of input for window `id` without its gate.
    fn gate_unavailable(&self, id: u64) -> anyhow::Error {
        super::gate::unbound(id)
    }

    /// Run `body` so that its input reaches window `id` or nothing.
    fn gated(&self, req: Request<'_>, _id: u64, body: &mut Body<'_>) -> Result<()> {
        body(req)
    }

    /// Send keys on the compositor's own keyboard route.
    fn send_keys(
        &self,
        _req: Request<'_>,
        _window: Option<u64>,
        _keys: Keyboard<'_>,
    ) -> Outcome<KeyboardVia> {
        Outcome::NotApplicable
    }

    /// How long typing `keys` keys may take on that route.
    fn typing_budget(&self, _keys: usize) -> Option<Duration> {
        None
    }

    /// Wheel detents for one `by: "page"` of scrolling.
    fn page_detents(&self) -> usize {
        1
    }
}

/// A compositor that shows clients the real pointer and every window it can
/// reach. Points are in layout coordinates.
pub(crate) trait PointerProbe {
    /// The visible windows, the most recently focused first.
    fn windows(&self) -> Result<Vec<WindowInfo>>;
    fn position(&self) -> Result<(f64, f64)>;
    /// Move the pointer without touching a button.
    fn warp(&self, x: f64, y: f64) -> Result<()>;
}

impl Backend {
    /// The adapter behind a route, `None` for X11.
    pub(super) fn compositor(self) -> Option<&'static dyn WaylandCompositor> {
        Some(match self {
            Self::Niri => &super::niri::Adapter,
            Self::Hyprland => &super::hyprland::Adapter,
            Self::Umbriel => &super::umbriel_ipc::Adapter,
            Self::Sway => &super::sway_ipc::Adapter,
            Self::Gnome => &super::shell_helper::Adapter,
            Self::KWin => &super::kwin::Adapter,
            Self::Injected => &super::cua_compositor::Adapter,
            Self::Wlr => &super::foreign_toplevel::Adapter,
            Self::Ext => &super::ext_toplevel::Adapter,
            Self::Portal => &super::portal_screenshot::Adapter,
            Self::X11 => return None,
        })
    }
}

/// Ask the adapters behind `routes` in order. The first answer is final.
pub(super) fn ask<T>(
    routes: &[Backend],
    mut run: impl FnMut(&'static dyn WaylandCompositor) -> Outcome<T>,
) -> Outcome<T> {
    try_routes(routes, |route| {
        route.compositor().map_or(Outcome::NotApplicable, &mut run)
    })
}

/// The route of the compositor whose IPC names this session's windows and
/// lays out its outputs. Its handles never enter a title or app-id match.
pub(super) fn owner_route() -> Option<(Backend, &'static dyn WaylandCompositor)> {
    if !super::is_wayland() {
        return None;
    }
    SESSION_OWNERS
        .into_iter()
        .filter_map(|route| Some((route, route.compositor()?)))
        .find(|(_, compositor)| compositor.detect())
}

pub(super) fn owner() -> Option<&'static dyn WaylandCompositor> {
    owner_route().map(|(_, owner)| owner)
}

/// Pass a one-shot body through an adapter method that takes a [`Body`].
pub(super) fn run_scoped<T>(
    body: impl FnOnce(Request<'_>) -> Result<T>,
    run: impl FnOnce(&mut Body<'_>) -> Result<()>,
) -> Result<T> {
    let mut body = Some(body);
    let mut value = None;
    run(&mut |req| {
        let body = body.take().context("the input body already ran")?;
        value = Some(body(req)?);
        Ok(())
    })?;
    value.context("the compositor adapter did not run the input body")
}

/// How long a lookup of the focused process may take.
pub(super) const FOCUSED_PID_CAP: Duration = Duration::from_millis(500);

/// The focused process on an adapter that reads focus as a `(pid, id)`.
pub(super) fn focused_pid(read: impl FnOnce(Instant) -> Result<Option<(u32, u64)>>) -> Option<u32> {
    let deadline = operation_deadline(FOCUSED_PID_CAP);
    read(deadline).ok().flatten().map(|(pid, _)| pid)
}

/// How long a compositor may take to apply and report a focus change.
pub(super) const FOCUS_CONFIRM_CAP: Duration = Duration::from_millis(500);

/// Focus exact window `target` on the one adapter that can confirm it. The
/// generic wlroots protocol may act only when no dedicated adapter runs the
/// session.
pub(crate) fn focus(req: Request<'_>, target: Window) -> Result<Option<GiveBack>> {
    let mut dedicated = false;
    let outcome = ask(&FOREGROUND_ROUTES, |compositor| {
        match compositor.focus(req, target) {
            Outcome::Done(Focused::NotListed) => {
                dedicated = true;
                Outcome::NotApplicable
            }
            outcome => outcome,
        }
    });
    let outcome = match outcome {
        Outcome::NotApplicable if allow_generic_foreground(super::is_wayland(), dedicated) => {
            ask(&[Backend::Wlr], |wlr| wlr.focus(req, target))
        }
        outcome => outcome,
    };
    match outcome {
        Outcome::Done(Focused::Held(back)) => Ok(back),
        Outcome::Refused(error) => Err(error),
        Outcome::Done(Focused::NotListed) | Outcome::NotApplicable => Err(with_registration_hint(
            format!(
                "foreground_unavailable: no trusted Wayland compositor adapter can confirm exact target window {} for pid {}; no global keyboard input was sent",
                target.id, target.pid
            ),
            registration_hint(),
        )),
    }
}

/// Whether window `id` holds the keyboard, as far as the session can say.
pub(crate) fn holds_keyboard(id: u64) -> Option<bool> {
    owner().map_or(Some(true), |owner| owner.holds_keyboard(id))
}

/// [`WaylandCompositor::focus`] for an adapter whose focus is a `(pid, id)` it
/// can read and set.
pub(super) fn focus_pair(
    req: Request<'_>,
    target: Window,
    read: impl FnOnce(Instant) -> Result<Option<(u32, u64)>>,
    focus: fn(u32, u64, Instant) -> Result<()>,
) -> Outcome<Focused> {
    let target = (target.pid, target.id);
    take_focus(
        (),
        |()| {
            let prior = read(req.deadline(FOCUS_CONFIRM_CAP))?;
            Ok((prior != Some(target)).then_some(prior))
        },
        |(), _| focus(target.0, target.1, req.deadline(FOCUS_CONFIRM_CAP)),
        move |(), prior, cleanup| prior.map_or(Ok(()), |(pid, id)| focus(pid, id, cleanup)),
    )
    .map(Focused::Held)
    .into()
}

/// [`focus_pair`] for a compositor whose IPC lists `windows`.
pub(super) fn focus_in_tree(
    req: Request<'_>,
    target: Window,
    windows: &[super::window_tree::Window],
    read: impl FnOnce(Instant) -> Result<Option<(u32, u64)>>,
    focus: fn(u32, u64, Instant) -> Result<()>,
) -> Outcome<Focused> {
    let Some(seen) = windows.iter().find(|window| window.id == target.id) else {
        return Outcome::Done(Focused::NotListed);
    };
    match identity(&(target.pid, target.id), Some(&(seen.pid, seen.id))) {
        Ok(()) => focus_pair(req, target, read, focus),
        Err(error) => Outcome::Refused(error),
    }
}

/// What the user can change about a refusal of window-bound input.
pub(super) fn registration_hint() -> Option<String> {
    INPUT_GATES
        .into_iter()
        .filter_map(Backend::compositor)
        .find_map(WaylandCompositor::registration_hint)
}

pub(super) fn with_registration_hint(base: String, hint: Option<String>) -> anyhow::Error {
    anyhow::anyhow!(
        "{}",
        crate::kwin_registration::append_hint(&base, hint.as_deref())
    )
}

// ── What tools ask about the session ─────────────────────────────────────

/// The window of `pid` a pid-only keyboard action means, `None` when the
/// session has no compositor that says.
pub(crate) fn window_in_use(pid: u32) -> Option<Option<u64>> {
    match owner()?.window_in_use(pid) {
        Outcome::Done(window) => Some(window),
        _ => None,
    }
}

/// See [`WaylandCompositor::unplaced_refusal`].
pub(crate) fn unplaced_refusal(id: u64) -> Option<anyhow::Error> {
    owner()?.unplaced_refusal(id)
}

/// See [`WaylandCompositor::desktop_frame_refusal`].
pub(crate) fn desktop_frame_refusal(id: u64) -> Option<anyhow::Error> {
    owner()?.desktop_frame_refusal(id)
}

/// The bounds of window `id` as Chromium reports them, `None` when those are
/// its place in the layout.
pub(crate) fn browser_bounds(id: u64) -> Option<[f64; 4]> {
    match owner()?.browser_bounds(id) {
        Outcome::Done(bounds) => Some(bounds.unwrap_or_default()),
        _ => None,
    }
}

/// How long the session's own keyboard route may take to type `keys` keys.
pub(crate) fn typing_budget(keys: usize) -> Option<Duration> {
    owner()?.typing_budget(keys)
}

/// Whether a loaded helper lets the driver activate an exact window.
pub(crate) fn activates_by_helper() -> bool {
    [Backend::KWin, Backend::Gnome]
        .into_iter()
        .filter_map(Backend::compositor)
        .any(|compositor| compositor.activates_by_helper())
}

/// What the health report should say about this session's compositor.
pub(crate) fn health_note() -> Option<String> {
    [Backend::Niri, Backend::KWin]
        .into_iter()
        .filter_map(Backend::compositor)
        .find_map(WaylandCompositor::health_note)
}

/// Wheel detents for one page of scrolling.
pub(crate) fn page_detents() -> usize {
    owner().map_or(1, |owner| owner.page_detents())
}

pub(crate) fn pointer_probe() -> Option<&'static dyn PointerProbe> {
    owner()?.pointer_probe()
}

fn preferred_output_with(
    owner: Option<&dyn WaylandCompositor>,
    sway: Option<&dyn WaylandCompositor>,
) -> Option<String> {
    match owner {
        Some(owner) => owner.preferred_output(),
        None => sway?.preferred_output(),
    }
}

/// Preferred enabled output name from the session's compositor IPC, if any.
pub(crate) fn preferred_output() -> Option<String> {
    if !super::is_wayland() {
        return None;
    }
    preferred_output_with(owner(), Backend::Sway.compositor())
}

/// See [`WaylandCompositor::records_desktop`].
pub(crate) fn records_desktop() -> bool {
    owner().is_some_and(|owner| owner.records_desktop())
}

/// The desktop frame a recording's image shows, `None` where recordings keep
/// the window's own image.
pub(crate) fn recorded_desktop() -> Option<Result<DesktopFrame>> {
    let owner = owner().filter(|owner| owner.records_desktop())?;
    Some(owner.desktop_snapshot().map(|desktop| desktop.frame))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StubCompositor {
        output: Option<&'static str>,
        panic_on_query: bool,
    }

    impl WaylandCompositor for StubCompositor {
        fn detect(&self) -> bool {
            true
        }

        fn preferred_output(&self) -> Option<String> {
            assert!(
                !self.panic_on_query,
                "Sway fallback must not run when a session owner is present"
            );
            self.output.map(str::to_owned)
        }
    }

    #[test]
    fn preferred_output_uses_sway_only_when_no_session_owner_claims_the_session() {
        let sway = StubCompositor {
            output: Some("DP-2"),
            panic_on_query: false,
        };
        assert_eq!(
            preferred_output_with(None, Some(&sway)),
            Some("DP-2".to_owned())
        );

        let guarded_sway = StubCompositor {
            output: Some("DP-2"),
            panic_on_query: true,
        };
        let niri = StubCompositor {
            output: Some("eDP-1"),
            panic_on_query: false,
        };
        assert_eq!(
            preferred_output_with(Some(&niri), Some(&guarded_sway)),
            Some("eDP-1".to_owned())
        );

        let umbriel = StubCompositor {
            output: None,
            panic_on_query: false,
        };
        assert_eq!(
            preferred_output_with(Some(&umbriel), Some(&guarded_sway)),
            None
        );
    }
}
