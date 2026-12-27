// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Window reads from the arguments to the wire, on a backend that has no
//! desktop. `OS` picks whose response layout is used.

use super::*;
use crate::{
    accessibility::{Frame, Node},
    action_record::ActionTransport,
    browser::platform::BrowserPlatform,
    capture_runtime::CaptureService,
    image_utils::{CapturedImage, RgbaFrame},
    observations::Observations,
    os_backend::*,
    recording::{EvidenceSource, StateCaptureBudget},
    screen_lock::{admit, LockScope, LockState},
    snapshot_test_support::Payload,
    tool::Tool,
    walk_budget::WalkOutcome,
};
use async_trait::async_trait;
use cua_driver_contract::{AgentOverlayCapture, Platform};
use std::sync::{Barrier, Mutex};

const LINUX: char = 'l';
const MACOS: char = 'm';
const WINDOWS: char = 'w';

const WINDOW: WindowTarget = WindowTarget {
    pid: Pid(4),
    window: WindowId(9),
};

/// The caller of every read here that names no other.
const SESSION: &str = "reader";

type Shot = Result<WindowShot, ShotFault>;

struct Desktop {
    store: Observations<Payload>,
    captures: CaptureService,
    locked: bool,
    verified: Result<(), WindowFault>,
    /// What captures give in turn. The last one repeats.
    shots: Vec<fn() -> Shot>,
    taken: Mutex<usize>,
    /// The timeout of each walk.
    walks: Mutex<Vec<u64>>,
    walk_time: Duration,
    page_pending: bool,
    bound: bool,
    /// Both halves of a read wait here for each other.
    together: Option<Barrier>,
}

impl Default for Desktop {
    fn default() -> Self {
        Self {
            store: Observations::new(),
            captures: CaptureService::default(),
            locked: false,
            verified: Ok(()),
            shots: vec![|| Ok(image())],
            taken: Mutex::default(),
            walks: Mutex::default(),
            walk_time: Duration::ZERO,
            page_pending: false,
            bound: true,
            together: None,
        }
    }
}

struct Fake<const OS: char>(Arc<Desktop>);

impl<const OS: char> Clone for Fake<OS> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<const OS: char> Default for Fake<OS> {
    fn default() -> Self {
        Self::on(Desktop::default())
    }
}

impl Verified for WindowTarget {
    fn target(&self) -> WindowTarget {
        *self
    }
    fn process_instance(&self) -> Option<u64> {
        Some(1)
    }
}

impl<const OS: char> EvidenceSource for Fake<OS> {
    fn screenshot(&self, _: Option<u64>, _: Option<i64>) -> Result<CapturedImage, &'static str> {
        unimplemented!()
    }
    fn app_state(&self, _: Option<u64>, _: Option<i64>, _: StateCaptureBudget) -> Option<Vec<u8>> {
        unimplemented!()
    }
    fn element(&self, _: i64, _: &Value, _: bool) -> Option<(u64, Option<(f64, f64)>)> {
        unimplemented!()
    }
}

