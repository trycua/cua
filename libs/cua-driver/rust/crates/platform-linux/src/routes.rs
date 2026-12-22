// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The routes this session's desktop takes, per capability. [`LinuxRoutes`]
//! and its attested session are published atomically by the runtime. A
//! refusal is terminal. Only a route which did not dispatch may yield.

use std::sync::Arc;

use crate::session::{Backend, Compositor, LinuxSession};
use cua_driver_core::image_utils::CapturedImage;

/// What one route made of a call.
pub(crate) enum Outcome<T> {
    Done(T),
    /// The route owns this call and refuses it: no later route runs.
    Refused(anyhow::Error),
    /// The route does not serve this call: the next route runs.
    NotApplicable,
}

impl<T> From<anyhow::Result<T>> for Outcome<T> {
    fn from(result: anyhow::Result<T>) -> Self {
        match result {
            Ok(value) => Outcome::Done(value),
            Err(error) => Outcome::Refused(error),
        }
    }
}

/// Run `routes` in order through `run` until one is done or refuses.
pub(crate) fn first_route<R: Copy, T>(
    capability: &str,
    routes: &[R],
    mut run: impl FnMut(R) -> Outcome<T>,
) -> anyhow::Result<T> {
    for &route in routes {
        match run(route) {
            Outcome::Done(value) => return Ok(value),
            Outcome::Refused(error) => return Err(error),
            Outcome::NotApplicable => {}
        }
    }
    anyhow::bail!("no Linux {capability} route applies to this desktop")
}

/// Screen and window capture.
pub(crate) trait LinuxCapture {
    /// The whole desktop as PNG bytes.
    fn capture_display(&self) -> anyhow::Result<Vec<u8>>;
    /// One window. On Wayland, `pid` lets a compositor tie the
    /// capture to the process that owns `xid`.
    fn capture_window_image(&self, xid: u64, pid: Option<u32>) -> anyhow::Result<CapturedImage>;
    fn capture_window(&self, xid: u64, pid: Option<u32>) -> anyhow::Result<Vec<u8>> {
        self.capture_window_image(xid, pid)?.into_png()
    }
}

/// Keyboard input into the focused surface. The caller has already
/// activated `window`, when there is one; without one the keys go to the
/// surface that has focus.
pub(crate) trait LinuxKeyboard {
    /// `text`, already checked to be typable.
    fn type_text(&self, window: Option<u64>, text: &str) -> anyhow::Result<()>;
    fn press_key(&self, window: Option<u64>, key: &str) -> anyhow::Result<()>;
    /// A chord of modifiers and one final key.
    fn hotkey(&self, window: Option<u64>, keys: &[String]) -> anyhow::Result<()>;
}

/// The agent-cursor overlay.
pub(crate) trait LinuxOverlay {
    /// Hand `msg` to this desktop's overlay renderer. Returns whether a
    /// renderer that reports arrivals accepted it.
    fn dispatch(&self, msg: &cursor_overlay::OverlayMsg) -> bool;
}

/// Reading the real pointer position.
pub(crate) trait LinuxCursorReadout {
    /// The pointer position in the desktop frame, or the Wayland stand-in.
    /// An error is the whole message for the caller.
    fn cursor_position(&self) -> anyhow::Result<CursorReadout>;
}

/// What a cursor readout found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CursorReadout {
    /// The compositor reported the real pointer.
    Compositor(i32, i32),
    /// The X server reported the real pointer.
    X11(i32, i32),
    /// Native Wayland lets no client read the real pointer. This is the last
    /// position this process synthesized, in the desktop frame, or `None`
    /// before its first move.
    Unsupported { last_synthetic: Option<(i32, i32)> },
}

/// A display capture route. The bodies are in `wayland/mod.rs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DisplayRoute {
    /// niri's attested wlroots screencopy. Applies once niri is attested;
    /// then terminal.
    Niri,
    /// Hyprland's per-output composite, when it has more than one output.
    HyprlandOutputs,
    /// The opt-in GNOME compositor helper. Terminal when the helper is
    /// available: GNOME's portal can crash Shell on a 0x0 cursor sprite.
    GnomeHelper,
    /// KWin's ScreenShot2, only while `cua-driver kwin-capture` is on. A
    /// failure passes on.
    KWinWorkspace,
    /// zwlr_screencopy_manager_v1, then `grim`.
    WlrScreencopy,
    /// ext-image-copy-capture-v1.
    ExtImageCopy,
    /// xdg-desktop-portal Screenshot. A refusal is terminal; an unreachable
    /// portal passes on.
    Portal,
    /// The X11 root window: ImageMagick `import`, then the composed
    /// top-level windows.
    X11Root,
}

