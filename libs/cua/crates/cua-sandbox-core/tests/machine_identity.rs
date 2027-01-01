//! Machine-identity lifecycle across `create`, restart, `--embedded` / reboot
//! reconnects, forks, checkpoint restores, warm-pool claims, and concurrent
//! first connections (issue #10781).

use async_trait::async_trait;
use cua_sandbox_core::{
    CreateOptions, ImageInfo, InstanceStatus, LocalEndpoints, LocalInstance, LocalRuntime,
    LocalStartSpec, LocalState, LocalSummary, ProviderKind, RuntimeError, RuntimeResult,
    SandboxState, Sandboxes, StateStore,
    state::{INSTANCE_ID_KEY, NEEDS_NEW_MACHINE_KEY, python_utc_now, registry_image_dict},
};
use cua_spacesd_client::testing::{MockAuth, MockServer};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, atomic::Ordering},
};

struct FakeRuntime {
    backend: String,
    instances: Mutex<HashMap<String, InstanceStatus>>,
    ports: Mutex<HashMap<String, u16>>,
    default_port: Mutex<u16>,
    image_spacesd: Mutex<Option<Option<bool>>>,
    own_fork_identity: bool,
}

impl FakeRuntime {
    fn new(backend: &str, default_port: u16) -> Arc<Self> {
        Arc::new(Self {
            backend: backend.into(),
            instances: Default::default(),
            ports: Default::default(),
            default_port: Mutex::new(default_port),
            image_spacesd: Mutex::new(Some(Some(true))),
            own_fork_identity: true,
        })
    }

    fn set_port(&self, name: &str, port: u16) {
        self.ports.lock().unwrap().insert(name.into(), port);
    }

    fn set_default_port(&self, port: u16) {
        *self.default_port.lock().unwrap() = port;
    }

    fn endpoints_for(&self, name: &str) -> LocalEndpoints {
        let port = self
            .ports
            .lock()
            .unwrap()
            .get(name)
            .copied()
            .unwrap_or_else(|| *self.default_port.lock().unwrap());
        let mut map = BTreeMap::new();
        if port > 0 {
            map.insert(3211, port);
        }
        LocalEndpoints {
            host: "127.0.0.1".into(),
            ports: map,
            ..Default::default()
        }
    }
}

#[async_trait]
impl LocalRuntime for FakeRuntime {
    fn backend(&self) -> String {
        self.backend.clone()
    }

    async fn start(&self, spec: &LocalStartSpec) -> RuntimeResult<LocalInstance> {
        self.instances
            .lock()
            .unwrap()
            .insert(spec.name.clone(), InstanceStatus::Running);
        Ok(LocalInstance {
            name: spec.name.clone(),
            backend: self.backend.clone(),
            status: InstanceStatus::Running,
            endpoints: self.endpoints_for(&spec.name),
        })
    }

    async fn start_resolved(
        &self,
        spec: &LocalStartSpec,
    ) -> RuntimeResult<(LocalInstance, Option<ImageInfo>)> {
        let inst = self.start(spec).await?;
        let info = (*self.image_spacesd.lock().unwrap()).map(|spacesd| ImageInfo {
            reference: spec.image.clone(),
            pinned_ref: format!("{}@sha256:0", spec.image),
            digest: "sha256:0".into(),
            variant: "rootfs".into(),
            arch: None,
            os: "linux".into(),
            emulated: false,
            spacesd,
            injected: false,
        });
        Ok((inst, info))
    }

    async fn stop(&self, name: &str) -> RuntimeResult<()> {
        let mut map = self.instances.lock().unwrap();
        let entry = map
            .get_mut(name)
            .ok_or_else(|| RuntimeError::NotFound(name.into()))?;
        *entry = InstanceStatus::Stopped;
        Ok(())
    }

    async fn resume(&self, name: &str) -> RuntimeResult<LocalInstance> {
        let mut map = self.instances.lock().unwrap();
        let entry = map
            .get_mut(name)
            .ok_or_else(|| RuntimeError::NotFound(name.into()))?;
        *entry = InstanceStatus::Running;
        drop(map);
        Ok(LocalInstance {
            name: name.into(),
            backend: self.backend.clone(),
            status: InstanceStatus::Running,
            endpoints: self.endpoints_for(name),
        })
    }

    async fn fork(&self, _source: &str, new_name: &str) -> RuntimeResult<()> {
        self.instances
            .lock()
            .unwrap()
            .insert(new_name.into(), InstanceStatus::Stopped);
        Ok(())
    }

