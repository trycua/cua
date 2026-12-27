// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The relay keeps serving while its disk stalls (CUA-4413).
//!
//! On 23 Nov 2026 a ~80 s I/O pause on the relay's node stopped the whole
//! relay: state writes fsynced under locks that request handlers take, every
//! tokio worker ended up blocked, and outbound calls (Spaces API, OIDC
//! discovery, PostHog) timed out together. These tests hold a state writer
//! as a hung fsync would and check that requests, lookups and outbound
//! calls carry on, and that the held changes land once the disk answers. A
//! held write also keeps a removal or an erasure half done, to see what else
//! can happen meanwhile.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::oidc::testing::FakeIssuer;
use crate::oidc::{OidcConfig, OidcValidator};
use crate::server::{Relay, RelayConfig};

const ISSUER: &str = "https://auth.test/realms/cua";

/// What must answer while the disk is stalled.
const SNAPPY: Duration = Duration::from_secs(5);
/// When a test's stall is lifted even if the relay under test is stuck on it.
const WATCHDOG: Duration = Duration::from_secs(15);

async fn serve(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    base
}

// Two workers and more stalled requests than workers: if a stalled write
// held a worker (or a lock a worker waits on), nothing below could answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_and_outbound_calls_proceed_while_the_state_disk_is_stalled() {
    let dir = tempfile::tempdir().unwrap();
    let issuer = FakeIssuer::new(ISSUER);
    let relay = Relay::new(RelayConfig {
        oidc: Some(Arc::new(OidcValidator::with_jwks(
            OidcConfig::new(ISSUER),
            issuer.jwks(),
        ))),
        state_file: Some(dir.path().join("relay.json")),
        ..RelayConfig::default()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    {
        let relay = relay.clone();
        tokio::spawn(async move {
            let _ = relay.serve(listener, std::future::pending()).await;
        });
    }
    // An upstream standing in for the Spaces API, the issuer or PostHog.
    let upstream =
        serve(axum::Router::new().route("/ping", axum::routing::get(|| async { "pong" }))).await;
    let http = reqwest::Client::new();
    let ada = issuer.token("ada-sub", Some("ada@example.com"), "cua-relay", 300);

    // One machine registered before the stall.
    let first = http
        .post(format!("{base}/v1/machines"))
        .bearer_auth(&ada)
        .json(&json!({"id": "machine-0000", "name": "before"}))
        .send()
        .await
        .unwrap();
    assert!(first.status().is_success(), "{}", first.status());

    // The disk stops answering: the directory's writer holds its next write.
    // A watchdog lifts the stall after a while, so a relay that blocks on it
    // fails the timing checks below instead of hanging the test.
    let stall = relay.directory.file.stall();
    {
        let relay = relay.clone();
        std::thread::spawn(move || {
            std::thread::sleep(WATCHDOG);
            relay.directory.file.unstall();
        });
    }
    let mut held = Vec::new();
    for i in 1..=6 {
        let (http, base, ada) = (http.clone(), base.clone(), ada.clone());
        held.push(tokio::spawn(async move {
            http.post(format!("{base}/v1/machines"))
                .bearer_auth(&ada)
                .json(&json!({"id": format!("machine-000{i}"), "name": format!("m{i}")}))
                .send()
                .await
                .unwrap()
                .status()
        }));
    }
    // Let the registrations reach the stalled writer.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        held.iter().all(|h| !h.is_finished()),
        "a registration answers only once its change is on disk"
    );

    // Requests that read the same store answer at once ...
    let during = std::time::Instant::now();
    let listed = tokio::time::timeout(
        SNAPPY,
        http.get(format!("{base}/v1/machines"))
            .bearer_auth(&ada)
            .send(),
    )
    .await
    .expect("the machine list answers during the stall")
    .unwrap();
    assert!(listed.status().is_success());
    let listed: Value = listed.json().await.unwrap();
    assert!(listed.to_string().contains("machine-0000"), "{listed}");
    let health = tokio::time::timeout(SNAPPY, http.get(format!("{base}/healthz")).send())
        .await
        .expect("health answers during the stall")
        .unwrap();
    assert!(health.status().is_success());
    // ... the store's lock is free (the write holds none) ...
    assert!(relay.directory.get("machine-0000").is_some());
    // ... and outbound calls go out and come back.
    for _ in 0..3 {
        let pong = tokio::time::timeout(SNAPPY, http.get(format!("{upstream}/ping")).send())
            .await
            .expect("an outbound call completes during the stall")
            .unwrap();
        assert_eq!(pong.text().await.unwrap(), "pong");
    }
    // Timers still fire on time.
    let started = std::time::Instant::now();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(
        during.elapsed() < SNAPPY,
        "the relay answered only after the disk did ({:?})",
        during.elapsed()
    );
    // The writer is reported behind.
    assert!(
        relay
            .storage
            .writer_behind(crate::storage::store::DIRECTORY)
            > Duration::ZERO
    );
    assert!(relay.storage.metrics().lines().any(|l| l
        .starts_with("cua_relay_state_writer_behind_seconds{store=\"directory\"}")
        && !l.ends_with(" 0.000")));

    // The disk answers again: every held registration completes, in one or
    // two coalesced writes, and all of them are on disk.
    drop(stall);
    for h in held {
        let status = tokio::time::timeout(SNAPPY, h).await.unwrap().unwrap();
        assert!(status.is_success(), "{status}");
    }
    let raw = std::fs::read_to_string(dir.path().join("relay.json")).unwrap();
    for i in 0..=6 {
        assert!(raw.contains(&format!("machine-000{i}")), "{raw}");
    }
    assert_eq!(
        relay
            .storage
            .writer_behind(crate::storage::store::DIRECTORY),
        Duration::ZERO
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn device_sessions_open_and_are_checked_while_their_journal_is_stalled() {
    use crate::devices::tests::TestKey;
    use crate::devices::{register_message, session_message, Registration};
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        crate::devices::DeviceStore::open(dir.path().join("devices.json"), Default::default())
            .unwrap(),
    );
    let key = TestKey::new();
    let ts = crate::assertion::now_secs();
    store
        .register(&Registration {
            account: "acct",
            user: "acct",
            public_key: &key.public(),
            name: "laptop",
            platform: "macos",
            ts,
            sig: &key.sign(&register_message(&key.id(), ts)),
            bootstrap: true,
            auth_time: Some(ts),
            ..Registration::default()
        })
        .await
        .unwrap();
    // The session journal and the audit log stop answering.
    let journal = store.stall_sessions();
    let audit = store.stall_audit();
    let mut tokens = Vec::new();
    for _ in 0..4 {
        let ts = crate::assertion::now_secs();
        let opened = tokio::time::timeout(
            SNAPPY,
            store.open_session(
                "acct",
                &key.id(),
                ts,
                &key.sign(&session_message(&key.id(), ts)),
            ),
        )
        .await
        .expect("a session opens while its journal write waits")
        .unwrap();
        tokens.push(opened.0);
    }
    for t in &tokens {
        assert_eq!(store.session_device("acct", t), Some(key.id()));
    }
    drop((journal, audit));
    store.flush();
    let lines = std::fs::read_to_string(dir.path().join("devices.json.sessions.jsonl"))
        .unwrap()
        .lines()
        .count();
    assert_eq!(lines, tokens.len());
}

async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(WATCHDOG, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never: {what}"));
}

/// A computer connected as `id` with `token`, by tunnel and by mesh.
async fn computer(
    relay: &Relay,
    base: &str,
    id: &str,
    token: &str,
    stop: &tokio_util::sync::CancellationToken,
) -> cua_mesh::Mesh {
    let nowhere = "127.0.0.1:9".parse().unwrap();
    let join = crate::client::JoinConfig::new(
        base.replace("http://", "ws://"),
        token.to_owned(),
        id.to_owned(),
        nowhere,
    );
    tokio::spawn(crate::client::run(join, stop.clone()));
    eventually("the tunnel is in", || relay.machine(id).is_some()).await;
    let auth = vec![
        ("authorization".to_owned(), format!("Bearer {token}")),
        (cua_mesh::proto::MACHINE_ID_HEADER.to_owned(), id.to_owned()),
    ];
    let config = cua_mesh::MeshConfig::new(
        base.to_owned(),
        cua_mesh::NodeKind::Machine,
        None,
        cua_mesh::static_auth(auth),
    );
    let node = cua_mesh::Mesh::start(config).await.unwrap();
    node.wait_ready(WATCHDOG).await.unwrap();
    eventually("the mesh node is in", || relay.mesh.connected() == 1).await;
    node
}

/// Removing a computer frees its id at once and ends its sessions only when
/// the removal is on disk. Whoever connects as the id in between, or before a
/// removal gets to it, keeps its sessions.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removal_leaves_whoever_took_the_id_meanwhile_alone() {
    const ID: &str = "machine-0001";
    let dir = tempfile::tempdir().unwrap();
    let issuer = FakeIssuer::new(ISSUER);
    let start = |name: &str| {
        Relay::new(RelayConfig {
            tokens: vec!["static-token".into()],
            oidc: Some(Arc::new(OidcValidator::with_jwks(
                OidcConfig::new(ISSUER),
                issuer.jwks(),
            ))),
            device_enrollment: false,
            state_file: Some(dir.path().join(name)),
            ..RelayConfig::default()
        })
    };
    let serve_relay = |relay: &Relay| {
        let relay = relay.clone();
        async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move {
                let _ = relay.serve(listener, std::future::pending()).await;
            });
            base
        }
    };
    let http = reqwest::Client::new();
    let token = |sub: &str| issuer.token(sub, None, "cua-relay", 300);
    let register = |base: String, sub: &'static str| {
        let call = http
            .post(format!("{base}/v1/machines"))
            .bearer_auth(token(sub))
            .json(&json!({"id": ID, "name": ID}));
        async move {
            let answer = call.send().await.unwrap();
            assert!(answer.status().is_success(), "{}", answer.status());
            let answer: Value = answer.json().await.unwrap();
            answer["machine_token"].as_str().unwrap().to_owned()
        }
    };
    let remove = |base: &str, sub: &str| {
        http.delete(format!("{base}/v1/machines/{ID}"))
            .bearer_auth(token(sub))
            .send()
    };
    let stop = tokio_util::sync::CancellationToken::new();

    // A static computer.
    let relay = start("one.json");
    let base = serve_relay(&relay).await;
    register(base.clone(), "ada").await;
    let stall = relay.directory.file.stall();
    let removal = tokio::spawn(remove(&base, "ada"));
    eventually("the id is free", || relay.directory.get(ID).is_none()).await;
    let _node = computer(&relay, &base, ID, "static-token", &stop).await;
    let tunnel = relay.machine(ID).unwrap();
    assert!(!removal.is_finished(), "still waiting for the disk");
    drop(stall);
    assert!(removal.await.unwrap().unwrap().status().is_success());
    let now = relay.machine(ID).expect("the static tunnel stays");
    assert!(Arc::ptr_eq(&now, &tunnel));
    assert!(relay.mesh.static_connected(ID));

    // Another account's, with the first removal's drop still to come.
    let relay = start("two.json");
    let base = serve_relay(&relay).await;
    register(base.clone(), "ada").await;
    relay.directory.remove(ID).await.unwrap();
    let bobs = register(base.clone(), "bob").await;
    let _node = computer(&relay, &base, ID, &bobs, &stop).await;
    let tunnel = relay.machine(ID).unwrap();
    assert_eq!(relay.drop_machine(ID), 0);
    let now = relay.machine(ID).expect("bob's tunnel stays");
    assert!(Arc::ptr_eq(&now, &tunnel));
    assert!(relay.mesh.account_connected(ID, "bob"));

    // Bob's own removal ends both.
    assert!(remove(&base, "bob").await.unwrap().status().is_success());
    assert!(relay.machine(ID).is_none());
    assert!(!relay.mesh.account_connected(ID, "bob"));
    stop.cancel();
}

