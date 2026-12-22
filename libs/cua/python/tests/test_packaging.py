"""Packaging guards ensuring `cua` does not depend on `cua-fleet` or `wheels.cua.ai`."""

from __future__ import annotations

import tomllib
from pathlib import Path

PACKAGE_ROOT = Path(__file__).resolve().parents[1]
PYPROJECT_PATH = PACKAGE_ROOT / "pyproject.toml"
LOCK_PATH = PACKAGE_ROOT / "uv.lock"


def test_pyproject_has_no_cua_fleet_or_wheels_index() -> None:
    raw = PYPROJECT_PATH.read_text(encoding="utf-8")
    assert "wheels.cua.ai" not in raw
    assert "cua-fleet" not in raw
    data = tomllib.loads(raw)
    optional = data.get("project", {}).get("optional-dependencies", {})
    for extra_name in ("sandbox", "all"):
        specs = optional.get(extra_name, [])
        sandbox_specs = [s for s in specs if s.startswith("cua-sandbox")]
        assert sandbox_specs, f"expected cua-sandbox spec in extra {extra_name!r}"
        assert all(">=0.8.0" not in s for s in sandbox_specs)


def test_lockfile_has_no_cua_fleet_or_wheels_index() -> None:
    lock_text = LOCK_PATH.read_text(encoding="utf-8")
    assert "wheels.cua.ai" not in lock_text
    lock = tomllib.loads(lock_text)
    packages = {pkg["name"] for pkg in lock.get("package", [])}
    assert "cua-fleet" not in packages
