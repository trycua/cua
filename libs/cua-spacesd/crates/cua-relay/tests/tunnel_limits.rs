// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What one computer's tunnel may hold: streams past its cap are refused
//! without ending the tunnel, and no message is larger than a yamux frame.

use std::time::Duration;

use cua_relay::server::{Relay, RelayConfig};
use futures_util::SinkExt as _;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

const TOKEN: &str = "static-registration-token";
const MACHINE_STREAMS: usize = 32;

async fn start_relay() -> (Relay, String) {
    let relay = Relay::new(RelayConfig {
        tokens: vec![TOKEN.into()],
        machine_max_streams: MACHINE_STREAMS,
        machine_window_bytes: MACHINE_STREAMS * 256 * 1024,
        max_global_streams: 4096,
        require_client_credentials: false,
        ..RelayConfig::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let serving = relay.clone();
    tokio::spawn(async move {
        let _ = serving.serve(listener, std::future::pending()).await;
    });
    (relay, base)
}

/// Accepts every connection and never answers.
async fn silent_backend() -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    addr
}

async fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..200 {
        if ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn a_full_tunnel_refuses_streams_and_keeps_the_ones_it_has() {
    let (relay, base) = start_relay().await;
    let id = format!("full{}", uuid::Uuid::new_v4().simple());
    let mut join = cua_relay::client::JoinConfig::new(
        base.replace("http://", "ws://"),
        TOKEN.into(),
        id.clone(),
        silent_backend().await,
    );
    join.heartbeat = Duration::from_millis(200);
    let stop = CancellationToken::new();
    tokio::spawn(cua_relay::client::run(join, stop.clone()));
    wait_for("the machine", || relay.machine_ids().contains(&id)).await;

    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap();
    let requests: Vec<_> = (0..2 * MACHINE_STREAMS)
        .map(|_| {
            let request = client
                .get(format!("{base}/m/{id}/held"))
                .header("x-cua-env-authorization", "Bearer t");
            tokio::spawn(async move { request.send().await.map(|r| r.status()) })
        })
        .collect();
    // Several heartbeats, which need streams of their own.
    tokio::time::sleep(Duration::from_secs(2)).await;

    let mut held = 0;
    for request in requests {
        if !request.is_finished() {
            held += 1;
            request.abort();
            continue;
        }
        assert_eq!(
            request.await.unwrap().unwrap(),
            reqwest::StatusCode::SERVICE_UNAVAILABLE
        );
    }
    assert_eq!(held, 30, "15/16 of the cap is for clients");
    assert!(
        relay.machine_ids().contains(&id),
        "the machine stays joined"
    );

    // The streams let go of make room again.
    let mut room = false;
    for _ in 0..40 {
        let again = client
            .get(format!("{base}/m/{id}/again"))
            .header("x-cua-env-authorization", "Bearer t")
            .timeout(Duration::from_millis(250))
            .send()
            .await;
        if again.is_err_and(|e| e.is_timeout()) {
            room = true;
            break;
        }
    }
    assert!(room, "a freed stream can be used again");
    stop.cancel();
}

/// A partial message is held outside the tunnel's receive window, so it may
/// not be larger than a yamux frame can be.
#[tokio::test]
async fn a_tunnel_message_larger_than_a_frame_ends_the_tunnel() {
    let (relay, base) = start_relay().await;
    let id = format!("big{}", uuid::Uuid::new_v4().simple());
    let mut request = format!("{}/relay/v1/connect", base.replace("http://", "ws://"))
        .into_client_request()
        .unwrap();
    let headers = request.headers_mut();
    headers.insert("authorization", format!("Bearer {TOKEN}").parse().unwrap());
    headers.insert("x-cua-machine-id", id.parse().unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    wait_for("the machine", || relay.machine_ids().contains(&id)).await;

    // Ping answers nobody asked for: valid frames, which yamux ignores.
    let pong = [0u8, 2, 0, 2, 0, 0, 0, 0, 0, 0, 0, 1];
    socket
        .send(Message::Binary(pong.repeat(1000)))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(relay.machine_ids().contains(&id), "small messages are fine");

    let _ = socket.send(Message::Binary(pong.repeat(200_000))).await;
    wait_for("the tunnel to end", || !relay.machine_ids().contains(&id)).await;
}
