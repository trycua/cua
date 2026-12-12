// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Cancelling a create (`Spaces::cancel_create`) against fakes: a local
//! runtime whose boot never finishes and Cua Cloud's fake control plane.
//! What the create made is removed, nothing else is, and a second cancel
//! (or one after a daemon restart) is harmless.

use async_trait::async_trait;
use cua_sandbox_core::placement::On;
use cua_sandbox_core::{
    InstanceStatus, LocalEndpoints, LocalInstance, LocalRuntime, LocalStartSpec, LocalSummary,
    RuntimeError,
};
use cua_spaces::{CancelState, SpaceCreate, Spaces};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A runtime whose instances boot forever (a download or boot a cancel
/// cuts off): `start` records the instance, then never returns.
#[derive(Default)]
struct HangingRuntime {
    running: Mutex<BTreeMap<String, bool>>,
    deleted: Mutex<Vec<String>>,
    specs: Mutex<Vec<LocalStartSpec>>,
    /// `start` returns at once (the instance is up), and its cua-spacesd
    /// never answers: the create waits to connect.
    boots: std::sync::atomic::AtomicBool,
    /// The guest port: a listener that accepts and never answers (the
    /// readiness probe passes, the cua-spacesd handshake does not).
    port: std::sync::atomic::AtomicU16,
}

#[async_trait]
impl LocalRuntime for HangingRuntime {
    fn backend(&self) -> String {
        "fake".into()
    }
    async fn start(&self, spec: &LocalStartSpec) -> Result<LocalInstance, RuntimeError> {
        use cua_sandbox_core::progress::{Phase, Progress, Transfer, report};
        self.specs.lock().unwrap().push(spec.clone());
        self.running.lock().unwrap().insert(spec.name.clone(), true);
        report(Progress::phase(Phase::Pulling).bytes(Transfer {
            done: 1,
            total: 10,
            per_second: None,
        }));
        if self.boots.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(LocalInstance {
                name: spec.name.clone(),
                backend: "fake".into(),
                status: InstanceStatus::Running,
                endpoints: self.endpoints(&spec.name).await?,
            });
        }
        std::future::pending::<()>().await;
        unreachable!()
    }
    async fn stop(&self, _name: &str) -> Result<(), RuntimeError> {
        Ok(())
    }
    async fn resume(&self, name: &str) -> Result<LocalInstance, RuntimeError> {
        Err(RuntimeError::NotFound(name.into()))
    }
    async fn list(&self) -> Result<Vec<LocalSummary>, RuntimeError> {
        Ok(vec![])
    }
    async fn status(&self, name: &str) -> Result<InstanceStatus, RuntimeError> {
        match self.running.lock().unwrap().get(name) {
            Some(_) => Ok(InstanceStatus::Running),
            None => Err(RuntimeError::NotFound(name.into())),
        }
    }
    async fn delete(&self, name: &str) -> Result<(), RuntimeError> {
        self.deleted.lock().unwrap().push(name.into());
        match self.running.lock().unwrap().remove(name) {
            Some(_) => Ok(()),
            None => Err(RuntimeError::NotFound(name.into())),
        }
    }
    async fn endpoints(&self, _name: &str) -> Result<LocalEndpoints, RuntimeError> {
        // cua-spacesd never answers there.
        let port = match self.port.load(std::sync::atomic::Ordering::SeqCst) {
            0 => 9,
            p => p,
        };
        Ok(LocalEndpoints {
            host: "127.0.0.1".into(),
            ports: [(3211u16, port)].into(),
            ..Default::default()
        })
    }
}

struct Env {
    _reg: tempfile::TempDir,
    _state: tempfile::TempDir,
    rt: Arc<HangingRuntime>,
    spaces: Spaces,
}

fn env() -> Env {
    let reg = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let rt = Arc::new(HangingRuntime::default());
    let spaces = Spaces::builder()
        .home(reg.path())
        .sandboxes(
            cua_sandbox_core::Sandboxes::builder()
                .local(rt.clone())
                .state_dir(state.path())
                .build(),
        )
        .build();
    Env {
        _reg: reg,
        _state: state,
        rt,
        spaces,
    }
}

fn local(name: Option<&str>, create_id: &str) -> SpaceCreate {
    SpaceCreate {
        on: Some(On::Local),
        image: Some("cua-e2e-local/linux:docker-local-arm64".into()),
        spacesd: Some(true),
        name: name.map(str::to_string),
        create_id: Some(create_id.into()),
        gpu: Some("auto".into()),
        ..Default::default()
    }
}

