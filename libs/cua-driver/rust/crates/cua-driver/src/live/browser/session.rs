// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which browser window and tab the actor works in. The core engine owns the
//! connection, the tabs and their dialogs; this keeps the actor's choice and
//! its short tab names, and asks the engine through the ordinary tools.

use super::page::LastView;
use super::request::{Profile, Request};
use super::Host;
use crate::live::apps::{usable, App};
use crate::live::{call, invoke, os, structured, target::Target, Driver, Live};
use anyhow::{anyhow, bail, ensure, Context, Result};
use cua_driver_core::authorization::{
    authorize_tool_call_with_context, grant_covers_product, has_any_active_grant, PermissionMode,
};
use cua_driver_core::browser::{
    probe_active_port, ActivePortStatus, BrowserClassification, BrowserProcessRole, BrowserProduct,
};
use cua_driver_core::session_authorization::{configured_registry, EffectiveAuthorizationContext};
use cua_driver_core::session_manifest::ManifestDecision;
use cua_driver_sdk::ToolResult;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const DETACHED: &str = "Browser detached. Check apps.";

#[derive(Default)]
pub(in crate::live) struct Session {
    attached: Option<Attached>,
    /// The engine's id of every tab seen. A tab is named by its place here,
    /// so a name never moves to another tab.
    seen: Vec<String>,
    /// The process that runs each isolated profile. Only the nameless one has
    /// no name.
    isolated: HashMap<Option<String>, u32>,
}

pub(super) struct Attached {
    pub driver: Driver,
    window_id: u64,
    target_id: String,
    pub tabs: Vec<Tab>,
    /// The selected tab, always one of `tabs`.
    pub tab: usize,
    /// Whether the actor chose the tab, instead of following the active one.
    pinned: bool,
    pub last_view: Option<LastView>,
}

#[derive(Clone, Deserialize)]
pub(super) struct Tab {
    #[serde(skip)]
    pub name: String,
    tab_id: String,
    pub title: String,
    pub url: String,
    active: Option<bool>,
}

impl Session {
    pub(in crate::live) fn app_selected(&mut self, pid: u32) {
        self.attached.take_if(|page| page.driver.target.pid != pid);
    }

    pub(super) fn attached(&self) -> Result<&Attached> {
        self.attached.as_ref().context(DETACHED)
    }

    pub(super) fn attached_mut(&mut self) -> Result<&mut Attached> {
        self.attached.as_mut().context(DETACHED)
    }

    fn is_isolated(&self, pid: u32) -> bool {
        self.isolated.values().any(|own| *own == pid)
    }

    fn tabs(&mut self, state: &mut Value) -> Result<Vec<Tab>> {
        let mut tabs: Vec<Tab> = serde_json::from_value(state["tabs"].take())?;
        for tab in &mut tabs {
            let known = self.seen.iter().position(|id| *id == tab.tab_id);
            let place = known.unwrap_or_else(|| {
                self.seen.push(tab.tab_id.clone());
                self.seen.len() - 1
            });
            tab.name = format!("t{}", place + 1);
        }
        Ok(tabs)
    }
}

/// The place of the tab to use now: the actor's own while it is open, else
/// the one the window shows.
fn choose_tab(tabs: &[Tab], prior: Option<&str>, pinned: bool) -> Result<usize> {
    let prior = tabs.iter().position(|tab| Some(&*tab.name) == prior);
    let active = tabs.iter().position(|tab| tab.active == Some(true));
    let choice = if pinned {
        prior.or(active)
    } else {
        active.or(prior)
    };
    ensure!(
        !tabs.is_empty(),
        "No page tabs remain in this browser window. Check apps."
    );
    Ok(choice.unwrap_or(0))
}

impl Attached {
    pub(super) fn tab(&self) -> &Tab {
        &self.tabs[self.tab]
    }

    pub(super) fn command(&self, method: &str, params: Value) -> Value {
        json!({"target_id":self.target_id, "tab_id":self.tab().tab_id, "method":method,
            "params":params, "delivery_mode":delivery(self.driver.foreground)})
    }

    fn select(&mut self, name: &str) -> Result<()> {
        let known = self.tabs.iter().position(|tab| tab.name == name);
        self.tab =
            known.with_context(|| format!("Unknown tab {name:?}. Choose an id from Tabs."))?;
        self.pinned = true;
        self.last_view = None;
        Ok(())
    }

    /// Take the window's current tabs. Returns what to tell the actor when
    /// another tab is selected now.
    fn update(&mut self, tabs: Vec<Tab>) -> Result<Option<String>> {
        let prior = self.tab().name.clone();
        let open = tabs.iter().any(|tab| tab.name == prior);
        self.tab = choose_tab(&tabs, Some(&prior), self.pinned)?;
        self.tabs = tabs;
        self.pinned &= open;
        let name = &self.tab().name;
        if *name == prior {
            return Ok(None);
        }
        let reason = if open {
            "Active tab changed"
        } else {
            "Selected tab closed"
        };
        let change = format!("{reason}. Switched to {name}.");
        self.last_view = None;
        Ok(Some(change))
    }
}

