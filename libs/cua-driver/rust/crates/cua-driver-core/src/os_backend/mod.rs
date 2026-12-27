// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Desktop tools share a single adapter. The registry owns authorization,
//! target resolution and the input lane. Native code owns OS handles, native
//! events and the lifetime of observations made on that OS.

mod apps;
mod cursor;
pub use cursor::CursorCommand;
mod input;
pub use input::{
    desktop_input_result, invalid_pointer_arguments, scale_points, Click, Drag, FocusClick, Hover,
    Input, Key, Scroll, Text, FOCUS_CLICK_SETTLE,
};
mod observation;
mod schema;
mod window;

pub use apps::{
    launched_process_running, AppList, Applications, Launch, WindowFilter, LAUNCH_EXITED,
    LAUNCH_WITHOUT_WINDOW,
};
pub use observation::{append_summary_note, DesktopImage, WindowImage, WindowRead, WindowView};
pub use window::{menu_refusal, ActivateWindow, FrameReadback, Menu, WindowList};

use crate::{
    browser::platform::BrowserPlatform,
    call::Call,
    clipboard::{register_clipboard_tools, ClipboardBackend},
    delivery::DeliveryMode,
    image_utils::ScreenshotEncoding,
    protocol::ToolResult,
    recording::{DispatchClick, EvidenceSource},
    security_prompt::PromptInput,
    tool::{ProtectedResourceScopeError, Tool, ToolDef, ToolRegistry},
    tool_args::parse_typed_input,
};
use async_trait::async_trait;
use cua_driver_contract::{Platform, SetWindowFrameInput};
use serde_json::Value;
use std::{
    future::Future,
    sync::{Arc, OnceLock},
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
}

/// A clone shares the native session, snapshot store and capture service.
/// No native handles cross the platform boundary. As an [`EvidenceSource`] it
/// also shows the registry's recorder what each action did.
#[async_trait]
pub trait OsBackend: EvidenceSource + Clone + Send + Sync + 'static {
    const PLATFORM: Platform;
    type Snapshot: crate::observations::SnapshotPayload<Element: Send + Sync>;
    fn snapshots(&self) -> &crate::observations::Observations<Self::Snapshot>;

    /// Refuse a process that input may not reach, before anything about the
    /// target is resolved.
    fn admit_pid(&self, _pid: u32, _prompt: PromptInput) -> Result<(), ToolResult> {
        Ok(())
    }

    fn processes(&self) -> &dyn BrowserPlatform;
    fn applications(&self) -> AppList;
    async fn launch(&self, launch: Launch) -> ToolResult;
    async fn kill(&self, pid: u32) -> ToolResult;
    fn windows(&self, filter: WindowFilter) -> Result<WindowList, ToolResult>;
    async fn activate(&self, target: ActivateWindow) -> ToolResult;
    fn set_frame(&self, input: SetWindowFrameInput) -> Result<FrameReadback, String>;
    /// The window a menu call means when it names only the app.
    fn default_window(&self, _pid: u32) -> Option<u64> {
        None
    }
    async fn menu(&self, menu: Menu) -> ToolResult;
    const WALK_LIMITS: crate::walk_defaults::WalkLimits;
    /// Capture the primary display and encode it as `encoding`.
    fn capture(
        &self,
        session: Option<&str>,
        cap: Option<u32>,
        encoding: ScreenshotEncoding,
    ) -> Result<DesktopImage, ToolResult>;
    /// Register an actionable PNG desktop capture and return its `capture_id`.
    fn publish_desktop(
        &self,
        call: &Call,
        png: Vec<u8>,
        encoded: (u32, u32),
        native: (u32, u32),
    ) -> Result<Option<String>, ToolResult>;
    async fn display_info(&self) -> ToolResult;
    async fn pointer_location(&self) -> ToolResult;
    async fn observe(&self, request: WindowRead) -> ToolResult;
    async fn cursor(&self, command: CursorCommand) -> ToolResult;

    async fn click(&self, input: Input<Self, Click>) -> ToolResult;
    /// Wait until keys sent next reach the widget a focus click named. An
    /// adapter returns early only on proof that the click was handled or that
    /// the keys queue behind it; without one it waits [`FOCUS_CLICK_SETTLE`].
    async fn settle_focus_click(&self, _window_id: Option<u64>, _foreground: bool) {
        tokio::time::sleep(FOCUS_CLICK_SETTLE).await;
    }
    async fn hover(&self, hover: Hover) -> ToolResult;
    async fn drag(&self, input: Drag) -> ToolResult;
    async fn scroll(&self, input: Input<Self, Scroll>) -> ToolResult;
    async fn press_key(&self, input: Input<Self, Key>) -> ToolResult;
    async fn type_text(&self, input: Input<Self, Text>) -> ToolResult;
    async fn set_value(&self, input: Input<Self, String>) -> ToolResult;

    /// Whether a background window drag can run beside other input.
    fn independent_drag(&self) -> bool {
        false
    }
}

