// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use crate::ax::bindings::kAXErrorCannotComplete;
use crate::ax::snapshot::Snapshots;
use crate::capture::Backend;
use crate::tools::ToolState;
use crate::windows::WindowBounds;
use cua_driver_core::element_token::{token_for, ResolvedElement};
use std::sync::{mpsc, Arc};

const PID: i32 = 42;
const WID: u32 = 7;
/// The same window as core counts it.
const WINDOW: u64 = 7;
const MINUTE: Duration = Duration::from_secs(60);

fn refused(refusal: Refusal) -> (String, Value) {
    (refusal.to_string(), refusal.fields().clone())
}

fn unresolved(ax_window_count: usize, ax_windows_error: Option<i32>) -> WindowScope {
    WindowScope::AxUnresolved {
        ax_window_count,
        ax_windows_error,
    }
}

fn foreign() -> WindowScope {
    WindowScope::OwnerPidMismatch {
        owner_pid: 900,
        owner_app_name: "Open and Save Panel Service".into(),
    }
}

fn window(width: f64, height: f64) -> WindowDescription {
    WindowDescription {
        window_id: WID,
        pid: PID,
        app_name: "App".into(),
        title: "Main".into(),
        bounds: WindowBounds {
            x: 100.0,
            y: 200.0,
            width,
            height,
        },
        layer: 0,
        is_on_screen: true,
        alpha: 1.0,
    }
}

fn node(index: usize, title: Option<&str>) -> AXNode {
    AXNode {
        element_index: Some(index),
        role: "AXButton".into(),
        title: title.map(str::to_owned),
        value: None,
        description: None,
        placeholder: None,
        subrole: None,
        identifier: None,
        help: None,
        actions: vec![],
        custom_actions: vec![],
        element: None,
        depth: 0,
        parent_element_index: None,
        frame: None,
        value_state: None,
        value_description: None,
        min_value: None,
        max_value: None,
        enabled: None,
        selected: None,
        url: None,
        in_web_content: false,
    }
}

// ── Ownership ────────────────────────────────────────────────────────────────

#[test]
fn a_stale_window_id_says_whether_the_pid_still_exists() {
    let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
    let exited = child.id() as i32;
    child.wait().unwrap();
    for (pid, alive) in [(std::process::id() as i32, true), (exited, false)] {
        let refusal = window_scope_refusal(pid, WID, &WindowScope::NotFound).unwrap();
        let (_, fields) = refused(refusal);
        assert_eq!(fields["code"], "window_id_not_found");
        assert_eq!(
            (&fields["pid"], &fields["window_id"]),
            (&json!(pid), &json!(WID))
        );
        assert_eq!(fields["stale_pid_alive"], alive);
        assert!(fields["suggestion"]
            .as_str()
            .unwrap()
            .contains("list_windows"));
    }
}

/// #2237: the panel service owns TextEdit's Open panel. The refusal names the
/// owner to retry with and never redirects by itself.
#[test]
fn a_window_of_another_process_is_refused_with_its_owner() {
    let (_, fields) = refused(window_scope_refusal(PID, WID, &foreign()).unwrap());
    assert_eq!(fields["code"], "window_owner_pid_mismatch");
    assert_eq!(
        (&fields["pid"], &fields["owner_pid"]),
        (&json!(PID), &json!(900))
    );
    assert_eq!(fields["owner_app_name"], "Open and Save Panel Service");
    assert!(fields["suggestion"].as_str().unwrap().contains("pid=900"));
    for served in [WindowScope::Matched, unresolved(2, None)] {
        assert!(window_scope_refusal(PID, WID, &served).is_none());
    }
}

/// Nothing read before the window was lost may reach the caller.
#[test]
fn a_window_lost_during_the_read_is_refused() {
    let found = Lookup::Found(window(800.0, 600.0));
    let mut stolen = window(800.0, 600.0);
    stolen.pid = 900;
    stolen.app_name = "Open and Save Panel Service".into();
    let stolen = Lookup::Found(stolen);
    let matched = Some(&WindowScope::Matched);
    let empty = unresolved(0, None);

    assert_eq!(lost_window(PID, &found, matched), None);
    assert_eq!(lost_window(PID, &found, Some(&empty)), None);
    assert_eq!(lost_window(PID, &stolen, matched), Some(foreign()));
    assert_eq!(lost_window(PID, &stolen, None), Some(foreign()));
    assert_eq!(lost_window(PID, &found, Some(&foreign())), Some(foreign()));
    let gone = lost_window(PID, &Lookup::Gone, Some(&empty));
    assert_eq!(gone, Some(WindowScope::NotFound));
    // Its own tree was walked before it closed, and silence proves nothing.
    assert_eq!(lost_window(PID, &Lookup::Gone, matched), None);
    assert_eq!(lost_window(PID, &Lookup::Unanswered, Some(&empty)), None);
}

