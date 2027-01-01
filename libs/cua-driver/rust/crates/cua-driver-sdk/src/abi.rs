// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Stable C ABI below the public typed SDK.
//!
//! The exported functions in this module are deliberately smaller and more
//! conservative than UniFFI's generated ABI. They use versioned symbols,
//! opaque handles, caller-visible ownership, and status codes that a future
//! non-Rust native core can reproduce without implementing UniFFI internals.

use crate::runtime::{DriverRuntime, RuntimeCreateError, RuntimeOptions, RuntimeSession};
use crate::{DriverError, DriverMetadata};
use cua_driver_core::{
    restrictions::{load_manifest, CAPABILITY_MANIFEST_APPROVED_ENV, CAPABILITY_MANIFEST_FILE_ENV},
    restrictions::{
        PermissionMode, DANGEROUS_BYPASS_ENV, DISABLE_UNRESTRICTED_ENV, PERMISSION_MODE_ENV,
    },
    wire::{DelegatedSessionRequest, SessionModeCeiling},
};
use serde::Deserialize;
use serde_json::Value;
use std::ffi::c_void;
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::Duration;
use tokio::sync::{oneshot, Notify};

pub const CUA_DRIVER_ABI_MAJOR: u16 = 1;
pub const CUA_DRIVER_ABI_MINOR: u16 = 3;
pub const CUA_DRIVER_ABI_PATCH: u16 = 0;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Version of the implementation-neutral Cua Driver ABI.
pub struct CuaDriverAbiVersion {
    pub struct_size: u32,
    pub major: u16,
    pub minor: u16,
    pub patch: u16,
    pub reserved: u16,
}

#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Stable status codes returned across the C ABI.
pub enum CuaDriverStatus {
    Ok = 0,
    InvalidArgument = 1,
    NullPointer = 2,
    RuntimeUnavailable = 3,
    Shutdown = 4,
    Cancelled = 5,
    Internal = 6,
    Panic = 7,
    RuntimeConflict = 8,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
/// Caller-owned byte buffer returned by the ABI.
/// Pass it to `cua_driver_buffer_free_v1`; freeing an empty buffer is harmless.
pub struct CuaDriverBuffer {
    pub data: *mut u8,
    pub len: usize,
    pub capacity: usize,
}

impl CuaDriverBuffer {
    const fn empty() -> Self {
        Self {
            data: ptr::null_mut(),
            len: 0,
            capacity: 0,
        }
    }

    fn from_string(value: String) -> Self {
        if value.is_empty() {
            return Self::empty();
        }
        let mut bytes = value.into_bytes();
        let buffer = Self {
            data: bytes.as_mut_ptr(),
            len: bytes.len(),
            capacity: bytes.capacity(),
        };
        std::mem::forget(bytes);
        buffer
    }
}

/// Opaque driver runtime handle.
pub struct CuaDriverHandle {
    runtime: Arc<DriverRuntime>,
}

/// Opaque session handle whose actions are already bound to one immutable
/// authorization context.
pub struct CuaDriverSessionHandle {
    session: Arc<RuntimeSession>,
}

struct OperationState {
    cancelled: AtomicBool,
    changed: Notify,
}

impl OperationState {
    fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            changed: Notify::new(),
        }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        // There is exactly one cancellation waiter per operation. `notify_one`
        // stores a permit when cancellation wins the race before that waiter
        // first polls; `notify_waiters` would lose that wake-up.
        self.changed.notify_one();
    }

    async fn cancelled(&self) {
        loop {
            let changed = self.changed.notified();
            if self.cancelled.load(Ordering::Acquire) {
                return;
            }
            changed.await;
        }
    }
}

/// Opaque token for one asynchronous operation.
pub struct CuaDriverOperation {
    state: Arc<OperationState>,
}

/// Completion callback for asynchronous operations. It is called exactly once
/// unless the process terminates. Result and error buffers are caller-owned.
pub type CuaDriverCompletionV1 = extern "C" fn(
    context: *mut c_void,
    status: CuaDriverStatus,
    result: CuaDriverBuffer,
    error: CuaDriverBuffer,
);

#[derive(Debug)]
struct AbiFailure {
    status: CuaDriverStatus,
    message: String,
}

impl AbiFailure {
    fn new(status: CuaDriverStatus, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct AbiDriverOptions {
    authorization: Option<AbiRuntimeAuthorizationOptions>,
    #[serde(deserialize_with = "configured_value")]
    excluded_apps: Option<cua_driver_core::ExcludedAppsPolicy>,
    #[serde(deserialize_with = "configured_value")]
    policy_file: Option<std::path::PathBuf>,
}

// Absence preserves compatibility. A present but damaged value (even JSON
// null) is a configuration error, never permission to run without a policy.
fn configured_value<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(d).map(Some)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AbiRuntimeAuthorizationOptions {
    allowed_modes: Vec<PermissionMode>,
    compatibility_mode: PermissionMode,
    #[serde(default)]
    compatibility_capability_manifest_path: Option<String>,
    unrestricted_acknowledged: bool,
    max_session_ttl_seconds: u64,
    max_idle_ttl_seconds: u64,
}

fn validate_explicit_authorization_sources(
    authorization: &AbiRuntimeAuthorizationOptions,
) -> Result<(), AbiFailure> {
    cua_driver_core::policy::validate_configured_policy().map_err(|error| {
        AbiFailure::new(
            CuaDriverStatus::InvalidArgument,
            format!("configured policy is invalid: {error}"),
        )
    })?;
    if std::env::var_os(PERMISSION_MODE_ENV).is_some()
        || std::env::var_os(DANGEROUS_BYPASS_ENV).is_some()
    {
        let compatibility_mode =
            cua_driver_core::restrictions::configured_permission_mode().map_err(|error| {
                AbiFailure::new(
                    CuaDriverStatus::InvalidArgument,
                    format!(
                        "explicit runtime authorization conflicts with invalid compatibility environment: {error}"
                    ),
                )
            })?;
        if compatibility_mode != authorization.compatibility_mode {
            return Err(AbiFailure::new(
                CuaDriverStatus::InvalidArgument,
                format!(
                    "explicit compatibility mode '{}' conflicts with trusted environment mode '{}'",
                    authorization.compatibility_mode.as_str(),
                    compatibility_mode.as_str(),
                ),
            ));
        }
    }

    if authorization
        .allowed_modes
        .contains(&PermissionMode::Unrestricted)
        && environment_flag(DISABLE_UNRESTRICTED_ENV)
    {
        return Err(AbiFailure::new(
            CuaDriverStatus::InvalidArgument,
            "explicit runtime ceiling conflicts with managed configuration disabling unrestricted mode",
        ));
    }

    let environment_manifest =
        std::env::var_os(CAPABILITY_MANIFEST_FILE_ENV).map(std::path::PathBuf::from);
    if let Some(environment_manifest) = environment_manifest {
        let Some(explicit_manifest) = authorization
            .compatibility_capability_manifest_path
            .as_deref()
            .map(std::path::Path::new)
        else {
            return Err(AbiFailure::new(
                CuaDriverStatus::InvalidArgument,
                "explicit runtime authorization conflicts with a compatibility capability-manifest environment value",
            ));
        };
        let environment_manifest =
            std::fs::canonicalize(&environment_manifest).map_err(|error| {
                AbiFailure::new(
                    CuaDriverStatus::InvalidArgument,
                    format!(
                        "canonicalize compatibility capability manifest {}: {error}",
                        environment_manifest.display()
                    ),
                )
            })?;
        let explicit_manifest = std::fs::canonicalize(explicit_manifest).map_err(|error| {
            AbiFailure::new(
                CuaDriverStatus::InvalidArgument,
                format!(
                    "canonicalize explicit compatibility capability manifest {}: {error}",
                    explicit_manifest.display()
                ),
            )
        })?;
        if environment_manifest != explicit_manifest {
            return Err(AbiFailure::new(
                CuaDriverStatus::InvalidArgument,
                "explicit compatibility capability manifest conflicts with the trusted environment path",
            ));
        }
    } else if environment_flag(CAPABILITY_MANIFEST_APPROVED_ENV)
        && authorization
            .compatibility_capability_manifest_path
            .is_none()
    {
        return Err(AbiFailure::new(
            CuaDriverStatus::InvalidArgument,
            "explicit runtime authorization conflicts with a compatibility capability-manifest approval",
        ));
    }
    Ok(())
}

fn runtime_options_from_abi(options: AbiDriverOptions) -> Result<RuntimeOptions, AbiFailure> {
    use cua_driver_core::restrictions::Restrictions;
    let invalid = |message: String| AbiFailure::new(CuaDriverStatus::InvalidArgument, message);
    cua_driver_core::restrictions::validate_configured_policy()
        .map_err(|e| invalid(e.to_string()))?;
    let mut restrictions = options
        .policy_file
        .as_deref()
        .map(Restrictions::from_policy_file)
        .transpose()
        .map_err(invalid)?;
    if let Some(exclusions) = options.excluded_apps {
        restrictions = Some(
            restrictions
                .unwrap_or_default()
                .with_excluded_apps(exclusions)
                .map_err(invalid)?,
        );
    }
    let mut runtime = match options.authorization {
        Some(authorization) => {
            validate_explicit_authorization_sources(&authorization)?;
            let ceiling = SessionModeCeiling::for_trusted_sessions(
                authorization.allowed_modes.clone(),
                authorization.unrestricted_acknowledged,
                Duration::from_secs(authorization.max_session_ttl_seconds),
                Duration::from_secs(authorization.max_idle_ttl_seconds),
            )
            .map_err(|error| AbiFailure::new(CuaDriverStatus::InvalidArgument, error))?;
            let manifest = authorization
                .compatibility_capability_manifest_path
                .as_deref()
                .map(std::path::Path::new)
                .map(load_manifest)
                .transpose()
                .map_err(|error| AbiFailure::new(CuaDriverStatus::InvalidArgument, error))?
                .map(Arc::new);
            RuntimeOptions::embedded_with_ceiling(
                ceiling,
                authorization.compatibility_mode,
                manifest,
            )
        }
        None => RuntimeOptions::embedded(),
    };
    runtime.restrictions = restrictions.map(Arc::new);
    Ok(runtime)
}

fn environment_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AbiTrustedSessionOptions {
    public_session: String,
    mode: PermissionMode,
    ttl_seconds: u64,
    idle_ttl_seconds: u64,
    #[serde(default)]
    capability_manifest_path: Option<String>,
    /// Host-generated lifecycle lease identity. This field is accepted only
    /// by the in-process Rust bridge; it is not part of the generated public
    /// TrustedSessionOptions record or any agent-visible tool schema.
    #[serde(default)]
    transport_session: Option<String>,
}

fn with_ffi_guard(
    out_error: *mut CuaDriverBuffer,
    operation: impl FnOnce() -> Result<(), AbiFailure>,
) -> CuaDriverStatus {
    unsafe {
        if !out_error.is_null() {
            *out_error = CuaDriverBuffer::empty();
        }
    }
    match catch_unwind(AssertUnwindSafe(operation)) {
        Ok(Ok(())) => CuaDriverStatus::Ok,
        Ok(Err(error)) => {
            unsafe { write_error(out_error, error.message) };
            error.status
        }
        Err(_) => {
            unsafe {
                write_error(
                    out_error,
                    "the native Cua Driver core panicked; no panic crossed the C ABI".into(),
                )
            };
            CuaDriverStatus::Panic
        }
    }
}

unsafe fn write_error(out_error: *mut CuaDriverBuffer, message: String) {
    if !out_error.is_null() {
        *out_error = CuaDriverBuffer::from_string(message);
    }
}

unsafe fn input_bytes<'a>(data: *const u8, len: usize) -> Result<&'a [u8], AbiFailure> {
    if len == 0 {
        return Ok(&[]);
    }
    if data.is_null() {
        return Err(AbiFailure::new(
            CuaDriverStatus::NullPointer,
            "non-empty input used a null data pointer",
        ));
    }
    Ok(std::slice::from_raw_parts(data, len))
}

unsafe fn required_handle<'a>(
    handle: *mut CuaDriverHandle,
) -> Result<&'a CuaDriverHandle, AbiFailure> {
    handle.as_ref().ok_or_else(|| {
        AbiFailure::new(
            CuaDriverStatus::NullPointer,
            "driver handle must not be null",
        )
    })
}

