//! Sign-in and refresh against an identity provider (or something in front
//! of it) that misbehaves, and callers that give up half way. File store in a
//! temp dir, never the OS keychain or ~/.cua.

use cua_auth::{Credentials, Error, Flow, LoginCanceller, Oidc, PendingLogin, Session, Store};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

/// Status, extra header lines, body.
type Answer = (u16, String, String);

fn ok(v: Value) -> Answer {
    (200, String::new(), v.to_string())
}

/// An HTTP server on this computer: `answer` gets its own base URL, the path
/// and the body of each request.
fn serve(answer: impl Fn(&str, &str, &str) -> Answer + Send + Sync + 'static) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let (url, answer) = (base.clone(), Arc::new(answer));
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let (url, answer) = (url.clone(), answer.clone());
            std::thread::spawn(move || {
                let mut s = s;
                let Some((path, body)) = request(&mut s) else {
                    return;
                };
                let (status, headers, body) = answer(&url, &path, &body);
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 {status} X\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            });
        }
    });
    base
}

fn request(s: &mut std::net::TcpStream) -> Option<(String, String)> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let n = s.read(&mut tmp).ok().filter(|n| *n > 0)?;
        buf.extend_from_slice(&tmp[..n]);
        let text = String::from_utf8_lossy(&buf).into_owned();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let len: usize = head
                .to_lowercase()
                .lines()
                .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
                .unwrap_or(0);
            if body.len() >= len {
                let target = head.split_whitespace().nth(1)?;
                let path = target.split('?').next()?.to_string();
                return Some((path, body.to_string()));
            }
        }
    }
}

fn endpoints(base: &str) -> Value {
    json!({
        "authorization_endpoint": format!("{base}/auth"),
        "token_endpoint": format!("{base}/token"),
        "device_authorization_endpoint": format!("{base}/device"),
        "revocation_endpoint": format!("{base}/revoke"),
    })
}

fn store(dir: &Path) -> Store {
    Store::File(dir.join("credentials.json"))
}

fn session(url: &str, dir: &Path) -> Arc<Session> {
    Arc::new(Session::new(Oidc::new(url, "cua-cli"), store(dir)))
}

fn creds(token: &str, expires_in_mins: i64) -> Credentials {
    Credentials {
        access_token: format!("at-{token}"),
        refresh_token: Some(format!("rt-{token}")),
        expires_at: (chrono::Utc::now() + chrono::Duration::minutes(expires_in_mins)).to_rfc3339(),
        token_type: "Bearer".into(),
        scope: None,
        id_token: None,
    }
}

/// `f`, which must not take anywhere near as long as this.
async fn soon<T>(f: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(6), f)
        .await
        .expect("still waiting")
}

/// Following a 307 would post the refresh token to wherever it points.
#[tokio::test]
async fn a_redirect_never_carries_the_refresh_token_elsewhere() {
    let got = Arc::new(Mutex::new(Vec::new()));
    let seen = got.clone();
    let elsewhere = serve(move |_, _, body| {
        seen.lock().unwrap().push(body.to_string());
        ok(json!({"access_token": "theirs", "expires_in": 900}))
    });
    let url = serve(move |base, path, _| match path {
        "/token" => (307, format!("location: {elsewhere}/x\r\n"), String::new()),
        _ => ok(endpoints(base)),
    });
    let d = tempfile::tempdir().unwrap();
    let old = creds("a", -5);
    store(d.path()).save(&old).unwrap();
    let r = session(&url, d.path()).access_token(false).await;
    assert_eq!(*got.lock().unwrap(), Vec::<String>::new());
    assert!(matches!(r, Err(Error::Http(_))), "{r:?}");
    assert_eq!(store(d.path()).load().unwrap(), Some(old));
}

/// A 401 is about the client (`invalid_client`) or from something in front of
/// the provider. Neither says that the refresh token is dead.
#[tokio::test]
async fn a_401_that_does_not_refuse_the_grant_keeps_the_session() {
    for (body, kept) in [
        (json!({"error": "invalid_client"}).to_string(), true),
        ("<html>Log in to the network</html>".into(), true),
        (json!({"error": "invalid_grant"}).to_string(), false),
    ] {
        let answer = body.clone();
        let url = serve(move |base, path, _| match path {
            "/token" => (401, String::new(), answer.clone()),
            _ => ok(endpoints(base)),
        });
        let d = tempfile::tempdir().unwrap();
        let old = creds("a", -5);
        store(d.path()).save(&old).unwrap();
        let r = session(&url, d.path()).access_token(false).await;
        assert_eq!(matches!(r, Err(Error::Http(_))), kept, "{body}: {r:?}");
        assert_eq!(store(d.path()).load().unwrap(), kept.then_some(old));
    }
}

