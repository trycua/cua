// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Live MCP surface: the `computer` tool for one authorized process, either
//! locked by the host with `cua-driver mcp --pid` or selected with `apps` or
//! `browser` on the desktop surface. All desktop operations go through
//! the native Rust SDK and its tool checks. `models/live_session.tla` checks
//! the session states and the checks before each input, and
//! `models/live_select.tla` the app switch, stop and cancellation.

mod apps;
mod browser;
mod camera;
mod context;
mod journal;
mod lookup;
mod os;
mod preview;
mod program;
mod source;
mod target;
mod transport;

use cua_driver_core::ipc::lanes::{self, Surface};
pub(crate) use transport::to_stdio;

use anyhow::{bail, ensure, Context, Result};
use camera::{Camera, FrameCheck};
use cua_driver_contract::ActionEffect;
use cua_driver_core::{
    desktop_state::{Dispatch, FocusCleanupError},
    preemption,
};
use cua_driver_sdk::{CuaDriver, ImageContent, ToolResult};
use journal::Journal;
use program::{Turn, View};
use serde_json::{json, Value};
use std::{collections::BTreeMap, future::Future, sync::Arc, time::Duration};
use tokio::time::Instant;

pub use lanes::LiveGrant as Grant;

#[derive(Clone)]
struct Driver {
    sdk: Arc<CuaDriver>,
    target: Arc<target::Target>,
    foreground: bool,
    allow_focus: bool,
    image: cua_driver_core::image_defaults::ImageDefaults,
    /// The desktop connection's transport session. Its calls carry it, as
    /// legacy calls on the connection do, so a recording started there
    /// records them. A host-locked session has no other caller.
    transport: Option<Arc<str>>,
    /// Suffix of this connection's `live-*` session labels. The cursor badge
    /// shows the label, so it is short and is not the transport session.
    scope: Arc<str>,
}

fn new_scope() -> Arc<str> {
    let id = uuid::Uuid::new_v4().simple().to_string();
    id[..8].into()
}

impl Driver {
    fn new(sdk: Arc<CuaDriver>, target: target::Target, grant: Grant) -> Self {
        Self {
            sdk,
            target: Arc::new(target),
            foreground: grant.foreground,
            allow_focus: grant.foreground || grant.allow_foreground,
            image: grant.image.with_saved(),
            transport: None,
            scope: new_scope(),
        }
    }
}

type Windows = BTreeMap<u64, Value>;

/// Labels are shared by every connection on the daemon, and a label belongs
/// to the connection that used it first. Give each connection its own.
/// Browser calls name the transport session, which is already unique.
fn scope_label(args: &mut Value, scope: &str, transport: &str) {
    if let Some(Value::String(label)) = args.get_mut("session") {
        if label != transport {
            *label = format!("{label}-{scope}");
        }
    }
}

/// The actor and the control lookup keep separate snapshots but are one agent:
/// a double Escape stops both, and one read after it clears both. The preview
/// is the viewer's, so its reads answer nothing on the agent's behalf.
fn is_agent_call(args: &Value) -> bool {
    args["session"] != "live-preview"
}

/// An SDK call outside any target, such as listing apps.
async fn invoke(driver: &Driver, name: &str, mut args: Value) -> Result<ToolResult> {
    // SDK futures contain the platform dispatch tree. Keep it out of the
    // enclosing turn, watch and select futures on the daemon worker stack.
    // The actor still owns the call and drops it synchronously on Stop.
    let agent = is_agent_call(&args);
    let call = async {
        Ok(match &driver.transport {
            Some(transport) => {
                scope_label(&mut args, &driver.scope, transport);
                crate::proxy::stamp_direct_session_identity(&mut args, transport);
                Box::pin(driver.sdk.call_tool_from_trusted_adapter(name, args)).await?
            }
            None => Box::pin(driver.sdk.call_tool(name.into(), args.to_string())).await?,
        })
    };
    scoped(driver, agent, call).await
}

/// Run a call in the connection's delivery mode and, for human preemption, as
/// the connection's one agent.
async fn scoped<F: Future>(driver: &Driver, agent: bool, call: F) -> F::Output {
    use cua_driver_core::desktop_state::DesktopMode;
    let mode = if driver.foreground {
        DesktopMode::Foreground
    } else {
        DesktopMode::Background
    };
    let mut dispatch = Dispatch::current();
    if agent && preemption::armed().is_some() {
        dispatch = dispatch.with_preemption_caller(driver.scope.clone());
    }
    dispatch.scope(async { mode.scope(call).await }).await
}

async fn call(driver: &Driver, name: &str, args: Value) -> Result<ToolResult> {
    driver.target.verify()?;
    let result = invoke(driver, name, args).await;
    // On loss of identity, discard the result. A dispatched operation has
    // an unknown receipt and must never be automatically replayed.
    driver.target.verify()?;
    result
}

/// Trusted internal `browser_cdp` read for packed `browser`'s pinned read-only
/// `view.js` snapshot. All caller-supplied steps must use [`call`].
async fn call_browser_view(driver: &Driver, mut args: Value) -> Result<ToolResult> {
    driver.target.verify()?;
    let view = async {
        let transport = driver
            .transport
            .as_deref()
            .context("internal browser view requires a desktop transport session")?;
        scope_label(&mut args, &driver.scope, transport);
        crate::proxy::stamp_direct_session_identity(&mut args, transport);
        Box::pin(driver.sdk.call_browser_view_from_trusted_adapter(args))
            .await
            .map_err(anyhow::Error::from)
    };
    let result = scoped(driver, true, view).await;
    driver.target.verify()?;
    result
}

fn structured(reply: &ToolResult) -> Result<Value> {
    Ok(serde_json::from_str(
        reply
            .structured_json
            .as_deref()
            .context("missing driver data")?,
    )?)
}

fn modal_blocks(window: u64, data: &Value) -> bool {
    (data["window_enabled"] == false
        && data["owned_windows"]
            .as_array()
            .is_some_and(|w| !w.is_empty()))
        || data["dialogs"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|d| d["modal"] == true && d["transient_for"] == window)
}

fn check_surface(window: u64, data: &Value, foreground: bool) -> Result<()> {
    // Never issue an actionable view of a parent blocked by a modal.
    ensure!(
        !modal_blocks(window, data),
        "a modal dialog blocks this window"
    );
    // A screen crop can show the app's popups, but also unrelated pixels
    // over the window. Only the host can authorize that for a session.
    ensure!(
        foreground || data["screenshot_composited"] != true,
        "a window-only capture is unavailable"
    );
    Ok(())
}

fn empty_tree_timeout(data: &Value) -> bool {
    data["truncated"] == true
        && data["truncation_reason"] == "timeout"
        && data["element_count"] == 0
}

// A cold provider can still be starting when the ordinary walk expires.
// On the single read-only retry, use the platform's cold budget
// (`os::COLD_TREE_RETRY_MS`). Never override a saved budget.
fn retry_walk_timeout(data: &Value, saved: Option<usize>, cold: Option<u64>) -> Option<u64> {
    cold.filter(|_| {
        saved.is_none()
            && data["timeout_ms"] == cua_driver_core::tool_schema::TIMEOUT_MS_DEFAULT
            && empty_tree_timeout(data)
    })
}

// A cold provider can time out before returning even its first control.
// Spend the existing reconciliation attempt on that gap or a failed frame,
// never on a partial list, a valid empty tree or an ambiguous image.
fn transient_gap(images: &[ImageContent], data: &Value) -> bool {
    match images {
        [] => data["screenshot_error"].is_string(),
        [image] if image.data_base64.len() <= MAX_FRAME_BYTES => empty_tree_timeout(data),
        _ => false,
    }
}

const MAX_FRAME_BYTES: usize = 3 * 1024 * 1024;

fn window_image(
    window: u64,
    images: &[ImageContent],
    data: &Value,
    foreground: bool,
) -> Result<Value> {
    check_surface(window, data, foreground)?;
    let [frame] = images else {
        bail!("no unique frame")
    };
    ensure!(
        frame.data_base64.len() <= MAX_FRAME_BYTES,
        "oversized frame"
    );
    Ok(json!({"type":"image","mimeType":frame.mime_type,"data":frame.data_base64}))
}

fn text(s: impl AsRef<str>) -> Value {
    json!({"type":"text","text":s.as_ref()})
}

/// One explicit session state. A view and the watch on its window exist
/// together, and only while Ready. A turn holds both while Executing and
/// consumes the view, whatever it asks for. Stopped has no usable target:
/// final with `--pid`, until `apps` selects one on the desktop surface.
enum State {
    Idle,
    Ready(Box<(View, Camera)>),
    Executing,
    Stopped,
}

