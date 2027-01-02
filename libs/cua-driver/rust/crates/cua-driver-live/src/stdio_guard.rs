// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Isolate the MCP / private-worker JSON-RPC `stdout` stream from accidental
//! non-JSON process output.
//!
//! When Cua Driver runs as an MCP server or private SDK worker over stdio,
//! file descriptor 1 (`STDOUT_FILENO`) is initially the JSON-RPC frame pipe.
//! Native desktop libraries (Xlib, GLib, PipeWire, Mesa, portal helpers) or
//! inherited child descriptors writing a diagnostic line to `stdout` corrupt
//! strict JSON-RPC callers with `JSONDecodeError`.
//!
//! [`isolate_protocol_stdout`] flushes Rust's `stdout`, duplicates the
//! original `stdout` descriptor with `FD_CLOEXEC` for exclusive use by the
//! JSON-RPC writer, and redirects `STDOUT_FILENO` to `STDERR_FILENO` (falling
//! back to `/dev/null` if `stderr` is closed) so all incidental writes route
//! away from the JSON-RPC pipe.

use std::io::{self, Write};
use std::pin::Pin;
#[cfg(unix)]
use std::sync::{Mutex, OnceLock};
use std::task::{Context, Poll};
use tokio::io::AsyncWrite;

#[cfg(unix)]
const EBADF: i32 = 9;

#[cfg(unix)]
static PROTOCOL_STDOUT: OnceLock<Mutex<Option<std::fs::File>>> = OnceLock::new();

#[cfg(unix)]
fn dup_with_cloexec(fd: std::os::fd::BorrowedFd<'_>) -> io::Result<std::fs::File> {
    // `try_clone_to_owned` duplicates the descriptor with `FD_CLOEXEC` so child
    // processes never inherit an open write handle to the JSON-RPC pipe.
    Ok(std::fs::File::from(fd.try_clone_to_owned()?))
}

#[cfg(unix)]
fn dup2_retry(src: std::os::fd::RawFd, dst: std::os::fd::RawFd) -> io::Result<()> {
    extern "C" {
        fn dup2(src: std::ffi::c_int, dst: std::ffi::c_int) -> std::ffi::c_int;
    }
    loop {
        if unsafe { dup2(src, dst) } >= 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

#[cfg(unix)]
fn redirect_fd_to_target_or_devnull(
    target_fd: std::os::fd::RawFd,
    dst_fd: std::os::fd::RawFd,
) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    match dup2_retry(target_fd, dst_fd) {
        Ok(()) => Ok(()),
        Err(err) if err.raw_os_error() == Some(EBADF) => {
            let devnull = std::fs::OpenOptions::new().write(true).open("/dev/null")?;
            dup2_retry(devnull.as_raw_fd(), dst_fd)
        }
        Err(err) => Err(err),
    }
}

/// Claim the process's original `stdout` for JSON-RPC framing and redirect
/// `STDOUT_FILENO` to `STDERR_FILENO` (or `/dev/null` if `stderr` is closed).
/// Idempotent within a process.
pub fn isolate_protocol_stdout() -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        let slot = PROTOCOL_STDOUT.get_or_init(|| Mutex::new(None));
        let mut guard = slot.lock().unwrap_or_else(|p| p.into_inner());
        if guard.is_some() {
            return Ok(());
        }
        // Flush any buffered Rust stdout bytes to the original fd 1 before
        // redirecting fd 1 away from the protocol pipe.
        let _ = io::stdout().flush();
        let file = dup_with_cloexec(io::stdout().as_fd())?;
        redirect_fd_to_target_or_devnull(2, 1)?;
        *guard = Some(file);
    }
    Ok(())
}

/// Synchronous writer bound to the isolated JSON-RPC protocol `stdout`.
pub enum ProtocolStdout {
    #[cfg(unix)]
    File(std::fs::File),
    Std(io::Stdout),
}

impl Write for ProtocolStdout {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::File(file) => file.write(buf),
            Self::Std(out) => out.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::File(file) => file.flush(),
            Self::Std(out) => out.flush(),
        }
    }
}

/// Asynchronous writer bound to the isolated JSON-RPC protocol `stdout`.
pub enum AsyncProtocolStdout {
    #[cfg(unix)]
    File(tokio::fs::File),
    Std(tokio::io::Stdout),
}

impl AsyncWrite for AsyncProtocolStdout {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            #[cfg(unix)]
            Self::File(file) => Pin::new(file).poll_write(cx, buf),
            Self::Std(out) => Pin::new(out).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            Self::File(file) => Pin::new(file).poll_flush(cx),
            Self::Std(out) => Pin::new(out).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            Self::File(file) => Pin::new(file).poll_shutdown(cx),
            Self::Std(out) => Pin::new(out).poll_shutdown(cx),
        }
    }
}

