// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use crate::element_token::{token_for, SESSION_SCOPED_SNAPSHOTS};
use crate::snapshot_test_support::Payload;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn pid_for_token_finds_the_owning_process() {
    let cache = Observations::new();
    let id = cache.publish(42, 7, Payload(vec![10, 20]));
    cache.publish(43, 8, Payload(vec![1]));
    let args = serde_json::json!({ "element_token": token_for(id, 1) });
    assert_eq!(cache.pid_for_token(&args), Some(42));
    assert_eq!(cache.pid_for_token(&serde_json::json!({})), None);
    let unknown = serde_json::json!({ "element_token": token_for(id + 1000, 0) });
    assert_eq!(cache.pid_for_token(&unknown), None);
}

#[test]
fn all_entry_points_use_the_same_snapshot_and_retire_it_together() {
    crate::tool::with_runtime_scope("target-resolution-test".into(), || {
        use crate::recording::recorded_element;
        let store = crate::snapshot_test_support::cache();
        let id = store.publish(42, 7, Payload(vec![3, 5]));
        let args = serde_json::json!({"element_token": token_for(id, 1)});
        let handle = format_snapshot_id(id);
        let owner = store.token_pid_resolver();
        let window = store.snapshot_window_resolver();
        assert_eq!(window(42, &handle), Some(7));
        assert_eq!(store.target_pid(&args).unwrap(), 42);
        assert!(owner(&args).live);
        assert_eq!(
            recorded_element(&store, 42, &args, false, |_, _, _| panic!("no geometry")),
            Some((7, None))
        );
        assert_eq!(
            recorded_element(&store, 42, &args, true, |_, i, value| Some((
                i as f64,
                value as f64
            ))),
            Some((7, Some((1.0, 5.0))))
        );
        store.publish(42, 7, Payload(vec![6, 7]));
        assert_eq!(window(42, &handle), None);
        assert!(!owner(&args).live);
        assert!(store.target_pid(&args).is_err());
        assert_eq!(
            recorded_element(&store, 42, &args, true, |_, _, _| panic!("retired")),
            None
        );
    });
}

#[test]
fn publish_then_resolve_returns_projection() {
    let cache = Observations::new();
    let id = cache.publish(42, 7, Payload(vec![10, 20, 30]));
    let result = cache
        .resolve(
            42,
            &serde_json::json!({ "element_token": token_for(id, 2) }),
        )
        .unwrap();
    assert!(matches!(
        result,
        ResolvedElement::Element { element: 30, .. }
    ));
}

#[test]
fn stale_token_for_a_process_with_no_snapshot_says_snapshots_are_per_session() {
    let cache = Observations::<Payload>::new();
    let error = cache
        .resolve(7, &serde_json::json!({ "element_token": token_for(0, 0) }))
        .unwrap_err();
    let structured = error.structured_content.unwrap();
    assert_eq!(structured["refusal"]["code"], "stale_element_token");
    let message = structured["refusal"]["message"].as_str().unwrap();
    assert!(
        message.contains("pid 7 has no current snapshot"),
        "{message}"
    );
    assert!(message.contains("\"session\" label"), "{message}");
}

#[test]
fn token_resolution_rejects_conflicting_windows() {
    let cache = Observations::new();
    let token = token_for(cache.publish(7, 42, Payload(vec![1])), 0);
    let mut args = serde_json::json!({ "element_token": token });
    for window_id in [None, Some(42)] {
        if let Some(window_id) = window_id {
            args["window_id"] = serde_json::json!(window_id);
        }
        assert!(matches!(
            cache.resolve(7, &args).unwrap(),
            ResolvedElement::Element { window_id: 42, .. }
        ));
    }
    args["window_id"] = serde_json::json!(99);
    let error = cache.resolve(7, &args).unwrap_err();
    let refusal = &error.structured_content.unwrap()["refusal"];
    assert_eq!(refusal["code"], "conflicting_element_target");
    let message = refusal["message"].as_str().unwrap();
    assert!(message.contains("window_id 42"), "{message}");
    assert!(
        message.contains("get_window_state with window_id 99"),
        "{message}"
    );
}

#[test]
fn token_of_an_owner_window_addresses_its_owned_dialog() {
    let cache = Observations::new();
    // 42 is the main window; 99 is its dialog, 100 a dialog of that dialog,
    // 7 an unrelated window.
    let token = token_for(cache.publish(7, 42, Payload(vec![1, 2])), 1);
    cache.set_window_owner_resolver(Arc::new(|window| match window {
        99 => Some(42),
        100 => Some(99),
        _ => None,
    }));
    for dialog in [99, 100] {
        let args = serde_json::json!({ "element_token": token, "window_id": dialog });
        // The owner stays the delivery window.
        assert!(matches!(
            cache.resolve(7, &args).unwrap(),
            ResolvedElement::Element {
                window_id: 42,
                element_index: 1,
                ..
            }
        ));
    }
    let unrelated = serde_json::json!({ "element_token": token, "window_id": 7 });
    assert_eq!(
        cache
            .resolve(7, &unrelated)
            .unwrap_err()
            .structured_content
            .unwrap()["refusal"]["code"],
        "conflicting_element_target"
    );
}

/// The IR-04 call sequence on Windows: the owner window is read (its UIA
/// tree nests the cookie dialog), list_windows then shows the dialog as its
/// own window, and the agent clicks the dialog's button with the dialog's
/// window_id. Without an owner resolver (the old behaviour) every attempt
/// is refused; with one, every attempt resolves.
#[test]
fn ir04_owned_dialog_click_sequence_repeats() {
    const MAIN: u64 = 66158;
    const DIALOG: u64 = 196632;
    let (mut before_refused, mut after_resolved) = (0, 0);
    for _ in 0..20 {
        for with_owner in [false, true] {
            let cache = Observations::new();
            if with_owner {
                cache.set_window_owner_resolver(Arc::new(|w| (w == DIALOG).then_some(MAIN)));
            }
            let token = token_for(cache.publish(8132, MAIN, Payload(vec![1, 2])), 0);
            let args = serde_json::json!({
                "pid": 8132, "window_id": DIALOG, "element_token": token
            });
            match cache.resolve(8132, &args) {
                Err(error) => {
                    assert_eq!(
                        error.structured_content.unwrap()["refusal"]["code"],
                        "conflicting_element_target"
                    );
                    before_refused += 1;
                }
                Ok(ResolvedElement::Element {
                    window_id: MAIN, ..
                }) => after_resolved += 1,
                Ok(_) => panic!("unexpected resolution"),
            }
        }
    }
    assert_eq!((before_refused, after_resolved), (20, 20));
}

