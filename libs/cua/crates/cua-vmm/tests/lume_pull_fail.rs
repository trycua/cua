//! A macOS create whose base image download stops partway fails within
//! seconds, with the reason, and leaves nothing behind; the next try pulls
//! again and finishes.
//!
//! Hermetic: a fake `lume serve` runs the async pull (`POST
//! /lume/pull/start`, then `GET /lume/vms/:name` while it pulls) and ends it
//! one of three ways: Lume reports the pull failed, the pull is cancelled
//! outside the SDK (Lume no longer knows the VM), or `lume serve` dies with
//! the pull inside it. Without the fix each waited out the pull's idle
//! timeout (10 minutes in the daemon, 10 s here).

#![cfg(feature = "lume")]

#[allow(dead_code)]
#[path = "support/fake_lume.rs"]
mod fake_lume;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cua_vmm::lume::base_vm_name;
use cua_vmm::{GuestOs, ImageSource, Runtime, StartSpec, VmmError};
use fake_lume::{FakeLume, FakePull, PullEnd, serve, temp_home};

/// One image per test: tests run in parallel and share the owned-VM records.
const REF_FAILED: &str = "registry.example/test/macos:failed";
const REF_VANISHED: &str = "registry.example/test/macos:vanished";
const REF_DIED: &str = "registry.example/test/macos:died";

/// Plenty of free disk, so the pull's disk guard never decides the test.
struct Roomy;
impl cua_vmm::disk::SpaceProbe for Roomy {
    fn space(&self, _: &std::path::Path) -> std::io::Result<cua_vmm::disk::Space> {
        Ok(cua_vmm::disk::Space {
            available: 1 << 50,
            total: 1 << 50,
        })
    }
}

fn spec(name: &str, reference: &str) -> StartSpec {
    let mut s = StartSpec::new(
        name,
        ImageSource::Oci {
            reference: reference.into(),
        },
    )
    .os(GuestOs::Macos)
    .cpus(2)
    .memory_mb(4096);
    // These tests are about the clone and the pull, not the network.
    s.network = Some(cua_vmm::network::NetworkSettings::preset(
        cua_vmm::network::NetworkPreset::Unprotected,
    ));
    s
}

fn pull(end: PullEnd) -> FakePull {
    FakePull {
        polls: 4,
        step: 1 << 30,
        total: 30 << 30,
        end,
    }
}

async fn fake(end: PullEnd) -> (Arc<Mutex<FakeLume>>, String) {
    temp_home();
    cua_vmm::disk::set_probe(Some(Arc::new(Roomy)));
    let state = Arc::new(Mutex::new(FakeLume {
        pull: Some(pull(end)),
        ..Default::default()
    }));
    let url = serve(state.clone()).await;
    (state, url)
}

fn owns(name: &str) -> bool {
    cua_vmm::lume::OwnedVms::default()
        .list()
        .iter()
        .any(|r| r.name == name)
}

/// Starts `name`, expecting the pull to stop: the error, and how long the
/// create took to fail.
async fn failed_create(url: String, name: &str, reference: &str) -> (VmmError, Duration) {
    let rt = fake_lume::runtime(url);
    let t = Instant::now();
    let err = rt.start(&spec(name, reference)).await.unwrap_err();
    (err, t.elapsed())
}

#[tokio::test]
async fn a_pull_lume_reports_failed_says_why_and_leaves_nothing() {
    let (state, url) = fake(PullEnd::Fails("The network connection was lost.".into())).await;
    let (err, took) = failed_create(url, "cua-pf-failed", REF_FAILED).await;
    assert!(took < Duration::from_secs(5), "failed after {took:?}");
    assert!(matches!(err, VmmError::PullStopped { .. }), "{err}");
    assert!(
        err.to_string()
            .contains("stopped before it finished (The network connection was lost)"),
        "{err}"
    );
    let st = state.lock().unwrap();
    assert!(st.vms.is_empty(), "no VM is left: {:?}", st.vms.keys());
    assert!(!owns(&base_vm_name(REF_FAILED)), "no base record is left");
    assert!(
        !temp_home().join("lume-root/cua-pf-failed").exists(),
        "a failed pull must not leave per-instance metadata"
    );
}

