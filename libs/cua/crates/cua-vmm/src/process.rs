//! Which process a recorded pid is.
//!
//! A pid alone names nothing for long: once its process ends, the host gives
//! the number to any other program. A state file outlives its VM's process (a
//! crash, a reboot), so a pid read back from one is only ever used through a
//! [`ProcId`]: the pid and when its process started, which no two processes
//! of a host share. Whatever cannot be told to be the recorded process is
//! never signalled.
//!
//! A state file an older cua wrote holds a bare pid. [`find`] accepts it only
//! when the caller recognizes the process by its command line, and takes its
//! identity then.

use serde::{Deserialize, Serialize};

/// A process of this host, whatever became of its pid since.
///
/// The start time survives `exec`, so an identity taken from the shell that
/// becomes the VM's process stays valid. The executable is not part of it: an
/// upgrade replaces the file of a running VM.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcId {
    pub pid: u32,
    /// When it started, as the OS counts: clock ticks since the boot (Linux),
    /// microseconds since 1970 (macOS), 100 ns since 1601 (Windows).
    pub start: u64,
    /// Linux: the boot [`Self::start`] counts from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot: Option<String>,
}

/// What became of a recorded process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Liveness {
    Running,
    /// It ended, or its pid is another process's now.
    Gone,
    /// The OS did not say.
    Unverified,
}

/// What a process is told: to end ([`Self::Term`] and [`Self::Kill`] are the
/// same on Windows, which only has the second), or to read its rules again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    Term,
    Kill,
    /// No such thing on Windows, where it would end the process.
    #[cfg(unix)]
    Hup,
}

/// The process a state file names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Found {
    /// Running, and the recorded one.
    Ours(ProcId),
    /// None, or its pid is another process's now.
    Gone,
    /// Pid `.0` runs, but the OS did not say what it is.
    Unverified(u32),
}

impl Found {
    pub fn running(&self) -> bool {
        matches!(self, Found::Ours(_))
    }
}

/// What holds a pid now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Holder {
    /// A process that started then.
    Started(u64),
    /// None, a zombie, or a process of another user.
    Nobody,
    Unknown,
}

impl ProcId {
    /// The identity of running process `pid`; `None` when there is none (or
    /// the OS does not say). Pids 0 and 1 are nobody's to signal.
    pub fn of(pid: u32) -> Option<Self> {
        match holder(pid) {
            Holder::Started(start) => Some(Self {
                pid,
                start,
                boot: boot_id()?,
            }),
            Holder::Nobody | Holder::Unknown => None,
        }
    }

    /// Process `pid` if it is the one that started at `start`.
    pub fn at(pid: u32, start: u64) -> Option<Self> {
        Self::of(pid).filter(|p| p.start == start)
    }

    /// Whether the process still runs.
    pub fn liveness(&self) -> Liveness {
        match boot_id() {
            None => return Liveness::Unverified,
            Some(now) if now != self.boot => return Liveness::Gone,
            Some(_) => {}
        }
        match holder(self.pid) {
            Holder::Started(start) if start == self.start => Liveness::Running,
            Holder::Started(_) | Holder::Nobody => Liveness::Gone,
            Holder::Unknown => Liveness::Unverified,
        }
    }

    pub fn running(&self) -> bool {
        self.liveness() == Liveness::Running
    }

    /// Signals this process, and never another one its pid may name by now.
    /// On Windows it ends, with the processes it started. Returns whether the
    /// signal was sent.
    pub fn signal(&self, signal: Signal) -> bool {
        if !crate::pasta::is_valid_pid(self.pid) {
            return false;
        }
        imp::signal(self, signal)
    }
}

