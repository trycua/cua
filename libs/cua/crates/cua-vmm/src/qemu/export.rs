//! A QEMU checkpoint as files, and a copied one made a checkpoint here
//! (snapshot sync between the hosts of a pool).
//!
//! **Export.** A checkpoint is its state entry plus every file the state
//! names: the memory snapshot directory (`state.mig`, the guest token, UEFI
//! variables, the SSH key, a RAM file), the disk layer and its whole qcow2
//! backing chain, and the UEFI code. Which files those are is read from
//! the state itself (every absolute path in it that exists), so a field a
//! later format adds (a RAM file next to the stream) is exported without
//! changing this module.
//!
//! **Import.** The copied files are laid out under
//! `<root>/_imported/<manifest digest>/` (by the caller, as hard links to
//! its verified copies), the disk layers are pointed at their backing
//! files' copies (`qemu-img rebase -u`, metadata only), and the state is
//! saved under the checkpoint's name. Forks of it then work as forks of a
//! local checkpoint. Every file the state names (disks, ISOs, firmware, memory,
//! SSH key) must be one of the copies, only its own layers are rebased, and it
//! brings no QEMU arguments. An `_imported` directory no state names any more is
//! removed with unused layers.
//!
//! **Containment.** Only disks in cua's own directories are exported: a
//! chain that reaches any other file (a base the user booted with
//! `disk:<path>` from elsewhere) is refused, and so is one with a file that
//! refers to data outside it. Chains are read in [`crate::disk_image`],
//! before `qemu-img` opens any of their files.
//!
//! **ABI.** A checkpoint restores only under the accelerator and guest
//! architecture it was taken with: `qemu/<accel>/<arch>` (`qemu/hvf/aarch64`
//! on an Apple silicon Mac, `qemu/kvm/aarch64` on an arm64 Linux host).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{EntryKind, Firmware, QemuRuntime, QemuState, img, validate_name};
use crate::disk_image::{self, AdmittedDisk};
use crate::error::{Result, VmmError};
use crate::host;
use crate::runtime::{CheckpointExport, ExportFile};
use crate::types::Arch;

/// Where copied checkpoints' files live under the QEMU root.
pub(crate) const IMPORTED: &str = "_imported";
/// An import directory younger than this is never collected (its state may
/// not be saved yet).
const IMPORT_GRACE: Duration = Duration::from_secs(600);

fn arch_word(a: Arch) -> &'static str {
    match a {
        Arch::Aarch64 => "aarch64",
        Arch::X86_64 => "x86_64",
    }
}

/// The ABI of a checkpoint taken under `accel` for an `arch` guest.
pub fn abi(accel: &str, arch: Arch) -> String {
    format!("qemu/{accel}/{}", arch_word(arch))
}

/// Every string in `v` that is an absolute path to something that exists.
fn paths_in(v: &serde_json::Value, out: &mut BTreeSet<PathBuf>) {
    match v {
        serde_json::Value::String(s) => {
            let p = Path::new(s);
            if p.is_absolute() && p.exists() {
                out.insert(p.to_path_buf());
            }
        }
        serde_json::Value::Array(a) => a.iter().for_each(|x| paths_in(x, out)),
        serde_json::Value::Object(o) => o.values().for_each(|x| paths_in(x, out)),
        _ => {}
    }
}

/// Whether `p` starts with the qcow2 magic.
pub(super) fn is_qcow2(p: &Path) -> bool {
    use std::io::Read as _;
    let mut m = [0u8; 4];
    std::fs::File::open(p)
        .and_then(|mut f| f.read_exact(&mut m))
        .is_ok()
        && m == *b"QFI\xfb"
}

fn tpm_not_copied(name: &str) -> VmmError {
    VmmError::invalid(format!(
        "checkpoint '{name}' holds TPM state, which is not copied between hosts"
    ))
}

impl QemuRuntime {
    /// The checkpoint ABIs this host restores: the native accelerator for
    /// the host's own architecture, when memory restores work here.
    pub fn restorable_abis(&self) -> Vec<String> {
        if !self.restores_memory() {
            return vec![];
        }
        let arch = Arch::host();
        match host::qemu_accel(host::HostOs::current(), arch, &host::kvm_usable()) {
            Ok(accel) if accel != "tcg" => vec![abi(accel, arch)],
            _ => vec![],
        }
    }

    /// Where the files of a copied checkpoint of `digest` go.
    pub fn imported_dir(&self, digest: &str) -> PathBuf {
        self.cfg.root.join(IMPORTED).join(digest)
    }

