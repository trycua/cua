// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A keyboard and mouse for a test that plays the user, which is not the
//! daemon under test.
//!
//! The driver's user-activity gate (`platform-macos` `user_gate`) does not
//! count events the daemon itself posted at the HID tap as the user's: its own
//! foreground typing must not make it wait on itself. A test that plays the
//! user through the daemon it is testing therefore plays a user the gate cannot
//! see. The test process cannot post input itself (only the installed, TCC
//! authorized app can), so the simulated user is a second instance of that
//! installed app: another process with its own socket, PID file and state home,
//! sharing the app's Accessibility grant. Its events reach the HID system state
//! from outside the daemon under test, exactly as a person's would.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::McpDriver;

/// A second instance of the installed driver app that stands in for the user's
/// hardware. Stopped on drop.
pub struct SimulatedUser {
    binary: PathBuf,
    socket: String,
    _home: tempfile::TempDir,
    _socket_dir: tempfile::TempDir,
}

fn installed_binary() -> PathBuf {
    let binary = PathBuf::from(std::env::var_os("CUA_E2E_INSTALLED_DRIVER_BIN").expect(
        "CUA_E2E_INSTALLED_DRIVER_BIN must identify the installed, TCC-authorized app: the \
         simulated user's input comes from a second instance of it",
    ));
    assert!(binary.is_file(), "installed Driver is missing: {binary:?}");
    // The runners export a symlink; the daemon launches from the app bundle it
    // points to.
    std::fs::canonicalize(&binary)
        .unwrap_or_else(|error| panic!("resolve installed Driver {binary:?}: {error}"))
}

impl SimulatedUser {
    /// Start the simulated user's daemon and wait until it answers.
    pub fn start() -> Self {
        let binary = installed_binary();
        let app = binary
            .ancestors()
            .nth(3)
            .filter(|path| path.extension().is_some_and(|ext| ext == "app"))
            .unwrap_or_else(|| panic!("installed Driver is not inside an app bundle: {binary:?}"))
            .to_path_buf();
        let home = tempfile::Builder::new()
            .prefix("cua-user-home-")
            .tempdir()
            .expect("create the simulated user's state home");
        // Unix socket paths are short on macOS.
        let socket_dir = tempfile::Builder::new()
            .prefix("cua-u-")
            .tempdir_in("/tmp")
            .expect("create the simulated user's socket directory");
        let socket = socket_dir.path().join("d.sock").display().to_string();
        let pid_file = socket_dir.path().join("d.pid").display().to_string();
        let log = home.path().join("daemon.log");
        let status = Command::new("open")
            .args(["-n", "-g"])
            .arg("--env")
            .arg(format!("CUA_DRIVER_RS_HOME={}", home.path().display()))
            .args(["--env", "CUA_DRIVER_RS_TELEMETRY_ENABLED=false"])
            .arg("--stderr")
            .arg(&log)
            .arg(&app)
            .args(["--args", "--socket", &socket, "--pid-file", &pid_file])
            .args([
                "serve",
                "--permission-mode",
                "unrestricted",
                "--dangerously-bypass-approvals",
                "--no-permissions-gate",
                "--no-overlay",
            ])
            .status()
            .expect("launch the simulated user's driver instance");
        assert!(status.success(), "open failed for {app:?}: {status}");
        let user = Self {
            binary,
            socket,
            _home: home,
            _socket_dir: socket_dir,
        };
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            let output = Command::new(&user.binary)
                .args(["--socket", &user.socket, "status"])
                .stdin(Stdio::null())
                .output();
            if output.as_ref().is_ok_and(|output| {
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout)
                        .contains("permission mode: unrestricted")
            }) {
                return user;
            }
            assert!(
                Instant::now() < deadline,
                "the simulated user's driver did not become ready: status={:?} log={}",
                output.map(|output| String::from_utf8_lossy(&output.stdout).into_owned()),
                std::fs::read_to_string(&log).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// A new unrecorded client of the simulated user's daemon. Its desktop
    /// scope input posts at the HID tap from this process, not the daemon under
    /// test.
    pub fn hands(&self) -> McpDriver {
        McpDriver::spawn_daemon_proxy_unrecorded(&self.socket)
            .expect("connect to the simulated user's driver")
    }

    /// The simulated user's daemon socket.
    pub fn socket(&self) -> &str {
        &self.socket
    }
}

impl Drop for SimulatedUser {
    fn drop(&mut self) {
        let _ = Command::new(&self.binary)
            .args(["--socket", &self.socket, "stop"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}
