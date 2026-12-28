//! Admission of VM disk images, by their headers, before any QEMU tool
//! opens them.
//!
//! Several disk formats can name other files: a qcow2 backing file or
//! external data file, a VMDK extent, a VHD parent. QEMU opens those files
//! with the user's rights and shows their contents to the guest. An image
//! somebody else made must therefore never reach `qemu-img` (not even
//! `qemu-img info`) or QEMU before this module has read its header:
//!
//! * [`AdmittedDisk::admit`]: an image from outside (a pulled containerDisk,
//!   a user's `disk:<path>`). A self-contained qcow2 or a raw disk, nothing
//!   else.
//! * [`managed_chain`]: a qcow2 chain cua made in its own state directory.
//!   Only files in there may have a backing file.
//!
//! Only headers are read, and a file an image names is never opened to
//! decide about that image. The format is always passed on explicitly, so
//! QEMU never guesses it from bytes a guest or an image author controls.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::error::{Result, VmmError};

const QCOW2_MAGIC: &[u8] = b"QFI\xfb";
pub(crate) const V2_HEADER: usize = 72;
const V3_HEADER: usize = 104;

/// `incompatible_features`: the guest data is in another file.
const INCOMPAT_DATA_FILE: u64 = 1 << 2;
/// Dirty, corrupt, compression type and extended L2 entries: these change
/// how this file is read, never which files are.
const INCOMPAT_KNOWN: u64 = 1 | 1 << 1 | 1 << 3 | 1 << 4;
/// `autoclear_features`: the external data file is raw.
const AUTOCLEAR_RAW_DATA_FILE: u64 = 1 << 1;

const EXT_END: u32 = 0;
const EXT_BACKING_FORMAT: u32 = 0xE279_2ACA;
const EXT_DATA_FILE: u32 = 0x4441_5441;
const EXT_CRYPTO: u32 = 0x0537_BE77;

/// The largest backing file name QEMU accepts.
const MAX_BACKING_NAME: usize = 1023;
/// The largest virtual size admitted (1 PiB).
const MAX_VIRTUAL_SIZE: u64 = 1 << 50;
/// The longest backing chain followed.
pub(crate) const MAX_CHAIN: usize = 256;
/// Bytes at the start and end of a file searched for other formats.
const PROBE_HEAD: usize = 4096;
const PROBE_TAIL: u64 = 512;

/// The format of an admitted disk, as passed to QEMU (`-f`, `-F`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiskFormat {
    Qcow2,
    Raw,
}

impl DiskFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Qcow2 => "qcow2",
            Self::Raw => "raw",
        }
    }
}

/// A disk whose header was checked: opening it as [`Self::format`] opens no
/// file but the ones checked with it. Only this module makes one, and the
/// `qemu-img` wrappers take nothing else.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdmittedDisk {
    path: PathBuf,
    format: DiskFormat,
}

impl AdmittedDisk {
    /// Admits an image from outside: a regular file that is a self-contained
    /// qcow2 or a raw disk.
    pub fn admit(path: &Path) -> Result<Self> {
        let path = canonical(path)?;
        let header = read_header(&path)?;
        if let Some(b) = &header.backing {
            return Err(refused(
                &path,
                format!(
                    "it is a qcow2 with a backing file ({:?}); flatten it first with \
                     `qemu-img convert -O qcow2 <disk> <new disk>`, if you trust it",
                    b
                ),
            ));
        }
        if header.backing_format.is_some() {
            return Err(refused(
                &path,
                "it is a qcow2 that names a backing format without a backing file",
            ));
        }
        Ok(Self {
            path,
            format: header.format,
        })
    }

    /// Admits an installer ISO, which is only ever attached as raw.
    pub fn admit_iso(path: &Path) -> Result<Self> {
        let disk = Self::admit(path)?;
        match disk.format {
            DiskFormat::Raw => Ok(disk),
            DiskFormat::Qcow2 => Err(refused(
                &disk.path,
                "it is named .iso but it is a qcow2 disk",
            )),
        }
    }

    /// A qcow2 `qemu-img` has just written for this process.
    #[cfg(feature = "qemu")]
    pub(crate) fn just_created(path: &Path) -> Result<Self> {
        Ok(Self {
            path: canonical(path)?,
            format: DiskFormat::Qcow2,
        })
    }

    /// The disk's canonical path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn format(&self) -> DiskFormat {
        self.format
    }
}

