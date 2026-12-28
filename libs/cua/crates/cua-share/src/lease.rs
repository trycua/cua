//! What ends a connection when its share does.
//!
//! A share is checked when a request starts, but what it serves can go on
//! for hours: a download, an event stream, a WebSocket, a TCP share's
//! connection. A [`Lease`] is held for as long as one of those runs, and
//! cuts the client's connection as soon as the share is stopped or expires.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use http_body::{Body, Frame, SizeHint};
use tokio_util::sync::CancellationToken;

use crate::GwBody;
use crate::model::Share;
use crate::store::ShareStore;

/// How many leases each public share has out.
#[derive(Default)]
pub(crate) struct Leases {
    public: Arc<Mutex<HashMap<String, usize>>>,
}

/// One of a public share's places, given back on drop.
struct Place {
    public: Arc<Mutex<HashMap<String, usize>>>,
    handle: String,
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut g = self.public.lock().expect("leases");
        if let Some(n) = g.get_mut(&self.handle) {
            *n -= 1;
            if *n == 0 {
                g.remove(&self.handle);
            }
        }
    }
}

/// A share in use on one connection.
pub(crate) struct Lease {
    watch: tokio::task::JoinHandle<()>,
    _place: Option<Place>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.watch.abort();
    }
}

impl Leases {
    /// Cuts `conn` when `share` ends, until the lease is dropped. `None`
    /// when the share is public and has `max` in use already.
    pub(crate) fn take(
        &self,
        store: &Arc<ShareStore>,
        share: &Share,
        conn: &Conn,
        max: usize,
    ) -> Option<Lease> {
        let place = if share.is_public() {
            let mut g = self.public.lock().expect("leases");
            let n = g.entry(share.handle.clone()).or_default();
            if *n >= max {
                return None;
            }
            *n += 1;
            Some(Place {
                public: self.public.clone(),
                handle: share.handle.clone(),
            })
        } else {
            None
        };
        let (store, handle, cut) = (store.clone(), share.handle.clone(), conn.cut.clone());
        let watch = tokio::spawn(async move {
            store.ended(&handle).await;
            cut.cancel();
        });
        Some(Lease {
            watch,
            _place: place,
        })
    }
}

/// One client connection.
#[derive(Clone, Default)]
pub(crate) struct Conn {
    cut: CancellationToken,
    /// The lease of the protocol the connection was upgraded to.
    upgraded: Arc<Mutex<Option<Lease>>>,
}

impl Conn {
    /// Resolves once the share the connection serves has ended.
    pub(crate) async fn cut(&self) {
        self.cut.cancelled().await;
    }

    /// Keeps `lease` until the connection closes.
    pub(crate) fn keep(&self, lease: Lease) {
        *self.upgraded.lock().expect("lease") = Some(lease);
    }
}

// Only the gateway's own socket needs its streams cut.
#[cfg(unix)]
mod cuttable {
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio_util::sync::WaitForCancellationFutureOwned;

    use super::Conn;

    impl Conn {
        /// `io` as this connection's stream, which fails once it is cut.
        pub(crate) fn wrap<S>(&self, io: S) -> Cuttable<S> {
            Cuttable {
                io,
                reading: Box::pin(self.cut.clone().cancelled_owned()),
                writing: Box::pin(self.cut.clone().cancelled_owned()),
                _conn: self.clone(),
            }
        }
    }

    /// A stream that fails once its connection is cut, whoever holds it by then
    /// (an upgrade hands it on). Reads and writes wait for that separately: they
    /// may belong to different tasks.
    pub(crate) struct Cuttable<S> {
        io: S,
        reading: Pin<Box<WaitForCancellationFutureOwned>>,
        writing: Pin<Box<WaitForCancellationFutureOwned>>,
        _conn: Conn,
    }

    fn ended() -> io::Error {
        io::Error::new(io::ErrorKind::ConnectionAborted, "this link has ended")
    }

    impl<S: AsyncRead + Unpin> AsyncRead for Cuttable<S> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if self.reading.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Err(ended()));
            }
            Pin::new(&mut self.io).poll_read(cx, buf)
        }
    }

    impl<S: AsyncWrite + Unpin> AsyncWrite for Cuttable<S> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            if self.writing.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Err(ended()));
            }
            Pin::new(&mut self.io).poll_write(cx, buf)
        }

        fn poll_write_vectored(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            bufs: &[io::IoSlice<'_>],
        ) -> Poll<io::Result<usize>> {
            if self.writing.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Err(ended()));
            }
            Pin::new(&mut self.io).poll_write_vectored(cx, bufs)
        }

        fn is_write_vectored(&self) -> bool {
            self.io.is_write_vectored()
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.io).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.io).poll_shutdown(cx)
        }
    }
}

/// A response body that holds its lease until it has been sent.
pub(crate) struct Leased {
    pub(crate) body: GwBody,
    pub(crate) _lease: Lease,
}

impl Body for Leased {
    type Data = bytes::Bytes;
    type Error = crate::BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}