/// Obtain a synchronous writer to the JSON-RPC `stdout` stream.
///
/// When [`isolate_protocol_stdout`] has been invoked at the binary/MCP
/// boundary, returns a cloned handle to the saved `FD_CLOEXEC` descriptor;
/// otherwise falls back to standard `io::stdout()` without mutating fd 1.
pub fn protocol_stdout() -> io::Result<ProtocolStdout> {
    #[cfg(unix)]
    if let Some(slot) = PROTOCOL_STDOUT.get() {
        let guard = slot.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(file) = guard.as_ref() {
            return Ok(ProtocolStdout::File(file.try_clone()?));
        }
    }
    Ok(ProtocolStdout::Std(io::stdout()))
}

/// Obtain an asynchronous writer to the JSON-RPC `stdout` stream.
pub fn async_protocol_stdout() -> io::Result<AsyncProtocolStdout> {
    #[cfg(unix)]
    {
        if let ProtocolStdout::File(file) = protocol_stdout()? {
            return Ok(AsyncProtocolStdout::File(tokio::fs::File::from_std(file)));
        }
    }
    Ok(AsyncProtocolStdout::Std(tokio::io::stdout()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_stdout_without_isolation_uses_std_without_hijacking_fd1() {
        assert!(matches!(protocol_stdout().unwrap(), ProtocolStdout::Std(_)));
        assert!(matches!(
            async_protocol_stdout().unwrap(),
            AsyncProtocolStdout::Std(_)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn dup_with_cloexec_preserves_stream_and_sets_cloexec() {
        use std::io::Read as _;
        use std::os::fd::{AsFd as _, AsRawFd as _};

        extern "C" {
            fn fcntl(fd: std::ffi::c_int, cmd: std::ffi::c_int, ...) -> std::ffi::c_int;
        }
        const F_GETFD: std::ffi::c_int = 1;
        const FD_CLOEXEC: std::ffi::c_int = 1;

        let (mut reader, writer) = io::pipe().unwrap();
        let mut cloned = dup_with_cloexec(writer.as_fd()).unwrap();
        let flags = unsafe { fcntl(cloned.as_raw_fd(), F_GETFD) };
        assert!(flags >= 0, "fcntl(F_GETFD) failed");
        assert_ne!(flags & FD_CLOEXEC, 0, "duplicated fd must set FD_CLOEXEC");

        drop(writer);
        cloned.write_all(b"{\"ok\":true}\n").unwrap();
        cloned.flush().unwrap();
        drop(cloned);

        let mut received = String::new();
        reader.read_to_string(&mut received).unwrap();
        assert_eq!(received, "{\"ok\":true}\n");
    }

    #[cfg(unix)]
    #[test]
    fn redirect_fd_routes_incidental_writes_separately_from_protocol_pipe() {
        use std::io::Read as _;
        use std::os::fd::{AsFd as _, AsRawFd as _};

        let (mut proto_rx, mut original_stdout) = io::pipe().unwrap();
        let (mut stderr_rx, stderr_tx) = io::pipe().unwrap();

        let mut protocol_out = dup_with_cloexec(original_stdout.as_fd()).unwrap();
        redirect_fd_to_target_or_devnull(stderr_tx.as_raw_fd(), original_stdout.as_raw_fd())
            .unwrap();

        protocol_out.write_all(b"{\"jsonrpc\":\"2.0\"}\n").unwrap();
        protocol_out.flush().unwrap();
        original_stdout.write_all(b"incidental noise\n").unwrap();
        original_stdout.flush().unwrap();

        drop(protocol_out);
        drop(original_stdout);
        drop(stderr_tx);

        let mut proto_buf = String::new();
        proto_rx.read_to_string(&mut proto_buf).unwrap();
        assert_eq!(proto_buf, "{\"jsonrpc\":\"2.0\"}\n");

        let mut stderr_buf = String::new();
        stderr_rx.read_to_string(&mut stderr_buf).unwrap();
        assert_eq!(stderr_buf, "incidental noise\n");
    }

    #[cfg(unix)]
    #[test]
    fn redirect_fd_falls_back_to_devnull_when_target_is_closed() {
        use std::io::Read as _;
        use std::os::fd::{AsFd as _, AsRawFd as _};

        let (mut proto_rx, mut original_stdout) = io::pipe().unwrap();
        let mut protocol_out = dup_with_cloexec(original_stdout.as_fd()).unwrap();

        // `-1` reliably yields EBADF without racing with parallel tests.
        redirect_fd_to_target_or_devnull(-1, original_stdout.as_raw_fd()).unwrap();

        original_stdout.write_all(b"discarded noise\n").unwrap();
        original_stdout.flush().unwrap();
        protocol_out.write_all(b"{\"id\":1}\n").unwrap();
        protocol_out.flush().unwrap();

        drop(original_stdout);
        drop(protocol_out);

        let mut proto_buf = String::new();
        proto_rx.read_to_string(&mut proto_buf).unwrap();
        assert_eq!(proto_buf, "{\"id\":1}\n");
    }
}
