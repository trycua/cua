// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::impl_::ToolState;
use crate::os::{front, launch, process, screen, windows};
use async_trait::async_trait;
use cua_driver_contract::{Platform, SetWindowFrameInput};
use cua_driver_core::{
    browser::platform::BrowserPlatform,
    os_backend::{
        ActivateWindow, Activation, Answer, AppList, Click, CursorCommand, DeliveryOutcome,
        Display, Drag, FrameFailure, FrameReadback, FrameSize, Hover, Input, Key, KillFault,
        Launch, Launched, Menu, OsBackend, Pid, Pointer, RawDesktop, RawWindowObservation, Refusal,
        Scroll, Terminated, Text, WindowInventory, WindowRead, WindowScope, WindowTarget,
    },
    screen_lock::ScreenshotPublish,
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
    const WALK_LIMITS: cua_driver_core::walk_defaults::WalkLimits =
        super::get_window_state::WALK_LIMITS;
    async fn observe(
        &self,
        read: &WindowRead,
    ) -> Result<RawWindowObservation<Self::Snapshot>, Refusal> {
        self.observe_window(read).await
    }
    fn publish_window(
        &self,
        call: &cua_driver_core::call::Call,
        window: WindowTarget,
        png: Option<Vec<u8>>,
        size: FrameSize,
    ) -> Result<ScreenshotPublish<Option<String>>, Refusal> {
        let (Some(png), Some(bridge)) = (png, &self.state.capture_bridge) else {
            return Ok(ScreenshotPublish::Published(None));
        };
        let geometry = crate::capture_admission::CaptureGeometry::new(
            size.delivered.0,
            size.delivered.1,
            size.original.0,
            size.original.1,
        )
        .map_err(|error| Refusal::failed(format!("Window capture geometry is invalid: {error}")))?;
        let target = crate::capture_admission::WindowsCaptureTarget::Window {
            pid: window.pid.0,
            window_id: window.window.0,
        };
        bridge
            .publish(call, png, target, geometry)
            .map(ScreenshotPublish::Published)
            .map_err(|error| Refusal::failed(format!("Window capture publication failed: {error}")))
    }
    fn undelivered(
        &self,
        _window: WindowTarget,
        error: anyhow::Error,
    ) -> Result<FrameFailure, Refusal> {
        Err(Refusal::failed(format!("Error: {error}")))
    }
    fn capture_display(&self, _cap: u32) -> Result<RawDesktop, Refusal> {
        Ok(screen::capture_display()?)
    }
    fn publish_desktop(
        &self,
        call: &cua_driver_core::call::Call,
        png: Vec<u8>,
        encoded: (u32, u32),
        native: (u32, u32),
    ) -> Result<Option<String>, Refusal> {
        let Some(bridge) = &self.state.capture_bridge else {
            return Ok(None);
        };
        let geometry = crate::capture_admission::CaptureGeometry::new(
            encoded.0, encoded.1, native.0, native.1,
        )
        .map_err(|error| {
            Refusal::failed(format!("Desktop capture geometry is invalid: {error}"))
        })?;
        bridge
            .publish(
                call,
                png,
                crate::capture_admission::WindowsCaptureTarget::PrimaryDesktop,
                geometry,
            )
            .map_err(|error| {
                Refusal::failed(format!("Desktop capture publication failed: {error}"))
            })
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
