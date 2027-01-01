// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A policy is one ordered decision list. The machine and each client own
//! independent lists. The most restrictive of their first matches wins.
mod admission;
mod excluded_apps;
mod floor;
pub(crate) use floor::UserFloor;
mod legacy;
mod manifest;
mod startup;

pub use crate::browser::grants::*;
use crate::{
    action_record::RequestedDelivery,
    browser::ProcessFingerprint,
    command::Target,
    os::{Launch, PermissionRequest},
};
pub use excluded_apps::ExcludedAppsPolicy;
pub(crate) use excluded_apps::{excluded_target, Exclusions};
use serde::{Deserialize, Serialize};
use serde_json::Value;
pub use startup::*;
use std::{collections::BTreeMap, sync::Arc, time::Duration};

pub type ToolId = String;
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    Ask,
    #[default]
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    Background,
    Foreground,
}

/// New rules constrain the actual route. Existing file policies described
/// the requested mode, even when desktop coordinates imply foreground input.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(from = "Delivery")]
pub enum DeliveryMatch {
    Effective(Delivery),
    Requested(Delivery),
}

impl From<Delivery> for DeliveryMatch {
    fn from(value: Delivery) -> Self {
        Self::Effective(value)
    }
}

/// Fields in a rule are conjunctive. Native identity and live browser origins
/// come from the adapter. They cannot be supplied as evidence by a caller.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Match {
    pub tool: ToolId,
    pub delivery: Option<DeliveryMatch>,
    pub app: Option<String>,
    #[serde(alias = "bundle")]
    pub bundle_id: Option<String>,
    pub pid: Option<u32>,
    #[serde(alias = "window")]
    pub window_id: Option<u64>,
    #[serde(alias = "target_id")]
    pub browser: Option<String>,
    #[serde(alias = "tab", alias = "tab_ref")]
    pub tab_id: Option<String>,
    pub origin: Option<String>,
    #[serde(default)]
    pub constraints: BTreeMap<String, Constraint>,
    // Only trusted document compilers can install native resource predicates.
    #[serde(skip)]
    native: Option<fn(&Evidence<'_>) -> bool>,
    #[serde(skip)]
    outside: Option<Arc<manifest::CapabilityManifest>>,
    #[serde(skip)]
    excluded: Option<Arc<excluded_apps::ExclusionRule>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub decision: Decision,
    #[serde(flatten)]
    pub when: Match,
}

impl Rule {
    pub fn new(tool: impl Into<String>, decision: Decision) -> Self {
        Self {
            when: Match {
                tool: tool.into(),
                ..Default::default()
            },
            decision,
        }
    }
}

/// Missing matches, including the empty policy, deny. Durations start when
/// installed. A capability manifest additionally keeps its original deadline.
#[derive(Debug, Clone, Default)]
pub struct Policy {
    pub rules: Vec<Rule>,
    pub ttl: Option<Duration>,
    pub idle_timeout: Option<Duration>,
}

/// Flat intersection of independently authored documents. The absence of an
/// optional ceiling is the identity. A present empty document is never one.
#[derive(Debug, Clone, Default)]
pub struct Restrictions(Arc<[Arc<Policy>]>);

impl From<Policy> for Restrictions {
    fn from(policy: Policy) -> Self {
        Self(Arc::new([Arc::new(policy)]))
    }
}
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Constraint {
    #[serde(default)]
    optional: bool,
    min: Option<f64>,
    max: Option<f64>,
    max_length: Option<usize>,
    #[serde(default, deserialize_with = "pattern")]
    pattern: Option<regex::Regex>,
    allowed: Option<Vec<Value>>,
    items: Option<Box<Self>>,
}
fn pattern<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<regex::Regex>, D::Error> {
    regex::Regex::new(&String::deserialize(d)?)
        .map(Some)
        .map_err(serde::de::Error::custom)
}
impl Constraint {
    fn valid(&self) -> bool {
        (self.min.is_some()
            || self.max.is_some()
            || self.max_length.is_some()
            || self.pattern.is_some()
            || self.allowed.is_some()
            || self.items.is_some())
            && self.min.zip(self.max).is_none_or(|(a, b)| a <= b)
            && self.items.as_deref().is_none_or(Self::valid)
    }
    fn matches(&self, v: Option<&Value>) -> bool {
        let Some(v) = v else { return self.optional };
        self.min.is_none_or(|x| v.as_f64().is_some_and(|n| n >= x))
            && self.max.is_none_or(|x| v.as_f64().is_some_and(|n| n <= x))
            && self.max_length.is_none_or(|x| {
                v.as_str()
                    .map(|s| s.chars().count())
                    .or_else(|| v.as_array().map(Vec::len))
                    .is_some_and(|n| n <= x)
            })
            && self
                .pattern
                .as_ref()
                .is_none_or(|r| v.as_str().is_some_and(|s| r.is_match(s)))
            && self.allowed.as_ref().is_none_or(|a| a.contains(v))
            && self.items.as_ref().is_none_or(|c| {
                v.as_array()
                    .is_some_and(|a| a.iter().all(|x| c.matches(Some(x))))
            })
    }
}

