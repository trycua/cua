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
    os_backend::DeliveryOutcome,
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

/// What an accepted AT-SPI `EditableText` write did, from its read-back
/// `verdict`.
///
/// The summary carries the full outcome (including any mismatch), because it
/// is all of the text that clients of the published result see. A mismatch is
/// a suspected no-op (with a foreground escalation when not already in
/// foreground mode), never a plain `"Typed N character(s)"` and never a
/// refusal (the write was dispatched and must not be replayed blindly). A
/// write nothing confirms carries no escalation: it caused models to re-type
/// text that had already landed.
pub(crate) fn type_text_verdict_result(
    ctx: AxTypeContext<'_>,
    verdict: ReadbackVerdict,
) -> DeliveryOutcome {
    let AxTypeContext {
        chromium_embedder,
        element_index,
        text_len,
        route,
        foreground,
    } = ctx;
    let sent = |summary: String| {
        let mode = if foreground {
            ActualDelivery::Foreground
        } else {
            ActualDelivery::Background
        };
        DeliveryOutcome::sent(ActionTransport::LinuxAtSpiValue, mode, summary)
    };
    if chromium_embedder {
        // The a11y bridge can accept and echo the write while the renderer
        // never observes it, so a matching read-back proves nothing here.
        return sent(format!(
            "📨 Sent (unverified) {text_len} character(s) ({route}). — Electron/web \
             surface: the AX layer accepts and echoes the write but the renderer may \
             not have observed it, so the driver cannot confirm via AX. Verify via the \
             screenshot; if it didn't land, re-type with the px form (pass x,y to \
             pixel-focus the field)."
        ))
        .escalate(
            EscalationKind::RetryWithPixelTarget,
            "Electron/web surface: the renderer may not have observed the AX write",
        );
    }
    let target = match element_index {
        Some(idx) => format!("element [{idx}]"),
        None => "the target element".to_owned(),
    };
    match verdict {
        ReadbackVerdict::Confirmed { seen } => {
            let into = match element_index {
                Some(_) => format!(" into {target}"),
                None => String::new(),
            };
            confirmed(
                sent(format!(
                    "Typed {text_len} character(s){into} ({route}); it reads back '{}'.",
                    snippet(&seen)
                )),
                &target,
            )
        }
        ReadbackVerdict::Mismatch { seen, unchanged } => {
            let detail = mismatch(&target, &seen, unchanged, "the write");
            let retry_hint = if foreground {
                "Confirm with get_window_state before retrying."
            } else {
                "Confirm with get_window_state before retrying; if it did not land, retry with delivery_mode:\"foreground\"."
            };
            let outcome = sent(format!(
                "AT-SPI accepted {text_len} character(s) ({route}), but {detail}. {retry_hint}"
            ))
            .effect(ActionEffect::SuspectedNoop)
            .evidence(EvidenceKind::ValueReadback, detail);
            if foreground {
                return outcome;
            }
            outcome.escalate(
                EscalationKind::RetryWithForegroundDelivery,
                "AT-SPI accepted the write, but read-back did not confirm it",
            )
        }
        ReadbackVerdict::Unverifiable => sent(format!(
            "Sent (unverified) {text_len} character(s) ({route}); the element value could not \
             be read back. Confirm with get_window_state before retrying."
        )),
    }
}

/// What foreground key events did to the focused editable on KWin, from the
/// AT-SPI read-back `verdict` taken after them.
pub(crate) fn type_text_key_events_verdict_result(
    text_len: usize,
    via: &str,
    verdict: ReadbackVerdict,
) -> DeliveryOutcome {
    const TARGET: &str = "the focused editable";
    let sent = |summary: String| {
        let (transport, mode) = (ActionTransport::LinuxLibei, ActualDelivery::Foreground);
        DeliveryOutcome::sent(transport, mode, summary)
    };
    match verdict {
        ReadbackVerdict::Confirmed { seen } => confirmed(
            sent(format!(
                "Typed {text_len} character(s){via}; it reads back '{}'.",
                snippet(&seen)
            )),
            TARGET,
        ),
        ReadbackVerdict::Mismatch { seen, unchanged } => {
            let detail = mismatch(TARGET, &seen, unchanged, "typing");
            sent(format!(
                "Sent {text_len} character(s){via}, but {detail}. Confirm with get_window_state \
                 before retrying."
            ))
            .effect(ActionEffect::SuspectedNoop)
            .evidence(EvidenceKind::ValueReadback, detail)
        }
        ReadbackVerdict::Unverifiable => sent(format!(
            "Sent (unverified) {text_len} character(s){via}; the target value could not be \
             read back. Confirm with get_window_state before retrying."
        )),
    }
}

fn snippet(seen: &str) -> String {
    seen.chars().take(READBACK_SNIPPET_CHARS).collect()
}

