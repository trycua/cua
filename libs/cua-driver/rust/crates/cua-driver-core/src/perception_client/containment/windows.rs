// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows worker containment: an empty environment, piped stdio and a Job
//! Object.
//!
//! The worker is created suspended and resumed only once it is inside the job,
//! so no worker instruction runs outside these limits:
//!
//! - `KILL_ON_JOB_CLOSE`: the Driver holds the only handle to the job, so the
//!   worker dies when that handle closes, including when the Driver is killed.
//! - Memory, CPU-time and active-process ceilings. The process ceiling is one:
//!   the worker cannot start another process.
//! - Every UI restriction a job offers, so the worker cannot read or write the
//!   clipboard, use another process's windows or switch desktops.
//!
//! A job is not an access boundary. The worker runs as the user, with the user's
//! filesystem and network rights, and nothing here edits an ACL, a profile or
//! any other state that would outlive the process.

use std::ffi::OsString;
use std::io;
use std::os::windows::io::{AsRawHandle as _, BorrowedHandle, FromRawHandle as _, OwnedHandle};
use std::path::{Path, PathBuf};
use std::process::ExitStatus;

use cua_driver_contract::VisualParseError;
use tokio::process::Child;
use windows::core::PCWSTR;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicUIRestrictions,
    JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
    JOBOBJECTINFOCLASS, JOBOBJECT_BASIC_UI_RESTRICTIONS, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION,
    JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_TIME,
    JOB_OBJECT_UILIMIT_DESKTOP, JOB_OBJECT_UILIMIT_DISPLAYSETTINGS, JOB_OBJECT_UILIMIT_EXITWINDOWS,
    JOB_OBJECT_UILIMIT_GLOBALATOMS, JOB_OBJECT_UILIMIT_HANDLES, JOB_OBJECT_UILIMIT_READCLIPBOARD,
    JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS, JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
};
use windows::Win32::System::Threading::{WaitForSingleObject, CREATE_NO_WINDOW, CREATE_SUSPENDED};

use super::{
    base_command, containment_error, os_detail, spawn_error, ContainedChild, ContainmentLimits,
};

/// The worker runs alone.
const MAX_PROCESSES: u32 = 1;

/// How long teardown waits for the killed worker to release its private working
/// directory, which its owner deletes next.
const REAP_GRACE_MILLIS: u32 = 5_000;

/// Exit statuses that mean a job ceiling ended the worker rather than a fault in
/// its own code.
const RESOURCE_LIMIT_EXITS: &[u32] = &[
    0xC000_0017, // STATUS_NO_MEMORY
    0xC000_0044, // STATUS_QUOTA_EXCEEDED
    0xC000_009A, // STATUS_INSUFFICIENT_RESOURCES
    0xC000_012D, // STATUS_COMMITMENT_LIMIT
];

/// Owns the only handle to the worker's job. Dropping it kills the worker.
pub(super) struct Guard {
    job: OwnedHandle,
    process: OwnedHandle,
}

impl Guard {
    /// The job names its processes by handle, not by a recyclable id, so there
    /// is nothing to stop signalling once the worker is reaped.
    pub(super) fn note_reaped(&mut self) {}

    pub(super) fn resource_limited(&self, status: &ExitStatus) -> bool {
        status
            .code()
            .is_some_and(|code| RESOURCE_LIMIT_EXITS.contains(&(code as u32)))
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        // SAFETY: both handles are owned by `self` and open.
        unsafe {
            let _ = TerminateJobObject(HANDLE(self.job.as_raw_handle()), 1);
            WaitForSingleObject(HANDLE(self.process.as_raw_handle()), REAP_GRACE_MILLIS);
        }
    }
}

pub(super) fn spawn(
    executable: &Path,
    args: &[String],
    working_directory: &Path,
    limits: &ContainmentLimits,
) -> Result<ContainedChild, VisualParseError> {
    let job = create_job(limits).map_err(|cause| {
        containment_error(
            "failed to create the perception worker job object",
            os_detail(&cause),
        )
    })?;

    let system_root =
        std::env::var_os("SystemRoot").unwrap_or_else(|| OsString::from(r"C:\Windows"));
    let mut command = base_command(executable, working_directory);
    command
        .args(args)
        // The loader needs the system directory. Profile lookups land in the
        // private working directory instead of the user's profile.
        .env("SystemRoot", &system_root)
        .env("windir", &system_root)
        .env("PATH", PathBuf::from(&system_root).join("System32"))
        .env("USERPROFILE", working_directory)
        .env("APPDATA", working_directory)
        .env("LOCALAPPDATA", working_directory)
        .creation_flags((CREATE_SUSPENDED | CREATE_NO_WINDOW).0);

    // On failure `child` is dropped here, and `kill_on_drop` ends the process
    // before it has run one instruction.
    let child = command.spawn().map_err(spawn_error)?;
    let process = contain(&job, &child).map_err(|cause| {
        containment_error(
            "failed to place the perception worker in its job object",
            os_detail(&cause),
        )
    })?;
    Ok(ContainedChild {
        guard: Guard { job, process },
        child,
    })
}