#[test]
fn the_ownership_lookup_is_bounded_by_what_the_caller_asked_for() {
    let ms = Duration::from_millis;
    assert_eq!(ownership_budget(true, true, 900, 700), ms(700));
    assert_eq!(ownership_budget(false, true, 900, 700), ms(900));
    assert_eq!(ownership_budget(false, false, 900, 700), ms(700));
    let longest = ownership_budget(true, true, 1, 3_600_000);
    assert_eq!(longest, MAX_OWNERSHIP_TIMEOUT);

    let (message, fields) = refused(ownership_timeout(PID, WID, ms(700), 712));
    assert!(message.contains("after 700 ms"), "{message}");
    assert_eq!(fields["code"], "windowserver_busy");
    assert_eq!(fields["reason"], "preflight_timed_out");
    assert_eq!(fields["retryable"], true);
    assert_eq!(fields["timings_ms"]["preflight"], 712);
}

#[tokio::test]
async fn a_probe_that_misses_its_deadline_has_no_answer() {
    assert_eq!(within(Instant::now() + MINUTE, || 5).await, Some(5));
    let expired = within(Instant::now(), || panic!("no time left")).await;
    assert_eq!(expired, None::<()>);
    let (release, blocked) = mpsc::channel::<()>();
    let soon = Instant::now() + Duration::from_millis(20);
    assert_eq!(within(soon, move || blocked.recv().is_ok()).await, None);
    drop(release);
    let panicked = within(Instant::now() + MINUTE, || panic!("probe")).await;
    assert_eq!(panicked, None::<()>);
}

// ── Picture ──────────────────────────────────────────────────────────────────

fn shot(window: &WindowDescription, native_size: (u32, u32)) -> CapturedWindow {
    CapturedWindow {
        image: CapturedImage::Png(vec![1]),
        native_size,
        window: window.clone(),
        backend: Backend::ScreenCaptureKit,
    }
}

#[test]
fn a_window_resized_during_its_capture_is_taken_once_more() {
    let window = window(800.0, 600.0);
    let later = Instant::now() + MINUTE;
    let mut sizes = vec![(1600, 1200), (400, 1200)];
    let taken = verified_capture(&window, later, |w| Ok(shot(w, sizes.pop().unwrap())));
    let taken = taken.expect("the second picture fits");
    assert_eq!((taken.scale, taken.original), (2.0, (1600, 1200)));

    let mut taken = 0;
    let mut wrong = |deadline| {
        let failure = verified_capture(&window, deadline, |w| {
            taken += 1;
            Ok(shot(w, (400, 1200)))
        });
        failure.err().expect("a picture of something else")
    };
    let mismatch = wrong(later);
    assert!(matches!(mismatch.error, PxFrameError::FrameMismatch { .. }));
    assert!(!mismatch.timed_out);
    assert!(wrong(Instant::now()).timed_out, "no time for a retake");
    assert_eq!(taken, 3);
}

#[tokio::test]
async fn a_capture_that_panics_or_hangs_is_a_failed_capture() {
    let panicking = tokio::task::spawn_blocking(|| panic!("simulated"));
    let (result, _) = finish_capture(WID, MINUTE, panicking).await;
    let failure = result.err().unwrap();
    assert!(!failure.timed_out);
    let failure = frame_failure(&failure.error, failure.timed_out);
    assert_eq!(failure.code, "px_capture_unavailable");
    assert!(failure.error.to_string().contains("screenshot task failed"));

    let hanging = tokio::spawn(std::future::pending());
    let (result, _) = finish_capture(WID, Duration::ZERO, hanging).await;
    assert!(result.err().unwrap().timed_out);
}

/// Each side waits for the other to have started, so both finish only if they
/// run at the same time.
#[tokio::test]
async fn the_capture_and_the_walk_overlap() {
    let (capture_started, capture_seen) = mpsc::channel();
    let (walk_started, walk_seen) = mpsc::channel();
    let side = |started: mpsc::Sender<()>, other: mpsc::Receiver<()>| {
        let task = tokio::task::spawn_blocking(move || {
            started.send(()).unwrap();
            other.recv_timeout(Duration::from_secs(10)).is_ok()
        });
        Some(async move { task.await.unwrap() })
    };
    let capture = side(capture_started, walk_seen);
    let walk = side(walk_started, capture_seen);
    let both = tokio::join!(when(capture), when(walk));
    assert_eq!(both, (Some(true), Some(true)));
    assert_eq!(when(None::<std::future::Ready<()>>).await, None);
}

