//! `relay:<id>`: the account's machines from the relay directory
//! (`cua_host::testing::FakeRelay`) and connections to `<relay>/m/<id>`
//! carrying the account token (`cua_spacesd_client::testing::MockServer` emulating the
//! relay path prefix and checking the bearer).

use cua_host::testing::FakeRelay;
use cua_spaces::relay::{AccountTokens, StaticToken};
use cua_spaces::{Provider, RelayAccount, SpaceId, Spaces};
use cua_spacesd_client::testing::{MockAuth, MockServer};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

const MACHINE: &str = "0123abcd4567ef89";

struct Counting {
    token: String,
    calls: AtomicU32,
}

#[async_trait::async_trait]
impl AccountTokens for Counting {
    async fn access_token(&self) -> cua_host::Result<String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.token.clone())
    }
}

/// This install's relay machine id comes from its host setup, so apps can
/// tell this machine's own relay entry from another machine of the same
/// name. The listing itself still has both (`cua spaces ls` on the host).
#[tokio::test]
async fn this_relay_machine_id_names_this_install() {
    let relay = FakeRelay::start().await;
    relay.add_account("owner-token", "user-1", Some("ada@example.com"));
    let client = cua_host::RelayClient::new(&relay.url).unwrap();
    for id in ["aaaa000000000001", "bbbb000000000002"] {
        client
            .register(
                "owner-token",
                &cua_host::relay::RegisterRequest {
                    id: id.into(),
                    name: "Dana's MacBook Pro".into(),
                    allow: vec![],
                    host: None,
                    meta: Default::default(),
                },
            )
            .await
            .unwrap();
    }
    let home = tempfile::tempdir().unwrap();
    let spaces = || {
        Spaces::builder()
            .home(home.path())
            .relay(RelayAccount::new(
                &relay.url,
                Arc::new(StaticToken("owner-token".into())),
            ))
            .build()
    };
    assert_eq!(spaces().this_relay_machine_id(), None);
    // `cua host setup` in relay mode wrote this install's machine id.
    std::fs::create_dir_all(home.path().join("host")).unwrap();
    std::fs::write(
        home.path().join("host/config.json"),
        serde_json::json!({
            "mode": "relay",
            "name": "This machine",
            "machine_id": "aaaa000000000001",
            "runner": "process",
            "driver_bin": "/nonexistent/cua-spacesd",
        })
        .to_string(),
    )
    .unwrap();
    let spaces = spaces();
    assert_eq!(
        spaces.this_relay_machine_id().as_deref(),
        Some("aaaa000000000001")
    );
    assert_eq!(spaces.list_all().await.unwrap().len(), 2);
}

#[tokio::test]
async fn lists_owned_and_shared_relay_machines_as_spaces() {
    let relay = FakeRelay::start().await;
    relay.add_account("owner-token", "user-1", Some("ada@example.com"));
    relay.add_account("friend-token", "user-2", Some("friend@example.com"));
    // Register a machine the way `cua host setup` does.
    let reg = cua_host::RelayClient::new(&relay.url)
        .unwrap()
        .register(
            "owner-token",
            &cua_host::relay::RegisterRequest {
                id: MACHINE.into(),
                name: "studio-mac".into(),
                allow: vec!["friend@example.com".into()],
                host: None,
                meta: Default::default(),
            },
        )
        .await
        .unwrap();
    relay.set_online(&reg.machine.id, true, "0.1.0");

    for (token, role) in [("owner-token", "owner"), ("friend-token", "shared")] {
        let home = tempfile::tempdir().unwrap();
        let spaces = Spaces::builder()
            .home(home.path())
            .relay(RelayAccount::new(
                &relay.url,
                Arc::new(StaticToken(token.into())),
            ))
            .build();
        assert!(spaces.list().unwrap().is_empty(), "nothing cached yet");
        let machines = spaces.relay_machines().await.unwrap();
        assert_eq!(machines.len(), 1);
        assert_eq!(machines[0].role, role);
        assert!(machines[0].online);
        let all = spaces.list_all().await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, format!("relay:{MACHINE}"));
        assert_eq!(all[0].provider, Provider::Relay);
        assert_eq!(all[0].name, "studio-mac");
        assert_eq!(all[0].spacesd_version, "0.1.0");
        // Resolvable by display name.
        assert_eq!(
            spaces.resolve("studio-mac").unwrap(),
            SpaceId::Relay {
                machine_id: MACHINE.into()
            }
        );
    }

    // A stranger sees nothing; a bad token is an authentication error.
    relay.add_account("stranger-token", "user-3", None);
    let home = tempfile::tempdir().unwrap();
    let stranger = Spaces::builder()
        .home(home.path())
        .relay(RelayAccount::new(
            &relay.url,
            Arc::new(StaticToken("stranger-token".into())),
        ))
        .build();
    assert!(stranger.list_all().await.unwrap().is_empty());
    let bad = Spaces::builder()
        .home(home.path())
        .relay(RelayAccount::new(
            &relay.url,
            Arc::new(StaticToken("nope".into())),
        ))
        .build();
    let err = bad.relay_machines().await.unwrap_err();
    assert_eq!(err.tag(), "unauthenticated", "{err}");
    // Refresh failure must not be reported as a successful empty directory.
    let err = bad.list_all().await.unwrap_err();
    assert_eq!(err.tag(), "unauthenticated");
    assert_eq!(
        err.to_string(),
        "Relay authentication failed. Sign in again to refresh your computers."
    );
}

