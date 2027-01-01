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

    for miss in [Error, Empty] {
        let fallback = HERE.run(&[(Screencapturekit, 40, miss), (Screencapture, 300, Done)]);
        assert_eq!(fallback.0, Some(Screencapture));
        let last = HERE.run(&[
            (Screencapturekit, 40, miss),
            (Screencapture, 300, Error),
            (Skylight, 20, Done),
        ]);
        assert_eq!(last.0, Some(Skylight));
    }

    let busy = HERE.run(&[(Screencapturekit, 4_000, Busy), (Skylight, 20, Done)]);
    assert_eq!(
        busy,
        (
            Some(Skylight),
            vec![
                (Screencapturekit, Busy),
                (Screencapture, SkippedBudget),
                (Skylight, Done),
            ]
        )
    );
}

#[test]
fn a_hung_screencapturekit_is_not_followed_by_another_blocking_capture() {
    // A prior stalled SCK worker skips both remaining backends.
    let (image, attempts) = HERE.run(&[(Screencapturekit, 100, Stalled)]);
    assert_eq!(image, None);
    assert_eq!(
        attempts,
        [
            (Screencapturekit, Stalled),
            (Screencapture, SkippedBudget),
            (Skylight, SkippedBudget)
        ]
    );

    // A running on-Space SCK capture that times out leaves SKYLIGHT_NEEDS (1 s)
    // for SkyLight while still skipping the `screencapture` subprocess.
    let (image, attempts) = HERE.run(&[(Screencapturekit, 9_000, Timeout), (Skylight, 900, Done)]);
    assert_eq!(image, Some(Skylight));
    assert_eq!(
        attempts,
        [
            (Screencapturekit, Timeout),
            (Screencapture, SkippedBudget),
            (Skylight, Done)
        ]
    );

    // When remaining budget is at or below SKYLIGHT_NEEDS, SCK gets the full
    // share and exhausting it leaves no time for fallback.
    let brief = Route {
        budget: 800,
        ..HERE
    };
    let (image, attempts) = brief.run(&[(Screencapturekit, 9_000, Timeout)]);
    assert_eq!(image, None);
    assert_eq!(
        attempts,
        [
            (Screencapturekit, Timeout),
            (Screencapture, SkippedBudget),
            (Skylight, SkippedBudget)
        ]
    );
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

#[test]
fn a_skipped_shared_display_attempt_is_reported_without_marking_timeout() {
    let attempts = vec![
        shared_display::skip_attempt(
            shared_display::SkipReason::Occluded(shared_display::OcclusionReason::Window {
                layer: 0,
            }),
            1,
        ),
        ShotAttempt {
            backend: Screencapturekit.name(),
            ms: 20,
            outcome: Error,
            retake: false,
            detail: Some("not listed".to_owned()),
        },
    ];
    let failed = failure(7, false, &attempts, Duration::from_millis(21));
    let failed = failed.fault().unwrap();
    assert_eq!(failed.reason, None);
    assert_eq!(
        failed.detail,
        "window 7 capture failed: shared_display: occluded: layer 0; screencapturekit: not listed"
    );
}

#[test]
fn shared_display_timeout_never_starts_native_capture() {
    // `shared_display` runs against the whole deadline, so a budget skip means
    // WindowServer did not answer its metadata lookups in time. Starting cold
    // ScreenCaptureKit and SkyLight captures against it then only adds load
    // and fails too, so the capture ends and reports `timed_out`, even when
    // the clock says budget remains.
    let start = Instant::now();
    let deadline = start + Duration::from_secs(5);
    for (reason, outcome, at) in [
        (
            shared_display::SkipReason::TimedOut,
            SkippedBudget,
            start + Duration::from_millis(3_000),
        ),
        (
            shared_display::SkipReason::TimedOut,
            SkippedBudget,
            deadline,
        ),
    ] {
        let recorder = ShotRecorder::new();
        let stage = recorder.begin(shared_display::BACKEND_NAME);
        assert_eq!(
            recorder.active_backend(),
            Some(shared_display::BACKEND_NAME)
        );
        let skip = shared_display::skip_attempt(reason, 5_000);
        recorder.record(skip.clone());
        drop(stage);
        assert_eq!(recorder.active_backend(), None);
        let (taken, attempts) = route_after_shared_display::<&str>(
            false,
            false,
            deadline,
            || at,
            Some(skip),
            |backend, _| panic!("native backend {backend:?} must not run after {reason:?}"),
            &recorder,
        );
        assert!(taken.is_none());
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].backend, shared_display::BACKEND_NAME);
        assert_eq!(attempts[0].outcome, outcome);
        assert_eq!(recorder.attempts().len(), 1);
        let refused = failure(7, false, &attempts, Duration::from_millis(5_000));
        assert_eq!(
            refused.fault().unwrap().reason,
            Some("timed_out"),
            "{reason:?}"
        );
    }
}

#[test]
fn no_staged_frame_routes_native_capture_with_the_full_skylight_reserve() {
    let start = Instant::now();
    let deadline = start + Duration::from_secs(5);
    let mut asked = Vec::new();
    let (taken, attempts) = route_after_shared_display(
        false,
        true,
        deadline,
        || start,
        None,
        |backend, given_deadline| {
            asked.push((backend, given_deadline));
            match backend {
                Screencapturekit => Err(Miss::new(Timeout, "slow")),
                _ => Ok("sky"),
            }
        },
        &ShotRecorder::new(),
    );
    assert_eq!(taken, Some("sky"));
    assert_eq!(
        asked,
        vec![
            (Screencapturekit, deadline - SKYLIGHT_NEEDS),
            (Skylight, deadline),
        ]
    );
    assert!(attempts
        .iter()
        .all(|attempt| attempt.backend != shared_display::BACKEND_NAME));
}

#[test]
fn shared_display_budget_skip_does_not_mask_native_backend_errors() {
    let shared_skip = || shared_display::skip_attempt(shared_display::SkipReason::TimedOut, 3_000);
    let native_errors = vec![
        shared_skip(),
        ShotAttempt {
            backend: Screencapturekit.name(),
            ms: 15,
            outcome: Error,
            retake: false,
            detail: Some("window closed".to_owned()),
        },
        ShotAttempt {
            backend: Skylight.name(),
            ms: 5,
            outcome: Error,
            retake: false,
            detail: Some("permission denied".to_owned()),
        },
    ];
    let failed = failure(7, false, &native_errors, Duration::from_millis(3_020));
    let failed = failed.fault().unwrap();
    assert_eq!(failed.reason, None);
    assert_eq!(
        failed.detail,
        "window 7 capture failed: shared_display: timed_out; screencapturekit: window closed; skylight: permission denied"
    );

    let native_timeout = vec![
        shared_skip(),
        ShotAttempt {
            backend: Screencapturekit.name(),
            ms: 1_000,
            outcome: Timeout,
            retake: false,
            detail: Some("timed out".to_owned()),
        },
    ];
    let timed_out = failure(7, false, &native_timeout, Duration::from_millis(4_000));
    assert_eq!(timed_out.fault().unwrap().reason, Some("timed_out"));

    let native_budget_skip = vec![
        shared_skip(),
        ShotAttempt {
            backend: Screencapturekit.name(),
            ms: 0,
            outcome: SkippedBudget,
            retake: false,
            detail: Some("capture deadline expired".to_owned()),
        },
    ];
    let budget_skipped = failure(7, false, &native_budget_skip, Duration::from_millis(5_000));
    assert_eq!(budget_skipped.fault().unwrap().reason, Some("timed_out"));

    let only_disabled = vec![
        shared_skip(),
        ShotAttempt {
            backend: Screencapture.name(),
            ms: 0,
            outcome: Disabled,
            retake: false,
            detail: Some("disabled".to_owned()),
        },
    ];
    let disabled_only = failure(7, false, &only_disabled, Duration::from_millis(3_000));
    assert_eq!(disabled_only.fault().unwrap().reason, Some("timed_out"));
}

