// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Desktop operations share a typed adapter. The session controls access
//! and input lanes. Native code owns OS handles, native
//! events and the lifetime of observations made on that OS.

mod cursor;
pub use cursor::{CursorAnswer, CursorCommand};
mod input;
pub use input::{
    invalid_pointer_arguments, scale_points, Click, Drag, FocusClick, Hover, Input, Key, Scroll,
    Text, FOCUS_CLICK_SETTLE, MAX_DRAG_WAYPOINTS,
};
#[cfg(test)]
mod boundary_guard;
mod effect;
mod native;
mod outcome;
mod perform;
mod permissions;
mod reading;
mod refusal;
mod schema;
mod types;

pub use crate::engine::{
    activate::{
        await_process, borrow_window, bring_window, Activation, AppFront, FrontView, Requested,
    },
    apps::{Applications, WindowFilter},
    extra::*,
    frame::{whole_pixels, FrameReadback, Rect},
    launch::{
        is_protected_host, launched_process_running, owner_of_launch, windows_target, Launch,
        LaunchOwner, LaunchSearch, Launched, PERMISSIONS_HOST_REQUEST_ARG,
    },
    windows::{ActivateWindow, Menu},
};
pub(crate) use effect::with_foreground;
pub use effect::{
    wait_for_effect, AfterRelease, FeedSignal, Foreground, NothingToWaitFor, SignalToken,
};
pub use native::{
    AppList, AppNames, DesktopDetail, Display, Distorted, LaunchBy, Monitor, Monitors,
    OsCapabilities, Pointer, PointerSource, RawCapture, RawDesktop, Terminated, Verified,
    WindowDetail, WindowInventory, WindowRecord, WindowScope,
};
pub use outcome::{notes, Changes, DeliveryOutcome, Did, ElementName, Place};
pub use perform::*;
pub use permissions::*;
pub use reading::{
    backing_scale, AttemptOutcome, Extent, IntegrityBar, NativeFacts, NativeTree, OpenKind,
    OpenWindow, PidWindow, ProcessTree, RawTree, Renderer, ShotAttempt, ShotRead, ShotRequest,
    TreeCount, TreeScope, TreeSource, TreeWalk, WindowFacts, WindowShot, FRAME_MISMATCH,
};
pub use refusal::{Effect, Fault, PixelPoint, Refusal, RefusalCode};
pub use types::{Pid, WindowId, WindowTarget};

use crate::{
    action_record::{ActionTransport, ActualDelivery, RequestedDelivery},
    background_input::{BackgroundAction, BackgroundTargetFacts},
    browser::platform::BrowserPlatform,
    capture_runtime::CaptureService,
    engine::{act, activate, apps, extra, frame, launch, observe, windows},
    protocol::ToolResult,
    recording::{DispatchClick, EvidenceSource},
    security_prompt::PromptInput,
    tool_args::parse_typed_input,
};
use async_trait::async_trait;
use cua_driver_contract::Platform;
use serde_json::Value;
use std::{sync::Arc, time::Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Click,
    Hover,
    PressKey,
    TypeText,
    Scroll,
    Drag,
    SetValue,
    Window,
    Desktop,
    ListWindows,
    Activate,
    ListApps,
    Launch,
    Kill,
    SetFrame,
    Menu,
    SetCursor,
    CursorState,
    Permissions,
    /// The tools of one OS.
    AgentDisplay,
    ParallelDrag,
    WindowReport,
}

