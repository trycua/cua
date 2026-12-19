// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! End-to-end tests for configurable session / isolated browser idle TTL
//! (`--session-idle-ttl-secs` and `CUA_DRIVER_SESSION_IDLE_TTL_SECS`, #9541).

#![cfg(any(unix, target_os = "windows"))]

use cua_driver_testkit::{spawn_in_job, ChildReaper};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(20);
const STARTUP_AUTHORIZATION_EXIT: i32 = if cfg!(target_os = "macos") { 64 } else { 1 };

fn driver_cmd(home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cua-driver"));
    command
        .args(args)
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false")
        .env("CUA_DRIVER_RS_PERMISSIONS_GATE", "0")
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("LOCALAPPDATA", home)
        .env("XDG_STATE_HOME", home)
        .env("CUA_DRIVER_HOME", home)
        .env("CUA_DRIVER_LOCAL_HOME", home)
        .env("CUA_DRIVER_RS_HOME", home)
        .env_remove("CUA_DRIVER_SESSION_IDLE_TTL_SECS")
        .env_remove("CUA_DRIVER_RS_SESSION_IDLE_TTL_SECS");
    command
}

fn run_finite(home: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut command = driver_cmd(home, args);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_env {
        command.env(k, v);
    }
    let mut child = spawn_in_job(&mut command).expect("spawn cua-driver");
    let deadline = Instant::now() + BOUND;
    while child.try_wait().expect("poll cua-driver").is_none() {
        assert!(
            Instant::now() < deadline,
            "{args:?} did not exit within {BOUND:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().expect("collect cua-driver output")
}

fn endpoint(directory: &tempfile::TempDir, name: &str) -> String {
    #[cfg(not(unix))]
    let _ = directory;
    #[cfg(unix)]
    return directory.path().join(name).display().to_string();
    #[cfg(target_os = "windows")]
    return format!(r"\\.\pipe\cua-idle-ttl-{name}-{}", std::process::id());
}

fn temp_socket_dir() -> tempfile::TempDir {
    #[cfg(unix)]
    {
        tempfile::Builder::new()
            .prefix("cua-ttl-")
            .tempdir_in("/tmp")
            .unwrap()
    }
    #[cfg(not(unix))]
    {
        tempfile::tempdir().unwrap()
    }
}

struct McpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpClient {
    fn spawn(home: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Self {
        let mut command = driver_cmd(home, args);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in extra_env {
            command.env(k, v);
        }
        let mut child = spawn_in_job(&mut command).expect("spawn mcp client");
        let stdin = child.stdin.take().expect("mcp stdin");
        let stdout = BufReader::new(child.stdout.take().expect("mcp stdout"));
        let mut client = Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        };
        let init = client.request("initialize", json!({}));
        assert!(init.get("result").is_some(), "initialize failed: {init}");
        client
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        writeln!(self.stdin, "{payload}").expect("write mcp request");
        self.stdin.flush().expect("flush mcp request");
        let mut line = String::new();
        loop {
            line.clear();
            let read = self.stdout.read_line(&mut line).expect("read mcp response");
            assert!(read > 0, "MCP process closed stdout unexpectedly");
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let message: Value = serde_json::from_str(trimmed).expect("valid JSON-RPC line");
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                return message;
            }
        }
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        let response = self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
            }),
        );
        assert!(
            response.get("error").is_none(),
            "JSON-RPC error calling {name}: {response}"
        );
        response["result"].clone()
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Ok(pid) = i32::try_from(self.child.id()) {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_daemon(
    home: &Path,
    socket: &str,
    extra_args: &[&str],
    extra_env: &[(&str, &str)],
    reaper: &mut ChildReaper,
) {
    let mut args = vec![
        "serve",
        "--socket",
        socket,
        "--no-overlay",
        "--no-permissions-gate",
    ];
    args.extend_from_slice(extra_args);
    let mut command = driver_cmd(home, &args);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, v) in extra_env {
        command.env(k, v);
    }
    reaper.push(spawn_in_job(&mut command).expect("spawn cua-driver serve"));
    let deadline = Instant::now() + BOUND;
    while run_finite(home, &["status", "--socket", socket], &[])
        .status
        .code()
        != Some(0)
    {
        assert!(
            Instant::now() < deadline,
            "daemon never became ready on {socket}"
        );
        std::thread::sleep(Duration::from_millis(80));
    }
}

