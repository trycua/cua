// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use crate::live::{camera::Capture, check_surface, context, program, stable, window_image, Camera};
use cua_driver_core::batch_tools::locate::query_rows;
use tokio::time::Instant;

#[derive(Clone)]
pub(super) struct Options {
    pub capture: Capture,
    pub native: bool,
    pub tree: bool,
    pub image: Option<bool>,
    pub query: Option<String>,
    pub since: Option<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            capture: Capture::default(),
            native: false,
            tree: true,
            image: None,
            query: None,
            since: None,
        }
    }
}

impl Options {
    pub fn parse(args: &Value) -> Result<Self> {
        let mut options = Self::default();
        if args.is_null() {
            return Ok(options);
        }
        ensure!(args.is_object(), "snapshot needs an options object");
        let boolean = |key: &str, default| {
            args.get(key)
                .map_or(Ok(default), |v| v.as_bool().context("expected boolean"))
        };
        options.native = boolean("native", false)?;
        options.tree = boolean("tree", true)?;
        options.capture = Capture::parse(args)?;
        let encoding = ["format", "quality", "max_width"]
            .iter()
            .any(|k| args.get(k).is_some());
        options.image = if args.get("image").is_some() || !options.tree || encoding {
            Some(boolean("image", true)?)
        } else {
            None
        };
        ensure!(
            !encoding || options.image != Some(false),
            "image options require an image"
        );
        options.query = args
            .get("query")
            .map(string)
            .transpose()?
            .map(str::to_owned);
        options.since = args
            .get("since")
            .map(string)
            .transpose()?
            .map(str::to_owned);
        ensure!(
            options.image == Some(true) || options.tree,
            "snapshot needs image or tree"
        );
        ensure!(
            options.tree || (options.query.is_none() && options.since.is_none()),
            "query and since require a tree"
        );
        Ok(options)
    }
}

pub(super) struct Observation {
    pub snapshot: Value,
    pub frame: Option<Value>,
    pub capture: Capture,
    pub header: String,
}

impl Observation {
    pub async fn publish(self, log: &mut Journal) -> Result<()> {
        let tree = self.snapshot["tree"].as_str().unwrap_or("");
        log.push(format!("{}\n{}", self.header, clip(tree)));
        if let Some(frame) = self.frame {
            log.content.push(self.capture.encode(frame).await?);
        }
        Ok(())
    }
}

pub(super) fn rows(elements: &[Value]) -> Vec<Value> {
    elements
        .iter()
        .map(|el| {
            let mut row =
                json!({"role":el["role"],"name":el["label"].as_str().unwrap_or_default()});
            for (key, name) in [
                ("element_index", "row"),
                ("ref", "ref"),
                ("value", "value"),
                ("text", "text"),
                ("selected", "selected"),
            ] {
                if !el[key].is_null() {
                    row[name] = el[key].clone();
                }
            }
            row
        })
        .collect()
}

fn observation_target(
    previous: &crate::live::Windows,
    now: &crate::live::Windows,
    current: u64,
) -> Result<u64> {
    if previous.is_empty() {
        ensure!(now.contains_key(&current), "window closed, use cua.apps()");
        return Ok(current);
    }
    crate::live::select(previous, now, Some(current))
        .context("no unambiguous window, choose a window_id from cua.apps()")
}

