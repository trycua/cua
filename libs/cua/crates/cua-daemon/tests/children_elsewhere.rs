// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Only a Space this computer runs can have child Spaces. A create that asks
//! for them elsewhere is refused before anything is made: made first, the
//! Space would keep running (and costing) behind an error that never named it.
#![cfg(feature = "server")]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cua_daemon::client::{DaemonAddress, DaemonClient};
use cua_daemon::server::{ServerConfig, start};
use cua_daemon::{Runtime, RuntimeConfig};
use cua_proto::daemon::v1 as pb;

#[tokio::test]
async fn children_on_another_machine_are_refused_before_it_is_reached() {
    // The other machine: it counts who connects, and hangs up.
    let machine = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = machine.local_addr().unwrap();
    let reached = Arc::new(AtomicUsize::new(0));
    let count = reached.clone();
    let machine = tokio::spawn(async move {
        while machine.accept().await.is_ok() {
            count.fetch_add(1, Ordering::SeqCst);
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let runtime = Runtime::new(RuntimeConfig {
        state_dir: Some(dir.path().join("sandboxes")),
        spaces_home: Some(dir.path().to_path_buf()),
        ..Default::default()
    })
    .unwrap();
    let handle = start(
        runtime,
        ServerConfig {
            socket_path: None,
            loopback: Some(([127, 0, 0, 1], 0).into()),
            token: "t0k3n".into(),
            discovery_path: None,
            bridge_ticket_ttl: Duration::from_secs(60),
        },
    )
    .await
    .unwrap();
    let client = DaemonClient::new(DaemonAddress::Url {
        url: handle.loopback_url.clone().unwrap(),
        token: "t0k3n".into(),
    })
    .unwrap();
    let create = pb::CreateSpaceRequest {
        name: "elsewhere".into(),
        location: format!("direct:{address}"),
        children: Some(true),
        ..Default::default()
    };

    let plain = client
        .spaces()
        .create_space(create.clone())
        .await
        .unwrap_err();
    let streamed = client
        .spaces()
        .create_space_stream(pb::CreateSpaceStreamRequest {
            create: Some(create),
        })
        .await
        .expect_err("refused before the stream starts");
    for e in [plain, streamed] {
        assert_eq!(e.code(), tonic::Code::FailedPrecondition, "{e}");
        assert!(e.message().contains("child Spaces"), "{e}");
    }
    assert_eq!(reached.load(Ordering::SeqCst), 0);
    machine.abort();
    handle.shutdown();
}
