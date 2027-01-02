// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a packed MCP connection may do with the whole display. Packed clients
//! can call registry tools the packed surface does not list, so the check is
//! here, where a forwarded call and each `run_steps` step both arrive.

use crate::{
    desktop_state::Dispatch,
    driver::Command,
    os::{Os, Refusal, RefusalCode},
    screen_lock::LockScope,
};
use std::future::Future;

/// Chosen by the host when it opens the connection. It is one more check, so
/// it can only narrow the daemon's policy, manifest and app exclusions. A call
/// outside [`DesktopGrant::scope`], such as one from the full registry, the
/// CLI or an SDK, is bound by those alone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DesktopGrant {
    /// `mcp --desktop`: see the whole display.
    pub desktop: bool,
    /// `mcp --foreground`: with `desktop`, also send input to it.
    pub foreground: bool,
}

impl DesktopGrant {
    /// Nothing is left for a daemon to refuse.
    pub(crate) fn is_full(self) -> bool {
        self.desktop && self.foreground
    }

    /// Run a client's call under this grant. Every nested dispatch inherits
    /// it, and a nested scope cannot widen it.
    pub fn scope<F: Future>(self, future: F) -> impl Future<Output = F::Output> {
        let mut dispatch = Dispatch::current();
        let outer = dispatch.desktop_grant.unwrap_or(self);
        dispatch.desktop_grant = Some(Self {
            desktop: self.desktop && outer.desktop,
            foreground: self.foreground && outer.foreground,
        });
        dispatch.scope(future)
    }

    /// Refuse a call that names the desktop before its coordinates are mapped,
    /// so the client hears about the grant and not about a missing screenshot.
    pub(crate) fn admit_scope(self, tool: &str, scope: LockScope) -> Result<(), Refusal> {
        let input =
            scope == LockScope::DesktopInput && crate::lanes::is_physical_desktop_action(tool);
        self.admit_use(tool, input)
    }

    /// Check the resolved command, which also shows that it has no recipient.
    pub(crate) fn admit<B: Os>(self, command: &Command<B>) -> Result<(), Refusal> {
        // Without a target, hover only moves the drawn agent cursor.
        let overlay = command.name == "hover" && command.target.scope != LockScope::DesktopInput;
        self.admit_use(&command.name, !overlay && command.acts_on_desktop())
    }