/// A clone shares the native session, snapshot store and capture service.
/// No native handles cross the platform boundary. As an [`EvidenceSource`] it
/// also shows the registry's recorder what each action did.
#[async_trait]
pub trait OsBackend: EvidenceSource + Clone + Send + Sync + 'static {
    const PLATFORM: Platform;
    type Snapshot: crate::observations::SnapshotPayload<Element: Send + Sync>;
    fn snapshots(&self) -> &crate::observations::Observations<Self::Snapshot>;

    /// A session gets fresh observations and capture generations. Everything
    /// else (native queues, configuration and overlay) remains shared.
    fn scoped(
        &self,
        _rows: Arc<crate::observations::Observations<Self::Snapshot>>,
        _captures: Arc<CaptureService>,
    ) -> Self {
        self.clone()
    }
    fn resolver(&self, _op: Operation) -> Option<crate::window_target::TargetResolver> {
        None
    }
    fn capabilities(&self) -> OsCapabilities;

    /// Refuse a process that input may not reach, before anything about the
    /// target is resolved.
    fn admit_pid(&self, _pid: u32, _prompt: PromptInput) -> Result<(), Refusal> {
        Ok(())
    }

    fn processes(&self) -> &dyn BrowserPlatform;
    fn applications(&self) -> AppList;
    /// Start what the call names in the background, and wait for its window
    /// as long as its kind of app may take.
    async fn launch(&self, launch: Launch) -> Result<Launched, Refusal>;
    /// End a process at once, and see it end where the OS can tell.
    fn terminate(&self, pid: u32) -> Result<Terminated, Refusal>;
    /// The windows in `scope`. A pid the window system does not report is
    /// asked about as 0.
    fn windows(&self, scope: WindowScope<'_>) -> Result<WindowInventory, Refusal>;
    /// What else `pid` is called.
    fn app_names(&self, _pid: u32) -> AppNames {
        AppNames::default()
    }
    /// The app that has the foreground.
    fn front_app(&self) -> Option<(Pid, String)> {
        None
    }
    /// Put the window, or the app, a call names in front, and leave it there.
    /// Returns once the OS says who is, which need not be the target.
    async fn bring_forward(&self, target: &ActivateWindow) -> Result<Activation, Refusal>;
    /// What an action takes to the front, and what native code needs to do so
    /// from the thread that sends it.
    type Front: Send + 'static;
    /// Dropping it gives back the front window, the focus and the pointer.
    type ForegroundGuard: Foreground;
    /// Take the foreground for one action. It blocks until the target can take
    /// input, and only `engine::act` calls it.
    fn acquire_foreground(&self, front: Self::Front) -> Result<Self::ForegroundGuard, Refusal>;
    /// Run the blocking `job` that takes `front`. An OS whose input can be cut
    /// off half way bounds it here.
    async fn in_turn<R, J>(&self, front: Self::Front, job: J) -> Result<R, Refusal>
    where
        R: Send + 'static,
        J: FnOnce(Self::Front) -> R + Send + 'static,
    {
        let done = crate::desktop_state::spawn_blocking(move || job(front));
        done.await.map_err(Refusal::task)
    }
    /// The window a menu call means when it names only the app.
    fn default_window(&self, _pid: u32) -> Option<u64> {
        None
    }
    const WALK_LIMITS: crate::walk_defaults::WalkLimits;
    /// The long edge a desktop image is held to when the call names none; 0
    /// for no limit.
    fn desktop_image_cap(&self, _session: Option<&str>) -> u32 {
        0
    }
    /// Capture the primary display. `cap` lets the OS scale the image down as
    /// it takes it.
    fn capture_display(&self, cap: u32) -> Result<RawDesktop, Refusal>;
    fn display(&self) -> Result<Display, Refusal>;
    /// `None` when nothing in the session says where the pointer is.
    fn pointer(&self) -> Result<Option<Pointer>, Refusal>;

    type VerifiedWindow: Verified;
    /// The window of `pid` that a read without a window id is about.
    fn window_of(&self, _pid: u32) -> PidWindow {
        PidWindow::Listed {
            windows: Vec::new(),
            note: None,
        }
    }
    /// Prove that the window exists and belongs to the process.
    fn verify_window(&self, target: WindowTarget) -> Result<Self::VerifiedWindow, Refusal>;
    /// Walk the window's accessibility tree within the budget. Runs beside
    /// [`Self::capture_window`].
    fn walk_tree(&self, window: &Self::VerifiedWindow, walk: &TreeWalk) -> RawTree<Self::Snapshot>;
    fn capture_window(&self, window: &Self::VerifiedWindow, request: ShotRequest) -> ShotRead;
    /// What the window system says of the window now, or why it no longer is
    /// the one that was read.
    fn window_facts(&self, window: &Self::VerifiedWindow) -> Result<WindowFacts, Refusal>;
    /// The route [`Self::set_frame`] takes.
    const FRAME_ROUTE: ActionTransport;
    /// Write the window's rectangle, and read it back until it is the one
    /// asked for or the app has had its time.
    fn set_frame(
        &self,
        window: &Self::VerifiedWindow,
        frame: Rect,
    ) -> Result<FrameReadback, Refusal>;
    /// Whether a web engine draws the window: its first tree takes longer.
    fn has_web_renderer(&self, _window: &Self::VerifiedWindow) -> bool {
        false
    }
    /// The window whose tree holds this one, when the app gives it none of
    /// its own.
    fn host_window(&self, _window: &Self::VerifiedWindow) -> Option<WindowId> {
        None
    }
    /// Whether apps publish no windows because the screen is locked.
    fn screen_locked(&self) -> bool {
        false
    }
    /// What background input to the window would find, read by `deadline`.
    fn background_facts(
        &self,
        _window: &Self::VerifiedWindow,
        _deadline: Instant,
    ) -> Option<(BackgroundTargetFacts, BackgroundAction)> {
        None
    }
    /// The long edge a window image is held to when the call names none; 0
    /// for no limit.
    fn window_image_cap(&self, session: Option<&str>) -> u32;
    /// Where images that actions may name are kept, if this session has it.
    fn captures(&self) -> Option<&CaptureService>;
    /// Whether an image may leave the driver now: the screen can lock after
    /// it was taken.
    fn admit_capture(&self) -> anyhow::Result<()> {
        Ok(())
    }
    /// What the OS lets this process do. Ask the user for it only when the
    /// request says so and the host leaves its prompts to the driver.
    async fn permissions(&self, request: PermissionRequest) -> PermissionReport;
    /// A tool only this OS has, and the one it is listed after.
    fn extension(&self) -> Option<(Operation, Operation)> {
        None
    }
    /// Do what [`Self::extension`] names.
    async fn extra(&self, _command: Extra) -> Result<ExtraAnswer, Refusal> {
        Err(Refusal::failed("This OS has no such tool."))
    }
    async fn cursor(&self, command: CursorCommand) -> Result<CursorAnswer, Refusal>;

    /// Wait until keys sent next reach the widget a focus click named. An
    /// adapter returns early only on proof that the click was handled or that
    /// the keys queue behind it; without one it waits [`FOCUS_CLICK_SETTLE`].
    async fn settle_focus_click(&self, _window_id: Option<u64>, _foreground: bool) {
        tokio::time::sleep(FOCUS_CLICK_SETTLE).await;
    }
}

