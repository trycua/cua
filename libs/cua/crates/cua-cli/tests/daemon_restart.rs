//! `cua daemon stop` returns once the daemon no longer answers, so a
//! `cua daemon start` right after starts a new daemon. Before, stop returned
//! while the daemon was still on its way out: the start found it ("already
//! running"), it exited, and the next command failed with a transport error.
//! Everything runs in a temp home; the only daemons are this test's own.

mod common;

use common::Home;

/// Unix: socket only. Windows has no Unix-socket listener, so the daemon
/// needs its loopback listener there.
const LOOPBACK: &str = if cfg!(unix) { "off" } else { "127.0.0.1:0" };

fn pid_of(started: &str) -> Option<u32> {
    let rest = started.split("cua daemon started (pid ").nth(1)?;
    rest.split(')').next()?.trim().parse().ok()
}

#[tokio::test]
async fn stop_then_start_right_away_starts_a_new_daemon() {
    let mut h = Home::new();
    h.set("CUA_DAEMON_NO_RELAY", "1");
    let first = h.run(&["daemon", "start", "--loopback", LOOPBACK]).await;
    first.ok();
    let mut pid = pid_of(&first.stdout).expect("started (pid N)");
    for round in 0..5 {
        let stop = h.run(&["daemon", "stop"]).await;
        stop.ok();
        assert_eq!(stop.stdout.trim(), "stopped");
        let start = h.run(&["daemon", "start", "--loopback", LOOPBACK]).await;
        start.ok();
        assert!(
            start.stdout.contains("cua daemon started"),
            "round {round}: the old daemon was found on its way out: {}",
            start.stdout
        );
        let new = pid_of(&start.stdout).unwrap();
        assert_ne!(new, pid, "round {round}");
        pid = new;
        let status = h.run(&["daemon", "status", "--json"]).await;
        status.ok();
        assert_eq!(status.json()["pid"], pid, "round {round}");
    }
    h.run(&["daemon", "stop"]).await.ok();
}

#[cfg(unix)]
struct DaemonStopGuard {
    bin: std::path::PathBuf,
    env: std::collections::HashMap<String, String>,
    cwd: std::path::PathBuf,
}

