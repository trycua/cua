// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The window read from the native observation to the wire, on a backend that
//! has no desktop. `OS` picks whose response layout is used.

use super::*;
use crate::{
    browser::platform::BrowserPlatform,
    image_utils::RgbaFrame,
    observations::Observations,
    os_backend::*,
    recording::{EvidenceSource, StateCaptureBudget},
    screen_lock::{admit, LockScope, LockState},
    snapshot_test_support::Payload,
    tool::Tool,
};
use async_trait::async_trait;
use cua_driver_contract::SetWindowFrameInput;
use std::sync::{Arc, Mutex};

const LINUX: char = 'l';
const MACOS: char = 'm';
const WINDOWS: char = 'w';

type Raw = RawWindowObservation<Payload>;

#[derive(Default)]
struct Desktop {
    store: Observations<Payload>,
    /// What the next `observe` returns.
    observed: Mutex<Option<Result<Raw, Refusal>>>,
    /// The PNG each image was admitted with, `None` for admission only.
    admitted: Mutex<Vec<Option<Vec<u8>>>>,
    locked: bool,
}

#[derive(Clone, Default)]
struct Fake<const OS: char>(Arc<Desktop>);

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
    async fn observe(&self, _: &WindowRead) -> Result<Raw, Refusal> {
        self.0.observed.lock().unwrap().take().unwrap()
    }
    fn publish_window(
        &self,
        _: &Call,
        window: WindowTarget,
        png: Option<Vec<u8>>,
        _: FrameSize,
    ) -> Result<ScreenshotPublish<Option<String>>, Refusal> {
        assert_eq!(window, WINDOW);
        if self.0.locked {
            let state = LockState::Locked("the screen is locked".into());
            let error = admit(LockScope::Capture, &state, None).unwrap_err();
            return Ok(ScreenshotPublish::WithheldLocked(error));
        }
        let id = png.is_some().then(|| "cap_1".to_owned());
        self.0.admitted.lock().unwrap().push(png);
        Ok(ScreenshotPublish::Published(id))
    }
    fn undelivered(&self, _: WindowTarget, error: anyhow::Error) -> Result<FrameFailure, Refusal> {
        match Self::PLATFORM {
            Platform::Macos => Ok(failure(&error.to_string())),
            _ => Err(Refusal::failed(format!("Error: {error}"))),
        }
    }

    fn processes(&self) -> &dyn BrowserPlatform {
        unimplemented!()
    }
    fn applications(&self) -> AppList {
        unimplemented!()
    }
    async fn launch(&self, _: Launch) -> Result<Answer, Refusal> {
        unimplemented!()
    }
    async fn kill(&self, _: u32) -> Result<Answer, Refusal> {
        unimplemented!()
    }
    fn windows(&self, _: WindowFilter) -> Result<WindowList, Refusal> {
        unimplemented!()
    }
    async fn activate(&self, _: ActivateWindow) -> Result<Answer, Refusal> {
        unimplemented!()
    }
    fn set_frame(&self, _: SetWindowFrameInput) -> Result<FrameReadback, String> {
        unimplemented!()
    }
    async fn menu(&self, _: Menu) -> Result<DeliveryOutcome, Refusal> {
        unimplemented!()
    }
    fn capture(
        &self,
        _: Option<&str>,
        _: Option<u32>,
        _: ScreenshotEncoding,
    ) -> Result<DesktopImage, Refusal> {
        unimplemented!()
    }
    fn publish_desktop(
        &self,
        _: &Call,
        _: Vec<u8>,
        _: (u32, u32),
        _: (u32, u32),
    ) -> Result<Option<String>, Refusal> {
        unimplemented!()
    }
    async fn display_info(&self) -> Result<Display, Refusal> {
        unimplemented!()
    }
    async fn pointer_location(&self) -> Result<Answer, Refusal> {
        unimplemented!()
    }
    async fn cursor(&self, _: CursorCommand) -> Result<Answer, Refusal> {
        unimplemented!()
    }
    async fn click(&self, _: Input<Self, Click>) -> Result<DeliveryOutcome, Refusal> {
        unimplemented!()
    }
    async fn hover(&self, _: Hover) -> Result<DeliveryOutcome, Refusal> {
        unimplemented!()
    }
    async fn drag(&self, _: Drag) -> Result<DeliveryOutcome, Refusal> {
        unimplemented!()
    }
    async fn scroll(&self, _: Input<Self, Scroll>) -> Result<DeliveryOutcome, Refusal> {
        unimplemented!()
    }
    async fn press_key(&self, _: Input<Self, Key>) -> Result<DeliveryOutcome, Refusal> {
        unimplemented!()
    }
    async fn type_text(&self, _: Input<Self, Text>) -> Result<DeliveryOutcome, Refusal> {
        unimplemented!()
    }
    async fn set_value(&self, _: Input<Self, String>) -> Result<DeliveryOutcome, Refusal> {
        unimplemented!()
    }
}

