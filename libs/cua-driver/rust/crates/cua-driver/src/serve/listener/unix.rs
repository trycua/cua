// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Unix-domain socket endpoint, private to the daemon's user.

use std::fs::File;

use tokio::net::unix::OwnedReadHalf;
use tokio::net::{UnixListener, UnixStream};

use super::Client;
use crate::serve::control::socket_accepts;

pub type Reader = OwnedReadHalf;

pub struct Listener {
    socket_path: String,
    socket: UnixListener,
    bound: SocketIdentity,
}

impl Listener {
    /// `socket_lock` is the standalone daemon's claim on the path. An embedded
    /// host owns its path and holds none, so nothing is cleared for it.
    pub fn bind(socket_path: &str, socket_lock: Option<&File>) -> anyhow::Result<Self> {
        if let Some(dir) = std::path::Path::new(socket_path).parent() {
            std::fs::create_dir_all(dir)?;
        }
        if socket_lock.is_some() {
            remove_stale_socket(socket_path);
        }
        let socket = UnixListener::bind(socket_path)
            .map_err(|e| anyhow::anyhow!("bind {socket_path}: {e}"))?;
        secure_local_socket(socket_path)?;
        Ok(Self {
            socket_path: socket_path.to_owned(),
            socket,
            bound: socket_identity(socket_path)?,
        })
    }

    /// Compare the bound socket itself, not the spelling of its path. Follow a
    /// symlinked default socket: clients reach whatever it points at.
    pub fn is_default_endpoint(&self) -> bool {
        std::fs::metadata(crate::serve::default_socket_path())
            .is_ok_and(|metadata| SocketIdentity::from(&metadata) == self.bound)
    }

    /// Wait for the next client this daemon may serve. An error means the
    /// socket is permanently broken.
    pub async fn accept(&mut self) -> anyhow::Result<Client> {
        let socket_path = &self.socket_path;
        loop {
            let stream = match self.socket.accept().await {
                Ok((stream, _)) => stream,
                Err(error) if is_fatal_accept_error(&error) => {
                    tracing::error!(
                        "accept on {socket_path} failed fatally: {error}; shutting down"
                    );
                    anyhow::bail!("accept on {socket_path}: {error}");
                }
                Err(error) => {
                    tracing::warn!("accept on {socket_path} failed: {error}; retrying");
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                }
            };
            if let Err(error) = authenticate_unix_peer(&stream) {
                tracing::warn!("service connection rejected before request parsing: {error}");
                continue;
            }
            let is_embedded_host = authenticate_embedded_host_connection(&stream).is_ok();
            let (reader, writer) = stream.into_split();
            return Ok(Client {
                reader,
                writer,
                is_embedded_host,
            });
        }
    }
}

