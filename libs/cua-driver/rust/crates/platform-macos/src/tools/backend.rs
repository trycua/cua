// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::ToolState;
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

/// Non-desktop, non-element background pixel clicks defer cache invalidation
/// until immediately before a mutating dispatch or guard drop so `aim_at_pixel`
/// can inspect a fresh observer-backed entry and overlap pre-gather.
pub(super) fn click_defers_window_cache_invalidation(
    desktop: bool,
    has_element: bool,
    foreground: bool,
) -> bool {
    !desktop && !has_element && !foreground
}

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
    const PLATFORM: Platform = Platform::Macos;

    type Snapshot = crate::ax::snapshot::AxSnapshot;
    fn snapshots(&self) -> &cua_driver_core::observations::Observations<Self::Snapshot> {
        &self.state.snapshots
    }
    fn admit_pid(
        &self,
        pid: u32,
        prompt: cua_driver_core::security_prompt::PromptInput,
    ) -> Result<(), ToolResult> {
        crate::security_prompt::refuse_pid(prompt, pid as i32)
    }
    fn processes(&self) -> &dyn BrowserPlatform {
        &crate::browser::MacOsBrowserPlatform
    }
    async fn cursor(&self, command: CursorCommand) -> ToolResult {
        let _invalidate = matches!(command, CursorCommand::Set { .. })
            .then(crate::windows::InvalidateWindowCacheGuard::new);
        super::cursor_tools::controls(&self.state)
            .apply(command)
            .await
    }
    async fn click(&self, input: Input<Self, Click>) -> ToolResult {
        let _invalidate = if click_defers_window_cache_invalidation(
            input.desktop,
            input.index().is_some(),
            input.call.delivery.is_foreground(),
        ) {
            crate::windows::InvalidateWindowCacheGuard::on_drop()
        } else {
            crate::windows::InvalidateWindowCacheGuard::new()
        };
        self.deliver_click(input).await
    }
    /// The focus click already read the focused element back.
    async fn settle_focus_click(&self, _window_id: Option<u64>, _foreground: bool) {}
    async fn hover(&self, hover: Hover) -> ToolResult {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        self.move_pointer(hover).await
    }
    async fn press_key(&self, input: Input<Self, Key>) -> ToolResult {
        let _invalidate = if !input.desktop
            && input.point.is_none()
            && !input.call.delivery.is_foreground()
            && !input.action.locked
        {
            crate::windows::InvalidateWindowCacheGuard::on_drop()
        } else {
            crate::windows::InvalidateWindowCacheGuard::new()
        };
        self.deliver_press_key(input).await
    }
    async fn type_text(&self, input: Input<Self, Text>) -> ToolResult {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        self.deliver_type_text(input).await
    }
    async fn scroll(&self, input: Input<Self, Scroll>) -> ToolResult {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        self.deliver_scroll(input).await
    }
    async fn drag(&self, drag: Drag) -> ToolResult {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        self.deliver_drag(drag).await
    }
    async fn set_value(&self, input: Input<Self, String>) -> ToolResult {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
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
        self.state
            .capture_bindings
            .publish_desktop(call, png, encoded, native)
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
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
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
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        super::launch_app::launch(launch).await
    }
    async fn kill(&self, pid: u32) -> ToolResult {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        super::kill_app::kill(pid).await
    }
    fn set_frame(&self, input: SetWindowFrameInput) -> Result<FrameReadback, String> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        super::set_window_frame::set_frame(input)
    }
    async fn menu(&self, menu: Menu) -> ToolResult {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        super::invoke_menu::menu(menu).await
    }
    fn default_window(&self, pid: u32) -> Option<u64> {
        super::default_window_for_pid(i32::try_from(pid).ok()?).map(u64::from)
    }
}
