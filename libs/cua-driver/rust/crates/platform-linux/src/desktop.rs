// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The session's desktop, classified from the environment once. Route
//! choices read [`desktop`] instead of re-reading `WAYLAND_DISPLAY`, the
//! native-Wayland switch or a compositor's socket variable.

use std::ffi::OsString;
use std::sync::{PoisonError, RwLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Desktop {
    /// No `WAYLAND_DISPLAY`: the X11 routes.
    X11,
    /// A Wayland session without the native backend, because
    /// [`ENABLE_WAYLAND_ENV`] turns it off or the compositor is not one it is
    /// on by default for: input takes the X11 routes through XWayland.
    XWayland(Compositor),
    /// A Wayland session with the native backend: by default on Hyprland,
    /// GNOME, KDE, Sway, niri and the Cua compositors, or on any compositor
    /// when [`ENABLE_WAYLAND_ENV`] turns it on.
    Wayland(Compositor),
}

/// The compositor a Wayland session names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compositor {
    /// `CUA_INJECT_SOCKET` is set: input goes to the nested cua-compositor
    /// and no host adapter applies.
    Injected,
    Hyprland,
    /// `NIRI_SOCKET` is set. Until [`Desktop::attested`], it may name
    /// another session's niri.
    Niri,
    Other,
}

impl Desktop {
    pub fn compositor(self) -> Option<Compositor> {
        match self {
            Desktop::X11 => None,
            Desktop::XWayland(compositor) | Desktop::Wayland(compositor) => Some(compositor),
        }
    }

    /// This desktop once niri's IPC attestation has run. An attested niri
    /// wins over a Hyprland signature it inherited; a `NIRI_SOCKET` that is
    /// not this session's niri names [`Compositor::Other`]. Probes niri's
    /// socket when one is set, so only choices that differ on niri call it.
    #[cfg(target_os = "linux")]
    pub fn attested(self) -> Desktop {
        match self {
            Desktop::Wayland(compositor)
                if compositor != Compositor::Injected && crate::wayland::niri::is_session() =>
            {
                Desktop::Wayland(Compositor::Niri)
            }
            Desktop::Wayland(Compositor::Niri) => Desktop::Wayland(Compositor::Other),
            desktop => desktop,
        }
    }
}

/// Name of the env var that turns the native Wayland backend on (`1`) or off
/// (`0`) whatever the compositor. Unset, the compositor decides.
pub const ENABLE_WAYLAND_ENV: &str = "CUA_DRIVER_RS_ENABLE_WAYLAND";

static DESKTOP: RwLock<Option<Desktop>> = RwLock::new(None);

/// This session's desktop, classified on first use.
pub fn desktop() -> Desktop {
    let known = *DESKTOP.read().unwrap_or_else(PoisonError::into_inner);
    known.unwrap_or_else(reclassify)
}

/// Classify again after this process rewrote its display variables, as the
/// nested session does once it has started.
pub(crate) fn reclassify() -> Desktop {
    let desktop = classify(
        |name| std::env::var_os(name),
        hyprland_serves_display,
        gnome_shell_on_bus,
    );
    *DESKTOP.write().unwrap_or_else(PoisonError::into_inner) = Some(desktop);
    desktop
}

/// The explicit choice [`ENABLE_WAYLAND_ENV`] makes, whatever the session.
/// `None` leaves it to the compositor. Whether this session takes the native
/// backend is [`desktop`]'s answer, not this one.
pub fn wayland_choice() -> Option<bool> {
    choice(std::env::var(ENABLE_WAYLAND_ENV).ok().as_deref())
}

/// What `value` of [`ENABLE_WAYLAND_ENV`] chooses: off for `0` or `false`,
/// nothing when empty, on for anything else.
fn choice(value: Option<&str>) -> Option<bool> {
    let value = value?.trim();
    (!value.is_empty()).then(|| value != "0" && !value.eq_ignore_ascii_case("false"))
}

