// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Regression coverage for retiring Cua's hosted OIDC issuer (trycua/cua#9982):
//! - no default remote issuer is built from the environment;
//! - Hetzner connects locally with a token stored in the local `TokenStore`
//!   (even when a monthly budget and pool sealer are present), keeping budget
//!   and max-size limits and never attempting to reach a remote issuer;
//! - explicit `auth: "oidc"` / `auth: "sealed"` / Azure calls fail cleanly with
//!   an honest retirement message instead of claiming the user is signed out;
//! - CLI AWS links do not suggest switching to OIDC;
//! - pre-existing saved `Auth::Oidc` and `Auth::Sealed` links report `failed`
//!   with actionable `issue` text, can be disconnected without `--delete`,
//!   refuse `--delete` cleanly, and can be replaced by a local reconnect.
#![cfg(all(feature = "all", feature = "federation"))]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use cua_byoc::aws::Aws;
use cua_byoc::azure::Azure;
use cua_byoc::federation::{HttpIssuer, RETIRED_MESSAGE};
use cua_byoc::gcp::{Gcp, TokenSource};
use cua_byoc::hetzner::{Hetzner, TokenStore};
use cua_byoc::modal::{HelperTransport, ModalApi, ModalToken};
use cua_byoc::model::{Auth, Connection, MaxSize};
use cua_byoc::sealed::PoolSealer;
use cua_byoc::{CloudApi, Clouds, SecretSource, Store, Target};
use cua_contrib::image_config::{FixedConfigSource, ImageConfig};
use cua_sandbox_core::byoc::{CloudManager, ConnectRequest, status};
use serde_json::{Value, json};

#[path = "support/fake_hetzner.rs"]
mod fake_hetzner;

mod sealed_support;

#[derive(Default)]
struct MemStore(Mutex<Option<String>>);

impl TokenStore for MemStore {
    fn load(&self) -> Option<String> {
        self.0.lock().unwrap().clone()
    }
    fn save(&self, t: &str) -> std::io::Result<()> {
        *self.0.lock().unwrap() = Some(t.into());
        Ok(())
    }
    fn clear(&self) -> bool {
        self.0.lock().unwrap().take().is_some()
    }
}

struct NoGcpToken;

#[async_trait::async_trait]
impl TokenSource for NoGcpToken {
    async fn token(&self, _account: Option<&str>) -> cua_byoc::Result<String> {
        Err(cua_sandbox_core::Error::Cloud("no gcloud token".into()))
    }
}

async fn start_hetzner() -> (String, fake_hetzner::S) {
    let s: fake_hetzner::S = Arc::default();
    let app = axum::Router::new()
        .fallback(fake_hetzner::handle)
        .with_state(s.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}/v1"), s)
}

#[test]
fn http_issuer_from_env_is_disabled() {
    assert!(HttpIssuer::from_env().is_none());
}

