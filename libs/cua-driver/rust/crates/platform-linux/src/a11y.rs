// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Switch on Chromium / Electron accessibility for the whole desktop session.
//!
//! Chromium — and therefore every Electron, CEF, and Chrome-based app — ships
//! its accessibility tree disabled and only builds it once it believes an
//! assistive technology is listening. It decides that by watching the
//! freedesktop accessibility status published on the session bus: the
//! `org.a11y.Bus` service exposes an `org.a11y.Status` interface whose
//! `ScreenReaderEnabled` property is the signal. Until that property is true a
//! Chromium window registers either nothing or an empty application on the
//! AT-SPI registry, so [`crate::atspi`] walks an empty tree and
//! `get_window_state` reports the app as having no elements — it is invisible
//! to the driver. Electron apps shipped as AppImages behave identically; they
//! embed the same Chromium.
//!
//! A real screen reader turns the Chromium signal on. Doing that ourselves is
//! unsafe on GNOME and COSMIC: their session services treat the signal as a user
//! request and launch Orca. Those desktops therefore get only the generic
//! `IsEnabled` signal by default. Cinnamon cannot safely receive even that
//! reduced signal: its settings daemon derives toolkit accessibility from the
//! screen-reader setting and can enter a high-frequency settings write loop when
//! they disagree. Cinnamon therefore receives no advertisement by default.
//! Other desktops retain the Chromium signal for compatibility, and a caller
//! can choose either policy explicitly with `CUA_DRIVER_RS_A11Y_ADVERTISE_MODE`.
//!
//! The desktop comes from `XDG_CURRENT_DESKTOP` and its fallbacks. An MCP host
//! that starts the driver with a reduced environment (Codex does) drops all of
//! them, so without a name the session bus is asked which desktop shell owns
//! its well-known name before any policy is chosen.
//!
//! Everything here is best-effort. A session without an accessibility bus (some
//! headless or minimal setups) just yields an error we log and ignore; enabling
//! accessibility must never be able to fail daemon startup.

use std::sync::Once;

use anyhow::{anyhow, Context};
use atspi::zbus;

/// Well-known session-bus name of the freedesktop accessibility-bus launcher,
/// which also carries the session's accessibility status.
const ACCESSIBILITY_BUS_SERVICE: &str = "org.a11y.Bus";
/// Object on [`ACCESSIBILITY_BUS_SERVICE`] exposing `org.a11y.Status`.
const ACCESSIBILITY_BUS_OBJECT: &str = "/org/a11y/bus";
/// Interface holding the session's accessibility-enabled / screen-reader flags.
const ACCESSIBILITY_STATUS_INTERFACE: &str = "org.a11y.Status";
/// Property Chromium watches to decide whether to build its AT-SPI tree.
const SCREEN_READER_ENABLED_PROPERTY: &str = "ScreenReaderEnabled";
/// Companion property GTK/Qt watch to load their AT-SPI bridges.
const ACCESSIBILITY_IS_ENABLED_PROPERTY: &str = "IsEnabled";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AdvertiseMode {
    All,
    IsEnabledOnly,
    None,
}

/// Advertise an assistive technology to the session exactly once per daemon
/// process, so Chromium/Electron (including Electron AppImages), GTK, and Qt
/// expose their accessibility trees to [`crate::atspi`]. Idempotent and
/// best-effort: repeated calls do nothing, and any failure is logged and
/// swallowed so it can never block startup.
pub fn ensure_chromium_accessibility_enabled() {
    static ADVERTISED: Once = Once::new();
    ADVERTISED.call_once(|| {
        let disabled = std::env::var_os("CUA_DRIVER_RS_DISABLE_A11Y_ADVERTISE").is_some();
        let configured = std::env::var("CUA_DRIVER_RS_A11Y_ADVERTISE_MODE").ok();
        let desktop = std::env::var("XDG_CURRENT_DESKTOP")
            .or_else(|_| std::env::var("XDG_SESSION_DESKTOP"))
            .or_else(|_| std::env::var("DESKTOP_SESSION"))
            .ok()
            .filter(|desktop| !desktop.trim().is_empty());
        // An explicit opt-out never needs the session bus. With no desktop
        // name the default is never `None`, so this tests only the opt-outs.
        if advertise_mode_from(disabled, configured.as_deref(), None) == AdvertiseMode::None {
            tracing::debug!(
                "accessibility advertisement disabled; leaving session status untouched"
            );
            return;
        }
        if let Err(error) = advertise_accessibility_to_session(disabled, configured, desktop) {
            tracing::debug!(
                "skipped advertising accessibility to the session \
                 (Chromium/Electron trees may stay empty): {error:#}"
            );
        }
    });
}

