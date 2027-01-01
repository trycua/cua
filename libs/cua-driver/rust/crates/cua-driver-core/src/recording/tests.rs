// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::state::*;
use super::turn::*;
use super::*;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

type Point = Option<(f64, f64)>;
type FindElement = dyn Fn(ElementAddress<'_>, bool) -> Option<(u64, Point)> + Send + Sync;

/// A platform made of closures; each test replaces the ones it needs. The
/// default one has nothing to show.
struct Platform {
    screenshot: Box<dyn Fn() -> Result<RgbaFrame, &'static str> + Send + Sync>,
    walk: Box<dyn Fn(StateCaptureBudget) -> Option<Vec<u8>> + Send + Sync>,
    element: Box<FindElement>,
    pixel_point: Box<dyn Fn(f64, f64) -> Point + Send + Sync>,
}

impl Default for Platform {
    fn default() -> Self {
        Self {
            screenshot: Box::new(|| Err(CAPTURE_FAILED)),
            walk: Box::new(|_| None),
            element: Box::new(|_, _| None),
            pixel_point: Box::new(|x, y| Some((x, y))),
        }
    }
}

impl EvidenceSource for Platform {
    fn screenshot(
        &self,
        _window_id: Option<u64>,
        _pid: Option<i64>,
    ) -> Result<RgbaFrame, &'static str> {
        (self.screenshot)()
    }

    fn app_state(
        &self,
        _window_id: Option<u64>,
        _pid: Option<i64>,
        budget: StateCaptureBudget,
    ) -> Option<Vec<u8>> {
        (self.walk)(budget)
    }

    fn element(
        &self,
        address: ElementAddress<'_>,
        capture_point: bool,
    ) -> Option<(u64, Option<(f64, f64)>)> {
        (self.element)(address, capture_point)
    }

    fn pixel_point(
        &self,
        _window_id: Option<u64>,
        _pid: Option<i64>,
        x: f64,
        y: f64,
    ) -> Option<(f64, f64)> {
        (self.pixel_point)(x, y)
    }
}

fn walker(
    walk: impl Fn(StateCaptureBudget) -> Option<Vec<u8>> + Send + Sync + 'static,
) -> Arc<dyn EvidenceSource> {
    Arc::new(Platform {
        walk: Box::new(walk),
        ..Platform::default()
    })
}

fn live_at(dir: &Path) -> Live {
    Live {
        owner: None,
        dir: dir.to_path_buf(),
        next_turn: 1,
        started_at_ms: now_ms(),
        video: None,
        cursor: None,
        redactions: Redactions::default(),
    }
}

#[tokio::test]
async fn shutdown_finalizes_a_recording_no_session_owns() {
    let wire = crate::wire::Wire::new();
    let dir = tempfile::tempdir().unwrap();
    wire.recording.inner.lock().unwrap().recorder = Recorder::Live(live_at(dir.path()));
    wire.recording.armed.store(true, Ordering::Release);
    wire.drain().await;
    assert!(!wire.recording.is_armed());
    assert!(!wire.recording.current_state().enabled);
    assert!(dir.path().join("session.json").is_file());
}

#[test]
fn pixel_mappers_follow_registry_lifetimes_and_concurrent_runtime_state() {
    use std::sync::atomic::AtomicU32;

    fn registry(ratio: &Arc<AtomicU32>) -> (crate::wire::Wire, tempfile::TempDir) {
        let registry = crate::wire::Wire::new();
        let output = tempfile::tempdir().unwrap();
        {
            let mut inner = registry.recording.inner.lock().unwrap();
            inner.recorder = Recorder::Live(live_at(output.path()));
        }
        let ratio = Arc::downgrade(ratio);
        registry.recording.observe_with(Arc::new(Platform {
            pixel_point: Box::new(move |x, y| {
                let ratio = f64::from(ratio.upgrade()?.load(Ordering::SeqCst));
                Some((x * ratio, y * ratio))
            }),
            ..Platform::default()
        }));
        (registry, output)
    }

    fn point(registry: &crate::wire::Wire) -> Option<(f64, f64)> {
        registry
            .recording
            .begin_private_turn(
                "click",
                &serde_json::json!({"pid": 1, "window_id": 2, "x": 3, "y": 4}),
                now_ms(),
                RecordingCaller::default(),
            )
            .unwrap()
            .click_point
    }

    let first_state = Arc::new(AtomicU32::new(2));
    let (first, first_output) = registry(&first_state);
    assert_eq!(point(&first), Some((6.0, 8.0)));
    drop(first);
    drop(first_state);
    drop(first_output);

    let replacement_state = Arc::new(AtomicU32::new(3));
    let other_state = Arc::new(AtomicU32::new(5));
    let (replacement, _replacement_output) = registry(&replacement_state);
    let (other, _other_output) = registry(&other_state);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            assert_eq!(point(&replacement), Some((9.0, 12.0)));
            replacement_state.store(7, Ordering::SeqCst);
            assert_eq!(point(&replacement), Some((21.0, 28.0)));
        });
        scope.spawn(|| {
            assert_eq!(point(&other), Some((15.0, 20.0)));
            other_state.store(11, Ordering::SeqCst);
            assert_eq!(point(&other), Some((33.0, 44.0)));
        });
    });
    drop(other);
    drop(other_state);
    assert_eq!(point(&replacement), Some((21.0, 28.0)));
}

fn semantic_click_fixture() -> Value {
    serde_json::json!({
        "tool": "click", "result_error": false,
        "arguments": {"pid": 1, "window_id": 2, "element_token": "s00000001:3"},
        "action_truth": {
            "effect": "unverifiable", "transport": "linux_at_spi_action",
            "route": "accessibility", "requested_delivery": "background",
            "actual_delivery": "background", "delivered_count": null,
            "attempts": [], "fallbacks": [], "escalation": null
        }
    })
}

fn solid_frame(byte: u8, width: u32, height: u32) -> RgbaFrame {
    RgbaFrame {
        width,
        height,
        format: Default::default(),
        pixels: vec![byte; (width * height * 4) as usize],
    }
}

fn dispatch_pending(root: &Path) -> PendingTurn {
    PendingTurn {
        source: None,
        generation: 0,
        turn_dir: root.to_path_buf(),
        tool_name: "click".into(),
        args: serde_json::json!({"pid": 901, "window_id": 902, "element_token": "s00000001:3"}),
        start_ms: 0,
        session_start_ms: 0,
        window_id: Some(902),
        pid: Some(901),
        click_point: Some((500.0, 500.0)),
        capture_visual_state: true,
        state_budget: Some(StateCaptureBudget::default()),
        predicted_refusal: None,
        before: TurnCapture {
            screenshot: Some(solid_frame(0, 3, 2).into_png().unwrap()),
            frame: Some(solid_frame(0, 3, 2)),
            state: StateCapture::captured(b"original state".to_vec()),
            ..TurnCapture::default()
        },
        dispatch_click: Some(Arc::new(DispatchClick::new(902, 901))),
        redactions: Redactions::default(),
    }
}

#[tokio::test]
async fn dispatch_capture_is_lazy_exact_private_and_cancel_safe() {
    let root = tempfile::tempdir().unwrap();
    let pending = dispatch_pending(root.path());
    let click = pending.dispatch_click().unwrap();
    let forbidden = || -> Option<(RgbaFrame, f64, f64)> { panic!("unexpected capture") };
    click.capture(903, 901, forbidden);
    click.capture(902, 903, forbidden);

    let session = RecordingSession::new();
    assert!(session
        .begin_turn("click", &pending.args, 0, RecordingCaller::default())
        .is_none());
    {
        let mut inner = session.inner.lock().unwrap();
        inner.recorder = Recorder::Live(live_at(root.path()));
    }
    let private = session
        .begin_private_turn("click", &pending.args, 0, RecordingCaller::default())
        .unwrap();
    assert!(private.dispatch_click().is_none());

    let mut cancelled = Box::pin(async {
        click.capture(902, 901, || None);
        std::future::pending::<()>().await;
    });
    assert!(matches!(
        std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(cancelled.as_mut(), cx))
        })
        .await,
        std::task::Poll::Pending
    ));
    drop(cancelled);
    click.capture(902, 901, forbidden);
    assert!(matches!(
        *click.capture.lock().unwrap(),
        DispatchClickCapture::Failed("capture_failed")
    ));
}

#[tokio::test]
async fn concurrent_dispatches_keep_their_own_images() {
    let root = tempfile::tempdir().unwrap();
    let first = dispatch_pending(root.path());
    let second = dispatch_pending(root.path());
    let capture = |pending: PendingTurn, byte: u8| async move {
        let click = pending.dispatch_click().unwrap();
        tokio::task::yield_now().await;
        click.capture(902, 901, || {
            Some((solid_frame(byte, 2, 2), f64::from(byte % 2), 1.0))
        });
        tokio::task::yield_now().await;
        let retained = click.capture.lock().unwrap();
        let DispatchClickCapture::Captured { frame, x, y } = &*retained else {
            panic!("expected a captured image");
        };
        assert_eq!(*frame, solid_frame(byte, 2, 2));
        assert_eq!((*x, *y), (f64::from(byte % 2), 1.0));
    };
    let (first, second) = tokio::join!(
        tokio::spawn(capture(first, 1)),
        tokio::spawn(capture(second, 2))
    );
    first.unwrap();
    second.unwrap();
}

#[tokio::test]
async fn stale_generation_discards_supplemental_capture() {
    let root = tempfile::tempdir().unwrap();
    let session = RecordingSession::new();
    {
        let mut inner = session.inner.lock().unwrap();
        inner.recorder = Recorder::Live(live_at(root.path()));
    }
    let pending = session
        .begin_turn(
            "click",
            &serde_json::json!({
                "pid":901, "window_id":902, "element_token": "s00000001:3",
            }),
            0,
            RecordingCaller::default(),
        )
        .unwrap();
    pending
        .dispatch_click()
        .unwrap()
        .capture(902, 901, || Some((solid_frame(255, 2, 2), 1.0, 1.0)));
    session.inner.lock().unwrap().generation += 1;
    session.finish_turn(pending, "discard old generation");
    assert!(!root.path().join("turn-00001/action.json").exists());
    assert!(!root.path().join("turn-00001/click_source.png").exists());
}

