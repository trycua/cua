// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The routes this session's desktop takes, per capability. [`LinuxRoutes`]
//! and its attested session are published atomically by the runtime. A
//! refusal is terminal. Only a route which did not dispatch may yield.

use std::sync::Arc;

use crate::session::{Backend, Compositor, LinuxSession};
#[cfg(target_os = "linux")]
use crate::{
    capture::{DisplayFrame, WindowCapture, WindowFrame},
    layout::LayoutSnapshot,
};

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
#[cfg(target_os = "linux")]
pub(crate) trait LinuxCapture {
    fn capture_display(&self, layout: Option<&LayoutSnapshot>) -> anyhow::Result<DisplayFrame>;
    fn capture_window(
        &self,
        request: WindowCapture,
        preview: Option<u32>,
    ) -> anyhow::Result<WindowFrame>;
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
    /// In-process zwp_virtual_keyboard_v1 for mapped physical chords.
    VirtualKeyboard,
    Wtype,
    Libei,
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
        Some(Compositor::KWin) => vec![KWin, ExtToplevel],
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
        Some(_) => {
            let mut routes = Vec::new();
            if session.supports("zwp_virtual_keyboard_manager_v1") {
                routes.extend([VirtualKeyboard, Wtype]);
            }
            if cfg!(feature = "portal-input")
                && session.endpoints.text("CUA_WAYLAND_NEST").is_none()
            {
                routes.push(Libei);
            }
            routes
        }
        None => vec![],
    }
}

