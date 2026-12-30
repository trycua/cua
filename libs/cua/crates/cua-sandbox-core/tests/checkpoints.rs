//! Checkpoint records: pins (round trip, delete refusal, prune), the
//! shared-memory flag the runtime reports, and forkable creates (copied
//! into the start spec, never a warm-pool claim). Fakes only (temp state
//! dir, no host processes).

use async_trait::async_trait;
use cua_sandbox_core::{
    CreateOptions, Error, InstanceStatus, LocalEndpoints, LocalInstance, LocalRuntime,
    LocalStartSpec, LocalState, LocalSummary, ProviderKind, RuntimeError, RuntimeResult,
    SandboxState, Sandboxes,
};
use std::sync::{Arc, Mutex};

/// A runtime whose checkpoints share memory (`shared`), that logs pin and
/// delete calls, and that fails to delete the checkpoints in `undeletable`.
#[derive(Default)]
struct Runtime {
    shared: bool,
    undeletable: Vec<String>,
    /// Checkpoints the engine has lost: pin and delete say not found.
    vanished: Vec<String>,
    /// Instances `list` reports (a QEMU checkpoint is listed as a stopped one).
    listed: Vec<String>,
    /// Instances other than `bake` do not exist (so fork names are free).
    only_bake: bool,
    /// Optional status to report for `bake` after `checkpoint`.
    status_after_checkpoint: Mutex<Option<InstanceStatus>>,
    /// Optional error returned by `checkpoint` after applying `status_after_checkpoint`.
    fail_checkpoint: Mutex<Option<String>>,
    /// Live status reported by `status` (defaults to `Running`).
    live_status: Mutex<Option<InstanceStatus>>,
    /// Live endpoints returned by `endpoints` (if `Some`).
    live_endpoints: Mutex<Option<LocalEndpoints>>,
    /// Pinning waits for a permit (`None`: it does not).
    pin_gate: Option<tokio::sync::Semaphore>,
    /// Deleting a checkpoint waits for a permit (`None`: it does not).
    delete_gate: Option<tokio::sync::Semaphore>,
    /// Makes the record this path names impossible to write, once the
    /// engine has made the checkpoint or started the fork.
    unwritable: Option<std::path::PathBuf>,
    /// Forks start.
    forks: bool,
    /// Making a fork waits for a permit (`None`: it does not).
    fork_gate: Option<tokio::sync::Semaphore>,
    /// Names forks were asked for: the engine makes one of each.
    asked: Mutex<Vec<String>>,
    calls: Mutex<Vec<String>>,
}

impl Runtime {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn log(&self, s: String) {
        self.calls.lock().unwrap().push(s);
    }

    /// A folder where the record would be: the rename onto it fails.
    fn block_record(&self) {
        if let Some(path) = &self.unwritable {
            std::fs::create_dir_all(path.join("in the way")).unwrap();
        }
    }
}

#[async_trait]
impl LocalRuntime for Runtime {
    fn backend(&self) -> String {
        "qemu".into()
    }

    async fn start(&self, spec: &LocalStartSpec) -> RuntimeResult<LocalInstance> {
        Err(RuntimeError::Other(format!("unused: {}", spec.name)))
    }

    async fn stop(&self, _name: &str) -> RuntimeResult<()> {
        Ok(())
    }

    async fn resume(&self, name: &str) -> RuntimeResult<LocalInstance> {
        Err(RuntimeError::NotFound(name.into()))
    }

    async fn checkpoint(&self, name: &str, checkpoint: &str) -> RuntimeResult<()> {
        self.log(format!("checkpoint {name} {checkpoint}"));
        if let Some(next) = self.status_after_checkpoint.lock().unwrap().clone() {
            *self.live_status.lock().unwrap() = Some(next);
        }
        if let Some(err) = self.fail_checkpoint.lock().unwrap().clone() {
            return Err(RuntimeError::Other(err));
        }
        self.block_record();
        Ok(())
    }