#[test]
fn shared_display_clean_refusal_falls_back_to_screencapturekit_with_remaining_deadline() {
    use shared_display::{OcclusionReason, SkipReason};

    let cases = [
        (
            SkipReason::Occluded(OcclusionReason::Window { layer: 0 }),
            AttemptOutcome::Skipped,
        ),
        (
            SkipReason::Occluded(OcclusionReason::DockStrip),
            AttemptOutcome::Skipped,
        ),
        (SkipReason::Stale, AttemptOutcome::Skipped),
        (SkipReason::OffScreen, AttemptOutcome::Skipped),
        (SkipReason::OpenSavePanel, AttemptOutcome::Skipped),
        (SkipReason::PanelCheckTimedOut, AttemptOutcome::Skipped),
        (SkipReason::HasParent, AttemptOutcome::Skipped),
        (SkipReason::InvalidFrame, AttemptOutcome::Skipped),
        (SkipReason::WorkerStalled, Stalled),
        (SkipReason::WorkerFailed, Error),
    ];
    for (reason, expected_outcome) in cases {
        let start = Instant::now();
        let deadline = start + Duration::from_secs(5);
        let after_skip = start + Duration::from_millis(12);
        let recorder = ShotRecorder::new();
        let skip = shared_display::skip_attempt(reason, 12);
        recorder.record(skip.clone());
        let mut observed_deadline = None;
        let (taken, attempts) = route_after_shared_display(
            false,
            true,
            deadline,
            || after_skip,
            Some(skip.clone()),
            |backend, given_deadline| {
                assert_eq!(backend, Screencapturekit);
                observed_deadline = Some(given_deadline);
                Ok("sck")
            },
            &recorder,
        );
        assert_eq!(taken, Some("sck"));
        assert_eq!(observed_deadline, Some(deadline - SKYLIGHT_NEEDS));
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].backend, shared_display::BACKEND_NAME);
        assert_eq!(attempts[0].outcome, expected_outcome);
        assert_eq!(attempts[1].backend, Screencapturekit.name());
        assert_eq!(attempts[1].outcome, Done);
        assert_eq!(recorder.attempts().len(), 2);

        let native_errors = vec![
            skip,
            ShotAttempt {
                backend: Screencapturekit.name(),
                ms: 15,
                outcome: Error,
                retake: false,
                detail: Some("window closed".to_owned()),
            },
        ];
        let failed = failure(7, false, &native_errors, Duration::from_millis(27));
        assert_eq!(failed.fault().unwrap().reason, None);
    }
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

fn open_gate() -> Arc<SingleFlight> {
    Arc::new(SingleFlight::new(Duration::ZERO))
}

fn wait_until_gate_open(gate: &SingleFlight) {
    let end = Instant::now() + Duration::from_secs(5);
    while gate.is_in_flight() && Instant::now() < end {
        std::thread::yield_now();
    }
    assert!(!gate.is_in_flight(), "gate stayed busy past deadline");
}

fn wait_until_coordinator_idle<T: Send + Sync + 'static>(
    gate: &SingleFlight,
    coordinator: &coalesce::WindowCaptureCoordinator<T>,
) {
    let end = Instant::now() + Duration::from_secs(5);
    while (gate.is_in_flight() || coordinator.in_flight_count() > 0) && Instant::now() < end {
        std::thread::yield_now();
    }
    assert!(!gate.is_in_flight(), "gate stayed busy");
    assert_eq!(coordinator.in_flight_count(), 0, "coordinator stayed busy");
}

fn test_window_description(window_id: u32) -> WindowDescription {
    windows::fixture(window_id, 42, 0, [10.0, 20.0, 800.0, 600.0])
}

fn test_frame(bytes: &[u8]) -> RgbaFrame {
    RgbaFrame {
        width: bytes.len() as u32,
        height: 1,
        format: Default::default(),
        pixels: bytes.iter().flat_map(|&byte| [byte, 0, 0, 255]).collect(),
    }
}

fn captured_window(window_id: u32, bytes: &[u8]) -> coalesce::CapturedWindow {
    coalesce::CapturedWindow {
        image: test_frame(bytes),
        native_size: (800, 600),
        verified_window: test_window_description(window_id),
    }
}

#[test]
fn sck_busy_waits_and_skips_screencapture_while_stalled_and_timeout_skip_all() {
    use coalesce::{run_with_busy_wait, SckWaiter};
    use cua_driver_core::single_flight::BusyWait;

    let t0 = Instant::now();
    let deadline = t0 + Duration::from_millis(5_000);
    let expected_wait_limit = deadline - SKYLIGHT_NEEDS;

    // Healthy concurrent `Busy` contention waits boundedly up to
    // `deadline - SKYLIGHT_NEEDS`; if still busy at the reserve, it skips
    // `screencapture` and falls back directly to SkyLight.
    let clock = Cell::new(t0);
    let shell_calls = Cell::new(0u32);
    let sky_calls = Cell::new(0u32);
    let wait_calls = Cell::new(0u32);
    let (image, attempts) = route(
        false,
        false,
        deadline,
        || clock.get(),
        |backend, share_deadline| match backend {
            Screencapturekit => run_with_busy_wait(
                share_deadline,
                sck_busy_wait_reserve(share_deadline, deadline, false),
                || clock.get(),
                |_, _| Err::<SckWaiter, _>((Miss::new(Busy, "capture already in flight"), Some(1))),
                |_, _| panic!("must not wait on channel when start returns Busy"),
                |ticket, limit| {
                    assert_eq!(ticket, Some(1));
                    assert_eq!(limit, expected_wait_limit);
                    wait_calls.set(wait_calls.get() + 1);
                    clock.set(limit);
                    BusyWait::TimedOut
                },
            ),
            Screencapture => {
                shell_calls.set(shell_calls.get() + 1);
                Err(Miss::error(
                    "screencapture must not spawn while SCK is busy",
                ))
            }
            Skylight => {
                sky_calls.set(sky_calls.get() + 1);
                clock.set(t0 + Duration::from_millis(4_100));
                Ok(captured_window(54, b"sky-54"))
            }
        },
    );
    assert_eq!(
        image.expect("skylight fallback succeeds").image,
        test_frame(b"sky-54")
    );
    assert_eq!(wait_calls.get(), 1);
    assert_eq!(shell_calls.get(), 0);
    assert_eq!(sky_calls.get(), 1);
    assert_eq!(attempts[0].outcome, Busy);
    assert_eq!(attempts[1].outcome, SkippedBudget);
    assert_eq!(attempts[2].backend, Skylight.name());
    assert_eq!(attempts[2].outcome, Done);

    // Disabled `screencapture` reports Disabled rather than SkippedBudget, and
    // still falls back directly to SkyLight.
    let disabled_busy = Route {
        tool_off: true,
        ..HERE
    }
    .run(&[(Screencapturekit, 4_000, Busy), (Skylight, 20, Done)]);
    assert_eq!(
        disabled_busy,
        (
            Some(Skylight),
            vec![
                (Screencapturekit, Busy),
                (Screencapture, Disabled),
                (Skylight, Done),
            ]
        )
    );

    // A prior `Stalled` worker skips both `screencapture` and SkyLight, whereas
    // a live `Timeout` skips `screencapture` and hands the 1 s reserve to SkyLight.
    let (image, attempts) = HERE.run(&[(Screencapturekit, 100, Stalled)]);
    assert_eq!(image, None);
    assert_eq!(
        attempts,
        vec![
            (Screencapturekit, Stalled),
            (Screencapture, SkippedBudget),
            (Skylight, SkippedBudget),
        ]
    );
    let (image, attempts) = HERE.run(&[(Screencapturekit, 9_000, Timeout), (Skylight, 100, Done)]);
    assert_eq!(image, Some(Skylight));
    assert_eq!(
        attempts,
        vec![
            (Screencapturekit, Timeout),
            (Screencapture, SkippedBudget),
            (Skylight, Done),
        ]
    );
}