    pub(crate) async fn export(&self, name: &str) -> Result<CheckpointExport> {
        let st = self.load(name)?;
        if st.kind != EntryKind::Checkpoint {
            return Err(VmmError::invalid(format!(
                "'{name}' is not a checkpoint (only checkpoints are copied to other hosts)"
            )));
        }
        if st.tpm {
            return Err(tpm_not_copied(name));
        }
        let state = serde_json::to_value(&st)?;
        let mut named = BTreeSet::new();
        paths_in(&state, &mut named);
        let entry = self.dir(name);
        let mut files: Vec<ExportFile> = Vec::new();
        let mut seen = BTreeSet::new();
        let mut dirs = Vec::new();
        for p in &named {
            if p.is_dir() {
                dirs.push(p.clone());
                let mut inside: Vec<PathBuf> =
                    std::fs::read_dir(p)?.flatten().map(|e| e.path()).collect();
                inside.sort();
                for f in inside {
                    let base = f.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    // The entry's own state (written again on import) and
                    // temporaries are not part of it.
                    if (*p == entry && base == "state.json")
                        || base.ends_with(".tmp")
                        || base.starts_with('.')
                    {
                        continue;
                    }
                    if f.is_dir() {
                        return Err(VmmError::invalid(format!(
                            "checkpoint '{name}' has a directory {} inside {}; it cannot be copied",
                            f.display(),
                            p.display()
                        )));
                    }
                    if seen.insert(f.clone()) {
                        files.push(ExportFile {
                            path: f,
                            dir: Some(p.clone()),
                            qcow2_backing: None,
                        });
                    }
                }
            } else if p.is_file() && seen.insert(p.clone()) {
                files.push(ExportFile {
                    path: p.clone(),
                    dir: None,
                    qcow2_backing: None,
                });
            }
        }
        // Disk layers: their whole backing chain, each linked to its
        // backing file.
        let own = [
            self.cfg.root.clone(),
            crate::host::cua_home().join("images"),
        ];
        let mut i = 0;
        while i < files.len() {
            let f = files[i].path.clone();
            i += 1;
            if !is_qcow2(&f) {
                continue;
            }
            let chain = self.disk_chain(&f, Some(&own))?;
            let mut top = f;
            for disk in &chain[1..] {
                let below = disk.path().to_path_buf();
                if let Some(e) = files.iter_mut().find(|e| e.path == top) {
                    e.qcow2_backing = Some(below.clone());
                }
                top = below.clone();
                if seen.insert(below.clone()) {
                    files.push(ExportFile {
                        path: below,
                        dir: None,
                        qcow2_backing: None,
                    });
                }
            }
        }
        Ok(CheckpointExport {
            state,
            files,
            dirs,
            abi: abi(&st.accel, st.arch),
        })
    }

    pub(crate) async fn import(
        &self,
        name: &str,
        state: serde_json::Value,
        rebase: Vec<(PathBuf, PathBuf)>,
    ) -> Result<()> {
        validate_name(name)?;
        let _owner = self.own(name).await;
        let _g = self.lock.lock().await;
        // Until its state is saved, nothing says the copied files are used.
        let _hold = self.hold_goldens().await?;
        if self.state_path(name).exists() {
            return Err(VmmError::AlreadyExists(name.to_string()));
        }
        let has_tpm = state["tpm"] == true;
        let mut st: QemuState = serde_json::from_value(state)?;
        if st.kind != EntryKind::Checkpoint {
            return Err(VmmError::invalid("only checkpoints are imported"));
        }
        if has_tpm {
            return Err(tpm_not_copied(name));
        }
        let here = self.restorable_abis();
        let theirs = abi(&st.accel, st.arch);
        if !here.contains(&theirs) {
            return Err(VmmError::invalid(format!(
                "checkpoint '{name}' is {theirs}; this host restores {}",
                if here.is_empty() {
                    "no QEMU checkpoints".to_string()
                } else {
                    here.join(", ")
                }
            )));
        }
        let own = self.imported_owner(&st.disk)?;
        self.rebase_imported(&own, rebase).await?;
        self.check_imported(&mut st)?;
        st.name = name.to_string();
        st.set_process(None);
        st.qmp_port = None;
        st.qmp_socket = None;
        st.vnc_password = None;
        st.vnc_display = None;
        st.ports.clear();
        st.paused = false;
        st.restore_from = None;
        st.last_start = None;
        // The run and the create it was taken from are the other host's: here
        // the same numbers, paths and ids are another VM's.
        st.netns = false;
        st.pasta_pid = None;
        st.gateway_control = None;
        st.ram_file = None;
        st.create_id = None;
        if let Some(m) = &mut st.memory {
            // Every fork of it reads this memory, and it is no golden
            // snapshot of this host's.
            m.golden = false;
            m.one_shot = false;
        }
        self.save(&st)
    }

