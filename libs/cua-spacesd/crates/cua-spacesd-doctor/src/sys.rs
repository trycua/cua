// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Read-only probes of the guest the doctor runs in: file modes, mounts,
//! processes, init system. Nothing here writes outside the doctor's own
//! scratch directory, and every read and command is size- and time-bounded.

use std::path::Path;
use std::time::Duration;

use cua_spacesd_server::services::volume::unescape_mountinfo;

/// Largest file or command output the doctor reads.
pub const MAX_READ_BYTES: usize = 1024 * 1024;

/// Most processes scanned under `/proc`.
pub const MAX_PROCESSES: usize = 4096;

/// The init system of this guest: "systemd", "supervisord", "launchd",
/// "scm" or "unknown".
pub fn detect_init() -> String {
    if cfg!(target_os = "macos") {
        return "launchd".into();
    }
    if cfg!(windows) {
        return "scm".into();
    }
    let comm = read_capped(Path::new("/proc/1/comm")).unwrap_or_default();
    let cmdline = proc_cmdline(1).unwrap_or_default();
    let init = classify_init(comm.trim(), &cmdline);
    if init != "unknown" || !PLATFORM_INITS.contains(&comm.trim()) {
        return init;
    }
    // A platform's own minimal PID 1 (Docker's --init, Modal) reaps and
    // forwards signals to the image's init, its child.
    let children: Vec<(String, String)> = pids()
        .into_iter()
        .filter(|p| *p != 1 && ppid(*p) == Some(1))
        .filter_map(|p| {
            let comm = read_capped(Path::new(&format!("/proc/{p}/comm")))?;
            Some((comm.trim().to_owned(), proc_cmdline(p).unwrap_or_default()))
        })
        .collect();
    init_under_platform(&children).unwrap_or(init)
}

/// PID 1 programs that are a platform's, not the image's: minimal inits
/// that start the image's command as their child (`docker run --init`,
/// tini, catatonit, Modal's `dumb-init` and its VM runtime's
/// `runch-agent`).
pub const PLATFORM_INITS: &[&str] = &[
    "dumb-init",
    "tini",
    "docker-init",
    "catatonit",
    "runch-agent",
];

/// The platform's PID 1 when it is one of [`PLATFORM_INITS`] (`None`
/// otherwise, and off Linux).
pub fn platform_init() -> Option<String> {
    let comm = read_capped(Path::new("/proc/1/comm"))?;
    let comm = comm.trim();
    PLATFORM_INITS.contains(&comm).then(|| comm.to_owned())
}

/// The image's init among PID 1's children (`(comm, cmdline)` each).
pub fn init_under_platform(children: &[(String, String)]) -> Option<String> {
    children
        .iter()
        .map(|(comm, cmdline)| classify_init(comm, cmdline))
        .find(|i| i != "unknown")
}

/// A process's parent pid (`/proc/<pid>/stat`, the field after the
/// parenthesised command).
pub fn ppid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// Classifies PID 1 by its `comm` and command line: the program itself
/// (or a script interpreter's script), never a word deeper in its
/// arguments (a platform init's `sh -c` script may name anything).
pub fn classify_init(comm: &str, cmdline: &str) -> String {
    let mut words = cmdline.split_whitespace();
    let exe = words.next().unwrap_or_default();
    let script = words.next().unwrap_or_default();
    let is = |name: &str| {
        [exe, script]
            .iter()
            .any(|w| w.rsplit('/').next() == Some(name))
    };
    if comm == "systemd" || exe.starts_with("/sbin/init") || is("systemd") {
        "systemd"
    } else if comm == "supervisord" || is("supervisord") {
        "supervisord"
    } else {
        "unknown"
    }
    .into()
}

/// Per-run scratch directory in the guest.
pub fn scratch_dir(nonce: &str) -> String {
    let base = std::env::temp_dir();
    base.join(format!("cua-doctor-{nonce}"))
        .to_string_lossy()
        .into_owned()
}

/// Opens a regular file (through symlinks) for reading. Anything else at the
/// path is refused: a FIFO or a device can block a read forever, and no
/// async timeout interrupts one.
pub fn open_regular(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        // Opening a FIFO waits for a writer without it; regular files
        // ignore it.
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
}

fn read_bytes(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut buf = Vec::new();
    open_regular(path)
        .ok()?
        .take(MAX_READ_BYTES as u64)
        .read_to_end(&mut buf)
        .ok()?;
    Some(buf)
}