async fn until(what: &str, f: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(tokio::time::Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn journals(spaces: &Spaces) -> usize {
    std::fs::read_dir(spaces.home_dir().join("creating"))
        .map(|d| d.count())
        .unwrap_or(0)
}

#[tokio::test]
async fn a_cancelled_local_create_removes_what_it_made_once() {
    let e = env();
    // Progress names the Space (so a UI can cancel it) and carries bytes.
    let heard: Arc<Mutex<Vec<cua_spaces::CreateProgress>>> = Arc::default();
    let h = heard.clone();
    let mut opts = local(None, "pending:1");
    opts.progress = Some(cua_spaces::ProgressSink::new(move |p| {
        h.lock().unwrap().push(p.clone())
    }));
    let spaces = e.spaces.clone();
    let create = tokio::spawn(async move { spaces.create(opts).await });
    until("the instance exists", || {
        !e.rt.running.lock().unwrap().is_empty()
    })
    .await;
    let name = e.rt.running.lock().unwrap().keys().next().cloned().unwrap();
    let id = format!("local:{name}");
    assert_eq!(journals(&e.spaces), 1, "a journal while it runs");
    assert_eq!(
        e.rt.specs.lock().unwrap()[0].gpu.as_deref(),
        Some("auto"),
        "the GPU option reaches the runtime"
    );
    // By the caller's own key.
    let o = e.spaces.cancel_create("pending:1").await.unwrap();
    assert_eq!(o.state, CancelState::Cancelled, "{o:?}");
    assert_eq!(o.id, id);
    assert!(
        o.message.contains("removed its VM or container"),
        "{}",
        o.message
    );
    assert!(
        o.message.contains("finished image layers stay"),
        "{}",
        o.message
    );
    let err = create.await.unwrap().unwrap_err();
    assert_eq!(err.tag(), "cancelled", "{err}");
    assert!(
        e.rt.running.lock().unwrap().is_empty(),
        "the instance is gone"
    );
    assert_eq!(journals(&e.spaces), 0, "the journal is gone");
    assert!(e.spaces.list().unwrap().is_empty(), "nothing registered");
    {
        let heard = heard.lock().unwrap();
        assert!(heard.iter().all(|p| p.target == id), "{heard:?}");
        assert!(heard.iter().any(|p| p.bytes.is_some_and(|b| b.total == 10)));
    }
    // Twice: nothing left to do.
    let again = e.spaces.cancel_create(&id).await.unwrap();
    assert_eq!(again.state, CancelState::NotCreating);
}

/// A create under a name in use is cancelled without touching what had
/// that name; a create dropped mid-way (a closed request) is cleaned up
/// the same way as a cancelled one.
#[tokio::test]
async fn a_cancel_never_removes_what_existed_and_a_drop_cleans_up() {
    let e = env();
    e.rt.running.lock().unwrap().insert("theirs".into(), true);
    e.spaces
        .registry()
        .upsert(
            cua_proto::daemon::v1::Space {
                id: "local:theirs".into(),
                ..Default::default()
            },
            Default::default(),
        )
        .unwrap();
    let spaces = e.spaces.clone();
    let create = tokio::spawn(async move { spaces.create(local(Some("theirs"), "p2")).await });
    until("the create runs", || e.rt.specs.lock().unwrap().len() == 1).await;
    let o = e.spaces.cancel_create("theirs").await.unwrap();
    assert_eq!(o.state, CancelState::Cancelled);
    assert!(o.message.contains("existed before"), "{}", o.message);
    assert!(create.await.unwrap().is_err());
    assert!(e.rt.running.lock().unwrap().contains_key("theirs"));
    assert!(e.spaces.registry().get("local:theirs").unwrap().is_some());

    assert!(e.rt.deleted.lock().unwrap().is_empty());

    // Dropped: the future goes away without a cancel.
    let spaces = e.spaces.clone();
    let dropped = tokio::spawn(async move { spaces.create(local(Some("dropme"), "p3")).await });
    until("the instance exists", || {
        e.rt.running.lock().unwrap().contains_key("dropme")
    })
    .await;
    dropped.abort();
    let _ = dropped.await;
    until("the dropped create is cleaned up", || {
        !e.rt.running.lock().unwrap().contains_key("dropme") && journals(&e.spaces) == 0
    })
    .await;
}

/// A create a dead process left (a daemon restart mid-create) is undone by
/// a cancel from the next one, and by the recovery when it was cancelled.
#[tokio::test]
async fn a_cancel_after_a_restart_undoes_the_journal() {
    let e = env();
    let dead_pid = {
        let mut c = std::process::Command::new("true").spawn().unwrap();
        let pid = c.id();
        c.wait().unwrap();
        pid
    };
    let dir = e.spaces.home_dir().join("creating");
    std::fs::create_dir_all(&dir).unwrap();
    let journal = |name: &str, fresh: bool| {
        std::fs::write(
            dir.join(format!("{name}.json")),
            serde_json::json!({
                "name": name, "token": "t0k", "pid": dead_pid, "spacesd": true, "started": 0,
                "kind": "local", "id": format!("local:{name}"), "create_id": format!("app:{name}"),
                "made": [{"type": "local_sandbox", "name": name, "fresh": fresh}],
            })
            .to_string(),
        )
        .unwrap();
        e.rt.running.lock().unwrap().insert(name.into(), true);
    };
    journal("orphan", true);
    let o = e.spaces.cancel_create("app:orphan").await.unwrap();
    assert_eq!(o.state, CancelState::Cancelled, "{o:?}");
    assert!(!e.rt.running.lock().unwrap().contains_key("orphan"));
    assert!(!dir.join("orphan.json").exists());
    // A cancel marker left for a process that then died: the recovery
    // preserves both resources and evidence instead of replaying cancellation.
    journal("marked", true);
    std::fs::write(dir.join("marked.cancel"), b"cancel\n").unwrap();
    journal("borrowed", false);
    std::fs::write(dir.join("borrowed.cancel"), b"cancel\n").unwrap();
    let got = e
        .spaces
        .recover_interrupted_creates(Duration::from_secs(1))
        .await;
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(e.rt.running.lock().unwrap().contains_key("marked"));
    assert!(e.rt.running.lock().unwrap().contains_key("borrowed"));
    assert!(
        got.iter()
            .all(|r| matches!(r.outcome, cua_spaces::RecoveryOutcome::Failed(_)))
    );
    for name in ["marked", "borrowed"] {
        assert!(dir.join(format!("{name}.json")).exists());
        assert!(dir.join(format!("{name}.cancel")).exists());
    }
    assert_eq!(e.rt.deleted.lock().unwrap().as_slice(), ["orphan"]);

    // Once the retained sandbox is gone (removed by hand, or never started),
    // the next recovery retires its journal and marker instead of reporting
    // it again on every restart. One whose sandbox still exists stays.
    e.rt.running.lock().unwrap().remove("marked");
    let got = e
        .spaces
        .recover_interrupted_creates(Duration::from_secs(1))
        .await;
    let outcome = |id: &str| got.iter().find(|r| r.id == id).map(|r| r.outcome.clone());
    assert_eq!(
        outcome("local:marked"),
        Some(cua_spaces::RecoveryOutcome::NothingLeft),
        "{got:?}"
    );
    assert!(matches!(
        outcome("local:borrowed"),
        Some(cua_spaces::RecoveryOutcome::Failed(_))
    ));
    assert!(!dir.join("marked.json").exists());
    assert!(!dir.join("marked.cancel").exists());
    assert!(dir.join("borrowed.json").exists());
    assert!(e.rt.running.lock().unwrap().contains_key("borrowed"));
    assert_eq!(e.rt.deleted.lock().unwrap().as_slice(), ["orphan"]);
}

/// Cancelled after the instance is up, while the create waits for its
/// cua-spacesd: the Spaces layer removes the instance it made.
#[tokio::test]
async fn a_cancel_while_connecting_removes_the_running_instance() {
    let e = env();
    e.rt.boots.store(true, std::sync::atomic::Ordering::SeqCst);
    // Accepts (the TCP probe passes) and never speaks (no handshake).
    let mute = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    e.rt.port.store(
        mute.local_addr().unwrap().port(),
        std::sync::atomic::Ordering::SeqCst,
    );
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((sock, _)) = mute.accept().await {
            held.push(sock);
        }
    });
    let spaces = e.spaces.clone();
    let mut opts = local(Some("connecting"), "p4");
    opts.timeout = Some(Duration::from_secs(120));
    let create = tokio::spawn(async move { spaces.create(opts).await });
    until("the instance runs", || {
        e.rt.running.lock().unwrap().contains_key("connecting")
    })
    .await;
    // Past the start and the probe: the sandbox layer's create has
    // returned, the Spaces layer waits for the handshake.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let o = e.spaces.cancel_create("p4").await.unwrap();
    assert_eq!(o.state, CancelState::Cancelled, "{o:?}");
    assert!(
        o.message.contains("removed its VM or container"),
        "{}",
        o.message
    );
    assert!(create.await.unwrap().is_err());
    assert!(!e.rt.running.lock().unwrap().contains_key("connecting"));
    assert_eq!(journals(&e.spaces), 0);
}

