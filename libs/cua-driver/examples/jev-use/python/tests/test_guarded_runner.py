from __future__ import annotations

import argparse
import asyncio
import contextlib
import io
import json
import sys
import tempfile
import unittest
from contextlib import asynccontextmanager
from dataclasses import replace
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch
from urllib.parse import urlencode
from urllib.request import Request, urlopen

BASE = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(BASE / "python"))
sys.path.insert(0, str(BASE))

import run
from verify_setup import fixture


@asynccontextmanager
async def transport(_params):
    yield None, None


class FixtureSession:
    """In-memory MCP transport; the HTTP fixture remains the outcome oracle."""

    def __init__(self, url, token, *, duplicate_submit_once=False):
        self.url = url
        self.token = token
        self.value = ""
        self.mutations = []
        self.semantic_observations = 0
        self.duplicate_submit_once = duplicate_submit_once

    async def __aenter__(self):
        return self

    async def __aexit__(self, *_args):
        pass

    async def initialize(self):
        pass

    async def list_tools(self):
        return SimpleNamespace(tools=[])

    async def call_tool(self, name, args):
        if name == "browser_prepare":
            data = {"prepared_pid": 1}
        elif name == "list_windows":
            data = {
                "windows": [
                    {"window_id": 1, "is_on_screen": True, "bounds": {"width": 100, "height": 100}}
                ]
            }
        elif name == "get_browser_state":
            data = {"target_id": "target", "tabs": [{"tab_id": "tab"}]}
        elif name == "browser_cdp":
            method = args["method"]
            params = args["params"]
            if method in ("Page.navigate", "Runtime.releaseObjectGroup"):
                data = {"result": {}}
            elif method == "Runtime.evaluate":
                self.semantic_observations += 1
                data = {"result": {"result": {"objectId": "controls"}}}
            elif method == "Runtime.getProperties":

                def node(name, handle):
                    return {"name": name, "value": {"subtype": "node", "objectId": handle}}

                props = [
                    node("field", "p1:0"),
                    {"name": "value", "value": {"value": self.value}},
                    node("submit0", "p2:1" if self.value else "p1:1"),
                ]
                if self.duplicate_submit_once and self.semantic_observations == 2:
                    props.append(node("submit1", "p2:2"))
                data = {"result": {"result": props}}
            else:
                assert method == "Runtime.callFunctionOn"
                self.mutations.append(params["objectId"])
                if params["arguments"]:
                    self.value = params["arguments"][0]["value"]
                else:
                    with urlopen(
                        Request(
                            self.url + "submit", data=urlencode({"value": self.value}).encode()
                        ),
                        timeout=2,
                    ):
                        pass
                data = {"result": {}}
        else:
            raise AssertionError(name)
        return SimpleNamespace(isError=False, structuredContent=data)


