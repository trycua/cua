// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `Move`: renames an entry, replacing the destination without ever leaving
//! its content unrecoverable.
//!
//! Nothing is deleted until the new content is in place:
//! - Requests that cannot succeed (a missing source, a path moved into or
//!   over its own parent) are refused before anything changes.
//! - A file over a file is one atomic `rename`.
//! - When a directory is involved the two entries are swapped atomically
//!   where the file system can, else the old destination is set aside under a
//!   private sibling name and put back if the rename fails.
//! - Across file systems the source is copied to a private sibling of the
//!   destination first, then committed the same way.
//!
//! An interrupted move can leave a `.cua-move-*` sibling holding the content
//! that was set aside. All functions block.

use std::fs::Metadata;
use std::io::{Error, ErrorKind, Result as IoResult};
use std::path::{Path, PathBuf};

use crate::util::random_id;

/// Why a move was refused or failed.
#[derive(Debug)]
pub enum MoveError {
    /// The two paths cannot be moved onto each other.
    Invalid(String),
    /// The destination exists and `overwrite` is off.
    Exists,
    /// An I/O error, with the request path it is about.
    Io(Error, PathBuf),
}

/// Moves `source` to `destination`. On an error both keep their content.
pub fn move_entry(
    source: &Path,
    destination: &Path,
    overwrite: bool,
    create_parents: bool,
) -> Result<(), MoveError> {
    let at_source = |e| MoveError::Io(e, source.to_path_buf());
    let at_destination = |e| MoveError::Io(e, destination.to_path_buf());

    let moved = Entry::probe(source).map_err(at_source)?;
    let (source_parent, source_name) = split(source)?;
    let (parent, name) = split(destination)?;
    let source_parent = source_parent.canonicalize().map_err(at_source)?;
    let from = source_parent.join(source_name);

    let replaced = match Entry::probe(destination) {
        Ok(_) if !overwrite => return Err(MoveError::Exists),
        Ok(entry) => Some(entry),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(at_destination(e)),
    };

    // A real directory cannot move below itself. Checked on the part of the
    // destination that exists, before any parent is created.
    let existing_parent = nearest_existing(parent).map_err(at_destination)?;
    if moved.meta.is_dir() && has_ancestor(&existing_parent, moved.id).map_err(at_destination)? {
        return Err(MoveError::Invalid(format!(
            "cannot move {} into itself ({})",
            source.display(),
            destination.display()
        )));
    }
    if let Some(replaced) = &replaced {
        if replaced.meta.is_dir() && has_ancestor(&source_parent, replaced.id).map_err(at_source)? {
            return Err(MoveError::Invalid(format!(
                "cannot replace {} with {}, which it contains",
                destination.display(),
                source.display()
            )));
        }
    }

    if create_parents {
        std::fs::create_dir_all(parent).map_err(|e| MoveError::Io(e, parent.to_path_buf()))?;
    }
    let parent = parent
        .canonicalize()
        .map_err(|e| MoveError::Io(e, parent.to_path_buf()))?;
    let to = parent.join(name);

    if let Some(replaced) = &replaced {
        if replaced.id == moved.id {
            let same_directory = Entry::probe(&source_parent).map_err(at_source)?.id
                == Entry::probe(&parent).map_err(at_destination)?.id;
            if same_directory && source_name == name {
                return Ok(());
            }
            return rename_same_file(&from, &to, &moved).map_err(at_source);
        }
    }

    match commit(&from, &to, overwrite) {
        Err(e) if e.kind() == ErrorKind::CrossesDevices => {
            move_by_copy(&from, &to, overwrite).map_err(at_destination)
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists && !overwrite => Err(MoveError::Exists),
        other => other.map_err(at_source),
    }
}

/// The parent and the final name of `path`.
fn split(path: &Path) -> Result<(&Path, &std::ffi::OsStr), MoveError> {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) if parent.as_os_str().is_empty() => Ok((Path::new("."), name)),
        (Some(parent), Some(name)) => Ok((parent, name)),
        _ => Err(MoveError::Invalid(format!(
            "{} cannot be moved or replaced",
            path.display()
        ))),
    }
}