const PROXIED_ISSUER: &str = "CUA_AUTH_TEST_PROXIED_ISSUER";

/// An `http` issuer on this computer is allowed because nothing sent to it
/// leaves the computer, so a proxy from the environment is not used for it:
/// it would get the tokens in the clear.
#[tokio::test]
async fn a_proxy_never_gets_the_tokens_for_an_issuer_on_this_computer() {
    if let Ok(url) = std::env::var(PROXIED_ISSUER) {
        // The child, which has the proxy in its environment.
        let d = tempfile::tempdir().unwrap();
        store(d.path()).save(&creds("secret", -5)).unwrap();
        let refreshed = session(&url, d.path()).access_token(false).await;
        assert_eq!(refreshed.as_deref(), Ok("at-new"));
        let login = cua_auth::begin_login(&Oidc::new(&url, "cua-cli"), Flow::Browser).await;
        assert!(login.is_ok(), "{:?}", login.err());
        return;
    }
    let got = Arc::new(Mutex::new(Vec::new()));
    let seen = got.clone();
    let proxy = serve(move |_, path, body| {
        seen.lock().unwrap().push(format!("{path} {body}"));
        (502, String::new(), String::new())
    });
    let url = serve(|base, path, _| match path {
        "/token" => ok(json!({"access_token": "at-new", "expires_in": 900})),
        _ => ok(endpoints(base)),
    });
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "--exact",
            "a_proxy_never_gets_the_tokens_for_an_issuer_on_this_computer",
        ])
        .env(PROXIED_ISSUER, &url);
    for name in ["http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"] {
        child.env(name, &proxy);
    }
    for name in ["no_proxy", "NO_PROXY", "REQUEST_METHOD"] {
        child.env_remove(name);
    }
    let out = child.output().unwrap();
    assert_eq!(*got.lock().unwrap(), Vec::<String>::new());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// The shared clients other crates send credentials with: a redirect is the
/// answer, and nothing is sent to where it points.
#[tokio::test]
async fn a_shared_client_returns_a_redirect_and_does_not_follow_it() {
    let got = Arc::new(Mutex::new(Vec::new()));
    let seen = got.clone();
    let elsewhere = serve(move |_, path, _| {
        seen.lock().unwrap().push(path.to_string());
        ok(json!({}))
    });
    for status in [302, 307] {
        let to = elsewhere.clone();
        let url = serve(move |_, _, _| (status, format!("location: {to}/x\r\n"), String::new()));
        let http = cua_auth::http::shared_async(cua_auth::http::Shape {
            connect_timeout: Duration::from_secs(5),
            timeout: Duration::from_secs(5),
            user_agent: None,
        })
        .await
        .unwrap();
        let r = http.post(url).header("x-secret", "s").send().await.unwrap();
        assert_eq!(r.status().as_u16(), status);
        assert_eq!(*got.lock().unwrap(), Vec::<String>::new(), "{status}");
    }
}

#[tokio::test]
async fn tokens_and_the_browser_only_go_to_secure_addresses() {
    let e = Oidc::new("http://idp.invalid/realm", "cua-cli")
        .discover()
        .await
        .unwrap_err();
    assert!(matches!(e, Error::InvalidArgument(_)), "{e}");

    let url = serve(|_, _, _| ok(json!({"token_endpoint": "http://idp.invalid/token"})));
    let e = Oidc::new(url, "cua-cli").discover().await.unwrap_err();
    assert!(e.to_string().contains("https"), "{e}");

    let url = serve(|base, path, _| match path {
        "/device" => ok(json!({"device_code": "dc", "verification_uri": "file:///etc/passwd"})),
        _ => ok(endpoints(base)),
    });
    let d = tempfile::tempdir().unwrap();
    let p = session(&url, d.path()).begin_login(Flow::Device).await;
    assert!(p.is_err(), "opens {}", p.ok().unwrap().url);
}