#[test]
fn serve_default_cli_env_and_precedence_for_session_idle_ttl() {
    let home = tempfile::tempdir().unwrap();
    let sockets = temp_socket_dir();
    let mut reaper = ChildReaper::new();

    // 1. Built-in default: 300s.
    let sock_default = endpoint(&sockets, "default.sock");
    spawn_daemon(home.path(), &sock_default, &[], &[], &mut reaper);
    let status = run_finite(home.path(), &["status", "--socket", &sock_default], &[]);
    assert_eq!(status.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(
        stdout.contains("session idle TTL: 300s (built_in_default)"),
        "unexpected default status:\n{stdout}"
    );

    // 2. Custom CLI flag on `serve`: 1800s. Also verify MCP get_session & `sessions list --json`.
    let sock_cli = endpoint(&sockets, "cli.sock");
    spawn_daemon(
        home.path(),
        &sock_cli,
        &["--session-idle-ttl-secs", "1800"],
        &[],
        &mut reaper,
    );
    let status = run_finite(home.path(), &["status", "--socket", &sock_cli], &[]);
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(
        stdout.contains("session idle TTL: 1800s (trusted_startup_configuration)"),
        "unexpected CLI status:\n{stdout}"
    );

    let mut client = McpClient::spawn(home.path(), &["mcp", "--socket", &sock_cli], &[]);
    let started = client.call_tool("start_session", json!({"session": "ttl-cli-run"}));
    assert_ne!(started["isError"].as_bool(), Some(true), "{started}");
    let got = client.call_tool("get_session", json!({"session": "ttl-cli-run"}));
    assert_ne!(got["isError"].as_bool(), Some(true), "{got}");
    let expires_in = got["structuredContent"]["expires_in_seconds"]
        .as_u64()
        .expect("expires_in_seconds");
    assert!(
        (1700..=1800).contains(&expires_in),
        "expected expires_in_seconds near 1800, got {expires_in}: {got}"
    );

    let listed = run_finite(
        home.path(),
        &["sessions", "list", "--socket", &sock_cli, "--json"],
        &[],
    );
    assert_eq!(listed.status.code(), Some(0));
    let listed_json: Value = serde_json::from_slice(&listed.stdout).expect("sessions json");
    let listed_expires = listed_json["sessions"][0]["expires_in_seconds"]
        .as_u64()
        .expect("operator expires_in_seconds");
    assert!(
        (1700..=1800).contains(&listed_expires),
        "expected operator expires_in_seconds near 1800, got {listed_expires}: {listed_json}"
    );
    drop(client);

    // 3. Env var CUA_DRIVER_SESSION_IDLE_TTL_SECS=1200.
    let sock_env = endpoint(&sockets, "env.sock");
    spawn_daemon(
        home.path(),
        &sock_env,
        &[],
        &[("CUA_DRIVER_SESSION_IDLE_TTL_SECS", "1200")],
        &mut reaper,
    );
    let status = run_finite(home.path(), &["status", "--socket", &sock_env], &[]);
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(
        stdout.contains("session idle TTL: 1200s (trusted_startup_configuration)"),
        "unexpected env status:\n{stdout}"
    );

    // 4. CLI flag overrides env var (even when env var is invalid/different).
    let sock_override = endpoint(&sockets, "override.sock");
    spawn_daemon(
        home.path(),
        &sock_override,
        &["--session-idle-ttl-secs=2400"],
        &[("CUA_DRIVER_SESSION_IDLE_TTL_SECS", "99999")],
        &mut reaper,
    );
    let status = run_finite(home.path(), &["status", "--socket", &sock_override], &[]);
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(
        stdout.contains("session idle TTL: 2400s (trusted_startup_configuration)"),
        "unexpected CLI-override status:\n{stdout}"
    );
}

#[test]
fn invalid_session_idle_ttl_is_rejected_on_serve_and_direct_mcp() {
    let home = tempfile::tempdir().unwrap();
    let sockets = temp_socket_dir();

    for invalid in ["0", "28801", "-5", "abc", ""] {
        let sock = endpoint(&sockets, &format!("bad-cli-{}", invalid.len()));
        let output = run_finite(
            home.path(),
            &[
                "serve",
                "--socket",
                &sock,
                "--no-overlay",
                "--no-permissions-gate",
                &format!("--session-idle-ttl-secs={invalid}"),
            ],
            &[],
        );
        assert_eq!(
            output.status.code(),
            Some(STARTUP_AUTHORIZATION_EXIT),
            "serve CLI should reject '{invalid}': {}",
            String::from_utf8_lossy(&output.stderr)
        );
        #[cfg(unix)]
        assert!(
            !Path::new(&sock).exists(),
            "daemon bound socket before rejecting invalid TTL '{invalid}'"
        );

        let env_sock = endpoint(&sockets, &format!("bad-env-{}", invalid.len()));
        let env_output = run_finite(
            home.path(),
            &[
                "serve",
                "--socket",
                &env_sock,
                "--no-overlay",
                "--no-permissions-gate",
            ],
            &[("CUA_DRIVER_SESSION_IDLE_TTL_SECS", invalid)],
        );
        assert_eq!(
            env_output.status.code(),
            Some(STARTUP_AUTHORIZATION_EXIT),
            "serve env should reject '{invalid}': {}",
            String::from_utf8_lossy(&env_output.stderr)
        );
        #[cfg(unix)]
        assert!(
            !Path::new(&env_sock).exists(),
            "daemon bound socket before rejecting invalid env TTL '{invalid}'"
        );

        let mcp_cli = run_finite(
            home.path(),
            &[
                "mcp",
                "--direct",
                &format!("--session-idle-ttl-secs={invalid}"),
            ],
            &[],
        );
        assert_eq!(
            mcp_cli.status.code(),
            Some(1),
            "mcp --direct CLI should reject '{invalid}': {}",
            String::from_utf8_lossy(&mcp_cli.stderr)
        );

        let mcp_env = run_finite(
            home.path(),
            &["mcp", "--direct"],
            &[("CUA_DRIVER_SESSION_IDLE_TTL_SECS", invalid)],
        );
        assert_eq!(
            mcp_env.status.code(),
            Some(1),
            "mcp --direct env should reject '{invalid}': {}",
            String::from_utf8_lossy(&mcp_env.stderr)
        );
    }

    // Daemon-backed `mcp --socket` refuses `--session-idle-ttl-secs` with a clear hint.
    let sock = endpoint(&sockets, "proxy.sock");
    let proxy = run_finite(
        home.path(),
        &["mcp", "--socket", &sock, "--session-idle-ttl-secs", "1800"],
        &[],
    );
    assert_eq!(proxy.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&proxy.stderr);
    assert!(
        stderr.contains("cua-driver serve --session-idle-ttl-secs"),
        "expected helpful hint in stderr: {stderr}"
    );
}

#[test]
fn direct_mcp_custom_ttl_sweeper_evicts_idle_session() {
    let home = tempfile::tempdir().unwrap();
    let mut client = McpClient::spawn(
        home.path(),
        &["mcp", "--direct", "--session-idle-ttl-secs", "1"],
        &[],
    );

    let started = client.call_tool("start_session", json!({"session": "short-lived"}));
    assert_ne!(started["isError"].as_bool(), Some(true), "{started}");

    let active = client.call_tool("get_session", json!({"session": "short-lived"}));
    assert_ne!(active["isError"].as_bool(), Some(true), "{active}");
    let expires_in = active["structuredContent"]["expires_in_seconds"]
        .as_u64()
        .expect("expires_in_seconds");
    assert!(
        expires_in <= 1,
        "expected expires_in_seconds <= 1, got {expires_in}: {active}"
    );

    // Wait for the background sweeper to evict the 1s idle session.
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        std::thread::sleep(Duration::from_millis(250));
        let probed = client.call_tool("get_session", json!({"session": "short-lived"}));
        if probed["isError"].as_bool() == Some(true)
            && probed["structuredContent"]["code"].as_str() == Some("session_not_started")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "session was not evicted by sweeper under --session-idle-ttl-secs 1: {probed}"
        );
    }
}

