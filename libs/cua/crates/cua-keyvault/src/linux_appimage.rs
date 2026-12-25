// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Mutual first-party verification for Linux AppImage installs.
//!
//! On Linux there is no OS code-signing root of trust. The `.deb` package is
//! trusted because `/opt/Cua Spaces` is root-owned and non-writable by anyone
//! else ([`crate::caller::LINUX_INSTALL_ROOTS`]). An official AppImage runs as
//! an unprivileged user from a read-only FUSE mount (and copies its bundled
//! `cua` into `$XDG_DATA_HOME/cua-spaces/daemon/<build>/cua` so the daemon can
//! outlive the mount), so neither side can ever satisfy `root_protected`.
//!
//! Rather than trusting any path prefix (such as `/tmp/.mount_*`, which any
//! same-user process could populate), Linux packaging stamps a fixed-size,
//! unique sentinel slot inside `resources/native/cua` with the exact byte
//! lengths and SHA-256 digests of its sibling post-fuse Electron bundle files:
//!
//! - `cua-spaces-app` (Electron executable, after `@electron/fuses`)
//! - `resources/app.asar` (Electron app archive; `onlyLoadAppFromAsar` is on)
//! - `resources/native/libcua_spaces_ffi.so`
//! - `resources/native/cua_node_runtime.node`
//!
//! At runtime (production policies only, and never when this process itself
//! lives in a root-protected [`crate::caller::LINUX_INSTALL_ROOTS`] tree):
//!
//! 1. **AppImage client -> daemon:** when this process is an Electron app
//!    running directly inside a verified read-only FUSE mount owned by this
//!    user, it accepts a peer whose running `/proc/<pid>/exe` inode is bit-for-
//!    bit identical (exact size + SHA-256) to its own mounted
//!    `resources/native/cua`.
//! 2. **Sealed AppImage daemon/CLI -> peer:** when this process carries a
//!    sealed bundle pin, it accepts either:
//!    - another process running the exact same executable image as itself
//!      (e.g. the extracted `cua` or `~/.local/bin/cua-spaces`), or
//!    - an Electron executable running directly inside a verified read-only
//!      FUSE mount owned by this user whose `exe`, `app.asar`, `ffi_lib`, and
//!      `node_rt` all match the embedded pin AND whose `resources/native/cua`
//!      matches this process's own executable image (all opened with
//!      `O_NOFOLLOW` on the same `st_dev` as the FUSE mount).
//!
//! Unsealed binaries (dev builds, standalone CLI builds), writable/extracted
//! directories (including `--appimage-extract-and-run` and plain `/tmp/.mount_*`
//! directories), read-only bind-mounts over read-write FUSE superblocks, and
//! peers in a different mount or user namespace (such as `unshare -Urm`) fail
//! closed.
//!
//! ## Threat-model boundary
//!
//! The Linux bundle pin prevents dev, extracted, mismatched-build, and
//! tampered-copy confusion — matching the `.deb` install's same-UID boundary.
//! Because Linux has no OS code-signing root of trust, `os_verified` remains
//! `false`: same-UID `ptrace`, `LD_PRELOAD`, process environment overrides
//! (including `CUA_SPACES_NATIVE_DIR`, intentionally honored for tests and cross
//! builds), and a malicious same-UID FUSE server remain outside Linux's OS
//! boundary. Widening and sensitive Keyvault actions are gated by polkit
//! (`ai.cua.spaces.keyvault`, installed by the `.deb`).

use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path};

use crate::caller::TrustPolicy;
use crate::crypto::ct_eq;

/// Length of the unique magic header that locates the pin slot inside `cua`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const PIN_MAGIC_LEN: usize = 32;
/// XOR mask applied to [`PIN_MAGIC_MASKED`] so the plaintext 32-byte sentinel
/// appears only once in a compiled Linux binary (inside `PIN_SLOT` itself).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const PIN_MAGIC_MASK: u8 = 0x5A;
/// `b"CUA_KEYVAULT_LINUX_BUNDLE_PIN_V1"` XORed byte-wise with `0x5A`.
/// Must match `PIN_MAGIC` in `apps/cua-spaces-desktop/packaging/linux-bundle-pin.cjs`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const PIN_MAGIC_MASKED: [u8; PIN_MAGIC_LEN] = [
    0x19, 0x0F, 0x1B, 0x05, 0x11, 0x1F, 0x03, 0x0C, 0x1B, 0x0F, 0x16, 0x0E, 0x05, 0x16, 0x13, 0x14,
    0x0F, 0x02, 0x05, 0x18, 0x0F, 0x14, 0x1E, 0x16, 0x1F, 0x05, 0x0A, 0x13, 0x14, 0x05, 0x0C, 0x6B,
];

/// Supported pin slot format version.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const PIN_VERSION: u8 = 1;
/// State byte in an unsealed (development / standalone) binary.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const PIN_STATE_UNSEALED: u8 = 0;
/// State byte after the Linux packager stamps all four sibling digests.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const PIN_STATE_SEALED: u8 = 1;
/// Header size: 32-byte magic + 1-byte version + 1-byte state + 2 reserved bytes.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const PIN_HEADER_LEN: usize = 36;
/// Entry size: 8-byte little-endian file length + 32-byte SHA-256 digest.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const PIN_ENTRY_LEN: usize = 40;
/// Total size of the embedded slot (header + 4 bundle file entries).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const PIN_SLOT_SIZE: usize = PIN_HEADER_LEN + 4 * PIN_ENTRY_LEN;

/// Hard upper bound on any single bundle executable or archive we will hash
/// (1 GiB), preventing a hostile FUSE server from triggering unbounded reads.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const MAX_BUNDLE_FILE_BYTES: u64 = 1024 * 1024 * 1024;

/// Allowed Electron executable basenames inside a packaged Linux AppImage.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const APPIMAGE_APP_EXES: &[&str] = &["cua-spaces-app", "cua-spaces"];

/// Exact length and SHA-256 digest of a single bundle file.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PinnedFile {
    pub len: u64,
    pub sha256: [u8; 32],
}

/// The four sibling files pinned inside a packaged Linux `cua` binary.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LinuxBundlePin {
    pub app_exe: PinnedFile,
    pub app_asar: PinnedFile,
    pub ffi_lib: PinnedFile,
    pub node_rt: PinnedFile,
}

/// What this process knows about its own Linux packaging when checking a peer.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SelfRole {
    /// A packaged `cua` daemon/CLI carrying a sealed bundle pin.
    SealedDaemonOrCli {
        own_exe: PinnedFile,
        pin: LinuxBundlePin,
    },
    /// The Electron AppImage running directly inside a verified read-only FUSE
    /// mount owned by this user, carrying its bundled `resources/native/cua`.
    MountedAppImage { bundled_cua: PinnedFile },
    /// Anything else: unsealed dev build, extracted AppImage, `.deb`, etc.
    Other,
}

/// Parses and validates a raw 196-byte bundle pin slot. Returns `None` for an
/// unsealed slot, malformed header, zero/oversized length, or all-zero digest.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_bundle_pin(raw: &[u8]) -> Option<LinuxBundlePin> {
    if raw.len() != PIN_SLOT_SIZE {
        return None;
    }
    for (i, &masked) in PIN_MAGIC_MASKED.iter().enumerate() {
        if raw[i] != (masked ^ PIN_MAGIC_MASK) {
            return None;
        }
    }
    if raw[32] != PIN_VERSION || raw[33] != PIN_STATE_SEALED || raw[34] != 0 || raw[35] != 0 {
        return None;
    }
    let read_entry = |idx: usize| -> Option<PinnedFile> {
        let start = PIN_HEADER_LEN + idx * PIN_ENTRY_LEN;
        let len_bytes: [u8; 8] = raw[start..start + 8].try_into().ok()?;
        let len = u64::from_le_bytes(len_bytes);
        if len == 0 || len > MAX_BUNDLE_FILE_BYTES {
            return None;
        }
        let sha256: [u8; 32] = raw[start + 8..start + PIN_ENTRY_LEN].try_into().ok()?;
        if sha256.iter().all(|&b| b == 0) {
            return None;
        }
        Some(PinnedFile { len, sha256 })
    };
    Some(LinuxBundlePin {
        app_exe: read_entry(0)?,
        app_asar: read_entry(1)?,
        ffi_lib: read_entry(2)?,
        node_rt: read_entry(3)?,
    })
}