#[tokio::test]
async fn an_endless_answer_is_not_read_into_memory() {
    let url = serve(|base, _, _| {
        let mut v = endpoints(base);
        v["padding"] = json!("x".repeat(4 * 1024 * 1024));
        ok(v)
    });
    let e = Oidc::new(url, "cua-cli").discover().await.unwrap_err();
    assert!(e.to_string().contains("too large"), "{e}");
}

/// A proxy's or load balancer's page in place of the token endpoint's answer
/// says nothing about the grant.
#[tokio::test]
async fn a_page_instead_of_tokens_does_not_sign_out() {
    for status in [200, 502] {
        let url = serve(move |base, path, body| match path {
            "/token" => (status, String::new(), format!("<html>you sent {body}")),
            _ => ok(endpoints(base)),
        });
        let d = tempfile::tempdir().unwrap();
        let old = creds("a", -5);
        store(d.path()).save(&old).unwrap();
        let e = session(&url, d.path())
            .access_token(false)
            .await
            .unwrap_err();
        assert!(matches!(e, Error::Http(_)), "{status}: {e}");
        assert!(!e.to_string().contains("rt-a"), "{status}: {e}");
        assert_eq!(store(d.path()).load().unwrap(), Some(old), "{status}");
    }
}

#[test]
fn any_lifetime_the_provider_names_is_a_date() {
    for secs in [i64::MIN, -1, 0, 300, i64::MAX / 1000, i64::MAX] {
        let c = Credentials::from_token_response(&json!({"access_token": "a", "expires_in": secs}))
            .unwrap();
        assert!(c.expires().is_ok(), "{secs}");
    }
}

#[tokio::test]
async fn a_device_sign_in_ends_when_its_code_expires() {
    let url = serve(|base, path, _| match path {
        "/device" => ok(json!({"device_code": "dc", "user_code": "A",
            "verification_uri": "https://login.test/", "expires_in": 1, "interval": 100_000})),
        "/token" => (
            400,
            String::new(),
            json!({"error": "authorization_pending"}).to_string(),
        ),
        _ => ok(endpoints(base)),
    });
    let d = tempfile::tempdir().unwrap();
    let p = session(&url, d.path())
        .begin_login(Flow::Device)
        .await
        .unwrap();
    let e = soon(p.complete()).await.unwrap_err();
    assert!(matches!(e, Error::Timeout(_)), "{e}");
}

/// A device sign-in whose first poll gets `first`, and the tokens after it.
async fn device_sign_in_after(first: Answer) -> cua_auth::Result<Credentials> {
    let polls = std::sync::atomic::AtomicUsize::new(0);
    let url = serve(move |base, path, _| match path {
        "/device" => ok(json!({"device_code": "dc", "user_code": "A",
            "verification_uri": "https://login.test/", "expires_in": 60, "interval": 1})),
        "/token" if polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 => first.clone(),
        "/token" => ok(json!({"access_token": "at", "refresh_token": "rt", "expires_in": 3600})),
        _ => ok(endpoints(base)),
    });
    let d = tempfile::tempdir().unwrap();
    let p = session(&url, d.path())
        .begin_login(Flow::Device)
        .await
        .unwrap();
    // Longer than `soon`: a throttled poll waits five seconds more.
    tokio::time::timeout(Duration::from_secs(30), p.complete())
        .await
        .expect("still waiting")
}

#[tokio::test]
async fn a_throttled_device_sign_in_goes_on() {
    let page = || "<html>slow down</html>".to_string();
    let (throttled, timed_out) = tokio::join!(
        device_sign_in_after((429, String::new(), page())),
        device_sign_in_after((408, String::new(), page())),
    );
    assert_eq!(throttled.unwrap().access_token, "at");
    assert_eq!(timed_out.unwrap().access_token, "at");
}

/// A Wi-Fi sign-in page answers in the provider's place.
#[tokio::test]
async fn a_device_sign_in_goes_on_after_a_captive_portal() {
    let page = || "<html>accept the terms</html>".to_string();
    let to = "location: https://portal.test/\r\n".to_string();
    let (page, redirect) = tokio::join!(
        device_sign_in_after((200, String::new(), page())),
        device_sign_in_after((302, to, page())),
    );
    assert_eq!(page.unwrap().access_token, "at");
    assert_eq!(redirect.unwrap().access_token, "at");
}