    async fn fork_on(&self, _: &str, source: &str, new_name: &str) -> RuntimeResult<()> {
        {
            let mut asked = self.asked.lock().unwrap();
            if asked.iter().any(|n| n == new_name) {
                return Err(RuntimeError::Other(format!("{new_name} already exists")));
            }
            asked.push(new_name.into());
        }
        if let Some(gate) = &self.fork_gate {
            gate.acquire().await.unwrap().forget();
        }
        self.log(format!("fork {source} {new_name}"));
        if self.forks {
            Ok(())
        } else {
            Err(RuntimeError::Other("no fork here".into()))
        }
    }

    async fn start_fork(&self, _: &str, spec: &LocalStartSpec) -> RuntimeResult<LocalInstance> {
        self.block_record();
        Ok(LocalInstance {
            name: spec.name.clone(),
            backend: "qemu".into(),
            status: InstanceStatus::Running,
            endpoints: LocalEndpoints::default(),
        })
    }

    fn copies_network_to_forks(&self, _: &str) -> bool {
        true
    }

    async fn checkpoint_shared(&self, name: &str, checkpoint: &str) -> RuntimeResult<bool> {
        self.checkpoint(name, checkpoint).await?;
        Ok(self.shared)
    }

    async fn pin_checkpoint(
        &self,
        runtime_type: &str,
        checkpoint: &str,
        pinned: bool,
    ) -> RuntimeResult<()> {
        self.log(format!("pin {runtime_type} {checkpoint} {pinned}"));
        if let Some(gate) = &self.pin_gate {
            gate.acquire().await.unwrap().forget();
        }
        if self.vanished.iter().any(|n| n == checkpoint) {
            return Err(RuntimeError::NotFound(checkpoint.into()));
        }
        Ok(())
    }

    async fn delete_checkpoint(&self, runtime_type: &str, checkpoint: &str) -> RuntimeResult<()> {
        self.log(format!("delete {runtime_type} {checkpoint}"));
        if let Some(gate) = &self.delete_gate {
            gate.acquire().await.unwrap().forget();
        }
        if self.vanished.iter().any(|n| n == checkpoint) {
            return Err(RuntimeError::NotFound(checkpoint.into()));
        }
        if self.undeletable.iter().any(|n| n == checkpoint) {
            return Err(RuntimeError::Other(format!("{checkpoint} is busy")));
        }
        Ok(())
    }

    async fn list(&self) -> RuntimeResult<Vec<LocalSummary>> {
        Ok(self
            .listed
            .iter()
            .map(|n| LocalSummary {
                name: n.clone(),
                backend: "qemu".into(),
                status: InstanceStatus::Stopped,
            })
            .collect())
    }

    async fn status(&self, name: &str) -> RuntimeResult<InstanceStatus> {
        let forked = |c: &String| c.starts_with("fork ") && c.ends_with(&format!(" {name}"));
        if self.only_bake && name != "bake" && !(self.forks && self.calls().iter().any(forked)) {
            return Err(RuntimeError::NotFound(name.into()));
        }
        Ok(self
            .live_status
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(InstanceStatus::Running))
    }

    async fn delete(&self, name: &str) -> RuntimeResult<()> {
        self.log(format!("delete-instance {name}"));
        Ok(())
    }

    async fn endpoints(&self, name: &str) -> RuntimeResult<LocalEndpoints> {
        self.live_endpoints
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| RuntimeError::NotFound(name.into()))
    }
}

fn manager(rt: Arc<Runtime>, dir: &tempfile::TempDir) -> Sandboxes {
    let sbx = Sandboxes::builder().local(rt).state_dir(dir.path()).build();
    sbx.state()
        .save(&SandboxState::Local(LocalState {
            name: "bake".into(),
            runtime_type: "qemu".into(),
            host: "127.0.0.1".into(),
            api_port: 1,
            status: "running".into(),
            ..Default::default()
        }))
        .unwrap();
    sbx
}

