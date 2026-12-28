//! Opens an entry of a shared folder so that a symlink swapped in after the
//! path was checked cannot lead elsewhere.
//!
//! On Unix the folder is opened once and its real path verified on the
//! descriptor; everything below it is then opened one component at a time,
//! relative to the last descriptor and never through a symlink. Callers
//! resolve the symlinks they allow first and pass the result. A FIFO is
//! refused instead of waited on.
//!
//! Elsewhere the path is resolved again right before the open.

use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io;
use std::path::Path;
use std::time::SystemTime;

pub(crate) use sys::{Dir, Entries, open};

/// What [`open`] found.
pub(crate) enum Node {
    File(File, Metadata),
    Dir(Dir),
}

/// What an entry of a folder is, without following it.
pub(crate) enum Entry {
    File {
        len: u64,
        modified: Option<SystemTime>,
    },
    Dir {
        modified: Option<SystemTime>,
    },
    Symlink,
    Other,
}

/// The error for a path that no longer leads where it did when checked.
/// Unlike a permission error of the system it has no OS code.
fn moved() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "the path changed")
}

/// Whether `e` says the path leads elsewhere now.
pub(crate) fn is_moved(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::PermissionDenied && e.raw_os_error().is_none()
}

fn not_served() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        "neither a regular file nor a folder",
    )
}

#[cfg(unix)]
mod sys {
    use super::*;
    use std::ffi::{CStr, CString};
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::{Component, PathBuf};
    use std::ptr::NonNull;
    use std::time::Duration;

    /// Opens a folder only to go through it, which needs no read permission.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const THROUGH: libc::c_int = libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW;
    #[cfg(target_vendor = "apple")]
    const THROUGH: libc::c_int = libc::O_SEARCH | libc::O_DIRECTORY | libc::O_NOFOLLOW;
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    const THROUGH: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;

    /// A folder open for reading its entries.
    pub(crate) struct Dir(File);

    impl Dir {
        pub(crate) fn metadata(&self) -> io::Result<Metadata> {
            self.0.metadata()
        }
    }

    /// Opens `rel` below the canonical folder `base`.
    pub(crate) fn open(base: &Path, rel: &Path) -> io::Result<Node> {
        let mut names = Vec::new();
        for c in rel.components() {
            match c {
                Component::Normal(n) => names.push(n),
                _ => return Err(moved()),
            }
        }
        let root = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(THROUGH)
            .open(base)
            .map_err(link_is_moved)?;
        if real_path(root.as_fd())? != base {
            return Err(moved());
        }
        let mut at = OwnedFd::from(root);
        let Some((leaf, folders)) = names.split_last() else {
            let own = open_at(
                at.as_fd(),
                OsStr::new("."),
                libc::O_RDONLY | libc::O_DIRECTORY,
            )?;
            return Ok(Node::Dir(Dir(own.into())));
        };
        for name in folders {
            at = open_at(at.as_fd(), name, THROUGH)?;
        }
        let file = File::from(open_at(
            at.as_fd(),
            leaf,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )?);
        let meta = file.metadata()?;
        if meta.is_dir() {
            Ok(Node::Dir(Dir(file)))
        } else if meta.is_file() {
            Ok(Node::File(file, meta))
        } else {
            Err(not_served())
        }
    }

    /// A symlink (or a file) where a folder was resolved: the path changed.
    fn link_is_moved(e: io::Error) -> io::Error {
        match e.raw_os_error() {
            Some(libc::ELOOP | libc::ENOTDIR) => moved(),
            _ => e,
        }
    }

