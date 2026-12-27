// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The answer of `bring_to_front`.

use super::answer;
use crate::{
    os_backend::{Activation, Effect, Refusal, RefusalCode},
    protocol::ToolResult,
};
use serde_json::json;

pub(crate) fn activation(done: Activation) -> ToolResult {
    let what = match done.window {
        Some(window) => format!("window {window} of pid {}", done.pid),
        None => format!("pid {}", done.pid),
    };
    let mut facts = json!({
        "status": if done.landed { "activated" } else { "failed" },
        "activated": done.landed,
        "path": done.path,
        "request_accepted": done.accepted,
        "pid": done.pid,
        "window_id": done.window,
        "previous_window_id": done.previous,
        "front_window_id": done.now,
        "unminimized": done.restored,
        "exact_window_effect": {"verified": done.landed && done.window.is_some()},
    });
    if done.landed {
        let restored = if done.restored {
            " It was minimized and has been restored."
        } else {
            ""
        };
        let note = done.note.map(|note| format!(" {note}")).unwrap_or_default();
        return answer(
            format!("✅ Brought {what} to the front.{restored}{note}"),
            facts,
        );
    }
    let mut detail = format!("{what} did not come to the front");
    if !done.unmet.is_empty() {
        detail.push_str(&format!(" ({} not met)", done.unmet.join(", ")));
        facts["failing_predicates"] = json!(done.unmet);
    }
    let refusal = Refusal::new(RefusalCode::ForegroundUnavailable, detail)
        .effect(Effect::Failed)
        .reason("not_in_front")
        .target(done.pid, done.window);
    let mut result = ToolResult::from(match done.note {
        Some(note) => refusal.beside(note),
        None => refusal,
    });
    if let Some(published) = &mut result.structured_content {
        for (key, fact) in facts.as_object_mut().into_iter().flatten() {
            published[key] = fact.take();
        }
    }
    result
}
