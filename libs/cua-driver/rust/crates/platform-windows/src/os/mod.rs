// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The native steps behind [`cua_driver_core::os::Os`]. Each
//! asks the desktop one thing and returns what it said; the order of the
//! steps, their state and the answer a client reads belong to core.

mod apps;
mod click;
mod defaults;
mod dialog;
mod drag;
mod frame;
mod front;
mod hover;
mod key;
mod launch;
mod menu;
pub(crate) mod observe;
pub(crate) mod permissions;
mod process;
mod report;
pub(crate) mod screen;
mod scroll;
pub(crate) mod target;
mod text;
mod value;
mod windows;

use crate::{
    focus::{Front, Fronted},
    uia::Snapshots,
};
use async_trait::async_trait;
use cua_driver_contract::Platform;
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery},
    browser::platform::BrowserPlatform,
    capture_runtime::CaptureService,
    config_tools::DriverConfig,
    os::{
        ActivateWindow, Activation, AppList, Button, Click, CursorAnswer, CursorCommand,
        DeliveryOutcome, Display, Drag, Extra, ExtraAnswer, FrameReadback, Hover, ImageLimits,
        Input, Key, Launch, Launched, Menu, Os, OsCapabilities, PermissionReport,
        PermissionRequest, Pointer, RawDesktop, RawTree, Rect, Refusal, Scroll, Sent, ShotRead,
        ShotRequest, Terminated, Text, TreeWalk, WindowFacts, WindowInventory, WindowScope,
        WindowTarget,
    },
    window_target::TargetResolver,
};
use cursor_overlay::CursorRegistry;
use std::sync::{Arc, RwLock};
use target::cursor_controls;

#[derive(Clone)]
pub(crate) struct State {
    pub(crate) snapshots: Arc<Snapshots>,
    pub(crate) cursor_registry: Arc<CursorRegistry>,
    pub(crate) config: Arc<RwLock<DriverConfig>>,
    pub(crate) captures: Option<Arc<CaptureService>>,
    /// Whether this runtime enabled the Windows cursor-overlay renderer.
    pub(crate) cursor_overlay_enabled: bool,
}

impl State {
    pub(crate) fn new(
        capture_service: Option<Arc<CaptureService>>,
        cursor_overlay_enabled: bool,
    ) -> Arc<Self> {
        let snapshots = Arc::new(Snapshots::new());
        // A dialog is its own window but its UIA elements are nested in the
        // owner's tree, so the owner's tokens must accept the dialog's id.
        snapshots.set_window_owner_resolver(Arc::new(crate::win32::window_owner));
        let config = DriverConfig::load(observe::WALK_LIMITS, 1568);
        Arc::new(Self {
            snapshots,
            cursor_registry: Arc::new(CursorRegistry::new()),
            config: Arc::new(RwLock::new(config)),
            captures: capture_service,
            cursor_overlay_enabled,
        })
    }
}

#[derive(Clone)]
pub(crate) struct Native {
    pub(crate) state: Arc<State>,
    pub(crate) host: permissions::Host,
}

#[cfg(test)]
impl Native {
    pub(crate) fn for_test() -> Self {
        Self {
            state: State::new(None, false),
            host: permissions::Host::default(),
        }
    }

    fn tool(
        &self,
        operation: cua_driver_core::wire::Operation,
    ) -> cua_driver_core::wire::TestOperation<Self> {
        cua_driver_core::wire::TestOperation::new(self.clone(), operation)
    }
}

#[async_trait]
impl Os for Native {
    const PLATFORM: Platform = Platform::Windows;