/// `path` without symbolic links, or its closest ancestor that exists.
fn nearest_existing(path: &Path) -> IoResult<PathBuf> {
    let mut candidate = path;
    loop {
        match candidate.canonicalize() {
            Err(e) if e.kind() == ErrorKind::NotFound => match candidate.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => candidate = parent,
                _ => return Err(e),
            },
            other => return other,
        }
    }
}

/// Whether the directory `id` is `path` (canonical) or one of its ancestors.
/// Compares identities, so spelling and bind mounts do not matter.
fn has_ancestor(path: &Path, id: FileId) -> IoResult<bool> {
    for ancestor in path.ancestors() {
        if Entry::probe(ancestor)?.id == id {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What identifies a file: its device (volume) and inode (file index).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileId {
    device: u64,
    file: u64,
}

/// One directory entry; a symbolic link is itself, not its target.
struct Entry {
    meta: Metadata,
    id: FileId,
    links: u64,
}

impl Entry {
    #[cfg(unix)]
    fn probe(path: &Path) -> IoResult<Self> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::symlink_metadata(path)?;
        Ok(Self {
            id: FileId {
                device: meta.dev(),
                file: meta.ino(),
            },
            links: meta.nlink(),
            meta,
        })
    }

    #[cfg(windows)]
    fn probe(path: &Path) -> IoResult<Self> {
        use std::os::windows::fs::OpenOptionsExt as _;
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_FLAG_OPEN_REPARSE_POINT,
        };
        let meta = std::fs::symlink_metadata(path)?;
        let file = std::fs::OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        // SAFETY: plain data, valid when zeroed.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: an open handle and a valid out-pointer.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(Error::last_os_error());
        }
        Ok(Self {
            meta,
            id: FileId {
                device: info.dwVolumeSerialNumber.into(),
                file: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            },
            links: info.nNumberOfLinks.into(),
        })
    }
}

/// Renames onto a path that already names the same file: another spelling of
/// one entry on a case-insensitive file system, or a second hard link.
///
/// With several links the two cannot be told apart by looking, and `rename`
/// between hard links is a no-op that keeps both names. Going through a
/// private name settles both cases: the file ends up at `to` only, and always
/// has at least one name.
fn rename_same_file(from: &Path, to: &Path, moved: &Entry) -> IoResult<()> {
    if moved.meta.is_dir() || moved.links <= 1 {
        return std::fs::rename(from, to);
    }
    let private = sibling(from);
    std::fs::rename(from, &private)?;
    if let Err(e) = std::fs::rename(&private, to) {
        return Err(put_back(&private, from, e));
    }
    match std::fs::symlink_metadata(&private) {
        Ok(_) => std::fs::remove_file(&private),
        Err(_) => Ok(()),
    }
}

/// Puts `from` at `to` within one file system, replacing what is there only
/// with `overwrite`.
fn commit(from: &Path, to: &Path, overwrite: bool) -> IoResult<()> {
    if !overwrite {
        return rename_new(from, to);
    }
    let old = match std::fs::symlink_metadata(to) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return std::fs::rename(from, to),
        Err(e) => return Err(e),
    };
    if !is_directory_entry(&old) && !is_directory_entry(&std::fs::symlink_metadata(from)?) {
        return std::fs::rename(from, to);
    }
    replace_entry(from, to, exchange)
}

/// Replaces `to` with `from` where a directory is involved: swaps them with
/// `exchange`, or goes through a backup where that does not exist.
fn replace_entry(
    from: &Path,
    to: &Path,
    exchange: impl Fn(&Path, &Path) -> IoResult<()>,
) -> IoResult<()> {
    match exchange(from, to) {
        // The old destination is now at `from`: hide it, then delete it.
        Ok(()) => {
            let old = sibling(from);
            if let Err(e) = std::fs::rename(from, &old) {
                return Err(match exchange(from, to) {
                    Ok(()) => e,
                    Err(undo) => Error::other(format!(
                        "{e}; the swap with {} could not be undone ({undo}), its old content is at {}",
                        to.display(),
                        from.display()
                    )),
                });
            }
            discard(&old);
            Ok(())
        }
        Err(e) if cannot_exchange(&e, from, to)? => replace_with_backup(from, to),
        Err(e) => Err(e),
    }
}