#[test]
fn window_capture_coordinator_isolates_different_keys_and_preflight_identities() {
    use coalesce::{PreflightWindowIdentity, WindowCaptureCoordinator, WindowCaptureFlightKey};
    use std::sync::mpsc;

    let gate = open_gate();
    let coordinator = WindowCaptureCoordinator::<u32>::new(Arc::clone(&gate));
    let desc_10 = test_window_description(10);
    let mut desc_10_resized = desc_10.clone();
    desc_10_resized.bounds.width = 900.0;
    let id_10 = PreflightWindowIdentity::from_description(10, Some(&desc_10));
    let id_10_resized = PreflightWindowIdentity::from_description(10, Some(&desc_10_resized));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let t0 = Instant::now();
    let deadline = t0 + Duration::from_secs(5);

    let handle_a = coordinator
        .start_or_join_with(
            "test-wc-leader",
            WindowCaptureFlightKey {
                window_id: 10,
                max_dim: 0,
            },
            id_10,
            deadline,
            t0,
            |_| {},
            move |_| {
                entered_tx.send(()).unwrap();
                let _ = release_rx.recv();
                Ok(1)
            },
        )
        .expect("leader starts");
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // While healthy and active, mismatched window_id or preflight get Busy
    // (smaller `max_dim` coalesces onto the active `max_dim = 0` flight).
    for (window_id, max_dim, preflight) in [(11, 0, None), (10, 0, id_10_resized)] {
        let err = coordinator
            .start_or_join_with(
                "test-wc-mismatch",
                WindowCaptureFlightKey { window_id, max_dim },
                preflight,
                deadline,
                t0,
                |_| panic!("must not join"),
                |_| panic!("must not spawn while busy"),
            )
            .err()
            .expect("mismatch must be refused");
        assert_eq!(err.outcome, Busy);
    }

    let err_none = coordinator
        .start_or_join_with(
            "test-wc-none-preflight",
            WindowCaptureFlightKey {
                window_id: 10,
                max_dim: 0,
            },
            None,
            deadline,
            t0,
            |_| panic!("must not join"),
            |_| panic!("must not spawn while busy"),
        )
        .err()
        .expect("absent preflight must be refused");
    assert_eq!(err_none.outcome, Busy);

    // Matching `window_id` and preflight joins when active `max_dim` satisfies it.
    let handle_same = coordinator
        .start_or_join_with(
            "test-wc-same-preflight",
            WindowCaptureFlightKey {
                window_id: 10,
                max_dim: 0,
            },
            id_10,
            deadline,
            t0,
            |_| {},
            |_| panic!("must join"),
        )
        .expect("matching preflight joins");
    let handle_smaller = coordinator
        .start_or_join_with(
            "test-wc-smaller-max-dim",
            WindowCaptureFlightKey {
                window_id: 10,
                max_dim: 1024,
            },
            id_10,
            deadline,
            t0,
            |_| {},
            |_| panic!("smaller max_dim must join native flight"),
        )
        .expect("smaller max_dim joins native flight");
    assert_eq!(coordinator.total_waiter_count(), 3);

    // Once all waiters expire (stalled), mismatched callers get Stalled immediately.
    handle_a.expire();
    handle_same.expire();
    handle_smaller.expire();
    assert_eq!(coordinator.total_waiter_count(), 0);

    for (window_id, max_dim) in [(11, 0), (10, 512)] {
        let err = coordinator
            .start_or_join_with(
                "test-wc-stalled-mismatch",
                WindowCaptureFlightKey { window_id, max_dim },
                if window_id == 10 { id_10_resized } else { None },
                deadline,
                t0,
                |_| panic!("must not join"),
                |_| panic!("must not spawn while stalled"),
            )
            .err()
            .expect("mismatch must get Stalled");
        assert_eq!(err.outcome, Stalled);
    }

    release_tx.send(()).unwrap();
    wait_until_coordinator_idle(&gate, &coordinator);
}