/// Reads at most [`MAX_READ_BYTES`] of a regular file as lossy UTF-8.
pub fn read_capped(path: &Path) -> Option<String> {
    Some(String::from_utf8_lossy(&read_bytes(path)?).into_owned())
}

/// Owner, group and permission bits of a path (following symlinks).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mode {
    /// Permission bits (`0o640`).
    pub mode: u32,
    /// Owner uid.
    pub uid: u32,
    /// Group gid.
    pub gid: u32,
}

impl Mode {
    /// "0640 root:cua".
    pub fn describe(&self) -> String {
        format!(
            "{:04o} {}:{}",
            self.mode,
            user_name(self.uid).unwrap_or_else(|| self.uid.to_string()),
            group_name(self.gid).unwrap_or_else(|| self.gid.to_string())
        )
    }
}

/// Mode of `path` (following symlinks), `None` when missing.
#[cfg(unix)]
pub fn mode(path: &Path) -> Option<Mode> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::metadata(path).ok()?;
    Some(Mode {
        mode: meta.mode() & 0o7777,
        uid: meta.uid(),
        gid: meta.gid(),
    })
}

/// Mode of `path` (not available on this platform).
#[cfg(not(unix))]
pub fn mode(_path: &Path) -> Option<Mode> {
    None
}

fn lookup(file: &str, id: u32) -> Option<String> {
    let text = read_capped(Path::new(file))?;
    text.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        let _password = fields.next()?;
        let value: u32 = fields.next()?.parse().ok()?;
        (value == id).then(|| name.to_owned())
    })
}

fn lookup_id(file: &str, name: &str) -> Option<u32> {
    let text = read_capped(Path::new(file))?;
    text.lines().find_map(|line| {
        let mut fields = line.split(':');
        (fields.next()? == name).then_some(())?;
        let _password = fields.next()?;
        fields.next()?.parse().ok()
    })
}

/// User name of `uid` from `/etc/passwd`.
pub fn user_name(uid: u32) -> Option<String> {
    lookup("/etc/passwd", uid)
}

/// Group name of `gid` from `/etc/group`.
pub fn group_name(gid: u32) -> Option<String> {
    lookup("/etc/group", gid)
}

/// Uid of user `name`.
pub fn user_id(name: &str) -> Option<u32> {
    lookup_id("/etc/passwd", name)
}

/// Gid of group `name`.
pub fn group_id(name: &str) -> Option<u32> {
    lookup_id("/etc/group", name)
}

/// One mount from `/proc/self/mountinfo`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    /// Mount point.
    pub point: String,
    /// Filesystem type.
    pub fstype: String,
    /// Source.
    pub source: String,
}

/// Parses mountinfo text (the last mount at a point is the visible one).
pub fn parse_mountinfo(text: &str) -> Vec<Mount> {
    text.lines()
        .filter_map(|line| {
            let (left, right) = line.split_once(" - ")?;
            let point = left.split_whitespace().nth(4)?;
            let mut right = right.split_whitespace();
            let fstype = right.next()?.to_owned();
            let source = right.next().unwrap_or_default().to_owned();
            Some(Mount {
                point: unescape_mountinfo(point),
                fstype,
                source,
            })
        })
        .collect()
}

/// The visible mount at exactly `point`, if any.
pub fn mount_at(point: &str) -> Option<Mount> {
    let text = read_capped(Path::new("/proc/self/mountinfo"))?;
    parse_mountinfo(&text)
        .into_iter()
        .rev()
        .find(|m| m.point == point)
}

/// Whether a virtio-fs device (virtio id 0x001a) is attached: KubeVirt's
/// claim-secrets share, or QEMU's `--claim-secrets`.
pub fn virtio_fs_present() -> bool {
    let Ok(entries) = std::fs::read_dir("/sys/bus/virtio/devices") else {
        return false;
    };
    entries.take(256).flatten().any(|entry| {
        read_capped(&entry.path().join("device")).is_some_and(|d| d.trim() == "0x001a")
    })
}

/// Pids under `/proc` (bounded).
pub fn pids() -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .take(MAX_PROCESSES)
        .collect()
}

