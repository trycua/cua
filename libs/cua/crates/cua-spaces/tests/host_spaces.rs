//! The host half of "Spaces on your machines", hermetic: a host set up
//! against the fake relay directory (`cua_host::testing::FakeRelay`), a
//! local runtime whose instances are a mock spacesd, and
//! `HostSpacesServer` (what the host's daemon serves). A create checks the
//! host's settings and the caller, keeps the limits, attaches the new Space
//! to the relay machine the caller registered, and every create, delete and
//! refusal is a line in the host's hash-chained Spaces audit. The driver
//! side (relay callers, the desktop kept private) is tested in
//! cua-spacesd-server (`tests/host_spaces.rs`); the whole path in the
//! opt-in e2e (`tests/e2e/run-host-spaces-e2e.sh`).

use async_trait::async_trait;
use cua_host::provided::{self, ProvidedSpace};
use cua_host::service::FakeServiceManager;
use cua_host::testing::FakeRelay;
use cua_host::{Host, HostProfile, HostSettingsChange, SetupOptions, StaticToken};
use cua_proto::env::v1 as pb;
use cua_sandbox_core::{
    InstanceStatus, LocalEndpoints, LocalInstance, LocalRuntime, LocalStartSpec, LocalSummary,
    RuntimeError,
};
use cua_spaces::Spaces;
use cua_spaces::host_spaces::{HostCaller, HostSpacesServer, to_status};
use cua_spacesd_client::testing::{MockAuth, MockServer};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// A local runtime whose instances are one mock spacesd on loopback.
struct FakeRuntime {
    port: u16,
    started: Mutex<Vec<LocalStartSpec>>,
    deleted: Mutex<Vec<String>>,
    running: Mutex<BTreeMap<String, bool>>,
    paused: Mutex<std::collections::BTreeSet<String>>,
    /// Starts never finish (a boot a cancel cuts off).
    hang: std::sync::atomic::AtomicBool,
    /// Starts fail with this (a container engine that does not answer).
    fail: Mutex<Option<String>>,
    /// Starts first download an image of this many bytes, slowly,
    /// reporting it as create progress (as Lume's pull does).
    pull_bytes: Mutex<Option<u64>>,
    /// The download stops at this step of 30 with this error (Lume's pull
    /// failed, or Lume died under it).
    pull_stops: Mutex<Option<(u64, String)>>,
    /// The download stops only once this turns true (the caller has seen it
    /// running), so a test waits on what the client saw, not on timing.
    pull_stop_when: Mutex<Option<tokio::sync::watch::Receiver<bool>>>,
    /// Egress policies the runtime enforces, by instance (`set_egress`,
    /// and a start's spec).
    egress: Mutex<BTreeMap<String, cua_vmm::egress::EgressPolicy>>,
    /// Checkpoints taken.
    checkpoints: Mutex<std::collections::BTreeSet<String>>,
    /// Run `cua_vmm::cloudinit::check_guest_support` before accepting a start,
    /// mirroring QEMU's preboot guard.
    check_guest_support: std::sync::atomic::AtomicBool,
    /// Forks get an identity (token) of their own, as a VM's do.
    own_identity: std::sync::atomic::AtomicBool,
    /// Forks made apart from their source's tree.
    apart: Mutex<Vec<String>>,
    /// Deletes never finish (an engine that takes longer than the call).
    delete_hangs: std::sync::atomic::AtomicBool,
    /// Deletes fail with this.
    delete_fails: Mutex<Option<String>>,
    /// Setting an egress policy never finishes.
    egress_hangs: std::sync::atomic::AtomicBool,
    /// A start writes something unreadable over this file.
    spoils: Mutex<Option<std::path::PathBuf>>,
    /// Instances answer on this port instead.
    other_port: Mutex<Option<u16>>,
    /// The host does what it is asked to, but its answers to creates are
    /// lost on the way.
    lose_answers: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl LocalRuntime for FakeRuntime {
    fn backend(&self) -> String {
        "fake".into()
    }
    async fn start(&self, spec: &LocalStartSpec) -> Result<LocalInstance, RuntimeError> {
        if let Some(e) = self.fail.lock().unwrap().clone() {
            return Err(RuntimeError::Other(e));
        }
        if self
            .check_guest_support
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            let os = match spec.os.to_ascii_lowercase().as_str() {
                "windows" => cua_vmm::types::GuestOs::Windows,
                "macos" | "darwin" => cua_vmm::types::GuestOs::Macos,
                _ => cua_vmm::types::GuestOs::Linux,
            };
            let mut vmm =
                cua_vmm::types::StartSpec::new(&spec.name, cua_vmm::types::ImageSource::Existing)
                    .os(os);
            vmm.env = spec.env.clone();
            vmm.command = spec.command.clone();
            if let Err(e) = cua_vmm::cloudinit::check_guest_support(&vmm) {
                return Err(match e {
                    cua_vmm::VmmError::Unsupported { backend, op } => RuntimeError::Unsupported {
                        backend: backend.to_string(),
                        op: op.to_string(),
                    },
                    other => RuntimeError::Other(other.to_string()),
                });
            }
        }
        let pull = *self.pull_bytes.lock().unwrap();
        if let Some(total) = pull {
            use cua_sandbox_core::progress::{Phase, Progress, Transfer, report};
            let stops = self.pull_stops.lock().unwrap().clone();
            let stop_when = self.pull_stop_when.lock().unwrap().clone();
            for i in 0..=30u64 {
                if let Some((_, e)) = stops.as_ref().filter(|(at, _)| *at == i) {
                    if let Some(mut seen) = stop_when {
                        // Bounded: a client that never sees the download
                        // fails the test's own assertion, not a hang.
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(60),
                            seen.wait_for(|s| *s),
                        )
                        .await;
                    }
                    return Err(RuntimeError::Other(e.clone()));
                }
                let done = total * i / 30;
                report(
                    Progress::phase(Phase::Pulling)
                        .detail("ghcr.io/trycua/macos:26")
                        .fraction(done as f64 / total as f64)
                        .bytes(Transfer {
                            done,
                            total,
                            per_second: Some(total as f64 / 3.0),
                        }),
                );
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            report(Progress::phase(Phase::Creating));
            report(Progress::phase(Phase::Booting));
            // A boot takes a while (a macOS VM's, a minute or more).
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        }
        self.started.lock().unwrap().push(spec.clone());
        if let Some(file) = self.spoils.lock().unwrap().take() {
            std::fs::write(file, "{").unwrap();
        }
        if !spec.egress.is_empty() {
            self.egress
                .lock()
                .unwrap()
                .insert(spec.name.clone(), spec.egress.clone());
        }
        self.running.lock().unwrap().insert(spec.name.clone(), true);
        if self.hang.load(std::sync::atomic::Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        Ok(LocalInstance {
            name: spec.name.clone(),
            backend: "fake".into(),
            status: InstanceStatus::Running,
            endpoints: self.endpoints(&spec.name).await?,
        })
    }
    async fn stop(&self, name: &str) -> Result<(), RuntimeError> {
        self.running.lock().unwrap().insert(name.into(), false);
        Ok(())
    }
    async fn set_egress(
        &self,
        name: &str,
        policy: &cua_vmm::egress::EgressPolicy,
    ) -> Result<cua_vmm::egress::Enforcement, RuntimeError> {
        if self.egress_hangs.load(std::sync::atomic::Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        self.egress
            .lock()
            .unwrap()
            .insert(name.into(), policy.clone());
        Ok(cua_vmm::egress::Enforcement::Host)
    }
    async fn egress(&self, name: &str) -> Result<cua_vmm::egress::EgressPolicy, RuntimeError> {
        Ok(self
            .egress
            .lock()
            .unwrap()
            .get(name)
            .cloned()
            .unwrap_or_default())
    }
    /// Pauses in memory, as a container does.
    async fn suspend(&self, name: &str) -> Result<(), RuntimeError> {
        self.paused.lock().unwrap().insert(name.into());
        Ok(())
    }
    fn power_control(&self, _runtime_type: &str) -> Option<cua_sandbox_core::PowerControl> {
        Some(cua_sandbox_core::PowerControl::Suspend)
    }
    async fn resume(&self, name: &str) -> Result<LocalInstance, RuntimeError> {
        self.paused.lock().unwrap().remove(name);
        self.running.lock().unwrap().insert(name.into(), true);
        Ok(LocalInstance {
            name: name.into(),
            backend: "fake".into(),
            status: InstanceStatus::Running,
            endpoints: self.endpoints(name).await?,
        })
    }
    async fn fork(&self, source: &str, new_name: &str) -> Result<(), RuntimeError> {
        let known = self.checkpoints.lock().unwrap().contains(source)
            || self.running.lock().unwrap().contains_key(source);
        if !known {
            return Err(RuntimeError::NotFound(source.into()));
        }
        self.running.lock().unwrap().insert(new_name.into(), false);
        Ok(())
    }
    async fn fork_apart(
        &self,
        _runtime_type: Option<&str>,
        source: &str,
        new_name: &str,
    ) -> Result<(), RuntimeError> {
        self.fork(source, new_name).await?;
        self.apart.lock().unwrap().push(new_name.into());
        Ok(())
    }
    fn fork_has_own_identity(&self, _runtime_type: &str) -> bool {
        self.own_identity.load(std::sync::atomic::Ordering::SeqCst)
    }
    async fn checkpoint(&self, name: &str, checkpoint: &str) -> Result<(), RuntimeError> {
        if !self.running.lock().unwrap().contains_key(name) {
            return Err(RuntimeError::NotFound(name.into()));
        }
        self.checkpoints.lock().unwrap().insert(checkpoint.into());
        Ok(())
    }
    async fn delete_checkpoint(&self, _rt: &str, checkpoint: &str) -> Result<(), RuntimeError> {
        if self.checkpoints.lock().unwrap().remove(checkpoint) {
            Ok(())
        } else {
            Err(RuntimeError::NotFound(checkpoint.into()))
        }
    }
    async fn list(&self) -> Result<Vec<LocalSummary>, RuntimeError> {
        Ok(vec![])
    }
    async fn status(&self, name: &str) -> Result<InstanceStatus, RuntimeError> {
        if self.paused.lock().unwrap().contains(name) {
            return Ok(InstanceStatus::Paused);
        }
        match self.running.lock().unwrap().get(name) {
            Some(true) => Ok(InstanceStatus::Running),
            Some(false) => Ok(InstanceStatus::Stopped),
            None => Err(RuntimeError::NotFound(name.into())),
        }
    }
    async fn delete(&self, name: &str) -> Result<(), RuntimeError> {
        if self.delete_hangs.load(std::sync::atomic::Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if let Some(e) = self.delete_fails.lock().unwrap().clone() {
            return Err(RuntimeError::Other(e));
        }
        self.deleted.lock().unwrap().push(name.into());
        self.running.lock().unwrap().remove(name);
        Ok(())
    }
    async fn endpoints(&self, _name: &str) -> Result<LocalEndpoints, RuntimeError> {
        Ok(LocalEndpoints {
            host: "127.0.0.1".into(),
            ports: [(
                3211u16,
                self.other_port.lock().unwrap().unwrap_or(self.port),
            )]
            .into(),
            ..Default::default()
        })
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    home: std::path::PathBuf,
    relay: FakeRelay,
    env: MockServer,
    rt: Arc<FakeRuntime>,
    spaces: Spaces,
    server: Arc<HostSpacesServer>,
}

/// A host set up as a spare machine (desktop off, provides Spaces).
async fn fixture(profile: HostProfile) -> Fixture {
    let relay = FakeRelay::start().await;
    relay.add_account("ada-token", "ada", Some("ada@example.com"));
    relay.add_account("bob-token", "bob", Some("bob@example.com"));
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join(".cua");
    let driver = dir.path().join("cua-spacesd");
    std::fs::write(&driver, b"#!/bin/sh\n").unwrap();
    let mut opts = SetupOptions::relay(&relay.url).profile(profile);
    if profile == HostProfile::Desktop {
        // A desktop that does not provide Spaces (`--no-provide-spaces`;
        // a new setup provides them by default).
        opts.provide_spaces = Some(false);
    }
    opts.name = Some("Mac mini (spare)".into());
    opts.driver_bin = Some(driver);
    Host::new(&home)
        .with_service_manager(Arc::new(FakeServiceManager::default()))
        .setup(opts, &StaticToken("ada-token".into()))
        .await
        .unwrap();
    runtime_fixture(dir, home, relay).await
}

/// A spare machine set up in direct mode on loopback (no relay account):
/// the Spaces it provides are forwarded on 127.0.0.1.
async fn direct_fixture() -> Fixture {
    let relay = FakeRelay::start().await;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join(".cua");
    let driver = dir.path().join("cua-spacesd");
    std::fs::write(&driver, b"#!/bin/sh\n").unwrap();
    let mut opts = SetupOptions::direct("127.0.0.1:0".parse().unwrap()).profile(HostProfile::Spare);
    opts.name = Some("Mac mini (spare)".into());
    opts.driver_bin = Some(driver);
    Host::new(&home)
        .with_service_manager(Arc::new(FakeServiceManager::default()))
        .setup(opts, &cua_host::NoAccount)
        .await
        .unwrap();
    runtime_fixture(dir, home, relay).await
}

/// The host's runtime (instances are one mock spacesd) and its server.
async fn runtime_fixture(
    dir: tempfile::TempDir,
    home: std::path::PathBuf,
    relay: FakeRelay,
) -> Fixture {
    let env = MockServer::start(MockAuth::default()).await;
    env.state.advertise(&["relay_attach"]);
    let rt = Arc::new(FakeRuntime {
        port: env.addr.port(),
        started: Mutex::default(),
        deleted: Mutex::default(),
        running: Mutex::default(),
        paused: Mutex::default(),
        hang: Default::default(),
        fail: Mutex::default(),
        pull_stops: Mutex::default(),
        pull_stop_when: Mutex::default(),
        pull_bytes: Mutex::default(),
        egress: Mutex::default(),
        checkpoints: Mutex::default(),
        check_guest_support: Default::default(),
        own_identity: Default::default(),
        apart: Mutex::default(),
        delete_hangs: Default::default(),
        delete_fails: Mutex::default(),
        egress_hangs: Default::default(),
        spoils: Mutex::default(),
        other_port: Mutex::default(),
        lose_answers: Default::default(),
    });
    let spaces = Spaces::builder()
        .home(&home)
        .sandboxes(
            cua_sandbox_core::Sandboxes::builder()
                .local(rt.clone())
                .state_dir(dir.path().join("state"))
                .build(),
        )
        .build();
    Fixture {
        server: HostSpacesServer::with_registry(spaces.clone(), Arc::new(public_registry())),
        spaces,
        _dir: dir,
        home,
        relay,
        env,
        rt,
    }
}

/// The public registries an editor's images are read from.
fn public_registry() -> cua_image::testing::FakeRegistry {
    let mut reg = cua_image::testing::FakeRegistry::default();
    let arches = ["amd64", "arm64"];
    for image in [
        "ghcr.io/trycua/linux:24.04",
        "ghcr.io/acme/tool:1",
        "docker.io/library/ubuntu:24.04",
        "docker.io/library/deadbeef:latest",
    ] {
        reg.index(image, &arches, false, None);
    }
    reg.index("ghcr.io/trycua/windows:2022-disk", &["amd64"], true, None);
    for private in ["ghcr.io/acme/private:1", "docker.io/library/myapp:latest"] {
        reg.refuse.insert(private.into(), "unauthorized");
    }
    reg
}

fn ada() -> HostCaller {
    HostCaller::from_metadata(Some(
        r#"{"account":"ada","email":"ada@example.com","role":"owner","via":"relay"}"#,
    ))
    .unwrap()
}

fn bob() -> HostCaller {
    HostCaller::from_metadata(Some(
        r#"{"account":"bob","email":"bob@example.com","role":"shared","via":"relay"}"#,
    ))
    .unwrap()
}

impl Fixture {
    fn host_dir(&self) -> std::path::PathBuf {
        self.home.join("host")
    }

    fn audit(&self) -> Vec<(String, String, String)> {
        let r = provided::read_audit(&self.host_dir(), 100);
        assert_eq!(r.error, None);
        r.recent
            .into_iter()
            .rev()
            .map(|e| (e.action, e.who, e.space))
            .collect()
    }

    /// What the client does first: a relay machine for the new Space, as
    /// `token`'s account.
    async fn register(&self, token: &str, id: &str) -> pb::AttachRelayRequest {
        let reg = cua_host::RelayClient::new(&self.relay.url)
            .unwrap()
            .register(
                token,
                &cua_host::relay::RegisterRequest {
                    id: id.into(),
                    name: id.into(),
                    allow: vec![],
                    host: None,
                    meta: Default::default(),
                },
            )
            .await
            .unwrap();
        pb::AttachRelayRequest {
            relay_url: self.relay.url.clone(),
            machine_token: reg.machine_token,
            machine_id: id.into(),
            relay_jwks_json: reg.jwks.to_string(),
            owner: reg.machine.owner.id,
            owner_email: reg.machine.owner.email.unwrap_or_default(),
        }
    }

    async fn create(
        &self,
        who: &HostCaller,
        image: &str,
        attach: pb::AttachRelayRequest,
    ) -> cua_spaces::Result<pb::HostSpace> {
        self.server
            .create(
                who,
                pb::CreateHostSpaceRequest {
                    image: image.into(),
                    attach: Some(attach),
                    ..Default::default()
                },
            )
            .await
    }
}

#[tokio::test]
async fn the_host_creates_attaches_lists_and_deletes_with_an_audit() {
    let f = fixture(HostProfile::Spare).await;
    let attach = f.register("ada-token", "space-ada00001").await;
    let space = f.create(&ada(), "linux", attach.clone()).await.unwrap();
    assert_eq!(space.relay_machine, "space-ada00001");
    assert!(space.local_space.starts_with("local:"), "{space:?}");
    assert!(space.image.contains("linux"), "{}", space.image);
    assert_eq!(space.created_by, "<ada@example.com> (ada)");
    // The runtime started it with a fresh token and the image resolved
    // from its alias.
    let started = f.rt.started.lock().unwrap()[0].clone();
    assert!(started.image.contains("trycua/linux"), "{}", started.image);
    // Its own driver joined the relay machine the caller registered (a
    // loopback relay is named as the guest reaches the host).
    let attached = f.env.state.relay_attached.lock().unwrap().clone().unwrap();
    assert_eq!(attached.machine_id, "space-ada00001");
    assert_eq!(attached.machine_token, attach.machine_token);
    assert!(
        attached.relay_url.contains("host.docker.internal"),
        "{}",
        attached.relay_url
    );

    // Bob (an editor of the host) creates his own and sees only his.
    let bobs = f
        .create(
            &bob(),
            "linux",
            f.register("bob-token", "space-bob00001").await,
        )
        .await
        .unwrap();
    let seen = f.server.get(&bob()).await.unwrap();
    assert_eq!(
        seen.spaces
            .iter()
            .map(|s| s.relay_machine.as_str())
            .collect::<Vec<_>>(),
        ["space-bob00001"]
    );
    assert!(seen.audit.is_empty(), "only the owner reads the audit");
    let owner = f.server.get(&ada()).await.unwrap();
    assert_eq!(owner.name, "Mac mini (spare)");
    let settings = owner.settings.unwrap();
    assert!(!settings.share_desktop && settings.provide_spaces);
    assert_eq!(owner.spaces.len(), 2);
    let spaces_cap = owner
        .capacity
        .iter()
        .find(|c| c.resource == "spaces")
        .unwrap();
    assert_eq!((spaces_cap.used, spaces_cap.limit), (2, 4));

    // Bob cannot delete Ada's; the owner can delete anyone's.
    let e = f
        .server
        .delete(&bob(), &space.relay_machine)
        .await
        .unwrap_err();
    assert_eq!(e.tag(), "permission_denied", "{e}");
    let msg = f.server.delete(&ada(), &bobs.relay_machine).await.unwrap();
    assert!(msg.contains("Deleted relay:space-bob00001"), "{msg}");
    // Its relay machine went with it (removed with its own machine token).
    assert!(f.relay.machine("space-bob00001").is_none());
    let deleted_name = bobs.local_space.trim_start_matches("local:").to_string();
    assert!(f.rt.deleted.lock().unwrap().contains(&deleted_name));
    f.server
        .delete(&ada(), &format!("relay:{}", space.relay_machine))
        .await
        .unwrap();
    assert!(provided::load_provided(&f.host_dir()).unwrap().is_empty());

    // The host's status (what its apps show) carries the audit.
    let status = Host::new(&f.home)
        .with_service_manager(Arc::new(FakeServiceManager::default()))
        .status()
        .await
        .unwrap();
    assert!(status.provided_spaces.is_empty());
    let actions: Vec<(String, String, String)> = f.audit();
    assert_eq!(
        actions
            .iter()
            .map(|(a, _, s)| format!("{a} {s}"))
            .collect::<Vec<_>>(),
        [
            "config Mac mini (spare)",
            "create space-ada00001",
            "create space-bob00001",
            "refused space-ada00001",
            "delete space-bob00001",
            "delete space-ada00001",
        ]
    );
    assert_eq!(status.spaces_audit.len(), 6);
    assert_eq!(actions[3].1, "<bob@example.com> (bob)");
}

/// A Space this machine provides is listed once, as its local Space: its
/// relay machine (it joined the relay as its own) is not listed again under
/// the host (CUA-1527). Another device of the account still sees the relay one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provided_space_is_listed_once_on_the_host_that_provides_it() {
    let f = fixture(HostProfile::Spare).await;
    let attach = f.register("ada-token", "space-ada00001").await;
    let space = f.create(&ada(), "linux", attach).await.unwrap();
    f.spaces.set_relay(Some(cua_spaces::RelayAccount::new(
        &f.relay.url,
        Arc::new(StaticToken("ada-token".into())),
    )));
    let listed = f.spaces.list_all().await.unwrap();
    let ids: Vec<&str> = listed.iter().map(|s| s.id.as_str()).collect();
    assert!(ids.contains(&space.local_space.as_str()), "{ids:?}");
    assert!(
        !ids.contains(&"relay:space-ada00001"),
        "the same Space is not listed twice: {ids:?}"
    );

    // Another device of the account has no local copy: it lists the relay one.
    let (_host, other, _dir) = client_fixture(&f).await;
    let theirs = other.list_all().await.unwrap();
    assert!(
        theirs.iter().any(|s| s.id == "relay:space-ada00001"),
        "{:?}",
        theirs.iter().map(|s| &s.id).collect::<Vec<_>>()
    );
}

/// An image whose cua-spacesd predates relay_attach: the create fails
/// saying the image is too old to be reached from other devices and needs
/// republishing, and leaves nothing behind.
#[tokio::test]
async fn an_image_too_old_for_the_relay_says_so_and_is_removed() {
    let f = fixture(HostProfile::Spare).await;
    f.env.state.unadvertise(&["relay_attach"]);
    f.env.state.set_version("0.1.0");
    let attach = f.register("ada-token", "space-ada00001").await;
    let e = f
        .create(&ada(), "linux", attach)
        .await
        .unwrap_err()
        .to_string();
    // It names the version it found and the release to update to (#4480).
    assert!(e.contains("cua-spacesd 0.1.0 is too old"), "{e}");
    assert!(e.contains("cua-spacesd 0.2.2 or newer"), "{e}");
    assert!(
        e.contains("too old to be reached from your other devices"),
        "{e}"
    );
    assert!(e.contains("needs republishing"), "{e}");
    assert!(e.contains("trycua/linux"), "names the image: {e}");
    assert_eq!(
        f.rt.deleted.lock().unwrap().len(),
        1,
        "the Space is deleted"
    );
    assert!(f.server.get(&ada()).await.unwrap().spaces.is_empty());
}

#[tokio::test]
async fn a_host_that_does_not_provide_spaces_refuses_and_says_how() {
    let f = fixture(HostProfile::Desktop).await;
    let e = f
        .create(
            &ada(),
            "linux",
            f.register("ada-token", "space-ada00002").await,
        )
        .await
        .unwrap_err();
    assert_eq!(e.tag(), "host_capability_missing", "{e}");
    assert!(e.to_string().contains("--provide-spaces on"), "{e}");
    assert!(f.rt.started.lock().unwrap().is_empty());
    assert_eq!(f.audit().last().unwrap().0, "refused");

    // A viewer (never forwarded by the driver, but refused here too).
    Host::new(&f.home)
        .with_service_manager(Arc::new(FakeServiceManager::default()))
        .configure(HostSettingsChange {
            provide_spaces: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    let viewer = HostCaller::from_metadata(Some(r#"{"account":"eve","role":"viewer"}"#)).unwrap();
    let e = f
        .create(
            &viewer,
            "linux",
            f.register("ada-token", "space-ada00003").await,
        )
        .await
        .unwrap_err();
    assert_eq!(e.tag(), "permission_denied", "{e}");
    // Without the relay machine the caller registered there is nothing to
    // attach the Space to.
    let e = f
        .server
        .create(&ada(), pb::CreateHostSpaceRequest::default())
        .await
        .unwrap_err();
    assert_eq!(e.tag(), "invalid_argument", "{e}");
    assert!(f.rt.started.lock().unwrap().is_empty());
}

#[tokio::test]
async fn limits_two_macos_vms_per_mac_and_the_hosts_own() {
    let f = fixture(HostProfile::Spare).await;
    // Two macOS VMs already run on this host.
    let running = |n: u32| ProvidedSpace {
        relay_machine: format!("space-mac0000{n}"),
        local_space: format!("local:mac-{n}"),
        image: "ghcr.io/trycua/macos:26".into(),
        os: "macos".into(),
        created_by_account: "ada".into(),
        ..Default::default()
    };
    provided::save_provided(&f.host_dir(), &[running(1), running(2)]).unwrap();
    // Their sandboxes exist (a provided Space whose sandbox is gone is
    // forgotten when the host reports its status).
    for n in [1, 2] {
        f.rt.running
            .lock()
            .unwrap()
            .insert(format!("mac-{n}"), true);
        f.spaces
            .sandboxes()
            .state()
            .save(&cua_sandbox_core::SandboxState::Local(
                cua_sandbox_core::LocalState {
                    name: format!("mac-{n}"),
                    runtime_type: "fake".into(),
                    status: "running".into(),
                    ..Default::default()
                },
            ))
            .unwrap();
    }
    let e = f
        .create(
            &ada(),
            "macos:26",
            f.register("ada-token", "space-mac00003").await,
        )
        .await
        .unwrap_err();
    if cfg!(target_os = "macos") {
        assert_eq!(e.tag(), "limit_exceeded", "{e}");
        assert!(e.to_string().contains("Apple's macOS license"), "{e}");
        let caps = f.server.get(&ada()).await.unwrap().capacity;
        let mac = caps.iter().find(|c| c.resource == "macos_vms").unwrap();
        assert_eq!((mac.used, mac.limit), (2, 2));
    } else {
        // Only a Mac runs macOS VMs.
        assert_eq!(e.tag(), "host_capability_missing", "{e}");
        assert!(e.to_string().contains("need a Mac host"), "{e}");
    }
    assert!(f.rt.started.lock().unwrap().is_empty(), "nothing started");
    assert_eq!(f.audit().last().unwrap().0, "refused");

    // The host's own limit on every Space.
    Host::new(&f.home)
        .with_service_manager(Arc::new(FakeServiceManager::default()))
        .configure(HostSettingsChange {
            max_spaces: Some(2),
            ..Default::default()
        })
        .await
        .unwrap();
    let e = f
        .create(
            &ada(),
            "linux",
            f.register("ada-token", "space-lin00001").await,
        )
        .await
        .unwrap_err();
    assert_eq!(e.tag(), "limit_exceeded", "{e}");
    assert!(e.to_string().contains("--max-spaces"), "{e}");
}

/// A provided Space of `memory_mb` and `disk_gb` that exists on the host.
fn provided_of(f: &Fixture, n: u32, memory_mb: u64, disk_gb: u32) -> ProvidedSpace {
    f.rt.running
        .lock()
        .unwrap()
        .insert(format!("limit-{n}"), true);
    f.spaces
        .sandboxes()
        .state()
        .save(&cua_sandbox_core::SandboxState::Local(
            cua_sandbox_core::LocalState {
                name: format!("limit-{n}"),
                runtime_type: "fake".into(),
                status: "running".into(),
                ..Default::default()
            },
        ))
        .unwrap();
    ProvidedSpace {
        relay_machine: format!("space-limit0000{n}"),
        local_space: format!("local:limit-{n}"),
        image: "linux".into(),
        os: "linux".into(),
        created_by_account: "ada".into(),
        memory_mb,
        disk_gb,
        ..Default::default()
    }
}

async fn ask_bob(
    f: &Fixture,
    memory_mb: u64,
    disk_gb: u32,
    attach: pb::AttachRelayRequest,
) -> cua_spaces::Result<pb::HostSpace> {
    f.server
        .create(
            &bob(),
            pb::CreateHostSpaceRequest {
                image: "linux".into(),
                memory_mb,
                disk_gb,
                attach: Some(attach),
                ..Default::default()
            },
        )
        .await
}

async fn configure(f: &Fixture, change: HostSettingsChange) {
    Host::new(&f.home)
        .with_service_manager(Arc::new(FakeServiceManager::default()))
        .configure(change)
        .await
        .unwrap();
}

/// The owner's limits on the Spaces other machines create here: memory and
/// disk in total. A create past one is refused for any requester with "has
/// no room for another Space"; a limit lowered below what runs stops
/// nothing (it only refuses new ones); the use is reported live.
#[tokio::test]
async fn memory_and_disk_limits_refuse_what_does_not_fit_and_stop_nothing() {
    let f = fixture(HostProfile::Spare).await;
    provided::save_provided(&f.host_dir(), &[provided_of(&f, 1, 6144, 40)]).unwrap();
    configure(
        &f,
        HostSettingsChange {
            max_spaces: Some(0),
            max_memory_gb: Some(8),
            max_disk_gb: Some(100),
            ..Default::default()
        },
    )
    .await;
    // 6 GB are given out of 8: another 4 GB does not fit, whoever asks (an
    // editor of the machine, as an agent or a child Space's overflow would).
    for (who, id) in [(bob(), "space-mem00001"), (ada(), "space-mem00002")] {
        let e = f
            .server
            .create(
                &who,
                pb::CreateHostSpaceRequest {
                    image: "linux".into(),
                    memory_mb: 4096,
                    attach: Some(f.register("ada-token", id).await),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(e.tag(), "limit_exceeded", "{e}");
        let m = e.to_string();
        assert!(m.contains("has no room for another Space"), "{m}");
        assert!(
            m.contains("Mac mini (spare)") && m.contains("--max-memory"),
            "{m}"
        );
    }
    assert!(f.rt.started.lock().unwrap().is_empty(), "nothing started");
    assert_eq!(f.audit().last().unwrap().0, "refused");
    // A smaller one fits exactly (6 + 2 = 8 GB), and the use says so.
    ask_bob(
        &f,
        2048,
        10,
        f.register("ada-token", "space-mem00003").await,
    )
    .await
    .unwrap();
    let caps = f.server.get(&ada()).await.unwrap().capacity;
    let c = |r: &str| {
        caps.iter()
            .find(|c| c.resource == r)
            .map(|c| (c.used, c.limit))
    };
    assert_eq!(c("memory_gb"), Some((8, 8)));
    assert_eq!(c("disk_gb"), Some((50, 100)));
    assert_eq!(c("spaces"), Some((2, 0)));
    // Disk: 50 of 100 GB are given; lowering the limit to 30 stops nothing,
    // shows as over, and refuses the next one.
    configure(
        &f,
        HostSettingsChange {
            max_disk_gb: Some(30),
            max_memory_gb: Some(0),
            ..Default::default()
        },
    )
    .await;
    let caps = f.server.get(&ada()).await.unwrap().capacity;
    assert_eq!(
        caps.iter()
            .find(|c| c.resource == "disk_gb")
            .map(|c| (c.used, c.limit)),
        Some((50, 30))
    );
    let e = ask_bob(&f, 1024, 5, f.register("ada-token", "space-disk0001").await)
        .await
        .unwrap_err();
    assert_eq!(e.tag(), "limit_exceeded", "{e}");
    assert!(
        e.to_string().contains("has no room for another Space"),
        "{e}"
    );
    assert!(e.to_string().contains("--max-disk"), "{e}");
    assert!(
        f.rt.deleted.lock().unwrap().is_empty(),
        "nothing was stopped or removed"
    );
    assert_eq!(provided::load_provided(&f.host_dir()).unwrap().len(), 2);
    // No limit (0) gives the room back.
    configure(
        &f,
        HostSettingsChange {
            max_disk_gb: Some(0),
            max_memory_gb: Some(0),
            ..Default::default()
        },
    )
    .await;
    ask_bob(&f, 1024, 5, f.register("ada-token", "space-disk0002").await)
        .await
        .unwrap();
}

/// The owner's Space limit is refused with the same words, and a Space
/// made here by another machine gets the longest running time the owner set.
#[tokio::test]
async fn the_space_limit_says_no_room_and_a_run_time_limit_ends_a_space() {
    let f = fixture(HostProfile::Spare).await;
    provided::save_provided(&f.host_dir(), &[provided_of(&f, 1, 0, 0)]).unwrap();
    configure(
        &f,
        HostSettingsChange {
            max_spaces: Some(1),
            max_run_minutes: Some(5),
            ..Default::default()
        },
    )
    .await;
    let e = f
        .create(
            &ada(),
            "linux",
            f.register("ada-token", "space-room00001").await,
        )
        .await
        .unwrap_err();
    assert_eq!(e.tag(), "limit_exceeded", "{e}");
    assert!(
        e.to_string().contains("has no room for another Space"),
        "{e}"
    );
    assert!(e.to_string().contains("--max-spaces"), "{e}");
    configure(
        &f,
        HostSettingsChange {
            max_spaces: Some(3),
            ..Default::default()
        },
    )
    .await;
    let made = f
        .create(
            &ada(),
            "linux",
            f.register("ada-token", "space-room00002").await,
        )
        .await
        .unwrap();
    let life = f
        .spaces
        .lifetime(&made.local_space)
        .expect("a running time limit");
    assert_eq!(life.on_expire, "suspend", "turned off, not deleted");
    let left = life
        .expires_at()
        .duration_since(std::time::SystemTime::now())
        .unwrap();
    assert!(
        left > std::time::Duration::from_secs(240) && left <= std::time::Duration::from_secs(300),
        "{left:?}"
    );
    // Without the limit a Space has no lifetime.
    configure(
        &f,
        HostSettingsChange {
            max_run_minutes: Some(0),
            ..Default::default()
        },
    )
    .await;
    let free = f
        .create(
            &ada(),
            "linux",
            f.register("ada-token", "space-room00003").await,
        )
        .await
        .unwrap();
    assert!(f.spaces.lifetime(&free.local_space).is_none());
}

/// The owner deleting a provided Space on the host itself takes it off the
/// relay and the host's list too; a host that still provides Spaces is not
/// removed out from under them.
#[tokio::test]
async fn a_local_delete_on_the_host_forgets_the_provided_space() {
    let f = fixture(HostProfile::Spare).await;
    let space = f
        .create(
            &ada(),
            "linux",
            f.register("ada-token", "space-ada00009").await,
        )
        .await
        .unwrap();
    let host = Host::new(&f.home).with_service_manager(Arc::new(FakeServiceManager::default()));
    let e = host.remove().await.unwrap_err();
    assert!(e.to_string().contains(&space.local_space), "{e}");
    f.spaces.delete(&space.local_space).await.unwrap();
    assert!(provided::load_provided(&f.host_dir()).unwrap().is_empty());
    assert!(f.relay.machine("space-ada00009").is_none(), "off the relay");
    assert_eq!(
        f.audit().last().unwrap(),
        &(
            "delete".to_string(),
            "local".to_string(),
            "space-ada00009".to_string()
        )
    );
    host.remove().await.unwrap();
}

/// The caller gives up on a create (`CancelHostSpace`, by the relay machine
/// it registered): the host stops it and removes what it made; one that
/// already finished is deleted. Both are audited.
#[tokio::test]
async fn a_cancelled_host_create_stops_and_removes_what_it_made() {
    let f = fixture(HostProfile::Spare).await;
    f.rt.hang.store(true, std::sync::atomic::Ordering::SeqCst);
    let attach = f.register("ada-token", "space-ada00009").await;
    let server = f.server.clone();
    let create = tokio::spawn(async move {
        server
            .create(
                &ada(),
                pb::CreateHostSpaceRequest {
                    image: "linux".into(),
                    attach: Some(attach),
                    ..Default::default()
                },
            )
            .await
    });
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while f.rt.running.lock().unwrap().is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "never started");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let msg = f
        .server
        .cancel(&ada(), "relay:space-ada00009")
        .await
        .unwrap();
    assert!(msg.starts_with("Cancelled"), "{msg}");
    assert_eq!(create.await.unwrap().unwrap_err().tag(), "cancelled");
    assert!(f.rt.running.lock().unwrap().is_empty(), "its VM is gone");
    assert!(provided::load_provided(&f.host_dir()).unwrap().is_empty());
    // Again: nothing left to cancel.
    let again = f.server.cancel(&ada(), "space-ada00009").await.unwrap();
    assert!(again.contains("No create"), "{again}");

    // One that finished before the cancel arrived is deleted instead.
    f.rt.hang.store(false, std::sync::atomic::Ordering::SeqCst);
    let done = f
        .create(
            &ada(),
            "linux",
            f.register("ada-token", "space-ada0000a").await,
        )
        .await
        .unwrap();
    let msg = f.server.cancel(&ada(), &done.relay_machine).await.unwrap();
    assert!(msg.contains("Deleted relay:space-ada0000a"), "{msg}");
    assert!(provided::load_provided(&f.host_dir()).unwrap().is_empty());
    let actions: Vec<String> = f
        .audit()
        .into_iter()
        .map(|(a, _, s)| format!("{a} {s}"))
        .collect();
    assert!(
        actions.contains(&"cancel space-ada00009".to_string()),
        "{actions:?}"
    );
}

/// F65: a direct Space (no relay machine) whose create finished before the
/// cancel arrived is deleted by `CancelHostSpace` with its create key, as the
/// contract says, not left behind with "already created".
#[tokio::test]
async fn cancelling_a_finished_direct_create_deletes_its_space() {
    let f = direct_fixture().await;
    let local = HostCaller::local();
    let made = f
        .server
        .create(
            &local,
            pb::CreateHostSpaceRequest {
                image: "linux".into(),
                direct: true,
                name: "hc-f65".into(),
                create_key: "hc-f65".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(provided::load_provided(&f.host_dir()).unwrap().len(), 1);
    let msg = f.server.cancel(&local, "hc-f65").await.unwrap();
    assert!(!msg.contains("already created"), "{msg}");
    assert!(
        provided::load_provided(&f.host_dir()).unwrap().is_empty(),
        "the Space is deleted: {msg}"
    );
    assert!(
        !f.rt
            .running
            .lock()
            .unwrap()
            .keys()
            .any(|r| made.local_space.ends_with(r.as_str())),
        "its sandbox is gone"
    );
}

/// The owner turns a provided Space off and on (`SetHostSpacePower`): off
/// stops it, freeing the host, even where the runtime could suspend it; on
/// boots it and its driver joins its relay machine again with the machine
/// token the host keeps. Another account cannot touch it; both are audited.
/// A host in direct mode creates a Space for its token holder without the
/// relay: it forwards a port on its direct address to the Space's
/// cua-spacesd and hands back the Space's token; the Space turns off and on
/// with the same port and no relay attach; deleting it closes the port.
/// A relay host refuses a direct create and says how to set one up.
#[tokio::test]
async fn a_host_creates_a_microvm_space_when_asked() {
    let f = direct_fixture().await;
    let local = HostCaller::local();
    f.server
        .create(
            &local,
            pb::CreateHostSpaceRequest {
                image: "linux".into(),
                direct: true,
                kind: "microvm".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let started = f.rt.started.lock().unwrap();
    assert_eq!(
        started.last().and_then(|s| s.kind.as_deref()),
        Some("microvm"),
        "the host's runtime is asked for a microVM"
    );
}

#[tokio::test]
async fn a_direct_host_forwards_its_spaces_without_the_relay() {
    let f = direct_fixture().await;
    let local = HostCaller::local();
    let space = f
        .server
        .create(
            &local,
            pb::CreateHostSpaceRequest {
                image: "linux".into(),
                direct: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(space.relay_machine.is_empty(), "{space:?}");
    assert!(space.local_space.starts_with("local:"), "{space:?}");
    assert_ne!(space.direct_port, 0);
    assert!(!space.direct_token.is_empty());
    assert!(
        f.env.state.relay_attached.lock().unwrap().is_none(),
        "never attached to the relay"
    );
    // The forwarded port reaches the Space's cua-spacesd.
    let url = format!("http://127.0.0.1:{}", space.direct_port);
    cua_spacesd_client::SpacesdClient::connect(
        cua_spacesd_client::ConnectOptions::parse(&url)
            .unwrap()
            .token(space.direct_token.clone()),
    )
    .await
    .unwrap();
    // Listed with its port; the token only came with the create.
    let got = f.server.get(&local).await.unwrap();
    assert_eq!(got.spaces.len(), 1);
    assert_eq!(got.spaces[0].direct_port, space.direct_port);
    assert!(got.spaces[0].direct_token.is_empty());
    let recorded = provided::load_provided(&f.host_dir()).unwrap();
    assert!(recorded[0].is_direct() && recorded[0].machine_token.is_empty());

    // Off and on: the same port, no relay.
    let off = f
        .server
        .set_power(&local, &space.local_space, false)
        .await
        .unwrap();
    assert_eq!(off.state, "stopped");
    let on = f
        .server
        .set_power(&local, &space.local_space, true)
        .await
        .unwrap();
    assert_eq!(on.state, "running");
    assert!(
        on.message
            .starts_with(&format!("Started {}", space.local_space)),
        "{}",
        on.message
    );
    assert!(f.env.state.relay_attached.lock().unwrap().is_none());
    cua_spacesd_client::SpacesdClient::connect(
        cua_spacesd_client::ConnectOptions::parse(&url)
            .unwrap()
            .token(space.direct_token.clone()),
    )
    .await
    .unwrap();

    // Deleted: the port closes and the audit names the Space.
    let message = f.server.delete(&local, &space.local_space).await.unwrap();
    assert!(message.contains(&space.local_space), "{message}");
    assert!(provided::load_provided(&f.host_dir()).unwrap().is_empty());
    let mut closed = false;
    for _ in 0..50 {
        if tokio::net::TcpStream::connect(("127.0.0.1", space.direct_port as u16))
            .await
            .is_err()
        {
            closed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(closed, "the forwarded port closed");
    let actions: Vec<String> = f
        .audit()
        .into_iter()
        .map(|(a, _, s)| format!("{a} {s}"))
        .collect();
    assert!(
        actions.contains(&format!("create {}", space.local_space))
            && actions.contains(&format!("delete {}", space.local_space)),
        "{actions:?}"
    );

    // A relay host does not create direct Spaces.
    let relay_host = fixture(HostProfile::Spare).await;
    let e = relay_host
        .server
        .create(
            &ada(),
            pb::CreateHostSpaceRequest {
                image: "linux".into(),
                direct: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(e.tag(), "host_capability_missing", "{e}");
    assert!(e.to_string().contains("--direct"), "{e}");
}

/// A relay host creates a routed Space: no relay machine and no direct
/// address, only a forward on its loopback that callers open over the
/// host's channel; it survives a restart and goes with the Space.
#[tokio::test]
async fn a_relay_host_routes_a_space_through_itself() {
    let f = fixture(HostProfile::Spare).await;
    let before = provided_machines(&f).await;
    let space = f
        .server
        .create(
            &ada(),
            pb::CreateHostSpaceRequest {
                image: "linux".into(),
                routed: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(space.relay_machine.is_empty(), "{space:?}");
    assert_ne!(space.direct_port, 0);
    assert!(!space.direct_token.is_empty());
    assert!(
        f.env.state.relay_attached.lock().unwrap().is_none(),
        "never attached to the relay"
    );
    assert_eq!(
        provided_machines(&f).await,
        before,
        "no relay machine registered"
    );
    let recorded = provided::load_provided(&f.host_dir()).unwrap();
    assert!(recorded[0].routed && recorded[0].is_direct());
    // Its forward is on loopback and reaches the Space's cua-spacesd.
    let url = format!("http://127.0.0.1:{}", space.direct_port);
    cua_spacesd_client::SpacesdClient::connect(
        cua_spacesd_client::ConnectOptions::parse(&url)
            .unwrap()
            .token(space.direct_token.clone()),
    )
    .await
    .unwrap();
    // A new daemon opens it again on the same port.
    let port = space.direct_port as u16;
    let Fixture { server, spaces, .. } = f;
    drop(server);
    for _ in 0..50 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_err()
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let server = HostSpacesServer::new(spaces);
    server.restore_direct_forwards().await;
    cua_spacesd_client::SpacesdClient::connect(
        cua_spacesd_client::ConnectOptions::parse(&format!("http://127.0.0.1:{port}"))
            .unwrap()
            .token(space.direct_token.clone()),
    )
    .await
    .unwrap();
}

/// After the host's daemon starts again, the ports of the Spaces it
/// provides directly open again on the same numbers.
/// A Space whose sandbox was removed outside the host service (a container
/// removed with `docker rm`) is no longer listed: whoever placed a durable
/// Space here learns it is gone. A Space that is only stopped stays.
#[tokio::test]
async fn a_provided_space_whose_sandbox_is_gone_is_no_longer_listed() {
    let f = direct_fixture().await;
    let local = HostCaller::local();
    let create = || pb::CreateHostSpaceRequest {
        image: "linux".into(),
        direct: true,
        ..Default::default()
    };
    let kept = f.server.create(&local, create()).await.unwrap();
    let lost = f.server.create(&local, create()).await.unwrap();
    assert_eq!(f.server.get(&local).await.unwrap().spaces.len(), 2);
    // One is stopped (still there), the other removed from under the host.
    let name = |s: &pb::HostSpace| s.local_space.trim_start_matches("local:").to_string();
    f.rt.running.lock().unwrap().insert(name(&kept), false);
    f.rt.running.lock().unwrap().remove(&name(&lost));
    let got = f.server.get(&local).await.unwrap();
    let listed: Vec<_> = got.spaces.iter().map(|s| s.local_space.clone()).collect();
    assert_eq!(listed, vec![kept.local_space.clone()], "{listed:?}");
    let recorded = provided::load_provided(&f.host_dir()).unwrap();
    assert_eq!(recorded.len(), 1);
    assert!(
        f.audit()
            .iter()
            .any(|(action, _, space)| action == "delete" && *space == lost.local_space),
        "{:?}",
        f.audit()
    );
}

#[tokio::test]
async fn a_restarted_direct_host_reopens_its_forwards() {
    let f = direct_fixture().await;
    let space = f
        .server
        .create(
            &HostCaller::local(),
            pb::CreateHostSpaceRequest {
                image: "linux".into(),
                direct: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let port = space.direct_port as u16;
    // A new daemon: the old server (and its forwards) gone.
    let Fixture { server, spaces, .. } = f;
    drop(server);
    let mut gone = false;
    for _ in 0..50 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_err()
        {
            gone = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(gone, "the old daemon's forward closed");
    let server = HostSpacesServer::new(spaces);
    server.restore_direct_forwards().await;
    cua_spacesd_client::SpacesdClient::connect(
        cua_spacesd_client::ConnectOptions::parse(&format!("http://127.0.0.1:{port}"))
            .unwrap()
            .token(space.direct_token.clone()),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn the_host_turns_a_provided_space_off_and_on_and_it_rejoins_the_relay() {
    let f = fixture(HostProfile::Spare).await;
    let attach = f.register("ada-token", "space-ada00011").await;
    let space = f.create(&ada(), "linux", attach.clone()).await.unwrap();
    let name = space.local_space.trim_start_matches("local:").to_string();

    let e = f
        .server
        .set_power(&bob(), &space.relay_machine, false)
        .await
        .unwrap_err();
    assert_eq!(e.tag(), "permission_denied", "{e}");
    assert_eq!(f.rt.running.lock().unwrap().get(&name), Some(&true));

    let off = f
        .server
        .set_power(&ada(), &space.relay_machine, false)
        .await
        .unwrap();
    assert_eq!(
        (off.state.as_str(), off.power.as_str()),
        ("stopped", "stop")
    );
    assert_eq!(
        off.message,
        format!(
            "Stopped relay:space-ada00011 (its disk is kept; its memory is free) ({} on Mac mini (spare))",
            space.local_space
        )
    );
    assert_eq!(f.rt.running.lock().unwrap().get(&name), Some(&false));
    assert!(
        f.rt.paused.lock().unwrap().is_empty(),
        "stopped, not paused"
    );
    assert_eq!(
        f.spaces.power_of(&space.local_space),
        ("suspend".to_string(), "stopped".to_string())
    );
    // The topology hint, exits, host ports and the tree hub all ask this: it
    // is the state ("running"), not the power control ("suspend").
    assert!(!f.spaces.is_running(&space.local_space));

    // Its driver forgot the relay when it stopped.
    *f.env.state.relay_attached.lock().unwrap() = None;
    let on = f
        .server
        .set_power(&ada(), &format!("relay:{}", space.relay_machine), true)
        .await
        .unwrap();
    assert_eq!(on.state, "running");
    assert!(
        on.message.starts_with("Started relay:space-ada00011 ("),
        "{}",
        on.message
    );
    assert_eq!(f.rt.running.lock().unwrap().get(&name), Some(&true));
    assert!(f.spaces.is_running(&space.local_space));
    let attached = f.env.state.relay_attached.lock().unwrap().clone().unwrap();
    assert_eq!(attached.machine_id, "space-ada00011");
    assert_eq!(attached.machine_token, attach.machine_token);
    assert_eq!(attached.owner, "ada");
    assert_eq!(attached.owner_email, "ada@example.com");
    assert!(
        attached.relay_jwks_json.contains("\"kid\":\"fake\""),
        "{}",
        attached.relay_jwks_json
    );
    assert!(
        attached.relay_url.contains("host.docker.internal"),
        "{}",
        attached.relay_url
    );

    let actions: Vec<String> = f
        .audit()
        .into_iter()
        .map(|(a, _, s)| format!("{a} {s}"))
        .collect();
    assert_eq!(
        actions[actions.len() - 3..],
        [
            "refused space-ada00011",
            "stop space-ada00011",
            "start space-ada00011"
        ]
    );
}

/// On the host itself a local Space suspends and resumes the way its
/// runtime can, `list` says how it was left, and a Space that cannot be
/// turned off says why.
#[tokio::test]
async fn a_local_space_suspends_and_resumes_and_others_refuse() {
    let f = fixture(HostProfile::Spare).await;
    let space = f
        .create(
            &ada(),
            "linux",
            f.register("ada-token", "space-ada00012").await,
        )
        .await
        .unwrap();
    let id = space.local_space.clone();
    let name = id.trim_start_matches("local:").to_string();
    let listed = |spaces: &Spaces| {
        let i = spaces
            .list()
            .unwrap()
            .into_iter()
            .find(|i| i.id == id)
            .unwrap();
        (i.power, i.power_state)
    };
    assert_eq!(
        listed(&f.spaces),
        ("suspend".to_string(), "running".to_string())
    );

    let off = f.spaces.stop(&id).await.unwrap();
    assert_eq!(
        (off.space.as_str(), off.state.as_str(), off.power.as_str()),
        (id.as_str(), "suspended", "suspend")
    );
    assert_eq!(
        off.message,
        format!("Suspended {id} (its memory is kept, and still in use).")
    );
    assert!(f.rt.paused.lock().unwrap().contains(&name));
    assert_eq!(
        listed(&f.spaces),
        ("suspend".to_string(), "suspended".to_string())
    );

    let on = f.spaces.start(&id).await.unwrap();
    assert_eq!(on.state, "running");
    assert_eq!(on.message, format!("Resumed {id}."));
    assert!(f.rt.paused.lock().unwrap().is_empty());
    assert_eq!(
        listed(&f.spaces),
        ("suspend".to_string(), "running".to_string())
    );

    // A Space added by address is someone's machine: never.
    f.spaces
        .registry()
        .upsert(
            cua_proto::daemon::v1::Space {
                id: "direct:10.0.0.5:3211".into(),
                name: "studio".into(),
                ..Default::default()
            },
            Default::default(),
        )
        .unwrap();
    let e = f.spaces.stop("direct:10.0.0.5:3211").await.unwrap_err();
    assert_eq!(e.tag(), "wrong_provider", "{e}");
    assert_eq!(
        e.to_string(),
        "Turning off is not supported for direct (only a Space one of your direct hosts created) Spaces"
    );
    assert_eq!(
        f.spaces.power_of("direct:10.0.0.5:3211"),
        (String::new(), String::new())
    );

    // Suspending on purpose keeps the memory, the same way.
    let off = f.spaces.suspend(&id).await.unwrap();
    assert_eq!(
        (off.state.as_str(), off.power.as_str()),
        ("suspended", "suspend")
    );
    assert!(f.rt.paused.lock().unwrap().contains(&name));
    f.spaces.start(&id).await.unwrap();
    // Only a Space on this computer suspends or resizes.
    let e = f.spaces.suspend("direct:10.0.0.5:3211").await.unwrap_err();
    assert_eq!(e.tag(), "wrong_provider", "{e}");
    let e = f
        .spaces
        .resize("direct:10.0.0.5:3211", None, Some(4096), None)
        .await
        .unwrap_err();
    assert_eq!(e.tag(), "wrong_provider", "{e}");
    // A resize says what to change.
    let e = f.spaces.resize(&id, None, None, None).await.unwrap_err();
    assert!(e.to_string().contains("cpus, memory_mb or disk_gb"), "{e}");
}

/// Your other Mac must not vanish from "Run on" while its service is down
/// (a failed setup, a restart): a machine of yours set up to provide
/// Spaces is listed offline, by name; one set up only to share its desktop
/// is not.
#[tokio::test]
async fn an_offline_machine_set_up_for_spaces_is_listed_by_name() {
    let relay = FakeRelay::start().await;
    relay.add_account("ada-token", "ada", Some("ada@example.com"));
    let dir = tempfile::tempdir().unwrap();
    for (name, profile) in [
        ("Studio", HostProfile::Spare),
        ("Laptop", HostProfile::Desktop),
    ] {
        let home = dir.path().join(name);
        let driver = dir.path().join(format!("{name}-cua-spacesd"));
        std::fs::write(&driver, b"#!/bin/sh\n").unwrap();
        let mut opts = SetupOptions::relay(&relay.url).profile(profile);
        if profile == HostProfile::Desktop {
            // Its desktop only (`--no-provide-spaces`).
            opts.provide_spaces = Some(false);
        }
        opts.name = Some(name.into());
        opts.driver_bin = Some(driver);
        Host::new(&home)
            .with_service_manager(Arc::new(FakeServiceManager::default()))
            .setup(opts, &StaticToken("ada-token".into()))
            .await
            .unwrap();
    }
    let other = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder()
        .home(other.path())
        .relay(cua_spaces::RelayAccount::new(
            &relay.url,
            Arc::new(StaticToken("ada-token".into())),
        ))
        .build();
    let hosts = spaces.hosts().await.unwrap();
    let names: Vec<(&str, bool)> = hosts.iter().map(|h| (h.name.as_str(), h.online)).collect();
    assert_eq!(names, [("Studio", false)]);
}

/// The host fixture's `HostSpacesServer` as the host's daemon serves it
/// (every call as ada, the owner: the fake relay does not assert callers).
/// The host's `HostSpacesService`; `old`: as a host that predates
/// `GetHostSpacesResponse.creating` and `CreateHostSpaceRequest.network`
/// answers (it never lists creates, and never reads the network asked for,
/// so it never says which it applied). The third field: a host whose cua
/// predates egress policies (it ignores `CreateHostSpaceRequest.egress` and
/// has no `SetHostSpaceEgress`).
struct HostSvc(
    Arc<HostSpacesServer>,
    bool,
    bool,
    Option<tonic::Status>,
    Arc<FakeRuntime>,
);

#[tonic::async_trait]
impl pb::host_spaces_service_server::HostSpacesService for HostSvc {
    async fn get_host_spaces(
        &self,
        req: tonic::Request<pb::GetHostSpacesRequest>,
    ) -> Result<tonic::Response<pb::GetHostSpacesResponse>, tonic::Status> {
        let mut r = self.0.get(&ada()).await;
        if self.1
            && let Ok(r) = &mut r
        {
            r.creating.clear();
        }
        // As the daemon answers (an old host does not know the field).
        if req.get_ref().disk
            && !self.1
            && let Ok(r) = &mut r
        {
            self.0.with_disks(&mut r.spaces).await;
        }
        r.map(tonic::Response::new).map_err(|e| to_status(&e))
    }
    async fn create_host_space(
        &self,
        req: tonic::Request<pb::CreateHostSpaceRequest>,
    ) -> Result<tonic::Response<pb::CreateHostSpaceResponse>, tonic::Status> {
        let mut req = req.into_inner();
        if self.1 {
            // An unknown field: the old host's decoder drops it.
            req.network.clear();
        }
        if self.2 {
            // An older host does not know the field.
            req.egress = None;
        }
        let r = self.0.create(&ada(), req).await;
        if self
            .4
            .lose_answers
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(tonic::Status::unavailable("connection reset by peer"));
        }
        r.map(|s| tonic::Response::new(pb::CreateHostSpaceResponse { space: Some(s) }))
            .map_err(|e| to_status(&e))
    }
    async fn set_host_space_egress(
        &self,
        req: tonic::Request<pb::SetHostSpaceEgressRequest>,
    ) -> Result<tonic::Response<pb::SetHostSpaceEgressResponse>, tonic::Status> {
        if self.2 {
            return Err(tonic::Status::unimplemented("SetHostSpaceEgress"));
        }
        let r = req.into_inner();
        let r = self.0.set_egress(&ada(), &r.space, r.egress).await;
        r.map(tonic::Response::new).map_err(|e| to_status(&e))
    }
    async fn delete_host_space(
        &self,
        req: tonic::Request<pb::DeleteHostSpaceRequest>,
    ) -> Result<tonic::Response<pb::DeleteHostSpaceResponse>, tonic::Status> {
        let r = self.0.delete(&ada(), &req.into_inner().space).await;
        r.map(|message| tonic::Response::new(pb::DeleteHostSpaceResponse { message }))
            .map_err(|e| to_status(&e))
    }
    async fn cancel_host_space(
        &self,
        req: tonic::Request<pb::CancelHostSpaceRequest>,
    ) -> Result<tonic::Response<pb::CancelHostSpaceResponse>, tonic::Status> {
        let r = self.0.cancel(&ada(), &req.into_inner().space).await;
        r.map(|message| tonic::Response::new(pb::CancelHostSpaceResponse { message }))
            .map_err(|e| to_status(&e))
    }
    async fn set_host_warm(
        &self,
        _: tonic::Request<pb::SetHostWarmRequest>,
    ) -> Result<tonic::Response<pb::SetHostWarmResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("warm pools"))
    }

    async fn set_host_space_power(
        &self,
        req: tonic::Request<pb::SetHostSpacePowerRequest>,
    ) -> Result<tonic::Response<pb::SetHostSpacePowerResponse>, tonic::Status> {
        let r = req.into_inner();
        let r = self.0.set_power(&ada(), &r.space, r.on).await;
        r.map(tonic::Response::new).map_err(|e| to_status(&e))
    }
    async fn delete_cloud_space(
        &self,
        req: tonic::Request<pb::DeleteCloudSpaceRequest>,
    ) -> Result<tonic::Response<pb::DeleteCloudSpaceResponse>, tonic::Status> {
        let r = self.0.delete_cloud(&ada(), &req.into_inner().space).await;
        r.map(|message| tonic::Response::new(pb::DeleteCloudSpaceResponse { message }))
            .map_err(|e| to_status(&e))
    }

    async fn diagnose_host(
        &self,
        _req: tonic::Request<pb::DiagnoseHostRequest>,
    ) -> Result<tonic::Response<pb::DiagnoseHostResponse>, tonic::Status> {
        if let Some(status) = &self.3 {
            return Err(status.clone());
        }
        Ok(tonic::Response::new(pb::DiagnoseHostResponse {
            report: None,
            cua_version: "0.0.0-test".into(),
            os: "macos".into(),
        }))
    }
}

/// The client half: the spare host is online on the fake relay (its driver
/// the mock spacesd, advertising host_spaces; its HostSpacesService the
/// fixture's server, over gRPC-Web), and `spaces` is another of ada's
/// devices, signed in to the relay. Returns the host's machine id.
async fn client_fixture(f: &Fixture) -> (String, Spaces, tempfile::TempDir) {
    client_fixture_of(f, false).await
}

/// [`client_fixture`] with a host that predates listing its creates.
async fn client_fixture_of(f: &Fixture, old_host: bool) -> (String, Spaces, tempfile::TempDir) {
    client_fixture_full(f, old_host, false, None).await
}

/// [`client_fixture_of`], with a host whose cua predates egress policies
/// (`no_egress`).
async fn client_fixture_with(
    f: &Fixture,
    old_host: bool,
    no_egress: bool,
) -> (String, Spaces, tempfile::TempDir) {
    client_fixture_full(f, old_host, no_egress, None).await
}

/// [`client_fixture_of`] with an extension registered on the client.
async fn client_fixture_ext(
    f: &Fixture,
    old_host: bool,
    ext: Option<Arc<dyn cua_spaces::extension::SpacesExtension>>,
) -> (String, Spaces, tempfile::TempDir) {
    client_fixture_full(f, old_host, false, ext).await
}

/// The client side of a host fixture: `old_host` predates listing its
/// creates, `no_egress` predates egress policies, `ext` is registered on
/// the client.
async fn client_fixture_full(
    f: &Fixture,
    old_host: bool,
    no_egress: bool,
    ext: Option<Arc<dyn cua_spaces::extension::SpacesExtension>>,
) -> (String, Spaces, tempfile::TempDir) {
    client_fixture_with_health_error(f, old_host, no_egress, ext, None).await
}

async fn client_fixture_with_health_error(
    f: &Fixture,
    old_host: bool,
    no_egress: bool,
    ext: Option<Arc<dyn cua_spaces::extension::SpacesExtension>>,
    health_error: Option<tonic::Status>,
) -> (String, Spaces, tempfile::TempDir) {
    let relay = cua_host::RelayClient::new(&f.relay.url).unwrap();
    let host = relay
        .machines("ada-token")
        .await
        .unwrap()
        .into_iter()
        .find(|m| m.name == "Mac mini (spare)")
        .expect("the host is on the relay")
        .id;
    f.relay.set_online(&host, true, "1.0.0");
    f.env.state.advertise(&["host_spaces"]);
    f.relay.tunnel(&host, &f.env.url());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let svc = pb::host_spaces_service_server::HostSpacesServiceServer::new(HostSvc(
        f.server.clone(),
        old_host,
        no_egress,
        health_error,
        f.rt.clone(),
    ));
    let snaps = pb::host_snapshots_service_server::HostSnapshotsServiceServer::new(SnapSvc(
        f.server.clone(),
    ));
    tokio::spawn(
        tonic::transport::Server::builder()
            .accept_http1(true)
            .layer(tonic_web::GrpcWebLayer::new())
            .add_service(svc)
            .add_service(snaps)
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );
    f.relay.tunnel_service(
        &host,
        "/cua.env.v1.HostSpacesService/",
        &format!("http://{addr}"),
    );
    f.relay.tunnel_service(
        &host,
        "/cua.env.v1.HostSnapshotsService/",
        &format!("http://{addr}"),
    );
    let other = tempfile::tempdir().unwrap();
    let mut builder = Spaces::builder()
        .home(other.path())
        .relay(cua_spaces::RelayAccount::new(
            &f.relay.url,
            Arc::new(StaticToken("ada-token".into())),
        ));
    if let Some(ext) = ext {
        builder = builder.extension(ext);
    }
    let spaces = builder.build();
    (host, spaces, other)
}

#[tokio::test]
async fn machine_health_returns_the_hosts_response() {
    let f = fixture(HostProfile::Spare).await;
    let (host, spaces, _other) = client_fixture(&f).await;
    let health = spaces.machine_health(&host).await.unwrap();
    assert_eq!(health.cua_version, "0.0.0-test");
    assert_eq!(health.os, "macos");
    assert!(health.report.is_none());
}

#[tokio::test]
async fn machine_health_unimplemented_does_not_assume_an_old_host() {
    for reason in [
        "providing Spaces from a Windows host is not supported yet",
        "unknown method DiagnoseHost",
    ] {
        let f = fixture(HostProfile::Spare).await;
        let (host, spaces, _other) = client_fixture_with_health_error(
            &f,
            false,
            false,
            None,
            Some(tonic::Status::unimplemented(reason)),
        )
        .await;
        let error = spaces.machine_health(&host).await.unwrap_err();
        assert_eq!(error.tag(), "host_capability_missing");
        assert_eq!(
            error.to_string(),
            "machine health is not available on this host: Mac mini (spare) does not support remote health checks; run `cua doctor --machine this` on that computer"
        );
    }
}

#[tokio::test]
async fn machine_health_preserves_other_rpc_errors() {
    for status in [
        tonic::Status::permission_denied("health check denied"),
        tonic::Status::unavailable("host disconnected"),
    ] {
        let expected = if status.code() == tonic::Code::PermissionDenied {
            cua_spaces::Error::Relay(cua_host::Error::PermissionDenied(status.message().into()))
        } else {
            cua_spaces::Error::Env(cua_spacesd_client::Error::from(status.clone()))
        };
        let f = fixture(HostProfile::Spare).await;
        let (host, spaces, _other) =
            client_fixture_with_health_error(&f, false, false, None, Some(status)).await;
        let error = spaces.machine_health(&host).await.unwrap_err();
        assert_eq!(error.tag(), expected.tag());
        assert_eq!(error.to_string(), expected.to_string());
    }
}

/// The relay machines of ada's account a host provides (its Spaces).
async fn provided_machines(f: &Fixture) -> Vec<String> {
    cua_host::RelayClient::new(&f.relay.url)
        .unwrap()
        .machines("ada-token")
        .await
        .unwrap()
        .into_iter()
        .filter(|m| m.host.is_some())
        .map(|m| m.id)
        .collect()
}

fn on_host(name: &str) -> cua_spaces::SpaceCreate {
    cua_spaces::SpaceCreate {
        image: Some("linux".into()),
        on: Some(cua_sandbox_core::placement::On::Host(name.into())),
        ..Default::default()
    }
}

/// A create the host fails before the Space exists (its container engine
/// does not answer) leaves no relay machine behind: the client removes the
/// one it registered, so no ghost Space lists forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_create_the_host_fails_leaves_no_relay_space_behind() {
    let f = fixture(HostProfile::Spare).await;
    let (_host, spaces, _other) = client_fixture(&f).await;
    *f.rt.fail.lock().unwrap() = Some("the Docker engine did not answer ping".into());
    let e = spaces
        .create(on_host("Mac mini (spare)"))
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("did not answer ping"), "{e}");
    assert!(provided_machines(&f).await.is_empty(), "no ghost Space");
    assert!(
        !spaces
            .list()
            .unwrap()
            .iter()
            .any(|s| s.id.starts_with("relay:space-")),
        "nothing lists"
    );
}

/// A Space's relay entry whose Space the host does not have (left by an
/// older client, or the host was set up again) deletes as a stale entry;
/// one this device still lists after its host left the relay too.
/// `relay-unregister` takes one off the relay instead of calling it a host.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_relay_space_is_removed_by_delete_or_relay_unregister() {
    let f = fixture(HostProfile::Spare).await;
    let (host, spaces, _other) = client_fixture(&f).await;
    let relay = cua_host::RelayClient::new(&f.relay.url).unwrap();
    let register = |id: &'static str, host: String| {
        let relay = relay.clone();
        async move {
            relay
                .register(
                    "ada-token",
                    &cua_host::relay::RegisterRequest {
                        id: id.into(),
                        name: "dogfood-linux".into(),
                        allow: vec![],
                        host: Some(host),
                        meta: Default::default(),
                    },
                )
                .await
                .unwrap();
        }
    };

    // The host answers "not a Space this host provides".
    register("space-d8e2e32864eda9c7", host.clone()).await;
    let msg = spaces.delete("relay:space-d8e2e32864eda9c7").await.unwrap();
    assert!(msg.contains("stale entry"), "{msg}");
    assert!(msg.contains("Mac mini (spare)"), "names the host: {msg}");
    assert!(provided_machines(&f).await.is_empty());

    // By the bare machine id, `relay-unregister` removes it (not "a host").
    register("space-00000000000000a1", host.clone()).await;
    assert!(
        spaces
            .relay_unregister("space-00000000000000a1")
            .await
            .unwrap()
    );
    assert!(provided_machines(&f).await.is_empty());
    // A host itself is still refused, and says how.
    let e = spaces
        .relay_unregister(&format!("relay:{host}"))
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("cua host remove"), "{e}");

    // Its host left the relay (removed, set up again as a new machine)
    // after this device listed the Space. The relay detaches a removed
    // computer's Spaces and stops listing them, so only a recent listing
    // still names the Space; its entry goes for good, not just detached.
    register("space-00000000000000a2", host.clone()).await;
    assert!(
        spaces
            .relay_machines()
            .await
            .unwrap()
            .iter()
            .any(|m| m.id == "space-00000000000000a2"),
        "listed before its host leaves"
    );
    relay.delete("ada-token", &host).await.unwrap();
    let msg = spaces.delete("relay:space-00000000000000a2").await.unwrap();
    assert!(msg.contains("stale entry"), "{msg}");
    assert!(msg.contains("no longer on the relay"), "{msg}");
    assert!(
        f.relay.machine("space-00000000000000a2").is_none(),
        "the relay forgets it"
    );
}

/// A host that stopped sharing says so (and how to resume) instead of
/// "has no cua-spacesd", for a create on it and for any call to it; the
/// list marks it, and an offline machine, in text and JSON.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_that_stopped_sharing_says_so_and_lists_its_state() {
    let f = fixture(HostProfile::Spare).await;
    let (host, spaces, _other) = client_fixture(&f).await;
    let relay = cua_host::RelayClient::new(&f.relay.url).unwrap();
    relay.stop_sharing("ada-token", &host).await.unwrap();

    // "Run on" lists it as the Machines page does (connected) and says it
    // is not sharing, instead of calling it offline.
    let hosts = spaces.hosts().await.unwrap();
    let listed = hosts
        .iter()
        .find(|h| h.name == "Mac mini (spare)")
        .expect("still listed");
    assert!(listed.online, "the relay sees it connected: {listed:?}");
    assert!(
        listed
            .limits
            .iter()
            .any(|l| l.resource == cua_spaces::host_spaces::STOPPED_SHARING
                && l.reason.contains("stopped sharing: ask its owner")),
        "{listed:?}"
    );

    let e = spaces
        .create(on_host("Mac mini (spare)"))
        .await
        .unwrap_err();
    let text = e.to_string();
    assert!(
        text.contains(
            "Mac mini (spare) stopped sharing: ask its owner to Resume sharing (or run `cua host start` there)"
        ),
        "{text}"
    );
    assert!(!text.contains("has no cua-spacesd"), "{text}");
    assert_eq!(e.tag(), "permission_denied");
    assert!(provided_machines(&f).await.is_empty(), "nothing registered");

    // Any other call to it, through the relay's refusal.
    let e = spaces
        .space(&format!("relay:{host}"))
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("stopped sharing: ask its owner"), "{e}");
    assert!(!e.contains("has no cua-spacesd"), "{e}");

    let _ = spaces.relay_machines().await.unwrap();
    let row = spaces
        .list()
        .unwrap()
        .into_iter()
        .find(|s| s.id == format!("relay:{host}"))
        .unwrap();
    assert_eq!(row.status, "not sharing");
    assert_eq!(serde_json::to_value(&row).unwrap()["status"], "not sharing");
    f.relay.set_online(&host, false, "1.0.0");
    let _ = spaces.relay_machines().await.unwrap();
    let row = spaces
        .list()
        .unwrap()
        .into_iter()
        .find(|s| s.id == format!("relay:{host}"))
        .unwrap();
    assert_eq!(row.status, "offline");
    relay.start_sharing("ada-token", &host).await.unwrap();
    f.relay.set_online(&host, true, "1.0.0");
    let _ = spaces.relay_machines().await.unwrap();
    let row = spaces
        .list()
        .unwrap()
        .into_iter()
        .find(|s| s.id == format!("relay:{host}"))
        .unwrap();
    assert_eq!(row.status, "");
    assert!(serde_json::to_value(&row).unwrap().get("status").is_none());
}

/// A create on another machine reports what that machine does while it
/// runs: the image download with its bytes, then the disk and the boot,
/// in order, before the Space is ready. (Before, the call to the host was
/// one silent wait, so the row sat at "Starting… 1%" for the whole
/// download.)
/// Creates a Space on the fixture's host (whose runtime downloads
/// `TOTAL` bytes first) and returns every progress report the client saw.
async fn create_on_host_seeing(f: &Fixture, spaces: &Spaces) -> Vec<cua_spaces::CreateProgress> {
    *f.rt.pull_bytes.lock().unwrap() = Some(TOTAL);
    let seen = Arc::new(Mutex::new(Vec::<cua_spaces::CreateProgress>::new()));
    let s = seen.clone();
    let mut create = on_host("Mac mini (spare)");
    create.progress = Some(cua_spaces::ProgressSink::new(move |p| {
        s.lock().unwrap().push(p.clone())
    }));
    // The new Space's driver comes online on the relay once it is up.
    let relay = f.relay.clone();
    let online = tokio::spawn(async move {
        let client = cua_host::RelayClient::new(&relay.url).unwrap();
        loop {
            for m in client.machines("ada-token").await.unwrap_or_default() {
                if m.host.is_some() && !m.online {
                    relay.set_online(&m.id, true, "1.0.0");
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    });
    spaces.create(create).await.unwrap();
    online.abort();
    seen.lock().unwrap().clone()
}

const TOTAL: u64 = 30 << 30;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_create_on_a_host_reports_the_hosts_progress() {
    let f = fixture(HostProfile::Spare).await;
    let (_host, spaces, _other) = client_fixture(&f).await;
    let seen = create_on_host_seeing(&f, &spaces).await;
    let pulls: Vec<_> = seen
        .iter()
        .filter(|p| p.phase == cua_spaces::CreatePhase::Pulling)
        .collect();
    assert!(
        pulls.len() >= 2,
        "the download is reported while it runs: {seen:#?}"
    );
    let bytes = pulls.iter().filter_map(|p| p.bytes).collect::<Vec<_>>();
    assert!(
        bytes.iter().all(|b| b.total == TOTAL),
        "bytes of the host's download: {bytes:?}"
    );
    assert!(
        bytes.windows(2).all(|w| w[0].done <= w[1].done),
        "bytes only go up: {bytes:?}"
    );
    assert!(
        bytes.iter().any(|b| b.per_second.is_some()),
        "with a rate, for the time left"
    );
    assert_eq!(pulls[0].detail, "ghcr.io/trycua/macos:26");
    let ranks: Vec<u8> = seen.iter().map(|p| p.phase.rank()).collect();
    assert!(
        ranks.windows(2).all(|w| w[0] <= w[1]),
        "phases in order: {seen:#?}"
    );
    for phase in [
        cua_spaces::CreatePhase::Booting,
        cua_spaces::CreatePhase::Connecting,
        cua_spaces::CreatePhase::Ready,
    ] {
        assert!(
            seen.iter().any(|p| p.phase == phase),
            "{phase:?} reported: {seen:#?}"
        );
    }
}

/// A host whose image download stops partway fails the caller's create
/// right then, with the host's reason, after showing the download; the
/// host stops listing the create and no Space is left on the relay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_download_that_stops_on_the_host_fails_the_create_with_its_reason() {
    let f = fixture(HostProfile::Spare).await;
    let (_host, spaces, _other) = client_fixture(&f).await;
    *f.rt.pull_bytes.lock().unwrap() = Some(TOTAL);
    let why = "The image download stopped before it finished (Lume stopped running). Try \
               again; it picks up where it stopped.";
    *f.rt.pull_stops.lock().unwrap() = Some((10, why.into()));
    // The host's download stops once the client has shown it (state, not a
    // race between the download's speed and the client's polling).
    let (shown, shown_rx) = tokio::sync::watch::channel(false);
    *f.rt.pull_stop_when.lock().unwrap() = Some(shown_rx);
    let shown_at = Arc::new(Mutex::new(None::<std::time::Instant>));
    let seen = Arc::new(Mutex::new(Vec::<cua_spaces::CreateProgress>::new()));
    let (s, at) = (seen.clone(), shown_at.clone());
    let mut create = on_host("Mac mini (spare)");
    create.progress = Some(cua_spaces::ProgressSink::new(move |p| {
        if p.phase == cua_spaces::CreatePhase::Pulling {
            at.lock()
                .unwrap()
                .get_or_insert_with(std::time::Instant::now);
            shown.send_replace(true);
        }
        s.lock().unwrap().push(p.clone())
    }));
    let e = spaces.create(create).await.unwrap_err().to_string();
    // Failed right after the stop, not after a create timeout.
    let since = shown_at
        .lock()
        .unwrap()
        .expect("the download showed")
        .elapsed();
    assert!(
        since < std::time::Duration::from_secs(10),
        "failed {since:?} after the download showed"
    );
    assert!(e.contains(why), "the host's reason: {e}");
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .any(|p| p.phase == cua_spaces::CreatePhase::Pulling),
        "the download showed before it stopped"
    );
    assert!(provided_machines(&f).await.is_empty(), "no ghost Space");
    let creating = f.server.get(&ada()).await.unwrap().creating;
    assert!(creating.is_empty(), "{creating:?}");
}

/// A host that predates listing its creates still creates the Space; the
/// client reports what it does itself (as before: no download to show).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_create_on_an_older_host_still_works_without_its_progress() {
    let f = fixture(HostProfile::Spare).await;
    let (_host, spaces, _other) = client_fixture_of(&f, true).await;
    let seen = create_on_host_seeing(&f, &spaces).await;
    let phases: Vec<_> = seen.iter().map(|p| p.phase).collect();
    assert_eq!(
        phases,
        [
            cua_spaces::CreatePhase::Preparing,
            cua_spaces::CreatePhase::Connecting,
            cua_spaces::CreatePhase::Ready,
        ]
    );
}

/// While a create runs, the host lists it with what it is doing, to the
/// caller who started it and to the owner only, and stops listing it once
/// it ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_host_lists_a_running_create_to_its_caller_and_owner_only() {
    let f = fixture(HostProfile::Spare).await;
    let attach = f.register("bob-token", "space-b0b00001").await;
    *f.rt.pull_bytes.lock().unwrap() = Some(TOTAL);
    let server = f.server.clone();
    let create = tokio::spawn(async move {
        server
            .create(
                &bob(),
                pb::CreateHostSpaceRequest {
                    image: "linux".into(),
                    attach: Some(attach),
                    ..Default::default()
                },
            )
            .await
    });
    let carol =
        HostCaller::from_metadata(Some(r#"{"account":"carol","role":"shared","via":"relay"}"#))
            .unwrap();
    let mut listed = None;
    for _ in 0..50 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let own = f.server.get(&bob()).await.unwrap().creating;
        if let Some(c) = own
            .into_iter()
            .find(|c| c.phase == "pulling" && c.bytes_done > Some(0))
        {
            listed = Some(c);
            break;
        }
    }
    let c = listed.expect("the caller sees its create downloading");
    assert_eq!(c.key, "space-b0b00001", "keyed by the relay machine");
    assert_eq!(c.bytes_total, Some(TOTAL));
    assert!(c.bytes_per_second.is_some());
    assert_eq!(c.detail, "ghcr.io/trycua/macos:26");
    assert_eq!(
        f.server.get(&ada()).await.unwrap().creating.len(),
        1,
        "the owner sees it"
    );
    assert!(
        f.server.get(&carol).await.unwrap().creating.is_empty(),
        "nobody else does"
    );
    create.await.unwrap().unwrap();
    assert!(
        f.server.get(&ada()).await.unwrap().creating.is_empty(),
        "gone once it ended"
    );
}

/// A provided Space whose sandbox is gone (deleted behind the host's back, or
/// lost when the machine went down) stops reserving capacity: the host
/// forgets its record when it reports its status.
#[tokio::test]
async fn a_provided_space_whose_sandbox_is_gone_is_forgotten() {
    let f = fixture(HostProfile::Spare).await;
    let lost = |n: u32| ProvidedSpace {
        local_space: format!("local:lost-{n}"),
        name: format!("lost-{n}"),
        kind: "vm".into(),
        cpus: 1,
        memory_mb: 1024,
        created_by_account: "ada".into(),
        ..Default::default()
    };
    provided::save_provided(&f.host_dir(), &[lost(1), lost(2)]).unwrap();
    assert_eq!(provided::load_provided(&f.host_dir()).unwrap().len(), 2);
    let node = f.server.node_status().await.expect("status");
    assert!(provided::load_provided(&f.host_dir()).unwrap().is_empty());
    assert_eq!(
        node.memory_free_mb,
        node.memory_total_mb.min(node.memory_free_mb)
    );
}

/// Brings every new Space's relay machine online, as its driver would
/// once it is up (until aborted).
fn bring_online(f: &Fixture) -> tokio::task::JoinHandle<()> {
    let relay = f.relay.clone();
    tokio::spawn(async move {
        let client = cua_host::RelayClient::new(&relay.url).unwrap();
        loop {
            for m in client.machines("ada-token").await.unwrap_or_default() {
                if m.host.is_some() && !m.online {
                    relay.set_online(&m.id, true, "1.0.0");
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
}

fn deny_all_but(allow: &[&str]) -> cua_vmm::egress::EgressPolicy {
    cua_vmm::egress::EgressPolicy {
        allow: allow.iter().map(|s| s.to_string()).collect(),
        deny: vec!["all".into()],
    }
}

/// The host side: a create with an egress policy starts the Space with it
/// (the runtime enforces it from the first instruction) and answers where
/// it is enforced; `SetHostSpaceEgress` replaces it, for the owner and the
/// creator only, and both are in the audit.
#[tokio::test]
async fn a_host_starts_a_space_with_its_egress_policy_and_replaces_it() {
    let f = fixture(HostProfile::Spare).await;
    let attach = f.register("ada-token", "space-egress01").await;
    let policy = deny_all_but(&["1.1.1.1"]);
    let space = f
        .server
        .create(
            &ada(),
            pb::CreateHostSpaceRequest {
                image: "linux".into(),
                attach: Some(attach),
                egress: Some(pb::HostEgressPolicy {
                    allow: policy.allow.clone(),
                    deny: policy.deny.clone(),
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(space.egress_enforced, "host");
    let started = f.rt.started.lock().unwrap()[0].clone();
    assert_eq!(
        started.egress, policy,
        "in the start spec: before its first instruction"
    );
    let listed = f.server.get(&ada()).await.unwrap();
    assert_eq!(listed.spaces[0].egress_enforced, "host");
    let local = space.local_space.trim_start_matches("local:").to_string();

    // Someone else's Space: refused, and kept.
    let bob_says = f
        .server
        .set_egress(&bob(), "space-egress01", None)
        .await
        .unwrap_err();
    assert_eq!(bob_says.tag(), "permission_denied", "{bob_says}");
    assert_eq!(f.rt.egress.lock().unwrap()[&local], policy);

    let wider = deny_all_but(&["1.1.1.1", "8.8.8.8"]);
    let r = f
        .server
        .set_egress(
            &ada(),
            "relay:space-egress01",
            Some(pb::HostEgressPolicy {
                allow: wider.allow.clone(),
                deny: wider.deny.clone(),
            }),
        )
        .await
        .unwrap();
    assert_eq!(r.enforced, "host");
    assert_eq!(f.rt.egress.lock().unwrap()[&local], wider);
    // Removed: nothing enforced, the runtime has an empty policy.
    let r = f
        .server
        .set_egress(&ada(), "space-egress01", None)
        .await
        .unwrap();
    assert_eq!(r.enforced, "");
    assert!(f.rt.egress.lock().unwrap()[&local].is_empty());
    let audit = f.audit();
    assert!(
        audit
            .iter()
            .filter(|(a, _, s)| a == "egress" && s == "space-egress01")
            .count()
            == 2,
        "{audit:?}"
    );
}

/// Another account gets the internet at most here: this computer, its local
/// network and its ways out are the owner's to give, at a create and later.
#[tokio::test]
async fn an_editor_never_opens_the_owners_network() {
    let f = fixture(HostProfile::Spare).await;
    let settings = |preset: &str| pb::HostNetworkSettings {
        preset: preset.into(),
        ..Default::default()
    };
    let with = |s: pb::HostNetworkSettings| pb::CreateHostSpaceRequest {
        network_settings: Some(s),
        ..routed("asked")
    };
    let lists = |allow: &[&str]| pb::HostEgressPolicy {
        allow: allow.iter().map(|s| s.to_string()).collect(),
        deny: vec!["all".into()],
    };
    let lan = ["192.168.1.0/24"];
    let refused = [
        with(settings("lan")),
        with(settings("unprotected")),
        with(pb::HostNetworkSettings {
            all_localhost_ports: true,
            ..settings("localhost")
        }),
        with(pb::HostNetworkSettings {
            allow: lan.map(String::from).to_vec(),
            ..settings("custom")
        }),
        with(pb::HostNetworkSettings {
            via: "this-computer".into(),
            ..settings("internet")
        }),
        with(pb::HostNetworkSettings {
            via: "socks5://127.0.0.1:1080".into(),
            ..settings("internet")
        }),
        pb::CreateHostSpaceRequest {
            egress: Some(lists(&lan)),
            ..routed("asked")
        },
    ];
    for ask in refused {
        let e = f.server.create(&bob(), ask.clone()).await.unwrap_err();
        assert_eq!(e.tag(), "permission_denied", "{ask:?}: {e}");
    }
    assert!(f.rt.started.lock().unwrap().is_empty(), "nothing was made");

    // What stays on the internet is the editor's to say.
    let ask = pb::CreateHostSpaceRequest {
        egress: Some(lists(&["1.1.1.1"])),
        ..routed("bobs")
    };
    f.server.create(&bob(), ask).await.unwrap();
    let id = "local:bobs";
    let before = f.rt.egress.lock().unwrap()["bobs"].clone();
    assert_denied(
        &f.server
            .set_egress(&bob(), id, Some(lists(&lan)))
            .await
            .unwrap_err(),
    );
    assert_eq!(f.rt.egress.lock().unwrap()["bobs"], before);
    f.server
        .set_egress(&bob(), id, Some(lists(&["8.8.8.8"])))
        .await
        .unwrap();

    // The owner opens their own network to anyone's Space here.
    f.server
        .set_egress(&ada(), id, Some(lists(&lan)))
        .await
        .unwrap();
    f.server
        .create(&ada(), with(settings("lan")))
        .await
        .unwrap();
}

/// A fork starts with its source's network, so one that asks for another is
/// refused, not made more open than asked.
#[tokio::test]
async fn a_fork_on_the_host_that_asks_for_a_network_is_refused() {
    let f = fixture(HostProfile::Spare).await;
    f.server.create(&ada(), routed("source")).await.unwrap();
    let fork = |preset: &str| pb::CreateHostSpaceRequest {
        fork_source: "local:source".into(),
        network_settings: Some(pb::HostNetworkSettings {
            preset: preset.into(),
            ..Default::default()
        }),
        ..routed("copy")
    };
    let e = f.server.create(&ada(), fork("none")).await.unwrap_err();
    assert_eq!(e.tag(), "invalid_argument", "{e}");
    assert!(!f.rt.running.lock().unwrap().contains_key("copy"));
    f.server.create(&ada(), fork("internet")).await.unwrap();
}

/// The client side: `on="host:..."` carries the policy to the host, which
/// enforces it; `set_egress` on the relay Space goes to that host.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_on_a_host_takes_its_policy_there() {
    let f = fixture(HostProfile::Spare).await;
    let (_host, spaces, _other) = client_fixture(&f).await;
    let _online = bring_online(&f);
    let policy = deny_all_but(&["1.1.1.1"]);
    let mut opts = on_host("Mac mini (spare)");
    opts.egress = policy.clone();
    let info = spaces.create(opts).await.unwrap().ready().unwrap();
    assert!(info.id.starts_with("relay:"), "{}", info.id);
    assert_eq!(info.egress, policy);
    assert_eq!(
        info.egress_enforced,
        Some(cua_vmm::egress::Enforcement::Host)
    );
    let started = f.rt.started.lock().unwrap().last().cloned().unwrap();
    assert_eq!(started.egress, policy);
    let local = started.name.clone();

    let deny_one = cua_vmm::egress::EgressPolicy {
        allow: vec![],
        deny: vec!["8.8.8.8".into()],
    };
    spaces.set_egress(&info.id, &deny_one).await.unwrap();
    assert_eq!(f.rt.egress.lock().unwrap()[&local], deny_one);
    assert_eq!(spaces.egress(&info.id), deny_one);
    assert_eq!(
        spaces.egress_enforced(&info.id),
        Some(cua_vmm::egress::Enforcement::Host)
    );
}

/// A host whose cua predates egress policies would create the Space
/// without one: the client deletes it and says so, and a policy set later
/// is refused the same way. Never a Space that only looks enforced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_that_does_not_enforce_egress_gets_no_space_with_a_policy() {
    let f = fixture(HostProfile::Spare).await;
    let (_host, spaces, _other) = client_fixture_with(&f, false, true).await;
    let _online = bring_online(&f);
    let mut opts = on_host("Mac mini (spare)");
    opts.egress = deny_all_but(&["1.1.1.1"]);
    let e = spaces.create(opts).await.unwrap_err();
    assert_eq!(e.tag(), "wrong_provider", "{e}");
    assert!(e.to_string().contains("update cua on it"), "{e}");
    assert!(
        provided_machines(&f).await.is_empty(),
        "nothing left on the relay"
    );
    assert_eq!(
        f.rt.deleted.lock().unwrap().len(),
        1,
        "the host deleted the Space it made"
    );

    // Without a policy that host still creates Spaces; a policy set on one
    // later is refused, not ignored.
    let info = spaces
        .create(on_host("Mac mini (spare)"))
        .await
        .unwrap()
        .ready()
        .unwrap();
    let e = spaces
        .set_egress(&info.id, &deny_all_but(&[]))
        .await
        .unwrap_err();
    assert_eq!(e.tag(), "wrong_provider", "{e}");
    assert!(spaces.egress(&info.id).is_empty());
    assert_eq!(spaces.egress_enforced(&info.id), None);
}

/// Stands in for the Cua Volume extension: answers the operations a create
/// with volumes uses, and keeps what it was asked.
struct StubDrive {
    calls: Mutex<Vec<(String, serde_json::Value)>>,
    attach_fails: bool,
}

impl cua_spaces::extension::SpacesExtension for StubDrive {
    fn name(&self) -> &str {
        "drive"
    }
    fn serves(&self, tool: &str) -> bool {
        matches!(tool, "volumes.exists" | "volume.attach")
    }
    fn call_tool<'a>(
        &'a self,
        call: cua_spaces::extension::ToolCall<'a>,
    ) -> cua_spaces::extension::BoxFuture<'a, cua_spaces::Result<cua_spaces::mcp::ToolOutcome>>
    {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push((call.tool.to_string(), call.args.clone()));
            if call.tool == "volume.attach" && self.attach_fails {
                return Err(cua_spaces::Error::invalid("the guest cannot mount"));
            }
            Ok(cua_spaces::mcp::ToolOutcome::json(&serde_json::json!({})))
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn mount(name: &str, path: &str, read_only: bool) -> cua_spaces::named_volumes::VolumeMount {
    cua_spaces::named_volumes::VolumeMount {
        name: name.into(),
        path: path.into(),
        read_only,
        subpath: String::new(),
    }
}

/// Named volumes reach a Space on a pool host: the host is not asked for
/// them (it has no Cua Volume), the creating machine records the mounts for
/// the Space's relay id and serves them over its connection; a failed mount
/// removes the Space again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_create_on_a_host_mounts_volumes_from_this_machine() {
    let f = fixture(HostProfile::Spare).await;
    let stub = Arc::new(StubDrive {
        calls: Mutex::new(vec![]),
        attach_fails: false,
    });
    let (_host, spaces, _other) = client_fixture_ext(&f, false, Some(stub.clone())).await;
    let online = bring_online(&f);
    let mut create = on_host("Mac mini (spare)");
    create.volumes = vec![mount("shared", "/mnt/shared", true)];
    let info = spaces.create(create).await.unwrap().ready().unwrap();
    online.abort();
    assert!(info.id.starts_with("relay:"), "{}", info.id);
    // The mounts are the Space's, here, whichever way it is looked up.
    assert_eq!(info.volumes, vec![mount("shared", "/mnt/shared", true)]);
    assert_eq!(
        spaces.volume_mounts(&info.id).unwrap(),
        vec![mount("shared", "/mnt/shared", true)]
    );
    assert_eq!(
        spaces.volume_users().unwrap()["shared"],
        vec![info.id.clone()]
    );
    let calls = stub.calls.lock().unwrap().clone();
    assert_eq!(calls[0].0, "volumes.exists");
    assert_eq!(calls[0].1["names"], serde_json::json!(["shared"]));
    assert_eq!(calls[1].0, "volume.attach");
    assert_eq!(calls[1].1["space"], serde_json::json!(info.id));
    // The host was not given the mounts and runs the Space as any other.
    assert_eq!(f.rt.started.lock().unwrap().len(), 1);
    // Deleting the Space forgets its mounts.
    spaces.delete(&info.id).await.unwrap();
    assert!(spaces.volume_users().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_space_that_cannot_mount_its_volumes_is_not_kept() {
    let f = fixture(HostProfile::Spare).await;
    let stub = Arc::new(StubDrive {
        calls: Mutex::new(vec![]),
        attach_fails: true,
    });
    let (_host, spaces, _other) = client_fixture_ext(&f, false, Some(stub)).await;
    let relay = f.relay.clone();
    let online = tokio::spawn(async move {
        let client = cua_host::RelayClient::new(&relay.url).unwrap();
        loop {
            for m in client.machines("ada-token").await.unwrap_or_default() {
                if m.host.is_some() && !m.online {
                    relay.set_online(&m.id, true, "1.0.0");
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    });
    let mut create = on_host("Mac mini (spare)");
    create.volumes = vec![mount("shared", "/mnt/shared", false)];
    let e = spaces.create(create).await.unwrap_err();
    online.abort();
    assert!(e.to_string().contains("cannot mount"), "{e}");
    assert!(spaces.volume_users().unwrap().is_empty());
    let _ = spaces.relay_machines().await;
    assert!(
        spaces.list().unwrap().iter().all(|s| s.volumes.is_empty()),
        "no Space with mounts is left"
    );
}

/// A durable Space has no client to serve a volume to it.
#[tokio::test]
async fn a_durable_space_refuses_volumes() {
    let dir = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder().home(dir.path()).build();
    let e = spaces
        .create(cua_spaces::SpaceCreate {
            on: Some(cua_sandbox_core::placement::On::Auto),
            durable: true,
            volumes: vec![mount("shared", "/mnt/shared", false)],
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(e.to_string().contains("durable"), "{e}");
}

/// The host's `HostSnapshotsService` (listing, taking and deleting
/// checkpoints), every call as ada.
struct SnapSvc(Arc<HostSpacesServer>);

type NoStream<T> =
    std::pin::Pin<Box<dyn tokio_stream::Stream<Item = Result<T, tonic::Status>> + Send>>;

#[tonic::async_trait]
impl pb::host_snapshots_service_server::HostSnapshotsService for SnapSvc {
    async fn list_host_snapshots(
        &self,
        _req: tonic::Request<pb::ListHostSnapshotsRequest>,
    ) -> Result<tonic::Response<pb::ListHostSnapshotsResponse>, tonic::Status> {
        self.0
            .snapshots_list(&ada())
            .await
            .map(tonic::Response::new)
            .map_err(|e| to_status(&e))
    }
    async fn export_host_snapshot(
        &self,
        _req: tonic::Request<pb::ExportHostSnapshotRequest>,
    ) -> Result<tonic::Response<pb::ExportHostSnapshotResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("not in this test"))
    }
    type PullHostSnapshotStream = NoStream<pb::PullHostSnapshotResponse>;
    async fn pull_host_snapshot(
        &self,
        _req: tonic::Request<pb::PullHostSnapshotRequest>,
    ) -> Result<tonic::Response<Self::PullHostSnapshotStream>, tonic::Status> {
        Err(tonic::Status::unimplemented("not in this test"))
    }
    type PublishHostSnapshotStream = NoStream<pb::PublishHostSnapshotResponse>;
    async fn publish_host_snapshot(
        &self,
        _req: tonic::Request<pb::PublishHostSnapshotRequest>,
    ) -> Result<tonic::Response<Self::PublishHostSnapshotStream>, tonic::Status> {
        Err(tonic::Status::unimplemented("not in this test"))
    }
    async fn create_host_snapshot(
        &self,
        req: tonic::Request<pb::CreateHostSnapshotRequest>,
    ) -> Result<tonic::Response<pb::CreateHostSnapshotResponse>, tonic::Status> {
        self.0
            .snapshot_create(&ada(), req.into_inner())
            .await
            .map(|s| tonic::Response::new(pb::CreateHostSnapshotResponse { snapshot: Some(s) }))
            .map_err(|e| to_status(&e))
    }
    async fn delete_host_snapshot(
        &self,
        req: tonic::Request<pb::DeleteHostSnapshotRequest>,
    ) -> Result<tonic::Response<pb::DeleteHostSnapshotResponse>, tonic::Status> {
        self.0
            .snapshot_delete(&ada(), req.into_inner())
            .await
            .map(|message| tonic::Response::new(pb::DeleteHostSnapshotResponse { message }))
            .map_err(|e| to_status(&e))
    }
}

/// A checkpoint of a Space the host provides is taken on the host
/// (`CreateHostSnapshot`), where it stays: the owner checkpoints any, an
/// editor only its own Spaces, and deletes only the checkpoints it took;
/// the host lists each with its source and audits each step.
#[tokio::test]
async fn the_host_checkpoints_a_provided_space_and_deletes_it_for_its_taker() {
    let f = fixture(HostProfile::Spare).await;
    let ada_space = f
        .create(
            &ada(),
            "linux",
            f.register("ada-token", "space-ada00011").await,
        )
        .await
        .unwrap();
    let local = ada_space
        .local_space
        .strip_prefix("local:")
        .unwrap()
        .to_string();
    let snap = f
        .server
        .snapshot_create(
            &ada(),
            pb::CreateHostSnapshotRequest {
                space: format!("relay:{}", ada_space.relay_machine),
                name: "world".into(),
                pin: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(snap.name, "world");
    assert_eq!(snap.source, local);
    assert_eq!(snap.runtime_type, "fake");
    assert!(snap.created_at_ms > 0);
    let listed = f.server.snapshots_list(&ada()).await.unwrap();
    assert_eq!(
        listed
            .snapshots
            .iter()
            .map(|s| (s.name.as_str(), s.source.as_str()))
            .collect::<Vec<_>>(),
        vec![("world", local.as_str())]
    );
    // The name is taken.
    let e = f
        .server
        .snapshot_create(
            &ada(),
            pb::CreateHostSnapshotRequest {
                space: ada_space.relay_machine.clone(),
                name: "world".into(),
                pin: false,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(e.tag(), "invalid_argument", "{e}");

    // An editor cannot checkpoint someone else's Space, nor delete a
    // checkpoint it did not take.
    let e = f
        .server
        .snapshot_create(
            &bob(),
            pb::CreateHostSnapshotRequest {
                space: ada_space.relay_machine.clone(),
                name: "theirs".into(),
                pin: false,
            },
        )
        .await
        .unwrap_err();
    assert!(e.to_string().contains("created by someone else"), "{e}");
    let e = f
        .server
        .snapshot_delete(
            &bob(),
            pb::DeleteHostSnapshotRequest {
                name: "world".into(),
            },
        )
        .await
        .unwrap_err();
    assert!(e.to_string().contains("taken by someone else"), "{e}");

    // Its own Space: checkpointed and deleted by it.
    let bob_space = f
        .create(
            &bob(),
            "linux",
            f.register("bob-token", "space-bob00011").await,
        )
        .await
        .unwrap();
    f.server
        .snapshot_create(
            &bob(),
            pb::CreateHostSnapshotRequest {
                space: bob_space.relay_machine.clone(),
                name: "bobs".into(),
                pin: false,
            },
        )
        .await
        .unwrap();
    let m = f
        .server
        .snapshot_delete(
            &bob(),
            pb::DeleteHostSnapshotRequest {
                name: "bobs".into(),
            },
        )
        .await
        .unwrap();
    assert!(m.starts_with("Deleted checkpoint bobs on "), "{m}");

    // A Space the host does not provide, a checkpoint it does not hold.
    let e = f
        .server
        .snapshot_create(
            &ada(),
            pb::CreateHostSnapshotRequest {
                space: "relay:space-nope".into(),
                name: "x".into(),
                pin: false,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(e.tag(), "not_found", "{e}");
    f.server
        .snapshot_delete(
            &ada(),
            pb::DeleteHostSnapshotRequest {
                name: "world".into(),
            },
        )
        .await
        .unwrap();
    let e = f
        .server
        .snapshot_delete(
            &ada(),
            pb::DeleteHostSnapshotRequest {
                name: "world".into(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(e.tag(), "not_found", "{e}");
    assert!(f.rt.checkpoints.lock().unwrap().is_empty());
    let actions: Vec<String> = f.audit().into_iter().map(|(a, _, _)| a).collect();
    assert!(
        actions.iter().filter(|a| *a == "checkpoint").count() == 2
            && actions.iter().any(|a| a == "refused"),
        "{actions:?}"
    );
}

/// From another of the owner's devices, a Space a host provides is
/// checkpointed on that host (by its id or its name), the checkpoint is
/// listed with the host it is on, and deleting it deletes it there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_on_another_machine_is_checkpointed_listed_and_deleted_there() {
    let f = fixture(HostProfile::Spare).await;
    let (_host, spaces, _other) = client_fixture(&f).await;
    // The new Space's driver comes online on the relay once it is up.
    let relay = f.relay.clone();
    let online = tokio::spawn(async move {
        let client = cua_host::RelayClient::new(&relay.url).unwrap();
        loop {
            for m in client.machines("ada-token").await.unwrap_or_default() {
                if m.host.is_some() && !m.online {
                    relay.set_online(&m.id, true, "1.0.0");
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    });
    let info = spaces
        .create(cua_spaces::SpaceCreate {
            name: Some("baker".into()),
            ..on_host("Mac mini (spare)")
        })
        .await
        .unwrap()
        .ready()
        .unwrap();
    online.abort();
    assert!(info.id.starts_with("relay:"), "{info:?}");

    use cua_spaces::pool_checkpoints::SpaceCheckpoint;
    for (by, cp) in [(info.id.as_str(), "world"), ("baker", "world-2")] {
        match spaces.checkpoint_space(by, cp, false).await.unwrap() {
            SpaceCheckpoint::Remote { host, snapshot } => {
                assert_eq!(host, "Mac mini (spare)");
                assert_eq!(snapshot.name, cp);
            }
            other => panic!("checkpointed here: {other:?}"),
        }
    }
    assert_eq!(
        f.rt.checkpoints.lock().unwrap().len(),
        2,
        "taken on the host"
    );

    let pool = spaces.pool_checkpoints().await.unwrap();
    let world = pool
        .iter()
        .find(|c| c.snapshot.name == "world")
        .expect("listed");
    assert_eq!(world.host.as_deref(), Some("Mac mini (spare)"));
    assert!(world.host_id.is_some());
    assert_eq!(
        spaces.checkpoint_holder("world").await.unwrap(),
        Some(world.host_id.clone())
    );

    let on = spaces.delete_checkpoint_everywhere("world").await.unwrap();
    assert_eq!(on, vec!["Mac mini (spare)".to_string()]);
    assert!(!f.rt.checkpoints.lock().unwrap().contains("world"));
    let e = spaces
        .delete_checkpoint_everywhere("world")
        .await
        .unwrap_err();
    assert_eq!(e.tag(), "not_found", "{e}");
    assert_eq!(spaces.checkpoint_holder("world").await.unwrap(), None);
}

/// `checkpoint:<name>` images: a fork keeps the checkpoint's guest, so
/// what cannot apply is refused by name, a checkpoint no machine holds is
/// not found, and a location that cannot hold one is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_from_a_checkpoint_refuses_what_cannot_apply() {
    let f = fixture(HostProfile::Spare).await;
    let (_host, spaces, _other) = client_fixture(&f).await;
    let e = spaces
        .create(cua_spaces::SpaceCreate {
            image: Some("checkpoint:nowhere".into()),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(e.tag(), "not_found", "{e}");
    assert!(
        e.to_string().contains("no machine of yours holds it"),
        "{e}"
    );

    let e = spaces
        .create(cua_spaces::SpaceCreate {
            image: Some("checkpoint:world".into()),
            command: Some(vec!["true".into()]),
            env: [("A".to_string(), "1".to_string())].into(),
            gpu: Some("auto".into()),
            labels: [("cua-ci".to_string(), "mac".to_string())].into(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(e.tag(), "invalid_argument", "{e}");
    assert!(
        e.to_string()
            .ends_with("so it takes no command, environment variables, GPU"),
        "{e}"
    );
    assert!(!e.to_string().contains("labels"), "{e}");

    // Invalid labels are still refused (via `create` and directly).
    for opts in [
        cua_spaces::SpaceCreate {
            image: Some("checkpoint:world".into()),
            labels: [("".to_string(), "v".to_string())].into(),
            ..Default::default()
        },
        cua_spaces::SpaceCreate {
            image: Some("checkpoint:world".into()),
            labels: [("k".to_string(), "".to_string())].into(),
            ..Default::default()
        },
    ] {
        let e = spaces.create(opts.clone()).await.unwrap_err();
        assert_eq!(e.tag(), "invalid_argument", "{e}");
        let e = spaces.create_from_checkpoint(opts).await.unwrap_err();
        assert_eq!(e.tag(), "invalid_argument", "{e}");
    }

    let e = spaces
        .create(cua_spaces::SpaceCreate {
            image: Some("checkpoint:world".into()),
            on: Some(cua_sandbox_core::placement::On::Cloud),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(e.tag(), "invalid_argument", "{e}");
}

/// Host-side labels (such as CI pool ownership labels) are accepted on a
/// `checkpoint:<name>` create, persisted in `space-meta.json`, returned on the
/// created Space, and visible on subsequent listings, including `cua.relay=off`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_from_a_checkpoint_keeps_host_side_labels() {
    let f = fixture(HostProfile::Spare).await;
    f.rt.running.lock().unwrap().insert("src".into(), true);
    f.spaces
        .sandboxes()
        .state()
        .save(&cua_sandbox_core::SandboxState::Local(
            cua_sandbox_core::LocalState {
                name: "src".into(),
                runtime_type: "fake".into(),
                host: "127.0.0.1".into(),
                api_port: f.env.addr.port(),
                status: "running".into(),
                ..Default::default()
            },
        ))
        .unwrap();
    f.spaces
        .sandboxes()
        .checkpoint("src", "gold")
        .await
        .unwrap();

    // Even if a Space happens to share the checkpoint name, explicit labels on
    // the fork create are the ones persisted on the new Space.
    f.spaces
        .registry()
        .update_meta("local:gold", |m| {
            m.labels.insert("stale".into(), "yes".into());
        })
        .unwrap();

    let want: std::collections::BTreeMap<String, String> = [
        ("cua-ci", "mac-pool"),
        ("cua-ci-slot", "slot-1"),
        ("cua.relay", "off"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();

    let info = f
        .spaces
        .create(cua_spaces::SpaceCreate {
            image: Some("checkpoint:gold".into()),
            name: Some("cua-mac-pool-slot1".into()),
            on: Some(cua_sandbox_core::placement::On::Local),
            labels: want.clone(),
            ..Default::default()
        })
        .await
        .unwrap()
        .ready()
        .unwrap();
    assert_eq!(info.labels, want);

    let listed = f
        .spaces
        .list()
        .unwrap()
        .into_iter()
        .find(|s| s.id == info.id)
        .expect("fork listed");
    assert_eq!(listed.labels, want);
    let meta = f.spaces.registry().meta(&info.id).expect("meta saved");
    assert_eq!(meta.labels, want);
    assert_eq!(meta.relay, cua_spaces::registry::RelaySetting::Off);
}

/// `on_host` with no outbound network, the Space's driver brought online on
/// the relay once it is up (as a real one dials out).
async fn create_on_host_without_network(
    f: &Fixture,
    spaces: &Spaces,
) -> cua_spaces::Result<cua_spaces::SpaceCreated> {
    let mut create = on_host("Mac mini (spare)");
    create.network = cua_sandbox_core::NetworkMode::None;
    let relay = f.relay.clone();
    let online = tokio::spawn(async move {
        let client = cua_host::RelayClient::new(&relay.url).unwrap();
        loop {
            for m in client.machines("ada-token").await.unwrap_or_default() {
                if m.host.is_some() && !m.online {
                    relay.set_online(&m.id, true, "1.0.0");
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    });
    let r = spaces.create(create).await;
    online.abort();
    r
}

/// A host whose cua predates `network` would create the Space with outbound
/// network and say nothing: the create is refused, naming the host and what
/// to do, and nothing is left behind (no Space on the host, no relay
/// machine).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn network_none_on_a_host_too_old_to_enforce_it_is_refused() {
    let f = fixture(HostProfile::Spare).await;
    let (_host, spaces, _other) = client_fixture_of(&f, true).await;
    let e = create_on_host_without_network(&f, &spaces)
        .await
        .expect_err("an old host cannot give a Space no network");
    assert_eq!(e.tag(), "capability_missing", "{e}");
    let msg = e.to_string();
    assert!(msg.contains("Mac mini (spare)"), "{msg}");
    assert!(msg.contains("network none"), "{msg}");
    assert!(
        msg.contains("too old") && msg.contains("update cua"),
        "{msg}"
    );
    // The host made it (this fixture's host runs current code, so what an old
    // host would leave open is not simulated; the refusal is the client's),
    // then deleted it on request.
    let started = f.rt.started.lock().unwrap().clone();
    assert_eq!(started.len(), 1, "{started:?}");
    assert_eq!(
        *f.rt.deleted.lock().unwrap(),
        [started[0].name.clone()],
        "deleted on the host"
    );
    assert!(
        f.server.get(&ada()).await.unwrap().spaces.is_empty(),
        "the host provides nothing"
    );
    assert!(provided_machines(&f).await.is_empty(), "no ghost Space");
    // Only the host itself is listed: no Space it provides.
    let listed = spaces.list().unwrap();
    assert!(
        listed.iter().all(|s| s.name == "Mac mini (spare)"),
        "nothing registered: {listed:#?}"
    );
    assert!(listed.len() <= 1, "{listed:#?}");
}

/// A current host applies `network: none` and says so: the create works.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn network_none_on_a_current_host_is_enforced() {
    let f = fixture(HostProfile::Spare).await;
    let (_host, spaces, _other) = client_fixture(&f).await;
    let created = create_on_host_without_network(&f, &spaces)
        .await
        .unwrap()
        .ready()
        .unwrap();
    assert!(created.id.starts_with("relay:"), "{created:?}");
    let started = f.rt.started.lock().unwrap().clone();
    assert_eq!(started.len(), 1, "{started:?}");
    assert!(started[0].restrict_network, "the host cut its network");
    assert!(f.rt.deleted.lock().unwrap().is_empty());
}

/// The host's create response says which network it applied, for the
/// client to check: `none` when asked for, empty for the default.
#[tokio::test]
async fn a_host_says_which_network_it_applied() {
    let f = direct_fixture().await;
    let local = HostCaller::local();
    let mut answered = Vec::new();
    for network in ["none", ""] {
        let space = f
            .server
            .create(
                &local,
                pb::CreateHostSpaceRequest {
                    image: "linux".into(),
                    direct: true,
                    network: network.into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        answered.push(space.network);
    }
    assert_eq!(answered, ["none", ""]);
    let started = f.rt.started.lock().unwrap();
    assert_eq!(
        started
            .iter()
            .map(|s| s.restrict_network)
            .collect::<Vec<_>>(),
        [true, false]
    );
}

/// The host gives the Space the guest environment of the request (a secret
/// the caller passed), and its own mesh setting wins on a clash.
#[tokio::test]
async fn the_host_applies_the_requested_env() {
    let f = fixture(HostProfile::Spare).await;
    let attach = f.register("ada-token", "space-ada00009").await;
    f.server
        .create(
            &ada(),
            pb::CreateHostSpaceRequest {
                image: "linux".into(),
                attach: Some(attach),
                env: [
                    ("API_KEY".to_string(), "s3cret".to_string()),
                    ("CUA_MESH".to_string(), "hijack".to_string()),
                ]
                .into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let started = f.rt.started.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        started.env.get("API_KEY").map(String::as_str),
        Some("s3cret")
    );
    assert_ne!(
        started.env.get(cua_mesh::policy::ENV).map(String::as_str),
        Some("hijack")
    );
}

/// Relay-backed host creates inject `CUA_MESH` via `provided_space_env()`.
/// QEMU's preboot guard must accept a Windows VM create with no caller env
/// vars (both alias and full OCI ref, under `qemu` and `auto`) while still
/// refusing explicit caller workload env vars before boot.
#[tokio::test]
async fn relay_windows_vm_create_allows_mesh_env_and_refuses_user_env() {
    // Directly compose `provided_space_env()` with a `windows:2022` QEMU spec
    // so this path runs on every host OS and architecture.
    let mut direct_spec = cua_vmm::types::StartSpec::new(
        "win-2022",
        cua_vmm::types::ImageSource::oci("ghcr.io/trycua/windows:2022"),
    )
    .os(cua_vmm::types::GuestOs::Windows);
    direct_spec
        .env
        .insert(cua_vmm::cloudinit::ENV_TOKEN_VAR.into(), "tok".into());
    direct_spec
        .env
        .extend(cua_spaces::mesh::provided_space_env());
    assert!(
        cua_vmm::cloudinit::seed_for_spec("win-2022", &direct_spec)
            .unwrap()
            .is_none()
    );
    direct_spec.env.insert("API_KEY".into(), "s3cret".into());
    let err = cua_vmm::cloudinit::check_guest_support(&direct_spec).unwrap_err();
    assert!(
        matches!(err, cua_vmm::VmmError::Unsupported { backend: "vm", op } if op.contains("environment variables")),
        "{err}"
    );

    let f = fixture(HostProfile::Spare).await;
    f.rt.check_guest_support
        .store(true, std::sync::atomic::Ordering::SeqCst);
    // macOS refuses local x64-only `windows:2022` before reaching the runtime;
    // use `windows:11` there and `windows:2022` everywhere else.
    let (alias, full_ref) = if cfg!(target_os = "macos") {
        ("windows:11", "ghcr.io/trycua/windows:11")
    } else {
        ("windows:2022", "ghcr.io/trycua/windows:2022")
    };
    for (idx, (image, runtime)) in [(alias, "qemu"), (alias, "auto"), (full_ref, "qemu")]
        .into_iter()
        .enumerate()
    {
        let id = format!("space-win0000{idx}");
        let attach = f.register("ada-token", &id).await;
        let space = f
            .server
            .create(
                &ada(),
                pb::CreateHostSpaceRequest {
                    image: image.into(),
                    kind: "vm".into(),
                    runtime: runtime.into(),
                    attach: Some(attach),
                    ..Default::default()
                },
            )
            .await
            .unwrap_or_else(|e| panic!("{image} ({runtime}) failed: {e}"));
        let started = f.rt.started.lock().unwrap().last().cloned().unwrap();
        assert_eq!(started.os, "windows", "{image} ({runtime})");
        assert!(started.env.contains_key(cua_vmm::cloudinit::ENV_TOKEN_VAR));
        assert!(started.env.contains_key(cua_mesh::policy::ENV));
        f.server.delete(&ada(), &space.relay_machine).await.unwrap();
    }

    let started_before = f.rt.started.lock().unwrap().len();
    let attach = f.register("ada-token", "space-win00099").await;
    let err = f
        .server
        .create(
            &ada(),
            pb::CreateHostSpaceRequest {
                image: alias.into(),
                kind: "vm".into(),
                runtime: "qemu".into(),
                attach: Some(attach),
                env: [("API_KEY".to_string(), "s3cret".to_string())].into(),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("environment variables on a non-Linux VM guest"),
        "{err}"
    );
    assert_eq!(
        f.rt.started.lock().unwrap().len(),
        started_before,
        "explicit user env must be refused before start"
    );
}

/// [`Fixture::register`] as the client does it: the new Space's relay
/// machine names its host.
async fn register_on(f: &Fixture, host: &str, id: &str) -> pb::AttachRelayRequest {
    let reg = cua_host::RelayClient::new(&f.relay.url)
        .unwrap()
        .register(
            "ada-token",
            &cua_host::relay::RegisterRequest {
                id: id.into(),
                name: id.into(),
                allow: vec![],
                host: Some(host.into()),
                meta: Default::default(),
            },
        )
        .await
        .unwrap();
    pb::AttachRelayRequest {
        relay_url: f.relay.url.clone(),
        machine_token: reg.machine_token,
        machine_id: id.into(),
        relay_jwks_json: reg.jwks.to_string(),
        owner: reg.machine.owner.id,
        owner_email: reg.machine.owner.email.unwrap_or_default(),
    }
}

/// Gives provided Space `local` (`local:<name>`) a disk this host can
/// measure: a QEMU VM directory with `mib` MiB in it.
fn give_disk(f: &Fixture, local: &str, mib: usize) {
    let name = local.trim_start_matches("local:");
    let mut fields = serde_json::Map::new();
    fields.insert("runtime_type".into(), "qemu".into());
    f.spaces.sandboxes().state().update(name, fields).unwrap();
    let dir = cua_disk::Layout::new(&f.home).qemu().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("disk.qcow2"), vec![7u8; mib << 20]).unwrap();
}

/// Sizes on disk for Spaces on your other computers (CUA-2204): the host
/// measures what each of its Spaces takes when asked
/// (`GetHostSpacesRequest.disk`), and another device of the account puts
/// it in its resources under its own id for the Space; nothing for a host
/// that predates the question, or one that is offline.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_device_reads_what_its_spaces_take_on_their_host() {
    use cua_spaces::resources::Measure;
    let f = fixture(HostProfile::Spare).await;
    let (host, other, _dir) = client_fixture(&f).await;
    let attach = register_on(&f, &host, "space-ada00007").await;
    let space = f.create(&ada(), "linux", attach).await.unwrap();
    // Not asked: the host measures nothing.
    let listed = f.server.get(&ada()).await.unwrap();
    assert!(listed.spaces.iter().all(|s| s.disk.is_none()));
    // Asked: a Space it can measure says what it takes.
    give_disk(&f, &space.local_space, 6);
    let mut spaces = listed.spaces.clone();
    f.server.with_disks(&mut spaces).await;
    let d = spaces[0].disk.expect("measured");
    assert!(d.allocated >= 6 << 20, "{d:?}");
    assert_eq!(d.bytes, Some(d.allocated));

    let ask = Measure {
        disk: true,
        guests: false,
    };
    let listed = other.list_all().await.unwrap();
    assert!(
        listed
            .iter()
            .any(|s| s.id == "relay:space-ada00007" && s.host == host)
    );
    let r = other.resources_now(ask).await;
    let mine = r
        .spaces
        .iter()
        .find(|s| s.id == "relay:space-ada00007")
        .expect("keyed by this device's id for it");
    assert_eq!(mine.disk_on_host.unwrap().bytes, d.bytes);
    // Only its disk is known; this computer's own totals leave it out.
    assert!(mine.usage.is_none());
    assert_eq!(r.this_mac.spaces_count, 0);
    // Without `disk`, nobody is asked.
    let quick = other
        .resources_now(Measure {
            disk: false,
            guests: false,
        })
        .await;
    assert!(quick.spaces.is_empty());

    // The host goes offline: its Spaces get no size.
    f.relay.set_online(&host, false, "1.0.0");
    other.list_all().await.unwrap();
    let r = other.resources_now(ask).await;
    assert!(r.spaces.is_empty(), "{:?}", r.spaces);
}

/// A host that predates `GetHostSpacesRequest.disk` answers without sizes:
/// its Spaces get none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_that_predates_sizes_gives_none() {
    use cua_spaces::resources::Measure;
    let f = fixture(HostProfile::Spare).await;
    let (host, other, _dir) = client_fixture_of(&f, true).await;
    let attach = register_on(&f, &host, "space-ada00008").await;
    let space = f.create(&ada(), "linux", attach).await.unwrap();
    give_disk(&f, &space.local_space, 2);
    let listed = other.list_all().await.unwrap();
    assert!(
        listed
            .iter()
            .any(|s| s.id == "relay:space-ada00008" && s.host == host)
    );
    let r = other
        .resources_now(Measure {
            disk: true,
            guests: false,
        })
        .await;
    assert!(r.spaces.is_empty(), "{:?}", r.spaces);
}

// ---- Accounts sharing one host are kept apart ------------------------------

/// Another editor of the host.
fn carol() -> HostCaller {
    HostCaller::from_metadata(Some(r#"{"account":"carol","role":"shared","via":"relay"}"#)).unwrap()
}

/// A create that needs no relay machine.
fn routed(name: &str) -> pb::CreateHostSpaceRequest {
    pb::CreateHostSpaceRequest {
        image: "linux".into(),
        routed: true,
        name: name.into(),
        ..Default::default()
    }
}

/// The owner's own Space, made on the machine itself.
async fn owners_space(f: &Fixture, name: &str) -> String {
    f.spaces
        .create(cua_spaces::SpaceCreate {
            image: Some("linux".into()),
            on: Some(cua_sandbox_core::placement::On::Local),
            name: Some(name.into()),
            wait: Some(true),
            spacesd: Some(true),
            ..Default::default()
        })
        .await
        .unwrap()
        .ready()
        .unwrap();
    f.spaces
        .sandboxes()
        .recorded_env_token(name)
        .expect("it has a token")
}

/// Refused as already existing, on this side and on the wire.
#[track_caller]
fn assert_taken(e: &cua_spaces::Error) {
    assert!(e.to_string().contains("already exists"), "{e}");
    assert_eq!(to_status(e).code(), tonic::Code::AlreadyExists, "{e}");
}

#[track_caller]
fn assert_denied(e: &cua_spaces::Error) {
    assert_eq!(e.tag(), "permission_denied", "{e}");
}

/// A create on the host never takes over what already has its name: not the
/// owner's Space, not another editor's; its token is not handed out, and a
/// create that fails never deletes it.
#[tokio::test]
async fn a_create_never_takes_over_or_deletes_a_space_of_its_name() {
    let f = fixture(HostProfile::Spare).await;
    let token = owners_space(&f, "prod").await;
    let started = f.rt.started.lock().unwrap().len();

    for name in ["prod", "Prod", " prod "] {
        let e = f.server.create(&bob(), routed(name)).await.unwrap_err();
        assert_taken(&e);
    }
    // One whose attach would fail and clean up after itself.
    f.env.state.unadvertise(&["relay_attach"]);
    let mut attach = f.register("bob-token", "space-bob00021").await;
    attach.relay_url = "http://127.0.0.1:1".into();
    let e = f
        .server
        .create(
            &bob(),
            pb::CreateHostSpaceRequest {
                image: "linux".into(),
                name: "prod".into(),
                attach: Some(attach),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_taken(&e);
    f.env.state.advertise(&["relay_attach"]);
    // The owner's creates from another computer adopt nothing either.
    assert_taken(&f.server.create(&ada(), routed("prod")).await.unwrap_err());

    assert_eq!(f.rt.started.lock().unwrap().len(), started, "none started");
    assert!(f.rt.deleted.lock().unwrap().is_empty(), "none deleted");
    assert_eq!(f.rt.running.lock().unwrap().get("prod"), Some(&true));
    assert_eq!(
        f.spaces.sandboxes().recorded_env_token("prod"),
        Some(token.clone())
    );
    assert!(provided::load_provided(&f.host_dir()).unwrap().is_empty());
    // Bob is not its creator now.
    assert!(f.server.delete(&bob(), "local:prod").await.is_err());
    assert!(f.server.get(&bob()).await.unwrap().spaces.is_empty());

    // A free name is a new Space, with a token of its own; the next editor
    // cannot have that one either.
    let own = f.server.create(&bob(), routed("bobs-box")).await.unwrap();
    assert_eq!(own.local_space, "local:bobs-box");
    assert_ne!(own.direct_token, token);
    let e = f
        .server
        .create(&carol(), routed("bobs-box"))
        .await
        .unwrap_err();
    assert_taken(&e);
    assert!(f.rt.deleted.lock().unwrap().is_empty());
}

/// An instance the runtime has but nothing here recorded is not adopted, and
/// a checkpoint's name is taken too.
#[tokio::test]
async fn a_create_refuses_the_name_of_an_unrecorded_sandbox_or_a_checkpoint() {
    let f = fixture(HostProfile::Spare).await;
    f.rt.running.lock().unwrap().insert("stray".into(), true);
    assert_taken(&f.server.create(&bob(), routed("stray")).await.unwrap_err());
    owners_space(&f, "prod").await;
    f.spaces
        .sandboxes()
        .checkpoint("prod", "base")
        .await
        .unwrap();
    assert_taken(&f.server.create(&bob(), routed("base")).await.unwrap_err());
    assert!(f.rt.deleted.lock().unwrap().is_empty());
    assert_eq!(f.rt.running.lock().unwrap().get("stray"), Some(&true));
}

/// A failed create still removes what it made itself, and only that.
#[tokio::test]
async fn a_failed_create_removes_only_its_own_space() {
    let f = fixture(HostProfile::Spare).await;
    owners_space(&f, "prod").await;
    f.env.state.unadvertise(&["relay_attach"]);
    let attach = f.register("bob-token", "space-bob00022").await;
    f.server
        .create(
            &bob(),
            pb::CreateHostSpaceRequest {
                image: "linux".into(),
                name: "bobs-box".into(),
                attach: Some(attach),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(*f.rt.deleted.lock().unwrap(), vec!["bobs-box".to_string()]);
    assert_eq!(f.rt.running.lock().unwrap().get("prod"), Some(&true));
}

/// Asked again with the same key by the same account, a create answers with
/// the Space it made; the key is worth nothing to another account, nor for
/// another name.
#[tokio::test]
async fn a_repeated_create_returns_its_space_to_its_account_only() {
    let f = fixture(HostProfile::Spare).await;
    let ask = |name: &str| pb::CreateHostSpaceRequest {
        create_key: "create-0001".into(),
        ..routed(name)
    };
    let first = f.server.create(&bob(), ask("bobs-box")).await.unwrap();
    let again = f.server.create(&bob(), ask("bobs-box")).await.unwrap();
    assert_eq!(again.local_space, first.local_space);
    assert_eq!(again.direct_token, first.direct_token);
    assert_eq!(again.direct_port, first.direct_port);
    assert_eq!(f.rt.started.lock().unwrap().len(), 1);
    assert_taken(&f.server.create(&bob(), ask("other")).await.unwrap_err());
    assert_taken(
        &f.server
            .create(&bob(), routed("bobs-box"))
            .await
            .unwrap_err(),
    );
    assert_taken(
        &f.server
            .create(&carol(), ask("bobs-box"))
            .await
            .unwrap_err(),
    );
    assert_eq!(provided::load_provided(&f.host_dir()).unwrap().len(), 1);
    // Once it is deleted the key makes a new one.
    f.server.delete(&bob(), "local:bobs-box").await.unwrap();
    let new = f.server.create(&bob(), ask("bobs-box")).await.unwrap();
    assert_ne!(new.direct_token, first.direct_token);
}

/// Of two creates of one name at once, one makes it and the other is refused
/// without touching it; and nobody cancels another account's create.
#[tokio::test]
async fn a_create_in_flight_holds_its_name_and_only_its_account_cancels_it() {
    let f = fixture(HostProfile::Spare).await;
    f.rt.hang.store(true, std::sync::atomic::Ordering::SeqCst);
    let server = f.server.clone();
    let create = tokio::spawn(async move { server.create(&bob(), routed("busy")).await });
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while f.rt.running.lock().unwrap().is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "never started");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_taken(&f.server.create(&carol(), routed("busy")).await.unwrap_err());
    for what in ["busy", "local:busy"] {
        let m = f.server.cancel(&carol(), what).await.unwrap();
        assert!(m.contains("No create"), "{m}");
    }
    assert!(f.rt.running.lock().unwrap().contains_key("busy"));
    let m = f.server.cancel(&bob(), "local:busy").await.unwrap();
    assert!(m.starts_with("Cancelled"), "{m}");
    assert_eq!(create.await.unwrap().unwrap_err().tag(), "cancelled");
    assert!(f.rt.running.lock().unwrap().is_empty());
}

/// An editor forks its own Spaces and the checkpoints it took, never the
/// owner's or another editor's; the owner forks any.
#[tokio::test]
async fn an_editor_forks_only_what_is_its_own() {
    let f = fixture(HostProfile::Spare).await;
    let room = HostSettingsChange {
        max_spaces: Some(12),
        ..Default::default()
    };
    configure(&f, room).await;
    owners_space(&f, "prod").await;
    let sandboxes = f.spaces.sandboxes();
    sandboxes.checkpoint("prod", "golden").await.unwrap();
    let adas = f.server.create(&ada(), routed("adas-box")).await.unwrap();
    let carols = f
        .server
        .create(&carol(), routed("carols-box"))
        .await
        .unwrap();
    f.server.create(&bob(), routed("bobs-box")).await.unwrap();
    let snap = |space: &str, name: &str| pb::CreateHostSnapshotRequest {
        space: space.into(),
        name: name.into(),
        pin: false,
    };
    f.server
        .snapshot_create(&carol(), snap(&carols.local_space, "carols"))
        .await
        .unwrap();
    f.server
        .snapshot_create(&bob(), snap("local:bobs-box", "bobs"))
        .await
        .unwrap();

    let fork = |source: &str, name: &str| pb::CreateHostSpaceRequest {
        image: String::new(),
        fork_source: source.into(),
        ..routed(name)
    };
    let before: Vec<String> = f.rt.running.lock().unwrap().keys().cloned().collect();
    for source in [
        "prod",
        "local:prod",
        " local:prod ",
        "golden",
        "local:golden",
        &adas.local_space,
        &carols.local_space,
        "carols",
        "build-0123456789ab",
        "nothing-here",
    ] {
        let e = f
            .server
            .create(&bob(), fork(source, "loot"))
            .await
            .unwrap_err();
        assert_denied(&e);
    }
    let after: Vec<String> = f.rt.running.lock().unwrap().keys().cloned().collect();
    assert_eq!(before, after, "nothing was made");

    // Its own.
    let a = f
        .server
        .create(&bob(), fork("local:bobs-box", "bobs-copy"))
        .await
        .unwrap();
    assert_eq!(a.local_space, "local:bobs-copy");
    let b = f.server.create(&bob(), fork("bobs", "")).await.unwrap();
    assert!(b.local_space.starts_with("local:bobs-"), "{b:?}");
    // The owner's.
    for (source, name) in [("prod", "o1"), ("golden", "o2")] {
        f.server.create(&ada(), fork(source, name)).await.unwrap();
    }
    // A fork takes no name that is taken, either.
    assert_taken(
        &f.server
            .create(&bob(), fork("bobs", "prod"))
            .await
            .unwrap_err(),
    );
    assert_eq!(f.rt.running.lock().unwrap().get("prod"), Some(&true));
}

/// A checkpoint someone else takes later under a name an editor once used is
/// not that editor's.
#[tokio::test]
async fn a_checkpoint_name_used_again_is_not_its_earlier_takers() {
    let f = fixture(HostProfile::Spare).await;
    f.server.create(&bob(), routed("bobs-box")).await.unwrap();
    f.server
        .snapshot_create(
            &bob(),
            pb::CreateHostSnapshotRequest {
                space: "local:bobs-box".into(),
                name: "base".into(),
                pin: false,
            },
        )
        .await
        .unwrap();
    // The owner removes it on the machine and takes its own.
    f.spaces
        .sandboxes()
        .delete_checkpoint("base")
        .await
        .unwrap();
    owners_space(&f, "prod").await;
    f.spaces
        .sandboxes()
        .checkpoint("prod", "base")
        .await
        .unwrap();
    assert!(
        f.server
            .snapshots_list(&bob())
            .await
            .unwrap()
            .snapshots
            .is_empty()
    );
    let e = f
        .server
        .create(
            &bob(),
            pb::CreateHostSpaceRequest {
                fork_source: "base".into(),
                ..routed("loot")
            },
        )
        .await
        .unwrap_err();
    assert_denied(&e);
    let e = f
        .server
        .snapshot_delete(
            &bob(),
            pb::DeleteHostSnapshotRequest {
                name: "base".into(),
            },
        )
        .await
        .unwrap_err();
    assert_denied(&e);
}

/// A fork for another account than its source's: with a runtime whose forks
/// keep the source's token it is refused and removed, not handed out.
#[tokio::test]
async fn a_fork_across_accounts_never_shares_a_token() {
    let f = fixture(HostProfile::Spare).await;
    f.server.create(&bob(), routed("bobs-box")).await.unwrap();
    let e = f
        .server
        .create(
            &ada(),
            pb::CreateHostSpaceRequest {
                fork_source: "local:bobs-box".into(),
                ..routed("adas-copy")
            },
        )
        .await
        .unwrap_err();
    assert!(e.to_string().contains("same access token"), "{e}");
    let running = f.rt.running.lock().unwrap().clone();
    assert!(!running.contains_key("adas-copy"), "{running:?}");
    assert_eq!(running.get("bobs-box"), Some(&true));
}

/// An editor creates from registry images only: nothing that names what is on
/// this host.
#[tokio::test]
async fn an_editor_creates_from_registry_images_only() {
    let f = fixture(HostProfile::Spare).await;
    owners_space(&f, "prod").await;
    f.spaces
        .sandboxes()
        .checkpoint("prod", "golden")
        .await
        .unwrap();
    let before = f.rt.started.lock().unwrap().len();
    let ask = |image: &str| pb::CreateHostSpaceRequest {
        image: image.into(),
        ..routed("loot")
    };
    for image in [
        "checkpoint:golden",
        "container:cua-vmm/checkpoint:golden",
        "docker:cua-vmm/checkpoint:golden",
        "cua-vmm/checkpoint:golden",
        concat!("docker.", "io/cua-vmm/checkpoint:golden"),
        "cua-vmm/build:cua-b-0123",
        "cua-vmm/prepared:warm-1",
        "disk:/var/lib/images/a.qcow2",
        "DISK:/var/lib/images/a.qcow2",
        "vm:/var/lib/images/a.raw",
        "local:prod",
        "lume:prod",
        "/etc/hosts",
        "./a.qcow2",
        "../a.img",
        "~/a.iso",
        "file:///etc/hosts",
        "ghcr.io/x/a.qcow2",
        "localhost:5000/a:1",
        "127.0.0.1:5000/a:1",
        "[::1]/a:1",
        "[::1]:5000/a:1",
        "10.0.0.1:5000/a:1",
        "192.168.1.5:5000/a:1",
        "169.254.169.254/a:1",
        "registry.local:5000/a:1",
        "registry:5000/a:1",
        "host.docker.internal:5000/a:1",
        "sha256:0123456789abcdef",
        // Built on this computer from its own media.
        "windows:11",
        "ghcr.io/trycua/windows:11",
        "macos:26-xcode",
    ] {
        let e = f.server.create(&bob(), ask(image)).await.unwrap_err();
        assert_eq!(e.tag(), "permission_denied", "{image}: {e}");
    }
    assert_eq!(f.rt.started.lock().unwrap().len(), before);

    let started = |f: &Fixture| f.rt.started.lock().unwrap().last().unwrap().image.clone();
    let anonymous = |f: &Fixture| {
        let last = f.rt.started.lock().unwrap().last().unwrap().clone();
        last.registry_credentials.is_some_and(|c| c.is_anonymous())
    };
    for (n, (image, runs)) in [
        ("ghcr.io/acme/tool:1", "ghcr.io/acme/tool:1"),
        ("ubuntu:24.04", "docker.io/library/ubuntu:24.04"),
        // An image id on this host is not one: it is a name on Docker Hub.
        ("deadbeef", "docker.io/library/deadbeef"),
        ("linux", "ghcr.io/trycua/linux:24.04"),
        ("", "ghcr.io/trycua/linux:24.04"),
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("bob-{n}");
        f.server
            .create(
                &bob(),
                pb::CreateHostSpaceRequest {
                    name: name.clone(),
                    ..ask(image)
                },
            )
            .await
            .unwrap();
        // What the public registry has, by content, pulled with nobody's login.
        let got = started(&f);
        assert!(
            got.starts_with(runs) && got.contains("@sha256:"),
            "{image}: {got}"
        );
        assert!(anonymous(&f), "{image}");
        f.server
            .delete(&bob(), &format!("local:{name}"))
            .await
            .unwrap();
    }
    // The owner names what this host has.
    f.server
        .create(
            &ada(),
            pb::CreateHostSpaceRequest {
                name: "adas".into(),
                ..ask("container:cua-vmm/checkpoint:golden")
            },
        )
        .await
        .unwrap();
    assert_eq!(started(&f), "container:cua-vmm/checkpoint:golden");
    assert!(!anonymous(&f), "the owner's create uses the owner's logins");
}

/// An image the public registries do not hand to anyone is not used, whatever
/// this computer has under that name or can read with its owner's logins.
#[tokio::test]
async fn an_editors_image_fails_closed_when_the_public_cannot_read_it() {
    let f = fixture(HostProfile::Spare).await;
    for image in [
        // 401: the owner's private image, and a name only the engine has.
        "ghcr.io/acme/private:1",
        "myapp:latest",
        "myapp",
        // 404.
        "ghcr.io/acme/none:1",
        "only-built-here:dev",
    ] {
        let ask = pb::CreateHostSpaceRequest {
            image: image.into(),
            ..routed("loot")
        };
        let e = f.server.create(&bob(), ask).await.unwrap_err();
        assert!(e.to_string().contains("images anyone can pull"), "{e}");
    }
    assert!(f.rt.started.lock().unwrap().is_empty(), "nothing started");
    assert!(provided::load_provided(&f.host_dir()).unwrap().is_empty());
    // The name is free again.
    f.server.create(&bob(), routed("loot")).await.unwrap();
}

/// An editor sees the checkpoints it took, not the owner's or another
/// editor's, in the list and in the host's status.
#[tokio::test]
async fn an_editor_lists_only_the_checkpoints_it_took() {
    let f = fixture(HostProfile::Spare).await;
    owners_space(&f, "prod").await;
    f.spaces
        .sandboxes()
        .checkpoint("prod", "golden")
        .await
        .unwrap();
    f.server.create(&bob(), routed("bobs-box")).await.unwrap();
    f.server
        .snapshot_create(
            &bob(),
            pb::CreateHostSnapshotRequest {
                space: "local:bobs-box".into(),
                name: "bobs".into(),
                pin: false,
            },
        )
        .await
        .unwrap();
    for (who, want) in [
        (ada(), vec!["bobs", "golden"]),
        (bob(), vec!["bobs"]),
        (carol(), vec![]),
    ] {
        let listed = f.server.snapshots_list(&who).await.unwrap();
        let mut names: Vec<_> = listed.snapshots.iter().map(|s| s.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, want, "{}", who.account);
        let node = f.server.get(&who).await.unwrap().node.expect("status");
        let mut names: Vec<_> = node.snapshots.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, want, "{}", who.account);
    }
}

/// An editor's Space joins the network of its own Spaces only: never a tree
/// the owner or another editor has members in, however it is named.
#[tokio::test]
async fn an_editor_joins_only_its_own_trees() {
    let f = fixture(HostProfile::Spare).await;
    let room = HostSettingsChange {
        max_spaces: Some(12),
        ..Default::default()
    };
    configure(&f, room).await;
    owners_space(&f, "prod").await;
    f.server.create(&ada(), routed("adas-box")).await.unwrap();
    f.server
        .create(&carol(), routed("carols-box"))
        .await
        .unwrap();
    f.server.create(&bob(), routed("bobs-box")).await.unwrap();
    let join = |tree: &str, name: &str| pb::CreateHostSpaceRequest {
        tree: tree.into(),
        ..routed(name)
    };
    let here = cua_vmm::tree::overlay_id();
    let before = f.rt.started.lock().unwrap().len();
    for tree in [
        "local:prod".to_string(),
        " local:prod ".into(),
        "local:adas-box".into(),
        "local:carols-box".into(),
        "local:not-there".into(),
        "local:../prod".into(),
        "prod".into(),
        "cua-pool-1".into(),
        format!("{here}/local:prod"),
        format!("{here}/local:carols-box"),
        format!("{here}/{here}/local:prod"),
        "somewhere/local:prod".into(),
        // A tree of another computer is bridged over the owner's mesh.
        "00112233445566aa/local:app".into(),
        "00112233445566aa/local:bobs-box".into(),
        format!("{here}/00112233445566aa/local:app"),
    ] {
        let e = f
            .server
            .create(&bob(), join(&tree, "spy"))
            .await
            .unwrap_err();
        assert_eq!(e.tag(), "permission_denied", "{tree}: {e}");
    }
    assert_eq!(f.rt.started.lock().unwrap().len(), before);

    let tree_of = |f: &Fixture| f.rt.started.lock().unwrap().last().unwrap().tree.clone();
    // Its own Space's.
    f.server
        .create(&bob(), join("local:bobs-box", "bobs-child"))
        .await
        .unwrap();
    assert_eq!(tree_of(&f).as_deref(), Some("local:bobs-box"));
    f.server
        .create(&bob(), join("local:bobs-child", "bobs-other"))
        .await
        .unwrap();
    assert_eq!(
        tree_of(&f).as_deref(),
        Some("local:bobs-box"),
        "its tree, not a new one"
    );
    // The owner joins one of another of its computers; an editor still does
    // not, now that it has a member here.
    let away = "00112233445566aa/local:app";
    f.server
        .create(&ada(), join(away, "adas-member"))
        .await
        .unwrap();
    assert_eq!(tree_of(&f).as_deref(), Some(away));
    for tree in [away, "local:adas-member"] {
        let e = f
            .server
            .create(&bob(), join(tree, "spy"))
            .await
            .unwrap_err();
        assert_denied(&e);
    }
    // Not through a Space of its own that a record puts there, either: not a
    // child of it, nor a fork.
    provided::update_provided(&f.host_dir(), |all| {
        for s in all
            .iter_mut()
            .filter(|s| s.local_space == "local:bobs-other")
        {
            s.tree = "aa00112233445566/local:app".into();
        }
    })
    .unwrap();
    let e = f
        .server
        .create(&bob(), join("local:bobs-other", "spy"))
        .await
        .unwrap_err();
    assert_denied(&e);
    let fork = pb::CreateHostSpaceRequest {
        fork_source: "local:bobs-other".into(),
        ..routed("spy")
    };
    assert_denied(&f.server.create(&bob(), fork).await.unwrap_err());
    // The owner joins its own.
    f.server
        .create(&ada(), join("local:prod", "prod-child"))
        .await
        .unwrap();
    assert_eq!(tree_of(&f).as_deref(), Some("local:prod"));
    // The network outlives its first Space while others are on it: that name
    // is not free for another account.
    f.spaces.delete("local:bobs-box").await.unwrap();
    assert_taken(
        &f.server
            .create(&carol(), routed("bobs-box"))
            .await
            .unwrap_err(),
    );
    f.server.create(&bob(), routed("bobs-box")).await.unwrap();
}

/// Waits until the runtime has `name` (its create is in flight or done).
async fn wait_running(f: &Fixture, name: &str) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !f.rt.running.lock().unwrap().contains_key(name) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{name} never started"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

fn hang(f: &Fixture, on: bool) {
    f.rt.hang.store(on, std::sync::atomic::Ordering::SeqCst);
}

/// A create key is the caller's own word: an editor whose finished Space has
/// the key "prod" does not cancel the owner's create of a Space named so.
#[tokio::test]
async fn an_editors_create_key_never_cancels_the_owners_create() {
    let f = fixture(HostProfile::Spare).await;
    let dummy = pb::CreateHostSpaceRequest {
        create_key: "prod".into(),
        ..routed("dummy")
    };
    f.server.create(&bob(), dummy.clone()).await.unwrap();
    hang(&f, true);
    let spaces = f.spaces.clone();
    let owners = tokio::spawn(async move {
        spaces
            .create(cua_spaces::SpaceCreate {
                image: Some("linux".into()),
                on: Some(cua_sandbox_core::placement::On::Local),
                name: Some("prod".into()),
                wait: Some(true),
                spacesd: Some(true),
                ..Default::default()
            })
            .await
    });
    wait_running(&f, "prod").await;
    // It reaches its own Space of that key, and nothing else.
    let m = f.server.cancel(&bob(), "prod").await.unwrap();
    assert!(m.contains("Deleted local:dummy"), "{m}");
    for what in ["prod", "local:prod"] {
        let m = f.server.cancel(&bob(), what).await.unwrap();
        assert!(m.contains("No create"), "{m}");
    }
    // Nor while a create of its own with that key is in flight.
    let server = f.server.clone();
    let bobs = tokio::spawn(async move { server.create(&bob(), dummy).await });
    wait_running(&f, "dummy").await;
    let m = f.server.cancel(&bob(), "prod").await.unwrap();
    assert!(m.starts_with("Cancelled"), "{m}");
    assert_eq!(bobs.await.unwrap().unwrap_err().tag(), "cancelled");
    assert!(!owners.is_finished(), "the owner's create still runs");
    assert!(f.rt.running.lock().unwrap().contains_key("prod"));
    // The owner cancels it.
    let m = f.server.cancel(&ada(), "prod").await.unwrap();
    assert!(m.starts_with("Cancelled"), "{m}");
    assert_eq!(owners.await.unwrap().unwrap_err().tag(), "cancelled");

    // Nor does the owner's word for a Space of its own reach the editor's.
    hang(&f, false);
    let dummy = pb::CreateHostSpaceRequest {
        create_key: "prod".into(),
        ..routed("dummy")
    };
    f.server.create(&bob(), dummy).await.unwrap();
    owners_space(&f, "prod").await;
    f.server.cancel(&ada(), "prod").await.unwrap();
    let running = f.rt.running.lock().unwrap().clone();
    assert_eq!(running.get("dummy"), Some(&true), "{running:?}");
    assert_eq!(running.get("prod"), Some(&true), "{running:?}");
}

/// A create that joins the relay is cancelled by the machine its account
/// registered, also when it has a create key; another account whose key is
/// that machine's id does not reach it.
#[tokio::test]
async fn a_relay_create_is_cancelled_by_its_machine_by_its_account_only() {
    let f = fixture(HostProfile::Spare).await;
    let machine = "space-bob00031";
    let dummy = pb::CreateHostSpaceRequest {
        create_key: machine.into(),
        ..routed("dummy")
    };
    f.server.create(&carol(), dummy.clone()).await.unwrap();
    let attach = f.register("bob-token", machine).await;
    let ask = pb::CreateHostSpaceRequest {
        image: "linux".into(),
        name: "bobs-box".into(),
        create_key: "bobs-key".into(),
        attach: Some(attach),
        ..Default::default()
    };
    hang(&f, true);
    let server = f.server.clone();
    let bobs = tokio::spawn(async move { server.create(&bob(), ask).await });
    wait_running(&f, "bobs-box").await;

    // Its finished Space, then its create in flight, under the machine's id.
    let m = f.server.cancel(&carol(), machine).await.unwrap();
    assert!(m.contains("Deleted local:dummy"), "{m}");
    let server = f.server.clone();
    let carols = tokio::spawn(async move { server.create(&carol(), dummy).await });
    wait_running(&f, "dummy").await;
    let m = f.server.cancel(&carol(), machine).await.unwrap();
    assert!(m.starts_with("Cancelled"), "{m}");
    assert_eq!(carols.await.unwrap().unwrap_err().tag(), "cancelled");
    for what in [machine, "relay:space-bob00031", "bobs-key", "bobs-box"] {
        let m = f.server.cancel(&carol(), what).await.unwrap();
        assert!(m.contains("No create"), "{what}: {m}");
    }
    assert!(!bobs.is_finished(), "bob's create still runs");
    assert!(f.rt.running.lock().unwrap().contains_key("bobs-box"));

    let m = f
        .server
        .cancel(&bob(), "relay:space-bob00031")
        .await
        .unwrap();
    assert!(m.starts_with("Cancelled"), "{m}");
    assert_eq!(bobs.await.unwrap().unwrap_err().tag(), "cancelled");
    assert!(f.rt.running.lock().unwrap().is_empty());
}

/// Two editors that used one create key, one after the other, each cancel
/// their own Space by it.
#[tokio::test]
async fn editors_with_one_create_key_each_cancel_their_own_space() {
    let f = fixture(HostProfile::Spare).await;
    let ask = |name: &str| pb::CreateHostSpaceRequest {
        create_key: "create-0001".into(),
        ..routed(name)
    };
    f.server.create(&bob(), ask("bobs-box")).await.unwrap();
    f.server.create(&carol(), ask("carols-box")).await.unwrap();
    let m = f.server.cancel(&carol(), "create-0001").await.unwrap();
    assert!(m.contains("Deleted local:carols-box"), "{m}");
    assert_eq!(
        f.rt.running.lock().unwrap().get("bobs-box"),
        Some(&true),
        "bob's stays"
    );
    let m = f.server.cancel(&carol(), "create-0001").await.unwrap();
    assert!(m.contains("No create"), "{m}");
    let m = f.server.cancel(&bob(), "create-0001").await.unwrap();
    assert!(m.contains("Deleted local:bobs-box"), "{m}");
    assert!(provided::load_provided(&f.host_dir()).unwrap().is_empty());
}

/// A registry that never answers.
struct SilentRegistry;

#[async_trait]
impl cua_image::ManifestSource for SilentRegistry {
    async fn manifest(
        &self,
        _: &str,
    ) -> cua_image::Result<(cua_image::manifest::Manifest, String)> {
        std::future::pending().await
    }
    async fn blob(
        &self,
        _: &str,
        _: &cua_image::manifest::Descriptor,
    ) -> cua_image::Result<Vec<u8>> {
        std::future::pending().await
    }
}

/// A create is cancelled while its image is still being looked up.
#[tokio::test]
async fn a_create_is_cancelled_while_its_image_is_read() {
    let f = fixture(HostProfile::Spare).await;
    let server = HostSpacesServer::with_registry(f.spaces.clone(), Arc::new(SilentRegistry));
    let ask = pb::CreateHostSpaceRequest {
        create_key: "k-1".into(),
        ..routed("bobs-box")
    };
    let creating = server.clone();
    let create = tokio::spawn(async move { creating.create(&bob(), ask).await });
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while server.get(&bob()).await.unwrap().creating.is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "never listed");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let m = server.cancel(&carol(), "k-1").await.unwrap();
    assert!(m.contains("No create"), "{m}");
    let m = server.cancel(&bob(), "k-1").await.unwrap();
    assert!(m.starts_with("Cancelled"), "{m}");
    assert_eq!(create.await.unwrap().unwrap_err().tag(), "cancelled");
    assert!(f.rt.started.lock().unwrap().is_empty());
}

/// A record left behind by an editor's Space that was deleted on the machine
/// is not a claim on the owner's new Space of the same name: its token is not
/// handed out and nothing acts on it.
#[tokio::test]
async fn a_stale_record_is_no_claim_on_a_later_space_of_its_name() {
    let f = fixture(HostProfile::Spare).await;
    let ask = pb::CreateHostSpaceRequest {
        create_key: "create-0001".into(),
        ..routed("bobs-box")
    };
    f.server.create(&bob(), ask.clone()).await.unwrap();
    let stale = provided::load_provided(&f.host_dir()).unwrap().remove(0);
    assert!(!stale.sandbox_created_at.is_empty(), "{stale:?}");
    // The same Space, turned off and on, is still the one it was.
    f.server
        .set_power(&bob(), "local:bobs-box", false)
        .await
        .unwrap();
    f.server
        .set_power(&bob(), "local:bobs-box", true)
        .await
        .unwrap();
    f.server.create(&bob(), ask.clone()).await.unwrap();

    f.spaces.delete("local:bobs-box").await.unwrap();
    let token = owners_space(&f, "bobs-box").await;
    let deleted = f.rt.deleted.lock().unwrap().len();
    let leave_record = || {
        provided::update_provided(&f.host_dir(), |all| *all = vec![stale.clone()]).unwrap();
    };

    leave_record();
    assert_taken(&f.server.create(&bob(), ask).await.unwrap_err());
    assert!(
        provided::load_provided(&f.host_dir()).unwrap().is_empty(),
        "the record goes"
    );
    leave_record();
    assert!(f.server.get(&bob()).await.unwrap().spaces.is_empty());
    let id = "local:bobs-box";
    leave_record();
    let e = f.server.delete(&bob(), id).await.unwrap_err();
    assert_eq!(e.tag(), "not_found", "{e}");
    leave_record();
    let m = f.server.cancel(&bob(), "create-0001").await.unwrap();
    assert!(m.contains("No create"), "{m}");
    leave_record();
    let e = f.server.set_egress(&bob(), id, None).await.unwrap_err();
    assert_eq!(e.tag(), "not_found", "{e}");
    leave_record();
    let e = f.server.set_power(&bob(), id, false).await.unwrap_err();
    assert_eq!(e.tag(), "not_found", "{e}");
    leave_record();
    let snap = pb::CreateHostSnapshotRequest {
        space: id.into(),
        name: "loot".into(),
        pin: false,
    };
    let e = f.server.snapshot_create(&bob(), snap).await.unwrap_err();
    assert_eq!(e.tag(), "not_found", "{e}");
    leave_record();
    let fork = pb::CreateHostSpaceRequest {
        fork_source: id.into(),
        ..routed("loot")
    };
    assert_denied(&f.server.create(&bob(), fork).await.unwrap_err());
    leave_record();
    let join = pb::CreateHostSpaceRequest {
        tree: id.into(),
        ..routed("spy")
    };
    assert_denied(&f.server.create(&bob(), join).await.unwrap_err());

    assert_eq!(f.rt.deleted.lock().unwrap().len(), deleted);
    assert_eq!(f.rt.running.lock().unwrap().get("bobs-box"), Some(&true));
    assert_eq!(
        f.spaces.sandboxes().recorded_env_token("bobs-box"),
        Some(token)
    );
}

/// The owner's fork of an editor's Space takes over none of what ties that
/// Space to the editor: not its network, its volumes or its labels. The
/// editor's own fork keeps them.
#[tokio::test]
async fn a_fork_across_accounts_leaves_the_sources_network_and_volumes() {
    let f = fixture(HostProfile::Spare).await;
    f.rt.own_identity
        .store(true, std::sync::atomic::Ordering::SeqCst);
    f.server.create(&bob(), routed("bobs-box")).await.unwrap();
    f.server
        .create(
            &bob(),
            pb::CreateHostSpaceRequest {
                tree: "local:bobs-box".into(),
                ..routed("bobs-child")
            },
        )
        .await
        .unwrap();
    let mounts = vec![mount("bobs-files", "/mnt/files", false)];
    f.spaces
        .registry()
        .set_overlay_volumes("local:bobs-child", mounts.clone())
        .unwrap();
    f.spaces
        .registry()
        .update_meta("local:bobs-child", |m| {
            m.labels.insert("team".into(), "bobs".into());
            m.parent = Some("local:bobs-box".into());
            m.root = Some("local:bobs-box".into());
        })
        .unwrap();
    let fork = |name: &str| pb::CreateHostSpaceRequest {
        fork_source: "local:bobs-child".into(),
        ..routed(name)
    };
    f.server.create(&ada(), fork("adas-copy")).await.unwrap();
    f.server.create(&bob(), fork("bobs-copy")).await.unwrap();

    let tree = |name: &str| {
        let id = format!("local:{name}");
        let all = provided::load_provided(&f.host_dir()).unwrap();
        all.into_iter().find(|s| s.local_space == id).unwrap().tree
    };
    assert_eq!(tree("adas-copy"), "", "a tree of its own");
    assert_eq!(tree("bobs-copy"), "local:bobs-box");
    assert_eq!(*f.rt.apart.lock().unwrap(), vec!["adas-copy".to_string()]);
    let volumes = |name: &str| f.spaces.volume_mounts(&format!("local:{name}")).unwrap();
    assert_eq!(volumes("adas-copy"), vec![], "no mounts of bob's");
    assert_eq!(volumes("bobs-copy"), mounts);
    let meta = |name: &str| {
        f.spaces
            .registry()
            .meta(&format!("local:{name}"))
            .unwrap_or_default()
    };
    let adas = meta("adas-copy");
    assert!(adas.labels.is_empty(), "{:?}", adas.labels);
    assert_eq!((adas.parent, adas.root), (None, None));
    assert_eq!(meta("bobs-copy").root.as_deref(), Some("local:bobs-box"));
}

fn provided_ids(f: &Fixture) -> Vec<String> {
    provided::load_provided(&f.host_dir())
        .unwrap()
        .into_iter()
        .map(|s| s.local_space)
        .collect()
}

/// Waits until the runtime has no instance `name`.
async fn wait_deleted(f: &Fixture, name: &str) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while f.rt.running.lock().unwrap().contains_key(name) {
        assert!(tokio::time::Instant::now() < deadline, "{name} still runs");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// A delete cut off half way (its call timed out) leaves the Space provided:
/// its creator still sees it, it still counts for the limits, and deleting
/// again finishes it instead of saying there is no such Space.
#[tokio::test]
async fn a_delete_cut_off_half_way_is_finished_by_the_next() {
    let f = fixture(HostProfile::Spare).await;
    f.server.create(&bob(), routed("bobs-box")).await.unwrap();
    f.rt.delete_hangs
        .store(true, std::sync::atomic::Ordering::SeqCst);
    tokio::time::timeout(
        std::time::Duration::from_millis(500),
        f.server.delete(&bob(), "local:bobs-box"),
    )
    .await
    .expect_err("cut off");
    assert_eq!(f.rt.running.lock().unwrap().get("bobs-box"), Some(&true));
    assert_eq!(provided_ids(&f), ["local:bobs-box"]);

    f.rt.delete_hangs
        .store(false, std::sync::atomic::Ordering::SeqCst);
    f.server.delete(&bob(), "local:bobs-box").await.unwrap();
    assert!(f.rt.running.lock().unwrap().is_empty());
    assert!(provided_ids(&f).is_empty());
    let deletes: Vec<_> = f
        .audit()
        .into_iter()
        .filter(|(action, _, _)| action == "delete")
        .collect();
    assert_eq!(deletes.len(), 1, "{deletes:?}");
    assert!(deletes[0].1.contains("bob"), "{deletes:?}");
}

/// A direct Space whose delete failed is still provided, on its port.
#[tokio::test]
async fn a_failed_delete_leaves_a_direct_space_reachable() {
    let f = direct_fixture().await;
    let local = HostCaller::local();
    let space = f
        .server
        .create(
            &local,
            pb::CreateHostSpaceRequest {
                image: "linux".into(),
                direct: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    *f.rt.delete_fails.lock().unwrap() = Some("the engine is busy".into());
    let e = f
        .server
        .delete(&local, &space.local_space)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("the engine is busy"), "{e}");
    assert_eq!(provided_ids(&f), [space.local_space.as_str()]);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    cua_spacesd_client::SpacesdClient::connect(
        cua_spacesd_client::ConnectOptions::parse(&format!(
            "http://127.0.0.1:{}",
            space.direct_port
        ))
        .unwrap()
        .token(space.direct_token.clone()),
    )
    .await
    .expect("still forwarded");
}

/// The port of a direct Space closes when the host's owner deletes the Space
/// on the host itself, so a later Space of its name is not on the network.
#[tokio::test]
async fn a_local_delete_closes_the_forwarded_port() {
    let f = direct_fixture().await;
    let space = f
        .server
        .create(
            &HostCaller::local(),
            pb::CreateHostSpaceRequest {
                image: "linux".into(),
                direct: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    f.spaces.delete(&space.local_space).await.unwrap();
    assert!(provided_ids(&f).is_empty());
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while tokio::net::TcpStream::connect(("127.0.0.1", space.direct_port as u16))
        .await
        .is_ok()
    {
        assert!(tokio::time::Instant::now() < deadline, "still open");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// A Space the host cannot record is not left running: nobody could list or
/// delete it, and it would count for no limit.
#[tokio::test]
async fn a_create_that_cannot_be_recorded_leaves_no_space() {
    let f = fixture(HostProfile::Spare).await;
    let file = provided::provided_path(&f.host_dir());
    *f.rt.spoils.lock().unwrap() = Some(file.clone());
    f.server
        .create(&bob(), routed("bobs-box"))
        .await
        .unwrap_err();
    assert_eq!(f.rt.started.lock().unwrap().len(), 1, "it was made");
    assert!(f.rt.running.lock().unwrap().is_empty(), "left running");
    std::fs::remove_file(file).unwrap();
    f.server.create(&bob(), routed("bobs-box")).await.unwrap();
}

/// A create whose caller goes away once the Space is made, but before the
/// host records it, is undone like one that goes away earlier.
#[tokio::test]
async fn a_create_whose_caller_goes_away_before_it_is_recorded_leaves_no_space() {
    let f = fixture(HostProfile::Spare).await;
    let attach = f.register("bob-token", "space-bob00031").await;
    let who = bob();
    let create = f.server.create(
        &who,
        pb::CreateHostSpaceRequest {
            image: "linux".into(),
            name: "bobs-box".into(),
            attach: Some(attach),
            ..Default::default()
        },
    );
    // Made: the local create is over, and the Space joins the relay next.
    let made = async {
        while f
            .spaces
            .registry()
            .meta("local:bobs-box")
            .is_none_or(|m| m.created_at_unix == 0)
        {
            tokio::task::yield_now().await;
        }
    };
    tokio::select! {
        biased;
        () = made => {}
        r = create => panic!("not cut off: {r:?}"),
    }
    assert!(provided_ids(&f).is_empty(), "not recorded yet");
    wait_deleted(&f, "bobs-box").await;
}

fn fork_of_bobs_box(name: &str) -> pb::CreateHostSpaceRequest {
    pb::CreateHostSpaceRequest {
        fork_source: "local:bobs-box".into(),
        ..routed(name)
    }
}

/// The same for a fork, while its egress policy is applied.
#[tokio::test]
async fn a_fork_whose_caller_goes_away_before_its_egress_policy_leaves_no_space() {
    let f = fixture(HostProfile::Spare).await;
    f.server.create(&bob(), routed("bobs-box")).await.unwrap();
    f.rt.egress_hangs
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let closed = pb::CreateHostSpaceRequest {
        egress: Some(pb::HostEgressPolicy {
            deny: vec!["0.0.0.0/0".into()],
            ..Default::default()
        }),
        ..fork_of_bobs_box("copy")
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        f.server.create(&bob(), closed),
    )
    .await
    .expect_err("cut off");
    wait_deleted(&f, "copy").await;
    assert_eq!(f.rt.running.lock().unwrap().get("bobs-box"), Some(&true));
    assert_eq!(provided_ids(&f), ["local:bobs-box"]);
}

/// And while the fork boots.
#[tokio::test]
async fn a_fork_whose_caller_goes_away_while_it_boots_leaves_no_space() {
    let f = fixture(HostProfile::Spare).await;
    f.server.create(&bob(), routed("bobs-box")).await.unwrap();
    // A guest that takes connections and answers only once the caller left.
    let slow = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    *f.rt.other_port.lock().unwrap() = Some(slow.local_addr().unwrap().port());
    let (answer, answers) = tokio::sync::watch::channel(false);
    let guest = f.rt.port;
    tokio::spawn(async move {
        while let Ok((mut from, _)) = slow.accept().await {
            let mut answers = answers.clone();
            tokio::spawn(async move {
                answers.wait_for(|on| *on).await.unwrap();
                let mut to = tokio::net::TcpStream::connect(("127.0.0.1", guest))
                    .await
                    .unwrap();
                let _ = tokio::io::copy_bidirectional(&mut from, &mut to).await;
            });
        }
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        f.server.create(&bob(), fork_of_bobs_box("copy")),
    )
    .await
    .expect_err("cut off");
    assert!(f.rt.running.lock().unwrap().contains_key("copy"));
    answer.send(true).unwrap();
    wait_deleted(&f, "copy").await;
    assert_eq!(f.rt.running.lock().unwrap().get("bobs-box"), Some(&true));
    assert_eq!(provided_ids(&f), ["local:bobs-box"]);
}

/// A create whose answer is lost on the way may have finished on the host:
/// the client has the host remove the Space before it takes its relay entry,
/// the only handle on it, away.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_create_whose_answer_is_lost_leaves_no_space_on_the_host() {
    let f = fixture(HostProfile::Spare).await;
    let (_host, spaces, _other) = client_fixture(&f).await;
    f.rt.lose_answers
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let e = spaces
        .create(on_host("Mac mini (spare)"))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("connection reset"), "{e}");
    assert_eq!(f.rt.started.lock().unwrap().len(), 1, "the host made it");
    assert!(f.rt.running.lock().unwrap().is_empty(), "left running");
    assert!(provided_ids(&f).is_empty());
    assert!(provided_machines(&f).await.is_empty(), "no ghost Space");

    // The host cannot remove it now: it stays listed, to be deleted later.
    *f.rt.delete_fails.lock().unwrap() = Some("the engine is busy".into());
    spaces
        .create(on_host("Mac mini (spare)"))
        .await
        .unwrap_err();
    let left = provided_machines(&f).await;
    assert_eq!(left.len(), 1, "{left:?}");
    *f.rt.delete_fails.lock().unwrap() = None;
    spaces.delete(&format!("relay:{}", left[0])).await.unwrap();
    assert!(f.rt.running.lock().unwrap().is_empty());
    assert!(provided_machines(&f).await.is_empty());
}

/// A Space its host already deleted (the answer to an earlier delete was
/// lost) can be deleted here too, instead of being refused for ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_its_direct_host_no_longer_has_is_deleted_here() {
    let f = fixture(HostProfile::Spare).await;
    let (host, spaces, _other) = client_fixture(&f).await;
    let id = "direct:127.0.0.1:41001";
    let registry = spaces.registry();
    registry
        .upsert_direct_host("Mac mini (spare)", &format!("relay:{host}"))
        .unwrap();
    registry
        .update_direct_hosts(|hosts| {
            hosts[0].spaces.insert(id.into(), "local:gone".into());
        })
        .unwrap();
    let message = spaces.delete(id).await.unwrap();
    assert!(message.contains("no longer has local:gone"), "{message}");
    assert!(registry.direct_host_of(id).unwrap().is_none());
}
