// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Linux process enumeration via the /proc filesystem.
//!
//! Each /proc/<pid>/status file contains Name:, Pid:, PPid: etc.
//! /proc/<pid>/cmdline is the full command line (NUL-separated).

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Process id of a same-user socket peer.
pub(crate) fn peer_pid(fd: std::os::fd::RawFd) -> anyhow::Result<libc::pid_t> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if result != 0
        || len as usize != std::mem::size_of::<libc::ucred>()
        || cred.pid <= 0
        || cred.uid != unsafe { libc::geteuid() }
    {
        anyhow::bail!("could not verify same-user compositor peer");
    }
    Ok(cred.pid)
}

#[derive(Debug, Clone)]
pub struct ProcessInfo {
    pub pid: u32,
    pub name: String,
    pub cmdline: String,
}

/// Look up one line-prefixed field in `/proc/<pid>/status` via targeted
/// substring search instead of iterating every line. `nl_key` starts with `\n`.
fn status_field<'a>(status: &'a str, nl_key: &str) -> Option<&'a str> {
    debug_assert!(nl_key.starts_with('\n'));
    let key = &nl_key[1..];
    let rest = status.strip_prefix(key).or_else(|| {
        let pos = status.find(nl_key)?;
        Some(&status[pos + nl_key.len()..])
    })?;
    Some(rest.split('\n').next().unwrap_or(rest).trim())
}

fn is_process_live_state(status: &str) -> bool {
    status_field(status, "\nState:")
        .and_then(|state| state.chars().next())
        .is_some_and(|state| !matches!(state, 'Z' | 'X'))
}

/// Return whether a PID still represents a live process.
///
/// A zombie remains visible under `/proc` until its parent reaps it, so an
/// existence check alone is not enough for callers that may query AT-SPI or
/// X11 state for the process. Treat zombies and dead processes as gone.
pub fn is_process_live(pid: u32) -> bool {
    let status = match fs::read_to_string(format!("/proc/{pid}/status")) {
        Ok(status) => status,
        Err(_) => return false,
    };

    is_process_live_state(&status)
}

/// Parse the kernel start time (field 22, in clock ticks) from the contents
/// of `/proc/<pid>/stat`.
pub(crate) fn process_start_time_from_stat(stat: &str) -> Option<u64> {
    // `comm` is parenthesized and may contain spaces and closing parentheses.
    // Fields after its final `)` begin with state (field 3); starttime is
    // field 22.
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

/// Kernel start-time token for one PID. Unlike the numeric PID alone, this
/// distinguishes a live process from a later process that reused its PID.
pub fn process_instance_id(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    process_start_time_from_stat(&stat)
}

/// The device of a process's controlling terminal, and when the process
/// started, in clock ticks since boot. `None` when it has no controlling
/// terminal.
pub fn terminal_and_start(pid: i32) -> Option<(u32, u64)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    terminal_and_start_from_stat(&stat)
}

/// Parse tty_nr (field 7, 0 without a terminal) and the start time.
fn terminal_and_start_from_stat(stat: &str) -> Option<(u32, u64)> {
    let device: i32 = stat
        .rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(4)?
        .parse()
        .ok()?;
    // The kernel prints the unsigned device number as a signed int.
    (device != 0).then_some((device as u32, process_start_time_from_stat(stat)?))
}

/// One process instance as `/proc/<pid>/stat` describes it: its scheduler
/// state and its kernel start time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ProcessStat {
    pub state: char,
    pub parent: u32,
    pub start_time: u64,
}

/// Parse state (field 3), parent (field 4) and start time (field 22) from
/// `/proc/<pid>/stat`.
pub(crate) fn process_stat_from_stat(stat: &str) -> Option<ProcessStat> {
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    Some(ProcessStat {
        state: fields.next()?.chars().next()?,
        parent: fields.next()?.parse().ok()?,
        start_time: process_start_time_from_stat(stat)?,
    })
}

/// Read one pid's [`ProcessStat`]; `Ok(None)` when no such process exists.
pub(crate) fn read_process_stat(pid: u32) -> std::io::Result<Option<ProcessStat>> {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => process_stat_from_stat(&stat).map(Some).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "malformed /proc stat")
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// How the process first read as `before` ended, judged from a later read of
/// the same pid, or `None` while that same instance is still alive. A zombie
/// has exited and only waits for its parent to reap it.
pub(crate) fn process_exit_observation(
    before: ProcessStat,
    now: Option<ProcessStat>,
) -> Option<&'static str> {
    match now {
        None => Some("process_absent"),
        Some(now) if now.start_time != before.start_time => Some("pid_reused"),
        Some(now) if matches!(now.state, 'Z' | 'X') => Some("zombie"),
        Some(_) => None,
    }
}

#[derive(Debug)]
pub(crate) struct RunningExecutable {
    pub path: PathBuf,
    pub comm: Option<String>,
    pub metadata: Option<fs::Metadata>,
}

impl RunningExecutable {
    /// `names` lists the accepted image file names. The kernel truncates
    /// `comm` to 15 bytes, so Nix's `.kwin_wayland-wrapped` runs as
    /// `.kwin_wayland-w`.
    pub(crate) fn is_system_program(&self, names: &[&str]) -> bool {
        let file = self.path.file_name().and_then(|file| file.to_str());
        names
            .iter()
            .any(|name| self.comm.as_deref() == Some(comm_name(name)))
            && names.iter().any(|name| file == Some(*name))
            && self
                .metadata
                .as_ref()
                .is_some_and(|meta| is_system_owned(meta.uid(), meta.mode()))
    }
}

