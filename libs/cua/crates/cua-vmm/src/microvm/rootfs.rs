//! Disk images of a microVM: the image's root filesystem as one read-only
//! squashfs (built once per image digest), the init's initramfs, and the
//! empty ext4 a VM's scratch disk is copied from.
//!
//! The rootfs is built without privileges and without unpacking the image on
//! the host: the OCI layers are merged into a tree in memory
//! ([`super::layers`]), which is written as ext4 ([`super::ext4`]) or
//! squashfs in process, or piped into `sqfstar` as one tar stream.

use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::layers::{Item, Kind, MAX_BYTES, MAX_META_BYTES, Node, Tree};
use super::publish::Staged;
#[cfg(target_os = "macos")]
use super::publish::blocking;
use crate::error::{Result, VmmError};

/// Bytes of an image as a path to hand to an archive writer (never to open).
fn os_path(b: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(b))
    }
    #[cfg(not(unix))]
    PathBuf::from(String::from_utf8_lossy(b).into_owned())
}

fn tar_header(n: &Node, kind: tar::EntryType) -> tar::Header {
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(kind);
    h.set_mode(n.mode);
    h.set_uid(n.uid.into());
    h.set_gid(n.gid.into());
    h.set_mtime(n.mtime);
    h.set_size(0);
    h
}

/// Writes `tree` as one tar to `out`: directories and everything without
/// contents, then the files, then hard links.
fn write_tar(tree: &Tree, out: impl Write) -> Result<()> {
    use tar::EntryType as T;
    /// Appends `n` as `path`, `link` being a symlink's target.
    fn append<W: Write>(
        b: &mut tar::Builder<W>,
        mut h: tar::Header,
        n: &Node,
        path: &[u8],
        link: &[u8],
        data: impl Read,
    ) -> Result<()> {
        if n.xattrs.is_empty() {
            if link.is_empty() {
                b.append_data(&mut h, os_path(path), data)?;
            } else {
                b.append_link(&mut h, os_path(path), os_path(link))?;
            }
            return Ok(());
        }
        // An entry has PAX records or GNU long names, not both: readers
        // differ on which of the two they then believe.
        let mut px: Vec<(String, &[u8])> = Vec::new();
        let old = h.as_old_mut();
        for (key, field, value) in [
            ("path", &mut old.name, path),
            ("linkpath", &mut old.linkname, link),
        ] {
            if value.len() > field.len() {
                px.push((key.into(), value));
            }
            let len = value.len().min(field.len());
            field[..len].copy_from_slice(&value[..len]);
        }
        for (k, v) in &n.xattrs {
            px.push((format!("SCHILY.xattr.{k}"), v));
        }
        b.append_pax_extensions(px.iter().map(|(k, v)| (k.as_str(), *v)))?;
        h.set_cksum();
        b.append(&h, data)?;
        Ok(())
    }
    let mut b = tar::Builder::new(out);
    let items = tree.walk();
    let mut names: Vec<&[u8]> = vec![&[]; tree.capacity()];
    for Item { path, id, .. } in items.iter().filter(|i| i.first) {
        names[*id] = path;
        let n = tree.node(*id);
        let ty = match &n.kind {
            Kind::File { .. } => continue,
            Kind::Made(_) => T::Regular,
            Kind::Dir(_) => T::Directory,
            Kind::Symlink(_) => T::Symlink,
            Kind::Char(..) => T::Char,
            Kind::Block(..) => T::Block,
            Kind::Fifo => T::Fifo,
        };
        let mut h = tar_header(n, ty);
        let (mut link, mut data): (&[u8], &[u8]) = (&[], &[]);
        match &n.kind {
            Kind::Symlink(to) => link = to,
            Kind::Made(d) => {
                h.set_size(d.len() as u64);
                data = d;
            }
            Kind::Char(major, minor) | Kind::Block(major, minor) => {
                h.set_device_major(*major)?;
                h.set_device_minor(*minor)?;
            }
            _ => {}
        }
        append(&mut b, h, n, path, link, data)?;
    }
    tree.for_each_file(|id, size, r| {
        let n = tree.node(id);
        let mut h = tar_header(n, T::Regular);
        h.set_size(size);
        append(&mut b, h, n, names[id], &[], r)
    })?;
    for Item { path, id, .. } in items.iter().filter(|i| !i.first) {
        let mut h = tar_header(tree.node(*id), T::Link);
        b.append_link(&mut h, os_path(path), os_path(names[*id]))?;
    }
    b.finish()?;
    Ok(())
}

/// Builds `out` (squashfs) from the image's layers with `sqfstar`.
pub fn build_squashfs(layers: &[PathBuf], out: &Path) -> Result<()> {
    let sqfstar = crate::host::which("sqfstar").ok_or_else(|| {
        VmmError::missing(
            "sqfstar",
            "install squashfs-tools 4.6 or newer (Ubuntu: sudo apt-get install squashfs-tools)",
        )
    })?;
    build_squashfs_with(&sqfstar, layers, out)
}

