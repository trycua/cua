"""Every actions/cache use is pinned to a full commit SHA, never a mutable tag.

Supply-chain hardening: a tag such as `actions/cache@v4` can be moved to
different code after review. A 40-character commit SHA cannot. Every workflow
and every composite action is checked, with no exceptions.
"""

from __future__ import annotations

import pathlib
import re

import yaml

REPO_ROOT = pathlib.Path(__file__).resolve().parents[3]
GITHUB = REPO_ROOT / ".github"
# Case-insensitive, any subpath, leading whitespace tolerated. The ref keeps any
# trailing whitespace so a pasted newline cannot slip past the SHA check.
CACHE_USES = re.compile(r"\s*actions/cache(?:/[^@]*)?@(?P<ref>.*)", re.IGNORECASE | re.DOTALL)
FULL_SHA = re.compile(r"[0-9a-f]{40}")
GOOD_SHA = "0057852bfaa89a56745cba8c7296529d2fc39830"


def _uses(node):
    if isinstance(node, dict):
        for key, value in node.items():
            if key == "uses" and isinstance(value, str):
                yield value
            else:
                yield from _uses(value)
    elif isinstance(node, list):
        for item in node:
            yield from _uses(item)


def _classify(uses):
    """Return None if not an actions/cache use, else True when pinned to a full SHA."""
    match = CACHE_USES.fullmatch(uses)
    if not match:
        return None
    return FULL_SHA.fullmatch(match.group("ref")) is not None


def _files():
    paths = sorted(GITHUB.glob("workflows/*.y*ml"))
    for pattern in ("action.yml", "action.yaml"):
        paths.extend(sorted((GITHUB / "actions").rglob(pattern)))
    return paths


def test_every_actions_cache_use_is_pinned_to_a_commit_sha():
    workflow_hits = 0
    action_hits = 0
    unpinned = []
    for path in _files():
        in_actions = path.is_relative_to(GITHUB / "actions")
        for uses in _uses(yaml.safe_load(path.read_text(encoding="utf-8")) or {}):
            pinned = _classify(uses)
            if pinned is None:
                continue
            if in_actions:
                action_hits += 1
            else:
                workflow_hits += 1
            if not pinned:
                unpinned.append(f"{path.relative_to(REPO_ROOT)}: {uses!r}")
    assert workflow_hits >= 1, "no actions/cache use found in workflows"
    assert action_hits >= 1, "no actions/cache use found in composite actions"
    assert not unpinned, "pin to a full commit SHA:\n" + "\n".join(unpinned)


def test_rust_cache_actions_are_covered():
    covered = {p.parent.name for p in _files() if p.is_relative_to(GITHUB / "actions")}
    assert {"rust-cache", "rust-cache-save"} <= covered


def test_guard_catches_bypass_forms():
    for bad in (
        "actions/cache@v4",
        "Actions/cache@v4",
        "actions/Cache@v4",
        "ACTIONS/CACHE/RESTORE@v4",
        "actions/cache/restore@v4",
        "actions/cache/sub/dir@v4",
        "actions/cache/@v4",
        " actions/cache@v4",
        "\tactions/cache@v4",
        "\n  actions/cache@v4",
        f" \t actions/cache@{GOOD_SHA[:-1]}",
        f"actions/cache@{GOOD_SHA}\n",
        f"actions/cache@{GOOD_SHA}\n\n",
        "actions/cache@0057852",
        f"actions/cache@{GOOD_SHA.upper()}",
        f"actions/cache@{GOOD_SHA}0",
    ):
        assert _classify(bad) is False, bad


def test_guard_accepts_pinned_and_ignores_other_actions():
    assert _classify(f"actions/cache@{GOOD_SHA}") is True
    assert _classify(f"  actions/cache@{GOOD_SHA}") is True
    assert _classify(f"Actions/Cache/restore@{GOOD_SHA}") is True
    assert _classify("actions/checkout@v4") is None
    assert _classify("actions/cached@v4") is None
    assert _classify("./.github/actions/rust-cache") is None