use crate::engine::observe::{window::WindowRead, DesktopRead};
use crate::{
    browser::ProcessFingerprint,
    command::Call,
    driver::{Backend, Outcome},
};
/// A fully decoded native operation. No dispatch metadata lives in its arguments.
pub enum NativeCommand<B: Desktop> {
    Click(Input<B, Click>),
    Hover(Input<B, Hover>),
    Drag(Input<B, Drag>),
    Scroll(Input<B, Scroll>),
    Key(Input<B, Key>),
    Text(Input<B, Text>),
    Value(Input<B, String>),
    Menu(Menu),
    Extra(Extra),
    Cursor(CursorCommand),
    Permissions(PermissionRequest),
    Desktop(DesktopRead),
    Window(Box<WindowRead>),
    Apps,
    Windows(WindowFilter),
    Launch(Launch),
    Kill(u32),
    Activate(ActivateWindow),
    Frame(cua_driver_contract::SetWindowFrameInput),
}

#[async_trait]
impl<B: Desktop> Backend for B {
    type Rows = B::Snapshot;
    type Action = NativeCommand<B>;
    fn bind(
        &self,
        rows: Arc<crate::observations::Observations<B::Snapshot>>,
        captures: Arc<CaptureService>,
    ) -> Self {
        self.scoped(rows, captures)
    }
    fn evidence_source(&self) -> Option<Arc<dyn EvidenceSource>> {
        Some(Arc::new(self.clone()))
    }
    fn recording_point(&self, action: &Self::Action) -> Option<(f64, f64)> {
        let NativeCommand::Click(input) = action else {
            return None;
        };
        input.recording_point(self)
    }
    fn resolver_for(&self, operation: Operation) -> Option<crate::window_target::TargetResolver> {
        self.resolver(operation)
    }
    fn independent_drag(&self) -> bool {
        self.capabilities().independent_drag
    }
    fn prompts(&self) -> bool {
        self.capabilities().prompts_for_permissions
    }
    async fn fingerprint(&self, pid: i64) -> Option<ProcessFingerprint> {
        self.processes().process_fingerprint(pid).await
    }
    fn app_bundle(&self, pid: u32) -> Option<String> {
        self.app_names(pid).bundle_id
    }
    fn pids(&self) -> Option<Vec<i64>> {
        let apps = self.applications();
        let pids: Vec<_> = apps
            .into_iter()
            .map(|(a, _)| a)
            .filter(|a| a.running && a.pid > 0)
            .map(|a| i64::from(a.pid))
            .collect();
        (!pids.is_empty()).then_some(pids)
    }
    fn decode(&self, op: Operation, args: Value, call: Call) -> Result<Self::Action, ToolResult> {
        use NativeCommand as N;
        use Operation::*;
        Ok(match op {
            Click => N::Click(Input::click(self, &args, call)?),
            Hover => N::Hover(Input::hover(self, &args, call)?),
            Drag => N::Drag(Input::drag(self, &args, call)?),
            Scroll => N::Scroll(Input::scroll(self, &args, call)?),
            PressKey => N::Key(Input::key(self, &args, call)?),
            TypeText => N::Text(Input::text(self, &args, call)?),
            SetValue => N::Value(Input::value(self, &args, call)?),
            Menu => {
                let mut m = windows::Menu::parse(args, |pid| self.default_window(pid))?;
                m.prompt = call.prompt;
                N::Menu(m)
            }
            AgentDisplay | ParallelDrag | WindowReport => {
                N::Extra(extra::parse(op, &args, call.session())?)
            }
            Permissions => N::Permissions(PermissionRequest::parse(&args)),
            SetCursor => N::Cursor(CursorCommand::set(args, call.session())?),
            CursorState => N::Cursor(CursorCommand::get(call.session())?),
            Desktop => N::Desktop(DesktopRead::parse(args, call)?),
            Window => {
                let mut w = WindowRead::parse(&args, &self.capabilities(), B::WALK_LIMITS)?;
                w.call = call;
                N::Window(Box::new(w))
            }
            Activate => {
                let mut a = ActivateWindow::parse(&args, &self.capabilities())?;
                a.call = call;
                N::Activate(a)
            }
            ListApps => N::Apps,
            ListWindows => N::Windows(WindowFilter::parse(&args)?),
            Launch => N::Launch(launch::Launch::parse(&args)?),
            Kill => N::Kill(
                args["pid"]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|pid| *pid > 0 && self.capabilities().addresses(*pid, 0))
                    .ok_or_else(|| ToolResult::error("kill_app: pid must be a positive integer"))?,
            ),
            SetFrame => N::Frame(parse_typed_input("set_window_frame", args)?),
        })
    }
    async fn execute(
        &self,
        action: Self::Action,
        click: Option<Arc<DispatchClick>>,
        expected: Option<ProcessFingerprint>,
    ) -> Result<Outcome, ToolResult> {
        use NativeCommand as N;
        macro_rules! act {
            ($name:ident,$input:ident) => {
                said(&$input).of(act::$name(self, $input).await)?
            };
        }
        Ok(match action {
            N::Click(mut input) => {
                input.action.recorded = click;
                act!(click, input)
            }
            N::Hover(input) => act!(hover, input),
            N::Drag(input) => act!(drag, input),
            N::Scroll(input) => act!(scroll, input),
            N::Key(input) => act!(key, input),
            N::Text(input) => act!(type_text, input),
            N::Value(input) => act!(set_value, input),
            N::Menu(m) => {
                let (pid, window, path) = (m.pid, m.window_id, m.path.clone());
                let sent = act::menu(self, m).await?;
                let requested = match sent.record.actual_delivery {
                    Some(ActualDelivery::Foreground) => RequestedDelivery::Foreground,
                    _ => RequestedDelivery::Background,
                };
                Said {
                    did: Did::Menu(path),
                    place: Place {
                        pid: Some(pid),
                        window: Some(window),
                        ..Place::default()
                    },
                    requested,
                }
                .of(Ok(sent))?
            }
            N::Extra(c) => {
                let (n, answer) = extra::run(self, c).await?;
                Outcome::Extra(n, answer)
            }
            N::Cursor(c) => Outcome::Cursor(self.cursor(c).await?),
            N::Permissions(r) => Outcome::Permissions(self.permissions(r).await),
            N::Desktop(read) => observe::desktop(self, read).await?,
            N::Window(read) => {
                Outcome::Window(Box::new(observe::window::window(self, *read).await?))
            }
            N::Activate(a) => Outcome::Activated(activate::bring_to_front(self, a).await?),
            N::Apps => Outcome::Apps(apps::list(self).await?),
            N::Windows(filter) => Outcome::Windows(windows::list(self, filter).await?),
            N::Launch(l) => Outcome::Launched(launch::launch(self, l.validate()?).await?),
            N::Kill(pid) => Outcome::Terminated(pid, apps::kill(self, pid, expected).await?),
            N::Frame(f) => {
                let (message, record) = frame::set_frame(self, f).await?;
                Outcome::Frame(message, Box::new(record))
            }
        })
    }
}
/// What a call asked for, kept while the native steps consume it.
struct Said {
    did: Did,
    place: Place,
    requested: RequestedDelivery,
}

