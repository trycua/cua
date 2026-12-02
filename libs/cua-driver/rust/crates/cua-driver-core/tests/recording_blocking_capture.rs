// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Recording captures a turn's before and after state with synchronous
//! platform hooks (screenshot, accessibility walk) that can take seconds. A
//! recorded action must not park the async worker that dispatches it, or every
//! socket and timer of the daemon stalls with it (CUA-4943).
//!
//! The hooks are process-global, so this file runs in its own test binary.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use cua_driver_core::protocol::ToolResult;
use cua_driver_core::recording::set_screenshot_fn;
use cua_driver_core::tool::{Tool, ToolDef, ToolRegistry};
use serde_json::{json, Value};

const SLOW_CAPTURE: Duration = Duration::from_millis(800);

struct FakeClick {
    def: ToolDef,
}

#[async_trait]
impl Tool for FakeClick {
    fn def(&self) -> &ToolDef {
        &self.def
    }

    async fn invoke(&self, _args: Value) -> ToolResult {
        ToolResult::text("✅ Posted click (background CGEvent; not driver-verified).")
    }
}

/// Longest gap between ticks of a 10 ms timer task while one recorded action
/// runs on the runtime's only worker.
async fn longest_timer_gap_during_recorded_action() -> Duration {
    let png = cua_driver_core::image_utils::encode_rgba_to_png(&[255; 16], 2, 2).unwrap();
    set_screenshot_fn(move |_, _| {
        std::thread::sleep(SLOW_CAPTURE);
        Some(png.clone())
    });
    let directory = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new();
    registry.register(Box::new(FakeClick {
        def: ToolDef {
            name: "click".into(),
            description: "fake click".into(),
            input_schema: json!({"type": "object"}),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: false,
        },
    }));
    registry
        .recording
        .start_with_state_budget(directory.path().to_str().unwrap(), false, None, None)
        .unwrap();
    let registry = Arc::new(registry);

    let ticker = tokio::spawn(async {
        let mut longest = Duration::ZERO;
        let mut last = Instant::now();
        for _ in 0..200 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            longest = longest.max(last.elapsed());
            last = Instant::now();
        }
        longest
    });
    let action = tokio::spawn({
        let registry = registry.clone();
        async move {
            registry
                .invoke(
                    "click",
                    json!({"pid": 4201, "window_id": 7, "x": 1, "y": 1}),
                )
                .await
        }
    });
    let result = action.await.unwrap();
    assert_ne!(result.is_error, Some(true));
    ticker.await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_recorded_action_keeps_the_runtime_running_during_slow_captures() {
    let longest = longest_timer_gap_during_recorded_action().await;
    assert!(
        longest < Duration::from_millis(400),
        "timers stalled for {longest:?} while recording captured a turn"
    );
}