fn advertise_accessibility_to_session(
    disabled: bool,
    configured: Option<String>,
    desktop: Option<String>,
) -> anyhow::Result<()> {
    // The daemon's tokio runtime is already driving this thread when the tool
    // registry is built, and `block_on` panics if called from within a runtime.
    // Run the one-shot bus work on a dedicated OS thread that owns a small
    // runtime of its own, then join it — no nesting, torn down once it returns.
    std::thread::Builder::new()
        .name("cua-a11y-advertise".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(advertise_accessibility(disabled, configured, desktop))
        })
        .context("spawning the accessibility-advertise thread")?
        .join()
        .map_err(|_| anyhow!("accessibility-advertise thread panicked"))?
}

async fn advertise_accessibility(
    disabled: bool,
    configured: Option<String>,
    desktop: Option<String>,
) -> anyhow::Result<()> {
    let session_bus = zbus::Connection::session().await?;
    let desktop = match desktop {
        Some(desktop) => Some(desktop),
        None => desktop_from_session_bus(&session_bus).await,
    };
    let mode = advertise_mode_from(disabled, configured.as_deref(), desktop.as_deref());
    if mode == AdvertiseMode::None {
        tracing::debug!(
            desktop = desktop.as_deref().unwrap_or("unknown"),
            "accessibility advertisement disabled; leaving session status untouched"
        );
        return Ok(());
    }
    let status = zbus::Proxy::new(
        &session_bus,
        ACCESSIBILITY_BUS_SERVICE,
        ACCESSIBILITY_BUS_OBJECT,
        ACCESSIBILITY_STATUS_INTERFACE,
    )
    .await?;

    // Don't clobber a screen reader the user is already running: only write when
    // a flag is currently false, so an active Orca session stays authoritative
    // and we avoid emitting a redundant PropertiesChanged.
    if mode == AdvertiseMode::All && !is_flag_set(&status, SCREEN_READER_ENABLED_PROPERTY).await {
        status
            .set_property(SCREEN_READER_ENABLED_PROPERTY, true)
            .await?;
    }
    if !is_flag_set(&status, ACCESSIBILITY_IS_ENABLED_PROPERTY).await {
        status
            .set_property(ACCESSIBILITY_IS_ENABLED_PROPERTY, true)
            .await?;
    }
    Ok(())
}

fn advertise_mode_from(
    disabled: bool,
    configured: Option<&str>,
    desktop: Option<&str>,
) -> AdvertiseMode {
    if disabled {
        return AdvertiseMode::None;
    }
    match configured
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("all") => AdvertiseMode::All,
        Some("is_enabled_only") => AdvertiseMode::IsEnabledOnly,
        Some("none") => AdvertiseMode::None,
        Some(other) => {
            tracing::warn!(
                mode = other,
                "unknown CUA_DRIVER_RS_A11Y_ADVERTISE_MODE; using desktop default"
            );
            desktop_default_mode(desktop)
        }
        None => desktop_default_mode(desktop),
    }
}

fn desktop_default_mode(desktop: Option<&str>) -> AdvertiseMode {
    let has_desktop = |candidate: &str| {
        desktop.is_some_and(|desktop| {
            desktop
                .split([':', ';'])
                .map(str::trim)
                .any(|part| part.eq_ignore_ascii_case(candidate))
        })
    };

    // Cinnamon mirrors its GNOME and Cinnamon accessibility schemas and
    // recomputes toolkit accessibility from the assistive-technology toggles.
    // Advertising only IsEnabled can therefore livelock the settings daemons,
    // while advertising ScreenReaderEnabled launches Orca. Fail closed.
    if has_desktop("cinnamon") || has_desktop("x-cinnamon") {
        AdvertiseMode::None
    } else if has_desktop("gnome") || has_desktop("cosmic") {
        AdvertiseMode::IsEnabledOnly
    } else {
        AdvertiseMode::All
    }
}

/// Session-bus names whose owner identifies the desktop shell, checked in
/// order, paired with the desktop name [`desktop_default_mode`] understands.
/// Cinnamon comes first so a session owning several takes its stricter policy.
const DESKTOP_BUS_NAMES: [(&str, &str); 3] = [
    ("org.Cinnamon", "X-Cinnamon"),
    ("org.gnome.Shell", "GNOME"),
    ("com.system76.CosmicSettingsDaemon", "COSMIC"),
];

