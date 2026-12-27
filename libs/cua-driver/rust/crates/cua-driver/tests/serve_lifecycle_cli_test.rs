// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver serve` outlives failed accepts and shuts down cleanly on a
//! termination signal.

#![cfg(unix)]

use cua_driver_testkit::{socket_tempdir, spawn_in_job};
use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(10);

struct Daemon {
    child: Child,
    reaped: bool,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if !self.reaped {
            if let Ok(pid) = libc::pid_t::try_from(self.child.id()) {
                if pid > 1 && unsafe { libc::getpgid(pid) } == pid {
                    unsafe {
                        libc::kill(-pid, libc::SIGKILL);
                    }
                }
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.reaped = true;
        }
    }
}

impl Daemon {
    fn exit_status(&mut self) -> Option<ExitStatus> {
        let status = self.child.try_wait().expect("poll the daemon");
        if status.is_some() {
            self.reaped = true;
        }
        status
    }

    fn signal_and_wait(&mut self, signal: libc::c_int) -> ExitStatus {
        assert!(!self.reaped, "cannot signal an already-reaped daemon");
        let pid = libc::pid_t::try_from(self.child.id()).unwrap();
        assert!(pid > 1, "refusing to signal non-process pid {pid}");
        assert_eq!(
            unsafe { libc::kill(pid, signal) },
            0,
            "send signal {signal} to pid {pid}: {}",
            std::io::Error::last_os_error()
        );
        let deadline = Instant::now() + BOUND;
        loop {
            if let Some(status) = self.exit_status() {
                return status;
            }
            assert!(Instant::now() < deadline, "still running after {signal}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn driver(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cua-driver"));
    command
        .stdin(Stdio::null())
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false")
        // Serve in this process instead of a disclaimed macOS child, so the
        // spawned child's PID is the daemon's PID.
        .env("CUA_DRIVER_RS_RESPONSIBILITY_DISCLAIMED", "1")
        .env_remove("CUA_DRIVER_CAPABILITY_MANIFEST_FILE")
        .env_remove("CUA_DRIVER_ENVELOPE_PERMISSION_MODE")
        .env_remove("CUA_DRIVER_RS_MCP_HTTP_PORT")
        .env("HOME", home)
        .env("XDG_STATE_HOME", home)
        .env("CUA_DRIVER_HOME", home)
        .env("CUA_DRIVER_LOCAL_HOME", home)
        .env("CUA_DRIVER_RS_HOME", home);
    command
}

fn serve(
    home: &Path,
    socket: &Path,
    pid_file: &Path,
    configure: impl FnOnce(&mut Command),
) -> Daemon {
    let mut serve = driver(home);
    serve
        .arg("serve")
        .arg("--socket")
        .arg(socket)
        .arg("--pid-file")
        .arg(pid_file)
        .args(["--no-overlay", "--no-permissions-gate"])
        .stdout(Stdio::null())
        .stderr(if std::env::var_os("CUA_TEST_DRIVER_STDERR").is_some() {
            Stdio::inherit()
        } else {
            Stdio::null()
        });
    configure(&mut serve);
    let mut daemon = Daemon {
        child: spawn_in_job(&mut serve).expect("spawn source-built daemon"),
        reaped: false,
    };
    let deadline = Instant::now() + BOUND;
    while !answers_status(home, socket) {
        if let Some(status) = daemon.exit_status() {
            panic!("daemon exited before serving: {status}");
        }
        assert!(Instant::now() < deadline, "daemon never served {socket:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
    daemon
}

fn answers_status(home: &Path, socket: &Path) -> bool {
    driver(home)
        .arg("status")
        .arg("--socket")
        .arg(socket)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn answers_http(port: u16) -> bool {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    let mut response = Vec::new();
    stream.set_read_timeout(Some(BOUND)).is_ok()
        && stream
            .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .is_ok()
        && stream.read_to_end(&mut response).is_ok()
        && response.starts_with(b"HTTP/1.1 ")
}

fn limit_descriptors(command: &mut Command, limit: libc::rlim_t) {
    unsafe {
        command.pre_exec(move || {
            let mut current = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut current) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let updated = libc::rlimit {
                rlim_cur: limit.min(current.rlim_max),
                rlim_max: current.rlim_max,
            };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &updated) == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }
}

#[test]
fn exhausted_descriptors_do_not_stop_the_daemon_or_its_http_listener() {
    const DESCRIPTOR_LIMIT: libc::rlim_t = 128;
    let home = socket_tempdir().unwrap();
    let socket = home.path().join("d.sock");
    let http_port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .unwrap()
        .port();
    let mut daemon = serve(home.path(), &socket, &home.path().join("d.pid"), |serve| {
        limit_descriptors(serve, DESCRIPTOR_LIMIT);
        serve.env("CUA_DRIVER_ENVELOPE_HTTP_PORT", http_port.to_string());
    });

    // As many connections as descriptors: accept fails with EMFILE while the
    // rest wait in the listen backlog. macOS refuses connects while that
    // backlog is full, so a refused connect is retried.
    let mut connections = Vec::new();
    let deadline = Instant::now() + BOUND;
    while connections.len() < DESCRIPTOR_LIMIT as usize && daemon.exit_status().is_none() {
        match UnixStream::connect(&socket) {
            Ok(connection) => connections.push(connection),
            Err(error) => {
                assert!(Instant::now() < deadline, "connect to the daemon: {error}");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    let http_connections: Vec<_> = (0..8)
        .map(|_| TcpStream::connect(("127.0.0.1", http_port)).expect("connect to the HTTP port"))
        .collect();
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(
        daemon.exit_status(),
        None,
        "the daemon exited while descriptors ran out"
    );
    drop(connections);
    drop(http_connections);

    let deadline = Instant::now() + BOUND;
    while !(answers_status(home.path(), &socket) && answers_http(http_port)) {
        assert!(
            Instant::now() < deadline,
            "the daemon or its HTTP listener stopped answering after descriptors ran out"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn sigterm_shuts_the_daemon_down_and_removes_its_socket_and_pid_file() {
    let home = socket_tempdir().unwrap();
    let socket = home.path().join("d.sock");
    let pid_file = home.path().join("d.pid");
    let mut daemon = serve(home.path(), &socket, &pid_file, |_| {});
    assert!(pid_file.exists());

    let status = daemon.signal_and_wait(libc::SIGTERM);
    assert!(
        status.success(),
        "daemon did not shut down cleanly on SIGTERM: {status}"
    );
    assert!(!socket.exists(), "SIGTERM left the socket file behind");
    assert!(!pid_file.exists(), "SIGTERM left the pid file behind");
}

#[cfg(target_os = "macos")]
#[test]
fn sigterm_to_a_relaunching_serve_stops_the_relaunched_daemon() {
    let home = socket_tempdir().unwrap();
    let socket = home.path().join("d.sock");
    let pid_file = home.path().join("d.pid");
    let mut launcher = serve(home.path(), &socket, &pid_file, |serve| {
        serve.env_remove("CUA_DRIVER_RS_RESPONSIBILITY_DISCLAIMED");
    });
    let daemon_pid: libc::pid_t = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(daemon_pid > 1, "unexpected daemon pid {daemon_pid}");
    assert_ne!(
        daemon_pid,
        libc::pid_t::try_from(launcher.child.id()).unwrap(),
        "serve did not relaunch itself as a disclaimed child"
    );

    let status = launcher.signal_and_wait(libc::SIGTERM);
    let probe = unsafe { libc::kill(daemon_pid, 0) };
    let probe_err = std::io::Error::last_os_error();
    if probe == 0 && daemon_pid > 1 {
        unsafe {
            libc::kill(daemon_pid, libc::SIGKILL);
        }
    }
    assert_eq!(
        probe, -1,
        "the relaunched daemon (pid {daemon_pid}) outlived its launcher"
    );
    assert_eq!(
        probe_err.raw_os_error(),
        Some(libc::ESRCH),
        "unexpected error probing relaunched daemon (pid {daemon_pid}): {probe_err}"
    );
    assert!(
        status.success(),
        "launcher did not mirror a clean shutdown: {status}"
    );
    assert!(!socket.exists(), "SIGTERM left the socket file behind");
    assert!(!pid_file.exists(), "SIGTERM left the pid file behind");
}
