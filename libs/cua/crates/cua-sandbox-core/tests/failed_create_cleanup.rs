//! A failed local create deletes the instance it made (and its record)
//! unless `keep_on_failure` is set, whichever step failed: the runtime's own
//! start (its readiness wait), a readiness probe that never passes, a guest
//! that exits before it is ready, or a create that is cancelled. The runtime
//! is a fake that counts what it holds and every delete; nothing is booted.

use async_trait::async_trait;
use cua_sandbox_core::{
    CreateOptions, Error, InstanceStatus, LocalEndpoints, LocalInstance, LocalRuntime,
    LocalStartSpec, LocalSummary, Probe, ProviderKind, RuntimeError, RuntimeResult, Sandboxes,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const PORT: u16 = 8080;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// `start` leaves the instance behind and returns an error, as a
    /// runtime whose own readiness wait timed out does.
    StartFails,
    /// `start` succeeds; the guest port never listens.
    NeverListens,
    /// `start` succeeds; the instance exits before the probe passes.
    Exits,
    /// `start` leaves the instance and then never returns.
    Hangs,
}

struct Fake {
    mode: Mode,
    live: Mutex<HashMap<String, InstanceStatus>>,
    deletes: Mutex<Vec<String>>,
    /// `delete` fails (the instance stays).
    delete_fails: bool,
}

impl Fake {
    fn new(mode: Mode) -> Arc<Self> {
        Arc::new(Self {
            mode,
            live: Mutex::default(),
            deletes: Mutex::default(),
            delete_fails: false,
        })
    }

    fn failing_delete(mode: Mode) -> Arc<Self> {
        Arc::new(Self {
            mode,
            live: Mutex::default(),
            deletes: Mutex::default(),
            delete_fails: true,
        })
    }

    fn held(&self) -> usize {
        self.live.lock().unwrap().len()
    }

    fn delete_calls(&self) -> usize {
        self.deletes.lock().unwrap().len()
    }

    fn instance(name: &str) -> LocalInstance {
        LocalInstance {
            name: name.into(),
            backend: "fake".into(),
            status: InstanceStatus::Running,
            endpoints: LocalEndpoints {
                host: "127.0.0.1".into(),
                ports: [(PORT, PORT)].into(),
                ..Default::default()
            },
        }
    }
}

#[async_trait]
impl LocalRuntime for Fake {
    fn backend(&self) -> String {
        "fake".into()
    }
    async fn start(&self, spec: &LocalStartSpec) -> RuntimeResult<LocalInstance> {
        let status = match self.mode {
            Mode::Exits => InstanceStatus::Stopped,
            _ => InstanceStatus::Running,
        };
        self.live.lock().unwrap().insert(spec.name.clone(), status);
        match self.mode {
            Mode::StartFails => Err(RuntimeError::Other(format!(
                "[local] sandbox '{}' was not ready after 1s: probe Tcp {{ port: 9999 }} never passed",
                spec.name
            ))),
            Mode::Hangs => {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                Ok(Self::instance(&spec.name))
            }
            _ => Ok(Self::instance(&spec.name)),
        }
    }
    async fn guest_tcp_listening(&self, _: &str, _: u16) -> RuntimeResult<Option<bool>> {
        Ok(Some(false))
    }
    async fn stop(&self, _: &str) -> RuntimeResult<()> {
        Ok(())
    }
    async fn resume(&self, name: &str) -> RuntimeResult<LocalInstance> {
        Ok(Self::instance(name))
    }
    async fn list(&self) -> RuntimeResult<Vec<LocalSummary>> {
        Ok(vec![])
    }
    async fn status(&self, name: &str) -> RuntimeResult<InstanceStatus> {
        self.live
            .lock()
            .unwrap()
            .get(name)
            .cloned()
            .ok_or_else(|| RuntimeError::NotFound(name.into()))
    }
    async fn delete(&self, name: &str) -> RuntimeResult<()> {
        self.deletes.lock().unwrap().push(name.into());
        if self.delete_fails {
            return Err(RuntimeError::Other("docker daemon went away".into()));
        }
        self.live.lock().unwrap().remove(name);
        Ok(())
    }
    async fn endpoints(&self, _: &str) -> RuntimeResult<LocalEndpoints> {
        Ok(Self::instance("").endpoints)
    }
}

