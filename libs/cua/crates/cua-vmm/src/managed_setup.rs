//! How far the built-in Linux runtime's setup got on Windows, and what may be
//! done about it. Both engines ([`super::wsl`], [`super::hyperv`]) decide here,
//! so neither can delete a disk with Spaces on it.
//!
//! Two files in the runtime's directory record it:
//!
//! * [`MARKER`]: setup finished; holds the version it finished with.
//! * [`IN_PROGRESS`]: a first setup started and has not finished. It is written
//!   before anything is created, and only while no disk is there, so everything
//!   it covers was made by that setup and never held a Space.
//!
//! The first file wins when both are there. Only a runtime with the second file
//! alone is ever deleted without being asked ([`Next::Discard`]). One set up by
//! an older cua, or whose marker is missing or unreadable, is set up again
//! around its disk ([`Next::Upgrade`]); a disk nothing is registered for is left
//! alone ([`Next::Orphaned`]).

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::error::{Result, VmmError};

/// Written when setup finished, with its version.
pub const MARKER: &str = "provisioned";
/// Written while a first setup runs, with the runtime's name.
pub const IN_PROGRESS: &str = "setup-in-progress";

/// What the files say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Nothing was set up.
    Empty,
    /// A first setup started and did not finish.
    Unfinished,
    /// There is a disk and no record of how it got there.
    Unmarked,
    /// Setup finished once, with this version (`None`: the marker is unreadable).
    Complete(Option<u32>),
}

impl State {
    /// Whether there is a runtime that may hold Spaces.
    pub fn exists(self) -> bool {
        matches!(self, Self::Unmarked | Self::Complete(_))
    }
}

/// What setting up does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// It is set up.
    Start,
    /// Run the setup steps again in the runtime that is there.
    Upgrade,
    /// Make a new one.
    Create,
    /// Delete what an unfinished first setup left, then make a new one.
    Discard,
    /// A disk is there and no runtime uses it: touch nothing.
    Orphaned,
}

/// One engine's record in its directory.
#[derive(Clone, Debug)]
pub struct Record {
    dir: PathBuf,
    name: String,
    disk: PathBuf,
    version: u32,
}

impl Record {
    /// The record of the runtime `name` in `dir`, whose Spaces are on `disk`
    /// and whose setup is at `version` now.
    pub fn new(dir: &Path, name: &str, disk: PathBuf, version: u32) -> Self {
        Self {
            dir: dir.to_path_buf(),
            name: name.to_string(),
            disk,
            version,
        }
    }

    /// The runtime's disk.
    pub fn disk(&self) -> &Path {
        &self.disk
    }

    /// Whether the disk is there. A disk that cannot be looked at is.
    pub fn has_disk(&self) -> bool {
        self.disk.try_exists().unwrap_or(true)
    }

    /// What the files say now.
    pub fn state(&self) -> State {
        match std::fs::read_to_string(self.dir.join(MARKER)) {
            Ok(s) => return State::Complete(s.trim().parse().ok()),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(_) => return State::Complete(None),
        }
        if std::fs::read_to_string(self.dir.join(IN_PROGRESS)).is_ok_and(|s| s.trim() == self.name)
        {
            State::Unfinished
        } else if self.has_disk() {
            State::Unmarked
        } else {
            State::Empty
        }
    }

    /// What to do, given whether the runtime is `registered` with WSL or
    /// Hyper-V. A runtime a newer cua set up is used as it is.
    pub fn next(&self, registered: bool) -> Next {
        match (self.state(), registered) {
            (State::Unfinished, _) => Next::Discard,
            (State::Complete(Some(v)), true) if v >= self.version => Next::Start,
            (_, true) => Next::Upgrade,
            (_, false) if self.has_disk() => Next::Orphaned,
            (_, false) => Next::Create,
        }
    }

    /// The error for [`Next::Orphaned`]; `reconnect` says how to use the disk again.
    pub fn orphaned(&self, reconnect: &str) -> VmmError {
        VmmError::other(format!(
            "the built-in Linux runtime's disk {} is there but {} is not registered with \
             Windows. Cua does not overwrite the disk, because your Linux Spaces are on it. \
             {reconnect}, or move the file elsewhere to start with an empty runtime",
            self.disk.display(),
            self.name
        ))
    }

    /// Records that a first setup starts. Refused when there is a disk.
    #[cfg(feature = "lume")]
    pub fn begin(&self) -> Result<()> {
        if self.has_disk() {
            return Err(VmmError::other(format!(
                "the built-in Linux runtime's disk {} is there already and is kept",
                self.disk.display()
            )));
        }
        std::fs::create_dir_all(&self.dir)?;
        // Of a runtime whose disk is gone.
        remove_file(&self.dir.join(MARKER))?;
        crate::host::write_durable(
            &self.dir.join(IN_PROGRESS),
            format!("{}\n", self.name).as_bytes(),
        )?;
        Ok(())
    }

