//! Accepting local connections without giving up.
//!
//! `accept()` fails for reasons that pass: the process or the system is out
//! of file descriptors (`EMFILE`, `ENFILE`), the kernel is out of buffers, or
//! the client hung up while it was queued (`ECONNABORTED`; macOS also reports
//! this as `EINVAL`). The listener is still good after every one of them, so
//! a loop that ends on an error turns a short shortage into a dead port.
//! [`accept`] retries instead. A loop stops by dropping its listener or
//! aborting its task.

use std::{future::Future, io, time::Duration};
use tokio::net::{TcpListener, TcpStream};

/// The wait after the first failure; it doubles up to [`MAX_BACKOFF`].
const MIN_BACKOFF: Duration = Duration::from_millis(5);
/// The longest wait between two tries.
const MAX_BACKOFF: Duration = Duration::from_secs(1);

/// A listener [`accept`] can wait on.
pub trait Listener: Send + 'static {
    /// An accepted connection.
    type Conn: Send + 'static;
    /// One `accept()` call.
    fn accept_once(&self) -> impl Future<Output = io::Result<Self::Conn>> + Send;
}

impl Listener for TcpListener {
    type Conn = TcpStream;
    async fn accept_once(&self) -> io::Result<TcpStream> {
        self.accept().await.map(|(stream, _)| stream)
    }
}

#[cfg(unix)]
impl Listener for tokio::net::UnixListener {
    type Conn = tokio::net::UnixStream;
    async fn accept_once(&self) -> io::Result<Self::Conn> {
        self.accept().await.map(|(stream, _)| stream)
    }
}

/// The next connection on `listener`. A failed `accept()` is logged (`what`
/// names the listener) and tried again after a short, growing wait, so a
/// shortage neither ends the caller's loop nor makes it spin.
pub async fn accept<L: Listener + Sync>(listener: &L, what: &str) -> L::Conn {
    let mut backoff = MIN_BACKOFF;
    loop {
        match listener.accept_once().await {
            Ok(conn) => return conn,
            Err(error) => {
                if backoff == MIN_BACKOFF {
                    tracing::warn!(%error, what, "accept failed; retrying");
                } else {
                    tracing::debug!(%error, what, "accept failed again; retrying");
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
}

/// A listener for tests whose first `accept()` calls fail.
#[cfg(any(test, feature = "testing"))]
#[derive(Debug)]
pub struct FailFirst<L> {
    listener: L,
    errors: std::sync::Mutex<std::collections::VecDeque<io::Error>>,
}

#[cfg(any(test, feature = "testing"))]
impl<L> FailFirst<L> {
    /// Fails once with each of `errors`, then accepts from `listener`.
    pub fn new(listener: L, errors: impl IntoIterator<Item = io::Error>) -> Self {
        Self {
            listener,
            errors: std::sync::Mutex::new(errors.into_iter().collect()),
        }
    }
}

#[cfg(any(test, feature = "testing"))]
impl<L: Listener + Sync> Listener for FailFirst<L> {
    type Conn = L::Conn;
    async fn accept_once(&self) -> io::Result<L::Conn> {
        let error = self.errors.lock().unwrap().pop_front();
        match error {
            Some(e) => Err(e),
            None => self.listener.accept_once().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::Instant;

    /// Fails `failures` times, then "accepts".
    struct Scripted(std::sync::atomic::AtomicU32);

    impl Listener for Scripted {
        type Conn = ();
        async fn accept_once(&self) -> io::Result<()> {
            use std::sync::atomic::Ordering::SeqCst;
            let left = self.0.load(SeqCst);
            if left == 0 {
                return Ok(());
            }
            self.0.store(left - 1, SeqCst);
            Err(io::Error::other("too many open files"))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn failures_back_off_up_to_a_second_and_never_give_up() {
        let start = Instant::now();
        accept(&Scripted(3.into()), "test").await;
        // 5 + 10 + 20 ms.
        assert_eq!(start.elapsed().as_millis(), 35);

        let start = Instant::now();
        accept(&Scripted(100.into()), "test").await;
        // 5, 10, ... 640 ms (1275 ms in all), then 92 waits of a second.
        assert_eq!(start.elapsed().as_millis(), 1_275 + 92_000);
    }

    #[tokio::test]
    async fn the_connection_queued_during_a_failure_is_accepted() {
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let client = TcpStream::connect(addr).await.unwrap();
        let listener = FailFirst::new(tcp, [io::ErrorKind::ConnectionAborted.into()]);
        let served = tokio::time::timeout(Duration::from_secs(5), accept(&listener, "test"))
            .await
            .unwrap();
        assert_eq!(served.peer_addr().unwrap(), client.local_addr().unwrap());
    }
}
