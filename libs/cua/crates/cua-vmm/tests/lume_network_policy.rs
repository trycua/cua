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

use cua_vmm::egress::EgressPolicy;
use cua_vmm::lume::{LumeConfig, LumeRuntime};
use cua_vmm::network::{Applied, EgressVia, NetworkPreset, NetworkSettings};
use cua_vmm::{ImageSource, Runtime, StartSpec, VmmError};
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
        fake_lume::own(&name);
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

    /// A start of this VM as it is, with the default (`internet`) network.
    fn spec(&self) -> StartSpec {
        StartSpec::new(&self.name, ImageSource::Existing)
    }

    /// [`Self::boot`], by a start.
    async fn start(&self, spec: &StartSpec) -> Option<Option<String>> {
        if let Err(e) = self.rt.start(spec).await {
            assert!(self.os == "linux" && self.booted().is_some(), "{e}");
        }
        self.booted()
    }

    /// A start is refused, and changes neither Lume's state nor the record.
    async fn assert_start_refused(&self, what: &str) {
        let what = format!("{} {what}", self.os);
        let before = std::fs::read(self.record()).ok();
        let ports = std::fs::read(self.dir.join("ports.json")).ok();
        let e = self.rt.start(&self.spec()).await.unwrap_err().to_string();
        assert!(e.contains("network.json"), "{what}: {e}");
        assert!(e.contains("cua network set"), "{what}: {e}");
        assert_eq!(self.booted(), None, "{what}: it booted");
        assert_eq!(self.changes(), [""; 0], "{what}");
        assert_eq!(std::fs::read(self.record()).ok(), before, "{what}");
        assert_eq!(
            std::fs::read(self.dir.join("ports.json")).ok(),
            ports,
            "{what}"
        );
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
        for data in ["", INVALID[0].1, INVALID[1].1, INVALID[2].1, INVALID[3].1] {
            std::fs::write(vm.record(), data).unwrap();
            let e = vm
                .rt
                .checkpoint(&vm.name, "cua-net-copy")
                .await
                .unwrap_err();
            assert!(e.to_string().contains("network.json"), "{data}: {e}");
            assert_eq!(vm.changes(), [""; 0], "{os} {data}");
        }
    }
}

/// Records that parse but that no Cua would enforce as written.
const INVALID: [(&str, &str); 4] = [
    (
        "localhost without ports",
        r#"{"preset":"localhost","custom_base":"internet"}"#,
    ),
    (
        "a bad CIDR",
        r#"{"preset":"custom","custom_base":"internet","custom":{"deny":["10.0.0.0/99"]}}"#,
    ),
    (
        "unprotected with a deny list",
        r#"{"preset":"unprotected","custom_base":"internet","custom":{"deny":["10.0.0.0/8"]}}"#,
    ),
    (
        "unprotected with an exit",
        r#"{"preset":"unprotected","custom_base":"internet","via":"this-computer"}"#,
    ),
];

#[tokio::test]
async fn a_start_does_not_replace_a_damaged_or_lost_network_record() {
    for os in GUESTS {
        let vm = Vm::new(os, "start-damaged", "stopped").await;
        for (what, data) in [
            ("empty", ""),
            ("truncated", "{\n  \"preset\": \"no"),
            (
                "an unknown field",
                r#"{"preset":"internet","custom_base":"internet","tls_only":true}"#,
            ),
        ]
        .into_iter()
        .chain(INVALID)
        {
            std::fs::write(vm.record(), data).unwrap();
            vm.assert_start_refused(what).await;
        }
        std::fs::remove_file(vm.record()).unwrap();
        // Lost: it ran behind a gateway before.
        for trace in ["gateway.json", "netgw.json", "tree.json"] {
            std::fs::write(vm.dir.join(trace), "{}").unwrap();
            vm.assert_start_refused(trace).await;
            // Also when its ports are lost too.
            let ports = std::fs::read(vm.dir.join("ports.json")).unwrap();
            std::fs::remove_file(vm.dir.join("ports.json")).unwrap();
            vm.assert_start_refused(trace).await;
            std::fs::write(vm.dir.join("ports.json"), ports).unwrap();
            std::fs::remove_file(vm.dir.join(trace)).unwrap();
        }
        std::fs::write(vm.dir.join("ports.json"), "[32").unwrap();
        vm.assert_start_refused("damaged ports").await;
    }
}

#[tokio::test]
async fn a_start_of_a_running_vm_leaves_its_network_records() {
    for os in GUESTS {
        let vm = Vm::new(os, "start-running", "running").await;
        let gateway = r#"{"network":"gateway:/x/net.sock","ports":{"22":40022,"3211":43211}}"#;
        std::fs::write(vm.dir.join("gateway.json"), gateway).unwrap();
        let none = serde_json::to_string(&NetworkSettings::none()).unwrap();
        let mut open = vm.spec();
        open.network = Some(NetworkSettings::preset(NetworkPreset::Unprotected));
        for spec in [vm.spec(), open] {
            for data in [none.as_str(), ""] {
                std::fs::write(vm.record(), data).unwrap();
                vm.rt.start(&spec).await.unwrap();
                assert_eq!(std::fs::read_to_string(vm.record()).unwrap(), data);
                assert_eq!(
                    std::fs::read_to_string(vm.dir.join("gateway.json")).unwrap(),
                    gateway
                );
                assert_eq!(vm.changes(), [""; 0], "{os}");
            }
        }

        // Without any record, the start leaves none that reads as unprotected.
        let vm = Vm::new(os, "start-unknown", "running").await;
        std::fs::remove_file(vm.dir.join("ports.json")).unwrap();
        vm.rt.start(&vm.spec()).await.unwrap();
        assert!(!vm.dir.join("ports.json").exists());
        assert!(!vm.record().exists());
    }
}

