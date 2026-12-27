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

/// True when an `accept` error reflects a permanently broken listener rather
/// than a transient condition such as descriptor exhaustion or an aborted
/// handshake.
pub(crate) fn is_fatal_accept_error(error: &std::io::Error) -> bool {
    let Some(code) = error.raw_os_error() else {
        return false;
    };
    #[cfg(unix)]
    {
        matches!(
            code,
            libc::EBADF | libc::EINVAL | libc::ENOTSOCK | libc::EOPNOTSUPP
        )
    }
    #[cfg(target_os = "windows")]
    {
        const WSAEINVAL: i32 = 10022;
        const WSAENOTSOCK: i32 = 10038;
        const WSAEOPNOTSUPP: i32 = 10045;
        const WSANOTINITIALISED: i32 = 10093;
        matches!(
            code,
            WSAENOTSOCK | WSAEINVAL | WSANOTINITIALISED | WSAEOPNOTSUPP
        )
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        let _ = code;
        false
    }
}

/// Log a transient failed accept, then pause before retrying.
pub(crate) async fn back_off_after_accept_error(
    listener: impl std::fmt::Display,
    error: std::io::Error,
) {
    tracing::warn!("accept on {listener} failed: {error}; retrying");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
}

#[cfg(test)]
mod accept_error_tests {
    use super::is_fatal_accept_error;

    #[test]
    fn non_os_errors_are_not_fatal() {
        let error = std::io::Error::other("transient");
        assert!(!is_fatal_accept_error(&error));
    }

    #[cfg(unix)]
    #[test]
    fn classifies_unix_fatal_and_transient_accept_errors() {
        for code in [libc::EBADF, libc::EINVAL, libc::ENOTSOCK, libc::EOPNOTSUPP] {
            let error = std::io::Error::from_raw_os_error(code);
            assert!(is_fatal_accept_error(&error), "expected fatal: {code}");
        }
        for code in [
            libc::EMFILE,
            libc::ENFILE,
            libc::ECONNABORTED,
            libc::EAGAIN,
            libc::EINTR,
        ] {
            let error = std::io::Error::from_raw_os_error(code);
            assert!(!is_fatal_accept_error(&error), "expected transient: {code}");
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn classifies_windows_fatal_and_transient_accept_errors() {
        for code in [10022, 10038, 10045, 10093] {
            let error = std::io::Error::from_raw_os_error(code);
            assert!(is_fatal_accept_error(&error), "expected fatal: {code}");
        }
        for code in [10024, 10035, 10053, 10054] {
            let error = std::io::Error::from_raw_os_error(code);
            assert!(!is_fatal_accept_error(&error), "expected transient: {code}");
        }
    }
}
