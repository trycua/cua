// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use crate::live::{camera::Capture, check_surface, context, program, stable, window_image, Camera};
use base64::{engine::general_purpose::STANDARD, Engine};
use cua_driver_core::{batch_tools::locate::query_rows, image_utils::ScreenshotEncoding};
use tokio::time::Instant;

#[derive(Clone)]
pub(super) struct Options {
    pub capture: Capture,
    pub native: bool,
    pub tree: bool,
    pub image: bool,
    pub query: Option<String>,
    pub since: Option<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            capture: Capture {
                max_dim: 1024,
                encoding: ScreenshotEncoding::Jpeg { quality: 80 },
            },
            native: false,
            tree: true,
            image: true,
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
        options.image = boolean("image", true)?;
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
            options.image || options.tree,
            "snapshot needs image or tree"
        );
        ensure!(
            options.tree || (options.query.is_none() && options.since.is_none()),
            "query and since require a tree"
        );
        if let Some(dim) = args.get("maxDim") {
            options.capture.max_dim = dim
                .as_u64()
                .filter(|&n| n > 0)
                .and_then(|n| n.try_into().ok())
                .context("invalid maxDim")?;
        }
        if args.get("screenshot_format").is_some() || args.get("screenshot_quality").is_some() {
            let default_format = json!("jpeg");
            options.capture.encoding = ScreenshotEncoding::from_args(
                "screenshot_format",
                args.get("screenshot_format").or(Some(&default_format)),
                "screenshot_quality",
                args.get("screenshot_quality"),
            )
            .map_err(anyhow::Error::msg)?;
        }
        Ok(options)
    }
}

pub(super) struct Observation {
    pub snapshot: Value,
    pub frame: Option<Value>,
    pub encoding: ScreenshotEncoding,
    pub header: String,
}

impl Observation {
    pub async fn publish(self, log: &mut Journal) -> Result<()> {
        let tree = self.snapshot["tree"].as_str().unwrap_or("");
        log.push(format!("{}\n{}", self.header, clip(tree)));
        if let Some(mut frame) = self.frame {
            // Linux and Windows return PNG only. Encode the result at the
            // transport edge, keeping the exact source bytes for the camera.
            if let ScreenshotEncoding::Jpeg { quality } = self.encoding {
                if frame["mimeType"] == "image/png" {
                    let data = frame["data"].take();
                    let jpeg = tokio::task::spawn_blocking(move || -> Result<String> {
                        let png = STANDARD.decode(string(&data)?)?;
                        Ok(
                            STANDARD.encode(cua_driver_core::image_utils::png_bytes_to_jpeg(
                                &png, quality,
                            )?),
                        )
                    })
                    .await??;
                    frame = json!({"type":"image","mimeType":"image/jpeg","data":jpeg});
                }
            }
            log.content.push(frame);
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
            ] {
                if !el[key].is_null() {
                    row[name] = el[key].clone();
                }
            }
            row
        })
        .collect()
}

