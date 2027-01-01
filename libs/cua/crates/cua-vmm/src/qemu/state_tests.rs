//! A VM's recorded process, its state under concurrent changes, and its disk
//! and memory snapshot through interruptions; all without QEMU.

use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use super::tpm_tests::wait_queued;
use super::*;
use crate::disk_image::testing::Qcow2;

fn rt(root: &Path) -> Arc<QemuRuntime> {
    Arc::new(QemuRuntime::new(QemuConfig {
        root: root.to_path_buf(),
        ..Default::default()
    }))
}

/// Saves VM `name`, with a disk of its own.
fn vm(r: &QemuRuntime, name: &str) -> QemuState {
    let mut st = test_instance_state(name, &r.dir(name), false);
    st.disk = r.dir(name).join("disk.qcow2");
    std::fs::create_dir_all(r.dir(name)).unwrap();
    Qcow2::default().write(&st.disk);
    r.save(&st).unwrap();
    st
}

/// Guests' memory and disks are below the root: other users get no way in,
/// also not to one an earlier version made.
#[test]
fn the_state_root_is_for_its_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let new = d.path().join("vmm/qemu");
    rt(&new).make_root().unwrap();
    assert_eq!(mode(&new), 0o700);
    assert_eq!(mode(&d.path().join("vmm")), 0o700);
    let old = d.path().join("old");
    std::fs::create_dir(&old).unwrap();
    std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o755)).unwrap();
    let r = rt(&old);
    r.save(&test_instance_state("a", &r.dir("a"), false))
        .unwrap();
    assert_eq!(mode(&old), 0o700);
}

/// A process that waits, ended when dropped.
struct Waiting(std::process::Child);

impl Waiting {
    fn new() -> Self {
        Self(
            std::process::Command::new("sleep")
                .arg("60")
                .spawn()
                .unwrap(),
        )
    }

    /// One that runs `program` (made here) with `args`.
    fn running(program: &Path, args: &[&str]) -> Self {
        std::fs::write(program, "#!/bin/sh\necho ready\nread go\n").unwrap();
        let mut child = std::process::Command::new("/bin/sh")
            .arg(program)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut said = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(child.stdout.take().unwrap()),
            &mut said,
        )
        .unwrap();
        Self(child)
    }

    fn alive(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A QMP server that agrees to everything, for a guest that is `status`.
/// Returns the commands it was sent.
fn qmp(sock: &Path, status: &'static str) -> Arc<std::sync::Mutex<Vec<String>>> {
    let l = tokio::net::UnixListener::bind(sock).unwrap();
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sent = log.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            let (r, mut w) = s.into_split();
            let mut lines = BufReader::new(r).lines();
            let _ = w.write_all(b"{\"QMP\": {}}\n").await;
            while let Ok(Some(line)) = lines.next_line().await {
                let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                let reply = match v["execute"].as_str().unwrap() {
                    "query-status" => serde_json::json!({"return": {"status": status}}),
                    "human-monitor-command" => {
                        let line = v["arguments"]["command-line"].as_str().unwrap();
                        sent.lock().unwrap().push(line.to_string());
                        serde_json::json!({"return": ""})
                    }
                    c => {
                        sent.lock().unwrap().push(c.to_string());
                        serde_json::json!({"return": {}})
                    }
                };
                let _ = w.write_all(format!("{reply}\n").as_bytes()).await;
            }
        }
    });
    log
}

/// Makes `st` a running VM: this process, with a monitor.
fn runs_here(
    st: &mut QemuState,
    dir: &Path,
    status: &'static str,
) -> Arc<std::sync::Mutex<Vec<String>>> {
    let sock = dir.join("q.sock");
    st.set_process(ProcId::of(std::process::id()));
    st.qmp_socket = Some(format!("unix:{}", sock.display()));
    qmp(&sock, status)
}

// ---- its process

/// A VM's pid went to another program (a crash, a reboot): that program is
/// not the VM, and neither a stop nor a delete ends it.
#[tokio::test]
async fn a_reused_pid_is_not_the_vm_and_is_never_stopped() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path());
    let mut other = Waiting::new();
    let mut st = vm(&r, "dev");
    let mut id = ProcId::of(other.0.id()).unwrap();
    id.start -= 1;
    st.set_process(Some(id));
    r.save(&st).unwrap();
    assert_eq!(r.status("dev").await.unwrap(), Status::Stopped);
    r.stop("dev").await.unwrap();
    assert_eq!(r.load("dev").unwrap().pid, None);
    r.save(&st).unwrap();
    r.delete("dev").await.unwrap();
    assert!(!r.dir("dev").exists() && other.alive());
}

