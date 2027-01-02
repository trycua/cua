// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One call's evidence survives dropping the in-flight future. Never copy
//! arguments, app text or pixels into the timeline. A successful receipt
//! means the SDK returned OK, not that the app achieved the intended effect.

use super::{program::Action, text, transport::Encoded, Camera, View};
use cua_driver_contract::{ActionCommit, ActionEffect, ActionEvidenceKind, ActionResult};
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
    pub images: Vec<Encoded>,
    pub progress: Option<mpsc::Sender<(usize, bool)>>,
    pub failed: bool,
    requested: usize,
    start: Instant,
    steps: Vec<Step>,
    unconfirmed: bool,
    window_change_ms: Option<u64>,
    pub history: Option<Value>,
    /// What `apps` listed, as data beside the text.
    pub apps: Option<Value>,
    error: Option<Value>,
}

impl Journal {
    pub fn new(requested: usize) -> Self {
        Self {
            requested,
            progress: None,
            content: vec![],
            images: vec![],
            failed: false,
            start: Instant::now(),
            steps: vec![],
            unconfirmed: false,
            window_change_ms: None,
            history: None,
            apps: None,
            error: None,
        }
    }

    pub fn push(&mut self, message: impl AsRef<str>) {
        self.content.push(text(message));
    }

    /// Keep binary output separate from the JSON until the connection
    /// chooses inline MCP data or a shared-ring descriptor.
    pub fn image(&mut self, image: Encoded) {
        self.content
            .push(json!({"type":"image", "mimeType":image.encoding.mime_type()}));
        self.images.push(image);
    }

