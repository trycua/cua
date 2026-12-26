// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure `WAYLAND_DISPLAY` socket-path validation and missing-display
//! diagnostics shared by Linux compositor IPC and `list_windows`.
//!
//! Kept outside `#[cfg(target_os = "linux")]` so its unit tests compile and run
//! on every host.

use anyhow::{bail, Context, Result};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

/// Tri-state presence of `WAYLAND_DISPLAY` in the environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaylandDisplayState {
    Unset,
    Empty,
    Present,
}

fn is_blank(value: &OsStr) -> bool {
    value.is_empty() || value.to_str().is_some_and(|text| text.trim().is_empty())
}

/// Classify `WAYLAND_DISPLAY` without touching the filesystem.
pub(crate) fn classify_display_env(value: Option<&OsStr>) -> WaylandDisplayState {
    match value {
        None => WaylandDisplayState::Unset,
        Some(raw) if is_blank(raw) => WaylandDisplayState::Empty,
        Some(_) => WaylandDisplayState::Present,
    }
}

/// Resolve the named `WAYLAND_DISPLAY` Unix socket path for compositor peer
/// attestation, rejecting inherited `WAYLAND_SOCKET` descriptors, missing or
/// empty values, path traversal, and malformed socket names with messages that
/// always name `WAYLAND_DISPLAY`.
pub(crate) fn resolve_socket_path(
    wayland_socket_set: bool,
    wayland_display: Option<&OsStr>,
    xdg_runtime_dir: Option<&OsStr>,
) -> Result<PathBuf> {
    if wayland_socket_set {
        bail!("compositor observation requires a named WAYLAND_DISPLAY socket");
    }
    let raw = match classify_display_env(wayland_display) {
        WaylandDisplayState::Unset => {
            bail!(
                "WAYLAND_DISPLAY is unset; export WAYLAND_DISPLAY for the active compositor \
                 session (for example WAYLAND_DISPLAY=wayland-1) so IPC can be attested against \
                 the Wayland socket"
            );
        }
        WaylandDisplayState::Empty => {
            bail!(
                "WAYLAND_DISPLAY is empty; export WAYLAND_DISPLAY for the active compositor \
                 session (for example WAYLAND_DISPLAY=wayland-1) so IPC can be attested against \
                 the Wayland socket"
            );
        }
        WaylandDisplayState::Present => wayland_display.expect("classified as present"),
    };
    let lossy = raw.to_string_lossy();
    let display = Path::new(raw);
    let has_parent_dir = display
        .components()
        .any(|component| matches!(component, Component::ParentDir));
    if has_parent_dir || lossy.ends_with('/') {
        bail!(
            "invalid WAYLAND_DISPLAY socket name; set WAYLAND_DISPLAY to a socket name \
             (for example wayland-1) or an absolute socket path"
        );
    }
    if display.is_absolute() {
        if display.file_name().is_none() {
            bail!(
                "invalid WAYLAND_DISPLAY socket name; set WAYLAND_DISPLAY to a socket name \
                 (for example wayland-1) or an absolute socket path"
            );
        }
        return Ok(display.to_path_buf());
    }
    let mut components = display.components();
    let single_normal = matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none()
        && !lossy.contains('/');
    if !single_normal {
        bail!(
            "invalid WAYLAND_DISPLAY socket name; set WAYLAND_DISPLAY to a socket name \
             (for example wayland-1) or an absolute socket path"
        );
    }
    let runtime = xdg_runtime_dir
        .filter(|dir| !is_blank(dir))
        .context("missing XDG_RUNTIME_DIR (needed to resolve relative WAYLAND_DISPLAY)")?;
    let runtime = Path::new(runtime);
    if !runtime.is_absolute() {
        bail!("XDG_RUNTIME_DIR must be absolute (needed to resolve relative WAYLAND_DISPLAY)");
    }
    Ok(runtime.join(display))
}

