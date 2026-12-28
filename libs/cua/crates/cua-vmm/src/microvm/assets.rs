//! What a microVM host needs, and where it comes from: the Firecracker
//! binary (a pinned release), the guest kernel (Firecracker's CI 6.1
//! build, pinned by SHA-256; its arm64 build also boots under
//! Virtualization.framework), the guest init (`cua-microvm-init`, shipped
//! next to `cua`), `pasta` (passt) for unprivileged networking, and
//! `mkfs.ext4` for scratch disks (and `sqfstar` for squashfs bases).
//! A Mac needs `cua-vz` and the network gateway instead ([`super::vz`],
//! [`crate::netgw`]).

use std::path::{Path, PathBuf};

use super::publish::{self, Staged, blocking};
use crate::error::{Result, VmmError};
use crate::host;
use crate::types::Arch;

/// The pinned Firecracker release.
pub const FIRECRACKER_VERSION: &str = "v1.17.0";

/// The release tarball's SHA-256 per architecture.
fn firecracker_sha256(arch: Arch) -> &'static str {
    match arch {
        Arch::X86_64 => "06094a1108ae9e82aa4c23a775aa92758f53f1175d422270d9d6162cb9ade558",
        Arch::Aarch64 => "e351ebe4f7a16b5873bbd51005d2e6767103cff4d5ebc829df2d3f95a93e2256",
    }
}

/// The pinned guest kernel (Firecracker CI's 6.1 configuration: virtio
/// block/net/vsock, squashfs, overlayfs, ext4, VMGenID).
pub const KERNEL_VERSION: &str = "6.1.155";

fn kernel_sha256(arch: Arch) -> &'static str {
    match arch {
        Arch::X86_64 => "e20e46d0c36c55c0d1014eb20576171b3f3d922260d9f792017aeff53af3d4f2",
        Arch::Aarch64 => "e3544b10603acbf3db492cb52e000d22ba202cb4b63b9add027565683e11c591",
    }
}

fn kernel_url(arch: Arch) -> String {
    format!(
        "https://s3.amazonaws.com/spec.ccfc.min/firecracker-ci/v1.15/{}/vmlinux-{KERNEL_VERSION}",
        arch.qemu()
    )
}

fn firecracker_url(arch: Arch) -> String {
    format!(
        "https://github.com/firecracker-microvm/firecracker/releases/download/{FIRECRACKER_VERSION}/firecracker-{FIRECRACKER_VERSION}-{}.tgz",
        arch.qemu()
    )
}

/// Where cua installs its pinned Firecracker. The version is in the name, so
/// a release that pins another one installs it on hosts that have this one.
fn firecracker_path() -> PathBuf {
    host::cua_home()
        .join("bin")
        .join(format!("firecracker-{FIRECRACKER_VERSION}"))
}

/// The release a Firecracker `--version` answer names.
fn release(text: &str) -> Option<[u32; 3]> {
    let version = crate::kinds::version_in(text)?;
    let mut parts = version.split(['.', '-']).map(|p| p.parse().ok());
    Some([
        parts.next()??,
        parts.next()??,
        parts.next().flatten().unwrap_or(0),
    ])
}

/// Whether the Firecracker at `bin` is the pinned release or a later one.
/// Runs `bin --version` once per file.
fn is_current(bin: &Path) -> bool {
    use std::sync::{LazyLock, Mutex};
    type Seen = std::collections::HashMap<(PathBuf, u64, Option<std::time::SystemTime>), bool>;
    static SEEN: LazyLock<Mutex<Seen>> = LazyLock::new(Default::default);

    let Ok(meta) = std::fs::metadata(bin) else {
        return false;
    };
    let key = (bin.to_path_buf(), meta.len(), meta.modified().ok());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    *seen.entry(key).or_insert_with(|| {
        let answer = std::process::Command::new(bin)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .output();
        answer.is_ok_and(|o| {
            o.status.success()
                && release(&String::from_utf8_lossy(&o.stdout))
                    .is_some_and(|v| Some(v) >= release(FIRECRACKER_VERSION))
        })
    })
}