    /// Records that setup finished. From the marker's rename on the disk is
    /// the user's, also when the other file cannot be removed.
    #[cfg(feature = "lume")]
    pub fn complete(&self) -> Result<()> {
        crate::host::write_durable(
            &self.dir.join(MARKER),
            format!("{}\n", self.version).as_bytes(),
        )?;
        if let Err(e) = remove_file(&self.dir.join(IN_PROGRESS)) {
            tracing::warn!("the built-in Linux runtime's setup record: {e}");
        }
        Ok(())
    }

    /// Deletes the disk of an unfinished first setup, `extra` files of it, and
    /// its record. Its registration is gone by then.
    #[cfg(feature = "lume")]
    pub fn discard_files(&self, extra: &[PathBuf]) -> Result<()> {
        self.check_unfinished()?;
        remove_file(&self.disk)?;
        for f in extra {
            remove_file(f)?;
        }
        remove_file(&self.dir.join(IN_PROGRESS))
    }

    /// An error unless this is an unfinished first setup: asked right before
    /// anything is deleted.
    #[cfg(feature = "lume")]
    pub fn check_unfinished(&self) -> Result<()> {
        if self.state() == State::Unfinished {
            return Ok(());
        }
        Err(VmmError::other(format!(
            "the built-in Linux runtime {} is not an unfinished setup and is kept",
            self.name
        )))
    }
}

/// Deletes `path`; one that is not there is fine.
#[cfg(feature = "lume")]
fn remove_file(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Held while a process sets up, starts, stops or removes the runtime: another
/// process (the daemon, a `cua` command) must not take a setup that is running
/// for one that was abandoned.
pub struct Lock(#[allow(dead_code)] std::fs::File);

/// Waits for the [`Lock`] of the runtime at `root`. The file is next to `root`,
/// which removing the runtime deletes.
pub async fn lock(root: &Path) -> Result<Lock> {
    let path = root.with_extension("lock");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    tokio::task::spawn_blocking(move || file.lock().map(|()| Lock(file)))
        .await
        .map_err(|e| VmmError::other(e.to_string()))?
        .map_err(Into::into)
}

#[cfg(all(test, feature = "lume"))]
mod tests {
    use super::*;

    fn record(dir: &Path) -> Record {
        Record::new(dir, "cua-runtime-test", dir.join("disk.vhdx"), 3)
    }

    #[test]
    fn only_a_recorded_unfinished_setup_is_ever_discarded() {
        let markers: [Option<&[u8]>; 7] = [
            None,
            Some(b""),
            Some(b"junk"),
            Some(b"\xff\xfe"),
            Some(b"2"),
            Some(b"3\n"),
            Some(b"4"),
        ];
        let progress = [None, Some("cua-runtime-test\n"), Some(""), Some("other")];
        for marker in markers {
            for started in progress {
                for disk in [false, true] {
                    for registered in [false, true] {
                        let tmp = tempfile::tempdir().unwrap();
                        let r = record(tmp.path());
                        if let Some(m) = marker {
                            std::fs::write(tmp.path().join(MARKER), m).unwrap();
                        }
                        if let Some(p) = started {
                            std::fs::write(tmp.path().join(IN_PROGRESS), p).unwrap();
                        }
                        if disk {
                            std::fs::write(r.disk(), "spaces").unwrap();
                        }
                        let current = matches!(marker, Some(b"3\n" | b"4"));
                        let want = if marker.is_none() && started == progress[1] {
                            Next::Discard
                        } else if registered && current {
                            Next::Start
                        } else if registered {
                            Next::Upgrade
                        } else if disk {
                            Next::Orphaned
                        } else {
                            Next::Create
                        };
                        let case = format!("{marker:?} {started:?} {disk} {registered}");
                        assert_eq!(r.next(registered), want, "{case}");
                        assert_eq!(
                            r.discard_files(&[]).is_ok(),
                            want == Next::Discard,
                            "{case}"
                        );
                        assert_eq!(r.has_disk(), disk && want != Next::Discard, "{case}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_first_setup_is_recorded_from_its_start_to_its_end() {
        let tmp = tempfile::tempdir().unwrap();
        let r = record(tmp.path());
        assert_eq!(r.state(), State::Empty);
        r.begin().unwrap();
        assert_eq!(r.state(), State::Unfinished);
        assert!(!r.state().exists());
        std::fs::write(r.disk(), "spaces").unwrap();
        r.complete().unwrap();
        assert_eq!(r.state(), State::Complete(Some(3)));
        assert!(!tmp.path().join(IN_PROGRESS).exists());
        // A disk that is there is never covered by a new setup's record.
        assert!(r.begin().is_err());
        assert_eq!(r.state(), State::Complete(Some(3)));
    }

    #[tokio::test]
    async fn one_process_sets_up_at_a_time() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("runtimes").join("linux");
        let held = lock(&root).await.unwrap();
        let other = std::fs::File::open(tmp.path().join("runtimes/linux.lock")).unwrap();
        assert!(other.try_lock().is_err());
        drop(held);
        other.lock().unwrap();
    }
}
