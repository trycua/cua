//! The built-in Linux runtime on Windows: a WSL2 distribution cua owns,
//! running Docker, so Linux Spaces run on a PC with nothing installed first
//! (no Docker Desktop), like the built-in runtime on a Mac ([`super`]).
//!
//! # How it works
//!
//! * **A distribution of cua's own.** `cua-runtime-<tag>`, imported
//!   (`wsl --import`) from a pinned, SHA-256 checked Ubuntu base rootfs
//!   ([`rootfs_pin`], about 30 MB) into `<cua home>/runtimes/linux/wsl`. `<tag>` is
//!   a digest of the cua home, so each home (a released Cua Spaces, Cua Spaces
//!   Local, a test home) has its own distribution, pipe and disk, and none can
//!   see another's. An existing distribution (the user's Ubuntu,
//!   `docker-desktop`) is never read, started, stopped or changed: cua only
//!   ever names its own.
//! * **Docker inside it.** One-time setup installs Docker Engine, `socat` and
//!   `iptables` from Ubuntu's package archive ([`PACKAGES`]) and a
//!   `wsl.conf` that turns off the distribution's access to the user's
//!   Windows drives and Windows interop: a container engine running as root
//!   in it cannot reach the user's files. Its bridge networks use
//!   [`BRIDGE_CIDR`] and [`ADDRESS_POOL`], away from the subnets WSL and
//!   Hyper-V pick.
//! * **Started on demand.** A hidden `wsl.exe -d <distro> --exec dockerd`
//!   keeps the engine (and the distribution, which WSL stops when nothing runs
//!   in it) alive. It outlives the process that started it, so a restarted
//!   daemon finds the engine running. The VM WSL runs all distributions in
//!   is shared with whatever else the user runs; its memory and processor
//!   limits are the user's `.wslconfig`.
//! * **A pipe, not a TCP port.** Windows reaches the engine at the named pipe
//!   `\\.\pipe\cua-engine-<tag>` ([`pipe_name`]), served by the cua daemon:
//!   each connection runs `socat` in the distribution against Docker's
//!   socket. Only this user can connect (the pipe's access list) and no remote
//!   client; Docker is never published on a TCP port. The name proves nothing:
//!   [`crate::container::ContainerRuntime`] checks that this user serves the
//!   pipe before it sends anything, and a pipe somebody else holds is an error
//!   (`crate::winpipe`).
//! * **When it cannot.** WSL2 missing, off or without virtualization is
//!   reported with what to turn on ([`classify_failure`]), never "install
//!   Docker".
//!
//! Differences from Docker Desktop: no GUI, no `docker` CLI on the PATH, no
//! Windows drive mounts in Spaces, and no Kubernetes; from the macOS
//! runtime: Spaces run under `runc` (no gVisor yet) and the engine's VM is
//! WSL's, shared with the user's other distributions.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use sha2::{Digest, Sha256};

use super::Pin;
use super::hyperv::Backend;
#[cfg(feature = "lume")]
use super::setup::Next;
use super::setup::{Record, State};
use crate::error::{Result, VmmError};
use crate::host;

/// The Ubuntu release of the pinned rootfs. Kept on Ubuntu rather than Alpine
/// so the managed Windows runtime matches the Mac runtime's (Colima's) GNU
/// userland and ships `docker.io`, `nftables`, `iproute2`, `socat` and the
/// tools [`HELPER_CHECK`] verifies.
pub const BASE_VERSION: &str = "24.04.5";

/// What the one-time setup installs, from Ubuntu's archive.
pub const PACKAGES: &str = "docker.io iptables nftables iproute2 socat ca-certificates";

/// The same from Alpine's: setup version 1 imported an Alpine rootfs, and its
/// distributions are upgraded where they are.
pub const ALPINE_PACKAGES: &str =
    "docker iptables nftables iproute2 socat ca-certificates util-linux coreutils";

/// Docker's default bridge, away from WSL's own `172.x` subnets.
pub const BRIDGE_CIDR: &str = "10.230.0.1/24";
/// Where user-defined networks get their subnets.
pub const ADDRESS_POOL: &str = "10.231.0.0/16";

/// Docker's socket inside the distribution.
pub const GUEST_SOCKET: &str = "/run/cua/docker.sock";

/// Bumped when the one-time setup changes. An older distribution then runs
/// [`configure_script`] and [`install_script`] again with its disk in place, so
/// both must work on every distribution an earlier version made.
pub const SETUP_VERSION: u32 = 3;

/// The pinned Ubuntu base rootfs for this PC's architecture.
pub fn rootfs_pin() -> Pin {
    if cfg!(target_arch = "aarch64") {
        Pin {
            url: "https://cdimage.ubuntu.com/ubuntu-base/releases/24.04/release/ubuntu-base-24.04.5-base-arm64.tar.gz",
            sha256: "a91d5a93010193712d346d761372b7c9db6dfcf093893161c64ca107f05914f2",
            size: 29_936_675,
        }
    } else {
        Pin {
            url: "https://cdimage.ubuntu.com/ubuntu-base/releases/24.04/release/ubuntu-base-24.04.5-base-amd64.tar.gz",
            sha256: "e77b6f10c2590cef872b33ee9f635a0e3fd1f57fb074c0e52b5c7f56147a0c86",
            size: 30_028_293,
        }
    }
}

/// What setting up writes under the cua home: the rootfs, the distribution's
/// disk (a sparse VHDX that grows with images and Spaces) and Docker's
/// packages. The guard keeps `CUA_DISK_MIN_FREE` (5 GiB) free on top.
pub const SETUP_DISK_BYTES: u64 = 2 << 30;

/// A warning for the drive holding the runtime's disk (a sparse VHDX that
/// grows with the images and Spaces in it): `None` while it has more than the
/// warning threshold free (`CUA_DISK_WARN_FREE`, default 10 GiB), else how much
/// is left and what to do. Nothing is refused here; a create that would leave
/// less than `CUA_DISK_MIN_FREE` is refused by the setup and image-pull guards.
pub fn low_space_note(volume: &std::path::Path) -> Option<String> {
    let cfg = crate::disk::CacheConfig::load();
    let avail = crate::disk::space(volume).ok()?.available;
    low_space_message(avail, cfg.min_free, cfg.warn_free, volume)
}

fn low_space_message(
    avail: u64,
    min_free: u64,
    warn_free: u64,
    volume: &std::path::Path,
) -> Option<String> {
    use crate::disk::format_size;
    if avail >= warn_free.max(min_free) {
        return None;
    }
    let level = if avail < min_free {
        "below what cua keeps free: new Linux Spaces and image pulls are refused"
    } else {
        "getting low"
    };
    Some(format!(
        "low disk space: {} free on {} ({level}); remove Spaces you do not use or run `cua cache prune`",
        format_size(avail),
        volume.display()
    ))
}

/// What the first Linux Space downloads: the rootfs and about 120 MB of packages.
pub fn first_use_download() -> u64 {
    rootfs_pin().size + (120 << 20)
}

/// Eight hex digits of the cua home's digest: what tells homes apart.
fn tag_of(home: &str) -> String {
    let d = Sha256::digest(home.trim_end_matches(['\\', '/']).to_lowercase().as_bytes());
    d.iter().take(4).map(|b| format!("{b:02x}")).collect()
}

/// This home's tag.
pub fn tag() -> String {
    tag_of(&host::cua_home().to_string_lossy())
}

/// Every distribution cua creates starts with this.
pub const DISTRO_PREFIX: &str = "cua-runtime-";

/// This home's distribution.
pub fn distro() -> String {
    format!("{DISTRO_PREFIX}{}", tag())
}

/// The named pipe the engine is served at.
pub fn pipe_name() -> String {
    format!(r"\\.\pipe\cua-engine-{}", tag())
}

/// The pipe as an engine endpoint.
pub fn endpoint() -> String {
    format!("npipe:////./pipe/cua-engine-{}", tag())
}

