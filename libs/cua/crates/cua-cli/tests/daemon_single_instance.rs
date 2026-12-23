//! Single-instance guarantees for `cua daemon start` and `cua daemon stop`:
//! - Concurrent `cua daemon start` callers serialize and start one daemon.
//! - A `SIGSTOP`ped (stalled) daemon makes `cua daemon start` fail bounded
//!   without spawning a duplicate, replacing `daemon.json`, or writing
//!   `daemon.starting`.
//! - `cua daemon stop` ends a `SIGSTOP`ped daemon and confirms exit instead of
//!   reporting "no cua daemon is running".
#![cfg(unix)]

mod common;

use common::Home;
use std::time::Duration;

fn discovery_pid(h: &Home) -> Option<u32> {
    let text = std::fs::read_to_string(h.cua_home().join("daemon.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    v["pid"].as_u64().map(|p| p as u32)
}

fn pid_of(output: &str) -> Option<u32> {
    let rest = output.split("(pid ").nth(1)?;
    rest.split(')').next()?.trim().parse().ok()
}

fn send_signal(pid: u32, sig: i32) {
    assert!(pid > 1);
    // SAFETY: sends `sig` to the exact daemon pid started inside this test's
    // isolated temp `CUA_HOME`.
    let _ = unsafe { libc::kill(pid as libc::pid_t, sig) };
}

fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: signal 0 probes existence without delivering a signal.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

struct DaemonGuard(Option<u32>);
impl Drop for DaemonGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0.take() {
            send_signal(pid, libc::SIGCONT);
            send_signal(pid, libc::SIGKILL);
        }
    }
}

#[tokio::test]
async fn concurrent_daemon_start_starts_exactly_one_daemon() {
    let mut h = Home::new();
    h.set("CUA_DAEMON_NO_RELAY", "1");
    let args = ["daemon", "start", "--loopback", "off"];
    let (a, b, c) = tokio::join!(h.run(&args), h.run(&args), h.run(&args));
    a.ok();
    b.ok();
    c.ok();
    let pid = discovery_pid(&h).expect("daemon.json written");
    let _guard = DaemonGuard(Some(pid));
    let mut started = 0usize;
    let mut already = 0usize;
    for out in [&a, &b, &c] {
        assert_eq!(pid_of(&out.stdout), Some(pid), "stdout: {}", out.stdout);
        if out.stdout.contains("cua daemon started") {
            started += 1;
        } else if out.stdout.contains("cua daemon already running") {
            already += 1;
        } else {
            panic!("unexpected stdout: {}", out.stdout);
        }
    }
    assert_eq!(started, 1, "exactly one caller spawned the daemon");
    assert_eq!(already, 2, "the other callers observed the running daemon");
    h.run(&["daemon", "stop"]).await.ok();
}

#[tokio::test]
async fn stalled_daemon_is_not_duplicated_and_stop_ends_it() {
    let mut h = Home::new();
    h.set("CUA_DAEMON_NO_RELAY", "1");
    let start = h.run(&["daemon", "start", "--loopback", "off"]).await;
    start.ok();
    let pid = pid_of(&start.stdout).expect("started (pid N)");
    let mut guard = DaemonGuard(Some(pid));
    let sock_meta = std::fs::symlink_metadata(h.cua_home().join("cua.sock")).unwrap();

    // Freeze the daemon so `GetInfo` cannot answer.
    send_signal(pid, libc::SIGSTOP);
    let began = std::time::Instant::now();
    let again = h.run(&["daemon", "start", "--loopback", "off"]).await;
    let elapsed = began.elapsed();
    assert_ne!(
        again.code, 0,
        "stalled daemon must not succeed silently: stdout={} stderr={}",
        again.stdout, again.stderr
    );
    assert!(
        elapsed < Duration::from_secs(20),
        "must fail bounded instead of hanging ({elapsed:?})"
    );
    assert_eq!(
        discovery_pid(&h),
        Some(pid),
        "discovery stayed with old pid"
    );
    assert!(
        !h.cua_home().join("daemon.starting").exists(),
        "no second daemon child was spawned"
    );
    let sock_after = std::fs::symlink_metadata(h.cua_home().join("cua.sock")).unwrap();
    use std::os::unix::fs::MetadataExt;
    assert_eq!(sock_after.ino(), sock_meta.ino(), "socket untouched");

    // `cua daemon stop` ends the stalled daemon instead of saying none runs.
    let stop = h.run(&["daemon", "stop"]).await;
    stop.ok();
    assert_eq!(stop.stdout.trim(), "stopped");
    assert!(!pid_alive(pid), "stalled daemon exited");
    guard.0 = None;
}

#[tokio::test]
async fn daemon_start_waits_for_held_lock_even_with_stale_discovery() {
    let mut h = Home::new();
    h.set("CUA_DAEMON_NO_RELAY", "1");
    let home = h.cua_home().to_path_buf();
    std::fs::create_dir_all(&home).unwrap();
    let mut dead = std::process::Command::new("true").spawn().unwrap();
    let dead_pid = dead.id();
    dead.wait().unwrap();
    std::fs::write(
        home.join("daemon.json"),
        format!(
            r#"{{"pid":{dead_pid},"socket_path":"{}","version":"0.0.1"}}"#,
            home.join("cua.sock").display()
        ),
    )
    .unwrap();
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(home.join("daemon.lock"))
        .unwrap();
    lock_file.try_lock().unwrap();

    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        drop(lock_file);
    });
    let started = std::time::Instant::now();
    let out = h.run(&["daemon", "start", "--loopback", "off"]).await;
    releaser.join().unwrap();
    out.ok();
    assert!(
        started.elapsed() >= Duration::from_millis(350),
        "must wait for daemon.lock instead of failing immediately on stale discovery"
    );
    let pid = discovery_pid(&h).expect("daemon.json written");
    let _guard = DaemonGuard(Some(pid));
    assert_ne!(pid, dead_pid);
    h.run(&["daemon", "stop"]).await.ok();
}