fn comm_name(name: &str) -> &str {
    name.get(..15).unwrap_or(name)
}

pub(crate) fn running_executable(pid: u32) -> Option<RunningExecutable> {
    let link = format!("/proc/{pid}/exe");
    let reported = fs::read_link(&link).ok()?;
    Some(judge(pid, &link).unwrap_or(RunningExecutable {
        path: reported,
        comm: None,
        metadata: None,
    }))
}

fn judge(pid: u32, link: &str) -> Option<RunningExecutable> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let instance = process_instance_id(pid)?;
    let comm = fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|comm| comm.trim().to_owned());
    let image = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(link)
        .ok()?;
    let running = image.metadata().ok()?;
    let reported = fs::read_link(format!("/proc/self/fd/{}", image.as_raw_fd())).ok()?;
    if process_instance_id(pid)? != instance {
        return None;
    }
    let (path, metadata) = match path_before_replacement(&reported, running.nlink() == 0) {
        Some(original) => {
            if !same_mount_namespace(pid) || !mounted_in_our_namespace(image.as_raw_fd()) {
                return None;
            }
            (original, running)
        }
        None => {
            let at_path = fs::metadata(&reported).ok()?;
            if (at_path.dev(), at_path.ino()) != (running.dev(), running.ino()) {
                return None;
            }
            (reported, at_path)
        }
    };
    Some(RunningExecutable {
        path,
        comm,
        metadata: Some(metadata),
    })
}

fn path_before_replacement(reported: &Path, unlinked: bool) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let original = unlinked
        .then_some(reported.as_os_str().as_bytes())?
        .strip_suffix(b" (deleted)")?;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(original)))
}

fn mounted_in_our_namespace(fd: std::os::fd::RawFd) -> bool {
    let Some(id) = fs::read_to_string(format!("/proc/self/fdinfo/{fd}"))
        .ok()
        .and_then(|info| {
            info.lines()
                .find_map(|line| line.strip_prefix("mnt_id:"))
                .and_then(|id| id.trim().parse::<u64>().ok())
        })
    else {
        return false;
    };
    fs::read_to_string("/proc/self/mountinfo").is_ok_and(|table| {
        table.lines().any(|line| {
            line.split(' ')
                .next()
                .and_then(|first| first.parse::<u64>().ok())
                == Some(id)
        })
    })
}

fn same_mount_namespace(pid: u32) -> bool {
    match (
        fs::read_link(format!("/proc/{pid}/ns/mnt")),
        fs::read_link("/proc/self/ns/mnt"),
    ) {
        (Ok(theirs), Ok(ours)) => theirs == ours,
        _ => false,
    }
}

fn is_system_owned(uid: u32, mode: u32) -> bool {
    uid == 0 && mode & 0o022 == 0
}

fn live_name(pid: u32, status: &str) -> Option<String> {
    // /proc/<tid> is readable even for threads omitted by readdir(/proc).
    // A direct lookup must still select only a live thread-group leader.
    let leader = status_field(status, "\nTgid:")?.parse::<u32>().ok()?;
    if leader != pid || !is_process_live_state(status) {
        return None;
    }
    Some(
        status_field(status, "\nName:")
            .unwrap_or_default()
            .to_owned(),
    )
}

/// Look up one visible process without reading unrelated command lines.
pub(crate) fn live_process_name(pid: u32) -> Option<String> {
    live_name(
        pid,
        &fs::read_to_string(format!("/proc/{pid}/status")).ok()?,
    )
}

/// Linux `PF_KTHREAD` (`include/linux/sched.h`) bit in `/proc/<pid>/stat` field 9.
const PF_KTHREAD: u64 = 0x0020_0000;

/// Check `/proc/<pid>/status` for `Kthread:` (Linux 6.4+), `VmSize:`
/// (emitted only for tasks with a user-space `mm_struct`, which kernel
/// threads lack), or `State: I` (idle tasks without an `mm_struct`),
/// returning `None` when `/proc/<pid>/stat` fallback is still needed.
fn is_kernel_thread_from_status(status: &str) -> Option<bool> {
    if status.contains('K') {
        if let Some(value) = status_field(status, "\nKthread:") {
            match value {
                "1" => return Some(true),
                "0" => return Some(false),
                _ => {}
            }
        }
    }
    if status.contains('V') && (status.starts_with("VmSize:") || status.contains("\nVmSize:")) {
        return Some(false);
    }
    if status_field(status, "\nState:").and_then(|state| state.chars().next()) == Some('I') {
        return Some(true);
    }
    None
}

/// Fall back to `PF_KTHREAD` in `/proc/<pid>/stat` field 9 (`flags`) for
/// kernels older than 6.4 that omit `Kthread:` from `status`.
fn is_kernel_thread_from_stat(stat: &str) -> Option<bool> {
    let flags: u64 = stat
        .rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(6)?
        .parse()
        .ok()?;
    Some(flags & PF_KTHREAD != 0)
}

fn is_kernel_thread(pid_dir: &Path, status: &str) -> bool {
    if let Some(is_kthread) = is_kernel_thread_from_status(status) {
        return is_kthread;
    }

    fs::read_to_string(pid_dir.join("stat"))
        .ok()
        .and_then(|stat| is_kernel_thread_from_stat(&stat))
        .unwrap_or(false)
}

/// Return all running user-space thread-group leaders by reading
/// `/proc/<pid>/status`, excluding zombies, dead processes, and kernel threads.
pub fn list_processes() -> Vec<ProcessInfo> {
    list_processes_in(Path::new("/proc"))
}

