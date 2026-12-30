//! Small JSON files in the Spaces home that several processes change (the
//! daemon, the app, the CLI, an SDK): one change at a time, and never over a
//! file that could not be read.

use std::path::Path;

use serde::de::DeserializeOwned;

use crate::error::{Error, Result};

/// The exclusive right to change `path`, across processes and threads, until
/// the returned file is dropped (`<path>.lock`; its folder is made when
/// missing). Readers need none: the files are replaced whole.
pub(crate) fn lock(path: &Path) -> Result<std::fs::File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    file.lock()?;
    Ok(file)
}

/// What `path` holds; `None` when there is no file.
pub(crate) fn read<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match std::fs::read(path) {
        Ok(b) => serde_json::from_slice(&b).map(Some).map_err(|e| {
            Error::invalid(format!(
                "{} can't be read ({e}); fix or remove it",
                path.display()
            ))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::Path;
    use std::time::Duration;

    /// Runs `change` while another process (its lock on `path` is all this one
    /// sees of it) writes `theirs` there: `change` has to wait for it.
    pub(crate) fn changed_beside(path: &Path, theirs: &[u8], change: impl FnOnce() + Send) {
        let other = super::lock(path).unwrap();
        std::thread::scope(|s| {
            let ours = s.spawn(change);
            let deadline = std::time::Instant::now() + Duration::from_millis(300);
            while !ours.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(!ours.is_finished(), "it did not wait for the other process");
            std::fs::write(path, theirs).unwrap();
            drop(other);
        });
    }
}