/// Wayland compositor with an IPC socket attested against `WAYLAND_DISPLAY`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum IpcCompositor {
    Niri,
    Hyprland,
    Sway,
    Umbriel,
}

impl IpcCompositor {
    fn unavailable_prefix(self) -> &'static str {
        match self {
            Self::Niri => "niri window enumeration unavailable",
            Self::Hyprland => "Hyprland window enumeration unavailable",
            Self::Sway => "Sway IPC window enumeration unavailable",
            Self::Umbriel => "Umbriel window enumeration unavailable",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Niri => "niri",
            Self::Hyprland => "Hyprland",
            Self::Sway => "Sway",
            Self::Umbriel => "Umbriel",
        }
    }

    pub(crate) fn socket_env_var(self) -> &'static str {
        match self {
            Self::Niri => "NIRI_SOCKET",
            Self::Hyprland => "HYPRLAND_INSTANCE_SIGNATURE",
            Self::Sway => "SWAYSOCK",
            Self::Umbriel => "UMBRIEL_SOCKET",
        }
    }
}

/// Reachability of a configured compositor IPC socket for the current user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IpcSocketState {
    /// Connected to a same-user listener.
    Live,
    /// Socket path is missing or refuses connections (`NotFound` / `ConnectionRefused`).
    Absent,
    /// Invalid path, missing `XDG_RUNTIME_DIR`, timeout, permission error, or unverified peer.
    Inconclusive,
}

/// Snapshot of the session signals used to explain an unset or empty
/// `WAYLAND_DISPLAY` instead of silently falling back to X11/XWayland.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MissingDisplayContext<'a> {
    /// [`crate::desktop::wayland_choice`].
    pub wayland_choice: Option<bool>,
    pub wayland_display: WaylandDisplayState,
    pub wayland_socket_set: bool,
    pub injected: bool,
    pub display_set: bool,
    pub session_type: Option<&'a str>,
    pub desktop_vars: [Option<&'a str>; 3],
    /// Probed state for each compositor whose IPC socket env var is set,
    /// ordered by precedence (`[Niri, Hyprland, Sway, Umbriel]`).
    pub ipc_sockets: [(IpcCompositor, Option<IpcSocketState>); 4],
}

/// Whether a session without a usable `WAYLAND_DISPLAY` was meant to take the
/// native backend: the env var says so, or it is silent and there is no X11
/// display to work with. An X11 session therefore never looks for a
/// compositor it was not told about.
pub(crate) fn expects_native_wayland(choice: Option<bool>, display_set: bool) -> bool {
    choice.unwrap_or(!display_set)
}

fn declared_compositor(desktop_vars: &[Option<&str>]) -> Option<IpcCompositor> {
    const ORDER: [(&str, IpcCompositor); 4] = [
        ("niri", IpcCompositor::Niri),
        ("hyprland", IpcCompositor::Hyprland),
        ("sway", IpcCompositor::Sway),
        ("umbriel", IpcCompositor::Umbriel),
    ];
    let has_token = |needle: &str| {
        desktop_vars.iter().flatten().any(|value| {
            value
                .split([':', ';', ','])
                .map(str::trim)
                .any(|token| token.eq_ignore_ascii_case(needle))
        })
    };
    ORDER
        .iter()
        .find_map(|&(needle, compositor)| has_token(needle).then_some(compositor))
}

