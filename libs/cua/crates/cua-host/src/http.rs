//! The HTTPS client for calls that carry a credential (the relay, the Spaces
//! API), and bounded reads of what they answer.
//!
//! Like [`cua_auth::http`], one client serves the whole process: a client per
//! call read the operating system's roots and opened a new TLS connection
//! every time (F53). Unlike that one, it follows a redirect only within the
//! origin it was sent to. `reqwest` takes `Authorization` off a redirect to
//! another host, but not a header it does not know: the device session, the
//! machine's current token, and a request body with a code in it went to
//! wherever a redirect pointed.

use std::ffi::OsString;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Largest answer read from the relay or the Spaces API.
pub(crate) const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Redirects followed at most.
const MAX_REDIRECTS: usize = 5;

/// `SSL_CERT_FILE` and `SSL_CERT_DIR`, which choose the roots.
type Roots = (Option<OsString>, Option<OsString>);

struct Shared {
    at: Instant,
    roots: Roots,
    refreshing: bool,
    client: reqwest::Client,
}

static SHARED: Mutex<Option<Shared>> = Mutex::new(None);

fn shared() -> std::sync::MutexGuard<'static, Option<Shared>> {
    SHARED.lock().unwrap_or_else(|e| e.into_inner())
}

fn roots() -> Roots {
    (
        std::env::var_os("SSL_CERT_FILE"),
        std::env::var_os("SSL_CERT_DIR"),
    )
}

/// Follows a redirect only to the scheme, host and port first asked; any
/// other one is returned as the answer.
pub(crate) fn same_origin_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            attempt.error("too many redirects")
        } else if attempt
            .previous()
            .first()
            .is_some_and(|first| first.origin() == attempt.url().origin())
        {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

fn build() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .redirect(same_origin_redirects())
        .build()
}

fn keep(client: reqwest::Client, roots: Roots) {
    *shared() = Some(Shared {
        at: Instant::now(),
        roots,
        refreshing: false,
        client,
    });
}

/// The process's client. One older than [`cua_auth::http::REFRESH_AFTER`] is
/// replaced in the background, so a CA added since applies within minutes.
pub(crate) fn client() -> reqwest::Result<reqwest::Client> {
    let now = roots();
    let mut refresh = false;
    let current = shared().as_mut().filter(|s| s.roots == now).map(|s| {
        if !s.refreshing && s.at.elapsed() >= cua_auth::http::REFRESH_AFTER {
            s.refreshing = true;
            refresh = true;
        }
        s.client.clone()
    });
    let Some(client) = current else {
        let client = build()?;
        keep(client.clone(), now);
        return Ok(client);
    };
    if refresh {
        let spawned = std::thread::Builder::new()
            .name("cua-host-http-roots".into())
            .spawn(move || match build() {
                Ok(next) => keep(next, now),
                Err(e) => {
                    tracing::warn!(error = %e, "HTTPS client not rebuilt; keeping the current one");
                    refreshed_nothing();
                }
            });
        if spawned.is_err() {
            refreshed_nothing();
        }
    }
    Ok(client)
}

/// The current client stays for another period.
fn refreshed_nothing() {
    if let Some(s) = shared().as_mut() {
        s.at = Instant::now();
        s.refreshing = false;
    }
}

/// The answer's text, refused past `max` bytes: a relay (or whatever answers
/// in its place) must not be able to fill this process's memory.
pub(crate) async fn read_text(
    mut resp: reqwest::Response,
    max: usize,
) -> std::result::Result<String, String> {
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if body.len() + chunk.len() > max {
            return Err(format!("the answer is larger than {max} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::{DEVICE_SESSION_HEADER, MACHINE_AUTHORIZATION_HEADER, RegisterRequest};
    use crate::spaces_api::SpacesApiClient;
    use crate::{Error, RelayClient};
    use axum::http::{HeaderMap, StatusCode, Uri};
    use std::sync::Arc;

    type Seen = Arc<Mutex<Vec<(String, HeaderMap)>>>;

    async fn serve(app: axum::Router) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        format!("http://{addr}")
    }

    /// A server that records every request, and one that redirects every
    /// request to it.
    async fn elsewhere(status: StatusCode) -> (String, Seen) {
        let seen = Seen::default();
        let log = seen.clone();
        let other = serve(axum::Router::new().fallback(
            move |uri: Uri, headers: HeaderMap| async move {
                log.lock().unwrap().push((uri.to_string(), headers));
                axum::Json(serde_json::json!({}))
            },
        ))
        .await;
        let redirecting = serve(axum::Router::new().fallback(move |uri: Uri| async move {
            (status, [("location", format!("{other}{uri}"))])
        }))
        .await;
        (redirecting, seen)
    }

    #[tokio::test]
    async fn credentials_never_follow_a_redirect_to_another_origin() {
        for status in [StatusCode::FOUND, StatusCode::TEMPORARY_REDIRECT] {
            let (base, seen) = elsewhere(status).await;
            let relay = RelayClient::new(&base)
                .unwrap()
                .with_device_session(Some("session-secret".into()));
            let e = relay.machines("tok").await.unwrap_err();
            assert!(matches!(e, Error::Relay(_)), "{e}");
            assert!(e.to_string().contains("redirect"), "{e}");
            let _ = relay
                .register_as_machine("tok", Some("cmt_secret"), &RegisterRequest::default())
                .await
                .unwrap_err();
            let probe = relay
                .open_link(&format!("{base}/x"), Some("tok"), 100)
                .await
                .unwrap();
            assert_eq!(probe.status, status.as_u16());
            let api = SpacesApiClient::new(&base).unwrap();
            api.me("tok").await.unwrap_err();
            let seen = seen.lock().unwrap();
            assert!(
                seen.is_empty(),
                "{DEVICE_SESSION_HEADER} or {MACHINE_AUTHORIZATION_HEADER} left: {seen:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_redirect_within_the_relay_still_works() {
        let base = serve(
            axum::Router::new()
                .route(
                    "/v1/info",
                    axum::routing::get(|| async { axum::response::Redirect::temporary("/info") }),
                )
                .route(
                    "/info",
                    axum::routing::get(|| async {
                        axum::Json(serde_json::json!({"public_url": "here"}))
                    }),
                ),
        )
        .await;
        let info = RelayClient::new(&base).unwrap().info().await.unwrap();
        assert_eq!(info.public_url, "here");
    }

    #[tokio::test]
    async fn an_endless_answer_is_refused() {
        let base = serve(axum::Router::new().fallback(|| async {
            // Valid JSON of one string past the cap, so only its size is wrong.
            format!("\"{}\"", "x".repeat(MAX_RESPONSE_BYTES))
        }))
        .await;
        let relay = RelayClient::new(&base).unwrap();
        let e = relay.jwks().await.unwrap_err().to_string();
        assert!(e.contains("larger than"), "{e}");
        let api = SpacesApiClient::new(&base).unwrap();
        let e = api.entitlements("tok").await.unwrap_err().to_string();
        assert!(e.contains("larger than"), "{e}");
    }

    #[test]
    fn one_client_serves_every_call() {
        client().unwrap();
        let at = shared().as_ref().unwrap().at;
        for _ in 0..50 {
            RelayClient::new("https://relay.example").unwrap();
        }
        assert_eq!(shared().as_ref().unwrap().at, at);
    }
}