/// Where the distribution's disk lives.
pub fn install_dir() -> PathBuf {
    super::root().join("wsl")
}

/// How far this home's setup got.
pub fn state() -> State {
    record_in(&install_dir(), &distro()).state()
}

/// WSL keeps an imported distribution's disk as `ext4.vhdx` in the folder it was
/// imported to.
fn record_in(dir: &std::path::Path, name: &str) -> Record {
    Record::new(dir, name, dir.join("disk").join("ext4.vhdx"), SETUP_VERSION)
}

// ---------------------------------------------------------------------------
// Talking to wsl.exe
// ---------------------------------------------------------------------------

/// What a `wsl.exe` call printed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WslOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl WslOutput {
    pub fn ok(&self) -> bool {
        self.code == 0
    }

    /// Everything it printed, trimmed.
    pub fn text(&self) -> String {
        format!("{}\n{}", self.stdout.trim(), self.stderr.trim())
            .trim()
            .to_string()
    }
}

/// Runs `wsl.exe` (a fake in tests).
#[async_trait]
pub trait Wsl: Send + Sync {
    /// `wsl.exe <args>`, killed after `secs`.
    async fn run(&self, args: &[String], secs: u64) -> std::io::Result<WslOutput>;

    /// The distributions in this user's registry (`Lxss`), where WSL keeps
    /// them, whatever their state.
    fn registry(&self) -> std::io::Result<Vec<String>>;
}

/// The real `wsl.exe`.
pub struct WslExe;

/// `wsl.exe` prints its own messages in UTF-16LE (or UTF-8 with
/// `WSL_UTF8=1`); what a Linux program prints is UTF-8.
pub fn decode(bytes: &[u8]) -> String {
    let utf16 = bytes.len() >= 2 && (bytes[1] == 0 || bytes[..2] == [0xff, 0xfe]);
    let s = if utf16 {
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    s.trim_start_matches('\u{feff}')
        .replace(['\r', '\0'], "")
        .to_string()
}

#[async_trait]
impl Wsl for WslExe {
    async fn run(&self, args: &[String], secs: u64) -> std::io::Result<WslOutput> {
        let mut c = tokio::process::Command::new("wsl.exe");
        c.args(args)
            .env("WSL_UTF8", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        c.creation_flags(CREATE_NO_WINDOW);
        let child = c.spawn()?;
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(secs),
            child.wait_with_output(),
        )
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("wsl.exe {} took longer than {secs} s", args.join(" ")),
            )
        })??;
        Ok(WslOutput {
            code: out.status.code().unwrap_or(-1),
            stdout: decode(&out.stdout),
            stderr: decode(&out.stderr),
        })
    }

    fn registry(&self) -> std::io::Result<Vec<String>> {
        #[cfg(windows)]
        {
            lxss_names()
        }
        #[cfg(not(windows))]
        {
            Err(std::io::ErrorKind::Unsupported.into())
        }
    }
}

/// The `DistributionName` of every key under `Lxss`. No such key: WSL never
/// registered one for this user.
#[cfg(windows)]
fn lxss_names() -> std::io::Result<Vec<String>> {
    use windows_sys::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS,
    };
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW, RegGetValueW,
        RegOpenKeyExW,
    };
    struct Key(HKEY);
    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: opened below and closed once.
            unsafe { RegCloseKey(self.0) };
        }
    }
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let failed = |code: u32| std::io::Error::from_raw_os_error(code as i32);
    let path = wide(r"Software\Microsoft\Windows\CurrentVersion\Lxss");
    let value = wide("DistributionName");
    let mut raw: HKEY = std::ptr::null_mut();
    // SAFETY: `path` ends with a NUL and `raw` outlives the call.
    match unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, KEY_READ, &mut raw) } {
        ERROR_SUCCESS => {}
        ERROR_FILE_NOT_FOUND => return Ok(vec![]),
        e => return Err(failed(e)),
    }
    let key = Key(raw);
    let mut names = Vec::new();
    for i in 0.. {
        // A key's name has at most 255 characters.
        let mut sub = [0u16; 256];
        let mut len = sub.len() as u32;
        // SAFETY: `len` is the room in `sub`; the other outputs are not asked for.
        let r = unsafe {
            RegEnumKeyExW(
                key.0,
                i,
                sub.as_mut_ptr(),
                &mut len,
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        match r {
            ERROR_SUCCESS => {}
            ERROR_NO_MORE_ITEMS => break,
            e => return Err(failed(e)),
        }
        let mut name = [0u16; 512];
        let mut bytes = std::mem::size_of_val(&name) as u32;
        // SAFETY: both strings end with a NUL (RegEnumKeyExW wrote one in `sub`),
        // and `bytes` is the room in `name`.
        let r = unsafe {
            RegGetValueW(
                key.0,
                sub.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                name.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        match r {
            ERROR_SUCCESS => {
                let end = name.iter().position(|c| *c == 0).unwrap_or(name.len());
                names.push(String::from_utf16_lossy(&name[..end]));
            }
            // Not a distribution's key.
            ERROR_FILE_NOT_FOUND => {}
            e => return Err(failed(e)),
        }
    }
    Ok(names)
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
#[cfg(windows)]
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

/// Runs `program` as root in `distro` (`wsl.exe -d <distro> -u root --exec`).
pub async fn run_in(
    wsl: &dyn Wsl,
    distro: &str,
    program: &[&str],
    secs: u64,
) -> std::io::Result<WslOutput> {
    wsl.run(&exec_args(distro, program), secs).await
}

/// `wsl.exe -d <distro> -u root --exec <program> <args...>`.
fn exec_args(distro: &str, program: &[&str]) -> Vec<String> {
    let mut v = args(&["-d", distro, "-u", "root", "--exec"]);
    v.extend(program.iter().map(|s| s.to_string()));
    v
}

// ---------------------------------------------------------------------------
// What is there
// ---------------------------------------------------------------------------

/// What `doctor` and `ensure` find out about WSL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Probe {
    /// WSL is not installed or not usable: what to do about it.
    Unavailable(String),
    /// WSL answers.
    Available {
        /// This home's distribution is registered.
        distro: bool,
    },
}

/// Why `wsl.exe` is not usable, in the user's words.
pub const NOT_INSTALLED: &str = "Windows Subsystem for Linux (WSL 2) is not installed. \
Cua Spaces runs Linux Spaces in its own small WSL 2 distribution, which needs it: open \
PowerShell as an administrator and run `wsl --install --no-distribution`, restart, and \
try again";

/// Looks at WSL and this home's distribution (starts nothing).
pub async fn probe(wsl: &dyn Wsl) -> Probe {
    match wsl.run(&args(&["--version"]), 20).await {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Probe::Unavailable(NOT_INSTALLED.into());
        }
        Err(e) => return Probe::Unavailable(format!("wsl.exe did not answer: {e}")),
        Ok(o) if !o.ok() => return Probe::Unavailable(NOT_INSTALLED.into()),
        Ok(_) => {}
    }
    match registration(wsl, &distro()).await {
        Ok(r) => Probe::Available {
            distro: r != Registration::Absent,
        },
        Err(e) => Probe::Unavailable(e),
    }
}

/// Whether WSL has a distribution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Registration {
    /// It is listed.
    Listed,
    /// It is in the registry and not listed: WSL is still importing or removing
    /// it, or was interrupted.
    Hidden,
    /// Neither knows it.
    Absent,
}

/// Asks WSL and the registry about `name`. An error is never "not there".
pub async fn registration(wsl: &dyn Wsl, name: &str) -> std::result::Result<Registration, String> {
    let has = |names: &[String]| names.iter().any(|n| n.eq_ignore_ascii_case(name));
    if has(&list(wsl, false).await?) {
        return Ok(Registration::Listed);
    }
    let known = wsl
        .registry()
        .map_err(|e| format!("could not read WSL's distributions from the registry: {e}"))?;
    Ok(if has(&known) {
        Registration::Hidden
    } else {
        Registration::Absent
    })
}

/// Registered (or, with `running`, running) distribution names. A PC with
/// none registered says so with a failing exit code: that alone is an empty
/// list ([`none_registered`]), every other failure is an error.
pub async fn list(wsl: &dyn Wsl, running: bool) -> std::result::Result<Vec<String>, String> {
    let mut a = args(&["-l", "-q"]);
    if running {
        a.insert(1, "--running".into());
    }
    let o = wsl
        .run(&a, 30)
        .await
        .map_err(|e| format!("wsl.exe did not answer: {e}"))?;
    if !o.ok() {
        let text = o.text();
        if !running && none_registered(&text) && wsl.registry().is_ok_and(|names| names.is_empty())
        {
            return Ok(vec![]);
        }
        return Err(classify_failure(&text).unwrap_or_else(|| {
            format!(
                "wsl.exe could not list its distributions (exit {}): {}",
                o.code,
                last_lines(&text, 6)
            )
        }));
    }
    Ok(o.stdout
        .lines()
        .map(|l| l.trim().trim_end_matches("(Default)").trim().to_string())
        .filter(|l| !l.is_empty())
        .collect())
}

/// Whether a failed `wsl.exe -l` can mean that no distribution is registered.
/// The sentence is in Windows' language, so any that names no error may be it:
/// the registry, which [`list`] asks too, decides.
fn none_registered(text: &str) -> bool {
    let t = text.to_lowercase();
    if t.contains("no installed distributions") || t.contains("wsl_e_default_distro_not_found") {
        return true;
    }
    let names_an_error = ["0x8", "error", "wsl/service", "/e_", "_e_"]
        .iter()
        .any(|w| t.contains(w));
    !t.is_empty() && !names_an_error && classify_failure(text).is_none()
}

/// What the failure of a `wsl.exe` call means for the person, when it is one
/// of the known ways a PC cannot run WSL 2; `None` for anything else.
pub fn classify_failure(output: &str) -> Option<String> {
    let o = output.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| o.contains(w));
    if has(&[
        "0x80370102",
        "virtualization is not enabled",
        "virtualization must be enabled",
        "enable virtualization",
        "bios",
    ]) {
        Some(
            "Virtualization is turned off on this PC. Restart into the BIOS/UEFI setup, turn on \
             Intel Virtualization Technology (VT-x) or AMD SVM Mode, start Windows, and try \
             again. (If this is a virtual machine, turn on nested virtualization for it.)"
                .into(),
        )
    } else if has(&["0x80370114", "virtual machine platform", "0x80370102"]) {
        Some(
            "The Windows feature Virtual Machine Platform is off. In PowerShell as an \
             administrator run `wsl --install --no-distribution` (or `dism.exe /online \
             /enable-feature /featurename:VirtualMachinePlatform /all /norestart`), restart, \
             and try again."
                .into(),
        )
    } else if has(&[
        "0x8007019e",
        "optional component is not enabled",
        "subsystem for linux optional",
    ]) {
        Some(
            "The Windows feature Windows Subsystem for Linux is off. In PowerShell as an \
             administrator run `wsl --install --no-distribution`, restart, and try again."
                .into(),
        )
    } else if has(&["kernel update", "wsl --update", "0x800701bc"]) {
        Some(
            "WSL 2 needs its kernel updated: run `wsl --update` in PowerShell, then try again."
                .into(),
        )
    } else if has(&["0x80070003", "0x80070002", "0x8007023e"]) {
        Some(format!(
            "Windows could not create the runtime's disk under {}: check that the drive exists \
             and has room, then try again.",
            install_dir().display()
        ))
    } else {
        None
    }
}

