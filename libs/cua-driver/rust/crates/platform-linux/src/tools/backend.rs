// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::impl_::ToolState;
use async_trait::async_trait;
use cua_driver_contract::{Platform, SetWindowFrameInput};
use cua_driver_core::{
    browser::platform::BrowserPlatform,
    image_utils::ScreenshotEncoding,
    os_backend::{
        ActivateWindow, Answer, AppList, Click, CursorCommand, DeliveryOutcome, DesktopImage,
        Display, Drag, FrameFailure, FrameReadback, FrameSize, Hover, Input, Key, Launch, Menu,
        OsBackend, RawWindowObservation, Refusal, Scroll, Text, WindowFilter, WindowList,
        WindowRead, WindowTarget,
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
    const PLATFORM: Platform = Platform::Linux;

    type Snapshot = crate::atspi::snapshot::AtspiSnapshot;
    fn snapshots(&self) -> &cua_driver_core::observations::Observations<Self::Snapshot> {
        &self.state.snapshots
    }
    fn processes(&self) -> &dyn BrowserPlatform {
        &crate::browser_platform::LinuxBrowserPlatform
    }
    async fn cursor(&self, command: CursorCommand) -> Result<Answer, Refusal> {
        super::impl_::cursor_controls(&self.state)
            .apply(command)
            .await
    }
    async fn click(&self, input: Input<Self, Click>) -> Result<DeliveryOutcome, Refusal> {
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
        let service = &self.state.capture_service;
        super::get_window_state::publish_window(service, call, window, png.as_deref(), size)
    }
    fn undelivered(
        &self,
        _window: WindowTarget,
        error: anyhow::Error,
    ) -> Result<FrameFailure, Refusal> {
        Err(super::get_window_state::capture_error(error))
    }
    fn capture(
        &self,
        session: Option<&str>,
        cap: Option<u32>,
        encoding: ScreenshotEncoding,
    ) -> Result<DesktopImage, Refusal> {
        self.capture_desktop(session, cap, encoding)
    }
    fn publish_desktop(
        &self,
        call: &cua_driver_core::call::Call,
        png: Vec<u8>,
        encoded: (u32, u32),
        native: (u32, u32),
    ) -> Result<Option<String>, Refusal> {
        crate::capture_action_frame::publish_desktop(
            &self.state.capture_service,
            call,
            &png,
            encoded,
            native,
        )
        .map(Some)
        .map_err(|err| Refusal::failed(format!("Capture error: {err}")))
    }
    async fn display_info(&self) -> Result<Display, Refusal> {
        super::get_desktop_state::display_metadata().await
    }
    async fn pointer_location(&self) -> Result<Answer, Refusal> {
        super::get_desktop_state::pointer_metadata().await
    }
    fn windows(&self, filter: WindowFilter) -> Result<WindowList, Refusal> {
        super::list_windows::windows(filter)
    }
    async fn activate(&self, target: ActivateWindow) -> Result<Answer, Refusal> {
        self.bring_to_front(target).await
    }
    fn applications(&self) -> AppList {
        super::list_apps::applications()
    }
    async fn launch(&self, launch: Launch) -> Result<Answer, Refusal> {
        super::launch_app::launch(launch).await
    }
    async fn kill(&self, pid: u32) -> Result<Answer, Refusal> {
        super::kill_app::kill(pid).await
    }
    fn set_frame(&self, input: SetWindowFrameInput) -> Result<FrameReadback, String> {
        super::set_window_frame::set_frame(input)
    }
    async fn menu(&self, menu: Menu) -> Result<DeliveryOutcome, Refusal> {
        super::invoke_menu::menu(menu).await
    }
    fn independent_drag(&self) -> bool {
        // The native synthetic seat refuses if unavailable. It cannot fall
        // back to primary-seat input after admission.
        crate::wayland::agent_seat::serves_session()
    }
}
