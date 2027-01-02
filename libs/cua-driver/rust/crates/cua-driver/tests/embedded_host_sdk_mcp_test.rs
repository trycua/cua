// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One embedded daemon, two public client models.
//!
//! The SDK route reaches the typed primitives; the agent route is the stdio MCP
//! proxy the same host returns, which serves the three agent tools.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use cua_driver_contract::StartSessionInput;
use cua_driver_core::{ipc::policy_host, HostAction, HostDecision, HostPolicyHook};
use cua_driver_sdk::{
    CuaDriver, DriverPolicyAction, DriverPolicyDecision, DriverPolicyHook, DriverPolicyHookError,
    EmbeddedCuaDriverHost, EmbeddedDriverHostOptions, EmbeddedDriverHostState,
    EmbeddedEnvironmentVariable,
};
use cua_driver_testkit::{spawn_in_job, ChildReaper, IsolatedStateRoot};
use serde_json::{json, Value};

fn read_json(reader: &mut BufReader<std::process::ChildStdout>) -> Value {
    let mut line = String::new();
    reader.read_line(&mut line).expect("read MCP response");
    serde_json::from_str(line.trim()).expect("parse MCP response")
}

/// Construct a host for the source-built driver with per-user state isolated
/// from the developer's installed product (#4094). Keep the returned root alive
/// for as long as the daemon runs.
fn isolated_driver_host(
    host_bundle_id: &str,
) -> (std::sync::Arc<EmbeddedCuaDriverHost>, IsolatedStateRoot) {
    isolated_driver_host_with(host_bundle_id, |_| {})
}

fn isolated_driver_host_with(
    host_bundle_id: &str,
    configure: impl FnOnce(&mut EmbeddedDriverHostOptions),
) -> (std::sync::Arc<EmbeddedCuaDriverHost>, IsolatedStateRoot) {
    let state = IsolatedStateRoot::new().expect("isolated driver state root");
    let mut options = EmbeddedDriverHostOptions {
        binary_path: env!("CARGO_BIN_EXE_cua-driver").into(),
        host_bundle_id: host_bundle_id.into(),
        socket_path: None,
        startup_timeout_ms: None,
        shutdown_timeout_ms: None,
        environment: state
            .env()
            .into_iter()
            // The SDK forwards only its safe allowlist; without XDG overrides
            // the driver derives its XDG state from the isolated HOME.
            .filter(|(name, _)| matches!(*name, "HOME" | "CUA_DRIVER_RS_HOME"))
            .map(|(name, value)| EmbeddedEnvironmentVariable {
                name: name.into(),
                value: value.to_string_lossy().into_owned(),
            })
            .collect(),
        inherit_stderr: true,
        // No overlay window on the developer's display.
        no_overlay: true,
        capture_stderr: false,
        require_hook: false,
        policy_hook: None,
    };
    configure(&mut options);
    let host = EmbeddedCuaDriverHost::with_options(options).expect("construct host");
    (host, state)
}

fn tool_names(value: &Value, field: &str) -> BTreeSet<String> {
    value[field]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name").to_owned())
        .collect()
}

#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    // Signal zero performs existence/permission validation without delivering
    // a signal. The child has the same uid, so EPERM cannot mask a live child.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

#[cfg(not(unix))]
fn process_is_alive(_pid: u32) -> bool {
    // Named-pipe disappearance remains the portable assertion. Windows CI
    // additionally runs the host in a kill-on-close Job Object.
    false
}