/// The erasure waits for the devices file after it has cleared the mesh.
#[cfg(feature = "hosted")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_account_cannot_join_the_mesh_while_its_erasure_waits_for_the_disk() {
    use crate::devices::tests::TestKey;
    use crate::devices::{register_message, Registration};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
    use tokio_tungstenite::tungstenite::Error as WsError;
    const SUB: &str = "ada-sub-7f3a";
    let dir = tempfile::tempdir().unwrap();
    let issuer = FakeIssuer::new(ISSUER);
    let relay = Relay::new(RelayConfig {
        oidc: Some(Arc::new(OidcValidator::with_jwks(
            OidcConfig::new(ISSUER),
            issuer.jwks(),
        ))),
        // Nothing but the erasure says no.
        device_enrollment: false,
        state_file: Some(dir.path().join("relay.json")),
        org_access: crate::org_access::OrgAccessConfig {
            internal_token: Some("internal-secret".into()),
            ..Default::default()
        },
        ..RelayConfig::default()
    });
    let base = serve(relay.router()).await;
    crate::mesh::spawn(&relay);
    let key = TestKey::new();
    let ts = crate::assertion::now_secs();
    relay
        .devices
        .register(&Registration {
            account: SUB,
            user: SUB,
            public_key: &key.public(),
            name: "laptop",
            platform: "macos",
            ts,
            sig: &key.sign(&register_message(&key.id(), ts)),
            bootstrap: true,
            auth_time: Some(ts),
            ..Registration::default()
        })
        .await
        .unwrap();
    let ada = issuer.token(SUB, Some("ada@example.test"), "cua-relay", 300);
    let connect = || {
        let url = format!(
            "{}{}",
            base.replace("http://", "ws://"),
            cua_mesh::proto::CONNECT_PATH
        );
        let mut request = url.into_client_request().unwrap();
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {ada}").parse().unwrap());
        async move {
            match tokio_tungstenite::connect_async(request).await {
                Ok(_) => 101,
                Err(WsError::Http(answer)) => answer.status().as_u16(),
                Err(e) => panic!("connect: {e}"),
            }
        }
    };
    assert_eq!(connect().await, 101);

    let stall = relay.devices.stall_devices();
    let erasure = tokio::spawn(
        reqwest::Client::new()
            .delete(format!("{base}/internal/v1/accounts/{SUB}"))
            .bearer_auth("internal-secret")
            .send(),
    );
    eventually("the erasure reached the devices", || {
        relay.devices.get(&key.id()).is_none()
    })
    .await;
    assert_eq!(connect().await, 401, "while it runs");
    assert!(!erasure.is_finished(), "still waiting for the disk");
    drop(stall);
    assert!(erasure.await.unwrap().unwrap().status().is_success());
    assert_eq!(connect().await, 401, "with the token from before it");
    assert!(relay.mesh.persist().await);
    let registry = std::fs::read_to_string(dir.path().join("relay.mesh.json")).unwrap();
    assert!(!registry.contains("ada"), "{registry}");
}
