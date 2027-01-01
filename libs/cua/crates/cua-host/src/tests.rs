//! Host flow against the fake relay and a fake service manager (temp
//! homes; nothing is installed).

use crate::preflight::SessionProbe;
use crate::service::FakeServiceManager;
use crate::testing::FakeRelay;
use crate::*;
use std::path::Path;
use std::sync::Arc;

struct Fixture {
    _dir: tempfile::TempDir,
    home: std::path::PathBuf,
    driver: std::path::PathBuf,
    manager: Arc<FakeServiceManager>,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join(".cua");
    let driver = dir.path().join("bundled-cua-spacesd");
    std::fs::write(&driver, b"#!/bin/sh\n").unwrap();
    Fixture {
        home,
        driver,
        manager: Arc::new(FakeServiceManager::default()),
        _dir: dir,
    }
}

impl Fixture {
    fn host(&self) -> Host {
        Host::new(&self.home).with_service_manager(self.manager.clone())
    }
    fn relay_opts(&self, url: &str) -> SetupOptions {
        let mut o = SetupOptions::relay(url);
        o.name = Some("mini".into());
        o.allow = vec!["friend@example.com".into()];
        o.driver_bin = Some(self.driver.clone());
        o
    }
}

#[tokio::test]
async fn relay_setup_registers_writes_policy_and_installs_the_service() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let f = fixture();
    let host = f.host();
    assert!(!host.status().await.unwrap().configured);

    let status = host
        .setup(f.relay_opts(&relay.url), &StaticToken("acct-token".into()))
        .await
        .unwrap();
    assert!(status.configured);
    assert_eq!(status.mode.as_deref(), Some("relay"));
    assert_eq!(status.name.as_deref(), Some("mini"));
    assert!(status.sharing);
    assert!(status.service.installed && status.service.running);
    assert_eq!(status.online, Some(false));
    assert!(status.error.is_none(), "{:?}", status.error);
    let id = status.machine_id.clone().unwrap();

    // Relay side: owned by the account, allowlist applied.
    let m = relay.machine(&id).unwrap();
    assert_eq!(m.owner.id, "user-1");
    assert_eq!(m.allow, vec!["friend@example.com".to_string()]);

    // Local side: machine token (0600), policy, id file, driver installed.
    let p = host.paths();
    assert_eq!(
        std::fs::read_to_string(p.machine_token()).unwrap().trim(),
        relay.machine_token(&id).unwrap()
    );
    let policy = host.policy().unwrap().unwrap();
    assert_eq!(policy.owner, "user-1");
    assert_eq!(policy.owner_email.as_deref(), Some("ada@example.com"));
    assert!(policy.sharing && policy.trust_relay_allowlist);
    assert_eq!(std::fs::read_to_string(&p.machine_id).unwrap().trim(), id);
    assert!(p.driver_bin().is_file());
    assert!(p.relay_jwks().is_file());

    // The service runs `join` with the machine token and policy files.
    let spec = f.manager.spec.lock().unwrap().clone().unwrap();
    assert_eq!(spec.program, p.driver_bin());
    let args = spec.args.join(" ");
    assert!(
        args.starts_with(&format!("join --relay {}", relay.url)),
        "{args}"
    );
    assert!(args.contains(&format!(
        "--relay-token-file {}",
        p.machine_token().display()
    )));
    assert!(args.contains(&format!("--host-policy {}", p.policy().display())));
    assert!(
        args.contains(&format!("--relay-jwks {}", p.relay_jwks().display())),
        "{args}"
    );
    assert!(args.contains(&format!("--machine-id-file {}", p.machine_id.display())));
    assert!(args.contains(&format!("--token-file {}", p.env_token().display())));

    // Presence: the relay reports who is connected.
    relay.set_online(&id, true, "0.1.0");
    relay.add_client(
        &id,
        ConnectedClient {
            id: "user-2".into(),
            email: Some("friend@example.com".into()),
            name: None,
            streams: 3,
            since: 1,
        },
    );
    let status = host.status().await.unwrap();
    assert_eq!(status.online, Some(true));
    assert_eq!(status.clients.len(), 1);

    // A relay client this machine logged only background probes and
    // thumbnails from (an app polling it) is not connected now; one that
    // opened something is.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let log = host.paths().access_log();
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    crate::access::write_log(
        &log,
        &[
            (
                now - 2_000,
                "relay",
                "friend@example.com (user-2)",
                "SystemService/Health (background)",
            ),
            (
                now - 1_000,
                "relay",
                "friend@example.com (user-2)",
                "ComputerService/Screenshot (thumbnail)",
            ),
        ],
    );
    assert!(host.status().await.unwrap().clients.is_empty());
    crate::access::write_log(
        &log,
        &[(
            now - 1_000,
            "relay",
            "friend@example.com (user-2)",
            "StreamService",
        )],
    );
    assert_eq!(host.status().await.unwrap().clients.len(), 1);
    std::fs::remove_file(&log).unwrap();

    // Stop sharing: relay cuts clients, policy refuses, service keeps running.
    let status = host.stop_sharing().await.unwrap();
    assert!(!status.sharing);
    assert!(status.clients.is_empty());
    assert!(!relay.machine(&id).unwrap().sharing);
    assert!(!host.policy().unwrap().unwrap().sharing);
    assert!(status.service.running);

    let status = host.start_sharing().await.unwrap();
    assert!(status.sharing && relay.machine(&id).unwrap().sharing);
    assert!(host.policy().unwrap().unwrap().sharing);

    // Rename + allowlist.
    let status = host
        .update(
            Some("studio".into()),
            Some(vec!["user-3".into()]),
            &StaticToken("acct-token".into()),
        )
        .await
        .unwrap();
    assert_eq!(status.name.as_deref(), Some("studio"));
    assert_eq!(
        relay.machine(&id).unwrap().allow,
        vec!["user-3".to_string()]
    );
    assert_eq!(
        host.policy().unwrap().unwrap().allow,
        vec!["user-3".to_string()]
    );

    // Re-running setup keeps the machine id, keeps the renamed display name
    // when no name is passed, and rotates the token.
    let old_token = relay.machine_token(&id).unwrap();
    let mut rerun_opts = f.relay_opts(&relay.url);
    rerun_opts.name = None;
    let again = host
        .setup(rerun_opts, &StaticToken("acct-token".into()))
        .await
        .unwrap();
    assert_eq!(again.machine_id.as_deref(), Some(id.as_str()));
    assert_eq!(again.name.as_deref(), Some("studio"));
    assert_ne!(relay.machine_token(&id).unwrap(), old_token);

    // Remove: relay forgets it, service uninstalled, host dir gone, id kept.
    host.remove().await.unwrap();
    assert!(relay.machine(&id).is_none());
    assert!(!p.dir.exists());
    assert!(p.machine_id.exists());
    assert!(!host.status().await.unwrap().configured);
    let calls = f.manager.calls.lock().unwrap().clone();
    assert_eq!(calls.last().map(String::as_str), Some("uninstall"));
}

#[tokio::test]
async fn relay_setup_needs_a_signed_in_account() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", None);
    let f = fixture();
    let err = f
        .host()
        .setup(f.relay_opts(&relay.url), &NoAccount)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Unauthenticated(_)), "{err}");
    let err = f
        .host()
        .setup(f.relay_opts(&relay.url), &StaticToken("wrong".into()))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Unauthenticated(_)), "{err}");
    assert!(
        f.manager.calls.lock().unwrap().is_empty(),
        "nothing installed"
    );
}

#[tokio::test]
async fn a_machine_id_owned_by_someone_else_conflicts() {
    let relay = FakeRelay::start().await;
    relay.add_account("a", "user-a", None);
    relay.add_account("b", "user-b", None);
    let f = fixture();
    f.host()
        .setup(f.relay_opts(&relay.url), &StaticToken("a".into()))
        .await
        .unwrap();
    let err = f
        .host()
        .setup(f.relay_opts(&relay.url), &StaticToken("b".into()))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Conflict(_)), "{err}");
}

#[tokio::test]
async fn direct_setup_serves_with_a_local_token_and_stop_stops_the_service() {
    let f = fixture();
    let host = f.host();
    let mut opts = SetupOptions::direct("10.1.2.3:3211".parse().unwrap());
    opts.driver_bin = Some(f.driver.clone());
    let status = host.setup(opts, &NoAccount).await.unwrap();
    assert_eq!(status.mode.as_deref(), Some("direct"));
    assert_eq!(status.direct_url.as_deref(), Some("http://10.1.2.3:3211"));
    let token_path = status.env_token_path.clone().unwrap();
    assert_eq!(token_path, host.paths().env_token().to_string_lossy());
    assert!(std::fs::read_to_string(&token_path).unwrap().trim().len() >= 32);
    assert!(status.sharing && status.online.is_none() && status.error.is_none());
    let spec = f.manager.spec.lock().unwrap().clone().unwrap();
    assert_eq!(&spec.args[..3], ["serve", "--listen", "10.1.2.3:3211"]);

    let stopped = host.stop_sharing().await.unwrap();
    assert!(!stopped.sharing && !stopped.service.running);
    let started = host.start_sharing().await.unwrap();
    assert!(started.sharing && started.service.running);
    // Names and allowlists are relay concepts.
    assert!(
        host.update(Some("x".into()), None, &NoAccount)
            .await
            .is_err()
    );
    host.remove().await.unwrap();
    assert!(!host.paths().dir.exists());
}

/// A direct host, set up and then stopped by its owner.
async fn stopped_direct_host(f: &Fixture) -> Host {
    let host = f.host();
    let mut opts = SetupOptions::direct("10.1.2.3:3211".parse().unwrap());
    opts.driver_bin = Some(f.driver.clone());
    host.setup(opts, &NoAccount).await.unwrap();
    host.stop_sharing().await.unwrap();
    f.manager.calls.lock().unwrap().clear();
    host
}

/// In direct mode only the service being down keeps clients out, and an
/// installed service starts again at the next login: a stop takes it out,
/// and starting puts it back.
#[tokio::test]
async fn a_stopped_direct_host_does_not_come_back_at_login() {
    let f = fixture();
    let host = stopped_direct_host(&f).await;
    let state = f.manager.state();
    assert!(!state.installed && !state.running, "{state:?}");
    // Stopping again does not ask the runner to stop what is gone, which
    // systemd and Windows answer with an error.
    host.stop_sharing().await.unwrap();
    let calls = f.manager.calls.lock().unwrap().clone();
    assert!(!calls.contains(&"stop".to_string()), "{calls:?}");

    let started = host.start_sharing().await.unwrap();
    assert!(started.sharing && started.service.installed && started.service.running);
}

/// Changing a setting of a stopped direct host does not install its
/// service; starting it runs it with the new settings.
#[tokio::test]
async fn a_settings_change_leaves_a_stopped_direct_host_uninstalled() {
    let f = fixture();
    let host = stopped_direct_host(&f).await;
    let change = HostSettingsChange {
        provide_spaces: Some(true),
        ..Default::default()
    };
    let status = host.configure(change).await.unwrap();
    assert!(!status.sharing);
    assert!(!f.manager.state().installed);

    host.start_sharing().await.unwrap();
    let spec = f.manager.spec.lock().unwrap().clone().unwrap();
    assert!(spec.args.iter().any(|a| a == "--direct-host-policy"));
}

/// Moving the service off an old name (every app update checks) does not
/// share a direct host its owner stopped, and takes out a service that a
/// stop by an older build left installed.
#[tokio::test]
async fn an_old_service_name_does_not_restart_a_stopped_direct_host() {
    let f = fixture();
    let host = stopped_direct_host(&f).await;
    *f.manager.legacy_names.lock().unwrap() = vec!["cua-spacesd-host-e9140ee2".into()];
    host.migrate_service_names().unwrap();
    let state = f.manager.state();
    assert!(!state.installed && !state.running, "{state:?}");

    // As an older build left it, started again by a login.
    let spec = host.service_spec(&host.config().unwrap().unwrap());
    f.manager.install(&spec).unwrap();
    f.manager.start().unwrap();
    host.migrate_service_names().unwrap();
    let state = f.manager.state();
    assert!(!state.installed && !state.running, "{state:?}");
}

#[tokio::test]
async fn relay_usage_is_none_where_the_relay_does_not_meter() {
    let relay = FakeRelay::start().await;
    relay.add_account("owner", "user-1", None);
    let f = fixture();
    let status = f
        .host()
        .setup(f.relay_opts(&relay.url), &StaticToken("owner".into()))
        .await
        .unwrap();
    let client = RelayClient::new(&relay.url).unwrap();
    assert_eq!(client.usage("owner").await.unwrap(), None);

    relay.set_usage(Some(serde_json::json!({
        "metered": true, "period": "2026-10", "plan": "free",
        "live_sessions": 2, "live_sessions_limit": 2, "hours_used": 20.5, "hours_limit": 20,
        "my_hours_used": 20.5, "soft_limit_reached": true, "reasons": ["sessions", "hours"],
        "upgrade_url": "https://cua.ai/pricing"
    })));
    let usage = client.usage("owner").await.unwrap().unwrap();
    assert!(usage.soft_limit_reached);
    assert_eq!(usage.live_sessions_limit, Some(2));
    assert_eq!(usage.reasons, ["sessions", "hours"]);
    assert!(usage.team.is_none());
    // Only people have an allowance: a machine token is refused.
    let machine_token = relay.machine_token(&status.machine_id.unwrap()).unwrap();
    assert!(matches!(
        client.usage(&machine_token).await.unwrap_err(),
        Error::PermissionDenied(_)
    ));
    assert!(matches!(
        client.usage("wrong").await.unwrap_err(),
        Error::Unauthenticated(_)
    ));
}

#[tokio::test]
async fn relay_directory_lists_owned_and_shared_machines() {
    let relay = FakeRelay::start().await;
    relay.add_account("owner", "user-1", Some("ada@example.com"));
    relay.add_account("friend", "user-2", Some("friend@example.com"));
    relay.add_account("stranger", "user-3", None);
    let f = fixture();
    let status = f
        .host()
        .setup(f.relay_opts(&relay.url), &StaticToken("owner".into()))
        .await
        .unwrap();
    let id = status.machine_id.unwrap();
    let client = RelayClient::new(&relay.url).unwrap();
    let mine = client.machines("owner").await.unwrap();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].role, "owner");
    assert_eq!(mine[0].url, format!("{}/m/{id}", relay.url));
    let shared = client.machines("friend").await.unwrap();
    assert_eq!(shared[0].role, "shared");
    assert!(shared[0].allow.is_empty(), "allowlist is owner-only");
    assert!(client.machines("stranger").await.unwrap().is_empty());
    assert!(matches!(
        client.machine("stranger", &id).await.unwrap_err(),
        Error::NotFound(_)
    ));
    assert!(matches!(
        client.stop_sharing("friend", &id).await.unwrap_err(),
        Error::PermissionDenied(_)
    ));
}

#[tokio::test]
async fn remove_reports_a_refused_unregister_after_the_local_cleanup() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let f = fixture();
    let host = f.host();
    let status = host
        .setup(f.relay_opts(&relay.url), &StaticToken("acct-token".into()))
        .await
        .unwrap();
    let id = status.machine_id.clone().unwrap();
    let p = host.paths();
    // A token the relay no longer accepts (revoked, or rotated elsewhere).
    std::fs::write(p.machine_token(), "not-the-machine-token").unwrap();

    let err = host.remove().await.unwrap_err();
    assert!(
        matches!(err, Error::Relay(ref m) if m.contains("removed locally")),
        "{err}"
    );
    // Removed here, but the relay still lists it: that is what the error says.
    assert!(!p.dir.exists());
    assert!(relay.machine(&id).is_some());
}

/// Uninstalling the app (CUA-1521): a machine that provides Spaces is taken
/// off the relay together with each Space's own relay machine, and nothing
/// is left to run; a plain remove still refuses while it provides Spaces.
#[tokio::test]
async fn remove_for_uninstall_unregisters_the_machine_and_its_spaces_from_the_relay() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let f = fixture();
    let host = f.host();
    let status = host
        .setup(f.relay_opts(&relay.url), &StaticToken("acct-token".into()))
        .await
        .unwrap();
    let id = status.machine_id.clone().unwrap();
    // A Space it provides, attached to the relay as its own machine.
    let reg = RelayClient::new(&relay.url)
        .unwrap()
        .register(
            "acct-token",
            &crate::relay::RegisterRequest {
                id: "space-0001".into(),
                name: "lin-local".into(),
                host: Some(id.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    crate::provided::save_provided(
        &host.paths().dir,
        &[crate::provided::ProvidedSpace {
            relay_machine: "space-0001".into(),
            local_space: "local:lin-local".into(),
            name: "lin-local".into(),
            machine_token: reg.machine_token,
            relay_url: relay.url.clone(),
            ..Default::default()
        }],
    )
    .unwrap();
    assert!(relay.machine("space-0001").is_some());

    assert!(matches!(
        host.remove().await.unwrap_err(),
        Error::InvalidArgument(_)
    ));
    assert!(
        relay.machine(&id).is_some(),
        "a refused remove changes nothing"
    );

    host.remove_for_uninstall().await.unwrap();
    assert!(relay.machine(&id).is_none(), "the host is off the relay");
    assert!(relay.machine("space-0001").is_none(), "so is its Space");
    assert!(!host.paths().dir.exists());
    assert!(!f.manager.state().installed, "the service is gone");
}

#[tokio::test]
async fn status_shows_recent_access_and_who_is_connected_in_direct_mode() {
    let f = fixture();
    let host = f.host();
    let mut opts = SetupOptions::direct("10.1.2.3:3211".parse().unwrap());
    opts.driver_bin = Some(f.driver.clone());
    let status = host.setup(opts, &NoAccount).await.unwrap();
    assert!(status.clients.is_empty() && status.recent_access.is_empty());

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    std::fs::create_dir_all(host.paths().access_log().parent().unwrap()).unwrap();
    crate::access::write_log(
        &host.paths().access_log(),
        &[
            (
                now - 3_600_000,
                "viewer",
                "Bob (viewer:bob)",
                "DesktopService",
            ),
            (now - 5_000, "token", "token", "ProcessService"),
        ],
    );
    let status = host.status().await.unwrap();
    assert_eq!(status.access_log_error, None);
    assert_eq!(status.recent_access.len(), 2);
    assert_eq!(status.recent_access[0].what, "ProcessService");
    // Only the recent caller counts as connected now.
    assert_eq!(status.clients.len(), 1, "{:?}", status.clients);
    assert_eq!(status.clients[0].name.as_deref(), Some("token"));

    // A tampered log is flagged, not shown as clean.
    let text = std::fs::read_to_string(host.paths().access_log()).unwrap();
    std::fs::write(host.paths().access_log(), text.replace("Bob", "Eve")).unwrap();
    assert!(host.status().await.unwrap().access_log_error.is_some());

    // Background probes and thumbnails, however recent, are not a
    // connection; they stay in the log.
    crate::access::write_log(
        &host.paths().access_log(),
        &[
            (
                now - 9_000,
                "relay",
                "Mac mini (acct-1)",
                "SystemService/Health (background)",
            ),
            (
                now - 8_000,
                "relay",
                "Mac mini (acct-1)",
                "ComputerService/Screenshot (thumbnail)",
            ),
            (
                now - 7_000,
                "token",
                "token",
                "SystemService/GetCapabilities (background)",
            ),
        ],
    );
    let status = host.status().await.unwrap();
    assert!(status.clients.is_empty(), "{:?}", status.clients);
    assert_eq!(status.recent_access.len(), 3);
}

/// Every file under `dir`, recursively.
fn files_under(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p);
            }
        }
    }
    out
}

