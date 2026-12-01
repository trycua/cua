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
//! `IsEnabled` signal by default. A daemon whose environment names no desktop
//! (one started from a system unit) treats the session as GNOME when
//! `org.gnome.Shell` has an owner on the session bus. Cinnamon cannot safely
//! receive even that reduced signal: its settings daemon derives toolkit
//! accessibility from the screen-reader setting and can enter a high-frequency settings write loop when
//! they disagree. Cinnamon therefore receives no advertisement by default.
//! Other desktops retain the Chromium signal for compatibility, and a caller
//! can choose either policy explicitly with `CUA_DRIVER_RS_A11Y_ADVERTISE_MODE`.
//!
//! Everything here is best-effort. A session without an accessibility bus (some
//! headless or minimal setups) just yields an error we log and ignore; enabling
//! accessibility must never be able to fail daemon startup.

use std::sync::Once;
use std::time::Duration;

use atspi::zbus;

/// Well-known session-bus name of the freedesktop accessibility-bus launcher,
/// which also carries the session's accessibility status.
pub(crate) const ACCESSIBILITY_BUS_SERVICE: &str = "org.a11y.Bus";
/// Object on [`ACCESSIBILITY_BUS_SERVICE`] exposing `org.a11y.Status`.
const ACCESSIBILITY_BUS_OBJECT: &str = "/org/a11y/bus";
/// Interface holding the session's accessibility-enabled / screen-reader flags.
const ACCESSIBILITY_STATUS_INTERFACE: &str = "org.a11y.Status";
/// Property Chromium watches to decide whether to build its AT-SPI tree.
const SCREEN_READER_ENABLED_PROPERTY: &str = "ScreenReaderEnabled";
/// Companion property GTK/Qt watch to load their AT-SPI bridges.
const ACCESSIBILITY_IS_ENABLED_PROPERTY: &str = "IsEnabled";
/// Bound on the session-bus question whether GNOME Shell is running.
const GNOME_SHELL_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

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
        let mode = advertise_mode_from(
            std::env::var_os("CUA_DRIVER_RS_DISABLE_A11Y_ADVERTISE").is_some(),
            std::env::var("CUA_DRIVER_RS_A11Y_ADVERTISE_MODE")
                .ok()
                .as_deref(),
            || {
                desktop_name(
                    std::env::var("XDG_CURRENT_DESKTOP")
                        .or_else(|_| std::env::var("XDG_SESSION_DESKTOP"))
                        .or_else(|_| std::env::var("DESKTOP_SESSION"))
                        .ok(),
                    gnome_shell_on_session_bus,
                )
            },
        );
        if mode == AdvertiseMode::None {
            tracing::debug!(
                "accessibility advertisement disabled; leaving session status untouched"
            );
            return;
        }
        if let Err(error) = crate::session_bus::run(advertise_accessibility(mode)) {
            tracing::debug!(
                "skipped advertising accessibility to the session \
                 (Chromium/Electron trees may stay empty): {error:#}"
            );
        }
    });
}

/// The session's desktop: the one its environment names, else GNOME when GNOME
/// Shell owns its bus name, for a daemon started from a system unit whose
/// environment names no desktop.
fn desktop_name(env: Option<String>, gnome_shell: impl FnOnce() -> bool) -> Option<String> {
    env.or_else(|| gnome_shell().then(|| "GNOME".to_owned()))
}

/// Whether `org.gnome.Shell` has an owner on the session bus, asked from a
/// thread of its own so `block_on` cannot nest in a caller's Tokio runtime.
fn gnome_shell_on_session_bus() -> bool {
    std::thread::Builder::new()
        .name("cua-a11y-desktop".into())
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()?;
            let owned = runtime.block_on(async {
                tokio::time::timeout(GNOME_SHELL_PROBE_TIMEOUT, async {
                    let bus = zbus::Connection::session().await.ok()?;
                    let dbus = zbus::fdo::DBusProxy::new(&bus).await.ok()?;
                    let shell = zbus::names::BusName::try_from("org.gnome.Shell").ok()?;
                    dbus.name_has_owner(shell).await.ok()
                })
                .await
                .ok()
                .flatten()
            });
            // A connect stuck on a full bus socket sits on the blocking pool,
            // which a plain runtime drop would wait for past the timeout.
            runtime.shutdown_background();
            owned
        })
        .ok()
        .and_then(|thread| thread.join().ok())
        .flatten()
        .unwrap_or(false)
}