#[async_trait]
impl<const OS: char> OsBackend for Fake<OS> {
    const FRAME_ROUTE: ActionTransport = ActionTransport::MacosAxWindowFrame;
    fn capabilities(&self) -> OsCapabilities {
        OsCapabilities::of(Self::PLATFORM)
    }
    const PLATFORM: Platform = match OS {
        LINUX => Platform::Linux,
        MACOS => Platform::Macos,
        _ => Platform::Windows,
    };
    const WALK_LIMITS: WalkLimits = WalkLimits {
        max_elements: 20,
        max_depth: None,
    };
    type Snapshot = Payload;
    fn snapshots(&self) -> &Observations<Payload> {
        &self.0.store
    }
    type VerifiedWindow = WindowTarget;
    fn verify_window(&self, target: WindowTarget) -> Result<WindowTarget, WindowFault> {
        self.0.verified.clone().map(|()| target)
    }
    fn walk_tree(&self, _: &WindowTarget, walk: &TreeWalk) -> RawTree<Payload> {
        self.0.meet();
        self.0.walks.lock().unwrap().push(walk.timeout_ms);
        std::thread::sleep(self.0.walk_time);
        RawTree {
            nodes: Box::new(TwoRows),
            snapshot: self.0.bound.then(|| Payload(vec![1])),
            markdown: "- [0] button \"OK\"\n".to_owned(),
            walk: WalkOutcome {
                stop: None,
                ..WalkOutcome::timed_out(walk.timeout_ms, Duration::ZERO)
            },
            complete: true,
            page_pending: self.0.page_pending,
            source: source(Self::PLATFORM),
        }
    }
    fn capture_window(&self, _: &WindowTarget, _: ShotRequest) -> ShotRead {
        self.0.meet();
        let shots = &self.0.shots;
        let mut taken = self.0.taken.lock().unwrap();
        let shot = shots[(*taken).min(shots.len() - 1)]();
        *taken += 1;
        let attempt = ShotAttempt {
            backend: ShotBackend::Screencapturekit,
            ms: 3,
            outcome: match shot {
                Ok(_) => AttemptOutcome::Ok,
                Err(_) => AttemptOutcome::Error,
            },
            retake: false,
            detail: None,
        };
        ShotRead {
            shot,
            attempts: vec![attempt],
        }
    }
    fn window_facts(&self, _: &WindowTarget) -> Result<WindowFacts, WindowFault> {
        Ok(WindowFacts {
            app: "Editor".to_owned(),
            title: "notes.txt".to_owned(),
            frame: Some(Frame::Pixels(10, 20, 8, 4)),
            scale: Some(1.0),
            renderer: Renderer::Own,
            native: match Self::PLATFORM {
                Platform::Linux => NativeFacts::Linux {
                    popup: false,
                    over: Vec::new(),
                },
                Platform::Macos => NativeFacts::Macos {
                    on_current_space: Some(true),
                },
                Platform::Windows => NativeFacts::Windows {
                    owned: Vec::new(),
                    enabled: true,
                },
            },
        })
    }
    fn window_image_cap(&self, _: Option<&str>) -> u32 {
        4
    }
    fn captures(&self) -> Option<&CaptureService> {
        Some(&self.0.captures)
    }
    fn admit_capture(&self) -> anyhow::Result<()> {
        let state = LockState::Locked("the screen is locked".into());
        match self.0.locked {
            true => admit(LockScope::Capture, &state, None),
            false => Ok(()),
        }
    }

    fn processes(&self) -> &dyn BrowserPlatform {
        unimplemented!()
    }
    fn applications(&self) -> AppList {
        unimplemented!()
    }
    async fn launch(&self, _: Launch) -> Result<Launched, Refusal> {
        unimplemented!()
    }
    fn terminate(&self, _: u32) -> Result<Terminated, KillFault> {
        unimplemented!()
    }
    fn windows(&self, _: WindowScope<'_>) -> Result<WindowInventory, Refusal> {
        unimplemented!()
    }
    type ForegroundGuard = Activation;
    async fn acquire_foreground(&self, _: &ActivateWindow) -> Result<Activation, Refusal> {
        unimplemented!()
    }
    fn set_frame(&self, _: &Self::VerifiedWindow, _: Rect) -> Result<FrameReadback, FrameFault> {
        unimplemented!()
    }
    async fn menu(&self, _: Menu) -> Result<DeliveryOutcome, Refusal> {
        unimplemented!()
    }
    fn capture_display(&self, _: u32) -> Result<RawDesktop, Refusal> {
        unimplemented!()
    }
    fn display(&self) -> Result<Display, Refusal> {
        unimplemented!()
    }
    fn pointer(&self) -> Result<Option<Pointer>, Refusal> {
        unimplemented!()
    }
    async fn cursor(&self, _: CursorCommand) -> Result<CursorAnswer, Refusal> {
        unimplemented!()
    }
    async fn permissions(&self, _: PermissionRequest) -> PermissionReport {
        unimplemented!()
    }
    async fn write_value(&self, _: Input<Self, String>) -> Result<DeliveryOutcome, Refusal> {
        unimplemented!()
    }
}

#[async_trait]
impl<const OS: char, T: Send + Sync + 'static> Perform<T> for Fake<OS> {
    type Aim = ();
    async fn aim(&self, _: &Input<Self, T>) -> Result<(), Refusal> {
        unimplemented!()
    }
    async fn behind(&self, _: Input<Self, T>, _: ()) -> Result<DeliveryOutcome, Refusal> {
        unimplemented!()
    }
    async fn in_front(&self, _: Input<Self, T>, _: ()) -> Result<DeliveryOutcome, Refusal> {
        unimplemented!()
    }
}

/// Two rows, one of them actionable.
struct TwoRows;

impl NativeTree for TwoRows {
    fn rows(&self) -> Box<dyn Iterator<Item = Node<'_>> + '_> {
        let button = Node {
            index: Some(0),
            role: "button",
            title: Some("OK"),
            label: Some("OK"),
            frame: Some(Frame::Pixels(12, 22, 4, 2)),
            ..Default::default()
        };
        let label = Node {
            role: "label",
            label: Some("Ready"),
            ..Default::default()
        };
        Box::new([button, label].into_iter())
    }
    fn focused(&self) -> Option<usize> {
        Some(0)
    }
}