/// A process's command line with NULs as spaces.
pub fn proc_cmdline(pid: u32) -> Option<String> {
    let text = read_capped(Path::new(&format!("/proc/{pid}/cmdline")))?;
    Some(text.replace('\0', " ").trim().to_owned())
}

/// A process's environment block (`None` when unreadable).
pub fn proc_environ(pid: u32) -> Option<Vec<u8>> {
    read_bytes(Path::new(&format!("/proc/{pid}/environ")))
}

/// Owner uid of a process.
#[cfg(unix)]
pub fn proc_uid(pid: u32) -> Option<u32> {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(format!("/proc/{pid}"))
        .ok()
        .map(|m| m.uid())
}

/// Owner uid of a process (not available on this platform).
#[cfg(not(unix))]
pub fn proc_uid(_pid: u32) -> Option<u32> {
    None
}

/// This process's effective uid.
#[cfg(unix)]
pub fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

/// This process's effective uid (not available on this platform).
#[cfg(not(unix))]
pub fn euid() -> u32 {
    u32::MAX
}

/// Filesystem capacity of `path`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FsStat {
    /// Total bytes.
    pub total: u64,
    /// Bytes available to unprivileged users.
    pub available: u64,
    /// Total inodes.
    pub files: u64,
    /// Free inodes.
    pub files_free: u64,
}

/// `statvfs(path)`.
#[cfg(unix)]
pub fn statvfs(path: &Path) -> Option<FsStat> {
    use std::os::unix::ffi::OsStrExt as _;
    let cpath = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: zeroed out-struct, valid C string.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(cpath.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    let frag = stat.f_frsize as u64;
    Some(FsStat {
        total: stat.f_blocks as u64 * frag,
        available: stat.f_bavail as u64 * frag,
        files: stat.f_files as u64,
        files_free: stat.f_ffree as u64,
    })
}

/// `statvfs(path)` (not available on this platform).
#[cfg(not(unix))]
pub fn statvfs(_path: &Path) -> Option<FsStat> {
    None
}

/// Result of a local command.
#[derive(Clone, Debug, Default)]
pub struct Local {
    /// Exit code (`None` when killed or not started).
    pub code: Option<i32>,
    /// stdout (capped).
    pub stdout: String,
    /// stderr (capped).
    pub stderr: String,
}

impl Local {
    /// Exit code 0.
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }
}

/// Runs a local command with a timeout and capped output. `env` adds
/// variables. The token variables are removed first: a probe's detached
/// children can outlive it and would hold the token where `auth.token_leak`
/// finds it. Errors when the program cannot start or does not finish; then it
/// and the processes it started (its process group) are killed.
pub async fn run_local(
    program: &str,
    args: &[&str],
    env: &[(&str, &str)],
    timeout: Duration,
) -> std::io::Result<Local> {
    run(program, args, env, true, timeout).await
}

/// [`run_local`] keeping the token variables, for a cua-spacesd that must
/// resolve its configuration the way the running service did.
pub async fn run_local_keeping_token(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> std::io::Result<Local> {
    run(program, args, &[], false, timeout).await
}

/// How long a finished command's output is still read when something it left
/// running holds the pipes open.
const DRAIN_GRACE: Duration = Duration::from_millis(500);

/// Reads `pipe` to its end, keeping the first [`MAX_READ_BYTES`]. The rest is
/// read too: a program whose pipe is full never exits.
async fn drain(
    mut pipe: impl tokio::io::AsyncRead + Unpin,
    kept: &mut Vec<u8>,
) -> std::io::Result<()> {
    use tokio::io::AsyncReadExt as _;
    // Heap buffer: an inline array lives across `.await` in every caller's
    // future state machine (twice inside `tokio::join!` below).
    let mut chunk = vec![0u8; 8192];
    loop {
        let n = pipe.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        let room = MAX_READ_BYTES - kept.len();
        kept.extend_from_slice(&chunk[..n.min(room)]);
    }
}

/// Kills the process group a command leads when dropped before the command
/// was waited for, so its pid cannot have been reused.
#[cfg(unix)]
struct KillGroup(Option<i32>);

#[cfg(unix)]
impl Drop for KillGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0.filter(|pid| *pid > 1) {
            // SAFETY: kill has no memory preconditions. The pid is our own
            // unreaped child, started as its group's leader.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }
}

async fn run(
    program: &str,
    args: &[&str],
    env: &[(&str, &str)],
    scrub: bool,
    timeout: Duration,
) -> std::io::Result<Local> {
    let mut command = tokio::process::Command::new(program);
    if scrub {
        for var in cua_spacesd_server::secrets::ENV_VARS {
            command.env_remove(var);
        }
    } else {
        command.envs(cua_spacesd_server::secrets::held());
    }
    command
        .args(args)
        .envs(env.iter().copied())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn()?;
    // Dropped before `child`, which reaps the process.
    #[cfg(unix)]
    let mut group = KillGroup(child.id().and_then(|pid| i32::try_from(pid).ok()));
    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    let work = async {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let status = {
            let drains = async {
                let (a, b) = tokio::join!(drain(stdout, &mut out), drain(stderr, &mut err));
                a.and(b)
            };
            tokio::pin!(drains);
            let mut drained = false;
            let status = loop {
                tokio::select! {
                    status = child.wait() => break status?,
                    read = &mut drains, if !drained => {
                        read?;
                        drained = true;
                    }
                }
            };
            #[cfg(unix)]
            {
                group.0 = None;
            }
            if !drained {
                if let Ok(read) = tokio::time::timeout(DRAIN_GRACE, &mut drains).await {
                    read?;
                }
            }
            status
        };
        Ok::<_, std::io::Error>(Local {
            code: status.code(),
            stdout: String::from_utf8_lossy(&out).into_owned(),
            stderr: String::from_utf8_lossy(&err).into_owned(),
        })
    };
    match tokio::time::timeout(timeout, work).await {
        Ok(result) => result,
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("{program} did not finish within {timeout:?}"),
        )),
    }
}

