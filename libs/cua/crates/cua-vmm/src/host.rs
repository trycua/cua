//! Host introspection and small process/network helpers shared by backends.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use cua_home::channel::CuaChannel;
use serde::{Deserialize, Serialize};

use crate::error::{Result, VmmError};
use crate::types::Arch;

/// Host operating system.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostOs {
    Macos,
    Linux,
    Windows,
}

impl HostOs {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            HostOs::Macos
        } else if cfg!(target_os = "windows") {
            HostOs::Windows
        } else {
            HostOs::Linux
        }
    }
}

/// `$CUA_HOME`, else this process's channel's cua home: `~/.cua`
/// (Stable) or `~/.cua-local` (Local, so a standalone `cua-local` never
/// shares Stable's state, runtimes or config when `CUA_HOME` is unset).
pub fn cua_home() -> PathBuf {
    cua_home_with(
        CuaChannel::current(),
        std::env::var_os("CUA_HOME").as_deref(),
        &home_dir(),
    )
}

/// [`cua_home`] for `channel`, with `$CUA_HOME` and the user's home given.
/// Local's home is `~/.cua-local` itself, as the app pins it, not below
/// `envs/<env>`.
pub fn cua_home_with(
    channel: CuaChannel,
    cua_home_env: Option<&std::ffi::OsStr>,
    home: &Path,
) -> PathBuf {
    if let Some(h) = cua_home_env.filter(|h| !h.is_empty()) {
        return PathBuf::from(h);
    }
    match channel.home_dir().file_name() {
        Some(name) => home.join(name),
        None => home.join(".cua"),
    }
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Locate an executable on `PATH`, then in well-known install prefixes that
/// are often missing from GUI/ssh PATHs (Homebrew, MacPorts, ~/.local/bin).
pub fn which(name: &str) -> Option<PathBuf> {
    let exe = if cfg!(windows) && !name.ends_with(".exe") {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    for extra in [
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "/opt/local/bin",
        "/usr/bin",
        "/usr/sbin",
    ] {
        dirs.push(PathBuf::from(extra));
    }
    dirs.push(home_dir().join(".local/bin"));
    dirs.push(cua_home().join("bin"));
    dirs.extend(windows_install_dirs());
    dirs.into_iter()
        .map(|d| d.join(&exe))
        .find(|p| is_executable(p))
}

/// Where Windows installers put tools without adding them to `PATH`. The
/// QEMU installer is one: it installs to `C:\Program Files\qemu` and
/// leaves `PATH` alone, so a PC that has QEMU would still look as if it
/// did not.
fn windows_install_dirs() -> Vec<PathBuf> {
    if !cfg!(windows) {
        return Vec::new();
    }
    ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|d| PathBuf::from(d).join("qemu"))
        .collect()
}

fn is_executable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        p.metadata()
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

/// `n` bytes from the operating system's cryptographic generator (`getrandom`,
/// `ProcessPrng` on Windows): for tokens, keys and guest entropy. An error, never
/// a weaker source, when the system has none to give.
pub fn random_bytes(n: usize) -> Result<Vec<u8>> {
    use rand::TryRngCore as _;
    let mut b = vec![0u8; n];
    rand::rngs::OsRng
        .try_fill_bytes(&mut b)
        .map_err(|e| VmmError::other(format!("no randomness from the operating system: {e}")))?;
    Ok(b)
}

/// `n` [`random_bytes`] as lowercase hex (`2 * n` characters).
pub fn random_hex(n: usize) -> Result<String> {
    Ok(random_bytes(n)?
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect())
}

/// A per-call unique ASCII suffix (`<pid>.<seq>.<nanos>`) safe for file names.
pub(crate) fn unique_suffix() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    format!("{pid}.{seq}.{nanos:016x}")
}

