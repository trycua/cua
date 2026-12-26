// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which part of an AT-SPI text is read back after `type_text`, and what the
//! verdict of [`cua_driver_core::typed_text`] tells the caller.
//!
//! Kept free of AT-SPI, X11, and `/proc` I/O so every `ActionResult` contract
//! invariant is unit-tested on every host, not only on Linux.

use std::time::Duration;

use cua_driver_core::typed_text::ReadbackVerdict;

use cua_driver_core::protocol::ToolResult;
use serde_json::{json, Value};

/// Maximum time to re-read an element after an accepted AT-SPI write when the
/// first read does not yet reflect it (for example Firefox/Gecko e10s, where
/// `EditableText.InsertText` returns before the content process posts the
/// updated text back). Synchronous toolkits return on the first read with no
/// sleep.
pub(crate) const READBACK_SETTLE_BUDGET: Duration = Duration::from_millis(200);

/// Delay between consecutive read-back probes while waiting for an async
/// AT-SPI write to appear.
pub(crate) const READBACK_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Maximum characters included in a human-facing read-back snippet.
const READBACK_SNIPPET_CHARS: usize = 200;

/// Context describing an AT-SPI `type_text` call when formatting its outcome.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AxTypeContext<'a> {
    pub chromium_embedder: bool,
    pub element_index: Option<usize>,
    pub text_len: usize,
    pub route: &'a str,
    pub foreground: bool,
}

/// Choose the `[start, end)` range to read from a `count`-unit `Text` object,
/// returning `(start, end, truncated)`.
///
/// When `count <= cap`, the whole text is read (`truncated = false`). For a
/// longer buffer, terminals read the tail, non-terminals with a non-negative
/// caret read a `cap`-unit window centered on the caret, and non-terminals
/// without a caret fall back to the tail.
pub(crate) fn readback_text_range(
    count: i32,
    caret: Option<i32>,
    terminal: bool,
    cap: i32,
) -> (i32, i32, bool) {
    let count = count.max(0);
    let cap = cap.max(0);
    if count <= cap {
        return (0, count, false);
    }
    if terminal {
        return (count - cap, count, true);
    }
    let start = match caret.filter(|&offset| offset >= 0) {
        Some(offset) => {
            let clamped = offset.min(count);
            (clamped - cap / 2).clamp(0, count - cap)
        }
        None => count - cap,
    };
    (start, start + cap, true)
}

/// Structured payload for a `type_text` response. Keeps the legacy
/// `path`/`characters`/`verified` fields for back-compat and adds the cross-tool
/// `effect` tri-state. Without a confirming read-back, `type_text` reports
/// `"unverifiable"` (the caller confirms through a separate observation). No
/// escalation is attached to a successful-but-unverified delivery: the public
/// projection renders a foreground escalation on `unverifiable` as
/// `delivery_failed`, which caused models to re-type text that had already
/// landed. Refusals and `suspected_noop` carry their own escalation.
pub(crate) fn type_text_structured(path: &str, characters: usize, verified: bool) -> Value {
    json!({
        "path": path,
        "characters": characters,
        "verified": verified,
        "effect": if verified { "confirmed" } else { "unverifiable" },
    })
}

/// Structured payload for the Electron/Chromium AX-echo case: the AT-SPI
/// `insertText` rung returned success on a Chromium embedder, but on those
/// surfaces the a11y bridge can accept and echo the write while the renderer
/// never observes it — so a `path == "ax"` confirm is a shim echo, not ground
/// truth. Mirrors macOS `type_text`'s `ax_echo_surface` branch.
fn type_text_structured_electron(text_len: usize) -> Value {
    json!({
        "path": "ax",
        "characters": text_len,
        "verified": false,
        "effect": "unverifiable",
        "escalation": {
            "recommended": "px",
            "reason": "Electron/web surface — the AX write was echoed but the \
                       renderer may not have observed it. Confirm via the screenshot; \
                       if it didn't land, re-type with the element px action (pass x,y \
                       to pixel-focus the field, then type)."
        }
    })
}