/// A create given the name of a Space that already runs (its cua-spacesd
/// answers another token, so readiness and the handshake fail) never
/// deletes it: only what a create made is its to remove.
#[tokio::test]
async fn a_failed_create_never_deletes_an_existing_space_of_that_name() {
    let e = env();
    e.rt.boots.store(true, std::sync::atomic::Ordering::SeqCst);
    let mute = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    e.rt.port.store(
        mute.local_addr().unwrap().port(),
        std::sync::atomic::Ordering::SeqCst,
    );
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((sock, _)) = mute.accept().await {
            held.push(sock);
        }
    });
    let name = "space-0123456789";
    e.rt.running.lock().unwrap().insert(name.into(), true);
    e.spaces
        .registry()
        .upsert(
            cua_proto::daemon::v1::Space {
                id: format!("local:{name}"),
                ..Default::default()
            },
            Default::default(),
        )
        .unwrap();
    let mut opts = local(Some(name), "p5");
    opts.timeout = Some(Duration::from_secs(3));
    let err = e.spaces.create(opts).await.unwrap_err();
    assert_eq!(err.tag(), "timeout", "{err}");
    assert!(
        e.spaces
            .registry()
            .get(&format!("local:{name}"))
            .unwrap()
            .is_some()
    );
    assert!(e.rt.running.lock().unwrap().contains_key(name));
    assert!(
        e.rt.deleted.lock().unwrap().is_empty(),
        "{:?}",
        e.rt.deleted.lock().unwrap()
    );
}

