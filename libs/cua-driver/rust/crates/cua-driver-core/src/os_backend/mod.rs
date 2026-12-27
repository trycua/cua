// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Desktop tools share a single adapter. The registry owns authorization,
//! target resolution and the input lane. Native code owns OS handles, native
//! events and the lifetime of observations made on that OS.

mod cursor;
pub use cursor::{CursorAnswer, CursorCommand};
mod input;
pub use input::{
    invalid_pointer_arguments, scale_points, Click, Drag, FocusClick, Hover, Input, Key, Scroll,
    Text, FOCUS_CLICK_SETTLE,
};
#[cfg(test)]
mod boundary_guard;
mod effect;
mod fault;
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
        borrow_window, bring_app, bring_window, ActivateFault, Activation, AppFront, DockScan,
        DockedWindow, FrontView, OffScreenWindow, Requested,
    },
    apps::{Applications, WindowFilter},
    extra::*,
    frame::{whole_pixels, FrameFault, FramePart, FrameReadback, Rect},
    launch::{
        is_protected_host, launched_process_running, owner_of_launch, windows_target, Launch,
        LaunchDetail, LaunchFault, LaunchOwner, LaunchRoute, LaunchSearch, LaunchStep, Launched,
        ShellLookupFault, PERMISSIONS_HOST_REQUEST_ARG,
    },
    windows::{ActivateWindow, Menu},
};
pub use crate::wire::{non_ax_escalation, FocusGuardReport, SameAppWindow};
pub use effect::{wait_for_effect, with_foreground, FeedSignal, Foreground, SignalToken};
pub use fault::{
    AxWrite, BadArgument, Blocked, Caution, Cover, Disabled, Event, FileName, Injection,
    InputFault, KeyForwarder, NoBackground, NoForeground, PixelPoint, RaisingMenu, SeatReply,
    Setup, Silent, Unreachable, Withheld, WriteRoute,
};
pub use native::{
    AppList, AppNames, DesktopDetail, Display, Distorted, KillFault, LaunchBy, Monitor, Monitors,
    OsCapabilities, Pointer, PointerSource, RawCapture, RawDesktop, Terminated, Verified,
    WindowDetail, WindowInventory, WindowRecord, WindowScope,
};
pub use outcome::{Changes, DeliveryOutcome, Did, ElementName, Note, Place};
pub use perform::Perform;
pub use permissions::*;
pub use reading::{
    backing_scale, AtspiSource, AttemptOutcome, AxEnumeration, AxScope, Extent, FrameMismatch,
    IntegrityBar, NativeFacts, NativeTree, OpenKind, OpenWindow, PidWindow, RawTree, Renderer,
    ShotAttempt, ShotBackend, ShotFault, ShotRead, ShotRequest, TreeSource, TreeWalk, WindowFacts,
    WindowFault, WindowShot,
};
pub use refusal::Refusal;
pub use types::{Pid, WindowId, WindowTarget};

use crate::{
    action_record::{ActionTransport, ActualDelivery, RequestedDelivery},
    background_input::{BackgroundAction, BackgroundTargetFacts},
    browser::platform::BrowserPlatform,
    capture_runtime::CaptureService,
    clipboard::{register_clipboard_tools, ClipboardBackend},
    delivery::DeliveryMode,
    engine::{act, activate, apps, extra, frame, launch, observe, windows},
    protocol::ToolResult,
    recording::{DispatchClick, EvidenceSource},
    security_prompt::PromptInput,
    tool::{ProtectedResourceOwnership, ProtectedResourceScopeError, Tool, ToolDef, ToolRegistry},
    tool_args::parse_typed_input,
    wire,
};
use async_trait::async_trait;
use cua_driver_contract::Platform;
use serde_json::Value;
use std::{
    future::Future,
    sync::{Arc, OnceLock},
    time::Instant,
};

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
    fn terminate(&self, pid: u32) -> Result<Terminated, KillFault>;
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
    type ForegroundGuard: Foreground;
    /// Take the foreground for the window, or the app, a call names. Returns
    /// once the OS says who has it, which need not be the target.
    async fn acquire_foreground(
        &self,
        target: &ActivateWindow,
    ) -> Result<Self::ForegroundGuard, Refusal>;
    /// The window a menu call means when it names only the app.
    fn default_window(&self, _pid: u32) -> Option<u64> {
        None
    }
    async fn menu(&self, menu: Menu) -> Result<DeliveryOutcome, Refusal>;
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
    fn verify_window(&self, target: WindowTarget) -> Result<Self::VerifiedWindow, WindowFault>;
    /// Walk the window's accessibility tree within the budget. Runs beside
    /// [`Self::capture_window`].
    fn walk_tree(&self, window: &Self::VerifiedWindow, walk: &TreeWalk) -> RawTree<Self::Snapshot>;
    fn capture_window(&self, window: &Self::VerifiedWindow, request: ShotRequest) -> ShotRead;
    /// What the window system says of the window now, or why it no longer is
    /// the one that was read.
    fn window_facts(&self, window: &Self::VerifiedWindow) -> Result<WindowFacts, WindowFault>;
    /// The route [`Self::set_frame`] takes.
    const FRAME_ROUTE: ActionTransport;
    /// Write the window's rectangle, and read it back until it is the one
    /// asked for or the app has had its time.
    fn set_frame(
        &self,
        window: &Self::VerifiedWindow,
        frame: Rect,
    ) -> Result<FrameReadback, FrameFault>;
    /// Whether Chromium draws the window: its first tree takes longer.
    fn is_chromium(&self, _window: &Self::VerifiedWindow) -> bool {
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
    /// Write a control's value. Where it has to be typed,
    /// [`crate::typed_text::probe_and_burst`] says what to send and when to
    /// stop.
    async fn write_value(&self, input: Input<Self, String>) -> Result<DeliveryOutcome, Refusal>;
}