impl Host<'_> {
    pub(super) async fn desktop(&mut self) -> Result<Value> {
        let reply = checked(
            invoke(
                self.driver(),
                "get_desktop_state",
                json!({"max_image_dimension":1024}),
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
        self.extra =
            Some(json!({"type":"image","mimeType":image.mime_type,"data":image.data_base64}));
        Ok(json!({"width":data["screenshot_width"],"height":data["screenshot_height"]}))
    }

    pub(super) async fn observe(&mut self, i: usize, opts: Options) -> Result<Value> {
        let page = !opts.native && self.handles[i].browser.is_some();
        let observation = if page {
            self.page_snapshot(i, &opts).await?
        } else {
            self.window_snapshot(i, &opts, None).await?
        };
        self.native = !page;
        self.options.capture = opts.capture;
        self.options.tree = true;
        let snapshot = observation.snapshot.clone();
        self.observation = Some(observation);
        Ok(snapshot)
    }

    async fn window_snapshot(
        &mut self,
        i: usize,
        opts: &Options,
        find: Option<&Value>,
    ) -> Result<Observation> {
        let window = self.handles[i].id;
        let pid = self.driver().target.pid;
        let mut before = self.live.windows(self.log).await?;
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
                let camera = Camera::open_with(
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
        args["include_screenshot"] = json!(opts.image);
        if opts.image {
            opts.capture.apply(&mut args, false)
        } else {
            args.as_object_mut().unwrap().remove("max_image_dimension");
        }
        let mut reply = checked(call(self.driver(), "get_window_state", args.clone()).await?)?;
        let mut data = structured(&reply)?;
        check_surface(window, &data, self.driver().foreground)?;
        if opts.image && crate::live::transient_gap(&reply.images, &data) {
            if reply.images.is_empty() {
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
        let frame = if opts.image {
            let frame = window_image(window, &reply.images, &data, self.driver().foreground)?;
            camera.renew(&frame);
            Some(frame)
        } else {
            None
        };
        let view = self.live.action_view(window, &data, opts.tree, opts.image);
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
        let mut snapshot = json!({"view":epoch,"rows":rows(elements)});
        if opts.tree {
            snapshot["tree"] = json!(tree);
            snapshot["id"] = json!(view.snapshot);
        }
        let mut header = format!(
            "View {epoch} · pid {pid} · window {window} · {}",
            after[&window]["title"]
        );
        if let Some(snapshot_id) = &view.snapshot {
            header.push_str(&format!(" · {snapshot_id}"))
        }
        if opts.image && view.pixels.is_none() {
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
            encoding: opts.capture.encoding,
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
        let mut with_frame = wait.is_none();
        loop {
            if page {
                let found = rows(&self.page_query(i, find).await?);
                if wait.is_none() || found.is_empty() == gone {
                    return Ok(Value::Array(found));
                }
            } else {
                let obs = self
                    .window_snapshot(
                        i,
                        &Options {
                            image: with_frame,
                            capture: self.options.capture,
                            ..Options::default()
                        },
                        Some(find),
                    )
                    .await?;
                let found = obs.snapshot["rows"]
                    .as_array()
                    .context("missing native query rows")?;
                if wait.is_none() || found.is_empty() == gone {
                    // Poll without images. Confirm a hit on the same frame
                    // that supplies the reply's actionable row numbers.
                    if !with_frame {
                        with_frame = true;
                        continue;
                    }
                    let result = Value::Array(found.clone());
                    self.observation = Some(obs);
                    return Ok(result);
                }
                with_frame = false;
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

    #[test]
    fn snapshot_options_preserve_dimensions_encoding_and_image_policy() {
        let options = Options::parse(
            &json!({"maxDim":720,"screenshot_format":"jpeg","screenshot_quality":64}),
        )
        .unwrap();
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
        let lossless =
            Options::parse(&json!({"screenshot_format":"png","native":true,"tree":false})).unwrap();
        assert_eq!(lossless.capture.encoding, ScreenshotEncoding::Png);
        let mut page = json!({});
        lossless.capture.apply(&mut page, true);
        assert_eq!(
            page,
            json!({"max_image_dimension":1024,"screenshot_format":"png"})
        );
        assert!(lossless.native && lossless.image && !lossless.tree);
        let tree = Options::parse(&json!({"since":"latest","query":"Next","image":false})).unwrap();
        assert!(tree.tree && !tree.image && tree.query.as_deref() == Some("Next"));
        for invalid in [
            json!({"screenshot_format":"png","screenshot_quality":80}),
            json!({"screenshot_format":"jpeg","screenshot_quality":96}),
            json!({"maxDim":-1}),
            json!({"maxDim":0}),
            json!({"tree":false,"since":"latest"}),
            json!({"tree":false,"image":false}),
            json!({"image":1}),
        ] {
            assert!(Options::parse(&invalid).is_err(), "{invalid}");
        }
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