class GuardedRunnerTest(unittest.TestCase):
    def execute(
        self,
        *,
        guarded=True,
        tamper=False,
        duplicate_submit_once=False,
        provider_failure=False,
        no_choice=False,
        reobserve=False,
        action_failure=False,
        provider="mock",
        s1_requests=None,
        expected="verified",
    ):
        token = "private-field-canary-4316"
        with tempfile.TemporaryDirectory() as directory, fixture() as url:
            session = FixtureSession(url, token, duplicate_submit_once=duplicate_submit_once)
            args = argparse.Namespace(
                token=token,
                fixture_url=url,
                max_steps=4,
                log=str(Path(directory) / "run.jsonl"),
                provider=provider,
                guarded_completion=guarded,
                visual_observation="off",
                dry_run=False,
            )
            if action_failure:
                original_call = session.call_tool

                async def call(name, args):
                    if (
                        args.get("method") == "Runtime.callFunctionOn"
                        and not args["params"]["arguments"]
                    ):
                        raise RuntimeError(token)
                    return await original_call(name, args)

                session.call_tool = call
            original = run.plan_guarded_completion

            def plan(*values, **options):
                result = original(*values, **options)
                return replace(result, session="foreign-session") if tamper and result else result

            original_choose = run.choose_mock_for_task
            forced = False

            def choose(*values):
                nonlocal forced
                if session.value and not forced:
                    forced = True
                    if provider_failure:
                        raise RuntimeError(token)
                    if no_choice:
                        return None, 0.0, {}
                    if reobserve:
                        return "reobserve", 1.0, {"reobserve": 1.0}
                return original_choose(*values)

            # S1 answers like the mock, through the counted provider patch.
            decided_from = None
            original_request = run.browser_decision_request

            def build_request(*values):
                nonlocal decided_from
                decided_from = values
                return original_request(*values)

            def choose_s1(request):
                s1_requests.append(request)
                return run.choose_mock_for_task(*decided_from)

            with (
                patch.object(run, "stdio_client", transport),
                patch.object(run, "ClientSession", return_value=session),
                patch.object(run, "plan_guarded_completion", side_effect=plan),
                patch.object(run, "choose_mock_for_task", side_effect=choose) as provider,
                patch.object(run, "browser_decision_request", side_effect=build_request),
                patch.object(run, "choose_s1_service", side_effect=choose_s1),
                contextlib.redirect_stdout(io.StringIO()),
            ):
                self.assertEqual(asyncio.run(run.run(args)), expected)
            text = Path(args.log).read_text()
            self.assertNotIn(token, text)
            return (
                [json.loads(line) for line in text.splitlines()],
                provider.call_count,
                session.mutations,
            )

    def test_accepted_proof_is_emitted_without_model_calibration_or_field_value(self):
        events, calls, mutations = self.execute()
        steps = [event for event in events if event["event"] == "step"]
        self.assertEqual(calls, 1)
        self.assertEqual(mutations, ["p1:0", "p2:1"])
        self.assertNotIn("guarded_completion", steps[0])
        self.assertEqual(
            [step["decision_route"] for step in steps], ["provider", "guarded-completion"]
        )
        accepted = steps[1]
        proof = accepted["guarded_completion"]
        self.assertEqual(
            proof,
            {
                "status": "accepted",
                "fresh_handle": True,
                "verification_field": "contains_required_token",
                "submit_matches": 1,
                "session": proof["session"],
            },
        )
        self.assertTrue(proof["session"].startswith("jev-python-"))
        self.assertEqual(accepted["provider_decision_ms"], 0)
        self.assertIsNone(accepted["confidence"])
        self.assertIsNone(accepted["probabilities"])

    def test_decline_emits_reason_on_provider_fallback(self):
        events, calls, _ = self.execute(tamper=True)
        steps = [event for event in events if event["event"] == "step"]
        self.assertEqual(calls, 2)
        self.assertEqual([step["decision_route"] for step in steps], ["provider", "provider"])
        self.assertEqual(
            steps[1]["guarded_completion"], {"status": "declined", "reason": "session_mismatch"}
        )
        self.assertIsInstance(steps[1]["confidence"], float)
        self.assertIsInstance(steps[1]["probabilities"], dict)

    def test_duplicate_submit_declines_and_ordinary_provider_still_verifies(self):
        events, calls, mutations = self.execute(duplicate_submit_once=True)
        steps = [event for event in events if event["event"] == "step"]
        self.assertEqual(calls, 2)
        self.assertEqual(mutations, ["p1:0", "p2:1"])
        self.assertEqual([step["decision_route"] for step in steps], ["provider", "provider"])
        self.assertNotIn("guarded_completion", steps[0])
        self.assertEqual(
            steps[1]["guarded_completion"],
            {"status": "declined", "reason": "submit_not_unique"},
        )
        self.assertEqual(steps[1]["candidate"], "submit-form")
        self.assertIsInstance(steps[1]["probabilities"], dict)
        self.assertEqual(events[-1], {"event": "outcome", "outcome": "verified"})

    def test_provider_failure_keeps_declined_proof_visible(self):
        events, calls, _ = self.execute(tamper=True, provider_failure=True, expected="unknown")
        self.assertEqual(calls, 2)
        self.assertEqual(
            events[-1],
            {
                "event": "outcome",
                "outcome": "unknown",
                "step": 2,
                "phase": "provider",
                "decision_route": "provider",
                "backend": "mock",
                "error": "RuntimeError",
                "guarded_completion": {"status": "declined", "reason": "session_mismatch"},
                "visual": {"status": "skipped", "reason": "disabled"},
            },
        )

    def test_provider_no_choice_keeps_decline_visible(self):
        events, calls, _ = self.execute(tamper=True, no_choice=True, expected="abstained")
        self.assertEqual(calls, 2)
        self.assertEqual(
            events[-1]["guarded_completion"], {"status": "declined", "reason": "session_mismatch"}
        )
        self.assertEqual(events[-1]["decision_route"], "provider")

    def test_declined_plan_is_consumed_once_across_reobserve(self):
        events, calls, _ = self.execute(tamper=True, reobserve=True)
        steps = [event for event in events if event["event"] == "step"]
        self.assertEqual(calls, 3)
        self.assertEqual(
            [step["candidate"] for step in steps],
            ["type-verification-value", "reobserve", "submit-form"],
        )
        self.assertEqual(steps[1]["guarded_completion"]["reason"], "session_mismatch")
        self.assertNotIn("guarded_completion", steps[2])

    def test_action_failure_retains_proof_without_error_content(self):
        for tamper in (False, True):
            with self.subTest(tamper=tamper):
                events, _, _ = self.execute(tamper=tamper, action_failure=True, expected="unknown")
                self.assertEqual(events[-1]["phase"], "action")
                self.assertEqual(
                    events[-1]["guarded_completion"]["status"], "declined" if tamper else "accepted"
                )

    def test_default_off_never_records_an_attempted_guard(self):
        events, calls, _ = self.execute(guarded=False)
        self.assertEqual(calls, 2)
        self.assertTrue(all("guarded_completion" not in event for event in events))

    def test_every_decision_record_names_the_backend_that_decided(self):
        events, _, _ = self.execute()
        steps = [event for event in events if event["event"] == "step"]
        self.assertEqual(
            [(step["decision_route"], step["backend"]) for step in steps],
            [("provider", "mock"), ("guarded-completion", None)],
        )

    def test_default_off_provider_failure_logs_unknown_before_any_action(self):
        events, _, mutations = self.execute(
            guarded=False, provider_failure=True, expected="unknown"
        )
        self.assertEqual(mutations, ["p1:0"])
        self.assertEqual(
            events[-1],
            {
                "event": "outcome",
                "outcome": "unknown",
                "step": 2,
                "phase": "provider",
                "decision_route": "provider",
                "backend": "mock",
                "error": "RuntimeError",
                "visual": {"status": "skipped", "reason": "disabled"},
            },
        )

    def test_s1_receives_only_the_bounded_request(self):
        requests = []
        events, calls, _ = self.execute(guarded=False, provider="s1", s1_requests=requests)
        self.assertEqual(calls, 2)
        self.assertEqual(len(requests), 2)
        for request in requests:
            self.assertEqual(request["schema"], "cua.jev_choice_request_v1")
            wire = json.dumps(request)
            self.assertNotIn("private-field-canary-4316", wire)
            self.assertNotIn("arguments", wire)
            self.assertNotIn("browser_cdp", wire)
        steps = [event for event in events if event["event"] == "step"]
        self.assertEqual([step["backend"] for step in steps], ["s1", "s1"])
        self.assertEqual(events[-1], {"event": "outcome", "outcome": "verified"})
