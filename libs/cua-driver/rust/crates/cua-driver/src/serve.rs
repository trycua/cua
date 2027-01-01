// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Local daemon server and client for `cua-driver serve`/`stop`/`status`.
//!
//! The peer-authenticated socket or named pipe speaks ipc::lanes. Released
//! CLI and SDK clients may send the following JSON lines without negotiation.
//!
//! Request shapes:
//!   {"method":"call","name":"<tool>","args":{...}}
//!   {"method":"list"}
//!   {"method":"describe","name":"<tool>"}
//!   {"method":"shutdown"}
//!
//! Response shapes:
//!   {"ok":true,"result":...}
//!   {"ok":false,"error":"...","exit_code":1}
//!
//! The socket file is at:
//!   macOS  — ~/Library/Caches/cua-driver/cua-driver.sock
//!   Linux  — ~/.cache/cua-driver/cua-driver.sock
//!   Windows — \\.\pipe\cua-driver
//!
//! Source-installed local builds use the corresponding `cua-driver-local`
//! namespace on every platform.
//!
//! `claim` reserves the endpoint, `listener` binds it and authenticates
//! clients, `connection` answers their requests, `grants` confirms live
//! authorization grants, and `control` holds the client commands.

mod claim;
mod connection;
mod control;
mod grants;
mod listener;

use std::future::{pending, Future};
use std::sync::Arc;
use std::time::Duration;

#[cfg(target_os = "macos")]
pub use claim::INHERITED_SOCKET_LOCK_FD_ENV;
pub use claim::{claim_socket_for_launch, PidFile};
#[cfg(target_os = "macos")]
/// Mark whether the macOS first-launch gate is still waiting for TCC grants.
/// The daemon socket and lifecycle diagnostics remain reachable, but the
/// runtime refuses every tool call with `permissions_pending` until fresh
/// child-process probes confirm grants.
pub fn set_permission_gate_pending(driver: &cua_driver_sdk::CuaDriver, pending: bool) {
    driver.set_awaiting_permissions(pending);
}

#[cfg(target_os = "macos")]
/// Settle the gate after its interactive phase. A pass opens tool calls now.
/// A timeout keeps them gated while `wait_after_timeout` keeps polling on its
/// own thread, so a later grant opens them without a restart.
pub fn settle_permission_gate(
    driver: Arc<cua_driver_sdk::CuaDriver>,
    gate_passed: bool,
    wait_after_timeout: impl FnOnce() -> anyhow::Result<()> + Send + 'static,
) -> Option<std::thread::JoinHandle<()>> {
    if gate_passed {
        set_permission_gate_pending(&driver, false);
        return None;
    }
    let poll = std::thread::Builder::new()
        .name("cua-permissions-poll".into())
        .spawn(move || {
            if wait_after_timeout().is_ok() {
                set_permission_gate_pending(&driver, false);
            }
        })
        .expect("spawn permissions poll thread");
    Some(poll)
}

pub(crate) use control::{ask_or_exit, wait_for_release};
pub use control::{run_revoke_cmd, run_sessions_list_cmd, run_status_cmd, run_stop_cmd};
pub use cua_driver_core::daemon::{
    is_daemon_listening, send_request, DaemonRequest, DaemonResponse,
};

use cua_driver_live::SdkAdapter;

/// Returns the platform default socket/pipe path.
pub fn default_socket_path() -> String {
    crate::bundle::app_paths().socket
}

