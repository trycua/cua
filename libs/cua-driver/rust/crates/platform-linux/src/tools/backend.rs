// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::impl_::ToolState;
use async_trait::async_trait;
use cua_driver_contract::{Platform, SetWindowFrameInput};
use cua_driver_core::{
    browser::platform::BrowserPlatform,
    image_utils::ScreenshotEncoding,
    os_backend::{
        ActivateWindow, AppList, Click, CursorCommand, DesktopImage, Drag, FrameReadback, Hover,
        Input, Key, Launch, Menu, OsBackend, Scroll, Text, WindowFilter, WindowList, WindowRead,
    },
    protocol::ToolResult,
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
    const PLATFORM: Platform = Platform::Linux;

    type Snapshot = crate::atspi::snapshot::AtspiSnapshot;
    fn snapshots(&self) -> &cua_driver_core::observations::Observations<Self::Snapshot> {
        &self.state.snapshots
    }
    fn processes(&self) -> &dyn BrowserPlatform {
        &crate::browser_platform::LinuxBrowserPlatform
    }
    async fn cursor(&self, command: CursorCommand) -> ToolResult {
        super::impl_::cursor_controls(&self.state)
            .apply(command)
            .await
    }
    async fn click(&self, input: Input<Self, Click>) -> ToolResult {
        self.deliver_click(input).await
    }
    async fn settle_focus_click(&self, window_id: Option<u64>, _foreground: bool) {
        use cua_driver_core::os_backend::FOCUS_CLICK_SETTLE;
        let Some(window) = window_id else {
            return tokio::time::sleep(FOCUS_CLICK_SETTLE).await;
        };
        let _ = cua_driver_core::desktop_state::spawn_blocking(move || {
            crate::input::settle_client(window, FOCUS_CLICK_SETTLE)
        })
        .await;
    }
    async fn hover(&self, hover: Hover) -> ToolResult {
        self.move_pointer(hover).await
    }
    async fn press_key(&self, input: Input<Self, Key>) -> ToolResult {
        self.deliver_press_key(input).await
    }
    async fn type_text(&self, input: Input<Self, Text>) -> ToolResult {
        self.deliver_type_text(input).await
    }
    async fn scroll(&self, input: Input<Self, Scroll>) -> ToolResult {
        self.deliver_scroll(input).await
    }
    async fn drag(&self, drag: Drag) -> ToolResult {
        self.deliver_drag(drag).await
    }
    async fn set_value(&self, input: Input<Self, String>) -> ToolResult {
        self.deliver_set_value(input).await
    }
    const WALK_LIMITS: cua_driver_core::walk_defaults::WalkLimits =
        super::get_window_state::WALK_LIMITS;
    async fn observe(&self, request: WindowRead) -> ToolResult {
        self.observe_window(request).await
    }
    fn capture(
        &self,
        session: Option<&str>,
        cap: Option<u32>,
        encoding: ScreenshotEncoding,
    ) -> Result<DesktopImage, ToolResult> {
        self.capture_desktop(session, cap, encoding)
    }
    fn publish_desktop(
        &self,
        call: &cua_driver_core::call::Call,
        png: Vec<u8>,
        encoded: (u32, u32),
        native: (u32, u32),
    ) -> Result<Option<String>, ToolResult> {
        crate::capture_action_frame::publish_desktop(
            &self.state.capture_service,
            call,
            &png,
            encoded,
            native,
        )
        .map(Some)
        .map_err(|err| ToolResult::error(format!("Capture error: {err}")))
    }
    async fn display_info(&self) -> ToolResult {
        super::get_desktop_state::display_metadata().await
    }
    async fn pointer_location(&self) -> ToolResult {
        super::get_desktop_state::pointer_metadata().await
    }
    fn windows(&self, filter: WindowFilter) -> Result<WindowList, ToolResult> {
        super::list_windows::windows(filter)
    }
    async fn activate(&self, target: ActivateWindow) -> ToolResult {
        self.bring_to_front(target).await
    }
    fn applications(&self) -> AppList {
        super::list_apps::applications()
    }
    async fn launch(&self, launch: Launch) -> ToolResult {
        super::launch_app::launch(launch).await
    }
    async fn kill(&self, pid: u32) -> ToolResult {
        super::kill_app::kill(pid).await
    }
    fn set_frame(&self, input: SetWindowFrameInput) -> Result<FrameReadback, String> {
        super::set_window_frame::set_frame(input)
    }
    async fn menu(&self, menu: Menu) -> ToolResult {
        super::invoke_menu::menu(menu).await
    }
    fn independent_drag(&self) -> bool {
        // The native synthetic seat refuses if unavailable. It cannot fall
        // back to primary-seat input after admission.
        crate::wayland::agent_seat::serves_session()
    }
}
