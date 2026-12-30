// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::{
    os::{Os, Refusal},
    protocol::ToolResult,
};
use cua_driver_contract::AppInfo;
use std::collections::HashMap;

pub struct WindowFilter {
    pub pid: Option<u32>,
    pub app: Option<String>,
    pub on_screen_only: bool,
}

pub(crate) async fn kill<B: Os>(
    os: &B,
    pid: u32,
    expected: Option<crate::browser::ProcessFingerprint>,
) -> Result<crate::os::Terminated, ToolResult> {
    if let Some(expected) = expected {
        let current = os.processes(pid.into()).await;
        if expected.start_time.is_none() || !current.is_some_and(|p| expected.matches(&p)) {
            return Err(crate::wire::protected_refusal(
                "protected_resource_scope_stale",
                "the process identity changed at the termination boundary",
            ));
        }
    }
    let native = os.clone();
    let ended = crate::desktop_state::spawn_blocking(move || native.terminate(pid))
        .await
        .map_err(Refusal::task)?;
    Ok(ended.map_err(|r| r.target(pid, None))?)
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

pub(crate) async fn list<B: Os>(os: &B) -> Result<crate::os::AppList, ToolResult> {
    let os = os.clone();
    let apps = crate::desktop_state::spawn_blocking(move || os.applications())
        .await
        .map_err(Refusal::task)?;
    Ok(apps)
}

pub(crate) async fn discover<B: Os>(
    os: &B,
    session: Option<&crate::Session<B>>,
    input: cua_driver_contract::AppDiscoveryInput,
) -> Result<ToolResult, ToolResult> {
    let os = os.clone();
    let policy = session.and_then(|s| s.exclusions.clone());
    crate::desktop_state::spawn_blocking(move || {
        let mut apps = (input.defaults_only != Some(true)).then(|| os.applications());
        let candidates = os.preferred_app_candidates();
        let defaults = if let Some(policy) = policy {
            if let Some(apps) = apps.as_mut() {
                policy.filter_apps(&os, apps);
            }
            let defaults =
                crate::default_apps::select_checked(&candidates, &policy.filter, |pid| {
                    policy.filter.excludes_target(&os, pid, None)
                });
            policy.verify()?;
            defaults
        } else {
            crate::default_apps::select(&candidates, &Default::default())
        };
        Ok(crate::wire::app_discovery(apps, defaults))
    })
    .await
    .map_err(Refusal::task)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire;
    use serde_json::json;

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
    fn a_record_names_what_is_unknown_and_matches_the_contract() {
        let path = Some("/Applications/Example.app");
        let apps = vec![
            (app(None, None), None),
            (app(Some("org.example.App"), path), Some(Vec::new())),
        ];
        let facts = wire::app_list(apps).structured_content.unwrap();
        assert!(facts["apps"][0].get("windows").is_none());
        assert_eq!(facts["apps"][0]["launch_path"], serde_json::Value::Null);
        assert_eq!(facts["apps"][1]["windows"], json!([]));
        let typed: cua_driver_contract::ListAppsOutput = serde_json::from_value(facts).unwrap();
        assert_eq!(typed.apps[1].bundle_id.as_deref(), Some("org.example.App"));
        assert_eq!(typed.apps[1].last_used, None);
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
        let rows = apps.into_iter().map(|a| (a, Some(vec![]))).collect();
        let report = wire::app_list(rows).structured_content.unwrap();
        assert_eq!(report["processes"].as_array().unwrap().len(), 3);
        assert_eq!(report["apps"][3]["launch_path"], "/c/demo");
        assert_eq!(report["apps"][0]["windows"], json!([]));
    }
}
