//! Login, refresh and logout against a fake OIDC issuer, with a file store
//! in a temporary directory (never the OS keychain).

use cua_auth::{Credentials, Flow, Method, Oidc, Session, Store};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Default)]
struct State {
    pkce_ok: bool,
    /// Each browser attempt's PKCE challenge, by its redirect URI (every
    /// attempt has its own listener port), as a real issuer keeps per-request state.
    attempts: std::collections::HashMap<String, String>,
    refreshes: u32,
    revoked: bool,
    refresh_dead: bool,
    /// Before refusing a refresh, write these credentials here: another
    /// process that refreshed (and rotated the refresh token) first.
    rotate_first: Option<(std::path::PathBuf, Credentials)>,
}

fn jwt(claims: Value) -> String {
    use base64::Engine;
    let e = |v: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v);
    format!(
        "{}.{}.sig",
        e(br#"{"alg":"none"}"#),
        e(claims.to_string().as_bytes())
    )
}

fn form(body: &str, k: &str) -> Option<String> {
    url::form_urlencoded::parse(body.as_bytes())
        .find(|(a, _)| a == k)
        .map(|(_, v)| v.into_owned())
}

/// A loopback issuer (one request per connection, bounded reads).
async fn issuer(state: Arc<Mutex<State>>) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let b = base.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else {
                break;
            };
            let (st, base) = (state.clone(), b.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let head_end = loop {
                    if buf.len() > 1 << 16 {
                        return;
                    }
                    match s.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let len: usize = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse().unwrap_or(0))
                    })
                    .unwrap_or(0)
                    .min(1 << 16);
                while buf.len() < head_end + len {
                    match s.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                }
                let body = String::from_utf8_lossy(&buf[head_end..]).to_string();
                let mut first = head.lines().next().unwrap_or_default().split_whitespace();
                let method = first.next().unwrap_or_default().to_string();
                let target = first.next().unwrap_or_default().to_string();
                let path = target.split('?').next().unwrap_or_default().to_string();
                let token = |n: u32| {
                    json!({"access_token": jwt(json!({"preferred_username": "tester", "email": "t@example.com", "n": n})),
                        "refresh_token": format!("rt-{n}"), "expires_in": 3600})
                };
                let (status, v) = {
                    let mut g = st.lock().unwrap();
                    match (method.as_str(), path.as_str()) {
                        ("GET", "/.well-known/openid-configuration") => (
                            200,
                            json!({
                                "authorization_endpoint": format!("{base}/auth"),
                                "token_endpoint": format!("{base}/token"),
                                "device_authorization_endpoint": format!("{base}/device"),
                                "revocation_endpoint": format!("{base}/revoke"),
                            }),
                        ),
                        ("GET", "/auth") => {
                            let u = url::Url::parse(&format!("http://x{target}")).unwrap();
                            let q: std::collections::HashMap<String, String> =
                                u.query_pairs().into_owned().collect();
                            if let (Some(r), Some(c)) =
                                (q.get("redirect_uri"), q.get("code_challenge"))
                            {
                                g.attempts.insert(r.clone(), c.clone());
                            }
                            if g.pkce_ok {
                                (200, json!({}))
                            } else {
                                (400, json!({"error": "Invalid parameter: redirect_uri"}))
                            }
                        }
                        ("POST", "/device") => (
                            200,
                            json!({"device_code": "dc", "user_code": "ABCD-1234",
                            "verification_uri": "https://login.test/device", "expires_in": 60, "interval": 1}),
                        ),
                        ("POST", "/token") => match form(&body, "grant_type").as_deref() {
                            Some("authorization_code") => {
                                let v = form(&body, "code_verifier").unwrap_or_default();
                                let r = form(&body, "redirect_uri").unwrap_or_default();
                                if Some(&cua_auth::pkce_challenge(&v)) != g.attempts.get(&r)
                                    || form(&body, "code").as_deref() != Some("code-1")
                                {
                                    (400, json!({"error": "invalid_grant"}))
                                } else {
                                    (200, token(0))
                                }
                            }
                            Some("urn:ietf:params:oauth:grant-type:device_code") => (200, token(0)),
                            Some("refresh_token") => {
                                if let Some((path, c)) = g.rotate_first.take() {
                                    Store::File(path).save(&c).unwrap();
                                    (
                                        400,
                                        json!({"error": "invalid_grant", "error_description": "Token is not active"}),
                                    )
                                } else if g.refresh_dead {
                                    (
                                        400,
                                        json!({"error": "invalid_grant", "error_description": "Token is not active"}),
                                    )
                                } else {
                                    g.refreshes += 1;
                                    (200, token(g.refreshes))
                                }
                            }
                            _ => (400, json!({"error": "unsupported_grant_type"})),
                        },
                        ("POST", "/revoke") => {
                            g.revoked = true;
                            (200, json!({}))
                        }
                        _ => (404, json!({})),
                    }
                };
                let body = v.to_string();
                let resp = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
                let _ = s.shutdown().await;
            });
        }
    });
    base
}

