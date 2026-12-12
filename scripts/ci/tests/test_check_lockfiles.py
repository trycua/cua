"""check-lockfiles.sh: a pnpm tool failure is retried and never reported as lockfile drift."""

from __future__ import annotations

import os
import shutil
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[3]
SCRIPT = REPO / "scripts/ci/check-lockfiles.sh"


@unittest.skipIf(os.name == "nt", "POSIX shell script")
class PnpmFailureIsNotDrift(unittest.TestCase):
    def run_check(self, fake_body):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            (root / "scripts/ci").mkdir(parents=True)
            shutil.copy(SCRIPT, root / "scripts/ci/check-lockfiles.sh")
            shutil.copytree(REPO / "scripts/ci/lib", root / "scripts/ci/lib")
            (root / "scripts/ci/lockfile-drift-allowlist.txt").write_text("")
            pkg = root / "app"
            pkg.mkdir()
            (pkg / "package.json").write_text('{"name":"x","packageManager":"pnpm@9.0.4"}')
            (pkg / "pnpm-lock.yaml").write_text("lockfileVersion: '9.0'\n")
            subprocess.run(["git", "add", "-A"], cwd=root, check=True)
            fake = root / "fake-pnpm"
            fake.write_text("#!/bin/sh\ncount=$(cat \"$0.count\" 2>/dev/null || echo 0)\n"
                            "echo $((count + 1)) >\"$0.count\"\n" + fake_body)
            fake.chmod(fake.stat().st_mode | stat.S_IXUSR)
            env = dict(os.environ, CUA_CHECK_LOCKFILES_PNPM=str(fake), CUA_CHECK_LOCKFILES_RETRY_DELAY="0")
            r = subprocess.run(["bash", "scripts/ci/check-lockfiles.sh", "--kind", "pnpm"],
                               cwd=root, env=env, capture_output=True, text=True)
            count = int((root / "fake-pnpm.count").read_text())
            return r, count

    def test_silent_failure_is_retried_then_reported_as_tool_failure(self):
        r, count = self.run_check("exit 137\n")
        self.assertEqual(count, 3)
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("not drift", r.stdout)
        self.assertNotIn("drifted", r.stdout)
        self.assertNotIn("; fix:", r.stdout)

    def test_transient_failure_then_success_passes(self):
        r, count = self.run_check('[ "$count" -ge 1 ] && exit 0\nexit 1\n')
        self.assertEqual(count, 2)
        self.assertEqual(r.returncode, 0, r.stdout)

    def test_outdated_lockfile_is_drift_without_retry(self):
        r, count = self.run_check('echo "ERR_PNPM_OUTDATED_LOCKFILE" >&2\nexit 1\n')
        self.assertEqual(count, 1)
        self.assertIn("drifted; fix:", r.stdout)

    def test_rewritten_lockfile_is_drift(self):
        r, count = self.run_check('echo "changed: true" >> pnpm-lock.yaml\nexit 0\n')
        self.assertEqual(count, 1)
        self.assertIn("drifted; fix:", r.stdout)


if __name__ == "__main__":
    unittest.main()