/// A window capture route. The bodies are in `wayland/mod.rs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowRoute {
    /// KWin's per-window capture, for a window KWin listed.
    KWin,
    /// Hyprland's toplevel export. Terminal.
    Hyprland,
    /// A crop of niri's display capture. Applies once niri is attested;
    /// then terminal.
    Niri,
    /// The nested cua-compositor's capture. Terminal.
    CuaCompositor,
    /// A verified GNOME helper's snapshot of the window's own actor.
    /// Terminal when a verified helper is loaded: one below API 9 refuses.
    GnomeHelper,
    /// The compositor's copy of a window listed through
    /// ext-foreign-toplevel-list. Terminal for such a window.
    ExtToplevel,
    /// The display capture cropped to compositor-attested window geometry.
    /// Terminal: it fails closed when the geometry is unproven.
    OutputCrop,
    /// The X11 per-window cascade: MIT-SHM, XGetImage, then `import`.
    X11,
}

/// A keyboard route. The bodies are in `wayland/mod.rs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyboardRoute {
    /// The nested cua-compositor's control socket, for keys and chords sent
    /// to its verified foreground target. Applies only without a window and
    /// while `CUA_INJECT_SOCKET` is set; then terminal.
    Injected,
    /// niri's own keymap. Applies once niri is attested; then terminal.
    Niri,
    /// In-process zwp_virtual_keyboard_v1, chords only. A failure passes on.
    VirtualKeyboard,
    /// `wtype`, then libei on a portal-input build. Terminal.
    Wtype,
}

/// An overlay route. The bodies are in `overlay.rs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OverlayRoute {
    /// The X11 owner thread's full-root override-redirect window. Terminal.
    X11Owner,
    /// One native Wayland backend. Applies only when it is the backend the
    /// session probed once; then terminal.
    Wayland(crate::overlay::WaylandOverlayBackend),
}

/// A cursor readout route. The bodies are in `wayland/mod.rs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CursorReadoutRoute {
    /// Hyprland's pointer over IPC, in the desktop frame. Terminal.
    Hyprland,
    /// [`CursorReadout::Unsupported`]: the last synthesized position.
    /// Terminal.
    LastSynthetic,
    /// XQueryPointer on the root window.
    X11,
}

pub(crate) fn display_routes(session: &LinuxSession) -> Vec<DisplayRoute> {
    use DisplayRoute::*;
    let mut routes = match session.native() {
        None => return vec![X11Root],
        Some(Compositor::Niri) => return vec![Niri],
        Some(Compositor::Hyprland) => vec![HyprlandOutputs],
        Some(Compositor::KWin) => vec![KWinWorkspace],
        Some(Compositor::Mutter) => vec![GnomeHelper],
        Some(
            Compositor::Injected | Compositor::Sway | Compositor::Umbriel | Compositor::Generic,
        ) => vec![],
    };
    routes.extend([WlrScreencopy, ExtImageCopy]);
    // An inherited session bus on a private desktop might expose the host.
    if session.endpoints.text("CUA_WAYLAND_NEST").is_none()
        && session.native() != Some(Compositor::Injected)
    {
        routes.push(Portal);
    }
    routes
}

pub(crate) fn window_routes(session: &LinuxSession) -> Vec<WindowRoute> {
    use WindowRoute::*;
    match session.native() {
        None => vec![X11],
        Some(Compositor::Niri) => vec![Niri],
        Some(Compositor::Hyprland) => vec![Hyprland],
        Some(Compositor::KWin) => vec![KWin],
        Some(Compositor::Mutter) => vec![GnomeHelper, ExtToplevel],
        Some(Compositor::Injected) => vec![CuaCompositor],
        Some(Compositor::Sway | Compositor::Umbriel) => vec![ExtToplevel, OutputCrop],
        Some(Compositor::Generic) => vec![ExtToplevel],
    }
}

