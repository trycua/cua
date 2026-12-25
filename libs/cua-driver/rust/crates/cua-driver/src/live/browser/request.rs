// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Validate the entire batch before discovering a window or dispatching input.

use super::*;
use cua_driver_core::{
    browser::{is_valid_isolated_profile_name, is_valid_navigation_url, MAX_VIEW_QUERY_CHARS},
    image_defaults::ImageDefaults,
};
use serde::Deserialize;
use serde_json::Map;

const MAX_STEPS: usize = 20;
const MAX_CODE: usize = 65_536;
const MAX_SELECTOR: usize = 1_024;
const MAX_SCROLL_AMOUNT: f64 = 50_000.0;
const MAX_PROFILE_LEN: usize = "isolated:".len() + 64;
const MAX_WIDTH: u32 = 1920;

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum ClickTarget {
    Selector { selector: String },
    Point { x: f64, y: f64 },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TypeStep {
    pub text: String,
    pub selector: Option<String>,
    #[serde(default)]
    pub replace: bool,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum ScrollDirection {
    Up,
    Down,
    Left,
    Right,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ScrollStep {
    pub direction: ScrollDirection,
    pub amount: Option<f64>,
    pub x: Option<f64>,
    pub y: Option<f64>,
}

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
    Navigate {
        navigate: String,
    },
    Click {
        click: ClickTarget,
    },
    Type {
        #[serde(rename = "type")]
        input: TypeStep,
    },
    Scroll {
        scroll: ScrollStep,
    },
}

impl Step {
    pub(super) fn name(&self) -> &'static str {
        match self {
            Self::Cdp { .. } => "cdp",
            Self::Eval { .. } => "eval",
            Self::Tab { .. } => "tab",
            Self::Navigate { .. } => "navigate",
            Self::Click { .. } => "click",
            Self::Type { .. } => "type",
            Self::Scroll { .. } => "scroll",
        }
    }

    fn parse(value: &Value) -> Result<Self> {
        if let Some(obj) = value.as_object() {
            for nested_key in ["type", "scroll", "click"] {
                if let Some(nested) = obj.get(nested_key).and_then(Value::as_object) {
                    if let Some((field, _)) = nested.iter().find(|(_, v)| v.is_null()) {
                        bail!("{nested_key}.{field} cannot be null");
                    }
                }
            }
        }
        let step: Self = serde_json::from_value(value.clone()).context(
            "expected one of {cdp, params?}, {eval}, {tab}, {navigate}, {click}, {type}, {scroll}",
        )?;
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
            Self::Navigate { navigate } => ensure!(
                navigate.len() <= MAX_CODE && is_valid_navigation_url(navigate),
                "navigate requires an absolute http:// or https:// URL or about:blank"
            ),
            Self::Click { click } => match click {
                ClickTarget::Selector { selector } => ensure!(
                    !selector.trim().is_empty() && selector.len() <= MAX_SELECTOR,
                    "click.selector must be 1 to {MAX_SELECTOR} bytes"
                ),
                ClickTarget::Point { x, y } => ensure!(
                    x.is_finite() && y.is_finite() && *x >= 0.0 && *y >= 0.0,
                    "click.x and click.y must be finite non-negative numbers"
                ),
            },
            Self::Type { input } => {
                ensure!(
                    input.text.len() <= MAX_CODE,
                    "type.text must be at most {MAX_CODE} bytes"
                );
                ensure!(
                    input.replace || !input.text.is_empty(),
                    "type.text must be non-empty unless replace is true"
                );
                if let Some(selector) = &input.selector {
                    ensure!(
                        !selector.trim().is_empty() && selector.len() <= MAX_SELECTOR,
                        "type.selector must be 1 to {MAX_SELECTOR} bytes"
                    );
                }
            }
            Self::Scroll { scroll } => {
                if let Some(amount) = scroll.amount {
                    ensure!(
                        amount.is_finite() && amount > 0.0 && amount <= MAX_SCROLL_AMOUNT,
                        "scroll.amount must be greater than 0 and at most {MAX_SCROLL_AMOUNT}"
                    );
                }
                ensure!(
                    scroll.x.is_some() == scroll.y.is_some(),
                    "scroll.x and scroll.y must be passed together"
                );
                if let (Some(x), Some(y)) = (scroll.x, scroll.y) {
                    ensure!(
                        x.is_finite() && y.is_finite() && x >= 0.0 && y >= 0.0,
                        "scroll.x and scroll.y must be finite non-negative numbers"
                    );
                }
            }
        }
        Ok(step)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) enum Profile {
    #[default]
    Existing,
    IsolatedNew,
    IsolatedNamed(String),
}

impl Profile {
    fn parse(value: &Value) -> Result<Self> {
        let raw = value
            .as_str()
            .context("profile must be \"existing\", \"isolated\", or \"isolated:<name>\"")?;
        match raw {
            "existing" => Ok(Self::Existing),
            "isolated" => Ok(Self::IsolatedNew),
            other => {
                let name = other.strip_prefix("isolated:").context(
                    "profile must be \"existing\", \"isolated\", or \"isolated:<name>\"",
                )?;
                ensure!(
                    is_valid_isolated_profile_name(name),
                    "isolated profile name must be 1-64 ASCII letters, digits, '-' or '_'"
                );
                Ok(Self::IsolatedNamed(name.to_owned()))
            }
        }
    }

    pub(super) fn is_isolated(&self) -> bool {
        !matches!(self, Self::Existing)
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
    pub(super) window_id: Option<u64>,
    pub(super) profile: Profile,
    pub(super) explicit_profile: bool,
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
                        | "window_id"
                        | "profile"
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
        let window_id = args
            .get("window_id")
            .map(|value| {
                value
                    .as_u64()
                    .filter(|id| *id > 0)
                    .context("window_id must be a positive integer")
            })
            .transpose()?;
        let (profile, explicit_profile) = match args.get("profile") {
            None => (Profile::Existing, false),
            Some(value) => (Profile::parse(value)?, true),
        };
        if profile.is_isolated() {
            ensure!(
                selector.is_none() && window_id.is_none(),
                "isolated profile cannot be combined with pid, app, or window_id"
            );
        }
        ensure!(
            window_id.is_none() || selector.is_some(),
            "window_id requires pid or app"
        );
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
                q.chars().count() <= MAX_VIEW_QUERY_CHARS
                    && q.split('|').any(|s| !s.trim().is_empty()),
                "query needs a search term and at most {MAX_VIEW_QUERY_CHARS} characters"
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
            window_id,
            profile,
            explicit_profile,
            steps,
            tab: tab.map(str::to_owned),
            query: query.map(str::to_owned),
            capture,
        })
    }
}