fn session(url: &str, dir: &std::path::Path) -> Session {
    Session::new(
        Oidc::new(url, "cua-cli"),
        Store::File(dir.join("credentials.json")),
    )
}

#[tokio::test]
async fn browser_login_with_pkce_then_refresh_and_logout() {
    let st = Arc::new(Mutex::new(State {
        pkce_ok: true,
        ..Default::default()
    }));
    let url = issuer(st.clone()).await;
    let d = tempfile::tempdir().unwrap();
    let s = session(&url, d.path());
    assert_eq!(
        s.access_token(false).await.unwrap_err(),
        cua_auth::Error::NotLoggedIn
    );

    let p = s.begin_login(Flow::Auto).await.unwrap();
    assert_eq!(p.method, Method::Browser);
    assert!(p.user_code.is_none() && p.note.is_none());
    let u = url::Url::parse(&p.url).unwrap();
    let q: std::collections::HashMap<String, String> = u.query_pairs().into_owned().collect();
    let state = q["state"].clone();
    let redirect = q["redirect_uri"].clone();
    let done = tokio::spawn(tokio::time::timeout(
        std::time::Duration::from_secs(20),
        p.complete(),
    ));
    // An earlier attempt's tab gets the out-of-date page and is ignored.
    let r = reqwest::get(format!("{redirect}?code=stale-code&state=stale-state"))
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 400);
    let page = r.text().await.unwrap();
    assert!(page.contains("out of date"), "{page}");
    assert!(!page.contains("stale-code") && !page.contains("stale-state"));
    let cb = format!("{redirect}?code=code-1&state={state}");
    let r = reqwest::get(cb).await.unwrap();
    let (status, page) = (r.status().as_u16(), r.text().await.unwrap());
    let creds = done.await.unwrap().unwrap().unwrap();
    assert_eq!(status, 200);
    // The page names the account but never echoes the code or state.
    assert!(page.contains("You're signed in") && page.contains("t@example.com"));
    assert!(!page.contains("code-1") && !page.contains(&state), "{page}");
    let id = s.install(creds).await.unwrap();
    assert_eq!(id.email.as_deref(), Some("t@example.com"));
    assert!(s.access_token(false).await.unwrap().contains('.'));
    assert_eq!(st.lock().unwrap().refreshes, 0);

    // Forced refresh rotates the refresh token and persists it.
    s.access_token(true).await.unwrap();
    assert_eq!(st.lock().unwrap().refreshes, 1);
    let stored = Store::File(d.path().join("credentials.json"))
        .load()
        .unwrap()
        .unwrap();
    assert_eq!(stored.refresh_token.as_deref(), Some("rt-1"));

    // Another process (same store) sees the rotated token without refreshing.
    let other = session(&url, d.path());
    assert_eq!(
        other.access_token(false).await.unwrap(),
        stored.access_token
    );
    assert_eq!(st.lock().unwrap().refreshes, 1);

    // Login wrote the non-secret session marker (the account, no tokens).
    let marker = std::fs::read_to_string(d.path().join(cua_auth::SESSION_MARKER)).unwrap();
    assert!(marker.contains("t@example.com") && !marker.contains(&stored.access_token));

    assert_eq!(s.logout().await.unwrap(), (true, true));
    assert!(st.lock().unwrap().revoked);
    assert!(
        !d.path().join(cua_auth::SESSION_MARKER).exists(),
        "logout removes the marker"
    );
    assert_eq!(
        other.access_token(false).await.unwrap_err(),
        cua_auth::Error::NotLoggedIn
    );
}

