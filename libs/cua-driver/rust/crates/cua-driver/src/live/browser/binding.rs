// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One attachment per live actor. Only a verified capability can be sent to
//! the registry. The short tab ids in observations are local aliases.

use super::*;
use crate::live::target::Target;
use cua_driver_core::browser::access::{
    needs_profile_setup, needs_prompt_focus, packed_advice, profile_args,
};
use serde::Deserialize;
use std::sync::Arc;

#[derive(Default)]
pub(super) enum Attachment {
    #[default]
    Detached,
    Attached(Box<Binding>),
}

pub(super) struct Binding {
    pub driver: Driver,
    pub window_id: u64,
    target_id: String,
    pub tabs: Vec<Tab>,
    pub tab_id: String,
    pinned: bool,
    pub last_view: Option<page::LastView>,
    pub isolated: Option<IsolatedKey>,
}

#[derive(Deserialize)]
pub(super) struct Tab {
    #[serde(skip)]
    pub id: String,
    tab_id: String,
    pub title: String,
    pub url: String,
    active: Option<bool>,
}

impl Session {
    pub(super) fn attached(&self) -> Option<&Binding> {
        match &self.state {
            Attachment::Detached => None,
            Attachment::Attached(binding) => Some(binding),
        }
    }

    pub(super) fn attached_mut(&mut self) -> Result<&mut Binding> {
        match &mut self.state {
            Attachment::Detached => bail!("Browser detached. Check apps."),
            Attachment::Attached(binding) => Ok(binding),
        }
    }

    pub(super) fn detach(&mut self) {
        self.state = Attachment::Detached;
    }

    pub(in crate::live) fn app_selected(&mut self, pid: u32) {
        if self.attached().is_some_and(|b| b.driver.target.pid != pid) {
            self.detach();
        }
    }
}

// Give new ids only to new capabilities. A title change, tab reorder or
// navigation must never retarget a step that names an existing tab.
fn update_tabs(
    tabs: &mut [Tab],
    previous: &[Tab],
    next_id: &mut u64,
    selected: &str,
    pinned: bool,
) -> Result<(String, bool)> {
    for tab in tabs.iter_mut() {
        tab.id = previous
            .iter()
            .find(|old| old.tab_id == tab.tab_id)
            .map(|old| old.id.clone())
            .unwrap_or_else(|| {
                *next_id += 1;
                format!("t{next_id}")
            });
    }
    let prior = tabs.iter().find(|t| t.id == selected);
    let active = tabs.iter().find(|t| t.active == Some(true));
    let selection = if pinned {
        prior.or(active)
    } else {
        active.or(prior)
    }
    .or_else(|| tabs.first())
    .context("No page tabs remain in this browser window. Check apps.")?;
    Ok((selection.id.clone(), pinned && prior.is_some()))
}

impl Binding {
    pub(super) fn tab(&self) -> Result<&Tab> {
        self.tabs
            .iter()
            .find(|t| t.id == self.tab_id)
            .context("Selected tab is no longer open")
    }

    pub(super) fn args(&self) -> Result<Value> {
        Ok(json!({"target_id":self.target_id,"tab_id":self.tab()?.tab_id}))
    }

    fn select(&mut self, id: &str) -> Result<()> {
        ensure!(
            self.tabs.iter().any(|t| t.id == id),
            "Unknown tab {id:?}. Choose an id from Tabs."
        );
        self.tab_id = id.to_owned();
        self.pinned = true;
        self.last_view = None;
        Ok(())
    }
}

