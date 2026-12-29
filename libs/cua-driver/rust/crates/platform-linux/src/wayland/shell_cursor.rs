// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The overlay surface on GNOME, where only the Shell can draw over windows.
//!
//! The `winrects@cua` helper draws one cursor itself. It is told where the
//! cursor goes, never frame by frame: a new target becomes one glide that the
//! helper plays, and everything else is sent only when it changes. With
//! several sessions the helper shows the one that acted last.

use cursor_overlay::{ease_out, Display, OverlaySurface, Pose, SessionKey, SurfaceLost, Tile};
use serde_json::json;

use super::shell_helper;

/// Steps of one glide. The helper interpolates between them.
const STEPS: u32 = 12;

struct Shown {
    session: SessionKey,
    pose: Pose,
}

pub(crate) struct ShellCursor {
    /// The helper knows colours, labels and clicks.
    semantic: bool,
    /// It also plays a whole glide.
    plays_glides: bool,
    shown: Option<Shown>,
    send: fn(&Call) -> bool,
}

/// One call to the helper.
#[derive(Debug, Clone, PartialEq)]
enum Call {
    Color(String),
    Label(String),
    Look(String),
    Glide(String),
    Move(i32, i32),
    Click(i32, i32),
    Hide,
}

fn send(call: &Call) -> bool {
    match call {
        Call::Color(color) => shell_helper::set_cursor_color(color),
        Call::Label(label) => shell_helper::set_session_label(label),
        Call::Look(look) => shell_helper::set_cursor_look(look),
        Call::Glide(track) => shell_helper::play_cursor_path(track),
        Call::Move(x, y) => shell_helper::move_cursor(*x, *y),
        Call::Click(x, y) => shell_helper::click_pulse(*x, *y),
        Call::Hide => shell_helper::hide_cursor(),
    }
}

impl ShellCursor {
    /// A helper that draws the current artwork.
    pub(crate) fn semantic() -> Self {
        Self {
            semantic: true,
            plays_glides: shell_helper::pose_cursor_available(),
            shown: None,
            send,
        }
    }

    /// An older helper, which only moves its own cursor.
    pub(crate) fn legacy() -> Self {
        Self {
            semantic: false,
            plays_glides: false,
            shown: None,
            send,
        }
    }

    /// What brings the helper's cursor to `tile`.
    fn calls(&self, tile: &Tile) -> Vec<Call> {
        let pose = &tile.pose;
        let old = self.shown.as_ref().map(|shown| &shown.pose);
        // Another session's cursor appears where it is instead of travelling.
        let same = old.filter(|_| self.shows(tile));
        let (x, y) = (pose.target.0.round() as i32, pose.target.1.round() as i32);
        let mut calls = Vec::new();
        if self.semantic && old.map(|old| old.fill) != Some(pose.fill) {
            let [r, g, b] = pose.fill;
            calls.push(Call::Color(format!("#{r:02x}{g:02x}{b:02x}")));
        }
        if self.plays_glides && old.is_none() {
            // The cursor rests still.
            calls.push(Call::Look(json!({"float": null, "halo": null}).to_string()));
        }
        if same.map(|old| old.target) != Some(pose.target) {
            calls.push(if self.plays_glides {
                let start = same.map(|_| pose.at).filter(|at| *at != pose.target);
                Call::Glide(glide(start, pose.target))
            } else {
                Call::Move(x, y)
            });
        }
        // The helper shows a label only on a visible cursor.
        if self.semantic && old.map(|old| &old.label) != Some(&pose.label) {
            calls.push(Call::Label(pose.label.clone().unwrap_or_default()));
        }
        if self.semantic && same.is_some_and(|old| pose.clicks > old.clicks) {
            calls.push(Call::Click(x, y));
        }
        calls
    }

    fn shows(&self, tile: &Tile) -> bool {
        self.shown
            .as_ref()
            .is_some_and(|shown| shown.session == tile.session)
    }
}

/// The helper's track of a move to `to`: `[seconds, x, y, dx, dy, rotation]`
/// samples. Without a start the cursor just appears.
fn glide(from: Option<(f64, f64)>, to: (f64, f64)) -> String {
    let samples: Vec<[f64; 6]> = match from {
        None => vec![[0.0, to.0, to.1, 0.0, 0.0, 0.0]],
        Some(from) => (0..=STEPS)
            .map(|step| {
                let progress = f64::from(step) / f64::from(STEPS);
                let along = ease_out(progress);
                let x = from.0 + (to.0 - from.0) * along;
                let y = from.1 + (to.1 - from.1) * along;
                [progress * cursor_overlay::GLIDE_SECS, x, y, 0.0, 0.0, 0.0]
            })
            .collect(),
    };
    json!({"samples": samples, "arrival": null, "rest": [0, 0, 0]}).to_string()
}

impl OverlaySurface for ShellCursor {
    /// The Shell places the cursor itself, in layout coordinates.
    fn sync_displays(&mut self) -> Result<Vec<Display>, SurfaceLost> {
        const FAR: f64 = 1e6;
        Ok(vec![Display {
            x: -FAR,
            y: -FAR,
            width: 2.0 * FAR,
            height: 2.0 * FAR,
            scale: 1.0,
            pixels_per_unit: 1.0,
        }])
    }

