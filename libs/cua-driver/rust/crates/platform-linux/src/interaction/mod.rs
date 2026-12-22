// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The layer every Linux compositor adapter shares: the lock, identity,
//! delivery, freshness, reach, motion and restore rules in [`policy`], the one
//! foreground transaction entry point, the deadline rule, the focus
//! read-back loop and the settle loop. Wayland adapters supply mechanical
//! save, focus and restore steps to the one transaction; X11 supplies
//! activate and report steps. Adapters measure geometry; niri's output and
//! placement limits stay in its pointer gate.

use std::time::{Duration, Instant};

use anyhow::Result;

use crate::input::{FocusGuardReport, ForegroundOptions, ForegroundReport};
use crate::session::Compositor;

pub mod facts;
pub mod policy;

use cua_driver_core::action_record::{
    ActionExecutionRecord, ActionTransport, ActualDelivery, RequestedDelivery,
};
use cua_driver_core::protocol::ToolResult;
use serde_json::Value;

use cua_driver_core::delivery::DeliveryMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Gesture {
    Click { button: u8, count: usize },
    Drag,
    Scroll,
    Key,
    Text,
    SetValue,
    InvokeMenu,
    BringToFront,
    Setup,
    Hold,
    Hover,
}

/// Plan with facts from a single runtime generation. The planner itself
/// performs no I/O and never grants focus as an error-recovery step.
#[derive(Clone, Copy)]
struct InputFacts {
    generation: u64,
    native: Option<Compositor>,
    proven: bool,
    isolated: bool,
    brief: bool,
}

impl InputFacts {
    fn read() -> Self {
        let session = crate::session::current();
        Self::for_session(
            &session,
            session.native() == Some(Compositor::Hyprland)
                && crate::wayland::hyprland_input::enabled(),
        )
    }

