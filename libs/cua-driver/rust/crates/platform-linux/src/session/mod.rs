// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The backend is a policy choice. Compositor identity is established once
//! from the peers serving this display, never from the order of environment
//! variables or from which adapter happened to return data first.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

#[cfg(target_os = "linux")]
mod attest;
#[cfg(target_os = "linux")]
pub(crate) mod nested;

pub const ENABLE_WAYLAND_ENV: &str = "CUA_DRIVER_RS_ENABLE_WAYLAND";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    X11,
    XWayland,
    Wayland,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compositor {
    Mutter,
    KWin,
    Hyprland,
    Sway,
    Niri,
    Umbriel,
    Injected,
    Generic,
}

impl Compositor {
    pub fn name(self) -> &'static str {
        match self {
            Self::Mutter => "GNOME Mutter",
            Self::KWin => "KWin",
            Self::Hyprland => "Hyprland",
            Self::Sway => "Sway",
            Self::Niri => "niri",
            Self::Umbriel => "Umbriel",
            Self::Injected => "cua-compositor",
            Self::Generic => "Wayland",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessInstance {
    pub pid: u32,
    pub start_time: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attestation {
    Proven {
        peer: ProcessInstance,
        by: Proof,
    },
    Unclaimed,
    Unproven {
        claimed: Option<Compositor>,
        reason: &'static str,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proof {
    Ipc,
    BusOwner,
    KWinWrapper,
}

/// Values are read together and stay private. Session diagnostics must never
/// print the contents of this map (in particular, sockets or bus addresses).
#[derive(Clone, Default)]
pub(crate) struct Endpoints(std::collections::BTreeMap<&'static str, OsString>);

impl Endpoints {
    fn read(var: impl Fn(&str) -> Option<OsString>) -> Self {
        Self(
            cua_driver_core::session_env::LINUX_SESSION_ENV
                .iter()
                .filter_map(|&key| var(key).filter(|v| !v.is_empty()).map(|value| (key, value)))
                .collect(),
        )
    }

    pub(crate) fn text(&self, key: &str) -> Option<&str> {
        self.0.get(key)?.to_str()
    }

    pub(crate) fn path(&self, key: &str) -> Option<PathBuf> {
        self.0.get(key).map(PathBuf::from)
    }

    fn backend(&self) -> Backend {
        match self.0.contains_key("WAYLAND_DISPLAY") {
            false => Backend::X11,
            true if opted_in(self.text(ENABLE_WAYLAND_ENV)) => Backend::Wayland,
            true => Backend::XWayland,
        }
    }

    pub(crate) fn hyprland_dir(&self) -> Option<PathBuf> {
        let runtime = self.path("XDG_RUNTIME_DIR")?;
        let sig = self.text("HYPRLAND_INSTANCE_SIGNATURE")?;
        (runtime.is_absolute()
            && !matches!(sig, "." | "..")
            && sig
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')))
        .then(|| runtime.join("hypr").join(sig))
    }

    #[cfg(all(target_os = "linux", feature = "portal-input"))]
    pub(crate) fn libei_path(&self) -> anyhow::Result<Option<PathBuf>> {
        let Some(path) = self.path("LIBEI_SOCKET") else {
            return Ok(None);
        };
        if path.is_absolute() {
            return Ok(Some(path));
        }
        let runtime = self
            .path("XDG_RUNTIME_DIR")
            .filter(|d| d.is_absolute())
            .ok_or_else(|| {
                anyhow::anyhow!("relative EIS socket needs an absolute XDG_RUNTIME_DIR")
            })?;
        Ok(Some(runtime.join(path)))
    }

    pub(crate) fn wayland_path(&self) -> Option<PathBuf> {
        let display = self.path("WAYLAND_DISPLAY")?;
        if display.is_absolute() {
            return Some(display);
        }
        let dir = self.path("XDG_RUNTIME_DIR")?;
        (dir.is_absolute() && display.file_name()? == display.as_os_str())
            .then(|| dir.join(display))
    }
}

pub struct LinuxSession {
    pub generation: u64,
    pub backend: Backend,
    pub compositor: Option<Compositor>,
    pub attestation: Attestation,
    pub(crate) endpoints: Endpoints,
    pub(crate) display_peer: Option<ProcessInstance>,
}

impl LinuxSession {
    pub(crate) fn detect(generation: u64) -> Self {
        let endpoints = Endpoints::read(|key| std::env::var_os(key));
        let backend = endpoints.backend();
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut session = Self {
            generation,
            backend,
            compositor: (backend != Backend::X11).then_some(Compositor::Generic),
            attestation: Attestation::Unclaimed,
            endpoints,
            display_peer: None,
        };
        #[cfg(target_os = "linux")]
        if backend != Backend::X11 {
            attest::detect(&mut session);
        }
        session
    }

    #[cfg(test)]
    pub(crate) fn fixture(backend: Backend, compositor: Compositor) -> Self {
        Self {
            backend,
            compositor: (backend != Backend::X11).then_some(compositor),
            generation: 1,
            attestation: Attestation::Unclaimed,
            endpoints: Endpoints::default(),
            display_peer: None,
        }
    }

    pub fn native(&self) -> Option<Compositor> {
        (self.backend == Backend::Wayland)
            .then_some(self.compositor)
            .flatten()
    }

    pub fn unproven(&self) -> Option<&'static str> {
        match self.attestation {
            Attestation::Unproven { reason, .. } => Some(reason),
            _ => None,
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn owns(&self, compositor: Compositor, pid: u32) -> bool {
        self.compositor == Some(compositor)
            && matches!(self.attestation,
            Attestation::Proven {peer, ..} if peer.pid == pid && peer.alive())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn verify_peer(&self, fd: std::os::fd::RawFd) -> anyhow::Result<()> {
        let expected = self
            .display_peer
            .ok_or_else(|| anyhow::anyhow!("desktop_unavailable: no Wayland peer"))?;
        anyhow::ensure!(
            attest::instance(fd) == Some(expected),
            "window_identity_stale: compositor process changed"
        );
        Ok(())
    }
}

pub fn current() -> Arc<LinuxSession> {
    crate::runtime::current().session.clone()
}

pub fn backend() -> Backend {
    current().backend
}

pub fn native_is(compositor: Compositor) -> bool {
    current().native() == Some(compositor)
}

pub fn is_wayland() -> bool {
    backend() == Backend::Wayland
}

pub fn wayland_opted_in() -> bool {
    opted_in(current().endpoints.text(ENABLE_WAYLAND_ENV))
}

fn opted_in(value: Option<&str>) -> bool {
    value.is_some_and(|s| {
        let s = s.trim();
        !s.is_empty() && s != "0" && !s.eq_ignore_ascii_case("false")
    })
}

/// Whether this is a KDE Plasma session on X11, read fresh: an explicit
/// `XDG_SESSION_TYPE`, else `WAYLAND_DISPLAY` or `DISPLAY`, decides X11, and
/// any desktop-name variable or `KDE_FULL_SESSION` names KDE.
pub(crate) fn kde_x11() -> bool {
    kde_x11_from(|name| current().endpoints.0.get(name).cloned())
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
        || text("KDE_FULL_SESSION").is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        });
    (explicit_x11 || set("DISPLAY")) && kde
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

    #[test]
    fn backend_selection_is_independent_of_compositor_claims() {
        for (display, flag, expected) in [
            ("", "1", Backend::X11),
            ("wayland-1", "", Backend::XWayland),
            ("wayland-1", " 0 ", Backend::XWayland),
            ("wayland-1", "False", Backend::XWayland),
            ("wayland-1", "1", Backend::Wayland),
        ] {
            let endpoints = Endpoints::read(env(&[
                ("WAYLAND_DISPLAY", display),
                (ENABLE_WAYLAND_ENV, flag),
                ("NIRI_SOCKET", "/run/niri"),
                ("HYPRLAND_INSTANCE_SIGNATURE", "abc"),
            ]));
            assert_eq!(endpoints.backend(), expected);
        }
    }

    #[test]
    fn display_and_hyprland_paths_are_bounded_to_the_runtime_directory() {
        for name in ["../outside", "..", "abc/def"] {
            let endpoints = Endpoints::read(env(&[
                ("WAYLAND_DISPLAY", name),
                ("HYPRLAND_INSTANCE_SIGNATURE", name),
                ("XDG_RUNTIME_DIR", "/run/user/42"),
            ]));
            assert!(endpoints.wayland_path().is_none());
            assert!(endpoints.hyprland_dir().is_none());
        }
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
    fn only_a_non_false_value_opts_into_native_wayland() {
        for (value, expected) in [
            (None, false),
            (Some(""), false),
            (Some(" 0 "), false),
            (Some("FALSE"), false),
            (Some("1"), true),
            (Some("yes"), true),
        ] {
            assert_eq!(opted_in(value), expected, "{value:?}");
        }
    }
}
