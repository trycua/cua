// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Linux `health_report` provider.
//!
//! Implements [`cua_driver_core::health_report::HealthCheckProvider`]
//! for Linux. Reuses the same probes the Linux `check_permissions`
//! tool runs — X11 connectivity for AX (driven via XSendEvent +
//! AT-SPI) and X11 again for the screen capture path.
//!
//! The TCC / bundle checks emit `status: "skip"` with `message: "not
//! applicable on Linux"`; Linux has no TCC.

use async_trait::async_trait;
use cua_driver_core::health_report::{
    CheckData, CheckEntry, HealthCheckProvider, NAME_AX_CAPABILITY, NAME_BINARY_VERSION,
    NAME_BUNDLE_IDENTITY, NAME_PLATFORM_SUPPORTED, NAME_SCREEN_CAPTURE_CAPABILITY,
    NAME_SESSION_ACTIVE, NAME_TCC_ACCESSIBILITY, NAME_TCC_SCREEN_RECORDING,
};

/// Doctor entry that surfaces which wlroots manager globals the running
/// Wayland compositor advertises (foreign-toplevel / screencopy /
/// virtual-pointer / wl_shm). Linux-specific; skipped when not on Wayland.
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

#[async_trait]
impl HealthCheckProvider for LinuxHealthProvider {
    fn platform(&self) -> &'static str {
        "linux"
    }

    fn check_names(&self) -> &'static [&'static str] {
        LINUX_CHECK_NAMES
    }

    async fn run_check(&self, name: &str) -> CheckEntry {
        match name {
            NAME_BINARY_VERSION => CheckEntry::binary_version(),
            NAME_PLATFORM_SUPPORTED => check_platform_supported(),
            NAME_SESSION_ACTIVE => CheckEntry::session_active(),
            NAME_BUNDLE_IDENTITY => skip_not_applicable(NAME_BUNDLE_IDENTITY),
            NAME_TCC_ACCESSIBILITY => skip_not_applicable(NAME_TCC_ACCESSIBILITY),
            NAME_TCC_SCREEN_RECORDING => skip_not_applicable(NAME_TCC_SCREEN_RECORDING),
            NAME_AX_CAPABILITY => check_ax_capability().await,
            NAME_SCREEN_CAPTURE_CAPABILITY => check_screen_capture_capability().await,
            NAME_WAYLAND_BACKEND => check_wayland_backend().await,
            other => CheckEntry::skip(
                other.to_owned(),
                "Unknown check name (not implemented on this platform).",
            ),
        }
    }
}

// ── Individual checks ────────────────────────────────────────────────────────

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

fn skip_not_applicable(name: &str) -> CheckEntry {
    CheckEntry::skip(name.to_owned(), "not applicable on Linux".to_owned())
}

async fn check_ax_capability() -> CheckEntry {
    // Native Wayland: AT-SPI lives entirely on D-Bus, so the AX prereq is
    // `org.a11y.Bus` being reachable on the session bus. Falls back to X11
    // reachability for X / XWayland sessions.
    if is_wayland_session() {
        let bus_ok = tokio::task::spawn_blocking(probe_a11y_bus)
            .await
            .unwrap_or(false);
        if bus_ok {
            return CheckEntry::pass(
                NAME_AX_CAPABILITY,
                "Wayland session: org.a11y.Bus reachable on the session bus; \
                 AT-SPI inspection will work.",
            );
        }
        return CheckEntry::fail(
            NAME_AX_CAPABILITY,
            "Wayland session: org.a11y.Bus is not reachable on the session bus; \
             AT-SPI inspection will fail.",
            START_ATSPI_BUS_HINT,
        );
    }
    // Mirror the existing `check_permissions` Linux probe: X11
    // connectivity is the AX prerequisite (AT-SPI is over D-Bus, but
    // input/readback need an X server). Cheap and side-effect-free.
    let x11_ok = tokio::task::spawn_blocking(probe_x11_connect)
        .await
        .unwrap_or(false);
    if x11_ok {
        // X11 input works, but AT-SPI *inspection* (get_window_state) also needs
        // org.a11y.Bus on the session bus. Probe it so we don't claim AX works
        // when the tree would come back empty — the DBUS_SESSION_BUS_ADDRESS-
        // unset / a11y-bridge-off case the daemon now auto-recovers at startup.
        let a11y_ok = tokio::task::spawn_blocking(probe_a11y_bus)
            .await
            .unwrap_or(false);
        if a11y_ok {
            return CheckEntry::pass(
                NAME_AX_CAPABILITY,
                "X11 reachable and org.a11y.Bus is on the session bus; \
                 AT-SPI inspection + XSendEvent input will work.",
            );
        }
        let hint = if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some() {
            "DBUS_SESSION_BUS_ADDRESS is set but org.a11y.Bus has no owner — enable \
             accessibility (`gsettings set org.gnome.desktop.interface \
             toolkit-accessibility true`) and/or start the AT-SPI bus \
             (`/usr/libexec/at-spi-bus-launcher`)."
        } else {
            "DBUS_SESSION_BUS_ADDRESS is unset and none was auto-discovered, so there \
             is no session bus to reach AT-SPI on — start the daemon inside the desktop \
             session, or ensure a /run/user/<uid>/bus socket exists (the daemon adopts \
             it at startup)."
        };
        return CheckEntry::fail(
            NAME_AX_CAPABILITY,
            "X11 is reachable but AT-SPI (org.a11y.Bus) is not — UI inspection \
             (get_window_state) will return empty trees; X11 input injection still works.",
            hint,
        );
    }
    let display_set = std::env::var_os("DISPLAY").is_some();
    let xauth_unset = std::env::var_os("XAUTHORITY").is_none();
    let hint = if display_set && xauth_unset {
        // SSH-driven Wayland+Xwayland: DISPLAY inherited but no auth cookie (#1926).
        "DISPLAY is set but XAUTHORITY is not (typical when driving a \
         Wayland+Xwayland session over SSH): the X server's per-session auth \
         cookie isn't discoverable, so X11 connects fail 'Authorization required'. \
         Point XAUTHORITY at the Xwayland '-auth' cookie file, or restart the \
         cua-driver daemon — it auto-discovers the cookie from /proc at startup."
    } else if crate::desktop::desktop() != crate::desktop::Desktop::X11 {
        "Pure Wayland session: opt into the experimental Wayland backend by \
         setting CUA_DRIVER_RS_ENABLE_WAYLAND=1, or run the target under XWayland."
    } else {
        "Set DISPLAY (X11) — under Wayland, run via XWayland or expose XDG_SESSION_TYPE=x11."
    };
    CheckEntry::fail(
        NAME_AX_CAPABILITY,
        "X11 is not reachable; UI inspection and event injection will fail.",
        hint,
    )
}

