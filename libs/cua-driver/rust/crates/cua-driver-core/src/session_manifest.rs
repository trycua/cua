// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Immutable capability manifest loaded at trusted daemon startup.
//!
//! The agent may propose this file, but selecting and approving it is a
//! launcher responsibility. The manifest only narrows the built-in,
//! managed, and user policy layers; it cannot introduce unreviewed tools.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::authority::compiled_policy;
pub use crate::policy::ToolDecision as ManifestDecision;
use crate::policy::ToolLists;

pub const CAPABILITY_MANIFEST_FILE_ENV: &str = "CUA_DRIVER_CAPABILITY_MANIFEST_FILE";
pub const CAPABILITY_MANIFEST_APPROVED_ENV: &str = "CUA_DRIVER_CAPABILITY_MANIFEST_APPROVED";

#[derive(Debug, Clone)]
pub struct SessionManifest {
    version: u32,
    sha256: String,
    expires_unix_ms: Option<u128>,
    idle_timeout: Option<Duration>,
    tools: ToolLists,
    existing_profiles: HashSet<(i64, u64)>,
    existing_profile_kind: bool,
    /// The isolated `browser_prepare` profile modes granted.
    isolated_modes: HashSet<&'static str>,
    browser_origins: HashSet<String>,
    applications: Vec<ApplicationGrant>,
    desktop_applications: HashSet<i64>,
    desktop_windows: HashSet<(i64, u64)>,
    desktop_display: bool,
    readable: PathGrants,
    writable: PathGrants,
    denied_roots: Vec<PathBuf>,
    clipboard_content_kinds: HashSet<String>,
    terminable_pids: HashSet<i64>,
    configuration_changes: Vec<(String, Value)>,
}

/// One `resources.apps` entry. It covers every window of the program.
#[derive(Debug, Clone)]
struct ApplicationGrant {
    identity: ProgramIdentity,
    launch: bool,
    terminate: TerminationGrant,
}

// Only the YAML manifest parser constructs these variants.
#[cfg_attr(not(feature = "yaml"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum ProgramIdentity {
    Bundle(String),
    /// Canonical absolute path.
    Executable(String),
}

// Only the YAML manifest parser constructs these variants.
#[cfg_attr(not(feature = "yaml"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminationGrant {
    Deny,
    DriverLaunched,
    Any,
}

/// The files one `resources.files` section grants.
#[derive(Debug, Clone, Default)]
struct PathGrants {
    exact: HashSet<String>,
    /// Directories, and whether each covers everything below it or only its
    /// direct children.
    roots: Vec<(PathBuf, bool)>,
}

impl ProgramIdentity {
    /// Whether a launch that names `value`, as a bundle id or as a path,
    /// starts this program.
    fn names(&self, value: &str, as_bundle: bool) -> bool {
        match self {
            Self::Bundle(granted) if as_bundle => {
                !is_windows_path_identity(granted) && granted == value
            }
            Self::Executable(_) if as_bundle => false,
            Self::Executable(granted) if granted == value => true,
            Self::Bundle(granted) | Self::Executable(granted) => {
                is_windows_path_identity(value) && same_windows_program(granted, value)
            }
        }
    }
}

impl PathGrants {
    fn allows(&self, path: &str) -> bool {
        let candidate = Path::new(path);
        self.exact.contains(path)
            || self.roots.iter().any(|(root, recursive)| {
                candidate == root
                    || if *recursive {
                        candidate.starts_with(root)
                    } else {
                        candidate.parent() == Some(root)
                    }
            })
    }
}

impl SessionManifest {
    pub fn version(&self) -> u32 {
        self.version
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    pub fn expires_unix_ms(&self) -> Option<u128> {
        self.expires_unix_ms
    }

    pub fn idle_timeout(&self) -> Option<Duration> {
        self.idle_timeout
    }

    /// Whether `resources.files.deny` names any path.
    pub fn has_denied_paths(&self) -> bool {
        !self.denied_roots.is_empty()
    }

    /// Whether `path` lies inside a `files.deny` root or contains one.
    pub fn path_touches_denied(&self, path: &Path) -> bool {
        self.denied_roots
            .iter()
            .any(|root| path_within(path, root) || path_within(root, path))
    }

    /// How many tools the manifest allows and denies.
    pub fn counts(&self) -> (usize, usize) {
        (self.tools.allow.len(), self.tools.deny.len())
    }

    pub fn decision(&self, tool: &str) -> ManifestDecision {
        self.tools.decision(tool)
    }

    /// Enforce resource fields for adapters that have completed migration.
    /// An allow-list entry for a tool never implies access to an undeclared
    /// browser process, native window, or origin.
    pub fn authorize_call(&self, tool: &str, args: &Value) -> Result<(), String> {
        self.authorize_call_with_internal_view(tool, args, false)
    }

    /// Like [`Self::authorize_call`], except `allow_internal_browser_view` may
    /// only be set by the trusted in-process Rust entry point (never from wire
    /// arguments) to permit packed `browser`'s pinned read-only `view.js`
    /// snapshot. Downstream `browser_bound_input` and `BrowserEngine::authorize_origin`
    /// checks still confine the live tab to `resources.browser.origins`.
    pub(crate) fn authorize_call_with_internal_view(
        &self,
        tool: &str,
        args: &Value,
        allow_internal_browser_view: bool,
    ) -> Result<(), String> {
        match tool {
            "browser_prepare" => self.authorize_browser_prepare(args),
            "browser_cdp" => match args["method"].as_str() {
                Some("Page.navigate") => {
                    let url = text(args, "/params/url")
                        .ok_or_else(|| "Page.navigate requires params.url".to_owned())?;
                    self.authorize_browser_url(url)
                }
                Some("Runtime.evaluate")
                    if allow_internal_browser_view
                        && crate::browser::is_internal_view_params(&args["params"]) =>
                {
                    Ok(())
                }
                // An origin ceiling cannot bound arbitrary page code or a history entry.
                Some(
                    "Runtime.evaluate" | "Runtime.callFunctionOn" | "Page.navigateToHistoryEntry",
                ) => Err(
                    "the capability manifest cannot restrict this method to an approved origin"
                        .to_owned(),
                ),
                _ => Ok(()),
            },
            "launch_app" => self.authorize_launch(args),
            _ => Ok(()),
        }
    }

    /// Admit each browser a `browser_prepare` call asks for: the existing
    /// profile it attaches to, and the isolated one it may launch.
    fn authorize_browser_prepare(&self, args: &Value) -> Result<(), String> {
        if text(args, "/strategy/kind") == Some("existing_profile") {
            let missing = |field: &str| format!("bounded existing-profile access requires {field}");
            let window = window_of(args, missing)?;
            if !self.existing_profile_kind && !self.existing_profiles.contains(&window) {
                let (pid, window_id) = window;
                return Err(format!(
                    "browser pid {pid} window {window_id} is outside the capability manifest"
                ));
            }
        }
        let mode = match args.get("profile").filter(|profile| !profile.is_null()) {
            Some(profile) => profile["mode"].as_str().ok_or_else(|| {
                "bounded isolated browser access requires profile.mode".to_owned()
            })?,
            None if args["allow_launch"] == true => "isolated_new",
            None => return Ok(()),
        };
        if self.isolated_modes.contains(mode) {
            Ok(())
        } else {
            Err(format!(
                "isolated browser profile mode '{mode}' is outside the capability manifest"
            ))
        }
    }

    /// Admit a launch only when every identity the request names matches a
    /// `resources.apps` entry with `launch: true`. Platforms resolve these
    /// fields in different orders (Linux ignores `bundle_id`, Windows prefers
    /// `launch_path` and `path`), so each one present must pass on its own.
    /// A display name or command cannot be tied to an identity before the
    /// platform resolves it, so only exact bundle ids and absolute paths pass.
    fn authorize_launch(&self, args: &Value) -> Result<(), String> {
        let mut identified = false;
        for field in ["bundle_id", "aumid", "name", "path", "launch_path"] {
            let Some(value) = args.get(field) else {
                continue;
            };
            let value = value
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("bounded launch requires {field} to be a string"))?;
            identified = true;
            let names_bundle = matches!(field, "bundle_id" | "aumid");
            if !self.applications.iter().any(|application| {
                application.launch && application.identity.names(value, names_bundle)
            }) {
                return Err(format!(
                    "launch_app {field} '{value}' is outside the capability manifest"
                ));
            }
        }
        if identified {
            Ok(())
        } else {
            Err("bounded launch requires a bundle_id or an absolute application path".to_owned())
        }
    }

    /// Validate a live top-level document after redirects and before input.
    pub fn authorize_browser_url(&self, raw: &str) -> Result<(), String> {
        self.authorize_origin(&canonical_origin(raw)?)
    }

    fn authorize_origin(&self, origin: &str) -> Result<(), String> {
        self.browser_origins
            .contains(origin)
            .then_some(())
            .ok_or_else(|| "the live browser origin is outside the capability manifest".to_owned())
    }

    /// Match the implementation-attested resource of an active adapter
    /// against the immutable capability manifest. A tool allow-list entry alone
    /// never widens the resources approved at launch.
    pub fn authorize_protected_resource(
        &self,
        adapter_id: &str,
        resource: &Value,
    ) -> Result<(), String> {
        let kind = text(resource, "/kind")
            .ok_or_else(|| format!("{adapter_id} did not attest a resource kind"))?;
        let display = |what: &str| {
            self.desktop_display
                .then_some(())
                .ok_or_else(|| format!("{what} is outside the capability manifest"))
        };
        match (adapter_id, kind) {
            ("private_observation", "window") | ("desktop_input", "window_input") => {
                self.authorize_desktop_window(resource)
            }
            ("private_observation", "application") | ("desktop_input", "application_input") => {
                self.authorize_desktop_application(resource)
            }
            ("private_observation", "display") => display("desktop display observation"),
            ("desktop_input", "display_input") => display("desktop-wide input"),
            ("private_observation", "session_trajectory_recording") => Ok(()),
            ("file_transfer_and_output", _) => {
                // Stopping a live recording is never refused by files.deny:
                // its directory was checked at start, and a refused stop would
                // leave capture running and writing there.
                if kind != "recording_finalize" {
                    self.refuse_denied_paths(resource)?;
                }
                self.authorize_file_resource(kind, resource)
            }
            ("clipboard", "system_clipboard") => self.authorize_clipboard(resource),
            ("browser_bound_input", _) => {
                let origin = text(resource, "/live_origin")
                    .ok_or_else(|| "browser resource did not attest a live origin".to_owned())?;
                self.authorize_origin(origin)
            }
            ("process_control", _) => self.authorize_termination(resource),
            ("driver_configuration", _) => self.authorize_configuration(resource),
            _ => Err(format!(
                "{adapter_id} resource kind '{kind}' is outside the capability manifest"
            )),
        }
    }