/// Where the disks of a VM runtime may be.
#[cfg(feature = "qemu")]
pub(crate) struct ManagedDirs<'a> {
    /// The runtime's state root: only files in it may have a backing file.
    pub root: &'a Path,
    /// Where checkpoints copied from other hosts are, one directory each: a
    /// file in there is backed by files of its own directory only.
    pub imported: &'a Path,
    /// When set, every file of the chain must be in one of these.
    pub within: Option<&'a [PathBuf]>,
}

/// The backing chain of `path`, the file itself first, all admitted. Each
/// backing file is placed before it is opened, and its format must be the
/// one the overlay records.
#[cfg(feature = "qemu")]
pub(crate) fn managed_chain(path: &Path, dirs: &ManagedDirs<'_>) -> Result<Vec<AdmittedDisk>> {
    // None of them has to exist (nothing was made, imported or pulled yet).
    let root = std::fs::canonicalize(dirs.root).ok();
    let imported = std::fs::canonicalize(dirs.imported).ok();
    let within: Option<Vec<PathBuf>> = dirs.within.map(|w| {
        w.iter()
            .filter_map(|d| std::fs::canonicalize(d).ok())
            .collect()
    });
    let contained = |p: &Path| -> Result<()> {
        match &within {
            Some(w) if !w.iter().any(|d| p.starts_with(d)) => Err(refused(
                p,
                "it is outside the directories cua keeps VM disks in",
            )),
            _ => Ok(()),
        }
    };
    let mut chain: Vec<AdmittedDisk> = Vec::new();
    let mut cur = canonical(path)?;
    contained(&cur)?;
    let mut recorded: Option<String> = None;
    loop {
        let header = read_header(&cur)?;
        if !chain.is_empty() && recorded.as_deref() != Some(header.format.as_str()) {
            return Err(refused(
                &cur,
                format!(
                    "it is {}, but the disk on top of it records {}",
                    header.format.as_str(),
                    recorded.as_deref().unwrap_or("no format")
                ),
            ));
        }
        chain.push(AdmittedDisk {
            path: cur.clone(),
            format: header.format,
        });
        let Some(backing) = header.backing else {
            if header.backing_format.is_some() {
                return Err(refused(
                    &cur,
                    "it is a qcow2 that names a backing format without a backing file",
                ));
            }
            return Ok(chain);
        };
        if !root.as_ref().is_some_and(|r| cur.starts_with(r)) {
            return Err(refused(
                &cur,
                format!(
                    "it has a backing file ({:?}), but cua did not create it",
                    backing
                ),
            ));
        }
        let name = PathBuf::from(&backing);
        if !name.is_absolute() {
            return Err(refused(
                &cur,
                format!("its backing file ({:?}) is no absolute path", backing),
            ));
        }
        let next = canonical(&name)?;
        if let Some(own) = imported.as_deref().and_then(|i| own_dir(&cur, i))
            && !next.starts_with(&own)
        {
            return Err(refused(
                &cur,
                format!(
                    "it was copied from another host, and its backing file ({:?}) was not",
                    backing
                ),
            ));
        }
        contained(&next)?;
        if chain.len() >= MAX_CHAIN || chain.iter().any(|d| d.path == next) {
            return Err(refused(&cur, "its backing chain is a loop or too long"));
        }
        recorded = header.backing_format;
        cur = next;
    }
}

/// The directory directly under `parent` that holds `path`.
#[cfg(feature = "qemu")]
pub(crate) fn own_dir(path: &Path, parent: &Path) -> Option<PathBuf> {
    let mut rest = path.strip_prefix(parent).ok()?.components();
    let first = rest.next()?;
    // A file directly in `parent` belongs to no directory of its own.
    rest.next()?;
    Some(parent.join(first))
}

/// Checks that `path` is a qcow2 QEMU can open without following anything
/// but its backing file, whatever that is (it is about to be replaced
/// without being opened: `qemu-img rebase -u`).
#[cfg(feature = "qemu")]
pub(crate) fn check_rebasable(path: &Path) -> Result<()> {
    match read_header(path)?.format {
        DiskFormat::Qcow2 => Ok(()),
        DiskFormat::Raw => Err(refused(path, "it has a backing file but is no qcow2")),
    }
}

fn refused(path: &Path, why: impl std::fmt::Display) -> VmmError {
    VmmError::Refused(format!("disk image {} is refused: {why}", path.display()))
}