async fn check_screen_capture_capability() -> CheckEntry {
    // Native Wayland: capture flows through a cascade — wlroots screencopy
    // (sway / labwc / kwin 5.27+ / hyprland / niri) →
    // ext-image-copy-capture-v1 (sway 1.10+ / labwc 0.8+ / KDE 6.2+; GNOME
    // Mutter does not advertise it, including on GNOME 50) →
    // xdg-desktop-portal Screenshot (GNOME / KDE / COSMIC + portal backend).
    // Report which tier is reachable so users on mutter / kwin don't see a
    // misleading "screen capture will fail" just because wlroots isn't
    // present.
    if is_wayland_session() {
        return tokio::task::spawn_blocking(|| wayland_capture_verdict(&LiveWaylandCaptureProbe))
            .await
            .unwrap_or_else(|error| {
                CheckEntry::fail(
                    NAME_SCREEN_CAPTURE_CAPABILITY,
                    format!("Wayland capture probe task error: {error}"),
                    "Run `cua-driver doctor` again; if the error persists, report it with the driver version.",
                )
            });
    }
    // On Linux the canonical capture path is X11 GetImage / xwd / scrot
    // — all require an open X11 connection. The probe is the same one
    // we use for ax_capability, but the consumer-facing message and
    // hint differ so future drift between the two doesn't break either
    // contract.
    let root = tokio::task::spawn_blocking(probe_x11_root_read)
        .await
        .unwrap_or(X11RootRead::Unreachable);
    if let Some(entry) = x11_capture_entry(root) {
        return entry;
    }
    let hint = if crate::desktop::desktop() != crate::desktop::Desktop::X11 {
        "Pure Wayland session: opt into the experimental Wayland backend by \
         setting CUA_DRIVER_RS_ENABLE_WAYLAND=1, or run the target under XWayland."
    } else {
        "Set DISPLAY (X11). Pure Wayland sessions require an XWayland bridge for capture."
    };
    CheckEntry::fail(
        NAME_SCREEN_CAPTURE_CAPABILITY,
        "X11 is not reachable; screen capture will fail.",
        hint,
    )
}

/// The capture-relevant globals a Wayland compositor advertises, as the
/// capture verdict reads them — a subset of `wayland::WaylandManagers`,
/// kept platform-neutral so the verdict seam compiles and is tested on
/// every host like the rest of this provider.
#[derive(Clone, Copy, Debug, Default)]
struct WaylandCaptureGlobals {
    screencopy: bool,
    wl_shm: bool,
    ext_image_copy_capture: bool,
    ext_output_image_capture_source: bool,
}

/// The live session facts behind the Wayland capture verdict, one probe per
/// fact. [`wayland_capture_verdict`] calls them through this seam so the
/// verdict — including the GNOME 50 refusal and its ordering against the
/// KWin switch — is testable without a live session, the same
/// injectable-probe pattern `wayland::shell_helper` uses for owner
/// attestation.
trait WaylandCaptureProbe {
    /// Whether the attested WinRects GNOME Shell helper is loaded.
    fn gnome_helper_attested(&self) -> bool;
    /// The running GNOME Shell's major version; only read when the helper
    /// is attested, because only an attested helper makes the version
    /// capture-relevant.
    fn running_shell_major_version(&self) -> Option<u32>;
    /// The KWin adapter's switch, as the capture dispatch reads it.
    fn kwin_switch(&self) -> KwinSwitch;
    /// The compositor's capture-relevant globals, or `None` when the
    /// Wayland connection failed.
    fn wayland_globals(&self) -> Option<WaylandCaptureGlobals>;
    /// Whether xdg-desktop-portal Screenshot is reachable on the session bus.
    fn portal_screenshot(&self) -> bool;
    /// What a one-pixel read of the X11 root found.
    fn x11_root(&self) -> X11RootRead;
}

/// The live probe: each fact comes from the same source the capture route
/// consults at capture time, so the verdict cannot drift from the route.
#[cfg(target_os = "linux")]
struct LiveWaylandCaptureProbe;

#[cfg(target_os = "linux")]
impl WaylandCaptureProbe for LiveWaylandCaptureProbe {
    fn gnome_helper_attested(&self) -> bool {
        gnome_helper_attested()
    }
    fn running_shell_major_version(&self) -> Option<u32> {
        probe_gnome_shell_version()
    }
    fn kwin_switch(&self) -> KwinSwitch {
        kwin_switch()
    }
    fn wayland_globals(&self) -> Option<WaylandCaptureGlobals> {
        probe_wayland_managers()
            .ok()
            .map(|m| WaylandCaptureGlobals {
                screencopy: m.screencopy,
                wl_shm: m.wl_shm,
                ext_image_copy_capture: m.ext_image_copy_capture,
                ext_output_image_capture_source: m.ext_output_image_capture_source,
            })
    }
    fn portal_screenshot(&self) -> bool {
        probe_portal_screenshot().unwrap_or(false)
    }
    fn x11_root(&self) -> X11RootRead {
        probe_x11_root_read()
    }
}

/// Off Linux the session is never Wayland, so the verdict is never reached;
/// the stub keeps the seam compiling for workspace checks like the other
/// `#[cfg(not(target_os = "linux"))]` probes in this file.
#[cfg(not(target_os = "linux"))]
struct LiveWaylandCaptureProbe;

#[cfg(not(target_os = "linux"))]
impl WaylandCaptureProbe for LiveWaylandCaptureProbe {
    fn gnome_helper_attested(&self) -> bool {
        false
    }
    fn running_shell_major_version(&self) -> Option<u32> {
        None
    }
    fn kwin_switch(&self) -> KwinSwitch {
        KwinSwitch::Off
    }
    fn wayland_globals(&self) -> Option<WaylandCaptureGlobals> {
        None
    }
    fn portal_screenshot(&self) -> bool {
        false
    }
    fn x11_root(&self) -> X11RootRead {
        X11RootRead::Unreachable
    }
}