    fn authorize_termination(&self, resource: &Value) -> Result<(), String> {
        let pid = resource
            .pointer("/fingerprint/pid")
            .and_then(Value::as_i64)
            .ok_or_else(|| "process control did not attest a pid".to_owned())?;
        let driver_owned = resource["driver_owned"] == true;
        let executable = text(resource, "/fingerprint/executable");
        let granted = self.applications.iter().any(|application| {
            let named = matches!(
                &application.identity,
                ProgramIdentity::Executable(path) if Some(path.as_str()) == executable
            );
            named
                && match application.terminate {
                    TerminationGrant::Deny => false,
                    TerminationGrant::DriverLaunched => driver_owned,
                    TerminationGrant::Any => true,
                }
        });
        if granted || self.terminable_pids.contains(&pid) {
            Ok(())
        } else {
            Err(format!(
                "process pid {pid} is outside the capability manifest"
            ))
        }
    }

    fn authorize_configuration(&self, resource: &Value) -> Result<(), String> {
        let changes = resource["exact_changes"]
            .as_object()
            .ok_or_else(|| "driver configuration did not attest exact changes".to_owned())?;
        for change in changes {
            if !self
                .configuration_changes
                .iter()
                .any(|(key, value)| change == (key, value))
            {
                return Err(format!(
                    "driver configuration change '{}' is outside the capability manifest",
                    change.0
                ));
            }
        }
        Ok(())
    }

    fn authorize_desktop_window(&self, resource: &Value) -> Result<(), String> {
        let missing = |field: &str| format!("window resource did not attest a {field}");
        let window = window_of(resource, missing)?;
        if self.desktop_windows.contains(&window)
            || self.existing_profiles.contains(&window)
            || self.covers_application(resource)
        {
            Ok(())
        } else {
            let (pid, window_id) = window;
            Err(format!(
                "desktop pid {pid} window {window_id} is outside the capability manifest"
            ))
        }
    }

    fn authorize_desktop_application(&self, resource: &Value) -> Result<(), String> {
        let pid = resource["pid"]
            .as_i64()
            .ok_or_else(|| "application resource did not attest a pid".to_owned())?;
        if self.desktop_applications.contains(&pid)
            || self
                .existing_profiles
                .iter()
                .any(|(profile_pid, _)| *profile_pid == pid)
            || self.covers_application(resource)
        {
            Ok(())
        } else {
            Err(format!(
                "desktop application pid {pid} is outside the capability manifest"
            ))
        }
    }

    fn covers_application(&self, resource: &Value) -> bool {
        // The process path the platform adapter read from the OS for this
        // exact pid. It is the only identity an `executable` grant accepts.
        // `bundle_id` and `launch_path` come from `list_apps`, which on Windows
        // and Linux pairs a running process with an installed app by file name
        // only, and `launch_path` is a launcher command line, not the running
        // image. When the OS image path cannot be read, an executable grant
        // fails closed; `launch_path` is honoured only by `launch_app`, before
        // any process exists.
        let attested_executable = text(resource, "/fingerprint/executable");
        let bundle_id = text(resource, "/bundle_id");
        self.applications
            .iter()
            .any(|application| match &application.identity {
                ProgramIdentity::Bundle(granted) => {
                    bundle_grant_matches(granted, bundle_id, attested_executable)
                }
                ProgramIdentity::Executable(granted) => {
                    Some(granted.as_str()) == attested_executable
                }
            })
    }

    /// Apply `resources.files.deny` before any allow grant. Every canonical
    /// path a file adapter attests (any `canonical_*` field, string or list)
    /// is checked, so a new path-carrying resource kind cannot skip the fence.
    /// A directory the tool then reads or writes inside (`*_directory`,
    /// `*_root`), and any link target found in it, is also refused when a
    /// denied path lies within it, because the files it touches there are not
    /// attested one by one.
    fn refuse_denied_paths(&self, resource: &Value) -> Result<(), String> {
        let Some(fields) = resource.as_object().filter(|_| self.has_denied_paths()) else {
            return Ok(());
        };
        for (key, value) in fields {
            if !key.starts_with("canonical_") {
                continue;
            }
            let covers_contents = key.ends_with("_directory")
                || key.ends_with("_root")
                || key == "canonical_link_targets";
            let paths = value
                .as_array()
                .map_or(std::slice::from_ref(value), Vec::as_slice);
            for path in paths {
                let Some(path) = path.as_str() else {
                    return Err(format!(
                        "file resource attested a non-string {key} under files.deny"
                    ));
                };
                let mut denied = self.denied_roots.iter();
                if denied.any(|root| path_within(Path::new(path), root)) {
                    return Err(format!(
                        "the path '{path}' is denied by the capability manifest files.deny"
                    ));
                }
                let mut denied = self.denied_roots.iter().filter(|_| covers_contents);
                if let Some(root) = denied.find(|root| path_within(root, Path::new(path))) {
                    return Err(format!(
                        "the directory '{path}' contains '{}', which the capability manifest files.deny denies",
                        root.display()
                    ));
                }
            }
        }
        Ok(())
    }

    /// Match a clipboard operation against `resources.clipboard`. Reading
    /// text also reports the clipboard's types, so `text` covers a
    /// types-only read.
    fn authorize_clipboard(&self, resource: &Value) -> Result<(), String> {
        let operation = text(resource, "/operation")
            .ok_or_else(|| "clipboard did not attest an operation".to_owned())?;
        let content_kind = text(resource, "/content_kind")
            .ok_or_else(|| "clipboard did not attest a content kind".to_owned())?;
        let declared = |kind: &str| self.clipboard_content_kinds.contains(kind);
        let allowed = match (operation, content_kind) {
            ("read", "types") => declared("types") || declared("text"),
            ("read", "text_and_types") => declared("text"),
            ("write", "text" | "image" | "file_url") => declared(content_kind),
            _ => false,
        };
        if allowed {
            Ok(())
        } else {
            Err(format!(
                "clipboard {operation} of {content_kind} is outside the capability manifest"
            ))
        }
    }

    fn authorize_file_resource(&self, kind: &str, resource: &Value) -> Result<(), String> {
        let (key, granted) = match kind {
            "screenshot_output" => ("canonical_output_path", &self.writable),
            "recording_output" | "recording_finalize" => {
                ("canonical_output_directory", &self.writable)
            }
            "clipboard_local_file" => ("canonical_source_path", &self.readable),
            _ => {
                return Err(format!(
                    "file resource kind '{kind}' is outside the capability manifest"
                ))
            }
        };
        let path = resource[key]
            .as_str()
            .ok_or_else(|| format!("file resource did not attest {key}"))?;
        if granted.allows(path) {
            Ok(())
        } else {
            Err("the exact path is outside the capability manifest".to_owned())
        }
    }

    pub fn is_expired(&self) -> bool {
        self.expires_unix_ms
            .is_some_and(|expires_unix_ms| expires_unix_ms < now_unix_ms())
    }

    pub fn validate_for_mode(
        &self,
        mode: crate::authorization::PermissionMode,
    ) -> Result<(), String> {
        if mode == crate::authorization::PermissionMode::Bounded
            && (self.expires_unix_ms.is_none() || self.idle_timeout.is_none())
        {
            return Err(
                "bounded mode requires capability manifest expires_after and idle_timeout"
                    .to_owned(),
            );
        }
        if self.is_expired() {
            return Err("capability manifest expired".to_owned());
        }
        Ok(())
    }
}

fn text<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer)?.as_str()
}

/// The exact window `value` names, or what `missing` says about the field it
/// lacks.
fn window_of(value: &Value, missing: impl Fn(&str) -> String) -> Result<(i64, u64), String> {
    let pid = value["pid"].as_i64().ok_or_else(|| missing("pid"))?;
    let window_id = value["window_id"]
        .as_u64()
        .ok_or_else(|| missing("window_id"))?;
    Ok((pid, window_id))
}

pub fn configured_capability_manifest() -> Result<Option<&'static SessionManifest>, String> {
    match &compiled_policy().manifest {
        Ok(manifest) => Ok(manifest.as_deref()),
        Err(error) => Err(error.clone()),
    }
}

pub(crate) fn load_configured_manifest() -> Result<Option<SessionManifest>, String> {
    std::env::var_os(CAPABILITY_MANIFEST_FILE_ENV)
        .map(|path| load_manifest(Path::new(&path)))
        .transpose()
}

/// Load and validate an immutable capability manifest for a trusted
/// runtime/session constructor.
pub fn load_manifest(path: &Path) -> Result<SessionManifest, String> {
    let bytes = std::fs::read(path).map_err(|error| {
        format!(
            "failed to read capability manifest {}: {error}",
            path.display()
        )
    })?;
    if bytes.is_empty() {
        return Err(format!("capability manifest {} is empty", path.display()));
    }
    #[cfg(feature = "yaml")]
    return yaml::parse(path, &bytes);
    #[cfg(not(feature = "yaml"))]
    Err("capability manifest support requires the yaml feature".to_owned())
}

/// The manifest file format, versions 1 to 3.
#[cfg(feature = "yaml")]
mod yaml {
    use std::path::Component;

    use serde::Deserialize;
    use sha2::{Digest, Sha256};

    use super::*;

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RawManifest {
        version: u32,
        mode: Option<String>,
        expires_after: Option<String>,
        idle_timeout: Option<String>,
        #[serde(default)]
        resources: RawResources,
        #[serde(default)]
        allow: RawToolSet,
        #[serde(default)]
        deny: RawToolSet,
        ask: Option<RawToolSet>,
    }

    #[derive(Default, Deserialize)]
    #[serde(default, deny_unknown_fields)]
    struct RawToolSet {
        tools: Vec<String>,
    }

    #[derive(Default, Deserialize)]
    #[serde(default, deny_unknown_fields)]
    struct RawResources {
        apps: Vec<RawApplication>,
        browser: RawBrowser,
        desktop: RawDesktop,
        files: RawFiles,
        processes: RawProcesses,
        driver_configuration: RawDriverConfiguration,
        clipboard: RawClipboard,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RawApplication {
        bundle_id: Option<String>,
        executable: Option<String>,
        #[serde(default)]
        launch: bool,
        windows: Option<String>,
        terminate: Option<String>,
    }