/// `cua-driver serve` implementation, on a socket [`claim_socket_for_launch`]
/// claimed.
pub fn run_serve_cmd(
    driver: Arc<cua_driver_sdk::CuaDriver>,
    socket_path: &str,
    pid_file: PidFile,
    socket_lock: Option<std::fs::File>,
) {
    let socket_path = socket_path.to_owned();

    // Session-0 warning banner (Windows). The daemon runs fine in services
    // / SSH contexts for tools that don't touch the desktop, but every
    // window-driving tool (click, type_text, get_window_state, get_desktop_state,
    // list_windows, launch_app for UWP) will fail or return empty when
    // invoked from this daemon. Surfacing this at startup saves users
    // hours of debugging tools that are working as designed.
    #[cfg(target_os = "windows")]
    {
        if matches!(platform_windows::diagnostics::current_session_id(), Some(0),) {
            eprintln!(
                "WARNING: cua-driver serve is starting in Session 0 (services). \
                 Window-driving tools — click, type_text, get_window_state, \
                 get_desktop_state, list_windows, and UWP launches — need an \
                 attached interactive desktop and will fail or return empty \
                 here. Re-run from an interactive logon (RDP, console, or a \
                 scheduled task in the user's session) for the GUI tools to \
                 function. Non-GUI tools (list_apps for Win32, get_config, \
                 doctor, etc.) work normally."
            );
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    let sdk = match rt.block_on(SdkAdapter::load(driver)) {
        Ok(sdk) => sdk,
        Err(error) => {
            eprintln!("cua-driver serve error: {error}");
            std::process::exit(1);
        }
    };
    let result = rt.block_on(async {
        let termination = termination_signal()
            .map_err(|error| anyhow::anyhow!("watch termination signals: {error}"))?;
        serve_claimed_socket(sdk, &socket_path, Some(&pid_file), socket_lock, termination).await
    });
    rt.shutdown_timeout(Duration::from_secs(30));
    cua_driver_core::session::release_process_state_for_shutdown();
    if let Err(e) = result {
        eprintln!("cua-driver serve error: {e}");
        std::process::exit(1);
    }
}

/// Refresh at each admission and at the post-prompt check. All accepted
/// connections see the same revision, including a deny-all revision while
/// an editor has left the floor missing, unreadable or incomplete.
fn watch_floor(permissions: &cua_driver_core::driver::Permissions, path: std::path::PathBuf) {
    let cached = std::sync::Mutex::new(permissions.floor());
    permissions.set_floor(Arc::new(move || {
        let mut floor = cached.lock().unwrap();
        *floor = cua_driver_core::Policy::read(&path, Some(&floor)).unwrap_or_default();
        floor.clone()
    }));
}

/// Serve on a socket path [`claim::claim_socket`] reserved: bind it, write
/// `pid_file`, and answer clients until `{"method":"shutdown"}` or
/// `termination` resolves.
async fn serve_claimed_socket(
    sdk: Arc<SdkAdapter>,
    socket_path: &str,
    pid_file: Option<&PidFile>,
    // On Unix, held until return so a racing launch cannot unlink this
    // daemon's socket.
    socket_lock: Option<std::fs::File>,
    termination: impl Future<Output = ()>,
) -> anyhow::Result<()> {
    if let Some(path) = std::env::var_os(cua_driver_core::policy::POLICY_FILE_ENV) {
        watch_floor(
            &sdk.driver().local_permissions().expect("local service"),
            path.into(),
        );
    }

    #[cfg(target_os = "linux")]
    platform_linux::recover_orphaned_mpx_devices();

    let mut listener = listener::Listener::bind(socket_path, socket_lock.as_ref())?;

    // Bind first so a competing launch cannot replay a live daemon's journal.
    #[cfg(target_os = "macos")]
    let _displays = {
        use sha2::{Digest, Sha256};
        let key = Sha256::digest(socket_path.as_bytes());
        let path = crate::bundle::app_paths()
            .state_dir
            .join(format!("parked-windows-{key:x}.json"));
        platform_macos::virtual_display::start_daemon(path)
    };

    // Idle-session and recording maintenance is owned by the SDK runtime so
    // direct embedded applications and daemon-backed clients behave alike.

    // Announce and record the PID only once the endpoint is bound, so a launch
    // that lost it never overwrites the PID file of the daemon that holds it.
    eprintln!("Cua Driver daemon listening on {socket_path}");
    let pid_path = pid_file.and_then(|file| file.path(|| listener.is_default_endpoint()));
    if let Some(pid_path) = &pid_path {
        if let Some(dir) = std::path::Path::new(pid_path).parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(pid_path, std::process::id().to_string());
    }

    let (service, shutdown_requested) = connection::Service::new(sdk.clone());
    #[cfg(target_os = "macos")]
    let service = {
        let display_frame_root =
            display_frame_root_for_socket(socket_path, listener.is_default_endpoint());
        if display_frame_root.is_some() {
            platform_macos::capture::prewarm_visible_frame();
        }
        service.with_display_frame_root(display_frame_root)
    };
    let shutdown_reason = async {
        tokio::select! {
            _ = shutdown_requested => "Cua Driver daemon shutting down.",
            () = embedded_host_exit() => {
                "Cua Driver embedded host closed its lifetime pipe; shutting down."
            }
            () = executable_replacement() => {
                "Cua Driver was updated on disk; shutting down so the next launch runs the new install."
            }
            () = termination => "Cua Driver daemon received a termination signal; shutting down.",
        }
    };
    tokio::pin!(shutdown_reason);

    let mut connections = tokio::task::JoinSet::new();
    let result = loop {
        tokio::select! {
            client = listener.accept() => match client {
                Ok(client) => {
                    reap_finished_connections(&mut connections);
                    connections.spawn(service.clone().serve(client));
                }
                Err(error) => break Err(error),
            },
            reason = &mut shutdown_reason => {
                eprintln!("{reason}");
                break Ok(());
            }
        }
    };

    // Accepted connections may still own SDK/session state after the listener
    // stops. Abort and join them before tearing down the SDK runtime.
    connections.shutdown().await;
    drop(listener);
    if let Some(pid_path) = &pid_path {
        claim::remove_owned_pid_file(pid_path);
    }
    // The last pipe instance is gone, so a successor may take the name while
    // this process finishes tearing down.
    #[cfg(target_os = "windows")]
    drop(socket_lock);
    sdk.shutdown()
        .await
        .map_err(|error| anyhow::anyhow!("shut down SDK runtime: {error}"))?;
    result
}

#[cfg(target_os = "macos")]
fn display_frame_root_for_socket(
    socket_path: &str,
    is_default_endpoint: bool,
) -> Option<std::path::PathBuf> {
    (!is_default_endpoint)
        .then(|| {
            std::path::Path::new(socket_path)
                .parent()
                .filter(|parent| parent.is_absolute())
                .map(std::path::Path::to_path_buf)
        })
        .flatten()
}

fn reap_finished_connections(connection_tasks: &mut tokio::task::JoinSet<()>) {
    while let Some(result) = connection_tasks.try_join_next() {
        if let Err(error) = result {
            if error.is_panic() {
                tracing::warn!("service connection task panicked: {error}");
            }
        }
    }
}

/// Resolve when the host that embeds this daemon closes its lifetime pipe.
async fn embedded_host_exit() {
    use tokio::io::AsyncReadExt as _;

    if !cua_driver_core::parent_liveness_stdin_enabled() {
        return pending().await;
    }
    let mut stdin = tokio::io::stdin();
    let mut buffer = [0_u8; 64];
    while matches!(stdin.read(&mut buffer).await, Ok(read) if read > 0) {}
}

/// Resolve once an update has replaced the executable this daemon runs.
/// macOS checks the TCC grants of a daemon left running the old image against
/// an install that is gone, so its permission gate never opens (#7461). The
/// daemon exits instead; launchd or the next client launch starts the new one.
/// An embedded host owns this process's lifetime, so its daemon stays.
async fn executable_replacement() {
    #[cfg(target_os = "macos")]
    if !cua_driver_core::embedded_mode() {
        let mut interval = tokio::time::interval(Duration::from_secs(2));
        loop {
            interval.tick().await;
            if platform_macos::running_image::was_replaced() {
                return;
            }
        }
    }
    pending().await
}

/// Resolve on SIGTERM, SIGINT or SIGHUP. A signal the launcher left ignored
/// (`nohup`, a background job) stays ignored.
#[cfg(unix)]
fn termination_signal() -> std::io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut signals = Vec::new();
    // Embedded hosts keep control of their own signal handlers.
    let kinds = if cua_driver_core::embedded_mode() {
        Vec::new()
    } else {
        vec![
            SignalKind::terminate(),
            SignalKind::interrupt(),
            SignalKind::hangup(),
        ]
    };
    for kind in kinds {
        if !signal_is_ignored(kind.as_raw_value()) {
            signals.push(signal(kind)?);
        }
    }
    Ok(std::future::poll_fn(move |cx| {
        if signals
            .iter_mut()
            .any(|signal| signal.poll_recv(cx).is_ready())
        {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    }))
}

#[cfg(unix)]
pub(crate) fn signal_is_ignored(signal: libc::c_int) -> bool {
    let mut action = std::mem::MaybeUninit::<libc::sigaction>::uninit();
    unsafe {
        libc::sigaction(signal, std::ptr::null(), action.as_mut_ptr()) == 0
            && action.assume_init().sa_sigaction == libc::SIG_IGN
    }
}

/// Resolve on Ctrl+C or Ctrl+Break from the daemon's console.
#[cfg(target_os = "windows")]
fn termination_signal() -> std::io::Result<impl Future<Output = ()>> {
    // Embedded hosts keep control of their own console handlers.
    let watched = if cua_driver_core::embedded_mode() {
        None
    } else {
        Some((
            tokio::signal::windows::ctrl_c()?,
            tokio::signal::windows::ctrl_break()?,
        ))
    };
    Ok(async move {
        let Some((mut interrupt, mut ctrl_break)) = watched else {
            return pending().await;
        };
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = ctrl_break.recv() => {}
        }
    })
}

/// Run the daemon server on `socket_path` after claiming it.
#[cfg(all(test, unix))]
pub(crate) async fn run_serve(
    sdk: Arc<SdkAdapter>,
    socket_path: &str,
    pid_file: Option<&PidFile>,
) -> anyhow::Result<()> {
    let socket_lock = claim::claim_socket(socket_path)?;
    serve_claimed_socket(sdk, socket_path, pid_file, socket_lock, pending()).await
}

#[cfg(all(test, target_os = "windows"))]
mod pipe_shutdown_tests {
    use super::{serve_claimed_socket, PidFile};
    use std::future::pending;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};

    async fn connect(pipe: &str) -> BufReader<NamedPipeClient> {
        for _ in 0..250 {
            if let Ok(client) = ClientOptions::new().open(pipe) {
                return BufReader::new(client);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("daemon never opened {pipe}");
    }

    async fn request(client: &mut BufReader<NamedPipeClient>, line: serde_json::Value) {
        let mut line = line.to_string();
        line.push('\n');
        client.get_mut().write_all(line.as_bytes()).await.unwrap();
        let mut reply = String::new();
        client.read_line(&mut reply).await.unwrap();
        let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["ok"], true, "{reply}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_drains_open_control_connections() {
        let _guard = crate::test_runtime_lock().lock().await;
        let (_driver, sdk, _calls) = crate::probe_sdk().await;
        let pipe = format!(
            r"\\.\pipe\cua-driver-drain-{}",
            uuid::Uuid::new_v4().simple()
        );
        let directory = tempfile::tempdir().unwrap();
        let pid_file = directory.path().join("driver.pid");
        let session = format!("drain-{}", uuid::Uuid::new_v4().simple());

        // The Windows serve future is not `Send`, so drive it beside the
        // clients on this task instead of spawning it.
        let pid_file_arg = PidFile::At(pid_file.to_str().unwrap().to_owned());
        let serve = serve_claimed_socket(sdk, &pipe, Some(&pid_file_arg), None, pending());
        let clients = async {
            let mut control = connect(&pipe).await;
            request(
                &mut control,
                serde_json::json!({"method": "session_begin", "session_id": session}),
            )
            .await;
            assert_eq!(
                std::fs::read_to_string(&pid_file).unwrap(),
                std::process::id().to_string()
            );

            let mut stopper = connect(&pipe).await;
            request(&mut stopper, serde_json::json!({"method": "shutdown"})).await;
            control
        };
        let (served, mut control) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(serve, clients)
        })
        .await
        .expect("the daemon exits after shutdown");
        served.unwrap();

        // The control connection was still open; shutdown must have closed it.
        let mut rest = String::new();
        let read = tokio::time::timeout(Duration::from_secs(5), control.read_line(&mut rest))
            .await
            .expect("shutdown closes connections it accepted");
        assert!(matches!(read, Ok(0) | Err(_)), "{read:?} {rest:?}");
        assert!(!pid_file.exists());
    }
}