#[tokio::test]
async fn supplemental_click_preserves_before_and_rejects_invalid_capture() {
    for point in [
        Some((1.0, 0.5)),
        None,
        Some((-1.0, 0.0)),
        Some((2.0, 0.0)),
        Some((0.0, 2.0)),
        Some((f64::NAN, 0.0)),
        Some((0.0, f64::INFINITY)),
    ] {
        let root = tempfile::tempdir().unwrap();
        let pending = dispatch_pending(root.path());
        let original = pending.before.screenshot.clone().unwrap();
        let source = solid_frame(255, 2, 2);
        write_phase_artifacts(root.path(), "before", &pending.before).unwrap();
        let click = pending.dispatch_click().unwrap();
        click.capture(902, 901, || point.map(|(x, y)| (source.clone(), x, y)));
        click.capture(902, 901, || panic!("second attempt must be ignored"));
        write_turn(pending, TurnCapture::default(), "clicked", None, false).unwrap();
        let action: Value =
            serde_json::from_slice(&std::fs::read(root.path().join("action.json")).unwrap())
                .unwrap();
        let evidence: Value =
            serde_json::from_slice(&std::fs::read(root.path().join("evidence.json")).unwrap())
                .unwrap();
        assert_eq!(
            std::fs::read(root.path().join("before.png")).unwrap(),
            original
        );
        assert_eq!(
            std::fs::read(root.path().join("before_state.json")).unwrap(),
            b"original state"
        );
        assert_eq!(action["click_point_image"], "click_source.png");
        assert_eq!(evidence["click"]["source_image"], "click_source.png");
        if point == Some((1.0, 0.5)) {
            assert_eq!(action["click_point"], serde_json::json!({"x":1.0,"y":0.5}));
            assert_eq!(evidence["click_source"]["status"], "captured");
            assert_eq!(
                std::fs::read(root.path().join("click_source.png")).unwrap(),
                source.clone().into_png().unwrap()
            );
            assert_eq!(
                std::fs::read(root.path().join("click.png")).unwrap(),
                crate::image_utils::crosshair_png(source, 1.0, 0.5).unwrap(),
            );
        } else {
            assert!(action.get("click_point").is_none());
            assert_eq!(evidence["click_source"]["status"], "unavailable");
            assert_eq!(evidence["click"]["status"], "unavailable");
            assert!(!root.path().join("click_source.png").exists());
            assert!(!root.path().join("click.png").exists());
        }
    }
}

/// Pins each dispatch-click outcome to its exact files and evidence: an
/// unattempted capture keeps the pre-action point and image, a failed one
/// never falls back to them.
#[tokio::test]
async fn dispatch_click_outcomes_write_exact_evidence() {
    let source = solid_frame(255, 2, 2);
    type Outcome = Option<Option<(RgbaFrame, f64, f64)>>;
    let cases: [(&str, Outcome); 5] = [
        ("unattempted", None),
        ("captured", Some(Some((source.clone(), 1.0, 0.5)))),
        ("missing", Some(None)),
        (
            "invalid_frame",
            Some(Some((
                RgbaFrame {
                    format: Default::default(),
                    pixels: vec![0],
                    ..source.clone()
                },
                0.0,
                0.0,
            ))),
        ),
        ("out_of_bounds", Some(Some((source.clone(), 2.0, 0.0)))),
    ];
    for (name, outcome) in cases {
        let root = tempfile::tempdir().unwrap();
        let mut pending = dispatch_pending(root.path());
        pending.click_point = Some((1.0, 1.0));
        if let Some(outcome) = outcome {
            let click = pending.dispatch_click().unwrap();
            click.capture(902, 901, || outcome);
            click.capture(902, 901, || panic!("{name}: second attempt"));
        }
        write_turn(pending, TurnCapture::default(), "clicked", None, false).unwrap();
        let read = |file: &str| -> Value {
            serde_json::from_slice(&std::fs::read(root.path().join(file)).unwrap()).unwrap()
        };
        let (action, evidence) = (read("action.json"), read("evidence.json"));
        let mut files: Vec<String> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        files.sort();
        let observed = serde_json::json!({
            "click_point": action.get("click_point"),
            "click_point_image": action.get("click_point_image"),
            "click": evidence["click"],
            "click_source": evidence.get("click_source"),
            "files": files,
        });
        let unavailable = |classification: &str| {
            serde_json::json!({
                "click_point": null,
                "click_point_image": "click_source.png",
                "click": {
                    "status": "unavailable",
                    "classification": "capture_failed",
                    "source_image": "click_source.png",
                },
                "click_source": {"status": "unavailable", "classification": classification},
                "files": ["action.json", "evidence.json"],
            })
        };
        let expected = match name {
            "unattempted" => serde_json::json!({
                "click_point": {"x": 1.0, "y": 1.0},
                "click_point_image": null,
                "click": {"status": "captured", "source_image": "before.png"},
                "click_source": null,
                "files": ["action.json", "click.png", "evidence.json"],
            }),
            "captured" => serde_json::json!({
                "click_point": {"x": 1.0, "y": 0.5},
                "click_point_image": "click_source.png",
                "click": {"status": "captured", "source_image": "click_source.png"},
                "click_source": {"status": "captured", "source_image": "click_source.png"},
                "files": ["action.json", "click.png", "click_source.png", "evidence.json"],
            }),
            "missing" => unavailable("capture_failed"),
            _ => unavailable("invalid_capture"),
        };
        assert_eq!(observed, expected, "{name}");
    }
}

#[test]
fn windows_semantic_exception_requires_matching_uia_attempt() {
    let mut action = semantic_click_fixture();
    action["action_truth"]["transport"] = serde_json::json!("windows_uia_invoke");
    action["action_truth"]["attempts"] =
        serde_json::json!([{"transport":"windows_uia_invoke","delivery":"background"}]);
    assert!(semantic_action_without_point(&action));
    for transport in ["windows_send_input", "linux_at_spi_action", "unknown"] {
        let mut rejected = action.clone();
        rejected["action_truth"]["attempts"][0]["transport"] = serde_json::json!(transport);
        assert!(!semantic_action_without_point(&rejected));
    }
    action["click_point_image"] = serde_json::json!("click_source.png");
    assert!(!semantic_action_without_point(&action));
    action.as_object_mut().unwrap().remove("click_point_image");
    action["action_truth"]["transport"] = serde_json::json!("windows_send_input");
    action["action_truth"]["attempts"][0]["transport"] = serde_json::json!("windows_send_input");
    assert!(!semantic_action_without_point(&action));
}

#[test]
fn semantic_click_without_point_requires_exact_action_truth() {
    for transport in [
        "macos_ax_action",
        "linux_at_spi_action",
        "windows_uia_invoke",
        "windows_uia_toggle",
        "windows_uia_selection",
        "windows_uia_expand_collapse",
    ] {
        let mut original = semantic_click_fixture();
        original["action_truth"]["transport"] = serde_json::json!(transport);
        assert!(semantic_action_without_point(&original));
        let mut token = original.clone();
        token["action_truth"]["requested_delivery"] = serde_json::json!("foreground");
        token["action_truth"]["actual_delivery"] = serde_json::json!("foreground");
        token["action_truth"]["effect"] = serde_json::json!("confirmed");
        assert!(semantic_action_without_point(&token));
        for (pointer, replacements) in [
            ("/result_error", serde_json::json!([true, null])),
            ("/tool", serde_json::json!(["double_click", "right_click"])),
            ("/action_truth", serde_json::json!([null])),
            (
                "/action_truth/effect",
                serde_json::json!(["unknown", "partial", "suspected_noop", "refused"]),
            ),
            (
                "/action_truth/transport",
                serde_json::json!(["linux_x11_event", "unknown"]),
            ),
            (
                "/action_truth/route",
                serde_json::json!(["unknown", "synthetic_events"]),
            ),
            (
                "/action_truth/actual_delivery",
                serde_json::json!(["unknown", null]),
            ),
            (
                "/action_truth/requested_delivery",
                serde_json::json!(["foreground"]),
            ),
            ("/action_truth/delivered_count", serde_json::json!([0, 2])),
            (
                "/action_truth/escalation",
                serde_json::json!([{"kind":"retry_with_pixel_target"}]),
            ),
            ("/action_truth/fallbacks", serde_json::json!([[{}]])),
            (
                "/action_truth/attempts",
                serde_json::json!([[{}], [{}, {}]]),
            ),
            ("/arguments/element_token", serde_json::json!([null, ""])),
        ] {
            for replacement in replacements.as_array().unwrap() {
                let mut action = original.clone();
                *action.pointer_mut(pointer).unwrap() = replacement.clone();
                assert!(
                    !semantic_action_without_point(&action),
                    "{pointer}: {action}"
                );
            }
        }
        for (key, value) in [
            ("x", serde_json::json!(10)),
            ("y", serde_json::json!(20)),
            ("raw", serde_json::json!(true)),
            ("button", serde_json::json!("right")),
            ("count", serde_json::json!(2)),
            ("click_count", serde_json::json!(2)),
            ("modifier", serde_json::json!(["shift"])),
            ("modifiers", serde_json::json!(["ctrl"])),
        ] {
            let mut action = original.clone();
            action["arguments"][key] = value;
            assert!(!semantic_action_without_point(&action), "{key}");
        }
        let mut point = original.clone();
        point["click_point"] = serde_json::json!({"x":10,"y":20});
        assert!(!semantic_action_without_point(&point));
        for key in [
            "actual_delivery",
            "requested_delivery",
            "attempts",
            "fallbacks",
            "escalation",
            "delivered_count",
            "transport",
            "route",
            "effect",
        ] {
            let mut action = original.clone();
            action["action_truth"].as_object_mut().unwrap().remove(key);
            assert!(!semantic_action_without_point(&action), "missing {key}");
        }
    }
}