/// Name the desktop from the shell that owns a well-known name on the
/// session bus, for a daemon whose environment carries no desktop name.
async fn desktop_from_session_bus(session_bus: &zbus::Connection) -> Option<String> {
    let dbus = zbus::fdo::DBusProxy::new(session_bus).await.ok()?;
    let mut owned = Vec::new();
    for (name, _) in DESKTOP_BUS_NAMES {
        let Ok(bus_name) = zbus::names::BusName::try_from(name) else {
            continue;
        };
        if dbus.name_has_owner(bus_name).await.unwrap_or(false) {
            owned.push(name);
        }
    }
    desktop_from_owned_names(&owned).map(str::to_owned)
}

fn desktop_from_owned_names(owned: &[&str]) -> Option<&'static str> {
    DESKTOP_BUS_NAMES
        .iter()
        .find(|(name, _)| owned.contains(name))
        .map(|(_, desktop)| *desktop)
}

/// Read a boolean status property, treating an unreadable property as unset so
/// the caller falls through to writing it.
async fn is_flag_set(status: &zbus::Proxy<'_>, property: &str) -> bool {
    status.get_property::<bool>(property).await.unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::{advertise_mode_from, desktop_from_owned_names, AdvertiseMode};

    #[test]
    fn gnome_without_desktop_env_does_not_claim_a_screen_reader() {
        // Codex starts MCP servers without XDG_CURRENT_DESKTOP (#7600); the
        // GNOME Shell bus name must still select the GNOME policy.
        let desktop = desktop_from_owned_names(&["org.gnome.Shell"]);
        assert_eq!(desktop, Some("GNOME"));
        assert_eq!(
            advertise_mode_from(false, None, desktop),
            AdvertiseMode::IsEnabledOnly
        );
    }

    #[test]
    fn cinnamon_and_cosmic_bus_names_select_their_policies() {
        let cinnamon = desktop_from_owned_names(&["org.gnome.Shell", "org.Cinnamon"]);
        assert_eq!(
            advertise_mode_from(false, None, cinnamon),
            AdvertiseMode::None
        );
        let cosmic = desktop_from_owned_names(&["com.system76.CosmicSettingsDaemon"]);
        assert_eq!(
            advertise_mode_from(false, None, cosmic),
            AdvertiseMode::IsEnabledOnly
        );
        assert_eq!(desktop_from_owned_names(&["org.kde.KWin"]), None);
    }

    #[test]
    fn gnome_default_does_not_claim_a_screen_reader() {
        assert_eq!(
            advertise_mode_from(false, None, Some("ubuntu:GNOME")),
            AdvertiseMode::IsEnabledOnly
        );
    }

    #[test]
    fn cosmic_default_does_not_claim_a_screen_reader() {
        assert_eq!(
            advertise_mode_from(false, None, Some("COSMIC")),
            AdvertiseMode::IsEnabledOnly
        );
        assert_eq!(
            advertise_mode_from(false, None, Some("pop:COSMIC")),
            AdvertiseMode::IsEnabledOnly
        );
    }

    #[test]
    fn cinnamon_default_leaves_accessibility_status_untouched() {
        for desktop in ["Cinnamon", "X-Cinnamon", "LinuxMint:X-Cinnamon"] {
            assert_eq!(
                advertise_mode_from(false, None, Some(desktop)),
                AdvertiseMode::None,
                "desktop={desktop}"
            );
        }
    }

    #[test]
    fn cinnamon_safety_wins_in_composite_desktop_names() {
        assert_eq!(
            advertise_mode_from(false, None, Some("GNOME:X-Cinnamon")),
            AdvertiseMode::None
        );
    }

    #[test]
    fn non_gnome_default_preserves_chromium_compatibility() {
        assert_eq!(
            advertise_mode_from(false, None, Some("KDE")),
            AdvertiseMode::All
        );
    }

    #[test]
    fn explicit_mode_overrides_desktop_default() {
        assert_eq!(
            advertise_mode_from(false, Some("all"), Some("GNOME")),
            AdvertiseMode::All
        );
        assert_eq!(
            advertise_mode_from(false, Some("is_enabled_only"), Some("KDE")),
            AdvertiseMode::IsEnabledOnly
        );
        assert_eq!(
            advertise_mode_from(false, Some("none"), Some("KDE")),
            AdvertiseMode::None
        );
    }

    #[test]
    fn legacy_disable_wins_over_explicit_mode() {
        assert_eq!(
            advertise_mode_from(true, Some("all"), Some("KDE")),
            AdvertiseMode::None
        );
    }
}
