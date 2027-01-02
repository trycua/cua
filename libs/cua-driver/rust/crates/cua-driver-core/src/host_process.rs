// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which process embeds this one, and which processes may be signalled.
//!
//! A pid is only a number: the OS gives it to another process once its owner
//! is gone. What the driver trusts or ends is one run of a process, so the
//! pid goes with the kernel's start time.

use crate::os::{Refusal, RefusalCode};
use std::sync::OnceLock;

/// The pid of the host app, set by whoever spawns an embedded daemon.
pub const EMBEDDED_HOST_PID_ENV: &str = "CUA_DRIVER_EMBEDDED_HOST_PID";

/// `pid` as `kill(2)` takes it. 0 and negative numbers address whole groups,
/// -1 every process of the user, and 1 is the system itself. A `u32` past
/// `i32::MAX` turns negative in a cast.
pub fn signal_pid(pid: u32) -> Result<i32, Refusal> {
    i32::try_from(pid)
        .ok()
        .filter(|pid| *pid > 1)
        .ok_or_else(|| {
            Refusal::new(
                RefusalCode::InvalidArguments,
                format!("{pid} names no single process that can be ended"),
            )
            .reason("unsafe_process_id")
        })
}

/// One run of a process.
#[derive(Debug)]
pub struct ProcessRun {
    pid: u32,
    started: u64,
    /// Windows gives a pid to nobody else while a handle to its process is open.
    #[cfg(windows)]
    process: windows::core::Owned<windows::Win32::Foundation::HANDLE>,
}

// SAFETY: a process handle can be used and closed on any thread.
#[cfg(windows)]
unsafe impl Send for ProcessRun {}
#[cfg(windows)]
unsafe impl Sync for ProcessRun {}

impl ProcessRun {
    /// The process that has `pid` now.
    pub fn of(pid: u32) -> Option<Self> {
        #[cfg(windows)]
        {
            use windows::Win32::System::Threading::{
                OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
            };
            let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
            // SAFETY: the handle is owned right away.
            let process =
                unsafe { windows::core::Owned::new(OpenProcess(access, false, pid).ok()?) };
            let started = started(*process)?;
            Some(Self {
                pid,
                started,
                process,
            })
        }
        #[cfg(unix)]
        {
            started(pid).map(|started| Self { pid, started })
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = pid;
            None
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Whether this very process still runs.
    pub fn is_running(&self) -> bool {
        #[cfg(windows)]
        {
            use windows::Win32::{
                Foundation::WAIT_TIMEOUT, System::Threading::WaitForSingleObject,
            };
            // SAFETY: the handle is open for as long as self.
            unsafe { WaitForSingleObject(*self.process, 0) == WAIT_TIMEOUT }
        }
        #[cfg(unix)]
        {
            started(self.pid) == Some(self.started)
        }
        #[cfg(not(any(unix, windows)))]
        {
            false
        }
    }
}

/// Microseconds since the epoch.
#[cfg(target_os = "macos")]
fn started(pid: u32) -> Option<u64> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    // SAFETY: the buffer is as large as the call is told.
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    // SAFETY: a full read wrote the whole struct.
    let info = (read == size).then(|| unsafe { info.assume_init() })?;
    Some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}

/// Clock ticks since boot: field 22 of `/proc/<pid>/stat`. The command name is
/// in parentheses and may hold anything, so count from the last one.
#[cfg(all(unix, not(target_os = "macos")))]
fn started(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields = stat.rsplit_once(')')?.1;
    fields.split_whitespace().nth(19)?.parse().ok()
}

/// `FILETIME` ticks.
#[cfg(windows)]
fn started(process: windows::Win32::Foundation::HANDLE) -> Option<u64> {
    use windows::Win32::{Foundation::FILETIME, System::Threading::GetProcessTimes};
    let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: the caller holds the handle open and the times outlive the call.
    unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) }.ok()?;
    Some(u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime))
}

fn claimed_host() -> Result<Option<u32>, String> {
    match std::env::var(EMBEDDED_HOST_PID_ENV) {
        Err(std::env::VarError::NotPresent) => Ok(None),
        value => value
            .ok()
            .and_then(|pid| pid.trim().parse().ok())
            .map(Some)
            .ok_or_else(|| format!("{EMBEDDED_HOST_PID_ENV} is not a process id")),
    }
}

#[cfg(unix)]
fn parent_pid() -> Option<u32> {
    // SAFETY: getppid has no preconditions.
    u32::try_from(unsafe { libc::getppid() }).ok()
}

