// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::OsBackend;
use crate::{
    launch_guard::{contains_remote_debugging_flag, REMOTE_DEBUGGING_LAUNCH_REFUSAL},
    protocol::ToolResult,
    tool::ProtectedResourceScopeError,
    tool_args::ArgsExt,
};
use cua_driver_contract::{AppInfo, Platform};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

pub struct Launch {
    pub launch_path: Option<String>,
    pub path: Option<String>,
    pub name: Option<String>,
    pub bundle_id: Option<String>,
    pub aumid: Option<String>,
    pub urls: Vec<String>,
    pub additional_arguments: Vec<String>,
    pub start_minimized: bool,
    pub creates_new_instance: bool,
    pub webkit_inspector_port: Option<u16>,
}

impl Launch {
    pub(super) fn parse(args: &Value) -> Result<Self, ToolResult> {
        let launch = Self {
            launch_path: args.opt_str("launch_path"),
            path: args.opt_str("path"),
            name: args.opt_str("name"),
            bundle_id: args.opt_str("bundle_id"),
            aumid: args.opt_str("aumid"),
            urls: args.str_array("urls"),
            additional_arguments: args.str_array("additional_arguments"),
            start_minimized: args.bool_or("start_minimized", false),
            creates_new_instance: args.bool_or("creates_new_application_instance", false),
            webkit_inspector_port: args.opt_u64("webkit_inspector_port").map(|v| v as u16),
        };
        if launch
            .launch_path
            .iter()
            .chain(&launch.path)
            .chain(&launch.name)
            .chain(&launch.additional_arguments)
            .any(|value| contains_remote_debugging_flag(value))
        {
            return Err(ToolResult::error(REMOTE_DEBUGGING_LAUNCH_REFUSAL)
                .with_structured(json!({ "code": "invalid_arguments" })));
        }
        Ok(launch)
    }
}

/// Whether a `launch_app` result says the launched process is running. `None`
/// when the launch could not tell.
pub fn launched_process_running(structured: &Map<String, Value>) -> Option<bool> {
    structured
        .get("launch_state")
        .and_then(|state| state.get("process_running"))
        .or_else(|| structured.get("running"))
        .and_then(Value::as_bool)
}

/// What a `launch_app` text adds when the process runs but has no window yet.
/// Launching again would start a second instance.
pub const LAUNCH_WITHOUT_WINDOW: &str = "No window is ready yet. Call list_windows for this pid; \
     after a few empty reads check list_apps, since the app may have no windows or use another \
     pid. Do not launch it again.";

/// What a `launch_app` text adds when the process has already exited (#10334).
pub const LAUNCH_EXITED: &str = "It may have failed to start, or handed over to a process that \
     was already running: check list_apps before launching it again.";

pub struct WindowFilter {
    pub pid: Option<u32>,
    pub app: Option<String>,
    pub on_screen_only: bool,
}

impl WindowFilter {
    pub(super) fn parse(args: &Value) -> Result<Self, ToolResult> {
        Ok(Self {
            pid: args
                .get("pid")
                .filter(|v| !v.is_null())
                .map(|_| args.require_u32("pid"))
                .transpose()?,
            app: args.opt_str("app"),
            on_screen_only: args.bool_or("on_screen_only", false),
        })
    }
}

pub(super) async fn process_scope(
    os: &impl OsBackend,
    args: &Value,
) -> Result<Value, ProtectedResourceScopeError> {
    let pid = args
        .get("pid")
        .and_then(Value::as_i64)
        .filter(|pid| *pid > 0)
        .ok_or_else(|| "kill_app requires a positive integer pid".to_owned())?;
    let fingerprint = os
        .processes()
        .process_fingerprint(pid)
        .await
        .ok_or_else(|| format!("process {pid} is no longer available"))?;
    Ok(json!({ "kind": "process_instance", "fingerprint": fingerprint }))
}

