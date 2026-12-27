// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::ToolState;
use crate::os::{front, launch, process, screen, windows};
use async_trait::async_trait;
use cua_driver_contract::{Platform, SetWindowFrameInput};
use cua_driver_core::{
    browser::platform::BrowserPlatform,
    os_backend::{
        ActivateWindow, Activation, Answer, AppList, AppNames, Click, CursorCommand,
        DeliveryOutcome, Display, Drag, FrameFailure, FrameReadback, FrameSize, Hover, Input, Key,
        KillFault, Launch, Launched, Menu, OsBackend, Pointer, RawDesktop, RawWindowObservation,
        Refusal, Scroll, Terminated, Text, WindowInventory, WindowRead, WindowScope, WindowTarget,
    },
    screen_lock::ScreenshotPublish,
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
    pub(crate) fn tool(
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
    ) -> Result<(), Refusal> {
        crate::security_prompt::refuse_pid(prompt, pid as i32)
    }
    fn processes(&self) -> &dyn BrowserPlatform {
        &crate::browser::MacOsBrowserPlatform
    }
    async fn cursor(&self, command: CursorCommand) -> Result<Answer, Refusal> {
        let _invalidate = matches!(command, CursorCommand::Set { .. })
            .then(crate::windows::InvalidateWindowCacheGuard::new);
        super::cursor_tools::controls(&self.state)
            .apply(command)
            .await
    }
    async fn click(&self, input: Input<Self, Click>) -> Result<DeliveryOutcome, Refusal> {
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
    async fn hover(&self, hover: Hover) -> Result<DeliveryOutcome, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        self.move_pointer(hover).await
    }
    async fn press_key(&self, input: Input<Self, Key>) -> Result<DeliveryOutcome, Refusal> {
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
    async fn type_text(&self, input: Input<Self, Text>) -> Result<DeliveryOutcome, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        self.deliver_type_text(input).await
    }
    async fn scroll(&self, input: Input<Self, Scroll>) -> Result<DeliveryOutcome, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        self.deliver_scroll(input).await
    }
    async fn drag(&self, drag: Drag) -> Result<DeliveryOutcome, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        self.deliver_drag(drag).await
    }
    async fn set_value(&self, input: Input<Self, String>) -> Result<DeliveryOutcome, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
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
        let bindings = &self.state.capture_bindings;
        png.map(|png| bindings.publish_window(call, window, png, size))
            .transpose()
            .map(ScreenshotPublish::Published)
    }
    fn undelivered(
        &self,
        window: WindowTarget,
        error: anyhow::Error,
    ) -> Result<FrameFailure, Refusal> {
        let error = super::px_frame::PxFrameError::CaptureUnavailable {
            window_id: window.window.0 as u32,
            reason: error.to_string(),
        };
        tracing::warn!(
            "Screenshot frame could not be delivered for window {}: {error:?}",
            window.window.0
        );
        Ok(super::get_window_state::frame_failure(&error, false))
    }
    fn desktop_image_cap(&self, session: Option<&str>) -> u32 {
        let config = self.state.config.read().unwrap();
        self.state
            .session_config
            .effective_max_image_dimension(session, &config)
    }
    fn capture_display(&self, cap: u32) -> Result<RawDesktop, Refusal> {
        screen::capture_display(cap)
    }
    fn publish_desktop(
        &self,
        call: &cua_driver_core::call::Call,
        png: Vec<u8>,
        encoded: (u32, u32),
        native: (u32, u32),
    ) -> Result<Option<String>, Refusal> {
        self.state
            .capture_bindings
            .publish_desktop(call, png, encoded, native)
            .map(Some)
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
    fn app_names(&self, pid: u32) -> AppNames {
        windows::app_names(pid)
    }
    type ForegroundGuard = Activation;
    async fn acquire_foreground(&self, target: &ActivateWindow) -> Result<Activation, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        front::acquire(target).await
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
    async fn launch(&self, launch: Launch) -> Result<Launched, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        launch::launch(launch).await
    }
    fn terminate(&self, pid: u32) -> Result<Terminated, KillFault> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        process::terminate(pid)
    }
    fn set_frame(&self, input: SetWindowFrameInput) -> Result<FrameReadback, String> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        super::set_window_frame::set_frame(input)
    }
    async fn menu(&self, menu: Menu) -> Result<DeliveryOutcome, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        super::invoke_menu::menu(menu).await
    }
    fn default_window(&self, pid: u32) -> Option<u64> {
        super::default_window_for_pid(i32::try_from(pid).ok()?).map(u64::from)
    }
}