    /// The directory of the copied checkpoint `p` is a file of.
    fn imported_owner(&self, p: &Path) -> Result<PathBuf> {
        let root = std::fs::canonicalize(self.cfg.root.join(IMPORTED));
        std::fs::canonicalize(p)
            .ok()
            .zip(root.ok())
            .and_then(|(p, root)| disk_image::own_dir(&p, &root))
            .ok_or_else(|| {
                VmmError::Refused(format!(
                    "the copied checkpoint is refused: it uses {}, which is not one of its files",
                    p.display()
                ))
            })
    }

    /// Checks that `p` is a file of the copied checkpoint in `own`.
    fn check_own(&self, own: &Path, p: &Path) -> Result<()> {
        if self.imported_owner(p)? == own {
            return Ok(());
        }
        Err(VmmError::Refused(format!(
            "the copied checkpoint is refused: {} belongs to another one",
            p.display()
        )))
    }

    /// Points each overlay of the copied checkpoint in `own` at its backing
    /// file's copy, the lowest ones first, so each backing file's own chain
    /// is final (and checked) before an overlay is put on it. Nothing is
    /// written unless every pair is the checkpoint's own.
    async fn rebase_imported(&self, own: &Path, rebase: Vec<(PathBuf, PathBuf)>) -> Result<()> {
        let mut pending = Vec::with_capacity(rebase.len());
        for (overlay, backing) in &rebase {
            self.check_own(own, overlay)?;
            self.check_own(own, backing)?;
            let overlay = std::fs::canonicalize(overlay)?;
            disk_image::check_rebasable(&overlay)?;
            pending.push((overlay, std::fs::canonicalize(backing)?));
        }
        while !pending.is_empty() {
            let next = pending
                .iter()
                .position(|(_, b)| !pending.iter().any(|(o, _)| o == b))
                .ok_or_else(|| {
                    VmmError::Refused(
                        "the copied checkpoint is refused: its disk layers form a loop".into(),
                    )
                })?;
            let (overlay, backing) = pending.swap_remove(next);
            let backing = self.admitted_disk(&backing)?;
            let o = overlay.display().to_string();
            let b = backing.path().display().to_string();
            let fmt = backing.format().as_str();
            host::run(
                img::qemu_img()?,
                &["rebase", "-u", "-f", "qcow2", "-b", &b, "-F", fmt, &o],
            )
            .await?;
        }
        Ok(())
    }

    /// Checks that every file a VM of copied checkpoint `st` would use (its
    /// drives with their whole chains, firmware, memory, SSH key) is one of
    /// the checkpoint's own files, and that it brings no QEMU arguments,
    /// which could name any other. An ISO or SSH key the other host no longer
    /// had is dropped.
    fn check_imported(&self, st: &mut QemuState) -> Result<()> {
        if !st.extra_args.is_empty() {
            return Err(VmmError::Refused(
                "the copied checkpoint is refused: it has QEMU arguments of its own".into(),
            ));
        }
        let own = self.imported_owner(&st.disk)?;
        for iso in [&mut st.install_iso, &mut st.seed_iso] {
            if iso.as_ref().is_some_and(|p| !p.exists()) {
                *iso = None;
            }
        }
        if st.ssh.as_ref().is_some_and(|s| !s.private_key.exists()) {
            st.ssh = None;
        }
        let isos: Vec<PathBuf> = st.install_iso.iter().chain(&st.seed_iso).cloned().collect();
        let mut disks = vec![st.disk.clone()];
        let mut files = isos.clone();
        if let Some(m) = &st.memory {
            // The directory may be the checkpoint's own one itself.
            if std::fs::canonicalize(&m.dir).ok().as_ref() != Some(&own) {
                files.push(m.dir.clone());
            }
            files.extend(m.ram_file.clone());
            files.push(m.state());
            disks.push(m.disk());
        }
        if let Some(ssh) = &st.ssh {
            files.push(ssh.private_key.clone());
            let public = PathBuf::from(format!("{}.pub", ssh.private_key.display()));
            if public.exists() {
                files.push(public);
            }
        }
        match &st.firmware {
            Firmware::Bios => {}
            Firmware::UefiBios { code } => files.push(code.clone()),
            Firmware::UefiPflash { code, vars, .. } => {
                files.push(code.clone());
                disks.push(vars.clone());
            }
        }
        for p in files.iter().chain(&disks) {
            self.check_own(&own, p)?;
        }
        for iso in &isos {
            AdmittedDisk::admit_iso(iso)?;
        }
        for d in &disks {
            self.disk_chain(d, Some(std::slice::from_ref(&own)))?;
        }
        self.check_drives(st)
    }