/// The process of a state file that holds `pid` and, unless an older cua
/// wrote it, `id`. `ours` tells whether a bare pid's process is the one meant
/// (`None`: it cannot be told).
pub fn find(
    pid: Option<u32>,
    id: Option<&ProcId>,
    ours: impl FnOnce(u32) -> Option<bool>,
) -> Found {
    let Some(pid) = pid else {
        return Found::Gone;
    };
    let as_found = |id: ProcId| match id.liveness() {
        Liveness::Running => Found::Ours(id),
        Liveness::Gone => Found::Gone,
        Liveness::Unverified => Found::Unverified(pid),
    };
    if let Some(id) = id.filter(|id| id.pid == pid) {
        return as_found(id.clone());
    }
    let Some(id) = ProcId::of(pid) else {
        return match holder(pid) {
            Holder::Nobody => Found::Gone,
            Holder::Started(_) | Holder::Unknown => Found::Unverified(pid),
        };
    };
    match ours(pid) {
        Some(false) => Found::Gone,
        // Checked last: what `ours` saw was this process.
        Some(true) => as_found(id),
        None => match as_found(id) {
            Found::Ours(_) => Found::Unverified(pid),
            other => other,
        },
    }
}

/// The identity of process `pid`, which the caller just started: `None` when
/// it has already ended. An OS too busy to say (no free file descriptor) is
/// asked again for up to two seconds, as a process without an identity could
/// not be ended later.
pub async fn started(pid: u32) -> crate::Result<Option<ProcId>> {
    for _ in 0..40 {
        if let Some(id) = ProcId::of(pid) {
            return Ok(Some(id));
        }
        if holder(pid) == Holder::Nobody {
            return Ok(None);
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    Err(crate::VmmError::other(format!(
        "the system does not say what process {pid}, which was just started, is"
    )))
}

/// Why nothing is done to a VM whose recorded pid may or may not be its own.
pub fn unverified(name: &str, pid: u32) -> crate::VmmError {
    crate::VmmError::other(format!(
        "cannot tell whether process {pid} is still the VM of '{name}', so it was left alone; \
         try again, or end that process yourself if it is"
    ))
}

/// The arguments of process `pid`, its program first; `None` when they cannot
/// be read.
pub fn argv(pid: u32) -> Option<Vec<String>> {
    crate::pasta::is_valid_pid(pid)
        .then(|| imp::argv(pid))
        .flatten()
        .filter(|a| !a.is_empty())
}

/// Whether the program in `argv` (or the script an interpreter runs) has a
/// file name that starts with `name`.
pub fn runs(argv: &[String], name: &str) -> bool {
    argv.iter().take(2).any(|a| {
        std::path::Path::new(a)
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with(name))
    })
}

fn holder(pid: u32) -> Holder {
    if !crate::pasta::is_valid_pid(pid) {
        return Holder::Nobody;
    }
    imp::holder(pid)
}

/// The current boot, where start times count from it (`Some(None)`
/// elsewhere); `None` when it cannot be read.
fn boot_id() -> Option<Option<String>> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(Some)
    }
    #[cfg(not(target_os = "linux"))]
    Some(None)
}

#[cfg(unix)]
impl Signal {
    fn number(self) -> libc::c_int {
        match self {
            Signal::Term => libc::SIGTERM,
            Signal::Kill => libc::SIGKILL,
            Signal::Hup => libc::SIGHUP,
        }
    }
}

/// `kill(2)` right after a check: a few microseconds in which the process
/// would have to end and its pid be given out again.
#[cfg(unix)]
fn checked_kill(id: &ProcId, signal: Signal) -> bool {
    let Ok(pid) = libc::pid_t::try_from(id.pid) else {
        return false;
    };
    // SAFETY: kill(2) touches no memory; `running` holds only for a pid > 1.
    id.running() && unsafe { libc::kill(pid, signal.number()) } == 0
}

#[cfg(target_os = "linux")]
mod imp {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    use super::{Holder, ProcId, Signal, checked_kill};
    use crate::pasta::{is_live_state, parse_proc_stat};