#[cfg(unix)]
fn write_test_shell_script(path: &std::path::Path, body: &str) {
    use std::os::unix::fs::PermissionsExt as _;

    // Nix build sandboxes intentionally do not provide `/bin/sh`. Resolve the
    // shell supplied by the test environment so these lifecycle fixtures test
    // the host behavior instead of the host filesystem layout.
    let shell = std::env::var_os("SHELL")
        .map(std::path::PathBuf::from)
        .filter(|candidate| candidate.is_file())
        .or_else(|| {
            std::env::var_os("PATH").and_then(|path| {
                std::env::split_paths(&path)
                    .map(|directory| directory.join("sh"))
                    .find(|candidate| candidate.is_file())
            })
        })
        .expect("test environment must provide a shell");
    let script = format!("#!{}\n{body}\n", shell.display());
    let status = std::process::Command::new(&shell)
        .args([
            std::ffi::OsStr::new("-c"),
            std::ffi::OsStr::new("umask 077; printf '%s' \"$1\" > \"$2\""),
            std::ffi::OsStr::new("cua-driver-test-fixture-writer"),
        ])
        .arg(script)
        .arg(path)
        .status()
        .expect("spawn test fixture writer");
    assert!(status.success(), "test fixture writer failed: {status}");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[cfg(unix)]
fn capturing_host(
    binary: &std::path::Path,
    host_bundle_id: &str,
) -> std::sync::Arc<EmbeddedCuaDriverHost> {
    EmbeddedCuaDriverHost::with_options(EmbeddedDriverHostOptions {
        binary_path: binary.to_string_lossy().into_owned(),
        host_bundle_id: host_bundle_id.into(),
        socket_path: None,
        startup_timeout_ms: None,
        shutdown_timeout_ms: None,
        environment: Vec::new(),
        inherit_stderr: false,
        no_overlay: false,
        capture_stderr: true,
        require_hook: false,
        policy_hook: None,
    })
    .expect("construct capturing host")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_host_serves_primitives_to_the_sdk_and_three_tools_to_mcp() {
    let (host, _state) = isolated_driver_host("com.trycua.embedded-contract-test");
    let connection = host.clone().start().await.expect("start embedded host");
    assert_eq!(host.state(), EmbeddedDriverHostState::Ready);

    let sdk = CuaDriver::connect(Some(connection.socket_path.clone())).expect("connect SDK");
    let metadata = sdk.metadata().await.expect("SDK metadata handshake");
    assert!(metadata.embedded);
    assert_eq!(metadata.pid, connection.pid);
    assert_eq!(metadata.contract_version, connection.contract_version);
    assert_eq!(
        metadata.host_bundle_id.as_deref(),
        Some("com.trycua.embedded-contract-test")
    );
    let sdk_tools: Value =
        serde_json::from_str(&sdk.list_tools_json().await.expect("SDK tools/list")).unwrap();

    let mut proxy_command = Command::new(&connection.mcp.command);
    proxy_command
        .args(&connection.mcp.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for variable in &connection.mcp.environment {
        proxy_command.env(&variable.name, &variable.value);
    }
    let mut proxy = spawn_in_job(&mut proxy_command).expect("spawn MCP proxy");
    let mut stdin = proxy.stdin.take().unwrap();
    let mut stdout = BufReader::new(proxy.stdout.take().unwrap());

    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": connection.mcp_protocol_version,
                "capabilities": {},
                "clientInfo": {"name": "embedded-contract-test", "version": "1"}
            }
        })
    )
    .unwrap();
    stdin.flush().unwrap();
    let initialize = read_json(&mut stdout);
    assert_eq!(initialize["id"], 1);
    assert!(initialize.get("result").is_some(), "{initialize:?}");

    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}})
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}})
    )
    .unwrap();
    stdin.flush().unwrap();
    let listed = read_json(&mut stdout);
    let mcp_tools = tool_names(&listed["result"], "tools");
    assert_eq!(
        mcp_tools,
        ["apps", "browser", "computer"].map(str::to_owned).into()
    );
    let sdk_tools = tool_names(&sdk_tools, "tools");
    assert!(sdk_tools.contains("get_desktop_state") && sdk_tools.contains("start_session"));
    // The host app ships the updates of the driver it embeds.
    assert!(!sdk_tools.contains("check_for_update"));

    let sdk_session = sdk
        .start_session(StartSessionInput {
            session: Some("embedded-sdk-window".into()),
            cursor_badge: None,
        })
        .await
        .expect("start SDK-owned session");
    assert_eq!(sdk_session.state.session, "embedded-sdk-window");

    // An agent cannot name the SDK's session, or reach any primitive.
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "end_session",
                "arguments": {"session": "embedded-sdk-window"}
            }
        })
    )
    .unwrap();
    stdin.flush().unwrap();
    let refused = read_json(&mut stdout);
    assert_eq!(refused["error"]["message"], "unknown tool", "{refused}");

    drop(stdin);
    let mut reaper = ChildReaper::new();
    reaper.push(proxy);
    host.clone().stop().await.expect("stop embedded host");
    assert_eq!(host.state(), EmbeddedDriverHostState::Stopped);
    assert!(!std::path::Path::new(&connection.socket_path).exists());
}