#[test]
fn sck_busy_waits_boundedly_and_retries_without_screencapture() {
    use coalesce::{
        remaining_budget_at, run_with_busy_wait, CapturedWindow, PreflightWindowIdentity,
        SckWaiter, WindowCaptureCoordinator, WindowCaptureFlightKey,
    };
    use cua_driver_core::single_flight::BusyWait;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };

    let t0 = Instant::now();
    let deadline = t0 + Duration::from_millis(5_000);
    let expected_wait_limit = deadline - SKYLIGHT_NEEDS;

    // 1. Deterministic fake clock: first start returns Busy, healthy flight
    //    finishes at t0 + 1,500 ms (before reserve), retry succeeds via SCK
    //    with zero `screencapture` or SkyLight calls.
    let clock = Cell::new(t0);
    let start_calls = Cell::new(0u32);
    let wait_calls = Cell::new(0u32);
    let shell_calls = Cell::new(0u32);
    let sky_calls = Cell::new(0u32);
    let (image, attempts) = route(
        false,
        false,
        deadline,
        || clock.get(),
        |backend, share_deadline| match backend {
            Screencapturekit => run_with_busy_wait(
                share_deadline,
                sck_busy_wait_reserve(share_deadline, deadline, false),
                || clock.get(),
                |exec_deadline, _| {
                    assert_eq!(exec_deadline, expected_wait_limit);
                    let call = start_calls.get();
                    start_calls.set(call + 1);
                    if call == 0 {
                        Err((Miss::new(Busy, "capture already in flight"), Some(7)))
                    } else {
                        Ok(SckWaiter::Fake)
                    }
                },
                |_, until| {
                    assert_eq!(until, expected_wait_limit);
                    clock.set(t0 + Duration::from_millis(1_800));
                    Some(Ok(Arc::new(captured_window(42, b"sck-retried"))))
                },
                |ticket, limit| {
                    assert_eq!(ticket, Some(7));
                    assert_eq!(limit, expected_wait_limit);
                    wait_calls.set(wait_calls.get() + 1);
                    clock.set(t0 + Duration::from_millis(1_500));
                    BusyWait::Changed
                },
            ),
            Screencapture => {
                shell_calls.set(shell_calls.get() + 1);
                Err(Miss::error("screencapture must not run"))
            }
            Skylight => {
                sky_calls.set(sky_calls.get() + 1);
                Err(Miss::error("skylight must not run"))
            }
        },
    );
    assert_eq!(attempts[0].backend, Screencapturekit.name());
    assert_eq!(attempts[0].outcome, Done);
    assert_eq!(
        image.expect("retry succeeds").image,
        test_frame(b"sck-retried")
    );
    assert_eq!(start_calls.get(), 2);
    assert_eq!(wait_calls.get(), 1);
    assert_eq!(shell_calls.get(), 0);
    assert_eq!(sky_calls.get(), 0);

    // 2. When remaining budget is already at or below SKYLIGHT_NEEDS,
    //    skip waiting and `screencapture` and run SkyLight directly.
    let short_clock = Cell::new(t0);
    let short_deadline = t0 + Duration::from_millis(800);
    let wait_calls = Cell::new(0u32);
    let shell_calls = Cell::new(0u32);
    let sky_calls = Cell::new(0u32);
    let (short_image, short_attempts) = route(
        false,
        false,
        short_deadline,
        || short_clock.get(),
        |backend, share_deadline| match backend {
            Screencapturekit => run_with_busy_wait(
                share_deadline,
                sck_busy_wait_reserve(share_deadline, short_deadline, false),
                || short_clock.get(),
                |_, _| Err::<SckWaiter, _>((Miss::new(Busy, "capture already in flight"), Some(9))),
                |_, _| panic!("must not wait on channel"),
                |_, _| {
                    wait_calls.set(wait_calls.get() + 1);
                    BusyWait::TimedOut
                },
            ),
            Screencapture => {
                shell_calls.set(shell_calls.get() + 1);
                Err(Miss::error("screencapture must not run"))
            }
            Skylight => {
                sky_calls.set(sky_calls.get() + 1);
                short_clock.set(t0 + Duration::from_millis(90));
                Ok(captured_window(43, b"sky-short"))
            }
        },
    );
    assert_eq!(short_attempts[2].backend, Skylight.name());
    assert_eq!(
        short_image.expect("skylight succeeds").image,
        test_frame(b"sky-short")
    );
    assert_eq!(wait_calls.get(), 0);
    assert_eq!(shell_calls.get(), 0);
    assert_eq!(sky_calls.get(), 1);

    // 3. End-to-end reverse arrival order (1024 first, 1366 second) on a real
    //    WindowCaptureCoordinator: 1366 cannot coalesce onto 1024, waits on
    //    the gate condvar, retries SCK once 1024 completes, and spawns zero
    //    `screencapture` or SkyLight fallbacks.
    let gate = open_gate();
    let coordinator = Arc::new(WindowCaptureCoordinator::<CapturedWindow>::new(Arc::clone(
        &gate,
    )));
    let desc = test_window_description(77);
    let identity = PreflightWindowIdentity::from_description(77, Some(&desc));
    let spawns = Arc::new(AtomicUsize::new(0));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let (first_tx, first_rx) = mpsc::channel();
    let spawns_first = Arc::clone(&spawns);
    let mut handle_first = coordinator
        .start_or_join_with(
            "test-wc-1024-first",
            WindowCaptureFlightKey {
                window_id: 77,
                max_dim: 1024,
            },
            identity,
            Instant::now() + Duration::from_secs(5),
            Instant::now(),
            move |res| {
                let _ = first_tx.send(res);
            },
            move |_| {
                spawns_first.fetch_add(1, Ordering::AcqRel);
                entered_tx.send(()).unwrap();
                let _ = release_rx.recv();
                Ok(captured_window(77, b"cap-1024"))
            },
        )
        .expect("1024 starts");
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    let (waiting_tx, waiting_rx) = mpsc::channel();
    let coord_second = Arc::clone(&coordinator);
    let spawns_second = Arc::clone(&spawns);
    let second_thread = std::thread::spawn(move || {
        let mut waiting_tx = Some(waiting_tx);
        let deadline = Instant::now() + Duration::from_secs(5);
        route(
            false,
            false,
            deadline,
            Instant::now,
            |backend, share_deadline| match backend {
                Screencapturekit => run_with_busy_wait(
                    share_deadline,
                    sck_busy_wait_reserve(share_deadline, deadline, false),
                    Instant::now,
                    |full_deadline, tx| {
                        let spawns = Arc::clone(&spawns_second);
                        coord_second
                            .start_or_join_with_ticket(
                                "test-wc-1366-second",
                                WindowCaptureFlightKey {
                                    window_id: 77,
                                    max_dim: 1366,
                                },
                                identity,
                                full_deadline,
                                Instant::now(),
                                move |res| {
                                    let _ = tx.send(res);
                                },
                                move |_| {
                                    spawns.fetch_add(1, Ordering::AcqRel);
                                    Ok(captured_window(77, b"cap-1366"))
                                },
                            )
                            .map(SckWaiter::Coalesced)
                    },
                    |rx, until| match remaining_budget_at(until, Instant::now()) {
                        Some(wait) => rx.recv_timeout(wait).ok(),
                        None => rx.try_recv().ok(),
                    },
                    |ticket, until| {
                        if let Some(sig) = waiting_tx.take() {
                            let _ = sig.send(());
                        }
                        coord_second.wait_while_busy_until(ticket, until)
                    },
                ),
                Screencapture => panic!("screencapture must not run when healthy flight finishes"),
                Skylight => panic!("skylight must not run when SCK retry succeeds"),
            },
        )
    });

    waiting_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    release_tx.send(()).unwrap();
    assert!(first_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .is_ok());
    handle_first.complete();

    let (second_image, second_attempts) = second_thread.join().unwrap();
    assert_eq!(second_attempts[0].backend, Screencapturekit.name());
    assert_eq!(
        second_image.expect("second succeeds").image,
        test_frame(b"cap-1366")
    );
    assert_eq!(spawns.load(Ordering::Acquire), 2);
    wait_until_gate_open(&gate);
}

#[test]
fn sck_busy_wakes_immediately_when_active_flight_stalls() {
    use coalesce::{
        run_with_busy_wait, CapturedWindow, SckWaiter, WindowCaptureCoordinator,
        WindowCaptureFlightKey,
    };
    use std::sync::mpsc;

    let gate = open_gate();
    let coordinator = Arc::new(WindowCaptureCoordinator::<CapturedWindow>::new(Arc::clone(
        &gate,
    )));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let handle_first = coordinator
        .start_or_join_with(
            "test-wc-stall-leader",
            WindowCaptureFlightKey {
                window_id: 88,
                max_dim: 1024,
            },
            None,
            Instant::now() + Duration::from_secs(5),
            Instant::now(),
            |_| {},
            move |_| {
                entered_tx.send(()).unwrap();
                let _ = release_rx.recv();
                Ok(captured_window(88, b"late"))
            },
        )
        .expect("leader starts");
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    let (waiting_tx, waiting_rx) = mpsc::channel();
    let coord_second = Arc::clone(&coordinator);
    let second_thread = std::thread::spawn(move || {
        let mut waiting_tx = Some(waiting_tx);
        let deadline = Instant::now() + Duration::from_secs(5);
        route(
            false,
            false,
            deadline,
            Instant::now,
            |backend, share_deadline| match backend {
                Screencapturekit => run_with_busy_wait(
                    share_deadline,
                    sck_busy_wait_reserve(share_deadline, deadline, false),
                    Instant::now,
                    |full_deadline, _| {
                        coord_second
                            .start_or_join_with_ticket(
                                "test-wc-stall-waiter",
                                WindowCaptureFlightKey {
                                    window_id: 89,
                                    max_dim: 1366,
                                },
                                None,
                                full_deadline,
                                Instant::now(),
                                |_| {},
                                |_| panic!("must not spawn while stalled"),
                            )
                            .map(SckWaiter::Coalesced)
                    },
                    |_, _| panic!("must not wait on channel after Stall"),
                    |ticket, until| {
                        if let Some(sig) = waiting_tx.take() {
                            let _ = sig.send(());
                        }
                        coord_second.wait_while_busy_until(ticket, until)
                    },
                ),
                Screencapture => panic!("screencapture must not run when stalled"),
                Skylight => panic!("skylight must not run when stalled"),
            },
        )
    });

    waiting_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    handle_first.expire();

    let (image, attempts) = second_thread.join().unwrap();
    assert!(image.is_none());
    assert_eq!(attempts.len(), 3);
    assert_eq!(attempts[0].outcome, Stalled);
    assert_eq!(attempts[1].outcome, SkippedBudget);
    assert_eq!(attempts[2].outcome, SkippedBudget);

    release_tx.send(()).unwrap();
    wait_until_coordinator_idle(&gate, &coordinator);
}

