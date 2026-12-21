// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::{
    discovery::{choose, Window},
    *,
};
use crate::live::target::Target;
use std::sync::Arc;

struct Tabs {
    target: String,
    list: Vec<Value>,
}

impl Tabs {
    fn read(data: &Value) -> Result<Self> {
        ensure!(data["mode"] == "bind", "browser binding unavailable");
        let list = data["tabs"].as_array().context("missing tabs")?.iter().map(|t|
            json!({"id":t["tab_id"],"title":t["title"],"url":t["url"],"active":t["active"]})).collect();
        Ok(Self {
            target: string(&data["target_id"])?.into(),
            list,
        })
    }

    fn active(&self) -> Option<&str> {
        if let [tab] = self.list.as_slice() {
            return tab["id"].as_str();
        }
        let mut active = self.list.iter().filter(|t| t["active"] == true);
        let first = active.next()?;
        if active.next().is_some() {
            return None;
        }
        first["id"].as_str()
    }
}

pub(super) struct Page {
    pub driver: Driver,
    pub window: u64,
    tabs: Tabs,
    // Listing tabs mints new ids. Keep the user's original pair pinned
    // until an explicit tab(id), even if the active tab changed.
    pub selected: Option<(String, String)>,
    pub dialog: Option<String>,
}

impl Page {
    pub fn choices(&self) -> Value {
        if self.selected.is_none() {
            json!({"tabs":self.tabs.list})
        } else {
            json!({})
        }
    }

    pub fn args(&self) -> Result<Value> {
        let (target, tab) = self
            .selected
            .as_ref()
            .context("Choose a tab with tab(id) from tabs()")?;
        Ok(json!({"target_id":target,"tab_id":tab}))
    }
}

// Input uses ActionResult. Setup and reads use the browser refusal
// envelope. Neither requires an MCP transport error to signal refusal.
fn accepted(reply: &ToolResult, data: &Value) -> Result<()> {
    if reply.is_error
        || matches!(data["status"].as_str(), Some("refused" | "partial"))
        || !data["refusal"].is_null()
        || (data.get("effect").is_some() && !crate::live::dispatched(true, data))
    {
        let code = data["error"]["code"]
            .as_str()
            .or_else(|| data["refusal"]["code"].as_str())
            .or_else(|| data["effect"].as_str())
            .unwrap_or("browser operation failed");
        if code == "browser_ref_stale" {
            bail!("{code}: use snapshot() for new DOM refs or use a {{role,name}} locator")
        }
        let detail = reply.text.chars().take(600).collect::<String>();
        bail!("{code}: {detail}");
    }
    ensure!(data.is_object(), "browser returned no receipt");
    Ok(())
}

fn launch_args(name: &str, opts: &Value) -> Result<Value> {
    only(opts, &["urls"])?;
    ensure!(!name.trim().is_empty(), "empty browser name");
    let mut launch = json!({"name":name});
    if let Some(urls) = opts.get("urls") {
        for entry in urls.as_array().context("expected an array of URLs")? {
            let url = string(entry)?;
            ensure!(
                url.starts_with("http://") || url.starts_with("https://") || url == "about:blank",
                "expected an HTTP(S) URL or about:blank"
            );
        }
        // The Linux urls-only path uses xdg-open and returns no browser PID.
        let key = if cfg!(target_os = "linux") {
            "additional_arguments"
        } else {
            "urls"
        };
        launch[key] = urls.clone();
    }
    Ok(launch)
}

