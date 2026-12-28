// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `DaemonClient::connect_watched` returns the daemon's `GetInfo` identity and
//! resolves `closed()` promptly when the daemon shuts down, over both loopback
//! TCP and (on Unix) a domain socket.

use cua_daemon::{
    Error, Runtime, RuntimeConfig,
    client::{DaemonAddress, DaemonClient},
    server::{self, DaemonHandle, ServerConfig},
};
use std::time::Duration;

fn temp_runtime(dir: &std::path::Path) -> Runtime {
    Runtime::new(RuntimeConfig {
        state_dir: Some(dir.join("sandboxes")),
        spaces_home: Some(dir.join("spaces")),
        ..Default::default()
    })
    .unwrap()
}

async fn start_loopback(dir: &std::path::Path, token: &str) -> DaemonHandle {
    server::start(
        temp_runtime(dir),
        ServerConfig {
            socket_path: None,
            loopback: Some("127.0.0.1:0".parse().unwrap()),
            token: token.into(),
            discovery_path: None,
            bridge_ticket_ttl: Duration::from_secs(30),
        },
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn connect_watched_detects_loopback_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let handle = start_loopback(dir.path(), "tok").await;
    let url = handle.loopback_url.clone().unwrap();

    let mut watch = DaemonClient::connect_watched(DaemonAddress::Url {
        url,
        token: "tok".into(),
    })
    .await
    .unwrap();
    assert_eq!(watch.info.pid, std::process::id());
    assert!(!watch.is_closed());

    handle.shutdown();
    tokio::time::timeout(Duration::from_secs(5), watch.closed())
        .await
        .expect("watch did not observe loopback daemon shutdown");
    assert!(watch.is_closed());
    handle.wait().await;
}

#[tokio::test]
async fn connect_watched_rejects_wrong_token() {
    let dir = tempfile::tempdir().unwrap();
    let handle = start_loopback(dir.path(), "right").await;
    let url = handle.loopback_url.clone().unwrap();

    let err = DaemonClient::connect_watched(DaemonAddress::Url {
        url,
        token: "wrong".into(),
    })
    .await
    .unwrap_err();
    assert!(matches!(err, Error::Unauthenticated(_)), "{err:?}");

    handle.shutdown();
    handle.wait().await;
}

#[tokio::test]
async fn connect_watched_missing_daemon_returns_not_running() {
    let unused = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = unused.local_addr().unwrap();
    drop(unused);

    let err = DaemonClient::connect_watched(DaemonAddress::Url {
        url: format!("http://{addr}"),
        token: "tok".into(),
    })
    .await
    .unwrap_err();
    assert!(matches!(err, Error::DaemonNotRunning(_)), "{err:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn connect_watched_detects_socket_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("cua.sock");
    let handle = server::start(
        temp_runtime(dir.path()),
        ServerConfig {
            socket_path: Some(sock.clone()),
            loopback: None,
            token: "tok".into(),
            discovery_path: None,
            bridge_ticket_ttl: Duration::from_secs(30),
        },
    )
    .await
    .unwrap();

    let mut watch = DaemonClient::connect_watched(DaemonAddress::Socket(sock))
        .await
        .unwrap();
    assert_eq!(watch.info.pid, std::process::id());
    assert!(!watch.is_closed());

    handle.shutdown();
    tokio::time::timeout(Duration::from_secs(5), watch.closed())
        .await
        .expect("watch did not observe socket daemon shutdown");
    assert!(watch.is_closed());
    handle.wait().await;
}
