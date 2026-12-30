"""nace.ai Drex adapter for the jev-use DecisionModel seam.

Drex serves the System One request and response over plain HTTP. This adapter
sends the same provider observation and closed `choice` question that the
TypeSafe Jev path sends, optionally with one caller-supplied screenshot in the
top-level `images` array, and returns scores for the supplied candidate IDs.
The shared `decision_models.choose` validator still owns candidate-set,
probability-mass, argmax, and selection checks. It reuses the OpenJev HTTP
transport, so redirects, oversized bodies, and timeouts fail the same way.
"""

from __future__ import annotations

import base64
import json
import math
import os
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Mapping

from decision_models import DecisionRequest, ModelScores
from openjev_model import (
    MAX_TIMEOUT_MS,
    MIN_TIMEOUT_MS,
    OpenJevError,
    OpenJevTransport,
    _default_transport,
    systemone_url,
    validate_openjev_base_url,
)

DEFAULT_DREX_BASE_URL = "https://console.nace.ai"
DEFAULT_DREX_MODEL = "drex-max"
DEFAULT_DREX_TIMEOUT_MS = 30_000


@dataclass(frozen=True)
class DrexConfig:
    api_key: str
    base_url: str = DEFAULT_DREX_BASE_URL
    model: str = DEFAULT_DREX_MODEL
    timeout_ms: int = DEFAULT_DREX_TIMEOUT_MS


def read_drex_config(env: Mapping[str, str] | None = None) -> DrexConfig:
    source = env if env is not None else os.environ
    raw_timeout = source.get("DREX_TIMEOUT_MS", "").strip()
    try:
        timeout_ms = int(raw_timeout) if raw_timeout else DEFAULT_DREX_TIMEOUT_MS
    except ValueError:
        timeout_ms = DEFAULT_DREX_TIMEOUT_MS
    return DrexConfig(
        api_key=source.get("NACE_API_KEY", "").strip(),
        base_url=source.get("DREX_BASE_URL", "").strip() or DEFAULT_DREX_BASE_URL,
        model=source.get("DREX_MODEL", "").strip() or DEFAULT_DREX_MODEL,
        timeout_ms=min(MAX_TIMEOUT_MS, max(MIN_TIMEOUT_MS, timeout_ms)),
    )


def validate_drex_config(config: DrexConfig) -> str:
    """Return the System One URL, refusing a missing key or a non-HTTPS endpoint."""
    if not config.api_key:
        raise ValueError("NACE_API_KEY is not set")
    base_url = validate_openjev_base_url(
        config.base_url,
        has_api_key=True,
        url_name="DREX_BASE_URL",
        key_name="NACE_API_KEY",
    )
    return systemone_url(base_url)


def image_data_url(data: bytes) -> str:
    """Encode a PNG, JPEG, or WebP screenshot as a data URL for `images`."""
    if data.startswith(b"\x89PNG\r\n\x1a\n"):
        media_type = "image/png"
    elif data.startswith(b"\xff\xd8\xff"):
        media_type = "image/jpeg"
    elif data[:4] == b"RIFF" and data[8:12] == b"WEBP":
        media_type = "image/webp"
    else:
        raise ValueError("the screenshot must be a PNG, JPEG, or WebP image")
    return f"data:{media_type};base64,{base64.b64encode(data).decode('ascii')}"


def drex_payload(
    request: DecisionRequest, model: str, images: tuple[str, ...] = ()
) -> dict[str, Any]:
    """The System One body: Jev's observation state and one closed choice."""
    payload: dict[str, Any] = {
        "model": model,
        "state": {
            "observation": json.dumps(
                request.provider_observation(), separators=(",", ":"), ensure_ascii=False
            )
        },
        "questions": {
            "candidate": {
                "type": "choice",
                "instructions": request.goal,
                "criteria": request.criteria,
            }
        },
    }
    if images:
        payload["images"] = list(images)
    return payload


def _finite_unit(value: Any) -> bool:
    return (
        isinstance(value, (int, float))
        and not isinstance(value, bool)
        and math.isfinite(float(value))
        and 0 <= float(value) <= 1
    )


class DrexDecisionModel:
    """DecisionModel backed by nace.ai Drex over System One HTTP."""

    name = "drex"

    def __init__(
        self,
        config: DrexConfig | None = None,
        *,
        screenshot_path: Path | None = None,
        screenshot_capture_id: str | None = None,
        transport: OpenJevTransport | None = None,
    ) -> None:
        self.config = config or read_drex_config()
        if (screenshot_path is None) != (screenshot_capture_id is None):
            raise ValueError("a Drex screenshot needs both a path and its capture ID")
        self.screenshot_path = screenshot_path
        self.screenshot_capture_id = screenshot_capture_id
        self.transport = transport or _default_transport

    def score(self, request: DecisionRequest) -> ModelScores:
        url = validate_drex_config(self.config)
        images: tuple[str, ...] = ()
        if self.screenshot_path is not None:
            if self.screenshot_capture_id != request.capture_id:
                raise ValueError("the Drex screenshot is not from the request capture")
            images = (image_data_url(self.screenshot_path.read_bytes()),)
        body = json.dumps(
            drex_payload(request, self.config.model, images),
            separators=(",", ":"),
            ensure_ascii=False,
        ).encode("utf-8")
        headers = {
            "Accept": "application/json",
            "Content-Type": "application/json",
            "Authorization": "Bearer " + self.config.api_key,
        }
        response = self.transport(url, body, headers, self.config.timeout_ms / 1000.0)
        answers = response.get("answers")
        if not isinstance(answers, Mapping):
            raise OpenJevError("invalid_response", "Drex response has no answers object")
        answer = answers.get("candidate")
        if not isinstance(answer, Mapping) or answer.get("type") != "choice":
            raise OpenJevError("invalid_response", "Drex candidate answer is not a choice")
        selected = answer.get("choice")
        confidence = answer.get("confidence")
        probabilities = answer.get("probabilities")
        if not isinstance(selected, str):
            raise OpenJevError("invalid_response", "Drex choice is not a string")
        if not _finite_unit(confidence):
            raise OpenJevError("invalid_response", "Drex confidence is invalid")
        if not isinstance(probabilities, Mapping):
            raise OpenJevError("invalid_response", "Drex probabilities are missing")
        model = response.get("model")
        model_name = model if isinstance(model, str) and model.strip() else self.config.model
        return ModelScores(
            {str(key): value for key, value in probabilities.items()},
            model_name[:128],
            selected_id=selected,
            confidence=float(confidence),
        )
