// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Child processes the driver owns.
//!
//! [`ManagedChild::builder`] collects how a child relates to its owner and
//! applies the matching OS mechanism at spawn:
//!
//! - [`detached`](ManagedChildBuilder::detached): the child outlives the
//!   owner. Unix puts it in its own process group; Windows starts it with
//!   `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP` and no inherited handles.
//! - [`no_window`](ManagedChildBuilder::no_window): Windows `CREATE_NO_WINDOW`,
//!   so a console child does not open a console window. No effect elsewhere.
//! - [`kill_with_owner`](ManagedChildBuilder::kill_with_owner): the child and
//!   every process it starts die with the [`ManagedChild`]. Windows starts the
//!   child suspended, assigns it to a `KILL_ON_JOB_CLOSE` job and then resumes
//!   it, so nothing escapes the job; the job also dies with the owner process.
//!   Unix puts the child in its own process group and kills that group when
//!   the `ManagedChild` is dropped or killed, or when its exit is observed;
//!   an owner that dies without unwinding leaves the group running.
//! - [`reap_on_drop`](ManagedChildBuilder::reap_on_drop): dropping a child
//!   that is still running kills and waits for it, so no zombie remains.
//!
//! This is process ownership, not a security boundary. Sandboxed children
//! (`perception_client::containment`) build their own spawn; on Windows they
//! share `resume_suspended`.

use std::ffi::OsStr;
use std::io::{self, Read};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Output};
use std::time::{Duration, Instant};

/// Wait for `child` to exit, blocking. The OS reports the exit. `poll` paces
/// the reads only when no thread can be started to wait for that report. A
/// child that outlasts `deadline`, answered as `None`, or that cannot be
/// observed is killed and reaped.
pub fn wait_or_kill(
    child: &mut Child,
    deadline: Instant,
    poll: Duration,
) -> io::Result<Option<ExitStatus>> {
    let left = || deadline.saturating_duration_since(Instant::now());
    let mut exit = child.try_wait();
    if matches!(exit, Ok(None)) {
        exit = match await_exit(child, left()) {
            Ok(true) => child.try_wait(),
            Ok(false) => Ok(None),
            Err(_) => {
                let read = || child.try_wait().transpose();
                crate::pacing::poll_until(left(), poll, read).transpose()
            }
        };
    }
    if !matches!(exit, Ok(Some(_))) {
        let _ = child.kill();
        let _ = child.wait();
    }
    exit
}

/// Block until `child` exits, without reaping it, or for `limit`. Answers
/// whether it exited in time. An error means that nothing could be waited on.
#[cfg(unix)]
fn await_exit(child: &mut Child, limit: Duration) -> io::Result<bool> {
    let pid = child.id();
    std::thread::scope(|scope| {
        let (exited, exit) = std::sync::mpsc::sync_channel(1);
        // The child stays unreaped until this thread is joined, so its pid
        // cannot name another process meanwhile.
        std::thread::Builder::new()
            .name("cua-child-exit".into())
            .spawn_scoped(scope, move || {
                let _ = leader_exited(pid, true);
                let _ = exited.send(());
            })?;
        if exit.recv_timeout(limit).is_ok() || leader_exited(pid, false).unwrap_or(false) {
            return Ok(true);
        }
        // The scope joins the thread, which ends with the child.
        let _ = child.kill();
        Ok(false)
    })
}

#[cfg(windows)]
fn await_exit(child: &mut Child, limit: Duration) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle as _;
    use windows::Win32::Foundation::{HANDLE, WAIT_FAILED, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::WaitForSingleObject;
    // Rounded up, so that the deadline has passed once the wait times out.
    // INFINITE is the largest value, which a deadline never asks for.
    let ms = limit
        .as_nanos()
        .div_ceil(1_000_000)
        .min(u128::from(u32::MAX - 1));
    // SAFETY: `child` owns the process handle for the whole call.
    match unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), ms as u32) } {
        WAIT_FAILED => Err(io::Error::last_os_error()),
        answer => Ok(answer == WAIT_OBJECT_0),
    }
}

/// Options for an owned child. See the [module docs](self).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[must_use]
pub struct ManagedChildBuilder {
    no_window: bool,
    kill_with_owner: bool,
    reap_on_drop: bool,
}

/// Options for a child that outlives its owner.
#[derive(Debug, Clone, Copy, Default)]
#[must_use]
pub struct DetachedBuilder {
    no_window: bool,
}