fn said<B: OsBackend, T: outcome::Describe>(input: &Input<B, T>) -> Said {
    Said {
        did: input.action.did(),
        place: input.place(),
        requested: input.call.requested_delivery(),
    }
}

impl Said {
    /// Recording reads the native result before the wire reply is rendered.
    fn of(self, done: Result<DeliveryOutcome, Refusal>) -> Result<Outcome, ToolResult> {
        match done {
            Ok(mut sent) => {
                sent.record.requested_delivery = self.requested;
                Ok(Outcome::Delivered(
                    self.did,
                    self.place,
                    Box::new(sent),
                    self.requested,
                ))
            }
            Err(refusal) => {
                let mut result = ToolResult::from(refusal);
                if let Some(record) = &mut result.action_record {
                    record.requested_delivery = self.requested;
                }
                Err(result)
            }
        }
    }
}

/// Direct backend fixture for platform tests which use a simulated desktop.
#[doc(hidden)]
pub struct TestOperation<B: Desktop>(B, Operation);
impl<B: Desktop> TestOperation<B> {
    pub fn new(os: B, op: Operation) -> Self {
        Self(os, op)
    }
    pub async fn invoke(&self, args: Value) -> ToolResult {
        self.invoke_with_prompt(args, PromptInput::Refuse).await
    }
    pub async fn invoke_with_prompt(&self, args: Value, prompt: PromptInput) -> ToolResult {
        self.invoke_typed(args, prompt, Default::default()).await
    }
    pub async fn invoke_typed(
        &self,
        args: Value,
        prompt: PromptInput,
        pixels: crate::command::Pixels,
    ) -> ToolResult {
        use crate::driver::Backend;
        let id = args["session"].as_str();
        let call = crate::command::Call::decode(&args, id, None, prompt, pixels);
        let action = match self.0.decode(self.1, args, call) {
            Ok(action) => action,
            Err(e) => return e,
        };
        self.0
            .execute(action, None, None)
            .await
            .map(|out| crate::wire::encode(out, self.0.snapshots()))
            .unwrap_or_else(|e| e)
    }
}