// ── What a read leaves behind ────────────────────────────────────────────────

/// Record one read of the window the way core does.
fn record(
    state: &ToolState,
    rows: Rows<AxSnapshot>,
    frame: Result<f64, &FrameFailure>,
) -> cua_driver_core::observations::SnapshotUpdate {
    let failed = frame.as_ref().err().map(|f| (f.code.as_ref(), f.timed_out));
    let geometry = failed.is_none().then_some(WindowGeometry {
        width: 800.0,
        height: 600.0,
        display_scale: 2.0,
    });
    let frame = cua_driver_core::observations::FrameUpdate::of_read(
        frame.as_ref().ok().copied(),
        failed,
        geometry,
    );
    state
        .snapshots
        .record_read(PID, WINDOW, Some("s1"), rows, frame)
}

/// A tool state with one element and a 2x frame in each session.
fn seeded(sessions: [&str; 2]) -> (ToolState, [u32; 2]) {
    let state = ToolState::new(false, false, None);
    let ids = sessions.map(|session| {
        let rows = AxSnapshot::from_nodes(&[node(0, Some("OK"))]);
        let published =
            state
                .snapshots
                .publish_for_session(PID, WINDOW, rows, Some(session), Some(2.0));
        published.expect("publish snapshot").0
    });
    (state, ids)
}

fn frame_scale(state: &ToolState, session: &str) -> Result<f64, Value> {
    state
        .snapshots
        .screenshot_context(PID, Some(WINDOW), Some(session))
        .map(|frame| frame.scale)
        .map_err(|refusal| serde_json::to_value(refusal).unwrap())
}

fn token_works(state: &ToolState, id: u32) -> bool {
    let args = json!({ "element_token": token_for(id, 0), "_session_id": "s1" });
    matches!(
        state.snapshots.resolve(PID, &args),
        Ok(ResolvedElement::Element {
            window_id: WINDOW,
            element_index: 0,
            ..
        })
    )
}

fn unavailable() -> PxFrameError {
    PxFrameError::CaptureUnavailable {
        window_id: WID,
        reason: "capture deadline expired".into(),
    }
}

/// Only a capture that never came can have timed out, so a closed window never
/// suggests a larger capture_timeout_ms.
#[test]
fn a_failed_capture_retires_the_frame_and_says_why() {
    let mismatch = PxFrameError::FrameMismatch {
        window_id: WID,
        bounds_width: 800.0,
        bounds_height: 600.0,
        capture_width: 400,
        capture_height: 600,
        scale_x: 0.5,
        scale_y: 1.0,
    };
    let closed = PxFrameError::WindowNotFound { window_id: WID };
    for (error, code, timed_out) in [
        (unavailable(), "px_capture_unavailable", true),
        (closed, "px_window_not_found", false),
        (mismatch, "px_frame_mismatch", false),
    ] {
        assert!(!frame_failure(&error, false).timed_out);
        let failure = frame_failure(&error, true);
        assert_eq!(
            (failure.code.as_ref(), failure.timed_out),
            (code, timed_out)
        );
        assert_eq!(failure.error["code"], code);
        assert!(failure.note.as_deref().unwrap().contains(code));

        let (state, _) = seeded(["s1", "s2"]);
        let rows = AxSnapshot::from_nodes(&[]);
        record(&state, Rows::Replace(rows), Err(&failure));
        let refusal = frame_scale(&state, "s1").unwrap_err();
        let body = &refusal["structuredContent"];
        assert_eq!(body["code"], "screenshot_context_missing");
        assert_eq!(body["reason"], "capture_failed");
        assert_eq!(body["capture_error_code"], code);
        assert_eq!(body["capture_timed_out"], timed_out);
        let text = refusal["content"][0]["text"].as_str().unwrap();
        assert_eq!(text.contains("capture_timeout_ms"), timed_out, "{text}");
    }
}