struct Live {
    preview: preview::Publisher,
    driver: Driver,
    // The authorized windows when the last turn ended.
    windows: Windows,
    // Never reset, so no view outlives a switch of app.
    views: u64,
    state: State,
    browser: browser::Session,
    // The host locked the target with --pid. Otherwise apps selects it.
    scoped: bool,
    #[cfg(feature = "experimental-realtime")]
    push: bool,
}

impl Drop for Live {
    fn drop(&mut self) {
        preemption::forget_caller(&self.driver.scope);
    }
}

// macOS can attribute the capture indicator and passive autocomplete
// popups to the app. Only skip positively classified auxiliary surfaces.
fn auxiliary_window(w: &Value) -> bool {
    !cua_driver_contract::WindowKind::from_tag(w["kind"].as_str()).is_target()
}

fn authorized_windows(data: &Value, pid: u32) -> Result<(Windows, Option<u64>)> {
    let mut windows = Windows::new();
    let mut stack = BTreeMap::new();
    for w in apps::usable(data)?.remove(&pid).unwrap_or_default() {
        let id = w["window_id"].as_u64().unwrap_or(0);
        let title = w["title"].as_str().unwrap_or_default();
        windows.insert(id, json!({"title":title,"bounds":w["bounds"]}));
        if let Some(rank) = w["z_index"].as_i64() {
            stack.insert(rank, id);
        }
    }
    ensure!(!windows.is_empty(), "authorized app has no visible windows");
    // Only offer the frontmost app window on the initial observation, and
    // only with a complete, unambiguous stack. A change of stacking during
    // a program must never retarget input or look like a new dialog.
    let front = if stack.len() == windows.len() {
        stack.last_key_value().map(|(_, id)| *id)
    } else {
        None
    };
    Ok((windows, front))
}

// Titles are presentation metadata. Only the selected window supplies
// coordinates, but any newly visible or missing ID can indicate a dialog.
fn stable(previous: &Windows, now: &Windows, target: u64) -> bool {
    previous.keys().eq(now.keys())
        && matches!((previous.get(&target), now.get(&target)),
            (Some(a), Some(b)) if a["bounds"] == b["bounds"])
}

fn select(previous: &Windows, now: &Windows, current: Option<u64>) -> Option<u64> {
    if now.len() == 1 {
        return now.keys().next().copied();
    }
    let mut opened = now.keys().filter(|id| !previous.contains_key(id));
    match (opened.next(), opened.next()) {
        (Some(id), None) => Some(*id),
        (None, None) => current.filter(|id| now.contains_key(id)),
        _ => None,
    }
}

fn list_windows(previous: &Windows, now: &Windows, needs_choice: bool, log: &mut Journal) {
    if !needs_choice && previous == now {
        return;
    }
    let mut listed = now.clone();
    for w in listed.values_mut() {
        let title = w["title"].as_str().unwrap_or_default();
        w["title"] = json!(title.chars().take(160).collect::<String>());
    }
    log.push(format!("Windows: {}", json!(listed)));
}

fn can_recover(error: &anyhow::Error, log: &Journal) -> bool {
    log.completed_input()
        && matches!(
            error.downcast_ref::<FocusCleanupError>(),
            Some(FocusCleanupError::Restore(_))
        )
}

// A native tooltip window: the authorized parent's own tree names it with
// the platform's tooltip role, at exactly the popup's bounds.
fn tooltip(data: &Value, role: &str, pid: u32, parent: u64, bounds: &Value) -> bool {
    data["pid"] == pid
        && data["window_id"] == parent
        && data["degraded"] != true
        && data["elements"].as_array().is_some_and(|elements| {
            elements.iter().any(|element| {
                element["role"] == role
                    && [("x", "x"), ("y", "y"), ("w", "width"), ("h", "height")]
                        .iter()
                        .all(|(key, dim)| {
                            let value = element["frame"][key].as_f64();
                            value.is_some() && value == bounds[dim].as_f64()
                        })
            })
        })
}

const STARTUP_SETTLE_MS: [u64; 4] = [20, 40, 80, 160];

#[cfg(test)]
async fn startup_windows(
    previous: &Windows,
    mut discover: impl AsyncFnMut() -> Result<Windows>,
) -> Result<Windows> {
    let mut active = discover().await?;
    for delay in STARTUP_SETTLE_MS {
        if active.keys().all(|id| previous.contains_key(id)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(delay)).await;
        active = discover().await?;
    }
    Ok(active)
}

// A direct action receipt reports dispatch through effect, whereas
// run_steps reports ok. Neither means the app achieved the desired result.
fn dispatched(direct: bool, data: &Value) -> bool {
    if direct {
        matches!(data["effect"].as_str(), Some("confirmed" | "unverifiable"))
    } else {
        data["ok"] == true
    }
}

// SDK recovery advice can refer to arguments the live actor cannot send.
// Translate only typed failures, never provider text or app content.
fn failure_hint(code: Option<&str>, step: &Value) -> Option<&'static str> {
    if step["reason"] == "earlier_call_failed" {
        Some("An earlier call may have taken effect. Check the target in the new view before another action.")
    } else if code == Some("background_unavailable") || step["code"] == "background_unavailable" {
        if step["tool"] == "click" {
            Some("background_unavailable. Use set directly on a field or combo box. Only the host can grant foreground input.")
        } else {
            Some("background_unavailable. Only the host can grant foreground input.")
        }
    } else if step["tool"] == "drag"
        && (code == Some("target_occluded") || step["code"] == "target_occluded")
    {
        Some("target_occluded. Choose an exposed path between the same controls. For a vertical drag, try another x within both rows.")
    } else if code == Some("set_value_unavailable") || step["code"] == "set_value_unavailable" {
        Some("No accessibility write route. Inspect the field first. For Chromium/Electron, type into the field or use an approved browser attachment.")
    } else {
        None
    }
}

fn failure_receipt(code: Option<&str>, step: &Value, fallback: &str) -> String {
    if let Some(hint) = failure_hint(code, step) {
        return hint.to_owned();
    }
    let details = ["phase", "code", "reason", "type_select"]
        .iter()
        .filter_map(|key| step[*key].as_str())
        .chain(code.filter(|code| step["code"] != *code))
        .collect::<Vec<_>>()
        .join(", ");
    let message = step["message"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback);
    let error = if details.is_empty() {
        message.to_owned()
    } else {
        format!("{details}: {message}")
    };
    error.chars().take(1100).collect()
}

fn needs_edit_review(data: &Value, effect: Option<ActionEffect>) -> bool {
    use cua_driver_contract::ActionCommit;
    let step = &data["steps"][0];
    step["tool"] == "set_value"
        && (effect == Some(ActionEffect::SuspectedNoop)
            || matches!(
                step["committed"].as_str().and_then(ActionCommit::from_wire),
                Some(ActionCommit::Unproven | ActionCommit::NotCommitted)
            ))
}

fn click_after_edit(action: &program::Action, next: Option<&program::Action>) -> bool {
    use program::Action;
    matches!(action, Action::Set(_) | Action::Type(_) | Action::Insert(_))
        && matches!(next, Some(Action::Click(_) | Action::DoubleClick(_)))
}

// A plan's original pixels can only be verified before its first input.
// A leading expectation is read-only. Later points still need a fresh
// authorized frame (including cross-process modal checks). A long edit
// also needs a baseline so a previous click cannot confirm the edit.
fn frame_check(actions: &[program::Action], i: usize) -> Option<FrameCheck> {
    use program::Action;
    let action = &actions[i];
    if !matches!(action, Action::Expect(_))
        && actions[..i].iter().all(|a| matches!(a, Action::Expect(_)))
        && actions.iter().any(Action::uses_pixels)
    {
        // Check every planned point, even if the plan starts with a scroll.
        // A plan that also types or uses rows needs the full frame.
        let points = actions
            .iter()
            .map(Action::check_points)
            .collect::<Option<Vec<_>>>();
        Some(points.map_or(FrameCheck::Anchor, |p| FrameCheck::Points(p.concat())))
    } else if action.uses_pixels() || action.is_text_block() {
        Some(FrameCheck::Surface)
    } else {
        None
    }
}

// Where the native move returns before the app has seen it (`os::hover_dwell`),
// give the app its hover interval before the next step or read. An explicit
// final wait already controls when to observe.
fn needs_hover_dwell(turn: &Turn, i: usize, foreground: bool) -> bool {
    foreground
        && matches!(turn.actions[i], program::Action::Hover(_))
        && (i + 1 < turn.actions.len() || (turn.wait_for.is_none() && turn.wait_ms == 0))
}

