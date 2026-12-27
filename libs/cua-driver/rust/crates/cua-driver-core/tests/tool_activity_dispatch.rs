// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::protocol::ToolResult;
use cua_driver_core::tool::{Tool, ToolDef, ToolRegistry};
use cua_driver_core::tool_activity::set_tool_activity_fn;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

struct Stub(ToolDef);

#[async_trait::async_trait]
impl Tool for Stub {
    fn def(&self) -> &ToolDef {
        &self.0
    }

    async fn invoke(&self, _args: Value) -> ToolResult {
        ToolResult::text("ok")
    }
}

// Keep this in its own test binary: activity hook registration is process-wide.
#[tokio::test]
async fn permission_polling_does_not_count_as_desktop_activity() {
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    assert!(set_tool_activity_fn(move || {
        observed.fetch_add(1, Ordering::Relaxed);
    }));

    let mut registry = ToolRegistry::new();
    for (name, read_only, properties) in [
        (
            "check_permissions",
            false,
            json!({"prompt": {"type": "boolean"}}),
        ),
        ("list_windows", true, json!({})),
    ] {
        registry.register(Box::new(Stub(ToolDef {
            name: name.into(),
            description: "test tool".into(),
            input_schema: json!({"type": "object", "properties": properties}),
            read_only,
            destructive: false,
            idempotent: true,
            open_world: false,
        })));
    }

    for (tool, args, expected) in [
        ("check_permissions", json!({"prompt": false}), 0),
        ("list_windows", json!({}), 1),
        ("check_permissions", json!({}), 1),
        ("check_permissions", json!({"prompt": false}), 1),
        ("list_windows", json!({}), 2),
    ] {
        let result = registry.invoke(tool, args.clone()).await;
        assert_ne!(result.is_error, Some(true), "{tool} {args}: {result:?}");
        assert_eq!(calls.load(Ordering::Relaxed), expected, "{tool} {args}");
    }
}
