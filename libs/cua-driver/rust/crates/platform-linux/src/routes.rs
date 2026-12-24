// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The routes this session's desktop takes, per capability. [`LinuxRoutes`]
//! is chosen once from [`desktop`](crate::desktop::desktop) and rebuilt
//! whenever the desktop is reclassified. Each capability is an ordered list
//! of routes; a call tries them in order until one is [`Outcome::Done`] or
//! [`Outcome::Refused`]. Checks that need the running session (niri's
//! attestation, a KWin window id, the GNOME helper) stay in the route body,
//! which reports [`Outcome::NotApplicable`] when they fail.

use std::sync::{Arc, PoisonError, RwLock};

use crate::desktop::{Compositor, Desktop};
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
    fn capture_window_image(&self, xid: u64, pid: Option<u32>) -> anyhow::Result<CapturedImage> {
        self.capture_window_image_with_overlay_report(xid, pid)
            .map(|(image, _)| image)
    }
    /// One window together with how the capture handled the Driver's own
    /// agent-cursor overlay (`None` for routes without an exclusion report).
    fn capture_window_image_with_overlay_report(
        &self,
        xid: u64,
        pid: Option<u32>,
    ) -> anyhow::Result<(
        CapturedImage,
        Option<cursor_overlay::capture_exclusion::AgentOverlayCapture>,
    )>;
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
    /// gamescope's `gamescope_control` screenshot, which holds native
    /// Wayland surfaces too. Applies under `GAMESCOPE_WAYLAND_DISPLAY`; a
    /// failure passes on.
    Gamescope,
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

/// The display capture routes for `desktop`, in the order they are tried.
pub(crate) fn display_routes(desktop: Desktop) -> Vec<DisplayRoute> {
    use DisplayRoute::*;
    // The nested cua-compositor may inherit a gamescope's variable, but its
    // desktop is its own.
    let gamescope = desktop.compositor() != Some(Compositor::Injected);
    let mut routes = Vec::new();
    if gamescope {
        routes.push(Gamescope);
    }
    let Desktop::Wayland(compositor) = desktop else {
        routes.push(X11Root);
        return routes;
    };
    // niri is attested over IPC, which may name a niri started from another
    // compositor's session, so any compositor but the injected one tries it.
    if compositor != Compositor::Injected {
        routes.push(Niri);
    }
    if compositor == Compositor::Hyprland {
        routes.push(HyprlandOutputs);
    }
    routes.extend([
        GnomeHelper,
        KWinWorkspace,
        WlrScreencopy,
        ExtImageCopy,
        Portal,
        X11Root,
    ]);
    routes
}

/// The window capture routes for `desktop`, in the order they are tried.
pub(crate) fn window_routes(desktop: Desktop) -> Vec<WindowRoute> {
    use WindowRoute::*;
    match desktop {
        Desktop::X11 | Desktop::XWayland(_) => vec![X11],
        Desktop::Wayland(Compositor::Hyprland) => vec![KWin, Hyprland],
        Desktop::Wayland(Compositor::Injected) => vec![KWin, CuaCompositor],
        Desktop::Wayland(Compositor::Niri | Compositor::Other) => {
            vec![KWin, Niri, GnomeHelper, ExtToplevel, OutputCrop]
        }
    }
}