pub(crate) fn keyboard_routes(session: &LinuxSession) -> Vec<KeyboardRoute> {
    use KeyboardRoute::*;
    if session.unproven().is_some() {
        return vec![];
    }
    match session.native() {
        Some(Compositor::Injected) => vec![Injected],
        Some(Compositor::Niri) => vec![Niri],
        Some(_) => vec![VirtualKeyboard, Wtype],
        None => vec![],
    }
}

/// Pointer input at desktop-frame points (`scope: "desktop"`). Window-targeted
/// pointer input still chooses its route in each tool.
#[cfg(target_os = "linux")]
pub(crate) trait LinuxPointer {
    /// `count` presses of `button` at `at`. Only X11 carries `modifiers`: the
    /// callers refuse modified clicks on native Wayland first.
    fn click_desktop(
        &self,
        space: &crate::wayland::DesktopInputSpace,
        at: (i32, i32),
        count: usize,
        button: u8,
        modifiers: &[&str],
    ) -> anyhow::Result<()>;
    /// Wayland sends `ticks` wheel ticks, X11 `amount` wheel buttons.
    fn scroll_desktop(
        &self,
        space: &crate::wayland::DesktopInputSpace,
        at: (i32, i32),
        direction: &str,
        ticks: u32,
        amount: usize,
    ) -> anyhow::Result<()>;
    fn drag_desktop(
        &self,
        space: &crate::wayland::DesktopInputSpace,
        drag: DesktopDrag<'_>,
    ) -> anyhow::Result<()>;
    fn move_cursor_desktop(
        &self,
        space: &crate::wayland::DesktopInputSpace,
        at: (i32, i32),
    ) -> anyhow::Result<cua_driver_core::action_record::ActionTransport>;
}

/// One desktop-frame drag.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DesktopDrag<'a> {
    pub from: (i32, i32),
    pub to: (i32, i32),
    pub steps: usize,
    pub duration_ms: u64,
    pub button: u8,
    /// Only X11 carries modifiers, as for [`LinuxPointer::click_desktop`].
    pub modifiers: &'a [&'a str],
}

/// A desktop pointer route. The bodies are in `wayland/mod.rs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DesktopPointerRoute {
    /// The nested cua-compositor's control socket, while `CUA_INJECT_SOCKET`
    /// is set. Clicks and scrolls only; terminal.
    Injected,
    /// zwlr_virtual_pointer_v1. A compositor without it passes on to libei,
    /// except under niri, which refuses.
    VirtualPointer,
    /// libei through its EIS socket or the portal (`portal-input` builds).
    Libei,
    /// XTest on the root window.
    X11,
}

pub(crate) fn desktop_pointer_routes(session: &LinuxSession) -> Vec<DesktopPointerRoute> {
    use DesktopPointerRoute::*;
    match session.native() {
        None => vec![X11],
        Some(_) if session.unproven().is_some() => vec![],
        Some(Compositor::Injected) => vec![Injected, VirtualPointer],
        Some(Compositor::Niri) => vec![VirtualPointer],
        Some(_)
            if cfg!(feature = "portal-input")
                && session.endpoints.text("CUA_WAYLAND_NEST").is_none() =>
        {
            vec![VirtualPointer, Libei]
        }
        Some(_) => vec![VirtualPointer],
    }
}

/// The overlay routes for `desktop`, in the order they are tried. XWayland
/// has none: the full-root X11 window would cover the Wayland desktop in
/// black, and the native backends need the Wayland opt-in.
pub(crate) fn overlay_routes(session: &LinuxSession) -> Vec<OverlayRoute> {
    use crate::overlay::WaylandOverlayBackend::*;
    match session.backend {
        Backend::X11 => vec![OverlayRoute::X11Owner],
        Backend::XWayland => vec![],
        Backend::Wayland if session.compositor == Some(Compositor::Mutter) => {
            [SemanticShellHelper, LayerShell, LegacyShellHelper]
                .map(OverlayRoute::Wayland)
                .to_vec()
        }
        Backend::Wayland => vec![OverlayRoute::Wayland(LayerShell)],
    }
}

