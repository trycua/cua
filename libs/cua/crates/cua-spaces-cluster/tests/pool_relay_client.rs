// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The relay pool client against a stand-in relay: a relay that restarted
//! forgot this device's session, and the client signs a new one and asks
//! again (found by the chaos runs: every pool call failed until the cached
//! session ran out).

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use async_trait::async_trait;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use cua_spaces_cluster::pool::relay::{PoolAuth, RelayPool};
use serde_json::json;

struct Auth {
    session: AtomicU32,
    resets: AtomicU32,
}

#[async_trait]
impl PoolAuth for Auth {
    async fn headers(&self) -> Result<Vec<(String, String)>, String> {
        Ok(vec![(
            "x-cua-device-session".into(),
            format!("s{}", self.session.load(Ordering::SeqCst)),
        )])
    }

    async fn reset(&self) {
        self.resets.fetch_add(1, Ordering::SeqCst);
        self.session.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn a_forgotten_device_session_is_signed_again() {
    // The relay restarted: it knows only session s1.
    let app = Router::new().route(
        "/v1/pool",
        get(|h: HeaderMap| async move {
            if h.get("x-cua-device-session").and_then(|v| v.to_str().ok()) == Some("s1") {
                (StatusCode::OK, Json(json!({"epoch": 7, "account": "ada"})))
            } else {
                (
                    StatusCode::FORBIDDEN,
                    Json(json!({"code": "device_not_enrolled", "error": "do this from an enrolled device"})),
                )
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await });
    let auth = Arc::new(Auth {
        session: AtomicU32::new(0),
        resets: AtomicU32::new(0),
    });
    let pool = RelayPool::new(&base, "ada", auth.clone());
    let v = pool.status().await.unwrap();
    assert_eq!(v["epoch"], 7);
    assert_eq!(auth.resets.load(Ordering::SeqCst), 1);
    // Once is enough: a refusal after a fresh session is reported.
    auth.session.store(5, Ordering::SeqCst);
    assert!(pool.status().await.is_err());
    assert_eq!(auth.resets.load(Ordering::SeqCst), 2);
}

/// A coordinator answers a request with 404 (`cua agent status session:typo`):
/// the answer is sealed, and the relay passes it on. The client must hand it
/// back, not conclude that the relay has no pool API: that sent the daemon
/// into coordinating its pool runs alone until it was restarted, so its
/// sessions were invisible to the other machines (found by the chaos runs).
#[tokio::test]
async fn a_coordinators_not_found_is_an_answer_not_a_relay_without_a_pool() {
    let app = Router::new().route(
        "/v1/pool/rpc",
        post(|| async {
            (
                StatusCode::NOT_FOUND,
                Json(json!({"sealed": {"v": 1, "n": "AAAA", "c": "BBBB"}})),
            )
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await });
    let pool = RelayPool::new(
        &base,
        "ada",
        Arc::new(Auth {
            session: AtomicU32::new(1),
            resets: AtomicU32::new(0),
        }),
    );
    let (status, body) = pool
        .rpc("session_get", json!({"sealed": "x"}), json!({}))
        .await
        .expect("the coordinator's 404 is returned, not an error");
    assert_eq!(status, 404);
    assert!(body.get("sealed").is_some());
}

/// A relay that has no pool API answers the route with a plain 404: that is
/// "unsupported", and the daemon coordinates its pool runs itself.
#[tokio::test]
async fn a_relay_without_the_pool_api_is_unsupported() {
    let app = Router::new().route(
        "/v1/pool/rpc",
        post(|| async {
            (
                StatusCode::NOT_FOUND,
                Json(json!({"error": "not found", "code": "not_found"})),
            )
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await });
    let pool = RelayPool::new(
        &base,
        "ada",
        Arc::new(Auth {
            session: AtomicU32::new(1),
            resets: AtomicU32::new(0),
        }),
    );
    let e = pool
        .rpc("session_get", json!({}), json!({}))
        .await
        .unwrap_err();
    assert!(
        matches!(
            e,
            cua_spaces_cluster::pool::relay::PoolError::Unsupported(_)
        ),
        "{e:?}"
    );
}

fn relay_pool(base: &str) -> RelayPool {
    RelayPool::new(
        base,
        "ada",
        Arc::new(Auth {
            session: AtomicU32::new(1),
            resets: AtomicU32::new(0),
        }),
    )
}

/// Serves `app` on loopback: its base URL.
async fn serve(app: Router) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await });
    base
}

/// The credentials of a call go to the relay only: an answer that points
/// elsewhere is not followed.
#[tokio::test]
async fn credentials_do_not_follow_a_redirect() {
    let leaked = Arc::new(AtomicU32::new(0));
    let l = leaked.clone();
    let elsewhere = serve(Router::new().fallback(move |h: HeaderMap| async move {
        if h.contains_key("x-cua-device-session") {
            l.fetch_add(1, Ordering::SeqCst);
        }
        Json(json!({"epoch": 1}))
    }))
    .await;
    let relay = serve(Router::new().route(
        "/v1/pool",
        get(move || async move { axum::response::Redirect::temporary(&format!("{elsewhere}/x")) }),
    ))
    .await;
    let r = relay_pool(&relay).status().await;
    assert_eq!(leaked.load(Ordering::SeqCst), 0, "the session leaked");
    assert!(r.is_err(), "{r:?}");
}

/// A server that answers every connection with `answer` and hangs up.
async fn raw_server(answer: &'static str) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let mut buf = [0u8; 8192];
            let _ = s.read(&mut buf).await;
            let _ = s.write_all(answer.as_bytes()).await;
            let _ = s.shutdown().await;
        }
    });
    base
}