    /// Removes `_imported/<digest>` directories no state names any more:
    /// `states` are all there are, `used` every disk their chains lead to.
    pub(super) fn gc_imported(&self, states: &[QemuState], used: &BTreeSet<PathBuf>) {
        let root = self.cfg.root.join(IMPORTED);
        let Ok(rd) = std::fs::read_dir(&root) else {
            return;
        };
        let named: Vec<String> = states
            .iter()
            .filter_map(|s| serde_json::to_string(s).ok())
            .collect();
        for e in rd.flatten() {
            let p = e.path();
            let young = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_none_or(|age| age < IMPORT_GRACE);
            // As the states' JSON spells it (a Windows path is escaped).
            let needle = serde_json::json!(p.display().to_string()).to_string();
            let needle = needle.trim_matches('"');
            let real = super::golden::resolved(&p);
            let real_needle = serde_json::json!(real.display().to_string()).to_string();
            let real_needle = real_needle.trim_matches('"');
            if young
                || named
                    .iter()
                    .any(|s| s.contains(needle) || s.contains(real_needle))
                || used
                    .iter()
                    .any(|d| d.starts_with(&real) || d.starts_with(&p))
            {
                continue;
            }
            tracing::debug!(dir = %p.display(), "removing an unused imported checkpoint");
            let _ = std::fs::remove_dir_all(&p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abis_name_the_accelerator_and_arch() {
        assert_eq!(abi("hvf", Arch::Aarch64), "qemu/hvf/aarch64");
        assert_eq!(abi("kvm", Arch::X86_64), "qemu/kvm/x86_64");
    }

    #[test]
    fn only_existing_absolute_paths_are_files() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("x");
        std::fs::write(&f, b"1").unwrap();
        let v = serde_json::json!({
            "a": f,
            "b": "relative/path",
            "c": "/definitely/not/here",
            "d": ["hvf", {"e": dir.path()}],
        });
        let mut out = BTreeSet::new();
        paths_in(&v, &mut out);
        assert_eq!(out, BTreeSet::from([f.clone(), dir.path().to_path_buf()]));
        assert!(!is_qcow2(&f));
        std::fs::write(&f, b"QFI\xfb\0\0\0\x03").unwrap();
        assert!(is_qcow2(&f));
    }

    struct Ident;
    #[async_trait::async_trait]
    impl crate::runtime::GuestIdentity for Ident {
        async fn renew(
            &self,
            _: &crate::types::Endpoints,
            _: &str,
            _: &crate::types::ClaimIdentity,
            _: bool,
            _: std::time::Duration,
        ) -> Result<()> {
            Ok(())
        }
    }

    use crate::disk_image::testing::Qcow2;

    fn runtime(root: &Path) -> QemuRuntime {
        QemuRuntime::new(super::super::QemuConfig {
            root: root.to_path_buf(),
            ..Default::default()
        })
    }

    fn state(name: &str, disk: &Path, more: serde_json::Value) -> QemuState {
        let mut v = serde_json::json!({
            "name": name, "kind": "checkpoint", "arch": Arch::host(), "os": "linux",
            "disk": disk, "disk_format": "qcow2", "firmware": {"type": "bios"},
            "cpus": 1, "memory_mb": 512, "created_at": 0,
        });
        for (k, x) in more.as_object().unwrap() {
            v[k] = x.clone();
        }
        serde_json::from_value(v).unwrap()
    }

    /// Only chains inside cua's own directories are exported, however the
    /// outside file is named. (No `qemu-img`: the headers are read here.)
    #[tokio::test]
    async fn a_chain_that_leaves_the_state_root_is_not_exported() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp = std::fs::canonicalize(tmp.path()).unwrap();
        let r = runtime(&tmp.join("qemu"));
        let layers = r.layers_dir();
        std::fs::create_dir_all(&layers).unwrap();
        let outside = tmp.join("host-file");
        std::fs::write(&outside, b"the host's own").unwrap();
        let base = layers.join("base.qcow2");
        Qcow2::default().write(&base);
        let export = async |name: &str, disk: Qcow2| {
            let p = layers.join(format!("{name}.qcow2"));
            disk.write(&p);
            r.save(&state(name, &p, serde_json::json!({}))).unwrap();
            r.export(name).await
        };

        let ex = export("ok", Qcow2::overlay(base.display(), "qcow2"))
            .await
            .unwrap();
        let top = ex.files.iter().find(|f| f.path.ends_with("ok.qcow2"));
        assert_eq!(top.unwrap().qcow2_backing.as_ref(), Some(&base));
        assert!(ex.files.iter().any(|f| f.path == base));

        let up = format!("{}/../../host-file", layers.display());
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut refused = vec![
            ("abs", Qcow2::overlay(outside.display(), "raw")),
            ("dots", Qcow2::overlay(up, "raw")),
            ("rel", Qcow2::overlay("../../host-file", "raw")),
            ("json", Qcow2::overlay("json:{\"driver\":\"nbd\"}", "raw")),
            (
                "data",
                Qcow2 {
                    incompatible: 1 << 2,
                    ..Qcow2::overlay(base.display(), "qcow2")
                },
            ),
        ];
        #[cfg(unix)]
        {
            let link = layers.join("link.qcow2");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            refused.push(("link", Qcow2::overlay(link.display(), "raw")));
        }
        for (name, disk) in refused {
            let e = export(name, disk).await.unwrap_err();
            assert!(matches!(e, VmmError::Refused(_)), "{name}: {e}");
        }
    }

    /// A VM still runs and forks on a self-contained image from anywhere,
    /// but not on an image that brought a backing file of its own (one an
    /// older version pulled), and never with another format than recorded.
    #[test]
    fn a_vm_on_an_unsafe_base_does_not_launch() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp = std::fs::canonicalize(tmp.path()).unwrap();
        let r = runtime(&tmp.join("qemu"));
        std::fs::create_dir_all(r.dir("vm")).unwrap();
        let (base, disk) = (tmp.join("base.qcow2"), r.dir("vm").join("disk.qcow2"));
        Qcow2::default().write(&base);
        Qcow2::overlay(base.display(), "qcow2").write(&disk);
        let st = state("vm", &disk, serde_json::json!({}));
        r.check_drives(&st).unwrap();

        let raw = state("vm", &disk, serde_json::json!({"disk_format": "raw"}));
        assert!(matches!(r.check_drives(&raw), Err(VmmError::Refused(_))));

        Qcow2::overlay("/etc/hosts", "raw").write(&base);
        assert!(matches!(r.check_drives(&st), Err(VmmError::Refused(_))));
    }