#[tokio::test]
async fn auto_falls_back_to_device_code_and_browser_only_is_an_error() {
    let st = Arc::new(Mutex::new(State::default()));
    let url = issuer(st.clone()).await;
    let d = tempfile::tempdir().unwrap();
    let s = session(&url, d.path());
    let p = s.begin_login(Flow::Auto).await.unwrap();
    assert_eq!(p.method, Method::Device);
    assert_eq!(p.user_code.as_deref(), Some("ABCD-1234"));
    assert!(
        p.note.as_deref().unwrap().contains("not enabled"),
        "{:?}",
        p.note
    );
    let c = p.complete().await.unwrap();
    s.install(c).await.unwrap();
    assert!(s.identity().unwrap().username.is_some());

    let e = s.begin_login(Flow::Browser).await.err().unwrap();
    assert!(matches!(e, cua_auth::Error::Unsupported(_)), "{e}");
    let p = s.begin_login(Flow::Device).await.unwrap();
    assert!(p.note.is_none());
}

#[tokio::test]
async fn a_dead_refresh_token_clears_the_session() {
    let st = Arc::new(Mutex::new(State {
        refresh_dead: true,
        ..Default::default()
    }));
    let url = issuer(st.clone()).await;
    let d = tempfile::tempdir().unwrap();
    let store = Store::File(d.path().join("credentials.json"));
    store
        .save(&Credentials {
            access_token: "old".into(),
            refresh_token: Some("rt".into()),
            expires_at: "2000-01-01T00:00:00Z".into(),
            token_type: "Bearer".into(),
            scope: None,
            id_token: None,
        })
        .unwrap();
    let s = session(&url, d.path());
    let e = s.access_token(false).await.unwrap_err();
    assert!(
        matches!(e, cua_auth::Error::Unauthenticated(ref m) if m.contains("not active")),
        "{e}"
    );
    assert!(store.load().unwrap().is_none());
}

#[tokio::test]
async fn a_refresh_lost_to_another_process_keeps_its_rotated_session() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("credentials.json");
    let fresh = Credentials {
        access_token: "rotated-by-another-process".into(),
        refresh_token: Some("rt-new".into()),
        expires_at: "2999-01-01T00:00:00Z".into(),
        token_type: "Bearer".into(),
        scope: None,
        id_token: None,
    };
    let st = Arc::new(Mutex::new(State {
        rotate_first: Some((path.clone(), fresh.clone())),
        ..Default::default()
    }));
    let url = issuer(st.clone()).await;
    let store = Store::File(path.clone());
    store
        .save(&Credentials {
            access_token: "old".into(),
            refresh_token: Some("rt-old".into()),
            expires_at: "2000-01-01T00:00:00Z".into(),
            token_type: "Bearer".into(),
            scope: None,
            id_token: None,
        })
        .unwrap();
    let s = session(&url, d.path());
    assert_eq!(
        s.access_token(false).await.unwrap(),
        "rotated-by-another-process"
    );
    // The other process's session survives.
    assert_eq!(store.load().unwrap(), Some(fresh));
}

/// The browser attempt `p`'s redirect URI and state.
fn redirect_of(p: &cua_auth::PendingLogin) -> (String, String) {
    let u = url::Url::parse(&p.url).unwrap();
    let q: std::collections::HashMap<String, String> = u.query_pairs().into_owned().collect();
    (q["redirect_uri"].clone(), q["state"].clone())
}

