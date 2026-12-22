// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Structural notifications invalidate desktop leases. Suppress duplicate
//! opens, tiny helper windows and non-geometric layout notifications before
//! they enter the journal. Keep platform-specific visibility policy outside.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;

pub type Bounds = (i32, i32, i32, i32);

#[derive(Default)]
pub struct WindowFilter<Id> {
    windows: HashSet<Id>,
    geometry: HashMap<Id, Bounds>,
}

impl<Id: Copy + Default + Eq + Hash> WindowFilter<Id> {
    pub fn seed(&mut self, initial: impl IntoIterator<Item = (Id, Option<Bounds>)>) {
        self.windows.clear();
        self.geometry.clear();
        for (id, rect) in initial {
            self.remember(id, rect);
        }
    }

    pub fn remember(&mut self, id: Id, rect: Option<Bounds>) {
        if id != Id::default() {
            self.windows.insert(id);
            if let Some(rect) = rect {
                self.geometry.entry(id).or_insert(rect);
            }
        }
    }

    pub fn is_known(&self, id: Id) -> bool {
        self.windows.contains(&id)
    }

    pub fn record_open(&mut self, id: Id, rect: Option<Bounds>) -> bool {
        if id == Id::default() || self.is_known(id) || !is_visible_size(rect) {
            return false;
        }
        self.windows.insert(id);
        if let Some(rect) = rect {
            self.geometry.insert(id, rect);
        }
        true
    }

    pub fn record_hide(&mut self, id: Id) {
        self.windows.remove(&id);
        self.geometry.remove(&id);
    }

    pub fn record_geometry(&mut self, id: Id, current: Option<Bounds>) -> bool {
        let Some(rect) = current else {
            return true;
        };
        // A move alone does not establish visibility.
        self.geometry.insert(id, rect) != Some(rect)
    }
}

pub fn is_visible_size(rect: Option<Bounds>) -> bool {
    rect.is_some_and(|(_, _, width, height)| width >= 2 && height >= 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_move_is_deduplicated_even_before_the_visibility_event() {
        let mut filter = WindowFilter::default();
        let rect = Some((0, 0, 240, 200));
        assert!(filter.record_geometry(42_u32, rect));
        assert!(!filter.record_geometry(42, rect));
        assert!(filter.record_open(42, rect));
        filter.record_hide(42);
        assert!(filter.record_geometry(42, rect));
    }

    #[test]
    fn ten_seconds_of_duplicate_reflow_at_sixty_hz_is_silent() {
        let mut filter = WindowFilter::default();
        let rect = Some((-800, 10, 720, 512));
        filter.seed([(1_u64, rect)]);
        for _ in 0..600 {
            assert!(!filter.record_open(1, rect));
            assert!(!filter.record_geometry(1, rect));
        }
        assert!(filter.record_geometry(1, Some((-798, 10, 720, 512))));
        filter.record_hide(1);
        assert!(filter.record_open(1, rect));
        assert!(!filter.record_open(2, Some((0, 0, 1, 100))));
    }
}
