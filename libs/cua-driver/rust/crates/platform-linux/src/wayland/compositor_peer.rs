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
use crate::wayland_display::{resolve_socket_path, IpcSocketState};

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
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    let addr = socket2::SockAddr::unix(&path)
        .with_context(|| format!("invalid WAYLAND_DISPLAY socket path {}", path.display()))?;
    socket.connect_timeout(&addr, timeout).with_context(|| {
        format!(
            "could not connect to WAYLAND_DISPLAY socket {}; verify the Wayland compositor is \
             running and WAYLAND_DISPLAY is exported",
            path.display()
        )
    })?;
    Ok(socket.into())
}

/// Bounded reachability probe for a compositor IPC socket without sending any
/// request bytes, distinguishing a live same-user listener from a missing/dead
/// socket (`NotFound` / `ConnectionRefused`) or an inconclusive error.
pub(super) fn probe_ipc_socket(path: &Path) -> IpcSocketState {
    if !path.is_absolute() {
        return IpcSocketState::Inconclusive;
    }
    let timeout = crate::interaction::operation_deadline(Duration::from_millis(200))
        .saturating_duration_since(Instant::now());
    if timeout.is_zero() {
        return IpcSocketState::Inconclusive;
    }
    let Ok(socket) = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)
    else {
        return IpcSocketState::Inconclusive;
    };
    let Ok(addr) = socket2::SockAddr::unix(path) else {
        return IpcSocketState::Inconclusive;
    };
    match socket.connect_timeout(&addr, timeout) {
        Ok(()) => {
            let stream: UnixStream = socket.into();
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
