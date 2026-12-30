// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Directories read one name at a time, never through a link.
//!
//! On Unix a [`Dir`] is an open descriptor and every step below it is an
//! `openat` of one name with `O_NOFOLLOW`, so what was checked is what is
//! read, whatever is renamed or linked meanwhile. With an owner set, nothing
//! another user owns is opened either: a root server that reads a user's
//! records cannot be pointed at a file that user could not read.

use std::fs::File;
use std::io;

/// Why a directory was not opened.
#[derive(Debug)]
pub enum OpenError {
    /// There is none.
    Missing,
    /// It is a link, not a directory, or not the owner's.
    Refused,
    /// The system said no.
    Io(io::Error),
}

pub use imp::Dir;

/// Whether something of user `uid` may be read (`owner` none: anyone's).
#[cfg(unix)]
fn owned(owner: Option<u32>, uid: u32) -> bool {
    owner.is_none_or(|owner| owner == uid)
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::ffi::{CStr, CString};
    use std::os::fd::{AsRawFd as _, FromRawFd as _, IntoRawFd as _};
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    use std::path::Path;

    /// An open directory.
    #[derive(Debug)]
    pub struct Dir {
        file: File,
        owner: Option<u32>,
    }

    impl Dir {
        /// Opens the directory at `path`, which is trusted and may lead
        /// through links. It and everything opened below it must belong to
        /// `owner`, when set.
        pub fn open(path: &Path, owner: Option<u32>) -> Result<Self, OpenError> {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY)
                .open(path);
            Self::checked(file, owner)
        }

        /// Opens the directory `name` in this one.
        pub fn dir(&self, name: &str) -> Result<Self, OpenError> {
            Self::checked(self.open_at(name, libc::O_DIRECTORY), self.owner)
        }

        /// Opens the regular file `name` in this directory. Never waits on a
        /// pipe or device.
        pub fn file(&self, name: &str) -> Option<File> {
            let file = self.open_at(name, libc::O_NONBLOCK).ok()?;
            let meta = file.metadata().ok()?;
            (meta.is_file() && owned(self.owner, meta.uid())).then_some(file)
        }

        /// The names in this directory, in no order. One that is not UTF-8
        /// comes with replacement characters.
        pub fn names(&self) -> io::Result<Names> {
            // Its own descriptor: the stream moves and closes it.
            let fd = self.open_at(".", libc::O_DIRECTORY)?.into_raw_fd();
            // SAFETY: `fd` is an open directory that nothing else uses.
            let stream = unsafe { libc::fdopendir(fd) };
            if stream.is_null() {
                let error = io::Error::last_os_error();
                // SAFETY: fdopendir failed, so `fd` is still ours to close.
                drop(unsafe { File::from_raw_fd(fd) });
                return Err(error);
            }
            Ok(Names { stream })
        }

        /// This directory, read for another `owner`.
        #[cfg(test)]
        pub fn for_owner(self, owner: Option<u32>) -> Self {
            Self { owner, ..self }
        }

        fn checked(file: io::Result<File>, owner: Option<u32>) -> Result<Self, OpenError> {
            let file = file.map_err(|e| match e.raw_os_error() {
                Some(libc::ENOENT) => OpenError::Missing,
                // What `O_NOFOLLOW` and `O_DIRECTORY` answer.
                Some(libc::ELOOP | libc::ENOTDIR) => OpenError::Refused,
                _ => OpenError::Io(e),
            })?;
            let meta = file.metadata().map_err(OpenError::Io)?;
            if !meta.is_dir() || !owned(owner, meta.uid()) {
                return Err(OpenError::Refused);
            }
            Ok(Self { file, owner })
        }

        fn open_at(&self, name: &str, flags: libc::c_int) -> io::Result<File> {
            if name.contains('/') {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let name = CString::new(name)?;
            let flags = flags | libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
            loop {
                // SAFETY: an open descriptor and a NUL-terminated name.
                let fd = unsafe { libc::openat(self.file.as_raw_fd(), name.as_ptr(), flags) };
                if fd >= 0 {
                    // SAFETY: openat just returned `fd`; nothing else owns it.
                    return Ok(unsafe { File::from_raw_fd(fd) });
                }
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }

    /// The names in a [`Dir`].
    pub struct Names {
        stream: *mut libc::DIR,
    }

    impl Iterator for Names {
        type Item = io::Result<String>;

        fn next(&mut self) -> Option<Self::Item> {
            loop {
                // readdir tells its end from a failure by errno alone.
                clear_errno();
                // SAFETY: `stream` is open until drop, and only used here.
                let entry = unsafe { libc::readdir(self.stream) };
                if entry.is_null() {
                    let error = io::Error::last_os_error();
                    return (error.raw_os_error() != Some(0)).then_some(Err(error));
                }
                // SAFETY: a non-null entry has a NUL-terminated name, valid
                // until the next readdir.
                let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
                if name != c"." && name != c".." {
                    return Some(Ok(name.to_string_lossy().into_owned()));
                }
            }
        }
    }

    impl Drop for Names {
        fn drop(&mut self) {
            // SAFETY: opened by fdopendir and closed only here.
            unsafe { libc::closedir(self.stream) };
        }
    }

    fn clear_errno() {
        // SAFETY: the calling thread's own errno.
        unsafe {
            #[cfg(target_vendor = "apple")]
            let errno = libc::__error();
            #[cfg(not(target_vendor = "apple"))]
            let errno = libc::__errno_location();
            *errno = 0;
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    use std::path::{Path, PathBuf};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    };

    /// A directory that was not a link when it was opened. The server only
    /// ever acts as the user it runs as here, so there is no owner to check.
    #[derive(Debug)]
    pub struct Dir(PathBuf);

    impl Dir {
        /// Opens the directory at `path`, which is trusted and may lead
        /// through links.
        pub fn open(path: &Path, _owner: Option<u32>) -> Result<Self, OpenError> {
            Self::checked(path.to_path_buf(), std::fs::metadata(path))
        }

        /// Opens the directory `name` in this one.
        pub fn dir(&self, name: &str) -> Result<Self, OpenError> {
            let path = self.0.join(name);
            let meta = std::fs::symlink_metadata(&path);
            if meta.as_ref().is_ok_and(is_link) {
                return Err(OpenError::Refused);
            }
            Self::checked(path, meta)
        }

        /// Opens the regular file `name` in this directory.
        pub fn file(&self, name: &str) -> Option<File> {
            // The link itself is opened, and then refused.
            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(self.0.join(name))
                .ok()?;
            let meta = file.metadata().ok()?;
            (meta.is_file() && !is_link(&meta)).then_some(file)
        }

        /// The names in this directory, in no order. One that is not Unicode
        /// comes with replacement characters.
        pub fn names(&self) -> io::Result<impl Iterator<Item = io::Result<String>>> {
            Ok(std::fs::read_dir(&self.0)?
                .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned())))
        }

        fn checked(path: PathBuf, meta: io::Result<std::fs::Metadata>) -> Result<Self, OpenError> {
            match meta {
                Ok(meta) if meta.is_dir() => Ok(Self(path)),
                Ok(_) => Err(OpenError::Refused),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Err(OpenError::Missing),
                Err(e) => Err(OpenError::Io(e)),
            }
        }
    }

    /// A symbolic link, a junction or any other reparse point.
    fn is_link(meta: &std::fs::Metadata) -> bool {
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt as _;

    #[test]
    fn everything_opened_must_belong_to_the_owner() {
        assert!(owned(None, 0) && owned(None, 501));
        assert!(owned(Some(0), 0) && owned(Some(501), 501));
        assert!(!owned(Some(501), 0) && !owned(Some(501), 502) && !owned(Some(0), 501));

        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join("sub")).unwrap();
        std::fs::write(home.path().join("file"), b"x").unwrap();
        let me = std::fs::metadata(home.path()).unwrap().uid();

        let mine = Dir::open(home.path(), Some(me)).unwrap();
        assert!(mine.dir("sub").is_ok());
        assert!(mine.file("file").is_some());

        // Each step checks, not only the first.
        let other = Some(me.wrapping_add(1));
        assert!(matches!(
            Dir::open(home.path(), other),
            Err(OpenError::Refused)
        ));
        let theirs = mine.for_owner(other);
        assert!(matches!(theirs.dir("sub"), Err(OpenError::Refused)));
        assert!(theirs.file("file").is_none());
    }

    #[test]
    fn a_name_is_one_step() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("a/b")).unwrap();
        std::fs::write(home.path().join("a/file"), b"x").unwrap();
        let dir = Dir::open(home.path(), None).unwrap();
        assert!(dir.dir("a/b").is_err());
        assert!(dir.file("a/file").is_none());
        assert!(dir.file("a\0").is_none());
        assert!(matches!(dir.dir("none"), Err(OpenError::Missing)));
    }

    #[test]
    fn an_open_directory_stays_the_one_that_was_checked() {
        let home = tempfile::tempdir().unwrap();
        let path = |name: &str| home.path().join(name);
        for (dir, body) in [("run", "own"), ("outside", "secret")] {
            std::fs::create_dir(path(dir)).unwrap();
            std::fs::write(path(dir).join("meta.json"), body).unwrap();
        }
        let run = Dir::open(home.path(), None).unwrap().dir("run").unwrap();
        // Swapped for a link after the check.
        std::fs::rename(path("run"), path("moved")).unwrap();
        std::os::unix::fs::symlink(path("outside"), path("run")).unwrap();
        let read = io::read_to_string(run.file("meta.json").unwrap()).unwrap();
        assert_eq!(read, "own");
        let names: Vec<_> = run.names().unwrap().map(Result::unwrap).collect();
        assert_eq!(names, ["meta.json"]);
    }
}