/// A state an older cua wrote has a bare pid. It counts as the VM only when
/// that process is a QEMU with this VM's pid file.
#[tokio::test]
async fn a_bare_pid_is_the_vm_only_when_its_command_line_says_so() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(&d.path().join("root"));
    let mut st = vm(&r, "dev");
    let pid_file = |name: &str| r.dir(name).join("qemu.pid").display().to_string();
    let qemu = d.path().join("qemu-system-fake");
    let editor = d.path().join("editor");
    for mut other in [
        Waiting::new(),
        // Another VM's QEMU, and another program about this one's.
        Waiting::running(&qemu, &["-pidfile", &pid_file("dev2")]),
        Waiting::running(&editor, &["-pidfile", &pid_file("dev")]),
        Waiting::running(&qemu, &["-name", &pid_file("dev")]),
    ] {
        st.pid = Some(other.0.id());
        r.save(&st).unwrap();
        assert!(
            !std::fs::read_to_string(r.state_path("dev"))
                .unwrap()
                .contains("process_id")
        );
        assert_eq!(r.status("dev").await.unwrap(), Status::Stopped);
        r.stop("dev").await.unwrap();
        assert!(other.alive());
    }
    let mut own = Waiting::running(&qemu, &["-pidfile", &pid_file("dev")]);
    st.pid = Some(own.0.id());
    r.save(&st).unwrap();
    assert_eq!(r.status("dev").await.unwrap(), Status::Running);
    r.stop("dev").await.unwrap();
    assert!(!own.0.wait().unwrap().success(), "it was signalled");
}

/// A start that failed its probes stops the VM it launched, not the one
/// another start put in its place.
#[tokio::test]
async fn a_failed_start_leaves_a_later_vm_alone() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path());
    let (mut first, mut second) = (Waiting::new(), Waiting::new());
    let mut st = vm(&r, "dev");
    st.set_process(ProcId::of(first.0.id()));
    let mut later = st.clone();
    later.set_process(ProcId::of(second.0.id()));
    r.save(&later).unwrap();
    r.stop_launched(&st).await;
    assert!(first.alive() && second.alive());
    assert_eq!(r.load("dev").unwrap().process_id, later.process_id);
    r.stop_launched(&later).await;
    assert!(!second.0.wait().unwrap().success());
    assert_eq!(r.load("dev").unwrap().process_id, None);
}

// ---- its state

/// Runs `change` on VM `name` while another task owns the VM and saves it
/// (with 7 CPUs). Returns the state after both.
async fn after_both<F>(r: &Arc<QemuRuntime>, name: &str, saved_as: &str, change: F) -> QemuState
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let owner = r.own(name).await;
    let before = std::fs::read(r.state_path(name)).unwrap();
    let change = tokio::spawn(change);
    wait_queued(r, name).await;
    assert_eq!(std::fs::read(r.state_path(name)).unwrap(), before);
    let mut st = r.load(name).unwrap();
    st.cpus = 7;
    r.save(&st).unwrap();
    drop(owner);
    change.await.unwrap();
    let st = r.load(saved_as).unwrap();
    assert_eq!(st.cpus, 7, "the other task's change is kept");
    st
}

#[tokio::test]
async fn new_network_settings_keep_a_concurrent_change() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path());
    vm(&r, "dev");
    let settings = crate::network::NetworkSettings::default();
    let (r2, s2) = (r.clone(), settings.clone());
    let st = after_both(&r, "dev", "dev", async move {
        r2.set_network("dev", &s2).await.unwrap();
    })
    .await;
    assert_eq!(st.network, Some(settings));
}

#[tokio::test]
async fn a_restore_in_place_keeps_a_concurrent_change() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path());
    let mut st = vm(&r, "dev");
    let sent = runs_here(&mut st, d.path(), "running");
    st.paused = true;
    r.save(&st).unwrap();
    let r2 = r.clone();
    let st = after_both(&r, "dev", "dev", async move {
        r2.restore("dev", "snap").await.unwrap();
    })
    .await;
    assert!(!st.paused);
    assert!(sent.lock().unwrap().contains(&"loadvm snap".to_string()));
}

