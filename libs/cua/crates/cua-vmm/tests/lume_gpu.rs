// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! GPU acceleration and cancelled creates on Lume, against a fake `lume
//! serve` and an in-memory host preference (never the host's `defaults`).

#![cfg(feature = "lume")]

#[allow(dead_code)]
#[path = "support/fake_lume.rs"]
mod fake_lume;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use cua_vmm::lume::gpu::GpuPreference;
use cua_vmm::lume::{LumeRuntime, base_vm_name};
use cua_vmm::{GuestOs, ImageSource, Runtime, StartSpec, VmmError};
use fake_lume::{FakeLume, serve, temp_home};
use serde_json::json;

const REF: &str = "ghcr.io/trycua/macos:26";

/// The preference, logged into the fake's call list so its order against
/// the API calls shows.
struct Pref {
    on: Mutex<bool>,
    lume: Arc<Mutex<FakeLume>>,
}

impl std::fmt::Debug for Pref {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Pref")
    }
}

impl GpuPreference for Pref {
    fn get(&self) -> std::io::Result<bool> {
        Ok(*self.on.lock().unwrap())
    }
    fn set(&self, on: bool) -> std::io::Result<()> {
        *self.on.lock().unwrap() = on;
        self.lume
            .lock()
            .unwrap()
            .calls
            .push(("PREF".into(), "set".into(), json!(on)));
        Ok(())
    }
}

async fn fake() -> (LumeRuntime, Arc<Mutex<FakeLume>>, Arc<Pref>) {
    let mut st = FakeLume::default();
    let base = base_vm_name(REF);
    st.vms.insert(
        base.clone(),
        json!({
            "name": base, "os": "macOS", "cpuCount": 2, "memorySize": 4u64 << 30,
            "diskSize": { "allocated": 1u64 << 30, "total": 150u64 << 30 },
            "display": "1024x768", "status": "stopped"
        }),
    );
    let state = Arc::new(Mutex::new(st));
    let url = serve(state.clone()).await;
    let pref = Arc::new(Pref {
        on: Mutex::new(false),
        lume: state.clone(),
    });
    let rt = fake_lume::runtime(url).with_gpu_preference(pref.clone());
    (rt, state, pref)
}

