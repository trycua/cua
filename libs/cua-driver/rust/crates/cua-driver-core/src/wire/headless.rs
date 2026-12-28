// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Host-only wires have no registered native operations.
use crate::{
    action_record::ActionTransport,
    capture_runtime::CaptureService,
    image_utils::CapturedImage,
    observations::Observations,
    os::*,
    recording::{self, EvidenceSource, StateCaptureBudget},
    walk_defaults::WalkLimits,
};
use std::{convert::Infallible, sync::Arc};

#[derive(Clone, Default)]
pub(super) struct Headless {
    pub(super) rows: Arc<Observations<()>>,
    #[cfg(test)]
    pub(super) batch_probe: bool,
}

impl EvidenceSource for Headless {
    fn screenshot(&self, _: Option<u64>, _: Option<i64>) -> Result<CapturedImage, &'static str> {
        Err(recording::TARGET_UNAVAILABLE)
    }
    fn app_state(&self, _: Option<u64>, _: Option<i64>, _: StateCaptureBudget) -> Option<Vec<u8>> {
        None
    }
    fn element(&self, _: i64, _: &serde_json::Value, _: bool) -> Option<(u64, Option<(f64, f64)>)> {
        None
    }
}
fn unavailable<T>() -> Result<T, Refusal> {
    Err(Refusal::failed("no desktop backend"))
}

#[async_trait::async_trait]
impl Os for Headless {
    type Snapshot = ();
    type Window = Infallible;
    type Front = Infallible;
    type ForegroundGuard = Infallible;
    const PLATFORM: cua_driver_contract::Platform = cua_driver_contract::Platform::Linux;
    const FRAME_ROUTE: ActionTransport = ActionTransport::LinuxX11ConfigureWindow;
    const WALK_LIMITS: WalkLimits = WalkLimits {
        max_elements: 0,
        max_depth: None,
    };
    fn bind(&self, rows: Arc<Observations<()>>, _: Arc<CaptureService>) -> Self {
        #[cfg(test)]
        if self.batch_probe {
            rows.publish_as(1, 42, 9, ());
        }
        Self {
            rows,
            #[cfg(test)]
            batch_probe: self.batch_probe,
        }
    }
    fn snapshots(&self) -> &Observations<()> {
        &self.rows
    }
    fn capabilities(&self) -> OsCapabilities {
        OsCapabilities::NONE
    }
    #[cfg(test)]
    fn has_independent_input_lane(&self, _: &str) -> bool {
        self.batch_probe
    }
    fn applications(&self) -> AppList {
        Vec::new()
    }
    async fn launch(&self, _: Launch) -> Result<Launched, Refusal> {
        unavailable()
    }
    fn terminate(&self, _: u32) -> Result<Terminated, Refusal> {
        unavailable()
    }
    fn windows(&self, _: WindowScope<'_>) -> Result<WindowInventory, Refusal> {
        unavailable()
    }
    async fn bring_forward(&self, _: &ActivateWindow) -> Result<Activation, Refusal> {
        unavailable()
    }
    fn acquire_foreground(&self, f: Self::Front) -> Result<Self::ForegroundGuard, Refusal> {
        match f {}
    }
    fn window_image_cap(&self, _: Option<&str>) -> u32 {
        0
    }
    fn action_size(&self, _: Option<WindowTarget>) -> Result<(u32, u32), Refusal> {
        unavailable()
    }
    fn captures(&self) -> Option<&CaptureService> {
        None
    }
    fn capture_display(&self, _: u32) -> Result<RawDesktop, Refusal> {
        unavailable()
    }
    fn display(&self) -> Result<Display, Refusal> {
        unavailable()
    }
    fn pointer(&self) -> Result<Option<Pointer>, Refusal> {
        unavailable()
    }
    fn verify_window(&self, _: WindowTarget) -> Result<Self::Window, Refusal> {
        unavailable()
    }
    fn walk_tree(&self, w: &Self::Window, _: &TreeWalk) -> RawTree<()> {
        match *w {}
    }
    fn capture_window(&self, w: &Self::Window, _: ShotRequest) -> ShotRead {
        match *w {}
    }
    fn window_facts(&self, w: &Self::Window) -> Result<WindowFacts, Refusal> {
        match *w {}
    }
    fn set_frame(&self, w: &Self::Window, _: Rect) -> Result<FrameReadback, Refusal> {
        match *w {}
    }
    async fn permissions(&self, _: PermissionRequest) -> PermissionReport {
        PermissionReport::new("No desktop".into(), ())
    }
    async fn cursor(&self, _: CursorCommand) -> Result<CursorAnswer, Refusal> {
        unavailable()
    }
    async fn click(&self, _: Input<Self, Click>) -> Sent {
        unavailable()
    }
    async fn aim_button(&self, _: Input<Self, Click>) -> Result<Button, Refusal> {
        unavailable()
    }
    fn pointer_down(&self, _: &Button) -> Sent {
        unavailable()
    }
    fn pointer_up(&self, _: &Button) -> Sent {
        unavailable()
    }
    async fn hover(&self, _: Input<Self, Hover>) -> Sent {
        unavailable()
    }
    async fn scroll(&self, _: Input<Self, Scroll>) -> Sent {
        unavailable()
    }
    async fn drag(&self, _: Input<Self, Drag>) -> Sent {
        unavailable()
    }
    async fn key(&self, _: Input<Self, Key>) -> Sent {
        unavailable()
    }
    async fn type_text(&self, _: Input<Self, Text>) -> Sent {
        unavailable()
    }
    async fn set_value(&self, _: Input<Self, String>) -> Sent {
        unavailable()
    }
    async fn invoke_menu(&self, _: Menu) -> Sent {
        unavailable()
    }
}
