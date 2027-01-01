// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Compile each approved manifest into an allow list and a resource guard.
use super::*;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::Path;

/// The existing manifest rule carries compiled resource guards. Keeping its
/// public shape preserves exhaustive matches on Rule in downstream clients.
#[derive(Clone, Debug)]
pub enum Resources {
    Capabilities(CapabilityManifest),
    ExcludedApps(excluded_apps::ExclusionRule),
}

impl Resources {
    pub(super) fn capabilities(&self) -> Option<&CapabilityManifest> {
        match self {
            Self::Capabilities(manifest) => Some(manifest),
            Self::ExcludedApps(_) => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct CapabilityManifest {
    pub(super) version: u64,
    pub(super) expires: Option<u128>,
    pub(super) idle: Option<Duration>,
    digest: String,
    data: Value,
}

/// The part of the document [`CapabilityManifest::data`] is read from. Every
/// field is typed and an unknown one is an error: a rule the checks below
/// cannot read would be skipped, and a skipped `deny` opens what it names.
#[derive(Deserialize)]
struct Document {
    resources: Option<ResourceRules>,
}
#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct ResourceRules {
    apps: Vec<AppRule>,
    browser: BrowserRules,
    desktop: DesktopRules,
    files: FileRules,
    processes: ProcessRules,
    driver_configuration: ConfigurationRules,
    clipboard: ClipboardRules,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AppRule {
    bundle_id: Option<String>,
    executable: Option<String>,
    #[serde(default)]
    launch: bool,
    windows: Option<AppWindows>,
    terminate: Option<String>,
}
/// An app rule covers every window of the app. Nothing narrower is enforced.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum AppWindows {
    All,
}
#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct BrowserRules {
    existing_profiles: Vec<WindowRule>,
    profiles: Vec<ProfileRule>,
    origins: Vec<String>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProfileRule {
    kind: String,
}
#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct DesktopRules {
    applications: Vec<i64>,
    windows: Vec<WindowRule>,
    display: bool,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WindowRule {
    pid: i64,
    window_id: u64,
}
#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct FileRules {
    read: Vec<PathRule>,
    write: Vec<PathRule>,
    deny: Vec<String>,
}
#[derive(Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
enum PathRule {
    Exact(String),
    Directory {
        dir: String,
        #[serde(default)]
        recursive: bool,
    },
}
#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct ProcessRules {
    terminate: Vec<i64>,
}
#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct ConfigurationRules {
    changes: Vec<ConfigurationChange>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ConfigurationChange {
    key: String,
    value: Value,
}
#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct ClipboardRules {
    system_clipboard: Option<SystemClipboardRule>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SystemClipboardRule {
    content_kind: Vec<String>,
}