#[test]
fn semantic_turn_records_truth_without_inventing_a_marker() {
    use crate::action_record::{
        ActionEffect, ActionExecutionRecord, ActionTransport, ActualDelivery, RequestedDelivery,
    };
    for (actual, is_error, point, expected) in [
        (
            ActualDelivery::Background,
            false,
            None,
            "semantic_action_without_point",
        ),
        (
            ActualDelivery::Foreground,
            false,
            None,
            "semantic_action_without_point",
        ),
        (ActualDelivery::Unknown, true, None, "capture_failed"),
        (
            ActualDelivery::Background,
            false,
            Some((10.0, 20.0)),
            "capture_failed",
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let requested = if actual == ActualDelivery::Foreground {
            RequestedDelivery::Foreground
        } else {
            RequestedDelivery::Background
        };
        let record = ActionExecutionRecord::builder(
            ActionEffect::Unverifiable,
            ActionTransport::LinuxAtSpiAction,
            requested,
        )
        .actual_delivery(actual)
        .build()
        .unwrap();
        let pending = PendingTurn {
            source: None,
            generation: 0,
            turn_dir: root.path().to_path_buf(),
            tool_name: "click".into(),
            args: serde_json::json!({"pid":1,"element_token": "s00000001:3"}),
            start_ms: 0,
            session_start_ms: 0,
            window_id: None,
            pid: Some(1),
            click_point: point,
            capture_visual_state: false,
            state_budget: Some(StateCaptureBudget::default()),
            predicted_refusal: None,
            before: TurnCapture::default(),
            dispatch_click: None,
            redactions: Redactions::default(),
        };
        let after = capture_after(&pending, Some(&record), is_error);
        write_turn(pending, after, "AT-SPI outcome", Some(&record), is_error).unwrap();
        let action: Value =
            serde_json::from_slice(&std::fs::read(root.path().join("action.json")).unwrap())
                .unwrap();
        let manifest: Value =
            serde_json::from_slice(&std::fs::read(root.path().join("evidence.json")).unwrap())
                .unwrap();
        assert_eq!(action["action_truth"], record.debug_json());
        assert_eq!(manifest["click"]["classification"], expected);
        assert_eq!(
            manifest["click"]["status"],
            if expected == "capture_failed" {
                "unavailable"
            } else {
                "not_applicable"
            }
        );
        assert!(!root.path().join("click.png").exists());
    }
}

#[test]
fn offscreen_semantic_points_are_absent_but_pixel_clicks_still_need_markers() {
    use crate::action_record::{
        ActionEffect, ActionExecutionRecord, ActionTransport, ActualDelivery, RequestedDelivery,
    };
    let png = crate::image_utils::encode_rgba_to_png(&[0; 16], 2, 2).unwrap();
    for point in [
        (f64::NAN, 0.0),
        (f64::INFINITY, 0.0),
        (-1.0, 0.0),
        (2.0, 0.0),
        (0.0, 2.0),
        (i32::MIN as f64, i32::MAX as f64),
    ] {
        for pixel in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let record = ActionExecutionRecord::builder(
                ActionEffect::Unverifiable,
                ActionTransport::LinuxAtSpiAction,
                RequestedDelivery::Background,
            )
            .actual_delivery(ActualDelivery::Background)
            .build()
            .unwrap();
            let args = if pixel {
                serde_json::json!({"pid":1,"x":point.0,"y":point.1})
            } else {
                serde_json::json!({"pid":1,"element_token": "s00000001:3"})
            };
            write_turn(
                PendingTurn {
                    source: None,
                    generation: 0,
                    turn_dir: root.path().to_path_buf(),
                    tool_name: "click".into(),
                    args,
                    start_ms: 0,
                    session_start_ms: 0,
                    window_id: None,
                    pid: Some(1),
                    click_point: Some(point),
                    capture_visual_state: false,
                    state_budget: Some(StateCaptureBudget::default()),
                    predicted_refusal: None,
                    before: TurnCapture {
                        screenshot: Some(png.clone()),
                        frame: Some(solid_frame(0, 2, 2)),
                        ..Default::default()
                    },
                    dispatch_click: None,
                    redactions: Redactions::default(),
                },
                TurnCapture::privacy_suppressed(),
                "AT-SPI outcome",
                Some(&record),
                false,
            )
            .unwrap();
            let action: Value =
                serde_json::from_slice(&std::fs::read(root.path().join("action.json")).unwrap())
                    .unwrap();
            let manifest: Value =
                serde_json::from_slice(&std::fs::read(root.path().join("evidence.json")).unwrap())
                    .unwrap();
            assert!(action.get("click_point").is_none());
            assert_eq!(
                manifest["click"]["classification"],
                if pixel {
                    "capture_failed"
                } else {
                    "semantic_action_without_point"
                }
            );
            assert!(!root.path().join("click.png").exists());
        }
    }
}

struct FailingVideo;

impl VideoBackend for FailingVideo {
    fn stop(self: Box<Self>) -> anyhow::Result<VideoMetadata> {
        anyhow::bail!("recorder did not finalize")
    }
}