fn options(name: &str, keep: bool) -> CreateOptions {
    let mut o = CreateOptions::new(ProviderKind::Local, "docker.io/library/python:3.12-slim")
        .name(name)
        .wait_for(Probe::Tcp(9999));
    o.ports = vec![PORT];
    o.ready_timeout = Duration::from_millis(300);
    o.ready_timeout_given = true;
    o.keep_on_failure = keep;
    o
}

fn manager(rt: &Arc<Fake>, dir: &std::path::Path) -> Sandboxes {
    Sandboxes::builder()
        .local(rt.clone())
        .state_dir(dir)
        .build()
}

#[tokio::test]
async fn a_start_that_fails_its_readiness_wait_deletes_what_it_made() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Fake::new(Mode::StartFails);
    let sbx = manager(&rt, dir.path());
    let err = sbx.create(options("t2", false)).await.err().unwrap();
    assert!(err.to_string().contains("was not ready"), "{err}");
    assert_eq!(rt.held(), 0, "the container was left running");
    assert_eq!(rt.delete_calls(), 1, "cleanup runs exactly once");
    assert!(
        sbx.get("t2").await.is_err(),
        "no record is left for `sb list`"
    );
}

#[tokio::test]
async fn a_readiness_timeout_deletes_what_it_made() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Fake::new(Mode::NeverListens);
    let sbx = manager(&rt, dir.path());
    let err = sbx.create(options("t3", false)).await.err().unwrap();
    assert!(matches!(err, Error::Timeout(_)), "{err}");
    assert_eq!(rt.held(), 0);
    assert_eq!(rt.delete_calls(), 1, "cleanup runs exactly once");
    assert!(sbx.get("t3").await.is_err());
}

#[tokio::test]
async fn a_guest_that_exits_before_ready_deletes_what_it_made() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Fake::new(Mode::Exits);
    let sbx = manager(&rt, dir.path());
    let err = sbx.create(options("t4", false)).await.err().unwrap();
    assert!(err.to_string().contains("exited"), "{err}");
    assert_eq!(rt.held(), 0);
    assert_eq!(rt.delete_calls(), 1, "cleanup runs exactly once");
}

#[tokio::test]
async fn keep_on_failure_keeps_a_failed_start_and_a_failed_readiness() {
    for mode in [Mode::StartFails, Mode::NeverListens] {
        let dir = tempfile::tempdir().unwrap();
        let rt = Fake::new(mode);
        let sbx = manager(&rt, dir.path());
        assert!(sbx.create(options("kept", true)).await.is_err());
        assert_eq!(rt.held(), 1, "the failed create is kept for debugging");
        assert_eq!(rt.delete_calls(), 0);
    }
}

#[tokio::test]
async fn a_failed_delete_does_not_mask_the_create_error() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Fake::failing_delete(Mode::StartFails);
    let sbx = manager(&rt, dir.path());
    let err = sbx.create(options("t5", false)).await.err().unwrap();
    assert!(err.to_string().contains("was not ready"), "{err}");
    assert!(
        !err.to_string().contains("docker daemon went away"),
        "{err}"
    );
    assert_eq!(rt.delete_calls(), 1);
}

#[tokio::test]
async fn a_failed_create_never_deletes_a_name_that_was_already_in_use() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Fake::new(Mode::StartFails);
    rt.live
        .lock()
        .unwrap()
        .insert("mine".into(), InstanceStatus::Running);
    let sbx = manager(&rt, dir.path());
    assert!(sbx.create(options("mine", false)).await.is_err());
    assert_eq!(
        rt.delete_calls(),
        0,
        "the earlier sandbox is not this create's"
    );
    assert_eq!(rt.held(), 1);
}

