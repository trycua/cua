//! Cluster jobs on a host, hermetic: the host's `HostSpacesServer` runs
//! each job in a fresh Space of a local runtime whose instances are a mock
//! spacesd, through the real job runner ([`cua_cluster::NodeJobs`]) and
//! executor ([`cua_spaces::host_jobs::SpacesExecutor`]). A job's Space is
//! created with the member's directories mounted, its command runs (its
//! output streams into the host's log, its result file comes back from the
//! mounted work directory) and the Space is deleted; a host that does not
//! provide Spaces runs no jobs; the removed native kind is refused, and a
//! machine Space only on a dedicated host.

use async_trait::async_trait;
use cua_host::service::FakeServiceManager;
use cua_host::{Host, HostProfile, HostSettingsChange, SetupOptions};
use cua_proto::env::v1 as pb;
use cua_sandbox_core::{
    InstanceStatus, LocalEndpoints, LocalInstance, LocalRuntime, LocalStartSpec, LocalSummary,
    RuntimeError,
};
use cua_spaces::Spaces;
use cua_spaces::host_spaces::{HostCaller, HostSpacesServer};
use cua_spacesd_client::testing::{MockAuth, MockServer};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A local runtime whose instances are one mock spacesd on loopback.
struct FakeRuntime {
    port: u16,
    started: Mutex<Vec<LocalStartSpec>>,
    deleted: Mutex<Vec<String>>,
    /// The result file is this link instead of a file.
    #[cfg(unix)]
    result_link: Mutex<Option<std::path::PathBuf>>,
    /// Deletes that fail before one works (a runtime that does not answer yet).
    fail_deletes: Mutex<u32>,
    running: Mutex<BTreeMap<String, bool>>,
    /// Instances their engine says stopped on their own (a killed container).
    exits: Mutex<BTreeMap<String, cua_sandbox_core::StopReason>>,
}

