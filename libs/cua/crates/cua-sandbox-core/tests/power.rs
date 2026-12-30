//! Turning sandboxes off and on: each provider's power control (suspend,
//! stop, none), the state it leaves behind, and turning on a suspended, a
//! stopped and a running one. Fakes only (temp state dir, an in-memory
//! runtime and provider, no host processes).

use async_trait::async_trait;
use cua_sandbox_core::{
    Error, ImageMode, InstanceStatus, LocalEndpoints, LocalExpiry, LocalInstance, LocalRuntime,
    LocalStartSpec, LocalState, LocalSummary, PortExposure, PowerControl, PowerState, Provider,
    ProviderCapabilities, ProviderCreate, ProviderInstance, ProviderKind, Result, RunKind,
    RuntimeError, RuntimeResult, SandboxState, Sandboxes, ServiceEndpoint, Status, StopReason,
};
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

/// Instances by name, and every lifecycle call made.
#[derive(Default)]
struct Runtime {
    instances: Mutex<HashMap<String, InstanceStatus>>,
    calls: Mutex<Vec<String>>,
    /// The engine's exit record of each stopped instance.
    exits: Mutex<HashMap<String, StopReason>>,
    /// An instance the engine restarted behind a new gateway, and the host
    /// port its agent listens on now ([`LocalRuntime::mend`]).
    mended: Mutex<HashMap<String, u16>>,
}

impl Runtime {
    fn set(&self, name: &str, status: InstanceStatus) {
        self.instances.lock().unwrap().insert(name.into(), status);
    }

    /// The instance stopped on its own, the engine recording `reason`.
    fn exit(&self, name: &str, reason: StopReason) {
        self.set(name, InstanceStatus::Stopped);
        self.exits.lock().unwrap().insert(name.into(), reason);
    }

    fn calls(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }

    fn call(&self, op: &str, name: &str) {
        self.calls.lock().unwrap().push(format!("{op} {name}"));
    }
}

#[async_trait]
impl LocalRuntime for Runtime {
    fn backend(&self) -> String {
        "fake".into()
    }

    async fn start(&self, spec: &LocalStartSpec) -> RuntimeResult<LocalInstance> {
        Err(RuntimeError::Other(format!("unused: {}", spec.name)))
    }

    async fn stop(&self, name: &str) -> RuntimeResult<()> {
        self.call("stop", name);
        self.set(name, InstanceStatus::Stopped);
        Ok(())
    }

    async fn suspend(&self, name: &str) -> RuntimeResult<()> {
        self.call("suspend", name);
        self.set(name, InstanceStatus::Paused);
        Ok(())
    }

    async fn resume(&self, name: &str) -> RuntimeResult<LocalInstance> {
        self.call("resume", name);
        self.set(name, InstanceStatus::Running);
        Ok(LocalInstance {
            name: name.into(),
            backend: "fake".into(),
            status: InstanceStatus::Running,
            endpoints: LocalEndpoints::default(),
        })
    }

    fn power_control(&self, runtime_type: &str) -> Option<PowerControl> {
        match runtime_type {
            "runc" => Some(PowerControl::Suspend),
            "lume" => Some(PowerControl::Stop),
            _ => None,
        }
    }

    async fn list(&self) -> RuntimeResult<Vec<LocalSummary>> {
        Ok(vec![])
    }

    async fn stop_reason(&self, name: &str, _rt: &str) -> RuntimeResult<Option<StopReason>> {
        let stopped = self.instances.lock().unwrap().get(name) == Some(&InstanceStatus::Stopped);
        Ok(self
            .exits
            .lock()
            .unwrap()
            .get(name)
            .copied()
            .filter(|_| stopped))
    }

    async fn mend(&self, name: &str, _rt: &str) -> RuntimeResult<Option<LocalInstance>> {
        let port = self.mended.lock().unwrap().remove(name);
        Ok(port.map(|p| LocalInstance {
            name: name.into(),
            backend: "fake".into(),
            status: InstanceStatus::Running,
            endpoints: LocalEndpoints {
                host: "127.0.0.1".into(),
                ports: [(3211, p)].into(),
                ..Default::default()
            },
        }))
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
        self.instances.lock().unwrap().remove(name);
        Ok(())
    }

    async fn endpoints(&self, _name: &str) -> RuntimeResult<LocalEndpoints> {
        Ok(LocalEndpoints::default())
    }
}