/// Hosting is least-privilege: the account session is used for the
/// registration call only; the host keeps its machine token, never an
/// account token, refresh token or client-device key, and the service it
/// installs gets none either.
#[tokio::test]
async fn setup_leaves_only_the_machine_credential_on_the_host() {
    let relay = FakeRelay::start().await;
    let account_token = "acct-SECRET-session-token";
    relay.add_account(account_token, "user-1", Some("ada@example.com"));
    let f = fixture();
    let host = f.host();
    let status = host
        .setup(f.relay_opts(&relay.url), &StaticToken(account_token.into()))
        .await
        .unwrap();
    let id = status.machine_id.unwrap();
    for file in files_under(&f.home) {
        let bytes = std::fs::read(&file).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains(account_token),
            "{} holds the account token",
            file.display()
        );
        let name = file.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            !["credentials.json", "session.json", "device-key"].contains(&name.as_str()),
            "setup wrote {}",
            file.display()
        );
    }
    let spec = f.manager.spec.lock().unwrap().clone().unwrap();
    let rendered = format!("{:?} {:?}", spec.args, spec.env);
    assert!(!rendered.contains(account_token), "{rendered}");
    assert!(spec.args.iter().any(|a| a.ends_with("machine-token")));
    // Hosting never enrolls this machine as a client device.
    assert_eq!(relay.device_count("user-1"), 0);

    // With the stored machine token the host reaches only its own record.
    let token = std::fs::read_to_string(host.paths().machine_token()).unwrap();
    let client = RelayClient::new(&relay.url).unwrap();
    assert!(client.machine(token.trim(), &id).await.is_ok());
    assert!(client.machines(token.trim()).await.is_err());
    assert!(
        client
            .patch(
                token.trim(),
                &id,
                &MachinePatch {
                    allow: Some(vec!["mallory@example.com".into()]),
                    ..Default::default()
                }
            )
            .await
            .is_err()
    );

    // Re-running setup rotates the machine token without leaving the
    // session behind either.
    host.setup(f.relay_opts(&relay.url), &StaticToken(account_token.into()))
        .await
        .unwrap();
    let rotated = std::fs::read_to_string(host.paths().machine_token()).unwrap();
    assert_ne!(rotated, token);
    assert_eq!(relay.machine_token(&id).as_deref(), Some(rotated.trim()));
}

/// A device on its own machine (named after the device).
fn device(relay: &FakeRelay, token: &str, name: &str) -> (DeviceAuth, Arc<MemoryKeySlot>) {
    let slot = Arc::new(MemoryKeySlot::default());
    let auth = DeviceAuth::new(
        &relay.url,
        Arc::new(StaticToken(token.into())),
        slot.clone(),
        name,
    )
    .unwrap()
    .with_machine_id(Some(format!("machine-of-{name}")));
    (auth, slot)
}

/// A client device enrolls with a second factor (a fresh sign-in, else an
/// approval by code from an enrolled device), then proves its key per session; the relay's machine API
/// needs that session, not just the account token.
#[tokio::test]
async fn devices_enroll_with_a_second_factor_and_gate_the_machine_api() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct", "user-1", Some("ada@example.com"));
    relay.require_devices(true);
    let client = RelayClient::new(&relay.url).unwrap();
    // The account token alone no longer lists machines.
    assert!(matches!(
        client.machines("acct").await,
        Err(Error::PermissionDenied(_))
    ));

    let (laptop, laptop_slot) = device(&relay, "acct", "laptop");
    assert!(laptop.try_session().await.is_none());
    // Without a fresh sign-in the first device waits for an approval.
    let pending = laptop.enroll().await.unwrap();
    assert_eq!(pending.device.state, DeviceState::Pending);
    assert!(pending.code.is_some());
    assert!(laptop_slot.load().unwrap().is_some());
    relay.fresh_sign_in("user-1");
    let enrolled = laptop.enroll().await.unwrap();
    assert_eq!(enrolled.device.state, DeviceState::Enrolled);
    let session = laptop.session().await.unwrap();
    // Cached until it nears expiry.
    assert_eq!(laptop.session().await.unwrap(), session);
    let machines = client
        .clone()
        .with_device_session(Some(session.clone()))
        .machines("acct")
        .await;
    assert!(machines.is_ok(), "{machines:?}");

    // A second device on a long-lived session shows a code; the laptop
    // approves it.
    relay.stale_sign_in("user-1");
    let (phone, _) = device(&relay, "acct", "phone");
    let r = phone.enroll().await.unwrap();
    assert_eq!(r.device.state, DeviceState::Pending);
    assert!(phone.session().await.is_err());
    let approved = laptop.approve(r.code.as_deref(), None).await.unwrap();
    assert_eq!(approved.state, DeviceState::Enrolled);
    assert!(phone.session().await.is_ok());
    // A pending device cannot approve anything.
    let (tablet, _) = device(&relay, "acct", "tablet");
    let t = tablet.enroll().await.unwrap();
    assert!(tablet.approve(t.code.as_deref(), None).await.is_err());

    let list = laptop.devices().await.unwrap();
    assert_eq!(list.len(), 3);
    assert!(list.iter().any(|d| d.current && d.name == "laptop"));
    let phone_id = phone.device_id().unwrap().unwrap();
    assert_eq!(
        laptop.rename(&phone_id, "work phone").await.unwrap().name,
        "work phone"
    );
    // Revoking this device deletes its key.
    let laptop_id = laptop.device_id().unwrap().unwrap();
    phone.revoke(&laptop_id).await.unwrap();
    assert_eq!(relay.device_state(&laptop_id), Some(DeviceState::Revoked));
    laptop.reset_session().await;
    assert!(laptop.session().await.is_err());
    let phone_session = phone.session().await.unwrap();
    phone.revoke(&phone_id).await.unwrap();
    assert!(phone.key().unwrap().is_none());
    assert!(
        client
            .clone()
            .with_device_session(Some(phone_session))
            .machines("acct")
            .await
            .is_err()
    );
    let kinds: Vec<_> = tablet
        .audit(100)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert!(kinds.contains(&"device_revoked".to_string()), "{kinds:?}");
}

/// Regression test for relay.cua.ai locking out already-enrolled devices
/// right after the S9 hardening redeploy (cloud#7993): a relay restart
/// forgets every open device session at once (they live only in the
/// running process; see `cua_relay::devices::DeviceStore`), but a session
/// opened moments before still looks locally unexpired to `DeviceAuth`, so
/// it gets sent again and the relay refuses it ("do this from an enrolled
/// device" / the relay's `NOT_ENROLLED`). With the grace period that used
/// to follow a restart now zero (S3: `CUA_RELAY_DEVICE_GRACE_DAYS=0` by
/// default), that refusal used to reach the caller as a hard error for up
/// to the session's TTL, on a device the relay's own records still show as
/// enrolled. `DeviceAuth` must notice this specific refusal, forget the
/// stale session, and retry once with a freshly-signed one -- recovering
/// with no error ever reaching the caller.
#[tokio::test]
async fn a_relay_restart_forgets_sessions_but_the_client_recovers_transparently() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct", "user-1", Some("ada@example.com"));
    relay.require_devices(true);
    relay.fresh_sign_in("user-1");

    let (laptop, _) = device(&relay, "acct", "laptop");
    let enrolled = laptop.enroll().await.unwrap();
    assert_eq!(enrolled.device.state, DeviceState::Enrolled);
    let session_before = laptop.session().await.unwrap();

    // A second device, enrolled the way the incident's device was: a
    // one-time code approved from the already-enrolled laptop.
    relay.stale_sign_in("user-1");
    let (phone, _) = device(&relay, "acct", "phone");
    let pending = phone.enroll().await.unwrap();
    assert_eq!(pending.device.state, DeviceState::Pending);
    let code = pending.code.unwrap();
    let approved = laptop
        .approve(Some(&code), None)
        .await
        .expect("the laptop approves the phone's code");
    assert_eq!(approved.state, DeviceState::Enrolled);
    let phone_session_before = phone.session().await.unwrap();

    // Simulate the production redeploy: the relay process restarts.
    // Devices, machines and audit history (all persisted) are untouched;
    // only the in-memory session map is gone.
    relay.forget_sessions();

    // Both devices' cached sessions still look locally valid (nowhere near
    // their claimed expiry) -- this is exactly the gap a relay restart
    // opens.
    assert_eq!(laptop.session().await.unwrap(), session_before);
    assert_eq!(phone.session().await.unwrap(), phone_session_before);

    // An operation that hard-requires a live session (`approve`/`rename`/
    // `revoke`, never covered by the grace period) must still succeed: the
    // first attempt's session is refused, and `DeviceAuth` retries with a
    // fresh one before this call ever returns to its caller.
    let phone_id = phone.device_id().unwrap().unwrap();
    let renamed = laptop
        .rename(&phone_id, "work phone")
        .await
        .expect("a stale post-restart session must not surface as a hard error");
    assert_eq!(renamed.name, "work phone");

    // The retry replaced the stale session with a genuinely fresh one.
    let session_after = laptop.session().await.unwrap();
    assert_ne!(session_after, session_before);

    // The same self-healing covers the device whose session was rejected,
    // not just the caller's.
    relay.forget_sessions();
    assert_eq!(phone.session().await.unwrap(), phone_session_before);
    let revoked = phone
        .revoke(&phone_id)
        .await
        .expect("revoke must self-heal a stale post-restart session too");
    assert_eq!(revoked.state, DeviceState::Revoked);
}

/// The fake relay audits machine access as the real one does: by device,
/// at most once per interval, and flags access without an enrolled device.
/// Devices report their platform, and a revoked key is replaced on enroll.
#[tokio::test]
async fn machine_access_is_audited_by_device_and_platform_is_reported() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct", "user-1", None);
    relay.set_enforce_after(1_900_000_000);
    let client = RelayClient::new(&relay.url).unwrap();
    client
        .register(
            "acct",
            &crate::relay::RegisterRequest {
                id: "0123abcd4567ef89".into(),
                name: "studio".into(),
                allow: vec![],
                host: None,
                meta: Default::default(),
            },
        )
        .await
        .unwrap();
    let (laptop, _) = device(&relay, "acct", "laptop");
    let enrolled = laptop.enroll().await.unwrap();
    assert_eq!(enrolled.device.platform, crate::device_platform());
    let listing = laptop.listing().await.unwrap();
    assert_eq!(listing.enforce_after, 1_900_000_000);
    assert!(listing.devices[0].enrolled_until.is_some());
    let session = laptop.session().await.unwrap();
    let http = reqwest::Client::new();
    let open = |session: Option<&str>| {
        let mut r = http
            .get(format!("{}/m/0123abcd4567ef89/spacesd.v1/Info", relay.url))
            .bearer_auth("acct");
        if let Some(s) = session {
            r = r.header(crate::relay::DEVICE_SESSION_HEADER, s);
        }
        r.send()
    };
    open(Some(&session)).await.unwrap();
    open(Some(&session)).await.unwrap();
    open(None).await.unwrap();
    let access: Vec<_> = laptop
        .audit(100)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "machine_access")
        .collect();
    assert_eq!(access.len(), 2, "{access:?}");
    assert_eq!(access[0].device, laptop.device_id().unwrap());
    assert_eq!(access[0].machine.as_deref(), Some("0123abcd4567ef89"));
    assert_eq!(access[1].subject.as_deref(), Some("unenrolled device"));
    // Revoked by another device: enrolling again makes a new key instead
    // of failing on the revoked one.
    let (phone, _) = device(&relay, "acct", "phone");
    phone.enroll().await.unwrap();
    let old = phone.device_id().unwrap().unwrap();
    laptop.revoke(&old).await.unwrap();
    let again = phone.enroll().await.unwrap();
    assert_ne!(again.device.id, old);
    assert_eq!(again.device.state, DeviceState::Pending);
    assert!(again.code.is_some());
}

#[test]
fn file_key_slot_is_owner_only_and_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let slot = FileKeySlot(dir.path().join("keys/device-key"));
    assert!(slot.load().unwrap().is_none());
    let (key, pkcs8) = DeviceKey::generate().unwrap();
    slot.save(&pkcs8).unwrap();
    let loaded = DeviceKey::from_pkcs8(&slot.load().unwrap().unwrap()).unwrap();
    assert_eq!(loaded.id(), key.id());
    assert!(key.id().starts_with("dev_") && key.id().len() == 28);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&slot.0).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    assert!(slot.clear().unwrap());
    assert!(!slot.clear().unwrap());
}