    #[derive(Default, Deserialize)]
    #[serde(default, deny_unknown_fields)]
    struct RawBrowser {
        existing_profiles: Vec<RawWindow>,
        profiles: Vec<RawBrowserProfile>,
        origins: Vec<String>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RawBrowserProfile {
        kind: String,
    }

    #[derive(Default, Deserialize)]
    #[serde(default, deny_unknown_fields)]
    struct RawDesktop {
        applications: Vec<i64>,
        windows: Vec<RawWindow>,
        display: bool,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RawWindow {
        pid: i64,
        window_id: u64,
    }

    #[derive(Default, Deserialize)]
    #[serde(default, deny_unknown_fields)]
    struct RawFiles {
        read: Vec<RawPath>,
        write: Vec<RawPath>,
        deny: Vec<String>,
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum RawPath {
        Exact(String),
        Directory {
            dir: String,
            #[serde(default)]
            recursive: bool,
        },
    }

    #[derive(Default, Deserialize)]
    #[serde(default, deny_unknown_fields)]
    struct RawProcesses {
        terminate: Vec<i64>,
    }

    #[derive(Default, Deserialize)]
    #[serde(default, deny_unknown_fields)]
    struct RawDriverConfiguration {
        changes: Vec<RawConfigurationChange>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RawConfigurationChange {
        key: String,
        value: Value,
    }

    #[derive(Default, Deserialize)]
    #[serde(default, deny_unknown_fields)]
    struct RawClipboard {
        system_clipboard: Option<RawSystemClipboard>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RawSystemClipboard {
        content_kind: Vec<String>,
    }

    /// Tools that reach the browser without its origin checks.
    const ORIGIN_BYPASS_TOOLS: &[&str] = &[
        "click",
        "drag",
        "scroll",
        "type_text",
        "press_key",
        "set_value",
        "run_steps",
        "run_script",
        "parallel_mouse_drag",
        "get_window_state",
        "verify_state",
        "get_desktop_state",
    ];

    pub(super) fn parse(path: &Path, bytes: &[u8]) -> Result<SessionManifest, String> {
        let raw: RawManifest = serde_yaml_ng::from_slice(bytes).map_err(|error| {
            format!(
                "failed to parse capability manifest {}: {error}",
                path.display()
            )
        })?;
        let version = raw.version;
        if !matches!(version, 1..=3) {
            return Err(format!(
                "unsupported capability manifest version {version}; expected 1, 2, or 3"
            ));
        }
        if version < 3 {
            if raw.mode.as_deref() != Some("bounded") {
                return Err("legacy capability manifest mode must be bounded".to_owned());
            }
            if raw.expires_after.is_none() || raw.idle_timeout.is_none() {
                return Err(
                    "legacy capability manifests require expires_after and idle_timeout".to_owned(),
                );
            }
        } else if raw.mode.is_some() {
            return Err("capability manifest version 3 must not declare mode".to_owned());
        }
        let (expires_after, idle_timeout) = lifetimes(&raw)?;
        let tools = tool_lists(version, raw.allow, raw.deny, raw.ask)?;
        let resources = raw.resources;

        let existing_profiles = windows(
            "browser existing_profiles",
            resources.browser.existing_profiles,
        )?;
        if version == 1 && !resources.browser.profiles.is_empty() {
            return Err(
                "browser profiles require capability manifest version 2 or later".to_owned(),
            );
        }
        let mut existing_profile_kind = false;
        let mut isolated_modes = HashSet::new();
        for profile in resources.browser.profiles {
            match profile.kind.trim() {
                "isolated" => isolated_modes.extend(["isolated_new", "isolated_named"]),
                "isolated_new" => {
                    isolated_modes.insert("isolated_new");
                }
                "isolated_named" => {
                    isolated_modes.insert("isolated_named");
                }
                "existing_profile" => existing_profile_kind = true,
                other => {
                    return Err(format!(
                        "unsupported browser profile kind '{other}'; expected isolated, isolated_new, isolated_named, or existing_profile"
                    ))
                }
            }
        }
        let browser_origins = origins(resources.browser.origins)?;
        let desktop_applications = pids("desktop applications", resources.desktop.applications)?;
        if version == 1 && !resources.apps.is_empty() {
            return Err(
                "application identity resources require capability manifest version 2 or later"
                    .to_owned(),
            );
        }
        let applications = applications(resources.apps)?;
        let desktop_windows = windows("desktop windows", resources.desktop.windows)?;
        let readable = path_grants("files.read", resources.files.read, version)?;
        let writable = path_grants("files.write", resources.files.write, version)?;
        let denied_paths = resources
            .files
            .deny
            .iter()
            .map(|path| manifest_path("files.deny", path));
        let denied_roots = unique(denied_paths, |path| {
            format!("files.deny repeats path '{path}'")
        })?
        .into_iter()
        .map(PathBuf::from)
        .collect();
        let clipboard_content_kinds = clipboard_kinds(resources.clipboard)?;
        let terminable_pids = pids("processes.terminate", resources.processes.terminate)?;
        let configuration_changes = configuration_changes(resources.driver_configuration)?;
        if !browser_origins.is_empty() {
            if let Some(tool) = ORIGIN_BYPASS_TOOLS
                .iter()
                .find(|tool| tools.allow.contains(**tool))
            {
                return Err(format!(
                    "origin-scoped capability manifests cannot allow '{tool}' because it bypasses the browser origin checks"
                ));
            }
        }

        let digest_domain = if version == 3 {
            "cua-driver-capability-manifest"
        } else {
            "cua-driver-session-policy"
        };
        let digest = Sha256::new()
            .chain_update(format!("{digest_domain}-v{version}\0"))
            .chain_update(bytes);
        Ok(SessionManifest {
            version,
            sha256: format!("{:x}", digest.finalize()),
            expires_unix_ms: expires_after.map(|duration| now_unix_ms() + duration.as_millis()),
            idle_timeout,
            tools,
            existing_profiles,
            existing_profile_kind,
            isolated_modes,
            browser_origins,
            applications,
            desktop_applications,
            desktop_windows,
            desktop_display: resources.desktop.display,
            readable,
            writable,
            denied_roots,
            clipboard_content_kinds,
            terminable_pids,
            configuration_changes,
        })
    }

    /// `expires_after` and `idle_timeout`, when declared.
    fn lifetimes(raw: &RawManifest) -> Result<(Option<Duration>, Option<Duration>), String> {
        let declared = |value: &Option<String>| value.as_deref().map(parse_duration).transpose();
        let expires_after = declared(&raw.expires_after)?;
        let idle_timeout = declared(&raw.idle_timeout)?;
        if expires_after
            .is_some_and(|expires| expires.is_zero() || expires > Duration::from_secs(24 * 60 * 60))
        {
            return Err("expires_after must be greater than zero and no more than 24h".to_owned());
        }
        if idle_timeout.is_some_and(|idle| {
            idle.is_zero() || expires_after.is_some_and(|expires| idle > expires)
        }) {
            return Err("idle_timeout must be greater than zero and no more than expires_after when both are declared".to_owned());
        }
        Ok((expires_after, idle_timeout))
    }

    /// The reviewed tools the manifest names. Before version 3 a tool could be
    /// listed under `ask`, which denies it.
    fn tool_lists(
        version: u32,
        allow: RawToolSet,
        deny: RawToolSet,
        ask: Option<RawToolSet>,
    ) -> Result<ToolLists, String> {
        let allow = reviewed_tools("allow", allow)?;
        let mut deny = reviewed_tools("deny", deny)?;
        if version == 3 && ask.is_some() {
            return Err("capability manifest version 3 does not support ask.tools".to_owned());
        }
        let ask = reviewed_tools("ask", ask.unwrap_or_default())?;
        let disjoint = |one: &HashSet<String>, other: &HashSet<String>| {
            one.intersection(other).next().map_or(Ok(()), |tool| {
                Err(format!(
                    "capability manifest tool '{tool}' appears in more than one decision set"
                ))
            })
        };
        disjoint(&ask, &deny)?;
        deny.extend(ask);
        if allow.is_empty() {
            return Err("capability manifest allow.tools must not be empty".to_owned());
        }
        disjoint(&allow, &deny)?;
        Ok(ToolLists { allow, deny })
    }

    fn reviewed_tools(section: &str, listed: RawToolSet) -> Result<HashSet<String>, String> {
        let reviewed = listed.tools.into_iter().map(|tool| {
            let name = tool.trim();
            if name.is_empty()
                || crate::authorization::advertised_risk_for(name)
                    == crate::authorization::RiskClass::Unclassified
            {
                return Err(format!(
                    "capability manifest {section}.tools contains unknown or unreviewed tool '{tool}'"
                ));
            }
            Ok(name.to_owned())
        });
        unique(reviewed, |tool| {
            format!("capability manifest {section}.tools repeats '{tool}'")
        })
    }

    /// Collect `items` up to the first error, or the first repeat.
    fn unique<T: Eq + std::hash::Hash>(
        items: impl Iterator<Item = Result<T, String>>,
        repeated: impl Fn(&T) -> String,
    ) -> Result<HashSet<T>, String> {
        let mut seen = HashSet::new();
        for item in items {
            let item = item?;
            if seen.contains(&item) {
                return Err(repeated(&item));
            }
            seen.insert(item);
        }
        Ok(seen)
    }

    fn pids(section: &str, listed: Vec<i64>) -> Result<HashSet<i64>, String> {
        let positive = listed.into_iter().map(|pid| {
            (pid > 0)
                .then_some(pid)
                .ok_or_else(|| format!("{section} entries must be positive pids"))
        });
        unique(positive, |pid| format!("{section} repeats pid {pid}"))
    }

    fn windows(section: &str, listed: Vec<RawWindow>) -> Result<HashSet<(i64, u64)>, String> {
        let positive = listed.into_iter().map(|RawWindow { pid, window_id }| {
            (pid > 0 && window_id > 0)
                .then_some((pid, window_id))
                .ok_or_else(|| format!("{section} entries require positive pid and window_id"))
        });
        unique(positive, |(pid, window_id)| {
            format!("{section} repeats pid {pid} window {window_id}")
        })
    }

    fn origins(listed: Vec<String>) -> Result<HashSet<String>, String> {
        let canonical = listed.into_iter().map(|raw| {
            let origin = canonical_origin(&raw)?;
            if origin != raw.trim().trim_end_matches('/') {
                return Err(format!(
                    "browser origin '{raw}' must be an exact canonical origin without a path"
                ));
            }
            Ok(origin)
        });
        unique(canonical, |origin| {
            format!("browser origins repeats '{origin}'")
        })
    }