unsafe fn required_session_handle<'a>(
    handle: *mut CuaDriverSessionHandle,
) -> Result<&'a CuaDriverSessionHandle, AbiFailure> {
    handle.as_ref().ok_or_else(|| {
        AbiFailure::new(
            CuaDriverStatus::NullPointer,
            "session handle must not be null",
        )
    })
}

fn metadata_json() -> Result<String, AbiFailure> {
    serde_json::to_string(&DriverMetadata {
        driver_version: env!("CARGO_PKG_VERSION").into(),
        contract_version: cua_driver_contract::CONTRACT_VERSION.into(),
        tools_list_schema_version: cua_driver_contract::TOOLS_LIST_SCHEMA_VERSION.into(),
        capability_version: cua_driver_contract::CAPABILITY_VERSION.into(),
        mcp_protocol_version: cua_driver_contract::MCP_PROTOCOL_VERSION.into(),
        pid: std::process::id(),
        embedded: true,
        host_bundle_id: None,
    })
    .map_err(|error| AbiFailure::new(CuaDriverStatus::Internal, error.to_string()))
}

#[derive(Debug)]
struct AbiExecutor {
    runtime: tokio::runtime::Runtime,
    /// The first Per-Monitor V2 rejection reported by an executor thread.
    #[cfg(target_os = "windows")]
    dpi_failure: Arc<OnceLock<String>>,
}

impl AbiExecutor {
    fn handle(&self) -> &tokio::runtime::Handle {
        self.runtime.handle()
    }

    fn check_ready(&self) -> Result<(), AbiFailure> {
        #[cfg(target_os = "windows")]
        if let Some(error) = self.dpi_failure.get() {
            return Err(AbiFailure::new(
                CuaDriverStatus::RuntimeUnavailable,
                error.clone(),
            ));
        }
        Ok(())
    }
}

/// The executor that admits new GUI work: on Windows, only while every thread
/// it has started runs in the physical-pixel DPI context.
fn abi_executor() -> Result<&'static AbiExecutor, AbiFailure> {
    let executor = abi_executor_for_cleanup()?;
    executor.check_ready()?;
    Ok(executor)
}

/// On Windows, refuse to admit new GUI work unless the executor holds the
/// physical-pixel DPI contract. Elsewhere there is no such contract, and the
/// executor stays lazy: it starts on the first ABI invocation, so a host that
/// only uses in-process calls never leaves its threads running at exit.
fn require_physical_pixel_executor() -> Result<(), AbiFailure> {
    #[cfg(target_os = "windows")]
    abi_executor()?;
    Ok(())
}

// Shutdown must still revoke sessions and finalize recordings after a DPI
// failure. It neither admits GUI work nor reports physical-pixel results.
fn abi_executor_for_cleanup() -> Result<&'static AbiExecutor, AbiFailure> {
    static EXECUTOR: OnceLock<Result<AbiExecutor, String>> = OnceLock::new();
    match EXECUTOR.get_or_init(build_abi_executor) {
        Ok(executor) => Ok(executor),
        Err(error) => Err(AbiFailure::new(
            CuaDriverStatus::RuntimeUnavailable,
            format!("create Cua Driver ABI executor: {error}"),
        )),
    }
}

#[cfg(not(target_os = "windows"))]
fn build_abi_executor() -> Result<AbiExecutor, String> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("cua-driver-abi")
        .enable_all()
        .build()
        .map(|runtime| AbiExecutor { runtime })
        .map_err(|error| error.to_string())
}