/// Borrow native requests directly. Only arbitrary rule constraints, an
/// actual consent prompt, or an armed recorder need a JSON projection.
#[derive(Clone, Copy)]
pub(crate) enum Arguments<'a> {
    Wire(&'a Value, Option<RequestedDelivery>),
    Apps,
    Permissions(PermissionRequest),
    Kill(u32),
    Launch(&'a Launch),
}
impl<'a> Arguments<'a> {
    fn wire(args: &'a Value) -> Self {
        Self::Wire(args, Target::delivery_from_args(args))
    }

    pub(crate) fn json(self) -> std::borrow::Cow<'a, Value> {
        use serde_json::json;
        use std::borrow::Cow::{Borrowed, Owned};
        match self {
            Self::Wire(args, _) => Borrowed(args),
            Self::Apps => Borrowed(&Value::Null),
            Self::Permissions(p) => {
                Owned(json!({"prompt":p.prompt,"probe_direct_capture":p.probe_capture}))
            }
            Self::Kill(pid) => Owned(json!({"pid":pid})),
            Self::Launch(l) => Owned(json!({
                "launch_path":l.launch_path, "path":l.path, "bundle_id":l.bundle_id,
                "name":l.name, "aumid":l.aumid, "urls":l.urls,
                "additional_arguments":l.additional_arguments, "start_minimized":l.start_minimized,
                "creates_new_application_instance":l.creates_new_instance,
                "webkit_inspector_port":l.webkit_inspector_port
            })),
        }
    }
    fn satisfies(self, tool: &str, constraints: &BTreeMap<String, Constraint>) -> bool {
        if constraints.is_empty() {
            return true;
        }
        let args = self.json();
        constraints.iter().all(|(key, c)| {
            let value = args.get(key);
            c.matches(value) || c.optional && value.is_some_and(|v| self.leaves_out(tool, v))
        })
    }
    /// Whether the call leaves out an argument with this value. Tools read
    /// null as an omitted argument, so a rule must too, or a null would escape
    /// a deny rule for calls without it. A typed launch has no omitted fields:
    /// an empty list or `false` there is what the wire decoder fills in. Only
    /// `set_config` gives null a meaning: it resets the setting.
    fn leaves_out(self, tool: &str, value: &Value) -> bool {
        value.is_null() && tool != "set_config"
            || matches!(self, Self::Launch(_))
                && (value == &Value::Bool(false) || value.as_array().is_some_and(Vec::is_empty))
    }
}

/// Only facts authenticated by the driver may supplement public arguments.
#[derive(Default)]
pub(crate) struct Evidence<'a> {
    pub process: Option<&'a ProcessFingerprint>,
    pub launched: bool,
    pub existing_profile: bool,
    pub internal_view: bool,
    pub bundle: Option<&'a str>,
    pub names: &'a [String],
    pub pid: Option<u32>,
    pub window_id: Option<u64>,
    pub origin: Option<&'a str>,
}

impl Arguments<'_> {
    pub(crate) fn delivery(self, tool: &str) -> Option<Delivery> {
        if let Self::Wire(args, _) = self {
            if crate::lanes::is_physical_desktop_action(tool)
                && crate::screen_lock::scope_for_args(args)
                    == crate::screen_lock::LockScope::DesktopInput
            {
                return Some(Delivery::Foreground);
            }
        }
        self.requested_delivery(tool)
    }

    fn requested_delivery(self, tool: &str) -> Option<Delivery> {
        let requested = match self {
            Self::Wire(_, mode) => mode,
            _ => None,
        };
        if matches!(tool, "bring_to_front" | "select_browser_tab")
            || requested == Some(RequestedDelivery::Foreground)
        {
            Some(Delivery::Foreground)
        } else if requested.is_some() || crate::lanes::is_physical_desktop_action(tool) {
            Some(Delivery::Background)
        } else {
            None
        }
    }
}

