// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A request for a computer that is not connected is refused with HTTP 502
//! and says why in the form the caller can read: JSON for a JSON caller (the
//! Mobile PWA), `grpc-status: 14` for a gRPC caller, plain text for the rest.
//! Each refusal is logged with the machine id and nothing secret.

use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};

use cua_relay::route_marker::HEADER;
use cua_relay::server::{Relay, RelayConfig};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT};
use serde_json::Value;
use tokio::net::TcpListener;

const TOKEN: &str = "offline-refusal-secret-token";

#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl Write for Buffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn logs() -> &'static Buffer {
    static LOGS: OnceLock<Buffer> = OnceLock::new();
    LOGS.get_or_init(|| {
        let buffer = Buffer::default();
        let writer = buffer.clone();
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(move || writer.clone())
            .init();
        buffer
    })
}

fn logged() -> String {
    String::from_utf8_lossy(&logs().0.lock().unwrap()).into_owned()
}

/// A relay (static token, no computer joined) and a client for it.
async fn start() -> (String, reqwest::Client, tokio::task::JoinHandle<()>) {
    let _ = logs();
    let relay = Relay::new(RelayConfig {
        tokens: vec![TOKEN.into()],
        ..RelayConfig::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let _ = relay.serve(listener, std::future::pending()).await;
    });
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    (base, http, task)
}

fn marker(r: &reqwest::Response) -> Option<String> {
    r.headers()
        .get(HEADER)
        .map(|v| v.to_str().unwrap().to_owned())
}

fn cache_control(r: &reqwest::Response) -> Option<String> {
    r.headers()
        .get("cache-control")
        .map(|v| v.to_str().unwrap().to_owned())
}

async fn assert_json_offline(r: reqwest::Response, id: &str, label: &str) {
    assert_eq!(r.status(), 502, "{label}");
    assert_eq!(
        r.headers()["content-type"].to_str().unwrap(),
        "application/json",
        "{label}"
    );
    assert_eq!(cache_control(&r).as_deref(), Some("no-store"), "{label}");
    assert_eq!(marker(&r).as_deref(), Some("offline"), "{label}");
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["code"], "computer_offline", "{label}");
    assert_eq!(body["machineId"], id, "{label}");
    let message = format!("computer {id:?} is not connected");
    assert_eq!(body["message"], message.as_str(), "{label}");
    assert_eq!(body["error"], message.as_str(), "{label}");
}

async fn assert_plain_offline(r: reqwest::Response, id: &str, label: &str) {
    assert_eq!(r.status(), 502, "{label}");
    assert_eq!(cache_control(&r).as_deref(), Some("no-store"), "{label}");
    assert_eq!(marker(&r).as_deref(), Some("offline"), "{label}");
    assert!(
        !r.headers()["content-type"]
            .to_str()
            .unwrap()
            .contains("json"),
        "{label}"
    );
    assert_eq!(
        r.text().await.unwrap(),
        format!("computer {id:?} is not connected"),
        "{label}"
    );
}