/// The embedded SDK runs inside a host process whose DPI awareness it does
/// not control. Every executor thread, including blocking-pool threads added
/// later, switches itself to Per-Monitor V2 so capture and input see physical
/// pixels; the host's own threads keep their context.
#[cfg(target_os = "windows")]
fn build_abi_executor() -> Result<AbiExecutor, String> {
    let dpi_failure = Arc::new(OnceLock::new());
    let thread_failure = dpi_failure.clone();
    let (thread_started, thread_ready) = std::sync::mpsc::channel();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("cua-driver-abi")
        .enable_all()
        .on_thread_start(move || {
            if let Err(error) = platform_windows::dpi::use_per_monitor_v2_for_current_thread() {
                let _ = thread_failure.set(format!(
                    "initialize Windows physical-pixel context for Cua Driver ABI threads: {error}"
                ));
            }
            let _ = thread_started.send(());
        })
        .build()
        .map_err(|error| error.to_string())?;

    // Probe both async workers and one blocking worker so an OS without
    // Per-Monitor V2 fails creation instead of returning virtualized pixels.
    let probe = (|| {
        for _ in 0..2 {
            thread_ready
                .recv_timeout(Duration::from_secs(5))
                .map_err(|error| format!("start Cua Driver ABI async worker: {error}"))?;
        }
        let (blocking_started, blocking_ready) = std::sync::mpsc::channel();
        runtime.spawn_blocking(move || {
            let _ = blocking_started.send(());
        });
        blocking_ready
            .recv_timeout(Duration::from_secs(5))
            .map_err(|error| format!("start Cua Driver ABI blocking worker: {error}"))?;
        match dpi_failure.get() {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    })();
    if let Err(error) = probe {
        // Creation can run inside a host's Tokio task, where dropping a
        // runtime panics; release this one without blocking instead.
        runtime.shutdown_background();
        return Err(error);
    }
    Ok(AbiExecutor {
        runtime,
        dpi_failure,
    })
}

#[derive(Debug)]
enum InvokeMode {
    Regular,
    #[cfg(target_os = "windows")]
    Trusted {
        owner: Option<String>,
        view: bool,
    },
}

async fn invoke_runtime_to_json(
    runtime: Arc<DriverRuntime>,
    name: String,
    arguments: Value,
    mode: InvokeMode,
) -> Result<String, AbiFailure> {
    let shutdown_message = match mode {
        InvokeMode::Regular => "the Cua Driver SDK has been shut down",
        #[cfg(target_os = "windows")]
        InvokeMode::Trusted { .. } => "the owning Cua Driver runtime has been shut down",
    };
    let result = match mode {
        InvokeMode::Regular => runtime.invoke(&name, arguments).await,
        #[cfg(target_os = "windows")]
        InvokeMode::Trusted { owner, view } => {
            runtime.call(&name, arguments, owner.as_deref(), view).await
        }
    }
    .ok_or_else(|| AbiFailure::new(CuaDriverStatus::Shutdown, shutdown_message))?;
    serde_json::to_string(&result)
        .map_err(|error| AbiFailure::new(CuaDriverStatus::Internal, error.to_string()))
}

// Embedded tool invocations run on the ABI-owned executor rather than the
// caller's runtime; on Windows that includes trusted adapter calls.
// OperationGuard preserves cancellation when a Rust caller drops its await.
fn start_invoke_completion(
    runtime: Arc<DriverRuntime>,
    name: String,
    arguments: Value,
    mode: InvokeMode,
    callback: CuaDriverCompletionV1,
    context: *mut c_void,
) -> Result<*mut CuaDriverOperation, AbiFailure> {
    let executor = abi_executor()?.handle().clone();
    spawn_completion(
        executor,
        invoke_runtime_to_json(runtime, name, arguments, mode),
        callback,
        context,
    )
}

fn spawn_completion<F>(
    executor: tokio::runtime::Handle,
    future: F,
    callback: CuaDriverCompletionV1,
    context: *mut c_void,
) -> Result<*mut CuaDriverOperation, AbiFailure>
where
    F: Future<Output = Result<String, AbiFailure>> + Send + 'static,
{
    let state = Arc::new(OperationState::new());
    let operation = Box::new(CuaDriverOperation {
        state: state.clone(),
    });
    let context = context as usize;
    // Capture the live click veto on the caller's task, then scope it to
    // the actual work on the native executor. Neither the ABI payload nor
    // the completion callback carries the caller's native window identity.
    #[cfg(target_os = "windows")]
    let future = {
        use platform_windows::input::mouse::ClickAnchor;
        ClickAnchor::scope(ClickAnchor::current(), future)
    };
    // Task locals do not cross either spawn. Carry the caller's observation
    // policy to the operation itself, never to its completion callback.
    let future = cua_driver_core::desktop_state::Dispatch::current().scope(Box::pin(future));
    executor.spawn(async move {
        // A nested task converts a native panic into a JoinError so it cannot
        // unwind through either the callback or the exported C function.
        let mut work = tokio::spawn(future);
        let completed = tokio::select! {
            joined = &mut work => match joined {
                Ok(result) => result,
                Err(error) if error.is_panic() => Err(AbiFailure::new(
                    CuaDriverStatus::Panic,
                    "the native Cua Driver core panicked during an async operation",
                )),
                Err(error) => Err(AbiFailure::new(
                    CuaDriverStatus::Internal,
                    format!("native Cua Driver task failed: {error}"),
                )),
            },
            _ = state.cancelled() => {
                work.abort();
                Err(AbiFailure::new(
                    CuaDriverStatus::Cancelled,
                    "Cua Driver operation was cancelled",
                ))
            }
        };
        let (status, result, error) = match completed {
            Ok(result) => (
                CuaDriverStatus::Ok,
                CuaDriverBuffer::from_string(result),
                CuaDriverBuffer::empty(),
            ),
            Err(error) => (
                error.status,
                CuaDriverBuffer::empty(),
                CuaDriverBuffer::from_string(error.message),
            ),
        };
        callback(context as *mut c_void, status, result, error);
    });
    Ok(Box::into_raw(operation))
}

#[no_mangle]
/// Read the runtime ABI version into `out_version`.
pub unsafe extern "C" fn cua_driver_abi_version_v1(
    out_version: *mut CuaDriverAbiVersion,
) -> CuaDriverStatus {
    with_ffi_guard(ptr::null_mut(), || {
        let out_version = out_version.as_mut().ok_or_else(|| {
            AbiFailure::new(CuaDriverStatus::NullPointer, "out_version must not be null")
        })?;
        *out_version = CuaDriverAbiVersion {
            struct_size: std::mem::size_of::<CuaDriverAbiVersion>() as u32,
            major: CUA_DRIVER_ABI_MAJOR,
            minor: CUA_DRIVER_ABI_MINOR,
            patch: CUA_DRIVER_ABI_PATCH,
            reserved: 0,
        };
        Ok(())
    })
}

#[no_mangle]
/// Return whether this runtime supports a caller compiled for `major.minor`.
pub extern "C" fn cua_driver_abi_is_compatible_v1(major: u16, minor: u16) -> bool {
    major == CUA_DRIVER_ABI_MAJOR
        && matches!(
            minor.cmp(&CUA_DRIVER_ABI_MINOR),
            std::cmp::Ordering::Less | std::cmp::Ordering::Equal
        )
}

#[no_mangle]
/// Free and clear a buffer returned by this ABI. Repeated calls are harmless.
pub unsafe extern "C" fn cua_driver_buffer_free_v1(buffer: *mut CuaDriverBuffer) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let Some(buffer) = buffer.as_mut() else {
            return;
        };
        if !buffer.data.is_null() && buffer.capacity > 0 {
            drop(Vec::from_raw_parts(
                buffer.data,
                buffer.len,
                buffer.capacity,
            ));
        }
        *buffer = CuaDriverBuffer::empty();
    }));
}

#[no_mangle]
/// Create an in-process driver. `options_json` is empty or a UTF-8 JSON object.
/// Optional `policy_file` and `excluded_apps` narrow every session. Invalid
/// configuration returns INVALID_ARGUMENT and leaves the handle null.
/// It accepts an optional immutable `authorization` ceiling. Unknown fields fail closed.
pub unsafe extern "C" fn cua_driver_create_v1(
    options_json: *const u8,
    options_len: usize,
    out_handle: *mut *mut CuaDriverHandle,
    out_error: *mut CuaDriverBuffer,
) -> CuaDriverStatus {
    with_ffi_guard(out_error, || {
        let out_handle = out_handle.as_mut().ok_or_else(|| {
            AbiFailure::new(CuaDriverStatus::NullPointer, "out_handle must not be null")
        })?;
        *out_handle = ptr::null_mut();
        let bytes = input_bytes(options_json, options_len)?;
        let options = if bytes.is_empty() {
            AbiDriverOptions::default()
        } else {
            serde_json::from_slice(bytes).map_err(|error| {
                AbiFailure::new(
                    CuaDriverStatus::InvalidArgument,
                    format!("invalid driver options JSON: {error}"),
                )
            })?
        };
        let runtime_options = runtime_options_from_abi(options)?;
        // The embedded runtime promises physical-pixel capture and input on
        // Windows. Refuse creation if its owned executor cannot establish
        // that contract instead of returning virtualized results later.
        require_physical_pixel_executor()?;
        let runtime = DriverRuntime::create(runtime_options).map_err(runtime_create_failure)?;
        *out_handle = Box::into_raw(Box::new(CuaDriverHandle { runtime }));
        Ok(())
    })
}

#[no_mangle]
/// Destroy and clear a driver handle. Repeated calls are harmless.
pub unsafe extern "C" fn cua_driver_destroy_v1(handle: *mut *mut CuaDriverHandle) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let Some(handle) = handle.as_mut() else {
            return;
        };
        let owned = std::mem::replace(handle, ptr::null_mut());
        if !owned.is_null() {
            drop(Box::from_raw(owned));
        }
    }));
}

#[no_mangle]
/// Return whether the driver still accepts operations.
pub unsafe extern "C" fn cua_driver_is_available_v1(
    handle: *mut CuaDriverHandle,
    out_available: *mut bool,
    out_error: *mut CuaDriverBuffer,
) -> CuaDriverStatus {
    with_ffi_guard(out_error, || {
        let driver = required_handle(handle)?;
        let out_available = out_available.as_mut().ok_or_else(|| {
            AbiFailure::new(
                CuaDriverStatus::NullPointer,
                "out_available must not be null",
            )
        })?;
        // `runtime.is_running()` only describes shutdown state. An embedded
        // Windows runtime is also unavailable once its owned executor has
        // lost the physical-pixel DPI contract.
        *out_available = driver.runtime.is_running() && require_physical_pixel_executor().is_ok();
        Ok(())
    })
}

#[no_mangle]
/// Return driver metadata as caller-owned UTF-8 JSON.
pub unsafe extern "C" fn cua_driver_metadata_json_v1(
    handle: *mut CuaDriverHandle,
    out_json: *mut CuaDriverBuffer,
    out_error: *mut CuaDriverBuffer,
) -> CuaDriverStatus {
    with_ffi_guard(out_error, || {
        let driver = required_handle(handle)?;
        if !driver.runtime.is_running() {
            return Err(AbiFailure::new(
                CuaDriverStatus::Shutdown,
                "the Cua Driver SDK has been shut down",
            ));
        }
        let out_json = out_json.as_mut().ok_or_else(|| {
            AbiFailure::new(CuaDriverStatus::NullPointer, "out_json must not be null")
        })?;
        *out_json = CuaDriverBuffer::from_string(metadata_json()?);
        Ok(())
    })
}

#[no_mangle]
/// Return the canonical SDK/MCP tool inventory as caller-owned UTF-8 JSON.
pub unsafe extern "C" fn cua_driver_list_tools_json_v1(
    handle: *mut CuaDriverHandle,
    out_json: *mut CuaDriverBuffer,
    out_error: *mut CuaDriverBuffer,
) -> CuaDriverStatus {
    with_ffi_guard(out_error, || {
        let driver = required_handle(handle)?;
        let tools = driver
            .runtime
            .tools_list()
            .map_err(|error| AbiFailure::new(CuaDriverStatus::RuntimeUnavailable, error))?
            .ok_or_else(|| {
                AbiFailure::new(
                    CuaDriverStatus::Shutdown,
                    "the Cua Driver SDK has been shut down",
                )
            })?;
        let out_json = out_json.as_mut().ok_or_else(|| {
            AbiFailure::new(CuaDriverStatus::NullPointer, "out_json must not be null")
        })?;
        *out_json = CuaDriverBuffer::from_string(
            serde_json::to_string(&tools)
                .map_err(|error| AbiFailure::new(CuaDriverStatus::Internal, error.to_string()))?,
        );
        Ok(())
    })
}

