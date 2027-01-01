// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! File compatibility ends here. Compile resource denials before the old
//! deny, ask and allow lists. Even a wildcard must pass every guard.
use super::*;
use anyhow::{bail, ensure, Context, Result};

pub(super) fn version<'de, D: serde::Deserializer<'de>>(d: D) -> Result<(), D::Error> {
    match u32::deserialize(d)? {
        3 => Ok(()),
        _ => Err(serde::de::Error::custom("unsupported policy version")),
    }
}

impl Policy {
    pub fn from_approved_file(path: &Path, bounded: bool) -> Result<Self, String> {
        Self::load(path, None, bounded).map(Arc::unwrap_or_clone)
    }

    pub fn from_file(path: &Path) -> Result<Self, String> {
        Self::read(path, None).map(Arc::unwrap_or_clone)
    }

    pub fn read(path: &Path, previous: Option<&Arc<Self>>) -> Result<Arc<Self>, String> {
        Self::load(path, previous, false)
    }

    fn load(path: &Path, previous: Option<&Arc<Self>>, bounded: bool) -> Result<Arc<Self>, String> {
        let source =
            read_document(path).map_err(|e| format!("read policy {}: {e}", path.display()))?;
        // Preserve expiry across reads of the same bytes, even if an editor
        // replaces a file without changing its size or modification time.
        if let Some(policy) = previous {
            if policy
                .source
                .as_ref()
                .is_some_and(|(p, old)| p == path && old.as_ref() == source)
            {
                return Ok(policy.clone());
            }
        }
        let mut policy = parse(&source, bounded)
            .map_err(|e| format!("invalid policy {}: {e}", path.display()))?;
        policy.source = Some((path.to_owned(), source.into()));
        Ok(Arc::new(policy))
    }
}

pub(super) fn parse(source: &str, bounded: bool) -> Result<Policy> {
    let json = source
        .trim_start()
        .strip_prefix('{')
        .is_some_and(|s| s.trim_start().starts_with('"'));
    // Never let YAML repair malformed JSON. Both decoders populate a mapping
    // that rejects duplicate keys before conversion can erase a restriction.
    let raw: serde_yaml_ng::Value = if json {
        serde_json::from_str(source)?
    } else {
        serde_yaml_ng::from_str(source)?
    };
    let mut doc = serde_json::to_value(raw)?;
    let map = doc.as_object_mut().context("expected a policy document")?;
    ensure!(!map.is_empty(), "empty policy document");
    if map.contains_key("rules")
        && (json
            || map.contains_key("version")
            || map.contains_key("ttl")
            || map.contains_key("idle_timeout"))
        && !["default_decision", "disabled_tools", "delivery"]
            .iter()
            .any(|k| map.contains_key(*k))
    {
        return serde_json::from_value::<Policy>(doc)?
            .validate()
            .map_err(anyhow::Error::msg);
    }
    let mut p = Policy::default();
    if let Some(v) = map.remove("excluded_apps") {
        p.excluded_apps = excluded_apps(v)?;
    }
    if let Some(version) = map.remove("version") {
        match (version.as_u64(), map.remove("mode")) {
            (Some(1 | 2), Some(mode)) if bounded && mode == "bounded" => {}
            (Some(3), None) => {}
            _ => bail!("unsupported capability manifest version or mode"),
        }
        let mut seconds = |key| -> Result<_> {
            map.remove(key)
                .map(|v| {
                    let raw = v.as_str().context("expected a duration")?;
                    parse_duration(raw)
                        .map(|t| t.as_secs())
                        .map_err(anyhow::Error::msg)
                })
                .transpose()
        };
        p.ttl = seconds("expires_after")?;
        p.idle_timeout = seconds("idle_timeout")?;
        ensure!(
            p.ttl.is_none_or(|t| t <= 86400)
                && p.ttl.zip(p.idle_timeout).is_none_or(|(t, i)| i <= t),
            "invalid manifest lifetime"
        );
        p.resources(&map.remove("resources").unwrap_or(json!({})))?;
    } else if !["deny", "ask", "allow"]
        .iter()
        .any(|k| map.contains_key(*k))
    {
        // The old YAML rule form had a configurable fallback and
        // combined overlapping decisions by severity.
        if let Some(mode) = map.remove("delivery") {
            let mut rule = Rule::new("*", Decision::Deny);
            rule.when.delivery = match mode.as_str() {
                Some("background_only") => Some(Delivery::Foreground),
                Some("foreground_only") => Some(Delivery::Background),
                Some("both") => None,
                _ => bail!("invalid delivery"),
            };
            if rule.when.delivery.is_some() {
                p.rules.push(rule);
            }
        }
        if let Some(disabled) = map.remove("disabled_tools") {
            for name in serde_json::from_value::<Vec<String>>(disabled)? {
                p.rules.push(Rule::new(name, Decision::Deny));
            }
        }
        if let Some(rules) = map.remove("rules") {
            p.rules.extend(serde_json::from_value::<Vec<Rule>>(rules)?);
            p.rules.sort_by_key(|r| std::cmp::Reverse(r.decision));
        }
        let fallback = map.remove("default_decision").unwrap_or(json!("allow"));
        p.rules
            .push(Rule::new("*", serde_json::from_value(fallback)?));
    }
    lists(map, &mut p.rules)?;
    p.validate().map_err(anyhow::Error::msg)
}

