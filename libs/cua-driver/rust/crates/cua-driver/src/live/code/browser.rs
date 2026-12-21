// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Keep the browser capability namespace on the transport. A script can
//! select a tab from this window, never supply target/session IDs, approval
//! evidence, a debugger address, or change the host's delivery mode.

use super::*;
use cua_driver_core::browser::{types::BrowserProcessRole, BrowserClassification};
use cua_driver_core::{batch_tools::locate::query_rows, browser::ScriptInput};
use observation::rows;

/// This describes a supported operation, never evidence of consent or a
/// reachable endpoint. The only tab hint here is the public window title.
pub(super) fn hint(class: &BrowserClassification, title: Option<&str>, attached: bool) -> Value {
    let cdp = if attached {
        "attached"
    } else if class.supports_cdp
        && matches!(
            class.process_role,
            BrowserProcessRole::StandaloneConsumer | BrowserProcessRole::EmbeddedApplication
        )
    {
        "attach"
    } else {
        "unavailable"
    };
    let mut value = json!({"engine":class.engine, "product":class.product_kind,"cdp":cdp});
    if let Some(title) = title.filter(|t| !t.is_empty()) {
        value["activeTabHint"] = json!(title);
    }
    value
}

#[derive(Clone)]
struct Tabs {
    target: String,
    list: Vec<Value>,
}

impl Tabs {
    fn read(data: &Value) -> Result<Self> {
        ensure!(data["mode"] == "bind", "browser binding unavailable");
        let list = data["tabs"].as_array().context("missing tab list")?.iter()
            .map(|t| json!({"id":t["tab_id"],"title":t["title"],"url":t["url"],"active":t["active"]})).collect();
        Ok(Self {
            target: string(&data["target_id"])?.into(),
            list,
        })
    }

    fn active(&self) -> Option<&str> {
        if let [tab] = &self.list[..] {
            return tab["id"].as_str();
        }
        let mut active = self.list.iter().filter(|t| t["active"] == true);
        let tab = active.next()?;
        if active.next().is_some() {
            return None;
        }
        tab["id"].as_str()
    }
}

#[derive(Clone)]
pub(super) struct Binding {
    // Listing tabs mints new IDs. Keep the original selection pinned,
    // even if another tab has since become active.
    tabs: Tabs,
    selected: Option<(String, String)>,
    dialog: Option<String>,
    previous: Option<(String, String)>,
}

impl Binding {
    fn new(tabs: Tabs) -> Self {
        let selected = tabs.active().map(|tab| (tabs.target.clone(), tab.into()));
        Self {
            tabs,
            selected,
            dialog: None,
            previous: None,
        }
    }

    pub(super) fn choices(&self) -> Option<Value> {
        self.selected.is_none().then(|| json!(self.tabs.list))
    }

    fn args(&self) -> Result<Value> {
        let (target, tab) = self
            .selected
            .as_ref()
            .context("choose a tab with tab(id) from tabs() first")?;
        Ok(json!({"target_id":target,"tab_id":tab}))
    }
}

pub(super) fn dom_input(op: &str, args: &[Value]) -> bool {
    let t = match op {
        "type" | "key" => arg(args, 1),
        "click" | "hover" | "scroll" | "drag" | "set" => arg(args, 0),
        _ => return false,
    };
    t.is_string() || (t.is_object() && t["native"] != true)
}

// The registry publishes input receipts as ActionResult (effect/error).
// Setup and reads still use the browser's own status/refusal envelope.
// Neither refusal needs to set the MCP transport error bit.
fn refused(data: &Value) -> bool {
    matches!(data["status"].as_str(), Some("refused" | "partial"))
        || !data["refusal"].is_null()
        || (data.get("effect").is_some() && !crate::live::dispatched(true, data))
}