#[no_mangle]
/// Invoke a named tool asynchronously. Cancellation is requested with
/// `cua_driver_operation_cancel_v1`; release the token after completion.
pub unsafe extern "C" fn cua_driver_invoke_v1(
    handle: *mut CuaDriverHandle,
    name: *const u8,
    name_len: usize,
    arguments_json: *const u8,
    arguments_len: usize,
    callback: Option<CuaDriverCompletionV1>,
    context: *mut c_void,
    out_operation: *mut *mut CuaDriverOperation,
    out_error: *mut CuaDriverBuffer,
) -> CuaDriverStatus {
    invoke_abi(
        handle,
        AbiTool::Named(name, name_len),
        (arguments_json, arguments_len),
        callback,
        context,
        out_operation,
        out_error,
    )
}

#[no_mangle]
/// Read the permitted default_apps summary in the list_apps result envelope.
/// Uses the completion and buffer ownership rules of cua_driver_invoke_v1.
pub unsafe extern "C" fn cua_driver_default_apps_v1(
    handle: *mut CuaDriverHandle,
    callback: Option<CuaDriverCompletionV1>,
    context: *mut c_void,
    out_operation: *mut *mut CuaDriverOperation,
    out_error: *mut CuaDriverBuffer,
) -> CuaDriverStatus {
    let arguments = br#"{"defaults_only":true}"#;
    invoke_abi(
        handle,
        AbiTool::Defaults,
        (arguments.as_ptr(), arguments.len()),
        callback,
        context,
        out_operation,
        out_error,
    )
}

#[no_mangle]
/// Read the foreground context. Uses the same completion and ownership
/// rules as cua_driver_invoke_v1. Protected titles and documents are null.
pub unsafe extern "C" fn cua_driver_active_context_v1(
    handle: *mut CuaDriverHandle,
    callback: Option<CuaDriverCompletionV1>,
    context: *mut c_void,
    out_operation: *mut *mut CuaDriverOperation,
    out_error: *mut CuaDriverBuffer,
) -> CuaDriverStatus {
    invoke_abi(
        handle,
        AbiTool::Context,
        (b"{}".as_ptr(), 2),
        callback,
        context,
        out_operation,
        out_error,
    )
}

#[no_mangle]
/// Read a native browser tab strip with JSON {pid, window_id}.
/// Uses the completion and buffer ownership rules of cua_driver_invoke_v1.
pub unsafe extern "C" fn cua_driver_browser_window_tabs_v1(
    handle: *mut CuaDriverHandle,
    arguments_json: *const u8,
    arguments_len: usize,
    callback: Option<CuaDriverCompletionV1>,
    context: *mut c_void,
    out_operation: *mut *mut CuaDriverOperation,
    out_error: *mut CuaDriverBuffer,
) -> CuaDriverStatus {
    invoke_abi(
        handle,
        AbiTool::BrowserWindowTabs,
        (arguments_json, arguments_len),
        callback,
        context,
        out_operation,
        out_error,
    )
}

#[no_mangle]
/// Select a native tab with JSON {pid, window_id, tab_ref}.
/// Uses the completion and buffer ownership rules of cua_driver_invoke_v1.
pub unsafe extern "C" fn cua_driver_select_browser_tab_v1(
    handle: *mut CuaDriverHandle,
    arguments_json: *const u8,
    arguments_len: usize,
    callback: Option<CuaDriverCompletionV1>,
    context: *mut c_void,
    out_operation: *mut *mut CuaDriverOperation,
    out_error: *mut CuaDriverBuffer,
) -> CuaDriverStatus {
    invoke_abi(
        handle,
        AbiTool::SelectBrowserTab,
        (arguments_json, arguments_len),
        callback,
        context,
        out_operation,
        out_error,
    )
}

#[no_mangle]
/// Read lock status with {} or wait for a change with {"after":"unlocked",
/// "timeout_ms":30000}. The returned operation is cancellable.
pub unsafe extern "C" fn cua_driver_screen_lock_v1(
    handle: *mut CuaDriverHandle,
    arguments_json: *const u8,
    arguments_len: usize,
    callback: Option<CuaDriverCompletionV1>,
    context: *mut c_void,
    out_operation: *mut *mut CuaDriverOperation,
    out_error: *mut CuaDriverBuffer,
) -> CuaDriverStatus {
    invoke_abi(
        handle,
        AbiTool::Lock,
        (arguments_json, arguments_len),
        callback,
        context,
        out_operation,
        out_error,
    )
}

#[no_mangle]
/// Invoke get_desktop_state with a required, nonempty capture_filter object.
/// The request can only narrow the runtime policy.
pub unsafe extern "C" fn cua_driver_capture_filtered_v1(
    handle: *mut CuaDriverHandle,
    arguments_json: *const u8,
    arguments_len: usize,
    callback: Option<CuaDriverCompletionV1>,
    context: *mut c_void,
    out_operation: *mut *mut CuaDriverOperation,
    out_error: *mut CuaDriverBuffer,
) -> CuaDriverStatus {
    invoke_abi(
        handle,
        AbiTool::Filtered,
        (arguments_json, arguments_len),
        callback,
        context,
        out_operation,
        out_error,
    )
}

#[derive(Clone, Copy)]
enum AbiTool {
    Named(*const u8, usize),
    Defaults,
    BrowserWindowTabs,
    SelectBrowserTab,
    Context,
    Lock,
    Filtered,
}

unsafe fn invoke_abi(
    handle: *mut CuaDriverHandle,
    tool: AbiTool,
    (arguments_json, arguments_len): (*const u8, usize),
    callback: Option<CuaDriverCompletionV1>,
    context: *mut c_void,
    out_operation: *mut *mut CuaDriverOperation,
    out_error: *mut CuaDriverBuffer,
) -> CuaDriverStatus {
    with_ffi_guard(out_error, || {
        let driver = required_handle(handle)?;
        let callback = callback.ok_or_else(|| {
            AbiFailure::new(
                CuaDriverStatus::NullPointer,
                "completion callback must not be null",
            )
        })?;
        let out_operation = out_operation.as_mut().ok_or_else(|| {
            AbiFailure::new(
                CuaDriverStatus::NullPointer,
                "out_operation must not be null",
            )
        })?;
        *out_operation = ptr::null_mut();
        let name = match tool {
            AbiTool::Defaults => "list_apps",
            AbiTool::BrowserWindowTabs => "browser_window_tabs",
            AbiTool::SelectBrowserTab => "select_browser_tab",
            AbiTool::Context => "active_context",
            AbiTool::Lock => "screen_lock",
            AbiTool::Filtered => "get_desktop_state",
            AbiTool::Named(name, len) => {
                std::str::from_utf8(input_bytes(name, len)?).map_err(|error| {
                    AbiFailure::new(
                        CuaDriverStatus::InvalidArgument,
                        format!("tool name must be UTF-8: {error}"),
                    )
                })?
            }
        }
        .to_owned();
        if name.is_empty() {
            return Err(AbiFailure::new(
                CuaDriverStatus::InvalidArgument,
                "tool name must not be empty",
            ));
        }
        let arguments: Value = serde_json::from_slice(input_bytes(arguments_json, arguments_len)?)
            .map_err(|error| {
                AbiFailure::new(
                    CuaDriverStatus::InvalidArgument,
                    format!("invalid tool arguments JSON: {error}"),
                )
            })?;
        if !arguments.is_object() {
            return Err(AbiFailure::new(
                CuaDriverStatus::InvalidArgument,
                "tool arguments must be a JSON object",
            ));
        }
        if matches!(tool, AbiTool::Filtered)
            && !arguments
                .get("capture_filter")
                .and_then(Value::as_object)
                .is_some_and(|filter| {
                    filter
                        .values()
                        .any(|v| v.as_array().is_some_and(|ids| !ids.is_empty()))
                })
        {
            return Err(AbiFailure::new(
                CuaDriverStatus::InvalidArgument,
                "a nonempty capture_filter is required",
            ));
        }
        *out_operation = start_invoke_completion(
            driver.runtime.clone(),
            name,
            arguments,
            InvokeMode::Regular,
            callback,
            context,
        )?;
        Ok(())
    })
}

#[no_mangle]
/// Create a trusted, immutable session binding below this runtime's ceiling.
///
/// This is a host API, not an agent tool. The returned handle carries its
/// authority in memory and cannot be reconstructed from a public session ID.
pub unsafe extern "C" fn cua_driver_session_create_v1(
    handle: *mut CuaDriverHandle,
    options_json: *const u8,
    options_len: usize,
    out_session: *mut *mut CuaDriverSessionHandle,
    out_error: *mut CuaDriverBuffer,
) -> CuaDriverStatus {
    with_ffi_guard(out_error, || {
        let driver = required_handle(handle)?;
        let out_session = out_session.as_mut().ok_or_else(|| {
            AbiFailure::new(CuaDriverStatus::NullPointer, "out_session must not be null")
        })?;
        *out_session = ptr::null_mut();
        let options: AbiTrustedSessionOptions =
            serde_json::from_slice(input_bytes(options_json, options_len)?).map_err(|error| {
                AbiFailure::new(
                    CuaDriverStatus::InvalidArgument,
                    format!("invalid trusted session options JSON: {error}"),
                )
            })?;
        if options.public_session.trim().is_empty() {
            return Err(AbiFailure::new(
                CuaDriverStatus::InvalidArgument,
                "public_session must not be empty",
            ));
        }
        // Creating a trusted session is a new GUI-work admission boundary. Do
        // not issue fresh authority after the embedded executor has lost the
        // physical-pixel DPI contract; cleanup of existing sessions remains
        // allowed.
        require_physical_pixel_executor()?;
        let capability_manifest = options
            .capability_manifest_path
            .as_deref()
            .map(|path| {
                cua_driver_core::restrictions::load_manifest(std::path::Path::new(path))
                    .map(Arc::new)
                    .map_err(|error| {
                        AbiFailure::new(
                            CuaDriverStatus::InvalidArgument,
                            format!("invalid capability manifest: {error}"),
                        )
                    })
            })
            .transpose()?;
        let request = DelegatedSessionRequest {
            public_session: options.public_session,
            transport_session: options
                .transport_session
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| format!("direct-{}", uuid::Uuid::new_v4())),
            mode: options.mode,
            ttl: Duration::from_secs(options.ttl_seconds),
            idle_ttl: Duration::from_secs(options.idle_ttl_seconds),
            capability_manifest,
        };
        let session = driver
            .runtime
            .create_trusted_session(request)
            .map_err(|error| {
                let status = if matches!(
                    error,
                    cua_driver_core::wire::SessionAuthorizationError::RuntimeUnavailable
                ) {
                    CuaDriverStatus::Shutdown
                } else {
                    CuaDriverStatus::InvalidArgument
                };
                AbiFailure::new(status, error.to_string())
            })?;
        *out_session = Box::into_raw(Box::new(CuaDriverSessionHandle { session }));
        Ok(())
    })
}

