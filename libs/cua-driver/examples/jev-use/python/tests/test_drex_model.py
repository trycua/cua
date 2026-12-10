from __future__ import annotations

import base64
import json
import os
import subprocess
import sys
import unittest
from pathlib import Path

BASE = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(BASE / "python"))
sys.path.insert(0, str(Path(__file__).resolve().parent))

from choose_action import validate_request  # noqa: E402
from decision_models import DecisionRequest, choose  # noqa: E402
from drex_model import (  # noqa: E402
    DEFAULT_DREX_BASE_URL,
    DrexConfig,
    DrexDecisionModel,
    image_data_url,
    read_drex_config,
    validate_drex_config,
)
from drex_request_golden import (  # noqa: E402
    GOLDEN,
    compact,
    digest_images,
    encode,
    golden,
)
from openjev_model import OpenJevError  # noqa: E402

FIXTURES = BASE / "fixtures"
SCREENSHOT = FIXTURES / "jev-choice-request-v1.png"
CONFIG = DrexConfig(api_key="test-key")


def fixture_request(name: str = "jev-choice-request-v1.json") -> DecisionRequest:
    raw = json.loads((FIXTURES / name).read_text(encoding="utf-8"))
    return DecisionRequest.from_validated(validate_request(raw))


def answer(request: DecisionRequest, selected: str, probabilities=None) -> dict:
    ids = list(request.criteria)
    probabilities = probabilities or {
        item: (0.9 if item == selected else 0.1 / (len(ids) - 1)) for item in ids
    }
    return {
        "model": "drex-max-fixture",
        "answers": {
            "candidate": {
                "type": "choice",
                "choice": selected,
                "confidence": 0.9,
                "probabilities": probabilities,
            }
        },
    }


class Recorder:
    def __init__(self, response: dict) -> None:
        self.response = response
        self.calls: list[tuple[str, bytes, dict, float]] = []

    def __call__(self, url, body, headers, timeout_s):
        self.calls.append((url, body, dict(headers), timeout_s))
        return self.response


class GoldenTest(unittest.TestCase):
    maxDiff = None

    def test_golden_bodies_are_current(self) -> None:
        self.assertEqual(encode(golden()), GOLDEN.read_text(encoding="utf-8"))

    def test_model_posts_the_golden_body_with_bearer_key(self) -> None:
        cases = json.loads(GOLDEN.read_text(encoding="utf-8"))["requests"]
        for name, case in cases.items():
            with self.subTest(name):
                request = fixture_request(case["fixture"])
                screenshot = case["screenshot"]
                recorder = Recorder(answer(request, "submit-form" if "v1" in name else "abstain"))
                model = DrexDecisionModel(
                    CONFIG,
                    screenshot_path=FIXTURES / screenshot if screenshot else None,
                    screenshot_capture_id=request.capture_id if screenshot else None,
                    transport=recorder,
                )
                model.score(request)
                url, body, headers, timeout_s = recorder.calls[0]
                self.assertEqual(url, DEFAULT_DREX_BASE_URL + "/v1/systemone")
                self.assertEqual(headers["Authorization"], "Bearer test-key")
                self.assertEqual(timeout_s, 30.0)
                self.assertEqual(
                    compact(digest_images(body.decode("utf-8"))), compact(case["body"])
                )

    def test_screenshot_is_the_capture_image_as_a_data_url(self) -> None:
        request = fixture_request()
        recorder = Recorder(answer(request, "submit-form"))
        DrexDecisionModel(
            CONFIG,
            screenshot_path=SCREENSHOT,
            screenshot_capture_id=request.capture_id,
            transport=recorder,
        ).score(request)
        payload = json.loads(recorder.calls[0][1])
        self.assertEqual(
            payload["images"],
            ["data:image/png;base64," + base64.b64encode(SCREENSHOT.read_bytes()).decode()],
        )
        self.assertNotIn(str(SCREENSHOT), recorder.calls[0][1].decode("utf-8"))

    def test_text_only_request_has_no_images_and_no_pixels(self) -> None:
        request = fixture_request()
        recorder = Recorder(answer(request, "submit-form"))
        DrexDecisionModel(CONFIG, transport=recorder).score(request)
        payload = json.loads(recorder.calls[0][1])
        self.assertEqual(set(payload), {"model", "state", "questions"})
        self.assertEqual(
            json.loads(payload["state"]["observation"]), request.provider_observation()
        )