#[tokio::test]
async fn a_pull_cancelled_outside_fails_within_seconds() {
    let (state, url) = fake(PullEnd::Vanishes).await;
    let (err, took) = failed_create(url, "cua-pf-vanished", REF_VANISHED).await;
    assert!(took < Duration::from_secs(6), "failed after {took:?}");
    assert!(
        err.to_string().contains("(it was cancelled outside Cua)"),
        "{err}"
    );
    assert!(state.lock().unwrap().vms.is_empty());
    assert!(!owns(&base_vm_name(REF_VANISHED)));
}

#[tokio::test]
async fn a_failed_protected_create_leaves_no_network_or_port_metadata() {
    let (_, url) = fake(PullEnd::Fails("image tag not found".into())).await;
    let name = "cua-pf-protected";
    let mut request = spec(name, "registry.example/test/macos:protected-failed");
    request.network = Some(cua_vmm::network::NetworkSettings::internet());
    request.ports = vec![3211];
    let err = fake_lume::runtime(url).start(&request).await.unwrap_err();
    assert!(matches!(err, VmmError::PullStopped { .. }), "{err}");
    assert!(!temp_home().join("lume-root").join(name).exists());
}

#[tokio::test]
async fn a_conflicting_create_preserves_existing_metadata() {
    temp_home();
    for protected in [false, true] {
        let name = format!("cua-pf-conflict-{protected}");
        let dir = temp_home().join("lume-root").join(&name);
        std::fs::create_dir_all(&dir).unwrap();
        let files = [
            ("network.json", "original network settings"),
            ("ports.json", "[8080]"),
            ("gateway.json", "original gateway"),
        ];
        for (file, contents) in files {
            std::fs::write(dir.join(file), contents).unwrap();
        }
        let mut state = FakeLume::default();
        state.vms.insert(
            name.clone(),
            serde_json::json!({
                "name": name, "os": "macOS", "cpuCount": 2,
                "memorySize": 4u64 << 30,
                "diskSize": { "allocated": 1u64 << 30, "total": 50u64 << 30 },
                "display": "1024x768", "status": "stopped"
            }),
        );
        let url = serve(Arc::new(Mutex::new(state))).await;
        let mut request = spec(&name, "registry.example/test/macos:conflict");
        if protected {
            request.network = Some(cua_vmm::network::NetworkSettings::internet());
        }
        request
            .labels
            .insert("ai.cua.create".into(), "new-attempt".into());
        request.ports = vec![3211];
        let err = fake_lume::runtime(url).start(&request).await.unwrap_err();
        assert!(matches!(err, VmmError::AlreadyExists(_)), "{err}");
        for (file, contents) in files {
            assert_eq!(std::fs::read_to_string(dir.join(file)).unwrap(), contents);
        }
    }
}

/// `lume serve` dies mid-pull: the create fails within seconds saying so,
/// nothing is left, and the next try (a restarted serve) pulls again from
/// the start of the request and boots the Space.
#[tokio::test]
async fn a_serve_that_dies_mid_pull_fails_fast_and_try_again_finishes() {
    let (state, url) = fake(PullEnd::ServeDies).await;
    let (err, took) = failed_create(url, "cua-pf-died", REF_DIED).await;
    assert!(took < Duration::from_secs(6), "failed after {took:?}");
    assert!(err.to_string().contains("(Lume stopped running)"), "{err}");
    assert!(state.lock().unwrap().dead, "the fake serve died mid-pull");
    assert!(state.lock().unwrap().vms.is_empty());
    assert!(!owns("cua-pf-died"));
    assert!(!owns(&base_vm_name(REF_DIED)));

    // Try again: Lume is serving again and this pull finishes.
    let again = {
        let mut st = state.lock().unwrap();
        st.dead = false;
        st.pull = Some(pull(PullEnd::Completes));
        st.calls.clear();
        st.before_run = Some(|name| {
            let dir = temp_home().join("lume-root").join(name);
            let ports: Vec<u16> =
                serde_json::from_slice(&std::fs::read(dir.join("ports.json")).unwrap()).unwrap();
            assert_eq!(ports, [3211], "published ports must be present before boot");
            let network: cua_vmm::network::NetworkSettings =
                serde_json::from_slice(&std::fs::read(dir.join("network.json")).unwrap()).unwrap();
            assert_eq!(
                network.preset,
                cua_vmm::network::NetworkPreset::Unprotected,
                "an unprotected network must be recorded before boot"
            );
        });
        state.clone()
    };
    let url = serve(again).await;
    let rt = fake_lume::runtime(url);
    let mut request = spec("cua-pf-died", REF_DIED);
    request.ports = vec![3211];
    rt.start(&request).await.unwrap();
    // The stopped existing-VM path must also persist updates before boot.
    rt.stop("cua-pf-died").await.unwrap();
    std::fs::remove_file(temp_home().join("lume-root/cua-pf-died/ports.json")).unwrap();
    rt.start(&request).await.unwrap();
    let st = state.lock().unwrap();
    let base = base_vm_name(REF_DIED);
    let starts = st
        .calls
        .iter()
        .filter(|(m, p, _)| m == "POST" && p == "/lume/pull/start")
        .count();
    assert_eq!(starts, 1, "the retry asks Lume to pull again");
    assert!(st.vms.contains_key(&base), "the base is pulled");
    assert_eq!(st.vms["cua-pf-died"]["status"], "running");
}

