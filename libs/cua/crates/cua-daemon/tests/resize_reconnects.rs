//! A local VM Space that boots again in place (a resize of a running VM, a
//! sandbox-level restart or resume) may come back on new host ports. The
//! daemon's Space must then be reached at the new run: `cua_spaces::Spaces`
//! caches its own connection per Space (what the Space env passthrough, and
//! so an SDK's `Space.spacesd()`, goes through), and a resize left it
//! dialing the old run, so every call failed with a transport error until
//! the daemon restarted (`Sandbox.resize` "returns OK but the guest is
//! unreachable").
//!
//! Fakes only: a loopback mock cua-spacesd per run behind a local runtime
//! whose guest port 3211 maps to whichever mock is current.

use async_trait::async_trait;
use cua_daemon::extension::{DaemonExtension, ExtensionContext};
use cua_daemon::{Runtime as DaemonRuntime, RuntimeConfig};
use cua_host::testing::FakeRelay;
use cua_sandbox_core::placement::On;
use cua_sandbox_core::{
    InstanceStatus, LocalEndpoints, LocalInstance, LocalRuntime, LocalStartSpec, LocalSummary,
    PortTarget, Resize, RuntimeError, SandboxState, Sandboxes,
};
use cua_spaces::extension::{BoxFuture, SpacesExtension, ToolCall};
use cua_spaces::mcp::ToolOutcome;
use cua_spaces::{RelayAccount, SpaceCreate, Spaces, SpacesBuilder};
use cua_spacesd_client::testing::{MockAuth, MockServer};
use std::{
    any::Any,
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

const IMAGE: &str = "ghcr.io/trycua/linux:24.04";

/// A local runtime whose guest ports map to loopback listeners; a run
/// (start, resume, resize) gets whatever `ports` holds when it starts.
#[derive(Default)]
struct PortRuntime {
    ports: Mutex<BTreeMap<u16, u16>>,
    running: Mutex<BTreeSet<String>>,
    resized: Mutex<Vec<Resize>>,
    events: Arc<Mutex<Vec<String>>>,
    endpoints_calls: AtomicUsize,
}

impl PortRuntime {
    fn point_at(&self, spacesd: &MockServer) {
        *self.ports.lock().unwrap() = [(3211, spacesd.addr.port())].into();
    }

    fn run(&self, name: &str) -> LocalInstance {
        self.running.lock().unwrap().insert(name.into());
        LocalInstance {
            name: name.into(),
            backend: "fake".into(),
            status: InstanceStatus::Running,
            endpoints: LocalEndpoints {
                host: "127.0.0.1".into(),
                ports: self.ports.lock().unwrap().clone(),
                ..Default::default()
            },
        }
    }
}

#[async_trait]
impl LocalRuntime for PortRuntime {
    fn backend(&self) -> String {
        "fake".into()
    }
    async fn start(&self, spec: &LocalStartSpec) -> Result<LocalInstance, RuntimeError> {
        self.events.lock().unwrap().push("start".into());
        Ok(self.run(&spec.name))
    }
    async fn stop(&self, name: &str) -> Result<(), RuntimeError> {
        self.events.lock().unwrap().push("stop".into());
        self.running.lock().unwrap().remove(name);
        Ok(())
    }
    async fn resume(&self, name: &str) -> Result<LocalInstance, RuntimeError> {
        self.events.lock().unwrap().push("resume".into());
        Ok(self.run(name))
    }
    /// As QEMU's: the running VM stops and boots again from its disk.
    async fn resize(&self, name: &str, shape: &Resize) -> Result<LocalInstance, RuntimeError> {
        self.events.lock().unwrap().push("resize".into());
        self.resized.lock().unwrap().push(shape.clone());
        self.running.lock().unwrap().remove(name);
        Ok(self.run(name))
    }
    async fn list(&self) -> Result<Vec<LocalSummary>, RuntimeError> {
        Ok(vec![])
    }
    async fn status(&self, name: &str) -> Result<InstanceStatus, RuntimeError> {
        match self.running.lock().unwrap().contains(name) {
            true => Ok(InstanceStatus::Running),
            false => Ok(InstanceStatus::Stopped),
        }
    }
    async fn delete(&self, name: &str) -> Result<(), RuntimeError> {
        self.running.lock().unwrap().remove(name);
        Ok(())
    }
    async fn endpoints(&self, _: &str) -> Result<LocalEndpoints, RuntimeError> {
        self.endpoints_calls.fetch_add(1, Ordering::SeqCst);
        Ok(LocalEndpoints {
            host: "127.0.0.1".into(),
            ports: self.ports.lock().unwrap().clone(),
            ..Default::default()
        })
    }
}

struct RecordExt {
    events: Arc<Mutex<Vec<String>>>,
    connected_api_ports: Arc<Mutex<Vec<u16>>>,
}

impl SpacesExtension for RecordExt {
    fn name(&self) -> &str {
        "record"
    }
    fn serves(&self, _tool: &str) -> bool {
        false
    }
    fn call_tool<'a>(
        &'a self,
        _call: ToolCall<'a>,
    ) -> BoxFuture<'a, cua_spaces::Result<ToolOutcome>> {
        Box::pin(async { Err(cua_spaces::Error::Unsupported("unused".into())) })
    }
    fn space_connected(&self, spaces: &Spaces, space: &str) {
        self.events
            .lock()
            .unwrap()
            .push(format!("connected:{space}"));
        if let Some(name) = space.strip_prefix("local:")
            && let Some(SandboxState::Local(l)) = spaces.sandboxes().state().load(name)
        {
            self.connected_api_ports.lock().unwrap().push(l.api_port);
        }
    }
    fn space_dropped<'a>(&'a self, _spaces: &'a Spaces, space: &'a str) -> BoxFuture<'a, ()> {
        let events = self.events.clone();
        let space = space.to_string();
        Box::pin(async move {
            events.lock().unwrap().push(format!("dropped:{space}"));
        })
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct RecordDaemonExt(Arc<RecordExt>);