// ---------------------------------------------------------------------------
// A create in the user's own cloud (`--on aws`): the journal records the
// sandbox before the provider is called, so a cancel (or a client that died)
// reconciles the provider's record and terminates the instance it launched.
// ---------------------------------------------------------------------------

mod cloud {
    use super::*;
    use cua_host::testing::FakeRelay;
    use cua_image::testing::FakeRegistry;
    use cua_sandbox_core::{
        ImageMode, PortExposure, Provider, ProviderCapabilities, ProviderCreate, ProviderInstance,
        RunKind, Sandboxes, ServiceEndpoint, Status,
    };
    use cua_spaces::RelayAccount;
    use std::sync::atomic::{AtomicBool, Ordering};

    const MACHINE: &str = "0123abcd4567ef89";

    /// A cloud whose create launches its instance and then waits forever for
    /// the guest: what a cancel lands in the middle of.
    struct Cloud {
        launched: AtomicBool,
        instance: Mutex<Option<ProviderInstance>>,
        aborted: Mutex<Vec<String>>,
        began: Mutex<Vec<u64>>,
        creates: Mutex<usize>,
    }

    impl Cloud {
        fn new() -> Arc<Self> {
            Arc::new(Cloud {
                launched: AtomicBool::new(false),
                instance: Mutex::new(None),
                aborted: Mutex::new(Vec::new()),
                began: Mutex::new(Vec::new()),
                creates: Mutex::new(0),
            })
        }
    }

