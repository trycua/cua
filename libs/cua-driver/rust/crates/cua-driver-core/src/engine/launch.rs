// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `launch_app`: check what the call names, let the OS start it in the
//! background, and say what came of it. Every OS answers a launch request
//! before the app has a window, so an accepted request is not a running app.

mod owner;
pub mod windows_target;
pub use owner::{owner_of_launch, LaunchOwner, LaunchSearch};

use crate::{
    launch_guard::{contains_remote_debugging_flag, REMOTE_DEBUGGING_LAUNCH_REFUSAL},
    os_backend::{LaunchBy, OsBackend, Refusal, RefusalCode, WindowRecord},
    protocol::ToolResult,
    tool_args::ArgsExt,
};
use serde_json::{json, Map, Value};
use std::path::PathBuf;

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

/// Starts the macOS permission UI. Only a user may, so no launch passes it on.
pub const PERMISSIONS_HOST_REQUEST_ARG: &str = "__permissions-host-request";

/// Cua Driver's own app, whose permission UI is not an agent's to open.
pub fn is_protected_host(bundle_id: &str) -> bool {
    matches!(bundle_id, "com.trycua.driver" | "com.trycua.driver.local")
}

impl Launch {
    pub(crate) fn parse(args: &Value) -> Result<Self, ToolResult> {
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
        launch.validate()
    }
    pub(crate) fn validate(self) -> Result<Self, ToolResult> {
        let launch = self;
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

    /// The call names an app, not only something for the default one to open.
    pub fn names_app(&self) -> bool {
        let named = [
            &self.launch_path,
            &self.path,
            &self.name,
            &self.bundle_id,
            &self.aumid,
        ];
        named.into_iter().any(Option::is_some)
    }

    /// Refuse what this OS cannot or must not start.
    fn admit(mut self, by: LaunchBy) -> Result<Self, Refusal> {
        let (named, needed) = match by {
            LaunchBy::Bundle => (
                self.bundle_id.is_some() || self.name.is_some(),
                "pass bundle_id or name",
            ),
            LaunchBy::Command => (
                self.launch_path.is_some() || self.name.is_some() || !self.urls.is_empty(),
                "pass launch_path, name or urls",
            ),
            LaunchBy::Any => (
                self.names_app() || !self.urls.is_empty(),
                "pass name, aumid, path, launch_path, bundle_id or urls",
            ),
        };
        if by == LaunchBy::Bundle {
            let mut arguments = self.additional_arguments.iter();
            if arguments.any(|argument| argument == PERMISSIONS_HOST_REQUEST_ARG)
                || self.bundle_id.as_deref().is_some_and(is_protected_host)
            {
                return Err(Refusal::new(
                    RefusalCode::PermissionDenied,
                    "only a user may open Cua Driver's own permission window",
                )
                .reason("protected_host"));
            }
        }
        if !named {
            return Err(Refusal::new(RefusalCode::InvalidArguments, needed));
        }
        if by == LaunchBy::Bundle {
            for url in &mut self.urls {
                let Some(path) = local_file(url) else {
                    continue;
                };
                if !path.exists() {
                    let detail = format!("{} does not exist", path.display());
                    let refusal = Refusal::new(RefusalCode::InvalidArguments, detail);
                    return Err(refusal.reason("file_not_found"));
                }
                *url = path.to_string_lossy().into_owned();
            }
        }
        Ok(self)
    }
}

pub(crate) async fn launch<B: OsBackend>(os: &B, launch: Launch) -> Result<Launched, Refusal> {
    crate::desktop_state::desktop().note_activation();
    let launch = launch.admit(os.capabilities().launch_by)?;
    os.launch(launch).await
}

/// What a launch the OS accepted came to.
#[derive(Clone, Debug, Default)]
pub struct Launched {
    /// The app, as the OS names it or else as the call did.
    pub name: String,
    /// What a client can launch it by again, where that is not its name.
    pub bundle_id: Option<String>,
    /// The process whose windows a client can use.
    pub pid: Option<u32>,
    /// `None` when the OS did not say which process it is.
    pub running: Option<bool>,
    pub windows: Vec<WindowRecord>,
    /// The app inside a frame that another process owns.
    pub app_pid: Option<u32>,
    /// What else the caller should know, as whole sentences.
    pub notes: Vec<String>,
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

/// The file `url` stands for: a path, `~` included, or a `file:` URL.
fn local_file(url: &str) -> Option<PathBuf> {
    if let Some(rest) = url.strip_prefix("file://") {
        let path = rest.strip_prefix("localhost").unwrap_or(rest);
        let decoded = percent_decoded(path);
        return Some(in_home(&decoded));
    }
    let remote = url.contains(':') && !url.starts_with(['/', '~']);
    (!remote).then(|| in_home(url))
}

fn percent_decoded(path: &str) -> String {
    let mut bytes = path.as_bytes().iter();
    let mut decoded = Vec::with_capacity(path.len());
    while let Some(&byte) = bytes.next() {
        let escape = (byte == b'%').then(|| bytes.as_slice().get(..2)).flatten();
        let escape = escape.filter(|pair| pair.iter().all(u8::is_ascii_hexdigit));
        let escape = escape.and_then(|pair| std::str::from_utf8(pair).ok());
        match escape.and_then(|pair| u8::from_str_radix(pair, 16).ok()) {
            Some(value) => {
                decoded.push(value);
                bytes.nth(1);
            }
            None => decoded.push(byte),
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn in_home(path: &str) -> PathBuf {
    let rest = match path {
        "~" => Some(""),
        _ => path.strip_prefix("~/"),
    };
    match (rest, std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The code and reason it is refused with, if it is.
    fn refused(by: LaunchBy, args: Value) -> Option<(RefusalCode, Option<&'static str>)> {
        let refusal = Launch::parse(&args).unwrap().admit(by).err()?;
        let fault = refusal.fault().unwrap();
        Some((fault.code, fault.reason))
    }

    #[test]
    fn a_launch_needs_what_its_platform_can_start() {
        use LaunchBy::{Any, Bundle, Command};
        for (by, args, admissible) in [
            (Bundle, json!({"name": "Notes"}), true),
            (Bundle, json!({"urls": ["https://a.example"]}), false),
            // Such a bundle id names a file, not a program.
            (Command, json!({"bundle_id": "org.gnome.Calculator"}), false),
            (Command, json!({"urls": ["https://a.example"]}), true),
            (Any, json!({"aumid": "a!b"}), true),
            (Any, json!({"urls": ["https://a.example"]}), true),
            (Any, json!({}), false),
        ] {
            let expected = (!admissible).then_some((RefusalCode::InvalidArguments, None));
            assert_eq!(refused(by, args.clone()), expected, "{by:?} {args}");
        }
    }

    #[test]
    fn no_launch_reaches_the_protected_permission_ui() {
        for args in [
            json!({"bundle_id": "com.trycua.driver"}),
            json!({"bundle_id": "com.trycua.driver.local"}),
            json!({"bundle_id": "a.b", "additional_arguments": [PERMISSIONS_HOST_REQUEST_ARG]}),
        ] {
            let expected = (RefusalCode::PermissionDenied, Some("protected_host"));
            assert_eq!(refused(LaunchBy::Bundle, args), Some(expected));
        }
        assert!(!is_protected_host("com.trycua.harness.tauri"));
    }

    #[test]
    fn local_files_are_resolved_and_checked_before_a_launch() {
        let file = |url: &str| local_file(url);
        assert_eq!(file("relative/a.md"), Some("relative/a.md".into()));
        assert_eq!(file("file:///tmp/My%20Doc"), Some("/tmp/My Doc".into()));
        assert_eq!(file("file://localhost/%E2%9C%93"), Some("/✓".into()));
        for remote in ["https://example.com", "about:blank", "myapp://open/item"] {
            assert_eq!(file(remote), None, "{remote}");
        }
        // Without `HOME`, as on Windows, the path stays as it is.
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let desktop = home.map_or("~/Desktop".into(), |home| home.join("Desktop"));
        assert_eq!(file("~/Desktop"), Some(desktop));

        let missing = "/tmp/cua-driver-definitely-missing-file-for-test.md";
        let expected = (RefusalCode::InvalidArguments, Some("file_not_found"));
        let args = json!({"name": "a", "urls": [missing]});
        assert_eq!(refused(LaunchBy::Bundle, args), Some(expected));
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
}
