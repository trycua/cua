// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One call's evidence survives dropping the in-flight future. Never copy
//! arguments, app text or pixels into the timeline. A successful receipt
//! means the SDK returned OK, not that the app achieved the intended effect.

use super::{program::Action, text, Camera, View};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::{sync::mpsc, time::Instant};

#[derive(Serialize)]
struct Step {
    action: &'static str,
    start_ms: u64,
    end_ms: Option<u64>,
    ok: Option<bool>,
}

pub(super) struct Journal {
    pub content: Vec<Value>,
    pub progress: Option<mpsc::Sender<(usize, bool)>>,
    pub failed: bool,
    requested: usize,
    start: Instant,
    steps: Vec<Step>,
    window_change_ms: Option<u64>,
    pub history: Option<Value>,
}

impl Journal {
    pub fn new(requested: usize) -> Self {
        Self {
            requested,
            progress: None,
            content: vec![],
            failed: false,
            start: Instant::now(),
            steps: vec![],
            window_change_ms: None,
            history: None,
        }
    }

    pub fn push(&mut self, message: impl AsRef<str>) {
        self.content.push(text(message));
    }

    pub fn fail(&mut self, message: impl AsRef<str>) {
        self.failed = true;
        self.push(message);
    }

    fn elapsed(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    // Previews can have arrived while the model was thinking. Use a
    // signed offset so those reads don't look like action consequences.
    pub fn offset(&self, at: Instant) -> i64 {
        if at < self.start {
            -((self.start - at).as_millis() as i64)
        } else {
            (at - self.start).as_millis() as i64
        }
    }

    pub fn windows_changed(&mut self) {
        if self.window_change_ms.is_none() {
            self.window_change_ms = Some(self.elapsed());
        }
    }

    #[cfg(feature = "experimental-realtime")]
    pub fn extend(&mut self) {
        self.requested += 1;
    }

    pub fn begin(&mut self, action: &Action) {
        self.steps.push(Step {
            action: action.name(),
            start_ms: self.elapsed(),
            end_ms: None,
            ok: None,
        });
    }

    pub fn receipt(&mut self, ok: bool) {
        let end = self.elapsed();
        let step = self.steps.last_mut().expect("dispatch before receipt");
        step.end_ms = Some(end);
        step.ok = Some(ok);
        self.failed |= !ok;
        if let Some(tx) = &self.progress {
            let _ = tx.try_send((self.steps.len(), ok));
        }
    }

    pub fn finish(mut self, ready: Option<(&View, &Camera)>) -> Value {
        let attempted = self.steps.len();
        let completed = self
            .steps
            .iter()
            .filter(|step| step.ok == Some(true))
            .count();
        let missing = self.steps.last().is_some_and(|step| step.ok.is_none());
        let unattempted = self.requested - attempted;
        if self.failed && self.requested > 0 {
            let status = if missing {
                "Last dispatch has no reliable receipt and may have run."
            } else if completed < attempted {
                "Check the failed step's receipt before retrying."
            } else if completed == 0 {
                "No actions sent."
            } else {
                "Check earlier effects before retrying."
            };
            self.content.insert(
                0,
                text(format!(
                    "{completed} of {} steps returned OK, {unattempted} unattempted. {status}",
                    self.requested
                )),
            );
        }
        // Some clients replace all text blocks with structuredContent.
        // Keep receipts, control indices and image labels in content.
        json!({"content":self.content,"isError":self.failed,
            "_meta":{"ai.cua/live":{
                "view":ready.map(|(v, _)| v.id), "window":ready.map(|(v, _)| v.window),
                "source":ready.map(|(_, c)| c.backend),
                "requested":self.requested, "attempted":attempted, "completed":completed,
                "unattempted":unattempted, "missing_receipt":missing,
                "timeline":{
                    "duration_ms":self.elapsed(), "steps":self.steps,
                    "window_change_ms":self.window_change_ms, "history":self.history
                }
            }}
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_after_dispatch_keeps_receipts_and_separates_unknown_from_unsent() {
        let mut journal = Journal::new(4);
        let before = journal.start - std::time::Duration::from_millis(500);
        assert_eq!(journal.offset(before), -500);
        journal.begin(&Action::Key("tab".into()));
        journal.push("Action 1: recorded");
        journal.receipt(true);
        journal.begin(&Action::Expect("sensitive value".into()));
        journal.fail("connection closed");
        let mut reply = journal.finish(None);
        assert_eq!(reply["isError"], true);
        assert_eq!(reply["content"][1]["text"], "Action 1: recorded");
        assert_eq!(reply["content"][2]["text"], "connection closed");
        let info = &mut reply["_meta"]["ai.cua/live"];
        let timeline = info.as_object_mut().unwrap().remove("timeline").unwrap();
        assert_eq!(
            *info,
            json!({
                "requested":4, "attempted":2, "completed":1, "unattempted":2,
                "missing_receipt":true, "view":null, "window":null, "source":null
            })
        );
        let steps = timeline["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0]["ok"], true);
        assert_eq!(steps[1]["action"], "expect");
        assert_eq!(steps[1]["end_ms"], Value::Null);
        assert_eq!(steps[1]["ok"], Value::Null);
        assert!(!timeline.to_string().contains("sensitive value"));
        assert!(reply.get("structuredContent").is_none());
    }
}