#[tokio::test]
async fn a_browser_sign_in_that_cannot_be_saved_says_so_on_the_page_too() {
    let st = Arc::new(Mutex::new(State {
        pkce_ok: true,
        ..Default::default()
    }));
    let url = issuer(st).await;
    let d = tempfile::tempdir().unwrap();
    // The store's directory is a file: every write fails, as a locked
    // keychain's or a denied prompt's would.
    let blocker = d.path().join("not-a-directory");
    std::fs::write(&blocker, b"x").unwrap();
    let s = Arc::new(Session::new(
        Oidc::new(&url, "cua-cli"),
        Store::File(blocker.join("credentials.json")),
    ));
    let p = s.begin_login(Flow::Browser).await.unwrap();
    let (redirect, state) = redirect_of(&p);
    let s2 = s.clone();
    let done = tokio::spawn(async move { s2.finish_login(p).await });
    let r = reqwest::get(format!("{redirect}?code=code-1&state={state}"))
        .await
        .unwrap();
    let (status, page) = (r.status().as_u16(), r.text().await.unwrap());
    let e = done.await.unwrap().unwrap_err();
    assert!(matches!(e, cua_auth::Error::Store(_)), "{e}");
    // Never "You're signed in" for a session the app then reports as lost.
    assert_eq!(status, 500);
    assert!(page.contains("couldn't be saved"), "{page}");
    assert!(page.contains("Sign-in couldn't be saved"), "{page}");
    assert!(!page.contains("You're signed in"), "{page}");
    assert!(s.credentials().is_err() || s.credentials().unwrap().is_none());
}

#[tokio::test]
async fn a_browser_sign_in_the_issuer_fails_says_it_did_not_finish() {
    let st = Arc::new(Mutex::new(State {
        pkce_ok: true,
        ..Default::default()
    }));
    let url = issuer(st).await;
    let d = tempfile::tempdir().unwrap();
    let s = Arc::new(session(&url, d.path()));
    let p = s.begin_login(Flow::Browser).await.unwrap();
    let (redirect, state) = redirect_of(&p);
    let s2 = s.clone();
    let done = tokio::spawn(async move { s2.finish_login(p).await });
    let r = reqwest::get(format!(
        "{redirect}?error=server_error&error_description=boom&state={state}"
    ))
    .await
    .unwrap();
    let page = r.text().await.unwrap();
    let e = done.await.unwrap().unwrap_err();
    assert!(e.to_string().contains("boom"), "{e}");
    assert!(page.contains("Sign-in didn't finish"), "{page}");
    assert!(!page.contains("You're signed in"), "{page}");
    assert!(s.credentials().unwrap().is_none());
}

#[tokio::test]
async fn a_browser_sign_in_saves_before_the_page_says_signed_in() {
    let st = Arc::new(Mutex::new(State {
        pkce_ok: true,
        ..Default::default()
    }));
    let url = issuer(st).await;
    let d = tempfile::tempdir().unwrap();
    let s = Arc::new(session(&url, d.path()));
    let p = s.begin_login(Flow::Browser).await.unwrap();
    let (redirect, state) = redirect_of(&p);
    let s2 = s.clone();
    let done = tokio::spawn(async move { s2.finish_login(p).await });
    let r = reqwest::get(format!("{redirect}?code=code-1&state={state}"))
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    // By the time the page answers, the session is on disk.
    assert!(s.credentials().unwrap().is_some());
    let id = done.await.unwrap().unwrap();
    assert_eq!(id.email.as_deref(), Some("t@example.com"));
}

#[tokio::test]
async fn a_stopped_sign_in_closes_its_listener() {
    let st = Arc::new(Mutex::new(State {
        pkce_ok: true,
        ..Default::default()
    }));
    let url = issuer(st.clone()).await;
    let d = tempfile::tempdir().unwrap();
    let s = session(&url, d.path());
    let p = s.begin_login(Flow::Browser).await.unwrap();
    let (redirect, _) = redirect_of(&p);
    let stop = p.canceller();
    let done = tokio::spawn(tokio::time::timeout(
        std::time::Duration::from_secs(20),
        p.complete(),
    ));
    stop.cancel();
    let e = done.await.unwrap().unwrap().unwrap_err();
    assert!(matches!(e, cua_auth::Error::Timeout(_)), "{e}");
    assert!(e.to_string().starts_with(cua_auth::LOGIN_STOPPED), "{e}");
    // Nothing listens on the old port any more: no stale listener.
    let port = url::Url::parse(&redirect).unwrap().port().unwrap();
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_err(),
        "the stopped sign-in still listens on {port}"
    );

    // A code sign-in stopped before it finishes never polls on.
    let st = Arc::new(Mutex::new(State::default()));
    let url = issuer(st).await;
    let p = session(&url, d.path())
        .begin_login(Flow::Device)
        .await
        .unwrap();
    p.canceller().cancel();
    let e = p.complete().await.unwrap_err();
    assert!(e.to_string().starts_with(cua_auth::LOGIN_STOPPED), "{e}");
}

