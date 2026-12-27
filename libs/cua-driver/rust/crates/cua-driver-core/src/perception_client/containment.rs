// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Bounded external-process containment for the optional perception worker.
//!
//! [`spawn`] either installs every boundary its platform module describes or
//! fails before the worker executes one instruction; there is no weaker mode.
//!
//! On every platform the worker gets an empty environment, private piped stdio
//! and a private working directory, is bounded in memory and CPU time, cannot
//! start another process, and dies with the Driver. Beyond that:
//!
//! - Linux adds `PR_SET_PDEATHSIG`, `RLIMIT_*`, a Landlock allowlist for reads,
//!   executes and writes, and a seccomp filter that denies sockets, `io_uring`,
//!   process creation and cross-process memory access.
//! - macOS adds a parent-death sentinel, `RLIMIT_*`, a sampled memory ceiling and
//!   a deny-by-default Seatbelt profile applied through `sandbox-exec`.
//! - Windows adds a kill-on-close Job Object with memory, CPU-time,
//!   active-process and UI limits. The worker keeps the user's own filesystem and
//!   network rights there: nothing in this module edits an ACL or a profile.

use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use cua_driver_contract::{VisualParseError, VisualParseErrorCode};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use super::error;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod filesystem;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as platform;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as platform;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod unsupported;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
use unsupported as platform;

/// A 16 GiB memory ceiling. Linux applies this to virtual address space, where
/// inference stacks commonly reserve far more than they commit; Windows applies
/// it to total committed memory in the Job Object; macOS has no kernel
/// primitive for it, so the supervisor samples the worker instead.
const DEFAULT_MAX_MEMORY_BYTES: u64 = 16 * 1024 * 1024 * 1024;
/// 15 minutes of CPU time. A warm worker accumulates CPU across every reused
/// parse, so this is a session ceiling rather than a per-request one; the
/// per-request bound is [`super::WarmWorkerPolicy::inference_timeout`].
const DEFAULT_MAX_CPU_TIME: Duration = Duration::from_secs(15 * 60);

/// Resource ceilings applied to the worker.
#[derive(Clone, Debug)]
pub(crate) struct ContainmentLimits {
    pub(crate) max_memory_bytes: u64,
    /// The worker that exhausts this budget dies with a distinguishable status.
    pub(crate) max_cpu_time: Duration,
    /// What a scripted test fixture needs beyond a shipped worker's sandbox.
    /// Production has no way to widen it.
    #[cfg(test)]
    #[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
    pub(crate) additional_writable_paths: Vec<PathBuf>,
    #[cfg(test)]
    #[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
    pub(crate) additional_readable_paths: Vec<PathBuf>,
    #[cfg(test)]
    #[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
    pub(crate) additional_executable_paths: Vec<PathBuf>,
}

impl Default for ContainmentLimits {
    fn default() -> Self {
        Self {
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
            max_cpu_time: DEFAULT_MAX_CPU_TIME,
            #[cfg(test)]
            additional_writable_paths: Vec::new(),
            #[cfg(test)]
            additional_readable_paths: Vec::new(),
            #[cfg(test)]
            additional_executable_paths: Vec::new(),
        }
    }
}

/// How the worker process finished.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum WorkerExit {
    Success,
    /// The worker died or exited unsuccessfully for a reason other than a
    /// containment ceiling.
    Failure(String),
    /// A containment ceiling — CPU time or memory — ended the worker. The
    /// caller reports this as `resource_limit_exceeded` rather than a crash so
    /// an agent does not retry a request that cannot succeed.
    ResourceLimit(String),
}

/// A launched worker process plus the platform handles that bound it.
///
/// Field order is load-bearing: `guard` drops first, tearing down the whole
/// process tree before the child handle is reaped.
pub(crate) struct ContainedChild {
    guard: platform::Guard,
    child: Child,
}

impl ContainedChild {
    pub(crate) fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    pub(crate) fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    /// Wait for the worker to exit and classify how it ended.
    pub(crate) async fn wait(&mut self) -> std::io::Result<WorkerExit> {
        let status = self.child.wait().await?;
        self.guard.note_reaped();
        Ok(if status.success() {
            WorkerExit::Success
        } else if self.guard.resource_limited(&status) {
            WorkerExit::ResourceLimit(status.to_string())
        } else {
            WorkerExit::Failure(status.to_string())
        })
    }
}

/// Launch the worker under full platform containment.
///
/// Returns [`VisualParseErrorCode::UnsupportedPlatform`] when the target or host
/// lacks a required containment facility and
/// [`VisualParseErrorCode::WorkerLaunchFailed`] when an available facility
/// cannot be configured or the contained process cannot be launched. Neither
/// case executes worker code.
pub(crate) fn spawn(
    executable: &Path,
    args: &[String],
    working_directory: &Path,
    limits: &ContainmentLimits,
) -> Result<ContainedChild, VisualParseError> {
    platform::spawn(executable, args, working_directory, limits)
}

/// Stdio and environment shape shared by every platform: no inherited
/// environment, piped stdin so the worker observes parent EOF, piped stdout for
/// the framed protocol, discarded stderr, and a kill on handle drop.
///
/// The temporary directory variables point at the private working directory, so
/// a runtime that spills an allocation arena does not reach the system one.
fn base_command(program: &Path, working_directory: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("TMPDIR", working_directory)
        .env("TMP", working_directory)
        .env("TEMP", working_directory)
        .current_dir(working_directory)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command
}

/// A launch failure that is deterministic for this host: retrying cannot make
/// the containment facility appear.
fn containment_error(message: &'static str, detail: Option<String>) -> VisualParseError {
    error(
        VisualParseErrorCode::WorkerLaunchFailed,
        message,
        false,
        detail,
    )
}

/// A platform or host that cannot install the full containment contract.
#[cfg(not(windows))]
fn unsupported_error(message: &'static str) -> VisualParseError {
    error(
        VisualParseErrorCode::UnsupportedPlatform,
        message,
        false,
        None,
    )
}

/// Error detail is limited to an operating-system status. Paths, arguments and
/// environment values never reach the caller through a containment failure.
fn os_detail(cause: &std::io::Error) -> Option<String> {
    Some(match cause.raw_os_error() {
        Some(code) => format!("os error {code}"),
        None => "os error unavailable".to_owned(),
    })
}

fn spawn_error(cause: std::io::Error) -> VisualParseError {
    containment_error(
        "failed to launch the contained perception worker",
        os_detail(&cause),
    )
}