// ── Refusals ────────────────────────────────────────────────────────────

#[derive(Debug)]
struct Refusal {
    code: String,
    /// Tells refusals with the same code apart.
    reason: String,
    message: String,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Refusal {}

impl Refusal {
    fn new(data: &Value, text: &str) -> Self {
        let refusal = &data["refusal"];
        let code = refusal["code"].as_str().or_else(|| data["code"].as_str());
        let advice = advice(refusal);
        let message = advice.as_deref().or_else(|| refusal["message"].as_str());
        let reason = refusal["detail"]["reason"].as_str();
        Self {
            code: code.unwrap_or("command_failed").into(),
            reason: reason.unwrap_or_default().into(),
            message: message.unwrap_or(text).chars().take(600).collect(),
        }
    }
}

pub(super) fn error_code(error: &anyhow::Error) -> Option<&str> {
    error.downcast_ref::<Refusal>().map(|e| e.code.as_str())
}

#[cfg(test)]
pub(super) fn refusal(code: &str) -> anyhow::Error {
    Refusal::new(&json!({"code":code}), "refused").into()
}

/// Whether the window was closed or replaced, so attaching again may help.
fn is_stale(error: &anyhow::Error) -> bool {
    matches!(
        error_code(error),
        Some("browser_binding_stale" | "browser_tab_not_found" | "browser_wrong_target_refused")
    )
}

/// Whether nobody lets the actor do this here, however it asks.
pub(super) fn is_forbidden(error: &anyhow::Error) -> bool {
    error_code(error).is_some_and(|code| {
        code.starts_with("authorization_")
            || matches!(
                code,
                "bounded_resource_outside_manifest"
                    | "browser_origin_outside_scope"
                    | "permission_denied"
            )
    })
}

/// Whether attaching to the running browser may help. The full tools can
/// start a copy of an Electron app, but this one only uses the actor's window.
/// A refusal that already says the policy forbids attaching is final.
fn needs_setup(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Refusal>().is_some_and(|refusal| {
        matches!(
            &*refusal.code,
            "browser_requires_setup" | "browser_consent_required"
        ) && !matches!(
            &*refusal.reason,
            "embedded_application_endpoint_closed"
                | "launch_grant_required"
                | "existing_profile_not_authorized"
        )
    })
}

/// Only this refusal proves that nothing happened yet and that the browser
/// must come forward first. A declined prompt is never tried again.
fn needs_prompt_focus(error: &anyhow::Error) -> bool {
    let refusal = error.downcast_ref::<Refusal>();
    refusal.is_some_and(|refusal| refusal.reason == "prompt_needs_foreground")
}

/// Advice for refusals whose own names tools this surface does not offer.
fn advice(refusal: &Value) -> Option<String> {
    let detail = &refusal["detail"];
    let advice = match detail["reason"].as_str()? {
        "embedded_application_endpoint_closed" => {
            "This Electron app has no DevTools endpoint. Use computer, or ask the user \
             to restart the app with --remote-debugging-port=0 before retrying."
        }
        "launch_grant_required" if detail["launch_grant"] == "existing-profile" => {
            let setup = match detail["settings_page"].as_str() {
                Some(page) => format!(" and turn remote debugging on at {page}"),
                None => String::new(),
            };
            return Some(format!(
                "Use apps to select this browser and control it with computer. To allow profile \
                 attachment without restarting, ask the user to run `cua-driver grant \
                 existing-profile` (or restart the driver with --grant existing-profile){setup}."
            ));
        }
        "existing_profile_not_authorized" => {
            "This browser profile is not authorized by the current host policy or capability \
             manifest. Use apps to select this browser and control it with computer."
        }
        "remote_debugging_off" => {
            let page = detail["settings_page"].as_str()?;
            return Some(format!(
                "Remote debugging is off in this browser. Use computer, or ask the user to turn \
                 it on at {page} before retrying."
            ));
        }
        "prompt_needs_foreground" => {
            "Connecting may bring the browser forward for a consent prompt. Use computer, \
             or ask the user to bring the browser to the front before retrying."
        }
        _ => return None,
    };
    Some(advice.to_owned())
}

// ── Access ──────────────────────────────────────────────────────────────

fn delivery(foreground: bool) -> &'static str {
    if foreground {
        "foreground"
    } else {
        "background"
    }
}

/// The attach request, which `apps` also checks the policy for.
fn profile_args(mut anchor: Value, foreground: bool) -> Value {
    anchor["strategy"] = json!({"kind":"existing_profile"});
    anchor["delivery_mode"] = json!(delivery(foreground));
    anchor
}

fn supported(class: &BrowserClassification) -> bool {
    use BrowserProcessRole::{EmbeddedApplication, StandaloneConsumer};
    let main = matches!(class.process_role, StandaloneConsumer | EmbeddedApplication);
    main && class.supports_cdp()
}

/// What the daemon's policy allows. Reading it never opens a connection,
/// changes the foreground or asks for approval.
pub(in crate::live) struct Access {
    context: Arc<EffectiveAuthorizationContext>,
    prepare: bool,
    #[cfg(test)]
    grant_override: Option<bool>,
}

