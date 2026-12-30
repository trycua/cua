// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Cross-platform child reaping. Kills every spawned child tree on drop:
//! Windows uses a kill-on-close Job Object, while Unix gives each test-owned
//! child its own process group and terminates that group explicitly.

use std::process::{Child, Command};
use std::time::Duration;

/// Owns spawned children and externally-discovered pids (e.g. a packaged app's
/// broker-launched window process), killing them all on drop. Prompt cleanup
/// between tests; the Windows Job Object is the hard-kill backstop.
pub struct ChildReaper {
    children: Vec<Child>,
    pids: Vec<u32>,
}

impl ChildReaper {
    pub fn new() -> Self {
        ChildReaper {
            children: Vec::new(),
            pids: Vec::new(),
        }
    }

    /// Spawn `cmd` into the kill-on-close job (Windows) and own the child.
    pub fn spawn(&mut self, cmd: &mut Command) -> std::io::Result<()> {
        let child = spawn_in_job(cmd)?;
        self.children.push(child);
        Ok(())
    }

    /// Take ownership of an already-spawned child (assigning it to the job on
    /// Windows). Use when you spawned via [`spawn_in_job`] to grab its pipes
    /// first, then hand the remainder here.
    pub fn push(&mut self, child: Child) {
        #[cfg(target_os = "windows")]
        win::assign_child(&child);
        self.children.push(child);
    }

    /// Track an external pid (and its whole tree) for teardown — packaged /
    /// broker-launched window processes that aren't our direct child.
    pub fn track_pid(&mut self, pid: u32) {
        #[cfg(target_os = "windows")]
        win::assign_pid(pid);
        self.pids.push(pid);
    }
}

