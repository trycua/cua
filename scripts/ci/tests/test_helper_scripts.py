"""Shell helpers that must not lose their input or wait forever."""

from __future__ import annotations

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parents[2]


@unittest.skipIf(os.name == "nt", "macOS and Linux helpers")
class Helpers(unittest.TestCase):
    def test_a_command_with_a_deadline_still_reads_its_stdin(self) -> None:
        probe = SCRIPTS / "ci/macos/probe-hosted-runner.sh"
        lines = probe.read_text().splitlines()
        start = lines.index("run_with_deadline() {")
        function = "\n".join(lines[start : lines.index("}", start) + 1])
        got = subprocess.run(["bash", "-c", f"set -euo pipefail\n{function}\nrun_with_deadline 1 cat <<'X'\nthe script\nX\n"],
                             capture_output=True, text=True, timeout=30)
        self.assertEqual((got.returncode, got.stdout), (0, "the script\n"), got.stderr)

    def test_the_screenshot_helper_stops_when_vite_does_not_start(self) -> None:
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            for sub in ("scripts", "bin", "apps/cua-spaces"):
                (root / sub).mkdir(parents=True)
            shutil.copy2(SCRIPTS / "shot-agents.sh", root / "scripts")
            npx = root / "bin/npx"
            npx.write_text("#!/bin/sh\necho 'port 5199 is already in use'\nexit 1\n")
            npx.chmod(0o755)
            got = subprocess.run(["bash", str(root / "scripts/shot-agents.sh")], capture_output=True, text=True, timeout=10,
                                 env={**os.environ, "PATH": f"{root / 'bin'}{os.pathsep}{os.environ['PATH']}", "TMPDIR": d})
            self.assertEqual(got.returncode, 1)
            self.assertIn("already in use", got.stderr)


if __name__ == "__main__":
    unittest.main()