    /// Nothing a copied checkpoint opens may be outside its own directory.
    #[tokio::test]
    async fn an_import_uses_only_its_own_files() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp = std::fs::canonicalize(tmp.path()).unwrap();
        let r = runtime(&tmp.join("qemu"));
        let (one, two) = (r.imported_dir("one"), r.imported_dir("two"));
        std::fs::create_dir_all(&one).unwrap();
        std::fs::create_dir_all(&two).unwrap();
        let outside = tmp.join("host-file");
        std::fs::write(&outside, b"the host's own").unwrap();
        let (base, top) = (one.join("base.qcow2"), one.join("top.qcow2"));
        Qcow2::default().write(&base);
        Qcow2::default().write(&two.join("base.qcow2"));
        Qcow2::overlay(base.display(), "qcow2").write(&top);

        let none = serde_json::json!({});
        r.check_imported(&mut state("ck", &top, none.clone()))
            .unwrap();
        // An ISO only the other host ever had is forgotten.
        let mut gone = state(
            "ck",
            &top,
            serde_json::json!({"install_iso": "/no/such.iso"}),
        );
        r.check_imported(&mut gone).unwrap();
        assert_eq!(gone.install_iso, None);

        for more in [
            serde_json::json!({"disk": outside, "disk_format": "raw"}),
            serde_json::json!({"disk": two.join("base.qcow2"), "seed_iso": base}),
            serde_json::json!({"install_iso": outside}),
            serde_json::json!({"firmware": {"type": "uefi_bios", "code": outside}}),
            serde_json::json!({"disk_format": "raw"}),
        ] {
            let e = r
                .check_imported(&mut state("ck", &top, more.clone()))
                .unwrap_err();
            assert!(matches!(e, VmmError::Refused(_)), "{more}: {e}");
        }
        // A layer whose backing file the manifest does not mention, into
        // the host or into another copy.
        for (backing, format) in [(outside.clone(), "raw"), (two.join("base.qcow2"), "qcow2")] {
            Qcow2::overlay(backing.display(), format).write(&top);
            let e = r
                .check_imported(&mut state("ck", &top, none.clone()))
                .unwrap_err();
            assert!(matches!(e, VmmError::Refused(_)), "{e}");
        }