fn local(name: &str, runtime_type: &str) -> SandboxState {
    SandboxState::Local(LocalState {
        name: name.into(),
        runtime_type: runtime_type.into(),
        host: "127.0.0.1".into(),
        api_port: 1,
        status: "running".into(),
        ..Default::default()
    })
}

fn env() -> (tempfile::TempDir, Arc<Runtime>, Sandboxes) {
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(Runtime::default());
    let sbx = Sandboxes::builder()
        .local(rt.clone())
        .state_dir(dir.path())
        .build();
    (dir, rt, sbx)
}

#[tokio::test]
async fn a_container_suspends_and_resumes() {
    let (_dir, rt, sbx) = env();
    sbx.state().save(&local("box", "runc")).unwrap();
    rt.set("box", InstanceStatus::Running);
    assert_eq!(sbx.power_control("box"), Some(PowerControl::Suspend));
    assert_eq!(sbx.power_state("box"), Some(PowerState::Running));

    assert_eq!(sbx.power_off("box").await.unwrap(), PowerState::Suspended);
    assert_eq!(rt.calls(), ["suspend box"]);
    assert_eq!(sbx.power_state("box"), Some(PowerState::Suspended));

    sbx.power_on("box").await.unwrap();
    assert_eq!(rt.calls(), ["resume box"]);
    assert_eq!(sbx.power_state("box"), Some(PowerState::Running));
}

#[tokio::test]
async fn a_vm_without_a_pause_stops_and_boots_again() {
    let (_dir, rt, sbx) = env();
    sbx.state().save(&local("mac", "lume")).unwrap();
    rt.set("mac", InstanceStatus::Running);
    assert_eq!(sbx.power_control("mac"), Some(PowerControl::Stop));

    assert_eq!(sbx.power_off("mac").await.unwrap(), PowerState::Stopped);
    assert_eq!(rt.calls(), ["stop mac"]);
    assert_eq!(sbx.power_state("mac"), Some(PowerState::Stopped));

    sbx.power_on("mac").await.unwrap();
    assert_eq!(rt.calls(), ["resume mac"]);
    assert_eq!(sbx.power_state("mac"), Some(PowerState::Running));
}

#[tokio::test]
async fn turning_on_a_running_sandbox_only_records_it() {
    let (_dir, rt, sbx) = env();
    // The record says suspended; the runtime says it runs (resumed
    // elsewhere): nothing is called, and the record catches up.
    let mut s = local("box", "runc");
    if let SandboxState::Local(l) = &mut s {
        l.status = "suspended".into();
    }
    sbx.state().save(&s).unwrap();
    rt.set("box", InstanceStatus::Running);
    sbx.power_on("box").await.unwrap();
    assert!(rt.calls().is_empty());
    assert_eq!(sbx.power_state("box"), Some(PowerState::Running));
}

#[tokio::test]
async fn sandboxes_without_a_power_control_refuse_by_name() {
    let (_dir, rt, sbx) = env();
    sbx.state().save(&local("odd", "qemu-docker")).unwrap();
    rt.set("odd", InstanceStatus::Running);
    assert_eq!(sbx.power_control("odd"), None);
    match sbx.power_off("odd").await {
        Err(Error::Unsupported { provider, op }) => {
            assert_eq!(provider, ProviderKind::Local);
            assert_eq!(
                op,
                "turning odd off and on (qemu-docker cannot suspend or stop it)"
            );
        }
        other => panic!("expected Unsupported, got {other:?}"),
    }
    assert!(rt.calls().is_empty());

    // No such sandbox.
    assert_eq!(sbx.power_control("nope"), None);
    assert!(matches!(
        sbx.power_off("nope").await,
        Err(Error::NotFound(_))
    ));
}

/// A provider whose instances stop and start (a cloud VM platform).
#[derive(Default)]
struct StopStart {
    calls: Mutex<Vec<String>>,
}

