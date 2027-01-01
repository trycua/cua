// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A real isolated socket and the public SDK, with the desktop handler
//! replaced by the test host's counter. No desktop events or TCC requests.
use super::*;
use crate::test_support::TestDaemon;
use cua_driver_core::ipc::{ConnectPolicy, LocalIpcStream};
use cua_driver_sdk::{
    CuaDriver, DaemonState, Delivery, DriverError, PermissionUI, Policy as ClientPolicy,
    PolicyDecision, PolicyRule, ToolResult,
};
use std::{
    sync::atomic::{AtomicUsize, Ordering::SeqCst},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::Notify,
    time::timeout,
};

#[derive(Default)]
struct Ui {
    prompts: AtomicUsize,
    pause: AtomicBool,
    entered: Notify,
}

#[async_trait]
impl PermissionUI for Ui {
    async fn show_prompt(&self, request: AskRequest) -> AskReply {
        assert_eq!(request.tool, "list_windows");
        assert!(!request.summary.is_empty());
        assert!(request.target.contains("window_id"));
        assert_eq!(request.delivery, Some(Delivery::Background));
        self.prompts.fetch_add(1, SeqCst);
        if self.pause.load(SeqCst) {
            self.entered.notify_one();
            return std::future::pending().await;
        }
        AskReply::AllowFor { ttl_ms: 30_000 }
    }
}

fn pinned(window: u64, delivery: Delivery, decision: PolicyDecision) -> ClientPolicy {
    ClientPolicy {
        rules: vec![PolicyRule {
            tool: "list_windows".into(),
            pid: Some(42),
            window_id: Some(window),
            delivery: Some(delivery),
            decision,
            ..Default::default()
        }],
        ..Default::default()
    }
}

async fn call(client: &CuaDriver, window: u64, delivery: &str) -> Result<ToolResult, DriverError> {
    client
        .call_tool(
            "list_windows".into(),
            json!({
                "pid":42,"window_id":window,"delivery_mode":delivery,"structured":{"windows":[]}
            })
            .to_string(),
        )
        .await
}

