// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Select a capability on the observed desktop. A refusal is terminal.
//! Only an inapplicable route can fall through to another backend.

#[cfg(target_os = "linux")]
use crate::capture::DisplayCoverage;
use crate::desktop::{Compositor, Desktop};
#[cfg(target_os = "linux")]
use cua_driver_core::image_utils::CapturedImage;

/// What one route made of a call.
pub(crate) enum Outcome<T> {
    Done(T),
    /// The route owns this call and refuses it: no later route runs.
    Refused(anyhow::Error),
    /// The route does not serve this call: the next route runs.
    NotApplicable,
}

impl<T> Outcome<T> {
    /// An unavailable adapter can pass. A failed request on an adapter
    /// that owns the target must keep its original error.
    pub(crate) fn optional(result: anyhow::Result<Option<T>>) -> Self {
        result.transpose().map_or(Self::NotApplicable, Self::from)
    }

    /// `run` when the route `applies` to this session, whose answer is final.
    #[cfg(target_os = "linux")]
    pub(crate) fn when(applies: bool, run: impl FnOnce() -> anyhow::Result<T>) -> Self {
        if applies {
            run().into()
        } else {
            Self::NotApplicable
        }
    }

    pub(crate) fn map<U>(self, f: impl FnOnce(T) -> U) -> Outcome<U> {
        match self {
            Self::Done(value) => Outcome::Done(f(value)),
            Self::Refused(error) => Outcome::Refused(error),
            Self::NotApplicable => Outcome::NotApplicable,
        }
    }

    /// The outcome of the last route: a call no route serves is refused.
    pub(crate) fn unwrap_or_refuse(
        self,
        refusal: impl FnOnce() -> anyhow::Error,
    ) -> anyhow::Result<T> {
        match self {
            Self::Done(value) => Ok(value),
            Self::Refused(error) => Err(error),
            Self::NotApplicable => Err(refusal()),
        }
    }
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
pub(crate) fn try_routes<'a, R: Copy + 'a, T>(
    routes: impl IntoIterator<Item = &'a R>,
    mut run: impl FnMut(R) -> Outcome<T>,
) -> Outcome<T> {
    for &route in routes {
        match run(route) {
            Outcome::NotApplicable => {}
            answered => return answered,
        }
    }
    Outcome::NotApplicable
}

/// [`try_routes`] for a call some route has to serve.
pub(crate) fn first_route<'a, R: Copy + 'a, T>(
    capability: &str,
    routes: impl IntoIterator<Item = &'a R>,
    run: impl FnMut(R) -> Outcome<T>,
) -> anyhow::Result<T> {
    try_routes(routes, run)
        .unwrap_or_refuse(|| anyhow::anyhow!("no Linux {capability} route applies to this desktop"))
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

/// Compositor and protocol adapters shared by enumeration and capture.
/// Selection order is operation-specific. A portal denial, for example,
/// is final, while an absent portal permits the X11 display fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Backend {
    Niri,
    Hyprland,
    Umbriel,
    Sway,
    Gnome,
    KWin,
    Injected,
    /// zwlr_screencopy for outputs, verified IPC geometry for a crop.
    Wlr,
    /// ext-foreign-toplevel-list and ext-image-copy-capture.
    Ext,
    Portal,
    X11,
}

/// The compositors whose own IPC names windows and lays out the desktop. At
/// most one serves a session, and its answer is final. A niri session can
/// inherit a Hyprland environment, so niri is asked first.
pub(crate) const SESSION_OWNERS: [Backend; 3] =
    [Backend::Niri, Backend::Hyprland, Backend::Umbriel];

/// Window enumeration on native Wayland. Sway's container ids take
/// precedence over connection-local foreign-toplevel handles.
pub(crate) const LISTING_ROUTES: [Backend; 8] = {
    use Backend::*;
    [Niri, Hyprland, Umbriel, Gnome, KWin, Sway, Ext, Wlr]
};

/// Activation before focus-bound input. A KWin handle is recognised by the
/// handle itself. The Shell helper is last: it may hold ids that a wlroots
/// session's title match also reaches.
pub(crate) const ACTIVATION_ROUTES: [Backend; 7] = {
    use Backend::*;
    [KWin, Niri, Hyprland, Umbriel, Injected, Wlr, Gnome]
};

/// Foreground transactions with a confirmed target. Hyprland and the nested
/// compositor have none; they are asked so that the generic protocol never
/// acts in their session.
pub(crate) const FOREGROUND_ROUTES: [Backend; 7] = {
    use Backend::*;
    [Niri, Sway, Umbriel, KWin, Gnome, Hyprland, Injected]
};

/// The owning process of a window, and of the keyboard, without AT-SPI.
pub(crate) const WINDOW_PID_ROUTES: [Backend; 6] = {
    use Backend::*;
    [Niri, Hyprland, Umbriel, Sway, Gnome, KWin]
};

/// Compositors that scale a window's pixels down themselves.
pub(crate) const PREVIEW_ROUTES: [Backend; 1] = [Backend::Gnome];

/// Compositors that bind input to one window with an armed gate.
pub(crate) const INPUT_GATES: [Backend; 1] = [Backend::KWin];

/// Whether the generic foreign-toplevel protocol may run a foreground
/// transaction: on native Wayland, when no dedicated adapter runs the
/// session and could name the target itself.
pub(crate) fn allow_generic_foreground(wayland: bool, dedicated: bool) -> bool {
    wayland && !dedicated
}

/// A keyboard route. The bodies are in `wayland/keyboard_route.rs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyboardRoute {
    /// The compositor's own route. The nested cua-compositor's control
    /// socket takes keys for its verified foreground target, so only without
    /// a window; niri types with its own keymap once attested. Terminal once
    /// it applies.
    Compositor(Backend),
    /// In-process zwp_virtual_keyboard_v1, chords only. A failure passes on.
    VirtualKeyboard,
    /// `wtype`, then libei on a portal-input build. Terminal.
    Wtype,
}