fn source(platform: Platform) -> TreeSource {
    match platform {
        Platform::Macos => TreeSource::Ax {
            scope: AxScope::Matched,
            launch_wait: Duration::ZERO,
        },
        Platform::Windows => TreeSource::Uia {
            barred: None,
            msaa: false,
            occluded: false,
        },
        Platform::Linux => TreeSource::Atspi(AtspiSource {
            trusted: true,
            window_scoped: true,
            bounds_complete: true,
            ..Default::default()
        }),
    }
}

/// An 8x4 capture of the window, which is delivered at half its size.
fn image() -> WindowShot {
    WindowShot {
        pixels: RawCapture {
            image: CapturedImage::Rgba(RgbaFrame {
                width: 8,
                height: 4,
                rgba: vec![0x5a; 8 * 4 * 4],
            }),
            native: (8, 4),
        },
        extent: Extent::At(Frame::Pixels(10, 20, 8, 4)),
        composited: true,
        overlay: Some(AgentOverlayCapture::not_excluded("no repaint")),
    }
}

fn failed() -> Shot {
    Err(ShotFault::Failed("busy".to_owned()))
}

fn minimized() -> Shot {
    Err(ShotFault::Minimized("minimized".to_owned()))
}

impl Desktop {
    fn meet(&self) {
        if let Some(together) = &self.together {
            together.wait();
        }
    }
}

impl<const OS: char> Fake<OS> {
    fn on(desktop: Desktop) -> Self {
        Self(Arc::new(desktop))
    }

    fn shooting(shot: fn() -> Shot) -> Self {
        Self::on(Desktop {
            shots: vec![shot],
            ..Desktop::default()
        })
    }

    /// The answer to a read with `args`, as a client gets it.
    fn answer(&self, mut args: Value) -> Value {
        args["pid"] = json!(4);
        args["window_id"] = json!(9);
        if args["_session_id"].is_null() {
            args["_session_id"] = json!(SESSION);
        }
        let tool = DesktopTool::new(self.clone(), Operation::Window);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let answer = runtime.block_on(tool.invoke(args));
        // A native call that is still running keeps its thread.
        runtime.shutdown_background();
        serde_json::to_value(answer).unwrap()
    }

    /// Keep rows, and an image at this scale, from an earlier read.
    fn seed(&self, scale: Option<f64>) -> u32 {
        let rows = Payload(vec![1]);
        let store = &self.0.store;
        let kept = store.publish_for_session(4, 9, rows, Some(SESSION), scale);
        kept.unwrap().0
    }

    /// What a pixel action is told about the window's image.
    fn frame(&self) -> Result<f64, Value> {
        self.0
            .store
            .screenshot_context(4, Some(9), Some(SESSION))
            .map(|context| context.scale)
            .map_err(|refusal| ToolResult::from(refusal).structured_content.unwrap())
    }
}