#[cfg(unix)]
impl Drop for DaemonStopGuard {
    fn drop(&mut self) {
        let mut cmd = std::process::Command::new(&self.bin);
        for key in ["CUA_DAEMON", "CUA_DAEMON_TOKEN", "CUA_SPACES_CLI"] {
            cmd.env_remove(key);
        }
        let _ = cmd
            .args(["daemon", "stop"])
            .envs(&self.env)
            .env("CUA_ENV_TEST_SANDBOX", "1")
            .current_dir(&self.cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

#[cfg(unix)]
async fn run_bin(bin: &std::path::Path, h: &Home, args: &[&str]) -> (i32, String, String) {
    let mut cmd = tokio::process::Command::new(bin);
    for key in ["CUA_DAEMON", "CUA_DAEMON_TOKEN", "CUA_SPACES_CLI"] {
        cmd.env_remove(key);
    }
    let child = cmd
        .args(args)
        .envs(&h.env)
        .env("CUA_ENV_TEST_SANDBOX", "1")
        .current_dir(h.dir.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn cua binary");
    let out = tokio::time::timeout(std::time::Duration::from_secs(60), child.wait_with_output())
        .await
        .unwrap_or_else(|_| panic!("cua {args:?} timed out"))
        .unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[cfg(unix)]
#[tokio::test]
async fn daemon_start_does_not_leak_parent_file_descriptors() {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let mut h = Home::new();
    h.set("CUA_DAEMON_NO_RELAY", "1");
    h.set("CUA_ENV_TEST_SANDBOX", "1");
    let _guard = DaemonStopGuard {
        bin: std::path::PathBuf::from(env!("CARGO_BIN_EXE_cua")),
        env: h.env.clone(),
        cwd: h.dir.path().to_path_buf(),
    };

    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `pipe` writes two descriptors into `fds`.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    // Wrap immediately so descriptors close on drop; mark both CLOEXEC in the
    // test process so concurrent tests never inherit them.
    // SAFETY: `fds` are fresh open descriptors from `pipe`.
    let r_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    // SAFETY: `fds[1]` is the write end from `pipe`.
    let w_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    for fd in [r_fd.as_raw_fd(), w_fd.as_raw_fd()] {
        // SAFETY: valid open fd.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert!(flags >= 0);
        // SAFETY: valid open fd.
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) },
            0
        );
    }

    let w_raw = w_fd.as_raw_fd();
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_cua"));
    for key in ["CUA_DAEMON", "CUA_DAEMON_TOKEN", "CUA_SPACES_CLI"] {
        cmd.env_remove(key);
    }
    cmd.args(["daemon", "start", "--loopback", LOOPBACK])
        .envs(&h.env)
        .current_dir(h.dir.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // Clear `FD_CLOEXEC` only in this spawned `cua daemon start` child,
    // simulating an Electron parent passing an inheritable FD >= 3.
    // SAFETY: `fcntl` is async-signal-safe and operates only on `w_raw`.
    unsafe {
        cmd.pre_exec(move || {
            let flags = libc::fcntl(w_raw, libc::F_GETFD);
            if flags >= 0 {
                libc::fcntl(w_raw, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
            }
            Ok(())
        });
    }
    let child = cmd.spawn().expect("spawn cua daemon start");
    drop(w_fd);

    let out = tokio::time::timeout(std::time::Duration::from_secs(60), child.wait_with_output())
        .await
        .expect("daemon start timed out")
        .unwrap();
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // Daemon is still running, yet the read end must reach immediate EOF
    // because the detached `--foreground` daemon did not inherit `w_fd`.
    let mut pfd = libc::pollfd {
        fd: r_fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: valid pollfd on open `r_fd`.
    let ready = unsafe { libc::poll(&mut pfd, 1, 1000) };
    assert!(
        ready > 0,
        "pipe read end did not become readable/HUP (daemon held fd open)"
    );
    let mut buf = [0u8; 1];
    // SAFETY: valid open `r_fd`.
    let n = unsafe { libc::read(r_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
    assert_eq!(n, 0, "expected EOF on pipe, got {n}");

    h.run(&["daemon", "status", "--json"]).await.ok();
    h.run(&["daemon", "stop"]).await.ok();
}

#[cfg(unix)]
#[tokio::test]
async fn appimage_daemon_copy_replaces_stale_deleted_daemon() {
    use std::os::unix::fs::PermissionsExt as _;

    let mut h = Home::new();
    h.set("CUA_DAEMON_NO_RELAY", "1");

    let old_dir = h.dir.path().join("cua-spaces/daemon/0.41.53-old");
    let new_dir = h.dir.path().join("cua-spaces/daemon/0.41.59-new");
    std::fs::create_dir_all(&old_dir).unwrap();
    std::fs::create_dir_all(&new_dir).unwrap();
    let old_bin = old_dir.join("cua");
    let new_bin = new_dir.join("cua");
    let src = std::path::Path::new(env!("CARGO_BIN_EXE_cua"));
    std::fs::copy(src, &old_bin).unwrap();
    std::fs::copy(src, &new_bin).unwrap();
    std::fs::set_permissions(&old_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&new_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let _guard = DaemonStopGuard {
        bin: new_bin.clone(),
        env: h.env.clone(),
        cwd: h.dir.path().to_path_buf(),
    };

    let (code, stdout, stderr) =
        run_bin(&old_bin, &h, &["daemon", "start", "--loopback", LOOPBACK]).await;
    assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
    let old_pid = pid_of(&stdout).expect("old daemon pid");

    // Simulate `appImageCua` removing old daemon versions while the daemon is live.
    std::fs::remove_dir_all(&old_dir).unwrap();

    let (code, stdout, stderr) =
        run_bin(&new_bin, &h, &["daemon", "start", "--loopback", LOOPBACK]).await;
    assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.contains("replacing the running cua daemon"),
        "expected stale deleted daemon to be replaced, got:\n{stdout}"
    );
    assert!(
        stdout.contains("cua daemon started"),
        "expected new daemon to start, got:\n{stdout}"
    );
    let new_pid = pid_of(&stdout).expect("new daemon pid");
    assert_ne!(new_pid, old_pid);

    // Relaunching at the same build keeps its own daemon.
    let (code, stdout, stderr) =
        run_bin(&new_bin, &h, &["daemon", "start", "--loopback", LOOPBACK]).await;
    assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.contains("cua daemon already running") && stdout.contains(&format!("pid {new_pid}")),
        "expected own daemon to be kept, got:\n{stdout}"
    );

    let (code, stdout, stderr) = run_bin(&new_bin, &h, &["daemon", "stop"]).await;
    assert_eq!(code, 0, "stdout:\n{stdout}\nstderr:\n{stderr}");
}