#[test]
fn a_failed_screenshot_only_read_keeps_the_tokens_and_the_other_session() {
    let (state, [id, _]) = seeded(["s1", "s2"]);
    let rows = scoped_snapshot_rows(None, None);
    let update = record(&state, rows, Err(&frame_failure(&unavailable(), true)));
    assert!(update.id.is_none() && update.invalidated.is_empty());
    assert!(frame_scale(&state, "s1").is_err());
    assert!(token_works(&state, id));
    assert_eq!(frame_scale(&state, "s2"), Ok(2.0));
}

/// The tokens of the last walk may point into another window now; the picture
/// is of the right one and still grounds pixel actions.
#[test]
fn an_unresolved_window_retires_its_tokens_but_keeps_its_picture() {
    let (state, [id, _]) = seeded(["s1", "s2"]);
    assert!(token_works(&state, id));
    let scope = unresolved(1, None);
    let rows = scoped_snapshot_rows(Some(&scope), Some(AxSnapshot::from_nodes(&[])));
    let update = record(&state, rows, Ok(1.0));
    assert_eq!((update.id, update.invalidated), (None, vec![id]));
    assert!(!token_works(&state, id));
    assert_eq!(frame_scale(&state, "s1"), Ok(1.0));
}

#[test]
fn a_published_capture_admits_clicks_on_its_window() {
    use crate::tools::backend::Native;
    use cua_driver_core::{call::Call, os_backend::OsBackend, screen_lock::ScreenshotPublish};

    let os = Native {
        state: Arc::new(ToolState::new(false, false, None)),
    };
    let session = format!("window-capture-{}", uuid::Uuid::new_v4());
    let call = Call::parse(&json!({ "_session_id": session }));
    let png = cua_driver_core::image_utils::encode_rgba_to_png(&[7; 4 * 3 * 4], 4, 3).unwrap();
    let size = FrameSize {
        delivered: (4, 3),
        original: (8, 6),
    };
    let target = WindowTarget::new(PID as u32, WINDOW);
    let publish = |png| match os.publish_window(&call, target, png, size) {
        Ok(ScreenshotPublish::Published(capture_id)) => Ok(capture_id),
        Ok(ScreenshotPublish::WithheldLocked(error)) => panic!("withheld: {error}"),
        Err(refusal) => Err(refusal),
    };
    assert_eq!(publish(None).unwrap(), None);
    let capture_id = publish(Some(png)).unwrap().expect("a PNG is registered");
    let bindings = &os.state.capture_bindings;
    let click = bindings.admit_window_click(&capture_id, &call, PID, WID, (8, 6), (1.0, 2.0));
    assert_eq!(click.expect("admitted"), (2.0, 4.0));
    let (_, fields) = refused(publish(Some(Vec::new())).unwrap_err());
    assert_eq!(fields["code"], "capture_publication_failed");
}

// ── Rows ─────────────────────────────────────────────────────────────────────

/// The rows of an unresolved scope are counted but never handed out, and
/// frames are measured from the window's own origin.
#[test]
fn rows_are_placed_in_the_picture_only_when_the_window_matched() {
    let place = |scope_matched| {
        let mut button = node(0, Some("OK"));
        button.frame = Some([110.0, 220.0, 40.0, 20.0]);
        let outcome = WalkOutcome::timed_out(1_000, Duration::ZERO);
        let mut walk = TreeWalkResult::empty(outcome, None, 0);
        walk.nodes = vec![button];
        let mut tree = AxRows {
            pid: PID,
            walk,
            scope_matched,
            bounds: Some(window(400.0, 300.0).bounds),
        };
        let mut rows = Projection::new(tree.rows(), None, None, "");
        let image = FrameSize {
            delivered: (200, 150),
            original: (800, 600),
        };
        tree.place(&mut rows, &mut String::new(), Some(image), &mut json!({}));
        (rows.total, rows.elements, rows.observations.is_some())
    };
    let (total, elements, observed) = place(true);
    assert_eq!((total, elements.len(), observed), (1, 1, true));
    let in_picture = json!({ "x": 5, "y": 10, "w": 20, "h": 10 });
    assert_eq!(elements[0]["screenshot_frame"], in_picture);
    assert_eq!(place(false), (1, Vec::new(), false));
}