fn refused(result: ToolResult, code: &str) {
    let value: Value = serde_json::from_str(&result.raw_json).unwrap();
    assert_eq!(
        value["structuredContent"]["refusal"]["code"], code,
        "{value}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sdk_status_policy_prompts_and_scopes_share_a_single_daemon() {
    let _guard = crate::test_runtime_lock().lock().await;
    let (driver, sdk, calls) = crate::probe_sdk().await;
    let daemon = TestDaemon::start(sdk.clone()).await;
    let socket = Some(daemon.socket().to_string_lossy().into_owned());
    let ui = Arc::new(Ui::default());
    let client = CuaDriver::connect_with_permission_ui(socket.clone(), Some(ui.clone())).unwrap();
    let second = CuaDriver::connect(socket).unwrap();

    driver.set_awaiting_permissions(true);
    let pending = client.daemon_status().await.unwrap();
    assert_eq!(pending.state, DaemonState::NeedsTcc);
    assert!(pending.permissions_pending);
    assert_eq!(pending.pid, std::process::id());
    assert_eq!(pending.version, env!("CARGO_PKG_VERSION"));
    let os = cua_driver_sdk::current_mac_os_permission_status();
    assert_eq!(pending.accessibility, os.accessibility);
    assert_eq!(pending.screen_recording, os.screen_recording);
    driver.set_awaiting_permissions(false);
    let status = client.daemon_status().await.unwrap();
    assert_eq!(
        status.state == DaemonState::Ready,
        os.accessibility && os.screen_recording
    );

    let safe = pinned(7, Delivery::Background, PolicyDecision::Ask);
    client.set_policy(safe.clone()).await.unwrap();
    second.set_policy(safe.clone()).await.unwrap();
    for _ in 0..2 {
        let result = call(&client, 7, "background").await.unwrap();
        assert!(!result.is_error, "{}", result.raw_json);
    }
    assert_eq!(ui.prompts.load(SeqCst), 1);
    refused(
        call(&second, 7, "background").await.unwrap(),
        "authorization_required",
    );
    refused(
        call(&client, 8, "background").await.unwrap(),
        "permission_denied",
    );
    refused(
        call(&client, 7, "foreground").await.unwrap(),
        "permission_denied",
    );
    assert_eq!(calls.load(SeqCst), 2);

    client
        .set_policy(pinned(8, Delivery::Foreground, PolicyDecision::Allow))
        .await
        .unwrap();
    refused(
        call(&client, 7, "background").await.unwrap(),
        "permission_denied",
    );
    assert!(!call(&client, 8, "foreground").await.unwrap().is_error);
    client.set_policy(safe.clone()).await.unwrap();
    assert!(!call(&client, 7, "background").await.unwrap().is_error);
    assert_eq!(ui.prompts.load(SeqCst), 2);
    assert_eq!(calls.load(SeqCst), 4);
    assert_eq!(client.daemon_status().await.unwrap(), status);
    let inventory: Value = serde_json::from_str(&client.list_tools_json().await.unwrap()).unwrap();
    assert_eq!(inventory["tools"].as_array().unwrap().len(), 1);
    assert_eq!(inventory["tools"][0]["name"], "list_windows");

    // Dropping a host future dismisses its outstanding challenge. The
    // next tool on this same socket must receive a fresh challenge.
    client.set_policy(safe.clone()).await.unwrap();
    ui.pause.store(true, SeqCst);
    let cancelled = client.clone();
    let task = tokio::spawn(async move { call(&cancelled, 7, "background").await });
    timeout(Duration::from_secs(5), ui.entered.notified())
        .await
        .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(calls.load(SeqCst), 4);
    ui.pause.store(false, SeqCst);
    assert!(!call(&client, 7, "background").await.unwrap().is_error);
    assert_eq!(ui.prompts.load(SeqCst), 4);
    assert_eq!(calls.load(SeqCst), 5);

    client.set_policy(safe).await.unwrap();
    ui.pause.store(true, SeqCst);
    let blocked = client.clone();
    let in_flight = tokio::spawn(async move { call(&blocked, 7, "background").await });
    timeout(Duration::from_secs(5), ui.entered.notified())
        .await
        .unwrap();
    assert_eq!(client.daemon_status().await.unwrap(), status);
    client.set_policy(ClientPolicy::default()).await.unwrap();
    let late = timeout(Duration::from_secs(5), in_flight)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(late, DriverError::Protocol { reason } if reason == "permission prompt revoked")
    );
    refused(
        call(&client, 7, "background").await.unwrap(),
        "permission_denied",
    );
    assert_eq!(calls.load(SeqCst), 5);
    client.shutdown().await.unwrap();
    second.shutdown().await.unwrap();
    assert!(matches!(
        call(&client, 7, "background").await,
        Err(DriverError::Shutdown)
    ));
    timeout(Duration::from_secs(5), async {
        while !sdk.operator_sessions_json()["sessions"]
            .as_array()
            .unwrap()
            .is_empty()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    daemon.stop().await;
}

async fn exchange(socket: &mut BufReader<LocalIpcStream>, request: Value) -> Value {
    let mut bytes = request.to_string().into_bytes();
    bytes.push(b'\n');
    socket.write_all(&bytes).await.unwrap();
    let mut line = String::new();
    timeout(Duration::from_secs(5), socket.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    serde_json::from_str(&line).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_original_connection_can_answer_and_a_bad_replacement_denies_every_call() {
    let _guard = crate::test_runtime_lock().lock().await;
    let (host, sdk, calls) = crate::probe_sdk().await;
    let daemon = TestDaemon::start(sdk.clone()).await;
    let path = daemon.socket();
    let connect = || LocalIpcStream::connect(path.to_str().unwrap(), ConnectPolicy::REQUEST);
    let mut client = BufReader::new(connect().await.unwrap());
    let mut other = BufReader::new(connect().await.unwrap());
    let ask = json!({"method":"set_policy","args":{"policy":{
        "rules":[{"tool":"list_windows","decision":"ask"}]
    },"permission_ui":true}});
    let call = json!({"method":"call","name":"list_windows","args":{"structured":{"windows":[]}}});
    assert_eq!(exchange(&mut client, ask.clone()).await["ok"], true);
    let first = exchange(&mut client, call.clone()).await;
    let id = first["result"]["request_id"].as_str().unwrap();
    let answer = json!({"method":"answer_prompt","args":{"request_id":id, "reply":"allow_once"}});
    assert_eq!(exchange(&mut other, answer.clone()).await["exit_code"], 77);
    let forged = json!({"method":"call","name":"list_windows","session_id":"__cua_policy_another"});
    assert_eq!(exchange(&mut other, forged).await["exit_code"], 77);
    assert_eq!(exchange(&mut client, answer.clone()).await["ok"], true);
    assert_eq!(exchange(&mut client, answer).await["exit_code"], 77);
    assert_eq!(calls.load(SeqCst), 1);
    let prompt = exchange(&mut client, call.clone()).await;
    assert_ne!(prompt["result"]["request_id"], id);
    let broken = json!({"method":"set_policy","args":{"rules":[{"tool":"*","decision":"allow","user_floor":{}}]}});
    assert_eq!(exchange(&mut client, broken).await["exit_code"], 65);
    let denied = exchange(&mut client, call.clone()).await;
    assert_eq!(
        denied["result"]["structuredContent"]["refusal"]["code"],
        "permission_denied"
    );
    assert_eq!(exchange(&mut client, ask).await["ok"], true);
    assert!(exchange(&mut client, call).await["result"]["request_id"].is_string());
    // Model an admitted native operation that outlives cancellation of the
    // async caller. EOF closes admission now and cleanup waits for the worker.
    use cua_driver_core::session;
    let prefix = host.runtime_scope_prefix().unwrap();
    let snapshots = session::list_session_snapshots_with_prefix(&prefix, Duration::from_secs(30));
    let [active] = snapshots.as_slice() else {
        panic!("expected one active session: {snapshots:?}")
    };
    let worker = session::retain_worker(&active.runtime_id, &active.owner_transport).unwrap();
    drop(client);
    timeout(Duration::from_secs(5), async {
        while !session::is_session_ending(&active.runtime_id) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!session::is_session_ended(&active.runtime_id));
    assert!(session::retain_worker(&active.runtime_id, &active.owner_transport).is_none());
    drop(worker);
    timeout(Duration::from_secs(5), async {
        while !sdk.operator_sessions_json()["sessions"]
            .as_array()
            .unwrap()
            .is_empty()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(calls.load(SeqCst), 1);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switching_an_active_legacy_client_retires_its_old_owner_and_never_replays_on_disconnect() {
    let _guard = crate::test_runtime_lock().lock().await;
    let (_host, sdk, calls) = crate::probe_sdk().await;
    let daemon = TestDaemon::start(sdk.clone()).await;
    let path = daemon.socket().to_string_lossy().into_owned();
    let client = CuaDriver::connect(Some(path.clone())).unwrap();
    assert!(!call(&client, 7, "foreground").await.unwrap().is_error);
    let old = sdk.operator_sessions_json()["sessions"].clone();
    assert_eq!(old.as_array().unwrap().len(), 1, "{old}");

    client
        .set_policy(pinned(8, Delivery::Foreground, PolicyDecision::Allow))
        .await
        .unwrap();
    refused(
        call(&client, 7, "foreground").await.unwrap(),
        "permission_denied",
    );
    assert!(!call(&client, 8, "foreground").await.unwrap().is_error);
    let new = sdk.operator_sessions_json()["sessions"].clone();
    assert_eq!(new.as_array().unwrap().len(), 1, "{new}");
    assert_ne!(new, old);
    assert_eq!(calls.load(SeqCst), 2);
    daemon.stop().await;
    for _ in 0..2 {
        assert!(matches!(call(&client, 7, "foreground").await,
            Err(DriverError::Transport { socket_path, .. }) if socket_path == path));
    }
    assert_eq!(calls.load(SeqCst), 2);
    client.shutdown().await.unwrap();
}
