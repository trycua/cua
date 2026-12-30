//! Size caps for the logs other processes write on this host.
//!
//! The daemon writes its own log through a self-rotating file
//! (`cua_vmm::disk::logs::RotatingFile`). These logs are written by
//! something else (launchd/systemd service stdout, `lume serve`, QEMU,
//! microVM monitors), so they are capped from outside: copied to `<log>.1`
//! and truncated in place, which is safe for writers that append. A stopped
//! VM's console log is cut to its tail.

use std::path::{Path, PathBuf};

use cua_vmm::disk::logs;
use cua_vmm::process::Found;

use crate::layout::Layout;

/// Cap of one log file.
pub const MAX_BYTES: u64 = logs::DEFAULT_MAX_BYTES;
/// Rotated copies kept.
pub const KEEP: usize = logs::DEFAULT_KEEP;
/// What a stopped VM's console log is cut to.
pub const CONSOLE_TAIL: u64 = 1 << 20;
/// A running VM's console log is cut only past this size.
pub const RUNNING_CONSOLE_MAX: u64 = 10 * MAX_BYTES;

/// Caps every host log; returns the files it rotated or trimmed.
pub fn rotate_all(layout: &Layout) -> Vec<PathBuf> {
    rotate_all_with(layout, &cua_vmm::lume::lume_daemon_logs())
}

/// [`rotate_all`] with the Lume installer's log paths given (tests).
pub fn rotate_all_with(layout: &Layout, lume_daemon_logs: &[PathBuf]) -> Vec<PathBuf> {
    let mut done = Vec::new();
    // Appended to by other processes: copy and truncate.
    let mut appended = vec![
        layout.host().join("driver.log"),
        layout.lume().join("serve.log"),
    ];
    appended.extend(
        layout
            .spacesd_logs()
            .into_iter()
            .filter(|p| p.extension().is_some_and(|x| x == "log")),
    );
    // The Lume installer's LaunchAgent logs, when cua installed Lume.
    if layout.lume().join("installed-by-cua").exists() {
        appended.extend(lume_daemon_logs.iter().cloned());
    }
    for p in appended {
        if logs::copy_truncate(&p, MAX_BYTES, KEEP).unwrap_or(false) {
            done.push(p);
        }
    }
    // QEMU instance logs: qemu.log is appended (`>>`). serial.log is
    // truncated by every launch and written at QEMU's own offset, so a
    // running instance's console is only cut when it is far over the cap
    // (the file becomes sparse: little disk, a hole for readers); a stopped
    // instance's console is cut to its tail, in a new file. One whose state
    // cannot be read may be running: never replace its file.
    if let Ok(rd) = std::fs::read_dir(layout.qemu()) {
        for e in rd.flatten() {
            let dir = e.path();
            let running = match std::fs::read(dir.join("state.json")) {
                Ok(b) => serde_json::from_slice::<cua_vmm::qemu::QemuState>(&b)
                    .map_or(true, |s| s.process(&layout.qemu()) != Found::Gone),
                Err(e) => e.kind() != std::io::ErrorKind::NotFound,
            };
            let q = dir.join("qemu.log");
            if logs::copy_truncate(&q, MAX_BYTES, 1).unwrap_or(false) {
                done.push(q);
            }
            let s = dir.join("serial.log");
            let trimmed = if running {
                logs::copy_truncate(&s, RUNNING_CONSOLE_MAX, 1)
            } else {
                logs::trim_tail(&s, MAX_BYTES, CONSOLE_TAIL)
            };
            if trimmed.unwrap_or(false) {
                done.push(s);
            }
        }
    }
    // microVM instances: every log there is appended to, by the monitor, its
    // network and its helpers (`cua_vmm::microvm::console`). They bound a
    // console themselves; this also covers VMs an older cua started. One
    // whose state cannot be read may be running: never replace its files.
    let microvm = layout.home().join("vmm").join("microvm");
    if let Ok(rd) = std::fs::read_dir(microvm.join("instances")) {
        for dir in rd.flatten().map(|e| e.path()) {
            let stopped = std::fs::read(dir.join("state.json"))
                .ok()
                .and_then(|b| serde_json::from_slice::<cua_vmm::microvm::VmState>(&b).ok())
                .is_some_and(|s| s.process(&dir) == Found::Gone);
            for p in log_files(&dir) {
                let trimmed = if stopped {
                    logs::trim_tail(&p, MAX_BYTES, CONSOLE_TAIL)
                } else {
                    logs::copy_truncate(&p, MAX_BYTES, 1)
                };
                if trimmed.unwrap_or(false) {
                    done.push(p);
                }
            }
        }
    }
    // The consoles kept from creates that failed.
    for p in log_files(&microvm.join("logs")) {
        if logs::trim_tail(&p, CONSOLE_TAIL, CONSOLE_TAIL).unwrap_or(false) {
            done.push(p);
        }
    }
    // Lume Linux VMs' run logs (lume writes them while the VM runs).
    if let Ok(rd) = std::fs::read_dir(layout.lume()) {
        for e in rd.flatten() {
            let p = e.path().join("run.log");
            if logs::copy_truncate(&p, MAX_BYTES, 1).unwrap_or(false) {
                done.push(p);
            }
        }
    }
    done
}

/// The `*.log` files in `dir`.
fn log_files(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "log"))
        .collect()
}

#[cfg(test)]
mod tests {
    use cua_vmm::process::ProcId;

    use super::*;

