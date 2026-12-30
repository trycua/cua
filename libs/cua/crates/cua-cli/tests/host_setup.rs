//! Host-only sign-in through the real CLI, with loopback OIDC/relay servers.
//! Stop at a missing explicit driver, before any service can be installed.
mod common;
use common::*;
use serde_json::json;
use std::sync::{Arc, Mutex};

const ACCESS: &str = "ephemeral-account-access";
const REFRESH: &str = "ephemeral-account-refresh";

async fn issuer(refusal: Option<&'static str>) -> FakeHttp {
    FakeHttp::start(move |r| {
        let base = format!("http://{}", r.headers["host"]);
        match (r.method.as_str(), r.path.split('?').next().unwrap()) {
            ("GET", "/.well-known/openid-configuration") => (
                200,
                json!({
                    "authorization_endpoint": format!("{base}/authorize"),
                    "token_endpoint": format!("{base}/token"),
                    "device_authorization_endpoint": format!("{base}/device")
                }),
            ),
            // Auto really chooses PKCE: do not mask a regression with a
            // missing endpoint or a refused redirect preflight.
            ("GET", "/authorize") => (200, json!({})),
            ("POST", "/device") => (
                200,
                json!({
                    "device_code": "fixture-device-code", "user_code": "ABCD-EFGH",
                    "verification_uri": format!("{base}/verify"),
                    "expires_in": 60, "interval": 1
                }),
            ),
            ("POST", "/token") => {
                assert_eq!(
                    r.form("grant_type").as_deref(),
                    Some("urn:ietf:params:oauth:grant-type:device_code")
                );
                assert_eq!(
                    r.form("device_code").as_deref(),
                    Some("fixture-device-code")
                );
                match refusal {
                    Some(error) => (400, json!({"error": error})),
                    None => (
                        200,
                        json!({"access_token": ACCESS,
                        "refresh_token": REFRESH, "expires_in": 3600}),
                    ),
                }
            }
            _ => (404, json!({"error": "unexpected request"})),
        }
    })
    .await
}

fn home(issuer: &FakeHttp, relay: &FakeHttp) -> Home {
    let mut h = Home::new();
    h.set("CUA_OIDC_ISSUER", &issuer.url)
        .set("CUA_RELAY_URL", &relay.url)
        .set("CUA_OIDC_REDIRECT_PORT", "0")
        .set("CUA_OIDC_LOGIN_TIMEOUT_SECS", "1")
        .set("CUA_OIDC_POLL_UNIT_MS", "1");
    h
}

async fn setup(h: &Home, extra: &[&str]) -> Out {
    let missing = h.dir.path().join("missing-spacesd");
    let mut args = vec![
        "host",
        "setup",
        "--runner",
        "process",
        "--driver-bin",
        missing.to_str().unwrap(),
    ];
    args.extend_from_slice(extra);
    h.run(&args).await
}

fn no_account_state(h: &Home) {
    assert!(!h.cua_home().join("credentials.json").exists());
    let mut dirs = vec![h.dir.path().to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                let name = path.file_name().unwrap().to_string_lossy();
                assert!(
                    !name.contains("device") && !name.contains("session"),
                    "{path:?}"
                );
                let bytes = std::fs::read(&path).unwrap();
                let text = String::from_utf8_lossy(&bytes);
                assert!(
                    !text.contains(ACCESS) && !text.contains(REFRESH),
                    "{path:?}"
                );
            }
        }
    }
}

