// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a desktop call carries besides its target and action. The dispatch
//! boundary stamps part of it on the JSON arguments. [`Call::parse`] is the
//! one place that reads it back, so adapters work on typed values only.

use crate::{
    action_record::RequestedDelivery, delivery::DeliveryMode, desktop_capture_scale::DesktopRead,
    security_prompt::PromptInput, snapshot_store::NATIVE_WINDOW_PIXELS_ARG,
};
use cua_driver_contract::Platform;
use serde_json::Value;

/// Which pixels a call's coordinates count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pixels {
    /// Pixels of the session's current screenshot.
    #[default]
    Screenshot,
    /// Native window pixels, from a trusted in-process caller only.
    Native,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Call {
    /// The caller's own `session` label.
    label: Option<String>,
    /// The runtime session, which owns snapshots, captures and the lifecycle.
    session: Option<String>,
    transport: Option<String>,
    cursor_id: Option<String>,
    pub prompt: PromptInput,
    pub delivery: DeliveryMode,
    pub pixels: Pixels,
    /// `scope:"desktop"`.
    pub desktop_scope: bool,
    /// `x,y` are screen pixels: `scope:"desktop"` or `coordinate_frame:"desktop"`.
    pub desktop_frame: bool,
    pub(crate) desktop_read: Option<DesktopRead>,
    pub capture_id: Option<String>,
}

impl Call {
    pub fn parse(args: &Value) -> Self {
        let text = |key: &str| args[key].as_str().map(str::to_owned);
        let desktop_scope = args["scope"] == "desktop";
        Self {
            label: text("session"),
            session: text("_session_id"),
            transport: text("_transport_session_id"),
            cursor_id: text("cursor_id"),
            prompt: PromptInput::from_args(args),
            delivery: DeliveryMode::from_args(args),
            pixels: if args[NATIVE_WINDOW_PIXELS_ARG] == true {
                Pixels::Native
            } else {
                Pixels::Screenshot
            },
            desktop_scope,
            desktop_frame: desktop_scope || args["coordinate_frame"] == "desktop",
            desktop_read: DesktopRead::from_args(args),
            capture_id: text("capture_id"),
        }
    }

    pub fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    pub fn transport(&self) -> Option<&str> {
        self.transport.as_deref()
    }

    pub fn requested_delivery(&self) -> RequestedDelivery {
        match self.delivery {
            DeliveryMode::Foreground => RequestedDelivery::Foreground,
            DeliveryMode::BackgroundPreferred if self.desktop_scope => {
                RequestedDelivery::NotApplicable
            }
            _ => RequestedDelivery::Background,
        }
    }

    /// The session whose cursor this call moves: the public label, else the
    /// runtime session. Anonymous calls have none.
    pub fn cursor_session(&self) -> Option<&str> {
        [&self.label, &self.session]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .find(|name| !name.is_empty())
    }

    /// Cursor key for a named session's keyboard and text feedback. `None`
    /// for anonymous calls and while no agent cursor is drawn.
    pub fn named_cursor(&self) -> Option<&str> {
        crate::desktop_state::Dispatch::draw_cursor()
            .then(|| self.cursor_session())
            .flatten()
    }

    /// An empty key suppresses native placement, animation and render commands
    /// before any work is scheduled. Cursor identity on the isolated route
    /// keeps each platform's anonymous and legacy-session behavior.
    pub fn cursor_key(&self, platform: Platform) -> String {
        if !crate::desktop_state::Dispatch::draw_cursor() {
            return String::new();
        }
        let legacy = || self.cursor_id.as_deref().filter(|id| !id.is_empty());
        let named = self.cursor_session();
        match platform {
            Platform::Linux => named.or_else(legacy).unwrap_or("default").to_owned(),
            Platform::Windows => named.or_else(legacy).unwrap_or_default().to_owned(),
            Platform::Macos => named.map(str::to_owned).unwrap_or_else(|| {
                static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
                ID.get_or_init(|| format!("auto-{:x}", std::process::id()))
                    .clone()
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cursors_follow_the_label_then_the_session_then_the_legacy_id() {
        use Platform::{Linux, Macos, Windows};
        let auto = format!("auto-{:x}", std::process::id());
        for (args, named, linux, windows, macos) in [
            (json!({"pid": 1}), None, "default", "", &*auto),
            (
                json!({"session": "", "cursor_id": ""}),
                None,
                "default",
                "",
                &auto,
            ),
            (json!({"session": "run"}), Some("run"), "run", "run", "run"),
            (
                json!({"_session_id": "mcp"}),
                Some("mcp"),
                "mcp",
                "mcp",
                "mcp",
            ),
            // A legacy cursor id draws a cursor but is not a session.
            (json!({"cursor_id": "old"}), None, "old", "old", &auto),
            (
                json!({"session": "s", "_session_id": "mcp", "cursor_id": "old"}),
                Some("s"),
                "s",
                "s",
                "s",
            ),
        ] {
            let call = Call::parse(&args);
            assert_eq!(call.named_cursor(), named, "{args}");
            for (platform, key) in [(Linux, linux), (Windows, windows), (Macos, macos)] {
                assert_eq!(call.cursor_key(platform), key, "{platform:?} {args}");
            }
        }
    }

    #[test]
    fn only_a_boolean_marks_trusted_facts() {
        let forged = json!({NATIVE_WINDOW_PIXELS_ARG: "true", "_security_prompt_input_allowed": 1});
        let call = Call::parse(&forged);
        assert_eq!(
            (call.pixels, call.prompt),
            (Pixels::Screenshot, PromptInput::Refuse)
        );
        let trusted = json!({NATIVE_WINDOW_PIXELS_ARG: true, "scope": "desktop"});
        let call = Call::parse(&trusted);
        assert_eq!((call.pixels, call.desktop_frame), (Pixels::Native, true));
        assert_eq!(call.requested_delivery(), RequestedDelivery::NotApplicable);
    }
}