#[tokio::test]
async fn a_network_set_on_a_stopped_vm_wins_over_a_later_start() {
    for os in GUESTS {
        let vm = Vm::new(os, "start-set", "stopped").await;
        vm.rt
            .set_network(&vm.name, &NetworkSettings::none())
            .await
            .unwrap();
        let mut spec = vm.spec();
        spec.ports = vec![3211, 8080];
        let network = vm.start(&spec).await.expect("booted").expect("a gateway");
        assert!(network.starts_with("gateway:"), "{os}: {network}");
        assert_eq!(vm.preset(), NetworkPreset::None, "{os}");
        // The start's ports are the ones published.
        let ports = std::fs::read(vm.dir.join("ports.json")).unwrap();
        assert_eq!(
            serde_json::from_slice::<Vec<u16>>(&ports).unwrap(),
            [3211, 8080]
        );
        vm.rt.delete(&vm.name).await.unwrap();
    }
}

/// With no record, a VM an earlier Cua left unprotected stays so, and one
/// never started (a fork) takes the start's network.
#[tokio::test]
async fn a_start_records_the_network_of_a_vm_that_has_none() {
    for os in GUESTS {
        let vm = Vm::new(os, "start-earlier", "stopped").await;
        assert_eq!(vm.start(&vm.spec()).await, Some(None), "{os}");
        assert_eq!(vm.preset(), NetworkPreset::Unprotected);

        let vm = Vm::new(os, "start-fork", "stopped").await;
        std::fs::remove_file(vm.dir.join("ports.json")).unwrap();
        let mut spec = vm.spec();
        spec.network = Some(NetworkSettings::none());
        let network = vm.start(&spec).await.expect("booted").expect("a gateway");
        assert!(network.starts_with("gateway:"), "{os}: {network}");
        assert_eq!(vm.preset(), NetworkPreset::None);
        vm.rt.delete(&vm.name).await.unwrap();
    }
}

/// Rules or an exit beside "no protection" would be dropped: refused.
#[tokio::test]
async fn no_protection_takes_no_rules_and_no_exit() {
    let open = NetworkSettings::preset(NetworkPreset::Unprotected);
    let contradictory = [
        NetworkSettings {
            custom: EgressPolicy {
                deny: vec!["10.0.0.0/8".into()],
                ..Default::default()
            },
            ..open.clone()
        },
        NetworkSettings {
            via: Some(EgressVia::ThisMachine),
            ..open.clone()
        },
    ];
    for os in GUESTS {
        let vm = Vm::new(os, "contradictory", "stopped").await;
        for settings in &contradictory {
            let none = serde_json::to_vec(&NetworkSettings::none()).unwrap();
            std::fs::write(vm.record(), &none).unwrap();
            let e = vm.rt.set_network(&vm.name, settings).await.unwrap_err();
            assert!(matches!(e, VmmError::Invalid(_)), "{e}");
            assert_eq!(std::fs::read(vm.record()).unwrap(), none);

            // Nor does a new VM, or one never started, take them.
            let mut spec = StartSpec::new(
                "cua-net-contradictory-new",
                ImageSource::Oci {
                    reference: "ghcr.io/example/macos:latest".into(),
                },
            );
            spec.network = Some(settings.clone());
            let e = vm.rt.start(&spec).await.unwrap_err();
            assert!(matches!(e, VmmError::Invalid(_)), "{e}");
            std::fs::remove_file(vm.record()).unwrap();
            let _ = std::fs::remove_file(vm.dir.join("ports.json"));
            spec = vm.spec();
            spec.network = Some(settings.clone());
            let e = vm.rt.start(&spec).await.unwrap_err();
            assert!(matches!(e, VmmError::Invalid(_)), "{e}");
            assert!(!vm.record().exists());
        }
        assert_eq!(vm.changes(), [""; 0], "{os}");

        // Choosing it drops what a gateway left running.
        std::fs::write(vm.dir.join("gateway.json"), "{}").unwrap();
        std::fs::write(vm.dir.join("netgw.pid"), "").unwrap();
        vm.rt.set_network(&vm.name, &open).await.unwrap();
        assert_eq!(vm.preset(), NetworkPreset::Unprotected);
        assert!(!vm.dir.join("gateway.json").exists());
        assert!(!vm.dir.join("netgw.pid").exists());
    }
}

#[tokio::test]
async fn setting_a_network_needs_a_vm_name() {
    let vm = Vm::new("macOS", "names", "stopped").await;
    for name in ["../escape", "", "a/b", "owned", "XDG", "tmp"] {
        let e = vm
            .rt
            .set_network(name, &NetworkSettings::internet())
            .await
            .unwrap_err();
        assert!(matches!(e, VmmError::Invalid(_)), "{name}: {e}");
    }
    assert!(vm.state.lock().unwrap().calls.is_empty());
}

/// `runtime.lume_vnc = "disabled"` also holds for a Linux VM, which boots
/// through Lume's command line.
#[tokio::test]
async fn a_linux_vm_gets_no_vnc_server_when_it_is_turned_off() {
    let vm = Vm::new("linux", "vnc", "stopped").await;
    let home = temp_home().join(".cua");
    std::fs::create_dir_all(&home).unwrap();
    let config = "[runtime]\nlume_vnc = \"disabled\"\n";
    std::fs::write(home.join("config.toml"), config).unwrap();
    vm.boot().await.expect("booted");
    let args = fake_bins().join(format!("{}.args", vm.name));
    let args = std::fs::read_to_string(args).unwrap();
    assert!(args.contains("--vnc disabled"), "{args}");
}