#[async_trait]
impl Provider for StopStart {
    fn name(&self) -> &'static str {
        "e2b"
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            kinds: vec![RunKind::Vm],
            runtime: "fake",
            arches: vec!["amd64"],
            image_mode: ImageMode::Direct,
            ports: PortExposure::None,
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
        Ok(ProviderInstance::new(id, id, Status::Running))
    }

    async fn list(&self) -> Result<Vec<ProviderInstance>> {
        Ok(vec![])
    }

    async fn delete(&self, _id: &str) -> Result<()> {
        Ok(())
    }

    fn endpoint(&self, _: &ProviderInstance, _port: u16) -> Result<ServiceEndpoint> {
        Err(Error::NotFound("no ports".into()))
    }

    fn power(&self) -> Option<PowerControl> {
        Some(PowerControl::Stop)
    }

    async fn stop(&self, id: &str) -> Result<()> {
        self.calls.lock().unwrap().push(format!("stop {id}"));
        Ok(())
    }

    async fn start(&self, id: &str) -> Result<ProviderInstance> {
        self.calls.lock().unwrap().push(format!("start {id}"));
        Ok(ProviderInstance::new(id, id, Status::Running))
    }
}

#[tokio::test]
async fn a_provider_reports_its_own_power_control() {
    let dir = tempfile::tempdir().unwrap();
    let provider = Arc::new(StopStart::default());
    let sbx = Sandboxes::builder()
        .provider(provider.clone())
        .state_dir(dir.path())
        .build();
    let mut s = local("vm", "e2b");
    if let SandboxState::Local(l) = &mut s {
        l.extra.insert("contrib_provider".into(), json!("e2b"));
        l.extra.insert("contrib_id".into(), json!("i-123"));
    }
    sbx.state().save(&s).unwrap();
    assert_eq!(sbx.power_control("vm"), Some(PowerControl::Stop));
    assert_eq!(sbx.power_off("vm").await.unwrap(), PowerState::Stopped);
    assert_eq!(sbx.power_state("vm"), Some(PowerState::Stopped));
    sbx.power_on("vm").await.unwrap();
    assert_eq!(sbx.power_state("vm"), Some(PowerState::Running));
    assert_eq!(
        *provider.calls.lock().unwrap(),
        ["stop i-123", "start i-123"]
    );
}

#[tokio::test]
async fn a_sandbox_that_stops_on_its_own_says_why_until_it_starts_again() {
    let (_dir, rt, sbx) = env();
    sbx.state().save(&local("box", "runc")).unwrap();
    rt.set("box", InstanceStatus::Running);
    assert!(sbx.note_unasked_stops().await.is_empty());
    assert_eq!(sbx.get("box").await.unwrap().stop_reason, None);

    // The guest kernel kills it for memory: nobody asked.
    let oom = StopReason {
        exit_code: 137,
        out_of_memory: true,
    };
    rt.exit("box", oom);
    let info = sbx.get("box").await.unwrap();
    assert_eq!(info.status, Status::Stopped);
    assert_eq!(info.stop_reason, Some(oom));
    assert_eq!(oom.words(), "out of memory");
    // Recorded once: stopped, and why, for every UI that reads the record.
    assert_eq!(sbx.power_state("box"), Some(PowerState::Stopped));
    assert_eq!(sbx.stop_reason("box"), Some(oom));
    assert!(sbx.note_unasked_stops().await.is_empty());
    let listed = sbx.list().await.unwrap();
    let row = listed.iter().find(|i| i.name == "box").unwrap();
    assert_eq!(row.stop_reason, Some(oom));

    // Started again: the reason belonged to the last stop.
    sbx.power_on("box").await.unwrap();
    assert_eq!(sbx.power_state("box"), Some(PowerState::Running));
    assert_eq!(sbx.stop_reason("box"), None);
}

#[tokio::test]
async fn the_watch_finds_a_stop_nobody_listed() {
    let (_dir, rt, sbx) = env();
    sbx.state().save(&local("box", "runc")).unwrap();
    let crash = StopReason {
        exit_code: 1,
        out_of_memory: false,
    };
    rt.exit("box", crash);
    assert_eq!(
        sbx.note_unasked_stops().await,
        vec![("box".to_string(), crash)]
    );
    assert_eq!(
        sbx.stop_reason("box").map(|r| r.words()).as_deref(),
        Some("exited with code 1")
    );
}

