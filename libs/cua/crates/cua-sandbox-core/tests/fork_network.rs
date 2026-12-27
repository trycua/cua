//! A fork has its source's network settings: from a sandbox or from a
//! checkpoint, as created or as changed since, and never the default in
//! place of settings that cannot be read. Fakes only (temp state dir).

use async_trait::async_trait;
use cua_sandbox_core::state::NETWORK_KEY;
use cua_sandbox_core::{
    CreateOptions, Error, InstanceStatus, LocalEndpoints, LocalInstance, LocalRuntime,
    LocalStartSpec, LocalSummary, ProviderKind, RuntimeError, RuntimeResult, SandboxState,
    Sandboxes,
};
use cua_vmm::egress::{EgressPolicy, Enforcement};
use cua_vmm::network::{Applied, NetworkPreset, NetworkSettings};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

/// An engine that, like Lume, gives a fork no network settings of its own:
/// what a fork gets is what its start spec says.
#[derive(Default)]
struct Engine {
    instances: Mutex<BTreeSet<String>>,
    forks: Mutex<BTreeMap<String, LocalStartSpec>>,
    policy: Mutex<EgressPolicy>,
    /// What `kept_network` answers, by instance; `Err` when unreadable.
    kept: Mutex<BTreeMap<String, Result<NetworkSettings, String>>>,
}

impl Engine {
    fn instance(&self, name: &str) -> LocalInstance {
        self.instances.lock().unwrap().insert(name.into());
        LocalInstance {
            name: name.into(),
            backend: "lume".into(),
            status: InstanceStatus::Running,
            endpoints: LocalEndpoints {
                host: "127.0.0.1".into(),
                ..Default::default()
            },
        }
    }

    fn started(&self, fork: &str) -> LocalStartSpec {
        self.forks.lock().unwrap()[fork].clone()
    }
}

#[async_trait]
impl LocalRuntime for Engine {
    fn backend(&self) -> String {
        "lume".into()
    }
    async fn start(&self, spec: &LocalStartSpec) -> RuntimeResult<LocalInstance> {
        *self.policy.lock().unwrap() = spec.egress.clone();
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
        self.forks
            .lock()
            .unwrap()
            .insert(spec.name.clone(), spec.clone());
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
        self.instances.lock().unwrap().remove(name);
        Ok(())
    }
    async fn endpoints(&self, name: &str) -> RuntimeResult<LocalEndpoints> {
        Ok(self.instance(name).endpoints)
    }
    async fn egress(&self, _: &str) -> RuntimeResult<EgressPolicy> {
        Ok(self.policy.lock().unwrap().clone())
    }
    async fn set_egress(&self, _: &str, _: &EgressPolicy) -> RuntimeResult<Enforcement> {
        Ok(Enforcement::Host)
    }
    async fn set_network(&self, _: &str, _: &NetworkSettings) -> RuntimeResult<Applied> {
        Ok(Applied::Now)
    }
    async fn kept_network(&self, _: &str, name: &str) -> RuntimeResult<Option<NetworkSettings>> {
        self.kept
            .lock()
            .unwrap()
            .get(name)
            .cloned()
            .transpose()
            .map_err(RuntimeError::Other)
    }
}

struct World {
    _dir: tempfile::TempDir,
    engine: Arc<Engine>,
    sbx: Sandboxes,
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(Engine::default());
    let sbx = Sandboxes::builder()
        .local(engine.clone())
        .state_dir(dir.path())
        .build();
    World {
        _dir: dir,
        engine,
        sbx,
    }
}

impl World {
    async fn create(&self, settings: Option<NetworkSettings>) {
        let mut o = CreateOptions::new(ProviderKind::Local, "vm:img").name("src");
        o.services.clear();
        o.spacesd = Some(false);
        o.network_settings = settings;
        self.sbx.create(o).await.unwrap();
    }

    fn recorded(&self, name: &str) -> Option<NetworkSettings> {
        match self.sbx.state().load(name) {
            Some(SandboxState::Local(l)) => l.network_settings().unwrap(),
            other => panic!("no state for {name}: {other:?}"),
        }
    }

    /// Rewrites the recorded settings of `src` (`None`: a state file from
    /// before they were recorded).
    fn rewrite(&self, value: Option<serde_json::Value>) {
        let Some(SandboxState::Local(mut l)) = self.sbx.state().load("src") else {
            panic!("no state")
        };
        l.extra.remove(NETWORK_KEY);
        if let Some(v) = value {
            l.extra.insert(NETWORK_KEY.into(), v);
        }
        self.sbx.state().save(&SandboxState::Local(l)).unwrap();
    }

    /// `fork` was started with exactly `want`, and records it for its own
    /// forks.
    fn assert_forked(&self, fork: &str, want: &NetworkSettings) {
        let spec = self.engine.started(fork);
        assert_eq!(spec.network.as_ref(), Some(want), "{fork}");
        assert_eq!(
            spec.restrict_network,
            want.preset == NetworkPreset::None,
            "{fork}"
        );
        assert_eq!(spec.egress, want.custom, "{fork}");
        assert_eq!(self.recorded(fork).as_ref(), Some(want), "{fork}");
    }
}