    fn clipboard_kinds(raw: RawClipboard) -> Result<HashSet<String>, String> {
        let Some(declared) = raw.system_clipboard else {
            return Ok(HashSet::new());
        };
        if declared.content_kind.is_empty() {
            return Err("clipboard system_clipboard content_kind must not be empty".to_owned());
        }
        let known = declared.content_kind.iter().map(|kind| match kind.trim() {
            kind @ ("types" | "text" | "image" | "file_url") => Ok(kind.to_owned()),
            kind => Err(format!(
                "unsupported clipboard content_kind '{kind}'; expected types, text, image, or file_url"
            )),
        });
        unique(known, |kind| {
            format!("clipboard content_kind repeats '{kind}'")
        })
    }

    fn configuration_changes(raw: RawDriverConfiguration) -> Result<Vec<(String, Value)>, String> {
        let mut changes = Vec::new();
        for change in raw.changes {
            let key = change.key.trim();
            if key.is_empty() {
                return Err(
                    "driver_configuration changes require a non-empty config key".to_owned(),
                );
            }
            let change = (key.to_owned(), change.value);
            if changes.contains(&change) {
                return Err(format!(
                    "driver_configuration changes repeats exact change '{}'",
                    change.0
                ));
            }
            changes.push(change);
        }
        Ok(changes)
    }

    fn applications(listed: Vec<RawApplication>) -> Result<Vec<ApplicationGrant>, String> {
        let mut granted = Vec::<ApplicationGrant>::new();
        for raw in listed {
            let declared = |value: Option<String>| {
                value
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
            };
            let identity = match (declared(raw.bundle_id), declared(raw.executable)) {
                (Some(bundle_id), None) => ProgramIdentity::Bundle(bundle_id),
                (None, Some(path)) if !Path::new(&path).is_absolute() => {
                    return Err(
                        "application executable identities must be canonical absolute paths"
                            .to_owned(),
                    )
                }
                (None, Some(path)) => {
                    ProgramIdentity::Executable(canonical_manifest_path(Path::new(&path))?)
                }
                _ => return Err(
                    "each application resource must declare exactly one of bundle_id or executable"
                        .to_owned(),
                ),
            };
            if let Some(other) = raw.windows.filter(|scope| scope != "all") {
                return Err(format!(
                    "unsupported application windows scope '{other}'; expected all"
                ));
            }
            let terminate = match raw.terminate.as_deref() {
                None | Some("deny") => TerminationGrant::Deny,
                Some("driver_launched") => TerminationGrant::DriverLaunched,
                Some("any") => TerminationGrant::Any,
                Some(other) => {
                    return Err(format!(
                        "unsupported application terminate scope '{other}'; expected deny, driver_launched, or any"
                    ))
                }
            };
            if granted.iter().any(|grant| grant.identity == identity) {
                return Err("application resources repeat an identity".to_owned());
            }
            granted.push(ApplicationGrant {
                identity,
                launch: raw.launch,
                terminate,
            });
        }
        Ok(granted)
    }

    fn path_grants(
        section: &str,
        listed: Vec<RawPath>,
        version: u32,
    ) -> Result<PathGrants, String> {
        let mut granted = PathGrants::default();
        for resource in listed {
            let (dir, recursive) = match resource {
                RawPath::Exact(path) => {
                    granted.exact.insert(manifest_path(section, &path)?);
                    continue;
                }
                RawPath::Directory { dir, recursive } => (dir, recursive),
            };
            if version < 2 {
                return Err(format!(
                    "{section} directory roots require capability manifest version 2 or later"
                ));
            }
            let canonical = manifest_path(section, &dir)?;
            let root = PathBuf::from(&canonical);
            if root.exists() && !root.is_dir() {
                return Err(format!("{section} directory root must name a directory"));
            }
            let root = (root, recursive);
            if granted.roots.contains(&root) {
                return Err(format!("{section} repeats directory root '{canonical}'"));
            }
            granted.roots.push(root);
        }
        Ok(granted)
    }

    /// The canonical form of one path a manifest names.
    pub(super) fn manifest_path(section: &str, raw: &str) -> Result<String, String> {
        let trimmed = raw.trim();
        let path = Path::new(trimmed);
        let refused = |why: &str| Err(format!("{section} path '{raw}' {why}"));
        if !path.is_absolute()
            || path
                .components()
                .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
        {
            return refused("must be absolute and contain no '..' components");
        }
        if path.parent().is_none() {
            return refused("must not name a filesystem root");
        }
        if trimmed.ends_with(['/', '\\']) {
            return refused("must not end with a directory separator");
        }
        if path.to_string_lossy() != trimmed {
            return refused("must use its normalized spelling");
        }
        canonical_manifest_path(path)
            .or_else(|error| refused(&format!("could not be resolved safely: {error}")))
    }

    pub(super) fn canonical_manifest_path(path: &Path) -> Result<String, String> {
        if path.exists() {
            return std::fs::canonicalize(path)
                .map(|path| path.to_string_lossy().into_owned())
                .map_err(|error| error.to_string());
        }

        let mut existing = path;
        let mut suffix = Vec::new();
        while !existing.exists() {
            match std::fs::symlink_metadata(existing) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err("path contains a broken symbolic link".to_owned())
                }
                Ok(_) => return Err("path contains an unavailable filesystem entry".to_owned()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => {
                    return Err("an ancestor of the path is not a directory".to_owned())
                }
                Err(error) => return Err(error.to_string()),
            }
            let name = existing
                .file_name()
                .ok_or_else(|| "path has no existing ancestor".to_owned())?;
            suffix.push(name.to_os_string());
            existing = existing
                .parent()
                .ok_or_else(|| "path has no existing ancestor".to_owned())?;
        }
        // Follow a symlinked deepest ancestor (macOS `/tmp` -> `/private/tmp`);
        // `canonicalize` below records its resolved target.
        let metadata = std::fs::metadata(existing).map_err(|error| error.to_string())?;
        if !metadata.is_dir() {
            return Err("deepest existing ancestor is not a directory".to_owned());
        }
        let mut canonical = std::fs::canonicalize(existing).map_err(|error| error.to_string())?;
        for component in suffix.into_iter().rev() {
            let component_path = PathBuf::from(&component);
            if !matches!(
                component_path.components().next(),
                Some(Component::Normal(_))
            ) || component_path.components().count() != 1
            {
                return Err("path contains an unsafe component".to_owned());
            }
            canonical.push(component);
        }
        Ok(canonical.to_string_lossy().into_owned())
    }

    pub(super) fn parse_duration(raw: &str) -> Result<Duration, String> {
        let value = raw.trim();
        if value.len() < 2 {
            return Err(format!(
                "invalid duration '{raw}'; use forms such as 30m or 8h"
            ));
        }
        let (number, unit) = value.split_at(value.len() - 1);
        let number = number
            .parse::<u64>()
            .map_err(|_| format!("invalid duration '{raw}'; use forms such as 30m or 8h"))?;
        let seconds = match unit {
            "s" => number,
            "m" => number.saturating_mul(60),
            "h" => number.saturating_mul(60 * 60),
            _ => {
                return Err(format!(
                    "invalid duration unit in '{raw}'; expected s, m, or h"
                ))
            }
        };
        Ok(Duration::from_secs(seconds))
    }
}

/// Whether a `bundle_id` grant names a Windows program by file path (for
/// example `C:\Program Files\App\app.exe`) rather than by package or bundle
/// identity (`Vendor.App_8wekyb3d8bbwe`, `com.example.Editor`).
///
/// Purely textual, so it behaves the same on every host OS and can be
/// unit-tested anywhere. Drive-letter (`C:\`, `C:/`), UNC (`\\server\share`)
/// and verbatim (`\\?\C:\`) forms count as paths.
fn is_windows_path_identity(value: &str) -> bool {
    let value = value.trim();
    let mut chars = value.chars();
    let drive_path = matches!(
        (chars.next(), chars.next(), chars.next()),
        (Some(letter), Some(':'), Some('\\' | '/')) if letter.is_ascii_alphabetic()
    );
    drive_path || value.starts_with("\\\\")
}

/// Normalize a Windows executable path for comparison: strip the `\\?\` and
/// `\\?\UNC\` verbatim prefixes, treat `/` as `\`, collapse repeated
/// separators and fold case (the file system is case-insensitive).
///
/// Returns `None`, so callers fail closed, for anything that is not an absolute
/// drive or UNC path with at least one component below the root, or that
/// contains a `.` or `..` component. The path read from a live process never
/// has those, and resolving them lexically could point somewhere else once
/// links are followed.
fn normalize_windows_executable_path(path: &str) -> Option<String> {
    let path = path.trim().replace('/', "\\");
    let (unc, rest) = if let Some(rest) = path.strip_prefix("\\\\?\\UNC\\") {
        (true, rest)
    } else if let Some(rest) = path.strip_prefix("\\\\?\\") {
        (false, rest)
    } else if let Some(rest) = path.strip_prefix("\\\\") {
        if rest.starts_with(['?', '.']) {
            // `\\.\` device paths and malformed verbatim prefixes.
            return None;
        }
        (true, rest)
    } else {
        (false, path.as_str())
    };
    let mut components = rest.split('\\').filter(|component| !component.is_empty());
    let root = components.next()?;
    let root = if unc {
        let share = components.next()?;
        format!("\\\\{}\\{}", root.to_lowercase(), share.to_lowercase())
    } else {
        let mut letters = root.chars();
        match (letters.next(), letters.next(), letters.next()) {
            (Some(letter), Some(':'), None) if letter.is_ascii_alphabetic() => root.to_lowercase(),
            _ => return None,
        }
    };
    let mut normalized = root;
    let mut below_root = 0usize;
    for component in components {
        if component == "." || component == ".." {
            return None;
        }
        normalized.push('\\');
        normalized.push_str(&component.to_lowercase());
        below_root += 1;
    }
    (below_root > 0).then_some(normalized)
}

/// Whether a grant that names a Windows program by path names the program at
/// `actual`. Fails closed for a path that does not normalize.
fn same_windows_program(granted: &str, actual: &str) -> bool {
    is_windows_path_identity(granted)
        && normalize_windows_executable_path(granted)
            .is_some_and(|granted| normalize_windows_executable_path(actual) == Some(granted))
}

/// Decide whether an application `bundle_id` grant covers a running process.
///
/// `claimed_bundle_id` is what `list_apps` reported for the pid.
/// `attested_executable` is the full image path read from the OS for that
/// exact pid.
///
/// - Package or bundle identities (macOS bundle ids, Windows package family
///   names and AUMIDs) are compared with the claimed identity, as before.
/// - A grant that is a Windows file path is compared with the attested
///   executable path only. The claimed identity is ignored because Windows
///   `list_apps` pairs a running unpackaged process with an installed app by
///   file name, so any program named like the granted one would otherwise
///   inherit the grant. A missing or unusable path never matches. A packaged
///   process is paired by the package identity Windows reports for it, so its
///   claimed package family name is trustworthy.
fn bundle_grant_matches(
    granted_bundle_id: &str,
    claimed_bundle_id: Option<&str>,
    attested_executable: Option<&str>,
) -> bool {
    if is_windows_path_identity(granted_bundle_id) {
        return attested_executable
            .is_some_and(|actual| same_windows_program(granted_bundle_id, actual));
    }
    claimed_bundle_id == Some(granted_bundle_id)
}

/// Whether `candidate` is `root` or inside it, by path component. Windows
/// and default macOS volumes fold case, and a path that does not exist yet
/// keeps the spelling it was given, so the comparison folds case there: a
/// deny prefix must not miss a differently cased spelling of the same tree.
/// On a case-sensitive macOS volume this can only deny more, never less.
fn path_within(candidate: &Path, root: &Path) -> bool {
    if cfg!(any(windows, target_os = "macos")) {
        let lower = |path: &Path| PathBuf::from(path.to_string_lossy().to_lowercase());
        lower(candidate).starts_with(lower(root))
    } else {
        candidate.starts_with(root)
    }
}

fn canonical_origin(raw: &str) -> Result<String, String> {
    let value = raw.trim();
    if value == "about:blank" {
        return Ok(value.to_owned());
    }
    let parsed =
        url::Url::parse(value).map_err(|_| format!("invalid browser URL or origin '{raw}'"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "browser URL or origin '{raw}' must use http or https"
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| format!("browser URL or origin '{raw}' has no host"))?;
    let mut origin = format!("{}://{}", parsed.scheme(), host);
    if let Some(port) = parsed.port() {
        origin.push(':');
        origin.push_str(&port.to_string());
    }
    Ok(origin)
}

pub(crate) fn now_unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "yaml")]
    use super::yaml::{canonical_manifest_path, manifest_path, parse_duration};
    use super::*;