#[test]
fn owner_cycles_terminate_and_are_refused() {
    let cache = Observations::new();
    let token = token_for(cache.publish(7, 42, Payload(vec![1])), 0);
    cache.set_window_owner_resolver(Arc::new(|window| match window {
        1 => Some(2),
        2 => Some(1),
        _ => None,
    }));
    let args = serde_json::json!({ "element_token": token, "window_id": 1 });
    assert_eq!(
        cache
            .resolve(7, &args)
            .unwrap_err()
            .structured_content
            .unwrap()["refusal"]["code"],
        "conflicting_element_target"
    );
}

#[test]
fn membership_matches_payload_length() {
    let cache = Observations::new();
    let id = cache.publish(9, 99, Payload(vec![1, 2, 3, 4, 5]));
    for index in 0..5 {
        assert!(cache
            .resolve(
                9,
                &serde_json::json!({ "element_token": token_for(id, index) })
            )
            .is_ok());
    }
    assert!(cache
        .resolve(9, &serde_json::json!({ "element_token": token_for(id, 5) }))
        .is_err());
}

fn token_refusal(cache: &Observations<Payload>, pid: i32, token: &str) -> serde_json::Value {
    cache
        .resolve(pid, &serde_json::json!({ "element_token": token }))
        .unwrap_err()
        .structured_content
        .unwrap()
}

#[test]
fn malformed_token_is_invalid_not_stale() {
    let cache = Observations::new();
    cache.publish(10, 1, Payload(vec![0]));
    assert_eq!(
        token_refusal(&cache, 10, "garbage")["refusal"]["code"],
        "invalid_element_token"
    );
}

/// #9346: a row sent as the JSON number `39` (or any non-string) was read
/// as "no token", so `type_text` typed wherever focus was and reported
/// success. It is refused; only an absent or null token means "none".
#[test]
fn non_string_token_is_invalid_not_ignored() {
    let cache = Observations::new();
    let id = cache.publish(10, 1, Payload(vec![0, 1]));
    for value in [
        serde_json::json!(1),
        serde_json::json!({ "element_token": token_for(id, 1) }),
        serde_json::json!([token_for(id, 1)]),
        serde_json::json!(true),
    ] {
        let refusal = cache
            .resolve(10, &serde_json::json!({ "element_token": value }))
            .unwrap_err()
            .structured_content
            .unwrap();
        assert_eq!(
            refusal["refusal"]["code"], "invalid_element_token",
            "{value}"
        );
        let message = refusal["refusal"]["message"].as_str().unwrap();
        assert!(message.contains("must be a string"), "{message}");
        assert!(message.contains(&token_for(id, 11)), "{message}");
    }
    for absent in [
        serde_json::json!({}),
        serde_json::json!({ "element_token": null }),
    ] {
        assert!(matches!(
            cache.resolve(10, &absent),
            Ok(ResolvedElement::None)
        ));
    }
}

#[test]
fn tokens_in_different_pids_dont_collide() {
    let cache = Observations::new();
    let first = cache.publish(100, 11, Payload(vec![0]));
    cache.publish(200, 22, Payload(vec![0]));
    assert_eq!(
        token_refusal(&cache, 200, &token_for(first, 0))["refusal"]["code"],
        "stale_element_token"
    );
}

/// R4. A refusal is supposed to tell the caller what *is* current so it can
/// recover without a blind re-read. The token-only path (a call carrying
/// `element_token` and no `pid`, which `fill_pid_from_token` resolves before
/// dispatch) used to answer only "stale or unknown", naming nothing.
///
/// This is the TLA+ finding replayed against the real store: read, read,
/// act with the token from the first read and no pid.
#[test]
fn the_token_only_refusal_names_the_current_snapshots() {
    let cache = Observations::new();
    let first = cache.publish(10, 100, Payload(vec![1, 2, 3]));
    let current = cache.publish(10, 100, Payload(vec![4, 5, 6])).to_owned();
    assert_ne!(first, current);

    let mut token_only = serde_json::json!({ "element_token": token_for(first, 0) });
    let refusal =
        crate::element_token::fill_pid_from_token(&mut token_only, |args| cache.token_owner(args))
            .expect_err("a token whose snapshot is gone must be refused");

    let structured = refusal.structured_content.clone().unwrap();
    assert_eq!(structured["refusal"]["code"], "stale_element_token");
    // The pid the token belonged to, and what is current for it.
    assert_eq!(structured["pid"], 10);
    assert_eq!(
        structured["current_snapshots"],
        serde_json::json!([{
            "snapshot_id": format_snapshot_id(current),
            "window_id": 100,
        }])
    );

    let text = crate::snapshot_test_support::text(&refusal);
    assert!(
        text.contains(&format_snapshot_id(current)),
        "the message must name the current snapshot: {text}"
    );
    assert!(text.contains("current snapshots for pid 10"), "{text}");

    // Both refusal shapes now report the same field.
    let with_pid = token_refusal(&cache, 10, &token_for(first, 0));
    assert_eq!(
        structured["current_snapshots"], with_pid["current_snapshots"],
        "the token-only refusal reports what the pid-carrying refusal reports"
    );
}

/// A token this runtime never minted cannot be attributed, and the refusal
/// says that rather than inventing a snapshot.
#[test]
fn an_unattributable_token_is_refused_without_inventing_a_snapshot() {
    let cache = Observations::new();
    cache.publish(10, 100, Payload(vec![1, 2, 3]));

    let mut unknown = serde_json::json!({ "element_token": token_for(0xdead_beef, 0) });
    let refusal =
        crate::element_token::fill_pid_from_token(&mut unknown, |args| cache.token_owner(args))
            .expect_err("an unknown token is refused");
    let structured = refusal.structured_content.clone().unwrap();
    assert_eq!(structured["refusal"]["code"], "stale_element_token");
    assert!(
        structured.get("current_snapshots").is_none(),
        "no attribution, no snapshot claim: {structured}"
    );
    let text = crate::snapshot_test_support::text(&refusal);
    assert!(text.contains("cannot be attributed to a pid"), "{text}");
    assert!(
        !text.contains(&format_snapshot_id(1)) && !text.contains("window 100"),
        "an unattributed refusal must not name another process's snapshot: {text}"
    );
}