fn build_squashfs_with(sqfstar: &Path, layers: &[PathBuf], out: &Path) -> Result<()> {
    let mut tree = Tree::read(layers)?;
    // An image's own xattrs list is never kept: the guest init would apply it
    // at boot, while `sqfstar` stores real extended attributes natively.
    tree.remove_root_entry(cua_microvm_init::XATTRS_FILE.as_bytes());
    let staged = Staged::file(out);
    let mut child = Command::new(sqfstar)
        .args([
            "-quiet",
            "-no-progress",
            "-comp",
            "zstd",
            "-b",
            "1M",
            "-root-uid",
            "0",
            "-root-gid",
            "0",
            "-root-mode",
            "0755",
        ])
        .arg(staged.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdin = child.stdin.take().expect("piped");
    let merged = write_tar(&tree, std::io::BufWriter::with_capacity(1 << 20, stdin));
    let out_status = child.wait_with_output()?;
    merged?;
    if !out_status.status.success() {
        return Err(VmmError::Command {
            cmd: "sqfstar".into(),
            code: out_status.status.code(),
            stderr: String::from_utf8_lossy(&out_status.stderr)
                .trim()
                .to_string(),
        });
    }
    staged.publish(out)?;
    Ok(())
}

/// One file in the spool of file contents, opened only while backhand reads it (a
/// rootfs has tens of thousands of files: one descriptor each would run
/// out).
struct SpoolSlice {
    path: std::sync::Arc<PathBuf>,
    offset: u64,
    left: u64,
    file: Option<std::io::Take<std::io::BufReader<std::fs::File>>>,
}

impl Read for SpoolSlice {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::io::Seek;
        if self.left == 0 {
            self.file = None;
            return Ok(0);
        }
        if self.file.is_none() {
            let mut f = std::fs::File::open(self.path.as_ref())?;
            f.seek(std::io::SeekFrom::Start(self.offset))?;
            self.file = Some(BufReader::with_capacity(1 << 20, f).take(self.left));
        }
        let n = self.file.as_mut().map_or(Ok(0), |f| f.read(buf))?;
        self.left -= n as u64;
        if n == 0 || self.left == 0 {
            self.file = None;
        }
        Ok(n)
    }
}

/// An extended attribute of one file in a rootfs written in process (which
/// carries none): the guest init sets them at boot from
/// [`cua_microvm_init::XATTRS_FILE`] at the image's root.
#[derive(serde::Serialize)]
struct Xattr<'a> {
    path: std::borrow::Cow<'a, str>,
    name: &'a str,
    value: String,
}

/// Adds [`cua_microvm_init::XATTRS_FILE`] to a tree with extended attributes.
/// An image's own file of that name is never kept: the guest init would take
/// it for the list. Every name of a file is listed: setting one copies the
/// file up from the read-only base, away from its other names.
fn list_xattrs(tree: &mut Tree) -> Result<()> {
    tree.remove_root_entry(cua_microvm_init::XATTRS_FILE.as_bytes());
    let mut list = Vec::new();
    for Item { path, id, .. } in tree.walk() {
        for (name, value) in &tree.node(id).xattrs {
            list.push(if list.is_empty() { b'[' } else { b',' });
            let x = Xattr {
                path: String::from_utf8_lossy(&path),
                name,
                value: base64::Engine::encode(&base64::engine::general_purpose::STANDARD, value),
            };
            serde_json::to_writer(&mut list, &x)?;
            // Many hard links to one file repeat its attributes.
            if list.len() as u64 > MAX_META_BYTES {
                return Err(VmmError::invalid(
                    "the image has more extended attributes than a rootfs can list",
                ));
            }
        }
    }
    if !list.is_empty() {
        list.push(b']');
        tree.set_root_file(cua_microvm_init::XATTRS_FILE.as_bytes(), list);
    }
    Ok(())
}

/// Squashfs's device number of `major:minor` (the kernel's old_encode_dev
/// layout extended to 32 bits, as mksquashfs writes it).
pub fn squashfs_dev(major: u32, minor: u32) -> u32 {
    ((major & 0xfff) << 8) | (minor & 0xff) | ((minor & !0xff) << 12)
}

/// Refuses a tree whose files hold more than [`MAX_BYTES`] when each hard
/// link is a copy: a link costs its layer nothing, so a small image could
/// otherwise have the host compress one large file any number of times.
fn check_copied_size(tree: &Tree) -> Result<()> {
    let mut left = MAX_BYTES;
    for Item { id, .. } in tree.walk() {
        if let Kind::File { size, .. } = &tree.node(id).kind {
            left = left.checked_sub(*size).ok_or_else(|| {
                VmmError::invalid(format!(
                    "the image's files, with a copy for each hard link, are over the {} GiB \
                     limit on file data",
                    MAX_BYTES >> 30
                ))
            })?;
        }
    }
    Ok(())
}

