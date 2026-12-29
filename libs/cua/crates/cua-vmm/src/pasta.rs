//! `pasta` (passt) capability probing and lifecycle management.
//!
//! Since passt's October 2024 change "fwd: Direct inbound spliced forwards
//! to the guest's external address", a connection that arrives at a
//! forwarded *host loopback* address (`-t 127.0.0.1/PORT:PORT`) is
//! delivered to the namespace's public address, not its loopback, unless
//! `--host-lo-to-ns-lo` is given. Older passt (Ubuntu 24.04's) delivered it
//! to the namespace loopback and rejects the option. Every forward cua makes targets a listener on the namespace
//! loopback (QEMU's `hostfwd`, the microVM's `OUTPUT` DNAT on `127.0.0.1`),
//! so with a newer passt the option is required, and with an older one it
//! must not be passed (pasta would refuse to start).
//!
//! Lifecycle: `pasta` normally exits from its `SIGCHLD` handler when its
//! spawned child exits, but older `passt` releases can stay alive after the
//! child is gone (e.g. if `SIGCHLD` was inherited masked, raced with setting
//! `pasta_child_pid`, or deadlocked inside the async-signal-unsafe `exit()`
//! handler where `SIGTERM` cannot break the lock either). This module:
//!
//! * unblocks and resets `SIGCHLD` before exec on Linux ([`configure_command`]),
//! * records each `pasta` helper's PID and `/proc/<pid>/stat` start time in
//!   the VM directory ([`PID_FILE`]),
//! * stops a tracked helper with identity verification, a brief exit grace,
//!   `SIGTERM`, and `SIGKILL` escalation ([`stop_process`], [`stop_process_sync`]),
//!   stopping any verified direct child first so a VM is never orphaned either,
//! * discovers and safely reaps orphaned Cua QEMU `pasta` helpers reparented to
//!   PID 1 with no remaining children ([`orphan_pastas`], [`reap_orphan`]),
//!   strictly scoped to Cua's `-pidfile` / `-name` markers so other tools'
//!   `pasta` processes are never touched.
//!
//! Every signal path fails closed: PID 0, PID 1, overflowing PIDs, processes
//! owned by another effective UID, reused PIDs, and processes whose `/proc`
//! state cannot be read are never signalled.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

#[cfg(any(target_os = "linux", test))]
use crate::process::Signal;
#[cfg(any(target_os = "linux", test))]
use crate::types::is_pool_member;

/// The option that keeps a host-loopback forward on the namespace loopback.
pub const HOST_LO_TO_NS_LO: &str = "--host-lo-to-ns-lo";

/// The helper's PID (and on Linux its `/proc/<pid>/stat` start time) in a VM's
/// run directory.
pub const PID_FILE: &str = "pasta.pid";

/// Minimum age before a childless, PID-1-parented Cua `pasta` helper counts as
/// orphaned. Covers startup while `pasta` is still cloning its namespace child.
pub const ORPHAN_GRACE: Duration = Duration::from_secs(30);

/// How long to wait for `pasta` to exit on its own via `SIGCHLD` after its
/// child has already exited, before sending `SIGTERM`.
#[cfg(any(target_os = "linux", test))]
const SELF_EXIT_GRACE: Duration = Duration::from_millis(100);
/// How long to wait after `SIGTERM` before escalating to `SIGKILL`.
#[cfg(any(target_os = "linux", test))]
const TERM_WAIT: Duration = Duration::from_secs(1);
/// How long to wait for a verified direct child after `SIGTERM` before `SIGKILL`.
#[cfg(target_os = "linux")]
const CHILD_TERM_WAIT: Duration = Duration::from_millis(500);
/// How long to wait after `SIGKILL` to confirm the process is gone.
#[cfg(any(target_os = "linux", test))]
const KILL_WAIT: Duration = Duration::from_secs(2);
#[cfg(any(target_os = "linux", test))]
const GRACE_POLL: Duration = Duration::from_millis(10);
#[cfg(any(target_os = "linux", test))]
const SIGNAL_POLL: Duration = Duration::from_millis(20);
/// Number of [`GRACE_POLL`] probes to wait while a launch wrapper subshell is
/// still running `execve` into `pasta` (~200 ms total across 20 sleep intervals).
#[cfg(target_os = "linux")]
const SHELL_EXEC_POLLS: usize = 21;

/// Whether `help` (the output of `pasta --help`) lists
/// [`HOST_LO_TO_NS_LO`] as an option.
pub fn help_lists_host_lo(help: &str) -> bool {
    help.lines().any(|l| {
        l.trim_start()
            .strip_prefix(HOST_LO_TO_NS_LO)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
    })
}

/// Whether the `pasta` at `bin` takes [`HOST_LO_TO_NS_LO`], from its
/// `--help` (asked once per binary and remembered). A binary that cannot be
/// asked is taken not to: the older behaviour is the one that needs nothing.
pub fn supports_host_lo(bin: &Path) -> bool {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(v) = cache.lock().unwrap().get(bin) {
        return *v;
    }
    let v = std::process::Command::new(bin)
        .arg("--help")
        .stdin(std::process::Stdio::null())
        .output()
        .map(|o| {
            help_lists_host_lo(&String::from_utf8_lossy(&o.stdout))
                || help_lists_host_lo(&String::from_utf8_lossy(&o.stderr))
        })
        .unwrap_or(false);
    cache.lock().unwrap().insert(bin.to_path_buf(), v);
    v
}

/// The arguments that keep host-loopback forwards on the namespace
/// loopback, when `bin` supports them.
pub fn host_lo_args(bin: &Path) -> Vec<String> {
    if supports_host_lo(bin) {
        vec![HOST_LO_TO_NS_LO.to_string()]
    } else {
        Vec::new()
    }
}

/// Whether `pid` can safely be passed to a process-signalling helper (excludes
/// PID 0, PID 1, and values that would overflow `pid_t`).
pub fn is_valid_pid(pid: u32) -> bool {
    pid > 1 && i32::try_from(pid).is_ok()
}