/// Attribution survives retirement, so a token one read behind still says
/// whose snapshots replaced it — but a token retired by `clear` is gone.
#[test]
fn a_retired_snapshot_still_attributes_its_token() {
    let cache = Observations::new();
    let first = cache.publish(7, 42, Payload(vec![1]));
    retire(&cache, 7, 42, None);
    let owner = cache.token_owner(&serde_json::json!({ "element_token": token_for(first, 0) }));
    assert_eq!(owner.pid, Some(7));
    assert!(owner.current.is_empty(), "the lane was removed");
    assert!(!owner.live, "a removed snapshot is not live");

    let mut args = serde_json::json!({ "element_token": token_for(first, 0) });
    let refusal =
        crate::element_token::fill_pid_from_token(&mut args, |args| cache.token_owner(args))
            .expect_err("the snapshot is gone");
    let text = crate::snapshot_test_support::text(&refusal);
    assert!(
        text.contains("pid 7 has no current snapshot"),
        "a known pid with nothing current says so: {text}"
    );
    assert!(text.contains(SESSION_SCOPED_SNAPSHOTS), "{text}");
    assert_eq!(
        refusal.structured_content.unwrap()["current_snapshots"],
        serde_json::json!([])
    );
}

#[test]
fn stale_token_names_the_current_snapshots() {
    let cache = Observations::new();
    let current = cache.publish(1, 555, Payload(vec![0]));
    let structured = token_refusal(&cache, 1, &token_for(0xdead, 0));
    assert_eq!(structured["refusal"]["code"], "stale_element_token");
    assert_eq!(
        structured["current_snapshots"],
        serde_json::json!([{ "snapshot_id": format_snapshot_id(current), "window_id": 555 }])
    );
    let message = structured["refusal"]["message"].as_str().unwrap();
    assert!(message.contains("current snapshots for pid 1"), "{message}");
    assert!(
        !message.contains(SESSION_SCOPED_SNAPSHOTS),
        "a caller with snapshots needs no session hint: {message}"
    );
}

#[test]
fn clear_then_publish_starts_clean() {
    let cache = Observations::new();
    let first = cache.publish(1, 1, Payload(vec![0]));
    cache.publish(1, 2, Payload(vec![0]));
    cache.publish(2, 3, Payload(vec![0]));
    assert_eq!(cache.clear(), 2, "one per process, not per window");
    assert_eq!(cache.clear(), 0);
    assert_eq!(
        token_refusal(&cache, 1, &token_for(first, 0))["refusal"]["code"],
        "stale_element_token"
    );
    let second = cache.publish(1, 1, Payload(vec![0]));
    assert!(cache
        .resolve(
            1,
            &serde_json::json!({ "element_token": token_for(second, 0) })
        )
        .is_ok());
}

#[test]
fn missing_token_resolves_to_none() {
    assert!(matches!(
        Observations::<Payload>::new()
            .resolve(1, &serde_json::json!({}))
            .unwrap(),
        ResolvedElement::None
    ));
}

#[test]
fn runtime_store_discovery_is_weak_and_shared_across_calls() {
    crate::tool::with_runtime_scope("token-discovery-test".into(), || {
        let cache = Arc::new(Observations::<Payload>::new());
        register_runtime_store(&cache);
        assert!(Arc::ptr_eq(
            &cache,
            &current_runtime_store::<Payload>().unwrap()
        ));
        drop(cache);
        assert!(current_runtime_store::<Payload>().is_none());
    });
}

fn retire<S: SnapshotPayload>(
    cache: &Observations<S>,
    pid: i32,
    window: u64,
    session: Option<&str>,
) -> Vec<u32> {
    let frame = FrameUpdate::Omitted { geometry: None };
    cache
        .record_read(pid, window, session, Rows::Retire, frame)
        .invalidated
}

