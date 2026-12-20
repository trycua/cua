// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Bind a live session to the process present when the host started it,
//! or when `apps` selected it. An integer PID alone can be recycled during
//! a model turn. Recheck at both ends of every SDK call, including reads on
//! the preview worker.

use anyhow::{bail, ensure, Context, Result};

#[cfg(target_os = "macos")]
type Lifetime = (u64, u64);
#[cfg(target_os = "linux")]
type Lifetime = u64;
#[cfg(windows)]
type Lifetime = std::os::windows::io::OwnedHandle;

pub struct Target {
    pub pid: u32,
    original: Option<Lifetime>,
    // How a host recovers once this process is gone.
    advice: &'static str,
}

impl Target {
    /// A desktop session before `apps` selects a process. Every check fails.
    pub fn unbound() -> Self {
        Self {
            pid: 0,
            original: None,
            advice: "",
        }
    }

    /// The process the host named with `--pid`.
    pub fn bind(pid: u32) -> Result<Self> {
        Self::new(pid, ". Start a new live session")
    }

    /// The process `apps` selected. The desktop session outlives it.
    pub fn select(pid: u32) -> Result<Self> {
        Self::new(pid, "")
    }

    fn new(pid: u32, advice: &'static str) -> Result<Self> {
        let original = lifetime(pid).context("cannot identify the authorized process")?;
        let target = Self {
            pid,
            original: Some(original),
            advice,
        };
        target.verify()?;
        Ok(target)
    }

    pub fn verify(&self) -> Result<()> {
        let Some(original) = &self.original else {
            bail!("no app selected")
        };
        ensure!(
            self.is_current(original),
            "authorized process ended or identity unavailable{}",
            self.advice
        );
        Ok(())
    }

    /// Closing the last window can end the process before its receipt.
    /// Missing identity or permission to inspect a live PID proves nothing.
    #[cfg(unix)]
    pub fn exited(&self) -> bool {
        use rustix::process::{test_kill_process, Pid};
        let pid = i32::try_from(self.pid).ok().and_then(Pid::from_raw);
        // Signal zero checks existence without sending a signal.
        self.original.is_some()
            && pid.is_some_and(|pid| test_kill_process(pid) == Err(rustix::io::Errno::SRCH))
    }

    #[cfg(windows)]
    pub fn exited(&self) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{
            Foundation::{HANDLE, WAIT_OBJECT_0},
            System::Threading::WaitForSingleObject,
        };
        self.original.as_ref().is_some_and(|handle| {
            // SAFETY: the original process handle stays open during the wait.
            unsafe { WaitForSingleObject(HANDLE(handle.as_raw_handle()), 0) == WAIT_OBJECT_0 }
        })
    }

    #[cfg(unix)]
    fn is_current(&self, original: &Lifetime) -> bool {
        lifetime(self.pid).as_ref() == Some(original)
    }

    #[cfg(windows)]
    fn is_current(&self, original: &Lifetime) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{
            Foundation::{HANDLE, WAIT_TIMEOUT},
            System::Threading::WaitForSingleObject,
        };

        // SAFETY: the owned process handle stays open for the entire wait.
        // A signalled process has exited. Fail closed on any wait error.
        unsafe { WaitForSingleObject(HANDLE(original.as_raw_handle()), 0) == WAIT_TIMEOUT }
    }
}

#[cfg(target_os = "macos")]
fn lifetime(pid: u32) -> Option<Lifetime> {
    platform_macos::ax::enablement::process_start_stamp(i32::try_from(pid).ok()?)
}

#[cfg(target_os = "linux")]
fn lifetime(pid: u32) -> Option<Lifetime> {
    use platform_linux::proc_fs;
    if !proc_fs::is_process_live(pid) {
        return None;
    }
    proc_fs::process_instance_id(pid)
}

#[cfg(windows)]
fn lifetime(pid: u32) -> Option<Lifetime> {
    use std::os::windows::io::FromRawHandle;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};

    // SAFETY: request only the right to wait. Transfer the new, non-inheritable
    // handle to a single RAII owner, independent of future PID lookups.
    unsafe {
        let handle = OpenProcess(PROCESS_SYNCHRONIZE, false, pid).ok()?;
        Some(Lifetime::from_raw_handle(handle.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    fn exit_invalidates_the_grant_even_without_a_window_change() {
        // Wait on a pipe we own, without launching or inspecting a GUI.
        #[cfg(unix)]
        let mut cmd = Command::new("/bin/cat");
        #[cfg(windows)]
        let mut cmd = {
            let mut cmd = Command::new("cmd.exe");
            cmd.args(["/d", "/q", "/c", "set /p wait="]);
            cmd
        };
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let target = Target::bind(child.id()).unwrap();
        target.verify().unwrap();
        assert!(!target.exited());
        // wait() closes the parent end of stdin before reaping the child.
        child.wait().unwrap();
        assert!(target.exited());
        assert!(!Target::unbound().exited());
        assert_eq!(
            target.verify().unwrap_err().to_string(),
            "authorized process ended or identity unavailable. Start a new live session"
        );
        assert_eq!(
            Target::unbound().verify().unwrap_err().to_string(),
            "no app selected"
        );
    }
}
