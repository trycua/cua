// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The native steps behind [`cua_driver_core::os::Os`]. Each
//! asks the desktop one thing, or sends it one input, and returns what it
//! said; the order of the steps, their state and the answer a client reads
//! belong to core.

mod apps;
mod budget;
mod click;
pub(crate) mod cursor;
mod drag;
pub(crate) mod element;
mod frame;
mod hover;
mod key;
mod launch;
mod menu;
pub(crate) mod observe;
mod parallel_drag;
mod permissions;
mod permissions_report;
mod process;
pub(crate) mod reach;
pub(crate) mod refuse;
pub(crate) mod screen;
mod scroll;
mod sent;
mod text;
mod value;
mod windows;
mod wm_chord;

use crate::{
    input::{foreground, Request},
    interaction::{ForegroundGuard, Front},
    registry::State,
    wayland::{
        agent_seat::{self, Action, DeliveryRoute::Foreground},
        is_wayland, seat_input,
    },
};
use async_trait::async_trait;
use cua_driver_contract::Platform;
use cua_driver_core::{
    action_record::ActionTransport,
    browser::platform::BrowserPlatform,
    capture_runtime::CaptureService,
    desktop_state::spawn_blocking,
    os::{
        ActivateWindow, Activation, AppList, Button, Click, CursorAnswer, CursorCommand, Display,
        Drag, Extra, ExtraAnswer, FrameReadback, Hover, ImageLimits, Input, Key, Launch, Launched,
        Menu, Os, OsCapabilities, PermissionReport, PermissionRequest, Pointer, RawDesktop,
        RawTree, Rect, Refusal, RefusalCode, Scroll, Sent, ShotRead, ShotRequest, Terminated, Text,
        TreeWalk, WindowFacts, WindowInventory, WindowProbes, WindowScope, WindowTarget,
        FOCUS_CLICK_SETTLE,
    },
    screen_lock::LockScope,
    window_target::TargetResolver,
};
use refuse::{input_refusal, worked};
use std::{sync::Arc, time::Duration};

#[derive(Clone)]
pub(crate) struct Native {
    pub(crate) state: Arc<State>,
}

#[async_trait]
impl Os for Native {
    const PLATFORM: Platform = Platform::Linux;