/// Desktop-frame entry points to the same dispatcher as window gestures.
/// The returned transport is the sender that acknowledged this action.
#[cfg(target_os = "linux")]
pub(crate) trait LinuxPointer {
    /// `count` presses of `button` at `at`. Only X11 carries `modifiers`: the
    /// callers refuse modified clicks on native Wayland first.
    fn click_desktop(
        &self,
        space: &crate::layout::LayoutSnapshot,
        at: (i32, i32),
        count: usize,
        button: u8,
        modifiers: &[&str],
    ) -> anyhow::Result<cua_driver_core::action_record::ActionTransport>;
    /// Wayland sends `ticks` wheel ticks, X11 `amount` wheel buttons.
    fn scroll_desktop(
        &self,
        space: &crate::layout::LayoutSnapshot,
        at: (i32, i32),
        direction: &str,
        ticks: u32,
        amount: usize,
    ) -> anyhow::Result<cua_driver_core::action_record::ActionTransport>;
    fn drag_desktop(
        &self,
        space: &crate::layout::LayoutSnapshot,
        drag: DesktopDrag<'_>,
    ) -> anyhow::Result<cua_driver_core::action_record::ActionTransport>;
    fn move_cursor_desktop(
        &self,
        space: &crate::layout::LayoutSnapshot,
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
    /// Nested compositor control socket. A move needs the virtual pointer.
    Injected,
    /// Only an attested display advertising zwlr_virtual_pointer_manager_v1.
    VirtualPointer,
    /// libei through its EIS socket or the portal (`portal-input` builds).
    Libei,
    /// XTest on the root window.
    X11,
}

pub(crate) fn desktop_pointer_routes(session: &LinuxSession) -> Vec<DesktopPointerRoute> {
    use DesktopPointerRoute::*;
    let Some(native) = session.native() else {
        return vec![X11];
    };
    if session.unproven().is_some() {
        return Vec::new();
    }
    let mut routes = Vec::new();
    if native == Compositor::Injected {
        routes.push(Injected);
    }
    if session.supports("zwlr_virtual_pointer_manager_v1") {
        routes.push(VirtualPointer);
    }
    if cfg!(feature = "portal-input")
        && !matches!(native, Compositor::Injected | Compositor::Niri)
        && session.endpoints.text("CUA_WAYLAND_NEST").is_none()
    {
        routes.push(Libei);
    }
    routes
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
    pub(crate) display_capture: Vec<DisplayRoute>,
    pub(crate) window_capture: Vec<WindowRoute>,
    pub(crate) keyboard: Vec<KeyboardRoute>,
    pub(crate) desktop_pointer: Vec<DesktopPointerRoute>,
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
    fn capture_display(&self, layout: Option<&LayoutSnapshot>) -> anyhow::Result<DisplayFrame> {
        DisplayFrame::read(&self.display_capture, layout)
    }
    fn capture_window(
        &self,
        request: WindowCapture,
        preview: Option<u32>,
    ) -> anyhow::Result<WindowFrame> {
        request.run(&self.window_capture, preview)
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
    crate::session::runtime().routes.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use Compositor::*;

    const COMPOSITORS: [Compositor; 8] = [
        Injected, Hyprland, Niri, Mutter, KWin, Sway, Umbriel, Generic,
    ];

    /// Keep adapter mechanics behind the session, inventory, layout and
    /// input boundaries. A protocol handle keyed by u32 is not a PID origin.
    #[test]
    fn linux_source_boundaries() {
        use std::path::Path;
        fn scan(base: &Path, dir: &Path) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    scan(base, &path);
                    continue;
                }
                if path.extension().is_none_or(|ext| ext != "rs") {
                    continue;
                }
                let name = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                let source = std::fs::read_to_string(&path).unwrap();
                let code = if name == "routes.rs" {
                    source.split_once("#[cfg(test)]\nmod tests").unwrap().0
                } else {
                    &source
                };
                let compact: String = code
                    .lines()
                    .filter(|line| !line.trim_start().starts_with("//"))
                    .flat_map(str::split_whitespace)
                    .collect();
                let forbid = |pattern: &str| {
                    assert!(
                        !compact.contains(pattern),
                        "{name} crosses a Linux boundary with {pattern}"
                    )
                };
                if name != "session.rs" {
                    forbid("is_session()");
                    for key in [
                        "HYPRLAND_INSTANCE_SIGNATURE",
                        "NIRI_SOCKET",
                        "SWAYSOCK",
                        "UMBRIEL_SOCKET",
                        "CUA_INJECT_SOCKET",
                        "LIBEI_SOCKET",
                        "WAYLAND_DISPLAY",
                        "XDG_CURRENT_DESKTOP",
                        "XDG_SESSION_DESKTOP",
                        "XDG_SESSION_TYPE",
                        "DESKTOP_SESSION",
                        "CUA_DRIVER_RS_ENABLE_WAYLAND",
                        "CUA_WAYLAND_NEST",
                    ] {
                        for read in ["var", "var_os"] {
                            forbid(&format!(r#"{read}("{key}")"#));
                        }
                    }
                }
                if name.starts_with("tools/") || name.starts_with("atspi/") {
                    forbid("wayland::");
                    forbid("usecrate::wayland");
                    forbid("usecrate::{wayland");
                    forbid("activate_window(");
                    forbid("request_activation(");
                }
                if !name.starts_with("x11/") {
                    forbid("translate_coordinates(");
                }
                if name != "input/foreground.rs" {
                    forbid("activate_window(");
                    forbid("request_activation(");
                }
                forbid(r#""wayland_activate""#);
                // Each allowed value type has a non-geometry use. A new
                // process-only coordinate cache must not consume a spare slot.
                let allowed: &[&str] = match name.as_str() {
                    "atspi/native.rs" => &["HeldApp", "HeldApp"],
                    "atspi/native/hit.rs" => &["(Vec<RawObjectRef>,Instant)"],
                    "wayland/overlay.rs" => &["NativeOutput", "(*mutlibc::c_void,usize,i32)"],
                    "wayland/ext_toplevel.rs" => &["PendingRecord", "ToplevelRecord", "String"],
                    "wayland/mod.rs" => &["Toplevel", "ZwlrForeignToplevelHandleV1"],
                    "input/focus_guard/events.rs" => &["(Window,Option<u32>)"],
                    "tools/impl_.rs" => &["Vec<u32>", "Vec<u32>", "Vec<u32>"],
                    _ => &[],
                };
                let mut allowed = allowed.to_vec();
                for map in compact.split("HashMap<u32,").skip(1) {
                    let Some(index) = allowed
                        .iter()
                        .position(|ty| map.starts_with(&format!("{ty}>")))
                    else {
                        panic!("{name} adds a u32-keyed map. Use WindowKey for window state.");
                    };
                    allowed.swap_remove(index);
                }
                let ceiling = match name.as_str() {
                    "tools/impl_.rs" => 4500,
                    "tools/click.rs" => 2000,
                    "tools/get_window_state.rs" => 1400,
                    "wayland/mod.rs" => 4900,
                    _ => usize::MAX,
                };
                assert!(
                    source.lines().count() <= ceiling,
                    "{name} exceeds its {ceiling}-line budget"
                );
            }
        }
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        scan(&root, &root);
    }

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
            assert!(!r
                .desktop_pointer
                .contains(&DesktopPointerRoute::VirtualPointer));
            session
                .protocols
                .insert("zwlr_virtual_pointer_manager_v1".into());
            let with_pointer = LinuxRoutes::new(&session);
            assert!(with_pointer
                .desktop_pointer
                .contains(&DesktopPointerRoute::VirtualPointer));
            if compositor == Niri {
                assert_eq!(
                    with_pointer.desktop_pointer,
                    [DesktopPointerRoute::VirtualPointer]
                );
            }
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
        let before = crate::session::runtime();
        crate::session::reclassify();
        let after = crate::session::runtime();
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
