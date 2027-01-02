// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The `browser` tool's arguments, all checked before a window is chosen or
//! any step runs.

use crate::{camera::Capture, program::check_query};
use anyhow::{bail, ensure, Context, Result};
use cua_driver_core::browser::{
    is_valid_isolated_profile_name, is_valid_navigation_url, MAX_VIEW_QUERY_CHARS,
};
use cua_driver_core::image_defaults::ImageDefaults;
use serde::Deserialize;
use serde_json::{json, Map, Value};

const MAX_STEPS: usize = 20;
const MAX_CODE: usize = 65_536;
const MAX_WIDTH: u32 = 1920;
const MAX_SELECTOR: usize = 1_024;
const MAX_SCROLL_AMOUNT: f64 = 50_000.0;
const MAX_PROFILE_LEN: usize = "isolated:".len() + 64;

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
        for key in ["type", "scroll", "click"] {
            let mut fields = value[key].as_object().into_iter().flatten();
            if let Some((field, _)) = fields.find(|(_, value)| value.is_null()) {
                bail!("{key}.{field} cannot be null");
            }
        }
        let step = Self::deserialize(value).context(
            "expected one of {cdp, params?}, {eval}, {tab}, {navigate}, {click}, {type}, {scroll}",
        )?;
        let names_element =
            |selector: &str| !selector.trim().is_empty() && selector.len() <= MAX_SELECTOR;
        let on_page = |x: f64, y: f64| x >= 0.0 && y >= 0.0;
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
            Self::Click {
                click: ClickTarget::Selector { selector },
            } => ensure!(
                names_element(selector),
                "click.selector must be 1 to {MAX_SELECTOR} bytes"
            ),
            Self::Click {
                click: ClickTarget::Point { x, y },
            } => ensure!(
                on_page(*x, *y),
                "click.x and click.y must be finite non-negative numbers"
            ),
            Self::Type { input } => {
                ensure!(
                    input.text.len() <= MAX_CODE,
                    "type.text must be at most {MAX_CODE} bytes"
                );
                ensure!(
                    input.replace || !input.text.is_empty(),
                    "type.text must be non-empty unless replace is true"
                );
                ensure!(
                    input.selector.as_deref().is_none_or(names_element),
                    "type.selector must be 1 to {MAX_SELECTOR} bytes"
                );
            }
            Self::Scroll { scroll } => {
                ensure!(
                    scroll
                        .amount
                        .is_none_or(|by| by > 0.0 && by <= MAX_SCROLL_AMOUNT),
                    "scroll.amount must be greater than 0 and at most {MAX_SCROLL_AMOUNT}"
                );
                match (scroll.x, scroll.y) {
                    (None, None) => {}
                    (Some(x), Some(y)) => ensure!(
                        on_page(x, y),
                        "scroll.x and scroll.y must be finite non-negative numbers"
                    ),
                    _ => bail!("scroll.x and scroll.y must be passed together"),
                }
            }
        }
        Ok(step)
    }
}

/// Which browser profile the caller asked for.
#[derive(Debug, PartialEq)]
pub(super) enum Profile {
    Existing,
    /// One the driver owns. Without a name it is deleted with its browser.
    Isolated(Option<String>),
}

impl Profile {
    fn parse(given: &str) -> Result<Self> {
        match given.split_once(':') {
            None if given == "existing" => Ok(Self::Existing),
            None if given == "isolated" => Ok(Self::Isolated(None)),
            Some(("isolated", name)) => {
                ensure!(
                    is_valid_isolated_profile_name(name),
                    "isolated profile name must be 1-64 ASCII letters, digits, '-' or '_'"
                );
                Ok(Self::Isolated(Some(name.to_owned())))
            }
            _ => bail!("profile must be \"existing\", \"isolated\", or \"isolated:<name>\""),
        }
    }
}

pub(crate) struct Request {
    pid: Option<u32>,
    app: Option<String>,
    pub(super) window_id: Option<u64>,
    pub(super) profile: Option<Profile>,
    pub(super) steps: Vec<Step>,
    pub(super) tab: Option<String>,
    pub(super) query: Option<String>,
    pub(super) capture: Option<Capture>,
}