pub struct DesktopTool<B> {
    backend: B,
    pub operation: Operation,
    definition: OnceLock<ToolDef>,
}

impl<B: OsBackend> DesktopTool<B> {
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
        check: impl Future<Output = Option<ToolResult>>,
        recorded: Option<Arc<DispatchClick>>,
    ) -> ToolResult {
        self.dispatch(args, check, recorded)
            .await
            .unwrap_or_else(|response| response)
    }

    async fn dispatch(
        &self,
        args: Value,
        check: impl Future<Output = Option<ToolResult>>,
        recorded: Option<Arc<DispatchClick>>,
    ) -> Result<ToolResult, ToolResult> {
        use Operation::*;
        let os = &self.backend;
        Ok(match self.operation {
            Click => {
                let mut input = admit(Input::click(os, &args)?, check).await?;
                input.action.recorded = recorded;
                os.click(input).await
            }
            Hover => {
                let hover = input::Hover::parse(&args, B::PLATFORM)?;
                if let Some(window) = &hover.window {
                    os.admit_pid(window.pid, hover.call.prompt)?;
                }
                os.hover(admit(hover, check).await?).await
            }
            Drag => {
                os.drag(admit(input::Drag::parse(os, &args)?, check).await?)
                    .await
            }
            Scroll => {
                os.scroll(admit(Input::scroll(os, &args)?, check).await?)
                    .await
            }
            PressKey => {
                os.press_key(admit(Input::key(os, &args)?, check).await?)
                    .await
            }
            TypeText => {
                os.type_text(admit(Input::text(os, &args)?, check).await?)
                    .await
            }
            SetValue => {
                os.set_value(admit(Input::value(os, &args)?, check).await?)
                    .await
            }
            SetCursor => os.cursor(CursorCommand::set(args)?).await,
            CursorState => os.cursor(CursorCommand::get(&args)?).await,
            Desktop => observation::desktop(os, args).await?,
            Window => {
                os.observe(WindowRead::parse(&args, B::PLATFORM, B::WALK_LIMITS)?)
                    .await
            }
            Activate => {
                os.activate(ActivateWindow::parse(&args, B::PLATFORM)?)
                    .await
            }
            ListApps => apps::list(os).await?,
            ListWindows => {
                let filter = WindowFilter::parse(&args)?;
                let os = os.clone();
                crate::desktop_state::spawn_blocking(move || {
                    os.windows(filter).map(|list| list.finish(B::PLATFORM))
                })
                .await
                .map_err(task_error)??
            }
            Launch => {
                let launch = apps::Launch::parse(&args)?;
                crate::desktop_state::desktop().note_activation();
                os.launch(launch).await
            }
            Kill => os.kill(apps::kill_target(os, &args).await?).await,
            Menu => {
                let menu = window::Menu::parse(args, |pid| os.default_window(pid))?;
                os.menu(admit(menu, check).await?).await
            }
            SetFrame => window::set_frame(os, parse_typed_input("set_window_frame", args)?).await?,
        })
    }
}

#[async_trait]
impl<B: OsBackend> Tool for DesktopTool<B> {
    fn def(&self) -> &ToolDef {
        self.definition
            .get_or_init(|| self.operation.definition(B::PLATFORM))
    }

    fn has_independent_input_lane(&self, args: &Value) -> bool {
        self.operation == Operation::Drag
            && args["scope"] != "desktop"
            && DeliveryMode::from_args(args).is_background()
            && self.backend.independent_drag()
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
        self.invoke_checked(args, std::future::ready(None), click)
            .await
    }
}

pub fn register<B: OsBackend>(
    registry: &mut ToolRegistry,
    backend: B,
    clipboard: Arc<dyn ClipboardBackend>,
    platform_tool: (Operation, Box<dyn Tool>),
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
    let mut extension = Some(platform_tool);
    let mut add = |registry: &mut ToolRegistry, operations: &[Operation]| {
        for &op in operations {
            registry.register(guard(tool(op)));
            if let Some((_, native)) = extension.take_if(|(after, _)| *after == op) {
                registry.register(native);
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
    add(registry, &[Desktop, SetCursor, CursorState]);
}

async fn admit<T>(
    input: T,
    check: impl Future<Output = Option<ToolResult>>,
) -> Result<T, ToolResult> {
    match check.await {
        Some(refusal) => Err(refusal),
        None => Ok(input),
    }
}

fn task_error(error: tokio::task::JoinError) -> ToolResult {
    ToolResult::error(format!("Task error: {error}"))
}
