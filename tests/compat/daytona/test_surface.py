"""surface.py names the SDK classes it cannot resolve instead of dropping them.

python tests/compat/daytona/test_surface.py
"""

from __future__ import annotations

import contextlib
import io
import json
import os
import subprocess
import sys
import tempfile
import textwrap
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))

# A `daytona` shaped like SDK 2.x: the root keeps the client and refuses the
# names that moved into a version namespace, and `daytona._sync` is gone.
FAKE_CLIENT = "class Daytona:\n    def close(self): ...\n"
FAKE_ROOT = textwrap.dedent("""
    from ._client import Daytona

    def __getattr__(name):
        if name in ("Sandbox", "Image"):
            raise ImportError(f"`{name}` is not exported from the `daytona` package root. Import it from daytona.v0")
        raise AttributeError(name)
    """)

PROBE = textwrap.dedent("""
    import json, sys
    sys.path[:0] = [sys.argv[1], sys.argv[3]]
    import surface
    surface.HERE = sys.argv[2]
    unresolved = []
    py = surface.py_surface(unresolved)
    ts = surface.ts_surface(unresolved)
    print(json.dumps({"py": py, "ts": ts, "unresolved": unresolved, "versions": surface.sdk_versions()}))
    """)


class UnresolvedSurface(unittest.TestCase):
    def _run_probe(self, site: str, work: str) -> dict:
        out = subprocess.run(
            [sys.executable, "-I", "-c", PROBE, HERE, work, site],
            cwd=work,
            capture_output=True,
            text=True,
            check=True,
        )
        return json.loads(out.stdout)

    def test_unresolved_lists_each_class_and_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            site = os.path.join(tmp, "site")
            os.makedirs(os.path.join(site, "daytona"))
            with open(os.path.join(site, "daytona", "__init__.py"), "w") as f:
                f.write(FAKE_ROOT)
            with open(os.path.join(site, "daytona", "_client.py"), "w") as f:
                f.write(FAKE_CLIENT)
            empty = os.path.join(tmp, "empty")
            os.makedirs(empty)
            got = self._run_probe(site, empty)
        self.assertEqual(got["py"], {"Daytona": ["close"]})
        self.assertEqual(got["ts"], {})
        unresolved = got["unresolved"]
        self.assertIn(
            "python Sandbox (daytona.Sandbox) does not import: ImportError: "
            "`Sandbox` is not exported from the `daytona` package root",
            unresolved,
        )
        self.assertIn(
            "python Process (daytona._sync.process.Process) does not import: "
            "ModuleNotFoundError: No module named 'daytona._sync'",
            unresolved,
        )
        self.assertIn(
            "typescript Sandbox: ts/node_modules/@daytonaio/sdk/esm/Sandbox.d.ts does not exist",
            unresolved,
        )
        # Every class but the root client, and every .d.ts file.
        self.assertEqual(sum(u.startswith("python ") for u in unresolved), 18)
        self.assertEqual(sum(u.startswith("typescript ") for u in unresolved), 13)

    def test_v0_namespace_resolved_when_present(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            site = os.path.join(tmp, "site")
            os.makedirs(os.path.join(site, "daytona", "v0", "_sync"))
            with open(os.path.join(site, "daytona", "__init__.py"), "w") as f:
                f.write(FAKE_ROOT)
            with open(os.path.join(site, "daytona", "_client.py"), "w") as f:
                f.write(FAKE_CLIENT)
            with open(os.path.join(site, "daytona", "v0", "__init__.py"), "w") as f:
                f.write(
                    "class Sandbox:\n    def to_dict(self): ...\n"
                    "class Image:\n    @classmethod\n    def base(cls): ...\n"
                )
            with open(os.path.join(site, "daytona", "v0", "_bundle.py"), "w") as f:
                f.write('BUNDLED_VERSION = "0.244.0"\n')
            with open(os.path.join(site, "daytona", "v0", "_sync", "__init__.py"), "w") as f:
                f.write("")
            with open(os.path.join(site, "daytona", "v0", "_sync", "daytona.py"), "w") as f:
                f.write("class Daytona:\n    def create(self): ...\n")
            with open(os.path.join(site, "daytona", "v0", "_sync", "process.py"), "w") as f:
                f.write("class Process:\n    def exec(self): ...\n")
            empty = os.path.join(tmp, "empty")
            os.makedirs(empty)
            got = self._run_probe(site, empty)
        self.assertEqual(got["py"]["Daytona"], ["create"])
        self.assertEqual(got["py"]["Sandbox"], ["to_dict"])
        self.assertEqual(got["py"]["Process"], ["exec"])
        self.assertEqual(got["py"]["Image"], ["base"])
        self.assertEqual(got["versions"]["python_v0"], "0.244.0")
        self.assertIn(
            "python FileSystem (daytona.v0._sync.filesystem.FileSystem) does not import: "
            "ModuleNotFoundError: No module named 'daytona.v0._sync.filesystem'",
            got["unresolved"],
        )

    def test_v0_namespace_reports_missing_extra(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            site = os.path.join(tmp, "site")
            os.makedirs(os.path.join(site, "daytona", "v0", "_sync"))
            with open(os.path.join(site, "daytona", "__init__.py"), "w") as f:
                f.write(FAKE_ROOT)
            with open(os.path.join(site, "daytona", "_client.py"), "w") as f:
                f.write(FAKE_CLIENT)
            with open(os.path.join(site, "daytona", "v0", "__init__.py"), "w") as f:
                f.write(
                    "def __getattr__(name):\n"
                    "    raise ModuleNotFoundError(\"No module named 'daytona_api_client'\")\n"
                )
            with open(os.path.join(site, "daytona", "v0", "_sync", "__init__.py"), "w") as f:
                f.write("import daytona_api_client\n")
            empty = os.path.join(tmp, "empty")
            os.makedirs(empty)
            got = self._run_probe(site, empty)
        self.assertEqual(got["py"], {})
        self.assertEqual(sum(u.startswith("python ") for u in got["unresolved"]), 19)
        self.assertIsNone(got["versions"]["python_v0"])

    def test_since_gates_symbols_by_sdk_version(self) -> None:
        if HERE not in sys.path:
            sys.path.insert(0, HERE)
        import surface

        cov = {
            "sdk": "0.225.0",
            "rows": [
                {
                    "area": "base",
                    "py": ["Sandbox.start"],
                    "ts": ["Sandbox.start"],
                    "status": "implemented",
                    "cases": ["c1"],
                },
                {
                    "area": "nodes",
                    "py": ["Sandbox.to_dict"],
                    "ts": ["Sandbox.nodeCount", "Sandbox.nodes"],
                    "status": "implemented",
                    "since": "0.233.0",
                    "cases": ["c1"],
                },
            ],
        }
        py_old, ts_old = surface.covered(cov, py_version="0.225.0", ts_version="0.225.0")
        self.assertEqual(py_old, {"Sandbox.start"})
        self.assertEqual(ts_old, {"Sandbox.start"})

        py_new, ts_new = surface.covered(cov, py_version="0.233.0", ts_version="0.244.0")
        self.assertEqual(py_new, {"Sandbox.start", "Sandbox.to_dict"})
        self.assertEqual(ts_new, {"Sandbox.start", "Sandbox.nodeCount", "Sandbox.nodes"})

        # Mixed versions gate Python and TypeScript independently.
        py_mix, ts_mix = surface.covered(cov, py_version="0.232.0", ts_version="0.233.0")
        self.assertEqual(py_mix, {"Sandbox.start"})
        self.assertEqual(ts_mix, {"Sandbox.start", "Sandbox.nodeCount", "Sandbox.nodes"})

        # Unparseable/unknown versions fail closed by including all rows.
        py_unk, ts_unk = surface.covered(cov, py_version=None, ts_version="not installed")
        self.assertEqual(py_unk, {"Sandbox.start", "Sandbox.to_dict"})
        self.assertEqual(ts_unk, {"Sandbox.start", "Sandbox.nodeCount", "Sandbox.nodes"})


class RustTests(unittest.TestCase):
    """--check promises that a listed test exists, the gateway's Rust ones too."""

    def _check(self, case: str) -> tuple[int, str]:
        if HERE not in sys.path:
            sys.path.insert(0, HERE)
        import surface

        cov = {"sdk": "0", "rows": [{"area": "a", "status": "implemented", "cases": [case]}]}
        out = io.StringIO()
        with (
            mock.patch.object(surface, "load_cov", lambda: cov),
            mock.patch.object(surface, "py_surface", lambda _problems: {}),
            mock.patch.object(surface, "ts_surface", lambda _problems: {}),
            contextlib.redirect_stdout(out),
        ):
            return surface.check(), out.getvalue()

    def test_a_missing_rust_test_is_a_problem(self) -> None:
        for case in (
            "rust:daytona_api::no_such_test",
            "rust:no_such_file",
            # Exists, but in daytona_api.rs.
            "rust:daytona_git::lifecycle_follows_the_documented_rules",
        ):
            code, out = self._check(case)
            self.assertEqual(code, 1, case)
            self.assertIn(f"case {case} does not exist", out)

    def test_an_existing_rust_test_is_accepted(self) -> None:
        for case in (
            "rust:daytona_api::lifecycle_follows_the_documented_rules",
            "rust:daytona_git",
        ):
            self.assertEqual(self._check(case)[0], 0, case)


if __name__ == "__main__":
    unittest.main()