fn spec(name: &str) -> StartSpec {
    let mut s = StartSpec::new(
        name,
        ImageSource::Oci {
            reference: REF.into(),
        },
    )
    .os(GuestOs::Macos)
    .cpus(2)
    .memory_mb(4096);
    // These tests are about the GPU preference, not the network.
    s.network = Some(cua_vmm::network::NetworkSettings::preset(
        cua_vmm::network::NetworkPreset::Unprotected,
    ));
    s
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[tokio::test]
async fn a_gpu_vm_turns_the_preference_on_before_it_boots_and_off_when_deleted() {
    temp_home();
    let (rt, state, pref) = fake().await;
    let mut s = spec("gpu-a");
    s.gpu = Some(cua_vmm::gpu::PARAVIRTUAL.into());
    rt.start(&s).await.unwrap();
    let calls: Vec<(String, String)> = state
        .lock()
        .unwrap()
        .calls
        .iter()
        .map(|(m, p, _)| (m.clone(), p.clone()))
        .collect();
    let at = |m: &str, p: &str| calls.iter().position(|c| c.0 == m && c.1 == p);
    let set = at("PREF", "set").expect("the preference was set");
    let run = at("POST", "/lume/vms/gpu-a/run").expect("it booted");
    assert!(set < run, "set before the boot: {calls:?}");
    assert!(*pref.on.lock().unwrap());
    // A plain VM leaves it alone and does not turn it off.
    rt.start(&spec("plain-a")).await.unwrap();
    rt.delete("plain-a").await.unwrap();
    assert!(*pref.on.lock().unwrap(), "gpu-a still runs with it");
    rt.delete("gpu-a").await.unwrap();
    assert!(!*pref.on.lock().unwrap(), "no GPU VM is left");
}

#[tokio::test]
async fn gpu_acceleration_is_for_macos_guests_only() {
    temp_home();
    let (rt, _state, pref) = fake().await;
    // A Linux guest boots from a disk image and gets no GPU. (An OCI image is
    // a macOS base whatever `os` says, CUA-1778, so it is not refused.)
    let mut s = StartSpec::new(
        "gpu-linux",
        ImageSource::Disk {
            path: "/tmp/cua-test-linux.qcow2".into(),
        },
    )
    .os(GuestOs::Linux)
    .cpus(2)
    .memory_mb(4096);
    s.network = Some(cua_vmm::network::NetworkSettings::preset(
        cua_vmm::network::NetworkPreset::Unprotected,
    ));
    s.gpu = Some(cua_vmm::gpu::PARAVIRTUAL.into());
    let err = rt.start(&s).await.unwrap_err();
    assert!(matches!(err, VmmError::Unsupported { .. }), "{err}");
    let mut s = spec("gpu-virgl");
    s.gpu = Some(cua_vmm::gpu::VIRGL.into());
    let err = rt.start(&s).await.unwrap_err();
    assert!(matches!(err, VmmError::Unsupported { .. }), "{err}");
    assert!(!*pref.on.lock().unwrap());
}

/// A create cut off during the first boot deletes the clone it made; the
/// base it cloned stays.
#[tokio::test]
async fn a_create_cut_off_after_the_clone_deletes_the_clone() {
    temp_home();
    let (rt, state, _pref) = fake().await;
    state.lock().unwrap().hang_run = true;
    let cut = tokio::time::timeout(Duration::from_millis(1500), rt.start(&spec("cut-a"))).await;
    assert!(cut.is_err(), "the boot hangs, so the start was cut off");
    assert!(cua_vmm::cleanup::settle(Duration::from_secs(30)).await);
    let st = state.lock().unwrap();
    assert!(
        !st.vms.contains_key("cut-a"),
        "the clone is gone: {:?}",
        st.vms.keys()
    );
    assert!(st.vms.contains_key(&base_vm_name(REF)), "the base stays");
    assert!(
        st.calls
            .iter()
            .any(|(m, p, _)| m == "DELETE" && p == "/lume/vms/cut-a"),
        "{:?}",
        st.calls
    );
}

fn owned() -> cua_vmm::lume::OwnedVms {
    cua_vmm::lume::OwnedVms::default()
}

/// Runs `fut` for a moment, drops it, and waits for the clean-up it left.
async fn cut_off<T>(ms: u64, fut: impl Future<Output = T>) {
    let cut = tokio::time::timeout(Duration::from_millis(ms), fut).await;
    assert!(cut.is_err(), "it was cut off");
    assert!(cua_vmm::cleanup::settle(Duration::from_secs(30)).await);
}

/// A clone that cannot be deleted after its create was cut off, while it was
/// cloned or while it booted, stays recorded: it can be deleted later.
#[tokio::test]
async fn a_cancelled_clone_that_lume_does_not_delete_stays_recorded() {
    temp_home();
    for (name, clone) in [("stuck-clone", true), ("stuck-boot", false)] {
        let (rt, state, _pref) = fake().await;
        {
            let mut st = state.lock().unwrap();
            st.fail_delete = true;
            st.hang_run = true;
            st.slow = clone.then_some("/clone");
        }
        cut_off(if clone { 400 } else { 1500 }, rt.start(&spec(name))).await;
        assert!(state.lock().unwrap().vms.contains_key(name), "{name}");
        assert!(owned().owns(name), "{name} is still Cua's to delete");
        {
            let mut st = state.lock().unwrap();
            assert!(st.calls.iter().any(|(m, _, _)| m == "DELETE"), "{name}");
            st.fail_delete = false;
        }
        rt.delete(name).await.unwrap();
        assert!(!state.lock().unwrap().vms.contains_key(name));
        assert!(!owned().owns(name));
    }
}

#[tokio::test]
async fn a_create_cut_off_during_the_clone_leaves_nothing() {
    temp_home();
    let (rt, state, _pref) = fake().await;
    state.lock().unwrap().slow = Some("/clone");
    cut_off(400, rt.start(&spec("cut-clone"))).await;
    assert!(!state.lock().unwrap().vms.contains_key("cut-clone"));
    assert!(!owned().owns("cut-clone"));
}

/// The record went while the start was under way: the VM of that name may be
/// anyone's by now, so the cut-off start does not delete it.
#[tokio::test]
async fn a_cut_off_create_deletes_no_vm_it_has_no_record_of() {
    temp_home();
    let (rt, state, _pref) = fake().await;
    state.lock().unwrap().hang_run = true;
    cut_off(1500, async {
        let start = async { drop(rt.start(&spec("cut-foreign")).await) };
        let lose_record = async {
            tokio::time::sleep(Duration::from_millis(1000)).await;
            assert!(owned().owns("cut-foreign"), "recorded before it boots");
            owned().forget("cut-foreign");
        };
        tokio::join!(start, lose_record)
    })
    .await;
    let st = state.lock().unwrap();
    assert!(st.vms.contains_key("cut-foreign"));
    assert!(st.calls.iter().all(|(m, _, _)| m != "DELETE"));
}

/// Preparing warm states replaces only this home's, and a clone it was
/// cancelled in is recorded.
#[tokio::test]
async fn preparing_warm_states_keeps_foreign_vms_and_records_its_own() {
    temp_home();
    let (rt, state, _pref) = fake().await;
    let mut image = spec("warm");
    let reference = "ghcr.io/example/macos:warm-test";
    image.image = ImageSource::Oci {
        reference: reference.into(),
    };
    let base = base_vm_name(reference);
    let [warm, _] = cua_vmm::lume::warm_vm_names(&base);
    let building = format!("{warm}-new");
    {
        let mut st = state.lock().unwrap();
        let vm = st.vms[&base_vm_name(REF)].clone();
        for name in [&base, &building] {
            let mut vm = vm.clone();
            vm["name"] = json!(name);
            st.vms.insert(name.clone(), vm);
        }
        st.slow = Some("/clone");
    }
    let r = rt.prepare_warm(&image, Duration::ZERO).await;
    assert!(
        matches!(&r, Err(VmmError::AlreadyExists(n)) if *n == building),
        "{r:?}"
    );
    {
        let mut st = state.lock().unwrap();
        assert!(
            st.calls.iter().all(|(m, _, _)| m == "GET"),
            "{:?}",
            st.calls
        );
        st.vms.remove(&building);
    }

    cut_off(400, rt.prepare_warm(&image, Duration::ZERO)).await;
    assert!(state.lock().unwrap().vms.contains_key(&building));
    assert!(owned().owns(&building));
}
