"""The delete check of the CLI tests (`name not in _ls_names()`) must fail,
not pass, when `cua sb ls` itself fails (no sandbox, no runtime needed)."""

from __future__ import annotations

import importlib.util
import subprocess
import sys
import types
from pathlib import Path
from unittest import mock

import pytest

HERE = Path(__file__).resolve().parent
MODULES = sorted(
    p
    for p in HERE.glob("test_*.py")
    if p != Path(__file__).resolve() and "def _ls_names" in p.read_text()
)


def _load(path: Path):
    fake = types.ModuleType("cua_sandbox")
    fake.Sandbox = object
    spec = importlib.util.spec_from_file_location(f"cli_{path.stem}", path)
    module = importlib.util.module_from_spec(spec)
    # The modules probe for docker, lume and java when they are imported.
    with (
        mock.patch.dict(sys.modules, {"cua_sandbox": fake}),
        mock.patch.object(subprocess, "run", side_effect=FileNotFoundError),
    ):
        spec.loader.exec_module(module)
    return module


def test_the_modules_are_found():
    assert len(MODULES) == 5


@pytest.mark.parametrize("path", MODULES, ids=lambda p: p.stem)
def test_a_failed_listing_is_not_an_empty_one(path):
    module = _load(path)
    failed = subprocess.CompletedProcess([], 1, "", "daemon is not running")
    with mock.patch.object(module, "_cua", return_value=failed):
        with pytest.raises(AssertionError, match="daemon is not running"):
            module._ls_names()


@pytest.mark.parametrize("path", MODULES, ids=lambda p: p.stem)
def test_a_listing_returns_the_names(path):
    module = _load(path)
    listed = subprocess.CompletedProcess([], 0, '[{"name": "a"}]', "")
    with mock.patch.object(module, "_cua", return_value=listed):
        assert module._ls_names() == ["a"]