    fn for_session(session: &crate::session::LinuxSession, isolated: bool) -> Self {
        Self {
            generation: session.generation,
            native: session.native(),
            proven: session.unproven().is_none(),
            isolated,
            brief: cua_driver_core::delivery::brief_foreground_allowed(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowInputRoute {
    Semantic,
    X11Background,
    X11Foreground,
    HyprlandIsolated,
    HyprlandForeground,
    CuaInject,
    SharedForeground,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ForegroundPermit {
    generation: u64,
    gesture: Gesture,
}
impl ForegroundPermit {
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self {
            generation: crate::session::current().generation,
            gesture: Gesture::Key,
        }
    }

    pub(crate) fn check(&self) -> Result<()> {
        let runtime = crate::session::runtime();
        anyhow::ensure!(
            runtime.session.generation == self.generation,
            "window_identity_stale: desktop changed before activation"
        );
        runtime.admit_input()
    }
    fn restore(&self) -> RestoreMode {
        let policy = session_policy();
        match self.gesture {
            Gesture::Text => policy.typing,
            Gesture::Key => policy.key,
            Gesture::Click { button: 3, .. } | Gesture::SetValue => policy.menu,
            Gesture::Click { count: 1, .. } => policy.click,
            Gesture::Click { .. } | Gesture::Drag | Gesture::Scroll => policy.gesture,
            Gesture::Setup => policy.setup,
            Gesture::InvokeMenu => RestoreMode::RestorePrevious,
            Gesture::BringToFront | Gesture::Hold | Gesture::Hover => RestoreMode::LeaveFocused,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Admission {
    Background(Gesture),
    Foreground(ForegroundPermit),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Planned {
    gesture: Gesture,
    delivery: DeliveryMode,
}
#[derive(Clone, Copy, Debug)]
pub(crate) struct Admitted {
    native: Option<Compositor>,
    pub(crate) route: WindowInputRoute,
    requested: DeliveryMode,
    admission: Admission,
}

impl Planned {
    pub(crate) fn new(gesture: Gesture, delivery: DeliveryMode) -> Self {
        Self { gesture, delivery }
    }
    pub(crate) fn admit(self) -> Admitted {
        self.plan(InputFacts::read())
    }

    pub(crate) fn for_report(
        self,
        session: &crate::session::LinuxSession,
        isolated: bool,
    ) -> Admitted {
        self.plan(InputFacts::for_session(session, isolated))
    }

    fn plan(self, facts: InputFacts) -> Admitted {
        use Compositor::*;
        use WindowInputRoute::*;
        let Self { gesture, delivery } = self;
        let native = facts.native;
        let background = match native {
            None => X11Background,
            Some(_)
                if !facts.proven || matches!(gesture, Gesture::InvokeMenu | Gesture::SetValue) =>
            {
                Semantic
            }
            Some(Injected) => CuaInject,
            Some(Hyprland) if facts.isolated => HyprlandIsolated,
            Some(_) => Semantic,
        };
        // Never escalate a menu path, including a call that omitted the
        // mode. Opening a menu changes both keyboard and pointer focus.
        let retry = delivery.allows_escalation()
            && facts.brief
            && background == Semantic
            && matches!(gesture, Gesture::Key | Gesture::Drag);
        let foreground = delivery.is_foreground() || retry;
        let route = match native {
            _ if !foreground => background,
            None => X11Foreground,
            Some(Generic) => Semantic,
            Some(_) if !facts.proven => Semantic,
            Some(Injected) => CuaInject,
            Some(Hyprland) => HyprlandForeground,
            Some(Mutter | KWin | Sway | Niri | Umbriel) => SharedForeground,
        };
        let admission = if foreground && route != Semantic {
            Admission::Foreground(ForegroundPermit {
                generation: facts.generation,
                gesture,
            })
        } else {
            Admission::Background(gesture)
        };
        Admitted {
            native,
            route,
            requested: delivery,
            admission,
        }
    }
}

impl Admitted {
    pub(crate) fn delivery(self) -> DeliveryMode {
        match self.admission {
            Admission::Background(_) => self.requested,
            Admission::Foreground(_) => DeliveryMode::Foreground,
        }
    }

    pub(crate) fn background_gesture(self) -> Option<Gesture> {
        match self.admission {
            Admission::Background(gesture) if !self.requested.is_foreground() => Some(gesture),
            _ => None,
        }
    }

    pub(crate) fn actual(self) -> ActualDelivery {
        if self.delivery().is_foreground() && !self.injected() {
            ActualDelivery::Foreground
        } else {
            ActualDelivery::Background
        }
    }
    pub(crate) fn is_native(self) -> bool {
        self.native.is_some()
    }

    pub(crate) fn physical_refusal_code(self) -> Option<&'static str> {
        if self.route != WindowInputRoute::Semantic {
            return None;
        }
        Some(if self.requested.is_foreground() {
            "foreground_unavailable"
        } else {
            "background_unavailable"
        })
    }

    /// An accessible operation may run without a foreground loan. A shared
    /// keyboard or pointer cannot. Resolve this before reading a screenshot
    /// token so a missing image never hides a strict-background refusal.
    pub(crate) fn physical_refusal(self) -> Option<ToolResult> {
        let code = self.physical_refusal_code()?;
        if self.requested.is_foreground() {
            return Some(
                ToolResult::error("No attested foreground input route for this window.")
                    .with_structured(serde_json::json!({"code":code,"effect":"refused"})),
            );
        }
        Some(crate::input::delivery::background_unavailable_error(
            crate::input::delivery::BackgroundUnavailable::FocusedInputOnly,
        ))
    }

    pub(crate) fn coordinates<T>(
        self,
        resolve: impl FnOnce() -> std::result::Result<T, ToolResult>,
    ) -> std::result::Result<T, ToolResult> {
        match self.physical_refusal() {
            Some(reason) => Err(reason),
            None => resolve(),
        }
    }

    pub(crate) fn wheel_ticks(self, amount: usize, by: cua_driver_contract::ScrollBy) -> u32 {
        match (self.native, by) {
            (Some(Compositor::Niri), cua_driver_contract::ScrollBy::Page) => {
                (amount * crate::wayland::hyprland_input::PAGE_WHEEL_DETENTS) as u32
            }
            _ => amount as u32,
        }
    }
    pub(crate) fn isolated(self) -> bool {
        self.route == WindowInputRoute::HyprlandIsolated
    }
    pub(crate) fn plugin_foreground(self) -> bool {
        self.route == WindowInputRoute::HyprlandForeground
    }
    pub(crate) fn plugin(self) -> bool {
        matches!(
            self.route,
            WindowInputRoute::HyprlandIsolated | WindowInputRoute::HyprlandForeground
        )
    }
    pub(crate) fn injected(self) -> bool {
        self.route == WindowInputRoute::CuaInject
    }

    pub(crate) fn permit(self) -> Result<ForegroundPermit> {
        let Admission::Foreground(permit) = self.admission else {
            if self.requested.is_foreground() {
                anyhow::bail!("foreground_unavailable: no attested foreground route")
            }
            anyhow::bail!("background_unavailable: this request does not allow activation")
        };
        permit.check()?;
        Ok(permit)
    }

    pub(crate) fn bring_to_front(
        self,
        pid: u32,
        id: u64,
    ) -> Result<(ActionTransport, Option<u64>)> {
        use ActionTransport::*;
        let permit = self.permit()?;
        anyhow::ensure!(
            permit.gesture == Gesture::BringToFront,
            "invalid activation purpose"
        );
        let window = crate::inventory::exact(pid, id)?;
        if !self.is_native() {
            let prior = crate::input::foreground::bring_to_front(&permit, pid, id)?;
            return Ok((LinuxX11Activate, prior));
        }
        let route = ForegroundRoute::for_record(&window)?;
        let transport = match route {
            ForegroundRoute::Sway => LinuxSwayIpc,
            ForegroundRoute::Umbriel => LinuxUmbrielIpc,
            ForegroundRoute::Mutter => LinuxGnomeShell,
            ForegroundRoute::Niri => LinuxNiriIpc,
            ForegroundRoute::KWin => {
                crate::input::action::activate(|| ())?;
                kwin_capture::activate(&permit, id, Some(pid))?;
                return Ok((LinuxKWin, None));
            }
            ForegroundRoute::Hyprland => LinuxHyprlandIpc,
            ForegroundRoute::Injected => LinuxCuaCompositorInject,
        };
        route.activate(&permit, Window { pid, id }, &Previous::Window(None))?;
        Ok((transport, None))
    }

    pub(crate) fn foreground<T>(
        self,
        pid: u32,
        id: u64,
        body: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let permit = self.permit()?;
        with_target_foreground(&permit, pid, id, body)
    }

    pub(crate) fn x11<T>(
        self,
        id: u64,
        options: ForegroundOptions,
        body: impl FnOnce() -> Result<T>,
    ) -> Result<(T, ForegroundReport)> {
        let permit = self.permit()?;
        with_x11_foreground(&permit, id, options, body)
    }
}

/// Browser setup holds one foreground loan while reading back the native UI.
/// Only this closed set of gestures is available to the setup flow. The
/// clipboard is never part of the transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SetupInput<'a> {
    Ctrl(&'static str),
    Enter,
    Text(&'a str),
    Click(i32, i32),
}

pub(crate) fn with_setup_input<T>(
    pid: u32,
    id: u64,
    body: impl FnOnce(&dyn Fn(SetupInput<'_>) -> Result<()>) -> Result<T>,
) -> Result<T> {
    use SetupInput::*;
    let plan = Planned::new(Gesture::Setup, DeliveryMode::Foreground).admit();
    let permit = plan.permit()?;
    crate::security_prompt::refuse_active_prompt()?;
    plan.foreground(pid, id, || {
        let approved = crate::inventory::exact(pid, id)?;
        body(&|gesture| {
            permit.check()?;
            crate::security_prompt::refuse_active_prompt()?;
            let live = approved.refresh()?;
            if plan.is_native() {
                anyhow::ensure!(live.has_focus()?, "browser setup lost keyboard focus");
                match gesture {
                    Ctrl(key) => crate::wayland::hotkey_focused(&["ctrl".into(), key.into()]),
                    Enter => crate::wayland::press_key_focused("enter"),
                    Text(text) => crate::wayland::type_text_focused(text),
                    Click(x, y) => crate::wayland::click_focused(
                        crate::layout::space::Aimed::element(pid, id, x, y)?,
                        1,
                        1,
                    ),
                }
                .map(drop)
            } else {
                anyhow::ensure!(
                    crate::x11::focused_window_among(&[id]) == Some(id),
                    "browser setup lost keyboard focus"
                );
                Prepared::new(ActionTransport::LinuxXTest, || match gesture {
                    Ctrl(key) => crate::input::send_key_xtest(key, &["ctrl"]),
                    Enter => crate::input::send_key_xtest("enter", &[]),
                    Text(text) => crate::input::send_type_text_xtest(text),
                    Click(x, y) => crate::input::send_click_xtest_desktop(x, y, 1, 1),
                })
                .dispatch()?
                .finish()
                .map(drop)
            }
        })
    })
}

/// Only preparation may return Outcome::NotApplicable. There is no retry
/// transition out of a dispatch, including on a lost or partial reply.
pub(crate) struct Prepared<'a, T = ()> {
    transport: ActionTransport,
    send: Box<dyn FnOnce() -> Result<T> + 'a>,
}

pub(crate) enum Dispatched<T> {
    Sent(ActionTransport, T),
    Unknown(ActionTransport, anyhow::Error),
}

#[derive(Debug)]
pub(crate) struct DeliveryUnknown(pub ActionTransport, String, pub RequestedDelivery);

impl std::fmt::Display for DeliveryUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}. Input on {:?} may have been delivered, verify the result before retrying",
            self.1, self.0
        )
    }
}

impl<'a, T> Prepared<'a, T> {
    pub(crate) fn new(transport: ActionTransport, send: impl FnOnce() -> Result<T> + 'a) -> Self {
        Self {
            transport,
            send: Box::new(send),
        }
    }
    pub(crate) fn dispatch(self) -> Result<Dispatched<T>> {
        crate::input::action::admit(|| ())?;
        Ok(match (self.send)() {
            Ok(value) => Dispatched::Sent(self.transport, value),
            Err(error) => Dispatched::Unknown(self.transport, error),
        })
    }
}

impl<T> Dispatched<T> {
    pub(crate) fn finish(self) -> Result<(ActionTransport, T)> {
        self.finish_for(RequestedDelivery::Foreground)
    }
    pub(crate) fn finish_for(self, request: RequestedDelivery) -> Result<(ActionTransport, T)> {
        match self {
            Self::Sent(transport, value) => Ok((transport, value)),
            Self::Unknown(transport, error) => {
                let detail = error.to_string();
                Err(error.context(DeliveryUnknown(transport, detail, request)))
            }
        }
    }
}

/// Publish sender evidence even for gestures without a visual readback.
pub(crate) fn sent(
    tool: &str,
    args: &Value,
    transport: ActionTransport,
    delivery: ActualDelivery,
    summary: impl Into<String>,
) -> ToolResult {
    let mut value = serde_json::json!({"verified":false, "effect":"unverifiable"});
    match delivery {
        ActualDelivery::NotApplicable => value["scope"] = "desktop".into(),
        ActualDelivery::Foreground => value["delivery_mode"] = "foreground".into(),
        ActualDelivery::Background => value["delivery_mode"] = "background".into(),
        ActualDelivery::Unknown => {}
    }
    recorded(
        ToolResult::text(summary.into()).with_structured(value),
        tool,
        args,
        transport,
        delivery,
    )
}

pub(crate) fn recorded(
    mut result: ToolResult,
    tool: &str,
    args: &Value,
    transport: ActionTransport,
    delivery: ActualDelivery,
) -> ToolResult {
    if let Some(record) = &mut result.action_record {
        record.transport = transport;
    } else {
        let evidence = result.structured_content.as_ref().unwrap_or(&Value::Null);
        result.action_record =
            ActionExecutionRecord::from_dispatch(tool, args, evidence, transport, Some(delivery));
    }
    result
}

/// Refuse an operation of `scope` the session lock does not admit.
/// `focused` is the target's exact focus, read back right before dispatch.
pub fn admit_lock(scope: policy::Scope, focused: facts::Fact<bool>) -> Result<()> {
    let facts = facts::Facts {
        locked: facts::locked(),
        focused,
    };
    policy::lock(scope, &facts)
}

/// Whether a foreground transaction gives focus back once its body ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreMode {
    RestorePrevious,
    /// Confirm and activate the same way, then leave the target focused.
    LeaveFocused,
}

/// What each kind of foreground action does with the focus it took.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ForegroundPolicy {
    /// `type_text`.
    pub typing: RestoreMode,
    /// `press_key` and `hotkey`.
    pub key: RestoreMode,
    /// `click`.
    pub click: RestoreMode,
    /// `double_click`, `scroll` and `drag`.
    pub gesture: RestoreMode,
    /// `right_click` and `set_value`, whose input opens a menu or popup that
    /// giving focus back would close. The X11 restore detects that popup and
    /// keeps the target focused; the Wayland adapters cannot.
    pub menu: RestoreMode,
    /// The browser setup and consent flows, which act for the driver rather
    /// than the agent.
    pub setup: RestoreMode,
}

/// The one table of foreground restore rules. XWayland takes the X11 input
/// routes, so it reads the X11 row.
pub fn foreground_policy(desktop: Option<Compositor>) -> ForegroundPolicy {
    use RestoreMode::{LeaveFocused as Leave, RestorePrevious as Restore};
    match desktop {
        // niri restores the prior focus after gestures, as after clicks.
        Some(Compositor::Niri) => ForegroundPolicy {
            typing: Restore,
            key: Restore,
            click: Restore,
            gesture: Restore,
            menu: Leave,
            setup: Restore,
        },
        // On X11 every foreground action gives the active window back. Input
        // that opens a menu still leaves it open: the restore sees the menu's
        // popup and keeps the target focused.
        None => ForegroundPolicy {
            typing: Restore,
            key: Restore,
            click: Restore,
            gesture: Restore,
            menu: Restore,
            setup: Restore,
        },
        // The Wayland adapters do not detect a menu and would close it.
        Some(_) => ForegroundPolicy {
            typing: Restore,
            key: Restore,
            click: Restore,
            gesture: Leave,
            menu: Leave,
            setup: Restore,
        },
    }
}

/// This session's [`foreground_policy`].
pub fn session_policy() -> ForegroundPolicy {
    foreground_policy(crate::session::current().native())
}

use crate::wayland::{kwin_capture, kwin_gate, niri, shell_helper, sway_ipc, umbriel_ipc};
use cua_driver_core::desktop_state::{desktop, Coverage, Mode, Window, Worker};

/// An accessibility command can cause the application itself to take focus.
/// A different session or an absent readback cannot prove unchanged focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FocusWitness {
    Known(u64, Window),
    Unobserved,
}
impl FocusWitness {
    async fn read() -> Self {
        let generation = crate::session::current().generation;
        let sample = cua_driver_core::desktop_state::spawn_blocking(move || {
            let deadline = operation_deadline(FOCUS_CONFIRM_CAP);
            match crate::inventory::focused(deadline) {
                Ok(Some(window)) if generation == crate::session::current().generation => {
                    Self::Known(generation, window)
                }
                _ => Self::Unobserved,
            }
        });
        tokio::time::timeout(FOCUS_CONFIRM_CAP, sample)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(Self::Unobserved)
    }

    fn effect(self, after: Self) -> &'static str {
        match (self, after) {
            (Self::Known(g, a), Self::Known(h, b)) if g == h => {
                if a == b {
                    "unchanged"
                } else {
                    "changed"
                }
            }
            _ => "unobserved",
        }
    }
}

/// Both credential checks have run before sampling. No X focus information is
/// used for a native semantic action, even when the client is an XWayland app.
pub(crate) async fn observe_input<T: cua_driver_core::tool::Tool>(
    tool: &T,
    args: Value,
) -> ToolResult {
    use cua_driver_core::action_record::{ActionEffect, ActionEvidence, EvidenceKind};
    use cua_driver_core::protocol::Content;
    if !crate::session::is_wayland()
        || args.get("scope").and_then(Value::as_str) == Some("desktop")
        || !matches!(
            tool.def().name.as_str(),
            "click"
                | "double_click"
                | "right_click"
                | "scroll"
                | "type_text"
                | "set_value"
                | "invoke_menu"
        )
    {
        return tool.invoke(args).await;
    }
    let before = FocusWitness::read().await;
    let mut result = tool.invoke(args).await;
    if let Some(record) = result.action_record.as_mut().filter(|record| {
        record.effect != ActionEffect::Refused
            && matches!(
                record.transport,
                ActionTransport::LinuxAtSpiAction | ActionTransport::LinuxAtSpiValue
            )
    }) {
        let effect = before.effect(FocusWitness::read().await);
        let detail = format!("Compositor focus {effect}.");
        record.evidence.push(ActionEvidence {
            kind: EvidenceKind::NativeApiResult,
            detail: detail.clone(),
        });
        if let Some(Content::Text { text, .. }) = result.content.first_mut() {
            text.push(' ');
            text.push_str(&detail);
        }
    }
    result
}

/// The inventory identifies the activation adapter. No probing a second
/// compositor if the selected one cannot confirm the target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ForegroundRoute {
    Sway,
    Umbriel,
    Mutter,
    KWin,
    Niri,
    Hyprland,
    Injected,
}