async fn advertise_accessibility(mode: AdvertiseMode) -> anyhow::Result<()> {
    let session_bus = zbus::Connection::session().await?;
    advertise_accessibility_on(&session_bus, mode).await
}

async fn advertise_accessibility_on(
    session_bus: &zbus::Connection,
    mode: AdvertiseMode,
) -> anyhow::Result<()> {
    let status = zbus::Proxy::new(
        session_bus,
        ACCESSIBILITY_BUS_SERVICE,
        ACCESSIBILITY_BUS_OBJECT,
        ACCESSIBILITY_STATUS_INTERFACE,
    )
    .await?;

    // Don't clobber a screen reader the user is already running: only write when
    // a flag is currently false, so an active Orca session stays authoritative
    // and we avoid emitting a redundant PropertiesChanged.
    //
    // `ScreenReaderEnabled` is only a convenience for toolkits that wait on it: at-spi2-core 2.62 no longer has the
    // property, and a failed write there must not keep `IsEnabled` from being set, which is the flag that populates the
    // tree (#9617).
    if mode == AdvertiseMode::All && !is_flag_set(&status, SCREEN_READER_ENABLED_PROPERTY).await {
        if let Err(error) = status
            .set_property(SCREEN_READER_ENABLED_PROPERTY, true)
            .await
        {
            tracing::debug!(%error, "ScreenReaderEnabled is not writable here; setting IsEnabled only");
        }
    }
    if !is_flag_set(&status, ACCESSIBILITY_IS_ENABLED_PROPERTY).await {
        status
            .set_property(ACCESSIBILITY_IS_ENABLED_PROPERTY, true)
            .await?;
    }
    Ok(())
}

fn advertise_mode_from<D: AsRef<str>>(
    disabled: bool,
    configured: Option<&str>,
    desktop: impl FnOnce() -> Option<D>,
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
            desktop_default_mode(desktop().as_ref().map(AsRef::as_ref))
        }
        None => desktop_default_mode(desktop().as_ref().map(AsRef::as_ref)),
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

