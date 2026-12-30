//! Sign-out and account switches against a refresh that is on the network,
//! and against a store that refuses to be read or changed. The issuer here
//! holds each refresh until the test lets it answer. File store in a temp
//! dir, never the OS keychain or ~/.cua.

use cua_auth::{Credentials, Error, Oidc, Session, Store};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Semaphore;

struct Issuer {
    url: String,
    /// One permit per refresh request that arrived.
    arrived: Arc<Semaphore>,
    /// One permit lets one refresh answer.
    answer: Arc<Semaphore>,
    /// Refuse refreshes as a dead grant.
    dead: Arc<Mutex<bool>>,
    /// The refresh tokens presented and the tokens revoked, in order.
    refreshed: Arc<Mutex<Vec<String>>>,
    revoked: Arc<Mutex<Vec<String>>>,
}

impl Issuer {
    async fn start() -> Self {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let me = Self {
            url: format!("http://{}", l.local_addr().unwrap()),
            arrived: Arc::new(Semaphore::new(0)),
            answer: Arc::new(Semaphore::new(0)),
            dead: Arc::default(),
            refreshed: Arc::default(),
            revoked: Arc::default(),
        };
        let (url, arrived, answer) = (me.url.clone(), me.arrived.clone(), me.answer.clone());
        let (dead, refreshed, revoked) =
            (me.dead.clone(), me.refreshed.clone(), me.revoked.clone());
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let (url, arrived, answer) = (url.clone(), arrived.clone(), answer.clone());
                let (dead, refreshed, revoked) = (dead.clone(), refreshed.clone(), revoked.clone());
                tokio::spawn(async move {
                    let Some((path, body)) = request(&mut s).await else {
                        return;
                    };
                    let form = |k: &str| {
                        url::form_urlencoded::parse(body.as_bytes())
                            .find(|(a, _)| a == k)
                            .map(|(_, v)| v.into_owned())
                            .unwrap_or_default()
                    };
                    let (status, v) = match path.as_str() {
                        "/token" => {
                            let from = form("refresh_token");
                            refreshed.lock().unwrap().push(from.clone());
                            arrived.add_permits(1);
                            answer.acquire().await.unwrap().forget();
                            if *dead.lock().unwrap() {
                                (400, serde_json::json!({"error": "invalid_grant"}))
                            } else {
                                (
                                    200,
                                    serde_json::json!({"access_token": format!("new-{from}"),
                                        "refresh_token": format!("next-{from}"), "expires_in": 900}),
                                )
                            }
                        }
                        "/revoke" => {
                            revoked.lock().unwrap().push(form("token"));
                            (200, serde_json::json!({}))
                        }
                        _ => (
                            200,
                            serde_json::json!({"token_endpoint": format!("{url}/token"),
                                "revocation_endpoint": format!("{url}/revoke")}),
                        ),
                    };
                    let text = v.to_string();
                    let _ = s
                        .write_all(
                            format!(
                                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
                                text.len()
                            )
                            .as_bytes(),
                        )
                        .await;
                });
            }
        });
        me
    }

    fn session(&self, dir: &Path) -> Arc<Session> {
        Arc::new(Session::new(Oidc::new(&self.url, "cua-cli"), store(dir)))
    }

    /// Waits until a refresh request is on the network.
    async fn refresh_started(&self) {
        within(self.arrived.acquire()).await.unwrap().forget();
    }

    fn revoked(&self) -> Vec<String> {
        self.revoked.lock().unwrap().clone()
    }
}

/// One request's path and body.
async fn request(s: &mut tokio::net::TcpStream) -> Option<(String, String)> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let n = s.read(&mut tmp).await.ok().filter(|n| *n > 0)?;
        buf.extend_from_slice(&tmp[..n]);
        let text = String::from_utf8_lossy(&buf).into_owned();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let len: usize = head
                .to_lowercase()
                .lines()
                .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
                .unwrap_or(0);
            if body.len() >= len {
                let path = head.split_whitespace().nth(1)?.to_string();
                return Some((path, body.to_string()));
            }
        }
    }
}

async fn within<T>(f: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(20), f)
        .await
        .expect("did not finish: it waits for the refresh on the network")
}