const WINDOW: WindowTarget = WindowTarget {
    pid: Pid(4),
    window: WindowId(9),
};

impl<const OS: char> Fake<OS> {
    fn locked() -> Self {
        Self(Arc::new(Desktop {
            locked: true,
            ..Default::default()
        }))
    }

    /// Finish `raw` as the answer to a read with `args`.
    fn answer(&self, args: Value, raw: Raw) -> Result<Value, Refusal> {
        finish(self, self.read(args), raw).map(|result| serde_json::to_value(result).unwrap())
    }

    fn read(&self, mut args: Value) -> WindowRead {
        args["pid"] = json!(4);
        args["window_id"] = json!(9);
        WindowRead::parse(&args, Self::PLATFORM, Self::WALK_LIMITS).unwrap()
    }

    fn admitted(&self) -> Vec<Option<Vec<u8>>> {
        std::mem::take(&mut self.0.admitted.lock().unwrap())
    }

    /// What a pixel action in `session` is told about the window's image.
    fn frame(&self, session: Option<&str>) -> Result<f64, Value> {
        self.0
            .store
            .screenshot_context(4, Some(9), session)
            .map(|context| context.scale)
            .map_err(|refusal| refusal.structured_content.unwrap())
    }
}

/// Two rows, one of them actionable, whose tree is the text `one\n`.
struct Rows2;

impl NativeTree for Rows2 {
    fn rows(&self) -> Box<dyn Iterator<Item = Node<'_>> + '_> {
        let button = Node {
            index: Some(0),
            role: "button",
            label: Some("OK"),
            ..Default::default()
        };
        let label = Node {
            role: "label",
            label: Some("Ready"),
            ..Default::default()
        };
        Box::new([button, label].into_iter())
    }
    fn place(
        &mut self,
        rows: &mut Projection<'_>,
        markdown: &mut String,
        image: Option<FrameSize>,
        fields: &mut Value,
    ) {
        if let Some(image) = image {
            rows.elements[0]["screenshot_frame"] = json!({ "w": image.delivered_scale() });
            markdown.push_str("placed\n");
            fields["placed"] = json!(true);
        }
    }
    fn focused(&self) -> Option<String> {
        Some("[0] button \"OK\"".to_owned())
    }
}

fn tree(note: Option<&str>) -> RawTree {
    RawTree {
        nodes: Box::new(Rows2),
        markdown: "- [0] button \"OK\"\n".to_owned(),
        preamble: "\nwarning\n\n".to_owned(),
        complete: true,
        note: note.map(str::to_owned),
    }
}

/// An 8x4 capture that is delivered at half size.
fn image() -> CapturedFrame {
    CapturedFrame {
        image: CapturedImage::Rgba(RgbaFrame {
            width: 8,
            height: 4,
            rgba: vec![0x5a; 8 * 4 * 4],
        }),
        original: (8, 4),
        max_dimension: 4,
        valid: true,
        overlay: None,
        metadata: json!({ "screenshot_composited": true }),
    }
}

fn failure(reason: &str) -> FrameFailure {
    FrameFailure {
        code: "px_capture_unavailable".into(),
        timed_out: true,
        error: json!({ "code": "px_capture_unavailable", "reason": reason }),
        note: Some(format!("screenshot unavailable: {reason}")),
    }
}