/// Read a boolean status property, treating an unreadable property as unset so
/// the caller falls through to writing it.
async fn is_flag_set(status: &zbus::Proxy<'_>, property: &str) -> bool {
    status.get_property::<bool>(property).await.unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::{advertise_accessibility_on, advertise_mode_from, desktop_name, AdvertiseMode};

    #[test]
    fn a_session_with_no_desktop_variables_but_gnome_shell_counts_as_gnome() {
        let desktop = desktop_name(None, || true);
        assert_eq!(desktop.as_deref(), Some("GNOME"));
        assert_eq!(
            advertise_mode_from(false, None, || desktop.as_deref()),
            AdvertiseMode::IsEnabledOnly
        );
        assert_eq!(desktop_name(None, || false), None);
        assert_eq!(
            desktop_name(Some("XFCE".to_owned()), || panic!(
                "the bus is asked only without a desktop variable"
            )),
            Some("XFCE".to_owned())
        );
    }

    #[test]
    fn gnome_default_does_not_claim_a_screen_reader() {
        assert_eq!(
            advertise_mode_from(false, None, || Some("ubuntu:GNOME")),
            AdvertiseMode::IsEnabledOnly
        );
    }

    #[test]
    fn cosmic_default_does_not_claim_a_screen_reader() {
        assert_eq!(
            advertise_mode_from(false, None, || Some("COSMIC")),
            AdvertiseMode::IsEnabledOnly
        );
        assert_eq!(
            advertise_mode_from(false, None, || Some("pop:COSMIC")),
            AdvertiseMode::IsEnabledOnly
        );
    }

    #[test]
    fn cinnamon_default_leaves_accessibility_status_untouched() {
        for desktop in ["Cinnamon", "X-Cinnamon", "LinuxMint:X-Cinnamon"] {
            assert_eq!(
                advertise_mode_from(false, None, || Some(desktop)),
                AdvertiseMode::None,
                "desktop={desktop}"
            );
        }
    }

    #[test]
    fn cinnamon_safety_wins_in_composite_desktop_names() {
        assert_eq!(
            advertise_mode_from(false, None, || Some("GNOME:X-Cinnamon")),
            AdvertiseMode::None
        );
    }

    #[test]
    fn non_gnome_default_preserves_chromium_compatibility() {
        assert_eq!(
            advertise_mode_from(false, None, || Some("KDE")),
            AdvertiseMode::All
        );
    }

    #[test]
    fn explicit_mode_overrides_desktop_default() {
        assert_eq!(
            advertise_mode_from(false, Some("all"), || Some("GNOME")),
            AdvertiseMode::All
        );
        assert_eq!(
            advertise_mode_from(false, Some("is_enabled_only"), || Some("KDE")),
            AdvertiseMode::IsEnabledOnly
        );
        assert_eq!(
            advertise_mode_from(false, Some("none"), || Some("KDE")),
            AdvertiseMode::None
        );
    }

    #[test]
    fn legacy_disable_wins_over_explicit_mode() {
        assert_eq!(
            advertise_mode_from(true, Some("all"), || Some("KDE")),
            AdvertiseMode::None
        );
    }

    #[test]
    fn a_disabled_or_explicit_mode_never_asks_for_the_desktop() {
        let unasked = || -> Option<&str> { panic!("the desktop is asked only for the default") };
        assert_eq!(
            advertise_mode_from(true, None, unasked),
            AdvertiseMode::None
        );
        assert_eq!(
            advertise_mode_from(false, Some("none"), unasked),
            AdvertiseMode::None
        );
        assert_eq!(
            advertise_mode_from(false, Some("all"), unasked),
            AdvertiseMode::All
        );
    }

    /// A session bus of its own, so the test touches nothing of the host's. `None` when `dbus-daemon` is not installed.
    struct PrivateBus {
        child: std::process::Child,
        address: String,
        _dir: tempfile::TempDir,
    }

    impl PrivateBus {
        fn start() -> Option<Self> {
            use std::io::BufRead as _;
            // Explicit config: a sandbox (Nix) has no session.conf, and then
            // `dbus-daemon --session` exits without printing an address.
            let dir = tempfile::tempdir().ok()?;
            let config = dir.path().join("bus.conf");
            std::fs::write(
                &config,
                format!(
                    "<busconfig><type>session</type>\
                     <listen>unix:dir={}</listen><auth>EXTERNAL</auth>\
                     <policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/>\
                     <allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>",
                    dir.path().display()
                ),
            )
            .ok()?;
            let mut child = match std::process::Command::new("dbus-daemon")
                .arg(format!("--config-file={}", config.display()))
                .args(["--nofork", "--print-address=1"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                Ok(child) => child,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
                Err(error) => panic!("private test bus: {error}"),
            };
            let mut address = String::new();
            std::io::BufReader::new(child.stdout.take()?)
                .read_line(&mut address)
                .ok()?;
            let address = address.trim().to_owned();
            assert!(!address.is_empty(), "dbus-daemon printed no address");
            Some(Self {
                child,
                address,
                _dir: dir,
            })
        }
    }

    impl Drop for PrivateBus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// `org.a11y.Status` as at-spi2-core 2.62 has it: `IsEnabled` and nothing else.
    struct StatusWithoutScreenReader {
        is_enabled: bool,
    }

    #[zbus::interface(name = "org.a11y.Status")]
    impl StatusWithoutScreenReader {
        #[zbus(property)]
        fn is_enabled(&self) -> bool {
            self.is_enabled
        }

        #[zbus(property)]
        fn set_is_enabled(&mut self, value: bool) {
            self.is_enabled = value;
        }
    }

    #[test]
    fn is_enabled_is_still_set_when_the_status_has_no_screen_reader_property() {
        let Some(bus) = PrivateBus::start() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let service = zbus::connection::Builder::address(bus.address.as_str())
                .unwrap()
                .name("org.a11y.Bus")
                .unwrap()
                .serve_at(
                    "/org/a11y/bus",
                    StatusWithoutScreenReader { is_enabled: false },
                )
                .unwrap()
                .build()
                .await
                .unwrap();
            let client = zbus::connection::Builder::address(bus.address.as_str())
                .unwrap()
                .build()
                .await
                .unwrap();
            // The default mode on KDE: it asks for ScreenReaderEnabled first.
            advertise_accessibility_on(&client, AdvertiseMode::All)
                .await
                .expect("a missing ScreenReaderEnabled must not fail the advertisement");
            let status = service
                .object_server()
                .interface::<_, StatusWithoutScreenReader>("/org/a11y/bus")
                .await
                .unwrap();
            assert!(status.get().await.is_enabled, "IsEnabled was not set");
        });
    }
}
