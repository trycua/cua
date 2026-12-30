// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Who a tailnet host takes a browser for, on the API and on `/share/*`, and
//! what `/share/*` leaves behind: its lines in the access log, and WebSockets
//! after the token was revoked.

#![cfg(unix)]

mod common;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use cua_spacesd_server::access_log::{self, AccessEntry};
use cua_spacesd_server::tailnet::{TailnetAuth, WhoIs, PEER_HEADER};
use cua_spacesd_server::{ServerBuilder, ServerConfig, ServerContext};
use http::{Request, StatusCode};
use tower::ServiceExt as _;

const TOKEN: &str = "s3cret";
const HOST: &str = "mini:3211";
const SHARE: &str = "/share/0123456789abcdef";
const PUBLIC: &str = "/share/pub/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// Alice's laptop on the tailnet.
fn alice() -> SocketAddr {
    (IpAddr::V4(Ipv4Addr::new(100, 101, 1, 1)), 41641).into()
}

/// Stands in for the daemon's share gateway: one private and one public
/// share, an echo WebSocket, and 404 for every other link.
fn gateway(socket: &Path) {
    use axum::extract::ws::WebSocketUpgrade;
    use axum::routing::{any, get};
    let app = axum::Router::new()
        .route(
            &format!("{SHARE}/ws"),
            get(|ws: WebSocketUpgrade| async move {
                ws.on_upgrade(|mut socket| async move {
                    while let Some(Ok(message)) = socket.recv().await {
                        if socket.send(message).await.is_err() {
                            break;
                        }
                    }
                })
            }),
        )
        .route(&format!("{SHARE}/{{*rest}}"), any(|| async { "app" }))
        .route(&format!("{PUBLIC}/{{*rest}}"), any(|| async { "app" }));
    let listener = tokio::net::UnixListener::bind(socket).unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
}

/// A host on Alice's tailnet that serves shares.
fn host() -> (ServerContext, ServerBuilder, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("gw.sock");
    gateway(&socket);
    let policy = dir.path().join("host.json");
    let json = serde_json::json!({
        "owner_email": "alice@example.com",
        "share_desktop": true,
        "shares": true,
        "shares_gateway": socket,
    });
    std::fs::write(&policy, json.to_string()).unwrap();
    let config = ServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        data_dir: dir.path().join("data"),
        shutdown_grace: Duration::from_secs(1),
        access_log: true,
        ..ServerConfig::default()
    };
    let ctx = ServerContext::new(config, Some(TOKEN.to_owned()));
    ctx.auth()
        .set_external(Arc::new(TailnetAuth::with_lookup(policy, |peer| {
            (peer.ip() == alice().ip()).then(|| WhoIs {
                login: "alice@example.com".into(),
                name: "Alice".into(),
                tags: vec![],
            })
        })));
    let builder = ServerBuilder::new(ctx.clone()).tools(Arc::new(common::FakeTools));
    (ctx, builder, dir)
}

/// The status of `method path` as Alice's laptop sends it.
async fn send(router: &axum::Router, method: &str, path: &str, extra: &[(&str, &str)]) -> u16 {
    let grpc = path.starts_with("/cua.env");
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", HOST)
        .header(PEER_HEADER, alice().to_string())
        .header("accept", "application/json, text/event-stream")
        .header(
            "content-type",
            if grpc {
                "application/grpc-web+proto"
            } else {
                "application/json"
            },
        );
    for (name, value) in extra {
        request = request.header(*name, *value);
    }
    let body = if grpc {
        Body::from(vec![0u8, 0, 0, 0, 0])
    } else {
        Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
    };
    let response = router
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    // gRPC answers 200 and refuses in `grpc-status` (16: unauthenticated).
    match response.headers().get("grpc-status") {
        Some(status) if status == "16" => 401,
        _ => response.status().as_u16(),
    }
}

