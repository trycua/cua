// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Focus-free keyboard injection into terminals the driver launched, by
//! borrowing the terminal emulator's PTY *master* fd and writing bytes to it.
//! The kernel delivers them to the slave (the shell's stdin) exactly as if
//! typed — no X focus change, and immune to `dev.tty.legacy_tiocsti` (unlike
//! the legacy `TIOCSTI` ioctl this replaces).
//!
//! The master is obtained with `pidfd_getfd(2)`. That call requires
//! ptrace-mode access to the target, which under the default
//! `kernel.yama.ptrace_scope=1` is granted for the caller's own descendants —
//! i.e. terminals the driver itself launched — with **no root and no special
//! capability**. For a terminal the driver did not launch, the borrow is
//! denied and we return `Ok(false)` so the caller can fall back: injecting into
//! someone else's terminal unprivileged is exactly what the kernel is designed
//! to prevent.

use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};

/// `pidfd_open(2)` — a handle to `pid` usable with `pidfd_getfd`.
pub(crate) fn pidfd_open(pid: u32) -> Option<OwnedFd> {
    // SAFETY: thin syscall wrapper; returns a fresh fd or -1 on error.
    let ret = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
    (ret >= 0).then(|| unsafe { OwnedFd::from_raw_fd(ret as i32) })
}

/// `pidfd_getfd(2)` — duplicate `remote_fd` out of the target into our process.
fn pidfd_getfd(pidfd: &OwnedFd, remote_fd: i32) -> Option<OwnedFd> {
    // SAFETY: thin syscall wrapper; returns a fresh fd or -1 on error.
    let ret = unsafe { libc::syscall(libc::SYS_pidfd_getfd, pidfd.as_raw_fd(), remote_fd, 0) };
    (ret >= 0).then(|| unsafe { OwnedFd::from_raw_fd(ret as i32) })
}

/// pts index of a pty *master* fd, or `None` if `fd` is not a master.
fn pts_number(fd: i32) -> Option<u32> {
    let mut n: libc::c_uint = 0;
    // SAFETY: TIOCGPTN writes a c_uint through the pointer; it fails with
    // ENOTTY on anything that isn't a pty master, which we treat as "no match".
    let ret = unsafe { libc::ioctl(fd, libc::TIOCGPTN, &mut n as *mut libc::c_uint) };
    (ret == 0).then_some(n as u32)
}

/// Inject `text` into the terminal whose slave is `/dev/pts/<target_ptn>` by
/// borrowing the master fd held by `emulator_pid`. Returns `Ok(true)` once the
/// bytes are written, or `Ok(false)` if the master could not be borrowed
/// (unsupported kernel, denied by ptrace policy, or no matching master found)
/// so the caller can fall back to another path.
pub fn inject_via_master(emulator_pid: u32, target_ptn: u32, text: &str) -> anyhow::Result<bool> {
    let Some(pidfd) = pidfd_open(emulator_pid) else {
        return Ok(false);
    };

    let entries = match std::fs::read_dir(format!("/proc/{emulator_pid}/fd")) {
        Ok(entries) => entries,
        Err(_) => return Ok(false),
    };

    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Ok(remote_fd) = name.parse::<i32>() else {
            continue;
        };
        let Some(local) = pidfd_getfd(&pidfd, remote_fd) else {
            continue;
        };
        if pts_number(local.as_raw_fd()) == Some(target_ptn) {
            // `local` is our own dup of the emulator's master; writing to it
            // feeds the slave's input queue. Handing it to File transfers
            // ownership so only our dup is closed on drop.
            let mut master = unsafe { std::fs::File::from_raw_fd(local.into_raw_fd()) };
            master.write_all(text.as_bytes())?;
            return Ok(true);
        }
    }
    Ok(false)
}

fn process_name(pid: u32) -> Option<String> {
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let argv = String::from_utf8_lossy(&cmdline);
    let program = argv.split('\0').next().unwrap_or("").trim();
    if program.is_empty() {
        return crate::proc_fs::live_process_name(pid);
    }
    let name = std::path::Path::new(program).file_name();
    Some(name.map_or_else(
        || program.into(),
        |name| name.to_string_lossy().into_owned(),
    ))
}

pub(crate) fn is_terminal_process(pid: u32) -> bool {
    process_name(pid).is_some_and(|name| crate::terminal::is_terminal_process_name(&name))
}

/// The pty numbers of the shells below a terminal, in the order they started.
fn descendant_ptys(pid: u32) -> Vec<u32> {
    let mut shells = crate::toolkit::process_tree(pid);
    shells.retain(|&shell| shell != pid);
    shells.sort_unstable();
    let pty = |shell| {
        let stdin = std::fs::read_link(format!("/proc/{shell}/fd/0")).ok()?;
        let number = stdin.strip_prefix("/dev/pts").ok()?;
        number.to_str()?.parse().ok()
    };
    shells.into_iter().filter_map(pty).collect()
}

/// Type into a terminal window without touching X focus. Resolves the window's
/// pty, then writes to its master as [`inject_via_master`] does. `Ok(false)`
/// when the target isn't a terminal reachable this way, so that the caller
/// falls back to the generic XSendEvent path.
pub(crate) fn inject_terminal_input(pid: u32, xid: u64, text: &str) -> anyhow::Result<bool> {
    if !is_terminal_process(pid) {
        return Ok(false);
    }
    let mut windows = crate::x11::list_windows(Some(pid));
    windows.sort_by_key(|window| window.xid);
    let window = windows.iter().position(|window| window.xid == xid);
    match window.and_then(|index| descendant_ptys(pid).get(index).copied()) {
        Some(pty) => inject_via_master(pid, pty, text),
        None => Ok(false),
    }
}