    type Snapshot = crate::atspi::snapshot::AtspiSnapshot;
    fn bind(&self, rows: Arc<crate::atspi::Snapshots>, captures: Arc<CaptureService>) -> Self {
        let mut state = (*self.state).clone();
        state.snapshots = rows;
        state.capture_service = captures;
        Self {
            state: Arc::new(state),
        }
    }
    const TARGETS: Option<TargetResolver> = Some(TargetResolver {
        point: Some(crate::window_target::at_point),
        fallback: Some(crate::window_target::fallback),
        not_found_note: Some(|pid| crate::atspi::unlisted_window_note(u32::try_from(pid).ok()?)),
        token_owner: true,
        snapshot_window: true,
        read: Some(observe::window_of),
        ..TargetResolver::new(crate::window_target::pid_window_target_candidates)
    });
    fn snapshots(&self) -> &cua_driver_core::observations::Observations<Self::Snapshot> {
        &self.state.snapshots
    }
    async fn processes(&self, pid: i64) -> Option<cua_driver_core::browser::ProcessFingerprint> {
        crate::browser_platform::LinuxBrowserPlatform
            .process_fingerprint(pid)
            .await
    }
    async fn cursor(&self, command: CursorCommand) -> Result<CursorAnswer, Refusal> {
        cursor::sessions(&self.state).apply(command).await
    }
    async fn permissions(&self, _request: PermissionRequest) -> PermissionReport {
        permissions::read().await
    }
    async fn extra(&self, command: Extra) -> Result<ExtraAnswer, Refusal> {
        let Extra::ParallelDrag(drags) = command else {
            return Err(Refusal::failed("Linux has no such tool"));
        };
        let sent = parallel_drag::drag_all(self.state.clone(), drags).await?;
        Ok(ExtraAnswer::ParallelDrag(sent))
    }
    async fn settle_focus_click(&self, window_id: Option<u64>, _foreground: bool) {
        let Some(window) = window_id else {
            return tokio::time::sleep(FOCUS_CLICK_SETTLE).await;
        };
        let _ =
            spawn_blocking(move || crate::input::settle_client(window, FOCUS_CLICK_SETTLE)).await;
    }
    const WALK_LIMITS: cua_driver_core::walk_defaults::WalkLimits = observe::WALK_LIMITS;
    type Window = observe::Window;
    const PROBES: WindowProbes<Self::Window> = WindowProbes {
        process_instance: |window| window.instance,
        web_renderer: observe::is_chromium,
        ..WindowProbes::NONE
    };
    fn verify_window(&self, target: WindowTarget) -> Result<observe::Window, Refusal> {
        observe::verify(target)
    }
    fn walk_tree(&self, window: &observe::Window, walk: &TreeWalk) -> RawTree<Self::Snapshot> {
        observe::walk(window, walk)
    }
    fn capture_window(&self, window: &observe::Window, request: ShotRequest) -> ShotRead {
        observe::capture(window, request)
    }
    fn capture_isolated_window(
        &self,
        window: &observe::Window,
        request: ShotRequest,
        _: &cua_driver_core::os::ShotRecorder,
    ) -> ShotRead {
        observe::isolated(window, request).into()
    }
    fn window_facts(&self, window: &observe::Window) -> Result<WindowFacts, Refusal> {
        Ok(observe::facts(window))
    }
    const FRAME_ROUTE: ActionTransport = ActionTransport::LinuxX11ConfigureWindow;
    fn set_frame(&self, window: &observe::Window, to: Rect) -> Result<FrameReadback, Refusal> {
        frame::set(window, to)
    }
    fn image_limits(&self, _session: Option<&str>) -> ImageLimits {
        ImageLimits {
            window: self.state.config.read().unwrap().max_image_dimension,
            desktop: 0,
        }
    }
    fn window_action_size(&self, target: WindowTarget) -> Result<(u32, u32), Refusal> {
        let (pid, xid) = (target.pid.0, target.window.0);
        self.verify_window(target)?;
        Ok(crate::desktop::desktop()
            .capture_window_image_with_overlay_report(xid, Some(pid))?
            .0
            .native)
    }
    fn captures(&self) -> Option<&CaptureService> {
        Some(&self.state.capture_service)
    }
    fn admit_capture(&self) -> anyhow::Result<()> {
        crate::interaction::admit_lock(LockScope::Capture, None)
    }
    fn capture_display(&self, display_id: Option<&str>, _cap: u32) -> Result<RawDesktop, Refusal> {
        screen::capture_display(display_id, None)
    }
    fn capture_display_filtered(
        &self,
        display_id: Option<&str>,
        _cap: u32,
        filter: &cua_driver_core::CaptureFilter,
    ) -> Result<RawDesktop, Refusal> {
        screen::capture_display(display_id, (!filter.is_empty()).then_some(filter))
    }
    fn visible_surfaces(
        &self,
        filter: &cua_driver_core::CaptureFilter,
    ) -> Result<Vec<cua_driver_core::capture_filter::InputSurface>, Refusal> {
        screen::visible_surfaces(filter)
    }
    fn browser_tabs(
        &self,
        query: &cua_driver_core::browser::tabs::BrowserQuery<'_>,
    ) -> Result<cua_driver_core::browser::tabs::BrowserReport, Refusal> {
        crate::atspi::native::browser_tabs::inspect(query)
    }
    fn frontmost(&self) -> cua_driver_core::active_context::Frontmost {
        if crate::desktop::desktop() != crate::desktop::Desktop::X11 {
            return Default::default();
        }
        crate::x11::visibility::frontmost().unwrap_or_default()
    }
    fn lock_state(&self) -> cua_driver_core::screen_lock::LockState {
        crate::interaction::lock_probe::locked()
    }
    fn window_owner(&self, id: u64) -> Option<u32> {
        if is_wayland() {
            return crate::wayland::list_windows_checked(None)
                .ok()?
                .into_iter()
                .find(|w| w.xid == id)?
                .pid;
        }
        crate::x11::visibility::owner(id)
    }
    fn app_identifiers(&self, pid: u32, window: Option<u64>) -> Vec<String> {
        if !is_wayland() {
            return crate::x11::visibility::app_identifiers(pid, window).unwrap_or_default();
        }
        let mut names = crate::x11::visibility::process_names(pid);
        names.extend(
            crate::wayland::list_windows_dispatch(Some(pid))
                .into_iter()
                .map(|w| w.app_name),
        );
        names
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
    async fn bring_forward(&self, target: &ActivateWindow) -> Result<Activation, Refusal> {
        let (pid, named) = (target.pid, target.window_id);
        if is_wayland() && agent_seat::serves_session() {
            let window =
                named.ok_or_else(|| seat_input::refusal(Foreground, "it needs a window_id"))?;
            let activate = Action::Activate;
            let mut sent =
                seat_input::send(&target.call, pid, window, Foreground, activate).await?;
            return Ok(Activation {
                pid,
                window: Some(window),
                path: "hyprland_seat",
                accepted: true,
                landed: true,
                // Only an app the user admitted has more to say.
                note: sent.notes.pop().map(|note| note.into_owned()),
                ..Activation::default()
            });
        }
        worked(spawn_blocking(move || Ok(bring_to_front(pid, named))).await)?
    }
    async fn admit_press(&self, input: &Input<Self, Click>) -> Result<(), Refusal> {
        crate::security_prompt::prove_press(input).await
    }
    async fn click(&self, input: Input<Self, Click>) -> Sent {
        self.send_click(input).await
    }
    async fn aim_button(&self, input: Input<Self, Click>) -> Result<Button, Refusal> {
        self.button_target(input).await
    }
    fn pointer_down(&self, button: &Button) -> Sent {
        crate::input::post_button(button, true)?;
        Ok(button.sent(ActionTransport::LinuxXSendEvent))
    }
    fn pointer_up(&self, button: &Button) -> Sent {
        crate::input::post_button(button, false)?;
        Ok(button.sent(ActionTransport::LinuxXSendEvent))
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
    type Front = Front;
    type ForegroundGuard = ForegroundGuard;
    fn acquire_foreground(&self, front: Front) -> Result<ForegroundGuard, Refusal> {
        let request = Request::new(&front.action);
        ForegroundGuard::acquire(request, front.target, front.options, front.mode)
            .map_err(input_refusal)
    }
    /// The call's own action bounds the whole turn, and a caller that is gone
    /// ends it.
    async fn in_turn<R, J>(&self, front: Front, job: J) -> Result<R, Refusal>
    where
        R: Send + 'static,
        J: FnOnce(Front) -> R + Send + 'static,
    {
        let action = front.action.clone();
        let _abandon = action.abandon_on_drop();
        let turn = action.run_bounded("a foreground action", Duration::MAX, |_| Ok(job(front)));
        worked(turn.await)
    }
    fn applications(&self) -> AppList {
        apps::applications()
    }
    fn launch_app_candidates(&self) -> Arc<[cua_driver_core::default_apps::Candidate]> {
        crate::installed_apps::defaults::fresh_candidates().into()
    }
    fn preferred_app_candidates(&self) -> Arc<[cua_driver_core::default_apps::Candidate]> {
        crate::installed_apps::defaults::candidates()
    }
    async fn launch(&self, launch: Launch) -> Result<Launched, Refusal> {
        launch::launch(launch, None).await
    }
    async fn launch_default_browser(
        &self,
        launch: Launch,
        browser: cua_driver_core::PreferredApp,
    ) -> Result<Launched, Refusal> {
        launch::launch(launch, Some(browser)).await
    }
    fn terminate(&self, pid: u32) -> Result<Terminated, Refusal> {
        process::terminate(pid)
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

/// Activate the window, or the app's first one, and see it in front.
fn bring_to_front(pid: u32, named: Option<u64>) -> Result<Activation, Refusal> {
    let wayland = is_wayland();
    let first = || match wayland {
        true => crate::wayland::list_windows_dispatch(Some(pid)),
        false => crate::x11::list_windows(Some(pid)),
    };
    let window = named.or_else(|| first().first().map(|window| window.xid));
    let window = window.ok_or_else(|| {
        let none = Refusal::new(RefusalCode::WindowNotFound, "the app has no window");
        none.target(pid, None)
    })?;
    let mut done = Activation {
        pid,
        window: Some(window),
        path: "wayland",
        accepted: true,
        landed: true,
        now: Some(window),
        ..Activation::default()
    };
    if wayland {
        crate::wayland::activate_window(window, Some(pid)).map_err(input_refusal)?;
        return Ok(done);
    }
    done.path = "x11_net_active_window";
    let activation = crate::input::x11_activate_window_persistent(window).map_err(input_refusal)?;
    done.previous = activation.previous;
    done.restored = foreground::confirm_persistent_activation(
        window,
        done.previous,
        activation.was_focused,
        activation.was_minimized,
    )
    .map_err(input_refusal)?;
    Ok(done)
}
