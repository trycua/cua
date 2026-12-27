// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `launch_app`: check what the call names, let the OS start it in the
//! background, and say what came of it. Every OS answers a launch request
//! before the app has a window, so an accepted request is not a running app.

mod owner;
pub mod windows_target;
pub use owner::{owner_of_launch, LaunchOwner, LaunchSearch};

use crate::{
    app_names::NameMiss,
    launch_guard::{contains_remote_debugging_flag, REMOTE_DEBUGGING_LAUNCH_REFUSAL},
    os_backend::{FocusGuardReport, LaunchBy, OsBackend, Refusal, WindowRecord},
    protocol::ToolResult,
    tool_args::ArgsExt,
    wire,
};
use cua_driver_contract::Platform;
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
    fn parse(args: &Value) -> Result<Self, ToolResult> {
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
    fn admit(mut self, by: LaunchBy, platform: Platform) -> Result<Self, LaunchFault> {
        let named = match by {
            LaunchBy::Bundle => self.bundle_id.is_some() || self.name.is_some(),
            LaunchBy::Command => {
                self.launch_path.is_some() || self.name.is_some() || !self.urls.is_empty()
            }
            LaunchBy::Any => self.names_app() || !self.urls.is_empty(),
        };
        if by == LaunchBy::Bundle {
            let mut arguments = self.additional_arguments.iter();
            if arguments.any(|argument| argument == PERMISSIONS_HOST_REQUEST_ARG)
                || self.bundle_id.as_deref().is_some_and(is_protected_host)
            {
                return Err(LaunchFault::ProtectedHost);
            }
        }
        if !named {
            return Err(LaunchFault::NoTarget(platform));
        }
        if by == LaunchBy::Bundle {
            for url in &mut self.urls {
                let Some(path) = local_file(url) else {
                    continue;
                };
                if !path.exists() {
                    let url = std::mem::take(url);
                    return Err(LaunchFault::NoSuchFile { url, path });
                }
                *url = path.to_string_lossy().into_owned();
            }
        }
        Ok(self)
    }
}

pub(crate) async fn launch<B: OsBackend>(os: &B, args: &Value) -> Result<ToolResult, ToolResult> {
    let launch = Launch::parse(args)?;
    crate::desktop_state::desktop().note_activation();
    let launch = launch
        .admit(os.capabilities().launch_by, B::PLATFORM)
        .map_err(Refusal::from)?;
    Ok(wire::launched(os.launch(launch).await?))
}

/// What a launch the OS accepted came to.
#[derive(Clone, Debug)]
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
    pub native: LaunchDetail,
}

#[derive(Clone, Debug)]
pub enum LaunchDetail {
    Macos {
        /// The WebKit inspector was asked to listen here.
        inspector_port: Option<u16>,
        /// Whether the app was kept from the front, when it had to be.
        self_activation_suppressed: Option<bool>,
    },
    Windows {
        /// The app inside a frame that another process owns.
        app_pid: Option<u32>,
    },
    Linux {
        route: LaunchRoute,
        focus: Option<FocusGuardReport>,
    },
}

/// How a Linux launch went out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchRoute {
    /// `xdg-open` took this many URLs.
    Urls(usize),
    /// `xdg-open` took what the call named.
    Opened,
    Command {
        launcher: u32,
        /// The desktop entry's command, and what the call named instead.
        entry: Option<(String, String)>,
        /// Another process than the launcher has the window.
        handed_off: bool,
    },
}

/// Why nothing was launched, or why it is not known to have been.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchFault {
    /// The call names nothing this platform can launch.
    NoTarget(Platform),
    ProtectedHost,
    /// No app has this bundle id.
    NotInstalled(String),
    /// The name is of no app, or of several.
    NameMissed {
        name: String,
        miss: NameMiss,
    },
    NoSuchFile {
        url: String,
        path: PathBuf,
    },
    /// macOS LaunchServices failed at `step`.
    LaunchServices {
        step: LaunchStep,
        error: String,
    },
    /// The launcher exited, and in this time no window of the app came up.
    HandoffTimedOut {
        name: String,
        launcher: u32,
        waited_secs: u64,
    },
    /// Windows would not keep the new process from activating.
    ForegroundLockDenied,
    /// The Windows shell did not look the name up.
    ShellLookup {
        name: String,
        fault: ShellLookupFault,
    },
    /// The Windows shell started nothing in this time.
    ShellTimedOut {
        target: String,
        waited_secs: u64,
    },
    /// The OS said this instead of launching it.
    Failed(String),
}

/// How far a macOS launch got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchStep {
    BadUrl,
    /// The process that asks LaunchServices did not start or answer.
    Helper,
    Rejected,
    NoApp,
    TimedOut,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellLookupFault {
    TimedOut {
        secs: u64,
    },
    /// An earlier lookup still runs.
    Busy,
    Broken,
}

impl From<LaunchFault> for Refusal {
    fn from(fault: LaunchFault) -> Self {
        Self::Launch { fault, focus: None }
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

    fn admitted(platform: Platform, args: Value) -> Result<Launch, LaunchFault> {
        let by = crate::os_backend::OsCapabilities::of(platform).launch_by;
        Launch::parse(&args).unwrap().admit(by, platform)
    }

    #[test]
    fn a_launch_needs_what_its_platform_can_start() {
        use Platform::{Linux, Macos, Windows};
        for (platform, args, admissible) in [
            (Macos, json!({"name": "Notes"}), true),
            (Macos, json!({"urls": ["https://a.example"]}), false),
            // On Linux a bundle id alone names a file, not a program.
            (Linux, json!({"bundle_id": "org.gnome.Calculator"}), false),
            (Linux, json!({"urls": ["https://a.example"]}), true),
            (Windows, json!({"aumid": "a!b"}), true),
            (Windows, json!({"urls": ["https://a.example"]}), true),
            (Windows, json!({}), false),
        ] {
            let refused = admitted(platform, args.clone()).err();
            let expected = (!admissible).then_some(LaunchFault::NoTarget(platform));
            assert_eq!(refused, expected, "{platform:?} {args}");
        }
    }

    #[test]
    fn no_launch_reaches_the_protected_permission_ui() {
        for args in [
            json!({"bundle_id": "com.trycua.driver"}),
            json!({"bundle_id": "com.trycua.driver.local"}),
            json!({"bundle_id": "a.b", "additional_arguments": [PERMISSIONS_HOST_REQUEST_ARG]}),
        ] {
            let refused = admitted(Platform::Macos, args).err();
            assert_eq!(refused, Some(LaunchFault::ProtectedHost));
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
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert_eq!(file("~/Desktop"), Some(home.join("Desktop")));

        let missing = "/tmp/cua-driver-definitely-missing-file-for-test.md";
        let refused = admitted(Platform::Macos, json!({"name": "a", "urls": [missing]})).err();
        let fault = LaunchFault::NoSuchFile {
            url: missing.into(),
            path: missing.into(),
        };
        assert_eq!(refused, Some(fault));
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