#[derive(Clone)]
enum Previous {
    AlreadyFocused,
    Window(Option<Window>),
    Niri(Box<niri::SavedFocus>),
}

impl Previous {
    fn window(&self, target: Window) -> Window {
        match self {
            Self::AlreadyFocused => target,
            Self::Window(prior) => prior.unwrap_or_default(),
            Self::Niri(saved) => saved.previous(),
        }
    }
}

impl ForegroundRoute {
    fn for_record(record: &crate::inventory::WindowRecord) -> Result<Self> {
        use crate::inventory::Provider;
        Ok(match record.provider {
            Provider::Sway => Self::Sway,
            Provider::Umbriel => Self::Umbriel,
            Provider::Mutter => Self::Mutter,
            Provider::KWin => Self::KWin,
            Provider::Niri => Self::Niri,
            Provider::Hyprland => Self::Hyprland,
            Provider::Injected => Self::Injected,
            Provider::KWinHelper => {
                policy::delivery(&facts::Fact::Known(false))?;
                unreachable!("a focus-only helper cannot bind global input")
            }
            _ => anyhow::bail!("foreground_unavailable: no attested focus adapter"),
        })
    }

    fn focused(self, deadline: Instant) -> Result<Option<Window>> {
        if self == Self::Injected {
            return Ok(None);
        }
        crate::inventory::focused(deadline)
    }

