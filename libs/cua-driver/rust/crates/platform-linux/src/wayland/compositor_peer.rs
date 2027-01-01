// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Compositor peer attestation shared by the IPC adapters.
//!
//! An IPC socket and `WAYLAND_DISPLAY` must name the same compositor process
//! before IPC identity or geometry is applied to Wayland input or pixels.

use anyhow::{Context, Result};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

pub(super) use crate::proc_fs::peer_pid;
use crate::wayland_display::{resolve_socket_path, IpcCompositor, IpcSocketState};

/// The first quoted string of a D-Bus reply in `gdbus` notation.
pub(super) fn parse_quoted_string(raw: &str) -> Option<String> {
    let start = raw.find('\'')? + 1;
    let end = raw[start..].find('\'')? + start;
    (end > start).then(|| raw[start..end].to_owned())
}

/// The first number of a D-Bus reply in `gdbus` notation.
pub(super) fn parse_first_u32(raw: &str) -> Option<u32> {
    // `gdbus call` renders typed scalars as `(uint32 6079,)`. Searching the
    // whole string would incorrectly return the `32` in the type annotation.
    let payload = raw.split_once("uint32").map_or(raw, |(_, payload)| payload);
    payload
        .split(|character: char| !character.is_ascii_digit())
        .find(|part| !part.is_empty())?
        .parse()
        .ok()
}

/// This process's user, or one that owns nothing when it can't be read.
pub(super) fn current_uid() -> u32 {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata("/proc/self").map_or(u32::MAX, |process| process.uid())
}

/// Whether `XDG_CURRENT_DESKTOP` names `desktop`.
pub(super) fn declares_desktop(desktop: &str) -> bool {
    std::env::var("XDG_CURRENT_DESKTOP")
        .is_ok_and(|desktops| crate::desktop::lists_desktop(&desktops, desktop))
}

pub(super) fn connect_unix(path: &Path, timeout: Duration) -> std::io::Result<UnixStream> {
    if timeout.is_zero() {
        return Err(std::io::ErrorKind::TimedOut.into());
    }
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    socket.connect_timeout(&socket2::SockAddr::unix(path)?, timeout)?;
    Ok(socket.into())
}

/// Bound the socket connection as well as protocol dispatch. Inherited
/// WAYLAND_SOCKET descriptors are deliberately unsupported here: adapters
/// open independent, attested connections for each observation.
pub(super) fn wayland_connection_with_timeout(
    timeout: Duration,
) -> Result<wayland_client::Connection> {
    wayland_client::Connection::from_socket(wayland_socket_with_timeout(timeout)?)
        .context("Wayland connection failed")
}

/// A raw client socket to the `WAYLAND_DISPLAY` compositor, for a peer check
/// before a Wayland client (in or out of process) uses it.
pub(super) fn wayland_socket_with_timeout(timeout: Duration) -> Result<UnixStream> {
    let path = resolve_socket_path(
        std::env::var_os("WAYLAND_SOCKET").is_some(),
        std::env::var_os("WAYLAND_DISPLAY").as_deref(),
        std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
    )?;
    connect_unix(&path, timeout).with_context(|| {
        format!(
            "could not connect to WAYLAND_DISPLAY socket {}; verify the Wayland compositor is \
             running and WAYLAND_DISPLAY is exported",
            path.display()
        )
    })
}

/// Bounded reachability probe for a compositor IPC socket without sending any
/// request bytes, distinguishing a live same-user listener from a missing/dead
/// socket (`NotFound` / `ConnectionRefused`) or an inconclusive error.
pub(super) fn probe_ipc_socket(path: &Path) -> IpcSocketState {
    if !path.is_absolute() {
        return IpcSocketState::Inconclusive;
    }
    let timeout =
        cua_driver_core::desktop_state::foreground::operation_deadline(Duration::from_millis(200))
            .saturating_duration_since(Instant::now());
    match connect_unix(path, timeout) {
        Ok(stream) => {
            if peer_pid(stream.as_raw_fd()).is_ok() {
                IpcSocketState::Live
            } else {
                IpcSocketState::Inconclusive
            }
        }
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            IpcSocketState::Absent
        }
        Err(_) => IpcSocketState::Inconclusive,
    }
}

/// Only conclusive observations survive a call. A missing socket on another
/// desktop or a different live peer rules an adapter out. Timeouts stay
/// retryable, and losing a known adapter never enables a less specific route.
#[derive(Default)]
pub(super) struct Session {
    peers: std::collections::HashMap<IpcCompositor, Option<libc::pid_t>>,
    /// The IPC socket named after niri's peer, or that there is none.
    pub niri_socket: Option<Option<std::path::PathBuf>>,
    pub kwin: bool,
    pub shell: bool,
    pub kwin_helper: bool,
    pub foreign_toplevel: bool,
    /// The registry answered and identified neither KWin nor Mutter.
    pub no_logical_layout: bool,
    /// Last delivered virtual motion, in layout coordinates. This is only
    /// metadata and cannot establish the user's actual pointer position.
    pub last_motion: Option<(i32, i32)>,
}