fn raw() -> Raw {
    RawWindowObservation {
        geometry: Some(WindowGeometry::new((8., 4.), 1.)),
        metadata: json!({ "window_title": "Editor" }),
        ..RawWindowObservation::new(WINDOW)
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

fn unclean() -> AgentOverlayCapture {
    AgentOverlayCapture::not_excluded("no repaint")
}

const OVERLAY_NOTE: &str =
    "the Driver's agent cursor overlay may appear in this image (no repaint)";

/// The order of the parts, and the text of each, is what hosts read. The first
/// read of a window has one snapshot, so the second names what it replaced.
#[test]
fn each_platform_keeps_its_response_layout() {
    fn read_twice<const OS: char>() -> (Vec<String>, String, String) {
        let os = Fake::<OS>::default();
        let mut ids = Vec::new();
        let mut last = Value::Null;
        for _ in 0..2 {
            last = os
                .answer(
                    json!({ "full_output": true }),
                    Raw {
                        rows: Rows::Replace(Payload(vec![1])),
                        tree: Some(tree(Some("still loading"))),
                        frame: RawFrame::Captured(CapturedFrame {
                            overlay: Some(unclean()),
                            ..image()
                        }),
                        notes: vec!["a dialog is open".to_owned()],
                        ..raw()
                    },
                )
                .unwrap();
            let data = &last["structuredContent"];
            ids.push(data["snapshot_id"].as_str().unwrap().to_owned());
        }
        assert_eq!(
            last["structuredContent"]["invalidated_snapshot_ids"],
            json!([ids[0]])
        );
        let revision = &last["structuredContent"]["ui_tree_revision"];
        let revision = format!("ui_tree_revision={revision}");
        let texts = parts(&last).into_iter();
        let texts = texts.map(|text| text.replace(&revision, "ui_tree_revision=R"));
        (texts.collect(), ids.remove(1), ids.remove(0))
    }
    let tree = |size_first: bool, id: &str| {
        let (before, after) = if size_first {
            (" size=4x2", "")
        } else {
            ("", " size=4x2")
        };
        format!(
            "window_id=9 pid=4{before} elements=1{after} snapshot_id={id} ui_tree_revision=R \
             capture_id=cap_1\nwarning\n\n- [0] button \"OK\"\nplaced\n"
        )
    };
    let stale = |id: &str| format!("Invalidated snapshots {id}: their element_tokens are stale.");

    let (macos, id, old) = read_twice::<MACOS>();
    let expected = [
        "<image/png>",
        &tree(true, &id),
        "still loading",
        &stale(&old),
        OVERLAY_NOTE,
        "a dialog is open",
    ];
    assert_eq!(macos, expected);
    for (response, id, old) in [read_twice::<LINUX>(), read_twice::<WINDOWS>()] {
        let expected = [
            &tree(false, &id),
            "still loading",
            &stale(&old),
            "<image/png>",
            OVERLAY_NOTE,
            "a dialog is open",
        ];
        assert_eq!(response, expected);
    }
}

#[test]
fn a_read_publishes_its_rows_image_and_native_fields() {
    fn check<const OS: char>() {
        let os = Fake::<OS>::default();
        let response = os
            .answer(
                json!({ "full_output": true, "_session_id": "fields" }),
                Raw {
                    rows: Rows::Replace(Payload(vec![1])),
                    tree: Some(tree(None)),
                    frame: RawFrame::Captured(CapturedFrame {
                        overlay: Some(AgentOverlayCapture::not_present()),
                        ..image()
                    }),
                    report: Some(Box::new(|out, delivered| {
                        out["report"] = json!(delivered.image.unwrap().delivered);
                    })),
                    ..raw()
                },
            )
            .unwrap();
        assert!(response.get("isError").is_none(), "{response}");
        let mut data = response["structuredContent"].clone();
        let id = data["snapshot_id"].as_str().unwrap().to_owned();
        for (key, value) in [
            ("window_id", json!(9)),
            ("pid", json!(4)),
            ("element_count", json!(1)),
            ("elements_complete", json!(true)),
            ("tree_markdown", json!("- [0] button \"OK\"\nplaced\n")),
            ("placed", json!(true)),
            ("window_title", json!("Editor")),
            ("report", json!([4, 2])),
            ("screenshot_width", json!(4)),
            ("screenshot_height", json!(2)),
            ("screenshot_original_width", json!(8)),
            ("screenshot_original_height", json!(4)),
            ("screenshot_frame_valid", json!(true)),
            ("screenshot_mime_type", json!("image/png")),
            ("screenshot_composited", json!(true)),
            ("capture_id", json!("cap_1")),
        ] {
            assert_eq!(
                data[key].take(),
                value,
                "{key} on {:?}",
                Fake::<OS>::PLATFORM
            );
        }
        let element = &data["elements"][0];
        assert_eq!(element["screenshot_frame"], json!({ "w": 0.5 }));
        assert_eq!(element["element_token"], format!("{id}:0"));
        assert_eq!(data["observations"][0]["label"], "Ready");
        // A clean overlay report needs no note.
        assert_eq!(data["agent_overlay_capture"]["status"], "not_present");
        assert_eq!(response["content"].as_array().unwrap().len(), 2);
        assert_eq!(os.frame(Some("fields")), Ok(2.0));
    }
    check::<LINUX>();
    check::<MACOS>();
    check::<WINDOWS>();
}

/// Only a PNG an action may name is registered, and it is the very image the
/// caller receives. Every other image is still admitted.
#[test]
fn an_image_is_registered_only_when_actions_may_name_it() {
    let ended = format!("ended-{}", uuid::Uuid::new_v4());
    assert!(crate::session::fire_session_end(&ended));
    for (args, mime, registered) in [
        (json!({}), "image/png", true),
        (json!({ "screenshot_format": "jpeg" }), "image/jpeg", false),
        (json!({ "_observation_only": true }), "image/png", false),
        (
            json!({ "display_only": true, "include_accessibility_tree": false }),
            "image/png",
            false,
        ),
        (json!({ "_session_id": ended }), "image/png", false),
    ] {
        let os = Fake::<WINDOWS>::default();
        let response = os
            .answer(
                args.clone(),
                Raw {
                    frame: RawFrame::Captured(image()),
                    ..raw()
                },
            )
            .unwrap();
        let part = &response["content"][0];
        assert_eq!(part["mimeType"], mime, "{args}");
        let delivered = STANDARD.decode(part["data"].as_str().unwrap()).unwrap();
        let expected = registered.then(|| delivered.clone());
        assert_eq!(os.admitted(), [expected], "{args}");
        let data = &response["structuredContent"];
        assert_eq!(data.get("capture_id").is_some(), registered, "{args}");
        assert_eq!(data["screenshot_mime_type"], mime);
        assert_eq!(data["display_only"] == true, args["display_only"] == true);
    }
}

#[test]
fn a_file_holds_the_registered_bytes_and_replaces_the_inline_image() {
    fn check<const OS: char>() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("shot.png");
        let file = path.to_str().unwrap();
        let os = Fake::<OS>::default();
        let args = json!({ "include_accessibility_tree": false, "screenshot_out_file": file });
        let raw = Raw {
            frame: RawFrame::Captured(image()),
            ..raw()
        };
        let response = os.answer(args, raw).unwrap();
        assert_eq!(os.admitted(), [Some(std::fs::read(&path).unwrap())]);
        let data = &response["structuredContent"];
        assert_eq!(data["screenshot_file_path"], file);
        assert_eq!(data["capture_id"], "cap_1");
        // macOS says where the file is in the structured content only.
        let text = match OS {
            MACOS => "window_id=9 pid=4 size=4x2 capture_id=cap_1".to_owned(),
            _ => {
                format!("window_id=9 pid=4 size=4x2 screenshot written to {file} capture_id=cap_1")
            }
        };
        assert_eq!(parts(&response), [text]);
    }
    check::<LINUX>();
    check::<MACOS>();
    check::<WINDOWS>();
}

/// macOS reports an image it could not save beside the tree. The others end
/// the call.
#[test]
fn an_unsaved_image_follows_the_platform_s_choice() {
    let directory = tempfile::tempdir().unwrap();
    let args = json!({ "screenshot_out_file": directory.path().join("missing/shot.png") });
    let raw = || Raw {
        rows: Rows::Replace(Payload(vec![1])),
        tree: Some(tree(None)),
        frame: RawFrame::Captured(image()),
        ..raw()
    };
    let windows = Fake::<WINDOWS>::default();
    let ended = windows.answer(args.clone(), raw()).unwrap_err();
    assert!(ended.to_string().starts_with("Error: "), "{ended}");
    assert!(matches!(ended, Refusal::Failed(_)));

    let os = Fake::<MACOS>::default();
    let response = os.answer(args, raw()).unwrap();
    let data = &response["structuredContent"];
    assert_eq!(data["screenshot_error"]["code"], "px_capture_unavailable");
    assert_eq!(data["screenshot_frame_valid"], false);
    assert!(data.get("capture_id").is_none());
    assert_eq!(os.frame(None).unwrap_err()["reason"], "capture_failed");
}

/// The lock is checked before any byte reaches the disk, and the tree of the
/// read survives.
#[test]
fn a_locked_screen_withholds_the_image_and_keeps_the_tree() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("shot.png");
    let os = Fake::<LINUX>::locked();
    let response = os
        .answer(
            json!({ "screenshot_out_file": path }),
            Raw {
                rows: Rows::Replace(Payload(vec![1])),
                tree: Some(tree(None)),
                frame: RawFrame::Captured(image()),
                ..raw()
            },
        )
        .unwrap();
    assert!(!path.exists());
    let data = &response["structuredContent"];
    assert_eq!(data["screenshot_error"]["code"], "screen_locked");
    assert_eq!(data["screenshot_error"]["window_id"], 9);
    assert_eq!(data["screenshot_frame_valid"], false);
    assert!(data.get("screenshot_width").is_none());
    assert!(data.get("screenshot_composited").is_none());
    let text = parts(&response);
    assert!(text[0].contains("- [0] button \"OK\""), "{text:?}");
    let refusal = os.frame(None).unwrap_err();
    assert_eq!(refusal["capture_error_code"], "screen_locked");
}

