// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Validate the entire batch before discovering a window or dispatching input.

use super::*;
use cua_driver_core::image_defaults::ImageDefaults;
use serde::Deserialize;
use serde_json::Map;

const MAX_STEPS: usize = 20;
const MAX_CODE: usize = 65_536;
const MAX_WIDTH: u32 = 1920;

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum Step {
    Cdp {
        cdp: String,
        #[serde(default)]
        params: Map<String, Value>,
    },
    Eval {
        eval: String,
    },
    Tab {
        tab: String,
    },
}

impl Step {
    pub(super) fn name(&self) -> &'static str {
        match self {
            Self::Cdp { .. } => "cdp",
            Self::Eval { .. } => "eval",
            Self::Tab { .. } => "tab",
        }
    }

    fn parse(value: &Value) -> Result<Self> {
        let step: Self = serde_json::from_value(value.clone())
            .context("expected one of {cdp, params?}, {eval}, {tab}")?;
        match &step {
            Self::Cdp { cdp, .. } => ensure!(
                cdp.split_once('.')
                    .is_some_and(|(domain, method)| !domain.is_empty() && !method.is_empty()),
                "expected a CDP method such as Page.navigate"
            ),
            Self::Eval { eval } => ensure!(
                !eval.trim().is_empty() && eval.len() <= MAX_CODE,
                "eval requires 1 to {MAX_CODE} bytes of JavaScript"
            ),
            Self::Tab { tab } => ensure!(!tab.trim().is_empty(), "expected a tab id"),
        }
        Ok(step)
    }
}

pub(super) enum Selector {
    Pid(u32),
    App(String),
}

impl Selector {
    fn parse(args: &Value) -> Result<Option<Self>> {
        Ok(match (args.get("pid"), args.get("app")) {
            (None, None) => None,
            (Some(_), Some(_)) => bail!("use either pid or app, not both"),
            (Some(pid), None) => Some(Self::Pid(
                pid.as_u64()
                    .and_then(|pid| u32::try_from(pid).ok())
                    .filter(|pid| *pid > 0)
                    .context("pid must be a positive process ID")?,
            )),
            (None, Some(app)) => {
                let name = app.as_str().context("app must be a browser name")?.trim();
                ensure!(!name.is_empty(), "app must be a non-empty browser name");
                Some(Self::App(name.to_owned()))
            }
        })
    }

    pub(super) fn matches(&self, pid: u32, name: &str) -> bool {
        match self {
            Self::Pid(target) => pid == *target,
            Self::App(app) => name.eq_ignore_ascii_case(app),
        }
    }
}

pub(in crate::live) struct Request {
    pub(super) selector: Option<Selector>,
    pub(super) steps: Vec<Step>,
    pub(super) tab: Option<String>,
    pub(super) query: Option<String>,
    pub(super) capture: Option<Capture>,
}

impl Request {
    pub(in crate::live) fn len(&self) -> usize {
        self.steps.len()
    }

    pub(in crate::live) fn parse(args: &Value, defaults: ImageDefaults) -> Result<Self> {
        for (key, value) in args.as_object().context("expected an options object")? {
            ensure!(
                matches!(
                    key.as_str(),
                    "pid"
                        | "app"
                        | "steps"
                        | "tab"
                        | "query"
                        | "image"
                        | "format"
                        | "quality"
                        | "max_width"
                ),
                "unknown option {key}"
            );
            ensure!(!value.is_null(), "{key} cannot be null");
        }
        let selector = Selector::parse(args)?;
        let mut steps = Vec::new();
        if let Some(value) = args.get("steps") {
            let input = value.as_array().context("expected a steps array")?;
            ensure!(
                (1..=MAX_STEPS).contains(&input.len()),
                "expected 1 to {MAX_STEPS} steps"
            );
            for (i, value) in input.iter().enumerate() {
                steps.push(Step::parse(value).map_err(|e| anyhow::anyhow!("step {}: {e}", i + 1))?);
            }
        }
        let tab = args.get("tab").map(string).transpose()?;
        if let Some(id) = tab {
            ensure!(!id.trim().is_empty(), "expected a tab id from the tab list");
        }
        let query = args.get("query").map(string).transpose()?;
        if let Some(q) = query {
            ensure!(
                q.chars().count() <= 256 && q.split('|').any(|s| !s.trim().is_empty()),
                "query needs a search term and at most 256 characters"
            );
        }
        let capture = match args.get("image") {
            Some(Value::Bool(true)) => {
                let options = Capture::parse(args, defaults)?;
                ensure!(
                    options.max_dim <= MAX_WIDTH,
                    "max_width must be at most {MAX_WIDTH}"
                );
                Some(options)
            }
            Some(Value::Bool(false)) | None => {
                ensure!(
                    ["format", "quality", "max_width"]
                        .iter()
                        .all(|k| args.get(k).is_none()),
                    "image options require image:true"
                );
                None
            }
            _ => bail!("image must be boolean"),
        };
        Ok(Self {
            selector,
            steps,
            tab: tab.map(str::to_owned),
            query: query.map(str::to_owned),
            capture,
        })
    }
}

