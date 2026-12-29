//! The child processes of a PID 1.
//!
//! PID 1 inherits every orphan, so one thread reaps whatever exits
//! ([`Children::reap`]) while others start commands and wait for them. Doing
//! both at once is easy to get wrong: a command can exit before its pid is
//! known to anyone, a pid can be reused, and `std` itself waits for a child
//! whose program could not be started. So a process is started
//! ([`Children::spawn`]) and one is taken off the kernel's list under the same
//! lock, and only the statuses somebody waits for are kept.

use std::collections::HashMap;
use std::io;
use std::os::unix::process::CommandExt;
use std::process::{ChildStderr, ChildStdin, ChildStdout, Command};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The processes started here, and their exit statuses.
#[derive(Default)]
pub struct Children {
    /// By pid: `None` until it is reaped. A pid in here with `None` has not
    /// been reaped, so it cannot have been reused.
    started: Mutex<HashMap<i32, Option<i32>>>,
    changed: Condvar,
}

/// A process [`Children::spawn`] started: its pid and the pipes asked for.
/// Not a `std::process::Child`, whose own waiting would compete with the
/// reaper.
#[derive(Debug)]
pub struct Started {
    /// Process id, also of its session and process group.
    pub pid: i32,
    /// Its piped stdin.
    pub stdin: Option<ChildStdin>,
    /// Its piped stdout.
    pub stdout: Option<ChildStdout>,
    /// Its piped stderr.
    pub stderr: Option<ChildStderr>,
}

/// When `after` has passed; `None` (never) when no clock reaches that far.
pub fn deadline(after: Duration) -> Option<Instant> {
    Instant::now().checked_add(after)
}

/// The exit code of a wait status: 128 + the signal when killed.
pub fn exit_code(status: i32) -> i64 {
    if libc::WIFEXITED(status) {
        i64::from(libc::WEXITSTATUS(status))
    } else if libc::WIFSIGNALED(status) {
        128 + i64::from(libc::WTERMSIG(status))
    } else {
        -1
    }
}

impl Children {
    fn lock(&self) -> MutexGuard<'_, HashMap<i32, Option<i32>>> {
        self.started.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Starts `cmd` as the leader of a new session, with the default signal
    /// dispositions and nothing blocked. `known` gets its pid before it can
    /// be reaped. The caller must [`Self::wait`] for it or
    /// [`Self::forget`] it.
    pub fn spawn(&self, cmd: &mut Command, known: impl FnOnce(i32)) -> io::Result<Started> {
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                for s in [libc::SIGINT, libc::SIGTERM, libc::SIGCHLD, libc::SIGPIPE] {
                    libc::signal(s, libc::SIG_DFL);
                }
                let mut none: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut none);
                libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
                Ok(())
            });
        }
        let mut started = self.lock();
        // Reaped by `reap`; dropping a `Child` neither waits nor kills.
        #[allow(clippy::zombie_processes)]
        let child = cmd.spawn()?;
        let pid = child.id() as i32;
        started.insert(pid, None);
        known(pid);
        Ok(Started {
            pid,
            stdin: child.stdin,
            stdout: child.stdout,
            stderr: child.stderr,
        })
    }

    /// Waits for any child to exit and reaps it: its pid and status. An
    /// error when there is no child, or on a signal.
    pub fn reap(&self) -> io::Result<(i32, i32)> {
        loop {
            // Look without taking: the child may be one `spawn` is still
            // starting, or one it is cleaning up after a failed start.
            // SAFETY: a zeroed siginfo_t is a valid out-parameter.
            let pid = unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                let flags = libc::WEXITED | libc::WNOWAIT;
                if libc::waitid(libc::P_ALL, 0, &mut info, flags) != 0 {
                    return Err(io::Error::last_os_error());
                }
                info.si_pid()
            };
            let mut started = self.lock();
            let mut status = 0;
            // SAFETY: `status` is a valid out-parameter.
            if pid <= 0 || unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } != pid {
                continue;
            }
            if let Some(slot) = started.get_mut(&pid) {
                *slot = Some(status);
                self.changed.notify_all();
            }
            return Ok((pid, status));
        }
    }

    /// Waits for `pid`'s exit status until `deadline` (`None`: as long as it
    /// takes). `None` at the deadline, or when `pid` is not waited for here.
    pub fn wait(&self, pid: i32, deadline: Option<Instant>) -> Option<i32> {
        let mut started = self.lock();
        loop {
            if let Some(status) = *started.get(&pid)? {
                started.remove(&pid);
                return Some(status);
            }
            started = match deadline {
                Some(d) => {
                    let left = d.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return None;
                    }
                    self.changed
                        .wait_timeout(started, left)
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
                None => self
                    .changed
                    .wait(started)
                    .unwrap_or_else(|e| e.into_inner()),
            };
        }
    }

    /// Signals the session `pid` leads, unless `pid` was reaped already (its
    /// number may be another process's by now).
    pub fn signal(&self, pid: i32, signal: i32) {
        let started = self.lock();
        if pid > 1 && started.get(&pid) == Some(&None) {
            // SAFETY: kill has no memory preconditions.
            unsafe {
                libc::kill(-pid, signal);
                libc::kill(pid, signal);
            }
        }
    }

    /// Stops keeping `pid`'s status.
    pub fn forget(&self, pid: i32) {
        self.lock().remove(&pid);
    }
}