    fn present(&mut self, tiles: &[Tile]) -> Result<(), SurfaceLost> {
        let Some(tile) = tiles.iter().max_by_key(|tile| tile.pose.acted) else {
            // A helper that is gone took its cursor with it.
            if self.shown.take().is_some() && !(self.send)(&Call::Hide) && shell_helper::available()
            {
                return Err(SurfaceLost(
                    "the GNOME helper did not hide the cursor".into(),
                ));
            }
            return Ok(());
        };
        let delivered = self.calls(tile).iter().all(|call| (self.send)(call));
        // After a failed call everything is sent again with the next change.
        self.shown = delivered.then(|| Shown {
            session: tile.session.clone(),
            pose: tile.pose.clone(),
        });
        Ok(())
    }

    /// The cursor is an actor of the Shell, not a window.
    fn excluded_window_ids(&self) -> Vec<u64> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::Arc;

    thread_local! {
        static SENT: RefCell<Vec<Call>> = const { RefCell::new(Vec::new()) };
    }

    fn cursor(semantic: bool) -> ShellCursor {
        ShellCursor {
            semantic,
            plays_glides: semantic,
            shown: None,
            send: |call| {
                SENT.with_borrow_mut(|sent| sent.push(call.clone()));
                true
            },
        }
    }

    fn tile(session: &str, at: (f64, f64), target: (f64, f64), clicks: u64, acted: u64) -> Tile {
        Tile {
            session: session.into(),
            x: at.0,
            y: at.1,
            width: 1,
            height: 1,
            scale: 1.0,
            pixels: Arc::new(vec![0; 4]),
            serial: 1,
            pin: None,
            pose: Pose {
                at,
                target,
                fill: [94, 192, 232],
                label: Some(session.into()),
                clicks,
                acted,
            },
        }
    }

    fn sent(cursor: &mut ShellCursor, tiles: &[Tile]) -> Vec<Call> {
        cursor.present(tiles).unwrap();
        SENT.take()
    }

    fn samples(call: &Call) -> Vec<Vec<f64>> {
        let Call::Glide(track) = call else {
            panic!("not a glide: {call:?}");
        };
        let track: serde_json::Value = serde_json::from_str(track).unwrap();
        serde_json::from_value(track["samples"].clone()).unwrap()
    }

    #[test]
    fn a_whole_glide_is_one_call_and_its_frames_send_nothing() {
        let mut shell = cursor(true);
        let first = sent(&mut shell, &[tile("a", (10.0, 10.0), (10.0, 10.0), 0, 1)]);
        assert!(matches!(
            &first[..],
            [Call::Color(color), Call::Look(_), Call::Glide(_), Call::Label(label)]
                if color == "#5ec0e8" && label == "a"
        ));
        assert_eq!(samples(&first[2]), [[0.0, 10.0, 10.0, 0.0, 0.0, 0.0]]);

        let glide = sent(&mut shell, &[tile("a", (10.0, 10.0), (110.0, 60.0), 0, 2)]);
        let [glide] = &glide[..] else {
            panic!("{glide:?}");
        };
        let samples = samples(glide);
        assert_eq!(samples[0][..3], [0.0, 10.0, 10.0]);
        assert_eq!(samples.last().unwrap()[..3], [0.14, 110.0, 60.0]);
        assert!(samples
            .windows(2)
            .all(|pair| pair[0][0] < pair[1][0] && pair[0][1] < pair[1][1]));

        assert!(sent(&mut shell, &[tile("a", (70.0, 40.0), (110.0, 60.0), 0, 2)]).is_empty());
        let click = sent(&mut shell, &[tile("a", (110.0, 60.0), (110.0, 60.0), 1, 3)]);
        assert_eq!(click, [Call::Click(110, 60)]);
    }

    #[test]
    fn the_session_that_acted_last_is_shown_and_an_empty_frame_hides() {
        let mut shell = cursor(true);
        let a = tile("a", (1.0, 1.0), (1.0, 1.0), 0, 1);
        sent(&mut shell, std::slice::from_ref(&a));
        let b = tile("b", (50.0, 5.0), (90.0, 5.0), 4, 2);
        let switched = sent(&mut shell, &[b, a]);
        // It appears at its target, with no click left over from before.
        assert!(matches!(&switched[..], [Call::Glide(_), Call::Label(label)] if label == "b"));
        assert_eq!(samples(&switched[0]).len(), 1);
        assert_eq!(sent(&mut shell, &[]), [Call::Hide]);
        assert!(sent(&mut shell, &[]).is_empty());
    }

    #[test]
    fn an_older_helper_only_moves() {
        let mut shell = cursor(false);
        let calls = sent(&mut shell, &[tile("a", (4.0, 4.0), (9.6, 4.0), 3, 1)]);
        assert_eq!(calls, [Call::Move(10, 4)]);
    }
}