class DecisionTest(unittest.TestCase):
    def test_valid_answer_selects_the_supplied_id(self) -> None:
        request = fixture_request()
        result = choose(
            DrexDecisionModel(CONFIG, transport=Recorder(answer(request, "submit-form"))),
            request,
        )
        self.assertEqual(result.kind, "selected")
        self.assertEqual(result.selected_id, "submit-form")
        self.assertEqual(result.model, "drex-max-fixture")
        self.assertEqual(result.confidence, 0.9)

    def test_choice_that_is_not_the_argmax_is_an_error(self) -> None:
        request = fixture_request()
        ids = list(request.criteria)
        probabilities = {item: 0.0 for item in ids}
        probabilities["abstain"] = 1.0
        result = choose(
            DrexDecisionModel(
                CONFIG, transport=Recorder(answer(request, "submit-form", probabilities))
            ),
            request,
        )
        self.assertEqual((result.kind, result.reason), ("error", "model_error"))

    def test_unknown_id_is_an_error(self) -> None:
        request = fixture_request()
        probabilities = {item: 0.0 for item in request.criteria}
        probabilities["click-anything"] = 1.0
        result = choose(
            DrexDecisionModel(
                CONFIG, transport=Recorder(answer(request, "click-anything", probabilities))
            ),
            request,
        )
        self.assertEqual((result.kind, result.reason), ("error", "model_error"))

    def test_screenshot_from_another_capture_is_refused_before_transport(self) -> None:
        request = fixture_request()
        recorder = Recorder(answer(request, "submit-form"))
        result = choose(
            DrexDecisionModel(
                CONFIG,
                screenshot_path=SCREENSHOT,
                screenshot_capture_id="other-capture",
                transport=recorder,
            ),
            request,
        )
        self.assertEqual((result.kind, result.reason), ("error", "model_error"))
        self.assertEqual(recorder.calls, [])


class ConfigTest(unittest.TestCase):
    def test_defaults_point_at_drex_max(self) -> None:
        config = read_drex_config({"NACE_API_KEY": " key "})
        self.assertEqual(config, DrexConfig("key", "https://console.nace.ai", "drex-max", 30_000))

    def test_missing_key_and_plain_http_are_refused(self) -> None:
        with self.assertRaisesRegex(ValueError, "^NACE_API_KEY is not set$"):
            validate_drex_config(DrexConfig(api_key=""))
        with self.assertRaises(OpenJevError) as caught:
            validate_drex_config(DrexConfig("key", "http://drex.example"))
        self.assertEqual(caught.exception.code, "insecure_credentials")
        self.assertEqual(
            str(caught.exception), "NACE_API_KEY may only be sent to an https:// endpoint"
        )

    def test_non_image_screenshot_is_refused(self) -> None:
        with self.assertRaisesRegex(ValueError, "PNG, JPEG, or WebP"):
            image_data_url(b"GIF89a")


class CliTest(unittest.TestCase):
    def run_cli(self, *args: str, env_update: dict[str, str] | None = None):
        env = {
            key: value
            for key, value in os.environ.items()
            if key not in {"NACE_API_KEY", "DREX_BASE_URL", "DREX_MODEL", "DREX_TIMEOUT_MS"}
        }
        env.update(env_update or {})
        return subprocess.run(
            [sys.executable, str(BASE / "python/choose_decision.py"), *args],
            input=(FIXTURES / "jev-choice-request-v1.json").read_text(encoding="utf-8"),
            text=True,
            capture_output=True,
            env=env,
            timeout=30,
        )

    def test_missing_key_fails_setup_without_a_response(self) -> None:
        result = self.run_cli("--model", "drex")
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")
        self.assertIn("Drex setup failed: NACE_API_KEY is not set", result.stderr)

    def test_plain_http_endpoint_fails_setup(self) -> None:
        result = self.run_cli(
            "--model",
            "drex",
            env_update={"NACE_API_KEY": "key", "DREX_BASE_URL": "http://127.0.0.1:9"},
        )
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")
        self.assertIn("NACE_API_KEY may only be sent to an https:// endpoint", result.stderr)

    def test_screenshot_needs_its_capture_id(self) -> None:
        result = self.run_cli(
            "--model", "drex", "--screenshot", str(SCREENSHOT), env_update={"NACE_API_KEY": "key"}
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("must be given together", result.stderr)

    def test_screenshot_is_refused_for_jev(self) -> None:
        result = self.run_cli("--model", "jev", "--screenshot", str(SCREENSHOT))
        self.assertEqual(result.returncode, 2)
        self.assertIn("require --model s1 or drex", result.stderr)

    def test_verifier_does_not_bind_a_drex_screenshot_for_the_caller(self) -> None:
        result = subprocess.run(
            [
                sys.executable,
                str(BASE / "verify_decision_cli.py"),
                "--model",
                "drex",
                "--screenshot",
                str(SCREENSHOT),
            ],
            text=True,
            capture_output=True,
            env={k: v for k, v in os.environ.items() if k != "NACE_API_KEY"},
            timeout=30,
        )
        self.assertEqual(result.returncode, 2)
        self.assertEqual(result.stdout, "")
        self.assertIn(
            "--model drex needs --screenshot and --screenshot-capture-id together", result.stderr
        )


if __name__ == "__main__":
    unittest.main()