impl Match {
    fn for_tool(&self, tool: &str) -> bool {
        self.tool == "*" || self.tool == tool
    }

    fn conditional(&self) -> bool {
        self.delivery.is_some() || self.scoped()
    }

    fn scoped(&self) -> bool {
        self.app.is_some()
            || self.bundle_id.is_some()
            || self.pid.is_some()
            || self.window_id.is_some()
            || self.browser.is_some()
            || self.tab_id.is_some()
            || self.origin.is_some()
            || !self.constraints.is_empty()
            || self.native.is_some()
            || self.outside.is_some()
            || self.excluded.is_some()
    }

    fn matches(&self, tool: &str, args: Arguments<'_>, facts: &Evidence<'_>) -> bool {
        if !self.for_tool(tool) {
            return false;
        }
        if !self.conditional() {
            return true;
        }
        if self.delivery.is_some_and(|predicate| match predicate {
            DeliveryMatch::Effective(d) => Some(d) != args.delivery(tool),
            DeliveryMatch::Requested(d) => Some(d) != args.requested_delivery(tool),
        }) || self.native.is_some_and(|predicate| !predicate(facts))
            || !args.satisfies(tool, &self.constraints)
        {
            return false;
        }
        if self
            .outside
            .as_ref()
            .is_some_and(|scope| scope.contains(tool, args, facts))
        {
            return false;
        }
        if let Some(exclusion) = &self.excluded {
            return exclusion.matches(facts);
        }
        let raw = match args {
            Arguments::Wire(v, _) => v,
            _ => &Value::Null,
        };
        let pid = facts.pid.or_else(|| match args {
            Arguments::Kill(id) => Some(id),
            _ => raw["pid"].as_u64().and_then(|v| v.try_into().ok()),
        });
        let window = facts.window_id.or_else(|| raw["window_id"].as_u64());
        if self.pid.is_some_and(|id| Some(id) != pid)
            || self.window_id.is_some_and(|id| {
                Some(id) != window
                    || raw["drags"].as_array().is_some_and(|drags| {
                        drags
                            .iter()
                            .any(|drag| drag["window_id"].as_u64() != Some(id))
                    })
            })
        {
            return false;
        }
        // A selector must constrain the field the addressed tool actually
        // consumes. A similarly named argument cannot stand in for it.
        let target_key = if tool == "get_browser_state" {
            "refresh_target_id"
        } else {
            "target_id"
        };
        let tab_key = if tool == "select_browser_tab" {
            "tab_ref"
        } else {
            "tab_id"
        };
        if self
            .browser
            .as_deref()
            .is_some_and(|id| raw[target_key] != id)
            || self.tab_id.as_deref().is_some_and(|id| raw[tab_key] != id)
        {
            return false;
        }
        if tool == "launch_app" && (self.bundle_id.is_some() || self.app.is_some()) {
            // No process exists yet. Match only an unambiguous launch by
            // name or bundle. Never accept a second platform-specific path.
            let launch = args.json();
            if ["path", "launch_path", "aumid"]
                .iter()
                .any(|k| !launch[*k].is_null())
                || !launch["name"].is_null() && !launch["bundle_id"].is_null()
                || self
                    .bundle_id
                    .as_deref()
                    .is_some_and(|id| launch["bundle_id"] != id)
                || self
                    .app
                    .as_deref()
                    .is_some_and(|name| launch["name"] != name)
            {
                return false;
            }
        } else if self
            .bundle_id
            .as_deref()
            .is_some_and(|id| facts.bundle != Some(id))
            || self
                .app
                .as_deref()
                .is_some_and(|name| !facts.names.iter().any(|n| n.eq_ignore_ascii_case(name)))
        {
            return false;
        }
        if let Some(origin) = self.origin.as_deref() {
            if facts.origin != Some(origin)
                || raw["method"] == "Page.navigate"
                    && raw["params"]["url"]
                        .as_str()
                        .and_then(manifest::origin)
                        .as_deref()
                        != Some(origin)
            {
                return false;
            }
        }
        true
    }
}