/// Each content part, with the image data left out.
fn parts(response: &Value) -> Vec<String> {
    let part = |part: &Value| match part["mimeType"].as_str() {
        Some(mime) => format!("<{mime}>"),
        None => part["text"].as_str().unwrap().to_owned(),
    };
    response["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(part)
        .collect()
}

const OVERLAY_NOTE: &str =
    "the Driver's agent cursor overlay may appear in this image (no repaint)";

/// The order of the parts, and the text of each, is what hosts read. The first
/// read of a window has one snapshot, so the second names what it replaced.
#[test]
fn each_platform_keeps_its_response_layout() {
    fn read_twice<const OS: char>() -> Vec<String> {
        let os = Fake::<OS>::on(Desktop {
            page_pending: OS != WINDOWS,
            ..Desktop::default()
        });
        let args = json!({"full_output": true});
        let first = os.answer(args.clone())["structuredContent"].clone();
        let last = os.answer(args);
        let data = &last["structuredContent"];
        assert_eq!(
            data["invalidated_snapshot_ids"],
            json!([first["snapshot_id"]])
        );
        let named = |name: &str| (data[name].to_string().replace('"', ""), name.to_uppercase());
        let names = ["snapshot_id", "ui_tree_revision", "capture_id"].map(named);
        let old = first["snapshot_id"].as_str().unwrap();
        let shown = |text: String| {
            let texts = names.iter().fold(text, |text, (id, name)| {
                let key = name.to_lowercase();
                text.replace(&format!("{key}={id}"), &format!("{key}={name}"))
            });
            texts.replace(old, "OLD")
        };
        parts(&last).into_iter().map(shown).collect()
    }
    const IDS: &str =
        "snapshot_id=SNAPSHOT_ID ui_tree_revision=UI_TREE_REVISION capture_id=CAPTURE_ID";
    const ROW: &str = "- [0] button \"OK\"";
    const STALE: &str = "Invalidated snapshots OLD: their element_tokens are stale.";

    let macos = [
        "<image/png>",
        &format!("window_id=9 pid=4 size=4x2 elements=1 {IDS}\n\n{ROW}\n"),
        wire::page_pending(Platform::Macos),
        STALE,
        OVERLAY_NOTE,
    ];
    assert_eq!(read_twice::<MACOS>(), macos);
    let linux = [
        &format!("window_id=9 pid=4 elements=1 walk_ms=0 size=4x2 {IDS}\n\n{ROW} @(2,1) 2x1\n"),
        wire::page_pending(Platform::Linux),
        STALE,
        "<image/png>",
        OVERLAY_NOTE,
    ];
    assert_eq!(read_twice::<LINUX>(), linux);
    let windows = [
        &format!("window_id=9 pid=4 elements=1 size=4x2 {IDS}\n\n{ROW}\n"),
        STALE,
        "<image/png>",
        OVERLAY_NOTE,
    ];
    assert_eq!(read_twice::<WINDOWS>(), windows);
}

#[test]
fn a_read_publishes_its_rows_its_image_and_what_the_window_is() {
    fn check<const OS: char>() {
        let os = Fake::<OS>::default();
        let args = json!({"full_output": true});
        let response = os.answer(args);
        assert!(response.get("isError").is_none(), "{response}");
        let mut data = response["structuredContent"].clone();
        let id = data["snapshot_id"].as_str().unwrap().to_owned();
        for (key, value) in [
            ("window_id", json!(9)),
            ("pid", json!(4)),
            ("element_count", json!(1)),
            ("elements_complete", json!(true)),
            ("truncated", json!(false)),
            ("app_name", json!("Editor")),
            ("window_title", json!("notes.txt")),
            (
                "window_bounds",
                json!({"x": 10, "y": 20, "width": 8, "height": 4}),
            ),
            ("screenshot_width", json!(4)),
            ("screenshot_height", json!(2)),
            ("screenshot_original_width", json!(8)),
            ("screenshot_original_height", json!(4)),
            ("screenshot_frame_valid", json!(true)),
            ("screenshot_mime_type", json!("image/png")),
            ("screenshot_composited", json!(true)),
        ] {
            assert_eq!(data[key].take(), value, "{key} on {OS}");
        }
        let element = &data["elements"][0];
        let shown = json!({"x": 1, "y": 1, "w": 2, "h": 1});
        assert_eq!(element["screenshot_frame"], shown);
        assert_eq!(element["element_token"], format!("{id}:0"));
        // AT-SPI reads the rows without an element by itself.
        let label = data["observations"][0]["label"].as_str();
        assert_eq!(label, (OS != LINUX).then_some("Ready"));
        assert_eq!(os.frame(), Ok(2.0));
        let timed = data["timings_ms"]["capture_attempts"][0]["backend"].as_str();
        assert_eq!(timed, (OS == MACOS).then_some("screencapturekit"));
        assert_eq!(data.get("screenshot_scale").is_some(), OS == MACOS);
    }
    check::<LINUX>();
    check::<MACOS>();
    check::<WINDOWS>();
}

/// The rows of a walk that may have read another window take no tokens and
/// no part of its text.
#[test]
fn rows_that_are_not_known_to_be_the_window_s_get_no_token() {
    let os = Fake::<LINUX>::on(Desktop {
        bound: false,
        ..Desktop::default()
    });
    let data = os.answer(json!({"full_output": true}))["structuredContent"].clone();
    assert!(data["elements"][0].get("element_token").is_none());
    assert!(data.get("snapshot_id").is_none());
    assert_eq!(data["degraded"], true);
    let reason = data["degraded_reason"].as_str().unwrap();
    assert!(reason.starts_with("accessibility_window_identity_unproven"));
}

/// Neither half waits for the other: each would block here alone.
#[test]
fn the_tree_and_the_pixels_are_read_at_the_same_time() {
    let os = Fake::<WINDOWS>::on(Desktop {
        together: Some(Barrier::new(2)),
        ..Desktop::default()
    });
    let data = os.answer(json!({}))["structuredContent"].clone();
    assert_eq!(data["element_count"], 1);
    assert_eq!(data["screenshot_width"], 4);
}

/// Only a PNG an action may name is registered.
#[test]
fn an_image_is_registered_only_when_actions_may_name_it() {
    let ended = format!("ended-{}", uuid::Uuid::new_v4());
    assert!(crate::session::fire_session_end(&ended));
    for (args, mime, registered) in [
        (json!({}), "image/png", true),
        (json!({"screenshot_format": "jpeg"}), "image/jpeg", false),
        (json!({"_observation_only": true}), "image/png", false),
        (
            json!({"display_only": true, "include_accessibility_tree": false}),
            "image/png",
            false,
        ),
        (json!({"_session_id": ended}), "image/png", false),
    ] {
        let response = Fake::<WINDOWS>::default().answer(args.clone());
        let image = parts(&response)
            .iter()
            .any(|part| *part == format!("<{mime}>"));
        assert!(image, "{args}");
        let data = &response["structuredContent"];
        assert_eq!(data.get("capture_id").is_some(), registered, "{args}");
        assert_eq!(data["screenshot_mime_type"], mime);
        assert_eq!(data["display_only"] == true, args["display_only"] == true);
    }
}

#[test]
fn a_file_replaces_the_inline_image() {
    fn check<const OS: char>() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("shot.png");
        let file = path.to_str().unwrap();
        let clean = Fake::<OS>::shooting(|| {
            Ok(WindowShot {
                overlay: Some(AgentOverlayCapture::not_present()),
                ..image()
            })
        });
        let args = json!({"include_accessibility_tree": false, "screenshot_out_file": file});
        let response = clean.answer(args);
        let written = CapturedImage::Png(std::fs::read(&path).unwrap());
        assert_eq!(written.dimensions().unwrap(), (4, 2));
        let data = &response["structuredContent"];
        assert_eq!(data["screenshot_file_path"], file);
        assert_eq!(data["agent_overlay_capture"]["status"], "not_present");
        let id = data["capture_id"].as_str().unwrap();
        // macOS says where the file is in the structured content only.
        let written = if OS == MACOS {
            String::new()
        } else {
            format!(" screenshot written to {file}")
        };
        let text = format!("window_id=9 pid=4 size=4x2{written} capture_id={id}");
        assert_eq!(parts(&response), [text]);
    }
    check::<LINUX>();
    check::<MACOS>();
    check::<WINDOWS>();
}