fn unreadable(path: &Path, e: std::io::Error) -> VmmError {
    VmmError::invalid(format!("disk {} is not readable: {e}", path.display()))
}

fn canonical(path: &Path) -> Result<PathBuf> {
    std::fs::canonicalize(path).map_err(|e| unreadable(path, e))
}

/// Opens regular file `path`. A FIFO or device is refused without waiting
/// for its other end.
fn open_regular(path: &Path) -> Result<(std::fs::File, u64)> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let check = |m: std::fs::Metadata| match m.is_file() {
        true => Ok(m.len()),
        false => Err(refused(path, "it is not a regular file")),
    };
    check(std::fs::metadata(path).map_err(|e| unreadable(path, e))?)?;
    let file = opts.open(path).map_err(|e| unreadable(path, e))?;
    let len = check(file.metadata().map_err(|e| unreadable(path, e))?)?;
    Ok((file, len))
}

#[derive(Debug)]
struct Header {
    format: DiskFormat,
    /// The backing file, as the header names it.
    backing: Option<String>,
    backing_format: Option<String>,
}

/// Reads the header of `path`: a qcow2 without external data (its backing
/// file is for the caller to judge), or a raw disk.
fn read_header(path: &Path) -> Result<Header> {
    let (mut file, len) = open_regular(path)?;
    let mut read = |from: SeekFrom, n: u64| -> Result<Vec<u8>> {
        let mut buf = Vec::new();
        file.seek(from)
            .and_then(|_| (&mut file).take(n).read_to_end(&mut buf))
            .map_err(|e| unreadable(path, e))?;
        Ok(buf)
    };
    if len == 0 {
        return Err(refused(path, "it is empty"));
    }
    let head = read(SeekFrom::Start(0), PROBE_HEAD as u64)?;
    if head.starts_with(QCOW2_MAGIC) {
        let cluster = cluster_size(&head).map_err(|why| refused(path, why))?;
        let first = read(SeekFrom::Start(0), cluster as u64)?;
        return parse_qcow2(&first, cluster).map_err(|why| refused(path, why));
    }
    let tail = read(SeekFrom::Start(len.saturating_sub(PROBE_TAIL)), PROBE_TAIL)?;
    if let Some(other) = other_format(&head, &tail) {
        return Err(refused(
            path,
            format!(
                "it is {other}; only self-contained qcow2 and raw disks are supported (convert \
                 it with `qemu-img convert -O qcow2 <disk> <new disk>`, if you trust it)"
            ),
        ));
    }
    Ok(Header {
        format: DiskFormat::Raw,
        backing: None,
        backing_format: None,
    })
}

/// The structured format of a file that is not qcow2, by the signatures
/// QEMU probes for.
fn other_format(head: &[u8], tail: &[u8]) -> Option<&'static str> {
    const AT_START: &[(&[u8], &str)] = &[
        (b"KDMV", "a VMDK disk"),
        (b"COWD", "a VMDK disk"),
        (b"conectix", "a VHD disk"),
        (b"vhdxfile", "a VHDX disk"),
        (b"QED\0", "a QED disk"),
        (b"<<< ", "a VDI disk"),
        (b"Bochs Virtual HD Image", "a Bochs disk"),
        (b"WithoutFreeSpace", "a Parallels disk"),
        (b"WithouFreSpacExt", "a Parallels disk"),
        (b"#!/bin/sh\n#V2.0 Format\n", "a cloop image"),
        (b"LUKS\xba\xbe", "a LUKS encrypted disk"),
        (b"json:", "a QEMU block device description"),
        (b"nbd:", "a QEMU block device description"),
        (b"nbd+unix:", "a QEMU block device description"),
    ];
    if let Some((_, name)) = AT_START.iter().find(|(magic, _)| head.starts_with(magic)) {
        return Some(name);
    }
    // VDI's signature proper: the text before it is free-form.
    if head.get(64..68) == Some(&0xbeda_107f_u32.to_le_bytes()) {
        return Some("a VDI disk");
    }
    if is_vmdk_descriptor(head) {
        return Some("a VMDK descriptor");
    }
    // The footers of a fixed VHD (512 bytes, or 511 from old Virtual PC)
    // and of a DMG.
    if tail.starts_with(b"conectix") || tail.get(1..9) == Some(b"conectix") {
        return Some("a VHD disk");
    }
    if tail.starts_with(b"koly") {
        return Some("a DMG image");
    }
    None
}

