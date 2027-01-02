// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Desktop operations share a typed adapter. The session controls access
//! and input lanes. Native code owns OS handles, native
//! events and the lifetime of observations made on that OS.

mod cursor;
pub use cursor::{CursorAnswer, CursorCommand};
mod input;
pub use input::{
    Button, Click, Drag, FocusClick, Hold, Hover, Input, Key, Scroll, Text, FOCUS_CLICK_SETTLE,
    MAX_DRAG_WAYPOINTS,
};
#[cfg(test)]
mod boundary_guard;
mod effect;
mod extra;
mod native;
mod outcome;

mod permissions;
mod reading;
mod refusal;

mod types;

pub use crate::engine::act::{self, Aimed, Attempt, Committed, Held, Sent, Written};
pub use crate::engine::{
    activate::{
        await_process, borrow_window, bring_window, Activation, AppFront, FrontView, Requested,
    },
    apps::{Applications, WindowFilter},
    frame::{whole_pixels, FrameReadback, Rect},
    launch::{
        is_protected_host, launched_process_running, owner_of_launch, windows_target, Launch,
        LaunchOwner, LaunchSearch, Launched, PERMISSIONS_HOST_REQUEST_ARG,
    },
    windows::{ActivateWindow, Menu},
};
pub(crate) use effect::with_foreground;
pub use effect::{wait_for_effect, AfterRelease, FeedSignal, Signal};
pub use extra::*;
pub use native::{
    AppList, AppNames, DesktopDetail, Display, DisplayFrame, Distorted, ImageLimits, LaunchBy,
    Monitor, Monitors, OsCapabilities, Pointer, PointerSource, RawCapture, RawDesktop, Terminated,
    WindowDetail, WindowInput, WindowInventory, WindowRecord, WindowScope,
};
pub use outcome::{notes, Changes, DeliveryOutcome, Did, ElementName, Place};
pub use permissions::*;
pub(crate) use reading::FocusProbe;
pub use reading::{
    backing_scale, ActiveShot, AttemptOutcome, Extent, IntegrityBar, NativeFacts, OpenKind,
    OpenWindow, PidWindow, ProcessTree, RawTree, Renderer, ShotAttempt, ShotRead, ShotRecorder,
    ShotRequest, TreeCount, TreeRows, TreeScope, TreeSource, TreeWalk, WindowFacts, WindowProbes,
    WindowShot, FRAME_MISMATCH,
};
pub use refusal::{Effect, Fault, PixelPoint, Refusal, RefusalCode};
pub use types::{Pid, WindowId, WindowTarget};

use crate::{
    action_record::ActionTransport, capture_runtime::CaptureService, recording::EvidenceSource,
    security_prompt::PromptInput,
};
use async_trait::async_trait;
use cua_driver_contract::Platform;
use std::sync::Arc;