/// Linux ends the call when it has no image to save. The others report it
/// beside the tree.
#[test]
fn an_unsaved_image_follows_the_platform_s_choice() {
    let directory = tempfile::tempdir().unwrap();
    let args = json!({"screenshot_out_file": directory.path().join("missing/shot.png")});
    let ended = Fake::<LINUX>::default().answer(args.clone());
    assert_eq!(ended["isError"], true);
    assert!(parts(&ended)[0].starts_with("Capture error: "), "{ended}");

    let os = Fake::<MACOS>::default();
    let response = os.answer(args);
    let data = &response["structuredContent"];
    assert_eq!(data["screenshot_error"]["code"], "px_capture_unavailable");
    assert_eq!(data["screenshot_frame_valid"], false);
    assert_eq!(os.frame().unwrap_err()["reason"], "capture_failed");
}

/// The lock is checked before any byte reaches the disk, and the tree of the
/// read survives.
#[test]
fn a_locked_screen_withholds_the_image_and_keeps_the_tree() {
    use cua_driver_contract::{ToolOutput, WindowStateOutput};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("shot.png");
    let os = Fake::<LINUX>::on(Desktop {
        locked: true,
        ..Desktop::default()
    });
    let response = os.answer(json!({"screenshot_out_file": path}));
    assert!(!path.exists());
    let data = &response["structuredContent"];
    assert_eq!(data["screenshot_error"]["code"], "screen_locked");
    assert_eq!(data["screenshot_error"]["window_id"], 9);
    assert_eq!(data["screenshot_frame_valid"], false);
    assert!(data.get("screenshot_composited").is_none());
    let output: WindowStateOutput = serde_json::from_value(data.clone()).unwrap();
    output.validate().unwrap();
    assert!(output.screenshot_width.is_none());
    let text = parts(&response);
    assert!(text[0].contains("- [0] button \"OK\""), "{text:?}");
    let refusal = os.frame().unwrap_err();
    assert_eq!(refusal["capture_error_code"], "screen_locked");
}

#[test]
fn a_failed_capture_is_explained_beside_the_tree() {
    fn check<const OS: char>() -> Vec<String> {
        let os = Fake::<OS>::shooting(minimized);
        os.seed(Some(2.));
        let response = os.answer(json!({}));
        let data = &response["structuredContent"];
        // Windows has never published more than the reason.
        let error = &data["screenshot_error"];
        let reason = if OS == WINDOWS {
            error
        } else {
            &error["reason"]
        };
        assert_eq!(reason, "minimized");
        let valid = (OS != WINDOWS).then_some(&Value::Bool(false));
        assert_eq!(data.get("screenshot_frame_valid"), valid);
        assert_eq!(os.frame().unwrap_err()["reason"], "capture_failed");
        parts(&response).split_off(1)
    }
    assert!(check::<MACOS>()[0].starts_with("Screenshot unavailable (window_minimized"));
    assert_eq!(check::<LINUX>().len(), 1, "the snapshot it replaced");
    assert_eq!(check::<WINDOWS>()[1], "screenshot unavailable: minimized");
}