/// A create that must be new never adopts: a name something has, recorded or
/// not, is refused before anything starts, and a create id given to it is not
/// dropped.
#[tokio::test]
async fn a_create_new_refuses_a_taken_name_and_touches_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Fake::new(Mode::StartFails);
    rt.live
        .lock()
        .unwrap()
        .insert("mine".into(), InstanceStatus::Running);
    let sbx = manager(&rt, dir.path());
    let mut o = options("mine", false);
    o.create_new = true;
    o.create_id = Some("another".into());
    for cancellable in [false, true] {
        let e = if cancellable {
            let never = cua_sandbox_core::CancellationToken::new();
            sbx.create_cancellable(o.clone(), never).await
        } else {
            sbx.create(o.clone()).await
        }
        .err()
        .unwrap();
        assert!(
            matches!(&e, Error::Runtime(RuntimeError::AlreadyExists(n)) if n == "mine"),
            "{e}"
        );
    }
    assert_eq!((rt.held(), rt.delete_calls()), (1, 0));
    // A free name is created, and cleaned up after when it fails.
    o.name = Some("new".into());
    assert!(sbx.create(o).await.is_err());
    assert_eq!((rt.held(), rt.delete_calls()), (1, 1));
}

#[tokio::test]
async fn an_interrupted_create_deletes_what_it_made_once() {
    let dir = tempfile::tempdir().unwrap();
    let rt = Fake::new(Mode::Hangs);
    let sbx = manager(&rt, dir.path());
    let cancel = cua_sandbox_core::CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        stop.cancel();
    });
    let err = sbx
        .create_cancellable(options("t6", false), cancel)
        .await
        .err()
        .unwrap();
    assert!(matches!(err, Error::Cancelled(_)), "{err}");
    assert_eq!(rt.held(), 0);
    assert_eq!(rt.delete_calls(), 1, "cleanup runs exactly once");
}

#[tokio::test]
async fn no_container_is_left_after_many_failed_creates() {
    let dir = tempfile::tempdir().unwrap();
    for mode in [Mode::StartFails, Mode::NeverListens, Mode::Exits] {
        let rt = Fake::new(mode);
        let sbx = manager(&rt, dir.path());
        for i in 0..8 {
            let _ = sbx.create(options(&format!("chaos-{i}"), false)).await;
        }
        assert_eq!(rt.held(), 0, "a failed create left a container behind");
        assert_eq!(rt.delete_calls(), 8, "one cleanup per failed create");
    }
}

/// An ownership-aware runtime recording each instance's `create_id` (matching
/// `cua-vmm` backends) and optionally gating slow image pulls by image name.
#[derive(Clone, Debug)]
struct OwnedEntry {
    id: u64,
    status: InstanceStatus,
    create_id: Option<String>,
    image: String,
}

#[derive(Default)]
struct OwnedFake {
    next_id: Mutex<u64>,
    live: Mutex<HashMap<String, OwnedEntry>>,
    deletes: Mutex<Vec<(String, u64)>>,
    unconditional_deletes: Mutex<Vec<String>>,
    /// Per-image gate: `(notify_entered, release_gate, fail_after)`.
    gates: Mutex<HashMap<String, Gate>>,
    /// Optional barrier awaited at the start of every `start()` call so every
    /// task clears `preexisting == false` before any creates the instance.
    start_barrier: Mutex<Option<Arc<tokio::sync::Barrier>>>,
}

#[derive(Clone)]
struct Gate {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    /// If `Some`, return this error after `release` fires (without creating).
    fail_after: Option<RuntimeError>,
    /// If `true`, create the instance immediately before waiting on `release`.
    insert_before_wait: bool,
    /// If `true`, insert the instance and return `fail_after` (partial start).
    insert_then_fail: bool,
}

impl OwnedFake {
    fn new() -> Arc<Self> {
        Arc::default()
    }

    fn insert_external(&self, name: &str, image: &str) -> u64 {
        let mut next = self.next_id.lock().unwrap();
        *next += 1;
        let id = *next;
        self.live.lock().unwrap().insert(
            name.into(),
            OwnedEntry {
                id,
                status: InstanceStatus::Running,
                create_id: None,
                image: image.into(),
            },
        );
        id
    }

    fn set_gate(&self, image: &str, gate: Gate) {
        self.gates.lock().unwrap().insert(image.into(), gate);
    }

    fn get(&self, name: &str) -> Option<OwnedEntry> {
        self.live.lock().unwrap().get(name).cloned()
    }