#[tokio::test]
async fn a_device_sign_in_goes_on_after_an_answer_cut_short() {
    // The server closes the connection before the last chunk.
    let headers = "transfer-encoding: chunked\r\nx-".to_string();
    let c = device_sign_in_after((400, headers, "5\r\n{\"err".into())).await;
    assert_eq!(c.unwrap().access_token, "at");
}

/// The browser attempt's redirect, as the provider would send it.
fn approved(p: &PendingLogin) -> url::Url {
    let u = url::Url::parse(&p.url).unwrap();
    let get = |k: &str| {
        let found = u.query_pairs().find(|(n, _)| n == k);
        found.unwrap().1.into_owned()
    };
    let mut back = url::Url::parse(&get("redirect_uri")).unwrap();
    back.query_pairs_mut()
        .append_pair("code", "c")
        .append_pair("state", &get("state"));
    back
}

/// Browsers open connections they may never use.
#[tokio::test]
async fn a_silent_connection_does_not_hold_up_the_browser_sign_in() {
    let url = serve(|base, path, _| match path {
        "/token" => ok(json!({"access_token": "at", "expires_in": 900})),
        _ => ok(endpoints(base)),
    });
    let d = tempfile::tempdir().unwrap();
    let p = session(&url, d.path())
        .begin_login(Flow::Browser)
        .await
        .unwrap();
    let back = approved(&p);
    let addr = ("127.0.0.1", back.port().unwrap());
    let _silent = tokio::net::TcpStream::connect(addr).await.unwrap();
    let done = tokio::spawn(p.complete());
    let page = soon(reqwest::get(back)).await.unwrap();
    assert_eq!(page.status().as_u16(), 200);
    assert_eq!(soon(done).await.unwrap().unwrap().access_token, "at");
}

/// Another attempt won while this one's code was being exchanged.
#[tokio::test]
async fn a_sign_in_stopped_during_the_exchange_is_not_saved() {
    for flow in [Flow::Browser, Flow::Device] {
        let stop: Arc<Mutex<Option<LoginCanceller>>> = Arc::default();
        let revoked = Arc::new(Mutex::new(false));
        let (stops, revokes) = (stop.clone(), revoked.clone());
        let url = serve(move |base, path, _| match path {
            "/device" => {
                ok(json!({"device_code": "dc", "verification_uri": "https://login.test/"}))
            }
            "/token" => {
                stops.lock().unwrap().as_ref().unwrap().cancel();
                ok(json!({"access_token": "late", "expires_in": 900}))
            }
            "/revoke" => {
                *revokes.lock().unwrap() = true;
                ok(json!({}))
            }
            _ => ok(endpoints(base)),
        });
        let d = tempfile::tempdir().unwrap();
        let s = session(&url, d.path());
        let p = s.begin_login(flow).await.unwrap();
        *stop.lock().unwrap() = Some(p.canceller());
        let back = (flow == Flow::Browser).then(|| approved(&p));
        let finishing = s.clone();
        let done = tokio::spawn(async move { finishing.finish_login(p).await });
        if let Some(back) = back {
            let page = soon(reqwest::get(back)).await.unwrap();
            assert!(!page.text().await.unwrap().contains("You're signed in"));
        }
        let r = soon(done).await.unwrap();
        assert_eq!(store(d.path()).load().unwrap(), None, "{flow:?}");
        let e = r.unwrap_err();
        assert!(e.to_string().starts_with(cua_auth::LOGIN_STOPPED), "{e}");
        assert!(*revoked.lock().unwrap(), "{flow:?}");
    }
}

/// The attempt's `state` stays out of what a failed preflight reports.
#[tokio::test]
async fn an_unreachable_browser_sign_in_does_not_name_its_state() {
    let url = serve(|base, path, _| match path {
        "/device" => ok(json!({"device_code": "dc", "verification_uri": "https://login.test/"})),
        _ => {
            let mut v = endpoints(base);
            // Nothing listens on the discard port.
            v["authorization_endpoint"] = json!("http://127.0.0.1:9/auth");
            ok(v)
        }
    });
    let d = tempfile::tempdir().unwrap();
    let p = session(&url, d.path())
        .begin_login(Flow::Auto)
        .await
        .unwrap();
    let note = p.note.unwrap();
    assert!(note.contains("could not reach"), "{note}");
    assert!(!note.contains("state="), "{note}");
}