#[test]
fn sck_superset_returns_the_shared_resolution_to_core() {
    use coalesce::{
        normalize_max_dim, run_with_busy_wait, CapturedWindow, PreflightWindowIdentity, SckWaiter,
        WindowCaptureCoordinator, WindowCaptureFlightKey,
    };
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };

    assert_eq!(normalize_max_dim(1024, Some(800)), 0);
    assert_eq!(normalize_max_dim(1366, Some(1366)), 0);
    assert_eq!(normalize_max_dim(1024, Some(1600)), 1024);
    assert_eq!(normalize_max_dim(0, Some(800)), 0);
    assert_eq!(normalize_max_dim(1024, None), 1024);
    assert_eq!(normalize_max_dim(1024, Some(0)), 1024);

    let desc = test_window_description(90);
    let identity = PreflightWindowIdentity::from_description(90, Some(&desc));

    // 1. Smaller active flight (1024) must NOT satisfy larger (1366) or native (0).
    {
        let gate = open_gate();
        let coordinator = WindowCaptureCoordinator::<u32>::new(Arc::clone(&gate));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(5);
        let mut leader = coordinator
            .start_or_join_with(
                "test-wc-small-leader",
                WindowCaptureFlightKey {
                    window_id: 90,
                    max_dim: 1024,
                },
                identity,
                deadline,
                t0,
                |_| {},
                move |_| {
                    entered_tx.send(()).unwrap();
                    let _ = release_rx.recv();
                    Ok(1)
                },
            )
            .expect("leader starts");
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        for larger in [1366, 0] {
            let err = coordinator
                .start_or_join_with(
                    "test-wc-larger-refused",
                    WindowCaptureFlightKey {
                        window_id: 90,
                        max_dim: larger,
                    },
                    identity,
                    deadline,
                    t0,
                    |_| panic!("must not join smaller flight"),
                    |_| panic!("must not spawn while busy"),
                )
                .err()
                .expect("larger request must get Busy");
            assert_eq!(err.outcome, Busy);
        }
        leader.complete();
        release_tx.send(()).unwrap();
        wait_until_coordinator_idle(&gate, &coordinator);
    }

    // 2. Both (1366 -> 1024) and (0 -> 1024) coalesce into a single SCK
    //    flight and return its actual resolution and native_size.
    for (leader_max_dim, src_w, src_h, src_native) in [
        (1366, 1366, 1024, (2048, 1536)),
        (0, 1600, 1200, (1600, 1200)),
    ] {
        let gate = open_gate();
        let coordinator = Arc::new(WindowCaptureCoordinator::<CapturedWindow>::new(Arc::clone(
            &gate,
        )));
        let spawns = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (leader_tx, leader_rx) = mpsc::channel();
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(5);
        let spawns_leader = Arc::clone(&spawns);
        let desc_leader = desc.clone();
        let mut leader_handle = coordinator
            .start_or_join_with(
                "test-wc-superset-leader",
                WindowCaptureFlightKey {
                    window_id: 90,
                    max_dim: leader_max_dim,
                },
                identity,
                deadline,
                t0,
                move |res| {
                    let _ = leader_tx.send(res);
                },
                move |_| {
                    spawns_leader.fetch_add(1, Ordering::AcqRel);
                    entered_tx.send(()).unwrap();
                    let _ = release_rx.recv();
                    Ok(CapturedWindow {
                        image: RgbaFrame {
                            width: src_w,
                            height: src_h,
                            format: Default::default(),
                            pixels: vec![128; (src_w as usize) * (src_h as usize) * 4],
                        },
                        native_size: src_native,
                        verified_window: desc_leader,
                    })
                },
            )
            .expect("leader starts");
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let coord_follower = Arc::clone(&coordinator);
        let release_slot = Cell::new(Some(release_tx));
        let (follower_window, follower_attempts) = route(
            false,
            false,
            deadline,
            Instant::now,
            |backend, share_deadline| match backend {
                Screencapturekit => run_with_busy_wait(
                    share_deadline,
                    sck_busy_wait_reserve(share_deadline, deadline, false),
                    Instant::now,
                    |full_deadline, tx| {
                        coord_follower
                            .start_or_join_with_ticket(
                                "test-wc-superset-follower",
                                WindowCaptureFlightKey {
                                    window_id: 90,
                                    max_dim: 1024,
                                },
                                identity,
                                full_deadline,
                                t0,
                                move |res| {
                                    let _ = tx.send(res);
                                },
                                |_| panic!("follower must coalesce onto superset flight"),
                            )
                            .map(SckWaiter::Coalesced)
                    },
                    |rx, _| {
                        if let Some(rel) = release_slot.take() {
                            rel.send(()).unwrap();
                        }
                        rx.recv_timeout(Duration::from_secs(5)).ok()
                    },
                    |_, _| panic!("follower must coalesce without waiting on busy"),
                ),
                Screencapture => panic!("screencapture must not run on coalesced capture"),
                Skylight => panic!("skylight must not run on coalesced capture"),
            },
        );

        assert_eq!(spawns.load(Ordering::Acquire), 1);
        assert_eq!(follower_attempts[0].backend, Screencapturekit.name());
        let follower_window = follower_window.expect("follower succeeds");
        assert_eq!(follower_window.native_size, src_native);
        assert_eq!(follower_window.image.dimensions().unwrap(), (src_w, src_h));

        let leader_shared = leader_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .expect("leader succeeds");
        leader_handle.complete();
        let leader_window = leader_shared;
        assert_eq!(leader_window.image.dimensions().unwrap(), (src_w, src_h));
        assert_eq!(leader_window.native_size, src_native);
        wait_until_coordinator_idle(&gate, &coordinator);
    }
}

#[test]
fn native_size_cache_matches_identity_expires_and_evicts() {
    use coalesce::{NativeSizeCache, PreflightWindowIdentity};

    let mut cache = NativeSizeCache::new();
    let t0 = Instant::now();
    let desc = test_window_description(1);
    let id = PreflightWindowIdentity::from_description(1, Some(&desc)).unwrap();
    let mut moved = desc.clone();
    moved.bounds.x = 99.0;
    let id_moved = PreflightWindowIdentity::from_description(1, Some(&moved)).unwrap();

    cache.insert(1, id, (0, 0), t0);
    assert_eq!(cache.get(1, id, t0), None);

    cache.insert(1, id, (800, 600), t0);
    assert_eq!(cache.get(1, id, t0), Some(800));
    assert_eq!(cache.get(1, id_moved, t0), None);
    assert_eq!(cache.get(1, id, t0 + Duration::from_secs(60)), None);

    for wid in 1..=40u32 {
        let d = test_window_description(wid);
        let ident = PreflightWindowIdentity::from_description(wid, Some(&d)).unwrap();
        cache.insert(
            wid,
            ident,
            (1000, 500),
            t0 + Duration::from_millis(u64::from(wid)),
        );
    }
    assert_eq!(cache.len(), 32);
    assert_eq!(
        cache.get(1, id, t0 + Duration::from_millis(40)),
        None,
        "oldest entry evicted"
    );
    let d40 = test_window_description(40);
    let id40 = PreflightWindowIdentity::from_description(40, Some(&d40)).unwrap();
    assert_eq!(
        cache.get(40, id40, t0 + Duration::from_millis(40)),
        Some(1000)
    );
}