/// Build the `ToolResult` for an accepted AT-SPI `EditableText` write from its
/// read-back `verdict`.
///
/// The primary text block carries the full outcome (including any mismatch),
/// because the public `ActionResult` projection copies only the first text
/// block into `summary`. A mismatch is reported as `effect: "suspected_noop"`
/// (with `value_readback` evidence and a `foreground` escalation when not
/// already in foreground mode), never as a plain `"Typed N character(s)"` and
/// never as `"refused"` (the write was dispatched and must not be replayed
/// blindly).
pub(crate) fn type_text_verdict_result(
    ctx: AxTypeContext<'_>,
    verdict: ReadbackVerdict,
) -> ToolResult {
    let AxTypeContext {
        chromium_embedder,
        element_index,
        text_len,
        route,
        foreground,
    } = ctx;
    if chromium_embedder {
        return ToolResult::text(format!(
            "📨 Sent (unverified) {text_len} character(s) ({route}). — Electron/web \
             surface: the AX layer accepts and echoes the write but the renderer may \
             not have observed it, so the driver cannot confirm via AX. Verify via the \
             screenshot; if it didn't land, re-type with the px form (pass x,y to \
             pixel-focus the field)."
        ))
        .with_structured(type_text_structured_electron(text_len));
    }
    let target_label = match element_index {
        Some(idx) => format!("element [{idx}]"),
        None => "the target element".to_owned(),
    };
    match verdict {
        ReadbackVerdict::Confirmed { seen } => {
            let shown: String = seen.chars().take(READBACK_SNIPPET_CHARS).collect();
            let message = match element_index {
                Some(idx) => format!(
                    "Typed {text_len} character(s) into element [{idx}] ({route}); it reads back '{shown}'."
                ),
                None => format!("Typed {text_len} character(s) ({route}); it reads back '{shown}'."),
            };
            ToolResult::text(message).with_structured(json!({
                "path": "ax",
                "characters": text_len,
                "verified": true,
                "effect": "confirmed",
                "readback": shown,
                "evidence": [{
                    "kind": "value_readback",
                    "detail": format!("{target_label} reads back the typed text"),
                }],
            }))
        }
        ReadbackVerdict::Mismatch { seen, unchanged } => {
            let shown: String = seen.chars().take(READBACK_SNIPPET_CHARS).collect();
            let detail = if unchanged {
                format!("{target_label} stayed unchanged ('{shown}') after the write")
            } else {
                format!(
                    "{target_label} reads back '{shown}', which does not contain the typed text"
                )
            };
            let retry_hint = if foreground {
                "Confirm with get_window_state before retrying."
            } else {
                "Confirm with get_window_state before retrying; if it did not land, retry with delivery_mode:\"foreground\"."
            };
            let message = format!(
                "AT-SPI accepted {text_len} character(s) ({route}), but {detail}. {retry_hint}"
            );
            let mut structured = json!({
                "path": "ax",
                "characters": text_len,
                "verified": false,
                "effect": "suspected_noop",
                "readback": shown,
                "evidence": [{
                    "kind": "value_readback",
                    "detail": detail,
                }],
            });
            if !foreground {
                structured["escalation"] = json!({
                    "recommended": "foreground",
                    "reason": "AT-SPI accepted the write, but read-back did not confirm it; \
                               check get_window_state and retry with delivery_mode:\"foreground\" \
                               if the text did not land."
                });
            }
            ToolResult::text(message).with_structured(structured)
        }
        ReadbackVerdict::Unverifiable => ToolResult::text(format!(
            "Sent (unverified) {text_len} character(s) ({route}); the element value could not \
             be read back. Confirm with get_window_state before retrying."
        ))
        .with_structured(type_text_structured("ax", text_len, false)),
    }
}