/// An error for a failed `wsl.exe` step: the known cause, else its output.
fn failed(step: &str, out: &WslOutput) -> VmmError {
    let text = out.text();
    match classify_failure(&text) {
        Some(why) => VmmError::other(format!(
            "the built-in Linux runtime cannot be set up: {why}"
        )),
        None => VmmError::other(format!(
            "the built-in Linux runtime: {step} failed (exit {}): {}",
            out.code,
            last_lines(&text, 6)
        )),
    }
}

fn last_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join(" | ")
}

// ---------------------------------------------------------------------------
// The one-time setup
// ---------------------------------------------------------------------------

/// `/etc/wsl.conf`: no Windows drives, no Windows interop, no systemd.
pub const WSL_CONF: &str = "[automount]\nenabled=false\nmountFsTab=false\n\n[interop]\nenabled=false\nappendWindowsPath=false\n\n[boot]\nsystemd=false\n\n[user]\ndefault=root\n";

/// Docker's `daemon.json`.
pub fn daemon_json() -> String {
    format!(
        "{{\"bip\":\"{BRIDGE_CIDR}\",\"default-address-pools\":[{{\"base\":\"{ADDRESS_POOL}\",\"size\":24}}],\"log-driver\":\"local\",\"log-opts\":{{\"max-size\":\"20m\",\"max-file\":\"3\"}}}}"
    )
}

/// Run in the new distribution, as root: its configuration.
pub fn configure_script() -> String {
    format!(
        "set -e\nprintf '%s' '{}' > /etc/wsl.conf\nmkdir -p /etc/docker\nprintf '%s' '{}' > /etc/docker/daemon.json\nsync\n",
        WSL_CONF,
        daemon_json()
    )
}

/// Run in the distribution, as root, after it restarted with its configuration.
/// It also runs in a distribution that has Docker and Spaces, or in which an
/// earlier run was cut off halfway through a package.
pub fn install_script() -> String {
    format!(
        "set -e\n\
         printf '#!/bin/sh\\nexit 101\\n' > /usr/sbin/policy-rc.d\n\
         chmod +x /usr/sbin/policy-rc.d\n\
         if command -v apt-get >/dev/null; then\n\
         export DEBIAN_FRONTEND=noninteractive\n\
         dpkg --configure -a\n\
         apt-get update\n\
         apt-get install -y --fix-broken\n\
         apt-get install -y --no-install-recommends {PACKAGES}\n\
         else\n\
         apk add --no-cache {ALPINE_PACKAGES}\n\
         fi\n\
         {HELPER_CHECK}\n\
         docker --version >/dev/null\n\
         printf 'cua-runtime setup {SETUP_VERSION}\\n' > /etc/cua-runtime\n"
    )
}

/// What the engine helper needs of the engine's Linux (`container::snapshot`
/// bind-mounts `/` at `/host`, starts `sh` with `sleep` from `PATH` and runs
/// `chroot`; `container::egress` runs `ip`, `nsenter` and `nft` in it):
/// setup fails with a clear message instead of every later create doing so.
pub const HELPER_CHECK: &str = "command -v sh >/dev/null && command -v sleep >/dev/null && command -v chroot >/dev/null && command -v nft >/dev/null && command -v nsenter >/dev/null && command -v ip >/dev/null || { echo 'the runtime image lacks sh, sleep, chroot, nft, nsenter or ip' >&2; exit 1; }";

/// Docker's own log in the distribution. It is on the runtime's disk, which
/// grows on the user's drive, so it is kept to [`LOG_CAP`].
const DOCKERD_LOG: &str = "/var/log/dockerd.log";
/// Past this size the log's end is kept as `dockerd.log.1` (at most this much)
/// and the log starts over. Between two looks it can pass the cap by what Docker
/// prints in [`LOG_CHECK_SECS`].
const LOG_CAP: u64 = 10 << 20;
/// How often the running engine's log is looked at.
const LOG_CHECK_SECS: u32 = 30;

/// The program that is the engine: Docker's daemon on [`GUEST_SOCKET`].
fn dockerd_script() -> String {
    format!(
        "mkdir -p /run/cua\n{}",
        logged_script(
            "dockerd --host=unix:///run/cua/docker.sock --pidfile=/run/cua/dockerd.pid",
            DOCKERD_LOG,
            LOG_CAP,
            LOG_CHECK_SECS,
        )
    )
}

