"""Compatibility with code written against cua-bench 0.2.x.

* :mod:`.legacy_interface`: the cua-computer 0.5 interface surface
  (``session.computer`` / ``session.interface``), over a computer-server or
  a cua-sandbox sandbox.
* :func:`install_computer_alias`: makes ``import computer`` resolve to that
  surface when the retired ``cua-computer`` package is not installed (0.2.x
  pulled it in, and harnesses such as Agents' Last Exam import it directly).
"""

from __future__ import annotations

import importlib.abc
import importlib.util
import os
import sys
from pathlib import Path

_SHIM_DIR = Path(__file__).resolve().parent / "_computer"


class _ComputerAlias(importlib.abc.MetaPathFinder):
    """Last-resort finder for the top-level ``computer`` package.

    It sits at the end of ``sys.meta_path``, so an installed ``cua-computer``
    always wins; only an import that would fail lands here.
    """

    def find_spec(self, fullname, path=None, target=None):  # noqa: D401
        if fullname != "computer":
            return None
        return importlib.util.spec_from_file_location(
            "computer", _SHIM_DIR / "__init__.py", submodule_search_locations=[str(_SHIM_DIR)]
        )


def install_computer_alias() -> bool:
    """Register the ``computer`` fallback (idempotent). Off with ``CUA_BENCH_COMPUTER_ALIAS=0``."""
    if os.environ.get("CUA_BENCH_COMPUTER_ALIAS", "").strip().lower() in (
        "0",
        "false",
        "off",
        "no",
    ):
        return False
    if any(isinstance(finder, _ComputerAlias) for finder in sys.meta_path):
        return True
    sys.meta_path.append(_ComputerAlias())
    return True


__all__ = ["install_computer_alias"]
