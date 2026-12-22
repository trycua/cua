// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Validate the entire batch before discovering a window or dispatching input.

use super::*;
use serde::Deserialize;
use serde_json::Map;

const MAX_STEPS: usize = 20;
const MAX_SLEEP_MS: u64 = 10_000;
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
    Sleep {
        sleep_ms: u64,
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
            Self::Sleep { .. } => "sleep_ms",
            Self::Tab { .. } => "tab",
        }
    }

    fn parse(value: &Value) -> Result<Self> {
        let step: Self = serde_json::from_value(value.clone())
            .context("expected one of {cdp, params?}, {eval}, {sleep_ms}, {tab}")?;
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
            Self::Sleep { sleep_ms } => ensure!(
                (1..=MAX_SLEEP_MS).contains(sleep_ms),
                "sleep_ms must be 1 to {MAX_SLEEP_MS}"
            ),
            Self::Tab { tab } => ensure!(!tab.trim().is_empty(), "expected a tab id"),
        }
        Ok(step)
    }
}

pub(in crate::live) struct Request {
    pub(super) steps: Vec<Step>,
    pub(super) tab: Option<String>,
    pub(super) query: Option<String>,
    pub(super) capture: Option<Capture>,
}

impl Request {
    pub(in crate::live) fn len(&self) -> usize {
        self.steps.len()
    }

    pub(in crate::live) fn parse(args: &Value) -> Result<Self> {
        for (key, value) in args.as_object().context("expected an options object")? {
            ensure!(
                matches!(
                    key.as_str(),
                    "steps" | "tab" | "query" | "image" | "format" | "quality" | "max_width"
                ),
                "unknown option {key}"
            );
            ensure!(!value.is_null(), "{key} cannot be null");
        }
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
                let options = Capture::parse(args)?;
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
        "description":"{} attaches to the selected or front browser and shows tabs, CSS controls @(x,y), text and changes. query searches the full page (a|b). image:true adds a screenshot. steps run in order until error: eval JS in page V8 (awaited), cdp e.g. Page.navigate with params.url or trusted Input.*, sleep_ms, tab by id.",
        "annotations":{"readOnlyHint":false,"destructiveHint":true,"openWorldHint":true},
        "inputSchema":{"type":"object","additionalProperties":false,"properties":{
            "steps":{"type":"array","minItems":1,"maxItems":MAX_STEPS,"items":{"oneOf":[
                step("cdp", json!({"cdp":{"type":"string","minLength":3},"params":{"type":"object"}})),
                step("eval", json!({"eval":{"type":"string","minLength":1,"maxLength":MAX_CODE}})),
                step("sleep_ms", json!({"sleep_ms":{"type":"integer","minimum":1,"maximum":MAX_SLEEP_MS}})),
                step("tab", json!({"tab":tab}))
            ]}},
            "tab":tab,
            "query":{"type":"string","minLength":1,"maxLength":256},
            "image":{"type":"boolean"},
            "format":{"type":"string","enum":["png","jpeg"]},
            "quality":{"type":"integer","minimum":1,"maximum":95},
            "max_width":{"type":"integer","minimum":1,"maximum":MAX_WIDTH}
        }}
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_request_validates_the_whole_batch_before_setup() {
        for args in [
            json!({}),
            json!({"steps":[{"eval":"1"},{"cdp":"Page.reload"},{"tab":"t1"},{"sleep_ms":1}], "tab":"t1", "query":"Save | Next"}),
            json!({"steps":vec![json!({"sleep_ms":10_000});20]}),
            json!({"image":true, "format":"jpeg", "quality":95, "max_width":800}),
        ] {
            assert!(Request::parse(&args).is_ok(), "{args}");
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
            assert!(Request::parse(&args).is_err(), "{args}");
        }
        for bad in [
            json!({}),
            json!({"cdp":"bad"}),
            json!({"cdp":"Page.navigate","params":[]}),
            json!({"eval":" "}),
            json!({"eval":"é".repeat(MAX_CODE/2+1)}),
            json!({"eval":"x","tab":"y"}),
            json!({"tab":""}),
            json!({"sleep_ms":0}),
            json!({"sleep_ms":10_001}),
            json!({"sleep_ms":1.5}),
            json!({"eval":"x","params":{}}),
        ] {
            let args = json!({"steps":[{"eval":"1"},bad]});
            let error = Request::parse(&args).err().expect("reject before step 1");
            assert!(error.to_string().contains("step 2"), "{error}");
        }
    }
}