/// Becomes `program`, appending what it prints to `log`, which is rotated past
/// `cap` bytes: before `program` starts (an earlier version left it to grow) and
/// every `secs` while it runs. The log is copied and truncated, as `logrotate`'s
/// `copytruncate` does: `program` keeps its open file, and appending (`>>`)
/// makes it go on at the start. The watcher ends with `program`, which has this
/// shell's process id (`$$`).
fn logged_script(program: &str, log: &str, cap: u64, secs: u32) -> String {
    format!(
        "rotate() {{ [ -f {log} ] && [ $(wc -c < {log}) -gt {cap} ] || return 0; \
         tail -c {cap} {log} > {log}.1; : > {log}; }}\n\
         rotate\n\
         while sleep {secs} && kill -0 $$; do rotate; done </dev/null >/dev/null 2>&1 &\n\
         exec {program} >>{log} 2>&1"
    )
}

/// Docker answers in the distribution.
pub async fn engine_answers(wsl: &dyn Wsl, distro: &str) -> bool {
    let a = exec_args(
        distro,
        &[
            "docker",
            "-H",
            "unix:///run/cua/docker.sock",
            "version",
            "--format",
            "{{.Server.Version}}",
        ],
    );
    matches!(wsl.run(&a, 20).await, Ok(o) if o.ok() && !o.stdout.trim().is_empty())
}

/// Brings the distribution `name` in `dir` to [`SETUP_VERSION`]: nothing when it
/// is, the setup steps again when it is older or its marker is missing (its disk
/// stays), an import of the file `rootfs` gets when there is none.
#[cfg(feature = "lume")]
pub async fn set_up<F, Fut>(
    wsl: &dyn Wsl,
    name: &str,
    dir: &std::path::Path,
    rootfs: F,
    report: &(dyn Fn(&str, f64) + Sync),
) -> Result<()>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<PathBuf>>,
{
    let record = record_in(dir, name);
    let there = registration(wsl, name).await.map_err(unknown)?;
    match record.next(there != Registration::Absent) {
        Next::Start => return Ok(()),
        Next::Upgrade => {
            upgrade(wsl, name, &record, there, report).await?;
            tracing::info!("built-in Linux runtime (WSL) is upgraded");
            return Ok(());
        }
        Next::Orphaned => return Err(orphaned(name, &record)),
        Next::Discard => discard_unfinished(wsl, name, &record).await?,
        Next::Create => {}
    }
    provision(wsl, name, dir, &rootfs().await?, report).await?;
    tracing::info!("built-in Linux runtime (WSL) is set up");
    Ok(())
}

/// WSL did not say what is there, so nothing is touched.
#[cfg(feature = "lume")]
fn unknown(why: String) -> VmmError {
    VmmError::other(format!(
        "the built-in Linux runtime cannot be set up: {why}"
    ))
}

#[cfg(feature = "lume")]
fn orphaned(name: &str, record: &Record) -> VmmError {
    record.orphaned(&format!(
        "Run `wsl --import-in-place {name} \"{}\"` to use it again",
        record.disk().display()
    ))
}

/// Runs the setup steps again in the distribution that is there. A failure
/// leaves its disk and its marker as they were, so the next start tries again.
#[cfg(feature = "lume")]
async fn upgrade(
    wsl: &dyn Wsl,
    name: &str,
    record: &Record,
    there: Registration,
    report: &(dyn Fn(&str, f64) + Sync),
) -> Result<()> {
    if there == Registration::Hidden {
        return Err(unknown(format!(
            "WSL has {name} registered but does not list it (it may still be working on it); \
             run `wsl --shutdown` and try again"
        )));
    }
    stop_serving();
    let done = async {
        install(wsl, name, report).await?;
        record.complete()
    };
    done.await.map_err(|e| {
        VmmError::other(format!(
            "{e} (the runtime's disk and the Spaces on it are kept)"
        ))
    })
}

/// Deletes what a first setup that did not finish left: its distribution, its
/// disk and its record.
#[cfg(feature = "lume")]
async fn discard_unfinished(wsl: &dyn Wsl, name: &str, record: &Record) -> Result<()> {
    if registration(wsl, name).await.map_err(unknown)? != Registration::Absent {
        record.check_unfinished()?;
        unregister(wsl, name).await?;
    }
    record.discard_files(&[])?;
    if let Some(folder) = record.disk().parent() {
        // Stays when something else is in it.
        let _ = std::fs::remove_dir(folder);
    }
    Ok(())
}

/// Imports the distribution from the rootfs, configures and sets it up. Refused
/// when it is registered or has a disk. A failure removes what this call created;
/// what cannot be removed now stays recorded as unfinished for the next try.
#[cfg(feature = "lume")]
pub async fn provision(
    wsl: &dyn Wsl,
    name: &str,
    dir: &std::path::Path,
    rootfs: &std::path::Path,
    report: &(dyn Fn(&str, f64) + Sync),
) -> Result<()> {
    let record = record_in(dir, name);
    if registration(wsl, name).await.map_err(unknown)? != Registration::Absent {
        return Err(VmmError::other(format!(
            "the Linux runtime {name} is already registered with WSL (its disk is kept)"
        )));
    }
    if record.has_disk() {
        return Err(orphaned(name, &record));
    }
    record.begin()?;
    let built = async {
        let disk = dir.join("disk");
        std::fs::create_dir_all(&disk)?;
        report("Importing the Linux runtime", 0.05);
        let import = wsl
            .run(
                &args(&[
                    "--import",
                    name,
                    &disk.to_string_lossy(),
                    &rootfs.to_string_lossy(),
                    "--version",
                    "2",
                ]),
                300,
            )
            .await
            .map_err(|e| VmmError::other(format!("wsl.exe --import: {e}")))?;
        if !import.ok() {
            return Err(failed("wsl --import", &import));
        }
        install(wsl, name, report).await?;
        record.complete()
    }
    .await;
    if built.is_err()
        && let Err(e) = discard_unfinished(wsl, name, &record).await
    {
        tracing::warn!("cleaning up the built-in Linux runtime's setup: {e}");
    }
    built
}

/// Configures the distribution and installs Docker in it. Safe to run again.
#[cfg(feature = "lume")]
async fn install(wsl: &dyn Wsl, name: &str, report: &(dyn Fn(&str, f64) + Sync)) -> Result<()> {
    report("Configuring the Linux runtime", 0.25);
    let cfg = wsl
        .run(&exec_args(name, &["sh", "-c", &configure_script()]), 120)
        .await
        .map_err(|e| VmmError::other(format!("configuring the runtime: {e}")))?;
    if !cfg.ok() {
        return Err(failed("configuring the distribution", &cfg));
    }
    // wsl.conf is read when the distribution starts.
    terminate(wsl, name).await;
    report("Installing Docker in the Linux runtime", 0.4);
    let inst = wsl
        .run(&exec_args(name, &["sh", "-c", &install_script()]), 900)
        .await
        .map_err(|e| VmmError::other(format!("installing Docker: {e}")))?;
    if !inst.ok() {
        return Err(failed("installing Docker (is the network up?)", &inst));
    }
    Ok(())
}

/// Stops this home's distribution (nothing else).
pub async fn terminate(wsl: &dyn Wsl, name: &str) {
    if name.starts_with(DISTRO_PREFIX) {
        let _ = wsl.run(&args(&["--terminate", name]), 60).await;
    }
}

/// Removes this home's distribution and its disk (nothing else).
pub async fn unregister(wsl: &dyn Wsl, name: &str) -> Result<()> {
    if !name.starts_with(DISTRO_PREFIX) {
        return Err(VmmError::other(format!("{name} is not cua's to remove")));
    }
    let o = wsl
        .run(&args(&["--unregister", name]), 120)
        .await
        .map_err(|e| VmmError::other(format!("wsl.exe --unregister: {e}")))?;
    if !o.ok() {
        return Err(failed("wsl --unregister", &o));
    }
    Ok(())
}

