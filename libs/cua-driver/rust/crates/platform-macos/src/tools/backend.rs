// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::ToolState;
use async_trait::async_trait;
use cua_driver_contract::{Platform, SetWindowFrameInput};
use cua_driver_core::{
    browser::platform::BrowserPlatform,
    os_backend::{
        ActivateWindow, AppList, Click, CursorCommand, DesktopImage, Drag, FrameReadback, Hover,
        Input, Key, Launch, Menu, OsBackend, Scroll, WindowFilter, WindowList, WindowRead,
    },
    protocol::ToolResult,
};
use serde_json::Value;
use std::sync::Arc;

#[derive(Clone)]
pub(super) struct Native {
    pub(super) state: Arc<ToolState>,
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
    const PLATFORM: Platform = Platform::Macos;

    type Snapshot = crate::ax::snapshot::AxSnapshot;
    fn snapshots(&self) -> &cua_driver_core::snapshot_store::SnapshotStore<Self::Snapshot> {
        &self.state.snapshots
    }
    fn target_pid(&self, args: &Value) -> Result<u32, ToolResult> {
        let pid = self.snapshots().target_pid(args)?;
        crate::security_prompt::refuse_pid(
            cua_driver_core::security_prompt::PromptInput::from_args(args),
            pid,
        )?;
        Ok(pid as u32)
    }
    fn processes(&self) -> &dyn BrowserPlatform {
        &crate::browser::MacOsBrowserPlatform
    }
    async fn cursor(&self, command: CursorCommand) -> ToolResult {
        super::cursor_tools::controls(&self.state)
            .apply(command)
            .await
    }
    async fn click(&self, input: Input<Self, Click>) -> ToolResult {
        self.deliver_click(input).await
    }
    async fn hover(&self, hover: Hover) -> ToolResult {
        self.move_pointer(hover).await
    }
    async fn press_key(&self, input: Input<Self, Key>) -> ToolResult {
        self.deliver_press_key(input).await
    }
    async fn type_text(&self, input: Input<Self, String>) -> ToolResult {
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
    fn capture(&self, session: Option<&str>, cap: Option<u32>) -> Result<DesktopImage, ToolResult> {
        self.capture_desktop(session, cap)
    }
    fn publish_desktop(
        &self,
        args: &Value,
        png: Vec<u8>,
        encoded: (u32, u32),
        native: (u32, u32),
    ) -> Result<Option<String>, ToolResult> {
        self.state
            .capture_bindings
            .publish_desktop(args, png, encoded, native)
            .map(Some)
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
        crate::apps::list_all_apps()
            .into_iter()
            .map(|app| {
                (
                    cua_driver_contract::AppInfo {
                        pid: app.pid as u32,
                        name: app.name,
                        bundle_id: app.bundle_id,
                        active: app.active,
                        running: app.running,
                        launch_path: app.launch_path,
                        kind: app.kind,
                        last_used: app.last_used,
                    },
                    Vec::new(),
                )
            })
            .collect()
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
    fn default_menu_window(&self, args: &mut Value) {
        super::default_window_for_pid(args);
    }
}
