// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Passive Linux capability observations shared by diagnostics and tools.

use async_trait::async_trait;
use cua_driver_contract::{CapabilityReport, OperationStatus};
#[cfg(target_os = "linux")]
use cua_driver_contract::{HelperStatus, SessionSummary};
use cua_driver_core::health_report::{
    CheckData, CheckEntry, HealthCheckProvider, NAME_AX_CAPABILITY, NAME_BINARY_VERSION,
    NAME_BUNDLE_IDENTITY, NAME_PLATFORM_SUPPORTED, NAME_SCREEN_CAPTURE_CAPABILITY,
    NAME_SESSION_ACTIVE, NAME_TCC_ACCESSIBILITY, NAME_TCC_SCREEN_RECORDING,
};

pub const NAME_WAYLAND_BACKEND: &str = "wayland_backend";

/// Linux canonical check names — same Swift-PR contract, with TCC /
/// bundle entries surfaced as `skip("not applicable on Linux")`. The
/// full set of entries always appears so cross-platform consumers see
/// a complete check map.
pub const LINUX_CHECK_NAMES: &[&str] = &[
    NAME_BINARY_VERSION,
    NAME_PLATFORM_SUPPORTED,
    NAME_SESSION_ACTIVE,
    NAME_BUNDLE_IDENTITY,
    NAME_TCC_ACCESSIBILITY,
    NAME_TCC_SCREEN_RECORDING,
    NAME_AX_CAPABILITY,
    NAME_SCREEN_CAPTURE_CAPABILITY,
    NAME_WAYLAND_BACKEND,
];

pub struct LinuxHealthProvider;

pub(crate) fn check_platform_supported() -> CheckEntry {
    let arch = arch_label();
    let os_version = os_release_pretty_name().unwrap_or_else(|| "Linux".to_owned());
    CheckEntry::pass(NAME_PLATFORM_SUPPORTED, format!("{os_version} ({arch})")).with_data(
        CheckData {
            os_version: Some(os_version),
            architecture: Some(arch.to_owned()),
            ..Default::default()
        },
    )
}