fn linux_disk_spec(name: &str, disk: &std::path::Path) -> StartSpec {
    let mut s = StartSpec::new(
        name,
        ImageSource::Disk {
            path: disk.to_path_buf(),
        },
    )
    .os(GuestOs::Linux)
    .cpus(2)
    .memory_mb(2048);
    s.network = Some(cua_vmm::network::NetworkSettings::preset(
        cua_vmm::network::NetworkPreset::Unprotected,
    ));
    s
}

#[tokio::test]
async fn a_failed_linux_disk_precreate_leaves_no_instance_dir() {
    temp_home();
    cua_vmm::disk::set_probe(Some(Arc::new(Roomy)));
    let url = serve(Arc::new(Mutex::new(FakeLume::default()))).await;
    let missing_disk = temp_home().join("does-not-exist.qcow2");

    // Managed SSH (ssh = None): creates dir before prepare_linux, must clean up on failure.
    let name_managed = "cua-pf-linux-managed";
    let dir_managed = temp_home().join("lume-root").join(name_managed);
    let err = fake_lume::runtime(url.clone())
        .start(&linux_disk_spec(name_managed, &missing_disk))
        .await
        .unwrap_err();
    assert!(
        !dir_managed.exists(),
        "failed Linux pre-create leaked dir after {err}"
    );

    // Caller-provided SSH: prepare_linux fails before create, must clean up on failure.
    let name_caller = "cua-pf-linux-caller";
    let dir_caller = temp_home().join("lume-root").join(name_caller);
    let mut caller_spec = linux_disk_spec(name_caller, &missing_disk);
    caller_spec.ssh = Some(cua_vmm::SshAccess {
        user: "cua".into(),
        private_key: temp_home().join("unused-key"),
        password: None,
    });
    let err = fake_lume::runtime(url.clone())
        .start(&caller_spec)
        .await
        .unwrap_err();
    assert!(
        !dir_caller.exists(),
        "failed Linux pre-create (caller SSH) leaked dir after {err}"
    );

    // A pre-existing directory is not removed when pre-create fails.
    let name_pre = "cua-pf-linux-preexisting";
    let dir_pre = temp_home().join("lume-root").join(name_pre);
    std::fs::create_dir_all(&dir_pre).unwrap();
    std::fs::write(dir_pre.join("keep.txt"), b"keep").unwrap();
    let _ = fake_lume::runtime(url)
        .start(&linux_disk_spec(name_pre, &missing_disk))
        .await
        .unwrap_err();
    assert!(dir_pre.join("keep.txt").exists());
}

#[tokio::test]
async fn a_conflicting_linux_disk_create_preserves_existing_dir_and_creates_nothing() {
    temp_home();
    let missing_disk = temp_home().join("does-not-exist.qcow2");
    for has_dir in [false, true] {
        let name = format!("cua-pf-linux-conflict-{has_dir}");
        let dir = temp_home().join("lume-root").join(&name);
        if has_dir {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("ports.json"), b"[8080]").unwrap();
        }
        let mut state = FakeLume::default();
        state.vms.insert(
            name.clone(),
            serde_json::json!({
                "name": name, "os": "linux", "cpuCount": 2,
                "memorySize": 2u64 << 30,
                "diskSize": { "allocated": 1u64 << 30, "total": 20u64 << 30 },
                "display": "1024x768", "status": "stopped"
            }),
        );
        let url = serve(Arc::new(Mutex::new(state))).await;
        let mut request = linux_disk_spec(&name, &missing_disk);
        request
            .labels
            .insert("ai.cua.create".into(), "other-attempt".into());
        let err = fake_lume::runtime(url).start(&request).await.unwrap_err();
        assert!(matches!(err, VmmError::AlreadyExists(_)), "{err}");
        if has_dir {
            assert_eq!(
                std::fs::read_to_string(dir.join("ports.json")).unwrap(),
                "[8080]"
            );
            assert!(
                !dir.join("id_ed25519").exists(),
                "conflicting create must not generate SSH keys in an existing VM dir"
            );
        } else {
            assert!(
                !dir.exists(),
                "conflicting create must not create a directory for an existing VM"
            );
        }
    }
}