#[tokio::test]
async fn one_sandbox_can_be_looked_at_for_an_unasked_stop() {
    let (_dir, rt, sbx) = env();
    sbx.state().save(&local("box", "runc")).unwrap();
    sbx.state().save(&local("other", "runc")).unwrap();
    rt.set("box", InstanceStatus::Running);
    rt.set("other", InstanceStatus::Running);
    // Running: nothing to say, and nothing recorded.
    assert_eq!(sbx.unasked_stop("box").await, None);
    assert_eq!(sbx.unasked_stop("missing").await, None);
    let killed = StopReason {
        exit_code: 137,
        out_of_memory: false,
    };
    rt.exit("box", killed);
    // Only the one asked about is looked at, and it is recorded as stopped.
    assert_eq!(sbx.unasked_stop("box").await, Some(killed));
    assert_eq!(sbx.stop_reason("box"), Some(killed));
    assert_eq!(sbx.stop_reason("other"), None);
    // Already recorded as stopped: it is not an unasked stop again.
    assert_eq!(sbx.unasked_stop("box").await, None);
}

#[tokio::test]
async fn a_stop_that_was_asked_for_has_no_reason() {
    let (_dir, rt, sbx) = env();
    sbx.state().save(&local("mac", "lume")).unwrap();
    rt.set("mac", InstanceStatus::Running);
    sbx.power_off("mac").await.unwrap();
    // Whatever the engine kept about how it ended, it was asked to stop.
    rt.exit(
        "mac",
        StopReason {
            exit_code: 137,
            out_of_memory: false,
        },
    );
    assert!(sbx.note_unasked_stops().await.is_empty());
    assert_eq!(sbx.get("mac").await.unwrap().stop_reason, None);
    assert_eq!(sbx.stop_reason("mac"), None);
}

/// A VM the engine restarted behind a new network gateway listens on new
/// host ports, and the watch had recorded its restart as a stop: the record
/// catches up (running, at the new port), and the caller is told so it drops
/// what it holds for the old run.
#[tokio::test]
async fn a_vm_mended_behind_a_new_gateway_is_recorded_running_at_its_new_port() {
    let (_dir, rt, sbx) = env();
    let mut s = local("mac", "lume");
    if let SandboxState::Local(l) = &mut s {
        l.status = "stopped".into();
    }
    sbx.state().save(&s).unwrap();
    rt.set("mac", InstanceStatus::Running);
    // Nothing to mend: nothing reported, the record is left as it is.
    assert!(sbx.mend_local().await.is_empty());
    rt.mended.lock().unwrap().insert("mac".into(), 9999);
    assert_eq!(sbx.mend_local().await, ["mac"]);
    assert_eq!(sbx.power_state("mac"), Some(PowerState::Running));
    match sbx.state().load("mac") {
        Some(SandboxState::Local(l)) => assert_eq!(l.api_port, 9999),
        other => panic!("{other:?}"),
    }
    // Told once.
    assert!(sbx.mend_local().await.is_empty());
}

/// A lifetime that ended by turning the sandbox off is over: turned on again,
/// it stays on. One that has not passed, or that deletes, still holds.
#[tokio::test]
async fn a_sandbox_its_lifetime_turned_off_stays_on_once_started() {
    let (_dir, rt, sbx) = env();
    for (name, kind) in [("box", "runc"), ("mac", "lume")] {
        sbx.state().save(&local(name, kind)).unwrap();
        rt.set(name, InstanceStatus::Running);
        let end = |action| sbx.set_local_expiry(name, Duration::ZERO, Some(action));
        end(LocalExpiry::Suspend).unwrap();
        let later = SystemTime::now() + Duration::from_secs(1);
        assert_eq!(sbx.expired_local(later).len(), 1, "{name}");
        sbx.power_off(name).await.unwrap();
        assert!(sbx.expired_local(later).is_empty(), "{name}: off already");
        sbx.power_on(name).await.unwrap();
        assert!(sbx.expired_local(later).is_empty(), "{name}: ended again");

        let hour = Duration::from_secs(3600);
        sbx.set_local_expiry(name, hour, Some(LocalExpiry::Suspend))
            .unwrap();
        sbx.power_off(name).await.unwrap();
        sbx.power_on(name).await.unwrap();
        assert!(sbx.local_expiry(name).is_some(), "{name}: it has an hour");

        end(LocalExpiry::Delete).unwrap();
        sbx.power_off(name).await.unwrap();
        assert_eq!(sbx.expired_local(later).len(), 1, "{name}");
        sbx.power_on(name).await.unwrap();
        assert_eq!(sbx.expired_local(later).len(), 1, "{name}");
        sbx.state().delete(name).unwrap();
    }
}