    fn admit_use(self, tool: &str, input: bool) -> Result<(), Refusal> {
        // A recording photographs the display for a turn without a window,
        // and its video always shows the whole display.
        let view = matches!(tool, "get_desktop_state" | "start_recording");
        if !(view || input) || self.desktop && (self.foreground || !input) {
            return Ok(());
        }
        let flags = if input {
            "--desktop and --foreground"
        } else {
            "--desktop"
        };
        Err(Refusal::new(
            RefusalCode::PermissionDenied,
            format!(
                "This {tool} call uses the whole display, which this packed MCP connection was \
                 not granted. Only the host can grant it, by starting `cua-driver mcp` with {flags}"
            ),
        )
        .reason(if self.desktop {
            "foreground_not_granted"
        } else {
            "desktop_not_granted"
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        protocol::ToolResult,
        restrictions::{PermissionMode, Restrictions},
        wire::{Operation, ToolDef, Wire},
    };
    use cua_driver_contract::Platform;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    const fn grant(desktop: bool, foreground: bool) -> DesktopGrant {
        DesktopGrant {
            desktop,
            foreground,
        }
    }
    const NEITHER: DesktopGrant = grant(false, false);
    const FOREGROUND: DesktopGrant = grant(false, true);
    const DESKTOP: DesktopGrant = grant(true, false);
    const BOTH: DesktopGrant = grant(true, true);

    /// Handlers that only note that a call reached them.
    fn wire() -> (Wire, Arc<Mutex<Vec<String>>>) {
        let reached = Arc::new(Mutex::new(Vec::new()));
        let mut wire = Wire::new();
        wire.mode = PermissionMode::Unrestricted;
        let recording = ToolDef {
            name: "start_recording".into(),
            description: "probe".into(),
            input_schema: json!({"type":"object","properties":{}}),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: false,
        };
        let native = [
            Operation::Desktop,
            Operation::Window,
            Operation::Click,
            Operation::Drag,
            Operation::PressKey,
            Operation::TypeText,
            Operation::Scroll,
            Operation::Hover,
        ]
        .map(|op| op.definition(Platform::Linux));
        for def in native.into_iter().chain([recording]) {
            let (name, log) = (def.name.clone(), reached.clone());
            wire.register_handler(def, move |_| {
                log.lock().unwrap().push(name.clone());
                async { ToolResult::text("ok") }
            });
        }
        (wire, reached)
    }

    fn desktop_input() -> [(&'static str, Value); 8] {
        let desktop = || json!({"kind":"desktop","display_id":"primary"});
        [
            ("click", json!({"target":desktop(),"x":1,"y":2})),
            ("click", json!({"scope":"desktop","x":1,"y":2})),
            ("hover", json!({"target":desktop(),"x":1,"y":2})),
            (
                "scroll",
                json!({"target":desktop(),"x":1,"y":2,"direction":"down"}),
            ),
            (
                "drag",
                json!({"target":desktop(),"from_x":1,"from_y":2,"to_x":3,"to_y":4}),
            ),
            ("press_key", json!({"target":desktop(),"key":"a"})),
            ("type_text", json!({"target":desktop(),"text":"a"})),
            // No recipient at all: the keys go to whatever holds the focus.
            ("press_key", json!({"key":"a"})),
        ]
    }

    async fn refused(wire: &Wire, grant: DesktopGrant, tool: &str, args: &Value, reason: &str) {
        let result = grant.scope(wire.invoke(tool, args.clone())).await;
        assert_eq!(result.is_error, Some(true), "{grant:?} {tool} {args}");
        let fields = result.structured_content.unwrap();
        assert_eq!(fields["code"], "permission_denied", "{tool} {fields}");
        assert_eq!(fields["effect"], "refused", "{tool} {fields}");
        assert_eq!(fields["reason"], reason, "{grant:?} {tool} {fields}");
        let message = fields["refusal"]["message"].as_str().unwrap();
        assert!(message.contains("--desktop"), "{message}");
        assert_eq!(
            message.contains("--foreground"),
            !matches!(tool, "get_desktop_state" | "start_recording"),
            "{message}"
        );
        // `run_steps` reports only this much of a failed step.
        assert!(message.chars().count() <= 300, "{message}");
    }

    #[tokio::test]
    async fn seeing_the_display_needs_only_the_desktop_grant() {
        let (wire, reached) = wire();
        for (tool, args) in [
            ("get_desktop_state", json!({})),
            ("get_desktop_state", json!({"metadata_only":"display"})),
            ("start_recording", json!({})),
        ] {
            for grant in [NEITHER, FOREGROUND] {
                refused(&wire, grant, tool, &args, "desktop_not_granted").await;
            }
            assert!(reached.lock().unwrap().is_empty(), "{tool}");
            for grant in [DESKTOP, BOTH] {
                grant.scope(wire.invoke(tool, args.clone())).await;
                assert_eq!(reached.lock().unwrap().pop().as_deref(), Some(tool));
            }
        }
    }

    #[tokio::test]
    async fn desktop_input_needs_both_grants() {
        let (wire, reached) = wire();
        for (tool, args) in desktop_input() {
            for (grant, reason) in [
                (NEITHER, "desktop_not_granted"),
                (FOREGROUND, "desktop_not_granted"),
                (DESKTOP, "foreground_not_granted"),
            ] {
                refused(&wire, grant, tool, &args, reason).await;
            }
            assert!(reached.lock().unwrap().is_empty(), "{tool} {args}");
            BOTH.scope(wire.invoke(tool, args.clone())).await;
            assert_eq!(
                reached.lock().unwrap().pop().as_deref(),
                Some(tool),
                "{args}"
            );
        }
    }

    #[tokio::test]
    async fn window_calls_and_the_drawn_cursor_need_no_grant() {
        let (wire, reached) = wire();
        for (tool, args) in [
            ("get_window_state", json!({"pid":8_675_460,"window_id":9})),
            (
                "click",
                json!({"target":{"kind":"window","pid":8_675_460,"window_id":9},"x":1,"y":2}),
            ),
            ("press_key", json!({"pid":8_675_460,"key":"a"})),
            ("hover", json!({"x":1,"y":2})),
        ] {
            NEITHER.scope(wire.invoke(tool, args)).await;
            assert_eq!(reached.lock().unwrap().pop().as_deref(), Some(tool));
        }
    }

    #[tokio::test]
    async fn a_call_outside_a_packed_connection_has_no_grant_to_satisfy() {
        let (wire, reached) = wire();
        for (tool, args) in desktop_input()
            .into_iter()
            .chain([("get_desktop_state", json!({}))])
        {
            wire.invoke(tool, args.clone()).await;
            assert_eq!(
                reached.lock().unwrap().pop().as_deref(),
                Some(tool),
                "{args}"
            );
        }
    }

    #[tokio::test]
    async fn a_nested_scope_cannot_widen_the_grant() {
        let (wire, reached) = wire();
        let result = NEITHER
            .scope(async {
                BOTH.scope(wire.invoke("get_desktop_state", json!({})))
                    .await
            })
            .await;
        assert_eq!(result.is_error, Some(true));
        assert!(reached.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_grant_never_overrules_policy_or_exclusions() {
        for (source, tool, args) in [
            (
                "deny: {tools: [get_desktop_state]}",
                "get_desktop_state",
                json!({}),
            ),
            (
                "excluded_apps: {password_managers: true}",
                "get_desktop_state",
                json!({}),
            ),
            (
                "excluded_apps: {password_managers: true}",
                "click",
                json!({"scope":"desktop","x":1,"y":2}),
            ),
        ] {
            let (mut wire, reached) = wire();
            wire.narrow(&Restrictions::parse(source).unwrap());
            let result = BOTH.scope(wire.invoke(tool, args)).await;
            assert_eq!(result.is_error, Some(true), "{source} {tool}");
            assert!(reached.lock().unwrap().is_empty(), "{source} {tool}");
        }
    }
}