#[test]
fn sck_cooling_refusal_without_ticket_does_not_wait() {
    use coalesce::{run_with_busy_wait, SckWaiter};

    let t0 = Instant::now();
    let deadline = t0 + Duration::from_secs(5);
    let err = run_with_busy_wait(
        deadline,
        SKYLIGHT_NEEDS,
        || t0,
        |_, _| Err::<SckWaiter, _>((Miss::new(Busy, "cooling"), None)),
        |_, _| panic!("must not wait on channel"),
        |_, _| panic!("must not wait when ticket is absent"),
    )
    .expect_err("cooling refusal returns Busy immediately");
    assert_eq!(err.outcome, Busy);
}

#[test]
fn sck_retries_once_after_synthetic_cancel_abort_for_joined_waiter() {
    use coalesce::{
        remaining_budget_at, run_with_busy_wait, CapturedWindow, SckWaiter,
        WindowCaptureCoordinator, WindowCaptureFlightKey,
    };
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };

    let gate = open_gate();
    let coordinator = Arc::new(WindowCaptureCoordinator::<CapturedWindow>::new(Arc::clone(
        &gate,
    )));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let first = coordinator
        .start_or_join_with(
            "test-wc-abort-leader",
            WindowCaptureFlightKey {
                window_id: 95,
                max_dim: 0,
            },
            None,
            Instant::now() + Duration::from_secs(5),
            Instant::now(),
            |_| {},
            move |_| {
                entered_tx.send(()).unwrap();
                let _ = release_rx.recv();
                anyhow::bail!("{}", sck::GIVEN_UP)
            },
        )
        .expect("leader starts");
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    // Leader expires before follower joins; the worker already observed cancel.
    first.expire();

    let starts = AtomicUsize::new(0);
    let release_slot = Cell::new(Some(release_tx));
    let coord = Arc::clone(&coordinator);
    let deadline = Instant::now() + Duration::from_secs(5);
    let captured = run_with_busy_wait(
        deadline,
        SKYLIGHT_NEEDS,
        Instant::now,
        |full_deadline, tx| {
            let n = starts.fetch_add(1, Ordering::AcqRel);
            coord
                .start_or_join_with_ticket(
                    "test-wc-abort-follower",
                    WindowCaptureFlightKey {
                        window_id: 95,
                        max_dim: 0,
                    },
                    None,
                    full_deadline,
                    Instant::now(),
                    move |res| {
                        let _ = tx.send(res);
                    },
                    move |_| {
                        assert_eq!(n, 1, "first attempt joins; second spawns fresh");
                        Ok(captured_window(95, b"fresh-after-abort"))
                    },
                )
                .map(SckWaiter::Coalesced)
        },
        |rx, until| {
            if let Some(rel) = release_slot.take() {
                rel.send(()).unwrap();
            }
            match remaining_budget_at(until, Instant::now()) {
                Some(wait) => rx.recv_timeout(wait).ok(),
                None => rx.try_recv().ok(),
            }
        },
        |ticket, until| coordinator.wait_while_busy_until(ticket, until),
    )
    .expect("retried capture succeeds");
    assert_eq!(captured.image, test_frame(b"fresh-after-abort"));
    assert_eq!(starts.load(Ordering::Acquire), 2);
    wait_until_coordinator_idle(&gate, &coordinator);
}

#[test]
fn describe_window_within_skips_expired_and_null_and_bounds_stalled_lookup() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };

    let gate = open_gate();
    let calls = Arc::new(AtomicUsize::new(0));

    // Null window id resolves immediately without acquiring the gate or calling describe.
    let c = Arc::clone(&calls);
    assert_eq!(
        describe_window_within(
            &gate,
            0,
            Instant::now() + Duration::from_secs(5),
            move |_, _| {
                c.fetch_add(1, Ordering::SeqCst);
                panic!("null window id must not invoke describe");
            }
        ),
        Bounded::Ready(None)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(!gate.is_in_flight());

    // Already-expired deadline returns TimedOut promptly without calling describe.
    let expired = Instant::now() - Duration::from_millis(1);
    let c = Arc::clone(&calls);
    let started = Instant::now();
    assert_eq!(
        describe_window_within(&gate, 42, expired, move |_, _| {
            c.fetch_add(1, Ordering::SeqCst);
            panic!("expired deadline must not invoke describe");
        }),
        Bounded::TimedOut
    );
    assert!(started.elapsed() < Duration::from_millis(200));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(!gate.is_in_flight());

    // Ready(Some) and Ready(None) forward both window id and deadline.
    let expected = test_window_description(42);
    let expected_clone = expected.clone();
    let deadline = Instant::now() + Duration::from_secs(5);
    assert_eq!(
        describe_window_within(&gate, 42, deadline, move |id, until| {
            assert_eq!(id, 42);
            assert_eq!(until, deadline);
            Bounded::Ready(Some(expected_clone))
        }),
        Bounded::Ready(Some(expected.clone()))
    );
    assert_eq!(
        describe_window_within(&gate, 42, deadline, |_, _| Bounded::Ready(None)),
        Bounded::Ready(None)
    );
    wait_until_gate_open(&gate);

    // A stalled lookup returns TimedOut at deadline and blocks follow-ups from piling up.
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let c = Arc::clone(&calls);
    let started = Instant::now();
    assert_eq!(
        windows::describe_window_coalesced_within(42, Some(expired)),
        Bounded::TimedOut
    );

    let stall_result = describe_window_within(
        &gate,
        42,
        started + Duration::from_millis(150),
        move |_, _| {
            c.fetch_add(1, Ordering::SeqCst);
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
            Bounded::Ready(Some(test_window_description(42)))
        },
    );
    assert_eq!(stall_result, Bounded::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(1));
    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("stalled worker started");
    assert!(gate.is_in_flight());

    let follow_started = Instant::now();
    let c = Arc::clone(&calls);
    let follow_result = describe_window_within(
        &gate,
        43,
        follow_started + Duration::from_secs(5),
        move |_, _| {
            c.fetch_add(1, Ordering::SeqCst);
            panic!("follow-up must fail fast while prior lookup is stalled");
        },
    );
    assert_eq!(follow_result, Bounded::TimedOut);
    assert!(follow_started.elapsed() < Duration::from_millis(500));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Once the stalled worker exits, the gate reopens and a later lookup succeeds.
    release_tx.send(()).unwrap();
    wait_until_gate_open(&gate);
    let recovered = expected.clone();
    assert_eq!(
        describe_window_within(
            &gate,
            42,
            Instant::now() + Duration::from_secs(5),
            move |_, _| { Bounded::Ready(Some(recovered)) }
        ),
        Bounded::Ready(Some(expected))
    );
    wait_until_gate_open(&gate);
}

