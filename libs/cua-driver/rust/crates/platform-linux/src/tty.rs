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

use std::collections::HashMap;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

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

/// Our own duplicates of the pty masters `emulator_pid` holds, by pts index.
/// Empty when they cannot be borrowed (unsupported kernel, denied by ptrace
/// policy), so the caller can fall back to another path.
fn borrow_masters(emulator_pid: u32) -> HashMap<u32, OwnedFd> {
    let Some(pidfd) = pidfd_open(emulator_pid) else {
        return HashMap::new();
    };
    std::fs::read_dir(format!("/proc/{emulator_pid}/fd"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let remote_fd = entry.file_name().to_str()?.parse().ok()?;
            let local = pidfd_getfd(&pidfd, remote_fd)?;
            Some((pts_number(local.as_raw_fd())?, local))
        })
        .collect()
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

/// The pty of every process below a terminal, oldest process first.
fn descendant_ptys(pid: u32) -> Vec<u32> {
    let mut children: Vec<(u64, u32)> = crate::toolkit::process_tree(pid)
        .into_iter()
        .filter(|&child| child != pid)
        .filter_map(|child| Some((crate::proc_fs::process_instance_id(child)?, child)))
        .collect();
    children.sort_unstable();
    let pty = |(_, child)| {
        let stdin = std::fs::read_link(format!("/proc/{child}/fd/0")).ok()?;
        let number = stdin.strip_prefix("/dev/pts").ok()?;
        number.to_str()?.parse().ok()
    };
    children.into_iter().filter_map(pty).collect()
}

/// Type into a terminal window without touching X focus: write to the master
/// of the window's pty, which feeds the shell's input queue. `Ok(false)` when
/// the target isn't a terminal reachable this way, or its pty is not certain,
/// so that the caller falls back to keys for the window itself.
pub(crate) fn inject_terminal_input(pid: u32, xid: u64, text: &str) -> anyhow::Result<bool> {
    if !is_terminal_process(pid) {
        return Ok(false);
    }
    let mut masters = borrow_masters(pid);
    let mut ptys = descendant_ptys(pid);
    // `sudo` or `script` opens a pty of its own, which no window shows.
    ptys.retain(|pty| masters.contains_key(pty));
    let windows = crate::x11::list_windows(Some(pid));
    let windows: Vec<u64> = windows.iter().map(|window| window.xid).collect();
    let Some(master) =
        crate::terminal::window_pty(&windows, xid, &ptys).and_then(|pty| masters.remove(&pty))
    else {
        return Ok(false);
    };
    let input = crate::terminal::pty_input(text);
    std::fs::File::from(master).write_all(input.as_bytes())?;
    Ok(true)
}