impl Policy {
    /// The live format is deliberately separate from the legacy file syntax.
    pub fn from_json(value: Value) -> Result<Self, String> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Input {
            rules: Vec<Rule>,
            ttl_ms: Option<u64>,
            idle_timeout_ms: Option<u64>,
        }
        // serde's Option treats explicit null as omission. In a live
        // policy that could turn a missing window pin into a wildcard.
        fn invalid_constraint(value: &Value) -> bool {
            value
                .as_object()
                .is_some_and(|fields| fields.values().any(Value::is_null))
                || value.get("items").is_some_and(invalid_constraint)
        }
        let has_null = |v: &Value| {
            v.as_object()
                .is_some_and(|fields| fields.values().any(Value::is_null))
        };
        if has_null(&value)
            || value["rules"].as_array().is_some_and(|rules| {
                rules.iter().any(|rule| {
                    has_null(rule)
                        || rule["constraints"]
                            .as_object()
                            .is_some_and(|c| c.values().any(invalid_constraint))
                })
            })
        {
            return Err("null is not a policy predicate or lifetime".into());
        }
        let Input {
            mut rules,
            ttl_ms,
            idle_timeout_ms,
        } = serde_json::from_value(value).map_err(|e| e.to_string())?;
        if ttl_ms == Some(0)
            || idle_timeout_ms == Some(0)
            || ttl_ms
                .zip(idle_timeout_ms)
                .is_some_and(|(ttl, idle)| idle > ttl)
        {
            return Err("invalid policy lifetime".into());
        }
        for rule in &mut rules {
            let m = &mut rule.when;
            if m.tool.trim().is_empty()
                || m.pid == Some(0)
                || m.window_id == Some(0)
                || [&m.app, &m.bundle_id, &m.browser, &m.tab_id]
                    .into_iter()
                    .flatten()
                    .any(|v| v.trim().is_empty())
                || !m.constraints.values().all(Constraint::valid)
            {
                return Err("invalid policy rule or constraint".into());
            }
            if let Some(origin) = &mut m.origin {
                let url =
                    url::Url::parse(origin).map_err(|_| "expected an HTTP or HTTPS origin")?;
                if !matches!(url.scheme(), "http" | "https")
                    || url.path() != "/"
                    || url.query().is_some()
                    || url.fragment().is_some()
                    || !url.username().is_empty()
                    || url.password().is_some()
                {
                    return Err(
                        "expected an HTTP or HTTPS origin without a path or credentials".into(),
                    );
                }
                *origin = url.origin().ascii_serialization();
            }
        }
        Ok(Self {
            rules,
            ttl: ttl_ms.map(Duration::from_millis),
            idle_timeout: idle_timeout_ms.map(Duration::from_millis),
        })
    }

    fn first(&self, tool: &str, args: Arguments<'_>, facts: &Evidence) -> Option<&Rule> {
        self.rules
            .iter()
            .find(|rule| rule.when.matches(tool, args, facts))
    }

    pub fn decision(&self, tool: &str, args: &Value) -> Decision {
        self.verdict(tool, Arguments::wire(args), &Evidence::default())
    }

    pub(crate) fn verdict(
        &self,
        tool: &str,
        args: Arguments<'_>,
        facts: &Evidence<'_>,
    ) -> Decision {
        self.first(tool, args, facts)
            .map_or(Decision::Deny, |rule| rule.decision)
    }

    fn listable(&self, tool: &str) -> bool {
        self.rules
            .iter()
            .filter(|r| r.when.for_tool(tool))
            .find(|r| r.decision != Decision::Deny || !r.when.conditional())
            .is_some_and(|r| r.decision != Decision::Deny)
    }

    fn manifest(&self) -> Option<&manifest::CapabilityManifest> {
        self.rules.iter().find_map(|r| r.when.outside.as_deref())
    }
}

impl Restrictions {
    pub fn intersect(&self, other: &Self) -> Self {
        if self.0.is_empty() {
            return other.clone();
        }
        if other.0.is_empty() {
            return self.clone();
        }
        // Legacy singleton delivery sets with an empty intersection denied
        // even tools without a delivery mode and advertised an empty roster.
        let blocked = |r: &Self| {
            r.0.iter()
                .find_map(|p| match p.rules.first()?.when.delivery {
                    Some(DeliveryMatch::Requested(d)) => Some(d),
                    _ => None,
                })
        };
        if blocked(self)
            .zip(blocked(other))
            .is_some_and(|(a, b)| a != b)
        {
            return Policy::default().into();
        }
        Self(self.0.iter().chain(other.0.iter()).cloned().collect())
    }

