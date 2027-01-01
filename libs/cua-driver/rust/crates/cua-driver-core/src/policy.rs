// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The first matching rule decides within one document. Independent documents
//! can only narrow one another. No rule ever fills a hole in another file.
mod admission;
mod input;
mod path;
#[cfg(test)]
mod tests;
use self::path::PathScope;

use crate::browser::BrowserProduct;
use crate::{
    action_record::RequestedDelivery,
    command::Target,
    os::{Launch, Os, PermissionRequest, Refusal, RefusalCode},
    CaptureFilter,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    Ask,
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    Background,
    Foreground,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub rules: Vec<Rule>,
    // Forwarding metadata only. The rule language is the same with or without it.
    #[serde(default, rename = "version", deserialize_with = "input::version")]
    _version: (),
    #[serde(default, deserialize_with = "excluded_apps")]
    pub excluded_apps: CaptureFilter,
    /// Seconds since this policy took effect, and seconds of session inactivity.
    pub ttl: Option<u64>,
    pub idle_timeout: Option<u64>,
    #[serde(skip, default = "Instant::now")]
    installed: Instant,
    #[serde(skip)]
    source: Option<(PathBuf, Arc<str>)>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    #[serde(flatten)]
    pub when: Match,
    pub decision: Decision,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Match {
    pub tool: String,
    pub delivery: Option<Delivery>,
    #[serde(default)]
    pub constraints: BTreeMap<String, Constraint>,
}

impl Rule {
    pub fn new(tool: impl Into<String>, decision: Decision) -> Self {
        Self {
            when: Match {
                tool: tool.into(),
                delivery: None,
                constraints: BTreeMap::new(),
            },
            decision,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Constraint {
    /// Negate the check for a present value. Absence still follows optional.
    #[serde(default)]
    not: bool,
    path: Option<PathScope>,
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
        (self.path.is_some()
            || self.min.is_some()
            || self.max.is_some()
            || self.max_length.is_some()
            || self.pattern.is_some()
            || self.allowed.is_some()
            || self.items.is_some())
            && self.min.zip(self.max).is_none_or(|(a, b)| a <= b)
            && self.items.as_deref().is_none_or(Self::valid)
            && self.path.as_ref().is_none_or(PathScope::valid)
    }
    fn matches(&self, v: Option<&Value>) -> bool {
        let Some(v) = v else { return self.optional };
        self.not != self.accepts(v)
    }
    fn accepts(&self, v: &Value) -> bool {
        self.path
            .as_ref()
            .is_none_or(|roots| v.as_str().is_some_and(|p| roots.contains(Path::new(p))))
            && self.min.is_none_or(|x| v.as_f64().is_some_and(|n| n >= x))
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
    fn satisfies(
        self,
        tool: &str,
        constraints: &BTreeMap<String, Constraint>,
        target: Option<&Value>,
    ) -> bool {
        if constraints.is_empty() {
            return true;
        }
        let args = self.json();
        constraints.iter().all(|(key, c)| {
            // Derived attributes are never accepted from the caller.
            let projected;
            let value = match key.as_str() {
                "@target" => {
                    if let Some(target) = target {
                        return c.matches(Some(target));
                    }
                    projected =
                        identities(args["pid"].as_u64(), args["window_id"].as_u64(), None, None);
                    Some(&projected)
                }
                "@profile" => {
                    projected = json!("isolated_new");
                    args.pointer("/profile/mode")
                        .or_else(|| (args["allow_launch"] == true).then_some(&projected))
                }
                "@content_kind" => {
                    projected = json!(if args["image_path"].is_string() {
                        "image"
                    } else if args["file_path"].is_string() {
                        "file_url"
                    } else if tool == "clipboard_read" && args["include_text"] != true {
                        "types"
                    } else {
                        "text"
                    });
                    Some(&projected)
                }
                "@changes" => {
                    let Some(map) = args.as_object() else {
                        return c.matches(None);
                    };
                    projected = Value::Array(
                        map.iter()
                            .filter(|(k, _)| k.as_str() != "session")
                            .map(|(k, v)| json!({"key":k,"value":v}))
                            .collect(),
                    );
                    Some(&projected)
                }
                _ => args.get(key),
            };
            if c.not && tool != "set_config" && value.is_some_and(Value::is_null) {
                return c.optional;
            }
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

pub(crate) fn identities(
    pid: Option<u64>,
    window: Option<u64>,
    bundle: Option<&str>,
    executable: Option<&str>,
) -> Value {
    let Some(pid) = pid else {
        return json!(["display"]);
    };
    let mut ids = vec![json!({"pid":pid})];
    if let Some(window_id) = window {
        ids.push(json!({"pid":pid,"window_id":window_id}));
    }
    if let Some(id) = bundle {
        ids.push(json!({"bundle_id":id}));
    }
    if let Some(path) = executable {
        ids.push(json!({"executable":path}));
    }
    Value::Array(ids)
}

impl Arguments<'_> {
    pub(crate) fn delivery(&self, tool: &str) -> Option<Delivery> {
        if matches!(tool, "bring_to_front" | "select_browser_tab")
            || matches!(self, Self::Wire(_, Some(RequestedDelivery::Foreground)))
        {
            Some(Delivery::Foreground)
        } else if matches!(self, Self::Wire(_, Some(RequestedDelivery::Background)))
            || crate::lanes::is_physical_desktop_action(tool)
            || matches!(tool, "browser_prepare" | "browser_cdp")
        {
            Some(Delivery::Background)
        } else {
            None
        }
    }
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            rules: vec![],
            _version: (),
            excluded_apps: CaptureFilter::default(),
            ttl: None,
            idle_timeout: None,
            installed: Instant::now(),
            source: None,
        }
    }
}

impl Policy {
    /// Used only for an absent floor or an unrestricted client.
    pub fn allow_all() -> Self {
        Self::new(vec![Rule::new("*", Decision::Allow)])
    }
    pub fn new(rules: Vec<Rule>) -> Self {
        Self {
            rules,
            ..Self::default()
        }
    }
    pub fn parse(source: &str) -> Result<Self, String> {
        serde_json::from_str::<Self>(source)
            .map_err(|e| e.to_string())?
            .validate()
    }
    fn validate(self) -> Result<Self, String> {
        if self.ttl == Some(0)
            || self.idle_timeout == Some(0)
            || self.rules.iter().any(|r| {
                r.when.tool.trim().is_empty() || !r.when.constraints.values().all(Constraint::valid)
            })
        {
            return Err("invalid policy rule, constraint or timeout".into());
        }
        Ok(self)
    }
    pub fn expired(&self) -> bool {
        self.ttl
            .is_some_and(|ttl| self.installed.elapsed().as_secs() >= ttl)
    }
    pub fn decision(&self, tool: &str, args: &Value) -> Decision {
        self.evaluate(tool, Arguments::wire(args), None)
    }
    fn evaluate(&self, tool: &str, args: Arguments<'_>, target: Option<&Value>) -> Decision {
        self.first(tool, args, target)
            .map_or(Decision::Deny, |rule| rule.decision)
    }

    fn first(&self, tool: &str, args: Arguments<'_>, target: Option<&Value>) -> Option<&Rule> {
        if self.expired() {
            return None;
        }
        self.rules.iter().find(|r| {
            let m = &r.when;
            (m.tool == tool || m.tool == "*")
                && m.delivery.is_none_or(|d| args.delivery(tool) == Some(d))
                && args.satisfies(tool, &m.constraints, target)
        })
    }
    pub fn listable(&self, tool: &str) -> bool {
        if self.expired() {
            return false;
        }
        for r in &self.rules {
            let m = &r.when;
            if m.tool != tool && m.tool != "*" {
                continue;
            }
            if r.decision != Decision::Deny {
                return true;
            }
            if m.delivery.is_none() && m.constraints.is_empty() {
                return false;
            }
        }
        false
    }
}

/// One call takes a snapshot of the managed floor, user floor and client in
/// that order. The order within each document is independent of the others.
#[derive(Clone, Debug)]
pub struct Policies {
    pub(crate) documents: [Arc<Policy>; 3],
    // A scoped revoke cancels pending confirmations without invalidating
    // an already attached browser that the operator did not revoke.
    pub(crate) revocations: u64,
}
impl Policies {
    pub fn decision(&self, tool: &str, args: &Value) -> Decision {
        self.evaluate(tool, Arguments::wire(args), None)
    }
    pub(crate) fn evaluate(
        &self,
        tool: &str,
        args: Arguments<'_>,
        target: Option<&Value>,
    ) -> Decision {
        // Extensions need a named host rule. Registration and client input
        // alone must never confer authority.
        if crate::wire::reviewed_class(tool).is_none()
            && !self.documents[..2].iter().any(|p| {
                p.first(tool, args, target)
                    .is_some_and(|r| r.when.tool == tool && r.decision == Decision::Allow)
            })
        {
            return Decision::Deny;
        }
        self.documents
            .iter()
            .map(|p| p.evaluate(tool, args, target))
            .max()
            .unwrap_or(Decision::Deny)
    }
    pub fn listable(&self, tool: &str) -> bool {
        self.documents.iter().all(|p| p.listable(tool))
    }
    pub(crate) fn uses(&self, tool: &str, key: &str) -> bool {
        self.documents.iter().any(|p| {
            p.rules.iter().any(|r| {
                (r.when.tool == tool || r.when.tool == "*") && r.when.constraints.contains_key(key)
            })
        })
    }
    pub(crate) fn dynamic(&self, tool: &str, args: Arguments<'_>) -> bool {
        self.documents.iter().any(|p| {
            p.rules.iter().any(|r| {
                (r.when.tool == tool || r.when.tool == "*")
                    && r.when.constraints.iter().any(|(k, c)| {
                        k == "@target"
                            || c.path.is_some() && args.json().get(k).is_some_and(|v| !v.is_null())
                    })
            })
        })
    }
    pub(crate) fn uses_origin(&self) -> bool {
        self.uses("browser_cdp", "origin")
    }
    pub fn is_current(&self, active: &Self) -> bool {
        !self.expired()
            && self.revocations == active.revocations
            && self
                .documents
                .iter()
                .zip(&active.documents)
                .all(|(a, b)| Arc::ptr_eq(a, b))
    }
    pub fn client(&self) -> &Arc<Policy> {
        &self.documents[2]
    }
    pub(crate) fn expired(&self) -> bool {
        self.documents.iter().any(|p| p.expired())
    }
    pub(crate) fn idle(&self) -> Option<Duration> {
        self.documents
            .iter()
            .filter_map(|p| p.idle_timeout.map(Duration::from_secs))
            .min()
    }
    pub(crate) fn exclusions(&self) -> Option<Arc<Exclusions>> {
        let mut filter = CaptureFilter::default();
        for p in &self.documents {
            filter.add_exclusions(&p.excluded_apps);
        }
        (!filter.is_empty()).then(|| {
            Arc::new(Exclusions {
                filter,
                sources: self
                    .documents
                    .iter()
                    .filter_map(|p| p.source.clone())
                    .collect(),
            })
        })
    }
}

pub const POLICY_FILE_ENV: &str = "CUA_DRIVER_POLICY_FILE";
pub const MANAGED_POLICY_FILE_ENV: &str = "CUA_DRIVER_MANAGED_POLICY_FILE";
fn load(key: &str) -> Result<Option<Arc<Policy>>, String> {
    std::env::var_os(key)
        .map(|path| Policy::from_file(Path::new(&path)).map(Arc::new))
        .transpose()
}
pub fn configured_policy() -> Result<Option<Arc<Policy>>, String> {
    load(POLICY_FILE_ENV)
}
pub fn configured_managed_policy() -> Result<Option<Arc<Policy>>, String> {
    load(MANAGED_POLICY_FILE_ENV)
}
pub fn validate_configured_policy() -> anyhow::Result<()> {
    configured_managed_policy()
        .and_then(|_| configured_policy())
        .map_err(anyhow::Error::msg)?;
    Ok(())
}
pub(crate) fn exclusion_documents() -> Result<Vec<String>, String> {
    use sha2::{Digest, Sha256};
    Ok([configured_managed_policy()?, configured_policy()?]
        .into_iter()
        .flatten()
        .filter(|p| !p.excluded_apps.is_empty())
        .filter_map(|p| {
            let (path, source) = p.source.as_ref()?;
            let digest = Sha256::new()
                .chain_update(path.as_os_str().as_encoded_bytes())
                .chain_update([0])
                .chain_update(source.as_bytes())
                .finalize();
            Some(format!("{digest:x}"))
        })
        .collect())
}

pub(crate) fn denial_message(tool: &str) -> String {
    format!("Permission denied: tool '{tool}' denied by policy")
}

pub fn authorize_tool_call(tool: &str, args: &Value) -> Result<(), String> {
    if args["pid"].as_u64() == Some(std::process::id() as u64) {
        return Err(
            "Cua Driver refuses operations that target its own authorization process".into(),
        );
    }
    // This also covers custom stdio providers outside the native runtime.
    let policies = Policies {
        documents: [configured_managed_policy()?, configured_policy()?, None]
            .map(|p| p.unwrap_or_else(|| Arc::new(Policy::allow_all()))),
        revocations: 0,
    };
    if policies.decision(tool, args) != Decision::Allow {
        return Err(denial_message(tool));
    }
    Ok(())
}

fn excluded_apps<'de, D: serde::Deserializer<'de>>(d: D) -> Result<CaptureFilter, D::Error> {
    #[derive(Deserialize, Default)]
    #[serde(default, deny_unknown_fields)]
    struct Fields {
        password_managers: bool,
        #[serde(alias = "excluded_bundle_ids", alias = "excludedBundleIds")]
        exclude_bundle_ids: Vec<String>,
        exclude_pids: Vec<u32>,
    }
    let Fields {
        password_managers,
        mut exclude_bundle_ids,
        exclude_pids,
    } = Fields::deserialize(d)?;
    if password_managers {
        exclude_bundle_ids.extend(admission::SENSITIVE.iter().map(|id| id.to_string()));
    }
    let filter = CaptureFilter {
        exclude_bundle_ids,
        exclude_pids,
        ..Default::default()
    };
    if filter.is_empty() {
        return Err(serde::de::Error::custom("empty excluded_apps"));
    }
    filter.validate().map_err(serde::de::Error::custom)?;
    Ok(filter)
}

pub(crate) struct Exclusions {
    pub filter: CaptureFilter,
    sources: Vec<(PathBuf, Arc<str>)>,
}

fn read_document(path: &Path) -> std::io::Result<String> {
    use std::io::{Error, ErrorKind, Read};
    if !std::fs::metadata(path)?.is_file() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "expected a regular policy file",
        ));
    }
    let mut source = String::new();
    std::fs::File::open(path)?
        .take(1_048_577)
        .read_to_string(&mut source)?;
    if source.len() > 1_048_576 {
        return Err(Error::new(ErrorKind::InvalidData, "policy exceeds 1 MiB"));
    }
    Ok(source)
}

impl Exclusions {
    pub fn verify(&self) -> Result<(), Refusal> {
        for (path, text) in &self.sources {
            if !read_document(path).is_ok_and(|s| s == text.as_ref()) {
                return Err(Refusal::new(
                    RefusalCode::PermissionDenied,
                    "The policy changed during this operation or cannot be read.",
                )
                .reason("exclusion_policy_unavailable"));
            }
        }
        Ok(())
    }
}

impl CaptureFilter {
    pub(crate) fn add_exclusions(&mut self, other: &Self) {
        self.exclude_bundle_ids
            .extend_from_slice(&other.exclude_bundle_ids);
        self.exclude_pids.extend_from_slice(&other.exclude_pids);
    }

    pub(crate) fn excludes_target<B: Os>(&self, os: &B, pid: u32, window: Option<u64>) -> bool {
        if self.exclude_pids.contains(&pid) || window.is_some_and(|id| !self.allows_window(id)) {
            return true;
        }
        if let Some(hosted) = window.and_then(|w| os.hosted_app(pid, w)) {
            let aliases = os.app_identifiers(hosted, None);
            if self.excludes(Some(hosted), aliases.iter().map(String::as_str)) {
                return true;
            }
        }
        if self.exclude_bundle_ids.is_empty() {
            return false;
        }
        let names = os.app_identifiers(pid, window);
        self.excludes(Some(pid), names.iter().map(String::as_str))
    }
}

pub(crate) fn excluded_target() -> Refusal {
    Refusal::new(
        RefusalCode::PermissionDenied,
        "An excluded application or an unverified target cannot be read or controlled.",
    )
    .reason("app_excluded")
}

pub fn now_unix_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}
pub(crate) fn parse_duration(raw: &str) -> Result<Duration, String> {
    let value = raw.trim();
    let unit = value.chars().last().ok_or("empty duration")?;
    let scale = match unit {
        'h' => 3600,
        'm' => 60,
        's' => 1,
        _ => return Err("expected s, m, or h".into()),
    };
    let n = value[..value.len() - 1]
        .parse::<u64>()
        .map_err(|_| "invalid duration")?;
    Ok(Duration::from_secs(n.saturating_mul(scale)))
}

/// Shortest allowed live-grant TTL (1 second).
pub const MIN_GRANT_TTL: Duration = Duration::from_secs(1);
/// Longest allowed live-grant TTL (24 hours).
pub const MAX_GRANT_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Browser scope covered by a runtime grant.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GrantScope {
    All,
    Products(BTreeSet<BrowserProduct>),
}

/// How an active runtime grant was installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantSource {
    Startup,
    Live,
}