#[tokio::test]
async fn relay_spaces_need_an_account() {
    let home = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder().home(home.path()).build();
    assert!(spaces.list_all().await.unwrap().is_empty());
    let direct = MockServer::start(MockAuth::default()).await;
    let registered = spaces
        .add(&direct.url(), None, Some("local-only".into()))
        .await
        .unwrap();
    assert_eq!(spaces.list_all().await.unwrap()[0].id, registered.id);
    let err = spaces.relay_machines().await.unwrap_err();
    assert_eq!(err.tag(), "host_capability_missing", "{err}");
    let err = spaces.space(&format!("relay:{MACHINE}")).await.unwrap_err();
    assert_eq!(err.tag(), "host_capability_missing", "{err}");
    assert_eq!(
        spaces
            .find(&format!("relay:{MACHINE}"))
            .await
            .unwrap_err()
            .tag(),
        "not_found"
    );
}

#[tokio::test]
async fn connects_through_the_relay_path_with_the_account_token_per_call() {
    // The mock plays the relay + machine: it only answers under
    // /m/<machine-id> and only with the account token as bearer.
    let srv = MockServer::start(MockAuth {
        token: Some("account-token".into()),
        gateway: None,
        prefix: Some(format!("/m/{MACHINE}")),
    })
    .await;
    let tokens = Arc::new(Counting {
        token: "account-token".into(),
        calls: AtomicU32::new(0),
    });
    let home = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder()
        .home(home.path())
        .probe_timeout(Duration::from_secs(10))
        .relay(RelayAccount::new(srv.url(), tokens.clone()))
        .build();
    let space = spaces.space(&format!("relay:{MACHINE}")).await.unwrap();
    assert_eq!(space.provider(), Provider::Relay);
    let before = tokens.calls.load(Ordering::SeqCst);
    assert!(before >= 1);
    let out = space
        .bash("echo relayed", Duration::from_secs(10))
        .await
        .unwrap();
    assert!(out.render().contains("relayed"), "{}", out.render());
    assert!(
        tokens.calls.load(Ordering::SeqCst) > before,
        "the account token is fetched per call, so refreshes take effect"
    );
    // Relay Spaces are not registry entries; releasing just disconnects.
    let released = spaces.delete(&format!("relay:{MACHINE}")).await.unwrap();
    assert!(released.contains("disconnected"), "{released}");

    // A wrong account token is refused by the (emulated) relay.
    let home = tempfile::tempdir().unwrap();
    let wrong = Spaces::builder()
        .home(home.path())
        .probe_timeout(Duration::from_secs(5))
        .relay(RelayAccount::new(
            srv.url(),
            Arc::new(StaticToken("other".into())),
        ))
        .build();
    assert!(wrong.space(&format!("relay:{MACHINE}")).await.is_err());
}

