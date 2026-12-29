// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Listener tasks whose end can be awaited, up to the moment their ports are
//! free for the next bind.
//!
//! Closing a listener is not enough for that. A process started meanwhile,
//! by any part of this one, has a copy of every open socket between `fork`
//! and `exec`, and the port stays taken until the last copy closes. So a
//! [`Hold`] keeps a close-on-exec pipe open for as long as its listeners:
//! whoever copied a listener copied the pipe too, and the pipe reads as
//! ended once all of them let go.

use std::sync::Arc;

use tokio::net::{TcpListener, ToSocketAddrs};
use tokio::sync::watch;

/// The listeners of one kind. Their end can be awaited, also by someone who
/// did not start or cancel them: a synchronous revocation cancels, and the
/// next start on the same port waits here until the port is free.
pub(crate) struct Listeners(watch::Sender<()>);

impl Default for Listeners {
    fn default() -> Self {
        Self(watch::Sender::new(()))
    }
}

impl Listeners {
    /// A hold for the listeners of one start. Take it before binding.
    pub(crate) fn hold(&self) -> Hold {
        Hold(Arc::new(Held {
            #[cfg(unix)]
            copies: std::sync::Mutex::default(),
            _running: self.0.subscribe(),
        }))
    }

    /// Waits until no hold is left and the ports are free. Cancel the tasks
    /// first.
    pub(crate) async fn ended(&self) {
        self.0.closed().await;
    }
}

/// Counts its listeners as running until it and its clones are dropped and
/// the ports are free. Drop the listeners first.
#[derive(Clone)]
pub(crate) struct Hold(
    /// Kept alive for its `Drop`; read directly on Unix to track descriptor copies.
    #[cfg_attr(not(unix), allow(dead_code))]
    Arc<Held>,
);

struct Held {
    #[cfg(unix)]
    copies: std::sync::Mutex<Option<copies::Copies>>,
    /// While this lives, [`Listeners::ended`] waits.
    _running: watch::Receiver<()>,
}

impl Hold {
    /// Binds a listener under this hold.
    pub(crate) async fn bind(&self, address: impl ToSocketAddrs) -> std::io::Result<TcpListener> {
        #[cfg(unix)]
        {
            let mut copies = self.0.copies.lock().expect("copies");
            if copies.is_none() {
                *copies = Some(copies::Copies::new()?);
            }
        }
        let listener = TcpListener::bind(address).await?;
        #[cfg(unix)]
        if let Some(copies) = self.0.copies.lock().expect("copies").as_mut() {
            copies.cover(&listener)?;
        }
        Ok(listener)
    }

    /// Runs `task`, which owns a listener of this hold.
    pub(crate) fn spawn<F>(&self, task: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let hold = self.clone();
        tokio::spawn(async move {
            task.await;
            drop(hold);
        });
    }
}

#[cfg(unix)]
impl Drop for Held {
    fn drop(&mut self) {
        let copies = self.copies.get_mut().ok().and_then(Option::take);
        let (Some(copies), Ok(runtime)) = (copies, tokio::runtime::Handle::try_current()) else {
            return;
        };
        let running = self._running.clone();
        runtime.spawn(async move {
            copies.closed().await;
            drop(running);
        });
    }
}

#[cfg(unix)]
mod copies {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::time::Duration;

    use tokio::io::AsyncReadExt as _;

    /// A child gets to `exec` in milliseconds. One that never does, or a
    /// pipe that leaked into a program, must not block every later start:
    /// after this the bind itself says whether the port is free.
    const LIMIT: Duration = Duration::from_secs(5);

    /// The pipe that every copy of the listeners is copied with.
    pub(super) struct Copies {
        ended: io::PipeReader,
        /// Opened before the listeners.
        first: io::PipeWriter,
        /// Numbered above the listeners. `exec` closes descriptors in the
        /// order of their numbers, so the two ends enclose the listeners.
        last: Option<OwnedFd>,
    }

    impl Copies {
        pub(super) fn new() -> io::Result<Self> {
            let (ended, first) = io::pipe()?;
            Ok(Self {
                ended,
                first,
                last: None,
            })
        }