fn store(dir: &Path) -> Store {
    Store::File(dir.join("credentials.json"))
}

fn account(name: &str, expires_in_mins: i64) -> Credentials {
    Credentials {
        access_token: format!("at-{name}"),
        refresh_token: Some(format!("rt-{name}")),
        expires_at: (chrono::Utc::now() + chrono::Duration::minutes(expires_in_mins)).to_rfc3339(),
        token_type: "Bearer".into(),
        scope: None,
        id_token: None,
    }
}

/// Who signs out while `refresher` refreshes: the same session, or another
/// process's (its own `Session` on the same store).
async fn a_sign_out_stands(same_session: bool) {
    let issuer = Issuer::start().await;
    let d = tempfile::tempdir().unwrap();
    store(d.path()).save(&account("a", -5)).unwrap();
    let refresher = issuer.session(d.path());
    let other = if same_session {
        refresher.clone()
    } else {
        issuer.session(d.path())
    };
    let r = refresher.clone();
    let refresh = tokio::spawn(async move { r.access_token(false).await });
    issuer.refresh_started().await;
    // Done before the refresh is answered: it does not wait for it.
    assert_eq!(within(other.logout()).await.unwrap(), (true, true));
    assert_eq!(store(d.path()).load().unwrap(), None);
    issuer.answer.add_permits(1);
    assert_eq!(
        within(refresh).await.unwrap().unwrap_err(),
        Error::NotLoggedIn
    );
    assert_eq!(store(d.path()).load().unwrap(), None, "signed in again");
    assert!(!d.path().join(cua_auth::SESSION_MARKER).exists());
    assert_eq!(
        within(refresher.access_token(true)).await.unwrap_err(),
        Error::NotLoggedIn
    );
    assert!(refresher.identity().is_none());
    // The token issued to the dropped refresh does not stay valid.
    assert_eq!(issuer.revoked(), ["rt-a", "next-rt-a"]);
}

#[tokio::test]
async fn signing_out_during_a_refresh_stands() {
    a_sign_out_stands(true).await;
}

#[tokio::test]
async fn signing_out_in_another_process_during_a_refresh_stands() {
    a_sign_out_stands(false).await;
}

#[tokio::test]
async fn switching_account_during_a_refresh_stands() {
    for (same_session, dead) in [(true, false), (false, false), (true, true), (false, true)] {
        let issuer = Issuer::start().await;
        *issuer.dead.lock().unwrap() = dead;
        let d = tempfile::tempdir().unwrap();
        store(d.path()).save(&account("a", -5)).unwrap();
        let refresher = issuer.session(d.path());
        let other = if same_session {
            refresher.clone()
        } else {
            issuer.session(d.path())
        };
        let r = refresher.clone();
        let refresh = tokio::spawn(async move { r.access_token(false).await });
        issuer.refresh_started().await;
        let b = account("b", 60);
        within(other.install(b.clone())).await.unwrap();
        issuer.answer.add_permits(1);
        // The caller gets the account that is signed in now.
        assert_eq!(within(refresh).await.unwrap().unwrap(), "at-b");
        assert_eq!(store(d.path()).load().unwrap(), Some(b));
        for s in [&refresher, &other] {
            assert_eq!(within(s.access_token(false)).await.unwrap(), "at-b");
        }
        assert!(issuer.revoked().is_empty(), "account b is not touched");
    }
}

/// The new account's own token is due too: the caller tries again rather
/// than being told that its session is dead.
#[tokio::test]
async fn switching_to_an_account_that_needs_a_refresh_is_transient() {
    for dead in [false, true] {
        let issuer = Issuer::start().await;
        *issuer.dead.lock().unwrap() = dead;
        let d = tempfile::tempdir().unwrap();
        store(d.path()).save(&account("a", -5)).unwrap();
        let s = issuer.session(d.path());
        let r = s.clone();
        let refresh = tokio::spawn(async move { r.access_token(false).await });
        issuer.refresh_started().await;
        let b = account("b", -5);
        issuer.session(d.path()).install(b.clone()).await.unwrap();
        issuer.answer.add_permits(1);
        let e = within(refresh).await.unwrap().unwrap_err();
        assert!(matches!(e, Error::Http(_)), "{e}");
        assert_eq!(store(d.path()).load().unwrap(), Some(b));
        *issuer.dead.lock().unwrap() = false;
        issuer.answer.add_permits(1);
        assert_eq!(within(s.access_token(false)).await.unwrap(), "new-rt-b");
    }
}

