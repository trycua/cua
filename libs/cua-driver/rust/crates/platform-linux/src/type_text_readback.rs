// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which part of an AT-SPI text is read back after `type_text`, and what the
//! verdict of [`cua_driver_core::typed_text`] tells the caller.
//!
//! Kept free of AT-SPI, X11, and `/proc` I/O so every `ActionResult` contract
//! invariant is unit-tested on every host, not only on Linux.

use std::time::Duration;

use cua_driver_core::{
    action_record::{ActionEffect, ActionTransport, ActualDelivery, EscalationKind, EvidenceKind},
    os_backend::{notes, DeliveryOutcome},
    typed_text::ReadbackVerdict,
};

/// Maximum time to re-read an element after an accepted AT-SPI write when the
/// first read does not yet reflect it (for example Firefox/Gecko e10s, where
/// `EditableText.InsertText` returns before the content process posts the
/// updated text back). Synchronous toolkits return on the first read with no
/// sleep.
pub(crate) const READBACK_SETTLE_BUDGET: Duration = Duration::from_millis(200);

/// Delay between consecutive read-back probes of an element whose AT-SPI
/// signals cannot be watched.
pub(crate) const READBACK_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Maximum characters included in a human-facing read-back snippet.
const READBACK_SNIPPET_CHARS: usize = 200;

/// Context describing an AT-SPI `type_text` call when formatting its outcome.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AxTypeContext {
    pub chromium_embedder: bool,
    pub element_index: Option<usize>,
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

/// What an accepted AT-SPI `EditableText` write did, from its read-back
/// `verdict`.
///
/// A mismatch is a suspected no-op (with a foreground escalation when not
/// already in foreground mode), never a refusal (the write was dispatched and
/// must not be replayed blindly). A write nothing confirms carries no
/// escalation: it caused models to re-type text that had already landed.
pub(crate) fn type_text_verdict_result(
    ctx: AxTypeContext,
    verdict: ReadbackVerdict,
) -> DeliveryOutcome {
    let mode = if ctx.foreground {
        ActualDelivery::Foreground
    } else {
        ActualDelivery::Background
    };
    let sent = DeliveryOutcome::sent(ActionTransport::LinuxAtSpiValue, mode);
    if ctx.chromium_embedder {
        // The a11y bridge can accept and echo the write while the renderer
        // never observes it, so a matching read-back proves nothing here.
        return sent
            .note("The page may show text that its own code never saw.")
            .escalate(
                EscalationKind::RetryWithPixelTarget,
                "Electron/web surface: the renderer may not have observed the AX write",
            );
    }
    let target = match ctx.element_index {
        Some(idx) => format!("element [{idx}]"),
        None => "the target element".to_owned(),
    };
    let outcome = judged(sent, &target, "the write", verdict);
    if ctx.foreground || outcome.record.effect != ActionEffect::SuspectedNoop {
        return outcome;
    }
    outcome.escalate(
        EscalationKind::RetryWithForegroundDelivery,
        "AT-SPI accepted the write, but read-back did not confirm it",
    )
}

/// What foreground key events did to the focused editable on KWin, from the
/// AT-SPI read-back `verdict` taken after them.
pub(crate) fn type_text_key_events_verdict_result(verdict: ReadbackVerdict) -> DeliveryOutcome {
    let (transport, mode) = (ActionTransport::LinuxLibei, ActualDelivery::Foreground);
    let sent = DeliveryOutcome::sent(transport, mode);
    judged(sent, "the focused editable", "typing", verdict)
}

fn judged(
    sent: DeliveryOutcome,
    target: &str,
    after: &str,
    verdict: ReadbackVerdict,
) -> DeliveryOutcome {
    match verdict {
        ReadbackVerdict::Confirmed { seen } => sent
            .verified(EvidenceKind::AccessibilityReadback, "")
            .evidence(
                EvidenceKind::ValueReadback,
                format!("{target} reads back the typed text"),
            )
            .note(notes::reads_back(&snippet(&seen))),
        ReadbackVerdict::Mismatch { seen, unchanged } => sent
            .effect(ActionEffect::SuspectedNoop)
            .evidence(
                EvidenceKind::ValueReadback,
                mismatch(target, &seen, unchanged, after),
            )
            .note(notes::reads_back(&snippet(&seen))),
        ReadbackVerdict::Unverifiable => sent,
    }
}

