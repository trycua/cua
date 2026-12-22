// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Compositor peer attestation shared by the IPC adapters.
//!
//! An IPC socket and `WAYLAND_DISPLAY` must name the same compositor process
//! before IPC identity or geometry is applied to Wayland input or pixels.

use anyhow::{bail, Context, Result};
use std::os::fd::AsRawFd;
use std::time::Duration;

pub(super) use crate::proc_fs::peer_pid;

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
pub(super) fn wayland_socket_with_timeout(
    timeout: Duration,
) -> Result<std::os::unix::net::UnixStream> {
    if std::env::var_os("WAYLAND_SOCKET").is_some() {
        bail!("compositor observation requires a named WAYLAND_DISPLAY socket");
    }
    let session = crate::session::current();
    let path = session
        .endpoints
        .wayland_path()
        .context("missing or invalid WAYLAND_DISPLAY")?;
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    socket.connect_timeout(&socket2::SockAddr::unix(path)?, timeout)?;
    session.verify_peer(socket.as_raw_fd())?;
    Ok(socket.into())
}
