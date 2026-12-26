"""Check RFC 8704 wire examples independently of any future daemon implementation."""

import json
from pathlib import Path

import pytest
from jsonschema import Draft202012Validator

SCHEMA = Path(__file__).resolve().parents[3] / "docs/rfcs/8704/evidence.schema.json"
validator = Draft202012Validator(json.loads(SCHEMA.read_text(encoding="utf-8")))


@pytest.fixture
def observation():
    return {
        "version": 1,
        "status": "observed",
        "mode": "standard",
        "manifest": {"state": "absent", "digest": None},
        "managed": {"state": "valid", "digest": "a" * 64},
        "user": {"state": "valid", "digest": "b" * 64},
        "ceilings": {
            "builtIn": "reviewed_tool_and_risk_map_v1",
            "unrestrictedDisabled": True,
            "manifestPhase": "inactive",
        },
        "runtime": "c" * 64,
        "executable": "d" * 64,
        "generation": "1",
    }


def test_closed_observation(observation):
    validator.check_schema(validator.schema)
    validator.validate(observation)
    for key in observation:
        assert not validator.is_valid({k: v for k, v in observation.items() if k != key})
    for obj in (observation, observation["ceilings"], observation["managed"]):
        obj["diagnostic"] = "private"
        assert not validator.is_valid(observation)
        del obj["diagnostic"]


@pytest.mark.parametrize("status", ["unsupported", "unavailable"])
def test_failure_cannot_carry_evidence(status):
    failure = {"version": 1, "status": status}
    validator.validate(failure)
    assert not validator.is_valid({**failure, "mode": "standard"})


@pytest.mark.parametrize("source", ["manifest", "managed", "user"])
def test_digest_only_for_valid_source(observation, source):
    for state in ("valid", "absent", "invalid", "unreadable", "unknown"):
        for digest in (None, "a" * 64):
            observation[source] = {"state": state, "digest": digest}
            expected = state != "unknown" and (state == "valid") == (digest is not None)
            assert validator.is_valid(observation) == expected


@pytest.mark.parametrize(
    "change",
    [
        {"version": 2},
        {"mode": "unknown"},
        {"runtime": None},
        {"executable": "d" * 64 + "\n"},
        {"generation": "0"},
        {"generation": 1},
    ],
)
def test_incompatible_evidence(observation, change):
    assert not validator.is_valid({**observation, **change})
