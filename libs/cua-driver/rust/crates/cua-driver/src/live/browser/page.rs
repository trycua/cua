// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use cua_driver_core::browser::ScriptInput;

// Give JS the typed refs for queries. On the wire keep the outline and
// actionable index, without repeating all content rows or target metadata.
pub(super) fn render(value: &Value) -> String {
    let text = if let (Some(tree), Some(refs)) = (value["tree"].as_str(), value["refs"].as_array())
    {
        let mut text = format!("{} · {}", value["title"], value["url"]);
        if value["complete"] == false {
            text.push_str(" (partial, use snapshot({query:…}) to narrow)");
        }
        for r in refs {
            text.push_str(&format!(
                "\n[{}] {} {}",
                r["ref"].as_str().unwrap_or_default(),
                r["role"].as_str().unwrap_or_default(),
                r["name"]
            ));
        }
        format!("{text}\n{tree}")
    } else {
        value
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| value.to_string())
    };
    if let Some((end, _)) = text.char_indices().nth(12_000) {
        format!("{}… [truncated]", &text[..end])
    } else {
        text
    }
}

impl Host<'_> {
    pub(super) async fn snapshot(&mut self, opts: Option<&Value>) -> Result<Value> {
        let mut params = self.page()?.args()?;
        params["snapshot_format"] = json!("semantic_v2");
        let mut image = false;
        if let Some(opts) = opts {
            only(opts, &["query", "image", "format", "quality", "max_width"])?;
            if let Some(query) = opts.get("query") {
                params["query"] = json!(string(query)?);
            }
            if let Some(v) = opts.get("image") {
                image = v.as_bool().context("image must be boolean")?;
            }
            if image {
                Capture::parse(opts)?.apply(&mut params, true);
                params["include_screenshot"] = json!(true);
            } else {
                ensure!(
                    ["format", "quality", "max_width"]
                        .iter()
                        .all(|k| opts.get(k).is_none()),
                    "image options require image:true"
                );
            }
        }
        let (mut data, reply) = self.page_call("get_browser_state", params).await?;
        if image {
            let [frame] = reply.images.as_slice() else {
                bail!("no unique tab image")
            };
            ensure!(
                frame.data_base64.len() <= crate::live::MAX_FRAME_BYTES,
                "oversized tab image"
            );
            self.image =
                Some(json!({"type":"image","mimeType":frame.mime_type,"data":frame.data_base64}));
        }
        ensure!(
            data["outline"].is_string() && data["refs"].is_array(),
            "missing semantic snapshot"
        );
        Ok(
            json!({"title":data["page"]["title"],"url":data["page"]["url"],"tree":data["outline"].take(),
            "complete":data["snapshot"]["complete"], "refs":data["refs"].take(), "content":data["content_refs"].take()}),
        )
    }

    pub(super) async fn action(&mut self, op: &str, args: &Value) -> Result<Value> {
        let page = self.page()?;
        let mut params = page.args()?;
        let opts = &args["opts"];
        if !matches!(op, "goto" | "dialog") {
            params["ref"] = json!(string(&args["ref"])?);
        }
        let mut gesture = None;
        let tool = match op {
            "goto" => {
                params["url"] = json!(string(&args["url"])?);
                "browser_navigate"
            }
            "click" => {
                only(opts, &["button", "count", "modifiers"])?;
                params["delivery_mode"] = json!(self.delivery());
                let input = ScriptInput::click(opts)?;
                if let Some(action) = input.pointer_action() {
                    params["action"] = json!(action);
                    "browser_pointer"
                } else {
                    gesture = Some(input);
                    "browser_click"
                }
            }
            "hover" | "scroll" => {
                params["delivery_mode"] = json!(self.delivery());
                params["action"] = json!(op);
                if op == "scroll" {
                    let amount = args["amount"]
                        .as_i64()
                        .filter(|n| (1..=50).contains(n))
                        .context("amount must be 1 to 50")?
                        * 80;
                    let (axis, delta) = match string(&args["dir"])? {
                        "up" => ("delta_y", -amount),
                        "down" => ("delta_y", amount),
                        "left" => ("delta_x", -amount),
                        "right" => ("delta_x", amount),
                        _ => bail!("expected up, down, left or right"),
                    };
                    params[axis] = json!(delta);
                }
                "browser_pointer"
            }
            "type" => {
                only(opts, &["replace", "submit"])?;
                let mut text = string(&args["text"])?.to_owned();
                for key in ["submit", "replace"] {
                    ensure!(
                        opts.get(key).is_none_or(Value::is_boolean),
                        "{key} must be boolean"
                    );
                }
                if opts["submit"] == true {
                    text.push('\n');
                }
                params["text"] = json!(text);
                params["replace"] = json!(opts["replace"] == true);
                "browser_type"
            }
            "key" => {
                gesture = Some(ScriptInput::key(string(&args["combo"])?)?);
                params["text"] = json!("");
                "browser_type"
            }
            "select" => {
                let opt = &args["opt"];
                if opt.is_string() {
                    params["label"] = opt.clone();
                } else {
                    only(opt, &["label", "value"])?;
                    for key in ["label", "value"] {
                        if let Some(v) = opt.get(key) {
                            params[key] = json!(string(v)?);
                        }
                    }
                }
                "browser_select"
            }
            "upload" => {
                params["files"] = args["files"].clone();
                "browser_set_input_files"
            }
            "download" => {
                ensure!(
                    self.desktop.lists("browser_download"),
                    "browser_download is not enabled"
                );
                only(opts, &["destinationRoot", "timeoutMs"])?;
                let download = Download::new(params, opts)?;
                let request = download.request.clone();
                self.download = Some(download);
                return Ok(request);
            }
            "dialog" => {
                params["action"] = args["action"].clone();
                if args["action"] != "inspect" {
                    params["dialog_id"] = json!(page
                        .dialog
                        .as_deref()
                        .context("inspect the dialog before resolving it")?);
                    params["delivery_mode"] = json!(self.delivery());
                }
                if let Some(text) = args.get("promptText") {
                    params["prompt_text"] = json!(string(text)?);
                }
                "browser_dialog"
            }
            _ => bail!("unknown browser method"),
        };
        // An action on this process can change the native view too. CDP
        // pixels are never an input anchor for the packed computer tool.
        if page.driver.target.pid == self.live.driver.target.pid
            && self.live.ready().is_some()
            && args["action"] != "inspect"
        {
            self.live.clear_native().await;
            self.live.state = crate::live::State::Idle;
        }
        self.log.browser_step(tool);
        let call = self.page_call(tool, params);
        let (data, _) = match gesture {
            Some(input) => input.scope(call).await?,
            None => call.await?,
        };
        if op == "dialog" || data["dialog"]["present"] == true {
            let dialog = if op == "dialog" {
                &data
            } else {
                &data["dialog"]
            };
            self.live.browser.page.as_mut().unwrap().dialog = dialog["dialog_id"]
                .as_str()
                .filter(|_| dialog["present"] == true)
                .map(str::to_owned);
            return Ok(
                json!({"present":dialog["present"],"kind":dialog["kind"],"resolvable":dialog["resolvable"]}),
            );
        }
        Ok(Value::Null)
    }
}