/// Whether `program` is on PATH.
pub fn on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| {
            let candidate = dir.join(program);
            candidate.is_file()
        })
    })
}

/// Resolves a symlink chain to its final path (bounded).
pub fn resolve(path: &Path) -> Option<std::path::PathBuf> {
    std::fs::canonicalize(path).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_pid1() {
        assert_eq!(classify_init("systemd", "/sbin/init splash"), "systemd");
        assert_eq!(
            classify_init(
                "supervisord",
                "/usr/bin/python3 /usr/bin/supervisord -n -c x"
            ),
            "supervisord"
        );
        assert_eq!(classify_init("bash", "bash"), "unknown");
        assert_eq!(
            classify_init("systemd", "/lib/systemd/systemd --system"),
            "systemd"
        );
        // A platform init whose script mentions /run/systemd is not systemd.
        assert_eq!(
            classify_init(
                "dumb-init",
                "/bin/dumb-init -- /bin/sh -c mkdir -p /run/systemd/seats; exec supervisord"
            ),
            "unknown"
        );
    }

    #[test]
    fn the_images_init_under_a_platform_pid1_is_the_init() {
        let kids = |v: &[(&str, &str)]| -> Vec<(String, String)> {
            v.iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect()
        };
        assert_eq!(
            init_under_platform(&kids(&[
                ("sh", "/bin/sh -c x"),
                (
                    "supervisord",
                    "/usr/bin/python3 /usr/bin/supervisord -n -c x"
                )
            ]))
            .as_deref(),
            Some("supervisord")
        );
        assert_eq!(init_under_platform(&kids(&[("bash", "bash")])), None);
        assert!(PLATFORM_INITS.contains(&"dumb-init") && PLATFORM_INITS.contains(&"runch-agent"));
    }

    #[test]
    fn parses_mountinfo() {
        let text = "\
22 1 0:21 / /run rw,nosuid shared:5 - tmpfs tmpfs rw,size=1024k
30 22 0:40 / /run/cua ro,relatime shared:9 - virtiofs cua-claim-secrets rw
31 22 0:41 / /run/cua rw,nosuid - tmpfs cua-claim-secrets rw,mode=755
40 1 0:50 / /mnt/with\\040space rw - ext4 /dev/vda1 rw
";
        let mounts = parse_mountinfo(text);
        assert_eq!(mounts.len(), 4);
        assert_eq!(mounts[1].fstype, "virtiofs");
        assert_eq!(mounts[3].point, "/mnt/with space");
        // The last mount at a point is the visible one.
        let visible = mounts.iter().rev().find(|m| m.point == "/run/cua").unwrap();
        assert_eq!(visible.fstype, "tmpfs");
    }

    #[test]
    fn mountinfo_points_are_fully_unescaped() {
        let text = "\
40 1 0:50 / /mnt/a\\134b rw - ext4 /dev/vda1 rw
41 1 0:51 / /mnt/a\\011b\\012c rw - ext4 /dev/vda2 rw
42 1 0:52 / /mnt/a\\134040b rw - ext4 /dev/vda3 rw
";
        let points: Vec<String> = parse_mountinfo(text).into_iter().map(|m| m.point).collect();
        assert_eq!(points, ["/mnt/a\\b", "/mnt/a\tb\nc", "/mnt/a\\040b"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_commands_are_bounded() {
        let ok = run_local(
            "sh",
            &["-c", "echo $X"],
            &[("X", "hi")],
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert!(ok.ok());
        assert_eq!(ok.stdout.trim(), "hi");
        let slow = run_local("sleep", &["5"], &[], Duration::from_millis(100)).await;
        assert_eq!(slow.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        assert!(
            run_local("/nonexistent/x", &[], &[], Duration::from_secs(1))
                .await
                .is_err()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn long_output_is_cut_without_blocking_the_command() {
        let script = "head -c 3000000 /dev/zero | tr '\\0' x; echo done >&2";
        let out = run_local("sh", &["-c", script], &[], Duration::from_secs(20))
            .await
            .unwrap();
        assert!(out.ok());
        assert_eq!(out.stdout.len(), MAX_READ_BYTES);
        assert_eq!(out.stderr, "done\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_background_child_does_not_hold_the_result() {
        let started = std::time::Instant::now();
        let out = run_local(
            "sh",
            &["-c", "sleep 8 & echo up"],
            &[],
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(out.stdout, "up\n");
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_timed_out_command_takes_its_children_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("mark");
        let script = format!("(sleep 2; echo late > '{}') & wait", mark.display());
        let slow = run_local("sh", &["-c", &script], &[], Duration::from_millis(500)).await;
        assert_eq!(slow.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!mark.exists(), "the command's child outlived it");
    }

    #[cfg(unix)]
    #[test]
    fn reading_a_fifo_or_device_does_not_block() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fifo.json");
        let status = std::process::Command::new("mkfifo").arg(&fifo).status();
        assert!(status.unwrap().success());
        let (sender, receiver) = std::sync::mpsc::channel();
        let path = dir.path().to_owned();
        std::thread::spawn(move || {
            let _ = sender.send((
                read_capped(&fifo),
                read_capped(Path::new("/dev/zero")),
                crate::checks::build::sha256_file(&fifo).is_err(),
                crate::checks::build::read_records(&path).len(),
            ));
        });
        let got = receiver.recv_timeout(Duration::from_secs(5));
        assert_eq!(got.expect("no read blocks"), (None, None, true, 0));
    }

    // The doctor's own token must not reach a probe (or the detached
    // children it leaves), except a cua-spacesd resolving its config.
    #[cfg(unix)]
    #[tokio::test]
    async fn probes_do_not_inherit_the_token() {
        // No other test in this crate reads these variables.
        let vars = cua_spacesd_server::secrets::ENV_VARS;
        let script: String = vars
            .iter()
            .map(|v| format!("echo ${{{v}-unset}};"))
            .collect();
        let echo = ["-c", script.as_str()];
        for var in vars {
            std::env::set_var(var, "probe-token");
        }
        let probe = run_local("sh", &echo, &[], Duration::from_secs(5)).await;
        let kept = run_local_keeping_token("sh", &echo, Duration::from_secs(5)).await;
        // As in the daemon, which holds them outside its environment.
        cua_spacesd_server::secrets::take();
        let kept_by_daemon = run_local_keeping_token("sh", &echo, Duration::from_secs(5)).await;
        assert_eq!(probe.unwrap().stdout, "unset\n".repeat(vars.len()));
        assert_eq!(kept.unwrap().stdout, "probe-token\n".repeat(vars.len()));
        assert_eq!(
            kept_by_daemon.unwrap().stdout,
            "probe-token\n".repeat(vars.len())
        );
    }

    #[cfg(unix)]
    #[test]
    fn modes_and_names() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        std::fs::write(&file, "x").unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        let m = mode(&file).unwrap();
        assert_eq!(m.mode, 0o640);
        assert_eq!(m.uid, euid());
        assert!(mode(&dir.path().join("missing")).is_none());
        assert_eq!(user_name(0).as_deref(), Some("root"));
    }
}
