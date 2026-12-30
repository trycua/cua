//! Resuming a stopped Lume VM (what `lume stop` or a host reboot leaves)
//! boots it again the way `start` boots an existing VM: a macOS guest gets
//! its setup share back (the env token its cua-spacesd starts with), and the
//! published ports the first start recorded. Hermetic: a fake `lume serve`
//! records the API calls.

#![cfg(feature = "lume")]

#[allow(dead_code)]
#[path = "support/fake_lume.rs"]
mod fake_lume;

use std::sync::{Arc, Mutex};

use cua_vmm::lume::{LumeRuntime, MACOS_SETUP_TOKEN_FILE};
use cua_vmm::{Runtime, Status, VmmError};
use fake_lume::{FakeLume, serve, temp_home};
use serde_json::json;

/// A fake with one macOS VM `name` in `status`.
async fn fake_with(name: &str, status: &str) -> (LumeRuntime, Arc<Mutex<FakeLume>>) {
    let mut st = FakeLume::default();
    st.vms.insert(
        name.into(),
        json!({
            "name": name, "os": "macOS", "cpuCount": 4, "memorySize": 4u64 << 30,
            "diskSize": { "allocated": 1u64 << 30, "total": 50u64 << 30 },
            "display": "1024x768", "status": status,
            "ipAddress": if status == "running" { json!("192.0.2.10") } else { json!(null) },
        }),
    );
    let state = Arc::new(Mutex::new(st));
    let url = serve(state.clone()).await;
    (fake_lume::runtime(url), state)
}

/// What an earlier `start` left under the runtime root: the setup share
/// with the env token, and the published ports.
fn earlier_start(name: &str) -> std::path::PathBuf {
    let dir = temp_home().join("lume-root").join(name);
    fake_lume::own(name);
    let setup = dir.join("setup");
    std::fs::create_dir_all(&setup).unwrap();
    std::fs::write(setup.join(MACOS_SETUP_TOKEN_FILE), "tok-1").unwrap();
    std::fs::write(dir.join("ports.json"), "[3211]").unwrap();
    setup
}

fn mutating_calls(st: &FakeLume) -> Vec<String> {
    st.calls
        .iter()
        .filter(|(m, _, _)| m != "GET")
        .map(|(m, p, _)| format!("{m} {p}"))
        .collect()
}

#[tokio::test]
async fn resume_boots_a_stopped_macos_vm_with_its_setup_share() {
    let name = "cua-e2e-resume-stopped";
    let setup = earlier_start(name);
    let (rt, state) = fake_with(name, "stopped").await;

    let inst = rt.resume(name).await.unwrap();
    assert_eq!(inst.status, Status::Running);
    assert_eq!(inst.endpoints.host, "192.0.2.10");
    assert_eq!(
        inst.endpoints.addr(3211).as_deref(),
        Some("192.0.2.10:3211")
    );

    let st = state.lock().unwrap();
    assert_eq!(
        mutating_calls(&st),
        [format!("POST /lume/vms/{name}/run")],
        "{:#?}",
        st.calls
    );
    let (_, _, run) = st.calls.iter().find(|(m, _, _)| m == "POST").unwrap();
    assert_eq!(
        run,
        &json!({
            "noDisplay": true,
            "sharedDirectories": [
                { "hostPath": setup.display().to_string(), "readOnly": true }
            ],
            // The ports the first start published, over vsock too.
            "forwards": [3211]
        })
    );
    assert_eq!(st.vms[name]["status"], "running");
}

#[tokio::test]
async fn resume_of_a_running_vm_does_not_boot_it_again() {
    let name = "cua-e2e-resume-running";
    earlier_start(name);
    let (rt, state) = fake_with(name, "running").await;

    let inst = rt.resume(name).await.unwrap();
    assert_eq!(inst.status, Status::Running);
    assert!(mutating_calls(&state.lock().unwrap()).is_empty());
}

#[tokio::test]
async fn stop_then_resume_restarts_the_vm() {
    let name = "cua-e2e-resume-restart";
    earlier_start(name);
    let (rt, state) = fake_with(name, "running").await;

    rt.stop(name).await.unwrap();
    rt.resume(name).await.unwrap();
    assert_eq!(
        mutating_calls(&state.lock().unwrap()),
        [
            format!("POST /lume/vms/{name}/stop"),
            format!("POST /lume/vms/{name}/run"),
        ]
    );
}