/// A spare machine: its desktop is not a Space (the driver runs without
/// its desktop services), it provides Spaces, and the policy names the
/// daemon that creates them. Settings change later with `configure`, and
/// every change is in the Spaces audit.
#[tokio::test]
async fn a_spare_machine_provides_spaces_without_its_desktop() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let f = fixture();
    let host = f.host();
    let mut opts = f.relay_opts(&relay.url).profile(HostProfile::Spare);
    opts.cua_bin = Some("/opt/cua/bin/cua".into());
    let status = host
        .setup(opts, &StaticToken("acct-token".into()))
        .await
        .unwrap();
    assert!(!status.share_desktop && status.provide_spaces);
    assert_eq!(status.max_spaces, provided::DEFAULT_MAX_SPACES);
    assert_eq!(status.max_macos_vms, provided::MACOS_VM_LICENSE_LIMIT);
    let spec = f.manager.spec.lock().unwrap().clone().unwrap();
    for flag in ["--no-desktop", "--no-driver", "--no-mcp"] {
        assert!(
            spec.args.iter().any(|a| a == flag),
            "{flag}: {:?}",
            spec.args
        );
    }
    // Keeping the screen private never turns off the Cua Driver this Mac's
    // own coding agents use (cua-spacesd runs it whatever the flags say).
    assert!(
        !spec
            .env
            .iter()
            .any(|(k, _)| k == "CUA_SPACESD_EMBEDDED_DRIVER"),
        "{:?}",
        spec.env
    );
    let policy = host.policy().unwrap().unwrap();
    assert!(!policy.share_desktop && policy.provide_spaces);
    let daemon = policy.spaces_daemon.clone().unwrap();
    assert_eq!(daemon.socket, f.home.join("cua.sock").to_string_lossy());
    assert_eq!(daemon.cua_home, f.home.to_string_lossy());
    assert_eq!(daemon.cua_bin.as_deref(), Some("/opt/cua/bin/cua"));
    assert_eq!(status.spaces_audit[0].action, "config");
    assert!(
        status.spaces_audit[0]
            .detail
            .contains("share_desktop=off provide_spaces=on")
    );

    // Sharing the desktop again restarts the service with its desktop.
    let calls = f.manager.calls.lock().unwrap().len();
    let status = host
        .configure(HostSettingsChange {
            share_desktop: Some(true),
            max_spaces: Some(6),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(status.share_desktop && status.provide_spaces);
    assert_eq!(status.max_spaces, 6);
    let spec = f.manager.spec.lock().unwrap().clone().unwrap();
    assert!(!spec.args.iter().any(|a| a == "--no-desktop"));
    assert!(f.manager.calls.lock().unwrap().len() > calls, "reinstalled");
    assert!(host.policy().unwrap().unwrap().share_desktop);
    assert_eq!(status.spaces_audit.len(), 2);

    // Apple's license caps macOS VMs at two (both settings off is allowed:
    // see `both_settings_off_stops_relay_sharing_and_one_on_can_resume`).
    let e = host
        .configure(HostSettingsChange {
            max_macos_vms: Some(3),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(e.to_string().contains("Apple"), "{e}");
}

/// Setting up again (to rename the computer, say) keeps the limits the owner
/// set with `cua host config` and the share edges the daemon joined; naming a
/// limit changes that one.
#[tokio::test]
async fn setting_up_again_keeps_the_owners_limits() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    for direct in [false, true] {
        let f = fixture();
        let host = f.host();
        let mut opts = f.relay_opts(&relay.url);
        if direct {
            opts.mode = HostMode::Direct {
                listen: "127.0.0.1:3211".parse().unwrap(),
            };
        }
        opts.provide_spaces = Some(true);
        let token = StaticToken("acct-token".into());
        host.setup(opts.clone(), &token).await.unwrap();
        host.configure(HostSettingsChange {
            max_spaces: Some(6),
            max_macos_vms: Some(1),
            max_memory_gb: Some(32),
            max_disk_gb: Some(200),
            max_run_minutes: Some(480),
            ..Default::default()
        })
        .await
        .unwrap();
        host.set_share_edges(&[("wss://e.example".into(), "t".into())])
            .unwrap();
        let edges = host.policy().unwrap().unwrap().edges;
        assert_eq!(edges.len(), 1);

        host.setup(opts.clone(), &token).await.unwrap();
        let limits = |p: &HostPolicy| {
            (
                p.max_spaces,
                p.max_macos_vms,
                p.max_memory_gb,
                p.max_disk_gb,
                p.max_run_minutes,
            )
        };
        let policy = host.policy().unwrap().unwrap();
        assert_eq!(limits(&policy), (6, 1, 32, 200, 480), "direct={direct}");
        assert_eq!(policy.edges, edges, "direct={direct}");
        assert!(
            policy.shares && policy.shares_gateway.is_some(),
            "the edges reach nothing without the gateway"
        );

        opts.max_memory_gb = Some(0);
        host.setup(opts, &token).await.unwrap();
        let policy = host.policy().unwrap().unwrap();
        assert_eq!(limits(&policy), (6, 1, 0, 200, 480), "direct={direct}");
    }
}

fn spec_args(f: &Fixture) -> Vec<String> {
    f.manager.spec.lock().unwrap().clone().unwrap().args
}

/// A direct host provides Spaces without the relay: the env token holder
/// owns the policy (four Spaces, two macOS VMs), the driver serves
/// HostSpacesService from it, setup prints how a laptop adds the host, and
/// a public listen address needs --allow-any-address.
#[tokio::test]
async fn direct_mode_hosts_spaces_with_a_local_policy() {
    let f = fixture();
    let host = f.host();
    // A spare machine reached by its Tailscale address.
    let mut opts =
        SetupOptions::direct("100.101.102.103:3211".parse().unwrap()).profile(HostProfile::Spare);
    opts.driver_bin = Some(f.driver.clone());
    opts.name = Some("Mac mini (spare)".into());
    let status = host.setup(opts.clone(), &NoAccount).await.unwrap();
    assert_eq!(status.mode.as_deref(), Some("direct"));
    assert!(!status.share_desktop && status.provide_spaces);
    assert_eq!((status.max_spaces, status.max_macos_vms), (4, 2));
    let policy = host.policy().unwrap().unwrap();
    assert_eq!(policy.owner, "local");
    assert!(policy.provide_spaces && !policy.share_desktop);
    assert!(!policy.trust_relay_allowlist);
    assert!(policy.spaces_daemon.is_some());
    let direct = policy.direct.clone().unwrap();
    assert_eq!(direct.listen, "100.101.102.103:3211");
    assert!(!direct.allow_any_address);
    let args = spec_args(&f);
    assert_eq!(&args[..3], ["serve", "--listen", "100.101.102.103:3211"]);
    let i = args
        .iter()
        .position(|a| a == "--direct-host-policy")
        .expect("the driver serves HostSpacesService");
    assert_eq!(args[i + 1], host.paths().policy().to_string_lossy());
    assert!(args.iter().any(|a| a == "--no-desktop"), "{args:?}");
    // The command for the laptop: the address, the host and its token.
    let token = std::fs::read_to_string(host.paths().env_token()).unwrap();
    assert_eq!(
        host.pairing_command().unwrap().unwrap(),
        format!(
            "cua spaces add 100.101.102.103:3211 --host --name 'Mac mini (spare)' --token {}",
            token.trim()
        )
    );

    // Never a public address silently.
    let mut public = opts.clone();
    public.mode = HostMode::Direct {
        listen: "203.0.113.7:3211".parse().unwrap(),
    };
    let e = host.setup(public.clone(), &NoAccount).await.unwrap_err();
    assert!(
        matches!(e, Error::InvalidArgument(ref m) if m.contains("--allow-any-address")),
        "{e}"
    );
    public.allow_any_address = true;
    host.setup(public, &NoAccount).await.unwrap();
    assert!(
        host.policy()
            .unwrap()
            .unwrap()
            .direct
            .unwrap()
            .allow_any_address
    );
}

/// A direct host can also join a self-hosted relay in static-token mode
/// (a cluster node behind NAT): the driver joins the relay and serves its
/// direct listener with the same host policy, the relay token is a 0600
/// file, and setting up again without the relay removes it.
#[tokio::test]
async fn a_direct_host_also_joins_a_static_relay() {
    let f = fixture();
    let host = f.host();
    let mut opts =
        SetupOptions::direct("0.0.0.0:3211".parse().unwrap()).profile(HostProfile::Spare);
    opts.driver_bin = Some(f.driver.clone());
    opts.static_relay = Some(crate::StaticRelay {
        url: "http://relay.lan:8080/".into(),
        token: "relay-secret".into(),
    });
    host.setup(opts.clone(), &NoAccount).await.unwrap();
    let config = host.config().unwrap().unwrap();
    assert_eq!(config.mode, "direct");
    assert_eq!(
        config.static_relay.as_deref(),
        Some("http://relay.lan:8080")
    );
    let machine = config.machine_id.clone().unwrap();
    let args = spec_args(&f);
    assert_eq!(&args[..3], ["join", "--relay", "http://relay.lan:8080"]);
    let at = |flag: &str| args[args.iter().position(|a| a == flag).unwrap() + 1].clone();
    assert_eq!(
        at("--relay-token-file"),
        host.paths().relay_token().to_string_lossy()
    );
    assert_eq!(at("--host-policy"), host.paths().policy().to_string_lossy());
    assert_eq!(at("--listen"), "0.0.0.0:3211");
    assert!(args.iter().any(|a| a == "--token-file"));
    let token_file = host.paths().relay_token();
    assert_eq!(
        std::fs::read_to_string(&token_file).unwrap().trim(),
        "relay-secret"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&token_file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    assert!(host.policy().unwrap().unwrap().direct.is_some());
    // The same machine id when set up again; without the relay it serves.
    host.setup(opts.clone(), &NoAccount).await.unwrap();
    assert_eq!(host.config().unwrap().unwrap().machine_id.unwrap(), machine);
    opts.static_relay = None;
    host.setup(opts, &NoAccount).await.unwrap();
    assert_eq!(spec_args(&f)[0], "serve");
    assert!(!token_file.exists());
}

/// A direct desktop host runs its driver as before; turning Spaces on
/// writes the policy flag and restarts the driver with it.
#[tokio::test]
async fn a_direct_desktop_host_starts_providing_spaces() {
    let f = fixture();
    let host = f.host();
    let mut opts = SetupOptions::direct("10.1.2.3:3211".parse().unwrap());
    opts.driver_bin = Some(f.driver.clone());
    let status = host.setup(opts, &NoAccount).await.unwrap();
    assert!(status.share_desktop && !status.provide_spaces);
    assert!(!spec_args(&f).iter().any(|a| a == "--direct-host-policy"));
    // Relay hosts have no pairing command; this one does.
    assert!(host.pairing_command().unwrap().is_some());

    let status = host
        .configure(HostSettingsChange {
            provide_spaces: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(status.provide_spaces && status.share_desktop);
    assert!(spec_args(&f).iter().any(|a| a == "--direct-host-policy"));
    assert!(host.policy().unwrap().unwrap().provide_spaces);
    // The desktop off as well is a spare machine; both off stops sharing
    // (the direct service stops) and keeps the setup.
    let status = host
        .configure(HostSettingsChange {
            share_desktop: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(!status.share_desktop && status.provide_spaces);
    let status = host
        .configure(HostSettingsChange {
            provide_spaces: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(status.configured && !status.sharing && !status.service.running);
    let e = host.start_sharing().await.unwrap_err();
    assert!(matches!(e, Error::InvalidArgument(_)), "{e}");
}

/// Turning both settings off while sharing over the relay stops
/// advertising (the relay lists it as not sharing) and keeps the setup;
/// with one on again it shares again; a stop the owner asked for stays.
#[tokio::test]
async fn both_settings_off_stops_relay_sharing_and_one_on_can_resume() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", None);
    let f = fixture();
    let host = f.host();
    let status = host
        .setup(f.relay_opts(&relay.url), &StaticToken("acct-token".into()))
        .await
        .unwrap();
    let id = status.machine_id.clone().unwrap();
    assert!(relay.machine(&id).unwrap().sharing);
    host.configure(HostSettingsChange {
        share_desktop: Some(false),
        provide_spaces: Some(false),
        ..Default::default()
    })
    .await
    .unwrap();
    let status = host.status().await.unwrap();
    assert!(status.configured && !status.share_desktop && !status.provide_spaces);
    assert!(!status.sharing);
    assert!(
        !relay.machine(&id).unwrap().sharing,
        "the relay says not sharing"
    );
    assert!(!host.policy().unwrap().unwrap().sharing);
    assert!(host.start_sharing().await.is_err(), "nothing to share yet");

    // It stopped only because there was nothing to share: turning Spaces
    // on again shares again.
    let status = host
        .configure(HostSettingsChange {
            provide_spaces: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(status.sharing && status.service.running);
    assert!(relay.machine(&id).unwrap().sharing);

    // A stop the owner asked for stays through setting changes.
    host.stop_sharing().await.unwrap();
    host.configure(HostSettingsChange {
        share_desktop: Some(true),
        ..Default::default()
    })
    .await
    .unwrap();
    assert!(!host.status().await.unwrap().sharing, "stays stopped");
    assert!(!relay.machine(&id).unwrap().sharing);
    let status = host.start_sharing().await.unwrap();
    assert!(status.sharing);
}

/// A relay registration can name the host a Space belongs to; only an
/// account that can use that host may.
#[tokio::test]
async fn a_space_registers_under_its_host() {
    let relay = FakeRelay::start().await;
    relay.add_account("ada-token", "ada", Some("ada@example.com"));
    relay.add_account("eve-token", "eve", None);
    let client = RelayClient::new(&relay.url).unwrap();
    let host = client
        .register(
            "ada-token",
            &crate::relay::RegisterRequest {
                id: "hostmachine1".into(),
                name: "Mac mini (spare)".into(),
                allow: vec![],
                host: None,
                meta: Default::default(),
            },
        )
        .await
        .unwrap();
    let child = client
        .register(
            "ada-token",
            &crate::relay::RegisterRequest {
                id: "space-0001".into(),
                name: "space-0001".into(),
                allow: vec![],
                host: Some(host.machine.id.clone()),
                meta: Default::default(),
            },
        )
        .await
        .unwrap();
    assert_eq!(child.machine.host.as_deref(), Some("hostmachine1"));
    let listed = client.machines("ada-token").await.unwrap();
    assert!(
        listed
            .iter()
            .any(|m| m.id == "space-0001" && m.host.as_deref() == Some("hostmachine1"))
    );
    // Not Eve's host.
    let e = client
        .register(
            "eve-token",
            &crate::relay::RegisterRequest {
                id: "space-0002".into(),
                name: "x".into(),
                allow: vec![],
                host: Some("hostmachine1".into()),
                meta: Default::default(),
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(e, Error::PermissionDenied(_)), "{e}");
}

/// A slot that also sees another build's copy of the key (the signed and
/// the unsigned app on one Mac).
#[derive(Default)]
struct TwoCopySlot {
    own: std::sync::Mutex<Option<Vec<u8>>>,
    other: std::sync::Mutex<Option<Vec<u8>>>,
}

impl KeySlot for TwoCopySlot {
    fn load(&self) -> crate::Result<Option<Vec<u8>>> {
        Ok(self.own.lock().unwrap().clone())
    }
    fn save(&self, pkcs8: &[u8]) -> crate::Result<()> {
        *self.own.lock().unwrap() = Some(pkcs8.to_vec());
        Ok(())
    }
    fn clear(&self) -> crate::Result<bool> {
        Ok(self.own.lock().unwrap().take().is_some())
    }
    fn alternate(&self) -> crate::Result<Option<Vec<u8>>> {
        Ok(self.other.lock().unwrap().clone())
    }
    fn adopt_alternate(&self) -> crate::Result<()> {
        let other = self.other.lock().unwrap().take();
        *self.own.lock().unwrap() = other;
        Ok(())
    }
    fn drop_alternate(&self) -> crate::Result<()> {
        *self.other.lock().unwrap() = None;
        Ok(())
    }
}

fn on_machine(relay: &FakeRelay, slot: Arc<dyn KeySlot>, name: &str, machine: &str) -> DeviceAuth {
    DeviceAuth::new(&relay.url, Arc::new(StaticToken("acct".into())), slot, name)
        .unwrap()
        .with_machine_id(Some(machine.into()))
}

/// Signing in again is enough: a fresh sign-in enrolls another device at
/// once, and a new key of the same machine replaces the old record. An
/// older relay still gets the approval code.
#[tokio::test]
async fn a_fresh_sign_in_enrolls_and_re_keys_this_machine() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct", "user-1", Some("ada@example.com"));
    relay.require_devices(true);
    relay.fresh_sign_in("user-1");
    let unsigned = on_machine(&relay, Arc::new(MemoryKeySlot::default()), "Mac", "mac-1");
    assert_eq!(
        unsigned.enroll().await.unwrap().device.state,
        DeviceState::Enrolled
    );
    let old = unsigned.device_id().unwrap().unwrap();

    // The signed build keeps its own key. On a long-lived session it waits.
    relay.stale_sign_in("user-1");
    let signed = on_machine(&relay, Arc::new(MemoryKeySlot::default()), "Mac", "mac-1");
    let r = signed.enroll().await.unwrap();
    assert_eq!(r.device.state, DeviceState::Pending);
    assert!(r.code.is_some());
    assert!(r.superseded.is_empty());
    // After a fresh sign-in it enrolls, replacing the old key's record.
    relay.fresh_sign_in("user-1");
    let r = signed.enroll_after_sign_in().await.unwrap();
    assert_eq!(r.device.state, DeviceState::Enrolled);
    assert_eq!(r.superseded, vec![old.clone()]);
    // The name the relay knows stays.
    assert_eq!(r.device.name, "Mac");
    assert_eq!(relay.superseded_by(&old), Some(r.device.id.clone()));
    let list = signed.devices().await.unwrap();
    assert_eq!(list.len(), 1, "{list:?}");
    assert!(unsigned.session().await.is_err());

    // A device that never enrolled gets its key on sign-in and the fresh
    // sign-in enrolls it under this device's name.
    let (fresh_device, slot) = device(&relay, "acct", "new");
    let r = fresh_device.enroll_after_sign_in().await.unwrap();
    assert_eq!(r.device.state, DeviceState::Enrolled);
    assert_eq!(r.device.name, "new");
    assert!(slot.load().unwrap().is_some());
    assert!(fresh_device.session().await.is_ok());

    // An older relay enrolls only an account's first device by sign-in:
    // the next one still gets its approval code.
    relay.legacy_enrollment(true);
    let (tablet, _) = device(&relay, "acct", "tablet");
    let r = tablet.enroll().await.unwrap();
    assert_eq!(r.device.state, DeviceState::Pending);
    assert!(r.code.is_some());
    // Approving it by id (what `cua devices approve dev_…` sends) works
    // there too, and an unknown code says how to approve instead.
    let tablet_id = tablet.device_id().unwrap().unwrap();
    let e = signed.approve(Some("ZZZZ-ZZZZ"), None).await.unwrap_err();
    assert!(e.to_string().contains("approve by id"), "{e}");
    let approved = signed.approve(Some(&tablet_id), None).await.unwrap();
    assert_eq!(approved.state, DeviceState::Enrolled);
}

/// Signing in as another account on a computer whose device key belongs to
/// the previous account enrolls with a new key instead of failing.
#[tokio::test]
async fn sign_in_as_another_account_replaces_the_key_of_the_previous_one() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-a", "user-a", Some("a@example.com"));
    relay.add_account("acct-b", "user-b", Some("b@example.com"));
    relay.require_devices(true);
    relay.fresh_sign_in("user-a");
    relay.fresh_sign_in("user-b");
    let slot = Arc::new(MemoryKeySlot::default());
    let on_this_mac = |token: &str| {
        DeviceAuth::new(
            &relay.url,
            Arc::new(StaticToken(token.into())),
            slot.clone(),
            "Mac",
        )
        .unwrap()
        .with_machine_id(Some("mac-1".into()))
    };
    let as_a = on_this_mac("acct-a");
    as_a.enroll_after_sign_in().await.unwrap();
    let old = as_a.device_id().unwrap().unwrap();

    let as_b = on_this_mac("acct-b");
    let r = as_b.enroll_after_sign_in().await.unwrap();
    assert_eq!(r.device.state, DeviceState::Enrolled);
    assert_ne!(r.device.id, old);
    assert_eq!(r.device.name, "Mac");
    assert_eq!(as_b.device_id().unwrap().unwrap(), r.device.id);
    assert!(as_b.session().await.is_ok());
}

/// A computer whose key was revoked gets a new one on signing in, listed
/// under the computer's name and not as "Unnamed device".
#[tokio::test]
async fn a_sign_in_names_the_new_key_of_a_revoked_device() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct", "user-1", Some("ada@example.com"));
    relay.require_devices(true);
    relay.fresh_sign_in("user-1");
    let (laptop, _) = device(&relay, "acct", "laptop");
    laptop.enroll().await.unwrap();

    let mac = on_machine(&relay, Arc::new(MemoryKeySlot::default()), "Mac", "mac-1");
    let old = mac.enroll().await.unwrap().device.id;
    laptop.revoke(&old).await.unwrap();
    let r = mac.enroll_after_sign_in().await.unwrap();
    assert_ne!(r.device.id, old);
    assert_eq!(r.device.name, "Mac");
}

/// A key whose first registration never reached the relay (offline, say) has
/// no name there to keep.
#[tokio::test]
async fn a_sign_in_names_a_key_the_relay_never_saw() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct", "user-1", Some("ada@example.com"));
    relay.require_devices(true);
    relay.fresh_sign_in("user-1");
    let slot = Arc::new(MemoryKeySlot::default());
    let (_, pkcs8) = crate::device::DeviceKey::generate().unwrap();
    slot.save(&pkcs8).unwrap();
    let mini = on_machine(&relay, slot, "Mini", "mac-2");
    let r = mini.enroll_after_sign_in().await.unwrap();
    assert_eq!(r.device.name, "Mini");
    // A name the owner gave it stays.
    mini.rename(&r.device.id, "Studio").await.unwrap();
    let r = mini.enroll_after_sign_in().await.unwrap();
    assert_eq!(r.device.name, "Studio");
}

/// An account token that changes while the process lives (the daemon's
/// session, read per call).
struct SwitchableToken(std::sync::Mutex<String>);

#[async_trait::async_trait]
impl AccountTokens for SwitchableToken {
    async fn access_token(&self) -> Result<String> {
        Ok(self.0.lock().unwrap().clone())
    }

    async fn signed_in(&self) -> bool {
        true
    }
}

/// A long-running process (the daemon) holds a device session for the key
/// it started with. When the app enrolls this computer again for another
/// account with a new key, the daemon picks the new key up without a
/// restart instead of sending the old session.
#[tokio::test]
async fn a_running_daemon_follows_a_new_device_key_after_an_account_switch() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-a", "user-a", Some("a@example.com"));
    relay.add_account("acct-b", "user-b", Some("b@example.com"));
    relay.require_devices(true);
    relay.fresh_sign_in("user-a");
    relay.fresh_sign_in("user-b");
    let slot = Arc::new(MemoryKeySlot::default());
    let tokens = Arc::new(SwitchableToken(std::sync::Mutex::new("acct-a".into())));
    let device = |tokens: Arc<dyn AccountTokens>| {
        DeviceAuth::new(&relay.url, tokens, slot.clone(), "Mac")
            .unwrap()
            .with_machine_id(Some("mac-1".into()))
    };
    // The daemon started signed in as A, with a session open.
    let daemon = device(tokens.clone()).with_key_recheck(std::time::Duration::ZERO);
    daemon.enroll_after_sign_in().await.unwrap();
    let old_session = daemon.session().await.unwrap();
    let old_id = daemon.device_id().unwrap().unwrap();

    // The app signs in as B and enrolls with a new key (another process).
    let app = device(Arc::new(StaticToken("acct-b".into())));
    let enrolled = app.enroll_after_sign_in().await.unwrap();
    assert_ne!(enrolled.device.id, old_id);
    // The daemon's own session now reads as B.
    *tokens.0.lock().unwrap() = "acct-b".into();

    let session = daemon.session().await.unwrap();
    assert_ne!(session, old_session, "the old key's session is not reused");
    let listing = daemon.listing().await.unwrap();
    let current = listing.devices.iter().find(|d| d.current).unwrap();
    assert_eq!(current.id, enrolled.device.id);
    assert_eq!(daemon.device_id().unwrap().unwrap(), enrolled.device.id);
}

/// Two builds on one machine that each made a key end up with one: the key
/// the relay enrolled wins, the other's record is retired.
#[tokio::test]
async fn two_keys_on_one_machine_converge_on_the_enrolled_one() {
    for legacy in [false, true] {
        let relay = FakeRelay::start().await;
        relay.add_account("acct", "user-1", Some("ada@example.com"));
        relay.require_devices(true);
        relay.legacy_enrollment(legacy);
        // The unsigned build enrolled its key (now the signed build's
        // alternate: the file it left).
        relay.fresh_sign_in("user-1");
        let unsigned_slot = Arc::new(MemoryKeySlot::default());
        let unsigned = on_machine(&relay, unsigned_slot.clone(), "Mac", "mac-1");
        unsigned.enroll().await.unwrap();
        let enrolled_id = unsigned.device_id().unwrap().unwrap();
        // The signed build made its own key, pending on a stale session.
        relay.stale_sign_in("user-1");
        let slot = Arc::new(TwoCopySlot::default());
        let signed = on_machine(&relay, slot.clone(), "Mac", "mac-1");
        let r = signed.enroll().await.unwrap();
        assert_eq!(r.device.state, DeviceState::Pending);
        let orphan = r.device.id.clone();
        // Now it sees the unsigned build's key too.
        *slot.other.lock().unwrap() = unsigned_slot.load().unwrap();
        let r = signed.enroll().await.unwrap();
        assert_eq!(r.device.state, DeviceState::Enrolled, "legacy={legacy}");
        assert_eq!(r.device.id, enrolled_id);
        assert_eq!(
            signed.device_id().unwrap().as_deref(),
            Some(enrolled_id.as_str())
        );
        assert!(slot.other.lock().unwrap().is_none());
        // Its own pending key is retired, so nobody is asked to approve it.
        assert_eq!(relay.device_state(&orphan), Some(DeviceState::Revoked));
        assert!(signed.session().await.is_ok());
    }

    // The other way round: this build's key is enrolled, the leftover
    // copy is stale. The leftover's record is retired and the copy dropped.
    let relay = FakeRelay::start().await;
    relay.add_account("acct", "user-1", Some("ada@example.com"));
    relay.require_devices(true);
    relay.legacy_enrollment(true);
    relay.fresh_sign_in("user-1");
    let slot = Arc::new(TwoCopySlot::default());
    let this = on_machine(&relay, slot.clone(), "Mac", "mac-1");
    this.enroll().await.unwrap();
    relay.stale_sign_in("user-1");
    let leftover_slot = Arc::new(MemoryKeySlot::default());
    let leftover = on_machine(&relay, leftover_slot.clone(), "Mac", "mac-1");
    let pending = leftover.enroll().await.unwrap();
    *slot.other.lock().unwrap() = leftover_slot.load().unwrap();
    let r = this.enroll().await.unwrap();
    assert_eq!(r.device.state, DeviceState::Enrolled);
    assert_ne!(r.device.id, pending.device.id);
    assert_eq!(
        relay.device_state(&pending.device.id),
        Some(DeviceState::Revoked)
    );
    assert!(slot.other.lock().unwrap().is_none());
}

/// Machine metadata (what the registering client says: a Space in the
/// owner's own cloud, its provider and place) comes back in the listing.
#[tokio::test]
async fn machine_metadata_round_trips() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", None);
    let client = RelayClient::new(&relay.url).unwrap();
    let meta = std::collections::BTreeMap::from([
        ("cua.cloud.provider".to_string(), "aws".to_string()),
        (
            "cua.cloud.place".to_string(),
            "AWS \u{b7} us-west-2".to_string(),
        ),
    ]);
    let reg = client
        .register(
            "acct-token",
            &crate::relay::RegisterRequest {
                id: "cloud-00000000000000aa".into(),
                name: "box".into(),
                allow: vec![],
                host: None,
                meta: meta.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(reg.machine.meta, meta);
    let listed = client.machines("acct-token").await.unwrap();
    assert_eq!(listed[0].meta, meta);
    // A machine without it (and a relay that predates it) has none.
    let plain: crate::relay::Machine =
        serde_json::from_value(serde_json::json!({"id": "x", "name": "y"})).unwrap();
    assert!(plain.meta.is_empty());
}

// --------------------------------------------------------- macOS preflight

/// Wraps a [`FakeServiceManager`] to report [`RunnerKind::Launchd`]: the
/// fixture's own manager always reports `Process` so every test above
/// (none of them macOS-specific) never runs the preflight. These tests
/// need to look like the real macOS runner to exercise it.
struct AsLaunchd(Arc<FakeServiceManager>);

impl ServiceManager for AsLaunchd {
    fn kind(&self) -> RunnerKind {
        RunnerKind::Launchd
    }
    fn install(&self, spec: &ServiceSpec) -> Result<()> {
        self.0.install(spec)
    }
    fn start(&self) -> Result<()> {
        self.0.start()
    }
    fn stop(&self) -> Result<()> {
        self.0.stop()
    }
    fn uninstall(&self) -> Result<()> {
        self.0.uninstall()
    }
    fn state(&self) -> ServiceState {
        self.0.state()
    }
    fn port_free(&self, addr: std::net::SocketAddr, t: crate::ports::Transport) -> bool {
        self.0.port_free(addr, t)
    }
}

/// A [`SessionProbe`] that just answers whether a GUI session exists.
struct FakeProbe {
    gui: bool,
}

impl SessionProbe for FakeProbe {
    fn gui_session(&self, _uid: u32) -> bool {
        self.gui
    }
    fn console_user(&self) -> Option<String> {
        None
    }
    fn permission_status(&self, _driver_bin: &Path) -> Option<(bool, bool)> {
        None
    }
}

/// Setting up a machine over ssh with nobody logged in at the console must
/// not reach `launchctl bootstrap` (it would fail there, often with no
/// useful message): the preflight stops it first, before the service is
/// ever installed or started.
#[tokio::test]
async fn launchd_setup_refuses_without_a_gui_session() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let f = fixture();
    let manager = Arc::new(FakeServiceManager::default());
    let host = Host::new(&f.home)
        .with_service_manager(Arc::new(AsLaunchd(manager.clone())))
        .with_preflight_probe(Arc::new(FakeProbe { gui: false }));
    let err = host
        .setup(f.relay_opts(&relay.url), &StaticToken("acct-token".into()))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no GUI"), "{err}");
    assert!(
        manager.calls.lock().unwrap().is_empty(),
        "install/start must not run without a GUI session"
    );
    // Nothing was left half set up for `cua host status` to trip over.
    assert!(!host.status().await.unwrap().configured);
}

/// With a GUI session present, the launchd runner installs and starts as
/// usual: the preflight only stops the broken case.
#[tokio::test]
async fn launchd_setup_proceeds_with_a_gui_session() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let f = fixture();
    let manager = Arc::new(FakeServiceManager::default());
    let host = Host::new(&f.home)
        .with_service_manager(Arc::new(AsLaunchd(manager.clone())))
        .with_preflight_probe(Arc::new(FakeProbe { gui: true }));
    let status = host
        .setup(f.relay_opts(&relay.url), &StaticToken("acct-token".into()))
        .await
        .unwrap();
    assert!(status.configured);
    assert!(status.service.installed && status.service.running);
    assert_eq!(
        manager.calls.lock().unwrap().as_slice(),
        ["install".to_string(), "start".to_string()]
    );
}

// ------------------------------------------------- recovery and permissions

/// A start that failed leaves the service down. Trying the same change
/// again (the app's Retry), or Resume sharing, starts it again instead of
/// only rewriting the settings.
#[tokio::test]
async fn retrying_a_change_starts_a_service_that_is_down() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let f = fixture();
    let host = f.host();
    host.setup(f.relay_opts(&relay.url), &StaticToken("acct-token".into()))
        .await
        .unwrap();
    f.manager.stop().unwrap();
    assert!(!host.status().await.unwrap().service.running);
    // The desktop is already on: no change, but the service is down.
    let status = host
        .configure(HostSettingsChange {
            share_desktop: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(status.service.running);

    f.manager.stop().unwrap();
    let status = host.start_sharing().await.unwrap();
    assert!(status.service.running);
}

/// Wraps a [`FakeServiceManager`] to report `kind: "windows-task"` so
/// `confirm_running` executes instead of taking the `"fake"` fast path.
struct ScriptedWindowsTask {
    inner: Arc<FakeServiceManager>,
    /// Once armed, the next `start()` sets `running` to stay `false` for this
    /// many `state()` polls before reporting `true` (models async `schtasks /Run`).
    next_pending_polls: std::sync::Mutex<Option<usize>>,
    active_pending_polls: std::sync::Mutex<usize>,
    /// Once armed, the next `start()` sets `running` to stay true for this
    /// many `state()` polls before dropping to `false`.
    next_running_polls: std::sync::Mutex<Option<usize>>,
    active_running_polls: std::sync::Mutex<Option<usize>>,
}

impl ScriptedWindowsTask {
    fn new(inner: Arc<FakeServiceManager>) -> Self {
        Self {
            inner,
            next_pending_polls: std::sync::Mutex::new(None),
            active_pending_polls: std::sync::Mutex::new(0),
            next_running_polls: std::sync::Mutex::new(None),
            active_running_polls: std::sync::Mutex::new(None),
        }
    }
    fn delay_next_start_by(&self, pending_polls: usize) {
        *self.next_pending_polls.lock().unwrap() = Some(pending_polls);
    }
    fn fail_next_start_after(&self, running_polls: usize) {
        *self.next_running_polls.lock().unwrap() = Some(running_polls);
    }
}

impl ServiceManager for ScriptedWindowsTask {
    fn kind(&self) -> RunnerKind {
        RunnerKind::WindowsTask
    }
    fn install(&self, spec: &ServiceSpec) -> Result<()> {
        self.inner.install(spec)
    }
    fn start(&self) -> Result<()> {
        self.inner.start()?;
        *self.active_pending_polls.lock().unwrap() =
            self.next_pending_polls.lock().unwrap().take().unwrap_or(0);
        if let Some(polls) = self.next_running_polls.lock().unwrap().take() {
            *self.active_running_polls.lock().unwrap() = Some(polls);
        }
        Ok(())
    }
    fn stop(&self) -> Result<()> {
        *self.active_pending_polls.lock().unwrap() = 0;
        *self.active_running_polls.lock().unwrap() = None;
        self.inner.stop()
    }
    fn uninstall(&self) -> Result<()> {
        *self.active_pending_polls.lock().unwrap() = 0;
        *self.active_running_polls.lock().unwrap() = None;
        self.inner.uninstall()
    }
    fn state(&self) -> ServiceState {
        let mut st = self.inner.state();
        st.kind = "windows-task".into();
        let mut pending = self.active_pending_polls.lock().unwrap();
        if *pending > 0 {
            *pending -= 1;
            st.running = false;
            return st;
        }
        drop(pending);
        let mut guard = self.active_running_polls.lock().unwrap();
        if let Some(remaining) = guard.as_mut() {
            if *remaining > 0 {
                *remaining -= 1;
                st.running = true;
            } else {
                st.running = false;
            }
        }
        st
    }
    fn port_free(&self, addr: std::net::SocketAddr, t: crate::ports::Transport) -> bool {
        self.inner.port_free(addr, t)
    }
}

#[tokio::test]
async fn start_sharing_direct_stops_service_when_confirm_running_fails() {
    use std::time::Duration;

    let f = fixture();
    let scripted = Arc::new(ScriptedWindowsTask::new(f.manager.clone()));
    let host = Host::new(&f.home)
        .with_service_manager(scripted.clone())
        .with_confirm_timing(Duration::ZERO, Duration::from_millis(3));
    let mut opts = SetupOptions::direct("10.1.2.3:3211".parse().unwrap());
    opts.driver_bin = Some(f.driver.clone());
    host.setup(opts, &NoAccount).await.unwrap();
    host.stop_sharing().await.unwrap();

    f.manager.calls.lock().unwrap().clear();
    scripted.fail_next_start_after(0);
    let err = host.start_sharing().await.unwrap_err();
    assert!(err.to_string().contains("did not start"), "{err}");
    assert_eq!(
        *f.manager.calls.lock().unwrap(),
        vec!["install", "start", "stop", "uninstall"]
    );
    assert!(!host.config().unwrap().unwrap().sharing);
    assert!(!host.status().await.unwrap().service.running);
}

#[tokio::test]
async fn start_sharing_relay_rolls_back_when_confirm_running_fails() {
    use std::time::Duration;

    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let f = fixture();
    let scripted = Arc::new(ScriptedWindowsTask::new(f.manager.clone()));
    let host = Host::new(&f.home)
        .with_service_manager(scripted.clone())
        .with_confirm_timing(Duration::ZERO, Duration::from_millis(3))
        .with_online_check(false);
    let status = host
        .setup(f.relay_opts(&relay.url), &StaticToken("acct-token".into()))
        .await
        .unwrap();
    let id = status.machine_id.unwrap();
    host.stop_sharing().await.unwrap();
    f.manager.stop().unwrap();
    assert!(!host.policy().unwrap().unwrap().sharing);
    assert!(!relay.machine(&id).unwrap().sharing);

    f.manager.calls.lock().unwrap().clear();
    // 2 running polls cover `kind` + initial `while !running`; the first settle
    // poll observes the driver exited.
    scripted.fail_next_start_after(2);
    let err = host.start_sharing().await.unwrap_err();
    assert!(err.to_string().contains("did not stay running"), "{err}");
    assert_eq!(
        *f.manager.calls.lock().unwrap(),
        vec!["install", "start", "stop"]
    );
    assert!(!host.config().unwrap().unwrap().sharing);
    assert!(!host.policy().unwrap().unwrap().sharing);
    assert!(!relay.machine(&id).unwrap().sharing);
    assert!(!host.status().await.unwrap().service.running);
}

#[tokio::test]
async fn start_sharing_relay_keeps_prior_sharing_flag_when_recovery_confirm_fails() {
    use std::time::Duration;

    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let f = fixture();
    let scripted = Arc::new(ScriptedWindowsTask::new(f.manager.clone()));
    let host = Host::new(&f.home)
        .with_service_manager(scripted.clone())
        .with_confirm_timing(Duration::ZERO, Duration::from_millis(3))
        .with_online_check(false);
    let status = host
        .setup(f.relay_opts(&relay.url), &StaticToken("acct-token".into()))
        .await
        .unwrap();
    let id = status.machine_id.unwrap();
    // Simulate a crashed service while sharing remained enabled.
    f.manager.stop().unwrap();
    f.manager.calls.lock().unwrap().clear();

    scripted.fail_next_start_after(0);
    let err = host.start_sharing().await.unwrap_err();
    assert!(err.to_string().contains("did not start"), "{err}");
    assert_eq!(
        *f.manager.calls.lock().unwrap(),
        vec!["install", "start", "stop"]
    );
    assert!(host.config().unwrap().unwrap().sharing);
    assert!(host.policy().unwrap().unwrap().sharing);
    assert!(relay.machine(&id).unwrap().sharing);
}

#[tokio::test]
async fn configure_waits_for_delayed_windows_start_before_returning_status() {
    use std::time::Duration;

    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let f = fixture();
    let scripted = Arc::new(ScriptedWindowsTask::new(f.manager.clone()));
    let host = Host::new(&f.home)
        .with_service_manager(scripted.clone())
        .with_confirm_timing(Duration::from_secs(2), Duration::from_millis(3))
        .with_online_check(false);
    let mut opts = f.relay_opts(&relay.url);
    opts.share_desktop = false;
    opts.provide_spaces = Some(true);
    host.setup(opts, &StaticToken("acct-token".into()))
        .await
        .unwrap();

    // Cover `kind` check + initial `while !running` poll before the driver PID appears.
    scripted.delay_next_start_by(2);
    let status = host
        .configure(HostSettingsChange {
            share_desktop: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(status.share_desktop);
    assert!(status.service.running);
}

#[tokio::test]
async fn configure_stops_service_when_confirm_running_fails() {
    use std::time::Duration;

    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let f = fixture();
    let scripted = Arc::new(ScriptedWindowsTask::new(f.manager.clone()));
    let host = Host::new(&f.home)
        .with_service_manager(scripted.clone())
        .with_confirm_timing(Duration::ZERO, Duration::from_millis(3))
        .with_online_check(false);
    let mut opts = f.relay_opts(&relay.url);
    opts.share_desktop = false;
    opts.provide_spaces = Some(true);
    host.setup(opts, &StaticToken("acct-token".into()))
        .await
        .unwrap();
    f.manager.calls.lock().unwrap().clear();

    // 2 running polls cover `kind` + initial `while !running`; first settle poll exits.
    scripted.fail_next_start_after(2);
    let err = host
        .configure(HostSettingsChange {
            share_desktop: Some(true),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("did not stay running"), "{err}");
    assert_eq!(
        *f.manager.calls.lock().unwrap(),
        vec!["install", "start", "stop"]
    );
    // Requested setting stays persisted so retry / Resume sharing brings it up.
    assert!(host.config().unwrap().unwrap().share_desktop);
    assert!(!host.status().await.unwrap().service.running);
}

#[tokio::test]
async fn resume_signed_in_keeps_paused_when_confirm_running_fails() {
    use std::time::Duration;

    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let f = fixture();
    let scripted = Arc::new(ScriptedWindowsTask::new(f.manager.clone()));
    let host = Host::new(&f.home)
        .with_service_manager(scripted.clone())
        .with_confirm_timing(Duration::ZERO, Duration::from_millis(3))
        .with_online_check(false);
    host.setup(f.relay_opts(&relay.url), &StaticToken("acct-token".into()))
        .await
        .unwrap();
    host.pause_signed_out().await.unwrap();
    f.manager.calls.lock().unwrap().clear();

    scripted.fail_next_start_after(0);
    let err = host.resume_signed_in("user-1").await.unwrap_err();
    assert!(err.to_string().contains("did not start"), "{err}");
    assert_eq!(
        *f.manager.calls.lock().unwrap(),
        vec!["install", "start", "stop"]
    );
    assert!(host.config().unwrap().unwrap().paused_signed_out);
    assert!(!host.policy().unwrap().unwrap().sharing);
}

/// A probe that reports the driver's permissions.
#[cfg(target_os = "macos")]
struct GrantsProbe(Option<(bool, bool)>);

#[cfg(target_os = "macos")]
impl SessionProbe for GrantsProbe {
    fn gui_session(&self, _uid: u32) -> bool {
        true
    }
    fn console_user(&self) -> Option<String> {
        None
    }
    fn permission_status(&self, _driver_bin: &Path) -> Option<(bool, bool)> {
        self.0
    }
}

/// "Grant in System Settings" lists only what the driver still lacks,
/// asked afresh on each status (a grant shows without a restart); when the
/// driver cannot say, every permission stays listed.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn status_lists_only_the_permissions_still_missing() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let f = fixture();
    f.host()
        .setup(f.relay_opts(&relay.url), &StaticToken("acct-token".into()))
        .await
        .unwrap();
    let with = |grants| f.host().with_preflight_probe(Arc::new(GrantsProbe(grants)));
    let ids = |s: HostStatus| s.permissions.into_iter().map(|p| p.id).collect::<Vec<_>>();
    assert_eq!(
        ids(with(None).status().await.unwrap()),
        ["screen-recording", "accessibility"]
    );
    assert_eq!(
        ids(with(Some((true, false))).status().await.unwrap()),
        ["accessibility"]
    );
    assert!(ids(with(Some((true, true))).status().await.unwrap()).is_empty());

    // A machine that only provides Spaces keeps its desktop private: it
    // asks for neither permission.
    let path = f.host().paths().config();
    let mut config: HostConfig = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config.share_desktop = false;
    config.provide_spaces = true;
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    assert!(ids(with(None).status().await.unwrap()).is_empty());
}

/// A pending device remembers its code: `enroll` shows the same code again
/// instead of registering anew (which would invalidate it), and forgets it
/// once enrolled.
#[tokio::test]
async fn a_pending_device_reuses_its_remembered_code() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct", "user-1", Some("ada@example.com"));
    relay.require_devices(true);
    relay.fresh_sign_in("user-1");
    let (laptop, _) = device(&relay, "acct", "laptop");
    laptop.enroll().await.unwrap();
    relay.stale_sign_in("user-1");
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("device-pending.json");
    let phone = on_machine(
        &relay,
        Arc::new(MemoryKeySlot::default()),
        "phone",
        "phone-1",
    )
    .with_pending_file(&file);
    assert!(phone.pending_code().is_none());
    let first = phone.enroll().await.unwrap();
    let code = first.code.clone().unwrap();
    assert_eq!(phone.pending_code().unwrap().code, code);
    let again = phone.enroll().await.unwrap();
    assert_eq!(again.device.state, DeviceState::Pending);
    assert_eq!(again.code.as_deref(), Some(code.as_str()));
    // The relay still takes the first code.
    let approved = laptop.approve(Some(&code), None).await.unwrap();
    assert_eq!(approved.state, DeviceState::Enrolled);
    // Enrolled: the next enroll registers (and forgets the code).
    let r = phone.enroll().await.unwrap();
    assert_eq!(r.device.state, DeviceState::Enrolled);
    assert!(phone.pending_code().is_none());
    assert!(!file.exists());
}

/// The flag wins; without it (and without `CUA_RELAY_URL`) the relay this
/// machine is set up with, else the default.
#[test]
fn relay_url_for_prefers_flag_then_env_then_host_config() {
    let home = tempfile::tempdir().unwrap();
    assert_eq!(
        crate::relay_url_for(Some(" https://flag.example "), home.path()),
        "https://flag.example"
    );
    let env = std::env::var("CUA_RELAY_URL")
        .ok()
        .filter(|u| !u.trim().is_empty());
    let expected_default = env
        .clone()
        .unwrap_or_else(|| crate::DEFAULT_RELAY_URL.into());
    assert_eq!(crate::relay_url_for(None, home.path()), expected_default);
    let host = Host::new(home.path());
    std::fs::create_dir_all(host.paths().config().parent().unwrap()).unwrap();
    let config = crate::HostConfig {
        relay_url: Some("https://host.example".into()),
        ..Default::default()
    };
    std::fs::write(host.paths().config(), serde_json::to_vec(&config).unwrap()).unwrap();
    assert_eq!(
        crate::relay_url_for(Some("  "), home.path()),
        env.unwrap_or_else(|| "https://host.example".into())
    );
}

/// Signing out stops relay sharing: the service leaves the relay and is
/// uninstalled (so it does not join again at login), the driver's policy
/// refuses relayed clients, and the setup stays. The owner signing back in
/// resumes it; another account cannot.
#[tokio::test]
async fn signing_out_pauses_relay_sharing_until_the_owner_signs_in() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let f = fixture();
    let host = f.host();
    let status = host
        .setup(f.relay_opts(&relay.url), &StaticToken("acct-token".into()))
        .await
        .unwrap();
    let id = status.machine_id.clone().unwrap();
    assert_eq!(status.owner.as_deref(), Some("user-1"));
    assert_eq!(status.owner_email.as_deref(), Some("ada@example.com"));
    assert!(!status.paused_signed_out);
    relay.set_online(&id, true, "0.1.0");
    let token_before = std::fs::read_to_string(host.paths().machine_token()).unwrap();

    f.manager.calls.lock().unwrap().clear();
    let paused = host.pause_signed_out().await.unwrap();
    // Relay attach stops: the join service is gone, not just stopped.
    assert_eq!(*f.manager.calls.lock().unwrap(), vec!["uninstall"]);
    assert!(!paused.service.installed && !paused.service.running);
    assert!(paused.paused_signed_out);
    assert!(!paused.sharing, "paused reads as not sharing");
    assert!(!host.policy().unwrap().unwrap().sharing);
    // The setup is kept to resume from.
    assert!(paused.configured);
    assert_eq!(paused.machine_id.as_deref(), Some(id.as_str()));
    assert_eq!(
        std::fs::read_to_string(host.paths().machine_token()).unwrap(),
        token_before
    );
    // Pausing twice is harmless.
    assert!(host.pause_signed_out().await.unwrap().paused_signed_out);

    // A settings change while paused never installs the service again.
    f.manager.calls.lock().unwrap().clear();
    host.configure(HostSettingsChange {
        provide_spaces: Some(true),
        ..Default::default()
    })
    .await
    .unwrap();
    assert!(f.manager.calls.lock().unwrap().is_empty());
    assert!(!f.manager.state().installed);

    // Another account cannot resume the old account's registration.
    let err = host.resume_signed_in("user-2").await.unwrap_err();
    assert!(err.to_string().contains("another Cua account"), "{err}");
    assert!(host.status().await.unwrap().paused_signed_out);
    assert!(!f.manager.state().running);

    // The owner can (by id or email).
    let resumed = host.resume_signed_in("ADA@example.com").await.unwrap();
    assert!(!resumed.paused_signed_out);
    assert!(resumed.service.installed && resumed.service.running);
    assert!(resumed.sharing);
    assert!(host.policy().unwrap().unwrap().sharing);
    let spec = f.manager.spec.lock().unwrap().clone().unwrap();
    assert!(spec.args.join(" ").starts_with("join --relay"));
}

/// A JWT-shaped account token whose `sub` is `user` (the host reads whose
/// token it is from it).
fn jwt(user: &str) -> String {
    use base64::Engine as _;
    let b = |v: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v);
    format!("{}.{}.sig", b("{}"), b(&format!(r#"{{"sub":"{user}"}}"#)))
}

/// A computer paused for another account joins the account that made a
/// pairing code (the app's "Use a code from another computer"): it is
/// registered again for that account, keeping its setup. A computer that
/// is not paused like that is left to a plain setup.
#[tokio::test]
async fn a_pairing_code_moves_a_paused_computer_to_the_codes_account() {
    let relay = FakeRelay::start().await;
    relay.add_account(&jwt("user-1"), "user-1", Some("ada@example.com"));
    relay.add_account(&jwt("user-2"), "user-2", Some("bob@example.com"));
    // Made on a computer already in user-2's account.
    let minted = RelayClient::new(&relay.url)
        .unwrap()
        .create_pairing_code(
            &jwt("user-2"),
            &crate::pairing::PairingCodeRequest::default(),
        )
        .await
        .unwrap()
        .code
        .unwrap();
    let code = crate::pairing::PairingCodeToken::parse(&minted).unwrap();
    let f = fixture();
    let host = f.host();
    let before = host
        .setup(f.relay_opts(&relay.url), &StaticToken(jwt("user-1")))
        .await
        .unwrap();
    let old_id = before.machine_id.clone().unwrap();

    // Sharing (not paused): nothing to move, a plain setup applies.
    assert!(host.rejoin_with_code(&code).await.unwrap().is_none());

    host.pause_signed_out().await.unwrap();
    let moved = host.rejoin_with_code(&code).await.unwrap().expect("moved");
    assert!(!moved.paused_signed_out);
    assert!(moved.service.installed && moved.service.running);
    assert_eq!(moved.owner.as_deref(), Some("user-2"));
    assert_ne!(moved.machine_id.as_deref(), Some(old_id.as_str()));
    assert_eq!(moved.name.as_deref(), Some("mini"));
    let on_relay = relay
        .machine(moved.machine_id.as_deref().unwrap())
        .expect("registered");
    assert_eq!(on_relay.owner.id, "user-2");
}

/// Signing in as another account re-registers this computer for it: a new
/// machine id and mesh key, while the name and the Provide Spaces setting
/// stay.
#[tokio::test]
async fn signing_in_as_another_account_registers_the_host_again() {
    let relay = FakeRelay::start().await;
    relay.add_account(&jwt("user-1"), "user-1", Some("ada@example.com"));
    relay.add_account(&jwt("user-2"), "user-2", Some("bob@example.com"));
    let f = fixture();
    let host = f.host();
    let mut opts = f.relay_opts(&relay.url);
    opts.provide_spaces = Some(true);
    let before = host.setup(opts, &StaticToken(jwt("user-1"))).await.unwrap();
    let old_id = before.machine_id.clone().unwrap();
    let old_token = std::fs::read_to_string(host.paths().machine_token()).unwrap();
    let mesh = host.paths().driver_data.join("mesh");
    std::fs::create_dir_all(&mesh).unwrap();
    std::fs::write(mesh.join("identity.json"), "{}").unwrap();
    host.pause_signed_out().await.unwrap();

    // The account that signed out is resumed as before.
    let same = host
        .resume_or_switch_account("user-1", &StaticToken(jwt("user-1")))
        .await
        .unwrap();
    assert_eq!(same.machine_id.as_deref(), Some(old_id.as_str()));
    host.pause_signed_out().await.unwrap();

    // Another account's sign-in moves it over, with no manual step.
    f.manager.calls.lock().unwrap().clear();
    let switched = host
        .resume_or_switch_account("user-2", &StaticToken(jwt("user-2")))
        .await
        .unwrap();
    assert!(!switched.paused_signed_out);
    assert!(switched.service.installed && switched.service.running);
    assert!(switched.sharing);
    assert_ne!(switched.machine_id.as_deref(), Some(old_id.as_str()));
    assert_eq!(switched.owner.as_deref(), Some("user-2"));
    assert_eq!(switched.name.as_deref(), Some("mini"));
    assert!(switched.provide_spaces, "the Provide Spaces setting stays");
    assert!(host.policy().unwrap().unwrap().provide_spaces);
    assert!(host.policy().unwrap().unwrap().allow.is_empty());
    assert_ne!(
        std::fs::read_to_string(host.paths().machine_token()).unwrap(),
        old_token
    );
    assert!(
        !mesh.join("identity.json").exists(),
        "the mesh key bound to the old account is dropped"
    );
    // The relay registered the new id to the new account.
    let on_relay = relay
        .machine(switched.machine_id.as_deref().unwrap())
        .expect("registered");
    assert_eq!(on_relay.owner.id, "user-2");

    // The previous account's record of this computer is kept for it.
    assert_eq!(
        relay.machine(&old_id).expect("kept").owner.id,
        "user-1",
        "the first account's registration stays"
    );

    // Signed in as the new owner again: a plain resume, no new machine.
    host.pause_signed_out().await.unwrap();
    let again = host
        .resume_or_switch_account("user-2", &StaticToken(jwt("user-2")))
        .await
        .unwrap();
    assert_eq!(again.machine_id, switched.machine_id);

    // Back to the first account: its own registration is reused (same
    // machine id, so what is tied to it stays), not a third machine.
    let back = host
        .resume_or_switch_account("user-1", &StaticToken(jwt("user-1")))
        .await
        .unwrap();
    assert_eq!(back.machine_id.as_deref(), Some(old_id.as_str()));
    assert_eq!(back.owner.as_deref(), Some("user-1"));
    assert_eq!(back.name.as_deref(), Some("mini"));
    assert!(back.provide_spaces && back.service.running);
    assert_eq!(
        relay
            .machine(switched.machine_id.as_deref().unwrap())
            .expect("the second account's is kept")
            .owner
            .id,
        "user-2"
    );

    // Removing the host unregisters every registration of this computer.
    host.remove().await.unwrap();
    assert!(relay.machine(&old_id).is_none());
    assert!(
        relay
            .machine(switched.machine_id.as_deref().unwrap())
            .is_none()
    );
}

/// A computer that still runs Spaces for the account that was signed in does
/// not hand them to another account: it stays paused (and says why) until
/// they are deleted, and then moves over.
#[tokio::test]
async fn a_switch_waits_while_spaces_run_for_the_previous_account() {
    let relay = FakeRelay::start().await;
    relay.add_account(&jwt("user-1"), "user-1", Some("ada@example.com"));
    relay.add_account(&jwt("user-2"), "user-2", Some("bob@example.com"));
    let f = fixture();
    let host = f.host();
    let before = host
        .setup(f.relay_opts(&relay.url), &StaticToken(jwt("user-1")))
        .await
        .unwrap();
    let space = crate::provided::ProvidedSpace {
        relay_machine: "space-1".into(),
        local_space: "local:one".into(),
        name: "one".into(),
        created_by_account: "user-1".into(),
        ..Default::default()
    };
    crate::provided::save_provided(&host.paths().dir, &[space]).unwrap();
    let as_b = StaticToken(jwt("user-2"));

    let err = host
        .resume_or_switch_account("user-2", &as_b)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("still runs 1 Space"), "{err}");
    let s = host.status().await.unwrap();
    assert!(
        s.paused_signed_out && !s.sharing,
        "the old account's access is closed"
    );
    assert_eq!(s.machine_id, before.machine_id, "nothing was re-registered");
    assert_eq!(host.provided_spaces().unwrap().len(), 1);

    crate::provided::save_provided(&host.paths().dir, &[]).unwrap();
    let s = host
        .resume_or_switch_account("user-2", &as_b)
        .await
        .unwrap();
    assert!(!s.paused_signed_out && s.sharing);
    assert_eq!(s.owner.as_deref(), Some("user-2"));
}

/// What the owner chose for sharing follows the host across accounts: it is
/// sent to the relay for the registration that takes over.
#[tokio::test]
async fn sharing_follows_the_hosts_choice_when_the_account_changes_back() {
    let relay = FakeRelay::start().await;
    relay.add_account(&jwt("user-1"), "user-1", Some("ada@example.com"));
    relay.add_account(&jwt("user-2"), "user-2", Some("bob@example.com"));
    let f = fixture();
    let host = f.host();
    let first = host
        .setup(f.relay_opts(&relay.url), &StaticToken(jwt("user-1")))
        .await
        .unwrap();
    host.stop_sharing().await.unwrap();
    let as_b = StaticToken(jwt("user-2"));
    host.resume_or_switch_account("user-2", &as_b)
        .await
        .unwrap();
    // As the second account sharing is turned on again.
    let started = host.start_sharing().await.unwrap();
    assert!(started.sharing);
    // Back to the first account: sharing is on there too (the host's
    // choice), not left stopped on its old registration.
    let back = host
        .resume_or_switch_account("user-1", &StaticToken(jwt("user-1")))
        .await
        .unwrap();
    assert_eq!(back.machine_id, first.machine_id);
    assert!(back.sharing);
    assert!(
        relay
            .machine(first.machine_id.as_deref().unwrap())
            .unwrap()
            .sharing
    );
}

/// A host the owner had stopped sharing stays stopped (on the relay too)
/// after a switch of account.
#[tokio::test]
async fn a_stopped_host_stays_stopped_after_an_account_switch() {
    let relay = FakeRelay::start().await;
    relay.add_account(&jwt("user-1"), "user-1", Some("ada@example.com"));
    relay.add_account(&jwt("user-2"), "user-2", Some("bob@example.com"));
    let f = fixture();
    let host = f.host();
    host.setup(f.relay_opts(&relay.url), &StaticToken(jwt("user-1")))
        .await
        .unwrap();
    host.stop_sharing().await.unwrap();
    let switched = host
        .resume_or_switch_account("user-2", &StaticToken(jwt("user-2")))
        .await
        .unwrap();
    assert!(!switched.sharing, "still stopped here");
    assert!(switched.service.running, "but online");
    let on_relay = relay
        .machine(switched.machine_id.as_deref().unwrap())
        .unwrap();
    assert!(!on_relay.sharing, "and on the relay");
}

/// A switch of account that fails leaves the previous account's sharing
/// closed and retries on the next check, instead of leaving it open or the
/// host offline for good.
#[tokio::test]
async fn a_failed_account_switch_stays_paused_and_retries() {
    let relay = FakeRelay::start().await;
    relay.add_account(&jwt("user-1"), "user-1", Some("ada@example.com"));
    relay.add_account(&jwt("user-2"), "user-2", Some("bob@example.com"));
    let f = fixture();
    let host = f.host();
    let before = host
        .setup(f.relay_opts(&relay.url), &StaticToken(jwt("user-1")))
        .await
        .unwrap();
    let b = StaticToken(jwt("user-2"));

    // The relay refuses the new registration while the host is sharing: the
    // old account's sharing is closed first, and stays closed.
    relay.fail_registrations(&[400]);
    assert!(host.resume_or_switch_account("user-2", &b).await.is_err());
    let s = host.status().await.unwrap();
    assert!(s.paused_signed_out && !s.sharing && !s.service.running);
    assert_eq!(s.machine_id, before.machine_id);
    assert!(!host.policy().unwrap().unwrap().sharing);

    // The service fails to start after registering: still paused, with the
    // new owner, so the next check resumes it as the owner.
    *f.manager.fail_start.lock().unwrap() = true;
    assert!(host.resume_or_switch_account("user-2", &b).await.is_err());
    let s = host.status().await.unwrap();
    assert!(s.paused_signed_out && !s.sharing);
    assert_eq!(s.owner.as_deref(), Some("user-2"));
    assert_ne!(s.machine_id, before.machine_id);
    *f.manager.fail_start.lock().unwrap() = false;
    let s = host.resume_or_switch_account("user-2", &b).await.unwrap();
    assert!(!s.paused_signed_out && s.sharing && s.service.running);
}

/// Stopped sharing stays stopped across a pause, and direct mode (no
/// account involved) is never paused.
#[tokio::test]
async fn a_pause_keeps_the_owners_choice_and_skips_direct_mode() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", None);
    let f = fixture();
    let host = f.host();
    host.setup(f.relay_opts(&relay.url), &StaticToken("acct-token".into()))
        .await
        .unwrap();
    host.stop_sharing().await.unwrap();
    host.pause_signed_out().await.unwrap();
    let resumed = host.resume_signed_in("user-1").await.unwrap();
    assert!(resumed.service.running, "back on the relay");
    assert!(
        !host.policy().unwrap().unwrap().sharing,
        "still not sharing"
    );

    let g = fixture();
    let direct = g.host();
    let mut o = SetupOptions::direct("10.1.2.3:3211".parse().unwrap());
    o.driver_bin = Some(g.driver.clone());
    direct.setup(o, &NoAccount).await.unwrap();
    g.manager.calls.lock().unwrap().clear();
    let s = direct.pause_signed_out().await.unwrap();
    assert!(!s.paused_signed_out);
    assert!(g.manager.calls.lock().unwrap().is_empty());
}

/// A setup without `CUA_MESH` installs the same service as before (the
/// service defaults to prefer), and an explicit
/// `CUA_MESH` at setup reaches the service.
#[test]
fn the_service_gets_cua_mesh_only_when_setup_was_given_it() {
    let home = tempfile::tempdir().unwrap();
    let host = Host::new(home.path());
    let config = crate::HostConfig {
        mode: "relay".into(),
        relay_url: Some("https://relay.example".into()),
        machine_id: Some("machine-0001".into()),
        ..Default::default()
    };
    let spec = host.service_spec(&config);
    assert_eq!(
        spec.env,
        vec![("CUA_ENV_LOG".to_string(), "info".to_string())]
    );
    let json = serde_json::to_string(&config).unwrap();
    assert!(!json.contains("mesh"), "{json}");

    let config = crate::HostConfig {
        mesh: Some("prefer".into()),
        ..config
    };
    let spec = host.service_spec(&config);
    assert!(
        spec.env
            .contains(&("CUA_MESH".to_string(), "prefer".to_string()))
    );
    let back: crate::HostConfig =
        serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
    assert_eq!(back.mesh.as_deref(), Some("prefer"));
}

/// A cloud host's price per hour, given at setup, reaches the service (the
/// pool shows it); an owned machine's service has none.
#[test]
fn the_service_gets_the_hosts_price_only_when_setup_was_given_it() {
    let home = tempfile::tempdir().unwrap();
    let host = Host::new(home.path());
    let config = crate::HostConfig {
        mode: "relay".into(),
        relay_url: Some("https://relay.example".into()),
        machine_id: Some("machine-0001".into()),
        ..Default::default()
    };
    let spec = host.service_spec(&config);
    assert!(
        !spec
            .env
            .iter()
            .any(|(k, _)| k == crate::host::HOST_USD_PER_HOUR)
    );
    let json = serde_json::to_string(&config).unwrap();
    assert!(!json.contains("usd_per_hour"), "{json}");
    let config = crate::HostConfig {
        usd_per_hour: Some("0.8048".into()),
        ..config
    };
    let spec = host.service_spec(&config);
    assert!(
        spec.env
            .contains(&("CUA_HOST_USD_PER_HOUR".to_string(), "0.8048".to_string()))
    );
    let back: crate::HostConfig =
        serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
    assert_eq!(back.usd_per_hour.as_deref(), Some("0.8048"));
}

/// The ports are the channel's: a Stable host service is the one it has
/// always been (nothing passed, so a service installed before this still
/// matches), and a Local one asks for 3221 and 3222, on the command line
/// and in the environment, so it runs beside the Stable one. Neither passes
/// a mesh media port: it is 3212 for both, by design.
#[test]
fn the_service_serves_on_the_channels_ports() {
    use cua_home::channel::CuaChannel;
    let home = tempfile::tempdir().unwrap();
    let host = Host::new(home.path());
    let relay = crate::HostConfig {
        mode: "relay".into(),
        relay_url: Some("https://relay.example".into()),
        machine_id: Some("machine-0001".into()),
        ..Default::default()
    };
    let direct = crate::HostConfig {
        mode: "direct".into(),
        listen: Some("0.0.0.0:3221".into()),
        ..Default::default()
    };
    for config in [&relay, &direct] {
        let stable = host.service_spec_for(config, CuaChannel::Stable);
        assert!(
            !stable
                .args
                .iter()
                .any(|a| a == "--port" || a == "--quic-port"),
            "{:?}",
            stable.args
        );
        assert_eq!(
            stable.env,
            vec![("CUA_ENV_LOG".to_string(), "info".to_string())],
            "Stable passes no ports and no channel"
        );

        // Local is Stable's command line plus its two ports.
        let local = host.service_spec_for(config, CuaChannel::Local);
        let mut expected = stable.args.clone();
        expected.extend(["--port", "3221", "--quic-port", "3222"].map(String::from));
        assert_eq!(local.args, expected);
        // The same ports in the environment, for what the service starts,
        // and the channel, so those agree on whose they are.
        let var = |k: &str, v: &str| (k.to_string(), v.to_string());
        assert_eq!(
            local.env,
            vec![
                var("CUA_ENV_LOG", "info"),
                var("CUA_ENV_PORT", "3221"),
                var("CUA_ENV_QUIC_PORT", "3222"),
                var("CUA_CHANNEL", "local"),
            ]
        );
        // Nothing else differs.
        assert_eq!(local.program, stable.program);
        assert_eq!(local.log_path, stable.log_path);
    }

    // What a Stable relay host runs, in full: unchanged by the ports.
    let p = host.paths();
    let s = |p: std::path::PathBuf| p.to_string_lossy().into_owned();
    let mut expected: Vec<String> = [
        "join",
        "--relay",
        "https://relay.example",
        "--relay-token-file",
    ]
    .map(String::from)
    .into();
    expected.extend([
        s(p.machine_token()),
        "--host-policy".into(),
        s(p.policy()),
        "--machine-id-file".into(),
        s(p.machine_id.clone()),
        "--token-file".into(),
        s(p.env_token()),
        "--data-dir".into(),
        s(p.driver_data.clone()),
    ]);
    let stable = host.service_spec_for(&relay, CuaChannel::Stable);
    assert_eq!(
        stable.args[..expected.len()],
        expected[..],
        "{:?}",
        stable.args
    );

    // The service of this process is the channel's: no CUA_CHANNEL and a
    // test executable is Stable, so `service_spec` is the Stable one.
    if !CuaChannel::current().is_local() {
        assert_eq!(host.service_spec(&relay).args, stable.args);
    }
}

/// What a host service asks the machine for: the TCP port of its listener,
/// the UDP port of its QUIC media, and its mesh UDP port, from the command
/// line and environment of `spec`, else cua-spacesd's own defaults (3211,
/// 3212, 3212). A flag beats the environment, as in cua-spacesd. (The mesh
/// port is only ever the default here: no channel overrides it.)
fn requested_ports(spec: &crate::service::ServiceSpec) -> (u16, u16, u16) {
    let flag = |name: &str| {
        spec.args
            .iter()
            .position(|a| a == name)
            .map(|i| spec.args[i + 1].clone())
    };
    let env = |name: &str| {
        spec.env
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    };
    let listen_port = flag("--listen").map(|l| {
        l.rsplit(':')
            .next()
            .expect("an address has a port")
            .to_string()
    });
    let port = |value: Option<String>, default: u16| {
        value.map_or(default, |v| v.parse().expect("a port number"))
    };
    (
        port(
            listen_port
                .or_else(|| flag("--port"))
                .or_else(|| env("CUA_ENV_PORT")),
            3211,
        ),
        port(
            flag("--quic-port").or_else(|| env("CUA_ENV_QUIC_PORT")),
            3212,
        ),
        port(env("CUA_ENV_MESH_UDP_PORT"), 3212),
    )
}

/// A Stable and a Local host run on one Mac at the same time (CUA-1776):
/// the two services share no listener, in any mode, and both are told the
/// same ports on the command line and in the environment.
#[tokio::test]
async fn a_stable_and_a_local_host_service_share_no_listener() {
    use cua_home::channel::CuaChannel;
    let home = tempfile::tempdir().unwrap();
    let host = Host::new(home.path());
    fn direct(channel: CuaChannel) -> crate::HostConfig {
        crate::HostConfig {
            mode: "direct".into(),
            listen: Some(format!("0.0.0.0:{}", channel.ports().tcp)),
            ..Default::default()
        }
    }
    fn relay(_: CuaChannel) -> crate::HostConfig {
        crate::HostConfig {
            mode: "relay".into(),
            relay_url: Some("https://relay.example".into()),
            machine_id: Some("machine-0001".into()),
            ..Default::default()
        }
    }
    fn direct_and_relay(channel: CuaChannel) -> crate::HostConfig {
        crate::HostConfig {
            static_relay: Some("http://relay.lan:8080".into()),
            ..direct(channel)
        }
    }
    type ConfigFor = fn(CuaChannel) -> crate::HostConfig;
    let configs: [(&str, ConfigFor); 3] = [
        ("relay", relay),
        ("direct", direct),
        ("direct and relay", direct_and_relay),
    ];
    let mut bound = Vec::new();
    for (mode, config) in &configs {
        let stable = host.service_spec_for(&config(CuaChannel::Stable), CuaChannel::Stable);
        let local = host.service_spec_for(&config(CuaChannel::Local), CuaChannel::Local);
        let (s, l) = (requested_ports(&stable), requested_ports(&local));
        assert_eq!(s, (3211, 3212, 3212), "{mode}: Stable keeps its ports");
        assert_eq!(l, (3221, 3222, 3212), "{mode}: Local has its own");
        // The OS listeners differ. The mesh media port (.2) is the same on
        // purpose: it is a port of the mesh's own in-process network, not a
        // socket on the Mac, so the two cannot collide on it, and it must
        // stay 3212 where guest Spaces and older cua-spacesd serve it.
        assert!(s.0 != l.0 && s.1 != l.1, "{mode}");
        assert_eq!(s.2, l.2, "{mode}: the mesh media port is shared");
        assert!(
            local.env.iter().all(|(k, _)| k != "CUA_ENV_MESH_UDP_PORT"),
            "{mode}: Local does not move the mesh port"
        );
        // The environment agrees with the command line.
        let env = |spec: &crate::service::ServiceSpec, k: &str| {
            spec.env
                .iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(env(&local, "CUA_ENV_PORT"), Some("3221".into()), "{mode}");
        assert_eq!(
            env(&local, "CUA_ENV_QUIC_PORT"),
            Some("3222".into()),
            "{mode}"
        );
        assert_eq!(env(&local, "CUA_CHANNEL"), Some("local".into()), "{mode}");
        assert_eq!(env(&stable, "CUA_CHANNEL"), None, "{mode}");
        bound.push((mode, s, l));
    }

    // Start both configurations at once, on this machine's loopback: every
    // listener either asks for binds. A set that something else on this
    // computer already holds (a Stable host that is running now, say) is
    // left to that: Local's binding next to it is the proof.
    let (_, stable, local) = bound[0];
    let mut held = Vec::new();
    let mut taken = Vec::new();
    for (name, (tcp, udp)) in [
        ("Stable", (stable.0, stable.1)),
        ("Local", (local.0, local.1)),
    ] {
        match (
            std::net::TcpListener::bind(("127.0.0.1", tcp)),
            std::net::UdpSocket::bind(("127.0.0.1", udp)),
        ) {
            (Ok(t), Ok(u)) => held.push((t, u)),
            (Err(e), _) | (_, Err(e)) if e.kind() == std::io::ErrorKind::AddrInUse => {
                eprintln!("{name}'s ports {tcp}/{udp} are in use on this machine");
                taken.push(name);
            }
            (Err(e), _) | (_, Err(e)) => panic!("{name}: binding {tcp}/{udp}: {e}"),
        }
    }
    // Whichever set was free is up beside the other, and none failed.
    assert_eq!(held.len() + taken.len(), 2);
}

/// A machine renamed on the relay from an enrolled device: this machine's
/// host setup takes the name when it is this machine, and only then.
#[tokio::test]
async fn a_rename_on_the_relay_is_adopted_only_by_that_machine() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let f = fixture();
    let host = f.host();
    let status = host
        .setup(f.relay_opts(&relay.url), &StaticToken("acct-token".into()))
        .await
        .unwrap();
    let id = status.machine_id.clone().unwrap();
    assert!(!host.adopt_name("some-other-machine", "Studio").unwrap());
    assert!(!host.adopt_name(&id, "   ").unwrap());
    assert_eq!(host.status().await.unwrap().name.as_deref(), Some("mini"));
    assert!(host.adopt_name(&id, "  Ada's Studio ").unwrap());
    assert_eq!(
        host.status().await.unwrap().name.as_deref(),
        Some("Ada's Studio")
    );
    // Not set up: nothing to take the name.
    let other = fixture();
    assert!(!other.host().adopt_name(&id, "x").unwrap());
}

/// "Provide Spaces" is on by default for a new setup, and setting up again
/// never flips what the machine already has: an explicit off, or an
/// earlier version's default (off), stays off.
#[tokio::test]
async fn a_new_setup_provides_spaces_and_a_set_up_machine_keeps_its_setting() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let token = StaticToken("acct-token".into());

    // New setup, default (desktop) profile: shares the desktop and
    // provides Spaces, and says so to the relay.
    let f = fixture();
    let host = f.host();
    let opts = f.relay_opts(&relay.url).profile(HostProfile::Desktop);
    assert_eq!(opts.provide_spaces, None);
    let status = host.setup(opts, &token).await.unwrap();
    assert!(status.share_desktop && status.provide_spaces);
    assert!(host.policy().unwrap().unwrap().provide_spaces);
    assert!(host.config().unwrap().unwrap().provide_spaces);
    let id = status.machine_id.clone().unwrap();
    assert_eq!(relay.machine(&id).unwrap().meta[META_PROVIDES_SPACES], "on");

    // Turned off in its settings, then set up again with the defaults:
    // still off.
    let status = host
        .configure(HostSettingsChange {
            provide_spaces: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(!status.provide_spaces);
    let status = host
        .setup(
            f.relay_opts(&relay.url).profile(HostProfile::Desktop),
            &token,
        )
        .await
        .unwrap();
    assert!(status.share_desktop && !status.provide_spaces);
    assert!(!host.policy().unwrap().unwrap().provide_spaces);
    assert_eq!(
        relay.machine(&id).unwrap().meta[META_PROVIDES_SPACES],
        "off"
    );

    // An explicit choice on a new setup wins over the default.
    let g = fixture();
    let mut opts = g.relay_opts(&relay.url);
    opts.provide_spaces = Some(false);
    let status = g.host().setup(opts, &token).await.unwrap();
    assert!(status.share_desktop && !status.provide_spaces);

    // A new direct setup does not provide Spaces unless asked (its
    // listener is plaintext).
    let d = fixture();
    let mut opts = SetupOptions::direct("10.1.2.3:3211".parse().unwrap());
    opts.driver_bin = Some(d.driver.clone());
    let status = d.host().setup(opts, &NoAccount).await.unwrap();
    assert!(status.share_desktop && !status.provide_spaces);
}

/// An upgrade from a version that wrote no `provide_spaces` (or wrote it
/// off, its default) sets up again with Spaces still off: no migration
/// turns them on.
#[tokio::test]
async fn an_upgrade_from_an_older_version_does_not_turn_spaces_on() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let token = StaticToken("acct-token".into());
    let f = fixture();
    let host = f.host();
    host.setup(f.relay_opts(&relay.url), &token).await.unwrap();
    // What an older version left: the same files without the setting.
    for path in [host.paths().config(), host.paths().policy()] {
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        v.as_object_mut().unwrap().remove("provide_spaces");
        std::fs::write(&path, serde_json::to_string(&v).unwrap()).unwrap();
    }
    assert!(!host.config().unwrap().unwrap().provide_spaces);
    assert!(!host.status().await.unwrap().provide_spaces);
    let status = host.setup(f.relay_opts(&relay.url), &token).await.unwrap();
    assert!(status.share_desktop && !status.provide_spaces);
    assert!(!host.policy().unwrap().unwrap().provide_spaces);

    // Only the policy left (no config.json): its setting is kept too, and
    // one that cannot be read counts as off.
    std::fs::remove_file(host.paths().config()).unwrap();
    assert!(!host.resolve_provide_spaces(&f.relay_opts(&relay.url)));
    std::fs::write(host.paths().policy(), b"{not json").unwrap();
    assert!(!host.resolve_provide_spaces(&f.relay_opts(&relay.url)));
    std::fs::remove_file(host.paths().policy()).unwrap();
    assert!(host.resolve_provide_spaces(&f.relay_opts(&relay.url)));
}

#[test]
fn the_default_for_providing_spaces() {
    let relay = HostMode::Relay {
        url: "https://relay.example".into(),
    };
    let direct = HostMode::Direct {
        listen: "10.1.2.3:3211".parse().unwrap(),
    };
    assert!(default_provide_spaces(&relay, None));
    assert!(!default_provide_spaces(&direct, None));
    assert!(!default_provide_spaces(&relay, Some(Ok(false))));
    assert!(default_provide_spaces(&direct, Some(Ok(true))));
    assert!(!default_provide_spaces(
        &relay,
        Some(Err(Error::NotFound("x".into())))
    ));
}

/// The ports setup chose (another macOS user's host held the channel's)
/// reach the service on the command line and in its environment, so it and
/// everything it starts listen there and find each other.
#[test]
fn a_host_moved_off_the_channels_ports_is_told_its_own() {
    let home = tempfile::tempdir().unwrap();
    let host = Host::new(home.path());
    let config = crate::HostConfig {
        mode: "relay".into(),
        relay_url: Some("https://relay.example".into()),
        machine_id: Some("machine-0001".into()),
        port: Some(3231),
        quic_port: Some(3232),
        ..Default::default()
    };
    let spec = host.service_spec_for(&config, cua_home::channel::CuaChannel::Stable);
    let flag = |name: &str| {
        spec.args
            .iter()
            .position(|a| a == name)
            .map(|i| spec.args[i + 1].clone())
    };
    assert_eq!(flag("--port").as_deref(), Some("3231"));
    assert_eq!(flag("--quic-port").as_deref(), Some("3232"));
    let var = |k: &str, v: &str| (k.to_string(), v.to_string());
    assert!(spec.env.contains(&var("CUA_ENV_PORT", "3231")));
    assert!(spec.env.contains(&var("CUA_ENV_QUIC_PORT", "3232")));
    assert!(spec.env.iter().all(|(k, _)| k != "CUA_CHANNEL"));
    let plist = crate::service::launchd_plist(&spec, "com.trycua.spacesd.host");
    assert!(
        plist.contains("<key>CUA_ENV_PORT</key>\n    <string>3231</string>"),
        "{plist}"
    );
    assert!(
        plist.contains("<key>CUA_ENV_QUIC_PORT</key>\n    <string>3232</string>"),
        "{plist}"
    );
    let back: crate::HostConfig =
        serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
    assert_eq!((back.port, back.quic_port), (Some(3231), Some(3232)));
    // Unset, nothing is written: a config from before reads the same.
    let json = serde_json::to_string(&crate::HostConfig::default()).unwrap();
    assert!(!json.contains("port"), "{json}");
}

/// The credential store and home `cua host setup` ran with reach the
/// service (LaunchAgent, systemd unit), so the service and the daemon it
/// starts read the session the CLI signed in with (`file` over SSH, where
/// the keychain cannot be used). Without them, nothing is added.
#[test]
fn the_service_keeps_the_credential_store_and_home_setup_ran_with() {
    let home = tempfile::tempdir().unwrap();
    let host = Host::new(home.path());
    let config = crate::HostConfig {
        mode: "relay".into(),
        relay_url: Some("https://relay.example".into()),
        machine_id: Some("machine-0001".into()),
        ..Default::default()
    };
    let spec = host.service_spec(&config);
    assert!(
        spec.env
            .iter()
            .all(|(k, _)| k != "CUA_CREDENTIAL_STORE" && k != "CUA_HOME"),
        "{:?}",
        spec.env
    );
    let json = serde_json::to_string(&config).unwrap();
    assert!(
        !json.contains("credential_store") && !json.contains("cua_home"),
        "{json}"
    );

    let config = crate::HostConfig {
        credential_store: Some("file".into()),
        cua_home: Some("/Users/ada/.cua-spare".into()),
        ..config
    };
    let spec = host.service_spec(&config);
    let var = |k: &str, v: &str| (k.to_string(), v.to_string());
    assert!(spec.env.contains(&var("CUA_CREDENTIAL_STORE", "file")));
    assert!(spec.env.contains(&var("CUA_HOME", "/Users/ada/.cua-spare")));
    let plist = crate::service::launchd_plist(&spec, "com.trycua.spacesd.host");
    assert!(
        plist.contains("<key>CUA_CREDENTIAL_STORE</key>\n    <string>file</string>"),
        "{plist}"
    );
    assert!(
        plist.contains("<key>CUA_HOME</key>\n    <string>/Users/ada/.cua-spare</string>"),
        "{plist}"
    );
    let unit = crate::service::systemd_unit(&spec, false);
    assert!(
        unit.contains("Environment=CUA_CREDENTIAL_STORE=file\n"),
        "{unit}"
    );
    let back: crate::HostConfig =
        serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
    assert_eq!(back.credential_store.as_deref(), Some("file"));
    assert_eq!(back.cua_home.as_deref(), Some("/Users/ada/.cua-spare"));
}

/// The ports a setup in relay mode left in the config.
fn chosen_ports(host: &Host) -> (Option<u16>, Option<u16>) {
    let c = host.config().unwrap().unwrap();
    (c.port, c.quic_port)
}

/// Another program (another macOS user's host service) holds the channel's
/// ports: setup moves this user's service to a per-user pair, tells it, and
/// keeps that pair on every later setup, even once the channel's are free.
#[tokio::test]
async fn setup_moves_off_ports_another_user_holds_and_keeps_its_own() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let f = fixture();
    let host = f.host();
    let ch = cua_home::channel::CuaChannel::current().ports();
    *f.manager.held_by_others.lock().unwrap() = vec![ch.tcp, ch.quic];

    host.setup(f.relay_opts(&relay.url), &StaticToken("acct-token".into()))
        .await
        .unwrap();
    let (tcp, quic) = chosen_ports(&host);
    let (tcp, quic) = (tcp.unwrap(), quic.unwrap());
    assert_eq!(quic, tcp + 1);
    assert!((3231..=3991).contains(&tcp) && tcp % 10 == 1, "{tcp}");
    let spec = f.manager.spec.lock().unwrap().clone().unwrap();
    let port = tcp.to_string();
    assert!(
        spec.args
            .windows(2)
            .any(|w| w[0] == "--port" && w[1] == port),
        "{:?}",
        spec.args
    );
    assert!(
        spec.env
            .contains(&("CUA_ENV_QUIC_PORT".to_string(), quic.to_string()))
    );

    // Again, with the service running on its pair: it stays there.
    *f.manager.held_while_running.lock().unwrap() = vec![tcp, quic];
    host.setup(f.relay_opts(&relay.url), &StaticToken("acct-token".into()))
        .await
        .unwrap();
    assert_eq!(chosen_ports(&host), (Some(tcp), Some(quic)));

    // The other user leaves: still this pair (nothing moves under the
    // clients that know it).
    f.manager.held_by_others.lock().unwrap().clear();
    host.setup(f.relay_opts(&relay.url), &StaticToken("acct-token".into()))
        .await
        .unwrap();
    assert_eq!(chosen_ports(&host), (Some(tcp), Some(quic)));
}

/// This user's own running service holding the channel's ports is not
/// another program: setup again stops it and keeps them (nothing is passed,
/// as for every single-user host).
#[tokio::test]
async fn setup_again_keeps_the_ports_its_own_service_holds() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let f = fixture();
    let host = f.host();
    let ch = cua_home::channel::CuaChannel::current().ports();
    host.setup(f.relay_opts(&relay.url), &StaticToken("acct-token".into()))
        .await
        .unwrap();
    assert_eq!(chosen_ports(&host), (None, None));
    assert_eq!(
        f.manager.calls.lock().unwrap().clone(),
        vec!["install".to_string(), "start".to_string()],
        "free ports: the service is not stopped first"
    );

    *f.manager.held_while_running.lock().unwrap() = vec![ch.tcp, ch.quic];
    f.manager.calls.lock().unwrap().clear();
    host.setup(f.relay_opts(&relay.url), &StaticToken("acct-token".into()))
        .await
        .unwrap();
    assert_eq!(chosen_ports(&host), (None, None));
    assert_eq!(
        f.manager.calls.lock().unwrap().first().map(String::as_str),
        Some("stop")
    );
    let spec = f.manager.spec.lock().unwrap().clone().unwrap();
    assert!(
        spec.args
            .iter()
            .all(|a| a != "--port" && a != "--quic-port"),
        "{:?}",
        spec.args
    );
}

/// With the channel's ports and every per-user pair held, setup fails at
/// the service stage, says so in plain words, and installs nothing.
#[tokio::test]
async fn setup_says_so_when_no_port_is_free() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let f = fixture();
    let host = f.host();
    let ch = cua_home::channel::CuaChannel::current().ports();
    *f.manager.held_by_others.lock().unwrap() = std::iter::once(ch.tcp)
        .chain((2..=78).map(|k| 3211 + 10 * k))
        .collect();

    let (stage, err) = host
        .setup_staged(f.relay_opts(&relay.url), &StaticToken("acct-token".into()))
        .await
        .unwrap_err();
    assert_eq!(stage, SetupStage::Service);
    let msg = err.to_string();
    assert!(
        msg.contains(&format!(
            "no free port for the host service: {}/{} (TCP/UDP) and the per-user ports 3231-3992 are all in use",
            ch.tcp, ch.quic
        )),
        "{msg}"
    );
    assert!(f.manager.calls.lock().unwrap().is_empty());
}

// ---------------------------------------------------------------------
// One id per computer: turning remote access off and on, removal that the
// relay missed, and signing in as another account and back.

/// A JWT-shaped token with a `sub` and an `email` claim.
fn jwt_with_email(sub: &str, email: &str) -> String {
    use base64::Engine as _;
    let b = |v: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v);
    format!(
        "{}.{}.sig",
        b("{}"),
        b(&format!(r#"{{"sub":"{sub}","email":"{email}"}}"#))
    )
}

/// The ids of the computers `token`'s account has on the relay.
async fn listed(relay: &FakeRelay, token: &str) -> Vec<String> {
    let mut ids: Vec<String> = RelayClient::new(&relay.url)
        .unwrap()
        .machines(token)
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.id)
        .collect();
    ids.sort();
    ids
}

/// Off and on again (remove the host setup, set it up again) is the same
/// computer: the same id, one row on the relay, however often it is done.
#[tokio::test]
async fn turning_remote_access_off_and_on_keeps_one_computer() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct", "user-1", Some("ada@example.com"));
    let f = fixture();
    let host = f.host();
    let first = host
        .setup(f.relay_opts(&relay.url), &StaticToken("acct".into()))
        .await
        .unwrap();
    let id = first.machine_id.clone().unwrap();
    for _ in 0..3 {
        host.remove().await.unwrap();
        assert!(listed(&relay, "acct").await.is_empty(), "off: gone");
        let again = host
            .setup(f.relay_opts(&relay.url), &StaticToken("acct".into()))
            .await
            .unwrap();
        assert_eq!(again.machine_id.as_deref(), Some(id.as_str()));
        assert_eq!(listed(&relay, "acct").await, vec![id.clone()], "on: one");
    }
}

/// A removal the relay could not take (it was mid-deploy) is remembered
/// outside the directory a removal deletes, and finished once the relay
/// answers: the computer does not stay listed with nothing left here to
/// retry it from.
#[tokio::test]
async fn a_removal_the_relay_missed_is_remembered_and_finished() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct", "user-1", Some("ada@example.com"));
    let f = fixture();
    let host = f.host();
    let id = host
        .setup(f.relay_opts(&relay.url), &StaticToken("acct".into()))
        .await
        .unwrap()
        .machine_id
        .unwrap();

    relay.fail_deletes(&[503]);
    let err = host.remove().await.unwrap_err().to_string();
    assert!(err.contains("removed locally"), "{err}");
    assert!(
        err.contains("next time"),
        "it says it will be retried: {err}"
    );
    assert!(relay.machine(&id).is_some(), "still listed for now");
    assert_eq!(
        host.pending_removals(),
        vec![(relay.url.clone(), id.clone())]
    );

    // The next time the relay answers it goes: a status asks (at most once
    // a minute), and so does anything that finishes removals.
    assert!(!host.status().await.unwrap().configured);
    assert!(relay.machine(&id).is_none(), "the status finished it");
    assert!(host.pending_removals().is_empty());
}

/// A relay that refuses the computer's own token (rotated, or lost) still
/// lets the owner take it off, so removing never needs the computer to
/// prove itself.
#[tokio::test]
async fn a_refused_computer_token_falls_back_to_the_owner_on_remove() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct", "user-1", Some("ada@example.com"));
    let f = fixture();
    let host = f.host();
    let id = host
        .setup(f.relay_opts(&relay.url), &StaticToken("acct".into()))
        .await
        .unwrap()
        .machine_id
        .unwrap();

    // Without the account the refusal is reported and remembered.
    relay.fail_deletes(&[403]);
    assert!(host.remove().await.is_err());
    assert!(relay.machine(&id).is_some());
    // The owner finishes it.
    let tokens = StaticToken("acct".into());
    let left = host
        .finish_removals(Some((
            &relay.url,
            &RemovalAccount {
                tokens: &tokens,
                device_session: None,
            },
        )))
        .await;
    assert!(left.is_empty(), "{left:?}");
    assert!(relay.machine(&id).is_none());

    // And at once, when the account is there for the removal itself.
    host.setup(f.relay_opts(&relay.url), &StaticToken("acct".into()))
        .await
        .unwrap();
    relay.fail_deletes(&[401]);
    host.remove_with_account(&RemovalAccount {
        tokens: &tokens,
        device_session: None,
    })
    .await
    .unwrap();
    assert!(listed(&relay, "acct").await.is_empty());
    assert!(host.pending_removals().is_empty());
}

