"""Settle-window conformance fixtures for guarded completion (#6006, #7674).

Covers caller-side ``settle_ms`` confirmation without changing cua-driver core:
1. A delayed field reset (~40 ms ``dom_field_reset``) declines with
   ``state_unstable`` when ``settle_ms > 0``; with ``settle_ms=0`` the first
   snapshot is accepted.
2. A decoy submit button or a removed submit during the settle window declines
   with ``state_unstable``; a window/tab switch declines with ``tab_mismatch``.
3. Replaying the first snapshot as the settled one (reused ``p2:1`` handle)
   declines with ``settle_handle_reused``; reusing the prior handle declines
   with ``handle_reused``.
4. A missing settled observation declines with ``settle_unobserved``, a negative
   ``settle_ms`` with ``invalid_settle_ms``, and a dropped page with
   ``state_unstable``.
5. A healthy ``p1:1 -> p2:1 -> p3:1`` progression accepts only the settled
   ``p3:1`` candidate, with redacted telemetry (no raw handle or secret token).
"""

from __future__ import annotations

import sys
import unittest
from dataclasses import replace
from pathlib import Path

BASE = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(BASE / "python"))

from guarded_completion import plan_guarded_completion, resolve_guarded_completion
from tasks import FixtureFormTask, fixture_sources

SESSION = "session-conformance"


def snapshot(value: str, submit_object_ids: list[str]) -> dict:
    controls = [
        {
            "role": "textbox",
            "name": "verification value",
            "objectId": "p1:0",
            "value": value,
        }
    ]
    controls.extend(
        {"role": "button", "name": "Submit", "objectId": object_id}
        for object_id in submit_object_ids
    )
    return {"target_id": "target", "tab_id": "tab", "controls": controls}


def declined(reason: str) -> dict:
    return {"status": "declined", "reason": reason}


class GuardedSettleConformanceTest(unittest.TestCase):
    def setUp(self) -> None:
        self.task = FixtureFormTask("proof-token-secret")
        initial_sources = fixture_sources(snapshot("", ["p1:1"]))
        selected = self.task.candidates(initial_sources)[0]
        plan = plan_guarded_completion(self.task, initial_sources, selected, session=SESSION)
        assert plan is not None
        self.plan = plan
        self.t0_sources = fixture_sources(snapshot("proof-token-secret", ["p2:1"]))
        self.t0_candidates = self.task.candidates(self.t0_sources)

    def resolve(self, settle_ms: int, settled_sources=None, settled_candidates=None):
        kwargs = {}
        if settled_sources is not None:
            kwargs["settled_sources"] = settled_sources
            kwargs["settled_candidates"] = (
                self.task.candidates(settled_sources)
                if settled_candidates is None
                else settled_candidates
            )
        return resolve_guarded_completion(
            self.plan,
            self.task,
            self.t0_sources,
            self.t0_candidates,
            session=SESSION,
            settle_ms=settle_ms,
            **kwargs,
        )

    def test_delayed_dom_field_reset_fails_closed_under_settle_ms(self) -> None:
        # Control: one immediate snapshot (settle_ms=0) cannot see the 40 ms reset.
        immediate = self.resolve(0)
        self.assertIsNotNone(immediate.candidate)
        self.assertEqual(immediate.telemetry["status"], "accepted")

        settled = self.resolve(50, fixture_sources(snapshot("", ["p3:1"])))
        self.assertIsNone(settled.candidate)
        self.assertEqual(settled.telemetry, declined("state_unstable"))

    def test_decoy_injection_or_missing_submit_during_settle_fails_closed(self) -> None:
        for submit_ids in ([], ["p3:1", "p3:2"]):
            with self.subTest(submit_ids=submit_ids):
                settled = self.resolve(
                    50, fixture_sources(snapshot("proof-token-secret", submit_ids))
                )
                self.assertIsNone(settled.candidate)
                self.assertEqual(settled.telemetry, declined("state_unstable"))

    def test_window_or_tab_change_during_settle_fails_closed(self) -> None:
        for key in ("target_id", "tab_id"):
            with self.subTest(key=key):
                page = snapshot("proof-token-secret", ["p3:1"])
                page[key] = "other"
                settled = self.resolve(50, fixture_sources(page))
                self.assertIsNone(settled.candidate)
                self.assertEqual(settled.telemetry, declined("tab_mismatch"))

    def test_replayed_t0_snapshot_cannot_spoof_settlement(self) -> None:
        replayed = self.resolve(50, self.t0_sources, self.t0_candidates)
        self.assertIsNone(replayed.candidate)
        self.assertEqual(replayed.telemetry, declined("settle_handle_reused"))

        reused_prior = self.resolve(
            50, fixture_sources(snapshot("proof-token-secret", [self.plan.prior_object_id]))
        )
        self.assertIsNone(reused_prior.candidate)
        self.assertEqual(reused_prior.telemetry, declined("handle_reused"))

    def test_missing_settled_observation_or_negative_settle_fails_closed(self) -> None:
        missing = self.resolve(50)
        self.assertIsNone(missing.candidate)
        self.assertEqual(missing.telemetry, declined("settle_unobserved"))

        negative = self.resolve(-10)
        self.assertIsNone(negative.candidate)
        self.assertEqual(negative.telemetry, declined("invalid_settle_ms"))

        dropped_page = self.resolve(50, replace(self.t0_sources, page=None), [])
        self.assertIsNone(dropped_page.candidate)
        self.assertEqual(dropped_page.telemetry, declined("state_unstable"))

    def test_healthy_three_generation_settled_promotion_binds_only_p3_handle(self) -> None:
        settled = self.resolve(50, fixture_sources(snapshot("proof-token-secret", ["p3:1"])))
        self.assertIsNotNone(settled.candidate)
        assert settled.candidate is not None
        self.assertEqual(settled.candidate.id, "submit-form")
        self.assertEqual(settled.candidate.arguments["params"]["objectId"], "p3:1")
        self.assertEqual(
            settled.telemetry,
            {
                "status": "accepted",
                "fresh_handle": True,
                "settle_ms": 50,
                "verification_field": "contains_required_token",
                "submit_matches": 1,
                "session": SESSION,
            },
        )
        # Redaction: neither the secret token nor raw CDP handles reach telemetry.
        telemetry_text = str(settled.telemetry)
        self.assertNotIn(self.task.token, telemetry_text)
        for handle in ("p1:1", "p2:1", "p3:1"):
            self.assertNotIn(handle, telemetry_text)


if __name__ == "__main__":
    unittest.main()