fn lists(map: &mut serde_json::Map<String, Value>, rules: &mut Vec<Rule>) -> Result<()> {
    for (key, decision) in [
        ("deny", Decision::Deny),
        ("ask", Decision::Ask),
        ("allow", Decision::Allow),
    ] {
        let Some(section) = map.remove(key) else {
            continue;
        };
        let mut entries = vec![];
        match section {
            Value::Array(list) => entries = list,
            Value::Object(lists) => {
                for (kind, list) in lists {
                    ensure!(
                        matches!(kind.as_str(), "tools" | "rules"),
                        "unknown {key} list"
                    );
                    entries.extend(serde_json::from_value::<Vec<Value>>(list)?);
                }
            }
            _ => bail!("expected a {key} list"),
        }
        for mut entry in entries {
            if let Some(tool) = entry.as_str() {
                rules.push(Rule::new(tool, decision));
            } else {
                fields(&entry, &["tool", "constraints"])?;
                entry["decision"] = json!(key);
                rules.push(serde_json::from_value(entry)?);
            }
        }
    }
    if let Some(key) = map.keys().next() {
        bail!("unknown field {key}");
    }
    Ok(())
}

fn fields(value: &Value, names: &[&str]) -> Result<()> {
    for key in value.as_object().context("expected a mapping")?.keys() {
        ensure!(names.contains(&key.as_str()), "unknown field {key}");
    }
    Ok(())
}

fn list<'a>(object: &'a Value, key: &str) -> Result<&'a [Value]> {
    match object.get(key) {
        None => Ok(&[]),
        Some(Value::Array(values)) => Ok(values),
        Some(_) => bail!("expected a list for {key}"),
    }
}

fn section<'a>(object: &'a Value, key: &str, keys: &[&str]) -> Result<&'a Value> {
    let Some(value) = object.get(key) else {
        return Ok(&Value::Null);
    };
    fields(value, keys)?;
    Ok(value)
}

fn outside(values: &[Value]) -> Value {
    json!({"not":true,"allowed":values})
}
fn no_target(targets: &[Value]) -> Value {
    if targets.is_empty() {
        json!({})
    } else {
        json!({"@target":{"items":outside(targets)}})
    }
}
fn pids(values: &[Value]) -> Result<Vec<Value>> {
    values
        .iter()
        .map(|v| {
            ensure!(
                v.as_u64()
                    .is_some_and(|n| (1..=u32::MAX as u64).contains(&n)),
                "invalid pid"
            );
            Ok(json!({"pid":v}))
        })
        .collect()
}
fn windows<'a>(section: &'a Value, key: &str) -> Result<&'a [Value]> {
    let entries = list(section, key)?;
    for w in entries {
        fields(w, &["pid", "window_id"])?;
        ensure!(
            w["pid"].as_u64().is_some_and(|p| p > 0)
                && w["window_id"].as_u64().is_some_and(|id| id > 0),
            "invalid window"
        );
    }
    Ok(entries)
}