/// Whether `head` starts a VMDK descriptor, read as QEMU's probe does: the
/// first line that is neither blank nor a comment sets `version`. The usual
/// first comment is enough too. A byte order mark and lines that end in a
/// lone CR, which other readers of the format accept, hide nothing.
fn is_vmdk_descriptor(head: &[u8]) -> bool {
    const TITLE: &[u8] = b"# disk descriptorfile";
    let text = head
        .strip_prefix(b"\xef\xbb\xbf")
        .unwrap_or(head)
        .trim_ascii_start();
    if text
        .get(..TITLE.len())
        .is_some_and(|t| t.eq_ignore_ascii_case(TITLE))
    {
        return true;
    }
    text.split(|b| matches!(b, b'\n' | b'\r'))
        .map(|l| l.trim_ascii())
        .find(|l| !l.is_empty() && !l.starts_with(b"#"))
        .is_some_and(|l| {
            l.get(..7)
                .is_some_and(|v| v.eq_ignore_ascii_case(b"version"))
                && l[7..].trim_ascii_start().starts_with(b"=")
        })
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        b.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn be64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(
        b.get(at..at.checked_add(8)?)?.try_into().ok()?,
    ))
}

const TRUNCATED: &str = "its qcow2 header is truncated";

/// The cluster size of the qcow2 starting with `head`: everything this
/// module reads (header, extensions, backing file name) is in cluster 0.
fn cluster_size(head: &[u8]) -> std::result::Result<usize, String> {
    match be32(head, 4).ok_or(TRUNCATED)? {
        2 | 3 => {}
        1 => return Err("it is a QCOW version 1 disk, which is not supported".into()),
        v => return Err(format!("its qcow2 version ({v}) is not supported")),
    }
    match be32(head, 20).ok_or(TRUNCATED)? {
        bits @ 9..=21 => Ok(1 << bits),
        bits => Err(format!("its qcow2 cluster size (2^{bits}) is invalid")),
    }
}

/// Parses the first cluster of a qcow2 (`c`; shorter when the file is).
/// Fails on anything that is encrypted, keeps its data in another file, or
/// is not a well-formed header.
fn parse_qcow2(c: &[u8], cluster: usize) -> std::result::Result<Header, String> {
    let version = be32(c, 4).ok_or(TRUNCATED)?;
    let backing_at = be64(c, 8).ok_or(TRUNCATED)?;
    let backing_len = be32(c, 16).ok_or(TRUNCATED)? as usize;
    let size = be64(c, 24).ok_or(TRUNCATED)?;
    if size == 0 || size > MAX_VIRTUAL_SIZE {
        return Err(format!("its qcow2 virtual size ({size} bytes) is invalid"));
    }
    if be32(c, 32).ok_or(TRUNCATED)? != 0 {
        return Err("it is encrypted, which is not supported".into());
    }
    let header_len = if version == 2 {
        V2_HEADER
    } else {
        let incompatible = be64(c, 72).ok_or(TRUNCATED)?;
        let autoclear = be64(c, 88).ok_or(TRUNCATED)?;
        if incompatible & INCOMPAT_DATA_FILE != 0 || autoclear & AUTOCLEAR_RAW_DATA_FILE != 0 {
            return Err("it keeps its data in an external data file".into());
        }
        if incompatible & !INCOMPAT_KNOWN != 0 {
            return Err(format!(
                "it uses unknown incompatible qcow2 features ({incompatible:#x})"
            ));
        }
        let len = be32(c, 100).ok_or(TRUNCATED)? as usize;
        if !(V3_HEADER..=cluster).contains(&len) || !len.is_multiple_of(8) {
            return Err(format!("its qcow2 header length ({len}) is invalid"));
        }
        len
    };
    if c.len() < header_len {
        return Err(TRUNCATED.into());
    }

    let (backing, ext_end) = match (backing_at, backing_len) {
        (0, 0) => (None, cluster),
        (0, _) | (_, 0) => {
            return Err("its qcow2 header has half a backing file reference".into());
        }
        (at, len) => {
            let at = usize::try_from(at)
                .ok()
                .filter(|at| (header_len..cluster).contains(at))
                .ok_or("its qcow2 backing file name is outside the header")?;
            if len > MAX_BACKING_NAME || len > cluster - at {
                return Err("its qcow2 backing file name is too long".into());
            }
            let name = c.get(at..at + len).ok_or(TRUNCATED)?;
            let name = std::str::from_utf8(name)
                .ok()
                .filter(|n| !n.contains('\0'))
                .ok_or("its qcow2 backing file name is not text")?;
            (Some(name.to_string()), at)
        }
    };

    // The header extensions, exactly as far as QEMU reads them.
    let mut backing_format = None;
    let mut at = header_len;
    while at < ext_end {
        let (Some(kind), Some(len)) = (be32(c, at), be32(c, at + 4)) else {
            return Err(TRUNCATED.into());
        };
        at += 8;
        let len = len as usize;
        if at > ext_end || (kind != EXT_END && len > ext_end - at) {
            return Err("its qcow2 header extensions are malformed".into());
        }
        if kind == EXT_END {
            break;
        }
        // The padding ends in the header as well: nothing read here may be
        // beyond where the extensions end.
        let padded = len.next_multiple_of(8);
        if padded > ext_end - at {
            return Err("its qcow2 header extensions are malformed".into());
        }
        let data = c.get(at..at + len).ok_or(TRUNCATED)?;
        match kind {
            EXT_DATA_FILE => return Err("it names an external data file".into()),
            EXT_CRYPTO => return Err("it is encrypted, which is not supported".into()),
            EXT_BACKING_FORMAT => {
                let name = String::from_utf8_lossy(data).into_owned();
                if backing_format.replace(name).is_some() {
                    return Err("it names two backing formats".into());
                }
            }
            // Feature names, bitmaps, and what QEMU skips as unknown.
            _ => {}
        }
        at += padded;
    }
    Ok(Header {
        format: DiskFormat::Qcow2,
        backing,
        backing_format,
    })
}