/// The `firecracker` binary: `$CUA_FIRECRACKER`, then (with
/// `runtime.microvm = system`) the installed one, else cua's own pinned
/// release in `~/.cua/bin`, then one on `PATH` that is no older. `None`
/// when the pinned release is still to install, also on a host with only an
/// older one ([`ensure_firecracker`]).
pub fn firecracker_bin() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CUA_FIRECRACKER").map(PathBuf::from)
        && p.is_file()
    {
        return Some(p);
    }
    // `runtime.microvm = system`: the one already installed (its custom
    // path, else the one on PATH), never cua's own.
    if crate::kinds::source(crate::kinds::RuntimeKind::Microvm) == crate::kinds::KindSource::System
    {
        return crate::kinds::system_bin(crate::kinds::RuntimeKind::Microvm);
    }
    let own = firecracker_path();
    if own.is_file() {
        return Some(own);
    }
    host::which("firecracker").filter(|p| is_current(p))
}

/// `pasta` (passt), which gives a microVM its network without root:
/// `$CUA_PASTA`, then `~/.cua/bin`, then `PATH`. passt publishes no
/// versioned static build to pin, so cua does not download it: a host
/// without it gets [`pasta_missing`].
pub fn pasta_bin() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CUA_PASTA").map(PathBuf::from)
        && p.is_file()
    {
        return Some(p);
    }
    let own = host::cua_home().join("bin").join("pasta");
    if own.is_file() {
        return Some(own);
    }
    host::which("pasta")
}

/// The one line a host without passt gets, in the app and the CLI alike.
pub const PASTA_HINT: &str = "microVM Spaces need passt for their network. Install it \
     (Ubuntu and Debian: sudo apt-get install passt; Fedora: sudo dnf install passt), then \
     create the Space again";

/// The error for a host without passt: what to install, never a raw
/// "not found".
pub fn pasta_missing() -> VmmError {
    VmmError::missing("passt", PASTA_HINT)
}