    #[cfg(feature = "yaml")]
    fn manifest(source: &str) -> Result<SessionManifest, String> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manifest.yaml");
        std::fs::write(&path, source).unwrap();
        load_manifest(&path)
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn legacy_ask_is_deny_and_undeclared_tools_fail_closed() {
        let loaded = manifest(
            r#"
version: 1
mode: bounded
expires_after: 8h
idle_timeout: 30m
resources: {}
allow:
  tools: [start_session, get_browser_state]
deny:
  tools: [kill_app]
ask:
  tools: [start_recording]
"#,
        )
        .unwrap();
        assert_eq!(loaded.decision("start_session"), ManifestDecision::Allow);
        assert_eq!(loaded.decision("kill_app"), ManifestDecision::Deny);
        assert_eq!(loaded.decision("start_recording"), ManifestDecision::Deny);
        assert_eq!(loaded.decision("click"), ManifestDecision::Undeclared);
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn version_three_removes_mode_and_ask_and_allows_optional_lifetimes() {
        let loaded =
            manifest("version: 3\nallow:\n  tools: [get_config]\ndeny:\n  tools: [kill_app]\n")
                .unwrap();
        assert_eq!(loaded.version(), 3);
        assert_eq!(loaded.expires_unix_ms(), None);
        assert_eq!(loaded.idle_timeout(), None);
        assert!(loaded
            .validate_for_mode(crate::authorization::PermissionMode::Standard)
            .is_ok());
        assert!(loaded
            .validate_for_mode(crate::authorization::PermissionMode::Unrestricted)
            .is_ok());
        assert!(loaded
            .validate_for_mode(crate::authorization::PermissionMode::Bounded)
            .is_err());

        assert!(
            manifest("version: 3\nmode: bounded\nallow:\n  tools: [get_config]\n")
                .unwrap_err()
                .contains("must not declare mode")
        );
        assert!(
            manifest("version: 3\nallow:\n  tools: [get_config]\nask:\n  tools: [kill_app]\n")
                .unwrap_err()
                .contains("does not support ask.tools")
        );
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn launch_app_is_scoped_to_application_grants_with_launch() {
        let executable = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        let executable = executable.to_string_lossy().into_owned();
        let loaded = manifest(&format!(
            r#"
version: 3
allow:
  tools: [launch_app]
resources:
  apps:
    - bundle_id: com.apple.TextEdit
      launch: true
    - bundle_id: com.apple.Preview
      launch: false
    - executable: {executable:?}
      launch: true
    - bundle_id: 'C:\Tools\viewer.exe'
      launch: true
"#
        ))
        .unwrap();
        let launch = |args: serde_json::Value| loaded.authorize_call("launch_app", &args);

        // Listed with launch: true.
        launch(serde_json::json!({"bundle_id": "com.apple.TextEdit"})).unwrap();
        launch(serde_json::json!({"name": executable})).unwrap();
        launch(serde_json::json!({"path": executable, "launch_path": executable})).unwrap();
        launch(serde_json::json!({"path": r"c:/TOOLS/Viewer.exe"})).unwrap();

        // Listed, but launch is not granted.
        assert_eq!(
            launch(serde_json::json!({"bundle_id": "com.apple.Preview"})).unwrap_err(),
            "launch_app bundle_id 'com.apple.Preview' is outside the capability manifest"
        );

        // Not listed, including identities that only resemble a grant.
        assert_eq!(
            launch(serde_json::json!({"bundle_id": "com.apple.calculator"})).unwrap_err(),
            "launch_app bundle_id 'com.apple.calculator' is outside the capability manifest"
        );
        assert_eq!(
            launch(serde_json::json!({"name": "Calculator"})).unwrap_err(),
            "launch_app name 'Calculator' is outside the capability manifest"
        );
        assert_eq!(
            launch(serde_json::json!({"aumid": r"C:\Tools\viewer.exe"})).unwrap_err(),
            r"launch_app aumid 'C:\Tools\viewer.exe' is outside the capability manifest"
        );
        assert_eq!(
            launch(serde_json::json!({"launch_path": format!("{executable} --flag")})).unwrap_err(),
            format!(
                "launch_app launch_path '{executable} --flag' is outside the capability manifest"
            )
        );

        // A granted identity does not admit a second, platform-preferred one.
        assert_eq!(
            launch(serde_json::json!({
                "bundle_id": "com.apple.TextEdit",
                "name": "gnome-calculator"
            }))
            .unwrap_err(),
            "launch_app name 'gnome-calculator' is outside the capability manifest"
        );

        // Missing or malformed identities fail closed.
        for args in [
            serde_json::json!({}),
            serde_json::json!({"urls": ["https://example.com"]}),
        ] {
            assert_eq!(
                launch(args).unwrap_err(),
                "bounded launch requires a bundle_id or an absolute application path"
            );
        }
        assert_eq!(
            launch(serde_json::json!({"bundle_id": "  "})).unwrap_err(),
            "bounded launch requires bundle_id to be a string"
        );
        assert_eq!(
            launch(serde_json::json!({"bundle_id": 7})).unwrap_err(),
            "bounded launch requires bundle_id to be a string"
        );
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn version_three_lifetimes_are_enforced_when_declared() {
        let loaded = manifest(
            "version: 3\nexpires_after: 1h\nidle_timeout: 5m\nallow:\n  tools: [get_config]\n",
        )
        .unwrap();
        assert!(loaded.expires_unix_ms().is_some());
        assert_eq!(loaded.idle_timeout(), Some(Duration::from_secs(5 * 60)));
        assert!(loaded
            .validate_for_mode(crate::authorization::PermissionMode::Bounded)
            .is_ok());
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn version_two_supports_prelaunch_identities_profile_kinds_and_directory_roots() {
        let root = tempfile::tempdir().unwrap();
        let input = root.path().join("input");
        let output = root.path().join("output");
        std::fs::create_dir_all(input.join("nested")).unwrap();
        std::fs::create_dir_all(&output).unwrap();
        let executable = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        let input = std::fs::canonicalize(input).unwrap();
        let output = std::fs::canonicalize(output).unwrap();
        let loaded = manifest(&format!(
            r#"
version: 2
mode: bounded
expires_after: 8h
idle_timeout: 30m
resources:
  apps:
    - executable: {executable:?}
      launch: true
      windows: all
      terminate: driver_launched
  browser:
    profiles:
      - kind: isolated
      - kind: existing_profile
  files:
    read:
      - dir: {input:?}
        recursive: true
    write:
      - dir: {output:?}
        recursive: false
allow:
  tools:
    - browser_prepare
    - get_window_state
    - kill_app
    - clipboard_write
    - get_desktop_state
"#,
            executable = executable.to_string_lossy(),
            input = input.to_string_lossy(),
            output = output.to_string_lossy(),
        ))
        .unwrap();

        assert_eq!(loaded.version(), 2);
        loaded
            .authorize_call(
                "browser_prepare",
                &serde_json::json!({
                    "pid": 42,
                    "window_id": 7,
                    "strategy": {"kind": "existing_profile"}
                }),
            )
            .unwrap();
        loaded
            .authorize_protected_resource(
                "private_observation",
                &serde_json::json!({
                    "kind": "window",
                    "pid": 42,
                    "window_id": 7,
                    "fingerprint": {
                        "pid": 42,
                        "start_time": 1,
                        "executable": executable
                    }
                }),
            )
            .unwrap();
        loaded
            .authorize_protected_resource(
                "process_control",
                &serde_json::json!({
                    "kind": "process_instance",
                    "driver_owned": true,
                    "fingerprint": {
                        "pid": 42,
                        "start_time": 1,
                        "executable": executable
                    }
                }),
            )
            .unwrap();
        assert!(loaded
            .authorize_protected_resource(
                "process_control",
                &serde_json::json!({
                    "kind": "process_instance",
                    "driver_owned": false,
                    "fingerprint": {
                        "pid": 42,
                        "start_time": 1,
                        "executable": executable
                    }
                }),
            )
            .is_err());
        loaded
            .authorize_protected_resource(
                "file_transfer_and_output",
                &serde_json::json!({
                    "kind": "clipboard_local_file",
                    "canonical_source_path": input.join("nested").join("fixture.txt")
                }),
            )
            .unwrap();
        loaded
            .authorize_protected_resource(
                "file_transfer_and_output",
                &serde_json::json!({
                    "kind": "screenshot_output",
                    "canonical_output_path": output.join("capture.png")
                }),
            )
            .unwrap();
        assert!(loaded
            .authorize_protected_resource(
                "file_transfer_and_output",
                &serde_json::json!({
                    "kind": "screenshot_output",
                    "canonical_output_path": output.join("nested").join("capture.png")
                }),
            )
            .is_err());
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn browser_resources_bind_existing_profile_and_origins() {
        let manifest = manifest(
            r#"
version: 1
mode: bounded
expires_after: 8h
idle_timeout: 30m
resources:
  browser:
    existing_profiles:
      - pid: 42
        window_id: 7
    origins:
      - https://app.example.com
allow:
  tools: [browser_prepare, browser_cdp]
"#,
        )
        .unwrap();

        manifest
            .authorize_call(
                "browser_prepare",
                &serde_json::json!({
                    "pid": 42,
                    "window_id": 7,
                    "strategy": {"kind": "existing_profile"}
                }),
            )
            .unwrap();
        assert!(manifest
            .authorize_call(
                "browser_prepare",
                &serde_json::json!({
                    "pid": 42,
                    "window_id": 8,
                    "strategy": {"kind": "existing_profile"}
                }),
            )
            .is_err());
        let navigate = |url: serde_json::Value| {
            manifest.authorize_call(
                "browser_cdp",
                &serde_json::json!({"method":"Page.navigate", "params":{"url":url}}),
            )
        };
        navigate(serde_json::json!("https://app.example.com/work?q=1")).unwrap();
        for invalid in [
            serde_json::json!("https://other.example.com/"),
            serde_json::json!("file:///tmp"),
            serde_json::Value::Null,
        ] {
            assert!(navigate(invalid).is_err());
        }
        assert!(manifest
            .authorize_call(
                "browser_cdp",
                &serde_json::json!({"method":"Runtime.evaluate"})
            )
            .is_err());
        // Even an exact pinned view.js payload is rejected on the public path.
        let view_call = serde_json::json!({
            "method": "Runtime.evaluate",
            "params": crate::browser::view_params(Some("Save")),
            "_internal_browser_view": true,
        });
        assert!(manifest.authorize_call("browser_cdp", &view_call).is_err());
        // Only the trusted internal view path admits the pinned read-only script.
        manifest
            .authorize_call_with_internal_view("browser_cdp", &view_call, true)
            .unwrap();
        // Even with the trusted flag, arbitrary JS and other methods stay blocked.
        for blocked in [
            serde_json::json!({
                "method": "Runtime.evaluate",
                "params": {"expression": "document.cookie", "returnByValue": true}
            }),
            serde_json::json!({
                "method": "Runtime.callFunctionOn",
                "params": {"functionDeclaration": "() => 1"}
            }),
            serde_json::json!({
                "method": "Page.navigateToHistoryEntry",
                "params": {"entryId": 1}
            }),
        ] {
            assert!(
                manifest
                    .authorize_call_with_internal_view("browser_cdp", &blocked, true)
                    .is_err(),
                "{blocked}"
            );
        }
        manifest
            .authorize_browser_url("https://app.example.com/work?q=1")
            .unwrap();
        manifest
            .authorize_protected_resource(
                "private_observation",
                &serde_json::json!({"kind": "window", "pid": 42, "window_id": 7}),
            )
            .unwrap();
        manifest
            .authorize_protected_resource(
                "desktop_input",
                &serde_json::json!({"kind": "application_input", "pid": 42}),
            )
            .unwrap();
        assert!(manifest
            .authorize_browser_url("https://evil.example/redirect")
            .is_err());
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn about_blank_uses_one_manifest_and_protected_resource_spelling() {
        let manifest = manifest(
            r#"
version: 1
mode: bounded
expires_after: 8h
idle_timeout: 30m
resources:
  browser:
    origins: [about:blank]
allow:
  tools: [browser_cdp]
"#,
        )
        .unwrap();

        manifest.authorize_browser_url("about:blank").unwrap();
        manifest
            .authorize_protected_resource(
                "browser_bound_input",
                &serde_json::json!({
                    "kind": "authenticated_browser_tab",
                    "live_origin": "about:blank"
                }),
            )
            .unwrap();
    }

    #[cfg(all(unix, feature = "yaml"))]
    #[test]
    fn manifest_paths_resolve_a_symlinked_deepest_ancestor() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("private-tmp");
        std::fs::create_dir(&target).unwrap();
        let link = root.path().join("tmp");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(
            canonical_manifest_path(&link.join("out.png")).unwrap(),
            std::fs::canonicalize(&target)
                .unwrap()
                .join("out.png")
                .to_string_lossy()
        );
        let file = root.path().join("file");
        std::fs::write(&file, b"").unwrap();
        let file_link = root.path().join("file-link");
        std::os::unix::fs::symlink(&file, &file_link).unwrap();
        assert_eq!(
            canonical_manifest_path(&file_link.join("out.png")).unwrap_err(),
            "an ancestor of the path is not a directory"
        );
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn protected_resources_are_exactly_bounded_by_the_manifest() {
        let root = tempfile::tempdir().unwrap();
        let input = root.path().join("cua-input.txt");
        let output = root.path().join("cua-output.png");
        let outside = root.path().join("other.png");
        let input_yaml = serde_json::to_string(&input.to_string_lossy()).unwrap();
        let output_yaml = serde_json::to_string(&output.to_string_lossy()).unwrap();
        let canonical_input = canonical_manifest_path(&input).unwrap();
        let canonical_outside = canonical_manifest_path(&outside).unwrap();
        let loaded = manifest(&format!(
            r#"
version: 1
mode: bounded
expires_after: 8h
idle_timeout: 30m
resources:
  browser:
    origins: [https://app.example.com]
  desktop:
    applications: [42]
    windows:
      - pid: 42
        window_id: 7
    display: false
  files:
    read: [{}]
    write: [{}]
  processes:
    terminate: [42]
  driver_configuration:
    changes:
      - key: max_image_dimension
        value: 1200
allow:
  tools:
    - browser_cdp
    - clipboard_write
    - kill_app
    - set_config
"#,
            input_yaml, output_yaml
        ))
        .unwrap();

        loaded
            .authorize_protected_resource(
                "private_observation",
                &serde_json::json!({"kind": "window", "pid": 42, "window_id": 7}),
            )
            .unwrap();
        assert!(loaded
            .authorize_protected_resource(
                "private_observation",
                &serde_json::json!({"kind": "window", "pid": 42, "window_id": 8}),
            )
            .is_err());
        assert!(loaded
            .authorize_protected_resource(
                "private_observation",
                &serde_json::json!({"kind": "display"}),
            )
            .is_err());

        loaded
            .authorize_protected_resource(
                "browser_bound_input",
                &serde_json::json!({
                    "kind": "authenticated_browser_tab",
                    "live_origin": "https://app.example.com"
                }),
            )
            .unwrap();
        assert!(loaded
            .authorize_protected_resource(
                "browser_bound_input",
                &serde_json::json!({
                    "kind": "authenticated_browser_tab",
                    "live_origin": "https://other.example.com"
                }),
            )
            .is_err());

        loaded
            .authorize_protected_resource(
                "file_transfer_and_output",
                &serde_json::json!({
                    "kind": "clipboard_local_file",
                    "canonical_source_path": canonical_input
                }),
            )
            .unwrap();
        assert!(loaded
            .authorize_protected_resource(
                "file_transfer_and_output",
                &serde_json::json!({
                    "kind": "screenshot_output",
                    "canonical_output_path": canonical_outside
                }),
            )
            .is_err());

        loaded
            .authorize_protected_resource(
                "process_control",
                &serde_json::json!({
                    "kind": "process_instance",
                    "fingerprint": {"pid": 42}
                }),
            )
            .unwrap();
        assert!(loaded
            .authorize_protected_resource(
                "process_control",
                &serde_json::json!({
                    "kind": "process_instance",
                    "fingerprint": {"pid": 43}
                }),
            )
            .is_err());

        loaded
            .authorize_protected_resource(
                "driver_configuration",
                &serde_json::json!({
                    "kind": "driver_configuration",
                    "exact_changes": {"max_image_dimension": 1200}
                }),
            )
            .unwrap();
        assert!(loaded
            .authorize_protected_resource(
                "driver_configuration",
                &serde_json::json!({
                    "kind": "driver_configuration",
                    "exact_changes": {"max_image_dimension": 800}
                }),
            )
            .is_err());
    }

    #[test]
    fn deny_prefix_folds_case_where_the_file_system_does() {
        let root = Path::new("/Users/agent/Secrets");
        let not_yet_created = Path::new("/Users/agent/secrets/new.txt");
        assert_eq!(
            path_within(not_yet_created, root),
            cfg!(any(windows, target_os = "macos"))
        );
        assert!(path_within(Path::new("/Users/agent/Secrets/key.pem"), root));
        assert!(!path_within(Path::new("/Users/agent/Secrets-public"), root));
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn files_deny_wins_over_allow_for_every_path_taking_operation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("home");
        let secrets = root.join("secrets");
        std::fs::create_dir_all(&secrets).unwrap();
        let root_yaml = serde_json::to_string(&root.to_string_lossy()).unwrap();
        let secrets_yaml = serde_json::to_string(&secrets.to_string_lossy()).unwrap();
        let loaded = manifest(&format!(
            r#"
version: 3
resources:
  files:
    read:
      - dir: {root_yaml}
        recursive: true
    write:
      - dir: {root_yaml}
        recursive: true
    deny: [{secrets_yaml}]
allow:
  tools: [clipboard_write]
"#
        ))
        .unwrap();
        let canonical_root = canonical_manifest_path(&root).unwrap();
        let canonical_secrets = canonical_manifest_path(&secrets).unwrap();
        let inside = |path: &str| format!("{canonical_root}{}{path}", std::path::MAIN_SEPARATOR);
        let denied = |path: &str| format!("{canonical_secrets}{}{path}", std::path::MAIN_SEPARATOR);

        // Every operation routed through the file adapter must have a row
        // here. A new path-taking operation fails this test until its
        // attested resource is shown to be fenced by files.deny.
        let resource_for = |operation: &str, path: &str| -> Option<serde_json::Value> {
            Some(match operation {
                "get_desktop_state[with_file_output]" | "get_window_state[with_file_output]" => {
                    serde_json::json!({
                        "kind": "screenshot_output",
                        "canonical_output_path": path,
                    })
                }
                "start_recording" => serde_json::json!({
                    "kind": "recording_output",
                    "canonical_output_directory": path,
                }),
                "stop_recording" => serde_json::json!({
                    "kind": "recording_finalize",
                    "canonical_output_directory": path,
                }),
                "clipboard_write" => serde_json::json!({
                    "kind": "clipboard_local_file",
                    "content_kind": "file_url",
                    "canonical_source_path": path,
                }),
                // These attest no local path.
                "install_extension" => return None,
                other => panic!("file operation '{other}' has no files.deny coverage row; add one"),
            })
        };
        let operations = crate::authorization::FILE_TRANSFER_OPERATIONS
            .iter()
            .copied()
            .chain(["clipboard_write"]);
        for operation in operations {
            let Some(allowed) = resource_for(operation, &inside("ok.bin")) else {
                continue;
            };
            loaded
                .authorize_protected_resource("file_transfer_and_output", &allowed)
                .unwrap_or_else(|error| panic!("{operation} outside the deny: {error}"));
            for path in [denied("key.pem"), canonical_secrets.clone()] {
                if operation == "stop_recording" {
                    // A live recording always stops; see refuse_denied_paths.
                    loaded
                        .authorize_protected_resource(
                            "file_transfer_and_output",
                            &resource_for(operation, &path).unwrap(),
                        )
                        .unwrap_or_else(|error| panic!("stop_recording {path}: {error}"));
                    continue;
                }
                let error = loaded
                    .authorize_protected_resource(
                        "file_transfer_and_output",
                        &resource_for(operation, &path).unwrap(),
                    )
                    .unwrap_err();
                assert!(
                    error.contains("denied by the capability manifest files.deny"),
                    "{operation} {path}: {error}"
                );
            }
        }

        // A directory the tool works inside is refused when it contains a
        // denied path, since its files are not attested one by one.
        {
            let operation = "start_recording";
            let error = loaded
                .authorize_protected_resource(
                    "file_transfer_and_output",
                    &resource_for(operation, &canonical_root).unwrap(),
                )
                .unwrap_err();
            assert!(
                error.contains("which the capability manifest files.deny denies"),
                "{operation}: {error}"
            );
        }

        // A sibling sharing the denied name as a string prefix is not inside it.
        let sibling = format!("{canonical_secrets}-public");
        loaded
            .authorize_protected_resource(
                "file_transfer_and_output",
                &serde_json::json!({
                    "kind": "screenshot_output",
                    "canonical_output_path": sibling,
                }),
            )
            .unwrap();

        assert!(manifest(
            "version: 3\nresources:\n  files:\n    deny: [relative/path]\nallow:\n  tools: [get_config]\n"
        )
        .unwrap_err()
        .contains("files.deny path 'relative/path' must be absolute"));
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn clipboard_resource_is_content_kind_scoped() {
        let clipboard = |operation: &str, content_kind: &str| {
            serde_json::json!({
                "kind": "system_clipboard",
                "operation": operation,
                "content_kind": content_kind,
            })
        };
        let undeclared =
            manifest("version: 3\nallow:\n  tools: [clipboard_read, clipboard_write]\n").unwrap();
        assert_eq!(
            undeclared
                .authorize_protected_resource("clipboard", &clipboard("write", "text"))
                .unwrap_err(),
            "clipboard write of text is outside the capability manifest"
        );

        let loaded = manifest(
            r#"
version: 3
resources:
  clipboard:
    system_clipboard:
      content_kind: [text]
allow:
  tools: [clipboard_read, clipboard_write]
"#,
        )
        .unwrap();
        for (operation, content_kind) in [
            ("read", "types"),
            ("read", "text_and_types"),
            ("write", "text"),
        ] {
            loaded
                .authorize_protected_resource("clipboard", &clipboard(operation, content_kind))
                .unwrap();
        }
        for content_kind in ["image", "file_url"] {
            assert_eq!(
                loaded
                    .authorize_protected_resource("clipboard", &clipboard("write", content_kind))
                    .unwrap_err(),
                format!("clipboard write of {content_kind} is outside the capability manifest")
            );
        }
        assert!(loaded
            .authorize_protected_resource(
                "clipboard",
                &serde_json::json!({"kind": "display", "operation": "read", "content_kind": "text"}),
            )
            .unwrap_err()
            .contains("resource kind 'display' is outside the capability manifest"));

        assert!(manifest(
            "version: 3\nresources:\n  clipboard:\n    system_clipboard:\n      content_kind: [html]\nallow:\n  tools: [clipboard_read]\n"
        )
        .unwrap_err()
        .contains("unsupported clipboard content_kind 'html'"));
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn manifest_file_resources_reject_filesystem_roots() {
        let current_dir = std::env::current_dir().unwrap();
        let root = current_dir
            .ancestors()
            .last()
            .expect("an absolute current directory has a filesystem root")
            .to_string_lossy()
            .into_owned();
        let error = manifest_path("files.write", &root).unwrap_err();
        assert!(error.contains("must not name a filesystem root"));
    }

    #[cfg(all(unix, feature = "yaml"))]
    #[test]
    fn manifest_file_resources_reject_broken_symlink_leaves() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("broken-output");
        symlink(dir.path().join("missing-target"), &link).unwrap();
        let error = manifest_path("files.write", &link.to_string_lossy()).unwrap_err();
        assert!(error.contains("broken symbolic link"));
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn origin_scoped_manifests_reject_origin_bypass_tools() {
        for bypass_tool in ["click", "verify_state"] {
            let policy = format!(
                r#"
version: 1
mode: bounded
expires_after: 1h
idle_timeout: 10m
resources:
  browser:
    origins: [https://app.example.com]
allow:
  tools: [browser_cdp, {bypass_tool}]
"#
            );
            assert!(
                manifest(&policy)
                    .unwrap_err()
                    .contains("bypasses the browser origin checks"),
                "{bypass_tool} must not bypass origin-scoped browser policy"
            );
        }
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn unknown_and_overlapping_tools_are_rejected() {
        let unknown = manifest(
            "version: 1\nmode: bounded\nexpires_after: 1h\nidle_timeout: 5m\nallow:\n  tools: [future_tool]\n",
        )
        .unwrap_err();
        assert!(unknown.contains("unknown or unreviewed"));

        let overlap = manifest(
            "version: 1\nmode: bounded\nexpires_after: 1h\nidle_timeout: 5m\nallow:\n  tools: [click]\ndeny:\n  tools: [click]\n",
        )
        .unwrap_err();
        assert!(overlap.contains("more than one decision set"));
    }

    const GRANTED_CHROME: &str = r"C:\Program Files\Google\Chrome\Application\chrome.exe";

    #[test]
    fn windows_path_identity_detection_is_textual() {
        assert!(is_windows_path_identity(GRANTED_CHROME));
        assert!(is_windows_path_identity("c:/tools/app.exe"));
        assert!(is_windows_path_identity(r"\\?\C:\tools\app.exe"));
        assert!(is_windows_path_identity(r"\\server\share\app.exe"));
        // Package and bundle identities are not paths.
        assert!(!is_windows_path_identity(
            "Microsoft.WindowsNotepad_8wekyb3d8bbwe"
        ));
        assert!(!is_windows_path_identity(
            "Microsoft.WindowsNotepad_8wekyb3d8bbwe!App"
        ));
        assert!(!is_windows_path_identity("com.apple.Safari"));
        assert!(!is_windows_path_identity("chrome.exe"));
    }

    #[test]
    fn windows_executable_paths_normalize_case_prefix_and_separators() {
        let expected = Some(r"c:\program files\google\chrome\application\chrome.exe".to_owned());
        for variant in [
            GRANTED_CHROME,
            r"c:\PROGRAM FILES\google\Chrome\Application\CHROME.EXE",
            r"\\?\C:\Program Files\Google\Chrome\Application\chrome.exe",
            "C:/Program Files/Google/Chrome/Application/chrome.exe",
            r"C:\Program Files\\Google\Chrome\Application\chrome.exe",
            r"  C:\Program Files\Google\Chrome\Application\chrome.exe  ",
        ] {
            assert_eq!(
                normalize_windows_executable_path(variant),
                expected,
                "{variant}"
            );
        }
        assert_eq!(
            normalize_windows_executable_path(r"\\?\UNC\Server\Share\Tools\App.exe"),
            Some(r"\\server\share\tools\app.exe".to_owned())
        );
        assert_eq!(
            normalize_windows_executable_path(r"\\Server\Share\Tools\App.exe"),
            Some(r"\\server\share\tools\app.exe".to_owned())
        );
    }

    #[test]
    fn unusable_windows_executable_paths_do_not_normalize() {
        for bad in [
            "",
            "chrome.exe",
            r"relative\chrome.exe",
            r"C:chrome.exe",
            r"C:\",
            r"C:\Program Files\..\Users\victim\chrome.exe",
            r"C:\Program Files\.\chrome.exe",
            r"\\.\C:\chrome.exe",
            r"\\server",
            r"\\server\share",
        ] {
            assert_eq!(normalize_windows_executable_path(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn path_style_bundle_grant_requires_the_real_executable_path() {
        // Same file name, different directory: the claimed identity matches
        // (Windows `list_apps` merges by file name) but the real path does not.
        assert!(!bundle_grant_matches(
            GRANTED_CHROME,
            Some(GRANTED_CHROME),
            Some(r"C:\Users\victim\chrome.exe"),
        ));
        // Same path, whatever its spelling.
        assert!(bundle_grant_matches(
            GRANTED_CHROME,
            Some(GRANTED_CHROME),
            Some(GRANTED_CHROME),
        ));
        assert!(bundle_grant_matches(
            GRANTED_CHROME,
            None,
            Some(r"\\?\c:\program files\google\chrome\application\CHROME.EXE"),
        ));
        // The real path decides even if the claimed identity differs.
        assert!(bundle_grant_matches(
            GRANTED_CHROME,
            Some(r"C:\Windows\notepad.exe"),
            Some(GRANTED_CHROME),
        ));
        // Fail closed when the path cannot be resolved or is unusable.
        assert!(!bundle_grant_matches(
            GRANTED_CHROME,
            Some(GRANTED_CHROME),
            None
        ));
        assert!(!bundle_grant_matches(
            GRANTED_CHROME,
            Some(GRANTED_CHROME),
            Some("chrome.exe"),
        ));
        assert!(!bundle_grant_matches(
            r"C:\Program Files\..\Program Files\Google\Chrome\Application\chrome.exe",
            Some(GRANTED_CHROME),
            Some(GRANTED_CHROME),
        ));
    }

    #[test]
    fn package_and_bundle_identity_grants_still_match_the_claimed_identity() {
        let family = "Microsoft.WindowsNotepad_8wekyb3d8bbwe";
        assert!(bundle_grant_matches(family, Some(family), None));
        assert!(!bundle_grant_matches(
            family,
            Some("Other.App_8wekyb3d8bbwe"),
            None
        ));
        assert!(!bundle_grant_matches(
            family,
            None,
            Some(r"C:\Windows\notepad.exe")
        ));
        assert!(bundle_grant_matches(
            "com.apple.Safari",
            Some("com.apple.Safari"),
            None
        ));
        assert!(!bundle_grant_matches("com.apple.Safari", None, None));
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn windows_path_bundle_grant_does_not_cover_a_same_named_program() {
        let loaded = manifest(&format!(
            r#"
version: 2
mode: bounded
expires_after: 8h
idle_timeout: 30m
resources:
  apps:
    - bundle_id: '{GRANTED_CHROME}'
      windows: all
allow:
  tools: [list_windows, click]
"#
        ))
        .unwrap();
        // What Windows `list_apps` reports for any running `chrome.exe`: the
        // installed Chrome's bundle id, whatever the process's real location.
        let resource = |kind: &str, fingerprint: serde_json::Value| {
            serde_json::json!({
                "kind": kind,
                "pid": 42,
                "window_id": 7,
                "bundle_id": GRANTED_CHROME,
                "fingerprint": fingerprint,
            })
        };
        let at = |path: &str| serde_json::json!({"pid": 42, "start_time": 1, "executable": path});

        for (adapter, kind) in [
            ("private_observation", "window"),
            ("private_observation", "application"),
            ("desktop_input", "window_input"),
            ("desktop_input", "application_input"),
        ] {
            let outcome = |fingerprint| {
                loaded.authorize_protected_resource(adapter, &resource(kind, fingerprint))
            };
            // The genuine program, in any spelling the OS may report.
            outcome(at(GRANTED_CHROME)).unwrap();
            outcome(at(
                r"\\?\C:\Program Files\Google\Chrome\Application\chrome.exe",
            ))
            .unwrap();
            // A different program that only shares the file name.
            assert!(
                outcome(at(r"C:\Users\victim\chrome.exe")).is_err(),
                "{adapter}/{kind}"
            );
            // No resolvable path: refused.
            assert!(
                outcome(serde_json::json!({"pid": 42, "start_time": 1, "executable": null}))
                    .is_err(),
                "{adapter}/{kind}"
            );
            assert!(
                outcome(serde_json::Value::Null).is_err(),
                "{adapter}/{kind}"
            );
        }
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn executable_grant_requires_the_attested_process_image() {
        // Regression for trycua/cua#8565: a running process must be matched by
        // the image path the OS reports for its pid, never by the `list_apps`
        // launch command or an unattested `executable` field.
        let executable = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        let executable = executable.to_string_lossy().into_owned();
        let loaded = manifest(&format!(
            r#"
version: 3
allow:
  tools: [list_windows, click]
resources:
  apps:
    - executable: {executable:?}
      windows: all
"#
        ))
        .unwrap();
        let resource = |kind: &str, extra: serde_json::Value| {
            let mut value = serde_json::json!({"kind": kind, "pid": 4321, "window_id": 7});
            for (key, field) in extra.as_object().unwrap() {
                value[key] = field.clone();
            }
            value
        };
        let attested = |path: Option<&str>| serde_json::json!({"pid": 4321, "start_time": 1, "executable": path});

        for (adapter, kind) in [
            ("private_observation", "window"),
            ("private_observation", "application"),
            ("desktop_input", "window_input"),
            ("desktop_input", "application_input"),
        ] {
            let outcome =
                |extra| loaded.authorize_protected_resource(adapter, &resource(kind, extra));
            // The granted image, attested by the OS.
            outcome(serde_json::json!({
                "fingerprint": attested(Some(&executable)),
                "launch_path": "/usr/bin/env",
            }))
            .unwrap();
            // A launch command equal to the grant, with no attested image.
            assert!(
                outcome(serde_json::json!({"launch_path": executable})).is_err(),
                "{adapter}/{kind}: launch_path alone"
            );
            assert!(
                outcome(serde_json::json!({
                    "fingerprint": attested(None),
                    "launch_path": executable,
                }))
                .is_err(),
                "{adapter}/{kind}: unreadable image path"
            );
            // An unattested top-level executable claim.
            assert!(
                outcome(serde_json::json!({"executable": executable})).is_err(),
                "{adapter}/{kind}: unattested executable"
            );
            // A different attested image with a matching launch command.
            assert!(
                outcome(serde_json::json!({
                    "fingerprint": attested(Some("/usr/bin/id")),
                    "launch_path": executable,
                }))
                .is_err(),
                "{adapter}/{kind}: different image"
            );
        }
    }

    #[cfg(feature = "yaml")]
    #[cfg(feature = "yaml")]
    #[test]
    fn browser_profiles_gate_isolated_launches_by_mode() {
        let with_profiles = |browser_yaml: &str| {
            manifest(&format!(
                r#"
version: 3
expires_after: 1h
idle_timeout: 5m
resources:
  browser:
{browser_yaml}
allow:
  tools: [browser_prepare]
"#
            ))
            .unwrap()
        };
        let default_launch = serde_json::json!({"allow_launch": true});
        let isolated_new =
            serde_json::json!({"allow_launch": true, "profile": {"mode": "isolated_new"}});
        let isolated_new_no_flag = serde_json::json!({"profile": {"mode": "isolated_new"}});
        let isolated_named = serde_json::json!({
            "allow_launch": true,
            "profile": {"mode": "isolated_named", "name": "work"}
        });
        let isolated_named_no_flag =
            serde_json::json!({"profile": {"mode": "isolated_named", "name": "work"}});
        let existing = serde_json::json!({
            "pid": 42,
            "window_id": 7,
            "strategy": {"kind": "existing_profile"}
        });
        let existing_with_nulls = serde_json::json!({
            "pid": 42,
            "window_id": 7,
            "allow_launch": false,
            "profile": null,
            "strategy": {"kind": "existing_profile"}
        });
        let existing_plus_launch = serde_json::json!({
            "pid": 42,
            "window_id": 7,
            "allow_launch": true,
            "strategy": {"kind": "existing_profile"}
        });
        let probe_existing = serde_json::json!({"pid": 42});

        // Existing profiles only (both exact window and kind) deny all isolated modes.
        for block in [
            "    existing_profiles: [{pid: 42, window_id: 7}]",
            "    profiles:\n      - kind: existing_profile",
        ] {
            let loaded = with_profiles(block);
            loaded.authorize_call("browser_prepare", &existing).unwrap();
            loaded
                .authorize_call("browser_prepare", &existing_with_nulls)
                .unwrap();
            loaded
                .authorize_call("browser_prepare", &probe_existing)
                .unwrap();
            for denied in [
                &default_launch,
                &isolated_new,
                &isolated_new_no_flag,
                &isolated_named,
                &isolated_named_no_flag,
                &existing_plus_launch,
            ] {
                let err = loaded
                    .authorize_call("browser_prepare", denied)
                    .unwrap_err();
                assert!(
                    err.contains("outside the capability manifest"),
                    "{block} / {denied}: {err}"
                );
            }
        }

        // `isolated_new` permits default + `isolated_new`, denies `isolated_named`.
        let new_only = with_profiles("    profiles:\n      - kind: isolated_new");
        new_only
            .authorize_call("browser_prepare", &default_launch)
            .unwrap();
        new_only
            .authorize_call("browser_prepare", &isolated_new)
            .unwrap();
        new_only
            .authorize_call("browser_prepare", &isolated_new_no_flag)
            .unwrap();
        assert!(new_only
            .authorize_call("browser_prepare", &isolated_named)
            .is_err());
        assert!(new_only
            .authorize_call("browser_prepare", &isolated_named_no_flag)
            .is_err());
        assert!(new_only
            .authorize_call("browser_prepare", &existing)
            .is_err());

        // `isolated_named` permits `isolated_named`, denies default + `isolated_new`.
        let named_only = with_profiles("    profiles:\n      - kind: isolated_named");
        named_only
            .authorize_call("browser_prepare", &isolated_named)
            .unwrap();
        named_only
            .authorize_call("browser_prepare", &isolated_named_no_flag)
            .unwrap();
        assert!(named_only
            .authorize_call("browser_prepare", &default_launch)
            .is_err());
        assert!(named_only
            .authorize_call("browser_prepare", &isolated_new)
            .is_err());
        assert!(named_only
            .authorize_call("browser_prepare", &existing)
            .is_err());

        // `isolated` permits both `isolated_new` and `isolated_named`, still denies `existing_profile`.
        let both = with_profiles("    profiles:\n      - kind: isolated");
        both.authorize_call("browser_prepare", &default_launch)
            .unwrap();
        both.authorize_call("browser_prepare", &isolated_new)
            .unwrap();
        both.authorize_call("browser_prepare", &isolated_named)
            .unwrap();
        assert!(both.authorize_call("browser_prepare", &existing).is_err());

        // Malformed or unknown profile modes fail closed even when `isolated` is granted.
        for bad in [
            serde_json::json!({"allow_launch": true, "profile": {}}),
            serde_json::json!({"profile": "isolated_new"}),
            serde_json::json!({"allow_launch": true, "profile": {"mode": "unknown"}}),
        ] {
            assert!(
                both.authorize_call("browser_prepare", &bad).is_err(),
                "{bad}"
            );
        }

        // Unknown manifest profile kind is rejected at load time.
        let err = manifest(
            r#"
version: 3
resources:
  browser:
    profiles:
      - kind: bogus
allow:
  tools: [browser_prepare]
"#,
        )
        .unwrap_err();
        assert!(err.contains("unsupported browser profile kind"), "{err}");
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn duration_parser_is_bounded_and_explicit() {
        assert_eq!(parse_duration("30m").unwrap(), Duration::from_secs(1800));
        assert!(parse_duration("30").is_err());
        assert!(parse_duration("1d").is_err());
    }
}