#[tokio::test]
async fn a_json_caller_gets_a_structured_offline_error() {
    let (base, http, task) = start().await;
    let id = "offline-json-machine";

    // The Mobile PWA's shape: a JSON POST.
    let r = http
        .post(format!("{base}/m/{id}/v1/tickets"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_json_offline(r, id, "POST application/json").await;

    // Content-Type with parameters.
    let r = http
        .post(format!("{base}/m/{id}/v1/tickets"))
        .bearer_auth(TOKEN)
        .header("content-type", "application/json; charset=utf-8")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_json_offline(r, id, "POST application/json; charset=utf-8").await;

    // Callers that accept JSON (including +json suffixes and uppercase).
    for accept in [
        "application/json, text/plain, */*",
        "application/problem+json",
        "APPLICATION/JSON",
    ] {
        let r = http
            .get(format!("{base}/m/{id}/v1/anything"))
            .bearer_auth(TOKEN)
            .header("accept", accept)
            .send()
            .await
            .unwrap();
        assert_json_offline(r, id, accept).await;
    }

    // Repeated Accept headers where JSON is in a later field line.
    let mut headers = HeaderMap::new();
    headers.append(ACCEPT, HeaderValue::from_static("text/plain"));
    headers.append(ACCEPT, HeaderValue::from_static("application/json"));
    let r = http
        .get(format!("{base}/m/{id}/v1/anything"))
        .bearer_auth(TOKEN)
        .headers(headers)
        .send()
        .await
        .unwrap();
    assert_json_offline(r, id, "repeated Accept headers").await;

    task.abort();
}

#[tokio::test]
async fn a_caller_that_does_not_ask_for_json_keeps_the_plain_text_answer() {
    let (base, http, task) = start().await;
    let id = "offline-text-machine";

    for accept in [
        "text/html,*/*;q=0.8",
        "*/*",
        "text/plain, application/json;q=0",
        "application/json; q=0.000",
        "application/json; Q=0.0",
        "application/json; q=-0.5",
        "application/json; q=invalid",
        "application/+json",
    ] {
        let r = http
            .get(format!("{base}/m/{id}/v1/anything"))
            .bearer_auth(TOKEN)
            .header("accept", accept)
            .send()
            .await
            .unwrap();
        assert_plain_offline(r, id, accept).await;
    }

    for content_type in [
        "multipart/form-data; boundary=foo+json",
        "application/json-seq",
        "application/+json",
    ] {
        let r = http
            .post(format!("{base}/m/{id}/v1/upload"))
            .bearer_auth(TOKEN)
            .header("content-type", content_type)
            .body("")
            .send()
            .await
            .unwrap();
        assert_plain_offline(r, id, content_type).await;
    }

    task.abort();
}

#[tokio::test]
async fn a_grpc_caller_keeps_grpc_status_14_even_when_it_accepts_json() {
    let (base, http, task) = start().await;
    let id = "offline-grpc-machine";
    for content_type in ["application/grpc", "application/grpc-web+proto"] {
        let r = http
            .post(format!("{base}/m/{id}/cua.env.v1.SystemService/Health"))
            .bearer_auth(TOKEN)
            .header("content-type", content_type)
            .header("accept", "application/json")
            .send()
            .await
            .unwrap();
        // Trailers-only gRPC answer: HTTP 200, the 502 is the relay's own
        // accounting (marker and metrics).
        assert_eq!(r.status(), 200, "{content_type}");
        assert_eq!(r.headers()["grpc-status"], "14", "{content_type}");
        assert_eq!(
            r.headers()["grpc-message"].to_str().unwrap(),
            format!("computer {id:?} is not connected"),
            "{content_type}"
        );
        assert_eq!(r.headers()["content-type"].to_str().unwrap(), content_type);
        assert_eq!(marker(&r).as_deref(), Some("offline"), "{content_type}");
        assert!(r.bytes().await.unwrap().is_empty(), "{content_type}");
    }
    task.abort();
}

#[tokio::test]
async fn every_offline_refusal_is_logged_with_the_machine_and_no_credential() {
    let (base, http, task) = start().await;
    let id = "offline-logged-machine";
    let _ = http
        .post(format!("{base}/m/{id}/v1/tickets"))
        .bearer_auth(TOKEN)
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    let _ = http
        .post(format!("{base}/m/{id}/cua.env.v1.SystemService/Health"))
        .bearer_auth(TOKEN)
        .header("content-type", "application/grpc")
        .send()
        .await
        .unwrap();
    let _ = http
        .get(format!("{base}/m/{id}/v1/plain"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    let log = logged();
    let lines: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("computer not connected") && l.contains(id))
        .collect();
    assert_eq!(lines.len(), 3, "{log}");
    for line in &lines {
        assert!(line.contains("WARN"), "{line}");
        assert!(line.contains("status=502"), "{line}");
    }
    assert!(lines[0].contains("protocol=\"json\""), "{}", lines[0]);
    assert!(lines[1].contains("protocol=\"grpc\""), "{}", lines[1]);
    assert!(lines[2].contains("protocol=\"http\""), "{}", lines[2]);
    assert!(!log.contains(TOKEN), "a credential reached the logs");
    task.abort();
}
