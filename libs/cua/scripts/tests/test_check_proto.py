"""check-proto.sh compares against the base it was given, or fails."""

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "check-proto.sh"


class CheckProto(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.repo = Path(tmp.name) / "repo"
        (self.repo / "scripts").mkdir(parents=True)
        (self.repo / "proto").mkdir()
        (self.repo / "proto/buf.yaml").write_text("version: v2\n")
        shutil.copy(SCRIPT, self.repo / "scripts")
        stubs = Path(tmp.name) / "bin"
        stubs.mkdir()
        self.calls = Path(tmp.name) / "calls"
        (stubs / "buf").write_text(f'#!/bin/sh\necho "$1" >> "{self.calls}"\n')
        (stubs / "buf").chmod(0o755)
        self.env = {**os.environ, "PATH": f"{stubs}:{os.environ['PATH']}"}
        self.env.pop("CUA_PROTO_SKIP_BREAKING", None)
        for args in (
            ["init", "-q", "-b", "main"],
            ["add", "."],
            ["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "--no-verify", "-m", "x"],
        ):
            subprocess.run(["git", *args], cwd=self.repo, check=True)

    def check(self, ref):
        env = {**self.env, "CUA_PROTO_BASE_REF": ref}
        return subprocess.run(["bash", "scripts/check-proto.sh"], cwd=self.repo, env=env, capture_output=True, text=True)

    def test_a_base_that_is_not_there_is_an_error(self):
        p = self.check("origin/release")
        self.assertNotEqual(p.returncode, 0, p.stdout)
        self.assertIn("origin/release", p.stderr)
        self.assertNotIn("breaking", self.calls.read_text())

    def test_a_base_that_is_there_and_the_default(self):
        for ref in ("HEAD", ""):
            p = self.check(ref)
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertIn("breaking", self.calls.read_text())


if __name__ == "__main__":
    unittest.main()
