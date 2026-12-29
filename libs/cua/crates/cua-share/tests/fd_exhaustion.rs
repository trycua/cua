//! The local proxies keep serving after the process runs out of file
//! descriptors for a while. One test in its own binary: the limit and the
//! shortage are process-wide.
#![cfg(unix)]

use cua_sandbox_core::proxy::{Callers, HttpProxy, RouteDecision, RouteFuture};
use cua_share::{AuditSink, Gateway, GatewayConfig, ShareStore, UpstreamResolver};
use std::{fs::File, future::Future, net::SocketAddr, pin::Pin, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpSocket, TcpStream, UnixStream},
};

struct Quiet;
impl AuditSink for Quiet {
    fn record(&self, _: &str, _: &str, _: &str, _: &str) {}
}
impl UpstreamResolver for Quiet {
    fn resolve_space<'a>(
        &'a self,
        _: &'a str,
        _: u16,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>> {
        Box::pin(async { Err("no such Space".into()) })
    }
}

/// Whether `s` gets the 404 both servers give for `/`.
async fn answers<S: AsyncRead + AsyncWrite + Unpin>(mut s: S) -> bool {
    let exchange = async {
        s.write_all(b"GET / HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")
            .await?;
        let mut out = String::new();
        s.read_to_string(&mut out).await?;
        std::io::Result::Ok(out.starts_with("HTTP/1.1 404"))
    };
    matches!(
        tokio::time::timeout(Duration::from_secs(5), exchange).await,
        Ok(Ok(true))
    )
}

/// Lowers the soft limit on open files so that using them all up is quick.
fn limit_open_files(n: libc::rlim_t) {
    let mut l = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `l` is a valid rlimit for both calls.
    unsafe {
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut l), 0);
        l.rlim_cur = n.min(l.rlim_max);
        assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &l), 0);
    }
}

#[tokio::test]
async fn running_out_of_file_descriptors_does_not_stop_the_proxies() {
    limit_open_files(256);
    let router =
        |_: &str| -> RouteFuture { Box::pin(async { RouteDecision::Refuse(404, "x".into()) }) };
    let proxy = HttpProxy::start(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        Callers::Local,
        Arc::new(router),
    )
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("gw.sock");
    let gateway = Arc::new(Gateway::new(
        Arc::new(ShareStore::open(dir.path().join("shares.json")).unwrap()),
        Arc::new(Quiet),
        Arc::new(Quiet),
        GatewayConfig::default(),
    ));
    let _serving = gateway.serve_unix(&sock).await.unwrap();

    // Both clients get a descriptor and the servers none, so accepting fails.
    let tcp = TcpSocket::new_v4().unwrap();
    let mut hog = Vec::new();
    while let Ok(f) = File::open("/dev/null") {
        hog.push(f);
    }
    assert!(hog.len() > 16, "only {} files opened", hog.len());
    hog.pop();
    let unix = UnixStream::connect(&sock).await.unwrap();
    let tcp = tcp.connect(proxy.local_addr()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(File::open("/dev/null").is_err(), "descriptors are left");
    drop(hog);
    // The queued clients are not checked: macOS closes a connection it could
    // not hand over, Linux keeps it queued.
    drop((tcp, unix));

    assert!(proxy.is_running());
    let tcp = TcpStream::connect(proxy.local_addr()).await.unwrap();
    assert!(answers(tcp).await, "the proxy stopped accepting");
    let unix = UnixStream::connect(&sock).await.unwrap();
    assert!(answers(unix).await, "the share gateway stopped accepting");
}