fn write_atomic_with_mode(
    path: &Path,
    data: &[u8],
    private: bool,
    sync: bool,
) -> std::io::Result<()> {
    use std::io::Write as _;
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let mut last_err = None;
    let mut created = None;
    for _ in 0..64 {
        let tmp = path.with_file_name(format!(".{file_name}.tmp.{}", unique_suffix()));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        match opts.open(&tmp) {
            Ok(f) => {
                created = Some((tmp, f));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last_err = Some(e),
            Err(e) => return Err(e),
        }
    }
    let (tmp, mut f) = created.ok_or_else(|| {
        last_err.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "could not allocate a unique temporary file",
            )
        })
    })?;
    let written = (|| {
        f.write_all(data)?;
        if sync {
            f.sync_all()?;
        }
        Ok(())
    })();
    drop(f);
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Makes a rename to `path` durable by syncing its directory. A file system
/// that cannot sync a directory is no error; Windows has no such call.
#[cfg(all(
    any(
        feature = "lume",
        feature = "microvm",
        feature = "qemu",
        feature = "container"
    ),
    unix
))]
pub(crate) fn sync_parent(path: &Path) -> std::io::Result<()> {
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    match std::fs::File::open(dir)?.sync_all() {
        Err(e)
            if !matches!(
                e.raw_os_error(),
                Some(libc::EINVAL | libc::ENOTSUP | libc::ENOTTY)
            ) =>
        {
            Err(e)
        }
        _ => Ok(()),
    }
}

#[cfg(all(
    any(
        feature = "lume",
        feature = "microvm",
        feature = "qemu",
        feature = "container"
    ),
    not(unix)
))]
pub(crate) fn sync_parent(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Puts file `path`'s contents and size on disk.
#[cfg(any(feature = "microvm", feature = "qemu"))]
pub(crate) fn sync_file(path: &Path) -> std::io::Result<()> {
    // Windows flushes only a handle that may write.
    std::fs::OpenOptions::new()
        .read(true)
        .write(cfg!(windows))
        .open(path)?
        .sync_all()
}

/// Moves the finished file `tmp` to `path` so that it survives a power loss:
/// its contents are on disk before the rename makes them visible, and the
/// rename before this returns. For files too large for [`write_durable`].
#[cfg(feature = "microvm")]
pub(crate) fn publish_file(tmp: &Path, path: &Path) -> std::io::Result<()> {
    sync_file(tmp)?;
    std::fs::rename(tmp, path)?;
    sync_parent(path)
}

/// Writes `data` to `path` via a unique sibling temp file and atomic rename.
pub(crate) fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    write_atomic_with_mode(path, data, false, false)
}

/// [`write_atomic`] that also survives a crash or a power loss: the contents
/// are on disk before the rename makes them visible, and the rename before
/// this returns. `path` holds its old contents or the new ones, never an
/// empty or cut-off file.
#[cfg(any(feature = "lume", feature = "microvm", feature = "container"))]
pub(crate) fn write_durable(path: &Path, data: &[u8]) -> std::io::Result<()> {
    write_atomic_with_mode(path, data, false, true)?;
    sync_parent(path)
}

/// Writes `data` to `path` readable by the owner only (`0600` on Unix):
/// written to a unique sibling temp file created with that mode, then renamed,
/// so the contents are never readable by others, even briefly.
pub fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    write_atomic_with_mode(path, data, true, true)
}