impl Default for ChildReaper {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ChildReaper {
    fn drop(&mut self) {
        for &pid in &self.pids {
            tree_kill(pid);
        }
        for c in &mut self.children {
            #[cfg(unix)]
            process_group_kill(c.id());
            tree_kill(c.id());
            let _ = c.kill();
            let _ = c.wait();
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Maximum retries when launching a freshly copied or written executable
/// returns `ExecutableFileBusy` (`ETXTBSY`). Matches the 1 s ceiling used by
/// `platform-linux` proc_fs tests.
const ETXTBSY_MAX_RETRIES: usize = 100;
const ETXTBSY_RETRY_DELAY: Duration = Duration::from_millis(10);

fn is_executable_file_busy(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::ETXTBSY) {
        return true;
    }
    error.kind() == std::io::ErrorKind::ExecutableFileBusy
}

fn retry_executable_file_busy_with<T>(
    max_retries: usize,
    delay: Duration,
    mut launch: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    // A just-written or copied executable is briefly ETXTBSY on Linux while a
    // concurrent fork still holds its write descriptor before calling execve.
    let mut attempts = 0;
    loop {
        match launch() {
            Err(error) if is_executable_file_busy(&error) && attempts < max_retries => {
                attempts += 1;
                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }
            }
            result => break result,
        }
    }
}

/// Run a process-launch closure (such as `Command::spawn` or
/// `Command::output`), retrying briefly when the OS reports
/// `ExecutableFileBusy` (`ETXTBSY`).
pub fn retry_executable_file_busy<T>(
    launch: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    retry_executable_file_busy_with(ETXTBSY_MAX_RETRIES, ETXTBSY_RETRY_DELAY, launch)
}

/// Spawn a command, assigning it to the kill-on-close job on Windows so it can
/// never outlive the test process. On other platforms a plain spawn (the
/// [`ChildReaper`] still kills it on drop). Retries briefly on
/// `ExecutableFileBusy` (`ETXTBSY`) for freshly copied or written executables.
pub fn spawn_in_job(cmd: &mut Command) -> std::io::Result<Child> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let child = retry_executable_file_busy(|| cmd.spawn())?;
    #[cfg(target_os = "windows")]
    win::assign_child(&child);
    Ok(child)
}

#[cfg(unix)]
fn process_group_kill(pid: u32) {
    let Some(group) = process_group_target(pid) else {
        return;
    };
    // A negative pid targets one process group. Do this directly: some `kill`
    // utilities parse `kill -9 -<pgid>` as `kill(-1, SIGKILL)` unless the
    // negative operand is protected with an implementation-specific `--`.
    unsafe {
        libc::kill(group, libc::SIGKILL);
    }
}

#[cfg(unix)]
fn process_group_target(pid: u32) -> Option<i32> {
    let pid = i32::try_from(pid).ok()?;
    (pid > 1).then_some(-pid)
}

#[cfg(target_os = "windows")]
fn tree_kill(pid: u32) {
    use std::process::Stdio;
    let _ = Command::new("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(not(target_os = "windows"))]
fn tree_kill(pid: u32) {
    use std::process::Stdio;
    let _ = Command::new("kill")
        .args(["-9", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(target_os = "windows")]
mod win {
    use core::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;
    use std::sync::OnceLock;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE};

    /// Process-global job handle (stored as usize so it's Send/Sync in the
    /// OnceLock), created lazily with KILL_ON_JOB_CLOSE.
    static JOB: OnceLock<usize> = OnceLock::new();

    fn job() -> HANDLE {
        let raw = *JOB.get_or_init(|| unsafe {
            let h =
                CreateJobObjectW(None, windows::core::PCWSTR::null()).expect("CreateJobObjectW");
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let _ = SetInformationJobObject(
                h,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            h.0 as usize
        });
        HANDLE(raw as *mut c_void)
    }

    /// Assign one of our spawned children to the kill-on-close job.
    pub(super) fn assign_child(child: &Child) {
        unsafe {
            let h = HANDLE(child.as_raw_handle());
            if let Err(error) = AssignProcessToJobObject(job(), h) {
                eprintln!(
                    "[testkit] could not assign child {} to job: {error}",
                    child.id()
                );
            }
        }
    }

    /// Assign an already-running pid (broker-spawned window process) to the job.
    pub(super) fn assign_pid(pid: u32) {
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, false, pid) {
                if !h.is_invalid() {
                    if let Err(error) = AssignProcessToJobObject(job(), h) {
                        eprintln!("[testkit] could not assign pid {pid} to job: {error}");
                    }
                    let _ = CloseHandle(h);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Error, ErrorKind};
    use std::time::Duration;

    use super::{retry_executable_file_busy, retry_executable_file_busy_with};

    #[cfg(unix)]
    #[test]
    fn process_group_target_is_exact_and_never_all_processes() {
        use super::process_group_target;

        assert_eq!(process_group_target(42), Some(-42));
        assert_eq!(process_group_target(0), None);
        assert_eq!(process_group_target(1), None);
        assert_eq!(process_group_target(u32::MAX), None);
    }

    #[test]
    fn retry_executable_file_busy_returns_immediately_on_success() {
        let mut calls = 0;
        let value = retry_executable_file_busy(|| {
            calls += 1;
            Ok(7)
        })
        .expect("immediate success should return value");
        assert_eq!(value, 7);
        assert_eq!(calls, 1);
    }

    #[test]
    fn retry_executable_file_busy_succeeds_after_transient_errors() {
        let mut calls = 0;
        let value = retry_executable_file_busy_with(3, Duration::ZERO, || {
            calls += 1;
            if calls < 3 {
                Err(Error::new(ErrorKind::ExecutableFileBusy, "busy"))
            } else {
                Ok("started")
            }
        })
        .expect("should succeed once executable is no longer busy");
        assert_eq!(value, "started");
        assert_eq!(calls, 3);
    }

    #[test]
    fn retry_executable_file_busy_stops_after_max_retries() {
        let mut calls = 0;
        let error = retry_executable_file_busy_with::<()>(3, Duration::ZERO, || {
            calls += 1;
            Err(Error::new(ErrorKind::ExecutableFileBusy, "still busy"))
        })
        .expect_err("should stop once retries are exhausted");
        assert_eq!(error.kind(), ErrorKind::ExecutableFileBusy);
        assert_eq!(calls, 4);
    }

    #[test]
    fn retry_executable_file_busy_does_not_retry_other_errors() {
        let mut calls = 0;
        let error = retry_executable_file_busy_with::<()>(3, Duration::ZERO, || {
            calls += 1;
            Err(Error::new(ErrorKind::PermissionDenied, "denied"))
        })
        .expect_err("non-ETXTBSY error must fail immediately");
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        assert_eq!(calls, 1);
    }

    #[cfg(unix)]
    #[test]
    fn retry_executable_file_busy_retries_raw_unix_etxtbsy() {
        let mut calls = 0;
        let value = retry_executable_file_busy(|| {
            calls += 1;
            if calls == 1 {
                Err(Error::from_raw_os_error(libc::ETXTBSY))
            } else {
                Ok(42)
            }
        })
        .expect("raw ETXTBSY should be retried");
        assert_eq!(value, 42);
        assert_eq!(calls, 2);
    }
}
