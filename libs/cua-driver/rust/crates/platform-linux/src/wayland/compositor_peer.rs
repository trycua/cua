// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Bounded sockets to the compositor, the process behind one, and what this
//! process has observed of the session.

use anyhow::{Context, Result};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

pub(super) use crate::proc_fs::peer_pid;
use crate::wayland_display::resolve_socket_path;

pub(super) fn connect_unix(path: &Path, timeout: Duration) -> std::io::Result<UnixStream> {
    if timeout.is_zero() {
        return Err(std::io::ErrorKind::TimedOut.into());
    }
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    socket.connect_timeout(&socket2::SockAddr::unix(path)?, timeout)?;
    Ok(socket.into())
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

#[derive(Default)]
pub(super) struct Session {
    /// The compositor has listed toplevels before, so a later failure to do so
    /// is an error and not a missing protocol.
    pub foreign_toplevel: bool,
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