#[test]
fn a_row_carries_its_label_its_actions_and_a_token_that_resolves() {
    let mut nodes = vec![node(0, None), node(1, None), node(2, None)];
    nodes[0].description = Some("described".into());
    nodes[0].actions = vec!["AXPress".into()];
    nodes[1].value = Some("valued".into());
    nodes[2].identifier = Some("identified".into());
    let snapshots = Snapshots::new();
    let id = snapshots.publish(PID, WINDOW, AxSnapshot::from_nodes(&nodes));
    let rows = |id| Projection::new(nodes.iter().map(AXNode::row), id, None, "").elements;
    let elements = rows(Some(id));
    for (index, label) in ["described", "valued", "identified"].iter().enumerate() {
        let row = &elements[index];
        assert_eq!(
            (&row["label"], &row["element_index"]),
            (&json!(label), &json!(index))
        );
        let resolved = snapshots
            .resolve(PID, &json!({ "element_token": row["element_token"] }))
            .expect("token resolves");
        let (resolved, window_id, _) = resolved.into_parts(None);
        assert_eq!((resolved, window_id), (Some(index), Some(WINDOW)));
    }
    assert_eq!(elements[0]["actions"], json!(["AXPress"]));
    assert!(elements[1].get("actions").is_none());
    assert!(rows(None)[0].get("element_token").is_none());
}

// ── Degradation ──────────────────────────────────────────────────────────────

#[test]
fn a_degraded_tree_names_the_cause_closest_to_the_truth() {
    use Degradation::{
        AppUnresponsive, AxAppLaunching, AxTreeEmpty, AxWindowUnresolved, ScreenLocked,
    };
    let clean = Degradation::None;
    let matched = WindowScope::Matched;
    let failed = Some(kAXErrorCannotComplete);
    let launching = Some(WalkStop::AppLookupTimeout);
    let blocked = Some(WalkStop::AppUnresponsive);
    let missing = AxWindowUnresolved {
        ax_window_count: 3,
        ax_windows_error: failed,
    };
    for (elements, scope, stop, expected) in [
        (42, &matched, None, clean),
        (0, &matched, None, AxTreeEmpty),
        (0, &matched, launching, AxTreeEmpty),
        (244, &matched, Some(WalkStop::Timeout), clean),
        (0, &unresolved(3, failed), None, missing),
        // #9253: a blocked main thread also makes the window look unresolved.
        (244, &matched, blocked, AppUnresponsive),
        (0, &unresolved(0, failed), blocked, AppUnresponsive),
        (0, &unresolved(0, failed), launching, AxAppLaunching),
    ] {
        let rung = degradation_for(elements, Some(scope), stop);
        assert_eq!(rung, expected, "{elements} {scope:?} {stop:?}");
        // Every AXWindows list is empty while the screen is locked.
        let locked = if rung == clean { clean } else { ScreenLocked };
        assert_eq!(explain_locked_screen(rung, true), locked);
        assert_eq!(explain_locked_screen(rung, false), rung);
    }
}

#[test]
fn a_degraded_read_says_what_to_do_instead() {
    let explain = |rung: Degradation, host| {
        let mut fields = json!({});
        rung.explain(&mut fields, PID, WID, 1_000, host);
        fields
    };
    let missing = |ax_windows_error| Degradation::AxWindowUnresolved {
        ax_window_count: 2,
        ax_windows_error,
    };
    for (rung, reason, next) in [
        (Degradation::AxTreeEmpty, "ax_tree_empty", "px"),
        (
            Degradation::AxAppLaunching,
            "within the 1000 ms",
            "foreground",
        ),
        (Degradation::AppUnresponsive, "app_unresponsive", "wait"),
        (
            Degradation::ScreenLocked,
            "screen_locked",
            "wait_for_unlock",
        ),
        (missing(None), "none of the 2 AXWindow", "foreground"),
        (
            missing(Some(kAXErrorCannotComplete)),
            "kAXErrorCannotComplete",
            "foreground",
        ),
    ] {
        let fields = explain(rung, None);
        assert_eq!(fields["degraded"], true);
        let text = fields["degraded_reason"].as_str().unwrap();
        assert!(text.contains(reason), "{text}");
        assert_eq!(fields["escalation"]["recommended"], next, "{rung:?}");
        assert!(fields.get("ax_host_window_id").is_none());
    }
    assert_eq!(explain(Degradation::None, None), json!({}));
    // #7672: a popup's elements are in the tree of the window that opened it.
    let popup = explain(missing(None), Some(77));
    assert_eq!(popup["ax_host_window_id"], 77);
    for field in [&popup["degraded_reason"], &popup["escalation"]["reason"]] {
        assert!(field.as_str().unwrap().contains("window_id 77"), "{field}");
    }
}