/// Hand-made images for tests: no `qemu-img` needed.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// A qcow2 header under construction.
    #[derive(Clone)]
    pub struct Qcow2 {
        pub version: u32,
        pub backing: Option<String>,
        pub cluster_bits: u32,
        pub size: u64,
        pub crypt: u32,
        pub incompatible: u64,
        pub autoclear: u64,
        pub header_length: u32,
        /// Header extensions (type, data), then the end marker.
        pub extensions: Vec<(u32, Vec<u8>)>,
    }

    impl Default for Qcow2 {
        fn default() -> Self {
            Self {
                version: 3,
                backing: None,
                cluster_bits: 16,
                size: 1 << 30,
                crypt: 0,
                incompatible: 0,
                autoclear: 0,
                header_length: 112,
                // What QEMU writes: the feature name table.
                extensions: vec![(0x6803_f857, vec![0; 48])],
            }
        }
    }

    impl Qcow2 {
        /// An overlay on `backing`, as `qemu-img create -b -F` writes it.
        pub fn overlay(backing: impl std::fmt::Display, format: &str) -> Self {
            Self {
                backing: Some(backing.to_string()),
                extensions: vec![(EXT_BACKING_FORMAT, format.into())],
                ..Self::default()
            }
        }

        pub fn bytes(&self) -> Vec<u8> {
            let mut b = vec![0u8; 1 << 16];
            let mut put = |at: usize, v: &[u8]| b[at..at + v.len()].copy_from_slice(v);
            put(0, QCOW2_MAGIC);
            put(4, &self.version.to_be_bytes());
            put(20, &self.cluster_bits.to_be_bytes());
            put(24, &self.size.to_be_bytes());
            put(32, &self.crypt.to_be_bytes());
            let mut at = V2_HEADER;
            if self.version >= 3 {
                put(72, &self.incompatible.to_be_bytes());
                put(88, &self.autoclear.to_be_bytes());
                put(96, &4u32.to_be_bytes());
                put(100, &self.header_length.to_be_bytes());
                at = 112;
            }
            for (kind, data) in &self.extensions {
                put(at, &kind.to_be_bytes());
                put(at + 4, &(data.len() as u32).to_be_bytes());
                put(at + 8, data);
                at += 8 + data.len().next_multiple_of(8);
            }
            at += 8;
            if let Some(name) = &self.backing {
                put(8, &(at as u64).to_be_bytes());
                put(16, &(name.len() as u32).to_be_bytes());
                put(at, name.as_bytes());
            }
            b
        }

        pub fn write(&self, path: &Path) {
            std::fs::write(path, self.bytes()).unwrap();
        }
    }
}

#[cfg(test)]
#[path = "disk_image_tests.rs"]
mod tests;