/// Builds an unsealed initial slot containing the plaintext magic, version 1,
/// and `PIN_STATE_UNSEALED` (0). Used by `PIN_SLOT` on Linux and unit tests.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const fn initial_pin_slot() -> [u8; PIN_SLOT_SIZE] {
    let mut buf = [0u8; PIN_SLOT_SIZE];
    let mut i = 0;
    while i < PIN_MAGIC_LEN {
        buf[i] = PIN_MAGIC_MASKED[i] ^ PIN_MAGIC_MASK;
        i += 1;
    }
    buf[32] = PIN_VERSION;
    buf[33] = PIN_STATE_UNSEALED;
    buf
}

/// Whether `exe` is a clean absolute path without `.`/`..` and not marked
/// ` (deleted)` by the kernel.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn is_clean_abs_exe(exe: &str) -> bool {
    if exe.is_empty() || exe.ends_with(" (deleted)") {
        return false;
    }
    let path = Path::new(exe);
    path.is_absolute()
        && !path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
}

/// Whether `exe`'s filename is a known Cua Spaces Linux Electron executable.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn is_appimage_app_exe_name(exe: &str) -> bool {
    Path::new(exe)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| APPIMAGE_APP_EXES.contains(&name))
}

/// Whether a directory above a mount point is safe from tampering by other
/// users: root-owned and either non-group/other-writable or sticky (such as
/// `/tmp` and `/var/tmp`), or owned by `ours` and non-group/other-writable
/// (such as `$TMPDIR` under `/run/user/<uid>`). Symlinks are refused.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn is_safe_mount_ancestor(uid: u32, mode: u32, is_symlink: bool, ours: u32) -> bool {
    if is_symlink {
        return false;
    }
    let closed_to_others = (mode & 0o022) == 0;
    let sticky = (mode & 0o1000) != 0;
    if uid == 0 {
        closed_to_others || sticky
    } else {
        uid == ours && closed_to_others
    }
}

/// Unescapes `/proc/self/mountinfo` octal escapes (`\040`, `\011`, `\012`,
/// `\134`, etc.).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn unescape_mountinfo(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && (b'0'..=b'3').contains(&bytes[i + 1])
            && (b'0'..=b'7').contains(&bytes[i + 2])
            && (b'0'..=b'7').contains(&bytes[i + 3])
        {
            let val =
                ((bytes[i + 1] - b'0') << 6) | ((bytes[i + 2] - b'0') << 3) | (bytes[i + 3] - b'0');
            out.push(val);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Whether `mountinfo` shows that the topmost mount at `mount_point` is a
/// read-only FUSE filesystem root (both mount options and superblock options
/// carry `ro`, rejecting read-only bind-mounts over a read-write superblock)
/// mounted by `ours` with device `major:minor`.
///
/// Checking `user_id=<ours>` in `/proc/self/mountinfo` (rather than `st_uid` on
/// files inside the SquashFS) is required because `mksquashfs` records the
/// build-time uid (typically 0 or a CI user) on inodes, whereas the kernel sets
/// `user_id` to the real user who mounted the FUSE filesystem.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn mountinfo_confirms_appimage_fuse(
    mountinfo: &str,
    mount_point: &str,
    major: u32,
    minor: u32,
    ours: u32,
) -> bool {
    if mount_point.is_empty() || mount_point == "/" || !mount_point.starts_with('/') {
        return false;
    }
    let want_dev = format!("{major}:{minor}");
    let want_uid = format!("user_id={ours}");
    let mut last_match: Option<bool> = None;

    for line in mountinfo.lines() {
        let mut fields = line.split(' ');
        let Some(_mount_id) = fields.next() else {
            continue;
        };
        let Some(_parent_id) = fields.next() else {
            continue;
        };
        let Some(dev) = fields.next() else {
            continue;
        };
        let Some(root) = fields.next() else {
            continue;
        };
        let Some(raw_mp) = fields.next() else {
            continue;
        };
        let Some(mount_opts) = fields.next() else {
            continue;
        };
        if unescape_mountinfo(raw_mp) != mount_point {
            continue;
        }
        // Skip zero or more optional fields until the `-` separator.
        let mut found_sep = false;
        for f in fields.by_ref() {
            if f == "-" {
                found_sep = true;
                break;
            }
        }
        if !found_sep {
            last_match = Some(false);
            continue;
        }
        let Some(fstype) = fields.next() else {
            last_match = Some(false);
            continue;
        };
        let Some(_source) = fields.next() else {
            last_match = Some(false);
            continue;
        };
        let Some(super_opts) = fields.next() else {
            last_match = Some(false);
            continue;
        };
        let is_fuse = fstype == "fuse" || fstype.starts_with("fuse.");
        let is_mount_ro = mount_opts.split(',').any(|o| o == "ro");
        let is_super_ro = super_opts.split(',').any(|o| o == "ro");
        let is_ours = super_opts.split(',').any(|o| o == want_uid);
        let ok = dev == want_dev && root == "/" && is_fuse && is_mount_ro && is_super_ro && is_ours;
        // Track the last entry at `mount_point` so an overmount wins.
        last_match = Some(ok);
    }

    last_match.unwrap_or(false)
}

/// Parses the 22nd field (process start time in clock ticks since boot) from a
/// `/proc/<pid>/stat` line, safely skipping `comm` inside the outermost `(...)`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_proc_stat_start_time(stat: &str) -> Option<u64> {
    let after_comm = &stat[stat.rfind(')')? + 1..];
    // Field 3 (state) is index 0 after `)`; field 22 (starttime) is index 19.
    after_comm.split_whitespace().nth(19)?.parse().ok()
}

/// Returns `true` iff both `self` and `pid` resolve identical, non-empty `mnt`
/// and `user` namespace symlink targets via `read_link`.
///
/// Fails closed on any read error, empty target, or mismatch, closing
/// cross-namespace bypasses (such as `unshare -Urm` + `mount --bind`) where a
/// peer's `/proc/<pid>/exe` path would refer to a different mount view than
/// `/proc/self/mountinfo`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn namespaces_match_with<E>(
    pid: i32,
    mut read_link: impl FnMut(&str) -> Result<String, E>,
) -> bool {
    if pid <= 0 {
        return false;
    }
    for ns in ["mnt", "user"] {
        let Ok(ours) = read_link(&format!("/proc/self/ns/{ns}")) else {
            return false;
        };
        let Ok(theirs) = read_link(&format!("/proc/{pid}/ns/{ns}")) else {
            return false;
        };
        if ours.is_empty() || ours != theirs {
            return false;
        }
    }
    true
}

/// What verification step [`evaluate_appimage_first_party`] asks its caller to
/// run against the connected peer.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PeerCheck<'a> {
    /// Confirm the peer's executing binary matches `expected` (exact length + SHA-256).
    File(&'a PinnedFile),
    /// Confirm the peer is an Electron executable inside a verified read-only
    /// FUSE mount matching `pin` and bundling `daemon_self`.
    Bundle {
        peer_exe: &'a str,
        pin: &'a LinuxBundlePin,
        daemon_self: &'a PinnedFile,
    },
}

