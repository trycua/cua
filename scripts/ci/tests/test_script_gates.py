# SPDX-License-Identifier: MIT
# Copyright (c) 2026 Cua AI, Inc.
"""Repository gates fail when they could not check, and x11-session.sh keeps its files private."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parents[2]


class Case(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()

    def write(self, name, text):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
        return path

    def tool(self, name, body):
        path = self.write(f"bin/{name}", "#!/usr/bin/env bash\n" + body)
        path.chmod(0o755)
        return path

    def run_in(self, *command, **env):
        path = f"{self.root}/bin{os.pathsep}{os.environ['PATH']}"
        return subprocess.run([str(c) for c in command], cwd=self.root, capture_output=True, text=True, timeout=60,
                              stdin=subprocess.DEVNULL, env={**os.environ, "PATH": path, **env})


class LicenseDirection(Case):
    def check(self, declared, manifest=None):
        self.write("a/package.json", json.dumps({"name": "a", "license": "MIT", "dependencies": {"b": "workspace:*"}}))
        self.write("b/package.json", manifest or json.dumps({"name": "b", "license": declared}))
        return self.run_in(sys.executable, SCRIPTS / "check-license-direction.py", "--root", self.root)

    def test_whole_expressions_are_judged(self):
        for declared, want in (("MIT", 0), ("MIT License", 0), ("(MIT OR GPL-3.0-only)", 0), ("Apache-2.0 WITH LLVM-exception", 0),
                               ("MIT AND GPL-3.0-only", 1), ("GPL-3.0-only", 1)):
            with self.subTest(declared):
                got = self.check(declared)
                self.assertEqual(got.returncode, want, got.stdout)

    def test_a_malformed_expression_fails(self):
        for declared in ("MIT GPL-3.0-only", "MIT, GPL-3.0-only", "(MIT", "MIT)", "MIT AND", "MIT OR", "MIT WITH"):
            with self.subTest(declared):
                got = self.check(declared)
                self.assertEqual(got.returncode, 1, got.stdout)
                self.assertIn("error: npm b (b) declares", got.stdout)

    def test_an_unreadable_manifest_fails(self):
        got = self.check("", manifest='{"name": "b", ')
        self.assertEqual(got.returncode, 1, got.stdout)
        self.assertIn("error: could not parse b/package.json", got.stdout)


@unittest.skipUnless(shutil.which("node"), "needs node")
class Notices(Case):
    def check(self, declared):
        script = self.root / "scripts/licenses/notices.mjs"
        script.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy(SCRIPTS / "licenses/notices.mjs", script)
        name = "scripts/licenses/notices.mjs"
        self.write("legal/THIRD_PARTY_NOTICES.md",
                   f"<!-- BEGIN GENERATED NPM DEPENDENCIES ({name}) -->\n<!-- END GENERATED NPM DEPENDENCIES -->\n")
        self.write("apps/cua-spaces-web/package.json", json.dumps({"dependencies": {"dep": "1"}}))
        self.write("apps/cua-spaces-web/node_modules/dep/package.json",
                   json.dumps({"name": "dep", "version": "1.0.0", "license": declared}))
        return self.run_in("node", script)

    def test_only_a_whole_allowed_expression_passes(self):
        for declared, want in (("MIT", 0), ("(MIT OR GPL-3.0-only)", 0), ("Apache License, Version 2.0", 0), ("MIT License", 0),
                               ("(BSD-2-Clause OR MIT) AND ISC", 0), ("Apache-2.0 WITH LLVM-exception", 0),
                               ("GPL-3.0-only", 1), ("MIT AND GPL-3.0-only", 1), ("MIT GPL-3.0-only", 1),
                               ("(MIT", 1), ("MIT) GPL-3.0-only", 1), ("MIT WITH", 1)):
            with self.subTest(declared):
                got = self.check(declared)
                self.assertEqual(got.returncode, want, got.stdout + got.stderr)


@unittest.skipUnless(shutil.which("node"), "needs node")
class Redirects(Case):
    def check(self, csv, *args):
        path = self.write("redirects.csv", csv)
        # Nothing listens on port 1: a row that is really checked fails.
        return self.run_in("node", SCRIPTS / "docs/check-redirects.mjs", "http://127.0.0.1:1", path, *args)

    def test_it_never_passes_without_checking_a_row(self):
        rows = "old,new\n/docs/a,/docs/b\n"
        for csv, args, want in ((rows, (), 1), (rows, ("--concurrency", "0"), 2), (rows, ("--concurrency", "many"), 2),
                                ("old,new\n", (), 1), ("", (), 1)):
            with self.subTest(csv=csv, args=args):
                got = self.check(csv, *args)
                self.assertEqual(got.returncode, want, got.stdout + got.stderr)


@unittest.skipIf(os.name == "nt", "POSIX shell scripts")
class SpacesBuildGraph(Case):
    def check(self, cua_ci):
        subprocess.run(["git", "init", "-q", str(self.root)], check=True)
        (self.root / "libs/cua").mkdir(parents=True, exist_ok=True)
        self.tool("cargo", f'case "$*" in *cua-ci*) {cua_ci} ;; *) echo "cua-compat v1" ;; esac\n')
        return self.run_in("bash", SCRIPTS / "check-spaces-build-graph.sh")

    def test_cua_ci_must_not_depend_on_cua_sdk(self):
        # The long list closes the pipe early on a `grep -q` that already matched.
        padding = "for i in $(seq 1 50000); do echo dependency v$i; done"
        for name, cua_ci, want in (("absent", "echo 'cua-ci v1'", 0), ("present", "echo 'cua-sdk v1'", 1),
                                   ("present in a long list", f"echo 'cua-sdk v1'; {padding}", 1),
                                   ("cargo fails", "echo 'error: lock file' >&2; exit 101", 101)):
            with self.subTest(name):
                got = self.check(cua_ci)
                self.assertEqual(got.returncode, want, got.stdout + got.stderr[-500:])


@unittest.skipIf(os.name == "nt", "POSIX shell scripts")
class X11Session(Case):
    def test_each_session_logs_to_its_own_private_directory(self):
        self.tool("xvfb-run", 'while [ "$1" != dbus-run-session ]; do shift; done\nexec "$@"\n')
        # `-- bash -lc SCRIPT ARGS...`, not as a login shell: that may reset PATH.
        self.tool("dbus-run-session", 'shift 3\nexec bash -c "$@"\n')
        self.tool("openbox", "echo openbox started\n")
        self.tool("picom", "echo picom started\n")
        self.tool("sleep", "exec /bin/sleep 0.3\n")
        tmp = self.root / "tmp"
        tmp.mkdir()
        got = self.run_in("bash", SCRIPTS / "ci/linux/x11-session.sh", "echo", "a b", TMPDIR=str(tmp))
        self.assertEqual((got.returncode, got.stdout), (0, "a b\n"), got.stderr)
        (logs,) = tmp.iterdir()
        self.assertEqual(logs.stat().st_mode & 0o077, 0)
        self.assertEqual((logs / "openbox.log").read_text(), "openbox started\n")
        self.assertEqual((logs / "picom.log").read_text(), "picom started\n")


if __name__ == "__main__":
    unittest.main()