impl Access {
    pub(in crate::live) fn configured(prepare: bool) -> Option<Self> {
        let context = configured_registry().and_then(|registry| registry.legacy_context());
        Some(Self {
            context: context.ok()?,
            prepare,
            #[cfg(test)]
            grant_override: None,
        })
    }

    fn needs_grant(&self, product: Option<BrowserProduct>) -> bool {
        if self.context.mode() != PermissionMode::Standard {
            return false;
        }
        #[cfg(test)]
        if let Some(granted) = self.grant_override {
            return !granted;
        }
        match product {
            Some(product) => !grant_covers_product("existing_profile", Some(product)),
            None => !has_any_active_grant("existing_profile"),
        }
    }

    pub(in crate::live) fn instructions(&self) -> &'static str {
        if self.prepare && self.needs_grant(None) {
            "Select a PID with apps, then use computer. For browser.cdp=grant_required, run `cua-driver grant existing-profile` (no restart) or start the driver with --grant existing-profile to enable browser attachment, or pass profile:\"isolated\" to browser to launch a fresh isolated browser."
        } else {
            "Check apps first. Use browser for browser.cdp=attached or endpoint_required, or pass profile:\"isolated\" for a fresh isolated browser. If browser reports that remote debugging is off, select a PID with apps, then use computer."
        }
    }

    fn listed(&self, tool: &str) -> bool {
        let manifest = self.context.capability_manifest();
        manifest.is_none_or(|m| m.decision(tool) == ManifestDecision::Allow)
    }

    fn allows(&self, tool: &str, args: &Value) -> bool {
        authorize_tool_call_with_context(tool, args, &self.context).is_ok()
    }

    /// Whether `browser` may start an isolated browser and work in it.
    pub(in crate::live) fn can_launch_isolated(&self) -> bool {
        let launch = json!({"allow_launch":true, "profile":{"mode":"isolated_new"}});
        let commands = self.listed("browser_cdp") && self.listed("get_browser_state");
        self.prepare && commands && self.allows("browser_prepare", &launch)
    }

    fn status(&self, class: &BrowserClassification, args: Value, foreground: bool) -> &'static str {
        let window = !args["window_id"].is_null();
        let commands = self.listed("browser_cdp") && self.allows("get_browser_state", &args);
        if !supported(class) || !window || !commands {
            return "unavailable";
        }
        // Listing apps never reads a profile or opens a connection, so it
        // cannot tell whether an endpoint is open.
        if class.process_role == BrowserProcessRole::EmbeddedApplication {
            return "endpoint_required";
        }
        if !self.prepare || !self.allows("browser_prepare", &profile_args(args, foreground)) {
            "unavailable"
        } else if self.needs_grant(Some(class.product_kind)) {
            "grant_required"
        } else {
            "endpoint_required"
        }
    }

    /// Whether the browser's endpoint is open, for a browser the actor may
    /// attach to. Only reads the port file in its profile and never connects.
    async fn endpoint(&self, status: &str, profile: Option<&Path>) -> &'static str {
        if status == "attached" {
            return "open";
        }
        let manifest = self.context.capability_manifest();
        let readable = |profile: &&Path| {
            manifest.is_none_or(|manifest| !manifest.path_touches_denied(profile))
        };
        let profile = profile.filter(readable).map(Path::to_owned);
        let Some(profile) = profile.filter(|_| status == "endpoint_required") else {
            return "unknown";
        };
        match tokio::task::spawn_blocking(move || probe_active_port(&profile)).await {
            Ok(ActivePortStatus::Readable(_)) => "open",
            Ok(ActivePortStatus::NotFound | ActivePortStatus::Invalid) => "closed",
            Ok(ActivePortStatus::PermissionDenied) => "unreadable",
            Ok(ActivePortStatus::Error(_)) | Err(_) => "unknown",
        }
    }
}

// ── Choosing a window ───────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Window {
    pid: u32,
    id: u64,
    rank: Option<i64>,
    /// On another macOS Space.
    away: bool,
}

impl Window {
    fn all(pid: u32, app: App) -> impl Iterator<Item = Self> {
        let away = app.other_space;
        let windows = app.windows.into_iter();
        windows.map(move |(rank, id, _)| Self {
            pid,
            id,
            rank,
            away,
        })
    }
}

fn choose_window(
    mut windows: Vec<Window>,
    named: Option<u64>,
    selected: Option<u32>,
) -> Result<Window> {
    if let Some(id) = named {
        windows.retain(|w| w.id == id);
        ensure!(
            !windows.is_empty(),
            "No visible supported browser window matches pid/app and window_id {id}. Check apps."
        );
    }
    if let Some(pid) = selected.filter(|&p| windows.iter().any(|w| w.pid == p)) {
        windows.retain(|w| w.pid == pid);
    }
    // One on screen comes before one that has to be selected.
    if windows.iter().any(|w| !w.away) {
        windows.retain(|w| !w.away);
    }
    let front = windows
        .iter()
        .max_by_key(|w| w.rank)
        .context("No visible CDP browser. Open a supported browser or check apps.")?;
    let behind = |w: &Window| w.rank.is_some() && (w == front || w.rank < front.rank);
    ensure!(
        windows.len() == 1 || windows.iter().all(behind),
        "Ambiguous browser windows. Select a PID with apps and bring the intended window to the front."
    );
    Ok(*front)
}

