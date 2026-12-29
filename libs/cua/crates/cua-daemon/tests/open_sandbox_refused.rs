// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A daemon that predates `network` creates a sandbox asked for `network:
//! none` with outbound network. The client refuses that create, and says the
//! sandbox was deleted only when it was: one that could not be deleted may
//! still be running open, and the user has to know.
#![cfg(feature = "server")]

use axum::{Router, body::Body, response::Response, routing::post};
use cua_daemon::{
    CreateRequest, Error,
    client::{DaemonAddress, DaemonClient},
};
use cua_proto::daemon::v1 as pb;
use http_body_util::{BodyExt as _, Full};
use prost::Message as _;

/// A gRPC answer: `message` framed, or no message and a status in the trailers.
fn grpc(message: Option<Vec<u8>>, code: tonic::Code) -> Response {
    let mut frame = Vec::new();
    if let Some(m) = message {
        frame.push(0);
        frame.extend((m.len() as u32).to_be_bytes());
        frame.extend(m);
    }
    let mut trailers = http::HeaderMap::new();
    trailers.insert("grpc-status", (code as i32).into());
    trailers.insert("grpc-message", "busy".parse().unwrap());
    let body =
        Full::new(bytes::Bytes::from(frame)).with_trailers(async move { Some(Ok(trailers)) });
    Response::builder()
        .header(http::header::CONTENT_TYPE, "application/grpc")
        .body(Body::new(body))
        .unwrap()
}

/// The error of a `network: none` create through an old daemon whose
/// `DeleteSandbox` answers `delete`.
async fn refused(delete: tonic::Code) -> String {
    let service = "/cua.daemon.v1.SandboxService";
    let app = Router::new()
        .route(
            &format!("{service}/CreateSandbox"),
            post(|| async {
                // It never read `network`, and does not answer with it.
                let made = pb::CreateSandboxResponse {
                    sandbox: Some(pb::Sandbox {
                        name: "closed".into(),
                        location: "local".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                grpc(Some(made.encode_to_vec()), tonic::Code::Ok)
            }),
        )
        .route(
            &format!("{service}/DeleteSandbox"),
            post(move || async move {
                let gone = pb::DeleteSandboxResponse::default().encode_to_vec();
                grpc((delete == tonic::Code::Ok).then_some(gone), delete)
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let app = hyper_util::service::TowerToHyperService::new(app.clone());
            tokio::spawn(async move {
                let _ = hyper_util::server::conn::auto::Builder::new(
                    hyper_util::rt::TokioExecutor::new(),
                )
                .serve_connection(hyper_util::rt::TokioIo::new(stream), app)
                .await;
            });
        }
    });
    let client = DaemonClient::new(DaemonAddress::Url {
        url,
        token: "token".into(),
    })
    .unwrap();
    let err = client
        .create(CreateRequest {
            name: Some("closed".into()),
            network: Some("none".into()),
            ..Default::default()
        })
        .await
        .unwrap_err();
    server.abort();
    let Error::CapabilityMissing(m) = err else {
        panic!("expected CapabilityMissing, got {err:?}");
    };
    assert!(m.contains("too old to enforce"), "{m}");
    assert!(m.contains("(closed)"), "{m}");
    m
}

#[tokio::test]
async fn a_sandbox_that_could_not_be_deleted_is_not_called_deleted() {
    for code in [tonic::Code::Internal, tonic::Code::Unavailable] {
        let m = refused(code).await;
        assert!(!m.contains("was deleted"), "{m}");
        assert!(m.contains("could NOT be deleted"), "{m}");
        assert!(m.contains("busy"), "{m}");
        assert!(m.contains("still be running with outbound network"), "{m}");
    }
}

#[tokio::test]
async fn a_sandbox_that_is_gone_is_called_deleted() {
    for code in [tonic::Code::Ok, tonic::Code::NotFound] {
        let m = refused(code).await;
        assert!(m.contains("was deleted"), "{m}");
    }
}
