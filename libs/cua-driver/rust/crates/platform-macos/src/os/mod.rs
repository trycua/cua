// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The native steps behind [`cua_driver_core::os::Os`]. Their order, state and
//! answers belong to core.

pub(crate) mod agent_display;
pub(crate) mod calc_cell;
pub(crate) mod click;
pub(crate) mod cover;
pub(crate) mod cursor;
pub(crate) mod drag;
pub(crate) mod foreground;
pub(crate) mod frame;
pub(crate) mod front;
pub(crate) mod gate;
pub(crate) mod guarded;
pub(crate) mod helper_surface;
pub(crate) mod hover;
pub(crate) mod key;
pub(crate) mod key_scope;
pub(crate) mod launch;
pub(crate) mod menu;
pub(crate) mod observe;
pub(crate) mod pixel_focus;
pub(crate) mod pixel_route;
pub(crate) mod popup;
pub(crate) mod process;
pub(crate) mod px_frame;
pub(crate) mod refuse;
pub(crate) mod screen;
pub(crate) mod scroll;
pub(crate) mod text;
pub(crate) mod timing;
pub(crate) mod value;
pub(crate) mod window_target;
pub(crate) mod windows;

use crate::{
    ax::snapshot::{RetainedElement, Snapshots},
    cursor::CursorRegistry,
    permissions::report,
};
use async_trait::async_trait;
use cua_driver_contract::Platform;
use cua_driver_core::{
    action_record::ActionTransport,
    agent_cursor::OverlayUnavailableReason,
    browser::platform::BrowserPlatform,
    capture_runtime::CaptureService,
    command::DeliveryMode,
    config_tools::{DriverConfig, SessionConfigRegistry},
    element_token::ResolvedElement,
    os::{
        ActivateWindow, Activation, AppList, AppNames, Button, Click, CursorAnswer, CursorCommand,
        Display, Drag, Extra, ExtraAnswer, FrameReadback, Hover, ImageLimits, Input, Key, Launch,
        Launched, Menu, Os, OsCapabilities, PermissionReport, PermissionRequest, Pointer,
        RawDesktop, RawTree, Rect, Refusal, Scroll, Sent, ShotRead, ShotRequest, Terminated, Text,
        TreeWalk, WindowFacts, WindowInventory, WindowProbes, WindowScope, WindowTarget,
    },
    walk_defaults::WalkLimits,
    window_target::TargetResolver,
};
use std::sync::Arc;

pub const DEFAULT_MAX_IMAGE_DIMENSION: u32 = 1366;

/// What every action shares.
#[derive(Clone)]
pub(crate) struct State {
    pub snapshots: Arc<Snapshots>,
    pub cursor_registry: Arc<CursorRegistry>,
    pub(crate) captures: Arc<CaptureService>,
    /// Global, disk-persisted config — the base layer and the only one the
    /// anonymous session / CLI writes.
    pub config: Arc<std::sync::RwLock<DriverConfig>>,
    /// Per-MCP-session in-memory config overrides layered over `config`.
    pub session_config: Arc<SessionConfigRegistry>,
    /// Whether the host installed the main-thread cursor overlay. Imported SDK runtimes leave this
    /// false.
    pub cursor_overlay_available: bool,
    /// Why `cursor_overlay_available` was computed as `false` at registration.
    pub(crate) cursor_overlay_unavailable_reason: Option<OverlayUnavailableReason>,
    /// Direct and embedded hosts own TCC request UX. Their runtime may inspect
    /// permission state but must not raise Cua-owned prompts.
    pub host_owns_permission_ux: bool,
    /// Advisory host identity for permission diagnostics only.
    pub host_bundle_id: Option<String>,
}

impl State {
    pub(crate) fn new(
        cursor_overlay_available: bool,
        host_owns_permission_ux: bool,
        host_bundle_id: Option<String>,
    ) -> Self {
        Self::new_with_runtime_services(
            Arc::new(CaptureService::default()),
            cursor_overlay_available,
            None,
            host_owns_permission_ux,
            host_bundle_id,
        )
    }