/// The app that started the daemon decides about what runs in it. Its child
/// processes, which share its account, cannot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_embedding_app_is_the_policy_host_over_the_socket() {
    struct NoConfig;
    #[async_trait::async_trait]
    impl HostPolicyHook for NoConfig {
        async fn decide(&self, action: &HostAction) -> HostDecision {
            match action.verb.as_str() {
                "get_config" => HostDecision::Deny {
                    reason: "config is private".into(),
                },
                _ => HostDecision::Allow,
            }
        }
    }

    let (host, _state) = isolated_driver_host("com.trycua.embedded-policy-test");
    let connection = host.clone().start().await.expect("start embedded host");
    let sdk = CuaDriver::connect(Some(connection.socket_path.clone())).expect("connect SDK");
    let read = || sdk.call_tool("get_config".into(), "{}".into());
    assert!(!read().await.unwrap().is_error);

    let answering = policy_host::attach(&connection.socket_path, std::sync::Arc::new(NoConfig))
        .await
        .expect("the embedding process may attach");
    let answering = tokio::spawn(answering);
    let refused = read().await.unwrap();
    assert!(
        refused.is_error && refused.text.contains("config is private"),
        "{}",
        refused.text
    );

    answering.abort();
    let _ = answering.await;
    assert!(
        read().await.unwrap().is_error,
        "a host that left still counts"
    );
    host.stop().await.expect("stop embedded host");
}

/// With the hook in its options a host has no moment in which its daemon runs
/// without rules, and a restart keeps them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hook_in_the_host_options_decides_from_the_first_action() {
    struct NoConfig;
    #[async_trait::async_trait]
    impl DriverPolicyHook for NoConfig {
        async fn decide(
            &self,
            action: DriverPolicyAction,
        ) -> Result<DriverPolicyDecision, DriverPolicyHookError> {
            Ok(match action.verb.as_str() {
                "get_config" => DriverPolicyDecision::Deny {
                    reason: "config is private".into(),
                },
                _ => DriverPolicyDecision::Allow,
            })
        }
        async fn confirm(
            &self,
            _: DriverPolicyAction,
            _: String,
        ) -> Result<bool, DriverPolicyHookError> {
            Ok(false)
        }
    }

    let (host, _state) = isolated_driver_host_with("com.trycua.embedded-hook-test", |options| {
        options.policy_hook = Some(std::sync::Arc::new(NoConfig));
    });
    let mut connection = host.clone().start().await.expect("start embedded host");
    for restarted in [false, true] {
        if restarted {
            connection = host.clone().restart().await.expect("restart embedded host");
        }
        let sdk = CuaDriver::connect(Some(connection.socket_path.clone())).expect("connect SDK");
        let call = |tool: &str| sdk.call_tool(tool.into(), "{}".into());
        let refused = call("get_config").await.unwrap();
        assert!(
            refused.is_error && refused.text.contains("config is private"),
            "{}",
            refused.text
        );
        let allowed = call("get_recording_state").await.unwrap();
        assert!(!allowed.is_error, "{}", allowed.text);
    }
    host.stop().await.expect("stop embedded host");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_required_hook_refuses_until_the_host_attaches_it() {
    struct Yes;
    #[async_trait::async_trait]
    impl HostPolicyHook for Yes {
        async fn decide(&self, _: &HostAction) -> HostDecision {
            HostDecision::Allow
        }
    }
    let (host, _state) = isolated_driver_host_with("com.trycua.embedded-require-test", |options| {
        options.require_hook = true;
    });
    let connection = host.clone().start().await.expect("start embedded host");
    let sdk = CuaDriver::connect(Some(connection.socket_path.clone())).expect("connect SDK");
    let read = || sdk.call_tool("get_config".into(), "{}".into());
    assert!(read().await.unwrap().is_error, "nobody decides yet");
    let answering = policy_host::attach(&connection.socket_path, std::sync::Arc::new(Yes))
        .await
        .expect("the embedding process may attach");
    let answering = tokio::spawn(answering);
    let allowed = read().await.unwrap();
    assert!(!allowed.is_error, "{}", allowed.text);
    host.stop().await.expect("stop embedded host");
    let _ = answering.await;
}

