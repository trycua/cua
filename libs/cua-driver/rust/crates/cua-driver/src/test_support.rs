// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A probe runtime and an in-process daemon for unit tests.

use std::sync::Arc;

/// A cua-driver host whose `list_windows` is a counting probe, so a test
/// can prove whether a route reached tool execution.
pub async fn probe_sdk() -> (
    Arc<cua_driver_sdk::CuaDriver>,
    Arc<cua_driver_live::SdkAdapter>,
    &'static std::sync::atomic::AtomicUsize,
) {
    CALLS.store(0, std::sync::atomic::Ordering::SeqCst);
    let (driver, sdk) = host_sdk(probe).await;
    (driver, sdk, &CALLS)
}

static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn probe(registry: &mut cua_driver_core::wire::Wire) {
    registry.register_handler(
        cua_driver_core::wire::ToolDef {
            name: "list_windows".into(),
            description: "test probe".into(),
            input_schema: serde_json::json!({"type": "object"}),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        |args| async move {
            CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            probe_reply(&args)
        },
    );
}

/// [`probe_sdk`] with a policy hook.
#[cfg(unix)]
pub async fn hooked_sdk(
    hook: Arc<dyn cua_driver_core::HostPolicyHook>,
) -> (
    Arc<cua_driver_sdk::CuaDriver>,
    Arc<cua_driver_live::SdkAdapter>,
    &'static std::sync::atomic::AtomicUsize,
) {
    CALLS.store(0, std::sync::atomic::Ordering::SeqCst);
    let (driver, sdk) = create(probe, Some(hook)).await;
    (driver, sdk, &CALLS)
}

pub async fn host_sdk(
    register: fn(&mut cua_driver_core::wire::Wire),
) -> (
    Arc<cua_driver_sdk::CuaDriver>,
    Arc<cua_driver_live::SdkAdapter>,
) {
    create(register, None).await
}

async fn create(
    register: fn(&mut cua_driver_core::wire::Wire),
    policy_hook: Option<Arc<dyn cua_driver_core::HostPolicyHook>>,
) -> (
    Arc<cua_driver_sdk::CuaDriver>,
    Arc<cua_driver_live::SdkAdapter>,
) {
    let driver =
        cua_driver_sdk::CuaDriver::try_create_for_host(cua_driver_sdk::DriverHostOptions {
            cursor: cursor_overlay::CursorConfig {
                enabled: false,
                ..cursor_overlay::CursorConfig::default()
            },
            host_owns_permission_ux: false,
            host_bundle_id: None,
            prepare_desktop_environment: false,
            register_host_tools: Some(register),
            policy: cua_driver_core::HostPolicy::default(),
            policy_hook,
            activity_observer: None,
        })
        .expect("probe host runtime");
    let sdk = cua_driver_live::SdkAdapter::load(driver.clone())
        .await
        .expect("SDK adapter");
    (driver, sdk)
}

/// `probe ran`, with a screenshot of `args.image_len` base64 bytes, the
/// `args.structured` payload, one nested `args.nesting` levels deep or an error
/// flag when the caller asks for them.
fn probe_reply(args: &serde_json::Value) -> cua_driver_core::protocol::ToolResult {
    use cua_driver_core::protocol::{Content, ToolResult};
    let mut reply = ToolResult::text("probe ran");
    if let Some(len) = args["image_len"].as_u64() {
        reply
            .content
            .push(Content::image_png("iVBORw0K".repeat(len as usize / 8)));
    }
    if let Some(structured) = args.get("structured") {
        reply.structured_content = Some(structured.clone());
    }
    if let Some(levels) = args["nesting"].as_u64() {
        let nested = (0..levels).fold(serde_json::json!(1), |inner, _| serde_json::json!([inner]));
        reply.structured_content = Some(serde_json::json!({"windows": [], "nested": nested}));
    }
    reply.is_error = args["is_error"].as_bool();
    reply
}

/// Held by every test that owns the process-wide runtime.
pub fn test_runtime_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// A daemon serving a probe adapter on its own socket, never the default one.
#[cfg(unix)]
pub struct TestDaemon {
    directory: tempfile::TempDir,
    server: tokio::task::JoinHandle<anyhow::Result<()>>,
}

#[cfg(unix)]
impl TestDaemon {
    pub async fn start(sdk: Arc<cua_driver_live::SdkAdapter>) -> Self {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("d.sock");
        let path = socket.to_str().unwrap().to_owned();
        let server = tokio::spawn(async move { crate::serve::run_serve(sdk, &path, None).await });
        for _ in 0..100 {
            if socket.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        Self { directory, server }
    }

    pub fn socket(&self) -> std::path::PathBuf {
        self.directory.path().join("d.sock")
    }

    pub async fn send(
        &self,
        request: cua_driver_core::daemon::DaemonRequest,
    ) -> cua_driver_core::daemon::DaemonResponse {
        let socket = self.socket();
        tokio::task::spawn_blocking(move || {
            cua_driver_core::daemon::send_request(socket.to_str().unwrap(), &request)
        })
        .await
        .unwrap()
        .expect("daemon response")
    }

    pub async fn stop(self) {
        self.send(cua_driver_core::daemon::DaemonRequest::new("shutdown"))
            .await;
        self.server.await.unwrap().unwrap();
    }
}