/// A VM the user made with `lume` is no Space: nothing boots, stops, copies,
/// claims or deletes it, whatever its state, and no state is made for it.
#[tokio::test]
async fn a_vm_cua_did_not_create_is_never_touched() {
    use cua_vmm::{ClaimIdentity, DeleteOwned, ImageSource, StartSpec};
    for status in ["running", "stopped"] {
        let name = format!("cua-e2e-foreign-{status}");
        let n = name.as_str();
        let (rt, state) = fake_with(n, status).await;
        let not_found = |what: &str, r: Result<(), VmmError>| {
            assert!(
                matches!(&r, Err(VmmError::NotFound(m)) if m == n),
                "{what} {status}: {r:?}"
            );
        };
        not_found("delete", rt.delete(n).await);
        not_found("stop", rt.stop(n).await);
        not_found("suspend", rt.suspend(n).await);
        not_found("resume", rt.resume(n).await.map(drop));
        not_found("status", rt.status(n).await.map(drop));
        not_found("fork", rt.fork(n, "cua-e2e-forked").await);
        not_found("endpoints", rt.endpoints(n).await.map(drop));
        not_found("guest_exec", rt.guest_exec(n).await.map(drop));
        let net = cua_vmm::network::NetworkSettings::internet();
        not_found("set_network", rt.set_network(n, &net).await.map(drop));
        not_found("checkpoint", rt.checkpoint(n, "cua-e2e-ck").await.map(drop));
        let id = ClaimIdentity::default();
        not_found("claim", rt.claim(n, "cua-e2e-new", &id).await.map(drop));
        let mut spec = StartSpec::new(n, ImageSource::Existing).os(cua_vmm::GuestOs::Macos);
        spec.network = Some(cua_vmm::network::NetworkSettings::preset(
            cua_vmm::network::NetworkPreset::Unprotected,
        ));
        not_found("start", rt.start(&spec).await.map(drop));
        spec.image = ImageSource::oci("registry.example/test/macos:26");
        let r = rt.start(&spec).await;
        assert!(matches!(&r, Err(VmmError::AlreadyExists(_))), "{r:?}");
        assert_eq!(
            rt.delete_if_owned(n, "some-create").await.unwrap(),
            DeleteOwned::NotFound
        );
        let st = state.lock().unwrap();
        assert!(mutating_calls(&st).is_empty(), "{:?}", st.calls);
        assert_eq!(st.vms[n]["status"], status);
        assert!(!temp_home().join("lume-root").join(n).exists());
    }
}

/// State under this home without the record: refused in words, and never
/// taken for an orphan's while Lume has the VM.
#[tokio::test]
async fn a_vm_with_state_but_no_record_is_refused_and_keeps_both() {
    let name = "cua-e2e-unrecorded";
    let dir = temp_home().join("lume-root").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("disk.img"), "disk").unwrap();
    let (rt, state) = fake_with(name, "running").await;
    for r in [
        rt.delete(name).await,
        rt.stop(name).await,
        rt.status(name).await.map(drop),
        rt.fork(name, "cua-e2e-unrecorded-fork").await,
        rt.endpoints(name).await.map(drop),
        rt.guest_exec(name).await.map(drop),
        rt.set_network(name, &cua_vmm::network::NetworkSettings::internet())
            .await
            .map(drop),
    ] {
        assert!(
            matches!(&r, Err(VmmError::Refused(m)) if m.contains(name)),
            "{r:?}"
        );
    }
    assert!(mutating_calls(&state.lock().unwrap()).is_empty());
    let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
    assert_eq!(left.len(), 1, "only its disk.img: {left:?}");
}

#[tokio::test]
async fn a_recorded_vm_is_deleted_with_its_record() {
    let name = "cua-e2e-owned-delete";
    earlier_start(name);
    let (rt, state) = fake_with(name, "running").await;
    rt.delete(name).await.unwrap();
    let st = state.lock().unwrap();
    assert!(!st.vms.contains_key(name));
    assert!(
        mutating_calls(&st).contains(&format!("DELETE /lume/vms/{name}")),
        "{:?}",
        st.calls
    );
    assert!(!cua_vmm::lume::OwnedVms::default().owns(name));
    assert!(!temp_home().join("lume-root").join(name).exists());
}

/// The caller is gone while Lume renames a pool member: the VM's record and
/// files still follow it to its new name, so its create can delete it.
#[tokio::test]
async fn a_claim_cut_off_during_the_rename_still_hands_the_vm_over() {
    let (member, new) = ("cua-e2e-claim-member", "cua-e2e-claim-new");
    earlier_start(member);
    let (rt, state) = fake_with(member, "running").await;
    state.lock().unwrap().slow = Some("/rename");
    let id = cua_vmm::ClaimIdentity {
        create_id: Some("create-c".into()),
        ..Default::default()
    };
    let cut = std::time::Duration::from_millis(300);
    let r = tokio::time::timeout(cut, rt.claim(member, new, &id)).await;
    assert!(r.is_err(), "the rename was still under way");
    assert!(cua_vmm::cleanup::settle(std::time::Duration::from_secs(20)).await);
    let owned = cua_vmm::lume::OwnedVms::default();
    assert!(!owned.owns(member));
    assert_eq!(owned.create_id(new).as_deref(), Some("create-c"));
    let root = temp_home().join("lume-root");
    assert!(!root.join(member).exists());
    assert!(root.join(new).join("ports.json").exists());
    assert_eq!(
        rt.delete_if_owned(new, "create-c").await.unwrap(),
        cua_vmm::DeleteOwned::Deleted
    );
    assert!(state.lock().unwrap().vms.is_empty());
}

#[tokio::test]
async fn resume_of_an_unknown_vm_is_not_found() {
    let (rt, state) = fake_with("cua-e2e-resume-other", "stopped").await;
    let err = rt.resume("cua-e2e-resume-missing").await.unwrap_err();
    assert!(
        matches!(&err, VmmError::NotFound(n) if n == "cua-e2e-resume-missing"),
        "{err:?}"
    );
    assert!(mutating_calls(&state.lock().unwrap()).is_empty());
}