fn os_release_pretty_name() -> Option<String> {
    let s = std::fs::read_to_string("/etc/os-release").ok()?;
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix("PRETTY_NAME=") {
            let v = rest.trim_matches('"').to_owned();
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

fn arch_label() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        other => other,
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

// Typed availability is converted to the open wire vocabulary at one point.
// "Available" refers to a route, never permission to act on a specific window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Availability {
    Available(&'static str),
    Limited(&'static str, &'static str, &'static str),
    Consent(&'static str),
    Unavailable(&'static str, &'static str),
    Untested(&'static str),
}

impl Availability {
    fn operation(self, operation: &str) -> OperationStatus {
        use Availability::*;
        let (state, provider, reason, remedy) = match self {
            Available(p) => ("available", Some(p), None, None),
            Limited(p, r, h) => ("limited", Some(p), Some(r), Some(h)),
            Consent(p) => (
                "consent_required",
                Some(p),
                Some("consent_required"),
                Some("Approve the portal request when using this operation."),
            ),
            Unavailable(r, h) => ("unavailable", None, Some(r), Some(h)),
            Untested(p) => ("untested", Some(p), None, None),
        };
        OperationStatus {
            operation: operation.into(),
            state: state.into(),
            provider: provider.map(str::to_owned),
            reason: reason.map(str::to_owned),
            remedy: remedy.map(str::to_owned),
        }
    }
}

pub(crate) const START_ATSPI_BUS_HINT: &str =
    "Enable desktop accessibility or start at-spi-bus-launcher in this session.";
const NO_X11: &str = "Start the driver in the graphical session with access to the X display.";
const OPT_IN: &str = "Set CUA_DRIVER_RS_ENABLE_WAYLAND=1 in the driver environment and restart it.";
const REFRESH: &str = "Refresh the desktop session and list the windows again.";
const NATIVE_HELPER: &str = "Check the compositor helper and its protocol version.";
const INPUT: &str = "Check the compositor input protocol, helper and Remote Desktop portal.";
const CROP: &str = "Keep the target unobscured on one output with matching scale.";

#[cfg(target_os = "linux")]
mod passive {
    use super::*;
    use crate::{
        interaction::{Gesture, Planned, WindowInputRoute},
        inventory::{self, manage::WindowManageRoute, Provider},
        routes::{DesktopPointerRoute, DisplayRoute, KeyboardRoute, LinuxRoutes, WindowRoute},
        session::{self, Attestation, Backend, Compositor, LinuxSession, Proof},
        wayland::{self, kwin_access, kwin_helper, shell_helper},
    };
    use cua_driver_core::delivery::DeliveryMode;
    use std::time::{Duration, Instant};
    use Availability::*;

    #[derive(Debug, Default, Clone, Copy)]
    enum Root {
        #[default]
        Unreachable,
        Readable,
        CompositeOnly,
    }

    #[derive(Default)]
    struct Facts {
        root: Root,
        inventory: Option<Provider>,
        partial: bool,
        empty: bool,
        atspi: bool,
        ffmpeg: bool,
        wtype: bool,
        grim: bool,
        isolated: bool,
        portal: Option<wayland::portal::Interfaces>,
        xtest: bool,
        libei: bool,
        winrects: Option<Option<u32>>,
        kwin: Option<kwin_access::Status>,
        kwin_protocol: Option<u32>,
        kwin_installed: Option<bool>,
    }

    // This uses the dispatch resolver, including the direct address. It
    // neither registers the focus tracker nor reads accessible content.
    pub(crate) fn atspi_available() -> bool {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return false;
        };
        rt.block_on(async {
            matches!(
                tokio::time::timeout(
                    Duration::from_secs(2),
                    crate::atspi::native::connect_accessibility_bus()
                )
                .await,
                Ok(Ok(_))
            )
        })
    }

    fn ffmpeg_available() -> bool {
        let Some(path) = session::executable("ffmpeg") else {
            return false;
        };
        wayland::command::read_command(
            std::process::Command::new(path).arg("-version"),
            Instant::now() + Duration::from_secs(2),
            64 * 1024,
        )
        .is_ok_and(|bytes| bytes.starts_with(b"ffmpeg version"))
    }

    impl Facts {
        fn read(session: &LinuxSession) -> Self {
            let native = session.native();
            let mut facts = Self::default();
            if session.endpoints.path("DISPLAY").is_some() {
                facts.root = match crate::capture::x11_root_unreadable() {
                    Ok(false) => Root::Readable,
                    Ok(true) => Root::CompositeOnly,
                    Err(_) => Root::Unreachable,
                };
            }
            if let Ok(listing) = inventory::list(None) {
                facts.inventory = Some(listing.provider);
                facts.partial = listing.partial_reason.is_some();
                facts.empty = listing.windows.is_empty();
            }
            facts.atspi = atspi_available();
            facts.ffmpeg = ffmpeg_available();
            if native.is_none() {
                use x11rb::protocol::xproto::ConnectionExt as _;
                facts.xtest = !matches!(facts.root, Root::Unreachable)
                    && x11rb::connect(None).ok().is_some_and(|(conn, _)| {
                        conn.query_extension(b"XTEST")
                            .ok()
                            .and_then(|c| c.reply().ok())
                            .is_some_and(|reply| reply.present)
                    });
                return facts;
            }
            facts.wtype = session::executable("wtype").is_some();
            facts.grim = session::executable("grim").is_some();
            if session.endpoints.text("CUA_WAYLAND_NEST").is_none()
                && native != Some(Compositor::Injected)
            {
                facts.portal = wayland::portal::interfaces();
            }
            #[cfg(feature = "portal-input")]
            {
                facts.libei = wayland::libei::ready_for(session.generation);
            }
            match native {
                Some(Compositor::Hyprland) => facts.isolated = wayland::hyprland_input::enabled(),
                Some(Compositor::Mutter) => facts.winrects = shell_helper::protocol(),
                Some(Compositor::KWin) => {
                    facts.kwin = Some(kwin_access::status());
                    facts.kwin_protocol = kwin_helper::loaded().map(|(_, v)| v);
                    facts.kwin_installed = kwin_helper::installed();
                }
                _ => {}
            }
            facts
        }

        fn helpers(&self, session: &LinuxSession) -> Vec<HelperStatus> {
            let helper =
                |name: &str, installed, running, protocol: Option<u32>, required: Option<u32>| {
                    HelperStatus {
                        name: name.into(),
                        installed,
                        running,
                        protocol: protocol.map(|v| v.to_string()),
                        required: required.map(|v| v.to_string()),
                    }
                };
            let mut helpers = vec![helper("ffmpeg", Some(self.ffmpeg), None, None, None)];
            if session.native().is_some() {
                helpers.push(helper("wtype", Some(self.wtype), None, None, None));
                helpers.push(helper("grim", Some(self.grim), None, None, None));
                helpers.push(helper(
                    "xdg-desktop-portal",
                    None,
                    Some(self.portal.is_some()),
                    None,
                    None,
                ));
                if let Some(portal) = &self.portal {
                    for (name, version, required) in [
                        ("Screenshot", portal.screenshot, 1),
                        ("RemoteDesktop", portal.remote_desktop, 2),
                        ("ScreenCast", portal.screencast, 1),
                    ] {
                        helpers.push(helper(
                            name,
                            None,
                            Some(version.is_some()),
                            version,
                            Some(required),
                        ));
                    }
                }
            }
            match session.native() {
                Some(Compositor::KWin) => helpers.push(helper(
                    "kwin",
                    self.kwin_installed,
                    Some(self.kwin_protocol.is_some()),
                    self.kwin_protocol,
                    Some(kwin_helper::GATE_PROTOCOL_VERSION),
                )),
                Some(Compositor::Mutter) => helpers.push(helper(
                    "winrects",
                    self.winrects.map(|_| true),
                    Some(self.winrects.is_some()),
                    self.winrects.flatten(),
                    Some(shell_helper::WINDOW_CAPTURE_API_VERSION),
                )),
                Some(Compositor::Hyprland) => helpers.push(helper(
                    "hyprland_input",
                    None,
                    Some(self.isolated),
                    None,
                    None,
                )),
                _ => {}
            }
            helpers
        }

        fn kwin_capture(&self) -> Availability {
            use kwin_access::Entry;
            match &self.kwin {
                Some(status) if status.kept_off => Unavailable(
                    "portal_denied",
                    "Review the saved screenshot permission in the desktop portal.",
                ),
                Some(status) if status.on() => match &status.entry {
                    Entry::Current(_) => Available("kwin_screenshot2"),
                    Entry::None => Unavailable(
                        "kwin_grant_missing",
                        "Enable KWin capture again to install its desktop entry.",
                    ),
                    Entry::Other(_) => Unavailable(
                        "kwin_grant_mismatch",
                        "Enable KWin capture again for this executable.",
                    ),
                    Entry::Ungranted(_) => Unavailable(
                        "kwin_grant_missing",
                        "Enable KWin capture again to restore its window and screenshot grants.",
                    ),
                },
                _ => Unavailable(
                    "kwin_capture_disabled",
                    "Check cua-driver kwin-capture status.",
                ),
            }
        }

        fn x11(&self, session: &LinuxSession) -> Availability {
            match self.root {
                Root::Unreachable if session.backend==Backend::XWayland=>Unavailable("xwayland_unavailable",OPT_IN),
                Root::Unreachable=>Unavailable("display_unavailable",NO_X11),
                Root::CompositeOnly=>Limited("x11_composite","root_unreadable","Desktop capture composes X11 windows only. A native Wayland window can hide their pixels on screen."),
                Root::Readable if session.backend==Backend::XWayland=>Limited("x11","xwayland_only",inventory::XWAYLAND_NOTE),
                Root::Readable=>Available("x11"),
            }
        }

        fn listing(&self, session: &LinuxSession) -> Availability {
            match self.inventory {
                None => Unavailable(
                    "inventory_unavailable",
                    if session.backend == Backend::XWayland {
                        OPT_IN
                    } else {
                        REFRESH
                    },
                ),
                Some(p) if session.backend == Backend::XWayland => {
                    Limited(p.name(), "xwayland_only", inventory::XWAYLAND_NOTE)
                }
                Some(p) if self.empty && session.native().is_some()=>Limited(p.name(),"no_windows","No windows are currently listed. Open a window and check the compositor inventory."),
                Some(p) if self.partial => Limited(
                    p.name(),
                    "inventory_partial",
                    "Only some windows or their owners could be identified.",
                ),
                Some(p) => Available(p.name()),
            }
        }

        fn display(&self, session: &LinuxSession, routes: &LinuxRoutes) -> Availability {
            let mut missing = Unavailable(
                "capture_unavailable",
                "Check the compositor capture protocols or the screenshot portal.",
            );
            for route in &routes.display_capture {
                use DisplayRoute::*;
                return match route {
                    X11Root => self.x11(session),
                    Niri if wlr(session) => Available("niri_screencopy"),
                    HyprlandOutputs if self.grim && wlr(session) => Available("hyprland_grim"),
                    KWinWorkspace => match self.kwin_capture() {
                        ok @ Available(_) => ok,
                        other => {
                            missing = other;
                            continue;
                        }
                    },
                    GnomeHelper if self.winrects.is_some() => Available("winrects"),
                    WlrScreencopy if wlr(session) => Available("wlr_screencopy"),
                    ExtImageCopy if ext(session, "ext_output_image_capture_source_manager_v1") => {
                        Available("ext_image_copy")
                    }
                    Portal if self.portal.as_ref().and_then(|p| p.screenshot).is_some() => {
                        Consent("portal_screenshot")
                    }
                    _ => continue,
                };
            }
            missing
        }

        fn window(&self, session: &LinuxSession, routes: &LinuxRoutes) -> Availability {
            let Some(provider) = self.inventory else {
                return Unavailable("inventory_unavailable", REFRESH);
            };
            for route in routes
                .window_capture
                .iter()
                .filter(|route| route.supports_inventory(provider))
            {
                use WindowRoute::*;
                return match route {
                    X11 => self.x11(session),
                    KWin => self.kwin_capture(),
                    Niri if wlr(session) => {
                        Limited("niri_screencopy", "verified_crop_required", CROP)
                    }
                    Hyprland if session.supports("hyprland_toplevel_export_manager_v1") => {
                        Available("hyprland_toplevel_export")
                    }
                    GnomeHelper
                        if self.winrects.flatten()
                            >= Some(shell_helper::WINDOW_CAPTURE_API_VERSION) =>
                    {
                        Available("winrects")
                    }
                    GnomeHelper => Unavailable("helper_unavailable", "WinRects needs GNOME Shell 45–49. On Shell 50 or later, use a supported portal route."),
                    CuaCompositor => Available("cua_compositor"),
                    ExtToplevel
                        if ext(
                            session,
                            "ext_foreign_toplevel_image_capture_source_manager_v1",
                        ) =>
                    {
                        Limited(
                            "ext_image_copy",
                            "surface_identity_unproven",
                            "Use an exact, live toplevel handle.",
                        )
                    }
                    OutputCrop if wlr(session) => {
                        Limited("wlr_screencopy", "verified_crop_required", CROP)
                    }
                    _ => continue,
                };
            }
            Unavailable("surface_identity_unproven","Use a compositor with exact window capture or a verified crop. The accessibility tree may still be available.")
        }

        fn manage(&self) -> Availability {
            let Some(provider) = self.inventory else {
                return Unavailable("inventory_unavailable", REFRESH);
            };
            match WindowManageRoute::for_provider(provider) {
                Ok(WindowManageRoute::X11) => Available("x11"),
                Ok(WindowManageRoute::WinRects)
                    if self.winrects.flatten() >= Some(shell_helper::MOVE_API_VERSION) =>
                {
                    Limited(
                        "winrects",
                        "move_only",
                        "Keep the original size when moving the window.",
                    )
                }
                Ok(WindowManageRoute::WinRects) => Unavailable(
                    "unsupported_operation",
                    "Use a WinRects helper with the Move method.",
                ),
                Ok(_) => Limited(
                    provider.name(),
                    "floating_only",
                    "Only floating windows can be moved or resized.",
                ),
                Err(_) => Unavailable(
                    "unsupported_operation",
                    "This compositor does not support verified window moves.",
                ),
            }
        }

        fn eis(&self, session: &LinuxSession) -> Availability {
            if self.libei {
                return Available("libei");
            }
            if session.endpoints.text("LIBEI_SOCKET").is_some() {
                return Untested("libei_socket");
            }
            if self.portal.as_ref().and_then(|p| p.remote_desktop) >= Some(2) {
                Consent("portal_libei")
            } else {
                Unavailable("foreground_unavailable", INPUT)
            }
        }

        fn input(
            &self,
            session: &LinuxSession,
            routes: &LinuxRoutes,
            gesture: Gesture,
            delivery: DeliveryMode,
        ) -> Availability {
            let plan = Planned::new(gesture, delivery).for_report(session, self.isolated);
            if let Some(code) = plan.physical_refusal_code() {
                return Unavailable(
                    code,
                    if delivery.is_background() {
                        "Use an accessible control or request foreground delivery with permission."
                    } else {
                        INPUT
                    },
                );
            }
            let Some(provider) = self.inventory else {
                return Unavailable("inventory_unavailable", REFRESH);
            };
            match plan.route {
                WindowInputRoute::X11Background => {
                    return Limited(
                        "x11",
                        "toolkit_dependent",
                        "Background delivery depends on toolkit support.",
                    )
                }
                WindowInputRoute::X11Foreground if self.xtest => return Available("xtest"),
                WindowInputRoute::X11Foreground => {
                    return Unavailable(
                        "xtest_unavailable",
                        "Use an X server with the XTEST extension enabled.",
                    )
                }
                WindowInputRoute::CuaInject => return Available("cua_inject"),
                WindowInputRoute::HyprlandIsolated | WindowInputRoute::HyprlandForeground => {
                    return if self.isolated {
                        Untested("hyprland_input")
                    } else {
                        Unavailable("foreground_unavailable", NATIVE_HELPER)
                    }
                }
                WindowInputRoute::Semantic => {
                    unreachable!("semantic routes have no physical dispatch")
                }
                WindowInputRoute::SharedForeground => {}
            }
            if matches!(
                provider,
                Provider::Accessibility | Provider::Ext | Provider::Wlr | Provider::KWinHelper
            ) {
                return Unavailable("foreground_unavailable", NATIVE_HELPER);
            }
            if provider == Provider::Mutter
                && self.winrects.flatten() < Some(shell_helper::BROWSER_HELPER_API_VERSION)
            {
                return Unavailable("foreground_unavailable", NATIVE_HELPER);
            }
            if provider == Provider::KWin {
                if self.kwin_protocol.is_none_or(|p| {
                    !(kwin_helper::GATE_PROTOCOL_VERSION..=kwin_helper::PROTOCOL_VERSION)
                        .contains(&p)
                }) || !routes.keyboard.contains(&KeyboardRoute::Libei)
                {
                    return Unavailable("foreground_unavailable","Window input needs the KWin input gate and a driver built with portal-input.");
                }
                return self.eis(session);
            }
            if matches!(
                gesture,
                Gesture::Click { .. } | Gesture::Drag | Gesture::Scroll
            ) {
                for route in &routes.desktop_pointer {
                    match route {
                        DesktopPointerRoute::VirtualPointer => {
                            return Available("wayland_virtual_pointer")
                        }
                        DesktopPointerRoute::Libei => return self.eis(session),
                        _ => {}
                    }
                }
            } else {
                for route in &routes.keyboard {
                    match route {
                        KeyboardRoute::Niri
                            if session.supports("zwp_virtual_keyboard_manager_v1") =>
                        {
                            return Available("wayland_virtual_keyboard")
                        }
                        KeyboardRoute::Wtype if self.wtype => return Available("wtype"),
                        KeyboardRoute::Libei => return self.eis(session),
                        _ => {}
                    }
                }
            }
            Unavailable("foreground_unavailable", INPUT)
        }

        fn report(&self, session: &LinuxSession, routes: &LinuxRoutes) -> CapabilityReport {
            let display = self.display(session, routes);
            let window = self.window(session, routes);
            let mut operations = vec![
                self.listing(session).operation("list_windows"),
                display.operation("display_capture"),
                window.operation("window_capture"),
                self.manage().operation("set_window_frame"),
                (if self.atspi {
                    Available("at_spi")
                } else {
                    Unavailable("atspi_unavailable", START_ATSPI_BUS_HINT)
                })
                .operation("accessibility"),
                (if self.ffmpeg {
                    Available("ffmpeg")
                } else {
                    Unavailable(
                        "ffmpeg_unavailable",
                        "Install FFmpeg and make it available on PATH to enable video recording.",
                    )
                })
                .operation("video_encoder"),
                (if matches!(self.root, Root::Unreachable) {
                    Unavailable("display_unavailable", NO_X11)
                } else {
                    Available("x11")
                })
                .operation("x11"),
            ];
            let click = Gesture::Click {
                button: 1,
                count: 1,
            };
            for (name, gesture, mode) in [
                ("background_click", click, DeliveryMode::BackgroundStrict),
                (
                    "background_text",
                    Gesture::Text,
                    DeliveryMode::BackgroundStrict,
                ),
                (
                    "background_menu",
                    Gesture::InvokeMenu,
                    DeliveryMode::BackgroundStrict,
                ),
                ("foreground_click", click, DeliveryMode::Foreground),
                ("foreground_text", Gesture::Text, DeliveryMode::Foreground),
            ] {
                operations.push(self.input(session, routes, gesture, mode).operation(name));
            }
            if session.native() == Some(Compositor::KWin) {
                operations.push(self.kwin_capture().operation("kwin_capture"));
            }
            let (attestation, reason) = match session.attestation {
                Attestation::Proven { by, .. } => (
                    match by {
                        Proof::Ipc => "ipc",
                        Proof::BusOwner => "bus_owner",
                        Proof::KWinWrapper => "kwin_wrapper",
                    },
                    None,
                ),
                Attestation::Unproven { reason, .. } => ("unproven", Some(reason.into())),
                Attestation::Unclaimed => ("unclaimed", None),
            };
            CapabilityReport {
                session: SessionSummary {
                    backend: match session.backend {
                        Backend::X11 => "x11",
                        Backend::XWayland => "xwayland",
                        Backend::Wayland => "wayland",
                    }
                    .into(),
                    compositor: session.compositor.map(|c| c.name().into()),
                    attestation: attestation.into(),
                    reason: if session.backend == Backend::XWayland {
                        Some("xwayland_only".into())
                    } else {
                        reason
                    },
                },
                operations,
                build_features: features().into_iter().map(str::to_owned).collect(),
                helpers: self.helpers(session),
            }
        }
    }

    fn wlr(s: &LinuxSession) -> bool {
        s.supports("zwlr_screencopy_manager_v1") && s.supports("wl_shm")
    }
    fn ext(s: &LinuxSession, source: &str) -> bool {
        s.supports("ext_image_copy_capture_manager_v1")
            && s.supports(source)
            && s.supports("wl_shm")
    }

    fn features() -> Vec<&'static str> {
        let mut features = vec!["x11", "wayland"];
        if wayland::PORTAL_INPUT_ENABLED {
            features.push("portal-input");
        }
        if wayland::PORTAL_CAPTURE_ENABLED {
            features.push("portal-capture");
        }
        features
    }

    /// A build can have portal routes without a running native session.
    pub fn manifest_features() -> (bool, bool, bool) {
        let session = session::current();
        (
            session.native().is_some()
                && session.display_peer.is_some()
                && session.unproven().is_none(),
            wayland::PORTAL_INPUT_ENABLED,
            wayland::PORTAL_CAPTURE_ENABLED,
        )
    }

    /// The caller supplies a blocking context. Do not write access switches,
    /// open a consent request, or initiate a portal input session here.
    pub fn capabilities() -> CapabilityReport {
        let runtime = session::runtime();
        Facts::read(&runtime.session).report(&runtime.session, &runtime.routes)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn report_op(report: &CapabilityReport, name: &str) -> OperationStatus {
            operation(report, name).unwrap().clone()
        }

        #[test]
        fn refusal_reasons_follow_the_same_planner_on_every_desktop() {
            use Compositor::*;
            for (kind, provider) in [
                (Mutter, Provider::Mutter),
                (KWin, Provider::KWin),
                (Hyprland, Provider::Hyprland),
                (Sway, Provider::Sway),
                (Niri, Provider::Niri),
                (Umbriel, Provider::Umbriel),
                (Injected, Provider::Injected),
                (Generic, Provider::Accessibility),
            ] {
                let session = LinuxSession::fixture(Backend::Wayland, kind);
                let routes = LinuxRoutes::new(&session);
                for isolated in [false, true] {
                    let facts = Facts {
                        inventory: Some(provider),
                        isolated,
                        ..Facts::default()
                    };
                    let report = facts.report(&session, &routes);
                    for (op, g) in [
                        (
                            "background_click",
                            Gesture::Click {
                                button: 1,
                                count: 1,
                            },
                        ),
                        ("background_text", Gesture::Text),
                        ("background_menu", Gesture::InvokeMenu),
                    ] {
                        let decision = Planned::new(g, DeliveryMode::BackgroundStrict)
                            .for_report(&session, isolated);
                        let refusal = decision
                            .physical_refusal()
                            .and_then(|result| result.structured_content);
                        let code = refusal.as_ref().and_then(|v| v["code"].as_str());
                        let observed = report_op(&report, op);
                        assert_eq!(observed.reason.as_deref(), code, "{kind:?} {op}");
                        assert_eq!(observed.state == "unavailable", code.is_some());
                    }
                }
            }
        }

        #[test]
        fn xwayland_and_missing_or_denied_kwin_grants_keep_their_remedies() {
            let x = LinuxSession::fixture(Backend::XWayland, Compositor::Sway);
            let facts = Facts {
                inventory: Some(Provider::X11),
                root: Root::CompositeOnly,
                ..Default::default()
            };
            let report = facts.report(&x, &LinuxRoutes::new(&x));
            assert_eq!(report.session.reason.as_deref(), Some("xwayland_only"));
            assert_eq!(
                report_op(&report, "foreground_click").reason.as_deref(),
                Some("xtest_unavailable")
            );
            assert_eq!(
                report_op(&report, "display_capture").reason.as_deref(),
                Some("root_unreadable")
            );
            assert_eq!(
                report_op(&report, "list_windows").remedy.as_deref(),
                Some(inventory::XWAYLAND_NOTE)
            );
            let session = LinuxSession::fixture(Backend::Wayland, Compositor::KWin);
            use kwin_access::{Entry, Setting, Status};
            for (entry, denied, reason) in [
                (Entry::None, false, Some("kwin_grant_missing")),
                (
                    Entry::Ungranted("/secret/desktop".into()),
                    false,
                    Some("kwin_grant_missing"),
                ),
                (
                    Entry::Other("/secret/driver".into()),
                    false,
                    Some("kwin_grant_mismatch"),
                ),
                (Entry::Current("/secret/current".into()), false, None),
                (
                    Entry::Current("/secret/current".into()),
                    true,
                    Some("portal_denied"),
                ),
            ] {
                let facts = Facts {
                    inventory: Some(Provider::KWin),
                    kwin: Some(Status {
                        setting: Setting::On,
                        kept_off: denied,
                        entry,
                    }),
                    ..Default::default()
                };
                let report = facts.report(&session, &LinuxRoutes::new(&session));
                assert_eq!(report_op(&report, "kwin_capture").reason.as_deref(), reason);
                assert!(!serde_json::to_string(&report).unwrap().contains("/secret"));
                assert_eq!(report_op(&report, "foreground_text").state, "unavailable");
            }
        }

        #[test]
        fn passive_report_distinguishes_compiled_consent_live_and_verified_crop_routes() {
            let mut session = LinuxSession::fixture(Backend::Wayland, Compositor::Sway);
            let mut facts = Facts {
                inventory: Some(Provider::Sway),
                portal: Some(wayland::portal::Interfaces {
                    screenshot: Some(1),
                    remote_desktop: Some(2),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let get = |session: &LinuxSession, facts: &Facts| {
                facts.report(session, &LinuxRoutes::new(session))
            };
            let report = get(&session, &facts);
            assert_eq!(
                report_op(&report, "display_capture").state,
                "consent_required"
            );
            assert_eq!(report_op(&report, "window_capture").state, "unavailable");
            assert_eq!(
                report_op(&report, "foreground_click").state,
                if wayland::PORTAL_INPUT_ENABLED {
                    "consent_required"
                } else {
                    "unavailable"
                }
            );
            assert_eq!(
                report.build_features.iter().any(|f| f == "portal-capture"),
                wayland::PORTAL_CAPTURE_ENABLED
            );
            // A screenshot chooser and pre-EIS RemoteDesktop do not authorize input.
            facts.portal.as_mut().unwrap().remote_desktop = Some(1);
            assert_eq!(
                report_op(&get(&session, &facts), "foreground_click").state,
                "unavailable"
            );
            facts.libei = true;
            if wayland::PORTAL_INPUT_ENABLED {
                assert_eq!(
                    report_op(&get(&session, &facts), "foreground_click").state,
                    "available"
                );
            }
            session.protocols.extend([
                "zwlr_screencopy_manager_v1".into(),
                "wl_shm".into(),
                "zwlr_virtual_pointer_manager_v1".into(),
            ]);
            let report = get(&session, &facts);
            assert_eq!(
                report_op(&report, "display_capture").provider.as_deref(),
                Some("wlr_screencopy")
            );
            assert_eq!(
                report_op(&report, "window_capture").reason.as_deref(),
                Some("verified_crop_required")
            );
            assert_eq!(
                report_op(&report, "foreground_click").provider.as_deref(),
                Some("wayland_virtual_pointer")
            );
            assert_eq!(
                report_op(&report, "video_encoder").reason.as_deref(),
                Some("ffmpeg_unavailable")
            );
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) use passive::atspi_available as probe_a11y_bus;
#[cfg(target_os = "linux")]
pub use passive::{capabilities, manifest_features};

pub fn operation<'a>(report: &'a CapabilityReport, name: &str) -> Option<&'a OperationStatus> {
    report.operations.iter().find(|op| op.operation == name)
}

pub fn describe(status: &OperationStatus) -> String {
    let mut text = status.state.replace('_', " ");
    if let Some(provider) = &status.provider {
        text.push_str(" via ");
        text.push_str(provider);
    }
    if let Some(reason) = &status.reason {
        if reason != &status.state {
            text.push_str(&format!(" ({reason})"));
        }
    }
    text
}

async fn snapshot(names: &[&str]) -> Option<CapabilityReport> {
    if !names.iter().any(|name| {
        matches!(
            *name,
            NAME_AX_CAPABILITY | NAME_SCREEN_CAPTURE_CAPABILITY | NAME_WAYLAND_BACKEND
        )
    }) {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        tokio::task::spawn_blocking(capabilities).await.ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn check(name: &str, report: Option<&CapabilityReport>) -> CheckEntry {
    let operation_check = |operation_name: &str, label: &str| {
        let Some(status) = report.and_then(|report| operation(report, operation_name)) else {
            return CheckEntry::fail(name, "No Linux capability snapshot.", REFRESH);
        };
        let mut message = format!("{label} is {}", describe(status));
        if status.state == "unavailable" {
            return CheckEntry::fail(name, message, status.remedy.as_deref().unwrap_or(REFRESH));
        }
        if let Some(remedy) = &status.remedy {
            message.push_str(". ");
            message.push_str(remedy);
        }
        if matches!(status.state.as_str(), "untested" | "consent_required") {
            CheckEntry::skip(name, message)
        } else {
            CheckEntry::pass(name, message)
        }
    };
    match name {
        NAME_BINARY_VERSION => CheckEntry::binary_version(),
        NAME_PLATFORM_SUPPORTED => check_platform_supported(),
        NAME_SESSION_ACTIVE => CheckEntry::session_active(),
        NAME_BUNDLE_IDENTITY | NAME_TCC_ACCESSIBILITY | NAME_TCC_SCREEN_RECORDING => {
            CheckEntry::skip(name, "not applicable on Linux")
        }
        NAME_AX_CAPABILITY => operation_check("accessibility", "AT-SPI"),
        NAME_SCREEN_CAPTURE_CAPABILITY => operation_check("display_capture", "Display capture"),
        NAME_WAYLAND_BACKEND => match report {
            Some(r) if r.session.backend == "x11" => CheckEntry::skip(name, "X11 session"),
            Some(r) if r.session.backend == "xwayland" => {
                operation_check("list_windows", "XWayland inventory")
            }
            Some(r) if r.session.reason.is_some() => CheckEntry::fail(
                name,
                "Wayland compositor identity could not be verified.",
                REFRESH,
            ),
            _ => operation_check("foreground_click", "Wayland window input"),
        },
        _ => CheckEntry::skip(
            name,
            "Unknown check name (not implemented on this platform).",
        ),
    }
}

#[async_trait]
impl HealthCheckProvider for LinuxHealthProvider {
    fn platform(&self) -> &'static str {
        "linux"
    }
    fn check_names(&self) -> &'static [&'static str] {
        LINUX_CHECK_NAMES
    }
    async fn run_check(&self, name: &str) -> CheckEntry {
        check(name, snapshot(&[name]).await.as_ref())
    }
    async fn run_selected(
        &self,
        names: &[&'static str],
    ) -> (Vec<CheckEntry>, Option<CapabilityReport>) {
        let report = snapshot(names).await;
        let entries = names
            .iter()
            .map(|name| check(name, report.as_ref()))
            .collect();
        (entries, report)
    }
}

#[cfg(target_os = "linux")]
pub(crate) struct CheckPermissionsTool;

#[cfg(target_os = "linux")]
#[async_trait]
impl cua_driver_core::tool::Tool for CheckPermissionsTool {
    fn def(&self) -> &cua_driver_core::tool::ToolDef {
        use cua_driver_core::tool::ToolDef;
        static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();
        DEF.get_or_init(|| ToolDef{
            name:"check_permissions".into(),
            description:"Read the current Linux session, compiled features, helpers and operation readiness without requesting consent. The prompt parameter is ignored. Actual capture, ScreenCast or RemoteDesktop input can still open a portal dialog.".into(),
            input_schema:serde_json::json!({"type":"object","properties":{"prompt":{"type":"boolean","description":"Accepted and ignored. This check never opens a consent dialog."}},"additionalProperties":false}),
            read_only:true,destructive:false,idempotent:true,open_world:false,
        })
    }

    async fn invoke(&self, _args: serde_json::Value) -> cua_driver_core::protocol::ToolResult {
        use cua_driver_core::protocol::ToolResult;
        let Some(report) = snapshot(&[NAME_WAYLAND_BACKEND]).await else {
            return ToolResult::error("Linux capability snapshot failed.");
        };
        let available = |name| operation(&report, name).is_some_and(|s| s.state == "available");
        let x11 = available("x11");
        let mut lines = vec![format!("Desktop {}", report.session.backend)];
        for status in &report.operations {
            let mut line = format!(
                "{} is {}",
                status.operation.replace('_', " "),
                describe(status)
            );
            if let Some(remedy) = &status.remedy {
                line.push_str(". ");
                line.push_str(remedy);
            }
            lines.push(line);
        }
        ToolResult::text(lines.join("\n")).with_structured(serde_json::json!({
            "x11":x11,"wayland":report.session.backend!="x11",
            "wayland_enabled":report.session.backend=="wayland",
            "atspi":available("accessibility"),
            "dbus_session_bus_address":std::env::var("DBUS_SESSION_BUS_ADDRESS").ok(),
            "xsend_event":x11,
            "capabilities":report,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::{health_report::HealthReportTool, tool::Tool};
    use std::sync::Arc;
    #[tokio::test]
    async fn filtered_report_does_not_start_desktop_probes() {
        let result = HealthReportTool::new(Arc::new(LinuxHealthProvider))
            .invoke(serde_json::json!({"include":[NAME_PLATFORM_SUPPORTED]}))
            .await;
        let value = result.structured_content.unwrap();
        assert!(value.get("capabilities").is_none());
        assert_eq!(
            value["checks"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|v| v["status"] != "skip")
                .count(),
            1
        );
    }
    #[tokio::test]
    async fn invoke_full_run_produces_linux_check_set() {
        let provider = Arc::new(LinuxHealthProvider);
        let tool = HealthReportTool::new(provider);
        let result = tool.invoke(serde_json::json!({})).await;
        assert!(
            result.is_error.is_none(),
            "health_report must never set isError"
        );
        let structured = result.structured_content.expect("structured payload");
        assert_eq!(structured["platform"], "linux");
        #[cfg(target_os = "linux")]
        assert!(structured["capabilities"]["operations"].is_array());
        assert_eq!(structured["schema_version"], "1");
        let names: Vec<&str> = structured["checks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        let expected: Vec<&str> = LINUX_CHECK_NAMES.to_vec();
        assert_eq!(names, expected);

        let by_name: std::collections::HashMap<_, _> = structured["checks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c["name"].as_str().unwrap(), c))
            .collect();
        for name in [
            NAME_TCC_ACCESSIBILITY,
            NAME_TCC_SCREEN_RECORDING,
            NAME_BUNDLE_IDENTITY,
        ] {
            let entry = by_name[name];
            assert_eq!(entry["status"], "skip", "{name} must be skipped on Linux");
            assert_eq!(entry["message"], "not applicable on Linux");
        }
    }
}