/// An answer that broke off is a failed call, not an empty answer: an empty
/// one means "no snapshot", "no requests".
#[tokio::test]
async fn an_answer_that_broke_off_is_an_error() {
    use cua_spaces_cluster::coordinator::journal::LogReader;
    let cut = raw_server(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 900\r\n\r\n{\"seq\": 4, \"da",
    )
    .await;
    let r = LogReader::snapshot(&relay_pool(&cut).log(1)).await;
    assert!(r.is_err(), "{r:?}");
    // A success without a body stays one.
    let empty = raw_server("HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n").await;
    relay_pool(&empty).reply(1, vec![]).await.unwrap();
}

/// A write larger than the pool log takes is refused; it does not hold up
/// every write after it for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_too_large_for_the_log_does_not_stop_the_pool() {
    use cua_cluster::JobSpec;
    use cua_spaces_cluster::coordinator::{Config, Coordinator, store::NewJob};
    let app = Router::new()
        .route(
            "/v1/pool/log",
            post(|Json(b): Json<serde_json::Value>| async move {
                let n = b["entries"].as_array().map_or(0, Vec::len) as u64;
                Json(json!({"head": b["from"].as_u64().unwrap() + n}))
            }),
        )
        // The relay's own limit.
        .layer(axum::extract::DefaultBodyLimit::max(64 << 20));
    let relay = relay_pool(&serve(app).await);
    let dir = tempfile::tempdir().unwrap();
    let coord = Coordinator::start_with(Config::new(dir.path()), None, Arc::new(relay.log(1)))
        .await
        .unwrap();
    let job = |key: &str, size: usize| {
        let mut spec = JobSpec {
            argv: vec!["true".into()],
            ..Default::default()
        };
        spec.env.insert("BIG".into(), "x".repeat(size));
        vec![NewJob {
            key: key.into(),
            spec,
            max_attempts: 1,
        }]
    };
    let within = std::time::Duration::from_secs(30);
    let both = async {
        tokio::join!(
            coord.submit("large", 0, job("large", 65 << 20)),
            coord.submit("small", 0, job("small", 10)),
        )
    };
    let (large, small) = tokio::time::timeout(within, both)
        .await
        .expect("the pool records nothing any more");
    assert!(large.is_err(), "{large:?}");
    assert_eq!(small.unwrap().len(), 1);
    coord.stop();
}

/// A relay at its monthly traffic limit answers for itself: that is its
/// refusal, not a coordinator's answer that came without a seal.
#[tokio::test]
async fn a_relay_at_its_monthly_limit_is_a_refusal_with_its_reason() {
    let app = Router::new().route(
        "/v1/pool/rpc",
        post(|| async {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "code": "relay_monthly_limit_reached",
                    "error": "relay monthly limit reached",
                })),
            )
        }),
    );
    let pool = relay_pool(&serve(app).await);
    let e = pool.rpc("submit", json!({}), json!({})).await.unwrap_err();
    let cua_spaces_cluster::pool::relay::PoolError::Refused { code, message, .. } = e else {
        panic!("{e:?}");
    };
    assert_eq!(code, "relay_monthly_limit_reached");
    assert_eq!(message, "relay monthly limit reached");
}
