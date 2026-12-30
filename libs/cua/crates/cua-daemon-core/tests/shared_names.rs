//! A sandbox on this machine and one at a provider may have one name, but
//! only one of them has the state file of that name: what is done to one never
//! reaches the other. Fakes only (temp dirs, no host processes).

use async_trait::async_trait;
use cua_daemon_core::{Runtime, RuntimeConfig};
use cua_sandbox_core::{
    CreateOptions, Error, ImageMode, InstanceStatus, LocalEndpoints, LocalInstance, LocalRuntime,
    LocalStartSpec, LocalState, LocalSummary, PortExposure, Provider, ProviderCapabilities,
    ProviderCreate, ProviderInstance, ProviderKind, Result, RunKind, RuntimeError, RuntimeResult,
    SandboxState, ServiceEndpoint, Status,
};
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

/// This machine's instances, or the provider's, by name.
#[derive(Default)]
struct Live(Mutex<BTreeSet<String>>);

impl Live {
    fn of(names: &[&str]) -> Arc<Self> {
        Arc::new(Self(Mutex::new(
            names.iter().map(|n| n.to_string()).collect(),
        )))
    }
    fn names(&self) -> Vec<String> {
        self.0.lock().unwrap().iter().cloned().collect()
    }
    fn has(&self, name: &str) -> bool {
        self.0.lock().unwrap().contains(name)
    }
    fn remove(&self, name: &str) -> bool {
        self.0.lock().unwrap().remove(name)
    }
}

struct Here(Arc<Live>);

#[async_trait]
impl LocalRuntime for Here {
    fn backend(&self) -> String {
        "qemu".into()
    }
    async fn start(&self, spec: &LocalStartSpec) -> RuntimeResult<LocalInstance> {
        self.0.0.lock().unwrap().insert(spec.name.clone());
        Ok(LocalInstance {
            name: spec.name.clone(),
            backend: "qemu".into(),
            status: InstanceStatus::Running,
            endpoints: LocalEndpoints::default(),
        })
    }
    async fn stop(&self, _: &str) -> RuntimeResult<()> {
        Ok(())
    }
    async fn resume(&self, name: &str) -> RuntimeResult<LocalInstance> {
        Err(RuntimeError::NotFound(name.into()))
    }
    async fn list(&self) -> RuntimeResult<Vec<LocalSummary>> {
        let one = |name: String| LocalSummary {
            name,
            backend: "qemu".into(),
            status: InstanceStatus::Running,
        };
        Ok(self.0.names().into_iter().map(one).collect())
    }
    async fn status(&self, name: &str) -> RuntimeResult<InstanceStatus> {
        if self.0.has(name) {
            Ok(InstanceStatus::Running)
        } else {
            Err(RuntimeError::NotFound(name.into()))
        }
    }
    async fn delete(&self, name: &str) -> RuntimeResult<()> {
        if self.0.remove(name) {
            Ok(())
        } else {
            Err(RuntimeError::NotFound(name.into()))
        }
    }
    async fn endpoints(&self, _: &str) -> RuntimeResult<LocalEndpoints> {
        Ok(LocalEndpoints::default())
    }
}

struct There(Arc<Live>);

#[async_trait]
impl Provider for There {
    fn name(&self) -> &'static str {
        "e2b"
    }
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            kinds: vec![RunKind::Container],
            runtime: "firecracker",
            arches: vec!["amd64"],
            image_mode: ImageMode::Direct,
            ports: PortExposure::Https,
            command: false,
            env_to_entrypoint: false,
            private_registry: false,
            suspend: false,
            max_cpus: None,
            max_memory_mb: None,
            credential_env: &[],
            gpus: vec![],
        }
    }
    fn check_configured(&self) -> Result<()> {
        Ok(())
    }
    async fn create(&self, spec: &ProviderCreate) -> Result<ProviderInstance> {
        Err(Error::NotFound(spec.name.clone()))
    }
    async fn get(&self, id: &str) -> Result<ProviderInstance> {
        if self.0.has(id) {
            Ok(ProviderInstance::new(id, id, Status::Running))
        } else {
            Err(Error::NotFound(id.into()))
        }
    }
    async fn list(&self) -> Result<Vec<ProviderInstance>> {
        Ok(vec![])
    }
    async fn delete(&self, id: &str) -> Result<()> {
        self.0.remove(id);
        Ok(())
    }
    fn endpoint(&self, _: &ProviderInstance, _: u16) -> Result<ServiceEndpoint> {
        Err(Error::NotFound("no ports".into()))
    }
}

/// A runtime with these instances, and the record of `e2b:box`.
fn runtime(dir: &std::path::Path, here: &Arc<Live>, there: &Arc<Live>) -> Runtime {
    let rt = Runtime::new(RuntimeConfig {
        state_dir: Some(dir.join("sandboxes")),
        spaces_home: Some(dir.to_path_buf()),
        local: Some(Arc::new(Here(here.clone()))),
        providers: Some(vec![Arc::new(There(there.clone()))]),
        ..Default::default()
    })
    .unwrap();
    let record = SandboxState::Local(LocalState {
        name: "box".into(),
        runtime_type: "e2b".into(),
        status: "running".into(),
        created_at: "2026-01-01T00:00:00+00:00".into(),
        extra: [
            ("contrib_provider".to_string(), json!("e2b")),
            ("contrib_id".to_string(), json!("box")),
            ("services".to_string(), json!({})),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    });
    rt.sandboxes().state().save(&record).unwrap();
    rt
}

/// An instance on this machine with no record of its own is listed as
/// `local:box`. Deleting that leaves the provider's `box` running and known.
#[tokio::test]
async fn deleting_a_local_sandbox_keeps_a_providers_one_of_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let (here, there) = (Live::of(&["box"]), Live::of(&["box"]));
    let rt = runtime(dir.path(), &here, &there);
    let ids: Vec<String> = rt
        .list(None)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(ids, ["e2b:box", "local:box"]);

    rt.delete("local:box").await.unwrap();
    assert_eq!(there.names(), ["box"], "the provider's was deleted");
    assert!(here.names().is_empty());
    // Nor does deleting it once more.
    assert!(rt.delete("local:box").await.is_err());
    assert_eq!(there.names(), ["box"]);

    rt.delete("e2b:box").await.unwrap();
    assert!(there.names().is_empty());
    assert!(rt.sandboxes().state().load("box").is_none());
}

/// Recorded over, a provider's sandbox would run on (and cost) unseen.
#[tokio::test]
async fn a_local_create_does_not_take_a_providers_record() {
    let dir = tempfile::tempdir().unwrap();
    let (here, there) = (Live::of(&[]), Live::of(&["box"]));
    let rt = runtime(dir.path(), &here, &there);
    let before = rt.sandboxes().state().load("box");
    let o = CreateOptions::new(ProviderKind::Local, "example.invalid/x:1").name("box");
    let made = rt.sandboxes().create(o).await;
    assert!(matches!(&made, Err(Error::InvalidArgument(m)) if m.contains("e2b:box")));
    assert!(here.names().is_empty());
    assert_eq!(rt.sandboxes().state().load("box"), before);
}
