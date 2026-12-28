//! Checkpointing and power transitions of a Lume macOS VM behind `cua-netgw`:
//!
//! - Because `vfkit` attaches over a connectionless `unixgram` socket, the old
//!   `cua-netgw` must be stopped (and waited on to exit) before a new one is
//!   started on resume/checkpoint, and whenever the VM stops, suspends, is
//!   deleted, or fails to start.
//! - Because `POST /lume/vms/:name/run` returns HTTP 202 asynchronously,
//!   checkpoint waits for the source VM to finish stopping after `suspend` and
//!   to actually return to `running` (with its saved state consumed) after
//!   `run`, retrying once if the first async `run` leaves the saved state
//!   intact (the `config.json` lock race), and failing cleanly with no leaked
//!   gateway or orphan clone if it never comes back.

#![cfg(all(feature = "lume", unix))]

#[allow(dead_code)]
#[path = "support/fake_lume.rs"]
mod fake_lume;

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use cua_vmm::lume::{LumeConfig, LumeRuntime, MACOS_SETUP_TOKEN_FILE};
use cua_vmm::network::NetworkSettings;
use cua_vmm::{Runtime, VmmError, host, netgw};
use fake_lume::{FakeLume, serve, temp_home};
use serde_json::json;

/// Installs one executable fake `cua-netgw` for the test binary (set once
/// before spawning gateways) so every test runs safely in parallel.
fn fake_netgw() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let dir = temp_home().join("bin");
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("cua-netgw");
        std::fs::write(
            &bin,
            "#!/bin/sh\n\
             trap 'rm -f netgw.pid; exit 0' TERM INT\n\
             echo $$ > netgw.pid.tmp\n\
             mv netgw.pid.tmp netgw.pid\n\
             i=0\n\
             while [ \"$i\" -lt 600 ]; do i=$((i + 1)); sleep 0.05; done\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        // SAFETY: initialized once via OnceLock before any test reads CUA_NETGW.
        unsafe {
            std::env::set_var("CUA_NETGW", &bin);
        }
        bin
    })
}

fn fast_runtime(url: String, ip_timeout: Duration) -> LumeRuntime {
    let home = temp_home();
    LumeRuntime::new(LumeConfig {
        channel: cua_home::channel::CuaChannel::Stable,
        url,
        spawn_serve: false,
        allow_install: false,
        root: home.join("lume-root"),
        ip_timeout,
        pull_timeout: Duration::from_secs(5),
        leases_path: home.join("no-leases").display().to_string(),
    })
}

fn mac_vm(name: &str, status: &str) -> serde_json::Value {
    json!({
        "name": name,
        "os": "macOS",
        "cpuCount": 4,
        "memorySize": 4u64 << 30,
        "diskSize": { "allocated": 1u64 << 30, "total": 50u64 << 30 },
        "display": "1024x768",
        "status": status,
        "macAddress": "72:89:97:e4:61:a8",
        "ipAddress": if status == "running" { json!("10.0.3.15") } else { json!(null) },
    })
}

fn prepare_protected_vm(name: &str) -> PathBuf {
    let _ = fake_netgw();
    let dir = temp_home().join("lume-root").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    let setup = dir.join("setup");
    std::fs::create_dir_all(&setup).unwrap();
    std::fs::write(setup.join(MACOS_SETUP_TOKEN_FILE), "tok-1").unwrap();
    std::fs::write(dir.join("ports.json"), "[3211]").unwrap();
    std::fs::write(
        dir.join("network.json"),
        serde_json::to_vec(&NetworkSettings::internet()).unwrap(),
    )
    .unwrap();
    dir
}