#[test]
fn a_failed_capture_is_explained_beside_the_tree() {
    fn check<const OS: char>() -> Vec<String> {
        let os = Fake::<OS>::default();
        os.0.store
            .publish_for_session(4, 9, Payload(vec![1]), None, Some(2.));
        let response = os
            .answer(
                json!({ "full_output": true }),
                Raw {
                    rows: Rows::Retire,
                    tree: Some(tree(None)),
                    frame: RawFrame::Failed(failure("minimized")),
                    ..raw()
                },
            )
            .unwrap();
        let data = &response["structuredContent"];
        assert_eq!(data["screenshot_error"]["reason"], "minimized");
        // Windows has never published the flag for a failed capture.
        let valid = (OS != WINDOWS).then_some(&Value::Bool(false));
        assert_eq!(data.get("screenshot_frame_valid"), valid);
        assert!(data["elements"][0].get("element_token").is_none());
        let refusal = os.frame(None).unwrap_err();
        assert_eq!(refusal["reason"], "capture_failed");
        assert_eq!(refusal["capture_timed_out"], true);
        parts(&response).split_off(1)
    }
    let note = "screenshot unavailable: minimized";
    let [macos, linux, windows] = [check::<MACOS>(), check::<LINUX>(), check::<WINDOWS>()];
    for after in [&macos, &linux, &windows] {
        assert_eq!(after.len(), 2);
        assert_eq!(after.iter().filter(|text| *text == note).count(), 1);
    }
    assert_eq!(macos[0], note);
    assert_eq!((&linux[1][..], &windows[1][..]), (note, note));
}