impl Live {
    // Keep menu routes that may activate a window out of a background
    // session, even if the model constructs the action by hand.
    fn menus(&self) -> bool {
        os::menus(self.driver.foreground)
    }

    fn ready(&self) -> Option<(&View, &Camera)> {
        match &self.state {
            State::Ready(ready) => Some((&ready.0, &ready.1)),
            _ => None,
        }
    }

    async fn windows(&self, log: &mut Journal) -> Result<Windows> {
        Ok(self.discover(log).await?.0)
    }

    async fn startup_windows(&self, log: &mut Journal) -> Result<Windows> {
        let mut active = self.windows(log).await?;
        for delay in STARTUP_SETTLE_MS {
            if active.keys().all(|id| self.windows.contains_key(id)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(delay)).await;
            active = self.windows(log).await?;
        }
        Ok(active)
    }

    async fn compile(&self, view: &View, turn: &Turn) -> Result<Vec<Value>> {
        let desktop = if self.driver.foreground
            && turn
                .actions
                .iter()
                .any(|a| matches!(a, program::Action::Hover(_)))
        {
            let screen = call(
                &self.driver,
                "get_desktop_state",
                json!({"metadata_only":"display"}),
            )
            .await?;
            ensure!(!screen.is_error, "desktop geometry unavailable");
            Some(
                serde_json::from_value(structured(&screen)?)
                    .context("foreground hover needs desktop geometry")?,
            )
        } else {
            None
        };
        view.compile(turn, self.menus(), desktop.as_ref())
    }

    async fn discover(&self, log: &mut Journal) -> Result<(Windows, Option<u64>)> {
        let pid = self.driver.target.pid;
        self.driver.target.verify()?;
        let data = self.driver.windows_of(pid).await?;
        self.driver.target.verify()?;
        let (windows, front) = authorized_windows(&data, pid)?;
        if !self.windows.is_empty() && self.windows != windows {
            log.windows_changed();
        }
        Ok((windows, front))
    }

    async fn check_row(&self, view: &View, index: u32) -> Result<()> {
        let result = call(
            &self.driver,
            "get_window_state",
            json!({
                "pid":view.pid, "window_id":view.window, "session":"live-lookup",
                "include_screenshot":false, "tree_format":"elements",
                "max_elements":cua_driver_core::window_state_view::DEFAULT_MAX_ELEMENTS
            }),
        )
        .await?;
        ensure!(!result.is_error, "could not verify control [{index}]");
        view.check_row(index, &structured(&result)?)
    }

    async fn hover_preview(
        &self,
        role: &str,
        parent: u64,
        popup: u64,
        now: &Windows,
    ) -> Result<Option<Value>> {
        if self.windows.contains_key(&popup)
            || now.len() != self.windows.len() + 1
            || !self.windows.keys().all(|id| now.contains_key(id))
            || self.windows[&parent]["bounds"] != now[&parent]["bounds"]
        {
            return Ok(None);
        }
        let pid = self.driver.target.pid;
        let tree = call(
            &self.driver,
            "get_window_state",
            json!({
                "pid":pid, "window_id":parent, "session":"live-lookup",
                "include_screenshot":false, "tree_format":"elements"
            }),
        )
        .await?;
        let bounds = &now[&popup]["bounds"];
        if tree.is_error || !tooltip(&structured(&tree)?, role, pid, parent, bounds) {
            return Ok(None);
        }
        self.read_only_image(popup, bounds, false).await
    }

    async fn read_only_image(
        &self,
        window: u64,
        bounds: &Value,
        foreground: bool,
    ) -> Result<Option<Value>> {
        let pid = self.driver.target.pid;
        let image = call(&self.driver, "get_window_state", json!({
            "pid":pid, "window_id":window, "session":"live-preview", "display_only":true,
            "include_accessibility_tree":false, "include_screenshot":true,"max_image_dimension":1024
        })).await?;
        let data = structured(&image)?;
        if image.is_error
            || data["display_only"] != true
            || data["pid"] != pid
            || data["window_id"] != window
            || !bounds.is_object()
            || data["window_bounds"] != *bounds
            || data["screenshot_frame_valid"] != true
        {
            return Ok(None);
        }
        window_image(window, &image.images, &data, foreground).map(Some)
    }

    async fn dispatch(&self, window: u64, session: &str, step: Value) -> Result<ToolResult> {
        let mut args = json!({
            "pid":self.driver.target.pid,
            "window_id":window,
            "session":session,
            "delivery_mode":if self.driver.foreground {"foreground"} else {"background"}
        });
        let tool = if let Some(menu) = step.get("invoke_menu") {
            // invoke_menu is a direct SDK action, outside run_steps.
            args["path"] = menu["path"].clone();
            "invoke_menu"
        } else {
            // Keep each action on the standard executor. Between actions
            // the camera must revalidate the consumed view.
            args["steps"] = Value::Array(vec![step]);
            "run_steps"
        };
        call(&self.driver, tool, args).await
    }

    async fn stop(&mut self) {
        self.browser = browser::Session::default();
        self.clear_native().await;
    }

    async fn clear_native(&mut self) {
        if let State::Ready(ready) = std::mem::replace(&mut self.state, State::Stopped) {
            ready.1.close().await;
        }
        self.windows.clear();
        // A Stop that interrupted a turn dropped its watch without waiting.
        self.preview.latest.send_replace(None);
        self.preview.state.send_replace(None);
    }

    /// Point `computer` at another process. Nothing of the old app's view,
    /// watch or preview survives, and delivery never changes.
    async fn bind(&mut self, pid: u32) -> Result<()> {
        ensure!(!self.scoped, "this session is locked to its --pid process");
        let target = Arc::new(target::Target::select(pid)?);
        self.clear_native().await;
        self.driver.target = target;
        self.browser.app_selected(pid);
        self.state = State::Idle;
        Ok(())
    }

    async fn turn(&mut self, turn: Turn, log: &mut Journal) {
        let stopped = matches!(self.state, State::Stopped);
        // Only the desktop surface outlives a Stop, so only it accepts another.
        if turn.stop && !(stopped && self.scoped) {
            self.stop().await;
            return log.push("Stopped. No actions sent. Previews discarded.");
        }
        if stopped {
            return log.fail(if self.scoped {
                "session ended"
            } else {
                "No app selected. Use apps to select an app."
            });
        }
        let (view, mut camera) = match std::mem::replace(&mut self.state, State::Executing) {
            State::Ready(ready) => (Some(ready.0), Some(ready.1)),
            _ => (None, None),
        };
        let result = self.run_turn(turn, view, &mut camera, log).await;
        close(&mut camera).await;
        self.state = match result {
            Ok(Some((view, camera))) => State::Ready(Box::new((view, camera))),
            Ok(None) => State::Idle,
            Err(error)
                if matches!(self.state, State::Stopped) || self.driver.target.verify().is_err() =>
            {
                self.stop().await;
                return log.fail(if self.scoped {
                    error.to_string()
                } else {
                    format!("{error}. Use apps to select an app.")
                });
            }
            Err(error) => {
                log.fail(format!(
                    "{error}. Observe again before deciding whether to retry."
                ));
                State::Idle
            }
        };
    }