/// Public, content-free summary of one active grant in `authorization_status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantStatus {
    pub grant: String,
    pub scope: String,
    pub products: Vec<String>,
    pub source: GrantSource,
    pub granted_at_unix_ms: u64,
    pub expires_at_unix_ms: Option<u64>,
    pub expires_in_seconds: Option<u64>,
}

fn validate_grant_ttl(ttl: Duration) -> Result<Duration, String> {
    if !(MIN_GRANT_TTL..=MAX_GRANT_TTL).contains(&ttl) {
        return Err("grant TTL must be between 1s and 24h".to_owned());
    }
    Ok(ttl)
}

/// Parse and validate a live-grant TTL string (such as `30m` or `8h`).
pub fn parse_grant_ttl(raw: &str) -> Result<Duration, String> {
    let duration = parse_duration(raw)?;
    validate_grant_ttl(duration)
}

/// Validate and canonicalize one trusted launch grant flag value.
pub fn normalize_launch_grant(grant: &str) -> Result<&'static str, String> {
    match grant.trim() {
        "existing-profile" | "existing_profile" => Ok("existing_profile"),
        "" => Err("launch grant cannot be empty".to_owned()),
        other => Err(format!("unknown launch grant '{other}'")),
    }
}

/// Format a canonical launch grant name as its CLI `--grant` value.
pub fn launch_grant_cli_name(grant: &str) -> &str {
    match grant {
        "existing_profile" => "existing-profile",
        other => other,
    }
}

/// Extract `active_grants` from an `authorization_status` JSON payload.
/// Returns `None` when the field is absent or malformed (for example, from an
/// older daemon).
pub fn active_grants_from_status(status: &Value) -> Option<Vec<GrantStatus>> {
    let raw = status.get("active_grants")?;
    if !raw.is_array() {
        return None;
    }
    serde_json::from_value(raw.clone()).ok()
}

/// Extract canonical active launch grants from an `authorization_status` JSON
/// payload. Returns `None` when the field is absent or malformed (for example,
/// from an older daemon) so callers can fail closed.
pub fn launch_grants_from_status(status: &Value) -> Option<BTreeSet<String>> {
    let entries = status.get("launch_grants")?.as_array()?;
    let mut grants = BTreeSet::new();
    for entry in entries {
        let raw = entry.as_str()?;
        if let Ok(canonical) = normalize_launch_grant(raw) {
            grants.insert(canonical.to_owned());
        }
    }
    Some(grants)
}