/// Ensures `pasta` (and its wrapper shell) starts with `SIGCHLD` unblocked and
/// set to `SIG_DFL` on Linux, so an inherited signal mask cannot stop `pasta`
/// from reaping its child and exiting.
#[cfg(unix)]
pub fn configure_command(cmd: &mut tokio::process::Command) {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: only async-signal-safe POSIX functions (`sigemptyset`,
        // `sigaddset`, `sigprocmask`, `sigaction`) run between fork and exec,
        // with no heap allocation or locking.
        unsafe {
            cmd.pre_exec(|| {
                let mut set: libc::sigset_t = std::mem::zeroed();
                if libc::sigemptyset(&mut set) == 0 && libc::sigaddset(&mut set, libc::SIGCHLD) == 0
                {
                    let _ = libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
                }
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = libc::SIG_DFL;
                let _ = libc::sigemptyset(&mut sa.sa_mask);
                let _ = libc::sigaction(libc::SIGCHLD, &sa, std::ptr::null_mut());
                Ok(())
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = cmd;
}

/// Writes `pid` (and on Linux its `/proc/<pid>/stat` start time) to
/// `dir/pasta.pid`, returning the recorded start time. Best effort.
pub fn record_pid(dir: &Path, pid: u32) -> Option<u64> {
    if !is_valid_pid(pid) {
        return None;
    }
    #[cfg(target_os = "linux")]
    let starttime = linux::proc_stat(pid).map(|s| s.starttime);
    #[cfg(not(target_os = "linux"))]
    let starttime = None;
    let body = match starttime {
        Some(t) => format!("{pid} {t}\n"),
        None => format!("{pid}\n"),
    };
    let tmp = dir.join(format!(".{PID_FILE}.{pid}.tmp"));
    if std::fs::write(&tmp, body).is_ok() && std::fs::rename(&tmp, dir.join(PID_FILE)).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    starttime
}

/// Reads `dir/pasta.pid` as `(pid, optional_starttime)`.
pub fn read_pid(dir: &Path) -> Option<(u32, Option<u64>)> {
    let text = std::fs::read_to_string(dir.join(PID_FILE)).ok()?;
    parse_pid_record(&text)
}

/// Removes `dir/pasta.pid` (best effort).
pub fn clear_pid(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(PID_FILE));
}

fn record_matches(dir: &Path, pid: u32, starttime: Option<u64>) -> bool {
    read_pid(dir).is_some_and(|(p, t)| {
        p == pid
            && match (t, starttime) {
                (Some(a), Some(b)) => a == b,
                (None, _) | (_, None) => true,
            }
    })
}

/// Removes `dir/pasta.pid` only when it still names `pid` (and `starttime`,
/// when both sides recorded one), so a late cleanup never drops a replacement
/// launch's record.
pub fn clear_pid_if_matches(dir: &Path, pid: u32, starttime: Option<u64>) {
    if record_matches(dir, pid, starttime) {
        clear_pid(dir);
    }
}

fn parse_pid_record(text: &str) -> Option<(u32, Option<u64>)> {
    let mut parts = text.split_whitespace();
    let pid: u32 = parts.next()?.parse().ok()?;
    if !is_valid_pid(pid) {
        return None;
    }
    let starttime = match parts.next() {
        Some(s) => Some(s.parse::<u64>().ok()?),
        None => None,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((pid, starttime))
}

/// What a tracked `pasta` helper must match before it may be signalled.
#[derive(Clone, Copy, Debug)]
pub enum Target<'a> {
    /// A QEMU `pasta` helper launched under `root` (`<home>/vmm/qemu`).
    /// `pidfile` is `<run_dir>/qemu.pid` (a claimed pool member's command line
    /// still carries its original `cua-pool-*` pidfile under the same `root`).
    Qemu { root: &'a Path, pidfile: &'a Path },
    /// A Firecracker microVM `pasta` helper under instance directory `dir`.
    /// Matched via its `/bin/sh <dir>/net.sh` command line (or a claimed
    /// pool-member / standby sibling under the same `instances` parent),
    /// because `pasta` unconditionally `pivot_root`s into an empty `tmpfs` and
    /// sets `PR_SET_DUMPABLE=0` during isolation, so `/proc/<pid>/cwd` cannot
    /// identify the VM directory. Legacy `-- /bin/sh net.sh` helpers are also
    /// accepted with a matching start time or once childless.
    MicroVm { dir: &'a Path },
}

/// An orphaned Cua QEMU `pasta` helper (parent PID 1, no remaining children,
/// owned by our effective UID, older than [`ORPHAN_GRACE`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrphanPasta {
    pub pid: u32,
    pub starttime: u64,
    pub name: String,
    pub root: PathBuf,
    pub recorder_dir: Option<PathBuf>,
    pub age: Duration,
}

impl OrphanPasta {
    /// `<home>/vmm/qemu/<name>` (or `<root>/_golden/.rec-<id>` for a recorder).
    pub fn dir(&self) -> PathBuf {
        self.recorder_dir
            .clone()
            .unwrap_or_else(|| self.root.join(&self.name))
    }

    /// The Cua home this helper belongs to.
    pub fn home(&self) -> PathBuf {
        self.root
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or_default()
    }
}

/// Returns `true` only when every task thread of `pid` has a readable, empty
/// `/proc/<pid>/task/<tid>/children` file. Fails closed (`false`) if `/proc`
/// cannot be inspected or off Linux.
pub fn children_confirmed_empty(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        linux::children_confirmed_empty(pid)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        false
    }
}

/// If `vm_pid`'s parent is a live Cua QEMU `pasta` helper belonging to `root`
/// and owned by our effective UID, returns its `(pid, starttime)`.
pub fn parent_qemu_pasta(vm_pid: u32, root: &Path) -> Option<(u32, u64)> {
    #[cfg(target_os = "linux")]
    {
        linux::parent_qemu_pasta(vm_pid, root)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (vm_pid, root);
        None
    }
}

/// Lists all orphaned Cua QEMU `pasta` helpers currently running under our
/// effective UID. Returns empty off Linux or if `/proc` metadata is unavailable.
pub fn orphan_pastas() -> Vec<OrphanPasta> {
    #[cfg(target_os = "linux")]
    {
        linux::orphan_pastas()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

/// Stops a verified `pasta` helper (after a brief self-exit grace, then
/// `SIGTERM`, then `SIGKILL`). Stops any verified direct child first when
/// ownership is uniquely established (matching start time or exact pidfile).
/// Returns `true` when the target is confirmed gone (including invalid or
/// already-reused PIDs), or `false` if it could not be verified or refused to
/// exit.
pub async fn stop_process(pid: u32, expected_starttime: Option<u64>, target: Target<'_>) -> bool {
    #[cfg(target_os = "linux")]
    {
        linux::stop_process(pid, expected_starttime, target).await
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (pid, expected_starttime, target);
        true
    }
}

/// Blocking variant of [`stop_process`] for synchronous cleanup paths.
pub fn stop_process_sync(pid: u32, expected_starttime: Option<u64>, target: Target<'_>) -> bool {
    #[cfg(target_os = "linux")]
    {
        linux::stop_process_sync(pid, expected_starttime, target)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (pid, expected_starttime, target);
        true
    }
}

/// Tears down an abandoned or cancelled QEMU `pasta` launch, plus its port
/// forwarder, `pasta.pid` (if still matching), and tree membership.
/// `recorded` is `true` when [`record_pid`] was already called for this launch:
/// shared directory cleanup (`nsfwd`, tree membership) is skipped if a
/// synchronous cleanup or retry has already cleared or replaced `pasta.pid`.
/// Returns `true` when the helper is confirmed gone (including invalid,
/// already-reused, or unrelated PIDs), and `false` when it could not be
/// verified, stayed in its wrapper shell past the exec wait window, or refused
/// to exit.
pub async fn stop_launched_qemu(
    pid: u32,
    starttime: Option<u64>,
    root: &Path,
    dir: &Path,
    tree_key: &str,
    recorded: bool,
) -> bool {
    let pidfile = dir.join("qemu.pid");
    let target = Target::Qemu {
        root,
        pidfile: &pidfile,
    };
    #[cfg(target_os = "linux")]
    let gone = match linux::wait_for_shell_exec(pid, starttime).await {
        ShellExec::Ready => stop_process(pid, starttime, target).await,
        ShellExec::Gone => true,
        ShellExec::StillShell | ShellExec::Unknown => false,
    };
    #[cfg(not(target_os = "linux"))]
    let gone = stop_process(pid, starttime, target).await;
    let owns_dir = if recorded {
        record_matches(dir, pid, starttime)
    } else {
        read_pid(dir).is_none() || record_matches(dir, pid, starttime)
    };
    if owns_dir {
        #[cfg(unix)]
        crate::nsfwd::stop(dir);
        if gone {
            clear_pid_if_matches(dir, pid, starttime);
        }
        let _ = crate::tree::leave(tree_key);
    }
    gone
}

/// Tears down an abandoned or cancelled microVM `pasta` launch, plus its port
/// forwarder, `pasta.pid` (if still matching), and tree membership.
#[cfg(unix)]
pub async fn stop_launched_microvm(pid: u32, starttime: Option<u64>, dir: &Path, tree_key: &str) {
    let gone = stop_process(pid, starttime, Target::MicroVm { dir }).await;
    if record_matches(dir, pid, starttime) {
        crate::nsfwd::stop(dir);
        if gone {
            clear_pid_if_matches(dir, pid, starttime);
        }
        let _ = crate::tree::leave(tree_key);
    }
}

/// Re-verifies `orphan` (PID, start time, PPID 1, effective UID, command line,
/// and zero children) before each signal and stops it (`SIGTERM`, then
/// `SIGKILL`). Returns `true` when this call signalled and confirmed it exited.
pub async fn reap_orphan(orphan: &OrphanPasta) -> bool {
    #[cfg(target_os = "linux")]
    {
        linux::reap_orphan(orphan).await
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = orphan;
        false
    }
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ProcStat {
    pub(crate) state: u8,
    ppid: u32,
    pub(crate) starttime: u64,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
struct QemuPastaOwner {
    name: String,
    root: PathBuf,
    recorder_dir: Option<PathBuf>,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MatchKind {
    /// Does not match this VM's `pasta` helper.
    NoMatch,
    /// Uniquely matches this VM's `pasta` helper (safe to stop direct children).
    Exact,
    /// Legacy match without start time (only matched when already childless).
    ChildlessOnly,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Inspect {
    Ours { kind: MatchKind, starttime: u64 },
    Gone,
    Unknown,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShellProbe {
    Alive {
        starttime: u64,
        is_shell: bool,
        is_pasta: bool,
    },
    Gone,
    Unknown,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShellExec {
    /// Process exec'd into `pasta`; proceed to [`stop_process`].
    Ready,
    /// Process is gone, dead, changed start time, wrong eUID, or unrelated.
    Gone,
    /// Wait window expired while the process was still a wrapper shell.
    StillShell,
    /// Process state could not be read or cmdline was non-UTF-8.
    Unknown,
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn is_live_state(state: u8) -> bool {
    !matches!(state, b'Z' | b'X' | b'x')
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_proc_stat(stat: &str) -> Option<ProcStat> {
    let close = stat.rfind(')')?;
    let mut fields = stat[close + 1..].split_whitespace();
    let state = *fields.next()?.as_bytes().first()?;
    let ppid: u32 = fields.next()?.parse().ok()?;
    // Field 3 is `state` (index 0), field 4 is `ppid` (index 1); field 22 is
    // `starttime` (index 19, i.e. 17 skipped fields after `ppid`).
    let starttime: u64 = fields.nth(17)?.parse().ok()?;
    Some(ProcStat {
        state,
        ppid,
        starttime,
    })
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_status_euid(status: &str) -> Option<u32> {
    let line = status.lines().find(|l| l.starts_with("Uid:"))?;
    line.split_whitespace().nth(2)?.parse().ok()
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_uptime(uptime: &str) -> Option<f64> {
    let secs: f64 = uptime.split_whitespace().next()?.parse().ok()?;
    (secs.is_finite() && secs >= 0.0).then_some(secs)
}

#[cfg(any(target_os = "linux", test))]
fn process_age(uptime_secs: f64, starttime_ticks: u64, clk_tck: u64) -> Option<Duration> {
    if !uptime_secs.is_finite() || uptime_secs < 0.0 || clk_tck == 0 {
        return None;
    }
    let elapsed = uptime_secs - (starttime_ticks as f64 / clk_tck as f64);
    if elapsed <= 0.0 {
        Some(Duration::ZERO)
    } else {
        Some(Duration::from_secs_f64(elapsed))
    }
}

#[cfg(any(target_os = "linux", test))]
fn split_cmdline(raw: &[u8]) -> Option<Vec<&str>> {
    let mut args: Vec<&str> = raw
        .split(|b| *b == 0)
        .map(std::str::from_utf8)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    while args.last() == Some(&"") {
        args.pop();
    }
    Some(args)
}

#[cfg(any(target_os = "linux", test))]
fn is_shell_exe(argv0: &str) -> bool {
    Path::new(argv0)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| matches!(n, "sh" | "dash" | "bash"))
}

#[cfg(any(target_os = "linux", test))]
fn is_pasta_exe(argv0: &str) -> bool {
    let Some(name) = Path::new(argv0).file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name == "pasta"
        || name.strip_prefix("pasta.").is_some_and(|suffix| {
            !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
}

#[cfg(any(target_os = "linux", test))]
fn cmdline_flag_value<'a>(args: &[&'a str], flag: &str) -> Option<&'a str> {
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        if arg == flag {
            return iter.next();
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn qemu_pasta_args<'a, 'b>(args: &'a [&'b str]) -> Option<&'a [&'b str]> {
    if !args.first().is_some_and(|a| is_pasta_exe(a)) {
        return None;
    }
    let sep = args.iter().position(|a| *a == "--")?;
    let opts = &args[1..sep];
    if !opts.contains(&"--config-net") || !opts.contains(&"--no-map-gw") {
        return None;
    }
    let after = &args[sep + 1..];
    if after.first() != Some(&"/bin/sh") || after.get(1) != Some(&"netns.sh") {
        return None;
    }
    let qemu_bin = *after.get(2)?;
    let is_qemu = Path::new(qemu_bin)
        .file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with("qemu-system-"));
    is_qemu.then_some(&after[3..])
}

#[cfg(any(target_os = "linux", test))]
fn qemu_pasta_pidfile<'a>(args: &[&'a str]) -> Option<&'a Path> {
    let qemu_args = qemu_pasta_args(args)?;
    let path = Path::new(cmdline_flag_value(qemu_args, "-pidfile")?);
    (path.file_name() == Some(std::ffi::OsStr::new("qemu.pid"))).then_some(path)
}

#[cfg(any(target_os = "linux", test))]
fn parse_qemu_pasta_cmdline(args: &[&str]) -> Option<QemuPastaOwner> {
    let qemu_args = qemu_pasta_args(args)?;
    let name = cmdline_flag_value(qemu_args, "-name")?;
    let pidfile = cmdline_flag_value(qemu_args, "-pidfile")?;
    if name.is_empty() {
        return None;
    }
    let pidfile_path = Path::new(pidfile);
    if !pidfile_path.is_absolute()
        || pidfile_path.file_name() != Some(std::ffi::OsStr::new("qemu.pid"))
    {
        return None;
    }
    let dir = pidfile_path.parent()?;
    let recorder = dir
        .file_name()
        .is_some_and(|d| d.to_string_lossy().starts_with(".rec-"))
        && dir
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|g| g == "_golden");
    if recorder {
        let root = dir.parent()?.parent()?;
        if !root.ends_with("vmm/qemu") {
            return None;
        }
        return Some(QemuPastaOwner {
            name: name.to_string(),
            root: root.to_path_buf(),
            recorder_dir: Some(dir.to_path_buf()),
        });
    }
    if dir.file_name()? != name {
        return None;
    }
    let root = dir.parent()?;
    if !root.ends_with("vmm/qemu") {
        return None;
    }
    Some(QemuPastaOwner {
        name: name.to_string(),
        root: root.to_path_buf(),
        recorder_dir: None,
    })
}

#[cfg(any(target_os = "linux", test))]
fn microvm_pasta_script<'a>(args: &[&'a str]) -> Option<&'a str> {
    let sep = args.iter().position(|a| *a == "--")?;
    let opts = &args[1..sep];
    let after = &args[sep + 1..];
    (args.first().is_some_and(|a| is_pasta_exe(a))
        && opts.contains(&"--config-net")
        && opts.contains(&"--no-map-gw")
        && after.len() == 2
        && after[0] == "/bin/sh")
        .then_some(after[1])
}

#[cfg(any(target_os = "linux", test))]
fn is_microvm_standby_name(name: &str) -> bool {
    name.strip_prefix("sb-")
        .is_some_and(|hex| hex.len() == 8 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[cfg(any(target_os = "linux", test))]
fn paths_match(candidate: &Path, expected: &Path, expected_canon: Option<&Path>) -> bool {
    candidate == expected || expected_canon.is_some_and(|c| candidate == c)
}

#[cfg(any(target_os = "linux", test))]
fn matches_target_info(
    args: &[&str],
    starttime_matches: bool,
    children_empty: bool,
    target: Target<'_>,
    canon_dir: Option<&Path>,
) -> MatchKind {
    match target {
        Target::Qemu { root, pidfile } => {
            if qemu_pasta_pidfile(args) == Some(pidfile) {
                return MatchKind::Exact;
            }
            let claimed_pool = parse_qemu_pasta_cmdline(args)
                .is_some_and(|o| o.root == root && is_pool_member(&o.name));
            if !claimed_pool {
                return MatchKind::NoMatch;
            }
            if starttime_matches {
                MatchKind::Exact
            } else if children_empty {
                MatchKind::ChildlessOnly
            } else {
                MatchKind::NoMatch
            }
        }
        Target::MicroVm { dir } => {
            let Some(script) = microvm_pasta_script(args) else {
                return MatchKind::NoMatch;
            };
            if script == "net.sh" {
                // Legacy microVM helper launched before `net.sh` was passed by
                // absolute path.
                return if starttime_matches {
                    MatchKind::Exact
                } else if children_empty {
                    MatchKind::ChildlessOnly
                } else {
                    MatchKind::NoMatch
                };
            }
            let script_path = Path::new(script);
            if !script_path.is_absolute()
                || script_path
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
                || script_path.file_name() != Some(std::ffi::OsStr::new("net.sh"))
            {
                return MatchKind::NoMatch;
            }
            let Some(script_dir) = script_path.parent() else {
                return MatchKind::NoMatch;
            };
            if paths_match(script_dir, dir, canon_dir) {
                return MatchKind::Exact;
            }
            // Claimed pool members and standbys are renamed within `<root>/instances`
            // while keeping their original `pasta` command line.
            let claimed_sibling = script_dir.parent().is_some_and(|sp| {
                !sp.as_os_str().is_empty()
                    && (dir.parent() == Some(sp) || canon_dir.and_then(Path::parent) == Some(sp))
            }) && script_dir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| is_pool_member(n) || is_microvm_standby_name(n));
            if !claimed_sibling {
                return MatchKind::NoMatch;
            }
            if starttime_matches {
                MatchKind::Exact
            } else if children_empty {
                MatchKind::ChildlessOnly
            } else {
                MatchKind::NoMatch
            }
        }
    }
}

#[cfg(any(target_os = "linux", test))]
async fn wait_for_shell_exec_with<P, S, SFut>(
    expected_starttime: Option<u64>,
    max_polls: usize,
    mut probe: P,
    mut sleep: S,
) -> ShellExec
where
    P: FnMut() -> ShellProbe,
    S: FnMut() -> SFut,
    SFut: std::future::Future<Output = ()>,
{
    let mut pinned_starttime = expected_starttime;
    let mut saw_shell = false;
    for attempt in 0..max_polls {
        match probe() {
            ShellProbe::Gone => return ShellExec::Gone,
            ShellProbe::Unknown => return ShellExec::Unknown,
            ShellProbe::Alive {
                starttime,
                is_shell,
                is_pasta,
            } => {
                if pinned_starttime.is_some_and(|t| starttime != t) {
                    return ShellExec::Gone;
                }
                if is_shell {
                    pinned_starttime.get_or_insert(starttime);
                    saw_shell = true;
                    if attempt + 1 < max_polls {
                        sleep().await;
                    }
                } else if is_pasta {
                    return ShellExec::Ready;
                } else {
                    return ShellExec::Gone;
                }
            }
        }
    }
    if saw_shell {
        ShellExec::StillShell
    } else {
        ShellExec::Unknown
    }
}

#[cfg(any(target_os = "linux", test))]
async fn stop_process_with<I, C, CFut, W, WFut, Sig>(
    expected_starttime: Option<u64>,
    mut inspect_fn: I,
    mut stop_children: C,
    mut wait_gone_fn: W,
    mut signal_fn: Sig,
) -> bool
where
    I: FnMut(Option<u64>) -> Inspect,
    C: FnMut(u64) -> CFut,
    CFut: std::future::Future<Output = ()>,
    W: FnMut(Option<u64>, Duration, Duration) -> WFut,
    WFut: std::future::Future<Output = Inspect>,
    Sig: FnMut(u64, Signal),
{
    let (pinned_starttime, state) = match inspect_fn(expected_starttime) {
        Inspect::Gone => return true,
        Inspect::Unknown => return false,
        Inspect::Ours {
            kind: MatchKind::Exact,
            starttime,
        } => {
            stop_children(starttime).await;
            let state = wait_gone_fn(Some(starttime), SELF_EXIT_GRACE, GRACE_POLL).await;
            (starttime, state)
        }
        Inspect::Ours {
            kind: MatchKind::ChildlessOnly | MatchKind::NoMatch,
            starttime,
        } => {
            let state = wait_gone_fn(Some(starttime), SELF_EXIT_GRACE, GRACE_POLL).await;
            (starttime, state)
        }
    };
    let expected_starttime = Some(pinned_starttime);
    match state {
        Inspect::Gone => return true,
        Inspect::Unknown => return false,
        Inspect::Ours { .. } => {}
    }
    signal_fn(pinned_starttime, Signal::Term);
    match wait_gone_fn(expected_starttime, TERM_WAIT, SIGNAL_POLL).await {
        Inspect::Gone => return true,
        Inspect::Unknown => return false,
        Inspect::Ours { .. } => {}
    }
    signal_fn(pinned_starttime, Signal::Kill);
    wait_gone_fn(expected_starttime, KILL_WAIT, SIGNAL_POLL).await == Inspect::Gone
}

#[cfg(any(target_os = "linux", test))]
fn stop_process_sync_with<I, C, W, Sig>(
    expected_starttime: Option<u64>,
    mut inspect_fn: I,
    mut stop_children: C,
    mut wait_gone_fn: W,
    mut signal_fn: Sig,
) -> bool
where
    I: FnMut(Option<u64>) -> Inspect,
    C: FnMut(u64),
    W: FnMut(Option<u64>, Duration, Duration) -> Inspect,
    Sig: FnMut(u64, Signal),
{
    let (pinned_starttime, state) = match inspect_fn(expected_starttime) {
        Inspect::Gone => return true,
        Inspect::Unknown => return false,
        Inspect::Ours {
            kind: MatchKind::Exact,
            starttime,
        } => {
            stop_children(starttime);
            let state = wait_gone_fn(Some(starttime), SELF_EXIT_GRACE, GRACE_POLL);
            (starttime, state)
        }
        Inspect::Ours {
            kind: MatchKind::ChildlessOnly | MatchKind::NoMatch,
            starttime,
        } => {
            let state = wait_gone_fn(Some(starttime), SELF_EXIT_GRACE, GRACE_POLL);
            (starttime, state)
        }
    };
    let expected_starttime = Some(pinned_starttime);
    match state {
        Inspect::Gone => return true,
        Inspect::Unknown => return false,
        Inspect::Ours { .. } => {}
    }
    signal_fn(pinned_starttime, Signal::Term);
    match wait_gone_fn(expected_starttime, TERM_WAIT, SIGNAL_POLL) {
        Inspect::Gone => return true,
        Inspect::Unknown => return false,
        Inspect::Ours { .. } => {}
    }
    signal_fn(pinned_starttime, Signal::Kill);
    wait_gone_fn(expected_starttime, KILL_WAIT, SIGNAL_POLL) == Inspect::Gone
}

#[cfg(any(target_os = "linux", test))]
#[allow(clippy::too_many_arguments)]
fn is_orphan_candidate(
    pid: u32,
    stat: ProcStat,
    euid: u32,
    my_euid: u32,
    args: &[&str],
    children_empty: bool,
    age: Duration,
    grace: Duration,
) -> Option<OrphanPasta> {
    if !is_valid_pid(pid)
        || !is_live_state(stat.state)
        || stat.ppid != 1
        || euid != my_euid
        || !children_empty
        || age < grace
    {
        return None;
    }
    let owner = parse_qemu_pasta_cmdline(args)?;
    Some(OrphanPasta {
        pid,
        starttime: stat.starttime,
        name: owner.name,
        root: owner.root,
        recorder_dir: owner.recorder_dir,
        age,
    })
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashSet;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use super::{
        CHILD_TERM_WAIT, GRACE_POLL, Inspect, KILL_WAIT, MatchKind, ORPHAN_GRACE, OrphanPasta,
        ProcStat, SHELL_EXEC_POLLS, SIGNAL_POLL, ShellExec, ShellProbe, TERM_WAIT, Target,
        clear_pid_if_matches, is_live_state, is_orphan_candidate, is_pasta_exe, is_shell_exe,
        is_valid_pid, matches_target_info, parse_proc_stat, parse_proc_status_euid,
        parse_proc_uptime, parse_qemu_pasta_cmdline, process_age, split_cmdline,
        stop_process_sync_with, stop_process_with, wait_for_shell_exec_with,
    };
    use crate::process::{ProcId, Signal};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ProcRead<T> {
        Ok(T),
        Gone,
        Unknown,
    }

    /// Signals process `pid` if it still is the one that started then.
    fn signal_started(pid: u32, starttime: u64, signal: Signal) {
        if let Some(p) = ProcId::at(pid, starttime) {
            p.signal(signal);
        }
    }

    fn my_euid() -> u32 {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() }
    }

    fn clk_tck() -> Option<u64> {
        // SAFETY: sysconf(_SC_CLK_TCK) has no preconditions.
        let v = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        u64::try_from(v).ok().filter(|&t| t > 0)
    }

    fn is_gone_err(e: &std::io::Error) -> bool {
        e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH)
    }

    fn read_proc_string(path: &str) -> ProcRead<String> {
        match std::fs::read_to_string(path) {
            Ok(s) => ProcRead::Ok(s),
            Err(e) if is_gone_err(&e) => ProcRead::Gone,
            Err(_) => ProcRead::Unknown,
        }
    }

    fn read_proc_bytes(path: &str) -> ProcRead<Vec<u8>> {
        match std::fs::read(path) {
            Ok(b) => ProcRead::Ok(b),
            Err(e) if is_gone_err(&e) => ProcRead::Gone,
            Err(_) => ProcRead::Unknown,
        }
    }

    pub(super) fn proc_stat(pid: u32) -> Option<ProcStat> {
        match read_proc_stat(pid) {
            ProcRead::Ok(s) => Some(s),
            ProcRead::Gone | ProcRead::Unknown => None,
        }
    }

    fn read_proc_stat(pid: u32) -> ProcRead<ProcStat> {
        match read_proc_string(&format!("/proc/{pid}/stat")) {
            ProcRead::Ok(s) => parse_proc_stat(&s).map_or(ProcRead::Unknown, ProcRead::Ok),
            ProcRead::Gone => ProcRead::Gone,
            ProcRead::Unknown => ProcRead::Unknown,
        }
    }

    fn read_proc_euid(pid: u32) -> ProcRead<u32> {
        match read_proc_string(&format!("/proc/{pid}/status")) {
            ProcRead::Ok(s) => parse_proc_status_euid(&s).map_or(ProcRead::Unknown, ProcRead::Ok),
            ProcRead::Gone => ProcRead::Gone,
            ProcRead::Unknown => ProcRead::Unknown,
        }
    }

    /// Reads direct children from every task thread of `pid`. Returns `None`
    /// (fail closed) if `/proc/<pid>/task` or any `children` file is unreadable.
    fn direct_children(pid: u32) -> Option<Vec<u32>> {
        let entries = std::fs::read_dir(format!("/proc/{pid}/task")).ok()?;
        let mut saw_task = false;
        let mut out = Vec::new();
        for entry in entries {
            let entry = entry.ok()?;
            saw_task = true;
            let text = std::fs::read_to_string(entry.path().join("children")).ok()?;
            for tok in text.split_whitespace() {
                let child: u32 = tok.parse().ok()?;
                if is_valid_pid(child) && child != pid && !out.contains(&child) {
                    out.push(child);
                }
            }
        }
        saw_task.then_some(out)
    }

    pub(super) fn children_confirmed_empty(pid: u32) -> bool {
        direct_children(pid).is_some_and(|c| c.is_empty())
    }

    fn inspect(pid: u32, expected_starttime: Option<u64>, target: Target<'_>) -> Inspect {
        if !is_valid_pid(pid) {
            return Inspect::Gone;
        }
        let stat = match read_proc_stat(pid) {
            ProcRead::Ok(s) => s,
            ProcRead::Gone => return Inspect::Gone,
            ProcRead::Unknown => return Inspect::Unknown,
        };
        if !is_live_state(stat.state) {
            return Inspect::Gone;
        }
        if expected_starttime.is_some_and(|t| stat.starttime != t) {
            return Inspect::Gone;
        }
        let euid = match read_proc_euid(pid) {
            ProcRead::Ok(u) => u,
            ProcRead::Gone => return Inspect::Gone,
            ProcRead::Unknown => return Inspect::Unknown,
        };
        if euid != my_euid() {
            return Inspect::Gone;
        }
        let raw = match read_proc_bytes(&format!("/proc/{pid}/cmdline")) {
            ProcRead::Ok(b) if !b.is_empty() => b,
            ProcRead::Ok(_) | ProcRead::Gone => return Inspect::Gone,
            ProcRead::Unknown => return Inspect::Unknown,
        };
        let Some(args) = split_cmdline(&raw) else {
            return Inspect::Unknown;
        };
        let starttime_matches = expected_starttime == Some(stat.starttime);
        let children_empty = children_confirmed_empty(pid);
        let canon_dir = match target {
            Target::MicroVm { dir } => std::fs::canonicalize(dir).ok(),
            Target::Qemu { .. } => None,
        };
        match matches_target_info(
            &args,
            starttime_matches,
            children_empty,
            target,
            canon_dir.as_deref(),
        ) {
            MatchKind::NoMatch => Inspect::Gone,
            kind => Inspect::Ours {
                kind,
                starttime: stat.starttime,
            },
        }
    }

    fn is_live_process(pid: u32, starttime: u64, euid: u32) -> bool {
        is_valid_pid(pid)
            && matches!(read_proc_stat(pid), ProcRead::Ok(s) if is_live_state(s.state) && s.starttime == starttime)
            && matches!(read_proc_euid(pid), ProcRead::Ok(u) if u == euid)
    }

    fn is_verified_child(
        child: u32,
        parent: u32,
        parent_starttime: u64,
        child_starttime: u64,
        euid: u32,
    ) -> bool {
        is_valid_pid(child)
            && matches!(read_proc_stat(child), ProcRead::Ok(s) if is_live_state(s.state) && s.ppid == parent && s.starttime == child_starttime)
            && matches!(read_proc_euid(child), ProcRead::Ok(u) if u == euid)
            && is_live_process(parent, parent_starttime, euid)
    }

    fn verified_children(parent: u32, parent_starttime: u64) -> Vec<(u32, u64)> {
        let euid = my_euid();
        if !is_live_process(parent, parent_starttime, euid) {
            return Vec::new();
        }
        let Some(children) = direct_children(parent) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for c in children {
            if let ProcRead::Ok(s) = read_proc_stat(c)
                && is_live_state(s.state)
                && s.ppid == parent
                && matches!(read_proc_euid(c), ProcRead::Ok(u) if u == euid)
                && is_live_process(parent, parent_starttime, euid)
            {
                out.push((c, s.starttime));
            }
        }
        out
    }

    async fn stop_verified_children(parent: u32, parent_starttime: u64) {
        let euid = my_euid();
        for (child, starttime) in verified_children(parent, parent_starttime) {
            if !is_verified_child(child, parent, parent_starttime, starttime, euid) {
                continue;
            }
            signal_started(child, starttime, Signal::Term);
            let deadline = Instant::now() + CHILD_TERM_WAIT;
            while Instant::now() < deadline
                && is_verified_child(child, parent, parent_starttime, starttime, euid)
            {
                tokio::time::sleep(SIGNAL_POLL).await;
            }
            if is_verified_child(child, parent, parent_starttime, starttime, euid) {
                signal_started(child, starttime, Signal::Kill);
                let deadline = Instant::now() + KILL_WAIT;
                while Instant::now() < deadline
                    && is_verified_child(child, parent, parent_starttime, starttime, euid)
                {
                    tokio::time::sleep(SIGNAL_POLL).await;
                }
            }
        }
    }

    fn stop_verified_children_sync(parent: u32, parent_starttime: u64) {
        let euid = my_euid();
        for (child, starttime) in verified_children(parent, parent_starttime) {
            if !is_verified_child(child, parent, parent_starttime, starttime, euid) {
                continue;
            }
            signal_started(child, starttime, Signal::Term);
            let deadline = Instant::now() + CHILD_TERM_WAIT;
            while Instant::now() < deadline
                && is_verified_child(child, parent, parent_starttime, starttime, euid)
            {
                std::thread::sleep(SIGNAL_POLL);
            }
            if is_verified_child(child, parent, parent_starttime, starttime, euid) {
                signal_started(child, starttime, Signal::Kill);
                let deadline = Instant::now() + KILL_WAIT;
                while Instant::now() < deadline
                    && is_verified_child(child, parent, parent_starttime, starttime, euid)
                {
                    std::thread::sleep(SIGNAL_POLL);
                }
            }
        }
    }

    fn probe_shell_exec(pid: u32, euid: u32) -> ShellProbe {
        let stat = match read_proc_stat(pid) {
            ProcRead::Ok(s) => s,
            ProcRead::Gone => return ShellProbe::Gone,
            ProcRead::Unknown => return ShellProbe::Unknown,
        };
        if !is_live_state(stat.state) {
            return ShellProbe::Gone;
        }
        match read_proc_euid(pid) {
            ProcRead::Ok(u) if u == euid => {}
            ProcRead::Ok(_) | ProcRead::Gone => return ShellProbe::Gone,
            ProcRead::Unknown => return ShellProbe::Unknown,
        }
        let raw = match read_proc_bytes(&format!("/proc/{pid}/cmdline")) {
            ProcRead::Ok(b) if !b.is_empty() => b,
            ProcRead::Ok(_) | ProcRead::Gone => return ShellProbe::Gone,
            ProcRead::Unknown => return ShellProbe::Unknown,
        };
        let Some(args) = split_cmdline(&raw) else {
            return ShellProbe::Unknown;
        };
        let argv0 = args.first().copied().unwrap_or_default();
        ShellProbe::Alive {
            starttime: stat.starttime,
            is_shell: is_shell_exe(argv0),
            is_pasta: is_pasta_exe(argv0),
        }
    }

    /// Wait briefly while the launch wrapper's backgrounded subshell is still
    /// executing `execve` into `pasta`. Runs even when `expected_starttime` is
    /// already recorded, because Linux preserves `starttime` across `execve`
    /// and `record_pid` may have observed the subshell before `execve`.
    pub(super) async fn wait_for_shell_exec(
        pid: u32,
        expected_starttime: Option<u64>,
    ) -> ShellExec {
        if !is_valid_pid(pid) {
            return ShellExec::Gone;
        }
        let euid = my_euid();
        wait_for_shell_exec_with(
            expected_starttime,
            SHELL_EXEC_POLLS,
            || probe_shell_exec(pid, euid),
            || tokio::time::sleep(GRACE_POLL),
        )
        .await
    }

    async fn wait_gone(
        pid: u32,
        expected_starttime: Option<u64>,
        target: Target<'_>,
        budget: Duration,
        poll: Duration,
    ) -> Inspect {
        let deadline = Instant::now() + budget;
        loop {
            let state = inspect(pid, expected_starttime, target);
            if state == Inspect::Gone || state == Inspect::Unknown || Instant::now() >= deadline {
                return state;
            }
            tokio::time::sleep(poll).await;
        }
    }

    fn wait_gone_sync(
        pid: u32,
        expected_starttime: Option<u64>,
        target: Target<'_>,
        budget: Duration,
        poll: Duration,
    ) -> Inspect {
        let deadline = Instant::now() + budget;
        loop {
            let state = inspect(pid, expected_starttime, target);
            if state == Inspect::Gone || state == Inspect::Unknown || Instant::now() >= deadline {
                return state;
            }
            std::thread::sleep(poll);
        }
    }

    pub(super) async fn stop_process(
        pid: u32,
        expected_starttime: Option<u64>,
        target: Target<'_>,
    ) -> bool {
        stop_process_with(
            expected_starttime,
            |st| inspect(pid, st, target),
            |parent_st| stop_verified_children(pid, parent_st),
            |st, budget, poll| wait_gone(pid, st, target, budget, poll),
            |starttime, sig| signal_started(pid, starttime, sig),
        )
        .await
    }

    pub(super) fn stop_process_sync(
        pid: u32,
        expected_starttime: Option<u64>,
        target: Target<'_>,
    ) -> bool {
        stop_process_sync_with(
            expected_starttime,
            |st| inspect(pid, st, target),
            |parent_st| stop_verified_children_sync(pid, parent_st),
            |st, budget, poll| wait_gone_sync(pid, st, target, budget, poll),
            |starttime, sig| signal_started(pid, starttime, sig),
        )
    }

    pub(super) fn parent_qemu_pasta(vm_pid: u32, root: &Path) -> Option<(u32, u64)> {
        if !is_valid_pid(vm_pid) {
            return None;
        }
        let vm_stat = proc_stat(vm_pid)?;
        let ppid = vm_stat.ppid;
        if !is_valid_pid(ppid) {
            return None;
        }
        let pstat = proc_stat(ppid)?;
        if !is_live_state(pstat.state) {
            return None;
        }
        let ProcRead::Ok(euid) = read_proc_euid(ppid) else {
            return None;
        };
        if euid != my_euid() {
            return None;
        }
        let ProcRead::Ok(raw) = read_proc_bytes(&format!("/proc/{ppid}/cmdline")) else {
            return None;
        };
        let args = split_cmdline(&raw)?;
        let owner = parse_qemu_pasta_cmdline(&args)?;
        (owner.root == root).then_some((ppid, pstat.starttime))
    }

    pub(super) fn orphan_pastas() -> Vec<OrphanPasta> {
        let Ok(uptime_text) = std::fs::read_to_string("/proc/uptime") else {
            return Vec::new();
        };
        let (Some(uptime), Some(ticks)) = (parse_proc_uptime(&uptime_text), clk_tck()) else {
            return Vec::new();
        };
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        let euid = my_euid();
        let mut parents_with_children = HashSet::new();
        let mut candidates = Vec::new();
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
            else {
                continue;
            };
            let Some(stat) = proc_stat(pid) else {
                continue;
            };
            if stat.ppid > 1 {
                parents_with_children.insert(stat.ppid);
            }
            if !is_valid_pid(pid) || !is_live_state(stat.state) || stat.ppid != 1 {
                continue;
            }
            let ProcRead::Ok(proc_euid) = read_proc_euid(pid) else {
                continue;
            };
            if proc_euid != euid {
                continue;
            }
            let ProcRead::Ok(raw) = read_proc_bytes(&format!("/proc/{pid}/cmdline")) else {
                continue;
            };
            let Some(args) = split_cmdline(&raw) else {
                continue;
            };
            if parse_qemu_pasta_cmdline(&args).is_none() {
                continue;
            }
            let Some(age) = process_age(uptime, stat.starttime, ticks) else {
                continue;
            };
            if age < ORPHAN_GRACE {
                continue;
            }
            if let Some(candidate) = is_orphan_candidate(
                pid,
                stat,
                proc_euid,
                euid,
                &args,
                children_confirmed_empty(pid),
                age,
                ORPHAN_GRACE,
            ) {
                candidates.push(candidate);
            }
        }
        candidates.retain(|c| !parents_with_children.contains(&c.pid));
        candidates
    }

    fn still_orphan(orphan: &OrphanPasta) -> bool {
        if !is_valid_pid(orphan.pid) {
            return false;
        }
        let Some(stat) = proc_stat(orphan.pid) else {
            return false;
        };
        if !is_live_state(stat.state) || stat.ppid != 1 || stat.starttime != orphan.starttime {
            return false;
        }
        if !matches!(read_proc_euid(orphan.pid), ProcRead::Ok(u) if u == my_euid()) {
            return false;
        }
        let ProcRead::Ok(raw) = read_proc_bytes(&format!("/proc/{}/cmdline", orphan.pid)) else {
            return false;
        };
        let Some(args) = split_cmdline(&raw) else {
            return false;
        };
        let Some(owner) = parse_qemu_pasta_cmdline(&args) else {
            return false;
        };
        owner.name == orphan.name
            && owner.root == orphan.root
            && owner.recorder_dir == orphan.recorder_dir
            && children_confirmed_empty(orphan.pid)
    }

    fn is_same_process_gone(pid: u32, starttime: u64) -> bool {
        match read_proc_stat(pid) {
            ProcRead::Gone => true,
            ProcRead::Ok(s) => !is_live_state(s.state) || s.starttime != starttime,
            ProcRead::Unknown => false,
        }
    }

    pub(super) async fn reap_orphan(orphan: &OrphanPasta) -> bool {
        if !still_orphan(orphan) {
            return false;
        }
        signal_started(orphan.pid, orphan.starttime, Signal::Term);
        let deadline = Instant::now() + TERM_WAIT;
        while Instant::now() < deadline {
            if is_same_process_gone(orphan.pid, orphan.starttime) {
                clear_pid_if_matches(&orphan.dir(), orphan.pid, Some(orphan.starttime));
                return true;
            }
            if !still_orphan(orphan) {
                return false;
            }
            tokio::time::sleep(SIGNAL_POLL).await;
        }
        if !still_orphan(orphan) {
            return false;
        }
        signal_started(orphan.pid, orphan.starttime, Signal::Kill);
        let deadline = Instant::now() + KILL_WAIT;
        while Instant::now() < deadline {
            if is_same_process_gone(orphan.pid, orphan.starttime) {
                clear_pid_if_matches(&orphan.dir(), orphan.pid, Some(orphan.starttime));
                return true;
            }
            tokio::time::sleep(SIGNAL_POLL).await;
        }
        if is_same_process_gone(orphan.pid, orphan.starttime) {
            clear_pid_if_matches(&orphan.dir(), orphan.pid, Some(orphan.starttime));
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `pasta --help` of passt 2026_10_02 (Fedora), trimmed to the lines
    /// around the option.
    const NEW_HELP: &str = "    SPEC is as described above\n    default: auto\n  -U, --udp-ns SPEC\tUDP port forwarding to init namespace\n    SPEC is as described above\n    default: auto\n  --host-lo-to-ns-lo\tTranslate host-loopback forwards to\n\t\t\tnamespace loopback\n  --userns NSPATH \tTarget user namespace to join\n  --netns PATH|NAME\tTarget network namespace to join\n  --netns-only\t\tDon't join existing user namespace\n    implied if PATH or NAME are given without --userns\n";
    /// `pasta --help` of Ubuntu 24.04's passt (git 20240220), same lines.
    const OLD_HELP: &str = "  -U, --udp-ns SPEC\tUDP port forwarding to init namespace\n    SPEC is as described above\n    default: auto\n  --userns NSPATH \tTarget user namespace to join\n  --netns PATH|NAME\tTarget network namespace to join\n  --netns-only\t\tDon't join existing user namespace\n    implied if PATH or NAME are given without --userns\n  --no-netns-quit\tDon't quit if filesystem-bound target\n  \t\t\tnetwork namespace is deleted\n";

    #[test]
    fn probe_parses_both_helps() {
        assert!(help_lists_host_lo(NEW_HELP));
        assert!(!help_lists_host_lo(OLD_HELP));
        assert!(!help_lists_host_lo(""));
        // A mention in another option's text is not the option.
        assert!(!help_lists_host_lo("  --other  see --host-lo-to-ns-lo\n"));
        assert!(!help_lists_host_lo("  --host-lo-to-ns-lo-x\tnope\n"));
    }

    #[test]
    fn missing_binary_is_unsupported() {
        assert!(!supports_host_lo(Path::new("/nonexistent/pasta")));
    }

    #[test]
    fn pid_validation_rejects_system_and_overflow_values() {
        assert!(!is_valid_pid(0));
        assert!(!is_valid_pid(1));
        assert!(is_valid_pid(2));
        assert!(is_valid_pid(i32::MAX as u32));
        assert!(!is_valid_pid(i32::MAX as u32 + 1));
        assert!(!is_valid_pid(u32::MAX));
    }

    #[test]
    fn pid_record_round_trips_and_rejects_bad_input() {
        assert_eq!(parse_pid_record("4242\n"), Some((4242, None)));
        assert_eq!(
            parse_pid_record("4242 987654\n"),
            Some((4242, Some(987654)))
        );
        assert_eq!(parse_pid_record("0"), None);
        assert_eq!(parse_pid_record("1 100"), None);
        assert_eq!(parse_pid_record("not-a-pid"), None);
        assert_eq!(parse_pid_record("4242 nope"), None);
        assert_eq!(parse_pid_record("4242 100 extra"), None);

        let dir = tempfile::tempdir().unwrap();
        assert_eq!(record_pid(dir.path(), 0), None);
        assert_eq!(record_pid(dir.path(), 1), None);
        assert_eq!(read_pid(dir.path()), None);

        std::fs::write(dir.path().join(PID_FILE), "4242 555\n").unwrap();
        assert_eq!(read_pid(dir.path()), Some((4242, Some(555))));
        // A different launch's PID or start time leaves the record alone.
        clear_pid_if_matches(dir.path(), 4243, Some(555));
        clear_pid_if_matches(dir.path(), 4242, Some(999));
        assert_eq!(read_pid(dir.path()), Some((4242, Some(555))));
        // A matching PID and start time removes it.
        clear_pid_if_matches(dir.path(), 4242, Some(555));
        assert_eq!(read_pid(dir.path()), None);
    }

    #[test]
    fn proc_stat_handles_spaces_and_parens_in_comm() {
        let line = "1234 (pasta (avx2) 1) S 1 1234 1234 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 987654321 1000 500";
        assert_eq!(
            parse_proc_stat(line),
            Some(ProcStat {
                state: b'S',
                ppid: 1,
                starttime: 987_654_321,
            })
        );
        assert_eq!(parse_proc_stat("1234 (unclosed"), None);
        assert_eq!(parse_proc_stat("1234 (short) S 1 2 3"), None);
        assert!(is_live_state(b'S'));
        assert!(is_live_state(b'R'));
        assert!(!is_live_state(b'Z'));
        assert!(!is_live_state(b'X'));
    }

    #[test]
    fn proc_status_and_uptime_parse() {
        let status = "Name:\tpasta\nState:\tS (sleeping)\nUid:\t1000\t1001\t1001\t1001\n";
        assert_eq!(parse_proc_status_euid(status), Some(1001));
        assert_eq!(parse_proc_status_euid("Name:\tpasta\n"), None);
        assert_eq!(parse_proc_uptime("123.50 456.00\n"), Some(123.5));
        assert_eq!(parse_proc_uptime("-1.0 0.0\n"), None);
        assert_eq!(process_age(100.0, 4000, 100), Some(Duration::from_secs(60)));
        assert_eq!(process_age(10.0, 5000, 100), Some(Duration::ZERO));
        assert_eq!(process_age(10.0, 100, 0), None);
    }

    fn qemu_args(exe: &str, home: &str, name: &str) -> Vec<String> {
        vec![
            exe.into(),
            "--config-net".into(),
            "-q".into(),
            "-f".into(),
            "--no-map-gw".into(),
            "--".into(),
            "/bin/sh".into(),
            "netns.sh".into(),
            "/usr/bin/qemu-system-x86_64".into(),
            "-name".into(),
            name.into(),
            "-pidfile".into(),
            format!("{home}/vmm/qemu/{name}/qemu.pid"),
        ]
    }

    #[test]
    fn pasta_exe_matches_only_pasta_binaries() {
        assert!(is_pasta_exe("/usr/bin/pasta"));
        assert!(is_pasta_exe("pasta"));
        assert!(is_pasta_exe("/usr/bin/pasta.avx2"));
        assert!(!is_pasta_exe("/usr/bin/pasta."));
        assert!(!is_pasta_exe("/usr/bin/pastad"));
        assert!(!is_pasta_exe("/usr/bin/mypasta"));
        assert!(!is_pasta_exe("/usr/bin/sleep"));
    }

    #[test]
    fn qemu_pasta_cmdline_matches_only_cua_owner_markers() {
        let owned = qemu_args("/usr/bin/pasta.avx2", "/home/u/.cua", "cua-pool-abc");
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        assert_eq!(
            parse_qemu_pasta_cmdline(&refs),
            Some(QemuPastaOwner {
                name: "cua-pool-abc".into(),
                root: PathBuf::from("/home/u/.cua/vmm/qemu"),
                recorder_dir: None,
            })
        );

        // Paths with spaces stay intact in NUL-delimited argv.
        let spaced = qemu_args("/usr/bin/pasta", "/home/u/my home", "vm1");
        let spaced_refs: Vec<&str> = spaced.iter().map(String::as_str).collect();
        assert_eq!(
            parse_qemu_pasta_cmdline(&spaced_refs).unwrap().root,
            PathBuf::from("/home/u/my home/vmm/qemu")
        );

        // Golden recorder layout.
        let rec = [
            "/usr/bin/pasta",
            "--config-net",
            "--no-map-gw",
            "--",
            "/bin/sh",
            "netns.sh",
            "/usr/bin/qemu-system-x86_64",
            "-name",
            "golden-boot",
            "-pidfile",
            "/h/vmm/qemu/_golden/.rec-1/qemu.pid",
        ];
        assert_eq!(
            parse_qemu_pasta_cmdline(&rec).unwrap().recorder_dir,
            Some(PathBuf::from("/h/vmm/qemu/_golden/.rec-1"))
        );

        // Another tool's pasta helper is rejected.
        let other = [
            "/usr/bin/pasta",
            "--config-net",
            "--",
            "/bin/sh",
            "-c",
            "sleep 60",
        ];
        assert_eq!(parse_qemu_pasta_cmdline(&other), None);

        // Mismatched -name vs pidfile directory is rejected.
        let mismatch = [
            "/usr/bin/pasta",
            "--config-net",
            "--no-map-gw",
            "--",
            "/bin/sh",
            "netns.sh",
            "/usr/bin/qemu-system-x86_64",
            "-name",
            "other",
            "-pidfile",
            "/h/vmm/qemu/vm1/qemu.pid",
        ];
        assert_eq!(parse_qemu_pasta_cmdline(&mismatch), None);

        // Non-Cua pidfile layout is rejected.
        let foreign = [
            "/usr/bin/pasta",
            "--config-net",
            "--no-map-gw",
            "--",
            "/bin/sh",
            "netns.sh",
            "/usr/bin/qemu-system-x86_64",
            "-name",
            "vm1",
            "-pidfile",
            "/var/run/vm1/qemu.pid",
        ];
        assert_eq!(parse_qemu_pasta_cmdline(&foreign), None);

        // Relative pidfile path is rejected.
        let relative = [
            "/usr/bin/pasta",
            "--config-net",
            "--no-map-gw",
            "--",
            "/bin/sh",
            "netns.sh",
            "/usr/bin/qemu-system-x86_64",
            "-name",
            "vm1",
            "-pidfile",
            "vmm/qemu/vm1/qemu.pid",
        ];
        assert_eq!(parse_qemu_pasta_cmdline(&relative), None);
    }

    #[test]
    fn matches_target_handles_claimed_pool_members_and_legacy_records() {
        let root = Path::new("/h/vmm/qemu");
        let pool_cmd = qemu_args("/usr/bin/pasta", "/h", "cua-pool-123");
        let pool_refs: Vec<&str> = pool_cmd.iter().map(String::as_str).collect();
        let claimed = Target::Qemu {
            root,
            pidfile: Path::new("/h/vmm/qemu/my-space/qemu.pid"),
        };
        // With verified start time, a claimed pool member matches strictly.
        assert_eq!(
            matches_target_info(&pool_refs, true, false, claimed, None),
            MatchKind::Exact
        );
        // Without start time (legacy state), it matches only once childless.
        assert_eq!(
            matches_target_info(&pool_refs, false, false, claimed, None),
            MatchKind::NoMatch
        );
        assert_eq!(
            matches_target_info(&pool_refs, false, true, claimed, None),
            MatchKind::ChildlessOnly
        );
        // Another home's pool member never matches.
        let other_home = Target::Qemu {
            root: Path::new("/other/vmm/qemu"),
            pidfile: Path::new("/other/vmm/qemu/my-space/qemu.pid"),
        };
        assert_eq!(
            matches_target_info(&pool_refs, true, true, other_home, None),
            MatchKind::NoMatch
        );

        // share_ram helper directory matches by exact pidfile.
        let share = [
            "/usr/bin/pasta",
            "--config-net",
            "--no-map-gw",
            "--",
            "/bin/sh",
            "netns.sh",
            "/usr/bin/qemu-system-x86_64",
            "-name",
            "ck1",
            "-pidfile",
            "/h/vmm/qemu/ck1/.share/qemu.pid",
        ];
        assert_eq!(
            matches_target_info(
                &share,
                false,
                false,
                Target::Qemu {
                    root,
                    pidfile: Path::new("/h/vmm/qemu/ck1/.share/qemu.pid"),
                },
                None,
            ),
            MatchKind::Exact
        );
    }

    #[test]
    fn microvm_target_binds_to_instance_dir_and_claimed_siblings() {
        let mvm_cmd = |script: &str| {
            vec![
                "/usr/bin/pasta".to_string(),
                "--config-net".to_string(),
                "--no-map-gw".to_string(),
                "--".to_string(),
                "/bin/sh".to_string(),
                script.to_string(),
            ]
        };
        let dir = Path::new("/h/microvm/instances/vm1");
        let target = Target::MicroVm { dir };

        // Exact absolute `<dir>/net.sh` matches strictly even without start time.
        let exact = mvm_cmd("/h/microvm/instances/vm1/net.sh");
        let exact_refs: Vec<&str> = exact.iter().map(String::as_str).collect();
        assert_eq!(
            matches_target_info(&exact_refs, false, false, target, None),
            MatchKind::Exact
        );

        // Canonicalized symlink path matches the same instance directory.
        let canon = Path::new("/var/h/microvm/instances/vm1");
        let via_canon = mvm_cmd("/var/h/microvm/instances/vm1/net.sh");
        let via_canon_refs: Vec<&str> = via_canon.iter().map(String::as_str).collect();
        assert_eq!(
            matches_target_info(&via_canon_refs, false, false, target, Some(canon)),
            MatchKind::Exact
        );

        // Another VM's directory, another home, `..` traversal, and non-`net.sh` are rejected.
        for bad in [
            "/h/microvm/instances/vm2/net.sh",
            "/other/microvm/instances/vm1/net.sh",
            "/h/microvm/instances/vm2/../vm1/net.sh",
            "vm1/net.sh",
            "/h/microvm/instances/vm1/other.sh",
            // `sb-1` is not an 8-hex standby name.
            "/h/microvm/instances/sb-1/net.sh",
        ] {
            let cmd = mvm_cmd(bad);
            let refs: Vec<&str> = cmd.iter().map(String::as_str).collect();
            assert_eq!(
                matches_target_info(&refs, true, true, target, None),
                MatchKind::NoMatch,
                "expected rejection for {bad}"
            );
        }

        // Claimed pool member and 8-hex standby siblings match with start time,
        // or childless-only without one; another home's pool member never matches.
        for sibling in [
            "/h/microvm/instances/cua-pool-abc/net.sh",
            "/h/microvm/instances/sb-0123abcd/net.sh",
        ] {
            let cmd = mvm_cmd(sibling);
            let refs: Vec<&str> = cmd.iter().map(String::as_str).collect();
            assert_eq!(
                matches_target_info(&refs, true, false, target, None),
                MatchKind::Exact
            );
            assert_eq!(
                matches_target_info(&refs, false, false, target, None),
                MatchKind::NoMatch
            );
            assert_eq!(
                matches_target_info(&refs, false, true, target, None),
                MatchKind::ChildlessOnly
            );
        }
        let other_pool = mvm_cmd("/other/microvm/instances/cua-pool-abc/net.sh");
        let other_pool_refs: Vec<&str> = other_pool.iter().map(String::as_str).collect();
        assert_eq!(
            matches_target_info(&other_pool_refs, true, true, target, None),
            MatchKind::NoMatch
        );

        // Legacy relative `net.sh` matches with start time, or childless-only without.
        let legacy = mvm_cmd("net.sh");
        let legacy_refs: Vec<&str> = legacy.iter().map(String::as_str).collect();
        assert_eq!(
            matches_target_info(&legacy_refs, true, false, target, None),
            MatchKind::Exact
        );
        assert_eq!(
            matches_target_info(&legacy_refs, false, false, target, None),
            MatchKind::NoMatch
        );
        assert_eq!(
            matches_target_info(&legacy_refs, false, true, target, None),
            MatchKind::ChildlessOnly
        );

        // QEMU pasta cmdline never matches MicroVm target.
        let qemu_cmd = qemu_args("/usr/bin/pasta", "/h", "cua-pool-123");
        let qemu_refs: Vec<&str> = qemu_cmd.iter().map(String::as_str).collect();
        assert_eq!(
            matches_target_info(&qemu_refs, true, true, target, None),
            MatchKind::NoMatch
        );
    }

    #[test]
    fn orphan_candidate_requires_ppid_1_same_uid_no_children_and_grace() {
        let cmd = qemu_args("/usr/bin/pasta", "/h", "cua-pool-99");
        let refs: Vec<&str> = cmd.iter().map(String::as_str).collect();
        let stat = ProcStat {
            state: b'S',
            ppid: 1,
            starttime: 500,
        };
        let grace = Duration::from_secs(30);
        let ok = is_orphan_candidate(4000, stat, 1000, 1000, &refs, true, grace, grace);
        assert!(ok.is_some());
        assert_eq!(ok.unwrap().home(), PathBuf::from("/h"));
        // Invalid PID, zombie, non-init parent, other UID, live child, or too young.
        assert!(is_orphan_candidate(1, stat, 1000, 1000, &refs, true, grace, grace).is_none());
        let zombie = ProcStat {
            state: b'Z',
            ..stat
        };
        assert!(is_orphan_candidate(4000, zombie, 1000, 1000, &refs, true, grace, grace).is_none());
        let child_of_other = ProcStat { ppid: 42, ..stat };
        assert!(
            is_orphan_candidate(4000, child_of_other, 1000, 1000, &refs, true, grace, grace)
                .is_none()
        );
        assert!(is_orphan_candidate(4000, stat, 1001, 1000, &refs, true, grace, grace).is_none());
        assert!(is_orphan_candidate(4000, stat, 1000, 1000, &refs, false, grace, grace).is_none());
        assert!(
            is_orphan_candidate(
                4000,
                stat,
                1000,
                1000,
                &refs,
                true,
                Duration::from_secs(29),
                grace
            )
            .is_none()
        );
    }

    #[test]
    fn split_cmdline_trims_trailing_nuls_and_rejects_non_utf8() {
        assert_eq!(
            split_cmdline(b"/usr/bin/pasta\0--config-net\0\0"),
            Some(vec!["/usr/bin/pasta", "--config-net"])
        );
        assert_eq!(
            split_cmdline(b"/usr/bin/pasta\0\xff\xfe\0--config-net\0"),
            None
        );
        assert!(is_shell_exe("/bin/sh"));
        assert!(is_shell_exe("/usr/bin/dash"));
        assert!(is_shell_exe("/bin/bash"));
        assert!(!is_shell_exe("/usr/bin/pasta"));
        assert!(!is_shell_exe("/bin/sleep"));
    }

    #[tokio::test]
    async fn shell_exec_wait_handles_recorded_starttime_expiry_and_recycling() {
        let shell = |starttime| ShellProbe::Alive {
            starttime,
            is_shell: true,
            is_pasta: false,
        };
        let pasta = |starttime| ShellProbe::Alive {
            starttime,
            is_shell: false,
            is_pasta: true,
        };
        let other = |starttime| ShellProbe::Alive {
            starttime,
            is_shell: false,
            is_pasta: false,
        };
        let run = |expected: Option<u64>, seq: Vec<ShellProbe>, max_polls: usize| async move {
            let mut iter = seq.into_iter();
            let last = iter.clone().last().unwrap_or(ShellProbe::Gone);
            let mut sleeps = 0usize;
            let res = wait_for_shell_exec_with(
                expected,
                max_polls,
                || iter.next().unwrap_or(last),
                || {
                    sleeps += 1;
                    std::future::ready(())
                },
            )
            .await;
            (res, sleeps)
        };

        // Even with a recorded starttime, wait while `/bin/sh` execs into `pasta`.
        assert_eq!(
            run(Some(555), vec![shell(555), shell(555), pasta(555)], 5).await,
            (ShellExec::Ready, 2)
        );
        // Window expires while still a shell (recorded or unrecorded) -> StillShell (not Gone).
        assert_eq!(
            run(Some(555), vec![shell(555)], 4).await,
            (ShellExec::StillShell, 3)
        );
        assert_eq!(
            run(None, vec![shell(555)], 4).await,
            (ShellExec::StillShell, 3)
        );
        // Start time changes -> Gone immediately (PID recycled to another shell or process).
        assert_eq!(
            run(Some(555), vec![shell(999)], 5).await,
            (ShellExec::Gone, 0)
        );
        assert_eq!(
            run(None, vec![shell(555), shell(999)], 5).await,
            (ShellExec::Gone, 1)
        );
        // Process exits, execs an unrelated binary, or becomes unreadable.
        assert_eq!(
            run(Some(555), vec![shell(555), ShellProbe::Gone], 5).await,
            (ShellExec::Gone, 1)
        );
        assert_eq!(
            run(Some(555), vec![other(555)], 5).await,
            (ShellExec::Gone, 0)
        );
        assert_eq!(
            run(Some(555), vec![shell(555), ShellProbe::Unknown], 5).await,
            (ShellExec::Unknown, 1)
        );
    }

    #[tokio::test]
    async fn stop_process_pins_observed_starttime_across_signals() {
        use std::cell::RefCell;
        use std::rc::Rc;

        // Async: starts with `None`, observes `starttime = 42`, pins `Some(42)` for
        // child teardown and grace/TERM waits, and never sends `KILL` when PID
        // recycles to `99` after `TERM`.
        let seen_children = Rc::new(RefCell::new(Vec::new()));
        let seen_waits = Rc::new(RefCell::new(Vec::new()));
        let signals = Rc::new(RefCell::new(Vec::new()));
        let wait_step = Rc::new(RefCell::new(0usize));
        let gone = stop_process_with(
            None,
            |st| {
                assert_eq!(st, None);
                Inspect::Ours {
                    kind: MatchKind::Exact,
                    starttime: 42,
                }
            },
            {
                let seen_children = seen_children.clone();
                move |parent_st| {
                    seen_children.borrow_mut().push(parent_st);
                    std::future::ready(())
                }
            },
            {
                let seen_waits = seen_waits.clone();
                let wait_step = wait_step.clone();
                move |st, _, _| {
                    seen_waits.borrow_mut().push(st);
                    let mut step = wait_step.borrow_mut();
                    *step += 1;
                    let out = if *step == 1 {
                        // Still alive with matching starttime after grace.
                        Inspect::Ours {
                            kind: MatchKind::Exact,
                            starttime: 42,
                        }
                    } else {
                        // PID recycled to starttime 99 after TERM -> mismatch -> Gone.
                        if st == Some(42) {
                            Inspect::Gone
                        } else {
                            Inspect::Ours {
                                kind: MatchKind::Exact,
                                starttime: 99,
                            }
                        }
                    };
                    std::future::ready(out)
                }
            },
            {
                let signals = signals.clone();
                move |starttime, sig| signals.borrow_mut().push((starttime, sig))
            },
        )
        .await;
        assert!(gone);
        assert_eq!(*seen_children.borrow(), vec![42]);
        assert_eq!(*seen_waits.borrow(), vec![Some(42), Some(42)]);
        assert_eq!(*signals.borrow(), vec![(42, Signal::Term)]);

        // Sync: when the same starttime (42) survives TERM, escalate to KILL with
        // pinned `Some(42)` on the final wait as well.
        let mut sync_children = Vec::new();
        let mut sync_waits = Vec::new();
        let mut sync_signals = Vec::new();
        let mut sync_step = 0usize;
        let sync_gone = stop_process_sync_with(
            None,
            |_| Inspect::Ours {
                kind: MatchKind::ChildlessOnly,
                starttime: 77,
            },
            |parent_st| sync_children.push(parent_st),
            |st, _, _| {
                sync_waits.push(st);
                sync_step += 1;
                if sync_step <= 2 {
                    Inspect::Ours {
                        kind: MatchKind::ChildlessOnly,
                        starttime: 77,
                    }
                } else {
                    Inspect::Gone
                }
            },
            |starttime, sig| sync_signals.push((starttime, sig)),
        );
        assert!(sync_gone);
        assert!(sync_children.is_empty());
        assert_eq!(sync_waits, vec![Some(77), Some(77), Some(77)]);
        assert_eq!(sync_signals, vec![(77, Signal::Term), (77, Signal::Kill)]);

        // `Inspect::Unknown` fails closed: returns `false` without signalling.
        let mut unknown_signals = Vec::new();
        assert!(!stop_process_sync_with(
            None,
            |_| Inspect::Unknown,
            |_| panic!("must not stop children on Unknown"),
            |_, _, _| panic!("must not wait on Unknown"),
            |_, sig| unknown_signals.push(sig),
        ));
        assert!(unknown_signals.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn stop_launched_qemu_preserves_pidfile_when_wrapper_stays_shell() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("vmm/qemu");
        let dir = root.join("vm1");
        std::fs::create_dir_all(&dir).unwrap();
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 30; true"])
            .spawn()
            .unwrap();
        let pid = child.id();
        let starttime = record_pid(&dir, pid);
        let gone = stop_launched_qemu(pid, starttime, &root, &dir, "qemu:vm1", true).await;
        assert!(!gone);
        assert_eq!(read_pid(&dir), Some((pid, starttime)));
        assert!(child.try_wait().unwrap().is_none());
        child.kill().unwrap();
        child.wait().unwrap();
    }
}