    type Snapshot = crate::uia::snapshot::UiaSnapshot;
    fn bind(&self, rows: Arc<Snapshots>, captures: Arc<CaptureService>) -> Self {
        let mut state = (*self.state).clone();
        rows.set_window_owner_resolver(Arc::new(crate::win32::window_owner));
        state.snapshots = rows;
        state.captures = Some(captures);
        Self {
            state: Arc::new(state),
            host: self.host.clone(),
        }
    }
    const TARGETS: Option<TargetResolver> = Some(TargetResolver {
        window_owner: Some(crate::win32::window_owner_pid),
        token_owner: true,
        front_app: Some(windows::front_app),
        ..TargetResolver::new(crate::registry::native::pid_window_target_candidates)
    });
    fn snapshots(&self) -> &cua_driver_core::observations::Observations<Self::Snapshot> {
        &self.state.snapshots
    }
    async fn processes(&self, pid: i64) -> Option<cua_driver_core::browser::ProcessFingerprint> {
        crate::browser_platform::WindowsBrowserPlatform
            .process_fingerprint(pid)
            .await
    }
    fn capabilities(&self) -> OsCapabilities {
        OsCapabilities::WINDOWS
    }
    async fn cursor(&self, command: CursorCommand) -> Result<CursorAnswer, Refusal> {
        cursor_controls(&self.state).apply(command).await
    }
    /// Foreground keys queue behind the click in the system input queue.
    /// Posted keys go to the focused child, which no event ties to the click.
    async fn settle_focus_click(&self, _window_id: Option<u64>, foreground: bool) {
        if !foreground {
            tokio::time::sleep(cua_driver_core::os::FOCUS_CLICK_SETTLE).await;
        }
    }
    fn independent_window_input(&self, input: cua_driver_core::os::WindowInput) -> bool {
        use crate::input::delivery::{is_winui3_target_window, posted_input_reaches, Event};
        use cua_driver_core::os::WindowInput::*;
        let (window, event) = match input {
            Key { window_id } => (window_id, Event::Key),
            Text { window_id } => (window_id, Event::Text),
        };
        !crate::input::has_chromium_descendant(window)
            && !crate::input::is_chromium_target_window(window)
            && !is_winui3_target_window(window)
            && posted_input_reaches(window, event)
    }
    fn window_turn(&self, window_id: u64) -> Option<u64> {
        let window = ::windows::Win32::Foundation::HWND(window_id as *mut _);
        Some(crate::input::mouse::root_of(window).0 as u64)
    }
    const WALK_LIMITS: cua_driver_core::walk_defaults::WalkLimits = observe::WALK_LIMITS;
    const FRAME_ROUTE: ActionTransport = ActionTransport::WindowsSetWindowPos;
    type Window = observe::Window;
    fn set_frame(&self, window: &observe::Window, to: Rect) -> Result<FrameReadback, Refusal> {
        frame::set(window, to)
    }
    fn verify_window(&self, target: WindowTarget) -> Result<observe::Window, Refusal> {
        observe::verify(target)
    }
    fn walk_tree(&self, window: &observe::Window, walk: &TreeWalk) -> RawTree<Self::Snapshot> {
        observe::walk(window, walk)
    }
    fn capture_window(&self, window: &observe::Window, _request: ShotRequest) -> ShotRead {
        observe::capture(window, false).into()
    }
    fn capture_isolated_window(
        &self,
        window: &observe::Window,
        _: ShotRequest,
        _: &cua_driver_core::os::ShotRecorder,
    ) -> ShotRead {
        observe::capture(window, true).into()
    }
    fn window_facts(&self, window: &observe::Window) -> Result<WindowFacts, Refusal> {
        Ok(observe::facts(window))
    }
    fn image_limits(&self, _session: Option<&str>) -> ImageLimits {
        ImageLimits {
            window: self.state.config.read().unwrap().max_image_dimension,
            desktop: 0,
        }
    }
    fn captures(&self) -> Option<&CaptureService> {
        self.state.captures.as_deref()
    }
    fn window_action_size(&self, target: WindowTarget) -> Result<(u32, u32), Refusal> {
        let hwnd = target.window.0;
        if crate::win32::window_owner_pid(hwnd) != Some(target.pid.0) {
            return Err(Refusal::failed("The captured window changed owners."));
        }
        let (image, ..) = crate::capture::screenshot_window_image_with_source(hwnd, false)?;
        Ok(image.dimensions()?)
    }
    fn capture_display(&self, display_id: Option<&str>, _cap: u32) -> Result<RawDesktop, Refusal> {
        screen::capture_display(display_id, None)
    }
    fn capture_display_filtered(
        &self,
        display_id: Option<&str>,
        _cap: u32,
        filter: &cua_driver_core::CaptureFilter,
    ) -> Result<RawDesktop, Refusal> {
        screen::capture_display(display_id, (!filter.is_empty()).then_some(filter))
    }
    fn frontmost(&self) -> cua_driver_core::active_context::Frontmost {
        screen::frontmost().unwrap_or_default()
    }
    fn browser_tabs(
        &self,
        query: &cua_driver_core::browser::tabs::BrowserQuery<'_>,
    ) -> Result<cua_driver_core::browser::tabs::BrowserReport, Refusal> {
        crate::uia::browser_tabs::inspect(query)
    }
    fn window_owner(&self, id: u64) -> Option<u32> {
        crate::win32::window_owner_pid(id)
    }
    fn hosted_app(&self, pid: u32, id: u64) -> Option<u32> {
        crate::win32::windows::hosted_app_pid(pid, id)
    }
    fn app_identifiers(&self, pid: u32, _window: Option<u64>) -> Vec<String> {
        screen::identifiers(pid)
    }
    fn lock_state(&self) -> cua_driver_core::screen_lock::LockState {
        crate::diagnostics::lock_state()
    }
    fn admit_capture(&self) -> anyhow::Result<()> {
        use cua_driver_core::screen_lock::{admit, LockScope};
        admit(LockScope::Capture, &self.lock_state(), None)
    }
    fn display(&self) -> Result<Display, Refusal> {
        screen::display()
    }
    fn pointer(&self) -> Result<Option<Pointer>, Refusal> {
        screen::pointer()
    }
    fn windows(&self, scope: WindowScope<'_>) -> Result<WindowInventory, Refusal> {
        Ok(windows::list(scope))
    }
    async fn bring_forward(&self, target: &ActivateWindow) -> Result<Activation, Refusal> {
        front::bring(target).await
    }
    async fn click(&self, input: Input<Self, Click>) -> Sent {
        self.send_click(input).await
    }
    async fn aim_button(&self, input: Input<Self, Click>) -> Result<Button, Refusal> {
        self.button_target(input).await
    }
    fn pointer_down(&self, button: &Button) -> Sent {
        crate::input::mouse::post_button(button, true)?;
        Ok(button.sent(ActionTransport::WindowsPostMessage))
    }
    fn pointer_up(&self, button: &Button) -> Sent {
        crate::input::mouse::post_button(button, false)?;
        Ok(button.sent(ActionTransport::WindowsPostMessage))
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
    type Front = Front;
    type ForegroundGuard = Fronted;
    fn acquire_foreground(&self, front: Front) -> Result<Fronted, Refusal> {
        Fronted::acquire(front)
    }
    fn applications(&self) -> AppList {
        apps::applications()
    }
    fn launch_app_candidates(&self) -> Arc<[cua_driver_core::default_apps::Candidate]> {
        defaults::fresh_candidates().into()
    }
    fn preferred_app_candidates(&self) -> Arc<[cua_driver_core::default_apps::Candidate]> {
        defaults::candidates()
    }
    async fn launch(&self, launch: Launch) -> Result<Launched, Refusal> {
        launch::launch(launch, None).await
    }
    async fn launch_default_browser(
        &self,
        launch: Launch,
        browser: cua_driver_core::PreferredApp,
    ) -> Result<Launched, Refusal> {
        launch::launch(launch, Some(browser)).await
    }
    fn terminate(&self, pid: u32) -> Result<Terminated, Refusal> {
        process::terminate(pid)
    }
    async fn permissions(&self, _request: PermissionRequest) -> PermissionReport {
        permissions::read(self.host.clone()).await
    }
    async fn extra(&self, extra: Extra) -> Result<ExtraAnswer, Refusal> {
        match extra {
            Extra::WindowReport { pid } => report::read(pid).await,
            _ => Err(Refusal::failed("this OS has no such tool")),
        }
    }
}

#[cfg(test)]
pub(crate) fn live_uia_root_snapshot() -> crate::uia::snapshot::UiaSnapshot {
    use ::windows::core::Interface;
    use ::windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    };
    use ::windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};
    static ROOT_READ: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _serial = ROOT_READ
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let root = unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let uia: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).unwrap();
        uia.GetRootElement().unwrap()
    };
    let node = crate::uia::UiaNode {
        element_index: Some(0),
        control_type: "Pane".to_owned(),
        enabled: Some(true),
        element_ptr: root.into_raw() as usize,
        ..Default::default()
    };
    crate::uia::snapshot::UiaSnapshot::from_nodes(
        &mut [node],
        crate::uia::snapshot::SnapshotKind::Uia,
    )
}

/// Run `job` where it may block, in the order of the call.
async fn blocking<T: Send + 'static>(
    job: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Refusal> {
    let done = cua_driver_core::desktop_state::spawn_blocking(job).await;
    done.map_err(Refusal::task)
}

/// Messages in the queue of one window, which stays where it is.
fn posted() -> DeliveryOutcome {
    let route = ActionTransport::WindowsPostMessage;
    DeliveryOutcome::sent(route, ActualDelivery::Background)
}

/// System queue input to the window in front.
fn in_front() -> DeliveryOutcome {
    let route = ActionTransport::WindowsSendInput;
    DeliveryOutcome::sent(route, ActualDelivery::Foreground)
}

/// System queue input to whatever is there on the desktop.
fn on_desktop() -> DeliveryOutcome {
    DeliveryOutcome::untargeted(ActionTransport::WindowsSendInput)
}