#[tokio::test]
async fn delete_if_owned_preserves_unowned_vm_and_metadata() {
    temp_home();
    let name = "cua-pf-unowned";
    let dir = temp_home().join("lume-root").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("ports.json"), b"[3211]").unwrap();
    let mut state = FakeLume::default();
    state.vms.insert(
        name.into(),
        serde_json::json!({
            "name": name, "os": "macOS", "cpuCount": 2,
            "memorySize": 4u64 << 30,
            "diskSize": { "allocated": 1u64 << 30, "total": 50u64 << 30 },
            "display": "1024x768", "status": "stopped"
        }),
    );
    let state = Arc::new(Mutex::new(state));
    let url = serve(state.clone()).await;
    let rt = fake_lume::runtime(url);

    for cid in ["", "wrong-attempt"] {
        assert_eq!(
            rt.delete_if_owned(name, cid).await.unwrap(),
            cua_vmm::DeleteOwned::NotOwned,
            "cid={cid:?}"
        );
    }
    assert!(state.lock().unwrap().vms.contains_key(name));
    assert!(dir.join("ports.json").exists());
}

fn linux_vm_record(name: &str) -> serde_json::Value {
    serde_json::json!({
        "name": name, "os": "linux", "cpuCount": 2,
        "memorySize": 2u64 << 30,
        "diskSize": { "allocated": 1u64 << 30, "total": 20u64 << 30 },
        "display": "1024x768", "status": "stopped"
    })
}

