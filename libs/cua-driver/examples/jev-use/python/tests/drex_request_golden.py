"""Record the exact Drex System One bodies for the decision request fixtures.

``fixtures/drex-systemone-request-golden-v1.json`` holds the body each fixture
request sends. Compact JSON serialization of a stored body is the exact text the
transport posts; the Python and TypeScript tests both rebuild these bodies and
require byte equality, so the two adapters send the same request. A screenshot
body stores the SHA-256 of its data URL in ``images`` instead of the image.

Regenerate only for an intentional contract change::

    python python/tests/drex_request_golden.py --write
"""

from __future__ import annotations

import argparse
import hashlib
import json
import sys
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from choose_action import validate_request  # noqa: E402
from decision_models import DecisionRequest  # noqa: E402
from drex_model import DEFAULT_DREX_MODEL, drex_payload, image_data_url  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
FIXTURES = ROOT / "fixtures"
GOLDEN = FIXTURES / "drex-systemone-request-golden-v1.json"

# name -> (request fixture, screenshot fixture or None)
CASES = {
    "v1": ("jev-choice-request-v1.json", None),
    "v2": ("jev-choice-request-v2.json", None),
    "v1_with_screenshot": ("jev-choice-request-v1.json", "jev-choice-request-v1.png"),
}


def body(fixture: str, screenshot: str | None) -> str:
    request = DecisionRequest.from_validated(
        validate_request(json.loads((FIXTURES / fixture).read_text(encoding="utf-8")))
    )
    images = ()
    if screenshot is not None:
        images = (image_data_url((FIXTURES / screenshot).read_bytes()),)
    return json.dumps(
        drex_payload(request, DEFAULT_DREX_MODEL, images),
        separators=(",", ":"),
        ensure_ascii=False,
    )


def digest_images(text: str) -> dict[str, Any]:
    payload = json.loads(text)
    if "images" in payload:
        payload["images"] = [
            "sha256:" + hashlib.sha256(image.encode("ascii")).hexdigest()
            for image in payload["images"]
        ]
    return payload


def compact(value: Any) -> str:
    return json.dumps(value, separators=(",", ":"), ensure_ascii=False)


def golden() -> dict[str, Any]:
    return {
        "schema": "cua.jev_use_drex_request_golden_v1",
        "model": DEFAULT_DREX_MODEL,
        "requests": {
            name: {
                "fixture": fixture,
                "screenshot": screenshot,
                "body": digest_images(body(fixture, screenshot)),
            }
            for name, (fixture, screenshot) in CASES.items()
        },
    }


def encode(value: Any) -> str:
    return json.dumps(value, indent=1, ensure_ascii=False) + "\n"


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--write", action="store_true")
    args = parser.parse_args()
    text = encode(golden())
    if args.write:
        GOLDEN.write_text(text, encoding="utf-8")
    else:
        sys.stdout.write(text)


if __name__ == "__main__":
    main()