#[test]
fn a_read_with_neither_tree_nor_image_says_so() {
    fn answer<const OS: char>() -> Value {
        Fake::<OS>::default()
            .answer(
                json!({ "include_accessibility_tree": false }),
                Raw {
                    frame: RawFrame::Failed(failure("minimized")),
                    report: Some(Box::new(|out, delivered| {
                        out["delivered"] = json!(delivered.image.is_some());
                    })),
                    ..raw()
                },
            )
            .unwrap()
    }
    let error = "No content produced for window_id 9: the accessibility tree was skipped \
                 (include_accessibility_tree:false) and no screenshot could be captured (minimized).";
    for (response, text) in [
        (
            answer::<MACOS>(),
            "No content produced (neither AX tree nor screenshot succeeded)",
        ),
        (answer::<LINUX>(), error),
    ] {
        assert_eq!(response["isError"], true);
        assert_eq!(parts(&response), [text]);
        let data = &response["structuredContent"];
        assert_eq!(data["screenshot_error"]["reason"], "minimized");
        assert_eq!(data["delivered"], false);
        assert_eq!(data["window_title"], "Editor");
    }
    let windows = answer::<WINDOWS>();
    assert!(windows.get("isError").is_none());
    assert_eq!(parts(&windows), ["screenshot unavailable: minimized"]);
}

/// A walk that never returned ends the call only when there is no image, and
/// the read is recorded either way.
#[test]
fn an_unanswered_walk_counts_only_without_an_image() {
    let unanswered = |frame| Raw {
        rows: Rows::Retire,
        tree: Some(tree(None)),
        frame,
        unanswered: Some("the walk did not return".to_owned()),
        ..raw()
    };
    let os = Fake::<MACOS>::default();
    let seeded = os.answer(json!({}), unanswered(RawFrame::Captured(image())));
    assert!(seeded.unwrap().get("isError").is_none());
    assert_eq!(os.frame(None), Ok(2.0));

    let refused = os.answer(json!({}), unanswered(RawFrame::Failed(failure("busy"))));
    let refused = refused.unwrap_err();
    assert!(matches!(refused, Refusal::Failed(_)));
    assert_eq!(refused.to_string(), "the walk did not return");
    assert_eq!(os.frame(None).unwrap_err()["reason"], "capture_failed");
}