        pub(super) fn cover(&mut self, listener: &impl AsRawFd) -> io::Result<()> {
            let listener = listener.as_raw_fd();
            if self.last.as_ref().is_some_and(|l| l.as_raw_fd() > listener) {
                return Ok(());
            }
            // SAFETY: duplicates a descriptor this holds.
            let fd =
                unsafe { libc::fcntl(self.first.as_raw_fd(), libc::F_DUPFD_CLOEXEC, listener + 1) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: a fresh descriptor nothing else owns.
            self.last = Some(unsafe { OwnedFd::from_raw_fd(fd) });
            Ok(())
        }

        /// Waits until every process that copied the listeners has closed
        /// them. This process closed its own before.
        pub(super) async fn closed(self) {
            let Self { ended, first, last } = self;
            drop((first, last));
            let read = async {
                let mut ended = tokio::net::unix::pipe::Receiver::from_owned_fd(ended.into())?;
                ended.read(&mut [0u8; 1]).await
            };
            match tokio::time::timeout(LIMIT, read).await {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => tracing::warn!(%error, "cannot tell when a port is free"),
                Err(_) => tracing::warn!("a process still holds a copy of a closed listener"),
            }
        }
    }
}

/// Ports for tests that bind, close and bind again.
#[cfg(test)]
pub(crate) mod testing {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::Listeners;

    /// Whether nothing listens on `port`. Both addresses: some systems let
    /// one be bound while the other is.
    pub(crate) async fn is_free(port: u16) -> bool {
        for ip in ["127.0.0.1", "0.0.0.0"] {
            let listeners = Listeners::default();
            let hold = listeners.hold();
            let bound = hold.bind((ip, port)).await;
            let free = bound.is_ok();
            drop(bound);
            drop(hold);
            // This probe must not be what the next bind finds.
            listeners.ended().await;
            if !free {
                return false;
            }
        }
        true
    }

    /// A free port outside the range systems hand out themselves (from
    /// 32768 on Linux, 49152 elsewhere): no other socket gets it while the
    /// test has it closed.
    pub(crate) async fn free_port() -> u16 {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        loop {
            // Test processes that run together start apart.
            let n = std::process::id()
                .wrapping_mul(64)
                .wrapping_add(NEXT.fetch_add(1, Ordering::Relaxed));
            let port = 10_000 + u16::try_from(n % 20_000).expect("below 20000");
            if is_free(port).await {
                return port;
            }
        }
    }

    pub(crate) async fn free_ports<const N: usize>() -> [u16; N] {
        let mut ports = [0; N];
        for port in &mut ports {
            *port = free_port().await;
        }
        ports
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{free_port, is_free};
    use super::*;

    #[tokio::test]
    async fn a_bind_that_fails_or_is_dropped_ends_its_hold() {
        let port = free_port().await;
        let listeners = Listeners::default();
        let hold = listeners.hold();
        let listener = hold.bind(("127.0.0.1", port)).await.unwrap();
        assert!(hold.bind(("127.0.0.1", port)).await.is_err());
        drop(listener);
        drop(hold);
        listeners.ended().await;
        assert!(is_free(port).await);
    }

    /// The port is only free once a child that was forked while the listener
    /// was open has reached `exec`.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_end_waits_for_a_child_that_copied_the_listener() {
        use std::io::{Read as _, Write as _};
        use std::os::fd::AsRawFd as _;
        use std::os::unix::process::CommandExt as _;
        use std::time::Duration;

        let port = free_port().await;
        let listeners = Listeners::default();
        let hold = listeners.hold();
        let listener = hold.bind(("127.0.0.1", port)).await.unwrap();

        let (mut forked, tell) = std::io::pipe().unwrap();
        let (wait, mut proceed) = std::io::pipe().unwrap();
        let child = std::thread::spawn(move || {
            let mut command = std::process::Command::new("true");
            let (tell_fd, wait_fd) = (tell.as_raw_fd(), wait.as_raw_fd());
            // SAFETY: only read and write run between fork and exec.
            unsafe {
                command.pre_exec(move || {
                    let mut byte = 0u8;
                    if libc::write(tell_fd, (&raw const byte).cast(), 1) == 1
                        && libc::read(wait_fd, (&raw mut byte).cast(), 1) == 1
                    {
                        return Ok(());
                    }
                    Err(std::io::Error::last_os_error())
                });
            }
            let status = command.status();
            drop((tell, wait));
            status
        });
        forked.read_exact(&mut [0]).unwrap();

        drop(listener);
        drop(hold);
        let ended = listeners.ended();
        tokio::pin!(ended);
        let waited = tokio::time::timeout(Duration::from_millis(200), &mut ended)
            .await
            .is_err();
        // Before any assertion: a failed one must not leave the child behind.
        proceed.write_all(&[0]).unwrap();
        assert!(child.join().unwrap().unwrap().success());
        assert!(waited, "ended while the child still had the port");
        ended.await;
        assert!(is_free(port).await);
    }
}