pub(crate) fn cursor_readout_routes(session: &LinuxSession) -> Vec<CursorReadoutRoute> {
    use CursorReadoutRoute::*;
    match session.native() {
        None => vec![X11],
        Some(Compositor::Hyprland) => vec![Hyprland],
        Some(_) => vec![LastSynthetic],
    }
}

/// Every capability's routes for one desktop.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LinuxRoutes {
    display_capture: Vec<DisplayRoute>,
    window_capture: Vec<WindowRoute>,
    keyboard: Vec<KeyboardRoute>,
    desktop_pointer: Vec<DesktopPointerRoute>,
    overlay: Vec<OverlayRoute>,
    cursor_readout: Vec<CursorReadoutRoute>,
}

impl LinuxRoutes {
    pub(crate) fn new(desktop: &LinuxSession) -> Self {
        Self {
            display_capture: display_routes(desktop),
            window_capture: window_routes(desktop),
            keyboard: keyboard_routes(desktop),
            desktop_pointer: desktop_pointer_routes(desktop),
            overlay: overlay_routes(desktop),
            cursor_readout: cursor_readout_routes(desktop),
        }
    }
}

#[cfg(target_os = "linux")]
impl LinuxCapture for LinuxRoutes {
    fn capture_display(&self) -> anyhow::Result<Vec<u8>> {
        first_route("display capture", &self.display_capture, DisplayRoute::run)
    }

    fn capture_window_image(&self, xid: u64, pid: Option<u32>) -> anyhow::Result<CapturedImage> {
        first_route("window capture", &self.window_capture, |route| {
            route.run(xid, pid)
        })
    }
}

#[cfg(target_os = "linux")]
impl LinuxKeyboard for LinuxRoutes {
    fn type_text(&self, window: Option<u64>, text: &str) -> anyhow::Result<()> {
        first_route("keyboard", &self.keyboard, |route| {
            route.type_text(window, text)
        })
    }

    fn press_key(&self, window: Option<u64>, key: &str) -> anyhow::Result<()> {
        first_route("keyboard", &self.keyboard, |route| {
            route.press_key(window, key)
        })
    }

    fn hotkey(&self, window: Option<u64>, keys: &[String]) -> anyhow::Result<()> {
        first_route("keyboard", &self.keyboard, |route| {
            route.hotkey(window, keys)
        })
    }
}

#[cfg(target_os = "linux")]
impl LinuxPointer for LinuxRoutes {
    fn click_desktop(
        &self,
        space: &crate::wayland::DesktopInputSpace,
        at: (i32, i32),
        count: usize,
        button: u8,
        modifiers: &[&str],
    ) -> anyhow::Result<()> {
        first_route("desktop pointer", &self.desktop_pointer, |route| {
            route.click(space, at, count, button, modifiers)
        })
    }

    fn scroll_desktop(
        &self,
        space: &crate::wayland::DesktopInputSpace,
        at: (i32, i32),
        direction: &str,
        ticks: u32,
        amount: usize,
    ) -> anyhow::Result<()> {
        first_route("desktop pointer", &self.desktop_pointer, |route| {
            route.scroll(space, at, direction, ticks, amount)
        })
    }

    fn drag_desktop(
        &self,
        space: &crate::wayland::DesktopInputSpace,
        drag: DesktopDrag<'_>,
    ) -> anyhow::Result<()> {
        first_route("desktop pointer", &self.desktop_pointer, |route| {
            route.drag(space, drag)
        })
    }

    fn move_cursor_desktop(
        &self,
        space: &crate::wayland::DesktopInputSpace,
        at: (i32, i32),
    ) -> anyhow::Result<cua_driver_core::action_record::ActionTransport> {
        first_route("desktop pointer", &self.desktop_pointer, |route| {
            route.move_cursor(space, at)
        })
    }
}

impl LinuxOverlay for LinuxRoutes {
    fn dispatch(&self, msg: &cursor_overlay::OverlayMsg) -> bool {
        first_route("overlay", &self.overlay, |route| route.run(msg)).unwrap_or(false)
    }
}