/// A spawned child and whatever ties it to its owner. It exposes only what
/// keeps that tie sound: on Unix the leader is reaped through
/// [`try_wait`](Self::try_wait) or [`wait`](Self::wait) alone, which kill the
/// group while the exited leader still holds its id, so a reused id is never
/// signalled.
pub struct ManagedChild {
    child: Child,
    owner: Option<Owner>,
    reap_on_drop: bool,
}

impl ManagedChild {
    pub fn builder() -> ManagedChildBuilder {
        ManagedChildBuilder::default()
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    /// Kill the child, and with [`kill_with_owner`](ManagedChildBuilder::kill_with_owner)
    /// every process it started.
    pub fn kill(&mut self) -> io::Result<()> {
        if let Some(owner) = &self.owner {
            owner.kill();
        }
        self.child.kill()
    }

    /// [`Child::try_wait`]. With `kill_with_owner` on Unix, once the child
    /// has exited the rest of its group is killed before it is reaped.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        #[cfg(unix)]
        if self.owner.is_some() {
            match leader_exited(self.child.id(), false) {
                Ok(false) => return Ok(None),
                Ok(true) => self.release_group(),
                Err(_) => self.owner = None,
            }
        }
        self.child.try_wait()
    }

    /// [`Child::wait`], with the group handling of [`try_wait`](Self::try_wait).
    /// Like `Child::wait`, closes the child's stdin first.
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        drop(self.child.stdin.take());
        #[cfg(unix)]
        if self.owner.is_some() {
            match leader_exited(self.child.id(), true) {
                Ok(_) => self.release_group(),
                Err(_) => self.owner = None,
            }
        }
        self.child.wait()
    }

    /// [`Child::wait_with_output`], reaping through [`wait`](Self::wait).
    pub fn wait_with_output(mut self) -> io::Result<Output> {
        fn drain<R: Read + Send + 'static>(
            pipe: Option<R>,
        ) -> std::thread::JoinHandle<io::Result<Vec<u8>>> {
            std::thread::spawn(move || {
                let mut bytes = Vec::new();
                if let Some(mut pipe) = pipe {
                    pipe.read_to_end(&mut bytes)?;
                }
                Ok(bytes)
            })
        }
        drop(self.take_stdin());
        let stdout = drain(self.take_stdout());
        let stderr = drain(self.take_stderr());
        let status = self.wait()?;
        let join = |handle: std::thread::JoinHandle<io::Result<Vec<u8>>>| {
            handle
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("output reader panicked")))
        };
        Ok(Output {
            status,
            stdout: join(stdout)?,
            stderr: join(stderr)?,
        })
    }

    #[cfg(unix)]
    fn release_group(&mut self) {
        if let Some(owner) = self.owner.take() {
            owner.kill();
        }
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        // On Unix an owner is present only while the leader is unreaped.
        if let Some(owner) = self.owner.take() {
            owner.kill();
        }
        if self.reap_on_drop && !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Whether the child `pid` has exited, without reaping it. With `block`,
/// waits for the exit.
#[cfg(unix)]
pub(crate) fn leader_exited(pid: u32, block: bool) -> io::Result<bool> {
    let pid = libc::id_t::from(pid);
    let mut flags = libc::WEXITED | libc::WNOWAIT;
    if !block {
        flags |= libc::WNOHANG;
    }
    loop {
        // SAFETY: zeroed siginfo_t is valid; waitid only writes into it.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        if unsafe { libc::waitid(libc::P_PID, pid, &mut info, flags) } == 0 {
            // POSIX leaves si_pid 0 when WNOHANG finds no exited child.
            #[cfg(target_vendor = "apple")]
            let reported = info.si_pid;
            #[cfg(not(target_vendor = "apple"))]
            // SAFETY: waitid filled a SIGCHLD record or left it zeroed.
            let reported = unsafe { info.si_pid() };
            return Ok(reported != 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

impl ManagedChildBuilder {
    /// Spawn a child that outlives its owner. See the [module docs](self).
    pub fn detached(self) -> DetachedBuilder {
        DetachedBuilder {
            no_window: self.no_window,
        }
    }

    pub fn no_window(mut self) -> Self {
        self.no_window = true;
        self
    }

    pub fn kill_with_owner(mut self) -> Self {
        self.kill_with_owner = true;
        self
    }

    pub fn reap_on_drop(mut self) -> Self {
        self.reap_on_drop = true;
        self
    }

    /// Apply the options that take effect before spawn to a command the
    /// caller spawns through another API, such as `tokio::process::Command`.
    ///
    /// # Panics
    ///
    /// With [`kill_with_owner`](Self::kill_with_owner) or
    /// [`reap_on_drop`](Self::reap_on_drop), which need [`spawn`](Self::spawn).
    pub fn configure(self, command: &mut Command) {
        assert!(
            !self.kill_with_owner && !self.reap_on_drop,
            "kill_with_owner and reap_on_drop need ManagedChildBuilder::spawn"
        );
        self.prepare(command);
    }

    pub fn spawn(self, command: &mut Command) -> io::Result<ManagedChild> {
        self.prepare(command);
        #[cfg(windows)]
        let (child, owner) = if self.kill_with_owner {
            let (child, job) = win::spawn_in_job(command)?;
            (child, Some(Owner::Job(job)))
        } else {
            (command.spawn()?, None)
        };
        #[cfg(unix)]
        let (child, owner) = {
            let child = command.spawn()?;
            let owner = if self.kill_with_owner {
                process_group_target(child.id()).map(Owner::Group)
            } else {
                None
            };
            (child, owner)
        };
        Ok(ManagedChild {
            child,
            owner,
            reap_on_drop: self.reap_on_drop,
        })
    }

    fn prepare(self, command: &mut Command) {
        #[cfg(unix)]
        if self.kill_with_owner {
            std::os::unix::process::CommandExt::process_group(command, 0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            let mut flags = 0;
            if self.no_window {
                flags |= win::CREATE_NO_WINDOW;
            }
            if self.kill_with_owner {
                flags |= win::CREATE_SUSPENDED;
            }
            if flags != 0 {
                command.creation_flags(flags);
            }
        }
        #[cfg(not(windows))]
        let _ = self.no_window;
    }
}

impl DetachedBuilder {
    pub fn no_window(mut self) -> Self {
        self.no_window = true;
        self
    }

    /// Spawn `program` with `args` and return its pid. The child gets null
    /// stdio and the owner's environment and working directory, and is never
    /// waited for. On Windows it inherits no handles at all.
    pub fn spawn<S: AsRef<OsStr>>(
        self,
        program: impl AsRef<OsStr>,
        args: impl IntoIterator<Item = S>,
    ) -> io::Result<u32> {
        self.spawn_with_env(program, args, std::iter::empty::<(&OsStr, &OsStr)>())
    }

    /// [`spawn`](Self::spawn), with `envs` set in the child's environment
    /// only. The owner's environment is not changed.
    pub fn spawn_with_env<S, I, K, V>(
        self,
        program: impl AsRef<OsStr>,
        args: impl IntoIterator<Item = S>,
        envs: I,
    ) -> io::Result<u32>
    where
        S: AsRef<OsStr>,
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        let args = args
            .into_iter()
            .map(|arg| arg.as_ref().to_owned())
            .collect::<Vec<_>>();
        let envs = envs
            .into_iter()
            .map(|(key, value)| (key.as_ref().to_owned(), value.as_ref().to_owned()))
            .collect::<Vec<_>>();
        #[cfg(unix)]
        {
            use std::process::Stdio;
            let _ = self.no_window;
            let mut command = Command::new(program);
            command
                .args(&args)
                .envs(envs)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            std::os::unix::process::CommandExt::process_group(&mut command, 0);
            Ok(command.spawn()?.id())
        }
        #[cfg(windows)]
        {
            win::spawn_detached(program.as_ref(), &args, self.no_window, &envs)
        }
    }
}

enum Owner {
    #[cfg(unix)]
    Group(i32),
    #[cfg(windows)]
    Job(win::Job),
}

impl Owner {
    fn kill(&self) {
        match self {
            #[cfg(unix)]
            Owner::Group(group) => {
                // SAFETY: kill(2) with a negative pid signals exactly that
                // process group; `process_group_target` never yields 0 or -1.
                let _ = unsafe { libc::kill(*group, libc::SIGKILL) };
            }
            #[cfg(windows)]
            Owner::Job(job) => job.terminate(),
        }
    }
}

/// The kill(2) target for the process group led by `pid`. Never 0 (the
/// caller's own group) or -1 (every process the caller may signal).
#[cfg(unix)]
pub(crate) fn process_group_target(pid: u32) -> Option<i32> {
    let pid = i32::try_from(pid).ok()?;
    (pid > 1).then_some(-pid)
}

#[cfg(windows)]
pub(crate) use win::resume_suspended;

#[cfg(windows)]
mod win {
    use std::ffi::{OsStr, OsString};
    use std::io;
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::io::AsRawHandle;
    use std::process::{Child, Command};

    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Globalization::{
        CompareStringOrdinal, CSTR_EQUAL, CSTR_GREATER_THAN, CSTR_LESS_THAN,
    };
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows::Win32::System::Threading::{
        CreateProcessW, OpenThread, ResumeThread, CREATE_NEW_PROCESS_GROUP,
        CREATE_UNICODE_ENVIRONMENT, DETACHED_PROCESS, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
        STARTUPINFOW, THREAD_SUSPEND_RESUME,
    };

    pub(super) const CREATE_NO_WINDOW: u32 = windows::Win32::System::Threading::CREATE_NO_WINDOW.0;
    pub(super) const CREATE_SUSPENDED: u32 = windows::Win32::System::Threading::CREATE_SUSPENDED.0;

    /// A kill-on-close job. The handle is kept as an integer so the child
    /// stays `Send`.
    pub(super) struct Job(isize);

    impl Job {
        pub(super) fn handle(&self) -> HANDLE {
            HANDLE(self.0 as _)
        }

        pub(super) fn terminate(&self) {
            let _ = unsafe { TerminateJobObject(self.handle(), 1) };
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            let _ = unsafe { CloseHandle(self.handle()) };
        }
    }

    /// Spawn `command` (already flagged `CREATE_SUSPENDED`), place it in a new
    /// job, then resume it, so a shim cannot start a process outside the job.
    pub(super) fn spawn_in_job(command: &mut Command) -> io::Result<(Child, Job)> {
        let job = unsafe {
            let handle = CreateJobObjectW(None, PCWSTR::null())?;
            let job = Job(handle.0 as isize);
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &limits as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )?;
            job
        };
        let mut child = command.spawn()?;
        let started = unsafe {
            AssignProcessToJobObject(job.handle(), HANDLE(child.as_raw_handle() as _))
                .map_err(io::Error::from)
                .and_then(|()| resume_suspended(child.id()))
        };
        if let Err(error) = started {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        Ok((child, job))
    }

    /// Resume the only thread of a process created suspended. `Child` does
    /// not expose its primary thread handle, so find it by owner pid.
    pub(crate) unsafe fn resume_suspended(pid: u32) -> io::Result<()> {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0)?;
        let mut entry = THREADENTRY32 {
            dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut thread_id = None;
        let mut more = Thread32First(snapshot, &mut entry).is_ok();
        while more {
            if entry.th32OwnerProcessID == pid {
                thread_id = Some(entry.th32ThreadID);
                break;
            }
            more = Thread32Next(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
        let thread_id = thread_id
            .ok_or_else(|| io::Error::other(format!("no thread found for suspended {pid}")))?;
        let thread = OpenThread(THREAD_SUSPEND_RESUME, false, thread_id)?;
        let resumed = ResumeThread(thread);
        let _ = CloseHandle(thread);
        if resumed == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn spawn_detached(
        program: &OsStr,
        args: &[OsString],
        no_window: bool,
        envs: &[(OsString, OsString)],
    ) -> io::Result<u32> {
        let wide_program = program
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        let mut command_line = command_line(program, args);
        let env_block = if envs.is_empty() {
            None
        } else {
            Some(build_environment_block(std::env::vars_os(), envs)?)
        };
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            ..Default::default()
        };
        let mut flags = CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS;
        if no_window {
            flags |= PROCESS_CREATION_FLAGS(CREATE_NO_WINDOW);
        }
        if env_block.is_some() {
            flags |= CREATE_UNICODE_ENVIRONMENT;
        }
        let env_ptr = env_block
            .as_ref()
            .map(|block| block.as_ptr().cast::<core::ffi::c_void>());
        let mut process = PROCESS_INFORMATION::default();
        // Rust's Command::output gives a short-lived owner inheritable capture
        // handles. Command::spawn can leak those unrelated handles into the
        // long-lived child, so the owner's caller never observes EOF.
        // CreateProcess with handle inheritance disabled is the boundary here.
        unsafe {
            CreateProcessW(
                PCWSTR(wide_program.as_ptr()),
                Some(PWSTR(command_line.as_mut_ptr())),
                None,
                None,
                false,
                flags,
                env_ptr,
                PCWSTR::null(),
                &startup,
                &mut process,
            )?;
            let _ = CloseHandle(process.hThread);
            let _ = CloseHandle(process.hProcess);
        }
        Ok(process.dwProcessId)
    }

    /// Compare two UTF-16 Windows environment variable keys using the OS
    /// case-insensitive ordinal rule (`CompareStringOrdinal`), so distinct
    /// Windows keys such as `CUA_ß` and `CUA_SS` never collide and unpaired
    /// surrogates round-trip without loss.
    fn compare_env_keys(left: &[u16], right: &[u16]) -> io::Result<std::cmp::Ordering> {
        // SAFETY: `left` and `right` are valid UTF-16 slices.
        let cmp = unsafe { CompareStringOrdinal(left, right, true) };
        match cmp {
            CSTR_LESS_THAN => Ok(std::cmp::Ordering::Less),
            CSTR_EQUAL => Ok(std::cmp::Ordering::Equal),
            CSTR_GREATER_THAN => Ok(std::cmp::Ordering::Greater),
            _ => Err(io::Error::last_os_error()),
        }
    }

    /// Build a sorted, double-NUL-terminated UTF-16 Windows environment block
    /// from `base` plus child-only `overrides`.
    fn build_environment_block(
        base: impl IntoIterator<Item = (OsString, OsString)>,
        overrides: &[(OsString, OsString)],
    ) -> io::Result<Vec<u16>> {
        let mut entries: Vec<(Vec<u16>, Vec<u16>)> = Vec::new();

        let mut upsert = |key_wide: Vec<u16>, value_wide: Vec<u16>| -> io::Result<()> {
            for (existing_key, existing_val) in &mut entries {
                if compare_env_keys(existing_key, &key_wide)? == std::cmp::Ordering::Equal {
                    *existing_key = key_wide;
                    *existing_val = value_wide;
                    return Ok(());
                }
            }
            entries.push((key_wide, value_wide));
            Ok(())
        };

        for (key, value) in base {
            let key_wide: Vec<u16> = key.encode_wide().collect();
            let value_wide: Vec<u16> = value.encode_wide().collect();
            if key_wide.is_empty() || key_wide.contains(&0) || value_wide.contains(&0) {
                continue;
            }
            upsert(key_wide, value_wide)?;
        }

        for (key, value) in overrides {
            let key_wide: Vec<u16> = key.encode_wide().collect();
            let value_wide: Vec<u16> = value.encode_wide().collect();
            if key_wide.is_empty()
                || key_wide.contains(&0)
                || key_wide.contains(&(b'=' as u16))
                || value_wide.contains(&0)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid Windows environment override (empty key, '=' in key, or embedded NUL)",
                ));
            }
            upsert(key_wide, value_wide)?;
        }

        let mut sort_err: Option<io::Error> = None;
        entries.sort_by(|(left, _), (right, _)| {
            if sort_err.is_some() {
                return std::cmp::Ordering::Equal;
            }
            match compare_env_keys(left, right) {
                Ok(ordering) => ordering,
                Err(err) => {
                    sort_err = Some(err);
                    std::cmp::Ordering::Equal
                }
            }
        });
        if let Some(err) = sort_err {
            return Err(err);
        }

        let mut block = Vec::new();
        if entries.is_empty() {
            block.push(0);
            block.push(0);
            return Ok(block);
        }
        for (key_wide, value_wide) in entries {
            block.extend_from_slice(&key_wide);
            block.push(b'=' as u16);
            block.extend_from_slice(&value_wide);
            block.push(0);
        }
        block.push(0);
        Ok(block)
    }

    fn command_line(program: &OsStr, args: &[OsString]) -> Vec<u16> {
        let mut line = Vec::new();
        for argument in std::iter::once(program).chain(args.iter().map(OsString::as_os_str)) {
            if !line.is_empty() {
                line.push(' ' as u16);
            }
            append_argument(&mut line, argument.encode_wide());
        }
        line.push(0);
        line
    }

    fn append_argument(line: &mut Vec<u16>, argument: impl IntoIterator<Item = u16>) {
        let argument = argument.into_iter().collect::<Vec<_>>();
        let quote = argument.is_empty()
            || argument
                .iter()
                .any(|value| matches!(*value, 0x20 | 0x09 | 0x22));
        if !quote {
            line.extend(argument);
            return;
        }
        line.push('"' as u16);
        let mut backslashes = 0;
        for value in argument {
            if value == '\\' as u16 {
                backslashes += 1;
            } else if value == '"' as u16 {
                line.extend(std::iter::repeat_n('\\' as u16, backslashes * 2 + 1));
                line.push(value);
                backslashes = 0;
            } else {
                line.extend(std::iter::repeat_n('\\' as u16, backslashes));
                line.push(value);
                backslashes = 0;
            }
        }
        line.extend(std::iter::repeat_n('\\' as u16, backslashes * 2));
        line.push('"' as u16);
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::time::{Duration, Instant};
        use windows::Win32::Foundation::WAIT_OBJECT_0;
        use windows::Win32::System::JobObjects::{
            JobObjectBasicProcessIdList, QueryInformationJobObject, JOBOBJECT_BASIC_PROCESS_ID_LIST,
        };
        use windows::Win32::System::Threading::{
            OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
        };

        #[repr(C)]
        struct ProcessIds {
            list: JOBOBJECT_BASIC_PROCESS_ID_LIST,
            more: [usize; 15],
        }

        fn job_pids(job: &Job) -> Vec<u32> {
            let mut ids: ProcessIds = unsafe { std::mem::zeroed() };
            unsafe {
                QueryInformationJobObject(
                    Some(job.handle()),
                    JobObjectBasicProcessIdList,
                    &mut ids as *mut _ as *mut core::ffi::c_void,
                    std::mem::size_of::<ProcessIds>() as u32,
                    None,
                )
            }
            .expect("query job process ids");
            let count = ids.list.NumberOfProcessIdsInList as usize;
            let base = std::ptr::addr_of!(ids.list.ProcessIdList) as *const usize;
            (0..count)
                .map(|index| unsafe { *base.add(index) } as u32)
                .collect()
        }

        #[test]
        fn dropping_a_kill_with_owner_child_ends_the_processes_it_started() {
            let mut command = Command::new("cmd.exe");
            command.args(["/d", "/c", "ping -n 60 127.0.0.1 >nul"]);
            let child = super::super::ManagedChild::builder()
                .no_window()
                .kill_with_owner()
                .reap_on_drop()
                .spawn(&mut command)
                .expect("spawn cmd in a job");
            let Some(super::super::Owner::Job(job)) = &child.owner else {
                panic!("kill_with_owner must create a job");
            };
            let deadline = Instant::now() + Duration::from_secs(10);
            let pids = loop {
                let pids = job_pids(job);
                if pids.len() >= 2 {
                    break pids;
                }
                assert!(
                    Instant::now() < deadline,
                    "ping never joined the job: {pids:?}"
                );
                std::thread::sleep(Duration::from_millis(50));
            };
            let handles = pids
                .iter()
                .map(|pid| unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, *pid) }.unwrap())
                .collect::<Vec<_>>();
            drop(child);
            for (pid, handle) in pids.iter().zip(handles) {
                let waited = unsafe { WaitForSingleObject(handle, 10_000) };
                let _ = unsafe { CloseHandle(handle) };
                assert_eq!(waited, WAIT_OBJECT_0, "job process {pid} outlived the drop");
            }
        }

        #[test]
        fn command_line_quotes_like_the_msvc_runtime_parses() {
            let args = ["serve", "", r#"a "b""#, r"c d\", r"e\f", "plain"].map(OsString::from);
            let line = String::from_utf16(&command_line(
                OsStr::new(r"C:\Program Files\cua\cua-driver.exe"),
                &args,
            ))
            .unwrap();
            assert_eq!(
                line,
                "\"C:\\Program Files\\cua\\cua-driver.exe\" serve \"\" \"a \\\"b\\\"\" \"c d\\\\\" e\\f plain\0"
            );
        }

        #[test]
        fn environment_block_handles_windows_keys_and_rejects_invalid_overrides() {
            use std::os::windows::ffi::OsStringExt as _;

            let surrogate_val = OsString::from_wide(&[b'x' as u16, 0xD800, b'y' as u16]);
            let base = vec![
                (OsString::from("=C:"), OsString::from(r"C:\작업폴더")),
                (OsString::from("CUA_ß"), OsString::from("one")),
                (OsString::from("CUA_SS"), OsString::from("two")),
                (
                    OsString::from("Path"),
                    OsString::from(r"C:\Windows\System32"),
                ),
                (OsString::from("USER_DIR"), OsString::from(r"C:\Users\우진")),
                (OsString::from("Z_RAW"), surrogate_val.clone()),
            ];
            let overrides = vec![
                (OsString::from("PATH"), OsString::from(r"C:\Custom\Bin")),
                (OsString::from("CHILD_ONLY"), OsString::from("한글-값")),
                (OsString::from("child_only"), OsString::from("최종-값")),
            ];
            let block = build_environment_block(base, &overrides).expect("build env block");
            assert!(block.ends_with(&[0, 0]), "must be double-NUL terminated");

            let raw_entries: Vec<Vec<u16>> = block[..block.len() - 2]
                .split(|&unit| unit == 0)
                .map(|slice| slice.to_vec())
                .collect();
            let wide = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
            let mut expected_surrogate = wide("Z_RAW=");
            expected_surrogate.extend_from_slice(&[b'x' as u16, 0xD800, b'y' as u16]);
            assert_eq!(
                raw_entries,
                vec![
                    wide(r"=C:=C:\작업폴더"),
                    wide("child_only=최종-값"),
                    wide("CUA_SS=two"),
                    wide("CUA_ß=one"),
                    wide(r"PATH=C:\Custom\Bin"),
                    wide(r"USER_DIR=C:\Users\우진"),
                    expected_surrogate,
                ]
            );

            let nul_os = OsString::from_wide(&[b'A' as u16, 0, b'B' as u16]);
            for (k, v) in [
                (OsString::from(""), OsString::from("v")),
                (OsString::from("A=B"), OsString::from("v")),
                (OsString::from("=C:"), OsString::from(r"C:\")),
                (nul_os.clone(), OsString::from("v")),
                (OsString::from("VALID"), nul_os),
            ] {
                let err = build_environment_block(Vec::new(), &[(k, v)]).unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::BufRead as _;
    use std::process::Stdio;

    fn alive(pid: i32) -> bool {
        // SAFETY: signal 0 only checks that `pid` exists.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[test]
    fn a_wait_answers_the_exit_or_kills_and_reaps_at_the_deadline() {
        let sh = |script: &str| Command::new("/bin/sh").args(["-c", script]).spawn();
        let poll = Duration::from_millis(5);
        let soon = || Instant::now() + Duration::from_secs(30);
        let exit = wait_or_kill(&mut sh("exit 3").unwrap(), soon(), poll).unwrap();
        assert_eq!(exit.and_then(|exit| exit.code()), Some(3));

        let mut stuck = sh("exec sleep 60").unwrap();
        let pid = stuck.id() as i32;
        let started = Instant::now();
        let deadline = started + Duration::from_millis(50);
        assert_eq!(wait_or_kill(&mut stuck, deadline, poll).unwrap(), None);
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(!alive(pid), "the child was not reaped");
    }

    #[test]
    fn an_exit_ends_the_wait_without_a_poll() {
        // The child is still running at the first read, and a poll would
        // sleep for the hour.
        let hour = Duration::from_secs(3600);
        let mut child = Command::new("/bin/sh")
            .args(["-c", "read _; exit 7"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(stdin);
        });
        let started = Instant::now();
        let exit = wait_or_kill(&mut child, started + hour, hour).unwrap();
        release.join().unwrap();
        assert_eq!(exit.and_then(|exit| exit.code()), Some(7));
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    /// Spawn `sh` that starts a background `sleep` and reports its pid, so the
    /// test owns a child that has a child of its own.
    fn spawn_shell_with_grandchild(builder: ManagedChildBuilder) -> (ManagedChild, i32) {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "sleep 60 & echo $!; wait"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = builder.spawn(&mut command).expect("spawn sh");
        let mut line = String::new();
        std::io::BufReader::new(child.take_stdout().unwrap())
            .read_line(&mut line)
            .unwrap();
        (child, line.trim().parse().expect("grandchild pid"))
    }

    fn wait_gone(pid: i32) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if !alive(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn dropping_a_kill_with_owner_child_kills_its_process_group() {
        let (child, grandchild) =
            spawn_shell_with_grandchild(ManagedChild::builder().kill_with_owner().reap_on_drop());
        let leader = child.id() as i32;
        assert!(alive(grandchild));
        drop(child);
        assert!(!alive(leader), "reap_on_drop must leave no zombie leader");
        assert!(
            wait_gone(grandchild),
            "grandchild {grandchild} outlived the drop"
        );
    }

    #[test]
    fn observing_the_exit_kills_the_group_and_drops_the_tie_before_reaping() {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "sleep 60 & echo $!"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = ManagedChild::builder()
            .kill_with_owner()
            .spawn(&mut command)
            .expect("spawn sh");
        let mut line = String::new();
        std::io::BufReader::new(child.take_stdout().unwrap())
            .read_line(&mut line)
            .unwrap();
        let grandchild: i32 = line.trim().parse().expect("grandchild pid");
        assert!(child.wait().unwrap().success());
        assert!(
            child.owner.is_none(),
            "a reaped leader's group id must never be signalled again"
        );
        assert!(
            wait_gone(grandchild),
            "grandchild {grandchild} outlived the leader"
        );
    }

    #[test]
    fn wait_closes_piped_stdin_like_child_wait() {
        let mut command = Command::new("/bin/cat");
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = ManagedChild::builder()
            .kill_with_owner()
            .reap_on_drop()
            .spawn(&mut command)
            .expect("spawn cat");
        let pid = child.id() as i32;
        let (done, waited) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let status = child.wait();
            let _ = done.send(status.map(|status| status.success()).ok());
        });
        let result = waited.recv_timeout(Duration::from_secs(5));
        if result.is_err() {
            // SAFETY: the test started this cat and still owns it.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        waiter.join().unwrap();
        assert_eq!(
            result,
            Ok(Some(true)),
            "wait must close stdin so cat sees EOF"
        );
    }

    #[test]
    fn kill_reaches_the_whole_group() {
        let (mut child, grandchild) =
            spawn_shell_with_grandchild(ManagedChild::builder().kill_with_owner());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(
            wait_gone(grandchild),
            "grandchild {grandchild} outlived kill"
        );
    }

    #[test]
    fn reap_on_drop_alone_kills_only_the_child() {
        let (child, grandchild) =
            spawn_shell_with_grandchild(ManagedChild::builder().reap_on_drop());
        let leader = child.id() as i32;
        drop(child);
        assert!(!alive(leader), "reap_on_drop must reap the child");
        assert!(
            alive(grandchild),
            "without kill_with_owner the group is left alone"
        );
        // SAFETY: the test started this sleep and still owns it.
        unsafe { libc::kill(grandchild, libc::SIGKILL) };
    }

    #[test]
    fn process_group_target_is_exact_and_never_all_processes() {
        assert_eq!(process_group_target(42), Some(-42));
        assert_eq!(process_group_target(0), None);
        assert_eq!(process_group_target(1), None);
        assert_eq!(process_group_target(u32::MAX), None);
    }

    #[test]
    fn detached_spawn_with_env_sets_the_child_env_only() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("env.txt");
        ManagedChild::builder()
            .detached()
            .spawn_with_env(
                "/bin/sh",
                [
                    OsStr::new("-c"),
                    OsStr::new("printf '%s|%s' \"$CUA_DETACHED_ENV_TEST\" \"$HOME\" > \"$1\""),
                    OsStr::new("sh"),
                    out.as_os_str(),
                ],
                [("CUA_DETACHED_ENV_TEST", "child-only")],
            )
            .expect("spawn detached sh");
        let deadline = Instant::now() + Duration::from_secs(5);
        let observed = loop {
            if let Ok(text) = std::fs::read_to_string(&out) {
                if text.contains('|') {
                    break text;
                }
            }
            assert!(Instant::now() < deadline, "detached child never wrote env");
            std::thread::sleep(Duration::from_millis(20));
        };
        let home = std::env::var("HOME").unwrap_or_default();
        assert_eq!(observed, format!("child-only|{home}"));
        assert!(std::env::var_os("CUA_DETACHED_ENV_TEST").is_none());
    }

    #[test]
    #[should_panic(expected = "need ManagedChildBuilder::spawn")]
    fn configure_refuses_options_it_cannot_honor() {
        ManagedChild::builder()
            .kill_with_owner()
            .configure(&mut Command::new("true"));
    }
}