fn read_pid(dir: &Path) -> Option<u32> {
    std::fs::read_to_string(dir.join(netgw::PID_FILE))
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

/// Waits briefly for the background wait task in `netgw::start` to collect an
/// already-exited gateway process (`host::pid_alive` uses `kill -0`, which
/// returns true while the process is briefly in zombie state `Z`).
async fn assert_exited(pid: u32) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while host::pid_alive(pid) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "gateway pid {pid} is still alive after stop"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn checkpoint_replaces_gateway_and_waits_for_stop_and_restore() {
    let name = "cua-ckpt-replace";
    let ckpt = "cua-ckpt-replace-snap";
    let dir = prepare_protected_vm(name);
    fake_lume::own(name);

    let mut st = FakeLume {
        suspend_running_polls: 2,
        restore_polls: 2,
        ..Default::default()
    };
    st.vms.insert(name.into(), mac_vm(name, "running"));
    let state = Arc::new(Mutex::new(st));
    let url = serve(state.clone()).await;
    let rt = fast_runtime(url, Duration::from_secs(5));

    // Seed an initial live gateway for the running VM.
    std::fs::write(dir.join(netgw::CONFIG_FILE), "{}").unwrap();
    let pid1 = netgw::start(fake_netgw(), &dir, Duration::from_secs(5))
        .await
        .unwrap();
    assert!(netgw::gateway_running(&dir));

    rt.checkpoint(name, ckpt).await.unwrap();

    // The previous gateway was stopped before the replacement started.
    let pid2 = read_pid(&dir).expect("new gateway pid recorded");
    assert_ne!(pid1, pid2, "checkpoint must spawn a fresh gateway");
    assert_exited(pid1).await;
    assert!(netgw::gateway_running(&dir));

    // The source finished restoring and is running; the clone keeps its state.
    {
        let st = state.lock().unwrap();
        assert_eq!(st.vms[name]["status"], "running");
        assert_eq!(st.vms[name]["savedState"], false);
        assert_eq!(st.vms[ckpt]["savedState"], true);
    }

    rt.stop(name).await.unwrap();
    assert_exited(pid2).await;
    assert!(!netgw::gateway_running(&dir));
}

#[tokio::test]
async fn checkpoint_retries_once_when_first_async_run_leaves_saved_state() {
    let name = "cua-ckpt-retry";
    let ckpt = "cua-ckpt-retry-snap";
    let dir = prepare_protected_vm(name);
    fake_lume::own(name);

    let mut st = FakeLume {
        run_stays_stopped: 1,
        ..Default::default()
    };
    st.vms.insert(name.into(), mac_vm(name, "running"));
    let state = Arc::new(Mutex::new(st));
    let url = serve(state.clone()).await;
    let rt = fast_runtime(url, Duration::from_millis(600));

    std::fs::write(dir.join(netgw::CONFIG_FILE), "{}").unwrap();
    let pid1 = netgw::start(fake_netgw(), &dir, Duration::from_secs(5))
        .await
        .unwrap();

    rt.checkpoint(name, ckpt).await.unwrap();

    let pid_final = read_pid(&dir).expect("final gateway pid");
    assert_ne!(pid1, pid_final);
    assert_exited(pid1).await;
    assert!(netgw::gateway_running(&dir));
    let run_calls = state
        .lock()
        .unwrap()
        .calls
        .iter()
        .filter(|(m, p, _)| m == "POST" && p == &format!("/lume/vms/{name}/run"))
        .count();
    assert_eq!(run_calls, 2, "expected one retry after lock race");

    rt.stop(name).await.unwrap();
    assert_exited(pid_final).await;
}

#[tokio::test]
async fn checkpoint_fails_and_cleans_up_when_source_never_resumes() {
    let name = "cua-ckpt-stuck";
    let ckpt = "cua-ckpt-stuck-snap";
    let dir = prepare_protected_vm(name);
    fake_lume::own(name);

    let mut st = FakeLume {
        run_stays_stopped: 10,
        ..Default::default()
    };
    st.vms.insert(name.into(), mac_vm(name, "running"));
    let state = Arc::new(Mutex::new(st));
    let url = serve(state.clone()).await;
    let rt = fast_runtime(url, Duration::from_millis(400));

    std::fs::write(dir.join(netgw::CONFIG_FILE), "{}").unwrap();
    let pid1 = netgw::start(fake_netgw(), &dir, Duration::from_secs(5))
        .await
        .unwrap();

    let err = rt.checkpoint(name, ckpt).await.unwrap_err();
    assert!(
        err.to_string().contains("did not resume"),
        "unexpected error: {err}"
    );
    assert_exited(pid1).await;
    assert!(!netgw::gateway_running(&dir));
    assert!(!dir.join("gateway.json").exists());
    let st = state.lock().unwrap();
    assert_eq!(st.vms[name]["status"], "stopped");
    assert!(
        !st.vms.contains_key(ckpt),
        "unrecorded checkpoint clone must be deleted on resume failure"
    );
}

#[tokio::test]
async fn suspend_delete_and_capacity_refused_resume_do_not_leak_gateways() {
    let name = "cua-ckpt-lifecycle";
    let dir = prepare_protected_vm(name);
    fake_lume::own(name);

    let mut st = FakeLume::default();
    st.vms.insert(name.into(), mac_vm(name, "running"));
    st.vms
        .insert("other-a".into(), mac_vm("other-a", "running"));
    st.vms
        .insert("other-b".into(), mac_vm("other-b", "running"));
    let state = Arc::new(Mutex::new(st));
    let url = serve(state.clone()).await;
    let rt = fast_runtime(url, Duration::from_secs(5));

    // Suspend stops the gateway.
    std::fs::write(dir.join(netgw::CONFIG_FILE), "{}").unwrap();
    let pid1 = netgw::start(fake_netgw(), &dir, Duration::from_secs(5))
        .await
        .unwrap();
    rt.suspend(name).await.unwrap();
    assert_exited(pid1).await;
    assert!(!netgw::gateway_running(&dir));

    // Capacity-refused resume must not start a gateway at all.
    let err = rt.resume(name).await.unwrap_err();
    assert!(matches!(err, VmmError::HostCapacity(_)), "{err:?}");
    assert!(!netgw::gateway_running(&dir));
    assert!(!dir.join(netgw::PID_FILE).exists());

    // Delete stops a gateway before removing the VM directory.
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(netgw::CONFIG_FILE), "{}").unwrap();
    let pid2 = netgw::start(fake_netgw(), &dir, Duration::from_secs(5))
        .await
        .unwrap();
    rt.delete(name).await.unwrap();
    assert_exited(pid2).await;
    assert!(!dir.exists());
}