#[cfg(not(unix))]
fn parent_pid() -> Option<u32> {
    None
}

/// Which process is the host, from the parent the OS reports (none on
/// Windows) and the pid the host gave.
fn host_pid(parent: Option<u32>, claimed: Option<u32>) -> Result<Option<u32>, String> {
    if let Some(pid) = [parent, claimed]
        .into_iter()
        .flatten()
        .find(|pid| *pid <= 1)
    {
        return Err(format!(
            "an embedded daemon needs the app that started it, and its parent is process {pid}. \
             Start it directly from the running host app"
        ));
    }
    match (parent, claimed) {
        (Some(parent), Some(claimed)) if parent != claimed => Err(format!(
            "the host app gave its pid as {claimed}, but process {parent} started this daemon"
        )),
        _ => Ok(parent.or(claimed)),
    }
}

static HOST: OnceLock<Option<ProcessRun>> = OnceLock::new();

/// Remember which process embeds this daemon, first thing at startup. An error
/// means that nobody can be trusted as the host.
pub fn pin_embedding_host() -> Result<(), String> {
    let Some(pid) = host_pid(parent_pid(), claimed_host()?)? else {
        HOST.get_or_init(|| None);
        return Ok(());
    };
    let gone = || format!("the host app (process {pid}) is gone or cannot be identified");
    let host = ProcessRun::of(pid).ok_or_else(gone)?;
    // The pid can have gone to a newer process before this one looked.
    let own = ProcessRun::of(std::process::id()).ok_or("cannot read this process's start time")?;
    if host.started > own.started || parent_pid().is_some_and(|parent| parent != pid) {
        return Err(gone());
    }
    HOST.get_or_init(|| Some(host));
    Ok(())
}

/// Whether `peer` is the process that [`pin_embedding_host`] found, and not a
/// later one with its pid or one that adopted this daemon.
pub fn is_embedding_host(peer: u32) -> bool {
    let host = HOST.get().and_then(Option::as_ref);
    host.is_some_and(|host| {
        host.pid == peer && parent_pid().is_none_or(|parent| parent == peer) && host.is_running()
    })
}

/// Whether ending `pid` would end the app this runtime belongs to.
pub(crate) fn hosts_this_runtime(pid: u32) -> bool {
    crate::host_owned_runtime()
        && [
            HOST.get().and_then(Option::as_ref).map(ProcessRun::pid),
            parent_pid(),
            claimed_host().ok().flatten(),
        ]
        .contains(&Some(pid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pid_that_kill_reads_as_a_group_is_refused() {
        for pid in [0, 1, i32::MAX as u32 + 1, u32::MAX - 41, u32::MAX] {
            let refused = signal_pid(pid).unwrap_err();
            assert!(refused.is(RefusalCode::InvalidArguments), "{pid}");
        }
        assert_eq!(signal_pid(2).unwrap(), 2);
        assert_eq!(signal_pid(i32::MAX as u32).unwrap(), i32::MAX);
    }

    #[test]
    fn only_a_living_direct_parent_is_a_host() {
        assert_eq!(host_pid(Some(42), None), Ok(Some(42)));
        assert_eq!(host_pid(Some(42), Some(42)), Ok(Some(42)));
        // Windows reports no parent.
        assert_eq!(host_pid(None, Some(42)), Ok(Some(42)));
        assert_eq!(host_pid(None, None), Ok(None));
        for (parent, claimed) in [
            // launchd or init adopted the daemon.
            (Some(1), None),
            (Some(1), Some(42)),
            (Some(0), None),
            (None, Some(0)),
            // So did a subreaper.
            (Some(7), Some(42)),
        ] {
            assert!(host_pid(parent, claimed).is_err(), "{parent:?} {claimed:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_process_run_ends_with_its_process_and_not_with_its_pid() {
        let mut child = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .unwrap();
        let run = ProcessRun::of(child.id()).unwrap();
        assert!(run.is_running());
        // The same pid with another start time is another process.
        let reused = ProcessRun {
            pid: run.pid,
            started: run.started - 1,
        };
        assert!(!reused.is_running());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!run.is_running());
    }

    #[test]
    fn nobody_is_the_host_of_a_daemon_that_pinned_none() {
        assert!(!is_embedding_host(std::process::id()));
        assert!(!hosts_this_runtime(std::process::id()));
    }
}
