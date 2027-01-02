// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Apply the same identities to direct requests, normalized wire targets,
//! batch steps, and discovery. No caller-supplied name can clear a native PID.

use super::{excluded_target, Exclusions};
use crate::{
    driver::{Body, Command, Outcome},
    engine::NativeCommand,
    os::{Os, Refusal, RefusalCode, WindowRecord},
    CaptureFilter,
};
use std::sync::Arc;

impl Exclusions {
    /// Check an explicit recipient before the resolver can enumerate or
    /// describe a protected app. Check the resolved command again at dispatch.
    pub(crate) fn admit_recipient<B: Os>(
        &self,
        os: &B,
        pid: Option<u32>,
        window: Option<u64>,
    ) -> Result<(), Refusal> {
        if pid.is_some_and(|pid| self.filter.excludes_target(os, pid, window)) {
            return Err(excluded_target());
        }
        if let Some(id) = window {
            let owner = os
                .window_owner(id)
                .filter(|&p| p != 0)
                .ok_or_else(excluded_target)?;
            if pid.is_some_and(|p| p != owner)
                || pid.is_none() && self.filter.excludes_target(os, owner, Some(id))
            {
                return Err(excluded_target());
            }
        }
        Ok(())
    }

    pub(crate) async fn admit<B: Os>(
        self: &Arc<Self>,
        os: &B,
        command: &Command<B>,
        browser_target: Option<(u32, u64)>,
    ) -> Result<(), Refusal> {
        self.verify()?;
        let filter = &self.filter;
        let args = command.arguments();
        let name = command.name.as_str();
        if ["bundle_id", "app", "name", "path", "launch_path", "aumid"]
            .iter()
            .any(|key| {
                args[*key]
                    .as_str()
                    .is_some_and(|value| filter.excludes_id(value))
            })
        {
            return Err(excluded_target());
        }
        let pid = command.resolved_pid();
        let window = command.window();
        self.admit_recipient(os, pid, window)?;
        for &id in &command.target.drag_windows {
            self.admit_recipient(os, pid, Some(id))?;
        }
        if crate::lanes::is_physical_desktop_action(name) {
            if command.desktop_input() {
                // Keys go to whatever has focus. Anything else needs a point,
                // also when a host's own handler serves it.
                let keys = matches!(name, "type_text" | "press_key");
                let points = command.points(os)?;
                if keys {
                    self.admit_focus(os).await?;
                }
                if !keys || !points.is_empty() {
                    self.admit_points(os, points).await?;
                }
            } else if pid.is_none() && window.is_none() && command.target.drag_windows.is_empty() {
                return Err(excluded_target());
            }
        }
        // These paths can obtain arbitrary desktop pixels or operate on an
        // unauthenticated process. Do not let them bypass the filtered reader.
        //
        // browser_prepare: only an isolated launch (no existing browser, allow_launch,
        // profile set) is exempt — the engine checks the chosen executable against
        // exclusions. Non-isolated prepare with an unverifiable pid must fail closed.
        //
        // get_browser_state: a missing or zero pid cannot be checked against exclusions.
        //
        // browser_cdp: only safe when the bound browser target (pid, window_id) is
        // known. Check the bound target, not the caller-supplied pid.
        let browser_prepare_unsafe = name == "browser_prepare"
            && !matches!(&command.body, Body::Browser(cmd) if cmd.is_isolated_prepare())
            && pid.is_none();
        let browser_state_unsafe = name == "get_browser_state" && pid.is_none();
        if name == "start_recording"
            || args.get("debug_image_out").is_some()
            || name == "browser_cdp" && browser_target.is_none()
            || browser_prepare_unsafe
            || browser_state_unsafe
            || matches!(command.body, Body::Host(..))
                && matches!(
                    name,
                    "get_desktop_state"
                        | "get_window_state"
                        | "active_context"
                        | "browser_window_tabs"
                        | "select_browser_tab"
                        | "list_windows"
                        | "list_apps"
                )
        {
            return Err(Refusal::new(
                RefusalCode::PermissionDenied,
                "This operation cannot guarantee application exclusion.",
            )
            .reason("exclusion_unavailable"));
        }
        // For browser_cdp with a known bound browser, verify both pid and
        // window_id are not excluded. The window_id is needed so hosted-app
        // checks and window-owner verification run.
        if name == "browser_cdp" {
            if let Some((bound_pid, bound_window)) = browser_target {
                self.admit_recipient(os, Some(bound_pid), Some(bound_window))?;
            }
        }
        Ok(())
    }

    pub(crate) fn bind<B: Os>(self: &Arc<Self>, command: &mut Command<B>) {
        match &mut command.body {
            Body::Native(NativeCommand::Desktop(read)) => read.access.narrow(self),
            Body::Native(NativeCommand::Window(read)) => read.access.narrow(self),
            _ => {}
        }
    }