#[tokio::test]
async fn hetzner_connects_locally_with_budget_and_sealer_and_replaces_stale_sealed_link() {
    let (url, fake) = start_hetzner().await;
    let home = tempfile::tempdir().unwrap();
    let token_store = Arc::new(MemStore::default());
    let store = Arc::new(Store::new(home.path()));
    let hetzner = Arc::new(
        Hetzner::with_endpoint(&url, token_store.clone(), None)
            .with_poll(std::time::Duration::from_millis(10)),
    );
    let pool = sealed_support::FakePool::new();
    // Deliberately no `.with_issuer(...)` (matches production).
    let clouds = Clouds::new(
        home.path(),
        vec![hetzner as Arc<dyn CloudApi>],
        store.clone(),
    )
    .with_sealer(pool.join("laptop") as Arc<dyn PoolSealer>);

    // 1. Fresh connect with budget + max_size (as Spaces UI sends) saves locally.
    let c = clouds
        .connect_with(&ConnectRequest {
            target: Target {
                provider: "hetzner".into(),
                region: Some("fsn1".into()),
                token: Some("hcloud-local-token-1".into()),
                ..Default::default()
            },
            budget_usd_month: Some(50.0),
            max_size: Some("4x8".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(c.provider.status, status::CONNECTED);
    assert_eq!(c.provider.auth, "cli");
    assert!(c.provider.connected);
    assert_eq!(c.provider.budget_usd_month, Some(50.0));
    assert_eq!(c.provider.max_size, "4x8");
    assert_eq!(token_store.load().as_deref(), Some("hcloud-local-token-1"));
    assert!(!fake.lock().unwrap().calls.is_empty());

    // 2. Explicit `auth: "sealed"` returns an honest retired error, not "cua auth login".
    let s = clouds
        .connect_with(&ConnectRequest {
            target: Target {
                provider: "hetzner".into(),
                region: Some("fsn1".into()),
                token: Some("hcloud-local-token-2".into()),
                ..Default::default()
            },
            auth: Some("sealed".into()),
            budget_usd_month: Some(50.0),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(s.provider.status, status::FAILED);
    let next = s.next.unwrap();
    assert!(next.why.contains(RETIRED_MESSAGE), "{}", next.why);
    assert_eq!(
        next.run.as_deref(),
        Some("cua cloud connect hetzner --token-stdin")
    );

    // 3. A stale saved `Auth::Sealed` link is reported failed with retirement issue,
    //    and reconnecting with a new token replaces it with `Auth::Cli`.
    store
        .connect(Connection {
            provider: "hetzner".into(),
            region: "fsn1".into(),
            auth: Auth::Sealed {
                conn_id: "conn_old".into(),
            },
            ..Default::default()
        })
        .unwrap();
    let report = clouds.status(Some("hetzner")).await.unwrap();
    assert_eq!(report.providers[0].status, status::FAILED);
    assert!(
        report.providers[0].issue.contains(RETIRED_MESSAGE),
        "{}",
        report.providers[0].issue
    );

    let replaced = clouds
        .connect_with(&ConnectRequest {
            target: Target {
                provider: "hetzner".into(),
                region: Some("fsn1".into()),
                token: Some("hcloud-local-token-3".into()),
                ..Default::default()
            },
            budget_usd_month: Some(75.0),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(replaced.provider.status, status::CONNECTED);
    assert_eq!(replaced.provider.auth, "cli");
    assert_eq!(
        store.connection("hetzner").unwrap().unwrap().auth,
        Auth::Cli
    );
    assert_eq!(token_store.load().as_deref(), Some("hcloud-local-token-3"));
}

#[tokio::test]
async fn oidc_connect_and_stale_links_report_retired_and_allow_disconnect() {
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::new(home.path()));
    let aws = Arc::new(Aws::with_endpoint("http://127.0.0.1:9", "k", "s"));
    let gcp = Arc::new(Gcp::with_endpoints(
        "http://127.0.0.1:9",
        "http://127.0.0.1:9",
        Arc::new(NoGcpToken),
        None,
    ));
    let azure = Arc::new(Azure::with_endpoints(
        "http://127.0.0.1:9",
        "http://127.0.0.1:9",
        None,
        None,
    ));
    let clouds = Clouds::new(
        home.path(),
        vec![
            aws as Arc<dyn CloudApi>,
            gcp as Arc<dyn CloudApi>,
            azure as Arc<dyn CloudApi>,
        ],
        store.clone(),
    );

    // Explicit OIDC on AWS/GCP and default/OIDC on Azure all fail honestly.
    for (provider, auth, want_run) in [
        ("aws", Some("oidc"), Some("cua cloud connect aws")),
        ("gcp", Some("oidc"), Some("cua cloud connect gcp")),
        ("azure", None, None),
        ("azure", Some("oidc"), None),
    ] {
        let c = clouds
            .connect_with(&ConnectRequest {
                target: Target {
                    provider: provider.into(),
                    ..Default::default()
                },
                auth: auth.map(Into::into),
                budget_usd_month: Some(100.0),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(c.provider.status, status::FAILED, "{provider}");
        let next = c.next.unwrap();
        assert!(
            next.why.contains(RETIRED_MESSAGE),
            "{provider}: {}",
            next.why
        );
        assert_eq!(next.run.as_deref(), want_run, "{provider}");
    }

    // Explicit `auth: "sealed"` on non-sealing clouds never recommends retired
    // commands when no issuer is active.
    for (provider, want_run, want_retired_msg) in [
        ("aws", Some("cua cloud connect aws"), false),
        ("gcp", Some("cua cloud connect gcp"), false),
        ("azure", None, true),
    ] {
        let c = clouds
            .connect_with(&ConnectRequest {
                target: Target {
                    provider: provider.into(),
                    ..Default::default()
                },
                auth: Some("sealed".into()),
                budget_usd_month: Some(100.0),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(c.provider.status, status::FAILED, "{provider}");
        let next = c.next.unwrap();
        assert_eq!(next.run.as_deref(), want_run, "{provider}");
        assert!(
            !next.why.contains("--oidc"),
            "{provider} recommended --oidc: {}",
            next.why
        );
        if want_retired_msg {
            assert!(
                next.why.contains(RETIRED_MESSAGE),
                "{provider}: {}",
                next.why
            );
        }
    }

    // CLI AWS link does not suggest switching to OIDC.
    store
        .connect(Connection {
            provider: "aws".into(),
            region: "us-west-2".into(),
            profile: "default".into(),
            auth: Auth::Cli,
            ..Default::default()
        })
        .unwrap();
    let s = clouds.status(Some("aws")).await.unwrap();
    assert_eq!(s.providers[0].suggest_auth, "");

    // Stale `Auth::Oidc` AWS link reports failed, refuses approve & `--delete`,
    // and succeeds on local disconnect (`delete = false`).
    store
        .connect(Connection {
            provider: "aws".into(),
            region: "us-west-2".into(),
            auth: Auth::aws("conn_old", "arn:aws:iam::123456789012:role/cua-spaces"),
            ..Default::default()
        })
        .unwrap();
    let s = clouds.status(Some("aws")).await.unwrap();
    assert_eq!(s.providers[0].status, status::FAILED);
    assert!(s.providers[0].issue.contains(RETIRED_MESSAGE));

    let approve_err = clouds
        .clone()
        .with_caller(None)
        .approve("aws", false)
        .await
        .unwrap_err();
    assert!(approve_err.to_string().contains(RETIRED_MESSAGE));

    let del_err = clouds.disconnect("aws", true).await.unwrap_err();
    assert!(del_err.to_string().contains(RETIRED_MESSAGE));

    let disc = clouds.disconnect("aws", false).await.unwrap();
    assert!(disc.disconnected);
    assert!(store.connection("aws").unwrap().is_none());
}

#[derive(Default)]
struct FakeModal {
    with_token: Mutex<Vec<(Value, String)>>,
    requests: Mutex<Vec<(Value, bool)>>,
}

#[async_trait]
impl HelperTransport for FakeModal {
    async fn call_with_token(
        &self,
        req: Value,
        token: &ModalToken,
        _: Duration,
    ) -> cua_byoc::Result<Value> {
        self.with_token
            .lock()
            .unwrap()
            .push((req.clone(), token.id.clone()));
        Ok(
            json!({"account": {"profile": req["profile"], "environment": req["environment"], "sandboxes": 0}}),
        )
    }

    async fn call(&self, req: Value, profile_only: bool, _: Duration) -> cua_byoc::Result<Value> {
        self.requests
            .lock()
            .unwrap()
            .push((req.clone(), profile_only));
        Ok(
            json!({"account": {"profile": req["profile"], "environment": req["environment"], "sandboxes": 0}}),
        )
    }
}

#[tokio::test]
async fn stale_sealed_modal_does_not_report_found_or_block_local_reconnect() {
    let home = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::new(home.path()));
    let fake = Arc::new(FakeModal::default());
    let modal_toml = home.path().join("modal.toml");
    let modal = Arc::new(ModalApi::with(
        fake.clone(),
        Arc::new(FixedConfigSource(ImageConfig::default())),
        Some(modal_toml.clone()),
    ));
    let pool = sealed_support::FakePool::new();
    let clouds = Clouds::new(
        home.path(),
        vec![modal.clone() as Arc<dyn CloudApi>],
        store.clone(),
    )
    .with_sealer(pool.join("laptop") as Arc<dyn PoolSealer>);

    let stale = Connection {
        provider: "modal".into(),
        environment: "main".into(),
        auth: Auth::Sealed {
            conn_id: "conn_modal_old".into(),
        },
        budget_usd_month: Some(40.0),
        max_size: Some(MaxSize {
            vcpu: 2,
            mem_gib: 8,
        }),
        ..Default::default()
    };
    store.connect(stale.clone()).unwrap();

    // Without an issuer, a retired sealed link is not reported as found credentials.
    assert!(!clouds.sealed_tokens().sealed("modal"));
    let det = modal.detect();
    assert!(!det.source.contains("sealed"), "{}", det.source);
    if std::env::var_os("MODAL_TOKEN_ID").is_none() {
        assert!(!det.found, "unexpected credentials: {det:?}");
        let st = clouds.status(Some("modal")).await.unwrap();
        assert!(!st.providers[0].credentials.found);
    }

    // Testing the stale `Auth::Sealed` connection directly still fails with retirement error.
    let stale_test = modal.test(&stale).await;
    assert!(!stale_test.ok());
    assert!(
        stale_test.checks[0].detail.contains(RETIRED_MESSAGE),
        "{:?}",
        stale_test.checks
    );
    assert!(fake.with_token.lock().unwrap().is_empty());
    assert!(fake.requests.lock().unwrap().is_empty());

    // Once `~/.modal.toml` exists, local reconnect tests `Auth::Cli` (ignoring the
    // stale sealed link), succeeds, and carries over the previous limits.
    std::fs::write(
        &modal_toml,
        "[work]\ntoken_id = \"ak-local\"\ntoken_secret = \"as-local\"\nactive = true\n",
    )
    .unwrap();
    let replaced = clouds
        .connect_with(&ConnectRequest {
            target: Target {
                provider: "modal".into(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(replaced.provider.status, status::CONNECTED);
    assert_eq!(replaced.provider.auth, "cli");
    assert_eq!(replaced.provider.budget_usd_month, Some(40.0));
    assert_eq!(replaced.provider.max_size, "2x8");
    assert!(fake.with_token.lock().unwrap().is_empty());
    let reqs = fake.requests.lock().unwrap().clone();
    assert!(!reqs.is_empty());
    assert_eq!(reqs[0].0["profile"], "work");
    let saved = store.connection("modal").unwrap().unwrap();
    assert_eq!(saved.auth, Auth::Cli);
    assert_eq!(saved.profile, "work");
    assert_eq!(saved.budget_usd_month, Some(40.0));
    assert_eq!(
        saved.max_size,
        Some(MaxSize {
            vcpu: 2,
            mem_gib: 8,
        })
    );
}

#[tokio::test]
async fn stale_sealed_hetzner_does_not_report_found_or_block_saved_token_reconnect() {
    let (url, fake) = start_hetzner().await;
    let home = tempfile::tempdir().unwrap();
    let token_store = Arc::new(MemStore::default());
    let store = Arc::new(Store::new(home.path()));
    let hetzner = Arc::new(
        Hetzner::with_endpoint(&url, token_store.clone(), None)
            .with_poll(Duration::from_millis(10)),
    );
    let pool = sealed_support::FakePool::new();
    let clouds = Clouds::new(
        home.path(),
        vec![hetzner.clone() as Arc<dyn CloudApi>],
        store.clone(),
    )
    .with_sealer(pool.join("laptop") as Arc<dyn PoolSealer>);

    let stale = Connection {
        provider: "hetzner".into(),
        region: "fsn1".into(),
        auth: Auth::Sealed {
            conn_id: "conn_hz_old".into(),
        },
        ..Default::default()
    };
    store.connect(stale.clone()).unwrap();

    // Without an issuer and with no local token, detect() does not report found.
    assert!(!clouds.sealed_tokens().sealed("hetzner"));
    let det = hetzner.detect();
    assert!(!det.source.contains("sealed"), "{}", det.source);
    if std::env::var_os("HCLOUD_TOKEN").is_none() {
        assert!(!det.found, "unexpected credentials: {det:?}");
        let st = clouds.status(Some("hetzner")).await.unwrap();
        assert!(!st.providers[0].credentials.found);
    }

    // Testing the stale `Auth::Sealed` connection directly still fails with retirement error.
    let stale_test = hetzner.test(&stale).await;
    assert!(!stale_test.ok());
    assert!(
        stale_test.checks[0].detail.contains(RETIRED_MESSAGE),
        "{:?}",
        stale_test.checks
    );
    assert!(fake.lock().unwrap().tokens.is_empty());

    // With a saved local token and NO `--token-stdin` (`token: None`), reconnecting
    // tests `Auth::Cli` against the saved token and replaces the stale sealed link.
    token_store.save("hcloud-saved-local").unwrap();
    let replaced = clouds
        .connect_with(&ConnectRequest {
            target: Target {
                provider: "hetzner".into(),
                region: Some("fsn1".into()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(replaced.provider.status, status::CONNECTED);
    assert_eq!(replaced.provider.auth, "cli");
    assert_eq!(
        store.connection("hetzner").unwrap().unwrap().auth,
        Auth::Cli
    );
    let tokens = fake.lock().unwrap().tokens.clone();
    assert!(!tokens.is_empty());
    assert!(
        tokens.iter().all(|t| t == "Bearer hcloud-saved-local"),
        "{tokens:?}"
    );
}

#[tokio::test]
async fn connect_cli_preserves_existing_budget_and_max_size() {
    let (url, _fake) = start_hetzner().await;
    let home = tempfile::tempdir().unwrap();
    let token_store = Arc::new(MemStore::default());
    let store = Arc::new(Store::new(home.path()));
    let hetzner = Arc::new(
        Hetzner::with_endpoint(&url, token_store.clone(), None)
            .with_poll(Duration::from_millis(10)),
    );
    let clouds = Clouds::new(
        home.path(),
        vec![hetzner as Arc<dyn CloudApi>],
        store.clone(),
    );

    let initial = clouds
        .connect_with(&ConnectRequest {
            target: Target {
                provider: "hetzner".into(),
                region: Some("fsn1".into()),
                token: Some("hcloud-tok-1".into()),
                ..Default::default()
            },
            budget_usd_month: Some(50.0),
            max_size: Some("4x8".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(initial.provider.budget_usd_month, Some(50.0));
    assert_eq!(initial.provider.max_size, "4x8");

    // Rotating the token without passing limits preserves both.
    let rotated = clouds
        .connect_with(&ConnectRequest {
            target: Target {
                provider: "hetzner".into(),
                region: Some("fsn1".into()),
                token: Some("hcloud-tok-2".into()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(rotated.provider.budget_usd_month, Some(50.0));
    assert_eq!(rotated.provider.max_size, "4x8");
    assert_eq!(token_store.load().as_deref(), Some("hcloud-tok-2"));
    let saved = store.connection("hetzner").unwrap().unwrap();
    assert_eq!(saved.budget_usd_month, Some(50.0));
    assert_eq!(
        saved.max_size,
        Some(MaxSize {
            vcpu: 4,
            mem_gib: 8,
        })
    );

    // Updating only `--budget` preserves `max_size`.
    let updated = clouds
        .connect_with(&ConnectRequest {
            target: Target {
                provider: "hetzner".into(),
                region: Some("fsn1".into()),
                ..Default::default()
            },
            budget_usd_month: Some(125.0),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(updated.provider.budget_usd_month, Some(125.0));
    assert_eq!(updated.provider.max_size, "4x8");
    let saved = store.connection("hetzner").unwrap().unwrap();
    assert_eq!(saved.budget_usd_month, Some(125.0));
    assert_eq!(
        saved.max_size,
        Some(MaxSize {
            vcpu: 4,
            mem_gib: 8,
        })
    );
}

#[tokio::test]
async fn failed_connect_and_test_do_not_poison_staged_hetzner_token() {
    let (url, fake) = start_hetzner().await;
    let home = tempfile::tempdir().unwrap();
    let token_store = Arc::new(MemStore::default());
    let store = Arc::new(Store::new(home.path()));
    let hetzner = Arc::new(
        Hetzner::with_endpoint(&url, token_store.clone(), None)
            .with_poll(Duration::from_millis(10)),
    );
    let clouds = Clouds::new(
        home.path(),
        vec![hetzner.clone() as Arc<dyn CloudApi>],
        store.clone(),
    );

    clouds
        .connect(
            &Target {
                provider: "hetzner".into(),
                region: Some("fsn1".into()),
                token: Some("hcloud-good".into()),
                ..Default::default()
            },
            false,
            None,
        )
        .await
        .unwrap();
    assert_eq!(token_store.load().as_deref(), Some("hcloud-good"));

    // Failed test, failed connect (auth), failed connect (resolve), and passing test
    // with an explicit probe token must all clear `staged` on exit.
    fake.lock().unwrap().bad_token = true;
    let bad_test = clouds
        .test(&Target {
            provider: "hetzner".into(),
            region: Some("fsn1".into()),
            token: Some("hcloud-bad-test".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(!bad_test.ok);
    assert!(
        clouds
            .connect(
                &Target {
                    provider: "hetzner".into(),
                    region: Some("fsn1".into()),
                    token: Some("hcloud-bad-connect".into()),
                    ..Default::default()
                },
                false,
                None,
            )
            .await
            .is_err()
    );
    assert!(
        clouds
            .connect(
                &Target {
                    provider: "hetzner".into(),
                    region: Some("not-a-region".into()),
                    token: Some("hcloud-bad-region".into()),
                    ..Default::default()
                },
                false,
                None,
            )
            .await
            .is_err()
    );

    fake.lock().unwrap().bad_token = false;
    let probe_test = clouds
        .test(&Target {
            provider: "hetzner".into(),
            region: Some("fsn1".into()),
            token: Some("hcloud-probe".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(probe_test.ok);

    // Subsequent calls on the existing connection must still use `hcloud-good`.
    fake.lock().unwrap().tokens.clear();
    assert_ne!(hetzner.detect().source, "the token you gave");
    let conn = store.connection("hetzner").unwrap().unwrap();
    hetzner.list_owned(&conn, "owner1").await.unwrap();
    let follow_up = clouds
        .test(&Target {
            provider: "hetzner".into(),
            region: Some("fsn1".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(follow_up.ok);
    let tokens = fake.lock().unwrap().tokens.clone();
    assert!(!tokens.is_empty());
    assert!(
        tokens.iter().all(|t| t == "Bearer hcloud-good"),
        "staged token leaked into subsequent calls: {tokens:?}"
    );
    assert_eq!(token_store.load().as_deref(), Some("hcloud-good"));
}

/// Two connects of one cloud at once: each is checked with its own token
/// alone, and the token saved is one whose checks passed on the link saved.
#[tokio::test]
async fn connects_at_the_same_time_never_swap_tokens() {
    let (url, fake) = start_hetzner().await;
    let home = tempfile::tempdir().unwrap();
    let token_store = Arc::new(MemStore::default());
    let store = Arc::new(Store::new(home.path()));
    let clouds = Clouds::new(
        home.path(),
        vec![Arc::new(
            Hetzner::with_endpoint(&url, token_store.clone(), None)
                .with_poll(Duration::from_millis(10)),
        ) as Arc<dyn CloudApi>],
        store.clone(),
    );
    let target = |region: &str, token: &str| Target {
        provider: "hetzner".into(),
        region: Some(region.into()),
        token: Some(token.into()),
        ..Default::default()
    };
    let (a, b) = (target("fsn1", "tok-fsn1"), target("hel1", "tok-hel1"));
    let (ra, rb) = tokio::join!(
        clouds.connect(&a, false, None),
        clouds.connect(&b, false, None)
    );
    ra.unwrap();
    rb.unwrap();
    // The same checks for both: half of the calls each, one after the other.
    let used = fake.lock().unwrap().tokens.clone();
    let (first, second) = used.split_at(used.len() / 2);
    assert!(
        !first.is_empty()
            && first.iter().all(|t| t == "Bearer tok-fsn1")
            && second.iter().all(|t| t == "Bearer tok-hel1"),
        "{used:?}"
    );
    let saved = store.connection("hetzner").unwrap().unwrap();
    assert_eq!(
        token_store.load().unwrap(),
        format!("tok-{}", saved.region),
        "the link and its token are of one connect"
    );
}
