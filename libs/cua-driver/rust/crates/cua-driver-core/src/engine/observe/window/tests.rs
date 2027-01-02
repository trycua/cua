// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Window reads from the arguments to the wire, on a backend that has no
//! desktop. `OS` picks whose response layout is used.

use super::*;
use crate::{
    accessibility::{Frame, Node, TreeText},
    action_record::ActionTransport,
    capture_runtime::CaptureService,
    image_utils::RgbaFrame,
    observations::{Observations, ReadLog},
    os::*,
    recording::{EvidenceSource, StateCaptureBudget},
    screen_lock::{admit, LockScope, LockState},
    snapshot_test_support::Payload,
    walk_budget::WalkOutcome,
    wire::Operation,
};
use crate::{protocol::ToolResult, walk_defaults::WalkLimits};
use async_trait::async_trait;
use cua_driver_contract::{AgentOverlayCapture, Platform};
use serde_json::{json, Value};
use std::sync::{Barrier, Mutex};

mod native_browser;
mod text_only;

const LINUX: char = 'l';
const MACOS: char = 'm';
const WINDOWS: char = 'w';

const WINDOW: WindowTarget = WindowTarget {
    pid: Pid(4),
    window: WindowId(9),
};

/// The caller of every read here that names no other.
const SESSION: &str = "reader";

type Shot = Result<WindowShot, Refusal>;
type CaptureRecordingHook = Arc<dyn Fn(&ShotRecorder) -> ShotRead + Send + Sync>;

pub(crate) struct Desktop {
    browser: Option<native_browser::Fixture>,
    pub generation: std::sync::atomic::AtomicU64,
    pub displays: Mutex<Display>,
    /// The on-screen windows, for hit tests of desktop input.
    pub windows: Mutex<Vec<WindowRecord>>,
    /// The window system cannot list what is on screen.
    pub inventory_fails: std::sync::atomic::AtomicBool,
    /// Who has the keyboard, when it is not the vault of pid 4.
    pub focused: Mutex<Option<u32>>,
    /// No process can be identified.
    pub anonymous: std::sync::atomic::AtomicBool,
    /// The pids [`Os::terminate`] ended.
    pub ended: Mutex<Vec<u32>>,
    locked: bool,
    session_locked: std::sync::atomic::AtomicBool,
    verified: bool,
    /// What captures give in turn. The last one repeats.
    shots: Vec<fn() -> Shot>,
    /// Optional custom hook for `capture_window_recording` (used to emit
    /// incremental attempts before blocking past the outer timeout).
    capture_recording: Option<CaptureRecordingHook>,
    taken: Mutex<usize>,
    /// The timeout of each walk.
    walks: Mutex<Vec<u64>>,
    walk_time: Duration,
    page_pending: bool,
    bound: bool,
    /// Both halves of a read wait here for each other.
    together: Option<Barrier>,
    /// What input does, in the tests of `engine::act`.
    pub acts: crate::engine::act::tests::Acts,
}