    pub fn holder(pid: u32) -> Holder {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(s) => match parse_proc_stat(&s) {
                Some(s) if is_live_state(s.state) => Holder::Started(s.starttime),
                Some(_) => Holder::Nobody,
                None => Holder::Unknown,
            },
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                ) || e.raw_os_error() == Some(libc::ESRCH) =>
            {
                Holder::Nobody
            }
            Err(_) => Holder::Unknown,
        }
    }

    pub fn argv(pid: u32) -> Option<Vec<String>> {
        let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let raw = raw.strip_suffix(&[0]).unwrap_or(&raw);
        Some(
            raw.split(|b| *b == 0)
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect(),
        )
    }

    /// Through a pidfd, which stays with the process that is checked.
    pub fn signal(id: &ProcId, signal: Signal) -> bool {
        // SAFETY: pidfd_open(2) takes a pid and flags and touches no memory.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, id.pid as libc::pid_t, 0) };
        if fd < 0 {
            return match std::io::Error::last_os_error().raw_os_error() {
                // Before Linux 5.3, or a sandbox that does not know it.
                Some(libc::ENOSYS | libc::EPERM) => checked_kill(id, signal),
                _ => false,
            };
        }
        // SAFETY: a new descriptor nobody else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) };
        if !id.running() {
            return false;
        }
        // SAFETY: pidfd_send_signal(2) with no siginfo touches no memory.
        let sent = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd.as_raw_fd(),
                signal.number(),
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        sent == 0
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::{Holder, ProcId, Signal, checked_kill};

    pub fn holder(pid: u32) -> Holder {
        // SAFETY: a zeroed out-struct of the size the call is told.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let n = unsafe {
            libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        };
        if n == size {
            return if info.pbi_status == libc::SZOMB {
                Holder::Nobody
            } else {
                Holder::Started(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
            };
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ESRCH | libc::EPERM) => Holder::Nobody,
            _ => Holder::Unknown,
        }
    }

    /// `KERN_PROCARGS2`: the argument count, the executable's path, padding
    /// NULs, then the arguments (and the environment).
    pub fn argv(pid: u32) -> Option<Vec<String>> {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
        let mut len = 0usize;
        // SAFETY: with no buffer the call only writes the size to `len`.
        let sized = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                std::ptr::null_mut(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if sized != 0 {
            return None;
        }
        let mut buf = vec![0u8; len];
        // SAFETY: the buffer is as large as `len` says.
        let read = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if read != 0 {
            return None;
        }
        buf.truncate(len);
        parse_procargs(&buf)
    }

    pub(super) fn parse_procargs(buf: &[u8]) -> Option<Vec<String>> {
        let (count, rest) = buf.split_first_chunk::<4>()?;
        let count = usize::try_from(i32::from_ne_bytes(*count)).ok()?;
        let after_path = &rest[rest.iter().position(|b| *b == 0)?..];
        let args = &after_path[after_path.iter().position(|b| *b != 0)?..];
        let args: Vec<String> = args
            .split(|b| *b == 0)
            .take(count)
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        (args.len() == count).then_some(args)
    }

    pub fn signal(id: &ProcId, signal: Signal) -> bool {
        checked_kill(id, signal)
    }
}

#[cfg(windows)]
mod imp {
    use windows_sys::Wdk::System::Threading::{
        NtQueryInformationProcess, ProcessBasicInformation, ProcessCommandLineInformation,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, FILETIME, GetLastError, HANDLE,
        INVALID_HANDLE_VALUE, LocalFree, UNICODE_STRING, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime;
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_BASIC_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::Shell::CommandLineToArgvW;

    use super::{Holder, ProcId, Signal};

    /// A handle, closed when dropped. While one to a process is open, its pid
    /// is given to no other process.
    struct Owned(HANDLE);

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: an open handle this value owns, closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    fn open(pid: u32, access: u32) -> Result<Owned, u32> {
        // SAFETY: takes a pid and returns a handle or null.
        let h = unsafe { OpenProcess(access, 0, pid) };
        if h.is_null() {
            // SAFETY: reads this thread's last error, set by OpenProcess.
            return Err(unsafe { GetLastError() });
        }
        Ok(Owned(h))
    }

    fn ticks(t: FILETIME) -> u64 {
        u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime)
    }