pub(super) fn session() -> std::sync::MutexGuard<'static, Session> {
    use std::sync::{LazyLock, Mutex};
    static SESSION: LazyLock<Mutex<Session>> = LazyLock::new(Default::default);
    SESSION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Session {
    fn verified(
        &mut self,
        compositor: IpcCompositor,
        ipc: libc::pid_t,
        display: libc::pid_t,
        declared: bool,
    ) -> Result<()> {
        use IpcCompositor::*;
        if ipc != display {
            // A declared Sway desktop treats even a foreign socket as an
            // error. A nested compositor can inherit a Hyprland signature.
            if compositor != Sway || !declared {
                self.peers.entry(compositor).or_insert(None);
            }
            anyhow::bail!(
                "{} is served by pid {ipc} but WAYLAND_DISPLAY by pid {display}",
                compositor.socket_env_var()
            );
        }
        let pinned = self
            .peers
            .entry(compositor)
            .or_insert(Some(ipc))
            .context("IPC socket belongs to another desktop")?;
        if matches!(compositor, Niri | Umbriel) && pinned != ipc {
            anyhow::bail!(
                "{} was recognised as pid {pinned}, but the compositor is now pid {ipc}",
                compositor.label()
            );
        }
        Ok(())
    }

    fn failed(&mut self, compositor: IpcCompositor, declared: bool, error: &anyhow::Error) {
        use std::io::{Error, ErrorKind};
        if !declared
            && error.downcast_ref::<Error>().is_some_and(|e| {
                matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused)
            })
        {
            self.peers.entry(compositor).or_insert(None);
        }
    }
}

impl IpcCompositor {
    pub(super) fn known(self) -> Option<bool> {
        session().peers.get(&self).map(Option::is_some)
    }

    pub(super) fn peer(self) -> Result<libc::pid_t> {
        session()
            .peers
            .get(&self)
            .copied()
            .flatten()
            .with_context(|| format!("{} session has not been recognised", self.label()))
    }

    pub(super) fn remaining(self, deadline: Instant) -> Result<Duration> {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("{} IPC timed out", self.label()),
            )
            .into());
        }
        Ok(left)
    }

    pub(super) fn connect(self, path: &Path, deadline: Instant) -> Result<UnixStream> {
        if self != Self::Sway && !path.is_absolute() {
            anyhow::bail!("{} must be an absolute path", self.socket_env_var());
        }
        Ok(connect_unix(path, self.remaining(deadline)?)?)
    }

    pub(super) fn checked(
        self,
        stream: Result<UnixStream>,
        declared: bool,
        deadline: Instant,
    ) -> Result<UnixStream> {
        let stream = stream.inspect_err(|error| session().failed(self, declared, error))?;
        let ipc = peer_pid(stream.as_raw_fd())?;
        let display = wayland_socket_with_timeout(self.remaining(deadline)?)?;
        let display = peer_pid(display.as_raw_fd())?;
        session().verified(self, ipc, display, declared)?;
        Ok(stream)
    }

    pub(super) fn detect(
        self,
        stream: Result<UnixStream>,
        declared: bool,
        deadline: Instant,
    ) -> bool {
        if let Err(error) = self.checked(stream, declared, deadline) {
            tracing::debug!(?self, %error, "compositor IPC probe failed");
        }
        self.known() != Some(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error, ErrorKind};
    use IpcCompositor::*;

    #[test]
    fn same_peer_is_required_and_losing_a_known_session_does_not_enable_fallback() {
        for backend in [Niri, Umbriel, Sway, Hyprland] {
            let mut session = Session::default();
            session.verified(backend, 20, 20, false).unwrap();
            assert!(session.verified(backend, 20, 30, false).is_err());
            session.failed(backend, false, &Error::from(ErrorKind::NotFound).into());
            assert_eq!(session.peers[&backend], Some(20));
            if matches!(backend, Niri | Umbriel) {
                assert!(session
                    .verified(backend, 40, 40, false)
                    .unwrap_err()
                    .to_string()
                    .contains("recognised as pid 20"));
            }
        }
    }

    #[test]
    fn foreign_socket_and_inconclusive_probe_have_different_fallback_rules() {
        for backend in [Niri, Umbriel, Sway, Hyprland] {
            for kind in [
                ErrorKind::TimedOut,
                ErrorKind::PermissionDenied,
                ErrorKind::ConnectionRefused,
                ErrorKind::NotFound,
            ] {
                for declared in [true, false] {
                    let mut session = Session::default();
                    session.failed(backend, declared, &Error::from(kind).into());
                    let unrelated = !declared
                        && matches!(kind, ErrorKind::ConnectionRefused | ErrorKind::NotFound);
                    assert_eq!(session.peers.contains_key(&backend), unrelated);
                }
            }
            for declared in [true, false] {
                let mut session = Session::default();
                let err = session.verified(backend, 10, 20, declared).unwrap_err();
                assert!(err
                    .to_string()
                    .contains("pid 10 but WAYLAND_DISPLAY by pid 20"));
                assert_eq!(
                    session.peers.contains_key(&backend),
                    backend != Sway || !declared
                );
            }
        }
    }
}