#[cfg(all(test, any(unix, target_os = "windows")))]
mod connection_reaping_tests {
    use super::reap_finished_connections;

    #[tokio::test]
    async fn finished_connection_tasks_are_released() {
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..8 {
            tasks.spawn(async {});
        }
        let live = tokio::sync::Notify::new();
        let live = std::sync::Arc::new(live);
        let waiter = live.clone();
        tasks.spawn(async move { waiter.notified().await });
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }

        reap_finished_connections(&mut tasks);

        assert_eq!(tasks.len(), 1, "only the still-running connection remains");
        live.notify_one();
    }

    #[tokio::test]
    async fn a_panicked_connection_task_is_reaped_without_panicking_the_daemon() {
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async { panic!("connection task panic") });
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        reap_finished_connections(&mut tasks);
        assert!(tasks.is_empty());
    }
}

#[cfg(all(test, target_os = "macos"))]
mod display_frame_root_tests {
    use super::display_frame_root_for_socket;
    use std::path::PathBuf;

    #[test]
    fn requires_non_default_absolute_socket_parent() {
        assert_eq!(
            display_frame_root_for_socket("/var/tmp/sockdir/cua-driver.sock", false),
            Some(PathBuf::from("/var/tmp/sockdir"))
        );
        assert_eq!(
            display_frame_root_for_socket("/var/tmp/sockdir/cua-driver.sock", true),
            None
        );
        assert_eq!(
            display_frame_root_for_socket("cua-driver.sock", false),
            None
        );
        assert_eq!(
            display_frame_root_for_socket("./cua-driver.sock", false),
            None
        );
        assert_eq!(
            display_frame_root_for_socket("relative/dir/cua-driver.sock", false),
            None
        );
    }
}
