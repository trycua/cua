// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A push event carries the account's token and this computer's device
//! session. When the relay's address answers with a redirect, neither (nor
//! the event) goes to where it points. The relay and the other address are
//! local servers; no real account is involved. The one test in this binary
//! sets the process environment.

use std::sync::{Arc, Mutex};

use cua_host::device::{DeviceKey, KeySlot};
use cua_host::relay::DEVICE_SESSION_HEADER;
use cua_push::{EventKind, PushEvent};
use cua_spaces_ext::push_client::{RelayTransport, Transport as _};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const TOKEN: &str = "account-token-secret";
const SESSION: &str = "device-session-secret";

type Seen = Arc<Mutex<Vec<String>>>;

/// One whole HTTP/1.1 request (its body as long as `content-length` says).
async fn read_request(c: &mut tokio::net::TcpStream) -> String {
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = c.read(&mut buf).await.unwrap();
        got.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&got).to_string();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let len = head
                .lines()
                .filter_map(|l| l.split_once(':'))
                .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, v)| v.trim().parse().unwrap());
            if body.len() >= len {
                return text;
            }
        }
        if n == 0 {
            return text;
        }
    }
}

/// A server that records every request and answers with `answer(path)`: the
/// status line, extra header lines and the body.
async fn serve(
    answer: impl Fn(&str) -> (String, String, String) + Send + 'static,
) -> (String, Seen) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let seen = Seen::default();
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let (mut c, _) = l.accept().await.unwrap();
            let request = read_request(&mut c).await;
            let path = request.split_whitespace().nth(1).unwrap_or_default();
            let (status, headers, body) = answer(path);
            log.lock().unwrap().push(request);
            let _ = c
                .write_all(
                    format!(
                        "HTTP/1.1 {status}\r\n{headers}content-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await;
        }
    });
    (base, seen)
}

#[tokio::test]
async fn a_push_event_never_follows_a_redirect_with_its_credentials() {
    let home = tempfile::tempdir().unwrap();
    // SAFETY: the only test of this binary, before it starts any other thread.
    unsafe {
        std::env::set_var("HOME", home.path());
        std::env::set_var("CUA_HOME", home.path().join(".cua"));
        std::env::set_var("CUA_CREDENTIAL_STORE", "file");
    }

    // Signed in, with a device key: the event carries both credentials.
    let store = cua_auth::Store::from_env();
    store
        .save(&cua_auth::Credentials {
            access_token: TOKEN.into(),
            refresh_token: None,
            expires_at: (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
            token_type: "Bearer".into(),
            scope: None,
            id_token: None,
        })
        .unwrap();
    let (_, key) = DeviceKey::generate().unwrap();
    KeySlot::save(&store, &key).unwrap();

    for status in ["302 Found", "307 Temporary Redirect"] {
        let (elsewhere, leaked) = serve(|_| ("200 OK".into(), String::new(), "{}".into())).await;
        let (relay, asked) = serve(move |path| match path {
            "/v1/devices/session" => (
                "200 OK".into(),
                String::new(),
                serde_json::json!({
                    "session": SESSION,
                    "expires_at": chrono::Utc::now().timestamp() + 3600,
                })
                .to_string(),
            ),
            _ => (
                status.into(),
                format!("location: {elsewhere}{path}\r\n"),
                String::new(),
            ),
        })
        .await;
        // SAFETY: nothing else reads the environment between two sends.
        unsafe { std::env::set_var("CUA_RELAY_URL", &relay) };

        RelayTransport::new()
            .send(PushEvent {
                id: "note:n1".into(),
                kind: EventKind::TaskFinished,
                space: None,
                entry: None,
                agent: None,
                scope_choices: vec![],
                at_ms: 1,
            })
            .await;

        // The relay itself got the event with both credentials.
        let asked = asked.lock().unwrap().clone();
        let event = asked
            .iter()
            .find(|r| r.starts_with("POST /v1/push/events "))
            .unwrap_or_else(|| panic!("{status}: no event sent: {asked:?}"));
        assert!(event.contains(TOKEN), "{status}: {event}");
        assert!(
            event.contains(&format!("{DEVICE_SESSION_HEADER}: {SESSION}")),
            "{status}: {event}"
        );
        // The address it pointed to got nothing at all.
        let leaked = leaked.lock().unwrap().clone();
        assert!(leaked.is_empty(), "{status}: followed: {leaked:?}");
    }
}