#[tokio::test]
async fn deleting_a_named_snapshot_keeps_a_concurrent_change() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path());
    let mut st = vm(&r, "dev");
    let sent = runs_here(&mut st, d.path(), "running");
    st.snapshots = vec!["a".into(), "b".into()];
    r.save(&st).unwrap();
    let r2 = r.clone();
    let st = after_both(&r, "dev", "dev", async move {
        r2.delete_checkpoint("dev@a").await.unwrap();
    })
    .await;
    assert_eq!(st.snapshots, ["b"]);
    assert!(sent.lock().unwrap().contains(&"delvm a".to_string()));
}

#[tokio::test]
async fn a_claim_keeps_a_concurrent_change_and_waits_for_the_new_name() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path());
    let mut st = vm(&r, "member");
    st.set_process(ProcId::of(std::process::id()));
    r.save(&st).unwrap();
    let claim = |to: &'static str| {
        let r = r.clone();
        async move {
            let who = ClaimIdentity::default();
            r.claim("member", to, &who).await.unwrap();
        }
    };
    let st = after_both(&r, "member", "space", claim("space")).await;
    assert_eq!(st.name, "space");

    // Another task makes the new name meanwhile.
    r.save(&vm(&r, "member")).unwrap();
    let mut st = r.load("member").unwrap();
    st.set_process(ProcId::of(std::process::id()));
    r.save(&st).unwrap();
    let owner = r.own("taken").await;
    let late = tokio::spawn({
        let r = r.clone();
        async move { r.claim("member", "taken", &Default::default()).await }
    });
    wait_queued(&r, "taken").await;
    vm(&r, "taken");
    drop(owner);
    let e = late.await.unwrap().unwrap_err();
    assert!(matches!(e, VmmError::AlreadyExists(_)), "{e}");
    assert!(r.dir("member").exists());
}

/// Two claims that name each other's VMs, and one of a VM to its own name,
/// do not wait for each other forever.
#[tokio::test]
async fn crossed_claims_do_not_deadlock() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path());
    for name in ["a", "b"] {
        vm(&r, name);
    }
    let id = ClaimIdentity::default();
    for _ in 0..50 {
        let all = async {
            tokio::join!(
                r.claim("a", "b", &id),
                r.claim("b", "a", &id),
                r.claim("a", "a", &id)
            )
        };
        let (x, y, z) = tokio::time::timeout(Duration::from_secs(20), all)
            .await
            .expect("no deadlock");
        assert!(x.is_err() && y.is_err() && z.is_err(), "none runs");
    }
}

#[tokio::test]
async fn a_checkpoint_pinned_meanwhile_is_not_deleted() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path());
    let mut ck = vm(&r, "ck");
    ck.kind = EntryKind::Checkpoint;
    r.save(&ck).unwrap();
    let owner = r.own("ck").await;
    let delete = tokio::spawn({
        let r = r.clone();
        async move { r.delete_checkpoint("ck").await }
    });
    wait_queued(&r, "ck").await;
    ck.pinned = true;
    r.save(&ck).unwrap();
    drop(owner);
    let e = delete.await.unwrap().unwrap_err().to_string();
    assert!(e.contains("pinned"), "{e}");
    assert!(r.state_path("ck").exists());
}

// ---- its disk

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    v.sort();
    v
}