    /// When the process of `h` started. `h` needs the query right.
    fn started(h: &Owned) -> Option<u64> {
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        // SAFETY: an open process handle and four live out-structs.
        let ok = unsafe { GetProcessTimes(h.0, &mut created, &mut exited, &mut kernel, &mut user) };
        (ok != 0).then(|| ticks(created))
    }

    /// The pid of the process that started the one of `h`, which needs the
    /// query right.
    fn parent_of(h: &Owned) -> Option<usize> {
        let mut info = PROCESS_BASIC_INFORMATION::default();
        let mut used = 0u32;
        // SAFETY: an open handle, and a live out-struct of the size the call
        // is told.
        let status = unsafe {
            NtQueryInformationProcess(
                h.0,
                ProcessBasicInformation,
                (&raw mut info).cast(),
                std::mem::size_of::<PROCESS_BASIC_INFORMATION>() as u32,
                &mut used,
            )
        };
        (status >= 0).then_some(info.InheritedFromUniqueProcessId)
    }

    fn look(h: &Owned) -> Holder {
        // SAFETY: an open handle with the synchronize right; does not wait.
        match unsafe { WaitForSingleObject(h.0, 0) } {
            WAIT_OBJECT_0 => Holder::Nobody,
            WAIT_TIMEOUT => started(h).map_or(Holder::Unknown, Holder::Started),
            _ => Holder::Unknown,
        }
    }

    pub fn holder(pid: u32) -> Holder {
        match open(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE) {
            Ok(h) => look(&h),
            // Of the system or of another user.
            Err(ERROR_INVALID_PARAMETER | ERROR_ACCESS_DENIED) => Holder::Nobody,
            Err(_) => Holder::Unknown,
        }
    }

    pub fn argv(pid: u32) -> Option<Vec<String>> {
        let h = open(pid, PROCESS_QUERY_LIMITED_INFORMATION).ok()?;
        // A UNICODE_STRING and the text it points to: at most 64 KiB. `u64`
        // aligns the struct.
        let mut buf = vec![0u64; (std::mem::size_of::<UNICODE_STRING>() + (1 << 16)) / 8 + 1];
        let mut used = 0u32;
        // SAFETY: an open handle, and a buffer of the size the call is told.
        let status = unsafe {
            NtQueryInformationProcess(
                h.0,
                ProcessCommandLineInformation,
                buf.as_mut_ptr().cast(),
                std::mem::size_of_val(buf.as_slice()) as u32,
                &mut used,
            )
        };
        if status < 0 {
            return None;
        }
        // SAFETY: on success the buffer starts with a UNICODE_STRING whose
        // text (`Length` bytes) is inside the buffer.
        let mut line = unsafe {
            let s = &*buf.as_ptr().cast::<UNICODE_STRING>();
            if s.Buffer.is_null() || s.Length == 0 {
                return None;
            }
            std::slice::from_raw_parts(s.Buffer, usize::from(s.Length) / 2).to_vec()
        };
        line.push(0);
        let mut count = 0i32;
        // SAFETY: a NUL-terminated string and a live out-integer; the result
        // is `count` NUL-terminated strings in one LocalAlloc block.
        unsafe {
            let args = CommandLineToArgvW(line.as_ptr(), &mut count);
            if args.is_null() {
                return None;
            }
            let out = (0..usize::try_from(count).unwrap_or(0))
                .map(|i| {
                    let p = *args.add(i);
                    let len = (0..).take_while(|n| *p.add(*n) != 0).count();
                    String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
                })
                .collect();
            LocalFree(args.cast());
            Some(out)
        }
    }