/// Setting up again after a removal the relay missed registers the same id
/// (so it is one row), and the pending removal never deletes the live
/// registration.
#[tokio::test]
async fn setting_up_again_after_a_missed_removal_reuses_the_row() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct", "user-1", Some("ada@example.com"));
    let f = fixture();
    let host = f.host();
    let id = host
        .setup(f.relay_opts(&relay.url), &StaticToken("acct".into()))
        .await
        .unwrap()
        .machine_id
        .unwrap();
    relay.fail_deletes(&[503]);
    assert!(host.remove().await.is_err());
    assert_eq!(host.pending_removals().len(), 1);

    let again = host
        .setup(f.relay_opts(&relay.url), &StaticToken("acct".into()))
        .await
        .unwrap();
    assert_eq!(again.machine_id.as_deref(), Some(id.as_str()));
    assert!(host.pending_removals().is_empty(), "nothing left to retry");
    assert_eq!(listed(&relay, "acct").await, vec![id.clone()]);
    assert!(relay.machine(&id).is_some(), "the live row was not deleted");
}

/// Signing in as another account and back is the same two computers every
/// time, and a relay that refuses the saved registration is an error that
/// says why, never a third, new computer.
#[tokio::test]
async fn switching_accounts_reuses_each_registration_and_never_mints_a_new_id() {
    let relay = FakeRelay::start().await;
    let (a, b) = (jwt("user-1"), jwt("user-2"));
    relay.add_account(&a, "user-1", Some("ada@example.com"));
    relay.add_account(&b, "user-2", Some("bob@example.com"));
    let f = fixture();
    let host = f.host();
    let id_a = host
        .setup(f.relay_opts(&relay.url), &StaticToken(a.clone()))
        .await
        .unwrap()
        .machine_id
        .unwrap();
    let id_b = host
        .resume_or_switch_account("user-2", &StaticToken(b.clone()))
        .await
        .unwrap()
        .machine_id
        .unwrap();
    assert_ne!(id_a, id_b, "another account has its own computer id");
    for _ in 0..2 {
        let s = host
            .resume_or_switch_account("user-1", &StaticToken(a.clone()))
            .await
            .unwrap();
        assert_eq!(s.machine_id.as_deref(), Some(id_a.as_str()));
        let s = host
            .resume_or_switch_account("user-2", &StaticToken(b.clone()))
            .await
            .unwrap();
        assert_eq!(s.machine_id.as_deref(), Some(id_b.as_str()));
    }
    assert_eq!(listed(&relay, &a).await, vec![id_a.clone()]);
    assert_eq!(listed(&relay, &b).await, vec![id_b.clone()]);

    // The relay refuses the saved registration of the first account.
    let registered = relay.register_calls();
    relay.fail_registrations(&[403]);
    let err = host
        .resume_or_switch_account("user-1", &StaticToken(a.clone()))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::PermissionDenied(_)), "{err}");
    assert!(err.to_string().contains("saved registration"), "{err}");
    assert_eq!(relay.register_calls(), registered + 1, "asked once");
    assert_eq!(listed(&relay, &a).await, vec![id_a.clone()], "no new row");
    // Next time it goes through with the same id.
    let s = host
        .resume_or_switch_account("user-1", &StaticToken(a.clone()))
        .await
        .unwrap();
    assert_eq!(s.machine_id.as_deref(), Some(id_a.as_str()));
}