    fn save(self, target: Window, mode: RestoreMode) -> Result<Previous> {
        if self == Self::Niri {
            return niri::save_focus(&mut niri::ipc(), target.pid, target.id).map(|prior| {
                prior.map_or(Previous::AlreadyFocused, |p| Previous::Niri(Box::new(p)))
            });
        }
        let mut prior = self.focused(operation_deadline(FOCUS_CONFIRM_CAP))?;
        if prior.is_some_and(|p| p.id == target.id && (p.pid == 0 || p.pid == target.pid)) {
            return Ok(Previous::AlreadyFocused);
        }
        if self == Self::Mutter && mode == RestoreMode::RestorePrevious {
            prior = Some(policy::restore(facts::Fact::Known(prior))?);
        }
        if self == Self::KWin {
            let owner = kwin_capture::popup_owner(target.id)
                .and_then(|uuid| kwin_capture::known_id_for(&uuid));
            prior = kwin_restore_target(target.id, prior.map(|p| p.id), owner)
                .map(|id| Window { pid: 0, id });
        }
        Ok(Previous::Window(prior))
    }

    fn activate(self, permit: &ForegroundPermit, target: Window, prior: &Previous) -> Result<()> {
        permit.check()?;
        if matches!(prior, Previous::AlreadyFocused) {
            return Ok(());
        }
        crate::input::action::activate(|| ())?;
        let Window { pid, id } = target;
        let deadline = operation_deadline(FOCUS_CONFIRM_CAP);
        match self {
            Self::Sway => sway_ipc::focus(permit, pid, id, deadline),
            Self::Umbriel => umbriel_ipc::focus(permit, pid, id, deadline),
            Self::Mutter => shell_helper::trusted_focus_window(permit, pid, id, deadline),
            Self::KWin => kwin_gate::activate_for_input(permit, id, Some(pid)),
            Self::Niri => match prior {
                Previous::Niri(saved) => {
                    niri::focus_saved(permit, &mut niri::ipc(), saved, niri::FOCUS_CONFIRM_TIMEOUT)
                }
                _ => niri::activate(permit, id, Some(pid)),
            },
            Self::Hyprland => {
                anyhow::ensure!(
                    crate::wayland::hyprland::target_is_active(id, Some(pid))?,
                    "foreground_unavailable: target needs the Hyprland input plugin"
                );
                Ok(())
            }
            Self::Injected => crate::wayland::cua_compositor::activate(permit, pid, id),
        }
    }

    fn restore(
        self,
        permit: &ForegroundPermit,
        target: Window,
        prior: Previous,
        deadline: Instant,
    ) -> Result<()> {
        if permit.restore() == RestoreMode::LeaveFocused {
            return Ok(());
        }
        permit.check()?;
        let saved = match prior {
            Previous::AlreadyFocused | Previous::Window(None) => return Ok(()),
            Previous::Niri(saved) => {
                return niri::restore_saved(permit, &mut niri::ipc(), *saved, deadline)
            }
            Previous::Window(Some(window)) => window,
        };
        // A newer user selection, including a menu opened by the action,
        // supersedes the saved focus. Never restore an unrelated window.
        if self
            .focused(deadline)?
            .is_some_and(|now| now.id != target.id)
        {
            return Ok(());
        }
        match self {
            Self::Sway => sway_ipc::focus(permit, saved.pid, saved.id, deadline),
            Self::Umbriel => umbriel_ipc::focus(permit, saved.pid, saved.id, deadline),
            Self::Mutter => {
                shell_helper::trusted_focus_window(permit, saved.pid, saved.id, deadline)
            }
            Self::KWin => kwin_capture::activate(permit, saved.id, None),
            _ => Ok(()),
        }
    }
}