#[tokio::test]
async fn a_checkpoint_records_whether_its_forks_share_memory() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(Runtime {
        shared: true,
        ..Default::default()
    });
    let sbx = manager(rt.clone(), &dir);
    let rec = sbx.checkpoint("bake", "world").await.unwrap();
    assert!(rec.shared_memory);
    assert!(!rec.pinned);
    assert_eq!(rt.calls(), ["checkpoint bake world"]);
    assert_eq!(sbx.checkpoint_record("world").unwrap(), rec);

    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(Runtime::default());
    let sbx = manager(rt, &dir);
    assert!(!sbx.checkpoint("bake", "world").await.unwrap().shared_memory);
}

#[tokio::test]
async fn a_pinned_checkpoint_round_trips_and_is_pinned_in_the_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(Runtime::default());
    let sbx = manager(rt.clone(), &dir);
    let rec = sbx.checkpoint_with("bake", "world", true).await.unwrap();
    assert!(rec.pinned);
    assert!(sbx.checkpoint_record("world").unwrap().pinned);
    assert_eq!(rt.calls(), ["checkpoint bake world", "pin qemu world true"]);

    let rec = sbx.pin_checkpoint("world", false).await.unwrap();
    assert!(!rec.pinned);
    assert!(!sbx.checkpoint_record("world").unwrap().pinned);
    let rec = sbx.pin_checkpoint("world", true).await.unwrap();
    assert!(rec.pinned);
    assert!(sbx.checkpoints()[0].pinned);
    assert_eq!(
        rt.calls()[2..],
        ["pin qemu world false", "pin qemu world true"]
    );
    assert!(matches!(
        sbx.pin_checkpoint("nope", true).await,
        Err(Error::NotFound(_))
    ));
}

#[tokio::test]
async fn delete_refuses_a_pinned_checkpoint_until_it_is_unpinned() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(Runtime::default());
    let sbx = manager(rt.clone(), &dir);
    sbx.checkpoint_with("bake", "world", true).await.unwrap();
    match sbx.delete_checkpoint("world").await {
        Err(Error::InvalidArgument(m)) => assert!(
            m.contains("checkpoint world is pinned; unpin it first"),
            "{m}"
        ),
        other => panic!("expected a pinned refusal, got {other:?}"),
    }
    assert!(sbx.checkpoint_record("world").is_some());
    assert!(!rt.calls().iter().any(|c| c.starts_with("delete")));

    sbx.pin_checkpoint("world", false).await.unwrap();
    sbx.delete_checkpoint("world").await.unwrap();
    assert!(sbx.checkpoint_record("world").is_none());
    assert_eq!(rt.calls().last().unwrap(), "delete qemu world");
}

#[tokio::test]
async fn prune_deletes_every_unpinned_checkpoint_and_continues_past_failures() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(Runtime {
        undeletable: vec!["busy".into()],
        ..Default::default()
    });
    let sbx = manager(rt.clone(), &dir);
    sbx.checkpoint("bake", "a").await.unwrap();
    sbx.checkpoint_with("bake", "keep", true).await.unwrap();
    sbx.checkpoint("bake", "busy").await.unwrap();
    sbx.checkpoint("bake", "b").await.unwrap();

    let mut deleted = sbx.prune_checkpoints().await.unwrap();
    deleted.sort();
    assert_eq!(deleted, ["a", "b"]);
    let mut left: Vec<String> = sbx.checkpoints().into_iter().map(|c| c.name).collect();
    left.sort();
    assert_eq!(left, ["busy", "keep"]);
    assert!(!rt.calls().iter().any(|c| c == "delete qemu keep"));
}

#[test]
fn a_record_from_before_pins_reads_as_unpinned_and_unshared() {
    let rec: cua_sandbox_core::CheckpointRecord = serde_json::from_value(serde_json::json!({
        "name": "old",
        "source": "bake",
        "runtime_type": "qemu",
        "created_at": "2026-01-01T00:00:00Z",
        "template": serde_json::to_value(LocalState::default()).unwrap(),
    }))
    .unwrap();
    assert!(!rec.pinned);
    assert!(!rec.shared_memory);
}