/// The VM has its disk at every step of becoming a checkpoint, whether that
/// fails, is dropped, or ends.
#[tokio::test]
async fn a_checkpoint_cut_short_leaves_the_vm_its_disk() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path());
    let st = vm(&r, "dev");
    let mut disk = Qcow2::default().bytes();
    disk.extend(b"what the guest wrote");
    std::fs::write(&st.disk, &disk).unwrap();
    let whole = || std::fs::read(&st.disk).unwrap() == disk;

    let failed = r
        .freeze_with(&st, async |_, new| {
            std::fs::write(new, b"half an over")?;
            assert!(whole());
            Err(VmmError::other("no room"))
        })
        .await;
    assert!(failed.is_err() && whole());
    assert!(names(&r.layers_dir()).is_empty());
    assert_eq!(names(&r.dir("dev")), ["disk.qcow2", "state.json"]);

    // The process ends in the middle: nothing cleans up.
    let cut = r.freeze_with(&st, async |_, new| {
        std::fs::write(new, b"half an over")?;
        std::future::pending().await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(50), cut)
            .await
            .is_err()
    );
    assert!(whole());
    assert_eq!(names(&r.layers_dir()).len(), 1);
    // The next use of the VM and a collection drop what is left.
    r.recover_disk("dev").await.unwrap();
    r.remove_unused_layers().unwrap();
    assert!(whole() && names(&r.layers_dir()).is_empty());
    assert_eq!(names(&r.dir("dev")), ["disk.qcow2", "state.json"]);

    let layer = r
        .freeze_with(&st, async |layer, new| {
            assert!(whole());
            Qcow2::overlay(layer.path().display(), "qcow2").write(new);
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(std::fs::read(&layer).unwrap(), disk);
    assert_eq!(
        backing_files(&st.disk),
        [std::fs::canonicalize(&layer).unwrap()]
    );
    // The disk, which leads to it, keeps it.
    r.remove_unused_layers().unwrap();
    assert!(layer.exists());
}

/// A layer that VM `name` left `age` seconds ago.
fn moved_disk(r: &QemuRuntime, name: &str, at: u64) -> PathBuf {
    std::fs::create_dir_all(r.layers_dir()).unwrap();
    let nanos = u128::from(at) * 1_000_000_000 + 5;
    r.layers_dir().join(format!("{name}-{nanos:x}.qcow2"))
}

/// An older cua moved the disk away first. A VM it stranded gets that disk
/// back, before a collection could take it.
#[tokio::test]
async fn a_vm_without_its_disk_gets_it_back() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path());
    let now = host::now_secs();
    let mut st = vm(&r, "dev");
    st.created_at = now - 100;
    r.save(&st).unwrap();
    let disk = std::fs::read(&st.disk).unwrap();
    let layer = moved_disk(&r, "dev", now - 10);
    // Of an earlier VM of that name, of others, and of no known origin.
    for other in [
        moved_disk(&r, "dev", now - 200),
        moved_disk(&r, "dev-2", now - 10),
        r.layers_dir().join("dev-notes.qcow2"),
    ] {
        Qcow2::default().write(&other);
    }

    // On its next use.
    std::fs::rename(&st.disk, &layer).unwrap();
    r.recover_disk("dev").await.unwrap();
    assert_eq!(std::fs::read(&st.disk).unwrap(), disk);
    assert!(!layer.exists());
    assert_eq!(names(&r.layers_dir()).len(), 3);

    // With an overlay that was never written, in a collection.
    std::fs::rename(&st.disk, &layer).unwrap();
    std::fs::write(&st.disk, b"").unwrap();
    r.remove_unused_layers().unwrap();
    assert_eq!(std::fs::read(&st.disk).unwrap(), disk);
    assert!(names(&r.layers_dir()).is_empty());
}

/// When it is not clear which layer was the disk, or something else uses it,
/// nothing moves and every layer stays.
#[tokio::test]
async fn a_lost_disk_is_never_guessed() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path());
    let now = host::now_secs();
    let st = vm(&r, "dev");
    let (a, b) = (
        moved_disk(&r, "dev", now - 10),
        moved_disk(&r, "dev", now - 5),
    );
    std::fs::rename(&st.disk, &a).unwrap();
    Qcow2::default().write(&b);
    let untouched = || async {
        r.recover_disk("dev").await.unwrap();
        assert!(r.remove_unused_layers().is_err());
        assert!(a.exists() && !st.disk.exists());
    };
    untouched().await;
    assert!(b.exists());

    // The only one left is a checkpoint's.
    std::fs::remove_file(&b).unwrap();
    let mut ck = test_instance_state("ck", &r.dir("ck"), false);
    ck.kind = EntryKind::Checkpoint;
    ck.disk = a.clone();
    r.save(&ck).unwrap();
    untouched().await;

    // Or what another VM's disk is on.
    std::fs::remove_dir_all(r.dir("ck")).unwrap();
    let other = vm(&r, "other");
    Qcow2::overlay(std::fs::canonicalize(&a).unwrap().display(), "qcow2").write(&other.disk);
    untouched().await;
}

// ---- its memory snapshot

fn snapshot(dir: PathBuf) -> MemorySnapshot {
    MemorySnapshot {
        dir,
        ram_file: None,
        golden: false,
        one_shot: true,
        state_file: None,
        disk: None,
        free_page_reporting: false,
        headless: false,
        bulk: false,
    }
}