impl Drop for Listener {
    /// Never unlink a replacement socket created after this one was bound.
    fn drop(&mut self) {
        remove_owned_socket(&self.socket_path, self.bound);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SocketIdentity {
    device: u64,
    inode: u64,
}

impl From<&std::fs::Metadata> for SocketIdentity {
    fn from(metadata: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt as _;
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

fn socket_identity(socket_path: &str) -> anyhow::Result<SocketIdentity> {
    Ok(SocketIdentity::from(&std::fs::symlink_metadata(
        socket_path,
    )?))
}

fn remove_owned_socket(socket_path: &str, identity: SocketIdentity) {
    let Ok(current) = socket_identity(socket_path) else {
        return;
    };
    if current == identity {
        let _ = std::fs::remove_file(socket_path);
    }
}

fn secure_local_socket(socket_path: &str) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let permissions = std::fs::Permissions::from_mode(0o600);
    std::fs::set_permissions(socket_path, permissions)
        .map_err(|e| anyhow::anyhow!("secure local daemon socket {socket_path}: {e}"))
}

/// Remove the socket a dead daemon left at `socket_path`. Only the lock holder
/// calls this, so no standalone daemon owns it. Anything that is not a socket
/// stays, and so does a socket something still listens on.
pub fn remove_stale_socket(socket_path: &str) {
    use std::os::unix::fs::FileTypeExt as _;
    if std::fs::symlink_metadata(socket_path).is_ok_and(|metadata| metadata.file_type().is_socket())
        && !socket_accepts(socket_path)
    {
        let _ = std::fs::remove_file(socket_path);
    }
}

fn authenticate_unix_peer(stream: &UnixStream) -> anyhow::Result<()> {
    let credentials = stream
        .peer_cred()
        .map_err(|error| anyhow::anyhow!("read Unix peer credentials: {error}"))?;
    let expected_uid = unsafe { libc::geteuid() };
    authenticate_unix_uid(expected_uid, credentials.uid())
}

fn authenticate_unix_uid(expected_uid: u32, actual_uid: u32) -> anyhow::Result<()> {
    if actual_uid != expected_uid {
        anyhow::bail!("reject Unix peer uid {actual_uid} for runtime owned by uid {expected_uid}");
    }
    Ok(())
}

fn authenticate_embedded_host_connection(stream: &UnixStream) -> anyhow::Result<()> {
    if !cua_driver_core::embedded_mode() {
        anyhow::bail!("trusted service sessions are disabled for a standalone shared daemon");
    }
    let peer_pid = stream
        .peer_cred()
        .map_err(|error| anyhow::anyhow!("read trusted host peer credentials: {error}"))?
        .pid()
        .ok_or_else(|| anyhow::anyhow!("trusted host peer PID is unavailable"))?;
    let expected_parent = unsafe { libc::getppid() };
    if peer_pid != expected_parent {
        anyhow::bail!(
            "trusted service session peer pid {peer_pid} does not match embedded host pid {expected_parent}"
        );
    }
    Ok(())
}

/// True when an `accept` error reflects a permanently broken socket rather
/// than a transient condition such as descriptor exhaustion or an aborted
/// handshake.
fn is_fatal_accept_error(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EBADF | libc::EINVAL | libc::ENOTSOCK | libc::EOPNOTSUPP)
    )
}

#[cfg(test)]
mod socket_tests {
    #[test]
    fn only_a_broken_socket_stops_accepting() {
        use super::is_fatal_accept_error;
        for (code, fatal) in [
            (libc::EBADF, true),
            (libc::EINVAL, true),
            (libc::ENOTSOCK, true),
            (libc::EOPNOTSUPP, true),
            (libc::EMFILE, false),
            (libc::ENFILE, false),
            (libc::ECONNABORTED, false),
            (libc::EAGAIN, false),
            (libc::EINTR, false),
        ] {
            let error = std::io::Error::from_raw_os_error(code);
            assert_eq!(is_fatal_accept_error(&error), fatal, "{code}");
        }
        assert!(!is_fatal_accept_error(&std::io::Error::other("transient")));
    }

    use super::{
        authenticate_unix_peer, authenticate_unix_uid, remove_owned_socket, remove_stale_socket,
        secure_local_socket, socket_identity,
    };
    use crate::serve::claim::claim_standalone_socket;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn every_local_service_socket_is_forced_private() {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("driver.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o770)).unwrap();

        secure_local_socket(socket.to_str().unwrap()).unwrap();
        assert_eq!(
            std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn a_second_standalone_launch_cannot_take_a_held_socket() {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("driver.sock");
        let socket = socket.to_str().unwrap();
        let first = claim_standalone_socket(socket, std::time::Duration::ZERO).unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(socket).unwrap();

        let second = claim_standalone_socket(socket, std::time::Duration::ZERO);

        assert!(second.unwrap_err().to_string().contains("already running"));
        assert!(std::path::Path::new(socket).exists());
        drop(first);
        assert!(claim_standalone_socket(socket, std::time::Duration::ZERO).is_ok());
    }

    #[test]
    fn only_a_stale_socket_is_cleared_and_only_after_the_claim() {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("driver.sock");
        let path = socket.to_str().unwrap();
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());

        let lock = claim_standalone_socket(path, std::time::Duration::ZERO).unwrap();
        assert!(socket.exists(), "claiming alone must not unlink");
        remove_stale_socket(path);
        assert!(!socket.exists());

        std::fs::write(&socket, "not a socket").unwrap();
        remove_stale_socket(path);
        assert!(socket.exists());
        drop(lock);
    }

    #[test]
    fn cleanup_preserves_a_replacement_socket() {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("driver.sock");
        let first = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let first_identity = socket_identity(socket.to_str().unwrap()).unwrap();
        std::fs::remove_file(&socket).unwrap();
        let _replacement = std::os::unix::net::UnixListener::bind(&socket).unwrap();

        remove_owned_socket(socket.to_str().unwrap(), first_identity);

        assert!(socket.exists());
        drop(first);
    }

    #[tokio::test]
    async fn same_user_unix_peer_is_accepted() {
        let (left, right) = tokio::net::UnixStream::pair().expect("Unix stream pair");
        authenticate_unix_peer(&left).expect("left peer must be current user");
        authenticate_unix_peer(&right).expect("right peer must be current user");
    }

    #[test]
    fn foreign_unix_uid_is_rejected_before_request_parsing() {
        let error = authenticate_unix_uid(501, 502).unwrap_err();
        assert!(error.to_string().contains("reject Unix peer uid 502"));
    }
}
