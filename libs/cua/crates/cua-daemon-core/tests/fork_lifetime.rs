//! When a sandbox's lifetime passes, the daemon ends that sandbox and not
//! the forks made of it or of a checkpoint of it. Fakes only (temp dirs, no
//! host processes).

use async_trait::async_trait;
use cua_daemon_core::{Runtime, RuntimeConfig, guard::Records};
use cua_sandbox_core::{
    CHECKPOINT_DIR, InstanceStatus, LocalEndpoints, LocalExpiry, LocalInstance, LocalRuntime,
    LocalStartSpec, LocalState, LocalSummary, RuntimeError, RuntimeResult, SandboxState,
};
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
struct Engine {
    instances: Mutex<BTreeSet<String>>,
    /// Runs once, while the first delete does.
    during_delete: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Engine {
    fn instance(&self, name: &str) -> LocalInstance {
        self.instances.lock().unwrap().insert(name.into());
        LocalInstance {
            name: name.into(),
            backend: "qemu".into(),
            status: InstanceStatus::Running,
            endpoints: LocalEndpoints {
                host: "127.0.0.1".into(),
                ports: [(8080, 1)].into(),
                ..Default::default()
            },
        }
    }

    fn names(&self) -> Vec<String> {
        self.instances.lock().unwrap().iter().cloned().collect()
    }
}

#[async_trait]
impl LocalRuntime for Engine {
    fn backend(&self) -> String {
        "qemu".into()
    }
    async fn start(&self, spec: &LocalStartSpec) -> RuntimeResult<LocalInstance> {
        Ok(self.instance(&spec.name))
    }
    async fn stop(&self, _: &str) -> RuntimeResult<()> {
        Ok(())
    }
    async fn resume(&self, name: &str) -> RuntimeResult<LocalInstance> {
        Ok(self.instance(name))
    }
    async fn fork(&self, _: &str, new_name: &str) -> RuntimeResult<()> {
        self.instances.lock().unwrap().insert(new_name.into());
        Ok(())
    }
    async fn start_fork(&self, _: &str, spec: &LocalStartSpec) -> RuntimeResult<LocalInstance> {
        Ok(self.instance(&spec.name))
    }
    async fn checkpoint_shared(&self, _: &str, _: &str) -> RuntimeResult<bool> {
        Ok(false)
    }
    async fn list(&self) -> RuntimeResult<Vec<LocalSummary>> {
        Ok(vec![])
    }
    async fn status(&self, name: &str) -> RuntimeResult<InstanceStatus> {
        if self.instances.lock().unwrap().contains(name) {
            Ok(InstanceStatus::Running)
        } else {
            Err(RuntimeError::NotFound(name.into()))
        }
    }
    async fn delete(&self, name: &str) -> RuntimeResult<()> {
        let during = self.during_delete.lock().unwrap().take();
        if let Some(during) = during {
            during();
        }
        self.instances.lock().unwrap().remove(name);
        Ok(())
    }
    async fn endpoints(&self, name: &str) -> RuntimeResult<LocalEndpoints> {
        Ok(self.instance(name).endpoints)
    }
}

#[tokio::test]
async fn the_daemon_ends_an_expired_sandbox_and_keeps_its_forks() {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("sandboxes");
    let engine = Arc::new(Engine::default());
    engine.instance("src");
    let rt = Runtime::new(RuntimeConfig {
        state_dir: Some(state_dir.clone()),
        spaces_home: Some(dir.path().to_path_buf()),
        local: Some(engine.clone()),
        ..Default::default()
    })
    .unwrap();
    let state = rt.sandboxes().state().clone();
    state
        .save(&SandboxState::Local(LocalState {
            name: "src".into(),
            runtime_type: "qemu".into(),
            host: "127.0.0.1".into(),
            api_port: 1,
            status: "running".into(),
            created_at: "2026-01-01T00:00:00+00:00".into(),
            extra: [("services".to_string(), json!({}))].into_iter().collect(),
            ..Default::default()
        }))
        .unwrap();
    rt.set_lifetime("src", Duration::ZERO, LocalExpiry::Delete)
        .await
        .unwrap();

    rt.checkpoint("src", "ck").await.unwrap();
    // As an earlier Cua wrote it, with the whole state of its source.
    let old = json!({
        "name": "old",
        "source": "src",
        "runtime_type": "qemu",
        "created_at": "2026-01-01T00:00:00+00:00",
        "template": state.load_raw("src").unwrap(),
    });
    assert!(old["template"]["expires_at_unix"].is_u64());
    std::fs::write(
        state_dir.join(CHECKPOINT_DIR).join("old.json"),
        serde_json::to_vec(&old).unwrap(),
    )
    .unwrap();
    for (source, fork) in [("src", "f1"), ("ck", "f2"), ("old", "f3")] {
        rt.fork(source, fork, Default::default()).await.unwrap();
    }

    // The guard that ends VMs without a daemon reads the same records.
    let lifetimes = Records::load(dir.path()).unwrap().lifetimes;
    assert_eq!(lifetimes.keys().collect::<Vec<_>>(), ["src"]);

    assert_eq!(rt.reap_expired().await, ["src"]);
    assert!(state.load("src").is_none());
    assert_eq!(engine.names(), ["f1", "f2", "f3"]);
    for fork in ["f1", "f2", "f3"] {
        assert!(state.load(fork).is_some(), "{fork}");
    }
    assert!(rt.reap_expired().await.is_empty());
}

/// A deleted sandbox's port may be another one's next: what was forwarded to
/// it is closed with it.
#[tokio::test]
async fn a_deleted_sandbox_leaves_no_forward_open() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(Engine::default());
    let rt = Runtime::new(RuntimeConfig {
        state_dir: Some(dir.path().join("sandboxes")),
        spaces_home: Some(dir.path().to_path_buf()),
        local: Some(engine.clone()),
        ..Default::default()
    })
    .unwrap();
    for name in ["src", "other"] {
        engine.instance(name);
        rt.sandboxes()
            .state()
            .save(&SandboxState::Local(LocalState {
                name: name.into(),
                runtime_type: "qemu".into(),
                host: "127.0.0.1".into(),
                api_port: 1,
                exposed_ports: Some([("8080".to_string(), 1)].into()),
                status: "running".into(),
                created_at: "2026-01-01T00:00:00+00:00".into(),
                extra: [("services".to_string(), json!({}))].into_iter().collect(),
                ..Default::default()
            }))
            .unwrap();
    }
    let gone = rt.forward("src", 8080).await.unwrap();
    let kept = rt.forward("other", 8080).await.unwrap();
    assert!(gone.local_addr.is_some());
    rt.delete("src").await.unwrap();
    assert!(rt.close_forward(&gone.id).is_err(), "closed already");
    rt.close_forward(&kept.id).unwrap();
}