/// Build the `ToolResult` for a foreground key-event `type_text` call on KWin
/// from its post-send AT-SPI read-back `verdict`.
///
/// Mirrors [`type_text_verdict_result`] while keeping `path: "key_events"` so
/// the action record stays on the global-input route and omitting a redundant
/// `foreground` escalation.
pub(crate) fn type_text_key_events_verdict_result(
    text_len: usize,
    via: &str,
    verdict: ReadbackVerdict,
) -> ToolResult {
    match verdict {
        ReadbackVerdict::Confirmed { seen } => {
            let shown: String = seen.chars().take(READBACK_SNIPPET_CHARS).collect();
            ToolResult::text(format!(
                "Typed {text_len} character(s){via}; it reads back '{shown}'."
            ))
            .with_structured(json!({
                "path": "key_events",
                "characters": text_len,
                "verified": true,
                "effect": "confirmed",
                "readback": shown,
                "evidence": [{
                    "kind": "value_readback",
                    "detail": "the focused editable reads back the typed text",
                }],
            }))
        }
        ReadbackVerdict::Mismatch { seen, unchanged } => {
            let shown: String = seen.chars().take(READBACK_SNIPPET_CHARS).collect();
            let detail = if unchanged {
                format!("the focused editable stayed unchanged ('{shown}') after typing")
            } else {
                format!(
                    "the focused editable reads back '{shown}', which does not contain the typed text"
                )
            };
            ToolResult::text(format!(
                "Sent {text_len} character(s){via}, but {detail}. Confirm with get_window_state \
                 before retrying."
            ))
            .with_structured(json!({
                "path": "key_events",
                "characters": text_len,
                "verified": false,
                "effect": "suspected_noop",
                "readback": shown,
                "evidence": [{
                    "kind": "value_readback",
                    "detail": detail,
                }],
            }))
        }
        ReadbackVerdict::Unverifiable => ToolResult::text(format!(
            "Sent (unverified) {text_len} character(s){via}; the target value could not be \
             read back. Confirm with get_window_state before retrying."
        ))
        .with_structured(type_text_structured("key_events", text_len, false)),
    }
}

#[cfg(test)]
mod tests {
    use cua_driver_contract::{
        ActionEffect, ActionEscalationReason, ActionEscalationTarget, ActionEvidenceKind,
    };
    use cua_driver_core::action_record::ActionExecutionRecord;
    use cua_driver_core::protocol::Content;
    use cua_driver_core::recovery_hint::{annotate, Seed};

    use super::*;