    /// One turn: an optional plan on the consumed view, an optional wait,
    /// and a new view of the selected window. The watch stays open only
    /// for the window of the returned view.
    async fn run_turn(
        &mut self,
        turn: Turn,
        view: Option<View>,
        camera: &mut Option<Camera>,
        log: &mut Journal,
    ) -> Result<Option<(View, Camera)>> {
        turn.validate_observation()?;
        let capture = turn.capture(self.driver.image)?;
        let (mut now, front) = match self.discover(log).await {
            Ok(windows) => windows,
            Err(err) => {
                self.state = State::Stopped;
                return Err(err);
            }
        };
        let current = view.as_ref().map(|v| v.window);
        let mut recovery = false;
        let selected = if turn.actions.is_empty() {
            if let Some(id) = turn.window {
                ensure!(now.contains_key(&id), "window outside authorized app");
            }
            if self.windows.is_empty() && turn.window.is_none() && now.len() > 1 && front.is_some()
            {
                log.push("Showing the frontmost window of this app.");
                front
            } else {
                turn.window
            }
        } else {
            let view = view.context("observe with {} before acting")?;
            match self.compile(&view, &turn).await {
                // A bad program consumes the view but doesn't end observation.
                // Never honor a window selector smuggled into an action turn.
                Err(err) => log.fail(err.to_string()),
                Ok(_) if !now.keys().eq(self.windows.keys()) => {
                    let opened = now
                        .keys()
                        .filter(|id| !self.windows.contains_key(id))
                        .count();
                    let closed = self
                        .windows
                        .keys()
                        .filter(|id| !now.contains_key(id))
                        .count();
                    log.fail(format!(
                        "Windows changed before input ({opened} opened, {closed} closed)."
                    ));
                }
                Ok(_) if !stable(&self.windows, &now, view.window) => {
                    log.fail("Target window bounds changed before input.");
                }
                Ok(steps) => match camera.as_mut().filter(|c| !c.ended()) {
                    None => log.fail("View expired before input."),
                    Some(camera) => {
                        match cua_driver_core::desktop_state::request(
                            self.run_plan(&view, camera, &turn, steps, log),
                        )
                        .await
                        {
                            Ok(plan) => plan?,
                            Err(error) if can_recover(&error, log) => {
                                log.fail(error.to_string());
                                recovery = true;
                            }
                            Err(error) => return Err(error),
                        }
                        now = self.windows(log).await?;
                    }
                },
            }
            None
        };
        let mut next = selected.or_else(|| select(&self.windows, &now, current));
        let ms = match (turn.wait_for, turn.wait_ms) {
            (Some(_), 0) => 1500,
            (_, n) => n,
        };
        // A final hover can raise a native tooltip window.
        let tooltip_role = os::TOOLTIP_ROLE.filter(|_| {
            self.driver.foreground
                && !log.failed
                && matches!(turn.actions.last(), Some(program::Action::Hover(_)))
        });
        if !log.failed
            && ms != 0
            && next == current
            && current.is_some_and(|id| stable(&self.windows, &now, id))
        {
            let end = Instant::now() + Duration::from_millis(ms);
            let until = turn.wait_for.unwrap_or(if tooltip_role.is_some() {
                program::WaitFor::Window
            } else {
                program::WaitFor::Change
            });
            now = self.wait(camera.as_mut(), until, end, log).await?;
            next = select(&self.windows, &now, current);
        }
        if let (Some(role), Some(parent), Some(popup)) = (tooltip_role, current, next) {
            if let Some(image) = self.hover_preview(role, parent, popup, &now).await? {
                log.push("Native tooltip (read only). Use the following window view for input.");
                log.content.push(capture.encode(image).await?);
                next = current;
            }
        }
        if let Some(camera) = camera {
            camera.report(log, turn.replay.then_some(capture)).await?;
        }
        if recovery {
            // No actor snapshot, lease renewal or new input authority after
            // a failed restore. The outer turn closes the consumed watch.
            list_windows(&self.windows, &now, next.is_none(), log);
            if let Some(id) = next {
                let image = self
                    .read_only_image(id, &now[&id]["bounds"], self.driver.foreground)
                    .await?
                    .context("recovery image unavailable")?;
                ensure!(
                    stable(&now, &self.windows(log).await?, id),
                    "window changed during recovery"
                );
                log.push(format!(
                    "Window {id} (read only). Use {{}} if further input is needed."
                ));
                log.content.push(capture.encode(image).await?);
            } else {
                log.push("Choose a listed window with {\"window\":ID} before acting.");
            }
            return Ok(None);
        }
        let previous = std::mem::replace(&mut self.windows, now);
        // Retry only a cold start, never an unsupported surface. Keep the old
        // sampled camera through all input and verification on its view.
        let retry = camera
            .as_ref()
            .filter(|c| c.media.retry_ready())
            .map(|c| c.window);
        if let Some(old) = camera.take_if(|c| {
            Some(c.window) != next || c.ended() || retry.is_some() || c.settings != capture
        }) {
            old.close().await;
        }
        // AX and capture can straddle a dialog appearing. Reconcile once
        // before issuing a new view, never replay the preceding actions.
        let mut observation = None;
        let mut walk_timeout = None;
        // A native stream this turn started. Restarting it would move the
        // windows again, so it survives one unstable observation.
        let mut started = false;
        for attempt in 0..2 {
            let Some(id) = next else { break };
            if camera.is_none() {
                let opened = Camera::open(
                    &self.driver,
                    id,
                    self.preview.clone(),
                    retry == Some(id),
                    capture,
                )
                .await?;
                started = opened.media == source::Media::Running;
                *camera = Some(opened);
                if started {
                    // Stream startup can be much slower than a snapshot.
                    // Re-establish the observation baseline while the stream
                    // is active. Input still requires a later, separate call.
                    let active = self.startup_windows(log).await?;
                    next = select(&self.windows, &active, Some(id));
                    self.windows = active;
                    if next != Some(id) {
                        close(camera).await;
                        continue;
                    }
                }
            }
            let mut args = turn.observation(self.driver.target.pid, id);
            capture.apply(&mut args);
            if let Some(ms) = walk_timeout {
                args["timeout_ms"] = json!(ms);
            }
            let result = call(&self.driver, "get_window_state", args).await?;
            let after = if started {
                self.startup_windows(log).await?
            } else {
                self.windows(log).await?
            };
            if stable(&self.windows, &after, id) {
                self.windows = after;
                ensure!(!result.is_error, "observation failed: {}", result.text);
                ensure!(
                    !camera.as_ref().is_some_and(Camera::ended),
                    "window stream ended during capture"
                );
                let data = structured(&result)?;
                if attempt == 0 && transient_gap(&result.images, &data) {
                    // Only repeat the read. The next attempt still verifies the
                    // process, window set, target bounds and stream lifetime.
                    check_surface(id, &data, self.driver.foreground)?;
                    if result.images.is_empty() {
                        if let Some(camera) = camera.as_mut() {
                            camera.first_frame().await;
                        }
                    }
                    walk_timeout = retry_walk_timeout(
                        &data,
                        cua_driver_core::walk_defaults::active().timeout_ms,
                        os::COLD_TREE_RETRY_MS,
                    );
                    continue;
                }
                observation = Some((id, result, data));
                break;
            }
            next = select(&self.windows, &after, Some(id));
            self.windows = after;
            if next != Some(id) || !started {
                close(camera).await;
            }
        }
        list_windows(
            &previous,
            &self.windows,
            observation.is_none() || current.is_none(),
            log,
        );
        let Some((id, result, data)) = observation else {
            if next.is_some() {
                log.fail("Windows are still changing. Observe again before continuing.");
            } else {
                log.push("Choose one listed window with {\"window\":ID} before acting.");
            }
            return Ok(None);
        };
        let mut camera = camera.take().context("window watch closed")?;
        match self
            .observe(id, result, data, &mut camera, turn.image_only, log)
            .await
        {
            Ok(view) => Ok(Some((view, camera))),
            Err(error) => {
                camera.close().await;
                Err(error)
            }
        }
    }

    async fn wait(
        &self,
        camera: Option<&mut Camera>,
        until: program::WaitFor,
        end: Instant,
        log: &mut Journal,
    ) -> Result<Windows> {
        let Some(camera) = camera else {
            return self.windows(log).await;
        };
        // Subscribe before the authoritative window read. A modal can
        // open without repainting its parent.
        let desktop = cua_driver_core::desktop_state::desktop();
        let mut seen = desktop.snapshot();
        loop {
            let now = self.windows(log).await?;
            if !stable(&self.windows, &now, camera.window)
                || camera.ended()
                || Instant::now() >= end
            {
                return Ok(now);
            }
            let ready = tokio::select! {
                _ = desktop.structure_changed(&mut seen, Duration::from_millis(120)) => false,
                _ = tokio::time::sleep_until(end) => true,
                _ = async {
                    match until {
                        program::WaitFor::Change => {
                            camera.wait_for_change(end.saturating_duration_since(Instant::now())).await;
                        }
                        program::WaitFor::Window => camera.wait_for_end().await,
                    }
                } => true,
            };
            if ready {
                return self.windows(log).await;
            }
        }
    }

