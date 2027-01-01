// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Files under the cua home that more than one process writes (the daemon
//! and CLI runs): a lock, a private write and a rotating log.

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

fn private(o: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        o.mode(0o600);
    }
    o
}

/// Waits for the exclusive lock on the file `path`; released when the
/// returned file is dropped, or by the system when the process ends.
pub(crate) fn exclusive(path: &Path) -> std::io::Result<File> {
    std::fs::create_dir_all(path.parent().expect("lock dir"))?;
    let f = private(OpenOptions::new().write(true).create(true).truncate(false)).open(path)?;
    loop {
        match f.lock() {
            Ok(()) => return Ok(f),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Writes `bytes` to `path` with mode `0600`, atomically: a new file under a
/// random name, renamed over it. The content is never readable by others,
/// not even while it is written.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(path.parent().expect("file dir"))?;
    let tmp = path.with_extension(format!("tmp-{:016x}", rand::random::<u64>()));
    let mut f = private(OpenOptions::new().write(true).create_new(true)).open(&tmp)?;
    let written = f.write_all(bytes).and_then(|()| f.sync_all());
    // Closed before the rename (and the removal).
    drop(f);
    written
        .and_then(|()| std::fs::rename(&tmp, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
}

/// The JSON in `path`; `T::default()` when there is no file. One that is
/// there but cannot be read is an error, so it is never overwritten as if it
/// had been empty.
pub(crate) fn read_json<T: Default + serde::de::DeserializeOwned>(
    path: &Path,
) -> std::io::Result<T> {
    match std::fs::read(path) {
        Ok(b) => serde_json::from_slice(&b).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{}: {e}", path.display()),
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e),
    }
}

/// A JSON-lines log (`0600`) that keeps one older file: past `rotate_at`
/// bytes it moves to `<path>.1` and a new one starts. Rotation and reads hold
/// a lock across processes, so two writers never rotate one after the other
/// and lose the history.
pub(crate) struct LineLog {
    path: PathBuf,
    pub(crate) rotate_at: u64,
}

impl LineLog {
    pub(crate) fn new(path: PathBuf, rotate_at: u64) -> Self {
        LineLog { path, rotate_at }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    fn beside(&self, suffix: &str) -> PathBuf {
        let mut p = self.path.clone().into_os_string();
        p.push(suffix);
        PathBuf::from(p)
    }

    /// Appends `entry` as one line.
    pub(crate) fn append<T: serde::Serialize>(&self, entry: &T) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(entry)?;
        line.push(b'\n');
        let _lock = exclusive(&self.beside(".lock"))?;
        if std::fs::metadata(&self.path).is_ok_and(|m| m.len() > self.rotate_at) {
            std::fs::rename(&self.path, self.beside(".1"))?;
        }
        private(OpenOptions::new().append(true).create(true))
            .open(&self.path)?
            .write_all(&line)
    }

    /// Every entry kept, the rotated file first. Lines that do not parse are
    /// skipped.
    pub(crate) fn read<T: serde::de::DeserializeOwned>(&self) -> std::io::Result<Vec<T>> {
        let mut all = Vec::new();
        if !self.path.parent().is_some_and(Path::is_dir) {
            return Ok(all);
        }
        let _lock = exclusive(&self.beside(".lock"))?;
        for p in [self.beside(".1"), self.path.clone()] {
            match std::fs::read_to_string(&p) {
                Ok(t) => all.extend(t.lines().filter_map(|l| serde_json::from_str(l).ok())),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(all)
    }
}