    pub fn decision(&self, tool: &str, args: &Value) -> Decision {
        self.check(tool, args, &Evidence::default())
            .unwrap_or(Decision::Deny)
    }

    pub(crate) fn check(
        &self,
        tool: &str,
        args: &Value,
        facts: &Evidence,
    ) -> Result<Decision, String> {
        self.check_under(self, tool, Arguments::wire(args), facts)
    }

    pub(crate) fn check_under(
        &self,
        base: &Self,
        tool: &str,
        args: Arguments<'_>,
        facts: &Evidence,
    ) -> Result<Decision, String> {
        // Only an explicit matching allow from the trusted base admits extensions.
        if crate::wire::reviewed_class(tool).is_none()
            && !base.rules().any(|r| {
                r.when.tool != "*"
                    && r.decision == Decision::Allow
                    && r.when.matches(tool, args, facts)
            })
        {
            return Err(format!("Permission denied: unreviewed tool '{tool}'"));
        }
        let mut verdict = Decision::Allow;
        for policy in self.0.iter() {
            let first = policy.first(tool, args, facts);
            let decision = first.map_or(Decision::Deny, |rule| rule.decision);
            if decision == Decision::Deny {
                return Err(if policy.manifest().is_none() {
                    format!("Permission denied: tool '{tool}' denied by policy")
                } else if first.is_some_and(|r| r.when.outside.is_none()) {
                    format!("capability manifest denies tool '{tool}'")
                } else {
                    format!("tool '{tool}' is outside the capability manifest")
                });
            }
            verdict = verdict.max(decision);
        }
        Ok(verdict)
    }

