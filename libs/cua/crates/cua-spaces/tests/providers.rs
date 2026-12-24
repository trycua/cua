//! Local provisioning against fakes: a fake local runtime and
//! `cua_spacesd_client::testing::MockServer` as the guest's spacesd.

use async_trait::async_trait;
use cua_sandbox_core::placement::On;
use cua_sandbox_core::{
    InstanceStatus, LocalEndpoints, LocalInstance, LocalRuntime, LocalStartSpec, LocalSummary,
    RuntimeError,
};
use cua_spaces::{SpaceCreate, Spaces};
use cua_spacesd_client::testing::{MockAuth, MockServer};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const IMAGE: &str = "ghcr.io/trycua/linux:24.04-disk";

/// A local runtime whose one "instance" is a MockServer on loopback.
struct FakeRuntime {
    port: u16,
    started: Mutex<Vec<LocalStartSpec>>,
    deleted: Mutex<Vec<String>>,
    running: Mutex<BTreeMap<String, bool>>,
}

#[async_trait]
impl LocalRuntime for FakeRuntime {
    fn backend(&self) -> String {
        "fake".into()
    }
    async fn start(&self, spec: &LocalStartSpec) -> Result<LocalInstance, RuntimeError> {
        // What a real runtime reports while it pulls (see cua_vmm::container).
        use cua_sandbox_core::progress::{Phase, Progress, report};
        report(
            Progress::phase(Phase::Pulling)
                .fraction(0.5)
                .detail(&spec.image),
        );
        report(Progress::phase(Phase::Booting));
        self.started.lock().unwrap().push(spec.clone());
        self.running.lock().unwrap().insert(spec.name.clone(), true);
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
    async fn resume(&self, name: &str) -> Result<LocalInstance, RuntimeError> {
        Ok(LocalInstance {
            name: name.into(),
            backend: "fake".into(),
            status: InstanceStatus::Running,
            endpoints: self.endpoints(name).await?,
        })
    }
    async fn list(&self) -> Result<Vec<LocalSummary>, RuntimeError> {
        Ok(vec![])
    }
    async fn status(&self, name: &str) -> Result<InstanceStatus, RuntimeError> {
        match self.running.lock().unwrap().get(name) {
            Some(true) => Ok(InstanceStatus::Running),
            Some(false) => Ok(InstanceStatus::Stopped),
            None => Err(RuntimeError::NotFound(name.into())),
        }
    }
    async fn delete(&self, name: &str) -> Result<(), RuntimeError> {
        self.deleted.lock().unwrap().push(name.into());
        self.running.lock().unwrap().remove(name);
        Ok(())
    }
    async fn endpoints(&self, _name: &str) -> Result<LocalEndpoints, RuntimeError> {
        Ok(LocalEndpoints {
            host: "127.0.0.1".into(),
            ports: [(3211u16, self.port)].into(),
            ..Default::default()
        })
    }
}

#[cfg(feature = "mcp")]
#[tokio::test]
async fn mcp_create_space_forwards_resource_sizes_for_every_member() {
    use cua_spaces::mcp::McpServer;
    use serde_json::json;

    for (cpus, memory_mb, count) in [
        (None, None, 1),
        (Some(1), None, 1),
        (None, Some(1536), 1),
        (Some(1), Some(1536), 1),
        (Some(1), Some(1536), 2),
    ] {
        let srv = MockServer::start(MockAuth::default()).await;
        let rt = Arc::new(FakeRuntime {
            port: srv.addr.port(),
            started: Mutex::new(vec![]),
            deleted: Mutex::new(vec![]),
            running: Mutex::new(BTreeMap::new()),
        });
        let reg = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let spaces = Spaces::builder()
            .home(reg.path())
            .sandboxes(
                cua_sandbox_core::Sandboxes::builder()
                    .local(rt.clone())
                    .state_dir(state.path())
                    .build(),
            )
            .build();
        let mut arguments = json!({
            "on": "local",
            "image": "cua-e2e-local/linux:docker-local-arm64",
            "spacesd": true,
            "name": "sized",
            "count": count,
        });
        if let Some(cpus) = cpus {
            arguments["cpus"] = json!(cpus);
        }
        if let Some(memory_mb) = memory_mb {
            arguments["memory_mb"] = json!(memory_mb);
        }
        let outcome = McpServer::new(spaces).call("create_space", arguments).await;
        assert!(!outcome.is_error, "{outcome:?}");
        let started = rt.started.lock().unwrap();
        assert_eq!(started.len(), count);
        for spec in started.iter() {
            assert_eq!(spec.cpus, cpus.unwrap_or(2), "{}", spec.name);
            assert_eq!(spec.memory_mb, memory_mb.unwrap_or(4096), "{}", spec.name);
        }
    }
}

#[tokio::test]
async fn create_locally_starts_with_a_fresh_token_and_delete_deletes() {
    let srv = MockServer::start(MockAuth::default()).await;
    let rt = Arc::new(FakeRuntime {
        port: srv.addr.port(),
        started: Mutex::new(vec![]),
        deleted: Mutex::new(vec![]),
        running: Mutex::new(BTreeMap::new()),
    });
    let reg = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder()
        .home(reg.path())
        .sandboxes(
            cua_sandbox_core::Sandboxes::builder()
                .local(rt.clone())
                .state_dir(state.path())
                .build(),
        )
        .build();
    let info = spaces
        .create(SpaceCreate {
            on: Some(On::Local),
            image: Some("cua-e2e-local/linux:docker-local-arm64".into()),
            spacesd: Some(true),
            name: Some("cua-e2e-local-1".into()),
            timeout: Some(Duration::from_secs(20)),
            ..Default::default()
        })
        .await
        .unwrap()
        .ready()
        .unwrap();
    assert_eq!(info.id, "local:cua-e2e-local-1");
    let spec = rt.started.lock().unwrap()[0].clone();
    let token = spec
        .env
        .get("CUA_ENV_TOKEN")
        .cloned()
        .expect("token passed to the guest");
    assert_eq!(token.len(), 32);
    assert!(spec.ports.contains(&3211));
    assert_eq!(
        spaces
            .registry()
            .credential(&info.id)
            .unwrap()
            .unwrap()
            .token,
        Some(token)
    );

    // Reconnects from the registry through the runtime's endpoints.
    let fresh = Spaces::builder()
        .home(reg.path())
        .sandboxes(
            cua_sandbox_core::Sandboxes::builder()
                .local(rt.clone())
                .state_dir(state.path())
                .build(),
        )
        .build();
    let space = fresh.space(&info.id).await.unwrap();
    assert_eq!(
        space
            .bash("echo local", Duration::from_secs(5))
            .await
            .unwrap()
            .stdout,
        "local\n"
    );

    fresh.delete(&info.id).await.unwrap();
    assert_eq!(rt.deleted.lock().unwrap().as_slice(), ["cua-e2e-local-1"]);
    assert!(fresh.list().unwrap().is_empty());
}

/// A local Space is listed under the name it was created with (or the
/// generated `space-<hex>`), not the guest's hostname (a container's short
/// id); `add` without a name still shows the hostname (#4707).
#[tokio::test]
async fn a_local_space_is_named_what_it_was_created_as() {
    let srv = MockServer::start(MockAuth::default()).await;
    let rt = Arc::new(FakeRuntime {
        port: srv.addr.port(),
        started: Mutex::new(vec![]),
        deleted: Mutex::new(vec![]),
        running: Mutex::new(BTreeMap::new()),
    });
    let reg = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder()
        .home(reg.path())
        .sandboxes(
            cua_sandbox_core::Sandboxes::builder()
                .local(rt.clone())
                .state_dir(state.path())
                .build(),
        )
        .build();
    let create = |name: Option<&str>| SpaceCreate {
        on: Some(On::Local),
        image: Some("cua-e2e-local/linux:docker-local-arm64".into()),
        spacesd: Some(true),
        name: name.map(str::to_string),
        timeout: Some(Duration::from_secs(20)),
        ..Default::default()
    };
    let named = spaces
        .create(create(Some("todo7b-probe")))
        .await
        .unwrap()
        .ready()
        .unwrap();
    assert_eq!(named.id, "local:todo7b-probe");
    assert_eq!(named.name, "todo7b-probe");
    let generated = spaces.create(create(None)).await.unwrap().ready().unwrap();
    let short = generated.id.strip_prefix("local:").unwrap();
    // A Space made without a name gets a friendly one (`brave-otter`).
    assert!(
        cua_spaces_contract::names::is_pet_name(short),
        "{}",
        generated.id
    );
    assert_eq!(generated.name, short);
    let listed: BTreeMap<String, String> = spaces
        .list()
        .unwrap()
        .into_iter()
        .map(|i| (i.id, i.name))
        .collect();
    assert_eq!(listed[&named.id], "todo7b-probe");
    assert_eq!(listed[&generated.id], short);

    // Control: a Space added without a name shows the guest's hostname.
    let added = spaces.add(&srv.url(), None, None).await.unwrap();
    assert_eq!(added.name, "mock");
}

/// `cua spaces create linux` (and `macos:26`, `macos:26-slim`) on this
/// machine: the alias names the canonical image, as it does in the cloud.
/// The local runtime only knows registry references, so before this it
/// tried to pull `linux` from Docker Hub ("pull access denied for linux").
#[tokio::test]
async fn a_local_create_resolves_an_image_alias_to_its_canonical_image() {
    let srv = MockServer::start(MockAuth::default()).await;
    let rt = Arc::new(FakeRuntime {
        port: srv.addr.port(),
        started: Mutex::new(vec![]),
        deleted: Mutex::new(vec![]),
        running: Mutex::new(BTreeMap::new()),
    });
    let reg = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder()
        .home(reg.path())
        .sandboxes(
            cua_sandbox_core::Sandboxes::builder()
                .local(rt.clone())
                .state_dir(state.path())
                .build(),
        )
        .build();
    for (n, alias) in ["linux", "macos:26-slim"].into_iter().enumerate() {
        spaces
            .create(SpaceCreate {
                on: Some(On::Local),
                image: Some(alias.into()),
                name: Some(format!("alias-{n}")),
                timeout: Some(Duration::from_secs(20)),
                ..Default::default()
            })
            .await
            .unwrap()
            .ready()
            .unwrap();
        let spec = rt.started.lock().unwrap()[n].clone();
        let want = cua_image::canonical::alias(alias).unwrap();
        assert!(want.starts_with("ghcr.io/trycua/"), "{want}");
        assert_eq!(spec.image, want, "{alias}");
    }
    // A registry reference is passed through as given.
    spaces
        .create(SpaceCreate {
            on: Some(On::Local),
            image: Some("cua-e2e-local/linux:docker-local-arm64".into()),
            spacesd: Some(true),
            name: Some("literal".into()),
            timeout: Some(Duration::from_secs(20)),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        rt.started.lock().unwrap()[2].image,
        "cua-e2e-local/linux:docker-local-arm64"
    );
}

/// A daemon killed mid-create leaves a started sandbox that no Space
/// lists. The next daemon's `recover_interrupted_creates` registers it when
/// its cua-spacesd answers; otherwise its resource and journal remain.
/// A live owner's journal is untouched. Successful recovery retires its journal.
#[tokio::test]
async fn an_interrupted_local_create_is_registered_or_preserved() {
    use cua_sandbox_core::{CreateOptions, ProviderKind};
    use cua_spaces::RecoveryOutcome;
    let srv = MockServer::start(MockAuth::default()).await;
    // Nothing listens on the second runtime's port: that sandbox never answers.
    let dead_port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let rt = |port| {
        Arc::new(FakeRuntime {
            port,
            started: Mutex::new(vec![]),
            deleted: Mutex::new(vec![]),
            running: Mutex::new(BTreeMap::new()),
        })
    };
    let (good, bad) = (rt(srv.addr.port()), rt(dead_port));
    let reg = tempfile::tempdir().unwrap();
    let spaces_on = |r: &Arc<FakeRuntime>, state: &std::path::Path| {
        Spaces::builder()
            .home(reg.path())
            .sandboxes(
                cua_sandbox_core::Sandboxes::builder()
                    .local(r.clone())
                    .state_dir(state)
                    .build(),
            )
            .build()
    };
    let (s1, s2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let spaces = spaces_on(&good, s1.path());
    let now_unix = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };
    let journal = |name: &str, pid: u32, started: u64, fresh_made: bool| {
        let dir = spaces.home_dir().join("creating");
        std::fs::create_dir_all(&dir).unwrap();
        let made = if fresh_made {
            serde_json::json!([{"type": "local_sandbox", "name": name, "fresh": true}])
        } else {
            serde_json::json!([])
        };
        std::fs::write(
            dir.join(format!("{name}.json")),
            serde_json::json!({
                "kind": "local",
                "id": format!("local:{name}"),
                "name": name,
                "token": "t0k",
                "pid": pid,
                "spacesd": true,
                "started": started,
                "made": made,
            })
            .to_string(),
        )
        .unwrap();
    };
    let dead_pid = {
        let mut c = std::process::Command::new("true").spawn().unwrap();
        let pid = c.id();
        c.wait().unwrap();
        pid
    };

    // A finished create leaves no journal.
    spaces
        .create(SpaceCreate {
            on: Some(On::Local),
            image: Some("cua-e2e-local/linux:docker-local-arm64".into()),
            spacesd: Some(true),
            name: Some("done".into()),
            timeout: Some(Duration::from_secs(20)),
            ..Default::default()
        })
        .await
        .unwrap();
    let creating = spaces.home_dir().join("creating");
    assert_eq!(std::fs::read_dir(&creating).unwrap().count(), 0);

    // The daemon died after starting "half" and before registering it.
    let half_started = now_unix();
    let mut half_opts = CreateOptions::new(
        ProviderKind::Local,
        "cua-e2e-local/linux:docker-local-arm64",
    )
    .name("half");
    half_opts.env_token = Some("t0k".into());
    spaces.sandboxes().create(half_opts).await.unwrap();
    journal("half", dead_pid, half_started, true);
    // Nothing was started for "early"; "busy" belongs to a live process.
    journal("early", dead_pid, half_started, false);
    // "cut" was started by the runtime but never recorded (the daemon died
    // inside the create).
    good.running.lock().unwrap().insert("cut".into(), true);
    journal("cut", dead_pid, half_started, true);
    let mut live = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    journal("busy", live.id(), half_started, true);
    assert!(!spaces.list().unwrap().iter().any(|s| s.id == "local:half"));

    let got = spaces
        .recover_interrupted_creates(Duration::from_secs(10))
        .await;
    let _ = live.kill();
    let _ = live.wait();
    let outcome = |id: &str| got.iter().find(|r| r.id == id).map(|r| r.outcome.clone());
    assert_eq!(
        outcome("local:half"),
        Some(RecoveryOutcome::Registered),
        "{got:?}"
    );
    // Nothing was ever started for "early": no state file, and the runtime
    // has no such instance. Its journal has nothing left to inspect.
    assert_eq!(outcome("local:early"), Some(RecoveryOutcome::NothingLeft));
    assert!(
        matches!(outcome("local:cut"), Some(RecoveryOutcome::Failed(_))),
        "{got:?}"
    );
    assert_eq!(
        outcome("local:busy"),
        None,
        "a live process's create is left alone"
    );
    assert!(spaces.list().unwrap().iter().any(|s| s.id == "local:half"));
    let half = spaces.space("local:half").await.unwrap();
    assert_eq!(
        half.bash("echo back", Duration::from_secs(5))
            .await
            .unwrap()
            .stdout,
        "back\n"
    );
    assert!(creating.join("busy.json").exists());
    assert!(!creating.join("half.json").exists());
    assert!(!creating.join("early.json").exists());
    assert!(creating.join("cut.json").exists());
    std::fs::remove_file(creating.join("cut.json")).unwrap();
    assert_eq!(good.running.lock().unwrap().get("cut"), Some(&true));
    assert!(good.deleted.lock().unwrap().is_empty());

    // A sandbox whose cua-spacesd never answers retains its resource and journal.
    let spaces2 = spaces_on(&bad, s2.path());
    let mute_started = now_unix();
    let mut mute_opts = CreateOptions::new(
        ProviderKind::Local,
        "cua-e2e-local/linux:docker-local-arm64",
    )
    .name("mute");
    mute_opts.env_token = Some("t0k".into());
    spaces2.sandboxes().create(mute_opts).await.unwrap();
    std::fs::remove_file(creating.join("busy.json")).unwrap();
    journal("mute", dead_pid, mute_started, true);
    let got = spaces2
        .recover_interrupted_creates(Duration::from_secs(2))
        .await;
    assert!(
        matches!(got.as_slice(), [r] if r.id == "local:mute" && matches!(r.outcome, RecoveryOutcome::Failed(_))),
        "{got:?}"
    );
    assert!(bad.deleted.lock().unwrap().is_empty());
    assert_eq!(bad.running.lock().unwrap().get("mute"), Some(&true));
    assert!(!spaces2.list().unwrap().iter().any(|s| s.id == "local:mute"));
    assert!(creating.join("mute.json").exists());
}

/// A create reports what it is doing, in order, ending with `ready`: the
/// runtime's pull and boot, the wait for cua-spacesd, the connect. With
/// `wait = false` the reports keep coming after `create` returns.
#[tokio::test]
async fn create_reports_progress_in_order_and_ends_ready() {
    use cua_spaces::{CreatePhase, CreateProgress, ProgressSink};
    let srv = MockServer::start(MockAuth::default()).await;
    let rt = Arc::new(FakeRuntime {
        port: srv.addr.port(),
        started: Mutex::new(vec![]),
        deleted: Mutex::new(vec![]),
        running: Mutex::new(BTreeMap::new()),
    });
    let reg = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder()
        .home(reg.path())
        .sandboxes(
            cua_sandbox_core::Sandboxes::builder()
                .local(rt.clone())
                .state_dir(state.path())
                .build(),
        )
        .build();
    for wait in [true, false] {
        let seen: Arc<Mutex<Vec<CreateProgress>>> = Arc::default();
        let s = seen.clone();
        let created = spaces
            .create(SpaceCreate {
                on: Some(On::Local),
                image: Some(IMAGE.into()),
                name: Some(format!("cua-e2e-progress-{wait}")),
                wait: Some(wait),
                progress: Some(ProgressSink::new(move |p| {
                    s.lock().unwrap().push(p.clone())
                })),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            matches!(created, cua_spaces::SpaceCreated::Ready { .. }),
            wait
        );
        // Bounded wait for the background create's last report.
        for _ in 0..200 {
            if seen.lock().unwrap().last().map(|p| p.phase) == Some(CreatePhase::Ready) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let seen = seen.lock().unwrap().clone();
        let phases: Vec<CreatePhase> = seen.iter().map(|p| p.phase).collect();
        assert_eq!(phases.first(), Some(&CreatePhase::Preparing), "{phases:?}");
        assert_eq!(phases.last(), Some(&CreatePhase::Ready), "{phases:?}");
        for want in [
            CreatePhase::Pulling,
            CreatePhase::Booting,
            CreatePhase::WaitingForServices,
            CreatePhase::Connecting,
        ] {
            assert!(phases.contains(&want), "{want:?} missing from {phases:?}");
        }
        assert!(
            phases.windows(2).all(|w| w[0].rank() <= w[1].rank()),
            "phases never go backwards: {phases:?}"
        );
        let pull = seen
            .iter()
            .find(|p| p.phase == CreatePhase::Pulling)
            .unwrap();
        assert_eq!((pull.fraction, pull.detail.as_str()), (Some(0.5), IMAGE));
    }
}

/// Deleting a local Space whose instance is stopped (or unreachable)
/// deletes it: a delete needs no running sandbox.
#[tokio::test]
async fn a_stopped_local_space_deletes() {
    let srv = MockServer::start(MockAuth::default()).await;
    let rt = Arc::new(FakeRuntime {
        port: srv.addr.port(),
        started: Mutex::new(vec![]),
        deleted: Mutex::new(vec![]),
        running: Mutex::new(BTreeMap::new()),
    });
    let reg = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder()
        .home(reg.path())
        .sandboxes(
            cua_sandbox_core::Sandboxes::builder()
                .local(rt.clone())
                .state_dir(state.path())
                .build(),
        )
        .build();
    let info = spaces
        .create(SpaceCreate {
            on: Some(On::Local),
            image: Some("cua-e2e-local/linux:docker-local-arm64".into()),
            spacesd: Some(true),
            name: Some("cua-e2e-local-stopped".into()),
            timeout: Some(Duration::from_secs(20)),
            ..Default::default()
        })
        .await
        .unwrap()
        .ready()
        .unwrap();
    rt.stop("cua-e2e-local-stopped").await.unwrap();
    spaces.delete(&info.id).await.unwrap();
    assert_eq!(
        rt.deleted.lock().unwrap().as_slice(),
        ["cua-e2e-local-stopped"]
    );
    assert!(spaces.list().unwrap().is_empty());
    // The sandbox's state file is gone too.
    let left: Vec<_> = std::fs::read_dir(state.path())
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

/// A local runtime whose start makes the instance, then fails readiness
/// (what a Lume VM whose guest this process cannot reach does).
#[derive(Default)]
struct UnreadyRuntime {
    running: Mutex<BTreeMap<String, bool>>,
    deleted: Mutex<Vec<String>>,
}

#[async_trait]
impl LocalRuntime for UnreadyRuntime {
    fn backend(&self) -> String {
        "fake".into()
    }
    async fn start(&self, spec: &LocalStartSpec) -> Result<LocalInstance, RuntimeError> {
        self.running.lock().unwrap().insert(spec.name.clone(), true);
        Err(RuntimeError::Other(
            "Local Network access is not available: cannot reach the VM".into(),
        ))
    }
    async fn stop(&self, name: &str) -> Result<(), RuntimeError> {
        self.running.lock().unwrap().insert(name.into(), false);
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
    async fn endpoints(&self, name: &str) -> Result<LocalEndpoints, RuntimeError> {
        Err(RuntimeError::NotFound(name.into()))
    }
}

/// A Space whose start fails after its instance exists leaves nothing
/// running that no registry lists: the instance this create made is
/// deleted, and the error says why, whoever chose the name. A name that
/// already had an instance is never deleted (it may be one the caller had).
#[tokio::test]
async fn a_space_that_fails_to_start_leaves_no_instance() {
    let rt = Arc::new(UnreadyRuntime::default());
    let reg = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder()
        .home(reg.path())
        .sandboxes(
            cua_sandbox_core::Sandboxes::builder()
                .local(rt.clone())
                .state_dir(state.path())
                .build(),
        )
        .build();
    let create = |name: Option<&str>| SpaceCreate {
        on: Some(On::Local),
        image: Some(IMAGE.into()),
        name: name.map(Into::into),
        timeout: Some(Duration::from_secs(5)),
        ..Default::default()
    };
    let e = spaces.create(create(None)).await.unwrap_err();
    assert!(e.to_string().contains("Local Network access"), "{e}");
    let deleted = rt.deleted.lock().unwrap().clone();
    assert!(!deleted.is_empty(), "{deleted:?}");
    assert!(
        deleted
            .iter()
            .all(|d| cua_spaces_contract::names::is_pet_name(d)),
        "{deleted:?}"
    );
    assert!(rt.running.lock().unwrap().is_empty());
    assert!(spaces.list().unwrap().is_empty());

    // A name the caller chose is this attempt's too: a failed create must
    // not leave a VM holding the machine's capacity against the retry.
    spaces.create(create(Some("mine"))).await.unwrap_err();
    assert!(rt.deleted.lock().unwrap().iter().any(|d| d == "mine"));
    assert!(rt.running.lock().unwrap().is_empty());

    // But a name that already had an instance is left alone.
    rt.running.lock().unwrap().insert("theirs".into(), true);
    spaces.create(create(Some("theirs"))).await.unwrap_err();
    assert!(!rt.deleted.lock().unwrap().iter().any(|d| d == "theirs"));
    assert!(rt.running.lock().unwrap().contains_key("theirs"));
}

/// `cua sb resume` on a local Space returns once its cua-spacesd answers,
/// as create does: a macOS VM reports running when it has an address and
/// its driver starts 20 to 40 s later, so the next call failed with
/// "transport error (Aborted)".
#[tokio::test]
async fn resume_returns_once_the_spaces_driver_answers() {
    let srv = MockServer::start(MockAuth::default()).await;
    let rt = Arc::new(SlowBootRuntime::start(srv.addr).await);
    let reg = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let spaces = Spaces::builder()
        .home(reg.path())
        .sandboxes(
            cua_sandbox_core::Sandboxes::builder()
                .local(rt.clone())
                .state_dir(state.path())
                .build(),
        )
        .build();
    let info = spaces
        .create(SpaceCreate {
            on: Some(On::Local),
            image: Some("cua-e2e-local/linux:docker-local-arm64".into()),
            spacesd: Some(true),
            name: Some("slow".into()),
            timeout: Some(Duration::from_secs(20)),
            ..Default::default()
        })
        .await
        .unwrap()
        .ready()
        .unwrap();
    spaces.sandboxes().suspend("slow").await.unwrap();
    let t = std::time::Instant::now();
    spaces.sandboxes().resume("slow").await.unwrap();
    assert!(
        t.elapsed() >= Duration::from_millis(1400),
        "resume returned before cua-spacesd answered ({:?})",
        t.elapsed()
    );
    // And the Space answers at once.
    let space = spaces.space(&info.id).await.unwrap();
    assert_eq!(
        space
            .bash("echo up", Duration::from_secs(5))
            .await
            .unwrap()
            .stdout,
        "up\n"
    );
}

/// A local runtime whose one instance's cua-spacesd sits behind a gate: a
/// proxy on a fixed port that drops connections while the "guest" boots.
struct SlowBootRuntime {
    port: u16,
    up: Arc<std::sync::atomic::AtomicBool>,
}

impl SlowBootRuntime {
    /// A gate on a fresh port in front of `upstream`.
    async fn start(upstream: std::net::SocketAddr) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let up = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let gate = up.clone();
        tokio::spawn(async move {
            while let Ok((mut inbound, _)) = listener.accept().await {
                if !gate.load(std::sync::atomic::Ordering::SeqCst) {
                    continue; // dropped: the driver is not up yet
                }
                tokio::spawn(async move {
                    if let Ok(mut out) = tokio::net::TcpStream::connect(upstream).await {
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut out).await;
                    }
                });
            }
        });
        Self { port, up }
    }

    fn set_up(&self, up: bool) {
        self.up.store(up, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait]
impl LocalRuntime for SlowBootRuntime {
    fn backend(&self) -> String {
        "fake".into()
    }
    async fn start(&self, spec: &LocalStartSpec) -> Result<LocalInstance, RuntimeError> {
        Ok(LocalInstance {
            name: spec.name.clone(),
            backend: "fake".into(),
            status: InstanceStatus::Running,
            endpoints: self.endpoints(&spec.name).await?,
        })
    }
    async fn stop(&self, _name: &str) -> Result<(), RuntimeError> {
        self.set_up(false);
        Ok(())
    }
    async fn suspend(&self, name: &str) -> Result<(), RuntimeError> {
        self.stop(name).await
    }
    async fn resume(&self, name: &str) -> Result<LocalInstance, RuntimeError> {
        // The VM has an address now; its cua-spacesd answers 1.5 s later.
        let up = self.up.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            up.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        Ok(LocalInstance {
            name: name.into(),
            backend: "fake".into(),
            status: InstanceStatus::Running,
            endpoints: self.endpoints(name).await?,
        })
    }
    async fn list(&self) -> Result<Vec<LocalSummary>, RuntimeError> {
        Ok(vec![])
    }
    async fn status(&self, _name: &str) -> Result<InstanceStatus, RuntimeError> {
        Ok(InstanceStatus::Running)
    }
    async fn delete(&self, _name: &str) -> Result<(), RuntimeError> {
        Ok(())
    }
    async fn endpoints(&self, _name: &str) -> Result<LocalEndpoints, RuntimeError> {
        Ok(LocalEndpoints {
            host: "127.0.0.1".into(),
            ports: [(3211u16, self.port)].into(),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn recovery_requires_authenticated_evidence_and_preserves_failed_attempts() {
    use cua_sandbox_core::{CreateOptions, ProviderKind};
    use cua_spaces::RecoveryOutcome;
    let srv = MockServer::start(MockAuth {
        token: Some("recovery-token".into()),
        ..Default::default()
    })
    .await;
    let unprotected = MockServer::start(MockAuth::default()).await;
    let dead_port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    for age in [60, 25 * 3600] {
        for case in [
            "good",
            "missing",
            "auth",
            "store",
            "services",
            "empty-token",
            "borrowed",
            "marked-registered",
            "registered",
        ] {
            let reg = tempfile::tempdir().unwrap();
            let state = tempfile::tempdir().unwrap();
            let rt = Arc::new(FakeRuntime {
                port: if case == "services" {
                    dead_port
                } else if case == "empty-token" {
                    unprotected.addr.port()
                } else {
                    srv.addr.port()
                },
                started: Mutex::new(vec![]),
                deleted: Mutex::new(vec![]),
                running: Mutex::new(BTreeMap::new()),
            });
            let spaces = Spaces::builder()
                .home(reg.path())
                .sandboxes(
                    cua_sandbox_core::Sandboxes::builder()
                        .local(rt.clone())
                        .state_dir(state.path())
                        .build(),
                )
                .build();
            let name = "recover-me";
            spaces
                .sandboxes()
                .create(
                    CreateOptions::new(
                        ProviderKind::Local,
                        "cua-e2e-local/linux:docker-local-arm64",
                    )
                    .name(name),
                )
                .await
                .unwrap();
            if case == "missing" {
                spaces.sandboxes().state().delete(name).unwrap();
            }
            if case.ends_with("registered") {
                spaces
                    .registry()
                    .upsert(
                        cua_proto::daemon::v1::Space {
                            id: format!("local:{name}"),
                            ..Default::default()
                        },
                        Default::default(),
                    )
                    .unwrap();
            }
            if case == "store" {
                std::fs::create_dir(reg.path().join("spaces.json")).unwrap();
            }
            let dir = reg.path().join("creating");
            std::fs::create_dir_all(&dir).unwrap();
            let journal = dir.join(format!("{name}.json"));
            let marker = dir.join(format!("{name}.cancel"));
            let token = match case {
                "auth" => "wrong",
                "empty-token" => "",
                _ => "recovery-token",
            };
            std::fs::write(
                &journal,
                serde_json::json!({
                    "kind": "local", "id": format!("local:{name}"), "name": name, "pid": pid,
                    "token": token, "spacesd": case != "services", "started": now - age,
                    "made": [{"type": "local_sandbox", "name": name, "fresh": case != "borrowed"}],
                })
                .to_string(),
            )
            .unwrap();
            if case == "marked-registered" {
                std::fs::write(&marker, b"cancel").unwrap();
            }
            let got = spaces
                .recover_interrupted_creates(Duration::from_millis(20))
                .await;
            assert_eq!(got.len(), 1, "{case}: {got:?}");
            match case {
                "good" => {
                    assert_eq!(got[0].outcome, RecoveryOutcome::Registered);
                    assert!(
                        spaces
                            .space(&format!("local:{name}"))
                            .await
                            .unwrap()
                            .has_spacesd()
                    );
                }
                "registered" => assert_eq!(got[0].outcome, RecoveryOutcome::AlreadyRegistered),
                _ => assert!(
                    matches!(&got[0].outcome, RecoveryOutcome::Failed(message) if message.contains("retained")),
                    "{case}: {got:?}"
                ),
            }
            assert_eq!(
                journal.exists(),
                !matches!(case, "good" | "registered"),
                "{case}"
            );
            assert_eq!(marker.exists(), case == "marked-registered", "{case}");
            assert_eq!(rt.running.lock().unwrap().get(name), Some(&true), "{case}");
            assert!(rt.deleted.lock().unwrap().is_empty(), "{case}");
            if case != "store" {
                assert_eq!(
                    spaces
                        .registry()
                        .get(&format!("local:{name}"))
                        .unwrap()
                        .is_some(),
                    matches!(case, "good" | "registered" | "marked-registered"),
                    "{case}"
                );
            }
        }
    }
}
