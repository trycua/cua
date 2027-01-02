// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Keep native diagnostics and child process output off the JSON-RPC pipe.
//! Only CLI entrypoints redirect stdout. Library callers use standard output
//! until the process explicitly opts into isolation.

use std::io::{self, Write};
#[cfg(unix)]
use std::{
    fs::File,
    os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd},
    sync::{Mutex, MutexGuard},
};
use tokio::io::AsyncWrite;

#[cfg(unix)]
fn saved_stdout() -> MutexGuard<'static, Option<File>> {
    static SAVED: Mutex<Option<File>> = Mutex::new(None);
    SAVED.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(unix)]
fn dup_with_cloexec(fd: BorrowedFd<'_>) -> io::Result<File> {
    // The saved pipe must not survive exec in a child process.
    Ok(File::from(fd.try_clone_to_owned()?))
}

#[cfg(unix)]
fn redirect_fd(src: RawFd, dst: RawFd) -> io::Result<()> {
    let duplicate = |fd| loop {
        // SAFETY: dup2 validates the source and atomically replaces the
        // destination, which the caller owns for redirection.
        if unsafe { libc::dup2(fd, dst) } >= 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    };
    match duplicate(src) {
        Err(e) if e.raw_os_error() == Some(libc::EBADF) => {
            let null = File::options().write(true).open("/dev/null")?;
            duplicate(null.as_raw_fd())
        }
        result => result,
    }
}

/// Save the original JSON-RPC pipe once. On Unix, redirect ordinary stdout
/// to stderr (or /dev/null if stderr was closed) before starting the runtime.
pub fn isolate_protocol_stdout() -> io::Result<()> {
    #[cfg(unix)]
    {
        let mut saved = saved_stdout();
        if saved.is_none() {
            io::stdout().flush()?;
            let file = dup_with_cloexec(io::stdout().as_fd())?;
            redirect_fd(libc::STDERR_FILENO, libc::STDOUT_FILENO)?;
            *saved = Some(file);
        }
    }
    Ok(())
}

/// Open the protocol writer without changing the process's stdout.
pub fn protocol_stdout() -> io::Result<Box<dyn Write + Send>> {
    #[cfg(unix)]
    if let Some(file) = saved_stdout().as_ref() {
        return Ok(Box::new(file.try_clone()?));
    }
    Ok(Box::new(io::stdout()))
}

/// Async counterpart of [`protocol_stdout`].
pub fn async_protocol_stdout() -> io::Result<Box<dyn AsyncWrite + Send + Unpin>> {
    #[cfg(unix)]
    if let Some(file) = saved_stdout().as_ref() {
        return Ok(Box::new(tokio::fs::File::from_std(file.try_clone()?)));
    }
    Ok(Box::new(tokio::io::stdout()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_stdout_without_isolation_uses_std_without_hijacking_fd1() {
        drop(protocol_stdout().unwrap());
        drop(async_protocol_stdout().unwrap());
        #[cfg(unix)]
        assert!(saved_stdout().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn dup_with_cloexec_preserves_stream_and_sets_cloexec() {
        use std::io::Read as _;

        let (mut reader, writer) = io::pipe().unwrap();
        let mut cloned = dup_with_cloexec(writer.as_fd()).unwrap();
        // SAFETY: the clone owns this descriptor and F_GETFD needs no argument.
        let flags = unsafe { libc::fcntl(cloned.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0, "fcntl(F_GETFD) failed");
        assert_ne!(
            flags & libc::FD_CLOEXEC,
            0,
            "duplicated fd must set FD_CLOEXEC"
        );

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

        let (mut proto_rx, mut original_stdout) = io::pipe().unwrap();
        let (mut stderr_rx, stderr_tx) = io::pipe().unwrap();

        let mut protocol_out = dup_with_cloexec(original_stdout.as_fd()).unwrap();
        redirect_fd(stderr_tx.as_raw_fd(), original_stdout.as_raw_fd()).unwrap();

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

        let (mut proto_rx, mut original_stdout) = io::pipe().unwrap();
        let mut protocol_out = dup_with_cloexec(original_stdout.as_fd()).unwrap();

        // `-1` reliably yields EBADF without racing with parallel tests.
        redirect_fd(-1, original_stdout.as_raw_fd()).unwrap();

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