#[cfg(target_os = "linux")]
impl LinuxCursorReadout for LinuxRoutes {
    fn cursor_position(&self) -> anyhow::Result<CursorReadout> {
        first_route(
            "cursor readout",
            &self.cursor_readout,
            CursorReadoutRoute::read,
        )
    }
}

pub(crate) fn routes() -> Arc<LinuxRoutes> {
    crate::runtime::current().routes.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use Compositor::*;

    const COMPOSITORS: [Compositor; 8] = [
        Injected, Hyprland, Niri, Mutter, KWin, Sway, Umbriel, Generic,
    ];

    #[test]
    fn every_x_backend_uses_only_x_resources() {
        for backend in [Backend::X11, Backend::XWayland] {
            for compositor in COMPOSITORS {
                let r = LinuxRoutes::new(&LinuxSession::fixture(backend, compositor));
                assert_eq!(r.display_capture, [DisplayRoute::X11Root]);
                assert_eq!(r.window_capture, [WindowRoute::X11]);
                assert_eq!(r.desktop_pointer, [DesktopPointerRoute::X11]);
                assert_eq!(r.cursor_readout, [CursorReadoutRoute::X11]);
                assert_eq!(r.overlay.is_empty(), backend == Backend::XWayland);
            }
        }
    }

    #[test]
    fn native_routes_only_name_the_attested_compositor_and_never_fall_back_to_x() {
        for compositor in COMPOSITORS {
            let mut session = LinuxSession::fixture(Backend::Wayland, compositor);
            let r = LinuxRoutes::new(&session);
            assert!(!r.display_capture.contains(&DisplayRoute::X11Root));
            assert!(!r.window_capture.contains(&WindowRoute::X11));
            assert_eq!(
                r.window_capture.contains(&WindowRoute::Hyprland),
                compositor == Hyprland
            );
            assert_eq!(
                r.window_capture.contains(&WindowRoute::Niri),
                compositor == Niri
            );
            assert_eq!(
                r.window_capture.contains(&WindowRoute::KWin),
                compositor == KWin
            );
            assert_eq!(
                r.display_capture.contains(&DisplayRoute::GnomeHelper),
                compositor == Mutter
            );
            assert_eq!(
                r.cursor_readout.contains(&CursorReadoutRoute::Hyprland),
                compositor == Hyprland
            );
            assert_eq!(
                r.keyboard.contains(&KeyboardRoute::Niri),
                compositor == Niri
            );
            assert_eq!(
                r.desktop_pointer.contains(&DesktopPointerRoute::Injected),
                compositor == Injected
            );
            assert_eq!(
                r.desktop_pointer.contains(&DesktopPointerRoute::Libei),
                cfg!(feature = "portal-input") && !matches!(compositor, Injected | Niri)
            );
            session.attestation = crate::session::Attestation::Unproven {
                claimed: Some(compositor),
                reason: "bad peer",
            };
            assert!(keyboard_routes(&session).is_empty());
            assert!(desktop_pointer_routes(&session).is_empty());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reclassification_replaces_the_entire_runtime() {
        let _x11 = crate::test_env::x11_display(":9999999");
        let before = crate::runtime::current();
        crate::runtime::reclassify();
        let after = crate::runtime::current();
        assert!(after.session.generation > before.session.generation);
        assert!(!Arc::ptr_eq(&before.routes, &after.routes));
        assert_eq!(after.routes.display_capture, [DisplayRoute::X11Root]);
    }

    #[test]
    fn the_first_route_that_is_done_or_refuses_ends_the_call() {
        let mut tried = Vec::new();
        let mut run = |route: u8| {
            tried.push(route);
            match route {
                0 => Outcome::NotApplicable,
                1 => Outcome::Done("done"),
                _ => Outcome::Refused(anyhow::anyhow!("refused")),
            }
        };
        assert_eq!(first_route("test", &[0, 1, 2], &mut run).unwrap(), "done");
        assert_eq!(
            first_route("test", &[0, 2, 1], &mut run)
                .unwrap_err()
                .to_string(),
            "refused"
        );
        assert_eq!(
            first_route("test", &[0, 0], &mut run)
                .unwrap_err()
                .to_string(),
            "no Linux test route applies to this desktop"
        );
        assert_eq!(tried, [0, 1, 0, 2, 0, 0]);
    }
}
