// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One attachment per live actor. Only a verified capability can be sent to
//! the registry. The short tab ids in observations are local aliases.

use super::*;
use crate::live::target::Target;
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

// The full registry can suggest launching an isolated copy of an Electron
// app. The packed tool only attaches to the window the actor selected.
fn needs_profile_setup(data: &Value) -> bool {
    let refusal = &data["refusal"];
    matches!(
        refusal["code"].as_str(),
        Some("browser_requires_setup" | "browser_consent_required")
    ) && refusal["detail"]["reason"] != "embedded_application_endpoint_closed"
}

// Full-registry refusals may recommend tools and arguments that the packed
// surface doesn't expose. Preserve all other messages and refusal codes.
fn packed_advice(refusal: &Value) -> Option<&'static str> {
    let detail = &refusal["detail"];
    match detail["reason"].as_str() {
        Some("embedded_application_endpoint_closed") => Some(
            "This Electron app has no DevTools endpoint. Use computer, or ask the user \
             to restart the app with --remote-debugging-port=0 before retrying.",
        ),
        Some("launch_grant_required") if detail["launch_grant"] == "existing-profile" => Some(
            "Use apps to select this browser and control it with computer. To allow profile \
             attachment, the host must restart the driver with --grant existing-profile.",
        ),
        _ if refusal["code"] == "background_unavailable"
            && detail["background_attach_requires"] == "browser_window_on_another_space" =>
        {
            Some(
                "Connecting may bring the browser forward for a consent prompt. Use computer, \
                 or ask the user to bring the browser to the front before retrying.",
            )
        }
        _ => None,
    }
}

fn accepted(reply: &ToolResult, data: &Value) -> Result<()> {
    if reply.is_error
        || matches!(data["status"].as_str(), Some("refused" | "partial"))
        || !data["refusal"].is_null()
    {
        let refusal = &data["refusal"];
        let reason = packed_advice(refusal)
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

// Only this preflight refusal proves that setup did nothing and needs
// the same browser in front. Never retry a consent or input failure.
fn needs_prompt_focus(data: &Value, pid: u32) -> bool {
    let refusal = &data["refusal"];
    let detail = &refusal["detail"];
    refusal["code"] == "background_unavailable"
        && detail["background_attach_requires"] == "browser_window_on_another_space"
        && detail["browser_pid"] == pid
        && detail["alternative_delivery_mode"] == "foreground"
        && detail["visible_effects"] == false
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

    pub(super) async fn page_call(&self, tool: &str, args: Value) -> Result<(Value, ToolResult)> {
        let (data, reply) = self.send(&self.binding()?.driver, tool, args).await?;
        accepted(&reply, &data)?;
        Ok((data, reply))
    }

    // Resolve a single window for the entire batch before dispatching steps.
    pub(super) async fn attach(&mut self, selector: Option<&request::Selector>) -> Result<()> {
        let window = match self.live.browser_window(selector).await {
            Ok(window) => window,
            Err(error) => {
                if selector.is_none() {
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

    // Returns whether setup already activated the requested window.
    async fn attach_window(&mut self, window: discovery::Window, explicit: bool) -> Result<bool> {
        if self.live.browser.attached().is_some_and(|b| {
            b.driver.target.pid == window.pid
                && b.window_id == window.id
                && b.driver.target.verify().is_ok()
        }) {
            match self.refresh_tabs().await {
                Ok(()) => return Ok(false),
                Err(e)
                    if matches!(
                        error_code(&e),
                        Some(
                            "browser_binding_stale"
                                | "browser_tab_not_found"
                                | "browser_wrong_target_refused"
                        )
                    ) =>
                {
                    self.log
                        .push("Previous binding expired. Reattaching before any steps.");
                }
                Err(e) => return Err(e),
            }
        }
        self.live.browser.detach();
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
            let setup = super::profile_args(anchor.clone(), driver.foreground);
            let (mut prep, mut receipt) = self.send(&driver, "browser_prepare", setup).await?;
            if !driver.foreground && needs_prompt_focus(&prep, window.pid) {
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
                let setup = super::profile_args(anchor.clone(), true);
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
            (data, reply) = self.send(&driver, "get_browser_state", anchor).await?;
        }
        accepted(&reply, &data)?;
        ensure!(
            data["binding_quality"] == "exact",
            "Cannot prove the browser window. Check apps."
        );
        let mut tabs: Vec<Tab> = serde_json::from_value(data["tabs"].take())?;
        let (tab_id, pinned) =
            update_tabs(&mut tabs, &[], &mut self.live.browser.next_id, "", false)?;
        self.live.browser.state = Attachment::Attached(Box::new(Binding {
            driver,
            window_id: window.id,
            target_id: string(&data["target_id"])?.into(),
            tabs,
            tab_id,
            pinned,
            last_view: None,
        }));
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

    #[test]
    fn only_a_matching_no_effects_preflight_can_trigger_automatic_focus() {
        let data = json!({"refusal":{
            "code":"background_unavailable",
            "detail":{"browser_pid":12,"visible_effects":false,"alternative_delivery_mode":"foreground",
                "background_attach_requires":"browser_window_on_another_space"}
        }});
        assert!(needs_prompt_focus(&data, 12));
        assert!(!needs_prompt_focus(&data, 13));
        for field in [
            "background_attach_requires",
            "browser_pid",
            "visible_effects",
            "alternative_delivery_mode",
        ] {
            let mut incomplete = data.clone();
            incomplete["refusal"]["detail"]
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(!needs_prompt_focus(&incomplete, 12));
        }
        let mut effect = data.clone();
        effect["refusal"]["detail"]["visible_effects"] = json!(true);
        assert!(!needs_prompt_focus(&effect, 12));
        let mut denied = data;
        denied["refusal"]["code"] = json!("browser_consent_required");
        assert!(!needs_prompt_focus(&denied, 12));
    }

    #[test]
    fn a_missing_helium_endpoint_preserves_setup_guidance_without_requesting_focus() {
        let message = "Enable remote debugging at helium://inspect/#remote-debugging";
        let data = json!({"refusal":{"code":"browser_requires_setup","message":message}});
        assert!(!needs_prompt_focus(&data, 12));
        assert_eq!(packed_advice(&data["refusal"]), None);
    }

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
    fn an_embedded_app_without_an_endpoint_cannot_use_existing_profile_setup() {
        let mut data = json!({"refusal":{
            "code":"browser_requires_setup",
            "detail":{"reason":"embedded_application_endpoint_closed"}
        }});
        assert!(!needs_profile_setup(&data));
        assert!(packed_advice(&data["refusal"])
            .unwrap()
            .contains("--remote-debugging-port=0"));
        data["refusal"]["detail"] = json!({"attachment":"needs_setup"});
        assert!(needs_profile_setup(&data));
        data["refusal"]["code"] = json!("browser_consent_required");
        assert!(needs_profile_setup(&data));
    }

    #[test]
    fn only_an_attach_foreground_refusal_suggests_bringing_the_browser_forward() {
        let mut refusal = json!({"code":"background_unavailable"});
        assert_eq!(packed_advice(&refusal), None);
        refusal["detail"] = json!({"background_attach_requires":"browser_window_on_another_space"});
        assert!(packed_advice(&refusal).unwrap().contains("computer"));
        refusal["code"] = json!("browser_requires_setup");
        assert_eq!(packed_advice(&refusal), None);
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