/// The Wayland capture verdict, in `routes::display_routes` order: the
/// attested GNOME helper's session verdict first — a GNOME 50+ portal or
/// refusal verdict must never be masked by a KWin pass — then the KWin
/// switch, then the native tiers, and finally the X11 root fallback.
fn wayland_capture_verdict(probe: &dyn WaylandCaptureProbe) -> CheckEntry {
    // The GNOME helper route sits ahead of every native tier in
    // `routes::display_routes`. On GNOME Shell 50 the attested helper's
    // capture entry points fail closed, the driver steps aside without
    // calling helper `Capture`, and the portal tier owns display capture;
    // no later tier's verdict describes what capture does there, so the
    // session verdict is reported first (see `gnome50_capture_entry`).
    let helper_attested = probe.gnome_helper_attested();
    let shell_version = if helper_attested {
        probe.running_shell_major_version()
    } else {
        None
    };
    // Read the portal fact once: the GNOME 50 verdict above and the
    // portal tier near the end of the cascade must agree on it.
    let portal_reachable = probe.portal_screenshot();
    if let Some(entry) = gnome50_capture_entry(helper_attested, shell_version, portal_reachable) {
        return entry;
    }
    // Tier order follows `routes::display_routes`: the KWin adapter,
    // when the operator switched it on, comes before the native tiers.
    let kwin = probe.kwin_switch();
    if let Some(entry) = kwin_capture_first(&kwin) {
        return entry;
    }
    match probe.wayland_globals() {
        Some(globals) if globals.screencopy && globals.wl_shm => {
            return CheckEntry::pass(
                NAME_SCREEN_CAPTURE_CAPABILITY,
                "Wayland session: zwlr_screencopy_manager_v1 + wl_shm advertised; \
                 native output capture is functional.",
            );
        }
        Some(globals)
            if globals.ext_image_copy_capture && globals.ext_output_image_capture_source =>
        {
            return CheckEntry::pass(
                NAME_SCREEN_CAPTURE_CAPABILITY,
                "Wayland session: ext-image-copy-capture-v1 + \
                 ext-output-image-capture-source-v1 advertised; cross-DE \
                 native output capture is functional.",
            );
        }
        _ => {}
    }
    // No wlr screencopy AND no ext-image-copy-capture. Probe the
    // portal as the last native tier. The probe is read-only — it
    // checks for a name owner on the bus, does NOT take a screenshot.
    if portal_reachable {
        return CheckEntry::pass(
            NAME_SCREEN_CAPTURE_CAPABILITY,
            "Wayland session: no native screencopy globals, but \
             xdg-desktop-portal Screenshot is reachable; capture will go \
             through the portal (one consent prompt per session).",
        );
    }
    // The cascade ends in the X11 root, as on WSLg's Weston (#7582).
    if let Some(entry) = wayland_x11_fallback_entry(probe.x11_root()) {
        return entry;
    }
    CheckEntry::fail(
        NAME_SCREEN_CAPTURE_CAPABILITY,
        "Wayland session: no native screencopy globals, \
         xdg-desktop-portal is not reachable on the session bus, and X11 \
         is not reachable; screen capture will fail.",
        "Use a wlroots-based compositor (sway, labwc, hyprland, kwin 5.27+) \
         or install xdg-desktop-portal-gnome / xdg-desktop-portal-kde / \
         xdg-desktop-portal-wlr.",
    )
}

/// The capture verdict for GNOME Shell 50 with the attested WinRects
/// helper, or `None` when the caller's tier cascade should decide.
///
/// The `GnomeHelper` display route steps aside on GNOME Shell 50+ when the
/// attested helper refuses every capture entry point (Mutter #5278; cua
/// #3985, #5416): the driver does not call helper `Capture` there, and the
/// portal tier owns display capture on those sessions. The verdict must
/// match the routing — reporting helper capture as the path, or refusing
/// capture outright, would contradict what the driver actually does.
///
/// `None` keeps the caller's cascade: no attested helper (the route falls
/// through to the native tiers), GNOME 45-49 (helper capture works and the
/// cascade describes what the portal can reach), or an unreadable Shell
/// version. GNOME Shell 51+ refuses to load the helper at all, so an
/// attested helper at 51 or above cannot exist.
fn gnome50_capture_entry(
    helper_attested: bool,
    shell_major_version: Option<u32>,
    portal_reachable: bool,
) -> Option<CheckEntry> {
    let version = shell_major_version?;
    if !helper_attested || version < 50 {
        return None;
    }
    // The gate stays at `>= 50` — the helper refuses every 50-and-newer
    // Shell — but the message interpolates the observed major so it names
    // the Shell actually running if attestation rules ever admit a 51+.
    if portal_reachable {
        return Some(CheckEntry::pass(
            NAME_SCREEN_CAPTURE_CAPABILITY,
            format!(
                "Wayland session: GNOME Shell {version} with the attested WinRects \
                 Shell helper is active. The helper's capture entry points fail \
                 closed before any offscreen render (Mutter #5278; cua #3985, \
                 #5416), so display and visible topmost window capture go \
                 through xdg-desktop-portal Screenshot (one consent prompt per \
                 session); window geometry, activation, Move, and the cursor \
                 overlay keep working."
            ),
        ));
    }
    Some(CheckEntry::fail(
        NAME_SCREEN_CAPTURE_CAPABILITY,
        format!(
            "Wayland session: GNOME Shell {version} with the attested WinRects \
             Shell helper is active. The helper's capture entry points fail \
             closed before any offscreen render (Mutter #5278; cua #3985, \
             #5416), and xdg-desktop-portal Screenshot is not reachable on \
             the session bus, so display and window capture will fail."
        ),
        format!(
            "Install or enable xdg-desktop-portal-gnome (or another portal \
             implementation exposing Screenshot) on the session bus. There is \
             no helper capture bypass and no environment switch. Window \
             geometry, activation, Move, and the cursor overlay keep working \
             on GNOME {version}."
        ),
    ))
}

/// What a one-pixel read of the X11 root window found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum X11RootRead {
    Readable,
    /// The server refused the read (rootless Xwayland).
    Unreadable,
    Unreachable,
}

/// The X11 capture verdict, or `None` when X11 is not reachable.
fn x11_capture_entry(root: X11RootRead) -> Option<CheckEntry> {
    match root {
        X11RootRead::Readable => Some(CheckEntry::pass(
            NAME_SCREEN_CAPTURE_CAPABILITY,
            "X11 reachable and the root window is readable; screen capture path is functional.",
        )),
        X11RootRead::Unreadable => Some(CheckEntry::pass(
            NAME_SCREEN_CAPTURE_CAPABILITY,
            "X11 reachable, but the root window cannot be read (rootless Xwayland); \
             desktop capture composes the X11 windows only. Native Wayland windows \
             are missing from it, and X11 windows under them show through; set \
             CUA_DRIVER_RS_ENABLE_WAYLAND=1 for compositor capture where the \
             compositor offers it.",
        )),
        X11RootRead::Unreachable => None,
    }
}