#[derive(Debug)]
struct Refusal {
    code: String,
    message: String,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Refusal {}

pub(super) fn error_code(error: &anyhow::Error) -> Option<&str> {
    error.downcast_ref::<Refusal>().map(|e| e.code.as_str())
}

#[cfg(test)]
pub(super) fn refusal(code: &str, message: &str) -> anyhow::Error {
    Refusal {
        code: code.to_owned(),
        message: message.to_owned(),
    }
    .into()
}

fn is_stale_error(error: &anyhow::Error) -> bool {
    matches!(
        error_code(error),
        Some("browser_binding_stale" | "browser_tab_not_found" | "browser_wrong_target_refused")
    )
}

fn pick_isolated_window_id(windows: &[&Value]) -> Option<u64> {
    let valid = |w: &&Value| w["window_id"].as_u64().filter(|&id| id > 0);
    if let [only] = windows {
        return valid(only);
    }
    windows
        .iter()
        .filter_map(|w| Some((w["z_index"].as_i64(), valid(w)?)))
        .max_by_key(|(rank, _)| *rank)
        .map(|(_, id)| id)
}

fn accepted(reply: &ToolResult, data: &Value) -> Result<()> {
    if reply.is_error
        || matches!(data["status"].as_str(), Some("refused" | "partial"))
        || !data["refusal"].is_null()
    {
        let refusal = &data["refusal"];
        let advice = packed_advice(refusal);
        let reason = advice
            .as_deref()
            .or_else(|| refusal["message"].as_str())
            .unwrap_or(&reply.text);
        let code = refusal["code"]
            .as_str()
            .or_else(|| data["code"].as_str())
            .unwrap_or("command_failed");
        return Err(Refusal {
            code: code.into(),
            message: reason.chars().take(600).collect(),
        }
        .into());
    }
    ensure!(data.is_object(), "Missing browser receipt");
    Ok(())
}

impl Host<'_> {
    pub(super) fn binding(&self) -> Result<&Binding> {
        self.live
            .browser
            .attached()
            .context("Browser detached. Check apps.")
    }