fn with_target_foreground<T>(
    permit: &ForegroundPermit,
    pid: u32,
    window_id: u64,
    body: impl FnOnce() -> Result<T>,
) -> Result<T> {
    permit.check()?;
    if !crate::session::is_wayland() {
        return with_x11_foreground(permit, window_id, ForegroundOptions::pointer(), body)
            .map(|(value, _)| value);
    }
    let window = crate::inventory::exact(pid, window_id)?;
    let route = ForegroundRoute::for_record(&window)?;
    let target = Window { pid, id: window_id };
    let _target = crate::wayland::bind_foreground_target(pid, window_id);
    let confirm = || {
        let live = window.refresh()?;
        if route == ForegroundRoute::Injected {
            return admit_lock(policy::Scope::TargetBoundInput, facts::Fact::Known(true));
        }
        anyhow::ensure!(
            live.has_focus()?,
            "foreground_unavailable: target did not retain exact focus"
        );
        admit_lock(policy::Scope::WindowInput, facts::Fact::Known(true))
    };
    let run = || {
        if desktop().snapshot().coverage.contains(Coverage::FOCUS) {
            let saved = route.save(target, permit.restore())?;
            let prior = saved.window(target);
            let mode = if prior.id != target.id && prior.id != 0 {
                Mode::Borrowed
            } else {
                Mode::Active
            };
            let worker = Worker::begin(target, prior, mode, {
                let permit = *permit;
                let saved = saved.clone();
                move |_| route.restore(&permit, target, saved, Instant::now() + CLEANUP_CAP)
            })?;
            if worker.first {
                route.activate(permit, target, &saved)?;
            }
            worker.validate(confirm)?;
            return Completion::settle(worker.run(body), None).result();
        }
        transaction(
            &mut (),
            |_| route.save(target, permit.restore()).map(Some),
            |_, prior| route.activate(permit, target, prior),
            || {
                confirm()?;
                body()
            },
            |_, prior, deadline| route.restore(permit, target, prior, deadline),
        )
    };
    if route == ForegroundRoute::KWin {
        crate::wayland::refuse_kwin_input(window_id)?;
        kwin_gate::gated(window_id, run)
    } else {
        run()
    }
}

/// Which previously active KWin window to re-activate after an action on
/// `window_id`. Re-activating `window_id` itself is a no-op, and re-activating
/// a popup's verified owning top-level can dismiss a submenu or steal focus
/// from a dialog opened by the action.
fn kwin_restore_target(
    window_id: u64,
    prior: Option<u64>,
    popup_owner: Option<u64>,
) -> Option<u64> {
    prior.filter(|prior| *prior != window_id && Some(*prior) != popup_owner)
}

/// The X11 foreground transaction (`delivery_mode:"foreground"`): activate
/// `xid` and read back that it holds the active window and input focus,
/// admit the lock for window input, run `body`, then report where focus and
/// the target process's windows ended up. [`RestoreMode::RestorePrevious`]
/// then gives the focus back to the window that held it before, even when
/// activation or the body failed, since focus may have moved either way,
/// unless the body opened a menu: the target then keeps the focus and the
/// report names the menu ([`ForegroundReport::menu_open`]).
/// [`RestoreMode::LeaveFocused`] leaves the target active.
fn with_x11_foreground<T>(
    permit: &ForegroundPermit,
    xid: u64,
    opts: ForegroundOptions,
    body: impl FnOnce() -> Result<T>,
) -> Result<(T, ForegroundReport)> {
    permit.check()?;
    anyhow::ensure!(
        !crate::session::is_wayland(),
        "foreground_unavailable: native surface is not an X11 window"
    );
    let mode = permit.restore();
    use crate::input::{focus_guard::FocusSnapshot, foreground};
    use cua_driver_core::desktop_state::{Dispatch, Mode, Release, Window, Worker};
    let _transaction = (mode == RestoreMode::RestorePrevious)
        .then(hold_transaction)
        .transpose()?;
    let target_pid = crate::x11::window_pid(xid).or(opts.target_pid);
    let target = Window {
        pid: target_pid.unwrap_or_default(),
        id: xid,
    };
    let retained = matches!(Dispatch::current().focus_guard(),
        Some((Mode::Active | Mode::Borrowed, window)) if window == target);
    let prior = if !retained && mode == RestoreMode::RestorePrevious {
        Some(FocusSnapshot::capture().ok_or_else(|| {
            anyhow::anyhow!(
                "{}: the prior X11 focus could not be read, so nothing was focused",
                foreground::CODE_UNAVAILABLE
            )
        })?)
    } else {
        None
    };
    let saved = prior
        .as_ref()
        .map(FocusSnapshot::previous)
        .unwrap_or_default();
    let borrowed = saved.id != 0 && saved.id != xid;
    let batched = cua_driver_core::step_pacing::in_batch();
    let worker = Worker::begin_with_modal_guard(
        target,
        saved,
        if borrowed {
            Mode::Borrowed
        } else {
            Mode::Active
        },
        {
            let prior = prior.clone();
            move |release| {
                if let Some(saved) = prior.filter(|p| p.previous_focus_window().is_some()) {
                    if borrowed && (batched || release == Release::Interrupted) {
                        saved.menu_after(xid as u32, target_pid);
                    }
                    let restored = saved.restore_after_foreground(target_pid);
                    if let Some(why) = unrestored_reason(restored.as_ref()) {
                        anyhow::bail!("{why}");
                    }
                    if borrowed && restored.is_some_and(|r| r.restored) {
                        return Ok(Some(Box::new(move |dialog| {
                            saved.restore_late_dialog(target, dialog)
                        })));
                    }
                }
                Ok(None)
            }
        },
    )?;
    // Never re-activate after a loss, even between two SDK calls.
    let may_activate = worker.first && saved.id != xid;
    let activated = foreground::activate(permit, xid, opts, may_activate)?;
    admit_lock(policy::Scope::WindowInput, facts::Fact::Known(true))?;
    activated.validate(&worker)?;
    let value = Completion::settle(worker.run(body), None).result()?;
    let mut report = activated.report();
    if borrowed {
        if let Some(prior) = prior.filter(|_| !batched) {
            report.menu_open = prior.menu_after(xid as u32, target_pid);
        }
    }
    Ok((value, report))
}

/// The focus moved and was not given back, though the prior window still
/// exists and the action did not open a dialog over it.
fn kept_focus(r: &FocusGuardReport) -> bool {
    r.changed
        && !r.restored
        && !r.user_selection
        && r.closed_window.is_none()
        && r.modal_for.is_none()
}