    async fn checkpoint(&self, _name: &str, _checkpoint: &str) -> RuntimeResult<()> {
        Ok(())
    }

    fn fork_has_own_identity(&self, _runtime_type: &str) -> bool {
        self.own_fork_identity
    }

    async fn list(&self) -> RuntimeResult<Vec<LocalSummary>> {
        Ok(self
            .instances
            .lock()
            .unwrap()
            .iter()
            .map(|(n, s)| LocalSummary {
                name: n.clone(),
                backend: self.backend.clone(),
                status: s.clone(),
            })
            .collect())
    }

    async fn status(&self, name: &str) -> RuntimeResult<InstanceStatus> {
        self.instances
            .lock()
            .unwrap()
            .get(name)
            .cloned()
            .ok_or_else(|| RuntimeError::NotFound(name.into()))
    }

    async fn delete(&self, name: &str) -> RuntimeResult<()> {
        self.instances
            .lock()
            .unwrap()
            .remove(name)
            .map(|_| ())
            .ok_or_else(|| RuntimeError::NotFound(name.into()))
    }

    async fn endpoints(&self, name: &str) -> RuntimeResult<LocalEndpoints> {
        Ok(self.endpoints_for(name))
    }
}

async fn mock_tracking_init() -> MockServer {
    let srv = MockServer::start(MockAuth::default()).await;
    srv.state.track_initialized.store(true, Ordering::Release);
    srv
}

fn recorded_new_machines(srv: &MockServer) -> Vec<(bool, usize)> {
    srv.state
        .observed
        .inits
        .lock()
        .unwrap()
        .iter()
        .map(|r| (r.new_machine, r.entropy.len()))
        .collect()
}

fn read_state(dir: &std::path::Path, name: &str) -> Value {
    serde_json::from_str(&std::fs::read_to_string(dir.join(format!("{name}.json"))).unwrap())
        .unwrap()
}

#[tokio::test]
async fn fresh_create_rotates_once_and_restarts_preserve_identity_for_daemon_and_embedded() {
    let dir = tempfile::tempdir().unwrap();
    let srv = mock_tracking_init().await;
    let rt = FakeRuntime::new("runc", srv.addr.port());
    let daemon = Sandboxes::builder()
        .local(rt.clone())
        .state_dir(dir.path())
        .build();

    // Fresh create waits for spacesd and initializes the machine once.
    let sb = daemon
        .create(CreateOptions::new(ProviderKind::Local, "img").name("mid-repro"))
        .await
        .unwrap();
    assert_eq!(recorded_new_machines(&srv), vec![(true, 64)]);
    let raw = read_state(dir.path(), "mid-repro");
    assert!(raw.get(NEEDS_NEW_MACHINE_KEY).is_none(), "{raw}");

    // Another connection while initialized sends no Init.
    let _ = sb.spacesd().await.unwrap();
    assert_eq!(recorded_new_machines(&srv), vec![(true, 64)]);

    // `cua sb restart`: driver starts fresh with `initialized == false` on a new port.
    daemon.restart("mid-repro").await.unwrap();
    let srv_after_restart = mock_tracking_init().await;
    rt.set_default_port(srv_after_restart.addr.port());
    let reconnected = daemon.connect("mid-repro").await.unwrap();
    let _ = reconnected.spacesd().await.unwrap();
    assert_eq!(recorded_new_machines(&srv_after_restart), vec![(false, 0)]);

    // External `docker restart` / host reboot followed by `--embedded` (a fresh
    // `Sandboxes` manager reading the same state directory) on a new port.
    let srv_after_reboot = mock_tracking_init().await;
    rt.set_default_port(srv_after_reboot.addr.port());
    let embedded = Sandboxes::builder()
        .local(rt.clone())
        .state_dir(dir.path())
        .build();
    let embedded_sb = embedded.connect("mid-repro").await.unwrap();
    let _ = embedded_sb.spacesd().await.unwrap();
    assert_eq!(recorded_new_machines(&srv_after_reboot), vec![(false, 0)]);

    // Subsequent embedded connection while initialized sends no Init.
    let _ = embedded
        .connect("mid-repro")
        .await
        .unwrap()
        .spacesd()
        .await
        .unwrap();
    assert_eq!(recorded_new_machines(&srv_after_reboot), vec![(false, 0)]);

    // Deleting removes the per-sandbox init lock; recreating under the same
    // name gets `new_machine: true` again.
    daemon.delete("mid-repro").await.unwrap();
    assert!(!dir.path().join(".init").join("mid-repro.lock").exists());
    let srv_recreated = mock_tracking_init().await;
    rt.set_default_port(srv_recreated.addr.port());
    let _ = daemon
        .create(CreateOptions::new(ProviderKind::Local, "img").name("mid-repro"))
        .await
        .unwrap();
    assert_eq!(recorded_new_machines(&srv_recreated), vec![(true, 64)]);
}

