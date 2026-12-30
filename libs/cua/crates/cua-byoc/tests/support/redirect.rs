// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A fake cloud that redirects its create of a machine to another host.

use std::sync::{Arc, Mutex};

use axum::extract::Request;
use axum::http::{Method, StatusCode};
use axum::middleware::{Next, from_fn};
use axum::response::IntoResponse as _;

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

/// Serves `cloud`, but answers each `method` call whose path contains `path`
/// with a 307 to a second host. Returns the cloud's root, how many calls it
/// redirected, and the bodies that second host was sent.
pub async fn redirecting(
    cloud: axum::Router,
    method: Method,
    path: &'static str,
) -> (String, Arc<Mutex<u32>>, Arc<Mutex<Vec<String>>>) {
    let got: Arc<Mutex<Vec<String>>> = Arc::default();
    let g = got.clone();
    let elsewhere = serve(axum::Router::new().fallback(move |body: String| {
        g.lock().unwrap().push(body);
        async { StatusCode::BAD_REQUEST }
    }))
    .await;
    let redirected: Arc<Mutex<u32>> = Arc::default();
    let n = redirected.clone();
    let url = serve(cloud.layer(from_fn(move |req: Request, next: Next| {
        let (to, n, method) = (elsewhere.clone(), n.clone(), method.clone());
        async move {
            if req.method() == method && req.uri().path().contains(path) {
                *n.lock().unwrap() += 1;
                return (StatusCode::TEMPORARY_REDIRECT, [("location", to)]).into_response();
            }
            next.run(req).await
        }
    })))
    .await;
    (url, redirected, got)
}