/// Pure AppImage first-party decision (called only when `policy` is not a test
/// policy and the peer did not already satisfy `linux_first_party`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_appimage_first_party(
    self_exe: &str,
    self_root_protected: bool,
    peer_exe: &str,
    peer_len: u64,
    peer_mode: u32,
    policy: &TrustPolicy,
    role: &SelfRole,
    mut check: impl FnMut(PeerCheck<'_>) -> bool,
) -> bool {
    if policy.is_test_policy {
        return false;
    }
    if !is_clean_abs_exe(self_exe) || !is_clean_abs_exe(peer_exe) {
        return false;
    }
    // A root-protected package install (`.deb`) never loosens its peer check to
    // trust executables outside `LINUX_INSTALL_ROOTS`.
    if crate::caller::linux_first_party(self_exe, policy, |_| self_root_protected) {
        return false;
    }
    if peer_len == 0 || peer_len > MAX_BUNDLE_FILE_BYTES {
        return false;
    }
    if (peer_mode & 0o022) != 0 {
        return false;
    }
    match role {
        SelfRole::SealedDaemonOrCli { own_exe, pin } => {
            if peer_len == own_exe.len && check(PeerCheck::File(own_exe)) {
                return true;
            }
            if peer_len == pin.app_exe.len && is_appimage_app_exe_name(peer_exe) {
                return check(PeerCheck::Bundle {
                    peer_exe,
                    pin,
                    daemon_self: own_exe,
                });
            }
            false
        }
        SelfRole::MountedAppImage { bundled_cua } => {
            peer_len == bundled_cua.len && check(PeerCheck::File(bundled_cua))
        }
        SelfRole::Other => false,
    }
}

/// Streams a seekable file from offset 0 and returns its exact length and
/// SHA-256 digest when `1 <= len <= max_len`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn hash_reader_bounded<R: Read + Seek>(
    reader: &mut R,
    max_len: u64,
) -> Option<PinnedFile> {
    reader.seek(SeekFrom::Start(0)).ok()?;
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        total = total.checked_add(n as u64)?;
        if total > max_len {
            return None;
        }
        ctx.update(&buf[..n]);
    }
    if total == 0 {
        return None;
    }
    let digest = ctx.finish();
    let mut sha256 = [0u8; 32];
    sha256.copy_from_slice(digest.as_ref());
    Some(PinnedFile { len: total, sha256 })
}

/// Returns `true` iff `reader` has exact length `expected.len` and SHA-256
/// digest `expected.sha256` (compared in constant time).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn reader_matches_pinned<R: Read + Seek>(reader: &mut R, expected: &PinnedFile) -> bool {
    if expected.len == 0 || expected.len > MAX_BUNDLE_FILE_BYTES {
        return false;
    }
    hash_reader_bounded(reader, expected.len)
        .is_some_and(|got| got.len == expected.len && ct_eq(&got.sha256, &expected.sha256))
}