/// One OS with every pointer and keyboard action.
pub trait Desktop:
    Perform<Click> + Perform<Hover> + Perform<Drag> + Perform<Scroll> + Perform<Key> + Perform<Text>
{
}

impl<B> Desktop for B where
    B: Perform<Click>
        + Perform<Hover>
        + Perform<Drag>
        + Perform<Scroll>
        + Perform<Key>
        + Perform<Text>
{
}

pub struct DesktopTool<B> {
    backend: B,
    pub operation: Operation,
    definition: OnceLock<ToolDef>,
}

impl<B: Desktop> DesktopTool<B> {
    pub fn new(backend: B, operation: Operation) -> Self {
        Self {
            backend,
            operation,
            definition: OnceLock::new(),
        }
    }

    /// Defer the OS prompt check until the input has been parsed. Invalid
    /// requests cannot trigger display enumeration. The exact same resolved
    /// element is used for dispatch after the check.
    pub async fn invoke_checked(
        &self,
        args: Value,
        check: impl Future<Output = Result<(), Refusal>>,
        recorded: Option<Arc<DispatchClick>>,
    ) -> ToolResult {
        self.dispatch(args, check, recorded)
            .await
            .unwrap_or_else(|response| response)
    }

    async fn dispatch(
        &self,
        args: Value,
        check: impl Future<Output = Result<(), Refusal>>,
        recorded: Option<Arc<DispatchClick>>,
    ) -> Result<ToolResult, ToolResult> {
        use Operation::*;
        let os = &self.backend;
        Ok(match self.operation {
            Click => {
                let mut input = Input::click(os, &args)?;
                check.await?;
                input.action.recorded = recorded;
                said(&input).of(act::point(os, input).await)?
            }
            Hover => {
                let input = Input::hover(os, &args)?;
                check.await?;
                said(&input).of(act::point(os, input).await)?
            }
            Drag => {
                let input = Input::drag(os, &args)?;
                check.await?;
                said(&input).of(act::point(os, input).await)?
            }
            Scroll => {
                let input = Input::scroll(os, &args)?;
                check.await?;
                said(&input).of(act::point(os, input).await)?
            }
            PressKey => {
                let input = Input::key(os, &args)?;
                check.await?;
                said(&input).of(act::keys(os, input).await)?
            }
            TypeText => {
                let input = Input::text(os, &args)?;
                check.await?;
                said(&input).of(act::keys(os, input).await)?
            }
            SetValue => {
                let input = Input::value(os, &args)?;
                check.await?;
                said(&input).of(os.write_value(input).await)?
            }
            AgentDisplay | ParallelDrag | WindowReport => {
                extra::run(os, self.operation, &args).await?
            }
            Permissions => wire::permissions(os.permissions(PermissionRequest::parse(&args)).await),
            SetCursor => wire::cursor(os.cursor(CursorCommand::set(args)?).await?),
            CursorState => wire::cursor(os.cursor(CursorCommand::get(&args)?).await?),
            Desktop => observe::desktop(os, args).await?,
            Window => observe::window::window(os, &args).await?,
            Activate => {
                let target = ActivateWindow::parse(&args, &os.capabilities())?;
                activate::bring_to_front(os, target).await?
            }
            ListApps => apps::list(os).await?,
            ListWindows => windows::list(os, WindowFilter::parse(&args)?).await?,
            Launch => launch::launch(os, &args).await?,
            Kill => apps::kill(os, &args).await?,
            Menu => {
                let menu = windows::Menu::parse(args, |pid| os.default_window(pid))?;
                check.await?;
                let (pid, window, path) = (menu.pid, menu.window_id, menu.path.clone());
                let sent = os.menu(menu).await?;
                // The system picks how a menu command is delivered.
                let requested = match sent.record.actual_delivery {
                    Some(ActualDelivery::Foreground) => RequestedDelivery::Foreground,
                    _ => RequestedDelivery::Background,
                };
                let said = Said {
                    did: Did::Menu(path),
                    place: Place {
                        pid: Some(pid),
                        window: Some(window),
                        ..Place::default()
                    },
                    requested,
                };
                said.of(Ok(sent))?
            }
            SetFrame => frame::set_frame(os, parse_typed_input("set_window_frame", args)?).await?,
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
    /// The refusal keeps the mode that was asked for in its record.
    fn of(self, done: Result<DeliveryOutcome, Refusal>) -> Result<ToolResult, ToolResult> {
        match done {
            Ok(sent) => Ok(wire::delivered(
                &self.did,
                &self.place,
                sent,
                self.requested,
            )),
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

#[async_trait]
impl<B: Desktop> Tool for DesktopTool<B> {
    fn def(&self) -> &ToolDef {
        self.definition
            .get_or_init(|| self.operation.definition(B::PLATFORM))
    }

    fn has_independent_input_lane(&self, args: &Value) -> bool {
        self.operation == Operation::Drag
            && args["scope"] != "desktop"
            && DeliveryMode::from_args(args).is_background()
            && self.backend.capabilities().independent_drag
    }

    /// A driver that never prompts leaves its host's prompts alone.
    async fn protected_resource_ownership(
        &self,
        _adapter_id: &str,
        _args: &Value,
    ) -> ProtectedResourceOwnership {
        let silent = !self.backend.capabilities().prompts_for_permissions;
        if self.operation == Operation::Permissions && B::PLATFORM == Platform::Macos && silent {
            ProtectedResourceOwnership::DriverOwned
        } else {
            ProtectedResourceOwnership::UserOwned
        }
    }

    async fn protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> Result<Option<Value>, ProtectedResourceScopeError> {
        if self.operation != Operation::Kill || adapter_id != "process_control" {
            return Ok(None);
        }
        apps::process_scope(&self.backend, args).await.map(Some)
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        self.invoke_recorded(args, None).await
    }

    async fn invoke_recorded(&self, args: Value, click: Option<Arc<DispatchClick>>) -> ToolResult {
        self.invoke_checked(args, std::future::ready(Ok(())), click)
            .await
    }
}

pub fn register<B: Desktop>(
    registry: &mut ToolRegistry,
    backend: B,
    clipboard: Arc<dyn ClipboardBackend>,
    guard: impl Fn(DesktopTool<B>) -> Box<dyn Tool>,
) {
    use Operation::*;
    registry.recording.observe_with(Arc::new(backend.clone()));
    let os = backend.clone();
    registry.retain_hook(crate::session::register_scoped_session_end_hook(
        move |id| {
            os.snapshots().retire_session_screenshots(id);
            crate::agent_cursor::forget_input_origin(id);
        },
    ));
    let tool = |operation| DesktopTool::new(backend.clone(), operation);
    // Keep the ordered tools/list response stable, including the native
    // extension that each platform advertises alongside its related action.
    let mut extension = backend.extension();
    let mut add = |registry: &mut ToolRegistry, operations: &[Operation]| {
        for &op in operations {
            registry.register(guard(tool(op)));
            if let Some((_, native)) = extension.take_if(|(after, _)| *after == op) {
                registry.register(guard(tool(native)));
            }
        }
    };
    add(
        registry,
        &[
            ListApps,
            ListWindows,
            Window,
            Launch,
            Kill,
            Activate,
            SetFrame,
            Menu,
            Click,
            Hover,
            Drag,
            TypeText,
            PressKey,
            SetValue,
            Scroll,
        ],
    );
    register_clipboard_tools(registry, clipboard);
    add(registry, &[Desktop, SetCursor, CursorState, Permissions]);
}
