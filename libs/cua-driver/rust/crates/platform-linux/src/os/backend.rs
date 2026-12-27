// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::{
    apps, cursor, frame, front, launch, menu, observe, parallel_drag, permissions, process, screen,
    value, windows,
};
use crate::registry::ToolState;
use async_trait::async_trait;
use cua_driver_contract::Platform;
use cua_driver_core::{
    action_record::ActionTransport,
    browser::platform::BrowserPlatform,
    capture_runtime::CaptureService,
    desktop_state::spawn_blocking,
    os_backend::{
        ActivateWindow, Activation, AppList, CursorAnswer, CursorCommand, DeliveryOutcome, Display,
        Extra, ExtraAnswer, FrameFault, FrameReadback, Input, KillFault, Launch, Launched, Menu,
        Operation, OsBackend, OsCapabilities, PermissionReport, PermissionRequest, PidWindow,
        Pointer, RawDesktop, RawTree, Rect, Refusal, ShotRead, ShotRequest, Terminated, TreeWalk,
        WindowFacts, WindowFault, WindowInventory, WindowScope, WindowTarget, FOCUS_CLICK_SETTLE,
    },
    screen_lock::LockScope,
};
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct Native {
    pub(crate) state: Arc<ToolState>,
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
    async fn cursor(&self, command: CursorCommand) -> Result<CursorAnswer, Refusal> {
        cursor::sessions(&self.state).apply(command).await
    }
    async fn permissions(&self, _request: PermissionRequest) -> PermissionReport {
        permissions::read().await
    }
    fn extension(&self) -> Option<(Operation, Operation)> {
        Some((Operation::Drag, Operation::ParallelDrag))
    }
    async fn extra(&self, command: Extra) -> Result<ExtraAnswer, Refusal> {
        let Extra::ParallelDrag(drags) = command else {
            return Err(Refusal::failed("Linux has no such tool."));
        };
        let sent = parallel_drag::drag_all(self.state.clone(), drags).await?;
        Ok(ExtraAnswer::ParallelDrag(sent))
    }
    async fn write_value(&self, input: Input<Self, String>) -> Result<DeliveryOutcome, Refusal> {
        value::write(self, input).await
    }
    async fn settle_focus_click(&self, window_id: Option<u64>, _foreground: bool) {
        let Some(window) = window_id else {
            return tokio::time::sleep(FOCUS_CLICK_SETTLE).await;
        };
        let _ =
            spawn_blocking(move || crate::input::settle_client(window, FOCUS_CLICK_SETTLE)).await;
    }
    const WALK_LIMITS: cua_driver_core::walk_defaults::WalkLimits = observe::WALK_LIMITS;
    type VerifiedWindow = observe::Window;
    fn window_of(&self, pid: u32) -> PidWindow {
        observe::window_of(pid)
    }
    fn verify_window(&self, target: WindowTarget) -> Result<observe::Window, WindowFault> {
        observe::verify(target)
    }
    fn walk_tree(&self, window: &observe::Window, walk: &TreeWalk) -> RawTree<Self::Snapshot> {
        observe::walk(window, walk)
    }
    fn capture_window(&self, window: &observe::Window, request: ShotRequest) -> ShotRead {
        observe::capture(window, request).into()
    }
    fn window_facts(&self, window: &observe::Window) -> Result<WindowFacts, WindowFault> {
        Ok(observe::facts(window))
    }
    const FRAME_ROUTE: ActionTransport = ActionTransport::LinuxX11ConfigureWindow;
    fn set_frame(&self, window: &observe::Window, to: Rect) -> Result<FrameReadback, FrameFault> {
        frame::set(window, to)
    }
    fn is_chromium(&self, window: &observe::Window) -> bool {
        observe::is_chromium(window)
    }
    fn window_image_cap(&self, _session: Option<&str>) -> u32 {
        self.state.config.read().unwrap().max_image_dimension
    }
    fn captures(&self) -> Option<&CaptureService> {
        Some(&self.state.capture_service)
    }
    fn admit_capture(&self) -> anyhow::Result<()> {
        crate::interaction::admit_lock(LockScope::Capture, None)
    }
    fn capture_display(&self, _cap: u32) -> Result<RawDesktop, Refusal> {
        screen::capture_display()
    }
    fn display(&self) -> Result<Display, Refusal> {
        screen::display()
    }
    fn pointer(&self) -> Result<Option<Pointer>, Refusal> {
        Ok(crate::desktop::desktop().cursor_position()?)
    }
    fn windows(&self, scope: WindowScope<'_>) -> Result<WindowInventory, Refusal> {
        windows::list(scope)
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
    fn capabilities(&self) -> OsCapabilities {
        OsCapabilities {
            // The native synthetic seat refuses if unavailable. It cannot fall
            // back to primary-seat input after admission.
            independent_drag: crate::wayland::agent_seat::serves_session(),
            // libei injects to whichever window the compositor focused.
            pixels_need_focus: crate::wayland::is_wayland(),
            ..OsCapabilities::LINUX
        }
    }
}