/// Whether `exchange` failed because these two can never be swapped here,
/// while plain renames may still work. Any other error, such as a missing
/// permission, would stop those too.
fn cannot_exchange(error: &Error, from: &Path, to: &Path) -> IoResult<bool> {
    #[cfg(unix)]
    if matches!(
        error.raw_os_error(),
        Some(libc::EINVAL | libc::ENOSYS | libc::ENOTSUP)
    ) {
        return Ok(true);
    }
    match error.kind() {
        ErrorKind::Unsupported => Ok(true),
        // Within one file system: an overlay lower-layer directory (see
        // `replace_with_backup`).
        ErrorKind::CrossesDevices => {
            Ok(Entry::probe(from)?.id.device == Entry::probe(to)?.id.device)
        }
        _ => Ok(false),
    }
}

/// Replaces `to` where the two cannot be swapped atomically.
fn replace_with_backup(from: &Path, to: &Path) -> IoResult<()> {
    let backup = sibling(to);
    match std::fs::rename(to, &backup) {
        Err(e) if e.kind() == ErrorKind::CrossesDevices => {
            // An overlay file system does not rename a directory of its lower
            // layer, not even in place. Back it up by copying.
            stage_copy(to, &backup)?;
            if let Err(e) = remove_any(to) {
                return Err(Error::new(
                    e.kind(),
                    format!("{e}; a full copy was kept at {}", backup.display()),
                ));
            }
        }
        other => other?,
    }
    if let Err(e) = std::fs::rename(from, to) {
        return Err(put_back(&backup, to, e));
    }
    discard(&backup);
    Ok(())
}

/// Moves across file systems: copy beside `to`, take the source out of the
/// way, commit, and only then delete the source.
fn move_by_copy(from: &Path, to: &Path, overwrite: bool) -> IoResult<()> {
    let staged = sibling(to);
    stage_copy(from, &staged)?;
    // Renaming the source first proves it can be removed while everything can
    // still be undone.
    let retired = sibling(from);
    let retired = match std::fs::rename(from, &retired) {
        Ok(()) => Some(retired),
        // An overlay lower-layer directory (see `replace_with_backup`).
        Err(e) if e.kind() == ErrorKind::CrossesDevices => None,
        Err(e) => {
            discard(&staged);
            return Err(Error::new(
                e.kind(),
                format!("cannot remove {}: {e}", from.display()),
            ));
        }
    };
    if let Err(e) = commit(&staged, to, overwrite) {
        discard(&staged);
        return Err(match &retired {
            Some(retired) => put_back(retired, from, e),
            None => e,
        });
    }
    if let Some(parent) = to.parent() {
        sync_dir(parent);
    }
    match retired {
        Some(retired) => {
            discard(&retired);
            Ok(())
        }
        None => remove_any(from).map_err(|e| {
            Error::new(
                e.kind(),
                format!("moved, but cannot remove {}: {e}", from.display()),
            )
        }),
    }
}

/// Undoes setting `original` aside as `aside` and returns the error to
/// report. If it cannot be undone, the error says where the content is.
fn put_back(aside: &Path, original: &Path, error: Error) -> Error {
    match rename_new(aside, original) {
        Ok(()) => error,
        Err(undo) => Error::other(format!(
            "{error}; {} could not be put back ({undo}), its content is at {}",
            original.display(),
            aside.display()
        )),
    }
}

/// A new private name in the directory of `path`.
fn sibling(path: &Path) -> PathBuf {
    path.with_file_name(format!(".cua-move-{}", random_id(12)))
}

/// Deletes content the move no longer needs. The move itself is decided by
/// then, so a leftover is logged, not reported as a failed move.
fn discard(path: &Path) {
    if let Err(error) = remove_any(path) {
        tracing::warn!(path = %path.display(), %error, "move: could not delete a leftover");
    }
}

fn remove_any(path: &Path) -> IoResult<()> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.is_dir() {
        std::fs::remove_dir_all(path)
    } else if is_directory_entry(&meta) {
        std::fs::remove_dir(path)
    } else {
        std::fs::remove_file(path)
    }
}

/// Whether `rename` treats the entry as a directory. On Windows that includes
/// directory links and junctions.
fn is_directory_entry(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
        meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0
    }
    #[cfg(not(windows))]
    meta.is_dir()
}

