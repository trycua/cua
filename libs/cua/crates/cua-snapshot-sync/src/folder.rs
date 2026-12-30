//! Files in a folder others write to too (a NAS share, a Cua Volume that
//! Spaces mount).
//!
//! Anyone with the folder can replace what is in it at any time, so a path in
//! it is never followed by name: every step below the folder is opened
//! without following links, and only regular files are read. The folder
//! itself is the one its owner named, link or not.

use std::io;
use std::path::Path;

fn refused(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, what)
}

/// Opens the regular file `key` (its steps from `root`) for reading.
pub(crate) fn open(root: &Path, key: &[&str]) -> io::Result<std::fs::File> {
    let f = imp::open(root, key)?;
    if !f.metadata()?.is_file() {
        return Err(refused("not a regular file"));
    }
    Ok(f)
}

pub(crate) use imp::{create, remove};

#[cfg(unix)]
mod imp {
    use std::ffi::{CStr, CString};
    use std::io;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::path::Path;

    fn c(name: &str) -> io::Result<CString> {
        CString::new(name).map_err(|_| super::refused("not a file name"))
    }

    fn ok(r: libc::c_int) -> io::Result<()> {
        if r < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// `openat` in `dir`, never following a link.
    fn open_at(dir: &OwnedFd, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
        let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        loop {
            // SAFETY: `dir` is open and `name` is a C string, both for the
            // length of the call. The mode is read only with `O_CREAT`.
            let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, 0o600) };
            if fd >= 0 {
                // SAFETY: `openat` just returned it, and nothing else has it.
                return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
            }
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EINTR) => {}
                // A link where a file, or a link or file where a directory,
                // must be.
                Some(libc::ELOOP | libc::ENOTDIR) => {
                    return Err(super::refused("a link or a file is in its place"));
                }
                _ => return Err(e),
            }
        }
    }

    /// The directory of `key` in `root` (made when asked to) and its name.
    fn parent(root: &Path, key: &[&str], make: bool) -> io::Result<(OwnedFd, CString)> {
        let (name, dirs) = key
            .split_last()
            .ok_or_else(|| super::refused("no file name"))?;
        if make {
            std::fs::create_dir_all(root)?;
        }
        let mut at: OwnedFd = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(root)?
            .into();
        for d in dirs {
            let d = c(d)?;
            if make {
                // SAFETY: as in `open_at`.
                match ok(unsafe { libc::mkdirat(at.as_raw_fd(), d.as_ptr(), 0o777) }) {
                    Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                    _ => {}
                }
            }
            at = open_at(&at, &d, libc::O_RDONLY | libc::O_DIRECTORY)?;
        }
        Ok((at, c(name)?))
    }

    pub(super) fn open(root: &Path, key: &[&str]) -> io::Result<std::fs::File> {
        let (dir, name) = parent(root, key, false)?;
        // Not blocking: a pipe somebody left there has no writer.
        open_at(&dir, &name, libc::O_RDONLY | libc::O_NONBLOCK).map(Into::into)
    }

    fn unlink(dir: &OwnedFd, name: &CStr) -> io::Result<()> {
        // SAFETY: as in `open_at`.
        ok(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) })
    }

    /// A file being written beside where it goes, under a name no other
    /// writer uses: removed again unless it is moved there.
    pub(crate) struct Pending {
        dir: OwnedFd,
        tmp: CString,
        name: CString,
    }

    impl Pending {
        /// Moves it into place, replacing what is there (a link itself, not
        /// what it names).
        pub(crate) fn keep(self) -> io::Result<()> {
            // SAFETY: as in `open_at`.
            ok(unsafe {
                libc::renameat(
                    self.dir.as_raw_fd(),
                    self.tmp.as_ptr(),
                    self.dir.as_raw_fd(),
                    self.name.as_ptr(),
                )
            })
            // Moved: dropping it finds nothing to remove.
        }
    }

    impl Drop for Pending {
        fn drop(&mut self) {
            let _ = unlink(&self.dir, &self.tmp);
        }
    }

    /// An owner-only file to write what becomes `key` in `root` to, making
    /// its directories.
    pub(crate) fn create(root: &Path, key: &[&str]) -> io::Result<(std::fs::File, Pending)> {
        let (dir, name) = parent(root, key, true)?;
        let tmp = c(&format!(".part-{:016x}", rand::random::<u64>()))?;
        let file = open_at(&dir, &tmp, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)?;
        Ok((file.into(), Pending { dir, tmp, name }))
    }

    /// Removes `key` in `root`.
    pub(crate) fn remove(root: &Path, key: &[&str]) -> io::Result<()> {
        let (dir, name) = parent(root, key, false)?;
        unlink(&dir, &name)
    }
}

/// Without `openat`: each step is looked at before it is used.
#[cfg(not(unix))]
mod imp {
    use std::io;
    use std::path::{Path, PathBuf};

    use crate::store::TempFile;

    fn place(root: &Path, key: &[&str], make: bool) -> io::Result<PathBuf> {
        let (name, dirs) = key
            .split_last()
            .ok_or_else(|| super::refused("no file name"))?;
        if make {
            std::fs::create_dir_all(root)?;
        }
        let mut at = root.to_path_buf();
        for d in dirs {
            at.push(d);
            if make && std::fs::symlink_metadata(&at).is_err() {
                std::fs::create_dir(&at)?;
            }
            // A link (a junction too) is not a directory here.
            if !std::fs::symlink_metadata(&at)?.is_dir() {
                return Err(super::refused("a link or a file is in its place"));
            }
        }
        Ok(at.join(name))
    }

    pub(super) fn open(root: &Path, key: &[&str]) -> io::Result<std::fs::File> {
        let p = place(root, key, false)?;
        if !std::fs::symlink_metadata(&p)?.is_file() {
            return Err(super::refused("not a regular file"));
        }
        std::fs::File::open(p)
    }

    pub(crate) struct Pending {
        tmp: TempFile,
        to: PathBuf,
    }

    impl Pending {
        pub(crate) fn keep(self) -> io::Result<()> {
            self.tmp.keep(&self.to)
        }
    }

    pub(crate) fn create(root: &Path, key: &[&str]) -> io::Result<(std::fs::File, Pending)> {
        let to = place(root, key, true)?;
        let tmp = TempFile::beside(&to, "part");
        let mut o = std::fs::OpenOptions::new();
        let file = o.write(true).create_new(true).open(tmp.path())?;
        Ok((file, Pending { tmp, to }))
    }

    pub(crate) fn remove(root: &Path, key: &[&str]) -> io::Result<()> {
        std::fs::remove_file(place(root, key, false)?)
    }
}