#[no_mangle]
/// Destroy a trusted session handle and revoke its connection-bound grants.
pub unsafe extern "C" fn cua_driver_session_destroy_v1(handle: *mut *mut CuaDriverSessionHandle) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let Some(handle) = handle.as_mut() else {
            return;
        };
        let owned = std::mem::replace(handle, ptr::null_mut());
        if !owned.is_null() {
            drop(Box::from_raw(owned));
        }
    }));
}

#[no_mangle]
/// Invoke through an already-bound trusted session context.
pub unsafe extern "C" fn cua_driver_session_invoke_v1(
    handle: *mut CuaDriverSessionHandle,
    name: *const u8,
    name_len: usize,
    arguments_json: *const u8,
    arguments_len: usize,
    callback: Option<CuaDriverCompletionV1>,
    context: *mut c_void,
    out_operation: *mut *mut CuaDriverOperation,
    out_error: *mut CuaDriverBuffer,
) -> CuaDriverStatus {
    with_ffi_guard(out_error, || {
        let session = required_session_handle(handle)?;
        let callback = callback.ok_or_else(|| {
            AbiFailure::new(
                CuaDriverStatus::NullPointer,
                "completion callback must not be null",
            )
        })?;
        let out_operation = out_operation.as_mut().ok_or_else(|| {
            AbiFailure::new(
                CuaDriverStatus::NullPointer,
                "out_operation must not be null",
            )
        })?;
        *out_operation = ptr::null_mut();
        let name = std::str::from_utf8(input_bytes(name, name_len)?)
            .map_err(|error| {
                AbiFailure::new(
                    CuaDriverStatus::InvalidArgument,
                    format!("tool name must be UTF-8: {error}"),
                )
            })?
            .to_owned();
        if name.is_empty() {
            return Err(AbiFailure::new(
                CuaDriverStatus::InvalidArgument,
                "tool name must not be empty",
            ));
        }
        let arguments: Value = serde_json::from_slice(input_bytes(arguments_json, arguments_len)?)
            .map_err(|error| {
                AbiFailure::new(
                    CuaDriverStatus::InvalidArgument,
                    format!("invalid tool arguments JSON: {error}"),
                )
            })?;
        if !arguments.is_object() {
            return Err(AbiFailure::new(
                CuaDriverStatus::InvalidArgument,
                "tool arguments must be a JSON object",
            ));
        }
        let session = session.session.clone();
        let executor = abi_executor()?.handle().clone();
        *out_operation = spawn_completion(
            executor,
            async move {
                let result = session.invoke(&name, arguments).await.ok_or_else(|| {
                    AbiFailure::new(
                        CuaDriverStatus::Shutdown,
                        "the owning Cua Driver runtime has been shut down",
                    )
                })?;
                serde_json::to_string(&result)
                    .map_err(|error| AbiFailure::new(CuaDriverStatus::Internal, error.to_string()))
            },
            callback,
            context,
        )?;
        Ok(())
    })
}

#[no_mangle]
/// Stop admission, drain admitted calls, and finalize SDK-owned resources.
pub unsafe extern "C" fn cua_driver_shutdown_v1(
    handle: *mut CuaDriverHandle,
    callback: Option<CuaDriverCompletionV1>,
    context: *mut c_void,
    out_operation: *mut *mut CuaDriverOperation,
    out_error: *mut CuaDriverBuffer,
) -> CuaDriverStatus {
    with_ffi_guard(out_error, || {
        let driver = required_handle(handle)?;
        let callback = callback.ok_or_else(|| {
            AbiFailure::new(
                CuaDriverStatus::NullPointer,
                "completion callback must not be null",
            )
        })?;
        let out_operation = out_operation.as_mut().ok_or_else(|| {
            AbiFailure::new(
                CuaDriverStatus::NullPointer,
                "out_operation must not be null",
            )
        })?;
        *out_operation = ptr::null_mut();
        let runtime = driver.runtime.clone();
        let executor = abi_executor_for_cleanup()?.handle().clone();
        *out_operation = spawn_completion(
            executor,
            async move {
                runtime.shutdown().await;
                Ok("null".into())
            },
            callback,
            context,
        )?;
        Ok(())
    })
}

#[no_mangle]
/// Request cancellation of an asynchronous operation.
pub unsafe extern "C" fn cua_driver_operation_cancel_v1(operation: *mut CuaDriverOperation) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(operation) = operation.as_ref() {
            operation.state.cancel();
        }
    }));
}

#[no_mangle]
/// Release and clear an operation token. Repeated calls are harmless.
pub unsafe extern "C" fn cua_driver_operation_release_v1(operation: *mut *mut CuaDriverOperation) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let Some(operation) = operation.as_mut() else {
            return;
        };
        let owned = std::mem::replace(operation, ptr::null_mut());
        if !owned.is_null() {
            drop(Box::from_raw(owned));
        }
    }));
}

struct CallbackResult {
    status: CuaDriverStatus,
    result: String,
    error: String,
}

struct CallbackContext {
    sender: oneshot::Sender<CallbackResult>,
}

extern "C" fn rust_completion(
    context: *mut c_void,
    status: CuaDriverStatus,
    mut result: CuaDriverBuffer,
    mut error: CuaDriverBuffer,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        let context = Box::from_raw(context.cast::<CallbackContext>());
        let result_text = copy_and_free_buffer(&mut result);
        let error_text = copy_and_free_buffer(&mut error);
        let _ = context.sender.send(CallbackResult {
            status,
            result: result_text,
            error: error_text,
        });
    }));
}

// Deliberately import the exported symbols back through their C linkage. This
// keeps the safe Rust SDK on the same ABI seam as Python, TypeScript, and C
// consumers instead of reaching around the boundary through Rust functions.
mod ffi {
    use super::{c_void, CuaDriverBuffer, CuaDriverCompletionV1, CuaDriverStatus};

    #[repr(C)]
    pub(super) struct Handle {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub(super) struct Operation {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub(super) struct Session {
        _private: [u8; 0],
    }