/// Copies `from` to the new path `to` and flushes it; removes the partial
/// copy on an error.
fn stage_copy(from: &Path, to: &Path) -> IoResult<()> {
    let mut directories = Vec::new();
    let copied = copy_tree(from, to, &mut directories).and_then(|()| {
        // Innermost first: the outermost directory stays private to this
        // process until everything below it is final.
        for directory in &directories {
            directory.finish()?;
        }
        Ok(())
    });
    if copied.is_err() && std::fs::symlink_metadata(to).is_ok() {
        discard(to);
    }
    copied
}

/// A copied directory: private and writable until it is finished.
struct CopiedDir {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    from: PathBuf,
    to: PathBuf,
    meta: Metadata,
}

/// Copies one entry, listing directories innermost first.
fn copy_tree(from: &Path, to: &Path, directories: &mut Vec<CopiedDir>) -> IoResult<()> {
    let meta = std::fs::symlink_metadata(from)?;
    if meta.is_dir() {
        #[allow(unused_mut)]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder.create(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_tree(&entry.path(), &to.join(entry.file_name()), directories)?;
        }
        directories.push(CopiedDir {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            from: from.to_path_buf(),
            to: to.to_path_buf(),
            meta,
        });
        Ok(())
    } else if meta.file_type().is_symlink() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            std::os::unix::fs::symlink(std::fs::read_link(from)?, to)?;
            // Only root may; a link has no mode that depends on it.
            let _ = std::os::unix::fs::lchown(to, Some(meta.uid()), Some(meta.gid()));
            Ok(())
        }
        #[cfg(windows)]
        {
            let target = std::fs::read_link(from)?;
            if is_directory_entry(&meta) {
                std::os::windows::fs::symlink_dir(&target, to)
            } else {
                std::os::windows::fs::symlink_file(&target, to)
            }
        }
        #[cfg(not(any(unix, windows)))]
        Err(ErrorKind::Unsupported.into())
    } else if meta.is_file() {
        copy_file(from, to)
    } else {
        // Opening a FIFO or a device could block for good.
        Err(not_copyable(from))
    }
}

/// Copies the regular file `from` to the new path `to`.
///
/// Content, owner and mode go through the two open files, so a path swapped
/// meanwhile cannot redirect them. The copy is private until it has its owner:
/// only then does it get the original's mode, which may have set-ID bits.
#[cfg(unix)]
fn copy_file(from: &Path, to: &Path) -> IoResult<()> {
    use std::os::unix::fs::OpenOptionsExt as _;
    // Not blocking: `from` may have become a FIFO since it was looked at.
    let mut src = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(from)?;
    let meta = src.metadata()?;
    if !meta.is_file() {
        return Err(not_copyable(from));
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(to)?;
    std::io::copy(&mut src, &mut file)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    super::xattr::copy_user(from, &file);
    let owned = keep_open_owner(&file, &meta);
    file.set_permissions(permissions(&meta, owned))?;
    if let Ok(modified) = meta.modified() {
        let _ = file.set_modified(modified);
    }
    file.sync_all()
}

/// Copies the regular file `from` to the new path `to`.
#[cfg(not(unix))]
fn copy_file(from: &Path, to: &Path) -> IoResult<()> {
    let mut src = std::fs::File::open(from)?;
    let meta = src.metadata()?;
    if !meta.is_file() {
        return Err(not_copyable(from));
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    std::io::copy(&mut src, &mut file)?;
    if let Ok(modified) = meta.modified() {
        let _ = file.set_modified(modified);
    }
    file.sync_all()?;
    // Last: this may make the copy read-only.
    file.set_permissions(meta.permissions())
}

fn not_copyable(path: &Path) -> Error {
    Error::new(
        ErrorKind::InvalidInput,
        format!(
            "{} is not a file, directory or symbolic link and cannot be moved to another file system",
            path.display()
        ),
    )
}

impl CopiedDir {
    /// Gives the copy its attributes, once its content is complete.
    #[cfg(unix)]
    fn finish(&self) -> IoResult<()> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let dir = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&self.to)?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        super::xattr::copy_user(&self.from, &dir);
        let owned = keep_open_owner(&dir, &self.meta);
        dir.set_permissions(permissions(&self.meta, owned))?;
        // Not every file system can flush a directory.
        let _ = dir.sync_all();
        Ok(())
    }

    /// Gives the copy its attributes, once its content is complete.
    #[cfg(not(unix))]
    fn finish(&self) -> IoResult<()> {
        std::fs::set_permissions(&self.to, self.meta.permissions())
    }
}