/// The verdict for a Wayland session whose compositor offers no capture
/// route, so desktop capture ends in the X11 root; `None` without X11.
fn wayland_x11_fallback_entry(root: X11RootRead) -> Option<CheckEntry> {
    const NO_ROUTE: &str = "Wayland session: the compositor offers no wlroots \
         screencopy, ext-image-copy-capture-v1 or xdg-desktop-portal Screenshot \
         (WSLg's Weston offers none), so desktop capture falls back to X11";
    match root {
        X11RootRead::Readable => Some(CheckEntry::pass(
            NAME_SCREEN_CAPTURE_CAPABILITY,
            format!("{NO_ROUTE}, and the X11 root window is readable."),
        )),
        X11RootRead::Unreadable => Some(CheckEntry::pass(
            NAME_SCREEN_CAPTURE_CAPABILITY,
            format!(
                "{NO_ROUTE}; each frame has {}.",
                crate::capture_action_frame::X11_WINDOWS_ONLY_NOTE
            ),
        )),
        X11RootRead::Unreachable => None,
    }
}

#[cfg(target_os = "linux")]
fn probe_x11_root_read() -> X11RootRead {
    match crate::capture::x11_root_unreadable() {
        Ok(false) => X11RootRead::Readable,
        Ok(true) => X11RootRead::Unreadable,
        Err(_) => X11RootRead::Unreachable,
    }
}

#[cfg(not(target_os = "linux"))]
fn probe_x11_root_read() -> X11RootRead {
    X11RootRead::Unreachable
}

/// Whether the attested WinRects GNOME Shell helper is loaded — the same
/// predicate the `GnomeHelper` capture route uses at capture time, so the
/// health verdict and the route cannot disagree about attestation.
#[cfg(target_os = "linux")]
fn gnome_helper_attested() -> bool {
    crate::wayland::shell_helper::available()
}

#[cfg(not(target_os = "linux"))]
fn gnome_helper_attested() -> bool {
    false
}

/// The running GNOME Shell's major version, read over the session bus from
/// the attested Shell's own connection
/// (`wayland::shell_helper::running_shell_major_version`): the Shell's
/// `Config.PACKAGE_VERSION`, i.e. the version actually running — the same
/// value `extension.js` gates capture on. A `gnome-shell --version` from
/// PATH would report the installed binary, which a package update before
/// the next logout can already have moved on. `None` when the helper is
/// not attested or the property cannot be read; callers then keep their
/// tier cascade, and the helper still refuses capture at 50+ at capture
/// time.
#[cfg(target_os = "linux")]
fn probe_gnome_shell_version() -> Option<u32> {
    crate::wayland::shell_helper::running_shell_major_version()
}

#[cfg(not(target_os = "linux"))]
fn probe_gnome_shell_version() -> Option<u32> {
    None
}

/// The KWin adapter's switch, as the capture dispatch reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum KwinSwitch {
    /// Off, kept off by a saved portal Deny, or not a KWin session: the native
    /// tiers decide.
    Off,
    On(KwinEntry),
}

/// What the desktop entry KWin 6.7 and older grant from says about this executable.
#[derive(Clone, Debug, PartialEq, Eq)]
enum KwinEntry {
    Current,
    Missing,
    Other(String),
    Ungranted(String),
}

#[cfg(target_os = "linux")]
fn kwin_switch() -> KwinSwitch {
    use crate::wayland::{kwin_access, kwin_capture};
    if !kwin_capture::may_be_session() {
        return KwinSwitch::Off;
    }
    let status = kwin_access::status();
    if !status.on() {
        return KwinSwitch::Off;
    }
    KwinSwitch::On(kwin_entry(status.entry))
}

#[cfg(target_os = "linux")]
fn kwin_entry(entry: crate::wayland::kwin_access::Entry) -> KwinEntry {
    use crate::wayland::kwin_access::Entry;
    match entry {
        Entry::Current(_) => KwinEntry::Current,
        Entry::None => KwinEntry::Missing,
        Entry::Other(path) => KwinEntry::Other(path.display().to_string()),
        Entry::Ungranted(path) => KwinEntry::Ungranted(path.display().to_string()),
    }
}

#[cfg(not(target_os = "linux"))]
fn kwin_switch() -> KwinSwitch {
    KwinSwitch::Off
}

/// With the KWin adapter on, desktop capture asks KWin's ScreenShot2 first.
fn kwin_capture_first(kwin: &KwinSwitch) -> Option<CheckEntry> {
    let KwinSwitch::On(entry) = kwin else {
        return None;
    };
    let mut message = "KWin capture is on (`cua-driver kwin-capture on`): screenshots go \
         through KWin ScreenShot2 first, with no portal request; the native tiers \
         and the Screenshot portal are the fallback."
        .to_owned();
    let problem = match entry {
        KwinEntry::Current => None,
        KwinEntry::Missing => Some("There is no desktop entry for it".to_owned()),
        KwinEntry::Other(path) => {
            Some(format!("The desktop entry {path} names another executable"))
        }
        KwinEntry::Ungranted(path) => Some(format!(
            "The desktop entry {path} doesn't grant window management and ScreenShot2"
        )),
    };
    if let Some(problem) = problem {
        message.push_str(&format!(
            " {problem}, so KWin 6.7 and older refuse this executable and capture \
             falls back; run `cua-driver kwin-capture on` again."
        ));
    }
    Some(CheckEntry::pass(NAME_SCREEN_CAPTURE_CAPABILITY, message))
}

/// `wayland_backend` doctor entry — surfaces which wlroots manager globals
/// the running compositor advertises. Skipped on non-Wayland sessions and
/// when the experimental Wayland backend isn't opted into, so X11 users see
/// a neutral skip rather than a confusing failure.
async fn check_wayland_backend() -> CheckEntry {
    if crate::desktop::desktop() == crate::desktop::Desktop::X11 {
        return CheckEntry::skip(
            NAME_WAYLAND_BACKEND.to_owned(),
            "No WAYLAND_DISPLAY in the environment — not a Wayland session.",
        );
    }
    if !wayland_opt_in_enabled() {
        return CheckEntry::skip(
            NAME_WAYLAND_BACKEND.to_owned(),
            format!(
                "Wayland session detected, but the experimental backend is opt-in. \
                 Set {}=1 to enable native Wayland and re-run doctor.",
                wayland_env_name()
            ),
        );
    }
    let snap = match tokio::task::spawn_blocking(probe_wayland_managers).await {
        Ok(Ok(snap)) => snap,
        Ok(Err(e)) => {
            return CheckEntry::fail(
                NAME_WAYLAND_BACKEND,
                format!("Failed to connect to the Wayland compositor: {e}"),
                "Verify WAYLAND_DISPLAY points at a running compositor socket.",
            );
        }
        Err(e) => {
            return CheckEntry::fail(
                NAME_WAYLAND_BACKEND,
                format!("Wayland probe task error: {e}"),
                "Re-run the doctor; if it persists, file a bug with the doctor output.",
            );
        }
    };
    let remote_desktop_portal_reachable = if portal_input_enabled() {
        tokio::task::spawn_blocking(probe_portal_remote_desktop)
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or(false)
    } else {
        false
    };
    let mut entry = classify_wayland_backend(
        &snap,
        portal_input_enabled(),
        remote_desktop_portal_reachable,
        target_activation_available(),
    );
    if let Some(note) = tokio::task::spawn_blocking(compositor_note)
        .await
        .ok()
        .flatten()
    {
        entry.message = format!("{} {note}", entry.message);
    }
    entry
}