/// Put the suspended child in its job, then let it run.
fn contain(job: &OwnedHandle, child: &Child) -> io::Result<OwnedHandle> {
    let (Some(handle), Some(pid)) = (child.raw_handle(), child.id()) else {
        return Err(io::Error::other("the suspended worker already exited"));
    };
    // SAFETY: `child` keeps its process handle open for this whole call, and the
    // process is still suspended, which is what `resume_suspended` requires.
    unsafe {
        let process = BorrowedHandle::borrow_raw(handle).try_clone_to_owned()?;
        AssignProcessToJobObject(HANDLE(job.as_raw_handle()), HANDLE(handle))?;
        crate::process::resume_suspended(pid)?;
        Ok(process)
    }
}

/// An unnamed job whose handle is not inheritable, so only the Driver holds it.
fn create_job(limits: &ContainmentLimits) -> io::Result<OwnedHandle> {
    // SAFETY: a successful create returns a handle nothing else owns.
    let job = unsafe { OwnedHandle::from_raw_handle(CreateJobObjectW(None, PCWSTR::null())?.0) };

    let mut information = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    let basic = &mut information.BasicLimitInformation;
    basic.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION
        | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
        | JOB_OBJECT_LIMIT_JOB_MEMORY
        | JOB_OBJECT_LIMIT_PROCESS_TIME;
    basic.ActiveProcessLimit = MAX_PROCESSES;
    // Counted in 100-nanosecond units.
    basic.PerProcessUserTimeLimit =
        i64::try_from(limits.max_cpu_time.as_nanos() / 100).unwrap_or(i64::MAX);
    information.JobMemoryLimit = usize::try_from(limits.max_memory_bytes).unwrap_or(usize::MAX);
    set_information(&job, JobObjectExtendedLimitInformation, &information)?;

    let restrictions = JOBOBJECT_BASIC_UI_RESTRICTIONS {
        UIRestrictionsClass: JOB_OBJECT_UILIMIT_DESKTOP
            | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
            | JOB_OBJECT_UILIMIT_EXITWINDOWS
            | JOB_OBJECT_UILIMIT_GLOBALATOMS
            | JOB_OBJECT_UILIMIT_HANDLES
            | JOB_OBJECT_UILIMIT_READCLIPBOARD
            | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
            | JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
    };
    set_information(&job, JobObjectBasicUIRestrictions, &restrictions)?;
    Ok(job)
}

fn set_information<T>(job: &OwnedHandle, class: JOBOBJECTINFOCLASS, value: &T) -> io::Result<()> {
    // SAFETY: every caller pairs `class` with its documented structure, which is
    // read only during the call.
    unsafe {
        SetInformationJobObject(
            HANDLE(job.as_raw_handle()),
            class,
            std::ptr::from_ref(value).cast(),
            std::mem::size_of::<T>() as u32,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::WorkerExit;
    use super::*;
    use tokio::io::AsyncReadExt as _;
    use windows::Win32::Foundation::WAIT_OBJECT_0;

    /// `cmd.exe` stands in for the worker: it ships with every Windows, reports
    /// its environment, blocks on stdin and can be asked to start a process.
    fn cmd(working_directory: &Path, script: &str) -> ContainedChild {
        let system_root = std::env::var_os("SystemRoot").expect("SystemRoot is set");
        spawn(
            &PathBuf::from(system_root).join(r"System32\cmd.exe"),
            &["/d".to_owned(), "/c".to_owned(), script.to_owned()],
            working_directory,
            &ContainmentLimits::default(),
        )
        .expect("launch the contained process")
    }

    #[tokio::test]
    async fn the_worker_inherits_no_driver_environment() {
        let directory = tempfile::tempdir().unwrap();
        let mut contained = cmd(directory.path(), "set");
        let mut output = String::new();
        let mut stdout = contained.take_stdout().unwrap();
        stdout.read_to_string(&mut output).await.unwrap();
        assert_eq!(contained.wait().await.unwrap(), WorkerExit::Success);

        let names: Vec<String> = output
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(name, _)| name.to_ascii_uppercase())
            .collect();
        assert!(names.contains(&"SYSTEMROOT".to_owned()), "{output}");
        // `cargo test` always sets this one for the Driver side.
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        assert!(
            !names.iter().any(|name| name.starts_with("CARGO")),
            "{output}"
        );
        let private = format!("USERPROFILE={}", directory.path().display());
        assert!(output.contains(&private), "{output}");
    }

    #[tokio::test]
    async fn the_worker_cannot_start_another_process() {
        let directory = tempfile::tempdir().unwrap();
        let mut contained = cmd(directory.path(), r"%SystemRoot%\System32\hostname.exe");
        assert!(matches!(
            contained.wait().await.unwrap(),
            WorkerExit::Failure(_)
        ));
    }

    #[tokio::test]
    async fn dropping_the_worker_ends_it_before_its_directory_is_deleted() {
        let directory = tempfile::tempdir().unwrap();
        // Blocks on the piped stdin, which stays open until the drop below.
        let contained = cmd(directory.path(), "set /p line=");
        let process = contained.guard.process.try_clone().unwrap();
        drop(contained);
        assert_eq!(
            unsafe { WaitForSingleObject(HANDLE(process.as_raw_handle()), 0) },
            WAIT_OBJECT_0
        );
        directory.close().expect("the working directory is unused");
    }
}
