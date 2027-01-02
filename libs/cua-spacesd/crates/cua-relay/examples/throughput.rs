// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Throughput of one transfer through a running relay over links with
//! latency, to compare two builds or two buffer sizes. The client and the
//! machine each reach the relay through a proxy that delays every byte by
//! half the given round trip, both ways.
//!
//! ```text
//! cargo run --release --example throughput -- http://127.0.0.1:18080 reg h2 100 40 32 2
//! ```
//!
//! Arguments: relay URL, static registration token, kind, the client's round
//! trip in ms, the machine's, MiB to carry, parallel transfers. Kinds: `h1`
//! and `h2` download; `h1up` and `h2up` upload.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{combinators::UnsyncBoxBody, BodyExt as _, Empty, StreamBody};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

const CHUNK: usize = 16 * 1024;
type Body = UnsyncBoxBody<Bytes, Infallible>;

/// `bytes` of data as a body.
fn payload(bytes: usize) -> Body {
    let chunks = futures_util::stream::iter(
        (0..bytes / CHUNK)
            .map(|_| Ok::<_, Infallible>(http_body::Frame::data(Bytes::from(vec![b'x'; CHUNK])))),
    );
    StreamBody::new(chunks).boxed_unsync()
}

/// Carries one direction, each byte `delay` late.
async fn lane(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    delay: Duration,
) {
    // What may be on its way: 64 MiB, more than any window under test.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<(tokio::time::Instant, Vec<u8>)>(1024);
    let arrive = async move {
        while let Some((at, data)) = rx.recv().await {
            tokio::time::sleep_until(at).await;
            if to.write_all(&data).await.is_err() {
                return;
            }
        }
    };
    let depart = async move {
        let mut buf = vec![0; 64 * 1024];
        while let Ok(n) = from.read(&mut buf).await {
            let at = tokio::time::Instant::now() + delay;
            if n == 0 || tx.send((at, buf[..n].to_vec())).await.is_err() {
                return;
            }
        }
    };
    tokio::join!(arrive, depart);
}

/// A proxy to `to` that adds `round_trip`.
async fn far(to: String, round_trip: Duration) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((near, _)) = listener.accept().await {
            let Ok(there) = TcpStream::connect(&to).await else {
                continue;
            };
            let _ = (near.set_nodelay(true), there.set_nodelay(true));
            let ((nr, nw), (tr, tw)) = (near.into_split(), there.into_split());
            tokio::spawn(lane(nr, tw, round_trip / 2));
            tokio::spawn(lane(tr, nw, round_trip / 2));
        }
    });
    addr
}

/// One transfer; the seconds it took.
async fn transfer(at: SocketAddr, id: String, h2: bool, up: bool, bytes: usize) -> f64 {
    let io = TokioIo::new(TcpStream::connect(at).await.unwrap());
    let request = http::Request::builder()
        .method(if up { "POST" } else { "GET" })
        .uri(if h2 {
            format!("http://{at}/m/{id}/")
        } else {
            format!("/m/{id}/")
        })
        .header("host", at.to_string())
        .body(if up {
            payload(bytes)
        } else {
            Empty::new().boxed_unsync()
        })
        .unwrap();
    let begun = Instant::now();
    let response = if h2 {
        // The windows of a browser or a tuned gRPC client.
        let (mut send, conn) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
            .initial_stream_window_size(6 * 1024 * 1024)
            .initial_connection_window_size(15 * 1024 * 1024)
            .handshake(io)
            .await
            .unwrap();
        tokio::spawn(conn);
        send.send_request(request).await.unwrap()
    } else {
        let (mut send, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
        tokio::spawn(conn);
        send.send_request(request).await.unwrap()
    };
    assert!(response.status().is_success(), "{}", response.status());
    let got = response.into_body().collect().await.unwrap().to_bytes();
    let want = if up { 0 } else { bytes / CHUNK * CHUNK };
    assert_eq!(got.len(), want, "the transfer arrived whole");
    begun.elapsed().as_secs_f64()
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize, default: &str| args.get(i).cloned().unwrap_or_else(|| default.into());
    let host = arg(0, "http://127.0.0.1:18080").replace("http://", "");
    let token = arg(1, "reg");
    let kind = arg(2, "h2");
    let ms = |i: usize| Duration::from_millis(arg(i, "40").parse().expect("milliseconds"));
    let (client_rtt, machine_rtt) = (ms(3), ms(4));
    let mib: usize = arg(5, "32").parse().expect("MiB");
    let parallel: usize = arg(6, "1").parse().expect("transfers");
    let bytes = mib << 20;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let service = hyper::service::service_fn(
                    move |request: http::Request<hyper::body::Incoming>| async move {
                        let up = request.method() == "POST";
                        let mut body = request.into_body();
                        while let Some(Ok(_)) = body.frame().await {}
                        let answer = if up { 0 } else { bytes };
                        Ok::<_, Infallible>(http::Response::new(payload(answer)))
                    },
                );
                let _ = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(s), service)
                    .await;
            });
        }
    });

    let id = format!("through{}", uuid::Uuid::new_v4().simple());
    let machine_side = far(host.clone(), machine_rtt).await;
    let join = cua_relay::client::JoinConfig::new(
        format!("ws://{machine_side}"),
        token,
        id.clone(),
        local,
    );
    let stop = CancellationToken::new();
    tokio::spawn(cua_relay::client::run(join, stop.clone()));
    tokio::time::sleep(Duration::from_secs(2)).await;

    let client_side = far(host, client_rtt).await;
    let (h2, up) = (kind.starts_with("h2"), kind.ends_with("up"));
    let transfers: Vec<_> = (0..parallel)
        .map(|_| tokio::spawn(transfer(client_side, id.clone(), h2, up, bytes)))
        .collect();
    let mut slowest = 0f64;
    for t in transfers {
        slowest = slowest.max(t.await.unwrap());
    }
    stop.cancel();
    println!(
        "THROUGHPUT kind={kind} client_rtt={client_rtt:?} machine_rtt={machine_rtt:?} \
         parallel={parallel} each={:.2}MiB/s",
        mib as f64 / slowest
    );
}
