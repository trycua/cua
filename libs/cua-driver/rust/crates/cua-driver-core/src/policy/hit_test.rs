// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Who receives desktop input. A display point or the keyboard focus names no
//! app, so look up the recipient before sending, and refuse when it is an
//! excluded app or nobody can tell.

use super::Exclusions;
use crate::os::{Os, Refusal, RefusalCode, WindowDetail, WindowRecord, WindowScope};

fn blocked(message: &'static str) -> Refusal {
    Refusal::new(RefusalCode::ExcludedAppBlocked, message).reason("app_excluded")
}

/// Whether `window` takes the input at a point it contains. The driver's own
/// overlay never does, and a floating panel, menu or indicator may let clicks
/// through, so the search goes on behind those.
fn takes_input(window: &WindowRecord) -> bool {
    match &window.native {
        WindowDetail::Macos { layer, kind, .. } => *layer == 0 && kind.is_target(),
        WindowDetail::Linux | WindowDetail::Windows { .. } => true,
    }
}

/// The windows that can receive input at `point`: from the front down to the
/// first that surely takes it, or all of them when their order is unknown.
fn recipients(windows: &[WindowRecord], own: u32, (x, y): (f64, f64)) -> Vec<&WindowRecord> {
    let mut over: Vec<_> = windows
        .iter()
        .filter(|window| {
            let [left, top, width, height] = window.frame.sides();
            window.on_screen
                && window.pid.is_none_or(|pid| pid.0 != own)
                && (left..left + width).contains(&x)
                && (top..top + height).contains(&y)
        })
        .collect();
    if over.iter().all(|window| window.z_index.is_some()) {
        over.sort_by_key(|window| std::cmp::Reverse(window.z_index));
        if let Some(front) = over.iter().position(|window| takes_input(window)) {
            over.truncate(front + 1);
        }
    }
    over
}

impl Exclusions {
    /// Check every point a desktop pointer action touches. A drag passes its
    /// whole path, so both ends count.
    pub(crate) fn admit_points<B: Os>(&self, os: &B, points: &[(f64, f64)]) -> Result<(), Refusal> {
        if points.is_empty() {
            return Err(blocked(
                "Desktop input needs a point while apps are excluded.",
            ));
        }
        let windows = os
            .windows(WindowScope {
                pid: None,
                on_screen_only: true,
                wanted: &|_, _| true,
            })
            .map_err(|_| blocked("The windows under this point cannot be read."))?
            .windows;
        let clear = points.iter().all(|point| {
            recipients(&windows, std::process::id(), *point)
                .iter()
                .all(|window| self.filter.visible_record(os, window))
        });
        if clear {
            Ok(())
        } else {
            Err(blocked(
                "An excluded app is under this point. Nothing was sent.",
            ))
        }
    }

    /// Check who has the keyboard.
    pub(crate) fn admit_focus<B: Os>(&self, os: &B) -> Result<(), Refusal> {
        let front = crate::active_context::read(os, Some(self))
            .map_err(|_| blocked("The app with keyboard focus cannot be read."))?;
        if front.excluded || front.frontmost_pid.is_none() {
            return Err(blocked(
                "An excluded or unknown app has keyboard focus. Nothing was sent.",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        accessibility::Frame,
        os::{Pid, WindowId},
    };

    fn window(id: u64, x: f64, z_index: Option<usize>) -> WindowRecord {
        WindowRecord {
            id: WindowId(id),
            pid: Some(Pid(id as u32)),
            app: format!("app{id}"),
            title: String::new(),
            frame: Frame::Points([x, 0., 100., 100.]),
            on_screen: true,
            z_index,
            native: WindowDetail::Linux,
        }
    }

    fn ids(windows: &[WindowRecord], point: (f64, f64)) -> Vec<u64> {
        let found = recipients(windows, 999, point);
        found.iter().map(|window| window.id.0).collect()
    }

    #[test]
    fn only_the_front_window_receives_a_point() {
        let windows = [window(1, 0., Some(1)), window(2, 50., Some(2))];
        assert_eq!(ids(&windows, (10., 10.)), [1]);
        assert_eq!(ids(&windows, (60., 10.)), [2]);
        assert_eq!(ids(&windows, (149., 10.)), [2]);
        assert!(ids(&windows, (150., 10.)).is_empty());
        assert!(ids(&windows, (10., 100.)).is_empty());
    }

    #[test]
    fn an_unknown_order_counts_every_window_at_the_point() {
        let windows = [window(1, 0., None), window(2, 50., Some(2))];
        assert_eq!(ids(&windows, (60., 10.)), [1, 2]);
        let mut hidden = window(3, 0., None);
        hidden.on_screen = false;
        assert!(ids(&[hidden], (10., 10.)).is_empty());
    }

    /// A click-through panel over a password manager must not hide it.
    #[test]
    fn a_floating_panel_or_the_driver_overlay_never_hides_what_is_behind() {
        let mut panel = window(3, 0., Some(3));
        panel.native = WindowDetail::Macos {
            layer: 25,
            current_space: None,
            on_current_space: None,
            spaces: None,
            kind: cua_driver_contract::WindowKind::Normal,
        };
        let overlay = window(999, 0., Some(4));
        let windows = [
            window(1, 0., Some(1)),
            window(2, 0., Some(2)),
            panel,
            overlay,
        ];
        assert_eq!(ids(&windows, (10., 10.)), [3, 2]);
    }
}