/// A machine id is chosen by whoever registers it, so a relay Space added
/// again is the one known here only when it is added with the same token.
#[tokio::test]
async fn a_relay_space_added_again_is_another_one_unless_its_token_matches() {
    let srv = MockServer::start(MockAuth {
        token: Some("account-token".into()),
        gateway: None,
        prefix: Some(format!("/m/{MACHINE}")),
    })
    .await;
    let home = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder()
        .home(home.path())
        .probe_timeout(Duration::from_secs(10))
        .relay(RelayAccount::new(
            srv.url(),
            Arc::new(StaticToken("account-token".into())),
        ))
        .build();
    let id = SpaceId::Relay {
        machine_id: MACHINE.into(),
    };
    let mut seen: Vec<String> = Vec::new();
    for (token, same) in [
        (Some("t1"), false),
        (Some("t1"), true),
        (Some("t2"), false),
        (None, false),
        (None, false),
    ] {
        spaces
            .add(&id.to_string(), token.map(str::to_string), None)
            .await
            .unwrap();
        let instance = spaces.instance_id(&id).unwrap();
        assert_eq!(seen.last() == Some(&instance), same, "{token:?}");
        assert!(same || !seen.contains(&instance), "{token:?}");
        seen.push(instance);
    }
}

/// What a relay machine reported at connect reaches the next process: the
/// CLI lists the machine's OS without connecting first.
#[tokio::test]
async fn a_later_process_lists_the_os_a_relay_machine_reported() {
    let relay = FakeRelay::start().await;
    relay.add_account("tok", "ada", None);
    cua_host::RelayClient::new(&relay.url)
        .unwrap()
        .register(
            "tok",
            &cua_host::relay::RegisterRequest {
                id: MACHINE.into(),
                name: "studio".into(),
                allow: vec![],
                host: None,
                meta: Default::default(),
            },
        )
        .await
        .unwrap();
    relay.set_online(MACHINE, true, "1.0.0");
    let srv = MockServer::start(MockAuth {
        token: None,
        gateway: None,
        prefix: None,
    })
    .await;
    relay.tunnel(MACHINE, &srv.url());
    let home = tempfile::tempdir().unwrap();
    let build = || {
        Spaces::builder()
            .home(home.path())
            .relay(RelayAccount::new(
                relay.url.clone(),
                Arc::new(StaticToken("tok".into())),
            ))
            .build()
    };
    let id = format!("relay:{MACHINE}");
    let first = build();
    first.list_all().await.unwrap();
    first.space(&id).await.unwrap();
    let os = |s: &Spaces| {
        s.list()
            .unwrap()
            .into_iter()
            .find(|i| i.id == id)
            .map(|i| i.os)
    };
    // Saved in the background: give it a moment.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let later = build();
        later.list_all().await.unwrap();
        if os(&later).as_deref() == Some("linux") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "listed {:?}",
            os(&later)
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The relay requires an enrolled client device: the account token alone
/// lists nothing, and with the device every directory call and every
/// connection to `relay:<id>` carries the device's session.
#[tokio::test]
async fn relay_spaces_carry_the_enrolled_device_session() {
    let relay = FakeRelay::start().await;
    relay.add_account("owner-token", "user-1", Some("ada@example.com"));
    cua_host::RelayClient::new(&relay.url)
        .unwrap()
        .register(
            "owner-token",
            &cua_host::relay::RegisterRequest {
                id: MACHINE.into(),
                name: "studio-mac".into(),
                allow: vec![],
                host: None,
                meta: Default::default(),
            },
        )
        .await
        .unwrap();
    relay.set_online(MACHINE, true, "0.1.0");
    relay.require_devices(true);
    let tokens: Arc<dyn AccountTokens> = Arc::new(StaticToken("owner-token".into()));

    let home = tempfile::tempdir().unwrap();
    let bare = Spaces::builder()
        .home(home.path())
        .relay(RelayAccount::new(&relay.url, tokens.clone()))
        .build();
    let err = bare.relay_machines().await.unwrap_err();
    assert_eq!(err.tag(), "permission_denied", "{err}");
    let err = bare.find(&format!("relay:{MACHINE}")).await.unwrap_err();
    assert_eq!(err.tag(), "permission_denied", "{err}");
    assert_eq!(
        err.to_string(),
        "This device could not list relay computers. Check its account access."
    );
    assert_eq!(
        bare.list_all().await.unwrap_err().tag(),
        "permission_denied"
    );

    relay.fresh_sign_in("user-1");
    let device = Arc::new(
        cua_host::DeviceAuth::new(
            &relay.url,
            tokens.clone(),
            Arc::new(cua_host::MemoryKeySlot::default()),
            "laptop",
        )
        .unwrap(),
    );
    assert_eq!(
        device.enroll().await.unwrap().device.state,
        cua_host::DeviceState::Enrolled
    );
    let spaces = Spaces::builder()
        .home(home.path())
        .probe_timeout(Duration::from_secs(3))
        .relay(RelayAccount::new(&relay.url, tokens).with_device(device.clone()))
        .build();
    let machines = spaces.relay_machines().await.unwrap();
    assert_eq!(machines.len(), 1);
    let session_before = device.session().await.unwrap();
    let device_before = device.device_id().unwrap();
    relay.forget_sessions();
    let recovered = spaces
        .list_all()
        .await
        .expect("roster recovers after relay restart");
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].id, format!("relay:{MACHINE}"));
    assert_eq!(device.device_id().unwrap(), device_before);
    let recovered_session = device.session().await.unwrap();
    assert_ne!(recovered_session, session_before);
    // The directory's authority can differ from the device-session authority.
    // Only this token works at the other directory, whose roster is empty.
    let directory = FakeRelay::start().await;
    directory.add_account("directory-token", "user-1", None);
    let other = Spaces::builder()
        .home(home.path())
        .relay(
            RelayAccount::new(
                &directory.url,
                Arc::new(StaticToken("directory-token".into())),
            )
            .with_device(device.clone()),
        )
        .build();
    assert!(other.relay_machines().await.unwrap().is_empty());
    let wrong = Spaces::builder()
        .home(home.path())
        .relay(
            RelayAccount::new(&relay.url, Arc::new(StaticToken("invalid-token".into())))
                .with_device(device.clone()),
        )
        .build();
    assert_eq!(wrong.list_all().await.unwrap_err().tag(), "unauthenticated");
    assert_eq!(device.session().await.unwrap(), recovered_session);
    // Neither retry may silently fall back to the device's own directory.
    directory.require_devices(true);
    assert_eq!(
        other.list_all().await.unwrap_err().tag(),
        "permission_denied"
    );
    assert_ne!(device.session().await.unwrap(), recovered_session);
    // The fake relay does not tunnel; it records what reached /m/<id>.
    assert!(spaces.space(&format!("relay:{MACHINE}")).await.is_err());
    let session = device.session().await.unwrap();
    let proxied = relay.proxied();
    assert!(!proxied.is_empty());
    assert!(
        proxied
            .iter()
            .all(|(path, s)| path.starts_with(&format!("/m/{MACHINE}"))
                && s.as_deref() == Some(session.as_str())),
        "{proxied:?}"
    );
    // Revocation cannot be healed by renewing a session. The directory must
    // still refuse the request, including subsequent calls without a session.
    cua_host::RelayClient::new(&relay.url)
        .unwrap()
        .with_device_session(Some(session))
        .revoke_device("owner-token", device_before.as_deref().unwrap())
        .await
        .unwrap();
    assert_eq!(
        spaces.list_all().await.unwrap_err().tag(),
        "permission_denied"
    );
    assert!(device.try_session().await.is_none());
    assert_eq!(
        spaces.list_all().await.unwrap_err().tag(),
        "permission_denied"
    );
    assert_eq!(device.device_id().unwrap(), device_before);
}