    unsafe extern "C" {
        #[link_name = "cua_driver_buffer_free_v1"]
        pub(super) fn buffer_free(buffer: *mut CuaDriverBuffer);
        #[link_name = "cua_driver_create_v1"]
        pub(super) fn create(
            options_json: *const u8,
            options_len: usize,
            out_handle: *mut *mut Handle,
            out_error: *mut CuaDriverBuffer,
        ) -> CuaDriverStatus;
        #[link_name = "cua_driver_destroy_v1"]
        pub(super) fn destroy(handle: *mut *mut Handle);
        #[link_name = "cua_driver_is_available_v1"]
        pub(super) fn is_available(
            handle: *mut Handle,
            out_available: *mut bool,
            out_error: *mut CuaDriverBuffer,
        ) -> CuaDriverStatus;
        #[link_name = "cua_driver_metadata_json_v1"]
        pub(super) fn metadata_json(
            handle: *mut Handle,
            out_json: *mut CuaDriverBuffer,
            out_error: *mut CuaDriverBuffer,
        ) -> CuaDriverStatus;
        #[link_name = "cua_driver_list_tools_json_v1"]
        pub(super) fn list_tools_json(
            handle: *mut Handle,
            out_json: *mut CuaDriverBuffer,
            out_error: *mut CuaDriverBuffer,
        ) -> CuaDriverStatus;
        #[link_name = "cua_driver_invoke_v1"]
        pub(super) fn invoke(
            handle: *mut Handle,
            name: *const u8,
            name_len: usize,
            arguments_json: *const u8,
            arguments_len: usize,
            callback: Option<CuaDriverCompletionV1>,
            context: *mut c_void,
            out_operation: *mut *mut Operation,
            out_error: *mut CuaDriverBuffer,
        ) -> CuaDriverStatus;
        #[link_name = "cua_driver_session_create_v1"]
        pub(super) fn session_create(
            handle: *mut Handle,
            options_json: *const u8,
            options_len: usize,
            out_session: *mut *mut Session,
            out_error: *mut CuaDriverBuffer,
        ) -> CuaDriverStatus;
        #[link_name = "cua_driver_session_destroy_v1"]
        pub(super) fn session_destroy(handle: *mut *mut Session);
        #[link_name = "cua_driver_session_invoke_v1"]
        pub(super) fn session_invoke(
            handle: *mut Session,
            name: *const u8,
            name_len: usize,
            arguments_json: *const u8,
            arguments_len: usize,
            callback: Option<CuaDriverCompletionV1>,
            context: *mut c_void,
            out_operation: *mut *mut Operation,
            out_error: *mut CuaDriverBuffer,
        ) -> CuaDriverStatus;
        // Declared for parity with the exported surface; in-process
        // shutdown runs on the caller's runtime (NativeAbiDriver::shutdown).
        #[allow(dead_code)]
        #[link_name = "cua_driver_shutdown_v1"]
        pub(super) fn shutdown(
            handle: *mut Handle,
            callback: Option<CuaDriverCompletionV1>,
            context: *mut c_void,
            out_operation: *mut *mut Operation,
            out_error: *mut CuaDriverBuffer,
        ) -> CuaDriverStatus;
        #[link_name = "cua_driver_operation_cancel_v1"]
        pub(super) fn operation_cancel(operation: *mut Operation);
        #[link_name = "cua_driver_operation_release_v1"]
        pub(super) fn operation_release(operation: *mut *mut Operation);
    }
}

unsafe fn copy_and_free_buffer(buffer: &mut CuaDriverBuffer) -> String {
    let value = if buffer.data.is_null() || buffer.len == 0 {
        String::new()
    } else {
        String::from_utf8_lossy(std::slice::from_raw_parts(buffer.data, buffer.len)).into_owned()
    };
    ffi::buffer_free(buffer);
    value
}

struct OperationGuard {
    operation: *mut ffi::Operation,
    completed: bool,
}

// The operation pointer is an owned token whose async work holds a separate
// Arc. Cancellation and release are thread-safe operations on that token.
unsafe impl Send for OperationGuard {}

impl OperationGuard {
    fn complete(mut self) {
        self.completed = true;
    }
}

impl Drop for OperationGuard {
    fn drop(&mut self) {
        unsafe {
            if !self.completed {
                ffi::operation_cancel(self.operation);
            }
            ffi::operation_release(&mut self.operation);
        }
    }
}

/// Safe Rust owner for the versioned native handle. All public embedded SDK
/// operations pass through the exported C ABI even while the native core is
/// statically linked into the same distribution.
pub(crate) struct NativeAbiDriver {
    handle: Mutex<*mut ffi::Handle>,
    runtime_scope_key: String,
}

pub(crate) struct NativeAbiSession {
    handle: Mutex<*mut ffi::Session>,
}

// The pointer is an owned opaque handle. Operations only read it while `self`
// is borrowed, and destruction requires exclusive `Drop` access.
unsafe impl Send for NativeAbiDriver {}
unsafe impl Sync for NativeAbiDriver {}

impl NativeAbiDriver {
    pub(crate) fn create_configured(options: Value) -> Result<Self, DriverError> {
        let options = options.to_string();
        let mut handle = ptr::null_mut();
        let mut error = CuaDriverBuffer::empty();
        let status =
            unsafe { ffi::create(options.as_ptr(), options.len(), &mut handle, &mut error) };
        status_result(status, &mut error, "create embedded runtime")?;
        let runtime_scope_key = unsafe {
            handle
                .cast::<CuaDriverHandle>()
                .as_ref()
                .expect("successful ABI creation returns a non-null handle")
                .runtime
                .runtime_scope_key()
        };
        Ok(Self {
            handle: Mutex::new(handle),
            runtime_scope_key,
        })
    }

    pub(crate) fn create_configured_with_authorization_provider(
        options: Value,
        provider: Arc<dyn cua_driver_core::wire::ProtectedConsentProvider>,
        activity_observer: Option<Arc<dyn crate::DriverActivityObserver>>,
    ) -> Result<Self, DriverError> {
        let options: AbiDriverOptions =
            serde_json::from_value(options).map_err(|error| DriverError::Configuration {
                reason: format!("invalid configured host options: {error}"),
            })?;
        let mut runtime_options =
            runtime_options_from_abi(options).map_err(|error| DriverError::Configuration {
                reason: error.message,
            })?;
        runtime_options.authorization_host = Some(provider);
        runtime_options.activity_observer = activity_observer;
        Self::create_for_host(runtime_options)
    }

    pub(crate) fn create_configured_with_activity_observer(
        options: Value,
        observer: Arc<dyn crate::DriverActivityObserver>,
    ) -> Result<Self, DriverError> {
        let options: AbiDriverOptions =
            serde_json::from_value(options).map_err(|error| DriverError::Configuration {
                reason: format!("invalid configured host options: {error}"),
            })?;
        let mut runtime_options =
            runtime_options_from_abi(options).map_err(|error| DriverError::Configuration {
                reason: error.message,
            })?;
        runtime_options.activity_observer = Some(observer);
        Self::create_for_host(runtime_options)
    }

    pub(crate) fn create_for_host(options: RuntimeOptions) -> Result<Self, DriverError> {
        require_physical_pixel_executor().map_err(|error| DriverError::Protocol {
            reason: error.message,
        })?;
        let runtime = DriverRuntime::create(options).map_err(map_runtime_create_error)?;
        let runtime_scope_key = runtime.runtime_scope_key();
        let handle = Box::into_raw(Box::new(CuaDriverHandle { runtime })).cast::<ffi::Handle>();
        Ok(Self {
            handle: Mutex::new(handle),
            runtime_scope_key,
        })
    }

    // This is the narrow ABI bridge between the public host options and the
    // runtime options. Keeping the fields explicit avoids exposing the
    // internal RuntimeOptions type across the bridge.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_configured_for_host(
        options: Value,
        cursor: cursor_overlay::CursorConfig,
        host_owns_permission_ux: bool,
        host_bundle_id: Option<String>,
        prepare_desktop_environment: bool,
        register_host_tools: Option<fn(&mut cua_driver_core::wire::Wire)>,
        authorization_host: Option<Arc<dyn cua_driver_core::wire::ProtectedConsentProvider>>,
        activity_observer: Option<Arc<dyn crate::DriverActivityObserver>>,
    ) -> Result<Self, DriverError> {
        let options: AbiDriverOptions =
            serde_json::from_value(options).map_err(|error| DriverError::Configuration {
                reason: format!("invalid configured host options: {error}"),
            })?;
        let mut runtime_options =
            runtime_options_from_abi(options).map_err(|error| DriverError::Configuration {
                reason: error.message,
            })?;
        runtime_options.cursor = cursor;
        runtime_options.host_owns_permission_ux = host_owns_permission_ux;
        runtime_options.host_bundle_id = host_bundle_id;
        runtime_options.prepare_desktop_environment = prepare_desktop_environment;
        runtime_options.register_host_tools = register_host_tools;
        runtime_options.authorization_host = authorization_host;
        runtime_options.activity_observer = activity_observer;
        Self::create_for_host(runtime_options)
    }

    fn raw_handle(&self) -> *mut ffi::Handle {
        *self.handle.lock().unwrap()
    }

    pub(crate) fn runtime_scope_key(&self) -> &str {
        &self.runtime_scope_key
    }

    pub(crate) fn local_runtime(&self) -> Option<&DriverRuntime> {
        // The handle belongs to self. Only Drop destroys it, and that
        // requires exclusive access after this borrow ends.
        unsafe {
            self.raw_handle()
                .cast::<CuaDriverHandle>()
                .as_ref()
                .map(|handle| handle.runtime.as_ref())
        }
    }

    pub(crate) fn set_awaiting_permissions(&self, awaiting: bool) {
        if let Some(runtime) = self.local_runtime() {
            runtime.set_awaiting_permissions(awaiting);
        }
    }

    pub(crate) fn permissions_pending_result(&self) -> Option<Value> {
        let refusal = self.local_runtime()?.permissions_pending_refusal()?;
        serde_json::to_value(refusal).ok()
    }

    pub(crate) fn is_available(&self) -> bool {
        let mut available = false;
        let mut error = CuaDriverBuffer::empty();
        let status = unsafe { ffi::is_available(self.raw_handle(), &mut available, &mut error) };
        let _ = status_result(status, &mut error, "query embedded runtime");
        status == CuaDriverStatus::Ok && available
    }

    pub(crate) fn metadata(&self) -> Result<DriverMetadata, DriverError> {
        let json = self.read_json(ffi::metadata_json, "read driver metadata")?;
        serde_json::from_str(&json).map_err(|error| DriverError::Protocol {
            reason: format!("invalid native metadata JSON: {error}"),
        })
    }

    pub(crate) fn tools_list(&self) -> Result<Value, DriverError> {
        let json = self.read_json(ffi::list_tools_json, "list native tools")?;
        serde_json::from_str(&json).map_err(|error| DriverError::Protocol {
            reason: format!("invalid native tools JSON: {error}"),
        })
    }

    pub(crate) fn create_session(&self, options: Value) -> Result<NativeAbiSession, DriverError> {
        let options = options.to_string();
        let mut handle = ptr::null_mut();
        let mut error = CuaDriverBuffer::empty();
        let status = unsafe {
            ffi::session_create(
                self.raw_handle(),
                options.as_ptr(),
                options.len(),
                &mut handle,
                &mut error,
            )
        };
        status_result(status, &mut error, "create trusted session")?;
        Ok(NativeAbiSession {
            handle: Mutex::new(handle),
        })
    }

    fn read_json(
        &self,
        function: unsafe extern "C" fn(
            *mut ffi::Handle,
            *mut CuaDriverBuffer,
            *mut CuaDriverBuffer,
        ) -> CuaDriverStatus,
        operation: &str,
    ) -> Result<String, DriverError> {
        let mut result = CuaDriverBuffer::empty();
        let mut error = CuaDriverBuffer::empty();
        let status = unsafe { function(self.raw_handle(), &mut result, &mut error) };
        status_result(status, &mut error, operation)?;
        Ok(unsafe { copy_and_free_buffer(&mut result) })
    }