/// Once a restored guest runs, no state on disk names its snapshot: a start
/// interrupted right there cannot load old memory over a changed disk.
#[tokio::test]
async fn a_snapshot_is_recorded_as_used_before_its_guest_runs() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path());
    let mut st = vm(&r, "fork");
    st.restore_from = Some(snapshot(d.path().join("snap")));
    r.save(&st).unwrap();
    let mut resumed = false;
    r.run_restored(&mut st, async || {
        assert!(r.load("fork").unwrap().restore_from.is_none());
        resumed = true;
        Ok(())
    })
    .await
    .unwrap();
    assert!(resumed);
    // Whether it ran is unknown when resuming fails: still used.
    st.restore_from = Some(snapshot(d.path().join("snap")));
    r.save(&st).unwrap();
    let e = r
        .run_restored(&mut st, async || Err(VmmError::other("gone")))
        .await;
    assert!(e.is_err() && st.restore_from.is_none());
    assert!(r.load("fork").unwrap().restore_from.is_none());
    // Not recorded, so not run, and not used.
    st.restore_from = Some(snapshot(d.path().join("snap")));
    std::fs::remove_dir_all(r.dir("fork")).unwrap();
    std::fs::write(r.dir("fork"), b"in the way").unwrap();
    let e = r
        .run_restored(&mut st, async || panic!("the guest must not run"))
        .await;
    assert!(e.is_err() && st.restore_from.is_some());
}

/// A QEMU whose start was interrupted before its guest ran can only start
/// over; one whose guest did run is left running.
#[tokio::test]
async fn an_interrupted_restore_is_told_from_a_running_guest() {
    for (status, paused, never_ran) in [
        ("inmigrate", false, true),
        ("paused", false, true),
        ("running", false, false),
        ("paused", true, false),
    ] {
        let d = tempfile::tempdir().unwrap();
        let r = rt(d.path());
        let mut st = vm(&r, "fork");
        let sent = runs_here(&mut st, d.path(), status);
        st.restore_from = Some(snapshot(d.path().join("snap")));
        st.paused = paused;
        r.save(&st).unwrap();
        assert_eq!(r.never_ran(&st).await, never_ran, "{status}");
        // Nothing lets its guest run with the snapshot still to be used.
        assert_eq!(r.suspend("fork").await.is_err(), never_ran, "{status}");
        if !never_ran {
            r.resume("fork").await.unwrap();
            assert!(r.load("fork").unwrap().restore_from.is_none());
        }
        assert_eq!(sent.lock().unwrap().contains(&"cont".into()), !never_ran);
    }
}

// ---- names, forks and snapshots that go wrong

/// A name that leads out of the root is no VM's, whatever is there.
#[tokio::test]
async fn a_name_that_is_a_path_reaches_nothing() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(&d.path().join("root"));
    std::fs::create_dir_all(d.path().join("root")).unwrap();
    vm(&r, "../out");
    let whole = names(&r.dir("../out"));
    let not_found = |r: Result<()>| assert!(matches!(r, Err(VmmError::NotFound(_))), "{r:?}");
    not_found(r.load("../out").map(drop));
    not_found(r.stop("../out").await);
    not_found(r.fork("../out", "new").await);
    not_found(r.delete_checkpoint("../out").await);
    not_found(r.delete("../out").await);
    assert_eq!(names(&r.dir("../out")), whole);
    assert!(!r.dir("new").exists());
}

/// A snapshot's name goes into a monitor command line, where a line break
/// or a space starts something else.
#[tokio::test]
async fn a_snapshot_name_never_becomes_a_monitor_command() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path());
    let mut st = vm(&r, "dev");
    let sent = runs_here(&mut st, d.path(), "running");
    let bad = "a\nquit";
    st.snapshots = vec![bad.into()];
    r.save(&st).unwrap();
    for res in [
        r.restore("dev", bad).await,
        r.delete_checkpoint(&format!("dev@{bad}")).await,
        r.fork("dev@../../x", "new").await,
    ] {
        assert!(matches!(res, Err(VmmError::Invalid(_))), "{res:?}");
    }
    assert!(sent.lock().unwrap().is_empty(), "{sent:?}");
}