fn snippet(seen: &str) -> String {
    seen.chars().take(READBACK_SNIPPET_CHARS).collect()
}

fn mismatch(target: &str, seen: &str, unchanged: bool, after: &str) -> String {
    let shown = snippet(seen);
    if unchanged {
        format!("{target} stayed unchanged ('{shown}') after {after}")
    } else {
        format!("{target} reads back '{shown}', which does not contain the typed text")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    /// The action result an outcome publishes, checked against the contract.
    fn published(outcome: &DeliveryOutcome) -> Value {
        let public = outcome.record.public_result().unwrap();
        public.validate_invariants().unwrap();
        let value = serde_json::to_value(public).unwrap();
        cua_driver_contract::validate_success_output("type_text", value.clone()).unwrap();
        value
    }

    fn ctx(element_index: Option<usize>, foreground: bool) -> AxTypeContext {
        AxTypeContext {
            chromium_embedder: false,
            element_index,
            foreground,
        }
    }

    fn seen(text: &str) -> ReadbackVerdict {
        let seen = text.into();
        ReadbackVerdict::Confirmed { seen }
    }

    fn missed(text: &str, unchanged: bool) -> ReadbackVerdict {
        let seen = text.into();
        ReadbackVerdict::Mismatch { seen, unchanged }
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
    fn a_write_that_does_not_read_back_is_a_suspected_noop() {
        let outcome = type_text_verdict_result(ctx(None, false), missed("", true));
        assert_eq!(
            published(&outcome),
            json!({
                "effect": "suspected_noop",
                "route": "accessibility",
                "delivery": {"mode": "background"},
                "evidence": [{
                    "kind": "value_readback",
                    "detail": "the target element stayed unchanged ('') after the write",
                }],
                "escalation": {"target": "foreground", "reason": "suspected_noop"},
            })
        );
        // There is no other delivery to escalate to from the foreground.
        let outcome = type_text_verdict_result(ctx(Some(2), true), missed("zz", false));
        let public = published(&outcome);
        assert_eq!(public["effect"], "suspected_noop");
        assert_eq!(public["delivery"]["mode"], "foreground");
        assert!(public.get("escalation").is_none());
        let detail = public["evidence"][0]["detail"].as_str().unwrap();
        assert!(detail.contains("element [2] reads back 'zz'"), "{detail}");
    }

    #[test]
    fn a_read_back_confirms_a_native_write_and_no_web_one() {
        let confirmed = type_text_verdict_result(ctx(Some(3), false), seen("-40.0"));
        assert_eq!(confirmed.notes, [notes::reads_back("-40.0")]);
        assert_eq!(
            published(&confirmed),
            json!({
                "effect": "confirmed",
                "route": "accessibility",
                "delivery": {"mode": "background"},
                "evidence": [
                    {"kind": "value_readback"},
                    {"kind": "value_readback", "detail": "element [3] reads back the typed text"},
                ],
            })
        );

        let blind = type_text_verdict_result(ctx(None, false), ReadbackVerdict::Unverifiable);
        let public = published(&blind);
        assert_eq!(public["effect"], "unverifiable");
        assert!(public.get("escalation").is_none());

        let web = AxTypeContext {
            chromium_embedder: true,
            ..ctx(Some(1), false)
        };
        let public = published(&type_text_verdict_result(web, seen("echo")));
        assert_eq!(public["effect"], "unverifiable");
        assert_eq!(
            public["escalation"],
            json!({"target": "pixel", "reason": "effect_unconfirmed"})
        );
    }

    #[test]
    fn a_long_read_back_is_cut() {
        let long = "é".repeat(350);
        let outcome = type_text_verdict_result(ctx(None, false), missed(&long, false));
        let shown = &outcome.record.evidence[0].detail;
        assert_eq!(shown.matches('é').count(), READBACK_SNIPPET_CHARS);
    }

    #[test]
    fn key_events_publish_what_the_read_back_showed() {
        for (verdict, effect) in [
            (seen("base:A0-R3-"), "confirmed"),
            (missed("base:A0-", true), "suspected_noop"),
            (ReadbackVerdict::Unverifiable, "unverifiable"),
        ] {
            let public = published(&type_text_key_events_verdict_result(verdict));
            assert_eq!(public["effect"], effect);
            assert_eq!(public["route"], "global_input");
            assert_eq!(public["delivery"]["mode"], "foreground");
            assert!(public.get("escalation").is_none());
        }
    }
}