impl Live {
    pub(in crate::live) async fn browser_hint(
        &self,
        access: &Access,
        class: &BrowserClassification,
        profile: Option<&Path>,
        pid: u32,
        window: Option<u64>,
        title: &str,
    ) -> Value {
        let here = |page: &&Attached| Some(page.window_id) == window && page.is(pid);
        let attached = self.browser.attached.as_ref().filter(here);
        let anchor =
            json!({"pid":pid, "window_id":window, "session":self.driver.transport.as_deref()});
        let status = match attached {
            Some(_) => "attached",
            None => access.status(class, anchor, self.driver.foreground),
        };
        let mut hint = json!({"engine":class.engine, "product":class.product_kind, "cdp":status,
            "endpoint":access.endpoint(status, profile).await,
            "can_launch_isolated":access.can_launch_isolated(),
            "activeTabHint":title.chars().take(120).collect::<String>()});
        if let Some(page) = attached {
            hint["tab"] = json!(page.tab().name);
        }
        hint
    }

    /// Choose among the windows `apps` lists, including those on another
    /// Space. The kind of process is known without probing its endpoint.
    async fn browser_window(&self, request: &Request) -> Result<Window> {
        // Once a selected process exits, only a newly verified, unambiguous
        // browser may be used.
        let selected = self.selected();
        let mut windows = Vec::new();
        let not_isolated = request.profile.is_some() && !request.names_browser();
        for (pid, app) in self.listed().await? {
            // A named browser is a constraint. Never fall back to another
            // process, even when the requested one just exited.
            if !request.matches(pid, &app.name) || not_isolated && self.browser.is_isolated(pid) {
                continue;
            }
            let info = os::browser_info(pid).await;
            if !info.is_some_and(|(class, _)| supported(&class)) {
                continue;
            }
            ensure!(
                !request.names_browser() || windows.is_empty(),
                "Multiple browser processes match app. Use a pid from apps instead."
            );
            windows.extend(Window::all(pid, app));
        }
        ensure!(
            !request.names_browser() || request.window_id.is_some() || !windows.is_empty(),
            "No visible supported browser window matches that pid or app. Check apps."
        );
        choose_window(windows, request.window_id, selected)
    }
}

// ── Attaching ───────────────────────────────────────────────────────────

impl Attached {
    /// Whether this is still a window of the process `pid` names.
    fn is(&self, pid: u32) -> bool {
        self.driver.target.pid == pid && self.driver.target.verify().is_ok()
    }
}

/// The data of a browser tool's reply, or its refusal.
pub(super) fn receipt(reply: ToolResult) -> Result<Value> {
    let data = structured(&reply).unwrap_or_default();
    let refused = matches!(data["status"].as_str(), Some("refused" | "partial"));
    if reply.is_error || refused || !data["refusal"].is_null() {
        bail!(Refusal::new(&data, &reply.text));
    }
    ensure!(data.is_object(), "Missing browser receipt");
    Ok(data)
}