fn refusal_code(refusal: impl Into<ToolResult>) -> String {
    refusal.into().structured_content.unwrap()["code"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn scale(cache: &Observations<Payload>, window_id: u64, session: &str) -> Option<f64> {
    cache
        .screenshot_context(10, Some(window_id), Some(session))
        .ok()
        .map(|context| context.scale)
}

fn current_frame(cache: &Observations<Payload>, session: &str) -> ScreenshotContext {
    cache
        .screenshot_context(10, Some(20), Some(session))
        .unwrap()
}

#[test]
fn screenshot_coordinates_never_borrow_another_sessions_latest_transform() {
    let cache = Observations::new();
    cache.publish_for_session(10, 20, Payload(vec![]), Some("client-a"), Some(7.35));
    assert_eq!(scale(&cache, 20, "client-a"), Some(7.35));

    cache.publish_for_session(10, 20, Payload(vec![]), Some("client-b"), Some(1.0));
    assert_eq!(scale(&cache, 20, "client-b"), Some(1.0));
    assert_eq!(
        scale(&cache, 20, "client-a"),
        Some(7.35),
        "a keeps the frame of its own screenshot"
    );
    let refusal = cache
        .screenshot_context(10, Some(20), Some("client-c"))
        .expect_err("a session without a screenshot of its own is refused");
    assert_eq!(refusal_code(refusal), "screenshot_context_missing");
}

#[test]
fn window_pixels_need_a_session_screenshot_unless_marked_native() {
    let cache = Observations::new();
    let session = |extra: serde_json::Value| {
        let mut args = serde_json::json!({ "_session_id": "client-a" });
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        crate::call::Call::parse(&args)
    };
    let refusal = cache
        .screenshot_scale(10, Some(20), &session(serde_json::json!({})))
        .expect_err("pixels without a read are refused");
    assert_eq!(refusal_code(refusal), "screenshot_context_missing");
    let native = session(serde_json::json!({ NATIVE_WINDOW_PIXELS_ARG: true }));
    assert_eq!(cache.screenshot_scale(10, Some(20), &native).unwrap(), 1.0);

    // Native pixels ignore the session's screenshot scale; other calls use it.
    cache.publish_for_session(10, 20, Payload(vec![]), Some("client-a"), Some(2.5));
    assert_eq!(cache.screenshot_scale(10, Some(20), &native).unwrap(), 1.0);
    assert_eq!(
        cache
            .screenshot_scale(10, Some(20), &session(serde_json::json!({})))
            .unwrap(),
        2.5
    );
    // Only the boolean true marks native pixels.
    let refusal = cache
        .screenshot_scale(
            10,
            Some(21),
            &session(serde_json::json!({ NATIVE_WINDOW_PIXELS_ARG: "true" })),
        )
        .expect_err("a non-boolean marker is not native pixels");
    assert_eq!(refusal_code(refusal), "screenshot_context_missing");
}

#[test]
fn screenshot_transforms_are_independent_across_windows() {
    let cache = Observations::new();
    cache.publish_for_session(10, 20, Payload(vec![]), Some("client-a"), Some(7.35));
    cache.publish_for_session(10, 21, Payload(vec![]), Some("client-b"), Some(2.0));
    assert_eq!(scale(&cache, 20, "client-a"), Some(7.35));
    assert_eq!(scale(&cache, 21, "client-b"), Some(2.0));
}

#[test]
fn same_session_latest_snapshot_replaces_or_refuses_older_image_context() {
    let cache = Observations::new();
    cache.publish_for_session(10, 20, Payload(vec![]), Some("client-a"), Some(7.35));
    cache.publish_for_session(10, 20, Payload(vec![]), Some("client-a"), Some(1.0));
    assert_eq!(
        scale(&cache, 20, "client-a"),
        Some(1.0),
        "a newer native capture replaces the older resized frame"
    );

    cache.publish_for_session(10, 20, Payload(vec![]), Some("client-a"), None);
    assert_eq!(
        scale(&cache, 20, "client-a"),
        None,
        "a newer tree-only observation retires the older image frame"
    );
}

const SIZE: Option<WindowGeometry> = geometry(900.0, 680.0, 1.0);

const fn geometry(width: f64, height: f64, display_scale: f64) -> Option<WindowGeometry> {
    Some(WindowGeometry {
        width,
        height,
        display_scale,
    })
}

fn captured(scale: f64, geometry: Option<WindowGeometry>) -> FrameUpdate {
    FrameUpdate::Captured {
        scale,
        native: Some((1800, 1360)),
        geometry,
    }
}

fn rows(len: usize) -> Rows<Payload> {
    Rows::Replace(Payload((0..len).collect()))
}

#[test]
fn a_tree_read_keeps_the_image_while_the_window_geometry_holds() {
    let cache = Observations::new();
    let tree = |session, geometry| {
        cache.record_read(
            10,
            20,
            Some(session),
            rows(1),
            FrameUpdate::Omitted { geometry },
        );
    };
    let image = |scale| {
        cache.record_read(10, 20, Some("a"), rows(1), captured(scale, SIZE));
        current_frame(&cache, "a")
    };
    let reason = || {
        let refused = cache
            .screenshot_context(10, Some(20), Some("a"))
            .unwrap_err();
        ToolResult::from(refused).structured_content.unwrap()["reason"].clone()
    };
    let first = image(2.0);
    for unchanged in [SIZE, geometry(900.4, 679.6, 1.0), SIZE] {
        tree("a", unchanged);
        assert_eq!(
            current_frame(&cache, "a"),
            first,
            "same image and transform"
        );
    }
    for changed in [geometry(901.0, 680.0, 1.0), geometry(900.0, 680.0, 2.0)] {
        image(2.0);
        tree("a", changed);
        assert_eq!(reason(), "window_resized");
        tree("a", SIZE);
        assert_eq!(reason(), "no_screenshot", "a retired image never returns");
    }
    image(1.0);
    tree("b", SIZE);
    assert_eq!(scale(&cache, 20, "a"), Some(1.0));
    assert_eq!(
        scale(&cache, 20, "b"),
        None,
        "never inherits a foreign frame"
    );
    tree("a", None);
    assert_eq!(reason(), "no_screenshot", "unknown geometry proves nothing");
}

/// A pixel action needs no capture to learn the size of an image the driver
/// already took, but only while the window and its display are the same.
#[test]
fn a_verified_screenshot_measures_its_window_until_the_geometry_changes() {
    crate::tool::with_runtime_scope("screenshot-size".into(), || {
        // Other tests in this process register stores too.
        const PID: i32 = 987_001;
        let store = Arc::new(Observations::new());
        register_runtime_store(&store);
        let size = |window, now: Option<WindowGeometry>| screenshot_size(PID, window, now.unwrap());
        let read = |frame| store.record_read(PID, 20, Some("a"), rows(1), frame);
        assert_eq!(size(20, SIZE), None);
        read(captured(2.0, SIZE));
        read(FrameUpdate::Omitted { geometry: SIZE });
        assert_eq!(size(20, SIZE), Some((1800, 1360)));
        assert_eq!(size(21, SIZE), None, "another window");
        for changed in [geometry(901.0, 680.0, 1.0), geometry(900.0, 680.0, 2.0)] {
            assert_eq!(size(20, changed), None);
        }
        read(FrameUpdate::Failed {
            code: "capture_unavailable".into(),
            timed_out: false,
        });
        assert_eq!(size(20, SIZE), None, "a failed capture measures nothing");
        retire_runtime_scope("screenshot-size");
    });
}

#[test]
fn the_image_outlives_rows_that_could_not_be_tied_to_the_window() {
    let cache = Observations::new();
    let id = cache
        .record_read(10, 20, Some("a"), rows(2), captured(2.0, SIZE))
        .id
        .unwrap();
    let geometry = SIZE;
    let update = cache.record_read(
        10,
        20,
        Some("a"),
        Rows::Retire,
        FrameUpdate::Omitted { geometry },
    );
    assert_eq!((update.id, update.invalidated), (None, vec![id]));
    assert!(update.recorded && !update.frame_captured);
    assert_eq!(scale(&cache, 20, "a"), Some(2.0));
    let token = serde_json::json!({ "element_token": token_for(id, 0) });
    assert!(cache.resolve(10, &token).is_err());
}

#[test]
fn retiring_rows_with_captured_frame_reports_recorded_and_frame_captured() {
    let cache = Observations::new();
    let id = cache
        .record_read(10, 20, Some("a"), rows(2), captured(2.0, SIZE))
        .id
        .unwrap();

    let retired = cache.record_read(10, 20, Some("a"), Rows::Retire, captured(1.5, SIZE));
    assert_eq!(retired.id, None);
    assert!(!retired.refreshed);
    assert!(retired.recorded);
    assert!(retired.frame_captured);
    assert_eq!(retired.invalidated, vec![id]);
    assert_eq!(scale(&cache, 20, "a"), Some(1.5));
    let token = serde_json::json!({ "element_token": token_for(id, 0), "_session_id": "a" });
    assert!(cache.resolve(10, &token).is_err());

    let failed = cache.record_read(
        10,
        20,
        Some("a"),
        Rows::Retire,
        FrameUpdate::Failed {
            code: "capture_unavailable".into(),
            timed_out: false,
        },
    );
    assert_eq!(failed.id, None);
    assert!(failed.recorded);
    assert!(!failed.frame_captured);

    let kept = cache.record_read(10, 21, Some("a"), Rows::Keep, captured(1.0, SIZE));
    assert_eq!(kept.id, None);
    assert!(!kept.refreshed);
    assert!(kept.recorded);
    assert!(kept.frame_captured);
}

#[test]
fn screenshot_only_read_refreshes_the_frame_and_keeps_tokens() {
    let cache = Observations::new();
    let capture =
        |window, scale| cache.record_read(10, window, Some("a"), Rows::Keep, captured(scale, None));
    let first = capture(20, 1.0);
    assert!(
        first.id.is_none() && !first.refreshed,
        "an image has no rows"
    );
    assert_eq!(scale(&cache, 20, "a"), Some(1.0));
    let (id, invalidated) = cache
        .publish_for_session(10, 20, Payload(vec![5, 6, 7]), Some("a"), None)
        .unwrap();
    assert!(invalidated.is_empty());
    assert_eq!(scale(&cache, 20, "a"), None);
    let update = capture(20, 2.0);
    assert!(update.refreshed && update.invalidated.is_empty());
    assert_eq!(update.id, Some(id));
    assert_eq!(scale(&cache, 20, "a"), Some(2.0));
    let token = serde_json::json!({ "element_token": token_for(id, 2) });
    assert!(matches!(
        cache.resolve(10, &token).unwrap(),
        ResolvedElement::Element { element: 7, .. }
    ));
}

#[test]
fn a_failed_capture_retires_the_image_and_says_why() {
    let cache = Observations::new();
    let fail = |window, rows, code: &str, timed_out| {
        let code = code.to_owned();
        let failed = FrameUpdate::Failed { code, timed_out };
        cache.record_read(10, window, Some("a"), rows, failed)
    };
    let refusal = |window| {
        let refused: ToolResult = cache
            .screenshot_context(10, window, Some("a"))
            .unwrap_err()
            .into();
        let text = crate::snapshot_test_support::text(&refused);
        assert!(!text.contains("changed size"), "{text}");
        (refused.structured_content.unwrap(), text)
    };

    fail(30, rows(1), "capture_unavailable", true);
    let (data, text) = refusal(Some(30));
    assert_eq!(data["code"], "screenshot_context_missing");
    assert_eq!(data["effect"], "refused");
    assert_eq!(data["reason"], "capture_failed");
    assert_eq!(data["capture_error_code"], "capture_unavailable");
    assert_eq!(data["capture_timed_out"], true);
    assert!(data.get("hint").is_none());
    for part in ["timed out", "capture_timeout_ms", "screenshot_frame_valid"] {
        assert!(text.contains(part), "{text}");
    }
    assert_eq!(refusal(None).0["reason"], "capture_failed");

    fail(31, rows(1), "px_frame_mismatch", false);
    let (data, text) = refusal(Some(31));
    assert_eq!(data["capture_error_code"], "px_frame_mismatch");
    assert_eq!(data["capture_timed_out"], false);
    assert!(!text.contains("capture_timeout_ms"), "{text}");
    assert!(text.contains("px_frame_mismatch"), "{text}");
    assert_eq!(refusal(None).0["reason"], "ambiguous_window");

    // A screenshot-only failure leaves the rows and other sessions alone.
    for session in ["a", "b"] {
        cache.record_read(10, 32, Some(session), rows(1), captured(2.0, SIZE));
    }
    let id = cache
        .record_read(10, 32, Some("a"), rows(1), captured(2.0, SIZE))
        .id
        .unwrap();
    let update = fail(32, Rows::Keep, "capture_unavailable", false);
    assert!(update.id.is_none() && !update.refreshed && update.invalidated.is_empty());
    assert_eq!(refusal(Some(32)).0["reason"], "capture_failed");
    assert_eq!(scale(&cache, 32, "b"), Some(2.0));
    let token = serde_json::json!({ "element_token": token_for(id, 0), "_session_id": "a" });
    assert!(cache.resolve(10, &token).is_ok());
}

#[test]
fn missing_frame_refusals_say_why() {
    let cache = Observations::new();
    let reason = |cache: &Observations<Payload>, window: u64| {
        let refused: ToolResult = cache
            .screenshot_context(10, Some(window), Some("a"))
            .unwrap_err()
            .into();
        let structured = refused.structured_content.clone().unwrap();
        assert_eq!(structured["code"], "screenshot_context_missing");
        let reason = structured["reason"].as_str().unwrap().to_owned();
        // Only the misses a session label can explain point at it.
        let session_explained = matches!(reason.as_str(), "window_never_read" | "other_session");
        assert_eq!(
            structured.get("hint").and_then(|hint| hint.as_str()),
            session_explained.then_some(SESSION_SCOPED_SNAPSHOTS),
            "{reason}"
        );
        (reason, crate::snapshot_test_support::text(&refused))
    };
    let (why, text) = reason(&cache, 20);
    assert_eq!(why, "window_never_read");
    assert!(
        text.contains("get_window_state(pid:10, window_id:20)"),
        "{text}"
    );
    assert!(text.contains("another window's"), "{text}");

    cache.publish_for_session(10, 20, Payload(vec![1]), Some("a"), None);
    assert_eq!(reason(&cache, 20).0, "no_screenshot");

    cache.publish_for_session(10, 21, Payload(vec![1]), Some("b"), Some(1.0));
    assert_eq!(reason(&cache, 21).0, "other_session");
}

#[test]
fn bare_row_number_resolves_against_the_named_windows_current_snapshot() {
    let cache = Observations::new();
    let first = cache.publish(10, 20, Payload(vec![100, 101, 102]));
    cache.publish(10, 21, Payload(vec![200, 201]));

    let row = serde_json::json!({ "element_token": "2", "window_id": 20 });
    assert!(matches!(
        cache.resolve(10, &row).unwrap(),
        ResolvedElement::Element {
            window_id: 20,
            element_index: 2,
            element: 102,
            ..
        }
    ));

    // Two windows and no window_id: refused, naming the full tokens.
    let refused = cache
        .resolve(10, &serde_json::json!({ "element_token": "1" }))
        .unwrap_err();
    let text = crate::snapshot_test_support::text(&refused);
    assert!(text.contains("is a row number, not a token"), "{text}");
    assert!(
        text.contains(&format!("\"{}\" (window 20)", token_for(first, 1))),
        "{text}"
    );

    // One snapshot for the pid: the row is unambiguous.
    let only = Observations::new();
    only.publish(11, 30, Payload(vec![7, 8]));
    assert!(matches!(
        only.resolve(11, &serde_json::json!({ "element_token": "1" }))
            .unwrap(),
        ResolvedElement::Element { element: 8, .. }
    ));

    // Garbage still fails, with the expected shape spelled out.
    let refused = cache
        .resolve(10, &serde_json::json!({ "element_token": "row11" }))
        .unwrap_err();
    let text = crate::snapshot_test_support::text(&refused);
    assert!(text.contains("use <snapshot_id>:<row>"), "{text}");
}

/// R3. A bare row number carries no snapshot id, so it names a read only
/// while it is still the only read of that window the caller made. Acting
/// with a row remembered from an earlier read must not silently act on
/// whatever element now sits at that row.
///
/// This is the TLA+ finding replayed against the real store: read (row [1]
/// = 20), read again (row [1] = 88), act "1". Before the fix that acted on
/// 88 and reported success.
#[test]
fn a_bare_row_number_does_not_re_point_at_a_newer_snapshot() {
    let cache = Observations::new();
    let first = cache.publish(10, 100, Payload(vec![10, 20, 30]));
    // The row the model read, and the element it saw there.
    let seen = match cache
        .resolve(
            10,
            &serde_json::json!({ "element_token": token_for(first, 1) }),
        )
        .unwrap()
    {
        ResolvedElement::Element { element, .. } => element,
        ResolvedElement::None => panic!("row [1] exists"),
    };
    assert_eq!(seen, 20);

    let second = cache.publish(10, 100, Payload(vec![99, 88, 77]));
    assert_ne!(first, second);
    let bare = serde_json::json!({ "pid": 10, "window_id": 100, "element_token": "1" });
    let refused = cache
        .resolve(10, &bare)
        .expect_err("a bare row from a retired read must be refused, not re-pointed");
    let text = crate::snapshot_test_support::text(&refused);
    assert!(
        text.contains("no longer names the read it was printed in"),
        "the refusal must say the row is stale: {text}"
    );
    assert!(
        text.contains(&token_for(second, 1)),
        "the refusal must name the current token for that row: {text}"
    );
    assert!(
        !text.contains("row [1] = ") && !text.contains("clicked"),
        "the refusal must not describe an action: {text}"
    );
    let structured = refused.structured_content.unwrap();
    assert_eq!(structured["refusal"]["code"], "invalid_element_token");
    assert_eq!(structured["reason"], "stale_bare_row");
    assert_eq!(structured["current_snapshot"], format_snapshot_id(second));
    assert_eq!(structured["window_id"], 100);

    // The full token from the read the caller meant still resolves — the
    // fix refuses the ambiguous form, it does not break element addressing.
    assert!(matches!(
        cache
            .resolve(
                10,
                &serde_json::json!({ "element_token": token_for(second, 1) })
            )
            .unwrap(),
        ResolvedElement::Element { element: 88, .. }
    ));
}

/// A bare row number names the caller's own read: another session reading
/// the window does not re-point it, and the caller's own second read
/// retires it.
#[test]
fn a_bare_row_number_follows_the_callers_own_reads() {
    let cache = Observations::new();
    cache
        .publish_for_session(10, 100, Payload(vec![1, 2]), Some("mine"), None)
        .unwrap();
    cache
        .publish_for_session(10, 100, Payload(vec![7, 8]), Some("theirs"), None)
        .unwrap();

    let row = |token: &str| {
        serde_json::json!({
            "window_id": 100,
            "element_token": token,
            "_session_id": "mine",
        })
    };
    assert!(
        matches!(
            cache.resolve(10, &row("0")).unwrap(),
            ResolvedElement::Element { element: 1, .. }
        ),
        "another session's read does not re-point my row"
    );

    // A caller's own second read spends the convenience too: the number
    // still cannot say which of its two reads printed it.
    cache
        .publish_for_session(10, 100, Payload(vec![5, 6]), Some("mine"), None)
        .unwrap();
    let refused = cache
        .resolve(10, &row("1"))
        .expect_err("two reads, one ambiguous number");
    assert_eq!(
        refused.structured_content.unwrap()["reason"],
        "stale_bare_row"
    );

    // A window this caller has read once is unambiguous.
    cache
        .publish_for_session(10, 101, Payload(vec![3, 4]), Some("mine"), None)
        .unwrap();
    assert!(matches!(
        cache
            .resolve(
                10,
                &serde_json::json!({
                    "window_id": 101,
                    "element_token": "1",
                    "_session_id": "mine",
                }),
            )
            .unwrap(),
        ResolvedElement::Element { element: 4, .. }
    ));
}

/// #4722: two sessions reading the same window each keep their own latest
/// snapshot. Another session's read, screenshot-only refresh, unscoped
/// removal or reads of other windows never retire this session's tokens.
#[test]
fn another_sessions_read_of_the_same_window_keeps_this_sessions_tokens() {
    let cache = Observations::new();
    let as_session = |token: String, session: &str| serde_json::json!({ "element_token": token, "_session_id": session });
    let (mine, _) = cache
        .publish_for_session(10, 100, Payload(vec![1, 2, 3]), Some("a"), None)
        .unwrap();
    let (theirs, invalidated) = cache
        .publish_for_session(10, 100, Payload(vec![7, 8, 9]), Some("b"), Some(2.0))
        .unwrap();
    assert!(
        invalidated.is_empty(),
        "b's read must not retire a's snapshot: {invalidated:?}"
    );
    assert!(matches!(
        cache
            .resolve(10, &as_session(token_for(mine, 2), "a"))
            .unwrap(),
        ResolvedElement::Element {
            window_id: 100,
            element: 3,
            ..
        }
    ));
    assert!(matches!(
        cache
            .resolve(10, &as_session(token_for(theirs, 2), "b"))
            .unwrap(),
        ResolvedElement::Element { element: 9, .. }
    ));

    // a's bare row still names a's only read of the window.
    let row = serde_json::json!({ "element_token": "1", "window_id": 100, "_session_id": "a" });
    assert!(matches!(
        cache.resolve(10, &row).unwrap(),
        ResolvedElement::Element { element: 2, .. }
    ));

    // b's screenshot-only refresh updates b's frame, not a's snapshot.
    assert_eq!(
        cache
            .record_read(10, 100, Some("b"), Rows::Keep, captured(3.0, None))
            .id,
        Some(theirs)
    );
    assert_eq!(scale(&cache, 100, "b"), Some(3.0));
    assert_eq!(scale(&cache, 100, "a"), None, "a never took a screenshot");

    // b reading more windows than the lane holds evicts only b's snapshots.
    for window_id in 101..=(100 + LRU_CAP_PER_PID as u64) {
        cache.publish_for_session(10, window_id, Payload(vec![0]), Some("b"), None);
    }
    // b's unscoped read of the window drops b's snapshot only.
    cache.publish_for_session(10, 100, Payload(vec![4]), Some("b"), None);
    assert_eq!(retire(&cache, 10, 100, Some("b")).len(), 1);
    assert!(matches!(
        cache
            .resolve(10, &as_session(token_for(mine, 0), "a"))
            .unwrap(),
        ResolvedElement::Element { element: 1, .. }
    ));

    // a's own re-read still retires a's earlier snapshot.
    let (newer, invalidated) = cache
        .publish_for_session(10, 100, Payload(vec![5]), Some("a"), None)
        .unwrap();
    assert_eq!(invalidated, vec![mine]);
    let stale = cache
        .resolve(10, &as_session(token_for(mine, 0), "a"))
        .unwrap_err();
    assert_eq!(
        stale.structured_content.unwrap()["refusal"]["code"],
        "stale_element_token"
    );
    assert!(cache
        .resolve(10, &as_session(token_for(newer, 0), "a"))
        .is_ok());
}

/// A bare row number from a caller that has read nothing this session has
/// no read behind it, and the refusal says so instead of guessing.
#[test]
fn a_bare_row_number_without_a_read_of_your_own_is_refused() {
    let cache = Observations::new();
    let current = cache
        .publish_for_session(10, 100, Payload(vec![1, 2]), Some("theirs"), None)
        .unwrap()
        .0;
    let refused = cache
        .resolve(
            10,
            &serde_json::json!({
                "window_id": 100,
                "element_token": "1",
                "_session_id": "someone-else",
            }),
        )
        .expect_err("no read of mine, no row of mine");
    let text = crate::snapshot_test_support::text(&refused);
    assert!(text.contains("has not read"), "{text}");
    assert!(text.contains(&token_for(current, 1)), "{text}");
    assert_eq!(
        refused.structured_content.unwrap()["reason"],
        "unattributed_bare_row"
    );
}

/// The convenience still works where it is unambiguous: one read, still
/// current, for the caller that made it.
#[test]
fn a_bare_row_number_resolves_after_the_callers_only_read() {
    let cache = Observations::new();
    cache.publish(10, 100, Payload(vec![10, 20, 30]));
    assert!(matches!(
        cache
            .resolve(
                10,
                &serde_json::json!({ "window_id": 100, "element_token": "1" }),
            )
            .unwrap(),
        ResolvedElement::Element { element: 20, .. }
    ));
}

#[test]
fn out_of_range_row_explains_that_rows_belong_to_one_read() {
    let cache = Observations::new();
    let id = cache.publish(10, 20, Payload(vec![0; 44]));
    let refused = cache
        .resolve(
            10,
            &serde_json::json!({ "element_token": token_for(id, 48) }),
        )
        .unwrap_err();
    let text = crate::snapshot_test_support::text(&refused);
    assert!(
        text.contains("rows [0] to [43] only (44 element(s))"),
        "{text}"
    );
    assert!(text.contains("smaller max_elements"), "{text}");
    assert_eq!(
        refused.structured_content.unwrap()["refusal"]["code"],
        "invalid_element_token"
    );
}

#[test]
fn window_less_screenshot_context_requires_one_agreed_transform() {
    let cache = Observations::new();
    assert!(cache
        .screenshot_context(10, None, Some("client-a"))
        .is_err());
    cache.publish_for_session(10, 20, Payload(vec![]), Some("client-a"), Some(2.0));
    cache.publish_for_session(10, 21, Payload(vec![]), Some("client-a"), Some(2.0));
    assert_eq!(
        cache
            .screenshot_context(10, None, Some("client-a"))
            .unwrap()
            .scale,
        2.0
    );
    cache.publish_for_session(10, 22, Payload(vec![]), Some("client-a"), Some(3.0));
    assert!(cache
        .screenshot_context(10, None, Some("client-a"))
        .is_err());
}

#[test]
fn publication_reports_replaced_and_evicted_snapshots() {
    let cache = Observations::new();
    let (first, invalidated) = cache
        .publish_for_session(10, 0, Payload(vec![]), None, None)
        .unwrap();
    assert!(invalidated.is_empty());
    let (second, invalidated) = cache
        .publish_for_session(10, 0, Payload(vec![]), None, None)
        .unwrap();
    assert_eq!(invalidated, vec![first]);
    for window_id in 1..LRU_CAP_PER_PID as u64 {
        cache.publish(10, window_id, Payload(vec![]));
    }
    let (_, invalidated) = cache
        .publish_for_session(10, LRU_CAP_PER_PID as u64, Payload(vec![]), None, None)
        .unwrap();
    assert_eq!(invalidated, vec![second]);
}

#[test]
fn session_retirement_removes_only_snapshots_owned_by_that_session() {
    let cache = Observations::new();
    cache.publish_for_session(10, 20, Payload(vec![]), Some("ending"), Some(7.35));
    cache.publish_for_session(10, 21, Payload(vec![]), Some("survivor"), Some(2.0));
    assert_eq!(cache.retire_session_screenshots("ending"), 1);
    assert_eq!(scale(&cache, 20, "ending"), None);
    assert_eq!(scale(&cache, 21, "survivor"), Some(2.0));
}

#[test]
fn recreating_an_idle_reclaimed_implicit_session_keeps_its_old_tokens_stale() {
    use crate::session::{
        begin_session_dispatch, evict_idle_with_prefix, register_scoped_session_end_hook,
        SessionClientKind, SessionTransport,
    };
    let session = format!("snapshot-idle-implicit-{}", std::process::id());
    let cache = Arc::new(Observations::<Payload>::new());
    let retiring = cache.clone();
    let _hook = register_scoped_session_end_hook(move |ended| {
        retiring.retire_session_screenshots(ended);
    });
    let begin = || {
        begin_session_dispatch(
            &session,
            None,
            &session,
            true,
            SessionTransport::McpStdio,
            SessionClientKind::Mcp,
        )
    };
    let resolve = |token: &str| cache.resolve(10, &serde_json::json!({ "element_token": token }));

    let guard = begin().expect("first unnamed call starts the session");
    let (snapshot, _) = cache
        .publish_for_session(10, 20, Payload(vec![0, 1]), Some(&session), Some(1.0))
        .expect("live session publishes");
    let token = token_for(snapshot, 1);
    drop(guard);
    assert_eq!(
        evict_idle_with_prefix(std::time::Duration::ZERO, &session),
        std::slice::from_ref(&session)
    );

    let guard = begin().expect("next unnamed call recreates the session");
    assert!(resolve(&token).is_err());
    let (fresh, _) = cache
        .publish_for_session(10, 20, Payload(vec![0, 1]), Some(&session), Some(1.0))
        .expect("recreated session publishes again");
    assert!(matches!(
        resolve(&token_for(fresh, 1)).unwrap(),
        ResolvedElement::Element {
            window_id: 20,
            element: 1,
            ..
        }
    ));
    drop(guard);
    crate::session::end_session(&session);
    crate::session::revive_session(&session);
}

#[test]
fn capture_completing_after_session_end_is_not_published() {
    let cache = Observations::new();
    let session = format!("snapshot-late-capture-{}", uuid::Uuid::new_v4());
    assert!(crate::session::fire_session_end(&session));
    assert_eq!(
        cache.publish_for_session(10, 20, Payload(vec![]), Some(&session), Some(7.35)),
        None
    );
    for row_update in [rows(1), Rows::Keep, Rows::Retire] {
        let update = cache.record_read(10, 20, Some(&session), row_update, captured(7.35, SIZE));
        assert_eq!(update.id, None);
        assert!(!update.refreshed);
        assert!(!update.recorded);
        assert!(!update.frame_captured);
        assert!(update.invalidated.is_empty());
    }
    assert_eq!(scale(&cache, 20, &session), None);
}

struct DropCounter {
    owner: Weak<Observations<DropCounter>>,
    drops: Arc<AtomicUsize>,
}
impl SnapshotPayload for DropCounter {
    type Element = ();
    fn len(&self) -> usize {
        1
    }
    fn retain(&self, index: usize) -> Option<()> {
        (index == 0).then_some(())
    }
}
impl Drop for DropCounter {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.upgrade() {
            assert!(
                owner.inner.try_lock().is_ok(),
                "native cleanup ran under the storage lock"
            );
        }
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn session_retirement_drops_payload_outside_lock() {
    let cache = Arc::new(Observations::new());
    let drops = Arc::new(AtomicUsize::new(0));
    cache.publish_for_session(
        10,
        20,
        DropCounter {
            owner: Arc::downgrade(&cache),
            drops: drops.clone(),
        },
        Some("ending"),
        Some(2.0),
    );
    assert_eq!(cache.retire_session_screenshots("ending"), 1);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert_eq!(cache.state().current(10).count(), 0);
}

#[test]
fn replacement_remove_and_clear_run_drop_outside_lock() {
    let cache = Arc::new(Observations::new());
    let drops = Arc::new(AtomicUsize::new(0));
    let payload = || DropCounter {
        owner: Arc::downgrade(&cache),
        drops: drops.clone(),
    };
    cache.publish(1, 1, payload());
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    cache.publish(1, 1, payload());
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    retire(&cache, 1, 1, None);
    assert_eq!(drops.load(Ordering::SeqCst), 2);
    cache.publish(1, 1, payload());
    cache.clear();
    assert_eq!(drops.load(Ordering::SeqCst), 3);
}

#[test]
fn window_identity_preserves_high_bits_through_resolution_and_retirement() {
    let cache = Observations::new();
    let low = 7;
    let high = (1_u64 << 32) | low;
    let first = cache.publish(42, low, Payload(vec![10]));
    let second = cache.publish(42, high, Payload(vec![20]));
    let token = serde_json::json!({ "element_token": token_for(second, 0) });
    assert!(matches!(
        cache.resolve(42, &token).unwrap(),
        ResolvedElement::Element { window_id, element: 20, .. } if window_id == high
    ));
    retire(&cache, 42, high, None);
    assert!(cache.resolve(42, &token).is_err());
    assert!(matches!(
        cache
            .resolve(
                42,
                &serde_json::json!({ "element_token": token_for(first, 0) })
            )
            .unwrap(),
        ResolvedElement::Element { window_id: 7, .. }
    ));
}

#[test]
fn bindings_sharing_a_scope_keep_independent_payload_ownership() {
    crate::tool::with_runtime_scope("snapshot-binding-ownership".into(), || {
        let first = Arc::new(Observations::new());
        let second = Arc::new(Observations::new());
        register_runtime_store(&first);
        register_runtime_store(&second);
        let first_id = first.publish(42, 7, Payload(vec![10]));
        let second_id = second.publish(42, 7, Payload(vec![20]));
        assert!(second
            .resolve(
                42,
                &serde_json::json!({ "element_token": token_for(first_id, 0) })
            )
            .is_err());
        drop(first);
        let resolved = second
            .resolve(
                42,
                &serde_json::json!({ "element_token": token_for(second_id, 0) }),
            )
            .unwrap();
        assert!(matches!(
            resolved,
            ResolvedElement::Element { element: 20, .. }
        ));
        assert!(Arc::ptr_eq(
            &current_runtime_store::<Payload>().unwrap(),
            &second
        ));
        retire_runtime_scope("snapshot-binding-ownership");
    });
}

#[test]
fn recording_discovery_does_not_extend_payload_lifetime() {
    crate::tool::with_runtime_scope("snapshot-weak-discovery".into(), || {
        let cache = Arc::new(Observations::new());
        let drops = Arc::new(AtomicUsize::new(0));
        cache.publish(
            42,
            7,
            DropCounter {
                owner: Arc::downgrade(&cache),
                drops: drops.clone(),
            },
        );
        register_runtime_store(&cache);
        assert_eq!(Arc::strong_count(&cache), 1);
        drop(cache);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(current_runtime_store::<DropCounter>().is_none());
        {
            let caches = runtime_stores().lock().unwrap();
            assert!(!caches.contains_key("snapshot-weak-discovery"));
            if caches.is_empty() {
                assert_eq!(caches.capacity(), 0);
            }
        }
        assert_eq!(retire_runtime_scope("snapshot-weak-discovery"), 0);
    });
}

#[test]
fn revisions_only_grow_and_track_the_wall_clock() {
    let now_us = || {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        now.unwrap().as_micros() as u64
    };
    let before = now_us();
    let first = next_revision(0);
    assert!((before..=now_us()).contains(&first), "{before} vs {first}");
    assert!(next_revision(first) > first);
    let ahead = u64::MAX / 2;
    assert_eq!(next_revision(ahead), ahead + 1);
}