impl Policy {
    fn deny(&mut self, tool: &str, constraints: Value) -> Result<()> {
        let mut rule = Rule::new(tool, Decision::Deny);
        rule.when.constraints = serde_json::from_value(constraints)?;
        self.rules.push(rule);
        Ok(())
    }

    fn resources(&mut self, r: &Value) -> Result<()> {
        fields(
            r,
            &[
                "desktop",
                "apps",
                "processes",
                "files",
                "paths",
                "browser",
                "origins",
                "clipboard",
                "driver_configuration",
            ],
        )?;

        let targets = self.applications(r)?;
        self.browser(r, targets)?;
        self.files(r)?;
        let clipboard = section(r, "clipboard", &["system_clipboard"])?;
        let clip = section(clipboard, "system_clipboard", &["content_kind"])?;
        let mut kinds = list(clip, "content_kind")?.to_vec();
        if kinds.contains(&json!("text")) {
            kinds.push(json!("types"));
        }
        if kinds.contains(&json!("file")) {
            kinds.push(json!("file_url"));
        }
        ensure!(
            kinds.iter().all(|v| matches!(
                v.as_str(),
                Some("image" | "text" | "file" | "file_url" | "types")
            )),
            "invalid clipboard kind"
        );
        for tool in ["clipboard_read", "clipboard_write"] {
            self.deny(tool, json!({"@content_kind":outside(&kinds)}))?;
        }
        let changes = list(section(r, "driver_configuration", &["changes"])?, "changes")?;
        for change in changes {
            fields(change, &["key", "value"])?;
            ensure!(
                change["key"].is_string() && change.get("value").is_some(),
                "invalid configuration change"
            );
        }
        self.deny(
            "set_config",
            json!({"@changes":{"not":true,"items":{"allowed":changes}}}),
        )
    }