impl Host<'_> {
    /// The arguments of a browser tool the host offers, in the actor's session.
    pub(super) fn admit(&self, tool: &str, mut args: Value) -> Result<Value> {
        ensure!(
            self.desktop.lists(tool),
            "Browser operation disabled by the host"
        );
        args["session"] = json!(self.desktop.transport());
        Ok(args)
    }

    /// Run one browser tool and return its data.
    pub(super) async fn send(&self, driver: &Driver, tool: &str, args: Value) -> Result<Value> {
        receipt(call(driver, tool, self.admit(tool, args)?).await?)
    }

    /// Attach to one window for the whole batch, before any step runs.
    pub(super) async fn attach(&mut self, request: &Request) -> Result<()> {
        if let Some(Profile::Isolated(name)) = &request.profile {
            return self.attach_isolated(name).await;
        }
        // Without a choice, the actor stays in the isolated browser it uses.
        let session = &self.live.browser;
        let attached = session.attached.as_ref().filter(|page| {
            let pid = page.driver.target.pid;
            session.is_isolated(pid) && page.is(pid) && self.live.selected() == Some(pid)
        });
        if attached.is_some() && request.profile.is_none() && !request.names_browser() {
            match self.refresh_tabs().await {
                Err(error) if is_stale(&error) => {}
                result => return result,
            }
        }
        let explicit = request.names_browser();
        let window = match self.live.browser_window(request).await {
            Ok(window) => window,
            Err(error) => {
                if !explicit {
                    self.live.browser.attached = None;
                }
                return Err(error);
            }
        };
        if explicit {
            self.live.bind(window.pid).await?;
        }
        // Naming a browser must not activate an app that lacks a grant or an
        // endpoint. Only a verified DevTools prompt can need focus earlier.
        let focused = self.attach_window(window, explicit).await?;
        if explicit && !focused && self.live.driver.check_focus(self.desktop).is_ok() {
            self.live.driver.focus_window(window.id).await?;
        }
        Ok(())
    }

    /// Returns whether setup already activated the window.
    async fn attach_window(&mut self, window: Window, explicit: bool) -> Result<bool> {
        let attached = self.live.browser.attached.as_ref();
        if attached.is_some_and(|page| page.window_id == window.id && page.is(window.pid)) {
            match self.refresh_tabs().await {
                Err(error) if is_stale(&error) => {
                    self.log
                        .push("Previous binding expired. Reattaching before any steps.");
                }
                result => return result.map(|()| false),
            }
        }
        self.live.browser.attached = None;
        let mut driver = self.live.driver.clone();
        if !explicit && self.live.selected() != Some(window.pid) {
            driver.target = Arc::new(Target::select(window.pid)?);
        }
        let anchor = json!({"pid":window.pid, "window_id":window.id});
        let mut focused = false;
        let mut state = self
            .send(&driver, "get_browser_state", anchor.clone())
            .await;
        if state.as_ref().is_err_and(needs_setup) {
            let setup = |foreground| profile_args(anchor.clone(), foreground);
            let quiet = setup(driver.foreground);
            let mut prepared = self.send(&driver, "browser_prepare", quiet).await;
            if !driver.foreground && prepared.as_ref().is_err_and(needs_prompt_focus) {
                driver.check_focus(self.desktop).map_err(|reason| Refusal {
                    code: "background_unavailable".into(),
                    reason: String::new(),
                    message: format!(
                        "The DevTools approval prompt needs this browser in front. {reason} Use computer, or ask the user to bring the browser forward."
                    ),
                })?;
                driver.focus_window(window.id).await?;
                focused = true;
                // Only setup may use foreground delivery under --allow-foreground.
                // Page actions keep the connection's original delivery mode.
                prepared = self.send(&driver, "browser_prepare", setup(true)).await;
            }
            let prepared = prepared?;
            state = match prepared["target_id"].is_string() {
                true => Ok(prepared),
                false => self.send(&driver, "get_browser_state", anchor).await,
            };
        }
        self.install(driver, window.id, state?)?;
        Ok(focused)
    }

    /// Work in the window that `get_browser_state` or `browser_prepare` bound.
    fn install(&mut self, driver: Driver, window_id: u64, mut bound: Value) -> Result<()> {
        let tabs = self.live.browser.tabs(&mut bound)?;
        self.live.browser.attached = Some(Attached {
            driver,
            window_id,
            target_id: serde_json::from_value(bound["target_id"].take())?,
            tab: choose_tab(&tabs, None, false)?,
            tabs,
            pinned: false,
            last_view: None,
        });
        Ok(())
    }

    /// Attach to the isolated browser on this profile. Starts it when the actor
    /// has none running.
    async fn attach_isolated(&mut self, name: &Option<String>) -> Result<()> {
        if let Some(pid) = self.live.browser.isolated.get(name).copied() {
            if self.live.browser.attached().is_ok_and(|page| page.is(pid)) {
                match self.refresh_tabs().await {
                    Err(error) if is_stale(&error) => self.log.push(
                        "Previous isolated browser binding expired. Reattaching before any steps.",
                    ),
                    result => return result,
                }
            }
            if Target::select(pid).is_ok() {
                self.live.bind(pid).await?;
                match self.bind_isolated(pid).await {
                    Ok(true) => return Ok(()),
                    Err(error) if error_code(&error).is_none() => return Err(error),
                    _ => {}
                }
            }
            self.live.browser.isolated.remove(name);
        }
        self.live.browser.attached = None;
        ensure!(
            self.desktop.lists("browser_prepare"),
            "Isolated browser launch is disabled by the host"
        );
        let profile = match name {
            None => json!({"mode":"isolated_new"}),
            Some(name) => json!({"mode":"isolated_named", "name":name}),
        };
        let launch = json!({"allow_launch":true, "profile":profile});
        let launch = self.admit("browser_prepare", launch)?;
        // The selected app has no part in this and may have exited.
        let prepared = receipt(invoke(&self.live.driver, "browser_prepare", launch).await?)?;
        let pid = prepared["prepared_pid"].as_u64();
        let pid = pid
            .and_then(|pid| u32::try_from(pid).ok())
            .filter(|&pid| pid > 0)
            .context("Isolated browser returned no process ID")?;
        self.live.bind(pid).await?;
        self.live.browser.isolated.insert(name.clone(), pid);
        if let Some(window_id) = prepared["window_id"].as_u64() {
            return self.install(self.live.driver.clone(), window_id, prepared);
        }
        // The window may take a moment to open and to show its page.
        let mut error =
            anyhow!("Isolated browser opened no visible window yet. Retry browser({{}}).");
        for delay in [0, 100, 250, 500, 1000, 1500, 2000] {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            match self.bind_isolated(pid).await {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(refused) if error_code(&refused) == Some("browser_wrong_target_refused") => {
                    error = refused;
                }
                Err(refused) => return Err(refused),
            }
        }
        Err(error)
    }

    /// Attach to the front window of the selected isolated browser. Returns
    /// whether it has one.
    async fn bind_isolated(&mut self, pid: u32) -> Result<bool> {
        let driver = self.live.driver.clone();
        let listed = driver.windows_of(pid).await.unwrap_or_default();
        let windows = usable(&listed).ok().and_then(|mut apps| apps.remove(&pid));
        let id = |window: &Value| window["window_id"].as_u64().filter(|id| *id > 0);
        let windows = windows.into_iter().flatten();
        let ranked = windows.filter_map(|w| Some((w["z_index"].as_i64(), id(w)?)));
        let Some((_, window_id)) = ranked.max_by_key(|(rank, _)| *rank) else {
            return Ok(false);
        };
        let anchor = json!({"pid":pid, "window_id":window_id});
        let state = self.send(&driver, "get_browser_state", anchor).await?;
        self.install(driver, window_id, state)?;
        Ok(true)
    }

    /// List the window's tabs again. A failure detaches.
    pub(super) async fn refresh_tabs(&mut self) -> Result<()> {
        let page = self.live.browser.attached()?;
        let args = json!({"pid":page.driver.target.pid, "window_id":page.window_id,
            "refresh_target_id":page.target_id});
        let state = self.send(&page.driver, "get_browser_state", args).await;
        let session = &mut self.live.browser;
        let updated = state.and_then(|mut state| {
            let tabs = session.tabs(&mut state)?;
            session.attached_mut()?.update(tabs)
        });
        match updated {
            Ok(change) => {
                if let Some(change) = change {
                    self.log.push(change);
                }
                self.dirty_tabs = false;
                Ok(())
            }
            Err(error) => {
                session.attached = None;
                Err(error)
            }
        }
    }

    pub(super) async fn select_tab(&mut self, name: &str) -> Result<()> {
        if self.dirty_tabs {
            self.refresh_tabs().await?;
        }
        self.live.browser.attached_mut()?.select(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::session_authorization::{
        SessionAuthorizationRegistry, SessionModeCeiling,
    };
    use cua_driver_core::session_manifest::load_manifest;
    use std::time::Duration;

    #[test]
    fn tabs_follow_active_until_pinned_and_never_recycle_closed_names() {
        let mut session = Session::default();
        let mut listed = |tabs: &[(&str, bool)]| {
            let tab = |(id, active): &(&str, bool)| json!({"tab_id":id, "title":"", "url":"", "active":active});
            let tabs: Vec<_> = tabs.iter().map(tab).collect();
            session.tabs(&mut json!({"tabs":tabs})).unwrap()
        };
        let chosen = |tabs: &[Tab], prior, pinned| {
            let place = choose_tab(tabs, prior, pinned).unwrap();
            tabs[place].name.clone()
        };
        let first = listed(&[("x", false), ("y", true)]);
        assert_eq!(chosen(&first, None, false), "t2");
        let reordered = listed(&[("y", false), ("x", true)]);
        assert_eq!(chosen(&reordered, Some("t2"), true), "t2");
        assert_eq!(chosen(&reordered, Some("t2"), false), "t1");
        let remaining = listed(&[("z", false), ("x", true)]);
        assert_eq!(chosen(&remaining, Some("t2"), true), "t1");
        assert_eq!(remaining[0].name, "t3");
        assert_eq!(listed(&[("y", true)])[0].name, "t2");
        assert!(choose_tab(&[], Some("t1"), true).is_err());
    }

    fn window(pid: u32, rank: Option<i64>, away: bool) -> Window {
        let id = pid.into();
        Window {
            pid,
            id,
            rank,
            away,
        }
    }

    #[test]
    fn a_browser_on_another_space_is_used_when_selected_or_alone() {
        let here = window(11, Some(2), false);
        let away = window(22, None, true);
        assert_eq!(choose_window(vec![away], None, None).unwrap(), away);
        assert_eq!(
            choose_window(vec![here, away], None, Some(22)).unwrap(),
            away
        );
        assert_eq!(choose_window(vec![here, away], None, None).unwrap(), here);
        let other = window(33, None, true);
        assert!(choose_window(vec![away, other], None, None).is_err());

        let app = App {
            name: "Google Chrome".into(),
            other_space: true,
            windows: vec![(None, 22, "Docs".into())],
            front: (i64::MIN, "Docs".into()),
        };
        assert_eq!(Window::all(22, app).collect::<Vec<_>>(), [away]);
    }

    #[test]
    fn prefer_selected_browser_then_unambiguous_front_never_enumeration_order() {
        let a = window(11, Some(2), false);
        let b = window(22, Some(3), false);
        assert_eq!(choose_window(vec![b, a], None, Some(11)).unwrap(), a);
        assert_eq!(choose_window(vec![a, b], None, None).unwrap(), b);
        assert_eq!(choose_window(vec![a, b], None, Some(77)).unwrap(), b);
        let alone = Window { rank: None, ..a };
        assert_eq!(choose_window(vec![alone], None, None).unwrap(), alone);
        assert!(choose_window(vec![alone, b], None, None).is_err());
        assert!(choose_window(vec![a, Window { rank: a.rank, ..b }], None, None).is_err());
        assert!(choose_window(vec![], None, None).is_err());
    }

    #[test]
    fn a_window_id_selects_a_window_whatever_its_place() {
        let at = |id, rank| Window {
            id,
            ..window(11, Some(rank), false)
        };
        let [back, front, tied] = [at(101, 1), at(202, 5), at(303, 5)];
        let named = |id| choose_window(vec![back, front, tied], Some(id), None);
        assert_eq!(named(101).unwrap(), back);
        assert_eq!(named(303).unwrap(), tied);
        let error = named(999).unwrap_err().to_string();
        assert!(error.contains("999"), "{error}");
    }

    #[tokio::test]
    async fn an_endpoint_is_only_looked_up_for_a_browser_the_actor_may_attach_to() {
        let access = Access::configured(true).unwrap();
        let profile = tempfile::tempdir().unwrap();
        let file = profile.path().join(cua_driver_core::browser::ACTIVE_PORT);
        let endpoint = |status| access.endpoint(status, Some(profile.path()));
        assert_eq!(endpoint("endpoint_required").await, "closed");
        std::fs::write(&file, "9222\n").unwrap();
        assert_eq!(endpoint("endpoint_required").await, "closed");
        std::fs::write(&file, "9222\n/devtools/browser/id\n").unwrap();
        assert_eq!(endpoint("endpoint_required").await, "open");
        assert_eq!(endpoint("grant_required").await, "unknown");
        assert_eq!(endpoint("unavailable").await, "unknown");
        assert_eq!(access.endpoint("endpoint_required", None).await, "unknown");
        assert_eq!(access.endpoint("attached", None).await, "open");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let denied = std::fs::Permissions::from_mode(0o000);
            std::fs::set_permissions(&file, denied).unwrap();
            // Root reads it anyway.
            if std::fs::read(&file).is_err() {
                assert_eq!(endpoint("endpoint_required").await, "unreadable");
            }
        }
    }

    fn class(identity: &str) -> BrowserClassification {
        BrowserClassification::of(identity, false, &[])
    }

    #[test]
    fn hints_distinguish_profile_grants_from_endpoints() {
        let mut access = Access::configured(true).unwrap();
        access.grant_override = Some(false);
        let status = |access: &Access, identity: &str| {
            access.status(&class(identity), json!({"pid":42,"window_id":7}), false)
        };
        assert_eq!(status(&access, "/opt/google/chrome"), "grant_required");
        assert!(access.can_launch_isolated());
        assert_eq!(status(&access, "/opt/electron"), "endpoint_required");
        access.grant_override = Some(true);
        assert_eq!(status(&access, "/opt/google/chrome"), "endpoint_required");
        assert_eq!(status(&access, "/usr/bin/firefox"), "unavailable");
        assert_eq!(
            access.status(&class("chrome"), json!({"pid":42,"window_id":null}), false),
            "unavailable"
        );
        access.prepare = false;
        assert!(!access.can_launch_isolated());
        assert_eq!(status(&access, "/opt/google/chrome"), "unavailable");
    }

    /// Access in each permission mode, under a manifest with these resources.
    fn accesses(browser: &str) -> [Access; 3] {
        use PermissionMode::{Bounded, Standard, Unrestricted};
        let file = tempfile::Builder::new().suffix(".yaml").tempfile().unwrap();
        let manifest = format!(
            r#"
version: 3
expires_after: 1h
idle_timeout: 5m
allow:
  tools: [get_browser_state, browser_prepare, browser_cdp]
resources:
  browser:
    {browser}
"#
        );
        std::fs::write(file.path(), manifest).unwrap();
        let manifest = Arc::new(load_manifest(file.path()).unwrap());
        let ceiling = SessionModeCeiling::for_trusted_sessions(
            [Standard, Bounded, Unrestricted],
            true,
            Duration::from_secs(3600),
            Duration::from_secs(300),
        )
        .unwrap();
        let registry = SessionAuthorizationRegistry::with_ceiling(ceiling);
        [Standard, Bounded, Unrestricted].map(|mode| Access {
            context: registry
                .compatibility_context(mode, Some(manifest.clone()))
                .unwrap(),
            prepare: true,
            grant_override: Some(mode == Standard),
        })
    }

    #[test]
    fn a_manifest_must_match_the_listed_window_even_with_a_launch_grant() {
        for access in accesses("existing_profiles: [{pid: 42, window_id: 7}]") {
            let status =
                |id| access.status(&class("chrome"), json!({"pid":42,"window_id":id}), false);
            assert_eq!(status(7), "endpoint_required");
            assert_eq!(status(8), "unavailable");
        }
    }

    #[test]
    fn a_manifest_must_name_the_isolated_profile_to_launch_it() {
        for (browser, expected) in [
            ("existing_profiles: [{pid: 42, window_id: 7}]", false),
            ("profiles: [{kind: existing_profile}]", false),
            ("profiles: [{kind: isolated_named}]", false),
            ("profiles: [{kind: isolated_new}]", true),
            ("profiles: [{kind: isolated}]", true),
        ] {
            for access in accesses(browser) {
                assert_eq!(access.can_launch_isolated(), expected, "{browser}");
            }
        }
    }

    fn refused(code: &str, detail: Value) -> anyhow::Error {
        let refusal = json!({"code":code, "message":"m", "detail":detail});
        Refusal::new(&json!({"refusal":refusal}), "").into()
    }

    #[test]
    fn an_embedded_app_without_an_endpoint_cannot_use_existing_profile_setup() {
        let closed = json!({"reason":"embedded_application_endpoint_closed"});
        let closed = refused("browser_requires_setup", closed);
        assert!(!needs_setup(&closed));
        assert!(closed.to_string().contains("--remote-debugging-port=0"));
        let unattached = refused("browser_consent_required", Value::Null);
        assert!(needs_setup(&unattached));
        assert_eq!(unattached.to_string(), "m");
    }

    #[test]
    fn a_browser_the_policy_forbids_is_not_set_up() {
        let missing = json!({"reason":"launch_grant_required", "launch_grant":"existing-profile",
            "settings_page":"chrome://inspect/#remote-debugging"});
        let missing = refused("browser_consent_required", missing);
        let denied = json!({"reason":"existing_profile_not_authorized"});
        let denied = refused("browser_consent_required", denied);
        for refusal in [&missing, &denied] {
            assert!(!needs_setup(refusal));
            let advice = refusal.to_string();
            assert!(advice.contains("computer"), "{advice}");
            assert!(!advice.contains("browser_prepare"), "{advice}");
        }
        let advice = missing.to_string();
        assert!(advice.contains("--grant existing-profile"), "{advice}");
        assert!(
            advice.contains("chrome://inspect/#remote-debugging"),
            "{advice}"
        );
    }

    #[test]
    fn only_the_prompt_refusal_asks_for_focus() {
        let refused = |reason: &str| {
            let detail = json!({"reason":reason,
                "settings_page":"edge://inspect/#remote-debugging"});
            refused("background_unavailable", detail)
        };
        assert!(needs_prompt_focus(&refused("prompt_needs_foreground")));
        assert!(!needs_prompt_focus(&refused("something_else")));
        let off = refused("remote_debugging_off").to_string();
        assert!(off.contains("at edge://inspect/"));
    }

    #[tokio::test]
    async fn live_grants_update_access_visibility_dynamically_and_respect_manifests() {
        use cua_driver_core::authorization::{
            grant_live_authorization, revoke_all_grants, revoke_grant, GrantScope,
        };
        use std::collections::BTreeSet;

        struct ClearGrants;
        impl Drop for ClearGrants {
            fn drop(&mut self) {
                let _ = revoke_all_grants();
            }
        }

        let _runtime_guard = crate::test_runtime_lock().lock().await;
        let _clear = ClearGrants;
        let _ = revoke_all_grants();

        let file = tempfile::Builder::new().suffix(".yaml").tempfile().unwrap();
        std::fs::write(
            file.path(),
            r#"
version: 3
expires_after: 1h
idle_timeout: 5m
allow:
  tools: [get_browser_state, browser_prepare, browser_cdp]
resources:
  browser:
    existing_profiles: [{pid: 42, window_id: 7}]
"#,
        )
        .unwrap();
        let manifest = Arc::new(load_manifest(file.path()).unwrap());
        let ceiling = SessionModeCeiling::for_trusted_sessions(
            [PermissionMode::Standard],
            true,
            Duration::from_secs(3600),
            Duration::from_secs(300),
        )
        .unwrap();
        let registry = SessionAuthorizationRegistry::with_ceiling(ceiling);
        let access = Access {
            context: registry
                .compatibility_context(PermissionMode::Standard, Some(manifest))
                .unwrap(),
            prepare: true,
            grant_override: None,
        };

        let check = |identity: &str, window_id: u64| {
            access.status(
                &class(identity),
                json!({"pid": 42, "window_id": window_id}),
                false,
            )
        };
        assert_eq!(check("/opt/google/chrome/chrome", 7), "grant_required");
        assert_eq!(check("Brave Browser", 7), "grant_required");
        assert!(access.instructions().contains("grant_required"));

        // Scoped grant unlocks only Chrome; window 8 stays unavailable due to manifest.
        grant_live_authorization(
            "existing-profile",
            GrantScope::Products(BTreeSet::from([BrowserProduct::GoogleChrome])),
            None,
        )
        .unwrap();
        assert_eq!(check("/opt/google/chrome/chrome", 7), "endpoint_required");
        assert_eq!(check("Brave Browser", 7), "grant_required");
        assert_eq!(check("/opt/google/chrome/chrome", 8), "unavailable");
        assert!(!access.instructions().contains("browser.cdp=grant_required"));

        // Revoking immediately returns Chrome to grant_required on the same Access instance.
        revoke_grant("existing-profile", None).unwrap();
        assert_eq!(check("/opt/google/chrome/chrome", 7), "grant_required");
        assert!(access.instructions().contains("grant_required"));
    }
}