/// The keyboard routes for `desktop`, in the order they are tried.
pub(crate) fn keyboard_routes(desktop: Desktop) -> Vec<KeyboardRoute> {
    use KeyboardRoute::*;
    match desktop {
        // `CUA_INJECT_SOCKET` classifies as `Injected` only beside a
        // `WAYLAND_DISPLAY`, so X11 keeps the route, which reads the variable
        // itself.
        Desktop::X11
        | Desktop::XWayland(Compositor::Injected)
        | Desktop::Wayland(Compositor::Injected) => vec![Injected, VirtualKeyboard, Wtype],
        Desktop::XWayland(_) => vec![VirtualKeyboard, Wtype],
        Desktop::Wayland(_) => vec![Niri, VirtualKeyboard, Wtype],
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

/// The desktop pointer routes for `desktop`, in the order they are tried.
/// XWayland takes the X11 route.
pub(crate) fn desktop_pointer_routes(desktop: Desktop) -> Vec<DesktopPointerRoute> {
    use DesktopPointerRoute::*;
    match desktop {
        Desktop::X11 | Desktop::XWayland(_) => vec![X11],
        Desktop::Wayland(_) if cfg!(feature = "portal-input") => {
            vec![Injected, VirtualPointer, Libei]
        }
        Desktop::Wayland(_) => vec![Injected, VirtualPointer],
    }
}

/// The overlay routes for `desktop`, in the order they are tried. XWayland
/// has none: the full-root X11 window would cover the Wayland desktop in
/// black, and the native backends need the Wayland opt-in.
pub(crate) fn overlay_routes(desktop: Desktop) -> Vec<OverlayRoute> {
    use crate::overlay::WaylandOverlayBackend::*;
    match desktop {
        Desktop::X11 => vec![OverlayRoute::X11Owner],
        Desktop::XWayland(_) => Vec::new(),
        Desktop::Wayland(_) => [SemanticShellHelper, LayerShell, LegacyShellHelper]
            .map(OverlayRoute::Wayland)
            .to_vec(),
    }
}

/// The cursor readout routes for `desktop`, in the order they are tried.
/// XWayland reads the pointer through X11.
pub(crate) fn cursor_readout_routes(desktop: Desktop) -> Vec<CursorReadoutRoute> {
    use CursorReadoutRoute::*;
    match desktop {
        Desktop::X11 | Desktop::XWayland(_) => vec![X11],
        Desktop::Wayland(Compositor::Hyprland) => vec![Hyprland],
        Desktop::Wayland(_) => vec![LastSynthetic],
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
    pub(crate) fn new(desktop: Desktop) -> Self {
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

    fn capture_window_image_with_overlay_report(
        &self,
        xid: u64,
        pid: Option<u32>,
    ) -> anyhow::Result<(
        CapturedImage,
        Option<cursor_overlay::capture_exclusion::AgentOverlayCapture>,
    )> {
        first_route("window capture", &self.window_capture, |route| {
            route.run_with_overlay_report(xid, pid)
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

static ROUTES: RwLock<Option<Arc<LinuxRoutes>>> = RwLock::new(None);

/// This session's routes, chosen on first use.
pub(crate) fn routes() -> Arc<LinuxRoutes> {
    let known = ROUTES
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    known.unwrap_or_else(|| rebuild(crate::desktop::desktop()))
}

/// Choose the routes again for a reclassified `desktop`.
pub(crate) fn rebuild(desktop: Desktop) -> Arc<LinuxRoutes> {
    let routes = Arc::new(LinuxRoutes::new(desktop));
    *ROUTES.write().unwrap_or_else(PoisonError::into_inner) = Some(routes.clone());
    routes
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMPOSITORS: [Compositor; 4] = [
        Compositor::Injected,
        Compositor::Hyprland,
        Compositor::Niri,
        Compositor::Other,
    ];

    #[test]
    fn x11_and_xwayland_capture_through_gamescope_then_x11() {
        use DisplayRoute::*;
        let mut desktops = vec![Desktop::X11];
        desktops.extend(COMPOSITORS.map(Desktop::XWayland));
        for desktop in desktops {
            let expected: &[DisplayRoute] = if desktop == Desktop::XWayland(Compositor::Injected) {
                &[X11Root]
            } else {
                &[Gamescope, X11Root]
            };
            assert_eq!(display_routes(desktop), expected, "{desktop:?}");
            assert_eq!(window_routes(desktop), [WindowRoute::X11], "{desktop:?}");
        }
    }

    #[test]
    fn wayland_display_capture_ends_in_the_portal_then_x11() {
        use DisplayRoute::*;
        let tail = [
            GnomeHelper,
            KWinWorkspace,
            WlrScreencopy,
            ExtImageCopy,
            Portal,
            X11Root,
        ];
        let with = |head: &[DisplayRoute]| [head, &tail[..]].concat();
        assert_eq!(display_routes(Desktop::Wayland(Compositor::Injected)), tail);
        assert_eq!(
            display_routes(Desktop::Wayland(Compositor::Hyprland)),
            with(&[Gamescope, Niri, HyprlandOutputs])
        );
        assert_eq!(
            display_routes(Desktop::Wayland(Compositor::Niri)),
            with(&[Gamescope, Niri])
        );
        assert_eq!(
            display_routes(Desktop::Wayland(Compositor::Other)),
            with(&[Gamescope, Niri])
        );
    }

    #[test]
    fn wayland_window_capture_ends_in_a_terminal_compositor_route() {
        use WindowRoute::*;
        assert_eq!(
            window_routes(Desktop::Wayland(Compositor::Injected)),
            [KWin, CuaCompositor]
        );
        assert_eq!(
            window_routes(Desktop::Wayland(Compositor::Hyprland)),
            [KWin, Hyprland]
        );
        for compositor in [Compositor::Niri, Compositor::Other] {
            assert_eq!(
                window_routes(Desktop::Wayland(compositor)),
                [KWin, Niri, GnomeHelper, ExtToplevel, OutputCrop],
                "{compositor:?}"
            );
        }
    }

    #[test]
    fn x11_and_xwayland_point_through_xtest_only() {
        let mut desktops = vec![Desktop::X11];
        desktops.extend(COMPOSITORS.map(Desktop::XWayland));
        for desktop in desktops {
            assert_eq!(
                desktop_pointer_routes(desktop),
                [DesktopPointerRoute::X11],
                "{desktop:?}"
            );
        }
    }

    #[test]
    fn wayland_points_through_the_injector_then_the_virtual_pointer_then_libei() {
        use DesktopPointerRoute::*;
        let expected: &[DesktopPointerRoute] = if cfg!(feature = "portal-input") {
            &[Injected, VirtualPointer, Libei]
        } else {
            &[Injected, VirtualPointer]
        };
        for compositor in COMPOSITORS {
            assert_eq!(
                desktop_pointer_routes(Desktop::Wayland(compositor)),
                expected,
                "{compositor:?}"
            );
        }
    }

    #[test]
    fn keyboard_routes_end_in_wtype_on_every_desktop() {
        use KeyboardRoute::*;
        let table: [(Desktop, &[KeyboardRoute]); 9] = [
            (Desktop::X11, &[Injected, VirtualKeyboard, Wtype]),
            (
                Desktop::XWayland(Compositor::Injected),
                &[Injected, VirtualKeyboard, Wtype],
            ),
            (
                Desktop::XWayland(Compositor::Hyprland),
                &[VirtualKeyboard, Wtype],
            ),
            (
                Desktop::XWayland(Compositor::Niri),
                &[VirtualKeyboard, Wtype],
            ),
            (
                Desktop::XWayland(Compositor::Other),
                &[VirtualKeyboard, Wtype],
            ),
            (
                Desktop::Wayland(Compositor::Injected),
                &[Injected, VirtualKeyboard, Wtype],
            ),
            (
                Desktop::Wayland(Compositor::Hyprland),
                &[Niri, VirtualKeyboard, Wtype],
            ),
            (
                Desktop::Wayland(Compositor::Niri),
                &[Niri, VirtualKeyboard, Wtype],
            ),
            (
                Desktop::Wayland(Compositor::Other),
                &[Niri, VirtualKeyboard, Wtype],
            ),
        ];
        for (desktop, routes) in table {
            assert_eq!(keyboard_routes(desktop), routes, "{desktop:?}");
        }
    }

    #[test]
    fn only_x11_and_native_wayland_draw_an_overlay() {
        use crate::overlay::WaylandOverlayBackend::*;
        assert_eq!(overlay_routes(Desktop::X11), [OverlayRoute::X11Owner]);
        for compositor in COMPOSITORS {
            assert_eq!(
                overlay_routes(Desktop::XWayland(compositor)),
                [],
                "{compositor:?}"
            );
            assert_eq!(
                overlay_routes(Desktop::Wayland(compositor)),
                [SemanticShellHelper, LayerShell, LegacyShellHelper].map(OverlayRoute::Wayland),
                "{compositor:?}"
            );
        }
    }

    #[test]
    fn only_hyprland_reads_the_real_wayland_pointer() {
        use CursorReadoutRoute::*;
        let mut x11 = vec![Desktop::X11];
        x11.extend(COMPOSITORS.map(Desktop::XWayland));
        for desktop in x11 {
            assert_eq!(cursor_readout_routes(desktop), [X11], "{desktop:?}");
        }
        assert_eq!(
            cursor_readout_routes(Desktop::Wayland(Compositor::Hyprland)),
            [Hyprland]
        );
        for compositor in [Compositor::Injected, Compositor::Niri, Compositor::Other] {
            assert_eq!(
                cursor_readout_routes(Desktop::Wayland(compositor)),
                [LastSynthetic],
                "{compositor:?}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reclassifying_the_desktop_rebuilds_its_routes() {
        // The override holds the environment lock, so no other test
        // reclassifies in between, and reclassifies again when dropped.
        let _x11 = crate::test_env::x11_display(":9999999");
        rebuild(Desktop::Wayland(Compositor::Other));
        crate::desktop::reclassify();
        assert_eq!(*routes(), LinuxRoutes::new(Desktop::X11));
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