/// A first setup that registers and then fails (here: the driver is
/// missing) takes its registration off the relay again and keeps no
/// credentials, so the relay lists no offline ghost and `host status` is
/// right that nothing is set up; the retry registers the same computer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_sign_in_and_a_failed_setup_leave_no_credentials_or_relay_machine() {
    let oidc = issuer(None).await;
    let registered = Arc::new(Mutex::new(None::<String>));
    let state = registered.clone();
    let relay = FakeHttp::start(move |r| {
        let mut previous = state.lock().unwrap();
        match r.method.as_str() {
            "POST" => {
                assert_eq!(r.path, "/v1/machines");
                assert_eq!(r.headers["authorization"], format!("Bearer {ACCESS}"));
                // The failed attempt left no machine token to prove with.
                assert!(!r.headers.contains_key("x-cua-machine-authorization"));
                let body: serde_json::Value = serde_json::from_str(&r.body).unwrap();
                let id = body["id"].as_str().unwrap().to_string();
                if let Some(old) = previous.as_ref() {
                    assert_eq!(&id, old, "retry must not create a second identity");
                }
                *previous = Some(id.clone());
                (
                    200,
                    json!({"machine": {"id": id}, "machine_token": "machine-token-1"}),
                )
            }
            "DELETE" => {
                let id = previous.as_deref().expect("registered first");
                assert_eq!(
                    r.path.split('?').next().unwrap(),
                    format!("/v1/machines/{id}")
                );
                assert_eq!(r.headers["authorization"], "Bearer machine-token-1");
                (200, json!({}))
            }
            other => panic!("unexpected {other} {}", r.path),
        }
    })
    .await;
    let h = home(&oidc, &relay);
    for args in [vec!["--remote"], vec!["--remote", "--json"]] {
        let o = setup(&h, &args).await;
        assert_eq!(o.code, 2, "{o:?}");
        assert!(
            o.stdout.is_empty(),
            "errors stay on stderr even with --json: {o:?}"
        );
        assert!(o.stderr.contains("host setup failed at download:"), "{o:?}");
        assert!(o.stderr.contains("does not exist"), "{o:?}");
        assert!(o.stderr.contains(&format!("{}/verify", oidc.url)), "{o:?}");
        assert!(o.stderr.contains("ABCD-EFGH"), "{o:?}");
        assert!(
            !o.stderr.contains(ACCESS) && !o.stderr.contains(REFRESH),
            "{o:?}"
        );
        for file in ["machine-token", "host.json", "config.json"] {
            assert!(!h.cua_home().join("host").join(file).exists(), "{file}");
        }
        no_account_state(&h);
    }
    let methods: Vec<String> = relay.requests().iter().map(|r| r.method.clone()).collect();
    assert_eq!(methods, ["POST", "DELETE", "POST", "DELETE"]);
    let requests = oidc.requests();
    assert_eq!(requests.iter().filter(|r| r.path == "/device").count(), 2);
    assert_eq!(requests.iter().filter(|r| r.path == "/token").count(), 2);
    assert!(!requests.iter().any(|r| r.path.starts_with("/authorize")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_refusals_stop_at_token_without_registering() {
    for refusal in ["access_denied", "expired_token"] {
        let oidc = issuer(Some(refusal)).await;
        let relay = FakeHttp::start(|_| (500, json!({"error": "must not register"}))).await;
        let h = home(&oidc, &relay);
        let o = setup(&h, &["--remote", "--json"]).await;
        assert_eq!(o.code, 6, "{o:?}");
        assert!(o.stdout.is_empty(), "{o:?}");
        assert!(o.stderr.contains("host setup failed at token:"), "{o:?}");
        assert!(o.stderr.contains(refusal), "{o:?}");
        assert!(relay.requests().is_empty());
        no_account_state(&h);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_refuses_headless_sign_in_and_remote_reuses_an_existing_session() {
    let oidc = issuer(None).await;
    let relay = FakeHttp::start(|r| {
        assert_eq!(r.path, "/v1/machines");
        assert_eq!(r.headers["authorization"], "Bearer existing-account");
        (401, json!({"error": "fixture account refused"}))
    })
    .await;
    let h = home(&oidc, &relay);
    // No terminal on stdin: the browser sign-in is refused before it starts.
    let o = setup(&h, &[]).await;
    assert_eq!(o.code, 6, "{o:?}");
    assert!(o.stderr.contains("host setup failed at token:"), "{o:?}");
    assert!(o.stderr.contains("cua host setup --pair <code>"), "{o:?}");
    assert!(o.stderr.contains("cua host setup --remote"), "{o:?}");
    assert!(oidc.requests().is_empty());
    assert!(relay.requests().is_empty());
    no_account_state(&h);

    let path = h.cua_home().join("credentials.json");
    let credentials =
        json!({"access_token": "existing-account", "refresh_token": "existing-refresh",
        "expires_at": "2099-01-01T00:00:00+00:00", "token_type": "Bearer"})
        .to_string();
    std::fs::write(&path, &credentials).unwrap();
    let before = oidc.requests().len();
    let o = setup(&h, &["--remote"]).await;
    assert_eq!(o.code, 6, "{o:?}");
    assert!(o.stderr.contains("host setup failed at register:"), "{o:?}");
    assert!(o.stderr.contains("fixture account refused"), "{o:?}");
    assert_eq!(
        oidc.requests().len(),
        before,
        "stored session takes precedence"
    );
    assert_eq!(relay.requests().len(), 1);
    assert_eq!(std::fs::read_to_string(path).unwrap(), credentials);
}

#[tokio::test]
async fn remote_is_documented_and_conflicts_with_direct() {
    let h = Home::new();
    let help = h.run(&["host", "setup", "--help"]).await;
    help.ok();
    assert!(help.stdout.contains("--remote"), "{help:?}");
    let o = h
        .run(&["host", "setup", "--remote", "--direct", "127.0.0.1:3211"])
        .await;
    assert_eq!(o.code, 2, "{o:?}");
    assert!(o.stderr.contains("cannot be used with"), "{o:?}");
    assert!(
        o.stderr.contains("--direct") && o.stderr.contains("--remote"),
        "{o:?}"
    );
    assert!(!h.cua_home().join("host").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pair_never_signs_in_and_keeps_the_code_when_the_download_fails() {
    let oidc = issuer(None).await;
    let relay = FakeHttp::start(|_| (500, json!({"error": "must not register"}))).await;
    let h = home(&oidc, &relay);
    // A pasted link works as well as the typed code (any case). The driver
    // is installed before the code is used, so a failed download spends
    // nothing: the relay is never asked.
    let o = setup(&h, &["--pair", "https://cua.ai/add/k7qm-4xpb-2rhd"]).await;
    assert_eq!(o.code, 2, "{o:?}");
    assert!(o.stderr.contains("host setup failed at download:"), "{o:?}");
    assert!(!o.stderr.contains("Sign in"), "{o:?}");
    assert!(oidc.requests().is_empty(), "no sign-in with a pairing code");
    assert!(relay.requests().is_empty(), "code not spent");
    assert!(!h.cua_home().join("host/machine-token").exists());
    no_account_state(&h);

    // A malformed code stops before anything else.
    let o = setup(&h, &["--pair", "not-a-code"]).await;
    assert_ne!(o.code, 0, "{o:?}");
    assert!(o.stderr.contains("is not a pairing code"), "{o:?}");
    assert!(relay.requests().is_empty());

    let o = h
        .run(&[
            "host",
            "setup",
            "--pair",
            "K7QM4XPB2RHD",
            "--direct",
            "127.0.0.1:3211",
        ])
        .await;
    assert_eq!(o.code, 2, "{o:?}");
    assert!(o.stderr.contains("cannot be used with"), "{o:?}");
}

#[tokio::test]
async fn help_documents_name_scope_and_rename_requires_name() {
    let h = Home::new();
    let help = h.run(&["host", "setup", "--help"]).await;
    help.ok();
    assert!(help.stdout.contains("--rename"), "{help:?}");
    assert!(
        help.stdout.contains("this computer") && help.stdout.contains("not a remote computer"),
        "{help:?}"
    );
    let o = h.run(&["host", "setup", "--rename"]).await;
    assert_eq!(o.code, 2, "{o:?}");
    assert!(o.stderr.contains("--name"), "{o:?}");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_guards_against_renaming_an_enrolled_host() {
    use std::os::unix::fs::PermissionsExt as _;

    struct Cleanup {
        env: std::collections::HashMap<String, String>,
        dir: std::path::PathBuf,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::process::Command::new(env!("CARGO_BIN_EXE_cua"))
                .envs(&self.env)
                .current_dir(&self.dir)
                .args(["host", "remove", "--force"])
                .output();
        }
    }

    let oidc = issuer(None).await;
    let state: Arc<Mutex<Option<(String, String)>>> = Arc::new(Mutex::new(None));
    let relay_state = state.clone();
    let relay = FakeHttp::start(move |r| {
        let mut current = relay_state.lock().unwrap();
        let path = r.path.split('?').next().unwrap();
        match r.method.as_str() {
            "POST" if path == "/v1/machines" => {
                assert_eq!(r.headers["authorization"], "Bearer existing-account");
                let body: serde_json::Value = serde_json::from_str(&r.body).unwrap();
                let id = body["id"].as_str().unwrap().to_string();
                let name = body["name"].as_str().unwrap().to_string();
                *current = Some((id.clone(), name.clone()));
                (
                    200,
                    json!({
                        "machine": {"id": id, "name": name, "owner": {"id": "user-1"}},
                        "machine_token": "machine-token-1"
                    }),
                )
            }
            "GET"
                if current
                    .as_ref()
                    .is_some_and(|(id, _)| path == format!("/v1/machines/{id}")) =>
            {
                let (id, name) = current.as_ref().unwrap();
                (
                    200,
                    json!({
                        "id": id,
                        "name": name,
                        "owner": {"id": "user-1"},
                        "sharing": true,
                        "online": true,
                        "allow": [],
                        "clients": []
                    }),
                )
            }
            "DELETE"
                if current
                    .as_ref()
                    .is_some_and(|(id, _)| path == format!("/v1/machines/{id}")) =>
            {
                *current = None;
                (200, json!({}))
            }
            other => (404, json!({"error": format!("unexpected {other} {path}")})),
        }
    })
    .await;

    let mut h = home(&oidc, &relay);
    h.set("CUA_HOST_ONLINE_WAIT_SECS", "0")
        .set("CUA_HOST_START_WAIT_MS", "5000")
        .set("CUA_HOST_START_SETTLE_MS", "100");
    let _cleanup = Cleanup {
        env: h.env.clone(),
        dir: h.dir.path().to_path_buf(),
    };

    std::fs::create_dir_all(h.cua_home()).unwrap();
    std::fs::write(
        h.cua_home().join("credentials.json"),
        json!({
            "access_token": "existing-account",
            "refresh_token": "existing-refresh",
            "expires_at": "2099-01-01T00:00:00+00:00",
            "token_type": "Bearer"
        })
        .to_string(),
    )
    .unwrap();

    let stub = h.dir.path().join("stub-spacesd");
    std::fs::write(&stub, b"#!/bin/sh\nexec sleep 60\n").unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let stub_str = stub.to_str().unwrap();

    let posts = || {
        relay
            .requests()
            .into_iter()
            .filter(|r| r.method == "POST" && r.path == "/v1/machines")
            .count()
    };

    // 1. Fresh setup with --name succeeds.
    let o = h
        .run(&[
            "host",
            "setup",
            "--runner",
            "process",
            "--driver-bin",
            stub_str,
            "--name",
            "my-laptop",
        ])
        .await;
    o.ok();
    assert_eq!(posts(), 1);
    assert_eq!(
        read_json(&h.cua_home().join("host/config.json"))["name"],
        "my-laptop"
    );

    // 2. Idempotent re-run with the same --name succeeds without re-registering.
    let o = h
        .run(&[
            "host",
            "setup",
            "--runner",
            "process",
            "--name",
            "my-laptop",
        ])
        .await;
    o.ok();
    assert!(o.stdout.contains("Already set up"), "{o:?}");
    assert_eq!(posts(), 1);

    // 3. Different --name without --rename is refused before any relay or OIDC call.
    let before = relay.requests().len();
    let o = h
        .run(&[
            "host",
            "setup",
            "--runner",
            "process",
            "--driver-bin",
            stub_str,
            "--name",
            "worker-bot-1",
            "--json",
        ])
        .await;
    assert_eq!(o.code, 2, "{o:?}");
    assert!(o.stdout.is_empty(), "errors stay on stderr: {o:?}");
    assert!(
        o.stderr.contains("host setup failed at preflight:"),
        "{o:?}"
    );
    assert!(
        o.stderr.contains("my-laptop") && o.stderr.contains("worker-bot-1"),
        "{o:?}"
    );
    assert!(o.stderr.contains("--rename"), "{o:?}");
    assert_eq!(relay.requests().len(), before, "no relay call on refusal");
    assert!(oidc.requests().is_empty());
    assert_eq!(
        read_json(&h.cua_home().join("host/config.json"))["name"],
        "my-laptop"
    );

    // 4. Pairing-code invocation with a different --name is also refused before
    //    contacting the relay (code is not spent).
    let o = h
        .run(&[
            "host",
            "setup",
            "--runner",
            "process",
            "--pair",
            "K7QM-4XPB-2RHD",
            "--name",
            "worker-bot-1",
        ])
        .await;
    assert_eq!(o.code, 2, "{o:?}");
    assert_eq!(relay.requests().len(), before);

    // 5. Explicit --rename succeeds and updates both local config and the relay.
    let o = h
        .run(&[
            "host",
            "setup",
            "--runner",
            "process",
            "--driver-bin",
            stub_str,
            "--name",
            "work-laptop",
            "--rename",
        ])
        .await;
    o.ok();
    assert_eq!(posts(), 2);
    assert_eq!(
        read_json(&h.cua_home().join("host/config.json"))["name"],
        "work-laptop"
    );
    assert_eq!(
        state.lock().unwrap().as_ref().map(|(_, n)| n.as_str()),
        Some("work-laptop")
    );

    // Clean removal stops the stub process.
    h.run(&["host", "remove", "--force"]).await.ok();
}