pub(in crate::live) fn tool() -> Value {
    let tab = json!({"type":"string","minLength":1});
    let selector = json!({"type":"string","minLength":1,"maxLength":MAX_SELECTOR});
    let coord = json!({"type":"number","minimum":0});
    let step = |key: &str, properties: Value| json!({"type":"object","properties":properties,"required":[key],"additionalProperties":false});
    json!({
        "name":"browser",
        "description":"Pass pid or app (with optional window_id) to select a visible browser and focus it if allowed, or pass profile:\"isolated\" (or \"isolated:<name>\") to launch and reuse a fresh driver-owned browser without --grant existing-profile. apps shows browser.cdp, browser.endpoint and can_launch_isolated. For grant_required or unavailable existing browsers use profile:\"isolated\" or computer. For endpoint_required remote debugging must already be enabled. {} attaches to the selected or front browser without launching one and shows tabs, CSS controls @(x,y), text and changes. query searches the full page (a|b). image:true adds a screenshot. steps (1-20) run in order until error: navigate (http/https URL or about:blank), click ({selector} or {x,y}), type ({text, selector?, replace?}), scroll ({direction, amount?, x?, y?}), eval JS in page V8 (awaited), cdp e.g. Page.reload or trusted Input.*, tab by id.",
        "annotations":{"readOnlyHint":false,"destructiveHint":true,"openWorldHint":true},
        "inputSchema":{"type":"object","additionalProperties":false,"properties":{
            "pid":{"type":"integer","minimum":1,"maximum":u32::MAX},
            "app":{"type":"string","minLength":1,"description":"Exact app name from apps, case insensitive."},
            "window_id":{"type":"integer","minimum":1,"description":"Explicit window ID from apps, combined with pid or app."},
            "profile":{"type":"string","minLength":1,"maxLength":MAX_PROFILE_LEN,"pattern":"^(existing|isolated|isolated:[A-Za-z0-9_-]{1,64})$","description":"Browser profile: \"existing\" (default) attaches to an already-running browser; \"isolated\" launches a fresh throwaway browser; \"isolated:<name>\" (1-64 ASCII letters, digits, '-' or '_') reuses a named driver-owned profile."},
            "steps":{"type":"array","minItems":1,"maxItems":MAX_STEPS,"items":{"oneOf":[
                step("cdp", json!({"cdp":{"type":"string","minLength":3},"params":{"type":"object"}})),
                step("eval", json!({"eval":{"type":"string","minLength":1,"maxLength":MAX_CODE}})),
                step("tab", json!({"tab":tab})),
                step("navigate", json!({"navigate":{"type":"string","minLength":1,"maxLength":MAX_CODE}})),
                step("click", json!({"click":{"oneOf":[
                    {"type":"object","properties":{"selector":selector},"required":["selector"],"additionalProperties":false},
                    {"type":"object","properties":{"x":coord,"y":coord},"required":["x","y"],"additionalProperties":false}
                ]}})),
                step("type", json!({"type":{"type":"object","properties":{"text":{"type":"string","maxLength":MAX_CODE},"selector":selector,"replace":{"type":"boolean"}},"required":["text"],"additionalProperties":false}})),
                step("scroll", json!({"scroll":{"type":"object","properties":{"direction":{"type":"string","enum":["up","down","left","right"]},"amount":{"type":"number","exclusiveMinimum":0,"maximum":MAX_SCROLL_AMOUNT},"x":coord,"y":coord},"required":["direction"],"additionalProperties":false}}))
            ]}},
            "tab":tab,
            "query":{"type":"string","minLength":1,"maxLength":MAX_VIEW_QUERY_CHARS},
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

    #[test]
    fn profile_and_window_id_validation() {
        let d = ImageDefaults::default();
        let ok = Request::parse(&json!({}), d).unwrap();
        assert_eq!(ok.profile, Profile::Existing);
        assert!(!ok.explicit_profile);
        assert_eq!(ok.window_id, None);

        let existing =
            Request::parse(&json!({"profile":"existing","pid":7,"window_id":42}), d).unwrap();
        assert_eq!(existing.profile, Profile::Existing);
        assert!(existing.explicit_profile);
        assert_eq!(existing.window_id, Some(42));

        let iso = Request::parse(&json!({"profile":"isolated"}), d).unwrap();
        assert_eq!(iso.profile, Profile::IsolatedNew);

        let named = Request::parse(
            &json!({"profile": format!("isolated:{}", "aB1_-".repeat(12))}),
            d,
        )
        .unwrap();
        assert_eq!(named.profile, Profile::IsolatedNamed("aB1_-".repeat(12)));

        for bad in [
            json!({"profile":""}),
            json!({"profile":"default"}),
            json!({"profile":"isolated:"}),
            json!({"profile":"isolated:../secret"}),
            json!({"profile":"isolated:a/b"}),
            json!({"profile":"isolated:a\\b"}),
            json!({"profile":"isolated:."}),
            json!({"profile":"isolated:.."}),
            json!({"profile":"isolated:with space"}),
            json!({"profile": format!("isolated:{}", "x".repeat(65))}),
            json!({"profile":123}),
            json!({"profile":null}),
            json!({"profile":"isolated","pid":7}),
            json!({"profile":"isolated","app":"Google Chrome"}),
            json!({"profile":"isolated","window_id":1}),
            json!({"profile":"isolated:work","pid":7}),
            json!({"window_id":0,"pid":7}),
            json!({"window_id":-1,"pid":7}),
            json!({"window_id":"7","pid":7}),
            json!({"window_id":7}),
        ] {
            assert!(Request::parse(&bad, d).is_err(), "{bad}");
        }
    }

    #[test]
    fn declarative_steps_validate_before_dispatch() {
        let d = ImageDefaults::default();
        for args in [
            json!({"steps":[{"navigate":"https://example.org/path?q=1"}]}),
            json!({"steps":[{"navigate":"about:blank"}]}),
            json!({"steps":[{"click":{"selector":"#save"}}]}),
            json!({"steps":[{"click":{"x":12,"y":34.5}}]}),
            json!({"steps":[{"type":{"text":"hello"}}]}),
            json!({"steps":[{"type":{"text":"Ada","selector":"#name","replace":true}}]}),
            json!({"steps":[{"type":{"text":"","selector":"#name","replace":true}}]}),
            json!({"steps":[{"scroll":{"direction":"down"}}]}),
            json!({"steps":[{"scroll":{"direction":"up","amount":600,"x":100,"y":200}}]}),
            json!({"steps":[{"scroll":{"direction":"left"}},{"scroll":{"direction":"right"}}]}),
        ] {
            assert!(Request::parse(&args, d).is_ok(), "{args}");
        }
        for bad in [
            json!({"navigate":""}),
            json!({"navigate":"javascript:alert(1)"}),
            json!({"navigate":"file:///etc/passwd"}),
            json!({"navigate":"chrome://settings"}),
            json!({"navigate":" https://example.org "}),
            json!({"navigate":"https://example.org\n"}),
            json!({"navigate":"data:text/html,hi"}),
            json!({"click":{}}),
            json!({"click":{"selector":" "}}),
            json!({"click":{"selector":"x".repeat(MAX_SELECTOR + 1)}}),
            json!({"click":{"x":10}}),
            json!({"click":{"x":-1,"y":10}}),
            json!({"click":{"selector":"#a","x":1,"y":2}}),
            json!({"type":{}}),
            json!({"type":{"text":""}}),
            json!({"type":{"text":"hi","selector":""}}),
            json!({"type":{"text":"hi","selector":null}}),
            json!({"type":{"text":"hi","extra":1}}),
            json!({"scroll":{}}),
            json!({"scroll":{"direction":"diagonal"}}),
            json!({"scroll":{"direction":"down","amount":0}}),
            json!({"scroll":{"direction":"down","amount":-5}}),
            json!({"scroll":{"direction":"down","amount":MAX_SCROLL_AMOUNT + 1.0}}),
            json!({"scroll":{"direction":"down","x":10}}),
            json!({"scroll":{"direction":"down","x":10,"y":-1}}),
            json!({"scroll":{"direction":"down","amount":null}}),
            json!({"navigate":"https://example.org","eval":"1"}),
        ] {
            let error = Request::parse(&json!({"steps":[bad.clone()]}), d)
                .err()
                .unwrap_or_else(|| panic!("expected error for {bad}"));
            assert!(error.to_string().contains("step 1"), "{bad}: {error}");
        }
    }
}