#[tokio::test]
async fn an_earlier_tab_still_signs_in_after_a_retry() {
    let st = Arc::new(Mutex::new(State {
        pkce_ok: true,
        ..Default::default()
    }));
    let url = issuer(st).await;
    let d = tempfile::tempdir().unwrap();
    let s = Arc::new(session(&url, d.path()));
    // "Sign in", then "Try again" before the first tab finished: each
    // attempt has its own port, so neither tab reaches the other's listener.
    let first = s.begin_login(Flow::Browser).await.unwrap();
    let retry = s.begin_login(Flow::Browser).await.unwrap();
    let (r1, s1) = redirect_of(&first);
    let (r2, _) = redirect_of(&retry);
    assert_ne!(r1, r2);
    let stop_retry = retry.canceller();
    let (a, b) = (s.clone(), s.clone());
    let first_done = tokio::spawn(async move { a.finish_login(first).await });
    let retry_done = tokio::spawn(async move { b.finish_login(retry).await });
    let r = reqwest::get(format!("{r1}?code=code-1&state={s1}"))
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    assert!(first_done.await.unwrap().is_ok());
    // The caller stops the other attempt once one signed in.
    stop_retry.cancel();
    let e = retry_done.await.unwrap().unwrap_err();
    assert!(e.to_string().starts_with(cua_auth::LOGIN_STOPPED), "{e}");
    assert!(s.credentials().unwrap().is_some());
}

#[cfg(target_os = "windows")]
#[tokio::test]
async fn windows_dpapi_browser_login_persists_across_reopen_refresh_and_logout() {
    let st = Arc::new(Mutex::new(State {
        pkce_ok: true,
        ..Default::default()
    }));
    let url = issuer(st.clone()).await;
    let d = tempfile::tempdir().unwrap();
    let dpapi_dir = d.path().join("dpapi");

    let s = Arc::new(Session::new(
        Oidc::new(&url, "cua-cli"),
        Store::Dpapi(dpapi_dir.clone()),
    ));
    let p = s.begin_login(Flow::Browser).await.unwrap();
    let (redirect, state) = redirect_of(&p);
    let s2 = s.clone();
    let done = tokio::spawn(async move { s2.finish_login(p).await });
    let r = reqwest::get(format!("{redirect}?code=code-1&state={state}"))
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    let page = r.text().await.unwrap();
    assert!(page.contains("You're signed in"), "{page}");
    let id = done.await.unwrap().unwrap();
    assert_eq!(id.email.as_deref(), Some("t@example.com"));

    // Close and reopen: a brand-new Session reads the DPAPI-protected session.
    let reopened = Session::new(Oidc::new(&url, "cua-cli"), Store::Dpapi(dpapi_dir.clone()));
    assert_eq!(
        reopened.identity().and_then(|i| i.email).as_deref(),
        Some("t@example.com")
    );
    // Forced refresh rotates and persists the new refresh token via DPAPI.
    reopened.access_token(true).await.unwrap();
    let rotated = Store::Dpapi(dpapi_dir.clone()).load().unwrap().unwrap();
    assert_eq!(rotated.refresh_token.as_deref(), Some("rt-1"));
    assert!(!d.path().join("credentials.json").exists());

    // Logout revokes and deletes the DPAPI blob.
    assert_eq!(reopened.logout().await.unwrap(), (true, true));
    assert_eq!(
        reopened.access_token(false).await.unwrap_err(),
        cua_auth::Error::NotLoggedIn
    );
}