/// Re-check the approved process instance at the termination boundary, even
/// when consent preflight and native dispatch are separated by a lane wait.
pub(super) async fn kill_target<B: OsBackend>(os: &B, args: &Value) -> Result<u32, ToolResult> {
    if let Some(expected) = args.get("_protected_process_fingerprint") {
        let current = process_scope(os, args)
            .await
            .map_err(|error| stale_process_refusal(error.message))?;
        if current["fingerprint"] != *expected {
            return Err(stale_process_refusal(
                "the process identity changed at the termination boundary".to_owned(),
            ));
        }
    }
    let pid = args.get("pid").and_then(Value::as_i64).ok_or_else(|| {
        ToolResult::error("kill_app: missing required integer field `pid`")
            .with_structured(json!({ "code": "invalid_arguments" }))
    })?;
    let limit = if B::PLATFORM == Platform::Windows {
        u32::MAX
    } else {
        i32::MAX as u32
    };
    u32::try_from(pid)
        .ok()
        .filter(|pid| (1..=limit).contains(pid))
        .ok_or_else(|| ToolResult::error("kill_app: `pid` must be a positive integer"))
}

fn stale_process_refusal(message: String) -> ToolResult {
    ToolResult::error(message.clone()).with_structured(json!({
        "status": "refused",
        "refusal": { "code": "protected_resource_scope_stale", "message": message }
    }))
}

/// Match process names to launchers once per inventory. A packaged
/// identity or an exact path wins over the most recently used shortcut.
#[derive(Default)]
pub struct Applications {
    by_exe: HashMap<String, Vec<usize>>,
    installed: Vec<AppInfo>,
    used: Vec<bool>,
    running: Vec<AppInfo>,
}

impl Applications {
    pub fn install(&mut self, key: String, app: AppInfo) {
        if !key.is_empty() {
            self.by_exe
                .entry(key)
                .or_default()
                .push(self.installed.len());
        }
        self.installed.push(app);
        self.used.push(false);
    }

    pub fn executable(&self, key: &str, path: Option<&str>) -> Option<usize> {
        let candidates = self.by_exe.get(key)?;
        let exact = path.filter(|s| !s.is_empty()).and_then(|p| {
            candidates
                .iter()
                .copied()
                .find(|&i| self.installed[i].launch_path.as_deref() == Some(p))
        });
        exact.or_else(|| {
            candidates
                .iter()
                .copied()
                .max_by_key(|&i| self.installed[i].last_used.as_deref().unwrap_or_default())
        })
    }

    pub fn process(
        &mut self,
        pid: u32,
        active: bool,
        name: String,
        index: Option<usize>,
        kind: Option<String>,
    ) {
        let mut app = if let Some(i) = index {
            self.used[i] = true;
            self.installed[i].clone()
        } else {
            AppInfo {
                name,
                pid,
                active,
                running: true,
                kind,
                bundle_id: None,
                launch_path: None,
                last_used: None,
            }
        };
        app.pid = pid;
        app.active = active;
        app.running = true;
        self.running.push(app);
    }

    pub fn finish(mut self) -> Vec<AppInfo> {
        self.running.extend(
            self.installed
                .into_iter()
                .zip(self.used)
                .filter_map(|(app, used)| (!used).then_some(app)),
        );
        self.running
    }
}

pub type AppList = Vec<(AppInfo, Vec<Value>)>;

pub(super) async fn list<B: OsBackend>(os: &B) -> Result<ToolResult, ToolResult> {
    let os = os.clone();
    let apps = crate::desktop_state::spawn_blocking(move || os.applications())
        .await
        .map_err(super::Refusal::task)?;
    Ok(report(B::PLATFORM, apps))
}

