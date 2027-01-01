//! gRPC-Web through a buffering proxy: nginx delivers a
//! unary response's data frame and trailers frame in ONE chunk, which
//! tonic-web 0.14's client decoder alone mis-reads as "missing grpc-status
//! trailer". This fake proxy answers exactly that way.
//!
//! And through a server that breaks the framing: a frame that claims more
//! than a message may hold, one that is cut off, trailers without end.

use std::time::Duration;

use cua_spacesd_client::{ConnectOptions, Error, Result, SpacesdClient, TransportPreference, pb};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Serves `n` requests on one listener, each answered with a single HTTP/1.1
/// chunk holding an empty-message data frame plus the trailers frame.
async fn coalescing_server(n: usize) -> (String, tokio::task::JoinHandle<Vec<String>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let mut paths = Vec::new();
        let (mut sock, _) = listener.accept().await.unwrap();
        for _ in 0..n {
            // Read one request (headers + chunked body ending in 0\r\n\r\n), bounded.
            let mut req = Vec::new();
            let mut b = [0u8; 4096];
            while !req.windows(5).any(|w| w == b"0\r\n\r\n") {
                let k = tokio::time::timeout(Duration::from_secs(10), sock.read(&mut b))
                    .await
                    .unwrap()
                    .unwrap();
                assert!(k > 0 && req.len() < 1 << 20, "request too large or closed");
                req.extend_from_slice(&b[..k]);
            }
            let line = String::from_utf8_lossy(&req)
                .lines()
                .next()
                .unwrap()
                .to_string();
            paths.push(line);
            let mut payload = vec![0u8, 0, 0, 0, 0]; // data frame, empty message
            let trailer = b"grpc-status:0\r\n";
            payload.push(0x80);
            payload.extend_from_slice(&(trailer.len() as u32).to_be_bytes());
            payload.extend_from_slice(trailer);
            let mut resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/grpc-web+proto\r\ntransfer-encoding: chunked\r\n\r\n{:X}\r\n",
                payload.len()
            )
            .into_bytes();
            resp.extend_from_slice(&payload);
            resp.extend_from_slice(b"\r\n0\r\n\r\n");
            sock.write_all(&resp).await.unwrap();
        }
        paths
    });
    (format!("http://{addr}/api/svc/ns/sbx-env"), task)
}

#[tokio::test]
async fn unary_call_survives_data_and_trailers_in_one_chunk() {
    let (url, server) = coalescing_server(2).await;
    let options = ConnectOptions::parse(&url)
        .unwrap()
        .transport(TransportPreference::GrpcWeb)
        .probe(false)
        .token("t");
    let client = SpacesdClient::connect(options).await.unwrap();
    for _ in 0..2 {
        client
            .system()
            .health(cua_spacesd_client::pb::HealthRequest {})
            .await
            .expect("health through a coalescing proxy");
    }
    let paths = server.await.unwrap();
    assert!(
        paths
            .iter()
            .all(|p| p.starts_with("POST /api/svc/ns/sbx-env/cua.env.v1.SystemService/Health ")),
        "{paths:?}"
    );
}

/// Answers one call with `body` as one chunk of a gRPC-Web response that then
/// ends (`ended`) or stays open, and returns how the call went. The client has
/// a thread and a runtime of its own: a body that is polled without ever
/// yielding also stops the timers of the runtime it is on.
fn call_answered_with(body: Vec<u8>, ended: bool) -> Result<pb::HealthResponse> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _ = tx.send(runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req = Vec::new();
                while !req.windows(5).any(|w| w == b"0\r\n\r\n") {
                    assert!(sock.read_buf(&mut req).await.unwrap() > 0);
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/grpc-web+proto\r\ntransfer-encoding: chunked\r\n\r\n{:X}\r\n",
                    body.len()
                );
                sock.write_all(head.as_bytes()).await.unwrap();
                sock.write_all(&body).await.unwrap();
                sock.write_all(b"\r\n").await.unwrap();
                if ended {
                    sock.write_all(b"0\r\n\r\n").await.unwrap();
                }
                std::future::pending::<()>().await;
            });
            let options = ConnectOptions::parse(&url)
                .unwrap()
                .transport(TransportPreference::GrpcWeb)
                .probe(false);
            let client = SpacesdClient::connect(options).await.unwrap();
            let answer = client.system().health(pb::HealthRequest {}).await;
            Ok(answer?.into_inner())
        }));
    });
    rx.recv_timeout(Duration::from_secs(10))
        .expect("the call never ended")
}

fn frame(flag: u8, claimed: u32, payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![flag];
    frame.extend(claimed.to_be_bytes());
    frame.extend(payload);
    frame
}

#[test]
fn a_frame_larger_than_any_message_is_refused_from_its_header() {
    // Neither ends: what they claim must not be waited for, or kept.
    for flag in [0, 0x80] {
        let e = call_answered_with(frame(flag, u32::MAX, b"a few bytes"), false).unwrap_err();
        assert_eq!(e.code(), Some(tonic::Code::OutOfRange), "{e:?}");
        assert!(!e.is_retryable(), "{e:?}");
        assert!(e.to_string().contains("4294967295 bytes"), "{e}");
    }
}

#[test]
fn a_response_that_ends_inside_a_frame_is_a_broken_connection() {
    for body in [
        frame(0, 100, b"a few bytes"),
        frame(0x80, 100, b"grpc-status:0\r\n"),
        vec![0, 0, 0],
    ] {
        let e = call_answered_with(body, true).unwrap_err();
        assert!(e.is_retryable(), "{e:?}");
        assert!(e.to_string().contains("ended inside a frame"), "{e}");
    }
}

#[test]
fn more_trailers_than_a_header_map_holds_are_an_error() {
    let lines: String = (0..40_000).map(|i| format!("x{i}:\r\n")).collect();
    let body = frame(0x80, lines.len() as u32, lines.as_bytes());
    let e = call_answered_with(body, true).unwrap_err();
    assert!(matches!(e, Error::Rpc(_)), "{e:?}");
    // What fits still arrives.
    let mut body = frame(0, 0, b"");
    let lines = format!("grpc-status:0\r\nx-long:{}\r\n", "v".repeat(60_000));
    body.extend(frame(0x80, lines.len() as u32, lines.as_bytes()));
    call_answered_with(body, true).unwrap();
}