#[test]
fn a_read_with_neither_tree_nor_image_says_so() {
    fn answer<const OS: char>() -> Value {
        Fake::<OS>::shooting(minimized).answer(json!({"include_accessibility_tree": false}))
    }
    let macos = "No content produced (neither AX tree nor screenshot succeeded)";
    let linux = "No content produced for window_id 9: the accessibility tree was skipped \
                 (include_accessibility_tree:false) and no screenshot could be captured \
                 (minimized).";
    for (response, text) in [(answer::<MACOS>(), macos), (answer::<LINUX>(), linux)] {
        assert_eq!(response["isError"], true);
        assert_eq!(parts(&response), [text]);
        let data = &response["structuredContent"];
        assert_eq!(data["screenshot_error"]["reason"], "minimized");
        assert_eq!(data["window_title"], "notes.txt");
    }
    let windows = answer::<WINDOWS>();
    assert!(windows.get("isError").is_none());
    assert_eq!(parts(&windows), ["screenshot unavailable: minimized"]);
}

/// A provider that never answers costs the read its tree, not its image.
#[test]
fn a_walk_that_never_returns_leaves_the_image() {
    let os = Fake::<WINDOWS>::on(Desktop {
        walk_time: Duration::from_millis(900),
        ..Desktop::default()
    });
    let started = Instant::now();
    let response = os.answer(json!({"timeout_ms": 50}));
    assert!(started.elapsed() < Duration::from_millis(850));
    let data = &response["structuredContent"];
    assert_eq!(data["truncation_reason"], "timeout");
    assert_eq!(data["degraded"], true);
    assert_eq!(data["screenshot_width"], 4);
    assert!(data.get("snapshot_id").is_none());
    assert!(parts(&response)[0].contains("did not answer"));
}

/// Without an image there is nothing else to deliver, so the call ends. The
/// read is recorded either way.
#[test]
fn an_unanswered_walk_ends_the_call_only_without_an_image() {
    let os = Fake::<MACOS>::default();
    let answer = |shot: Shot| {
        let args = json!({"pid": 4, "window_id": 9, "_session_id": SESSION});
        let read =
            WindowRead::parse(&args, &OsCapabilities::MACOS, Fake::<MACOS>::WALK_LIMITS).unwrap();
        let waited = Duration::from_secs(11);
        let tree = wire::silent_tree(Platform::Macos, 9, 1_000, waited);
        let walked = Some(Walked {
            tree,
            bound: false,
            shortfall: Some(Shortfall::Unresponsive),
            unanswered: Some(waited),
        });
        let observed = Observed {
            window: WINDOW,
            walked,
            shot: Some(shot.into()),
            facts: None,
            background: None,
            timings: Timings {
                started: Instant::now(),
                preflight: Duration::ZERO,
                revalidation: Duration::ZERO,
                launch_wait: Duration::ZERO,
                walk: waited,
                capture: Duration::ZERO,
            },
        };
        finish(&os, read, observed)
    };
    assert!(answer(Ok(image())).unwrap().is_error.is_none());
    assert_eq!(os.frame(), Ok(2.0));
    let refused = answer(failed()).unwrap_err().to_string();
    assert!(refused.contains("did not return within 11 s"), "{refused}");
    assert_eq!(os.frame().unwrap_err()["reason"], "capture_failed");
}

/// A window that changed size while it was captured is captured once more.
/// Any other failure would only repeat itself.
#[test]
fn a_capture_is_retaken_once_when_it_does_not_match_the_window() {
    fn resized() -> Shot {
        Ok(WindowShot {
            extent: Extent::At(Frame::Points([0., 0., 5., 4.])),
            ..image()
        })
    }
    fn whole() -> Shot {
        Ok(image())
    }
    for (shots, taken, error) in [
        (vec![resized as fn() -> Shot, whole], 2, None),
        (vec![resized], 2, Some("px_frame_mismatch")),
        (vec![failed, whole], 1, Some("px_capture_unavailable")),
    ] {
        let os = Fake::<MACOS>::on(Desktop {
            shots,
            ..Desktop::default()
        });
        let data = os.answer(json!({}))["structuredContent"].clone();
        assert_eq!(*os.0.taken.lock().unwrap(), taken);
        assert_eq!(data["screenshot_error"]["code"].as_str(), error);
        let attempts = data["timings_ms"]["capture_attempts"].as_array().unwrap();
        assert_eq!(attempts.len(), taken);
        assert_eq!(attempts[taken - 1]["retake"] == true, taken == 2);
    }
}