#[tokio::test]
async fn create_without_spacesd_readiness_still_rotates_on_first_connect_only() {
    let dir = tempfile::tempdir().unwrap();
    let srv = mock_tracking_init().await;
    let rt = FakeRuntime::new("runc", srv.addr.port());
    *rt.image_spacesd.lock().unwrap() = None;
    let sbx = Sandboxes::builder()
        .local(rt.clone())
        .state_dir(dir.path())
        .build();

    let sb = sbx
        .create(CreateOptions::new(ProviderKind::Local, "img").name("lazy"))
        .await
        .unwrap();
    assert!(recorded_new_machines(&srv).is_empty());
    assert_eq!(read_state(dir.path(), "lazy")[NEEDS_NEW_MACHINE_KEY], true);

    let _ = sb.spacesd().await.unwrap();
    assert_eq!(recorded_new_machines(&srv), vec![(true, 64)]);
    assert!(
        read_state(dir.path(), "lazy")
            .get(NEEDS_NEW_MACHINE_KEY)
            .is_none()
    );

    srv.state.initialized.store(false, Ordering::Release);
    let _ = sbx.connect("lazy").await.unwrap().spacesd().await.unwrap();
    assert_eq!(recorded_new_machines(&srv), vec![(true, 64), (false, 0)]);
}

#[tokio::test]
async fn forks_and_checkpoint_restores_send_new_machine_then_preserve_on_restart() {
    let dir = tempfile::tempdir().unwrap();
    let src_srv = mock_tracking_init().await;
    let rt = FakeRuntime::new("runc", src_srv.addr.port());
    let sbx = Sandboxes::builder()
        .local(rt.clone())
        .state_dir(dir.path())
        .build();

    let _src = sbx
        .create(CreateOptions::new(ProviderKind::Local, "img").name("src"))
        .await
        .unwrap();
    assert_eq!(recorded_new_machines(&src_srv), vec![(true, 64)]);

    // Direct fork of an already-initialized Space rotates identity once.
    let fork_srv = mock_tracking_init().await;
    rt.set_port("fork-live", fork_srv.addr.port());
    let _fork = sbx.fork("src", "fork-live").await.unwrap();
    assert_eq!(recorded_new_machines(&fork_srv), vec![(true, 64)]);
    assert!(
        read_state(dir.path(), "fork-live")
            .get(NEEDS_NEW_MACHINE_KEY)
            .is_none()
    );

    // Restarting the fork preserves its identity.
    fork_srv.state.initialized.store(false, Ordering::Release);
    let _ = sbx
        .connect("fork-live")
        .await
        .unwrap()
        .spacesd()
        .await
        .unwrap();
    assert_eq!(
        recorded_new_machines(&fork_srv),
        vec![(true, 64), (false, 0)]
    );

    // Fork from a checkpoint also rotates identity once.
    sbx.checkpoint("src", "ckpt-1").await.unwrap();
    let ckpt_srv = mock_tracking_init().await;
    rt.set_port("fork-ckpt", ckpt_srv.addr.port());
    let _fork_ckpt = sbx.fork("ckpt-1", "fork-ckpt").await.unwrap();
    assert_eq!(recorded_new_machines(&ckpt_srv), vec![(true, 64)]);

    ckpt_srv.state.initialized.store(false, Ordering::Release);
    let _ = sbx
        .connect("fork-ckpt")
        .await
        .unwrap()
        .spacesd()
        .await
        .unwrap();
    assert_eq!(
        recorded_new_machines(&ckpt_srv),
        vec![(true, 64), (false, 0)]
    );
}

#[tokio::test]
async fn warm_pool_or_memory_restore_already_initialized_clears_flag_for_later_restart() {
    let dir = tempfile::tempdir().unwrap();
    // Simulate warm-pool `rotate` / runtime `give_identity` having already
    // called `Init { new_machine: true }` before `wait_spacesd` runs.
    let srv = mock_tracking_init().await;
    srv.state.initialized.store(true, Ordering::Release);
    let rt = FakeRuntime::new("gvisor", srv.addr.port());
    let sbx = Sandboxes::builder()
        .local(rt.clone())
        .state_dir(dir.path())
        .build();

    let _ = sbx
        .create(CreateOptions::new(ProviderKind::Local, "img").name("warm"))
        .await
        .unwrap();
    assert!(recorded_new_machines(&srv).is_empty());
    assert!(
        read_state(dir.path(), "warm")
            .get(NEEDS_NEW_MACHINE_KEY)
            .is_none()
    );

    // After restart (`initialized == false`), it must NOT rotate again.
    srv.state.initialized.store(false, Ordering::Release);
    let _ = sbx.connect("warm").await.unwrap().spacesd().await.unwrap();
    assert_eq!(recorded_new_machines(&srv), vec![(false, 0)]);
}