/// A cursor readout route. The bodies are in `wayland/pointer.rs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CursorReadoutRoute {
    /// The compositor's own pointer, in the desktop frame. Terminal.
    Compositor(Backend),
    /// [`CursorReadout::Unsupported`]: the last synthesized position.
    /// Terminal.
    LastSynthetic,
    /// XQueryPointer on the root window.
    X11,
}

/// The display capture routes for `desktop`, in the order they are tried.
fn display_routes(desktop: Desktop) -> impl Iterator<Item = &'static Backend> {
    use Backend::*;
    // A niri session can inherit a Hyprland environment. Check it first.
    [Niri, Hyprland, Gnome, KWin, Wlr, Ext, Portal, X11]
        .iter()
        .filter(move |&&route| match desktop {
            Desktop::X11 | Desktop::XWayland(_) => route == X11,
            Desktop::Wayland(compositor) => match route {
                Niri => compositor != Compositor::Injected,
                Hyprland => compositor == Compositor::Hyprland,
                _ => true,
            },
        })
}

/// The window capture routes for `desktop`, in the order they are tried.
pub(crate) fn window_routes(desktop: Desktop) -> &'static [Backend] {
    use Backend::*;
    match desktop {
        Desktop::X11 | Desktop::XWayland(_) => &[X11],
        Desktop::Wayland(Compositor::Hyprland) => &[KWin, Hyprland],
        Desktop::Wayland(Compositor::Injected) => &[KWin, Injected],
        Desktop::Wayland(Compositor::Niri | Compositor::Other) => {
            &[KWin, Niri, Gnome, Ext, Umbriel, Wlr]
        }
    }
}

/// The keyboard routes for `desktop`, in the order they are tried.
pub(crate) fn keyboard_routes(desktop: Desktop) -> &'static [KeyboardRoute] {
    use KeyboardRoute::{VirtualKeyboard, Wtype};
    match desktop {
        // `CUA_INJECT_SOCKET` classifies as `Injected` only beside a
        // `WAYLAND_DISPLAY`, so X11 keeps the route, which reads the variable
        // itself.
        Desktop::X11
        | Desktop::XWayland(Compositor::Injected)
        | Desktop::Wayland(Compositor::Injected) => &[
            KeyboardRoute::Compositor(Backend::Injected),
            VirtualKeyboard,
            Wtype,
        ],
        Desktop::XWayland(_) => &[VirtualKeyboard, Wtype],
        Desktop::Wayland(_) => &[
            KeyboardRoute::Compositor(Backend::Niri),
            VirtualKeyboard,
            Wtype,
        ],
    }
}

/// One desktop-frame drag.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DesktopDrag<'a> {
    pub from: (i32, i32),
    pub to: (i32, i32),
    pub steps: usize,
    pub duration_ms: u64,
    pub button: u8,
    /// Only X11 carries modifiers.
    pub modifiers: &'a [&'a str],
}

/// A desktop pointer route. The bodies are in `wayland/pointer.rs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DesktopPointerRoute {
    /// The nested cua-compositor's control socket, while `CUA_INJECT_SOCKET`
    /// is set. Clicks and scrolls only; terminal.
    Injected,
    /// zwlr_virtual_pointer_v1. A compositor without it passes on to libei,
    /// except under niri, which refuses.
    VirtualPointer,
    /// libei through its EIS socket or the portal (`portal-input` builds).
    #[cfg(feature = "portal-input")]
    Libei,
    /// XTest on the root window.
    X11,
}

