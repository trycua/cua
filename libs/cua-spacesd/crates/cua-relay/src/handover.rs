// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Deploys without downtime (CUA-1774): one relay at a time owns the state
//! directory, and the next one waits beside it.
//!
//! The relay keeps its state in files it loads at start and rewrites as it
//! goes, so two processes must never use the same state directory at once.
//! [`StateLock`] enforces that with an exclusive `flock` on
//! `<state dir>/.relay.lock`. The kernel drops the lock when the process
//! exits, however it exits, so a crash never leaves it stale.
//!
//! A rolling deploy then hands over like this:
//!
//! 1. The new relay starts on the same node (same volume), binds its port
//!    and finds the lock taken. It waits in **standby**: it does not
//!    accept connections yet, so the kernel queues them (the listen
//!    backlog) instead of anyone seeing an error, and its health port
//!    answers, so Kubernetes routes to it and stops the old relay.
//! 2. The old relay gets SIGTERM, closes every machine tunnel and mesh
//!    connection so they reconnect at once, lets open requests finish
//!    (`CUA_RELAY_SHUTDOWN_GRACE_SECS`), saves usage and exits.
//! 3. The lock is free: the new relay loads the state the old one left and
//!    starts accepting, queued requests and reconnecting machines first.
//!    For a short while after start, a request for a known machine that
//!    is not back yet waits for it (`CUA_RELAY_RECONNECT_GRACE_SECS`)
//!    instead of failing.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use axum::{routing::get, Router};

/// The lock file's name in the state directory.
pub const LOCK_FILE: &str = ".relay.lock";

/// The lock file for state directory `dir`.
pub fn lock_path(dir: &Path) -> PathBuf {
    dir.join(LOCK_FILE)
}

/// The directory `file` is in (`.` for a bare name).
pub fn dir_of(file: &Path) -> PathBuf {
    match file.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// Exclusive ownership of a state directory, held until dropped or until
/// the process exits.
#[derive(Debug)]
pub struct StateLock {
    _file: File,
    path: PathBuf,
}

impl StateLock {
    fn open(path: &Path) -> std::io::Result<File> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.open(path)
    }

    /// Takes the lock if no one holds it; `None` when another process does.
    pub fn try_acquire(path: &Path) -> std::io::Result<Option<Self>> {
        let file = Self::open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self {
                _file: file,
                path: path.to_path_buf(),
            })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    /// Takes the lock, waiting (standby) for as long as another process
    /// holds it.
    pub async fn acquire(path: &Path) -> std::io::Result<Self> {
        if let Some(lock) = Self::try_acquire(path)? {
            return Ok(lock);
        }
        tracing::info!(
            lock = %path.display(),
            "standby: another relay owns the state directory; waiting for it to exit"
        );
        let started = std::time::Instant::now();
        let owned = path.to_path_buf();
        let lock = tokio::task::spawn_blocking(move || {
            let file = Self::open(&owned)?;
            file.lock()?;
            Ok::<_, std::io::Error>(Self {
                _file: file,
                path: owned,
            })
        })
        .await
        .map_err(std::io::Error::other)??;
        tracing::info!(
            waited_ms = started.elapsed().as_millis() as u64,
            "took over the state directory from the previous relay"
        );
        Ok(lock)
    }

    /// Takes the lock of every directory in `dirs`, each once however it is
    /// written, in one order for every relay, so two never wait for each
    /// other. A directory that takes no lock file is an error before the
    /// first wait: this relay could not run, so it must not take over.
    pub async fn acquire_all(dirs: &[PathBuf]) -> std::io::Result<Vec<Self>> {
        let mut real: Vec<PathBuf> = Vec::new();
        for dir in dirs {
            std::fs::create_dir_all(dir)?;
            let dir = std::fs::canonicalize(dir)?;
            if !real.contains(&dir) {
                real.push(dir);
            }
        }
        real.sort();
        let paths: Vec<PathBuf> = real.iter().map(|dir| lock_path(dir)).collect();
        for path in &paths {
            Self::open(path)?;
        }
        let mut locks = Vec::new();
        for path in &paths {
            locks.push(Self::acquire(path).await?);
        }
        Ok(locks)
    }

    /// The lock file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Serves `GET /healthz` (204) on `listener` until the process exits: the
/// probe port, answering in standby too, when the main port does not
/// accept yet.
pub async fn serve_health(listener: tokio::net::TcpListener) -> std::io::Result<()> {
    let router = Router::new()
        .route("/healthz", get(crate::route_marker::healthz))
        .layer(axum::middleware::from_fn(crate::server::security_headers));
    axum::serve(listener, router).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_file_name_is_in_the_current_directory() {
        assert_eq!(dir_of(Path::new("relay.json")), Path::new("."));
        assert_eq!(dir_of(Path::new("a/relay.json")), Path::new("a"));
    }

    #[tokio::test]
    async fn every_directory_is_locked_once_in_one_order() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        for dirs in [[a.clone(), b.clone(), a.clone()], [b.clone(), a.clone(), b]] {
            let locks = StateLock::acquire_all(&dirs).await.unwrap();
            let held: Vec<_> = locks
                .iter()
                .map(|l| l.path().parent().unwrap().file_name().unwrap())
                .collect();
            assert_eq!(held, ["a", "b"]);
        }
        // A directory that takes no lock file: refused without waiting for
        // the other one, which a running relay owns.
        let _running = StateLock::acquire(&lock_path(&a)).await.unwrap();
        let bad = dir.path().join("c");
        std::fs::create_dir_all(lock_path(&bad)).unwrap();
        let both = [a, bad];
        let refused = StateLock::acquire_all(&both);
        let refused = tokio::time::timeout(std::time::Duration::from_secs(5), refused).await;
        assert!(refused.expect("did not wait").is_err());
    }

    #[test]
    fn one_owner_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = lock_path(dir.path());
        let first = StateLock::try_acquire(&path).unwrap().expect("free");
        assert!(StateLock::try_acquire(&path).unwrap().is_none());
        drop(first);
        assert!(StateLock::try_acquire(&path).unwrap().is_some());
    }

    #[tokio::test]
    async fn standby_takes_over_when_released() {
        let dir = tempfile::tempdir().unwrap();
        let path = lock_path(dir.path());
        let first = StateLock::try_acquire(&path).unwrap().expect("free");
        let waiter = tokio::spawn({
            let path = path.clone();
            async move { StateLock::acquire(&path).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!waiter.is_finished(), "took the lock while it was held");
        drop(first);
        let second = tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("took over")
            .unwrap()
            .unwrap();
        assert_eq!(second.path(), path);
    }
}