    pub(crate) async fn invoke(&self, name: &str, arguments: Value) -> Result<Value, DriverError> {
        if self.raw_handle().is_null() {
            return Err(DriverError::Shutdown);
        }
        let arguments = serde_json::to_vec(&arguments).map_err(|error| DriverError::Protocol {
            reason: format!("serialize {name} ABI arguments: {error}"),
        })?;
        let (receiver, guard) = {
            let (sender, receiver) = oneshot::channel();
            let context = Box::into_raw(Box::new(CallbackContext { sender })).cast::<c_void>();
            let mut operation = ptr::null_mut();
            let mut error = CuaDriverBuffer::empty();
            let status = unsafe {
                ffi::invoke(
                    self.raw_handle(),
                    name.as_ptr(),
                    name.len(),
                    arguments.as_ptr(),
                    arguments.len(),
                    Some(rust_completion),
                    context,
                    &mut operation,
                    &mut error,
                )
            };
            if status != CuaDriverStatus::Ok {
                unsafe { drop(Box::from_raw(context.cast::<CallbackContext>())) };
                status_result(status, &mut error, name)?;
                return Err(DriverError::Protocol {
                    reason: format!("{name} ABI invocation failed without an error"),
                });
            }
            (
                receiver,
                OperationGuard {
                    operation,
                    completed: false,
                },
            )
        };
        let completed = receiver.await.map_err(|_| DriverError::Protocol {
            reason: format!("{name} ABI completion callback was dropped"),
        })?;
        guard.complete();
        if completed.status != CuaDriverStatus::Ok {
            return Err(map_status(completed.status, completed.error, name));
        }
        serde_json::from_str(&completed.result).map_err(|error| DriverError::Protocol {
            reason: format!("{name} returned invalid native JSON: {error}"),
        })
    }

    pub(crate) async fn invoke_trusted(
        &self,
        name: &str,
        arguments: Value,
        owner: Option<&str>,
        internal_browser_view: bool,
    ) -> Result<Value, DriverError> {
        let runtime = {
            let handle = *self.handle.lock().unwrap();
            if handle.is_null() {
                return Err(DriverError::Shutdown);
            }
            unsafe {
                handle
                    .cast::<CuaDriverHandle>()
                    .as_ref()
                    .expect("live ABI handle is non-null")
                    .runtime
                    .clone()
            }
        };
        // Elsewhere the caller's runtime is fine, and running there keeps the
        // ABI executor's blocking-pool threads from outliving the host.
        #[cfg(not(target_os = "windows"))]
        {
            let result = runtime
                .call(name, arguments, owner, internal_browser_view)
                .await
                .ok_or(DriverError::Shutdown)?;
            serde_json::to_value(result).map_err(|error| DriverError::Protocol {
                reason: format!("serialize {name} trusted-adapter result: {error}"),
            })
        }
        // A trusted adapter's caller runs in the host's DPI context, so on
        // Windows the call moves to the ABI executor's Per-Monitor V2 threads.
        #[cfg(target_os = "windows")]
        {
            let mode = InvokeMode::Trusted {
                owner: owner.map(str::to_owned),
                view: internal_browser_view,
            };
            self.invoke_on_executor_from_trusted_adapter(runtime, name, arguments, mode)
                .await
        }
    }

    #[cfg(target_os = "windows")]
    async fn invoke_on_executor_from_trusted_adapter(
        &self,
        runtime: Arc<DriverRuntime>,
        name: &str,
        arguments: Value,
        mode: InvokeMode,
    ) -> Result<Value, DriverError> {
        let (receiver, guard) = {
            let (sender, receiver) = oneshot::channel();
            let context = Box::into_raw(Box::new(CallbackContext { sender })).cast::<c_void>();
            let operation = match start_invoke_completion(
                runtime,
                name.to_owned(),
                arguments,
                mode,
                rust_completion,
                context,
            ) {
                Ok(operation) => operation,
                Err(error) => {
                    unsafe { drop(Box::from_raw(context.cast::<CallbackContext>())) };
                    return Err(map_status(error.status, error.message, name));
                }
            };
            (
                receiver,
                OperationGuard {
                    operation: operation.cast::<ffi::Operation>(),
                    completed: false,
                },
            )
        };
        let completed = receiver.await.map_err(|_| DriverError::Protocol {
            reason: format!("{name} trusted-adapter completion callback was dropped"),
        })?;
        guard.complete();
        if completed.status != CuaDriverStatus::Ok {
            return Err(map_status(completed.status, completed.error, name));
        }
        serde_json::from_str(&completed.result).map_err(|error| DriverError::Protocol {
            reason: format!("{name} returned invalid trusted-adapter JSON: {error}"),
        })
    }

    /// Shut down on the caller's runtime. The exported `cua_driver_shutdown_v1`
    /// runs the same `DriverRuntime::shutdown` on the ABI's private executor,
    /// whose blocking-pool threads then outlive the call; a host process that
    /// exits right after shutdown would leave them running (Memcheck reports
    /// them as possibly lost). In-process callers skip that hop.
    pub(crate) async fn shutdown(&self) -> Result<(), DriverError> {
        let runtime = {
            let handle = *self.handle.lock().unwrap();
            if handle.is_null() {
                return Err(DriverError::Shutdown);
            }
            unsafe {
                handle
                    .cast::<CuaDriverHandle>()
                    .as_ref()
                    .expect("live ABI handle is non-null")
                    .runtime
                    .clone()
            }
        };
        runtime.shutdown().await;
        Ok(())
    }
}

impl Drop for NativeAbiDriver {
    fn drop(&mut self) {
        let handle = self.handle.get_mut().unwrap();
        unsafe { ffi::destroy(handle) };
    }
}

unsafe impl Send for NativeAbiSession {}
unsafe impl Sync for NativeAbiSession {}

impl NativeAbiSession {
    pub(crate) fn close(&self) {
        let mut handle = self.handle.lock().unwrap();
        unsafe { ffi::session_destroy(&mut *handle) };
    }