/// Gives an open copy the original's owner where this process may (as root).
#[cfg(unix)]
fn keep_open_owner(copy: &std::fs::File, meta: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    std::os::unix::fs::fchown(copy, Some(meta.uid()), Some(meta.gid())).is_ok()
}

/// The permissions of a copy. Without the original's owner, set-user-ID and
/// set-group-ID would grant this process's identity instead, so they go.
#[cfg(unix)]
fn permissions(meta: &Metadata, owned: bool) -> std::fs::Permissions {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = meta.permissions().mode() & 0o7777;
    std::fs::Permissions::from_mode(if owned { mode } else { mode & 0o1777 })
}

/// Flushes a directory's entries, where the platform has that.
fn sync_dir(path: &Path) {
    #[cfg(unix)]
    if let Ok(dir) = std::fs::File::open(path) {
        let _ = dir.sync_all();
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Atomically swaps two existing entries.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn exchange(a: &Path, b: &Path) -> IoResult<()> {
    #[cfg(target_os = "linux")]
    const FLAGS: libc::c_uint = libc::RENAME_EXCHANGE;
    #[cfg(target_os = "macos")]
    const FLAGS: libc::c_uint = libc::RENAME_SWAP;
    rename_flags(a, b, FLAGS)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn exchange(_a: &Path, _b: &Path) -> IoResult<()> {
    Err(ErrorKind::Unsupported.into())
}

/// Renames `from` to `to`, failing if `to` exists. Only a file system that
/// has no such rename gets a check first and a plain rename.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn rename_new(from: &Path, to: &Path) -> IoResult<()> {
    #[cfg(target_os = "linux")]
    const FLAGS: libc::c_uint = libc::RENAME_NOREPLACE;
    #[cfg(target_os = "macos")]
    const FLAGS: libc::c_uint = libc::RENAME_EXCL;
    match rename_flags(from, to, FLAGS) {
        Err(e)
            if matches!(
                e.raw_os_error(),
                Some(libc::EINVAL | libc::ENOSYS | libc::ENOTSUP)
            ) =>
        {
            rename_checked(from, to)
        }
        other => other,
    }
}

#[cfg(windows)]
pub(crate) fn rename_new(from: &Path, to: &Path) -> IoResult<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let wide = |path: &Path| -> Vec<u16> { path.as_os_str().encode_wide().chain([0]).collect() };
    let (from, to) = (wide(from), wide(to));
    // SAFETY: NUL-terminated strings that outlive the call. Without
    // MOVEFILE_REPLACE_EXISTING an existing `to` is an error.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        return Err(Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) fn rename_new(from: &Path, to: &Path) -> IoResult<()> {
    rename_checked(from, to)
}

#[cfg(not(windows))]
fn rename_checked(from: &Path, to: &Path) -> IoResult<()> {
    match std::fs::symlink_metadata(to) {
        Ok(_) => Err(ErrorKind::AlreadyExists.into()),
        Err(e) if e.kind() == ErrorKind::NotFound => std::fs::rename(from, to),
        Err(e) => Err(e),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_flags(from: &Path, to: &Path, flags: libc::c_uint) -> IoResult<()> {
    use std::os::unix::ffi::OsStrExt as _;
    let c = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes());
    let (from, to) = (c(from)?, c(to)?);
    // SAFETY: NUL-terminated strings that outlive the call.
    #[cfg(target_os = "macos")]
    let rc = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), flags) };
    // The raw call: not every libc has the wrapper. It reads its variadic
    // arguments as `long`, so the integers are passed as that.
    // SAFETY: as above.
    #[cfg(target_os = "linux")]
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD as libc::c_long,
            from.as_ptr(),
            libc::AT_FDCWD as libc::c_long,
            to.as_ptr(),
            flags as libc::c_long,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(Error::last_os_error())
    }
}

#[cfg(test)]
mod tests;