#[test]
fn an_observation_only_read_leaves_the_window_s_state_alone() {
    let os = Fake::<LINUX>::default();
    let id = os.seed(Some(3.));
    let response = os.answer(json!({"_observation_only": true}));
    assert!(response["structuredContent"].get("snapshot_id").is_none());
    assert_eq!(os.frame(), Ok(3.0));
    let token = crate::element_token::token_for(id, 0);
    let args = json!({"element_token": token});
    assert!(os.0.store.resolve(4, &args).is_ok());
}

/// A screenshot-only read keeps the rows and says so.
#[test]
fn a_new_image_keeps_the_tokens_of_the_last_tree() {
    fn check<const OS: char>() {
        let os = Fake::<OS>::default();
        let id = os.seed(None);
        let args = json!({"include_accessibility_tree": false, "full_output": true});
        let response = os.answer(args);
        let sid = crate::element_token::format_snapshot_id(id);
        let data = &response["structuredContent"];
        assert_eq!(data["snapshot_id"], sid);
        assert_eq!(data["screenshot_refreshed_snapshot"], true);
        let kept = format!(
            "Screenshot only: snapshot {sid} keeps its rows, and its element_tokens ({sid}:N) stay \
             valid."
        );
        assert!(parts(&response).contains(&kept), "{response}");
    }
    check::<LINUX>();
    check::<MACOS>();
    check::<WINDOWS>();
}

/// The focused row is looked up only for a `since` read without changes.
#[test]
fn an_unchanged_read_names_the_focused_row() {
    let os = Fake::<MACOS>::default();
    let read = |args| os.answer(args)["structuredContent"].clone();
    let first = json!({"include_screenshot": false});
    assert!(read(first).get("focused_element").is_none());
    let since = read(json!({"include_screenshot": false, "since": "latest"}));
    assert_eq!(since["since_status"], "no_change");
    assert_eq!(since["focused_element"], "[0] button \"OK\"");
}

#[test]
fn a_window_the_os_does_not_vouch_for_is_not_read() {
    let os = Fake::<LINUX>::on(Desktop {
        verified: Err(WindowFault::NotFound { pid_alive: true }),
        ..Desktop::default()
    });
    let refused = os.answer(json!({}));
    assert_eq!(refused["isError"], true);
    let data = &refused["structuredContent"];
    assert_eq!(data["code"], "window_id_not_found");
    assert_eq!((&data["pid"], &data["window_id"]), (&json!(4), &json!(9)));
    assert!(os.0.walks.lock().unwrap().is_empty());
    assert_eq!(*os.0.taken.lock().unwrap(), 0);
}

/// An app may build its tree only once it is asked, so the first walk of a
/// window gets longer, unless the caller says how long.
#[test]
fn the_first_walk_of_a_window_gets_longer() {
    let os = Fake::<LINUX>::default();
    for args in [json!({"timeout_ms": 700}), json!({}), json!({})] {
        os.answer(args);
    }
    let walks = os.0.walks.lock().unwrap().clone();
    assert_eq!(walks[0], 700);
    assert_eq!(walks[2], tool_schema::resolve_timeout_ms(None));
    let os = Fake::<LINUX>::default();
    os.answer(json!({}));
    assert_eq!(
        os.0.walks.lock().unwrap()[0],
        cold_start::COLD_START_TIMEOUT_MS
    );
}

#[test]
fn a_pid_s_only_window_is_read_and_several_are_the_caller_s_choice() {
    let window = |window_id| crate::window_target::WindowTargetCandidate {
        window_id,
        transient_for: None,
        title: format!("w{window_id}"),
        app_name: None,
        is_on_screen: false,
    };
    let listed = |windows| PidWindow::Listed {
        windows,
        note: Some("Wayland hides others.".to_owned()),
    };
    assert_eq!(chosen(4, PidWindow::InUse(WindowId(7))).unwrap(), 7);
    assert_eq!(chosen(4, listed(vec![window(5)])).unwrap(), 5);
    let refused = |found| {
        let refusal = ToolResult::from(chosen(4, found).unwrap_err());
        refusal.structured_content.unwrap()
    };
    let several = refused(listed(vec![window(5), window(6)]));
    assert_eq!(several["code"], "ambiguous_window_target");
    assert_eq!(several["effect"], "refused");
    assert_eq!(several["candidates"][1]["window_id"], 6);
    let none = chosen(4, listed(Vec::new())).unwrap_err().to_string();
    assert!(none.starts_with("No windows found for pid 4."), "{none}");
    assert!(none.ends_with("Wayland hides others."), "{none}");
}