#[test]
fn a_forkable_create_starts_cold_with_a_forkable_spec() {
    let mut o = CreateOptions::new(ProviderKind::Local, "ghcr.io/trycua/linux:24.04").name("bake");
    let plain = Sandboxes::local_start_spec(&o, "bake", None);
    assert!(!plain.forkable);
    assert_eq!(plain.warm, None);
    // Not sent to an external runtime unless set.
    assert!(
        serde_json::to_value(&plain)
            .unwrap()
            .get("forkable")
            .is_none()
    );

    o.forkable = true;
    let spec = Sandboxes::local_start_spec(&o, "bake", None);
    assert!(spec.forkable);
    assert_eq!(
        spec.warm,
        Some(false),
        "a fork source never claims a pool member"
    );
    assert_eq!(serde_json::to_value(&spec).unwrap()["forkable"], true);
}

/// A pinned checkpoint whose engine instance is gone (its files were removed)
/// can be unpinned and deleted: the stale record must not stick forever.
#[tokio::test]
async fn a_pinned_checkpoint_the_engine_lost_can_be_unpinned_and_removed() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(Runtime {
        vanished: vec!["world".into()],
        ..Default::default()
    });
    let sbx = manager(rt.clone(), &dir);
    // Recorded while the engine still had it, then lost.
    sbx.checkpoint_with("bake", "world", false).await.unwrap();
    sbx.pin_checkpoint("world", true).await.unwrap_err();
    assert!(!sbx.checkpoint_record("world").unwrap().pinned);
    // Pin it in the record as it was before the engine lost it.
    let path = dir.path().join(".checkpoints").join("world.json");
    let mut rec: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    rec["pinned"] = true.into();
    std::fs::write(&path, serde_json::to_vec(&rec).unwrap()).unwrap();
    assert!(sbx.checkpoint_record("world").unwrap().pinned);

    let rec = sbx.pin_checkpoint("world", false).await.unwrap();
    assert!(!rec.pinned);
    sbx.delete_checkpoint("world").await.unwrap();
    assert!(sbx.checkpoint_record("world").is_none());
}

