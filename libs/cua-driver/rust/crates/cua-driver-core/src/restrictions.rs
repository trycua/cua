// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A rule is evaluated in its original document. In particular the allow
//! list of a session cannot fill a hole in the driver's allow list.
mod admission;
mod desktop_grant;
pub use desktop_grant::DesktopGrant;
mod excluded_apps;
pub use excluded_apps::ExcludedAppsPolicy;
pub(crate) use excluded_apps::{excluded_target, Exclusions};
mod manifest;
mod startup;
pub use crate::browser::grants::*;
use crate::{
    action_record::RequestedDelivery,
    browser::ProcessFingerprint,
    command::Target,
    os::{Launch, PermissionRequest},
};
use serde::Deserialize;
use serde_json::Value;
pub use startup::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

pub type ToolId = String;
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    #[default]
    Allow,
    Ask,
    Deny,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryPolicy {
    BackgroundOnly,
    ForegroundOnly,
    #[default]
    Both,
}
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Restrictions {
    pub delivery: DeliveryPolicy,
    pub disabled_tools: BTreeSet<ToolId>,
    pub default_decision: Decision,
    pub rules: Vec<Rule>,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Rule {
    Tool {
        tool: ToolId,
        decision: Decision,
        #[serde(default)]
        constraints: BTreeMap<String, Constraint>,
    },
    #[serde(skip)]
    Layer(Arc<Restrictions>),
    #[serde(skip)]
    Manifest(Arc<manifest::Resources>),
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
    pub internal_view: bool,
    pub bundle: Option<&'a str>,
}
impl Restrictions {
    pub fn intersect(&self, other: &Self) -> Self {
        use DeliveryPolicy::*;
        let delivery = match (self.delivery, other.delivery) {
            (Both, x) | (x, Both) => x,
            (a, b) if a == b => a,
            // The two singleton delivery sets are disjoint.
            _ => {
                return Self {
                    default_decision: Decision::Deny,
                    disabled_tools: self
                        .disabled_tools
                        .union(&other.disabled_tools)
                        .cloned()
                        .collect(),
                    ..Default::default()
                }
            }
        };
        Self {
            delivery,
            disabled_tools: self
                .disabled_tools
                .union(&other.disabled_tools)
                .cloned()
                .collect(),
            default_decision: self.default_decision.max(other.default_decision),
            rules: vec![
                Rule::Layer(Arc::new(self.clone())),
                Rule::Layer(Arc::new(other.clone())),
            ],
        }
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
    /// Registration alone is not authority. Only a named, matching allow
    /// in the driver's policy can admit an extension to the reviewed catalog.
    fn allows_extension(&self, tool: &str, args: Arguments<'_>) -> bool {
        self.rules.iter().any(|r| match r {
            Rule::Tool {
                tool: name,
                decision: Decision::Allow,
                constraints,
            } => name == tool && name != "*" && args.satisfies(tool, constraints),
            Rule::Layer(r) => r.allows_extension(tool, args),
            _ => false,
        })
    }
    pub(crate) fn check_under(
        &self,
        base: &Self,
        tool: &str,
        args: Arguments<'_>,
        facts: &Evidence,
    ) -> Result<Decision, String> {
        if crate::wire::reviewed_class(tool).is_none() && !base.allows_extension(tool, args) {
            return Err(format!("Permission denied: unreviewed tool '{tool}'"));
        }
        self.evaluate(tool, args, facts)
    }
    /// Preserve the reason from the denying document, including in a
    /// driver/session intersection. Never re-run resource checks for diagnostics.
    fn evaluate(
        &self,
        tool: &str,
        args: Arguments<'_>,
        facts: &Evidence,
    ) -> Result<Decision, String> {
        use Decision::*;
        let denial = |explicit| {
            if !self
                .rules
                .iter()
                .any(|r| matches!(r, Rule::Manifest(m) if m.capabilities().is_some()))
            {
                format!("Permission denied: tool '{tool}' denied by policy")
            } else if explicit {
                format!("capability manifest denies tool '{tool}'")
            } else {
                format!("tool '{tool}' is outside the capability manifest")
            }
        };
        let delivery = match args {
            Arguments::Wire(_, mode) => mode,
            _ => None,
        };
        let foreground = matches!(tool, "bring_to_front" | "select_browser_tab")
            || delivery == Some(RequestedDelivery::Foreground);
        if (self.delivery == DeliveryPolicy::BackgroundOnly && foreground)
            || (self.delivery == DeliveryPolicy::ForegroundOnly
                && !foreground
                && (delivery.is_some() || crate::lanes::is_physical_desktop_action(tool)))
        {
            return Err(denial(false));
        }
        let disabled = self.disabled_tools.contains(tool);
        let mut matched = None;
        let mut ceiling = Allow;
        let mut grouped = false;
        for rule in &self.rules {
            match rule {
                Rule::Tool {
                    tool: name,
                    decision,
                    constraints,
                } if (name == tool || name == "*") && args.satisfies(tool, constraints) => {
                    if *decision == Deny {
                        return Err(denial(true));
                    }
                    matched = Some(matched.unwrap_or(Allow).max(*decision))
                }
                Rule::Layer(layer) => {
                    grouped = true;
                    ceiling = ceiling.max(layer.evaluate(tool, args, facts)?);
                }
                Rule::Manifest(m)
                    if !disabled
                        && m.capabilities()
                            .is_some_and(|c| !c.permits(tool, args, facts)) =>
                {
                    return Err(denial(false))
                }
                _ => {}
            }
        }
        if disabled {
            return Err(denial(true));
        }
        let decision = ceiling.max(matched.unwrap_or(if grouped {
            Allow
        } else {
            self.default_decision
        }));
        if decision == Deny {
            Err(denial(false))
        } else {
            Ok(decision)
        }
    }
    pub fn listable(&self, tool: &str) -> bool {
        !self.disabled_tools.contains(tool)
            && self.rules.iter().all(|r| match r {
                Rule::Layer(layer) => layer.listable(tool),
                Rule::Tool {
                    tool: name,
                    decision: Decision::Deny,
                    constraints,
                } => !(name == tool || name == "*") || !constraints.is_empty(),
                _ => true,
            })
            && (self.default_decision != Decision::Deny
                || self.rules.iter().any(|r| match r {
                    Rule::Layer(_) => true,
                    Rule::Tool {
                        tool: name,
                        decision,
                        ..
                    } => (name == tool || name == "*") && *decision != Decision::Deny,
                    _ => false,
                }))
    }
    fn manifests(&self) -> Box<dyn Iterator<Item = &manifest::CapabilityManifest> + '_> {
        Box::new(self.rules.iter().flat_map(
            |rule| -> Box<dyn Iterator<Item = &manifest::CapabilityManifest> + '_> {
                match rule {
                    Rule::Layer(layer) => layer.manifests(),
                    Rule::Manifest(m) => Box::new(m.capabilities().into_iter()),
                    _ => Box::new(std::iter::empty()),
                }
            },
        ))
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
    pub fn idle_timeout(&self) -> Option<Duration> {
        self.manifests().filter_map(|m| m.idle).min()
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
    pub fn parse(source: &str) -> Result<Self, String> {
        // Parse through a YAML mapping so duplicate keys cannot erase an exclusion.
        let raw: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(source).map_err(|e| e.to_string())?;
        let mut doc = serde_json::to_value(raw).map_err(|e| e.to_string())?;
        if !doc.as_object().is_some_and(|o| !o.is_empty()) {
            return Err("expected a nonempty restrictions document".into());
        }
        let excluded = doc.as_object_mut().and_then(|o| o.remove("excluded_apps"));
        let mut policy: Self = if doc.get("allow").is_some()
            || doc.get("deny").is_some()
            || doc.get("ask").is_some()
        {
            if !doc.as_object().is_some_and(|o| {
                o.keys()
                    .all(|k| matches!(k.as_str(), "allow" | "deny" | "ask"))
            }) {
                return Err("unknown policy field".into());
            }
            Self::lists(&doc)?
        } else {
            serde_json::from_value(doc).map_err(|e| e.to_string())?
        };
        if let Some(value) = excluded {
            policy = policy.with_excluded_apps(
                serde_json::from_value(value).map_err(|e| format!("invalid excluded_apps: {e}"))?,
            )?;
        }
        for rule in &policy.rules {
            if let Rule::Tool {
                tool, constraints, ..
            } = rule
            {
                if tool.trim().is_empty() || !constraints.values().all(Constraint::valid) {
                    return Err("invalid policy rule or constraint".into());
                }
            }
        }
        Ok(policy)
    }
    fn lists(doc: &Value) -> Result<Self, String> {
        let mut result = Self {
            default_decision: Decision::Deny,
            ..Default::default()
        };
        for (key, decision) in [
            ("allow", Decision::Allow),
            ("ask", Decision::Ask),
            ("deny", Decision::Deny),
        ] {
            let Some(section) = doc.get(key) else {
                continue;
            };
            let entries = if let Some(list) = section.as_array() {
                list.clone()
            } else {
                let mut list = vec![];
                for (field, values) in section.as_object().ok_or("invalid policy section")? {
                    if !matches!(field.as_str(), "tools" | "rules") {
                        return Err("unknown policy list".into());
                    }
                    list.extend_from_slice(values.as_array().ok_or("expected tool list")?);
                }
                list
            };
            for entry in entries {
                let (tool, constraints) = if let Some(name) = entry.as_str() {
                    (name.to_owned(), BTreeMap::new())
                } else {
                    #[derive(Deserialize)]
                    #[serde(deny_unknown_fields)]
                    struct Entry {
                        tool: String,
                        #[serde(default)]
                        constraints: BTreeMap<String, Constraint>,
                    }
                    let e: Entry = serde_json::from_value(entry).map_err(|e| e.to_string())?;
                    (e.tool, e.constraints)
                };
                if tool.trim().is_empty() {
                    return Err("empty tool name".into());
                }
                if decision == Decision::Deny && tool != "*" && constraints.is_empty() {
                    result.disabled_tools.insert(tool);
                } else {
                    result.rules.push(Rule::Tool {
                        tool,
                        decision,
                        constraints,
                    });
                }
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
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
                let base = Restrictions {
                    default_decision: first,
                    disabled_tools: ["click".into()].into(),
                    ..Default::default()
                };
                let session = Restrictions {
                    default_decision: second,
                    disabled_tools: ["drag".into()].into(),
                    ..Default::default()
                };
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
        let contradictory = Restrictions {
            delivery: DeliveryPolicy::ForegroundOnly,
            ..Default::default()
        }
        .intersect(&Restrictions {
            delivery: DeliveryPolicy::BackgroundOnly,
            ..Default::default()
        });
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