    /// Ends the process and those it started (a launcher shim's QEMU), each
    /// through a handle that was checked: `taskkill /T` looks pids up again.
    pub fn signal(id: &ProcId, _: Signal) -> bool {
        const ACCESS: u32 =
            PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
        let Ok(top) = open(id.pid, ACCESS) else {
            return false;
        };
        if look(&top) != Holder::Started(id.start) {
            return false;
        }
        let mut tree = vec![(id.pid, id.start, top)];
        let (now, all) = processes();
        let mut next = 0;
        while next < tree.len() {
            let (parent, since) = (tree[next].0, tree[next].1);
            for (pid, _) in all.iter().filter(|(_, by)| *by == parent) {
                if tree.iter().any(|(p, _, _)| p == pid) {
                    continue;
                }
                let Ok(h) = open(*pid, ACCESS) else { continue };
                // The pid may have passed to another process since the list was
                // made, so the parent is read again through the handle. The
                // parent's own handle is open in `tree`, so its pid is still
                // its own. One older than its parent is of an earlier process
                // with the parent's pid; one newer than the list is not from it.
                if let Holder::Started(at) = look(&h)
                    && (since..=now).contains(&at)
                    && parent_of(&h) == Some(parent as usize)
                {
                    tree.push((*pid, at, h));
                }
            }
            next += 1;
        }
        let mut ended = false;
        for (i, (_, _, h)) in tree.iter().enumerate() {
            // SAFETY: an open handle with the terminate right.
            let ok = unsafe { TerminateProcess(h.0, 1) } != 0;
            if i == 0 {
                ended = ok;
            }
        }
        ended
    }

    /// Every process and the pid of its parent, and a time by which all of
    /// them had started.
    fn processes() -> (u64, Vec<(u32, u32)>) {
        let mut now = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut out = Vec::new();
        // SAFETY: returns a snapshot handle or INVALID_HANDLE_VALUE.
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snap == INVALID_HANDLE_VALUE {
            return (ticks(now), out);
        }
        let snap = Owned(snap);
        // Read after the snapshot: a process started just before it counts.
        // The plain clock lags by up to a tick (16 ms) and could leave it out.
        // SAFETY: a live out-struct.
        unsafe { GetSystemTimePreciseAsFileTime(&mut now) };
        // SAFETY: a zeroed out-struct that says its size.
        let mut e: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        // SAFETY: an open snapshot and a live out-struct, for both calls.
        let mut more = unsafe { Process32FirstW(snap.0, &mut e) };
        while more != 0 {
            out.push((e.th32ProcessID, e.th32ParentProcessID));
            more = unsafe { Process32NextW(snap.0, &mut e) };
        }
        (ticks(now), out)
    }
}