#[test]
fn turn_capture_brackets_action_and_preserves_post_action_aliases() {
    fn frame(byte: u8) -> Vec<u8> {
        crate::image_utils::encode_rgba_to_png(&[byte; 100 * 10 * 4], 100, 10).unwrap()
    }
    let screenshots = AtomicUsize::new(0);
    let states = AtomicUsize::new(0);
    let cache = crate::snapshot_test_support::cache();
    let elements = cache.clone();
    let platform = Platform {
        // The first capture is the first turn's before image.
        screenshot: Box::new(move || {
            Ok(solid_frame(
                u8::from(screenshots.fetch_add(1, Ordering::SeqCst) != 0),
                100,
                10,
            ))
        }),
        walk: Box::new(move |_| {
            let phase = states.fetch_add(1, Ordering::SeqCst);
            Some(format!(r#"{{"phase":{phase}}}"#).into_bytes())
        }),
        element: Box::new(move |address, capture_point| {
            let pid = address.pid;
            recorded_element(&elements, address, capture_point, |window, index, _| {
                Some((window as f64 + index as f64, pid as f64))
            })
        }),
        ..Platform::default()
    };

    let output_dir = std::env::temp_dir().join(format!(
        "cua-recording-turn-evidence-{}-{}",
        std::process::id(),
        now_ms()
    ));
    let session = RecordingSession::new();
    session.observe_with(Arc::new(platform));
    {
        let mut inner = session.inner.lock().expect("recording lock");
        inner.recorder = Recorder::Live(live_at(&output_dir));
    }
    let pending = session
        .begin_turn(
            "click",
            &serde_json::json!({"pid": 1, "window_id": 2, "x": 3, "y": 4}),
            now_ms(),
            RecordingCaller::default(),
        )
        .expect("recording should reserve a turn");
    let turn = output_dir.join("turn-00001");
    assert_eq!(std::fs::read(turn.join("before.png")).unwrap(), frame(0));
    assert!(!turn.join("after.png").exists());

    let action_record = crate::action_record::ActionExecutionRecord::builder(
        crate::action_record::ActionEffect::Unverifiable,
        crate::action_record::ActionTransport::MacosCgEventPid,
        crate::action_record::RequestedDelivery::Background,
    )
    .actual_delivery(crate::action_record::ActualDelivery::Background)
    .build()
    .expect("valid action record");
    session.finish_turn_with_outcome(pending, "clicked", Some(&action_record), false);
    assert_eq!(std::fs::read(turn.join("after.png")).unwrap(), frame(1));
    assert_eq!(
        std::fs::read(turn.join("screenshot.png")).unwrap(),
        std::fs::read(turn.join("after.png")).unwrap()
    );
    assert_eq!(
        std::fs::read(turn.join("app_state.json")).unwrap(),
        std::fs::read(turn.join("after_state.json")).unwrap()
    );
    assert_eq!(
        std::fs::read(turn.join("click.png")).unwrap(),
        crate::image_utils::crosshair_png(solid_frame(0, 100, 10), 3., 4.).unwrap()
    );
    let action: Value = serde_json::from_slice(
        &std::fs::read(turn.join("action.json")).expect("read action truth"),
    )
    .expect("parse action truth");
    assert_eq!(action["action_truth"]["effect"], "unverifiable");
    assert_eq!(action["action_truth"]["route"], "synthetic_events");
    assert_eq!(action["action_truth"]["requested_delivery"], "background");

    let snapshot_id = cache.publish(1, 77, crate::snapshot_test_support::Payload(vec![0]));
    let token = crate::element_token::token_for(snapshot_id, 0);
    let pending = session
        .begin_turn(
            "click",
            &serde_json::json!({"pid": 1, "element_token": token}),
            now_ms(),
            RecordingCaller::default(),
        )
        .expect("token-only click should reserve a targeted turn");
    session.finish_turn(pending, "token click");
    let token_turn = output_dir.join("turn-00002");
    let token_action: Value = serde_json::from_slice(
        &std::fs::read(token_turn.join("action.json")).expect("read token action"),
    )
    .expect("parse token action");
    assert_eq!(token_action["click_point"]["x"], 77.0);
    assert_eq!(token_action["click_point"]["y"], 1.0);
    assert!(token_turn.join("click.png").exists());

    let stale_snapshot = cache.publish(1, 88, crate::snapshot_test_support::Payload(vec![0]));
    let stale_token = crate::element_token::token_for(stale_snapshot, 0);
    let _newer_snapshot = cache.publish(1, 88, crate::snapshot_test_support::Payload(vec![0]));
    let pending = session
        .begin_turn(
            "click",
            &serde_json::json!({"pid": 1, "element_token": stale_token}),
            now_ms(),
            RecordingCaller::default(),
        )
        .expect("stale-token refusal should reserve an evidence turn");
    session.finish_turn_with_outcome(pending, "stale token", None, true);
    let refused_turn = output_dir.join("turn-00003");
    let refused_action: Value = serde_json::from_slice(
        &std::fs::read(refused_turn.join("action.json")).expect("read refused action"),
    )
    .expect("parse refused action");
    assert_eq!(refused_action["result_error"], true);
    assert!(refused_action.get("click_point").is_none());
    assert!(!refused_turn.join("click.png").exists());
    let refused_manifest: Value = serde_json::from_slice(
        &std::fs::read(refused_turn.join("evidence.json")).expect("read refused evidence"),
    )
    .expect("parse refused evidence");
    assert_eq!(refused_manifest["click"]["status"], "not_applicable");
    assert_eq!(
        refused_manifest["click"]["classification"],
        "action_refused_before_target_resolution"
    );

    let pending = session
        .begin_turn(
            "click",
            &serde_json::json!({"pid": 1, "window_id": 2, "x": 3, "y": 4}),
            now_ms(),
            RecordingCaller::default(),
        )
        .expect("resolved refusal should reserve an evidence turn");
    // Derive the record from the real shared missing screenshot refusal so the
    // recorder is proven to treat it as refused-before-dispatch (no
    // click marker), not as an unverifiable delivered click.
    let refused = cache
        .screenshot_context(1, Some(2), None)
        .expect_err("no screenshot context was published");
    let screenshot_refusal = crate::protocol::ToolResult::from(refused)
        .structured_content
        .expect("screenshot refusal is structured");
    let refusal_record = crate::action_record::ActionExecutionRecord::from_legacy(
        "click",
        &serde_json::json!({"pid": 1, "window_id": 2, "x": 3, "y": 4}),
        &screenshot_refusal,
    )
    .expect("click refusal normalizes to an action record");
    assert_eq!(
        refusal_record.effect,
        crate::action_record::ActionEffect::Refused
    );
    session.finish_turn_with_outcome(
        pending,
        "refused before dispatch",
        Some(&refusal_record),
        true,
    );
    let resolved_refusal_turn = output_dir.join("turn-00004");
    let resolved_refusal_action: Value = serde_json::from_slice(
        &std::fs::read(resolved_refusal_turn.join("action.json"))
            .expect("read resolved refusal action"),
    )
    .expect("parse resolved refusal action");
    assert_eq!(resolved_refusal_action["click_point"]["x"], 3.0);
    assert_eq!(resolved_refusal_action["action_truth"]["effect"], "refused");
    assert!(!resolved_refusal_turn.join("click.png").exists());
    let resolved_refusal_manifest: Value = serde_json::from_slice(
        &std::fs::read(resolved_refusal_turn.join("evidence.json"))
            .expect("read resolved refusal evidence"),
    )
    .expect("parse resolved refusal evidence");
    assert_eq!(
        resolved_refusal_manifest["click"]["status"],
        "not_applicable"
    );
    assert_eq!(
        resolved_refusal_manifest["click"]["classification"],
        "action_refused_before_dispatch"
    );
    // A refusal before dispatch cannot change the application, so the
    // expensive after-state walk is skipped and classified, while the
    // cheap after screenshot keeps the visual trajectory continuous.
    assert_eq!(
        resolved_refusal_manifest["after"]["state"],
        serde_json::json!({
            "status": "not_applicable",
            "classification": STATE_SKIPPED_REFUSED,
        })
    );
    assert_eq!(
        resolved_refusal_manifest["before"]["state"]["status"],
        "captured"
    );
    assert!(!resolved_refusal_turn.join("after_state.json").exists());
    assert!(!resolved_refusal_turn.join("app_state.json").exists());
    assert!(resolved_refusal_turn.join("after.png").exists());

    let files = [
        "action.json",
        "app_state.json",
        "screenshot.png",
        "click.png",
        "before_state.json",
        "before.png",
        "after_state.json",
        "after.png",
        "evidence.json",
    ];
    for directory in [&turn, &token_turn] {
        for file in files {
            std::fs::remove_file(directory.join(file)).expect("remove turn fixture file");
        }
        std::fs::remove_dir(directory).expect("remove turn fixture directory");
    }
    for file in files
        .iter()
        .copied()
        .filter(|file| !matches!(*file, "click.png" | "after_state.json" | "app_state.json"))
    {
        std::fs::remove_file(resolved_refusal_turn.join(file))
            .expect("remove resolved refusal fixture file");
    }
    std::fs::remove_dir(&resolved_refusal_turn).expect("remove resolved refusal directory");
    for directory in [&refused_turn] {
        for file in files.iter().copied().filter(|file| *file != "click.png") {
            std::fs::remove_file(directory.join(file)).expect("remove refused turn fixture file");
        }
        std::fs::remove_dir(directory).expect("remove refused turn fixture directory");
    }
    std::fs::remove_dir(&output_dir).expect("remove recording fixture directory");
}

#[test]
fn stale_recording_generation_cannot_finalize_a_reserved_turn() {
    let output_dir = std::env::temp_dir().join(format!(
        "cua-recording-generation-{}-{}",
        std::process::id(),
        now_ms()
    ));
    let session = RecordingSession::new();
    {
        let mut inner = session.inner.lock().expect("recording lock");
        inner.generation = 1;
        inner.recorder = Recorder::Live(live_at(&output_dir));
    }
    let pending = session
        .begin_turn(
            "click",
            &serde_json::json!({"x": 1, "y": 2}),
            now_ms(),
            RecordingCaller::default(),
        )
        .expect("reserve first generation turn");
    session.inner.lock().unwrap().generation = 2;
    session.finish_turn(pending, "must be discarded");

    let turn = output_dir.join("turn-00001");
    assert!(!turn.join("action.json").exists());
    for entry in std::fs::read_dir(&turn).expect("read partial turn") {
        std::fs::remove_file(entry.expect("turn entry").path()).expect("remove partial file");
    }
    std::fs::remove_dir(&turn).expect("remove partial turn");
    std::fs::remove_dir(&output_dir).expect("remove recording directory");
}

#[test]
fn state_status_reports_partial_walks_and_classified_skips() {
    let partial = StateCapture::captured(
        serde_json::to_vec(&serde_json::json!({
            "tree_markdown": "- AXWindow",
            "truncated": true,
            "truncation_reason": "timeout",
            "nodes_visited": 3,
            "nodes_pending": 9,
            "walk_elapsed_ms": 1004,
            "timeout_ms": 1000,
        }))
        .unwrap(),
    );
    assert_eq!(
        state_status(&partial, true),
        serde_json::json!({
            "status": "captured",
            "truncated": true,
            "truncation_reason": "timeout",
            "nodes_visited": 3,
            "nodes_pending": 9,
            "walk_elapsed_ms": 1004,
            "timeout_ms": 1000,
        })
    );
    // Payloads without walk fields (older hooks) keep the plain status.
    assert_eq!(
        state_status(&StateCapture::captured(b"{}".to_vec()), true),
        serde_json::json!({"status": "captured"})
    );
    assert_eq!(
        state_status(&StateCapture::skipped(STATE_SKIPPED_REFUSED), true),
        serde_json::json!({
            "status": "not_applicable",
            "classification": "action_refused_before_dispatch",
        })
    );
    assert_eq!(
        state_status(&StateCapture::unavailable("state_capture_timeout"), true),
        serde_json::json!({
            "status": "unavailable",
            "classification": "state_capture_timeout",
        })
    );
    // Without a target pid nothing was expected, whatever the plan said.
    assert_eq!(
        state_status(&StateCapture::skipped(STATE_SKIPPED_REFUSED), false),
        serde_json::json!({"status": "not_applicable", "classification": "no_target_pid"})
    );
}

#[test]
fn state_hook_backstop_releases_a_hung_provider_and_recovers() {
    // A distinct pid keeps this test's abandoned-walk accounting apart
    // from other tests sharing the process-global table.
    const PID: i64 = 990_001;
    let (release, gate) = std::sync::mpsc::channel::<()>();
    let gate = Mutex::new(gate);
    let hung = walker(move |_| {
        let _ = gate.lock().unwrap().recv();
        Some(b"{}".to_vec())
    });
    let budget = StateCaptureBudget { timeout_ms: 50 };
    let started = Instant::now();
    let timed_out = run_state_hook(hung.clone(), None, Some(PID), budget);
    assert!(started.elapsed() < budget.backstop() + Duration::from_millis(500));
    assert_eq!(timed_out.classification, Some("state_capture_timeout"));
    assert!(timed_out.bytes.is_none());

    let calls = Arc::new(AtomicUsize::new(0));
    let counting_calls = calls.clone();
    let fast = walker(move |budget| {
        counting_calls.fetch_add(1, Ordering::SeqCst);
        Some(format!(r#"{{"timeout_ms":{}}}"#, budget.timeout_ms).into_bytes())
    });
    let busy = run_state_hook(fast.clone(), None, Some(PID), budget);
    assert_eq!(busy.classification, Some("state_capture_busy"));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "no second walk of a hung app"
    );
    // Another application is not blocked by the hung one.
    let other = run_state_hook(fast.clone(), None, Some(PID + 1), budget);
    assert!(other.bytes.is_some());

    release.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while state_capture_workers().contains_key(&PID) {
        assert!(Instant::now() < deadline, "abandoned walk never released");
        std::thread::sleep(Duration::from_millis(10));
    }
    let recovered = run_state_hook(fast, None, Some(PID), budget);
    assert_eq!(
        recovered.walk.unwrap()["timeout_ms"],
        serde_json::json!(50),
        "the hook receives the configured budget"
    );
}

#[test]
fn state_capture_retries_a_transient_empty_walk_and_records_it() {
    const PID: i64 = 990_201;
    let calls = Arc::new(AtomicUsize::new(0));
    let counting = calls.clone();
    // First walk: get_children timed out, nothing came back. Second: ok.
    let flaky = walker(move |budget| {
        if counting.fetch_add(1, Ordering::SeqCst) == 0 {
            assert_eq!(budget.timeout_ms, 100);
            None
        } else {
            assert_eq!(budget.timeout_ms, 200, "the retry gets a longer budget");
            Some(br#"{"timeout_ms":200}"#.to_vec())
        }
    });
    let capture = capture_state_with_retry(
        &flaky,
        None,
        Some(PID),
        StateCaptureBudget { timeout_ms: 100 },
        Duration::from_millis(1),
    );
    assert!(capture.bytes.is_some());
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let status = state_status(&capture, true);
    assert_eq!(status["status"], "captured");
    assert_eq!(status["attempts"], 2);
    assert_eq!(
        status["retried_after"],
        serde_json::json!(["capture_failed"])
    );
}

#[test]
fn state_capture_gives_up_after_bounded_attempts() {
    const PID: i64 = 990_202;
    let calls = Arc::new(AtomicUsize::new(0));
    let counting = calls.clone();
    let dead = walker(move |_| {
        counting.fetch_add(1, Ordering::SeqCst);
        None
    });
    let capture = capture_state_with_retry(
        &dead,
        None,
        Some(PID),
        StateCaptureBudget { timeout_ms: 100 },
        Duration::from_millis(1),
    );
    assert!(capture.bytes.is_none());
    assert_eq!(
        calls.load(Ordering::SeqCst),
        STATE_CAPTURE_MAX_ATTEMPTS as usize
    );
    let status = state_status(&capture, true);
    assert_eq!(status["status"], "unavailable");
    assert_eq!(status["classification"], "capture_failed");
    assert_eq!(status["attempts"], STATE_CAPTURE_MAX_ATTEMPTS);
}

#[test]
fn state_capture_does_not_retry_a_first_try_success() {
    let ok = walker(|_| Some(b"{}".to_vec()));
    let capture = capture_state_with_retry(
        &ok,
        None,
        Some(990_203),
        StateCaptureBudget::default(),
        Duration::from_millis(1),
    );
    let status = state_status(&capture, true);
    assert!(status.get("attempts").is_none());
}

/// Every way a phase's capture can end publishes the same `attempts` and
/// `retried_after` pair: both absent without a retry, otherwise one reason
/// per retry in order and one more attempt than reasons.
#[test]
fn state_capture_retry_evidence_matches_the_retry_history() {
    #[derive(Clone, Copy)]
    enum Walk {
        Tree,
        Empty,
        Hang,
        /// Empty, and another walk for the pid starts before the retry.
        EmptyThenBusy(i64),
    }
    fn run(pid: i64, walks: &'static [Walk]) -> (Value, usize) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counting = calls.clone();
        let hook = walker(move |_| {
            match walks[counting.fetch_add(1, Ordering::SeqCst)] {
                Walk::Tree => Some(b"{}".to_vec()),
                Walk::Empty => None,
                Walk::Hang => {
                    std::thread::sleep(Duration::from_millis(1_500));
                    None
                }
                Walk::EmptyThenBusy(pid) => {
                    // Claim the pid once this walk's slot is released.
                    std::thread::spawn(move || loop {
                        let mut workers = state_capture_workers();
                        if let std::collections::btree_map::Entry::Vacant(slot) = workers.entry(pid)
                        {
                            slot.insert(Worker::Running);
                            return;
                        }
                        drop(workers);
                        std::thread::sleep(Duration::from_millis(1));
                    });
                    None
                }
            }
        });
        let capture = capture_state_with_retry(
            &hook,
            None,
            Some(pid),
            StateCaptureBudget { timeout_ms: 100 },
            Duration::from_millis(200),
        );
        (state_status(&capture, true), calls.load(Ordering::SeqCst))
    }
    let captured = serde_json::json!({"status": "captured"});
    let unavailable = |classification: &str| serde_json::json!({"status": "unavailable", "classification": classification});
    let retried = |mut status: Value, reasons: &[&str]| {
        let object = status.as_object_mut().unwrap();
        object.insert("attempts".into(), serde_json::json!(reasons.len() + 1));
        object.insert("retried_after".into(), serde_json::json!(reasons));
        status
    };

    // No walk ran: a deliberate skip, or no hook installed.
    assert_eq!(
        state_status(&StateCapture::skipped(STATE_SKIPPED_DISABLED), true),
        serde_json::json!({"status": "not_applicable", "classification": STATE_SKIPPED_DISABLED})
    );
    assert_eq!(
        state_status(&StateCapture::default(), true),
        unavailable("capture_failed")
    );

    const PID: i64 = 990_301;
    state_capture_workers().insert(PID, Worker::Running);
    let immediate_busy = run(PID, &[]);
    state_capture_workers().remove(&PID);
    assert_eq!(immediate_busy, (unavailable("state_capture_busy"), 0));

    for (pid, walks, expected) in [
        (PID + 1, &[Walk::Tree][..], (captured.clone(), 1)),
        (
            PID + 2,
            &[Walk::Empty, Walk::Tree],
            (retried(captured.clone(), &["capture_failed"]), 2),
        ),
        (
            PID + 3,
            &[Walk::Empty, Walk::Empty, Walk::Tree],
            (
                retried(captured.clone(), &["capture_failed", "capture_failed"]),
                3,
            ),
        ),
        (
            PID + 5,
            &[Walk::Empty, Walk::Empty, Walk::Empty],
            (
                retried(
                    unavailable("capture_failed"),
                    &["capture_failed", "capture_failed"],
                ),
                3,
            ),
        ),
        (
            PID + 6,
            &[Walk::Hang],
            (unavailable("state_capture_timeout"), 1),
        ),
        (
            PID + 7,
            &[Walk::Empty, Walk::Hang],
            (
                retried(unavailable("state_capture_timeout"), &["capture_failed"]),
                2,
            ),
        ),
        (
            PID + 8,
            &[Walk::EmptyThenBusy(PID + 8)],
            (
                retried(unavailable("state_capture_busy"), &["capture_failed"]),
                1,
            ),
        ),
    ] {
        assert_eq!(run(pid, walks), expected, "pid {pid}");
    }
    state_capture_workers().remove(&(PID + 8));
}

#[test]
fn state_hook_admits_one_running_walk_per_pid() {
    const PID: i64 = 990_101;
    let (entered_tx, entered) = std::sync::mpsc::channel::<()>();
    let (release, gate) = std::sync::mpsc::channel::<()>();
    let entered_tx = Mutex::new(entered_tx);
    let gate = Mutex::new(gate);
    let slow = walker(move |_| {
        let _ = entered_tx.lock().unwrap().send(());
        let _ = gate.lock().unwrap().recv();
        Some(b"{}".to_vec())
    });
    let budget = StateCaptureBudget { timeout_ms: 10_000 };
    let first = std::thread::spawn(move || run_state_hook(slow, None, Some(PID), budget));
    entered.recv().unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let counting_calls = calls.clone();
    let fast = walker(move |_| {
        counting_calls.fetch_add(1, Ordering::SeqCst);
        Some(b"{}".to_vec())
    });
    let second = run_state_hook(fast.clone(), None, Some(PID), budget);
    assert_eq!(second.classification, Some("state_capture_busy"));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "one walk per app at a time"
    );

    release.send(()).unwrap();
    assert!(first.join().unwrap().bytes.is_some());
    let after = run_state_hook(fast, None, Some(PID), budget);
    assert!(after.bytes.is_some(), "a finished walk frees its pid");
}

#[test]
fn refusals_without_a_tool_result_keep_their_reason() {
    use crate::driver::Refusal;
    let session = RecordingSession::new();
    for (refusal, reason) in [
        (Refusal::Denied("capture denied".into()), "capture denied"),
        (
            Refusal::SessionEnded,
            "session_ended: the session has ended",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        session.inner.lock().unwrap().recorder = Recorder::Live(live_at(dir.path()));
        session.finish_call(dispatch_pending(dir.path()), &Err(refusal));
        let action: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("action.json")).unwrap())
                .unwrap();
        assert_eq!(action["result_summary"], reason);
        assert_eq!(action["result_error"], true);
        assert!(action.get("action_truth").is_none());
    }
}

#[test]
fn a_custom_delivery_matches_the_wire_even_without_native_finalization() {
    use crate::{
        action_record::{ActionEffect, ActionTransport, ActualDelivery, RequestedDelivery},
        driver::Outcome,
        os::{DeliveryOutcome, Did, Place},
    };
    let recorder = RecordingSession::new();
    let dir = tempfile::tempdir().unwrap();
    recorder.inner.lock().unwrap().recorder = Recorder::Live(live_at(dir.path()));
    let mut turn = dispatch_pending(dir.path());
    turn.click_point = None;
    let sent = DeliveryOutcome::sent(
        ActionTransport::LinuxAtSpiAction,
        ActualDelivery::Foreground,
    )
    .effect(ActionEffect::Confirmed);
    let outcome = Outcome::Delivered(
        Did::Click {
            button: "left".into(),
            count: 1,
            modifiers: vec![],
        },
        Place::default(),
        Box::new(sent),
        RequestedDelivery::Foreground,
    );
    recorder.finish_call(turn, &Ok(outcome));
    let action: Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("action.json")).unwrap()).unwrap();
    assert_eq!(action["action_truth"]["requested_delivery"], "foreground");
    assert_eq!(action["action_truth"]["effect"], "unverifiable");
}

