// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Client side of a daemon's endpoint: is it up, stop it, and the operator
//! commands that ask it a question.

use std::time::{Duration, Instant};

#[cfg(target_os = "windows")]
use cua_driver_core::daemon::named_pipe_exists;
use cua_driver_core::daemon::{probe_presence, DaemonPresence, ToolGate};
use serde_json::{json, Value};

use super::claim::read_pid_file;
use super::{send_request, DaemonRequest};

/// The SDK probes the process holding the OS grants. A standalone macOS
/// bundle supplies its own identity, while embedded hosts keep theirs.
pub(super) async fn status(sdk: &cua_driver_live::SdkAdapter) -> super::DaemonResponse {
    match sdk.driver().daemon_status().await {
        Ok(status) => {
            let mut value = json!(status);
            #[cfg(target_os = "macos")]
            if crate::bundle::is_executable_inside_cuadriver_app() {
                value["bundle_id"] = json!(crate::bundle::bundle_id());
            }
            value["ready"] = json!(!status.permissions_pending);
            super::DaemonResponse::ok(value)
        }
        Err(e) => super::DaemonResponse::err(e.to_string(), 70),
    }
}

/// How long `stop` waits for a starting daemon to answer before it gives up.
const STOP_STARTING_WAIT: Duration = Duration::from_secs(10);

/// How long `stop` keeps looking when it finds no daemon. A `serve` process
/// that has just started takes a moment to reach its claim on the socket.
const STOP_ABSENT_SETTLE: Duration = Duration::from_millis(500);

#[derive(Debug, PartialEq, Eq)]
enum StopOutcome {
    Stopped,
    NotRunning(DaemonPresence),
    StillStarting,
}