/// Builds `out` (zstd squashfs, 1 MiB blocks) from the image's layers in
/// process, for hosts without `sqfstar` (macOS): the contents of the merged
/// tree's files are written one after the other to a spool file next to
/// `out`, then every node is added to the image in path order (each file read
/// from its slice of the spool). Hard links become copies (which squashfs
/// deduplicates); extended attributes go to
/// [`cua_microvm_init::XATTRS_FILE`] for the guest init.
pub fn build_squashfs_native(layers: &[PathBuf], out: &Path) -> Result<()> {
    use backhand::compression::Compressor;
    use backhand::{FilesystemCompressor, FilesystemWriter, NodeHeader};

    let spool = Staged::file(&out.with_extension("data"));
    let staged = Staged::file(out);
    {
        let mut tree = Tree::read(layers)?;
        check_copied_size(&tree)?;
        list_xattrs(&mut tree)?;
        let mut offsets = vec![0u64; tree.capacity()];
        let mut end = 0;
        let mut w =
            std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(spool.path())?);
        tree.for_each_file(|id, size, r| {
            offsets[id] = end;
            end += size;
            std::io::copy(r, &mut w)?;
            Ok(())
        })?;
        w.flush()?;
        drop(w);
        let shared = std::sync::Arc::new(spool.path().to_path_buf());
        let mut fs = FilesystemWriter::default();
        fs.set_compressor(
            FilesystemCompressor::new(Compressor::Zstd, None)
                .map_err(|e| VmmError::other(format!("squashfs: {e}")))?,
        );
        fs.set_block_size(1 << 20);
        fs.set_time(0);
        fs.set_root_mode(0o755);
        fs.set_root_uid(0);
        fs.set_root_gid(0);
        let bad = |p: &Path, e: backhand::BackhandError| {
            VmmError::other(format!("squashfs: {}: {e}", p.display()))
        };
        let items = tree.walk();
        // Parents first and in backhand's own order: every node is appended.
        for Item { path, id, .. } in &items {
            let n = tree.node(*id);
            let header = NodeHeader::new(
                n.mode as u16,
                n.uid,
                n.gid,
                n.mtime.min(u64::from(u32::MAX)) as u32,
            );
            let path = os_path(path);
            match &n.kind {
                Kind::Dir(_) => fs.push_dir(&path, header),
                Kind::File { size, .. } => {
                    let slice = SpoolSlice {
                        path: shared.clone(),
                        offset: offsets[*id],
                        left: *size,
                        file: None,
                    };
                    fs.push_file(slice, &path, header)
                }
                Kind::Made(data) => fs.push_file(data.as_slice(), &path, header),
                Kind::Symlink(to) => fs.push_symlink(os_path(to), &path, header),
                Kind::Char(a, b) => fs.push_char_device(squashfs_dev(*a, *b), &path, header),
                Kind::Block(a, b) => fs.push_block_device(squashfs_dev(*a, *b), &path, header),
                Kind::Fifo => fs.push_fifo(&path, header),
            }
            .map_err(|e| bad(&path, e))?;
        }
        let mut w =
            std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(staged.path())?);
        fs.write(&mut w)
            .map_err(|e| VmmError::other(format!("squashfs: {e}")))?;
        w.flush()?;
    }
    staged.publish(out)?;
    Ok(())
}

/// Marks `f` sparse (NTFS allocates nothing for a hole): a 16 GiB scratch
/// disk must not take 16 GiB.
#[cfg(windows)]
fn make_sparse(f: &std::fs::File) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            f.as_raw_handle() as _,
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        );
    }
}

/// [`expand_template`] on Windows: the same image, written with
/// `seek_write` into a sparse file.
#[cfg(windows)]
pub fn expand_template(template: &[u8], dest: &Path, size: u64) -> Result<()> {
    use std::os::windows::fs::FileExt;
    const MAGIC: &[u8] = b"CUASPARSE1";
    let bad = || VmmError::other("the scratch disk template is corrupt");
    let rest = template.strip_prefix(MAGIC).ok_or_else(bad)?;
    let image = u64::from_le_bytes(
        rest.get(..8)
            .ok_or_else(bad)?
            .try_into()
            .map_err(|_| bad())?,
    );
    let mut body = Vec::new();
    flate2::read::ZlibDecoder::new(&rest[8..]).read_to_end(&mut body)?;
    if body.len() % (8 + 4096) != 0 {
        return Err(bad());
    }
    let staged = Staged::file(dest);
    let f = std::fs::File::create(staged.path())?;
    make_sparse(&f);
    f.set_len(size.max(image))?;
    for rec in body.chunks_exact(8 + 4096) {
        let off = u64::from_le_bytes(rec[..8].try_into().map_err(|_| bad())?);
        if off + 4096 > image {
            return Err(bad());
        }
        let mut data = &rec[8..];
        let mut at = off;
        while !data.is_empty() {
            let n = f.seek_write(data, at)?;
            data = &data[n..];
            at += n as u64;
        }
    }
    drop(f);
    staged.publish(dest)?;
    Ok(())
}

#[cfg(not(any(unix, windows)))]
pub fn expand_template(_template: &[u8], _dest: &Path, _size: u64) -> Result<()> {
    Err(super::unix_only("a scratch disk"))
}

/// The empty ext4 a scratch disk starts from where `mkfs.ext4` is missing
/// (macOS): 1 GiB, grown by the guest init to fill the disk file
/// (scripts/make-scratch-template.sh makes it).
pub const SCRATCH_TEMPLATE: &[u8] = include_bytes!("scratch-1g.ext4.sparse");

/// Writes the [`SCRATCH_TEMPLATE`]-format image `template` to `dest` as a
/// sparse file of `size` bytes (at least the image's own size).
#[cfg(unix)]
pub fn expand_template(template: &[u8], dest: &Path, size: u64) -> Result<()> {
    use std::os::unix::fs::FileExt;
    const MAGIC: &[u8] = b"CUASPARSE1";
    let bad = || VmmError::other("the scratch disk template is corrupt");
    let rest = template.strip_prefix(MAGIC).ok_or_else(bad)?;
    let image = u64::from_le_bytes(
        rest.get(..8)
            .ok_or_else(bad)?
            .try_into()
            .map_err(|_| bad())?,
    );
    let mut body = Vec::new();
    flate2::read::ZlibDecoder::new(&rest[8..]).read_to_end(&mut body)?;
    if body.len() % (8 + 4096) != 0 {
        return Err(bad());
    }
    let staged = Staged::file(dest);
    let f = std::fs::File::create(staged.path())?;
    f.set_len(size.max(image))?;
    for rec in body.chunks_exact(8 + 4096) {
        let off = u64::from_le_bytes(rec[..8].try_into().map_err(|_| bad())?);
        if off + 4096 > image {
            return Err(bad());
        }
        f.write_all_at(&rec[8..], off)?;
    }
    drop(f);
    staged.publish(dest)?;
    Ok(())
}