#[test]
fn failed_click_preserves_the_minimized_refusal_and_any_attached_record() {
    use crate::{
        action_record::{ActionEffect, ActionTransport, RequestedDelivery},
        driver::Refusal,
        os::{Refusal as NativeRefusal, RefusalCode},
        protocol::ToolResult,
    };
    let recorder = RecordingSession::new();
    recorder.observe_with(Arc::new(Platform {
        screenshot: Box::new(|| Err("target_minimized")),
        walk: Box::new(|_| Some(b"{}".to_vec())),
        element: Box::new(|_, _| Some((2, Some((3., 4.))))),
        ..Default::default()
    }));
    let record = ActionExecutionRecord::builder(
        ActionEffect::Refused,
        ActionTransport::WindowsUiaInvoke,
        RequestedDelivery::Background,
    )
    .detail("refused before invoking the control")
    .build()
    .unwrap();
    for attached in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        recorder.inner.lock().unwrap().recorder = Recorder::Live(live_at(dir.path()));
        let args = serde_json::json!({"pid": 9142, "window_id": 2, "element_token": "s00000001:0"});
        let turn = recorder
            .begin_turn("click", &args, now_ms(), RecordingCaller::default())
            .unwrap();
        let path = turn.turn_dir.clone();
        let mut reply = ToolResult::from(NativeRefusal::new(
            RefusalCode::WindowMinimized,
            "the window is minimized",
        ));
        let summary = reply.structured_content.as_ref().unwrap()["refusal"]["message"].clone();
        if attached {
            reply.action_record = Some(record.clone());
        }
        recorder.finish_call(turn, &Err(Refusal::Failed(Box::new(reply))));
        let read = |name: &str| -> Value {
            serde_json::from_slice(&std::fs::read(path.join(name)).unwrap()).unwrap()
        };
        let action = read("action.json");
        assert_eq!(action["result_summary"], summary);
        assert!(summary.as_str().unwrap().starts_with("window_minimized:"));
        assert_eq!(action["result_error"], true);
        assert_eq!(action["action_truth"]["effect"], "refused");
        if attached {
            assert_eq!(action["action_truth"], record.debug_json());
        } else {
            assert_eq!(
                action["action_truth"]["refusal"]["code"],
                "window_minimized"
            );
        }
        let evidence = read("evidence.json");
        for phase in ["before", "after"] {
            assert_eq!(
                evidence[phase]["screenshot"]["classification"],
                "target_minimized"
            );
        }
        assert_eq!(
            evidence["click"]["classification"],
            "action_refused_before_dispatch"
        );
        assert!(!path.join("click.png").exists());
    }
}

