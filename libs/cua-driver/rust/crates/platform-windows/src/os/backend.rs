// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! [`OsBackend`] on Windows, and the state its adapters share.

use super::{
    apps, frame, front, launch, menu, observe, permissions, process, report, screen,
    target::cursor_controls, windows,
};
use crate::capture_admission::WindowsCaptureBridge;
use crate::uia::Snapshots;
use async_trait::async_trait;
use cua_driver_contract::Platform;
use cua_driver_core::{
    action_record::ActionTransport,
    browser::platform::BrowserPlatform,
    capture_runtime::CaptureService,
    config_tools::DriverConfig,
    os_backend::{
        ActivateWindow, Activation, AppList, CursorAnswer, CursorCommand, DeliveryOutcome, Display,
        Extra, ExtraAnswer, FrameFault, FrameReadback, Input, KillFault, Launch, Launched, Menu,
        Operation, OsBackend, OsCapabilities, PermissionReport, PermissionRequest, Pid, Pointer,
        RawDesktop, RawTree, Rect, Refusal, ShotRead, ShotRequest, Terminated, TreeWalk,
        WindowFacts, WindowFault, WindowInventory, WindowScope, WindowTarget,
    },
};
use cursor_overlay::CursorRegistry;
use std::sync::{Arc, RwLock};

pub(crate) struct ToolState {
    pub(crate) snapshots: Arc<Snapshots>,
    pub(crate) cursor_registry: Arc<CursorRegistry>,
    pub(crate) config: Arc<RwLock<DriverConfig>>,
    pub(crate) capture_bridge: Option<Arc<WindowsCaptureBridge>>,
    /// Whether this runtime enabled the Windows cursor-overlay renderer.
    pub(crate) cursor_overlay_enabled: bool,
}

impl ToolState {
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
            capture_bridge: capture_service.map(WindowsCaptureBridge::new),
            cursor_overlay_enabled,
        })
    }
}

#[derive(Clone)]
pub(crate) struct Native {
    pub(crate) state: Arc<ToolState>,
    pub(crate) host: permissions::Host,
}

#[cfg(test)]
impl Native {
    pub(crate) fn for_test() -> Self {
        Self {
            state: ToolState::new(None, false),
            host: permissions::Host::default(),
        }
    }

    pub(super) fn tool(
        &self,
        operation: Operation,
    ) -> cua_driver_core::os_backend::DesktopTool<Self> {
        cua_driver_core::os_backend::DesktopTool::new(self.clone(), operation)
    }
}

#[async_trait]
impl OsBackend for Native {
    const PLATFORM: Platform = Platform::Windows;

    type Snapshot = crate::uia::snapshot::UiaSnapshot;
    fn snapshots(&self) -> &cua_driver_core::observations::Observations<Self::Snapshot> {
        &self.state.snapshots
    }
    fn processes(&self) -> &dyn BrowserPlatform {
        &crate::browser_platform::WindowsBrowserPlatform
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
            tokio::time::sleep(cua_driver_core::os_backend::FOCUS_CLICK_SETTLE).await;
        }
    }
    async fn write_value(&self, input: Input<Self, String>) -> Result<DeliveryOutcome, Refusal> {
        self.write(input).await
    }
    const WALK_LIMITS: cua_driver_core::walk_defaults::WalkLimits = observe::WALK_LIMITS;
    const FRAME_ROUTE: ActionTransport = ActionTransport::WindowsSetWindowPos;
    type VerifiedWindow = observe::Window;
    fn set_frame(&self, window: &observe::Window, to: Rect) -> Result<FrameReadback, FrameFault> {
        frame::set(window, to)
    }
    fn verify_window(&self, target: WindowTarget) -> Result<observe::Window, WindowFault> {
        observe::verify(target)
    }
    fn walk_tree(&self, window: &observe::Window, walk: &TreeWalk) -> RawTree<Self::Snapshot> {
        observe::walk(window, walk)
    }
    fn capture_window(&self, window: &observe::Window, _request: ShotRequest) -> ShotRead {
        observe::capture(window).into()
    }
    fn window_facts(&self, window: &observe::Window) -> Result<WindowFacts, WindowFault> {
        Ok(observe::facts(window))
    }
    fn window_image_cap(&self, _session: Option<&str>) -> u32 {
        self.state.config.read().unwrap().max_image_dimension
    }
    fn captures(&self) -> Option<&CaptureService> {
        let bridge = self.state.capture_bridge.as_ref()?;
        Some(bridge.service())
    }
    fn capture_display(&self, _cap: u32) -> Result<RawDesktop, Refusal> {
        Ok(screen::capture_display()?)
    }
    fn display(&self) -> Result<Display, Refusal> {
        Ok(screen::display())
    }
    fn pointer(&self) -> Result<Option<Pointer>, Refusal> {
        screen::pointer()
    }
    fn windows(&self, scope: WindowScope<'_>) -> Result<WindowInventory, Refusal> {
        Ok(windows::list(scope))
    }
    fn front_app(&self) -> Option<(Pid, String)> {
        Some(windows::front_app())
    }
    type ForegroundGuard = Activation;
    async fn acquire_foreground(&self, target: &ActivateWindow) -> Result<Activation, Refusal> {
        front::acquire(target).await
    }
    fn applications(&self) -> AppList {
        apps::applications()
    }
    async fn launch(&self, launch: Launch) -> Result<Launched, Refusal> {
        launch::launch(launch).await
    }
    fn terminate(&self, pid: u32) -> Result<Terminated, KillFault> {
        process::terminate(pid)
    }
    async fn menu(&self, menu: Menu) -> Result<DeliveryOutcome, Refusal> {
        menu::invoke(menu).await
    }
    async fn permissions(&self, _request: PermissionRequest) -> PermissionReport {
        permissions::read(self.host.clone()).await
    }
    fn extension(&self) -> Option<(Operation, Operation)> {
        Some((Operation::Menu, Operation::WindowReport))
    }
    async fn extra(&self, extra: Extra) -> Result<ExtraAnswer, Refusal> {
        match extra {
            Extra::WindowReport { pid } => report::read(pid).await,
            _ => Err(Refusal::failed("This OS has no such tool.")),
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
        name: None,
        value: None,
        automation_id: None,
        help_text: None,
        actions: Vec::new(),
        enabled: Some(true),
        selected: None,
        is_password: None,
        element_ptr: root.into_raw() as usize,
        center_x: 0,
        center_y: 0,
        rect: None,
        msaa_role: None,
        depth: 0,
        parent_element_index: None,
        in_web_content: false,
    };
    crate::uia::snapshot::UiaSnapshot::from_nodes(
        &mut [node],
        crate::uia::snapshot::SnapshotKind::Uia,
    )
}