    pub(super) fn delivery(&self) -> &'static str {
        if self.live.driver.foreground {
            "foreground"
        } else {
            "background"
        }
    }

    async fn send(
        &self,
        driver: &Driver,
        tool: &str,
        mut args: Value,
    ) -> Result<(Value, ToolResult)> {
        ensure!(
            self.desktop.lists(tool),
            "Browser operation disabled by the host"
        );
        args["session"] = json!(self.desktop.transport());
        let reply = call(driver, tool, args).await?;
        Ok((structured(&reply).unwrap_or_default(), reply))
    }

    async fn send_unbound(
        &self,
        driver: &Driver,
        tool: &str,
        mut args: Value,
    ) -> Result<(Value, ToolResult)> {
        ensure!(
            self.desktop.lists(tool),
            "Browser operation disabled by the host"
        );
        args["session"] = json!(self.desktop.transport());
        let reply = invoke(driver, tool, args).await?;
        Ok((structured(&reply).unwrap_or_default(), reply))
    }

    pub(super) async fn page_call(&self, tool: &str, args: Value) -> Result<(Value, ToolResult)> {
        let (data, reply) = self.send(&self.binding()?.driver, tool, args).await?;
        accepted(&reply, &data)?;
        Ok((data, reply))
    }

    pub(super) async fn internal_view_call(&self, mut args: Value) -> Result<(Value, ToolResult)> {
        ensure!(
            self.desktop.lists("browser_cdp"),
            "Browser operation disabled by the host"
        );
        args["session"] = json!(self.desktop.transport());
        let reply = call_browser_view(&self.binding()?.driver, args).await?;
        let data = structured(&reply).unwrap_or_default();
        accepted(&reply, &data)?;
        Ok((data, reply))
    }

    fn install_binding(
        &mut self,
        driver: Driver,
        window_id: u64,
        target_id: String,
        mut tabs: Vec<Tab>,
        isolated: Option<IsolatedKey>,
    ) -> Result<()> {
        let (tab_id, pinned) =
            update_tabs(&mut tabs, &[], &mut self.live.browser.next_id, "", false)?;
        self.live.browser.state = Attachment::Attached(Box::new(Binding {
            driver,
            window_id,
            target_id,
            tabs,
            tab_id,
            pinned,
            last_view: None,
            isolated,
        }));
        Ok(())
    }

    fn isolated_key_for_pid(&self, pid: u32) -> Option<IsolatedKey> {
        self.live
            .browser
            .isolated_pids
            .iter()
            .find(|(_, &tracked)| tracked == pid)
            .map(|(key, _)| key.clone())
    }

    // Resolve a single window for the entire batch before dispatching steps.
    pub(super) async fn attach(&mut self, request: &request::Request) -> Result<()> {
        match &request.profile {
            request::Profile::IsolatedNew => {
                return self.attach_isolated(IsolatedKey::Anonymous).await;
            }
            request::Profile::IsolatedNamed(name) => {
                return self.attach_isolated(IsolatedKey::Named(name.clone())).await;
            }
            request::Profile::Existing => {}
        }
        let selector = request.selector.as_ref();
        // When the session is already attached to its selected isolated browser
        // and the caller sent `browser({})` (omitting profile/selector/window),
        // stay on that isolated browser across turns.
        if !request.explicit_profile
            && selector.is_none()
            && request.window_id.is_none()
            && self.live.browser.attached().is_some_and(|b| {
                b.isolated.is_some()
                    && b.driver.target.verify().is_ok()
                    && self.live.selected() == Some(b.driver.target.pid)
            })
        {
            match self.refresh_tabs().await {
                Ok(()) => return Ok(()),
                Err(e) if is_stale_error(&e) => {
                    self.live.browser.detach();
                }
                Err(e) => return Err(e),
            }
        }
        let exclude_pids: Vec<u32> = if request.explicit_profile && selector.is_none() {
            self.live.browser.isolated_pids.values().copied().collect()
        } else {
            Vec::new()
        };
        let window = match self
            .live
            .browser_window(selector, request.window_id, &exclude_pids)
            .await
        {
            Ok(window) => window,
            Err(error) => {
                if selector.is_none() && request.window_id.is_none() {
                    self.live.browser.detach();
                }
                return Err(error);
            }
        };
        let explicit = selector.is_some();
        if explicit {
            self.live.bind(window.pid).await?;
        }
        // A selector must not activate an app that lacks a grant or an
        // endpoint. Only a verified DevTools prompt can need focus earlier.
        let focused_for_prompt = self.attach_window(window, explicit).await?;
        if explicit && !focused_for_prompt && self.live.driver.check_focus(self.desktop).is_ok() {
            self.live.driver.focus_window(window.id).await?;
        }
        Ok(())
    }

    async fn try_attach_existing_isolated(&mut self, pid: u32, key: &IsolatedKey) -> Result<bool> {
        let Ok(data) = self.live.driver.windows_of(pid).await else {
            return Ok(false);
        };
        let Ok(mut map) = crate::live::apps::usable(&data) else {
            return Ok(false);
        };
        let Some(windows) = map.remove(&pid) else {
            return Ok(false);
        };
        let Some(window_id) = pick_isolated_window_id(&windows) else {
            return Ok(false);
        };
        if self.live.bind(pid).await.is_err() {
            return Ok(false);
        }
        let driver = self.live.driver.clone();
        let (mut state, reply) = self
            .send(
                &driver,
                "get_browser_state",
                json!({"pid": pid, "window_id": window_id}),
            )
            .await?;
        if accepted(&reply, &state).is_ok() && state["binding_quality"] == "exact" {
            let target_id = string(&state["target_id"])?.into();
            let tabs: Vec<Tab> = serde_json::from_value(state["tabs"].take())?;
            self.install_binding(driver, window_id, target_id, tabs, Some(key.clone()))?;
            return Ok(true);
        }
        Ok(false)
    }

    async fn attach_isolated(&mut self, key: IsolatedKey) -> Result<()> {
        if self
            .live
            .browser
            .attached()
            .is_some_and(|b| b.isolated.as_ref() == Some(&key) && b.driver.target.verify().is_ok())
        {
            match self.refresh_tabs().await {
                Ok(()) => return Ok(()),
                Err(e) if is_stale_error(&e) => {
                    self.log.push(
                        "Previous isolated browser binding expired. Reattaching before any steps.",
                    );
                }
                Err(e) => return Err(e),
            }
        }
        if let Some(pid) = self.live.browser.isolated_pids.get(&key).copied() {
            if Target::select(pid).is_ok() && self.try_attach_existing_isolated(pid, &key).await? {
                return Ok(());
            }
            self.live.browser.isolated_pids.remove(&key);
        }
        self.live.browser.detach();
        ensure!(
            self.desktop.lists("browser_prepare"),
            "Isolated browser launch is disabled by the host"
        );
        let profile = match &key {
            IsolatedKey::Anonymous => json!({"mode": "isolated_new"}),
            IsolatedKey::Named(name) => json!({"mode": "isolated_named", "name": name}),
        };
        let (mut prep, receipt) = self
            .send_unbound(
                &self.live.driver,
                "browser_prepare",
                json!({"allow_launch": true, "profile": profile}),
            )
            .await?;
        accepted(&receipt, &prep)?;
        ensure!(
            prep["prepared"] == true,
            "Browser setup unavailable: {}",
            prep["message"]
        );
        let pid = prep["prepared_pid"]
            .as_u64()
            .and_then(|p| u32::try_from(p).ok())
            .filter(|&p| p > 0)
            .context("Isolated browser returned no process ID")?;
        self.live.bind(pid).await?;
        self.live.browser.isolated_pids.insert(key.clone(), pid);
        let driver = self.live.driver.clone();
        if let (Some(wid), Some(target_id)) = (
            prep["window_id"].as_u64().filter(|&id| id > 0),
            prep["target_id"].as_str().map(str::to_owned),
        ) {
            if let Ok(tabs) = serde_json::from_value::<Vec<Tab>>(prep["tabs"].take()) {
                if !tabs.is_empty() {
                    return self.install_binding(driver, wid, target_id, tabs, Some(key));
                }
            }
        }
        let mut window_id = None;
        for delay in [0, 100, 250, 500, 1000, 1500, 2000] {
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            if let Ok(data) = driver.windows_of(pid).await {
                if let Ok(mut map) = crate::live::apps::usable(&data) {
                    if let Some(windows) = map.remove(&pid) {
                        window_id = pick_isolated_window_id(&windows);
                        if window_id.is_some() {
                            break;
                        }
                    }
                }
            }
        }
        let window_id = window_id
            .context("Isolated browser opened no visible window yet. Retry browser({}).")?;
        let anchor = json!({"pid": pid, "window_id": window_id});
        let mut state = Value::Null;
        let mut reply = None;
        for delay in [0, 200, 500] {
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            let (data, res) = self
                .send(&driver, "get_browser_state", anchor.clone())
                .await?;
            let retryable = matches!(
                data["refusal"]["code"].as_str(),
                Some("browser_wrong_target_refused")
            );
            state = data;
            reply = Some(res);
            if !retryable {
                break;
            }
        }
        let reply = reply.expect("at least one get_browser_state attempt");
        accepted(&reply, &state)?;
        ensure!(
            state["binding_quality"] == "exact",
            "Cannot prove the browser window. Check apps."
        );
        let target_id = string(&state["target_id"])?.into();
        let tabs: Vec<Tab> = serde_json::from_value(state["tabs"].take())?;
        self.install_binding(driver, window_id, target_id, tabs, Some(key))
    }

    // Returns whether setup already activated the requested window.
    async fn attach_window(&mut self, window: discovery::Window, explicit: bool) -> Result<bool> {
        if self.live.browser.attached().is_some_and(|b| {
            b.driver.target.pid == window.pid
                && b.window_id == window.id
                && b.driver.target.verify().is_ok()
        }) {
            match self.refresh_tabs().await {
                Ok(()) => return Ok(false),
                Err(e) if is_stale_error(&e) => {
                    self.log
                        .push("Previous binding expired. Reattaching before any steps.");
                }
                Err(e) => return Err(e),
            }
        }
        self.live.browser.detach();
        let isolated = self.isolated_key_for_pid(window.pid);
        let mut driver = self.live.driver.clone();
        if !explicit && self.live.selected() != Some(window.pid) {
            driver.target = Arc::new(Target::select(window.pid)?);
        }
        let anchor = json!({"pid":window.pid,"window_id":window.id});
        let (mut data, mut reply) = self
            .send(&driver, "get_browser_state", anchor.clone())
            .await?;
        let mut focused_for_prompt = false;
        if needs_profile_setup(&data) {
            let setup = profile_args(anchor.clone(), driver.foreground);
            let (mut prep, mut receipt) = self.send(&driver, "browser_prepare", setup).await?;
            if !driver.foreground && needs_prompt_focus(&prep) {
                driver.check_focus(self.desktop).map_err(|reason| Refusal {
                    code: "background_unavailable".into(),
                    message: format!(
                        "The DevTools approval prompt needs this browser in front. {reason} Use computer, or ask the user to bring the browser forward."
                    ),
                })?;
                driver.focus_window(window.id).await?;
                focused_for_prompt = true;
                // Only setup may use foreground delivery under --allow-foreground.
                // Page actions keep the connection's original delivery mode.
                let setup = profile_args(anchor.clone(), true);
                (prep, receipt) = self.send(&driver, "browser_prepare", setup).await?;
            }
            accepted(&receipt, &prep)?;
            ensure!(
                prep["prepared"] == true,
                "Browser setup unavailable: {}",
                prep["message"]
            );
            ensure!(
                prep["prepared_pid"].is_null() || prep["prepared_pid"] == window.pid,
                "Browser process changed during setup. Check apps."
            );
            let same_window = prep["window_id"].is_null() || prep["window_id"] == window.id;
            if same_window && prep["target_id"].is_string() && prep["tabs"].is_array() {
                if let Ok(tabs) = serde_json::from_value::<Vec<Tab>>(prep["tabs"].take()) {
                    if !tabs.is_empty() {
                        let target_id = string(&prep["target_id"])?.into();
                        self.install_binding(driver, window.id, target_id, tabs, isolated)?;
                        return Ok(focused_for_prompt);
                    }
                }
            }
            (data, reply) = self.send(&driver, "get_browser_state", anchor).await?;
        }
        accepted(&reply, &data)?;
        ensure!(
            data["binding_quality"] == "exact",
            "Cannot prove the browser window. Check apps."
        );
        let tabs: Vec<Tab> = serde_json::from_value(data["tabs"].take())?;
        let target_id = string(&data["target_id"])?.into();
        self.install_binding(driver, window.id, target_id, tabs, isolated)?;
        Ok(focused_for_prompt)
    }

    pub(super) async fn refresh_tabs(&mut self) -> Result<()> {
        let result = self.refresh_binding().await;
        if result.is_err() {
            self.live.browser.detach();
        }
        result
    }

    async fn refresh_binding(&mut self) -> Result<()> {
        let binding = self.binding()?;
        let params = json!({"pid":binding.driver.target.pid,"window_id":binding.window_id,
            "refresh_target_id":binding.target_id});
        let (mut data, reply) = self
            .send(&binding.driver, "get_browser_state", params)
            .await?;
        accepted(&reply, &data)?;
        ensure!(
            data["target_id"] == binding.target_id && data["binding_quality"] == "exact",
            "Browser binding changed. Check apps."
        );
        let mut tabs: Vec<Tab> = serde_json::from_value(data["tabs"].take())?;
        let mut next = self.live.browser.next_id;
        let (selected, pinned) = update_tabs(
            &mut tabs,
            &binding.tabs,
            &mut next,
            &binding.tab_id,
            binding.pinned,
        )?;
        self.live.browser.next_id = next;
        let binding = self.live.browser.attached_mut()?;
        if selected != binding.tab_id {
            let reason = if tabs.iter().any(|t| t.id == binding.tab_id) {
                "Active tab changed"
            } else {
                "Selected tab closed"
            };
            self.log.push(format!("{reason}. Switched to {selected}."));
            binding.last_view = None;
        }
        binding.tab_id = selected;
        binding.tabs = tabs;
        binding.pinned = pinned;
        self.dirty_tabs = false;
        Ok(())
    }

    pub(super) async fn select_tab(&mut self, id: &str) -> Result<()> {
        if self.dirty_tabs {
            self.refresh_tabs().await?;
        }
        self.live.browser.attached_mut()?.select(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(id: &str, active: bool) -> Tab {
        Tab {
            id: String::new(),
            tab_id: id.into(),
            title: String::new(),
            url: String::new(),
            active: Some(active),
        }
    }

    #[test]
    fn tabs_follow_active_until_pinned_and_never_recycle_closed_aliases() {
        let mut counter = 0;
        let mut first = [tab("x", false), tab("y", true)];
        assert_eq!(
            update_tabs(&mut first, &[], &mut counter, "", false).unwrap(),
            ("t2".into(), false)
        );
        let mut reordered = [tab("y", false), tab("x", true)];
        assert_eq!(
            update_tabs(&mut reordered, &first, &mut counter, "t2", true).unwrap(),
            ("t2".into(), true)
        );
        assert_eq!(
            update_tabs(&mut reordered, &first, &mut counter, "t2", false).unwrap(),
            ("t1".into(), false)
        );
        let mut remaining = [tab("z", false), tab("x", true)];
        assert_eq!(
            update_tabs(&mut remaining, &reordered, &mut counter, "t2", true).unwrap(),
            ("t1".into(), false)
        );
        assert_eq!(remaining[0].id, "t3");
        assert!(update_tabs(&mut [], &remaining, &mut counter, "t1", true).is_err());
    }
}