#[test]
fn direct_mcp_bounded_manifest_strictly_narrows_configured_ttl() {
    let home = tempfile::tempdir().unwrap();

    // Case 1: Configured 1800s + bounded manifest idle_timeout 10m (600s) -> narrowed to 600s.
    let narrow_manifest = home.path().join("narrow.yaml");
    std::fs::write(
        &narrow_manifest,
        "version: 3\nexpires_after: 1h\nidle_timeout: 10m\nallow:\n  tools: [start_session, get_session]\n",
    )
    .unwrap();
    let mut narrow_client = McpClient::spawn(
        home.path(),
        &["mcp", "--direct", "--session-idle-ttl-secs", "1800"],
        &[
            ("CUA_DRIVER_PERMISSION_MODE", "bounded"),
            (
                "CUA_DRIVER_CAPABILITY_MANIFEST_FILE",
                narrow_manifest.to_str().unwrap(),
            ),
            ("CUA_DRIVER_CAPABILITY_MANIFEST_APPROVED", "1"),
        ],
    );
    let started = narrow_client.call_tool("start_session", json!({"session": "bounded-narrow"}));
    assert_ne!(started["isError"].as_bool(), Some(true), "{started}");
    let got = narrow_client.call_tool("get_session", json!({"session": "bounded-narrow"}));
    assert_ne!(got["isError"].as_bool(), Some(true), "{got}");
    let expires_in = got["structuredContent"]["expires_in_seconds"]
        .as_u64()
        .expect("expires_in_seconds");
    assert!(
        (550..=600).contains(&expires_in),
        "expected manifest idle_timeout (600s) to narrow 1800s TTL, got {expires_in}: {got}"
    );
    drop(narrow_client);

    // Case 2: Default 300s + bounded manifest idle_timeout 30m (1800s) -> stays capped at 300s (never widens).
    let wide_manifest = home.path().join("wide.yaml");
    std::fs::write(
        &wide_manifest,
        "version: 3\nexpires_after: 1h\nidle_timeout: 30m\nallow:\n  tools: [start_session, get_session]\n",
    )
    .unwrap();
    let mut wide_client = McpClient::spawn(
        home.path(),
        &["mcp", "--direct"],
        &[
            ("CUA_DRIVER_PERMISSION_MODE", "bounded"),
            (
                "CUA_DRIVER_CAPABILITY_MANIFEST_FILE",
                wide_manifest.to_str().unwrap(),
            ),
            ("CUA_DRIVER_CAPABILITY_MANIFEST_APPROVED", "1"),
        ],
    );
    let started = wide_client.call_tool("start_session", json!({"session": "bounded-wide"}));
    assert_ne!(started["isError"].as_bool(), Some(true), "{started}");
    let got = wide_client.call_tool("get_session", json!({"session": "bounded-wide"}));
    assert_ne!(got["isError"].as_bool(), Some(true), "{got}");
    let expires_in = got["structuredContent"]["expires_in_seconds"]
        .as_u64()
        .expect("expires_in_seconds");
    assert!(
        (250..=300).contains(&expires_in),
        "manifest idle_timeout (1800s) must never widen default 300s TTL, got {expires_in}: {got}"
    );
}

#[test]
fn manifest_and_help_expose_session_idle_ttl_flag() {
    let home = tempfile::tempdir().unwrap();

    let manifest_out = run_finite(home.path(), &["manifest"], &[]);
    assert_eq!(manifest_out.status.code(), Some(0));
    let manifest: Value = serde_json::from_slice(&manifest_out.stdout).expect("manifest json");
    for subcommand in ["serve", "mcp"] {
        let entry = manifest["subcommands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["name"] == subcommand)
            .unwrap_or_else(|| panic!("missing subcommand {subcommand}"));
        assert!(
            entry["args"]
                .as_array()
                .unwrap()
                .iter()
                .any(|arg| arg["name"] == "--session-idle-ttl-secs"),
            "{subcommand} missing --session-idle-ttl-secs in manifest: {entry}"
        );
    }

    for help_args in [
        &["--help"][..],
        &["serve", "--help"][..],
        &["mcp", "--help"][..],
    ] {
        let out = run_finite(home.path(), help_args, &[]);
        assert_eq!(out.status.code(), Some(0));
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.contains("--session-idle-ttl-secs"),
            "{help_args:?} missing --session-idle-ttl-secs:\n{text}"
        );
    }
}
