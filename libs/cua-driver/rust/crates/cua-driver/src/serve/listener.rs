// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The daemon's local endpoint: bind it, then accept authenticated clients.
//!
//! Each OS supplies a `Listener` with the same three methods. Everything
//! after an accepted client is shared by the serve loop.

#[cfg(unix)]
#[path = "listener/unix.rs"]
mod os;
#[cfg(target_os = "windows")]
#[path = "listener/windows.rs"]
mod os;

#[cfg(all(test, unix))]
pub(super) use os::remove_stale_socket;
pub(super) use os::Listener;

/// A client whose OS credentials match this daemon's user.
pub(super) struct Client {
    pub reader: os::Reader,
    pub writer: cua_driver_core::ipc::lanes::ServerWriter,
    /// The peer is the process that embeds this daemon.
    pub is_embedded_host: bool,
}