fn classify_wayland_backend(
    snap: &WaylandManagers,
    portal_libei_enabled: bool,
    remote_desktop_portal_reachable: bool,
    target_activation_available: bool,
) -> CheckEntry {
    let msg = format!(
        "foreign-toplevel={ftl}, screencopy={cap}, ext-image-copy={ext_cap}, \
         ext-output-source={ext_src}, virtual-pointer={vp}, wl_shm={shm}",
        ftl = snap.foreign_toplevel,
        cap = snap.screencopy,
        ext_cap = snap.ext_image_copy_capture,
        ext_src = snap.ext_output_image_capture_source,
        vp = snap.virtual_pointer,
        shm = snap.wl_shm,
    );
    if snap.foreign_toplevel && snap.screencopy && snap.virtual_pointer && snap.wl_shm {
        return CheckEntry::pass(
            NAME_WAYLAND_BACKEND,
            format!("All wlroots manager globals advertised ({msg})."),
        );
    }
    if !snap.virtual_pointer {
        if remote_desktop_portal_reachable && target_activation_available {
            return CheckEntry::pass(
                NAME_WAYLAND_BACKEND,
                format!(
                    "No wlroots virtual-pointer advertised ({msg}), but this \
                     portal/libei build can reach the RemoteDesktop portal \
                     (proxy reachability only — the full create_session → \
                     select_devices → start → connect_to_eis handshake is NOT \
                     exercised here, to avoid a consent prompt on every doctor \
                     run, so this is not a guarantee that injection succeeds). \
                     The compositor helper also provides verified target \
                     activation before focus-bound portal input."
                ),
            );
        }
        if remote_desktop_portal_reachable {
            return CheckEntry::fail(
                NAME_WAYLAND_BACKEND,
                format!(
                    "The RemoteDesktop portal is reachable, but this compositor \
                     has no verified target-activation adapter ({msg}). Portal/libei \
                     input is global and would otherwise affect whichever window is \
                     focused, potentially the wrong application, so cua-driver \
                     refuses foreground dispatch."
                ),
                "On GNOME, install and enable the bundled WinRects Shell helper, then \
                 log out and back in. On KDE, foreground input needs the Cua KWin \
                 helper (kwin-target-helper, protocol 2) installed and \
                 `cua-driver kwin-capture on`, which loads it; AX actions and exact background \
                 refusals remain usable.",
            );
        }
        if portal_libei_enabled {
            return CheckEntry::fail(
                NAME_WAYLAND_BACKEND,
                format!(
                    "No wlroots virtual-pointer advertised ({msg}) and the \
                     portal/libei RemoteDesktop backend is compiled in but not \
                     reachable on this session; clicks and key presses have no \
                     native Wayland input backend."
                ),
                "Ensure xdg-desktop-portal and a desktop backend such as \
                 xdg-desktop-portal-gnome or xdg-desktop-portal-kde are running \
                 on the session bus, or run under XWayland.",
            );
        }
        return CheckEntry::fail(
            NAME_WAYLAND_BACKEND,
            format!(
                "Input injection has no backend on this compositor ({msg}): it \
                 advertises no zwlr_virtual_pointer and this build was compiled \
                 without libei/portal support, so clicks and key presses will not \
                 be delivered (the agent cursor still renders). list_windows and \
                 screen capture are unaffected."
            ),
            "Use the portal-enabled Linux build (compiled with --features \
             portal-input) for input on KDE Plasma / GNOME, or a wlroots \
             compositor (sway, labwc, hyprland) where zwlr_virtual_pointer exists.",
        );
    }
    // Partial-pass: list_windows + capture both work, but some optional
    // wlroots globals are absent. Require `wl_shm` here too —
    // `check_screen_capture_capability` gates on both `screencopy && wl_shm`,
    // so excluding `wl_shm` from the partial-pass verdict would let the
    // matrices disagree on degenerate compositors that omit it.
    if snap.foreign_toplevel && snap.screencopy && snap.wl_shm {
        return CheckEntry::pass(
            NAME_WAYLAND_BACKEND,
            format!(
                "Core wlroots manager globals available; some optional globals missing ({msg})."
            ),
        );
    }
    CheckEntry::fail(
        NAME_WAYLAND_BACKEND,
        format!(
            "Compositor does not advertise a complete native Wayland backend \
             set ({msg})."
        ),
        "Use a wlroots-based compositor (sway, labwc, hyprland), a portal/libei \
         build on GNOME/KDE, or run under XWayland.",
    )
}

// ── Probes ───────────────────────────────────────────────────────────────────

#[cfg(target_os = "linux")]
fn probe_x11_connect() -> bool {
    x11rb::rust_connection::RustConnection::connect(None).is_ok()
}

#[cfg(not(target_os = "linux"))]
fn probe_x11_connect() -> bool {
    false
}

pub(crate) const START_ATSPI_BUS_HINT: &str = "Start the AT-SPI bus \
    (`/usr/libexec/at-spi-bus-launcher`) or enable accessibility in your desktop's settings.";