/// Why an X11 foreground restore failed, or `None` when the focus is where
/// the action should leave it: given back, on the window that replaced a
/// closed prior, on a dialog the action opened over the prior window (a
/// modal blocks its parent, so giving the focus back cannot hold), or on
/// the target while a menu it opened holds the grab.
pub(crate) fn unrestored_reason(report: Option<&FocusGuardReport>) -> Option<String> {
    match report {
        None => Some("the display could not be opened".to_owned()),
        Some(r) if kept_focus(r) && r.grab_held_by.is_none() => {
            Some(format!("not_restored ({})", r.changes.join(", ")))
        }
        Some(_) => None,
    }
}

/// How long a compositor may take to apply and report a focus change.
const FOCUS_CONFIRM_CAP: Duration = Duration::from_millis(500);

/// A completed native transaction has no edge back into transport selection.
/// Readback and cleanup failures keep the source (including DeliveryUnknown).
#[derive(Debug)]
enum Completion<T> {
    Settled(T),
    Restored(T),
    Refused(anyhow::Error),
}
impl<T> Completion<T> {
    fn settle(body: Result<T>, cleanup: Option<Result<()>>) -> Self {
        match (body, cleanup) {
            (Ok(value), None) => Self::Settled(value),
            (Ok(value), Some(Ok(()))) => Self::Restored(value),
            (Err(error), None | Some(Ok(()))) => Self::Refused(error),
            (Ok(_), Some(Err(error))) => Self::Refused(
                error.context("the input was sent, but the prior focus could not be restored"),
            ),
            (Err(error), Some(Err(restore))) => {
                let note =
                    format!("{error}; the prior focus also could not be restored: {restore:#}");
                Self::Refused(error.context(note))
            }
        }
    }
    fn result(self) -> Result<T> {
        match self {
            Self::Settled(value) | Self::Restored(value) => Ok(value),
            Self::Refused(error) => Err(error),
        }
    }
}

/// Foreground transaction for adapters without focus events: save the prior focus,
/// focus the target and read it back, run `body`, then restore the saved
/// focus within [`CLEANUP_CAP`]. `save` returns `None` when the target
/// already has focus, which runs `body` with nothing to restore. Once
/// `focus` was asked, focus may have moved even when the adapter could not
/// confirm it, so the restore runs either way. One transaction runs at a
/// time: a worker whose call timed out still gives focus back late, and a
/// retry on the same window would read that window as the prior focus and
/// lose it to the late restore.
pub(crate) fn transaction<A, S, T>(
    adapter: &mut A,
    save: impl FnOnce(&mut A) -> Result<Option<S>>,
    focus: impl FnOnce(&mut A, &S) -> Result<()>,
    body: impl FnOnce() -> Result<T>,
    restore: impl FnOnce(&mut A, S, Instant) -> Result<()>,
) -> Result<T> {
    let _transaction = hold_transaction()?;
    let Some(saved) = save(adapter)? else {
        return Completion::settle(body(), None).result();
    };
    let result = focus(adapter, &saved).and_then(|()| body());
    let cleanup = restore(adapter, saved, Instant::now() + CLEANUP_CAP);
    Completion::settle(result, Some(cleanup)).result()
}

/// One foreground transaction runs at a time across threads.
static TRANSACTION: std::sync::Mutex<()> = std::sync::Mutex::new(());

std::thread_local! {
    /// Nested setup operations share the outer transaction.
    static HOLDS_TRANSACTION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Wait for any other foreground transaction to give focus back, then hold
/// this one until it does. The holder's waits are bounded, and a caller
/// whose own call ends stops waiting.
fn hold_transaction() -> Result<HeldTransaction> {
    let already_held = HOLDS_TRANSACTION
        .try_with(std::cell::Cell::get)
        .unwrap_or(false);
    if already_held {
        // The outer transaction already holds focus for its body, so this one
        // takes no lock and its drop must not release the outer one.
        return Ok(HeldTransaction { guard: None });
    }
    let guard = loop {
        match TRANSACTION.try_lock() {
            Ok(held) => break held,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                crate::input::action::activate(|| ())?;
                pause(POLL);
            }
        }
    };
    let _ = HOLDS_TRANSACTION.try_with(|held| held.set(true));
    Ok(HeldTransaction { guard: Some(guard) })
}

/// The foreground transaction this thread holds. Only the outermost
/// transaction locks [`TRANSACTION`]; a nested one holds nothing and releases
/// nothing, so the outer transaction still runs last.
struct HeldTransaction {
    guard: Option<std::sync::MutexGuard<'static, ()>>,
}

impl Drop for HeldTransaction {
    fn drop(&mut self) {
        let released = self.guard.take();
        if released.is_some() {
            let _ = HOLDS_TRANSACTION.try_with(|held| held.set(false));
        }
        drop(released);
    }
}

/// The one budget every cleanup gets once its action is over, even past
/// the action's deadline: held inputs are released first, then focus is
/// restored, all within this cap from the start of cleanup.
pub const CLEANUP_CAP: Duration = Duration::from_millis(500);

const POLL: Duration = Duration::from_millis(10);
const SETTLE_READS: usize = 5;
const SETTLE_INTERVAL: Duration = Duration::from_millis(30);
const SETTLE_CAP: Duration = Duration::from_secs(1);

/// The deadline of an operation capped at `cap`, never past the deadline of
/// the action bound to this thread. Cleanup that must outlive the action
/// (releases, focus restore) takes `Instant::now() + cap` instead.
pub fn operation_deadline(cap: Duration) -> Instant {
    let capped = cua_driver_core::desktop_state::Dispatch::current().limit(Instant::now() + cap);
    crate::input::action::current().map_or(capped, |action| capped.min(action.deadline()))
}

/// Sleep for `cap`, never past the deadline of the action bound to this
/// thread. Input pacing waits here, so a call out of time stops waiting.
pub fn pause(cap: Duration) {
    std::thread::sleep(operation_deadline(cap).saturating_duration_since(Instant::now()));
}

/// Read `confirmed` back until it holds or `deadline` passes. The callback
/// receives the same absolute deadline for its own round trips.
/// A compositor that accepts a request has not applied it: only the
/// read-back says it did.
pub fn confirm<E>(
    deadline: Instant,
    mut confirmed: impl FnMut(Instant) -> Result<bool, E>,
) -> Result<bool, E> {
    while Instant::now() < deadline {
        if confirmed(deadline)? {
            return Ok(Instant::now() < deadline);
        }
        std::thread::sleep(POLL.min(deadline.saturating_duration_since(Instant::now())));
    }
    Ok(false)
}