/// Ending one sandbox takes a while. Another one of the same pass whose owner
/// extends it meanwhile, or whose name is a new sandbox's by then, is kept.
#[tokio::test]
async fn a_sandbox_extended_while_another_one_ends_is_kept() {
    for replaced in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::default());
        let rt = Runtime::new(RuntimeConfig {
            state_dir: Some(dir.path().join("sandboxes")),
            spaces_home: Some(dir.path().to_path_buf()),
            local: Some(engine.clone()),
            ..Default::default()
        })
        .unwrap();
        let state = rt.sandboxes().state().clone();
        let save = |state: &cua_sandbox_core::StateStore, name: &str| {
            state
                .save(&SandboxState::Local(LocalState {
                    name: name.into(),
                    runtime_type: "qemu".into(),
                    host: "127.0.0.1".into(),
                    api_port: 1,
                    status: "running".into(),
                    created_at: "2026-01-01T00:00:00+00:00".into(),
                    extra: [("services".to_string(), json!({}))].into_iter().collect(),
                    ..Default::default()
                }))
                .unwrap();
        };
        for name in ["first", "second"] {
            engine.instance(name);
            save(&state, name);
            rt.set_lifetime(name, Duration::ZERO, LocalExpiry::Delete)
                .await
                .unwrap();
        }
        let sandboxes = rt.sandboxes().clone();
        *engine.during_delete.lock().unwrap() = Some(Box::new(move || {
            if replaced {
                save(sandboxes.state(), "second");
            } else {
                sandboxes
                    .set_local_expiry("second", Duration::from_secs(3600), None)
                    .unwrap();
            }
        }));
        assert_eq!(rt.reap_expired().await, ["first"], "replaced: {replaced}");
        assert_eq!(engine.names(), ["second"], "replaced: {replaced}");
        assert!(state.load("second").is_some());
    }
}