        // Refused before `qemu-img` runs: backing files elsewhere, loops,
        // an overlay with an external data file.
        let data = one.join("data.qcow2");
        Qcow2 {
            incompatible: 1 << 2,
            ..Qcow2::default()
        }
        .write(&data);
        for rebase in [
            vec![(top.clone(), outside.clone())],
            vec![(outside.clone(), base.clone())],
            vec![(top.clone(), two.join("base.qcow2"))],
            vec![(top.clone(), base.clone()), (base.clone(), top.clone())],
            vec![(data.clone(), base.clone())],
        ] {
            let e = r.rebase_imported(&one, rebase.clone()).await.unwrap_err();
            assert!(matches!(e, VmmError::Refused(_)), "{rebase:?}: {e}");
        }
    }

    /// The memory, SSH key, ISOs and QEMU arguments a copied checkpoint
    /// brings are held to its own directory like its disks.
    #[test]
    fn an_import_brings_only_its_own_memory_key_and_no_arguments() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp = std::fs::canonicalize(tmp.path()).unwrap();
        let r = runtime(&tmp.join("qemu"));
        let (one, two) = (r.imported_dir("one"), r.imported_dir("two"));
        let out = tmp.join("elsewhere");
        for d in [&one.join("d0"), &two, &out] {
            std::fs::create_dir_all(d).unwrap();
            for f in ["mem.ram", "state.mig", "id_ed25519", "x.iso"] {
                std::fs::write(d.join(f), b"some bytes").unwrap();
            }
        }
        let (d0, top) = (one.join("d0"), one.join("top.qcow2"));
        Qcow2::default().write(&top);
        for d in [&d0, &two, &out] {
            Qcow2::default().write(&d.join("disk.qcow2"));
        }
        let check = |more: &serde_json::Value| {
            let mut st = state("ck", &top, more.clone());
            r.check_imported(&mut st).map(|()| st)
        };
        let memory = |key: &str, p: &Path| {
            let mut m = serde_json::json!({
                "dir": d0, "ram_file": d0.join("mem.ram"), "disk": top,
            });
            m[key] = serde_json::json!(p);
            serde_json::json!({ "memory": m })
        };
        let ssh = |p: &Path| serde_json::json!({"ssh": {"user": "cua", "private_key": p}});

        // Its own files, a snapshot directly in its directory included.
        std::fs::write(one.join("state.mig"), b"some bytes").unwrap();
        for more in [
            memory("dir", &d0),
            memory("dir", &one),
            memory("state_file", &d0.join("state.mig")),
            ssh(&d0.join("id_ed25519")),
            serde_json::json!({"install_iso": d0.join("x.iso"), "seed_iso": d0.join("x.iso")}),
        ] {
            check(&more).unwrap_or_else(|e| panic!("{more}: {e}"));
        }
        // A key only the other host ever had is forgotten.
        assert_eq!(check(&ssh(Path::new("/no/such/key"))).unwrap().ssh, None);

        let mut refused = vec![
            serde_json::json!({"extra_args": ["-drive", "file=/etc/hosts,format=raw"]}),
            // An ISO that is a disk with a format of its own, or no file.
            serde_json::json!({"install_iso": top}),
            serde_json::json!({"seed_iso": d0}),
            // No memory stream at all.
            memory("state_file", &d0.join("missing")),
        ];
        // The host's files, another copy's, and the directory of all copies.
        for d in [&out, &two] {
            refused.extend([
                memory("dir", d),
                memory("ram_file", &d.join("mem.ram")),
                memory("state_file", &d.join("state.mig")),
                memory("disk", &d.join("disk.qcow2")),
                ssh(&d.join("id_ed25519")),
                serde_json::json!({"seed_iso": d.join("x.iso")}),
            ]);
        }
        refused.push(memory("dir", one.parent().unwrap()));
        refused.push(memory(
            "ram_file",
            &d0.join("../../../../elsewhere/mem.ram"),
        ));
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let dir = one.join("linked");
            std::fs::create_dir(&dir).unwrap();
            for f in ["mem.ram", "state.mig", "id_ed25519"] {
                symlink(out.join(f), dir.join(f)).unwrap();
            }
            refused.extend([
                memory("dir", &dir),
                memory("ram_file", &dir.join("mem.ram")),
                ssh(&dir.join("id_ed25519")),
            ]);
            // Its own key, with a public one that is not.
            let key = one.join("key");
            std::fs::write(&key, b"some bytes").unwrap();
            symlink(out.join("id_ed25519"), one.join("key.pub")).unwrap();
            refused.push(ssh(&key));
        }
        for more in refused {
            let e = check(&more).expect_err(&more.to_string());
            assert!(matches!(e, VmmError::Refused(_)), "{more}: {e}");
        }
    }

    /// An import never writes to the layers of another copied checkpoint,
    /// nor to its own when any pair is not its own. (No `qemu-img`: refused
    /// before it would run.)
    #[tokio::test]
    async fn an_import_never_rebases_another_checkpoints_layers() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp = std::fs::canonicalize(tmp.path()).unwrap();
        let r = QemuRuntime::new(super::super::QemuConfig {
            root: tmp.join("qemu"),
            identity: Some(std::sync::Arc::new(Ident)),
            ..Default::default()
        });
        let layers = |digest: &str| {
            let d = r.imported_dir(digest);
            std::fs::create_dir_all(&d).unwrap();
            let (base, top) = (d.join("base.qcow2"), d.join("top.qcow2"));
            Qcow2::default().write(&base);
            Qcow2::overlay("/the/other/host/base.qcow2", "qcow2").write(&top);
            (base, top)
        };
        let (base, top) = layers("one");
        let (victim_base, victim_top) = layers("two");
        let all = [&base, &top, &victim_base, &victim_top];
        let bytes = || all.map(|p| std::fs::read(p).unwrap());
        let before = bytes();
        let own = (top.clone(), base.clone());
        for foreign in [
            (victim_top.clone(), victim_base.clone()),
            (victim_top.clone(), base.clone()),
            (top.clone(), victim_base.clone()),
        ] {
            for rebase in [
                vec![foreign.clone()],
                vec![own.clone(), foreign.clone()],
                vec![foreign.clone(), own.clone()],
            ] {
                let e = r
                    .rebase_imported(&r.imported_dir("one"), rebase.clone())
                    .await
                    .unwrap_err();
                assert!(matches!(e, VmmError::Refused(_)), "{rebase:?}: {e}");
                // The import as a whole, where this machine can restore one.
                if let Some(abi) = r.restorable_abis().first() {
                    let accel = abi.split('/').nth(1).unwrap();
                    let st = state("x", &top, serde_json::json!({"accel": accel}));
                    let st = serde_json::to_value(&st).unwrap();
                    let e = r.import("ck", st, rebase.clone()).await.unwrap_err();
                    assert!(matches!(e, VmmError::Refused(_)), "{rebase:?}: {e}");
                    assert!(!r.state_path("ck").exists());
                }
                assert!(bytes() == before, "{rebase:?} changed a layer");
            }
        }
    }

    /// A copied checkpoint says nothing about this host: not which process
    /// serves its network, not whose create it is, and not that its memory
    /// may be thrown away after one fork. (No `qemu-img`: one disk layer.)
    #[tokio::test]
    async fn an_import_brings_no_run_of_the_other_host() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp = std::fs::canonicalize(tmp.path()).unwrap();
        let r = QemuRuntime::new(super::super::QemuConfig {
            root: tmp.join("qemu"),
            identity: Some(std::sync::Arc::new(Ident)),
            ..Default::default()
        });
        let Some(abi) = r.restorable_abis().into_iter().next() else {
            eprintln!("this host restores no QEMU checkpoints; skipping");
            return;
        };
        let own = r.imported_dir("one");
        std::fs::create_dir_all(&own).unwrap();
        let disk = own.join("disk.qcow2");
        Qcow2::default().write(&disk);
        std::fs::write(own.join("state.mig"), b"some bytes").unwrap();
        let theirs = state(
            "x",
            &disk,
            serde_json::json!({
                "accel": abi.split('/').nth(1).unwrap(),
                "netns": true, "pasta_pid": 4242, "create_id": "a-create-here",
                "gateway_control": "unix:///tmp/theirs.sock", "ram_file": "/etc/hosts",
                "memory": {"dir": own, "golden": true, "one_shot": true},
            }),
        );
        let theirs = serde_json::to_value(&theirs).unwrap();
        r.import("ck", theirs, vec![]).await.unwrap();
        let st = r.load("ck").unwrap();
        let m = st.memory.as_ref().unwrap();
        assert!(!m.golden && !m.one_shot, "{m:?}");
        assert!(!st.netns, "{st:?}");
        assert_eq!(
            (
                st.pasta_pid,
                &st.gateway_control,
                &st.ram_file,
                &st.create_id
            ),
            (None, &None, &None, &None)
        );
    }

    /// Real qemu-img, nothing booted: a checkpoint's disk chain is
    /// exported, its files copied to another root (as another host would
    /// lay them out), imported there with its layers rebased onto the
    /// copies, forked, and collected once nothing names it.
    #[tokio::test]
    async fn a_checkpoint_round_trips_to_another_root() {
        use crate::runtime::Runtime as _;
        use crate::types::ImageSource;
        if img::qemu_img().is_err() {
            eprintln!("qemu-img missing; skipping");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let cfg = |root: &Path| super::super::QemuConfig {
            root: root.to_path_buf(),
            identity: Some(std::sync::Arc::new(Ident)),
            ..Default::default()
        };
        let a = QemuRuntime::new(cfg(&tmp.path().join("a")));
        // An image in cua's own directories (the image cache, or here the
        // state root): only those are exported.
        let image = tmp.path().join("a").join("image.qcow2");
        img::create_blank(&image, 1).await.unwrap();
        a.ensure_base(&ImageSource::disk(&image), "base")
            .await
            .unwrap();
        a.fork("base", "vm").await.unwrap();
        a.checkpoint("vm", "ck").await.unwrap();
        let ex = a.export_checkpoint("ck").await.unwrap();
        let st = a.load("ck").unwrap();
        assert_eq!(ex.abi, abi(&st.accel, st.arch));
        // The disk layer is there, linked to its backing file, which is
        // there too (down to the image).
        let top = ex
            .files
            .iter()
            .find(|f| f.path == st.disk)
            .expect("disk layer");
        let below = top.qcow2_backing.clone().expect("backing");
        assert!(ex.files.iter().any(|f| f.path == below));
        let chain = img::chain_files(&st.disk).await.unwrap();
        for c in &chain {
            assert!(
                ex.files.iter().any(|f| &f.path == c),
                "{} missing",
                c.display()
            );
        }
        // Instances are not exported.
        assert!(a.export_checkpoint("vm").await.is_err());

        // "Another host": copy each file under its import directory.
        let b = QemuRuntime::new(cfg(&tmp.path().join("b")));
        let dest = b.import_dir("d1g3st").unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        let mut map = std::collections::BTreeMap::new();
        for (i, f) in ex.files.iter().enumerate() {
            let to = dest.join(format!(
                "{i}-{}",
                f.path.file_name().unwrap().to_string_lossy()
            ));
            std::fs::copy(&f.path, &to).unwrap();
            map.insert(f.path.clone(), to);
        }
        let rebase: Vec<(PathBuf, PathBuf)> = ex
            .files
            .iter()
            .filter_map(|f| Some((map[&f.path].clone(), map[f.qcow2_backing.as_ref()?].clone())))
            .collect();
        let mut state = ex.state.clone();
        fn swap(v: &mut serde_json::Value, m: &std::collections::BTreeMap<PathBuf, PathBuf>) {
            match v {
                serde_json::Value::String(s) => {
                    if let Some(to) = m.get(Path::new(s.as_str())) {
                        *s = to.display().to_string();
                    }
                }
                serde_json::Value::Array(a) => a.iter_mut().for_each(|x| swap(x, m)),
                serde_json::Value::Object(o) => o.values_mut().for_each(|x| swap(x, m)),
                _ => {}
            }
        }
        swap(&mut state, &map);
        let here = b.restorable_abis();
        if !here.contains(&ex.abi) {
            // This machine has no hardware accelerator for the guest (CI
            // without KVM): the import is refused with why.
            let e = b.import_checkpoint("ck", state, rebase).await.unwrap_err();
            assert!(e.to_string().contains("this host restores"), "{e}");
            return;
        }
        b.import_checkpoint("ck2", state.clone(), rebase.clone())
            .await
            .unwrap();
        assert!(matches!(
            b.import_checkpoint("ck2", state, rebase).await,
            Err(VmmError::AlreadyExists(_))
        ));
        let imported = b.load("ck2").unwrap();
        assert_eq!(imported.kind, EntryKind::Checkpoint);
        assert!(imported.disk.starts_with(&dest));
        // Its chain is entirely the copies: nothing on "host a".
        for f in img::chain_files(&imported.disk).await.unwrap() {
            assert!(f.starts_with(&dest), "{} not rebased", f.display());
        }
        // A fork of it is an overlay on the copy.
        b.fork("ck2", "child").await.unwrap();
        let child = b.load("child").unwrap();
        let cchain = img::chain_files(&child.disk).await.unwrap();
        assert!(cchain[1..].iter().all(|f| f.starts_with(&dest)));
        // Collected only once nothing names it (and it is old enough).
        let ten_min_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let f = std::fs::File::open(&dest).unwrap();
        f.set_modified(ten_min_ago).unwrap();
        b.gc_layers(&b.lock_goldens().unwrap().unwrap()).unwrap();
        assert!(dest.exists());
        b.delete("child").await.unwrap();
        b.delete_checkpoint("ck2").await.unwrap();
        let f = std::fs::File::open(&dest).unwrap();
        f.set_modified(ten_min_ago).unwrap();
        b.gc_layers(&b.lock_goldens().unwrap().unwrap()).unwrap();
        assert!(!dest.exists());
    }
}