/// Read `observe` until two consecutive reads agree on `key`, a few reads a
/// fixed interval apart. Callbacks receive the action-capped deadline and
/// must bound their round trips by it; late results refuse with `unsettled`.
/// Agreeing reads do not prove an animation finished.
pub fn settled<T, K: PartialEq, E>(
    mut observe: impl FnMut(Instant) -> Result<T, E>,
    key: impl Fn(&T) -> K,
    unsettled: impl FnOnce() -> E,
) -> Result<T, E> {
    let deadline = operation_deadline(SETTLE_CAP);
    if Instant::now() >= deadline {
        return Err(unsettled());
    }
    let mut last = observe(deadline)?;
    for _ in 1..SETTLE_READS {
        if Instant::now() + SETTLE_INTERVAL > deadline {
            break;
        }
        std::thread::sleep(SETTLE_INTERVAL);
        if Instant::now() >= deadline {
            break;
        }
        let next = observe(deadline)?;
        if Instant::now() < deadline
            && policy::settled(&key(&last), &facts::Fact::Known(key(&next)))
        {
            return Ok(next);
        }
        last = next;
    }
    Err(unsettled())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::action::{bind, Action};

    #[test]
    fn a_lost_reply_cannot_select_a_second_sender() {
        use crate::routes::{first_route, Outcome};
        use ActionTransport::*;
        let mut attempts = Vec::new();
        let picked = first_route(
            "keyboard",
            &[LinuxWaylandVirtualKeyboard, LinuxWtype, LinuxLibei],
            |route| {
                attempts.push(route);
                if route == LinuxWaylandVirtualKeyboard {
                    return Outcome::NotApplicable;
                }
                Outcome::Done(Prepared::new(route, || -> Result<()> {
                    anyhow::bail!("lost reply")
                }))
            },
        )
        .unwrap();
        let error = picked.dispatch().unwrap().finish().unwrap_err();
        assert_eq!(
            error.downcast_ref::<DeliveryUnknown>().unwrap().0,
            LinuxWtype
        );
        assert_eq!(attempts, [LinuxWaylandVirtualKeyboard, LinuxWtype]);
    }

    #[test]
    fn sender_evidence_cannot_be_overridden_by_a_legacy_label() {
        use ActionTransport::*;
        for transport in [
            LinuxWaylandVirtualKeyboard,
            LinuxWtype,
            LinuxLibei,
            LinuxCuaCompositorInject,
        ] {
            let result = recorded(
                ToolResult::text("sent")
                    .with_structured(serde_json::json!({"path":"x11_xtest_fg"})),
                "hotkey",
                &serde_json::json!({"delivery_mode":"foreground"}),
                transport,
                ActualDelivery::Foreground,
            );
            assert_eq!(result.action_record.unwrap().transport, transport);
        }
    }

    #[test]
    fn a_dialog_opened_over_the_prior_window_is_not_a_failed_restore() {
        let moved = FocusGuardReport {
            changed: true,
            changes: vec!["active 0x1->0x2".into()],
            ..FocusGuardReport::default()
        };
        assert_eq!(
            unrestored_reason(Some(&moved)).as_deref(),
            Some("not_restored (active 0x1->0x2)")
        );
        let modal = FocusGuardReport {
            modal_for: Some(1),
            ..moved.clone()
        };
        assert_eq!(unrestored_reason(Some(&modal)), None);
        let restored = FocusGuardReport {
            restored: true,
            ..moved
        };
        assert_eq!(unrestored_reason(Some(&restored)), None);
        assert!(unrestored_reason(None).is_some());
    }

    #[test]
    fn the_operation_deadline_never_passes_the_bound_action() {
        let unbound = operation_deadline(Duration::from_secs(5));
        assert!(unbound > Instant::now() + Duration::from_secs(4));
        let action = Action::new(Duration::from_millis(20));
        let _bound = bind(action.clone());
        assert!(operation_deadline(Duration::from_secs(5)) <= action.deadline());
    }

    #[test]
    fn x11_restores_every_action_and_wayland_all_but_menus_and_gestures_off_niri() {
        let compositors = [
            Compositor::Injected,
            Compositor::Hyprland,
            Compositor::Niri,
            Compositor::Generic,
        ];
        let x11 = [None];
        for desktop in x11 {
            let policy = foreground_policy(desktop);
            let modes = [
                policy.typing,
                policy.key,
                policy.click,
                policy.gesture,
                policy.menu,
                policy.setup,
            ];
            for mode in modes {
                assert_eq!(mode, RestoreMode::RestorePrevious, "{desktop:?}");
            }
        }
        for desktop in compositors.map(Some) {
            let policy = foreground_policy(desktop);
            for restored in [policy.typing, policy.key, policy.click, policy.setup] {
                assert_eq!(restored, RestoreMode::RestorePrevious, "{desktop:?}");
            }
            assert_eq!(policy.menu, RestoreMode::LeaveFocused, "{desktop:?}");
            let gesture = if desktop == Some(Compositor::Niri) {
                RestoreMode::RestorePrevious
            } else {
                RestoreMode::LeaveFocused
            };
            assert_eq!(policy.gesture, gesture, "{desktop:?}");
        }
    }

    #[test]
    fn focus_evidence_needs_two_authoritative_readbacks_from_one_generation() {
        let a = Window { pid: 7, id: 42 };
        let b = Window { pid: 7, id: 56 };
        let initial = FocusWitness::Known(4, a);
        assert_eq!(initial.effect(initial), "unchanged");
        assert_eq!(initial.effect(FocusWitness::Known(4, b)), "changed");
        assert_eq!(initial.effect(FocusWitness::Known(5, a)), "unobserved");
        assert_eq!(
            FocusWitness::Unobserved.effect(FocusWitness::Unobserved),
            "unobserved"
        );
        assert_eq!(initial.effect(FocusWitness::Unobserved), "unobserved");
    }

    #[test]
    fn a_shared_background_pointer_refuses_before_resolving_any_pixels() {
        use Compositor::*;
        for native in [
            None,
            Some(Sway),
            Some(Hyprland),
            Some(Niri),
            Some(Umbriel),
            Some(Mutter),
            Some(KWin),
            Some(Generic),
            Some(Injected),
        ] {
            for isolated in [false, true] {
                let facts = InputFacts {
                    generation: 3,
                    native,
                    proven: true,
                    isolated,
                    brief: true,
                };
                for gesture in [
                    Gesture::Click {
                        button: 3,
                        count: 1,
                    },
                    Gesture::Drag,
                    Gesture::Scroll,
                ] {
                    let plan = Planned::new(gesture, DeliveryMode::BackgroundStrict).plan(facts);
                    let independent = native.is_none()
                        || native == Some(Injected)
                        || (native == Some(Hyprland) && isolated);
                    let result = plan.coordinates(|| {
                        assert!(
                            independent,
                            "read pixels before refusing a shared pointer on {native:?}"
                        );
                        Ok(123)
                    });
                    if independent {
                        assert_eq!(result.unwrap(), 123);
                    } else {
                        assert_eq!(
                            result.unwrap_err().structured_content.unwrap()["code"],
                            "background_unavailable"
                        );
                    }
                    assert_eq!(plan.wheel_ticks(2, cua_driver_contract::ScrollBy::Line), 2);
                    assert_eq!(
                        plan.wheel_ticks(2, cua_driver_contract::ScrollBy::Page),
                        if native == Some(Niri) {
                            2 * crate::wayland::hyprland_input::PAGE_WHEEL_DETENTS as u32
                        } else {
                            2
                        }
                    );
                }
            }
        }
    }

    #[test]
    fn no_background_menu_or_strict_request_can_acquire_a_permit() {
        use Compositor::*;
        use Gesture::*;
        for native in [
            None,
            Some(Sway),
            Some(Niri),
            Some(Umbriel),
            Some(Mutter),
            Some(KWin),
            Some(Hyprland),
            Some(Injected),
            Some(Generic),
        ] {
            for brief in [false, true] {
                let facts = InputFacts {
                    generation: 1,
                    native,
                    proven: true,
                    isolated: true,
                    brief,
                };
                for gesture in [
                    Click {
                        button: 1,
                        count: 1,
                    },
                    Drag,
                    Scroll,
                    Key,
                    Text,
                    SetValue,
                    InvokeMenu,
                    Setup,
                    Hold,
                ] {
                    let strict = Planned::new(gesture, DeliveryMode::BackgroundStrict).plan(facts);
                    assert!(matches!(strict.admission, Admission::Background(_)));
                    assert!(strict.permit().is_err());
                }
                let menu = Planned::new(InvokeMenu, DeliveryMode::BackgroundPreferred).plan(facts);
                assert!(menu.permit().is_err());
                if native.is_some() {
                    assert_eq!(menu.route, WindowInputRoute::Semantic)
                }
                let fg = Planned::new(InvokeMenu, DeliveryMode::Foreground).plan(facts);
                assert_eq!(
                    matches!(fg.admission, Admission::Foreground(_)),
                    native != Some(Generic)
                );
            }
        }
    }

    #[test]
    fn confirm_reads_back_until_it_holds_and_never_starts_past_the_deadline() {
        let mut reads = 0;
        let deadline = Instant::now() + Duration::from_secs(1);
        let held = confirm(deadline, |received| {
            assert_eq!(received, deadline);
            reads += 1;
            Ok::<_, ()>(reads == 3)
        });
        assert_eq!((held, reads), (Ok(true), 3));
        let mut reads = 0;
        let expired = confirm(Instant::now(), |_| {
            reads += 1;
            Ok::<_, ()>(false)
        });
        assert_eq!((expired, reads), (Ok(false), 0));
        assert_eq!(
            confirm(Instant::now() + Duration::from_secs(1), |_| Err::<bool, _>(
                "unknown"
            )),
            Err("unknown")
        );
    }

    #[test]
    fn a_late_focus_read_back_does_not_confirm_delivery() {
        let deadline = Instant::now() + Duration::from_millis(10);
        assert_eq!(
            confirm(deadline, |received| {
                assert_eq!(received, deadline);
                std::thread::sleep(Duration::from_millis(20));
                Ok::<_, ()>(true)
            }),
            Ok(false)
        );
    }

    #[test]
    fn settle_stops_at_the_action_deadline() {
        let _bound = bind(Action::new(Duration::ZERO));
        let mut reads = 0;
        let moving = settled(
            |_| {
                reads += 1;
                Ok::<_, &str>(reads)
            },
            |read| *read,
            || "unsettled",
        );
        assert_eq!((moving, reads), (Err("unsettled"), 0));
    }

    #[test]
    fn a_nested_transaction_runs_inside_the_one_its_thread_holds() {
        // A GNOME click reaches `click_focused`'s libei fallback from inside
        // the foreground guard it already holds and re-enters it there. The
        // action is bound only around the nested call, as the outer caller's
        // is: binding it around the outer transaction instead would let a
        // slower test holding the process-wide lock fail this one.
        let sent = transaction(
            &mut (),
            |()| Ok(Some("prior")),
            |(), _| Ok(()),
            || {
                let _bound = bind(Action::new(Duration::from_millis(200)));
                transaction(
                    &mut (),
                    |()| Ok(Some("prior")),
                    |(), _| Ok(()),
                    || Ok("click sent"),
                    |(), _, _| Ok(()),
                )
            },
            |(), _, _| Ok(()),
        );
        assert_eq!(sent.unwrap(), "click sent");
    }

    #[test]
    fn only_the_outermost_transaction_locks_and_its_drop_releases_it() {
        let outer = hold_transaction().unwrap();
        assert!(outer.guard.is_some());
        // This thread already holds the transaction, so the nested hold never
        // waits on another thread. The action bounds it anyway: a hold that
        // waited for its own lock fails here instead of hanging the suite.
        let _bound = bind(Action::new(Duration::from_millis(200)));
        drop(hold_transaction().unwrap());
        assert!(
            outer.guard.is_some(),
            "a nested hold released the outer transaction"
        );
        let (entered, entered_rx) = std::sync::mpsc::channel();
        let other = std::thread::spawn(move || {
            let held = hold_transaction();
            entered.send(held.is_ok()).unwrap();
        });
        assert!(
            entered_rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "a second thread entered the transaction its holder still holds"
        );
        drop(outer);
        assert!(entered_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        other.join().unwrap();
    }

    #[test]
    fn settle_returns_the_first_of_two_agreeing_reads() {
        let mut reads = 0;
        let settling = settled(
            |_| {
                reads += 1;
                Ok::<_, &str>(reads.min(2))
            },
            |read| *read,
            || "unsettled",
        );
        assert_eq!(settling, Ok(2));
    }

    #[test]
    fn kwin_restore_skips_the_target_and_a_popups_verified_owner() {
        assert_eq!(kwin_restore_target(10, Some(10), None), None);
        assert_eq!(kwin_restore_target(10, Some(20), None), Some(20));
        assert_eq!(kwin_restore_target(10, Some(20), Some(20)), None);
        assert_eq!(kwin_restore_target(10, Some(30), Some(20)), Some(30));
        assert_eq!(kwin_restore_target(10, None, Some(20)), None);
    }
}
