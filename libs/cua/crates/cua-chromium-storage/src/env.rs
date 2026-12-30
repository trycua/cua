// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The file system LevelDB sees: one directory, and nothing else.
//!
//! The library's own environment opens whatever path it is handed. A crafted
//! `CURRENT` (`../../x/MANIFEST-000001`) or a symlink inside the store then
//! makes it read, truncate or append to files elsewhere, and new files take
//! the process's umask. This one refuses any path that is not a plain name
//! directly in the store, never follows a symlink, creates files readable by
//! their owner only, and checks the whole store ([`crate::check`]) once the
//! lock is held, before the library parses a byte of it.
//!
//! The library also drops some errors: a compaction that could not write its
//! new tables still retires the old ones, and an old file it could not delete
//! is left in silence. So the first failure is remembered, and refuses every
//! write after it: the manifest then keeps naming the files that are whole.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use rusty_leveldb::env::{Env, FileLock, Logger, RandomAccess};
use rusty_leveldb::{PosixDiskEnv, Result, Status, StatusCode};

/// Opens an existing regular file for reading. A symlink, folder or pipe is
/// an error.
pub(crate) fn open_regular(path: &Path) -> io::Result<File> {
    let f = cua_home::open_no_follow(path, OpenOptions::new().read(true))?;
    if f.metadata()?.is_file() {
        Ok(f)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ))
    }
}

/// Whether changing the store has failed. Clones share the answer.
#[derive(Clone, Default)]
pub(crate) struct Failed(Rc<Cell<bool>>);

impl Failed {
    pub(crate) fn get(&self) -> bool {
        self.0.get()
    }

    /// Does `change`, unless one has failed before.
    fn unless<T>(&self, change: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        if self.get() {
            return Err(io::Error::other("an earlier change to the store failed"));
        }
        self.note(change())
    }

    fn note<T>(&self, result: io::Result<T>) -> io::Result<T> {
        if let Err(e) = &result
            && e.kind() != io::ErrorKind::Interrupted
        {
            self.0.set(true);
        }
        result
    }
}

/// A file of the store being written.
struct StoreFile {
    file: File,
    failed: Failed,
}

impl Write for StoreFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.failed.unless(|| self.file.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.failed.unless(|| self.file.flush())
    }
}

/// The environment of the store at `root` (a canonical path).
pub(crate) struct StoreEnv {
    root: PathBuf,
    locks: RefCell<HashMap<String, File>>,
    clock: PosixDiskEnv,
    failed: Failed,
}

impl StoreEnv {
    pub(crate) fn new(root: PathBuf, failed: Failed) -> StoreEnv {
        StoreEnv {
            root,
            locks: RefCell::default(),
            clock: PosixDiskEnv::new(),
            failed,
        }
    }

    /// `p`, when it names something directly in the store.
    fn member<'a>(&self, p: &'a Path) -> Result<&'a Path> {
        if p.parent() == Some(self.root.as_path()) && p.file_name().is_some() {
            Ok(p)
        } else {
            Err(Status::new(
                StatusCode::PermissionDenied,
                "the store names a file outside its folder",
            ))
        }
    }

    /// Opens a file of the store to write, creating it.
    fn create(&self, p: &Path, opts: &mut OpenOptions) -> Result<File> {
        Ok(cua_home::open_private(self.member(p)?, opts.create(true))?)
    }
}

/// Takes the store's lock without waiting; `Ok(false)` when it is held.
fn try_lock(f: &File) -> io::Result<bool> {
    match f.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(false),
        Err(std::fs::TryLockError::Error(e)) => return Err(e),
    }
    // `try_lock` is flock(2). Chromium locks with fcntl(2), and Linux keeps
    // the two apart: without this one a running browser goes unnoticed. (macOS
    // and Windows have one kind of lock.) An open file description lock
    // conflicts with Chromium's and is ours alone within this process.
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd as _;
        // SAFETY: `flock` is plain data for which zero is valid; the
        // descriptor is open for the length of the call.
        let rc = unsafe {
            let mut whole: libc::flock = std::mem::zeroed();
            whole.l_type = libc::F_WRLCK as _;
            whole.l_whence = libc::SEEK_SET as _;
            libc::fcntl(f.as_raw_fd(), libc::F_OFD_SETLK, &whole)
        };
        if rc == -1 {
            let e = io::Error::last_os_error();
            return match e.raw_os_error() {
                Some(libc::EAGAIN | libc::EACCES) => Ok(false),
                _ => Err(e),
            };
        }
    }
    Ok(true)
}