fn entries(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}
fn contains(v: &Value, item: &Value) -> bool {
    !item.is_null() && entries(v).any(|x| x == item)
}
fn origin(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    matches!(parsed.scheme(), "http" | "https").then(|| parsed.origin().ascii_serialization())
}
/// `path` without links. Parts that do not exist yet are kept as written.
fn resolve(path: &Path) -> std::path::PathBuf {
    path.ancestors()
        .find_map(|known| {
            let rest = path.strip_prefix(known).ok()?;
            Some(known.canonicalize().ok()?.join(rest))
        })
        .unwrap_or_else(|| path.to_owned())
}
impl Restrictions {
    pub fn from_manifest_file(path: &Path) -> Result<Self, String> {
        let bytes = std::fs::read(path)
            .map_err(|e| format!("read capability manifest {}: {e}", path.display()))?;
        // Parse through a YAML mapping so a repeated key cannot erase a rule.
        let raw: serde_yaml_ng::Value = serde_yaml_ng::from_slice(&bytes)
            .map_err(|e| format!("invalid capability manifest: {e}"))?;
        let doc =
            serde_json::to_value(raw).map_err(|e| format!("invalid capability manifest: {e}"))?;
        let version = doc["version"]
            .as_u64()
            .filter(|n| (1..=3).contains(n))
            .ok_or("unsupported capability manifest version")?;
        if !doc.as_object().is_some_and(|o| {
            o.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "version"
                        | "mode"
                        | "expires_after"
                        | "idle_timeout"
                        | "resources"
                        | "allow"
                        | "deny"
                        | "ask"
                )
            })
        }) {
            return Err("unknown capability manifest field".into());
        }
        let lifetime = |key: &str| {
            doc.get(key)
                .map(|v| parse_duration(v.as_str().ok_or("invalid timeout")?))
                .transpose()
        };
        let (ttl, idle) = (lifetime("expires_after")?, lifetime("idle_timeout")?);
        if version < 3 && (doc["mode"] != "bounded" || ttl.is_none() || idle.is_none())
            || version == 3 && doc.get("mode").is_some()
        {
            return Err("invalid mode or lifetime for capability manifest version".into());
        }
        if ttl.is_some_and(|x| x.is_zero() || x.as_secs() > 86400)
            || idle.is_some_and(|x| x.is_zero() || ttl.is_some_and(|t| x > t))
        {
            return Err("invalid manifest lifetime".into());
        }
        let mut policy = Self::lists(&doc)?;
        for rule in &policy.rules {
            if let Rule::Tool { constraints, .. } = rule {
                if !constraints.values().all(Constraint::valid) {
                    return Err("invalid capability constraint".into());
                }
            }
        }
        // Read from the file again: this error names the field and its line.
        let Document { resources } = serde_yaml_ng::from_slice(&bytes)
            .map_err(|e| format!("invalid capability manifest: {e}"))?;
        let data = serde_json::to_value(resources.unwrap_or_default())
            .map_err(|e| format!("invalid capability manifest: {e}"))?;
        if entries(&data["browser"]["origins"]).next().is_some()
            && [
                "click",
                "hover",
                "drag",
                "scroll",
                "type_text",
                "press_key",
                "set_value",
                "run_steps",
                "parallel_mouse_drag",
                "get_window_state",
                "browser_window_tabs",
                "select_browser_tab",
                "get_desktop_state",
            ]
            .iter()
            .any(|t| policy.listable(t))
        {
            return Err("origin-scoped capability manifests cannot allow desktop access".into());
        }
        for section in ["deny", "read", "write"] {
            for path in entries(&data["files"][section]) {
                let path = Path::new(
                    path.as_str()
                        .or_else(|| path["dir"].as_str())
                        .ok_or("invalid path")?,
                );
                if !path.is_absolute()
                    || path
                        .components()
                        .any(|c| c == std::path::Component::ParentDir)
                {
                    return Err("manifest paths must be absolute and normalized".into());
                }
            }
        }
        let domain = if version == 3 {
            "cua-driver-capability-manifest"
        } else {
            "cua-driver-session-policy"
        };
        let digest = format!(
            "{:x}",
            Sha256::new()
                .chain_update(format!("{domain}-v{version}\0"))
                .chain_update(bytes)
                .finalize()
        );
        policy
            .rules
            .push(Rule::Manifest(Arc::new(Resources::Capabilities(
                CapabilityManifest {
                    version,
                    expires: ttl.map(|d| now_unix_ms() + d.as_millis()),
                    idle,
                    digest,
                    data,
                },
            ))));
        Ok(policy)
    }
}
impl CapabilityManifest {
    pub(super) fn status(&self, policy: &Restrictions) -> Value {
        let count = |kind| {
            policy
                .rules
                .iter()
                .filter(|r| matches!(r,Rule::Tool{decision,..} if *decision==kind))
                .count()
        };
        serde_json::json!({
           "version":self.version,"sha256":self.digest,
           "expires_unix_ms":self.expires,"idle_timeout_seconds":self.idle.map(|d|d.as_secs()),
           "expired":policy.is_expired(),"idle_expired":false,
           "allow_count":count(Decision::Allow),"deny_count":policy.disabled_tools.len()+count(Decision::Deny),
           "ask_count":count(Decision::Ask)
        })
    }
    pub(super) fn denied(&self, path: &Path) -> bool {
        // Either side may be spelled through a link, so compare the real
        // locations as well as the paths as given.
        let overlap = |a: &Path, b: &Path| a.starts_with(b) || b.starts_with(a);
        let real = resolve(path);
        entries(&self.data["files"]["deny"]).any(|v| {
            v.as_str().is_none_or(|p| {
                let denied = Path::new(p);
                overlap(path, denied) || overlap(&real, &resolve(denied))
            })
        })
    }
    fn file(&self, kind: &str, raw: &str) -> bool {
        let path = Path::new(raw);
        // Never let a relative component or symlink leave an approved directory.
        if !path.is_absolute()
            || path
                .components()
                .any(|c| c == std::path::Component::ParentDir)
        {
            return false;
        }
        let target = match path.canonicalize() {
            Ok(path) => path,
            Err(e) if kind == "write" && e.kind() == std::io::ErrorKind::NotFound => {
                let (Some(parent), Some(file)) = (path.parent(), path.file_name()) else {
                    return false;
                };
                // A missing target is writable only if the directory entry itself
                // is absent. A dangling link also fails canonicalization.
                if !matches!(path.symlink_metadata(),Err(e) if e.kind()==std::io::ErrorKind::NotFound)
                {
                    return false;
                }
                let Ok(parent) = parent.canonicalize() else {
                    return false;
                };
                parent.join(file)
            }
            Err(_) => return false,
        };
        !self.denied(path)
            && !self.denied(&target)
            && entries(&self.data["files"][kind]).any(|v| {
                (v.as_str() == Some(raw)
                    && path.parent().is_some_and(|p| {
                        p.canonicalize()
                            .is_ok_and(|root| target.parent() == Some(&root))
                    }))
                    || v["dir"].as_str().is_some_and(|dir| {
                        let Ok(root) = Path::new(dir).canonicalize() else {
                            return false;
                        };
                        if v["recursive"] == true {
                            path.starts_with(dir) && target.starts_with(root)
                        } else {
                            path.parent() == Some(Path::new(dir)) && target.parent() == Some(&root)
                        }
                    })
            })
    }
    pub(super) fn origin(&self, url: &str) -> bool {
        origin(url).is_some_and(|o| {
            entries(&self.data["browser"]["origins"])
                .any(|x| x.as_str().and_then(origin).is_some_and(|s| s == o))
        })
    }
    pub(super) fn permits(&self, tool: &str, args: Arguments<'_>, f: &Evidence) -> bool {
        let a = match args {
            Arguments::Wire(value, _) => value,
            _ => &Value::Null,
        };
        let r = &self.data;
        let d = &r["desktop"];
        let b = &r["browser"];
        let pid = &a["pid"];
        let window = |w: &Value| {
            !pid.is_null()
                && !a["window_id"].is_null()
                && w["pid"] == *pid
                && w["window_id"] == a["window_id"]
        };
        let app = |x: &Value| {
            x["bundle_id"]
                .as_str()
                .is_some_and(|id| Some(id) == f.bundle)
                || x["executable"]
                    .as_str()
                    .is_some_and(|p| Some(p) == f.process.and_then(|p| p.executable.as_deref()))
        };
        let target = || {
            if pid.is_null() {
                d["display"] == true
            } else {
                contains(&d["applications"], pid)
                    || entries(&d["windows"]).any(window)
                    || entries(&r["apps"]).any(app)
            }
        };
        for (key, kind) in [
            ("screenshot_out_file", "write"),
            ("debug_image_out", "write"),
            ("image_path", "read"),
            ("file_path", "read"),
            ("output_dir", "write"),
        ] {
            if a[key].as_str().is_some_and(|p| !self.file(kind, p)) {
                return false;
            }
        }
        match tool {
            "browser_prepare" => {
                let profile = |kind: &str| {
                    entries(&b["profiles"]).any(|x| {
                        x["kind"] == kind
                            || kind.starts_with("isolated_") && x["kind"] == "isolated"
                    })
                };
                (a["strategy"]["kind"] != "existing_profile"
                    || profile("existing_profile")
                    || entries(&b["existing_profiles"]).any(window))
                    && a["profile"]["mode"].as_str().map_or_else(
                        || a["allow_launch"] != true || profile("isolated_new"),
                        profile,
                    )
            }
            "browser_cdp" => match a["method"].as_str() {
                Some("Page.navigate") => {
                    a["params"]["url"].as_str().is_some_and(|s| self.origin(s))
                }
                Some("Runtime.evaluate") => {
                    f.internal_view && crate::browser::is_internal_view_params(&a["params"])
                }
                Some("Runtime.callFunctionOn" | "Page.navigateToHistoryEntry") => false,
                _ => true,
            },
            "launch_app" => {
                let (bundle, path, launch_path, extra) = match args {
                    Arguments::Launch(l) => (
                        l.bundle_id.as_deref(),
                        l.path.as_deref(),
                        l.launch_path.as_deref(),
                        l.name.is_some()
                            || l.aumid.is_some()
                            || !l.additional_arguments.is_empty()
                            || !l.urls.is_empty(),
                    ),
                    _ => (
                        a["bundle_id"].as_str(),
                        a["path"].as_str(),
                        a["launch_path"].as_str(),
                        a["name"].is_string()
                            || a["aumid"].is_string()
                            || entries(&a["additional_arguments"]).next().is_some()
                            || entries(&a["urls"]).next().is_some(),
                    ),
                };
                !extra
                    && (bundle.is_some() || path.is_some() || launch_path.is_some())
                    && [
                        ("bundle_id", bundle),
                        ("executable", path),
                        ("executable", launch_path),
                    ]
                    .into_iter()
                    .all(|(field, id)| {
                        id.is_none_or(|id| {
                            entries(&r["apps"]).any(|x| x["launch"] == true && x[field] == id)
                        })
                    })
            }
            "kill_app" => {
                let listed = match args {
                    Arguments::Kill(pid) => {
                        entries(&r["processes"]["terminate"]).any(|item| item == pid)
                    }
                    _ => contains(&r["processes"]["terminate"], pid),
                };
                listed
                    || entries(&r["apps"]).any(|x| {
                        app(x)
                            && (x["terminate"] == "any"
                                || f.launched && x["terminate"] == "driver_launched")
                    })
            }
            "get_desktop_state"
                if a["include_screenshot"] == false && a["screenshot_out_file"].is_null() =>
            {
                true
            }
            "get_browser_state" => target() || entries(&b["existing_profiles"]).any(window),
            "get_window_state"
            | "browser_window_tabs"
            | "select_browser_tab"
            | "get_desktop_state"
            | "click"
            | "drag"
            | "press_key"
            | "type_text"
            | "set_value"
            | "scroll"
            | "hover"
            | "invoke_menu"
            | "bring_to_front"
            | "set_window_frame"
            | "parallel_mouse_drag" => target(),
            "clipboard_read" | "clipboard_write" => {
                let kind = if a["image_path"].is_string() {
                    "image"
                } else if a["file_path"].is_string() {
                    "file"
                } else {
                    "text"
                };
                contains(
                    &r["clipboard"]["system_clipboard"]["content_kind"],
                    &Value::from(kind),
                )
            }
            "set_config" => a.as_object().is_some_and(|o| {
                o.iter().all(|(k, v)| {
                    k == "session"
                        || entries(&r["driver_configuration"]["changes"])
                            .any(|c| c["key"] == k.as_str() && c["value"] == *v)
                })
            }),
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn file_rules_reject_escapes_and_are_immutable_after_loading() {
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("shots");
        std::fs::create_dir(&output).unwrap();
        let document = temp.path().join("capabilities.json");
        std::fs::write(&document,json!({
          "version":3,"allow":["get_desktop_state"],"ask":["list_apps"],
          "resources":{"desktop":{"display":true},"files":{"write":[{"dir":output,"recursive":true}]}}
        }).to_string()).unwrap();
        let policy = Restrictions::from_manifest_file(&document).unwrap();
        std::fs::remove_file(document).unwrap();
        let write = |name: &str| {
            policy.decision(
                "get_desktop_state",
                &json!({"screenshot_out_file":output.join(name)}),
            )
        };
        assert_eq!(write("screen.png"), Decision::Allow);
        assert_eq!(write("../screen.png"), Decision::Deny);
        assert_eq!(policy.decision("list_apps", &json!({})), Decision::Ask);
        assert_eq!(
            policy.decision("clipboard_read", &json!({})),
            Decision::Deny
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(temp.path().join("outside"), output.join("dangling"))
                .unwrap();
            assert_eq!(write("dangling"), Decision::Deny);
            std::os::unix::fs::symlink(temp.path(), output.join("alias")).unwrap();
            assert_eq!(write("alias/screen.png"), Decision::Deny);
        }
    }

    /// The checks skip a rule they cannot read, so loading one would leave
    /// open what the operator wrote it to close.
    #[test]
    fn a_resource_rule_that_cannot_be_read_is_refused_by_name() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let (secret, later) = (json!(root.join("secret")), json!(root.join("later")));
        let document = root.join("capabilities.yaml");
        let load = |allow: &str, resources: &str| {
            let text = format!("version: 3\nallow: [{allow}]\nresources:\n{resources}");
            std::fs::write(&document, text).unwrap();
            Restrictions::from_manifest_file(&document)
        };
        let files = |deny: &str| {
            let root = json!(root);
            load(
                "get_desktop_state",
                &format!(
                    "  desktop: {{display: true}}\n  files:\n    write: [{{dir: {root}, recursive: true}}]\n{deny}"
                ),
            )
        };

        let policy = files(&format!("    deny: [{secret}, {later}]\n")).unwrap();
        for (name, expected) in [
            ("a.png", Decision::Allow),
            ("secret", Decision::Deny),
            ("later", Decision::Deny),
        ] {
            let args = json!({"screenshot_out_file": root.join(name)});
            assert_eq!(policy.decision("get_desktop_state", &args), expected);
        }

        for (deny, named) in [
            (format!("    deny: {secret}\n"), "resources.files.deny"),
            (
                format!("    deny: {{dir: {secret}}}\n"),
                "resources.files.deny",
            ),
            (
                format!("    deny: [{{dir: {secret}}}]\n"),
                "resources.files.deny[0]",
            ),
            (format!("    denied: [{secret}]\n"), "denied"),
            (
                format!("    deny: [{secret}]\n    deny: [{later}]\n"),
                "deny",
            ),
            (format!("  file: {{deny: [{secret}]}}\n"), "file"),
        ] {
            let error = files(&deny).expect_err(&deny);
            assert!(error.contains(named), "{deny}: {error}");
        }

        for (tool, resources, named) in [
            // Read as no origins, this also let desktop tools in beside them.
            (
                "click",
                "  browser: {origins: 'https://a.test'}\n",
                "resources.browser.origins",
            ),
            // An app rule always covers every window of the app.
            (
                "click",
                "  apps: [{bundle_id: a.test, windows: none}]\n",
                "resources.apps[0].windows",
            ),
        ] {
            let error = load(tool, resources).expect_err(resources);
            assert!(error.contains(named), "{resources}: {error}");
        }
    }

    #[test]
    fn every_resource_rule_still_loads_and_grants_what_it_names() {
        let temp = tempfile::tempdir().unwrap();
        let document = temp.path().join("capabilities.yaml");
        let source = temp.path().canonicalize().unwrap().join("in.png");
        std::fs::write(&source, "").unwrap();
        std::fs::write(
            &document,
            format!(
                r#"
version: 3
allow: [click, launch_app, kill_app, set_config, clipboard_write, browser_prepare]
resources:
  apps: [{{bundle_id: a.test, launch: true, windows: all, terminate: driver_launched}}]
  browser:
    profiles: [{{kind: isolated}}]
    existing_profiles: [{{pid: 41, window_id: 7}}]
    origins: []
  desktop: {{display: false, applications: [7], windows: [{{pid: 8, window_id: 9}}]}}
  files: {{read: [{}]}}
  processes: {{terminate: [12]}}
  driver_configuration: {{changes: [{{key: max_image_dimension, value: 800}}]}}
  clipboard: {{system_clipboard: {{content_kind: [text, image]}}}}
"#,
                json!(source)
            ),
        )
        .unwrap();
        let policy = Restrictions::from_manifest_file(&document).unwrap();
        for (tool, args, expected) in [
            ("click", json!({"pid":7,"window_id":1}), Decision::Allow),
            ("click", json!({"pid":8,"window_id":9}), Decision::Allow),
            ("click", json!({"pid":8,"window_id":1}), Decision::Deny),
            ("click", json!({"x":1,"y":1}), Decision::Deny),
            ("launch_app", json!({"bundle_id":"a.test"}), Decision::Allow),
            ("launch_app", json!({"bundle_id":"b.test"}), Decision::Deny),
            ("kill_app", json!({"pid":12}), Decision::Allow),
            ("kill_app", json!({"pid":13}), Decision::Deny),
            (
                "set_config",
                json!({"max_image_dimension":800}),
                Decision::Allow,
            ),
            (
                "set_config",
                json!({"max_image_dimension":801}),
                Decision::Deny,
            ),
            ("clipboard_write", json!({"text":"a"}), Decision::Allow),
            (
                "clipboard_write",
                json!({"image_path":source}),
                Decision::Allow,
            ),
            (
                "clipboard_write",
                json!({"image_path":document}),
                Decision::Deny,
            ),
            (
                "browser_prepare",
                json!({"allow_launch":true,"profile":{"mode":"isolated_new"}}),
                Decision::Allow,
            ),
            (
                "browser_prepare",
                json!({"strategy":{"kind":"existing_profile"},"pid":41,"window_id":8}),
                Decision::Deny,
            ),
        ] {
            assert_eq!(policy.decision(tool, &args), expected, "{tool} {args}");
        }

        // A manifest may leave the section out or empty.
        for resources in ["", "resources:\n", "resources: {}\n"] {
            std::fs::write(
                &document,
                format!("version: 3\nallow: [list_apps]\n{resources}"),
            )
            .unwrap();
            let policy = Restrictions::from_manifest_file(&document).unwrap();
            assert_eq!(policy.decision("list_apps", &json!({})), Decision::Allow);
        }
    }

    #[test]
    fn a_click_writes_its_debug_image_only_where_files_allow() {
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("shots");
        std::fs::create_dir(&output).unwrap();
        let document = temp.path().join("capabilities.json");
        std::fs::write(&document,json!({
          "version":3,"allow":["click"],
          "resources":{"desktop":{"applications":[7]},"files":{"write":[{"dir":output,"recursive":true}]}}
        }).to_string()).unwrap();
        let policy = Restrictions::from_manifest_file(&document).unwrap();
        let click = |path: Option<&Path>| {
            let mut args = json!({"pid":7,"window_id":1,"x":1,"y":1});
            if let Some(path) = path {
                args["debug_image_out"] = json!(path);
            }
            policy.decision("click", &args)
        };
        assert_eq!(click(None), Decision::Allow);
        assert_eq!(click(Some(&output.join("a.png"))), Decision::Allow);
        assert_eq!(click(Some(&document)), Decision::Deny);
        assert_eq!(click(Some(Path::new("~/a.png"))), Decision::Deny);
    }

    #[cfg(unix)]
    #[test]
    fn a_denied_path_named_through_a_link_covers_its_real_location() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let real = root.join("real");
        std::fs::create_dir_all(real.join("secret")).unwrap();
        std::os::unix::fs::symlink(&real, root.join("link")).unwrap();
        let document = root.join("capabilities.json");
        std::fs::write(
            &document,
            json!({
              "version":3,"allow":["get_desktop_state"],
              "resources":{"desktop":{"display":true},"files":{
                "write":[{"dir":real,"recursive":true}],
                "deny":[root.join("link/secret"), root.join("link/later")]}}
            })
            .to_string(),
        )
        .unwrap();
        let policy = Restrictions::from_manifest_file(&document).unwrap();
        let write = |name: &str| {
            policy.decision(
                "get_desktop_state",
                &json!({"screenshot_out_file":real.join(name)}),
            )
        };
        assert_eq!(write("a.png"), Decision::Allow);
        assert_eq!(write("secret/a.png"), Decision::Deny);
        // Denied before anything exists at that path.
        assert_eq!(write("later"), Decision::Deny);
        assert!(policy.path_touches_denied(&real.join("secret")));
    }
}