#[async_trait]
impl LocalRuntime for FakeRuntime {
    fn backend(&self) -> String {
        "fake".into()
    }
    async fn start(&self, spec: &LocalStartSpec) -> Result<LocalInstance, RuntimeError> {
        self.started.lock().unwrap().push(spec.clone());
        // The guest writes its result into its mounted work directory.
        if let Some(work) = spec.mounts.iter().find(|m| m.guest == "/cua/job") {
            let out = work.host.join("out.json");
            #[cfg(unix)]
            if let Some(to) = &*self.result_link.lock().unwrap() {
                std::os::unix::fs::symlink(to, out).unwrap();
            } else {
                std::fs::write(out, b"{\"ok\":true}").unwrap();
            }
            #[cfg(not(unix))]
            std::fs::write(out, b"{\"ok\":true}").unwrap();
        }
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
        {
            let mut n = self.fail_deletes.lock().unwrap();
            if *n > 0 {
                *n -= 1;
                return Err(RuntimeError::Unsupported {
                    backend: "fake".into(),
                    op: format!("delete {name}: runtime not ready"),
                });
            }
        }
        self.deleted.lock().unwrap().push(name.into());
        self.running.lock().unwrap().remove(name);
        Ok(())
    }
    async fn stop_reason(
        &self,
        name: &str,
        _runtime_type: &str,
    ) -> Result<Option<cua_sandbox_core::StopReason>, RuntimeError> {
        Ok(self.exits.lock().unwrap().get(name).copied())
    }
    async fn endpoints(&self, _name: &str) -> Result<LocalEndpoints, RuntimeError> {
        Ok(LocalEndpoints {
            host: "127.0.0.1".into(),
            ports: [(3211u16, self.port)].into(),
            ..Default::default()
        })
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    home: std::path::PathBuf,
    _env: MockServer,
    rt: Arc<FakeRuntime>,
    spaces: Spaces,
    server: Arc<HostSpacesServer>,
}

/// A spare machine in direct mode (no relay account), providing Spaces.
async fn fixture() -> Fixture {
    fixture_with(false).await
}

/// The public registries: the image [`spec`] names, and one that asks for a
/// login.
fn public_registry() -> cua_image::testing::FakeRegistry {
    let mut reg = cua_image::testing::FakeRegistry::default();
    reg.index(PUBLIC_IMAGE, &["amd64", "arm64"], false, None);
    reg.refuse.insert(PRIVATE_IMAGE.into(), "unauthorized");
    reg
}

async fn fixture_with(dedicated: bool) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join(".cua");
    let driver = dir.path().join("cua-spacesd");
    std::fs::write(&driver, b"#!/bin/sh\n").unwrap();
    let mut opts = SetupOptions::direct("127.0.0.1:0".parse().unwrap()).profile(HostProfile::Spare);
    opts.driver_bin = Some(driver);
    opts.dedicated = dedicated;
    Host::new(&home)
        .with_service_manager(Arc::new(FakeServiceManager::default()))
        .setup(opts, &cua_host::NoAccount)
        .await
        .unwrap();
    let env = MockServer::start(MockAuth::default()).await;
    let rt = Arc::new(FakeRuntime {
        port: env.addr.port(),
        started: Mutex::default(),
        deleted: Mutex::default(),
        #[cfg(unix)]
        result_link: Mutex::default(),
        fail_deletes: Mutex::default(),
        running: Mutex::default(),
        exits: Mutex::default(),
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
        _env: env,
        rt,
    }
}

const PUBLIC_IMAGE: &str = "ghcr.io/trycua/linux:24.04-slim";
const PRIVATE_IMAGE: &str = "ghcr.io/acme/private:1";

fn spec(id: &str, argv: &[&str]) -> pb::HostJobSpec {
    pb::HostJobSpec {
        job_id: id.into(),
        attempt: 1,
        image: PUBLIC_IMAGE.into(),
        kind: "container".into(),
        argv: argv.iter().map(|s| s.to_string()).collect(),
        millicpus: 500,
        memory_mb: 256,
        timeout_secs: 30,
        ..Default::default()
    }
}

async fn ended(jobs: &cua_spaces::host_jobs::NodeJobs, id: &str) -> pb::HostJob {
    for _ in 0..400 {
        if let Some(r) = jobs.get(id)
            && r.state().is_terminal()
        {
            return r.to_pb(true);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{id} did not end: {:?}", jobs.get(id));
}

/// The guest `uv` a member's Space gets, as if downloaded before (the test
/// stays off the network).
fn seed_uv(home: &std::path::Path) {
    let target = cua_host::uv::uv_target_for("linux", std::env::consts::ARCH).unwrap();
    let dir = home.join("job-tools").join(target);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("uv"), b"#!/bin/sh\n").unwrap();
    std::fs::write(
        dir.join(".uv-version"),
        format!("{} {target}\n", cua_host::uv::UV_VERSION),
    )
    .unwrap();
}

/// A job runs in a fresh Space that is deleted afterwards, with its
/// directories mounted; its output streams into the host's log, its exit
/// code and result file come back, and a re-delivery runs nothing.
#[tokio::test]
async fn a_job_runs_once_in_a_fresh_space_that_is_deleted() {
    let f = fixture().await;
    seed_uv(&f.home);
    let jobs = f.server.jobs_for(&HostCaller::local()).await.unwrap();
    let mut with_result = spec("c1-1", &["echo", "hello"]);
    with_result.result_path = "out.json".into();
    with_result.run_id = "train".into();
    let acks = jobs
        .run_batch(
            vec![with_result.clone(), spec("c1-2", &["fail", "3"])],
            "test",
        )
        .await;
    assert_eq!(acks[0].outcome, "accepted", "{acks:?}");
    let ok = ended(&jobs, "c1-1").await;
    assert_eq!((ok.state.as_str(), ok.exit_code), ("succeeded", Some(0)));
    assert_eq!(ok.stdout, b"hello\n");
    assert_eq!(ok.result, b"{\"ok\":true}");
    assert!(ok.space.starts_with("local:cj-"), "{}", ok.space);
    // The live output log is the host's, read from any offset.
    let (chunk, size) = jobs.output("c1-1", 0).unwrap();
    assert_eq!((chunk.as_slice(), size), (&b"hello\n"[..], 6));
    // The member's directories were mounted: its work directory (bundle,
    // control files), its run's data, the caches and uv (read-only).
    let started = f.rt.started.lock().unwrap().clone();
    let first = started
        .iter()
        .find(|s| {
            s.mounts
                .get(1)
                .is_some_and(|m| m.host.display().to_string().contains("/job-data/train-"))
        })
        .expect("c1-1's Space had its run's data directory mounted");
    let mounts: Vec<(&str, bool)> = first
        .mounts
        .iter()
        .map(|m| (m.guest.as_str(), m.read_only))
        .collect();
    assert_eq!(
        mounts,
        [
            ("/cua/job", false),
            ("/cua/data", false),
            ("/cua/cache/uv", false),
            ("/cua/cache/python", false),
            ("/cua/cache/hf", false),
            ("/cua/tools", true)
        ]
    );
    // What a job may write to is never the host's repo cache, in it or
    // around it, nor the directory the caches are in.
    let trusted = cua_sandbox_core::repo_cache::RepoCache::root_in(&f.home);
    for m in started.iter().flat_map(|s| &s.mounts) {
        let h = &m.host;
        assert!(
            !h.starts_with(&trusted) && !trusted.starts_with(h),
            "{}",
            h.display()
        );
        assert!(!f.home.join("job-cache").starts_with(h), "{}", h.display());
    }
    // A Space with mounts never comes from a warm pool.
    assert_eq!(first.warm, Some(false));
    let bad = ended(&jobs, "c1-2").await;
    assert_eq!((bad.state.as_str(), bad.exit_code), ("failed", Some(3)));
    // Each ran in its own Space, which is gone now.
    let started: Vec<String> =
        f.rt.started
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.name.clone())
            .collect();
    assert_eq!(started.len(), 2, "{started:?}");
    let deleted = f.rt.deleted.lock().unwrap().clone();
    for name in &started {
        assert!(deleted.contains(name), "{name} not deleted: {deleted:?}");
    }
    let again = jobs.run_batch(vec![with_result], "test").await;
    assert_eq!(again[0].outcome, "duplicate");
    assert_eq!(f.rt.started.lock().unwrap().len(), 2);
    // The ledger is on disk under the host directory.
    assert!(f.home.join("host/jobs/ledger.jsonl").is_file());
}

/// A job's Space that is killed while its command runs ends the job at once,
/// with the reason, instead of the host waiting for a Space that is gone
/// (CUA-2967: a durable agent's driver whose container was killed was only
/// noticed by the 120 s stall watch).
#[tokio::test]
async fn a_job_whose_space_is_killed_ends_at_once_with_the_reason() {
    let f = fixture().await;
    seed_uv(&f.home);
    let jobs = f.server.jobs_for(&HostCaller::local()).await.unwrap();
    let mut long = spec("k1-1", &["sleep", "120000"]);
    long.timeout_secs = 300;
    let acks = jobs.run_batch(vec![long], "test").await;
    assert_eq!(acks[0].outcome, "accepted", "{acks:?}");
    // Wait until its Space runs, then have the engine report it killed
    // (the command's own stream is still open: the mock spacesd stays up).
    let mut name = String::new();
    for _ in 0..400 {
        if let Some(s) = f.rt.started.lock().unwrap().first() {
            name = s.name.clone();
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!name.is_empty(), "the job's Space never started");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let killed = std::time::Instant::now();
    f.rt.exits.lock().unwrap().insert(
        name.clone(),
        cua_sandbox_core::StopReason {
            exit_code: 137,
            out_of_memory: false,
        },
    );
    let end = tokio::time::timeout(Duration::from_secs(20), ended(&jobs, "k1-1"))
        .await
        .expect("the job did not end after its Space was killed");
    assert!(
        killed.elapsed() < Duration::from_secs(15),
        "took {:?}",
        killed.elapsed()
    );
    assert_eq!(end.state, "error", "{end:?}");
    assert!(
        end.error.contains("Space stopped") && end.error.contains("killed"),
        "{}",
        end.error
    );
    // Its Space is removed like any job's.
    assert!(f.rt.deleted.lock().unwrap().contains(&name));
}

/// A daemon that restarts leaves the Space of the job it was running (CUA-2984:
/// the job runner removes it once at start, when the runtime may not answer
/// yet, and a durable agent's driver Space then stayed up for ever). The
/// orphan sweep removes a job Space nothing in this process runs in, retries
/// when the delete failed, and leaves every other Space alone.
#[tokio::test]
async fn a_job_space_nothing_runs_in_is_removed_by_the_sweep() {
    use cua_spaces::host_jobs::SpacesExecutor;
    let f = fixture().await;
    seed_uv(&f.home);
    let jobs = f.server.jobs_for(&HostCaller::local()).await.unwrap();
    let mut long = spec("o1-1", &["sleep", "120000"]);
    long.timeout_secs = 300;
    let acks = jobs.run_batch(vec![long], "test").await;
    assert_eq!(acks[0].outcome, "accepted", "{acks:?}");
    let mut name = String::new();
    for _ in 0..400 {
        if let Some(s) = f.rt.started.lock().unwrap().first() {
            name = s.name.clone();
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!name.is_empty(), "the job's Space never started");
    let id = format!("local:{name}");
    let listed = |f: &Fixture| f.spaces.list().unwrap().iter().any(|i| i.id == id);
    for _ in 0..200 {
        if listed(&f) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(listed(&f), "the job's Space is registered while it runs");
    // The runner that runs it (this process) never sweeps its own: nothing
    // to do for a sweep through the executor the server opened. A new
    // executor stands for the daemon after a restart: it knows of no job.
    let after_restart = SpacesExecutor::local(f.spaces.clone()).await;
    // The first delete fails (the runtime does not answer yet): the Space is
    // still there and counted as not removed.
    *f.rt.fail_deletes.lock().unwrap() = 2;
    assert_eq!(after_restart.sweep_orphans().await, 0);
    assert!(
        listed(&f),
        "a failed delete leaves the Space for the next sweep"
    );
    // The next sweep removes it.
    assert_eq!(after_restart.sweep_orphans().await, 1);
    assert!(!listed(&f));
    assert!(f.rt.deleted.lock().unwrap().contains(&name));
    // Nothing left to do.
    assert_eq!(after_restart.sweep_orphans().await, 0);
}

/// What a scheduler reads: `GetHostSpaces` carries the node status.
#[tokio::test]
async fn the_host_reports_its_node_status() {
    let f = fixture().await;
    let r = f.server.get(&HostCaller::local()).await.unwrap();
    let node = r.node.expect("node status");
    assert!(node.millicpus_total > 0 && node.memory_total_mb > 0);
    assert!(!node.boot_id.is_empty() && !node.ledger_id.is_empty());
    assert_eq!(node.epoch, 1);
    assert!(node.problem.is_empty(), "{}", node.problem);
}

/// Spaces off: no jobs, and the status says why; a view-only caller runs
/// none either.
#[tokio::test]
async fn a_host_that_does_not_provide_spaces_runs_no_jobs() {
    let f = fixture().await;
    let viewer = HostCaller {
        account: "eve".into(),
        role: "viewer".into(),
        ..Default::default()
    };
    let e = f.server.jobs_for(&viewer).await.unwrap_err();
    assert_eq!(e.tag(), "permission_denied", "{e}");
    Host::new(&f.home)
        .with_service_manager(Arc::new(FakeServiceManager::default()))
        .configure(HostSettingsChange {
            provide_spaces: Some(false),
            share_desktop: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    let e = f.server.jobs_for(&HostCaller::local()).await.unwrap_err();
    assert!(e.to_string().contains("does not provide Spaces"), "{e}");
    let node = f
        .server
        .get(&HostCaller::local())
        .await
        .unwrap()
        .node
        .unwrap();
    assert!(
        node.problem.contains("does not provide Spaces"),
        "{}",
        node.problem
    );
}

/// The removed native kind (`kind = "process"`) is refused with a reason,
/// and nothing starts; a machine Space (`kind = "machine"`) is offered only
/// by a dedicated host.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_jobs_are_refused_and_machine_spaces_need_a_dedicated_host() {
    let f = fixture().await;
    let jobs = f.server.jobs_for(&HostCaller::local()).await.unwrap();
    let mut native = spec("n-1", &["echo", "hi"]);
    native.kind = "process".into();
    let acks = jobs.run_batch(vec![native], "test").await;
    assert_eq!(acks[0].outcome, "rejected");
    assert!(
        acks[0].reason.contains("every job runs in a Space"),
        "{}",
        acks[0].reason
    );
    let node = f.server.node_status().await.unwrap();
    assert!(!node.dedicated && !node.kinds.iter().any(|k| k == "machine" || k == "process"));
    let mut machine = spec("m-1", &["echo", "hi"]);
    machine.kind = "machine".into();
    let acks = jobs.run_batch(vec![machine], "test").await;
    assert_eq!(acks[0].outcome, "rejected");
    assert!(
        acks[0].reason.contains("not dedicated"),
        "{}",
        acks[0].reason
    );
    assert!(f.rt.started.lock().unwrap().is_empty());
}

/// A dedicated host (`cua host setup --dedicated`) offers its own Space,
/// and picks it for a job that names no kind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dedicated_host_offers_its_own_space() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join(".cua");
    let driver = dir.path().join("cua-spacesd");
    std::fs::write(&driver, b"#!/bin/sh\n").unwrap();
    let mut opts = SetupOptions::direct("127.0.0.1:0".parse().unwrap()).profile(HostProfile::Spare);
    opts.driver_bin = Some(driver);
    opts.dedicated = true;
    Host::new(&home)
        .with_service_manager(Arc::new(FakeServiceManager::default()))
        .setup(opts, &cua_host::NoAccount)
        .await
        .unwrap();
    let spaces = Spaces::builder()
        .home(&home)
        .sandboxes(
            cua_sandbox_core::Sandboxes::builder()
                .state_dir(dir.path().join("state"))
                .build(),
        )
        .build();
    let server = HostSpacesServer::new(spaces);
    let node = server.node_status().await.unwrap();
    assert!(node.dedicated, "{node:?}");
    assert!(
        node.kinds.iter().any(|k| k == "machine"),
        "{:?}",
        node.kinds
    );
    let jobs = server.jobs_for(&HostCaller::local()).await.unwrap();
    let mut auto = spec("a-1", &["echo", "hi"]);
    auto.kind = String::new();
    auto.image = String::new();
    let acks = jobs.run_batch(vec![auto], "test").await;
    assert_eq!(acks[0].outcome, "accepted", "{acks:?}");
    assert_eq!(jobs.get("a-1").unwrap().kind, "machine");
}

fn editor(account: &str) -> HostCaller {
    HostCaller {
        account: account.into(),
        role: "shared".into(),
        via: "relay".into(),
        ..Default::default()
    }
}

async fn run_as(f: &Fixture, who: &HostCaller, jobs: Vec<pb::HostJobSpec>) -> Vec<pb::HostJobAck> {
    let req = pb::RunHostJobsRequest {
        jobs,
        scheduler: "test".into(),
    };
    f.server.run_jobs(who, req).await.unwrap().acks
}

async fn get_as(f: &Fixture, who: &HostCaller, id: &str) -> cua_spaces::Result<pb::HostJob> {
    let req = pb::GetHostJobRequest {
        job_id: id.into(),
        ..Default::default()
    };
    f.server.get_job(who, &req).await.map(|r| r.job.unwrap())
}

async fn ended_as(f: &Fixture, who: &HostCaller, id: &str) -> pb::HostJob {
    let mut last = None;
    for _ in 0..400 {
        let job = get_as(f, who, id).await.unwrap();
        if !matches!(job.state.as_str(), "pending" | "accepted" | "running") {
            return job;
        }
        last = Some(job);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{id} did not end: {last:?}");
}

/// An editor's job runs from the image the public reads, by content and with
/// nobody's login, with run data and caches of its account's own; its record
/// is its account's only.
#[tokio::test]
async fn an_editors_job_gets_a_public_image_and_directories_of_its_own() {
    let f = fixture().await;
    seed_uv(&f.home);
    let (owner, bob) = (HostCaller::local(), editor("bob"));
    let mut job = spec("p-1", &["echo", "hello"]);
    job.run_id = "train".into();
    job.result_path = "out.json".into();
    for who in [&owner, &bob] {
        let acks = run_as(&f, who, vec![job.clone()]).await;
        assert_eq!(acks[0].outcome, "accepted", "{acks:?}");
        let end = ended_as(&f, who, "p-1").await;
        assert_eq!(end.state, "succeeded", "{end:?}");
        assert_eq!(end.result, b"{\"ok\":true}");
    }
    let started = f.rt.started.lock().unwrap().clone();
    let [own, bobs] = started.as_slice() else {
        panic!("{started:?}");
    };
    assert!(!own.image.contains("@sha256:"), "{}", own.image);
    assert!(bobs.image.contains("@sha256:"), "{}", bobs.image);
    let creds = bobs.registry_credentials.as_ref().expect("no login");
    assert_eq!(creds, &cua_image::RegistryCredentials::anonymous());
    let host = |s: &LocalStartSpec, guest: &str| {
        let m = s.mounts.iter().find(|m| m.guest == guest).unwrap();
        m.host.clone()
    };
    for guest in [
        "/cua/job",
        "/cua/data",
        "/cua/cache/uv",
        "/cua/cache/python",
        "/cua/cache/hf",
    ] {
        let (a, b) = (host(own, guest), host(bobs, guest));
        assert!(!a.starts_with(&b) && !b.starts_with(&a), "{guest}");
    }
}

/// What would act as the owner is refused to an editor, with a reason, and
/// starts nothing; the other jobs of the batch are answered in their places.
#[tokio::test]
async fn an_editor_is_refused_the_owners_images_services_mesh_and_computer() {
    let f = fixture_with(true).await;
    seed_uv(&f.home);
    let bob = editor("bob");
    let with = |id: &str, edit: &dyn Fn(&mut pb::HostJobSpec)| {
        let mut s = spec(id, &["echo", "hi"]);
        edit(&mut s);
        s
    };
    let refused = [
        with("r-1", &|s| s.kind = "machine".into()),
        with("r-2", &|s| s.kind = " MACHINE ".into()),
        with("r-3", &|s| s.services = vec!["compat:x".into()]),
        with("r-4", &|s| s.image = "/var/images/mine.qcow2".into()),
        with("r-5", &|s| s.image = "checkpoint:mine".into()),
        with("r-6", &|s| {
            s.env.insert("CUA_RANK".into(), "0".into());
            s.env.insert("CUA_PEERS".into(), "a:1,b:1".into());
        }),
    ];
    let mut batch = refused.to_vec();
    // On a dedicated host too, no kind means a Space of the job's own.
    batch.insert(1, with("ok", &|s| s.kind = String::new()));
    let ids: Vec<String> = batch.iter().map(|s| s.job_id.clone()).collect();
    let acks = run_as(&f, &bob, batch).await;
    let got: Vec<String> = acks.iter().map(|a| a.job_id.clone()).collect();
    assert_eq!(got, ids);
    for a in &acks {
        let want = if a.job_id == "ok" {
            "accepted"
        } else {
            "rejected"
        };
        assert_eq!(a.outcome, want, "{a:?}");
        assert!(want == "accepted" || !a.reason.is_empty());
    }
    let end = ended_as(&f, &bob, "ok").await;
    assert_eq!(end.state, "succeeded", "{end:?}");
    assert!(end.space.starts_with("local:cj-"), "{end:?}");
    // One the public cannot read is refused when it is looked up.
    let acks = run_as(
        &f,
        &bob,
        vec![with("p", &|s| s.image = PRIVATE_IMAGE.into())],
    )
    .await;
    assert_eq!(acks[0].outcome, "accepted", "{acks:?}");
    let end = ended_as(&f, &bob, "p").await;
    assert_eq!(end.state, "error");
    assert!(
        end.error.contains("images anyone can pull"),
        "{}",
        end.error
    );
    assert_eq!(f.rt.started.lock().unwrap().len(), 1);
    let audit = cua_host::provided::read_audit(&f.home.join("host"), 100);
    assert!(
        audit
            .recent
            .iter()
            .any(|e| e.action == "refused" && e.who == "(bob)"),
        "refusals are audited"
    );
}

/// The Space an editor's job says it comes from is on that account's own
/// computer: naming one of this host's joins nothing here.
#[tokio::test]
async fn an_editors_job_never_joins_the_tree_of_a_space_here() {
    let f = fixture().await;
    seed_uv(&f.home);
    let mut job = spec("p-1", &["sleep", "120000"]);
    job.timeout_secs = 300;
    let owner = HostCaller::local();
    assert_eq!(
        run_as(&f, &owner, vec![job.clone()]).await[0].outcome,
        "accepted"
    );
    let info = async |n: usize| {
        for _ in 0..400 {
            let all = f.spaces.list().unwrap();
            if all.len() == n {
                return all;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("no {n} Spaces: {:?}", f.spaces.list());
    };
    let owners = info(1).await[0].id.clone();
    job.job_id = "p-2".into();
    let open = serde_json::to_string(&cua_spaces::network::NetworkSettings::internet()).unwrap();
    job.env.insert("CUA_PARENT_SPACE".into(), owners.clone());
    job.env.insert("CUA_PARENT_NETWORK".into(), open);
    assert_eq!(
        run_as(&f, &editor("bob"), vec![job]).await[0].outcome,
        "accepted"
    );
    let all = info(2).await;
    let bobs = all.iter().find(|i| i.id != owners).unwrap();
    let meta = f.spaces.registry().meta(&bobs.id).unwrap();
    assert_eq!(meta.parent, None);
    for (who, id) in [(owner, "p-1"), (editor("bob"), "p-2")] {
        let req = pb::CancelHostJobRequest {
            job_id: id.into(),
            ..Default::default()
        };
        f.server.cancel_job(&who, &req).await.unwrap();
        assert_eq!(ended_as(&f, &who, id).await.state, "canceled");
    }
}

/// Reading, listing and canceling reach the caller's own jobs only, with the
/// same ids on every account; who may not run jobs may not look either.
#[tokio::test]
async fn each_account_reads_lists_and_cancels_only_its_own_jobs() {
    let f = fixture().await;
    seed_uv(&f.home);
    let (owner, bob, carol) = (HostCaller::local(), editor("bob"), editor("carol"));
    let mut job = spec("p-1", &["sleep", "120000"]);
    job.timeout_secs = 300;
    assert_eq!(run_as(&f, &owner, vec![job]).await[0].outcome, "accepted");
    let cancel = |who: HostCaller, id: &str| {
        let req = pb::CancelHostJobRequest {
            job_id: id.into(),
            attempt: 9,
            ..Default::default()
        };
        let server = f.server.clone();
        async move { server.cancel_job(&who, &req).await }
    };
    let list = |who: HostCaller| {
        let server = f.server.clone();
        async move {
            let req = pb::ListHostJobsRequest::default();
            server.list_jobs(&who, &req).await
        }
    };
    for who in [&bob, &carol] {
        assert_eq!(get_as(&f, who, "p-1").await.unwrap_err().tag(), "not_found");
        for id in ["local/p-1", "../local/p-1"] {
            assert_eq!(get_as(&f, who, id).await.unwrap_err().tag(), "not_found");
        }
        assert!(list(who.clone()).await.unwrap().jobs.is_empty());
    }
    cancel(bob.clone(), "p-1").await.unwrap();
    cancel(bob.clone(), "local/p-1").await.unwrap();
    assert!(list(carol.clone()).await.unwrap().jobs.is_empty());
    let own = get_as(&f, &owner, "p-1").await.unwrap();
    assert!(
        own.finished_at_ms == 0 && own.state != "canceled",
        "{own:?}"
    );
    assert_eq!(cancel(bob, "").await.unwrap_err().tag(), "invalid_argument");

    let viewer = HostCaller {
        role: "viewer".into(),
        ..editor("eve")
    };
    let mut nobody = vec![viewer];
    nobody.extend(["", " ", "local", "local/x", "a\nb"].map(editor));
    nobody.push(editor(&"x".repeat(200)));
    for who in &nobody {
        let req = pb::RunHostJobsRequest::default();
        let denied = [
            f.server.run_jobs(who, req).await.err(),
            get_as(&f, who, "p-1").await.err(),
            list(who.clone()).await.err(),
            cancel(who.clone(), "p-1").await.err(),
        ];
        for e in denied {
            assert_eq!(e.expect("refused").tag(), "permission_denied", "{who:?}");
        }
    }
    cancel(owner.clone(), "p-1").await.unwrap();
    assert_eq!(ended_as(&f, &owner, "p-1").await.state, "canceled");
}

/// The owner's limits for the Spaces of others hold for their jobs, whose
/// use shows in the host's own count; the owner's jobs are not limited.
#[tokio::test]
async fn an_editors_jobs_count_against_the_owners_limits() {
    let f = fixture().await;
    seed_uv(&f.home);
    Host::new(&f.home)
        .with_service_manager(Arc::new(FakeServiceManager::default()))
        .configure(HostSettingsChange {
            max_spaces: Some(1),
            ..Default::default()
        })
        .await
        .unwrap();
    let bob = editor("bob");
    let long = |id: &str| {
        let mut s = spec(id, &["sleep", "120000"]);
        s.timeout_secs = 300;
        s
    };
    let acks = run_as(&f, &bob, vec![long("p-1"), long("p-2")]).await;
    assert_eq!(acks[0].outcome, "accepted", "{acks:?}");
    assert_eq!(acks[1].outcome, "rejected", "{acks:?}");
    assert!(
        acks[1].reason.contains("owner limits"),
        "{}",
        acks[1].reason
    );
    let owner = HostCaller::local();
    let acks = run_as(&f, &owner, vec![long("p-1")]).await;
    assert_eq!(acks[0].outcome, "accepted", "{acks:?}");
    for who in [&bob, &owner] {
        let req = pb::CancelHostJobRequest {
            job_id: "p-1".into(),
            ..Default::default()
        };
        f.server.cancel_job(who, &req).await.unwrap();
        ended_as(&f, who, "p-1").await;
    }
}

/// A result file that is a link says so and shows nothing of the host.
#[cfg(unix)]
#[tokio::test]
async fn a_result_that_is_a_link_is_not_read() {
    let f = fixture().await;
    seed_uv(&f.home);
    let kept = f.home.join("kept");
    std::fs::write(&kept, b"the owner's").unwrap();
    *f.rt.result_link.lock().unwrap() = Some(kept);
    let bob = editor("bob");
    let mut job = spec("p-1", &["echo", "hi"]);
    job.result_path = "out.json".into();
    assert_eq!(run_as(&f, &bob, vec![job]).await[0].outcome, "accepted");
    let end = ended_as(&f, &bob, "p-1").await;
    assert!(end.result.is_empty(), "{end:?}");
    let said = format!("{end:?}");
    assert!(!said.contains(&f.home.display().to_string()), "{said}");
}