    fn open_at(dir: BorrowedFd<'_>, name: &OsStr, flags: libc::c_int) -> io::Result<OwnedFd> {
        let name = CString::new(name.as_bytes())?;
        loop {
            // SAFETY: `dir` is open and `name` is NUL-terminated for the call.
            let fd =
                unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags | libc::O_CLOEXEC) };
            if fd >= 0 {
                // SAFETY: `fd` was just opened and nothing else owns it.
                return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(link_is_moved(e));
            }
        }
    }

    /// Where the open `fd` really is.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn real_path(fd: BorrowedFd<'_>) -> io::Result<PathBuf> {
        std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))
    }

    /// Where the open `fd` really is.
    #[cfg(target_vendor = "apple")]
    fn real_path(fd: BorrowedFd<'_>) -> io::Result<PathBuf> {
        let mut buf = [0u8; libc::PATH_MAX as usize];
        // SAFETY: F_GETPATH writes at most PATH_MAX bytes, NUL included.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) } == -1 {
            return Err(io::Error::last_os_error());
        }
        let path = CStr::from_bytes_until_nul(&buf).map_err(io::Error::other)?;
        Ok(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
    }

    /// No way to ask this system: nothing is served.
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    fn real_path(_fd: BorrowedFd<'_>) -> io::Result<PathBuf> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// The names in a folder, read from its descriptor.
    pub(crate) struct Entries(NonNull<libc::DIR>);

    impl Entries {
        pub(crate) fn of(dir: Dir) -> io::Result<Entries> {
            let fd = dir.0.into_raw_fd();
            // SAFETY: `fd` is an open folder this call owns; on success the
            // stream owns it.
            match NonNull::new(unsafe { libc::fdopendir(fd) }) {
                Some(stream) => Ok(Entries(stream)),
                None => {
                    let e = io::Error::last_os_error();
                    // SAFETY: fdopendir failed, so `fd` is still ours to close.
                    drop(unsafe { OwnedFd::from_raw_fd(fd) });
                    Err(e)
                }
            }
        }

        /// What `name` is, looked up in this very folder.
        pub(crate) fn entry(&self, name: &OsStr) -> io::Result<Entry> {
            let name = CString::new(name.as_bytes())?;
            let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
            // SAFETY: the stream is open, `name` is NUL-terminated and `st`
            // has room for the result.
            let r = unsafe {
                libc::fstatat(
                    libc::dirfd(self.0.as_ptr()),
                    name.as_ptr(),
                    st.as_mut_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if r != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: fstatat succeeded, so it filled `st`.
            let st = unsafe { st.assume_init() };
            let modified = u64::try_from(st.st_mtime)
                .ok()
                .map(|s| SystemTime::UNIX_EPOCH + Duration::from_secs(s));
            Ok(match st.st_mode & libc::S_IFMT {
                libc::S_IFREG => Entry::File {
                    len: u64::try_from(st.st_size).unwrap_or(0),
                    modified,
                },
                libc::S_IFDIR => Entry::Dir { modified },
                libc::S_IFLNK => Entry::Symlink,
                _ => Entry::Other,
            })
        }
    }

    impl Iterator for Entries {
        type Item = OsString;

        fn next(&mut self) -> Option<OsString> {
            // SAFETY: the stream is open and only used here; the entry is
            // copied before the next call.
            unsafe {
                let e = libc::readdir(self.0.as_ptr());
                if e.is_null() {
                    return None;
                }
                let name = CStr::from_ptr((*e).d_name.as_ptr());
                Some(OsString::from_vec(name.to_bytes().to_vec()))
            }
        }
    }

    impl Drop for Entries {
        fn drop(&mut self) {
            // SAFETY: the stream is open and not used again.
            unsafe { libc::closedir(self.0.as_ptr()) };
        }
    }
}

#[cfg(not(unix))]
mod sys {
    use super::*;
    use std::path::PathBuf;

    /// A folder, by its resolved path.
    pub(crate) struct Dir(PathBuf);

    impl Dir {
        pub(crate) fn metadata(&self) -> io::Result<Metadata> {
            std::fs::metadata(&self.0)
        }
    }

    /// Opens `rel` below the canonical folder `base`.
    pub(crate) fn open(base: &Path, rel: &Path) -> io::Result<Node> {
        let path = base.join(rel);
        if std::fs::canonicalize(&path)? != path {
            return Err(moved());
        }
        if std::fs::metadata(&path)?.is_dir() {
            return Ok(Node::Dir(Dir(path)));
        }
        let file = File::open(&path)?;
        let meta = file.metadata()?;
        if meta.is_file() {
            Ok(Node::File(file, meta))
        } else {
            Err(not_served())
        }
    }

    /// The names in a folder.
    pub(crate) struct Entries {
        dir: PathBuf,
        names: std::fs::ReadDir,
    }

    impl Entries {
        pub(crate) fn of(dir: Dir) -> io::Result<Entries> {
            Ok(Entries {
                names: std::fs::read_dir(&dir.0)?,
                dir: dir.0,
            })
        }

        /// What `name` is.
        pub(crate) fn entry(&self, name: &OsStr) -> io::Result<Entry> {
            let meta = std::fs::symlink_metadata(self.dir.join(name))?;
            let modified = meta.modified().ok();
            Ok(if meta.is_symlink() {
                Entry::Symlink
            } else if meta.is_dir() {
                Entry::Dir { modified }
            } else if meta.is_file() {
                Entry::File {
                    len: meta.len(),
                    modified,
                }
            } else {
                Entry::Other
            })
        }
    }

    impl Iterator for Entries {
        type Item = OsString;

        fn next(&mut self) -> Option<OsString> {
            self.names.next()?.ok().map(|e| e.file_name())
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    /// `<tmp>/site/{a.txt,sub/b.txt}` and `<tmp>/out/b.txt`, canonical.
    fn tree() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(d.path()).unwrap();
        let (site, out) = (top.join("site"), top.join("out"));
        std::fs::create_dir_all(site.join("sub")).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(site.join("a.txt"), "a").unwrap();
        std::fs::write(site.join("sub/b.txt"), "b").unwrap();
        std::fs::write(out.join("b.txt"), "OUTSIDE").unwrap();
        (d, site, out)
    }

    fn is_file(base: &Path, rel: &str) -> bool {
        matches!(open(base, Path::new(rel)), Ok(Node::File(..)))
    }

    fn refused(base: &Path, rel: &str) -> bool {
        matches!(open(base, Path::new(rel)), Err(e) if is_moved(&e))
    }

    #[test]
    fn a_leaf_swapped_for_a_symlink_after_the_check_is_refused() {
        let (_d, site, out) = tree();
        assert!(is_file(&site, "a.txt"));
        std::fs::remove_file(site.join("a.txt")).unwrap();
        symlink(out.join("b.txt"), site.join("a.txt")).unwrap();
        assert!(refused(&site, "a.txt"));
    }

    #[test]
    fn a_folder_swapped_for_a_symlink_after_the_check_is_refused() {
        let (_d, site, out) = tree();
        assert!(is_file(&site, "sub/b.txt"));
        std::fs::rename(site.join("sub"), site.join("old")).unwrap();
        symlink(&out, site.join("sub")).unwrap();
        assert!(refused(&site, "sub/b.txt"));
        assert!(refused(&site, "sub"));
    }

    #[test]
    fn a_root_that_leads_elsewhere_is_refused() {
        let (_d, site, out) = tree();
        // Through a symlink above it, then as a symlink itself.
        let top = site.parent().unwrap();
        symlink(top, top.join("alias")).unwrap();
        assert!(refused(&top.join("alias/out"), "b.txt"));
        std::fs::rename(&site, top.join("old")).unwrap();
        symlink(&out, &site).unwrap();
        assert!(refused(&site, "b.txt"));
        assert!(refused(&site, ""));
    }

    #[test]
    fn nothing_climbs_out() {
        let (_d, site, _) = tree();
        assert!(refused(&site, "../out/b.txt"));
        assert!(refused(&site, "/etc/hosts"));
    }

    #[test]
    fn a_folder_without_read_permission_is_passed_through() {
        use std::os::unix::fs::PermissionsExt;
        let (_d, site, _) = tree();
        let mode = |m| std::fs::set_permissions(&site, PermissionsExt::from_mode(m)).unwrap();
        mode(0o311);
        let ok = is_file(&site, "sub/b.txt");
        mode(0o755);
        assert!(ok);
    }

    #[test]
    fn a_listing_stays_with_the_folder_that_was_opened() {
        let (_d, site, out) = tree();
        let Ok(Node::Dir(dir)) = open(&site, Path::new("sub")) else {
            panic!("a folder")
        };
        std::fs::write(out.join("secret.txt"), "x").unwrap();
        std::fs::rename(site.join("sub"), site.join("old")).unwrap();
        symlink(&out, site.join("sub")).unwrap();
        let entries = Entries::of(dir).unwrap();
        let info = entries.entry(OsStr::new("b.txt")).unwrap();
        assert!(matches!(info, Entry::File { len: 1, .. }));
        let names: Vec<_> = entries.collect();
        assert!(names.contains(&"b.txt".into()), "{names:?}");
        assert!(!names.contains(&"secret.txt".into()), "{names:?}");
    }
}