#[tokio::test]
async fn a_web_page_cannot_drive_a_tailnet_host_as_its_visitor() {
    let (_ctx, builder, _dir) = host();
    let router = builder.build().router();
    let evil = ("origin", "https://evil.example");
    let bearer = format!("Bearer {TOKEN}");
    let mut seen = Vec::new();
    for path in ["/mcp", "/cua.env.v1.ProcessService/ListProcesses"] {
        for (who, extra) in [
            // Alice's own tools need no token.
            ("alice", &[][..]),
            // A page she has open is not Alice, nor is an app somebody
            // shared from this very host.
            ("a page", &[evil]),
            ("a shared app", &[("origin", "http://mini:3211")]),
            // A page that holds a credential still works from anywhere.
            ("a page with the token", &[evil, ("authorization", &bearer)]),
        ] {
            seen.push((path, who, send(&router, "POST", path, extra).await));
        }
    }
    let expected = |path| {
        [
            (path, "alice", 200),
            (path, "a page", 401),
            (path, "a shared app", 401),
            (path, "a page with the token", 200),
        ]
    };
    let expected = [
        expected("/mcp"),
        expected("/cua.env.v1.ProcessService/ListProcesses"),
    ];
    assert_eq!(seen, expected.concat());
}

#[tokio::test]
async fn a_shared_app_reaches_itself_and_other_sites_do_not() {
    let (_ctx, builder, _dir) = host();
    let router = builder.build().router();
    let path = format!("{SHARE}/api");
    let own = [("origin", "http://mini:3211")];
    assert_eq!(send(&router, "GET", &path, &[]).await, 200);
    assert_eq!(send(&router, "POST", &path, &own).await, 200);
    for origin in ["https://evil.example", "null"] {
        let status = send(&router, "POST", &path, &[("origin", origin)]).await;
        assert_eq!(status, 401, "{origin}");
    }
}

fn entries(ctx: &ServerContext) -> Vec<AccessEntry> {
    let path = ctx.config().access_log_path();
    access_log::verify(&path).expect("chain verifies");
    std::fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn made_up_links_do_not_fill_the_access_log() {
    let (ctx, builder, _dir) = host();
    let router = builder.build().router();
    for n in 0..50 {
        // Links nobody made, and paths of the caller's choice under real ones.
        for (path, status) in [
            (format!("/share/pub/{n:040x}/x"), 404),
            (format!("/share/{n:016x}/x"), 404),
            (format!("{PUBLIC}/{n}"), 200),
            (format!("{SHARE}/{n}"), 200),
        ] {
            assert_eq!(send(&router, "GET", &path, &[]).await, status, "{path}");
        }
    }
    let mut seen: Vec<(String, String)> = entries(&ctx)
        .into_iter()
        .map(|entry| (entry.body.via, entry.body.what))
        .collect();
    seen.sort();
    let line = |via: &str, what: &str| (via.to_owned(), what.to_owned());
    assert_eq!(
        seen,
        [
            line("public", "share (not opened)"),
            line("public", "share /share/pub/aaaaaa…"),
            line("relay", "share (not opened)"),
            line("relay", &format!("share {SHARE}")),
        ]
    );
}

#[tokio::test]
async fn a_share_websocket_ends_when_the_token_is_revoked() {
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
    use tokio_tungstenite::tungstenite::Message;
    let (ctx, builder, _dir) = host();
    let addr = cua_spacesd_server::spawn_local(builder.build())
        .await
        .unwrap();
    let mut request = format!("ws://{addr}{SHARE}/ws")
        .into_client_request()
        .unwrap();
    let bearer = format!("Bearer {TOKEN}").parse().unwrap();
    request.headers_mut().insert("authorization", bearer);
    let (mut ws, response) = tokio_tungstenite::connect_async(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    ws.send(Message::Text("hello".into())).await.unwrap();
    assert_eq!(
        ws.next().await.unwrap().unwrap(),
        Message::Text("hello".into())
    );

    assert!(ctx.apply_file_token(Some("another-token")));
    let end = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("the socket outlived the token that opened it");
    assert!(!matches!(end, Some(Ok(Message::Text(_)))), "{end:?}");
}