#[test]
fn predicted_refusal_skips_state_and_records_a_missed_prediction() {
    let refusal = crate::action_record::ActionExecutionRecord::builder(
        crate::action_record::ActionEffect::Refused,
        crate::action_record::ActionTransport::MacosCgEventPid,
        crate::action_record::RequestedDelivery::Background,
    )
    .build()
    .unwrap();
    let delivered = crate::action_record::ActionExecutionRecord::builder(
        crate::action_record::ActionEffect::Unverifiable,
        crate::action_record::ActionTransport::MacosCgEventPid,
        crate::action_record::RequestedDelivery::Background,
    )
    .actual_delivery(crate::action_record::ActualDelivery::Background)
    .build()
    .unwrap();
    let pending = |root: &Path| PendingTurn {
        source: None,
        generation: 0,
        turn_dir: root.to_path_buf(),
        tool_name: "click".into(),
        args: serde_json::json!({"pid": 1, "window_id": 2, "x": 0, "y": 0}),
        start_ms: 0,
        session_start_ms: 0,
        window_id: Some(2),
        pid: Some(1),
        click_point: None,
        capture_visual_state: true,
        state_budget: Some(StateCaptureBudget::default()),
        predicted_refusal: Some("capture_expired"),
        before: TurnCapture {
            state: StateCapture::skipped(STATE_SKIPPED_REFUSED),
            ..Default::default()
        },
        dispatch_click: None,
        redactions: Redactions::default(),
    };
    let manifest = |root: &Path| -> Value {
        serde_json::from_slice(&std::fs::read(root.join("evidence.json")).unwrap()).unwrap()
    };

    let refused = tempfile::tempdir().unwrap();
    let turn = pending(refused.path());
    let after = capture_after(&turn, Some(&refusal), true);
    assert_eq!(after.state.classification, Some(STATE_SKIPPED_REFUSED));
    write_turn(turn, after, "refused", Some(&refusal), true).unwrap();
    let evidence = manifest(refused.path());
    assert_eq!(evidence["before"]["state"]["status"], "not_applicable");
    assert_eq!(evidence["after"]["state"]["status"], "not_applicable");

    // The adapter is the authority: if it dispatched anyway, the skipped
    // before-state must not be presented as a refusal.
    let missed = tempfile::tempdir().unwrap();
    write_turn(
        pending(missed.path()),
        TurnCapture::default(),
        "clicked",
        Some(&delivered),
        false,
    )
    .unwrap();
    assert_eq!(
        manifest(missed.path())["before"]["state"],
        serde_json::json!({
            "status": "unavailable",
            "classification": STATE_SKIPPED_PREDICTION_MISSED,
        })
    );
}

fn turn_files_contain_no_secret(root: &Path, secrets: &[&str]) {
    let mut stack = vec![root.to_path_buf()];
    let mut files = 0;
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            files += 1;
            let bytes = std::fs::read(&path).unwrap();
            for secret in secrets {
                let escaped = serde_json::to_string(secret).unwrap();
                let escaped = &escaped[1..escaped.len() - 1];
                for needle in [*secret, escaped] {
                    assert!(
                        !bytes.windows(needle.len()).any(|w| w == needle.as_bytes()),
                        "{} holds a redacted value",
                        path.display()
                    );
                }
            }
        }
    }
    assert!(files > 0, "no turn files were written");
}