impl Host<'_> {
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
        mut params: Value,
    ) -> Result<(Value, ToolResult)> {
        ensure!(
            self.desktop.lists(tool),
            "{tool} is not enabled by the host"
        );
        params["session"] = json!(self.desktop.transport());
        // An isolated launch has no existing process to verify. The core
        // attests the installation and owns the resulting process lifetime.
        let reply = if tool == "browser_prepare" && params.get("profile").is_some() {
            invoke(driver, tool, params).await?
        } else {
            call(driver, tool, params).await?
        };
        Ok((structured(&reply).unwrap_or_default(), reply))
    }

    pub(super) async fn page_call(&self, tool: &str, params: Value) -> Result<(Value, ToolResult)> {
        let (data, reply) = self.send(&self.page()?.driver, tool, params).await?;
        accepted(&reply, &data)?;
        Ok((data, reply))
    }

    async fn launched(&self, pid: &Value) -> Result<Window> {
        ensure!(
            pid.as_u64().is_some_and(|n| n > 0),
            "No launched PID. Use browser.list()"
        );
        for delay in [0, 100, 250, 500, 1000, 2000] {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            let windows = self.live.browser_windows().await?;
            if windows.iter().any(|w| w.pid == *pid) {
                return choose(windows, pid);
            }
        }
        bail!("No visible browser window for launched PID {pid}. Use browser.list()")
    }

    async fn prepare(&mut self, driver: &Driver, params: Value) -> Result<Value> {
        let (data, reply) = self.send(driver, "browser_prepare", params).await?;
        accepted(&reply, &data)?;
        let effects: Vec<_> = data["side_effects"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(k, v)| (*v == true).then_some(k.as_str()))
            .collect();
        if !effects.is_empty() {
            self.log
                .push(format!("Browser setup: {}", effects.join(", ")));
        }
        ensure!(
            data["prepared"] == true,
            "browser setup unavailable: {}",
            data["message"]
        );
        Ok(data)
    }

    pub(super) async fn attach(&mut self, op: &str, args: &Value) -> Result<Value> {
        ensure!(
            self.desktop.lists("get_browser_state"),
            "browser access is not enabled"
        );
        let opts = &args["opts"];
        let mut driver = self.live.driver.clone();
        let window = if op == "launch" {
            ensure!(
                self.desktop.lists("launch_app"),
                "launch_app is not enabled by the host"
            );
            let launch = launch_args(string(&args["name"])?, opts)?;
            let reply = invoke(&driver, "launch_app", launch).await?;
            ensure!(!reply.is_error, "launch failed: {}", reply.text);
            self.launched(&structured(&reply)?["pid"]).await?
        } else if let Some(profile) = opts.get("profile") {
            only(opts, &["profile"])?;
            only(profile, &["mode", "name"])?;
            ensure!(driver.foreground, "isolated launch requires --foreground");
            let original = if args["ref"].is_null() {
                None
            } else {
                Some(choose(self.live.browser_windows().await?, &args["ref"])?.pid)
            };
            let data = self
                .prepare(&driver, json!({"profile":profile, "allow_launch":true}))
                .await?;
            ensure!(
                data["action"] == "launched_isolated_browser"
                    && original.is_none_or(|pid| data["prepared_pid"] != pid),
                "expected a distinct driver-owned browser"
            );
            self.launched(&data["prepared_pid"]).await?
        } else {
            only(opts, &["strategy"])?;
            ensure!(
                opts.get("strategy").is_none_or(|s| s == "existing_profile"),
                "unknown attachment strategy"
            );
            choose(self.live.browser_windows().await?, &args["ref"])?
        };
        driver.target = Arc::new(Target::select(window.pid)?);
        let anchor = json!({"pid":window.pid,"window_id":window.id});
        let mut bound = None;
        if opts.get("strategy").is_none() {
            let (data, reply) = self
                .send(&driver, "get_browser_state", anchor.clone())
                .await?;
            if opts.get("profile").is_some()
                || !matches!(
                    data["refusal"]["code"].as_str(),
                    Some("browser_requires_setup" | "browser_consent_required")
                )
            {
                accepted(&reply, &data)?;
                bound = Some(Tabs::read(&data)?);
            }
        }
        let tabs = if let Some(tabs) = bound {
            tabs
        } else {
            let mut setup = anchor.clone();
            setup["strategy"] = json!({"kind":"existing_profile"});
            setup["delivery_mode"] = json!(self.delivery());
            let data = self.prepare(&driver, setup).await?;
            ensure!(
                data["prepared_pid"].is_null() || data["prepared_pid"] == window.pid,
                "Browser PID changed. Attach again"
            );
            let (data, reply) = self.send(&driver, "get_browser_state", anchor).await?;
            accepted(&reply, &data)?;
            Tabs::read(&data)?
        };
        let selected = tabs.active().map(|id| (tabs.target.clone(), id.to_owned()));
        let page = Page {
            driver,
            window: window.id,
            tabs,
            selected,
            dialog: None,
        };
        let choices = page.choices();
        self.live.browser.page = Some(page);
        Ok(choices)
    }

    pub(super) async fn tabs(&mut self, op: &str, args: &Value) -> Result<Value> {
        let page = self.page()?;
        if op == "tabs" {
            let params = json!({"pid":page.driver.target.pid,"window_id":page.window});
            let (data, _) = self.page_call("get_browser_state", params).await?;
            let tabs = Tabs::read(&data)?;
            let result = json!(tabs.list);
            self.live.browser.page.as_mut().unwrap().tabs = tabs;
            return Ok(result);
        }
        let id = string(&args["id"])?;
        ensure!(
            page.tabs.list.iter().any(|tab| tab["id"] == id),
            "unknown tab, refresh tabs()"
        );
        let page = self.live.browser.page.as_mut().unwrap();
        page.selected = Some((page.tabs.target.clone(), id.into()));
        page.dialog = None;
        Ok(Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_select_a_single_or_uniquely_active_tab() {
        let mut data = json!({"target_id":"browser","mode":"bind","tabs":[
            {"tab_id":"one","active":true},{"tab_id":"two","active":true}
        ]});
        assert_eq!(Tabs::read(&data).unwrap().active(), None);
        data["tabs"][0]["active"] = json!(false);
        assert_eq!(Tabs::read(&data).unwrap().active(), Some("two"));
        data["tabs"][1]["active"] = json!(false);
        assert_eq!(Tabs::read(&data).unwrap().active(), None);
        data["tabs"].as_array_mut().unwrap().pop();
        assert_eq!(Tabs::read(&data).unwrap().active(), Some("one"));
    }

    #[test]
    fn launch_accepts_urls_and_never_raw_browser_arguments() {
        let urls = json!(["https://example.test/", "about:blank"]);
        let key = if cfg!(target_os = "linux") {
            "additional_arguments"
        } else {
            "urls"
        };
        assert_eq!(
            launch_args("Chrome", &json!({"urls":urls})).unwrap()[key],
            urls
        );
        for opts in [
            json!({"additional_arguments":["--version"]}),
            json!({"urls":["--version"]}),
            json!({"urls":["file:///tmp/index.html"]}),
            json!({"urls":"https://example.test/"}),
        ] {
            assert!(launch_args("Chrome", &opts).is_err());
        }
    }
}