/// Starts Docker in the distribution when it does not answer, and waits for it.
pub async fn start_engine(wsl: &dyn Wsl, name: &str) -> Result<()> {
    if engine_answers(wsl, name).await {
        return Ok(());
    }
    spawn_engine(name)?;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(90);
    loop {
        if engine_answers(wsl, name).await {
            return Ok(());
        }
        if tokio::time::Instant::now() > deadline {
            let log = wsl
                .run(&exec_args(name, &["tail", "-n", "5", DOCKERD_LOG]), 20)
                .await
                .map(|o| last_lines(&o.text(), 5))
                .unwrap_or_default();
            return Err(VmmError::other(format!(
                "the built-in Linux runtime started but Docker did not answer within 90 s: {log}"
            )));
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

/// A hidden `wsl.exe` that is Docker. It outlives this process.
fn spawn_engine(name: &str) -> Result<()> {
    let mut c = std::process::Command::new("wsl.exe");
    c.args(exec_args(name, &["sh", "-c", &dockerd_script()]))
        .env("WSL_UTF8", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        let base = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
        // Out of the parent's job (Electron's, a terminal's), when it allows it.
        if c.creation_flags(base | CREATE_BREAKAWAY_FROM_JOB)
            .spawn()
            .is_ok()
        {
            return Ok(());
        }
        c.creation_flags(base);
    }
    c.spawn()
        .map(drop)
        .map_err(|e| VmmError::other(format!("starting wsl.exe: {e}")))
}

// ---------------------------------------------------------------------------
// The pipe
// ---------------------------------------------------------------------------

/// Whether the engine's pipe is there, served by this process, another one or,
/// on a shared PC, another user's: connecting and serving tell those apart.
pub fn pipe_exists() -> bool {
    #[cfg(windows)]
    {
        crate::winpipe::exists(&pipe_name())
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Stops serving the pipe from this process (the engine is stopping).
pub fn stop_serving() {
    #[cfg(windows)]
    {
        if let Some(h) = SERVING.lock().unwrap_or_else(|e| e.into_inner()).take() {
            h.abort();
        }
    }
}

#[cfg(windows)]
static SERVING: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>> = std::sync::Mutex::new(None);

/// A daemon that restarted finds this home's engine still running (its
/// `wsl.exe` outlives it) and serves the pipe again. Never blocks the caller
/// (a wedged WSL service must not wedge the daemon): the look runs in the
/// background, one at a time, at most every 15 s, and is given 10 s.
pub fn reattach() {
    #[cfg(windows)]
    {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        static BUSY: AtomicBool = AtomicBool::new(false);
        static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
        if !state().exists() {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        {
            let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
            if last.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(15)) {
                return;
            }
            if BUSY.swap(true, SeqCst) {
                return;
            }
            *last = Some(std::time::Instant::now());
        }
        rt.spawn(async {
            let look =
                tokio::time::timeout(std::time::Duration::from_secs(10), list(&WslExe, true)).await;
            if let Ok(Ok(names)) = look
                && names.iter().any(|n| *n == distro())
                && let Err(e) = serve_pipe()
            {
                tracing::warn!("{e}");
            }
            BUSY.store(false, SeqCst);
        });
    }
}

/// The command run for each client of the pipe: it speaks to Docker's socket
/// on its stdin and stdout (a `socat` in the WSL distribution, or an `ssh`
/// into the Hyper-V VM, [`super::hyperv`]).
pub type Dial = Arc<dyn Fn() -> tokio::process::Command + Send + Sync>;

/// [`serve_pipe_with`] for this home's WSL distribution.
pub fn serve_pipe() -> Result<()> {
    serve_pipe_with(Backend::Wsl, wsl_dial(distro()))
}

/// Every client of the pipe is a `socat` in `distro` against Docker's socket.
pub fn wsl_dial(distro: String) -> Dial {
    Arc::new(move || {
        let mut c = tokio::process::Command::new("wsl.exe");
        c.args(exec_args(
            &distro,
            &["socat", "-", &format!("UNIX-CONNECT:{GUEST_SOCKET}")],
        ));
        c.env("WSL_UTF8", "1");
        #[cfg(windows)]
        c.creation_flags(CREATE_NO_WINDOW);
        c
    })
}

/// Serves the pipe of `engine` from this process until it ends or the runtime moves
/// to the other engine (whichever process moves it): every connection runs `dial`'s
/// command against Docker's socket. Nothing is served for an engine the runtime is
/// not on. Another process of this user already serving it is fine; anyone else
/// holding it is an error.
#[cfg_attr(not(windows), allow(unused_variables))]
pub fn serve_pipe_with(engine: Backend, dial: Dial) -> Result<()> {
    #[cfg(windows)]
    {
        use crate::winpipe::{claim_server, create_server};
        if super::is_superseded(engine, &super::root()) {
            return Ok(());
        }
        let mut slot = SERVING.lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().is_some_and(|h| !h.is_finished()) {
            return Ok(());
        }
        let name = pipe_name();
        let first = match claim_server(&name) {
            Ok(Some(s)) => s,
            // Another process of this user serves it.
            Ok(None) => return Ok(()),
            Err(e) => {
                return Err(VmmError::other(format!(
                    "the built-in Linux runtime cannot open its pipe {name}: {e}"
                )));
            }
        };
        let serve = async move {
            let mut server = first;
            loop {
                if server.connect().await.is_err() {
                    break;
                }
                let client = server;
                server = match create_server(&name, false) {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::warn!("the built-in Linux runtime's pipe stopped: {e}");
                        break;
                    }
                };
                tokio::spawn(bridge(client, dial()));
            }
        };
        *slot = Some(tokio::spawn(async move {
            tokio::select! {
                () = serve => {}
                () = super::superseded(engine) => {}
            }
        }));
        Ok(())
    }
    #[cfg(not(windows))]
    {
        Err(VmmError::other(
            "the Windows runtime's pipe only exists on Windows",
        ))
    }
}

/// How many clients of the pipe may be bridged at once: each is a `wsl.exe`
/// (and a `socat`) in the distribution, and a few hundred of them exhausted
/// the WSL service's sockets.
#[cfg(windows)]
const MAX_BRIDGES: usize = 96;

/// How long a bridge lets Docker finish its reply after the client went away (a
/// named pipe has no half-close, so a client that left wants nothing more; the
/// daemon opens ten of these a second, and each lives this long).
const CLOSE_GRACE: std::time::Duration = std::time::Duration::from_millis(200);

/// One client of the pipe to Docker's socket.
#[cfg(windows)]
async fn bridge(
    client: tokio::net::windows::named_pipe::NamedPipeServer,
    command: tokio::process::Command,
) {
    static LIMIT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(MAX_BRIDGES);
    let Ok(Ok(_slot)) =
        tokio::time::timeout(std::time::Duration::from_secs(10), LIMIT.acquire()).await
    else {
        tracing::warn!("the Linux runtime's pipe has {MAX_BRIDGES} connections open; refusing one");
        return;
    };
    bridge_with(client, command).await;
}

/// Runs `command` (it speaks to Docker's socket on its stdin and stdout) for
/// `client` until either side is done, then ends it. `wsl.exe` does not pass
/// the end of its stdin on to the program in the distribution, so a client that
/// went away must not leave it running: that leaked one `wsl.exe` per
/// connection.
pub(crate) async fn bridge_with<C>(client: C, mut command: tokio::process::Command)
where
    C: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin,
{
    use tokio::io::{AsyncWriteExt as _, split};
    command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let Ok(mut child) = command.spawn() else {
        return;
    };
    let (Some(mut to_guest), Some(mut from_guest)) = (child.stdin.take(), child.stdout.take())
    else {
        return;
    };
    let (mut from_client, mut to_client) = split(client);
    let up = async {
        let _ = tokio::io::copy(&mut from_client, &mut to_guest).await;
        let _ = to_guest.shutdown().await;
    };
    let down = async {
        let _ = tokio::io::copy(&mut from_guest, &mut to_client).await;
        let _ = to_client.shutdown().await;
    };
    tokio::pin!(up);
    tokio::pin!(down);
    tokio::select! {
        // Docker closed its side (or the program ended): done.
        _ = &mut down => {}
        // The client is gone: a moment for the reply, then the program ends.
        _ = &mut up => {
            let _ = tokio::time::timeout(CLOSE_GRACE, &mut down).await;
        }
    }
    let _ = child.kill().await;
}

/// Alias for callers that hold the process-wide `WslExe`.
pub fn real() -> Arc<WslExe> {
    Arc::new(WslExe)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A `wsl.exe` that answers from a script and records what it was asked.
    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<String>>,
        answers: Vec<(&'static str, WslOutput)>,
        /// The distributions in the registry; `None`: it cannot be read.
        registry: Option<Vec<String>>,
        /// `wsl.exe -l` does not answer in time.
        hangs: bool,
    }

    impl Fake {
        fn new(answers: Vec<(&'static str, WslOutput)>) -> Self {
            Self {
                answers,
                registry: Some(vec![]),
                ..Self::default()
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    fn out(code: i32, stdout: &str, stderr: &str) -> WslOutput {
        WslOutput {
            code,
            stdout: stdout.into(),
            stderr: stderr.into(),
        }
    }

    #[async_trait]
    impl Wsl for Fake {
        async fn run(&self, args: &[String], _secs: u64) -> std::io::Result<WslOutput> {
            let line = args.join(" ");
            self.calls.lock().unwrap().push(line.clone());
            if self.hangs && line.contains("-l -q") {
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            Ok(self
                .answers
                .iter()
                .find(|(k, _)| line.contains(k))
                .map(|(_, o)| o.clone())
                .unwrap_or_else(|| out(0, "", "")))
        }

        fn registry(&self) -> std::io::Result<Vec<String>> {
            self.registry
                .clone()
                .ok_or_else(|| std::io::ErrorKind::PermissionDenied.into())
        }
    }

    #[test]
    fn utf16_output_of_wsl_exe_is_decoded() {
        let bytes: Vec<u8> = "\u{feff}Ubuntu\r\ndocker-desktop\r\n"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        assert_eq!(decode(&bytes), "Ubuntu\ndocker-desktop\n");
        assert_eq!(decode(b"plain\r\n"), "plain\n");
    }

    #[test]
    fn homes_get_their_own_names_and_pipes() {
        assert_eq!(tag_of(r"C:\Users\a\.cua"), tag_of(r"c:\users\a\.cua\"));
        assert_ne!(tag_of(r"C:\Users\a\.cua"), tag_of(r"C:\Users\a\.cua-local"));
        assert_eq!(tag_of("x").len(), 8);
        assert!(distro().starts_with(DISTRO_PREFIX));
        assert!(pipe_name().starts_with(r"\\.\pipe\cua-engine-"));
        assert!(endpoint().starts_with("npipe:////./pipe/cua-engine-"));
        // Never one of Docker Desktop's.
        assert!(!distro().contains("docker-desktop"));
        assert!(!endpoint().contains("docker_engine"));
    }

    #[test]
    fn the_pins_are_checked_downloads() {
        let p = rootfs_pin();
        assert_eq!(p.sha256.len(), 64);
        assert!(p.url.starts_with("https://"));
        assert!(p.url.contains(BASE_VERSION));
    }

    #[test]
    fn known_wsl_failures_say_what_to_turn_on() {
        let v = classify_failure("WslRegisterDistribution failed with error: 0x80370102").unwrap();
        assert!(v.contains("BIOS"), "{v}");
        let f =
            classify_failure("Please enable the Virtual Machine Platform Windows feature").unwrap();
        assert!(f.contains("Virtual Machine Platform"), "{f}");
        let w = classify_failure("Error: 0x8007019e").unwrap();
        assert!(w.contains("wsl --install"), "{w}");
        assert!(classify_failure("some other failure").is_none());
        // Never tells the user to install Docker.
        for m in [&v, &f, &w] {
            assert!(!m.to_lowercase().contains("install docker"));
        }
    }

    #[tokio::test]
    async fn probe_tells_missing_wsl_from_a_missing_distro() {
        let none = Fake::new(vec![("--version", out(1, "", "invalid option"))]);
        assert_eq!(probe(&none).await, Probe::Unavailable(NOT_INSTALLED.into()));
        let other = Fake::new(vec![("-l -q", out(0, "Ubuntu\ndocker-desktop\n", ""))]);
        assert_eq!(probe(&other).await, Probe::Available { distro: false });
        let ours = Fake::new(vec![(
            "-l -q",
            out(0, &format!("Ubuntu (Default)\n{}\n", distro()), ""),
        )]);
        assert_eq!(probe(&ours).await, Probe::Available { distro: true });
    }

    #[tokio::test]
    async fn only_our_distribution_is_ever_stopped_or_removed() {
        let w = Fake::new(vec![]);
        terminate(&w, "Ubuntu").await;
        assert!(unregister(&w, "docker-desktop").await.is_err());
        assert!(w.calls.lock().unwrap().is_empty());
        terminate(&w, &distro()).await;
        unregister(&w, &distro()).await.unwrap();
        let calls = w.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|c| c.contains(DISTRO_PREFIX)));
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn a_failed_import_names_the_cause_and_cleans_up() {
        let tmp = tempfile::tempdir().unwrap();
        let w = Fake::new(vec![(
            "--import",
            out(
                1,
                "",
                "WslRegisterDistribution failed with error: 0x80370102",
            ),
        )]);
        let rootfs = tmp.path().join("r.tar.gz");
        let e = provision(&w, &distro(), tmp.path(), &rootfs, &|_, _| {})
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("BIOS"), "{e}");
        assert!(!tmp.path().join("disk").exists());
    }

    /// A `wsl.exe` that keeps its distributions, as the real one does: an import
    /// makes `ext4.vhdx`, `--unregister` deletes it.
    #[cfg(feature = "lume")]
    #[derive(Default)]
    struct Machine {
        fake: Fake,
        disk: PathBuf,
        listed: Mutex<Vec<String>>,
        hidden: Mutex<Vec<String>>,
        /// The setup record as it was when the import ran.
        at_import: Mutex<Option<State>>,
    }

    #[cfg(feature = "lume")]
    #[async_trait]
    impl Wsl for Machine {
        async fn run(&self, args: &[String], secs: u64) -> std::io::Result<WslOutput> {
            let o = self.fake.run(args, secs).await?;
            match args[0].as_str() {
                "-l" if o.ok() => {
                    return Ok(out(0, &self.listed.lock().unwrap().join("\n"), ""));
                }
                "--import" => {
                    let dir = self.disk.parent().unwrap().parent().unwrap();
                    *self.at_import.lock().unwrap() = Some(record_in(dir, &args[1]).state());
                    if o.ok() {
                        assert!(!self.disk.exists(), "an import over a disk");
                        std::fs::write(&self.disk, "new")?;
                        self.listed.lock().unwrap().push(args[1].clone());
                    }
                }
                "--unregister" if o.ok() => {
                    self.listed.lock().unwrap().retain(|n| *n != args[1]);
                    self.hidden.lock().unwrap().retain(|n| *n != args[1]);
                    let _ = std::fs::remove_file(&self.disk);
                }
                _ => {}
            }
            Ok(o)
        }

        fn registry(&self) -> std::io::Result<Vec<String>> {
            self.fake.registry()?;
            let mut v = self.listed.lock().unwrap().clone();
            v.extend(self.hidden.lock().unwrap().clone());
            Ok(v)
        }
    }

    #[cfg(feature = "lume")]
    impl Machine {
        fn new(dir: &std::path::Path, answers: Vec<(&'static str, WslOutput)>) -> Self {
            Self {
                fake: Fake::new(answers),
                disk: record_in(dir, &distro()).disk().to_path_buf(),
                ..Self::default()
            }
        }

        /// With this home's distribution registered and Spaces on its disk.
        fn with_spaces(dir: &std::path::Path, answers: Vec<(&'static str, WslOutput)>) -> Self {
            let m = Self::new(dir, answers);
            std::fs::create_dir_all(m.disk.parent().unwrap()).unwrap();
            std::fs::write(&m.disk, "spaces").unwrap();
            m.listed.lock().unwrap().push(distro());
            m
        }

        async fn set_up(&self, dir: &std::path::Path) -> Result<()> {
            let rootfs = dir.join("r.tar.gz");
            set_up(self, &distro(), dir, || async { Ok(rootfs) }, &|_, _| {}).await
        }

        /// Nothing was imported or removed, and the disk is as it was.
        fn assert_disk_kept(&self) {
            assert_eq!(std::fs::read_to_string(&self.disk).unwrap(), "spaces");
            let calls = self.fake.calls();
            assert!(
                !calls
                    .iter()
                    .any(|c| c.contains("--unregister") || c.contains("--import")),
                "{calls:?}"
            );
        }
    }

    #[cfg(feature = "lume")]
    fn mark(dir: &std::path::Path, file: &str, text: &str) {
        std::fs::write(dir.join(file), text).unwrap();
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn an_older_or_unmarked_distribution_is_upgraded_with_its_disk() {
        use super::super::setup::{IN_PROGRESS, MARKER};
        for marker in [None, Some(""), Some("junk"), Some("1"), Some("2\n")] {
            let tmp = tempfile::tempdir().unwrap();
            let m = Machine::with_spaces(tmp.path(), vec![]);
            if let Some(v) = marker {
                mark(tmp.path(), MARKER, v);
                // Left over from the first setup: the marker counts.
                mark(tmp.path(), IN_PROGRESS, &distro());
            }
            m.set_up(tmp.path()).await.unwrap();
            m.assert_disk_kept();
            assert!(m.fake.calls().iter().any(|c| c.contains("apt-get install")));
            let state = record_in(tmp.path(), &distro()).state();
            assert_eq!(state, State::Complete(Some(SETUP_VERSION)), "{marker:?}");
            // Done: the next call only looks.
            let before = m.fake.calls().len();
            m.set_up(tmp.path()).await.unwrap();
            assert_eq!(m.fake.calls().len(), before + 1);
        }
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn a_failed_upgrade_keeps_the_disk_and_the_old_marker() {
        for step in ["wsl.conf", "apt-get install"] {
            let tmp = tempfile::tempdir().unwrap();
            let m = Machine::with_spaces(tmp.path(), vec![(step, out(1, "", "unreachable"))]);
            mark(tmp.path(), super::super::setup::MARKER, "2");
            let e = m.set_up(tmp.path()).await.unwrap_err().to_string();
            assert!(e.contains("unreachable") && e.contains("are kept"), "{e}");
            m.assert_disk_kept();
            let state = record_in(tmp.path(), &distro()).state();
            assert_eq!(state, State::Complete(Some(2)));
        }
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn an_unfinished_first_setup_starts_over() {
        for hidden in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let m = Machine::with_spaces(tmp.path(), vec![]);
            if hidden {
                // WSL was interrupted in the import: only the registry has it.
                let names = std::mem::take(&mut *m.listed.lock().unwrap());
                *m.hidden.lock().unwrap() = names;
            }
            mark(tmp.path(), super::super::setup::IN_PROGRESS, &distro());
            m.set_up(tmp.path()).await.unwrap();
            assert_eq!(std::fs::read_to_string(&m.disk).unwrap(), "new");
            assert_eq!(*m.at_import.lock().unwrap(), Some(State::Unfinished));
            let state = record_in(tmp.path(), &distro()).state();
            assert_eq!(state, State::Complete(Some(SETUP_VERSION)));
        }
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn a_setup_that_cannot_be_cleaned_up_stays_recorded_as_unfinished() {
        let tmp = tempfile::tempdir().unwrap();
        let m = Machine::new(
            tmp.path(),
            vec![
                ("apt-get install", out(1, "", "unreachable")),
                ("--unregister", out(1, "", "busy")),
            ],
        );
        let e = m.set_up(tmp.path()).await.unwrap_err().to_string();
        assert!(e.contains("unreachable"), "{e}");
        let record = record_in(tmp.path(), &distro());
        assert_eq!(record.state(), State::Unfinished);
        assert!(record.has_disk());
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn nothing_is_touched_while_wsl_does_not_say_what_is_there() {
        use super::super::setup::{IN_PROGRESS, MARKER};
        let broken = |m: &mut Machine, how: &str| match how {
            "exit" => m.fake.answers = vec![("-l -q", out(1, "", "Error code: Wsl/E_FAIL"))],
            "silent" => m.fake.answers = vec![("-l -q", out(-1, "", ""))],
            // WSL says none; the registry has it.
            "contradicts" => {
                m.fake.answers = vec![("-l -q", out(-1, "has no installed distributions.", ""))];
            }
            "timeout" => m.fake.hangs = true,
            "registry" => {
                m.listed.lock().unwrap().clear();
                m.fake.registry = None;
            }
            _ => unreachable!(),
        };
        for how in ["exit", "silent", "contradicts", "timeout", "registry"] {
            for file in [None, Some(MARKER), Some(IN_PROGRESS)] {
                let tmp = tempfile::tempdir().unwrap();
                let mut m = Machine::with_spaces(tmp.path(), vec![]);
                broken(&mut m, how);
                if let Some(f) = file {
                    mark(tmp.path(), f, &distro());
                }
                assert!(m.set_up(tmp.path()).await.is_err(), "{how} {file:?}");
                let rootfs = tmp.path().join("r.tar.gz");
                let direct = provision(&m, &distro(), tmp.path(), &rootfs, &|_, _| {}).await;
                assert!(direct.is_err(), "{how} {file:?}");
                m.assert_disk_kept();
            }
        }
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn a_disk_without_a_distribution_is_never_overwritten() {
        for marker in [None, Some("2"), Some("3")] {
            let tmp = tempfile::tempdir().unwrap();
            let m = Machine::with_spaces(tmp.path(), vec![]);
            m.listed.lock().unwrap().clear();
            if let Some(v) = marker {
                mark(tmp.path(), super::super::setup::MARKER, v);
            }
            let rootfs = tmp.path().join("r.tar.gz");
            let direct = provision(&m, &distro(), tmp.path(), &rootfs, &|_, _| {}).await;
            for r in [m.set_up(tmp.path()).await, direct] {
                let e = r.unwrap_err().to_string();
                assert!(e.contains("--import-in-place"), "{e}");
            }
            m.assert_disk_kept();
        }
    }

    #[tokio::test]
    async fn only_a_confirmed_empty_list_is_empty() {
        let none = "Windows Subsystem for Linux has no installed distributions.";
        let german = "F\u{fc}r das Windows-Subsystem f\u{fc}r Linux sind keine Distributionen \
                      installiert.";
        for text in [none, german] {
            let mut w = Fake::new(vec![("-l -q", out(-1, text, ""))]);
            assert_eq!(list(&w, false).await, Ok(vec![]));
            // Nothing running is not the same answer.
            w.answers = vec![("--running", out(-1, text, ""))];
            assert!(list(&w, true).await.is_err());
            w.answers = vec![("-l -q", out(-1, text, ""))];
            w.registry = Some(vec!["Ubuntu".into()]);
            assert!(list(&w, false).await.is_err());
            w.registry = None;
            assert!(list(&w, false).await.is_err());
        }
        for text in [
            "",
            "Catastrophic failure\nError code: Wsl/Service/E_UNEXPECTED",
            "Zugriff verweigert f\u{fc}r 0x80070005",
            "Virtualization is not enabled on this machine.",
        ] {
            let w = Fake::new(vec![("-l -q", out(1, "", text))]);
            assert!(list(&w, false).await.is_err(), "{text}");
        }
        let slow = Fake {
            hangs: true,
            ..Fake::new(vec![])
        };
        assert!(list(&slow, false).await.is_err());
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn a_failed_install_unregisters_only_what_it_imported() {
        let tmp = tempfile::tempdir().unwrap();
        let m = Machine::new(
            tmp.path(),
            vec![(
                "apt-get install",
                out(1, "", "fetch failed: network unreachable"),
            )],
        );
        let e = m.set_up(tmp.path()).await.unwrap_err().to_string();
        assert!(e.contains("network"), "{e}");
        assert!(
            m.fake
                .calls()
                .iter()
                .any(|c| c.starts_with(&format!("--unregister {}", distro())))
        );
        assert!(!m.disk.exists());
        assert_eq!(record_in(tmp.path(), &distro()).state(), State::Empty);
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn setup_configures_before_it_installs_and_marks_the_end() {
        let tmp = tempfile::tempdir().unwrap();
        let w = Fake::new(vec![]);
        provision(
            &w,
            &distro(),
            tmp.path(),
            &tmp.path().join("r.tar.gz"),
            &|_, _| {},
        )
        .await
        .unwrap();
        let calls = w.calls.lock().unwrap().clone();
        let at = |needle: &str| calls.iter().position(|c| c.contains(needle)).unwrap();
        assert!(at("--import") < at("wsl.conf"));
        assert!(at("wsl.conf") < at("--terminate"));
        assert!(at("--terminate") < at("apt-get install"));
        let state = record_in(tmp.path(), &distro()).state();
        assert_eq!(state, State::Complete(Some(SETUP_VERSION)));
    }

    /// The engine helper (`container::snapshot`) resolves `sh`, `sleep` and
    /// `chroot` on `PATH` through `/host`, and `container::egress` runs `nft`,
    /// `nsenter` and `ip` inside it.
    #[test]
    fn the_engine_linux_has_what_the_helper_runs() {
        let s = install_script();
        assert!(s.contains(HELPER_CHECK), "{s}");
        assert!(
            HELPER_CHECK.contains("command -v sh ")
                && HELPER_CHECK.contains("command -v sleep ")
                && HELPER_CHECK.contains("command -v chroot ")
                && HELPER_CHECK.contains("nft")
                && HELPER_CHECK.contains("nsenter")
                && HELPER_CHECK.contains("command -v ip ")
        );
        // Debian's package scripts must not try to start services in a distribution without init.
        assert!(s.contains("policy-rc.d") && s.contains("exit 101"));
        assert!(s.contains("apt-get install -y --no-install-recommends docker.io"));
        // Setup version 1's Alpine distributions are upgraded in place too.
        assert!(s.contains("apk add --no-cache docker "));
        assert!(
            rootfs_pin().url.contains("ubuntu-base"),
            "an Ubuntu rootfs, like the Mac's runtime"
        );
        let helper = include_str!("container/snapshot.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        assert!(
            helper.contains("sleep 3600") && !helper.contains("\"/usr/bin/sleep\""),
            "the helper must resolve sleep on PATH instead of hardcoding /usr/bin/sleep"
        );
    }

    /// A client that closes its end must not leave the bridged program (a
    /// `wsl.exe` that ignores the end of its stdin) running: 600 leaked ones
    /// exhausted the WSL service.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_client_that_goes_away_ends_the_bridged_program() {
        use tokio::io::AsyncWriteExt as _;
        let (mut client, server) = tokio::io::duplex(1024);
        let mut sleeper = tokio::process::Command::new("powershell.exe");
        sleeper.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 120"]);
        let task = tokio::spawn(bridge_with(server, sleeper));
        client
            .write_all(
                b"GET /_ping HTTP/1.1

",
            )
            .await
            .unwrap();
        drop(client);
        let ended = tokio::time::timeout(std::time::Duration::from_secs(5), task).await;
        assert!(ended.is_ok(), "the bridge stayed up after its client left");
    }

    #[test]
    fn a_filling_drive_is_reported_before_it_is_refused() {
        let v = std::path::Path::new("D:/cua");
        let gib = 1u64 << 30;
        assert_eq!(low_space_message(50 * gib, 5 * gib, 10 * gib, v), None);
        let warn = low_space_message(8 * gib, 5 * gib, 10 * gib, v).unwrap();
        assert!(
            warn.contains("8.0 GiB free") && warn.contains("getting low"),
            "{warn}"
        );
        let refuse = low_space_message(2 * gib, 5 * gib, 10 * gib, v).unwrap();
        assert!(
            refuse.contains("refused") && refuse.contains("cua cache prune"),
            "{refuse}"
        );
    }

    #[test]
    fn the_guest_configuration_isolates_the_distribution() {
        let s = configure_script();
        assert!(s.contains("enabled=false"));
        assert!(s.contains("appendWindowsPath=false"));
        let j: serde_json::Value = serde_json::from_str(&daemon_json()).unwrap();
        assert_eq!(j["bip"], BRIDGE_CIDR);
        assert!(!dockerd_script().contains("tcp://"), "no TCP listener");
    }

    #[test]
    fn docker_s_log_is_capped() {
        let s = dockerd_script();
        assert!(s.contains("[ $(wc -c < /var/log/dockerd.log) -gt 10485760 ]"));
        assert!(s.contains("\nexec dockerd --host=unix:///run/cua/docker.sock "));
        assert!(s.ends_with(" >>/var/log/dockerd.log 2>&1"), "{s}");
        // wsl.exe gets it as one argument: nothing in it needs escaping there.
        assert!(!s.contains(['"', '\\']), "{s}");
    }

    #[cfg(unix)]
    fn sh(script: &str) -> std::process::Child {
        std::process::Command::new("sh")
            .args(["-c", script])
            .stdin(std::process::Stdio::null())
            .spawn()
            .unwrap()
    }

    /// An earlier version's log: only its end is kept, and the engine's first
    /// lines go to a new one.
    #[cfg(unix)]
    #[test]
    fn a_log_that_outgrew_its_cap_is_cut_before_the_engine_starts() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("dockerd.log");
        let old = dir.path().join("dockerd.log.1");
        std::fs::write(&log, format!("{}the end", "x".repeat(5000))).unwrap();
        let script = logged_script("echo started", log.to_str().unwrap(), 100, 1);
        assert!(sh(&script).wait().unwrap().success());
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "started\n");
        let kept = std::fs::read_to_string(&old).unwrap();
        assert!(kept.len() == 100 && kept.ends_with("the end"), "{kept}");

        // Below the cap it is appended to.
        assert!(sh(&script).wait().unwrap().success());
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "started\nstarted\n");
    }

    /// An engine that prints for weeks: its log is rotated under it, and it
    /// goes on at the start of the emptied file.
    #[cfg(unix)]
    #[test]
    fn a_running_engine_s_log_is_rotated() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("dockerd.log");
        let old = dir.path().join("dockerd.log.1");
        let go = dir.path().join("go");
        // Prints 400 bytes, waits for the rotation, prints one line and ends.
        let engine = dir.path().join("engine");
        std::fs::write(
            &engine,
            format!(
                "printf '%0400d' 0; while [ ! -e {} ]; do sleep 0.1; done; echo after\n",
                go.display()
            ),
        )
        .unwrap();
        let program = format!("sh {}", engine.display());
        let mut child = sh(&logged_script(&program, log.to_str().unwrap(), 100, 1));
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let len = |p: &std::path::Path| std::fs::metadata(p).map_or(0, |m| m.len());
        while !(len(&old) == 100 && len(&log) == 0) {
            assert!(std::time::Instant::now() < end, "the log was not rotated");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        std::fs::write(&go, "").unwrap();
        assert!(child.wait().unwrap().success());
        // At the start of the file, not after a hole where the old text was.
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "after\n");
    }
}