/// Bounded FIFO cache of already-verified live peer process instances, keyed by
/// `(pid, start_time, exe_dev, exe_ino, exe_path)`.
///
/// The Keyvault client opens a fresh connection per request (polling every few
/// seconds), while the Electron binary is ~180 MiB. Caching positive matches
/// per process instance avoids re-hashing the bundle on every poll while still
/// forcing full re-verification on any PID reuse (`start_time`), `exec`
/// (`dev`/`ino`/`path`), or AppImage relaunch.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VerifiedPeerKey {
    pub pid: i32,
    pub start_time: u64,
    pub dev: u64,
    pub ino: u64,
    pub path: String,
    pub is_fuse_app: bool,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) struct VerifiedPeerCache {
    cap: usize,
    entries: VecDeque<VerifiedPeerKey>,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl VerifiedPeerCache {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            entries: VecDeque::with_capacity(cap.max(1)),
        }
    }

    pub(crate) fn get(
        &self,
        pid: i32,
        start_time: u64,
        dev: u64,
        ino: u64,
        path: &str,
    ) -> Option<bool> {
        self.entries
            .iter()
            .find(|e| {
                e.pid == pid
                    && e.start_time == start_time
                    && e.dev == dev
                    && e.ino == ino
                    && e.path == path
            })
            .map(|e| e.is_fuse_app)
    }

    pub(crate) fn insert(&mut self, key: VerifiedPeerKey) {
        if let Some(pos) = self.entries.iter().position(|e| {
            e.pid == key.pid
                && e.start_time == key.start_time
                && e.dev == key.dev
                && e.ino == key.ino
                && e.path == key.path
        }) {
            self.entries.remove(pos);
        }
        while self.entries.len() >= self.cap {
            self.entries.pop_front();
        }
        self.entries.push_back(key);
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::cell::UnsafeCell;
    use std::ffi::CString;
    use std::fs::File;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    use std::sync::{Mutex, OnceLock};

    use super::*;

    const PEER_CACHE_CAP: usize = 16;

    #[repr(C)]
    struct PinSlot(UnsafeCell<[u8; PIN_SLOT_SIZE]>);

    // SAFETY: `PIN_SLOT` is never mutated at runtime; the Linux packager stamps
    // it once into the binary image on disk before execution, and all reads use
    // `core::ptr::read_volatile` so LLVM cannot constant-fold the initial bytes.
    unsafe impl Sync for PinSlot {}

    #[used]
    static PIN_SLOT: PinSlot = PinSlot(UnsafeCell::new(initial_pin_slot()));

    pub(super) fn read_embedded_pin() -> Option<LinuxBundlePin> {
        let mut raw = [0u8; PIN_SLOT_SIZE];
        let base = std::hint::black_box(PIN_SLOT.0.get()).cast::<u8>();
        for (i, byte) in raw.iter_mut().enumerate() {
            // SAFETY: `PIN_SLOT` is a `'static` `[u8; PIN_SLOT_SIZE]`, never
            // written at runtime, and `i < PIN_SLOT_SIZE`.
            *byte = unsafe { core::ptr::read_volatile(base.add(i)) };
        }
        parse_bundle_pin(&raw)
    }

    /// Retries a syscall returning a file descriptor while it fails with `EINTR`.
    fn retry_eintr(mut f: impl FnMut() -> libc::c_int) -> libc::c_int {
        loop {
            let rc = f();
            if rc >= 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                return rc;
            }
        }
    }

    fn open_retrying(path: &CString, flags: libc::c_int) -> Option<OwnedFd> {
        // SAFETY: `path` is a valid NUL-terminated string; callers never pass
        // `O_CREAT` or `O_TMPFILE`, so no mode argument is needed.
        let raw = retry_eintr(|| unsafe { libc::open(path.as_ptr(), flags) });
        if raw < 0 {
            return None;
        }
        // SAFETY: `raw` is a newly opened descriptor returned by `open`.
        Some(unsafe { OwnedFd::from_raw_fd(raw) })
    }

    fn openat_retrying(dir_fd: RawFd, name: &CString, flags: libc::c_int) -> Option<OwnedFd> {
        // SAFETY: `dir_fd` is an open directory descriptor, `name` is a valid
        // NUL-terminated string, and callers never pass `O_CREAT` or `O_TMPFILE`.
        let raw = retry_eintr(|| unsafe { libc::openat(dir_fd, name.as_ptr(), flags) });
        if raw < 0 {
            return None;
        }
        // SAFETY: `raw` is a newly opened descriptor returned by `openat`.
        Some(unsafe { OwnedFd::from_raw_fd(raw) })
    }

    pub(crate) fn open_peer_exe(pid: i32) -> Option<File> {
        if pid <= 0 {
            return None;
        }
        let c_path = CString::new(format!("/proc/{pid}/exe")).ok()?;
        let fd = open_retrying(&c_path, libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK)?;
        Some(File::from(fd))
    }

    pub(crate) fn peer_shares_namespaces(pid: i32) -> bool {
        namespaces_match_with(pid, |path| {
            std::fs::read_link(path).and_then(|target| {
                target
                    .into_os_string()
                    .into_string()
                    .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "non-utf8"))
            })
        })
    }

    fn fstat_fd(fd: RawFd) -> Option<libc::stat> {
        // SAFETY: `stat` is a plain C struct; `fstat` writes into it on success.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` is an open file descriptor and `st` is valid for writes.
        if unsafe { libc::fstat(fd, &mut st) } == 0 {
            Some(st)
        } else {
            None
        }
    }

    // `statfs::f_type` / `FUSE_SUPER_MAGIC` and `statvfs::f_flag` / `ST_RDONLY`
    // differ in width/signedness across Linux targets (glibc vs musl, 32 vs 64 bit).
    #[allow(clippy::unnecessary_cast)]
    fn is_fd_ro_fuse(fd: RawFd) -> bool {
        // SAFETY: `statfs` is a plain C struct; `fstatfs` writes into it.
        let mut stfs: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` is an open file descriptor and `stfs` is valid for writes.
        if unsafe { libc::fstatfs(fd, &mut stfs) } != 0 {
            return false;
        }
        if (stfs.f_type as i64) != (libc::FUSE_SUPER_MAGIC as i64) {
            return false;
        }
        // `fstatvfs` exposes the POSIX `f_flag` (`ST_RDONLY`) uniformly across
        // Linux targets in `libc` (unlike `statfs::f_flags`, which is omitted
        // on some architectures).
        // SAFETY: `statvfs` is a plain C struct; `fstatvfs` writes into it.
        let mut stvfs: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` is an open file descriptor and `stvfs` is valid for writes.
        if unsafe { libc::fstatvfs(fd, &mut stvfs) } != 0 {
            return false;
        }
        (stvfs.f_flag as u64) & (libc::ST_RDONLY as u64) != 0
    }

    pub(super) fn open_verified_fuse_mount(
        mount_point: &Path,
        expected_dev: u64,
        ours: u32,
    ) -> Option<OwnedFd> {
        let mp_str = mount_point.to_str()?;
        let parent = mount_point.parent()?;
        for anc in parent.ancestors() {
            let md = std::fs::symlink_metadata(anc).ok()?;
            if !is_safe_mount_ancestor(md.uid(), md.mode(), md.file_type().is_symlink(), ours) {
                return None;
            }
        }
        let c_mp = CString::new(mount_point.as_os_str().as_bytes()).ok()?;
        let flags = libc::O_RDONLY
            | libc::O_DIRECTORY
            | libc::O_NOFOLLOW
            | libc::O_CLOEXEC
            | libc::O_NONBLOCK;
        let fd = open_retrying(&c_mp, flags)?;
        let st = fstat_fd(fd.as_raw_fd())?;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR || st.st_dev != expected_dev {
            return None;
        }
        if !is_fd_ro_fuse(fd.as_raw_fd()) {
            return None;
        }
        let major = libc::major(st.st_dev);
        let minor = libc::minor(st.st_dev);
        let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
        if !mountinfo_confirms_appimage_fuse(&mountinfo, mp_str, major, minor, ours) {
            return None;
        }
        Some(fd)
    }

    fn open_rel_same_dev(
        mount_fd: RawFd,
        mount_dev: u64,
        components: &[&str],
    ) -> Option<(File, libc::stat)> {
        let (leaf, dirs) = components.split_last()?;
        let mut cur_raw = mount_fd;
        let mut _owned: Option<OwnedFd> = None;
        for &dir in dirs {
            let c_name = CString::new(dir).ok()?;
            let flags = libc::O_RDONLY
                | libc::O_DIRECTORY
                | libc::O_NOFOLLOW
                | libc::O_CLOEXEC
                | libc::O_NONBLOCK;
            let next_fd = openat_retrying(cur_raw, &c_name, flags)?;
            let st = fstat_fd(next_fd.as_raw_fd())?;
            if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
                || st.st_dev != mount_dev
                || (st.st_mode & 0o022) != 0
            {
                return None;
            }
            cur_raw = next_fd.as_raw_fd();
            _owned = Some(next_fd);
        }
        let c_leaf = CString::new(*leaf).ok()?;
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
        let file = File::from(openat_retrying(cur_raw, &c_leaf, flags)?);
        let st = fstat_fd(file.as_raw_fd())?;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG
            || st.st_dev != mount_dev
            || (st.st_mode & 0o022) != 0
        {
            return None;
        }
        Some((file, st))
    }

    fn verify_peer_bundle(
        pid: i32,
        peer_exe: &str,
        peer_file: &mut File,
        peer_stat: &libc::stat,
        ours: u32,
        pin: &LinuxBundlePin,
        daemon_self: &PinnedFile,
    ) -> bool {
        if !peer_shares_namespaces(pid) {
            return false;
        }
        let path = Path::new(peer_exe);
        let Some(exe_name) = path.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        let Some(mount_point) = path.parent() else {
            return false;
        };
        if !is_fd_ro_fuse(peer_file.as_raw_fd()) {
            return false;
        }
        let Some(mount_fd) = open_verified_fuse_mount(mount_point, peer_stat.st_dev, ours) else {
            return false;
        };
        // Confirm the mounted entry is the exact same inode the peer executes.
        let Some((_, entry_stat)) =
            open_rel_same_dev(mount_fd.as_raw_fd(), peer_stat.st_dev, &[exe_name])
        else {
            return false;
        };
        if entry_stat.st_dev != peer_stat.st_dev || entry_stat.st_ino != peer_stat.st_ino {
            return false;
        }
        // Open every pinned sibling inside the same FUSE mount and reject any
        // length mismatch before reading a single byte.
        let Some((mut asar_f, asar_st)) = open_rel_same_dev(
            mount_fd.as_raw_fd(),
            peer_stat.st_dev,
            &["resources", "app.asar"],
        ) else {
            return false;
        };
        let Some((mut ffi_f, ffi_st)) = open_rel_same_dev(
            mount_fd.as_raw_fd(),
            peer_stat.st_dev,
            &["resources", "native", "libcua_spaces_ffi.so"],
        ) else {
            return false;
        };
        let Some((mut rt_f, rt_st)) = open_rel_same_dev(
            mount_fd.as_raw_fd(),
            peer_stat.st_dev,
            &["resources", "native", "cua_node_runtime.node"],
        ) else {
            return false;
        };
        let Some((mut cua_f, cua_st)) = open_rel_same_dev(
            mount_fd.as_raw_fd(),
            peer_stat.st_dev,
            &["resources", "native", "cua"],
        ) else {
            return false;
        };
        let size_ok = |st: &libc::stat, want: u64| u64::try_from(st.st_size).ok() == Some(want);
        if !size_ok(peer_stat, pin.app_exe.len)
            || !size_ok(&asar_st, pin.app_asar.len)
            || !size_ok(&ffi_st, pin.ffi_lib.len)
            || !size_ok(&rt_st, pin.node_rt.len)
            || !size_ok(&cua_st, daemon_self.len)
        {
            return false;
        }
        // Hash smaller files first so mismatches fail quickly.
        reader_matches_pinned(&mut rt_f, &pin.node_rt)
            && reader_matches_pinned(&mut asar_f, &pin.app_asar)
            && reader_matches_pinned(&mut ffi_f, &pin.ffi_lib)
            && reader_matches_pinned(&mut cua_f, daemon_self)
            && reader_matches_pinned(peer_file, &pin.app_exe)
    }

    fn compute_self_info(
        ours: u32,
        root_protected: &dyn Fn(&Path) -> bool,
    ) -> Option<(String, SelfRole)> {
        let exe_before = std::fs::read_link("/proc/self/exe").ok()?;
        let exe_str = exe_before.to_str()?.to_string();
        if !is_clean_abs_exe(&exe_str) {
            return None;
        }
        // A root-protected package install (`.deb`) never uses AppImage
        // verification, so avoid opening or hashing its own binary.
        if crate::caller::linux_first_party(&exe_str, &TrustPolicy::production(), root_protected) {
            return Some((exe_str, SelfRole::Other));
        }
        let mut self_file = File::open("/proc/self/exe").ok()?;
        let exe_after = std::fs::read_link("/proc/self/exe").ok()?;
        if exe_before != exe_after {
            return None;
        }
        let self_stat = fstat_fd(self_file.as_raw_fd())?;
        if (self_stat.st_mode & libc::S_IFMT) != libc::S_IFREG || (self_stat.st_mode & 0o022) != 0 {
            return None;
        }
        if let Some(pin) = read_embedded_pin() {
            let own_exe = hash_reader_bounded(&mut self_file, MAX_BUNDLE_FILE_BYTES)?;
            return Some((exe_str, SelfRole::SealedDaemonOrCli { own_exe, pin }));
        }
        if is_appimage_app_exe_name(&exe_str) && is_fd_ro_fuse(self_file.as_raw_fd()) {
            let mount_point = Path::new(&exe_str).parent()?;
            let mount_fd = open_verified_fuse_mount(mount_point, self_stat.st_dev, ours)?;
            let (mut cua_file, _) = open_rel_same_dev(
                mount_fd.as_raw_fd(),
                self_stat.st_dev,
                &["resources", "native", "cua"],
            )?;
            let bundled_cua = hash_reader_bounded(&mut cua_file, MAX_BUNDLE_FILE_BYTES)?;
            return Some((exe_str, SelfRole::MountedAppImage { bundled_cua }));
        }
        Some((exe_str, SelfRole::Other))
    }

    fn resolve_self_info(
        ours: u32,
        root_protected: &dyn Fn(&Path) -> bool,
    ) -> Option<(String, SelfRole)> {
        // Cache only `Some(...)` so a transient lookup failure (e.g. `EMFILE`)
        // cannot permanently disable AppImage verification for this process.
        static SELF_INFO: OnceLock<(String, SelfRole)> = OnceLock::new();
        if let Some(info) = SELF_INFO.get() {
            return Some(info.clone());
        }
        let info = compute_self_info(ours, root_protected)?;
        let _ = SELF_INFO.set(info.clone());
        Some(SELF_INFO.get().cloned().unwrap_or(info))
    }

    /// Whether this process can participate in AppImage peer verification.
    ///
    /// Returns `false` for test policies, root-protected installs (`.deb`),
    /// unsealed/extracted builds (`SelfRole::Other`), and transient probe
    /// failures, letting [`crate::caller`] skip opening an untrusted peer's
    /// `/proc/<pid>/exe`.
    pub(crate) fn self_can_verify_appimage(
        ours: u32,
        policy: &TrustPolicy,
        root_protected: impl Fn(&Path) -> bool,
    ) -> bool {
        if policy.is_test_policy {
            return false;
        }
        let Some((self_exe, role)) = resolve_self_info(ours, &root_protected) else {
            return false;
        };
        !matches!(role, SelfRole::Other)
            && !crate::caller::linux_first_party(&self_exe, policy, &root_protected)
    }

    fn peer_cache() -> &'static Mutex<VerifiedPeerCache> {
        static CACHE: OnceLock<Mutex<VerifiedPeerCache>> = OnceLock::new();
        CACHE.get_or_init(|| Mutex::new(VerifiedPeerCache::new(PEER_CACHE_CAP)))
    }

    pub(crate) fn read_proc_start_time(pid: i32) -> Option<u64> {
        if pid <= 0 {
            return None;
        }
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        parse_proc_stat_start_time(&stat)
    }

    fn pidfd_alive(pidfd: RawFd) -> bool {
        // SAFETY: `pidfd_send_signal` with signal 0 checks liveness/permission
        // without delivering a signal; `info` is null and `flags` is 0.
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                pidfd,
                0 as libc::c_int,
                std::ptr::null::<libc::c_void>(),
                0 as libc::c_uint,
            ) == 0
        }
    }

    fn peer_still_stable(pid: i32, peer_exe: &str, start_time: u64, pidfd: Option<RawFd>) -> bool {
        if let Some(fd) = pidfd
            && !pidfd_alive(fd)
        {
            return false;
        }
        if !peer_shares_namespaces(pid) {
            return false;
        }
        if read_proc_start_time(pid) != Some(start_time) {
            return false;
        }
        std::fs::read_link(format!("/proc/{pid}/exe"))
            .ok()
            .and_then(|p| p.to_str().map(str::to_string))
            .is_some_and(|p| p == peer_exe)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn is_verified_appimage_peer(
        pid: i32,
        ours: u32,
        peer_exe: &str,
        mut peer_file: File,
        start_time: Option<u64>,
        pidfd: Option<RawFd>,
        policy: &TrustPolicy,
        root_protected: impl Fn(&Path) -> bool,
    ) -> bool {
        if pid <= 0 || policy.is_test_policy {
            return false;
        }
        let Some(start_time) = start_time else {
            return false;
        };
        let Some((self_exe, role)) = resolve_self_info(ours, &root_protected) else {
            return false;
        };
        if matches!(role, SelfRole::Other) {
            return false;
        }
        let self_root_protected = root_protected(Path::new(&self_exe));
        if crate::caller::linux_first_party(&self_exe, policy, |_| self_root_protected) {
            return false;
        }
        if !peer_still_stable(pid, peer_exe, start_time, pidfd) {
            return false;
        }
        let Some(peer_stat) = fstat_fd(peer_file.as_raw_fd()) else {
            return false;
        };
        if (peer_stat.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return false;
        }
        let Ok(peer_len) = u64::try_from(peer_stat.st_size) else {
            return false;
        };
        let cached = peer_cache().lock().ok().and_then(|cache| {
            cache.get(
                pid,
                start_time,
                peer_stat.st_dev,
                peer_stat.st_ino,
                peer_exe,
            )
        });
        if let Some(is_fuse_app) = cached {
            if is_fuse_app && !is_fd_ro_fuse(peer_file.as_raw_fd()) {
                return false;
            }
            return peer_still_stable(pid, peer_exe, start_time, pidfd);
        }

        let mut matched_fuse_app = false;
        let matched = evaluate_appimage_first_party(
            &self_exe,
            self_root_protected,
            peer_exe,
            peer_len,
            peer_stat.st_mode,
            policy,
            &role,
            |target| match target {
                PeerCheck::File(expected) => reader_matches_pinned(&mut peer_file, expected),
                PeerCheck::Bundle {
                    peer_exe,
                    pin,
                    daemon_self,
                } => {
                    let ok = verify_peer_bundle(
                        pid,
                        peer_exe,
                        &mut peer_file,
                        &peer_stat,
                        ours,
                        pin,
                        daemon_self,
                    );
                    matched_fuse_app = ok;
                    ok
                }
            },
        );
        if !matched || !peer_still_stable(pid, peer_exe, start_time, pidfd) {
            return false;
        }
        if let Ok(mut cache) = peer_cache().lock() {
            cache.insert(VerifiedPeerKey {
                pid,
                start_time,
                dev: peer_stat.st_dev,
                ino: peer_stat.st_ino,
                path: peer_exe.to_string(),
                is_fuse_app: matched_fuse_app,
            });
        }
        true
    }
}