#[tokio::test]
async fn a_checkpoint_is_not_a_sandbox_to_list_or_delete() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(Runtime {
        listed: vec!["bake".into(), "world".into()],
        ..Default::default()
    });
    let sbx = manager(rt.clone(), &dir);
    sbx.checkpoint_with("bake", "world", true).await.unwrap();

    // The runtime lists the checkpoint as a stopped entry; the sandbox list
    // (what a client that predates checkpoints reads) leaves it out.
    let names: Vec<String> = sbx
        .list()
        .await
        .unwrap()
        .into_iter()
        .map(|i| i.name)
        .collect();
    assert_eq!(names, ["bake"]);

    // An old client deletes it as a sandbox: refused, with the way forward.
    match sbx.delete("world").await {
        Err(Error::InvalidArgument(m)) => {
            assert!(m.contains("world is a checkpoint"), "{m}");
            assert!(m.contains("cua sb checkpoints rm world"), "{m}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(sbx.checkpoint_record("world").is_some());
    assert!(!rt.calls().iter().any(|c| c.starts_with("delete-instance")));

    // A real sandbox still deletes.
    sbx.delete("bake").await.unwrap();
    assert!(rt.calls().iter().any(|c| c == "delete-instance bake"));
}

/// Forking a running sandbox many times goes through one implied
/// checkpoint that its forks hold: it stays while any fork exists, prune
/// keeps it, and it is deleted with the last fork.
#[tokio::test]
async fn an_implied_checkpoint_is_held_by_its_forks_and_goes_with_the_last() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(Runtime {
        shared: true,
        ..Default::default()
    });
    let sbx = manager(rt.clone(), &dir);
    let rec = sbx.checkpoint_for_forks("bake").await.unwrap();
    assert!(rec.release_with_forks);
    assert!(rec.name.starts_with("bake-forks-"), "{}", rec.name);
    assert!(rec.holders.is_empty());

    // Two forks hold it (as `Sandboxes::fork` records them).
    let path = dir
        .path()
        .join(cua_sandbox_core::CHECKPOINT_DIR)
        .join(format!("{}.json", rec.name));
    let mut held = rec.clone();
    held.holders = ["f1".to_string(), "f2".to_string()].into_iter().collect();
    std::fs::write(&path, serde_json::to_vec(&held).unwrap()).unwrap();

    // Prune leaves a held checkpoint.
    assert!(sbx.prune_checkpoints().await.unwrap().is_empty());
    sbx.release_holds("f1").await;
    let now = sbx.checkpoint_record(&rec.name).unwrap();
    assert_eq!(now.holders.len(), 1);
    assert!(!rt.calls().iter().any(|c| c.starts_with("delete ")));
    // The last fork goes: so does the checkpoint, in the engine and record.
    sbx.release_holds("f2").await;
    assert!(sbx.checkpoint_record(&rec.name).is_none());
    assert!(
        rt.calls().contains(&format!("delete qemu {}", rec.name)),
        "{:?}",
        rt.calls()
    );
}

/// A fork that fails to start does not keep an implied checkpoint, and a
/// batch whose forks all failed leaves none behind.
#[tokio::test]
async fn failed_forks_release_their_hold() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(Runtime {
        only_bake: true,
        ..Default::default()
    });
    let sbx = manager(rt.clone(), &dir);
    let rec = sbx.checkpoint_for_forks("bake").await.unwrap();
    // The fake runtime cannot start forks.
    let err = sbx.fork(&rec.name, "f1").await.unwrap_err();
    assert!(err.to_string().contains("fork"), "{err}");
    // The failed fork's hold went, and with no holder left the checkpoint
    // went with it.
    assert!(
        sbx.checkpoint_record(&rec.name).is_none(),
        "{:?}",
        rt.calls()
    );

    // An explicit checkpoint is never released by its forks.
    sbx.checkpoint("bake", "world").await.unwrap();
    assert!(sbx.fork("world", "f2").await.is_err());
    assert!(sbx.checkpoint_record("world").is_some());
    assert!(!sbx.release_if_unheld("world").await);
}

/// Two forks asked for under one name at once: the one that loses does not
/// take the checkpoint away from the one being made.
#[tokio::test]
async fn a_fork_that_loses_its_name_keeps_the_checkpoint_of_the_winner() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(Runtime {
        only_bake: true,
        forks: true,
        fork_gate: Some(tokio::sync::Semaphore::new(0)),
        live_endpoints: Mutex::new(Some(LocalEndpoints::default())),
        ..Default::default()
    });
    let sbx = manager(rt.clone(), &dir);
    let rec = sbx.checkpoint_for_forks("bake").await.unwrap();
    let (first, source) = (sbx.clone(), rec.name.clone());
    let first = tokio::spawn(async move { first.fork(&source, "f1").await.map(|_| ()) });
    while rt.asked.lock().unwrap().is_empty() {
        tokio::task::yield_now().await;
    }

    let second = sbx.fork(&rec.name, "f1").await;
    let err = second.map(|_| ()).expect_err("a second f1");
    assert!(err.to_string().contains("already exists"), "{err}");
    let now = sbx.checkpoint_record(&rec.name);
    let now = now.expect("the checkpoint f1 starts from");
    assert!(now.holders.contains("f1"), "{:?}", now.holders);

    rt.fork_gate.as_ref().unwrap().add_permits(1);
    first.await.unwrap().unwrap();
    assert!(sbx.checkpoint_record(&rec.name).is_some());
    // The name is free again once the fork is gone.
    sbx.delete("f1").await.unwrap();
    assert!(sbx.checkpoint_record(&rec.name).is_none());
}