impl Env for StoreEnv {
    fn open_sequential_file(&self, p: &Path) -> Result<Box<dyn Read>> {
        Ok(Box::new(open_regular(self.member(p)?)?))
    }

    fn open_random_access_file(&self, p: &Path) -> Result<Box<dyn RandomAccess>> {
        let p = self.member(p)?;
        Ok(Box::new(self.failed.note(open_regular(p))?))
    }

    fn open_writable_file(&self, p: &Path) -> Result<Box<dyn Write>> {
        let p = self.member(p)?;
        let file = self.failed.unless(|| {
            let mut opts = OpenOptions::new();
            let f = cua_home::open_private(p, opts.write(true).create(true).truncate(false))?;
            // Emptied only once it is known to be a file of the store.
            f.set_len(0)?;
            Ok(f)
        })?;
        Ok(Box::new(StoreFile {
            file,
            failed: self.failed.clone(),
        }))
    }

    fn open_appendable_file(&self, p: &Path) -> Result<Box<dyn Write>> {
        Ok(Box::new(self.create(p, OpenOptions::new().append(true))?))
    }

    fn exists(&self, p: &Path) -> Result<bool> {
        Ok(p.symlink_metadata().is_ok())
    }

    fn children(&self, _: &Path) -> Result<Vec<PathBuf>> {
        // The library unwraps names as UTF-8; none of its own are anything else.
        Ok(std::fs::read_dir(&self.root)?
            .filter_map(|e| Some(PathBuf::from(e.ok()?.file_name().to_str()?)))
            .collect())
    }

    fn size_of(&self, p: &Path) -> Result<usize> {
        Ok(open_regular(self.member(p)?)?.metadata()?.len() as usize)
    }

    fn delete(&self, p: &Path) -> Result<()> {
        let removed = match std::fs::remove_file(self.member(p)?) {
            // One that is not there is removed already.
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            removed => removed,
        };
        Ok(self.failed.note(removed)?)
    }

    fn mkdir(&self, _: &Path) -> Result<()> {
        Ok(cua_home::create_private_dir(&self.root)?)
    }

    fn rmdir(&self, _: &Path) -> Result<()> {
        Err(Status::new(
            StatusCode::NotSupported,
            "a store is never removed",
        ))
    }

    fn rename(&self, old: &Path, new: &Path) -> Result<()> {
        let (old, new) = (self.member(old)?, self.member(new)?);
        Ok(self.failed.unless(|| std::fs::rename(old, new))?)
    }

    fn lock(&self, p: &Path) -> Result<FileLock> {
        let id = p.to_string_lossy().into_owned();
        let f = self.create(p, OpenOptions::new().write(true).truncate(false))?;
        if !try_lock(&f)? {
            return Err(Status::new(
                StatusCode::LockError,
                "the database is in use by another process",
            ));
        }
        crate::check::store(&self.root).map_err(|e| Status::new(StatusCode::Corruption, &e))?;
        self.locks.borrow_mut().insert(id.clone(), f);
        Ok(FileLock { id })
    }

    fn unlock(&self, l: FileLock) -> Result<()> {
        // Closing the file releases both kinds of lock.
        self.locks.borrow_mut().remove(&l.id);
        Ok(())
    }

    fn new_logger(&self, p: &Path) -> Result<Logger> {
        Ok(Logger::new(self.open_appendable_file(p)?))
    }

    fn micros(&self) -> u64 {
        self.clock.micros()
    }

    fn sleep_for(&self, micros: u32) {
        self.clock.sleep_for(micros);
    }
}
