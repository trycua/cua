"""The Cua Driver desktop E2E has a quick PR lane and a full lane after merge and at release.

Run: python3 .github/scripts/tests/test_cua_driver_e2e_quick_lane.py
"""

import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
WF = ROOT / ".github/workflows"
GATE = (WF / "e2e-cua-driver-release-gate.yml").read_text()
CD = (WF / "cd-rust-cua-driver.yml").read_text()


def job(text: str, name: str) -> str:
    m = re.search(rf"^  {re.escape(name)}:\n(.*?)(?=^  [a-z0-9-]+:\n|\Z)", text, re.S | re.M)
    assert m, name
    return m.group(1)


class QuickLane(unittest.TestCase):
    def test_changed_files_read_in_part_count_as_unreadable(self):
        import os
        import subprocess
        import tempfile
        decide = job(GATE, "decide")
        helper = decide[decide.index("compare_files() {"):]
        helper = helper[:helper.index("\n          }\n") + len("\n          }\n")]
        def files(stub):
            with tempfile.TemporaryDirectory() as d:
                gh = Path(d) / "gh"
                gh.write_text("#!/bin/bash\n" + stub + "\n")
                gh.chmod(0o755)
                return subprocess.run(["bash", "-c", helper + 'compare_files a b'], capture_output=True, text=True,
                                      env={**os.environ, "PATH": f"{d}:{os.environ['PATH']}", "REPO": "o/r"},
                                      check=True).stdout.split()
        self.assertEqual(files("printf 'a.rs\\nb.rs\\n'"), ["a.rs", "b.rs"])
        # A page that fails after others printed, and a list the API cut off at 300, are not a file list.
        self.assertEqual(files("printf 'a.rs\\n'; exit 1"), [])
        self.assertEqual(files("seq 300"), [])
        self.assertEqual(len(files("seq 299")), 299)

    def test_release_gate_still_runs_every_lane_on_the_tag_sha(self):
        for wf in ("e2e-rust-linux.yml", "e2e-rust-windows.yml", "e2e-rust-macos.yml", "e2e-rust-standalone-browsers.yml"):
            self.assertIn(f"uses: ./.github/workflows/{wf}", CD)
        for name in ("e2e-linux", "e2e-windows", "e2e-macos", "e2e-standalone-browsers"):
            if re.search(rf"^  {name}:", CD, re.M):
                body = job(CD, name)
                self.assertNotIn("harness_filter", body)
                self.assertNotIn("quick", body)
                self.assertNotRegex(body, r"lane:\s")


if __name__ == "__main__":
    unittest.main()
