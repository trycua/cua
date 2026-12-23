// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Private supervised-worker transport for the typed SDK.
//!
//! The worker owns one runtime in a directly spawned child process. Its only
//! control surface is the child's inherited stdin/stdout pair: there is no
//! socket path, listener, discovery, reconnect, or reattachment protocol.

use crate::{
    embedded::{allowed_environment_name, prevent_console_window, safe_environment},
    ConfiguredDriverOptions, DriverError, DriverMetadata, EmbeddedEnvironmentVariable,
    TrustedSessionOptions,
};
use cua_driver_core::process::{ManagedChild, ManagedChildBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const PRIVATE_WORKER_PROTOCOL_VERSION: u32 = 1;
const DEFAULT_STARTUP_TIMEOUT_MS: u64 = 10_000;
const DEFAULT_SHUTDOWN_TIMEOUT_MS: u64 = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, uniffi::Enum)]
#[serde(rename_all = "snake_case")]
pub enum ActionCompletion {
    NotStarted,
    Completed,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelRequest {
    pub protocol_version: u32,
    pub request_id: u64,
    pub generation: String,
    pub operation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_handle: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelResponse {
    pub protocol_version: u32,
    pub request_id: u64,
    pub generation: String,
    pub ok: bool,
    pub completion: ActionCompletion,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

impl ChannelResponse {
    pub fn ok(request_id: u64, generation: impl Into<String>, result: Value) -> ChannelResponse {
        ChannelResponse {
            protocol_version: PRIVATE_WORKER_PROTOCOL_VERSION,
            request_id,
            generation: generation.into(),
            ok: true,
            completion: ActionCompletion::Completed,
            result: Some(result),
            error: None,
            error_code: None,
        }
    }

    pub fn error(
        request_id: u64,
        generation: impl Into<String>,
        error_code: impl Into<String>,
        error: impl Into<String>,
        completion: ActionCompletion,
    ) -> ChannelResponse {
        ChannelResponse {
            protocol_version: PRIVATE_WORKER_PROTOCOL_VERSION,
            request_id,
            generation: generation.into(),
            ok: false,
            completion,
            result: None,
            error: Some(error.into()),
            error_code: Some(error_code.into()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerInitialization {
    pub configured_driver: ConfiguredDriverOptions,
    pub host_bundle_id: String,
}

#[derive(Debug, Clone)]
pub(crate) struct ValidatedWorkerOptions {
    pub binary_path: String,
    pub host_bundle_id: String,
    pub startup_timeout: Duration,
    pub shutdown_timeout: Duration,
    pub configured_driver: ConfiguredDriverOptions,
    pub environment: Vec<EmbeddedEnvironmentVariable>,
    pub inherit_stderr: bool,
}

struct WorkerProcess {
    child: Arc<Mutex<ManagedChild>>,
    stdin: Option<ChildStdin>,
    stdout: Option<BufReader<ChildStdout>>,
    next_request_id: u64,
    stopped: bool,
}

impl WorkerProcess {
    fn stop_and_reap(&mut self) {
        self.stdin.take();
        let mut child = self.child.lock().unwrap();
        match child.try_wait() {
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        self.stopped = true;
    }
}

// Use an OS-thread deadline rather than the host runtime's optional time driver
// or its potentially saturated blocking pool. The thread, not the caller's
// future, owns the expiry path: once armed it gates transmission, aborts queued
// shutdown work and schedules cleanup even if the caller stops waiting. Only
// the caller that wins shutdown admission arms it, so a losing caller's earlier
// deadline can never kill the worker during the winner's graceful budget. Only
// the shutdown task's completion stands an armed watchdog down, so a graceful
// shutdown does not retain a sleeping thread for its budget.
// The queued task's abort handle and the expiry share one lock, so whichever of
// registration and expiry comes second performs the abort.
enum AbortSlot {
    Pending,
    Registered(tokio::task::AbortHandle),
    Expired,
}

enum WatchdogSignal {
    Arm,
    StandDown,
}

struct ShutdownDeadline {
    signal: std::sync::mpsc::Sender<WatchdogSignal>,
    abort: Arc<Mutex<AbortSlot>>,
    expired: tokio::sync::oneshot::Receiver<DriverError>,
}

impl ShutdownDeadline {
    fn new(
        client: &Arc<PrivateWorkerClient>,
        deadline: Instant,
        transmission: &Arc<AtomicU8>,
    ) -> std::io::Result<Self> {
        let (signal, signals) = std::sync::mpsc::channel();
        let (notify, expired) = tokio::sync::oneshot::channel();
        let abort = Arc::new(Mutex::new(AbortSlot::Pending));
        let client = Arc::clone(client);
        let transmission = Arc::clone(transmission);
        let task = Arc::clone(&abort);
        std::thread::Builder::new()
            .name("cua-private-worker-deadline".into())
            .spawn(move || {
                // The caller arms or drops this sender synchronously right after
                // spawning, so this wait is brief. Without admission, never kill.
                if !matches!(signals.recv(), Ok(WatchdogSignal::Arm)) {
                    return;
                }
                // A disconnect without a stand-down means the shutdown task was
                // dropped unfinished, so expire now rather than at the deadline.
                if matches!(
                    signals.recv_timeout(deadline.saturating_duration_since(Instant::now())),
                    Ok(WatchdogSignal::StandDown)
                ) {
                    return;
                }
                let started = transmission.swap(2, Ordering::AcqRel) == 1;
                // Abort removes queued work; an already-running closure retains
                // its Arc until it returns. Cleanup does not use Tokio's pool.
                if let AbortSlot::Registered(task) = std::mem::replace(
                    &mut *task
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                    AbortSlot::Expired,
                ) {
                    task.abort();
                }
                let error = match client.schedule_cleanup() {
                    Ok(()) => PrivateWorkerClient::shutdown_deadline_error(started),
                    Err(error) => error,
                };
                let _ = notify.send(error);
            })?;
        Ok(Self {
            signal,
            abort,
            expired,
        })
    }
}

pub(crate) struct PrivateWorkerClient {
    generation: String,
    process: Mutex<WorkerProcess>,
    // Keep the exact owned Child accessible even while a request holds the pipe
    // lock in a blocking write/read. No PID lookup or process-group signalling.
    child: Arc<Mutex<ManagedChild>>,
    shutdown_started: AtomicBool,
    cleanup_started: AtomicBool,
    shutdown_timeout: Duration,
    #[cfg(test)]
    fail_cleanup_spawn: AtomicBool,
}

fn worker_command(options: &ValidatedWorkerOptions, generation: &str) -> Command {
    let mut command = Command::new(&options.binary_path);
    command
        .arg("__private-worker")
        .arg("--generation")
        .arg(generation)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(if options.inherit_stderr {
            Stdio::inherit()
        } else {
            Stdio::null()
        })
        .env_clear();
    for variable in safe_environment(&options.environment) {
        command.env(variable.name, variable.value);
    }
    command
}

fn worker_child_builder_base() -> ManagedChildBuilder {
    ManagedChild::builder().reap_on_drop()
}

fn worker_child_builder() -> ManagedChildBuilder {
    prevent_console_window(worker_child_builder_base())
}

impl PrivateWorkerClient {
    pub(crate) fn spawn(options: ValidatedWorkerOptions) -> Result<Arc<Self>, DriverError> {
        let generation = Uuid::new_v4().to_string();
        let mut command = worker_command(&options, &generation);

        let mut child = worker_child_builder()
            .spawn(&mut command)
            .map_err(|error| DriverError::Worker {
                reason: format!("spawn private worker {}: {error}", options.binary_path),
            })?;
        let stdin = child.take_stdin().ok_or_else(|| DriverError::Worker {
            reason: "private worker stdin was not piped".into(),
        })?;
        let stdout = child.take_stdout().ok_or_else(|| DriverError::Worker {
            reason: "private worker stdout was not piped".into(),
        })?;
        let child = Arc::new(Mutex::new(child));
        let client = Arc::new(Self {
            generation,
            process: Mutex::new(WorkerProcess {
                child: Arc::clone(&child),
                stdin: Some(stdin),
                stdout: Some(BufReader::new(stdout)),
                next_request_id: 1,
                stopped: false,
            }),
            child,
            shutdown_started: AtomicBool::new(false),
            cleanup_started: AtomicBool::new(false),
            shutdown_timeout: options.shutdown_timeout,
            #[cfg(test)]
            fail_cleanup_spawn: AtomicBool::new(false),
        });

        let host_bundle_id = options.host_bundle_id.clone();
        let initialization = serde_json::to_value(WorkerInitialization {
            configured_driver: options.configured_driver,
            host_bundle_id: options.host_bundle_id,
        })
        .map_err(|error| DriverError::Protocol {
            reason: format!("serialize private worker initialization: {error}"),
        })?;
        let request = ChannelRequest {
            protocol_version: PRIVATE_WORKER_PROTOCOL_VERSION,
            request_id: 0,
            generation: client.generation.clone(),
            operation: "initialize".into(),
            name: None,
            arguments: Some(initialization),
            session_handle: None,
        };
        let ready = client.request_with_timeout(request, options.startup_timeout)?;
        if ready.get("ready").and_then(Value::as_bool) != Some(true)
            || ready.get("pid").and_then(Value::as_u64) == Some(std::process::id() as u64)
            || ready.get("host_bundle_id").and_then(Value::as_str) != Some(host_bundle_id.as_str())
        {
            return Err(DriverError::Protocol {
                reason: "private worker readiness proof did not match the spawned host generation"
                    .into(),
            });
        }
        Ok(client)
    }

    pub(crate) fn is_available(&self) -> bool {
        if self.shutdown_started.load(Ordering::Acquire) {
            return false;
        }
        let mut process = self.process.lock().unwrap();
        if process.stopped {
            return false;
        }
        let status = process.child.lock().unwrap().try_wait();
        match status {
            Ok(None) => true,
            Ok(Some(_)) | Err(_) => {
                process.stopped = true;
                false
            }
        }
    }

    pub(crate) async fn metadata(self: &Arc<Self>) -> Result<DriverMetadata, DriverError> {
        let response = self.request_async("metadata", None, None, None).await?;
        serde_json::from_value(response).map_err(|error| DriverError::Protocol {
            reason: format!("private worker returned invalid metadata: {error}"),
        })
    }

    pub(crate) async fn list_tools(self: &Arc<Self>) -> Result<Value, DriverError> {
        self.request_async("list", None, None, None).await
    }

    pub(crate) async fn list_host_sessions(self: &Arc<Self>) -> Result<Value, DriverError> {
        self.request_async("sessions_list", None, None, None).await
    }

    pub(crate) async fn invoke(
        self: &Arc<Self>,
        name: &str,
        arguments: Value,
        session_handle: Option<String>,
    ) -> Result<Value, DriverError> {
        self.request_async(
            "call",
            Some(name.to_owned()),
            Some(arguments),
            session_handle,
        )
        .await
    }

    pub(crate) fn bind_session(
        self: &Arc<Self>,
        options: TrustedSessionOptions,
    ) -> Result<String, DriverError> {
        let arguments = serde_json::to_value(options).map_err(|error| DriverError::Protocol {
            reason: format!("serialize private worker session options: {error}"),
        })?;
        let response = self.request_sync("bind_session", None, Some(arguments), None)?;
        response
            .get("session_handle")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| DriverError::Protocol {
                reason: "private worker bind response omitted session_handle".into(),
            })
    }

    pub(crate) fn close_session(&self, session_handle: &str) {
        let _ = self.request_sync("close_session", None, None, Some(session_handle.to_owned()));
    }

    pub(crate) async fn shutdown(self: &Arc<Self>) -> Result<(), DriverError> {
        let deadline = Instant::now()
            .checked_add(self.shutdown_timeout)
            .ok_or_else(|| DriverError::Configuration {
                reason: "private-worker shutdown timeout exceeds the platform clock range".into(),
            })?;
        if self.shutdown_started.load(Ordering::Acquire) {
            return Err(DriverError::Shutdown);
        }
        // 0 = not transmitted, 1 = transmission may have started, 2 = expired.
        // The expiry gate also prevents a queued task from writing after timeout.
        let transmission = Arc::new(AtomicU8::new(0));
        // Allocate the fallible watchdog before retiring the client or submitting
        // work. A thread-spawn failure leaves admission open for a later retry.
        let ShutdownDeadline {
            signal,
            abort,
            mut expired,
        } = ShutdownDeadline::new(self, deadline, &transmission).map_err(|error| {
            DriverError::Worker {
                reason: format!("schedule private worker shutdown deadline: {error}"),
            }
        })?;
        if self.shutdown_started.swap(true, Ordering::AcqRel) {
            // Dropping the unarmed sender releases this watchdog without cleanup.
            return Err(DriverError::Shutdown);
        }
        let _ = signal.send(WatchdogSignal::Arm);
        let client = Arc::clone(self);
        let progress = Arc::clone(&transmission);
        // No await separates arming the watchdog from submitting this task, so
        // dropping the caller's future afterwards only stops it waiting.
        let mut task = tokio::task::spawn_blocking(move || {
            let result = client.shutdown_sync_until(deadline, &progress);
            let _ = signal.send(WatchdogSignal::StandDown);
            result
        });
        {
            let mut slot = abort
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if matches!(*slot, AbortSlot::Expired) {
                task.abort();
            } else {
                *slot = AbortSlot::Registered(task.abort_handle());
            }
        }
        tokio::select! {
            // Preserve timeout_at's preference for a completed task; the task
            // itself only reports success after observing exit by the deadline.
            biased;
            result = &mut task => match result {
                Ok(result) => result,
                // The watchdog aborted queued work at expiry; report its outcome.
                Err(error) if error.is_cancelled() => match expired.await {
                    Ok(error) => Err(error),
                    Err(_) => {
                        self.schedule_cleanup()?;
                        Err(Self::shutdown_deadline_error(
                            transmission.load(Ordering::Acquire) == 1,
                        ))
                    }
                },
                Err(error) => {
                    self.schedule_cleanup()?;
                    Err(DriverError::Worker {
                        reason: format!("join private worker shutdown: {error}"),
                    })
                }
            },
            Ok(error) = &mut expired => Err(error),
        }
    }

    fn shutdown_deadline_error(started: bool) -> DriverError {
        DriverError::ActionInterrupted {
            completion: if started {
                ActionCompletion::Unknown
            } else {
                ActionCompletion::NotStarted
            },
            reason: if started {
                "private worker shutdown exceeded its deadline; graceful exit was not observed"
            } else {
                "private worker shutdown deadline expired before transmission"
            }
            .into(),
        }
    }

    fn lock_process_until(&self, deadline: Instant) -> Option<MutexGuard<'_, WorkerProcess>> {
        loop {
            if Instant::now() >= deadline {
                return None;
            }
            match self.process.try_lock() {
                Ok(process) => return Some(process),
                Err(TryLockError::Poisoned(error)) => return Some(error.into_inner()),
                Err(TryLockError::WouldBlock) => std::thread::sleep(
                    Duration::from_millis(5)
                        .min(deadline.saturating_duration_since(Instant::now())),
                ),
            }
        }
    }

    fn schedule_cleanup(&self) -> Result<(), DriverError> {
        if self.cleanup_started.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let child = Arc::clone(&self.child);
        // The cleanup thread retains the Child through wait(), including when
        // the caller's deadline expires or its last client reference is dropped.
        // Never hold the request/pipe lock while waiting to acquire this owner.
        if let Err(error) = self.spawn_cleanup_thread(move || {
            let mut child = child
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !matches!(child.try_wait(), Ok(Some(_))) {
                let _ = child.kill();
                let _ = child.wait();
            }
        }) {
            // Every caller has already retired admission, so no later shutdown
            // retries this. Kill the child now rather than leaving it running
            // until the last client reference drops; Drop still reaps it.
            // Request I/O never holds this lock across a pipe read or write,
            // so this cannot wait behind a blocked pipe.
            {
                let mut child = self
                    .child
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !matches!(child.try_wait(), Ok(Some(_))) {
                    let _ = child.kill();
                    let _ = child.try_wait();
                }
            }
            self.cleanup_started.store(false, Ordering::Release);
            return Err(DriverError::Worker {
                reason: format!(
                    "schedule private worker cleanup: {error}; the worker was killed and is reaped when the client is dropped"
                ),
            });
        }
        Ok(())
    }

    fn spawn_cleanup_thread(&self, body: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
        #[cfg(test)]
        if self.fail_cleanup_spawn.load(Ordering::Acquire) {
            return Err(std::io::Error::other(
                "injected cleanup-thread spawn failure",
            ));
        }
        std::thread::Builder::new()
            .name("cua-private-worker-cleanup".into())
            .spawn(body)
            .map(drop)
    }

    fn shutdown_sync_until(
        &self,
        deadline: Instant,
        transmission: &AtomicU8,
    ) -> Result<(), DriverError> {
        let response = self.request_with_deadline(
            ChannelRequest {
                protocol_version: PRIVATE_WORKER_PROTOCOL_VERSION,
                request_id: 0, // Assigned under the request lock below.
                generation: self.generation.clone(),
                operation: "shutdown".into(),
                name: None,
                arguments: None,
                session_handle: None,
            },
            self.shutdown_timeout,
            Some((deadline, transmission)),
        );
        if let Err(error) = response {
            self.schedule_cleanup()?;
            return Err(error);
        }
        let Some(mut process) = self.lock_process_until(deadline) else {
            self.schedule_cleanup()?;
            return Err(Self::shutdown_deadline_error(true));
        };
        process.stdin.take();
        loop {
            let status = self.child.lock().unwrap().try_wait();
            if Instant::now() >= deadline || self.cleanup_started.load(Ordering::Acquire) {
                self.schedule_cleanup()?;
                return Err(Self::shutdown_deadline_error(true));
            }
            match status {
                Ok(Some(_)) => {
                    process.stopped = true;
                    return Ok(());
                }
                Ok(None) if Instant::now() < deadline => std::thread::sleep(
                    Duration::from_millis(5)
                        .min(deadline.saturating_duration_since(Instant::now())),
                ),
                Ok(None) => {
                    self.schedule_cleanup()?;
                    return Err(Self::shutdown_deadline_error(true));
                }
                Err(error) => {
                    self.schedule_cleanup()?;
                    return Err(DriverError::Worker {
                        reason: format!("wait for private worker: {error}"),
                    });
                }
            }
        }
    }

    async fn request_async(
        self: &Arc<Self>,
        operation: &str,
        name: Option<String>,
        arguments: Option<Value>,
        session_handle: Option<String>,
    ) -> Result<Value, DriverError> {
        let client = self.clone();
        let operation = operation.to_owned();
        tokio::task::spawn_blocking(move || {
            client.request_sync(&operation, name, arguments, session_handle)
        })
        .await
        .map_err(|error| DriverError::Worker {
            reason: format!("join private worker request: {error}"),
        })?
    }

    fn request_sync(
        &self,
        operation: &str,
        name: Option<String>,
        arguments: Option<Value>,
        session_handle: Option<String>,
    ) -> Result<Value, DriverError> {
        if self.shutdown_started.load(Ordering::Acquire) {
            return Err(DriverError::Shutdown);
        }
        let request_id = {
            let mut process = self.process.lock().unwrap();
            let request_id = process.next_request_id;
            process.next_request_id = process.next_request_id.saturating_add(1);
            request_id
        };
        self.request_with_timeout(
            ChannelRequest {
                protocol_version: PRIVATE_WORKER_PROTOCOL_VERSION,
                request_id,
                generation: self.generation.clone(),
                operation: operation.into(),
                name,
                arguments,
                session_handle,
            },
            Duration::from_secs(120),
        )
    }

    fn request_with_timeout(
        &self,
        request: ChannelRequest,
        timeout: Duration,
    ) -> Result<Value, DriverError> {
        self.request_with_deadline(request, timeout, None)
    }

    fn request_with_deadline(
        &self,
        mut request: ChannelRequest,
        timeout: Duration,
        shutdown: Option<(Instant, &AtomicU8)>,
    ) -> Result<Value, DriverError> {
        let mut process = if let Some((deadline, _)) = shutdown {
            self.lock_process_until(deadline)
                .ok_or_else(|| Self::shutdown_deadline_error(false))?
        } else {
            self.process.lock().unwrap()
        };
        if shutdown.is_none() && self.shutdown_started.load(Ordering::Acquire) {
            return Err(DriverError::Shutdown);
        }
        if shutdown.is_some() {
            request.request_id = process.next_request_id;
            process.next_request_id = process.next_request_id.saturating_add(1);
        }
        if process.stopped {
            return Err(DriverError::Shutdown);
        }
        if process
            .child
            .lock()
            .unwrap()
            .try_wait()
            .ok()
            .flatten()
            .is_some()
        {
            process.stopped = true;
            return Err(DriverError::ActionInterrupted {
                completion: ActionCompletion::NotStarted,
                reason: "private worker exited before the request was written".into(),
            });
        }

        let line = serde_json::to_string(&request).map_err(|error| DriverError::Protocol {
            reason: format!("serialize private worker request: {error}"),
        })?;
        let stdin = process.stdin.as_mut().ok_or(DriverError::Shutdown)?;
        if let Some((deadline, transmission)) = shutdown {
            if Instant::now() >= deadline
                || transmission
                    .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
            {
                return Err(Self::shutdown_deadline_error(false));
            }
        }
        if let Err(error) = stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.write_all(b"\n"))
            .and_then(|()| stdin.flush())
        {
            process.stop_and_reap();
            return Err(DriverError::ActionInterrupted {
                completion: ActionCompletion::Unknown,
                reason: format!("write private worker request: {error}"),
            });
        }

        // Anonymous pipes do not expose a portable read-timeout API. A helper
        // thread owns this one blocking read and returns the reader afterward.
        let stdout = process.stdout.take().ok_or_else(|| DriverError::Worker {
            reason: "private worker response reader is unavailable".into(),
        })?;
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let reader = std::thread::spawn(move || {
            let mut stdout = stdout;
            let mut line = String::new();
            let result = stdout.read_line(&mut line);
            let _ = tx.send((stdout, result, line));
        });
        let remaining = shutdown.map_or(timeout, |(deadline, _)| {
            deadline.saturating_duration_since(Instant::now())
        });
        let (stdout, read, response_line) = match rx.recv_timeout(remaining) {
            Ok(response) => response,
            Err(_) => {
                if shutdown.is_some() {
                    self.schedule_cleanup()?;
                    // Retain this running shutdown task and its client until
                    // the blocking reader releases its pipe after termination.
                    let _ = reader.join();
                    return Err(Self::shutdown_deadline_error(true));
                }
                process.stop_and_reap();
                return Err(DriverError::ActionInterrupted {
                    completion: ActionCompletion::Unknown,
                    reason: format!(
                        "private worker did not answer request {} within {}ms",
                        request.request_id,
                        timeout.as_millis()
                    ),
                });
            }
        };
        process.stdout = Some(stdout);
        let read = match read {
            Ok(read) => read,
            Err(error) => {
                process.stop_and_reap();
                return Err(DriverError::ActionInterrupted {
                    completion: ActionCompletion::Unknown,
                    reason: format!("read private worker response: {error}"),
                });
            }
        };
        if read == 0 {
            process.stop_and_reap();
            return Err(DriverError::ActionInterrupted {
                completion: ActionCompletion::Unknown,
                reason: "private worker channel closed before completion was reported".into(),
            });
        }
        let response: ChannelResponse = match serde_json::from_str(&response_line) {
            Ok(response) => response,
            Err(error) => {
                process.stop_and_reap();
                return Err(DriverError::Protocol {
                    reason: format!("parse private worker response: {error}"),
                });
            }
        };
        if response.protocol_version != PRIVATE_WORKER_PROTOCOL_VERSION
            || response.request_id != request.request_id
            || response.generation != self.generation
        {
            process.stop_and_reap();
            return Err(DriverError::Protocol {
                reason: "private worker response identity mismatch".into(),
            });
        }
        if response.completion == ActionCompletion::Unknown {
            return Err(DriverError::ActionInterrupted {
                completion: ActionCompletion::Unknown,
                reason: response
                    .error
                    .unwrap_or_else(|| "private worker completion is unknown".into()),
            });
        }
        if response.ok && response.completion != ActionCompletion::Completed {
            return Err(DriverError::Protocol {
                reason: "private worker reported success without completed execution".into(),
            });
        }
        if !response.ok {
            return Err(DriverError::Worker {
                reason: format!(
                    "{}: {}",
                    response.error_code.as_deref().unwrap_or("worker_error"),
                    response.error.as_deref().unwrap_or("request failed")
                ),
            });
        }
        Ok(response.result.unwrap_or(Value::Null))
    }
}

impl Drop for PrivateWorkerClient {
    fn drop(&mut self) {
        let Ok(process) = self.process.get_mut() else {
            return;
        };
        process.stop_and_reap();
    }
}

pub(crate) fn validate_worker_options(
    binary_path: String,
    host_bundle_id: String,
    startup_timeout_ms: Option<u64>,
    shutdown_timeout_ms: Option<u64>,
    configured_driver: ConfiguredDriverOptions,
    environment: Vec<EmbeddedEnvironmentVariable>,
    inherit_stderr: bool,
) -> Result<ValidatedWorkerOptions, DriverError> {
    if binary_path.trim().is_empty() || !std::path::Path::new(&binary_path).is_absolute() {
        return Err(DriverError::Configuration {
            reason: "private worker binary_path must be absolute and non-empty".into(),
        });
    }
    if host_bundle_id.trim().is_empty()
        || host_bundle_id.len() > 255
        || host_bundle_id
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(DriverError::Configuration {
            reason:
                "private worker host_bundle_id must be 1-255 non-whitespace, non-control characters"
                    .into(),
        });
    }
    let startup_timeout_ms = startup_timeout_ms.unwrap_or(DEFAULT_STARTUP_TIMEOUT_MS);
    let shutdown_timeout_ms = shutdown_timeout_ms.unwrap_or(DEFAULT_SHUTDOWN_TIMEOUT_MS);
    if startup_timeout_ms == 0 || shutdown_timeout_ms == 0 {
        return Err(DriverError::Configuration {
            reason: "private worker startup and shutdown timeouts must be positive".into(),
        });
    }
    for variable in &environment {
        if !allowed_environment_name(&variable.name)
            || variable.name.contains('=')
            || variable.name.contains('\0')
            || variable.value.contains('\0')
        {
            return Err(DriverError::Configuration {
                reason: format!(
                    "environment variable {} is not in the private-worker safe allowlist",
                    variable.name
                ),
            });
        }
    }
    Ok(ValidatedWorkerOptions {
        binary_path,
        host_bundle_id,
        startup_timeout: Duration::from_millis(startup_timeout_ms),
        shutdown_timeout: Duration::from_millis(shutdown_timeout_ms),
        configured_driver,
        environment,
        inherit_stderr,
    })
}

#[cfg(test)]
mod shutdown_tests;

#[cfg(test)]
mod tests {
    #[cfg(target_os = "windows")]
    use super::worker_child_builder;
    use super::{worker_child_builder_base, worker_command, ValidatedWorkerOptions};
    use crate::embedded::{
        allowed_environment_name, inherited_managed_environment_name,
        prevent_console_window_for_host,
    };
    use crate::{
        ConfiguredDriverOptions, EmbeddedEnvironmentVariable, RuntimeAuthorizationOptions,
        SessionPermissionMode,
    };
    use cua_driver_core::process::ManagedChild;
    use std::ffi::OsStr;
    #[cfg(target_os = "windows")]
    use std::process::{Command, Stdio};
    use std::time::Duration;

    #[test]
    fn managed_authorization_is_inherited_but_cannot_be_overridden() {
        for name in [
            "CUA_DRIVER_DISABLE_UNRESTRICTED",
            "CUA_DRIVER_MANAGED_POLICY_FILE",
            "CUA_DRIVER_CAPABILITY_MANIFEST_FILE",
            "CUA_DRIVER_CAPABILITY_MANIFEST_APPROVED",
        ] {
            assert!(inherited_managed_environment_name(name));
            assert!(
                !allowed_environment_name(name),
                "caller-provided worker environment must not override {name}"
            );
        }
    }

    #[test]
    fn worker_command_sets_protocol_args_and_clears_environment() {
        let binary = if cfg!(windows) {
            r"C:\cua\cua-driver.exe"
        } else {
            "/opt/cua/cua-driver"
        };
        let options = ValidatedWorkerOptions {
            binary_path: binary.into(),
            host_bundle_id: "com.example.host".into(),
            startup_timeout: Duration::from_secs(10),
            shutdown_timeout: Duration::from_secs(2),
            configured_driver: ConfiguredDriverOptions {
                authorization: RuntimeAuthorizationOptions {
                    allowed_modes: vec![SessionPermissionMode::Standard],
                    compatibility_mode: SessionPermissionMode::Standard,
                    compatibility_capability_manifest_path: None,
                    unrestricted_acknowledged: false,
                    max_session_ttl_seconds: 60,
                    max_idle_ttl_seconds: 30,
                },
            },
            environment: vec![
                EmbeddedEnvironmentVariable {
                    name: "CUA_DRIVER_KEY_GAP_MS".into(),
                    value: "3".into(),
                },
                EmbeddedEnvironmentVariable {
                    name: "UNALLOWLISTED_SECRET".into(),
                    value: "hidden".into(),
                },
            ],
            inherit_stderr: false,
        };
        let command = worker_command(&options, "gen-123");
        assert_eq!(command.get_program(), OsStr::new(binary));
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(
            args,
            vec![
                OsStr::new("__private-worker"),
                OsStr::new("--generation"),
                OsStr::new("gen-123"),
            ]
        );
        let envs: Vec<_> = command.get_envs().collect();
        assert!(envs.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("CUA_DRIVER_KEY_GAP_MS") && *v == Some(OsStr::new("3"))
        }));
        assert!(!envs
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("UNALLOWLISTED_SECRET")));
        assert!(envs.iter().all(|(k, v)| {
            v.is_some() && {
                let name = k.to_string_lossy();
                allowed_environment_name(&name) || inherited_managed_environment_name(&name)
            }
        }));
    }

    #[test]
    fn private_worker_builder_suppresses_console_window_only_without_host_console() {
        assert_eq!(
            prevent_console_window_for_host(worker_child_builder_base(), false),
            ManagedChild::builder().reap_on_drop().no_window()
        );
        assert_eq!(
            prevent_console_window_for_host(worker_child_builder_base(), true),
            ManagedChild::builder().reap_on_drop()
        );
        // Existing builder-managed flags (such as kill_with_owner) stay intact
        // so ManagedChildBuilder combines them instead of overwriting flags.
        assert_eq!(
            prevent_console_window_for_host(worker_child_builder_base().kill_with_owner(), false),
            ManagedChild::builder()
                .reap_on_drop()
                .kill_with_owner()
                .no_window()
        );
        assert_eq!(
            prevent_console_window_for_host(worker_child_builder_base().kill_with_owner(), true),
            ManagedChild::builder().reap_on_drop().kill_with_owner()
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn private_worker_console_window_follows_the_host_console() {
        use std::os::windows::process::CommandExt as _;

        const ROLE: &str = "CUA_DRIVER_SDK_TEST_WORKER_CONSOLE_ROLE";
        const HOST_PID: &str = "CUA_DRIVER_SDK_TEST_WORKER_CONSOLE_HOST_PID";
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetConsoleCP() -> u32;
            fn GetConsoleWindow() -> *mut std::ffi::c_void;
            fn GetConsoleProcessList(list: *mut u32, count: u32) -> u32;
        }
        let rerun = [
            "--exact",
            "worker::tests::private_worker_console_window_follows_the_host_console",
            "--nocapture",
        ];
        let assert_probe_passed = |output: std::process::Output| {
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };

        match std::env::var(ROLE).as_deref() {
            Ok("probe-without-console") => {
                let window = unsafe { GetConsoleWindow() };
                assert!(
                    window.is_null(),
                    "a console window was opened for the private worker"
                );
            }
            Ok("probe-with-console") => {
                let host: u32 = std::env::var(HOST_PID).unwrap().parse().unwrap();
                let mut attached = [0u32; 64];
                let count = unsafe { GetConsoleProcessList(attached.as_mut_ptr(), 64) } as usize;
                assert!(
                    attached[..count.min(64)].contains(&host),
                    "the private worker left its host's console"
                );
            }
            Ok(host @ ("host-without-console" | "host-with-console")) => {
                let expect_console = host == "host-with-console";
                assert_eq!(
                    unsafe { GetConsoleCP() } != 0,
                    expect_console,
                    "unexpected host console state for {host}"
                );
                let mut probe = Command::new(std::env::current_exe().unwrap());
                probe
                    .args(rerun)
                    .env(ROLE, host.replace("host-", "probe-"))
                    .env(HOST_PID, std::process::id().to_string())
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                let child = worker_child_builder().spawn(&mut probe).unwrap();
                assert_probe_passed(child.wait_with_output().unwrap());
            }
            _ => {
                for (host, flags) in [
                    ("host-without-console", DETACHED_PROCESS),
                    ("host-with-console", CREATE_NO_WINDOW),
                ] {
                    let output = Command::new(std::env::current_exe().unwrap())
                        .args(rerun)
                        .env(ROLE, host)
                        .creation_flags(flags)
                        .output()
                        .unwrap();
                    assert_probe_passed(output);
                }
            }
        }
    }
}
