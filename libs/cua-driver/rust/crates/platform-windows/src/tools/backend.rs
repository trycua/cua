// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::impl_::ToolState;
use crate::os::{front, launch, observe, process, screen, windows};
use async_trait::async_trait;
use cua_driver_contract::{Platform, SetWindowFrameInput};
use cua_driver_core::{
    browser::platform::BrowserPlatform,
    capture_runtime::CaptureService,
    os_backend::{
        ActivateWindow, Activation, Answer, AppList, Click, CursorCommand, DeliveryOutcome,
        Display, Drag, FrameReadback, Hover, Input, Key, KillFault, Launch, Launched, Menu,
        OsBackend, Pid, Pointer, RawDesktop, RawTree, Refusal, Scroll, ShotRead, ShotRequest,
        Terminated, Text, TreeWalk, WindowFacts, WindowFault, WindowInventory, WindowScope,
        WindowTarget,
    },
};
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct Native {
    pub(crate) state: Arc<ToolState>,
}

#[cfg(test)]
impl ToolState {
    pub(super) fn tool(
        self: &Arc<Self>,
        operation: cua_driver_core::os_backend::Operation,
    ) -> cua_driver_core::os_backend::DesktopTool<Native> {
        cua_driver_core::os_backend::DesktopTool::new(
            Native {
                state: self.clone(),
            },
            operation,
        )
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
    async fn cursor(&self, command: CursorCommand) -> Result<Answer, Refusal> {
        super::impl_::cursor_controls(&self.state)
            .apply(command)
            .await
    }
    async fn click(&self, input: Input<Self, Click>) -> Result<DeliveryOutcome, Refusal> {
        self.deliver_click(input).await
    }
    /// Foreground keys queue behind the click in the system input queue.
    /// Posted keys go to the focused child, which no event ties to the click.
    async fn settle_focus_click(&self, _window_id: Option<u64>, foreground: bool) {
        if !foreground {
            tokio::time::sleep(cua_driver_core::os_backend::FOCUS_CLICK_SETTLE).await;
        }
    }
    async fn hover(&self, hover: Hover) -> Result<DeliveryOutcome, Refusal> {
        self.move_pointer(hover).await
    }
    async fn press_key(&self, input: Input<Self, Key>) -> Result<DeliveryOutcome, Refusal> {
        self.deliver_press_key(input).await
    }
    async fn type_text(&self, input: Input<Self, Text>) -> Result<DeliveryOutcome, Refusal> {
        self.deliver_type_text(input).await
    }
    async fn scroll(&self, input: Input<Self, Scroll>) -> Result<DeliveryOutcome, Refusal> {
        self.deliver_scroll(input).await
    }
    async fn drag(&self, drag: Drag) -> Result<DeliveryOutcome, Refusal> {
        self.deliver_drag(drag).await
    }
    async fn set_value(&self, input: Input<Self, String>) -> Result<DeliveryOutcome, Refusal> {
        self.deliver_set_value(input).await
    }
    const WALK_LIMITS: cua_driver_core::walk_defaults::WalkLimits = observe::WALK_LIMITS;
    type VerifiedWindow = observe::Window;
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
        super::list_apps::applications()
    }
    async fn launch(&self, launch: Launch) -> Result<Launched, Refusal> {
        launch::launch(launch).await
    }
    fn terminate(&self, pid: u32) -> Result<Terminated, KillFault> {
        process::terminate(pid)
    }
    fn set_frame(&self, input: SetWindowFrameInput) -> Result<FrameReadback, String> {
        super::set_window_frame::set_frame(input)
    }
    async fn menu(&self, menu: Menu) -> Result<DeliveryOutcome, Refusal> {
        super::invoke_menu::menu(menu).await
    }
}