/// Ask the daemon on `socket_path` to shut down. A launch that holds the lock
/// but does not answer yet is waited for, then stopped, so `stop` never says
/// "not running" while a daemon is coming up.
fn stop_daemon(
    socket_path: &str,
    starting_wait: Duration,
    absent_settle: Duration,
) -> anyhow::Result<StopOutcome> {
    let started = Instant::now();
    loop {
        let waited = started.elapsed();
        let presence = probe_presence(socket_path);
        // A daemon that does not answer yet holds the lock or still holds
        // its endpoint; an embedded daemon takes no lock.
        let not_answering = matches!(presence, DaemonPresence::Starting { .. })
            || endpoint_still_held(socket_path, &presence);
        match presence {
            DaemonPresence::Serving { .. } => break,
            _ if not_answering && waited < starting_wait => {}
            _ if not_answering => return Ok(StopOutcome::StillStarting),
            DaemonPresence::Absent | DaemonPresence::Stale { .. } if waited < absent_settle => {}
            presence => return Ok(StopOutcome::NotRunning(presence)),
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let req = DaemonRequest::new("shutdown");
    send_request(socket_path, &req)?;
    Ok(StopOutcome::Stopped)
}

/// `cua-driver stop` implementation.
pub fn run_stop_cmd(socket_path: &str) {
    match stop_daemon(socket_path, STOP_STARTING_WAIT, STOP_ABSENT_SETTLE) {
        Ok(StopOutcome::Stopped) => wait_for_release(socket_path),
        Ok(StopOutcome::NotRunning(presence)) => {
            report_not_serving(socket_path, presence);
            crate::cli::exit(1);
        }
        Ok(StopOutcome::StillStarting) => {
            eprintln!(
                "Cua Driver daemon on {socket_path} is still starting after {}s; run `cua-driver stop` again",
                STOP_STARTING_WAIT.as_secs()
            );
            crate::cli::exit(1);
        }
        Err(e) => {
            eprintln!("stop: {e}");
            crate::cli::exit(1);
        }
    }
}

/// Whether a probe that found no daemon answering still sees its endpoint
/// held: on Windows any instance of its pipe, free or busy; on Unix a socket
/// that still accepts connections, reached directly or through a symlink. An
/// embedded daemon takes no lock, so this is the only sign of one that
/// answers late.
pub(super) fn endpoint_still_held(socket_path: &str, presence: &DaemonPresence) -> bool {
    let _ = socket_path;
    match presence {
        DaemonPresence::Serving { .. } => false,
        #[cfg(unix)]
        DaemonPresence::Stale { .. } => socket_accepts(socket_path),
        #[cfg(unix)]
        DaemonPresence::Absent => {
            std::fs::metadata(socket_path).is_ok_and(|metadata| {
                std::os::unix::fs::FileTypeExt::is_socket(&metadata.file_type())
            }) && socket_accepts(socket_path)
        }
        #[cfg(target_os = "windows")]
        _ => named_pipe_exists(socket_path),
        #[cfg(not(target_os = "windows"))]
        _ => false,
    }
}

/// How often [`socket_accepts`] tries before it takes refusals as a dead
/// listener, and how long it waits between tries.
#[cfg(unix)]
const SOCKET_PROBE_ATTEMPTS: u32 = 5;

#[cfg(unix)]
const SOCKET_PROBE_INTERVAL: Duration = Duration::from_millis(100);

/// Whether something still listens on the Unix socket at `socket_path`. Only
/// refusal on every try, or a missing path, counts as no listener: macOS also
/// refuses while a live listener's accept queue is full, and any other error,
/// such as a full queue on Linux, is no proof the listener is gone. No try
/// waits on the listener.
#[cfg(unix)]
pub(super) fn socket_accepts(socket_path: &str) -> bool {
    for attempt in 0..SOCKET_PROBE_ATTEMPTS {
        match cua_driver_core::ipc::try_connect_unix(socket_path) {
            Ok(_) => return true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {}
            Err(_) => return true,
        }
        if attempt + 1 < SOCKET_PROBE_ATTEMPTS {
            std::thread::sleep(SOCKET_PROBE_INTERVAL);
        }
    }
    false
}

/// Whether the daemon has let go of `socket_path`: it no longer answers and
/// no longer has its socket bound. An exiting daemon keeps its lock a moment
/// after it removes its socket, so a held lock alone does not count. A
/// named pipe vanishes with its last server, so on Windows the pipe decides:
/// a daemon with any instance of its pipe left, free or busy, has not let go,
/// whether or not it holds a lock and even when its reply to the probe is late.
fn is_released(socket_path: &str) -> bool {
    match probe_presence(socket_path) {
        DaemonPresence::Serving { .. } => false,
        #[cfg(unix)]
        DaemonPresence::Starting { .. } => std::fs::symlink_metadata(socket_path).is_err(),
        #[cfg(unix)]
        presence @ (DaemonPresence::Stale { .. } | DaemonPresence::Absent) => {
            !endpoint_still_held(socket_path, &presence)
        }
        #[cfg(target_os = "windows")]
        DaemonPresence::Absent | DaemonPresence::Stale { .. } | DaemonPresence::Starting { .. } => {
            !named_pipe_exists(socket_path)
        }
        #[cfg(not(any(unix, target_os = "windows")))]
        DaemonPresence::Absent | DaemonPresence::Stale { .. } | DaemonPresence::Starting { .. } => {
            true
        }
    }
}

/// Poll until the daemon stops responding (up to 2 seconds); exit 1 otherwise.
pub(crate) fn wait_for_release(socket_path: &str) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if is_released(socket_path) {
            // Swift's `stop` exits silently on success (no stdout
            // line) — match that for byte-for-byte parity.
            return;
        }
        if Instant::now() >= deadline {
            eprintln!("Cua Driver daemon did not release socket within 2s");
            crate::cli::exit(1);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `cua-driver status` implementation. The PID comes from the file named by
/// `--pid-file` when given, else from the daemon serving `socket_path`.
pub fn run_status_cmd(socket_path: &str, pid_file_path: Option<&str>) {
    let presence = probe_presence(socket_path);
    if let DaemonPresence::Serving { gate, pid } = presence {
        let request = DaemonRequest::direct("authorization_status", None);
        let response = send_request(socket_path, &request);
        if let Err(error) = &response {
            eprintln!("Cua Driver daemon endpoint exists but is not reachable");
            eprintln!("  socket: {socket_path}");
            eprintln!("  error: {error}");
            #[cfg(target_os = "windows")]
            eprintln!(
                "  hint: the named pipe accepts only the Windows account that owns the daemon. \
                 Run `whoami /user` in this shell and in the interactive desktop; the SIDs must match."
            );
            crate::cli::exit(1);
        }
        println!("Cua Driver daemon is running");
        println!("  socket: {socket_path}");
        match pid_file_path {
            Some(path) => match read_pid_file(path) {
                Some(pid) => println!("  pid: {pid}"),
                None => println!("  pid: unknown (no pid file)"),
            },
            None => println!("  pid: {pid}"),
        }
        match gate {
            ToolGate::Open => println!("  tool calls: open"),
            ToolGate::PermissionsPending => println!(
                "  tool calls: waiting for permissions (every tool call returns permissions_pending; run `cua-driver permissions grant`)"
            ),
        }
        if let Ok(response) = response {
            if let Some(status) = response.result {
                if let Some(line) = format_capture_ready_status(&status) {
                    println!("  {line}");
                }
                println!(
                    "  permission mode: {} ({})",
                    status["permission_mode"].as_str().unwrap_or("invalid"),
                    status["permission_mode_source"]
                        .as_str()
                        .unwrap_or("unknown source")
                );
                println!(
                    "  user policy: configured={}, active={}, valid={}",
                    status["user_policy_configured"].as_bool().unwrap_or(false),
                    status["user_policy_active"].as_bool().unwrap_or(false),
                    status["user_policy_valid"].as_bool().unwrap_or(false),
                );
                if let Some(hash) = status["user_policy_sha256"].as_str() {
                    println!("  user policy sha256: {hash}");
                }
                println!(
                    "  managed policy: configured={}, active={}, valid={}",
                    status["managed_policy_configured"]
                        .as_bool()
                        .unwrap_or(false),
                    status["managed_policy_active"].as_bool().unwrap_or(false),
                    status["managed_policy_valid"].as_bool().unwrap_or(false),
                );
                if let Some(hash) = status["managed_policy_sha256"].as_str() {
                    println!("  managed policy sha256: {hash}");
                }
                println!(
                    "  authorization host: {} ({})",
                    status["authorization_host"]
                        .as_str()
                        .unwrap_or("unavailable"),
                    status["authorization_host_assurance"]
                        .as_str()
                        .unwrap_or("unavailable")
                );
                let grant_lines = crate::grant::format_grants_for_status(&status);
                if grant_lines.is_empty() {
                    println!("  active grants: none");
                } else {
                    println!("  active grants: {}", grant_lines.join("; "));
                }
                println!(
                    "  capability manifest: configured={}, approved_at_startup={}, valid={}",
                    status["capability_manifest_configured"]
                        .as_bool()
                        .unwrap_or(false),
                    status["capability_manifest_approved_at_startup"]
                        .as_bool()
                        .unwrap_or(false),
                    status["capability_manifest_valid"]
                        .as_bool()
                        .unwrap_or(false),
                );
                if let Some(manifest) = status["capability_manifest"].as_object() {
                    println!(
                        "  capability manifest sha256: {}",
                        manifest
                            .get("sha256")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown")
                    );
                }
            }
        }
    } else {
        report_not_serving(socket_path, presence);
        crate::cli::exit(1);
    }
}

fn format_capture_ready_status(status: &Value) -> Option<String> {
    let ready = status.get("capture_ready")?.as_bool()?;
    let reason = status.get("capture_ready_reason").and_then(Value::as_str);
    let warmup_ms = status.get("capture_warmup_ms").and_then(Value::as_u64);
    let mut details = Vec::new();
    if let Some(reason) = reason {
        details.push(reason.to_owned());
    }
    if let Some(ms) = warmup_ms {
        details.push(format!("warmup_ms={ms}"));
    }
    if details.is_empty() {
        Some(format!("capture_ready: {ready}"))
    } else {
        Some(format!("capture_ready: {ready} ({})", details.join(", ")))
    }
}

/// Explain why nothing answers on `socket_path`.
fn report_not_serving(socket_path: &str, presence: DaemonPresence) {
    match &presence {
        DaemonPresence::Starting { lock_held } => {
            eprintln!("Cua Driver daemon is starting");
            eprintln!("  socket: {socket_path}");
            eprintln!("  lock held: {}", lock_held.display());
        }
        DaemonPresence::Stale { .. } if endpoint_still_held(socket_path, &presence) => {
            eprintln!("Cua Driver daemon endpoint exists but is not answering");
            eprintln!("  socket: {socket_path}");
        }
        DaemonPresence::Stale { socket_file } => {
            eprintln!("Cua Driver daemon is not running");
            eprintln!(
                "  stale socket file: {} (the next launch clears it)",
                socket_file.display()
            );
        }
        DaemonPresence::Absent | DaemonPresence::Serving { .. } => {
            if endpoint_still_held(socket_path, &presence) {
                eprintln!("Cua Driver daemon endpoint exists but is not answering");
                eprintln!("  socket: {socket_path}");
                return;
            }
            eprintln!("Cua Driver daemon is not running");
            #[cfg(unix)]
            if std::fs::symlink_metadata(socket_path).is_ok_and(|metadata| {
                !std::os::unix::fs::FileTypeExt::is_socket(&metadata.file_type())
            }) {
                eprintln!(
                    "  {socket_path} exists and is not a socket; a launch cannot bind there until it is moved"
                );
            }
        }
    }
}

/// Ask the daemon for `method` and return its result. Exits with the daemon's
/// own refusal, or `{what} failed` when it gives none.
pub(crate) fn ask_or_exit(
    socket_path: &str,
    method: &str,
    args: Option<Value>,
    what: &str,
) -> Value {
    let (message, exit_code) = match send_request(socket_path, &DaemonRequest::direct(method, args))
    {
        Ok(response) if response.ok => return response.result.unwrap_or_default(),
        Ok(response) => (
            response.error.unwrap_or_else(|| format!("{what} failed")),
            response.exit_code.unwrap_or(1),
        ),
        Err(error) => (format!("{what} failed: {error}"), 1),
    };
    eprintln!("{message}");
    crate::cli::exit(exit_code)
}

/// `cua-driver sessions list` implementation. This is an operator surface,
/// not an MCP tool: the daemon returns only content-free lifecycle metadata
/// and redacts transport ownership to a short correlation id.
pub fn run_sessions_list_cmd(socket_path: &str, json: bool) {
    let result = ask_or_exit(socket_path, "sessions_list", None, "session listing");
    if json {
        println!("{result}");
        return;
    }
    let sessions = result["sessions"].as_array().map_or(&[][..], Vec::as_slice);
    if sessions.is_empty() {
        println!("No live sessions.");
        return;
    }
    println!("STATE\tTRANSPORT\tCLIENT\tSESSION\tOWNER\tIDLE");
    for session in sessions {
        let text = |key: &str, missing| session[key].as_str().unwrap_or(missing).to_owned();
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}s",
            text("state", "unknown"),
            text("transport", "unknown"),
            text("client_kind", "unknown"),
            text("session", "(implicit)"),
            text("owner_short_id", "unknown"),
            session["idle_seconds"].as_u64().unwrap_or(0),
        );
    }
}

/// Revoke one authorization/session scope, one runtime grant, or every live
/// scope and grant. This local control is intentionally deny-only and never
/// accepts a grant token.
pub fn run_revoke_cmd(
    socket_path: &str,
    session: Option<&str>,
    all: bool,
    grant: Option<&str>,
    browsers: &[String],
    json_out: bool,
) {
    if let Some(grant) = grant {
        crate::grant::run_revoke_grant(socket_path, grant, browsers, json_out);
        return;
    }
    let args = if all {
        json!({"all": true})
    } else {
        json!({"session": session})
    };
    let result = ask_or_exit(
        socket_path,
        "revoke_authorization",
        Some(args),
        "authorization revocation",
    );
    if json_out {
        println!("{result}");
        return;
    }
    let revoked = result["revoked"].as_u64().unwrap_or(0);
    match result["revoked_grants"].as_u64() {
        Some(grants) if grants > 0 => {
            println!("Revoked {revoked} authorization scope(s) and {grants} grant(s).")
        }
        _ => println!("Revoked {revoked} authorization scope(s)."),
    }
}

#[cfg(test)]
mod status_tests {
    use super::format_capture_ready_status;

    #[test]
    fn capture_ready_status_line_formats_reason_and_warmup_ms() {
        assert_eq!(format_capture_ready_status(&serde_json::json!({})), None);
        assert_eq!(
            format_capture_ready_status(&serde_json::json!({"capture_ready": true})).as_deref(),
            Some("capture_ready: true")
        );
        assert_eq!(
            format_capture_ready_status(&serde_json::json!({
                "capture_ready": true,
                "capture_warmup_ms": 184
            }))
            .as_deref(),
            Some("capture_ready: true (warmup_ms=184)")
        );
        assert_eq!(
            format_capture_ready_status(&serde_json::json!({
                "capture_ready": false,
                "capture_ready_reason": "warming"
            }))
            .as_deref(),
            Some("capture_ready: false (warming)")
        );
        assert_eq!(
            format_capture_ready_status(&serde_json::json!({
                "capture_ready": false,
                "capture_ready_reason": "probe_timed_out",
                "capture_warmup_ms": 10000
            }))
            .as_deref(),
            Some("capture_ready: false (probe_timed_out, warmup_ms=10000)")
        );
    }
}

#[cfg(all(test, unix))]
mod presence_tests {
    use super::{
        is_released, probe_presence, send_request, stop_daemon, DaemonPresence, DaemonRequest,
        StopOutcome, ToolGate,
    };
    use crate::serve::claim::{claim_daemon_lock, claim_socket, serving_daemon};
    use crate::serve::{run_serve, serve_claimed_socket};
    use cua_driver_core::paths::AppPaths;
    use std::time::Duration;

    fn unique_socket(tag: &str) -> String {
        format!(
            "/tmp/cua-driver-{tag}-{}-{}.sock",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        )
    }

    async fn presence(socket: &str) -> DaemonPresence {
        let socket = socket.to_owned();
        tokio::task::spawn_blocking(move || probe_presence(&socket))
            .await
            .unwrap()
    }

    async fn wait_until_serving(socket: &str) -> DaemonPresence {
        for _ in 0..250 {
            let presence = presence(socket).await;
            if matches!(presence, DaemonPresence::Serving { .. }) {
                return presence;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("daemon on {socket} never answered");
    }

    #[test]
    fn a_dead_daemons_socket_reads_as_stale_and_released() {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("driver.sock");
        let path = socket.to_str().unwrap();
        assert_eq!(probe_presence(path), DaemonPresence::Absent);

        std::fs::write(&socket, "not a socket").unwrap();
        assert_eq!(probe_presence(path), DaemonPresence::Absent);
        std::fs::remove_file(&socket).unwrap();

        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());

        assert_eq!(
            probe_presence(path),
            DaemonPresence::Stale {
                socket_file: socket.clone()
            }
        );
        assert!(is_released(path));
        // The probe released the lock it tried, so a launch can take it.
        let lock = claim_daemon_lock(&AppPaths::pipe_lock_for(path), path, Duration::ZERO).unwrap();
        assert_eq!(
            probe_presence(path),
            DaemonPresence::Starting {
                lock_held: AppPaths::pipe_lock_for(path)
            }
        );
        assert!(!is_released(path));
        drop(lock);
    }

    #[test]
    fn a_listening_socket_that_never_answers_is_held_not_stale() {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("driver.sock");
        let path = socket.to_str().unwrap();
        // An embedded daemon takes no lock and may answer late.
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert!(matches!(probe_presence(path), DaemonPresence::Stale { .. }));
        assert!(!is_released(path));
        assert_eq!(serving_daemon(path), Some(None));
        assert_eq!(
            stop_daemon(path, Duration::from_millis(300), Duration::ZERO).unwrap(),
            StopOutcome::StillStarting
        );
        crate::serve::listener::remove_stale_socket(path);
        assert!(
            socket.exists(),
            "a socket that still listens is never cleared"
        );

        drop(listener);
        assert!(is_released(path));
        assert_eq!(serving_daemon(path), None);
    }

    #[test]
    fn a_symlink_to_a_socket_that_never_answers_is_held() {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let target = directory.path().join("target.sock");
        let socket = directory.path().join("driver.sock");
        let path = socket.to_str().unwrap();
        let listener = std::os::unix::net::UnixListener::bind(&target).unwrap();
        std::os::unix::fs::symlink(&target, &socket).unwrap();
        assert_eq!(probe_presence(path), DaemonPresence::Absent);
        assert!(!is_released(path));
        assert_eq!(serving_daemon(path), Some(None));

        drop(listener);
        assert!(is_released(path));
        assert_eq!(serving_daemon(path), None);
    }

    #[test]
    fn a_fifo_at_the_lock_path_never_blocks_a_probe() {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("driver.sock");
        let path = socket.to_str().unwrap().to_owned();
        let fifo = std::ffi::CString::new(
            AppPaths::pipe_lock_for(&path)
                .into_os_string()
                .into_encoded_bytes(),
        )
        .unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let (presence_tx, presence_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = presence_tx.send(probe_presence(&path));
        });
        assert_eq!(
            presence_rx.recv_timeout(Duration::from_secs(10)).unwrap(),
            DaemonPresence::Absent
        );
    }

    /// A Unix listener with a backlog of zero, so one pending connection
    /// fills its accept queue.
    #[cfg(target_os = "linux")]
    fn listen_with_no_backlog(socket: &std::path::Path) -> std::os::fd::OwnedFd {
        use std::os::fd::FromRawFd as _;
        use std::os::unix::ffi::OsStrExt as _;
        let path = socket.as_os_str().as_bytes();
        unsafe {
            let raw = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
            assert!(raw >= 0, "socket: {}", std::io::Error::last_os_error());
            let listener = std::os::fd::OwnedFd::from_raw_fd(raw);
            let mut address: libc::sockaddr_un = std::mem::zeroed();
            address.sun_family = libc::AF_UNIX as libc::sa_family_t;
            for (slot, byte) in address.sun_path.iter_mut().zip(path) {
                *slot = libc::c_char::from_ne_bytes([*byte]);
            }
            let length = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
            assert_eq!(
                libc::bind(raw, (&address as *const libc::sockaddr_un).cast(), length),
                0,
                "bind: {}",
                std::io::Error::last_os_error()
            );
            assert_eq!(libc::listen(raw, 0), 0);
            listener
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_listener_with_a_full_accept_queue_is_held_and_never_blocks_a_probe() {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("driver.sock");
        let path = socket.to_str().unwrap();
        let listener = listen_with_no_backlog(&socket);
        let mut pending = Vec::new();
        let full = loop {
            match cua_driver_core::ipc::try_connect_unix(path) {
                Ok(stream) => pending.push(stream),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break true,
                Err(error) => panic!("connect: {error}"),
            }
            if pending.len() > 16 {
                break false;
            }
        };
        assert!(full, "the accept queue never filled");

        let started = std::time::Instant::now();
        assert!(matches!(probe_presence(path), DaemonPresence::Stale { .. }));
        assert!(!is_released(path));
        assert_eq!(serving_daemon(path), Some(None));
        crate::serve::listener::remove_stale_socket(path);
        assert!(
            socket.exists(),
            "a socket that still listens is never cleared"
        );
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "probing a full accept queue took {:?}",
            started.elapsed()
        );

        drop(pending);
        drop(listener);
        assert!(is_released(path));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_relaunch_adopts_only_the_lock_its_launcher_holds() {
        use crate::serve::claim::{adopt_inherited_socket_lock, INHERITED_SOCKET_LOCK_FD_ENV};
        use std::os::fd::AsRawFd as _;
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("driver.sock");
        let path = socket.to_str().unwrap();
        let held = claim_daemon_lock(&AppPaths::pipe_lock_for(path), path, Duration::ZERO).unwrap();
        let mut env = crate::env_vars::Overrides::new();

        // The same open file, as a relaunch inherits it.
        let inherited = unsafe { libc::dup(held.as_raw_fd()) };
        env.set(INHERITED_SOCKET_LOCK_FD_ENV, inherited.to_string());
        assert!(adopt_inherited_socket_lock(path).is_some());

        // Another open of the lock file, whose lock someone else holds.
        let foreign = std::fs::File::open(AppPaths::pipe_lock_for(path)).unwrap();
        let foreign_fd = unsafe { libc::dup(foreign.as_raw_fd()) };
        env.set(INHERITED_SOCKET_LOCK_FD_ENV, foreign_fd.to_string());
        assert!(adopt_inherited_socket_lock(path).is_none());

        // A descriptor for some other file.
        let other = tempfile::tempfile().unwrap();
        env.set(INHERITED_SOCKET_LOCK_FD_ENV, other.as_raw_fd().to_string());
        assert!(adopt_inherited_socket_lock(path).is_none());
        drop(held);
    }

    /// Run `stop` against a launch that claims the socket after `claim_after`
    /// and starts serving 300 ms after `stop` began. `stop` must wait for it,
    /// stop it, and leave nothing behind.
    async fn stop_a_launch(tag: &str, claim_after: Duration) {
        let _guard = crate::test_runtime_lock().lock().await;
        let (_driver, sdk, _calls) = crate::probe_sdk().await;
        let socket = unique_socket(tag);
        let stop = tokio::task::spawn_blocking({
            let socket = socket.clone();
            move || stop_daemon(&socket, Duration::from_secs(10), super::STOP_ABSENT_SETTLE)
        });
        tokio::time::sleep(claim_after).await;
        let lock = claim_socket(&socket).unwrap();
        assert!(matches!(
            presence(&socket).await,
            DaemonPresence::Starting { .. }
        ));
        tokio::time::sleep(Duration::from_millis(300).saturating_sub(claim_after)).await;
        assert!(!stop.is_finished(), "stop gave up on a starting daemon");
        let server = tokio::spawn({
            let socket = socket.clone();
            async move { serve_claimed_socket(sdk, &socket, None, lock, std::future::pending()).await }
        });

        assert_eq!(stop.await.unwrap().unwrap(), StopOutcome::Stopped);
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("the daemon exits after stop")
            .unwrap()
            .unwrap();
        assert_eq!(presence(&socket).await, DaemonPresence::Absent);
        let _ = std::fs::remove_file(AppPaths::pipe_lock_for(&socket));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_waits_for_a_starting_daemon_and_stops_it() {
        stop_a_launch("starting", Duration::ZERO).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_sees_a_launch_that_claims_the_socket_just_after_it_starts() {
        stop_a_launch("claiming", Duration::from_millis(150)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn presence_reports_a_permissions_pending_gate() {
        let _guard = crate::test_runtime_lock().lock().await;
        let (driver, sdk, _calls) = crate::probe_sdk().await;
        let socket = unique_socket("gate");
        driver.set_awaiting_permissions(true);
        let server = tokio::spawn({
            let socket = socket.clone();
            async move { run_serve(sdk, &socket, None).await }
        });

        assert_eq!(
            wait_until_serving(&socket).await,
            DaemonPresence::Serving {
                pid: std::process::id(),
                gate: ToolGate::PermissionsPending,
            }
        );
        driver.set_awaiting_permissions(false);
        assert_eq!(
            presence(&socket).await,
            DaemonPresence::Serving {
                pid: std::process::id(),
                gate: ToolGate::Open,
            }
        );

        let shutdown = DaemonRequest::new("shutdown");
        let socket_for_shutdown = socket.clone();
        tokio::task::spawn_blocking(move || send_request(&socket_for_shutdown, &shutdown))
            .await
            .unwrap()
            .unwrap();
        server.await.unwrap().unwrap();
        let _ = std::fs::remove_file(AppPaths::pipe_lock_for(&socket));
    }
}

#[cfg(all(test, target_os = "windows"))]
mod pipe_release_tests {
    use super::{is_released, probe_presence, stop_daemon, DaemonPresence, StopOutcome};
    use crate::serve::claim::{claim_daemon_lock, serving_daemon};
    use crate::serve::{serve_claimed_socket, PidFile};
    use cua_driver_core::paths::AppPaths;
    use std::time::Duration;
    use tokio::net::windows::named_pipe::ServerOptions;

    async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        tokio::task::spawn_blocking(f).await.unwrap()
    }

    /// Removes a test pipe's lock file from `%LOCALAPPDATA%` once the test
    /// ends. Declared before the lock, so it drops after the lock closes.
    struct RemoveLockFile(std::path::PathBuf);

    impl Drop for RemoveLockFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_daemon_whose_pipe_never_answers_has_not_released() {
        let pipe = format!(
            r"\\.\pipe\cua-driver-release-{}",
            uuid::Uuid::new_v4().simple()
        );
        let _lock_file = RemoveLockFile(AppPaths::pipe_lock_for(&pipe));
        // One instance that never answers. The first probe connects to it and
        // holds it waiting for a reply, so every later check finds it busy.
        let instance = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe)
            .unwrap();

        // An embedded daemon takes no lock.
        let probe = pipe.clone();
        assert_eq!(
            blocking(move || probe_presence(&probe)).await,
            DaemonPresence::Absent
        );
        let probe = pipe.clone();
        assert!(!blocking(move || is_released(&probe)).await);
        let probe = pipe.clone();
        assert_eq!(blocking(move || serving_daemon(&probe)).await, Some(None));
        let probe = pipe.clone();
        assert_eq!(
            blocking(move || stop_daemon(&probe, Duration::from_millis(300), Duration::ZERO))
                .await
                .unwrap(),
            StopOutcome::StillStarting
        );

        let lock =
            claim_daemon_lock(&AppPaths::pipe_lock_for(&pipe), &pipe, Duration::ZERO).unwrap();
        let probe = pipe.clone();
        assert_eq!(
            blocking(move || probe_presence(&probe)).await,
            DaemonPresence::Starting {
                lock_held: AppPaths::pipe_lock_for(&pipe)
            }
        );
        let probe = pipe.clone();
        assert!(!blocking(move || is_released(&probe)).await);

        // An exiting daemon closes its pipe a moment before it drops its lock.
        drop(instance);
        let probe = pipe.clone();
        assert!(
            blocking(move || {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while !is_released(&probe) {
                    if std::time::Instant::now() >= deadline {
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                true
            })
            .await
        );
        let probe = pipe.clone();
        assert_eq!(blocking(move || serving_daemon(&probe)).await, None);
        drop(lock);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_launch_never_serves_beside_a_pipe_taken_after_its_check() {
        let _guard = crate::test_runtime_lock().lock().await;
        let (_driver, sdk, _calls) = crate::probe_sdk().await;
        let pipe = format!(
            r"\\.\pipe\cua-driver-late-{}",
            uuid::Uuid::new_v4().simple()
        );
        let _lock_file = RemoveLockFile(AppPaths::pipe_lock_for(&pipe));
        // The launch found nothing and claimed its lock; a lockless embedded
        // daemon then takes the name before the launch binds.
        let lock =
            claim_daemon_lock(&AppPaths::pipe_lock_for(&pipe), &pipe, Duration::ZERO).unwrap();
        let _embedded = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe)
            .unwrap();
        // The PID file names the daemon that holds the pipe.
        let pid_dir = tempfile::tempdir().unwrap();
        let pid_file = pid_dir.path().join("daemon.pid");
        std::fs::write(&pid_file, "4242").unwrap();
        let error = tokio::time::timeout(
            Duration::from_secs(10),
            serve_claimed_socket(
                sdk,
                &pipe,
                Some(&PidFile::At(pid_file.to_str().unwrap().to_owned())),
                Some(lock),
                std::future::pending(),
            ),
        )
        .await
        .expect("the launch gives up at once")
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("is already held by another process"),
            "{error}"
        );
        assert_eq!(std::fs::read_to_string(&pid_file).unwrap(), "4242");
    }
}
