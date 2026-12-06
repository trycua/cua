// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Durable return placements for windows temporarily moved to an agent display.
//! Native adapters own identity verification and window writes. This module
//! only stores placements and chooses a visible return frame.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use fs2::FileExt;
use serde::{Deserialize, Serialize};

const MAX_RECORDS: usize = 64;
const MAX_BYTES: u64 = 128 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Frame {
    pub fn valid(self) -> bool {
        [self.x, self.y, self.width, self.height]
            .iter()
            .all(|v| v.is_finite())
            && self.width > 0.0
            && self.height > 0.0
            && (self.x + self.width).is_finite()
            && (self.y + self.height).is_finite()
    }

    pub fn contains_center(self, other: Self) -> bool {
        let x = other.x + other.width / 2.0;
        let y = other.y + other.height / 2.0;
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }

    pub fn approximately_eq(self, other: Self) -> bool {
        (self.x - other.x).abs() <= 2.0
            && (self.y - other.y).abs() <= 2.0
            && (self.width - other.width).abs() <= 2.0
            && (self.height - other.height).abs() <= 2.0
    }

    fn fit(self, visible: Self) -> Self {
        let width = self.width.min(visible.width);
        let height = self.height.min(visible.height);
        Self {
            x: self.x.clamp(visible.x, visible.x + visible.width - width),
            y: self.y.clamp(visible.y, visible.y + visible.height - height),
            width,
            height,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Display {
    /// Stable native display identity, not an ephemeral display number.
    pub uuid: String,
    pub frame: Frame,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowIdentity {
    pub pid: u32,
    pub window_id: u32,
    /// Kernel process start time prevents reuse of a pid after exit/reboot.
    pub process_start: (u64, u64),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Placement {
    pub window: WindowIdentity,
    pub original_display: Display,
    pub original_frame: Frame,
    pub agent_display_id: u32,
    /// Last frame requested/observed by the driver. A live user's subsequent
    /// move must not be undone during ordinary display removal.
    pub parked_frame: Frame,
}

impl Placement {
    pub fn may_restore(
        &self,
        identity: &WindowIdentity,
        observed: Frame,
        after_crash: bool,
    ) -> bool {
        &self.window == identity && (after_crash || observed.approximately_eq(self.parked_frame))
    }

    pub fn return_frame(&self, displays: &[Display]) -> Option<Frame> {
        let displays: Vec<_> = displays.iter().filter(|d| d.frame.valid()).collect();
        let original = displays
            .iter()
            .find(|d| d.uuid == self.original_display.uuid);
        if let Some(display) = original {
            let mut frame = self.original_frame;
            // Preserve the position within the screen when monitors were rearranged.
            frame.x += display.frame.x - self.original_display.frame.x;
            frame.y += display.frame.y - self.original_display.frame.y;
            return Some(frame.fit(display.frame));
        }
        displays
            .iter()
            .min_by(|a, b| {
                let distance = |d: &&Display| {
                    let f = self.original_frame.fit(d.frame);
                    (f.x - self.original_frame.x).hypot(f.y - self.original_frame.y)
                };
                distance(a).total_cmp(&distance(b))
            })
            .map(|d| self.original_frame.fit(d.frame))
    }

    fn valid(&self) -> bool {
        self.window.pid != 0
            && self.window.window_id != 0
            && self.original_frame.valid()
            && self.parked_frame.valid()
            && self.original_display.frame.valid()
            && !self.original_display.uuid.is_empty()
    }
}

#[derive(Serialize, Deserialize)]
struct Saved {
    version: u32,
    placements: Vec<Placement>,
}

/// A separate lock inode stays locked across atomic journal replacements.
/// A second driver must never recover windows still owned by a live driver.
pub struct Journal {
    path: PathBuf,
    _lock: File,
    placements: Vec<Placement>,
}

impl Journal {
    pub fn open(directory: &Path) -> Result<Self, String> {
        fs::create_dir_all(directory).map_err(|e| e.to_string())?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let lock = options
            .open(directory.join("parked-windows.lock"))
            .map_err(|e| e.to_string())?;
        lock.try_lock_exclusive()
            .map_err(|_| "window recovery is owned by another driver".to_owned())?;
        let path = directory.join("parked-windows.json");
        let placements = match File::open(&path) {
            Ok(file) => {
                let mut bytes = Vec::new();
                file.take(MAX_BYTES + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|e| e.to_string())?;
                if bytes.len() as u64 > MAX_BYTES {
                    return Err("window recovery journal is too large".into());
                }
                let saved: Saved = serde_json::from_slice(&bytes)
                    .map_err(|e| format!("invalid window recovery journal: {e}"))?;
                if saved.version != 1
                    || saved.placements.len() > MAX_RECORDS
                    || saved.placements.iter().any(|p| !p.valid())
                {
                    return Err("invalid window recovery journal version or placements".into());
                }
                saved.placements
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.to_string()),
        };
        Ok(Self {
            path,
            _lock: lock,
            placements,
        })
    }

    pub fn placements(&self) -> &[Placement] {
        &self.placements
    }

    /// Keep the first return location even across moves between agent displays.
    /// Persist before the native mutation, so a crash cannot strand an unrecorded window.
    pub fn park(&mut self, placement: Placement) -> Result<(), String> {
        if !placement.valid() {
            return Err("invalid window placement".into());
        }
        let mut next = self.placements.clone();
        if let Some(old) = next.iter_mut().find(|p| p.window == placement.window) {
            old.agent_display_id = placement.agent_display_id;
            old.parked_frame = placement.parked_frame;
        } else {
            if next.len() >= MAX_RECORDS {
                return Err("too many parked windows".into());
            }
            next.push(placement);
        }
        self.replace(next)
    }

    pub fn forget(&mut self, window: &WindowIdentity) -> Result<(), String> {
        self.replace(
            self.placements
                .iter()
                .filter(|p| &p.window != window)
                .cloned()
                .collect(),
        )
    }

    fn replace(&mut self, placements: Vec<Placement>) -> Result<(), String> {
        let parent = self
            .path
            .parent()
            .ok_or("window recovery directory is missing")?;
        let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
        serde_json::to_writer(
            &mut temp,
            &Saved {
                version: 1,
                placements: placements.clone(),
            },
        )
        .map_err(|e| e.to_string())?;
        temp.flush().map_err(|e| e.to_string())?;
        temp.as_file().sync_all().map_err(|e| e.to_string())?;
        temp.persist(&self.path).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        File::open(parent)
            .and_then(|f| f.sync_all())
            .map_err(|e| e.to_string())?;
        self.placements = placements;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placement() -> Placement {
        Placement {
            window: WindowIdentity {
                pid: 42,
                window_id: 7,
                process_start: (100, 2),
            },
            original_display: Display {
                uuid: "screen-a".into(),
                frame: Frame {
                    x: 0.,
                    y: 0.,
                    width: 1920.,
                    height: 1080.,
                },
            },
            original_frame: Frame {
                x: 100.,
                y: 120.,
                width: 800.,
                height: 600.,
            },
            agent_display_id: 99,
            parked_frame: Frame {
                x: 2000.,
                y: 120.,
                width: 800.,
                height: 600.,
            },
        }
    }

    #[test]
    fn crash_reopen_keeps_first_return_frame_across_agent_display_moves() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path()).unwrap();
        let p = placement();
        journal.park(p.clone()).unwrap();
        let mut second = p.clone();
        second.original_frame.x = 2000.;
        second.agent_display_id = 101;
        second.parked_frame.x = 4000.;
        journal.park(second).unwrap();
        drop(journal);
        let mut recovered = Journal::open(dir.path()).unwrap();
        assert_eq!(recovered.placements()[0].original_frame, p.original_frame);
        assert_eq!(recovered.placements()[0].agent_display_id, 101);
        recovered.forget(&p.window).unwrap();
        drop(recovered);
        assert!(Journal::open(dir.path()).unwrap().placements().is_empty());
    }

    #[test]
    fn live_driver_cannot_have_its_windows_recovered_by_another_driver() {
        let dir = tempfile::tempdir().unwrap();
        let first = Journal::open(dir.path()).unwrap();
        assert!(
            matches!(Journal::open(dir.path()), Err(e) if e == "window recovery is owned by another driver")
        );
        drop(first);
        assert!(Journal::open(dir.path()).is_ok());
    }

    #[test]
    fn rearranged_monitor_preserves_relative_position() {
        let p = placement();
        let mut display = p.original_display.clone();
        display.frame.x = -1920.;
        assert_eq!(p.return_frame(&[display]).unwrap().x, -1820.);
    }

    #[test]
    fn missing_monitor_clamps_oversized_frame_to_remaining_screen() {
        let mut p = placement();
        p.original_frame.width = 4000.;
        let display = Display {
            uuid: "screen-b".into(),
            frame: Frame {
                x: -1280.,
                y: 0.,
                width: 1280.,
                height: 720.,
            },
        };
        let frame = p.return_frame(&[display]).unwrap();
        assert_eq!(
            frame,
            Frame {
                x: -1280.,
                y: 120.,
                width: 1280.,
                height: 600.
            }
        );
        assert_eq!(p.return_frame(&[]), None);
    }

    #[test]
    fn reused_pid_does_not_replace_a_different_process_record() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path()).unwrap();
        let p = placement();
        journal.park(p.clone()).unwrap();
        let mut new = p.clone();
        new.window.process_start = (200, 3);
        journal.park(new.clone()).unwrap();
        journal.forget(&new.window).unwrap();
        assert_eq!(journal.placements(), &[p]);
    }

    #[test]
    fn corrupt_or_future_journal_is_not_silently_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("parked-windows.json");
        for content in ["broken", r#"{"version":2,"placements":[]}"#] {
            fs::write(&path, content).unwrap();
            assert!(Journal::open(dir.path()).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), content);
        }
    }

    #[test]
    fn a_user_move_yields_ownership_but_crash_relocation_can_be_recovered() {
        let p = placement();
        assert!(p.may_restore(&p.window, p.parked_frame, false));
        let moved = Frame {
            x: 50.,
            ..p.parked_frame
        };
        assert!(!p.may_restore(&p.window, moved, false));
        assert!(p.may_restore(&p.window, moved, true));
        let other = WindowIdentity {
            process_start: (200, 0),
            ..p.window.clone()
        };
        assert!(!p.may_restore(&other, moved, true));
    }

    #[test]
    fn failed_persistence_does_not_commit_an_in_memory_placement() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("state");
        let mut journal = Journal::open(&dir).unwrap();
        let p = placement();
        journal.park(p.clone()).unwrap();
        fs::rename(&dir, root.path().join("moved")).unwrap();
        let mut updated = p.clone();
        updated.parked_frame.x += 100.;
        assert!(journal.park(updated).is_err());
        assert_eq!(journal.placements(), &[p]);
    }
}