    pub(crate) fn new_with_runtime_services(
        capture_service: Arc<CaptureService>,
        cursor_overlay_available: bool,
        cursor_overlay_unavailable_reason: Option<OverlayUnavailableReason>,
        host_owns_permission_ux: bool,
        host_bundle_id: Option<String>,
    ) -> Self {
        let cursor_overlay_unavailable_reason = if cursor_overlay_available {
            None
        } else {
            Some(
                cursor_overlay_unavailable_reason
                    .unwrap_or(OverlayUnavailableReason::NotEnabledByHost),
            )
        };
        Self {
            snapshots: Arc::new(Snapshots::new()),
            cursor_registry: Arc::new(CursorRegistry::new()),
            captures: capture_service,
            // Load persisted config from ~/.cua-driver/config.json so that
            // `cua-driver config set` changes carry over into MCP sessions.
            config: Arc::new(std::sync::RwLock::new(DriverConfig::load(
                crate::os::observe::WALK_LIMITS,
                DEFAULT_MAX_IMAGE_DIMENSION,
            ))),
            session_config: Arc::default(),
            cursor_overlay_available,
            cursor_overlay_unavailable_reason,
            host_owns_permission_ux,
            host_bundle_id,
        }
    }

    pub(crate) fn cursor_overlay_unavailable(&self) -> Refusal {
        self.cursor_overlay_unavailable_reason
            .unwrap_or(OverlayUnavailableReason::NotEnabledByHost)
            .refusal(cua_driver_contract::Platform::Macos)
    }
}

/// How this delivery mode posts pointer and key events.
pub(crate) fn event_transport(mode: DeliveryMode) -> ActionTransport {
    if mode.is_foreground() {
        ActionTransport::MacosCgEventHid
    } else {
        ActionTransport::MacosCgEventPid
    }
}

#[derive(Clone)]
pub(crate) struct Native {
    pub(crate) state: Arc<State>,
}

/// The element's index, the window and the retained element a call names.
pub(crate) type Named = (Option<usize>, Option<u32>, Option<RetainedElement>);

impl Native {
    pub(crate) fn target<T>(&self, input: &Input<Self, T>) -> Result<Named, Refusal> {
        let window = window_target::native_window_id(input.window_id)?;
        Ok(match &input.element {
            ResolvedElement::None => (None, window, None),
            ResolvedElement::Element {
                element_index,
                element,
                ..
            } => (Some(*element_index), window, Some(element.clone())),
        })
    }

    /// The factor from the caller's screenshot pixels to native ones.
    pub(crate) fn screenshot_scale(
        &self,
        call: &cua_driver_core::command::Call,
        pid: i32,
        window_id: Option<u32>,
    ) -> Result<f64, Refusal> {
        let window_id = window_id.map(u64::from);
        Ok(self
            .state
            .snapshots
            .screenshot_scale(pid, window_id, call)?)
    }
}

#[cfg(test)]
impl State {
    pub(crate) fn tool(
        self: &Arc<Self>,
        operation: cua_driver_core::wire::Operation,
    ) -> cua_driver_core::wire::TestOperation<Native> {
        let state = self.clone();
        cua_driver_core::wire::TestOperation::new(Native { state }, operation)
    }
}

#[async_trait]
impl Os for Native {
    const PLATFORM: Platform = Platform::Macos;