#[test]
fn records_without_holds_read_as_explicit_checkpoints() {
    let rec: cua_sandbox_core::CheckpointRecord = serde_json::from_value(serde_json::json!({
        "name": "old",
        "source": "bake",
        "runtime_type": "qemu",
        "created_at": "2026-01-01T00:00:00Z",
        "template": serde_json::to_value(LocalState::default()).unwrap(),
    }))
    .unwrap();
    assert!(!rec.release_with_forks);
    assert!(rec.holders.is_empty());
    // And serializing an explicit one adds no new keys (old readers).
    let v = serde_json::to_value(&rec).unwrap();
    assert!(v.get("release_with_forks").is_none() && v.get("holders").is_none());
}

#[tokio::test]
async fn checkpoint_reconciles_rotated_endpoints_and_stopped_status() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(Runtime::default());
    *rt.live_endpoints.lock().unwrap() = Some(LocalEndpoints {
        host: "127.0.0.1".into(),
        ports: [(3211u16, 44321u16), (22u16, 44022u16)].into(),
        ..Default::default()
    });
    let sbx = manager(rt.clone(), &dir);
    sbx.checkpoint("bake", "world").await.unwrap();
    let SandboxState::Local(l) = sbx.state().load("bake").unwrap() else {
        panic!("expected local sandbox state");
    };
    assert_eq!(l.status, "running");
    assert_eq!(l.api_port, 44321);
    assert_eq!(
        l.exposed_ports.as_ref().and_then(|p| p.get("22")).copied(),
        Some(44022)
    );

    // A checkpoint failure that leaves the VM stopped updates the state file
    // so `power_state` and CI pool capacity checks stop counting it as running.
    *rt.status_after_checkpoint.lock().unwrap() = Some(InstanceStatus::Stopped);
    *rt.fail_checkpoint.lock().unwrap() = Some("did not resume".into());
    assert!(sbx.checkpoint("bake", "world-2").await.is_err());
    assert_eq!(
        sbx.power_state("bake"),
        Some(cua_sandbox_core::PowerState::Stopped)
    );
    assert_eq!(sbx.state().load("bake").unwrap().status(), "stopped");
}

/// A fork that runs but cannot be recorded would be listed by nothing: it is
/// deleted, and its hold on the checkpoint released.
#[tokio::test]
async fn a_fork_that_cannot_be_recorded_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(Runtime {
        only_bake: true,
        forks: true,
        ..Default::default()
    });
    let sbx = manager(rt, &dir);
    let rec = sbx.checkpoint_for_forks("bake").await.unwrap();
    let rt = Arc::new(Runtime {
        only_bake: true,
        forks: true,
        unwritable: Some(dir.path().join("f1.json")),
        ..Default::default()
    });
    let sbx = manager(rt.clone(), &dir);
    let forked = sbx.fork(&rec.name, "f1").await;
    assert!(matches!(forked, Err(Error::Io(_))), "{:?}", forked.err());
    let calls = rt.calls();
    assert!(calls.contains(&"delete-instance f1".into()), "{calls:?}");
    assert!(sbx.checkpoint_record(&rec.name).is_none(), "{calls:?}");
}

/// The same for a checkpoint: none is left in the engine without a record.
#[tokio::test]
async fn a_checkpoint_that_cannot_be_recorded_is_deleted() {
    for pin in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let rt = Arc::new(Runtime {
            unwritable: Some(
                dir.path()
                    .join(cua_sandbox_core::CHECKPOINT_DIR)
                    .join("world.json"),
            ),
            ..Default::default()
        });
        let sbx = manager(rt.clone(), &dir);
        let made = sbx.checkpoint_with("bake", "world", pin).await;
        assert!(matches!(made, Err(Error::Io(_))), "{made:?}");
        let calls = rt.calls();
        assert_eq!(calls.last().unwrap(), "delete qemu world", "{calls:?}");
        // The engine refuses to delete a pinned one.
        assert_eq!(calls.contains(&"pin qemu world false".into()), pin);
    }
}