/// launchd, init or a subreaper adopts a daemon whose host is gone. It must
/// not take the host's place.
#[cfg(unix)]
#[test]
fn an_adopted_daemon_refuses_to_start() {
    let state = IsolatedStateRoot::new().expect("isolated driver state root");
    let directory = cua_driver_testkit::socket_tempdir().unwrap();
    let (socket, said) = (
        directory.path().join("d.sock"),
        directory.path().join("err"),
    );
    // The shell in between exits at once, so the daemon starts as an orphan.
    let script = r#"(sleep 0.3; exec "$0" serve --embedded --parent-liveness-stdio \
        --socket "$1" --no-overlay </dev/null >"$2" 2>&1; ) &"#;
    let launched = Command::new("/bin/sh")
        .args(["-c", script, env!("CARGO_BIN_EXE_cua-driver")])
        .args([&socket, &said])
        .envs(state.env())
        .env(
            "CUA_DRIVER_EMBEDDED_HOST_PID",
            std::process::id().to_string(),
        )
        .status()
        .unwrap();
    assert!(launched.success());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let text = std::fs::read_to_string(&said).unwrap_or_default();
        if text.contains("host app") {
            assert!(!text.contains("listening"), "{text}");
            break;
        }
        assert!(Instant::now() < deadline, "no refusal: {text}");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!socket.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_the_host_cannot_orphan_its_daemon() {
    let (host, _state) = isolated_driver_host("com.trycua.embedded-drop-test");
    let connection = host.clone().start().await.expect("start embedded host");
    drop(host);

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if !CuaDriver::connect(Some(connection.socket_path.clone()))
            .unwrap()
            .is_available()
            && !process_is_alive(connection.pid)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!(
        "embedded daemon survived host drop: pid={}, endpoint={}",
        connection.pid, connection.socket_path
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_start_coalesces_and_restart_rotates_generation() {
    let (host, _state) = isolated_driver_host("com.trycua.embedded-lifecycle-test");

    let (left, right, third) = tokio::join!(
        host.clone().start(),
        host.clone().start(),
        host.clone().start()
    );
    let left = left.expect("first start");
    let right = right.expect("second start");
    let third = third.expect("third start");
    assert_eq!(left, right);
    assert_eq!(left, third);

    let first_generation = left.generation.clone();
    let restarted = host.clone().restart().await.expect("restart host");
    assert_ne!(restarted.generation, first_generation);
    assert_eq!(host.connection().as_ref(), Some(&restarted));

    host.clone().stop().await.expect("stop host");
    let exit = host
        .clone()
        .wait_for_exit(restarted.generation.clone())
        .await
        .expect("observe stopped generation");
    assert_eq!(exit.generation, restarted.generation);
    assert!(
        exit.success,
        "graceful lifetime-pipe shutdown should succeed"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_cancels_startup_and_unblocks_every_waiter() {
    let directory = tempfile::tempdir().unwrap();
    let binary = directory.path().join("never-ready-driver");
    let started = directory.path().join("started");
    write_test_shell_script(
        &binary,
        &format!(
            "printf 'cancelled-startup\\n' >&2\n: > '{}'\nread _\nexit 9",
            started.display()
        ),
    );
    let host = capturing_host(&binary, "com.trycua.embedded-cancel-test");

    let starting = tokio::spawn(host.clone().start());
    let deadline = Instant::now() + Duration::from_secs(2);
    while host.state() != EmbeddedDriverHostState::Starting && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(host.state(), EmbeddedDriverHostState::Starting);
    let fixture_deadline = Instant::now() + Duration::from_secs(10);
    while !started.exists() && Instant::now() < fixture_deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(started.exists(), "startup fixture did not run");

    host.clone().stop().await.expect("cancel startup");
    let start_error = starting.await.unwrap().unwrap_err();
    assert!(matches!(
        start_error,
        cua_driver_sdk::EmbeddedDriverError::StartupCancelled
    ));
    assert_eq!(host.state(), EmbeddedDriverHostState::Stopped);
    let diagnostics = host.last_diagnostics().unwrap();
    assert_eq!(diagnostics.stderr_tail, "cancelled-startup\n");
    assert_eq!(diagnostics.exit_code, Some(9));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn early_child_exit_resets_the_host_to_stopped() {
    let directory = tempfile::tempdir().unwrap();
    let binary = directory.path().join("early-exit-driver");
    write_test_shell_script(&binary, "printf 'complete-startup-error\\n' >&2\nexit 7");
    let host = capturing_host(&binary, "com.trycua.embedded-early-exit-test");
    for attempt in 1..=64 {
        let error = host.clone().start().await.unwrap_err();
        assert!(
            matches!(
                &error,
                cua_driver_sdk::EmbeddedDriverError::ExitedBeforeReady { code: Some(7) }
            ),
            "attempt {attempt}/64 returned {error:?}"
        );
        assert_eq!(
            host.state(),
            EmbeddedDriverHostState::Stopped,
            "attempt {attempt}/64 did not reset the host after {error:?}"
        );
        let diagnostics = host
            .last_diagnostics()
            .expect("failed startup should retain diagnostics");
        assert_eq!(diagnostics.exit_code, Some(7));
        assert_eq!(diagnostics.stderr_tail, "complete-startup-error\n");
        assert!(!diagnostics.stderr_truncated);
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_stderr_from_an_old_start_cannot_contaminate_the_next_generation() {
    let directory = tempfile::tempdir().unwrap();
    let binary = directory.path().join("generation-driver");
    let counter = directory.path().join("started-once");
    write_test_shell_script(
        &binary,
        &format!(
            "if [ ! -e '{}' ]; then\n  : > '{}'\n  (sleep 1; printf 'stale-generation\\n' >&2) &\n  exit 7\nfi\nprintf 'current-generation\\n' >&2\nexit 8",
            counter.display(),
            counter.display()
        ),
    );
    let host = capturing_host(&binary, "com.trycua.embedded-generation-test");

    let first = host.clone().start().await.unwrap_err();
    assert!(matches!(
        first,
        cua_driver_sdk::EmbeddedDriverError::ExitedBeforeReady { code: Some(7) }
    ));
    let second = host.clone().start().await.unwrap_err();
    assert!(matches!(
        second,
        cua_driver_sdk::EmbeddedDriverError::ExitedBeforeReady { code: Some(8) }
    ));
    tokio::time::sleep(Duration::from_millis(700)).await;

    let diagnostics = host.last_diagnostics().unwrap();
    assert_eq!(diagnostics.exit_code, Some(8));
    assert_eq!(diagnostics.stderr_tail, "current-generation\n");
}