/// The desktop pointer routes for `desktop`, in the order they are tried.
/// XWayland takes the X11 route.
pub(crate) fn desktop_pointer_routes(desktop: Desktop) -> &'static [DesktopPointerRoute] {
    use DesktopPointerRoute::*;
    match desktop {
        Desktop::X11 | Desktop::XWayland(_) => &[X11],
        Desktop::Wayland(_) => &[
            Injected,
            VirtualPointer,
            #[cfg(feature = "portal-input")]
            Libei,
        ],
    }
}

/// XWayland can still query the root pointer through X11.
fn cursor_readout_route(desktop: Desktop) -> CursorReadoutRoute {
    use CursorReadoutRoute::*;
    match desktop {
        Desktop::X11 | Desktop::XWayland(_) => X11,
        Desktop::Wayland(crate::desktop::Compositor::Hyprland) => Compositor(Backend::Hyprland),
        Desktop::Wayland(_) => LastSynthetic,
    }
}

#[cfg(target_os = "linux")]
impl Desktop {
    pub(crate) fn capture_display(self) -> anyhow::Result<(CapturedImage, DisplayCoverage)> {
        first_route(
            "display capture",
            display_routes(self),
            Backend::capture_display,
        )
    }

    pub(crate) fn capture_window(
        self,
        xid: u64,
        pid: Option<u32>,
    ) -> anyhow::Result<CapturedImage> {
        self.capture_window_image_with_overlay_report(xid, pid)
            .map(|(image, _)| image)
    }

    pub(crate) fn capture_window_image_with_overlay_report(
        self,
        xid: u64,
        pid: Option<u32>,
    ) -> anyhow::Result<(
        CapturedImage,
        Option<cursor_overlay::capture_exclusion::AgentOverlayCapture>,
    )> {
        first_route("window capture", window_routes(self), |route| {
            route.capture_window(xid, pid)
        })
    }
}

#[cfg(target_os = "linux")]
impl Desktop {
    pub(crate) fn click_desktop(
        self,
        req: crate::input::Request<'_>,
        space: &crate::wayland::DesktopInputSpace,
        at: (i32, i32),
        count: usize,
        button: u8,
        modifiers: &[&str],
    ) -> anyhow::Result<()> {
        first_route("desktop pointer", desktop_pointer_routes(self), |route| {
            route.click(req, space, at, count, button, modifiers)
        })
    }

    pub(crate) fn scroll_desktop(
        self,
        req: crate::input::Request<'_>,
        space: &crate::wayland::DesktopInputSpace,
        at: (i32, i32),
        direction: &str,
        ticks: u32,
        amount: usize,
    ) -> anyhow::Result<()> {
        first_route("desktop pointer", desktop_pointer_routes(self), |route| {
            route.scroll(req, space, at, direction, ticks, amount)
        })
    }

    pub(crate) fn drag_desktop(
        self,
        req: crate::input::Request<'_>,
        space: &crate::wayland::DesktopInputSpace,
        drag: DesktopDrag<'_>,
    ) -> anyhow::Result<()> {
        first_route("desktop pointer", desktop_pointer_routes(self), |route| {
            route.drag(req, space, drag)
        })
    }

    pub(crate) fn move_cursor_desktop(
        self,
        req: crate::input::Request<'_>,
        space: &crate::wayland::DesktopInputSpace,
        at: (i32, i32),
    ) -> anyhow::Result<cua_driver_core::action_record::ActionTransport> {
        first_route("desktop pointer", desktop_pointer_routes(self), |route| {
            route.move_cursor(req, space, at)
        })
    }
}

#[cfg(target_os = "linux")]
impl Desktop {
    pub(crate) fn cursor_position(self) -> anyhow::Result<CursorReadout> {
        cursor_readout_route(self).read()
    }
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

    fn display_order(desktop: Desktop) -> Vec<Backend> {
        display_routes(desktop).copied().collect()
    }

    #[test]
    fn x11_and_xwayland_capture_through_x11_only() {
        let mut desktops = vec![Desktop::X11];
        desktops.extend(COMPOSITORS.map(Desktop::XWayland));
        for desktop in desktops {
            assert_eq!(display_order(desktop), [Backend::X11], "{desktop:?}");
            assert_eq!(window_routes(desktop), [Backend::X11], "{desktop:?}");
        }
    }

