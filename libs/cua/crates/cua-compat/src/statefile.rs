//! The JSON files a gateway keeps its state in: read once when it starts,
//! then rewritten from memory.
//!
//! A gateway that is stopped can still have a write under way, or make one
//! later (a request it was serving). When another gateway of this process has
//! opened the same directory by then, that write would put the old state back
//! over the new one: sandboxes that are gone are listed again, and new ones
//! are forgotten. So only the last one to open a file writes it, and opening
//! waits for a write that has already begun. (The writes of another process
//! end with that process.)

use serde::de::DeserializeOwned;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

/// How often a file was opened. Locked while it is read or written.
type Opens = Arc<Mutex<u64>>;

/// The files in use in this process.
static FILES: Mutex<BTreeMap<PathBuf, Weak<Mutex<u64>>>> = Mutex::new(BTreeMap::new());

/// A state file, opened.
pub(crate) struct StateFile {
    path: PathBuf,
    opens: Opens,
    /// What `opens` was when this was opened: more now means that it was
    /// opened again since.
    mine: u64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl StateFile {
    /// Reads `path` (missing: the default) and takes over writing it. A file
    /// that cannot be read stays with the one that has it.
    pub fn open<T: DeserializeOwned + Default>(path: &Path) -> std::io::Result<(Self, T)> {
        let path = std::path::absolute(path)?;
        let opens = {
            let mut files = lock(&FILES);
            files.retain(|_, f| f.strong_count() > 0);
            let opens: Opens = files.get(&path).and_then(Weak::upgrade).unwrap_or_default();
            files.insert(path.clone(), Arc::downgrade(&opens));
            opens
        };
        let mut n = lock(&opens);
        let state = crate::tls::read_json(&path)?;
        *n += 1;
        let mine = *n;
        drop(n);
        Ok((Self { path, opens, mine }, state))
    }

    /// Replaces the contents (0600), unless the file was opened again since.
    pub fn write(&self, body: &[u8]) -> std::io::Result<()> {
        let n = lock(&self.opens);
        if *n != self.mine {
            tracing::debug!(
                "compat: {} has a new owner; not writing it",
                self.path.display()
            );
            return Ok(());
        }
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        crate::tls::write_file(&self.path, body, 0o600)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(path: &Path) -> (StateFile, Vec<u32>) {
        StateFile::open(path).unwrap()
    }

    #[test]
    fn only_the_last_to_open_a_file_writes_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        let (old, _) = open(&path);
        old.write(b"[1]").unwrap();
        let (new, state) = open(&path);
        assert_eq!(state, [1]);
        new.write(b"[2]").unwrap();
        old.write(b"[1]").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"[2]");
        drop((old, new));
        assert_eq!(open(&path).1, [2]);
    }

    #[test]
    fn opening_waits_for_a_write_under_way() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        let (old, _) = open(&path);
        // As `write` holds it.
        let writing = lock(&old.opens);
        let opening = std::thread::spawn({
            let path = path.clone();
            move || open(&path).1
        });
        // The opener has the file's entry, so it is at the lock or about to be.
        while Arc::strong_count(&old.opens) < 2 {
            std::thread::yield_now();
        }
        crate::tls::write_file(&path, b"[1]", 0o600).unwrap();
        drop(writing);
        assert_eq!(opening.join().unwrap(), [1]);
    }

    #[test]
    fn a_file_that_cannot_be_read_stays_with_its_owner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        let (old, _) = open(&path);
        std::fs::write(&path, b"[").unwrap();
        assert!(StateFile::open::<Vec<u32>>(&path).is_err());
        old.write(b"[1]").unwrap();
        assert_eq!(open(&path).1, [1]);
    }
}