#[test]
fn finalize_capture_preserves_attempts_when_post_failure_describe_times_out() {
    let attempt = |backend: ShotBackend, outcome, detail: &str| ShotAttempt {
        backend: backend.name(),
        ms: 10,
        outcome,
        retake: false,
        detail: Some(detail.to_owned()),
    };

    // Expired deadline after a timed-out route skips describe and preserves all attempts.
    let gate = open_gate();
    let timed_out_attempts = vec![
        attempt(Screencapturekit, Timeout, "timed out after 5000 ms"),
        attempt(Screencapture, SkippedBudget, "capture deadline expired"),
        attempt(Skylight, SkippedBudget, "capture deadline expired"),
    ];
    let expired = Instant::now() - Duration::from_millis(1);
    let started = Instant::now();
    let (read, verified) = finalize_capture(
        7,
        false,
        None,
        timed_out_attempts.clone(),
        || Duration::from_millis(5_001),
        || describe_window_within(&gate, 7, expired, |_, _| panic!("must not invoke describe")),
    );
    assert!(started.elapsed() < Duration::from_millis(200));
    assert_eq!(verified, None);
    assert_eq!(read.attempts, timed_out_attempts);
    let refusal = read.shot.as_ref().err().expect("expected refusal");
    assert!(refusal.is(RefusalCode::CaptureUnavailable));
    assert_eq!(refusal.fault().unwrap().reason, Some("timed_out"));

    // Non-timeout backend errors followed by TimedOut describe preserve the errors (not WindowNotFound).
    let error_attempts = vec![
        attempt(Screencapturekit, Error, "not listed"),
        attempt(Skylight, Error, "blank"),
    ];
    let (read, verified) = finalize_capture(
        7,
        true,
        None,
        error_attempts.clone(),
        || Duration::from_millis(4_999),
        || Bounded::TimedOut,
    );
    assert_eq!(verified, None);
    assert_eq!(read.attempts, error_attempts);
    let refusal = read.shot.as_ref().err().expect("expected refusal");
    assert!(refusal.is(RefusalCode::CaptureUnavailable));
    let fault = refusal.fault().unwrap();
    assert_eq!(fault.reason, None);
    assert_eq!(
        fault.detail,
        "window 7 is on another Space; screencapturekit: not listed; skylight: blank"
    );

    // Ready(Some) keeps the backend failure; Ready(None) reports WindowNotFound while preserving attempts.
    let (still_present, verified) = finalize_capture(
        7,
        false,
        None,
        error_attempts.clone(),
        || Duration::from_millis(50),
        || Bounded::Ready(Some(test_window_description(7))),
    );
    assert_eq!(verified, None);
    assert_eq!(still_present.attempts, error_attempts);
    assert!(still_present
        .shot
        .as_ref()
        .err()
        .expect("expected refusal")
        .is(RefusalCode::CaptureUnavailable));

    let (gone, verified) = finalize_capture(
        7,
        false,
        None,
        error_attempts.clone(),
        || Duration::from_millis(50),
        || Bounded::Ready(None),
    );
    assert_eq!(verified, None);
    assert_eq!(gone.attempts, error_attempts);
    assert!(gone
        .shot
        .as_ref()
        .err()
        .expect("expected refusal")
        .is(RefusalCode::WindowNotFound));
}

#[test]
fn finalize_capture_handles_unplaced_shot_confirmation_and_preverified_shot() {
    let raw = || RawCapture {
        image: test_frame(b"png"),
        native: (800, 600),
    };
    let ok_attempts = vec![ShotAttempt {
        backend: Screencapture.name(),
        ms: 40,
        outcome: Done,
        retake: false,
        detail: None,
    }];
    let desc = test_window_description(9);

    // Already-verified shot does not call describe.
    let (read, verified) = finalize_capture(
        9,
        false,
        Some((raw(), Some(desc.clone()))),
        ok_attempts.clone(),
        || Duration::from_millis(40),
        || panic!("pre-verified shot must not invoke describe"),
    );
    assert_eq!(verified, Some(desc.clone()));
    assert_eq!(read.attempts, ok_attempts);
    let shot = read.shot.expect("pre-verified shot succeeds");
    assert_eq!(
        shot.extent,
        Extent::At(Frame::Points([10.0, 20.0, 800.0, 600.0]))
    );

    // Unplaced shot confirmed by Ready(Some) succeeds with the confirmed description.
    let (read, verified) = finalize_capture(
        9,
        false,
        Some((raw(), None)),
        ok_attempts.clone(),
        || Duration::from_millis(45),
        || Bounded::Ready(Some(desc.clone())),
    );
    assert_eq!(verified, Some(desc));
    assert!(read.shot.is_ok());

    // Unplaced shot whose window vanished reports WindowNotFound.
    let (read, verified) = finalize_capture(
        9,
        false,
        Some((raw(), None)),
        ok_attempts.clone(),
        || Duration::from_millis(45),
        || Bounded::Ready(None),
    );
    assert_eq!(verified, None);
    assert!(read
        .shot
        .as_ref()
        .err()
        .expect("expected refusal")
        .is(RefusalCode::WindowNotFound));

    // Unplaced shot whose confirmation times out fails closed (never unconfirmed bounds or WindowNotFound).
    let (read, verified) = finalize_capture(
        9,
        false,
        Some((raw(), None)),
        ok_attempts.clone(),
        || Duration::from_millis(5_000),
        || Bounded::TimedOut,
    );
    assert_eq!(verified, None);
    assert_eq!(read.attempts, ok_attempts);
    let refusal = read.shot.as_ref().err().expect("expected refusal");
    assert!(refusal.is(RefusalCode::CaptureUnavailable));
    let fault = refusal.fault().unwrap();
    assert_eq!(fault.reason, Some("timed_out"));
    assert!(
        fault
            .detail
            .contains("could not be confirmed before the deadline"),
        "unexpected detail: {}",
        fault.detail
    );
}

#[test]
fn route_records_each_attempt_incrementally_and_shared_display_timeout_is_budget_skip() {
    let start = Instant::now();
    let deadline = start + Duration::from_secs(5);
    let recorder = ShotRecorder::new();
    let mut active_during_ask = Vec::new();
    let (image, attempts) = route_recording(
        false,
        true,
        deadline,
        || start,
        |backend, _| {
            active_during_ask.push((backend.name(), recorder.active_backend()));
            match backend {
                Screencapturekit => Err(Miss::new(Error, "not listed")),
                Skylight => Ok("sky"),
                Screencapture => panic!("disabled screencapture must not be asked"),
            }
        },
        &recorder,
    );
    assert_eq!(image, Some("sky"));
    assert_eq!(
        active_during_ask,
        vec![
            ("screencapturekit", Some("screencapturekit")),
            ("skylight", Some("skylight")),
        ]
    );
    assert_eq!(recorder.active_backend(), None);
    let streamed: Vec<_> = recorder
        .attempts()
        .into_iter()
        .map(|attempt| (attempt.backend, attempt.outcome))
        .collect();
    assert_eq!(
        streamed,
        vec![
            ("screencapturekit", Error),
            ("screencapture", Disabled),
            ("skylight", Done),
        ]
    );
    assert_eq!(attempts.len(), streamed.len());

    let skip = shared_display::skip_attempt(shared_display::SkipReason::TimedOut, 12);
    assert_eq!(skip.outcome, SkippedBudget);
    assert_eq!(skip.detail.as_deref(), Some("timed_out"));
    let refused = failure(7, false, &[skip], Duration::from_millis(12));
    assert_eq!(refused.fault().unwrap().reason, Some("timed_out"));

    let stalled = shared_display::skip_attempt(shared_display::SkipReason::WorkerStalled, 0);
    assert_eq!(stalled.outcome, Stalled);
    assert_eq!(stalled.detail.as_deref(), Some("worker_stalled"));

    let failed = shared_display::skip_attempt(shared_display::SkipReason::WorkerFailed, 1);
    assert_eq!(failed.outcome, Error);
    assert_eq!(failed.detail.as_deref(), Some("worker_failed"));
}