    fn applications(&mut self, r: &Value) -> Result<Vec<Value>> {
        let desktop = section(r, "desktop", &["display", "applications", "windows"])?;
        let mut targets = vec![];
        if let Some(display) = desktop.get("display") {
            if display.as_bool().context("invalid desktop.display")? {
                targets.push(json!("display"));
            }
        }
        targets.extend(pids(list(desktop, "applications")?)?);
        targets.extend_from_slice(windows(desktop, "windows")?);
        let mut terminate = pids(list(section(r, "processes", &["terminate"])?, "terminate")?)?;
        let mut bundles = vec![];
        let mut executables = vec![];
        for app in list(r, "apps")? {
            fields(
                app,
                &["bundle_id", "executable", "launch", "windows", "terminate"],
            )?;
            ensure!(
                app.get("bundle_id").is_some() || app.get("executable").is_some(),
                "missing application identity"
            );
            ensure!(
                app.get("launch").is_none_or(Value::is_boolean)
                    && app.get("windows").is_none_or(|w| w == "all" || w == "deny")
                    && app
                        .get("terminate")
                        .is_none_or(|t| t == "driver_launched" || t == "any" || t == "deny"),
                "invalid app permission"
            );
            for (key, ids) in [
                ("bundle_id", &mut bundles),
                ("executable", &mut executables),
            ] {
                let Some(id) = app.get(key) else { continue };
                ensure!(
                    id.as_str().is_some_and(|s| !s.trim().is_empty()),
                    "invalid {key}"
                );
                if app["launch"] == true {
                    ids.push(id.clone());
                }
                let identity = json!({(key):id});
                if app["windows"] != "deny" {
                    targets.push(identity.clone());
                }
                // The session independently verifies ownership before termination.
                if app["terminate"] == "driver_launched" || app["terminate"] == "any" {
                    terminate.push(identity);
                }
            }
        }
        self.deny("kill_app", no_target(&terminate))?;
        let absent = json!({"optional":true,"allowed":[]});
        self.deny(
            "launch_app",
            json!({"bundle_id":absent,"path":absent,"launch_path":absent}),
        )?;
        for (key, ids) in [
            ("bundle_id", &bundles),
            ("path", &executables),
            ("launch_path", &executables),
        ] {
            self.deny("launch_app", json!({(key):outside(ids)}))?;
        }
        for key in ["name", "aumid", "urls", "additional_arguments"] {
            self.deny("launch_app", json!({(key):outside(&[json!([])])}))?;
        }

        Ok(targets)
    }
    fn browser(&mut self, r: &Value, mut targets: Vec<Value>) -> Result<()> {
        let browser = section(r, "browser", &["profiles", "existing_profiles", "origins"])?;
        let existing = windows(browser, "existing_profiles")?;
        ensure!(
            r.get("origins").is_none() || browser.get("origins").is_none(),
            "duplicate origins"
        );
        let mut origins = vec![];
        for v in list(browser, "origins")?.iter().chain(list(r, "origins")?) {
            let url = url::Url::parse(v.as_str().context("invalid origin")?)?;
            ensure!(
                matches!(url.scheme(), "https" | "http"),
                "invalid browser origin"
            );
            origins.push(json!(url.origin().ascii_serialization()));
        }
        self.deny(
            "browser_cdp",
            json!({"origin":{"not":true,"optional":true,"allowed":origins}}),
        )?;
        let mut profiles = vec![];
        for profile in list(browser, "profiles")? {
            fields(profile, &["kind"])?;
            match profile["kind"].as_str() {
                Some("isolated") => {
                    profiles.extend([json!("isolated_new"), json!("isolated_named")])
                }
                Some("existing_profile" | "isolated_new" | "isolated_named") => {
                    profiles.push(profile["kind"].clone())
                }
                _ => bail!("invalid browser profile"),
            }
        }
        if !profiles.contains(&json!("existing_profile")) {
            let mut denied = no_target(existing);
            denied["strategy"] = json!({"allowed":[{"kind":"existing_profile"}]});
            self.deny("browser_prepare", denied)?;
        }
        self.deny("browser_prepare", json!({"@profile":outside(&profiles)}))?;

        // Native input cannot be confined to a tab's origin.
        let native = if origins.is_empty() {
            no_target(&targets)
        } else {
            self.deny("run_steps", json!({}))?;
            json!({})
        };
        for tool in cua_driver_contract::ACTION_RESULT_TOOLS
            .iter()
            .copied()
            .chain([
                "get_window_state",
                "browser_window_tabs",
                "select_browser_tab",
                "get_desktop_state",
                "bring_to_front",
            ])
        {
            self.deny(tool, native.clone())?;
        }
        targets.extend_from_slice(existing);
        self.deny("get_browser_state", no_target(&targets))
    }
    fn files(&mut self, r: &Value) -> Result<()> {
        ensure!(
            r.get("files").is_none() || r.get("paths").is_none(),
            "duplicate paths"
        );
        let files = section(
            r,
            if r.get("paths").is_some() {
                "paths"
            } else {
                "files"
            },
            &["read", "write", "deny"],
        )?;
        let denied = list(files, "deny").context("expected a list for files.deny")?;
        // A browser hint may probe its own port file without a general read
        // grant. An excluded profile must never be probed.
        if !denied.is_empty() {
            self.deny(
                "get_browser_state",
                json!({"profile_dir":{"not":true,"path":{"deny":denied}}}),
            )?;
        }
        for (key, write) in [
            ("image_path", false),
            ("file_path", false),
            ("output_dir", true),
            ("screenshot_out_file", true),
            ("debug_image_out", true),
        ] {
            let allowed = list(files, if write { "write" } else { "read" })?;
            self.deny(
                "*",
                json!({(key):{"not":true,"path":{"allowed":allowed,"deny":denied,"write":write}}}),
            )?;
        }

        Ok(())
    }
}