impl Request {
    pub(crate) fn len(&self) -> usize {
        self.steps.len()
    }

    /// Whether the caller named the browser to use.
    pub(super) fn names_browser(&self) -> bool {
        self.pid.is_some() || self.app.is_some()
    }

    pub(super) fn matches(&self, pid: u32, name: &str) -> bool {
        let app = self.app.as_ref();
        self.pid.is_none_or(|own| own == pid)
            && app.is_none_or(|app| name.eq_ignore_ascii_case(app))
    }

    pub(crate) fn parse(args: &Value, defaults: ImageDefaults) -> Result<Self> {
        for (key, value) in args.as_object().context("expected an options object")? {
            let options =
                "pid app window_id profile steps tab query image format quality max_width";
            ensure!(
                options.split(' ').any(|known| known == key),
                "unknown option {key}"
            );
            ensure!(!value.is_null(), "{key} cannot be null");
        }
        let text = |key: &str| match args.get(key).map(Value::as_str) {
            Some(None) => bail!("{key} must be a string"),
            Some(Some(text)) => Ok(Some(text.to_owned())),
            None => Ok(None),
        };
        let positive = |pid: &Value| u32::try_from(pid.as_u64()?).ok().filter(|pid| *pid > 0);
        let pid = args.get("pid").map(positive);
        ensure!(pid != Some(None), "pid must be a positive process ID");
        let app = text("app")?.map(|app| app.trim().to_owned());
        ensure!(
            app.as_deref() != Some(""),
            "app must be a non-empty browser name"
        );
        ensure!(
            pid.is_none() || app.is_none(),
            "use either pid or app, not both"
        );
        let window_id = args.get("window_id").map(Value::as_u64);
        ensure!(
            !matches!(window_id, Some(None | Some(0))),
            "window_id must be a positive integer"
        );
        let names_browser = pid.is_some() || app.is_some();
        let profile = args.get("profile");
        let profile = profile.map(|given| Profile::parse(given.as_str().unwrap_or_default()));
        let profile = profile.transpose()?;
        ensure!(
            !matches!(profile, Some(Profile::Isolated(_)))
                || !(names_browser || window_id.is_some()),
            "isolated profile cannot be combined with pid, app, or window_id"
        );
        ensure!(
            window_id.is_none() || names_browser,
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
        let tab = text("tab")?;
        ensure!(
            tab.as_ref().is_none_or(|tab| !tab.trim().is_empty()),
            "expected a tab id from the tab list"
        );
        let query = text("query")?;
        query.as_deref().map_or(Ok(()), check_query)?;
        let capture = match args.get("image").map(Value::as_bool) {
            Some(None) => bail!("image must be boolean"),
            Some(Some(true)) => Some(Capture::parse(args, defaults)?),
            _ => {
                let unused = |key: &&str| args.get(key).is_none();
                ensure!(
                    ["format", "quality", "max_width"].iter().all(unused),
                    "image options require image:true"
                );
                None
            }
        };
        ensure!(
            capture.is_none_or(|capture| capture.max_dim <= MAX_WIDTH),
            "max_width must be at most {MAX_WIDTH}"
        );
        Ok(Self {
            pid: pid.flatten(),
            app,
            window_id: window_id.flatten(),
            profile,
            steps,
            tab,
            query,
            capture,
        })
    }
}

pub(crate) fn tool() -> Value {
    let tab = json!({"type":"string","minLength":1});
    let selector = json!({"type":"string","minLength":1,"maxLength":MAX_SELECTOR});
    let coord = json!({"type":"number","minimum":0});
    let step = |key: &str, properties: Value| json!({"type":"object","properties":properties,"required":[key],"additionalProperties":false});
    json!({
        "name":"browser",
        "description":"Pass pid or app (with optional window_id) to select a visible browser and focus it if allowed, or pass profile:\"isolated\" (or \"isolated:<name>\") to launch and reuse a fresh driver-owned browser. apps shows browser.cdp, browser.endpoint and can_launch_isolated. Attaching to the user's own browser needs profile:\"existing\" the first time, and remote debugging already enabled. For unavailable browsers use profile:\"isolated\" or computer. {} stays in the attached browser and shows tabs, CSS controls @(x,y), text and changes. query searches the full page (a|b). image:true adds a screenshot. steps (1-20) run in order until error: navigate (http/https URL or about:blank), click ({selector} or {x,y}), type ({text, selector?, replace?}), scroll ({direction, amount?, x?, y?}), eval JS in page V8 (awaited), cdp e.g. Page.reload or trusted Input.*, tab by id.",
        "annotations":{"readOnlyHint":false,"destructiveHint":true,"openWorldHint":true},
        "inputSchema":{"type":"object","additionalProperties":false,"properties":{
            "pid":{"type":"integer","minimum":1,"maximum":u32::MAX,"description":"Browser process from apps."},
            "app":{"type":"string","minLength":1,"description":"Exact app name from apps, case insensitive."},
            "window_id":{"type":"integer","minimum":1,"description":"Explicit window ID from apps, combined with pid or app."},
            "profile":{"type":"string","minLength":1,"maxLength":MAX_PROFILE_LEN,"pattern":"^(existing|isolated|isolated:[A-Za-z0-9_-]{1,64})$","description":"Browser profile: \"existing\" attaches to an already-running browser with the user's own accounts; \"isolated\" launches a fresh throwaway browser; \"isolated:<name>\" (1-64 ASCII letters, digits, '-' or '_') reuses a named driver-owned profile."},
            "steps":{"type":"array","minItems":1,"maxItems":MAX_STEPS,"description":"Stops on error.","items":{"oneOf":[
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
            "tab":{"type":"string","minLength":1,"description":"Tab ID to work in."},
            "query":{"type":"string","minLength":1,"maxLength":MAX_VIEW_QUERY_CHARS,"description":"Full-page search, a|b for either."},
            "image":{"type":"boolean","description":"Add a screenshot."},
            "format":{"type":"string","enum":["png","jpeg"],"description":"Image format."},
            "quality":{"type":"integer","minimum":1,"maximum":95,"description":"JPEG only."},
            "max_width":{"type":"integer","minimum":1,"maximum":MAX_WIDTH,"description":"Pixel cap."}
        }}
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_process_selectors_are_exact_and_exclusive() {
        let parse = |args: &Value| Request::parse(args, ImageDefaults::default());
        assert!(parse(&json!({})).unwrap().matches(12, "Chrome"));
        let pid = parse(&json!({"pid":12})).unwrap();
        assert!(pid.names_browser() && pid.matches(12, "Chrome"));
        assert!(!pid.matches(13, "Chrome"));
        let app = parse(&json!({"app":"  google CHROME "})).unwrap();
        assert!(app.matches(12, "Google Chrome"));
        assert!(!app.matches(12, "Google Chrome Canary"));
        for args in [
            json!({"pid":1,"app":"Chrome"}),
            json!({"pid":0}),
            json!({"pid":"1"}),
            json!({"app":" "}),
            json!({"app":null}),
        ] {
            assert!(parse(&args).is_err(), "{args}");
        }
    }

    #[test]
    fn images_share_the_session_defaults_and_explicit_overrides_with_computer() {
        use crate::program::Turn;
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
        assert_eq!(ok.profile, None);
        assert_eq!(ok.window_id, None);

        let existing =
            Request::parse(&json!({"profile":"existing","pid":7,"window_id":42}), d).unwrap();
        assert_eq!(existing.profile, Some(Profile::Existing));
        assert_eq!(existing.window_id, Some(42));

        let iso = Request::parse(&json!({"profile":"isolated"}), d).unwrap();
        assert_eq!(iso.profile, Some(Profile::Isolated(None)));

        let named = Request::parse(
            &json!({"profile": format!("isolated:{}", "aB1_-".repeat(12))}),
            d,
        )
        .unwrap();
        let name = Some("aB1_-".repeat(12));
        assert_eq!(named.profile, Some(Profile::Isolated(name)));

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