/// Whether a live Hyprland instance serves `WAYLAND_DISPLAY`.
fn hyprland_serves_display() -> bool {
    #[cfg(target_os = "linux")]
    {
        crate::wayland::hyprland::serves_wayland_display()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Whether GNOME Shell is on the session bus.
fn gnome_shell_on_bus() -> bool {
    #[cfg(target_os = "linux")]
    {
        crate::wayland::shell_helper::shell_on_bus()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Whether `desktops`, a colon-separated `XDG_CURRENT_DESKTOP`, lists `name`.
pub(crate) fn lists_desktop(desktops: &str, name: &str) -> bool {
    desktops
        .split(':')
        .any(|desktop| desktop.trim().eq_ignore_ascii_case(name))
}

/// `hyprland_serves_display` is asked only when a desktop name is the one sign
/// of Hyprland, and `gnome_shell_on_bus` only when `XDG_CURRENT_DESKTOP` is
/// missing and nothing else tells.
fn classify(
    var: impl Fn(&str) -> Option<OsString>,
    hyprland_serves_display: impl FnOnce() -> bool,
    gnome_shell_on_bus: impl FnOnce() -> bool,
) -> Desktop {
    if var("WAYLAND_DISPLAY").is_none() {
        return Desktop::X11;
    }
    let text = |name| var(name).and_then(|value| value.into_string().ok());
    let set = |name| var(name).is_some_and(|value| !value.is_empty());
    // A Hyprland session whose HYPRLAND_INSTANCE_SIGNATURE is unset or empty
    // (for example a service started before the compositor) still names
    // itself in the desktop variables. Without reachable IPC (for example in a
    // sandbox) the name alone would only cost it the generic Wayland routes.
    let names_hyprland = |name| text(name).is_some_and(|value| lists_desktop(&value, "hyprland"));
    let compositor = if text("CUA_INJECT_SOCKET").is_some_and(|socket| !socket.is_empty()) {
        Compositor::Injected
    } else if set("HYPRLAND_INSTANCE_SIGNATURE") {
        Compositor::Hyprland
    } else if set("NIRI_SOCKET") {
        Compositor::Niri
    } else if (names_hyprland("XDG_CURRENT_DESKTOP") || names_hyprland("XDG_SESSION_DESKTOP"))
        && hyprland_serves_display()
    {
        Compositor::Hyprland
    } else {
        Compositor::Other
    };
    let native = choice(text(ENABLE_WAYLAND_ENV).as_deref())
        .unwrap_or_else(|| on_by_default(&var, compositor, gnome_shell_on_bus));
    if native {
        Desktop::Wayland(compositor)
    } else {
        Desktop::XWayland(compositor)
    }
}

/// Whether the native backend is on without [`ENABLE_WAYLAND_ENV`]: only on
/// the compositors it is verified on. Sway, GNOME, KDE and Umbriel are
/// [`Compositor::Other`] and are told apart here.
fn on_by_default(
    var: &impl Fn(&str) -> Option<OsString>,
    compositor: Compositor,
    gnome_shell_on_bus: impl FnOnce() -> bool,
) -> bool {
    let text = |name| {
        var(name)
            .and_then(|value| value.into_string().ok())
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty())
    };
    // An empty WAYLAND_DISPLAY names no compositor to connect to.
    if text("WAYLAND_DISPLAY").is_none() {
        return false;
    }
    if compositor == Compositor::Injected {
        return true;
    }
    // An X11 login can carry a WAYLAND_DISPLAY and socket variables left over
    // in the user service manager from an earlier Wayland login.
    if text("XDG_SESSION_TYPE").as_deref() == Some("x11") {
        return false;
    }
    if compositor != Compositor::Other
        || text("SWAYSOCK").is_some()
        || text("UMBRIEL_SOCKET").is_some()
        || names_kde_session(text("KDE_FULL_SESSION").as_deref())
    {
        return true;
    }
    let names_verified = |name| {
        text(name).is_some_and(|value| {
            // Distributions decorate these: `gnome-classic`, `plasmawayland`.
            ["gnome", "kde", "plasma"]
                .into_iter()
                .any(|desktop| value.contains(desktop))
                || ["sway", "niri", "umbriel", "cua-compositor"]
                    .into_iter()
                    .any(|desktop| lists_desktop(&value, desktop))
        })
    };
    names_verified("XDG_CURRENT_DESKTOP")
        || names_verified("XDG_SESSION_DESKTOP")
        // A service started before the login exported its variables. A session
        // that names another desktop is not asked: the user's other login may
        // own the Shell on this bus.
        || (text("XDG_CURRENT_DESKTOP").is_none() && gnome_shell_on_bus())
}

/// Whether `value` of `KDE_FULL_SESSION` says this is a Plasma session.
fn names_kde_session(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

/// Whether this is a KDE Plasma session on X11, read fresh: an explicit
/// `XDG_SESSION_TYPE`, else `WAYLAND_DISPLAY` or `DISPLAY`, decides X11, and
/// any desktop-name variable or `KDE_FULL_SESSION` names KDE.
pub(crate) fn kde_x11() -> bool {
    kde_x11_from(|name| std::env::var_os(name))
}

fn kde_x11_from(var: impl Fn(&str) -> Option<OsString>) -> bool {
    let text = |name| var(name).and_then(|value| value.into_string().ok());
    let set = |name| text(name).is_some_and(|value| !value.trim().is_empty());
    let session_type = text("XDG_SESSION_TYPE");
    let explicit_x11 = session_type
        .as_deref()
        .is_some_and(|value| value.eq_ignore_ascii_case("x11"));
    let explicit_wayland = session_type
        .as_deref()
        .is_some_and(|value| value.eq_ignore_ascii_case("wayland"));
    if explicit_wayland || (!explicit_x11 && set("WAYLAND_DISPLAY")) {
        return false;
    }
    let names_kde = |name| {
        text(name).is_some_and(|value| {
            value.split([':', ';', ',']).map(str::trim).any(|token| {
                token.eq_ignore_ascii_case("kde") || token.eq_ignore_ascii_case("plasma")
            })
        })
    };
    let kde = names_kde("XDG_CURRENT_DESKTOP")
        || names_kde("XDG_SESSION_DESKTOP")
        || names_kde("DESKTOP_SESSION")
        || names_kde_session(text("KDE_FULL_SESSION").as_deref());
    (explicit_x11 || set("DISPLAY")) && kde
}

/// Whether this is a Cinnamon session on X11, read fresh with the same
/// session-type rules as [`kde_x11`]. Mint and Cinnamon name the desktop
/// `Cinnamon` or `X-Cinnamon`.
pub(crate) fn cinnamon_x11() -> bool {
    cinnamon_x11_from(|name| std::env::var_os(name))
}

fn cinnamon_x11_from(var: impl Fn(&str) -> Option<OsString>) -> bool {
    let text = |name| var(name).and_then(|value| value.into_string().ok());
    let set = |name| text(name).is_some_and(|value| !value.trim().is_empty());
    let session_type = text("XDG_SESSION_TYPE");
    let explicit_x11 = session_type
        .as_deref()
        .is_some_and(|value| value.eq_ignore_ascii_case("x11"));
    let explicit_wayland = session_type
        .as_deref()
        .is_some_and(|value| value.eq_ignore_ascii_case("wayland"));
    if explicit_wayland || (!explicit_x11 && set("WAYLAND_DISPLAY")) {
        return false;
    }
    let names_cinnamon = |name| {
        text(name).is_some_and(|value| {
            value.split([':', ';', ',']).map(str::trim).any(|token| {
                token.eq_ignore_ascii_case("cinnamon") || token.eq_ignore_ascii_case("x-cinnamon")
            })
        })
    };
    let cinnamon = names_cinnamon("XDG_CURRENT_DESKTOP")
        || names_cinnamon("XDG_SESSION_DESKTOP")
        || names_cinnamon("DESKTOP_SESSION");
    (explicit_x11 || set("DISPLAY")) && cinnamon
}

/// X11 desktops whose shell can crash when a new XI2 master or uinput slave
/// is hotplugged. Creating the device is itself the dangerous operation.
pub(crate) fn unsafe_mpx_hotplug_x11() -> bool {
    kde_x11() || cinnamon_x11()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(vars: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        |name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(value))
        }
    }

    fn classify_env(vars: &[(&str, &str)]) -> Desktop {
        classify(
            env(vars),
            || panic!("no Hyprland probe expected for {vars:?}"),
            || panic!("no GNOME Shell probe expected for {vars:?}"),
        )
    }

    const WAYLAND: [(&str, &str); 2] = [
        ("WAYLAND_DISPLAY", "wayland-0"),
        ("CUA_DRIVER_RS_ENABLE_WAYLAND", "1"),
    ];

    #[test]
    fn without_a_wayland_display_the_desktop_is_x11() {
        assert_eq!(classify_env(&[("DISPLAY", ":0")]), Desktop::X11);
        // No sign of a verified compositor, nor the opt-in, changes that.
        for (session, _) in VERIFIED {
            for choice in [None, Some("0"), Some("1")] {
                let mut vars = vec![("DISPLAY", ":0")];
                vars.extend(session.iter().copied());
                vars.extend(choice.map(|choice| (ENABLE_WAYLAND_ENV, choice)));
                assert_eq!(classify_env(&vars), Desktop::X11, "{vars:?}");
            }
        }
    }

    /// One session of each kind the native backend is on by default for, and
    /// the compositor it is classified as.
    const VERIFIED: &[(&[(&str, &str)], Compositor)] = &[
        (
            &[("HYPRLAND_INSTANCE_SIGNATURE", "abc")],
            Compositor::Hyprland,
        ),
        (&[("XDG_CURRENT_DESKTOP", "GNOME")], Compositor::Other),
        (
            &[("XDG_CURRENT_DESKTOP", "ubuntu:GNOME")],
            Compositor::Other,
        ),
        (
            &[("XDG_SESSION_DESKTOP", "gnome-classic")],
            Compositor::Other,
        ),
        (&[("XDG_CURRENT_DESKTOP", "KDE")], Compositor::Other),
        (
            &[("XDG_SESSION_DESKTOP", "plasmawayland")],
            Compositor::Other,
        ),
        (&[("KDE_FULL_SESSION", "true")], Compositor::Other),
        (&[("SWAYSOCK", "/run/sway.sock")], Compositor::Other),
        (&[("XDG_CURRENT_DESKTOP", "sway")], Compositor::Other),
        (&[("NIRI_SOCKET", "/run/niri.sock")], Compositor::Niri),
        (&[("XDG_CURRENT_DESKTOP", "niri")], Compositor::Other),
        (
            &[("CUA_INJECT_SOCKET", "/run/cua.sock")],
            Compositor::Injected,
        ),
        (
            &[("UMBRIEL_SOCKET", "/run/umbriel.sock")],
            Compositor::Other,
        ),
        (
            &[("XDG_CURRENT_DESKTOP", "cua-compositor")],
            Compositor::Other,
        ),
    ];

    /// The wayland-0 session `extra` describes, with `choice` as the env var.
    fn wayland_session(extra: &[(&str, &str)], choice: Option<&str>) -> Desktop {
        let mut vars = vec![("WAYLAND_DISPLAY", "wayland-0"), ("DISPLAY", ":0")];
        vars.extend(extra);
        vars.extend(choice.map(|choice| (ENABLE_WAYLAND_ENV, choice)));
        classify_env(&vars)
    }

    #[test]
    fn verified_compositors_are_native_wayland_unless_opted_out() {
        for &(session, compositor) in VERIFIED {
            for on in [None, Some(""), Some("1"), Some("true")] {
                assert_eq!(
                    wayland_session(session, on),
                    Desktop::Wayland(compositor),
                    "{session:?} {on:?}"
                );
            }
            for off in ["0", " false ", "FALSE"] {
                assert_eq!(
                    wayland_session(session, Some(off)),
                    Desktop::XWayland(compositor),
                    "{session:?} {off:?}"
                );
            }
        }
    }

    #[test]
    fn other_compositors_are_native_wayland_only_when_opted_in() {
        for session in [
            &[("XDG_CURRENT_DESKTOP", "labwc:wlroots")][..],
            &[("XDG_CURRENT_DESKTOP", "COSMIC")],
            &[("XDG_CURRENT_DESKTOP", "weston"), ("KDE_FULL_SESSION", "0")],
        ] {
            for off in [None, Some(""), Some("0"), Some(" false ")] {
                assert_eq!(
                    wayland_session(session, off),
                    Desktop::XWayland(Compositor::Other),
                    "{session:?} {off:?}"
                );
            }
            assert_eq!(
                wayland_session(session, Some("1")),
                Desktop::Wayland(Compositor::Other),
                "{session:?}"
            );
        }
    }

    #[test]
    fn an_unnamed_session_is_native_wayland_only_with_gnome_shell_on_its_bus() {
        let unnamed = [("WAYLAND_DISPLAY", "wayland-0"), ("DISPLAY", ":0")];
        let distribution = [unnamed[0], unnamed[1], ("XDG_SESSION_DESKTOP", "ubuntu")];
        for vars in [&unnamed[..], &distribution] {
            for (shell, expected) in [
                (true, Desktop::Wayland(Compositor::Other)),
                (false, Desktop::XWayland(Compositor::Other)),
            ] {
                assert_eq!(
                    classify(env(vars), || panic!("no Hyprland probe"), || shell),
                    expected,
                    "{vars:?}"
                );
            }
        }
    }

    #[test]
    fn an_x11_login_or_an_empty_wayland_display_is_never_native_by_default() {
        for &(session, compositor) in VERIFIED {
            let empty = [session, &[("WAYLAND_DISPLAY", ""), ("DISPLAY", ":0")]].concat();
            assert_eq!(
                classify_env(&empty),
                Desktop::XWayland(compositor),
                "{session:?}"
            );
            if compositor == Compositor::Injected {
                continue;
            }
            let x11 = [session, &[("XDG_SESSION_TYPE", "x11")]].concat();
            assert_eq!(
                wayland_session(&x11, None),
                Desktop::XWayland(compositor),
                "{session:?}"
            );
            assert_eq!(
                wayland_session(&x11, Some("1")),
                Desktop::Wayland(compositor),
                "{session:?}"
            );
        }
    }

    #[test]
    fn the_compositor_is_named_by_its_socket_variable_unless_input_is_injected() {
        let with =
            |extra: &[(&'static str, &'static str)]| classify_env(&[&WAYLAND[..], extra].concat());
        assert_eq!(
            with(&[("HYPRLAND_INSTANCE_SIGNATURE", "abc")]),
            Desktop::Wayland(Compositor::Hyprland)
        );
        assert_eq!(
            with(&[("NIRI_SOCKET", "/run/niri.sock")]),
            Desktop::Wayland(Compositor::Niri)
        );
        assert_eq!(
            with(&[("HYPRLAND_INSTANCE_SIGNATURE", ""), ("NIRI_SOCKET", "")]),
            Desktop::Wayland(Compositor::Other)
        );
        assert_eq!(
            with(&[
                ("CUA_INJECT_SOCKET", "/run/cua.sock"),
                ("HYPRLAND_INSTANCE_SIGNATURE", "abc"),
            ]),
            Desktop::Wayland(Compositor::Injected)
        );
        assert_eq!(
            with(&[
                ("HYPRLAND_INSTANCE_SIGNATURE", "abc"),
                ("NIRI_SOCKET", "/run/niri.sock"),
            ]),
            Desktop::Wayland(Compositor::Hyprland)
        );
    }

    #[test]
    fn a_desktop_name_is_hyprland_only_when_an_instance_serves_the_display() {
        for named in [
            &[("XDG_CURRENT_DESKTOP", "Hyprland")][..],
            &[("XDG_SESSION_DESKTOP", "Hyprland")],
            &[
                ("HYPRLAND_INSTANCE_SIGNATURE", ""),
                ("XDG_CURRENT_DESKTOP", "wlroots:hyprland"),
            ],
        ] {
            let vars = [&WAYLAND[..], named].concat();
            for (served, expected) in [(true, Compositor::Hyprland), (false, Compositor::Other)] {
                assert_eq!(
                    classify(env(&vars), || served, || panic!("no GNOME Shell probe")),
                    Desktop::Wayland(expected),
                    "{named:?}"
                );
            }
            // A name no instance backs up does not turn the backend on.
            let default = [&WAYLAND[..1], named].concat();
            for (served, expected) in [
                (true, Desktop::Wayland(Compositor::Hyprland)),
                (false, Desktop::XWayland(Compositor::Other)),
            ] {
                assert_eq!(
                    classify(env(&default), || served, || false),
                    expected,
                    "{named:?}"
                );
            }
        }
        // Any stronger evidence decides without a probe.
        for (name, value, expected) in [
            ("NIRI_SOCKET", "/run/niri.sock", Compositor::Niri),
            ("CUA_INJECT_SOCKET", "/run/cua.sock", Compositor::Injected),
            ("HYPRLAND_INSTANCE_SIGNATURE", "abc", Compositor::Hyprland),
        ] {
            let extra = [(name, value), ("XDG_CURRENT_DESKTOP", "Hyprland")];
            assert_eq!(
                classify_env(&[&WAYLAND[..], &extra].concat()),
                Desktop::Wayland(expected),
                "{name}"
            );
        }
        assert_eq!(
            classify_env(&[&WAYLAND[..], &[("XDG_CURRENT_DESKTOP", "GNOME")]].concat()),
            Desktop::Wayland(Compositor::Other)
        );
        assert_eq!(
            classify_env(&[("XDG_CURRENT_DESKTOP", "Hyprland")]),
            Desktop::X11
        );
    }

    #[test]
    fn kde_on_x11_is_named_by_any_desktop_variable_unless_the_session_is_wayland() {
        let kde_x11 = |vars: &[(&str, &str)]| kde_x11_from(env(vars));
        let table: &[(&[(&str, &str)], bool)] = &[
            (
                &[
                    ("XDG_SESSION_TYPE", "x11"),
                    ("XDG_CURRENT_DESKTOP", "KDE"),
                    ("DISPLAY", ":0"),
                ],
                true,
            ),
            (
                &[
                    ("XDG_SESSION_TYPE", "x11"),
                    ("XDG_CURRENT_DESKTOP", "KDE"),
                    ("DISPLAY", ":0"),
                    ("WAYLAND_DISPLAY", "wayland-0"),
                ],
                true,
            ),
            (
                &[
                    ("XDG_SESSION_DESKTOP", "plasma"),
                    ("KDE_FULL_SESSION", "true"),
                    ("DISPLAY", ":1"),
                ],
                true,
            ),
            (
                &[("DESKTOP_SESSION", "ubuntu;KDE"), ("DISPLAY", ":0")],
                true,
            ),
            (&[("KDE_FULL_SESSION", " Yes "), ("DISPLAY", ":0")], true),
            (
                &[
                    ("XDG_SESSION_TYPE", "wayland"),
                    ("XDG_CURRENT_DESKTOP", "KDE"),
                    ("KDE_FULL_SESSION", "true"),
                    ("DISPLAY", ":0"),
                ],
                false,
            ),
            (
                &[
                    ("XDG_CURRENT_DESKTOP", "KDE"),
                    ("DISPLAY", ":0"),
                    ("WAYLAND_DISPLAY", "wayland-0"),
                ],
                false,
            ),
            (
                &[
                    ("XDG_CURRENT_DESKTOP", "KDE"),
                    ("DISPLAY", ":0"),
                    ("WAYLAND_DISPLAY", " "),
                ],
                true,
            ),
            (
                &[
                    ("XDG_SESSION_TYPE", "x11"),
                    ("XDG_CURRENT_DESKTOP", "GNOME"),
                    ("DISPLAY", ":0"),
                ],
                false,
            ),
            (&[("XDG_CURRENT_DESKTOP", "KDE")], false),
            (
                &[("XDG_SESSION_TYPE", "x11"), ("XDG_CURRENT_DESKTOP", "KDE")],
                true,
            ),
            (&[("KDE_FULL_SESSION", "0"), ("DISPLAY", ":0")], false),
        ];
        for (vars, expected) in table {
            assert_eq!(kde_x11(vars), *expected, "{vars:?}");
        }
    }

    #[test]
    fn cinnamon_on_x11_is_named_by_any_desktop_variable_unless_the_session_is_wayland() {
        let cinnamon_x11 = |vars: &[(&str, &str)]| cinnamon_x11_from(env(vars));
        let table: &[(&[(&str, &str)], bool)] = &[
            (
                &[
                    ("XDG_SESSION_TYPE", "x11"),
                    ("XDG_CURRENT_DESKTOP", "X-Cinnamon"),
                    ("DISPLAY", ":0"),
                ],
                true,
            ),
            (
                &[
                    ("XDG_CURRENT_DESKTOP", "Cinnamon"),
                    ("DISPLAY", ":0"),
                    ("WAYLAND_DISPLAY", " "),
                ],
                true,
            ),
            (
                &[("XDG_SESSION_DESKTOP", "cinnamon"), ("DISPLAY", ":1")],
                true,
            ),
            (
                &[
                    ("DESKTOP_SESSION", "linuxmint;X-Cinnamon"),
                    ("DISPLAY", ":0"),
                ],
                true,
            ),
            (
                &[
                    ("XDG_CURRENT_DESKTOP", "LinuxMint:X-Cinnamon"),
                    ("DISPLAY", ":0"),
                ],
                true,
            ),
            (
                &[
                    ("XDG_SESSION_TYPE", "wayland"),
                    ("XDG_CURRENT_DESKTOP", "X-Cinnamon"),
                    ("DISPLAY", ":0"),
                ],
                false,
            ),
            (
                &[
                    ("XDG_CURRENT_DESKTOP", "X-Cinnamon"),
                    ("DISPLAY", ":0"),
                    ("WAYLAND_DISPLAY", "wayland-0"),
                ],
                false,
            ),
            (
                &[
                    ("XDG_SESSION_TYPE", "x11"),
                    ("XDG_CURRENT_DESKTOP", "GNOME"),
                    ("DISPLAY", ":0"),
                ],
                false,
            ),
            (&[("XDG_CURRENT_DESKTOP", "X-Cinnamon")], false),
            (
                &[
                    ("XDG_SESSION_TYPE", "x11"),
                    ("XDG_CURRENT_DESKTOP", "KDE"),
                    ("DISPLAY", ":0"),
                ],
                false,
            ),
        ];
        for (vars, expected) in table {
            assert_eq!(cinnamon_x11(vars), *expected, "{vars:?}");
        }
    }

    #[test]
    fn the_env_var_chooses_only_when_it_is_not_empty() {
        for (value, expected) in [
            (None, None),
            (Some(""), None),
            (Some("  "), None),
            (Some(" 0 "), Some(false)),
            (Some("FALSE"), Some(false)),
            (Some("1"), Some(true)),
            (Some("yes"), Some(true)),
        ] {
            assert_eq!(choice(value), expected, "{value:?}");
        }
    }
}