fn report(platform: Platform, apps: AppList) -> ToolResult {
    let total = apps.len();
    let mac = platform == Platform::Macos;
    let mut lines = Vec::new();
    let mut processes = Vec::new();
    let mut rows = Vec::with_capacity(total);
    for (app, windows) in apps {
        if app.running {
            let bundle = app
                .bundle_id
                .as_deref()
                .filter(|_| mac)
                .map(|b| format!(" [{b}]"))
                .unwrap_or_default();
            lines.push(format!("- {} (pid {}){bundle}", app.name, app.pid));
            if !mac {
                processes.push(json!({"pid":app.pid,"name":app.name}));
            }
        }
        let mut row = json!(app);
        if !mac {
            // Earlier clients expect explicit nulls and a window array.
            for field in ["bundle_id", "kind", "last_used", "launch_path"] {
                if row.get(field).is_none() {
                    row[field] = Value::Null;
                }
            }
            row["windows"] = Value::Array(windows);
        }
        rows.push(row);
    }
    let count = lines.len();
    lines.insert(
        0,
        format!(
            "✅ Found {total} app(s): {count} running, {} installed-not-running.",
            total - count
        ),
    );
    let mut data = json!({});
    data["apps"] = Value::Array(rows);
    if !mac {
        data["processes"] = Value::Array(processes);
    }
    ToolResult::text(lines.join("\n")).with_structured(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mac_record(app: AppInfo) -> Value {
        report(Platform::Macos, vec![(app, vec![])])
            .structured_content
            .unwrap()["apps"][0]
            .take()
    }

    fn app(bundle_id: Option<&str>, launch_path: Option<&str>) -> AppInfo {
        AppInfo {
            name: "Example".into(),
            pid: 0,
            bundle_id: bundle_id.map(Into::into),
            running: false,
            active: false,
            launch_path: launch_path.map(Into::into),
            kind: Some("desktop".into()),
            last_used: None,
        }
    }

    #[test]
    fn a_launch_result_says_whether_the_process_runs() {
        for (data, running) in [
            (json!({"launch_state":{"process_running":true}}), Some(true)),
            (
                json!({"launch_state":{"process_running":false,"window_ready":false}}),
                Some(false),
            ),
            (json!({"running":true}), Some(true)),
            (json!({"running":false}), Some(false)),
            (json!({"running":null}), None),
            (json!({"launch_state":{"window_ready":false}}), None),
            (json!({"pid":4242}), None),
        ] {
            assert_eq!(
                launched_process_running(data.as_object().unwrap()),
                running,
                "{data}"
            );
        }
    }

    #[test]
    fn a_launch_with_debugging_flags_is_refused_with_the_browser_prepare_route() {
        let Err(refusal) = Launch::parse(
            &json!({"name":"Chrome","additional_arguments":["--remote-debugging-port=9222"]}),
        ) else {
            panic!("remote-debugging flags must be refused");
        };
        assert_eq!(refusal.is_error, Some(true));
        assert_eq!(
            refusal.structured_content,
            Some(json!({"code":"invalid_arguments"}))
        );
        assert!(matches!(
            &refusal.content[0],
            crate::protocol::Content::Text { text, .. }
                if ["browser_prepare", "existing_profile", "isolated_new", "approve"]
                    .iter()
                    .all(|part| text.contains(part))
        ));
    }

    #[test]
    fn record_omits_unknown_fields_and_the_empty_windows_list() {
        let record = mac_record(app(None, None));
        assert_eq!(
            record,
            serde_json::json!({
                "pid": 0,
                "name": "Example",
                "active": false,
                "running": false,
                "kind": "desktop",
            })
        );
        assert!(record.get("windows").is_none());
    }

    #[test]
    fn record_keeps_known_fields_and_matches_the_contract() {
        let record = mac_record(app(
            Some("org.example.App"),
            Some("/Applications/Example.app"),
        ));
        assert_eq!(record["bundle_id"], "org.example.App");
        assert_eq!(record["launch_path"], "/Applications/Example.app");
        assert!(record.get("last_used").is_none());
        let typed: cua_driver_contract::ListAppsOutput =
            serde_json::from_value(serde_json::json!({ "apps": [record] })).unwrap();
        assert_eq!(typed.apps[0].bundle_id.as_deref(), Some("org.example.App"));
        assert_eq!(typed.apps[0].last_used, None);
    }

    #[test]
    fn launchers_match_by_path_then_recency_without_collapsing_processes() {
        let mut catalog = Applications::default();
        for (path, used) in [
            ("/a/demo", "2024"),
            ("/b/demo", "2026"),
            ("/c/demo", "2025"),
        ] {
            let mut entry = app(None, Some(path));
            entry.last_used = Some(used.into());
            catalog.install("demo".into(), entry);
        }
        let first = catalog.executable("demo", Some("/a/demo"));
        let recent = catalog.executable("demo", None);
        assert_eq!(first, Some(0));
        assert_eq!(recent, Some(1));
        for (pid, index) in [(11, first), (12, first), (13, recent)] {
            catalog.process(pid, pid == 12, "demo".into(), index, None);
        }
        let apps = catalog.finish();
        assert_eq!(
            apps.iter().map(|a| a.pid).collect::<Vec<_>>(),
            [11, 12, 13, 0]
        );
        assert!(apps[1].active && !apps[0].active && !apps[3].running);
        let rows = apps.into_iter().map(|a| (a, vec![])).collect();
        let report = report(Platform::Windows, rows).structured_content.unwrap();
        assert_eq!(report["processes"].as_array().unwrap().len(), 3);
        assert_eq!(report["apps"][3]["launch_path"], "/c/demo");
        assert_eq!(report["apps"][0]["windows"], json!([]));
    }
}