#[test]
fn an_observation_only_read_leaves_the_window_s_state_alone() {
    let os = Fake::<LINUX>::default();
    let (id, _) =
        os.0.store
            .publish_for_session(4, 9, Payload(vec![1]), None, Some(3.))
            .unwrap();
    let response = os
        .answer(
            json!({ "_observation_only": true }),
            Raw {
                rows: Rows::Replace(Payload(vec![5])),
                tree: Some(tree(None)),
                frame: RawFrame::Captured(image()),
                ..raw()
            },
        )
        .unwrap();
    assert!(response["structuredContent"].get("snapshot_id").is_none());
    assert_eq!(os.frame(None), Ok(3.0));
    let token = crate::element_token::token_for(id, 0);
    let args = json!({ "element_token": token });
    assert!(os.0.store.resolve(4, &args).is_ok());
}

/// A screenshot-only read keeps the rows and says so.
#[test]
fn a_new_image_keeps_the_tokens_of_the_last_tree() {
    fn check<const OS: char>() -> Vec<String> {
        let os = Fake::<OS>::default();
        let rows = Payload(vec![1]);
        let (id, _) =
            os.0.store
                .publish_for_session(4, 9, rows, None, None)
                .unwrap();
        let raw = Raw {
            frame: RawFrame::Captured(image()),
            ..raw()
        };
        let response = os
            .answer(
                json!({ "include_accessibility_tree": false, "full_output": true }),
                raw,
            )
            .unwrap();
        let sid = crate::element_token::format_snapshot_id(id);
        let data = &response["structuredContent"];
        assert_eq!(data["snapshot_id"], sid);
        assert_eq!(data["screenshot_refreshed_snapshot"], true);
        let note = format!(
            "Screenshot only: snapshot {sid} keeps its rows, and its element_tokens ({sid}:N) stay \
             valid."
        );
        let texts = parts(&response).into_iter();
        texts
            .map(|text| text.replace(&note, "kept").replace(&sid, "sid"))
            .collect()
    }
    let macos_text = "window_id=9 pid=4 size=4x2 snapshot_id=sid capture_id=cap_1";
    assert_eq!(check::<MACOS>(), ["<image/png>", macos_text, "kept"]);
    assert_eq!(check::<LINUX>(), ["kept", "<image/png>"]);
    assert_eq!(check::<WINDOWS>(), ["kept", "<image/png>"]);
}

/// The focused row is looked up only for a `since` read without changes.
#[test]
fn an_unchanged_read_names_the_focused_row() {
    let os = Fake::<MACOS>::default();
    let read = |args| {
        let raw = Raw {
            rows: Rows::Replace(Payload(vec![1])),
            tree: Some(tree(None)),
            ..raw()
        };
        os.answer(args, raw).unwrap()["structuredContent"].clone()
    };
    let first = json!({ "include_screenshot": false });
    assert!(read(first).get("focused_element").is_none());
    let since = read(json!({ "include_screenshot": false, "since": "latest" }));
    assert_eq!(since["since_status"], "no_change");
    assert_eq!(since["focused_element"], "[0] button \"OK\"");
}

/// The registered tool reaches the same pipeline, and publishes what native
/// code refused. `refusal.rs` covers the envelope itself.
#[tokio::test]
async fn the_tool_answers_through_the_pipeline() {
    let os = Fake::<LINUX>::default();
    let tool = DesktopTool::new(os.clone(), Operation::Window);
    let read = Raw {
        tree: Some(tree(None)),
        ..raw()
    };
    for (observed, field, value) in [
        (Ok(read), "window_title", "Editor"),
        (
            Err(Refusal::other("window_gone", "gone", json!({}))),
            "code",
            "window_gone",
        ),
    ] {
        let refused = observed.is_err();
        *os.0.observed.lock().unwrap() = Some(observed);
        let answer = tool.invoke(json!({ "pid": 4, "window_id": 9 })).await;
        assert_eq!(answer.is_error == Some(true), refused);
        assert_eq!(answer.structured_content.unwrap()[field], value);
    }
}