pub(in crate::live) fn tool() -> Value {
    let tab = json!({"type":"string","minLength":1});
    let step = |key: &str, properties: Value| json!({"type":"object","properties":properties,"required":[key],"additionalProperties":false});
    json!({
        "name":"browser",
        "description":"Pass pid or app to select a visible browser and focus it if allowed. apps shows browser.cdp. For grant_required or unavailable use computer. For endpoint_required remote debugging must already be enabled. {} attaches to the selected or front browser without launching one and shows tabs, CSS controls @(x,y), text and changes. query searches the full page (a|b). image:true adds a screenshot. steps run in order until error: eval JS in page V8 (awaited), cdp e.g. Page.navigate with params.url or trusted Input.*, tab by id.",
        "annotations":{"readOnlyHint":false,"destructiveHint":true,"openWorldHint":true},
        "inputSchema":{"type":"object","additionalProperties":false,"properties":{
            "pid":{"type":"integer","minimum":1,"maximum":u32::MAX},
            "app":{"type":"string","minLength":1,"description":"Exact app name from apps, case insensitive."},
            "steps":{"type":"array","minItems":1,"maxItems":MAX_STEPS,"items":{"oneOf":[
                step("cdp", json!({"cdp":{"type":"string","minLength":3},"params":{"type":"object"}})),
                step("eval", json!({"eval":{"type":"string","minLength":1,"maxLength":MAX_CODE}})),
                step("tab", json!({"tab":tab}))
            ]}},
            "tab":tab,
            "query":{"type":"string","minLength":1,"maxLength":256},
            "image":{"type":"boolean"},
            "format":{"type":"string","enum":["png","jpeg"]},
            "quality":{"type":"integer","minimum":1,"maximum":95,"description":"JPEG only."},
            "max_width":{"type":"integer","minimum":1,"maximum":MAX_WIDTH}
        }}
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_process_selectors_are_exact_and_exclusive() {
        let pid = Selector::parse(&json!({"pid":12})).unwrap().unwrap();
        assert!(pid.matches(12, "Chrome"));
        assert!(!pid.matches(13, "Chrome"));
        let app = Selector::parse(&json!({"app":"  google CHROME "}))
            .unwrap()
            .unwrap();
        assert!(app.matches(12, "Google Chrome"));
        assert!(!app.matches(12, "Google Chrome Canary"));
        for args in [
            json!({"pid":1,"app":"Chrome"}),
            json!({"pid":0}),
            json!({"pid":"1"}),
            json!({"app":" "}),
            json!({"app":null}),
        ] {
            assert!(Selector::parse(&args).is_err(), "{args}");
        }
    }

    #[test]
    fn images_share_the_session_defaults_and_explicit_overrides_with_computer() {
        use crate::live::program::Turn;
        use cua_driver_core::image_utils::ScreenshotEncoding::{Jpeg, Png};
        let defaults = serde_json::from_value(json!({"format":"jpeg","quality":75})).unwrap();
        for (options, expected) in [
            (json!({}), Jpeg { quality: 75 }),
            (json!({"quality":54}), Jpeg { quality: 54 }),
            (json!({"format":"jpeg"}), Jpeg { quality: 75 }),
            (json!({"format":"png"}), Png),
        ] {
            let computer = serde_json::from_value::<Turn>(options.clone())
                .unwrap()
                .capture(defaults)
                .unwrap();
            let mut args = options;
            args["image"] = json!(true);
            let browser = Request::parse(&args, defaults).unwrap().capture.unwrap();
            assert_eq!(computer, browser);
            assert_eq!(browser.encoding, expected);
        }
        assert!(Request::parse(&json!({}), defaults)
            .unwrap()
            .capture
            .is_none());
    }

    #[test]
    fn browser_request_validates_the_whole_batch_before_setup() {
        for args in [
            json!({}),
            json!({"steps":[{"eval":"1"},{"cdp":"Page.reload"},{"tab":"t1"}], "tab":"t1", "query":"Save | Next"}),
            json!({"steps":vec![json!({"eval":"1"});20]}),
            json!({"image":true, "format":"jpeg", "quality":95, "max_width":800}),
        ] {
            assert!(
                Request::parse(&args, ImageDefaults::default()).is_ok(),
                "{args}"
            );
        }
        for args in [
            json!([]),
            json!({"query":" | "}),
            json!({"tab":" "}),
            json!({"image":1}),
            json!({"format":"jpeg"}),
            json!({"image":true, "quality":70}),
            json!({"image":true, "format":"jpeg", "quality":96}),
            json!({"image":true, "max_width":0}),
            json!({"image":true, "max_width":1921}),
            json!({"session":"x"}),
            json!({"script":"1"}),
            json!({"steps":null}),
            json!({"steps":[]}),
            json!({"steps":vec![json!({"tab":"t2"});21]}),
        ] {
            assert!(
                Request::parse(&args, ImageDefaults::default()).is_err(),
                "{args}"
            );
        }
        for bad in [
            json!({}),
            json!({"cdp":"bad"}),
            json!({"cdp":"Page.navigate","params":[]}),
            json!({"eval":" "}),
            json!({"eval":"é".repeat(MAX_CODE/2+1)}),
            json!({"eval":"x","tab":"y"}),
            json!({"tab":""}),
            json!({"sleep_ms":100}),
            json!({"eval":"x","params":{}}),
        ] {
            let args = json!({"steps":[{"eval":"1"},bad]});
            let error = Request::parse(&args, ImageDefaults::default())
                .err()
                .expect("reject before step 1");
            assert!(error.to_string().contains("step 2"), "{error}");
        }
    }
}