#[tokio::test]
async fn firecracker_wait_new_machine_clears_flag_and_preexisting_retry_preserves_identity() {
    let dir = tempfile::tempdir().unwrap();
    let srv = mock_tracking_init().await;
    let rt = FakeRuntime::new("firecracker", srv.addr.port());
    let sbx = Sandboxes::builder()
        .local(rt.clone())
        .state_dir(dir.path())
        .build();

    let _ = sbx
        .create(CreateOptions::new(ProviderKind::Local, "img").name("fc-vm"))
        .await
        .unwrap();
    // `wait_new_machine` sends 32 bytes of entropy and `new_machine: true`.
    assert_eq!(recorded_new_machines(&srv), vec![(true, 32)]);
    assert!(
        read_state(dir.path(), "fc-vm")
            .get(NEEDS_NEW_MACHINE_KEY)
            .is_none()
    );

    // Restart + connect preserves identity.
    srv.state.initialized.store(false, Ordering::Release);
    let _ = sbx.connect("fc-vm").await.unwrap().spacesd().await.unwrap();
    assert_eq!(recorded_new_machines(&srv), vec![(true, 32), (false, 0)]);

    // Forking a Firecracker VM still calls `wait_new_machine` (`new_machine: true`).
    let fork_srv = mock_tracking_init().await;
    rt.set_port("fc-fork", fork_srv.addr.port());
    let _ = sbx.fork("fc-vm", "fc-fork").await.unwrap();
    assert_eq!(recorded_new_machines(&fork_srv), vec![(true, 32)]);
    assert!(
        read_state(dir.path(), "fc-fork")
            .get(NEEDS_NEW_MACHINE_KEY)
            .is_none()
    );

    // Pre-existing `create` retry over an already-initialized Firecracker VM
    // does not re-rotate identity.
    srv.state.initialized.store(false, Ordering::Release);
    let _ = sbx
        .create(CreateOptions::new(ProviderKind::Local, "img").name("fc-vm"))
        .await
        .unwrap();
    assert_eq!(
        recorded_new_machines(&srv),
        vec![(true, 32), (false, 0), (false, 0)]
    );
}

#[tokio::test]
async fn legacy_state_file_without_flag_preserves_identity_on_restart() {
    let dir = tempfile::tempdir().unwrap();
    let srv = mock_tracking_init().await;
    let rt = FakeRuntime::new("runc", srv.addr.port());
    rt.instances
        .lock()
        .unwrap()
        .insert("legacy".into(), InstanceStatus::Running);
    let mut extra = Map::new();
    extra.insert("env_token".into(), Value::String("existing-token".into()));
    extra.insert(
        INSTANCE_ID_KEY.into(),
        Value::String("0123456789abcdef0123456789abcdef".into()),
    );
    StateStore::new(dir.path())
        .save(&SandboxState::Local(LocalState {
            name: "legacy".into(),
            runtime_type: "runc".into(),
            image: registry_image_dict("img", "linux", Some("vm")),
            host: "127.0.0.1".into(),
            api_port: srv.addr.port(),
            exposed_ports: Some([("3211".to_string(), srv.addr.port())].into()),
            status: "running".into(),
            created_at: python_utc_now(),
            extra,
            ..Default::default()
        }))
        .unwrap();

    let sbx = Sandboxes::builder().local(rt).state_dir(dir.path()).build();
    let _ = sbx
        .connect("legacy")
        .await
        .unwrap()
        .spacesd()
        .await
        .unwrap();
    assert_eq!(recorded_new_machines(&srv), vec![(false, 0)]);
}

#[tokio::test]
async fn ephemeral_sandbox_rotates_once_across_driver_restart() {
    let dir = tempfile::tempdir().unwrap();
    let srv = mock_tracking_init().await;
    let rt = FakeRuntime::new("runc", srv.addr.port());
    let sbx = Sandboxes::builder().local(rt).state_dir(dir.path()).build();

    let sb = sbx
        .create(CreateOptions::new(ProviderKind::Local, "img"))
        .await
        .unwrap();
    assert_eq!(recorded_new_machines(&srv), vec![(true, 64)]);

    srv.state.initialized.store(false, Ordering::Release);
    let _ = sb.clone().spacesd().await.unwrap();
    assert_eq!(recorded_new_machines(&srv), vec![(true, 64), (false, 0)]);
}

