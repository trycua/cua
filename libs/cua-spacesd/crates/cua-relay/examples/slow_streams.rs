// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Worst-case buffering per client stream, to check
//! `process_memory::STREAM_WORST_CASE_BYTES` against a running relay:
//! machines whose local service sends without end (or never reads), and
//! `count` clients that open a stream through the relay and stop reading.
//! Prints the relay's live heap and open streams before, while it holds, and
//! after the clients are gone.
//!
//! ```text
//! cargo run --release --example slow_streams -- http://127.0.0.1:18080 reg 200 h2 10
//! ```
//!
//! Arguments: relay URL, static registration token, streams, kind, seconds to
//! hold. Kinds: `h1` and `h2` (a response nobody reads), `ws` (an upgraded
//! connection nobody reads), `post` and `h2post` (an upload the machine does
//! not read).

use std::convert::Infallible;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt as _, Empty, StreamBody};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

const PER_MACHINE: usize = 100;
const CHUNK: usize = 16 * 1024;

/// The machines' local service.
async fn backend(mut s: TcpStream) {
    let mut head = [0u8; 4096];
    let n = s.peek(&mut head).await.unwrap_or(0);
    if head[..n].starts_with(b"PRI") {
        let service = hyper::service::service_fn(|request: http::Request<_>| async move {
            if request.method() == "POST" {
                // Holds the upload unread.
                let _upload: http::Request<hyper::body::Incoming> = request;
                std::future::pending::<()>().await;
            }
            let body = futures_util::stream::repeat_with(|| {
                Ok::<_, Infallible>(http_body::Frame::data(Bytes::from(vec![b'x'; CHUNK])))
            });
            Ok::<_, Infallible>(http::Response::new(StreamBody::new(body)))
        });
        let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
            .serve_connection(TokioIo::new(s), service)
            .await;
        return;
    }
    let n = s.read(&mut head).await.unwrap_or(0);
    let request = String::from_utf8_lossy(&head[..n]).to_ascii_lowercase();
    if request.starts_with("post") {
        // Holds the upload unread.
        return std::future::pending().await;
    }
    let (status, chunked) = if request.contains("upgrade: websocket") {
        (
            "101 Switching Protocols\r\nconnection: upgrade\r\nupgrade: websocket",
            false,
        )
    } else {
        ("200 OK\r\ntransfer-encoding: chunked", true)
    };
    let _ = s
        .write_all(format!("HTTP/1.1 {status}\r\n\r\n").as_bytes())
        .await;
    let mut piece = Vec::new();
    if chunked {
        piece.extend_from_slice(format!("{CHUNK:x}\r\n").as_bytes());
    }
    piece.extend_from_slice(&[b'x'; CHUNK]);
    if chunked {
        piece.extend_from_slice(b"\r\n");
    }
    while s.write_all(&piece).await.is_ok() {}
}

/// Opens one stream of `kind` and holds it without reading.
async fn hold(host: String, id: String, kind: String, stop: CancellationToken) {
    let Ok(mut s) = TcpStream::connect(&host).await else {
        return;
    };
    if kind.starts_with("h2") {
        let Ok((mut send, conn)) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
            .initial_stream_window_size(64 * 1024)
            .initial_connection_window_size(64 * 1024)
            .handshake(TokioIo::new(s))
            .await
        else {
            return;
        };
        let conn = tokio::spawn(conn);
        let upload = kind == "h2post";
        let body = if upload {
            let chunks = futures_util::stream::repeat_with(|| {
                Ok::<_, Infallible>(http_body::Frame::data(Bytes::from(vec![b'x'; CHUNK])))
            });
            StreamBody::new(chunks).boxed_unsync()
        } else {
            Empty::new().boxed_unsync()
        };
        let request = http::Request::builder()
            .method(if upload { "POST" } else { "GET" })
            .uri(format!("http://{host}/m/{id}/"))
            .body(body)
            .expect("request");
        let answer = send.send_request(request);
        tokio::pin!(answer);
        let answer = tokio::select! {
            a = &mut answer => Some(a),
            () = stop.cancelled() => None,
        };
        stop.cancelled().await;
        drop(answer);
        conn.abort();
        return;
    }
    let (method, more) = match kind.as_str() {
        "ws" => ("GET", "connection: upgrade\r\nupgrade: websocket\r\n"),
        "post" => ("POST", "transfer-encoding: chunked\r\n"),
        _ => ("GET", ""),
    };
    let _ = s
        .write_all(format!("{method} /m/{id}/ HTTP/1.1\r\nhost: {host}\r\n{more}\r\n").as_bytes())
        .await;
    let upload = async {
        if kind == "post" {
            let mut piece = format!("{CHUNK:x}\r\n").into_bytes();
            piece.extend_from_slice(&[b'x'; CHUNK]);
            piece.extend_from_slice(b"\r\n");
            while s.write_all(&piece).await.is_ok() {}
        }
        std::future::pending::<()>().await
    };
    tokio::select! {
        () = upload => {}
        () = stop.cancelled() => {}
    }
}

/// (live heap bytes, resident heap bytes, open streams) of the relay.
async fn relay_memory(url: &str) -> (u64, u64, u64) {
    let text = match reqwest::get(format!("{url}/metrics")).await {
        Ok(r) => r.text().await.unwrap_or_default(),
        Err(_) => String::new(),
    };
    let value = |name: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(' ')?.trim().parse().ok())
            .unwrap_or(0)
    };
    (
        value("cua_relay_heap_allocated_bytes"),
        value("cua_relay_heap_resident_bytes"),
        value("cua_relay_client_streams"),
    )
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize, default: &str| args.get(i).cloned().unwrap_or_else(|| default.into());
    let url = arg(0, "http://127.0.0.1:18080");
    let token = arg(1, "reg");
    let count: usize = arg(2, "200").parse().expect("streams");
    let kind = arg(3, "h1");
    let seconds: u64 = arg(4, "10").parse().expect("seconds");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(backend(s));
        }
    });

    let machines = count.div_ceil(PER_MACHINE);
    let stop_machines = CancellationToken::new();
    let id = |i: usize| format!("slow{i:04}{}", "0".repeat(24));
    for i in 0..machines {
        let join = cua_relay::client::JoinConfig::new(
            url.replace("http://", "ws://"),
            token.clone(),
            id(i),
            local,
        );
        tokio::spawn(cua_relay::client::run(join, stop_machines.clone()));
    }
    tokio::time::sleep(Duration::from_secs(3)).await;

    let host = url.trim_start_matches("http://").to_owned();
    let (before, _, _) = relay_memory(&url).await;
    let stop = CancellationToken::new();
    let held: Vec<_> = (0..count)
        .map(|i| {
            tokio::spawn(hold(
                host.clone(),
                id(i % machines),
                kind.clone(),
                stop.clone(),
            ))
        })
        .collect();
    tokio::time::sleep(Duration::from_secs(seconds)).await;
    let (during, resident, streams) = relay_memory(&url).await;
    stop.cancel();
    for h in held {
        let _ = h.await;
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    let (after, resident_after, left) = relay_memory(&url).await;
    stop_machines.cancel();
    println!(
        "SLOW kind={kind} asked={count} open={streams} heap_before={before} heap_held={during} \
         per_stream={} resident_held={resident} heap_after={after} resident_after={resident_after} \
         open_after={left}",
        during.saturating_sub(before) / streams.max(1)
    );
}