    fn insert_owned(
        &self,
        spec: &LocalStartSpec,
        status: InstanceStatus,
    ) -> RuntimeResult<OwnedEntry> {
        let mut live = self.live.lock().unwrap();
        if let Some(existing) = live.get(&spec.name) {
            if let Some(want) = spec.create_id.as_deref()
                && existing.create_id.as_deref() != Some(want)
            {
                return Err(RuntimeError::AlreadyExists(spec.name.clone()));
            }
            return Ok(existing.clone());
        }
        let mut next = self.next_id.lock().unwrap();
        *next += 1;
        let entry = OwnedEntry {
            id: *next,
            status,
            create_id: spec.create_id.clone(),
            image: spec.image.clone(),
        };
        live.insert(spec.name.clone(), entry.clone());
        Ok(entry)
    }
}

#[async_trait]
impl LocalRuntime for OwnedFake {
    fn backend(&self) -> String {
        "owned-fake".into()
    }

    async fn start(&self, spec: &LocalStartSpec) -> RuntimeResult<LocalInstance> {
        let barrier = self.start_barrier.lock().unwrap().clone();
        if let Some(b) = barrier {
            b.wait().await;
        }
        let gate = self.gates.lock().unwrap().get(&spec.image).cloned();
        if let Some(g) = gate {
            if g.insert_before_wait {
                self.insert_owned(spec, InstanceStatus::Running)?;
            }
            g.entered.notify_waiters();
            g.release.notified().await;
            if g.insert_then_fail {
                self.insert_owned(spec, InstanceStatus::Running)?;
                return Err(g
                    .fail_after
                    .unwrap_or_else(|| RuntimeError::Other("start failed".into())));
            }
            if let Some(err) = g.fail_after {
                return Err(err);
            }
        }
        self.insert_owned(spec, InstanceStatus::Running)?;
        Ok(Fake::instance(&spec.name))
    }

    async fn guest_tcp_listening(&self, _: &str, _: u16) -> RuntimeResult<Option<bool>> {
        Ok(Some(false))
    }

    async fn stop(&self, _: &str) -> RuntimeResult<()> {
        Ok(())
    }

    async fn resume(&self, name: &str) -> RuntimeResult<LocalInstance> {
        Ok(Fake::instance(name))
    }

    async fn list(&self) -> RuntimeResult<Vec<LocalSummary>> {
        Ok(vec![])
    }

    async fn status(&self, name: &str) -> RuntimeResult<InstanceStatus> {
        self.live
            .lock()
            .unwrap()
            .get(name)
            .map(|e| e.status.clone())
            .ok_or_else(|| RuntimeError::NotFound(name.into()))
    }

    async fn delete(&self, name: &str) -> RuntimeResult<()> {
        self.unconditional_deletes.lock().unwrap().push(name.into());
        match self.live.lock().unwrap().remove(name) {
            Some(e) => {
                self.deletes.lock().unwrap().push((name.into(), e.id));
                Ok(())
            }
            None => Err(RuntimeError::NotFound(name.into())),
        }
    }

    async fn delete_if_owned(
        &self,
        name: &str,
        create_id: &str,
    ) -> RuntimeResult<cua_sandbox_core::DeleteOwned> {
        let mut live = self.live.lock().unwrap();
        match live.get(name) {
            None => Ok(cua_sandbox_core::DeleteOwned::NotFound),
            Some(e) if e.create_id.as_deref() == Some(create_id) => {
                let removed = live.remove(name).unwrap();
                self.deletes.lock().unwrap().push((name.into(), removed.id));
                Ok(cua_sandbox_core::DeleteOwned::Deleted)
            }
            Some(_) => Ok(cua_sandbox_core::DeleteOwned::NotOwned),
        }
    }

    async fn endpoints(&self, _: &str) -> RuntimeResult<LocalEndpoints> {
        Ok(Fake::instance("").endpoints)
    }
}

fn owned_opts(name: &str, image: &str) -> CreateOptions {
    let mut o = CreateOptions::new(ProviderKind::Local, image).name(name);
    o.ports = vec![PORT];
    o.ready_timeout = Duration::from_secs(5);
    o.ready_timeout_given = true;
    o
}