    #[test]
    fn wayland_display_capture_ends_in_the_portal_then_x11() {
        use Backend::*;
        let tail = [Gnome, KWin, Wlr, Ext, Portal, X11];
        let with = |head: &[Backend]| [head, &tail[..]].concat();
        assert_eq!(display_order(Desktop::Wayland(Compositor::Injected)), tail);
        assert_eq!(
            display_order(Desktop::Wayland(Compositor::Hyprland)),
            with(&[Niri, Hyprland])
        );
        assert_eq!(
            display_order(Desktop::Wayland(Compositor::Niri)),
            with(&[Niri])
        );
        assert_eq!(
            display_order(Desktop::Wayland(Compositor::Other)),
            with(&[Niri])
        );
    }

    #[test]
    fn wayland_window_capture_ends_in_a_terminal_compositor_route() {
        use Backend::*;
        assert_eq!(
            window_routes(Desktop::Wayland(Compositor::Injected)),
            [KWin, Injected]
        );
        assert_eq!(
            window_routes(Desktop::Wayland(Compositor::Hyprland)),
            [KWin, Hyprland]
        );
        for compositor in [Compositor::Niri, Compositor::Other] {
            assert_eq!(
                window_routes(Desktop::Wayland(compositor)),
                [KWin, Niri, Gnome, Ext, Umbriel, Wlr],
                "{compositor:?}"
            );
        }
    }

    #[test]
    fn session_tables_ask_every_dedicated_adapter_before_the_generic_protocol() {
        use Backend::*;
        assert_eq!(SESSION_OWNERS, [Niri, Hyprland, Umbriel]);
        assert_eq!(
            LISTING_ROUTES,
            [Niri, Hyprland, Umbriel, Gnome, KWin, Sway, Ext, Wlr]
        );
        assert_eq!(
            ACTIVATION_ROUTES,
            [KWin, Niri, Hyprland, Umbriel, Injected, Wlr, Gnome]
        );
        // The generic protocol runs a foreground transaction only once none
        // of these runs the session, so it is no entry of its own.
        for dedicated in [Niri, Sway, Umbriel, KWin, Gnome, Hyprland, Injected] {
            assert!(FOREGROUND_ROUTES.contains(&dedicated), "{dedicated:?}");
        }
        assert!(!FOREGROUND_ROUTES.contains(&Wlr));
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
        let expected: &[DesktopPointerRoute] = &[
            Injected,
            VirtualPointer,
            #[cfg(feature = "portal-input")]
            Libei,
        ];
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
        use KeyboardRoute::{VirtualKeyboard, Wtype};
        const INJECTED: KeyboardRoute = KeyboardRoute::Compositor(Backend::Injected);
        const NIRI: KeyboardRoute = KeyboardRoute::Compositor(Backend::Niri);
        let table: [(Desktop, &[KeyboardRoute]); 9] = [
            (Desktop::X11, &[INJECTED, VirtualKeyboard, Wtype]),
            (
                Desktop::XWayland(Compositor::Injected),
                &[INJECTED, VirtualKeyboard, Wtype],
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
                &[INJECTED, VirtualKeyboard, Wtype],
            ),
            (
                Desktop::Wayland(Compositor::Hyprland),
                &[NIRI, VirtualKeyboard, Wtype],
            ),
            (
                Desktop::Wayland(Compositor::Niri),
                &[NIRI, VirtualKeyboard, Wtype],
            ),
            (
                Desktop::Wayland(Compositor::Other),
                &[NIRI, VirtualKeyboard, Wtype],
            ),
        ];
        for (desktop, routes) in table {
            assert_eq!(keyboard_routes(desktop), routes, "{desktop:?}");
        }
    }

    #[test]
    fn xwayland_never_queues_an_overlay() {
        for compositor in COMPOSITORS {
            assert!(!Desktop::XWayland(compositor).dispatch(cursor_overlay::OverlayMsg::Wake));
        }
    }

    #[test]
    fn only_hyprland_reads_the_real_wayland_pointer() {
        use CursorReadoutRoute::{LastSynthetic, X11};
        let mut x11 = vec![Desktop::X11];
        x11.extend(COMPOSITORS.map(Desktop::XWayland));
        for desktop in x11 {
            assert_eq!(cursor_readout_route(desktop), X11, "{desktop:?}");
        }
        assert_eq!(
            cursor_readout_route(Desktop::Wayland(Compositor::Hyprland)),
            CursorReadoutRoute::Compositor(Backend::Hyprland)
        );
        for compositor in [Compositor::Injected, Compositor::Niri, Compositor::Other] {
            assert_eq!(
                cursor_readout_route(Desktop::Wayland(compositor)),
                LastSynthetic,
                "{compositor:?}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn routes_use_the_current_desktop_after_reclassification() {
        let _x11 = crate::test_env::x11_display(":9999999");
        assert_eq!(display_order(crate::desktop::reclassify()), [Backend::X11]);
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