#[tokio::test]
async fn concurrent_first_connects_send_new_machine_only_once() {
    let dir = tempfile::tempdir().unwrap();
    let srv = mock_tracking_init().await;
    let rt = FakeRuntime::new("runc", srv.addr.port());
    *rt.image_spacesd.lock().unwrap() = None;
    let sbx1 = Sandboxes::builder()
        .local(rt.clone())
        .state_dir(dir.path())
        .build();
    let sbx2 = Sandboxes::builder()
        .local(rt.clone())
        .state_dir(dir.path())
        .build();

    let _ = sbx1
        .create(CreateOptions::new(ProviderKind::Local, "img").name("race"))
        .await
        .unwrap();

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    *srv.state.init_gate.lock().unwrap() = Some((entered_tx, release_rx));

    let h1 = sbx1.connect("race").await.unwrap();
    let h2 = sbx2.connect("race").await.unwrap();
    let t1 = tokio::spawn(async move { h1.spacesd().await.unwrap() });
    entered_rx.await.unwrap();

    let t2 = tokio::spawn(async move { h2.spacesd().await.unwrap() });
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    // While t1 holds the per-sandbox init lock, t2 has not called Init.
    assert_eq!(recorded_new_machines(&srv), vec![(true, 64)]);

    let _ = release_tx.send(());
    t1.await.unwrap();
    t2.await.unwrap();

    // Only one `new_machine: true` Init ran; t2 saw `caps.initialized == true`
    // after acquiring the lock and returned without rotating again.
    let inits = recorded_new_machines(&srv);
    assert_eq!(inits, vec![(true, 64)], "{inits:?}");
}

#[tokio::test]
async fn stale_handle_does_not_clear_recreated_sandbox_flag() {
    let dir = tempfile::tempdir().unwrap();
    let srv1 = mock_tracking_init().await;
    let rt = FakeRuntime::new("runc", srv1.addr.port());
    *rt.image_spacesd.lock().unwrap() = None;
    let sbx = Sandboxes::builder()
        .local(rt.clone())
        .state_dir(dir.path())
        .build();

    let _ = sbx
        .create(CreateOptions::new(ProviderKind::Local, "img").name("reuse"))
        .await
        .unwrap();
    let stale = sbx.connect("reuse").await.unwrap();

    // Delete and recreate under the same name (new instance_id, new port).
    sbx.delete("reuse").await.unwrap();
    let srv2 = mock_tracking_init().await;
    rt.set_default_port(srv2.addr.port());
    let _ = sbx
        .create(CreateOptions::new(ProviderKind::Local, "img").name("reuse"))
        .await
        .unwrap();

    // Stale handle finishes init against the old server: must NOT clear the
    // recreated sandbox's `needs_new_machine` flag.
    let _ = stale.spacesd().await.unwrap();
    assert_eq!(read_state(dir.path(), "reuse")[NEEDS_NEW_MACHINE_KEY], true);

    // Connecting to the recreated sandbox still sends `new_machine: true`.
    let _ = sbx.connect("reuse").await.unwrap().spacesd().await.unwrap();
    assert_eq!(recorded_new_machines(&srv2), vec![(true, 64)]);
    assert!(
        read_state(dir.path(), "reuse")
            .get(NEEDS_NEW_MACHINE_KEY)
            .is_none()
    );
}

#[tokio::test]
async fn preexisting_create_retry_preserves_initialized_state() {
    let dir = tempfile::tempdir().unwrap();
    let srv = mock_tracking_init().await;
    let rt = FakeRuntime::new("runc", srv.addr.port());
    let sbx = Sandboxes::builder()
        .local(rt.clone())
        .state_dir(dir.path())
        .build();

    let _ = sbx
        .create(CreateOptions::new(ProviderKind::Local, "img").name("idemp"))
        .await
        .unwrap();
    assert_eq!(recorded_new_machines(&srv), vec![(true, 64)]);

    // Simulate restart + idempotent `create` over the existing name.
    srv.state.initialized.store(false, Ordering::Release);
    let _ = sbx
        .create(CreateOptions::new(ProviderKind::Local, "img").name("idemp"))
        .await
        .unwrap();
    assert_eq!(recorded_new_machines(&srv), vec![(true, 64), (false, 0)]);
}