    fn first_text(result: &ToolResult) -> &str {
        result
            .content
            .iter()
            .find_map(|block| match block {
                Content::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .expect("result has text content")
    }

    fn base_ctx(element_index: Option<usize>, text_len: usize, route: &str) -> AxTypeContext<'_> {
        AxTypeContext {
            chromium_embedder: false,
            element_index,
            text_len,
            route,
            foreground: false,
        }
    }

    #[test]
    fn readback_text_range_covers_full_terminal_and_caret_windows() {
        assert_eq!(readback_text_range(-5, None, false, 100), (0, 0, false));
        assert_eq!(readback_text_range(0, None, false, 100), (0, 0, false));
        assert_eq!(
            readback_text_range(50, Some(10), false, 100),
            (0, 50, false)
        );
        assert_eq!(readback_text_range(100, None, false, 100), (0, 100, false));
        // Terminal always reads the tail.
        assert_eq!(
            readback_text_range(10_000, Some(5), true, 4096),
            (5904, 10_000, true)
        );
        // Non-terminal centers around caret, clamped to [0, count].
        assert_eq!(
            readback_text_range(10_000, Some(5000), false, 4096),
            (2952, 7048, true)
        );
        assert_eq!(
            readback_text_range(10_000, Some(10), false, 4096),
            (0, 4096, true)
        );
        assert_eq!(
            readback_text_range(10_000, Some(9995), false, 4096),
            (5904, 10_000, true)
        );
        assert_eq!(
            readback_text_range(10_000, Some(99_999), false, 4096),
            (5904, 10_000, true)
        );
        // Missing or negative caret reads the tail without overflowing.
        assert_eq!(
            readback_text_range(10_000, None, false, 4096),
            (5904, 10_000, true)
        );
        assert_eq!(
            readback_text_range(10_000, Some(-1), false, 4096),
            (5904, 10_000, true)
        );
        assert_eq!(
            readback_text_range(i32::MAX, Some(i32::MAX), false, 4096),
            (i32::MAX - 4096, i32::MAX, true)
        );
    }

    #[test]
    fn mismatch_reports_suspected_noop_and_never_claims_typed_in_primary_text() {
        let mut result = type_text_verdict_result(
            base_ctx(None, 12, "via AT-SPI"),
            ReadbackVerdict::Mismatch {
                seen: String::new(),
                unchanged: true,
            },
        );
        assert_ne!(result.is_error, Some(true));
        let text = first_text(&result).to_owned();
        assert!(!text.contains("Typed 12 character(s)"), "{text}");
        assert!(text.contains("stayed unchanged ('')"), "{text}");
        assert!(text.contains("delivery_mode:\"foreground\""), "{text}");

        let structured = result.structured_content.as_ref().unwrap();
        assert_eq!(structured["effect"], "suspected_noop");
        assert_eq!(structured["verified"], false);
        assert_eq!(structured["readback"], "");
        assert_eq!(structured["evidence"][0]["kind"], "value_readback");
        assert_eq!(structured["escalation"]["recommended"], "foreground");

        // Verify the closed public ActionResult projection and recovery hint.
        let args = json!({"pid": 123, "window_id": 456, "text": "hello world!"});
        let record = ActionExecutionRecord::from_legacy("type_text", &args, structured)
            .expect("suspected_noop should normalize to ActionExecutionRecord");
        let mut public = record.public_result().expect("valid public projection");
        public.summary = Some(text.clone());
        public
            .validate_invariants()
            .expect("public invariants hold");
        assert_eq!(public.effect, ActionEffect::SuspectedNoop);
        let escalation = public
            .escalation
            .as_ref()
            .expect("foreground escalation present");
        assert_eq!(escalation.target, ActionEscalationTarget::Foreground);
        assert_eq!(escalation.reason, ActionEscalationReason::SuspectedNoop);
        assert_eq!(
            public.evidence.as_ref().unwrap()[0].kind,
            ActionEvidenceKind::ValueReadback
        );
        let projected = serde_json::to_value(&public).unwrap();
        cua_driver_contract::validate_success_output("type_text", projected.clone())
            .expect("matches type_text output schema");
        result.structured_content = Some(projected);
        annotate("type_text", &Seed::from_args(&args), &mut result);
        let hint = result.structured_content.as_ref().unwrap()["hint"]
            .as_str()
            .expect("recovery hint attached");
        assert!(!hint.contains("not read back"), "{hint}");
        assert_eq!(
            result.structured_content.as_ref().unwrap()["next_call"]["tool"],
            "get_window_state"
        );
    }

    #[test]
    fn confirmed_unverifiable_foreground_and_chromium_results_match_contract() {
        // Confirmed targeted insert.
        let confirmed = type_text_verdict_result(
            base_ctx(Some(3), 3, "via targeted AT-SPI"),
            ReadbackVerdict::Confirmed {
                seen: "-40.0".into(),
            },
        );
        assert!(first_text(&confirmed).contains("Typed 3 character(s) into element [3]"));
        let s = confirmed.structured_content.unwrap();
        assert_eq!(s["effect"], "confirmed");
        assert_eq!(s["verified"], true);
        assert_eq!(s["evidence"][0]["kind"], "value_readback");
        let record = ActionExecutionRecord::from_legacy("type_text", &json!({"text": "-40"}), &s)
            .expect("confirmed record");
        assert_eq!(
            record.public_result().unwrap().effect,
            ActionEffect::Confirmed
        );

        // Foreground mismatch omits the foreground escalation.
        let fg_mismatch = type_text_verdict_result(
            AxTypeContext {
                chromium_embedder: false,
                element_index: Some(2),
                text_len: 2,
                route: "via targeted AT-SPI",
                foreground: true,
            },
            ReadbackVerdict::Mismatch {
                seen: "zz".into(),
                unchanged: false,
            },
        );
        assert!(!first_text(&fg_mismatch).contains("delivery_mode:\"foreground\""));
        assert!(first_text(&fg_mismatch).contains("element [2] reads back 'zz'"));
        let s = fg_mismatch.structured_content.unwrap();
        assert_eq!(s["effect"], "suspected_noop");
        assert!(s.get("escalation").is_none());

        // Unverifiable does not say "Typed" and carries no escalation.
        let blind = type_text_verdict_result(
            base_ctx(None, 5, "via AT-SPI"),
            ReadbackVerdict::Unverifiable,
        );
        assert!(!first_text(&blind).contains("Typed 5 character(s)"));
        assert!(first_text(&blind).contains("Sent (unverified)"));
        let s = blind.structured_content.unwrap();
        assert_eq!(s["effect"], "unverifiable");
        assert!(s.get("escalation").is_none());

        // Chromium embedder stays unverifiable with px escalation even on Confirmed verdict.
        let chromium = type_text_verdict_result(
            AxTypeContext {
                chromium_embedder: true,
                element_index: Some(1),
                text_len: 4,
                route: "via AT-SPI",
                foreground: false,
            },
            ReadbackVerdict::Confirmed {
                seen: "echo".into(),
            },
        );
        let s = chromium.structured_content.unwrap();
        assert_eq!(s["effect"], "unverifiable");
        assert_eq!(s["verified"], false);
        assert_eq!(s["escalation"]["recommended"], "px");
    }

    #[test]
    fn mismatch_readback_snippet_is_capped_at_200_chars() {
        let long = "x".repeat(350);
        let result = type_text_verdict_result(
            base_ctx(None, 1, "via AT-SPI"),
            ReadbackVerdict::Mismatch {
                seen: long,
                unchanged: false,
            },
        );
        let shown = result.structured_content.unwrap()["readback"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(shown.chars().count(), READBACK_SNIPPET_CHARS);
    }

    #[test]
    fn key_events_verdict_results_match_action_result_contract() {
        let args =
            json!({"pid": 123, "window_id": 456, "text": "R3-", "delivery_mode": "foreground"});

        let confirmed = type_text_key_events_verdict_result(
            3,
            " (via libei)",
            ReadbackVerdict::Confirmed {
                seen: "base:A0-R3-".into(),
            },
        );
        assert!(first_text(&confirmed).contains("Typed 3 character(s) (via libei)"));
        let s = confirmed.structured_content.as_ref().unwrap();
        assert_eq!(s["path"], "key_events");
        assert_eq!(s["effect"], "confirmed");
        let rec = ActionExecutionRecord::from_legacy("type_text", &args, s).unwrap();
        let mut pub_res = rec.public_result().unwrap();
        pub_res.summary = Some(first_text(&confirmed).to_owned());
        pub_res.validate_invariants().unwrap();
        assert_eq!(pub_res.effect, ActionEffect::Confirmed);
        cua_driver_contract::validate_success_output(
            "type_text",
            serde_json::to_value(&pub_res).unwrap(),
        )
        .unwrap();

        let mut mismatch = type_text_key_events_verdict_result(
            3,
            " (via libei)",
            ReadbackVerdict::Mismatch {
                seen: "base:A0-".into(),
                unchanged: true,
            },
        );
        assert_ne!(mismatch.is_error, Some(true));
        let text = first_text(&mismatch).to_owned();
        assert!(!text.contains("Typed 3 character(s)"), "{text}");
        assert!(text.contains("stayed unchanged ('base:A0-')"), "{text}");
        let s = mismatch.structured_content.as_ref().unwrap();
        assert_eq!(s["path"], "key_events");
        assert_eq!(s["effect"], "suspected_noop");
        assert!(s.get("escalation").is_none());
        let rec = ActionExecutionRecord::from_legacy("type_text", &args, s).unwrap();
        let mut pub_res = rec.public_result().unwrap();
        pub_res.summary = Some(text);
        pub_res.validate_invariants().unwrap();
        assert_eq!(pub_res.effect, ActionEffect::SuspectedNoop);
        let projected = serde_json::to_value(&pub_res).unwrap();
        cua_driver_contract::validate_success_output("type_text", projected.clone()).unwrap();
        mismatch.structured_content = Some(projected);
        annotate("type_text", &Seed::from_args(&args), &mut mismatch);
        assert_eq!(
            mismatch.structured_content.as_ref().unwrap()["next_call"]["tool"],
            "get_window_state"
        );

        let unverifiable =
            type_text_key_events_verdict_result(3, " (via libei)", ReadbackVerdict::Unverifiable);
        assert!(!first_text(&unverifiable).contains("Typed 3 character(s)"));
        assert!(first_text(&unverifiable).contains("Sent (unverified)"));
        let s = unverifiable.structured_content.as_ref().unwrap();
        assert_eq!(s["path"], "key_events");
        assert_eq!(s["effect"], "unverifiable");
        let rec = ActionExecutionRecord::from_legacy("type_text", &args, s).unwrap();
        let mut pub_res = rec.public_result().unwrap();
        pub_res.summary = Some(first_text(&unverifiable).to_owned());
        pub_res.validate_invariants().unwrap();
        assert_eq!(pub_res.effect, ActionEffect::Unverifiable);
        cua_driver_contract::validate_success_output(
            "type_text",
            serde_json::to_value(&pub_res).unwrap(),
        )
        .unwrap();
    }
}