/// One cap delivers what capping to the caller's limit first and to the pixel
/// limit second would, and never more than either.
#[test]
fn an_image_holds_no_more_pixels_than_a_model_reads() {
    let delivered = |w, h, cap| {
        let edge = long_edge((w, h), cap, MODEL_PIXELS);
        capped_dimensions(w, h, edge)
    };
    for (w, h, expected) in [
        (1366, 768, (1366, 768)),
        (1920, 1080, (1429, 804)),
        (1920, 1200, (1356, 848)),
        (2560, 1440, (1429, 804)),
        (3840, 2160, (1429, 804)),
    ] {
        assert_eq!(delivered(w, h, 1568), expected, "{w}x{h}");
    }
    for cap in [0, 1, 640, 1568, 4096] {
        for w in (1..4200).step_by(97) {
            for h in (1..4200).step_by(89) {
                let (out_w, out_h) = delivered(w, h, cap);
                assert!(u64::from(out_w) * u64::from(out_h) <= MODEL_PIXELS);
                assert!(cap == 0 || out_w.max(out_h) <= cap, "{w}x{h}");
            }
        }
    }
    // A compositor preview that already fits is not encoded again: live
    // previews compare its bytes.
    assert_eq!(long_edge((640, 360), 640, MODEL_PIXELS), 640);
}

/// Read a window with a screenshot, read it again without one, then resolve
/// a click's pixels: they still refer to the image the caller holds, unless
/// the window changed size or scale in between.
#[test]
fn a_click_after_a_tree_only_read_uses_the_earlier_screenshot() {
    const SIZE: ((f64, f64), f64) = ((800., 600.), 1.);
    let limits = WalkLimits {
        max_elements: 20,
        max_depth: None,
    };
    let click = Call::parse(&json!({"pid":1,"window_id":2,"x":40,"y":30,"_session_id":"a"}));
    for platform in [Platform::Linux, Platform::Windows, Platform::Macos] {
        let store = Observations::new();
        let read = |screenshot: bool, (size, display_scale)| {
            let args = json!({
                "pid": 1, "window_id": 2, "include_screenshot": screenshot, "_session_id": "a",
            });
            let read = WindowRead::parse(&args, &OsCapabilities::of(platform), limits).unwrap();
            let scale = read.should_capture.then_some(2.);
            let geometry = Some(WindowGeometry::new(size, display_scale));
            let frame = FrameUpdate::of_read(scale, None, geometry);
            let rows = Rows::Replace(Payload(vec![1]));
            store.record_read(1, 2, read.call.session(), rows, frame);
        };
        let resolve = || store.screenshot_scale(1, Some(2), &click);
        for changed in [((900., 600.), 1.), ((800., 600.), 2.)] {
            read(true, SIZE);
            read(false, SIZE);
            assert_eq!(resolve().unwrap(), 2., "{platform:?}");
            read(false, changed);
            let refused = ToolResult::from(resolve().unwrap_err())
                .structured_content
                .unwrap();
            assert_eq!(refused["code"], "screenshot_context_missing");
            assert_eq!(refused["reason"], "window_resized");
            assert_eq!(refused["effect"], "refused");
        }
    }
}

#[test]
fn a_window_read_refuses_options_that_do_not_go_together() {
    let limits = WalkLimits {
        max_elements: 20,
        max_depth: None,
    };
    for platform in [Platform::Linux, Platform::Windows, Platform::Macos] {
        let mut args = json!({
            "pid": 1, "window_id": 2,
            "include_accessibility_tree": false, "include_screenshot": false,
        });
        assert!(WindowRead::parse(&args, &OsCapabilities::of(platform), limits).is_err());
        args["screenshot_out_file"] = json!("shot.png");
        let read = WindowRead::parse(&args, &OsCapabilities::of(platform), limits).unwrap();
        assert!(read.should_capture);
        // Only the macOS capture has a deadline to get wrong.
        args["capture_timeout_ms"] = json!(499);
        let parsed = WindowRead::parse(&args, &OsCapabilities::of(platform), limits);
        let refused = parsed
            .err()
            .map(|r| r.structured_content.unwrap()["code"].clone());
        let expected = (platform == Platform::Macos).then(|| json!("invalid_arguments"));
        assert_eq!(refused, expected, "{platform:?}");
        args["display_only"] = json!(true);
        args["include_accessibility_tree"] = json!(true);
        args["capture_timeout_ms"] = json!(500);
        assert!(WindowRead::parse(&args, &OsCapabilities::of(platform), limits).is_err());
    }
}