/// A relay whose account id is not the token's `sub` (it takes another
/// claim) still finds the saved registration, by the token's email.
#[tokio::test]
async fn the_saved_registration_is_found_by_email_when_the_account_id_is_not_the_subject() {
    let relay = FakeRelay::start().await;
    let a = jwt_with_email("sub-a", "ada@example.com");
    let b = jwt_with_email("sub-b", "bob@example.com");
    // The relay's account ids are not the subjects.
    relay.add_account(&a, "acct-ada", Some("ada@example.com"));
    relay.add_account(&b, "acct-bob", Some("bob@example.com"));
    let f = fixture();
    let host = f.host();
    let id_a = host
        .setup(f.relay_opts(&relay.url), &StaticToken(a.clone()))
        .await
        .unwrap()
        .machine_id
        .unwrap();
    host.resume_or_switch_account("acct-bob", &StaticToken(b.clone()))
        .await
        .unwrap();
    let back = host
        .resume_or_switch_account("acct-ada", &StaticToken(a.clone()))
        .await
        .unwrap();
    assert_eq!(back.machine_id.as_deref(), Some(id_a.as_str()));
    assert_eq!(listed(&relay, &a).await, vec![id_a]);
}

fn quick_verify() -> VerifyTiming {
    VerifyTiming {
        timeout: std::time::Duration::from_millis(1500),
        stable: std::time::Duration::from_millis(10),
        offline_grace: std::time::Duration::from_millis(10),
        poll: std::time::Duration::from_millis(20),
    }
}