/// A fork that fails half way leaves no directory that keeps its name, and
/// one that finds a directory there leaves it alone.
#[tokio::test]
async fn a_failed_fork_leaves_nothing() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path());
    let mut ck = vm(&r, "ck");
    ck.kind = EntryKind::Checkpoint;
    let vars = d.path().join("vars");
    ck.firmware = Firmware::UefiPflash {
        code: d.path().join("code"),
        vars: vars.clone(),
        vars_format: "raw".into(),
    };
    r.save(&ck).unwrap();
    // The empty overlay forks copy, as an earlier one made it.
    let disk = std::fs::canonicalize(&ck.disk).unwrap();
    Qcow2::overlay(disk.display(), "qcow2").write(&r.dir("ck").join(FORK_OVERLAY));
    assert!(r.fork("ck", "new").await.is_err(), "no variables to copy");
    assert!(!r.dir("new").exists());

    std::fs::write(&vars, b"v").unwrap();
    std::fs::create_dir(r.dir("taken")).unwrap();
    std::fs::write(r.dir("taken").join("mine"), b"").unwrap();
    let e = r.fork("ck", "taken").await.unwrap_err();
    assert!(matches!(e, VmmError::AlreadyExists(_)), "{e}");
    assert_eq!(names(&r.dir("taken")), ["mine"]);
    r.fork("ck", "new").await.unwrap();
    assert_eq!(r.load("new").unwrap().kind, EntryKind::Instance);
}

struct Ident;
#[async_trait]
impl GuestIdentity for Ident {
    async fn renew(
        &self,
        _: &Endpoints,
        _: &str,
        _: &ClaimIdentity,
        _: bool,
        _: Duration,
    ) -> Result<()> {
        Ok(())
    }
}

/// A live checkpoint stops the VM while it writes its memory. When its caller
/// goes away meanwhile, the VM runs again and what was written is removed.
#[tokio::test]
async fn a_live_checkpoint_cut_short_resumes_the_vm() {
    let d = tempfile::tempdir().unwrap();
    let r = Arc::new(QemuRuntime::new(QemuConfig {
        root: d.path().to_path_buf(),
        identity: Some(Arc::new(Ident)),
        ..Default::default()
    }));
    let mut st = vm(&r, "dev");
    // Its monitor never reports a migration as finished.
    let sent = runs_here(&mut st, d.path(), "paused");
    r.save(&st).unwrap();
    r.record_guest_token(&r.dir("dev"), Some("token")).unwrap();
    let ran = |c: &str| sent.lock().unwrap().iter().position(|s| s == c);
    {
        let checkpoint = r.checkpoint("dev", "ck");
        tokio::pin!(checkpoint);
        let started = async {
            while ran("query-migrate").is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            res = &mut checkpoint => panic!("it ended: {res:?}"),
            () = started => {}
            () = tokio::time::sleep(Duration::from_secs(20)) => panic!("{sent:?}"),
        }
    }
    let _owner = tokio::time::timeout(Duration::from_secs(10), r.own("dev"))
        .await
        .unwrap();
    let (stop, cancel, cont) = (ran("stop"), ran("migrate_cancel"), ran("cont"));
    assert!(stop.is_some() && stop < cancel && cancel < cont, "{sent:?}");
    assert!(!r.dir("ck").exists());
    assert!(names(&r.layers_dir()).is_empty());
}

/// A claimed member runs on under its new name: its address and its ingress
/// socket stay its own, and it is the top of the tree its children name.
#[tokio::test]
async fn a_claim_keeps_the_members_tree_address() {
    crate::host::temp_home();
    crate::tree::force_enabled_in_this_test();
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path());
    let mut st = vm(&r, "tree-member");
    st.set_process(ProcId::of(std::process::id()));
    r.save(&st).unwrap();
    let had = crate::tree::join("qemu:tree-member", None, &r.dir("tree-member"), true).unwrap();
    r.claim("tree-member", "tree-space", &ClaimIdentity::default())
        .await
        .unwrap();
    // The next VM looks at the book.
    let next = crate::tree::assign("qemu:tree-next", Some("local:tree-space")).unwrap();
    assert_ne!(next, had.addr);
    assert_eq!(crate::tree::address_by_name("tree-space"), Some(had.addr));
    assert_eq!(crate::tree::address_by_name("tree-member"), None);
    assert_eq!(
        crate::tree::running_members("local:tree-space"),
        ["qemu:tree-space"]
    );
    let peers = std::fs::read(r.dir("tree-space").join(crate::tree::PEERS_FILE)).unwrap();
    let peers: serde_json::Value = serde_json::from_slice(&peers).unwrap();
    assert_eq!(peers["self"], had.addr.to_string());
}