    type Snapshot = crate::ax::snapshot::AxSnapshot;
    fn snapshots(&self) -> &cua_driver_core::observations::Observations<Self::Snapshot> {
        &self.state.snapshots
    }
    fn bind(&self, rows: Arc<Snapshots>, captures: Arc<CaptureService>) -> Self {
        let mut state = (*self.state).clone();
        state.snapshots = rows;
        state.captures = captures;
        Self {
            state: Arc::new(state),
        }
    }
    const TARGETS: Option<TargetResolver> = Some(TargetResolver {
        fallback: Some(|pid, keyboard| {
            keyboard
                .then(|| window_target::pid_focused_window(pid))
                .flatten()
        }),
        menu: Some(|pid| {
            window_target::default_window_for_pid(i32::try_from(pid).ok()?).map(u64::from)
        }),
        ..TargetResolver::new(window_target::pid_window_target_candidates)
    });
    fn admit_pid(
        &self,
        pid: u32,
        prompt: cua_driver_core::security_prompt::PromptInput,
    ) -> Result<(), Refusal> {
        crate::security_prompt::refuse_pid(prompt, pid as i32)
    }
    async fn processes(&self, pid: i64) -> Option<cua_driver_core::browser::ProcessFingerprint> {
        crate::browser::MacOsBrowserPlatform
            .process_fingerprint(pid)
            .await
    }
    async fn cursor(&self, command: CursorCommand) -> Result<CursorAnswer, Refusal> {
        let _invalidate = matches!(command, CursorCommand::Set { .. })
            .then(crate::windows::InvalidateWindowCacheGuard::new);
        cursor::controls(&self.state).apply(command).await
    }
    /// The focus click already read the focused element back.
    async fn settle_focus_click(&self, _window_id: Option<u64>, _foreground: bool) {}
    fn capabilities(&self) -> OsCapabilities {
        OsCapabilities {
            prompts_for_permissions: report::should_prompt_permissions(
                true,
                self.state.host_owns_permission_ux,
            ),
            ..OsCapabilities::MACOS
        }
    }
    async fn permissions(&self, request: PermissionRequest) -> PermissionReport {
        report::permissions(&self.state, request).await
    }
    async fn extra(&self, command: Extra) -> Result<ExtraAnswer, Refusal> {
        match command {
            Extra::AgentDisplay(command) => agent_display::run(command)
                .await
                .map(ExtraAnswer::AgentDisplay),
            _ => Err(Refusal::failed("this OS has no such tool")),
        }
    }
    const WALK_LIMITS: WalkLimits = observe::WALK_LIMITS;
    type Window = observe::Window;
    fn verify_window(&self, target: WindowTarget) -> Result<observe::Window, Refusal> {
        observe::verify(target)
    }
    fn walk_tree(&self, window: &observe::Window, walk: &TreeWalk) -> RawTree<Self::Snapshot> {
        observe::walk(window, walk)
    }
    fn capture_window(&self, window: &observe::Window, request: ShotRequest) -> ShotRead {
        observe::capture(window, request)
    }
    fn capture_window_recording(
        &self,
        window: &observe::Window,
        request: ShotRequest,
        recorder: &cua_driver_core::os::ShotRecorder,
    ) -> ShotRead {
        observe::capture_recording(window, request, recorder)
    }
    fn window_facts(&self, window: &observe::Window) -> Result<WindowFacts, Refusal> {
        observe::facts(window)
    }
    const FRAME_ROUTE: ActionTransport = ActionTransport::MacosAxWindowFrame;
    fn set_frame(&self, window: &observe::Window, to: Rect) -> Result<FrameReadback, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        frame::set(window, to)
    }
    const PROBES: WindowProbes<Self::Window> = WindowProbes {
        host: Some(observe::host),
        background: Some(observe::background),
        ..WindowProbes::NONE
    };
    fn frontmost(&self) -> cua_driver_core::active_context::Frontmost {
        windows::frontmost().unwrap_or_default()
    }
    fn browser_tabs(
        &self,
        query: &cua_driver_core::browser::tabs::BrowserQuery<'_>,
    ) -> Result<cua_driver_core::browser::tabs::BrowserReport, Refusal> {
        crate::ax::browser_tabs::inspect(query)
    }
    fn frontmost_document(&self, pid: u32, window: u64) -> Option<String> {
        windows::document(pid.try_into().ok()?, window.try_into().ok()?)
    }
    fn window_owner(&self, id: u64) -> Option<u32> {
        crate::windows::describe_window(id.try_into().ok()?)?
            .pid
            .try_into()
            .ok()
    }
    fn lock_state(&self) -> cua_driver_core::screen_lock::LockState {
        crate::session::current_lock_state()
    }
    fn admit_capture(&self) -> anyhow::Result<()> {
        use cua_driver_core::screen_lock::{admit, LockScope};
        admit(LockScope::Capture, &self.lock_state(), None)
    }
    fn screen_locked(&self) -> bool {
        // Route through the cache-first, event-driven `current_lock_state()`
        // (zero IPC when warm unlocked or a lock/screen-saver signal is active,
        // bounded single-flight probe on cold miss, fail-closed on `Locked` or
        // `Unknown`) instead of an unbounded `CGSessionCopyCurrentDictionary`
        // call on every partial accessibility walk.
        crate::session::screen_locked_from_state(&self.lock_state())
    }
    fn captures(&self) -> Option<&CaptureService> {
        Some(&self.state.captures)
    }
    fn window_action_size(&self, target: WindowTarget) -> Result<(u32, u32), Refusal> {
        self.verify_window(target)?;
        Ok(px_frame::resolve_window_px_frame(target.window.0 as u32)?.native_size)
    }
    fn image_limits(&self, session: Option<&str>) -> ImageLimits {
        let config = self.state.config.read().unwrap();
        let max = self
            .state
            .session_config
            .effective_max_image_dimension(session, &config);
        ImageLimits {
            window: max,
            desktop: max,
        }
    }
    fn capture_display(&self, display_id: Option<&str>, cap: u32) -> Result<RawDesktop, Refusal> {
        screen::capture_display(display_id, cap, None)
    }
    fn capture_display_filtered(
        &self,
        display_id: Option<&str>,
        cap: u32,
        filter: &cua_driver_core::CaptureFilter,
    ) -> Result<RawDesktop, Refusal> {
        screen::capture_display(display_id, cap, (!filter.is_empty()).then_some(filter))
    }
    fn visible_surfaces(
        &self,
        filter: &cua_driver_core::CaptureFilter,
    ) -> Result<Vec<cua_driver_core::capture_filter::InputSurface>, Refusal> {
        crate::capture::visibility::input_surfaces(filter)
    }
    fn capture_isolated_window(
        &self,
        window: &observe::Window,
        request: ShotRequest,
        recorder: &cua_driver_core::os::ShotRecorder,
    ) -> ShotRead {
        // Discard the optional staged display crop. Only this window's
        // native backing image may satisfy a filtered request.
        let _ = cua_driver_core::desktop_state::Dispatch::take_display_frame();
        observe::capture_recording(window, request, recorder)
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
    fn app_bundle(&self, pid: u32) -> AppNames {
        windows::app_names(pid)
    }
    async fn bring_forward(&self, target: &ActivateWindow) -> Result<Activation, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        front::bring_forward(target).await
    }
    async fn click(&self, input: Input<Self, Click>) -> Sent {
        self.send_click(input).await
    }
    async fn aim_button(&self, input: Input<Self, Click>) -> Result<Button, Refusal> {
        self.button_target(input).await
    }
    fn pointer_down(&self, button: &Button) -> Sent {
        crate::input::mouse::post_button(button, true)?;
        Ok(button.sent(ActionTransport::MacosCgEventPid))
    }
    fn pointer_up(&self, button: &Button) -> Sent {
        crate::input::mouse::post_button(button, false)?;
        Ok(button.sent(ActionTransport::MacosCgEventPid))
    }
    async fn hover(&self, input: Input<Self, Hover>) -> Sent {
        self.send_hover(input).await
    }
    async fn drag(&self, input: Input<Self, Drag>) -> Sent {
        self.send_drag(input).await
    }
    async fn scroll(&self, input: Input<Self, Scroll>) -> Sent {
        self.send_scroll(input).await
    }
    async fn key(&self, input: Input<Self, Key>) -> Sent {
        self.send_key(input).await
    }
    async fn type_text(&self, input: Input<Self, Text>) -> Sent {
        self.send_text(input).await
    }
    async fn set_value(&self, input: Input<Self, String>) -> Sent {
        self.send_value(input).await
    }
    async fn invoke_menu(&self, input: Menu) -> Sent {
        self.send_menu(input).await
    }
    fn after_release(guard: &Self::ForegroundGuard) -> cua_driver_core::os::AfterRelease {
        guard.after()
    }
    type Front = foreground::Front;
    type ForegroundGuard = foreground::Guard;
    fn acquire_foreground(&self, front: Self::Front) -> Result<Self::ForegroundGuard, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        foreground::acquire(front)
    }
    fn launch_app_candidates(&self) -> Arc<[cua_driver_core::default_apps::Candidate]> {
        crate::apps::defaults::fresh_candidates().into()
    }
    fn preferred_app_candidates(&self) -> Arc<[cua_driver_core::default_apps::Candidate]> {
        crate::apps::defaults::candidates()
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
                    None,
                )
            })
            .collect()
    }
    async fn launch(&self, launch: Launch) -> Result<Launched, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        launch::launch(launch).await
    }
    fn terminate(&self, pid: u32) -> Result<Terminated, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        process::terminate(pid)
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use cua_driver_core::{os::Refusal, protocol::ToolResult};

    /// The object a client reads beside the message.
    pub(crate) fn published(refusal: Refusal) -> serde_json::Value {
        ToolResult::from(refusal)
            .structured_content
            .unwrap_or_default()
    }

    #[test]
    fn native_screen_locked_matches_fail_closed_lock_state_mapping() {
        use super::{Native, State};
        use cua_driver_core::os::Os;
        use std::sync::Arc;

        let native = Native {
            state: Arc::new(State::new(false, false, None)),
        };
        let state = native.lock_state();
        let locked = native.screen_locked();
        assert_eq!(locked, crate::session::screen_locked_from_state(&state));
    }
}