/// Return an actionable error naming `WAYLAND_DISPLAY` when the session
/// [`expects_native_wayland`] and `WAYLAND_DISPLAY` is unset or empty inside a Wayland session,
/// so `list_windows` does not silently return an empty XWayland list or a
/// misleading X11 error. Returns `None` for normal X11 sessions, stale dead
/// IPC signatures alongside `DISPLAY`, injected sessions, sessions that opted
/// out, and non-empty `WAYLAND_DISPLAY`.
pub(crate) fn missing_display_message(ctx: &MissingDisplayContext<'_>) -> Option<String> {
    if !expects_native_wayland(ctx.wayland_choice, ctx.display_set)
        || ctx.injected
        || ctx.wayland_display == WaylandDisplayState::Present
    {
        return None;
    }
    let explicit_x11 = ctx
        .session_type
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("x11"));
    if explicit_x11 {
        return None;
    }
    let explicit_wayland = ctx
        .session_type
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("wayland"));
    let desktop_set = ctx
        .desktop_vars
        .iter()
        .any(|value| value.is_some_and(|text| !text.trim().is_empty()));
    let declared = declared_compositor(&ctx.desktop_vars);
    let is_empty = ctx.wayland_display == WaylandDisplayState::Empty;

    let compositor = ctx
        .ipc_sockets
        .iter()
        .find_map(|&(comp, state)| (state == Some(IpcSocketState::Live)).then_some((comp, true)))
        .or_else(|| {
            declared.map(|comp| {
                let socket_set = ctx
                    .ipc_sockets
                    .iter()
                    .any(|&(entry, state)| entry == comp && state.is_some());
                (comp, socket_set)
            })
        })
        .or_else(|| {
            if !ctx.display_set || !desktop_set || is_empty {
                ctx.ipc_sockets.iter().find_map(|&(comp, state)| {
                    (state == Some(IpcSocketState::Inconclusive)).then_some((comp, true))
                })
            } else {
                None
            }
        })
        .or_else(|| {
            if (!ctx.display_set || is_empty) && !desktop_set {
                ctx.ipc_sockets.iter().find_map(|&(comp, state)| {
                    (state == Some(IpcSocketState::Absent)).then_some((comp, true))
                })
            } else {
                None
            }
        });

    let state_word = match ctx.wayland_display {
        WaylandDisplayState::Unset => "is unset",
        WaylandDisplayState::Empty => "is empty",
        WaylandDisplayState::Present => return None,
    };

    if let Some((comp, socket_set)) = compositor {
        if ctx.wayland_socket_set {
            if !socket_set && is_empty {
                return None;
            }
            let prefix = comp.unavailable_prefix();
            let label = comp.label();
            return Some(format!(
                "{prefix}: compositor observation requires a named WAYLAND_DISPLAY socket \
                 (inherited WAYLAND_SOCKET descriptors cannot be used for {label} peer attestation)"
            ));
        }
        let prefix = comp.unavailable_prefix();
        let label = comp.label();
        if socket_set {
            let env_var = comp.socket_env_var();
            return Some(format!(
                "{prefix}: WAYLAND_DISPLAY {state_word}; export WAYLAND_DISPLAY for the active \
                 {label} session (for example WAYLAND_DISPLAY=wayland-1) so {env_var} can be \
                 attested against the Wayland socket"
            ));
        }
        if comp == IpcCompositor::Hyprland {
            return Some(format!(
                "{prefix}: WAYLAND_DISPLAY {state_word}; export WAYLAND_DISPLAY \
                 (for example WAYLAND_DISPLAY=wayland-1) and HYPRLAND_INSTANCE_SIGNATURE for \
                 the active Hyprland session"
            ));
        }
        return Some(format!(
            "{prefix}: WAYLAND_DISPLAY {state_word}; export WAYLAND_DISPLAY for the active \
             {label} session (for example WAYLAND_DISPLAY=wayland-1)"
        ));
    }

    if (explicit_wayland || is_empty) && !ctx.wayland_socket_set {
        return Some(format!(
            "Wayland window enumeration unavailable: WAYLAND_DISPLAY {state_word}; export \
             WAYLAND_DISPLAY for the active Wayland session (for example WAYLAND_DISPLAY=wayland-1)"
        ));
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_context() -> MissingDisplayContext<'static> {
        MissingDisplayContext {
            wayland_choice: Some(true),
            wayland_display: WaylandDisplayState::Unset,
            wayland_socket_set: false,
            injected: false,
            display_set: false,
            session_type: None,
            desktop_vars: [None, None, None],
            ipc_sockets: [
                (IpcCompositor::Niri, None),
                (IpcCompositor::Hyprland, None),
                (IpcCompositor::Sway, None),
                (IpcCompositor::Umbriel, None),
            ],
        }
    }

    fn with_socket(
        mut ctx: MissingDisplayContext<'static>,
        compositor: IpcCompositor,
        state: IpcSocketState,
    ) -> MissingDisplayContext<'static> {
        for (entry, slot) in &mut ctx.ipc_sockets {
            if *entry == compositor {
                *slot = Some(state);
            }
        }
        ctx
    }

    #[test]
    fn classify_display_env_distinguishes_unset_empty_and_present() {
        assert_eq!(classify_display_env(None), WaylandDisplayState::Unset);
        for blank in ["", " ", "   ", "\t\n"] {
            assert_eq!(
                classify_display_env(Some(OsStr::new(blank))),
                WaylandDisplayState::Empty,
                "{blank:?}"
            );
        }
        for value in ["wayland-0", "wayland-1", "/run/user/1000/wayland-1", ".."] {
            assert_eq!(
                classify_display_env(Some(OsStr::new(value))),
                WaylandDisplayState::Present,
                "{value:?}"
            );
        }
    }

    #[test]
    fn resolve_socket_path_rejects_unset_empty_and_inherited_socket() {
        let runtime = Some(OsStr::new("/run/user/1000"));
        let inherited = resolve_socket_path(true, Some(OsStr::new("wayland-1")), runtime)
            .unwrap_err()
            .to_string();
        assert!(inherited.contains("WAYLAND_DISPLAY"), "{inherited}");

        let unset = resolve_socket_path(false, None, runtime)
            .unwrap_err()
            .to_string();
        assert!(unset.contains("WAYLAND_DISPLAY is unset"), "{unset}");

        for blank in ["", "   "] {
            let empty = resolve_socket_path(false, Some(OsStr::new(blank)), runtime)
                .unwrap_err()
                .to_string();
            assert!(empty.contains("WAYLAND_DISPLAY is empty"), "{empty}");
        }
    }

    #[test]
    fn resolve_socket_path_rejects_traversal_and_malformed_names() {
        let runtime = Some(OsStr::new("/run/user/1000"));
        for bad in [
            ".",
            "..",
            "../wayland-1",
            "./wayland-1",
            "sub/wayland-1",
            "wayland-1/",
        ] {
            let err = resolve_socket_path(false, Some(OsStr::new(bad)), runtime)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("invalid WAYLAND_DISPLAY socket name"),
                "{bad:?}: {err}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolve_socket_path_validates_absolute_paths_and_runtime_dir() {
        for bad_abs in ["/", "/run/user/1000/", "/run/user/1000/../wayland-1"] {
            let err = resolve_socket_path(false, Some(OsStr::new(bad_abs)), None)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("invalid WAYLAND_DISPLAY socket name"),
                "{bad_abs:?}: {err}"
            );
        }

        for missing in [None, Some(""), Some("   ")] {
            let err = resolve_socket_path(
                false,
                Some(OsStr::new("wayland-1")),
                missing.map(OsStr::new),
            )
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("missing XDG_RUNTIME_DIR") && err.contains("WAYLAND_DISPLAY"),
                "{missing:?}: {err}"
            );
        }

        let relative = resolve_socket_path(
            false,
            Some(OsStr::new("wayland-1")),
            Some(OsStr::new("relative/runtime")),
        )
        .unwrap_err()
        .to_string();
        assert!(
            relative.contains("XDG_RUNTIME_DIR must be absolute")
                && relative.contains("WAYLAND_DISPLAY"),
            "{relative}"
        );

        assert_eq!(
            resolve_socket_path(
                false,
                Some(OsStr::new("wayland-1")),
                Some(OsStr::new("/run/user/1000")),
            )
            .unwrap(),
            PathBuf::from("/run/user/1000/wayland-1")
        );
        assert_eq!(
            resolve_socket_path(false, Some(OsStr::new("/run/user/1000/wayland-1")), None).unwrap(),
            PathBuf::from("/run/user/1000/wayland-1")
        );
    }

    #[test]
    fn missing_display_message_reports_hyprland_when_unset_or_empty() {
        for display_set in [false, true] {
            let mut ctx = with_socket(
                base_context(),
                IpcCompositor::Hyprland,
                IpcSocketState::Live,
            );
            ctx.display_set = display_set;
            let message =
                missing_display_message(&ctx).expect("must report missing WAYLAND_DISPLAY");
            assert!(
                message.starts_with("Hyprland window enumeration unavailable:")
                    && message.contains("WAYLAND_DISPLAY is unset")
                    && message.contains("HYPRLAND_INSTANCE_SIGNATURE"),
                "display_set={display_set}: {message}"
            );
        }

        let mut empty = with_socket(
            base_context(),
            IpcCompositor::Hyprland,
            IpcSocketState::Live,
        );
        empty.wayland_display = WaylandDisplayState::Empty;
        let message = missing_display_message(&empty).unwrap();
        assert!(
            message.starts_with("Hyprland window enumeration unavailable:")
                && message.contains("WAYLAND_DISPLAY is empty"),
            "{message}"
        );

        let mut declared = with_socket(
            base_context(),
            IpcCompositor::Hyprland,
            IpcSocketState::Absent,
        );
        declared.display_set = true;
        declared.desktop_vars = [Some("wlroots: Hyprland "), None, None];
        let message = missing_display_message(&declared).unwrap();
        assert!(
            message.starts_with("Hyprland window enumeration unavailable:")
                && message.contains("WAYLAND_DISPLAY is unset"),
            "{message}"
        );

        let mut declared_no_sig = base_context();
        declared_no_sig.display_set = true;
        declared_no_sig.desktop_vars = [Some("Hyprland"), None, None];
        let message = missing_display_message(&declared_no_sig).unwrap();
        assert!(
            message.contains("WAYLAND_DISPLAY is unset")
                && message.contains("HYPRLAND_INSTANCE_SIGNATURE"),
            "{message}"
        );

        let absent_no_display = with_socket(
            base_context(),
            IpcCompositor::Hyprland,
            IpcSocketState::Absent,
        );
        let message = missing_display_message(&absent_no_display).unwrap();
        assert!(
            message.starts_with("Hyprland window enumeration unavailable:")
                && message.contains("WAYLAND_DISPLAY is unset"),
            "{message}"
        );

        let inconclusive = with_socket(
            base_context(),
            IpcCompositor::Hyprland,
            IpcSocketState::Inconclusive,
        );
        let message = missing_display_message(&inconclusive).unwrap();
        assert!(
            message.starts_with("Hyprland window enumeration unavailable:")
                && message.contains("WAYLAND_DISPLAY is unset"),
            "{message}"
        );

        let mut inherited = with_socket(
            base_context(),
            IpcCompositor::Hyprland,
            IpcSocketState::Live,
        );
        inherited.wayland_socket_set = true;
        let message = missing_display_message(&inherited).unwrap();
        assert!(
            message.contains("WAYLAND_DISPLAY") && message.contains("WAYLAND_SOCKET"),
            "{message}"
        );
    }

    #[test]
    fn missing_display_message_skips_x11_stale_signatures_and_opted_out_sessions() {
        assert_eq!(missing_display_message(&base_context()), None);

        // The env var decides either way. Left unset, a DISPLAY keeps the
        // session on X11, and without one the compositor is the only route.
        for (choice, display_set, reported) in [
            (Some(false), false, false),
            (Some(false), true, false),
            (None, true, false),
            (None, false, true),
            (Some(true), false, true),
            (Some(true), true, true),
        ] {
            let mut live = with_socket(
                base_context(),
                IpcCompositor::Hyprland,
                IpcSocketState::Live,
            );
            live.wayland_choice = choice;
            live.display_set = display_set;
            assert_eq!(
                missing_display_message(&live).is_some(),
                reported,
                "{choice:?} display_set={display_set}"
            );
        }

        let mut injected = with_socket(
            base_context(),
            IpcCompositor::Hyprland,
            IpcSocketState::Live,
        );
        injected.injected = true;
        assert_eq!(missing_display_message(&injected), None);

        let mut present = with_socket(
            base_context(),
            IpcCompositor::Hyprland,
            IpcSocketState::Live,
        );
        present.wayland_display = WaylandDisplayState::Present;
        assert_eq!(missing_display_message(&present), None);

        let mut explicit_x11 = with_socket(
            base_context(),
            IpcCompositor::Hyprland,
            IpcSocketState::Live,
        );
        explicit_x11.display_set = true;
        explicit_x11.session_type = Some("x11");
        assert_eq!(missing_display_message(&explicit_x11), None);

        let mut stale_with_display = with_socket(
            base_context(),
            IpcCompositor::Hyprland,
            IpcSocketState::Absent,
        );
        stale_with_display.display_set = true;
        assert_eq!(missing_display_message(&stale_with_display), None);

        stale_with_display.desktop_vars = [Some("XFCE"), None, None];
        assert_eq!(missing_display_message(&stale_with_display), None);

        let mut inconclusive_other_desktop = with_socket(
            base_context(),
            IpcCompositor::Hyprland,
            IpcSocketState::Inconclusive,
        );
        inconclusive_other_desktop.display_set = true;
        inconclusive_other_desktop.desktop_vars = [Some("ubuntu:GNOME"), None, None];
        assert_eq!(missing_display_message(&inconclusive_other_desktop), None);
    }

    #[test]
    fn missing_display_message_covers_other_compositors_and_niri_precedence() {
        let mut both_live = with_socket(
            base_context(),
            IpcCompositor::Hyprland,
            IpcSocketState::Live,
        );
        both_live = with_socket(both_live, IpcCompositor::Niri, IpcSocketState::Live);
        both_live.desktop_vars = [Some("Hyprland"), None, None];
        let message = missing_display_message(&both_live).unwrap();
        assert!(
            message.starts_with("niri window enumeration unavailable:")
                && message.contains("WAYLAND_DISPLAY")
                && message.contains("NIRI_SOCKET"),
            "{message}"
        );

        let sway = with_socket(base_context(), IpcCompositor::Sway, IpcSocketState::Live);
        let message = missing_display_message(&sway).unwrap();
        assert!(
            message.starts_with("Sway IPC window enumeration unavailable:")
                && message.contains("WAYLAND_DISPLAY")
                && message.contains("SWAYSOCK"),
            "{message}"
        );

        let umbriel = with_socket(base_context(), IpcCompositor::Umbriel, IpcSocketState::Live);
        let message = missing_display_message(&umbriel).unwrap();
        assert!(
            message.starts_with("Umbriel window enumeration unavailable:")
                && message.contains("WAYLAND_DISPLAY")
                && message.contains("UMBRIEL_SOCKET"),
            "{message}"
        );

        let mut generic = base_context();
        generic.session_type = Some("wayland");
        generic.display_set = true;
        let message = missing_display_message(&generic).unwrap();
        assert!(
            message.starts_with("Wayland window enumeration unavailable:")
                && message.contains("WAYLAND_DISPLAY is unset"),
            "{message}"
        );

        let mut empty_generic = base_context();
        empty_generic.wayland_display = WaylandDisplayState::Empty;
        let message = missing_display_message(&empty_generic).unwrap();
        assert!(
            message.starts_with("Wayland window enumeration unavailable:")
                && message.contains("WAYLAND_DISPLAY is empty"),
            "{message}"
        );

        empty_generic.wayland_socket_set = true;
        assert_eq!(missing_display_message(&empty_generic), None);
    }

    #[test]
    fn with_context_preserves_io_error_downcast() {
        let result: Result<()> = Err(std::io::Error::from(std::io::ErrorKind::NotFound))
            .with_context(|| "could not connect to WAYLAND_DISPLAY socket");
        let error = result.unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::NotFound)
        );
    }
}