impl Default for Desktop {
    fn default() -> Self {
        Self {
            browser: None,
            generation: Default::default(),
            displays: Mutex::new(Display {
                width: 8,
                height: 4,
                unit: "points",
                scale: 1.,
                monitors: None,
            }),
            windows: Default::default(),
            inventory_fails: Default::default(),
            focused: Default::default(),
            anonymous: Default::default(),
            ended: Default::default(),
            locked: false,
            session_locked: Default::default(),
            verified: true,
            shots: vec![|| Ok(image())],
            capture_recording: None,
            taken: Mutex::default(),
            walks: Mutex::default(),
            walk_time: Duration::ZERO,
            page_pending: false,
            bound: true,
            together: None,
            acts: Default::default(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Fake<const OS: char>(
    pub Arc<Desktop>,
    Arc<Observations<Payload>>,
    Arc<CaptureService>,
);

impl<const OS: char> Default for Fake<OS> {
    fn default() -> Self {
        Self::on(Desktop::default())
    }
}

impl<const OS: char> EvidenceSource for Fake<OS> {
    fn screenshot(&self, window: Option<u64>, pid: Option<i64>) -> Result<RgbaFrame, &'static str> {
        if (window, pid) != (Some(9), Some(4)) || self.snapshots().revision((4, 9)).is_none() {
            return Err(crate::recording::TARGET_UNAVAILABLE);
        }
        Ok(image().pixels.image)
    }
    fn app_state(&self, _: Option<u64>, _: Option<i64>, _: StateCaptureBudget) -> Option<Vec<u8>> {
        self.snapshots().revision((4, 9))?;
        Some(br#"{"element_count":1}"#.to_vec())
    }
    fn element(
        &self,
        address: crate::recording::ElementAddress<'_>,
        click: bool,
    ) -> Option<(u64, Option<(f64, f64)>)> {
        crate::recording::recorded_element(
            self.snapshots(),
            address,
            click && self.0.acts.semantic_click.is_none(),
            |_, _, row| Some((row as f64, 3.0)),
        )
    }
    fn pixel_point(&self, _: Option<u64>, _: Option<i64>, x: f64, y: f64) -> Option<(f64, f64)> {
        // The recorded image starts one pixel to the left of the window.
        self.snapshots().revision((4, 9))?;
        Some((x + 1.0, y))
    }
}

#[async_trait]
impl<const OS: char> Os for Fake<OS> {
    const FRAME_ROUTE: ActionTransport = ActionTransport::MacosAxWindowFrame;
    fn capabilities(&self) -> OsCapabilities {
        OsCapabilities::of(Self::PLATFORM)
    }
    const PLATFORM: Platform = match OS {
        LINUX => Platform::Linux,
        MACOS | 'M' => Platform::Macos,
        _ => Platform::Windows,
    };
    const TARGETS: Option<crate::window_target::TargetResolver> = if OS == 'M' {
        Some(crate::window_target::TargetResolver::new(|_| {
            vec![crate::window_target::WindowTargetCandidate {
                window_id: 8_675_434,
                transient_for: None,
                title: "notes.txt".into(),
                app_name: Some("Editor".into()),
                is_on_screen: true,
            }]
        }))
    } else {
        None
    };
    const WALK_LIMITS: WalkLimits = WalkLimits {
        max_elements: 20,
        max_depth: None,
    };
    fn independent_window_input(&self, _: crate::os::WindowInput) -> bool {
        Self::PLATFORM == Platform::Windows
    }
    fn window_turn(&self, window_id: u64) -> Option<u64> {
        (Self::PLATFORM == Platform::Windows).then_some(window_id)
    }
    type Snapshot = Payload;
    fn bind(&self, store: Arc<Observations<Payload>>, captures: Arc<CaptureService>) -> Self {
        Self(self.0.clone(), store, captures)
    }
    fn snapshots(&self) -> &Observations<Payload> {
        &self.1
    }
    type Window = WindowTarget;
    const PROBES: WindowProbes<Self::Window> = WindowProbes {
        process_instance: |_| Some(1),
        ..WindowProbes::NONE
    };
    fn verify_window(&self, target: WindowTarget) -> Result<WindowTarget, Refusal> {
        let missing = || Refusal::new(RefusalCode::WindowNotFound, "no such window");
        self.0.verified.then_some(target).ok_or_else(missing)
    }
    fn walk_tree(&self, _: &WindowTarget, walk: &TreeWalk) -> RawTree<Payload> {
        self.0.meet();
        self.0.walks.lock().unwrap().push(walk.timeout_ms);
        std::thread::sleep(self.0.walk_time);
        RawTree {
            nodes: TreeRows::fixed(two_rows(), Some(0)),
            snapshot: self.0.bound.then(|| Payload(vec![1])),
            text: self.tree_text(),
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
            backend: "backend",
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
    fn capture_window_recording(
        &self,
        window: &WindowTarget,
        request: ShotRequest,
        recorder: &ShotRecorder,
    ) -> ShotRead {
        if let Some(hook) = &self.0.capture_recording {
            return hook(recorder);
        }
        let read = self.capture_window(window, request);
        for attempt in &read.attempts {
            recorder.record(attempt.clone());
        }
        read
    }
    fn window_facts(&self, _: &WindowTarget) -> Result<WindowFacts, Refusal> {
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
    fn image_limits(&self, _: Option<&str>) -> ImageLimits {
        ImageLimits {
            window: 4,
            desktop: 0,
        }
    }
    fn window_action_size(&self, _: WindowTarget) -> Result<(u32, u32), Refusal> {
        Ok((8, 4))
    }
    fn captures(&self) -> Option<&CaptureService> {
        Some(&self.2)
    }
    fn lock_state(&self) -> LockState {
        if self
            .0
            .session_locked
            .load(std::sync::atomic::Ordering::Acquire)
        {
            LockState::Locked("fixture locked".into())
        } else {
            LockState::Unlocked
        }
    }
    fn admit_capture(&self) -> anyhow::Result<()> {
        let state = LockState::Locked("the screen is locked".into());
        match self.0.locked {
            true => admit(LockScope::Capture, &state, None),
            false => Ok(()),
        }
    }

    async fn processes(&self, pid: i64) -> Option<crate::browser::ProcessFingerprint> {
        let anonymous = self.0.anonymous.load(std::sync::atomic::Ordering::Acquire);
        (!anonymous).then(|| crate::browser::ProcessFingerprint {
            pid,
            start_time: Some(self.0.generation.load(std::sync::atomic::Ordering::Acquire)),
            executable: None,
        })
    }
    fn applications(&self) -> AppList {
        assert!(self.0.browser.is_some(), "unexpected inventory read");
        Vec::new()
    }
    fn browser_tabs(
        &self,
        query: &crate::browser::tabs::BrowserQuery<'_>,
    ) -> Result<crate::browser::tabs::BrowserReport, Refusal> {
        self.0.browser.as_ref().unwrap().inspect(query)
    }
    fn preferred_app_candidates(&self) -> Arc<[crate::default_apps::Candidate]> {
        if let Some(browser) = &self.0.browser {
            return browser.candidates();
        }
        use crate::default_apps::{Candidate, Category};
        let mut private = Candidate::new("Private editor".into(), "org.example.Editor".into());
        private.handlers.push(Category::Editor);
        private.pids.push(4);
        let public = Candidate::new("TextEdit".into(), "com.apple.TextEdit".into());
        Arc::from([private, public])
    }
    async fn launch(&self, launch: Launch) -> Result<Launched, Refusal> {
        if let Some(browser) = &self.0.browser {
            browser.record(launch);
        }
        Ok(Launched {
            pid: Some(42),
            running: Some(true),
            ..Default::default()
        })
    }
    fn terminate(&self, pid: u32) -> Result<Terminated, Refusal> {
        self.0.ended.lock().unwrap().push(pid);
        Ok(Terminated::Ended)
    }
    fn window_owner(&self, id: u64) -> Option<u32> {
        (id == 9 || self.0.browser.is_some() && id == 10).then_some(4)
    }
    fn app_identifiers(&self, pid: u32, _: Option<u64>) -> Vec<String> {
        if pid == 4 && self.0.browser.is_some() {
            vec!["net.imput.helium".into()]
        } else if pid == 4 {
            vec!["org.keepassxc.KeePassXC".into()]
        } else {
            Vec::new()
        }
    }
    fn frontmost(&self) -> crate::active_context::Frontmost {
        if let Some(pid) = *self.0.focused.lock().unwrap() {
            return crate::active_context::Frontmost {
                context: crate::ActiveContext {
                    frontmost_pid: Some(pid),
                    app_name: Some("Editor".into()),
                    ..Default::default()
                },
                ..Default::default()
            };
        }
        crate::active_context::Frontmost {
            context: crate::ActiveContext {
                frontmost_pid: Some(4),
                frontmost_window_id: Some(9),
                bundle_id: Some("org.keepassxc.KeePassXC".into()),
                window_title: Some("private vault".into()),
                url_or_document: Some("file:///private-vault".into()),
                ..Default::default()
            },
            ..Default::default()
        }
    }
    fn windows(&self, _: WindowScope<'_>) -> Result<WindowInventory, Refusal> {
        Ok(WindowInventory {
            windows: self.0.windows.lock().unwrap().clone(),
            ..Default::default()
        })
    }
    /// Front to back by `z_index`, as `windows` has them.
    fn visible_surfaces(
        &self,
        _: &crate::CaptureFilter,
    ) -> Result<Vec<crate::capture_filter::InputSurface>, Refusal> {
        use crate::capture_filter::{CaptureWindow, InputSurface};
        if self
            .0
            .inventory_fails
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(crate::CaptureFilter::unavailable("no window list"));
        }
        let windows = self.0.windows.lock().unwrap();
        let surface = |window: &WindowRecord| InputSurface {
            depth: window.z_index.map(|z| 1000 - z),
            absorbs: match window.native {
                WindowDetail::Macos { layer, .. } => layer == 0,
                _ => true,
            },
            window: CaptureWindow {
                id: window.id.0,
                pid: window.pid.map(|pid| pid.0),
                identifiers: vec![window.app.clone()],
                bounds: window.frame,
            },
        };
        Ok(windows.iter().map(surface).collect())
    }
    async fn bring_forward(&self, _: &ActivateWindow) -> Result<Activation, Refusal> {
        unimplemented!()
    }
    async fn click(&self, mut input: Input<Self, Click>) -> Sent {
        if input.call.capture_id.is_some() {
            input.point = Some(input.admit_pixels(self, false, &[]).await?.point())
        }
        self.send_click(input).await
    }
    async fn aim_button(&self, input: Input<Self, Click>) -> Result<Button, Refusal> {
        let receiver = input.window_id.unwrap();
        let at = if input.call.capture_id.is_some() {
            input.admit_pixels(self, false, &[]).await?.point()
        } else {
            input.point.unwrap_or_default()
        };
        self.0.acts.aimed.lock().unwrap().push(at);
        Ok(Button::new(
            WindowTarget::new(input.pid, receiver),
            receiver,
            input.action.button,
            at,
            at,
        ))
    }
    fn pointer_down(&self, b: &Button) -> Sent {
        let sent = self.0.acts.send(
            format!("down {}", b.name),
            crate::action_record::ActualDelivery::Background,
        )?;
        if self.0.acts.uncertain_press {
            Err(sent.lost("lost press reply"))
        } else {
            Ok(sent)
        }
    }
    fn pointer_up(&self, b: &Button) -> Sent {
        if self
            .0
            .acts
            .refuse_release_once
            .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            return Err(Refusal::failed("receiver not ready"));
        }
        self.0.acts.send(
            format!("up {}", b.name),
            crate::action_record::ActualDelivery::Background,
        )
    }
    async fn hover(&self, input: Input<Self, Hover>) -> Sent {
        self.send_hover(input).await
    }
    async fn drag(&self, input: Input<Self, Drag>) -> Sent {
        self.send_drag(input).await
    }
    async fn scroll(&self, input: Input<Self, Scroll>) -> Sent {
        self.send_scroll(input).await
    }
    async fn key(&self, input: Input<Self, Key>) -> Sent {
        self.send_key(input).await
    }
    async fn type_text(&self, input: Input<Self, Text>) -> Sent {
        self.send_text(input).await
    }
    async fn set_value(&self, input: Input<Self, String>) -> Sent {
        self.send_value(input).await
    }
    async fn invoke_menu(&self, input: Menu) -> Sent {
        self.send_menu(input).await
    }
    fn after_release(guard: &Self::ForegroundGuard) -> AfterRelease {
        guard.after()
    }
    type Front = &'static str;
    type ForegroundGuard = crate::engine::act::tests::Guard;
    fn acquire_foreground(&self, front: &'static str) -> Result<Self::ForegroundGuard, Refusal> {
        self.0.acts.acquire(front)
    }
    fn set_frame(&self, _: &Self::Window, _: Rect) -> Result<FrameReadback, Refusal> {
        unimplemented!()
    }
    fn capture_display(&self, display_id: Option<&str>, _: u32) -> Result<RawDesktop, Refusal> {
        let frame = self.display()?.frame(display_id)?;
        Ok(RawDesktop {
            display_id: display_id.unwrap_or("primary").into(),
            origin: frame.origin,
            capture: image().pixels,
            screen: frame.screen,
            scale: Some(frame.scale),
            overlay: AgentOverlayCapture::not_present(),
            detail: DesktopDetail::Display,
        })
    }
    fn display(&self) -> Result<Display, Refusal> {
        Ok(self.0.displays.lock().unwrap().clone())
    }
    fn pointer(&self) -> Result<Option<Pointer>, Refusal> {
        Ok(Some(Pointer {
            x: 10,
            y: 2,
            source: PointerSource::Os,
        }))
    }
    async fn cursor(&self, _: CursorCommand) -> Result<CursorAnswer, Refusal> {
        unimplemented!()
    }
    async fn permissions(&self, _: PermissionRequest) -> PermissionReport {
        unimplemented!()
    }
}

/// Two rows, one of them actionable.
fn two_rows() -> Vec<Node<'static>> {
    let button = Node {
        index: Some(0),
        role: "button",
        name: Some("OK"),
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
    vec![button, label]
}

fn source(platform: Platform) -> TreeSource {
    match platform {
        Platform::Macos => TreeSource::App {
            scope: TreeScope::Matched,
            launch_wait: Duration::ZERO,
        },
        Platform::Windows => TreeSource::Window {
            barred: None,
            legacy: false,
            occluded: false,
        },
        Platform::Linux => TreeSource::Process(ProcessTree {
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
            image: RgbaFrame {
                width: 8,
                height: 4,
                format: Default::default(),
                pixels: vec![0x5a; 8 * 4 * 4],
            },
            native: (8, 4),
        },
        extent: Extent::At(Frame::Pixels(10, 20, 8, 4)),
        composited: true,
        overlay: Some(AgentOverlayCapture::not_excluded("no repaint")),
    }
}

fn failed() -> Shot {
    Err(Refusal::new(RefusalCode::CaptureUnavailable, "busy"))
}

fn minimized() -> Shot {
    Err(Refusal::new(RefusalCode::WindowMinimized, "minimized"))
}

impl Desktop {
    fn meet(&self) {
        if let Some(together) = &self.together {
            together.wait();
        }
    }
}

impl<const OS: char> Fake<OS> {
    pub(crate) fn on(desktop: Desktop) -> Self {
        Self(Arc::new(desktop), Arc::default(), Arc::default())
    }

    fn tree_text(&self) -> TreeText {
        let rows: Vec<_> = two_rows()
            .into_iter()
            .take(1)
            .map(|row| (0, row.text(Self::PLATFORM)))
            .collect();
        TreeText::of(&rows)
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
        if args["session"].is_null() {
            args["session"] = json!(SESSION);
        }
        let tool = crate::wire::TestOperation::new(self.clone(), Operation::Window);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let answer = runtime.block_on(tool.invoke(args));
        // A native call that is still running keeps its thread.
        runtime.shutdown_background();
        serde_json::to_value(answer).unwrap()
    }

    /// Keep rows, and an image at this scale, from an earlier read.
    fn seed(&self, scale: Option<f64>) -> u32 {
        let rows = Payload(vec![1]);
        let store = self.snapshots();
        let kept = store.publish_for_session(4, 9, rows, Some(SESSION), scale);
        kept.unwrap().0
    }

    /// What a pixel action is told about the window's image.
    fn frame(&self) -> Result<f64, Value> {
        self.snapshots()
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
        &format!("window_id=9 pid=4 size=4x2 elements=1 walk_ms=0 {IDS}\n\n{ROW}\n"),
        wire::observe::PAGE_PENDING,
        STALE,
        OVERLAY_NOTE,
    ];
    assert_eq!(read_twice::<MACOS>(), macos);
    let linux = [
        &format!("window_id=9 pid=4 elements=1 walk_ms=0 size=4x2 {IDS}\n\n{ROW} [actions=[]] @(2,1) 2x1\n"),
        wire::observe::PAGE_PENDING,
        STALE,
        "<image/png>",
        OVERLAY_NOTE,
    ];
    assert_eq!(read_twice::<LINUX>(), linux);
    let windows = [
        &format!("window_id=9 pid=4 elements=1 walk_ms=0 size=4x2 {IDS}\n\n{ROW}\n"),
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
        assert_eq!(timed, Some("backend"));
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

#[tokio::test]
async fn embedded_window_reads_keep_the_native_buffer_and_the_action_coordinate_space() {
    use crate::{desktop_state::Dispatch, image_utils::PixelFormat};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let address = Arc::new(AtomicUsize::new(0));
    let captured = address.clone();
    let os = Fake::<LINUX>::on(Desktop {
        capture_recording: Some(Arc::new(move |_| {
            let mut shot = image();
            shot.pixels.image.format = PixelFormat::Bgrx8;
            captured.store(
                shot.pixels.image.pixels.as_ptr() as usize,
                Ordering::Relaxed,
            );
            Ok(shot).into()
        })),
        ..Desktop::default()
    });
    let tool = crate::wire::TestOperation::new(os.clone(), Operation::Window);
    let args = json!({"session": SESSION, "pid": 4, "window_id": 9, "max_image_dimension": 8});
    let (result, frame) = Dispatch::with_window_frame(tool.invoke(args.clone())).await;
    let frame = frame.unwrap();
    assert_eq!(
        frame.pixels.as_ptr() as usize,
        address.load(Ordering::Relaxed)
    );
    assert_eq!(frame.format, PixelFormat::Bgrx8);
    assert_eq!(frame.dimensions().unwrap(), (8, 4));
    assert_eq!(os.frame(), Ok(1.0));
    let reply = serde_json::to_value(result).unwrap();
    assert!(!parts(&reply).iter().any(|part| part.starts_with("<image/")));
    let data = &reply["structuredContent"];
    assert_eq!(data["screenshot_frame_valid"], true);
    assert_eq!(data["screenshot_width"], 8);
    assert!(data.get("capture_id").is_none());

    let mut preview = args.clone();
    preview["display_only"] = json!(true);
    preview["include_accessibility_tree"] = json!(false);
    preview["max_image_dimension"] = json!(4);
    let (result, frame) = Dispatch::with_window_frame(tool.invoke(preview)).await;
    assert_eq!(frame.unwrap().dimensions().unwrap(), (4, 2));
    assert_eq!(result.structured_content.unwrap()["display_only"], true);
    assert_eq!(os.frame(), Ok(1.0));

    // A later ordinary call on this same task still gets an actionable PNG.
    let wire = serde_json::to_value(tool.invoke(args).await).unwrap();
    assert!(parts(&wire).iter().any(|part| part == "<image/png>"));
    assert!(wire["structuredContent"]["capture_id"].is_string());
}

#[tokio::test]
async fn embedded_window_reads_respect_capture_admission_and_explicit_file_output() {
    use crate::desktop_state::Dispatch;
    let args =
        json!({"session": SESSION, "pid": 4, "window_id": 9, "include_accessibility_tree":false});
    let locked = Fake::<MACOS>::on(Desktop {
        locked: true,
        ..Desktop::default()
    });
    let tool = crate::wire::TestOperation::new(locked, Operation::Window);
    let (refused, frame) = Dispatch::with_window_frame(tool.invoke(args.clone())).await;
    assert_eq!(refused.is_error, Some(true));
    assert!(frame.is_none());

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("window.png");
    let mut file = args;
    file["screenshot_out_file"] = json!(path);
    let tool = crate::wire::TestOperation::new(Fake::<WINDOWS>::default(), Operation::Window);
    let (reply, frame) = Dispatch::with_window_frame(tool.invoke(file)).await;
    assert!(frame.is_none());
    assert!(reply.structured_content.unwrap()["capture_id"].is_string());
    assert_eq!(
        RgbaFrame::from_png(&std::fs::read(path).unwrap())
            .unwrap()
            .dimensions()
            .unwrap(),
        (4, 2)
    );
}

#[tokio::test]
async fn binary_transport_keeps_registry_bytes_and_does_not_publish_refused_frames() {
    use crate::desktop_state::Dispatch;
    use base64::{engine::general_purpose::STANDARD, Engine};
    let args =
        json!({"session":SESSION, "pid":4, "window_id":9, "include_accessibility_tree":false});
    let tool = crate::wire::TestOperation::new(Fake::<MACOS>::default(), Operation::Window);
    for format in ["png", "jpeg"] {
        let mut request = args.clone();
        request["screenshot_format"] = json!(format);
        let (result, attachment) =
            Dispatch::with_binary_screenshot(tool.invoke(request.clone())).await;
        let attachment = attachment.unwrap();
        let data = result.structured_content.unwrap();
        assert_eq!(data["capture_id"].is_string(), format == "png");
        assert_eq!(
            data["screenshot_mime_type"],
            attachment.encoding.mime_type()
        );
        assert_eq!((attachment.width, attachment.height), (4, 2));
        let image = |result: Vec<crate::protocol::Content>| {
            result
                .into_iter()
                .find_map(|part| match part {
                    crate::protocol::Content::Image { data, .. } => Some(data),
                    _ => None,
                })
                .unwrap()
        };
        assert!(image(result.content).is_empty());
        assert_eq!(
            image(tool.invoke(request).await.content),
            STANDARD.encode(attachment.bytes)
        );
    }
    let tool = crate::wire::TestOperation::new(
        Fake::<LINUX>::on(Desktop {
            locked: true,
            ..Desktop::default()
        }),
        Operation::Window,
    );
    let (refused, attachment) = Dispatch::with_binary_screenshot(tool.invoke(args)).await;
    assert_eq!(refused.is_error, Some(true));
    assert!(attachment.is_none());
}

/// Only a PNG an action may name is registered.
#[test]
fn an_image_is_registered_only_when_actions_may_name_it() {
    let ended = format!("ended-{}", uuid::Uuid::new_v4());
    assert!(crate::session::fire_session_end(&ended));
    for (args, mime, registered) in [
        (json!({}), "image/png", true),
        (json!({"screenshot_format": "jpeg"}), "image/jpeg", false),
        (
            json!({"display_only": true,"include_accessibility_tree":false}),
            "image/png",
            false,
        ),
        (
            json!({"display_only": true, "include_accessibility_tree": false}),
            "image/png",
            false,
        ),
        (json!({"session": ended}), "image/png", false),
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
        let written = RgbaFrame::from_png(&std::fs::read(&path).unwrap()).unwrap();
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

#[test]
fn an_image_that_can_t_be_saved_is_reported_beside_the_tree() {
    let directory = tempfile::tempdir().unwrap();
    let args = json!({"screenshot_out_file": directory.path().join("missing/shot.png")});
    let os = Fake::<LINUX>::default();
    let data = os.answer(args)["structuredContent"].clone();
    assert_eq!(data["screenshot_error"]["effect"], "none");
    assert_eq!(data["screenshot_frame_valid"], false);
    assert_eq!(data["element_count"], 1);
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
    fn check<const OS: char>() {
        let os = Fake::<OS>::shooting(minimized);
        os.seed(Some(2.));
        let response = os.answer(json!({}));
        let data = &response["structuredContent"];
        assert_eq!(data["screenshot_error"]["code"], "window_minimized");
        assert_eq!(data["screenshot_frame_valid"], false);
        assert_eq!(os.frame().unwrap_err()["reason"], "capture_failed");
        let text = parts(&response).concat();
        assert!(
            text.contains("Screenshot unavailable: window_minimized: minimized."),
            "{text}"
        );
    }
    check::<LINUX>();
    check::<MACOS>();
    check::<WINDOWS>();
}

#[test]
fn a_read_with_neither_tree_nor_image_ends_in_the_refusal_of_the_image() {
    let args = json!({"include_accessibility_tree": false});
    let response = Fake::<WINDOWS>::shooting(minimized).answer(args);
    assert_eq!(response["isError"], true);
    let data = &response["structuredContent"];
    assert_eq!(data["code"], "window_minimized");
    assert_eq!((&data["pid"], &data["window_id"]), (&json!(4), &json!(9)));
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
        let args = json!({"pid": 4, "window_id": 9, "session": SESSION});
        let read =
            WindowRead::parse(&args, &OsCapabilities::MACOS, Fake::<MACOS>::WALK_LIMITS).unwrap();
        let waited = Duration::from_secs(11);
        let tree = wire::silent_tree(Platform::Macos, 9, 1_000, waited);
        let walked = Some(Walked {
            tree,
            bound: false,
            shortfall: Some(Shortfall::unresponsive()),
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
    assert!(answer(Ok(image())).is_ok());
    assert_eq!(os.frame(), Ok(2.0));
    let refused = answer(failed()).err().expect("the read must be refused");
    assert_eq!(refused.code(), "app_unresponsive");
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
    for (shots, taken, reason) in [
        (vec![resized as fn() -> Shot, whole], 2, None),
        (vec![resized], 2, Some(FRAME_MISMATCH)),
        (vec![failed, whole], 1, None),
    ] {
        let os = Fake::<MACOS>::on(Desktop {
            shots,
            ..Desktop::default()
        });
        let data = os.answer(json!({}))["structuredContent"].clone();
        assert_eq!(*os.0.taken.lock().unwrap(), taken);
        assert_eq!(data["screenshot_error"]["reason"].as_str(), reason);
        let attempts = data["timings_ms"]["capture_attempts"].as_array().unwrap();
        assert_eq!(attempts.len(), taken);
        assert_eq!(attempts[taken - 1]["retake"] == true, taken == 2);
    }
}

#[test]
fn an_observation_only_read_leaves_the_window_s_state_alone() {
    let os = Fake::<LINUX>::default();
    let id = os.seed(Some(3.));
    let response = os.answer(json!({"display_only": true}));
    assert!(response["structuredContent"].get("snapshot_id").is_none());
    assert_eq!(os.frame(), Ok(3.0));
    let token = crate::element_token::token_for(id, 0);
    let args = json!({"element_token": token});
    assert!(os.snapshots().resolve(4, &args).is_ok());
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
        verified: false,
        ..Desktop::default()
    });
    let refused = os.answer(json!({}));
    assert_eq!(refused["isError"], true);
    let data = &refused["structuredContent"];
    assert_eq!(data["code"], "window_not_found");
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
    assert!(several["refusal"]["message"]
        .as_str()
        .unwrap()
        .contains("window_id 6"));
    let none = chosen(4, listed(Vec::new())).unwrap_err().to_string();
    assert!(
        none.contains("pid 4 has no window (Wayland hides others.)"),
        "{none}"
    );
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
    let click = Call::parse(&json!({"pid":1,"window_id":2,"x":40,"y":30,"session":"a"}));
    for platform in [Platform::Linux, Platform::Windows, Platform::Macos] {
        let store = Observations::new();
        let read = |screenshot: bool, (size, display_scale)| {
            let args = json!({
                "pid": 1, "window_id": 2, "include_screenshot": screenshot, "session": "a",
            });
            let read = WindowRead::parse(&args, &OsCapabilities::of(platform), limits).unwrap();
            let image = read.should_capture.then_some((2., (800, 600)));
            let geometry = Some(WindowGeometry::new(size, display_scale));
            let frame = FrameUpdate::of_read(image, None, geometry);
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

#[test]
fn shoot_preserves_recorded_attempts_on_timeout_and_retake_timeout() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };

    let make_read = || {
        let mut read = WindowRead::parse(
            &json!({"pid": 4, "window_id": 9, "session": SESSION}),
            &OsCapabilities::MACOS,
            Fake::<MACOS>::WALK_LIMITS,
        )
        .unwrap();
        read.capture_timeout = Duration::from_millis(20);
        read
    };

    // Initial capture records an attempt and then hangs past `capture_timeout + SHOT_GRACE`.
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let rx = Mutex::new(release_rx);
    let os = Fake::<MACOS>::on(Desktop {
        capture_recording: Some(Arc::new(move |recorder| {
            recorder.record(ShotAttempt {
                backend: "shared_display",
                ms: 4,
                outcome: AttemptOutcome::Skipped,
                retake: false,
                detail: Some("occluded: dock_visible_frame_unavailable".to_owned()),
            });
            let _ = rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
            failed().into()
        })),
        ..Desktop::default()
    });
    let seen = Seen {
        target: WINDOW,
        os,
        window: Arc::new(WINDOW),
    };
    let read = make_read();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (shot, _) = runtime.block_on(shoot(&seen, &read)).expect("captured");
    let _ = release_tx.send(());
    let err = shot.shot.err().expect("must time out");
    assert_eq!(err.fault().and_then(|f| f.reason), Some(wire::TIMED_OUT));
    assert_eq!(shot.attempts.len(), 1);
    assert_eq!(shot.attempts[0].backend, "shared_display");
    assert_eq!(shot.attempts[0].outcome, AttemptOutcome::Skipped);
    assert!(!shot.attempts[0].retake);
    assert_eq!(
        shot.attempts[0].detail.as_deref(),
        Some("occluded: dock_visible_frame_unavailable")
    );

    // First capture triggers a retake via FRAME_MISMATCH; retake records an attempt and hangs.
    let (release_tx2, release_rx2) = mpsc::channel::<()>();
    let rx2 = Mutex::new(release_rx2);
    let calls = AtomicUsize::new(0);
    let os2 = Fake::<MACOS>::on(Desktop {
        capture_recording: Some(Arc::new(move |recorder| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                let first = ShotAttempt {
                    backend: "shared_display",
                    ms: 2,
                    outcome: AttemptOutcome::Ok,
                    retake: false,
                    detail: None,
                };
                recorder.record(first.clone());
                return ShotRead {
                    shot: Ok(WindowShot {
                        extent: Extent::At(Frame::Points([0., 0., 5., 4.])),
                        ..image()
                    }),
                    attempts: vec![first],
                };
            }
            recorder.record(ShotAttempt {
                backend: "screencapturekit",
                ms: 15,
                outcome: AttemptOutcome::Error,
                retake: false,
                detail: Some("busy".to_owned()),
            });
            let _ = rx2.lock().unwrap().recv_timeout(Duration::from_secs(5));
            failed().into()
        })),
        ..Desktop::default()
    });
    let seen2 = Seen {
        target: WINDOW,
        os: os2,
        window: Arc::new(WINDOW),
    };
    let read2 = make_read();
    let (shot2, _) = runtime.block_on(shoot(&seen2, &read2)).expect("captured");
    let _ = release_tx2.send(());
    runtime.shutdown_background();
    let err2 = shot2.shot.err().expect("retake must time out");
    assert_eq!(err2.fault().and_then(|f| f.reason), Some(wire::TIMED_OUT));
    assert_eq!(shot2.attempts.len(), 2);
    assert_eq!(shot2.attempts[0].backend, "shared_display");
    assert!(!shot2.attempts[0].retake);
    assert_eq!(shot2.attempts[1].backend, "screencapturekit");
    assert!(shot2.attempts[1].retake);
    assert_eq!(shot2.attempts[1].outcome, AttemptOutcome::Error);
}

/// Output pixels of a scaled window are delivered at the window's size, or
/// at the caller's cap when that is smaller, and clicks follow either one.
#[test]
fn output_pixels_are_delivered_at_the_size_of_the_window() {
    fn scaled() -> Shot {
        let mut shot = image();
        shot.pixels.native = (2, 1);
        Ok(shot)
    }
    for (cap, size, scale) in [(None, (2, 1), 1.0), (Some(1), (1, 1), 2.0)] {
        let os = Fake::<LINUX>::shooting(scaled);
        let mut args = json!({});
        if let Some(cap) = cap {
            args["max_image_dimension"] = json!(cap);
        }
        let data = os.answer(args)["structuredContent"].clone();
        assert_eq!(data["screenshot_width"], size.0);
        assert_eq!(data["screenshot_height"], size.1);
        assert_eq!(os.frame().unwrap(), scale);
    }
}

#[test]
fn shoot_records_in_flight_backend_or_fallback_on_outer_timeout_and_panic() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };

    let make_read = || {
        let mut read = WindowRead::parse(
            &json!({"pid": 4, "window_id": 9, "session": SESSION}),
            &OsCapabilities::MACOS,
            Fake::<MACOS>::WALK_LIMITS,
        )
        .unwrap();
        read.capture_timeout = Duration::from_millis(20);
        read
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();

    // Case 1: first backend (`shared_display`) starts and hangs past the outer
    // timeout before recording any completed attempt.
    let (tx1, rx1) = mpsc::channel::<()>();
    let rx1 = Mutex::new(rx1);
    let seen1 = Seen {
        target: WINDOW,
        os: Fake::<MACOS>::on(Desktop {
            capture_recording: Some(Arc::new(move |recorder| {
                let _stage = recorder.begin("shared_display");
                let _ = rx1.lock().unwrap().recv_timeout(Duration::from_secs(5));
                failed().into()
            })),
            ..Desktop::default()
        }),
        window: Arc::new(WINDOW),
    };
    let (shot1, _) = runtime
        .block_on(shoot(&seen1, &make_read()))
        .expect("captured");
    let _ = tx1.send(());
    assert_eq!(shot1.attempts.len(), 1);
    assert_eq!(shot1.attempts[0].backend, "shared_display");
    assert_eq!(shot1.attempts[0].outcome, AttemptOutcome::Timeout);
    assert!(!shot1.attempts[0].retake);
    assert!(shot1.attempts[0]
        .detail
        .as_deref()
        .is_some_and(|d| d.contains("in flight")));

    // Case 2: first backend finishes cleanly, second backend is still in flight
    // when the outer timeout fires (no duplicate of the first attempt).
    let (tx2, rx2) = mpsc::channel::<()>();
    let rx2 = Mutex::new(rx2);
    let seen2 = Seen {
        target: WINDOW,
        os: Fake::<MACOS>::on(Desktop {
            capture_recording: Some(Arc::new(move |recorder| {
                let first = recorder.begin("shared_display");
                recorder.record(ShotAttempt {
                    backend: "shared_display",
                    ms: 3,
                    outcome: AttemptOutcome::Skipped,
                    retake: false,
                    detail: Some("occluded: layer 0".to_owned()),
                });
                drop(first);
                let _second = recorder.begin("screencapturekit");
                let _ = rx2.lock().unwrap().recv_timeout(Duration::from_secs(5));
                failed().into()
            })),
            ..Desktop::default()
        }),
        window: Arc::new(WINDOW),
    };
    let (shot2, _) = runtime
        .block_on(shoot(&seen2, &make_read()))
        .expect("captured");
    let _ = tx2.send(());
    assert_eq!(shot2.attempts.len(), 2);
    assert_eq!(shot2.attempts[0].backend, "shared_display");
    assert_eq!(shot2.attempts[0].outcome, AttemptOutcome::Skipped);
    assert_eq!(shot2.attempts[1].backend, "screencapturekit");
    assert_eq!(shot2.attempts[1].outcome, AttemptOutcome::Timeout);
    assert!(!shot2.attempts[1].retake);

    // Case 3: default adapter hangs before emitting any `begin` or `record`
    // call — outer timeout still emits a non-empty fallback attempt.
    let (tx3, rx3) = mpsc::channel::<()>();
    let rx3 = Mutex::new(rx3);
    let seen3 = Seen {
        target: WINDOW,
        os: Fake::<MACOS>::on(Desktop {
            capture_recording: Some(Arc::new(move |_| {
                let _ = rx3.lock().unwrap().recv_timeout(Duration::from_secs(5));
                failed().into()
            })),
            ..Desktop::default()
        }),
        window: Arc::new(WINDOW),
    };
    let (shot3, _) = runtime
        .block_on(shoot(&seen3, &make_read()))
        .expect("captured");
    let _ = tx3.send(());
    assert_eq!(shot3.attempts.len(), 1);
    assert_eq!(shot3.attempts[0].backend, "capture");
    assert_eq!(shot3.attempts[0].outcome, AttemptOutcome::Timeout);
    assert!(!shot3.attempts[0].retake);

    // Case 4: retake hangs inside an in-flight backend after FRAME_MISMATCH.
    let (tx4, rx4) = mpsc::channel::<()>();
    let rx4 = Mutex::new(rx4);
    let calls = AtomicUsize::new(0);
    let seen4 = Seen {
        target: WINDOW,
        os: Fake::<MACOS>::on(Desktop {
            capture_recording: Some(Arc::new(move |recorder| {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    let first = ShotAttempt {
                        backend: "shared_display",
                        ms: 2,
                        outcome: AttemptOutcome::Ok,
                        retake: false,
                        detail: None,
                    };
                    recorder.record(first.clone());
                    return ShotRead {
                        shot: Ok(WindowShot {
                            extent: Extent::At(Frame::Points([0., 0., 5., 4.])),
                            ..image()
                        }),
                        attempts: vec![first],
                    };
                }
                let _retake_stage = recorder.begin("screencapturekit");
                let _ = rx4.lock().unwrap().recv_timeout(Duration::from_secs(5));
                failed().into()
            })),
            ..Desktop::default()
        }),
        window: Arc::new(WINDOW),
    };
    let (shot4, _) = runtime
        .block_on(shoot(&seen4, &make_read()))
        .expect("captured");
    let _ = tx4.send(());
    assert_eq!(shot4.attempts.len(), 2);
    assert_eq!(shot4.attempts[0].backend, "shared_display");
    assert!(!shot4.attempts[0].retake);
    assert_eq!(shot4.attempts[1].backend, "screencapturekit");
    assert!(shot4.attempts[1].retake);
    assert_eq!(shot4.attempts[1].outcome, AttemptOutcome::Timeout);

    // Case 5: unstarted recorder (worker never acquired a slot) reports
    // `capture_queue`, and panic while in flight preserves the panicking stage.
    let unstarted = ShotRecorder::new();
    let queued =
        unstarted.snapshot_on_timeout(Duration::from_millis(5_250), Duration::from_secs(5));
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].backend, "capture_queue");
    assert_eq!(queued[0].outcome, AttemptOutcome::Timeout);
    assert!(queued[0]
        .detail
        .as_deref()
        .is_some_and(|d| d.contains("did not start")));

    let seen_panic = Seen {
        target: WINDOW,
        os: Fake::<MACOS>::on(Desktop {
            capture_recording: Some(Arc::new(move |recorder| {
                let _stage = recorder.begin("shared_display");
                panic!("boom in capture stage");
            })),
            ..Desktop::default()
        }),
        window: Arc::new(WINDOW),
    };
    let (shot_panic, _) = runtime
        .block_on(shoot(&seen_panic, &make_read()))
        .expect("captured");
    assert!(shot_panic.shot.is_err());
    assert_eq!(shot_panic.attempts.len(), 1);
    assert_eq!(shot_panic.attempts[0].backend, "shared_display");
    assert_eq!(shot_panic.attempts[0].outcome, AttemptOutcome::Error);

    // Case 6: retake pass entered without calling `begin` or `record` emits a
    // `retake: true` fallback entry alongside the first pass's attempt.
    let retake_only = ShotRecorder::new();
    retake_only.enter_pass(false);
    retake_only.record(ShotAttempt {
        backend: "shared_display",
        ms: 2,
        outcome: AttemptOutcome::Ok,
        retake: false,
        detail: None,
    });
    retake_only.enter_pass(true);
    let snap =
        retake_only.snapshot_on_timeout(Duration::from_millis(5_250), Duration::from_secs(5));
    assert_eq!(snap.len(), 2);
    assert!(!snap[0].retake);
    assert_eq!(snap[1].backend, "capture");
    assert_eq!(snap[1].outcome, AttemptOutcome::Timeout);
    assert!(snap[1].retake);

    runtime.shutdown_background();
}

#[test]
fn shoot_records_retake_error_marker_when_retake_panics_before_begin_or_record() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut read = WindowRead::parse(
        &json!({"pid": 4, "window_id": 9, "session": SESSION}),
        &OsCapabilities::MACOS,
        Fake::<MACOS>::WALK_LIMITS,
    )
    .unwrap();
    read.capture_timeout = Duration::from_secs(1);

    let calls = AtomicUsize::new(0);
    let seen = Seen {
        target: WINDOW,
        os: Fake::<MACOS>::on(Desktop {
            capture_recording: Some(Arc::new(move |recorder| {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    let first = ShotAttempt {
                        backend: "shared_display",
                        ms: 2,
                        outcome: AttemptOutcome::Ok,
                        retake: false,
                        detail: None,
                    };
                    recorder.record(first.clone());
                    return ShotRead {
                        shot: Ok(WindowShot {
                            extent: Extent::At(Frame::Points([0., 0., 5., 4.])),
                            ..image()
                        }),
                        attempts: vec![first],
                    };
                }
                panic!("boom before retake begin or record");
            })),
            ..Desktop::default()
        }),
        window: Arc::new(WINDOW),
    };

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (shot, _) = runtime.block_on(shoot(&seen, &read)).expect("captured");
    runtime.shutdown_background();

    assert!(shot.shot.is_err());
    assert_eq!(shot.attempts.len(), 2);
    assert_eq!(shot.attempts[0].backend, "shared_display");
    assert_eq!(shot.attempts[0].outcome, AttemptOutcome::Ok);
    assert!(!shot.attempts[0].retake);
    assert_eq!(shot.attempts[1].backend, "capture");
    assert_eq!(shot.attempts[1].outcome, AttemptOutcome::Error);
    assert!(shot.attempts[1].retake);
    assert!(shot.attempts[1].detail.is_some());
}

mod exclusion {
    use super::*;
    use crate::{
        command::Pixels,
        wire::{Bound, ToolDef},
        Driver, HostPolicy, Session,
    };

    type Fixture = Fake<LINUX>;

    fn session<const OS: char>(os: &Fake<OS>, restrictions: HostPolicy) -> Arc<Session<Fake<OS>>> {
        let mut driver = Driver::new(os.clone(), restrictions);
        for op in [
            Operation::Desktop,
            Operation::ListApps,
            Operation::Window,
            Operation::Click,
            Operation::Drag,
            Operation::TypeText,
            Operation::PressKey,
        ] {
            driver.services.operations.insert(op.name().into(), op);
            driver
                .services
                .describe(op.definition(Fake::<OS>::PLATFORM));
        }
        for name in ["active_context", "screen_lock"] {
            let contract = cua_driver_contract::tool_contract(name).unwrap();
            driver.services.describe(ToolDef::from_contract(&contract));
        }
        Arc::new(driver).session(Default::default())
    }

    async fn call<const OS: char>(
        session: &Session<Fake<OS>>,
        tool: &str,
        args: Value,
    ) -> ToolResult {
        session.invoke(tool, args, Pixels::Screenshot, false).await
    }

    async fn refused<const OS: char>(
        session: &Session<Fake<OS>>,
        tool: &str,
        args: Value,
        reason: &str,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("forbidden.png");
        let mut args = args;
        if matches!(tool, "get_desktop_state" | "get_window_state") {
            args["screenshot_out_file"] = json!(file);
        }
        let result = call(session, tool, args).await;
        assert_eq!(result.is_error, Some(true), "{tool} {result:?}");
        let fields = result.structured_content.unwrap();
        assert_eq!(fields["effect"], "refused", "{tool} {fields}");
        assert!(
            fields["code"] == reason || fields["reason"] == reason,
            "{tool} {fields}"
        );
        assert!(fields.get("capture_id").is_none());
        assert!(!file.exists());
    }

    fn inputs() -> [(&'static str, Value); 3] {
        [
            ("get_window_state", json!({"pid":4, "window_id":9})),
            (
                "click",
                json!({"target":{"kind":"window","pid":4,"window_id":9},"x":1,"y":1}),
            ),
            (
                "type_text",
                json!({"pid":4,"window_id":9,"text":"not delivered"}),
            ),
        ]
    }

    fn untouched(os: &Fixture) {
        assert_eq!(*os.0.taken.lock().unwrap(), 0);
        assert!(os.0.walks.lock().unwrap().is_empty());
        assert!(crate::engine::act::tests::steps(os).is_empty());
    }

    #[tokio::test]
    async fn default_apps_checks_live_aliases_and_never_reads_the_full_inventory() {
        let os = Fixture::default();
        let unrestricted = session(&os, HostPolicy::default());
        let app = unrestricted.default_apps().await.unwrap().editor.unwrap();
        assert_eq!(app.source, crate::PreferredAppSource::OsDefault);
        assert_eq!(app.name, "Private editor");
        for rule in [
            "password_managers: true",
            "exclude_bundle_ids: [org.example.Editor]",
            "exclude_bundle_ids: [org.keepassxc]",
            "exclude_pids: [4]",
        ] {
            let restrictions = HostPolicy::parse(&format!("excluded_apps: {{{rule}}}")).unwrap();
            let restricted = session(&os, restrictions);
            let defaults = restricted.default_apps().await.unwrap();
            if rule.starts_with("exclude_pids") {
                // Installed entries have no PID with which to prove admission.
                assert!(defaults.editor.is_none());
            } else {
                assert_eq!(defaults.editor.as_ref().unwrap().name, "TextEdit");
            }
            let reply = call(&restricted, "list_apps", json!({"defaults_only":true})).await;
            assert!(!serde_json::to_string(&reply)
                .unwrap()
                .contains("Private editor"));
            assert_eq!(
                reply.structured_content.unwrap(),
                json!({
                    "apps":[], "processes":[], "default_apps":defaults
                })
            );
        }
        let denied = session(
            &os,
            HostPolicy::parse("disabled_tools: [list_apps]").unwrap(),
        );
        assert!(denied.default_apps().await.is_err());
        untouched(&os);
    }

    #[tokio::test]
    async fn protected_context_redacts_both_projections_and_never_walks_or_sends() {
        for rule in [
            "password_managers: true",
            "exclude_pids: [4]",
            "exclude_bundle_ids: [org.keepassxc]",
        ] {
            let os = Fixture::default();
            let restrictions = HostPolicy::parse(&format!("excluded_apps: {{{rule}}}")).unwrap();
            let session = session(&os, restrictions);
            let context = call(&session, "active_context", json!({})).await;
            let data = context.structured_content.as_ref().unwrap();
            assert_eq!(data["excluded"], true, "{context:?}");
            assert_eq!(data["frontmost_window_id"], 9);
            assert!(data["window_title"].is_null() && data["url_or_document"].is_null());
            assert!(!serde_json::to_string(&context).unwrap().contains("vault"));
            let native = session.run(crate::ActiveContextInput {}).await.unwrap();
            assert_eq!(data, &json!(native));
            for (name, args) in inputs() {
                refused(&session, name, args, "app_excluded").await;
            }
            untouched(&os);
        }
    }

    /// Two windows side by side: the vault (pid 4) at 0..4 and an editor
    /// (pid 7) at 4..8, with the editor in front where they meet.
    fn side_by_side(os: &Fixture) {
        let window = |id, pid, x, z| WindowRecord {
            id: WindowId(id),
            pid: Some(Pid(pid)),
            app: if pid == 7 { "Editor" } else { "Vault" }.into(),
            title: String::new(),
            frame: crate::accessibility::Frame::Points([x, 0., 4., 4.]),
            on_screen: true,
            z_index: Some(z),
            native: WindowDetail::Linux,
        };
        *os.0.windows.lock().unwrap() = vec![window(9, 4, 0., 1), window(12, 7, 4., 2)];
    }

    fn excluding_pid_4() -> HostPolicy {
        HostPolicy::parse("excluded_apps: {exclude_pids: [4]}").unwrap()
    }

    /// The point names no app, so the driver looks up who is there.
    #[tokio::test]
    async fn desktop_clicks_reach_open_apps_and_stop_at_excluded_ones() {
        let os = Fixture::default();
        side_by_side(&os);
        let session = session(&os, excluding_pid_4());
        call(&session, "get_desktop_state", json!({})).await;
        let click = |x: f64| json!({"scope":"desktop", "x":x, "y":1, "delivery_mode":"foreground"});
        let open = call(&session, "click", click(6.)).await;
        assert_ne!(open.is_error, Some(true), "{open:?}");
        assert_eq!(os.0.acts.aimed.lock().unwrap().len(), 1);
        refused(&session, "click", click(1.), "excluded_app_blocked").await;
        // Nothing can be proven about a window without an owner.
        os.0.windows.lock().unwrap()[1].pid = None;
        refused(&session, "click", click(6.), "excluded_app_blocked").await;
        assert_eq!(os.0.acts.aimed.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_desktop_drag_checks_both_ends() {
        let os = Fixture::default();
        side_by_side(&os);
        let session = session(&os, excluding_pid_4());
        call(&session, "get_desktop_state", json!({})).await;
        for (from, to) in [(6, 1), (1, 6)] {
            let drag = json!({"scope":"desktop", "from_x":from, "from_y":1, "to_x":to, "to_y":1,
                "delivery_mode":"foreground"});
            refused(&session, "drag", drag, "excluded_app_blocked").await;
        }
        assert!(crate::engine::act::tests::steps(&os).is_empty());
    }

    /// The button is down all the way, so the vault would see the drag pass.
    #[tokio::test]
    async fn a_desktop_drag_never_crosses_an_excluded_window() {
        let os = Fixture::default();
        side_by_side(&os);
        // The vault is a strip in the middle of a bare desktop.
        os.0.windows.lock().unwrap()[0].frame =
            crate::accessibility::Frame::Points([3., 0., 1., 4.]);
        let session = session(&os, excluding_pid_4());
        call(&session, "get_desktop_state", json!({})).await;
        let ends = json!({"from_x":1, "from_y":1, "to_x":6, "to_y":1});
        let path = json!({"path":[[1, 1], [2, 1], [6, 2]]});
        for mut drag in [ends, path] {
            drag["scope"] = json!("desktop");
            drag["delivery_mode"] = json!("foreground");
            refused(&session, "drag", drag, "excluded_app_blocked").await;
        }
        assert!(crate::engine::act::tests::steps(&os).is_empty());
        let clear = json!({"scope":"desktop", "from_x":4, "from_y":1, "to_x":6, "to_y":2,
            "delivery_mode":"foreground"});
        let sent = call(&session, "drag", clear).await;
        assert_ne!(sent.is_error, Some(true), "{sent:?}");
    }

    /// Password managers live in floating panels, menu-bar extras and pop-up
    /// menus, above the layer of ordinary windows.
    #[tokio::test]
    async fn desktop_clicks_stop_at_an_excluded_window_on_any_layer() {
        type Mac = Fake<'m'>;
        for layer in [0, 3, 8, 25, 101] {
            let os = Mac::default();
            let window = |id, pid, z, layer| WindowRecord {
                id: WindowId(id),
                pid: Some(Pid(pid)),
                app: format!("app{pid}"),
                title: String::new(),
                frame: crate::accessibility::Frame::Points([0., 0., 8., 4.]),
                on_screen: true,
                z_index: Some(z),
                native: WindowDetail::Macos {
                    layer,
                    current_space: None,
                    on_current_space: None,
                    spaces: None,
                    kind: cua_driver_contract::WindowKind::Normal,
                },
            };
            let click = json!({"scope":"desktop", "x":1, "y":1, "delivery_mode":"foreground"});
            let session = session(&os, excluding_pid_4());
            call(&session, "get_desktop_state", json!({})).await;
            *os.0.windows.lock().unwrap() = vec![window(9, 4, 2, layer), window(12, 7, 1, 0)];
            refused(&session, "click", click.clone(), "excluded_app_blocked").await;
            // Behind an ordinary window it gets nothing, behind a panel that
            // may be click-through it might.
            *os.0.windows.lock().unwrap() = vec![window(9, 4, 1, layer), window(12, 7, 2, 0)];
            let sent = call(&session, "click", click.clone()).await;
            assert_ne!(sent.is_error, Some(true), "layer {layer}: {sent:?}");
            *os.0.windows.lock().unwrap() = vec![window(9, 4, 1, layer), window(12, 7, 2, 25)];
            refused(&session, "click", click, "excluded_app_blocked").await;
            assert_eq!(os.0.acts.aimed.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn desktop_clicks_are_refused_while_the_windows_cannot_be_listed() {
        let os = Fixture::default();
        side_by_side(&os);
        let open = session(&os, HostPolicy::default());
        let limited = session(&os, excluding_pid_4());
        let click = json!({"scope":"desktop", "x":6, "y":1, "delivery_mode":"foreground"});
        for session in [&open, &limited] {
            call(session, "get_desktop_state", json!({})).await;
        }
        os.0.inventory_fails
            .store(true, std::sync::atomic::Ordering::Release);
        refused(&limited, "click", click.clone(), "excluded_app_blocked").await;
        assert!(crate::engine::act::tests::steps(&os).is_empty());
        // Nothing is excluded here, so nobody needs to know.
        let sent = call(&open, "click", click).await;
        assert_ne!(sent.is_error, Some(true), "{sent:?}");
    }

    /// The driver cannot tell where a handler of the host would click.
    #[tokio::test]
    async fn a_desktop_click_of_a_host_handler_is_refused_while_apps_are_excluded() {
        let os = Fixture::default();
        side_by_side(&os);
        *os.0.focused.lock().unwrap() = Some(7);
        let mut driver = Driver::new(os.clone(), excluding_pid_4());
        driver
            .services
            .register_handler(Operation::Click.definition(Platform::Linux), |_| async {
                panic!("the handler ran")
            });
        let session = Arc::new(driver).session(HostPolicy::default());
        let click = json!({"scope":"desktop", "x":1, "y":1, "delivery_mode":"foreground"});
        refused(&session, "click", click, "excluded_app_blocked").await;
    }

    /// A press at the point need not move the focus: it can miss the screen,
    /// or land on something that never takes the keyboard.
    #[tokio::test]
    async fn desktop_keys_take_no_point() {
        let os = Fixture::default();
        side_by_side(&os);
        let (vault, editor) = (None, Some(7));
        for (policy, focused) in [
            (excluding_pid_4(), vault),
            (excluding_pid_4(), editor),
            (HostPolicy::default(), editor),
        ] {
            *os.0.focused.lock().unwrap() = focused;
            let session = session(&os, policy);
            for read in [false, true] {
                if read {
                    call(&session, "get_desktop_state", json!({})).await;
                }
                for point in [
                    json!({"x":-9999, "y":-9999}),
                    json!({"x":6, "y":1}),
                    json!({"x":6}),
                    json!({"x":"6", "y":"1"}),
                ] {
                    for (name, what) in [
                        ("type_text", json!({"text":"secret"})),
                        ("press_key", json!({"key":"return"})),
                    ] {
                        for place in [
                            json!({"scope":"desktop"}),
                            json!({"target":{"kind":"desktop"}}),
                        ] {
                            let mut args = json!({"delivery_mode":"foreground"});
                            for more in [&point, &what, &place] {
                                let more = more.as_object().unwrap().clone();
                                args.as_object_mut().unwrap().extend(more);
                            }
                            refused(&session, name, args, "invalid_arguments").await;
                        }
                    }
                }
            }
            assert!(crate::engine::act::tests::steps(&os).is_empty());
        }
        // Without a point they go where the focus is.
        let session = session(&os, excluding_pid_4());
        let typed = json!({"scope":"desktop", "text":"hi", "delivery_mode":"foreground"});
        let sent = call(&session, "type_text", typed).await;
        assert_ne!(sent.is_error, Some(true), "{sent:?}");
    }

    /// The fake's focused window belongs to pid 4.
    #[tokio::test]
    async fn desktop_keys_are_refused_while_an_excluded_app_has_focus() {
        let os = Fixture::default();
        let typed = json!({"scope":"desktop", "text":"secret", "delivery_mode":"foreground"});
        let closed = session(&os, excluding_pid_4());
        refused(&closed, "type_text", typed, "excluded_app_blocked").await;
        assert!(crate::engine::act::tests::steps(&os).is_empty());
    }

    #[tokio::test]
    async fn a_host_that_turns_desktop_input_off_still_lets_the_desktop_be_seen() {
        let os = Fixture::default();
        let session = session(&os, HostPolicy::parse("desktop: false").unwrap());
        let seen = call(&session, "get_desktop_state", json!({})).await;
        assert_ne!(seen.is_error, Some(true), "{seen:?}");
        let click = json!({"scope":"desktop", "x":1, "y":1});
        refused(&session, "click", click, "desktop_mode_not_allowed").await;
        assert!(crate::engine::act::tests::steps(&os).is_empty());
    }

    /// The switch is answered before the windows are read for exclusions.
    #[tokio::test]
    async fn desktop_input_that_is_off_is_refused_without_the_window_list() {
        let click = json!({"scope":"desktop", "x":1, "y":1});
        let mut policy = excluding_pid_4();
        policy.desktop = false;
        for fails in [false, true] {
            let os = Fixture::default();
            os.0.windows.lock().unwrap().clear();
            os.0.inventory_fails
                .store(fails, std::sync::atomic::Ordering::Release);
            let session = session(&os, policy.clone());
            refused(&session, "click", click.clone(), "desktop_mode_not_allowed").await;
            assert!(crate::engine::act::tests::steps(&os).is_empty());
        }
    }

    #[tokio::test]
    async fn unreadable_or_damaged_file_refuses_both_capture_and_input() {
        let os = Fixture::default();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("policy.yaml");
        std::fs::write(&file, "excluded_apps: {exclude_pids: [91]}").unwrap();
        let session = session(&os, HostPolicy::from_file(&file).unwrap());
        let context = call(&session, "active_context", json!({}))
            .await
            .structured_content
            .unwrap();
        assert_eq!(context["window_title"], "private vault");
        for contents in [Some("excluded_apps: ["), Some("desktop: true"), None] {
            if let Some(bytes) = contents {
                std::fs::write(&file, bytes).unwrap();
            } else {
                std::fs::remove_file(&file).unwrap();
            }
            assert!(session.default_apps().await.is_err());
            refused(
                &session,
                "get_desktop_state",
                json!({}),
                "exclusion_policy_unavailable",
            )
            .await;
            for (name, args) in inputs() {
                refused(&session, name, args, "exclusion_policy_unavailable").await;
            }
        }
        untouched(&os);
    }

    #[tokio::test]
    async fn lock_transitions_are_observable_while_pixels_and_input_are_withheld() {
        let os = Fixture::default();
        let session = session(&os, HostPolicy::default());
        let status = call(&session, "screen_lock", json!({}))
            .await
            .structured_content
            .unwrap();
        assert_eq!(status["state"], "unlocked");
        let watch = call(
            &session,
            "screen_lock",
            json!({"after":"unlocked","timeout_ms":1000}),
        );
        let lock = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            os.0.session_locked
                .store(true, std::sync::atomic::Ordering::Release);
        };
        let (result, _) = tokio::join!(watch, lock);
        let status = result.structured_content.unwrap();
        assert_eq!(status["state"], "locked");
        assert_eq!(status["screen_locked"], true);
        let native = session
            .run(crate::ScreenLockInput::default())
            .await
            .unwrap();
        assert_eq!(status, json!(native));
        let context = call(&session, "active_context", json!({}))
            .await
            .structured_content
            .unwrap();
        assert_eq!(context["screen_locked"], true);
        assert!(context["window_title"].is_null() && context["url_or_document"].is_null());
        refused(&session, "get_desktop_state", json!({}), "screen_locked").await;
        for (name, args) in inputs() {
            refused(&session, name, args, "screen_locked").await;
        }
        untouched(&os);
        os.0.session_locked
            .store(false, std::sync::atomic::Ordering::Release);
        let status = call(
            &session,
            "screen_lock",
            json!({"after":"locked","timeout_ms":0}),
        )
        .await
        .structured_content
        .unwrap();
        assert_eq!(status["state"], "unlocked");
    }
}