impl Host<'_> {
    pub(super) async fn desktop(&mut self, opts: &Value) -> Result<Value> {
        let capture = Capture::parse(opts)?;
        let reply = checked(
            invoke(
                self.driver(),
                "get_desktop_state",
                json!({"max_image_dimension":capture.max_dim}),
            )
            .await?,
        )?;
        let data = structured(&reply)?;
        let [image] = reply.images.as_slice() else {
            bail!("no desktop frame")
        };
        ensure!(
            image.data_base64.len() <= crate::live::MAX_FRAME_BYTES,
            "oversized frame"
        );
        self.extra = Some(
            capture
                .encode(json!({"type":"image","mimeType":image.mime_type,"data":image.data_base64}))
                .await?,
        );
        Ok(json!({"width":data["screenshot_width"],"height":data["screenshot_height"]}))
    }

    pub(super) async fn observe(&mut self, i: usize, opts: Options) -> Result<Value> {
        let page = !opts.native && self.handles[i].browser.is_some();
        let observation = if page {
            self.page_snapshot(i, &opts).await?
        } else {
            self.window_snapshot(i, &opts).await?
        };
        self.native = !page;
        self.capture = opts.capture;
        let snapshot = observation.snapshot.clone();
        self.observation = Some(observation);
        Ok(snapshot)
    }

    /// Only reads may follow a window change. The old handle and its row
    /// numbers must never acquire the identity of a replacement dialog.
    async fn window_snapshot(&mut self, mut i: usize, opts: &Options) -> Result<Observation> {
        self.settle_edit().await?;
        let mut before = self.live.windows(self.log).await?;
        let mut baseline = self.live.windows.clone();
        for attempt in 0..=1 {
            let window = self.handles[i].id;
            let id = observation_target(&baseline, &before, window)?;
            if id != window {
                let next = Window {
                    target: self.handles[i].target.clone(),
                    id,
                    title: before[&id]["title"].as_str().unwrap_or_default().to_owned(),
                    epoch: None,
                    browser: None,
                };
                i = self.handles.len();
                self.handles.push(next);
                self.use_window(i).await?;
                self.transitioned = true;
                self.log.push(format!(
                    "Window {window} → {id}. Use cua.window() in the next script."
                ));
            }
            // The snapshot may race a dialog appearing or disappearing.
            // Repeat only the read, once, and only on a proven transition.
            match self.capture_window(i, opts, None, before.clone()).await {
                Ok(obs) => return Ok(obs),
                Err(error) if attempt == 0 => {
                    let now = self.live.windows(self.log).await?;
                    if stable(&before, &now, id) {
                        return Err(error);
                    }
                    baseline = before;
                    before = now;
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!()
    }

    async fn capture_window(
        &mut self,
        i: usize,
        opts: &Options,
        find: Option<&Value>,
        mut before: crate::live::Windows,
    ) -> Result<Observation> {
        let window = self.handles[i].id;
        let pid = self.driver().target.pid;
        ensure!(
            before.contains_key(&window),
            "window closed, use cua.apps()"
        );
        let old = std::mem::replace(&mut self.live.state, State::Idle);
        let mut watch = None;
        if let State::Ready(pair) = old {
            let (_, camera) = *pair;
            if camera.window == window && !camera.ended() && camera.settings == opts.capture {
                watch = Some(camera);
            } else {
                camera.close().await;
            }
        }
        let mut camera = match watch {
            Some(camera) => camera,
            None => {
                let camera = Camera::open(
                    self.driver(),
                    window,
                    self.live.preview.clone(),
                    false,
                    opts.capture,
                )
                .await?;
                if camera.media == crate::live::source::Media::Running {
                    before = self.live.startup_windows(self.log).await?;
                    ensure!(
                        before.contains_key(&window),
                        "window changed during capture startup"
                    );
                }
                camera
            }
        };
        let mut args = program::Turn {
            query: opts.query.clone(),
            image_only: !opts.tree,
            ..Default::default()
        }
        .observation(pid, window);
        if let Some(since) = &opts.since {
            args["since"] = json!(since);
        }
        let mut image = opts
            .image
            .unwrap_or(self.visual && opts.query.is_none() && opts.since.is_none());
        args["include_screenshot"] = json!(image);
        if image {
            opts.capture.apply(&mut args, false)
        } else {
            args.as_object_mut().unwrap().remove("max_image_dimension");
        }
        let mut reply = checked(call(self.driver(), "get_window_state", args.clone()).await?)?;
        let mut data = structured(&reply)?;
        check_surface(window, &data, self.driver().foreground)?;
        // A tree can replace a redundant frame only when it actually
        // describes the window. Explicit tree-only requests stay tree-only.
        let fallback = !image
            && opts.image.is_none()
            && opts.query.is_none()
            && opts.since.is_none()
            && (data["degraded"] == true
                || data["truncated"] == true
                || data["elements"].as_array().is_none_or(Vec::is_empty));
        if fallback || image && crate::live::transient_gap(&reply.images, &data) {
            if fallback {
                image = true;
                args["include_screenshot"] = json!(true);
                opts.capture.apply(&mut args, false);
            } else if reply.images.is_empty() {
                camera.first_frame().await;
            }
            if let Some(ms) = crate::live::retry_walk_timeout(
                &data,
                cua_driver_core::walk_defaults::active().timeout_ms,
                crate::live::os::COLD_TREE_RETRY_MS,
            ) {
                args["timeout_ms"] = json!(ms);
            }
            reply = checked(call(self.driver(), "get_window_state", args).await?)?;
            data = structured(&reply)?;
            check_surface(window, &data, self.driver().foreground)?;
        }
        let after = self.live.windows(self.log).await?;
        ensure!(
            data["pid"] == pid
                && data["window_id"] == window
                && stable(&before, &after, window)
                && !camera.ended(),
            "window changed during capture, observe again"
        );
        let frame = if image {
            let frame = window_image(window, &reply.images, &data, self.driver().foreground)?;
            camera.renew(&frame);
            Some(frame)
        } else {
            camera.renew_tree();
            None
        };
        let view = self.live.action_view(window, &data, opts.tree, image);
        let epoch = view.id;
        let tree = if opts.tree {
            data["tree_diff"]
                .as_str()
                .or_else(|| data["tree_markdown"].as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&reply.text)
        } else {
            ""
        };
        let elements = data["elements"].as_array().map_or(&[][..], Vec::as_slice);
        let matches;
        let elements = if let Some(find) = find {
            matches = query_rows(elements, tree, find).map_err(anyhow::Error::msg)?;
            matches.as_slice()
        } else {
            elements
        };
        let (tree, partial) = context::compact(tree, &data["elements"]);
        let mut snapshot = json!({"view":epoch,"window_id":window,"rows":rows(elements)});
        if opts.tree {
            snapshot["tree"] = json!(tree);
            snapshot["id"] = json!(view.snapshot);
        }
        let mut header = format!(
            "View {epoch} · window {window} · {}",
            after[&window]["title"]
        );
        // Also identify the browser for callers selecting a window
        // directly by PID or title, without an earlier apps() read.
        if self.live.windows.is_empty()
            && self.handles[i].browser.is_none()
            && self.desktop.lists("get_browser_state")
        {
            if let Some(class) = crate::live::os::browser(pid).await {
                if browser::hint(&class, None, false)["cdp"] == "attach" {
                    header.push_str(" · native browser UI (attach() for CDP page controls)");
                }
            }
        }
        if image && view.pixels.is_none() {
            header.push_str(" (image is observation only)");
        }
        if partial || data["truncated"] == true || data["degraded"] == true {
            header.push_str(" (partial tree)");
        }
        self.live.windows = after;
        self.live.state = State::Ready(Box::new((view, camera)));
        self.view = Some(epoch);
        self.handles[i].epoch = self.view;
        Ok(Observation {
            snapshot,
            frame,
            capture: opts.capture,
            header,
        })
    }

    pub(super) async fn query(
        &mut self,
        i: usize,
        find: &Value,
        wait: Option<&Value>,
    ) -> Result<Value> {
        let timeout = match wait.and_then(|v| v.get("timeoutMs")) {
            None => 3000,
            Some(ms) => ms
                .as_u64()
                .filter(|&ms| ms <= 10_000)
                .context("timeoutMs must be 0 to 10000")?,
        };
        let until = Instant::now() + Duration::from_millis(timeout);
        let gone = wait.is_some_and(|v| v["gone"] == true);
        let page = self.handles[i].browser.is_some() && find["native"] != true;
        self.native = !page;
        if !page {
            self.settle_edit().await?;
        }
        loop {
            if page {
                let found = rows(&self.page_query(i, find).await?);
                if wait.is_none() || found.is_empty() == gone {
                    return Ok(Value::Array(found));
                }
            } else {
                // Queries stay pinned to the requested window. They never
                // return rows from a replacement under the old handle.
                let before = self.live.windows(self.log).await?;
                let obs = self
                    .capture_window(
                        i,
                        &Options {
                            image: Some(false),
                            capture: self.capture,
                            ..Options::default()
                        },
                        Some(find),
                        before,
                    )
                    .await?;
                let found = obs.snapshot["rows"]
                    .as_array()
                    .context("missing native query rows")?;
                if wait.is_none() || found.is_empty() == gone {
                    let result = Value::Array(found.clone());
                    self.observation = Some(obs);
                    return Ok(result);
                }
            }
            ensure!(
                Instant::now() < until,
                "waitFor timed out after {timeout} ms"
            );
            tokio::time::sleep_until(until.min(Instant::now() + Duration::from_millis(80))).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::image_utils::ScreenshotEncoding;

    #[test]
    fn only_observations_follow_one_unambiguous_same_app_transition() {
        let parent = [(1, json!({}))].into();
        let modal = [(1, json!({})), (2, json!({}))].into();
        let others = [(1, json!({})), (2, json!({})), (3, json!({}))].into();
        assert_eq!(observation_target(&parent, &modal, 1).unwrap(), 2);
        assert_eq!(observation_target(&modal, &parent, 2).unwrap(), 1);
        assert!(observation_target(&parent, &others, 1).is_err());
        assert!(observation_target(&others, &modal, 3).is_err());
        assert!(observation_target(&Default::default(), &parent, 2).is_err());
        assert_eq!(
            observation_target(&Default::default(), &modal, 1).unwrap(),
            1
        );
    }

    #[test]
    fn snapshot_options_preserve_dimensions_encoding_and_image_policy() {
        let options =
            Options::parse(&json!({"max_width":720,"format":"jpeg","quality":64})).unwrap();
        let mut page = json!({});
        options.capture.apply(&mut page, true);
        assert_eq!(
            page,
            json!({"max_image_dimension":720,"screenshot_format":"jpeg","screenshot_quality":64})
        );
        assert_eq!(
            options.capture.encoding,
            ScreenshotEncoding::Jpeg { quality: 64 }
        );
        let lossless = Options::parse(&json!({"format":"png","native":true,"tree":false})).unwrap();
        assert_eq!(lossless.capture.encoding, ScreenshotEncoding::Png);
        let mut page = json!({});
        lossless.capture.apply(&mut page, true);
        assert_eq!(
            page,
            json!({"max_image_dimension":1024,"screenshot_format":"png"})
        );
        assert!(lossless.native && lossless.image == Some(true) && !lossless.tree);
        let tree = Options::parse(&json!({"since":"latest","query":"Next","image":false})).unwrap();
        assert!(tree.tree && tree.image == Some(false) && tree.query.as_deref() == Some("Next"));
        for invalid in [
            json!({"format":"png","quality":80}),
            json!({"format":"jpeg","quality":96}),
            json!({"max_width":-1}),
            json!({"max_width":0}),
            json!({"tree":false,"since":"latest"}),
            json!({"tree":false,"image":false}),
            json!({"image":1}),
            json!({"image":false,"format":"jpeg"}),
        ] {
            assert!(Options::parse(&invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn row_selection_distinguishes_unchecked_from_unknown() {
        let selected = rows(&[
            json!({"role":"check box","selected":false}),
            json!({"role":"check box","selected":true}),
            json!({"role":"check box"}),
        ]);
        assert_eq!(selected[0]["selected"], false);
        assert_eq!(selected[1]["selected"], true);
        assert!(selected[2].get("selected").is_none());
    }

    #[test]
    fn a_query_never_synthesizes_row_numbers_for_display_only_text() {
        let data = json!([{"element_index":12,"role":"button","label":"Continue"}]);
        let found = query_rows(
            data.as_array().unwrap(),
            "- text \"Continue\"",
            &json!({"name":"Continue"}),
        )
        .unwrap();
        let result = rows(&found);
        assert_eq!(result[0]["row"], 12);
        assert_eq!(result[0]["name"], "Continue");
        assert_eq!(result[1]["name"], "Continue");
        assert!(result[1].get("row").is_none() && result[1].get("ref").is_none());
    }
}
