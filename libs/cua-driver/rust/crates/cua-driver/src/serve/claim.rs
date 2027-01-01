// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Claiming an endpoint: the lock, the PID file and the refusal to start
//! beside another daemon.

use std::fs::File;
use std::time::{Duration, Instant};

use cua_driver_core::daemon::{probe_presence, DaemonPresence};
use cua_driver_core::paths::AppPaths;

use super::control::endpoint_still_held;

/// Where `serve` records its PID.
pub enum PidFile {
    /// The file `--pid-file` names, on any socket.
    At(String),
    /// The default pid file, only while serving the default endpoint. That
    /// file identifies the default daemon, so a daemon on another socket must
    /// not overwrite it.
    DefaultEndpoint,
}

impl PidFile {
    pub fn from_arg(pid_file: Option<String>) -> Self {
        pid_file.map_or(Self::DefaultEndpoint, Self::At)
    }

    pub(super) fn path(&self, serves_default_endpoint: impl FnOnce() -> bool) -> Option<String> {
        match self {
            Self::At(path) => Some(path.clone()),
            Self::DefaultEndpoint => serves_default_endpoint().then(default_pid_file_path),
        }
    }
}

/// Returns the platform default PID file path.
fn default_pid_file_path() -> String {
    crate::bundle::app_paths().pid_file
}

/// Read the PID stored in `pid_file_path`, if any.
pub(super) fn read_pid_file(pid_file_path: &str) -> Option<u32> {
    std::fs::read_to_string(pid_file_path)
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

/// Remove `pid_file_path` only while it still names this process. The default
/// pid file is shared by daemons on different sockets, so another daemon may
/// own it by the time this one exits.
pub(super) fn remove_owned_pid_file(pid_file_path: &str) {
    if read_pid_file(pid_file_path) == Some(std::process::id()) {
        let _ = std::fs::remove_file(pid_file_path);
    }
}

/// The one refusal for a launch that finds another daemon on its socket,
/// whether that daemon answers or still holds the lock while it starts.
fn already_running_message(socket_path: &str, pid: Option<u32>) -> String {
    let pid_hint = pid.map(|pid| format!(" (pid {pid})")).unwrap_or_default();
    format!(
        "Cua Driver daemon is already running on {socket_path}{pid_hint}. Run `cua-driver stop` first."
    )
}

/// How long a launch waits for the daemon lock. `stop` returns once the old
/// daemon stops answering, a moment before it drops the lock, and a presence
/// probe takes the lock for an instant.
const DAEMON_LOCK_WAIT: Duration = Duration::from_secs(2);

/// Take an exclusive lock on `lock_path`, retrying for up to `wait` while
/// another daemon holds it. The OS drops the lock when the returned file
/// closes or the process dies, so a crashed daemon never blocks a relaunch.
pub(super) fn claim_daemon_lock(
    lock_path: &std::path::Path,
    socket_path: &str,
    wait: Duration,
) -> anyhow::Result<File> {
    if let Some(dir) = lock_path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let lock = options
        .open(lock_path)
        .map_err(|e| anyhow::anyhow!("open daemon lock {}: {e}", lock_path.display()))?;
    let deadline = Instant::now() + wait;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                anyhow::bail!("{}", already_running_message(socket_path, None))
            }
            Err(std::fs::TryLockError::Error(e)) => {
                anyhow::bail!("lock daemon {}: {e}", lock_path.display())
            }
        }
    }
}

/// Take the standalone daemon's exclusive lock on `<socket>.lock`. Without
/// the lock, two launches that both pass the liveness probe unlink each
/// other's socket and orphan a daemon. The kernel drops the lock when the
/// returned file closes or the process dies.
#[cfg(unix)]
pub(super) fn claim_standalone_socket(socket_path: &str, wait: Duration) -> anyhow::Result<File> {
    claim_daemon_lock(&AppPaths::pipe_lock_for(socket_path), socket_path, wait)
}