/// CUA-3513: "Added" means online. Setup waits until the relay sees the
/// machine's session before it reports success.
#[tokio::test]
async fn setup_waits_until_the_relay_sees_the_machine_online() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let f = fixture();
    let host = f
        .host()
        .with_online_check(true)
        .with_verify_timing(VerifyTiming {
            timeout: std::time::Duration::from_secs(20),
            ..quick_verify()
        });
    let id_file = host.paths().machine_id.clone();
    let joined = async {
        // The driver joins a moment after it starts.
        let id = loop {
            if let Ok(id) = std::fs::read_to_string(&id_file)
                && relay.machine(id.trim()).is_some()
            {
                break id.trim().to_string();
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        };
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        relay.set_online(&id, true, "test");
        std::time::Instant::now()
    };
    let token = StaticToken("acct-token".into());
    let (status, online_at) = tokio::join!(host.setup(f.relay_opts(&relay.url), &token), joined);
    let status = status.unwrap();
    assert!(online_at.elapsed() < std::time::Duration::from_secs(5));
    assert_eq!(status.online, Some(true));
}

/// CUA-3513: a service that runs but never reaches the relay fails setup
/// with the reason, so the app never says "Added" for a computer that
/// stays offline.
#[tokio::test]
async fn setup_fails_when_the_machine_never_comes_online() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let f = fixture();
    let host = f
        .host()
        .with_online_check(true)
        .with_verify_timing(quick_verify());
    std::fs::create_dir_all(host.paths().dir.clone()).unwrap();
    std::fs::write(host.paths().log(), "joining relay\nrelay refused: 503\n").unwrap();
    let err = host
        .setup(f.relay_opts(&relay.url), &StaticToken("acct-token".into()))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("did not come online"), "{err}");
    assert!(err.contains("the relay does not see it yet"), "{err}");
    assert!(err.contains("relay refused: 503"), "{err}");
}