fn accepted(result: &ToolResult, data: &Value) -> Result<()> {
    if result.is_error || refused(data) {
        let code = data["error"]["code"]
            .as_str()
            .or_else(|| data["refusal"]["code"].as_str())
            .or_else(|| data["effect"].as_str())
            .unwrap_or("browser operation failed");
        // SDK recovery advice may name tools outside the script catalog.
        if code == "browser_ref_stale" {
            bail!("{code}: call snapshot() for new DOM refs or use a {{role, name}} locator.")
        }
        let text = result.text.chars().take(600).collect::<String>();
        if text.contains(code) {
            bail!("{text}")
        }
        bail!("{code}: {text}")
    }
    Ok(())
}

fn isolated_pid(receipt: &Value, original: u32) -> Result<u64> {
    ensure!(
        receipt["action"] == "launched_isolated_browser",
        "browser did not launch an isolated profile"
    );
    receipt["prepared_pid"]
        .as_u64()
        .filter(|&pid| pid != 0 && pid != u64::from(original))
        .context("missing distinct isolated browser PID")
}

fn elements(data: &Value) -> Vec<Value> {
    ["refs","content_refs"].into_iter().flat_map(|k| data[k].as_array().into_iter().flatten()
        .map(move |r| json!({"ref":r["ref"],"role":r["role"],"label":r["name"],"value":r["value"],"content":k=="content_refs"}))).collect()
}

fn resolve_ref(t: &Value, elements: &[Value]) -> Result<String> {
    if let Some(reference) = t.as_str() {
        return Ok(reference.to_owned());
    }
    ensure!(
        t.is_object() && t["native"] != true,
        "expected DOM ref or locator"
    );
    ensure!(
        ["role", "name", "text"]
            .iter()
            .any(|k| t[k].as_str().is_some_and(|s| !s.is_empty())),
        "empty DOM locator"
    );
    // Content refs are useful for reading, but are never input targets.
    let actions = elements.partition_point(|e| e["content"] != true);
    let found = query_rows(&elements[..actions], "", t).map_err(anyhow::Error::msg)?;
    let [row] = found.as_slice() else {
        bail!(
            "{} DOM matches, use a more precise locator, nth or a ref",
            found.len()
        )
    };
    Ok(string(&row["ref"])?.to_owned())
}