#[cfg(unix)]
fn prepare_embedded_socket_path(socket_path: &str, embedded: bool) -> anyhow::Result<Option<File>> {
    if !embedded {
        return claim_standalone_socket(socket_path, DAEMON_LOCK_WAIT).map(Some);
    }
    match std::fs::symlink_metadata(socket_path) {
        Ok(_) => anyhow::bail!(
            "embedded daemon endpoint already exists at {socket_path}; the owning host must prove and remove its stale socket before spawn"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Reserve `socket_path` for this process until the returned lock drops. A
/// standalone daemon takes its lock; an embedded host already owns the name.
pub(super) fn claim_socket(socket_path: &str) -> anyhow::Result<Option<File>> {
    let embedded = cua_driver_core::embedded_mode();
    // Embedded endpoints are host-owned. The daemon must never unlink an
    // arbitrary pre-existing path between the host's safety check and bind.
    #[cfg(unix)]
    {
        prepare_embedded_socket_path(socket_path, embedded)
    }
    #[cfg(target_os = "windows")]
    {
        // Standalone pipes accept extra instances under one name, so a second
        // launch that passes the liveness probe would serve beside this one
        // and overwrite its pid file. Embedded daemons reserve their
        // host-chosen name with the first pipe instance instead.
        if embedded {
            return Ok(None);
        }
        claim_daemon_lock(
            &AppPaths::pipe_lock_for(socket_path),
            socket_path,
            DAEMON_LOCK_WAIT,
        )
        .map(Some)
    }
}

/// Names the descriptor of the socket lock a disclaimed relaunch inherits
/// from the `serve` process that claimed the socket.
#[cfg(target_os = "macos")]
pub const INHERITED_SOCKET_LOCK_FD_ENV: &str = "CUA_DRIVER_RS_INHERITED_SOCKET_LOCK_FD";

/// Take over the socket lock the launching process passed down, if the named
/// descriptor is this socket's lock file and its lock is ours to hold.
#[cfg(target_os = "macos")]
pub(super) fn adopt_inherited_socket_lock(socket_path: &str) -> Option<File> {
    use std::os::fd::FromRawFd as _;
    use std::os::unix::fs::MetadataExt as _;
    let fd: libc::c_int = crate::env_vars::var(INHERITED_SOCKET_LOCK_FD_ENV)?
        .parse()
        .ok()?;
    if fd < 0 {
        return None;
    }
    let expected = std::fs::metadata(AppPaths::pipe_lock_for(socket_path)).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } != 0 {
        return None;
    }
    let stat = unsafe { stat.assume_init() };
    if stat.st_dev as u64 != expected.dev() || stat.st_ino != expected.ino() {
        return None;
    }
    // Close it on exec before anything else can spawn, so tools and helpers
    // never inherit the lock.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } != 0 {
        return None;
    }
    // SAFETY: the descriptor is open on the lock file, which nothing else in
    // this process has opened yet.
    let lock = unsafe { File::from_raw_fd(fd) };
    // Succeeds only while this open file already holds the lock or nobody does.
    lock.try_lock().ok()?;
    Some(lock)
}

/// The daemon a launch onto `socket_path` must not start beside, with the
/// pid it reports when it answers. An endpoint that is still held counts too:
/// an embedded daemon holds no lock and may answer late, and a launch would
/// otherwise clear its Unix socket or open instances of its Windows pipe.
pub(super) fn serving_daemon(socket_path: &str) -> Option<Option<u32>> {
    let presence = probe_presence(socket_path);
    match presence {
        DaemonPresence::Serving { pid, .. } => Some(Some(pid)),
        _ if endpoint_still_held(socket_path, &presence) => Some(None),
        _ => None,
    }
}

/// Refuse a launch onto a socket another daemon serves, then claim the
/// socket for this process. Exits on refusal.
pub fn claim_socket_for_launch(socket_path: &str) -> Option<File> {
    #[cfg(target_os = "macos")]
    if let Some(lock) = adopt_inherited_socket_lock(socket_path) {
        return Some(lock);
    }
    if let Some(pid) = serving_daemon(socket_path) {
        eprintln!("{}", already_running_message(socket_path, pid));
        std::process::exit(1);
    }
    match claim_socket(socket_path) {
        Ok(lock) => lock,
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod daemon_ownership_tests {
    #[test]
    fn a_second_daemon_cannot_take_a_held_lock() {
        let directory = tempfile::tempdir().unwrap();
        let lock_path = directory.path().join("driver.lock");
        let wait = std::time::Duration::ZERO;
        let first = super::claim_daemon_lock(&lock_path, "pipe", wait).unwrap();

        let second = super::claim_daemon_lock(&lock_path, "pipe", wait);

        assert!(second.unwrap_err().to_string().contains("already running"));
        drop(first);
        assert!(super::claim_daemon_lock(&lock_path, "pipe", wait).is_ok());
    }

    #[test]
    fn a_waiting_daemon_takes_the_lock_once_it_is_released() {
        let directory = tempfile::tempdir().unwrap();
        let lock_path = directory.path().join("driver.lock");
        let first = super::claim_daemon_lock(&lock_path, "pipe", Default::default()).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            drop(first);
        });

        let second =
            super::claim_daemon_lock(&lock_path, "pipe", std::time::Duration::from_secs(5));

        release.join().unwrap();
        assert!(second.is_ok());
    }

    #[test]
    fn exit_keeps_a_pid_file_owned_by_another_daemon() {
        let directory = tempfile::tempdir().unwrap();
        let pid_file = directory.path().join("driver.pid");
        let pid_file = pid_file.to_str().unwrap();
        let other = std::process::id().wrapping_add(1);
        std::fs::write(pid_file, other.to_string()).unwrap();

        super::remove_owned_pid_file(pid_file);
        assert_eq!(super::read_pid_file(pid_file), Some(other));

        std::fs::write(pid_file, std::process::id().to_string()).unwrap();
        super::remove_owned_pid_file(pid_file);
        assert!(!std::path::Path::new(pid_file).exists());
    }
}
