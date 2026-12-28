// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Separate binary because `set_tool_activity_fn` registers once per process.

use cua_driver_core::{
    protocol::ToolResult,
    tool_activity::set_tool_activity_fn,
    wire::{ToolDef, Wire},
};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};

static ACTIVITY: AtomicUsize = AtomicUsize::new(0);

#[tokio::test]
async fn ending_a_session_is_not_agent_activity() {
    assert!(set_tool_activity_fn(|| {
        ACTIVITY.fetch_add(1, Ordering::Relaxed);
    }));
    let mut registry = Wire::new();
    registry.register_session_tools();
    registry.register_handler(
        ToolDef {
            name: "list_windows".into(),
            description: "test tool".into(),
            input_schema: json!({"type": "object", "properties": {}}),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        |_args| async move { ToolResult::text("ok") },
    );

    for (tool, args, expected) in [
        ("end_session", json!({"session": "never-used"}), 0),
        ("list_windows", json!({}), 1),
        ("end_session", json!({"session": "never-used"}), 1),
    ] {
        let result = registry.invoke(tool, args).await;
        assert_ne!(result.is_error, Some(true), "{tool}: {result:?}");
        assert_eq!(ACTIVITY.load(Ordering::Relaxed), expected, "after {tool}");
    }
}