/// Callers of one session that need a refresh at once share it.
#[tokio::test]
async fn concurrent_callers_refresh_once() {
    let issuer = Issuer::start().await;
    let d = tempfile::tempdir().unwrap();
    store(d.path()).save(&account("a", 60)).unwrap();
    let s = issuer.session(d.path());
    let calls: Vec<_> = (0..5)
        .map(|_| {
            let s = s.clone();
            tokio::spawn(async move { s.access_token(true).await })
        })
        .collect();
    issuer.refresh_started().await;
    // A caller that needs no refresh does not wait for this one.
    assert_eq!(within(s.access_token(false)).await.unwrap(), "at-a");
    issuer.answer.add_permits(5);
    for c in calls {
        assert_eq!(within(c).await.unwrap().unwrap(), "new-rt-a");
    }
    assert_eq!(*issuer.refreshed.lock().unwrap(), ["rt-a"]);
}

/// A store that is there but cannot be read or emptied.
#[tokio::test]
async fn logout_reports_a_store_that_fails() {
    let issuer = Issuer::start().await;
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir(d.path().join("credentials.json")).unwrap();
    let s = issuer.session(d.path());
    let e = s.logout().await.unwrap_err();
    assert!(matches!(e, Error::Store(_)), "{e}");
    assert!(issuer.revoked().is_empty());
    // An empty store is "not signed in", with no error.
    std::fs::remove_dir(d.path().join("credentials.json")).unwrap();
    assert_eq!(s.logout().await.unwrap(), (false, false));
}