/// Makes `dir` (and its missing parents) for its owner only, and takes other
/// users' access to one that is already there: what is below it need not
/// each be private. On Windows the user's profile already is.
pub(crate) fn private_dir(dir: &Path) -> std::io::Result<()> {
    cua_home::create_private_dirs(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(dir)?.permissions().mode() & 0o077 != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

/// A shared temp `CUA_HOME` for unit tests in this crate (set once so tests
/// never write under the user's real `~/.cua` or race on `set_var`).
#[cfg(test)]
pub(crate) fn temp_home() {
    static HOME: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    HOME.get_or_init(|| {
        let d = tempfile::tempdir().unwrap();
        // SAFETY: initialized at most once inside this `OnceLock` for tests.
        unsafe {
            std::env::set_var("CUA_HOME", d.path().join(".cua"));
        }
        d
    });
}

pub fn free_port() -> Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

/// Ports handed out to a start that has not finished binding them yet.
///
/// A probe (`bind` then drop) only proves a port was free at that instant:
/// two starts racing in one process would both see it free, and QEMU then
/// loses the bind. Every allocation is therefore recorded here until its
/// [`PortLease`] drops (after the VM is up and holds the ports itself), so
/// concurrent allocations in one process can never return the same port.
fn leased() -> &'static std::sync::Mutex<std::collections::HashSet<u16>> {
    static LEASED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<u16>>> =
        std::sync::OnceLock::new();
    LEASED.get_or_init(Default::default)
}

/// Host ports reserved for one VM start; released on drop.
#[derive(Debug, Default)]
pub struct PortLease {
    ports: Vec<u16>,
}

impl Drop for PortLease {
    fn drop(&mut self) {
        let mut set = leased().lock().unwrap_or_else(|e| e.into_inner());
        for p in &self.ports {
            set.remove(p);
        }
    }
}

impl PortLease {
    /// `n` distinct free loopback ports that no live lease holds.
    pub fn ports(&mut self, n: usize) -> Result<Vec<u16>> {
        let mut out = Vec::with_capacity(n);
        let mut tries = 0;
        while out.len() < n {
            tries += 1;
            if tries > 64 * n.max(1) {
                return Err(VmmError::other("no free loopback ports"));
            }
            // Hold the probes together so one call's ports are distinct.
            let probes: Vec<TcpListener> = (0..n - out.len())
                .map(|_| TcpListener::bind("127.0.0.1:0"))
                .collect::<std::io::Result<_>>()?;
            let mut set = leased().lock().unwrap_or_else(|e| e.into_inner());
            for l in &probes {
                let p = l.local_addr()?.port();
                if set.insert(p) {
                    self.ports.push(p);
                    out.push(p);
                }
            }
        }
        Ok(out)
    }

    /// A VNC display `N >= start` whose port `5900+N` is free on loopback
    /// and held by no live lease. QEMU exits with "Failed to find an
    /// available port" if the display is taken.
    pub fn vnc_display(&mut self, start: u16) -> Option<u16> {
        let mut set = leased().lock().unwrap_or_else(|e| e.into_inner());
        (start..start.saturating_add(1000)).find(|d| {
            let port = 5900 + d;
            if set.contains(&port) || TcpListener::bind(("127.0.0.1", port)).is_err() {
                return false;
            }
            set.insert(port);
            self.ports.push(port);
            true
        })
    }
}

/// `n` distinct free ports (held open while picking so they don't collide).
/// Prefer [`PortLease::ports`] when the ports are bound later by another
/// process: this variant does not reserve them past the call.
pub fn free_ports(n: usize) -> Result<Vec<u16>> {
    // Listeners stay open until every port is picked, so one call never
    // repeats a port; ports handed out recently are skipped, so concurrent
    // launches (a wave of forks) do not get the same port before the first
    // one binds it.
    let mut listeners: Vec<TcpListener> = Vec::with_capacity(n);
    let mut ports = Vec::with_capacity(n);
    let mut tries = 0;
    while ports.len() < n {
        let l = TcpListener::bind("127.0.0.1:0")?;
        let port = l.local_addr()?.port();
        tries += 1;
        if reserve(PortKind::Tcp, port) || tries > n * 50 {
            ports.push(port);
        }
        listeners.push(l);
    }
    Ok(ports)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum PortKind {
    Tcp,
}

/// How long a handed-out port is kept from other callers of this process:
/// long enough for the launch that asked for it to bind it.
const PORT_HOLD: std::time::Duration = std::time::Duration::from_secs(60);

/// Records `port` as handed out; false when it was within [`PORT_HOLD`].
fn reserve(kind: PortKind, port: u16) -> bool {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::Instant;
    static HELD: Mutex<Option<HashMap<(PortKind, u16), Instant>>> = Mutex::new(None);
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    let held = held.get_or_insert_with(HashMap::new);
    let now = Instant::now();
    held.retain(|_, at| now.duration_since(*at) < PORT_HOLD);
    if held.contains_key(&(kind, port)) {
        return false;
    }
    held.insert((kind, port), now);
    true
}

/// Windows: start a console helper (`qemu --version`, PowerShell)
/// without a console window. The Spaces app and the daemon have no console of
/// their own, so Windows would otherwise open one per call (#7641).
pub fn no_window(cmd: &mut std::process::Command) -> &mut std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// [`no_window`] for a tokio command.
pub fn no_window_async(cmd: &mut tokio::process::Command) -> &mut tokio::process::Command {
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Run a host command to completion and return stdout; errors carry stderr.
/// A caller that gives up (a timeout, a cancelled create) ends the command.
pub async fn run(program: impl AsRef<std::ffi::OsStr>, args: &[&str]) -> Result<String> {
    let program = program.as_ref();
    let out = no_window_async(&mut tokio::process::Command::new(program))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                VmmError::missing(program.to_string_lossy(), "not found on PATH")
            } else {
                e.into()
            }
        })?;
    if !out.status.success() {
        return Err(VmmError::Command {
            cmd: format!("{} {}", program.to_string_lossy(), args.join(" ")),
            code: out.status.code(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

static SUDO_AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

pub fn sudo_available() -> bool {
    *SUDO_AVAILABLE.get_or_init(|| {
        which("sudo").is_some_and(|sudo| {
            std::process::Command::new(sudo)
                .args(["-n", "true"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        })
    })
}

/// Whether hardware virtualisation is usable for a guest of `guest` arch, and
/// which QEMU accelerator to use.
pub fn qemu_accel(os: HostOs, guest: Arch, kvm: &std::io::Result<()>) -> Result<&'static str> {
    qemu_accel_with(os, guest, kvm, sudo_available, |message| {
        tracing::warn!("{message}")
    })
}

pub(crate) fn qemu_accel_with(
    os: HostOs,
    guest: Arch,
    kvm: &std::io::Result<()>,
    sudo: impl Fn() -> bool,
    mut warn: impl FnMut(&str),
) -> Result<&'static str> {
    let host = Arch::host();
    match (os, kvm) {
        // HVF only virtualises the host's own architecture.
        (HostOs::Macos, _) if host == guest => Ok("hvf"),
        (HostOs::Linux, Ok(())) if host == guest => Ok("kvm"),
        (HostOs::Linux, Err(e)) if host == guest && e.kind() != std::io::ErrorKind::NotFound => {
            if e.kind() == std::io::ErrorKind::PermissionDenied && !sudo() {
                warn("KVM access denied and sudo unavailable; using slow TCG emulation");
                Ok("tcg")
            } else {
                Err(VmmError::missing("KVM", kvm_hint(e)))
            }
        }
        (HostOs::Windows, _) if host == guest => Ok("whpx"),
        _ => Ok("tcg"),
    }
}

/// Opens `/dev/kvm` read/write.
pub fn kvm_usable() -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .map(drop)
}

/// Whether this Mac can run virtual machines: `kern.hv_support`, the
/// flag Virtualization.framework's `VZVirtualMachineConfiguration.isSupported`
/// rests on. It is 0 on a Mac that is itself a virtual machine (no nested
/// virtualization) and on an Intel Mac without hardware virtualization.
/// `None` off macOS, or when it cannot be read (callers then go ahead).
pub fn mac_virtualization_supported() -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        let mut buf = [0u8; 4];
        let mut len = buf.len();
        // SAFETY: a NUL-terminated name, an out buffer and its length;
        // sysctlbyname writes at most `len` bytes and updates `len`.
        let r = unsafe {
            libc::sysctlbyname(
                c"kern.hv_support".as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        (r == 0 && len == 4).then(|| i32::from_ne_bytes(buf) != 0)
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Why `/dev/kvm` could not be opened, and how to fix it.
pub fn kvm_hint(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound => "/dev/kvm is missing, so same-architecture guests run \
            under slow TCG emulation; enable virtualization on the host (nested virtualization \
            if the host is a VM)"
            .into(),
        std::io::ErrorKind::PermissionDenied => "permission denied opening /dev/kvm; add your \
            user to its group (for the kvm group: `sudo usermod -aG kvm \"$USER\"`), then log \
            out and back in"
            .into(),
        _ => format!("cannot open /dev/kvm: {e}"),
    }
}

/// The macOS version (`26.6.2`), when this is a Mac.
pub fn macos_version() -> Option<String> {
    if HostOs::current() != HostOs::Macos {
        return None;
    }
    let plist = std::fs::read_to_string("/System/Library/CoreServices/SystemVersion.plist").ok()?;
    product_version(&plist)
}

/// `ProductVersion` from a `SystemVersion.plist`.
fn product_version(plist: &str) -> Option<String> {
    let after = plist.split("<key>ProductVersion</key>").nth(1)?;
    let start = after.find("<string>")? + "<string>".len();
    let len = after[start..].find("</string>")?;
    Some(after[start..start + len].trim().to_string()).filter(|v| !v.is_empty())
}

/// The major macOS version (`26`), when this is a Mac.
pub fn macos_major() -> Option<u32> {
    macos_version()?.split('.').next()?.parse().ok()
}

/// Unix seconds.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Whether some process has this pid now. Not whether it is the one a file
/// recorded: that is [`crate::process::ProcId::running`].
pub fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // 0 and what is negative as a `pid_t` name process groups. The call
        // itself, not the `kill` program: a host without one, or with no
        // descriptor left to run it, would report every process as gone.
        // SAFETY: signal 0 only asks; nothing is delivered.
        libc::pid_t::try_from(pid).is_ok_and(|p| p > 0 && unsafe { libc::kill(p, 0) } == 0)
    }
    #[cfg(windows)]
    {
        windows_pid_alive(pid)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

/// Opens the pid with query rights and checks its exit code. A pid that no
/// longer exists fails to open with `ERROR_INVALID_PARAMETER`; one we may not
/// query (`ERROR_ACCESS_DENIED`, e.g. another user's or a protected process)
/// exists, so it counts as alive rather than as exited.
#[cfg(windows)]
fn windows_pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, GetLastError, STILL_ACTIVE,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    if pid == 0 {
        return false;
    }
    // SAFETY: OpenProcess takes a numeric pid and returns a handle or null;
    // only query rights are requested.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        // SAFETY: reads this thread's last error, set by OpenProcess.
        return unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
    }
    let mut code = 0u32;
    // SAFETY: `handle` is a valid process handle opened above and `code` is a
    // live u32; the handle is closed exactly once.
    unsafe {
        let queried = GetExitCodeProcess(handle, &mut code) != 0;
        CloseHandle(handle);
        // A query failure on an open handle cannot confirm exit. (A process
        // that exits with code 259, STILL_ACTIVE, reads as alive.)
        !queried || code == STILL_ACTIVE as u32
    }
}

/// The command line of a process, or `None` when it is gone (or off Unix).
pub fn pid_command(pid: u32) -> Option<String> {
    #[cfg(unix)]
    {
        let out = std::process::Command::new("ps")
            .args(["-o", "command=", "-p", &pid.to_string()])
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (out.status.success() && !text.is_empty()).then_some(text)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_ends_with_the_caller_that_gave_up_on_it() {
        let d = tempfile::tempdir().unwrap();
        let pid_file = d.path().join("pid");
        let script = format!("echo $$ > '{}'; exec sleep 30", pid_file.display());
        let args = ["-c", script.as_str()];
        let pid = async {
            loop {
                if let Some(pid) = std::fs::read_to_string(&pid_file)
                    .ok()
                    .and_then(|t| t.trim().parse::<u32>().ok())
                {
                    return pid;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        let pid = tokio::select! {
            r = run("/bin/sh", &args) => panic!("ended by itself: {r:?}"),
            pid = pid => pid,
        };
        for _ in 0..250 {
            if !pid_alive(pid) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("the command outlived its caller");
    }

    /// A write that cannot finish keeps the old contents and leaves no
    /// temporary file; one that can replaces them whole.
    #[cfg(feature = "lume")]
    #[test]
    fn a_failed_durable_write_keeps_the_old_contents() {
        let dir = tempfile::tempdir().unwrap();
        let names = || {
            let mut n: Vec<_> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            n.sort();
            n
        };
        let path = dir.path().join("record.json");
        write_durable(&path, b"old").unwrap();
        #[cfg(unix)]
        // SAFETY: geteuid has no preconditions. Root ignores the mode.
        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |m| std::fs::Permissions::from_mode(m);
            std::fs::set_permissions(dir.path(), mode(0o500)).unwrap();
            let failed = write_durable(&path, b"new");
            std::fs::set_permissions(dir.path(), mode(0o700)).unwrap();
            assert!(failed.is_err());
            assert_eq!(std::fs::read(&path).unwrap(), b"old");
        }
        // The rename itself fails: its target is a directory.
        std::fs::create_dir_all(dir.path().join("taken/full")).unwrap();
        assert!(write_durable(&dir.path().join("taken"), b"new").is_err());
        assert_eq!(names(), ["record.json", "taken"]);
        write_durable(&path, b"new").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(names(), ["record.json", "taken"]);
    }

    #[test]
    fn ports_handed_out_concurrently_never_repeat() {
        let all: Vec<u16> = std::thread::scope(|sc| {
            let hs: Vec<_> = (0..16)
                .map(|_| sc.spawn(|| super::free_ports(4).unwrap()))
                .collect();
            hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
        });
        let set: std::collections::BTreeSet<u16> = all.iter().copied().collect();
        assert_eq!(set.len(), all.len(), "a port was handed out twice: {all:?}");
    }

    /// Displays handed out at once (VMs starting together) never collide,
    /// although nothing listens on them yet.
    #[test]
    fn vnc_displays_handed_out_at_once_are_distinct() {
        let mut lease = PortLease::default();
        let ds: Vec<u16> = (0..8).filter_map(|_| lease.vnc_display(40)).collect();
        assert_eq!(ds.len(), 8);
        let mut uniq = ds.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(uniq.len(), 8, "{ds:?}");
    }

    #[test]
    fn the_cua_home_follows_the_channel_and_cua_home_overrides_it() {
        use std::ffi::OsStr;
        let home = Path::new("/Users/a");
        // Stable's default is unchanged.
        assert_eq!(
            cua_home_with(CuaChannel::Stable, None, home),
            PathBuf::from("/Users/a/.cua")
        );
        assert_eq!(
            cua_home_with(CuaChannel::Local, None, home),
            PathBuf::from("/Users/a/.cua-local")
        );
        for c in CuaChannel::ALL {
            assert_eq!(
                cua_home_with(c, Some(OsStr::new("/tmp/h")), home),
                PathBuf::from("/tmp/h")
            );
            // Blank says nothing.
            assert_eq!(
                cua_home_with(c, Some(OsStr::new("")), home),
                cua_home_with(c, None, home)
            );
        }
    }

    /// A standalone `cua-local` (no app, so no `CUA_HOME` pinned) is Local
    /// by its name and keeps everything under `~/.cua-local`.
    #[test]
    fn a_standalone_cua_local_without_cua_home_uses_the_local_home() {
        let home = Path::new("/Users/a");
        let exe = PathBuf::from("/Users/a/.local/bin/cua-local");
        let channel = CuaChannel::resolve(None, None, &[exe]).unwrap();
        assert_eq!(channel, CuaChannel::Local);
        let cua = cua_home_with(channel, None, home);
        assert_eq!(cua, PathBuf::from("/Users/a/.cua-local"));
        #[cfg(feature = "lume")]
        {
            assert_eq!(
                crate::lume::root_in(&cua),
                PathBuf::from("/Users/a/.cua-local/vmm/lume")
            );
            assert_eq!(
                crate::lume::builtin::root_in(&cua),
                PathBuf::from("/Users/a/.cua-local/runtimes/lume")
            );
        }
        // ... and the same name for Stable is still `~/.cua`.
        let stable =
            CuaChannel::resolve(None, None, &[PathBuf::from("/Users/a/.local/bin/cua")]).unwrap();
        assert_eq!(
            cua_home_with(stable, None, home),
            PathBuf::from("/Users/a/.cua")
        );
    }

    /// Binds `port`, waiting out another thread's momentary probe of it (a
    /// probe is dropped at once; this is the window `launch` retries over).
    fn bind_soon(port: u16) -> TcpListener {
        for _ in 0..200 {
            if let Ok(l) = TcpListener::bind(("127.0.0.1", port)) {
                return l;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("leased port {port} never became bindable");
    }

    #[test]
    fn leases_never_hand_out_the_same_port_concurrently() {
        // Many threads allocate ports and VNC displays and hold the lease
        // (as a starting VM does); no port may appear twice.
        let all = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u16>::new()));
        let held = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let threads: Vec<_> = (0..16)
            .map(|_| {
                let (all, held) = (all.clone(), held.clone());
                std::thread::spawn(move || {
                    for _ in 0..8 {
                        let mut lease = PortLease::default();
                        let mut got = lease.ports(3).unwrap();
                        // Bind what we were given, as QEMU would.
                        let mut socks: Vec<_> = got.iter().map(|p| bind_soon(*p)).collect();
                        if let Some(d) = lease.vnc_display(0) {
                            got.push(5900 + d);
                            socks.push(bind_soon(5900 + d));
                        }
                        all.lock().unwrap().extend(got);
                        held.lock().unwrap().push((lease, socks));
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let mut v = all.lock().unwrap().clone();
        let n = v.len();
        v.sort_unstable();
        v.dedup();
        assert_eq!(v.len(), n, "a port was handed out twice");
    }

    #[test]
    fn dropping_a_lease_releases_its_ports() {
        let mut a = PortLease::default();
        let d = a.vnc_display(0).expect("a display");
        let port = 5900 + d;
        assert!(leased().lock().unwrap().contains(&port), "held by a");
        let mut b = PortLease::default();
        assert_ne!(b.vnc_display(d), Some(d), "b must not get a's display");
        drop(a);
        assert!(
            !leased().lock().unwrap().contains(&port),
            "released on drop"
        );
    }

    #[test]
    fn accel_is_tcg_for_foreign_arch() {
        let foreign = match Arch::host() {
            Arch::X86_64 => Arch::Aarch64,
            Arch::Aarch64 => Arch::X86_64,
        };
        let denied = Err(std::io::ErrorKind::PermissionDenied.into());
        for os in [HostOs::Linux, HostOs::Macos, HostOs::Windows] {
            assert_eq!(qemu_accel(os, foreign, &denied).unwrap(), "tcg");
        }
        assert_eq!(
            qemu_accel(HostOs::Macos, Arch::host(), &denied).unwrap(),
            "hvf"
        );
        assert_eq!(
            qemu_accel(HostOs::Windows, Arch::host(), &denied).unwrap(),
            "whpx"
        );
    }

    #[test]
    fn native_linux_accel_tells_missing_from_unopenable_kvm() {
        let native = |kvm| qemu_accel_with(HostOs::Linux, Arch::host(), &kvm, || true, |_| {});
        assert_eq!(native(Ok(())).unwrap(), "kvm");
        assert_eq!(
            native(Err(std::io::ErrorKind::NotFound.into())).unwrap(),
            "tcg"
        );
        let missing = kvm_hint(&std::io::ErrorKind::NotFound.into());
        assert!(missing.contains("nested virtualization"), "{missing}");
        let denied = native(Err(std::io::ErrorKind::PermissionDenied.into()));
        let denied = denied.unwrap_err().to_string();
        assert!(denied.contains("permission denied"), "{denied}");
        assert!(
            denied.contains("sudo usermod -aG kvm \"$USER\""),
            "{denied}"
        );
        let mut warning = String::new();
        assert_eq!(
            qemu_accel_with(
                HostOs::Linux,
                Arch::host(),
                &Err(std::io::ErrorKind::PermissionDenied.into()),
                || false,
                |message| warning.push_str(message)
            )
            .unwrap(),
            "tcg"
        );
        assert_eq!(
            warning,
            "KVM access denied and sudo unavailable; using slow TCG emulation"
        );
        let other = native(Err(std::io::Error::other("device busy")))
            .unwrap_err()
            .to_string();
        assert!(other.contains("device busy"), "{other}");
        assert!(!other.contains("usermod"), "{other}");
    }

    /// Regression for #4756: Windows reported every pid as dead.
    #[test]
    fn pid_alive_tracks_a_real_process() {
        assert!(pid_alive(std::process::id()));
        #[cfg(windows)]
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "exit 0"])
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        // Reaped (and, on Windows, its last handle closed): gone.
        drop(child);
        assert!(!pid_alive(pid));
    }

    /// A host without a `kill` program (a minimal container) must not report
    /// live processes as gone: their files would be cleaned up under them.
    #[cfg(unix)]
    #[test]
    fn pid_alive_needs_no_program() {
        const CHILD: &str = "CUA_TEST_PID_ALIVE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            assert!(pid_alive(std::process::id()));
            // Process groups, not processes.
            assert!(!pid_alive(0));
            assert!(!pid_alive(u32::MAX));
            return;
        }
        // `PATH` is the whole process's, so the check runs in one of its own.
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "host::tests::pid_alive_needs_no_program"])
            .env(CHILD, "1")
            .env("PATH", "/nonexistent")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{said}");
        assert!(said.contains("1 passed"), "{said}");
    }

    #[test]
    fn product_version_from_the_plist() {
        let plist = "<dict>\n\t<key>ProductName</key>\n\t<string>macOS</string>\n\t\
                     <key>ProductVersion</key>\n\t<string>26.6.2</string>\n</dict>";
        assert_eq!(product_version(plist).as_deref(), Some("26.6.2"));
        assert_eq!(product_version("<dict></dict>"), None);
        #[cfg(target_os = "macos")]
        assert!(macos_major().is_some_and(|m| m >= 11));
        #[cfg(not(target_os = "macos"))]
        assert_eq!(macos_major(), None);
    }

    #[test]
    fn which_finds_sh() {
        assert!(which("sh").is_some());
        assert!(which("definitely-not-a-binary-cua").is_none());
    }

    /// Tokens, keys and guest entropy come from the OS's generator on every
    /// host: long reads do not repeat, use every byte value and differ.
    #[test]
    fn random_bytes_are_unique_and_spread() {
        let long = random_bytes(1 << 16).unwrap();
        assert_eq!(long.len(), 1 << 16);
        let mut counts = [0u32; 256];
        for b in &long {
            counts[usize::from(*b)] += 1;
        }
        // 256 expected of each; 16 standard deviations of 16 on either side.
        assert!(counts.iter().all(|c| (1..512).contains(c)), "{counts:?}");
        let blocks: std::collections::HashSet<&[u8]> = long.chunks(32).collect();
        assert_eq!(blocks.len(), long.len() / 32, "a block repeats");

        let tokens: std::collections::HashSet<String> =
            (0..4096).map(|_| random_hex(16).unwrap()).collect();
        assert_eq!(tokens.len(), 4096);
        assert!(tokens.iter().all(|t| {
            t.len() == 32 && t.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        }));
        assert!(random_bytes(0).unwrap().is_empty());
    }
}