    #[async_trait]
    impl Provider for Cloud {
        fn name(&self) -> &'static str {
            "aws"
        }
        fn joins_relay(&self) -> bool {
            true
        }
        fn keeps_internet_only(&self) -> bool {
            true
        }
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                kinds: vec![RunKind::Container],
                runtime: "fake",
                arches: vec!["amd64"],
                image_mode: ImageMode::Direct,
                ports: PortExposure::None,
                command: true,
                env_to_entrypoint: false,
                private_registry: false,
                suspend: false,
                max_cpus: None,
                max_memory_mb: None,
                credential_env: &[],
                gpus: vec![],
            }
        }
        fn check_configured(&self) -> cua_sandbox_core::Result<()> {
            Ok(())
        }
        async fn create(
            &self,
            spec: &ProviderCreate,
        ) -> cua_sandbox_core::Result<ProviderInstance> {
            *self.creates.lock().unwrap() += 1;
            let mut instance = ProviderInstance::new("fake-instance", &spec.name, Status::Running);
            instance.details.insert(
                cua_sandbox_core::byoc::DETAIL_RELAY_MACHINE.into(),
                MACHINE.into(),
            );
            *self.instance.lock().unwrap() = Some(instance);
            self.launched.store(true, Ordering::SeqCst);
            std::future::pending::<()>().await;
            unreachable!()
        }
        async fn get(&self, _: &str) -> cua_sandbox_core::Result<ProviderInstance> {
            self.instance
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| cua_sandbox_core::Error::NotFound("fake-instance".into()))
        }
        async fn list(&self) -> cua_sandbox_core::Result<Vec<ProviderInstance>> {
            Ok(self.instance.lock().unwrap().clone().into_iter().collect())
        }
        async fn delete(&self, _: &str) -> cua_sandbox_core::Result<()> {
            *self.instance.lock().unwrap() = None;
            Ok(())
        }
        async fn abort_create(&self, name: &str) -> cua_sandbox_core::Result<()> {
            self.aborted.lock().unwrap().push(name.into());
            *self.instance.lock().unwrap() = None;
            Ok(())
        }
        async fn abort_create_since(&self, name: &str, since: u64) -> cua_sandbox_core::Result<()> {
            self.began.lock().unwrap().push(since);
            self.abort_create(name).await
        }
        fn endpoint(
            &self,
            _: &ProviderInstance,
            _: u16,
        ) -> cua_sandbox_core::Result<ServiceEndpoint> {
            panic!("no guest endpoint needed")
        }
    }

    struct Env {
        _home: tempfile::TempDir,
        _state: tempfile::TempDir,
        _relay: FakeRelay,
        cloud: Arc<Cloud>,
        spaces: Spaces,
    }

    async fn env() -> Env {
        // The image resolves hermetically, as in `cloud_discovery.rs`.
        let mut registry = FakeRegistry::default();
        registry.index("ghcr.io/example/cloud:1", &["amd64"], false, None);
        cua_image::resolve::set_source(Some(Arc::new(registry)));
        let relay = FakeRelay::start().await;
        relay.add_account("acct-token", "owner-id", None);
        let home = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let cloud = Cloud::new();
        let sandboxes = Sandboxes::builder()
            .provider(cloud.clone())
            .state_dir(state.path())
            .build();
        let spaces = Spaces::builder()
            .home(home.path())
            .sandboxes(sandboxes)
            .relay(RelayAccount::new(
                &relay.url,
                Arc::new(cua_host::relay::StaticToken("acct-token".into())),
            ))
            .build();
        Env {
            _home: home,
            _state: state,
            _relay: relay,
            cloud,
            spaces,
        }
    }

    fn cloud_create(name: &str, create_id: &str) -> SpaceCreate {
        SpaceCreate {
            on: Some(On::Provider("aws".into())),
            image: Some("ghcr.io/example/cloud:1".into()),
            name: Some(name.into()),
            create_id: Some(create_id.into()),
            ..Default::default()
        }
    }

    /// A journal a process that died mid-create left: the create recorded the
    /// cloud sandbox it was making, then never finished.
    fn orphan_journal(spaces: &Spaces, name: &str) {
        orphan_journal_at(spaces, name, 0)
    }

    /// The same, for a create that began at `started` (unix seconds); `fresh`
    /// says whether the cloud had the name before.
    fn orphan_journal_fresh(spaces: &Spaces, name: &str, started: u64, fresh: bool) {
        let dead_pid = {
            let mut c = std::process::Command::new("true").spawn().unwrap();
            let pid = c.id();
            c.wait().unwrap();
            pid
        };
        let dir = spaces.home_dir().join("creating");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("other.{name}.json")),
            serde_json::json!({
                "name": name, "token": "", "pid": dead_pid, "spacesd": true, "started": started,
                "kind": "host", "id": "", "create_id": format!("app:{name}"),
                "made": [{"type": "cloud_sandbox", "provider": "aws", "name": name, "fresh": fresh}],
            })
            .to_string(),
        )
        .unwrap();
    }

    /// The same, for a create that began at `started` (unix seconds).
    fn orphan_journal_at(spaces: &Spaces, name: &str, started: u64) {
        orphan_journal_fresh(spaces, name, started, true)
    }

    /// Ctrl-C after the instance launched but before the create returned:
    /// the provider's record of the instance is reconciled and terminated.
    #[tokio::test]
    async fn a_cancel_during_a_cloud_create_terminates_the_launched_instance() {
        let e = env().await;
        let spaces = e.spaces.clone();
        let create =
            tokio::spawn(async move { spaces.create(cloud_create("cloud-cancel", "p6")).await });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !e.cloud.launched.load(Ordering::SeqCst) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the instance never launched"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let o = e.spaces.cancel_create("p6").await.unwrap();
        assert_eq!(o.state, CancelState::Cancelled, "{o:?}");
        assert!(
            o.message.contains("removed its cloud instance"),
            "{}",
            o.message
        );
        assert_eq!(*e.cloud.aborted.lock().unwrap(), ["cloud-cancel"]);
        assert!(
            e.cloud.instance.lock().unwrap().is_none(),
            "the instance is gone"
        );
        assert_eq!(journals(&e.spaces), 0, "the journal is gone");
        let err = create.await.unwrap().unwrap_err();
        assert_eq!(err.tag(), "cancelled", "{err}");
    }

    /// `cua spaces cancel` after the client was killed: the journal the dead
    /// process left is reconciled against the provider's record.
    #[tokio::test]
    async fn a_cancel_after_a_dead_client_terminates_the_recorded_cloud_instance() {
        let e = env().await;
        orphan_journal(&e.spaces, "leftover");
        *e.cloud.instance.lock().unwrap() = Some(ProviderInstance::new(
            "fake-instance",
            "leftover",
            Status::Running,
        ));
        let o = e.spaces.cancel_create("app:leftover").await.unwrap();
        assert_eq!(o.state, CancelState::Cancelled, "{o:?}");
        assert_eq!(*e.cloud.aborted.lock().unwrap(), ["leftover"]);
        assert!(e.cloud.instance.lock().unwrap().is_none());
        assert_eq!(journals(&e.spaces), 0);
    }

    /// The undo tells the provider when the create began, so an instance of
    /// the same name that existed before it is not this create's to remove.
    #[tokio::test]
    async fn undoing_a_cloud_create_tells_the_provider_when_it_began() {
        let e = env().await;
        orphan_journal_at(&e.spaces, "aged", 1_700_000_123);
        *e.cloud.instance.lock().unwrap() = Some(ProviderInstance::new(
            "fake-instance",
            "aged",
            Status::Running,
        ));
        let o = e.spaces.cancel_create("app:aged").await.unwrap();
        assert_eq!(o.state, CancelState::Cancelled, "{o:?}");
        assert_eq!(*e.cloud.began.lock().unwrap(), [1_700_000_123]);
    }

    /// The sandbox state the cloud create saved for its instance goes with
    /// it (a local Space of the same name, above, does not).
    #[tokio::test]
    async fn undoing_a_cloud_create_deletes_the_sandbox_state_of_its_provider() {
        let e = env().await;
        e.spaces
            .sandboxes()
            .state()
            .save(&cua_sandbox_core::SandboxState::Local(
                cua_sandbox_core::LocalState {
                    name: "cloud-saved".into(),
                    runtime_type: "aws".into(),
                    ..Default::default()
                },
            ))
            .unwrap();
        orphan_journal(&e.spaces, "cloud-saved");
        *e.cloud.instance.lock().unwrap() = Some(ProviderInstance::new(
            "fake-instance",
            "cloud-saved",
            Status::Running,
        ));
        let o = e.spaces.cancel_create("app:cloud-saved").await.unwrap();
        assert_eq!(o.state, CancelState::Cancelled, "{o:?}");
        assert!(
            e.spaces.sandboxes().state().load("cloud-saved").is_none(),
            "the cloud sandbox's saved state is gone"
        );
    }

    /// A local Space of the same name is not a cancelled cloud create's to
    /// remove: its sandbox state stays.
    #[tokio::test]
    async fn undoing_a_cloud_create_leaves_a_local_space_of_the_same_name_alone() {
        let e = env().await;
        e.spaces
            .sandboxes()
            .state()
            .save(&cua_sandbox_core::SandboxState::Local(
                cua_sandbox_core::LocalState {
                    name: "shared".into(),
                    runtime_type: "docker".into(),
                    ..Default::default()
                },
            ))
            .unwrap();
        orphan_journal(&e.spaces, "shared");
        *e.cloud.instance.lock().unwrap() = Some(ProviderInstance::new(
            "fake-instance",
            "shared",
            Status::Running,
        ));
        let o = e.spaces.cancel_create("app:shared").await.unwrap();
        assert_eq!(o.state, CancelState::Cancelled, "{o:?}");
        assert_eq!(*e.cloud.aborted.lock().unwrap(), ["shared"]);
        assert!(e.cloud.instance.lock().unwrap().is_none());
        assert!(
            e.spaces.sandboxes().state().load("shared").is_some(),
            "the local Space of that name stays"
        );
    }

    /// A cloud sandbox of that name existed before this create: the
    /// provider's undo reconciles by name, so it must not end it, and its
    /// saved state stays.
    #[tokio::test]
    async fn undoing_a_cloud_create_leaves_a_cloud_sandbox_that_came_before_alone() {
        let e = env().await;
        e.spaces
            .sandboxes()
            .state()
            .save(&cua_sandbox_core::SandboxState::Local(
                cua_sandbox_core::LocalState {
                    name: "dup".into(),
                    runtime_type: "aws".into(),
                    ..Default::default()
                },
            ))
            .unwrap();
        orphan_journal_fresh(&e.spaces, "dup", 1_700_000_000, false);
        *e.cloud.instance.lock().unwrap() = Some(ProviderInstance::new(
            "older-instance",
            "dup",
            Status::Running,
        ));
        let o = e.spaces.cancel_create("app:dup").await.unwrap();
        assert_eq!(o.state, CancelState::Cancelled, "{o:?}");
        assert!(o.message.contains("existed before"), "{}", o.message);
        assert!(
            e.cloud.aborted.lock().unwrap().is_empty(),
            "the sandbox that came before is not this create's to end"
        );
        assert_eq!(
            e.cloud
                .instance
                .lock()
                .unwrap()
                .as_ref()
                .map(|i| i.id.as_str()),
            Some("older-instance"),
            "it still runs"
        );
        assert!(
            e.spaces.sandboxes().state().load("dup").is_some(),
            "its saved state stays"
        );
    }

    /// The create itself decides whether the cloud had the name: a named
    /// create over an existing sandbox journals that, so its cancel leaves
    /// it alone instead of deleting the provider's sandbox of that name.
    #[tokio::test]
    async fn a_named_cloud_create_over_an_existing_sandbox_is_not_reconciled() {
        let e = env().await;
        *e.cloud.instance.lock().unwrap() = Some(ProviderInstance::new(
            "older-instance",
            "kept",
            Status::Running,
        ));
        let spaces = e.spaces.clone();
        let create = tokio::spawn(async move { spaces.create(cloud_create("kept", "p8")).await });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !e.cloud.launched.load(Ordering::SeqCst) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the instance never launched"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let o = e.spaces.cancel_create("p8").await.unwrap();
        assert_eq!(o.state, CancelState::Cancelled, "{o:?}");
        assert!(o.message.contains("existed before"), "{}", o.message);
        assert!(
            e.cloud.aborted.lock().unwrap().is_empty(),
            "{:?}",
            e.cloud.aborted.lock().unwrap()
        );
        let err = create.await.unwrap().unwrap_err();
        assert_eq!(err.tag(), "cancelled", "{err}");
    }

    /// A daemon's next start recovers the same journal.
    #[tokio::test]
    async fn a_restart_recovers_the_cloud_instance_a_dead_client_left() {
        let e = env().await;
        orphan_journal(&e.spaces, "recovered");
        *e.cloud.instance.lock().unwrap() = Some(ProviderInstance::new(
            "fake-instance",
            "recovered",
            Status::Running,
        ));
        let got = e
            .spaces
            .recover_interrupted_creates(Duration::from_secs(1))
            .await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(*e.cloud.aborted.lock().unwrap(), ["recovered"]);
        assert!(e.cloud.instance.lock().unwrap().is_none());
        assert_eq!(journals(&e.spaces), 0);
        assert_eq!(*e.cloud.creates.lock().unwrap(), 0, "nothing new was made");
    }
}