/// A clone shares the native session, snapshot store and capture service.
/// No native handles cross the platform boundary. As an [`EvidenceSource`] it
/// also shows the registry's recorder what each action did.
#[async_trait]
pub trait Os: EvidenceSource + Clone + Send + Sync + 'static {
    const PLATFORM: Platform;
    type Snapshot: crate::observations::SnapshotPayload<Element: Send + Sync>;
    fn snapshots(&self) -> &crate::observations::Observations<Self::Snapshot>;

    /// A session gets fresh observations and capture generations. Everything
    /// else (native queues, configuration and overlay) remains shared.
    fn bind(
        &self,
        rows: Arc<crate::observations::Observations<Self::Snapshot>>,
        captures: Arc<CaptureService>,
    ) -> Self;
    const TARGETS: Option<crate::window_target::TargetResolver> = None;
    fn capabilities(&self) -> OsCapabilities;

    /// Refuse a process that input may not reach, before anything about the
    /// target is resolved. A [`PromptInput::Decline`] press passes here: its
    /// control is proven by [`Self::admit_press`] or [`Self::click`].
    fn admit_pid(&self, _pid: u32, _prompt: PromptInput) -> Result<(), Refusal> {
        Ok(())
    }
    /// Prove that a [`PromptInput::Decline`] press declines the prompt it
    /// would reach, for a backend that knows this before it aims.
    async fn admit_press(&self, _input: &Input<Self, Click>) -> Result<(), Refusal> {
        Ok(())
    }

    async fn processes(&self, _pid: i64) -> Option<crate::browser::ProcessFingerprint> {
        None
    }
    fn applications(&self) -> AppList;
    /// Native identities only. Core applies the active session policy before
    /// ranking candidates or publishing any of their fields.
    fn preferred_app_candidates(&self) -> Arc<[crate::default_apps::Candidate]> {
        Arc::default()
    }
    /// The same native evidence as default_apps, refreshed for dispatch.
    /// A cached discovery hint cannot establish today's URL recipient.
    fn launch_app_candidates(&self) -> Arc<[crate::default_apps::Candidate]> {
        self.preferred_app_candidates()
    }
    /// Dispatch a URL-only request to the authorized association. Platforms
    /// whose bundle IDs are not launch tokens use their native URL opener.
    async fn launch_default_browser(
        &self,
        launch: Launch,
        _browser: crate::PreferredApp,
    ) -> Result<Launched, Refusal> {
        self.launch(launch).await
    }
    /// Start what the call names in the background, and wait for its window
    /// as long as its kind of app may take.
    async fn launch(&self, launch: Launch) -> Result<Launched, Refusal>;
    /// End a process at once, and see it end where the OS can tell.
    fn terminate(&self, pid: u32) -> Result<Terminated, Refusal>;
    /// The windows in `scope`. A pid the window system does not report is
    /// asked about as 0.
    fn windows(&self, scope: WindowScope<'_>) -> Result<WindowInventory, Refusal>;
    /// What else `pid` is called.
    fn app_bundle(&self, _pid: u32) -> AppNames {
        AppNames::default()
    }
    /// Native application identities, never document or window titles.
    fn app_identifiers(&self, pid: u32, _window: Option<u64>) -> Vec<String> {
        let mut app = self.app_bundle(pid);
        app.names.extend(app.bundle_id);
        app.names
    }
    /// Look up a window's owner independently of the caller's claimed pid.
    fn window_owner(&self, id: u64) -> Option<u32> {
        self.windows(WindowScope {
            pid: None,
            on_screen_only: false,
            wanted: &|_, _| true,
        })
        .ok()?
        .windows
        .into_iter()
        .find(|w| w.id.0 == id)?
        .pid
        .map(|p| p.0)
    }
    /// A packaged application can paint into a separate host process.
    fn hosted_app(&self, _pid: u32, _window: u64) -> Option<u32> {
        None
    }
    /// Scan only native browser chrome in a verified window. A platform
    /// without an accessibility provider cannot publish a partial strip.
    fn browser_tabs(
        &self,
        query: &crate::browser::tabs::BrowserQuery<'_>,
    ) -> Result<crate::browser::tabs::BrowserReport, Refusal> {
        query.unknown()
    }
    /// Read only the active surface. An unsupported desktop has no attributes.
    fn frontmost(&self) -> crate::active_context::Frontmost {
        Default::default()
    }
    /// Optional, bounded attribute read only after the foreground owner
    /// has passed the session exclusion policy.
    fn frontmost_document(&self, _pid: u32, _window: u64) -> Option<String> {
        None
    }
    fn lock_state(&self) -> crate::screen_lock::LockState {
        if self.screen_locked() {
            crate::screen_lock::LockState::Locked("screen locked".into())
        } else {
            crate::screen_lock::LockState::Unavailable("no lock source".into())
        }
    }
    /// Put the window, or the app, a call names in front, and leave it there.
    /// Returns once the OS says who is, which need not be the target.
    async fn bring_forward(&self, target: &ActivateWindow) -> Result<Activation, Refusal>;
    /// What an action takes to the front, and what native code needs to do so
    /// from the thread that sends it.
    type Front: Send + 'static;
    /// Dropping it gives back the front window, the focus and the pointer.
    type ForegroundGuard;
    fn after_release(_guard: &Self::ForegroundGuard) -> AfterRelease {
        Box::new(|sent| sent)
    }
    async fn click(&self, input: Input<Self, Click>) -> Sent;
    /// Resolve a persistent press with the same checks as a one-shot click.
    async fn aim_button(&self, input: Input<Self, Click>) -> Result<Button, Refusal>;
    /// A press and its bookkeeping must happen in one poll. The matching
    /// release also works from Drop, outside a runtime and after revocation.
    fn pointer_down(&self, button: &Button) -> Sent;
    fn pointer_up(&self, button: &Button) -> Sent;
    async fn hover(&self, input: Input<Self, Hover>) -> Sent;
    async fn drag(&self, input: Input<Self, Drag>) -> Sent;
    async fn scroll(&self, input: Input<Self, Scroll>) -> Sent;
    async fn key(&self, input: Input<Self, Key>) -> Sent;
    async fn type_text(&self, input: Input<Self, Text>) -> Sent;
    async fn set_value(&self, input: Input<Self, String>) -> Sent;
    async fn invoke_menu(&self, menu: Menu) -> Sent;
    /// Take the foreground for one action. It blocks until the target can take
    /// input, and only `engine::act` calls it.
    fn acquire_foreground(&self, front: Self::Front) -> Result<Self::ForegroundGuard, Refusal>;
    /// Run the blocking `job` that takes `front`. An OS whose input can be cut
    /// off half way bounds it here.
    async fn in_turn<R, J>(&self, front: Self::Front, job: J) -> Result<R, Refusal>
    where
        R: Send + 'static,
        J: FnOnce(Self::Front) -> R + Send + 'static,
    {
        let done = crate::desktop_state::spawn_blocking(move || job(front));
        done.await.map_err(Refusal::task)
    }
    const WALK_LIMITS: crate::walk_defaults::WalkLimits;
    /// Default long-edge limits for window and desktop captures.
    fn image_limits(&self, _session: Option<&str>) -> ImageLimits {
        ImageLimits::default()
    }
    /// Capture the selected monitor or the default desktop. `cap` lets the OS scale the image down as
    /// it takes it.
    fn capture_display(&self, display_id: Option<&str>, cap: u32) -> Result<RawDesktop, Refusal>;
    /// A backend must explicitly support filtering. Never fall through to
    /// an unfiltered read on a platform without a complete inventory.
    fn capture_display_filtered(
        &self,
        display_id: Option<&str>,
        cap: u32,
        filter: &crate::CaptureFilter,
    ) -> Result<RawDesktop, Refusal> {
        if !filter.is_empty() {
            return Err(crate::CaptureFilter::unavailable(
                "Filtered display capture is unavailable on this desktop",
            ));
        }
        self.capture_display(display_id, cap)
    }
    /// Every surface on screen that desktop input can reach, on every layer,
    /// from the same strict inventory as [`Self::capture_display_filtered`].
    /// Unlike [`Self::windows`] it never leaves out a surface it cannot
    /// describe: an incomplete inventory is an error, and no input is sent.
    fn visible_surfaces(
        &self,
        _filter: &crate::CaptureFilter,
    ) -> Result<Vec<crate::capture_filter::InputSurface>, Refusal> {
        Err(crate::CaptureFilter::unavailable(
            "This desktop has no complete inventory of visible surfaces",
        ))
    }
    fn display(&self) -> Result<Display, Refusal>;
    /// `None` when nothing in the session says where the pointer is.
    fn pointer(&self) -> Result<Option<Pointer>, Refusal>;

    type Window: Send + Sync + 'static;
    const PROBES: WindowProbes<Self::Window> = WindowProbes::NONE;
    /// Prove that the window exists and belongs to the process.
    fn verify_window(&self, target: WindowTarget) -> Result<Self::Window, Refusal>;
    /// Walk the window's accessibility tree within the budget. Runs beside
    /// [`Self::capture_window`].
    fn walk_tree(&self, window: &Self::Window, walk: &TreeWalk) -> RawTree<Self::Snapshot>;
    fn capture_window(&self, window: &Self::Window, request: ShotRequest) -> ShotRead;
    /// Like [`Self::capture_window`], reporting in-flight stages and completed
    /// [`ShotAttempt`]s into `recorder` so diagnostics survive if the outer
    /// capture wait expires before this call returns.
    fn capture_window_recording(
        &self,
        window: &Self::Window,
        request: ShotRequest,
        recorder: &ShotRecorder,
    ) -> ShotRead {
        let read = self.capture_window(window, request);
        for attempt in &read.attempts {
            recorder.record(attempt.clone());
        }
        read
    }
    /// A filtered read may only return a window-owned surface. Backends
    /// with a desktop-crop fast path can bypass that path here.
    fn capture_isolated_window(
        &self,
        window: &Self::Window,
        request: ShotRequest,
        recorder: &ShotRecorder,
    ) -> ShotRead {
        self.capture_window_recording(window, request, recorder)
    }
    /// What the window system says of the window now, or why it no longer is
    /// the one that was read.
    fn window_facts(&self, window: &Self::Window) -> Result<WindowFacts, Refusal>;
    /// The route [`Self::set_frame`] takes.
    const FRAME_ROUTE: ActionTransport;
    /// Write the window's rectangle, and read it back until it is the one
    /// asked for or the app has had its time.
    fn set_frame(&self, window: &Self::Window, frame: Rect) -> Result<FrameReadback, Refusal>;
    /// Whether apps publish no windows because the screen is locked.
    fn screen_locked(&self) -> bool {
        false
    }
    /// Where images that actions may name are kept, if this session has it.
    fn captures(&self) -> Option<&CaptureService>;
    /// The live action frame of an exact window in native pixels.
    fn window_action_size(&self, window: WindowTarget) -> Result<(u32, u32), Refusal>;
    /// Whether an image may leave the driver now: the screen can lock after
    /// it was taken.
    fn admit_capture(&self) -> anyhow::Result<()> {
        Ok(())
    }
    /// What the OS lets this process do. Ask the user for it only when the
    /// request says so and the host leaves its prompts to the driver.
    async fn permissions(&self, request: PermissionRequest) -> PermissionReport;
    async fn extra(&self, _command: Extra) -> Result<ExtraAnswer, Refusal> {
        Err(Refusal::failed("This OS has no such tool."))
    }
    async fn cursor(&self, command: CursorCommand) -> Result<CursorAnswer, Refusal>;

    /// Wait until keys sent next reach the widget a focus click named. An
    /// adapter returns early only on proof that the click was handled or that
    /// the keys queue behind it; without one it waits [`FOCUS_CLICK_SETTLE`].
    async fn settle_focus_click(&self, _window_id: Option<u64>, _foreground: bool) {
        tokio::time::sleep(FOCUS_CLICK_SETTLE).await;
    }

    /// Whether background keyboard input reaches its window without using the
    /// shared desktop input queue. An OS that says yes also gives every window
    /// a [`Self::window_turn`].
    fn independent_window_input(&self, _input: WindowInput) -> bool {
        false
    }

    /// What physical actions on this window take turns on: the same key for a
    /// top-level window and its children.
    fn window_turn(&self, _window_id: u64) -> Option<u64> {
        None
    }
}
