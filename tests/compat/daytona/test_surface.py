"""surface.py names the SDK classes it cannot resolve instead of dropping them.

python tests/compat/daytona/test_surface.py
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import textwrap
import unittest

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
    print(json.dumps({"py": py, "ts": ts, "unresolved": unresolved}))
    """)


class UnresolvedSurface(unittest.TestCase):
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
            out = subprocess.run(
                [sys.executable, "-I", "-c", PROBE, HERE, empty, site],
                cwd=tmp,
                capture_output=True,
                text=True,
                check=True,
            )
        got = json.loads(out.stdout)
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


if __name__ == "__main__":
    unittest.main()