impl DaemonExtension for RecordDaemonExt {
    fn name(&self) -> &str {
        "record"
    }
    fn configure(&self, builder: SpacesBuilder, _cx: &ExtensionContext<'_>) -> SpacesBuilder {
        builder.extension(self.0.clone())
    }
}

struct Fixture {
    daemon: DaemonRuntime,
    rt: Arc<PortRuntime>,
    events: Arc<Mutex<Vec<String>>>,
    connected_api_ports: Arc<Mutex<Vec<u16>>>,
    dir: tempfile::TempDir,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(PortRuntime::default());
    let events = rt.events.clone();
    let connected_api_ports = Arc::new(Mutex::new(Vec::new()));
    let ext = Arc::new(RecordDaemonExt(Arc::new(RecordExt {
        events: events.clone(),
        connected_api_ports: connected_api_ports.clone(),
    })));
    let daemon = DaemonRuntime::new(RuntimeConfig {
        state_dir: Some(dir.path().join("sandboxes")),
        spaces_home: Some(dir.path().to_path_buf()),
        local: Some(rt.clone()),
        env_probe_timeout: Some(Duration::from_secs(5)),
        extensions: vec![ext],
        ..Default::default()
    })
    .unwrap();
    Fixture {
        daemon,
        rt,
        events,
        connected_api_ports,
        dir,
    }
}

async fn create(d: &DaemonRuntime, name: &str) {
    d.spaces()
        .create(SpaceCreate {
            on: Some(On::Local),
            image: Some(IMAGE.into()),
            spacesd: Some(true),
            name: Some(name.into()),
            timeout: Some(Duration::from_secs(30)),
            ..Default::default()
        })
        .await
        .unwrap()
        .ready()
        .unwrap();
}

/// The port of the connection the daemon's Space `local:<name>` holds:
/// what its env passthrough (an SDK's `Space.spacesd()`) dials.
async fn space_port(d: &DaemonRuntime, name: &str) -> u16 {
    d.spaces()
        .space(&format!("local:{name}"))
        .await
        .unwrap()
        .spacesd()
        .unwrap()
        .endpoint()
        .port()
}

#[tokio::test]
async fn a_resized_space_is_reached_at_its_new_run() {
    let f = fixture();
    let (old, new) = (
        MockServer::start(MockAuth::default()).await,
        MockServer::start(MockAuth::default()).await,
    );
    f.rt.point_at(&old);
    create(&f.daemon, "vm").await;
    // Connected before the resize, as a caller holding the Space is.
    assert_eq!(space_port(&f.daemon, "vm").await, old.addr.port());

    f.rt.point_at(&new);
    let shape = Resize {
        cpus: Some(3),
        memory_mb: Some(3072),
        ..Default::default()
    };
    f.daemon.resize("vm", &shape).await.unwrap();
    assert_eq!(f.rt.resized.lock().unwrap().as_slice(), [shape]);
    assert_eq!(
        space_port(&f.daemon, "vm").await,
        new.addr.port(),
        "the Space is reached through its new run, not the one the resize stopped"
    );
}