#[test]
fn a_walk_that_never_returns_fails_the_read_unless_there_is_a_picture() {
    let limit = Duration::from_secs(7);
    let refusal = unanswered_walk(PID, 1_000, limit, false).err().unwrap();
    assert!(matches!(refusal, Refusal::Failed(_)));
    let walk = unanswered_walk(PID, 1_000, limit, true).ok().unwrap();
    assert!(walk
        .unanswered
        .unwrap()
        .contains("did not return within 7 s"));
    assert!(walk.rows.is_none() && walk.tree.nodes.is_empty());
    let scope = walk.tree.window_scope.as_ref();
    let rung = degradation_for(0, scope, walk.tree.walk.stop);
    assert_eq!(rung, Degradation::AppUnresponsive);
    assert!(matches!(scoped_snapshot_rows(scope, None), Rows::Retire));
}

// ── Background input ─────────────────────────────────────────────────────────

#[test]
fn what_the_read_settled_is_not_asked_of_the_app_again() {
    let found = Lookup::Found(window(800.0, 600.0));
    let settle = |live: &Lookup, locked, scope: &WindowScope, stop| {
        settled_background_facts(live, locked, Some(scope), stop)
    };
    let refusal = |settled| {
        let Settled::Facts(facts) = settled else {
            panic!("settled by the read");
        };
        let target = ExactWindowTarget {
            pid: PID,
            window_id: WID,
        };
        let key = BackgroundAction::GenericKey;
        background_input_capability_report(target, &facts, key, Some(true)).to_string()
    };
    let (matched, empty) = (WindowScope::Matched, unresolved(0, None));
    let locked = refusal(settle(&found, Lock::Locked, &empty, None));
    assert!(locked.contains("screen_locked"), "{locked}");
    let stop = Some(WalkStop::AppUnresponsive);
    let blocked = refusal(settle(&found, Lock::Unlocked, &matched, stop));
    assert!(blocked.contains("app_unresponsive"), "{blocked}");
    let missing = refusal(settle(&found, Lock::Unlocked, &empty, None));
    assert!(missing.contains("off_space_or_ax_unresolved"), "{missing}");
    let gone = refusal(settle(&Lookup::Gone, Lock::NotAsked, &matched, None));
    assert!(gone.contains("window_not_found"), "{gone}");

    let healthy = settle(&found, Lock::NotAsked, &matched, None);
    assert!(matches!(healthy, Settled::Probe(_)));
    for unknown in [
        settle(&Lookup::Unanswered, Lock::NotAsked, &matched, None),
        settle(&found, Lock::Unanswered, &empty, None),
    ] {
        assert!(matches!(unknown, Settled::Unknown));
    }
}

// ── Notes and report ─────────────────────────────────────────────────────────

#[test]
fn only_apps_that_draw_for_themselves_get_the_off_space_note() {
    let note = |chromium, own| off_space_staleness_note(chromium, own);
    assert!(note(true, true).unwrap().contains("Chromium"));
    assert!(note(false, true).unwrap().contains("bundles a renderer"));
    assert_eq!(note(false, false), None);
    // WeChat 4 bundles ANGLE and no Qt.
    assert!(bundles_own_renderer(["owl.framework", "libEGL.dylib"]));
    assert!(bundles_own_renderer(["Electron Framework.framework"]));
    assert!(bundles_own_renderer(["QtGui.framework"]));
    assert!(!bundles_own_renderer(["Sparkle.framework"]));
}

#[test]
fn a_read_reports_its_timings_and_how_the_picture_was_taken() {
    let report = |capture_ms| ReadReport {
        pid: PID,
        window_id: WID,
        call_started: Instant::now(),
        preflight_ms: 3,
        ax_launch_wait_ms: 0,
        ax_walk_ms: 20,
        capture_ms,
        capture_backend: capture_ms.map(|_| Backend::ScreenCaptureKit.name()),
        capture_timed_out: false,
        background: None,
    };
    let write = |report: ReadReport| {
        let mut fields = json!({});
        let delivered = Delivered {
            image: None,
            encode: Duration::from_millis(5),
        };
        report.write(&mut fields, delivered);
        fields
    };
    let fields = write(report(Some(40)));
    for (key, ms) in [
        ("preflight", 3),
        ("ax_walk", 20),
        ("capture_total", 40),
        ("encode", 5),
    ] {
        assert_eq!(fields["timings_ms"][key], ms, "{key}");
    }
    assert_eq!(fields["capture_backend"], "screencapturekit");
    assert_eq!(fields["capture_timed_out"], false);
    let fields = write(report(None));
    assert!(fields.get("capture_backend").is_none() && fields.get("capture_timed_out").is_none());
}
