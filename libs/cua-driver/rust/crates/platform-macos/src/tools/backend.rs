// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::ToolState;
use crate::os::{front, launch, observe, process, screen, windows};
use async_trait::async_trait;
use cua_driver_contract::{Platform, SetWindowFrameInput};
use cua_driver_core::{
    background_input::{BackgroundAction, BackgroundTargetFacts},
    browser::platform::BrowserPlatform,
    capture_runtime::CaptureService,
    os_backend::{
        ActivateWindow, Activation, Answer, AppList, AppNames, Click, CursorCommand,
        DeliveryOutcome, Display, Drag, FrameReadback, Hover, Input, Key, KillFault, Launch,
        Launched, Menu, OsBackend, Pointer, RawDesktop, RawTree, Refusal, Scroll, ShotRead,
        ShotRequest, Terminated, Text, TreeWalk, WindowFacts, WindowFault, WindowId,
        WindowInventory, WindowScope, WindowTarget,
    },
    walk_defaults::WalkLimits,
};
use std::{sync::Arc, time::Instant};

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
        super::cursor_tools::controls(&self.state)
            .apply(command)
            .await
    }
    async fn click(&self, input: Input<Self, Click>) -> Result<DeliveryOutcome, Refusal> {
        self.deliver_click(input).await
    }
    /// The focus click already read the focused element back.
    async fn settle_focus_click(&self, _window_id: Option<u64>, _foreground: bool) {}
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
    const WALK_LIMITS: WalkLimits = observe::WALK_LIMITS;
    type VerifiedWindow = observe::Window;
    fn verify_window(&self, target: WindowTarget) -> Result<observe::Window, WindowFault> {
        observe::verify(target)
    }
    fn walk_tree(&self, window: &observe::Window, walk: &TreeWalk) -> RawTree<Self::Snapshot> {
        observe::walk(window, walk)
    }
    fn capture_window(&self, window: &observe::Window, request: ShotRequest) -> ShotRead {
        observe::capture(window, request)
    }
    fn window_facts(&self, window: &observe::Window) -> Result<WindowFacts, WindowFault> {
        observe::facts(window)
    }
    fn is_chromium(&self, window: &observe::Window) -> bool {
        observe::window_is_chromium(window)
    }
    fn host_window(&self, window: &observe::Window) -> Option<WindowId> {
        observe::host(window)
    }
    fn screen_locked(&self) -> bool {
        crate::session::screen_locked_fresh()
    }
    fn background_facts(
        &self,
        window: &observe::Window,
        deadline: Instant,
    ) -> Option<(BackgroundTargetFacts, BackgroundAction)> {
        observe::background(window, deadline)
    }
    fn window_image_cap(&self, session: Option<&str>) -> u32 {
        self.desktop_image_cap(session)
    }
    fn captures(&self) -> Option<&CaptureService> {
        Some(self.state.capture_bindings.service())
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
    fn default_window(&self, pid: u32) -> Option<u64> {
        super::default_window_for_pid(i32::try_from(pid).ok()?).map(u64::from)
    }
}