fn list_processes_in(proc_dir: &Path) -> Vec<ProcessInfo> {
    let mut result = Vec::new();
    let entries = match fs::read_dir(proc_dir) {
        Ok(e) => e,
        Err(_) => return result,
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let pid_str = name.to_string_lossy();
        let pid: u32 = match pid_str.parse() {
            Ok(p) => p,
            Err(_) => continue, // Skip non-numeric entries.
        };

        let pid_dir = proc_dir.join(&*pid_str);
        let status = match fs::read_to_string(pid_dir.join("status")) {
            Ok(s) => s,
            Err(_) => continue,
        };

        let Some(proc_name) = live_name(pid, &status) else {
            continue;
        };
        if is_kernel_thread(&pid_dir, &status) {
            continue;
        }

        let cmdline = fs::read(pid_dir.join("cmdline"))
            .ok()
            .map(|b| {
                // cmdline is NUL-separated; first entry is argv[0].
                let s = String::from_utf8_lossy(&b);
                s.split('\0').next().unwrap_or("").trim().to_owned()
            })
            .unwrap_or_default();

        result.push(ProcessInfo {
            pid,
            name: proc_name,
            cmdline,
        });
    }

    result.sort_by_key(|p| p.pid);
    result
}

/// Maximum bytes read from `/proc/<pid>/cmdline` or `/proc/<pid>/environ` per
/// candidate process to bound memory and latency on oversized entries.
const MAX_PROC_READ_BYTES: u64 = 65_536;

fn read_proc_bytes_capped(path: &str) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let file = fs::File::open(path)?;
    let mut buf = Vec::new();
    file.take(MAX_PROC_READ_BYTES).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Effective UID of the current process.
pub(crate) fn effective_uid() -> u32 {
    unsafe { libc::geteuid() }
}

/// Collect live, same-UID, non-self thread-group-leader process snapshots from
/// `/proc` for fail-closed foreign-toplevel PID correlation.
pub(crate) fn list_same_uid_process_candidates(
    expected_uid: u32,
    self_pid: u32,
) -> Vec<crate::foreign_toplevel_pid::ProcessCandidate> {
    matching_process_candidates(expected_uid, self_pid, |_| true)
}

/// App discovery can discard unrelated images before reading status, command
/// lines or cgroups. Keep the same UID, liveness and helper checks as the
/// full inventory for images that pass the initial test.
pub(crate) fn matching_process_candidates(
    expected_uid: u32,
    self_pid: u32,
    accept: impl Fn(u32) -> bool,
) -> Vec<crate::foreign_toplevel_pid::ProcessCandidate> {
    use crate::foreign_toplevel_pid::{
        parse_proc_status, parse_systemd_app_unit, ProcessCandidate,
    };

    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid <= 1 || pid == self_pid || !accept(pid) {
            continue;
        }
        let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) else {
            continue;
        };
        let Some(parsed) = parse_proc_status(pid, &status, expected_uid) else {
            continue;
        };
        let exe_link = fs::read_link(format!("/proc/{pid}/exe")).ok();
        let exe_path = exe_link
            .as_ref()
            .and_then(|p| p.to_str())
            .map(|s| s.trim_end_matches(" (deleted)").trim().to_owned())
            .filter(|s| !s.is_empty());
        let exe_name = exe_path
            .as_deref()
            .and_then(|p| Path::new(p).file_name())
            .and_then(|n| n.to_str())
            .map(str::to_owned)
            .filter(|s| !s.is_empty());
        let cmdline = read_proc_bytes_capped(&format!("/proc/{pid}/cmdline")).unwrap_or_default();
        if cmdline.is_empty() && exe_path.is_none() {
            continue;
        }
        let comm = parsed.comm;
        // Only probe on-disk Electron app layouts (`stat()`) when `cmdline`
        // actually carries `--type=` and cheaper in-memory checks did not
        // already classify it, avoiding stalls on FUSE/AppImage/NFS mounts.
        let has_type_flag = cmdline.windows(b"--type=".len()).any(|w| w == b"--type=");
        let is_chromium_or_electron = has_type_flag
            && (exe_name
                .as_deref()
                .is_some_and(crate::chromium::is_chromium)
                || crate::chromium::is_chromium(&comm)
                || crate::at_point_policy::cmdline_is_chromium_helper(&cmdline)
                || crate::chromium::is_chromium_or_electron(
                    exe_link.as_deref(),
                    Some(&comm),
                    None,
                    Some(&cmdline),
                ));
        let systemd_unit = fs::read_to_string(format!("/proc/{pid}/cgroup"))
            .ok()
            .and_then(|cgroup| parse_systemd_app_unit(&cgroup, expected_uid));
        out.push(ProcessCandidate {
            pid,
            uid: parsed.uid,
            comm,
            exe_name,
            exe_path,
            cmdline,
            is_chromium_or_electron,
            systemd_unit,
        });
    }
    out.sort_unstable_by_key(|p| p.pid);
    out
}

/// Lazily read display-session metadata from `/proc/<pid>/environ` for one
/// candidate PID (capped at 64 KiB). Returns `None` when the environment cannot
/// be read.
pub(crate) fn read_process_env_hint(
    pid: u32,
) -> Option<crate::foreign_toplevel_pid::ProcessEnvHint> {
    let mut raw = read_proc_bytes_capped(&format!("/proc/{pid}/environ")).ok()?;
    // If truncated mid-entry at the cap, drop the partial trailing entry so a
    // chopped value (e.g. `wayland-1` from `wayland-10`) cannot mis-match.
    if raw.len() == MAX_PROC_READ_BYTES as usize && !raw.ends_with(&[0]) {
        if let Some(pos) = raw.iter().rposition(|&b| b == 0) {
            raw.truncate(pos + 1);
        } else {
            raw.clear();
        }
    }
    Some(crate::foreign_toplevel_pid::parse_environ_hint(&raw, pid))
}