#[cfg(unix)]
fn ensure_linux_test_disk() -> std::path::PathBuf {
    static DISK: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    DISK.get_or_init(|| {
        let bin_dir = temp_home().join(".cua/bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let shim = bin_dir.join("qemu-img");
        if !shim.exists() {
            // Reached by `host::which` only when no system `qemu-img` is on PATH
            // or standard system directories.
            let tmp = bin_dir.join("qemu-img.tmp");
            std::fs::write(
                &tmp,
                "#!/bin/sh\nif [ \"$1\" = convert ] && [ \"$#\" -eq 8 ]; then\n  exec cp \"$7\" \"$8\"\nfi\nexit 1\n",
            )
            .unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::rename(&tmp, &shim).unwrap();
        }
        let disk = temp_home().join("tiny-linux.raw");
        std::fs::write(&disk, vec![0u8; 4096]).unwrap();
        disk
    })
    .clone()
}

fn linux_disk_spec_seeded(name: &str, disk: &std::path::Path) -> StartSpec {
    let mut s = linux_disk_spec(name, disk);
    // Avoid shelling out to ssh-keygen during create-failure tests.
    s.cloud_init_user_data = Some("#cloud-config\n".into());
    s
}

#[cfg(unix)]
#[tokio::test]
async fn linux_disk_create_failure_preserves_dir_on_get_error() {
    temp_home();
    cua_vmm::disk::set_probe(Some(Arc::new(Roomy)));
    let disk = ensure_linux_test_disk();
    let name = "cua-pf-linux-create-get-err";
    let dir = temp_home().join("lume-root").join(name);

    let state = Arc::new(Mutex::new(FakeLume {
        on_create: Some(|st, _| {
            st.fail_get = true;
            (500, serde_json::json!({ "message": "create failed" }))
        }),
        ..Default::default()
    }));
    let url = serve(state.clone()).await;
    let err = fake_lume::runtime(url)
        .start(&linux_disk_spec_seeded(name, &disk))
        .await
        .unwrap_err();
    assert!(
        dir.join("disk.img").exists(),
        "new dir must be preserved when post-failure GET errors ({err})"
    );
    let st = state.lock().unwrap();
    let gets = st
        .calls
        .iter()
        .filter(|(m, p, _)| m == "GET" && p == &format!("/lume/vms/{name}"))
        .count();
    let creates = st
        .calls
        .iter()
        .filter(|(m, p, _)| m == "POST" && p == "/lume/vms")
        .count();
    assert_eq!(creates, 1);
    // At the start, before its disk is put in place, and after the failure.
    assert_eq!(gets, 3);
}

#[cfg(unix)]
#[tokio::test]
async fn linux_disk_create_failure_preserves_dir_on_concurrent_winner() {
    temp_home();
    cua_vmm::disk::set_probe(Some(Arc::new(Roomy)));
    let disk = ensure_linux_test_disk();
    let name = "cua-pf-linux-create-winner";
    let dir = temp_home().join("lume-root").join(name);

    let state = Arc::new(Mutex::new(FakeLume {
        on_create: Some(|st, vm| {
            st.vms.insert(vm.to_string(), linux_vm_record(vm));
            (409, serde_json::json!({ "message": "already exists" }))
        }),
        ..Default::default()
    }));
    let url = serve(state.clone()).await;
    let err = fake_lume::runtime(url)
        .start(&linux_disk_spec_seeded(name, &disk))
        .await
        .unwrap_err();
    assert!(
        dir.join("disk.img").exists(),
        "new dir must be preserved when Lume reports the VM exists ({err})"
    );
    let st = state.lock().unwrap();
    let gets = st
        .calls
        .iter()
        .filter(|(m, p, _)| m == "GET" && p == &format!("/lume/vms/{name}"))
        .count();
    // At the start, before its disk is put in place, and after the failure.
    assert_eq!(gets, 3);
}

#[cfg(unix)]
#[tokio::test]
async fn linux_disk_create_failure_removes_only_new_dir_when_confirmed_absent() {
    temp_home();
    cua_vmm::disk::set_probe(Some(Arc::new(Roomy)));
    let disk = ensure_linux_test_disk();

    let state = Arc::new(Mutex::new(FakeLume {
        on_create: Some(|_, _| (500, serde_json::json!({ "message": "create failed" }))),
        ..Default::default()
    }));
    let url = serve(state.clone()).await;

    // Newly created directory is removed when Lume positively returns NotFound.
    let name = "cua-pf-linux-create-absent";
    let dir = temp_home().join("lume-root").join(name);
    let err = fake_lume::runtime(url.clone())
        .start(&linux_disk_spec_seeded(name, &disk))
        .await
        .unwrap_err();
    assert!(
        !dir.exists(),
        "new dir must be removed when create fails and Lume confirms absent ({err})"
    );

    // Pre-existing directory is preserved even when create fails and Lume confirms absent.
    let pre_name = "cua-pf-linux-create-preexisting";
    let pre_dir = temp_home().join("lume-root").join(pre_name);
    std::fs::create_dir_all(&pre_dir).unwrap();
    std::fs::write(pre_dir.join("keep.txt"), b"keep").unwrap();
    let _ = fake_lume::runtime(url)
        .start(&linux_disk_spec_seeded(pre_name, &disk))
        .await
        .unwrap_err();
    assert!(pre_dir.join("keep.txt").exists());
    let st = state.lock().unwrap();
    let pre_gets = st
        .calls
        .iter()
        .filter(|(m, p, _)| m == "GET" && p == &format!("/lume/vms/{pre_name}"))
        .count();
    assert_eq!(
        pre_gets, 2,
        "unowned dir should not trigger a GET after the failure"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn linux_disk_create_cancellation_preserves_new_dir() {
    temp_home();
    cua_vmm::disk::set_probe(Some(Arc::new(Roomy)));
    let disk = ensure_linux_test_disk();
    let name = "cua-pf-linux-create-cancel";
    let dir = temp_home().join("lume-root").join(name);

    let state = Arc::new(Mutex::new(FakeLume {
        hang_create: true,
        ..Default::default()
    }));
    let url = serve(state.clone()).await;
    let request = linux_disk_spec_seeded(name, &disk);
    let handle = tokio::spawn(async move { fake_lume::runtime(url).start(&request).await });

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let saw_create = state
            .lock()
            .unwrap()
            .calls
            .iter()
            .any(|(m, p, _)| m == "POST" && p == "/lume/vms");
        if saw_create {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for POST /lume/vms"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    handle.abort();
    let _ = handle.await;
    assert!(
        dir.join("disk.img").exists(),
        "cancelling during client.create must fail closed and preserve dir"
    );
}

#[tokio::test]
async fn linux_disk_prepare_failure_preserves_dir_unless_confirmed_absent() {
    temp_home();
    cua_vmm::disk::set_probe(Some(Arc::new(Roomy)));
    let missing_disk = temp_home().join("does-not-exist.qcow2");

    // Concurrent winner appears in Lume while prepare_linux fails.
    let winner = "cua-pf-linux-prep-winner";
    let winner_dir = temp_home().join("lume-root").join(winner);
    let winner_state = Arc::new(Mutex::new(FakeLume {
        after_get: Some(|st, vm| {
            st.vms.insert(vm.to_string(), linux_vm_record(vm));
        }),
        ..Default::default()
    }));
    let winner_url = serve(winner_state.clone()).await;
    let _ = fake_lume::runtime(winner_url)
        .start(&linux_disk_spec_seeded(winner, &missing_disk))
        .await
        .unwrap_err();
    assert!(winner_dir.exists());
    assert_eq!(
        winner_state
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|(m, p, _)| m == "GET" && p == &format!("/lume/vms/{winner}"))
            .count(),
        2
    );

    // Lume GET returns HTTP 500 while cleaning up after prepare_linux fails.
    let err_name = "cua-pf-linux-prep-get-err";
    let err_dir = temp_home().join("lume-root").join(err_name);
    let err_state = Arc::new(Mutex::new(FakeLume {
        after_get: Some(|st, _| {
            st.fail_get = true;
        }),
        ..Default::default()
    }));
    let err_url = serve(err_state.clone()).await;
    let _ = fake_lume::runtime(err_url)
        .start(&linux_disk_spec_seeded(err_name, &missing_disk))
        .await
        .unwrap_err();
    assert!(err_dir.exists());
    assert_eq!(
        err_state
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|(m, p, _)| m == "GET" && p == &format!("/lume/vms/{err_name}"))
            .count(),
        2
    );
}

/// A disk that is there before the VM is another one's, or what an
/// interrupted create left: the VM gets the disk it was asked for.
#[cfg(unix)]
#[tokio::test]
async fn a_leftover_disk_is_never_booted() {
    temp_home();
    cua_vmm::disk::set_probe(Some(Arc::new(Roomy)));
    let disk = ensure_linux_test_disk();
    let name = "cua-pf-linux-leftover";
    let dir = temp_home().join("lume-root").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("disk.img"), b"cut off").unwrap();
    let state = Arc::new(Mutex::new(FakeLume {
        on_create: Some(|_, _| (500, serde_json::json!({ "message": "create failed" }))),
        ..Default::default()
    }));
    let url = serve(state).await;
    let _ = fake_lume::runtime(url)
        .start(&linux_disk_spec_seeded(name, &disk))
        .await
        .unwrap_err();
    let got = std::fs::read(dir.join("disk.img")).unwrap();
    assert!(got == std::fs::read(&disk).unwrap(), "{} bytes", got.len());
    assert!(!std::fs::read_dir(&dir).unwrap().any(|e| {
        let name = e.unwrap().file_name();
        name.to_string_lossy().starts_with(".disk.img.")
    }));
}

/// Another create of the same name finished while this one converted its
/// disk: that VM keeps its own.
#[cfg(unix)]
#[tokio::test]
async fn a_disk_is_never_put_under_a_vm_made_meanwhile() {
    temp_home();
    cua_vmm::disk::set_probe(Some(Arc::new(Roomy)));
    let disk = ensure_linux_test_disk();
    let name = "cua-pf-linux-overtaken";
    let dir = temp_home().join("lume-root").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("disk.img"), b"the winner's").unwrap();
    let state = Arc::new(Mutex::new(FakeLume {
        after_get: Some(|st, vm| {
            st.vms.insert(vm.to_string(), linux_vm_record(vm));
        }),
        ..Default::default()
    }));
    let url = serve(state).await;
    let err = fake_lume::runtime(url)
        .start(&linux_disk_spec_seeded(name, &disk))
        .await
        .unwrap_err();
    assert!(matches!(err, VmmError::AlreadyExists(_)), "{err}");
    assert_eq!(
        std::fs::read(dir.join("disk.img")).unwrap(),
        b"the winner's"
    );
}