/// A fork that takes hold of a checkpoint while it is being pinned is still
/// a holder afterwards.
#[tokio::test]
async fn pinning_keeps_the_hold_of_a_fork_started_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(Runtime {
        only_bake: true,
        forks: true,
        pin_gate: Some(tokio::sync::Semaphore::new(0)),
        live_endpoints: Mutex::new(Some(LocalEndpoints::default())),
        ..Default::default()
    });
    let sbx = manager(rt.clone(), &dir);
    let rec = sbx.checkpoint_for_forks("bake").await.unwrap();
    let pin = async {
        let pinned = sbx.pin_checkpoint(&rec.name, true).await;
        assert!(pinned.unwrap().pinned);
    };
    let fork = async {
        // The pin has read the record and waits in the engine.
        while !rt.calls().iter().any(|c| c.starts_with("pin ")) {
            tokio::task::yield_now().await;
        }
        let forked = sbx.fork(&rec.name, "f1");
        let release = async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            rt.pin_gate.as_ref().unwrap().add_permits(1);
        };
        let (forked, ()) = tokio::join!(forked, release);
        forked.map(|_| ()).unwrap();
    };
    tokio::join!(pin, fork);
    let now = sbx.checkpoint_record(&rec.name).unwrap();
    assert!(now.pinned);
    assert!(now.holders.contains("f1"), "{:?}", now.holders);
}

/// Waits until the engine is asked to delete a checkpoint.
async fn deleting(rt: &Runtime) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !rt.calls().iter().any(|c| c.starts_with("delete ")) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the engine is asked to delete");
}

/// A pin that succeeds keeps the checkpoint: one made while a delete is under
/// way must not say it pinned what is then deleted.
#[tokio::test]
async fn a_checkpoint_is_not_pinned_while_it_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(Runtime {
        delete_gate: Some(tokio::sync::Semaphore::new(0)),
        ..Default::default()
    });
    let sbx = manager(rt.clone(), &dir);
    sbx.checkpoint("bake", "world").await.unwrap();
    let delete = tokio::spawn({
        let sbx = sbx.clone();
        async move { sbx.delete_checkpoint("world").await }
    });
    deleting(&rt).await;
    let pin = tokio::spawn({
        let sbx = sbx.clone();
        async move { sbx.pin_checkpoint("world", true).await }
    });
    // Time for a pin that does not wait for the delete to go through.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    rt.delete_gate.as_ref().unwrap().add_permits(1);
    delete.await.unwrap().unwrap();
    let pinned = pin.await.unwrap();
    assert!(
        matches!(pinned, Err(Error::NotFound(_))),
        "a deleted checkpoint was pinned: {pinned:?}"
    );
    assert!(sbx.checkpoint_record("world").is_none());
}

/// Prune reads its list once: a checkpoint a fork takes hold of while an
/// earlier one is deleted is kept.
#[tokio::test]
async fn prune_keeps_a_checkpoint_a_fork_takes_hold_of_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Arc::new(Runtime {
        only_bake: true,
        forks: true,
        delete_gate: Some(tokio::sync::Semaphore::new(0)),
        live_endpoints: Mutex::new(Some(LocalEndpoints::default())),
        ..Default::default()
    });
    let sbx = manager(rt.clone(), &dir);
    sbx.checkpoint("bake", "older").await.unwrap();
    // Later in the list, which is by creation time.
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    let source = sbx.checkpoint_for_forks("bake").await.unwrap().name;
    let prune = tokio::spawn({
        let sbx = sbx.clone();
        async move { sbx.prune_checkpoints().await }
    });
    deleting(&rt).await;
    let fork = tokio::spawn({
        let (sbx, source) = (sbx.clone(), source.clone());
        async move { sbx.fork(&source, "f1").await }
    });
    // Time for the fork to take hold, or to be next to.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    rt.delete_gate.as_ref().unwrap().add_permits(10);
    assert_eq!(prune.await.unwrap().unwrap(), ["older"]);
    fork.await.unwrap().unwrap();
    let kept = sbx.checkpoint_record(&source).expect("its fork holds it");
    assert!(kept.holders.contains("f1"));
}