#[tokio::test]
async fn cancelled_concurrent_create_never_deletes_winners_sandbox_or_state() {
    let dir = tempfile::tempdir().unwrap();
    let rt = OwnedFake::new();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    rt.set_gate(
        "slow:1",
        Gate {
            entered: entered.clone(),
            release: release.clone(),
            fail_after: None,
            insert_before_wait: false,
            insert_then_fail: false,
        },
    );
    let sbx = Sandboxes::builder()
        .local(rt.clone())
        .state_dir(dir.path())
        .build();

    // B starts first and is still pulling its image (nothing created yet).
    let cancel_b = cua_sandbox_core::CancellationToken::new();
    let sbx_b = sbx.clone();
    let cancel_b_task = cancel_b.clone();
    let task_b = tokio::spawn(async move {
        sbx_b
            .create_cancellable(owned_opts("x", "slow:1"), cancel_b_task)
            .await
    });
    entered.notified().await;

    // A finishes creating `x` while B is still pulling.
    let a = sbx.create(owned_opts("x", "fast:1")).await.unwrap();
    let winner = rt.get("x").expect("A's sandbox is running");
    assert_eq!(winner.image, "fast:1");
    let state_a = sbx.state().load("x").expect("A's state file exists");
    assert_eq!(state_a.create_id(), winner.create_id.as_deref());
    assert_eq!(a.id(), "local:x");

    // B is cancelled (Ctrl-C).
    cancel_b.cancel();
    let err = task_b.await.unwrap().unwrap_err();
    assert!(
        matches!(&err, Error::Cancelled(m) if m.contains("belongs to another create")),
        "expected ownership-preserving cancel message, got: {err:?}"
    );

    // A's sandbox and state file must remain untouched.
    let still = rt.get("x").expect("A's sandbox was deleted by B!");
    assert_eq!(still.id, winner.id);
    assert_eq!(still.image, "fast:1");
    let still_state = sbx
        .state()
        .load("x")
        .expect("A's state file was deleted by B!");
    assert_eq!(still_state.create_id(), winner.create_id.as_deref());
    assert!(rt.deletes.lock().unwrap().is_empty());
    assert!(rt.unconditional_deletes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failed_concurrent_create_409_or_error_never_deletes_winners_sandbox() {
    for fail_err in [
        RuntimeError::AlreadyExists("x".into()),
        RuntimeError::Other(
            "Docker responded with status code 409: Conflict. The container name \"/x\" is already in use".into(),
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let rt = OwnedFake::new();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        rt.set_gate(
            "slow:1",
            Gate {
                entered: entered.clone(),
                release: release.clone(),
                fail_after: Some(fail_err),
                insert_before_wait: false,
                insert_then_fail: false,
            },
        );
        let sbx = Sandboxes::builder()
            .local(rt.clone())
            .state_dir(dir.path())
            .build();

        let sbx_b = sbx.clone();
        let task_b = tokio::spawn(async move { sbx_b.create(owned_opts("x", "slow:1")).await });
        entered.notified().await;

        sbx.create(owned_opts("x", "fast:1")).await.unwrap();
        let winner = rt.get("x").unwrap();

        release.notify_waiters();
        assert!(task_b.await.unwrap().is_err());

        let still = rt.get("x").expect("winner must survive loser's failure");
        assert_eq!(still.id, winner.id);
        let still_state = sbx.state().load("x").expect("winner state must survive");
        assert_eq!(still_state.create_id(), winner.create_id.as_deref());
        assert!(rt.deletes.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn separate_state_dirs_and_external_containers_are_protected_by_create_id() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let rt = OwnedFake::new();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    rt.set_gate(
        "slow:1",
        Gate {
            entered: entered.clone(),
            release: release.clone(),
            fail_after: Some(RuntimeError::Other("engine conflict".into())),
            insert_before_wait: false,
            insert_then_fail: false,
        },
    );
    let sbx_a = Sandboxes::builder()
        .local(rt.clone())
        .state_dir(dir_a.path())
        .build();
    let sbx_b = Sandboxes::builder()
        .local(rt.clone())
        .state_dir(dir_b.path())
        .build();

    let sbx_b_task = sbx_b.clone();
    let task_b =
        tokio::spawn(async move { sbx_b_task.create(owned_opts("shared", "slow:1")).await });
    entered.notified().await;

    // A creates `shared` from a completely different state directory (CUA_HOME).
    sbx_a.create(owned_opts("shared", "fast:1")).await.unwrap();
    let winner = rt.get("shared").unwrap();

    release.notify_waiters();
    assert!(task_b.await.unwrap().is_err());
    assert_eq!(rt.get("shared").unwrap().id, winner.id);
    assert!(sbx_a.state().load("shared").is_some());

    // Also: an unlabelled container created externally mid-pull is untouched.
    let entered2 = Arc::new(tokio::sync::Notify::new());
    let release2 = Arc::new(tokio::sync::Notify::new());
    rt.set_gate(
        "slow:2",
        Gate {
            entered: entered2.clone(),
            release: release2.clone(),
            fail_after: None,
            insert_before_wait: false,
            insert_then_fail: false,
        },
    );
    let cancel = cua_sandbox_core::CancellationToken::new();
    let cancel_task = cancel.clone();
    let sbx_b_task = sbx_b.clone();
    let task_b2 = tokio::spawn(async move {
        sbx_b_task
            .create_cancellable(owned_opts("ext", "slow:2"), cancel_task)
            .await
    });
    entered2.notified().await;
    let ext_id = rt.insert_external("ext", "manual:1");
    cancel.cancel();
    assert!(matches!(task_b2.await.unwrap(), Err(Error::Cancelled(_))));
    assert_eq!(rt.get("ext").unwrap().id, ext_id);
}

#[tokio::test]
async fn dropped_concurrent_create_and_non_ownership_runtime_preserve_winner() {
    // Dropped future (DiscardGuard) with an ownership-aware runtime.
    let dir = tempfile::tempdir().unwrap();
    let rt = OwnedFake::new();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    rt.set_gate(
        "slow:1",
        Gate {
            entered: entered.clone(),
            release: release.clone(),
            fail_after: None,
            insert_before_wait: false,
            insert_then_fail: false,
        },
    );
    let sbx = Sandboxes::builder()
        .local(rt.clone())
        .state_dir(dir.path())
        .build();
    let sbx_b = sbx.clone();
    let handle = tokio::spawn(async move {
        sbx_b
            .create_cancellable(
                owned_opts("drop-race", "slow:1"),
                cua_sandbox_core::CancellationToken::new(),
            )
            .await
    });
    entered.notified().await;
    sbx.create(owned_opts("drop-race", "fast:1")).await.unwrap();
    let winner = rt.get("drop-race").unwrap();
    handle.abort();
    let _ = handle.await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(rt.get("drop-race").unwrap().id, winner.id);
    assert!(sbx.state().load("drop-race").is_some());

    // Even on a runtime that returns `Unsupported` for `delete_if_owned`,
    // state-file `create_id` ownership keeps A's instance and record intact.
    let dir2 = tempfile::tempdir().unwrap();
    struct LegacyRace {
        live: Mutex<HashMap<String, String>>,
        deletes: Mutex<Vec<String>>,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }
    #[async_trait]
    impl LocalRuntime for LegacyRace {
        fn backend(&self) -> String {
            "legacy".into()
        }
        async fn start(&self, spec: &LocalStartSpec) -> RuntimeResult<LocalInstance> {
            if spec.image == "slow:1" {
                self.entered.notify_waiters();
                self.release.notified().await;
                return Err(RuntimeError::Other("conflict".into()));
            }
            self.live
                .lock()
                .unwrap()
                .insert(spec.name.clone(), spec.image.clone());
            Ok(Fake::instance(&spec.name))
        }
        async fn stop(&self, _: &str) -> RuntimeResult<()> {
            Ok(())
        }
        async fn resume(&self, name: &str) -> RuntimeResult<LocalInstance> {
            Ok(Fake::instance(name))
        }
        async fn list(&self) -> RuntimeResult<Vec<LocalSummary>> {
            Ok(vec![])
        }
        async fn status(&self, name: &str) -> RuntimeResult<InstanceStatus> {
            if self.live.lock().unwrap().contains_key(name) {
                Ok(InstanceStatus::Running)
            } else {
                Err(RuntimeError::NotFound(name.into()))
            }
        }
        async fn delete(&self, name: &str) -> RuntimeResult<()> {
            self.deletes.lock().unwrap().push(name.into());
            self.live.lock().unwrap().remove(name);
            Ok(())
        }
        async fn endpoints(&self, _: &str) -> RuntimeResult<LocalEndpoints> {
            Ok(Fake::instance("").endpoints)
        }
    }
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let legacy = Arc::new(LegacyRace {
        live: Mutex::default(),
        deletes: Mutex::default(),
        entered: entered.clone(),
        release: release.clone(),
    });
    let sbx2 = Sandboxes::builder()
        .local(legacy.clone())
        .state_dir(dir2.path())
        .build();
    let sbx2_b = sbx2.clone();
    let tb = tokio::spawn(async move { sbx2_b.create(owned_opts("legacy-x", "slow:1")).await });
    entered.notified().await;
    sbx2.create(owned_opts("legacy-x", "fast:1")).await.unwrap();
    release.notify_waiters();
    assert!(tb.await.unwrap().is_err());
    assert_eq!(
        legacy
            .live
            .lock()
            .unwrap()
            .get("legacy-x")
            .map(String::as_str),
        Some("fast:1")
    );
    assert!(legacy.deletes.lock().unwrap().is_empty());
    assert!(sbx2.state().load("legacy-x").is_some());
}

#[tokio::test]
async fn ownership_aware_single_failed_or_cancelled_create_still_cleans_up_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let rt = OwnedFake::new();
    let sbx = Sandboxes::builder()
        .local(rt.clone())
        .state_dir(dir.path())
        .build();

    // Cancelled after creating its own instance.
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    rt.set_gate(
        "hang:1",
        Gate {
            entered: entered.clone(),
            release: release.clone(),
            fail_after: None,
            insert_before_wait: true,
            insert_then_fail: false,
        },
    );
    let cancel = cua_sandbox_core::CancellationToken::new();
    let cancel_task = cancel.clone();
    let sbx_t = sbx.clone();
    let t = tokio::spawn(async move {
        sbx_t
            .create_cancellable(owned_opts("own-cancel", "hang:1"), cancel_task)
            .await
    });
    entered.notified().await;
    assert!(rt.get("own-cancel").unwrap().create_id.is_some());
    cancel.cancel();
    let err = t.await.unwrap().unwrap_err();
    assert!(matches!(err, Error::Cancelled(m) if m == "removed own-cancel"));
    assert!(rt.get("own-cancel").is_none());

    // Start fails after inserting its own instance.
    let entered2 = Arc::new(tokio::sync::Notify::new());
    let release2 = Arc::new(tokio::sync::Notify::new());
    rt.set_gate(
        "fail:1",
        Gate {
            entered: entered2.clone(),
            release: release2.clone(),
            fail_after: Some(RuntimeError::Other("boot timed out".into())),
            insert_before_wait: false,
            insert_then_fail: true,
        },
    );
    let sbx_t = sbx.clone();
    let t2 = tokio::spawn(async move { sbx_t.create(owned_opts("own-fail", "fail:1")).await });
    entered2.notified().await;
    release2.notify_waiters();
    assert!(t2.await.unwrap().is_err());
    assert!(rt.get("own-fail").is_none());
    assert!(sbx.state().load("own-fail").is_none());

    // Readiness fails after start succeeded and saved state.
    let mut o = owned_opts("own-ready", "ok:1").wait_for(Probe::Tcp(9999));
    o.ready_timeout = Duration::from_millis(150);
    assert!(matches!(sbx.create(o).await, Err(Error::Timeout(_))));
    assert!(rt.get("own-ready").is_none());
    assert!(sbx.state().load("own-ready").is_none());
}

#[tokio::test]
async fn many_concurrent_creates_same_name_leave_only_winner_intact() {
    let dir = tempfile::tempdir().unwrap();
    let rt = OwnedFake::new();
    let sbx = Sandboxes::builder()
        .local(rt.clone())
        .state_dir(dir.path())
        .build();
    let n = 12usize;
    // Wait inside `start()` so all 12 tasks observe `preexisting == false`
    // before any of them creates `race-x`.
    *rt.start_barrier.lock().unwrap() = Some(Arc::new(tokio::sync::Barrier::new(n)));
    let mut handles = Vec::with_capacity(n);
    for i in 0..n {
        let sbx = sbx.clone();
        let cancel = cua_sandbox_core::CancellationToken::new();
        handles.push(tokio::spawn(async move {
            sbx.create_cancellable(owned_opts("race-x", &format!("img:{i}")), cancel)
                .await
                .map(|_| i)
        }));
    }
    let mut winners = Vec::new();
    for h in handles {
        if let Ok(i) = h.await.unwrap() {
            winners.push(i);
        }
    }
    assert_eq!(winners.len(), 1, "exactly one create wins: {winners:?}");
    let entry = rt.get("race-x").expect("winner instance must still exist");
    assert_eq!(entry.image, format!("img:{}", winners[0]));
    let state = sbx
        .state()
        .load("race-x")
        .expect("winner state file must still exist");
    assert_eq!(state.create_id(), entry.create_id.as_deref());
    assert!(
        rt.deletes.lock().unwrap().is_empty(),
        "no loser may delete the winner: {:?}",
        rt.deletes.lock().unwrap()
    );
}

#[tokio::test]
async fn preexisting_sandbox_with_state_and_inflight_winner_without_state_survive() {
    let dir = tempfile::tempdir().unwrap();
    let rt = OwnedFake::new();
    let sbx = Sandboxes::builder()
        .local(rt.clone())
        .state_dir(dir.path())
        .build();

    // (a) Pre-existing sandbox with state file: failed start and cancel keep it.
    sbx.create(owned_opts("existing", "orig:1")).await.unwrap();
    let orig = rt.get("existing").unwrap();
    let orig_state = sbx.state().load("existing").unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    rt.set_gate(
        "fail-existing:1",
        Gate {
            entered: entered.clone(),
            release: release.clone(),
            fail_after: Some(RuntimeError::Other("boom".into())),
            insert_before_wait: false,
            insert_then_fail: false,
        },
    );
    let sbx_t = sbx.clone();
    let t = tokio::spawn(async move {
        sbx_t
            .create(owned_opts("existing", "fail-existing:1"))
            .await
    });
    entered.notified().await;
    release.notify_waiters();
    assert!(t.await.unwrap().is_err());
    assert_eq!(rt.get("existing").unwrap().id, orig.id);
    assert_eq!(
        sbx.state().load("existing").unwrap().create_id(),
        orig_state.create_id()
    );

    // (b) Winner A has created the runtime instance but has NOT written its
    // state file yet (in-flight); loser B cancels and must not delete A.
    let entered_b = Arc::new(tokio::sync::Notify::new());
    let release_b = Arc::new(tokio::sync::Notify::new());
    rt.set_gate(
        "pull-b:1",
        Gate {
            entered: entered_b.clone(),
            release: release_b.clone(),
            fail_after: None,
            insert_before_wait: false,
            insert_then_fail: false,
        },
    );
    let entered_a = Arc::new(tokio::sync::Notify::new());
    let release_a = Arc::new(tokio::sync::Notify::new());
    rt.set_gate(
        "boot-a:1",
        Gate {
            entered: entered_a.clone(),
            release: release_a.clone(),
            fail_after: None,
            insert_before_wait: true,
            insert_then_fail: false,
        },
    );
    let cancel_b = cua_sandbox_core::CancellationToken::new();
    let cancel_b_task = cancel_b.clone();
    let sbx_b = sbx.clone();
    let tb = tokio::spawn(async move {
        sbx_b
            .create_cancellable(owned_opts("inflight", "pull-b:1"), cancel_b_task)
            .await
    });
    entered_b.notified().await;

    let sbx_a = sbx.clone();
    let ta = tokio::spawn(async move { sbx_a.create(owned_opts("inflight", "boot-a:1")).await });
    entered_a.notified().await;
    assert!(sbx.state().load("inflight").is_none());
    let a_entry = rt.get("inflight").unwrap();

    cancel_b.cancel();
    assert!(matches!(tb.await.unwrap(), Err(Error::Cancelled(_))));
    assert_eq!(rt.get("inflight").unwrap().id, a_entry.id);

    release_a.notify_waiters();
    ta.await.unwrap().unwrap();
    assert_eq!(rt.get("inflight").unwrap().id, a_entry.id);
    assert_eq!(
        sbx.state().load("inflight").unwrap().create_id(),
        a_entry.create_id.as_deref()
    );
    assert!(rt.deletes.lock().unwrap().is_empty());
}