#[test]
fn slow_sck_execution_preserves_skylight_reserve_and_succeeds_within_deadline() {
    use coalesce::{run_with_busy_wait, SckWaiter};

    let t0 = Instant::now();
    let deadline = t0 + Duration::from_millis(5_000);

    // Helper boundary checks: only subtract SKYLIGHT_NEEDS when SkyLight
    // fallback is eligible and strictly more than 1 s remains.
    assert_eq!(sck_execution_share(Duration::ZERO, true), Duration::ZERO);
    assert_eq!(
        sck_execution_share(Duration::from_millis(800), true),
        Duration::from_millis(800)
    );
    assert_eq!(
        sck_execution_share(Duration::from_millis(1_000), true),
        Duration::from_millis(1_000)
    );
    assert_eq!(
        sck_execution_share(Duration::from_millis(1_001), true),
        Duration::from_millis(1)
    );
    assert_eq!(
        sck_execution_share(Duration::from_millis(5_000), true),
        Duration::from_millis(4_000)
    );
    assert_eq!(
        sck_execution_share(Duration::from_millis(5_000), false),
        Duration::from_millis(5_000)
    );
    assert_eq!(
        sck_busy_wait_reserve(t0 + Duration::from_millis(4_000), deadline, false),
        Duration::ZERO
    );
    assert_eq!(
        sck_busy_wait_reserve(
            t0 + Duration::from_millis(800),
            t0 + Duration::from_millis(800),
            false
        ),
        SKYLIGHT_NEEDS
    );
    assert_eq!(
        sck_busy_wait_reserve(deadline, deadline, true),
        Duration::ZERO
    );

    // 1. Live SCK stalls past 4 s: cut off at 4 s, skip screencapture, and
    //    SkyLight runs with the full 1 s reserve and succeeds within 5 s.
    for tool_off in [false, true] {
        let clock = Cell::new(t0);
        let mut sky_remaining = None;
        let mut sky_deadline = None;
        let (image, attempts) = route(
            false,
            tool_off,
            deadline,
            || clock.get(),
            |backend, share_deadline| match backend {
                Screencapturekit => run_with_busy_wait(
                    share_deadline,
                    sck_busy_wait_reserve(share_deadline, deadline, false),
                    || clock.get(),
                    |exec_deadline, _| {
                        assert_eq!(exec_deadline, deadline - SKYLIGHT_NEEDS);
                        Ok(SckWaiter::Fake)
                    },
                    |_, until| {
                        assert_eq!(until, deadline - SKYLIGHT_NEEDS);
                        clock.set(until);
                        None
                    },
                    |_, _| panic!("must not busy-wait when SCK started"),
                ),
                Screencapture => panic!("screencapture must not run after SCK timeout"),
                Skylight => {
                    sky_remaining = Some(deadline.saturating_duration_since(clock.get()));
                    sky_deadline = Some(share_deadline);
                    clock.set(clock.get() + Duration::from_millis(120));
                    Ok(captured_window(71, b"sky-rescued"))
                }
            },
        );
        assert_eq!(
            image.expect("SkyLight rescues slow SCK").image,
            test_frame(b"sky-rescued")
        );
        assert_eq!(sky_remaining, Some(SKYLIGHT_NEEDS));
        assert_eq!(sky_deadline, Some(deadline));
        assert_eq!(clock.get(), t0 + Duration::from_millis(4_120));
        assert_eq!(attempts[0].backend, Screencapturekit.name());
        assert_eq!(attempts[0].outcome, Timeout);
        assert_eq!(attempts[0].ms, 4_000);
        assert_eq!(
            attempts[1].outcome,
            if tool_off { Disabled } else { SkippedBudget }
        );
        assert_eq!(attempts[2].backend, Skylight.name());
        assert_eq!(attempts[2].outcome, Done);
        assert_eq!(attempts[2].ms, 120);
    }

    // 2. Combined chain: shared_display cleanly refuses at 3 s (the window
    //    moved) -> SCK gets 1 s and times out at 4 s -> SkyLight keeps its
    //    1 s reserve and succeeds at 4.08 s.
    let clock = Cell::new(t0 + Duration::from_millis(3_000));
    let recorder = ShotRecorder::new();
    let skip = shared_display::skip_attempt_with_timings(
        shared_display::SkipReason::Stale,
        3_000,
        Some(&shared_display::StepTimings::default()),
    );
    recorder.record(skip.clone());
    let (taken, attempts) = route_after_shared_display(
        false,
        true,
        deadline,
        || clock.get(),
        Some(skip),
        |backend, share_deadline| match backend {
            Screencapturekit => {
                assert_eq!(share_deadline, t0 + Duration::from_millis(4_000));
                clock.set(share_deadline);
                Err(Miss::new(
                    Timeout,
                    "ScreenCaptureKit timed out after 1000 ms",
                ))
            }
            Screencapture => panic!("disabled screencapture must not run"),
            Skylight => {
                assert_eq!(share_deadline, deadline);
                clock.set(t0 + Duration::from_millis(4_080));
                Ok(captured_window(72, b"sky-after-shared"))
            }
        },
        &recorder,
    );
    assert_eq!(
        taken.expect("SkyLight succeeds within 5 s").image,
        test_frame(b"sky-after-shared")
    );
    assert_eq!(attempts.len(), 4);
    assert_eq!(attempts[0].backend, shared_display::BACKEND_NAME);
    assert_eq!(attempts[0].outcome, AttemptOutcome::Skipped);
    assert_eq!(attempts[1].backend, Screencapturekit.name());
    assert_eq!(attempts[1].outcome, Timeout);
    assert_eq!(attempts[2].outcome, Disabled);
    assert_eq!(attempts[3].backend, Skylight.name());
    assert_eq!(attempts[3].outcome, Done);

    // 3. Direct `run_with_busy_wait` also honors `fallback_reserve` for live
    //    execution (not only busy-waiting), including with a real deadline.
    let direct_clock = Cell::new(t0);
    let err = run_with_busy_wait(
        deadline,
        SKYLIGHT_NEEDS,
        || direct_clock.get(),
        |exec_deadline, _| {
            assert_eq!(exec_deadline, deadline - SKYLIGHT_NEEDS);
            Ok(SckWaiter::Fake)
        },
        |_, until| {
            assert_eq!(until, deadline - SKYLIGHT_NEEDS);
            direct_clock.set(until);
            None
        },
        |_, _| panic!("must not busy-wait"),
    )
    .expect_err("direct slow SCK times out at reserve cutoff");
    assert_eq!(err.outcome, Timeout);
    assert_eq!(direct_clock.get(), deadline - SKYLIGHT_NEEDS);
}

#[test]
fn a_panel_check_without_an_answer_does_not_ask_for_a_capture() {
    assert_eq!(not_a_panel(Ok(false)), Ok(()));
    assert!(matches!(
        not_a_panel(Ok(true)),
        Err(SizeUnknown::NeedsCapture(_))
    ));
    assert_eq!(
        not_a_panel(Err(GaveUp)),
        Err(SizeUnknown::PanelServiceTimedOut)
    );
}
