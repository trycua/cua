//! Registry credentials reach the one registry they are for. Two loopback
//! registries on their own ports: `home`, which wants Basic auth, and
//! `away`, which asks for credentials too and records what it is sent.
//! Hermetic; its own test binary, since it sets env vars.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use base64::Engine;
use cua_image::digest::sha256_bytes;
use cua_image::resolve::{Backend, VARIANTS_ANNOTATION, resolve_with, resolve_with_credentials};
use cua_image::{ImageError, RegistryClient, RegistryCredentials, auth};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// The env vars below are process-wide: one test at a time.
static ENV: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";

enum Reply {
    Doc(&'static str, Vec<u8>),
    Redirect(String),
}

/// `(path, Authorization header)` of every request.
type Seen = Arc<Mutex<Vec<(String, Option<String>)>>>;

struct Registry {
    host: String,
    replies: Arc<Mutex<HashMap<String, Reply>>>,
    seen: Seen,
    server: tokio::task::JoinHandle<()>,
}

impl Registry {
    async fn start() -> Self {
        Self::start_with_challenge("Basic realm=\"r\"").await
    }

    async fn start_with_challenge(challenge: impl Into<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("127.0.0.1:{}", listener.local_addr().unwrap().port());
        let replies: Arc<Mutex<HashMap<String, Reply>>> = Arc::default();
        let seen: Seen = Arc::default();
        let want = basic("bot", "s3cret");
        let challenge = challenge.into();
        let (docs, log) = (replies.clone(), seen.clone());
        let server = tokio::spawn(async move {
            // Bounded: the test aborts this task; one request per connection.
            for _ in 0..200 {
                let Ok((mut s, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0u8; 16 << 10];
                let mut n = 0;
                while n < buf.len() && !buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut buf[n..]).await {
                        Ok(k) if k > 0 => n += k,
                        _ => break,
                    }
                }
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req.split_whitespace().nth(1).unwrap_or("").to_string();
                let sent = req.lines().find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("authorization")
                        .then(|| v.trim().to_string())
                });
                log.lock().unwrap().push((path.clone(), sent.clone()));
                let (head, body) = if sent.as_deref() != Some(want.as_str()) {
                    (
                        format!("401 Unauthorized\r\nWWW-Authenticate: {challenge}"),
                        br#"{"errors":[{"code":"UNAUTHORIZED","message":"auth required"}]}"#
                            .to_vec(),
                    )
                } else {
                    match docs.lock().unwrap().get(&path) {
                        Some(Reply::Doc(kind, body)) => (
                            format!(
                                "200 OK\r\nContent-Type: {kind}\r\nDocker-Content-Digest: {}",
                                sha256_bytes(body)
                            ),
                            body.clone(),
                        ),
                        Some(Reply::Redirect(to)) => (
                            format!("307 Temporary Redirect\r\nLocation: {to}"),
                            Vec::new(),
                        ),
                        None => (
                            "404 Not Found".to_string(),
                            br#"{"errors":[{"code":"MANIFEST_UNKNOWN","message":"unknown"}]}"#
                                .to_vec(),
                        ),
                    }
                };
                let head = format!(
                    "HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(head.as_bytes()).await;
                let _ = s.write_all(&body).await;
            }
        });
        Self {
            host,
            replies,
            seen,
            server,
        }
    }

    /// Serves a rootfs image at `repo:1`.
    fn image(&self, repo: &str, annotations: serde_json::Value) {
        let config = serde_json::to_vec(
            &json!({"os": "linux", "architecture": "amd64", "config": {"Cmd": ["sh"]}}),
        )
        .unwrap();
        let digest = sha256_bytes(&config);
        let manifest = serde_json::to_vec(&json!({
            "schemaVersion": 2, "mediaType": MANIFEST, "layers": [], "annotations": annotations,
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": digest, "size": config.len()},
        }))
        .unwrap();
        let mut replies = self.replies.lock().unwrap();
        replies.insert(
            format!("/v2/{repo}/blobs/{digest}"),
            Reply::Doc("application/octet-stream", config),
        );
        replies.insert(
            format!("/v2/{repo}/manifests/1"),
            Reply::Doc(MANIFEST, manifest),
        );
    }

    fn requests(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    /// The Authorization headers this registry was sent.
    fn credentials(&self) -> Vec<String> {
        let seen = self.seen.lock().unwrap();
        seen.iter().filter_map(|(_, a)| a.clone()).collect()
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn basic(user: &str, password: &str) -> String {
    let pair = format!("{user}:{password}");
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(pair)
    )
}

/// `CUA_REGISTRY_USERNAME`/`PASSWORD` (when `login`) for `host`, and no
/// other source of credentials. Keep the directory while the test runs.
fn env(login: bool, host: Option<&str>, plain_http: &[&Registry]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let hosts: Vec<&str> = plain_http.iter().map(|r| r.host.as_str()).collect();
    unsafe {
        std::env::set_var("DOCKER_CONFIG", dir.path());
        std::env::set_var("CUA_REGISTRY_CRED_HELPERS", "0");
        std::env::set_var("CUA_INSECURE_REGISTRIES", hosts.join(","));
        for k in [
            "GITHUB_TOKEN",
            "CUA_REGISTRY_MIRRORS",
            "CUA_REGISTRY_USERNAME",
            "CUA_REGISTRY_PASSWORD",
            "CUA_REGISTRY_HOST",
        ] {
            std::env::remove_var(k);
        }
        if login {
            std::env::set_var("CUA_REGISTRY_USERNAME", "bot");
            std::env::set_var("CUA_REGISTRY_PASSWORD", "s3cret");
        }
        if let Some(h) = host {
            std::env::set_var("CUA_REGISTRY_HOST", h);
        }
    }
    dir
}

#[tokio::test]
async fn without_a_host_no_other_registry_gets_the_env_credentials() {
    let _guard = ENV.lock().await;
    let away = Registry::start().await;
    away.image("team/app", json!({}));
    for host in [None, Some("")] {
        let _env = env(true, host, &[&away]);
        let e = RegistryClient::default()
            .manifest(&format!("{}/team/app:1", away.host))
            .await
            .unwrap_err();
        assert!(matches!(e, ImageError::Unauthorized(_)), "{e:?}");
        let (_, source) = auth::resolve("evil.example").await;
        assert_eq!(source, auth::AuthSource::Anonymous);
        let (_, source) = auth::resolve("ghcr.io").await;
        assert_eq!(source, auth::AuthSource::Env);
    }
    assert!(away.requests() > 0);
    assert_eq!(away.credentials(), Vec::<String>::new());
}

#[tokio::test]
async fn the_configured_host_and_port_get_the_env_credentials() {
    let _guard = ENV.lock().await;
    let (home, away) = (Registry::start().await, Registry::start().await);
    home.image("team/app", json!({}));
    away.image("team/app", json!({}));
    let _env = env(true, Some(&home.host), &[&home, &away]);
    let client = RegistryClient::default();
    client
        .manifest(&format!("{}/team/app:1", home.host))
        .await
        .unwrap();
    assert!(home.credentials().contains(&basic("bot", "s3cret")));
    // The same address on another port is another registry.
    client
        .manifest(&format!("{}/team/app:1", away.host))
        .await
        .unwrap_err();
    assert!(away.requests() > 0);
    assert_eq!(away.credentials(), Vec::<String>::new());
}

#[tokio::test]
async fn a_variant_link_to_another_registry_is_never_contacted() {
    let _guard = ENV.lock().await;
    let (home, away) = (Registry::start().await, Registry::start().await);
    let link = json!({"containerdisk": format!("{}/x/disk:1", away.host)}).to_string();
    home.image("team/app", json!({VARIANTS_ANNOTATION: link}));
    let image = format!("{}/team/app:1", home.host);

    let _env = env(true, Some(&home.host), &[&home, &away]);
    let e = resolve_with(&RegistryClient::default(), &image, Backend::Vm, "amd64")
        .await
        .unwrap_err();
    assert!(matches!(e, ImageError::UnsupportedVariant { .. }), "{e:?}");

    // Credentials given for the image, naming no registry: bound to its own.
    let _env = env(false, None, &[&home, &away]);
    let creds = RegistryCredentials::new("bot", "s3cret");
    let e = resolve_with_credentials(&image, Backend::Vm, "amd64", Some(&creds))
        .await
        .unwrap_err();
    assert!(matches!(e, ImageError::UnsupportedVariant { .. }), "{e:?}");
    assert_eq!(away.requests(), 0);
}

#[tokio::test]
async fn credentials_given_for_an_image_do_not_follow_the_client_elsewhere() {
    let _guard = ENV.lock().await;
    let (home, away) = (Registry::start().await, Registry::start().await);
    home.image("team/app", json!({}));
    let _env = env(false, None, &[&home, &away]);
    let image = format!("{}/team/app:1", home.host);
    let creds = RegistryCredentials::new("bot", "s3cret");
    let client = RegistryClient::with_credentials(&creds, &image);
    client.manifest(&image).await.unwrap();
    client
        .manifest(&format!("{}/team/app:1", away.host))
        .await
        .unwrap_err();
    assert!(away.requests() > 0);
    assert_eq!(away.credentials(), Vec::<String>::new());
}

#[tokio::test]
async fn a_redirect_to_another_host_drops_the_credentials() {
    let _guard = ENV.lock().await;
    let (home, away) = (Registry::start().await, Registry::start().await);
    home.replies.lock().unwrap().insert(
        "/v2/team/app/manifests/1".into(),
        Reply::Redirect(format!("http://{}/v2/team/app/manifests/1", away.host)),
    );
    let _env = env(true, Some(&home.host), &[&home, &away]);
    RegistryClient::default()
        .manifest(&format!("{}/team/app:1", home.host))
        .await
        .unwrap_err();
    assert!(home.credentials().contains(&basic("bot", "s3cret")));
    assert!(away.requests() > 0, "the redirect was followed");
    assert_eq!(away.credentials(), Vec::<String>::new());
}

#[tokio::test]
async fn a_bearer_challenge_on_another_registry_never_receives_basic_credentials() {
    let _guard = ENV.lock().await;
    let home = Registry::start().await;
    let realm = Registry::start().await;
    let challenge = format!(
        "Bearer realm=\"http://{}/token\",service=\"away\",scope=\"repository:team/app:pull\"",
        realm.host
    );
    let away = Registry::start_with_challenge(challenge).await;

    // Env credentials scoped to `home` (and default `ghcr.io` when unset).
    for host in [Some(home.host.as_str()), None] {
        let _env = env(true, host, &[&home, &away, &realm]);
        RegistryClient::default()
            .manifest(&format!("{}/team/app:1", away.host))
            .await
            .unwrap_err();
    }

    // Explicit credentials bound to `home`.
    let _env = env(false, None, &[&home, &away, &realm]);
    let creds = RegistryCredentials::new("bot", "s3cret");
    RegistryClient::with_credentials(&creds, &format!("{}/team/app:1", home.host))
        .manifest(&format!("{}/team/app:1", away.host))
        .await
        .unwrap_err();

    assert!(away.requests() > 0, "the registry was contacted");
    assert_eq!(away.credentials(), Vec::<String>::new());
    assert!(realm.requests() > 0, "the bearer realm was contacted");
    assert_eq!(realm.credentials(), Vec::<String>::new());
}

#[tokio::test]
async fn empty_github_token_is_ignored() {
    let _guard = ENV.lock().await;
    let _env = env(false, None, &[]);
    for tok in ["", "   "] {
        unsafe {
            std::env::set_var("GITHUB_TOKEN", tok);
        }
        let (_, source) = auth::resolve("ghcr.io").await;
        assert_eq!(source, auth::AuthSource::Anonymous, "{tok:?}");
    }
    unsafe {
        std::env::remove_var("GITHUB_TOKEN");
    }
}