/// A failed refresh leaves the explicit cached route available, while a
/// successful empty response replaces old directory rows.
#[tokio::test]
async fn discovery_failure_is_not_stale_success_and_empty_recovery_clears_cache() {
    struct Tokens {
        current: std::sync::Mutex<String>,
        calls: AtomicU32,
    }
    #[async_trait::async_trait]
    impl AccountTokens for Tokens {
        async fn access_token(&self) -> cua_host::Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.current.lock().unwrap().clone())
        }
    }
    let relay = FakeRelay::start().await;
    relay.add_account("owner", "owner", None);
    relay.add_account("empty", "stranger", None);
    cua_host::RelayClient::new(&relay.url)
        .unwrap()
        .register(
            "owner",
            &cua_host::relay::RegisterRequest {
                id: MACHINE.into(),
                name: "studio".into(),
                allow: vec![],
                host: None,
                meta: Default::default(),
            },
        )
        .await
        .unwrap();
    let home = tempfile::tempdir().unwrap();
    let tokens = Arc::new(Tokens {
        current: std::sync::Mutex::new("owner".into()),
        calls: AtomicU32::new(0),
    });
    let spaces = Spaces::builder()
        .home(home.path())
        .relay(RelayAccount::new(&relay.url, tokens.clone()))
        .build();
    let direct = MockServer::start(MockAuth::default()).await;
    let local = spaces
        .add(&direct.url(), None, Some("registered".into()))
        .await
        .unwrap();
    assert_eq!(spaces.list_all().await.unwrap().len(), 2);
    *tokens.current.lock().unwrap() = "bad".into();
    assert_eq!(
        spaces.list_all().await.unwrap_err().tag(),
        "unauthenticated"
    );
    let calls = tokens.calls.load(Ordering::SeqCst);
    assert_eq!(spaces.list().unwrap().len(), 2);
    assert_eq!(
        tokens.calls.load(Ordering::SeqCst),
        calls,
        "cached reads never refresh"
    );
    *tokens.current.lock().unwrap() = "empty".into();
    let recovered = spaces.list_all().await.unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].id, local.id);
    assert_eq!(spaces.list().unwrap().len(), 1);

    *tokens.current.lock().unwrap() = "owner".into();
    let calls = tokens.calls.load(Ordering::SeqCst);
    let found = spaces.find(&format!("relay:{MACHINE}")).await.unwrap();
    assert_eq!(found.name, "studio");
    assert_eq!(tokens.calls.load(Ordering::SeqCst), calls + 1);
    let calls = tokens.calls.load(Ordering::SeqCst);
    spaces.find(&format!("relay:{MACHINE}")).await.unwrap();
    assert_eq!(tokens.calls.load(Ordering::SeqCst), calls, "max-age hit");
    for id in ["direct:127.0.0.1:1", "local:nope", "some-name"] {
        assert_eq!(
            spaces.find(id).await.unwrap_err().tag(),
            "not_found",
            "{id}"
        );
    }
    assert_eq!(tokens.calls.load(Ordering::SeqCst), calls, "non-relay");
    let second = "abcdef0123456789";
    cua_host::RelayClient::new(&relay.url)
        .unwrap()
        .register(
            "owner",
            &cua_host::relay::RegisterRequest {
                id: second.into(),
                name: "second".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(spaces.find(&format!("relay:{second}")).await.is_ok());
    assert_eq!(tokens.calls.load(Ordering::SeqCst), calls + 1, "late join");
    *tokens.current.lock().unwrap() = "bad".into();
    assert_eq!(
        spaces
            .find("relay:ffffffffffffffff")
            .await
            .unwrap_err()
            .tag(),
        "unauthenticated"
    );
}

#[tokio::test]
async fn discovery_errors_do_not_expose_provider_payloads() {
    struct UnsafeError;
    #[async_trait::async_trait]
    impl AccountTokens for UnsafeError {
        async fn access_token(&self) -> cua_host::Result<String> {
            Err(cua_host::Error::Relay(format!(
                "https://user:secret@example.invalid/?token=secret {}",
                "untrusted".repeat(1000)
            )))
        }
    }
    let home = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder()
        .home(home.path())
        .relay(RelayAccount::new(
            "http://127.0.0.1:1",
            Arc::new(UnsafeError),
        ))
        .build();
    let error = spaces.list_all().await.unwrap_err();
    assert_eq!(error.tag(), "relay");
    assert_eq!(
        error.to_string(),
        "relay: Could not refresh relay computers."
    );
}

/// Signed out (no account at all, the normal state of many hosts) lists
/// this machine's own Spaces and drops the machines of the account that
/// signed out, while a refused sign-in stays an error.
#[tokio::test]
async fn signed_out_lists_this_machines_spaces() {
    struct SignOut {
        token: std::sync::Mutex<Option<String>>,
    }
    #[async_trait::async_trait]
    impl AccountTokens for SignOut {
        async fn access_token(&self) -> cua_host::Result<String> {
            self.token
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| cua_host::Error::Unauthenticated("not signed in".into()))
        }
        async fn signed_in(&self) -> bool {
            self.token.lock().unwrap().is_some()
        }
    }
    let relay = FakeRelay::start().await;
    relay.add_account("owner", "owner", None);
    cua_host::RelayClient::new(&relay.url)
        .unwrap()
        .register(
            "owner",
            &cua_host::relay::RegisterRequest {
                id: MACHINE.into(),
                name: "studio".into(),
                allow: vec![],
                host: None,
                meta: Default::default(),
            },
        )
        .await
        .unwrap();
    let home = tempfile::tempdir().unwrap();
    let tokens = Arc::new(SignOut {
        token: std::sync::Mutex::new(Some("owner".into())),
    });
    let spaces = Spaces::builder()
        .home(home.path())
        .relay(RelayAccount::new(&relay.url, tokens.clone()))
        .build();
    let direct = MockServer::start(MockAuth::default()).await;
    let local = spaces
        .add(&direct.url(), None, Some("registered".into()))
        .await
        .unwrap();
    assert_eq!(spaces.list_all().await.unwrap().len(), 2);

    *tokens.token.lock().unwrap() = None;
    let listed = spaces.list_all().await.unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].id, local.id);
    assert_eq!(
        spaces.list().unwrap().len(),
        1,
        "the account's machines are dropped"
    );

    // A configured account with nothing to present (`NoAccount`) knows of
    // no sign-out: it is refused like a revoked token, not an empty list.
    let none = Spaces::builder()
        .home(home.path())
        .relay(RelayAccount::new(&relay.url, Arc::new(cua_host::NoAccount)))
        .build();
    let err = none.list_all().await.unwrap_err();
    assert_eq!(err.tag(), "unauthenticated", "{err}");

    // Signed in again: the machines come back.
    *tokens.token.lock().unwrap() = Some("owner".into());
    assert_eq!(spaces.list_all().await.unwrap().len(), 2);
}