/// CUA-3512: a service an older build left under another home's names
/// moves to this home's own on the next setup, even when nothing else
/// changes (`migrate_service_names`), and not at all when there is none.
#[tokio::test]
async fn an_old_service_name_moves_to_the_home_own_one() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let f = fixture();
    let host = f.host();
    host.setup(f.relay_opts(&relay.url), &StaticToken("acct-token".into()))
        .await
        .unwrap();
    f.manager.calls.lock().unwrap().clear();
    assert!(host.migrate_service_names().unwrap().is_empty());
    assert!(f.manager.calls.lock().unwrap().is_empty());

    *f.manager.legacy_names.lock().unwrap() = vec!["cua-spacesd-host-e9140ee2".into()];
    assert_eq!(
        host.migrate_service_names().unwrap(),
        vec!["cua-spacesd-host-e9140ee2".to_string()]
    );
    assert_eq!(
        *f.manager.calls.lock().unwrap(),
        ["retire", "install", "start"]
    );
}

/// Nothing that holds a code, a session or a token shows it in `{:?}`, which
/// is how values reach logs and error reports.
#[test]
fn debug_output_never_shows_a_secret() {
    const SECRET: &str = "S3CR3T-value";
    let s = || SECRET.to_string();
    let mut opts = SetupOptions::relay("https://relay.example");
    opts.device_session = Some(s());
    let shown = [
        format!(
            "{:?}",
            RelayClient::new("https://relay.example")
                .unwrap()
                .with_device_session(Some(s()))
        ),
        format!("{opts:?}"),
        format!(
            "{:?}",
            Enrollment {
                code: Some(s()),
                ..Default::default()
            }
        ),
        format!(
            "{:?}",
            crate::relay::DeviceSession {
                session: s(),
                expires_at: 1,
            }
        ),
        format!(
            "{:?}",
            PairingCode {
                code: Some(s()),
                ..Default::default()
            }
        ),
        format!(
            "{:?}",
            PendingCode {
                relay: "https://relay.example".into(),
                device_id: "dev_1".into(),
                code: s(),
                expires_at: 1,
            }
        ),
        format!(
            "{:?}",
            crate::spaces_api::ApiPairing {
                code: s(),
                ..Default::default()
            }
        ),
    ];
    for text in shown {
        assert!(!text.contains(SECRET), "{text}");
        assert!(text.contains("<redacted>"), "{text}");
    }
    // A code with one wrong character is still most of a code.
    let e = PairingCodeToken::parse("K7QM-4XPB-2RH!").err().unwrap();
    assert!(!e.to_string().contains("4XPB-2RH!"), "{e}");
}

