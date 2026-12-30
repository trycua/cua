//! A lifetime belongs to the sandbox it was set on: a fork, of that sandbox
//! or of a checkpoint of it, has none until it is given one, and is recorded
//! with its own endpoints and create, not its source's. Fakes only (temp
//! state dir, no host processes).

use async_trait::async_trait;
use cua_sandbox_core::{
    CHECKPOINT_DIR, CheckpointRecord, InstanceStatus, LocalEndpoints, LocalExpiry, LocalInstance,
    LocalRuntime, LocalStartSpec, LocalState, LocalSummary, RuntimeError, RuntimeResult,
    SandboxState, Sandboxes,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

const HOUR: Duration = Duration::from_secs(3600);

#[derive(Default)]
struct Engine {
    instances: Mutex<BTreeSet<String>>,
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
                ports: [(3211, 50001)].into(),
                vnc: Some("127.0.0.1:50002".into()),
                serial_log: Some(format!("/vms/{name}/serial.log")),
                ..Default::default()
            },
        }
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
    async fn suspend(&self, _: &str) -> RuntimeResult<()> {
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
        assert_eq!(spec.ports, [3211], "the source's guest ports");
        Ok(self.instance(&spec.name))
    }
    async fn checkpoint_shared(&self, _: &str, _: &str) -> RuntimeResult<bool> {
        Ok(false)
    }
    async fn pin_checkpoint(&self, _: &str, _: &str, _: bool) -> RuntimeResult<()> {
        Ok(())
    }
    async fn import_checkpoint_on(
        &self,
        _: &str,
        _: &str,
        _: Value,
        _: Vec<(PathBuf, PathBuf)>,
    ) -> RuntimeResult<()> {
        Ok(())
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
}

struct World {
    dir: tempfile::TempDir,
    sbx: Sandboxes,
}

/// `src`, with every kind of record that is its own, ending in an hour.
fn world(action: LocalExpiry) -> World {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(Engine::default());
    engine.instance("src");
    let sbx = Sandboxes::builder()
        .local(engine)
        .state_dir(dir.path())
        .build();
    let Value::Object(extra) = json!({
        "services": {"env": 3211},
        "env_token": "secret",
        "network_settings": {"preset": "none", "custom_base": "none"},
        "create_id": "create-src",
        "stop_reason": "crash",
        "serial_log": "/vms/src/serial.log",
        "bulk": "/vms/src/bulk.img",
    }) else {
        unreachable!()
    };
    sbx.state()
        .save(&SandboxState::Local(LocalState {
            name: "src".into(),
            runtime_type: "qemu".into(),
            image: json!({"registry": "img"}),
            host: "127.0.0.1".into(),
            api_port: 40001,
            exposed_ports: Some([("3211".to_string(), 40001)].into()),
            vnc_port: Some(40002),
            qmp_port: Some(40003),
            disk_path: Some("/vms/src/disk.qcow2".into()),
            os_type: Some("linux".into()),
            memory_mb: Some(4096),
            cpu_count: Some(4),
            arch: Some("arm64".into()),
            status: "running".into(),
            created_at: "2026-01-01T00:00:00+00:00".into(),
            extra,
            ..Default::default()
        }))
        .unwrap();
    sbx.set_local_expiry("src", HOUR, Some(action)).unwrap();
    World { dir, sbx }
}

impl World {
    fn raw(&self, name: &str) -> serde_json::Map<String, Value> {
        self.sbx.state().load_raw(name).unwrap()
    }

    fn checkpoint_file(&self, name: &str) -> PathBuf {
        self.dir
            .path()
            .join(CHECKPOINT_DIR)
            .join(format!("{name}.json"))
    }

    /// Writes checkpoint `name` as an earlier Cua did: with the whole state
    /// of its source.
    fn legacy_checkpoint(&self, name: &str) -> CheckpointRecord {
        let rec: CheckpointRecord = serde_json::from_value(json!({
            "name": name,
            "source": "src",
            "runtime_type": "qemu",
            "created_at": "2026-01-01T00:00:00+00:00",
            "template": self.raw("src"),
        }))
        .unwrap();
        assert!(rec.template.extra.contains_key("expires_at_unix"));
        let path = self.checkpoint_file(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, serde_json::to_vec(&rec).unwrap()).unwrap();
        rec
    }

    /// `fork` has no lifetime and nothing else of `src`'s own, and has its
    /// configuration.
    fn assert_own(&self, fork: &str) {
        assert!(self.sbx.local_expiry(fork).is_none(), "{fork}");
        let raw = self.raw(fork);
        for key in [
            "expires_at_unix",
            "on_expire",
            "create_id",
            "stop_reason",
            "bulk",
        ] {
            assert!(!raw.contains_key(key), "{fork} has its source's {key}");
        }
        for (key, want) in [
            ("api_port", json!(50001)),
            ("exposed_ports", json!({"3211": 50001})),
            ("vnc_port", json!(50002)),
            ("qmp_port", json!(null)),
            ("disk_path", json!(null)),
            ("serial_log", json!(format!("/vms/{fork}/serial.log"))),
            ("status", json!("running")),
        ] {
            assert_eq!(raw[key], want, "{fork} {key}");
        }
        assert_ne!(raw["created_at"], self.raw("src")["created_at"]);
        for key in [
            "image",
            "os_type",
            "memory_mb",
            "cpu_count",
            "arch",
            "services",
        ] {
            assert_eq!(raw[key], self.raw("src")[key], "{fork} {key}");
        }
        assert_eq!(raw["network_settings"]["preset"], "none", "{fork}");
        assert!(
            !self
                .sbx
                .expired_local(SystemTime::now() + 1000 * HOUR)
                .iter()
                .any(|(n, _)| n == fork),
            "{fork} would be ended"
        );
    }
}