    pub(crate) async fn invoke(&self, name: &str, arguments: Value) -> Result<Value, DriverError> {
        let arguments = serde_json::to_vec(&arguments).map_err(|error| DriverError::Protocol {
            reason: format!("serialize {name} session ABI arguments: {error}"),
        })?;
        let (receiver, guard) = {
            // Keep the session-handle lock through the synchronous FFI call.
            // `close()` is exported on the generated-language object and may
            // run concurrently from another thread/finalizer; reading the
            // pointer and then dropping the lock would let close free it
            // before `session_invoke` has retained the underlying session.
            let handle = self.handle.lock().unwrap();
            if handle.is_null() {
                return Err(DriverError::Shutdown);
            }
            let (sender, receiver) = oneshot::channel();
            let context = Box::into_raw(Box::new(CallbackContext { sender })).cast::<c_void>();
            let mut operation = ptr::null_mut();
            let mut error = CuaDriverBuffer::empty();
            let status = unsafe {
                ffi::session_invoke(
                    *handle,
                    name.as_ptr(),
                    name.len(),
                    arguments.as_ptr(),
                    arguments.len(),
                    Some(rust_completion),
                    context,
                    &mut operation,
                    &mut error,
                )
            };
            if status != CuaDriverStatus::Ok {
                unsafe { drop(Box::from_raw(context.cast::<CallbackContext>())) };
                status_result(status, &mut error, name)?;
                return Err(DriverError::Protocol {
                    reason: format!("{name} session ABI invocation failed without an error"),
                });
            }
            (
                receiver,
                OperationGuard {
                    operation,
                    completed: false,
                },
            )
        };
        let completed = receiver.await.map_err(|_| DriverError::Protocol {
            reason: format!("{name} session ABI completion callback was dropped"),
        })?;
        guard.complete();
        if completed.status != CuaDriverStatus::Ok {
            return Err(map_status(completed.status, completed.error, name));
        }
        serde_json::from_str(&completed.result).map_err(|error| DriverError::Protocol {
            reason: format!("{name} returned invalid session JSON: {error}"),
        })
    }
}

impl Drop for NativeAbiSession {
    fn drop(&mut self) {
        let handle = self.handle.get_mut().unwrap();
        unsafe { ffi::session_destroy(handle) };
    }
}

fn status_result(
    status: CuaDriverStatus,
    error: &mut CuaDriverBuffer,
    operation: &str,
) -> Result<(), DriverError> {
    let message = unsafe { copy_and_free_buffer(error) };
    if status == CuaDriverStatus::Ok {
        Ok(())
    } else {
        Err(map_status(status, message, operation))
    }
}

fn map_status(status: CuaDriverStatus, message: String, operation: &str) -> DriverError {
    match status {
        CuaDriverStatus::Shutdown => DriverError::Shutdown,
        CuaDriverStatus::RuntimeConflict => DriverError::RuntimeAlreadyExists,
        CuaDriverStatus::InvalidArgument | CuaDriverStatus::NullPointer => {
            DriverError::Configuration { reason: message }
        }
        _ => DriverError::Protocol {
            reason: format!("{operation}: {message}"),
        },
    }
}

fn runtime_create_failure(error: RuntimeCreateError) -> AbiFailure {
    match error {
        RuntimeCreateError::AlreadyExists => AbiFailure::new(
            CuaDriverStatus::RuntimeConflict,
            "runtime_already_exists: one direct Cua Driver runtime is already active in this process",
        ),
        RuntimeCreateError::Authorization(reason) => {
            AbiFailure::new(CuaDriverStatus::InvalidArgument, reason)
        }
        RuntimeCreateError::Unavailable(reason) => {
            AbiFailure::new(CuaDriverStatus::RuntimeUnavailable, reason)
        }
    }
}

fn map_runtime_create_error(error: RuntimeCreateError) -> DriverError {
    match error {
        RuntimeCreateError::AlreadyExists => DriverError::RuntimeAlreadyExists,
        RuntimeCreateError::Authorization(reason) => DriverError::Configuration { reason },
        RuntimeCreateError::Unavailable(reason) => DriverError::Protocol { reason },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn abi_layout_and_status_values_are_stable() {
        assert_eq!(std::mem::size_of::<CuaDriverAbiVersion>(), 12);
        assert_eq!(CuaDriverStatus::Ok as i32, 0);
        assert_eq!(CuaDriverStatus::Panic as i32, 7);
        assert_eq!(CuaDriverStatus::RuntimeConflict as i32, 8);
        assert!(cua_driver_abi_is_compatible_v1(1, 0));
        assert!(cua_driver_abi_is_compatible_v1(1, 1));
        assert!(cua_driver_abi_is_compatible_v1(1, 2));
        assert!(cua_driver_abi_is_compatible_v1(1, 3));
        assert!(!cua_driver_abi_is_compatible_v1(1, 4));
        assert!(!cua_driver_abi_is_compatible_v1(2, 0));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn abi_executor_threads_use_per_monitor_v2_including_late_workers() {
        use platform_windows::dpi::{current_thread_uses_per_monitor_v2, owned_thread};

        let executor = abi_executor().unwrap();
        // Hold a blocking worker so the next blocking task needs a thread the
        // pool creates after startup.
        let (occupied, ready) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let held = executor.runtime.spawn_blocking(move || {
            occupied.send(()).unwrap();
            let _ = released.recv_timeout(Duration::from_secs(10));
        });
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        let (worker, blocking, child) = executor.runtime.block_on(async {
            let worker = executor
                .runtime
                .spawn(async { current_thread_uses_per_monitor_v2() })
                .await
                .unwrap();
            let (blocking, child) = tokio::task::spawn_blocking(|| {
                let child = std::thread::spawn(owned_thread(current_thread_uses_per_monitor_v2))
                    .join()
                    .unwrap();
                (current_thread_uses_per_monitor_v2(), child)
            })
            .await
            .unwrap();
            (worker, blocking, child)
        });
        let _ = release.send(());
        executor.runtime.block_on(held).unwrap();

        assert!(worker);
        assert!(blocking);
        assert_eq!(child, Ok(true));
        executor.check_ready().unwrap();
    }

    #[test]
    fn generated_header_exposes_the_exported_v1_contract() {
        let header = include_str!("../../../include/cua_driver_abi.h");
        assert!(header.contains("Do not edit"));
        for declaration in [
            "#define CUA_DRIVER_ABI_MAJOR 1",
            "#define CUA_DRIVER_ABI_MINOR 3",
            "#define CUA_DRIVER_ABI_PATCH 0",
            "CUA_DRIVER_STATUS_OK = 0",
            "CUA_DRIVER_STATUS_INVALID_ARGUMENT = 1",
            "CUA_DRIVER_STATUS_NULL_POINTER = 2",
            "CUA_DRIVER_STATUS_RUNTIME_UNAVAILABLE = 3",
            "CUA_DRIVER_STATUS_SHUTDOWN = 4",
            "CUA_DRIVER_STATUS_CANCELLED = 5",
            "CUA_DRIVER_STATUS_INTERNAL = 6",
            "CUA_DRIVER_STATUS_PANIC = 7",
            "CUA_DRIVER_STATUS_RUNTIME_CONFLICT = 8",
            "cua_driver_abi_version_v1",
            "cua_driver_abi_is_compatible_v1",
            "cua_driver_buffer_free_v1",
            "cua_driver_create_v1",
            "cua_driver_destroy_v1",
            "cua_driver_is_available_v1",
            "cua_driver_metadata_json_v1",
            "cua_driver_list_tools_json_v1",
            "cua_driver_invoke_v1",
            "cua_driver_capture_filtered_v1",
            "cua_driver_active_context_v1",
            "cua_driver_default_apps_v1",
            "cua_driver_browser_window_tabs_v1",
            "cua_driver_select_browser_tab_v1",
            "cua_driver_screen_lock_v1",
            "cua_driver_session_create_v1",
            "cua_driver_session_destroy_v1",
            "cua_driver_session_invoke_v1",
            "cua_driver_shutdown_v1",
            "cua_driver_operation_cancel_v1",
            "cua_driver_operation_release_v1",
        ] {
            assert!(header.contains(declaration), "header omitted {declaration}");
        }
    }

    #[test]
    fn panic_is_contained_as_status() {
        let mut error = CuaDriverBuffer::empty();
        let status = with_ffi_guard(&mut error, || -> Result<(), AbiFailure> {
            panic!("contained test panic")
        });
        assert_eq!(status, CuaDriverStatus::Panic);
        let message = unsafe { copy_and_free_buffer(&mut error) };
        assert!(message.contains("no panic crossed"));
    }

    #[test]
    fn owned_buffers_and_handles_are_idempotently_released() {
        let _runtime_test = crate::runtime::TEST_RUNTIME_LOCK.blocking_lock();
        let mut buffer = CuaDriverBuffer::from_string("owned".into());
        unsafe {
            cua_driver_buffer_free_v1(&mut buffer);
            cua_driver_buffer_free_v1(&mut buffer);
        }
        assert!(buffer.data.is_null());

        let mut handle = ptr::null_mut();
        let mut error = CuaDriverBuffer::empty();
        let status = unsafe { cua_driver_create_v1(ptr::null(), 0, &mut handle, &mut error) };
        assert_eq!(status, CuaDriverStatus::Ok);
        unsafe {
            cua_driver_destroy_v1(&mut handle);
            cua_driver_destroy_v1(&mut handle);
        }
        assert!(handle.is_null());
    }

    #[test]
    fn abi_can_own_two_runtime_handles_concurrently() {
        let _runtime_test = crate::runtime::TEST_RUNTIME_LOCK.blocking_lock();
        let mut first = ptr::null_mut();
        let mut second = ptr::null_mut();
        let mut first_error = CuaDriverBuffer::empty();
        let mut second_error = CuaDriverBuffer::empty();
        assert_eq!(
            unsafe { cua_driver_create_v1(ptr::null(), 0, &mut first, &mut first_error) },
            CuaDriverStatus::Ok
        );
        assert_eq!(
            unsafe { cua_driver_create_v1(ptr::null(), 0, &mut second, &mut second_error) },
            CuaDriverStatus::Ok
        );
        assert!(!first.is_null());
        assert!(!second.is_null());
        assert_ne!(first, second);
        unsafe {
            cua_driver_destroy_v1(&mut first);
            cua_driver_destroy_v1(&mut second);
        }
        assert!(first.is_null());
        assert!(second.is_null());
    }

    #[tokio::test]
    async fn cancellation_completes_once_and_release_is_idempotent() {
        let (sender, receiver) = oneshot::channel();
        let context = Box::into_raw(Box::new(CallbackContext { sender })).cast::<c_void>();
        let mut operation = spawn_completion(
            abi_executor().unwrap().handle().clone(),
            async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok("never".into())
            },
            rust_completion,
            context,
        )
        .unwrap();
        unsafe {
            cua_driver_operation_cancel_v1(operation);
        }
        let completed = tokio::time::timeout(Duration::from_secs(1), receiver)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.status, CuaDriverStatus::Cancelled);
        unsafe {
            cua_driver_operation_release_v1(&mut operation);
            cua_driver_operation_release_v1(&mut operation);
        }
        assert!(operation.is_null());
    }

    #[tokio::test]
    async fn observation_is_carried_to_only_the_watched_native_operation() {
        use cua_driver_core::pacing::{self, StepPacing};
        use cua_driver_core::window_observation::with_observer;
        let dispatch = |expected| async move {
            let (sender, receiver) = oneshot::channel();
            let context = Box::into_raw(Box::new(CallbackContext { sender })).cast::<c_void>();
            let mut operation = spawn_completion(
                abi_executor().unwrap().handle().clone(),
                pacing::scope(StepPacing::Single, async move {
                    Ok((pacing::current() == expected).to_string())
                }),
                rust_completion,
                context,
            )
            .unwrap();
            let completed = receiver.await.unwrap();
            unsafe { cua_driver_operation_release_v1(&mut operation) };
            assert_eq!(completed.status, CuaDriverStatus::Ok);
            assert_eq!(completed.result, "true");
        };
        tokio::join!(
            with_observer(dispatch(StepPacing::Batched)),
            dispatch(StepPacing::Single)
        );
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn native_executor_keeps_a_planned_click_local_to_one_operation() {
        use platform_windows::input::mouse::ClickAnchor;
        use windows::core::w;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP,
        };

        // A hidden, test-owned window supplies the opaque identity. Neither
        // operation performs an input action or queries the user's desktop.
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                50,
                50,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };
        let bounds = cua_driver_contract::WindowBounds {
            x: 0.0,
            y: 0.0,
            width: 50.0,
            height: 50.0,
        };
        let anchor =
            ClickAnchor::bind(std::process::id(), window.0 as u64, &bounds, 50, [5, 5]).unwrap();
        unsafe { DestroyWindow(window) }.unwrap();

        let dispatch = |expected| async move {
            let (sender, receiver) = oneshot::channel();
            let context = Box::into_raw(Box::new(CallbackContext { sender })).cast::<c_void>();
            let mut operation = spawn_completion(
                abi_executor().unwrap().handle().clone(),
                async move { Ok((ClickAnchor::current() == expected).to_string()) },
                rust_completion,
                context,
            )
            .unwrap();
            let completed = receiver.await.unwrap();
            unsafe { cua_driver_operation_release_v1(&mut operation) };
            assert_eq!(completed.status, CuaDriverStatus::Ok);
            assert_eq!(completed.result, "true");
        };
        tokio::join!(
            ClickAnchor::scope(Some(anchor), dispatch(Some(anchor))),
            dispatch(None)
        );
    }
}