    pub fn listable(&self, tool: &str) -> bool {
        self.0.iter().all(|p| p.listable(tool))
    }
    fn rules(&self) -> impl Iterator<Item = &Rule> {
        self.0.iter().flat_map(|policy| &policy.rules)
    }
    fn manifests(&self) -> impl Iterator<Item = &manifest::CapabilityManifest> {
        self.0.iter().filter_map(|p| p.manifest())
    }
    pub(crate) fn needs_app(&self) -> bool {
        self.rules()
            .any(|r| r.when.app.is_some() || r.when.bundle_id.is_some() || r.when.outside.is_some())
    }
    pub(crate) fn needs_origin(&self) -> bool {
        self.rules()
            .any(|r| r.when.origin.is_some() || r.when.outside.is_some())
    }
    pub fn bounded(&self) -> bool {
        self.manifests().next().is_some()
    }
    pub fn path_touches_denied(&self, path: &std::path::Path) -> bool {
        self.manifests().any(|m| m.denied(path))
    }
    pub fn authorize_browser_url(&self, url: &str) -> Result<(), String> {
        if self.manifests().all(|m| m.origin(url)) {
            Ok(())
        } else {
            Err("browser origin is outside the capability manifest".into())
        }
    }
    pub(crate) fn ttl(&self) -> Option<Duration> {
        self.0.iter().filter_map(|p| p.ttl).min()
    }
    pub(crate) fn manifest_remaining(&self) -> Option<Duration> {
        self.manifests()
            .filter_map(|m| m.expires)
            .min()
            .map(|end| Duration::from_millis(end.saturating_sub(now_unix_ms()) as u64))
    }
    pub fn idle_timeout(&self) -> Option<Duration> {
        self.0.iter().filter_map(|p| p.idle_timeout).min()
    }
    pub fn is_expired(&self) -> bool {
        self.manifests()
            .any(|m| m.expires.is_some_and(|end| now_unix_ms() >= end))
    }
    pub fn validate_for_mode(&self, mode: PermissionMode) -> Result<(), String> {
        if mode == PermissionMode::Bounded
            && self
                .manifests()
                .any(|m| m.expires.is_none() || m.idle.is_none())
        {
            return Err(
                "bounded mode requires capability manifest expires_after and idle_timeout".into(),
            );
        }
        if self.is_expired() {
            return Err("capability manifest expired".into());
        }
        if mode != PermissionMode::Bounded && self.manifests().any(|m| m.version < 3) {
            return Err("legacy capability manifest mode must be bounded".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn live_rules_are_ordered_and_empty_or_invalid_input_cannot_grant() {
        let policy = Policy::from_json(json!({"rules":[
            {"tool":"click", "delivery":"background", "pid":7, "window_id":11, "decision":"allow"},
            {"tool":"click", "delivery":"background", "decision":"ask"},
            {"tool":"*", "decision":"deny"}
        ]}))
        .unwrap();
        let verdict = |pid, window, mode| {
            policy.decision(
                "click",
                &json!({"pid":pid, "window_id":window, "delivery_mode":mode}),
            )
        };
        assert_eq!(verdict(7, 11, "background"), Decision::Allow);
        assert_eq!(verdict(7, 12, "background"), Decision::Ask);
        assert_eq!(verdict(9, 11, "foreground"), Decision::Deny);
        assert_eq!(
            Policy::default().decision("list_apps", &json!({})),
            Decision::Deny
        );
        for bad in [
            json!(null),
            json!({}),
            json!({"rules":[{"tool":"*","decision":"allow","pidz":1}]}),
            json!({"rules":[{"tool":"*","decision":"allow","delivery":"both"}]}),
            json!({"rules":[{"tool":"*","decision":"allow","constraints":{"x":{"min":2,"max":1}}}]}),
            json!({"rules":[],"ttl_ms":0}),
            json!({"rules":[{"tool":"*","decision":"allow","constraints":{"x":{"items":{"min":null,"max":5}}}}]}),
            json!({"rules":[{"tool":"*","decision":"allow","pid":null}]}),
            json!({"rules":[{"tool":"*","decision":"allow","origin":"https://example.org/private"}]}),
            json!({"rules":[{"tool":"*","decision":"allow","origin":"https://example.org/#one"}]}),
            json!({"rules":[{"tool":"*","decision":"allow","origin":"https://user@example.org"}]}),
        ] {
            assert!(Policy::from_json(bad.clone()).is_err(), "{bad}");
        }
    }
    #[test]
    fn origin_and_app_scopes_require_native_evidence() {
        let policy = Policy::from_json(json!({"rules":[
            {"tool":"browser_cdp","tab_id":"a","browser":"b","origin":"https://example.org","decision":"allow"},
            {"tool":"click","bundle_id":"example.editor","decision":"allow"}
        ]})).unwrap();
        let rules = Restrictions::from(policy);
        let mut tab = json!({"target_id":"b","tab_id":"a","origin":"https://example.org"});
        assert_eq!(rules.decision("browser_cdp", &tab), Decision::Deny);
        let facts = Evidence {
            origin: Some("https://example.org"),
            bundle: Some("example.editor"),
            ..Default::default()
        };
        assert_eq!(
            rules.check("browser_cdp", &tab, &facts),
            Ok(Decision::Allow)
        );
        tab["tab_ref"] = json!("a");
        tab["tab_id"] = json!("other");
        assert_eq!(
            rules.check("browser_cdp", &tab, &facts),
            Err("Permission denied: tool 'browser_cdp' denied by policy".into())
        );
        tab["tab_id"] = json!("a");
        tab["method"] = json!("Page.navigate");
        tab["params"] = json!({"url":"https://other.example"});
        assert!(rules.check("browser_cdp", &tab, &facts).is_err());
        assert_eq!(
            rules.decision("click", &json!({"bundle_id":"example.editor"})),
            Decision::Deny
        );
        assert_eq!(
            rules.check("click", &json!({}), &facts),
            Ok(Decision::Allow)
        );
    }

    #[test]
    fn scoped_matches_use_the_actual_recipient_and_delivery() {
        let policy = Policy::from_json(json!({"rules":[
            {"tool":"click","delivery":"background","decision":"allow"},
            {"tool":"launch_app","app":"Editor","decision":"allow"},
            {"tool":"launch_app","bundle_id":"com.example.Editor","decision":"allow"},
            {"tool":"select_browser_tab","tab":"active","decision":"allow"},
            {"tool":"get_browser_state","browser":"pinned","decision":"allow"}
        ]}))
        .unwrap();
        for (tool, args, decision) in [
            ("click", json!({"scope":"desktop"}), Decision::Deny),
            ("click", json!({"window_id":15}), Decision::Allow),
            ("launch_app", json!({"name":"Editor"}), Decision::Allow),
            (
                "launch_app",
                json!({"name":"Editor","path":"/other"}),
                Decision::Deny,
            ),
            (
                "launch_app",
                json!({"bundle_id":"com.example.Editor"}),
                Decision::Allow,
            ),
            (
                "launch_app",
                json!({"bundle_id":"com.example.Editor","name":"Other"}),
                Decision::Deny,
            ),
            (
                "select_browser_tab",
                json!({"tab_ref":"active"}),
                Decision::Allow,
            ),
            (
                "select_browser_tab",
                json!({"tab_ref":"other","tab_id":"active"}),
                Decision::Deny,
            ),
            (
                "get_browser_state",
                json!({"refresh_target_id":"pinned"}),
                Decision::Allow,
            ),
        ] {
            assert_eq!(policy.decision(tool, &args), decision, "{tool} {args}");
        }
    }

    #[test]
    fn legacy_mode_filters_and_live_delivery_predicates_compose() {
        let desktop = json!({"scope":"desktop"});
        let background = Restrictions::parse("delivery: background_only").unwrap();
        let foreground = Restrictions::parse("delivery: foreground_only").unwrap();
        assert_eq!(background.decision("click", &desktop), Decision::Allow);
        assert_eq!(foreground.decision("click", &desktop), Decision::Deny);
        let live = Restrictions::from(
            Policy::from_json(json!({"rules":[
                {"tool":"*","delivery":"background","decision":"deny"},
                {"tool":"*","decision":"allow"}
            ]}))
            .unwrap(),
        );
        // Neither predicate applies to a tool without any delivery mode.
        assert_eq!(
            background
                .intersect(&live)
                .decision("list_apps", &json!({})),
            Decision::Allow
        );
        assert_eq!(
            background
                .intersect(&foreground)
                .decision("list_apps", &json!({})),
            Decision::Deny
        );
    }

    #[tokio::test]
    async fn an_unreviewed_handler_requires_an_explicit_driver_allow() {
        use crate::{
            protocol::ToolResult,
            wire::{ToolDef, Wire},
        };
        let args = json!({"text":"hi"});
        let explicit = Restrictions::parse("allow: [echo]").unwrap();
        let base = Restrictions::default();
        assert_eq!(base.decision("echo", &args), Decision::Deny);
        assert!(base
            .intersect(&explicit)
            .check_under(&base, "echo", Arguments::wire(&args), &Evidence::default())
            .is_err());
        for policy in [None, Some("allow: ['*']"), Some("allow: [echo]")] {
            let mut wire = Wire::new();
            if let Some(policy) = policy {
                wire.narrow(&Restrictions::parse(policy).unwrap());
            }
            wire.register_handler(
                ToolDef {
                    name: "echo".into(),
                    description: String::new(),
                    input_schema: json!({"type":"object","properties":{"text":{"type":"string"}}}),
                    read_only: true,
                    destructive: false,
                    idempotent: true,
                    open_world: false,
                },
                move |_| async move {
                    assert_eq!(policy, Some("allow: [echo]"), "unreviewed handler ran");
                    ToolResult::text("ok")
                },
            );
            let result = wire.invoke("echo", args.clone()).await;
            if policy == Some("allow: [echo]") {
                assert_ne!(result.is_error, Some(true), "{result:?}");
            } else {
                assert_eq!(result.is_error, Some(true));
                assert_eq!(
                    result.structured_content.unwrap()["refusal"]["code"],
                    "permission_denied"
                );
            }
        }
    }
    #[test]
    fn every_intersection_respects_both_policies() {
        use Decision::*;
        let rules = [Allow, Ask, Deny];
        for first in rules {
            for second in rules {
                let legacy = |decision, tool| {
                    Restrictions::parse(
                        &format!("default_decision: {decision:?}\ndisabled_tools: [{tool}]")
                            .to_lowercase(),
                    )
                    .unwrap()
                };
                let base = legacy(first, "click");
                let session = legacy(second, "drag");
                for effective in [base.intersect(&session), session.intersect(&base)] {
                    assert_eq!(
                        effective.decision("list_apps", &json!({})),
                        first.max(second)
                    );
                    for name in ["click", "drag"] {
                        assert_eq!(effective.decision(name, &json!({})), Deny);
                        assert!(!effective.listable(name))
                    }
                }
            }
        }
    }
    #[test]
    fn overlapping_allow_lists_cannot_expand_each_other() {
        let base = Restrictions::parse("allow: [click, list_apps]\nask: [click]").unwrap();
        let scoped=Restrictions::parse(r#"{"default_decision":"deny","rules":[{"tool":"click","decision":"allow","constraints":{"pid":{"allowed":[42]}}},{"tool":"launch_app","decision":"allow"}]}"#).unwrap();
        let effective = base.intersect(&scoped);
        assert_eq!(
            effective.decision("click", &json!({"pid":42})),
            Decision::Ask
        );
        assert_eq!(
            effective.decision("click", &json!({"pid":7})),
            Decision::Deny
        );
        for op in ["launch_app", "list_apps"] {
            assert_eq!(effective.decision(op, &json!({})), Decision::Deny)
        }
        let contradictory = Restrictions::parse("delivery: foreground_only")
            .unwrap()
            .intersect(&Restrictions::parse("delivery: background_only").unwrap());
        for mode in ["background", "foreground"] {
            assert_eq!(
                contradictory.decision("click", &json!({"delivery_mode":mode})),
                Decision::Deny
            )
        }
    }
    #[test]
    fn a_null_argument_counts_as_left_out() {
        // Denies listing the windows of every app: a call that names no process.
        let policy = Restrictions::parse(
            "allow: [list_windows]\ndeny: [{tool: list_windows, constraints: {pid: {optional: true, allowed: []}}}]",
        )
        .unwrap();
        for (args, expected) in [
            (json!({}), Decision::Deny),
            (json!({"pid":null}), Decision::Deny),
            (json!({"pid":42}), Decision::Allow),
        ] {
            assert_eq!(policy.decision("list_windows", &args), expected, "{args}");
        }
        // Null satisfies neither a required argument nor an array element.
        let policy = Restrictions::parse(
            "allow: [{tool: press_key, constraints: {key: {max_length: 9}, modifiers: {optional: true, items: {optional: true, max_length: 9}}}}]",
        )
        .unwrap();
        for (args, expected) in [
            (json!({"key":"a","modifiers":null}), Decision::Allow),
            (json!({"key":null}), Decision::Deny),
            (json!({"key":"a","modifiers":[null]}), Decision::Deny),
        ] {
            assert_eq!(policy.decision("press_key", &args), expected, "{args}");
        }
        // For set_config null is a value of its own: reset the setting.
        let policy = Restrictions::parse(
            "allow: [{tool: set_config, constraints: {cursor.badges: {optional: true, allowed: [verbose]}}}]",
        )
        .unwrap();
        assert_eq!(policy.decision("set_config", &json!({})), Decision::Allow);
        assert_eq!(
            policy.decision("set_config", &json!({"cursor.badges":null})),
            Decision::Deny
        );
    }
    #[test]
    fn a_typed_launch_is_judged_like_the_same_wire_call() {
        // The Windows policy from the permissions guide.
        let policy = Restrictions::parse(
            r#"{"allow":{"rules":[{"tool":"launch_app","constraints":{
                "path":{"pattern":"^notepad$"},
                "launch_path":{"optional":true,"allowed":[]},
                "urls":{"optional":true,"allowed":[]},
                "start_minimized":{"optional":true,"allowed":[]}}}]}}"#,
        )
        .unwrap();
        for (args, expected) in [
            (json!({"path":"notepad"}), true),
            (json!({"path":"calc"}), false),
            (json!({"path":"notepad","launch_path":"calc"}), false),
            (json!({"path":"notepad","urls":["a.txt"]}), false),
            (json!({"path":"notepad","start_minimized":true}), false),
        ] {
            let launch = Launch::parse(&args).unwrap();
            for args in [Arguments::wire(&args), Arguments::Launch(&launch)] {
                let allowed = policy
                    .check_under(&policy, "launch_app", args, &Evidence::default())
                    .is_ok();
                assert_eq!(allowed, expected, "{}", args.json());
            }
        }
    }
    #[test]
    fn malformed_or_ambiguous_policy_fails_closed() {
        for source in [
            "{}",
            "rules: [{tool: click}]",
            "allow: [{tool: click, constraints: {x: {min: 5, max: 4}}}]",
            "unknown: allow",
            "rules: [{tool: click, decision: allow, extra: true}]",
        ] {
            assert!(Restrictions::parse(source).is_err(), "{source}");
        }
        let deny = Restrictions::parse("allow: [click]\ndeny: ['*']").unwrap();
        assert_eq!(deny.decision("click", &json!({})), Decision::Deny);
    }
}