impl Host<'_> {
    fn binding(&self, i: usize) -> Result<&Binding> {
        self.handles[i]
            .browser
            .as_ref()
            .context("call attach() first")
    }

    fn binding_mut(&mut self, i: usize) -> &mut Binding {
        self.handles[i].browser.as_mut().expect("attached window")
    }

    async fn browser_send(&self, tool: &str, mut args: Value) -> Result<ToolResult> {
        // Browser authorization and cleanup both use the transport's
        // session, including tools that require an explicit public label.
        let session = self
            .driver()
            .transport
            .as_deref()
            .context("missing desktop transport")?;
        args["session"] = json!(session);
        call(self.driver(), tool, args).await
    }

    async fn browser_call(&self, tool: &str, args: Value) -> Result<(Value, ToolResult)> {
        let result = self.browser_send(tool, args).await?;
        let data = structured(&result).unwrap_or_default();
        accepted(&result, &data)?;
        ensure!(data.is_object(), "browser returned no receipt");
        Ok((data, result))
    }

    fn anchor(&self, i: usize) -> Value {
        json!({"pid":self.driver().target.pid,"window_id":self.handles[i].id})
    }

    async fn list_tabs(&self, i: usize) -> Result<Tabs> {
        Tabs::read(
            &self
                .browser_call("get_browser_state", self.anchor(i))
                .await?
                .0,
        )
    }

    pub(super) async fn attach(&mut self, mut i: usize, opts: &Value) -> Result<Value> {
        ensure!(
            self.desktop.lists("get_browser_state"),
            "browser access is not enabled"
        );
        let mut setup = self.anchor(i);
        let mut bound = None;
        if let Some(profile) = opts.get("profile") {
            ensure!(opts.get("strategy").is_none(), "choose profile or strategy");
            ensure!(
                self.driver().foreground && !self.live.scoped,
                "isolated launch requires --foreground"
            );
            // A PID allows browser_prepare to reuse its existing endpoint.
            // An explicit isolated profile must instead use the attested
            // system browser and return a distinct driver-owned process.
            setup = json!({"profile":profile,"allow_launch":true});
        } else {
            if let Some(strategy) = opts.get("strategy") {
                ensure!(
                    strategy == "existing_profile",
                    "unknown attachment strategy"
                );
            } else {
                // Binding an available endpoint is read-only. Only a setup or
                // consent refusal justifies asking browser_prepare to attach.
                let reply = self
                    .browser_send("get_browser_state", setup.clone())
                    .await?;
                let data = structured(&reply).unwrap_or_default();
                if !matches!(
                    data["refusal"]["code"].as_str(),
                    Some("browser_requires_setup" | "browser_consent_required")
                ) {
                    accepted(&reply, &data)?;
                    bound = Some(Tabs::read(&data)?);
                }
            }
            setup["strategy"] = json!({"kind":"existing_profile"});
            setup["delivery_mode"] = json!(self.delivery());
        }
        let tabs = if let Some(tabs) = bound {
            tabs
        } else {
            ensure!(
                self.desktop.lists("browser_prepare"),
                "browser setup is not enabled"
            );
            let (data, _) = self.browser_call("browser_prepare", setup).await?;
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
            let original = self.driver().target.pid;
            if opts.get("profile").is_some() {
                let pid = isolated_pid(&data, original)?;
                let window = self.launched(pid).await?;
                i = self.handles.len();
                self.bind(window).await?;
            } else {
                ensure!(
                    data["prepared_pid"]
                        .as_u64()
                        .is_none_or(|pid| pid == u64::from(original)),
                    "browser process changed, select it explicitly"
                );
            }
            self.list_tabs(i).await?
        };
        self.handles[i].browser = Some(Binding::new(tabs));
        self.native = false;
        Ok(self.handles[i].info(i))
    }

    async fn read_page(&mut self, i: usize, opts: &Options) -> Result<(Value, Option<Value>)> {
        let mut args = self.binding(i)?.args()?;
        args["include_snapshot"] = json!(opts.tree);
        if opts.tree {
            args["snapshot_format"] = json!("semantic_v2");
            if let Some(query) = &opts.query {
                args["query"] = json!(query)
            }
        }
        args["include_screenshot"] = json!(opts.image == Some(true));
        if opts.image == Some(true) {
            opts.capture.apply(&mut args, true)
        }
        let (data, reply) = self.browser_call("get_browser_state", args).await?;
        // CDP viewport pixels never authorize window-relative input.
        self.view = None;
        self.handles[i].epoch = None;
        if let State::Ready(pair) = std::mem::replace(&mut self.live.state, State::Idle) {
            pair.1.close().await;
        }
        let frame = if opts.image == Some(true) {
            let [image] = reply.images.as_slice() else {
                bail!("no tab image")
            };
            ensure!(
                image.data_base64.len() <= crate::live::MAX_FRAME_BYTES,
                "oversized tab image"
            );
            Some(json!({"type":"image","mimeType":image.mime_type,"data":image.data_base64}))
        } else {
            None
        };
        Ok((data, frame))
    }

    pub(super) async fn page_snapshot(&mut self, i: usize, opts: &Options) -> Result<Observation> {
        let (data, frame) = self.read_page(i, opts).await?;
        self.page_observation(i, opts, data, frame)
    }

    fn page_observation(
        &mut self,
        i: usize,
        opts: &Options,
        data: Value,
        frame: Option<Value>,
    ) -> Result<Observation> {
        let mut snapshot = json!({"window_id":self.handles[i].id,"rows":rows(&elements(&data))});
        let mut header = String::from("CDP page · use refs");
        if opts.tree {
            let id = string(&data["snapshot"]["id"])?;
            let tree = string(&data["outline"])?;
            snapshot["id"] = json!(id);
            snapshot["url"] = data["page"]["url"].clone();
            let prior = self
                .binding_mut(i)
                .previous
                .replace((id.to_owned(), tree.to_owned()));
            let diff = prior
                .filter(|(key, _)| {
                    opts.since
                        .as_ref()
                        .is_some_and(|v| v == key || v == "latest")
                })
                .and_then(|(_, outline)| {
                    cua_driver_core::window_state_view::outline_diff(&outline, tree)
                });
            snapshot["tree"] = json!(diff.as_deref().unwrap_or(tree));
            // The semantic outline is display text. Only registry-minted
            // action refs may be copied into the actionable index.
            let refs = data["refs"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|r| {
                    format!(
                        "[{}] {} {}",
                        r["ref"].as_str().unwrap_or(""),
                        r["role"].as_str().unwrap_or(""),
                        r["name"]
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            header.push_str(&format!(
                " · {id} · {} · {}",
                data["page"]["title"], data["page"]["url"]
            ));
            if data["snapshot"]["complete"] == false {
                header.push_str(" (partial tree)")
            }
            if !refs.is_empty() {
                header.push('\n');
                header.push_str(&clip(&refs));
            }
        }
        Ok(Observation {
            snapshot,
            frame,
            capture: opts.capture,
            header,
        })
    }

    async fn page_elements(&mut self, i: usize) -> Result<Vec<Value>> {
        let (data, _) = self.read_page(i, &Options::default()).await?;
        Ok(elements(&data))
    }

    pub(super) async fn page_query(&mut self, i: usize, t: &Value) -> Result<Vec<Value>> {
        // Publish this exact read. A second DOM read would invalidate the
        // refs just returned and a screenshot adds nothing to the query.
        let opts = Options::default();
        let (data, frame) = self.read_page(i, &opts).await?;
        let found = query_rows(&elements(&data), "", t).map_err(anyhow::Error::msg)?;
        self.observation = Some(self.page_observation(i, &opts, data, frame)?);
        Ok(found)
    }

    pub(super) async fn page(&mut self, i: usize, op: &str, args: &[Value]) -> Result<Value> {
        let a = arg(args, 0);
        let b = arg(args, 1);
        let c = arg(args, 2);
        self.binding(i)?;
        if op == "tabs" {
            let tabs = self.list_tabs(i).await?;
            let list = json!(tabs.list);
            self.binding_mut(i).tabs = tabs;
            return Ok(list);
        }
        if op == "tab" {
            let tab = string(a)?;
            let mut window = self.handles[i].clone();
            let binding = window.browser.as_mut().unwrap();
            ensure!(
                binding.tabs.list.iter().any(|t| t["id"] == tab),
                "unknown tab, refresh tabs()"
            );
            binding.selected = Some((binding.tabs.target.clone(), tab.into()));
            binding.previous = None;
            binding.dialog = None;
            let next = self.handles.len();
            self.handles.push(window);
            self.use_window(next).await?;
            return Ok(self.handles[next].info(next));
        }
        let mut params = self.binding(i)?.args()?;
        if !matches!(op, "goto" | "dialog") {
            let t = if matches!(op, "type" | "key") { b } else { a };
            if op == "drag" {
                ensure!(
                    a.is_string() == b.is_string(),
                    "use two refs or two locators for drag"
                );
            }
            let elements = if t.is_object() {
                self.page_elements(i).await?
            } else {
                vec![]
            };
            params["ref"] = json!(resolve_ref(t, &elements)?);
            if op == "drag" {
                params["destination_ref"] = json!(resolve_ref(b, &elements)?)
            }
        }
        let mut gesture = None;
        let tool = match op {
            "goto" => {
                params["url"] = a.clone();
                "browser_navigate"
            }
            "click" => {
                params["delivery_mode"] = json!(self.delivery());
                let input = ScriptInput::click(b)?;
                if let Some(action) = input.pointer_action() {
                    params["action"] = json!(action);
                    "browser_pointer"
                } else {
                    gesture = Some(input);
                    "browser_click"
                }
            }
            "drag" | "hover" | "scroll" => {
                params["delivery_mode"] = json!(self.delivery());
                params["action"] = json!(op);
                if op == "scroll" {
                    let amount = native::amount(b, c)? as i64 * 80;
                    let (key, delta) = match b.as_str().unwrap() {
                        "up" => ("delta_y", -amount),
                        "down" => ("delta_y", amount),
                        "left" => ("delta_x", -amount),
                        _ => ("delta_x", amount),
                    };
                    params[key] = json!(delta);
                }
                "browser_pointer"
            }
            "type" | "set" | "key" => {
                let mut text = match op {
                    "key" => {
                        gesture = Some(ScriptInput::key(string(a)?)?);
                        String::new()
                    }
                    "set" => string(b)?.to_owned(),
                    _ => string(a)?.to_owned(),
                };
                if op == "type" && c["submit"] == true {
                    text.push('\n')
                }
                params["text"] = json!(text);
                params["replace"] = json!(op == "set" || (op == "type" && c["replace"] == true));
                "browser_type"
            }
            "select" => {
                if b.is_string() {
                    params["label"] = b.clone()
                } else {
                    for key in ["label", "value"] {
                        if let Some(v) = b.get(key) {
                            params[key] = v.clone()
                        }
                    }
                }
                "browser_select"
            }
            "upload" => {
                params["files"] = b.clone();
                "browser_set_input_files"
            }
            "download" => {
                ensure!(
                    self.desktop.lists("browser_download"),
                    "browser_download is not enabled"
                );
                let download = Download::new(params, b)?;
                let request = download.request.clone();
                self.download = Some(download);
                return Ok(request);
            }
            "dialog" => {
                params["action"] = a.clone();
                if a != "inspect" {
                    params["dialog_id"] = json!(self
                        .binding(i)?
                        .dialog
                        .as_deref()
                        .context("inspect the dialog before resolving it")?);
                    params["delivery_mode"] = json!(self.delivery());
                }
                if !b.is_null() {
                    params["prompt_text"] = b.clone()
                }
                "browser_dialog"
            }
            _ => bail!("unknown browser action {op}"),
        };
        self.log.browser_step(tool);
        let call = self.browser_call(tool, params);
        let (mut data, _) = match gesture {
            Some(input) => input.scope(call).await?,
            None => call.await?,
        };
        self.view = None;
        if op == "dialog" || data["dialog"]["present"] == true {
            let dialog = if op == "dialog" {
                &data
            } else {
                &data["dialog"]
            };
            self.binding_mut(i).dialog = dialog["dialog_id"]
                .as_str()
                .filter(|_| dialog["present"] == true)
                .map(str::to_owned);
            self.native = self.binding(i)?.dialog.is_some();
        }
        if op == "dialog" {
            if let Some(object) = data.as_object_mut() {
                for key in ["target_id", "tab_id", "dialog_id"] {
                    object.remove(key);
                }
            }
            Ok(data)
        } else {
            Ok(Value::Null)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_only_advertises_a_supported_cdp_operation() {
        use cua_driver_core::browser::{BrowserEngineFamily, BrowserProduct};
        let mut class = BrowserClassification {
            is_browser: true,
            engine: BrowserEngineFamily::Chromium,
            product_kind: BrowserProduct::GoogleChrome,
            product: None,
            channel: None,
            process_role: BrowserProcessRole::StandaloneConsumer,
            supports_cdp: true,
        };
        assert_eq!(
            hint(&class, Some("Visible"), false),
            json!({"engine":"chromium","product":"google_chrome","cdp":"attach","activeTabHint":"Visible"})
        );
        assert_eq!(hint(&class, None, true)["cdp"], "attached");
        class.process_role = BrowserProcessRole::Helper;
        assert_eq!(hint(&class, None, false)["cdp"], "unavailable");
        class.process_role = BrowserProcessRole::StandaloneConsumer;
        class.supports_cdp = false;
        assert_eq!(hint(&class, None, false)["cdp"], "unavailable");
        assert!(hint(&class, None, false).get("activeTabHint").is_none());
    }

    #[test]
    fn typed_browser_failures_stop_the_script_even_without_an_mcp_error() {
        for receipt in [
            json!({"status":"refused"}),
            json!({"refusal":{"code":"browser_consent_required"}}),
            json!({"effect":"refused","error":{"code":"browser_ref_stale"}}),
            json!({"effect":"suspected_noop"}),
            json!({"effect":"partial","delivery":{"delivered_count":1}}),
        ] {
            assert!(refused(&receipt), "{receipt}");
        }
        assert!(!refused(&json!({"status":"ok","refusal":null})));
        assert!(!refused(&json!({"effect":"confirmed"})));
        assert!(!refused(&json!({"effect":"unverifiable"})));
    }

    #[test]
    fn isolated_profiles_require_a_distinct_driver_owned_launch() {
        let mut data = json!({"action":"launched_isolated_browser","prepared_pid":43});
        assert_eq!(isolated_pid(&data, 42).unwrap(), 43);
        assert!(isolated_pid(&data, 43).is_err());
        data["action"] = json!("existing_endpoint");
        assert!(isolated_pid(&data, 42).is_err());
        assert!(isolated_pid(&json!({"action":"launched_isolated_browser"}), 42).is_err());
    }

    #[test]
    fn only_dom_targets_on_page_operations_are_routed_to_cdp() {
        for target in [
            json!(4),
            json!([4, 5]),
            json!({"name":"Address","native":true}),
            Value::Null,
        ] {
            assert!(!dom_input("click", std::slice::from_ref(&target)));
            assert!(!dom_input("key", &[json!("ctrl+l"), target]));
        }
        assert!(dom_input("type", &[json!("hi"), json!({"role":"textbox"})]));
        assert!(dom_input("click", &[json!("p123:4")]));
        assert!(!dom_input("type", &[json!("hi")]));
        assert!(!dom_input("menu", &[json!(["File", "Close"])]));
    }

    #[test]
    fn no_ambiguous_tab_or_implicit_tab_switch() {
        let mut data =
            json!({"target_id":"T","mode":"bind","tabs":[{"tab_id":"A"},{"tab_id":"B"}]});
        let tabs = Tabs::read(&data).unwrap();
        assert!(Binding::new(tabs).args().is_err());
        data["tabs"][0]["active"] = json!(true);
        let mut binding = Binding::new(Tabs::read(&data).unwrap());
        data["target_id"] = json!("new");
        data["tabs"][0]["active"] = json!(false);
        data["tabs"][1]["active"] = json!(true);
        binding.tabs = Tabs::read(&data).unwrap();
        assert_eq!(
            binding.args().unwrap(),
            json!({"target_id":"T","tab_id":"A"})
        );
    }

    #[test]
    fn dom_locators_match_fresh_rows_and_ambiguity_fails_closed() {
        let rows = elements(&json!({"refs":[
            {"ref":"p4:1","role":"button","name":"Add"},
            {"ref":"p4:2","role":"button","name":"Add"}
        ]}));
        assert!(resolve_ref(&json!({"name":"Add"}), &rows).is_err());
        assert!(resolve_ref(&json!({"name":"Add","native":true}), &rows).is_err());
        assert_eq!(
            resolve_ref(&json!({"role":"Button","name":"add","nth":1}), &rows).unwrap(),
            "p4:2"
        );
        assert_eq!(resolve_ref(&json!("p3:2"), &rows).unwrap(), "p3:2");
    }
}