    async fn run_plan(
        &self,
        view: &View,
        camera: &mut Camera,
        turn: &Turn,
        steps: Vec<Value>,
        log: &mut Journal,
    ) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        #[cfg(target_os = "windows")]
        let mut click_anchors = Vec::new();
        let actions = &turn.actions;
        for (i, mut step) in steps.into_iter().enumerate() {
            let action = &actions[i];
            let n = i + 1;
            let check = frame_check(actions, i);
            #[cfg(feature = "experimental-realtime")]
            let check = if self.push {
                Some(match check {
                    Some(FrameCheck::Points(points)) if points.is_empty() => {
                        FrameCheck::Points(points)
                    }
                    Some(FrameCheck::Anchor | FrameCheck::Points(_)) => FrameCheck::WaitForAnchor,
                    _ => FrameCheck::Surface,
                })
            } else {
                check
            };
            // Every check of models/live_session.tla before this input.
            let refusal = 'checks: {
                if let Some(index) = action.row().filter(|_| i > 0) {
                    if let Err(reason) = self.check_row(view, index).await {
                        break 'checks Some(reason.to_string());
                    }
                }
                if let Some(check) = &check {
                    if let Err(reason) = camera.verify_pixels(check).await {
                        break 'checks Some(reason.to_string());
                    }
                    #[cfg(target_os = "windows")]
                    if check.is_anchor() {
                        match view.click_anchors(actions) {
                            Ok(anchors) => click_anchors = anchors,
                            Err(reason) => break 'checks Some(reason.to_string()),
                        }
                    }
                }
                if (i > 0 || check.is_some())
                    && !stable(&self.windows, &self.windows(log).await?, view.window)
                {
                    Some("window changed".to_owned())
                } else if Instant::now() >= deadline {
                    Some("10-second plan deadline reached".to_owned())
                } else if camera.ended() {
                    Some("window stream ended".to_owned())
                } else {
                    // A capture after this view could not see the window.
                    camera.fault()
                }
            };
            if let Some(reason) = refusal {
                log.fail(format!("Stopped before action {n}: {reason}."));
                break;
            }
            let started = Instant::now();
            log.begin(action);
            if os::HOVER_ACTIVATES
                && self.driver.foreground
                && matches!(action, program::Action::Hover(_))
                && !self.activate(view, camera, n, deadline, log).await?
            {
                break;
            }
            if let Some(miss) =
                lookup::resolve(&self.driver, view, action, &mut step, deadline).await?
            {
                log.push(format!("{n}. {} error: {miss}", action.name()));
                log.receipt(false);
                break;
            }
            if matches!(action, program::Action::Expect(_)) {
                log.action(action, None, &Value::Null);
                log.receipt(true);
                continue;
            }
            let dispatch = self.dispatch(view.window, action.session(), step);
            #[cfg(target_os = "windows")]
            let dispatch = platform_windows::input::mouse::ClickAnchor::scope(
                click_anchors.get(i).copied().flatten(),
                dispatch,
            );
            let (reply, step_result) = cua_driver_core::window_observation::with_observer(
                cua_driver_core::batch_tools::with_step_result(dispatch),
            )
            .await;
            let reply = reply?;
            let data = if reply.is_error {
                structured(&reply).unwrap_or_default()
            } else {
                structured(&reply)?
            };
            let direct = matches!(action, program::Action::Menu(_));
            let outcome = reply.action.as_ref().or(step_result.as_ref());
            let effect = outcome.map(|r| r.effect);
            let ok = !reply.is_error
                && dispatched(direct, &data)
                && !matches!(effect, Some(ActionEffect::Refused | ActionEffect::Partial));
            let step = &data["steps"][0];
            if ok {
                log.action(action, outcome, step);
            } else {
                let status = match effect {
                    Some(ActionEffect::Refused) => "refused",
                    Some(ActionEffect::Partial) => "partial",
                    _ => "error",
                };
                let receipt = failure_receipt(reply.error_code.as_deref(), step, &reply.text);
                log.push(format!("{n}. {} {status}: {receipt}", action.name()));
            }
            log.receipt(ok);
            if !ok {
                break;
            }
            if needs_hover_dwell(turn, i, self.driver.foreground) {
                if let Some(dwell) = os::hover_dwell() {
                    tokio::time::sleep_until((Instant::now() + dwell).min(deadline)).await;
                }
            }
            if n < actions.len() && needs_edit_review(&data, effect) {
                log.fail(format!("Stopped after action {n}. Check the edited value. For Chromium/Electron, use type or an approved browser attachment."));
                break;
            }
            if action.is_text_block() {
                // An app may still be processing queued keys after
                // type_text returns. Do not blindly advance past that edit.
                let until = (Instant::now() + Duration::from_millis(1500)).min(deadline);
                if !camera.response_since(started, until).await {
                    let pending = format!(
                        "Action {n}: text sent without a visual response. Outcome uncertain."
                    );
                    if n < actions.len() {
                        log.fail(pending);
                        break;
                    }
                    log.push(pending);
                }
            }
            // A delayed prompt can block a submit without invalidating the
            // edit receipt. Count time already spent on the edit, and run
            // all normal preflight checks again before the click.
            if click_after_edit(action, actions.get(n)) {
                let until = (started + os::edit_window_wait()).min(deadline);
                if Instant::now() < until {
                    let now = self
                        .wait(Some(camera), program::WaitFor::Window, until, log)
                        .await?;
                    if !stable(&self.windows, &now, view.window) {
                        log.fail(format!(
                            "Stopped before action {}: window changed after edit.",
                            n + 1
                        ));
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    /// Activate the view's own window for a foreground hover
    /// (`os::HOVER_ACTIVATES`), then verify its surface again before the
    /// pointer moves. False when the activation is unproven.
    async fn activate(
        &self,
        view: &View,
        camera: &mut Camera,
        n: usize,
        deadline: Instant,
        log: &mut Journal,
    ) -> Result<bool> {
        let result = call(
            &self.driver,
            "bring_to_front",
            json!({"pid":view.pid,"window_id":view.window}),
        )
        .await?;
        let data = structured(&result)?;
        if result.is_error
            || data["activated"] != true
            || data["pid"] != view.pid
            || data["window_id"] != view.window
            || data["exact_window_effect"]["verified"] != true
        {
            log.fail(format!(
                "Action {n}: could not verify foreground window. Pointer not moved."
            ));
            log.receipt(false);
            return Ok(false);
        }
        log.push(format!(
            "Action {n}: activated window {} for hover.",
            view.window
        ));
        camera.verify_pixels(&FrameCheck::Surface).await?;
        ensure!(
            stable(&self.windows, &self.windows(log).await?, view.window)
                && Instant::now() < deadline
                && !camera.ended()
                && camera.fault().is_none(),
            "window changed or expired after activation; pointer not moved"
        );
        Ok(true)
    }

    async fn observe(
        &mut self,
        id: u64,
        r: ToolResult,
        data: Value,
        camera: &mut Camera,
        image_only: bool,
        log: &mut Journal,
    ) -> Result<View> {
        let frame = window_image(id, &r.images, &data, self.driver.foreground)?;
        self.views += 1;
        let pixels = if data["screenshot_frame_valid"] == true {
            data["screenshot_width"]
                .as_u64()
                .zip(data["screenshot_height"].as_u64())
        } else {
            None
        };
        let (tree, partial) = if image_only {
            (
                "Image only. Observe with {} for numbered controls.".to_owned(),
                false,
            )
        } else {
            let raw = data["tree_markdown"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&r.text);
            let (text, truncated) = context::compact(raw, &data["elements"]);
            (
                text,
                truncated || data["degraded"] == true || data["truncated"] == true,
            )
        };
        let view = View {
            pid: self.driver.target.pid,
            rows: program::rows(&data),
            id: self.views,
            window: id,
            // Some SDKs preserve an earlier snapshot on a capture-only
            // read. It cannot supply rows for an image-only live view.
            snapshot: if image_only {
                None
            } else {
                data["snapshot_id"].as_str().map(str::to_owned)
            },
            pixels,
            bounds: serde_json::from_value(data["window_bounds"].clone()).ok(),
        };
        log.push(format!("Current view {} · window {id}\n{tree}", view.id));
        if partial && transient_gap(&r.images, &data) {
            log.push("Accessibility timed out before returning controls. Observe again with {} to refresh them.");
        } else if partial {
            log.push("Partial accessibility context. Use query to find omitted controls by text.");
        }
        if pixels.is_none() {
            log.push("Image for observation only. Coordinate input unavailable.");
        }
        camera.renew(&frame);
        log.content.push(camera.settings.encode(frame).await?);
        Ok(view)
    }
}

async fn close(camera: &mut Option<Camera>) {
    if let Some(camera) = camera.take() {
        camera.close().await;
    }
}

/// Serve the live surface: `computer` for `cua-driver mcp --pid`, or the
/// packed desktop surface of `cua-driver mcp`. `grants` are the launch-time
/// grants of the desktop surface. Returns the process exit status.
pub(crate) fn main(grant: Grant, grants: Vec<String>) -> i32 {
    let run = move || match run(grant, &grants) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("cua-driver live: {error}");
            1
        }
    };
    // A headless stdio host has no AppKit overlay to service the main run loop
    // or dispatch queue. `run_with_main_runloop` enters
    // `platform_macos::run_main_runloop()` (holding `enter_main_loop()`) so
    // `CFRunLoopGetMain()` sources and `_dispatch_main_q` stay pumped, then
    // stops it when the worker finishes and returns its exit code so `main()`
    // runs `cli::complete` and `telemetry::flush_pending`.
    #[cfg(target_os = "macos")]
    {
        crate::Platform::run_with_main_runloop(run)
    }
    #[cfg(not(target_os = "macos"))]
    run()
}

// Typed envelopes would bypass this transport's turn and preview rules.
fn check_transport() -> Result<()> {
    ensure!(
        !crate::mcp_envelope::configured()?,
        "the live computer tool cannot be combined with CUA_DRIVER_MCP_ENVELOPES=1"
    );
    Ok(())
}

fn run(grant: Grant, grants: &[String]) -> Result<()> {
    check_transport()?;
    let target = match grant.pid {
        Some(pid) => target::Target::bind(pid)?,
        None => target::Target::unbound(),
    };
    crate::configure_startup_permission_mode(None, false, None, false, grants)?;
    let driver = Driver::new(crate::direct_driver()?, target, grant);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(session(driver, grant.pid.is_some()))
}

fn new_session(driver: Driver, scoped: bool) -> (Live, preview::Viewer) {
    let (preview, viewer) = preview::channel();
    let live = Live {
        preview,
        driver,
        windows: Windows::new(),
        views: 0,
        browser: browser::Session::default(),
        state: if scoped { State::Idle } else { State::Stopped },
        scoped,
        #[cfg(feature = "experimental-realtime")]
        push: false,
    };
    (live, viewer)
}

async fn session(mut driver: Driver, scoped: bool) -> Result<()> {
    // The desktop surface routes browser and unlisted registry calls
    // through the same transport session.
    let desktop = if scoped {
        None
    } else {
        let desktop = transport::Desktop::load(driver.sdk.clone()).await?;
        driver.transport = Some(desktop.transport().into());
        Some(desktop)
    };
    let (mut live, viewer) = new_session(driver, scoped);
    let result = transport::serve(&mut live, viewer, desktop.as_ref()).await;
    live.driver.sdk.shutdown().await?;
    result
}

/// Both surfaces share the daemon's existing runtime and peer checks. Bind
/// the grant before acknowledging or conveying a read-only frame handle.
pub(crate) async fn accept<R>(
    sdk: Arc<crate::sdk_adapter::SdkAdapter>,
    surface: Surface,
    reader: R,
    mut writer: lanes::ServerWriter,
    versioned: bool,
) -> Result<()>
where
    R: tokio::io::AsyncBufRead + Unpin + Send + 'static,
{
    use crate::serve::DaemonResponse;
    let grant = match surface {
        Surface::Live(grant) => grant,
        Surface::Tools { .. } | Surface::Cli => Grant::default(),
    };
    let target = match grant.pid {
        Some(pid) => match target::Target::bind(pid) {
            Ok(target) => target,
            Err(error) => {
                lanes::send(&mut writer, &DaemonResponse::err(error.to_string(), -32602)).await?;
                return Err(error);
            }
        },
        None => target::Target::unbound(),
    };
    let scoped = grant.pid.is_some();
    let driver = sdk.driver();
    let desktop = match surface {
        Surface::Tools { text_only } => Some(transport::Desktop::registry(
            sdk,
            crate::proxy::Registry::Mcp { text_only },
        )),
        Surface::Cli => Some(transport::Desktop::registry(
            sdk,
            crate::proxy::Registry::Cli,
        )),
        Surface::Live(_) if scoped => None,
        Surface::Live(_) => Some(transport::Desktop::from_adapter(sdk)),
    };
    let transport = desktop.as_ref().map(|d| d.transport().to_owned());
    let session = lanes::WindowSessionId(
        transport
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
    );
    let frames = if versioned {
        let frames = lanes::FrameWriter::new()?;
        lanes::acknowledge(&mut writer, &session, &frames).await?;
        Some(frames)
    } else {
        lanes::send(
            &mut writer,
            &DaemonResponse::ok(json!({"packed_mcp_stream": 1})),
        )
        .await?;
        None
    };
    let mut driver = Driver::new(driver, target, grant);
    driver.transport = transport.map(Into::into);
    let (mut live, viewer) = new_session(driver, scoped);
    transport::serve_io(&mut live, viewer, desktop.as_ref(), reader, writer, frames).await
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ProxyOutcome {
    Completed,
    Unsupported,
}

/// Both MCP surfaces use the same v1 stdio adapter. Only a confirmed
/// unversioned daemon can enter the released packed handshake below.
pub(crate) async fn proxy(socket_path: &str, grant: Grant) -> Result<ProxyOutcome> {
    check_transport()?;
    let surface = Surface::Live(grant);
    if let Some(client) = lanes::Client::connect(socket_path, surface).await? {
        crate::proxy::stream::relay(socket_path, surface, client, &[]).await?;
        return Ok(ProxyOutcome::Completed);
    }
    let stream = cua_driver_core::ipc::LocalIpcStream::connect(
        socket_path,
        cua_driver_core::ipc::ConnectPolicy::REQUEST,
    )
    .await?;
    let outcome = proxy_io(stream, grant, tokio::io::stdin(), tokio::io::stdout()).await?;
    ensure!(
        outcome != ProxyOutcome::Unsupported || grant == Grant::default(),
        "cannot preserve the live grant on this daemon, please restart it"
    );
    Ok(outcome)
}

pub(crate) async fn proxy_io<S, I, O>(
    stream: S,
    grant: Grant,
    mut stdin: I,
    mut stdout: O,
) -> Result<ProxyOutcome>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    I: tokio::io::AsyncRead + Unpin,
    O: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let upgrade = json!({
        "method": "packed_mcp_stream",
        "args": grant,
    });
    writer
        .write_all((serde_json::to_string(&upgrade)? + "\n").as_bytes())
        .await?;
    writer.flush().await?;

    let mut ack_line = String::new();
    let n = reader.read_line(&mut ack_line).await?;
    ensure!(
        n > 0,
        "daemon closed connection during packed_mcp_stream handshake"
    );
    let ack: Value = serde_json::from_str(&ack_line)
        .context("invalid packed_mcp_stream acknowledgement from daemon")?;
    if ack.get("ok").and_then(Value::as_bool) != Some(true) {
        let code = ack.get("error_code").and_then(Value::as_i64);
        let msg = ack
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("packed_mcp_stream unavailable");
        if code == Some(-32601) || msg.contains("Unknown method") {
            return Ok(ProxyOutcome::Unsupported);
        }
        bail!("{msg}");
    }

    let to_daemon = async {
        let result = tokio::io::copy(&mut stdin, &mut writer).await;
        let _ = writer.shutdown().await;
        result
    };
    let from_daemon = async {
        let result = tokio::io::copy(&mut reader, &mut stdout).await;
        let _ = stdout.flush().await;
        result
    };
    let (up, down) = tokio::join!(to_daemon, from_daemon);
    // Ignore normal EOF/broken-pipe errors when either side closes cleanly.
    if let Err(err) = up {
        if err.kind() != std::io::ErrorKind::BrokenPipe {
            return Err(err.into());
        }
    }
    if let Err(err) = down {
        if err.kind() != std::io::ErrorKind::BrokenPipe {
            return Err(err.into());
        }
    }
    Ok(ProxyOutcome::Completed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_physical_hovers_without_a_following_wait_need_a_dwell() {
        let mut turn: Turn = serde_json::from_value(json!({
            "actions":[{"hover":[5,8]}, {"key":"tab"}, {"hover":[7,9]}]
        }))
        .unwrap();
        assert!(!needs_hover_dwell(&turn, 0, false));
        assert!(!needs_hover_dwell(&turn, 1, true));
        assert!(needs_hover_dwell(&turn, 2, true));
        turn.wait_ms = 900;
        assert!(needs_hover_dwell(&turn, 0, true));
        assert!(!needs_hover_dwell(&turn, 2, true));
        turn.wait_ms = 0;
        turn.wait_for = Some(program::WaitFor::Window);
        assert!(!needs_hover_dwell(&turn, 2, true));
    }

    #[test]
    fn only_a_click_immediately_after_an_edit_watches_for_a_prompt() {
        let turn: Turn = serde_json::from_value(json!({"actions":[
            {"set":{"row":0,"value":"Ada"}}, {"set":{"row":1,"value":"Lima"}},
            {"click":{"row":2}}, {"click":{"row":3}},
            {"type":{"name":"Name","value":"Ana"}}, {"double_click":{"name":"Review"}},
            {"hover":[5,8]}, {"click":{"name":"Edit"}},
            {"insert":"one"}, {"click":{"point":[4,9]}}, {"insert":"two"}
        ]}))
        .unwrap();
        let actions = &turn.actions;
        let before_click: Vec<_> = actions
            .iter()
            .enumerate()
            .filter(|(i, a)| click_after_edit(a, actions.get(i + 1)))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(before_click, [1, 4, 8]);
    }

    #[test]
    fn only_uncertain_replacements_interrupt_a_live_plan() {
        let review = |tool: &str, commit: &str| {
            needs_edit_review(
                &json!({"ok":true,"steps":[{"tool":tool,"committed":commit}]}),
                None,
            )
        };
        assert!(review("set_value", "unproven"));
        assert!(review("set_value", "not_committed"));
        assert!(!review("set_value", "committed"));
        assert!(!review("type_text", "unproven"));
        let set = json!({"ok":true,"steps":[{"tool":"set_value"}]});
        assert!(!needs_edit_review(&set, None));
        assert!(!needs_edit_review(&set, Some(ActionEffect::Unverifiable)));
        assert!(needs_edit_review(&set, Some(ActionEffect::SuspectedNoop)));
    }

    #[test]
    fn only_an_exact_tooltip_in_the_authorized_tree_is_a_tooltip() {
        let bounds = json!({"x":100,"y":200,"width":160,"height":20});
        let mut tree = json!({"pid":42,"window_id":9,"elements":[{
            "role":"AXHelpTag","frame":{"x":100.0,"y":200.0,"w":160.0,"h":20.0}
        }]});
        let tag = |tree: &Value, pid, parent, bounds: &Value| {
            tooltip(tree, "AXHelpTag", pid, parent, bounds)
        };
        assert!(tag(&tree, 42, 9, &bounds));
        assert!(!tag(&tree, 43, 9, &bounds));
        assert!(!tag(&tree, 42, 8, &bounds));
        assert!(!tag(&tree, 42, 9, &Value::Null));
        assert!(!tooltip(&tree, "AXSheet", 42, 9, &bounds));
        tree["degraded"] = json!(true);
        assert!(!tag(&tree, 42, 9, &bounds));
        tree["degraded"] = json!(false);
        tree["elements"][0]["frame"]["x"] = json!(99);
        assert!(!tag(&tree, 42, 9, &bounds));
        tree["elements"][0]["frame"]["x"] = json!(100);
        tree["elements"][0]["role"] = json!("AXSheet");
        assert!(!tag(&tree, 42, 9, &bounds));
    }

    #[test]
    fn pixel_plans_check_drift_before_input_then_only_require_safe_frames() {
        use FrameCheck::{Anchor, Surface};
        let turn: Turn = serde_json::from_value(json!({"actions":[
            {"expect":"Ready"}, {"key":"tab"}, {"click":[8,9]},
            {"type":{"point":[10,20],"value":"hello"}}, {"insert":"a\nb"}
        ]}))
        .unwrap();
        let checks =
            |a: &[program::Action]| (0..a.len()).map(|i| frame_check(a, i)).collect::<Vec<_>>();
        assert_eq!(
            checks(&turn.actions),
            [
                None,
                Some(Anchor),
                Some(Surface),
                Some(Surface),
                Some(Surface)
            ]
        );
        assert_eq!(
            checks(&turn.actions[2..4]),
            [
                Some(FrameCheck::Points(vec![[8, 9], [10, 20]])),
                Some(Surface)
            ]
        );
        assert_eq!(checks(&turn.actions[..2]), [None, None]);
    }

    #[test]
    fn only_point_inputs_can_ignore_unrelated_repaints() {
        let turn: Turn = serde_json::from_value(json!({"actions":[
            {"expect":"Ready"}, {"right_click":[1,2]}, {"double_click":{"point":[3,4]}},
            {"scroll":{"x":5,"y":6,"direction":"up","amount":1}}, {"hover":[7,8]},
            {"drag":[1,2,3,4]}, {"key":"tab"}
        ]}))
        .unwrap();
        assert_eq!(
            frame_check(&turn.actions[..5], 1),
            Some(FrameCheck::Points(vec![[1, 2], [3, 4], [7, 8]]))
        );
        assert_eq!(
            frame_check(&turn.actions[3..4], 0),
            Some(FrameCheck::Points(vec![]))
        );
        assert_eq!(
            frame_check(&turn.actions[3..5], 0),
            Some(FrameCheck::Points(vec![[7, 8]]))
        );
        // A drag is checked at both ends, alone or among other points.
        assert_eq!(
            frame_check(&turn.actions[5..6], 0),
            Some(FrameCheck::Points(vec![[1, 2], [3, 4]]))
        );
        assert_eq!(
            frame_check(&turn.actions[4..6], 0),
            Some(FrameCheck::Points(vec![[7, 8], [1, 2], [3, 4]]))
        );
        assert_eq!(frame_check(&turn.actions[5..], 0), Some(FrameCheck::Anchor));
    }

    #[test]
    fn window_stability_tracks_membership_and_only_target_bounds() {
        let before = Windows::from([
            (1, json!({"title":"Document","bounds":{"x":1}})),
            (2, json!({"title":"Inbox","bounds":{"x":3}})),
        ]);
        let mut now = before.clone();
        now.get_mut(&1).unwrap()["title"] = json!("Document *");
        now.get_mut(&2).unwrap()["bounds"]["x"] = json!(8);
        assert!(stable(&before, &now, 1));
        assert!(!stable(&before, &now, 2));
        now.remove(&2);
        assert!(!stable(&before, &now, 1));
        assert!(!stable(&now, &before, 1));
        now.insert(3, before[&2].clone());
        assert!(!stable(&before, &now, 1));
    }

    #[test]
    fn recovery_requires_drained_cleanup_and_complete_input_receipts() {
        let restore = anyhow::Error::new(FocusCleanupError::Restore("readback failed".into()));
        let mut log = Journal::new(2);
        log.begin(&program::Action::Key("enter".into()));
        log.receipt(true);
        assert!(!can_recover(&restore, &log));
        log.begin(&program::Action::Expect("Done".into()));
        assert!(!can_recover(&restore, &log));
        log.receipt(true);
        assert!(can_recover(&restore, &log));
        assert!(!can_recover(&FocusCleanupError::Pending.into(), &log));
        assert!(!can_recover(&FocusCleanupError::Panicked.into(), &log));
        assert!(!can_recover(&anyhow::Error::msg(restore.to_string()), &log));
        log.fail(restore.to_string());
        assert!(!can_recover(&restore, &log));
        let reply = log.finish(None);
        let meta = &reply["_meta"]["ai.cua/live"];
        assert_eq!(reply["isError"], true);
        assert_eq!(meta["completed"], 2);
        assert!(meta["view"].is_null());
        assert!(reply["content"].to_string().contains("readback failed"));

        let mut check = Journal::new(1);
        check.begin(&program::Action::Expect("Done".into()));
        check.receipt(true);
        assert!(!can_recover(&restore, &check));
    }

    #[test]
    fn window_choices_are_shown_on_change_or_when_selection_is_needed() {
        let before = Windows::from([(1, json!({"title":"Document","bounds":{"x":1}}))]);
        let after = Windows::from([(1, json!({"title":"Saved","bounds":{"x":1}}))]);
        let mut log = Journal::new(0);
        list_windows(&Windows::new(), &before, false, &mut log);
        list_windows(&before, &before, false, &mut log);
        list_windows(&before, &after, false, &mut log);
        list_windows(&after, &after, true, &mut log);
        assert_eq!(log.content.len(), 3);
        assert!(log.content[0]["text"]
            .as_str()
            .unwrap()
            .contains("Document"));
        assert!(log.content[1]["text"].as_str().unwrap().contains("Saved"));
        assert_eq!(log.content[1], log.content[2]);
    }

    #[test]
    fn a_covered_drag_suggests_only_an_exposed_path_in_the_live_app() {
        let mut step = json!({"tool":"drag","code":"target_occluded","message":"private window"});
        let hint = failure_receipt(None, &step, "private window");
        assert!(hint.contains("exposed path"));
        assert!(!hint.contains("private window"));
        step["tool"] = json!("click");
        assert_eq!(failure_hint(None, &step), None);
        assert_eq!(
            failure_hint(None, &json!({"tool":"drag","message":"target_occluded"})),
            None
        );
    }

    #[test]
    fn only_typed_failures_are_translated_for_the_live_app() {
        let set = json!({"tool":"set_value","code":"set_value_unavailable"});
        assert!(failure_hint(None, &set).unwrap().contains("Chromium"));
        assert!(failure_hint(Some("background_unavailable"), &set)
            .unwrap()
            .contains("host"));
        assert_eq!(
            failure_hint(Some("background_unavailable"), &Value::Null),
            Some("background_unavailable. Only the host can grant foreground input.")
        );
        assert!(failure_hint(
            None,
            &json!({"tool":"click","code":"background_unavailable"})
        )
        .unwrap()
        .contains("set directly"));
        assert_eq!(
            failure_hint(Some("set_value_unavailable"), &Value::Null),
            failure_hint(None, &set)
        );
        assert_eq!(
            failure_hint(None, &json!({"message":"background_unavailable"})),
            None
        );
        let error = json!({"phase":"action","code":"stale","message":"No input sent."});
        assert_eq!(
            failure_receipt(Some("stale"), &error, "batch header"),
            "action, stale: No input sent."
        );
        assert_eq!(
            failure_receipt(None, &Value::Null, &"é".repeat(1200))
                .chars()
                .count(),
            1100
        );
    }

    #[test]
    fn an_earlier_failed_call_is_not_reported_as_missing_foreground_input() {
        let step = json!({"code":"background_unavailable","reason":"earlier_call_failed"});
        assert_eq!(
            failure_hint(Some("background_unavailable"), &step),
            Some("An earlier call may have taken effect. Check the target in the new view before another action.")
        );
    }

    #[test]
    fn only_a_missing_frame_or_empty_timed_out_tree_gets_a_second_read() {
        let image = ImageContent {
            mime_type: "image/png".into(),
            data_base64: "eA==".into(),
        };
        let one = std::slice::from_ref(&image);
        let cold = Some(5_000);
        let mut data = json!({"truncated":true,"truncation_reason":"timeout","element_count":0});
        assert!(transient_gap(one, &data));
        assert_eq!(retry_walk_timeout(&data, None, cold), None);
        data["timeout_ms"] = json!(1000);
        assert_eq!(retry_walk_timeout(&data, None, cold), cold);
        assert_eq!(retry_walk_timeout(&data, None, None), None);
        assert_eq!(retry_walk_timeout(&data, Some(1000), cold), None);
        data["timeout_ms"] = json!(500);
        assert_eq!(retry_walk_timeout(&data, None, cold), None);
        data["timeout_ms"] = json!(1000);
        assert!(!transient_gap(&[], &data));
        assert!(!transient_gap(&[image.clone(), image.clone()], &data));
        data["element_count"] = json!(1);
        assert!(!transient_gap(one, &data));
        assert_eq!(retry_walk_timeout(&data, None, cold), None);
        data["element_count"] = json!(0);
        data["truncation_reason"] = json!("node_budget");
        assert!(!transient_gap(one, &data));
        assert_eq!(retry_walk_timeout(&data, None, cold), None);
        assert!(!transient_gap(one, &json!({"element_count":0})));
        assert!(transient_gap(
            &[],
            &json!({"screenshot_error":"capture timed out"})
        ));
    }

    #[test]
    fn screen_crops_need_foreground_and_never_bypass_a_modal() {
        let shot = [ImageContent {
            mime_type: "image/png".into(),
            data_base64: "eA==".into(),
        }];
        let data = json!({"screenshot_composited":true});
        assert_eq!(
            window_image(1, &shot, &data, false)
                .unwrap_err()
                .to_string(),
            "a window-only capture is unavailable"
        );
        assert_eq!(window_image(1, &shot, &data, true).unwrap()["data"], "eA==");
        for foreground in [true, false] {
            let mut owner = json!({"window_enabled":false, "owned_windows":[{"window_id":2}]});
            assert_eq!(
                window_image(1, &shot, &owner, foreground)
                    .unwrap_err()
                    .to_string(),
                "a modal dialog blocks this window"
            );
            owner["window_enabled"] = json!(true);
            assert!(window_image(1, &shot, &owner, foreground).is_ok());
            let data = json!({"dialogs":[{"modal":true, "transient_for":1}],
                "screenshot_composited":foreground});
            assert_eq!(
                window_image(1, &shot, &data, foreground)
                    .unwrap_err()
                    .to_string(),
                "a modal dialog blocks this window"
            );
            assert_eq!(
                window_image(2, &shot, &data, foreground).unwrap()["data"],
                "eA=="
            );
        }
    }

    #[test]
    fn a_sharing_indicator_cannot_become_the_next_view() {
        let mut data = json!({"windows":[
            {"pid":5,"window_id":2,"kind":"window_sharing_indicator"},
            {"pid":5,"window_id":3,"is_on_screen":false},
            {"pid":6,"window_id":4}
        ]});
        assert_eq!(
            authorized_windows(&data, 5).unwrap_err().to_string(),
            "authorized app has no visible windows"
        );
        data["windows"]
            .as_array_mut()
            .unwrap()
            .push(json!({"pid":5,"window_id":1,"title":"Document"}));
        assert_eq!(
            authorized_windows(&data, 5)
                .unwrap()
                .0
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            [1]
        );
    }

    #[test]
    fn passive_autocomplete_keeps_enter_on_the_original_window() {
        let mut data = json!({"windows":[
            {"pid":5,"window_id":1,"title":"Home","z_index":1}
        ]});
        let (before, _) = authorized_windows(&data, 5).unwrap();
        data["windows"].as_array_mut().unwrap().push(json!({
            "pid":5, "window_id":57919, "title":"", "layer":0, "z_index":2,
            "kind":"passive_popup"
        }));
        let (typing, front) = authorized_windows(&data, 5).unwrap();
        assert!(stable(&before, &typing, 1));
        assert_eq!(front, Some(1));
        assert_eq!(select(&before, &typing, Some(1)), Some(1));
        assert!(stable(&typing, &before, 1));
        // Identical geometry and title without a fresh AX proof could be
        // a real dialog. Stop the plan and show that new window.
        data["windows"][1]["kind"] = Value::Null;
        let (dialog, _) = authorized_windows(&data, 5).unwrap();
        assert!(!stable(&before, &dialog, 1));
        assert_eq!(select(&before, &dialog, Some(1)), Some(57919));
    }

    #[test]
    fn only_a_complete_stack_can_choose_a_starting_window() {
        let mut data = json!({"windows":[
            {"pid":5,"window_id":2,"z_index":7},
            {"pid":6,"window_id":3,"z_index":11},
            {"pid":5,"window_id":4,"z_index":3},
            {"pid":5,"window_id":7,"z_index":12,"kind":"window_sharing_indicator"}
        ]});
        let (original, front) = authorized_windows(&data, 5).unwrap();
        assert_eq!(front, Some(2));
        for (rank, expected) in [(json!(null), None), (json!(7), None), (json!(8), Some(4))] {
            data["windows"][2]["z_index"] = rank;
            let (now, top) = authorized_windows(&data, 5).unwrap();
            assert_eq!(top, expected);
            assert_eq!(original, now);
            assert_eq!(select(&original, &now, Some(2)), Some(2));
        }
    }

    #[tokio::test]
    async fn stream_start_keeps_the_target_until_the_sharing_widget_is_identified() {
        let mut data = json!({"windows":[{"pid":5,"window_id":1},{"pid":5,"window_id":2}]});
        let original = authorized_windows(&data, 5).unwrap().0;
        data["windows"].as_array_mut().unwrap().push(json!({
            "pid":5,"window_id":3,"layer":0,"bounds":{"width":52,"height":20}
        }));
        let pending = authorized_windows(&data, 5).unwrap().0;
        data["windows"][2]["kind"] = "window_sharing_indicator".into();
        let classified = authorized_windows(&data, 5).unwrap().0;
        let mut snapshots = [pending.clone(), pending, classified].into_iter();
        let active = startup_windows(&original, async || Ok(snapshots.next().unwrap()))
            .await
            .unwrap();
        assert_eq!(active, original);
        assert_eq!(select(&original, &active, Some(1)), Some(1));
    }

    #[tokio::test]
    async fn stream_start_does_not_hide_a_persistent_new_window() {
        let original = Windows::from([(1, "main".into())]);
        let mut dialog = original.clone();
        dialog.insert(2, json!({"bounds":{"width":52,"height":20}}));
        let active = startup_windows(&original, async || Ok(dialog.clone()))
            .await
            .unwrap();
        assert_eq!(select(&original, &active, Some(1)), Some(2));
        assert!(!stable(&original, &active, 1));
    }

    #[test]
    fn observe_a_unique_new_window_without_guessing_between_multiple_windows() {
        let main = Windows::from([(1, "main".into())]);
        let mut dialog = main.clone();
        dialog.insert(7, "save changes".into());
        let mut multiple = dialog.clone();
        multiple.insert(9, "another".into());
        assert_eq!(select(&main, &dialog, Some(1)), Some(7));
        assert_eq!(select(&dialog, &main, Some(7)), Some(1));
        assert_eq!(select(&main, &multiple, Some(1)), None);
        assert_eq!(select(&Windows::new(), &dialog, None), None);
        assert_eq!(select(&multiple, &dialog, Some(9)), None);
    }
}