/// No way to look a process up: nothing is ever running, or signalled.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod imp {
    use super::{Holder, ProcId, Signal};

    pub fn holder(_: u32) -> Holder {
        Holder::Unknown
    }

    pub fn argv(_: u32) -> Option<Vec<String>> {
        None
    }

    pub fn signal(_: &ProcId, _: Signal) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A process that waits, ended (and reaped) when dropped.
    struct Waiting(std::process::Child);

    impl Waiting {
        fn new() -> Self {
            #[cfg(windows)]
            let child = crate::host::no_window(&mut std::process::Command::new("ping"))
                .args(["-n", "60", "127.0.0.1"])
                .stdout(std::process::Stdio::null())
                .spawn();
            #[cfg(not(windows))]
            let child = std::process::Command::new("sleep").arg("60").spawn();
            Self(child.unwrap())
        }

        fn alive(&mut self) -> bool {
            self.0.try_wait().unwrap().is_none()
        }
    }

    impl Drop for Waiting {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn an_identity_ends_with_its_process() {
        let mut p = Waiting::new();
        let id = ProcId::of(p.0.id()).unwrap();
        assert_eq!(ProcId::of(p.0.id()).as_ref(), Some(&id));
        assert!(id.running());
        assert!(id.signal(Signal::Kill));
        assert!(!p.0.wait().unwrap().success());
        assert_eq!(id.liveness(), Liveness::Gone);
        assert!(!id.signal(Signal::Kill));
    }

    /// A reused pid: the number runs, but not the recorded process.
    #[test]
    fn a_reused_pid_is_neither_running_nor_signalled() {
        let mut p = Waiting::new();
        let mut id = ProcId::of(p.0.id()).unwrap();
        id.start -= 1;
        assert_eq!(id.liveness(), Liveness::Gone);
        assert!(!id.signal(Signal::Term) && !id.signal(Signal::Kill));
        assert_eq!(ProcId::at(id.pid, id.start), None);
        assert_eq!(find(Some(id.pid), Some(&id), |_| Some(true)), Found::Gone);
        assert!(p.alive());
    }

    /// After a reboot, a pid and a start time counted from it can both come
    /// back.
    #[test]
    fn a_process_of_an_earlier_boot_is_gone() {
        let mut p = Waiting::new();
        let mut id = ProcId::of(p.0.id()).unwrap();
        assert_eq!(id.boot.is_some(), cfg!(target_os = "linux"));
        id.boot = Some("an-earlier-boot".into());
        assert_eq!(id.liveness(), Liveness::Gone);
        assert!(!id.signal(Signal::Kill));
        assert!(p.alive());
    }

    #[test]
    fn a_bare_pid_counts_only_when_recognized() {
        let p = Waiting::new();
        let pid = p.0.id();
        let id = ProcId::of(pid).unwrap();
        assert_eq!(find(Some(pid), None, |_| Some(true)), Found::Ours(id));
        assert_eq!(find(Some(pid), None, |_| Some(false)), Found::Gone);
        assert_eq!(find(Some(pid), None, |_| None), Found::Unverified(pid));
        assert_eq!(find(None, None, |_| Some(true)), Found::Gone);
        drop(p);
        assert_eq!(find(Some(pid), None, |_| None), Found::Gone);
    }

    #[test]
    fn system_and_invalid_pids_have_no_identity() {
        for pid in [0, 1, u32::MAX] {
            assert_eq!(ProcId::of(pid), None);
            assert_eq!(argv(pid), None);
            let id = ProcId {
                pid,
                start: 0,
                boot: boot_id().unwrap(),
            };
            assert!(!id.running() && !id.signal(Signal::Term));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_zombie_has_ended() {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let id = ProcId::of(child.id()).unwrap();
        child.kill().unwrap();
        for _ in 0..500 {
            if !id.running() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(id.liveness(), Liveness::Gone);
        child.wait().unwrap();
    }

    /// QEMU is started through a shell that becomes it.
    #[cfg(unix)]
    #[test]
    fn an_identity_and_the_arguments_follow_an_exec() {
        use std::io::{BufRead as _, Write as _};
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "echo ready; read go; exec sleep 60"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut said = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut said)
            .unwrap();
        let id = ProcId::of(child.id()).unwrap();
        assert!(!runs(&argv(id.pid).unwrap(), "sleep"));
        child.stdin.take().unwrap().write_all(b"\n").unwrap();
        let sleeps = || argv(id.pid).is_some_and(|a| a == ["sleep", "60"]);
        for _ in 0..500 {
            if sleeps() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(sleeps() && id.running());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn arguments_keep_their_boundaries() {
        let me = argv(std::process::id()).unwrap();
        assert_eq!(me, std::env::args().collect::<Vec<_>>());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn cut_off_process_arguments_are_refused() {
        let mut raw = 2i32.to_ne_bytes().to_vec();
        raw.extend(b"/bin/x\0\0\0x\0a b\0HOME=/h\0");
        assert_eq!(imp::parse_procargs(&raw).unwrap(), ["x", "a b"]);
        assert_eq!(imp::parse_procargs(&raw[..12]), None);
        assert_eq!(imp::parse_procargs(b""), None);
    }

    #[test]
    fn programs_are_recognized_by_file_name() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(runs(
            &args(&["/x/qemu-system-aarch64", "-name"]),
            "qemu-system-"
        ));
        assert!(runs(
            &args(&["/bin/sh", "/x/qemu-system-x86_64"]),
            "qemu-system-"
        ));
        assert!(!runs(
            &args(&["vim", "-R", "qemu-system-x86_64"]),
            "qemu-system-"
        ));
        assert!(!runs(&[], "qemu-system-"));
    }
}