#[test]
fn redact_values_never_reach_turn_files() {
    let secrets = ["hunter2-Secret", "pa\"ss\\word"];
    let root = tempfile::tempdir().unwrap();
    let redactions = Redactions::new(secrets.iter().map(|s| (*s).to_owned()));

    // Arguments and result summary through the session API.
    let session = RecordingSession::new();
    {
        let mut inner = session.inner.lock().unwrap();
        inner.recorder = Recorder::Live(Live {
            redactions: redactions.clone(),
            ..live_at(&root.path().join("session"))
        });
    }
    let pending = session
        .begin_private_turn(
            "type_text",
            &serde_json::json!({"pid": 1, "text": "login hunter2-Secret now"}),
            now_ms(),
            RecordingCaller::default(),
        )
        .expect("reserve turn");
    session.finish_turn(pending, "typed 'login hunter2-Secret now'");
    let action: Value = serde_json::from_slice(
        &std::fs::read(root.path().join("session/turn-00001/action.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(action["arguments"]["text"], "login [redacted] now");
    assert_eq!(action["result_summary"], "typed 'login [redacted] now'");
    assert_eq!(action["redacted"], true);

    // A turn without a secret in its arguments is not marked.
    let pending = session
        .begin_private_turn(
            "press_key",
            &serde_json::json!({"pid": 1, "key": "return"}),
            now_ms(),
            RecordingCaller::default(),
        )
        .unwrap();
    session.finish_turn(pending, "pressed");
    let action: Value = serde_json::from_slice(
        &std::fs::read(root.path().join("session/turn-00002/action.json")).unwrap(),
    )
    .unwrap();
    assert!(action.get("redacted").is_none());

    // Stopping forgets the values.
    session.stop(StopBy::Anyone).unwrap();
    assert!(!session.current_state().enabled);

    // Before/after accessibility state, including JSON-escaped values.
    let state = serde_json::to_vec(&serde_json::json!({
        "role": "AXTextField",
        "value": "pa\"ss\\word",
        "children": [{"title": "hunter2-Secret"}],
    }))
    .unwrap();
    let turn_dir = root.path().join("state");
    let pending = PendingTurn {
        source: None,
        generation: 0,
        turn_dir: turn_dir.clone(),
        tool_name: "set_value".into(),
        args: serde_json::json!({"pid": 1, "value": "pa\"ss\\word"}),
        start_ms: 0,
        session_start_ms: 0,
        window_id: None,
        pid: Some(1),
        click_point: None,
        capture_visual_state: true,
        state_budget: Some(StateCaptureBudget::default()),
        predicted_refusal: None,
        before: TurnCapture::default(),
        dispatch_click: None,
        redactions: redactions.clone(),
    };
    let after = TurnCapture {
        state: StateCapture::captured(state.clone()),
        ..Default::default()
    };
    write_turn(pending, after, "set", None, false).unwrap();
    let app_state: Value =
        serde_json::from_slice(&std::fs::read(turn_dir.join("app_state.json")).unwrap()).unwrap();
    assert_eq!(app_state["value"], "[redacted]");
    assert_eq!(app_state["children"][0]["title"], "[redacted]");

    turn_files_contain_no_secret(root.path(), &secrets);
}

/// The action.json of a `set_value` turn recorded with `secret` in `redact_values`.
fn recorded_set_value(secret: &str, value: Value, result: &str) -> Value {
    let root = tempfile::tempdir().unwrap();
    let session = RecordingSession::new();
    session.inner.lock().unwrap().recorder = Recorder::Live(Live {
        redactions: Redactions::new([secret.to_owned()]),
        ..live_at(root.path())
    });
    let args = serde_json::json!({"pid": 7, "value": value});
    let turn = session
        .begin_private_turn("set_value", &args, now_ms(), RecordingCaller::default())
        .unwrap();
    session.finish_turn(turn, result);
    let action = std::fs::read(root.path().join("turn-00001/action.json")).unwrap();
    serde_json::from_slice(&action).unwrap()
}

#[test]
fn a_secret_sent_as_a_number_is_redacted() {
    let action = recorded_set_value("482913", serde_json::json!(482913), "");
    assert_eq!(action["arguments"]["value"], REDACTED);
    assert_eq!(action["redacted"], true);
    assert_eq!(action["arguments"]["pid"], 7);

    // The renderer reads the timings, so a digit in a secret must not hit them.
    let action = recorded_set_value("0", serde_json::json!(10), "");
    assert_eq!(action["arguments"]["value"], "1[redacted]");
    assert!(action["t_ms_from_session_start"].is_number(), "{action}");
}

#[test]
fn a_secret_echoed_in_quotes_is_redacted() {
    // Refusals and read-backs quote the value, which escapes it.
    let secret = "pa\"ss\\word";
    let result = format!("the edit control reads {secret:?} after the write");
    let action = recorded_set_value(secret, serde_json::json!(secret), &result);
    assert_eq!(
        action["result_summary"],
        "the edit control reads \"[redacted]\" after the write"
    );
}

#[test]
fn a_multi_line_secret_is_redacted_when_the_app_changes_its_line_breaks() {
    let (sent, stored) = ("first\nsecond", "first\r\nsecond");
    let result = format!("It now reads {stored:?}.");
    let action = recorded_set_value(sent, serde_json::json!(sent), &result);
    assert_eq!(action["arguments"]["value"], REDACTED);
    assert_eq!(action["result_summary"], "It now reads \"[redacted]\".");
}

#[test]
fn redactions_replace_longest_value_first_and_ignore_empty() {
    let redactions = Redactions::new(["abc".to_owned(), "abcdef".to_owned(), String::new()]);
    let mut value = serde_json::json!({"text": "xabcdefx abc"});
    assert!(redactions.scrub_json(&mut value));
    assert_eq!(value["text"], "x[redacted]x [redacted]");
    assert!(!Redactions::new([String::new()]).scrub_json(&mut value));
}

#[test]
fn private_turn_records_metadata_without_visual_or_ax_artifacts() {
    let output_dir = std::env::temp_dir().join(format!(
        "cua-recording-private-turn-{}-{}",
        std::process::id(),
        now_ms()
    ));
    let session = RecordingSession::new();
    {
        let mut inner = session.inner.lock().expect("recording lock");
        inner.recorder = Recorder::Live(live_at(&output_dir));
    }
    let pending = session
        .begin_private_turn(
            "browser_prepare",
            &serde_json::json!({"pid": 1, "window_id": 2}),
            now_ms(),
            RecordingCaller::default(),
        )
        .expect("reserve private consent turn");
    session.finish_turn(pending, "attached");

    let turn = output_dir.join("turn-00001");
    assert!(turn.join("action.json").exists());
    assert!(turn.join("evidence.json").exists());
    for private_artifact in [
        "before.png",
        "after.png",
        "screenshot.png",
        "before_state.json",
        "after_state.json",
        "app_state.json",
    ] {
        assert!(!turn.join(private_artifact).exists(), "{private_artifact}");
    }
    let evidence: Value = serde_json::from_slice(
        &std::fs::read(turn.join("evidence.json")).expect("read private evidence"),
    )
    .expect("parse private evidence");
    assert_eq!(
        evidence["before"]["screenshot"]["classification"],
        "privacy_suppressed"
    );
    assert_eq!(
        evidence["after"]["screenshot"]["classification"],
        "privacy_suppressed"
    );

    for file in ["action.json", "evidence.json"] {
        std::fs::remove_file(turn.join(file)).expect("remove private turn artifact");
    }
    std::fs::remove_dir(&turn).expect("remove private turn directory");
    std::fs::remove_dir(&output_dir).expect("remove private recording directory");
}

#[test]
fn stop_surfaces_video_finalization_failure() {
    let output_dir = std::env::temp_dir().join(format!(
        "cua-recording-stop-failure-{}-{}",
        std::process::id(),
        now_ms()
    ));
    std::fs::create_dir_all(&output_dir).expect("create recording test directory");
    let session = RecordingSession::new();
    {
        let mut inner = session.inner.lock().expect("recording lock");
        inner.recorder = Recorder::Live(Live {
            video: Some(Box::new(FailingVideo)),
            ..live_at(&output_dir)
        });
    }

    let error = session
        .stop(StopBy::Anyone)
        .expect_err("video finalization failure must reach the caller");
    assert!(error.to_string().contains("recorder did not finalize"));
    let state = session.current_state();
    assert!(!state.enabled);
    assert!(state.last_video_path.is_none());
    assert_eq!(
        state.last_error.as_deref(),
        Some("recorder did not finalize")
    );

    let manifest: Value = serde_json::from_slice(
        &std::fs::read(output_dir.join("session.json")).expect("read session manifest"),
    )
    .expect("parse session manifest");
    assert_eq!(manifest["video"]["present"], false);
    assert_eq!(manifest["video"]["error"], "recorder did not finalize");
    let _ = std::fs::remove_dir_all(output_dir);
}

#[test]
fn video_metadata_requires_finalized_nonempty_output() {
    let output_dir = std::env::temp_dir().join(format!(
        "cua-recording-metadata-{}-{}",
        std::process::id(),
        now_ms()
    ));
    std::fs::create_dir_all(&output_dir).expect("create video metadata test directory");
    let path = output_dir.join("recording.mp4");
    std::fs::write(&path, b"video").expect("write video fixture");

    let error = validate_video_metadata(VideoMetadata {
        path: path.clone(),
        duration_ms: 1,
        finalized: false,
    })
    .expect_err("unfinalized output must fail");
    assert!(error.to_string().contains("did not finalize"));

    std::fs::write(&path, []).expect("empty video fixture");
    let error = validate_video_metadata(VideoMetadata {
        path: path.clone(),
        duration_ms: 1,
        finalized: true,
    })
    .expect_err("empty finalized output must fail");
    assert!(error.to_string().contains("is empty"));

    std::fs::write(&path, b"video").expect("restore video fixture");
    validate_video_metadata(VideoMetadata {
        path,
        duration_ms: 1,
        finalized: true,
    })
    .expect("finalized nonempty output must pass");
    let _ = std::fs::remove_dir_all(output_dir);
}

#[test]
fn owned_recording_reserves_turns_only_for_its_owning_session() {
    let root = tempfile::tempdir().expect("temp dir");
    let output_dir = root.path().join("owned");
    let session = RecordingSession::new();
    session
        .start(
            output_dir.to_str().expect("utf-8 output dir"),
            false,
            Some("owner"),
        )
        .expect("start an owned recording");

    let args = serde_json::json!({"pid": 41, "window_id": 42, "x": 3, "y": 4});
    assert!(
        session
            .begin_turn(
                "click",
                &args,
                now_ms(),
                RecordingCaller {
                    session: Some("other"),
                    transport: None
                }
            )
            .is_none(),
        "another session's call must not be recorded"
    );
    assert!(
        session
            .begin_turn("click", &args, now_ms(), RecordingCaller::default())
            .is_none(),
        "a sessionless call must not be recorded"
    );

    let pending = session
        .begin_turn(
            "click",
            &args,
            now_ms(),
            RecordingCaller {
                session: Some("owner"),
                transport: None,
            },
        )
        .expect("the owning session's call reserves a turn");
    session.finish_turn(pending, "clicked");
    session.stop(StopBy::Anyone).expect("stop owned recording");

    let action: Value = serde_json::from_slice(
        &std::fs::read(output_dir.join("turn-00001").join("action.json"))
            .expect("read the owner's turn"),
    )
    .expect("parse action.json");
    assert_eq!(action["tool"], "click");
    assert!(
        !output_dir.join("turn-00002").exists(),
        "foreign calls must not leave turn folders"
    );
}

#[test]
fn stop_preserves_recording_start_timestamp_in_session_manifest() {
    let root = tempfile::tempdir().expect("temp dir");
    let output_dir = root.path().join("recording");
    let session = RecordingSession::new();
    let earliest = now_ms();
    session
        .start(output_dir.to_str().expect("utf-8 output dir"), false, None)
        .expect("start recording");
    let latest = now_ms();

    let read_manifest = || -> Value {
        serde_json::from_slice(
            &std::fs::read(output_dir.join("session.json")).expect("read session manifest"),
        )
        .expect("parse session manifest")
    };
    let started = read_manifest();
    let started_at_ms = started["started_at_unix_ms"]
        .as_u64()
        .expect("start timestamp is an integer");
    assert!(
        (earliest..=latest).contains(&started_at_ms),
        "started_at_unix_ms {started_at_ms} must be the Unix epoch start time, \
         between {earliest} and {latest} ms"
    );
    assert_eq!(
        started["started_at_monotonic_ms"], started_at_ms,
        "the legacy key carries the same start time"
    );

    std::thread::sleep(Duration::from_millis(100));
    session.stop(StopBy::Anyone).expect("stop recording");

    let stopped = read_manifest();
    for key in ["started_at_unix_ms", "started_at_monotonic_ms"] {
        assert_eq!(
            stopped[key], started_at_ms,
            "finalizing the manifest must not replace {key}"
        );
    }
}

#[test]
fn unlabelled_recording_keeps_named_sessions_on_its_own_transport() {
    let root = tempfile::tempdir().expect("temp dir");
    let output_dir = root.path().join("transport-owned");
    let session = RecordingSession::new();
    // An unlabelled start is owned by the transport lease that carried it.
    session
        .start(
            output_dir.to_str().expect("utf-8 output dir"),
            false,
            Some("transport-1"),
        )
        .expect("start a transport-owned recording");

    let args = serde_json::json!({"pid": 41, "window_id": 42, "x": 3, "y": 4});
    assert!(
        session
            .begin_turn(
                "click",
                &args,
                now_ms(),
                RecordingCaller {
                    session: Some("demo"),
                    transport: Some("transport-2"),
                },
            )
            .is_none(),
        "a named session on another transport must not be recorded"
    );
    let pending = session
        .begin_turn(
            "click",
            &args,
            now_ms(),
            RecordingCaller {
                session: Some("demo"),
                transport: Some("transport-1"),
            },
        )
        .expect("a named session on the owning transport reserves a turn");
    session.finish_turn(pending, "clicked");
    session
        .stop(StopBy::Anyone)
        .expect("stop transport-owned recording");

    assert!(output_dir.join("turn-00001").join("action.json").exists());
    assert!(!output_dir.join("turn-00002").exists());
}

#[test]
fn anonymous_recording_stays_daemon_wide() {
    let root = tempfile::tempdir().expect("temp dir");
    let output_dir = root.path().join("anonymous");
    let session = RecordingSession::new();
    session
        .start(output_dir.to_str().expect("utf-8 output dir"), false, None)
        .expect("start an anonymous recording");

    let args = serde_json::json!({"pid": 41, "window_id": 42, "x": 3, "y": 4});
    for caller in [
        RecordingCaller {
            session: Some("some-session"),
            transport: None,
        },
        RecordingCaller::default(),
    ] {
        let pending = session
            .begin_turn("click", &args, now_ms(), caller)
            .expect("an anonymous recording records every caller");
        session.finish_turn(pending, "clicked");
    }
    session
        .stop(StopBy::Anyone)
        .expect("stop anonymous recording");

    assert!(output_dir.join("turn-00001").join("action.json").exists());
    assert!(output_dir.join("turn-00002").join("action.json").exists());
}

#[test]
fn recorder_is_armed_from_start_until_it_is_idle_again() {
    let root = tempfile::tempdir().unwrap();
    let dir = |name: &str| root.path().join(name).to_str().unwrap().to_owned();
    std::fs::write(root.path().join("file"), b"").unwrap();
    let session = RecordingSession::new();
    assert!(!session.is_armed());

    assert!(session.start(&dir("file/below"), false, None).is_err());
    assert!(
        !session.is_armed(),
        "a failed start leaves nothing to record"
    );

    session.start(&dir("first"), false, Some("owner")).unwrap();
    assert!(session.is_armed());
    assert!(session.start(&dir("file/below"), false, None).is_err());
    session.stop(StopBy::Owner("other")).unwrap();
    assert!(session.current_state().enabled);
    assert!(session.is_armed(), "the first recording is still live");

    session.stop(StopBy::Owner("owner")).unwrap();
    assert!(!session.is_armed());
}

fn moved_window() -> RgbaFrame {
    solid_frame(9, 2, 2)
}

type ClickOs = crate::engine::observe::window::tests::Fake<'l'>;

async fn recorded_click_session(
    os: ClickOs,
    dir: &Path,
    state_budget: Option<StateCaptureBudget>,
) -> (Arc<crate::driver::Session<ClickOs>>, Value) {
    use crate::{command::Pixels, driver::Driver, os::Os, wire::Bound, wire::Operation};
    let mut driver = Driver::new(os, crate::Policy::allow_all());
    for op in [Operation::Window, Operation::Click] {
        driver.services.describe(op.definition(ClickOs::PLATFORM));
        driver.services.operations.insert(op.name().into(), op);
    }
    let recorder = driver.services.recording.clone();
    recorder.observe_with(Arc::new(driver.os.clone()));
    let session = Arc::new(driver).session(crate::Policy::allow_all());
    let read = session
        .invoke(
            "get_window_state",
            serde_json::json!({"pid":4,"window_id":9,"full_output":true}),
            Pixels::Screenshot,
            false,
        )
        .await;
    // Arm the real dispatch path without starting video or the OS cursor sampler.
    {
        let mut inner = recorder.inner.lock().unwrap();
        inner.state_budget = state_budget;
        inner.recorder = Recorder::Live(Live {
            owner: Some(session.id().into()),
            ..live_at(dir)
        });
        recorder.armed.store(true, Ordering::Release);
    }
    (session, read.structured_content.unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreground_at_spi_click_without_a_point_records_the_requested_delivery() {
    use crate::{
        action_record::ActualDelivery, command::Pixels, engine::observe::window::tests::Desktop,
        wire::Bound,
    };
    let mut desktop = Desktop::default();
    desktop.acts.semantic_click = Some(ActualDelivery::Foreground);
    let dir = tempfile::tempdir().unwrap();
    // No state walk here. The spatial click test uses the same fake PID.
    let (session, state) = recorded_click_session(ClickOs::on(desktop), dir.path(), None).await;
    let args = serde_json::json!({
        "pid": 4, "element_token": state["elements"][0]["element_token"], "delivery_mode": "foreground"
    });
    let reply = session
        .invoke("click", args, Pixels::Screenshot, false)
        .await;
    assert_ne!(reply.is_error, Some(true), "{reply:?}");
    let turn = dir.path().join("turn-00001");
    let read = |name: &str| -> Value {
        serde_json::from_slice(&std::fs::read(turn.join(name)).unwrap()).unwrap()
    };
    let action = read("action.json");
    let truth = &action["action_truth"];
    assert_eq!(truth["transport"], "linux_at_spi_action");
    assert_eq!(truth["actual_delivery"], "foreground");
    assert_eq!(truth["requested_delivery"], "foreground");
    assert_eq!(*truth, reply.action_record.unwrap().debug_json());
    assert!(semantic_action_without_point(&action));
    let evidence = read("evidence.json");
    for phase in ["before", "after"] {
        assert_eq!(evidence[phase]["screenshot"]["status"], "captured");
    }
    assert_eq!(evidence["click"]["status"], "not_applicable");
    assert_eq!(
        evidence["click"]["classification"],
        "semantic_action_without_point"
    );
    assert!(!turn.join("click.png").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recorded_clicks_use_the_calling_sessions_snapshots_and_captures() {
    use crate::{
        command::Pixels,
        engine::act::tests::steps,
        observations::{FrameUpdate, Rows},
        wire::Bound,
    };
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let (session, state) = recorded_click_session(
        ClickOs::default(),
        dir.path(),
        Some(StateCaptureBudget::default()),
    )
    .await;
    let token = state["elements"][0]["element_token"].as_str().unwrap();
    let capture = state["capture_id"].as_str().unwrap();
    // The latest window image now has a different scale from the named capture.
    session.snapshots.rows.record_read(
        4,
        9,
        Some(session.id()),
        Rows::Keep,
        FrameUpdate::of_read(Some((1.5, (8, 4))), None, None),
    );
    for (index, (args, pixels, expected)) in [
        (
            json!({"pid":4,"element_token":token}),
            Pixels::Screenshot,
            (1., 3.),
        ),
        (
            json!({"pid":4,"window_id":9,"x":2,"y":1}),
            Pixels::Screenshot,
            (4., 1.5),
        ),
        (
            json!({"pid":4,"window_id":9,"x":2,"y":1,"capture_id":capture}),
            Pixels::Screenshot,
            (5., 2.),
        ),
        (
            json!({"pid":4,"window_id":9,"x":2,"y":1}),
            Pixels::Native,
            (3., 1.),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let result = session.invoke("click", args, pixels, false).await;
        assert_ne!(result.is_error, Some(true), "{result:?}");
        assert!(steps(&session.os).iter().any(|s| s == "recorded click"));
        let turn = dir.path().join(format!("turn-{:05}", index + 1));
        let read = |name: &str| -> Value {
            serde_json::from_slice(&std::fs::read(turn.join(name)).unwrap()).unwrap()
        };
        assert_eq!(read("evidence.json")["click"]["status"], "captured");
        let action = read("action.json");
        assert_eq!(
            action["click_point"],
            json!({"x":expected.0,"y":expected.1})
        );
        for phase in ["before_state.json", "after_state.json"] {
            assert!(turn.join(phase).is_file());
        }
        for file in ["before.png", "click.png", "after.png"] {
            let png = std::fs::read(turn.join(file)).unwrap();
            assert_eq!(crate::image_utils::png_dimensions(&png).unwrap(), (8, 4));
        }
    }
    // Recording previewed the named image without spending it. Only the
    // delivered click could spend it and a replay must now fail.
    let captures = &session.snapshots.captures;
    let binding = captures.current_binding(session.id()).unwrap();
    assert!(matches!(
        captures.read_for_perception(capture.parse().unwrap(), &binding),
        Err(crate::capture_registry::CaptureLookupError::Unknown)
    ));
    session
        .driver
        .services
        .recording
        .stop(StopBy::Anyone)
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn registry_hands_the_recorded_click_through_the_window_guard() {
    let mut registry = crate::wire::Wire::new();
    registry.register_recorded_handler(
        crate::wire::ToolDef {
            name: "click".into(),
            description: "fake click".into(),
            input_schema: serde_json::json!({"type": "object"}),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: false,
        },
        |_args, click| async move {
            if let Some(click) = click {
                click.capture(902, 901, || Some((moved_window(), 1.0, 1.0)));
            }
            crate::protocol::ToolResult::text("clicked")
        },
    );
    registry.recording.observe_with(Arc::new(Platform {
        screenshot: Box::new(|| Ok(solid_frame(255, 2, 2))),
        ..Platform::default()
    }));
    let args = serde_json::json!({"pid": 901, "window_id": 902, "x": 0, "y": 0});
    // Not recording: the tool gets no click to photograph.
    let unrecorded = registry.invoke("click", args.clone()).await;
    assert_ne!(unrecorded.is_error, Some(true));

    let root = tempfile::tempdir().unwrap();
    registry
        .recording
        .start_with_state_budget(root.path().to_str().unwrap(), false, None, None)
        .unwrap();
    let recorded = registry.invoke("click", args).await;
    assert_ne!(recorded.is_error, Some(true));
    registry.recording.stop(StopBy::Anyone).unwrap();

    let turn = root.path().join("turn-00001");
    let action: Value =
        serde_json::from_slice(&std::fs::read(turn.join("action.json")).unwrap()).unwrap();
    assert_eq!(
        action["click_point"],
        serde_json::json!({"x": 1.0, "y": 1.0})
    );
    assert_eq!(action["click_point_image"], "click_source.png");
    assert_eq!(
        action["action_truth"],
        recorded.action_record.unwrap().debug_json()
    );
    assert_eq!(
        std::fs::read(turn.join("click_source.png")).unwrap(),
        moved_window().into_png().unwrap()
    );
    assert_eq!(
        std::fs::read(turn.join("click.png")).unwrap(),
        crate::image_utils::crosshair_png(moved_window(), 1.0, 1.0).unwrap()
    );
    assert!(!root.path().join("turn-00002").exists());
}