/// Probe whether `org.a11y.Bus` is reachable on the session bus — the
/// canonical AT-SPI prerequisite on Wayland, where there is no X server to
/// stand in. Returns false on any error (no session bus, no a11y service,
/// timeout, etc.) so the doctor message stays simple.
#[cfg(target_os = "linux")]
pub(crate) fn probe_a11y_bus() -> bool {
    use atspi::zbus;
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(_) => return false,
    };
    rt.block_on(async {
        let bus = match zbus::Connection::session().await {
            Ok(b) => b,
            Err(_) => return false,
        };
        let proxy = match zbus::fdo::DBusProxy::new(&bus).await {
            Ok(p) => p,
            Err(_) => return false,
        };
        // `name_has_owner` is the cheap direct existence check — avoids
        // pulling the entire session-bus name registry just to look up one
        // entry. Matches the pattern in `wayland::portal_screenshot::probe_portal`.
        let bus_name = match "org.a11y.Bus".try_into() {
            Ok(n) => n,
            Err(_) => return false,
        };
        proxy.name_has_owner(bus_name).await.unwrap_or(false)
    })
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn probe_a11y_bus() -> bool {
    false
}

/// True when the Wayland backend is opted in and a Wayland session is
/// active. Wrapper around `wayland::is_wayland()` so non-Linux builds of
/// this file compile (the `wayland` module is gated on `target_os = linux`).
#[cfg(target_os = "linux")]
fn is_wayland_session() -> bool {
    crate::wayland::is_wayland()
}

#[cfg(not(target_os = "linux"))]
fn is_wayland_session() -> bool {
    false
}

#[cfg(target_os = "linux")]
fn wayland_opt_in_enabled() -> bool {
    crate::desktop::wayland_opted_in()
}

#[cfg(not(target_os = "linux"))]
fn wayland_opt_in_enabled() -> bool {
    false
}

#[cfg(target_os = "linux")]
fn wayland_env_name() -> &'static str {
    crate::wayland::ENABLE_WAYLAND_ENV
}

#[cfg(not(target_os = "linux"))]
fn wayland_env_name() -> &'static str {
    "CUA_DRIVER_RS_ENABLE_WAYLAND"
}

#[cfg(target_os = "linux")]
fn portal_input_enabled() -> bool {
    crate::wayland::PORTAL_INPUT_ENABLED
}

#[cfg(not(target_os = "linux"))]
fn portal_input_enabled() -> bool {
    false
}

#[cfg(target_os = "linux")]
fn target_activation_available() -> bool {
    crate::wayland::kwin_helper::available()
        || crate::wayland::shell_helper::list_windows(None).is_some()
}

#[cfg(not(target_os = "linux"))]
fn target_activation_available() -> bool {
    false
}

#[cfg(target_os = "linux")]
fn compositor_note() -> Option<String> {
    crate::wayland::niri::health_note()
}

#[cfg(not(target_os = "linux"))]
fn compositor_note() -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
type WaylandManagers = crate::wayland::WaylandManagers;

/// Snapshot of wlroots manager globals. The non-Linux stub returns an empty
/// snapshot so off-platform builds stay green; doctor short-circuits before
/// reaching it via [`is_wayland_session`].
#[cfg(target_os = "linux")]
fn probe_wayland_managers() -> anyhow::Result<WaylandManagers> {
    crate::wayland::probe_managers()
}

#[cfg(not(target_os = "linux"))]
fn probe_wayland_managers() -> anyhow::Result<WaylandManagers> {
    Ok(WaylandManagers::default())
}

#[cfg(target_os = "linux")]
fn probe_portal_screenshot() -> anyhow::Result<bool> {
    crate::wayland::portal_screenshot::probe_portal()
}

#[cfg(not(target_os = "linux"))]
fn probe_portal_screenshot() -> anyhow::Result<bool> {
    Ok(false)
}

#[cfg(target_os = "linux")]
fn probe_portal_remote_desktop() -> anyhow::Result<bool> {
    #[cfg(feature = "portal-input")]
    {
        use ashpd::desktop::remote_desktop::RemoteDesktop;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| {
                anyhow::anyhow!("failed to build tokio runtime for RemoteDesktop probe: {e}")
            })?;

        rt.block_on(async {
            let probe = tokio::time::timeout(crate::wayland::portal::PROBE_TIMEOUT, async {
                let connection = crate::wayland::portal::fresh_session_connection().await?;
                RemoteDesktop::with_connection(connection)
                    .await
                    .map_err(anyhow::Error::from)
            })
            .await;

            match probe {
                Err(_) => Err(anyhow::anyhow!("portal RemoteDesktop probe timed out")),
                Ok(Ok(_)) => Ok(true),
                Ok(Err(e)) => {
                    let msg = format!("{e}");
                    if msg.contains("ServiceUnknown")
                        || msg.contains("NameHasNoOwner")
                        || msg.contains("NotFound")
                    {
                        Ok(false)
                    } else {
                        Err(anyhow::anyhow!("portal RemoteDesktop probe failed: {e}"))
                    }
                }
            }
        })
    }
    #[cfg(not(feature = "portal-input"))]
    {
        Ok(false)
    }
}

#[cfg(not(target_os = "linux"))]
fn probe_portal_remote_desktop() -> anyhow::Result<bool> {
    Ok(false)
}

/// Stub of `wayland::WaylandManagers` so off-Linux builds compile. Always
/// reports nothing advertised — non-Linux code paths never call this.
#[cfg(not(target_os = "linux"))]
#[derive(Default, Clone, Debug)]
struct WaylandManagers {
    foreign_toplevel: bool,
    screencopy: bool,
    ext_image_copy_capture: bool,
    ext_output_image_capture_source: bool,
    virtual_pointer: bool,
    wl_shm: bool,
}

