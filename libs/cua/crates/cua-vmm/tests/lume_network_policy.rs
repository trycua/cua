//! A Lume VM, macOS or Linux, boots again only with the network recorded for
//! it (`network.json`). A damaged, unreadable or missing record refuses the
//! boot; it never means the open network. Hermetic: a fake `lume serve`, a
//! fake `lume` for the Linux guests and a fake `cua-netgw`.

#![cfg(all(feature = "lume", unix))]

#[allow(dead_code)]
#[path = "support/fake_lume.rs"]
mod fake_lume;

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use cua_vmm::lume::{LumeConfig, LumeRuntime};
use cua_vmm::network::{Applied, NetworkPreset, NetworkSettings};
use cua_vmm::{Runtime, VmmError};
use fake_lume::{FakeLume, serve, temp_home};
use serde_json::json;

const GUESTS: [&str; 2] = ["macOS", "linux"];

/// Installs the fake `cua-netgw` and the fake `lume` (which records its
/// arguments in `<vm>.args`) once, before any runtime looks for them.
fn fake_bins() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = temp_home().join("bin");
        std::fs::create_dir_all(&dir).unwrap();
        let install = |name: &str, script: String| {
            let bin = dir.join(name);
            std::fs::write(&bin, script).unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            bin
        };
        let netgw = install(
            "cua-netgw",
            "#!/bin/sh\n\
             trap 'rm -f netgw.pid; exit 0' TERM INT\n\
             echo $$ > netgw.pid.tmp\n\
             mv netgw.pid.tmp netgw.pid\n\
             i=0\n\
             while [ \"$i\" -lt 200 ]; do i=$((i + 1)); sleep 0.05; done\n"
                .into(),
        );
        let lume = install(
            "lume",
            format!(
                "#!/bin/sh\n[ \"$1\" = run ] && echo \"$@\" > '{}'/\"$2\".args\nexit 0\n",
                dir.display()
            ),
        );
        // SAFETY: set once, first thing in every test, before a runtime
        // reads them.
        unsafe {
            std::env::set_var("CUA_NETGW", &netgw);
            std::env::set_var("CUA_RUNTIME_VM", "system");
            std::env::set_var("CUA_RUNTIME_VM_PATH", &lume);
        }
        dir
    })
}

struct Vm {
    name: String,
    os: &'static str,
    dir: PathBuf,
    rt: LumeRuntime,
    state: Arc<Mutex<FakeLume>>,
}