/// A removal queued while others are being finished is kept.
#[tokio::test]
async fn a_removal_queued_during_a_retry_is_not_lost() {
    use std::sync::Mutex;
    let f = fixture();
    let queue = |url: &str, id: &str| {
        serde_json::json!({
            "relay_url": url, "machine_id": id, "machine_token": "cmt_x", "since_ms": 0,
        })
    };
    let host = Arc::new(f.host());
    let path = host.paths().driver_data.join("pending-removals.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    // The relay queues another removal while it answers the first.
    let during: Arc<Mutex<Option<String>>> = Arc::default();
    let (write, to) = (during.clone(), path.clone());
    let app = axum::Router::new().fallback(move || {
        if let Some(text) = write.lock().unwrap().take() {
            std::fs::write(&to, text).unwrap();
        }
        async { axum::Json(serde_json::json!({})) }
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

    let (one, two) = (queue(&url, "machine-one"), queue(&url, "machine-two"));
    std::fs::write(&path, serde_json::json!([one]).to_string()).unwrap();
    *during.lock().unwrap() = Some(serde_json::json!([one, two]).to_string());
    host.finish_removals(None).await;
    assert_eq!(host.pending_removals(), vec![(url, "machine-two".into())]);
}

/// "Stop sharing" while the relay can't be reached is still the owner's
/// choice: signing out and in again does not turn sharing back on.
#[tokio::test]
async fn a_stop_the_relay_missed_is_kept_across_a_sign_out() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct-token", "user-1", Some("ada@example.com"));
    let f = fixture();
    let host = f.host();
    let id = host
        .setup(f.relay_opts(&relay.url), &StaticToken("acct-token".into()))
        .await
        .unwrap()
        .machine_id
        .unwrap();
    let relay_at = |url: &str| {
        let mut c = host.config().unwrap().unwrap();
        c.relay_url = Some(url.into());
        std::fs::write(host.paths().config(), serde_json::to_string(&c).unwrap()).unwrap();
    };
    relay_at("http://127.0.0.1:1");
    assert!(host.stop_sharing().await.is_err(), "the relay was not told");
    relay_at(&relay.url);
    assert!(!host.config().unwrap().unwrap().sharing);

    host.pause_signed_out().await.unwrap();
    let resumed = host.resume_signed_in("user-1").await.unwrap();
    assert!(!resumed.sharing, "still stopped");
    assert!(!host.policy().unwrap().unwrap().sharing);
    assert!(!relay.machine(&id).unwrap().sharing, "and now on the relay");
}

/// The share edges of the account that was signed in are its own: another
/// account's computer does not go on joining them, and their tokens go.
#[tokio::test]
async fn a_switch_of_account_leaves_the_previous_accounts_share_edges() {
    let relay = FakeRelay::start().await;
    relay.add_account(&jwt("user-1"), "user-1", Some("ada@example.com"));
    relay.add_account(&jwt("user-2"), "user-2", Some("bob@example.com"));
    let f = fixture();
    let host = f.host();
    host.setup(f.relay_opts(&relay.url), &StaticToken(jwt("user-1")))
        .await
        .unwrap();
    host.set_share_edges(&[("wss://edge.example.com".into(), "edge-secret".into())])
        .unwrap();
    let token = host.policy().unwrap().unwrap().edges[0].token_file.clone();
    assert!(token.exists());
    host.resume_or_switch_account("user-2", &StaticToken(jwt("user-2")))
        .await
        .unwrap();
    let policy = host.policy().unwrap().unwrap();
    assert_eq!(policy.owner, "user-2");
    assert!(policy.edges.is_empty());
    assert!(!token.exists(), "the edge token stays on disk");
}

/// Records that hold the only tokens for a computer's other registrations
/// are never written over because they could not be read.
#[tokio::test]
async fn damaged_registration_records_are_not_taken_for_none() {
    let relay = FakeRelay::start().await;
    relay.add_account(&jwt("user-1"), "user-1", Some("ada@example.com"));
    relay.add_account(&jwt("user-2"), "user-2", Some("bob@example.com"));
    let f = fixture();
    let host = f.host();
    host.setup(f.relay_opts(&relay.url), &StaticToken(jwt("user-1")))
        .await
        .unwrap();
    let damaged = r#"{"user-3": {"machine_id": "m3", "machine_token": "cmt_"#;
    let kept = host.paths().dir.join("registrations.json");
    std::fs::write(&kept, damaged).unwrap();
    let as_b = StaticToken(jwt("user-2"));
    let e = host
        .resume_or_switch_account("user-2", &as_b)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("registrations.json"), "{e}");
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), damaged);
    std::fs::remove_file(&kept).unwrap();

    let pending = host.paths().driver_data.join("pending-removals.json");
    std::fs::create_dir_all(pending.parent().unwrap()).unwrap();
    std::fs::write(&pending, damaged).unwrap();
    let e = host.remove().await.unwrap_err();
    assert!(e.to_string().contains("pending-removals.json"), "{e}");
    assert_eq!(std::fs::read_to_string(&pending).unwrap(), damaged);
    assert!(host.config().unwrap().is_some(), "nothing was removed");
}

/// Setting this computer up on another relay takes it off the first one.
/// The new relay never sees a token that is good on the old one.
#[tokio::test]
async fn moving_to_another_relay_leaves_the_first_and_keeps_its_tokens_from_it() {
    let (a, b) = (FakeRelay::start().await, FakeRelay::start().await);
    for relay in [&a, &b] {
        relay.add_account(&jwt("user-1"), "user-1", Some("ada@example.com"));
        relay.add_account(&jwt("user-2"), "user-2", Some("bob@example.com"));
    }
    let f = fixture();
    let host = f.host();
    // Two accounts have used this computer on relay A.
    let first = host
        .setup(f.relay_opts(&a.url), &StaticToken(jwt("user-1")))
        .await
        .unwrap()
        .machine_id
        .unwrap();
    let second = host
        .resume_or_switch_account("user-2", &StaticToken(jwt("user-2")))
        .await
        .unwrap()
        .machine_id
        .unwrap();
    assert!(a.machine(&first).is_some() && a.machine(&second).is_some());

    // Relay A fails both deletes, then one of the two when setup reads the
    // status, which tries again: that registration is not forgotten.
    a.fail_deletes(&[503, 503, 503]);
    host.setup(f.relay_opts(&b.url), &StaticToken(jwt("user-2")))
        .await
        .unwrap();
    assert_eq!(b.register_proofs(), vec![None], "relay B got A's token");
    let waiting = host.pending_removals();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(waiting[0].0, a.url.trim_end_matches('/'));
    host.finish_removals(None).await;
    assert!(a.machine(&first).is_none(), "still listed on relay A");
    assert!(a.machine(&second).is_none(), "still listed on relay A");

    // Another sign-in shows relay B none of the tokens kept from relay A.
    host.resume_or_switch_account("user-1", &StaticToken(jwt("user-1")))
        .await
        .unwrap();
    assert_eq!(b.register_proofs(), vec![None, None]);

    // The same relay, written in another way, is not a move.
    let id = host.config().unwrap().unwrap().machine_id.unwrap();
    let token = b.machine_token(&id).unwrap();
    host.setup(
        f.relay_opts(&format!("{}/", b.url)),
        &StaticToken(jwt("user-1")),
    )
    .await
    .unwrap();
    assert_eq!(
        b.register_proofs().pop().unwrap(),
        Some(format!("Bearer {token}"))
    );
    assert!(b.machine(&id).is_some());
    assert!(host.pending_removals().is_empty());
}

/// Turning access off with the account signed in sends that account's token
/// to the relay this computer is on, never to one it left earlier that still
/// has a removal waiting and refuses the computer's own token.
#[tokio::test]
async fn removing_never_shows_the_account_to_a_relay_the_computer_left() {
    let (a, b) = (FakeRelay::start().await, FakeRelay::start().await);
    a.add_account("acct-a", "user-1", None);
    b.add_account("acct-b", "user-1", None);
    // Relay A would act on relay B's token, so a leak shows as a deletion.
    a.add_account("acct-b", "user-1", None);
    let f = fixture();
    let host = f.host();
    let id = host
        .setup(f.relay_opts(&a.url), &StaticToken("acct-a".into()))
        .await
        .unwrap()
        .machine_id
        .unwrap();
    // Missed by the move, and by the status that ends the setup.
    a.fail_deletes(&[503, 503]);
    host.setup(f.relay_opts(&b.url), &StaticToken("acct-b".into()))
        .await
        .unwrap();
    let waiting = vec![(a.url.clone(), id.clone())];
    assert_eq!(host.pending_removals(), waiting);

    a.fail_deletes(&[401]);
    let tokens = StaticToken("acct-b".into());
    host.remove_with_account(&RemovalAccount {
        tokens: &tokens,
        device_session: None,
    })
    .await
    .unwrap();
    assert!(b.machine(&id).is_none(), "still listed on relay B");
    assert!(
        a.machine(&id).is_some(),
        "relay A was sent the account token for relay B"
    );
    // Still remembered, and finished with the computer's own token.
    assert_eq!(host.pending_removals(), waiting);
    assert!(host.finish_removals(None).await.is_empty());
    assert!(a.machine(&id).is_none());
}

/// A move whose later steps fail is finished by the next setup, with no
/// token of the first relay lost or shown to the second.
#[tokio::test]
async fn a_move_to_another_relay_that_fails_half_way_can_be_run_again() {
    let (a, b) = (FakeRelay::start().await, FakeRelay::start().await);
    for relay in [&a, &b] {
        relay.add_account("acct", "user-1", None);
    }
    let f = fixture();
    let host = f.host();
    let acct = StaticToken("acct".into());
    let id = host
        .setup(f.relay_opts(&a.url), &acct)
        .await
        .unwrap()
        .machine_id
        .unwrap();
    a.fail_deletes(&[503]);
    *f.manager.fail_start.lock().unwrap() = true;
    assert!(host.setup(f.relay_opts(&b.url), &acct).await.is_err());
    *f.manager.fail_start.lock().unwrap() = false;
    let token = b.machine_token(&id).unwrap();
    host.setup(f.relay_opts(&b.url), &acct).await.unwrap();
    assert_eq!(
        b.register_proofs(),
        vec![None, Some(format!("Bearer {token}"))]
    );
    assert!(a.machine(&id).is_none(), "still listed on relay A");
    assert!(b.machine(&id).is_some());
}

/// Direct mode is on no relay: the computer does not stay listed, offline,
/// on the one it was on.
#[tokio::test]
async fn direct_mode_takes_the_computer_off_its_relay() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct", "user-1", None);
    let f = fixture();
    let host = f.host();
    let id = host
        .setup(f.relay_opts(&relay.url), &StaticToken("acct".into()))
        .await
        .unwrap()
        .machine_id
        .unwrap();
    let mut direct = SetupOptions::direct("10.1.2.3:3211".parse().unwrap());
    direct.driver_bin = Some(f.driver.clone());
    direct.provide_spaces = Some(false);
    host.setup(direct, &NoAccount).await.unwrap();
    assert!(relay.machine(&id).is_none(), "still listed on the relay");
    assert!(!host.paths().machine_token().exists());
    assert!(host.pending_removals().is_empty());
}

/// A machine id or env token that is there but can't be read (a setup once
/// run as root) is reported, not replaced: a new id is another computer, and
/// a new token cuts off everyone who has the old one.
#[cfg(unix)]
#[tokio::test]
async fn an_unreadable_identity_is_not_replaced() {
    use std::os::unix::fs::PermissionsExt as _;
    let relay = FakeRelay::start().await;
    relay.add_account("acct", "user-1", None);
    let f = fixture();
    let host = f.host();
    host.setup(f.relay_opts(&relay.url), &StaticToken("acct".into()))
        .await
        .unwrap();
    let mode = |p: &Path, m| {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
    };
    for file in [host.paths().machine_id.clone(), host.paths().env_token()] {
        let before = std::fs::read_to_string(&file).unwrap();
        mode(&file, 0o000);
        if std::fs::read(&file).is_ok() {
            return; // root reads everything
        }
        let e = host
            .setup(f.relay_opts(&relay.url), &StaticToken("acct".into()))
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains(&file.display().to_string()), "{e}");
        mode(&file, 0o600);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
    }
}

/// The app, its daemon and the CLI change the policy at the same time: none
/// of them undoes what another saved.
#[tokio::test(flavor = "multi_thread")]
async fn policy_changes_made_at_once_are_all_kept() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct", "user-1", None);
    let f = fixture();
    f.host()
        .setup(f.relay_opts(&relay.url), &StaticToken("acct".into()))
        .await
        .unwrap();
    for round in 0..20u32 {
        let start = std::sync::Barrier::new(3);
        std::thread::scope(|s| {
            s.spawn(|| {
                start.wait();
                for i in 0..5 {
                    let allow = [format!("friend-{round}-{i}@example.com")];
                    f.host().sync_policy_shares(&allow, &allow).unwrap();
                }
            });
            s.spawn(|| {
                start.wait();
                for i in 0..5 {
                    let edge = (format!("wss://edge-{round}-{i}.example.com"), "t".into());
                    f.host().set_share_edges(&[edge]).unwrap();
                }
            });
            let (host, start) = (f.host(), &start);
            let on = tokio::runtime::Handle::current();
            s.spawn(move || {
                start.wait();
                let change = HostSettingsChange {
                    max_spaces: Some(100 + round),
                    ..Default::default()
                };
                on.block_on(host.configure(change)).unwrap();
            });
        });
        let p = f.host().policy().unwrap().unwrap();
        assert_eq!(p.allow, [format!("friend-{round}-4@example.com")]);
        assert_eq!(p.viewers, p.allow);
        assert_eq!(p.edges.len(), 1);
        assert_eq!(p.edges[0].url, format!("wss://edge-{round}-4.example.com"));
        assert_eq!(p.max_spaces, 100 + round);
    }
}

/// "Stop sharing" pressed while a rename waits for the relay stays: the
/// rename saves the name, not the settings it read before.
#[tokio::test]
async fn a_rename_does_not_undo_a_stop_made_meanwhile() {
    let f = fixture();
    let relay = FakeRelay::start().await;
    relay.add_account("acct", "user-1", None);
    let host = f.host();
    host.setup(f.relay_opts(&relay.url), &StaticToken("acct".into()))
        .await
        .unwrap();

    /// The account's token comes after the owner stopped sharing.
    struct StopsFirst(Host);
    #[async_trait::async_trait]
    impl AccountTokens for StopsFirst {
        async fn access_token(&self) -> Result<String> {
            self.0.stop_sharing().await?;
            Ok("acct".into())
        }
    }
    host.update(Some("studio".into()), None, &StopsFirst(f.host()))
        .await
        .unwrap();
    let config = host.config().unwrap().unwrap();
    assert_eq!(config.name, "studio");
    assert!(!config.sharing, "the rename turned sharing back on");
}

/// Waiting for a computer to use a pairing code (up to half an hour) goes on
/// when the relay is away for a moment.
#[tokio::test]
async fn the_wait_for_a_paired_computer_outlives_a_relay_deploy() {
    let relay = FakeRelay::start().await;
    relay.add_account("acct", "user-1", None);
    let client = RelayClient::new(&relay.url).unwrap();
    let code = client
        .create_pairing_code("acct", &PairingCodeRequest::default())
        .await
        .unwrap();
    client.revoke_pairing_code("acct", &code.id).await.unwrap();
    relay.fail_reads(&[503, 502]);
    let api = crate::spaces_api::SpacesApiClient::new(&relay.url).unwrap();
    let e = client
        .add_paired_machine_to_team(
            &api,
            "acct",
            &code.id,
            "org-1",
            u64::MAX,
            std::time::Duration::from_millis(5),
            |_| {},
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("was revoked"), "{e}");
}