fn confirmed(outcome: DeliveryOutcome, target: &str) -> DeliveryOutcome {
    outcome
        .verified(EvidenceKind::AccessibilityReadback, "")
        .evidence(
            EvidenceKind::ValueReadback,
            format!("{target} reads back the typed text"),
        )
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
    use cua_driver_core::protocol::ToolResult;
    use serde_json::{json, Value};

    /// The action result an outcome publishes, checked against the contract.
    fn published(outcome: &DeliveryOutcome) -> Value {
        let result = ToolResult::from(outcome.clone());
        let public = result.action_record.unwrap().public_result().unwrap();
        public.validate_invariants().unwrap();
        let value = serde_json::to_value(public).unwrap();
        cua_driver_contract::validate_success_output("type_text", value.clone()).unwrap();
        value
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
        let outcome = type_text_verdict_result(
            base_ctx(None, 12, "via AT-SPI"),
            ReadbackVerdict::Mismatch {
                seen: String::new(),
                unchanged: true,
            },
        );
        let text = &outcome.summary;
        assert!(!text.contains("Typed 12 character(s)"), "{text}");
        assert!(text.contains("stayed unchanged ('')"), "{text}");
        assert!(text.contains("delivery_mode:\"foreground\""), "{text}");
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
    }

    #[test]
    fn confirmed_unverifiable_foreground_and_chromium_results_match_contract() {
        let confirmed = type_text_verdict_result(
            base_ctx(Some(3), 3, "via targeted AT-SPI"),
            ReadbackVerdict::Confirmed {
                seen: "-40.0".into(),
            },
        );
        assert_eq!(
            confirmed.summary,
            "Typed 3 character(s) into element [3] (via targeted AT-SPI); it reads back '-40.0'."
        );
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

        // Foreground mismatch omits the foreground escalation.
        let mismatch = type_text_verdict_result(
            AxTypeContext {
                foreground: true,
                ..base_ctx(Some(2), 2, "via targeted AT-SPI")
            },
            ReadbackVerdict::Mismatch {
                seen: "zz".into(),
                unchanged: false,
            },
        );
        assert!(!mismatch.summary.contains("delivery_mode:\"foreground\""));
        assert!(mismatch.summary.contains("element [2] reads back 'zz'"));
        let public = published(&mismatch);
        assert_eq!(public["effect"], "suspected_noop");
        assert_eq!(public["delivery"]["mode"], "foreground");
        assert!(public.get("escalation").is_none());

        // Unverifiable does not say "Typed" and carries no escalation.
        let blind = type_text_verdict_result(
            base_ctx(None, 5, "via AT-SPI"),
            ReadbackVerdict::Unverifiable,
        );
        assert!(!blind.summary.contains("Typed 5 character(s)"));
        assert!(blind.summary.contains("Sent (unverified)"));
        let public = published(&blind);
        assert_eq!(public["effect"], "unverifiable");
        assert!(public.get("escalation").is_none());

        // Chromium embedder stays unverifiable with px escalation even on Confirmed verdict.
        let chromium = type_text_verdict_result(
            AxTypeContext {
                chromium_embedder: true,
                ..base_ctx(Some(1), 4, "via AT-SPI")
            },
            ReadbackVerdict::Confirmed {
                seen: "echo".into(),
            },
        );
        let public = published(&chromium);
        assert_eq!(public["effect"], "unverifiable");
        assert_eq!(
            public["escalation"],
            json!({"target": "pixel", "reason": "effect_unconfirmed"})
        );
    }

    #[test]
    fn mismatch_readback_snippet_is_capped_at_200_chars() {
        let outcome = type_text_verdict_result(
            base_ctx(None, 1, "via AT-SPI"),
            ReadbackVerdict::Mismatch {
                seen: "é".repeat(350),
                unchanged: false,
            },
        );
        assert_eq!(outcome.summary.matches('é').count(), READBACK_SNIPPET_CHARS);
    }

    #[test]
    fn key_events_verdict_results_match_action_result_contract() {
        let typed = |verdict| type_text_key_events_verdict_result(3, " (via libei)", verdict);
        let confirmed = typed(ReadbackVerdict::Confirmed {
            seen: "base:A0-R3-".into(),
        });
        assert!(confirmed
            .summary
            .contains("Typed 3 character(s) (via libei)"));
        let mismatch = typed(ReadbackVerdict::Mismatch {
            seen: "base:A0-".into(),
            unchanged: true,
        });
        assert!(mismatch.summary.contains("stayed unchanged ('base:A0-')"));
        let unverifiable = typed(ReadbackVerdict::Unverifiable);
        assert!(unverifiable.summary.contains("Sent (unverified)"));
        for (outcome, effect) in [
            (confirmed, "confirmed"),
            (mismatch, "suspected_noop"),
            (unverifiable, "unverifiable"),
        ] {
            let claims = outcome.summary.contains("Typed 3 character(s)");
            assert_eq!(claims, effect == "confirmed", "{}", outcome.summary);
            let public = published(&outcome);
            assert_eq!(public["effect"], effect);
            assert_eq!(public["route"], "global_input");
            assert_eq!(public["delivery"]["mode"], "foreground");
            assert!(public.get("escalation").is_none());
        }
    }
}