impl Vm {
    /// A VM an earlier start left in `status`, with no network record yet.
    async fn new(os: &'static str, name: &str, status: &str) -> Vm {
        fake_bins();
        let name = format!("cua-net-{name}-{}", os.to_ascii_lowercase());
        let root = temp_home().join("lume-root");
        let dir = root.join(&name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ports.json"), "[3211]").unwrap();
        if os == "linux" {
            std::fs::write(dir.join("disk.img"), "disk").unwrap();
        }
        let mut st = FakeLume::default();
        st.vms.insert(
            name.clone(),
            json!({
                "name": name, "os": os, "cpuCount": 4, "memorySize": 4u64 << 30,
                "diskSize": { "allocated": 1u64 << 30, "total": 50u64 << 30 },
                "display": "1024x768", "status": status,
                "macAddress": "72:89:97:e4:61:a8",
                "ipAddress": if status == "running" { json!("192.0.2.10") } else { json!(null) },
            }),
        );
        let state = Arc::new(Mutex::new(st));
        let rt = LumeRuntime::new(LumeConfig {
            channel: cua_home::channel::CuaChannel::Stable,
            url: serve(state.clone()).await,
            spawn_serve: false,
            allow_install: false,
            root,
            ip_timeout: Duration::from_millis(400),
            pull_timeout: Duration::from_secs(5),
            leases_path: temp_home().join("no-leases").display().to_string(),
        });
        Vm {
            name,
            os,
            dir,
            rt,
            state,
        }
    }

    fn record(&self) -> PathBuf {
        self.dir.join("network.json")
    }

    fn preset(&self) -> NetworkPreset {
        let data = std::fs::read(self.record()).unwrap();
        serde_json::from_slice::<NetworkSettings>(&data)
            .unwrap()
            .preset
    }

    /// Every request that was not a read.
    fn changes(&self) -> Vec<String> {
        let st = self.state.lock().unwrap();
        st.calls
            .iter()
            .filter(|(m, _, _)| m != "GET")
            .map(|(m, p, _)| format!("{m} {p}"))
            .collect()
    }

    /// The network of the last boot asked of Lume (`Some(None)`: Apple's
    /// NAT), or `None` when none was asked.
    fn booted(&self) -> Option<Option<String>> {
        if self.os == "linux" {
            let args = fake_bins().join(format!("{}.args", self.name));
            let args = std::fs::read_to_string(args).ok()?;
            let mut words = args.split_whitespace().skip_while(|w| *w != "--network");
            return Some(words.nth(1).map(str::to_string));
        }
        let run = format!("/lume/vms/{}/run", self.name);
        let st = self.state.lock().unwrap();
        let (_, _, body) = st.calls.iter().rfind(|(_, p, _)| *p == run)?;
        Some(body["network"].as_str().map(str::to_string))
    }

    /// Resumes; the fake CLI brings no Linux guest up, so only a refusal
    /// before the boot is an error here.
    async fn boot(&self) -> Option<Option<String>> {
        if let Err(e) = self.rt.resume(&self.name).await {
            assert!(self.os == "linux" && self.booted().is_some(), "{e}");
        }
        self.booted()
    }

    async fn assert_refused(&self, what: &str) {
        let what = format!("{} {what}", self.os);
        let e = self.rt.resume(&self.name).await.unwrap_err().to_string();
        assert!(e.contains("network.json"), "{what}: {e}");
        assert!(e.contains("cua network set"), "{what}: {e}");
        assert_eq!(self.booted(), None, "{what}: it booted");
        assert!(!self.dir.join("gateway.json").exists(), "{what}");
    }
}

#[tokio::test]
async fn a_damaged_or_missing_network_record_refuses_the_boot() {
    for os in GUESTS {
        let vm = Vm::new(os, "damaged", "stopped").await;
        for (what, data) in [
            ("empty", ""),
            ("truncated", "{\n  \"preset\": \"inte"),
            ("malformed", "not json"),
            (
                "an unknown preset",
                r#"{"preset":"office","custom_base":"internet"}"#,
            ),
        ] {
            std::fs::write(vm.record(), data).unwrap();
            vm.assert_refused(what).await;
            assert_eq!(std::fs::read_to_string(vm.record()).unwrap(), data);
        }
        std::fs::remove_file(vm.record()).unwrap();
        std::fs::create_dir(vm.record()).unwrap();
        vm.assert_refused("unreadable").await;
        std::fs::remove_dir(vm.record()).unwrap();
        // It ran behind a gateway before: a missing record is a lost one.
        std::fs::write(vm.dir.join("netgw.json"), "{}").unwrap();
        vm.assert_refused("missing").await;
        assert!(!vm.record().exists());
    }
}

#[tokio::test]
async fn a_recorded_network_is_the_one_a_vm_boots_with() {
    for os in GUESTS {
        let vm = Vm::new(os, "protected", "stopped").await;
        let settings = serde_json::to_vec(&NetworkSettings::none()).unwrap();
        std::fs::write(vm.record(), &settings).unwrap();
        let network = vm.boot().await.expect("booted").expect("a gateway");
        assert!(network.starts_with("gateway:"), "{os}: {network}");
        assert_eq!(std::fs::read(vm.record()).unwrap(), settings);
        vm.rt.delete(&vm.name).await.unwrap();

        let vm = Vm::new(os, "open", "stopped").await;
        let open = NetworkSettings::preset(NetworkPreset::Unprotected);
        std::fs::write(vm.record(), serde_json::to_vec(&open).unwrap()).unwrap();
        assert_eq!(vm.boot().await, Some(None), "{os}");
    }
}

/// An earlier Cua recorded nothing for an unprotected VM. It still boots, and
/// is recorded from then on.
#[tokio::test]
async fn a_vm_left_unprotected_by_an_earlier_cua_boots_and_is_recorded() {
    for os in GUESTS {
        let vm = Vm::new(os, "earlier", "stopped").await;
        assert_eq!(vm.boot().await, Some(None), "{os}");
        assert_eq!(vm.preset(), NetworkPreset::Unprotected);
    }
}

#[tokio::test]
async fn setting_the_network_of_a_stopped_vm_repairs_its_record() {
    for os in GUESTS {
        let vm = Vm::new(os, "repair", "stopped").await;
        std::fs::write(vm.record(), "").unwrap();
        vm.assert_refused("empty").await;
        let applied = vm
            .rt
            .set_network(&vm.name, &NetworkSettings::internet())
            .await
            .unwrap();
        assert_eq!(applied, Applied::NextStart);
        let network = vm.boot().await.expect("booted").expect("a gateway");
        assert!(network.starts_with("gateway:"), "{os}: {network}");
        vm.rt.delete(&vm.name).await.unwrap();

        // A running VM keeps the network it was booted with.
        let vm = Vm::new(os, "repair-running", "running").await;
        let e = vm
            .rt
            .set_network(&vm.name, &NetworkSettings::internet())
            .await
            .unwrap_err();
        assert!(matches!(e, VmmError::Invalid(_)), "{e}");
        assert!(!vm.record().exists());
    }
}

/// A checkpoint stops a running VM to copy it: refused first when the VM
/// could not boot again.
#[tokio::test]
async fn a_checkpoint_does_not_stop_a_vm_that_could_not_boot_again() {
    for os in GUESTS {
        let vm = Vm::new(os, "checkpoint", "running").await;
        std::fs::write(vm.record(), "").unwrap();
        let e = vm
            .rt
            .checkpoint(&vm.name, "cua-net-copy")
            .await
            .unwrap_err();
        assert!(e.to_string().contains("network.json"), "{e}");
        assert_eq!(vm.changes(), [""; 0], "{os}");
    }
}