/// The guest init: `$CUA_MICROVM_INIT`, next to the running executable (or
/// in an app bundle's `Contents/Resources`, since a Linux binary cannot sit
/// among a Mac app's signed executables), `~/.cua/bin`, then `PATH`. It
/// must be a static Linux binary.
pub fn init_bin() -> Option<PathBuf> {
    const NAME: &str = "cua-microvm-init";
    if let Some(p) = std::env::var_os("CUA_MICROVM_INIT").map(PathBuf::from)
        && p.is_file()
    {
        return Some(p);
    }
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf))
    {
        for p in [dir.join(NAME), dir.join("../Resources").join(NAME)] {
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let own = host::cua_home().join("bin").join(NAME);
    if own.is_file() {
        return Some(own);
    }
    host::which(NAME)
}

/// Where the kernel is cached.
pub fn kernel_path(root: &Path) -> PathBuf {
    root.join("kernel")
        .join(format!("vmlinux-{KERNEL_VERSION}-{}", Arch::host().qemu()))
}

/// The largest file [`download`] fetches (a kernel or a tool: tens of
/// megabytes).
const MAX_DOWNLOAD: u64 = 1 << 30;

/// Downloads `url` to `dest`, which gets the file `sha256` pins or nothing.
/// A lost or silent connection is tried again from where it was.
pub(super) async fn download(url: &str, dest: &Path, sha256: &str) -> Result<()> {
    if let Some(p) = dest.parent() {
        tokio::fs::create_dir_all(p).await?;
    }
    tracing::info!(url, dest = %dest.display(), "downloading");
    // In a directory of its own: two downloads at once both finish.
    let staged = Staged::dir(dest)?;
    let file = staged.path().join("download");
    crate::fetch::fetch_at_most(
        &crate::fetch::Fetch {
            url,
            bearer: None,
            size: None,
            sha256,
        },
        &file,
        &crate::fetch::Policy {
            attempts: 4,
            ..Default::default()
        },
        MAX_DOWNLOAD,
        &mut |_| {},
    )
    .await
    .map_err(|e| match e {
        crate::fetch::FetchError::Unauthorized => {
            VmmError::other(format!("download {url}: the server refused it"))
        }
        crate::fetch::FetchError::Failed(e) => e,
    })?;
    let dest = dest.to_path_buf();
    blocking(move || {
        host::publish_file(&file, &dest)?;
        drop(staged);
        Ok(())
    })
    .await
}

/// The guest kernel, downloaded (and verified) on first use.
pub async fn ensure_kernel(root: &Path) -> Result<PathBuf> {
    let p = kernel_path(root);
    let arch = Arch::host();
    let kernel = p.clone();
    if blocking(move || Ok(publish::is_pinned(&kernel, kernel_sha256(arch)))).await? {
        return Ok(p);
    }
    crate::progress::report(
        crate::progress::Progress::phase(crate::progress::Phase::Preparing)
            .detail(format!("Downloading the microVM kernel {KERNEL_VERSION}")),
    );
    download(&kernel_url(arch), &p, kernel_sha256(arch)).await?;
    Ok(p)
}

/// The `firecracker` binary, installed on first use: the pinned release
/// into `~/.cua/bin`, as the kernel is fetched, with the create's stage
/// saying so. Only on Linux (macOS microVMs use `cua-vz`).
pub async fn ensure_firecracker() -> Result<PathBuf> {
    ensure_firecracker_with(firecracker_bin, install_firecracker).await
}

/// [`ensure_firecracker`] with the lookup and the installer given (tests).
pub async fn ensure_firecracker_with(
    find: impl Fn() -> Option<PathBuf>,
    install: impl AsyncFnOnce() -> Result<PathBuf>,
) -> Result<PathBuf> {
    if let Some(p) = find() {
        return Ok(p);
    }
    crate::progress::report(
        crate::progress::Progress::phase(crate::progress::Phase::Preparing).detail(format!(
            "Setting up microVMs: installing Firecracker {FIRECRACKER_VERSION}"
        )),
    );
    let bin = install().await?;
    tracing::info!(bin = %bin.display(), "installed Firecracker on first use");
    Ok(bin)
}

/// Installs the pinned Firecracker release into `~/.cua/bin`
/// (`cua runtime setup firecracker`, and the first microVM create).
pub async fn install_firecracker() -> Result<PathBuf> {
    if std::env::consts::OS != "linux" {
        return Err(VmmError::Unsupported {
            backend: "firecracker",
            op: "a host other than Linux (Firecracker needs KVM)",
        });
    }
    let arch = Arch::host();
    let bin = firecracker_path();
    // Unpacked in a directory of its own: two installs at once both finish.
    let staged = Staged::dir(&bin)?;
    let dir = staged.path();
    let tgz = dir.join("release.tgz");
    download(&firecracker_url(arch), &tgz, firecracker_sha256(arch)).await?;
    let member = format!(
        "release-{FIRECRACKER_VERSION}-{a}/firecracker-{FIRECRACKER_VERSION}-{a}",
        a = arch.qemu()
    );
    let out = tokio::process::Command::new("tar")
        .arg("-xzf")
        .arg(&tgz)
        .arg("-C")
        .arg(dir)
        .arg(&member)
        .output()
        .await?;
    if !out.status.success() {
        return Err(VmmError::Command {
            cmd: "tar".into(),
            code: out.status.code(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    let unpacked = dir.join(&member);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&unpacked, std::fs::Permissions::from_mode(0o755))?;
    }
    host::publish_file(&unpacked, &bin)?;
    Ok(bin)
}

pub use crate::auto::MicroVmReport;

/// Inspects the host (read-only).
pub async fn report(root: &Path) -> MicroVmReport {
    let firecracker = firecracker_bin();
    let firecracker_version = match &firecracker {
        Some(b) => host::run(b, &["--version"])
            .await
            .ok()
            .and_then(|s| s.lines().next().map(|l| l.trim().to_string())),
        None => None,
    };
    MicroVmReport {
        kvm: std::env::consts::OS == "linux" && host::kvm_usable().is_ok(),
        firecracker,
        firecracker_version,
        init: init_bin(),
        pasta: pasta_bin(),
        sqfstar: host::which("sqfstar"),
        init_static: init_bin()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| super::rootfs::elf_interpreter(&b))
            .is_some_and(|interp| interp.is_none()),
        mkfs_ext4: host::which("mkfs.ext4"),
        iptables: host::which("iptables"),
        ip: host::which("ip"),
        kernel_cached: kernel_path(root).is_file(),
        userns: userns_allowed(),
    }
}

/// Whether this user may create user namespaces (Ubuntu 24.04 restricts
/// them through AppArmor unless a profile allows the binary).
fn userns_allowed() -> bool {
    if std::env::consts::OS != "linux" {
        return false;
    }
    let read = |p: &str| {
        std::fs::read_to_string(p)
            .map(|s| s.trim().to_string())
            .ok()
    };
    if read("/proc/sys/kernel/unprivileged_userns_clone").as_deref() == Some("0") {
        return false;
    }
    if read("/proc/sys/user/max_user_namespaces").as_deref() == Some("0") {
        return false;
    }
    // AppArmor's restriction applies to binaries without a profile; pasta
    // ships one on Ubuntu, so this only warns.
    true
}

#[cfg(test)]
mod first_use_tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::sync::{Arc, Mutex};

    fn capture() -> (Arc<Mutex<Vec<String>>>, crate::progress::Sink) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        let sink: crate::progress::Sink = Arc::new(move |p: &crate::progress::Progress| {
            s.lock()
                .unwrap()
                .push(format!("{} {}", p.phase.as_str(), p.detail));
        });
        (seen, sink)
    }

    #[tokio::test]
    async fn firecracker_installs_on_first_use_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("firecracker");
        let (seen, sink) = capture();
        let installed = Arc::new(Mutex::new(0));
        let n = installed.clone();
        let b = bin.clone();
        let got = crate::progress::scope(sink, async {
            ensure_firecracker_with(
                || None,
                async move || {
                    *n.lock().unwrap() += 1;
                    std::fs::write(&b, b"#!/bin/sh\n").unwrap();
                    Ok(b.clone())
                },
            )
            .await
        })
        .await
        .unwrap();
        assert_eq!(got, bin);
        assert_eq!(*installed.lock().unwrap(), 1);
        let lines = seen.lock().unwrap().join("\n");
        assert!(lines.contains("installing Firecracker"), "{lines}");
    }

    #[tokio::test]
    async fn an_installed_firecracker_is_used_as_is() {
        let p = PathBuf::from("/opt/fc/firecracker");
        let q = p.clone();
        let got = ensure_firecracker_with(
            move || Some(q.clone()),
            async || -> Result<PathBuf> { panic!("no install when it is there") },
        )
        .await
        .unwrap();
        assert_eq!(got, p);
    }

    /// A release that pins a later Firecracker must reach a host set up by an
    /// earlier one, whose binary has no version in its name.
    #[test]
    fn cuas_own_firecracker_is_named_by_its_version() {
        let p = firecracker_path();
        assert!(p.ends_with(format!("bin/firecracker-{FIRECRACKER_VERSION}")));
    }

    #[cfg(unix)]
    #[test]
    fn an_older_firecracker_on_the_path_is_not_used() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let bin = |name: &str, says: &str| {
            let p = d.path().join(name);
            std::fs::write(&p, format!("#!/bin/sh\n{says}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        assert!(!is_current(&bin("old", "echo Firecracker v1.9.1")));
        assert!(is_current(&bin(
            "pinned",
            &format!("echo Firecracker {FIRECRACKER_VERSION}; echo; echo 'Supported: v9'")
        )));
        assert!(is_current(&bin("later", "echo Firecracker v2.0.0-dev")));
        assert!(!is_current(&bin("silent", "exit 0")));
        assert!(!is_current(&bin(
            "failing",
            "echo Firecracker v9.0.0; exit 1"
        )));
        assert!(!is_current(&d.path().join("missing")));
    }

    /// Answers each connection with the next of `answers`, then hangs up, or
    /// holds the last one open.
    async fn server(answers: Vec<Vec<u8>>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/f", l.local_addr().unwrap());
        tokio::spawn(async move {
            let last = answers.len() - 1;
            for (i, a) in answers.iter().enumerate() {
                let (mut s, _) = l.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf).await;
                let _ = s.write_all(a).await;
                if i == last {
                    let _ = s.read(&mut buf).await;
                }
            }
        });
        url
    }

    #[tokio::test]
    async fn a_download_cut_off_is_resumed() {
        let url = server(vec![
            b"HTTP/1.1 200 OK\r\ncontent-length: 8\r\n\r\nabcd".to_vec(),
            b"HTTP/1.1 206 X\r\ncontent-range: bytes 4-7/8\r\ncontent-length: 4\r\n\r\nefgh"
                .to_vec(),
        ])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join("vmlinux");
        let sha = format!("{:x}", Sha256::digest(b"abcdefgh"));
        download(&url, &to, &sha).await.unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"abcdefgh");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn a_download_of_absurd_size_is_refused_and_leaves_nothing() {
        let url = server(vec![
            b"HTTP/1.1 200 OK\r\ncontent-length: 1099511627776\r\n\r\n".to_vec(),
        ])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join("vmlinux");
        let sha = "0".repeat(64);
        let e = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            download(&url, &to, &sha),
        )
        .await
        .expect("refused at once")
        .unwrap_err();
        assert!(e.to_string().contains("too large"), "{e}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn a_failed_install_is_the_error() {
        let e = ensure_firecracker_with(|| None, async || Err(VmmError::other("offline")))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("offline"), "{e}");
    }
}