/// A relay deploy (the proxy in front of it answers 503 "no available
/// server" for a while) keeps the machines it listed a moment ago instead
/// of failing the whole Space list; with nothing listed before, or a
/// failure that is not a hiccup, the list fails as before.
#[tokio::test]
async fn a_relay_hiccup_lists_the_last_directory() {
    let relay = FakeRelay::start().await;
    relay.add_account("owner-token", "user-1", Some("ada@example.com"));
    cua_host::RelayClient::new(&relay.url)
        .unwrap()
        .register(
            "owner-token",
            &cua_host::relay::RegisterRequest {
                id: MACHINE.into(),
                name: "studio-mac".into(),
                allow: vec![],
                host: None,
                meta: Default::default(),
            },
        )
        .await
        .unwrap();
    let account = || RelayAccount::new(&relay.url, Arc::new(StaticToken("owner-token".into())));
    let home = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder().home(home.path()).relay(account()).build();
    assert_eq!(spaces.list_all().await.unwrap().len(), 1);

    relay.set_reads_down(true);
    let all = spaces.list_all().await.unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].id, format!("relay:{MACHINE}"));

    // Nothing listed before: the failure shows.
    let other = tempfile::tempdir().unwrap();
    let fresh = Spaces::builder()
        .home(other.path())
        .relay(account())
        .build();
    let err = fresh.list_all().await.unwrap_err();
    assert!(
        err.to_string()
            .contains("Could not refresh relay computers."),
        "{err}"
    );

    // Not a hiccup (a 500): the failure shows.
    relay.set_reads_down(false);
    relay.fail_reads(&[500]);
    assert!(spaces.list_all().await.is_err());
    assert_eq!(spaces.list_all().await.unwrap().len(), 1);
}