    pub(crate) fn filter_inventory<B: Os>(
        &self,
        os: &B,
        outcome: &mut Outcome,
    ) -> Result<(), Refusal> {
        let visible = |w: &WindowRecord| self.filter.visible_record(os, w);
        match outcome {
            Outcome::Windows(list) => {
                self.verify()?;
                list.windows.retain(visible);
                crate::engine::windows::dense_z(&mut list.windows);
            }
            Outcome::Apps(apps) => {
                self.verify()?;
                self.filter_apps(os, apps);
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn filter_apps<B: Os>(&self, os: &B, apps: &mut crate::os::AppList) {
        apps.retain_mut(|(app, windows)| {
            if let Some(windows) = windows {
                windows.retain(|w| self.filter.visible_record(os, w));
            }
            !self.filter.excludes(
                Some(app.pid),
                app.bundle_id.iter().chain([&app.name]).map(String::as_str),
            ) && (!app.running || !self.filter.excludes_target(os, app.pid, None))
        });
    }
}

impl CaptureFilter {
    pub(crate) fn visible_record<B: Os>(&self, os: &B, window: &WindowRecord) -> bool {
        window
            .pid
            .is_some_and(|pid| !self.excludes_target(os, pid.0, Some(window.id.0)))
            && !self.excludes_id(&window.app)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        browser::BrowserCommand,
        command::Target,
        cursor_events::Activity,
        driver::{Body, Command, Source},
        os::RefusalCode,
        policy::HostPolicy,
    };
    use serde_json::{json, Value};

    type Fake = crate::engine::observe::window::tests::Fake<'l'>;

    fn exclusions(yaml: &str) -> Arc<Exclusions> {
        HostPolicy::parse(yaml).unwrap().exclusions().unwrap()
    }

    fn browser_cmd<O: Os>(name: &str, args: Value) -> Command<O> {
        let cmd = BrowserCommand::decode(name, &args, "test-session", "owner", false)
            .expect("BrowserCommand::decode failed");
        let pid = args.get("pid").and_then(Value::as_i64);
        Command {
            name: name.into(),
            body: Body::Browser(cmd),
            cursor: Activity::ACTION,
            source: Source::Wire(args),
            target: Target {
                pid,
                ..Default::default()
            },
            prompts_os_permission: false,
            expected_ui_tree_revision: None,
            read_only: false,
            internal_view: false,
        }
    }

    /// Isolated browser launch is admitted when excluded_apps only targets
    /// an unrelated app (e.g. a password manager at pid 9001). Cua Live always
    /// has excluded_apps for apps like 1Password; agents must still be able to
    /// start an isolated browser in that configuration.
    #[tokio::test]
    async fn isolated_browser_launch_admitted_when_unrelated_app_excluded() {
        let policy = exclusions("excluded_apps: {exclude_pids: [9001]}");
        let os = Fake::default();
        let cmd: Command<Fake> = browser_cmd(
            "browser_prepare",
            json!({"allow_launch": true, "profile": {"mode": "isolated_new"}}),
        );
        let result = policy.admit(&os, &cmd, None).await;
        assert!(
            result.is_ok(),
            "isolated launch should be admitted: {result:?}"
        );
    }

    /// browser_cdp targeting a browser not in excluded_apps is admitted when
    /// the bound session pid and window are known and not excluded.
    #[tokio::test]
    async fn browser_cdp_admitted_when_bound_browser_not_excluded() {
        let policy = exclusions("excluded_apps: {exclude_pids: [9001]}");
        let os = Fake::default();
        let cmd: Command<Fake> = browser_cmd(
            "browser_cdp",
            json!({"target_id": "t1", "tab_id": "tab1", "method": "Page.navigate",
                   "params": {"url": "about:blank"}}),
        );
        // browser target pid=4 window=9: Fake::window_owner(9) -> Some(4),
        // and pid 4 is not in excluded_apps (9001 is).
        let result = policy.admit(&os, &cmd, Some((4, 9))).await;
        assert!(
            result.is_ok(),
            "CDP to non-excluded browser should be admitted: {result:?}"
        );
    }

    /// browser_cdp targeting an excluded browser is refused with app_excluded.
    #[tokio::test]
    async fn browser_cdp_refused_when_bound_browser_is_excluded() {
        let policy = exclusions("excluded_apps: {exclude_pids: [4]}");
        let os = Fake::default();
        let cmd: Command<Fake> = browser_cmd(
            "browser_cdp",
            json!({"target_id": "t1", "tab_id": "tab1", "method": "Page.navigate",
                   "params": {"url": "about:blank"}}),
        );
        // browser target pid=4, window=9: Fake::window_owner(9) -> Some(4),
        // and pid 4 IS in excluded_apps.
        let err = policy.admit(&os, &cmd, Some((4, 9))).await.unwrap_err();
        assert!(err.is(RefusalCode::PermissionDenied), "wrong code: {err:?}");
        assert_eq!(
            err.fault().and_then(|f| f.reason),
            Some("app_excluded"),
            "wrong reason: {err:?}"
        );
    }

    /// browser_cdp without a known bound session is fail-closed: exclusion_unavailable.
    #[tokio::test]
    async fn browser_cdp_without_bound_session_is_fail_closed() {
        let policy = exclusions("excluded_apps: {exclude_pids: [9001]}");
        let os = Fake::default();
        let cmd: Command<Fake> = browser_cmd(
            "browser_cdp",
            json!({"target_id": "t1", "tab_id": "tab1", "method": "Page.navigate",
                   "params": {"url": "about:blank"}}),
        );
        // browser_target=None means the session has not bound a browser yet
        let err = policy.admit(&os, &cmd, None).await.unwrap_err();
        assert_eq!(
            err.fault().and_then(|f| f.reason),
            Some("exclusion_unavailable"),
            "wrong reason: {err:?}"
        );
    }

    /// browser_prepare with existing_profile and pid=0 fails closed.
    #[tokio::test]
    async fn existing_profile_with_zero_pid_is_fail_closed() {
        let policy = exclusions("excluded_apps: {exclude_pids: [9001]}");
        let os = Fake::default();
        let cmd: Command<Fake> = browser_cmd(
            "browser_prepare",
            json!({"pid": 0, "window_id": 0,
                   "strategy": {"kind": "existing_profile"}}),
        );
        let err = policy.admit(&os, &cmd, None).await.unwrap_err();
        assert_eq!(
            err.fault().and_then(|f| f.reason),
            Some("exclusion_unavailable"),
            "existing_profile with pid 0 must fail closed: {err:?}"
        );
    }

    /// get_browser_state with pid=0 fails closed under exclusions.
    #[tokio::test]
    async fn browser_state_with_zero_pid_is_fail_closed() {
        let policy = exclusions("excluded_apps: {exclude_pids: [9001]}");
        let os = Fake::default();
        let cmd: Command<Fake> =
            browser_cmd("get_browser_state", json!({"pid": 0, "window_id": 42}));
        let err = policy.admit(&os, &cmd, None).await.unwrap_err();
        assert_eq!(
            err.fault().and_then(|f| f.reason),
            Some("exclusion_unavailable"),
            "get_browser_state with pid 0 must fail closed: {err:?}"
        );
    }

    /// Isolated browser_cdp with (pid, window_id) passes when unrelated app excluded.
    #[tokio::test]
    async fn isolated_browser_cdp_admitted_with_unrelated_exclusion() {
        let policy = exclusions("excluded_apps: {exclude_pids: [9001]}");
        let os = Fake::default();
        let cmd: Command<Fake> = browser_cmd(
            "browser_cdp",
            json!({"target_id": "t1", "tab_id": "tab1", "method": "Page.navigate",
                   "params": {"url": "about:blank"}}),
        );
        // pid=4, window=9: Fake::window_owner(9) -> Some(4), pid 4 not excluded
        let result = policy.admit(&os, &cmd, Some((4, 9))).await;
        assert!(
            result.is_ok(),
            "CDP with unrelated exclusion should pass: {result:?}"
        );
    }

    /// browser_cdp with a window whose owner doesn't match the bound pid is
    /// refused with app_excluded (owner mismatch).
    #[tokio::test]
    async fn browser_cdp_refused_when_window_owner_mismatches_pid() {
        let policy = exclusions("excluded_apps: {exclude_pids: [9001]}");
        let os = Fake::default();
        let cmd: Command<Fake> = browser_cmd(
            "browser_cdp",
            json!({"target_id": "t1", "tab_id": "tab1", "method": "Page.navigate",
                   "params": {"url": "about:blank"}}),
        );
        // pid=99 but window=9 is owned by pid=4 (Fake::window_owner(9) -> Some(4)).
        // The pid/window mismatch must fail closed.
        let err = policy.admit(&os, &cmd, Some((99, 9))).await.unwrap_err();
        assert!(err.is(RefusalCode::PermissionDenied), "wrong code: {err:?}");
        assert_eq!(
            err.fault().and_then(|f| f.reason),
            Some("app_excluded"),
            "wrong reason: {err:?}"
        );
    }

    /// exclude_bundle_ids blocks isolated browser_prepare when the bundle matches
    /// a known browser identity (e.g. "com.google.Chrome" blocks Chrome).
    #[tokio::test]
    async fn exclude_bundle_id_blocks_browser_identity() {
        use crate::CaptureFilter;
        let filter = CaptureFilter {
            exclude_bundle_ids: vec!["com.google.Chrome".into()],
            ..Default::default()
        };
        assert!(
            filter.excludes_browser_executable(std::path::Path::new("/opt/google/chrome/chrome"))
        );
        assert!(!filter.excludes_browser_executable(std::path::Path::new("/usr/bin/brave-browser")));

        let filter2 = CaptureFilter {
            exclude_bundle_ids: vec!["Google Chrome".into()],
            ..Default::default()
        };
        assert!(filter2.excludes_browser_executable(std::path::Path::new(
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
        )));
    }
}