    #[test]
    fn caps_service_and_vm_logs() {
        let d = tempfile::tempdir().unwrap();
        let l = Layout::new(d.path());
        std::fs::create_dir_all(l.host()).unwrap();
        std::fs::write(
            l.host().join("driver.log"),
            vec![b'x'; (MAX_BYTES + 10) as usize],
        )
        .unwrap();
        let vm = l.qemu().join("box");
        std::fs::create_dir_all(&vm).unwrap();
        std::fs::write(vm.join("serial.log"), vec![b's'; (MAX_BYTES + 10) as usize]).unwrap();
        std::fs::write(vm.join("qemu.log"), b"small").unwrap();
        let done = rotate_all(&l);
        assert_eq!(done.len(), 2, "{done:?}");
        assert_eq!(
            std::fs::metadata(l.host().join("driver.log"))
                .unwrap()
                .len(),
            0
        );
        assert!(l.host().join("driver.log.1").exists());
        assert_eq!(
            std::fs::metadata(vm.join("serial.log")).unwrap().len(),
            CONSOLE_TAIL
        );
        assert_eq!(std::fs::read(vm.join("qemu.log")).unwrap(), b"small");
    }

    /// QEMU writes to the console it opened: a new file in its place would
    /// get none of what a VM that still runs says.
    #[test]
    fn the_console_of_a_vm_whose_state_cannot_be_read_is_not_replaced() {
        let d = tempfile::tempdir().unwrap();
        let l = Layout::new(d.path());
        let vm = l.qemu().join("box");
        std::fs::create_dir_all(&vm).unwrap();
        std::fs::write(vm.join("state.json"), b"{\"name\": \"bo").unwrap();
        let console = vm.join("serial.log");
        let size = MAX_BYTES + 10;
        std::fs::write(&console, vec![b's'; size as usize]).unwrap();
        let held = std::fs::File::open(&console).unwrap();
        assert!(rotate_all_with(&l, &[]).is_empty());
        assert_eq!(std::fs::metadata(&console).unwrap().len(), size);
        assert_eq!(held.metadata().unwrap().len(), size);
    }

    #[test]
    fn microvm_consoles_are_capped_whether_running_or_not() {
        use std::io::Write;
        let d = tempfile::tempdir().unwrap();
        let l = Layout::new(d.path());
        let root = l.home().join("vmm").join("microvm");
        let big = vec![b'c'; (MAX_BYTES + 10) as usize];
        let vm = |name: &str, state: Option<serde_json::Value>| {
            let dir = root.join("instances").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            if let Some(s) = state {
                std::fs::write(dir.join("state.json"), s.to_string()).unwrap();
            }
            std::fs::write(dir.join("console.log"), &big).unwrap();
            std::fs::write(dir.join("scratch.ext4"), &big).unwrap();
            dir
        };
        let state = |vm: Option<ProcId>| {
            Some(serde_json::json!({
                "name": "vm", "kind": "instance", "image": "i", "base": "b", "cpus": 1,
                "memory_mb": 256, "disk_gb": 1, "boot": {"argv": []},
                "fc_pid": vm.as_ref().map(|p| p.pid), "fc_process_id": vm,
                "created_at": 0,
            }))
        };
        let me = ProcId::of(std::process::id()).unwrap();
        let running = vm("running", state(Some(me.clone())));
        // Its pid went to another process: this one.
        let reused = vm(
            "reused",
            state(Some(ProcId {
                start: me.start - 1,
                ..me
            })),
        );
        let stopped = vm("stopped", state(None));
        let unknown = vm("unknown", None);
        std::fs::create_dir_all(root.join("logs")).unwrap();
        let failed = root.join("logs").join("failed.log");
        std::fs::write(&failed, &big).unwrap();
        // The monitor holds its console open, in append mode.
        let mut held = std::fs::OpenOptions::new()
            .append(true)
            .open(running.join("console.log"))
            .unwrap();

        assert_eq!(rotate_all(&l).len(), 5);
        held.write_all(b"after").unwrap();
        assert_eq!(
            std::fs::read(running.join("console.log")).unwrap(),
            b"after"
        );
        let len = |p: &Path| std::fs::metadata(p).unwrap().len();
        assert_eq!(len(&running.join("console.log.1")), MAX_BYTES);
        assert_eq!(len(&stopped.join("console.log")), CONSOLE_TAIL);
        assert_eq!(len(&reused.join("console.log")), CONSOLE_TAIL);
        assert_eq!(len(&unknown.join("console.log")), 0);
        assert_eq!(len(&failed), CONSOLE_TAIL);
        // Only logs.
        assert_eq!(len(&running.join("scratch.ext4")), big.len() as u64);
        assert!(rotate_all(&l).is_empty(), "nothing left to cap");
    }

    #[test]
    fn lume_installer_logs_are_capped_only_when_cua_installed_lume() {
        let d = tempfile::tempdir().unwrap();
        let l = Layout::new(d.path().join("home"));
        let log = d.path().join("lume_daemon.log");
        std::fs::write(&log, vec![b'l'; (MAX_BYTES + 1) as usize]).unwrap();
        assert!(rotate_all_with(&l, std::slice::from_ref(&log)).is_empty());
        std::fs::create_dir_all(l.lume()).unwrap();
        std::fs::write(l.lume().join("installed-by-cua"), b"1").unwrap();
        assert_eq!(
            rotate_all_with(&l, std::slice::from_ref(&log)),
            vec![log.clone()]
        );
        assert_eq!(std::fs::metadata(&log).unwrap().len(), 0);
    }
}