/// Builds `out`, an ext4 image of the image's layers packed for read-only
/// use, in process ([`super::ext4`]). An ext4 base can be mapped into guests
/// with DAX (virtio-pmem): every VM reads the host's page cache, so a
/// browser's binary is in memory once per host, not once per VM. Extended
/// attributes go to [`cua_microvm_init::XATTRS_FILE`] for the guest init.
pub fn build_ext4(layers: &[PathBuf], out: &Path) -> Result<()> {
    let mut tree = Tree::read(layers)?;
    list_xattrs(&mut tree)?;
    // Every ext4 has one; `e2fsck` asks for it.
    tree.ensure_root_dir(b"lost+found", 0o700);
    let staged = Staged::file(out);
    super::ext4::write(&tree, staged.path())?;
    staged.publish(out)?;
    Ok(())
}

pub use crate::elf::interpreter as elf_interpreter;

/// One `newc` cpio entry.
fn cpio_entry(out: &mut Vec<u8>, ino: u32, name: &str, mode: u32, rdev: (u32, u32), data: &[u8]) {
    let namesize = name.len() + 1;
    let hdr = format!(
        "070701{ino:08X}{mode:08X}{uid:08X}{gid:08X}{nlink:08X}{mtime:08X}{size:08X}{dmaj:08X}{dmin:08X}{rmaj:08X}{rmin:08X}{namesize:08X}{check:08X}",
        uid = 0,
        gid = 0,
        nlink = if mode & 0o040000 != 0 { 2 } else { 1 },
        mtime = 0,
        size = data.len(),
        dmaj = 0,
        dmin = 0,
        rmaj = rdev.0,
        rmin = rdev.1,
        check = 0,
    );
    out.extend_from_slice(hdr.as_bytes());
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

/// The initramfs: the init as `/init`, its mount points and
/// `/dev/console` (the kernel opens it for PID 1's output).
pub fn initramfs(init: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(init.len() + 4096);
    let mut ino = 1;
    for d in ["dev", "proc", "sys", "base", "rw", "newroot"] {
        cpio_entry(&mut out, ino, d, 0o040755, (0, 0), &[]);
        ino += 1;
    }
    cpio_entry(&mut out, ino, "dev/console", 0o020600, (5, 1), &[]);
    ino += 1;
    cpio_entry(&mut out, ino, "init", 0o100755, (0, 0), init);
    cpio_entry(&mut out, 0, "TRAILER!!!", 0, (0, 0), &[]);
    while !out.len().is_multiple_of(512) {
        out.push(0);
    }
    out
}

/// An empty, sparse ext4 of `gib` GiB (the scratch disk template).
pub fn make_ext4(path: &Path, gib: u32) -> Result<()> {
    let mkfs = crate::host::which("mkfs.ext4").ok_or_else(|| {
        VmmError::missing(
            "mkfs.ext4",
            "install e2fsprogs (sudo apt-get install e2fsprogs)",
        )
    })?;
    let staged = Staged::file(path);
    let f = std::fs::File::create(staged.path())?;
    f.set_len(u64::from(gib) << 30)?;
    drop(f);
    let out = Command::new(mkfs)
        .args([
            "-q",
            "-F",
            "-m",
            "0",
            "-E",
            "lazy_itable_init=1,lazy_journal_init=1",
        ])
        .arg(staged.path())
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(VmmError::Command {
            cmd: "mkfs.ext4".into(),
            code: out.status.code(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    staged.publish(path)?;
    Ok(())
}

/// Copies a (sparse) disk file to `to`, whole and durable or not at all
/// (see [`clone_sparse`]).
pub async fn copy_sparse(from: &Path, to: &Path) -> Result<()> {
    let staged = Staged::file(to);
    clone_sparse(from, staged.path()).await?;
    staged.publish_async(to).await
}

/// Copies a (sparse) disk file to `to`, which must not exist and may be cut
/// off when this fails (a file in a directory still being written): a
/// reflink where the filesystem has them, else a sparse copy. Holes stay
/// holes either way. On macOS an APFS clone (`clonefile`): instant, and
/// blocks are shared until written.
pub async fn clone_sparse(from: &Path, to: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let (src, dst) = (from.to_path_buf(), to.to_path_buf());
        blocking(move || clone_file(&src, &dst)).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let out = tokio::process::Command::new("cp")
            .args(["--reflink=auto", "--sparse=always"])
            .arg(from)
            .arg(to)
            .stdin(Stdio::null())
            .output()
            .await?;
        if !out.status.success() {
            return Err(VmmError::Command {
                cmd: format!("cp {}", from.display()),
                code: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        Ok(())
    }
}

/// `clonefile(2)` of `from` to `to` (which must not exist); a plain copy
/// when the volume cannot clone (not APFS, or another volume).
#[cfg(target_os = "macos")]
pub fn clone_file(from: &Path, to: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = |p: &Path| {
        std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(|e| VmmError::other(e.to_string()))
    };
    let (src, dst) = (c(from)?, c(to)?);
    // SAFETY: two valid C strings; no flags.
    if unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), 0) } == 0 {
        return Ok(());
    }
    let e = std::io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::ENOTSUP) | Some(libc::EXDEV) => {
            std::fs::copy(from, to)?;
            Ok(())
        }
        _ => Err(VmmError::other(format!(
            "clone {} to {}: {e}",
            from.display(),
            to.display()
        ))),
    }
}

/// Writes every data extent of sparse file `from` into `to` at the same
/// offsets (a diff snapshot's changed pages over a copy of its base).
/// Returns the bytes written.
#[cfg(not(unix))]
pub fn overlay_data(from: &Path, to: &Path) -> Result<u64> {
    let _ = (from, to);
    Err(super::unix_only("overlay_data"))
}

/// Writes every data extent of sparse file `from` into `to` at the same
/// offsets (a diff snapshot's changed pages over a copy of its base).
/// Returns the bytes written.
#[cfg(unix)]
pub fn overlay_data(from: &Path, to: &Path) -> Result<u64> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileExt;
    let src = std::fs::File::open(from)?;
    let dst = std::fs::OpenOptions::new().write(true).open(to)?;
    let len = src.metadata()?.len();
    if dst.metadata()?.len() < len {
        dst.set_len(len)?;
    }
    let fd = src.as_raw_fd();
    let mut buf = vec![0u8; 1 << 20];
    let (mut off, mut written) = (0u64, 0u64);
    while off < len {
        // SAFETY: lseek on an open descriptor; ENXIO means no data past `off`.
        let data = unsafe { libc::lseek(fd, off as libc::off_t, libc::SEEK_DATA) };
        if data < 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::ENXIO) {
                break;
            }
            return Err(e.into());
        }
        let hole = unsafe { libc::lseek(fd, data, libc::SEEK_HOLE) };
        if hole < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let (mut at, end) = (data as u64, (hole as u64).min(len));
        while at < end {
            let n = ((end - at) as usize).min(buf.len());
            src.read_exact_at(&mut buf[..n], at)?;
            dst.write_all_at(&buf[..n], at)?;
            at += n as u64;
            written += n as u64;
        }
        off = end;
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Firecracker diff snapshots (overlay_data's only caller) exist on Linux
    // hosts only. APFS reports SEEK_DATA/SEEK_HOLE at its own allocation
    // granularity, so on macOS the holes of this sparse file read back as data.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_diff_lands_on_its_base_at_its_offsets() {
        use std::os::unix::fs::FileExt;
        let d = tempfile::tempdir().unwrap();
        let (base, diff) = (d.path().join("base"), d.path().join("diff"));
        let page = 4096u64;
        std::fs::write(&base, vec![1u8; (8 * page) as usize]).unwrap();
        // A sparse diff: pages 2 and 6 changed.
        let f = std::fs::File::create(&diff).unwrap();
        f.set_len(8 * page).unwrap();
        f.write_all_at(&vec![9u8; page as usize], 2 * page).unwrap();
        f.write_all_at(&vec![7u8; page as usize], 6 * page).unwrap();
        drop(f);
        let n = overlay_data(&diff, &base).unwrap();
        let out = std::fs::read(&base).unwrap();
        assert_eq!(out.len() as u64, 8 * page);
        for (i, chunk) in out.chunks(page as usize).enumerate() {
            let want = match i {
                2 => 9,
                6 => 7,
                _ => 1,
            };
            assert!(chunk.iter().all(|b| *b == want), "page {i}");
        }
        // Only the data extents were copied (filesystems may round them
        // up, never down).
        assert!((2 * page..=8 * page).contains(&n), "{n}");
    }

    #[test]
    fn merged_tar_keeps_ownership_and_links() {
        let dir = tempfile::tempdir().unwrap();
        let mk = |name: &str, f: &dyn Fn(&mut tar::Builder<Vec<u8>>)| {
            let mut b = tar::Builder::new(Vec::new());
            f(&mut b);
            let p = dir.path().join(name);
            std::fs::write(&p, b.into_inner().unwrap()).unwrap();
            p
        };
        let file = |b: &mut tar::Builder<Vec<u8>>, path: &str, data: &[u8], uid: u64| {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Regular);
            h.set_size(data.len() as u64);
            h.set_mode(0o4755);
            h.set_uid(uid);
            b.append_data(&mut h, path, data).unwrap();
        };
        let l0 = mk("l0.tar", &|b| {
            file(b, "bin/su", b"su", 0);
            file(b, "home/cua/.profile", b"p", 1000);
            file(b, "gone", b"x", 0);
        });
        let l1 = mk("l1.tar", &|b| {
            file(b, ".wh.gone", b"", 0);
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Link);
            h.set_size(0);
            b.append_link(&mut h, "bin/su2", "bin/su").unwrap();
        });
        let mut out = Vec::new();
        write_tar(&Tree::read(&[l0, l1]).unwrap(), &mut out).unwrap();
        let mut a = tar::Archive::new(&out[..]);
        let mut seen = Vec::new();
        for e in a.entries().unwrap() {
            let e = e.unwrap();
            let p = e.path().unwrap().display().to_string();
            match p.as_str() {
                "bin/su" => assert_eq!(e.header().mode().unwrap(), 0o4755),
                "home/cua/.profile" => assert_eq!(e.header().uid().unwrap(), 1000),
                "bin" | "home" | "home/cua" => {
                    assert!(e.header().entry_type().is_dir());
                    assert_eq!(e.header().mode().unwrap(), 0o755);
                }
                "bin/su2" => assert_eq!(
                    e.link_name().unwrap().unwrap().display().to_string(),
                    "bin/su"
                ),
                other => panic!("unexpected {other}"),
            }
            seen.push(p);
        }
        assert_eq!(seen.len(), 6, "{seen:?}");
    }

    /// An entry with extended attributes and a long path or target has all of
    /// it in one PAX header, right before it, and no GNU long-name records.
    #[test]
    fn long_names_and_extended_attributes_share_one_pax_header() {
        use super::super::layers::testing::{Layer, save};
        use tar::EntryType as T;
        let cap = [("SCHILY.xattr.security.capability", &b"\x01\x00\x00\x02"[..])];
        let long = |c: &str| format!("{}/{}", c.repeat(90), c.repeat(90));
        let (file, link, to) = (long("f"), long("l"), long("t"));
        let d = tempfile::tempdir().unwrap();
        let layers = save(
            d.path(),
            vec![
                Layer::default()
                    .pax(&cap)
                    .file(&file, b"ping")
                    .pax(&cap)
                    .symlink(&link, Path::new(&to))
                    .pax(&cap)
                    .file("short", b"s"),
            ],
        );
        let mut out = Vec::new();
        write_tar(&Tree::read(&layers).unwrap(), &mut out).unwrap();

        let mut raw = tar::Archive::new(&out[..]);
        let types: Vec<T> = raw
            .entries()
            .unwrap()
            .raw(true)
            .map(|e| e.unwrap().header().entry_type())
            .collect();
        assert!(!types.contains(&T::GNULongName) && !types.contains(&T::GNULongLink));
        assert_eq!(types.iter().filter(|t| **t == T::XHeader).count(), 3);

        let mut seen = 0;
        for e in tar::Archive::new(&out[..]).entries().unwrap() {
            let mut e = e.unwrap();
            let path = String::from_utf8(e.path_bytes().into_owned()).unwrap();
            if e.header().entry_type().is_dir() {
                continue;
            }
            let target = e.link_name_bytes().map(|t| t.into_owned());
            let mut px: Vec<(String, Vec<u8>)> = Vec::new();
            for x in e.pax_extensions().unwrap().unwrap() {
                let x = x.unwrap();
                px.push((x.key().unwrap().into(), x.value_bytes().to_vec()));
            }
            assert!(px.contains(&(cap[0].0.into(), cap[0].1.to_vec())));
            let mut data = Vec::new();
            e.read_to_end(&mut data).unwrap();
            if path == file {
                assert_eq!(data, b"ping");
            } else if path == link {
                assert_eq!(target.unwrap(), to.as_bytes());
            } else {
                assert_eq!(
                    (path.as_str(), px.len(), &data[..]),
                    ("short", 1, &b"s"[..])
                );
            }
            seen += 1;
        }
        assert_eq!(seen, 3);
    }

    /// The in-process squashfs (macOS) holds the merged tree as `sqfstar`
    /// would: owners, modes, links, devices, parents a layer leaves out, and
    /// the extended attributes listed for the guest init.
    #[test]
    fn the_native_squashfs_holds_the_merged_tree() {
        use backhand::{FilesystemReader, InnerNode};
        let dir = tempfile::tempdir().unwrap();
        let mut b = tar::Builder::new(Vec::new());
        let file = |b: &mut tar::Builder<Vec<u8>>, path: &str, data: &[u8], mode: u32, uid: u64| {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Regular);
            h.set_size(data.len() as u64);
            h.set_mode(mode);
            h.set_uid(uid);
            h.set_gid(uid);
            h.set_mtime(1_700_000_000);
            b.append_data(&mut h, path, data).unwrap();
        };
        let mut d = tar::Header::new_gnu();
        d.set_entry_type(tar::EntryType::Directory);
        d.set_mode(0o750);
        d.set_uid(1000);
        d.set_size(0);
        b.append_data(&mut d, "home/cua/", &[][..]).unwrap();
        file(&mut b, "home/cua/.profile", b"profile", 0o644, 1000);
        let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        file(&mut b, "usr/bin/big", &big, 0o755, 0);
        // A capability, as a PAX header (the way image layers carry them).
        b.append_pax_extensions([("SCHILY.xattr.security.capability", &b"\x01\x00\x00\x02"[..])])
            .unwrap();
        file(&mut b, "usr/bin/ping", b"ping", 0o4755, 0);
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Link);
        h.set_size(0);
        b.append_link(&mut h, "usr/bin/pong", "usr/bin/ping")
            .unwrap();
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        b.append_link(&mut h, "bin", "usr/bin").unwrap();
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Char);
        h.set_size(0);
        h.set_mode(0o666);
        h.set_device_major(1).unwrap();
        h.set_device_minor(3).unwrap();
        b.append_data(&mut h, "dev/null", &[][..]).unwrap();
        let layer = dir.path().join("l0.tar");
        std::fs::write(&layer, b.into_inner().unwrap()).unwrap();
        let out = dir.path().join("rootfs.sqfs");
        build_squashfs_native(&[layer], &out).unwrap();
        assert!(
            std::fs::read_dir(out.parent().unwrap())
                .unwrap()
                .flatten()
                .all(|e| !e.file_name().to_string_lossy().contains("partial")),
            "the spool is removed"
        );

        let fs = FilesystemReader::from_reader(std::io::BufReader::new(
            std::fs::File::open(&out).unwrap(),
        ))
        .unwrap();
        let node = |p: &str| {
            fs.files()
                .find(|n| n.fullpath == Path::new(p))
                .unwrap_or_else(|| panic!("{p} is missing"))
        };
        let read = |p: &str| -> Vec<u8> {
            let InnerNode::File(f) = &node(p).inner else {
                panic!("{p} is not a file")
            };
            let mut v = Vec::new();
            fs.file(f).reader().read_to_end(&mut v).unwrap();
            v
        };
        assert_eq!(read("/home/cua/.profile"), b"profile");
        assert_eq!(read("/usr/bin/big"), big, "a multi-block file");
        assert_eq!(read("/usr/bin/pong"), b"ping", "a hard link is a copy");
        let cua = node("/home/cua");
        assert_eq!((cua.header.permissions, cua.header.uid), (0o750, 1000));
        let ping = node("/usr/bin/ping");
        assert_eq!(ping.header.permissions, 0o4755, "setuid kept");
        assert_eq!(node("/usr").header.permissions, 0o755, "an implicit parent");
        match &node("/bin").inner {
            InnerNode::Symlink(l) => assert_eq!(l.link, Path::new("usr/bin")),
            _ => panic!("/bin is not a symlink"),
        }
        match &node("/dev/null").inner {
            InnerNode::CharacterDevice(c) => assert_eq!(c.device_number, squashfs_dev(1, 3)),
            _ => panic!("/dev/null is not a device"),
        }
        let listed: Vec<cua_microvm_init::Xattr> =
            serde_json::from_slice(&read(&format!("/{}", cua_microvm_init::XATTRS_FILE))).unwrap();
        // Hard links are copies here, so each needs the attribute.
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].path, "usr/bin/ping");
        assert_eq!(listed[1].path, "usr/bin/pong");
        assert_eq!(listed[0].name, "security.capability");
        assert_eq!(listed[0].value, "AQAAAg==");
        assert_eq!(squashfs_dev(1, 3), 0x103);
    }

    #[test]
    fn squashfs_native_strips_smuggled_xattrs_manifest() {
        use super::super::layers::testing::{Layer, save};
        use backhand::{FilesystemReader, InnerNode};
        use tar::EntryType as T;

        const LIST: &str = cua_microvm_init::XATTRS_FILE;
        let list_path = format!("/{LIST}");
        let forged = br#"[{"path":"bin/sh","name":"security.capability","value":"AQAAAg=="}]"#;

        // Without real extended attributes, the smuggled manifest is absent.
        let d = tempfile::tempdir().unwrap();
        let layers = save(
            d.path(),
            vec![
                Layer::default()
                    .raw(T::Regular, list_path.as_bytes(), b"", 0o644, forged)
                    .file("bin/sh", b"sh"),
            ],
        );
        let out = d.path().join("no-xattrs.sqfs");
        build_squashfs_native(&layers, &out).unwrap();
        let fs = FilesystemReader::from_reader(BufReader::new(std::fs::File::open(&out).unwrap()))
            .unwrap();
        assert!(fs.files().all(|n| n.fullpath != Path::new(&list_path)));
        assert!(fs.files().any(|n| n.fullpath == Path::new("/bin/sh")));

        // With real extended attributes, only the host-generated manifest is written.
        let d = tempfile::tempdir().unwrap();
        let layers = save(
            d.path(),
            vec![
                Layer::default()
                    .raw(T::Regular, list_path.as_bytes(), b"", 0o644, forged)
                    .pax(&[("SCHILY.xattr.security.capability", &b"\x01\x00\x00\x02"[..])])
                    .file("usr/bin/ping", b"ping"),
            ],
        );
        let out = d.path().join("with-xattrs.sqfs");
        build_squashfs_native(&layers, &out).unwrap();
        let fs = FilesystemReader::from_reader(BufReader::new(std::fs::File::open(&out).unwrap()))
            .unwrap();
        let manifest = fs
            .files()
            .find(|n| n.fullpath == Path::new(&list_path))
            .expect("host-generated xattrs manifest");
        let InnerNode::File(f) = &manifest.inner else {
            panic!("xattrs manifest is not a regular file");
        };
        let mut raw = Vec::new();
        fs.file(f).reader().read_to_end(&mut raw).unwrap();
        let listed: Vec<cua_microvm_init::Xattr> = serde_json::from_slice(&raw).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].path, "usr/bin/ping");
        assert_eq!(listed[0].name, "security.capability");
        assert_eq!(listed[0].value, "AQAAAg==");
    }

    #[cfg(unix)]
    #[test]
    fn squashfs_strips_smuggled_xattrs_manifest() {
        use super::super::layers::testing::{Layer, save};
        use std::os::unix::fs::PermissionsExt;
        use tar::EntryType as T;

        const LIST: &str = cua_microvm_init::XATTRS_FILE;
        let list_abs = format!("/{LIST}");
        let forged = br#"[{"path":"bin/sh","name":"security.capability","value":"AQAAAg=="}]"#;
        let cap = [("SCHILY.xattr.security.capability", &b"\x01\x00\x00\x02"[..])];

        let d = tempfile::tempdir().unwrap();
        let stub = d.path().join("sqfstar");
        std::fs::write(
            &stub,
            "#!/bin/sh\nset -eu\nfor last in \"$@\"; do :; done\nexec cat > \"$last\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cases = [
            (
                "file-without-xattrs",
                Layer::default()
                    .raw(T::Regular, list_abs.as_bytes(), b"", 0o644, forged)
                    .file("bin/sh", b"sh"),
                false,
            ),
            (
                "file-with-own-xattr",
                Layer::default()
                    .pax(&[("SCHILY.xattr.user.x", b"v")])
                    .file(LIST, forged)
                    .file("bin/sh", b"sh"),
                false,
            ),
            (
                "file-alongside-real-xattr",
                Layer::default()
                    .raw(T::Regular, list_abs.as_bytes(), b"", 0o644, forged)
                    .pax(&cap)
                    .file("usr/bin/ping", b"ping"),
                true,
            ),
        ];

        for (label, layer, expect_ping) in cases {
            let case_dir = d.path().join(label);
            std::fs::create_dir(&case_dir).unwrap();
            let layers = save(&case_dir, vec![layer]);
            let out = case_dir.join("rootfs.sqfs");
            build_squashfs_with(&stub, &layers, &out).unwrap();
            let tar_bytes = std::fs::read(&out).unwrap();
            let mut archive = tar::Archive::new(&tar_bytes[..]);
            let mut paths = Vec::new();
            let mut ping_has_cap = false;
            for entry in archive.entries().unwrap() {
                let mut entry = entry.unwrap();
                let path = String::from_utf8(entry.path_bytes().into_owned()).unwrap();
                if path == "usr/bin/ping"
                    && let Some(pax) = entry.pax_extensions().unwrap()
                {
                    ping_has_cap = pax
                        .filter_map(std::result::Result::ok)
                        .any(|x| x.key().ok() == Some(cap[0].0) && x.value_bytes() == cap[0].1);
                }
                paths.push(path);
            }
            assert!(
                !paths.iter().any(|p| p == LIST || p == &list_abs),
                "{label}: smuggled manifest remained in tar stream: {paths:?}"
            );
            if expect_ping {
                assert!(ping_has_cap, "{label}: real xattr missing on usr/bin/ping");
            } else {
                assert!(paths.iter().any(|p| p == "bin/sh"), "{label}: {paths:?}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_scratch_template_expands_to_a_sparse_ext4_of_the_asked_size() {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("scratch.ext4");
        expand_template(SCRATCH_TEMPLATE, &disk, 16 << 30).unwrap();
        let md = std::fs::metadata(&disk).unwrap();
        assert_eq!(md.len(), 16 << 30);
        assert!(
            crate::disk::allocated_size(&disk) < 64 << 20,
            "sparse: {} bytes allocated",
            crate::disk::allocated_size(&disk)
        );
        let mut sb = vec![0u8; 1024];
        use std::os::unix::fs::FileExt;
        std::fs::File::open(&disk)
            .unwrap()
            .read_exact_at(&mut sb, 1024)
            .unwrap();
        // A 1 GiB filesystem the guest init grows to the disk's size.
        assert_eq!(cua_microvm_init::ext4_size(&sb), Some((262_144, 4096)));
        assert_eq!(
            cua_microvm_init::ext4_grow_to(262_144, 4096, md.len()),
            Some(4_194_304)
        );
        // Smaller than the image: the image's own size.
        let small = dir.path().join("small.ext4");
        expand_template(SCRATCH_TEMPLATE, &small, 1).unwrap();
        assert_eq!(std::fs::metadata(&small).unwrap().len(), 1 << 30);
        // A damaged template is refused.
        assert!(expand_template(b"nope", &dir.path().join("x"), 1).is_err());
        let mut bad = SCRATCH_TEMPLATE.to_vec();
        bad.truncate(40);
        assert!(expand_template(&bad, &dir.path().join("y"), 1).is_err());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_disk_copy_is_an_apfs_clone_that_diverges() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.img"), dir.path().join("b.img"));
        std::fs::write(&a, vec![7u8; 1 << 20]).unwrap();
        copy_sparse(&a, &b).await.unwrap();
        assert_eq!(std::fs::read(&b).unwrap(), vec![7u8; 1 << 20]);
        std::fs::write(&b, b"changed").unwrap();
        assert_eq!(
            std::fs::read(&a).unwrap(),
            vec![7u8; 1 << 20],
            "the source is untouched"
        );
        assert!(clone_file(&a, &b).is_err(), "never over an existing file");
    }

    #[test]
    fn a_dynamic_init_is_told_apart_from_a_static_one() {
        assert_eq!(elf_interpreter(b"#!/bin/sh\n"), None);
        // A minimal ELF64 header with one PT_LOAD program header: static.
        let mut elf = vec![0u8; 64 + 56];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        elf[32..40].copy_from_slice(&64u64.to_le_bytes());
        elf[54..56].copy_from_slice(&56u16.to_le_bytes());
        elf[56..58].copy_from_slice(&1u16.to_le_bytes());
        elf[64..68].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(elf_interpreter(&elf), Some(None));
        // The same with PT_INTERP pointing at a loader path.
        let path = b"/lib64/ld-linux-x86-64.so.2\0";
        let off = elf.len() as u64;
        elf.extend_from_slice(path);
        elf[64..68].copy_from_slice(&3u32.to_le_bytes());
        elf[64 + 8..64 + 16].copy_from_slice(&off.to_le_bytes());
        elf[64 + 32..64 + 40].copy_from_slice(&(path.len() as u64).to_le_bytes());
        assert_eq!(
            elf_interpreter(&elf),
            Some(Some("/lib64/ld-linux-x86-64.so.2".into()))
        );
    }

    /// A hard link is written as a copy: links to one large file count as
    /// often as they are written, before anything is.
    #[test]
    fn hard_links_count_toward_the_size_of_a_native_squashfs() {
        use super::super::layers::testing::{Layer, save};
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("rootfs.squashfs");
        let linked = |size: u64| {
            let l = Layer::default().sparse("big", size);
            save(
                d.path(),
                vec![(0..4).fold(l, |l, i| l.hardlink(&format!("l{i}"), "big"))],
            )
        };
        let e = build_squashfs_native(&linked(MAX_BYTES / 4), &out).unwrap_err();
        assert!(e.to_string().contains("copy for each hard link"), "{e}");
        let left: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["l0.tar"], "nothing was written");
        build_squashfs_native(&linked(1 << 20), &out).unwrap();
    }

    #[test]
    fn initramfs_is_a_newc_archive_with_the_init() {
        let c = initramfs(b"\x7fELF");
        assert!(c.starts_with(b"070701"));
        let text = String::from_utf8_lossy(&c);
        for name in ["dev/console", "init", "newroot", "TRAILER!!!"] {
            assert!(text.contains(name), "{name}");
        }
        assert_eq!(c.len() % 512, 0);
    }
}