#[tokio::test]
async fn a_space_restarted_at_the_sandbox_level_is_reached_at_its_new_run() {
    let f = fixture();
    let (old, new) = (
        MockServer::start(MockAuth::default()).await,
        MockServer::start(MockAuth::default()).await,
    );
    f.rt.point_at(&old);
    create(&f.daemon, "mv").await;
    assert_eq!(space_port(&f.daemon, "mv").await, old.addr.port());

    // A microVM picks new host ports on every boot.
    f.rt.point_at(&new);
    f.daemon.restart("mv").await.unwrap();
    assert_eq!(space_port(&f.daemon, "mv").await, new.addr.port());
}

#[tokio::test]
async fn restart_drops_extensions_before_stop_persists_new_ports_and_reattaches() {
    let f = fixture();
    let old = MockServer::start(MockAuth::default()).await;
    let new = MockServer::start(MockAuth::default()).await;
    let old_port = old.addr.port();
    let new_port = new.addr.port();

    f.rt.point_at(&old);
    create(&f.daemon, "box").await;
    assert_eq!(space_port(&f.daemon, "box").await, old_port);
    // Warm the daemon's sandbox handle cache so incarnation refresh is exercised.
    let handle = f.daemon.handle("local:box").await.unwrap();
    assert_eq!(
        handle.port(3211).unwrap(),
        PortTarget::Addr {
            host: "127.0.0.1".into(),
            port: old_port
        }
    );

    f.events.lock().unwrap().clear();
    f.connected_api_ports.lock().unwrap().clear();

    // Old port dies and the restarted container receives a new ephemeral port.
    drop(old);
    f.rt.point_at(&new);
    f.daemon.restart("local:box").await.unwrap();

    // Extensions must drop before `stop` (so background watchers cannot race
    // the stop or exit on `Stopped`) and re-attach after `resume`.
    let events = f.events.lock().unwrap().clone();
    assert_eq!(
        events,
        vec!["dropped:local:box", "stop", "resume", "connected:local:box"]
    );
    // The new port must already be persisted before re-attach triggers.
    assert_eq!(*f.connected_api_ports.lock().unwrap(), vec![new_port]);
    match f.daemon.sandboxes().state().load("box").unwrap() {
        SandboxState::Local(l) => {
            assert_eq!(l.api_port, new_port);
            assert_eq!(l.exposed_ports.unwrap()["3211"], new_port);
        }
        other => panic!("{other:?}"),
    }

    // The cached handle was refreshed (including its incarnation), so reading
    // the record and handle does not trigger a stale eviction or dial `old`.
    let before_endpoints = f.rt.endpoints_calls.load(Ordering::SeqCst);
    f.daemon.record("local:box").await.unwrap();
    let refreshed = f.daemon.handle("local:box").await.unwrap();
    assert_eq!(
        refreshed.port(3211).unwrap(),
        PortTarget::Addr {
            host: "127.0.0.1".into(),
            port: new_port
        }
    );
    assert_eq!(
        f.rt.endpoints_calls.load(Ordering::SeqCst),
        before_endpoints,
        "refreshed handle incarnation avoids spurious eviction on next access"
    );

    // Connecting the Space reaches the new server directly.
    assert_eq!(space_port(&f.daemon, "box").await, new_port);
}

#[tokio::test]
async fn external_restart_invalidates_cached_local_space_connection() {
    let f = fixture();
    let old = MockServer::start(MockAuth::default()).await;
    let new = MockServer::start(MockAuth::default()).await;
    let new_port = new.addr.port();

    f.rt.point_at(&old);
    create(&f.daemon, "ext").await;
    assert_eq!(space_port(&f.daemon, "ext").await, old.addr.port());

    // Simulate `cua sb restart --embedded` in a separate process sharing the
    // same state directory and local runtime.
    let other = Sandboxes::builder()
        .local(f.rt.clone())
        .state_dir(f.dir.path().join("sandboxes"))
        .build();
    drop(old);
    f.rt.point_at(&new);
    other.restart("ext").await.unwrap();

    // The daemon's Spaces cache notices the updated persisted state and dials
    // the new port instead of reusing the dead cached connection.
    assert_eq!(space_port(&f.daemon, "ext").await, new_port);
}