/// `PRETTY_NAME=` out of `/etc/os-release`. Fails to "Linux" so the
/// downstream message stays human-readable.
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

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::health_report::{CheckStatus, HealthReportTool};
    use cua_driver_core::tool::Tool;
    use std::sync::Arc;

    fn kwin_message(entry: KwinEntry) -> String {
        let entry = kwin_capture_first(&KwinSwitch::On(entry)).unwrap();
        assert_eq!(entry.status, CheckStatus::Pass);
        assert!(
            entry.message.contains("KWin ScreenShot2 first"),
            "{}",
            entry.message
        );
        entry.message
    }

    const TURN_ON_AGAIN: &str = "KWin 6.7 and older refuse this executable and capture \
         falls back; run `cua-driver kwin-capture on` again.";

    #[test]
    fn an_unreadable_x11_root_is_named_instead_of_reported_as_plain_functional() {
        let readable = x11_capture_entry(X11RootRead::Readable).unwrap();
        assert_eq!(readable.status, CheckStatus::Pass);
        assert!(
            readable.message.contains("root window is readable"),
            "{}",
            readable.message
        );

        let unreadable = x11_capture_entry(X11RootRead::Unreadable).unwrap();
        assert_eq!(unreadable.status, CheckStatus::Pass);
        assert!(
            unreadable.message.contains("root window cannot be read")
                && unreadable.message.contains("composes the X11 windows"),
            "{}",
            unreadable.message
        );

        assert!(x11_capture_entry(X11RootRead::Unreachable).is_none());
    }

    #[test]
    fn a_wayland_session_without_compositor_capture_names_the_x11_fallback() {
        let readable = wayland_x11_fallback_entry(X11RootRead::Readable).unwrap();
        assert_eq!(readable.status, CheckStatus::Pass);
        assert!(
            readable.message.contains("falls back to X11")
                && readable.message.contains("root window is readable"),
            "{}",
            readable.message
        );

        let unreadable = wayland_x11_fallback_entry(X11RootRead::Unreadable).unwrap();
        assert_eq!(unreadable.status, CheckStatus::Pass);
        assert!(
            unreadable.message.contains("WSLg")
                && unreadable
                    .message
                    .contains("each frame has X11 windows only")
                && unreadable
                    .message
                    .contains("native Wayland windows are missing"),
            "{}",
            unreadable.message
        );

        assert!(wayland_x11_fallback_entry(X11RootRead::Unreachable).is_none());
    }

    #[test]
    fn gnome50_with_the_attested_helper_and_a_reachable_portal_reports_the_portal_path() {
        let entry = gnome50_capture_entry(true, Some(50), true)
            .expect("GNOME 50 with the attested helper must report the portal path");
        assert_eq!(entry.status, CheckStatus::Pass);
        assert_eq!(entry.name, NAME_SCREEN_CAPTURE_CAPABILITY);
        // The message must name the portal capture path the driver now
        // routes to, and never claim capture is refused there.
        assert!(
            entry.message.contains("xdg-desktop-portal Screenshot")
                && entry.message.contains("one consent prompt per session"),
            "{}",
            entry.message
        );
        assert!(
            !entry.message.contains("capture are refused"),
            "{}",
            entry.message
        );
    }

    #[test]
    fn gnome50_with_the_attested_helper_and_no_portal_reports_an_honest_failure() {
        let entry = gnome50_capture_entry(true, Some(50), false)
            .expect("GNOME 50 without a reachable portal must report the failure");
        assert_eq!(entry.status, CheckStatus::Fail);
        assert_eq!(entry.name, NAME_SCREEN_CAPTURE_CAPABILITY);
        assert!(
            entry
                .message
                .contains("xdg-desktop-portal Screenshot is not reachable"),
            "{}",
            entry.message
        );
        let hint = entry.hint.as_deref().unwrap_or_default();
        assert!(
            hint.contains("no helper capture bypass") && hint.contains("xdg-desktop-portal"),
            "{hint}"
        );
    }

    #[test]
    fn gnome_45_to_49_with_the_helper_keeps_the_tier_cascade() {
        for version in [45, 46, 47, 48, 49] {
            assert!(
                gnome50_capture_entry(true, Some(version), true).is_none(),
                "GNOME {version} with the attested helper must keep the tier cascade"
            );
            assert!(
                gnome50_capture_entry(true, Some(version), false).is_none(),
                "GNOME {version} with the attested helper must keep the tier cascade"
            );
        }
    }

    #[test]
    fn the_gnome50_verdict_requires_an_attested_helper_and_a_readable_version() {
        // No attested helper: the GnomeHelper route falls through, so the
        // native tiers and portal still describe what capture does.
        assert!(gnome50_capture_entry(false, Some(50), true).is_none());
        assert!(gnome50_capture_entry(false, Some(50), false).is_none());
        assert!(gnome50_capture_entry(false, None, true).is_none());
        // Attested but the Shell version is unreadable: keep the cascade.
        assert!(gnome50_capture_entry(true, None, true).is_none());
        assert!(gnome50_capture_entry(true, None, false).is_none());
    }

    /// The live session facts, faked per test: the verdict seam in
    /// `wayland_capture_verdict` reads them exactly like the live probe.
    struct FakeWaylandCaptureProbe {
        helper_attested: bool,
        shell_version: Option<u32>,
        version_reads: std::cell::Cell<u32>,
        kwin: KwinSwitch,
        globals: Option<WaylandCaptureGlobals>,
        portal: bool,
        x11: X11RootRead,
    }

    impl FakeWaylandCaptureProbe {
        fn new(helper_attested: bool, shell_version: Option<u32>) -> Self {
            Self {
                helper_attested,
                shell_version,
                version_reads: std::cell::Cell::new(0),
                kwin: KwinSwitch::Off,
                globals: None,
                portal: false,
                x11: X11RootRead::Unreachable,
            }
        }
    }

    impl WaylandCaptureProbe for FakeWaylandCaptureProbe {
        fn gnome_helper_attested(&self) -> bool {
            self.helper_attested
        }
        fn running_shell_major_version(&self) -> Option<u32> {
            self.version_reads.set(self.version_reads.get() + 1);
            self.shell_version
        }
        fn kwin_switch(&self) -> KwinSwitch {
            self.kwin.clone()
        }
        fn wayland_globals(&self) -> Option<WaylandCaptureGlobals> {
            self.globals
        }
        fn portal_screenshot(&self) -> bool {
            self.portal
        }
        fn x11_root(&self) -> X11RootRead {
            self.x11
        }
    }

    #[test]
    fn the_health_path_selects_the_gnome_50_portal_verdict_over_every_other_tier() {
        // Every later tier would describe a different path: if the verdict
        // stopped consulting the attested helper — or ran after the KWin
        // switch like the pre-fix ordering — this test would pass for the
        // wrong reason.
        let probe = FakeWaylandCaptureProbe {
            kwin: KwinSwitch::On(KwinEntry::Current),
            globals: Some(WaylandCaptureGlobals {
                screencopy: true,
                wl_shm: true,
                ..Default::default()
            }),
            portal: true,
            x11: X11RootRead::Readable,
            ..FakeWaylandCaptureProbe::new(true, Some(50))
        };
        let entry = wayland_capture_verdict(&probe);
        assert_eq!(entry.status, CheckStatus::Pass);
        assert_eq!(entry.name, NAME_SCREEN_CAPTURE_CAPABILITY);
        // The verdict must name the portal capture path the driver now
        // routes to, and must not resurrect the old refusal wording.
        assert!(
            entry.message.contains("xdg-desktop-portal Screenshot")
                && entry.message.contains("one consent prompt per session"),
            "{}",
            entry.message
        );
        assert!(
            !entry.message.contains("capture are refused"),
            "{}",
            entry.message
        );
        // The version is read exactly once, because the helper is attested.
        assert_eq!(probe.version_reads.get(), 1);
    }

    #[test]
    fn the_shell_version_is_only_read_when_the_helper_is_attested() {
        let probe = FakeWaylandCaptureProbe {
            portal: true,
            ..FakeWaylandCaptureProbe::new(false, Some(50))
        };
        let entry = wayland_capture_verdict(&probe);
        // Without an attested helper the GnomeHelper route falls through
        // and the portal tier describes what capture does.
        assert_eq!(entry.status, CheckStatus::Pass);
        assert!(
            entry.message.contains("capture will go through the portal"),
            "{}",
            entry.message
        );
        assert_eq!(probe.version_reads.get(), 0);
    }

    #[test]
    fn an_unreadable_shell_version_keeps_the_tier_cascade() {
        let probe = FakeWaylandCaptureProbe {
            globals: Some(WaylandCaptureGlobals {
                screencopy: true,
                wl_shm: true,
                ..Default::default()
            }),
            ..FakeWaylandCaptureProbe::new(true, None)
        };
        let entry = wayland_capture_verdict(&probe);
        assert_eq!(entry.status, CheckStatus::Pass);
        assert!(
            entry
                .message
                .contains("zwlr_screencopy_manager_v1 + wl_shm advertised"),
            "{}",
            entry.message
        );
        assert_eq!(probe.version_reads.get(), 1);
    }

    #[test]
    fn gnome_45_through_49_with_the_attested_helper_keeps_the_tier_cascade() {
        for version in [45, 46, 47, 48, 49] {
            let probe = FakeWaylandCaptureProbe {
                portal: true,
                ..FakeWaylandCaptureProbe::new(true, Some(version))
            };
            let entry = wayland_capture_verdict(&probe);
            assert_eq!(entry.status, CheckStatus::Pass);
            assert!(
                entry.message.contains("capture will go through the portal"),
                "GNOME {version}: {}",
                entry.message
            );
        }
    }

    #[test]
    fn the_refusal_message_names_the_observed_shell_major() {
        // The gate stays at >= 50, but the message must name the Shell
        // actually running, not a hardcoded 50.
        let probe = FakeWaylandCaptureProbe::new(true, Some(51));
        let entry = wayland_capture_verdict(&probe);
        assert_eq!(entry.status, CheckStatus::Fail);
        assert!(
            entry.message.contains("GNOME Shell 51"),
            "{}",
            entry.message
        );
        assert!(
            !entry.message.contains("GNOME Shell 50"),
            "{}",
            entry.message
        );
    }

    #[test]
    fn kwin_capture_on_is_reported_as_the_first_capture_tier() {
        let message = kwin_message(KwinEntry::Current);
        assert!(!message.contains("6.7 and older"), "{message}");
    }

    #[test]
    fn kwin_capture_on_with_another_executables_entry_says_to_turn_it_on_again() {
        let path = "/home/u/.local/share/applications/ai.cua.driver.desktop";
        let message = kwin_message(KwinEntry::Other(path.into()));
        assert!(
            message.ends_with(&format!(
                " The desktop entry {path} names another executable, so {TURN_ON_AGAIN}"
            )),
            "{message}"
        );
    }

    #[test]
    fn kwin_capture_on_without_a_desktop_entry_says_to_turn_it_on_again() {
        let message = kwin_message(KwinEntry::Missing);
        assert!(
            message.ends_with(&format!(
                " There is no desktop entry for it, so {TURN_ON_AGAIN}"
            )),
            "{message}"
        );
    }

    #[test]
    fn kwin_capture_on_with_an_entry_missing_the_grants_says_to_turn_it_on_again() {
        let path = "/home/u/.local/share/applications/ai.cua.driver.desktop";
        let message = kwin_message(KwinEntry::Ungranted(path.into()));
        assert!(
            message.ends_with(&format!(
                " The desktop entry {path} doesn't grant window management \
                 and ScreenShot2, so {TURN_ON_AGAIN}"
            )),
            "{message}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn kwin_capture_on_with_an_edited_but_granting_entry_reports_no_problem() {
        use crate::wayland::kwin_access::{classify, desktop_entry};
        let exe = std::path::Path::new("/opt/cua/cua-driver");
        let edited = desktop_entry(exe)
            .unwrap()
            .replace("Name=Cua Driver", "Name=My Driver\nComment=mine");
        let path = std::path::PathBuf::from("/home/u/ai.cua.driver.desktop");
        let message = kwin_message(kwin_entry(classify(path, &edited, exe)));
        assert!(!message.contains("6.7 and older"), "{message}");
    }

    #[test]
    fn kwin_capture_off_leaves_capture_to_the_native_tiers() {
        assert!(kwin_capture_first(&KwinSwitch::Off).is_none());
    }

    #[test]
    fn wayland_backend_passes_on_non_wlroots_when_portal_libei_backend_is_reachable() {
        let snap = WaylandManagers {
            foreign_toplevel: false,
            screencopy: false,
            ext_image_copy_capture: false,
            ext_output_image_capture_source: false,
            virtual_pointer: false,
            wl_shm: true,
        };

        let entry = classify_wayland_backend(&snap, true, true, true);

        assert_eq!(entry.status, CheckStatus::Pass);
        assert!(entry.message.contains("portal/libei"), "{}", entry.message);
        assert!(entry.message.contains("RemoteDesktop"), "{}", entry.message);
    }

    #[test]
    fn wayland_backend_fails_on_non_wlroots_when_portal_libei_backend_is_unreachable() {
        let snap = WaylandManagers {
            foreign_toplevel: false,
            screencopy: false,
            ext_image_copy_capture: false,
            ext_output_image_capture_source: false,
            virtual_pointer: false,
            wl_shm: true,
        };

        let entry = classify_wayland_backend(&snap, true, false, false);

        assert_eq!(entry.status, CheckStatus::Fail);
        assert!(entry.message.contains("portal/libei"), "{}", entry.message);
        assert!(entry
            .hint
            .as_deref()
            .unwrap_or("")
            .contains("xdg-desktop-portal"));
    }

    #[test]
    fn wayland_backend_fails_closed_when_portal_input_cannot_target_a_window() {
        let snap = WaylandManagers {
            foreign_toplevel: false,
            screencopy: false,
            ext_image_copy_capture: false,
            ext_output_image_capture_source: false,
            virtual_pointer: false,
            wl_shm: true,
        };

        let entry = classify_wayland_backend(&snap, true, true, false);

        assert_eq!(entry.status, CheckStatus::Fail);
        assert!(
            entry.message.contains("target-activation"),
            "{}",
            entry.message
        );
        assert!(
            entry.message.contains("wrong application"),
            "{}",
            entry.message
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