#[cfg(target_os = "linux")]
pub(crate) use imp::{
    is_verified_appimage_peer, open_peer_exe, peer_shares_namespaces, read_proc_start_time,
    self_can_verify_appimage,
};

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn sample_file(seed: u8, len: u64) -> PinnedFile {
        PinnedFile {
            len,
            sha256: [seed; 32],
        }
    }

    fn sample_pin() -> LinuxBundlePin {
        LinuxBundlePin {
            app_exe: sample_file(0x11, 180_000_000),
            app_asar: sample_file(0x22, 4_000_000),
            ffi_lib: sample_file(0x33, 40_000_000),
            node_rt: sample_file(0x44, 2_000_000),
        }
    }

    fn encode_sealed(pin: &LinuxBundlePin) -> [u8; PIN_SLOT_SIZE] {
        let mut buf = initial_pin_slot();
        buf[33] = PIN_STATE_SEALED;
        for (idx, entry) in [&pin.app_exe, &pin.app_asar, &pin.ffi_lib, &pin.node_rt]
            .into_iter()
            .enumerate()
        {
            let start = PIN_HEADER_LEN + idx * PIN_ENTRY_LEN;
            buf[start..start + 8].copy_from_slice(&entry.len.to_le_bytes());
            buf[start + 8..start + PIN_ENTRY_LEN].copy_from_slice(&entry.sha256);
        }
        buf
    }

    #[test]
    fn initial_slot_carries_expected_magic_and_is_unsealed() {
        let slot = initial_pin_slot();
        assert_eq!(&slot[..32], b"CUA_KEYVAULT_LINUX_BUNDLE_PIN_V1");
        assert_eq!(slot[32], PIN_VERSION);
        assert_eq!(slot[33], PIN_STATE_UNSEALED);
        assert!(parse_bundle_pin(&slot).is_none());
        assert_eq!(PIN_SLOT_SIZE, 196);
    }

    #[test]
    fn parse_bundle_pin_accepts_valid_sealed_and_rejects_corrupt() {
        let pin = sample_pin();
        let valid = encode_sealed(&pin);
        assert_eq!(parse_bundle_pin(&valid), Some(pin.clone()));

        // Wrong slice lengths.
        assert!(parse_bundle_pin(&valid[..PIN_SLOT_SIZE - 1]).is_none());
        let mut too_long = valid.to_vec();
        too_long.push(0);
        assert!(parse_bundle_pin(&too_long).is_none());

        // Bad magic, version, state, reserved bytes.
        for (offset, val) in [
            (0, b'X'),
            (31, b'2'),
            (32, 0),
            (32, 2),
            (33, 0),
            (33, 2),
            (34, 1),
            (35, 1),
        ] {
            let mut bad = valid;
            bad[offset] = val;
            assert!(
                parse_bundle_pin(&bad).is_none(),
                "offset={offset} val={val}"
            );
        }

        // Zero or oversized length on any entry.
        for idx in 0..4 {
            let start = PIN_HEADER_LEN + idx * PIN_ENTRY_LEN;
            let mut zero_len = valid;
            zero_len[start..start + 8].copy_from_slice(&0u64.to_le_bytes());
            assert!(parse_bundle_pin(&zero_len).is_none(), "zero_len idx={idx}");

            let mut huge_len = valid;
            huge_len[start..start + 8].copy_from_slice(&(MAX_BUNDLE_FILE_BYTES + 1).to_le_bytes());
            assert!(parse_bundle_pin(&huge_len).is_none(), "huge_len idx={idx}");

            let mut zero_hash = valid;
            zero_hash[start + 8..start + PIN_ENTRY_LEN].fill(0);
            assert!(
                parse_bundle_pin(&zero_hash).is_none(),
                "zero_hash idx={idx}"
            );
        }
    }

    #[test]
    fn unescape_mountinfo_decodes_octal_escapes() {
        assert_eq!(
            unescape_mountinfo("/tmp/.mount_Cua\\040Spa1"),
            "/tmp/.mount_Cua Spa1"
        );
        assert_eq!(
            unescape_mountinfo("/tmp/a\\011b\\012c\\134d"),
            "/tmp/a\tb\nc\\d"
        );
        assert_eq!(unescape_mountinfo("/tmp/\\999literal"), "/tmp/\\999literal");
        assert_eq!(unescape_mountinfo("/tmp/plain"), "/tmp/plain");
    }

    #[test]
    fn mountinfo_accepts_only_matching_readonly_user_fuse_mounts() {
        let info = "\
22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw
29 22 0:25 / /tmp rw,nosuid,nodev shared:5 - tmpfs tmpfs rw
91 29 0:54 / /tmp/.mount_CuaSpa123456 ro,nosuid,nodev,relatime shared:42 - fuse.Cua-Spaces.AppImage /home/ada/Cua-Spaces.AppImage ro,user_id=1000,group_id=1000
92 29 0:55 / /tmp/.mount_Bare ro,nosuid,nodev - fuse squashfuse ro,user_id=1000,group_id=1000
93 29 0:56 / /tmp/.mount_Writable rw,nosuid,nodev - fuse.appimage src rw,user_id=1000,group_id=1000
94 29 0:57 / /tmp/.mount_OtherUser ro,nosuid,nodev - fuse.appimage src ro,user_id=1001,group_id=1001
95 29 0:58 / /tmp/.mount_PrefixUid ro,nosuid,nodev - fuse.appimage src ro,user_id=10000,group_id=1000
96 29 0:59 /sub /tmp/.mount_Subtree ro,nosuid,nodev - fuse.appimage src ro,user_id=1000,group_id=1000
97 29 0:60 / /tmp/.mount_FuseBlk ro,nosuid,nodev - fuseblk /dev/sdb1 ro,user_id=1000,group_id=1000
98 29 0:61 / /tmp/.mount_FuseCtl ro,nosuid,nodev - fusectl fusectl ro,user_id=1000,group_id=1000
99 29 0:62 / /tmp/.mount_Tmpfs ro,nosuid,nodev - tmpfs tmpfs ro,user_id=1000,group_id=1000
100 29 0:63 / /tmp/.mount_Spaced\\040Dir ro,nosuid,nodev - fuse.squashfuse src ro,user_id=1000,group_id=1000
101 29 0:64 / /tmp/.mount_Stacked ro,nosuid,nodev - fuse.appimage src ro,user_id=1000,group_id=1000
102 101 0:65 / /tmp/.mount_Stacked rw,nosuid,nodev - tmpfs tmpfs rw
103 29 0:66 / /tmp/.mount_NoSep ro,nosuid,nodev fuse.appimage src ro,user_id=1000
104 29 0:67 / /tmp/.mount_SuperRoOnly rw,nosuid,nodev - fuse.appimage src ro,user_id=1000
105 29 0:68 / /tmp/.mount_MountRoOnly ro,nosuid,nodev - fuse.appimage src rw,user_id=1000
106 29 0:69 / /tmp/.mount_SuperNoRo ro,nosuid,nodev - fuse.appimage src user_id=1000
";
        assert!(mountinfo_confirms_appimage_fuse(
            info,
            "/tmp/.mount_CuaSpa123456",
            0,
            54,
            1000
        ));
        assert!(mountinfo_confirms_appimage_fuse(
            info,
            "/tmp/.mount_Bare",
            0,
            55,
            1000
        ));
        assert!(mountinfo_confirms_appimage_fuse(
            info,
            "/tmp/.mount_Spaced Dir",
            0,
            63,
            1000
        ));

        // Reject every spoof/mismatch case.
        assert!(!mountinfo_confirms_appimage_fuse(
            info,
            "/tmp/.mount_CuaSpa123456",
            0,
            99,
            1000
        ));
        assert!(!mountinfo_confirms_appimage_fuse(
            info,
            "/tmp/.mount_Writable",
            0,
            56,
            1000
        ));
        assert!(!mountinfo_confirms_appimage_fuse(
            info,
            "/tmp/.mount_OtherUser",
            0,
            57,
            1000
        ));
        assert!(!mountinfo_confirms_appimage_fuse(
            info,
            "/tmp/.mount_PrefixUid",
            0,
            58,
            1000
        ));
        assert!(!mountinfo_confirms_appimage_fuse(
            info,
            "/tmp/.mount_Subtree",
            0,
            59,
            1000
        ));
        assert!(!mountinfo_confirms_appimage_fuse(
            info,
            "/tmp/.mount_FuseBlk",
            0,
            60,
            1000
        ));
        assert!(!mountinfo_confirms_appimage_fuse(
            info,
            "/tmp/.mount_FuseCtl",
            0,
            61,
            1000
        ));
        assert!(!mountinfo_confirms_appimage_fuse(
            info,
            "/tmp/.mount_Tmpfs",
            0,
            62,
            1000
        ));
        assert!(!mountinfo_confirms_appimage_fuse(
            info,
            "/tmp/.mount_Stacked",
            0,
            64,
            1000
        ));
        assert!(!mountinfo_confirms_appimage_fuse(
            info,
            "/tmp/.mount_Stacked",
            0,
            65,
            1000
        ));
        assert!(!mountinfo_confirms_appimage_fuse(
            info,
            "/tmp/.mount_NoSep",
            0,
            66,
            1000
        ));
        assert!(!mountinfo_confirms_appimage_fuse(
            info,
            "/tmp/.mount_SuperRoOnly",
            0,
            67,
            1000
        ));
        // Read-only bind-mount over a read-write FUSE superblock (or superblock
        // missing `ro`) must be rejected.
        assert!(!mountinfo_confirms_appimage_fuse(
            info,
            "/tmp/.mount_MountRoOnly",
            0,
            68,
            1000
        ));
        assert!(!mountinfo_confirms_appimage_fuse(
            info,
            "/tmp/.mount_SuperNoRo",
            0,
            69,
            1000
        ));
        assert!(!mountinfo_confirms_appimage_fuse(
            info,
            "/tmp/.mount_Missing",
            0,
            54,
            1000
        ));
        assert!(!mountinfo_confirms_appimage_fuse(info, "/", 8, 1, 0));
    }

    #[test]
    fn mount_ancestor_safety_allows_root_sticky_and_private_user_dirs_only() {
        assert!(is_safe_mount_ancestor(0, 0o040755, false, 1000));
        assert!(is_safe_mount_ancestor(0, 0o041777, false, 1000)); // /tmp
        assert!(is_safe_mount_ancestor(1000, 0o040700, false, 1000)); // /run/user/1000
        assert!(is_safe_mount_ancestor(1000, 0o040755, false, 1000));

        assert!(!is_safe_mount_ancestor(0, 0o040755, true, 1000)); // symlink
        assert!(!is_safe_mount_ancestor(0, 0o040777, false, 1000)); // world-writable, not sticky
        assert!(!is_safe_mount_ancestor(0, 0o040775, false, 1000)); // group-writable, not sticky
        assert!(!is_safe_mount_ancestor(1000, 0o040770, false, 1000)); // group-writable user dir
        assert!(!is_safe_mount_ancestor(1000, 0o041777, false, 1000)); // non-root sticky
        assert!(!is_safe_mount_ancestor(1001, 0o040700, false, 1000)); // other user
    }

    #[test]
    fn evaluate_appimage_trust_covers_legitimate_and_spoofed_cases() {
        let prod = TrustPolicy::production();
        let test_pol = TrustPolicy::for_tests("x");
        let pin = sample_pin();
        let daemon_file = sample_file(0x55, 60_000_000);
        let daemon_exe = "/home/ada/.local/share/cua-spaces/daemon/0.44.12-60000000-1/cua";
        let app_exe = "/tmp/.mount_CuaSpaAbCdEf/cua-spaces-app";
        let app_relaunch = "/tmp/.mount_my-app999999/cua-spaces-app";
        let deb_daemon = "/opt/Cua Spaces/resources/native/cua";
        let deb_app = "/opt/Cua Spaces/cua-spaces-app";
        let daemon_role = SelfRole::SealedDaemonOrCli {
            own_exe: daemon_file.clone(),
            pin: pin.clone(),
        };
        let app_role = SelfRole::MountedAppImage {
            bundled_cua: daemon_file.clone(),
        };

        let eval = |self_exe: &str,
                    self_root: bool,
                    peer_exe: &str,
                    peer_len: u64,
                    peer_mode: u32,
                    policy: &TrustPolicy,
                    role: &SelfRole,
                    file_ok: bool,
                    bundle_ok: bool| {
            evaluate_appimage_first_party(
                self_exe,
                self_root,
                peer_exe,
                peer_len,
                peer_mode,
                policy,
                role,
                |target| match target {
                    PeerCheck::File(f) => file_ok && f == &daemon_file,
                    PeerCheck::Bundle { .. } => bundle_ok,
                },
            )
        };

        // 1. Sealed AppImage daemon -> matching AppImage Electron app (initial & relaunch).
        assert!(eval(
            daemon_exe,
            false,
            app_exe,
            pin.app_exe.len,
            0o100755,
            &prod,
            &daemon_role,
            false,
            true,
        ));
        assert!(eval(
            daemon_exe,
            false,
            app_relaunch,
            pin.app_exe.len,
            0o100755,
            &prod,
            &daemon_role,
            false,
            true,
        ));

        // 2. Sealed AppImage daemon -> same-binary CLI (extracted or ~/.local/bin/cua-spaces).
        assert!(eval(
            daemon_exe,
            false,
            "/home/ada/.local/bin/cua-spaces",
            daemon_file.len,
            0o100755,
            &prod,
            &daemon_role,
            true,
            false,
        ));

        // 3. Mounted AppImage Electron app -> extracted daemon (and fallback mounted daemon).
        assert!(eval(
            app_exe,
            false,
            daemon_exe,
            daemon_file.len,
            0o100755,
            &prod,
            &app_role,
            true,
            false,
        ));
        assert!(eval(
            app_exe,
            false,
            "/tmp/.mount_CuaSpaAbCdEf/resources/native/cua",
            daemon_file.len,
            0o100755,
            &prod,
            &app_role,
            true,
            false,
        ));

        // 4. Root-protected `.deb` daemon or app NEVER loosens to trust AppImage/copied peer.
        assert!(!eval(
            deb_daemon,
            true,
            app_exe,
            pin.app_exe.len,
            0o100755,
            &prod,
            &daemon_role,
            true,
            true,
        ));
        assert!(!eval(
            deb_app,
            true,
            daemon_exe,
            daemon_file.len,
            0o100755,
            &prod,
            &app_role,
            true,
            true,
        ));

        // 5. Test policy NEVER activates AppImage fallback.
        assert!(!eval(
            daemon_exe,
            false,
            app_exe,
            pin.app_exe.len,
            0o100755,
            &test_pol,
            &daemon_role,
            true,
            true,
        ));

        // 6. Unsealed dev build (`SelfRole::Other`) fails closed.
        assert!(!eval(
            "/home/ada/cua/target/debug/cua",
            false,
            "/home/ada/cua/target/debug/cua",
            daemon_file.len,
            0o100755,
            &prod,
            &SelfRole::Other,
            true,
            true,
        ));

        // 7. Spoofed / tampered / non-FUSE / wrong-name / deleted / writable cases fail closed.
        // Wrong bundle digest or non-FUSE mount (plain /tmp/.mount_* or extract-and-run).
        assert!(!eval(
            daemon_exe,
            false,
            "/tmp/.mount_evil/cua-spaces-app",
            pin.app_exe.len,
            0o100755,
            &prod,
            &daemon_role,
            false,
            false,
        ));
        // Arbitrary binary name inside /tmp/.mount_* even if bundle callback would say true.
        assert!(!eval(
            daemon_exe,
            false,
            "/tmp/.mount_CuaSpaAbCdEf/evil",
            pin.app_exe.len,
            0o100755,
            &prod,
            &daemon_role,
            false,
            true,
        ));
        // Tampered extracted daemon (same size, wrong digest).
        assert!(!eval(
            app_exe,
            false,
            daemon_exe,
            daemon_file.len,
            0o100755,
            &prod,
            &app_role,
            false,
            true,
        ));
        // Tampered extracted daemon (wrong size, verifier never even trusted).
        assert!(!eval(
            app_exe,
            false,
            daemon_exe,
            daemon_file.len + 1,
            0o100755,
            &prod,
            &app_role,
            true,
            true,
        ));
        // Deleted peer or self, traversal, relative path.
        for bad_peer in [
            "/tmp/.mount_CuaSpaAbCdEf/cua-spaces-app (deleted)",
            "/tmp/.mount_CuaSpaAbCdEf/../evil/cua-spaces-app",
            "tmp/.mount_CuaSpaAbCdEf/cua-spaces-app",
        ] {
            assert!(!eval(
                daemon_exe,
                false,
                bad_peer,
                pin.app_exe.len,
                0o100755,
                &prod,
                &daemon_role,
                true,
                true,
            ));
        }
        assert!(!eval(
            "/home/ada/.local/share/cua-spaces/daemon/old/cua (deleted)",
            false,
            app_exe,
            pin.app_exe.len,
            0o100755,
            &prod,
            &daemon_role,
            true,
            true,
        ));
        // Group- or world-writable peer binary.
        for bad_mode in [0o100775, 0o100757, 0o100777] {
            assert!(!eval(
                app_exe,
                false,
                daemon_exe,
                daemon_file.len,
                bad_mode,
                &prod,
                &app_role,
                true,
                true,
            ));
        }
        // Zero-length or oversized peer binary.
        for bad_len in [0, MAX_BUNDLE_FILE_BYTES + 1] {
            assert!(!eval(
                app_exe, false, daemon_exe, bad_len, 0o100755, &prod, &app_role, true, true,
            ));
        }

        // Same-length daemon and app: failed File check falls through to Bundle check.
        let equal_len_pin = LinuxBundlePin {
            app_exe: PinnedFile {
                len: daemon_file.len,
                sha256: [0x99; 32],
            },
            ..pin
        };
        let equal_role = SelfRole::SealedDaemonOrCli {
            own_exe: daemon_file.clone(),
            pin: equal_len_pin,
        };
        assert!(eval(
            daemon_exe,
            false,
            app_exe,
            daemon_file.len,
            0o100755,
            &prod,
            &equal_role,
            false,
            true,
        ));
    }

    #[test]
    fn hash_reader_enforces_bounds_and_exact_digest() {
        let data = vec![0xABu8; 150_000];
        let mut cur = Cursor::new(data.as_slice());
        let hashed = hash_reader_bounded(&mut cur, 200_000).unwrap();
        assert_eq!(hashed.len, 150_000);
        assert_eq!(hashed.sha256, crate::crypto::sha256(&data));
        assert!(reader_matches_pinned(&mut cur, &hashed));

        // Exceeds cap -> rejected.
        assert!(hash_reader_bounded(&mut cur, 149_999).is_none());
        // Empty -> rejected.
        assert!(hash_reader_bounded(&mut Cursor::new(b"".as_slice()), 1024).is_none());
        // Single flipped bit -> rejected.
        let mut tampered = data.clone();
        tampered[75_000] ^= 1;
        assert!(!reader_matches_pinned(
            &mut Cursor::new(tampered.as_slice()),
            &hashed
        ));
        // Wrong length -> rejected.
        let wrong_len = PinnedFile {
            len: hashed.len + 1,
            sha256: hashed.sha256,
        };
        assert!(!reader_matches_pinned(&mut cur, &wrong_len));
    }

    #[test]
    fn parse_proc_stat_handles_parens_and_spaces_in_comm() {
        let line = "4242 (cua (spaces) app) S 1 4242 4242 0 -1 4194560 100 0 0 0 5 3 0 0 20 0 4 0 987654321 1000 20 18446744073709551615";
        assert_eq!(parse_proc_stat_start_time(line), Some(987654321));
        assert_eq!(parse_proc_stat_start_time("4242 (short) S 1"), None);
        assert_eq!(parse_proc_stat_start_time("malformed"), None);
    }

    #[test]
    fn verified_peer_cache_evicts_and_separates_instances() {
        let mut cache = VerifiedPeerCache::new(2);
        cache.insert(VerifiedPeerKey {
            pid: 10,
            start_time: 1,
            dev: 2,
            ino: 3,
            path: "/a".into(),
            is_fuse_app: true,
        });
        assert_eq!(cache.get(10, 1, 2, 3, "/a"), Some(true));
        // Recycled PID (new start_time), exec (new ino/dev/path) all miss.
        assert_eq!(cache.get(10, 2, 2, 3, "/a"), None);
        assert_eq!(cache.get(10, 1, 2, 4, "/a"), None);
        assert_eq!(cache.get(10, 1, 9, 3, "/a"), None);
        assert_eq!(cache.get(10, 1, 2, 3, "/b"), None);

        cache.insert(VerifiedPeerKey {
            pid: 11,
            start_time: 1,
            dev: 2,
            ino: 3,
            path: "/b".into(),
            is_fuse_app: false,
        });
        cache.insert(VerifiedPeerKey {
            pid: 12,
            start_time: 1,
            dev: 2,
            ino: 3,
            path: "/c".into(),
            is_fuse_app: false,
        });
        assert_eq!(cache.get(10, 1, 2, 3, "/a"), None);
        assert_eq!(cache.get(11, 1, 2, 3, "/b"), Some(false));
        assert_eq!(cache.get(12, 1, 2, 3, "/c"), Some(false));
    }

    #[test]
    fn namespaces_match_rejects_mnt_or_user_mismatch_and_errors() {
        let lookup = |entries: &[(&str, &str)]| {
            let map: Vec<(String, String)> = entries
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect();
            move |p: &str| {
                map.iter()
                    .find(|(k, _)| k == p)
                    .map(|(_, v)| v.clone())
                    .ok_or(())
            }
        };

        // Matching mnt and user namespaces pass.
        assert!(namespaces_match_with(
            42,
            lookup(&[
                ("/proc/self/ns/mnt", "mnt:[4026531840]"),
                ("/proc/42/ns/mnt", "mnt:[4026531840]"),
                ("/proc/self/ns/user", "user:[4026531837]"),
                ("/proc/42/ns/user", "user:[4026531837]"),
            ]),
        ));

        // Mount-namespace mismatch (e.g. `unshare -m`).
        assert!(!namespaces_match_with(
            42,
            lookup(&[
                ("/proc/self/ns/mnt", "mnt:[4026531840]"),
                ("/proc/42/ns/mnt", "mnt:[4026539999]"),
                ("/proc/self/ns/user", "user:[4026531837]"),
                ("/proc/42/ns/user", "user:[4026531837]"),
            ]),
        ));

        // User-namespace mismatch (e.g. `unshare -U`).
        assert!(!namespaces_match_with(
            42,
            lookup(&[
                ("/proc/self/ns/mnt", "mnt:[4026531840]"),
                ("/proc/42/ns/mnt", "mnt:[4026531840]"),
                ("/proc/self/ns/user", "user:[4026531837]"),
                ("/proc/42/ns/user", "user:[4026538888]"),
            ]),
        ));

        // Both mismatched (`unshare -Urm`).
        assert!(!namespaces_match_with(
            42,
            lookup(&[
                ("/proc/self/ns/mnt", "mnt:[4026531840]"),
                ("/proc/42/ns/mnt", "mnt:[4026539999]"),
                ("/proc/self/ns/user", "user:[4026531837]"),
                ("/proc/42/ns/user", "user:[4026538888]"),
            ]),
        ));

        // Missing/unreadable link fails closed for each of the four paths.
        let full = [
            ("/proc/self/ns/mnt", "mnt:[1]"),
            ("/proc/42/ns/mnt", "mnt:[1]"),
            ("/proc/self/ns/user", "user:[2]"),
            ("/proc/42/ns/user", "user:[2]"),
        ];
        for drop_idx in 0..full.len() {
            let partial: Vec<_> = full
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != drop_idx)
                .map(|(_, pair)| *pair)
                .collect();
            assert!(!namespaces_match_with(42, lookup(&partial)));
        }

        // Empty targets or non-positive PIDs fail closed.
        assert!(!namespaces_match_with(
            42,
            lookup(&[
                ("/proc/self/ns/mnt", ""),
                ("/proc/42/ns/mnt", ""),
                ("/proc/self/ns/user", "user:[2]"),
                ("/proc/42/ns/user", "user:[2]"),
            ]),
        ));
        assert!(!namespaces_match_with(0, lookup(&full)));
        assert!(!namespaces_match_with(-1, lookup(&full)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_runtime_unsealed_pin_and_plain_mount_dir_fail_closed() {
        use std::os::unix::fs::MetadataExt;

        // A freshly built test binary has an unsealed slot.
        assert!(imp::read_embedded_pin().is_none());

        // Own PID start time and namespaces resolve; invalid PIDs fail closed.
        let pid = std::process::id() as i32;
        assert!(read_proc_start_time(pid).is_some());
        assert_eq!(read_proc_start_time(0), None);
        assert_eq!(read_proc_start_time(-1), None);
        assert!(peer_shares_namespaces(pid));
        assert!(!peer_shares_namespaces(0));
        assert!(!peer_shares_namespaces(-1));

        // Even a directory named `.mount_CuaSpa*` on a normal filesystem is
        // rejected because it is not a read-only FUSE mount in mountinfo.
        let dir = tempfile::Builder::new()
            .prefix(".mount_CuaSpa")
            .tempdir_in("/tmp")
            .unwrap();
        let dev = std::fs::metadata(dir.path()).unwrap().dev();
        // SAFETY: getuid has no preconditions.
        let ours = unsafe { libc::getuid() };
        assert!(imp::open_verified_fuse_mount(dir.path(), dev, ours).is_none());
    }
}