fn deny(what: &str) -> EgressPolicy {
    EgressPolicy {
        deny: vec![what.into()],
        ..Default::default()
    }
}

fn custom(policy: EgressPolicy) -> NetworkSettings {
    NetworkSettings {
        preset: NetworkPreset::Custom,
        custom: policy,
        ..Default::default()
    }
}

#[tokio::test]
async fn a_fork_has_the_network_settings_of_its_source() {
    for want in [
        NetworkSettings::none(),
        custom(deny("10.0.0.0/8")),
        NetworkSettings {
            preset: NetworkPreset::Localhost,
            localhost_ports: vec![5432],
            ..Default::default()
        },
        NetworkSettings::preset(NetworkPreset::Unprotected),
        NetworkSettings::internet(),
    ] {
        let w = world();
        w.create(Some(want.clone())).await;
        w.sbx.fork("src", "f1").await.unwrap();
        w.assert_forked("f1", &want);
        // A fork of the fork, and a fork of a checkpoint.
        w.sbx.fork("f1", "f2").await.unwrap();
        w.assert_forked("f2", &want);
        w.sbx.checkpoint("src", "ck").await.unwrap();
        w.sbx.fork("ck", "f3").await.unwrap();
        w.assert_forked("f3", &want);
    }
}

#[tokio::test]
async fn a_fork_of_a_default_create_is_internet() {
    let w = world();
    w.create(None).await;
    w.sbx.fork("src", "f1").await.unwrap();
    w.assert_forked("f1", &NetworkSettings::internet());
}

/// Changed settings are what later forks get; a checkpoint keeps those of
/// when it was taken.
#[tokio::test]
async fn a_fork_follows_changed_settings_and_a_checkpoint_keeps_its_own() {
    let w = world();
    w.create(None).await;
    w.sbx
        .set_network("src", &NetworkSettings::none())
        .await
        .unwrap();
    w.sbx.checkpoint("src", "ck").await.unwrap();
    w.sbx.fork("src", "f1").await.unwrap();
    w.assert_forked("f1", &NetworkSettings::none());

    w.sbx
        .set_network("src", &NetworkSettings::internet())
        .await
        .unwrap();
    w.sbx
        .set_egress("src", &deny("192.168.0.0/16"))
        .await
        .unwrap();
    w.sbx.fork("src", "f2").await.unwrap();
    w.assert_forked("f2", &custom(deny("192.168.0.0/16")));
    w.sbx.fork("ck", "f3").await.unwrap();
    w.assert_forked("f3", &NetworkSettings::none());
}

/// Recorded settings that cannot be read refuse the fork before anything is
/// made, instead of starting it with the default.
#[tokio::test]
async fn unreadable_settings_refuse_the_fork() {
    for bad in [
        serde_json::json!({}),
        serde_json::json!(null),
        serde_json::json!("none"),
        serde_json::json!({"preset": "sealed"}),
        serde_json::json!({"preset": "none", "custom": {"deny": ["all"]}}),
    ] {
        let w = world();
        w.create(Some(NetworkSettings::none())).await;
        w.rewrite(Some(bad.clone()));
        for r in [
            w.sbx.fork("src", "f1").await.map(drop),
            w.sbx.checkpoint("src", "ck").await.map(drop),
        ] {
            match r {
                Err(Error::InvalidArgument(m)) => {
                    assert!(m.contains("network settings recorded for src"), "{m}")
                }
                other => panic!("{bad}: expected a refusal, got {other:?}"),
            }
        }
        assert!(w.engine.forks.lock().unwrap().is_empty());
        assert!(!w.engine.instances.lock().unwrap().contains("f1"));
        assert!(w.sbx.state().load("f1").is_none());
        assert!(w.sbx.checkpoint_record("ck").is_none());
    }
}

/// A sandbox from before its state file held network settings is forked with
/// what its engine keeps.
#[tokio::test]
async fn a_sandbox_without_a_record_uses_what_its_engine_keeps() {
    let w = world();
    w.create(None).await;
    w.rewrite(None);
    w.engine
        .kept
        .lock()
        .unwrap()
        .insert("src".into(), Ok(NetworkSettings::none()));
    w.sbx.checkpoint("src", "ck").await.unwrap();
    w.sbx.fork("src", "f1").await.unwrap();
    w.assert_forked("f1", &NetworkSettings::none());

    w.engine
        .kept
        .lock()
        .unwrap()
        .insert("src".into(), Err("truncated".into()));
    let e = w.sbx.fork("src", "f2").await.map(drop).unwrap_err();
    assert!(e.to_string().contains("truncated"), "{e}");
    assert!(!w.engine.instances.lock().unwrap().contains("f2"));

    // The checkpoint took them with it.
    w.engine.kept.lock().unwrap().clear();
    w.sbx.fork("ck", "f3").await.unwrap();
    w.assert_forked("f3", &NetworkSettings::none());

    // Nothing recorded anywhere: the engine decides.
    w.sbx.fork("src", "f4").await.unwrap();
    assert_eq!(w.engine.started("f4").network, None);
}
