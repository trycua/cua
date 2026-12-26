// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Serialize frame changes with display removal. Persist the return address
//! before the first AX write, then reconcile it with the actual destination.

use super::{Frame, SetWindowFrameInput};
use crate::ax::enablement::process_start_stamp;
use crate::virtual_display::{self, DisplayInfo};
use core_foundation::{
    base::TCFType,
    string::CFString,
    uuid::{CFUUIDCreateString, CFUUIDRef, CFUUID},
};
use core_graphics::display::CGDisplay;
use serde::{Deserialize, Serialize};
use std::{
    fmt::Write,
    path::PathBuf,
    sync::{LazyLock, Mutex, MutexGuard},
};

extern "C" {
    fn CGDisplayCreateUUIDFromDisplayID(id: u32) -> CFUUIDRef;
}

fn uuid(id: u32) -> Option<String> {
    unsafe {
        let raw = CGDisplayCreateUUIDFromDisplayID(id);
        if raw.is_null() {
            return None;
        }
        let id = CFUUID::wrap_under_create_rule(raw);
        let string = CFUUIDCreateString(std::ptr::null(), id.as_concrete_TypeRef());
        (!string.is_null()).then(|| CFString::wrap_under_create_rule(string).to_string())
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Parked {
    pid: u32,
    window_id: u32,
    started: (u64, u64),
    agent: u32,
    original: DisplayInfo,
    uuid: Option<String>,
    frame: Frame,
    pub(super) minimized: Option<bool>,
    pub(super) thumbnail: bool,
    #[serde(default)]
    fixed_size: bool,
}

#[derive(Default)]
pub(crate) struct Journal {
    path: Option<PathBuf>,
    entries: Vec<Parked>,
}

static JOURNAL: LazyLock<Mutex<Journal>> = LazyLock::new(Default::default);

pub(crate) fn lock() -> MutexGuard<'static, Journal> {
    JOURNAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn displays() -> Vec<DisplayInfo> {
    CGDisplay::active_displays()
        .unwrap_or_default()
        .into_iter()
        .map(virtual_display::bounds_of)
        .collect()
}

fn containing(screens: &[DisplayInfo], f: Frame) -> Option<&DisplayInfo> {
    let area = |d: &DisplayInfo| {
        let w = (d.x + d.width).min(f.x + f.width) - d.x.max(f.x);
        let h = (d.y + d.height).min(f.y + f.height) - d.y.max(f.y);
        w.max(0.) * h.max(0.)
    };
    screens
        .iter()
        .filter(|d| area(d) > 0.)
        .max_by(|a, b| area(a).total_cmp(&area(b)))
}

fn destination(entry: &Parked, screen: &DisplayInfo, same: bool) -> Frame {
    let mut f = entry.frame;
    if same {
        f.x += screen.x - entry.original.x;
        f.y += screen.y - entry.original.y;
        if screen.width == entry.original.width && screen.height == entry.original.height {
            return f;
        }
    }
    f.width = f.width.min(screen.width);
    f.height = f.height.min(screen.height);
    f.x = f.x.clamp(screen.x, screen.x + (screen.width - f.width));
    f.y = f.y.clamp(screen.y, screen.y + (screen.height - f.height));
    // Clamp the origin using the portion that fits, but never advertise
    // an AXSize write the app cannot accept for an early return.
    if entry.fixed_size {
        f.with_current_size(entry.frame)
    } else {
        f
    }
}

fn visible_main(mut main: DisplayInfo) -> DisplayInfo {
    if !crate::ax::main_thread::can_run_appkit_on_main_thread() {
        return main;
    }
    let screens = crate::ax::main_thread::run_ax_mutation(
        std::process::id() as i32,
        std::time::Duration::from_secs(2),
        crate::permissions::settings_window::screens,
    );
    if let Some(s) = screens.ok().and_then(|s| s.first().copied()) {
        main.x = s.visible.x;
        main.y = s.frame.height - s.visible.max_y();
        main.width = s.visible.width;
        main.height = s.visible.height;
    }
    main
}

// Resolve saved display identities against a single live layout for both
// list and teardown. Query AppKit only when a return screen has gone away.
struct ReturnScreens {
    user: Vec<(DisplayInfo, Option<String>)>,
    fallback: std::cell::OnceCell<DisplayInfo>,
}

impl ReturnScreens {
    fn current(agents: &[DisplayInfo]) -> Self {
        let user = displays()
            .into_iter()
            .filter(|d| !agents.iter().any(|a| a.display_id == d.display_id))
            .map(|d| {
                let id = uuid(d.display_id);
                (d, id)
            })
            .collect();
        Self {
            user,
            fallback: Default::default(),
        }
    }

    fn resolve(&self, e: &Parked) -> Option<(u32, Frame)> {
        let original = self.user.iter().find(|(d, id)| match &e.uuid {
            Some(saved) => id.as_ref() == Some(saved),
            None => d.display_id == e.original.display_id,
        });
        if let Some((d, _)) = original {
            return Some((d.display_id, destination(e, d, true)));
        }
        let first = self.user.first()?;
        let visible = self.fallback.get_or_init(|| {
            let main = CGDisplay::main().id;
            let (screen, _) = self
                .user
                .iter()
                .find(|(d, _)| d.display_id == main)
                .unwrap_or(first);
            visible_main(screen.clone())
        });
        Some((visible.display_id, destination(e, visible, false)))
    }
}

impl Journal {
    fn save(&self) -> std::io::Result<()> {
        use std::fs;
        let Some(path) = &self.path else {
            return Ok(());
        };
        if self.entries.is_empty() {
            return match fs::remove_file(path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                result => result,
            };
        }
        let dir = path.parent().expect("driver state directory");
        fs::create_dir_all(dir)?;
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut temp, &self.entries)?;
        temp.as_file().sync_all()?;
        temp.persist(path)?;
        Ok(())
    }

    fn flush(&self) {
        if let Err(error) = self.save() {
            tracing::warn!(%error, "could not update parked window journal");
        }
    }

    pub(crate) fn describe(&self, text: &mut String) {
        if !self.entries.is_empty() {
            self.describe_on(text, &ReturnScreens::current(&virtual_display::list()));
        }
    }

    fn describe_on(&self, text: &mut String, screens: &ReturnScreens) {
        for e in &self.entries {
            let _ = write!(
                text,
                "\nDisplay {}: pid {}, window_id {}",
                e.agent, e.pid, e.window_id
            );
            match screens.resolve(e) {
                Some((id, f)) => {
                    let _ = write!(
                        text,
                        " returns to display {id} at x={}, y={}, width={}, height={}.",
                        f.x, f.y, f.width, f.height
                    );
                }
                None => text.push_str(" has no available return display."),
            }
        }
    }

    pub(super) fn prepare(
        &mut self,
        input: &SetWindowFrameInput,
        frame: Frame,
        minimized: Option<bool>,
        thumbnail: bool,
        fixed_size: bool,
    ) -> Result<Option<Pending>, String> {
        let agents = virtual_display::list();
        if agents.is_empty() {
            return Ok(None);
        }
        let layout = Layout {
            screens: displays(),
            agents,
        };
        self.plan(input, frame, layout, |d, agent| {
            let pid = input.pid;
            Ok(Parked {
                pid,
                window_id: input.window_id as u32,
                started: process_start_stamp(pid as i32)
                    .ok_or("cannot identify process to restore parked window")?,
                agent,
                original: d.clone(),
                uuid: uuid(d.display_id),
                frame,
                minimized,
                thumbnail,
                fixed_size,
            })
        })
    }

    fn plan(
        &mut self,
        input: &SetWindowFrameInput,
        frame: Frame,
        layout: Layout,
        capture: impl FnOnce(&DisplayInfo, u32) -> Result<Parked, String>,
    ) -> Result<Option<Pending>, String> {
        let prior = self
            .entries
            .iter()
            .find(|e| e.pid == input.pid && u64::from(e.window_id) == input.window_id)
            .cloned();
        let requested = layout.agent_at(Frame::from_input(input));
        let origin = match (containing(&layout.screens, frame), requested) {
            (Some(d), Some(id)) if !layout.is_agent(d.display_id) => Some(capture(d, id)?),
            _ => prior.clone(),
        };
        let Some(origin) = origin else {
            return Ok(None);
        };
        let pending = Pending { origin, layout };
        if let Some(id) = requested {
            let mut planned = pending.origin.clone();
            planned.agent = id;
            if prior.as_ref() != Some(&planned) {
                self.replace(&pending.origin, Some(planned));
                if let Err(e) = self.save() {
                    self.replace(&pending.origin, prior);
                    return Err(format!("cannot save parked window: {e}"));
                }
            }
        }
        Ok(Some(pending))
    }

    fn replace(&mut self, key: &Parked, value: Option<Parked>) {
        self.entries
            .retain(|e| (e.pid, e.window_id) != (key.pid, key.window_id));
        self.entries.extend(value);
    }

    pub(super) fn finish(&mut self, pending: Pending, observed: Frame) {
        let entry = pending.layout.agent_at(observed).map(|agent| Parked {
            agent,
            ..pending.origin.clone()
        });
        if entry.as_ref().is_some_and(|e| self.entries.contains(e)) {
            return;
        }
        self.replace(&pending.origin, entry);
        self.flush();
    }

    fn replay(&mut self, removing: Option<u32>, mut restore: impl FnMut(&Parked) -> bool) {
        self.entries
            .retain(|entry| removing.is_some_and(|id| entry.agent != id) || !restore(entry));
        self.flush();
    }

    pub(crate) fn restore(&mut self, removing: Option<u32>) {
        if self.entries.is_empty() {
            return;
        }
        let agents = virtual_display::list();
        let screens = ReturnScreens::current(&agents);
        self.replay(removing, |e| {
            if !e.frame.is_valid() || process_start_stamp(e.pid as i32) != Some(e.started) {
                return true;
            }
            let Some((_, frame)) = screens.resolve(e) else {
                return false;
            };
            let input = SetWindowFrameInput {
                pid: e.pid,
                window_id: e.window_id.into(),
                x: frame.x,
                y: frame.y,
                width: frame.width,
                height: frame.height,
                session: None,
            };
            let display = removing.and_then(|id| agents.iter().find(|a| a.display_id == id));
            // The person needs these windows back, also after a stop.
            let restored = cua_driver_core::desktop_state::outside_stop(|| {
                super::apply_frame(&input, super::Operation::Restore(e, display))
            });
            if let Err(error) = restored {
                tracing::warn!(%error, "could not restore parked window");
            }
            true
        });
    }
}

pub(super) struct Pending {
    origin: Parked,
    layout: Layout,
}

struct Layout {
    screens: Vec<DisplayInfo>,
    agents: Vec<DisplayInfo>,
}

impl Layout {
    fn is_agent(&self, id: u32) -> bool {
        self.agents.iter().any(|d| d.display_id == id)
    }
    fn agent_at(&self, f: Frame) -> Option<u32> {
        let id = containing(&self.screens, f)?.display_id;
        self.is_agent(id).then_some(id)
    }
}

pub(super) fn overlaps(d: &DisplayInfo, frame: Frame) -> bool {
    containing(std::slice::from_ref(d), frame).is_some()
}

pub(crate) fn recover(path: PathBuf) {
    let mut journal = lock();
    journal.path = Some(path.clone());
    match std::fs::read(path) {
        Ok(data) => match serde_json::from_slice(&data) {
            Ok(entries) => {
                journal.entries = entries;
                journal.restore(None);
            }
            Err(error) => tracing::warn!(%error,"invalid parked window journal"),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(%error,"could not read parked window journal"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(id: u32) -> DisplayInfo {
        DisplayInfo {
            display_id: id,
            x: (f64::from(id) - 2.) * 1000.,
            y: 0.,
            width: 1000.,
            height: 800.,
        }
    }

    fn layout() -> Layout {
        Layout {
            screens: vec![screen(1), screen(2), screen(3)],
            agents: vec![screen(2), screen(3)],
        }
    }

    fn request(id: u32) -> SetWindowFrameInput {
        SetWindowFrameInput {
            pid: 42,
            window_id: 11,
            x: screen(id).x + 100.,
            y: 45.,
            width: 700.,
            height: 560.,
            session: None,
        }
    }

    fn frame(id: u32) -> Frame {
        Frame::from_input(&request(id))
    }

    fn capture(d: &DisplayInfo, agent: u32) -> Result<Parked, String> {
        Ok(Parked {
            pid: 42,
            window_id: 11,
            started: (100, 200),
            agent,
            original: d.clone(),
            uuid: Some("home".into()),
            frame: frame(1),
            minimized: Some(true),
            thumbnail: false,
            fixed_size: false,
        })
    }

    #[test]
    fn write_ahead_record_survives_crash_and_follows_second_agent_display() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("parked.json");
        let mut journal = Journal {
            path: Some(path.clone()),
            ..Journal::default()
        };
        let first = journal
            .plan(&request(2), frame(1), layout(), capture)
            .unwrap()
            .unwrap();
        assert!(path.exists());
        journal.finish(first, frame(2));
        let _in_flight = journal
            .plan(&request(3), frame(2), layout(), |_, _| panic!("recaptured"))
            .unwrap()
            .unwrap();
        drop(journal);
        let mut recovered = Journal {
            path: Some(path.clone()),
            entries: serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap(),
        };
        let mut list = String::new();
        let mut screens = ReturnScreens {
            user: vec![(screen(4), Some("home".into())), (screen(5), None)],
            fallback: DisplayInfo {
                x: 50.,
                y: 60.,
                width: 600.,
                height: 480.,
                ..screen(5)
            }
            .into(),
        };
        recovered.describe_on(&mut list, &screens);
        assert!(list.contains("Display 3: pid 42, window_id 11 returns to display 4 at x=2100"));
        screens.user.remove(0);
        list.clear();
        recovered.describe_on(&mut list, &screens);
        assert!(list.contains("returns to display 5 at x=50, y=60, width=600, height=480."));
        recovered.replay(Some(2), |_| panic!("wrong display"));
        let mut restored = vec![];
        recovered.replay(None, |entry| {
            restored.push((entry.frame, entry.minimized, entry.started));
            true
        });
        assert_eq!(restored, vec![(frame(1), Some(true), (100, 200))]);
        assert!(!path.exists());
    }

    #[test]
    fn only_windows_that_actually_cross_and_stay_are_restored() {
        let mut journal = Journal::default();
        assert!(journal
            .plan(&request(3), frame(2), layout(), capture)
            .unwrap()
            .is_none());
        let failed = journal
            .plan(&request(2), frame(1), layout(), capture)
            .unwrap()
            .unwrap();
        journal.finish(failed, frame(1));
        assert!(journal.entries.is_empty());
        let parked = journal
            .plan(&request(2), frame(1), layout(), capture)
            .unwrap()
            .unwrap();
        journal.finish(parked, frame(2));
        let early = journal
            .plan(&request(1), frame(2), layout(), capture)
            .unwrap()
            .unwrap();
        journal.finish(early, frame(1));
        journal.replay(Some(2), |_| panic!("already returned"));
        assert!(journal.entries.is_empty());
    }

    #[test]
    fn follows_rearranged_screen_or_fits_visible_area_after_disconnect() {
        let entry = capture(&screen(1), 2).unwrap();
        assert_eq!(destination(&entry, &screen(3), true), frame(3));
        let visible = DisplayInfo {
            x: 50.,
            y: 60.,
            width: 600.,
            height: 480.,
            ..screen(2)
        };
        let fixed_entry = Parked {
            fixed_size: true,
            ..entry.clone()
        };
        let fixed = destination(&fixed_entry, &visible, false);
        let screens = ReturnScreens {
            user: vec![(screen(4), None)],
            fallback: DisplayInfo {
                display_id: 4,
                ..visible.clone()
            }
            .into(),
        };
        let mut list = String::new();
        Journal {
            entries: vec![fixed_entry],
            ..Journal::default()
        }
        .describe_on(&mut list, &screens);
        assert!(list.contains("returns to display 4 at x=50, y=60, width=700, height=560."));
        assert_eq!(
            fixed,
            Frame {
                x: 50.,
                y: 60.,
                ..frame(2)
            }
        );
        assert_eq!(
            super::super::initial_mutations(fixed, Some(frame(2)), None),
            &super::super::POSITION_ONLY
        );
        assert_eq!(
            destination(&entry, &visible, false),
            Frame {
                x: 50.,
                y: 60.,
                width: 600.,
                height: 480.
            }
        );
    }

    #[test]
    fn visible_main_returns_input_when_appkit_unavailable() {
        assert!(!crate::ax::main_thread::can_run_appkit_on_main_thread());
        let input = screen(1);
        assert!(visible_main(input.clone()) == input);
    }
}
