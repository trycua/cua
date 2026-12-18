"""Every actions/cache use is pinned to a full commit SHA, never a mutable tag.

SOC 2 supply-chain hardening: a tag such as `actions/cache@v4` can be moved to
different code after review. A 40-character commit SHA cannot. The Rust cache
composite actions are checked by their own tests and are skipped here.
"""

from __future__ import annotations

import pathlib
import re

import yaml

REPO_ROOT = pathlib.Path(__file__).resolve().parents[3]
GITHUB = REPO_ROOT / ".github"
SKIPPED_ACTION_DIRS = {"rust-cache", "rust-cache-save"}
CACHE_USES = re.compile(r"^actions/cache(/[\w.-]+)?@(?P<ref>.+)$")
FULL_SHA = re.compile(r"^[0-9a-f]{40}$")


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


def _files():
    for path in sorted(GITHUB.glob("workflows/*.y*ml")) + sorted(GITHUB.glob("actions/*/action.y*ml")):
        if path.parent.name in SKIPPED_ACTION_DIRS:
            continue
        yield path


def test_every_actions_cache_use_is_pinned_to_a_commit_sha():
    checked = 0
    unpinned = []
    for path in _files():
        for uses in _uses(yaml.safe_load(path.read_text()) or {}):
            match = CACHE_USES.match(uses)
            if not match:
                continue
            checked += 1
            if not FULL_SHA.match(match.group("ref")):
                unpinned.append(f"{path.relative_to(REPO_ROOT)}: {uses}")
    assert checked >= 1
    assert not unpinned, "pin to a full commit SHA:\n" + "\n".join(unpinned)