#[cfg(unix)]
fn chmod(p: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Readable but not removable: the session stays whole, so the error is true
/// and signing out again finishes the job.
#[cfg(unix)]
#[tokio::test]
async fn logout_that_cannot_remove_the_session_fails_and_can_be_repeated() {
    let issuer = Issuer::start().await;
    let d = tempfile::tempdir().unwrap();
    let a = account("a", 60);
    let s = issuer.session(d.path());
    s.install(a.clone()).await.unwrap();
    chmod(d.path(), 0o500);
    let out = s.logout().await;
    let (stored, marked) = (
        store(d.path()).load(),
        d.path().join(cua_auth::SESSION_MARKER).exists(),
    );
    chmod(d.path(), 0o700);
    assert!(matches!(out, Err(Error::Store(_))), "{out:?}");
    assert_eq!(stored.unwrap(), Some(a));
    assert!(marked, "the session is still there");
    assert!(issuer.revoked().is_empty(), "a kept session is not revoked");
    assert_eq!(s.logout().await.unwrap(), (true, true));
    assert_eq!(store(d.path()).load().unwrap(), None);
}

/// Removable but not readable: signed out, and revoked when this process
/// still knows the session.
#[cfg(unix)]
#[tokio::test]
async fn logout_removes_a_session_it_cannot_read() {
    let issuer = Issuer::start().await;
    let d = tempfile::tempdir().unwrap();
    let s = issuer.session(d.path());
    for (by, revoked) in [(issuer.session(d.path()), false), (s.clone(), true)] {
        s.install(account("a", 60)).await.unwrap();
        chmod(&d.path().join("credentials.json"), 0o000);
        assert_eq!(by.logout().await.unwrap(), (true, revoked));
        assert_eq!(store(d.path()).load().unwrap(), None);
    }
    assert_eq!(issuer.revoked(), ["rt-a"]);
}

/// The Spaces app's former session file could not be moved in while the store
/// was unreadable. Signing out ends that session too.
#[cfg(unix)]
#[tokio::test]
async fn logout_leaves_no_former_session_to_come_back() {
    let issuer = Issuer::start().await;
    let d = tempfile::tempdir().unwrap();
    let s = issuer.session(d.path());
    s.install(account("a", 60)).await.unwrap();
    let former = d.path().join(cua_auth::LEGACY_SPACES_SESSION);
    std::fs::write(
        &former,
        r#"{"access_token":"at","refresh_token":"rt","expires_at":4102444800}"#,
    )
    .unwrap();
    chmod(&d.path().join("credentials.json"), 0o000);
    assert!(s.store().migrate_legacy(d.path()).is_err());
    assert!(former.exists(), "kept for the next try");
    assert!(s.logout().await.unwrap().0);
    assert!(!s.store().migrate_legacy(d.path()).unwrap());
    assert_eq!(store(d.path()).load().unwrap(), None, "signed in again");
}

/// An answer that leaves `scope` out did not change it.
#[tokio::test]
async fn a_refresh_keeps_the_scope_it_was_granted() {
    let issuer = Issuer::start().await;
    issuer.answer.add_permits(1);
    let d = tempfile::tempdir().unwrap();
    let granted = Credentials {
        scope: Some("openid offline_access".into()),
        ..account("a", -5)
    };
    store(d.path()).save(&granted).unwrap();
    let s = issuer.session(d.path());
    assert_eq!(s.access_token(false).await.unwrap(), "new-rt-a");
    assert_eq!(s.is_offline(), Some(true));
}

/// A refresh the store would not save is saved on a later call, unless the
/// session was signed out in the meantime.
#[cfg(unix)]
#[tokio::test]
async fn an_unsaved_refresh_is_saved_later_but_never_after_a_sign_out() {
    for signed_out in [false, true] {
        let issuer = Issuer::start().await;
        issuer.answer.add_permits(1);
        let d = tempfile::tempdir().unwrap();
        store(d.path()).save(&account("a", -5)).unwrap();
        // The lock files exist already, as after any earlier refresh.
        std::fs::write(d.path().join(".credentials.json.refresh.lock"), "").unwrap();
        let s = issuer.session(d.path());
        chmod(d.path(), 0o500);
        let got = within(s.access_token(false)).await;
        let stored = store(d.path()).load();
        chmod(d.path(), 0o700);
        assert_eq!(got.unwrap(), "new-rt-a");
        assert_eq!(stored.unwrap().unwrap().access_token, "at-a");
        if signed_out {
            assert!(issuer.session(d.path()).logout().await.unwrap().0);
            assert_eq!(s.access_token(false).await.unwrap_err(), Error::NotLoggedIn);
            assert_eq!(store(d.path()).load().unwrap(), None);
        } else {
            assert_eq!(s.access_token(false).await.unwrap(), "new-rt-a");
            let c = store(d.path()).load().unwrap().unwrap();
            assert_eq!(c.refresh_token.as_deref(), Some("next-rt-a"));
        }
    }
}

/// The keep-alive has nothing to refresh without a refresh token; it must not
/// sign the user out while the access token is still good.
#[tokio::test]
async fn the_keep_alive_leaves_a_session_without_a_refresh_token() {
    let issuer = Issuer::start().await;
    let d = tempfile::tempdir().unwrap();
    let mut only_access = account("a", 4);
    only_access.refresh_token = None;
    store(d.path()).save(&only_access).unwrap();
    let session = issuer.session(d.path());
    within(session.refresh_if_due(Duration::from_secs(300)))
        .await
        .unwrap();
    assert_eq!(store(d.path()).load().unwrap(), Some(only_access));
    assert_eq!(within(session.access_token(false)).await.unwrap(), "at-a");
}

/// Asking for a new token does not sign the user out either: the provider was
/// never asked, so it refused nothing.
#[tokio::test]
async fn a_forced_refresh_keeps_a_good_session_without_a_refresh_token() {
    let issuer = Issuer::start().await;
    let d = tempfile::tempdir().unwrap();
    let mut only_access = account("a", 30);
    only_access.refresh_token = None;
    store(d.path()).save(&only_access).unwrap();
    let session = issuer.session(d.path());
    let refused = within(session.access_token(true)).await.unwrap_err();
    assert!(matches!(refused, Error::Unauthenticated(_)), "{refused}");
    assert_eq!(store(d.path()).load().unwrap(), Some(only_access));
    assert_eq!(within(session.access_token(false)).await.unwrap(), "at-a");
}