#[tokio::test]
async fn restart_reattaches_relay_on_new_port_and_forgets_dead_transport() {
    let f = fixture();
    let relay = FakeRelay::start().await;
    relay.add_account("ada-token", "ada", Some("ada@example.com"));

    let old = MockServer::start(MockAuth::default()).await;
    let new = MockServer::start(MockAuth::default()).await;
    let third = MockServer::start(MockAuth::default()).await;
    for srv in [&old, &new, &third] {
        srv.state.advertise(&["relay_attach"]);
    }

    let watch = |state: Arc<cua_spacesd_client::testing::MockState>, relay: FakeRelay| {
        tokio::spawn(async move {
            loop {
                if let Some(a) = state.relay_attached.lock().unwrap().clone() {
                    relay.set_online(&a.machine_id, true, "0.1.0");
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
    };
    let w_old = watch(old.state.clone(), relay.clone());
    let w_new = watch(new.state.clone(), relay.clone());
    let w_third = watch(third.state.clone(), relay.clone());

    f.rt.point_at(&old);
    create(&f.daemon, "relayed").await;
    f.daemon.spaces().set_relay(Some(RelayAccount::new(
        &relay.url,
        Arc::new(cua_host::StaticToken("ada-token".into())),
    )));
    let reg = f
        .daemon
        .spaces()
        .relay_register("local:relayed")
        .await
        .unwrap();
    assert!(old.state.relay_attached.lock().unwrap().is_some());

    // Stop the old server (dropping its relay link) and restart via daemon.
    w_old.abort();
    relay.set_online(&reg.machine, false, "0.1.0");
    drop(old);
    f.rt.point_at(&new);
    f.daemon.restart("local:relayed").await.unwrap();
    assert!(
        new.state.relay_attached.lock().unwrap().is_some(),
        "restart must re-attach the relay on the new ephemeral port"
    );

    // Simulate a raw container restart that changes the port without touching
    // the state file: the transport error drops the stale cached connection so
    // the very next retry attaches on the new port.
    w_new.abort();
    relay.set_online(&reg.machine, false, "0.1.0");
    drop(new);
    // Give the dropped listener a moment to stop accepting.
    tokio::time::sleep(Duration::from_millis(50)).await;
    f.rt.point_at(&third);
    let first = f.daemon.spaces().relay_register("local:relayed").await;
    assert!(
        first.is_err(),
        "first call against the dropped cached port must fail with a transport error"
    );
    f.daemon
        .spaces()
        .relay_register("local:relayed")
        .await
        .unwrap();
    assert!(
        third.state.relay_attached.lock().unwrap().is_some(),
        "relay re-attach recovers on the new port after a transport error"
    );
    w_third.abort();
}

#[tokio::test]
async fn restart_of_stopped_space_reattaches_and_plain_sandbox_skips_extensions() {
    let f = fixture();
    let old = MockServer::start(MockAuth::default()).await;
    let new = MockServer::start(MockAuth::default()).await;
    let new_port = new.addr.port();

    f.rt.point_at(&old);
    create(&f.daemon, "stopped").await;
    f.rt.stop("stopped").await.unwrap();
    f.daemon
        .sandboxes()
        .state()
        .set_status("stopped", "stopped")
        .unwrap();
    f.events.lock().unwrap().clear();
    f.connected_api_ports.lock().unwrap().clear();

    drop(old);
    f.rt.point_at(&new);
    f.daemon.restart("local:stopped").await.unwrap();
    assert_eq!(
        *f.events.lock().unwrap(),
        vec![
            "dropped:local:stopped",
            "stop",
            "resume",
            "connected:local:stopped"
        ]
    );
    assert_eq!(*f.connected_api_ports.lock().unwrap(), vec![new_port]);

    // A plain sandbox not registered as a Space restarts without emitting
    // Space extension events.
    let mut opts =
        cua_sandbox_core::CreateOptions::new(cua_sandbox_core::ProviderKind::Local, IMAGE)
            .name("plain");
    opts.spacesd = Some(false);
    f.daemon.sandboxes().create(opts).await.unwrap();
    f.events.lock().unwrap().clear();
    f.daemon.restart("local:plain").await.unwrap();
    assert_eq!(*f.events.lock().unwrap(), vec!["stop", "resume"]);
}

#[tokio::test]
async fn direct_sandbox_survives_unsupported_resize() {
    let f = fixture();
    let srv = MockServer::start(MockAuth::default()).await;
    let url = format!("http://{}", srv.addr);
    let rec = f
        .daemon
        .create(cua_daemon::CreateRequest {
            provider: Some(cua_sandbox_core::ProviderKind::Direct),
            name: Some("py-direct".into()),
            url: Some(url),
            token: Some("direct-token".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(rec.id.starts_with("direct:"));

    let err = f
        .daemon
        .resize(
            &rec.id,
            &Resize {
                cpus: Some(2),
                memory_mb: Some(2048),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().to_lowercase().contains("unsupported")
            || matches!(err, cua_daemon::Error::Unsupported(_)),
        "expected Unsupported error, got: {err:?}"
    );

    let listed = f.daemon.list(None).await.unwrap();
    assert!(
        listed
            .iter()
            .any(|s| s.name == "py-direct" && s.location == "direct"),
        "direct sandbox must stay listed after unsupported resize; got: {listed:?}"
    );
}