#[tokio::test]
async fn a_fork_of_a_sandbox_with_a_lifetime_has_none() {
    for action in [LocalExpiry::Delete, LocalExpiry::Suspend] {
        let w = world(action);
        let before = w.sbx.local_expiry("src").unwrap();
        w.sbx.fork("src", "f1").await.unwrap();
        w.assert_own("f1");
        // The source still ends when it was to.
        assert_eq!(w.sbx.local_expiry("src"), Some(before));
        assert_eq!(
            w.sbx.expired_local(SystemTime::now() + 2 * HOUR),
            [("src".to_string(), action)]
        );
    }
}

#[tokio::test]
async fn a_checkpoint_does_not_record_the_lifetime_of_its_source() {
    let w = world(LocalExpiry::Delete);
    let before = w.sbx.local_expiry("src").unwrap();
    let explicit = w.sbx.checkpoint("src", "ck").await.unwrap();
    let implied = w.sbx.checkpoint_for_forks("src").await.unwrap();
    for (rec, fork) in [(&explicit, "f1"), (&implied, "f2")] {
        let file: Value =
            serde_json::from_slice(&std::fs::read(w.checkpoint_file(&rec.name)).unwrap()).unwrap();
        for key in ["expires_at_unix", "on_expire", "create_id", "stop_reason"] {
            assert!(!rec.template.extra.contains_key(key), "{key}");
            assert!(file["template"].get(key).is_none(), "{key}");
        }
        w.sbx.fork(&rec.name, fork).await.unwrap();
        w.assert_own(fork);
    }
    assert_eq!(w.sbx.local_expiry("src"), Some(before));
}

/// Checkpoints that earlier versions wrote are on disk with the lifetime.
#[tokio::test]
async fn a_fork_of_an_old_checkpoint_with_a_lifetime_has_none() {
    let w = world(LocalExpiry::Delete);
    w.legacy_checkpoint("old");
    w.sbx.fork("old", "f1").await.unwrap();
    w.assert_own("f1");
    // Nor is it passed on when the record is listed or written again.
    assert!(
        !w.sbx.checkpoints()[0]
            .template
            .extra
            .contains_key("expires_at_unix")
    );
    w.sbx.pin_checkpoint("old", true).await.unwrap();
    let file = std::fs::read_to_string(w.checkpoint_file("old")).unwrap();
    assert!(!file.contains("expires_at_unix"), "{file}");
}

/// A checkpoint copied from a host that runs an earlier version.
#[tokio::test]
async fn an_imported_checkpoint_with_a_lifetime_loses_it() {
    let w = world(LocalExpiry::Delete);
    let theirs = w.legacy_checkpoint("theirs");
    let rec = w
        .sbx
        .import_checkpoint("ours", theirs, Value::Null, vec![])
        .await
        .unwrap();
    assert!(!rec.template.extra.contains_key("expires_at_unix"));
    let file = std::fs::read_to_string(w.checkpoint_file("ours")).unwrap();
    assert!(
        !file.contains("expires_at_unix") && !file.contains("on_expire"),
        "{file}"
    );
    w.sbx.fork("ours", "f1").await.unwrap();
    w.assert_own("f1");
}

/// The forks that hold a checkpoint on the host it is copied from are not
/// here: nothing here would ever release it for them.
#[tokio::test]
async fn an_imported_checkpoint_is_not_held_by_the_other_hosts_forks() {
    let w = world(LocalExpiry::Delete);
    let mut theirs = w.legacy_checkpoint("theirs");
    theirs.release_with_forks = true;
    theirs.holders = ["fork-over-there".to_string()].into();
    let imported = w.sbx.import_checkpoint("ours", theirs, Value::Null, vec![]);
    let rec = imported.await.unwrap();
    assert!(rec.release_with_forks);
    assert!(rec.holders.is_empty(), "{:?}", rec.holders);
    let kept = w.sbx.checkpoint_record("ours").unwrap();
    assert!(kept.holders.is_empty(), "{:?}", kept.holders);
}

#[tokio::test]
async fn a_fork_can_be_given_a_lifetime_of_its_own() {
    let w = world(LocalExpiry::Suspend);
    let before = w.sbx.local_expiry("src").unwrap();
    w.sbx.fork("src", "f1").await.unwrap();
    // `None` keeps the sandbox's current choice: the fork has none, so the
    // default, not its source's `suspend`.
    w.sbx.set_local_expiry("f1", 2 * HOUR, None).unwrap();
    let (at, action) = w.sbx.local_expiry("f1").unwrap();
    assert_eq!(action, LocalExpiry::Delete);
    assert!(at > before.0);
    assert_eq!(w.sbx.local_expiry("src"), Some(before));
    // Its own forks do not have it either.
    w.sbx.fork("f1", "f2").await.unwrap();
    assert!(w.sbx.local_expiry("f2").is_none());
}

/// The same sandbox started again in place is not a new one: it still ends
/// when it was to, and so does one a checkpoint was taken of.
#[tokio::test]
async fn a_sandbox_brought_back_in_place_keeps_its_lifetime() {
    let w = world(LocalExpiry::Suspend);
    let before = w.sbx.local_expiry("src");
    assert!(before.is_some());
    w.sbx.checkpoint("src", "ck").await.unwrap();
    assert_eq!(w.sbx.local_expiry("src"), before);
    w.sbx.restart("src").await.unwrap();
    assert_eq!(w.sbx.local_expiry("src"), before);
    w.sbx.suspend("src").await.unwrap();
    w.sbx.resume("src").await.unwrap();
    assert_eq!(w.sbx.local_expiry("src"), before);
}