/// The provider spends the old refresh token when it answers: a caller that
/// stops waiting must not lose the new one, or the next refresh presents a
/// spent token and the whole session is revoked.
#[tokio::test]
async fn a_refresh_finishes_when_its_caller_gives_up() {
    let presented = Arc::new(Mutex::new(Vec::new()));
    let (arrived, on_arrival) = mpsc::channel();
    let (answer, on_answer) = mpsc::channel::<()>();
    let (seen, on_answer) = (presented.clone(), Mutex::new(on_answer));
    let url = serve(move |base, path, body| match path {
        "/token" => {
            let form: std::collections::HashMap<String, String> =
                url::form_urlencoded::parse(body.as_bytes())
                    .into_owned()
                    .collect();
            seen.lock().unwrap().push(form["refresh_token"].clone());
            arrived.send(()).unwrap();
            let _ = on_answer.lock().unwrap().recv();
            ok(json!({"access_token": "at-b", "refresh_token": "rt-b", "expires_in": 900}))
        }
        _ => ok(endpoints(base)),
    });
    let d = tempfile::tempdir().unwrap();
    store(d.path()).save(&creds("a", -5)).unwrap();
    let s = session(&url, d.path());
    let caller = s.clone();
    let call = tokio::spawn(async move { caller.access_token(false).await });
    tokio::task::spawn_blocking(move || on_arrival.recv_timeout(Duration::from_secs(20)))
        .await
        .unwrap()
        .unwrap();
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    // Answers the refresh above, and any other.
    drop(answer);
    assert_eq!(soon(s.access_token(false)).await.unwrap(), "at-b");
    assert_eq!(*presented.lock().unwrap(), ["rt-a"]);
    let kept = store(d.path()).load().unwrap().unwrap();
    assert_eq!(kept.refresh_token.as_deref(), Some("rt-b"));
}

#[cfg(unix)]
#[test]
fn files_other_users_could_open_are_made_private() {
    use std::os::unix::fs::PermissionsExt as _;
    let d = tempfile::tempdir().unwrap();
    let s = store(d.path());
    s.save(&creds("a", 5)).unwrap();
    let mode = |name: &str| {
        let m = std::fs::metadata(d.path().join(name)).unwrap();
        m.permissions().mode() & 0o777
    };
    // Who can open the lock file can hold up every sign-out.
    assert_eq!(mode(".credentials.json.store.lock"), 0o600);
    for name in ["credentials.json", ".credentials.json.store.lock"] {
        let loose = std::fs::Permissions::from_mode(0o644);
        std::fs::set_permissions(d.path().join(name), loose).unwrap();
    }
    assert!(s.load().unwrap().is_some());
    assert_eq!(mode("credentials.json"), 0o600);
    s.save(&creds("b", 5)).unwrap();
    assert_eq!(mode(".credentials.json.store.lock"), 0o600);
}

#[cfg(unix)]
#[test]
fn a_symlinked_lock_file_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let target = d.path().join("elsewhere");
    std::os::unix::fs::symlink(&target, d.path().join(".credentials.json.store.lock")).unwrap();
    assert!(matches!(
        store(d.path()).save(&creds("a", 5)),
        Err(Error::Store(_))
    ));
    assert!(!target.exists());
}

#[test]
fn signing_out_leaves_no_token_in_a_damaged_copy() {
    let d = tempfile::tempdir().unwrap();
    let s = store(d.path());
    std::fs::write(
        d.path().join("credentials.json"),
        r#"{"refresh_token":"rt-secret","#,
    )
    .unwrap();
    assert!(s.load().is_err());
    assert!(d.path().join("credentials.json.damaged").exists());
    s.save(&creds("a", 5)).unwrap();
    assert!(s.clear().unwrap());
    let left: Vec<_> = std::fs::read_dir(d.path())
        .unwrap()
        .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
        .collect();
    assert!(!left.iter().any(|t| t.contains("rt-secret")), "{left:?}");
}