    /// Keep each picture's place, for a client that takes no images.
    pub fn withhold_images(&mut self) {
        self.images.clear();
        for item in &mut self.content {
            if item["type"] == "image" {
                *item = text("[picture left out: this client takes text only]");
            }
        }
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

    pub fn begin(&mut self, action: &Action) {
        self.begin_step(action.name());
    }

    pub fn begin_step(&mut self, action: &'static str) {
        self.steps.push(Step {
            action,
            start_ms: self.elapsed(),
            end_ms: None,
            ok: None,
        });
    }

    /// Fail with a code a client can switch on. The first one is reported.
    pub fn refuse(&mut self, code: &str, step: Option<usize>, message: impl AsRef<str>) {
        self.error
            .get_or_insert_with(|| json!({"code":code,"step":step}));
        self.fail(message);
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

    /// Only the typed SDK result can confirm an effect. In particular, a
    /// successful run_steps envelope alone says nothing about readback.
    pub fn action(&mut self, action: &Action, result: Option<&ActionResult>, step: &Value) {
        let commit = step["committed"].as_str().and_then(ActionCommit::from_wire);
        let (status, unconfirmed) = match (result.map(|r| r.effect), commit) {
            _ if matches!(action, Action::Expect(_)) => ("ok", false),
            (_, Some(ActionCommit::NotCommitted)) => ("sent (not committed)", true),
            (_, Some(ActionCommit::Unproven)) => ("sent (commit unproven)", true),
            (Some(ActionEffect::SuspectedNoop), _) => ("sent (possible no-op)", true),
            (Some(ActionEffect::Confirmed), Some(ActionCommit::Committed)) => {
                ("ok (committed)", false)
            }
            (Some(ActionEffect::Confirmed), _) => {
                if result
                    .and_then(|r| r.evidence.as_ref())
                    .is_some_and(|evidence| {
                        evidence
                            .iter()
                            .any(|e| e.kind == ActionEvidenceKind::ValueReadback)
                    })
                {
                    ("ok (read back)", false)
                } else {
                    ("ok", false)
                }
            }
            _ => ("sent", true),
        };
        self.unconfirmed |= unconfirmed;
        let row = action.row().map(|i| format!(" [{i}]")).unwrap_or_default();
        self.push(format!(
            "{}. {}{row} {status}",
            self.steps.len(),
            action.name()
        ));
    }

    pub fn completed_input(&self) -> bool {
        !self.failed
            && self.steps.len() == self.requested
            && self.steps.iter().all(|step| step.ok == Some(true))
            && self.steps.iter().any(|step| step.action != "expect")
    }

    /// `ready` is the app view this call ends with, and `desktop` the desktop
    /// view. At most one is there.
    pub fn finish(mut self, ready: Option<(&View, &Camera)>, desktop: Option<u64>) -> Value {
        let attempted = self.steps.len();
        let completed = self
            .steps
            .iter()
            .filter(|step| step.ok == Some(true))
            .count();
        let missing = self.steps.last().is_some_and(|step| step.ok.is_none());
        let unattempted = self.requested - attempted;
        if self.unconfirmed {
            let advice = if ready.is_some() || desktop.is_some() {
                "Sent = outcome unconfirmed. Check the attached view. Do not repeat one-time actions."
            } else {
                "Outcome unconfirmed. Do not repeat one-time actions."
            };
            self.content.insert(0, text(advice));
        }
        if self.failed && self.requested > 0 {
            let status = if attempted == 0 {
                "No actions sent.".to_owned()
            } else {
                let caution = if missing {
                    "Missing receipt. Last action may have run."
                } else {
                    "Check effects before retrying."
                };
                format!(
                    "{completed}/{} OK, {unattempted} unattempted. {caution}",
                    self.requested
                )
            };
            self.content.insert(0, text(status));
        }
        // Some clients replace all text blocks with structuredContent.
        // Keep receipts, control indices and image labels in content.
        let mut result = json!({"content":self.content,"isError":self.failed,
            "_meta":{"ai.cua/live":{
                "view":ready.map(|(v, _)| v.id).or(desktop), "window":ready.map(|(v, _)| v.window),
                "source":ready.map(|(_, c)| c.backend),
                "requested":self.requested, "attempted":attempted, "completed":completed,
                "unattempted":unattempted, "missing_receipt":missing,
                "timeline":{
                    "duration_ms":self.elapsed(), "steps":self.steps,
                    "window_change_ms":self.window_change_ms, "history":self.history
                }
            }}
        });
        if let Some(apps) = self.apps {
            result["_meta"]["ai.cua/apps"] = apps;
        }
        if let Some(error) = self.error {
            result["_meta"]["ai.cua/live"]["error"] = error;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_batch_keeps_the_first_error_and_skipped_step_count() {
        let mut log = Journal::new(3);
        log.begin_step("eval");
        log.receipt(true);
        log.begin_step("cdp");
        log.receipt(false);
        log.refuse("command_failed", Some(2), "denied");
        log.refuse("observe", None, "tab closed");
        let reply = log.finish(None, None);
        let meta = &reply["_meta"]["ai.cua/live"];
        assert_eq!(meta["unattempted"], 1);
        assert_eq!(meta["completed"], 1);
        assert_eq!(meta["error"], json!({"code":"command_failed","step":2}));
        assert_eq!(meta["timeline"]["steps"][1]["ok"], false);
    }

    #[test]
    fn receipts_use_typed_evidence_and_never_echo_platform_success_messages() {
        let readback: ActionResult = serde_json::from_value(json!({
            "effect":"confirmed", "route":"accessibility",
            "evidence":[{"kind":"value_readback","detail":"private value"}]
        }))
        .unwrap();
        let edit: Action =
            serde_json::from_value(json!({"set":{"row":0,"value":"private value"}})).unwrap();
        let mut log = Journal::new(5);
        for (result, verdict) in [
            (Some(&readback), None),
            (Some(&readback), Some("committed")),
            (Some(&readback), Some("not_committed")),
            (Some(&readback), Some("unproven")),
            (None, None),
        ] {
            log.begin(&edit);
            log.action(
                &edit,
                result,
                &json!({"message":"private value","committed":verdict}),
            );
            log.receipt(true);
        }
        assert_eq!(log.content[0]["text"], "1. set [0] ok (read back)");
        assert_eq!(log.content[1]["text"], "2. set [0] ok (committed)");
        assert_eq!(log.content[2]["text"], "3. set [0] sent (not committed)");
        assert_eq!(log.content[3]["text"], "4. set [0] sent (commit unproven)");
        assert_eq!(log.content[4]["text"], "5. set [0] sent");
        let reply = log.finish(None, None).to_string();
        assert!(!reply.contains("private value"));
        assert_eq!(reply.matches("Do not repeat").count(), 1);
        assert!(!reply.contains("attached view"));
    }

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
        let mut reply = journal.finish(None, None);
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
