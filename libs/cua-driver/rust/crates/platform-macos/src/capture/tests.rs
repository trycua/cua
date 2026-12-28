// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use std::cell::Cell;
use AttemptOutcome::{Busy, Disabled, Empty, Error, Ok as Done, SkippedBudget, Stalled, Timeout};
use ShotBackend::{Screencapture, Screencapturekit, Skylight};

/// Ask each backend, which answers after some milliseconds of `budget`. Says
/// which of them had the image, and each attempt.
struct Route {
    off_space: bool,
    tool_off: bool,
    budget: u64,
}

const HERE: Route = Route {
    off_space: false,
    tool_off: false,
    budget: 5_000,
};

impl Route {
    fn run(
        &self,
        answers: &[(ShotBackend, u64, AttemptOutcome)],
    ) -> (Option<ShotBackend>, Vec<(ShotBackend, AttemptOutcome)>) {
        let backend = |name| {
            let known = [Screencapturekit, Screencapture, Skylight];
            known.into_iter().find(|b| b.name() == name).unwrap()
        };
        let start = Instant::now();
        let clock = Cell::new(start);
        let deadline = start + Duration::from_millis(self.budget);
        let ask = |backend, until: Instant| {
            assert!(clock.get() < until && until <= deadline);
            let (_, ms, outcome) = answers
                .iter()
                .find(|answer| answer.0 == backend)
                .unwrap_or_else(|| panic!("{backend:?} was not to be asked"));
            let share = until - clock.get();
            let late = share.min(Duration::from_millis(*ms));
            clock.set(clock.get() + late);
            match outcome {
                Done => Ok(backend),
                outcome => Err(Miss::new(*outcome, "no")),
            }
        };
        let (image, attempts) = route(self.off_space, self.tool_off, deadline, || clock.get(), ask);
        let attempts = attempts
            .iter()
            .map(|a| (backend(a.backend), a.outcome))
            .collect();
        (image, attempts)
    }
}

#[test]
fn screencapturekit_answers_first_and_what_is_after_it_only_on_an_error() {
    let hit = HERE.run(&[(Screencapturekit, 40, Done)]);
    assert_eq!(
        hit,
        (Some(Screencapturekit), vec![(Screencapturekit, Done)])
    );

    for miss in [Error, Empty, Busy] {
        let fallback = HERE.run(&[(Screencapturekit, 40, miss), (Screencapture, 300, Done)]);
        assert_eq!(fallback.0, Some(Screencapture));
        let last = HERE.run(&[
            (Screencapturekit, 40, miss),
            (Screencapture, 300, Error),
            (Skylight, 20, Done),
        ]);
        assert_eq!(last.0, Some(Skylight));
    }
}

#[test]
fn a_hung_screencapturekit_is_not_followed_by_another_blocking_capture() {
    for hang in [Timeout, Stalled] {
        let (image, attempts) = HERE.run(&[(Screencapturekit, 100, hang)]);
        assert_eq!(image, None);
        assert_eq!(
            attempts,
            [
                (Screencapturekit, hang),
                (Screencapture, SkippedBudget),
                (Skylight, SkippedBudget)
            ]
        );
    }
}

#[test]
fn a_window_on_another_space_is_read_from_its_backing_store_first() {
    let away = Route {
        off_space: true,
        ..HERE
    };
    assert_eq!(away.run(&[(Skylight, 20, Done)]).0, Some(Skylight));
    // One that hangs leaves time for the others.
    let slow = away.run(&[(Skylight, 9_000, Timeout), (Screencapturekit, 40, Done)]);
    assert_eq!(slow.0, Some(Screencapturekit));
}

#[test]
fn the_tool_runs_only_when_the_host_allows_it_and_there_is_time() {
    let off = Route {
        tool_off: true,
        ..HERE
    };
    let misses = [(Screencapturekit, 40, Error), (Skylight, 20, Error)];
    let attempts = off.run(&misses).1;
    assert_eq!(attempts[1], (Screencapture, Disabled));

    let brief = Route {
        budget: 1_000,
        ..HERE
    };
    let attempts = brief.run(&misses).1;
    assert_eq!(attempts[1], (Screencapture, SkippedBudget));
    assert_eq!(attempts[2], (Skylight, Error));

    // A hanging one leaves SkyLight its second.
    let hung = HERE.run(&[
        (Screencapturekit, 40, Error),
        (Screencapture, 9_000, Timeout),
        (Skylight, 900, Done),
    ]);
    assert_eq!(hung.0, Some(Skylight));
}

#[test]
fn a_failure_names_every_backend_unless_the_time_ran_out() {
    let attempt = |backend: ShotBackend, outcome, detail: &str| ShotAttempt {
        backend: backend.name(),
        ms: 1,
        outcome,
        retake: false,
        detail: Some(detail.to_owned()),
    };
    let mut attempts = vec![
        attempt(Screencapturekit, Error, "not listed"),
        attempt(Skylight, Error, "blank"),
    ];
    let took = Duration::from_millis(70);
    let failed = failure(7, true, &attempts, took);
    let failed = failed.fault().unwrap();
    assert_eq!(
        failed.detail,
        "window 7 is on another Space; screencapturekit: not listed; skylight: blank"
    );
    assert_eq!(failed.reason, None);
    attempts.push(attempt(Screencapture, SkippedBudget, "late"));
    let late = failure(7, false, &attempts, took);
    assert_eq!(late.fault().unwrap().reason, Some("timed_out"));
}

/// The bounds of a window that hangs over the edge of its display don't tell
/// how large a capture is, but the screenshot the caller aims by does.
#[test]
fn the_last_screenshot_measures_a_window_that_hangs_over_its_display() {
    let rect = |x, width| windows::WindowBounds {
        x,
        y: 0.0,
        width,
        height: 700.0,
    };
    let displays = [displays::Display {
        id: 1,
        main: true,
        frame: rect(0.0, 1024.0),
        scale: Some(2.0),
        mirrored: false,
    }];
    let window = WindowDescription {
        window_id: 7,
        pid: 42,
        app_name: String::new(),
        title: String::new(),
        bounds: rect(300.0, 800.0),
        layer: 0,
        is_on_screen: true,
        alpha: 1.0,
    };
    let taken = |pid, id, geometry| {
        let asked = WindowGeometry::new((800.0, 700.0), 2.0);
        assert_eq!((pid, id, geometry), (42, 7, asked));
        Some((1600, 1400))
    };
    assert_eq!(displays::certain_size(&window, &displays), None);
    let shown = shown_size(&window, &displays, taken);
    assert_eq!(shown, Some(((1600, 1400), 2.0)));
    assert_eq!(shown_size(&window, &displays, |_, _, _| None), None);
    let other_surface = |_, _, _| Some((900, 1400));
    assert_eq!(shown_size(&window, &displays, other_surface), None);

    // A panel, and a window that is not shown, are captured as they are now.
    let hidden = |change: fn(&mut WindowDescription)| {
        let mut window = window.clone();
        change(&mut window);
        shown_size(&window, &displays, |_, _, _| panic!("asked for it"))
    };
    assert_eq!(hidden(|window| window.layer = 8), None);
    assert_eq!(hidden(|window| window.is_on_screen = false), None);
    assert_eq!(hidden(|window| window.alpha = 0.0), None);
}
