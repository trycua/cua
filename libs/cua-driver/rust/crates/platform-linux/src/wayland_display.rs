// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure `WAYLAND_DISPLAY` socket-path validation and missing-display
//! diagnostics shared by the nested compositor's capture and `list_windows`.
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
                 session (for example WAYLAND_DISPLAY=wayland-1) so its socket can be found"
            );
        }
        WaylandDisplayState::Empty => {
            bail!(
                "WAYLAND_DISPLAY is empty; export WAYLAND_DISPLAY for the active compositor \
                 session (for example WAYLAND_DISPLAY=wayland-1) so its socket can be found"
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

/// The session signals that explain an unset or empty `WAYLAND_DISPLAY`
/// instead of silently falling back to X11/XWayland.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MissingDisplayContext<'a> {
    pub wayland_opted_in: bool,
    pub wayland_display: WaylandDisplayState,
    pub wayland_socket_set: bool,
    pub injected: bool,
    pub display_set: bool,
    pub session_type: Option<&'a str>,
    /// A `wayland-N` socket of this user that accepts connections.
    pub live_socket: Option<&'a str>,
}

/// Return an actionable error naming `WAYLAND_DISPLAY` when native Wayland is
/// opted in and `WAYLAND_DISPLAY` is unset or empty inside a Wayland session,
/// so `list_windows` does not silently return an empty XWayland list or a
/// misleading X11 error. A session that does not name its type counts as
/// Wayland when a compositor is listening and there is no `DISPLAY` to use.
pub(crate) fn missing_display_message(ctx: &MissingDisplayContext<'_>) -> Option<String> {
    let state_word = match ctx.wayland_display {
        WaylandDisplayState::Unset => "is unset",
        WaylandDisplayState::Empty => "is empty",
        WaylandDisplayState::Present => return None,
    };
    if !ctx.wayland_opted_in || ctx.injected || ctx.wayland_socket_set {
        return None;
    }
    let session_is = |name| {
        ctx.session_type
            .is_some_and(|value| value.trim().eq_ignore_ascii_case(name))
    };
    let unnamed_wayland = ctx.live_socket.is_some() && !ctx.display_set;
    let wayland = session_is("wayland")
        || ctx.wayland_display == WaylandDisplayState::Empty
        || unnamed_wayland;
    if session_is("x11") || !wayland {
        return None;
    }
    let socket = ctx.live_socket.unwrap_or("wayland-1");
    Some(format!(
        "Wayland window enumeration unavailable: WAYLAND_DISPLAY {state_word}; export \
         WAYLAND_DISPLAY for the active Wayland session (for example WAYLAND_DISPLAY={socket})"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_context() -> MissingDisplayContext<'static> {
        MissingDisplayContext {
            wayland_opted_in: true,
            wayland_display: WaylandDisplayState::Unset,
            wayland_socket_set: false,
            injected: false,
            display_set: false,
            session_type: None,
            live_socket: None,
        }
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
    fn a_wayland_session_without_its_display_is_told_what_to_export() {
        let unset = [
            MissingDisplayContext {
                session_type: Some(" Wayland "),
                display_set: true,
                ..base_context()
            },
            MissingDisplayContext {
                live_socket: Some("wayland-7"),
                ..base_context()
            },
        ];
        for ctx in unset {
            let message = missing_display_message(&ctx).unwrap();
            assert!(
                message.starts_with("Wayland window enumeration unavailable:")
                    && message.contains("WAYLAND_DISPLAY is unset"),
                "{message}"
            );
            assert!(
                message.contains(ctx.live_socket.unwrap_or("wayland-1")),
                "{message}"
            );
        }
        let empty = MissingDisplayContext {
            wayland_display: WaylandDisplayState::Empty,
            ..base_context()
        };
        let message = missing_display_message(&empty).unwrap();
        assert!(message.contains("WAYLAND_DISPLAY is empty"), "{message}");
    }

    #[test]
    fn other_sessions_keep_their_x11_listing() {
        let wayland = MissingDisplayContext {
            session_type: Some("wayland"),
            live_socket: Some("wayland-1"),
            ..base_context()
        };
        assert!(missing_display_message(&wayland).is_some());
        for (why, ctx) in [
            ("no sign of Wayland", base_context()),
            (
                "not opted in",
                MissingDisplayContext {
                    wayland_opted_in: false,
                    ..wayland
                },
            ),
            (
                "nested input",
                MissingDisplayContext {
                    injected: true,
                    ..wayland
                },
            ),
            (
                "inherited socket",
                MissingDisplayContext {
                    wayland_socket_set: true,
                    ..wayland
                },
            ),
            (
                "display named",
                MissingDisplayContext {
                    wayland_display: WaylandDisplayState::Present,
                    ..wayland
                },
            ),
            (
                "an X11 session",
                MissingDisplayContext {
                    session_type: Some("x11"),
                    ..wayland
                },
            ),
            (
                "an X display beside another session's compositor",
                MissingDisplayContext {
                    session_type: None,
                    display_set: true,
                    ..wayland
                },
            ),
        ] {
            assert_eq!(missing_display_message(&ctx), None, "{why}");
        }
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