/// Lazily check whether `/proc/<pid>/fd` holds at least one open socket
/// descriptor (`socket:[...]`). Returns `false` when unreadable or absent so
/// plain CLI processes without sockets are filtered out of Step 4 correlation.
pub(crate) fn process_has_socket_fd(pid: u32) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fd")) else {
        return false;
    };
    entries.flatten().any(|entry| {
        fs::read_link(entry.path())
            .ok()
            .is_some_and(|target| target.as_os_str().as_bytes().starts_with(b"socket:["))
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::PathBuf;

    #[test]
    fn a_replaced_programs_path_loses_the_kernels_deleted_suffix_only_when_unlinked() {
        use std::os::unix::ffi::OsStrExt;
        let replaced = PathBuf::from("/usr/bin/gnome-shell (deleted)");
        assert_eq!(
            super::path_before_replacement(&replaced, true),
            Some(PathBuf::from("/usr/bin/gnome-shell"))
        );
        assert_eq!(super::path_before_replacement(&replaced, false), None);
        assert_eq!(
            super::path_before_replacement(std::path::Path::new("/usr/bin/gnome-shell"), true),
            None
        );
        let raw = std::ffi::OsStr::from_bytes(b"/opt/\xff/gnome-shell (deleted)");
        assert_eq!(
            super::path_before_replacement(std::path::Path::new(raw), true),
            Some(PathBuf::from(std::ffi::OsStr::from_bytes(
                b"/opt/\xff/gnome-shell"
            )))
        );
    }

    #[test]
    fn only_root_owned_images_writable_by_no_one_else_are_system_programs() {
        assert!(super::is_system_owned(0, 0o100755));
        assert!(super::is_system_owned(0, 0o100555));
        assert!(!super::is_system_owned(1000, 0o100755));
        assert!(!super::is_system_owned(0, 0o100775));
        assert!(!super::is_system_owned(0, 0o100757));
    }

    pub(crate) struct ReplacedProgram {
        pub child: std::process::Child,
        pub path: PathBuf,
        _dir: tempfile::TempDir,
    }

    impl Drop for ReplacedProgram {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    struct Reaped(std::process::Child);

    impl Drop for Reaped {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// `sh` keeps the name the kernel gives it at exec, so a copy named
    /// `gnome-shell` reports that `comm`. A multi-call `sleep` (Nix coreutils)
    /// renames itself after its applet and cannot stand in for a compositor.
    fn blocking_program() -> PathBuf {
        std::env::var_os("PATH")
            .into_iter()
            .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
            .map(|dir| dir.join("sh"))
            .find(|candidate| candidate.is_file())
            .expect("sh on PATH")
    }

    /// The child blocks until its stdin closes, which happens when the test
    /// kills it or exits.
    fn block_on_stdin(command: &mut std::process::Command) {
        command
            .args(["-c", "read _"])
            .stdin(std::process::Stdio::piped());
    }

    fn wait_for_exec(pid: u32) {
        let ours = std::fs::read_link("/proc/self/exe").expect("our image");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|exe| exe == ours) {
            assert!(
                std::time::Instant::now() < deadline,
                "child {pid} never exec'd"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            std::fs::read_link(format!("/proc/{pid}/exe")).is_ok(),
            "child {pid} exited right after exec"
        );
    }

    pub(crate) fn replaced_program(
        name: &str,
        own_mount_namespace: bool,
    ) -> Option<(
        ReplacedProgram,
        super::RunningExecutable,
        super::RunningExecutable,
    )> {
        use std::os::unix::process::CommandExt;
        let shell = blocking_program();
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(name);
        std::fs::copy(&shell, &path).expect("copy the shell");
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .expect("chmod copy");
        let mut attempts = 0;
        let child = loop {
            let mut command = std::process::Command::new(&path);
            block_on_stdin(&mut command);
            if own_mount_namespace {
                unsafe {
                    command.pre_exec(|| {
                        if libc::unshare(libc::CLONE_NEWNS) == 0 {
                            Ok(())
                        } else {
                            Err(std::io::Error::last_os_error())
                        }
                    });
                }
            }
            match command.spawn() {
                Ok(child) => break child,
                Err(error) if error.raw_os_error() == Some(libc::ETXTBSY) && attempts < 100 => {
                    attempts += 1;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) if own_mount_namespace && error.raw_os_error() == Some(libc::EPERM) => {
                    return None;
                }
                Err(error) => panic!("spawn copy: {error}"),
            }
        };
        let program = ReplacedProgram {
            child,
            path,
            _dir: dir,
        };
        let pid = program.child.id();
        wait_for_exec(pid);
        let before = super::running_executable(pid).expect("running executable");
        assert_eq!(before.path, program.path);
        std::fs::remove_file(&program.path).expect("unlink the running program");
        let after = super::running_executable(pid).expect("running executable after unlink");
        Some((program, before, after))
    }

    fn root_owned_copy() -> bool {
        unsafe { libc::geteuid() == 0 }
    }

    #[test]
    fn a_nix_wrapped_kwin_is_trusted_under_its_truncated_comm() {
        let Ok(metadata) = std::fs::metadata("/") else {
            return;
        };
        if !super::is_system_owned(
            std::os::unix::fs::MetadataExt::uid(&metadata),
            std::os::unix::fs::MetadataExt::mode(&metadata),
        ) {
            eprintln!("skipped: / is not a root-owned, non-writable directory here");
            return;
        }
        let kwin = |comm: &str, path: &str| super::RunningExecutable {
            path: PathBuf::from(path),
            comm: Some(comm.to_owned()),
            metadata: Some(metadata.clone()),
        };
        let names = ["kwin_wayland", ".kwin_wayland-wrapped"];
        assert!(
            kwin(".kwin_wayland-w", "/nix/store/x/bin/.kwin_wayland-wrapped")
                .is_system_program(&names)
        );
        assert!(kwin("kwin_wayland", "/usr/bin/kwin_wayland").is_system_program(&names));
        assert!(!kwin("kwin_wayland", "/usr/bin/kwin_x11").is_system_program(&names));
        assert!(!kwin("sh", "/usr/bin/kwin_wayland").is_system_program(&names));
    }

    #[test]
    fn a_running_program_whose_file_was_replaced_keeps_its_path_and_image() {
        use std::os::unix::fs::MetadataExt;
        let (program, before, after) = replaced_program("gnome-shell", false).expect("spawn");
        assert_eq!(before.comm.as_deref(), Some("gnome-shell"));
        assert_eq!(
            before.is_system_program(&["gnome-shell"]),
            root_owned_copy()
        );
        assert_eq!(
            after.path, program.path,
            "the deleted suffix must be dropped"
        );
        let meta = after.metadata.as_ref().expect("running image metadata");
        assert_eq!(meta.nlink(), 0);
        assert_eq!(after.is_system_program(&["gnome-shell"]), root_owned_copy());
        assert!(!after.is_system_program(&["kwin_wayland"]));
    }

    #[test]
    fn a_replaced_program_in_another_mount_namespace_is_never_trusted() {
        let Some((_program, before, after)) = replaced_program("gnome-shell", true) else {
            eprintln!("skipped: creating a mount namespace needs root or `unshare -r`");
            return;
        };
        assert_eq!(
            before.is_system_program(&["gnome-shell"]),
            root_owned_copy()
        );
        assert!(after.metadata.is_none());
        assert!(!after.is_system_program(&["gnome-shell"]));
    }

    #[test]
    fn a_replaced_program_run_from_another_mount_namespace_is_never_trusted() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::process::CommandExt;
        let shell = blocking_program();
        let dir = tempfile::tempdir().expect("temp dir");
        let program = dir.path().join("program");
        std::fs::copy(&shell, &program).expect("copy the shell");
        std::fs::set_permissions(
            &program,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .expect("chmod copy");
        let image = std::fs::File::open(&program).expect("open the program in our namespace");
        let fd = image.as_raw_fd();
        let alias = dir.path().join("gnome-shell");
        std::os::unix::fs::symlink(format!("/proc/self/fd/{fd}"), &alias).expect("symlink");
        let mut attempts = 0;
        let child = Reaped(loop {
            let mut command = std::process::Command::new(&alias);
            block_on_stdin(&mut command);
            unsafe {
                command.pre_exec(move || {
                    if libc::fcntl(fd, libc::F_SETFD, 0) != 0
                        || libc::unshare(libc::CLONE_NEWNS) != 0
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            match command.spawn() {
                Ok(child) => break child,
                Err(error) if error.raw_os_error() == Some(libc::ETXTBSY) && attempts < 100 => {
                    attempts += 1;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) if error.raw_os_error() == Some(libc::EPERM) => {
                    eprintln!("skipped: creating a mount namespace needs root or `unshare -r`");
                    return;
                }
                Err(error) => panic!("spawn: {error}"),
            }
        });
        let pid = child.0.id();
        wait_for_exec(pid);
        drop(image);
        std::fs::remove_file(&program).expect("delete the program");
        let judged = super::running_executable(pid).expect("running executable");
        let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).expect("child comm");
        let theirs =
            std::fs::read_link(format!("/proc/{pid}/ns/mnt")).expect("child mount namespace");
        let ours = std::fs::read_link("/proc/self/ns/mnt").expect("our mount namespace");
        let exe = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(format!("/proc/{pid}/exe"))
            .expect("the child's image");
        let image_mount_is_ours = super::mounted_in_our_namespace(exe.as_raw_fd());
        drop(child);
        assert_eq!(comm.trim(), "gnome-shell");
        assert_ne!(
            theirs, ours,
            "the child must run in its own mount namespace"
        );
        assert!(
            image_mount_is_ours,
            "the image must come from one of our mounts"
        );
        assert!(judged.metadata.is_none());
        assert!(!judged.is_system_program(&["gnome-shell"]));
    }

    #[test]
    fn a_program_run_from_behind_a_private_mount_is_judged_by_what_it_runs() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::process::CommandExt;
        let shell = blocking_program();
        let dir = tempfile::tempdir().expect("temp dir");
        let trusted = dir.path().join("gnome-shell");
        let impostor = dir.path().join("impostor");
        for path in [&trusted, &impostor] {
            std::fs::copy(&shell, path).expect("copy the shell");
            std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .expect("chmod copy");
        }
        let target = CString::new(trusted.as_os_str().as_bytes()).unwrap();
        let source = CString::new(impostor.as_os_str().as_bytes()).unwrap();
        let mut attempts = 0;
        let child = Reaped(loop {
            let (target, source) = (target.clone(), source.clone());
            let mut command = std::process::Command::new(&trusted);
            block_on_stdin(&mut command);
            unsafe {
                command.pre_exec(move || {
                    let root = b"/\0";
                    if libc::unshare(libc::CLONE_NEWNS) != 0
                        || libc::mount(
                            std::ptr::null(),
                            root.as_ptr().cast(),
                            std::ptr::null(),
                            libc::MS_REC | libc::MS_PRIVATE,
                            std::ptr::null(),
                        ) != 0
                        || libc::mount(
                            source.as_ptr(),
                            target.as_ptr(),
                            std::ptr::null(),
                            libc::MS_BIND,
                            std::ptr::null(),
                        ) != 0
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            match command.spawn() {
                Ok(child) => break child,
                Err(error) if error.raw_os_error() == Some(libc::ETXTBSY) && attempts < 100 => {
                    attempts += 1;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) if error.raw_os_error() == Some(libc::EPERM) => {
                    eprintln!("skipped: private mounts need root or `unshare -r`");
                    return;
                }
                Err(error) => panic!("spawn behind a private mount: {error}"),
            }
        });
        wait_for_exec(child.0.id());
        let judged = super::running_executable(child.0.id()).expect("running executable");
        drop(child);
        assert_eq!(
            judged.path, trusted,
            "the kernel reports the mounted-over path"
        );
        assert!(judged.metadata.is_none());
        assert!(!judged.is_system_program(&["gnome-shell"]));
    }

    #[test]
    fn a_replaced_program_run_through_another_namespaces_mount_is_never_trusted() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::process::CommandExt;
        let shell = blocking_program();
        let dir = tempfile::tempdir().expect("temp dir");
        let named = dir.path().join("gnome-shell");
        let program = dir.path().join("program");
        for path in [&named, &program] {
            std::fs::copy(&shell, path).expect("copy the shell");
            std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .expect("chmod copy");
        }
        let spawn = |command: &mut std::process::Command| {
            let mut attempts = 0;
            loop {
                match command.spawn() {
                    Ok(child) => return Some(child),
                    Err(error) if error.raw_os_error() == Some(libc::ETXTBSY) && attempts < 100 => {
                        attempts += 1;
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(error) if error.raw_os_error() == Some(libc::EPERM) => return None,
                    Err(error) => panic!("spawn: {error}"),
                }
            }
        };
        let (target, source) = (
            CString::new(named.as_os_str().as_bytes()).unwrap(),
            CString::new(program.as_os_str().as_bytes()).unwrap(),
        );
        let mut helper = std::process::Command::new(&named);
        block_on_stdin(&mut helper);
        unsafe {
            helper.pre_exec(move || {
                let root = b"/\0";
                if libc::unshare(libc::CLONE_NEWNS) != 0
                    || libc::mount(
                        std::ptr::null(),
                        root.as_ptr().cast(),
                        std::ptr::null(),
                        libc::MS_REC | libc::MS_PRIVATE,
                        std::ptr::null(),
                    ) != 0
                    || libc::mount(
                        source.as_ptr(),
                        target.as_ptr(),
                        std::ptr::null(),
                        libc::MS_BIND,
                        std::ptr::null(),
                    ) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let Some(helper) = spawn(&mut helper).map(Reaped) else {
            eprintln!("skipped: private mounts need root or `unshare -r`");
            return;
        };
        wait_for_exec(helper.0.id());
        let alias_dir = tempfile::tempdir().expect("temp dir");
        let alias = alias_dir.path().join("gnome-shell");
        std::os::unix::fs::symlink(format!("/proc/{}/exe", helper.0.id()), &alias)
            .expect("symlink");
        let mut runner = std::process::Command::new(&alias);
        block_on_stdin(&mut runner);
        let runner = Reaped(spawn(&mut runner).expect("run through the helper's mount"));
        let pid = runner.0.id();
        wait_for_exec(pid);
        std::fs::remove_file(&program).expect("delete the program");
        let judged = super::running_executable(pid).expect("running executable");
        let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).expect("runner comm");
        let raw = std::fs::read_link(format!("/proc/{pid}/exe")).expect("runner image");
        let theirs =
            std::fs::read_link(format!("/proc/{pid}/ns/mnt")).expect("runner mount namespace");
        let ours = std::fs::read_link("/proc/self/ns/mnt").expect("our mount namespace");
        let runner_in_our_namespace = theirs == ours;
        drop((runner, helper));
        assert_eq!(comm.trim(), "gnome-shell");
        assert!(
            runner_in_our_namespace,
            "the runner must share the driver's namespace"
        );
        assert!(
            raw.as_os_str()
                .as_bytes()
                .ends_with(b"gnome-shell (deleted)"),
            "the kernel reports the private mount's name: {raw:?}"
        );
        assert!(judged.metadata.is_none());
        assert!(!judged.is_system_program(&["gnome-shell"]));
    }

    #[test]
    fn process_start_time_handles_spaces_in_comm() {
        let mut fields = vec!["S".to_owned()];
        fields.extend((4..=21).map(|field| field.to_string()));
        fields.push("987654".to_owned());
        let fields = fields.join(" ");
        for comm in [
            "fixture with spaces",
            "name with ) parentheses",
            "ends with )",
        ] {
            let stat = format!("42 ({comm}) {fields} 23");
            assert_eq!(
                super::process_start_time_from_stat(&stat),
                Some(987654),
                "{comm}"
            );
        }
        assert_eq!(super::process_start_time_from_stat("bad"), None);
        assert_eq!(
            super::process_start_time_from_stat("42 (short) S 1 2"),
            None
        );
    }

    #[test]
    fn a_controlling_terminal_is_read_with_the_start_time() {
        let stat = |terminal: &str| {
            format!(
                "42 (a ) b) S 41 42 42 {terminal} 42 {}987654 1 2",
                "0 ".repeat(13)
            )
        };
        assert_eq!(
            super::terminal_and_start_from_stat(&stat("34816")),
            Some((34816, 987654))
        );
        assert_eq!(super::terminal_and_start_from_stat(&stat("0")), None);
        assert_eq!(super::terminal_and_start_from_stat("bad"), None);
    }

    #[test]
    fn exit_observation_tells_the_same_live_instance_from_its_end() {
        let stat = |state| super::ProcessStat {
            state,
            parent: 4,
            start_time: 7,
        };
        let parsed = super::process_stat_from_stat(&format!(
            "42 (a) b) S {} 7 23",
            (4..=21)
                .map(|f| f.to_string())
                .collect::<Vec<_>>()
                .join(" ")
        ));
        assert_eq!(parsed, Some(stat('S')));
        assert_eq!(
            super::process_exit_observation(stat('S'), Some(stat('R'))),
            None
        );
        assert_eq!(
            super::process_exit_observation(stat('S'), Some(stat('Z'))),
            Some("zombie")
        );
        assert_eq!(
            super::process_exit_observation(stat('S'), None),
            Some("process_absent")
        );
        let reused = super::ProcessStat {
            state: 'S',
            parent: 4,
            start_time: 8,
        };
        assert_eq!(
            super::process_exit_observation(stat('S'), Some(reused)),
            Some("pid_reused")
        );
    }

    #[test]
    fn direct_process_lookup_skips_threads_dead_and_incomplete_entries() {
        let status = "Name:\ttest app\nState:\tS (sleeping)\nTgid:\t42\n";
        assert_eq!(super::live_name(42, status).as_deref(), Some("test app"));
        assert_eq!(super::live_name(43, status), None);
        assert_eq!(super::live_name(42, "State:\tS\n"), None);
        assert_eq!(super::live_name(42, "State:\tZ\nTgid:\t42\n"), None);
        assert!(super::live_process_name(std::process::id()).is_some());
    }

    #[test]
    fn process_states_fail_closed() {
        assert!(super::is_process_live_state(
            "Name:\ttest\nState:\tR (running)\n"
        ));
        assert!(super::is_process_live_state("State:\tS (sleeping)"));
        assert!(!super::is_process_live_state("State:\tZ (zombie)"));
        assert!(!super::is_process_live_state("State:\tX (dead)"));
        assert!(!super::is_process_live_state("Name:\ttest\n"));
        assert!(!super::is_process_live_state("State:\t"));
    }

    #[test]
    fn real_zombie_is_not_live_and_disappears_after_reaping() {
        let child = unsafe { libc::fork() };
        assert!(
            child >= 0,
            "fork failed: {}",
            std::io::Error::last_os_error()
        );
        if child == 0 {
            unsafe { libc::_exit(0) };
        }

        let pid = child as u32;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut observed_zombie = false;
        while std::time::Instant::now() < deadline {
            if std::fs::read_to_string(format!("/proc/{pid}/status"))
                .ok()
                .is_some_and(|status| status.contains("State:\tZ"))
            {
                observed_zombie = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let live_while_zombie = super::is_process_live(pid);
        let mut status = 0;
        let reaped = unsafe { libc::waitpid(child, &mut status, 0) };

        assert!(observed_zombie, "child never entered zombie state");
        assert!(!live_while_zombie, "zombie pid was reported live");
        assert_eq!(reaped, child, "failed to reap child");
        assert!(!super::is_process_live(pid), "reaped pid was reported live");
    }

    #[test]
    fn kernel_thread_detection_handles_modern_and_legacy_proc_formats() {
        assert_eq!(
            super::is_kernel_thread_from_status(
                "Name:\tkthreadd\nState:\tS (sleeping)\nKthread:\t1\n"
            ),
            Some(true)
        );
        assert_eq!(
            super::is_kernel_thread_from_status("Name:\tbash\nState:\tS (sleeping)\nKthread:\t0\n"),
            Some(false)
        );
        assert_eq!(
            super::is_kernel_thread_from_status(
                "Name:\tbash\nState:\tS (sleeping)\nVmSize:\t12345 kB\n"
            ),
            Some(false)
        );
        assert_eq!(
            super::is_kernel_thread_from_status(
                "Name:\tkthreadd\nState:\tS (sleeping)\nVmSize:\t12345 kB\nKthread:\t1\n"
            ),
            Some(true)
        );
        assert_eq!(
            super::is_kernel_thread_from_status(
                "Name:\tidle-user\nState:\tI (idle)\nKthread:\t0\n"
            ),
            Some(false)
        );
        assert_eq!(
            super::is_kernel_thread_from_status(
                "Name:\tidle-vm\nState:\tI (idle)\nVmSize:\t12345 kB\n"
            ),
            Some(false)
        );
        assert_eq!(
            super::is_kernel_thread_from_status("Name:\tkworker/0:1\nState:\tI (idle)\n"),
            Some(true)
        );
        assert_eq!(
            super::is_kernel_thread_from_status("Name:\tbash\nState:\tS (sleeping)\n"),
            None
        );

        let kthread_flags = 0x0020_8040u64; // PF_NO_SETAFFINITY | PF_KTHREAD | PF_NOFREEZE
        let user_flags = 0x0040_0100u64; // PF_FORKNOEXEC | PF_RANDOMIZE
        assert_eq!(
            super::is_kernel_thread_from_stat(&format!(
                "9 (kworker/u8:1 (events)) I 2 0 0 0 -1 {kthread_flags} 0"
            )),
            Some(true)
        );
        assert_eq!(
            super::is_kernel_thread_from_stat(&format!(
                "10 (my ) app) S 2 10 10 0 -1 {user_flags} 0"
            )),
            Some(false)
        );
        assert_eq!(super::is_kernel_thread_from_stat("malformed"), None);
    }

    #[test]
    fn list_processes_in_filters_kernel_threads_and_keeps_userspace_processes() {
        let dir = tempfile::tempdir().expect("temp proc");
        let write_proc = |pid: u32, status: &str, stat: Option<&str>, cmdline: &[u8]| {
            let pdir = dir.path().join(pid.to_string());
            std::fs::create_dir_all(&pdir).expect("mkdir pid");
            std::fs::write(pdir.join("status"), status).expect("write status");
            if let Some(stat) = stat {
                std::fs::write(pdir.join("stat"), stat).expect("write stat");
            }
            std::fs::write(pdir.join("cmdline"), cmdline).expect("write cmdline");
        };

        // PID 1: normal user-space process on modern kernel (Kthread: 0).
        write_proc(
            1,
            "Name:\tsystemd\nState:\tS (sleeping)\nTgid:\t1\nPid:\t1\nPPid:\t0\nKthread:\t0\n",
            None,
            b"/sbin/systemd\0--user\0",
        );
        // PID 2: container user-space process with Pid=2, PPid=2, and empty cmdline must NOT be dropped.
        write_proc(
            2,
            "Name:\tworker-daemon\nState:\tS (sleeping)\nTgid:\t2\nPid:\t2\nPPid:\t2\nKthread:\t0\n",
            None,
            b"",
        );
        // PID 3: modern kernel thread (Kthread: 1).
        write_proc(
            3,
            "Name:\tkthreadd\nState:\tS (sleeping)\nTgid:\t3\nPid:\t3\nPPid:\t0\nKthread:\t1\n",
            None,
            b"",
        );
        // PID 4: legacy kernel (< 6.4) sleeping kernel thread without Kthread:/VmSize:,
        // PF_KTHREAD set in stat.
        write_proc(
            4,
            "Name:\tkthreadd-legacy\nState:\tS (sleeping)\nTgid:\t4\nPid:\t4\nPPid:\t0\n",
            Some("4 (kthreadd-legacy) S 0 0 0 0 -1 2129984 0"),
            b"",
        );
        // PID 5: legacy kernel (< 6.4) user-space daemon with cleared argv/cmdline, PF_KTHREAD unset.
        write_proc(
            5,
            "Name:\tlegacy-daemon\nState:\tS (sleeping)\nTgid:\t5\nPid:\t5\nPPid:\t1\n",
            Some("5 (legacy-daemon) S 1 5 5 0 -1 4194560 0"),
            b"",
        );
        // PID 6: zombie user-space process.
        write_proc(
            6,
            "Name:\tdefunct-app\nState:\tZ (zombie)\nTgid:\t6\nPid:\t6\nPPid:\t1\nKthread:\t0\n",
            None,
            b"",
        );
        // PID 7: legacy kernel (< 6.4) user-space process with VmSize: present;
        // must be kept from status alone without reading stat.
        write_proc(
            7,
            "Name:\tlegacy-vm-app\nState:\tS (sleeping)\nTgid:\t7\nPid:\t7\nPPid:\t1\nVmSize:\t12345 kB\n",
            Some("7 (legacy-vm-app) S 1 7 7 0 -1 2129984 0"),
            b"/usr/bin/legacy-vm-app\0",
        );
        // PID 8: legacy kernel (< 6.4) idle kernel thread without Kthread:/VmSize:;
        // must be filtered from status alone without reading stat.
        write_proc(
            8,
            "Name:\tkworker/0:1\nState:\tI (idle)\nTgid:\t8\nPid:\t8\nPPid:\t2\n",
            None,
            b"",
        );

        let procs = super::list_processes_in(dir.path());
        let pids: Vec<u32> = procs.iter().map(|p| p.pid).collect();
        assert_eq!(pids, vec![1, 2, 5, 7]);
        assert_eq!(procs[0].cmdline, "/sbin/systemd");
        assert_eq!(procs[1].name, "worker-daemon");
        assert_eq!(procs[2].name, "legacy-daemon");
        assert_eq!(procs[3].cmdline, "/usr/bin/legacy-vm-app");
    }

    #[test]
    fn list_processes_includes_self_and_excludes_kernel_threads() {
        let self_pid = std::process::id();
        let procs = super::list_processes();
        assert!(
            procs.iter().any(|p| p.pid == self_pid),
            "current test process {self_pid} missing from list_processes()"
        );
        for proc_info in &procs {
            let pid_dir = std::path::PathBuf::from(format!("/proc/{}", proc_info.pid));
            if let Ok(status) = std::fs::read_to_string(pid_dir.join("status")) {
                assert_ne!(
                    super::is_kernel_thread_from_status(&status),
                    Some(true),
                    "kernel thread {} ({}) leaked into list_processes()",
                    proc_info.pid,
                    proc_info.name
                );
            }
            if let Ok(stat) = std::fs::read_to_string(pid_dir.join("stat")) {
                assert_ne!(
                    super::is_kernel_thread_from_stat(&stat),
                    Some(true),
                    "PF_KTHREAD process {} ({}) leaked into list_processes()",
                    proc_info.pid,
                    proc_info.name
                );
            }
        }
    }
}
